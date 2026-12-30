#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
mod support;
use ap_model::{BackendKind, SourceType};
use ap_playback::StreamRequest;
use ap_playback::local::http::{AudioCache, HttpSource, RANGE_BYTES};
use ap_playback::local::{LocalError, Opened, Render, SinkStream};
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
    backend.output_settled().await;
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
        connection: String::new(),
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
        connection: String::new(),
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
    backend.set_repeat_one(Some(ItemKey::Song(1))).await;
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
    backend.seek_to(ItemKey::Song(1), 1000).await;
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
    backend.output_settled().await;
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
    backend.seek_to(ItemKey::Song(1), 100).await;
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
/// What a system call of [`HungDevices`] does.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Call {
    List,
    Open,
    CheckDefault,
    Close,
}
/// Sound system whose calls hang while they are blocked. Every opened device has an output of its
/// own, which can be pumped.
#[derive(Clone, Default)]
struct HungDevices(Arc<HungState>);
#[derive(Default)]
struct HungState {
    uses: std::sync::atomic::AtomicUsize,
    overlapped: AtomicBool,
    blocked: Mutex<std::collections::HashSet<Call>>,
    hanging: Mutex<Vec<Call>>,
    default: Mutex<String>,
    refused: Mutex<std::collections::HashSet<String>>,
    /// Like some systems, opens a device only while no other one is open.
    exclusive: AtomicBool,
    open: std::sync::atomic::AtomicUsize,
    /// The name and output of everything that was opened, and its "lost" flag.
    outputs: Mutex<Vec<(String, CaptureSink, Arc<AtomicBool>)>>,
    access: Mutex<()>,
    /// 15 s unless set.
    patience: Mutex<Option<Duration>>,
}
impl HungState {
    fn call<T>(&self, call: Call, action: impl FnOnce() -> T) -> T {
        if self.uses.fetch_add(1, Ordering::SeqCst) > 0 {
            self.overlapped.store(true, Ordering::SeqCst);
        }
        self.hanging.lock().unwrap().push(call);
        while self.blocked.lock().unwrap().contains(&call) {
            std::thread::sleep(Duration::from_millis(1));
        }
        self.hanging.lock().unwrap().retain(|c| *c != call);
        let result = action();
        self.uses.fetch_sub(1, Ordering::SeqCst);
        result
    }
    fn output(&self, index: usize) -> CaptureSink {
        self.outputs.lock().unwrap()[index].1.clone()
    }
    fn opened(&self) -> Vec<String> {
        let outputs = self.outputs.lock().unwrap();
        outputs.iter().map(|o| o.0.clone()).collect()
    }
    async fn until_hanging(&self, call: Call) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !self.hanging.lock().unwrap().contains(&call) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the call must be made");
    }
}
struct HungStream(Option<Box<dyn SinkStream>>, Arc<HungState>);
impl SinkStream for HungStream {}
impl Drop for HungStream {
    fn drop(&mut self) {
        self.1.call(Call::Close, || self.0 = None);
        self.1.open.fetch_sub(1, Ordering::SeqCst);
    }
}
impl AudioSink for HungDevices {
    fn devices(&self) -> Result<Vec<String>, LocalError> {
        self.0.call(Call::List, || Ok(vec!["Speakers".into()]))
    }
    fn open(
        &self,
        device: Option<&str>,
        render: Render,
        lost: Arc<AtomicBool>,
    ) -> Result<Opened, LocalError> {
        self.0.call(Call::Open, || {
            let default = self.0.default.lock().unwrap().clone();
            let name = device.unwrap_or(&default).to_owned();
            let busy =
                self.0.exclusive.load(Ordering::SeqCst) && self.0.open.load(Ordering::SeqCst) > 0;
            if busy || self.0.refused.lock().unwrap().contains(&name) {
                return Err(LocalError::Output(format!("{name} is busy")));
            }
            let sink = CaptureSink::new(8000, 1);
            let opened = sink.open(device, render, lost.clone())?;
            self.0.open.fetch_add(1, Ordering::SeqCst);
            let mut outputs = self.0.outputs.lock().unwrap();
            outputs.push((name.clone(), sink, lost));
            Ok(Opened {
                stream: Box::new(HungStream(Some(opened.stream), self.0.clone())),
                default_name: device.is_none().then_some(name),
                ..opened
            })
        })
    }
    fn default_device_name(&self) -> Option<String> {
        self.0.call(Call::CheckDefault, || {
            Some(self.0.default.lock().unwrap().clone())
        })
    }
    fn device_access(&self) -> &Mutex<()> {
        &self.0.access
    }
    fn patience(&self) -> Duration {
        let patience = *self.0.patience.lock().unwrap();
        patience.unwrap_or(Duration::from_secs(15))
    }
}
/// Makes calls hang until dropped, also when the test fails.
struct Block(Arc<HungState>);
impl Block {
    fn new(state: &Arc<HungState>, calls: &[Call]) -> Self {
        state.blocked.lock().unwrap().extend(calls);
        Self(state.clone())
    }
}
impl Drop for Block {
    fn drop(&mut self) {
        self.0.blocked.lock().unwrap().clear();
    }
}
/// Songs 1 (0.1) and 2 (0.2) of 5 seconds each, for a backend on a sound system that can hang.
fn on_hung_devices() -> (Arc<LocalBackend>, Arc<HungState>, BackendRun) {
    on_devices_with_patience(None)
}
fn on_devices_with_patience(
    patience: Option<Duration>,
) -> (Arc<LocalBackend>, Arc<HungState>, BackendRun) {
    let songs = [3277, 6554].map(|value| file_url(&wav(40_000, 8000, value)));
    let songs = run(&[&songs[0], &songs[1]]);
    let devices = HungDevices::default();
    *devices.0.default.lock().unwrap() = "Speakers".into();
    *devices.0.patience.lock().unwrap() = patience;
    let backend = LocalBackend::new(
        Arc::new(Resolver),
        Arc::new(Memory::default()),
        cache(),
        Arc::new(devices.clone()),
    );
    (Arc::new(backend.unwrap()), devices.0, songs)
}
/// Runs every playback command, none of which may wait for the sound system.
async fn use_all_commands(backend: &LocalBackend, songs: &BackendRun, id: u64) {
    let user = ChangeOrigin::User;
    let started = std::time::Instant::now();
    backend.pause().await;
    backend.play(user).await;
    backend.seek_to(ItemKey::Song(1), 2000).await;
    backend.seek_to_item(ItemKey::Song(2), 100).await;
    backend.stop().await;
    backend.load(id, songs.clone(), 0, 0, false, user).await;
    backend
        .update_upcoming(id, songs.clone(), ItemKey::Song(1))
        .await;
    backend.seek_to(ItemKey::Song(1), 1000).await;
    backend.play(user).await;
    let took = started.elapsed();
    assert!(took < Duration::from_secs(1), "commands took {took:?}");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_hanging_device_call_holds_up_a_playback_command() {
    for call in [Call::List, Call::Open, Call::CheckDefault, Call::Close] {
        let (backend, state, songs) = on_hung_devices();
        let user = ChangeOrigin::User;
        if call != Call::Open {
            backend.load(1, songs.clone(), 0, 0, true, user).await;
            wait_buffered(&backend).await;
            state.output(0).pump(800);
        }
        let block = Block::new(&state, &[call]);
        let mut list = None;
        match call {
            Call::List => {
                let lister = backend.clone();
                list = Some(tokio::task::spawn_blocking(move || lister.output_devices()));
            }
            Call::Open => backend.load(1, songs.clone(), 0, 0, true, user).await,
            Call::CheckDefault => {}
            Call::Close => backend.stop().await,
        }
        state.until_hanging(call).await;
        use_all_commands(&backend, &songs, 2).await;
        // The hanging call lasts for several seconds, and the commands still count afterwards.
        tokio::time::sleep(Duration::from_millis(2200)).await;
        use_all_commands(&backend, &songs, 3).await;
        assert_eq!(backend.position_ms(), 1000, "{call:?}");
        assert!(!state.overlapped.load(Ordering::SeqCst), "{call:?}");
        drop(block);
        if let Some(list) = list {
            assert_eq!(list.await.unwrap().unwrap(), ["Speakers"]);
        }
        wait_buffered(&backend).await;
        let last = state.opened().len() - 1;
        let samples = state.output(last).pump(800);
        assert_samples(&samples[80..], 0.1);
        assert_eq!(backend.position_ms(), 1100, "{call:?}");
        assert!(!state.overlapped.load(Ordering::SeqCst), "{call:?}");
        backend.stop().await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn playback_goes_on_while_the_device_list_hangs() {
    let (backend, state, songs) = on_hung_devices();
    let user = ChangeOrigin::User;
    backend.load(1, songs, 0, 0, true, user).await;
    wait_buffered(&backend).await;
    let output = state.output(0);
    output.pump(800);
    let _block = Block::new(&state, &[Call::List]);
    let lister = backend.clone();
    let _list = tokio::task::spawn_blocking(move || lister.output_devices());
    state.until_hanging(Call::List).await;
    // Songs change and the position moves on the output that is open already.
    backend.seek_to(ItemKey::Song(1), 1000).await;
    wait_buffered(&backend).await;
    assert_samples(&output.pump(800)[80..], 0.1);
    assert_eq!(backend.position_ms(), 1100);
    backend.seek_to_item(ItemKey::Song(2), 0).await;
    wait_buffered(&backend).await;
    assert_samples(&output.pump(800)[80..], 0.2);
    // Nor does it run dry when the default device is due to be checked.
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        wait_buffered(&backend).await;
        assert_samples(&output.pump(800), 0.2);
    }
    assert_eq!(state.opened(), ["Speakers"]);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_present_output_plays_on_until_the_new_one_is_open() {
    for by_user in [true, false] {
        let (backend, state, songs) = on_hung_devices();
        backend.load(1, songs, 0, 0, true, ChangeOrigin::User).await;
        wait_buffered(&backend).await;
        let old = state.output(0);
        old.pump(800);
        let block = Block::new(&state, &[Call::Open]);
        if by_user {
            backend
                .select_output_device(Some("Headphones".into()))
                .await;
        } else {
            *state.default.lock().unwrap() = "Headphones".into();
        }
        state.until_hanging(Call::Open).await;
        for _ in 0..5 {
            // The stale update proves that the decoder goes on filling the buffer.
            for _ in 0..16 {
                let nothing = run(&[]);
                backend
                    .update_upcoming(u64::MAX, nothing, ItemKey::Song(0))
                    .await;
            }
            assert_samples(&old.pump(1600), 0.1);
        }
        assert!(old.is_started());
        assert_eq!(backend.position_ms(), 1100);
        drop(block);
        wait_buffered(&backend).await;
        assert_eq!(state.opened(), ["Speakers", "Headphones"]);
        // The new one goes on exactly there, and the old one is silent.
        assert_eq!(backend.position_ms(), 1100);
        let samples = state.output(1).pump(800);
        assert_samples(&samples[80..], 0.1);
        assert_samples(&old.pump(80), 0.0);
        assert_eq!(backend.position_ms(), 1200);
        assert!(!state.overlapped.load(Ordering::SeqCst));
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_system_that_opens_one_device_at_a_time_can_switch_too() {
    let (backend, state, songs) = on_hung_devices();
    state.exclusive.store(true, Ordering::SeqCst);
    let mut events = backend.subscribe();
    backend.load(1, songs, 0, 0, true, ChangeOrigin::User).await;
    wait_buffered(&backend).await;
    state.output(0).pump(800);
    backend
        .select_output_device(Some("Headphones".into()))
        .await;
    wait_buffered(&backend).await;
    assert_eq!(state.opened(), ["Speakers", "Headphones"]);
    assert_samples(&state.output(1).pump(800)[80..], 0.1);
    assert_eq!(backend.position_ms(), 200);
    let error = |e: &BackendEvent| matches!(e, BackendEvent::Error { .. });
    assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(|e| error(&e)));
    // A device that cannot be opened at all is still an error.
    state.refused.lock().unwrap().insert("Broken".into());
    backend.select_output_device(Some("Broken".into())).await;
    backend.output_settled().await;
    assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|e| error(&e)));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_device_pauses_and_the_song_goes_on_at_the_same_place() {
    let (backend, state, songs) = on_hung_devices();
    let mut events = backend.subscribe();
    let user = ChangeOrigin::User;
    backend.load(1, songs, 0, 0, true, user).await;
    wait_buffered(&backend).await;
    state.output(0).pump(800);
    state.outputs.lock().unwrap()[0]
        .2
        .store(true, Ordering::Release);
    tokio::time::timeout(Duration::from_secs(5), async {
        while state.opened().len() < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("another output must be opened");
    wait_buffered(&backend).await;
    let paused = std::iter::from_fn(|| events.try_recv().ok()).any(|e| {
        matches!(
            e,
            BackendEvent::PlayingChanged {
                is_playing: false,
                by_player: true,
                ..
            }
        )
    });
    assert!(paused);
    assert_samples(&state.output(1).pump(80), 0.0);
    backend.play(user).await;
    assert_samples(&state.output(1).pump(800)[80..], 0.1);
    assert_eq!(backend.position_ms(), 200);
}

/// The engine on the real local backend, playing `tracks` (uids from 1).
async fn engine_playing(
    tracks: Vec<ap_model::Track>,
    links: &[usize],
) -> (ap_playback::Engine, Arc<LocalBackend>, CaptureSink) {
    let (backend, sink, memory) = setup();
    let backend = Arc::new(backend);
    let engine = ap_playback::Engine::spawn(ap_playback::EngineDeps {
        backends: vec![backend.clone()],
        persistence: memory,
        gate: support::Gate::new(),
    });
    engine.await_restored().await;
    engine.set_volume(100, ChangeOrigin::User);
    let links = links.iter().copied().collect();
    engine.set_queue_linked(tracks, links, 0, ChangeOrigin::User, true);
    wait_audible(&sink).await;
    wait_buffered(&backend).await;
    (engine, backend, sink)
}
/// `levels` as songs of `frames` samples, by name.
fn songs_with_levels(levels: &[(&str, i16)], frames: usize) -> Vec<ap_model::Track> {
    levels
        .iter()
        .map(|(name, level)| {
            let mut track = track(name, SourceType::Plex);
            track.url = Some(file_url(&wav(frames, 8000, *level)));
            track
        })
        .collect()
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moving_to_another_copy_never_interrupts_the_song() {
    let songs = songs_with_levels(&[("p", 1638), ("a", 3277), ("x", 6554), ("y", 9830)], 8000);
    let [p, a, x, y] = <[_; 4]>::try_from(songs).unwrap();
    // From the end of a pair to a single copy, and between single ones.
    for links in [&[0][..], &[]] {
        let queue = vec![p.clone(), a.clone(), x.clone(), a.clone(), y.clone()];
        let (engine, backend, sink) = engine_playing(queue.clone(), links).await;
        // The first sample was heard already.
        let mut samples = vec![0.0];
        while samples.len() < 12_000 {
            wait_buffered(&backend).await;
            samples.extend(sink.pump(100));
        }
        let mut shown = engine.queue();
        shown.wait_for(|q| q.cursor == 1).await.unwrap();
        // The other device sends its own addresses and titles.
        let mut sent = queue;
        for track in &mut sent {
            track.title.push_str(" (other)");
        }
        let linked = links.iter().copied().collect();
        engine.set_queue_linked(sent, linked, 3, ChangeOrigin::Sync, false);
        shown.wait_for(|q| q.cursor == 3).await.unwrap();
        engine.flush().await;
        while samples.len() < 8000 + 8000 + 4000 {
            wait_buffered(&backend).await;
            samples.extend(sink.pump(100));
        }
        assert_samples(&samples[8000..15_999], 0.1);
        // Then the song after that copy plays.
        let next = samples[16_000..].iter().position(|s| *s != 0.0).unwrap();
        assert_samples(&samples[16_000 + next + 80..], 0.3);
        backend.stop().await;
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_after_a_break_before_a_pair_does_not_restart_anything() {
    let songs = [3277, 6554, 9830].map(|value| file_url(&wav(1200, 8000, value)));
    let songs = run(&[&songs[0], &songs[1], &songs[2], &songs[0]]);
    let dj = RunItem::Break {
        break_id: "dj".into(),
        path: file_url(&wav(400, 8000, 13107)),
    };
    let with_break = |uids: &[u64]| {
        let mut run = with_block(&songs, uids, Some((2, 3)));
        run.items.insert(1, dj.clone());
        run
    };
    // The output is in the break, or already in the pair, while the engine still names song 1.
    for (heard, rest) in [
        (1240, &[(360, 0.4), (1200, 0.2), (1200, 0.3)][..]),
        (1640, &[(1160, 0.2), (1200, 0.3)]),
    ] {
        let (backend, sink, _) = setup();
        let loaded = with_break(&[1, 2, 3]);
        backend
            .load(1, loaded, 0, 0, true, ChangeOrigin::User)
            .await;
        wait_buffered(&backend).await;
        sink.pump(heard);
        // Song 4 is added in front of the pair.
        let edited = with_block(&songs, &[1, 4, 2, 3], Some((2, 3)));
        backend.update_upcoming(1, edited, ItemKey::Song(1)).await;
        wait_buffered(&backend).await;
        let samples = sink.pump(rest.iter().map(|(frames, _)| frames).sum());
        let mut at = 0;
        for (frames, level) in rest {
            assert_samples(&samples[at..at + frames], *level);
            at += frames;
        }
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeating_a_song_does_not_repeat_the_next_one() {
    // While song 1 plays, song 2 is being decoded already.
    let songs = [(8000, 3277), (800, 6554), (8000, 9830)]
        .map(|(frames, value)| file_url(&wav(frames, 8000, value)));
    let songs = run(&[&songs[0], &songs[1], &songs[2]]);
    let (backend, sink, _) = setup();
    backend
        .load(
            1,
            with_block(&songs, &[1, 2, 3], Some((2, 3))),
            0,
            7000,
            true,
            ChangeOrigin::User,
        )
        .await;
    backend.output_settled().await;
    backend.set_repeat_one(Some(ItemKey::Song(1))).await;
    // Whichever song the decoder is at now, song 2 plays once.
    let mut samples = vec![];
    while samples.len() < 16_000 {
        wait_buffered(&backend).await;
        samples.extend(sink.pump(400));
    }
    let second = samples.iter().filter(|s| (**s - 0.2).abs() < 0.001).count();
    assert!(second <= 800, "song 2 played {second} samples");
    // A song of a pair never repeats alone.
    backend
        .load(
            2,
            with_block(&songs, &[2, 3], Some((2, 3))),
            0,
            0,
            true,
            ChangeOrigin::User,
        )
        .await;
    backend.set_repeat_one(Some(ItemKey::Song(2))).await;
    let mut samples = vec![];
    while samples.len() < 4000 {
        wait_buffered(&backend).await;
        samples.extend(sink.pump(400));
    }
    assert_samples(&samples[80..800], 0.2);
    assert_samples(&samples[800..], 0.3);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_song_details_restart_nothing() {
    let songs = [3277, 6554, 9830].map(|value| file_url(&wav(8000, 8000, value)));
    let songs = run(&[&songs[0], &songs[1], &songs[2]]);
    let (backend, sink, _) = setup();
    let mut events = backend.subscribe();
    let loaded = with_block(&songs, &[1, 2], None);
    backend
        .load(1, loaded, 0, 0, true, ChangeOrigin::User)
        .await;
    wait_buffered(&backend).await;
    let mut samples = sink.pump(3000);
    let mut edited = with_block(&songs, &[1, 2, 3], None);
    for item in &mut edited.items {
        if let RunItem::Song { track, .. } = item {
            track.title = "Renamed".into();
        }
    }
    backend.update_upcoming(1, edited, ItemKey::Song(1)).await;
    while samples.len() < 24_000 {
        wait_buffered(&backend).await;
        samples.extend(sink.pump(400));
    }
    for (i, level) in [0.1, 0.2, 0.3].into_iter().enumerate() {
        assert_samples(&samples[(i * 8000).max(80)..(i + 1) * 8000], level);
    }
    assert_eq!(started_songs(&until_run_end(&mut events).await), [1, 2, 3]);
}
/// Knows no address for songs without one, like the app without a connection.
struct Disconnected;
#[async_trait::async_trait]
impl ap_playback::StreamResolver for Disconnected {
    async fn resolve(
        &self,
        track: &ap_model::Track,
    ) -> Result<StreamRequest, ap_playback::ports::BoxError> {
        Ok(StreamRequest {
            url: track.url.as_deref().ok_or("No stream URL")?.parse()?,
            headers: reqwest::header::HeaderMap::default(),
            allow_invalid_certs: false,
            connection: String::new(),
        })
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn playback_waits_at_a_pair_of_a_disconnected_server() {
    let mut songs = songs_with_levels(&[("x", 3277), ("c", 6554)], 1600);
    for (at, id) in [(1, "p"), (2, "q")] {
        let mut track = track(id, SourceType::Jellyfin);
        track.url = None;
        songs.insert(at, track);
    }
    let sink = CaptureSink::new(8000, 1);
    let backend = LocalBackend::new(
        Arc::new(Disconnected),
        Arc::new(Memory::default()),
        cache(),
        Arc::new(sink.clone()),
    );
    let gate = support::Gate::new();
    *gate.disabled_source.lock().unwrap() = Some(SourceType::Jellyfin);
    *gate.disabled.lock().unwrap() = Some("Jellyfin".into());
    let backend = Arc::new(backend.unwrap());
    let engine = ap_playback::Engine::spawn(ap_playback::EngineDeps {
        backends: vec![backend.clone()],
        persistence: Arc::new(Memory::default()),
        gate,
    });
    engine.await_restored().await;
    engine.set_volume(100, ChangeOrigin::User);
    engine.set_queue_linked(songs, [1].into(), 0, ChangeOrigin::User, true);
    wait_audible(&sink).await;
    let mut player = engine.player();
    tokio::time::timeout(Duration::from_secs(5), async {
        while player.borrow_and_update().play_requested {
            wait_buffered(&backend).await;
            sink.pump(400);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("playback must pause");
    tokio::time::sleep(Duration::from_millis(50)).await;
    engine.flush().await;
    let queue = engine.queue().borrow().clone();
    assert_eq!(queue.current().unwrap().track.id, "p");
    let player = engine.player().borrow().clone();
    assert_eq!(player.error, None);
    assert_eq!(player.status, ap_model::PlaybackStateType::Paused);
    assert!(player.disabled_reason.unwrap().contains("Jellyfin"));
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_songs_of_another_server_are_not_played() {
    let servers = [3277, 6554].map(|value| Server::new(wav(1600, 8000, value), true));
    let (backend, sink, _) = setup();
    for (id, server, level) in [(1, &servers[0], 0.1), (2, &servers[1], 0.2)] {
        backend
            .load(id, run(&[&server.url]), 0, 0, true, ChangeOrigin::User)
            .await;
        wait_buffered(&backend).await;
        assert_samples(&sink.pump(1500)[80..], level);
    }
}

/// Asks the server at an address through the given connection.
struct Connected(&'static str, String);
#[async_trait::async_trait]
impl ap_playback::StreamResolver for Connected {
    async fn resolve(
        &self,
        _: &ap_model::Track,
    ) -> Result<StreamRequest, ap_playback::ports::BoxError> {
        Ok(StreamRequest {
            url: self.1.parse()?,
            headers: reqwest::header::HeaderMap::default(),
            allow_invalid_certs: false,
            connection: self.0.into(),
        })
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cached_songs_of_another_connection_to_one_origin_are_not_played() {
    // Two libraries behind one proxy, with the same song id. The song that follows is prefetched.
    let server = Server::new(wav(1600, 8000, 3277), true);
    let cache = cache();
    let mut seen = 0;
    for (connection, path, asks) in [
        ("one", "/one/7", true),
        ("two", "/two/7", true),
        ("one", "/one/7", false),
    ] {
        let sink = CaptureSink::new(8000, 1);
        let address = server.url.replace("/audio", path);
        let backend = LocalBackend::new(
            Arc::new(Connected(connection, address)),
            Arc::new(Memory::default()),
            cache.clone(),
            Arc::new(sink.clone()),
        )
        .unwrap();
        let songs = run(&["http://unused/0", "http://unused/1"]);
        backend.load(1, songs, 0, 0, true, ChangeOrigin::User).await;
        wait_buffered(&backend).await;
        assert_samples(&sink.pump(1500)[80..], 0.1);
        tokio::time::sleep(Duration::from_millis(200)).await;
        backend.stop().await;
        let requests = server.requests.lock().unwrap().clone();
        let new = &requests[seen..];
        assert_eq!(!new.is_empty(), asks, "{connection}: {new:?}");
        let there = |request: &String| request.starts_with(&format!("GET {path} "));
        assert!(new.iter().all(there), "{new:?}");
        seen = requests.len();
    }
}

/// The engine with two songs of 5 seconds on a sound system that can hang.
async fn engine_on_hung_devices(
    patience: Duration,
) -> (ap_playback::Engine, Arc<LocalBackend>, Arc<HungState>) {
    let (backend, state, _) = on_devices_with_patience(Some(patience));
    let engine = ap_playback::Engine::spawn(ap_playback::EngineDeps {
        backends: vec![backend.clone()],
        persistence: Arc::new(Memory::default()),
        gate: support::Gate::new(),
    });
    engine.await_restored().await;
    engine.set_volume(100, ChangeOrigin::User);
    (engine, backend, state)
}
async fn shows(engine: &ap_playback::Engine, status: ap_model::PlaybackStateType) {
    let mut player = engine.player();
    let shown = player.wait_for(|p| p.status == status);
    tokio::time::timeout(Duration::from_secs(5), shown)
        .await
        .unwrap_or_else(|_| panic!("{status:?} must be shown"))
        .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sound_system_that_never_answers_is_an_error() {
    use ap_model::PlaybackStateType::{Buffering, Error};
    let user = ChangeOrigin::User;
    for call in [Call::Open, Call::List, Call::Close] {
        let (engine, backend, state) = engine_on_hung_devices(Duration::from_millis(300)).await;
        let songs = songs_with_levels(&[("a", 3277), ("b", 6554)], 40_000);
        if call == Call::Close {
            engine.set_queue(songs.clone(), 0, user, true);
            engine.flush().await;
            wait_buffered(&backend).await;
        }
        let block = Block::new(&state, &[call]);
        match call {
            Call::List => {
                let lister = backend.clone();
                tokio::task::spawn_blocking(move || lister.output_devices());
                state.until_hanging(call).await;
            }
            Call::Close => backend.stop().await,
            _ => {}
        }
        engine.set_queue(songs, 0, user, true);
        // The user tries again, also with another song, while the call still hangs.
        for again in 0..3 {
            match again {
                0 => {}
                1 => engine.play(user),
                _ => engine.next(),
            }
            if again > 0 {
                shows(&engine, Buffering).await;
            }
            shows(&engine, Error).await;
            let player = engine.player().borrow().clone();
            assert!(!player.play_requested, "{call:?}");
            assert!(player.error.is_some_and(|e| !e.is_empty()), "{call:?}");
            let current = engine.queue().borrow().current().unwrap().track.id.clone();
            assert_eq!(current, if again < 2 { "a" } else { "b" }, "{call:?}");
        }
        // Once the call returns, playing works.
        drop(block);
        engine.play(user);
        engine.flush().await;
        wait_buffered(&backend).await;
        let last = state.opened().len() - 1;
        assert_samples(&state.output(last).pump(800)[80..], 0.2);
        // Outputs that came too late are closed.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(state.open.load(Ordering::SeqCst), 1, "{call:?}");
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_ne!(engine.player().borrow().status, Error, "{call:?}");
        assert!(!state.overlapped.load(Ordering::SeqCst), "{call:?}");
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_long_silence_while_playing_is_an_error() {
    let user = ChangeOrigin::User;
    let failed = |events: &mut tokio::sync::broadcast::Receiver<BackendEvent>| {
        std::iter::from_fn(|| events.try_recv().ok())
            .any(|e| matches!(e, BackendEvent::Error { .. }))
    };
    let patience = Duration::from_millis(1200);
    let long = patience + Duration::from_millis(300);
    // Paused, for as long as it takes. The time counts from Play, and pausing ends it.
    let (backend, state, songs) = on_devices_with_patience(Some(patience));
    let mut events = backend.subscribe();
    let block = Block::new(&state, &[Call::Open]);
    backend.load(1, songs.clone(), 0, 0, false, user).await;
    tokio::time::sleep(long).await;
    for _ in 0..3 {
        backend.play(user).await;
        tokio::time::sleep(patience / 2).await;
        backend.pause().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!failed(&mut events));
    // An answer in time.
    backend.play(user).await;
    tokio::time::sleep(patience / 3).await;
    drop(block);
    wait_buffered(&backend).await;
    let output = state.output(0);
    assert_samples(&output.pump(800)[80..], 0.1);
    // Another device hangs while the present one plays on.
    let block = Block::new(&state, &[Call::Open]);
    backend
        .select_output_device(Some("Headphones".into()))
        .await;
    state.until_hanging(Call::Open).await;
    tokio::time::sleep(long).await;
    assert_samples(&output.pump(800), 0.1);
    assert!(!failed(&mut events));
    // Seeking does not start the time anew.
    drop(block);
    wait_buffered(&backend).await;
    let block = Block::new(&state, &[Call::Open]);
    backend.load(2, songs, 0, 0, true, user).await;
    let started = std::time::Instant::now();
    while !failed(&mut events) {
        assert!(started.elapsed() < 2 * long, "seeking hides the hang");
        backend.seek_to(ItemKey::Song(1), 1000).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(started.elapsed() >= patience);
    drop(block);
}
/// The app ends its async runtime and then the process; nothing may wait for the hanging call.
#[test]
fn a_hanging_sound_system_does_not_keep_the_app_from_quitting() {
    for call in [Call::Open, Call::List, Call::Close] {
        for wait_for_error in [false, true] {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let (engine, block) = runtime.block_on(async {
                let patience = Duration::from_millis(if wait_for_error { 50 } else { 15_000 });
                let (engine, backend, state) = engine_on_hung_devices(patience).await;
                let songs = songs_with_levels(&[("a", 3277)], 8000);
                let user = ChangeOrigin::User;
                if call == Call::Close {
                    engine.set_queue(songs.clone(), 0, user, true);
                    engine.flush().await;
                    wait_buffered(&backend).await;
                }
                let block = Block::new(&state, &[call]);
                match call {
                    // The app lists on a thread of its own, too.
                    Call::List => {
                        std::thread::spawn(move || backend.output_devices());
                        // The output waits behind the list only if the list is first.
                        state.until_hanging(call).await;
                    }
                    Call::Close => backend.stop().await,
                    _ => {}
                }
                engine.set_queue(songs, 0, user, true);
                state.until_hanging(call).await;
                if wait_for_error {
                    shows(&engine, ap_model::PlaybackStateType::Error).await;
                }
                (engine, block)
            });
            let started = std::time::Instant::now();
            runtime.block_on(async {
                engine.finish_listening();
                engine.flush().await;
            });
            drop(engine);
            drop(runtime);
            let took = started.elapsed();
            assert!(took < Duration::from_secs(1), "{call:?}: {took:?}");
            drop(block);
        }
    }
}
