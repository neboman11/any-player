mod support;
use ap_model::{BackendKind, QueueOps, QueueState, RepeatMode, SourceType, Start, Track};
use ap_playback::spotify::*;
use ap_playback::{
    Backend, BackendEvent, BackendRun, ChangeOrigin, Engine, EngineDeps, ItemKey, RunItem,
};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::Duration;
use support::{Gate, Memory, settle, track};
const ID: &str = "0123456789012345678901";
const NEXT: &str = "1123456789012345678901";
struct Api {
    states: Mutex<VecDeque<Option<SpotifyPlayback>>>,
    last: Mutex<Option<SpotifyPlayback>>,
    devices: Mutex<Vec<SpotifyDevice>>,
    calls: Mutex<Vec<String>>,
    plays: Mutex<Vec<PlayRequest>>,
    device_calls: AtomicUsize,
    settings_failures: AtomicUsize,
    /// How many of the next questions and pauses fail.
    failed_reports: AtomicUsize,
    failed_pauses: AtomicUsize,
    /// How long the device takes to answer.
    answer_ms: AtomicU64,
}
fn unavailable() -> SpotifyError {
    SpotifyError::Http {
        status: 502,
        message: "Bad gateway".into(),
    }
}
/// Whether one of `remaining` failures is due. Only one task asks.
fn fails(remaining: &AtomicUsize) -> bool {
    let due = remaining.load(Ordering::Relaxed);
    remaining.store(due.saturating_sub(1), Ordering::Relaxed);
    due > 0
}
impl Api {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            states: Mutex::default(),
            last: Mutex::new(None),
            devices: Mutex::new(vec![device("computer", "Computer", true)]),
            calls: Mutex::default(),
            plays: Mutex::default(),
            device_calls: AtomicUsize::new(0),
            settings_failures: AtomicUsize::new(0),
            failed_reports: AtomicUsize::new(0),
            failed_pauses: AtomicUsize::new(0),
            answer_ms: AtomicU64::new(0),
        })
    }
    fn state(&self, s: Option<SpotifyPlayback>) {
        *self.last.lock().unwrap() = s;
    }
    fn setting_result(&self) -> Result<(), SpotifyError> {
        let mut remaining = self.settings_failures.load(Ordering::Relaxed);
        let consumed = loop {
            if remaining == 0 {
                break false;
            }
            match self.settings_failures.compare_exchange(
                remaining,
                remaining - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break true,
                Err(actual) => remaining = actual,
            }
        };
        if consumed {
            Err(SpotifyError::Http {
                status: 404,
                message: "Device is still activating".into(),
            })
        } else {
            Ok(())
        }
    }
}
#[async_trait]
impl SpotifyPlayerApi for Api {
    async fn devices(&self) -> Result<Vec<SpotifyDevice>, SpotifyError> {
        self.device_calls.fetch_add(1, Ordering::Relaxed);
        Ok(self.devices.lock().unwrap().clone())
    }
    async fn current_playback(&self) -> Result<Option<SpotifyPlayback>, SpotifyError> {
        if fails(&self.failed_reports) {
            return Err(unavailable());
        }
        let answer = self.answer_ms.load(Ordering::Relaxed);
        if answer > 0 {
            tokio::time::sleep(Duration::from_millis(answer)).await;
        }
        if let Some(s) = self.states.lock().unwrap().pop_front() {
            *self.last.lock().unwrap() = s;
        }
        Ok(self.last.lock().unwrap().clone())
    }
    async fn play(&self, r: PlayRequest) -> Result<(), SpotifyError> {
        self.plays.lock().unwrap().push(r);
        Ok(())
    }
    async fn pause(&self, _: &str) -> Result<(), SpotifyError> {
        if fails(&self.failed_pauses) {
            return Err(unavailable());
        }
        self.calls.lock().unwrap().push("pause".into());
        Ok(())
    }
    async fn seek(&self, p: i64, _: &str) -> Result<(), SpotifyError> {
        self.calls.lock().unwrap().push(format!("seek:{p}"));
        Ok(())
    }
    async fn volume(&self, v: i32, _: &str) -> Result<(), SpotifyError> {
        self.calls.lock().unwrap().push(format!("volume:{v}"));
        self.setting_result()
    }
    async fn shuffle(&self, on: bool, _: &str) -> Result<(), SpotifyError> {
        self.calls.lock().unwrap().push(format!("shuffle:{on}"));
        Ok(())
    }
    async fn repeat(&self, on: bool, _: &str) -> Result<(), SpotifyError> {
        self.calls.lock().unwrap().push(format!("repeat:{on}"));
        self.setting_result()
    }
}
struct Launcher {
    calls: AtomicUsize,
    api: Arc<Api>,
    available: bool,
}
#[async_trait]
impl SpotifyLauncher for Launcher {
    fn hostname(&self) -> String {
        "hostname".into()
    }
    async fn launch(&self) -> Result<(), SpotifyError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if self.available {
            *self.api.devices.lock().unwrap() = vec![device("hostname", "Computer", false)];
            Ok(())
        } else {
            Err(SpotifyError::NotInstalled)
        }
    }
}
fn device(name: &str, kind: &str, active: bool) -> SpotifyDevice {
    SpotifyDevice {
        id: name.into(),
        name: name.into(),
        device_type: kind.into(),
        is_active: active,
        is_restricted: false,
    }
}
fn state(id: &str, p: i64, playing: bool) -> SpotifyPlayback {
    SpotifyPlayback {
        id: id.into(),
        linked_from: None,
        position_ms: p,
        duration_ms: 60_000,
        is_playing: playing,
        shuffle: false,
    }
}
fn run(ids: &[&str]) -> BackendRun {
    BackendRun {
        kind: BackendKind::Spotify,
        items: ids
            .iter()
            .enumerate()
            .map(|(i, id)| RunItem::Song {
                uid: i as u64 + 1,
                track: track(id, SourceType::Spotify),
                block_end_uid: None,
            })
            .collect(),
    }
}
fn rig() -> (
    Arc<Api>,
    Arc<Launcher>,
    Arc<SpotifyDeviceResolver>,
    SpotifyBackend,
) {
    let api = Api::new();
    let launcher = Arc::new(Launcher {
        calls: AtomicUsize::new(0),
        api: api.clone(),
        available: true,
    });
    let devices = Arc::new(SpotifyDeviceResolver::new(api.clone(), launcher.clone()));
    let backend = SpotifyBackend::new(api.clone(), devices.clone());
    (api, launcher, devices, backend)
}
async fn tick(ms: u64) {
    tokio::time::advance(Duration::from_millis(ms)).await;
    settle().await;
}
#[tokio::test(start_paused = true)]
async fn adopt_shuffle_repeat_and_relink() {
    let (api, _, _, backend) = rig();
    let mut s = state("relinked", 1000, true);
    s.linked_from = Some(ID.into());
    s.shuffle = true;
    api.state(Some(s));
    backend.set_repeat_one(Some(ItemKey::Song(1))).await;
    backend
        .load(1, run(&[ID]), 0, 0, true, ChangeOrigin::User)
        .await;
    assert!(api.plays.lock().unwrap().is_empty());
    assert!(api.calls.lock().unwrap().contains(&"shuffle:false".into()));
    assert!(api.calls.lock().unwrap().contains(&"repeat:true".into()));
    assert_eq!(backend.position_ms(), 1000);
}
#[tokio::test(start_paused = true)]
async fn load_sends_native_uri_offset_and_saved_position() {
    let (api, _, _, backend) = rig();
    backend
        .load(5, run(&[ID, NEXT]), 1, 1234, true, ChangeOrigin::User)
        .await;
    let p = api.plays.lock().unwrap()[0].clone();
    assert_eq!(
        p.uris,
        vec![
            format!("spotify:track:{ID}"),
            format!("spotify:track:{NEXT}")
        ]
    );
    assert_eq!(p.offset, 1);
    assert_eq!(p.position_ms, 1234);
}
#[tokio::test(start_paused = true)]
async fn restore_paused_does_not_resolve_or_start() {
    let (api, launcher, _, backend) = rig();
    backend
        .load(1, run(&[ID]), 0, 1234, false, ChangeOrigin::Restore)
        .await;
    tick(20_000).await;
    assert_eq!(api.device_calls.load(Ordering::Relaxed), 0);
    assert!(api.plays.lock().unwrap().is_empty());
    assert_eq!(launcher.calls.load(Ordering::Relaxed), 0);
    backend.play(ChangeOrigin::User).await;
    assert_eq!(api.plays.lock().unwrap()[0].position_ms, 1234);
}
#[tokio::test(start_paused = true)]
async fn settle_ignores_wrong_track_and_unknown_requires_two() {
    let (api, _, _, backend) = rig();
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[ID]), 0, 0, true, ChangeOrigin::User)
        .await;
    api.state(Some(state("unknown", 0, true)));
    tick(2000).await;
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, BackendEvent::RunEnded { .. }))
    );
    api.state(Some(state(ID, 4000, true)));
    tick(2000).await;
    api.state(Some(state("unknown", 0, true)));
    tick(2000).await;
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, BackendEvent::RunEnded { .. }))
    );
    tick(2000).await;
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, BackendEvent::RunEnded { load_id: 1 }))
    );
}
#[tokio::test(start_paused = true)]
async fn unknown_before_playing_does_not_end() {
    let (api, _, _, backend) = rig();
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[ID]), 0, 0, true, ChangeOrigin::User)
        .await;
    api.state(Some(state("unknown", 0, false)));
    for _ in 0..4 {
        tick(2000).await;
    }
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, BackendEvent::RunEnded { .. }))
    );
}
#[tokio::test(start_paused = true)]
async fn same_track_wrap_is_repeat_but_seek_to_start_is_not() {
    let (api, _, _, backend) = rig();
    api.state(Some(state(ID, 58_000, true)));
    let mut events = backend.subscribe();
    backend.set_repeat_one(Some(ItemKey::Song(1))).await;
    backend
        .load(8, run(&[ID]), 0, 58_000, true, ChangeOrigin::User)
        .await;

    api.state(Some(state(ID, 59_000, true)));
    tick(1000).await;
    api.state(Some(state(ID, 100, true)));
    tick(1000).await;
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| event == BackendEvent::ItemRepeated { load_id: 8 })
    );

    api.state(Some(state(ID, 59_500, true)));
    tick(2000).await;
    backend.seek_to(ItemKey::Song(1), 0).await;
    api.state(Some(state(ID, 100, true)));
    tick(1000).await;
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| event == BackendEvent::ItemRepeated { load_id: 8 })
    );
}

#[tokio::test(start_paused = true)]
async fn end_lead_pauses_before_run_end() {
    let (api, _, _, backend) = rig();
    api.state(Some(state(ID, 59_000, true)));
    let mut events = backend.subscribe();
    backend
        .load(8, run(&[ID]), 0, 59_000, true, ChangeOrigin::User)
        .await;
    api.state(Some(state(ID, 59_700, true)));
    tick(700).await;
    let events = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(api.calls.lock().unwrap().contains(&"pause".into()));
    assert!(events.contains(&BackendEvent::RunEnded { load_id: 8 }));
}
#[tokio::test(start_paused = true)]
async fn external_pause_is_adopted() {
    let (api, _, _, backend) = rig();
    api.state(Some(state(ID, 0, true)));
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[ID]), 0, 0, true, ChangeOrigin::User)
        .await;
    api.state(Some(state(ID, 1000, false)));
    tick(2000).await;
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|e| matches!(
            e,
            BackendEvent::PlayingChanged {
                is_playing: false,
                by_player: true,
                ..
            }
        ))
    );
}
#[tokio::test(start_paused = true)]
async fn volume_and_prefix_reload_debounce() {
    let (api, _, _, backend) = rig();
    api.state(Some(state(ID, 0, true)));
    backend
        .load(1, run(&[ID, NEXT]), 0, 0, true, ChangeOrigin::User)
        .await;
    backend.set_volume(10).await;
    backend.set_volume(20).await;
    tick(299).await;
    assert!(!api.calls.lock().unwrap().contains(&"volume:20".into()));
    tick(1).await;
    assert!(api.calls.lock().unwrap().contains(&"volume:20".into()));
    backend
        .update_upcoming(1, run(&[ID, "2123456789012345678901"]), ItemKey::Song(1))
        .await;
    tick(299).await;
    assert!(api.plays.lock().unwrap().is_empty());
    tick(1).await;
    assert_eq!(api.plays.lock().unwrap().len(), 1);
}
#[tokio::test(start_paused = true)]
async fn stalled_playing_recovers_boundedly() {
    let (api, _, _, backend) = rig();
    api.state(Some(state(ID, 0, true)));
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[ID]), 0, 0, true, ChangeOrigin::User)
        .await;
    for _ in 0..40 {
        tick(2000).await;
    }
    assert!(api.plays.lock().unwrap().len() <= MAX_RECOVERY_ATTEMPTS);
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, BackendEvent::Error { .. }))
    );
}
#[tokio::test(start_paused = true)]
async fn device_preference_active_hostname_and_cache() {
    let (api, _, devices, _) = rig();
    *api.devices.lock().unwrap() = vec![
        device("other", "Speaker", true),
        device("hostname", "Computer", false),
    ];
    assert_eq!(devices.resolve(ChangeOrigin::Sync).await.unwrap(), "other");
    devices
        .set_preferred(Some(PreferredDevice {
            id: "missing".into(),
            name: "hostname".into(),
        }))
        .await;
    assert_eq!(
        devices.resolve(ChangeOrigin::Sync).await.unwrap(),
        "hostname"
    );
    let calls = api.device_calls.load(Ordering::Relaxed);
    assert_eq!(
        devices.resolve(ChangeOrigin::User).await.unwrap(),
        "hostname"
    );
    assert_eq!(api.device_calls.load(Ordering::Relaxed), calls);
    tick(30_001).await;
    devices.resolve(ChangeOrigin::Sync).await.unwrap();
    assert!(api.device_calls.load(Ordering::Relaxed) > calls);
}
#[tokio::test(start_paused = true)]
async fn device_launch_single_flight_and_no_sync_launch() {
    let (api, launcher, devices, _) = rig();
    api.devices.lock().unwrap().clear();
    assert_eq!(
        devices.resolve(ChangeOrigin::Sync).await,
        Err(SpotifyError::NoDevice)
    );
    let (a, b) = tokio::join!(
        devices.resolve(ChangeOrigin::User),
        devices.resolve(ChangeOrigin::User)
    );
    assert_eq!(a.unwrap(), "hostname");
    assert_eq!(b.unwrap(), "hostname");
    assert_eq!(launcher.calls.load(Ordering::Relaxed), 1);
}
#[tokio::test(start_paused = true)]
async fn shortened_prefix_does_not_reload() {
    let (api, _, _, backend) = rig();
    api.state(Some(state(ID, 0, true)));
    backend
        .load(1, run(&[ID, NEXT]), 0, 0, true, ChangeOrigin::User)
        .await;
    backend
        .update_upcoming(1, run(&[ID]), ItemKey::Song(1))
        .await;
    tick(300).await;
    assert!(api.plays.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn accepted_play_survives_transient_device_setting_rejections() {
    let (api, _, _, backend) = rig();
    api.settings_failures.store(2, Ordering::Relaxed);
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[ID]), 0, 0, true, ChangeOrigin::User)
        .await;
    api.state(Some(state(ID, 2000, true)));
    tick(2000).await;
    assert!(
        !std::iter::from_fn(|| events.try_recv().ok())
            .any(|event| matches!(event, BackendEvent::Error { .. }))
    );
    assert_eq!(
        api.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("volume:"))
            .count(),
        2
    );
    assert_eq!(
        api.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.starts_with("repeat:"))
            .count(),
        2
    );
    assert!(!api.calls.lock().unwrap().contains(&"pause".into()));
}

struct EmptyLauncher {
    calls: AtomicUsize,
}
#[async_trait]
impl SpotifyLauncher for EmptyLauncher {
    fn hostname(&self) -> String {
        "hostname".into()
    }
    async fn launch(&self) -> Result<(), SpotifyError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
}
#[tokio::test(start_paused = true)]
async fn device_launch_wait_is_five_bounded_polls() {
    let api = Api::new();
    api.devices.lock().unwrap().clear();
    let launcher = Arc::new(EmptyLauncher {
        calls: AtomicUsize::new(0),
    });
    let resolver = SpotifyDeviceResolver::new(api.clone(), launcher.clone());
    let at = tokio::time::Instant::now();
    assert_eq!(
        resolver.resolve(ChangeOrigin::User).await,
        Err(SpotifyError::NoDevice)
    );
    assert_eq!(
        at.elapsed(),
        DEVICE_WAIT_INTERVAL * u32::try_from(DEVICE_WAIT_ATTEMPTS).unwrap()
    );
    assert_eq!(api.device_calls.load(Ordering::Relaxed), 6);
    assert_eq!(launcher.calls.load(Ordering::Relaxed), 1);
}

/// A Connect device that plays the list it was given, with songs of [`SONG_MS`].
#[derive(Default)]
struct SimulatedDevice {
    playback: Mutex<Option<Simulated>>,
    starts: Mutex<Vec<PlayRequest>>,
    at_end: Mutex<AtEnd>,
    /// How long the device takes to start playing.
    delay_ms: AtomicU64,
}
/// What a device does after the last song of its list.
#[derive(Default, Clone, Copy, PartialEq)]
enum AtEnd {
    #[default]
    StopThere,
    /// Stops at the start of the list.
    Rewind,
    /// Plays songs of Spotify's choice.
    Autoplay,
    /// Reports no playback any more.
    Forget,
}
#[derive(Default)]
struct Simulated {
    uris: Vec<String>,
    /// How early each song starts before the end of the one before it.
    crossfade_ms: i64,
    /// Time played since the beginning of the list, up to `since`.
    played_ms: i64,
    since: Option<tokio::time::Instant>,
}
const SONG_MS: i64 = 10_000;
fn song_start(index: usize) -> i64 {
    i64::try_from(index).unwrap() * SONG_MS
}
impl Simulated {
    fn start_of(&self, index: usize) -> i64 {
        i64::try_from(index).unwrap() * (SONG_MS - self.crossfade_ms)
    }
    fn end(&self) -> i64 {
        self.start_of(self.uris.len() - 1) + SONG_MS
    }
    fn played(&self) -> i64 {
        let elapsed = self
            .since
            .map_or(0, |at| i64::try_from(at.elapsed().as_millis()).unwrap());
        (self.played_ms + elapsed).min(self.end())
    }
    fn index(&self) -> usize {
        let index = usize::try_from(self.played() / (SONG_MS - self.crossfade_ms)).unwrap();
        index.min(self.uris.len() - 1)
    }
}
impl SimulatedDevice {
    /// The user picks another song of the list on the device.
    fn jump_to(&self, index: usize) {
        let mut playback = self.playback.lock().unwrap();
        let playback = playback.as_mut().unwrap();
        playback.played_ms = playback.start_of(index);
        playback.since = Some(tokio::time::Instant::now());
    }
}
#[async_trait]
impl SpotifyPlayerApi for SimulatedDevice {
    async fn devices(&self) -> Result<Vec<SpotifyDevice>, SpotifyError> {
        Ok(vec![device("computer", "Computer", true)])
    }
    async fn current_playback(&self) -> Result<Option<SpotifyPlayback>, SpotifyError> {
        let at_end = *self.at_end.lock().unwrap();
        Ok(self.playback.lock().unwrap().as_ref().and_then(|p| {
            let played = p.played();
            let ended = played == p.end();
            let first = p.uris[0].rsplit(':').next().unwrap();
            let id = match at_end {
                _ if !ended => "",
                AtEnd::StopThere => "",
                AtEnd::Rewind => first,
                AtEnd::Autoplay => "autoplay",
                AtEnd::Forget => return None,
            };
            if !id.is_empty() {
                return Some(SpotifyPlayback {
                    id: id.into(),
                    linked_from: None,
                    position_ms: 0,
                    duration_ms: SONG_MS,
                    is_playing: at_end == AtEnd::Autoplay && p.since.is_some(),
                    shuffle: false,
                });
            }
            let index = p.index();
            let uri = &p.uris[index];
            Some(SpotifyPlayback {
                id: uri.rsplit(':').next().unwrap().into(),
                linked_from: None,
                position_ms: played - p.start_of(index),
                duration_ms: SONG_MS,
                is_playing: p.since.is_some() && !ended,
                shuffle: false,
            })
        }))
    }
    async fn play(&self, r: PlayRequest) -> Result<(), SpotifyError> {
        let mut playback = self.playback.lock().unwrap();
        let crossfade_ms = playback.as_ref().map_or(0, |p| p.crossfade_ms);
        let mut started = Simulated {
            uris: r.uris.clone(),
            crossfade_ms,
            ..Simulated::default()
        };
        started.played_ms = started.start_of(r.offset) + r.position_ms;
        let delay = Duration::from_millis(self.delay_ms.load(Ordering::Relaxed));
        started.since = Some(tokio::time::Instant::now() + delay);
        *playback = Some(started);
        self.starts.lock().unwrap().push(r);
        Ok(())
    }
    async fn pause(&self, _: &str) -> Result<(), SpotifyError> {
        if let Some(p) = self.playback.lock().unwrap().as_mut() {
            p.played_ms = p.played();
            p.since = None;
        }
        Ok(())
    }
    async fn seek(&self, position: i64, _: &str) -> Result<(), SpotifyError> {
        if let Some(p) = self.playback.lock().unwrap().as_mut() {
            p.played_ms = p.start_of(p.index()) + position;
            p.since = p.since.map(|_| tokio::time::Instant::now());
        }
        Ok(())
    }
    async fn volume(&self, _: i32, _: &str) -> Result<(), SpotifyError> {
        Ok(())
    }
    async fn shuffle(&self, _: bool, _: &str) -> Result<(), SpotifyError> {
        Ok(())
    }
    async fn repeat(&self, _: bool, _: &str) -> Result<(), SpotifyError> {
        Ok(())
    }
}
fn spotify_id(name: &str) -> String {
    format!("{name:0<22}")
}
fn spotify_songs<const N: usize>(names: [&str; N]) -> Vec<Track> {
    let songs = names.map(|name| Track {
        duration_ms: Some(SONG_MS),
        ..track(&spotify_id(name), SourceType::Spotify)
    });
    songs.into()
}
/// The engine on the real Spotify backend.
struct EngineRig {
    device: Arc<SimulatedDevice>,
    engine: Engine,
}
impl EngineRig {
    async fn new(saved: QueueState) -> Self {
        let device = Arc::new(SimulatedDevice::default());
        let launcher = Arc::new(Launcher {
            calls: AtomicUsize::new(0),
            api: Api::new(),
            available: false,
        });
        let devices = Arc::new(SpotifyDeviceResolver::new(device.clone(), launcher));
        let memory = Arc::new(Memory::default());
        *memory.queue.lock().unwrap() = saved;
        let engine = Engine::spawn(EngineDeps {
            backends: vec![Arc::new(SpotifyBackend::new(device.clone(), devices))],
            persistence: memory,
            gate: Gate::new(),
        });
        engine.await_restored().await;
        Self { device, engine }
    }
    async fn playing(tracks: Vec<Track>, links: &[usize]) -> Self {
        let r = Self::new(QueueState::default()).await;
        let links = links.iter().copied().collect();
        r.engine
            .set_queue_linked(tracks, links, 0, ChangeOrigin::User, true);
        settle().await;
        r
    }
    fn current(&self) -> String {
        let queue = self.engine.queue();
        let queue = queue.borrow();
        queue.current().unwrap().track.id.clone()
    }
    fn starts(&self) -> usize {
        self.device.starts.lock().unwrap().len()
    }
    fn last_started(&self) -> String {
        let starts = self.device.starts.lock().unwrap();
        let last = starts.last().unwrap();
        last.uris[last.offset].rsplit(':').next().unwrap().into()
    }
}
/// Advances in small steps so that every backend timer fires on time.
async fn play_for(ms: u64) {
    for _ in 0..ms / 100 {
        tick(100).await;
    }
}

#[tokio::test(start_paused = true)]
async fn edit_during_spotify_block_never_restarts_it() {
    for edit_at in [3_000, 13_000, 23_000] {
        let r = EngineRig::playing(spotify_songs(["a", "b", "c", "d"]), &[0, 1]).await;
        play_for(edit_at).await;
        r.engine.play_next(spotify_songs(["x"]));
        play_for(29_000 - edit_at).await;
        assert_eq!(r.current(), spotify_id("c"), "edit at {edit_at}");
        assert_eq!(r.starts(), 1, "edit at {edit_at}");
        play_for(3_000).await;
        assert_eq!(r.current(), spotify_id("x"), "edit at {edit_at}");
        assert_eq!(r.starts(), 2, "edit at {edit_at}");
        assert_eq!(r.last_started(), spotify_id("x"));
    }
}
#[tokio::test(start_paused = true)]
async fn shuffle_during_spotify_pair_never_restarts_it() {
    for edit_at in [3_000, 13_000] {
        let tracks = spotify_songs(["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);
        let r = EngineRig::playing(tracks, &[0]).await;
        play_for(edit_at).await;
        r.engine.set_shuffle(true, ChangeOrigin::User);
        play_for(19_000 - edit_at).await;
        assert_eq!(r.current(), spotify_id("b"));
        assert_eq!(r.starts(), 1);
        let next = r
            .engine
            .queue()
            .borrow()
            .upcoming()
            .next()
            .unwrap()
            .track
            .id
            .clone();
        play_for(3_000).await;
        assert_eq!(r.current(), next);
    }
}
#[tokio::test(start_paused = true)]
async fn edit_after_resuming_inside_spotify_pair_does_not_restart_song() {
    let start = Start {
        index: 1,
        random: false,
        at_block_head: false,
    };
    let saved = QueueOps::replace_linked(
        &QueueState::default(),
        spotify_songs(["a", "b", "c"]),
        &[0].into(),
        start,
        &mut rand::rng(),
    );
    let r = EngineRig::new(saved).await;
    r.engine.play(ChangeOrigin::User);
    settle().await;
    play_for(3_000).await;
    r.engine.play_next(spotify_songs(["x"]));
    play_for(5_000).await;
    assert_eq!(r.current(), spotify_id("b"));
    assert_eq!(r.starts(), 1);
    play_for(4_000).await;
    assert_eq!(r.current(), spotify_id("x"));
    assert_eq!(r.last_started(), spotify_id("x"));
}
#[tokio::test(start_paused = true)]
async fn sliding_window_never_restarts_spotify_pairs() {
    let tracks = (0..60)
        .flat_map(|i| spotify_songs([format!("s{i}x").as_str()]))
        .collect();
    let r = EngineRig::playing(tracks, &[0, 2, 4]).await;
    play_for(59_000).await;
    assert_eq!(r.current(), spotify_id("s5x"));
    assert_eq!(r.starts(), 1);
}
#[tokio::test(start_paused = true)]
async fn song_picked_on_the_spotify_device_is_followed() {
    for links in [&[0][..], &[]] {
        let r = EngineRig::playing(spotify_songs(["a", "b", "c", "d", "e"]), links).await;
        play_for(5_000).await;
        assert_eq!(r.current(), spotify_id("a"));
        r.device.jump_to(3);
        play_for(5_000).await;
        assert_eq!(r.current(), spotify_id("d"), "links {links:?}");
        assert_eq!(r.starts(), 1, "links {links:?}");
    }
}
#[tokio::test(start_paused = true)]
async fn edit_during_unpaired_spotify_song_still_reloads() {
    let r = EngineRig::playing(spotify_songs(["a", "b", "c"]), &[]).await;
    play_for(13_000).await;
    r.engine.play_next(spotify_songs(["x"]));
    play_for(1_000).await;
    assert_eq!(r.current(), spotify_id("b"));
    assert_eq!(r.starts(), 2);
    assert_eq!(r.last_started(), spotify_id("b"));
}
#[tokio::test(start_paused = true)]
async fn paired_spotify_run_replaces_an_unrelated_device_list() {
    let r = EngineRig::new(QueueState::default()).await;
    *r.device.playback.lock().unwrap() = Some(Simulated {
        uris: ["x", "wrong"]
            .map(|id| format!("spotify:track:{}", spotify_id(id)))
            .into(),
        played_ms: 1_000,
        since: Some(tokio::time::Instant::now()),
        ..Simulated::default()
    });
    r.engine.set_queue_linked(
        spotify_songs(["x", "a", "b"]),
        [1].into(),
        0,
        ChangeOrigin::User,
        true,
    );
    settle().await;
    assert_eq!(r.starts(), 1, "the linked run must replace the device list");
    play_for(11_000).await;
    assert_eq!(r.current(), spotify_id("a"));
}

#[tokio::test(start_paused = true)]
async fn edit_racing_with_spotify_pair_start_takes_effect_after_it() {
    let r = EngineRig::playing(spotify_songs(["x", "a", "b", "c"]), &[1]).await;
    play_for(9_900).await;
    assert_eq!(r.current(), spotify_id("x"));
    // The device has entered A, but nobody has asked it yet.
    r.device.jump_to(1);
    r.engine.play_next(spotify_songs(["p"]));
    tick(350).await;
    assert_eq!(
        r.starts(),
        1,
        "an already-playing song must not be restarted"
    );
    assert_eq!(r.current(), spotify_id("a"));
    play_for(16_000).await;
    assert_eq!(r.current(), spotify_id("b"));
    assert_eq!(r.starts(), 1);
    play_for(4_000).await;
    assert_eq!(r.current(), spotify_id("p"));
    assert_eq!(r.last_started(), spotify_id("p"));
}

#[tokio::test(start_paused = true)]
async fn spotify_list_tail_finishes_naturally_before_repeat() {
    let r = EngineRig::playing(spotify_songs(["a", "b"]), &[0]).await;
    play_for(13_000).await;
    r.engine.set_repeat(RepeatMode::One, ChangeOrigin::User);
    play_for(6_900).await;
    assert_eq!(r.current(), spotify_id("b"));
    assert_eq!(r.starts(), 1);
    assert!(
        r.device
            .current_playback()
            .await
            .unwrap()
            .unwrap()
            .is_playing
    );
    play_for(3_000).await;
    assert_eq!(r.current(), spotify_id("a"));
    assert_eq!(r.starts(), 2);
}

#[tokio::test(start_paused = true)]
async fn end_of_the_spotify_list_is_seen_however_the_device_stops() {
    for at_end in AT_END {
        for (names, links) in [(&["a", "b"][..], &[0][..]), (&["a"], &[])] {
            let tracks = names.iter().flat_map(|n| spotify_songs([*n])).collect();
            let r = EngineRig::playing(tracks, links).await;
            *r.device.at_end.lock().unwrap() = at_end;
            let end = u64::try_from(song_start(names.len())).unwrap();
            play_for(end - 100).await;
            let playing = r.device.current_playback().await.unwrap().unwrap();
            assert!(playing.is_playing, "the last song must not be cut");
            assert!(r.engine.player().borrow().play_requested);
            play_for(2_100).await;
            assert!(!r.engine.player().borrow().play_requested);
            let device = r.device.current_playback().await.unwrap();
            assert!(device.is_none_or(|s| !s.is_playing), "nothing may play on");
            // Play starts the finished block again, which a mere pause would not.
            r.engine.play(ChangeOrigin::User);
            settle().await;
            assert_eq!(r.current(), spotify_id("a"));
            assert_eq!(r.starts(), 2);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn pause_near_the_end_of_the_spotify_list_is_no_end() {
    let r = EngineRig::playing(spotify_songs(["a", "b"]), &[0]).await;
    play_for(18_000).await;
    r.device.pause("").await.unwrap();
    play_for(4_000).await;
    assert_eq!(r.current(), spotify_id("b"));
    assert!(!r.engine.player().borrow().play_requested);
    r.engine.play(ChangeOrigin::User);
    settle().await;
    assert_eq!(r.last_started(), spotify_id("b"));
}

#[tokio::test(start_paused = true)]
async fn edit_before_a_pair_while_paused_sends_the_new_list() {
    let r = EngineRig::playing(spotify_songs(["x", "a", "b"]), &[1]).await;
    play_for(3_000).await;
    r.engine.pause(ChangeOrigin::User);
    settle().await;
    r.engine.play_next(spotify_songs(["p"]));
    settle().await;
    tick(400).await;
    assert_eq!(r.starts(), 1);
    r.engine.play(ChangeOrigin::User);
    settle().await;
    let starts = r.device.starts.lock().unwrap();
    assert_eq!(starts.last().unwrap().uris.len(), 4);
    assert_eq!(starts.last().unwrap().position_ms, 3_000);
}

#[tokio::test(start_paused = true)]
async fn repeat_one_during_spotify_pair_applies_at_its_end() {
    let r = EngineRig::playing(spotify_songs(["a", "b", "c"]), &[0]).await;
    play_for(13_000).await;
    r.engine.set_repeat(RepeatMode::One, ChangeOrigin::User);
    play_for(6_000).await;
    assert_eq!(r.current(), spotify_id("b"));
    assert_eq!(r.starts(), 1);
    play_for(3_000).await;
    assert_eq!(r.current(), spotify_id("a"));
    assert_eq!(r.starts(), 2);
}

impl EngineRig {
    async fn device_plays(&self) -> bool {
        let state = self.device.current_playback().await.unwrap();
        state.is_some_and(|s| s.is_playing)
    }
}
const AT_END: [AtEnd; 4] = [
    AtEnd::StopThere,
    AtEnd::Rewind,
    AtEnd::Autoplay,
    AtEnd::Forget,
];
#[tokio::test(start_paused = true)]
async fn end_of_the_spotify_list_hands_over_at_once() {
    for at_end in AT_END {
        let r = EngineRig::playing(spotify_songs(["a", "b"]), &[0]).await;
        *r.device.at_end.lock().unwrap() = at_end;
        r.engine.set_repeat(RepeatMode::One, ChangeOrigin::User);
        play_for(13_000).await;
        // Moves the end between two polls.
        r.engine.seek(3_550, ChangeOrigin::User);
        settle().await;
        play_for(6_400).await;
        assert_eq!((r.current(), r.starts()), (spotify_id("b"), 1));
        assert!(r.device_plays().await, "the last song must not be cut");
        play_for(100).await;
        assert_eq!((r.current(), r.starts()), (spotify_id("a"), 2));
    }
    // Without anything to hand over to, Spotify must not go on with songs of its own.
    let r = EngineRig::playing(spotify_songs(["a"]), &[]).await;
    *r.device.at_end.lock().unwrap() = AtEnd::Autoplay;
    play_for(3_000).await;
    r.engine.seek(3_550, ChangeOrigin::User);
    settle().await;
    play_for(6_400).await;
    assert!(r.device_plays().await, "the last song must not be cut");
    play_for(100).await;
    assert!(!r.device_plays().await);
    assert!(!r.engine.player().borrow().play_requested);
}
#[tokio::test(start_paused = true)]
async fn late_start_of_the_device_does_not_cut_the_last_song() {
    let r = EngineRig::new(QueueState::default()).await;
    // Less than the drift at which the shown position is corrected.
    r.device.delay_ms.store(600, Ordering::Relaxed);
    let tracks = spotify_songs(["a", "b"]);
    r.engine
        .set_queue_linked(tracks, [0].into(), 0, ChangeOrigin::User, true);
    settle().await;
    r.engine.set_repeat(RepeatMode::One, ChangeOrigin::User);
    play_for(20_500).await;
    assert_eq!((r.current(), r.starts()), (spotify_id("b"), 1));
    play_for(300).await;
    assert_eq!((r.current(), r.starts()), (spotify_id("a"), 2));
}
#[tokio::test(start_paused = true)]
async fn seeking_pausing_and_resuming_move_the_end_of_the_spotify_list() {
    let r = EngineRig::playing(spotify_songs(["a", "b"]), &[0]).await;
    r.engine.set_repeat(RepeatMode::One, ChangeOrigin::User);
    play_for(15_000).await;
    r.engine.seek(1_000, ChangeOrigin::User);
    play_for(5_000).await;
    r.engine.seek(9_500, ChangeOrigin::User);
    play_for(400).await;
    assert_eq!((r.current(), r.starts()), (spotify_id("b"), 1));
    r.engine.pause(ChangeOrigin::User);
    play_for(3_000).await;
    assert_eq!((r.current(), r.starts()), (spotify_id("b"), 1));
    r.engine.seek(9_000, ChangeOrigin::User);
    r.engine.play(ChangeOrigin::User);
    play_for(900).await;
    assert_eq!(r.current(), spotify_id("b"));
    let resumed = r.starts();
    play_for(200).await;
    assert_eq!((r.current(), r.starts()), (spotify_id("a"), resumed + 1));
}
#[tokio::test(start_paused = true)]
async fn pause_on_the_device_just_before_the_end_of_the_list_is_no_end() {
    let r = EngineRig::playing(spotify_songs(["a", "b"]), &[0]).await;
    r.engine.set_repeat(RepeatMode::One, ChangeOrigin::User);
    // The position is known to the next poll only.
    play_for(18_100).await;
    r.device.pause("").await.unwrap();
    play_for(6_000).await;
    assert_eq!((r.current(), r.starts()), (spotify_id("b"), 1));
    assert!(!r.engine.player().borrow().play_requested);
}
#[tokio::test(start_paused = true)]
async fn song_picked_on_the_device_beyond_an_edited_boundary_is_followed() {
    let songs = ["a", "b", "c", "d", "e"];
    for during in [3_000, 13_000] {
        let r = EngineRig::playing(spotify_songs(songs), &[0]).await;
        play_for(during).await;
        r.engine.play_next(spotify_songs(["x"]));
        settle().await;
        r.device.jump_to(3);
        play_for(4_000).await;
        assert_eq!(r.current(), spotify_id("d"), "picked at {during}");
        assert_eq!(r.starts(), 1);
        assert!(r.engine.player().borrow().play_requested);
        assert!(r.device_plays().await);
        // Playback goes on from there.
        play_for(8_000).await;
        assert_eq!(r.current(), spotify_id("e"));
    }
}
#[tokio::test(start_paused = true)]
async fn next_song_picked_long_before_an_edited_boundary_is_followed() {
    let r = EngineRig::playing(spotify_songs(["a", "b", "c", "d"]), &[0]).await;
    play_for(1_000).await;
    r.engine.play_next(spotify_songs(["x"]));
    settle().await;
    r.device.jump_to(2);
    play_for(3_000).await;
    assert_eq!((r.current(), r.starts()), (spotify_id("c"), 1));
}
#[tokio::test(start_paused = true)]
async fn song_added_during_a_spotify_pair_is_not_passed_over_with_crossfade() {
    for crossfade_ms in [1_000, 3_000] {
        for added_at in [2_000, 8_000, 12_000] {
            let songs = ["a", "b", "c", "d"];
            let r = EngineRig::playing(spotify_songs(songs), &[0]).await;
            let set = |p: &mut Option<Simulated>| p.as_mut().unwrap().crossfade_ms = crossfade_ms;
            set(&mut r.device.playback.lock().unwrap());
            play_for(added_at).await;
            r.engine.play_next(spotify_songs(["x"]));
            // The device starts c while b still fades out.
            let c_starts = u64::try_from(2 * (SONG_MS - crossfade_ms)).unwrap();
            play_for(c_starts + 2_500 - added_at).await;
            assert_eq!(r.current(), spotify_id("x"), "{crossfade_ms} {added_at}");
            assert_eq!(r.last_started(), spotify_id("x"));
            let queue = r.engine.queue().borrow().clone();
            let next = queue.upcoming().next().unwrap().track.id.clone();
            assert_eq!(next, spotify_id("c"));
        }
    }
}

const THIRD: &str = "3123456789012345678901";
/// What a report at the calculated end of a run leads to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Outcome {
    /// The run ends; nothing had to be paused.
    Ended,
    /// The device is paused, then the run ends.
    Silenced,
    /// The user paused.
    Paused,
    /// The song goes on.
    Plays,
}
struct AtEndRig {
    api: Arc<Api>,
    backend: SpotifyBackend,
    events: tokio::sync::broadcast::Receiver<BackendEvent>,
}
impl AtEndRig {
    /// Song ID with 1000 ms left, as reported just now. With `followed` the device has a list in
    /// which NEXT and THIRD, which must not play, come after it.
    async fn new(followed: bool) -> Self {
        let (api, _, _, backend) = rig();
        let user = ChangeOrigin::User;
        let list = run(if followed { &[ID, NEXT, THIRD] } else { &[ID] });
        backend.load(1, list, 0, 58_000, true, user).await;
        if followed {
            backend
                .update_upcoming(1, run(&[ID]), ItemKey::Song(1))
                .await;
        }
        api.state(Some(state(ID, 59_000, true)));
        tick(1_000).await;
        let mut rig = Self {
            events: backend.subscribe(),
            api,
            backend,
        };
        rig.outcome();
        rig
    }
    /// What has happened since the last call.
    fn outcome(&mut self) -> Outcome {
        let paused = std::mem::take(&mut *self.api.calls.lock().unwrap())
            .iter()
            .any(|call| call == "pause");
        let events: Vec<_> = std::iter::from_fn(|| self.events.try_recv().ok()).collect();
        let ended = events.contains(&BackendEvent::RunEnded { load_id: 1 });
        let by_player = events.iter().any(|e| {
            matches!(
                e,
                BackendEvent::PlayingChanged {
                    is_playing: false,
                    by_player: true,
                    ..
                }
            )
        });
        let error = |e: &BackendEvent| matches!(e, BackendEvent::Error { .. });
        assert!(!events.iter().any(error), "{events:?}");
        match (ended, paused, by_player) {
            (true, false, false) => Outcome::Ended,
            (true, true, false) => Outcome::Silenced,
            (false, false, true) => Outcome::Paused,
            (false, false, false) => Outcome::Plays,
            other => panic!("{other:?}: {events:?}"),
        }
    }
}
/// Every row of the table in `spotify.rs`.
#[tokio::test(start_paused = true)]
async fn end_of_a_spotify_run_table() {
    use Outcome::{Ended, Paused, Plays, Silenced};
    let at = |id: &str, position: i64, playing: bool| Some(state(id, position, playing));
    for (name, followed, report, expected) in [
        ("stopped at the end", false, at(ID, 60_000, false), Ended),
        ("stopped just before", false, at(ID, 59_750, false), Ended),
        ("reset to the start", false, at(ID, 0, false), Ended),
        (
            "stopped at another song",
            false,
            at("other", 0, false),
            Ended,
        ),
        (
            "paused with half a second left",
            false,
            at(ID, 59_500, false),
            Paused,
        ),
        (
            "paused after a seek there",
            false,
            at(ID, 30_000, false),
            Paused,
        ),
        ("nothing reported", false, None, Silenced),
        ("Autoplay", false, at("other", 100, true), Silenced),
        ("still playing", false, at(ID, 59_200, true), Plays),
        (
            "still playing to the last moment",
            false,
            at(ID, 59_990, true),
            Plays,
        ),
        ("sought back there", false, at(ID, 5_000, true), Plays),
        (
            "followed, about to end",
            true,
            at(ID, 59_700, true),
            Silenced,
        ),
        ("followed, still playing", true, at(ID, 59_200, true), Plays),
        (
            "followed, next one started",
            true,
            at(NEXT, 50, true),
            Silenced,
        ),
        (
            "followed, stopped at the next",
            true,
            at(NEXT, 0, false),
            Ended,
        ),
        ("followed, back at the start", true, at(ID, 0, false), Ended),
        (
            "followed, paused before",
            true,
            at(ID, 59_500, false),
            Paused,
        ),
        ("followed, nothing reported", true, None, Silenced),
    ] {
        let mut r = AtEndRig::new(followed).await;
        r.api.state(report);
        tick(if followed { 699 } else { 999 }).await;
        assert_eq!(r.outcome(), Plays, "{name}: before the calculated end");
        tick(1).await;
        assert_eq!(r.outcome(), expected, "{name}");
    }
}
#[tokio::test(start_paused = true)]
async fn a_song_that_runs_late_is_never_cut() {
    // The device is behind in every report.
    let mut r = AtEndRig::new(false).await;
    r.api.state(Some(state(ID, 59_200, true)));
    tick(1_000).await;
    for position in [59_400, 59_600, 59_800, 59_950] {
        r.api.state(Some(state(ID, position, true)));
        tick(800).await;
        assert_eq!(r.outcome(), Outcome::Plays, "at {position}");
    }
    r.api.state(Some(state(ID, 60_000, false)));
    tick(250).await;
    assert_eq!(r.outcome(), Outcome::Ended);
}
#[tokio::test(start_paused = true)]
async fn failed_questions_and_pauses_are_repeated() {
    let mut r = AtEndRig::new(false).await;
    r.api.failed_reports.store(3, Ordering::Relaxed);
    r.api.state(Some(state(ID, 60_000, false)));
    tick(1_000).await;
    assert_eq!(r.outcome(), Outcome::Plays);
    for _ in 0..3 {
        tick(250).await;
    }
    assert_eq!(r.outcome(), Outcome::Ended);

    let mut r = AtEndRig::new(true).await;
    r.api.failed_pauses.store(2, Ordering::Relaxed);
    r.api.state(Some(state(NEXT, 100, true)));
    tick(700).await;
    assert_eq!(r.outcome(), Outcome::Plays, "nothing is handed over yet");
    tick(1_000).await;
    tick(1_000).await;
    assert_eq!(r.outcome(), Outcome::Silenced);
}
#[tokio::test(start_paused = true)]
async fn a_command_during_the_question_wins() {
    for command in ["seek", "pause", "load"] {
        let mut r = AtEndRig::new(false).await;
        r.api.answer_ms.store(500, Ordering::Relaxed);
        r.api.state(Some(state(ID, 60_000, false)));
        tick(1_100).await;
        // The answer that the song has ended is on its way.
        let user = ChangeOrigin::User;
        match command {
            "seek" => r.backend.seek_to(ItemKey::Song(1), 10_000).await,
            "pause" => r.backend.pause().await,
            _ => r.backend.load(2, run(&[ID]), 0, 0, false, user).await,
        }
        r.api.calls.lock().unwrap().clear();
        r.api.state(Some(state(ID, 10_400, command == "seek")));
        tick(400).await;
        assert_eq!(r.outcome(), Outcome::Plays, "{command}");
    }
}
#[tokio::test(start_paused = true)]
async fn a_reloaded_list_has_its_own_end() {
    // The list changes 300 ms before the end of the song in it, where the old deadline is.
    let mut r = AtEndRig::new(false).await;
    tick(700).await;
    r.api.state(Some(state(ID, 59_700, true)));
    let edited = run(&[ID, NEXT]);
    r.backend.update_upcoming(1, edited, ItemKey::Song(1)).await;
    tick(300).await;
    assert_eq!(r.api.plays.lock().unwrap().len(), 2);
    r.outcome();
    r.api.state(None);
    tick(500).await;
    assert_eq!(r.outcome(), Outcome::Plays);
}
#[tokio::test(start_paused = true)]
async fn equal_songs_after_each_other_advance_one_by_one() {
    let r = EngineRig::playing(spotify_songs(["a", "a", "a", "b"]), &[]).await;
    for (cursor, seconds) in [(0, 9), (1, 10), (2, 10), (3, 10)] {
        play_for(seconds * 1_000).await;
        assert_eq!(r.engine.queue().borrow().cursor, cursor);
    }
    assert_eq!(r.starts(), 1);
    // Going back in the song is no new copy.
    let r = EngineRig::playing(spotify_songs(["a", "a", "b"]), &[]).await;
    play_for(9_000).await;
    r.engine.seek(0, ChangeOrigin::User);
    play_for(5_000).await;
    assert_eq!(r.engine.queue().borrow().cursor, 0);
}
#[tokio::test(start_paused = true)]
async fn moving_to_another_copy_never_restarts_a_spotify_song() {
    for links in [&[0][..], &[]] {
        let songs = || spotify_songs(["p", "a", "x", "a", "y"]);
        let r = EngineRig::playing(songs(), links).await;
        play_for(13_000).await;
        assert_eq!(r.engine.queue().borrow().cursor, 1);
        let linked = links.iter().copied().collect();
        r.engine
            .set_queue_linked(songs(), linked, 3, ChangeOrigin::Sync, false);
        play_for(6_500).await;
        assert_eq!(r.engine.queue().borrow().cursor, 3);
        assert_eq!(r.starts(), 1, "links {links:?}");
        assert!(r.device_plays().await);
        // The device would go on with x.
        play_for(1_000).await;
        assert_eq!(r.current(), spotify_id("y"));
        assert_eq!((r.starts(), r.last_started()), (2, spotify_id("y")));
    }
}
#[tokio::test(start_paused = true)]
async fn song_added_just_before_a_spotify_pair_starts_plays_before_it() {
    // Less than a second is left, but the device has not entered the pair.
    for left in [900, 600, 400] {
        let r = EngineRig::playing(spotify_songs(["x", "a", "b"]), &[1]).await;
        play_for(10_000 - left).await;
        r.engine.play_next(spotify_songs(["p"]));
        play_for(left + 500).await;
        assert_eq!(r.current(), spotify_id("p"), "{left} ms before the end");
        assert_eq!((r.starts(), r.last_started()), (2, spotify_id("p")));
    }
}
#[tokio::test(start_paused = true)]
async fn several_songs_that_ended_by_themselves_are_no_pick() {
    // The device plays on through the songs behind the edit while nobody can ask it.
    let r = EngineRig::playing(spotify_songs(["a", "b", "c", "d", "e"]), &[0]).await;
    play_for(19_000).await;
    r.engine.play_next(spotify_songs(["x"]));
    settle().await;
    tokio::time::advance(Duration::from_millis(12_500)).await;
    let playing = r.device.current_playback().await.unwrap().unwrap();
    assert_eq!(playing.id, spotify_id("d"), "c has played already");
    play_for(1_000).await;
    assert_eq!(
        (r.current(), r.last_started()),
        (spotify_id("x"), spotify_id("x"))
    );
}
#[tokio::test(start_paused = true)]
async fn seek_after_the_device_has_moved_on_does_not_hit_the_next_song() {
    let r = EngineRig::playing(spotify_songs(["a", "b", "c"]), &[0]).await;
    play_for(9_900).await;
    r.device.jump_to(1);
    r.engine.seek(5_000, ChangeOrigin::User);
    settle().await;
    let device = r.device.current_playback().await.unwrap().unwrap();
    assert_eq!((device.id, device.position_ms), (spotify_id("b"), 0));
    assert_eq!(r.current(), spotify_id("b"));
}
#[tokio::test(start_paused = true)]
async fn repeat_is_for_one_song_only() {
    let (api, _, _, backend) = rig();
    let user = ChangeOrigin::User;
    backend.load(1, run(&[ID, NEXT]), 0, 0, true, user).await;
    api.state(Some(state(NEXT, 100, true)));
    tick(4_000).await;
    api.calls.lock().unwrap().clear();
    // It was meant for the song before.
    backend.set_repeat_one(Some(ItemKey::Song(1))).await;
    assert!(!api.calls.lock().unwrap().contains(&"repeat:true".into()));
    backend.set_repeat_one(Some(ItemKey::Song(2))).await;
    assert!(api.calls.lock().unwrap().contains(&"repeat:true".into()));
}

impl AtEndRig {
    /// How often the run has ended and the device was paused, and whether playback failed.
    fn hand_overs(&mut self) -> (usize, usize, bool) {
        let calls = std::mem::take(&mut *self.api.calls.lock().unwrap());
        let pauses = calls.iter().filter(|call| *call == "pause").count();
        let events: Vec<_> = std::iter::from_fn(|| self.events.try_recv().ok()).collect();
        let ended = |e: &&BackendEvent| matches!(e, BackendEvent::RunEnded { .. });
        let failed = |e: &BackendEvent| matches!(e, BackendEvent::Error { .. });
        let failed = events.iter().any(failed);
        (events.iter().filter(ended).count(), pauses, failed)
    }
}
#[tokio::test(start_paused = true)]
async fn a_song_reported_as_playing_never_ends_however_little_is_left() {
    let mut r = AtEndRig::new(false).await;
    for left in [400, 100, 0] {
        // The report does not move for a while.
        r.api.state(Some(state(ID, 60_000 - left, true)));
        for _ in 0..12 {
            tick(250).await;
        }
        assert_eq!(r.hand_overs(), (0, 0, false), "{left} ms left");
    }
    r.api.state(Some(state(ID, 60_000, false)));
    tick(1_000).await;
    assert_eq!(r.hand_overs(), (1, 0, false));
}
#[tokio::test(start_paused = true)]
async fn an_outage_at_the_end_only_delays_the_hand_over() {
    // The pause fails, or already the question.
    for (pauses, reports) in [(8, 0), (0, 14), (5, 0)] {
        let r = AtEndRig::new(true).await;
        r.api.failed_pauses.store(pauses, Ordering::Relaxed);
        r.api.failed_reports.store(reports, Ordering::Relaxed);
        r.api.state(Some(state(NEXT, 100, true)));
        let failures = || {
            r.api.failed_pauses.load(Ordering::Relaxed)
                + r.api.failed_reports.load(Ordering::Relaxed)
        };
        // The tries get rarer.
        let mut tries = vec![];
        let mut left = failures();
        for i in 0..2_400 {
            tick(100).await;
            if failures() < left {
                left = failures();
                tries.push(i);
            }
        }
        let gaps: Vec<_> = tries.windows(2).map(|t| t[1] - t[0]).collect();
        assert!(gaps.first() < gaps.last(), "{gaps:?}");
        assert!(gaps.iter().all(|gap| *gap <= 301), "{gaps:?}");
        let mut r = r;
        assert_eq!(r.hand_overs(), (1, 1, false), "{pauses} {reports}");
    }
}
#[tokio::test(start_paused = true)]
async fn an_outage_that_begins_just_before_the_end_does_not_stop_playback() {
    let mut r = AtEndRig::new(false).await;
    r.api.failed_reports.store(6, Ordering::Relaxed);
    // Not the question at the end, but a regular one before it.
    r.backend.seek_to(ItemKey::Song(1), 57_000).await;
    r.api.state(Some(state(ID, 60_000, false)));
    for _ in 0..100 {
        tick(100).await;
    }
    assert_eq!(r.hand_overs(), (1, 0, false));
}
#[tokio::test(start_paused = true)]
async fn a_command_replaces_a_pause_that_fails() {
    for command in ["seek", "load"] {
        let mut r = AtEndRig::new(true).await;
        r.api.failed_pauses.store(4, Ordering::Relaxed);
        r.api.state(Some(state(NEXT, 100, true)));
        tick(700).await;
        assert_eq!(r.hand_overs(), (0, 0, false));
        r.api.failed_pauses.store(0, Ordering::Relaxed);
        r.api.state(Some(state(ID, 10_000, true)));
        let user = ChangeOrigin::User;
        match command {
            "seek" => r.backend.seek_to(ItemKey::Song(1), 10_000).await,
            _ => r.backend.load(1, run(&[ID]), 0, 10_000, true, user).await,
        }
        for _ in 0..50 {
            tick(100).await;
        }
        assert_eq!(r.hand_overs(), (0, 0, false), "{command}");
    }
}

/// Song ID with 1000 ms left, followed by NEXT, THIRD and ID again.
async fn near_the_end_of_a_song() -> (
    Arc<Api>,
    SpotifyBackend,
    tokio::sync::broadcast::Receiver<BackendEvent>,
) {
    let (api, _, _, backend) = rig();
    let list = run(&[ID, NEXT, THIRD, ID]);
    let user = ChangeOrigin::User;
    backend.load(1, list, 0, 58_000, true, user).await;
    api.state(Some(state(ID, 59_000, true)));
    tick(1_000).await;
    let events = backend.subscribe();
    api.calls.lock().unwrap().clear();
    (api, backend, events)
}
fn started(events: &mut tokio::sync::broadcast::Receiver<BackendEvent>) -> Vec<ItemKey> {
    let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let cut = |e: &BackendEvent| {
        matches!(
            e,
            BackendEvent::RunEnded { .. } | BackendEvent::Error { .. }
        )
    };
    assert!(!events.iter().any(cut), "{events:?}");
    let started = events.into_iter().filter_map(|e| match e {
        BackendEvent::ItemStarted { key, .. } => Some(key),
        _ => None,
    });
    started.collect()
}
#[tokio::test(start_paused = true)]
async fn commands_for_a_song_never_reach_the_next_one() {
    // The device already plays NEXT. It says so, says nothing, or cannot be asked.
    for answer in ["next", "nothing", "error"] {
        for command in ["seek", "repeat"] {
            let (api, backend, mut events) = near_the_end_of_a_song().await;
            let next = Some(state(NEXT, 200, true));
            api.state(if answer == "nothing" {
                None
            } else {
                next.clone()
            });
            let failed = usize::from(answer == "error");
            api.failed_reports.store(failed, Ordering::Relaxed);
            if command == "seek" {
                backend.seek_to(ItemKey::Song(1), 5_000).await;
            } else {
                backend.set_repeat_one(Some(ItemKey::Song(1))).await;
                // The volume is sent without a new report.
                backend.set_volume(30).await;
                tick(300).await;
            }
            api.state(next);
            tick(700).await;
            tick(1_000).await;
            let calls = api.calls.lock().unwrap().clone();
            let hit = |call: &String| call.starts_with("seek") || call == "repeat:true";
            assert!(!calls.iter().any(hit), "{command}, {answer}: {calls:?}");
            assert_eq!(started(&mut events), [ItemKey::Song(2)], "{answer}");
        }
    }
}
#[tokio::test(start_paused = true)]
async fn commands_near_the_end_reach_a_song_that_still_plays() {
    let (api, backend, mut events) = near_the_end_of_a_song().await;
    let sent = |call: &str| api.calls.lock().unwrap().iter().any(|c| c == call);
    // The device cannot be asked: the shown position goes back, and the setting waits.
    api.failed_reports.store(1, Ordering::Relaxed);
    backend.seek_to(ItemKey::Song(1), 5_000).await;
    let position = std::iter::from_fn(|| events.try_recv().ok()).find_map(|e| match e {
        BackendEvent::PositionDiscontinuity { position_ms, .. } => Some(position_ms),
        _ => None,
    });
    assert_eq!(position, Some(59_000));
    api.failed_reports.store(1, Ordering::Relaxed);
    backend.set_repeat_one(Some(ItemKey::Song(1))).await;
    assert!(!sent("repeat:true"));
    api.state(Some(state(ID, 59_500, true)));
    tick(1_000).await;
    assert!(sent("repeat:true"));
    backend.seek_to(ItemKey::Song(1), 5_000).await;
    assert!(sent("seek:5000"));
    assert_eq!(started(&mut events), []);
}
#[tokio::test(start_paused = true)]
async fn another_copy_never_stops_the_song_that_has_started() {
    // The fourth song is another copy of the first one, and becomes the current one.
    let copy = || {
        let mut run = run(&[ID, NEXT]);
        if let RunItem::Song { uid, .. } = &mut run.items[1] {
            *uid = 5;
        }
        run
    };
    for asked in [true, false] {
        let (api, backend, mut events) = near_the_end_of_a_song().await;
        api.state(Some(state(NEXT, 200, true)));
        let failed = usize::from(!asked);
        api.failed_reports.store(failed, Ordering::Relaxed);
        backend.switch_copy(1, copy(), ItemKey::Song(1)).await;
        // The next report has come before the engine knows.
        backend.switch_copy(1, copy(), ItemKey::Song(1)).await;
        for position in [1_200, 2_200, 3_200] {
            api.state(Some(state(NEXT, position, true)));
            tick(1_000).await;
        }
        assert_eq!(started(&mut events), [ItemKey::Song(2)], "asked: {asked}");
        assert!(!api.calls.lock().unwrap().contains(&"pause".into()));
    }
    // While the song still plays the list ends after it, also when that is known later.
    for asked in [true, false] {
        let (api, backend, mut events) = near_the_end_of_a_song().await;
        api.failed_reports
            .store(usize::from(!asked), Ordering::Relaxed);
        backend.switch_copy(1, copy(), ItemKey::Song(1)).await;
        for position in [59_300, 59_650] {
            api.state(Some(state(ID, position, true)));
            tick(1_000).await;
        }
        let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
        assert!(
            events.contains(&BackendEvent::RunEnded { load_id: 1 }),
            "asked: {asked}, {events:?}"
        );
    }
}
#[tokio::test(start_paused = true)]
async fn a_copy_that_comes_too_late_leaves_the_queue_as_it_was() {
    for links in [&[0][..], &[]] {
        let songs = || spotify_songs(["p", "a", "x", "a", "y"]);
        let r = EngineRig::playing(songs(), links).await;
        play_for(19_900).await;
        assert_eq!(r.engine.queue().borrow().cursor, 1);
        // The device has gone on to x, but nobody has asked it yet.
        r.device.jump_to(2);
        let linked = links.iter().copied().collect();
        r.engine
            .set_queue_linked(songs(), linked, 3, ChangeOrigin::Sync, false);
        play_for(5_000).await;
        assert_eq!(r.current(), spotify_id("x"), "links {links:?}");
        assert_eq!(r.engine.queue().borrow().cursor, 2);
        assert_eq!(r.starts(), 1);
        assert!(r.device_plays().await);
        assert!(r.engine.player().borrow().play_requested);
        play_for(6_000).await;
        assert_eq!(r.engine.queue().borrow().cursor, 3);
        assert_eq!(r.starts(), 1);
    }
}
