#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
mod support;
use ap_model::{BackendKind, SourceType};
use ap_playback::StreamRequest;
use ap_playback::local::http::{AudioCache, HttpSource, RANGE_BYTES};
use ap_playback::local::{LocalError, OutputFormat, Render, SinkStream};
use ap_playback::{
    AudioSink, Backend, BackendEvent, BackendRun, CaptureSink, ChangeOrigin, ItemKey, LocalBackend,
    RunItem,
};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::net::TcpListener;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use support::{Memory, Resolver, track};
struct Server {
    url: String,
    stop: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<String>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn new(bytes: Vec<u8>, range: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}/audio", listener.local_addr().unwrap());
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let requests = Arc::new(Mutex::new(vec![]));
        let seen = requests.clone();
        let thread = std::thread::spawn(move || {
            while !flag.load(Ordering::Acquire) {
                let Ok((mut socket, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(1));
                    continue;
                };
                // Accepted sockets inherit O_NONBLOCK on macOS/BSD. A partial
                // write followed by WouldBlock would truncate the declared body.
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut request = Vec::new();
                let mut byte = [0];
                while socket.read(&mut byte).unwrap_or(0) > 0 {
                    request.push(byte[0]);
                    if request.ends_with(b"\r\n\r\n") {
                        break;
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                seen.lock().unwrap().push(request.clone());
                let requested = request
                    .lines()
                    .find_map(|s| s.strip_prefix("range: bytes="))
                    .and_then(|s| {
                        let (a, b) = s.split_once('-')?;
                        Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                    });
                let (start, end) = if range {
                    requested.unwrap_or((0, bytes.len() - 1))
                } else {
                    (0, bytes.len() - 1)
                };
                if start >= bytes.len() {
                    let _=socket.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    continue;
                }
                let end = end.min(bytes.len() - 1);
                let body = &bytes[start..=end];
                let status = if range {
                    "206 Partial Content"
                } else {
                    "200 OK"
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                    body.len(),
                    bytes.len()
                );
                let _ = socket.write_all(header.as_bytes());
                let _ = socket.write_all(body);
            }
        });
        Self {
            url,
            stop,
            requests,
            thread: Some(thread),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.thread.take().unwrap().join().unwrap();
    }
}
fn cache() -> AudioCache {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    AudioCache::new(std::env::temp_dir().join(format!(
        "ap-audio-test-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    )))
    .unwrap()
}
fn wav(frames: usize, rate: u32, value: i16) -> Vec<u8> {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(
            &mut cursor,
            hound::WavSpec {
                channels: 1,
                sample_rate: rate,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for _ in 0..frames {
            writer.write_sample(value).unwrap();
        }
        writer.finalize().unwrap();
    }
    cursor.into_inner()
}
fn flac(frames: usize, rate: usize, value: i32) -> Vec<u8> {
    use flacenc::{component::BitRepr, error::Verify};
    let mut config = flacenc::config::Encoder::default();
    config.block_size = 1000;
    let config = config.into_verified().unwrap();
    let samples = vec![value; frames];
    let source = flacenc::source::MemSource::from_samples(&samples, 1, 16, rate);
    let stream = flacenc::encode_with_fixed_block_size(&config, source, config.block_size).unwrap();
    let mut sink = flacenc::bitsink::ByteSink::new();
    stream.write(&mut sink).unwrap();
    let bytes = sink.into_inner();
    let source = symphonia::core::io::MediaSourceStream::new(
        Box::new(Cursor::new(bytes.clone())),
        symphonia::core::io::MediaSourceStreamOptions::default(),
    );
    symphonia::default::get_probe()
        .format(
            &symphonia::core::probe::Hint::new(),
            source,
            &symphonia::core::formats::FormatOptions::default(),
            &symphonia::core::meta::MetadataOptions::default(),
        )
        .expect("generated FLAC must probe");
    bytes
}
fn run(urls: &[&str]) -> BackendRun {
    BackendRun {
        kind: BackendKind::Local,
        items: urls
            .iter()
            .enumerate()
            .map(|(i, url)| {
                let mut track = track(&format!("item{i}"), SourceType::Plex);
                track.url = Some((*url).into());
                RunItem::Song {
                    uid: i as u64 + 1,
                    track,
                    block_end_uid: None,
                }
            })
            .collect(),
    }
}
async fn wait_worker() {
    tokio::time::sleep(Duration::from_millis(30)).await;
}
/// Waits until the worker has buffered what the exact-sample tests consume next.
///
/// The worker handles one command at a time and runs a decode step after each, so every
/// completed command proves another step ran, however slow the machine is. A step yields up
/// to 1024 frames, so 16 cover the ring. The stale load ID makes the command a no-op.
async fn wait_buffered(backend: &LocalBackend) {
    for _ in 0..16 {
        backend
            .update_upcoming(u64::MAX, run(&[]), ItemKey::Song(0))
            .await;
    }
}
fn setup() -> (LocalBackend, CaptureSink, Arc<Memory>) {
    let sink = CaptureSink::new(8000, 1);
    let memory = Arc::new(Memory::default());
    let backend = LocalBackend::new(
        Arc::new(Resolver),
        memory.clone(),
        cache(),
        Arc::new(sink.clone()),
    )
    .unwrap();
    (backend, sink, memory)
}
async fn pump_until_end(
    sink: &CaptureSink,
    events: &mut tokio::sync::broadcast::Receiver<BackendEvent>,
) -> Vec<BackendEvent> {
    let mut found = vec![];
    for _ in 0..200 {
        wait_worker().await;
        sink.pump(400);
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, BackendEvent::Error { .. }), "{event:?}");
            let ended = matches!(event, BackendEvent::RunEnded { .. });
            found.push(event);
            if ended {
                return found;
            }
        }
    }
    panic!("Audio did not end: {found:?}")
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn range_read_seek_and_disk_cache() {
    let bytes = (0..RANGE_BYTES * 5)
        .map(|i| (i % 251) as u8)
        .collect::<Vec<_>>();
    let server = Server::new(bytes.clone(), true);
    let request = StreamRequest {
        url: server.url.parse().unwrap(),
        headers: reqwest::header::HeaderMap::default(),
        allow_invalid_certs: false,
    };
    let c = cache();
    let req = request.clone();
    let ca = c.clone();
    let expected = bytes.clone();
    tokio::task::spawn_blocking(move || {
        let mut source = HttpSource::new(req, "PLEX:test".into(), ca).unwrap();
        let mut buffer = vec![0; 100];
        source.read_exact(&mut buffer).unwrap();
        assert_eq!(buffer, expected[..100]);
        source
            .seek(SeekFrom::Start(RANGE_BYTES as u64 + 7))
            .unwrap();
        source.read_exact(&mut buffer).unwrap();
        assert_eq!(buffer, expected[RANGE_BYTES + 7..RANGE_BYTES + 107]);
        source.seek(SeekFrom::Start(0)).unwrap();
        source.prefetch().unwrap();
    })
    .await
    .unwrap();
    let before = server.requests.lock().unwrap().len();
    tokio::task::spawn_blocking(move || {
        let mut source = HttpSource::new(request, "PLEX:test".into(), c).unwrap();
        let mut all = vec![];
        source.read_to_end(&mut all).unwrap();
        assert_eq!(all, bytes);
    })
    .await
    .unwrap();
    assert_eq!(server.requests.lock().unwrap().len(), before);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_range_forward_and_backward_seek() {
    let bytes = (0..RANGE_BYTES * 3)
        .map(|i| (i % 239) as u8)
        .collect::<Vec<_>>();
    let server = Server::new(bytes.clone(), false);
    let request = StreamRequest {
        url: server.url.parse().unwrap(),
        headers: reqwest::header::HeaderMap::default(),
        allow_invalid_certs: false,
    };
    tokio::task::spawn_blocking(move || {
        let mut source = HttpSource::new(request, "PLEX:no-range".into(), cache()).unwrap();
        source
            .seek(SeekFrom::Start(RANGE_BYTES as u64 + 100))
            .unwrap();
        let mut buffer = [0; 90];
        source.read_exact(&mut buffer).unwrap();
        assert_eq!(&buffer, &bytes[RANGE_BYTES + 100..RANGE_BYTES + 190]);
        source.seek(SeekFrom::Start(0)).unwrap();
        source.read_exact(&mut buffer).unwrap();
        assert_eq!(&buffer, &bytes[..90]);
    })
    .await
    .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wav_eof_position_and_gain_cache() {
    let server = Server::new(wav(8000, 8000, 3277), true);
    let (backend, sink, memory) = setup();
    backend.set_normalization(true).await;
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[&server.url]), 0, 0, true, ChangeOrigin::User)
        .await;
    let found = pump_until_end(&sink, &mut events).await;
    assert!(found.contains(&BackendEvent::ItemStarted {
        load_id: 1,
        key: ItemKey::Song(1)
    }));
    assert_eq!(backend.position_ms(), 1000);
    assert_eq!(backend.duration_ms(), 1000);
    let gain = *memory.gains.lock().unwrap().get("PLEX:item0").unwrap();
    assert!((gain - 1.93).abs() < 0.01);
    let samples = sink.samples();
    assert!(samples.iter().skip(80).any(|s| (*s - 0.193).abs() < 0.001));
    backend.stop().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn flac_decode_and_no_range_eof() {
    let server = Server::new(flac(8000, 8000, 6554), false);
    let (backend, sink, _) = setup();
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[&server.url]), 0, 0, true, ChangeOrigin::User)
        .await;
    pump_until_end(&sink, &mut events).await;
    assert_eq!(backend.position_ms(), 1000);
    assert!(sink.samples().iter().any(|s| (*s - 0.2).abs() < 0.001));
    backend.stop().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gapless_boundaries_at_consumed_sample_and_repeat_one() {
    let first = Server::new(wav(1600, 8000, 3277), true);
    let second = Server::new(wav(1600, 8000, 6554), true);
    let (backend, sink, _) = setup();
    let mut events = backend.subscribe();
    backend
        .load(
            9,
            run(&[&first.url, &second.url]),
            0,
            0,
            true,
            ChangeOrigin::User,
        )
        .await;
    wait_buffered(&backend).await;
    let samples = sink.pump(1600);
    assert!((samples[1599] - 0.1).abs() < 0.001);
    wait_worker().await;
    let before = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert!(!before.contains(&BackendEvent::ItemStarted {
        load_id: 9,
        key: ItemKey::Song(2)
    }));
    let samples = sink.pump(1600);
    assert!((samples[0] - 0.2).abs() < 0.001);
    let started = BackendEvent::ItemStarted {
        load_id: 9,
        key: ItemKey::Song(2),
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        while events.recv().await.unwrap() != started {}
    })
    .await
    .expect("second song must start");
    backend.stop().await;
    backend.set_repeat_one(true).await;
    backend
        .load(10, run(&[&first.url]), 0, 0, true, ChangeOrigin::User)
        .await;
    // Let the decoder refill between callbacks, as a real audio device does.
    // One immediate 3200-frame callback races the worker decoding the repeat.
    let mut repeated = Vec::new();
    for _ in 0..200 {
        wait_worker().await;
        sink.pump(80);
        repeated.extend(std::iter::from_fn(|| events.try_recv().ok()));
        assert!(
            !repeated
                .iter()
                .any(|e| matches!(e, BackendEvent::Error { .. })),
            "{repeated:?}"
        );
        if repeated.contains(&BackendEvent::ItemRepeated { load_id: 10 }) {
            break;
        }
    }
    assert_eq!(
        repeated
            .iter()
            .filter(|e| matches!(e, BackendEvent::ItemStarted { load_id: 10, .. }))
            .count(),
        1
    );
    assert!(repeated.contains(&BackendEvent::ItemRepeated { load_id: 10 }));
    assert!(
        !repeated
            .iter()
            .any(|e| matches!(e, BackendEvent::RunEnded { load_id: 10 }))
    );
    backend.stop().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paired_songs_have_no_silent_samples_between_them() {
    use ap_playback::{Engine, EngineDeps};
    let first = Server::new(wav(1600, 8000, 3277), true);
    let second = Server::new(wav(1600, 8000, 6554), true);
    let (backend, sink, memory) = setup();
    let backend = Arc::new(backend);
    let engine = Engine::spawn(EngineDeps {
        backends: vec![backend.clone()],
        persistence: memory,
        gate: support::Gate::new(),
    });
    engine.await_restored().await;
    engine.set_volume(100, ChangeOrigin::User);
    let tracks = [&first.url, &second.url].map(|url| {
        let mut track = track(url, SourceType::Plex);
        track.url = Some(url.clone());
        track
    });
    engine.set_queue_linked(tracks.into(), [0].into(), 0, ChangeOrigin::User, true);
    // The first audible sample proves that the engine has loaded the pair.
    wait_audible(&sink).await;
    wait_buffered(&backend).await;
    let samples = sink.pump(3199);
    assert_samples(&samples[80..1599], 0.1);
    assert_samples(&samples[1599..], 0.2);
    backend.stop().await;
}
/// Consumes silence and the first audible sample.
async fn wait_audible(sink: &CaptureSink) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while sink.pump(1)[0] == 0.0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("playback must start");
}
/// Collects events until the run ends.
async fn until_run_end(
    events: &mut tokio::sync::broadcast::Receiver<BackendEvent>,
) -> Vec<BackendEvent> {
    let mut found = vec![];
    tokio::time::timeout(Duration::from_secs(5), async {
        while !matches!(found.last(), Some(BackendEvent::RunEnded { .. })) {
            found.push(events.recv().await.unwrap());
        }
    })
    .await
    .expect("the run must end");
    found
}
fn assert_samples(samples: &[f32], expected: f32) {
    for (i, sample) in samples.iter().enumerate() {
        assert!(
            (sample - expected).abs() < 0.001,
            "sample {i} is {sample}, expected {expected}"
        );
    }
}
/// A run of the given items of `run`, played inside a block that ends with song 2.
fn paired(run: &BackendRun, uids: &[u64]) -> BackendRun {
    with_block(run, uids, Some((1, 2)))
}
fn with_block(run: &BackendRun, uids: &[u64], block: Option<(u64, u64)>) -> BackendRun {
    let item = |uid: &u64| {
        let key = ItemKey::Song(*uid);
        let mut item = run.items.iter().find(|i| i.key() == key).unwrap().clone();
        if let RunItem::Song { block_end_uid, .. } = &mut item {
            *block_end_uid =
                block.and_then(|(first, last)| (first..=last).contains(uid).then_some(last));
        }
        item
    };
    BackendRun {
        kind: run.kind,
        items: uids.iter().map(item).collect(),
    }
}
fn started_songs(events: &[BackendEvent]) -> Vec<u64> {
    let uids = events.iter().filter_map(|e| match e {
        BackendEvent::ItemStarted {
            key: ItemKey::Song(uid),
            ..
        } => Some(*uid),
        _ => None,
    });
    uids.collect()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_after_a_pair_do_not_restart_its_songs() {
    let first = Server::new(wav(1600, 8000, 3277), true);
    let second = Server::new(wav(8000, 8000, 6554), true);
    let after = Server::new(wav(1600, 8000, 9830), true);
    let added = Server::new(wav(1600, 8000, 13107), true);
    let songs = run(&[&first.url, &second.url, &after.url, &added.url]);
    let (backend, sink, _) = setup();
    let mut events = backend.subscribe();
    backend
        .load(
            1,
            paired(&songs, &[1, 2, 3]),
            0,
            0,
            true,
            ChangeOrigin::User,
        )
        .await;
    wait_buffered(&backend).await;
    let mut samples = sink.pump(800);
    // Song 2 is already decoding. Add song 4, then switch repeat one on and off.
    for (uids, current) in [(&[1, 2, 4, 3][..], 1), (&[1, 2], 2), (&[1, 2, 4, 3], 2)] {
        backend
            .update_upcoming(1, paired(&songs, uids), ItemKey::Song(current))
            .await;
        wait_buffered(&backend).await;
        samples.extend(sink.pump(1600));
    }
    while samples.len() < 11_200 {
        wait_buffered(&backend).await;
        samples.extend(sink.pump(800));
    }
    assert_samples(&samples[80..1600], 0.1);
    assert_samples(&samples[1600..9600], 0.2);
    assert_samples(&samples[9600..11_200], 0.4);
    let mut found = vec![];
    tokio::time::timeout(Duration::from_secs(5), async {
        while started_songs(&found).last() != Some(&4) {
            found.push(events.recv().await.unwrap());
        }
    })
    .await
    .expect("the added song must start");
    assert_eq!(started_songs(&found), [1, 2, 4]);
    backend.stop().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_after_decoding_past_a_pair_ends_the_run_at_its_end() {
    let first = Server::new(wav(1200, 8000, 3277), true);
    let second = Server::new(wav(1200, 8000, 6554), true);
    let good = Server::new(wav(1600, 8000, 9830), true);
    let bad = Server::new(b"not audio".to_vec(), true);
    for after in [&good, &bad] {
        let songs = run(&[&first.url, &second.url, &after.url, &good.url]);
        let (backend, sink, _) = setup();
        let mut events = backend.subscribe();
        backend
            .load(
                1,
                paired(&songs, &[1, 2, 3]),
                0,
                0,
                true,
                ChangeOrigin::User,
            )
            .await;
        // Everything up to song 3 is decoded while song 1 is heard.
        wait_buffered(&backend).await;
        let mut samples = sink.pump(800);
        for uids in [&[1, 2, 4, 3][..], &[1, 2, 3, 4], &[1, 2]] {
            backend
                .update_upcoming(1, paired(&songs, uids), ItemKey::Song(1))
                .await;
        }
        wait_buffered(&backend).await;
        samples.extend(sink.pump(2000));
        assert_samples(&samples[80..1200], 0.1);
        assert_samples(&samples[1200..2400], 0.2);
        assert_samples(&samples[2400..], 0.0);
        let mut found = vec![];
        tokio::time::timeout(Duration::from_secs(5), async {
            while found.last() != Some(&BackendEvent::RunEnded { load_id: 1 }) {
                found.push(events.recv().await.unwrap());
            }
        })
        .await
        .expect("the run must end after the pair");
        assert_eq!(started_songs(&found), [1, 2]);
        assert!(
            !found
                .iter()
                .any(|e| matches!(e, BackendEvent::Error { .. }))
        );
        backend.stop().await;
    }
}
/// Restores the shuffled queue c, d, a of the playlist a, c, d (uids 1, 2, 3), plays it on the
/// real backend and turns shuffle off while a plays, so that c and d play again. Returns the
/// samples from the first one of c on, and the events of the backend.
async fn shuffle_off_before_replaying(linked: bool) -> (Vec<f32>, Vec<BackendEvent>) {
    use ap_model::{QueueEntry, QueueState};
    use ap_playback::{Engine, EngineDeps, PlayerSettings};
    let servers = [9830, 3277, 6554].map(|value| Server::new(wav(16_000, 8000, value), true));
    let (backend, sink, memory) = setup();
    let backend = Arc::new(backend);
    let entries = servers.iter().zip(1..).map(|(server, uid)| {
        let mut track = track(&format!("song{uid}"), SourceType::Plex);
        track.url = Some(server.url.clone());
        QueueEntry {
            uid,
            track,
            linked_to_next: linked && uid == 2,
        }
    });
    *memory.queue.lock().unwrap() = QueueState {
        entries: entries.collect(),
        order: Arc::new([1, 2, 0]),
        cursor: 0,
        next_uid: 4,
        ..QueueState::default()
    };
    *memory.settings.lock().unwrap() = PlayerSettings {
        shuffle: true,
        volume: 100,
        ..PlayerSettings::default()
    };
    let mut events = backend.subscribe();
    let engine = Engine::spawn(EngineDeps {
        backends: vec![backend.clone()],
        persistence: memory,
        gate: support::Gate::new(),
    });
    engine.await_restored().await;
    engine.play(ChangeOrigin::User);
    wait_audible(&sink).await;
    let mut samples = vec![0.0];
    let mut found = vec![];
    while !found
        .iter()
        .any(|e| matches!(e, BackendEvent::RunEnded { .. }))
    {
        assert!(samples.len() < 120_000, "playback must end: {found:?}");
        wait_buffered(&backend).await;
        samples.extend(sink.pump(400));
        found.extend(std::iter::from_fn(|| events.try_recv().ok()));
        if engine.queue().borrow().shuffle && started_songs(&found).last() == Some(&1) {
            engine.set_shuffle(false, ChangeOrigin::User);
            let mut queue = engine.queue();
            queue.wait_for(|q| !q.shuffle).await.unwrap();
        }
    }
    backend.stop().await;
    (samples, found)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pair_plays_in_full_again_after_shuffle_is_turned_off() {
    let (samples, events) = shuffle_off_before_replaying(true).await;
    assert_eq!(started_songs(&events), [2, 3, 1, 2, 3]);
    assert!(events.iter().all(|e| e.load_id() == events[0].load_id()));
    for (i, level) in [0.1, 0.2, 0.3, 0.1, 0.2].into_iter().enumerate() {
        let start = i * 16_000;
        assert_samples(&samples[start.max(80)..start + 16_000], level);
    }
    assert_samples(&samples[80_000..], 0.0);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpaired_song_restarts_in_place_after_shuffle_is_turned_off() {
    let (_, events) = shuffle_off_before_replaying(false).await;
    assert_eq!(started_songs(&events), [2, 3, 1, 2, 2, 3]);
    assert!(events.iter().all(|e| e.load_id() == events[0].load_id()));
}
/// Plays songs 1, 2 and 3 (1 and 2 of 1200 samples, 3 of 16,000), consumes `heard` samples and
/// then replaces the run by `uids`, still naming song 2 as the current one. Returns the samples
/// after `heard` and the songs that started until the run ended.
async fn update_naming_song_2(
    heard: usize,
    uids: &[u64],
    block_end_uid: Option<u64>,
) -> (Vec<f32>, Vec<u64>) {
    let servers = [(1200, 3277), (1200, 6554), (16_000, 9830), (1600, 13107)]
        .map(|(frames, value)| Server::new(wav(frames, 8000, value), true));
    let urls: Vec<_> = servers.iter().map(|s| s.url.as_str()).collect();
    let songs = run(&urls);
    let with_end = |uids: &[u64]| with_block(&songs, uids, block_end_uid.map(|end| (1, end)));
    let (backend, sink, _) = setup();
    let mut events = backend.subscribe();
    let loaded = with_end(&[1, 2, 3]);
    backend
        .load(1, loaded, 0, 0, true, ChangeOrigin::User)
        .await;
    wait_buffered(&backend).await;
    sink.pump(heard);
    backend
        .update_upcoming(1, with_end(uids), ItemKey::Song(2))
        .await;
    let mut samples = vec![];
    while samples.len() < 24_000 {
        wait_buffered(&backend).await;
        samples.extend(sink.pump(800));
    }
    let found = until_run_end(&mut events).await;
    backend.stop().await;
    (samples, started_songs(&found))
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_update_does_not_cut_the_song_after_a_pair() {
    // Add song 4, switch repeat one on, and change only what comes later.
    for (uids, plays_added) in [
        (&[1, 2, 4, 3][..], false),
        (&[1, 2], false),
        (&[1, 2, 3, 4], true),
        (&[1, 2, 4, 3, 4], true),
    ] {
        for into_song_3 in [1, 40] {
            let (samples, started) = update_naming_song_2(2400 + into_song_3, uids, Some(2)).await;
            let rest = 16_000 - into_song_3;
            assert_samples(&samples[..rest], 0.3);
            if plays_added {
                assert_eq!(started, [1, 2, 3, 4]);
                assert_samples(&samples[rest..rest + 1600], 0.4);
            } else {
                assert_eq!(started, [1, 2, 3]);
                assert_samples(&samples[rest..], 0.0);
            }
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_at_the_last_sample_of_a_pair_ends_the_run() {
    let (samples, started) = update_naming_song_2(2400, &[1, 2, 4, 3], Some(2)).await;
    assert_eq!(started, [1, 2]);
    assert_samples(&samples, 0.0);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_update_restarts_the_named_song_when_unpaired() {
    let (samples, _) = update_naming_song_2(2440, &[1, 2, 4, 3], None).await;
    assert_samples(&samples[80..1160], 0.2);
    assert_samples(&samples[1160..2760], 0.4);
    assert_samples(&samples[2760..18_760], 0.3);
    assert_samples(&samples[18_760..], 0.0);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_racing_with_the_end_of_a_pair_never_cuts_a_song() {
    let servers = [(1200, 3277), (1200, 6554), (8000, 9830), (1600, 13107)]
        .map(|(frames, value)| Server::new(wav(frames, 8000, value), true));
    let urls: Vec<_> = servers.iter().map(|s| s.url.as_str()).collect();
    let songs = run(&urls);
    let (backend, sink, _) = setup();
    for load_id in 1..=80 {
        // The output reaches the end of the pair at a different moment of the update each time.
        let before = usize::try_from(load_id).unwrap();
        let mut events = backend.subscribe();
        let loaded = paired(&songs, &[1, 2, 3]);
        backend
            .load(load_id, loaded, 0, 0, true, ChangeOrigin::User)
            .await;
        wait_buffered(&backend).await;
        sink.pump(2400 - before);
        let output = sink.clone();
        let (rendering, wait_rendering) = tokio::sync::oneshot::channel();
        let racing = tokio::task::spawn_blocking(move || {
            rendering.send(()).unwrap();
            let samples = (0..before + 400).flat_map(|_| output.pump(1));
            samples.collect::<Vec<_>>()
        });
        wait_rendering.await.unwrap();
        backend
            .update_upcoming(load_id, paired(&songs, &[1, 2, 4, 3]), ItemKey::Song(2))
            .await;
        let mut samples = racing.await.unwrap();
        while samples.len() < before + 9000 {
            wait_buffered(&backend).await;
            samples.extend(sink.pump(400));
        }
        let started = started_songs(&until_run_end(&mut events).await);
        assert_samples(&samples[..before], 0.2);
        if started == [1, 2] {
            assert_samples(&samples[before..], 0.0);
        } else {
            assert_eq!(started, [1, 2, 3]);
            assert_samples(&samples[before..before + 8000], 0.3);
        }
    }
    backend.stop().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_racing_with_local_pair_start_keeps_its_samples() {
    let servers = [(1200, 3277), (1200, 6554), (8000, 9830), (1600, 13107)]
        .map(|(frames, value)| Server::new(wav(frames, 8000, value), true));
    let urls: Vec<_> = servers.iter().map(|s| s.url.as_str()).collect();
    let songs = run(&urls);
    let (backend, sink, _) = setup();
    let mut events = backend.subscribe();
    let loaded = with_block(&songs, &[1, 2, 3], Some((2, 3)));
    backend
        .load(1, loaded, 0, 0, true, ChangeOrigin::User)
        .await;
    wait_buffered(&backend).await;
    let samples = sink.pump(1240);
    assert_samples(&samples[1200..], 0.2);
    let edited = with_block(&songs, &[1, 4, 2, 3], Some((2, 3)));
    backend.update_upcoming(1, edited, ItemKey::Song(1)).await;
    let mut samples = Vec::new();
    while samples.len() < 9600 {
        wait_buffered(&backend).await;
        samples.extend(sink.pump(400));
    }
    assert_samples(&samples[..1160], 0.2);
    assert_samples(&samples[1160..9160], 0.3);
    assert_eq!(started_songs(&until_run_end(&mut events).await), [1, 2, 3]);
    backend.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn seek_pause_volume_and_normalization_ramp() {
    let server = Server::new(wav(16_000, 8000, 3277), true);
    let (backend, sink, _) = setup();
    backend
        .load(1, run(&[&server.url]), 0, 0, true, ChangeOrigin::User)
        .await;
    wait_buffered(&backend).await;
    sink.pump(800);
    assert_eq!(backend.position_ms(), 100);
    backend.pause().await;
    sink.pump(800);
    assert_eq!(backend.position_ms(), 100);
    backend.seek_to(1000).await;
    backend.play(ChangeOrigin::User).await;
    wait_buffered(&backend).await;
    sink.pump(800);
    assert_eq!(backend.position_ms(), 1100);
    backend.set_normalization(true).await;
    let ramp = sink.pump(100);
    assert!(ramp[0] < ramp[79]);
    assert!((ramp[99] - 0.193).abs() < 0.001);
    backend.set_volume(50).await;
    let ramp = sink.pump(100);
    assert!(ramp[0] > ramp[79]);
    assert!((ramp[99] - 0.0965).abs() < 0.001);
    backend.stop().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn decode_error_is_event_not_hung_playback() {
    let server = Server::new(b"not audio".to_vec(), true);
    let (backend, _, _) = setup();
    let mut events = backend.subscribe();
    backend
        .load(17, run(&[&server.url]), 0, 0, true, ChangeOrigin::User)
        .await;
    let event = events.recv().await.unwrap();
    assert!(matches!(
        event,
        BackendEvent::Error {
            load_id: 17,
            key: Some(ItemKey::Song(1)),
            ..
        }
    ));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resamples_when_output_rate_differs() {
    let server = Server::new(wav(16_000, 16000, 3277), true);
    let (backend, sink, _) = setup();
    let mut events = backend.subscribe();
    backend
        .load(1, run(&[&server.url]), 0, 0, true, ChangeOrigin::User)
        .await;
    pump_until_end(&sink, &mut events).await;
    assert_eq!(backend.position_ms(), 1000);
    assert!(sink.samples().iter().any(|s| (*s - 0.1).abs() < 0.001));
    backend.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn engine_skips_failed_lookahead_after_audible_song_drains() {
    use ap_playback::{Engine, EngineDeps, EngineEvent};
    let first = Server::new(wav(1600, 8000, 3277), true);
    let bad = Server::new(b"invalid audio".to_vec(), true);
    let last = Server::new(wav(1600, 8000, 6554), true);
    let (backend, sink, memory) = setup();
    let backend = Arc::new(backend);
    let engine = Engine::spawn(EngineDeps {
        backends: vec![backend.clone()],
        persistence: memory,
        gate: support::Gate::new(),
    });
    engine.await_restored().await;
    engine.set_volume(100, ChangeOrigin::User);
    let tracks = [&first.url, &bad.url, &last.url]
        .into_iter()
        .enumerate()
        .map(|(i, url)| {
            let mut track = track(&format!("track{i}"), SourceType::Plex);
            track.url = Some(url.clone());
            track
        })
        .collect();
    let mut events = engine.events();
    engine.set_queue(tracks, 0, ChangeOrigin::User, true);
    let mut failed = false;
    let mut last_started = false;
    for _ in 0..100 {
        wait_worker().await;
        sink.pump(400);
        while let Ok(event) = events.try_recv() {
            if let EngineEvent::Error { .. } = event {
                failed = true;
            }
            if let EngineEvent::ItemStarted { order_pos: 2, .. } = event {
                last_started = true;
            }
        }
        if failed && last_started {
            break;
        }
    }
    assert!(failed && last_started);
    assert_eq!(
        engine.queue().borrow().current().unwrap().track.id,
        "track2"
    );
    assert!(
        sink.samples()
            .iter()
            .take(1600)
            .skip(80)
            .any(|s| (*s - 0.1).abs() < 0.001)
    );
    backend.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gain_analysis_uses_first_six_seconds_even_when_restoring_a_seek() {
    let mut cursor = Cursor::new(Vec::new());
    {
        let mut writer = hound::WavWriter::new(
            &mut cursor,
            hound::WavSpec {
                channels: 1,
                sample_rate: 8000,
                bits_per_sample: 16,
                sample_format: hound::SampleFormat::Int,
            },
        )
        .unwrap();
        for i in 0..64_000 {
            writer
                .write_sample(if i < 48_000 { 3277_i16 } else { 16_384_i16 })
                .unwrap();
        }
        writer.finalize().unwrap();
    }
    let server = Server::new(cursor.into_inner(), true);
    let (backend, sink, memory) = setup();
    backend.set_normalization(true).await;
    backend
        .load(1, run(&[&server.url]), 0, 7000, true, ChangeOrigin::User)
        .await;
    wait_buffered(&backend).await;
    let samples = sink.pump(800);
    assert!((memory.gains.lock().unwrap()["PLEX:item0"] - 1.93).abs() < 0.01);
    assert!((samples[799] - 0.965).abs() < 0.001);
    assert_eq!(backend.position_ms(), 7100);
    backend.stop().await;
}

/// Writes `bytes` to a file and returns its URL. Reading it needs no async worker.
fn file_url(bytes: &[u8]) -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "ap-audio-file-{}-{}.wav",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&path, bytes).unwrap();
    reqwest::Url::from_file_path(path).unwrap().into()
}
/// Song 1 (1200 samples of 0.1) has just ended and 40 samples of song 2 (8000 of 0.2) have played,
/// but the only async worker is busy, so nobody knows that yet. Sending through the returned channel
/// frees the worker.
async fn unreported_start_of_song_2() -> (LocalBackend, CaptureSink, std::sync::mpsc::Sender<()>) {
    let songs =
        [(1200, 3277), (8000, 6554)].map(|(frames, value)| file_url(&wav(frames, 8000, value)));
    let (backend, sink, _) = setup();
    let loaded = run(&[&songs[0], &songs[1]]);
    backend
        .load(1, loaded, 0, 0, true, ChangeOrigin::User)
        .await;
    wait_buffered(&backend).await;
    let (free, wait_free) = std::sync::mpsc::channel();
    let (busy, wait_busy) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        busy.send(()).unwrap();
        let _ = wait_free.recv();
    });
    wait_busy.await.unwrap();
    let samples = sink.pump(1240);
    assert_samples(&samples[1200..], 0.2);
    (backend, sink, free)
}
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn output_switch_as_a_song_starts_keeps_that_song_and_its_position() {
    let (backend, sink, free) = unreported_start_of_song_2().await;
    let mut events = backend.subscribe();
    backend.select_output_device(Some("other".into())).await;
    assert_eq!(backend.position_ms(), 5);
    let reported = std::iter::from_fn(|| events.try_recv().ok()).collect::<Vec<_>>();
    assert_eq!(started_songs(&reported), [2], "the engine must learn it");
    free.send(()).unwrap();
    wait_buffered(&backend).await;
    let samples = sink.pump(800);
    assert_samples(&samples[80..], 0.2);
    assert_eq!(backend.position_ms(), 105);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn seek_as_the_next_song_starts_does_not_reopen_the_old_song() {
    let (backend, sink, free) = unreported_start_of_song_2().await;
    backend.seek_to(100).await;
    free.send(()).unwrap();
    wait_buffered(&backend).await;
    let samples = sink.pump(800);
    assert_samples(&samples[80..], 0.2);
    assert_eq!(backend.position_ms(), 105);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_switch_before_the_first_sample_keeps_the_loaded_position() {
    let song = file_url(&wav(16_000, 8000, 3277));
    let (backend, sink, _) = setup();
    for (load_id, position) in [(1, 0), (2, 500)] {
        backend
            .load(
                load_id,
                run(&[&song]),
                0,
                position,
                true,
                ChangeOrigin::User,
            )
            .await;
        if load_id == 1 {
            wait_buffered(&backend).await;
            sink.pump(80);
        }
    }
    backend.select_output_device(Some("other".into())).await;
    wait_buffered(&backend).await;
    sink.pump(80);
    assert_eq!(backend.position_ms(), 510);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn update_with_changed_song_details_ends() {
    let servers = [(1200, 3277), (1200, 6554), (8000, 9830)]
        .map(|(frames, value)| Server::new(wav(frames, 8000, value), true));
    let urls: Vec<_> = servers.iter().map(|s| s.url.as_str()).collect();
    let songs = run(&urls);
    // While song 2 or already song 3 plays, the title of the playing song changes.
    for (heard, renamed, level) in [(1240, 1, 0.2), (2440, 2, 0.3)] {
        let (backend, sink, _) = setup();
        backend
            .load(
                1,
                paired(&songs, &[1, 2, 3]),
                0,
                0,
                true,
                ChangeOrigin::User,
            )
            .await;
        wait_buffered(&backend).await;
        sink.pump(heard);
        let mut edited = paired(&songs, &[1, 2, 3]);
        if let RunItem::Song { track, .. } = &mut edited.items[renamed] {
            track.title = "Renamed".into();
        }
        let update = backend.update_upcoming(1, edited, ItemKey::Song(2));
        tokio::time::timeout(Duration::from_secs(5), update)
            .await
            .expect("the update must end");
        assert_samples(&sink.pump(400), level);
        backend.stop().await;
    }
}
/// A sink whose device list takes until it is released. Notes when two uses of the devices overlap.
#[derive(Clone)]
struct SlowDevices {
    output: CaptureSink,
    state: Arc<SlowState>,
}
#[derive(Default)]
struct SlowState {
    uses: std::sync::atomic::AtomicUsize,
    overlapped: AtomicBool,
    listing: AtomicBool,
    released: AtomicBool,
}
impl SlowState {
    fn using<T>(&self, action: impl FnOnce() -> T) -> T {
        if self.uses.fetch_add(1, Ordering::SeqCst) > 0 {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        let result = action();
        self.uses.fetch_sub(1, Ordering::SeqCst);
        result
    }
}
/// Lets the list finish when the test ends, also when it fails.
struct Release(Arc<SlowState>);
impl Drop for Release {
    fn drop(&mut self) {
        self.0.released.store(true, Ordering::SeqCst);
    }
}
struct SlowStream(Option<Box<dyn SinkStream>>, Arc<SlowState>);
impl SinkStream for SlowStream {}
impl Drop for SlowStream {
    fn drop(&mut self) {
        self.1.using(|| self.0 = None);
    }
}
impl AudioSink for SlowDevices {
    fn devices(&self) -> Result<Vec<String>, LocalError> {
        self.state.using(|| {
            self.state.listing.store(true, Ordering::SeqCst);
            while !self.state.released.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(1));
            }
            self.output.devices()
        })
    }
    fn format(&self, device: Option<&str>) -> Result<OutputFormat, LocalError> {
        self.state.using(|| self.output.format(device))
    }
    fn start(
        &self,
        device: Option<&str>,
        render: Render,
        lost: Arc<AtomicBool>,
    ) -> Result<Box<dyn SinkStream>, LocalError> {
        let stream = self
            .state
            .using(|| self.output.start(device, render, lost))?;
        Ok(Box::new(SlowStream(Some(stream), self.state.clone())))
    }
    fn default_device_name(&self) -> Option<String> {
        self.state.using(|| None)
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slow_device_list_overlaps_nothing_and_blocks_no_playback_command() {
    let songs = [3277, 6554].map(|value| file_url(&wav(16_000, 8000, value)));
    let songs = run(&[&songs[0], &songs[1]]);
    let slow = SlowDevices {
        output: CaptureSink::new(8000, 1),
        state: Arc::default(),
    };
    let backend = LocalBackend::new(
        Arc::new(Resolver),
        Arc::new(Memory::default()),
        cache(),
        Arc::new(slow.clone()),
    );
    let backend = Arc::new(backend.unwrap());
    let release = Release(slow.state.clone());
    let overlapped = || slow.state.overlapped.load(Ordering::SeqCst);
    let user = ChangeOrigin::User;
    backend.load(1, songs.clone(), 0, 0, true, user).await;
    wait_buffered(&backend).await;
    slow.output.pump(800);
    let lister = backend.clone();
    let list = tokio::task::spawn_blocking(move || lister.output_devices());
    while !slow.state.listing.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        backend.pause().await;
        backend.play(user).await;
        // Long enough for a check of the default output, which is due every second.
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert!(!overlapped(), "the default output must not be checked now");
        // These need a new output, which has to wait. What comes later still counts.
        backend.seek_to(1000).await;
        assert!(!overlapped(), "no output may be opened or closed now");
        assert_eq!(backend.position_ms(), 1000);
        assert_samples(&slow.output.pump(80), 0.0);
        backend.pause().await;
        backend.load(2, songs.clone(), 1, 0, false, user).await;
        backend.seek_to(500).await;
        backend.update_upcoming(2, songs, ItemKey::Song(2)).await;
        backend.play(user).await;
    })
    .await
    .expect("the device list must not hold up playback commands");
    assert!(!list.is_finished());
    drop(release);
    assert_eq!(list.await.unwrap().unwrap(), ["Capture"]);
    wait_worker().await;
    wait_buffered(&backend).await;
    let samples = slow.output.pump(800);
    assert_samples(&samples[80..], 0.2);
    assert_eq!(backend.position_ms(), 600);
    backend.stop().await;
    assert!(!overlapped());
}
