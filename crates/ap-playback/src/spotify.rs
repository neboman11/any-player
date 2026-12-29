//! Serialized Spotify Connect control. No audio decoding or Spotify queue endpoint.
//!
//! # The end of a run
//!
//! [`Actor::boundary_at`] calculates when the last song of the run ends. That is only a reason to ask
//! the device: [`Actor::accept`] alone decides, on every report, whether it was asked for by this
//! timer or by the regular poll. "At the end" means that the calculated end was reached.
//!
//! | Report | What happens |
//! |---|---|
//! | Stopped with at most [`END_MARGIN_MS`] left | end |
//! | At the end: stopped at the start of the song or list, or at an unknown song | end |
//! | Stopped at a song behind the last one | end |
//! | Stopped anywhere else | a pause by the user |
//! | Plays a song behind the last one, picked by the user | playback follows |
//! | Plays a song behind the last one, reached by itself | pause the device, then end |
//! | At the end: plays an unknown song (Autoplay), or reports nothing | pause the device, then end |
//! | Plays the last song, and in the list that this app sent one follows that must not play | with at most [`END_EARLY_MS`] left: pause the device, then end; the rest of the song is lost |
//! | Plays the last song otherwise, however little is left, also in a list that this app did not send | ask again; never an end |
//! | Before the end: plays an unknown song in two reports | end, without a pause: the user plays something else there |
//! | The pause failed, or the request did in the last [`NEAR_END_MS`] | ask again after [`RECHECK`], from the fourth time on after twice as long as before, up to [`MAX_RETRY`] |
//! | An earlier regular request failed | error: playback stops |
//!
//! A pause that failed leaves a pending hand-over ([`Actor::handover`]): the last song is over, whatever
//! the calculated end says, and every failed request is only tried again. It ends the run once the
//! device was paused or plays nothing. It is dropped when the device plays a song of the run again, and
//! when a new run, a seek that was carried out, a pause or a resume replaces it.
//!
//! A command (new run, seek, pause, resume) that arrives while the device is asked wins: the answer is
//! thrown away. One that arrives while the device is being paused is carried out after that, on a run
//! that has ended.
//!
//! # Near the end of a song
//!
//! The device can have gone on to the next song without a report. So a seek, "repeat one" and a
//! switch to another copy of the song ask it first ([`Actor::locate`]):
//!
//! | Answer | Seek | Repeat one | Other copy |
//! |---|---|---|---|
//! | the song is still there | done | sent | done |
//! | another song | dropped, and the song there is reported | the same | the same |
//! | none | dropped | sent with the next report | done or dropped with the next report |
//!
//! # Equal songs after each other
//!
//! A report does not tell which copy plays. The next one has started when the song has reached its end
//! and started over, unless the device is known to repeat it: "repeat one" counts only from when the
//! device has accepted it ([`Actor::loops`]). When a report fits neither that nor the song playing on,
//! nobody knows which copy plays. Then "repeat one" is not sent until another song or start settles it.
use crate::backend::{BACKEND_EVENT_CAPACITY, Backend, BackendEvent, BackendRun, ItemKey, RunItem};
use crate::state::ChangeOrigin;
use ap_model::{BackendKind, normalize_spotify_track_id};
use async_trait::async_trait;
use std::future::Future;
use std::pin::Pin;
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
/// A song that stopped with no more than this left has ended.
pub const END_MARGIN_MS: i64 = 250;
/// The last song of the run is stopped with this left when a song follows in the list that this app
/// sent that must not be heard.
const END_EARLY_MS: i64 = END_LEAD_MS + 100;
/// The device is asked more often when a song has less than this left.
const NEAR_END_MS: i64 = 5_000;
/// How soon the device is asked again when the last song should be over and is not.
pub const RECHECK: Duration = Duration::from_millis(250);
/// After this many questions they get rarer.
const FAST_RECHECKS: u32 = 8;
/// The longest time between two tries after failed ones.
const MAX_RETRY: Duration = Duration::from_secs(30);
/// Spotify's longest crossfade.
const MAX_CROSSFADE_MS: i64 = 12_000;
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
    /// With `true` the current song plays on, whatever the change.
    Upcoming(u64, BackendRun, ItemKey, bool),
    Item(ItemKey, i64),
    Play(ChangeOrigin),
    Pause,
    Seek(ItemKey, i64),
    Volume(i32),
    Repeat(Option<ItemKey>),
    Stop,
}
struct Envelope {
    command: Command,
    done: oneshot::Sender<()>,
}
/// How the last song of a run has ended.
enum Ending {
    Stopped,
    /// The device plays, or is about to play, something else.
    Playing,
    /// The device reports nothing.
    Unknown,
}
/// Where the device is when a command arrives for the current song.
#[derive(PartialEq)]
enum Place {
    AtSong,
    /// It plays or stopped at another song, which was taken in as a report.
    Elsewhere,
    Unknown,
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
type Report = Result<Option<SpotifyPlayback>, SpotifyError>;
/// A question to the device that is still open.
struct Question {
    /// Asked because the last song should be over.
    at_end: bool,
    report: Pin<Box<dyn Future<Output = Report> + Send>>,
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
    /// The item to play again and again.
    repeat: Option<ItemKey>,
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
    /// The device is not asked about the end again before this.
    recheck_at: Instant,
    checks: u32,
    /// Failed questions and pauses at the end since the last success.
    failures: u32,
    /// The run is over, but the device, which plays something else, could not be paused yet.
    handover: bool,
    /// Another copy of the current song to switch to once the device is known to be still at it.
    copy: Option<(BackendRun, ItemKey)>,
    start_at: Instant,
    /// The setting that the device has accepted; `None` after a failed request.
    repeat_sent: Option<bool>,
    /// The next item is the same song, and the device can be at either.
    unsure: bool,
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
            repeat: None,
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
            recheck_at: Instant::now(),
            checks: 0,
            failures: 0,
            handover: false,
            copy: None,
            start_at: Instant::now(),
            repeat_sent: None,
            unsure: false,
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

    /// The item that the device plays. Of several copies of a song that follow each other it is the
    /// next one once the song has started over by itself.
    fn reported_index(&self, s: &SpotifyPlayback) -> Option<usize> {
        let index = self.snapshot_index(s)?;
        let started_over = index == self.index
            && self.repeat_sent == Some(false)
            && self.is_next_same(s)
            && self.started_over(s);
        Some(index + usize::from(started_over))
    }

    fn is_next_same(&self, s: &SpotifyPlayback) -> bool {
        let next = self.items.get(self.index + 1);
        next.is_some_and(|next| Self::matches(next, s))
    }

    /// Whether the current song has reached its end and started again since the last report, start or
    /// seek.
    fn started_over(&self, s: &SpotifyPlayback) -> bool {
        let since_progress =
            i64::try_from(self.progress_at.elapsed().as_millis()).unwrap_or(i64::MAX);
        let window = since_progress.saturating_add(DRIFT_TOLERANCE_MS);
        s.is_playing
            && self.exact.playing
            && s.duration_ms > 0
            && self.raw_position > s.position_ms
            && s.duration_ms.saturating_sub(self.raw_position) <= window
            && s.position_ms <= window
    }

    /// Whether `s`, a report of the current song, can as well be about the next item.
    fn is_unsure(&self, s: &SpotifyPlayback) -> bool {
        if self.loops() || !self.is_next_same(s) {
            return false;
        }
        let elapsed = i64::try_from(self.exact.at.elapsed().as_millis()).unwrap_or(i64::MAX);
        let ahead = s.position_ms - self.exact.position;
        let goes_on = (-DRIFT_TOLERANCE_MS..=elapsed.saturating_add(ADOPT_TOLERANCE_MS))
            .contains(&ahead)
            // In less time the next copy cannot have come this far.
            && elapsed < s.duration_ms - MAX_CROSSFADE_MS.min(s.duration_ms / 2) - DRIFT_TOLERANCE_MS;
        !goes_on
    }

    /// The device repeats the current song.
    fn loops(&self) -> bool {
        self.repeats() && self.repeat_sent == Some(true)
    }

    /// The current song is the one to repeat, whether or not the device knows that yet.
    fn repeats(&self) -> bool {
        self.repeat.is_some() && self.repeat == self.key()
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
    /// device: it cannot have got there by itself since the last report. Playback follows such a pick
    /// when the run has pairs, as it always does inside the run.
    fn follow_pick(&mut self, index: usize) -> bool {
        if !self.paired || index <= self.stop {
            return false;
        }
        // Each of these songs had to end first, up to a crossfade early.
        let mut needed = -self.exact.position - 1_000;
        for (i, item) in self.items[self.index..index].iter().enumerate() {
            let known = if i == 0 {
                self.exact.duration
            } else {
                Self::duration_of(item)
            };
            needed += known - MAX_CROSSFADE_MS.min(known / 2);
        }
        let elapsed = i64::try_from(self.exact.at.elapsed().as_millis()).unwrap_or(i64::MAX);
        if needed <= elapsed {
            return false;
        }
        self.stop = self.items.len() - 1;
        self.reload = None;
        true
    }

    /// How long before its calculated end the last song of the run is looked at: only when a song
    /// follows on the device that must not play. In a list that this app did not send nobody knows
    /// what follows, if anything.
    fn end_lead(&self) -> i64 {
        if !self.adopted && self.index == self.stop && self.index + 1 < self.items.len() {
            END_LEAD_MS
        } else {
            0
        }
    }

    /// Whether the last song of the run must have ended, as far as the time since the last report
    /// tells.
    fn is_end_due(&self) -> bool {
        self.intended
            && !self.loops()
            && self.index == self.stop
            && self.exact.duration > 0
            && self.exact.position() >= self.exact.duration - self.end_lead() - END_MARGIN_MS
    }

    fn schedule_poll(&mut self) {
        self.poll_at = (self.holding && self.started).then(|| {
            let a = self.a();
            let wait = if !self.intended {
                POLL_PAUSED_MS
            } else if a.duration > 0 && a.duration - a.position() < NEAR_END_MS {
                POLL_NEAR_END_MS
            } else {
                POLL_PLAYING_MS
            };
            Instant::now() + Duration::from_millis(wait)
        });
    }
    /// When to ask the device whether the run is over: at the calculated end of the last song, or a
    /// little earlier when a song follows on the device that must not be heard.
    fn boundary_at(&self) -> Option<Instant> {
        let a = self.exact;
        (self.holding
            && self.started
            && self.intended
            && !self.loops()
            && self.index == self.stop
            && a.playing
            && a.duration > 0)
            .then(|| {
                let left = u64::try_from(a.duration - a.position() - self.end_lead()).unwrap_or(0);
                (Instant::now() + Duration::from_millis(left)).max(self.recheck_at)
            })
    }
    /// The next question about the end is a new one.
    fn reset_checks(&mut self) {
        self.recheck_at = Instant::now();
        self.checks = 0;
        self.failures = 0;
        self.handover = false;
    }
    fn check_again(&mut self) {
        self.checks += 1;
        let wait = if self.checks > FAST_RECHECKS {
            RECHECK * 4
        } else {
            RECHECK
        };
        self.recheck_at = Instant::now() + wait;
    }
    /// Whether a failed request leaves the end of the run open.
    fn is_near_end(&self) -> bool {
        let a = self.exact;
        self.intended
            && !self.loops()
            && self.index == self.stop
            && a.duration > 0
            && a.duration - a.position() < NEAR_END_MS
    }
    /// The device is asked again later, as the end cannot be settled without it.
    fn retry_end(&mut self) {
        let doubled = self.failures.saturating_sub(2).min(8);
        let wait = RECHECK * 2_u32.pow(doubled);
        self.failures += 1;
        self.recheck_at = Instant::now() + wait.min(MAX_RETRY);
        self.poll_at = Some(self.recheck_at);
    }
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Envelope>) {
        let mut question: Option<Question> = None;
        loop {
            let deadline = [
                self.poll_at,
                self.boundary_at(),
                self.reload.as_ref().map(|r| r.0),
                self.volume_at,
            ]
            .into_iter()
            .flatten()
            .min();
            let asking = question.is_some();
            tokio::select! {
                biased;
                envelope = rx.recv() => {
                    let Some(envelope) = envelope else { break };
                    // The answer would be about what was before this command.
                    question = None;
                    if let Err(e) = self.handle(envelope.command).await { self.fail(&e).await; }
                    let _ = envelope.done.send(());
                }
                report = async { question.as_mut().expect("guarded").report.as_mut().await }, if asking => {
                    let at_end = question.take().is_some_and(|q| q.at_end);
                    if let Err(e) = self.on_report(at_end, report).await { self.fail(&e).await; }
                }
                () = sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() && !asking => {
                    match self.timers().await {
                        Ok(next) => question = next,
                        Err(e) => self.fail(&e).await,
                    }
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
        self.handover = false;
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
        let repeat = self.repeats();
        if repeat && self.unsure {
            tracing::debug!("Repeat one waits: Spotify can be at either of two equal songs");
        } else if self.repeat_sent != Some(repeat) {
            let sent = self.api.repeat(repeat, &self.device).await;
            self.repeat_sent = sent.is_ok().then_some(repeat);
        }
        self.apply_volume().await;
    }
    async fn apply_volume(&mut self) {
        if self.started && self.volume_dirty && self.volume_at.is_none() {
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
        self.copy = None;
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
        self.repeat_sent = None;
        self.unsure = false;
        self.volume_dirty = true;
        self.volume_at = None;
        self.apply_settings().await;
        self.start_at = Instant::now();
        self.manual_pause_until = None;
        self.settle = Instant::now() + Duration::from_millis(SETTLE_WINDOW_MS);
        self.stopped_count = 0;
        self.unknown_count = 0;
        let (position, duration) = if adopted {
            let s = snapshot.expect("adopt checked");
            (s.position_ms, s.duration_ms)
        } else {
            (position, self.duration())
        };
        self.raw_position = position.max(0);
        self.progress_at = Instant::now();
        self.anchor(position, duration, adopted);
        // The end of the song counts from here until the first report.
        self.exact.playing = true;
        self.reset_checks();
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
                self.copy = None;
                self.handover = false;
                self.recoveries = 0;
                self.recovery_at = None;
                self.anchor(position, self.duration(), false);
                if self.holding && play {
                    self.start(position, origin, true).await?;
                }
            }
            Command::Upcoming(id, run, current, keep) if id == self.load => {
                self.copy = None;
                if !keep {
                    self.update(run, &current, false);
                } else if self.key().as_ref() == Some(&current) {
                    match self.locate().await? {
                        Place::AtSong => self.update(run, &current, true),
                        Place::Unknown => self.copy = Some((run, current)),
                        Place::Elsewhere => {}
                    }
                }
            }
            Command::Item(key, position) => {
                if let Some(index) = self.items.iter().position(|i| i.key() == key) {
                    self.index = index;
                    if self.intended {
                        self.start(position, ChangeOrigin::User, false).await?;
                    } else {
                        self.started = false;
                        self.handover = false;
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
                self.handover = false;
                self.manual_pause_until = Some(Instant::now() + Duration::from_millis(5_000));
                self.report(false, false);
                self.schedule_poll();
            }
            Command::Seek(key, position) => {
                if self.key().as_ref() != Some(&key) {
                    // It was meant for another song.
                    return Ok(());
                }
                if self.locate().await? != Place::AtSong {
                    if self.holding && self.key() == Some(key) {
                        // The engine shows the new position already.
                        self.position_event();
                    }
                    return Ok(());
                }
                if self.started {
                    self.api.seek(position.max(0), &self.device).await?;
                }
                let a = self.a();
                self.anchor(position, a.duration, a.playing);
                self.position_event();
                self.settle = Instant::now() + Duration::from_millis(SETTLE_WINDOW_MS);
                self.raw_position = position.max(0);
                self.progress_at = Instant::now();
                self.reset_checks();
            }
            Command::Volume(value) => {
                self.volume = value.clamp(0, 100);
                self.volume_dirty = true;
                self.volume_at = Some(Instant::now() + VOLUME_DEBOUNCE);
            }
            Command::Repeat(song) => {
                // This is a setting of the device, whatever it plays.
                let repeats = song.is_some() && song == self.key();
                let place = if repeats {
                    self.locate().await?
                } else {
                    Place::AtSong
                };
                self.repeat = song;
                if place != Place::Unknown {
                    self.apply_settings().await;
                }
            }
            Command::Stop => {
                if self.started && self.intended {
                    self.api.pause(&self.device).await?;
                }
                self.holding = false;
                self.started = false;
                self.intended = false;
                self.handover = false;
                self.poll_at = None;
                self.reload = None;
                let a = self.a();
                self.anchor(a.position(), a.duration, false);
            }
        }
        Ok(())
    }
    /// The songs after `current` changed. With `keep` it plays on, whatever the change.
    fn update(&mut self, run: BackendRun, current: &ItemKey, keep: bool) {
        self.paired |= Self::has_pairs(&run.items);
        let Some(index) = self.items.iter().position(|i| i.key() == *current) else {
            return;
        };
        let Some(next) = run.items.iter().position(|i| i.key() == *current) else {
            return;
        };
        let old = &self.items[index..];
        let new = &run.items[next..];
        let same = |a: &[RunItem], b: &[RunItem]| {
            a.len() <= b.len() && a.iter().zip(b).all(|(a, b)| a.is_same(b))
        };
        // Where the device has to go on at least.
        let least = if keep || self.handover {
            Some(index)
        } else if let Some(end) = self.block_end_at(index) {
            // A reload would restart a member of the playing block.
            Some(end)
        } else {
            // The next block may start before a reload would be done. Only a report tells
            // whether it has; see `keep_entered_block`.
            let next = self.block_end_at(index + 1).filter(|_| self.intended);
            next.map(|end| if self.index > index { end } else { index })
        };
        if same(&new[1..], &old[1..]) && (keep || new[0].is_same(&old[0])) {
            self.stop = index + new.len() - 1;
            self.reload = None;
        } else if let Some(least) = least {
            self.stop = self.take_over(index, new).max(least);
            self.reload = None;
        } else {
            self.reload = Some((Instant::now() + RELOAD_DEBOUNCE, run.items, current.clone()));
        }
    }
    /// Takes over the entries of `new`, which begins with the one at `index`, as far as the device
    /// plays their songs anyway, and returns the last one. It does not go into a block that the
    /// device would leave too early.
    fn take_over(&mut self, index: usize, new: &[RunItem]) -> usize {
        let songs = self.items[index..].iter().zip(new).skip(1);
        let mut kept = songs
            .take_while(|(old, new)| Self::id(old) == Self::id(new))
            .count();
        while kept > 0
            && let Some(end) = new[kept].block_end_uid()
            && new.get(kept + 1).and_then(RunItem::block_end_uid) == Some(end)
        {
            kept -= 1;
        }
        for (i, item) in new.iter().enumerate().take(kept + 1).skip(1) {
            if index + i > self.index {
                self.items[index + i].clone_from(item);
            }
        }
        index + kept
    }
    /// Asks where the device is when it can have gone on from the current song without a report,
    /// which is possible near the end of a song.
    async fn locate(&mut self) -> Result<Place, SpotifyError> {
        let a = self.exact;
        if !self.started
            || !self.intended
            || (!self.handover && a.duration - a.position() > MAX_CROSSFADE_MS.min(a.duration / 2))
        {
            return Ok(Place::AtSong);
        }
        let Ok(Some(s)) = self.api.current_playback().await else {
            return Ok(Place::Unknown);
        };
        if self.reported_index(&s) == Some(self.index) {
            self.unsure |= self.is_unsure(&s);
            return Ok(Place::AtSong);
        }
        self.settle = Instant::now();
        self.accept(Some(s)).await?;
        Ok(Place::Elsewhere)
    }
    /// Does what is due. Returns a question to the device when it is time for one.
    async fn timers(&mut self) -> Result<Option<Question>, SpotifyError> {
        let now = Instant::now();
        if self.volume_at.is_some_and(|t| t <= now) {
            self.volume_at = None;
            self.apply_volume().await;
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
            // The other times belong to the old list.
            return Ok(None);
        }
        let at_end = self.boundary_at().is_some_and(|t| t <= now);
        if !at_end && self.poll_at.is_none_or(|t| t > now) {
            return Ok(None);
        }
        let api = self.api.clone();
        Ok(Some(Question {
            at_end,
            report: Box::pin(async move { api.current_playback().await }),
        }))
    }
    async fn on_report(&mut self, at_end: bool, report: Report) -> Result<(), SpotifyError> {
        let failures = self.failures;
        match report {
            Ok(snapshot) => {
                if at_end {
                    self.check_again();
                }
                self.settle_copy(snapshot.as_ref());
                self.accept(snapshot).await?;
            }
            Err(error) if self.handover || self.is_near_end() => {
                tracing::debug!(%error, "Spotify will be asked about the end again");
                self.retry_end();
            }
            Err(error) => return Err(error),
        }
        if self.failures == failures {
            self.failures = 0;
            self.schedule_poll();
        }
        Ok(())
    }
    /// Switches to the other copy that waits for a report, or drops it when the device has gone on.
    fn settle_copy(&mut self, snapshot: Option<&SpotifyPlayback>) {
        let Some(s) = snapshot else {
            return;
        };
        if let Some((run, current)) = self.copy.take()
            && self.key().as_ref() == Some(&current)
            && self.reported_index(s) == Some(self.index)
        {
            self.update(run, &current, true);
        }
    }
    fn end(&mut self) {
        if !self.playing_seen || !self.holding {
            return;
        }
        self.started = false;
        self.holding = false;
        self.handover = false;
        self.poll_at = None;
        self.reload = None;
        let a = self.a();
        self.anchor(a.position(), a.duration, false);
        self.emit(BackendEvent::RunEnded { load_id: self.load });
    }
    /// Pauses the device, which plays or could play something that does not belong to the run, and
    /// ends the run. A failed pause is tried again with the next report.
    async fn silence_and_end(&mut self, nothing_plays: bool) {
        if let Err(error) = self.api.pause(&self.device).await {
            // Spotify refuses to pause a device that is gone or does not play.
            let refused = matches!(
                error,
                SpotifyError::NoDevice
                    | SpotifyError::Http {
                        status: 403 | 404,
                        ..
                    }
            );
            if !(nothing_plays && refused) {
                tracing::debug!(%error, "Spotify will be paused again at the end");
                self.handover = true;
                self.retry_end();
                return;
            }
        }
        self.playing_seen = true;
        self.end();
    }
    /// Whether the run has ended, and if so whether the device must be paused first. `None` when the
    /// last song goes on or was paused, or another song needs a closer look.
    fn ending(&self, snapshot: Option<&SpotifyPlayback>) -> Option<Ending> {
        let last = self.index == self.stop && !self.loops();
        if !self.intended || !(last || self.handover) {
            return None;
        }
        let due = self.handover || self.is_end_due();
        let Some(s) = snapshot else {
            return due.then_some(Ending::Unknown);
        };
        let left = s.duration_ms - s.position_ms;
        match self.reported_index(s) {
            Some(index) if index == self.index && s.is_playing => {
                let next_would_play = self.end_lead() > 0 && left <= END_EARLY_MS;
                (last && next_would_play).then_some(Ending::Playing)
            }
            Some(index) if index == self.index => (left <= END_MARGIN_MS
                || (due && s.position_ms <= END_MARGIN_MS))
                .then_some(Ending::Stopped),
            Some(index) if index > self.index => None,
            Some(_) if s.is_playing => self.handover.then_some(Ending::Playing),
            None if s.is_playing => due.then_some(Ending::Playing),
            Some(_) | None => due.then_some(Ending::Stopped),
        }
    }
    /// The user has paused on the device.
    fn adopt_pause(&mut self) {
        if self.intended {
            self.intended = false;
            self.report(false, true);
        }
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
        let settling = Instant::now() < self.settle && !self.handover && !self.is_end_due();
        if !settling {
            match self.ending(snapshot.as_ref()) {
                Some(Ending::Stopped) => {
                    self.playing_seen = true;
                    self.end();
                    return Ok(());
                }
                Some(ending) => {
                    self.silence_and_end(matches!(ending, Ending::Unknown))
                        .await;
                    return Ok(());
                }
                None => {}
            }
        }
        let Some(s) = snapshot else {
            self.null_count += 1;
            if self.null_count >= 3 && Instant::now() >= self.settle {
                self.recover("Spotify snapshot unavailable after interruption")
                    .await?;
            }
            return Ok(());
        };
        self.null_count = 0;
        let mapped = self.reported_index(&s);
        if settling
            && (mapped != Some(self.index)
                || (s.position_ms - self.a().position()).abs() > ADOPT_TOLERANCE_MS)
        {
            return Ok(());
        }
        if mapped == Some(self.index) {
            self.settle = Instant::now();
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
            if !s.is_playing && self.playing_seen {
                self.adopt_pause();
            }
            return Ok(());
        }
        if index > self.stop
            && !self.keep_entered_block(index)
            && !(s.is_playing && self.follow_pick(index))
        {
            if s.is_playing {
                self.silence_and_end(false).await;
                return Ok(());
            }
            self.playing_seen = true;
            self.end();
            return Ok(());
        }
        let left = s.duration_ms - s.position_ms;
        if left > MAX_CROSSFADE_MS.min(s.duration_ms / 2) {
            // The song is not about to end, so this is no old report.
            self.handover = false;
        }
        let changed = index != self.index;
        if changed {
            self.unsure = false;
            self.index = index;
            self.playing_seen = false;
            self.raw_position = -1;
            self.stopped_count = 0;
            self.reset_checks();
            self.emit(BackendEvent::ItemStarted {
                load_id: self.load,
                key: self.items[index].key(),
            });
        } else {
            self.unsure |= self.is_unsure(&s);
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
        let left = duration - s.position_ms;
        if !s.is_playing
            && self.playing_seen
            && !self.repeats()
            && index < self.stop
            && duration > 0
            && left <= END_MARGIN_MS
        {
            // The device did not go on with the next song of the list.
            self.stopped_count += 1;
            if self.stopped_count >= STOPPED_AT_END_POLLS {
                self.index += 1;
                self.start(0, ChangeOrigin::Sync, false).await?;
                return Ok(());
            }
        } else {
            self.stopped_count = 0;
        }
        let a = self.a();
        // Connect provides snapshots, not repeat events.
        let repeated = self.repeats() && !changed && !self.unsure && self.started_over(&s);
        let state_changed = a.playing != s.is_playing;
        if !s.is_playing && self.playing_seen && (duration == 0 || left > END_MARGIN_MS) {
            self.adopt_pause();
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
        self.command(Command::Upcoming(id, run, current, false))
            .await;
    }
    async fn switch_copy(&self, id: u64, run: BackendRun, current: ItemKey) {
        self.command(Command::Upcoming(id, run, current, true))
            .await;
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
    async fn seek_to(&self, key: ItemKey, position: i64) {
        self.command(Command::Seek(key, position)).await;
    }
    async fn set_volume(&self, volume: i32) {
        self.command(Command::Volume(volume)).await;
    }
    async fn set_repeat_one(&self, song: Option<ItemKey>) {
        self.command(Command::Repeat(song)).await;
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
