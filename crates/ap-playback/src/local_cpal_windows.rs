//! CPAL 0.16 caches its WASAPI enumerator globally, but its COM apartment is
//! thread-local. Keep every native call and stream on one process-lifetime thread:
//! short-lived decoder/UI threads must never invalidate that cached enumerator.
use super::{AudioSink, LocalError, NativeCpalSink, Opened, OutputFormat, Render, SinkStream};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, atomic::AtomicBool, mpsc};

type Reply<T> = mpsc::SyncSender<T>;
enum Command {
    Devices(Reply<Result<Vec<String>, LocalError>>),
    Default(Reply<Option<String>>),
    Open(
        Option<String>,
        Render,
        Arc<AtomicBool>,
        Reply<Result<Opening, LocalError>>,
    ),
    Close(u64, Reply<()>),
}
/// What [`Opened`] says about a stream that stays on the owner thread.
struct Opening {
    id: u64,
    format: OutputFormat,
    default_name: Option<String>,
}

/// Uses `sink` on a thread of its own, one command after the other.
fn spawn_owner(sink: impl AudioSink) -> mpsc::Sender<Command> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("ap-wasapi".into())
        .spawn(move || {
            let mut streams = HashMap::new();
            let mut next_id = 0_u64;
            while let Ok(command) = rx.recv() {
                match command {
                    Command::Devices(reply) => {
                        let _ = reply.send(sink.devices());
                    }
                    Command::Default(reply) => {
                        let _ = reply.send(sink.default_device_name());
                    }
                    Command::Open(name, render, lost, reply) => {
                        let result = sink.open(name.as_deref(), render, lost).map(|opened| {
                            let id = next_id;
                            next_id += 1;
                            streams.insert(id, opened.stream);
                            Opening {
                                id,
                                format: opened.format,
                                default_name: opened.default_name,
                            }
                        });
                        if let Err(mpsc::SendError(Ok(opening))) = reply.send(result) {
                            streams.remove(&opening.id);
                        }
                    }
                    Command::Close(id, reply) => {
                        streams.remove(&id);
                        let _ = reply.send(());
                    }
                }
            }
        })
        .expect("could not start WASAPI owner");
    tx
}

/// Fails when the owner thread is gone.
fn request<T>(
    owner: &mpsc::Sender<Command>,
    command: impl FnOnce(Reply<T>) -> Command,
) -> Result<T, LocalError> {
    let gone = || LocalError::Output("The Windows audio thread has stopped".into());
    let (tx, rx) = mpsc::sync_channel(1);
    owner.send(command(tx)).map_err(|_| gone())?;
    rx.recv().map_err(|_| gone())
}

pub struct CpalSink {
    owner: mpsc::Sender<Command>,
}
impl Default for CpalSink {
    /// Every sink uses the one owner thread of the process.
    fn default() -> Self {
        static OWNER: LazyLock<mpsc::Sender<Command>> =
            LazyLock::new(|| spawn_owner(NativeCpalSink));
        Self {
            owner: OWNER.clone(),
        }
    }
}
struct Stream(u64, mpsc::Sender<Command>);
impl SinkStream for Stream {}
impl Drop for Stream {
    fn drop(&mut self) {
        // Nothing is left to close when the owner is gone.
        let _ = request(&self.1, |reply| Command::Close(self.0, reply));
    }
}
impl AudioSink for CpalSink {
    fn devices(&self) -> Result<Vec<String>, LocalError> {
        request(&self.owner, Command::Devices)?
    }
    fn default_device_name(&self) -> Option<String> {
        request(&self.owner, Command::Default).ok().flatten()
    }
    fn open(
        &self,
        name: Option<&str>,
        render: Render,
        lost: Arc<AtomicBool>,
    ) -> Result<Opened, LocalError> {
        let opening = request(&self.owner, |reply| {
            Command::Open(name.map(str::to_owned), render, lost, reply)
        })??;
        Ok(Opened {
            stream: Box::new(Stream(opening.id, self.owner.clone())),
            format: opening.format,
            default_name: opening.default_name,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, atomic::Ordering};
    use std::thread::ThreadId;

    /// Notes the threads that use it, and whether two did so at once.
    #[derive(Clone, Default)]
    struct Recorder {
        threads: Arc<Mutex<Vec<ThreadId>>>,
        busy: Arc<AtomicBool>,
    }
    impl Recorder {
        fn used(&self) {
            assert!(!self.busy.swap(true, Ordering::SeqCst), "overlapping use");
            self.threads
                .lock()
                .unwrap()
                .push(std::thread::current().id());
            self.busy.store(false, Ordering::SeqCst);
        }
    }
    struct Unused;
    impl SinkStream for Unused {}
    impl AudioSink for Recorder {
        fn devices(&self) -> Result<Vec<String>, LocalError> {
            self.used();
            Ok(vec![])
        }
        fn open(
            &self,
            _: Option<&str>,
            _: Render,
            _: Arc<AtomicBool>,
        ) -> Result<Opened, LocalError> {
            self.used();
            Ok(Opened {
                stream: Box::new(Unused),
                format: OutputFormat {
                    sample_rate: 44_100,
                    channels: 1,
                },
                default_name: Some("Speakers".into()),
            })
        }
        fn default_device_name(&self) -> Option<String> {
            self.used();
            None
        }
    }

    #[test]
    fn enumeration_stays_on_one_thread_whatever_threads_ask() {
        // CPAL's process-global enumerator used to dangle once the thread that made it had exited.
        let native = Recorder::default();
        let owner = spawn_owner(native.clone());
        let sink = Arc::new(CpalSink { owner });
        for _ in 0..3 {
            let sink = sink.clone();
            std::thread::spawn(move || {
                let _ = sink.devices();
                let _ = sink.default_device_name();
            })
            .join()
            .unwrap();
        }
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let sink = sink.clone();
                std::thread::spawn(move || {
                    let _ = sink.devices();
                    let opened = sink.open(None, Box::new(|_| {}), Arc::default());
                    let opened = opened.unwrap();
                    assert_eq!(opened.format.sample_rate, 44_100);
                    assert_eq!(opened.default_name.as_deref(), Some("Speakers"));
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let threads = native.threads.lock().unwrap();
        assert_eq!(threads.len(), 14);
        assert!(threads.iter().all(|thread| *thread == threads[0]));
        assert_ne!(threads[0], std::thread::current().id());
    }

    /// Dies on the first request, as an owner would whose driver panics.
    struct Broken;
    impl AudioSink for Broken {
        fn devices(&self) -> Result<Vec<String>, LocalError> {
            panic!("driver fault")
        }
        fn open(
            &self,
            _: Option<&str>,
            _: Render,
            _: Arc<AtomicBool>,
        ) -> Result<Opened, LocalError> {
            Ok(Opened {
                stream: Box::new(Unused),
                format: OutputFormat {
                    sample_rate: 1,
                    channels: 1,
                },
                default_name: None,
            })
        }
    }
    #[test]
    fn a_dead_owner_is_an_error_and_never_a_panic() {
        let sink = CpalSink {
            owner: spawn_owner(Broken),
        };
        let open = || sink.open(None, Box::new(|_| {}), Arc::default());
        let opened = open().unwrap();
        assert!(sink.devices().is_err());
        assert!(sink.default_device_name().is_none());
        assert!(open().is_err());
        drop(opened);
    }
}
