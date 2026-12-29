//! Serialized Spotify Connect control. No audio decoding or Spotify queue endpoint.
use crate::backend::{BACKEND_EVENT_CAPACITY, Backend, BackendEvent, BackendRun, ItemKey, RunItem};
use crate::state::ChangeOrigin;
use ap_model::{BackendKind, normalize_spotify_track_id};
use async_trait::async_trait;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

pub const ADOPT_TOLERANCE_MS: i64 = 3_000;
pub const SETTLE_WINDOW_MS: u64 = 3_000;
pub const POLL_PLAYING_MS: u64 = 2_000;
pub const POLL_NEAR_END_MS: u64 = 1_000;
pub const POLL_PAUSED_MS: u64 = 5_000;
pub const END_LEAD_MS: i64 = 300;
pub const END_TOLERANCE_MS: i64 = 700;
/// A song this close to its end can be over by the next poll.
const END_WINDOW_MS: i64 = 1_500;
/// A report this close to the calculated end of the list counts as the end.
const END_MARGIN_MS: i64 = 100;
/// With Spotify's crossfade the next song starts up to 12 s before the end of the last one.
const MAX_CROSSFADE_MS: i64 = 13_000;
pub const DRIFT_TOLERANCE_MS: i64 = 750;
pub const STALL_MS: u64 = 10_000;
pub const STOPPED_AT_END_POLLS: usize = 2;
pub const MAX_RECOVERY_ATTEMPTS: usize = 3;
pub const DEVICE_CACHE_TTL: Duration = Duration::from_secs(30);
pub const DEVICE_WAIT_INTERVAL: Duration = Duration::from_millis(1_500);
pub const DEVICE_WAIT_ATTEMPTS: usize = 5;
pub const RELOAD_DEBOUNCE: Duration = Duration::from_millis(300);
pub const VOLUME_DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum SpotifyError {
    #[error(
        "No active Spotify Connect device found. Open Spotify on this computer (or another device on the same account) and try again."
    )]
    NoDevice,
    #[error("Spotify isn't installed. Install it, open it, and try again.")]
    NotInstalled,
    #[error("Premium required for full Spotify playback via Connect")]
    PremiumRequired,
    #[error("Spotify authorization expired. Reconnect it in Settings.")]
    Unauthorized,
    #[error("Spotify HTTP {status}: {message}")]
    Http { status: u16, message: String },
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyDevice {
    pub id: String,
    pub name: String,
    pub device_type: String,
    pub is_active: bool,
    pub is_restricted: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreferredDevice {
    pub id: String,
    pub name: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpotifyPlayback {
    pub id: String,
    pub linked_from: Option<String>,
    pub position_ms: i64,
    pub duration_ms: i64,
    pub is_playing: bool,
    pub shuffle: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayRequest {
    pub uris: Vec<String>,
    pub offset: usize,
    pub position_ms: i64,
    pub device_id: String,
}
#[async_trait]
pub trait SpotifyPlayerApi: Send + Sync + 'static {
    async fn devices(&self) -> Result<Vec<SpotifyDevice>, SpotifyError>;
    async fn current_playback(&self) -> Result<Option<SpotifyPlayback>, SpotifyError>;
    async fn play(&self, request: PlayRequest) -> Result<(), SpotifyError>;
    async fn pause(&self, device_id: &str) -> Result<(), SpotifyError>;
    async fn seek(&self, position_ms: i64, device_id: &str) -> Result<(), SpotifyError>;
    async fn volume(&self, percent: i32, device_id: &str) -> Result<(), SpotifyError>;
    async fn shuffle(&self, enabled: bool, device_id: &str) -> Result<(), SpotifyError>;
    async fn repeat(&self, one: bool, device_id: &str) -> Result<(), SpotifyError>;
}
#[async_trait]
pub trait SpotifyLauncher: Send + Sync + 'static {
    fn hostname(&self) -> String;
    async fn launch(&self) -> Result<(), SpotifyError>;
}
struct DevicesState {
    preferred: Option<PreferredDevice>,
    cached: Option<(String, Instant)>,
}
/// Single-flight discovery, including client launch and five bounded readiness polls.
pub struct SpotifyDeviceResolver {
    api: Arc<dyn SpotifyPlayerApi>,
    launcher: Arc<dyn SpotifyLauncher>,
    state: Mutex<DevicesState>,
}
impl SpotifyDeviceResolver {
    pub fn new(api: Arc<dyn SpotifyPlayerApi>, launcher: Arc<dyn SpotifyLauncher>) -> Self {
        Self {
            api,
            launcher,
            state: Mutex::new(DevicesState {
                preferred: None,
                cached: None,
            }),
        }
    }
    pub async fn available(&self) -> Result<Vec<SpotifyDevice>, SpotifyError> {
        Ok(self
            .api
            .devices()
            .await?
            .into_iter()
            .filter(|d| !d.is_restricted && !d.id.is_empty())
            .collect())
    }
    pub async fn set_preferred(&self, preferred: Option<PreferredDevice>) {
        let mut state = self.state.lock().await;
        state.preferred = preferred;
        state.cached = None;
    }
    pub async fn invalidate(&self) {
        self.state.lock().await.cached = None;
    }
    fn pick(
        &self,
        devices: &[SpotifyDevice],
        preferred: Option<&PreferredDevice>,
    ) -> Option<String> {
        preferred
            .and_then(|p| {
                devices
                    .iter()
                    .find(|d| d.id == p.id)
                    .or_else(|| devices.iter().find(|d| d.name == p.name))
            })
            .or_else(|| devices.iter().find(|d| d.is_active))
            .or_else(|| {
                devices
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(&self.launcher.hostname()))
            })
            .or_else(|| {
                devices
                    .iter()
                    .find(|d| d.device_type.eq_ignore_ascii_case("Computer"))
            })
            .map(|d| d.id.clone())
    }
    pub async fn resolve(&self, origin: ChangeOrigin) -> Result<String, SpotifyError> {
        let mut state = self.state.lock().await;
        if let Some((id, at)) = &state.cached
            && at.elapsed() <= DEVICE_CACHE_TTL
        {
            return Ok(id.clone());
        }
        let mut devices = self.available().await?;
        let mut picked = self.pick(&devices, state.preferred.as_ref());
        if picked.is_none() && origin == ChangeOrigin::User {
            match self.launcher.launch().await {
                Ok(()) => {
                    for _ in 0..DEVICE_WAIT_ATTEMPTS {
                        tokio::time::sleep(DEVICE_WAIT_INTERVAL).await;
                        devices = self.available().await?;
                        picked = self.pick(&devices, state.preferred.as_ref());
                        if picked.is_some() {
                            break;
                        }
                    }
                }
                Err(e) if devices.is_empty() => return Err(e),
                Err(_) => {}
            }
        }
        let id = picked
            .or_else(|| devices.first().map(|d| d.id.clone()))
            .ok_or(SpotifyError::NoDevice)?;
        state.cached = Some((id.clone(), Instant::now()));
        Ok(id)
    }
}
#[derive(Clone, Copy)]
struct Anchor {
    position: i64,
    duration: i64,
    at: Instant,
    playing: bool,
}
impl Anchor {
    fn position(self) -> i64 {
        let elapsed = if self.playing {
            i64::try_from(self.at.elapsed().as_millis()).unwrap_or(i64::MAX)
        } else {
            0
        };
        let value = self.position.saturating_add(elapsed).max(0);
        if self.duration > 0 {
            value.min(self.duration)
        } else {
            value
        }
    }
}
enum Command {
    Load(u64, BackendRun, usize, i64, bool, ChangeOrigin),
    Upcoming(u64, BackendRun, ItemKey),
    Item(ItemKey, i64),
    Play(ChangeOrigin),
    Pause,
    Seek(i64),
    Volume(i32),
    Repeat(bool),
    Stop,
}
struct Envelope {
    command: Command,
    done: oneshot::Sender<()>,
}
/// All requests and polls run on one actor; dropped command futures never cancel requests.
pub struct SpotifyBackend {
    commands: mpsc::UnboundedSender<Envelope>,
    events: broadcast::Sender<BackendEvent>,
    anchor: Arc<RwLock<Anchor>>,
    devices: Arc<SpotifyDeviceResolver>,
}
impl SpotifyBackend {
    pub fn new(api: Arc<dyn SpotifyPlayerApi>, devices: Arc<SpotifyDeviceResolver>) -> Self {
        let (commands, rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(BACKEND_EVENT_CAPACITY);
        let anchor = Arc::new(RwLock::new(Anchor {
            position: 0,
            duration: 0,
            at: Instant::now(),
            playing: false,
        }));
        tokio::spawn(Actor::new(api, devices.clone(), events.clone(), anchor.clone()).run(rx));
        Self {
            commands,
            events,
            anchor,
            devices,
        }
    }
    async fn command(&self, command: Command) {
        let (done, wait) = oneshot::channel();
        if self.commands.send(Envelope { command, done }).is_ok() {
            let _ = wait.await;
        }
    }
}
struct Actor {
    api: Arc<dyn SpotifyPlayerApi>,
    devices: Arc<SpotifyDeviceResolver>,
    events: broadcast::Sender<BackendEvent>,
    anchor: Arc<RwLock<Anchor>>,
    /// Like `anchor`, but follows every report, also where the published position need not change.
    exact: Anchor,
    items: Vec<RunItem>,
    index: usize,
    stop: usize,
    load: u64,
    device: String,
    holding: bool,
    started: bool,
    /// The device plays a list this app did not send, so any song can follow in it.
    adopted: bool,
    /// The run holds, or held, songs of a pair.
    paired: bool,
    intended: bool,
    repeat: bool,
    volume: i32,
    playing_seen: bool,
    unknown: Option<String>,
    unknown_count: usize,
    stopped_count: usize,
    null_count: usize,
    settle: Instant,
    raw_position: i64,
    progress_at: Instant,
    recoveries: usize,
    recovery_at: Option<Instant>,
    poll_at: Option<Instant>,
    reload: Option<(Instant, Vec<RunItem>, ItemKey)>,
    volume_at: Option<Instant>,
    manual_pause_until: Option<Instant>,
    /// The end of the last song was already corrected once after its timer fired.
    end_corrected: bool,
    /// The boundary is not checked again before this.
    boundary_after: Instant,
    start_at: Instant,
    repeat_dirty: bool,
    volume_dirty: bool,
}
impl Actor {
    fn new(
        api: Arc<dyn SpotifyPlayerApi>,
        devices: Arc<SpotifyDeviceResolver>,
        events: broadcast::Sender<BackendEvent>,
        anchor: Arc<RwLock<Anchor>>,
    ) -> Self {
        let exact = *anchor.read().expect("anchor poisoned");
        Self {
            api,
            devices,
            events,
            anchor,
            exact,
            items: vec![],
            index: 0,
            stop: 0,
            load: 0,
            device: String::new(),
            holding: false,
            started: false,
            adopted: false,
            paired: false,
            intended: false,
            repeat: false,
            volume: 50,
            playing_seen: false,
            unknown: None,
            unknown_count: 0,
            stopped_count: 0,
            null_count: 0,
            settle: Instant::now(),
            raw_position: -1,
            progress_at: Instant::now(),
            recoveries: 0,
            recovery_at: None,
            poll_at: None,
            reload: None,
            volume_at: None,
            manual_pause_until: None,
            end_corrected: false,
            boundary_after: Instant::now(),
            start_at: Instant::now(),
            repeat_dirty: true,
            volume_dirty: true,
        }
    }
    fn emit(&self, event: BackendEvent) {
        let _ = self.events.send(event);
    }
    fn a(&self) -> Anchor {
        *self.anchor.read().expect("anchor poisoned")
    }
    fn anchor(&mut self, position: i64, duration: i64, playing: bool) {
        self.note_position(position, duration, playing);
        *self.anchor.write().expect("anchor poisoned") = self.exact;
    }
    fn note_position(&mut self, position: i64, duration: i64, playing: bool) {
        self.exact = Anchor {
            position: position.max(0),
            duration,
            playing,
            at: Instant::now(),
        };
    }
    fn report(&self, playing: bool, by_player: bool) {
        self.emit(BackendEvent::PlayingChanged {
            load_id: self.load,
            is_playing: playing,
            buffering: false,
            by_player,
        });
    }
    fn position_event(&self) {
        let a = self.a();
        self.emit(BackendEvent::PositionDiscontinuity {
            load_id: self.load,
            position_ms: a.position(),
            duration_ms: a.duration,
        });
    }
    fn key(&self) -> Option<ItemKey> {
        self.items.get(self.index).map(RunItem::key)
    }
    fn duration(&self) -> i64 {
        self.items.get(self.index).map_or(0, Self::duration_of)
    }
    fn duration_of(item: &RunItem) -> i64 {
        match item {
            RunItem::Song { track, .. } => track.duration_ms.unwrap_or(0),
            RunItem::Break { .. } => 0,
        }
    }
    fn has_pairs(items: &[RunItem]) -> bool {
        items.iter().any(|i| i.block_end_uid().is_some())
    }
    fn id(item: &RunItem) -> &str {
        match item {
            RunItem::Song { track, .. } => normalize_spotify_track_id(&track.id),
            RunItem::Break { .. } => "",
        }
    }
    fn matches(item: &RunItem, s: &SpotifyPlayback) -> bool {
        let id = Self::id(item);
        id == s.id || s.linked_from.as_deref() == Some(id)
    }
    /// The last item of the block of two or more songs that the item at `start` belongs to.
    fn block_end_at(&self, start: usize) -> Option<usize> {
        let end = self.items.get(start)?.block_end_uid()?;
        let remaining = self.items[start..]
            .iter()
            .take_while(|item| item.block_end_uid() == Some(end))
            .count();
        Some(start + remaining - 1)
    }

    fn snapshot_index(&self, snapshot: &SpotifyPlayback) -> Option<usize> {
        self.items
            .iter()
            .enumerate()
            .skip(self.index)
            .find(|(_, item)| Self::matches(item, snapshot))
            .map(|(index, _)| index)
            .or_else(|| {
                self.items
                    .iter()
                    .position(|item| Self::matches(item, snapshot))
            })
    }

    /// The device crossed an edited singleton's boundary before we could stop its old list.
    /// Once it starts the next block, let that block finish rather than pause or reload it.
    fn keep_entered_block(&mut self, index: usize) -> bool {
        if index > self.stop
            && self.items[self.stop].block_end_uid().is_none()
            && let Some(end) = self.block_end_at(self.stop + 1)
            && index <= end
        {
            self.stop = end;
            return true;
        }
        false
    }

    /// The user picked the song at `index`, behind the item where the device should stop, on the
    /// device: it is too far or too early for the device to have got there by itself. Playback
    /// follows such a pick when the run has pairs, as it always does inside the run.
    fn follow_pick(&mut self, index: usize) -> bool {
        if !self.paired || index <= self.stop {
            return false;
        }
        let between = &self.items[(self.index + 1).min(self.stop + 1)..=self.stop];
        let between: i64 = between.iter().map(Self::duration_of).sum();
        let left = self.exact.duration - self.exact.position() + between;
        if index == self.stop + 1 && left <= MAX_CROSSFADE_MS {
            return false;
        }
        self.stop = self.items.len() - 1;
        self.reload = None;
        true
    }

    /// The current song is the last one of the list this app sent, so nothing that must not play
    /// follows it there.
    fn at_list_end(&self) -> bool {
        !self.adopted && self.index + 1 == self.items.len()
    }

    /// Whether the last song of the list has played to within `margin` of its end, as far as the
    /// time since the last poll tells.
    fn last_song_over(&self, margin: i64) -> bool {
        self.intended
            && self.playing_seen
            && !self.repeat
            && self.index + 1 == self.items.len()
            && self.exact.duration > 0
            && self.exact.position() >= self.exact.duration - margin
    }

    /// Whether a device that does not play stands where Spotify stops after its list: at the end,
    /// or back at the start of the list or song.
    fn stopped_at_edge(&self, s: &SpotifyPlayback) -> bool {
        self.snapshot_index(s) != Some(self.index)
            || s.position_ms <= END_TOLERANCE_MS
            || s.position_ms >= s.duration_ms - END_TOLERANCE_MS
    }

    fn schedule_poll(&mut self) {
        self.poll_at = (self.holding && self.started).then(|| {
            let a = self.a();
            let wait = if !self.intended {
                POLL_PAUSED_MS
            } else if a.duration > 0 && a.duration - a.position() < 5_000 {
                POLL_NEAR_END_MS
            } else {
                POLL_PLAYING_MS
            };
            Instant::now() + Duration::from_millis(wait)
        });
    }
    /// When the current song must end the run: at its calculated end when it is the last one of the
    /// list, else a little earlier, so that the next song of the list is not heard.
    fn boundary_at(&self) -> Option<Instant> {
        let a = self.exact;
        let lead = if self.at_list_end() { 0 } else { END_LEAD_MS };
        (self.holding
            && self.started
            && (self.playing_seen || self.at_list_end())
            && self.intended
            && !self.repeat
            && self.index == self.stop
            && a.playing
            && a.duration > 0)
            .then(|| {
                let left = u64::try_from(a.duration - a.position() - lead).unwrap_or(0);
                (Instant::now() + Duration::from_millis(left)).max(self.boundary_after)
            })
    }
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Envelope>) {
        loop {
            let boundary = self.boundary_at();
            let deadline = [
                self.poll_at,
                boundary,
                self.reload.as_ref().map(|r| r.0),
                self.volume_at,
            ]
            .into_iter()
            .flatten()
            .min();
            tokio::select! {
                envelope = rx.recv() => {
                    let Some(envelope) = envelope else { break };
                    if let Err(e) = self.handle(envelope.command).await { self.fail(&e).await; }
                    let _ = envelope.done.send(());
                }
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                    if let Err(e) = self.timers(boundary).await { self.fail(&e).await; }
                }
            }
        }
        if self.started && self.intended {
            let _ = self.api.pause(&self.device).await;
        }
    }
    async fn fail(&mut self, error: &SpotifyError) {
        tracing::warn!(%error, load_id = self.load, "Spotify Connect command failed");
        if self.started
            && self.intended
            && let Err(pause_error) = self.api.pause(&self.device).await
        {
            tracing::warn!(%pause_error, "Spotify could not stop after a playback failure");
        }
        self.emit(BackendEvent::Error {
            load_id: self.load,
            key: self.key(),
            message: error.to_string(),
        });
        self.intended = false;
        self.started = false;
        self.poll_at = None;
        self.reload = None;
        let a = self.a();
        self.anchor(a.position(), a.duration, false);
    }
    /// Activation can transiently reject volume/repeat despite accepting play. Keep the
    /// successful run and retry unsent settings on its next poll (Android parity).
    async fn apply_settings(&mut self) {
        if !self.started {
            return;
        }
        if self.repeat_dirty {
            self.repeat_dirty = self.api.repeat(self.repeat, &self.device).await.is_err();
        }
        if self.volume_dirty && self.volume_at.is_none() {
            self.volume_dirty = self.api.volume(self.volume, &self.device).await.is_err();
        }
    }
    async fn start(
        &mut self,
        position: i64,
        origin: ChangeOrigin,
        adopt: bool,
    ) -> Result<(), SpotifyError> {
        if self.a().playing {
            self.report(false, false);
        }
        self.device = self.devices.resolve(origin).await?;
        let snapshot = self.api.current_playback().await?;
        if snapshot.as_ref().is_some_and(|s| s.shuffle) {
            self.api.shuffle(false, &self.device).await?;
        }
        let adopted = adopt
            && !Self::has_pairs(&self.items)
            && snapshot.as_ref().is_some_and(|s| {
                s.is_playing
                    && Self::matches(&self.items[self.index], s)
                    && (s.position_ms - position).abs() <= ADOPT_TOLERANCE_MS
            });
        if !adopted {
            let request = PlayRequest {
                uris: self
                    .items
                    .iter()
                    .map(|i| format!("spotify:track:{}", Self::id(i)))
                    .collect(),
                offset: self.index,
                position_ms: position.max(0),
                device_id: self.device.clone(),
            };
            if let Err(error) = self.api.play(request.clone()).await {
                self.devices.invalidate().await;
                let fresh = self.devices.resolve(origin).await?;
                if fresh == self.device {
                    return Err(error);
                }
                self.device = fresh;
                self.api
                    .play(PlayRequest {
                        device_id: self.device.clone(),
                        ..request
                    })
                    .await?;
            }
        }
        self.started = true;
        self.adopted = adopted;
        self.intended = true;
        self.playing_seen = adopted;
        self.repeat_dirty = true;
        self.volume_dirty = true;
        self.volume_at = None;
        self.apply_settings().await;
        self.start_at = Instant::now();
        self.manual_pause_until = None;
        self.settle = Instant::now() + Duration::from_millis(SETTLE_WINDOW_MS);
        self.raw_position = -1;
        self.progress_at = Instant::now();
        self.stopped_count = 0;
        self.unknown_count = 0;
        let (position, duration) = if adopted {
            let s = snapshot.expect("adopt checked");
            (s.position_ms, s.duration_ms)
        } else {
            (position, self.duration())
        };
        self.anchor(position, duration, adopted);
        // The end of the song counts from here until the first report.
        self.exact.playing = true;
        self.end_corrected = false;
        self.boundary_after = Instant::now();
        if let Some(key) = self.key() {
            self.emit(BackendEvent::ItemStarted {
                load_id: self.load,
                key,
            });
        }
        self.report(adopted, false);
        self.position_event();
        self.schedule_poll();
        Ok(())
    }
    async fn handle(&mut self, command: Command) -> Result<(), SpotifyError> {
        match command {
            Command::Load(id, run, index, position, play, origin) => {
                self.load = id;
                self.items = run.items;
                self.paired = Self::has_pairs(&self.items);
                self.index = index;
                self.stop = self.items.len().saturating_sub(1);
                self.holding = !self.items.is_empty() && index < self.items.len();
                self.started = false;
                self.intended = play;
                self.poll_at = None;
                self.reload = None;
                self.recoveries = 0;
                self.recovery_at = None;
                self.anchor(position, self.duration(), false);
                if self.holding && play {
                    self.start(position, origin, true).await?;
                }
            }
            Command::Upcoming(id, run, current) if id == self.load => {
                self.paired |= Self::has_pairs(&run.items);
                let Some(index) = self.items.iter().position(|i| i.key() == current) else {
                    return Ok(());
                };
                let Some(next) = run.items.iter().position(|i| i.key() == current) else {
                    return Ok(());
                };
                let old = &self.items[index..];
                let new = &run.items[next..];
                if new.len() <= old.len() && new == &old[..new.len()] {
                    self.stop = index + new.len() - 1;
                    self.reload = None;
                } else if let Some(end) = self.block_end_at(index) {
                    // A reload would restart a member of the playing block.
                    self.stop = if new.starts_with(old) {
                        self.items.len() - 1
                    } else {
                        end
                    };
                    self.reload = None;
                } else if let Some(end) = self.block_end_at(index + 1).filter(|_| self.intended) {
                    // The next block may start before a reload would be done.
                    let a = self.a();
                    self.stop = if new.starts_with(old) {
                        self.items.len() - 1
                    } else if self.index > index
                        || (a.playing
                            && a.duration - a.position() <= END_LEAD_MS + END_TOLERANCE_MS)
                    {
                        end
                    } else {
                        index
                    };
                    self.reload = None;
                } else {
                    self.reload = Some((Instant::now() + RELOAD_DEBOUNCE, run.items, current));
                }
            }
            Command::Item(key, position) => {
                if let Some(index) = self.items.iter().position(|i| i.key() == key) {
                    self.index = index;
                    if self.intended {
                        self.start(position, ChangeOrigin::User, false).await?;
                    } else {
                        self.started = false;
                        self.anchor(position, self.duration(), false);
                    }
                }
            }
            Command::Play(origin) if self.holding => {
                self.recoveries = 0;
                self.start(self.a().position(), origin, false).await?;
            }
            Command::Upcoming(..) | Command::Play(_) => {}
            Command::Pause => {
                if self.started
                    && let Err(e) = self.api.pause(&self.device).await
                    && self
                        .api
                        .current_playback()
                        .await?
                        .is_some_and(|s| s.is_playing)
                {
                    return Err(e);
                }
                let a = self.a();
                self.anchor(a.position(), a.duration, false);
                self.intended = false;
                self.manual_pause_until = Some(Instant::now() + Duration::from_millis(5_000));
                self.report(false, false);
                self.schedule_poll();
            }
            Command::Seek(position) => {
                if self.started {
                    self.api.seek(position.max(0), &self.device).await?;
                }
                let a = self.a();
                self.anchor(position, a.duration, a.playing);
                self.position_event();
                self.settle = Instant::now() + Duration::from_millis(SETTLE_WINDOW_MS);
                self.raw_position = -1;
                self.end_corrected = false;
                self.boundary_after = Instant::now();
            }
            Command::Volume(value) => {
                self.volume = value.clamp(0, 100);
                self.volume_dirty = true;
                self.volume_at = Some(Instant::now() + VOLUME_DEBOUNCE);
            }
            Command::Repeat(one) => {
                self.repeat = one;
                self.repeat_dirty = true;
                self.apply_settings().await;
            }
            Command::Stop => {
                if self.started && self.intended {
                    self.api.pause(&self.device).await?;
                }
                self.holding = false;
                self.started = false;
                self.intended = false;
                self.poll_at = None;
                self.reload = None;
                let a = self.a();
                self.anchor(a.position(), a.duration, false);
            }
        }
        Ok(())
    }
    async fn timers(&mut self, boundary: Option<Instant>) -> Result<(), SpotifyError> {
        let now = Instant::now();
        if self.volume_at.is_some_and(|t| t <= now) {
            self.volume_at = None;
            self.apply_settings().await;
        }
        if self.reload.as_ref().is_some_and(|r| r.0 <= now) {
            let (_, items, key) = self.reload.take().expect("due");
            let position = self.a().position();
            self.index = items.iter().position(|i| i.key() == key).unwrap_or(0);
            self.stop = items.len().saturating_sub(1);
            self.items = items;
            if self.intended {
                self.start(position, ChangeOrigin::Sync, false).await?;
            } else {
                self.started = false;
                self.poll_at = None;
            }
        }
        if boundary.is_some_and(|t| t <= now) {
            let snapshot = self.api.current_playback().await?;
            self.check_boundary(snapshot).await?;
        } else if self.poll_at.is_some_and(|t| t <= now) {
            let snapshot = self.api.current_playback().await?;
            self.accept(snapshot).await?;
            self.schedule_poll();
        }
        Ok(())
    }
    /// The time calculated by [`boundary_at`](Self::boundary_at) has come: ends the run unless the
    /// device says that the song goes on.
    async fn check_boundary(
        &mut self,
        snapshot: Option<SpotifyPlayback>,
    ) -> Result<(), SpotifyError> {
        self.boundary_after = Instant::now() + Duration::from_millis(POLL_NEAR_END_MS);
        let at_list_end = self.at_list_end();
        if at_list_end {
            // It can be over before the first poll, after resuming or seeking close to the end.
            self.playing_seen = true;
        }
        let Some(s) = snapshot.as_ref().filter(|s| s.is_playing) else {
            if !at_list_end {
                return self.finish_boundary().await;
            }
            if snapshot.as_ref().is_none_or(|s| self.stopped_at_edge(s)) {
                self.end();
                return Ok(());
            }
            self.accept(snapshot).await?;
            if self.holding && self.intended && !self.exact.playing {
                // Paused on the device in the last moments of the song.
                self.intended = false;
                self.report(false, true);
            }
            return Ok(());
        };
        if Self::matches(&self.items[self.index], s) {
            let left = s.duration_ms - s.position_ms;
            if left > END_LEAD_MS + END_TOLERANCE_MS {
                return self.accept(snapshot).await;
            }
            if at_list_end && left >= END_MARGIN_MS && !self.end_corrected {
                self.end_corrected = true;
                self.boundary_after = Instant::now();
                self.note_position(s.position_ms, s.duration_ms, true);
                return Ok(());
            }
        } else if self
            .snapshot_index(s)
            .is_some_and(|index| self.keep_entered_block(index) || self.follow_pick(index))
        {
            return self.accept(snapshot).await;
        }
        self.finish_boundary().await
    }
    fn end(&mut self) {
        if !self.playing_seen || !self.holding {
            return;
        }
        self.started = false;
        self.holding = false;
        self.poll_at = None;
        self.reload = None;
        let a = self.a();
        self.anchor(a.position(), a.duration, false);
        self.emit(BackendEvent::RunEnded { load_id: self.load });
    }
    async fn finish_boundary(&mut self) -> Result<(), SpotifyError> {
        if !self.playing_seen {
            return Ok(());
        }
        if let Err(error) = self.api.pause(&self.device).await {
            if !matches!(error, SpotifyError::Http { .. }) {
                return Err(error);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.api.current_playback().await?.is_some_and(|s| {
                s.is_playing
                    && (!Self::matches(&self.items[self.index], &s)
                        || s.duration_ms - s.position_ms > END_LEAD_MS)
            }) {
                self.api.pause(&self.device).await?;
            }
        }
        self.end();
        Ok(())
    }
    async fn recover(&mut self, reason: &str) -> Result<(), SpotifyError> {
        if !self.intended {
            return Ok(());
        }
        let cooldown = Duration::from_millis(if self.recoveries == 0 { 2_500 } else { 4_000 });
        if self.recovery_at.is_some_and(|at| at.elapsed() < cooldown) {
            return Ok(());
        }
        if self.recoveries >= MAX_RECOVERY_ATTEMPTS {
            return Err(SpotifyError::Http {
                status: 0,
                message: reason.into(),
            });
        }
        self.recoveries += 1;
        self.recovery_at = Some(Instant::now());
        self.start(self.raw_position.max(0), ChangeOrigin::Sync, false)
            .await
    }
    async fn accept(&mut self, snapshot: Option<SpotifyPlayback>) -> Result<(), SpotifyError> {
        if self
            .manual_pause_until
            .is_some_and(|at| Instant::now() < at)
        {
            return Ok(());
        }
        let Some(s) = snapshot else {
            if self.last_song_over(0) {
                self.end();
                return Ok(());
            }
            self.null_count += 1;
            if self.null_count >= 3 && Instant::now() >= self.settle {
                self.recover("Spotify snapshot unavailable after interruption")
                    .await?;
            }
            return Ok(());
        };
        self.null_count = 0;
        let mapped = self.snapshot_index(&s);
        let settling = Instant::now() < self.settle;
        if settling
            && (mapped != Some(self.index)
                || (s.position_ms - self.a().position()).abs() > ADOPT_TOLERANCE_MS)
        {
            return Ok(());
        }
        if mapped == Some(self.index) {
            self.settle = Instant::now();
        }
        if self.last_song_over(END_WINDOW_MS) {
            // Spotify stops at the end of its list, often back at the start of it, or goes on
            // with songs of its own choice.
            if !s.is_playing && self.stopped_at_edge(&s) {
                self.end();
                return Ok(());
            }
            if s.is_playing && mapped.is_none() {
                return self.finish_boundary().await;
            }
        }
        if self.intended
            && !self.playing_seen
            && self.start_at.elapsed() >= Duration::from_millis(STALL_MS)
        {
            return self
                .recover("Spotify playback stalled while reporting playing")
                .await;
        }
        let Some(index) = mapped else {
            if self.unknown.as_ref() == Some(&s.id) {
                self.unknown_count += 1;
            } else {
                self.unknown = Some(s.id);
                self.unknown_count = 1;
            }
            if self.unknown_count >= 2 {
                self.end();
            }
            return Ok(());
        };
        self.unknown = None;
        self.unknown_count = 0;
        if index < self.index && !settling {
            if !s.is_playing && self.index >= self.stop {
                self.end();
            }
            return Ok(());
        }
        if index > self.stop
            && !self.keep_entered_block(index)
            && !(s.is_playing && self.follow_pick(index))
        {
            return self.finish_boundary().await;
        }
        let changed = index != self.index;
        if changed {
            self.index = index;
            self.playing_seen = false;
            self.raw_position = -1;
            self.stopped_count = 0;
            self.end_corrected = false;
            self.boundary_after = Instant::now();
            self.emit(BackendEvent::ItemStarted {
                load_id: self.load,
                key: self.items[index].key(),
            });
        }
        let duration = if s.duration_ms > 0 {
            s.duration_ms
        } else {
            self.duration()
        };
        if s.is_playing {
            self.playing_seen = true;
        }
        if s.shuffle
            && let Err(error) = self.api.shuffle(false, &self.device).await
        {
            tracing::debug!(%error, "Spotify shuffle correction will retry at the next poll");
        }
        self.apply_settings().await;
        if !s.is_playing
            && self.playing_seen
            && !self.repeat
            && duration > 0
            && s.position_ms >= duration - END_TOLERANCE_MS
        {
            self.stopped_count += 1;
            if self.stopped_count >= STOPPED_AT_END_POLLS {
                if index >= self.stop {
                    self.end();
                } else {
                    self.index += 1;
                    self.start(0, ChangeOrigin::Sync, false).await?;
                }
                return Ok(());
            }
        } else {
            self.stopped_count = 0;
        }
        let a = self.a();
        // Connect provides snapshots, not repeat events. Explicit seeks and every reload/retry
        // clear raw_position; only a playing near-end to near-start wrap signals repeat-one.
        let since_progress =
            i64::try_from(self.progress_at.elapsed().as_millis()).unwrap_or(i64::MAX);
        let wrap_window = since_progress.saturating_add(DRIFT_TOLERANCE_MS);
        let repeated = self.repeat
            && !changed
            && a.playing
            && s.is_playing
            && duration > 0
            && self.raw_position > s.position_ms
            && duration.saturating_sub(self.raw_position) <= wrap_window
            && s.position_ms <= wrap_window;
        let state_changed = a.playing != s.is_playing;
        if !s.is_playing
            && self.playing_seen
            && self.intended
            && (duration == 0 || s.position_ms < duration - END_WINDOW_MS)
        {
            self.intended = false;
            self.report(false, true);
        } else if s.is_playing && state_changed {
            self.report(true, !self.intended);
            self.intended = true;
        }
        if s.is_playing {
            if s.position_ms == self.raw_position {
                if self.progress_at.elapsed() >= Duration::from_millis(STALL_MS) {
                    self.recover("Spotify playback stalled while reporting playing")
                        .await?;
                    return Ok(());
                }
            } else {
                self.raw_position = s.position_ms;
                self.progress_at = Instant::now();
                if self.recoveries > 0 && s.position_ms > a.position {
                    self.recoveries = 0;
                }
            }
        } else {
            self.progress_at = Instant::now();
        }
        if changed
            || repeated
            || state_changed
            || (a.position() - s.position_ms).abs() > DRIFT_TOLERANCE_MS
            || a.duration != duration
        {
            self.anchor(s.position_ms, duration, s.is_playing);
            if repeated {
                self.emit(BackendEvent::ItemRepeated { load_id: self.load });
            }
            self.position_event();
        } else {
            self.note_position(s.position_ms, duration, s.is_playing);
        }
        Ok(())
    }
}
#[async_trait]
impl Backend for SpotifyBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Spotify
    }
    fn subscribe(&self) -> broadcast::Receiver<BackendEvent> {
        self.events.subscribe()
    }
    async fn load(
        &self,
        id: u64,
        run: BackendRun,
        index: usize,
        position: i64,
        play: bool,
        origin: ChangeOrigin,
    ) {
        self.command(Command::Load(id, run, index, position, play, origin))
            .await;
    }
    async fn update_upcoming(&self, id: u64, run: BackendRun, current: ItemKey) {
        self.command(Command::Upcoming(id, run, current)).await;
    }
    async fn seek_to_item(&self, key: ItemKey, position: i64) {
        self.command(Command::Item(key, position)).await;
    }
    async fn play(&self, origin: ChangeOrigin) {
        self.command(Command::Play(origin)).await;
    }
    async fn pause(&self) {
        self.command(Command::Pause).await;
    }
    async fn seek_to(&self, position: i64) {
        self.command(Command::Seek(position)).await;
    }
    async fn set_volume(&self, volume: i32) {
        self.command(Command::Volume(volume)).await;
    }
    async fn set_repeat_one(&self, one: bool) {
        self.command(Command::Repeat(one)).await;
    }
    async fn stop(&self) {
        self.command(Command::Stop).await;
    }
    async fn prepare(&self, origin: ChangeOrigin) -> bool {
        self.devices.resolve(origin).await.is_ok()
    }
    fn position_ms(&self) -> i64 {
        self.anchor.read().expect("anchor poisoned").position()
    }
    fn duration_ms(&self) -> i64 {
        self.anchor.read().expect("anchor poisoned").duration
    }
}
