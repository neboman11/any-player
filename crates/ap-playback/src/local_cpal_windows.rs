//! CPAL 0.16 caches its WASAPI enumerator globally, but its COM apartment is
//! thread-local. Keep every native call and stream on one process-lifetime thread:
//! short-lived decoder/UI threads must never invalidate that cached enumerator.
use super::{AudioSink, LocalError, NativeCpalSink, OutputFormat, Render, SinkStream};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, atomic::AtomicBool, mpsc};

type Reply<T> = mpsc::SyncSender<T>;
enum Command {
    Devices(Reply<Result<Vec<String>, LocalError>>),
    Default(Reply<Option<String>>),
    Format(Option<String>, Reply<Result<OutputFormat, LocalError>>),
    Start(
        Option<String>,
        Render,
        Arc<AtomicBool>,
        Reply<Result<u64, LocalError>>,
    ),
    Stop(u64, Reply<()>),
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
                    Command::Format(name, reply) => {
                        let _ = reply.send(sink.format(name.as_deref()));
                    }
                    Command::Start(name, render, lost, reply) => {
                        let result = sink.start(name.as_deref(), render, lost).map(|stream| {
                            let id = next_id;
                            next_id += 1;
                            streams.insert(id, stream);
                            id
                        });
                        if let Err(mpsc::SendError(Ok(id))) = reply.send(result) {
                            streams.remove(&id);
                        }
                    }
                    Command::Stop(id, reply) => {
                        streams.remove(&id);
                        let _ = reply.send(());
                    }
                }
            }
        })
        .expect("could not start WASAPI owner");
    tx
}

fn request<T>(owner: &mpsc::Sender<Command>, command: impl FnOnce(Reply<T>) -> Command) -> T {
    let (tx, rx) = mpsc::sync_channel(1);
    owner.send(command(tx)).expect("WASAPI owner stopped");
    rx.recv().expect("WASAPI owner dropped response")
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
        request(&self.1, |reply| Command::Stop(self.0, reply));
    }
}
impl AudioSink for CpalSink {
    fn devices(&self) -> Result<Vec<String>, LocalError> {
        request(&self.owner, Command::Devices)
    }
    fn default_device_name(&self) -> Option<String> {
        request(&self.owner, Command::Default)
    }
    fn format(&self, name: Option<&str>) -> Result<OutputFormat, LocalError> {
        request(&self.owner, |reply| {
            Command::Format(name.map(str::to_owned), reply)
        })
    }
    fn start(
        &self,
        name: Option<&str>,
        render: Render,
        lost: Arc<AtomicBool>,
    ) -> Result<Box<dyn SinkStream>, LocalError> {
        request(&self.owner, |reply| {
            Command::Start(name.map(str::to_owned), render, lost, reply)
        })
        .map(|id| Box::new(Stream(id, self.owner.clone())) as Box<dyn SinkStream>)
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
        fn format(&self, _: Option<&str>) -> Result<OutputFormat, LocalError> {
            self.used();
            Err(LocalError::Output("none".into()))
        }
        fn start(
            &self,
            _: Option<&str>,
            _: Render,
            _: Arc<AtomicBool>,
        ) -> Result<Box<dyn SinkStream>, LocalError> {
            self.used();
            Ok(Box::new(Unused))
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
                    let _ = sink.format(None);
                    drop(sink.start(None, Box::new(|_| {}), Arc::default()));
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let threads = native.threads.lock().unwrap();
        assert_eq!(threads.len(), 18);
        assert!(threads.iter().all(|thread| *thread == threads[0]));
        assert_ne!(threads[0], std::thread::current().id());
    }
}
