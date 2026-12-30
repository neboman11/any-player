//! The audio callback must not free memory. This needs an allocator of its own, so it is a test
//! binary of its own.
#![expect(unsafe_code, reason = "a counting allocator is unsafe to write")]
mod support;
use ap_model::{BackendKind, SourceType};
use ap_playback::local::http::AudioCache;
use ap_playback::local::{LocalError, Opened, OutputFormat, Render, SinkStream};
use ap_playback::{AudioSink, Backend, BackendRun, ChangeOrigin, ItemKey, LocalBackend, RunItem};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use support::{Memory, Resolver, track};

struct Counting;
static FREED: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static IN_CALLBACK: Cell<bool> = const { Cell::new(false) };
}
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, memory: *mut u8, layout: Layout) {
        if IN_CALLBACK.try_with(Cell::get).unwrap_or(false) {
            FREED.fetch_add(1, Ordering::SeqCst);
        }
        unsafe { System.dealloc(memory, layout) }
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[derive(Clone, Default)]
struct Callback(Arc<Mutex<Option<Render>>>);
struct Stream;
impl SinkStream for Stream {}
impl Callback {
    fn play(&self, output: &mut [f32]) {
        let mut render = self.0.lock().unwrap();
        let render = render.as_mut().unwrap();
        IN_CALLBACK.set(true);
        render(output);
        IN_CALLBACK.set(false);
    }
}
impl AudioSink for Callback {
    fn devices(&self) -> Result<Vec<String>, LocalError> {
        Ok(vec![])
    }
    fn open(
        &self,
        _: Option<&str>,
        render: Render,
        _: Arc<AtomicBool>,
    ) -> Result<Opened, LocalError> {
        *self.0.lock().unwrap() = Some(render);
        Ok(Opened {
            stream: Box::new(Stream),
            format: OutputFormat {
                sample_rate: 8000,
                channels: 1,
            },
            default_name: None,
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cutting_a_run_frees_nothing_in_the_audio_callback() {
    let directory = std::env::temp_dir().join(format!("ap-realtime-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("song.wav");
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: 8000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&path, spec).unwrap();
    for _ in 0..800 {
        writer.write_sample(3277_i16).unwrap();
    }
    writer.finalize().unwrap();
    let song = |uid: u64| {
        let mut track = track(&format!("song{uid}"), SourceType::Plex);
        track.url = Some(reqwest::Url::from_file_path(&path).unwrap().into());
        RunItem::Song {
            uid,
            track,
            block_end_uid: Some(2),
        }
    };
    let dj = RunItem::Break {
        break_id: "dj".into(),
        path: path.to_str().unwrap().into(),
    };
    let run = |items: Vec<RunItem>| BackendRun {
        kind: BackendKind::Local,
        items,
    };
    let output = Callback::default();
    let backend = LocalBackend::new(
        Arc::new(Resolver),
        Arc::new(Memory::default()),
        AudioCache::new(directory.join("cache")).unwrap(),
        Arc::new(output.clone()),
    )
    .unwrap();
    // Everything up to the DJ break is decoded ahead, then the run is cut before the break, whose
    // start message owns its id.
    let loaded = run(vec![song(1), song(2), dj]);
    backend
        .load(1, loaded, 0, 0, true, ChangeOrigin::User)
        .await;
    backend.output_settled().await;
    for _ in 0..16 {
        let nothing = run(vec![]);
        backend
            .update_upcoming(u64::MAX, nothing, ItemKey::Song(0))
            .await;
    }
    let edited = run(vec![song(1), song(2)]);
    backend.update_upcoming(1, edited, ItemKey::Song(1)).await;
    let mut samples = vec![0.0; 2000];
    output.play(&mut samples);
    assert!(samples[1500] > 0.0, "both songs must play");
    assert!(samples[1700] == 0.0, "the run must end before the break");
    assert_eq!(FREED.load(Ordering::SeqCst), 0);
    backend.stop().await;
    std::fs::remove_dir_all(directory).unwrap();
}
