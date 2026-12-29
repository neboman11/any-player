mod support;
use ap_model::{
    BackendKind, PendingBreak, PlaybackStateType, QueueOps, QueueState, RepeatMode, SourceType,
    Start, Track,
};
use ap_playback::{
    Backend, BackendEvent, BackendRun, ChangeOrigin, Engine, EngineDeps, EngineEvent, ItemKey,
    ListeningEvent, RunItem,
};
use async_trait::async_trait;
use std::collections::BTreeSet;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering},
};
use support::{Gate, Memory, settle, track};
use tokio::sync::broadcast;
fn song_ids(items: &[RunItem]) -> Vec<String> {
    let songs = items.iter().filter_map(|item| match item {
        RunItem::Song { track, .. } => Some(track.id.clone()),
        RunItem::Break { .. } => None,
    });
    songs.collect()
}
struct Fake {
    kind: BackendKind,
    tx: broadcast::Sender<BackendEvent>,
    calls: Arc<Mutex<Vec<String>>>,
    loads: Mutex<Vec<(u64, BackendRun, i64)>>,
    position: AtomicI64,
    duration: AtomicI64,
    upcoming: Mutex<Vec<BackendRun>>,
    held: Mutex<Vec<RunItem>>,
    block_load: Mutex<Option<Arc<tokio::sync::Notify>>>,
    repeat: AtomicBool,
    prepares: AtomicUsize,
}
impl Fake {
    fn new(kind: BackendKind, calls: Arc<Mutex<Vec<String>>>) -> Arc<Self> {
        let (tx, _) = broadcast::channel(256);
        Arc::new(Self {
            kind,
            tx,
            calls,
            loads: Mutex::new(vec![]),
            position: AtomicI64::new(0),
            duration: AtomicI64::new(60_000),
            upcoming: Mutex::new(vec![]),
            held: Mutex::new(vec![]),
            block_load: Mutex::new(None),
            repeat: AtomicBool::new(false),
            prepares: AtomicUsize::new(0),
        })
    }
    fn event(&self, e: BackendEvent) {
        self.tx.send(e).unwrap();
    }
    fn latest(&self) -> (u64, BackendRun, i64) {
        self.loads.lock().unwrap().last().unwrap().clone()
    }
    /// Track ids of the run the backend holds now: the last load or a later update.
    fn songs(&self) -> Vec<String> {
        song_ids(&self.held.lock().unwrap())
    }
    /// The first song of every load.
    fn loaded_first(&self) -> Vec<String> {
        let loads = self.loads.lock().unwrap();
        loads
            .iter()
            .map(|l| song_ids(&l.1.items)[0].clone())
            .collect()
    }
    fn load_count(&self) -> usize {
        self.loads.lock().unwrap().len()
    }
}
#[async_trait]
impl Backend for Fake {
    fn kind(&self) -> BackendKind {
        self.kind
    }
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.tx.subscribe()
    }
    async fn load(
        &self,
        id: u64,
        run: BackendRun,
        _: usize,
        pos: i64,
        play: bool,
        _: ChangeOrigin,
    ) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("load:{:?}", self.kind));
        self.position.store(pos, Ordering::Relaxed);
        self.held.lock().unwrap().clone_from(&run.items);
        self.loads.lock().unwrap().push((id, run.clone(), pos));
        let barrier = self.block_load.lock().unwrap().take();
        if let Some(barrier) = barrier {
            barrier.notified().await;
        }
        self.event(BackendEvent::ItemStarted {
            load_id: id,
            key: run.items[0].key(),
        });
        self.event(BackendEvent::PlayingChanged {
            load_id: id,
            is_playing: play,
            buffering: false,
            by_player: false,
        });
    }
    async fn update_upcoming(&self, _: u64, run: BackendRun, _: ItemKey) {
        self.held.lock().unwrap().clone_from(&run.items);
        self.upcoming.lock().unwrap().push(run);
    }
    async fn seek_to_item(&self, _: ItemKey, pos: i64) {
        self.position.store(pos, Ordering::Relaxed);
    }
    async fn play(&self, _: ChangeOrigin) {
        self.calls.lock().unwrap().push("play".into());
    }
    async fn pause(&self) {
        self.calls.lock().unwrap().push("pause".into());
    }
    async fn seek_to(&self, _: ItemKey, pos: i64) {
        self.position.store(pos, Ordering::Relaxed);
    }
    async fn set_volume(&self, _: i32) {}
    async fn set_repeat_one(&self, song: Option<ItemKey>) {
        self.repeat.store(song.is_some(), Ordering::Relaxed);
    }
    async fn prepare(&self, _: ChangeOrigin) -> bool {
        self.prepares.fetch_add(1, Ordering::Relaxed);
        true
    }
    async fn stop(&self) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("stop:{:?}", self.kind));
    }
    fn position_ms(&self) -> i64 {
        self.position.load(Ordering::Relaxed)
    }
    fn duration_ms(&self) -> i64 {
        self.duration.load(Ordering::Relaxed)
    }
}
struct Rig {
    engine: Engine,
    listening: tokio::sync::mpsc::UnboundedReceiver<ListeningEvent>,
    local: Arc<Fake>,
    spotify: Arc<Fake>,
    memory: Arc<Memory>,
    gate: Arc<Gate>,
    calls: Arc<Mutex<Vec<String>>>,
}
impl Rig {
    async fn new(memory: Arc<Memory>) -> Self {
        Self::build(memory, |_| {}).await
    }
    /// `prepare` runs before the engine restores its state.
    async fn build(memory: Arc<Memory>, prepare: impl FnOnce(&Gate)) -> Self {
        let calls = Arc::default();
        let local = Fake::new(BackendKind::Local, Arc::clone(&calls));
        let spotify = Fake::new(BackendKind::Spotify, Arc::clone(&calls));
        let gate = Gate::new();
        prepare(&gate);
        let (engine, listening) = Engine::spawn_recording(EngineDeps {
            backends: vec![local.clone(), spotify.clone()],
            persistence: memory.clone(),
            gate: gate.clone(),
        });
        engine.await_restored().await;
        settle().await;
        Self {
            engine,
            listening,
            local,
            spotify,
            memory,
            gate,
            calls,
        }
    }
    async fn queue(&self) {
        self.engine.set_queue(
            vec![
                track("a", SourceType::Jellyfin),
                track("b", SourceType::Plex),
            ],
            0,
            ChangeOrigin::User,
            true,
        );
        settle().await;
    }
}
async fn listen_for(seconds: u64) {
    tokio::time::advance(std::time::Duration::from_secs(seconds)).await;
    settle().await;
}

async fn final_listens(rig: &mut Rig) -> Vec<u128> {
    rig.engine.finish_listening();
    let mut listens = Vec::new();
    while let Some(play) = rig.listening.recv().await {
        if play.finalized {
            listens.push(play.listened.as_millis());
        }
    }
    listens
}

#[tokio::test(start_paused = true)]
async fn same_entry_repeat_one_and_repeat_all_count_as_separate_plays() {
    for repeat in [RepeatMode::One, RepeatMode::All] {
        let mut rig = Rig::new(Arc::default()).await;
        rig.engine.set_repeat(repeat, ChangeOrigin::User);
        rig.engine.set_queue(
            vec![track("song", SourceType::Plex)],
            0,
            ChangeOrigin::User,
            true,
        );
        settle().await;
        listen_for(30).await;
        let (load_id, _, _) = rig.local.latest();
        rig.local.event(if repeat == RepeatMode::One {
            BackendEvent::ItemRepeated { load_id }
        } else {
            BackendEvent::RunEnded { load_id }
        });
        settle().await;
        listen_for(30).await;
        assert_eq!(final_listens(&mut rig).await, [30_000, 30_000]);
    }
}

#[tokio::test(start_paused = true)]
async fn backend_reload_and_same_song_sync_replacement_preserve_one_listen() {
    for source in [SourceType::Plex, SourceType::Spotify] {
        let mut rig = Rig::new(Arc::default()).await;
        let song = track("aaAaBbBbCcCcDdDdEeEe12", source);
        rig.engine
            .set_queue(vec![song.clone()], 0, ChangeOrigin::User, true);
        settle().await;
        listen_for(16).await;
        let backend = if source == SourceType::Spotify {
            &rig.spotify
        } else {
            &rig.local
        };
        let (load_id, _, _) = backend.latest();
        let uid = rig.engine.player().borrow().current_uid.unwrap();
        backend.position.store(16_000, Ordering::Relaxed);
        backend.event(BackendEvent::PlayingChanged {
            load_id,
            is_playing: false,
            buffering: true,
            by_player: false,
        });
        settle().await;
        listen_for(5).await;
        backend.event(BackendEvent::ItemStarted {
            load_id,
            key: ItemKey::Song(uid),
        });
        backend.event(BackendEvent::PlayingChanged {
            load_id,
            is_playing: true,
            buffering: false,
            by_player: false,
        });
        settle().await;
        listen_for(15).await;
        rig.engine.set_queue(
            vec![song, track("other", SourceType::Plex)],
            0,
            ChangeOrigin::Sync,
            true,
        );
        settle().await;
        assert_ne!(rig.engine.player().borrow().current_uid, Some(uid));
        listen_for(15).await;
        assert_eq!(final_listens(&mut rig).await, [46_000]);
    }
}

#[tokio::test(start_paused = true)]
async fn paused_restore_first_play_keeps_position() {
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = QueueOps::replace(
        &ap_model::QueueState::default(),
        vec![track("a", SourceType::Plex)],
        0,
        &mut rand::rng(),
        false,
    );
    memory.settings.lock().unwrap().position_ms = 12_345;
    let r = Rig::new(memory).await;
    assert!(r.local.loads.lock().unwrap().is_empty());
    assert_eq!(r.engine.player().borrow().status, PlaybackStateType::Paused);
    r.engine.play(ChangeOrigin::User);
    settle().await;
    assert_eq!(r.local.latest().2, 12_345);
}
#[tokio::test(start_paused = true)]
async fn stale_events_cannot_advance_new_queue() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    let old = r.local.latest().0;
    r.engine.next();
    settle().await;
    let uid = r.engine.player().borrow().current_uid;
    r.local.event(BackendEvent::RunEnded { load_id: old });
    settle().await;
    assert_eq!(r.engine.player().borrow().current_uid, uid);
}
#[tokio::test(start_paused = true)]
async fn stops_old_backend_before_new_load() {
    let r = Rig::new(Arc::default()).await;
    r.engine.set_queue(
        vec![
            track("a", SourceType::Plex),
            track("0123456789012345678901", SourceType::Spotify),
        ],
        0,
        ChangeOrigin::User,
        true,
    );
    settle().await;
    r.engine.next();
    settle().await;
    let calls = r.calls.lock().unwrap();
    let stop = calls.iter().position(|c| c == "stop:Local").unwrap();
    let load = calls.iter().position(|c| c == "load:Spotify").unwrap();
    assert!(stop < load);
    assert_eq!(r.spotify.loads.lock().unwrap().len(), 1);
}
#[tokio::test(start_paused = true)]
async fn gate_blocks_every_play_origin_and_allows_next() {
    let r = Rig::new(Arc::default()).await;
    *r.gate.disabled.lock().unwrap() = Some("Plex".into());
    r.queue().await;
    for origin in [
        ChangeOrigin::User,
        ChangeOrigin::Sync,
        ChangeOrigin::Restore,
    ] {
        r.engine.play(origin);
        r.engine.toggle();
        settle().await;
        assert!(!r.engine.player().borrow().play_requested);
    }
    assert!(r.local.loads.lock().unwrap().is_empty());
    assert_eq!(
        r.engine.player().borrow().disabled_reason.as_deref(),
        Some(
            "Playback disabled: Plex is not configured/authenticated for this app. Reconnect it in Settings. Next/Previous still works."
        )
    );
    let uid = r.engine.player().borrow().current_uid;
    r.engine.next();
    settle().await;
    assert_ne!(r.engine.player().borrow().current_uid, uid);
}
#[tokio::test(start_paused = true)]
async fn player_pause_becomes_intent() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    r.local.event(BackendEvent::PlayingChanged {
        load_id: r.local.latest().0,
        is_playing: false,
        buffering: false,
        by_player: true,
    });
    settle().await;
    assert!(!r.engine.player().borrow().play_requested);
    assert!(!r.calls.lock().unwrap().iter().any(|c| c == "play"));
}
#[tokio::test(start_paused = true)]
async fn internal_advance_and_repeat_all() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    let first = r.engine.player().borrow().current_uid;
    r.engine.set_repeat(RepeatMode::All, ChangeOrigin::User);
    r.engine.next();
    settle().await;
    r.local.event(BackendEvent::RunEnded {
        load_id: r.local.latest().0,
    });
    settle().await;
    assert_eq!(r.engine.player().borrow().current_uid, first);
    assert!(r.engine.player().borrow().play_requested);
}
#[tokio::test(start_paused = true)]
async fn previous_after_three_seconds_seeks_without_moving() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    r.engine.next();
    settle().await;
    let uid = r.engine.player().borrow().current_uid;
    r.engine.seek(3_001, ChangeOrigin::User);
    r.engine.previous();
    settle().await;
    assert_eq!(r.engine.player().borrow().current_uid, uid);
    assert_eq!(r.local.position_ms(), 0);
    r.engine.previous();
    settle().await;
    assert_ne!(r.engine.player().borrow().current_uid, uid);
}
#[tokio::test(start_paused = true)]
async fn content_debounce_cursor_versions_and_checkpoint() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    tokio::time::advance(std::time::Duration::from_millis(499)).await;
    settle().await;
    assert!(r.memory.writes.lock().unwrap().is_empty());
    tokio::time::advance(std::time::Duration::from_millis(1)).await;
    settle().await;
    assert_eq!(r.memory.writes.lock().unwrap().len(), 1);
    r.engine.next();
    settle().await;
    let version = r.engine.queue().borrow().content_version;
    assert!(
        r.memory
            .cursors
            .lock()
            .unwrap()
            .iter()
            .any(|(_, v)| *v == version)
    );
    tokio::time::advance(std::time::Duration::from_secs(15)).await;
    settle().await;
    assert!(r.memory.settings.lock().unwrap().position_ms >= 15_000);
}
#[tokio::test(start_paused = true)]
async fn jump_drops_break_without_playing_it() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    let target = r.engine.queue().borrow().entries[1].uid;
    let mut events = r.engine.events();
    r.engine.set_pending_break(Some(PendingBreak {
        before_uid: target,
        break_id: "break".into(),
        path: "/tmp/break.wav".into(),
    }));
    r.engine.jump_to_uid(target);
    settle().await;
    let received = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(received.contains(&EngineEvent::BreakDropped {
        break_id: "break".into()
    }));
    assert!(
        !received
            .iter()
            .any(|e| matches!(e, EngineEvent::BreakStarted { .. }))
    );
}
#[tokio::test(start_paused = true)]
async fn break_cursor_stays_previous_and_previous_restarts_song() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    let previous = r.engine.player().borrow().current_uid;
    let target = r.engine.queue().borrow().entries[1].uid;
    let mut events = r.engine.events();
    r.engine.set_pending_break(Some(PendingBreak {
        before_uid: target,
        break_id: "break".into(),
        path: "/tmp/break.wav".into(),
    }));
    r.engine.next();
    settle().await;
    assert_eq!(r.engine.player().borrow().current_uid, previous);
    assert!(r.engine.player().borrow().active_break.is_some());
    r.engine.previous();
    settle().await;
    assert_eq!(r.engine.player().borrow().current_uid, previous);
    assert!(r.engine.player().borrow().active_break.is_none());
    let received = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(received.contains(&EngineEvent::BreakEnded {
        break_id: "break".into()
    }));
    assert!(!received.contains(&EngineEvent::BreakDropped {
        break_id: "break".into()
    }));
}
#[tokio::test(start_paused = true)]
async fn local_errors_skip_and_terminal_error_stops() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    let uid = r.engine.player().borrow().current_uid;
    r.local.event(BackendEvent::Error {
        load_id: r.local.latest().0,
        key: uid.map(ItemKey::Song),
        message: "bad audio".into(),
    });
    settle().await;
    assert_ne!(r.engine.player().borrow().current_uid, uid);
    r.local.event(BackendEvent::Error {
        load_id: r.local.latest().0,
        key: None,
        message: "bad audio".into(),
    });
    settle().await;
    assert_eq!(r.engine.player().borrow().status, PlaybackStateType::Error);
}

#[tokio::test(start_paused = true)]
async fn in_flight_load_completes_and_latest_intent_wins() {
    let r = Rig::new(Arc::default()).await;
    let barrier = Arc::new(tokio::sync::Notify::new());
    *r.local.block_load.lock().unwrap() = Some(barrier.clone());
    r.queue().await;
    let stale = r.local.latest().0;
    r.engine.set_queue(
        vec![track("replacement", SourceType::Plex)],
        0,
        ChangeOrigin::Sync,
        true,
    );
    r.engine.pause(ChangeOrigin::User);
    settle().await;
    assert_eq!(r.local.loads.lock().unwrap().len(), 1);
    barrier.notify_one();
    settle().await;
    assert_eq!(r.local.loads.lock().unwrap().len(), 2);
    assert!(r.local.latest().0 > stale);
    assert!(!r.engine.player().borrow().play_requested);
    assert_eq!(
        r.engine.queue().borrow().current().unwrap().track.id,
        "replacement"
    );
}

#[tokio::test(start_paused = true)]
async fn local_run_slides_and_retains_at_most_three_history_items() {
    let r = Rig::new(Arc::default()).await;
    r.engine.set_queue(
        (0..70)
            .map(|i| track(&format!("song{i}"), SourceType::Plex))
            .collect(),
        0,
        ChangeOrigin::User,
        true,
    );
    settle().await;
    let id = r.local.latest().0;
    let entries = r.engine.queue().borrow().entries.clone();
    for entry in entries.iter().take(10).skip(1) {
        r.local.event(BackendEvent::ItemStarted {
            load_id: id,
            key: ItemKey::Song(entry.uid),
        });
        settle().await;
    }
    let updates = r.local.upcoming.lock().unwrap();
    let latest = updates.last().unwrap();
    assert_eq!(latest.items.len(), 50);
    assert_eq!(latest.items[3].key(), ItemKey::Song(entries[9].uid));
    assert_eq!(r.local.loads.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn embedded_break_is_delivered_once_and_keeps_gapless_run() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    let target = r.engine.queue().borrow().entries[1].uid;
    let previous = r.engine.player().borrow().current_uid;
    let mut events = r.engine.events();
    r.engine.set_pending_break(Some(PendingBreak {
        before_uid: target,
        break_id: "embedded".into(),
        path: "/tmp/embedded.wav".into(),
    }));
    settle().await;
    let id = r.local.latest().0;
    for _ in 0..2 {
        r.local.event(BackendEvent::ItemStarted {
            load_id: id,
            key: ItemKey::Break("embedded".into()),
        });
        settle().await;
    }
    assert_eq!(r.engine.player().borrow().current_uid, previous);
    assert_eq!(r.local.loads.lock().unwrap().len(), 1);
    r.local.event(BackendEvent::ItemStarted {
        load_id: id,
        key: ItemKey::Song(target),
    });
    settle().await;
    let events = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EngineEvent::BreakStarted { .. }))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, EngineEvent::BreakEnded { .. }))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, EngineEvent::BreakDropped { .. }))
    );
    assert_eq!(r.engine.player().borrow().current_uid, Some(target));
}

#[tokio::test(start_paused = true)]
async fn gate_cannot_be_bypassed_by_external_resume_after_auto_pause() {
    let r = Rig::new(Arc::default()).await;
    r.queue().await;
    *r.gate.disabled.lock().unwrap() = Some("Plex".into());
    r.gate.tx.send(()).unwrap();
    settle().await;
    assert!(!r.engine.player().borrow().play_requested);
    let pauses = r
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| *call == "pause")
        .count();
    for _ in 0..3 {
        r.gate.tx.send(()).unwrap();
        settle().await;
    }
    assert_eq!(
        r.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "pause")
            .count(),
        pauses
    );
    r.local.event(BackendEvent::PlayingChanged {
        load_id: r.local.latest().0,
        is_playing: true,
        buffering: false,
        by_player: true,
    });
    settle().await;
    assert!(!r.engine.player().borrow().play_requested);
    assert_eq!(r.engine.player().borrow().status, PlaybackStateType::Paused);
    assert_eq!(
        r.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| *call == "pause")
            .count(),
        pauses + 1
    );
}

const SPOTIFY_ID: &str = "0123456789012345678901";

fn local(id: &str) -> Track {
    track(id, SourceType::Plex)
}
/// Belongs to no server that could tell its stream address.
fn unplayable(id: &str) -> Track {
    Track {
        url: None,
        ..track(id, SourceType::Custom)
    }
}
fn songs<const N: usize>(ids: [&str; N]) -> Vec<Track> {
    ids.into_iter().map(local).collect()
}
fn saved(tracks: Vec<Track>, links: &[usize], cursor: isize) -> QueueState {
    let start = Start {
        index: cursor,
        random: false,
        at_block_head: false,
    };
    let links = links.iter().copied().collect();
    QueueOps::replace_linked(
        &QueueState::default(),
        tracks,
        &links,
        start,
        &mut rand::rng(),
    )
}
impl Rig {
    /// Plays `tracks` (uids from 1) from the first one; each index in `links` is linked to the
    /// next track.
    async fn linked(tracks: Vec<Track>, links: &[usize], repeat: RepeatMode) -> Self {
        let r = Self::new(Arc::default()).await;
        r.engine.set_repeat(repeat, ChangeOrigin::User);
        r.set_linked(tracks, links, 0, ChangeOrigin::User, true)
            .await;
        r
    }
    /// The queue a, b, c with a linked to b.
    async fn pair(repeat: RepeatMode) -> Self {
        Self::linked(songs(["a", "b", "c"]), &[0], repeat).await
    }
    async fn set_linked(
        &self,
        tracks: Vec<Track>,
        links: &[usize],
        start: isize,
        origin: ChangeOrigin,
        autoplay: bool,
    ) {
        let links: BTreeSet<usize> = links.iter().copied().collect();
        self.engine
            .set_queue_linked(tracks, links, start, origin, autoplay);
        settle().await;
    }
    fn current(&self) -> String {
        let queue = self.engine.queue();
        let queue = queue.borrow();
        let entry = queue.current().unwrap();
        assert_eq!(self.engine.player().borrow().current_uid, Some(entry.uid));
        entry.track.id.clone()
    }
    fn upcoming(&self) -> Vec<String> {
        let queue = self.engine.queue();
        let queue = queue.borrow();
        queue.upcoming().map(|e| e.track.id.clone()).collect()
    }
    fn play_requested(&self) -> bool {
        self.engine.player().borrow().play_requested
    }
    fn status(&self) -> PlaybackStateType {
        self.engine.player().borrow().status
    }
    fn in_break(&self) -> bool {
        self.engine.player().borrow().active_break.is_some()
    }
    async fn start_item(&self, uid: u64) {
        self.local.event(BackendEvent::ItemStarted {
            load_id: self.local.latest().0,
            key: ItemKey::Song(uid),
        });
        settle().await;
    }
    async fn end_run(&self, backend: &Fake) {
        backend.event(BackendEvent::RunEnded {
            load_id: backend.latest().0,
        });
        settle().await;
    }
    async fn fail(&self, backend: &Fake, uid: u64) {
        backend.event(BackendEvent::Error {
            load_id: backend.latest().0,
            key: Some(ItemKey::Song(uid)),
            message: "Server offline".into(),
        });
        settle().await;
    }
    async fn pending_break(&self, before_uid: u64) {
        self.engine.set_pending_break(Some(PendingBreak {
            before_uid,
            break_id: "dj".into(),
            path: "/tmp/dj.wav".into(),
        }));
        settle().await;
    }
    async fn next(&self) {
        self.engine.next();
        settle().await;
    }
    async fn previous(&self) {
        self.engine.previous();
        settle().await;
    }
    async fn play(&self) {
        self.engine.play(ChangeOrigin::User);
        settle().await;
    }
    async fn jump(&self, uid: u64) {
        self.engine.jump_to_uid(uid);
        settle().await;
    }
    async fn repeat(&self, mode: RepeatMode) {
        self.engine.set_repeat(mode, ChangeOrigin::User);
        settle().await;
    }
    async fn add(&self, id: &str) {
        self.engine.play_next(vec![local(id)]);
        settle().await;
    }
}
fn dj_dropped() -> EngineEvent {
    EngineEvent::BreakDropped {
        break_id: "dj".into(),
    }
}
fn drain(events: &mut broadcast::Receiver<EngineEvent>) -> Vec<EngineEvent> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

#[tokio::test(start_paused = true)]
async fn pair_plays_in_one_run_without_reload() {
    let r = Rig::pair(RepeatMode::Off).await;
    assert_eq!(r.local.songs(), ["a", "b", "c"]);
    r.start_item(2).await;
    assert_eq!(r.current(), "b");
    assert_eq!(r.local.load_count(), 1);
}
#[tokio::test(start_paused = true)]
async fn next_during_first_song_leaves_pair() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.next().await;
    assert_eq!(r.current(), "c");
}
#[tokio::test(start_paused = true)]
async fn next_in_last_pair_does_nothing() {
    let r = Rig::linked(songs(["a", "b"]), &[0], RepeatMode::Off).await;
    r.next().await;
    assert_eq!(r.current(), "a");
    assert!(r.play_requested());
    assert_eq!(r.local.load_count(), 1);
}
#[tokio::test(start_paused = true)]
async fn play_entry_on_second_song_starts_at_first() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.next().await;
    r.jump(2).await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.local.loaded_first(), ["a", "c", "a"]);
}
#[tokio::test(start_paused = true)]
async fn starting_on_second_song_starts_at_first() {
    let r = Rig::new(Arc::default()).await;
    let tracks = songs(["a", "b", "c"]);
    r.set_linked(tracks, &[0], 1, ChangeOrigin::User, true)
        .await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.local.loaded_first(), ["a"]);
}
#[tokio::test(start_paused = true)]
async fn random_start_begins_at_first_song_of_a_block() {
    for _ in 0..10 {
        let r = Rig::new(Arc::default()).await;
        r.engine.set_shuffle(true, ChangeOrigin::User);
        let tracks = songs(["a", "b", "c", "d"]);
        r.set_linked(tracks, &[0, 2], 0, ChangeOrigin::User, true)
            .await;
        assert!(["a", "c"].contains(&r.current().as_str()));
    }
}
#[tokio::test(start_paused = true)]
async fn previous_in_second_song_returns_to_first() {
    for position in [0, 9_000] {
        let r = Rig::pair(RepeatMode::Off).await;
        r.local.position.store(position, Ordering::Relaxed);
        r.start_item(2).await;
        assert_eq!(r.engine.position_ms(), position);
        r.previous().await;
        assert_eq!(r.current(), "a");
        assert_eq!(r.engine.position_ms(), 0);
    }
}
#[tokio::test(start_paused = true)]
async fn previous_during_break_after_pair_starts_pair_again() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.start_item(2).await;
    r.pending_break(3).await;
    r.local.event(BackendEvent::ItemStarted {
        load_id: r.local.latest().0,
        key: ItemKey::Break("dj".into()),
    });
    settle().await;
    assert!(r.in_break());
    r.previous().await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.local.loaded_first(), ["a", "a"]);
    assert!(!r.in_break());
}
#[tokio::test(start_paused = true)]
async fn previous_during_break_skips_unplayable_first_song() {
    let mut tracks = songs(["bad", "a", "b", "c"]);
    tracks[0] = unplayable("bad");
    let r = Rig::linked(tracks, &[0, 1], RepeatMode::Off).await;
    r.start_item(3).await;
    r.pending_break(4).await;
    r.next().await;
    assert!(r.in_break());
    r.previous().await;
    assert_eq!(r.current(), "a");
}
#[tokio::test(start_paused = true)]
async fn repeat_one_loops_whole_pair() {
    let r = Rig::pair(RepeatMode::One).await;
    assert_eq!(r.local.songs(), ["a", "b"]);
    assert!(!r.local.repeat.load(Ordering::Relaxed));
    r.start_item(2).await;
    assert!(!r.local.repeat.load(Ordering::Relaxed));
    r.end_run(&r.local).await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.local.songs(), ["a", "b"]);
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn repeat_one_still_loops_unpaired_song_in_player() {
    let r = Rig::pair(RepeatMode::One).await;
    r.next().await;
    assert_eq!(r.current(), "c");
    assert!(r.local.repeat.load(Ordering::Relaxed));
}
#[tokio::test(start_paused = true)]
async fn toggling_repeat_one_during_second_song_does_not_reload() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.start_item(2).await;
    r.repeat(RepeatMode::One).await;
    assert_eq!(r.local.songs(), ["a", "b"]);
    assert!(!r.local.repeat.load(Ordering::Relaxed));
    r.repeat(RepeatMode::Off).await;
    assert_eq!(r.local.songs(), ["a", "b", "c"]);
    assert_eq!(r.local.load_count(), 1);
    assert_eq!(r.current(), "b");
}
#[tokio::test(start_paused = true)]
async fn failing_pair_with_repeat_one_moves_on() {
    let r = Rig::pair(RepeatMode::One).await;
    r.fail(&r.local, 1).await;
    assert_eq!(r.current(), "b");
    r.fail(&r.local, 2).await;
    assert_eq!(r.current(), "c");
    assert_eq!(r.local.loaded_first(), ["a", "b", "c"]);
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn failing_last_pair_with_repeat_one_stops() {
    let r = Rig::linked(songs(["a", "b"]), &[0], RepeatMode::One).await;
    r.fail(&r.local, 1).await;
    r.fail(&r.local, 2).await;
    assert_eq!(r.status(), PlaybackStateType::Error);
    assert!(!r.play_requested());
    assert_eq!(r.local.loaded_first(), ["a", "b"]);
}
#[tokio::test(start_paused = true)]
async fn repeat_one_moves_past_unplayable_rest_of_block() {
    let tracks = vec![local("a"), unplayable("bad"), local("c")];
    let r = Rig::linked(tracks, &[0], RepeatMode::One).await;
    r.fail(&r.local, 1).await;
    assert_eq!(r.current(), "c");
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn repeat_one_moves_past_unplayable_block() {
    let tracks = vec![
        local("a"),
        unplayable("bad1"),
        unplayable("bad2"),
        local("c"),
    ];
    let r = Rig::linked(tracks, &[1], RepeatMode::One).await;
    r.next().await;
    assert_eq!(r.current(), "c");
    r.jump(2).await;
    assert_eq!(r.current(), "c");
    assert_eq!(r.status(), PlaybackStateType::Playing);
}
#[tokio::test(start_paused = true)]
async fn mixed_pair_hands_over_to_spotify() {
    let tracks = vec![
        local("a"),
        track(SPOTIFY_ID, SourceType::Spotify),
        local("c"),
    ];
    let r = Rig::linked(tracks, &[0], RepeatMode::Off).await;
    r.end_run(&r.local).await;
    assert_eq!(r.spotify.load_count(), 1);
    assert_eq!(r.current(), SPOTIFY_ID);
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn spotify_failure_in_pair_stops_with_error() {
    let tracks = vec![
        local("a"),
        track(SPOTIFY_ID, SourceType::Spotify),
        local("c"),
    ];
    let r = Rig::linked(tracks, &[0], RepeatMode::Off).await;
    r.end_run(&r.local).await;
    r.fail(&r.spotify, 2).await;
    assert_eq!(r.status(), PlaybackStateType::Error);
    assert_eq!(
        r.engine.player().borrow().error.as_deref(),
        Some("Server offline")
    );
    assert!(!r.play_requested());
    assert_eq!(r.current(), SPOTIFY_ID);
    assert_eq!(r.local.load_count(), 1);
}
#[tokio::test(start_paused = true)]
async fn restore_inside_pair_resumes_second_song() {
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = saved(songs(["a", "b", "c"]), &[0], 1);
    let r = Rig::new(memory).await;
    r.play().await;
    assert_eq!(r.current(), "b");
    assert_eq!(r.local.loaded_first(), ["b"]);
}
#[tokio::test(start_paused = true)]
async fn sync_queue_keeps_exact_start() {
    let r = Rig::new(Arc::default()).await;
    let tracks = songs(["a", "b", "c"]);
    r.set_linked(tracks, &[0], 1, ChangeOrigin::Sync, false)
        .await;
    assert_eq!(r.current(), "b");
    assert_eq!(r.engine.queue().borrow().links(), BTreeSet::from([0]));
}
#[tokio::test(start_paused = true)]
async fn break_before_second_song_is_dropped() {
    let r = Rig::pair(RepeatMode::Off).await;
    let mut events = r.engine.events();
    r.pending_break(2).await;
    assert!(drain(&mut events).contains(&dj_dropped()));
    assert_eq!(r.local.held.lock().unwrap().len(), 3);
}
#[tokio::test(start_paused = true)]
async fn break_before_first_playable_song_of_pair_plays() {
    let tracks = vec![local("x"), unplayable("bad"), local("b")];
    let r = Rig::linked(tracks, &[1], RepeatMode::Off).await;
    r.pending_break(3).await;
    r.next().await;
    assert!(r.in_break());
    r.end_run(&r.local).await;
    assert_eq!(r.current(), "b");
}
#[tokio::test(start_paused = true)]
async fn jumping_into_pair_with_unplayable_first_song_drops_its_break() {
    let tracks = vec![local("x"), unplayable("bad"), local("b")];
    let r = Rig::linked(tracks, &[1], RepeatMode::Off).await;
    let mut events = r.engine.events();
    r.pending_break(3).await;
    r.jump(3).await;
    assert_eq!(r.current(), "b");
    assert!(!r.in_break());
    assert!(drain(&mut events).contains(&dj_dropped()));
}
#[tokio::test(start_paused = true)]
async fn play_next_stack_survives_move_inside_pair_only() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.add("first").await;
    r.start_item(2).await;
    r.add("second").await;
    assert_eq!(r.upcoming(), ["first", "second", "c"]);
    assert_eq!(r.local.load_count(), 1);
    r.next().await;
    r.add("third").await;
    assert_eq!(r.current(), "first");
    assert_eq!(r.upcoming(), ["third", "second", "c"]);
}
#[tokio::test(start_paused = true)]
async fn looping_pair_does_not_prepare_spotify_for_song_after_it() {
    for (repeat, prepares) in [(RepeatMode::One, 0), (RepeatMode::Off, 1)] {
        let tracks = vec![
            local("a"),
            local("b"),
            track(SPOTIFY_ID, SourceType::Spotify),
        ];
        let r = Rig::linked(tracks, &[0], repeat).await;
        tokio::time::advance(std::time::Duration::from_secs(120)).await;
        settle().await;
        assert_eq!(r.spotify.prepares.load(Ordering::Relaxed), prepares);
    }
}
#[tokio::test(start_paused = true)]
async fn run_with_history_is_not_cut_inside_a_pair() {
    let tracks: Vec<_> = (0..60).map(|i| local(&format!("song{i}"))).collect();
    let r = Rig::linked(tracks, &[49], RepeatMode::Off).await;
    for uid in 2..=4 {
        r.start_item(uid).await;
    }
    assert_eq!(r.current(), "song3");
    let held = r.local.songs();
    assert_eq!(held.first().unwrap(), "song0");
    assert_eq!(held.last().unwrap(), "song50");
    assert_eq!(held.len(), 51);
    assert_eq!(r.local.load_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn play_after_finished_pair_starts_its_first_playable_song() {
    for toggle in [false, true] {
        let tracks = vec![local("x"), unplayable("bad"), local("a"), local("b")];
        let r = Rig::linked(tracks, &[1, 2], RepeatMode::Off).await;
        r.start_item(4).await;
        r.local.position.store(60_000, Ordering::Relaxed);
        r.end_run(&r.local).await;
        assert!(!r.play_requested());
        assert_eq!(r.current(), "b");
        if toggle {
            r.engine.toggle();
            settle().await;
        } else {
            r.play().await;
        }
        assert_eq!(r.current(), "a");
        assert_eq!(r.local.songs(), ["a", "b"]);
        assert_eq!(r.local.latest().2, 0);
        assert!(r.play_requested());
        // Only the first play after the end is a new start.
        r.start_item(4).await;
        r.engine.pause(ChangeOrigin::User);
        r.play().await;
        assert_eq!(r.current(), "b");
        assert_eq!(r.local.load_count(), 2);
    }
}
#[tokio::test(start_paused = true)]
async fn play_after_finished_single_song_replays_it() {
    let r = Rig::linked(songs(["a", "b"]), &[], RepeatMode::Off).await;
    r.start_item(2).await;
    r.end_run(&r.local).await;
    r.play().await;
    assert_eq!(r.current(), "b");
    assert_eq!(r.local.loaded_first(), ["a", "b"]);
    assert_eq!(r.local.latest().2, 0);
}
#[tokio::test(start_paused = true)]
async fn play_after_failed_second_song_retries_it() {
    let r = Rig::linked(songs(["a", "b"]), &[0], RepeatMode::Off).await;
    r.start_item(2).await;
    r.fail(&r.local, 2).await;
    assert_eq!(r.status(), PlaybackStateType::Error);
    r.play().await;
    assert_eq!(r.current(), "b");
    assert_eq!(r.local.loaded_first(), ["a", "b"]);
}
#[tokio::test(start_paused = true)]
async fn failure_after_restarting_finished_pair_is_retried_in_place() {
    let r = Rig::linked(songs(["a", "b"]), &[0], RepeatMode::Off).await;
    r.start_item(2).await;
    r.end_run(&r.local).await;
    r.play().await;
    r.start_item(2).await;
    r.fail(&r.local, 2).await;
    r.play().await;
    assert_eq!(r.current(), "b");
}
#[tokio::test(start_paused = true)]
async fn synced_queue_after_finished_pair_keeps_exact_start() {
    let r = Rig::linked(songs(["a", "b"]), &[0], RepeatMode::Off).await;
    r.start_item(2).await;
    r.end_run(&r.local).await;
    r.set_linked(songs(["a", "b"]), &[0], 1, ChangeOrigin::Sync, false)
        .await;
    r.play().await;
    assert_eq!(r.current(), "b");
}
#[tokio::test(start_paused = true)]
async fn synced_play_after_finished_pair_keeps_current_song() {
    let r = Rig::linked(songs(["a", "b"]), &[0], RepeatMode::Off).await;
    r.start_item(2).await;
    r.end_run(&r.local).await;
    r.engine.play(ChangeOrigin::Sync);
    settle().await;
    assert_eq!(r.current(), "b");
}
#[tokio::test(start_paused = true)]
async fn song_added_after_finished_pair_clears_finished_state() {
    let r = Rig::linked(songs(["a", "b"]), &[0], RepeatMode::Off).await;
    r.start_item(2).await;
    r.end_run(&r.local).await;
    r.add("x").await;
    r.play().await;
    assert_eq!(r.current(), "b");
}

#[tokio::test(start_paused = true)]
async fn song_added_as_a_pair_hands_over_is_not_skipped() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.start_item(2).await;
    r.add("x").await;
    // The player had already moved on to c when the queue changed.
    r.start_item(3).await;
    assert_eq!(r.current(), "x");
    assert_eq!(r.upcoming(), ["c"]);
    assert_eq!(r.local.loaded_first(), ["a", "x"]);
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn song_added_as_a_failing_song_follows_a_pair_is_not_skipped() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.start_item(2).await;
    r.add("x").await;
    r.fail(&r.local, 3).await;
    assert_eq!(r.current(), "x");
    assert_eq!(r.local.loaded_first(), ["a", "x"]);
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn repeat_one_switched_on_as_a_pair_hands_over_repeats_it() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.start_item(2).await;
    r.repeat(RepeatMode::One).await;
    r.start_item(3).await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.local.loaded_first(), ["a", "a"]);
}
#[tokio::test(start_paused = true)]
async fn shuffle_off_at_final_pair_handover_ends_playback() {
    let mut queue = saved(songs(["x", "a", "b"]), &[1], 0);
    queue.order = [1, 2, 0].into();
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = queue;
    memory.settings.lock().unwrap().shuffle = true;
    let r = Rig::new(memory).await;
    r.play().await;
    r.start_item(3).await;
    r.engine.set_shuffle(false, ChangeOrigin::User);
    settle().await;
    assert_eq!(r.upcoming(), [] as [&str; 0]);
    r.start_item(1).await;
    assert_eq!(r.current(), "b");
    assert!(!r.play_requested());
    assert_eq!(r.local.load_count(), 1);
}

/// The last pair, a and b, has just ended and the player is 40 ms into x, but shuffle is off again
/// and nothing follows b now.
async fn shuffle_off_at_final_pair_handover() -> Rig {
    let mut queue = saved(songs(["x", "a", "b"]), &[1], 0);
    queue.order = [1, 2, 0].into();
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = queue;
    memory.settings.lock().unwrap().shuffle = true;
    let r = Rig::new(memory).await;
    r.play().await;
    r.start_item(3).await;
    r.engine.set_shuffle(false, ChangeOrigin::User);
    settle().await;
    r.local.position.store(40, Ordering::Relaxed);
    r.local.duration.store(90_000, Ordering::Relaxed);
    r.start_item(1).await;
    r
}
#[tokio::test(start_paused = true)]
async fn song_paused_by_shuffle_off_keeps_its_own_position_and_length() {
    let r = shuffle_off_at_final_pair_handover().await;
    // Pausing makes the player report itself again.
    r.local.event(BackendEvent::PlayingChanged {
        load_id: r.local.latest().0,
        is_playing: false,
        buffering: false,
        by_player: false,
    });
    settle().await;
    assert_eq!(r.current(), "b");
    let player = r.engine.player().borrow().clone();
    assert_eq!(
        (r.engine.position_ms(), player.duration_ms),
        (60_000, 60_000)
    );
    assert_eq!(player.status, PlaybackStateType::Paused);
    assert!(r.calls.lock().unwrap().iter().any(|c| c == "stop:Local"));
    r.play().await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.local.loaded_first(), ["a", "a"]);
    assert_eq!(r.local.latest().2, 0);
}

impl Rig {
    async fn start_break(&self) {
        self.local.event(BackendEvent::ItemStarted {
            load_id: self.local.latest().0,
            key: ItemKey::Break("dj".into()),
        });
        settle().await;
    }
}
#[tokio::test(start_paused = true)]
async fn song_added_as_a_break_starts_is_not_skipped() {
    for links in [&[0][..], &[]] {
        let r = Rig::linked(songs(["a", "b", "c"]), links, RepeatMode::Off).await;
        r.start_item(2).await;
        r.pending_break(3).await;
        let mut events = r.engine.events();
        r.add("x").await;
        // The player had already moved on to the break before c when the queue changed.
        r.start_break().await;
        assert!(!r.in_break(), "links {links:?}");
        assert_eq!(r.current(), "x");
        assert_eq!(r.upcoming(), ["c"]);
        assert!(r.play_requested());
        assert_eq!(r.local.loaded_first(), ["a", "x"]);
        let events = drain(&mut events);
        assert!(events.contains(&dj_dropped()));
        let started = |e: &EngineEvent| matches!(e, EngineEvent::BreakStarted { .. });
        assert!(!events.iter().any(started));
    }
}
#[tokio::test(start_paused = true)]
async fn song_added_while_a_break_loads_is_not_skipped() {
    for links in [&[0][..], &[]] {
        let r = Rig::linked(songs(["a", "b", "c"]), links, RepeatMode::Off).await;
        r.pending_break(3).await;
        if links.is_empty() {
            r.start_item(2).await;
        }
        let barrier = Arc::new(tokio::sync::Notify::new());
        *r.local.block_load.lock().unwrap() = Some(barrier.clone());
        // Leaves the pair during its first song.
        r.next().await;
        assert_eq!(r.local.load_count(), 2, "the break loads");
        r.add("x").await;
        barrier.notify_one();
        settle().await;
        assert!(!r.in_break(), "links {links:?}");
        assert_eq!(r.current(), "x");
        assert_eq!(r.upcoming(), ["c"]);
    }
}
#[tokio::test(start_paused = true)]
async fn shuffle_off_while_a_break_loads_after_the_last_pair_ends_playback() {
    let r = last_pair_before_c().await;
    r.pending_break(1).await;
    let barrier = Arc::new(tokio::sync::Notify::new());
    *r.local.block_load.lock().unwrap() = Some(barrier.clone());
    r.end_run(&r.local).await;
    r.engine.set_shuffle(false, ChangeOrigin::User);
    settle().await;
    barrier.notify_one();
    settle().await;
    assert_eq!(r.current(), "b");
    assert!(!r.in_break() && !r.play_requested());
    let duration = r.engine.player().borrow().duration_ms;
    assert_eq!((r.engine.position_ms(), duration), (60_000, 60_000));
}
#[tokio::test(start_paused = true)]
async fn break_after_skipping_the_rest_of_a_pair_still_plays() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.pending_break(3).await;
    r.next().await;
    assert!(r.in_break());
    r.end_run(&r.local).await;
    assert_eq!(r.current(), "c");
}
#[tokio::test(start_paused = true)]
async fn sync_moves_to_another_copy_of_the_playing_song_without_a_break() {
    let r = Rig::linked(songs(["a", "b", "a", "c"]), &[2], RepeatMode::Off).await;
    r.local.position.store(20_000, Ordering::Relaxed);
    r.start_item(1).await;
    assert_eq!(r.engine.position_ms(), 20_000);
    let sync = |start| {
        r.engine.set_queue_linked(
            songs(["a", "b", "a", "c"]),
            [2].into(),
            start,
            ChangeOrigin::Sync,
            false,
        );
    };
    sync(2);
    settle().await;
    let queue = r.engine.queue().borrow().clone();
    assert_eq!((queue.cursor, queue.links()), (2, [2].into()));
    assert_eq!(r.upcoming(), ["c"]);
    assert_eq!(r.engine.position_ms(), 20_000);
    assert!(r.play_requested());
    assert_eq!(r.local.load_count(), 1);
    let calls = r.calls.lock().unwrap().clone();
    assert!(
        !calls
            .iter()
            .any(|c| c.starts_with("pause") || c.starts_with("seek")),
        "{calls:?}"
    );
    // The player goes on with what follows there.
    r.start_item(4).await;
    assert_eq!(r.current(), "c");
}
/// a, b, c, d with a break before b playing.
async fn in_break_before_b(links: &[usize]) -> Rig {
    let r = Rig::linked(songs(["a", "b", "c", "d"]), links, RepeatMode::Off).await;
    r.pending_break(2).await;
    r.start_break().await;
    assert!(r.in_break());
    r
}
#[tokio::test(start_paused = true)]
async fn songs_added_during_a_break_follow_the_announced_block() {
    for (links, added, then_c) in [
        (&[][..], ["b", "x", "y", "z", "c", "d"], false),
        (&[1], ["b", "c", "x", "y", "z", "d"], true),
    ] {
        let r = in_break_before_b(links).await;
        r.add("x").await;
        assert!(r.in_break());
        r.add("y").await;
        let shown = r.upcoming();
        assert_eq!(
            shown,
            added
                .iter()
                .filter(|id| **id != "z")
                .copied()
                .collect::<Vec<_>>()
        );
        r.start_item(2).await;
        assert_eq!(r.current(), "b");
        assert_eq!(r.local.load_count(), 1);
        // The block is current now, so this one stacks behind those of the break.
        r.add("z").await;
        assert_eq!(r.upcoming(), added[1..]);
        if then_c {
            r.start_item(3).await;
        }
        r.next().await;
        assert_eq!(r.current(), "x");
    }
}
#[tokio::test(start_paused = true)]
async fn announced_block_plays_first_when_a_break_with_added_songs_is_skipped() {
    for (links, upcoming) in [(&[][..], ["x", "c", "d"]), (&[1], ["c", "x", "d"])] {
        let r = in_break_before_b(links).await;
        r.add("x").await;
        r.next().await;
        assert_eq!(r.current(), "b");
        assert!(!r.in_break());
        assert_eq!(r.upcoming(), upcoming);
    }
}
#[tokio::test(start_paused = true)]
async fn song_added_during_a_break_follows_an_announced_song_that_fails() {
    let r = in_break_before_b(&[]).await;
    r.add("x").await;
    // It is decoded ahead during the break, then tried once more.
    r.fail(&r.local, 2).await;
    assert_eq!(r.current(), "b");
    r.fail(&r.local, 2).await;
    assert_eq!(r.current(), "x");
    assert_eq!(r.upcoming(), ["c", "d"]);
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn songs_added_before_a_break_keep_their_place() {
    let r = Rig::linked(songs(["a", "b", "c", "d"]), &[1], RepeatMode::Off).await;
    r.add("before").await;
    r.pending_break(5).await;
    r.start_item(5).await;
    r.pending_break(2).await;
    r.start_break().await;
    r.add("during").await;
    assert_eq!(r.upcoming(), ["b", "c", "during", "d"]);
    // Going back leaves the break, and later songs are added after the current one again.
    r.previous().await;
    assert_eq!(r.current(), "before");
    r.add("after").await;
    assert_eq!(r.upcoming(), ["after", "b", "c", "during", "d"]);
}
#[tokio::test(start_paused = true)]
async fn song_added_during_a_break_under_shuffle_follows_the_announced_block() {
    let mut queue = saved(songs(["a", "b", "c", "d"]), &[1], 0);
    queue.order = [3, 1, 2, 0].into();
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = queue;
    memory.settings.lock().unwrap().shuffle = true;
    let r = Rig::new(memory).await;
    r.play().await;
    r.pending_break(2).await;
    r.start_break().await;
    r.add("x").await;
    assert_eq!(r.upcoming(), ["b", "c", "x", "a"]);
    r.start_item(2).await;
    r.engine.set_shuffle(false, ChangeOrigin::User);
    settle().await;
    assert_eq!(r.upcoming(), ["c", "x", "d"]);
}
#[tokio::test(start_paused = true)]
async fn break_that_was_dropped_as_it_started_does_not_play() {
    let r = Rig::pair(RepeatMode::Off).await;
    r.start_item(2).await;
    r.pending_break(3).await;
    r.engine.set_pending_break(None);
    settle().await;
    r.start_break().await;
    assert!(!r.in_break());
    assert_eq!(r.current(), "c");
    assert_eq!(r.local.loaded_first(), ["a", "c"]);
}
/// Plays b, the end of the pair a and b, with c next in shuffled order but first without shuffle.
async fn last_pair_before_c() -> Rig {
    let mut queue = saved(songs(["c", "a", "b"]), &[1], 0);
    queue.order = [1, 2, 0].into();
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = queue;
    memory.settings.lock().unwrap().shuffle = true;
    let r = Rig::new(memory).await;
    r.play().await;
    r.start_item(3).await;
    r
}
#[tokio::test(start_paused = true)]
async fn break_starting_after_the_last_song_ends_playback() {
    let r = last_pair_before_c().await;
    r.pending_break(1).await;
    // Without shuffle b is the last song and c, which the break announces, is behind it.
    r.engine.set_shuffle(false, ChangeOrigin::User);
    settle().await;
    r.start_break().await;
    assert_eq!(r.current(), "b");
    assert!(!r.play_requested());
    assert!(!r.in_break());
    assert_eq!(r.engine.position_ms(), 60_000);
}

#[tokio::test(start_paused = true)]
async fn play_next_overtaken_by_pair_start_is_deferred() {
    let r = Rig::linked(songs(["x", "a", "b", "c"]), &[1], RepeatMode::Off).await;
    r.add("p").await;
    r.add("q").await;
    r.start_item(2).await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.upcoming(), ["b", "p", "q", "c"]);
    r.start_item(3).await;
    r.end_run(&r.local).await;
    assert_eq!(r.local.loaded_first(), ["x", "p"]);
    assert_eq!(r.current(), "p");
}

#[tokio::test(start_paused = true)]
async fn block_overtaking_a_shuffle_leaves_every_other_song_upcoming() {
    for _ in 0..20 {
        let ids = ["x", "a", "b", "c", "d", "e", "f"];
        let r = Rig::linked(songs(ids), &[1], RepeatMode::Off).await;
        r.engine.set_shuffle(true, ChangeOrigin::User);
        settle().await;
        // The player had already moved on to a when shuffle was switched on.
        r.start_item(2).await;
        assert_eq!(r.current(), "a");
        let mut upcoming = r.upcoming();
        assert_eq!(upcoming[0], "b");
        upcoming.sort_unstable();
        assert_eq!(upcoming, ["b", "c", "d", "e", "f"]);
        assert_eq!(r.local.load_count(), 1);
    }
}

impl Rig {
    async fn connect(&self, source: SourceType, connected: bool) {
        *self.gate.disabled_source.lock().unwrap() = Some(source);
        *self.gate.disabled.lock().unwrap() = (!connected).then(|| "Jellyfin".into());
        self.gate.tx.send(()).unwrap();
        settle().await;
    }
}
/// The song of the given letter: b and d are on Jellyfin, the others on Plex.
fn mixed<const N: usize>(ids: [&str; N]) -> Vec<Track> {
    let source = |id| match id {
        "b" | "d" => SourceType::Jellyfin,
        _ => SourceType::Plex,
    };
    ids.map(|id| track(id, source(id))).into()
}
#[tokio::test(start_paused = true)]
async fn chain_plays_on_without_the_song_of_a_disconnected_server() {
    let r = Rig::new(Arc::default()).await;
    r.connect(SourceType::Jellyfin, false).await;
    r.set_linked(mixed(["a", "b", "c"]), &[0, 1], 0, ChangeOrigin::User, true)
        .await;
    // A server can stream without a login, so b would start, and the gate would pause it.
    let second = r.local.latest().1.items[1].key();
    r.local.event(BackendEvent::ItemStarted {
        load_id: r.local.latest().0,
        key: second,
    });
    settle().await;
    assert_eq!(r.current(), "c");
    assert!(r.play_requested());
    r.end_run(&r.local).await;
    assert!(!r.play_requested());
    assert_eq!(r.local.load_count(), 1);
}
#[tokio::test(start_paused = true)]
async fn chain_with_a_disconnected_first_or_last_song_plays_and_repeats_the_rest() {
    let r = Rig::new(Arc::default()).await;
    r.connect(SourceType::Jellyfin, false).await;
    r.engine.set_repeat(RepeatMode::One, ChangeOrigin::User);
    r.set_linked(mixed(["b", "a", "d"]), &[0, 1], 0, ChangeOrigin::User, true)
        .await;
    assert_eq!(r.local.songs(), ["a"]);
    r.end_run(&r.local).await;
    assert_eq!(r.current(), "a");
    assert_eq!(r.local.loaded_first(), ["a", "a"]);
    assert!(r.play_requested());
}
#[tokio::test(start_paused = true)]
async fn connection_changes_update_a_playing_chain() {
    let r = Rig::linked(mixed(["a", "b", "c"]), &[0, 1], RepeatMode::Off).await;
    r.connect(SourceType::Jellyfin, false).await;
    assert_eq!(r.local.songs(), ["a", "c"]);
    r.connect(SourceType::Jellyfin, true).await;
    assert_eq!(r.local.songs(), ["a", "b", "c"]);
    r.start_item(2).await;
    r.connect(SourceType::Jellyfin, false).await;
    assert!(!r.play_requested());
    r.play().await;
    assert_eq!(r.current(), "c");
    assert!(r.play_requested());
}
/// Songs as they arrive by sync: without a stream address.
fn synced<const N: usize>(ids: [&str; N]) -> Vec<Track> {
    let mut tracks = mixed(ids);
    for track in &mut tracks {
        track.url = None;
    }
    tracks
}
#[tokio::test(start_paused = true)]
async fn songs_synced_without_an_address_play_when_their_server_is_connected() {
    let r = Rig::new(Arc::default()).await;
    r.set_linked(synced(["a", "b", "c"]), &[], 0, ChangeOrigin::User, true)
        .await;
    assert_eq!(r.local.songs(), ["a", "b", "c"]);
    assert_eq!(r.engine.player().borrow().error, None);
    // Without the server they are passed over, as before.
    r.connect(SourceType::Jellyfin, false).await;
    assert_eq!(r.local.songs(), ["a", "c"]);
    // The addresses are looked up when a song plays, not stored in the queue.
    let queue = r.engine.queue().borrow().clone();
    assert!(queue.entries.iter().all(|e| e.track.url.is_none()));
}
#[tokio::test(start_paused = true)]
async fn restored_song_without_an_address_waits_for_its_server() {
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = saved(synced(["b", "d"]), &[], 1);
    memory.settings.lock().unwrap().position_ms = 5_000;
    let r = Rig::build(memory, |gate| {
        *gate.disabled.lock().unwrap() = Some("Jellyfin".into());
    })
    .await;
    r.connect(SourceType::Jellyfin, true).await;
    let player = r.engine.player().borrow().clone();
    assert_eq!(
        (player.status, player.error),
        (PlaybackStateType::Paused, None)
    );
    r.play().await;
    assert_eq!(r.current(), "d");
    assert_eq!(r.local.latest().2, 5_000);
}
#[tokio::test(start_paused = true)]
async fn disconnected_songs_without_a_playable_partner_still_pause() {
    for (ids, links) in [(["a", "b", "c"], &[][..]), (["a", "b", "d"], &[1][..])] {
        let r = Rig::new(Arc::default()).await;
        r.connect(SourceType::Jellyfin, false).await;
        r.set_linked(mixed(ids), links, 0, ChangeOrigin::User, true)
            .await;
        r.start_item(2).await;
        assert_eq!(r.current(), "b");
        assert!(!r.play_requested());
        let reason = r.engine.player().borrow().disabled_reason.clone();
        assert!(reason.unwrap().contains("Jellyfin"));
    }
}

#[tokio::test(start_paused = true)]
async fn late_item_start_after_unpaired_song_moves_the_cursor() {
    let r = Rig::linked(songs(["a", "b", "c"]), &[], RepeatMode::Off).await;
    r.start_item(2).await;
    r.add("x").await;
    r.start_item(3).await;
    assert_eq!(r.current(), "c");
    assert_eq!(r.local.load_count(), 1);
}

#[tokio::test(start_paused = true)]
async fn shuffle_during_a_break_keeps_the_announced_block_and_the_added_songs_next() {
    let songs = songs(["a", "b", "c", "d", "e", "f", "g"]);
    for links in [&[][..], &[1]] {
        let announced: &[&str] = if links.is_empty() {
            &["b"]
        } else {
            &["b", "c"]
        };
        // Enough shuffles that one of them would put another song first.
        for _ in 0..20 {
            let r = Rig::linked(songs.clone(), links, RepeatMode::Off).await;
            r.pending_break(2).await;
            r.start_break().await;
            r.add("x").await;
            r.engine.set_shuffle(true, ChangeOrigin::User);
            settle().await;
            r.add("y").await;
            let next: Vec<String> = announced
                .iter()
                .chain(&["x", "y"])
                .map(|id| (*id).to_owned())
                .collect();
            assert_eq!(r.upcoming()[..next.len()], next);
            assert_eq!(r.upcoming().len(), 8, "every song is still to come");
            r.start_item(2).await;
            assert!(!r.in_break());
            assert_eq!(r.current(), "b");
            r.add("z").await;
            assert_eq!(r.upcoming()[announced.len() - 1..][..3], ["x", "y", "z"]);
            // Off again during a break changes nothing about what is next either.
            r.engine.set_shuffle(false, ChangeOrigin::User);
            settle().await;
            assert_eq!(r.upcoming()[announced.len() - 1..][..3], ["x", "y", "z"]);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn disconnected_pair_without_addresses_waits_for_its_server() {
    // b and d are of the disconnected server, and c after them could play.
    for start in [0, 1] {
        let r = Rig::new(Arc::default()).await;
        r.connect(SourceType::Jellyfin, false).await;
        let tracks = synced(["a", "b", "d", "c"]);
        r.set_linked(tracks, &[1], start, ChangeOrigin::User, true)
            .await;
        if start == 0 {
            assert_eq!(r.local.songs(), ["a"], "the player could not open the pair");
            r.end_run(&r.local).await;
        }
        assert_eq!(r.current(), "b", "start {start}");
        assert!(!r.play_requested());
        assert_eq!(r.status(), PlaybackStateType::Paused);
        let player = r.engine.player().borrow().clone();
        assert!(player.disabled_reason.unwrap().contains("Jellyfin"));
        assert_eq!(player.error, None);
        assert_eq!(r.local.load_count(), 1 - usize::try_from(start).unwrap());
        // It goes on once the server is back.
        r.connect(SourceType::Jellyfin, true).await;
        r.play().await;
        assert_eq!(r.current(), "b");
        assert_eq!(r.local.songs(), ["b", "d", "c"]);
    }
    // Without a pair such songs are passed over, as before.
    let r = Rig::new(Arc::default()).await;
    r.connect(SourceType::Jellyfin, false).await;
    let tracks = synced(["b", "d", "c"]);
    r.set_linked(tracks, &[], 0, ChangeOrigin::User, true).await;
    assert_eq!(r.current(), "c");
}

#[tokio::test(start_paused = true)]
async fn seek_meant_for_a_song_that_has_ended_is_dropped() {
    let r = Rig::linked(songs(["a", "b"]), &[], RepeatMode::Off).await;
    // The user seeks in a. Before the engine gets to it, b starts.
    r.local.position.store(0, Ordering::Relaxed);
    r.local.event(BackendEvent::ItemStarted {
        load_id: r.local.latest().0,
        key: ItemKey::Song(2),
    });
    r.engine.seek(30_000, ChangeOrigin::User);
    settle().await;
    assert_eq!(r.current(), "b");
    assert_eq!(r.engine.position_ms(), 0);
    assert_eq!(r.local.position.load(Ordering::Relaxed), 0);
    r.engine.seek(20_000, ChangeOrigin::User);
    settle().await;
    assert_eq!(r.local.position.load(Ordering::Relaxed), 20_000);
}

#[tokio::test(start_paused = true)]
async fn another_copy_that_comes_too_late_changes_nothing() {
    // The player has gone on from the first a to b when the other device names the second a.
    let tracks = || songs(["a", "b", "a", "c", "d"]);
    let r = Rig::linked(tracks(), &[2], RepeatMode::Off).await;
    let sync = tracks();
    r.engine
        .set_queue_linked(sync, [2].into(), 2, ChangeOrigin::Sync, false);
    r.local.event(BackendEvent::ItemStarted {
        load_id: r.local.latest().0,
        key: ItemKey::Song(2),
    });
    settle().await;
    settle().await;
    assert_eq!(r.current(), "b");
    assert_eq!(r.upcoming(), ["a", "c", "d"]);
    assert_eq!(r.local.load_count(), 1, "b plays on");
}

/// a, b, c, d, e, f with d linked to e when `linked`, shuffled so that d is next after a, and its
/// break playing. x was added during the break.
async fn in_break_before_shuffled_d(linked: bool) -> Rig {
    let links: &[usize] = if linked { &[3] } else { &[] };
    let r = Rig::linked(
        songs(["a", "b", "c", "d", "e", "f"]),
        links,
        RepeatMode::Off,
    )
    .await;
    r.engine.set_shuffle(true, ChangeOrigin::User);
    settle().await;
    while r.upcoming()[0] != "d" {
        r.engine.set_shuffle(false, ChangeOrigin::User);
        r.engine.set_shuffle(true, ChangeOrigin::User);
        settle().await;
    }
    r.pending_break(4).await;
    r.start_break().await;
    r.add("x").await;
    assert!(r.in_break());
    r
}
#[tokio::test(start_paused = true)]
async fn shuffle_off_during_a_break_skips_no_song() {
    for linked in [true, false] {
        let upcoming: &[&str] = if linked {
            &["d", "e", "x", "b", "c", "f"]
        } else {
            &["d", "x", "b", "c", "e", "f"]
        };
        for origin in [ChangeOrigin::User, ChangeOrigin::Sync] {
            let r = in_break_before_shuffled_d(linked).await;
            let before = r.engine.queue().borrow().clone();
            r.engine.set_shuffle(false, origin);
            settle().await;
            assert!(r.in_break());
            assert_eq!(r.current(), "a");
            assert_eq!(r.upcoming(), upcoming, "{origin:?}");
            let queue = r.engine.queue().borrow().clone();
            let sent: Vec<_> = queue.entries.iter().map(|e| e.track.id.as_str()).collect();
            if origin == ChangeOrigin::User {
                // What other devices are told to play is the same.
                assert_eq!(sent[1..], *upcoming);
            } else {
                assert_eq!(queue.entries, before.entries, "it came from there");
            }
            assert_eq!(queue.links().len(), usize::from(linked));
            // Added songs stack behind the first one, and the break leads to d.
            r.add("y").await;
            r.start_item(4).await;
            assert_eq!(r.current(), "d");
            let mut rest = upcoming[1..].to_vec();
            rest.insert(if linked { 2 } else { 1 }, "y");
            assert_eq!(r.upcoming(), rest, "{origin:?}");
        }
    }
}
#[tokio::test(start_paused = true)]
async fn shuffle_off_during_a_break_keeps_songs_before_an_earlier_one() {
    // d is before f in the playlist, and f plays.
    let mut shuffled = QueueOps::replace_linked(
        &QueueState::default(),
        songs(["a", "b", "c", "d", "e", "f"]),
        &[3].into(),
        Start {
            index: 5,
            random: false,
            at_block_head: true,
        },
        &mut rand::rng(),
    );
    shuffled.shuffle = true;
    shuffled.order = [5, 3, 4, 0, 1, 2].into();
    shuffled.cursor = 0;
    let memory = Arc::new(Memory::default());
    *memory.queue.lock().unwrap() = shuffled;
    memory.settings.lock().unwrap().shuffle = true;
    let r = Rig::new(memory).await;
    r.play().await;
    r.pending_break(4).await;
    r.start_break().await;
    r.engine.set_shuffle(false, ChangeOrigin::User);
    settle().await;
    assert_eq!(r.current(), "f");
    assert_eq!(
        r.upcoming(),
        ["d", "e"],
        "the others are before f, as always"
    );
    r.start_item(4).await;
    assert_eq!(r.upcoming(), ["e"]);
}
#[tokio::test(start_paused = true)]
async fn seek_reaches_only_the_break_or_song_it_was_meant_for() {
    let r = in_break_before_b(&[]).await;
    let position = || r.local.position.load(Ordering::Relaxed);
    let dj = || ItemKey::Break("dj".into());
    r.local.position.store(0, Ordering::Relaxed);
    r.engine.seek_item(ItemKey::Song(1), 30_000);
    settle().await;
    assert_eq!(position(), 0, "song a is over");
    r.engine.seek_item(dj(), 7_500);
    settle().await;
    assert_eq!(position(), 7_500);
    r.engine.seek(8_000, ChangeOrigin::User);
    settle().await;
    assert_eq!(position(), 8_000);
    r.start_item(2).await;
    r.engine.seek_item(dj(), 1_000);
    settle().await;
    assert_eq!(position(), 8_000, "the break is over");
}
