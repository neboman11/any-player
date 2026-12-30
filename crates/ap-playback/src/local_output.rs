//! Output streams. Every call into the sound system runs on one thread, one after the other,
//! because native audio plugins are not safe to use at the same time and can take seconds. The
//! decoder only sends requests and looks for replies, so it never waits for a device.
use super::{AudioSink, LocalError, OutputFormat, Render, Shared, SinkStream};
use rtrb::{Consumer, Producer, RingBuffer};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

/// Replaced runs that can wait to be freed.
const USED_RUNS: usize = 8;

enum Request {
    List(mpsc::Sender<Result<Vec<String>, LocalError>>),
    Default,
    Open {
        id: u64,
        device: Option<String>,
        shared: Arc<Shared>,
        /// For closing it again.
        requests: mpsc::Sender<Request>,
    },
    Close(u64),
}
pub(super) enum Reply {
    /// The name of the default device.
    Default(Option<String>),
    /// The output that was asked for with this number.
    Opened(u64, Result<Output, LocalError>),
}

/// An open stream, which plays one run after the other. The stream itself stays on the device
/// thread until this is dropped.
pub(super) struct Output {
    pub format: OutputFormat,
    /// The device that was opened as the default one, by name.
    pub name: Option<String>,
    /// The device is gone.
    pub lost: Arc<AtomicBool>,
    enabled: Arc<AtomicBool>,
    in_callback: Arc<AtomicBool>,
    /// The run that the callback takes over next.
    next: Arc<Mutex<Option<Render>>>,
    /// Runs that it has replaced, to be freed here instead of in the callback.
    used: Consumer<Render>,
    _close: CloseOnDrop,
}
struct CloseOnDrop(u64, mpsc::Sender<Request>);
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        let _ = self.1.send(Request::Close(self.0));
    }
}
impl Output {
    /// Plays `run` once playback goes on. No callback may be running: see [`Self::is_idle`].
    pub fn play(&mut self, run: Render) {
        self.free_used();
        *self.next.lock().unwrap_or_else(PoisonError::into_inner) = Some(run);
    }
    pub fn free_used(&mut self) {
        while self.used.pop().is_ok() {}
    }
    /// Waits until no callback is running; false when one is stuck. The caller has made sure that
    /// the next one plays nothing.
    pub fn is_idle(&self) -> bool {
        // A callback takes far less than this; the limit is for one that died with its device.
        let limit = Instant::now() + Duration::from_millis(100);
        while self.in_callback.load(Ordering::SeqCst) {
            if Instant::now() > limit {
                return false;
            }
            std::thread::yield_now();
        }
        true
    }
    /// Closes the output for good: no callback that starts after this takes anything from a run,
    /// whatever plays elsewhere. Returns a flag when one is still running, which can read the run
    /// until the flag is false.
    pub fn retire(self) -> Option<Arc<AtomicBool>> {
        // Before waiting: a callback publishes that it runs before it looks at `enabled`, so either
        // it finds this or it is waited for.
        self.enabled.store(false, Ordering::SeqCst);
        (!self.is_idle()).then(|| self.in_callback.clone())
    }
}

/// The callback of a stream, which plays the latest run it was given.
fn callback(
    shared: Arc<Shared>,
    enabled: Arc<AtomicBool>,
    in_callback: Arc<AtomicBool>,
    next: Arc<Mutex<Option<Render>>>,
    mut used: Producer<Render>,
) -> Render {
    let mut current: Option<Render> = None;
    Box::new(move |output: &mut [f32]| {
        in_callback.store(true, Ordering::SeqCst);
        output.fill(0.0);
        // Before looking for a new run: it was handed over before playback went on.
        let enabled = enabled.load(Ordering::SeqCst);
        #[cfg(test)]
        tests::interrupt();
        if enabled && shared.playing.load(Ordering::SeqCst) {
            // The lock is free: runs are only handed over while nothing plays.
            if !used.is_full()
                && let Ok(mut next) = next.try_lock()
                && let Some(next) = next.take()
                && let Some(old) = current.replace(next)
            {
                let _ = used.push(old);
            }
            if let Some(run) = &mut current {
                run(output);
            }
        }
        in_callback.store(false, Ordering::SeqCst);
    })
}

#[derive(Clone)]
pub(super) struct Devices(mpsc::Sender<Request>);
impl Devices {
    /// The thread ends once this and every output are dropped. Nobody waits for that.
    pub fn spawn(sink: Arc<dyn AudioSink>) -> std::io::Result<(Self, mpsc::Receiver<Reply>)> {
        let (requests, rx) = mpsc::channel();
        let (replies, reply_rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("ap-audio-device".into())
            .spawn(move || serve(&*sink, &rx, &replies))?;
        Ok((Self(requests), reply_rx))
    }
    /// Lists the output devices; waits for the device thread.
    pub fn list(&self) -> Result<Vec<String>, LocalError> {
        let (reply, list) = mpsc::channel();
        let _ = self.0.send(Request::List(reply));
        list.recv()
            .unwrap_or_else(|_| Err(LocalError::Output("The output does not respond".into())))
    }
    pub fn check_default(&self) {
        let _ = self.0.send(Request::Default);
    }
    pub fn open(&self, id: u64, device: Option<String>, shared: Arc<Shared>) {
        let requests = self.0.clone();
        let _ = self.0.send(Request::Open {
            id,
            device,
            shared,
            requests,
        });
    }
}

fn serve(sink: &dyn AudioSink, rx: &mpsc::Receiver<Request>, replies: &mpsc::Sender<Reply>) {
    // Each with the flag that its callback is running.
    let mut streams: HashMap<u64, (Box<dyn SinkStream>, Arc<AtomicBool>)> = HashMap::new();
    while let Ok(request) = rx.recv() {
        // Other sinks of the process use the same sound system.
        let access = sink.device_access().lock();
        let _access = access.unwrap_or_else(PoisonError::into_inner);
        match request {
            Request::List(reply) => {
                let _ = reply.send(sink.devices());
            }
            Request::Default => {
                let _ = replies.send(Reply::Default(sink.default_device_name()));
            }
            Request::Open {
                id,
                device,
                shared,
                requests,
            } => {
                let opened = open(sink, id, device.as_deref(), shared, requests);
                let opened = opened.map(|(stream, output)| {
                    streams.insert(id, (stream, output.in_callback.clone()));
                    output
                });
                // Without a receiver the output is dropped, which closes the stream again.
                let _ = replies.send(Reply::Opened(id, opened));
            }
            Request::Close(id) => {
                if let Some((stream, in_callback)) = streams.remove(&id) {
                    drop(stream);
                    // A callback that died with its device never says so.
                    in_callback.store(false, Ordering::SeqCst);
                }
            }
        }
    }
    let access = sink.device_access().lock();
    let _access = access.unwrap_or_else(PoisonError::into_inner);
    streams.clear();
}

fn open(
    sink: &dyn AudioSink,
    id: u64,
    device: Option<&str>,
    shared: Arc<Shared>,
    requests: mpsc::Sender<Request>,
) -> Result<(Box<dyn SinkStream>, Output), LocalError> {
    let lost = Arc::new(AtomicBool::new(false));
    let enabled = Arc::new(AtomicBool::new(true));
    let in_callback = Arc::new(AtomicBool::new(false));
    let next = Arc::new(Mutex::new(None));
    let (used, used_runs) = RingBuffer::new(USED_RUNS);
    let render = callback(
        shared,
        enabled.clone(),
        in_callback.clone(),
        next.clone(),
        used,
    );
    let opened = sink.open(device, render, lost.clone())?;
    Ok((
        opened.stream,
        Output {
            format: opened.format,
            name: opened.default_name,
            lost,
            enabled,
            in_callback,
            next,
            used: used_runs,
            _close: CloseOnDrop(id, requests),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::super::{CaptureSink, LocalBackend, Opened, http::AudioCache};
    use super::*;
    use crate::backend::{Backend, BackendRun, ItemKey, RunItem};
    use crate::ports::{
        BoxError, PlaybackPersistence, PlayerSettings, StreamRequest, StreamResolver,
    };
    use crate::state::ChangeOrigin;
    use ap_model::{BackendKind, QueueState, Track};
    use std::cell::RefCell;

    type Pause = (mpsc::Sender<()>, mpsc::Receiver<()>);
    thread_local! {
        /// Stops the next callback on this thread after it has found its output enabled. It says so
        /// and goes on when it is told to.
        static PAUSE: RefCell<Option<Pause>> = const { RefCell::new(None) };
    }
    pub(super) fn interrupt() {
        if let Some((entered, resume)) = PAUSE.take() {
            entered.send(()).unwrap();
            resume.recv().unwrap();
        }
    }

    /// Every opened device has an output of its own.
    #[derive(Clone)]
    struct Outputs(Arc<Mutex<Vec<CaptureSink>>>, Arc<Mutex<()>>, Duration);
    impl Outputs {
        fn get(&self, index: usize) -> Option<CaptureSink> {
            self.0.lock().unwrap().get(index).cloned()
        }
    }
    impl AudioSink for Outputs {
        fn devices(&self) -> Result<Vec<String>, LocalError> {
            Ok(vec![])
        }
        fn open(
            &self,
            device: Option<&str>,
            render: Render,
            lost: Arc<AtomicBool>,
        ) -> Result<Opened, LocalError> {
            let sink = CaptureSink::new(8000, 1);
            let opened = sink.open(device, render, lost);
            self.0.lock().unwrap().push(sink);
            opened
        }
        fn device_access(&self) -> &Mutex<()> {
            &self.1
        }
        fn patience(&self) -> Duration {
            self.2
        }
    }
    struct Nothing;
    #[async_trait::async_trait]
    impl PlaybackPersistence for Nothing {
        async fn load_queue(&self) -> Result<QueueState, BoxError> {
            Ok(QueueState::default())
        }
        async fn save_queue_content(&self, _: &QueueState) -> Result<(), BoxError> {
            Ok(())
        }
        async fn save_cursor(&self, _: Option<u64>, _: u64) -> Result<(), BoxError> {
            Ok(())
        }
        async fn load_settings(&self) -> Result<PlayerSettings, BoxError> {
            Ok(PlayerSettings::default())
        }
        async fn save_settings(&self, _: &PlayerSettings) -> Result<(), BoxError> {
            Ok(())
        }
        async fn track_gain(&self, _: &str) -> Option<f32> {
            Some(1.0)
        }
        async fn put_track_gain(&self, _: &str, _: f32) {}
    }
    #[async_trait::async_trait]
    impl StreamResolver for Nothing {
        async fn resolve(&self, _: &Track) -> Result<StreamRequest, BoxError> {
            Err("not used".into())
        }
    }
    async fn within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
        let started = Instant::now();
        while !done() {
            if started.elapsed() > limit {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        true
    }
    /// Whether the loudest sample is the one of the test song.
    fn sounds(samples: &[f32]) -> bool {
        samples.iter().any(|s| *s > 0.05)
    }

    /// A break that lasts 10 s plays on an output whose callback was interrupted right after it had
    /// found itself enabled. The backend has moved to another output meanwhile.
    struct Interrupted {
        dir: std::path::PathBuf,
        key: ItemKey,
        outputs: Outputs,
        backend: LocalBackend,
        old: CaptureSink,
        resume: mpsc::Sender<()>,
        callback: std::thread::JoinHandle<Vec<f32>>,
    }
    async fn interrupted(name: &str, patience: Duration) -> Interrupted {
        let dir = std::env::temp_dir().join(format!("ap-output-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("song.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 8000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut song = hound::WavWriter::create(&path, spec).unwrap();
        (0..80_000).for_each(|_| song.write_sample(6554_i16).unwrap());
        song.finalize().unwrap();
        // A break is a file that needs no server.
        let key = ItemKey::Break("dj".into());
        let run = BackendRun {
            kind: BackendKind::Local,
            items: vec![RunItem::Break {
                break_id: "dj".into(),
                path: path.to_string_lossy().into_owned(),
            }],
        };
        let outputs = Outputs(Arc::default(), Arc::default(), patience);
        let nothing = Arc::new(Nothing);
        let cache = AudioCache::new(dir.join("cache")).unwrap();
        let sink = Arc::new(outputs.clone());
        let backend = LocalBackend::new(nothing.clone(), nothing, cache, sink).unwrap();
        let user = ChangeOrigin::User;
        backend.load(1, run, 0, 0, true, user).await;
        assert!(within(Duration::from_secs(5), || outputs.get(0).is_some()).await);
        let old = outputs.get(0).unwrap();
        assert!(within(Duration::from_secs(5), || sounds(&old.pump(80))).await);

        let (entered, has_entered) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let device = old.clone();
        let callback = std::thread::spawn(move || {
            PAUSE.set(Some((entered, resumed)));
            device.pump(800)
        });
        has_entered.recv().unwrap();
        backend.select_output_device(Some("new".into())).await;
        assert!(within(Duration::from_secs(5), || outputs.get(1).is_some()).await);
        Interrupted {
            dir,
            key,
            outputs,
            backend,
            old,
            resume,
            callback,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_retired_output_never_reads_beside_the_new_one() {
        let Interrupted {
            dir,
            key,
            outputs,
            backend,
            old,
            resume,
            callback,
        } = interrupted("test", Duration::from_secs(15)).await;
        let user = ChangeOrigin::User;
        let new = outputs.get(1).unwrap();
        // Commands work meanwhile.
        backend.pause().await;
        backend.seek_to(key.clone(), 2000).await;
        backend.play(user).await;
        backend.seek_to(key, 3000).await;
        let early = within(Duration::from_millis(500), || sounds(&new.pump(80))).await;
        let before = backend.position_ms();
        resume.send(()).unwrap();
        assert!(!sounds(&callback.join().unwrap()), "the old output played");
        assert!(!early, "the new one played beside it");
        assert_eq!((before, backend.position_ms()), (3000, 3000));
        // Now it is its turn.
        assert!(within(Duration::from_secs(5), || sounds(&new.pump(80))).await);
        assert!(!sounds(&old.pump(80)));
        backend.stop().await;
        drop(backend);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_callback_that_never_returns_is_an_error() {
        use crate::backend::BackendEvent;
        let i = interrupted("hang", Duration::from_millis(300)).await;
        let new = i.outputs.get(1).unwrap();
        let mut events = i.backend.subscribe();
        let mut failed = || {
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|e| matches!(e, BackendEvent::Error { .. }))
        };
        assert!(within(Duration::from_secs(5), &mut failed).await);
        assert!(!sounds(&new.pump(80)));
        // The user tries again: first in vain, then after it has returned.
        i.backend.seek_to(i.key.clone(), 2000).await;
        i.backend.play(ChangeOrigin::User).await;
        assert!(within(Duration::from_secs(5), &mut failed).await);
        i.backend.seek_to(i.key, 2000).await;
        i.backend.play(ChangeOrigin::User).await;
        i.resume.send(()).unwrap();
        assert!(!sounds(&i.callback.join().unwrap()));
        let last = || i.outputs.0.lock().unwrap().last().cloned().unwrap();
        assert!(within(Duration::from_secs(5), || sounds(&last().pump(80))).await);
        assert!(!failed());
        i.backend.stop().await;
        drop(i.backend);
        let _ = std::fs::remove_dir_all(i.dir);
    }
}
