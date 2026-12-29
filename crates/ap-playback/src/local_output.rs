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
    /// Nothing more is taken from the runs of this output, whatever plays elsewhere.
    pub fn disable(&self) {
        self.enabled.store(false, Ordering::SeqCst);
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
        if enabled.load(Ordering::SeqCst) && shared.playing.load(Ordering::SeqCst) {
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
    let mut streams: HashMap<u64, Box<dyn SinkStream>> = HashMap::new();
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
                    streams.insert(id, stream);
                    output
                });
                // Without a receiver the output is dropped, which closes the stream again.
                let _ = replies.send(Reply::Opened(id, opened));
            }
            Request::Close(id) => drop(streams.remove(&id)),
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
