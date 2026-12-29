//! The playback engine (Android `DefaultPlaybackEngine`, design §8.1): one tokio actor owning the
//! queue and player state, plus a level-triggered reconciler that drives the backends.
//!
//! Every mutation applies the new queue/player state synchronously inside the actor and requests
//! a reconcile. The reconciler compares the desired state (run, play intent, seek request, volume,
//! repeat ONE, normalization) with what the active backend has applied and issues one backend
//! command at a time. Backend commands are never cancelled; while one is in flight the actor keeps
//! applying commands and events, and the reconciler re-evaluates when it completes. Every load
//! carries a fresh `load_id`; events of other loads are dropped.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use ap_model::planning::DEFAULT_MAX_RUN_ITEMS;
use ap_model::{
    BackendKind, PendingBreak, PlanItem, PlaybackStateType, Previous, QueueOps, QueueState,
    RepeatMode, Run, SourceType, Start, Track, break_run, plan_run, volume_normalization,
};
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until};

use crate::backend::{Backend, BackendEvent, BackendRun, ItemKey, RunItem};
use crate::listening::{ListeningEvent, Recorder};
use crate::ports::{ConnectionGate, PlaybackPersistence, PlayerSettings};
use crate::state::{
    ActiveBreak, ChangeOrigin, EngineChange, EngineEvent, PlayerState, PositionAnchor,
};

/// Queue content is written this long after the last content change.
pub const CONTENT_WRITE_DEBOUNCE: Duration = Duration::from_millis(500);
/// Flags and position are checkpointed this often while play is requested.
pub const POSITION_CHECKPOINT_INTERVAL: Duration = Duration::from_secs(15);
/// A Spotify device is pre-resolved this long before a LOCAL→SPOTIFY boundary.
pub const PREWARM_LEAD_MS: i64 = 20_000;
/// Capacity of `changes`; a slower subscriber lags (and observes `RecvError::Lagged`).
pub const CHANGES_CAPACITY: usize = 1_024;
/// Capacity of `events`.
pub const EVENTS_CAPACITY: usize = 256;

/// The gate text exposed in [`PlayerState::disabled_reason`].
#[must_use]
pub fn disabled_reason(name: &str) -> String {
    format!(
        "Playback disabled: {name} is not configured/authenticated for this app. Reconnect it in Settings. Next/Previous still works."
    )
}

/// What the engine is wired to.
pub struct EngineDeps {
    /// At most one backend per [`BackendKind`]; a missing kind surfaces as an error when needed.
    pub backends: Vec<Arc<dyn Backend>>,
    pub persistence: Arc<dyn PlaybackPersistence>,
    pub gate: Arc<dyn ConnectionGate>,
}

enum Command {
    SetQueue {
        tracks: Vec<Track>,
        links: BTreeSet<usize>,
        start: isize,
        origin: ChangeOrigin,
        autoplay: bool,
    },
    PlayNext(Vec<Track>),
    JumpToUid(u64),
    Play(ChangeOrigin),
    Pause(ChangeOrigin),
    Toggle,
    Next,
    Previous,
    /// The entry that was shown when the user sought.
    /// A seek by the user names the item that was on the screen.
    Seek(i64, ChangeOrigin, Option<ItemKey>),
    SetVolume(i32, ChangeOrigin),
    SetShuffle(bool, ChangeOrigin),
    SetRepeat(RepeatMode, ChangeOrigin),
    SetNormalization {
        enabled: bool,
        strict: bool,
    },
    SetPendingBreak(Option<PendingBreak>),
    Flush(oneshot::Sender<()>),
    FinishListening,
}

/// Handle to the engine actor. Cheap to clone; every method may be called from any thread and
/// returns immediately (commands are applied in order once the persisted state is restored).
#[derive(Clone)]
pub struct Engine {
    commands: mpsc::UnboundedSender<Command>,
    queue: watch::Receiver<QueueState>,
    player: watch::Receiver<PlayerState>,
    changes: broadcast::Sender<EngineChange>,
    events: broadcast::Sender<EngineEvent>,
    restored: watch::Receiver<bool>,
}

impl Engine {
    /// Spawns the engine actor and its persistence writer on the current tokio runtime and starts
    /// restoring the persisted queue (paused; no backend is loaded until the first Play).
    #[must_use]
    pub fn spawn(deps: EngineDeps) -> Self {
        Self::spawn_inner(deps, None)
    }

    /// Starts the engine with a lossless stream of listening history checkpoints.
    pub fn spawn_recording(deps: EngineDeps) -> (Self, mpsc::UnboundedReceiver<ListeningEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (Self::spawn_inner(deps, Some(Recorder::new(tx))), rx)
    }

    fn spawn_inner(deps: EngineDeps, recorder: Option<Recorder>) -> Self {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (queue_tx, queue) = watch::channel(QueueState::default());
        let (player_tx, player) = watch::channel(PlayerState::default());
        let (changes, _) = broadcast::channel(CHANGES_CAPACITY);
        let (events, _) = broadcast::channel(EVENTS_CAPACITY);
        let (restored_tx, restored) = watch::channel(false);
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        for (index, backend) in deps.backends.iter().enumerate() {
            let mut rx = backend.subscribe();
            let tx = event_tx.clone();
            tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(event) => {
                            if tx.send((index, event)).is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            tracing::warn!(backend = index, skipped = n, "backend events lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }
        let (persist_tx, persist_rx) = mpsc::unbounded_channel();
        tokio::spawn(persistence_writer(
            deps.persistence.clone(),
            persist_rx,
            queue.clone(),
        ));
        let gate_rx = deps.gate.subscribe();
        let core = Core {
            kinds: deps.backends.iter().map(|b| b.kind()).collect(),
            backends: deps.backends,
            persistence: deps.persistence,
            gate: deps.gate,
            persist: persist_tx,
            queue_tx,
            player_tx,
            changes_tx: changes.clone(),
            events_tx: events.clone(),
            q: QueueState::default(),
            p: PlayerState::default(),
            pending_changes: Vec::new(),
            pending_events: Vec::new(),
            rng: StdRng::from_os_rng(),
            generation: 0,
            active: None,
            pending: None,
            break_target: None,
            break_item: None,
            break_added: 0,
            seek_serial: 0,
            seek_position: 0,
            seek_key: None,
            strict: false,
            last_cursor: None,
            uid_positions: HashMap::new(),
            uid_positions_version: None,
            periodic_at: None,
            prewarm: None,
            warmed_uid: None,
            play_origin: ChangeOrigin::User,
            reconcile_pending: false,
            recorder,
            seek_pending: false,
            finished: None,
            copy_switched: None,
            next_before_shuffle: None,
        };
        tokio::spawn(run(core, command_rx, event_rx, gate_rx, restored_tx));
        Self {
            commands,
            queue,
            player,
            changes,
            events,
            restored,
        }
    }

    #[must_use]
    pub fn queue(&self) -> watch::Receiver<QueueState> {
        self.queue.clone()
    }

    #[must_use]
    pub fn player(&self) -> watch::Receiver<PlayerState> {
        self.player.clone()
    }

    #[must_use]
    pub fn changes(&self) -> broadcast::Receiver<EngineChange> {
        self.changes.subscribe()
    }

    #[must_use]
    pub fn events(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }

    /// Resolves once the persisted queue was restored (or there was nothing to restore).
    pub async fn await_restored(&self) {
        let mut restored = self.restored.clone();
        let _ = restored.wait_for(|done| *done).await;
    }

    /// The current position extrapolated from the published anchor.
    #[must_use]
    pub fn position_ms(&self) -> i64 {
        self.player.borrow().position_at(Instant::now())
    }

    fn send(&self, command: Command) {
        // The actor only stops when every handle is gone.
        let _ = self.commands.send(command);
    }

    /// Replaces the queue; `start` is the play-order start (random with shuffle when `start == 0`,
    /// `autoplay` and `origin == User`).
    pub fn set_queue(
        &self,
        tracks: Vec<Track>,
        start: isize,
        origin: ChangeOrigin,
        autoplay: bool,
    ) {
        self.set_queue_linked(tracks, BTreeSet::new(), start, origin, autoplay);
    }

    /// [`Self::set_queue`] where each index in `links` is linked to the next track. A `User` queue
    /// starts at the first song of the block that contains `start`; other origins start exactly
    /// there.
    pub fn set_queue_linked(
        &self,
        tracks: Vec<Track>,
        links: BTreeSet<usize>,
        start: isize,
        origin: ChangeOrigin,
        autoplay: bool,
    ) {
        self.send(Command::SetQueue {
            tracks,
            links,
            start,
            origin,
            autoplay,
        });
    }

    /// Inserts `tracks` after the current block (stacking in call order).
    pub fn play_next(&self, tracks: Vec<Track>) {
        self.send(Command::PlayNext(tracks));
    }

    /// Plays the block that contains the entry `uid` from its first song (a pending DJ break
    /// before it is dropped).
    pub fn jump_to_uid(&self, uid: u64) {
        self.send(Command::JumpToUid(uid));
    }

    pub fn play(&self, origin: ChangeOrigin) {
        self.send(Command::Play(origin));
    }

    pub fn pause(&self, origin: ChangeOrigin) {
        self.send(Command::Pause(origin));
    }

    pub fn toggle(&self) {
        self.send(Command::Toggle);
    }

    pub fn next(&self) {
        self.send(Command::Next);
    }

    pub fn previous(&self) {
        self.send(Command::Previous);
    }

    pub fn seek(&self, position_ms: i64, origin: ChangeOrigin) {
        let shown = match origin {
            ChangeOrigin::User => self.player.borrow().item(),
            // Synced positions belong to the queue that was sent just before.
            _ => None,
        };
        self.send(Command::Seek(position_ms, origin, shown));
    }

    /// A seek by the user in `item`, which is dropped once something else plays.
    pub fn seek_item(&self, item: ItemKey, position_ms: i64) {
        self.send(Command::Seek(position_ms, ChangeOrigin::User, Some(item)));
    }

    pub fn set_volume(&self, percent: i32, origin: ChangeOrigin) {
        self.send(Command::SetVolume(percent, origin));
    }

    pub fn set_shuffle(&self, on: bool, origin: ChangeOrigin) {
        self.send(Command::SetShuffle(on, origin));
    }

    pub fn set_repeat(&self, mode: RepeatMode, origin: ChangeOrigin) {
        self.send(Command::SetRepeat(mode, origin));
    }

    pub fn set_normalization(&self, enabled: bool, strict: bool) {
        self.send(Command::SetNormalization { enabled, strict });
    }

    /// DJ host: the break plays right before `before_uid` when the cursor advances into it.
    pub fn set_pending_break(&self, pending: Option<PendingBreak>) {
        self.send(Command::SetPendingBreak(pending));
    }

    /// Finalizes the current play and closes the listening history stream.
    pub fn finish_listening(&self) {
        self.send(Command::FinishListening);
    }

    /// Writes flags, position and any debounced queue content now (call on quit).
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        self.send(Command::Flush(tx));
        let _ = rx.await;
    }
}

type Op = Pin<Box<dyn Future<Output = ()> + Send>>;

/// What to do when the local player leaves a block of two or more songs. It leaves for a song that
/// is not next only when the queue changed as it moved on.
enum Overtaken {
    /// The song is next, or no such block was left.
    Accept,
    /// Another song is next.
    Continue(QueueState),
    /// Nothing is next.
    Finished,
}

/// What the active backend has applied.
struct Applied {
    id: u64,
    backend: usize,
    run: Run,
    key: ItemKey,
    playing: bool,
    seek: u64,
    volume: i32,
    repeat: Option<ItemKey>,
    normalization: bool,
    /// The run finished or failed terminally; the next Play reloads from 0.
    ended: bool,
    /// Stopped for a backend switch; the replacement load follows.
    stopped: bool,
}

enum PersistMsg {
    Content,
    Cursor { uid: Option<u64>, version: u64 },
    Settings(PlayerSettings),
    Flush(oneshot::Sender<()>),
}

struct Core {
    backends: Vec<Arc<dyn Backend>>,
    kinds: Vec<BackendKind>,
    persistence: Arc<dyn PlaybackPersistence>,
    gate: Arc<dyn ConnectionGate>,
    persist: mpsc::UnboundedSender<PersistMsg>,
    queue_tx: watch::Sender<QueueState>,
    player_tx: watch::Sender<PlayerState>,
    changes_tx: broadcast::Sender<EngineChange>,
    events_tx: broadcast::Sender<EngineEvent>,
    q: QueueState,
    p: PlayerState,
    pending_changes: Vec<EngineChange>,
    pending_events: Vec<EngineEvent>,
    rng: StdRng,
    generation: u64,
    active: Option<Applied>,
    pending: Option<PendingBreak>,
    break_target: Option<u64>,
    break_item: Option<PendingBreak>,
    /// How many songs were added behind the block at `break_target` while the break plays.
    break_added: usize,
    seek_serial: u64,
    seek_position: i64,
    /// The item that the last seek was meant for.
    seek_key: Option<ItemKey>,
    strict: bool,
    last_cursor: Option<(u64, Option<u64>)>,
    uid_positions: HashMap<u64, usize>,
    uid_positions_version: Option<u64>,
    periodic_at: Option<Instant>,
    prewarm: Option<(Instant, u64)>,
    warmed_uid: Option<u64>,
    /// Origin of the latest play intent; only `User` may launch a local Spotify client.
    play_origin: ChangeOrigin,
    reconcile_pending: bool,
    recorder: Option<Recorder>,
    seek_pending: bool,
    /// Content version and cursor of the queue whose last song played to its end. Never set by a
    /// failure, where play retries the failed song instead. See [`Core::is_finished`].
    finished: Option<(u64, isize)>,
    /// The queue before another copy of the current song became current, until the player has gone
    /// on to the next song.
    copy_switched: Option<QueueState>,
    /// The last song of the block that was next when shuffle was switched on during the current
    /// song.
    next_before_shuffle: Option<u64>,
}

async fn run(
    mut core: Core,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut events: mpsc::UnboundedReceiver<(usize, BackendEvent)>,
    mut gate: watch::Receiver<()>,
    restored: watch::Sender<bool>,
) {
    core.restore().await;
    core.publish();
    let _ = restored.send(true);
    let mut in_flight: Option<Op> = None;
    let mut gate_open = true;
    loop {
        if in_flight.is_none() {
            in_flight = core.drive();
        }
        core.publish();
        let periodic = core.periodic_at;
        let prewarm = core.prewarm.map(|(at, _)| at);
        let checkpoint = core.recorder.as_ref().and_then(Recorder::deadline);
        tokio::select! {
            biased;
            () = async { in_flight.as_mut().expect("guarded").await }, if in_flight.is_some() => {
                in_flight = None;
                if core.active.as_ref().is_some_and(|a| a.seek == core.seek_serial) {
                    core.seek_pending = false;
                }
            }
            Some((index, event)) = events.recv() => core.on_backend_event(index, event),
            command = commands.recv() => {
                if let Some(command) = command {
                    core.handle(command);
                } else {
                    core.finish_listening();
                    if let Some(operation) = in_flight.take() { operation.await; }
                    for backend in &core.backends { backend.stop().await; }
                    break;
                }
            },
            changed = gate.changed(), if gate_open => {
                if changed.is_ok() {
                    core.update_connections();
                    core.enforce_gate();
                    core.request_reconcile();
                } else {
                    gate_open = false;
                }
            }
            () = sleep_until(periodic.unwrap_or_else(Instant::now)), if periodic.is_some() => {
                core.save_flags();
                core.periodic_at = Some(Instant::now() + POSITION_CHECKPOINT_INTERVAL);
            }
            () = sleep_until(prewarm.unwrap_or_else(Instant::now)), if prewarm.is_some() => core.fire_prewarm(),
            () = sleep_until(checkpoint.unwrap_or_else(Instant::now)), if checkpoint.is_some() => {
                if let Some(recorder) = &mut core.recorder {
                    recorder.checkpoint(Instant::now());
                }
            }
        }
    }
}

async fn persistence_writer(
    persistence: Arc<dyn PlaybackPersistence>,
    mut rx: mpsc::UnboundedReceiver<PersistMsg>,
    queue: watch::Receiver<QueueState>,
) {
    let mut content_at: Option<Instant> = None;
    let mut cursor: Option<(Option<u64>, u64)> = None;
    let mut settings: Option<PlayerSettings> = None;
    let mut flushes: Vec<oneshot::Sender<()>> = Vec::new();
    loop {
        if !flushes.is_empty() && content_at.take().is_some() {
            write_content(&*persistence, &queue, &mut cursor).await;
        }
        if let Some(s) = settings.take()
            && let Err(e) = persistence.save_settings(&s).await
        {
            tracing::warn!("saving player settings failed: {e}");
        }
        if let Some((uid, version)) = cursor.take()
            && let Err(e) = persistence.save_cursor(uid, version).await
        {
            tracing::warn!("saving queue cursor failed: {e}");
        }
        for done in flushes.drain(..) {
            let _ = done.send(());
        }
        let msg = tokio::select! {
            msg = rx.recv() => msg,
            () = sleep_until(content_at.unwrap_or_else(Instant::now)), if content_at.is_some() => {
                content_at = None;
                write_content(&*persistence, &queue, &mut cursor).await;
                continue;
            }
        };
        let Some(first) = msg else { break };
        let mut next = Some(first);
        // Conflate everything already queued.
        while let Some(msg) = next.take().or_else(|| rx.try_recv().ok()) {
            match msg {
                PersistMsg::Content => content_at = Some(Instant::now() + CONTENT_WRITE_DEBOUNCE),
                PersistMsg::Cursor { uid, version } => cursor = Some((uid, version)),
                PersistMsg::Settings(s) => settings = Some(s),
                PersistMsg::Flush(done) => flushes.push(done),
            }
        }
    }
    if content_at.is_some() {
        write_content(&*persistence, &queue, &mut cursor).await;
    }
}

async fn write_content(
    persistence: &dyn PlaybackPersistence,
    queue: &watch::Receiver<QueueState>,
    cursor: &mut Option<(Option<u64>, u64)>,
) {
    let snapshot = queue.borrow().clone();
    if let Err(e) = persistence.save_queue_content(&snapshot).await {
        tracing::warn!("saving queue content failed: {e}");
    }
    *cursor = Some((snapshot.current().map(|e| e.uid), snapshot.content_version));
}

/// Why playback moves on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Advance {
    /// The user skipped.
    Skip,
    /// The song played to its end.
    Ended,
    /// The song could not be played.
    Failed,
}

fn plan_from(q: &QueueState, from: usize, pending: Option<&PendingBreak>) -> Option<Run> {
    plan_run(q, from, pending, DEFAULT_MAX_RUN_ITEMS)
}

fn move_to(q: &QueueState, pos: usize) -> QueueState {
    QueueOps::move_cursor(q, isize::try_from(pos).unwrap_or(isize::MAX))
}

/// The first playable position at or after `from`. Unlike a run it does not end with the current
/// block on repeat ONE.
fn playable_from(q: &QueueState, from: usize) -> Option<usize> {
    q.first_playable(from..q.order.len())
}

/// The queue at the next playable song for `cause`, wrapping for repeat ALL. `None` when playback
/// has nowhere to go.
fn advanced(q: &QueueState, cause: Advance) -> Option<QueueState> {
    let next = match cause {
        Advance::Skip => QueueOps::skip(q, true),
        Advance::Ended => QueueOps::ended(q),
        Advance::Failed => QueueOps::advance(q, true),
    }?;
    let pos = playable_from(&next, next.cursor_pos()?).or_else(|| {
        (next.repeat == RepeatMode::All)
            .then(|| playable_from(&next, 0))
            .flatten()
    })?;
    Some(move_to(&next, pos))
}

impl Core {
    // ------------------------------------------------------------------ plumbing

    fn publish(&mut self) {
        if let Some(recorder) = &mut self.recorder {
            let entry = self
                .q
                .current()
                .filter(|_| self.break_item.is_none())
                .map(|e| (e.uid, &e.track));
            recorder.observe(entry, &self.p, self.seek_pending, Instant::now());
        }
        let q = &self.q;
        self.queue_tx.send_if_modified(|v| {
            if v == q {
                false
            } else {
                v.clone_from(q);
                true
            }
        });
        let p = &self.p;
        self.player_tx.send_if_modified(|v| {
            if v == p {
                false
            } else {
                v.clone_from(p);
                true
            }
        });
        for change in self.pending_changes.drain(..) {
            let _ = self.changes_tx.send(change);
        }
        for event in self.pending_events.drain(..) {
            let _ = self.events_tx.send(event);
        }
    }

    fn finish_listening(&mut self) {
        if let Some(recorder) = &mut self.recorder {
            recorder.finish(Instant::now());
        }
    }

    fn emit(&mut self, event: EngineEvent) {
        self.pending_events.push(event);
    }

    fn request_reconcile(&mut self) {
        self.reconcile_pending = true;
    }

    fn invalidate_load(&mut self) {
        self.finished = None;
        self.copy_switched = None;
        self.generation += 1;
        self.seek_serial += 1;
        self.request_reconcile();
    }

    fn backend_index(&self, kind: BackendKind) -> Option<usize> {
        self.kinds.iter().position(|k| *k == kind)
    }

    fn order_position(&mut self, uid: u64) -> Option<usize> {
        if self.uid_positions_version != Some(self.q.content_version) {
            self.uid_positions = self
                .q
                .order
                .iter()
                .enumerate()
                .map(|(pos, &index)| (self.q.entries[index].uid, pos))
                .collect();
            self.uid_positions_version = Some(self.q.content_version);
        }
        self.uid_positions.get(&uid).copied()
    }

    fn position_ms(&self) -> i64 {
        self.p.position_at(Instant::now())
    }

    fn anchor(&mut self, position: i64, duration: i64) {
        self.p.anchor = PositionAnchor {
            position_ms: position.max(0),
            at: Instant::now(),
        };
        self.p.duration_ms = duration.max(0);
    }

    fn anchor_now(&mut self) {
        let position = self.position_ms();
        self.anchor(position, self.p.duration_ms);
    }

    fn changed(&mut self, origin: ChangeOrigin, content: bool) {
        self.pending_changes.push(EngineChange {
            origin,
            content_changed: content,
        });
        if origin != ChangeOrigin::Restore {
            self.persist_state(content);
        }
        self.periodic_at = self
            .p
            .play_requested
            .then(|| Instant::now() + POSITION_CHECKPOINT_INTERVAL);
        self.schedule_prewarm();
    }

    fn settings_snapshot(&self) -> PlayerSettings {
        PlayerSettings {
            volume: self.p.volume,
            shuffle: self.q.shuffle,
            repeat: self.q.repeat,
            position_ms: self.position_ms(),
            normalization_enabled: self.p.normalization,
            normalization_strict: self.strict,
        }
    }

    fn save_flags(&mut self) {
        let _ = self
            .persist
            .send(PersistMsg::Settings(self.settings_snapshot()));
    }

    fn persist_state(&mut self, content: bool) {
        self.save_flags();
        if content {
            let _ = self.persist.send(PersistMsg::Content);
        } else {
            let uid = self.q.current().map(|e| e.uid);
            let key = (self.q.content_version, uid);
            if self.last_cursor != Some(key) {
                self.last_cursor = Some(key);
                let _ = self.persist.send(PersistMsg::Cursor {
                    uid,
                    version: self.q.content_version,
                });
            }
        }
    }

    fn schedule_prewarm(&mut self) {
        self.prewarm = None;
        if !self.p.play_requested {
            return;
        }
        let Some(active) = &self.active else { return };
        if self.kinds[active.backend] != BackendKind::Local
            || self.backend_index(BackendKind::Spotify).is_none()
        {
            return;
        }
        let Some(cursor) = self.q.cursor_pos() else {
            return;
        };
        let Some(run) = plan_from(&self.q, cursor, self.pending.as_ref()) else {
            return;
        };
        let songs: Vec<(u64, usize)> = run
            .items
            .iter()
            .filter_map(|item| match item {
                PlanItem::Song { uid, order_pos } => Some((*uid, *order_pos)),
                PlanItem::Break { .. } => None,
            })
            .collect();
        let Some(&(_, last_pos)) = songs.last() else {
            return;
        };
        let Some(after) = advanced(&move_to(&self.q, last_pos), Advance::Ended) else {
            return;
        };
        // A block on repeat ONE or a queue on repeat ALL goes back instead of crossing over.
        let Some(next) = after.cursor_pos().filter(|&pos| pos > last_pos) else {
            return;
        };
        let target = after.entry_at(next).uid;
        if after.backend_at(next) != BackendKind::Spotify || Some(target) == self.warmed_uid {
            return;
        }
        let rest: i64 = songs
            .iter()
            .skip(1)
            .map(|&(_, pos)| self.q.entry_at(pos).track.duration_ms.unwrap_or(0))
            .sum();
        let until_boundary = (self.p.duration_ms - self.position_ms()).max(0) + rest;
        let wait = u64::try_from((until_boundary - PREWARM_LEAD_MS).max(0)).unwrap_or(0);
        self.prewarm = Some((Instant::now() + Duration::from_millis(wait), target));
    }

    fn fire_prewarm(&mut self) {
        let Some((_, uid)) = self.prewarm.take() else {
            return;
        };
        self.warmed_uid = Some(uid);
        if let Some(index) = self.backend_index(BackendKind::Spotify) {
            let backend = self.backends[index].clone();
            let origin = self.play_origin;
            tokio::spawn(async move {
                backend.prepare(origin).await;
            });
        }
    }

    // ------------------------------------------------------------------ restore

    async fn restore(&mut self) {
        let loaded = async {
            let saved = self.persistence.load_queue().await?;
            let flags = self.persistence.load_settings().await?;
            Ok::<_, crate::ports::BoxError>((saved, flags))
        }
        .await;
        match loaded {
            Ok((saved, flags)) => {
                self.q = QueueState {
                    shuffle: flags.shuffle,
                    repeat: flags.repeat,
                    ..saved
                };
                self.uid_positions_version = None;
                let current = self.q.current();
                self.p = PlayerState {
                    status: if current.is_none() {
                        PlaybackStateType::Idle
                    } else {
                        PlaybackStateType::Paused
                    },
                    current_uid: current.map(|e| e.uid),
                    duration_ms: current.and_then(|e| e.track.duration_ms).unwrap_or(0),
                    anchor: PositionAnchor {
                        position_ms: flags.position_ms.max(0),
                        at: Instant::now(),
                    },
                    volume: flags.volume.clamp(0, 100),
                    normalization: flags.normalization_enabled,
                    ..PlayerState::default()
                };
                self.strict = flags.normalization_strict;
                self.seek_position = flags.position_ms.max(0);
            }
            Err(e) => {
                self.p.error = Some(format!("Playback restore failed: {e}"));
            }
        }
        self.update_connections();
        self.changed(ChangeOrigin::Restore, false);
        self.enforce_gate();
        self.request_reconcile();
    }

    // ------------------------------------------------------------------ commands

    fn handle(&mut self, command: Command) {
        match command {
            Command::SetQueue {
                tracks,
                links,
                start,
                origin,
                autoplay,
            } => {
                let user = origin == ChangeOrigin::User;
                if origin == ChangeOrigin::Sync
                    && self.break_item.is_none()
                    && !self.is_finished()
                    && let Some(start) = usize::try_from(start).ok()
                    && let Some((next, moved)) =
                        QueueOps::take_over_details(&self.q, &tracks, &links, start)
                {
                    if next != self.q {
                        // The song that plays goes on: only what follows it can change.
                        let before = std::mem::replace(&mut self.q, next);
                        if moved {
                            self.drop_break();
                            self.copy_switched = self.active.as_ref().map(|_| before);
                        }
                        self.emit(EngineEvent::QueueReplaced);
                        self.request_reconcile();
                        self.changed(origin, true);
                    }
                    return;
                }
                let start = Start {
                    index: start,
                    random: autoplay && user,
                    at_block_head: user,
                };
                let next = QueueOps::replace_linked(&self.q, tracks, &links, start, &mut self.rng);
                let preserve_listen = origin == ChangeOrigin::Sync
                    && self.break_item.is_none()
                    && self
                        .q
                        .current()
                        .zip(next.current())
                        .is_some_and(|(before, after)| before.track.same_track(&after.track));
                let position = if preserve_listen {
                    self.position_ms()
                } else {
                    0
                };
                if preserve_listen {
                    if let (Some(recorder), Some(entry)) = (&mut self.recorder, next.current()) {
                        recorder.rebind(entry.uid, &entry.track);
                    }
                } else {
                    self.finish_listening();
                }
                self.drop_break();
                self.q = next;
                self.emit(EngineEvent::QueueReplaced);
                self.select_current(position);
                self.invalidate_load();
                self.transport(autoplay, origin);
                self.changed(origin, true);
            }
            Command::PlayNext(tracks) => {
                if tracks.is_empty() {
                    return;
                }
                // A playing break announces its target, so that block comes first, as if it were
                // the current one.
                let playing_break = self.p.active_break.is_some();
                let announced = self.break_target.filter(|_| playing_break);
                for track in tracks {
                    let pos = announced.and_then(|uid| self.q.order_pos_of_uid(uid));
                    self.q = if pos.is_some() {
                        self.break_added += 1;
                        QueueOps::insert_after(&self.q, pos, self.break_added - 1, track)
                    } else {
                        QueueOps::play_next(&self.q, track)
                    };
                }
                if self.p.current_uid.is_none() {
                    self.select_current(0);
                }
                self.validate_break();
                self.request_reconcile();
                self.changed(ChangeOrigin::User, true);
            }
            Command::JumpToUid(uid) => {
                if self.order_position(uid).is_some() {
                    self.finish_listening();
                    self.finish_break();
                    self.q = QueueOps::start_at_uid(&self.q, uid);
                    self.validate_break();
                    self.select_current(0);
                    self.invalidate_load();
                    self.transport(true, ChangeOrigin::User);
                }
            }
            Command::Play(ChangeOrigin::User) => self.user_play(),
            Command::Play(origin) => self.transport(true, origin),
            Command::Pause(origin) => self.transport(false, origin),
            Command::Toggle if self.p.play_requested => self.transport(false, ChangeOrigin::User),
            Command::Toggle => self.user_play(),
            Command::Next => self.advance(Advance::Skip),
            Command::Previous => self.previous(),
            // What was on the screen can have ended since.
            Command::Seek(_, _, shown @ Some(_)) if shown != self.desired_key() => {}
            Command::Seek(ms, origin, _) => self.seek(ms, origin),
            Command::SetVolume(percent, origin) => {
                self.p.volume = percent.clamp(0, 100);
                self.request_reconcile();
                self.changed(origin, false);
            }
            Command::SetShuffle(on, origin) => {
                // A playing break announces its target, which stays next with what was added after it.
                let announced = self
                    .break_target
                    .filter(|_| self.p.active_break.is_some())
                    .and_then(|uid| self.q.order_pos_of_uid(uid))
                    .map(|pos| self.q.block_end(pos) + 1 + self.break_added);
                let mut next = QueueOps::set_shuffle_after(&self.q, on, announced, &mut self.rng);
                if !on && origin != ChangeOrigin::Sync {
                    // Other devices play the queue in insertion order. One that switched shuffle
                    // off itself has sent its own, which stays.
                    next = QueueOps::take_over_order(next);
                }
                if next != self.q {
                    // The player may already be moving on to this block.
                    self.next_before_shuffle = self
                        .q
                        .cursor_pos()
                        .map(|c| self.q.block_end(c) + 1)
                        .filter(|&pos| on && pos < self.q.order.len())
                        .map(|pos| self.q.entry_at(self.q.block_end(pos)).uid);
                    let content_changed = next.content_version != self.q.content_version;
                    self.q = next;
                    if announced.is_none() {
                        self.break_added = 0;
                    }
                    self.validate_break();
                    self.request_reconcile();
                    self.changed(origin, content_changed);
                }
            }
            Command::SetRepeat(mode, origin) => {
                self.q = QueueOps::set_repeat(&self.q, mode);
                self.request_reconcile();
                self.changed(origin, false);
            }
            Command::SetNormalization { enabled, strict } => {
                self.strict = strict;
                self.p.normalization = enabled;
                self.request_reconcile();
                self.changed(ChangeOrigin::User, false);
            }
            Command::SetPendingBreak(pending) => {
                if let Some(old) = &self.pending
                    && pending.as_ref().is_none_or(|p| p.break_id != old.break_id)
                {
                    let break_id = old.break_id.clone();
                    self.emit(EngineEvent::BreakDropped { break_id });
                }
                self.pending = pending;
                self.validate_break();
                self.request_reconcile();
                self.changed(ChangeOrigin::User, false);
            }
            Command::Flush(done) => {
                self.save_flags();
                let _ = self.persist.send(PersistMsg::Flush(done));
            }
            Command::FinishListening => {
                self.finish_listening();
                self.recorder = None;
            }
        }
    }

    /// Play after the queue has finished is a new start, so it begins at the first playable song
    /// of the last block.
    fn user_play(&mut self) {
        let current = self.q.cursor_pos();
        let skipped = current.is_some_and(|c| self.q.backend_at(c) == BackendKind::Unplayable);
        // Without a loaded run the end was not the player's: see `leave_overtaken`.
        if (self.is_finished() && (self.return_to_block_start() || self.active.is_none()))
            || (skipped && self.gate_reason().is_some())
        {
            self.select_current(0);
            self.invalidate_load();
        }
        self.transport(true, ChangeOrigin::User);
    }

    /// Whether the queue played to its end and neither its content nor the current song changed
    /// since.
    fn is_finished(&self) -> bool {
        self.finished == Some((self.q.content_version, self.q.cursor))
    }

    /// Moves back to the first playable song of the current block; false when no earlier song of
    /// the block can be played.
    fn return_to_block_start(&mut self) -> bool {
        // Past the restart threshold, "previous" never leaves the block.
        let Previous::MoveTo(pos) = QueueOps::previous(&self.q, i64::MAX) else {
            return false;
        };
        self.q = move_to(&self.q, pos);
        true
    }

    fn previous(&mut self) {
        if self.break_item.is_some() {
            self.drop_break();
            self.return_to_block_start();
            self.select_current(0);
            self.invalidate_load();
            self.transport(true, ChangeOrigin::User);
            return;
        }
        match QueueOps::previous(&self.q, self.position_ms()) {
            Previous::SeekToStart => self.seek(0, ChangeOrigin::User),
            Previous::MoveTo(pos) => {
                self.finish_listening();
                self.q = move_to(&self.q, pos);
                self.validate_break();
                self.select_current(0);
                self.invalidate_load();
                self.transport(true, ChangeOrigin::User);
            }
        }
    }

    fn seek(&mut self, ms: i64, origin: ChangeOrigin) {
        let mut position = ms.max(0);
        if self.p.duration_ms > 0 {
            position = position.min(self.p.duration_ms);
        }
        self.seek_position = position;
        self.seek_key = self.desired_key();
        self.anchor(position, self.p.duration_ms);
        self.seek_pending = self.active.is_some();
        self.seek_serial += 1;
        self.request_reconcile();
        self.changed(origin, false);
    }

    fn transport(&mut self, play: bool, origin: ChangeOrigin) {
        let allowed = self.enforce_gate();
        let start = play && allowed;
        tracing::debug!(play, allowed, ?origin, current = ?self.p.current_uid, "transport");
        if start && self.active.as_ref().is_some_and(|a| a.ended) {
            self.seek_position = 0;
            self.anchor(0, self.p.duration_ms);
            self.invalidate_load();
        }
        self.anchor_now();
        if self.p.status == PlaybackStateType::Error {
            self.p.error = None;
        }
        self.p.play_requested = start;
        self.p.status = if start {
            if self.p.status == PlaybackStateType::Playing
                && self
                    .active
                    .as_ref()
                    .is_some_and(|a| a.id == self.generation && a.playing)
            {
                PlaybackStateType::Playing
            } else {
                PlaybackStateType::Buffering
            }
        } else if self.q.current().is_none() {
            PlaybackStateType::Idle
        } else {
            PlaybackStateType::Paused
        };
        if start {
            self.play_origin = origin;
        }
        self.request_reconcile();
        self.changed(origin, false);
    }

    fn advance(&mut self, cause: Advance) {
        let manual = cause == Advance::Skip;
        let intent = manual || self.p.play_requested;
        let target = if self.break_item.is_some() {
            self.break_target.map(|uid| QueueState {
                play_next_offset: self.break_added,
                ..QueueOps::jump_to_uid(&self.q, uid)
            })
        } else {
            advanced(&self.q, cause)
        };
        if target.is_some() || !manual {
            self.finish_listening();
        }
        if self.break_item.is_some() {
            self.finish_break();
        } else if let Some(t) = &target
            && let Some(pending) = &self.pending
            && t.current().map(|e| e.uid) == Some(pending.before_uid)
            && t.cursor > self.q.cursor
        {
            let item = self.pending.take().expect("checked");
            self.break_target = Some(item.before_uid);
            self.break_item = Some(item);
            self.anchor(0, 0);
            self.seek_position = 0;
            self.invalidate_load();
            self.transport(intent, ChangeOrigin::User);
            return;
        }
        let Some(target) = target else {
            if manual {
                return;
            }
            let position = match &self.active {
                Some(a) => self.backends[a.backend].position_ms(),
                None => self.position_ms(),
            };
            self.anchor(position, self.p.duration_ms);
            self.p.play_requested = false;
            self.p.status = PlaybackStateType::Paused;
            if let Some(a) = &mut self.active {
                a.ended = true;
            }
            self.finished = Some((self.q.content_version, self.q.cursor));
            self.request_reconcile();
            self.changed(ChangeOrigin::User, false);
            return;
        };
        self.load_target(target, intent);
    }

    /// Checks the entry at `pos`, which the local player moved on to.
    fn overtaken(&self, pos: usize) -> Overtaken {
        let Some(cursor) = self.q.cursor_pos().filter(|_| self.break_item.is_none()) else {
            return Overtaken::Accept;
        };
        let (start, end) = (self.q.block_start(cursor), self.q.block_end(cursor));
        if start == end || (start..=end).contains(&pos) {
            return Overtaken::Accept;
        }
        match advanced(&move_to(&self.q, end), Advance::Ended) {
            Some(next) if next.cursor_pos() == Some(pos) => Overtaken::Accept,
            Some(next) => Overtaken::Continue(next),
            None => Overtaken::Finished,
        }
    }

    /// Goes back to the copy that was current before, if the player had already left that one for the
    /// song after it, `uid`, when another copy became current.
    fn undo_late_copy_switch(&mut self, uid: u64) {
        let Some(before) = self.copy_switched.take() else {
            return;
        };
        let current = |q: &QueueState| q.current().map(|e| e.uid);
        let next = |q: &QueueState| advanced(q, Advance::Ended).as_ref().and_then(current);
        if before.content_version + 1 == self.q.content_version
            && current(&before) == current(&self.q)
            && next(&before) == Some(uid)
            && next(&self.q) != Some(uid)
        {
            self.q = QueueState {
                content_version: self.q.content_version + 1,
                ..before
            };
        }
    }

    /// Continues where the queue says when the local player moved on to another song; false when
    /// the entry at `pos` is right. Not for Spotify: a song picked on the device is followed.
    fn correct_local_handover(&mut self, pos: usize) -> bool {
        match self.overtaken(pos) {
            Overtaken::Accept => return false,
            Overtaken::Continue(next) => self.load_target(next, self.p.play_requested),
            Overtaken::Finished => self.leave_overtaken(),
        }
        true
    }

    /// Goes where the queue says after the current song, which has ended. The local player already
    /// plays something else there, so its position and length are not those of the current song.
    fn leave_overtaken(&mut self) {
        let duration = match self.p.duration_ms {
            // A break was loaded already.
            0 => self.q.current().and_then(|e| e.track.duration_ms),
            known => Some(known),
        };
        let duration = duration.unwrap_or(0);
        let end = if duration > 0 {
            duration
        } else {
            self.position_ms()
        };
        self.advance(Advance::Ended);
        if self.is_finished() {
            // Drops what the player still reports. The reconciler then stops it.
            self.generation += 1;
            self.seek_position = 0;
            self.anchor(end, duration);
            self.save_flags();
        }
    }

    /// Whether the break `break_id`, which the local player has just started, belongs after the
    /// current song. The queue can have changed as the player moved on.
    fn break_is_next(&self, break_id: &str) -> bool {
        self.pending.as_ref().is_some_and(|pending| {
            pending.break_id == break_id
                && advanced(&self.q, Advance::Ended)
                    .and_then(|q| q.current().map(|e| e.uid))
                    .is_some_and(|uid| uid == pending.before_uid)
        })
    }

    /// Loads `target` from its start.
    fn load_target(&mut self, target: QueueState, play: bool) {
        self.q = target;
        self.validate_break();
        self.select_current(0);
        self.invalidate_load();
        self.transport(play, ChangeOrigin::User);
    }

    /// Moves the cursor to the first playable entry at or after it and resets the position; reports a
    /// skipped or missing playable entry.
    fn select_current(&mut self, position: i64) {
        let before = self.q.current().map(|e| (e.uid, e.track.title.clone()));
        let first = self.q.cursor_pos().and_then(|c| playable_from(&self.q, c));
        if let Some(pos) = first
            && Some(pos) != self.q.cursor_pos()
        {
            self.q = move_to(&self.q, pos);
        }
        let current = self.q.current();
        let current_uid = current.map(|e| e.uid);
        let duration = current.and_then(|e| e.track.duration_ms).unwrap_or(0);
        self.seek_position = position;
        self.p.current_uid = current_uid;
        self.p.active_break = None;
        self.anchor(position, duration);
        self.p.error = match (&before, first) {
            (Some(_), None) => Some("Nothing playable in the queue".to_owned()),
            (Some((uid, title)), Some(_)) if Some(*uid) != current_uid => {
                Some(format!("Can't play \"{title}\""))
            }
            _ => None,
        };
    }

    // ------------------------------------------------------------------ gate & breaks

    fn gate_reason(&self) -> Option<String> {
        let source = self.q.current()?.track.source;
        self.gate
            .disabled_name(source)
            .map(|name| disabled_reason(&name))
    }

    /// Notes which servers are connected, so that paired songs of the others play on without
    /// theirs and songs without an address play when their server can tell it.
    fn update_connections(&mut self) {
        (self.q.disconnected, self.q.connected) = [SourceType::Jellyfin, SourceType::Plex]
            .into_iter()
            .partition(|&source| self.gate.disabled_name(source).is_some());
        self.validate_break();
        if self.p.status == PlaybackStateType::Error
            && self.active.is_none()
            && self
                .q
                .cursor_pos()
                .is_some_and(|pos| self.q.backend_at(pos) != BackendKind::Unplayable)
        {
            // The current song waited for its server.
            self.p.status = PlaybackStateType::Paused;
            self.p.error = None;
        }
    }

    /// Applies the playback gate. Clearing intent makes repeated auth ticks idempotent;
    /// a subsequent player-originated resume is a new intent and must be blocked too.
    fn enforce_gate(&mut self) -> bool {
        let reason = self.gate_reason();
        let pause = reason.is_some() && self.p.play_requested;
        if pause {
            self.anchor_now();
        }
        let allowed = reason.is_none();
        if self.p.disabled_reason != reason || pause {
            self.p.disabled_reason = reason;
            if pause {
                self.p.play_requested = false;
                self.p.status = PlaybackStateType::Paused;
            }
            self.changed(ChangeOrigin::User, false);
        }
        allowed
    }

    fn validate_break(&mut self) {
        let Some(before_uid) = self.pending.as_ref().map(|b| b.before_uid) else {
            return;
        };
        // A break may only play before a block's first playable song, and only while that block is
        // still ahead.
        let valid = self.order_position(before_uid).is_some_and(|pos| {
            let start = self.q.block_start(pos);
            isize::try_from(start).is_ok_and(|s| s > self.q.cursor)
                && playable_from(&self.q, start) == Some(pos)
        });
        if !valid {
            let dropped = self.pending.take().expect("checked");
            self.emit(EngineEvent::BreakDropped {
                break_id: dropped.break_id,
            });
        }
    }

    fn finish_break(&mut self) {
        if let Some(item) = self.break_item.take() {
            self.emit(
                if self
                    .p
                    .active_break
                    .as_ref()
                    .is_some_and(|b| b.break_id == item.break_id)
                {
                    EngineEvent::BreakEnded {
                        break_id: item.break_id,
                    }
                } else {
                    EngineEvent::BreakDropped {
                        break_id: item.break_id,
                    }
                },
            );
        }
        self.break_target = None;
        self.break_added = 0;
        self.p.active_break = None;
    }

    fn drop_break(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.emit(EngineEvent::BreakDropped {
                break_id: pending.break_id,
            });
        }
        self.finish_break();
    }

    // ------------------------------------------------------------------ reconcile

    fn desired_run(&self) -> Option<Run> {
        if let Some(item) = &self.break_item {
            // A break already embedded in a LOCAL timeline remains gapless into its target.
            if let Some(active) = &self.active
                && active.id == self.generation
                && active.run.items.iter().any(|planned| matches!(planned, PlanItem::Break { break_id, .. } if break_id == &item.break_id))
            {
                return Some(active.run.clone());
            }
            return Some(break_run(item));
        }
        let mut run = self
            .q
            .cursor_pos()
            .and_then(|c| plan_from(&self.q, c, self.pending.as_ref()))?;
        if run.kind == BackendKind::Local
            && let Some(active) = &self.active
            && active.id == self.generation
            && let Some(uid) = self.q.current().map(|entry| entry.uid)
            && let Some(current) = active.run.items.iter().position(
                |item| matches!(item, PlanItem::Song { uid: item_uid, .. } if *item_uid == uid),
            )
        {
            let mut history: Vec<_> = active.run.items[..current]
                .iter()
                .rev()
                .filter_map(|item| {
                    if let PlanItem::Song { uid, .. } = item {
                        self.q
                            .order_pos_of_uid(*uid)
                            .map(|order_pos| PlanItem::Song {
                                uid: *uid,
                                order_pos,
                            })
                    } else {
                        None
                    }
                })
                .take(3)
                .collect();
            history.reverse();
            history.extend(run.items);
            history.truncate(self.window_end(&history));
            run.items = history;
        }
        Some(run)
    }

    /// Where to cut `items` so that at most [`DEFAULT_MAX_RUN_ITEMS`] remain, extended to the end
    /// of the block the cut falls in.
    fn window_end(&self, items: &[PlanItem]) -> usize {
        let Some(PlanItem::Song { order_pos, .. }) = items.get(DEFAULT_MAX_RUN_ITEMS - 1) else {
            return DEFAULT_MAX_RUN_ITEMS;
        };
        let block_end = self.q.block_end(*order_pos);
        let rest = items[DEFAULT_MAX_RUN_ITEMS..].iter();
        DEFAULT_MAX_RUN_ITEMS
            + rest
                .take_while(
                    |item| matches!(item, PlanItem::Song { order_pos, .. } if *order_pos <= block_end),
                )
                .count()
    }

    fn desired_key(&self) -> Option<ItemKey> {
        match &self.break_item {
            Some(item) => Some(ItemKey::Break(item.break_id.clone())),
            None => self.q.current().map(|e| ItemKey::Song(e.uid)),
        }
    }

    fn effective_volume(&self) -> i32 {
        let source = if self.break_item.is_some() {
            SourceType::All
        } else {
            self.q.current().map_or(SourceType::All, |e| e.track.source)
        };
        volume_normalization::effective(self.p.volume, source, self.p.normalization)
    }

    /// The item that repeats alone.
    fn desired_repeat(&self) -> Option<ItemKey> {
        (QueueOps::loops_current_song(&self.q) && self.break_item.is_none())
            .then(|| self.desired_key())
            .flatten()
    }

    fn backend_run(&self, run: &Run) -> BackendRun {
        let mut block = 0..0;
        let mut block_end_uid = None;
        BackendRun {
            kind: run.kind,
            items: run
                .items
                .iter()
                .map(|item| match item {
                    PlanItem::Song { uid, order_pos } => {
                        if !block.contains(order_pos) {
                            let start = self.q.block_start(*order_pos);
                            let end = self.q.block_end(*order_pos);
                            block = start..end + 1;
                            block_end_uid = (start != end).then(|| self.q.entry_at(end).uid);
                        }
                        RunItem::Song {
                            uid: *uid,
                            track: self.q.entry_at(*order_pos).track.clone(),
                            block_end_uid,
                        }
                    }
                    PlanItem::Break { break_id, path } => RunItem::Break {
                        break_id: break_id.clone(),
                        path: path.clone(),
                    },
                })
                .collect(),
        }
    }

    /// Runs reconcile steps until one issues a backend command (returned) or nothing differs.
    fn drive(&mut self) -> Option<Op> {
        while self.reconcile_pending {
            if let Some(op) = self.step() {
                return Some(op);
            }
            self.reconcile_pending = false;
        }
        None
    }

    /// One level-triggered comparison of desired vs applied state; returns the next command.
    fn step(&mut self) -> Option<Op> {
        let run = self.desired_run();
        let key = self.desired_key();
        let backend = run.as_ref().and_then(|r| self.backend_index(r.kind));
        let (Some(run), Some(key), Some(index)) = (run.clone(), key, backend) else {
            if let Some(old) = self.active.take()
                && !old.stopped
            {
                let b = self.backends[old.backend].clone();
                return Some(Box::pin(async move { b.stop().await }));
            }
            let has_current = self.q.current().is_some();
            self.p.play_requested = false;
            self.p.status = if has_current {
                PlaybackStateType::Error
            } else {
                PlaybackStateType::Idle
            };
            self.p.error = if !has_current {
                None
            } else if run.is_some_and(|r| r.kind == BackendKind::Spotify) {
                Some("Spotify playback is not available in this build".to_owned())
            } else {
                Some("Nothing playable in the queue".to_owned())
            };
            self.changed(ChangeOrigin::User, false);
            return None;
        };
        self.enforce_gate();
        let requested = self.p.play_requested;
        let seek = self.seek_serial;
        let volume = self.effective_volume();
        let repeat = self.desired_repeat();
        let normalization = self.p.normalization;
        let needs_load = self
            .active
            .as_ref()
            .is_none_or(|a| a.backend != index || a.id != self.generation || a.key != key);
        if needs_load {
            // While its server is not connected the player could only fail to open the song.
            let waits = self.break_item.is_none()
                && self
                    .q
                    .cursor_pos()
                    .is_some_and(|pos| self.q.waits_for_server(pos));
            if !requested && (waits || self.is_finished()) {
                let old = self.active.take().filter(|a| !a.stopped)?;
                let b = self.backends[old.backend].clone();
                return Some(Box::pin(async move { b.stop().await }));
            }
            if let Some(a) = &mut self.active
                && a.backend != index
                && !a.stopped
            {
                a.stopped = true;
                let b = self.backends[a.backend].clone();
                return Some(Box::pin(async move { b.stop().await }));
            }
            // Restore is local-only: nothing loads (not even a paused Spotify run) until Play.
            if !requested && self.active.is_none() {
                return None;
            }
            self.finished = None;
            self.generation += 1;
            let id = self.generation;
            let backend_run = self.backend_run(&run);
            tracing::info!(load_id = id, backend = ?self.kinds[index], items = run.items.len(), playing = requested, "loading run");
            self.active = Some(Applied {
                id,
                backend: index,
                run,
                key,
                playing: requested,
                seek,
                volume,
                repeat: repeat.clone(),
                normalization,
                ended: false,
                stopped: false,
            });
            let b = self.backends[index].clone();
            let position = self.seek_position;
            let origin = self.play_origin;
            return Some(Box::pin(async move {
                b.set_volume(volume).await;
                b.set_repeat_one(repeat).await;
                b.set_normalization(normalization).await;
                b.load(id, backend_run, 0, position, requested, origin)
                    .await;
            }));
        }
        let b = self.backends[index].clone();
        let backend_run = {
            let a = self.active.as_ref().expect("loaded");
            (a.run != run).then(|| self.backend_run(&run))
        };
        let a = self.active.as_mut().expect("loaded");
        if let Some(backend_run) = backend_run {
            a.run = run;
            let id = a.id;
            if self.copy_switched.is_some() {
                return Some(Box::pin(async move {
                    b.switch_copy(id, backend_run, key).await;
                }));
            }
            return Some(Box::pin(async move {
                b.update_upcoming(id, backend_run, key).await;
            }));
        }
        if a.seek != seek {
            a.seek = seek;
            let position = self.seek_position;
            // A seek in a song that has ended since is dropped.
            if self.seek_key.as_ref() == Some(&key) {
                return Some(Box::pin(async move { b.seek_to(key, position).await }));
            }
            self.seek_pending = false;
        }
        if a.playing != requested {
            a.playing = requested;
            let origin = self.play_origin;
            return Some(if requested {
                Box::pin(async move { b.play(origin).await })
            } else {
                Box::pin(async move { b.pause().await })
            });
        }
        if a.volume != volume {
            a.volume = volume;
            return Some(Box::pin(async move { b.set_volume(volume).await }));
        }
        if a.repeat != repeat {
            a.repeat.clone_from(&repeat);
            return Some(Box::pin(async move { b.set_repeat_one(repeat).await }));
        }
        if a.normalization != normalization {
            a.normalization = normalization;
            return Some(Box::pin(
                async move { b.set_normalization(normalization).await },
            ));
        }
        None
    }

    // ------------------------------------------------------------------ backend events

    fn on_backend_event(&mut self, index: usize, event: BackendEvent) {
        tracing::debug!(backend = ?self.kinds[index], ?event, "backend event");
        let Some(applied) = &self.active else { return };
        let load_id = event.load_id();
        if load_id != self.generation || load_id != applied.id || index != applied.backend {
            tracing::debug!(
                load_id,
                current = self.generation,
                "dropped stale backend event"
            );
            return;
        }
        let backend = self.backends[index].clone();
        let mut content_changed = false;
        match event {
            BackendEvent::ItemStarted {
                key: ItemKey::Song(uid),
                ..
            } => {
                self.undo_late_copy_switch(uid);
                let Some(mut pos) = self.order_position(uid) else {
                    return;
                };
                if self.kinds[index] == BackendKind::Local && self.correct_local_handover(pos) {
                    return;
                }
                let shuffled = self.next_before_shuffle.take()
                    == Some(self.q.entry_at(self.q.block_end(pos)).uid);
                let deferred = if self.break_item.is_none() {
                    QueueOps::start_overtaking_block(&mut self.q, pos, shuffled)
                } else {
                    0
                };
                pos -= deferred;
                content_changed = deferred != 0;
                let still_next = deferred != 0 && self.q.play_next_offset == deferred;
                let same_item = self.p.current_uid == Some(uid);
                let skipped = usize::try_from(self.q.cursor + 1)
                    .ok()
                    .and_then(|from| {
                        (from..pos).find(|&i| self.q.backend_at(i) == BackendKind::Unplayable)
                    })
                    .map(|i| format!("Can't play \"{}\"", self.q.entry_at(i).track.title));
                let added = if still_next {
                    deferred
                } else {
                    self.break_added
                };
                if self.break_item.is_some() {
                    self.finish_break();
                }
                if self.q.cursor_pos() != Some(pos) {
                    self.q = move_to(&self.q, pos);
                    if added > 0 {
                        self.q.play_next_offset = added;
                    }
                }
                if let Some(a) = &mut self.active {
                    a.key = ItemKey::Song(uid);
                }
                let playing = self.p.status == PlaybackStateType::Playing;
                self.p.current_uid = Some(uid);
                self.p.active_break = None;
                self.p.error = if playing {
                    None
                } else if same_item {
                    skipped.or_else(|| self.p.error.take())
                } else {
                    skipped
                };
                let duration = match backend.duration_ms() {
                    d if d > 0 => d,
                    _ => self
                        .q
                        .current()
                        .and_then(|e| e.track.duration_ms)
                        .unwrap_or(0),
                };
                self.anchor(backend.position_ms(), duration);
                self.validate_break();
                self.emit(EngineEvent::ItemStarted {
                    uid,
                    order_pos: pos,
                });
                self.request_reconcile();
            }
            BackendEvent::ItemStarted {
                key: ItemKey::Break(break_id),
                ..
            } => {
                if self.break_item.is_none() {
                    if !self.break_is_next(&break_id) {
                        if let Some(old) = self.pending.take_if(|p| p.break_id == break_id) {
                            self.emit(EngineEvent::BreakDropped {
                                break_id: old.break_id,
                            });
                        }
                        self.leave_overtaken();
                        return;
                    }
                    let item = self.pending.take().expect("checked");
                    self.break_target = Some(item.before_uid);
                    self.break_item = Some(item);
                }
                if self
                    .break_item
                    .as_ref()
                    .is_none_or(|b| b.break_id != break_id)
                {
                    return;
                }
                let first = self.p.active_break.is_none();
                // A song can have been added since this break was loaded for the end of a run or a
                // skip, both of which lead to the next block.
                let next = advanced(&self.q, Advance::Skip);
                let next = next.and_then(|q| q.current().map(|e| e.uid));
                if first && next != self.break_target {
                    self.finish_break();
                    if next.is_some() {
                        self.advance(Advance::Skip);
                    } else {
                        self.leave_overtaken();
                    }
                    return;
                }
                if let Some(a) = &mut self.active {
                    a.key = ItemKey::Break(break_id.clone());
                }
                self.p.active_break = Some(ActiveBreak {
                    break_id: break_id.clone(),
                    duration_ms: backend.duration_ms(),
                });
                self.anchor(backend.position_ms(), backend.duration_ms());
                if first {
                    self.emit(EngineEvent::BreakStarted { break_id });
                }
                self.request_reconcile();
            }
            BackendEvent::PlayingChanged {
                is_playing,
                buffering,
                by_player,
                ..
            } => {
                if !by_player && !self.p.play_requested && (is_playing || buffering) {
                    return;
                }
                self.anchor(backend.position_ms(), backend.duration_ms());
                let intent = if by_player {
                    is_playing || buffering
                } else {
                    self.p.play_requested
                };
                self.p.status =
                    if self.p.status == PlaybackStateType::Error && !is_playing && !buffering {
                        PlaybackStateType::Error
                    } else if is_playing {
                        PlaybackStateType::Playing
                    } else if buffering || intent {
                        PlaybackStateType::Buffering
                    } else {
                        PlaybackStateType::Paused
                    };
                self.p.play_requested = intent;
                if is_playing {
                    self.p.error = None;
                }
                if let Some(a) = &mut self.active {
                    a.playing = intent;
                }
                self.enforce_gate();
                self.request_reconcile();
            }
            BackendEvent::ItemRepeated { .. } => {
                self.finish_listening();
                self.anchor(backend.position_ms(), self.p.duration_ms);
                if let (Some(uid), Some(order_pos)) = (self.p.current_uid, self.q.cursor_pos()) {
                    self.emit(EngineEvent::ItemStarted { uid, order_pos });
                }
            }
            BackendEvent::PositionDiscontinuity {
                position_ms,
                duration_ms,
                ..
            } => {
                self.anchor(position_ms, duration_ms);
            }
            BackendEvent::RunEnded { .. } => {
                if applied.ended {
                    return;
                }
                if self.seek_pending && self.seek_key == self.desired_key() {
                    // The user went back in the song before the player knew that it had ended.
                    self.invalidate_load();
                    return;
                }
                self.advance(Advance::Ended);
                return;
            }
            BackendEvent::Error { key, message, .. } => {
                tracing::warn!(backend = ?self.kinds[index], ?key, %message, "playback backend error");
                let uid = match key {
                    Some(ItemKey::Song(uid)) => Some(uid),
                    _ => None,
                };
                if self.kinds[index] == BackendKind::Local
                    && let Some(uid) = uid
                    && let Some(position) = self.order_position(uid)
                {
                    if self.correct_local_handover(position) {
                        return;
                    }
                    // Decoder look-ahead can fail before the target's ItemStarted marker.
                    // Skip that failed occurrence, not the preceding audible song.
                    self.q = move_to(&self.q, position);
                    self.p.current_uid = Some(uid);
                }
                let has_next =
                    self.break_target.is_some() || advanced(&self.q, Advance::Failed).is_some();
                self.emit(EngineEvent::Error {
                    uid,
                    message: message.clone(),
                });
                if self.kinds[index] == BackendKind::Local && has_next && self.p.play_requested {
                    self.advance(Advance::Failed);
                } else {
                    if let Some(a) = &mut self.active {
                        a.ended = true;
                    }
                    self.p.status = PlaybackStateType::Error;
                    self.p.play_requested = false;
                    self.p.error = Some(message);
                    self.request_reconcile();
                }
            }
        }
        self.changed(ChangeOrigin::User, content_changed);
    }
}
