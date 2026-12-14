use crate::commands::job::{self, JobConfig, JobEvent, JobOutcome};
use crate::ffmpeg::encoder::{Codec, EncoderChoice};
use crate::planner::compression::{self, SizeTarget};
use crate::probe::ffprobe::{self, Probe};
use crate::ui::prompts::{duration, human_size};
use eframe::egui;
use std::{
    collections::{HashSet, VecDeque},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread,
    time::Duration,
};

#[cfg(target_os = "android")]
mod android;

const ACCENT: egui::Color32 = egui::Color32::from_rgb(96, 165, 250);
const MUTED: egui::Color32 = egui::Color32::from_rgb(148, 163, 184);
const SUCCESS: egui::Color32 = egui::Color32::from_rgb(74, 222, 128);
const WARNING: egui::Color32 = egui::Color32::from_rgb(251, 191, 36);
const DANGER: egui::Color32 = egui::Color32::from_rgb(248, 113, 113);
const THUMBNAIL_COUNT: usize = 8;
const THUMBNAIL_SIZE: (u32, u32) = (96, 54);
#[cfg(target_os = "android")]
const SEEKBAR_HEIGHT: f32 = 72.0;
#[cfg(not(target_os = "android"))]
const SEEKBAR_HEIGHT: f32 = 56.0;

#[cfg(not(target_os = "android"))]
pub fn run(inputs: Vec<PathBuf>, size: Option<String>, start: bool) -> anyhow::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1120.0, 760.0])
            .with_min_inner_size([860.0, 560.0]),
        ..Default::default()
    };
    eframe::run_native(
        "fp — Video compressor",
        options,
        Box::new(move |cc| Ok(Box::new(FpApp::new(cc, inputs, size, start)))),
    )
    .map_err(|error| anyhow::anyhow!("could not start the GUI: {error}"))
}

#[cfg(target_os = "android")]
pub fn run_android(app: winit::platform::android::activity::AndroidApp) {
    android::init(&app);
    let options = eframe::NativeOptions {
        android_app: Some(app),
        viewport: egui::ViewportBuilder::default().with_inner_size([420.0, 900.0]),
        ..Default::default()
    };
    if let Err(error) = eframe::run_native(
        "fp",
        options,
        Box::new(|cc| Ok(Box::new(FpApp::new(cc, Vec::new(), None, false)))),
    ) {
        eprintln!("could not start the GUI: {error}");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Downscale {
    Original,
    P2160,
    P1440,
    P1080,
    P720,
}

impl Downscale {
    const ALL: [Self; 5] = [
        Self::Original,
        Self::P2160,
        Self::P1440,
        Self::P1080,
        Self::P720,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::Original => "Original size",
            Self::P2160 => "2160p",
            Self::P1440 => "1440p",
            Self::P1080 => "1080p",
            Self::P720 => "720p",
        }
    }

    fn height(self) -> Option<u32> {
        match self {
            Self::Original => None,
            Self::P2160 => Some(2160),
            Self::P1440 => Some(1440),
            Self::P1080 => Some(1080),
            Self::P720 => Some(720),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Ready,
    Queued,
    Running,
    Paused,
    Done,
    Skipped,
    Error,
    Cancelled,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "Ready",
            Self::Queued => "Queued",
            Self::Running => "Encoding",
            Self::Paused => "Paused",
            Self::Done => "Done",
            Self::Skipped => "Skipped",
            Self::Error => "Error",
            Self::Cancelled => "Cancelled",
        }
    }

    fn color(self) -> egui::Color32 {
        match self {
            Self::Running => ACCENT,
            Self::Paused | Self::Skipped => WARNING,
            Self::Done => SUCCESS,
            Self::Error => DANGER,
            Self::Ready | Self::Queued | Self::Cancelled => MUTED,
        }
    }
}

struct QueueItem {
    id: u64,
    input: PathBuf,
    output: PathBuf,
    status: Status,
    progress: f32,
    fps: Option<f32>,
    remaining: Option<f64>,
    elapsed: f64,
    run_time: Option<std::time::Duration>,
    attempt: String,
    encoder: String,
    message: String,
    input_bytes: u64,
    output_bytes: Option<u64>,
    source_bytes: u64,
    codec: String,
    bitrate: Option<u64>,
    width: u32,
    height: u32,
    probe: Option<Probe>,
    target: String,
    downscale: Downscale,
    trim_start: f32,
    trim_end: f32,
    cancel: Option<Arc<AtomicBool>>,
    pause: Option<Arc<AtomicBool>>,
    pause_requested: bool,
}

impl QueueItem {
    fn new(input: PathBuf, id: u64) -> Self {
        let output = compression::output_path(&input);
        let source_bytes = fs::metadata(&input)
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        Self {
            id,
            input,
            output,
            status: Status::Ready,
            progress: 0.0,
            fps: None,
            remaining: None,
            elapsed: 0.0,
            run_time: None,
            attempt: String::new(),
            encoder: String::new(),
            message: String::new(),
            input_bytes: 0,
            output_bytes: None,
            source_bytes,
            codec: String::new(),
            bitrate: None,
            width: 0,
            height: 0,
            probe: None,
            target: String::new(),
            downscale: Downscale::Original,
            trim_start: 0.0,
            trim_end: 1.0,
            cancel: None,
            pause: None,
            pause_requested: false,
        }
    }

    fn apply_probe(&mut self, media: Probe) {
        self.codec = media
            .video()
            .and_then(|video| video.codec_name.clone())
            .unwrap_or_default();
        self.bitrate = media.bitrate(self.source_bytes);
        self.width = media.video().and_then(|video| video.width).unwrap_or(0);
        self.height = media.video().and_then(|video| video.height).unwrap_or(0);
        self.probe = Some(media);
    }

    fn estimated_bitrate(&self, target: SizeTarget) -> Option<u64> {
        let probe = self.probe.as_ref()?;
        let duration = probe.duration().ok()?;
        let trimmed = (self.trim_end - self.trim_start).clamp(0.0, 1.0) as f64 * duration;
        let duration = if trimmed > 0.0 { trimmed } else { duration };
        compression::plan_with_duration(probe, target.resolve(self.source_bytes), duration)
            .ok()
            .map(|plan| plan.estimated_video_bitrate)
    }
}

struct PreviewState {
    input: PathBuf,
    duration: f64,
    position: f32,
    box_size: (u32, u32),
    texture: Option<egui::TextureHandle>,
    error: Option<String>,
    generation: u64,
    loading: bool,
    thumbnails: Vec<egui::TextureHandle>,
    thumbnail_generation: u64,
    thumbnail_loading: bool,
    thumbnail_error: Option<String>,
    sample_generation: u64,
    sample_loading: bool,
    sample_seconds: u32,
    sample_clip: Option<PathBuf>,
    sample_error: Option<String>,
}

struct TrimState {
    item: u64,
    position: f32,
    box_size: (u32, u32),
    texture: Option<egui::TextureHandle>,
    generation: u64,
    loading: bool,
    thumbnails: Vec<egui::TextureHandle>,
    thumbnail_generation: u64,
    thumbnail_loading: bool,
    thumbnail_error: Option<String>,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct PreviewRequest {
    generation: u64,
    input: PathBuf,
    time: f64,
    box_size: (u32, u32),
}

struct PreviewResult {
    generation: u64,
    result: std::result::Result<egui::ColorImage, String>,
}

struct ThumbnailRequest {
    generation: u64,
    input: PathBuf,
    duration: f64,
    count: usize,
    tile: (u32, u32),
}

struct ThumbnailResult {
    generation: u64,
    result: std::result::Result<Vec<egui::ColorImage>, String>,
}

struct SampleRequest {
    generation: u64,
    input: PathBuf,
    start: f64,
    duration: f64,
    target_bytes: u64,
    codec: Codec,
    encoder: EncoderChoice,
    downscale: Option<u32>,
    source: (u32, u32),
    output: PathBuf,
}

struct SampleResult {
    generation: u64,
    clip: Option<PathBuf>,
    error: Option<String>,
}

struct JobSpec {
    id: u64,
    input: PathBuf,
    output: PathBuf,
    config: JobConfig,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
}

enum Message {
    Started(u64),
    Event(u64, JobEvent),
    Finished(u64, JobOutcome),
    Failed(u64, String),
    Cancelled(u64),
    Idle,
}

struct FpApp {
    queue: Vec<QueueItem>,
    next_id: u64,
    pending: VecDeque<JobSpec>,
    current: Option<u64>,
    worker_idle: bool,
    job_tx: Sender<JobSpec>,
    rx: Receiver<Message>,
    target: String,
    bitrate: f32,
    codec: Codec,
    encoder: EncoderChoice,
    downscale: Downscale,
    output_dir: String,
    force: bool,
    error: String,
    preview: Option<PreviewState>,
    preview_generation: u64,
    preview_requests: Sender<PreviewRequest>,
    preview_results: Receiver<PreviewResult>,
    thumbnail_requests: Sender<ThumbnailRequest>,
    thumbnail_results: Receiver<ThumbnailResult>,
    sample_requests: Sender<SampleRequest>,
    sample_results: Receiver<SampleResult>,
    trim: Option<TrimState>,
    #[cfg(target_os = "android")]
    android: android::AndroidState,
}

impl FpApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        inputs: Vec<PathBuf>,
        size: Option<String>,
        start: bool,
    ) -> Self {
        configure_style(&cc.egui_ctx);
        let (preview_requests, preview_request_rx) = mpsc::channel();
        let (preview_result_tx, preview_results) = mpsc::channel();
        {
            let ctx = cc.egui_ctx.clone();
            thread::spawn(move || preview_worker(preview_request_rx, preview_result_tx, ctx));
        }
        let (thumbnail_requests, thumbnail_request_rx) = mpsc::channel();
        let (thumbnail_result_tx, thumbnail_results) = mpsc::channel();
        {
            let ctx = cc.egui_ctx.clone();
            thread::spawn(move || thumbnail_worker(thumbnail_request_rx, thumbnail_result_tx, ctx));
        }
        let (sample_requests, sample_request_rx) = mpsc::channel();
        let (sample_result_tx, sample_results) = mpsc::channel();
        {
            let ctx = cc.egui_ctx.clone();
            thread::spawn(move || sample_worker(sample_request_rx, sample_result_tx, ctx));
        }
        let (job_tx, job_rx) = mpsc::channel();
        let (message_tx, rx) = mpsc::channel();
        {
            let ctx = cc.egui_ctx.clone();
            thread::spawn(move || worker(job_rx, message_tx, ctx));
        }
        let mut app = Self {
            queue: Vec::new(),
            next_id: 0,
            pending: VecDeque::new(),
            current: None,
            worker_idle: true,
            job_tx,
            rx,
            target: size.unwrap_or_else(|| "50%".into()),
            bitrate: 8.0,
            codec: Codec::Hevc,
            encoder: EncoderChoice::Auto,
            downscale: Downscale::Original,
            output_dir: String::new(),
            force: false,
            error: String::new(),
            preview: None,
            preview_generation: 0,
            preview_requests,
            preview_results,
            thumbnail_requests,
            thumbnail_results,
            sample_requests,
            sample_results,
            trim: None,
            #[cfg(target_os = "android")]
            android: android::AndroidState::new(),
        };
        app.add_paths(inputs);
        if start {
            app.start_all();
        }
        app
    }

    fn add_paths(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut known: HashSet<PathBuf> =
            self.queue.iter().map(|item| item.input.clone()).collect();
        for path in paths {
            if path.is_file() && known.insert(path.clone()) {
                let id = self.next_id;
                self.next_id += 1;
                let mut item = QueueItem::new(path, id);
                if let Ok(media) = ffprobe::inspect(&item.input) {
                    item.apply_probe(media);
                }
                self.queue.push(item);
            }
        }
        self.error.clear();
    }

    fn pick_files(&mut self) {
        #[cfg(target_os = "android")]
        {
            self.android_open_inputs();
        }
        #[cfg(not(target_os = "android"))]
        {
            const EXTENSIONS: &[&str] = &[
                "mp4", "m4v", "mov", "mkv", "avi", "webm", "ts", "mts", "m2ts", "mpg", "mpeg",
                "wmv", "flv", "3gp",
            ];
            if let Some(paths) = rfd::FileDialog::new()
                .add_filter("Video", EXTENSIONS)
                .pick_files()
            {
                self.add_paths(paths);
            }
        }
    }

    fn pick_output_dir(&mut self) {
        #[cfg(target_os = "android")]
        {
            self.android_open_output_dir();
        }
        #[cfg(not(target_os = "android"))]
        if let Some(path) = rfd::FileDialog::new().pick_folder() {
            self.output_dir = path.display().to_string();
        }
    }

    fn clear_finished(&mut self) {
        if self.is_active() {
            return;
        }
        self.queue
            .retain(|item| matches!(item.status, Status::Ready | Status::Paused));
        self.error.clear();
    }

    fn apply_bitrate_to_all(&mut self) {
        let bitrate = self.bitrate as f64 * 1_000_000.0;
        let current = self.current;
        for item in &mut self.queue {
            if Self::item_locked(current, item) {
                continue;
            }
            let Some(probe) = item.probe.as_ref() else {
                continue;
            };
            let Ok(duration) = probe.duration() else {
                continue;
            };
            let trimmed = (item.trim_end - item.trim_start).clamp(0.0, 1.0) as f64 * duration;
            let duration = if trimmed > 0.0 { trimmed } else { duration };
            let audio = probe
                .audio()
                .and_then(|stream| stream.bit_rate.as_deref())
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(0);
            let Some(bytes) = bitrate_target_bytes(bitrate, audio, duration) else {
                continue;
            };
            item.target = format!("{:.1}mb", bytes as f64 / 1_000_000.0);
        }
    }

    fn item(&self, id: u64) -> Option<&QueueItem> {
        self.queue.iter().find(|item| item.id == id)
    }

    fn item_mut(&mut self, id: u64) -> Option<&mut QueueItem> {
        self.queue.iter_mut().find(|item| item.id == id)
    }

    fn is_active(&self) -> bool {
        self.current.is_some() || !self.pending.is_empty()
    }

    fn can_start(item: &QueueItem) -> bool {
        matches!(
            item.status,
            Status::Ready | Status::Paused | Status::Error | Status::Cancelled
        )
    }

    fn item_locked(current: Option<u64>, item: &QueueItem) -> bool {
        matches!(item.status, Status::Running | Status::Queued) || current == Some(item.id)
    }

    fn start_all(&mut self) {
        self.error.clear();
        if self.queue.is_empty() {
            self.error = "add at least one video".into();
            return;
        }
        let ids: Vec<u64> = self
            .queue
            .iter()
            .filter(|item| Self::can_start(item))
            .map(|item| item.id)
            .collect();
        if ids.is_empty() {
            return;
        }
        if let Err(error) = self.enqueue(ids) {
            self.error = error;
        }
    }

    fn start_item(&mut self, id: u64) {
        self.error.clear();
        if self.current == Some(id)
            && self
                .item(id)
                .is_some_and(|item| item.status == Status::Paused)
        {
            if let Some(item) = self.item_mut(id) {
                if let Some(pause) = &item.pause {
                    pause.store(false, Ordering::Relaxed);
                }
                item.status = Status::Running;
                item.message.clear();
                item.attempt.clear();
            }
            return;
        }
        let Some(item) = self.item(id) else {
            return;
        };
        if !Self::can_start(item) {
            return;
        }
        if let Err(error) = self.enqueue(vec![id]) {
            self.error = error;
        }
    }

    fn prepare_output_dir(&self) -> Result<Option<PathBuf>, String> {
        let output_dir = self.output_dir.trim();
        if output_dir.is_empty() {
            return Ok(None);
        }
        let path = PathBuf::from(output_dir);
        if path.exists() && !path.is_dir() {
            return Err(format!(
                "output folder is not a directory: {}",
                path.display()
            ));
        }
        fs::create_dir_all(&path).map_err(|error| {
            format!("could not create output folder {}: {error}", path.display())
        })?;
        Ok(Some(path))
    }

    fn enqueue(&mut self, ids: Vec<u64>) -> Result<(), String> {
        let output_dir = self.prepare_output_dir()?;
        let needs_default = ids
            .iter()
            .any(|id| self.item(*id).is_some_and(|item| item.target.trim().is_empty()));
        let default = if needs_default {
            Some(compression::parse_target(&self.target).map_err(|error| error.to_string())?)
        } else {
            None
        };
        let mut specs = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(item) = self.item(id) else {
                continue;
            };
            let target = match default {
                Some(default) => resolve_target(item, default)?,
                None => compression::parse_target(&item.target)
                    .map_err(|error| format!("{}: {error}", item.input.display()))?,
            };
            let output = output_for(item, output_dir.as_deref())?;
            let config = JobConfig {
                target,
                codec: self.codec,
                encoder: self.encoder,
                downscale: item.downscale.height(),
                trim: (item.trim_start > 0.0 || item.trim_end < 1.0)
                    .then_some((item.trim_start, item.trim_end)),
                force: self.force,
                verbose: false,
                warn_aggressive: true,
                dry_run: false,
            };
            specs.push(JobSpec {
                id,
                input: item.input.clone(),
                output,
                config,
                cancel: Arc::new(AtomicBool::new(false)),
                pause: Arc::new(AtomicBool::new(false)),
            });
        }
        self.check_collisions(&specs)?;
        for spec in &specs {
            if let Some(item) = self.item_mut(spec.id) {
                item.output = spec.output.clone();
                item.status = Status::Queued;
                item.progress = 0.0;
                item.fps = None;
                item.remaining = None;
                item.elapsed = 0.0;
                item.run_time = None;
                item.attempt.clear();
                item.encoder.clear();
                item.message.clear();
                item.input_bytes = 0;
                item.output_bytes = None;
                item.pause_requested = false;
            }
        }
        self.pending.extend(specs);
        self.dispatch_next();
        Ok(())
    }

    fn check_collisions(&self, specs: &[JobSpec]) -> Result<(), String> {
        let scheduled: HashSet<u64> = specs.iter().map(|spec| spec.id).collect();
        let mut seen: HashSet<PathBuf> = self
            .queue
            .iter()
            .filter(|item| !scheduled.contains(&item.id))
            .filter(|item| matches!(item.status, Status::Queued | Status::Running | Status::Paused))
            .map(|item| item.output.clone())
            .collect();
        for spec in specs {
            if !seen.insert(spec.output.clone()) {
                return Err(format!(
                    "two inputs map to the same output: {}",
                    spec.output.display()
                ));
            }
        }
        Ok(())
    }

    fn dispatch_next(&mut self) {
        while self.worker_idle && self.current.is_none() {
            let Some(spec) = self.pending.pop_front() else {
                return;
            };
            if self.item(spec.id).is_none() {
                continue;
            }
            let id = spec.id;
            if let Some(item) = self.item_mut(id) {
                item.cancel = Some(spec.cancel.clone());
                item.pause = Some(spec.pause.clone());
                item.pause_requested = false;
            }
            if self.job_tx.send(spec).is_err() {
                if let Some(item) = self.item_mut(id) {
                    item.status = Status::Error;
                    item.message = "the encoder thread stopped".into();
                }
                return;
            }
            self.current = Some(id);
            self.worker_idle = false;
        }
    }

    fn pause_item(&mut self, id: u64) {
        if let Some(position) = self.pending.iter().position(|spec| spec.id == id) {
            self.pending.remove(position);
            if let Some(item) = self.item_mut(id) {
                item.status = Status::Paused;
                item.message = "Paused".into();
                item.attempt.clear();
            }
            return;
        }
        if self.current == Some(id) {
            if let Some(item) = self.item_mut(id) {
                #[cfg(unix)]
                {
                    if let Some(pause) = &item.pause {
                        pause.store(true, Ordering::Relaxed);
                    }
                    item.status = Status::Paused;
                    item.message = "Paused".into();
                    item.attempt.clear();
                }
                #[cfg(not(unix))]
                {
                    item.pause_requested = true;
                    item.attempt = "Pausing…".into();
                    if let Some(cancel) = &item.cancel {
                        cancel.store(true, Ordering::Relaxed);
                    }
                }
            }
        }
    }

    fn remove_item(&mut self, id: u64) {
        self.pending.retain(|spec| spec.id != id);
        if self.current == Some(id) {
            if let Some(item) = self.item_mut(id) {
                item.pause_requested = false;
                if let Some(pause) = &item.pause {
                    pause.store(false, Ordering::Relaxed);
                }
                if let Some(cancel) = &item.cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        }
        let removed_input = self.item(id).map(|item| item.input.clone());
        if let Some(input) = removed_input {
            if self
                .preview
                .as_ref()
                .is_some_and(|preview| preview.input == input)
            {
                self.preview = None;
            }
        }
        if self.trim.as_ref().is_some_and(|trim| trim.item == id) {
            self.trim = None;
        }
        self.queue.retain(|item| item.id != id);
    }

    fn stop_all(&mut self) {
        let pending: Vec<JobSpec> = self.pending.drain(..).collect();
        for spec in pending {
            if let Some(item) = self.item_mut(spec.id) {
                item.status = Status::Cancelled;
                item.message = "Cancelled".into();
            }
        }
        if let Some(id) = self.current {
            if let Some(item) = self.item_mut(id) {
                item.pause_requested = false;
                if let Some(pause) = &item.pause {
                    pause.store(false, Ordering::Relaxed);
                }
                if let Some(cancel) = &item.cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
            }
        }
    }

    fn drain_messages(&mut self) {
        let messages: Vec<Message> = self.rx.try_iter().collect();
        for message in messages {
            self.apply_message(message);
        }
    }

    fn apply_message(&mut self, message: Message) {
        match message {
            Message::Started(id) => {
                if let Some(item) = self.item_mut(id) {
                    item.status = Status::Running;
                    item.progress = 0.0;
                    item.attempt = "Starting…".into();
                    item.fps = None;
                    item.remaining = None;
                    item.elapsed = 0.0;
                    item.run_time = None;
                }
            }
            Message::Event(id, event) => self.apply_event(id, event),
            Message::Finished(id, outcome) => {
                if self.current == Some(id) {
                    self.current = None;
                }
                if let Some(item) = self.item_mut(id) {
                    item.cancel = None;
                    item.pause = None;
                    item.pause_requested = false;
                    item.input_bytes = outcome.input_bytes;
                    item.progress = if outcome.skipped { 0.0 } else { 1.0 };
                    item.attempt.clear();
                    item.run_time = Some(outcome.elapsed);
                    item.output_bytes = outcome.output_bytes;
                    if outcome.skipped {
                        item.status = Status::Skipped;
                        item.message = "Already at or below the target".into();
                    } else {
                        item.status = Status::Done;
                        item.message = match outcome.output_bytes {
                            Some(bytes) => {
                                let reduction = if outcome.input_bytes > 0 {
                                    (1.0 - bytes as f64 / outcome.input_bytes as f64).max(0.0)
                                        * 100.0
                                } else {
                                    0.0
                                };
                                format!(
                                    "{} → {} ({reduction:.1}% smaller)",
                                    human_size(outcome.input_bytes),
                                    human_size(bytes)
                                )
                            }
                            None => "Done".into(),
                        };
                    }
                }
            }
            Message::Failed(id, error) => {
                if self.current == Some(id) {
                    self.current = None;
                }
                if let Some(item) = self.item_mut(id) {
                    item.cancel = None;
                    item.pause = None;
                    item.pause_requested = false;
                    item.status = Status::Error;
                    item.progress = 0.0;
                    item.attempt.clear();
                    item.message = error;
                }
            }
            Message::Cancelled(id) => {
                if self.current == Some(id) {
                    self.current = None;
                }
                if let Some(item) = self.item_mut(id) {
                    item.cancel = None;
                    item.pause = None;
                    item.attempt.clear();
                    if std::mem::take(&mut item.pause_requested) {
                        item.status = Status::Paused;
                        item.message = "Paused".into();
                    } else {
                        item.status = Status::Cancelled;
                        item.message = "Cancelled".into();
                    }
                }
            }
            Message::Idle => {
                self.worker_idle = true;
                self.dispatch_next();
            }
        }
    }

    fn apply_event(&mut self, id: u64, event: JobEvent) {
        let Some(item) = self.item_mut(id) else {
            return;
        };
        match event {
            JobEvent::Source {
                input_bytes,
                width,
                height,
                codec,
                bitrate,
            } => {
                item.input_bytes = input_bytes;
                if width > 0 && height > 0 {
                    item.width = width;
                    item.height = height;
                }
                if let Some(codec) = codec {
                    item.codec = codec;
                }
                if bitrate.is_some() {
                    item.bitrate = bitrate;
                }
            }
            JobEvent::Analyzed {
                input_bytes, plan, ..
            } => {
                item.input_bytes = input_bytes;
                item.message = format!(
                    "Target {} • ~{} video",
                    human_size(plan.target_bytes),
                    bitrate_label(plan.estimated_video_bitrate)
                );
            }
            JobEvent::Downscaling { to, .. } => {
                item.message = format!("Downscaling to {}x{}", to.0, to.1);
            }
            JobEvent::Encoder {
                codec,
                encoder,
                notice,
            } => {
                item.encoder = encoder.describe(codec);
                if let Some(notice) = notice {
                    item.message = notice;
                }
            }
            JobEvent::Warning(message) | JobEvent::Notice(message) => item.message = message,
            JobEvent::Skipped { .. } => item.status = Status::Skipped,
            JobEvent::SearchStarted { .. } => item.attempt = "Finding best candidate…".into(),
            JobEvent::AttemptStarted {
                attempt,
                max_attempts,
                label,
            } => {
                item.attempt = format!("Attempt {attempt}/{max_attempts} • {label}");
                item.progress = 0.0;
                item.fps = None;
                item.remaining = None;
                item.elapsed = 0.0;
            }
            JobEvent::Progress(progress) => {
                item.progress = progress.fraction as f32;
                item.fps = progress.fps;
                item.remaining = progress.remaining_seconds;
                item.elapsed = progress.elapsed_seconds;
            }
            JobEvent::AttemptFinished {
                attempt,
                max_attempts,
                label,
                bytes,
                fits,
                estimated,
                elapsed,
            } => {
                let qualifier = match (estimated, fits) {
                    (true, true) => "estimated fit",
                    (true, false) => "estimated over target",
                    (false, true) => "fits",
                    (false, false) => "over target",
                };
                item.message = format!(
                    "Attempt {attempt}/{max_attempts}: {label} → {}{} ({qualifier}) in {}",
                    if estimated { "~" } else { "" },
                    human_size(bytes),
                    duration(elapsed.as_secs_f64())
                );
                item.progress = 0.0;
            }
            JobEvent::DryRun { .. } => {}
        }
    }

    fn status(&self) -> (&'static str, egui::Color32) {
        let paused = self
            .current
            .and_then(|id| self.item(id))
            .is_some_and(|item| item.status == Status::Paused);
        if paused {
            ("Paused", WARNING)
        } else if self.is_active() {
            ("Running", ACCENT)
        } else if self.queue.iter().any(|item| item.status == Status::Error) {
            ("Needs attention", DANGER)
        } else if self.queue.iter().any(|item| item.status == Status::Paused) {
            ("Paused", WARNING)
        } else if self
            .queue
            .iter()
            .any(|item| item.status == Status::Cancelled)
        {
            ("Cancelled", WARNING)
        } else if self
            .queue
            .iter()
            .any(|item| matches!(item.status, Status::Done | Status::Skipped))
        {
            ("Complete", SUCCESS)
        } else {
            ("Idle", MUTED)
        }
    }

    fn batch_summary(&self) -> Option<String> {
        let mut compressed = 0;
        let mut compressed_bytes = 0;
        let mut skipped = 0;
        let mut failed = 0;
        let mut cancelled = false;
        for item in &self.queue {
            match item.status {
                Status::Done => {
                    compressed += 1;
                    if let Some(bytes) = item.output_bytes {
                        compressed_bytes += bytes;
                    }
                }
                Status::Skipped => skipped += 1,
                Status::Error => failed += 1,
                Status::Cancelled => cancelled = true,
                _ => {}
            }
        }
        if compressed + skipped + failed == 0 && !cancelled {
            return None;
        }
        Some(summary_line(
            compressed,
            compressed_bytes,
            skipped,
            failed,
            cancelled,
        ))
    }

    fn header(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            let (label, color) = self.status();
            if cfg!(target_os = "android") {
                // Phones have little vertical space: one compact row.
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("fp").size(24.0).strong().color(ACCENT));
                    ui.label(egui::RichText::new("Video compressor").strong());
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(label).strong().color(color));
                    });
                });
                ui.add_space(6.0);
                return;
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("fp").size(30.0).strong().color(ACCENT));
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("Video compressor").size(20.0).strong());
                    ui.label(
                        egui::RichText::new("Batch compression with a hard size limit.")
                            .small()
                            .color(MUTED),
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(label).strong().color(color));
                });
            });
            ui.add_space(10.0);
        });
    }
    fn settings(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.heading("Settings");
        ui.add_space(6.0);
        ui.label(egui::RichText::new("Maximum size").small().color(MUTED));
        ui.add(
            egui::TextEdit::singleline(&mut self.target)
                .desired_width(f32::INFINITY)
                .hint_text("50%"),
        );
        let mut percent = target_percent(&self.target).unwrap_or(50);
        if ui
            .add(egui::Slider::new(&mut percent, 1..=100).suffix("%"))
            .changed()
        {
            self.target = format!("{percent}%");
        }
        if ui
            .add_enabled(
                !self.queue.is_empty(),
                egui::Button::new("Set all"),
            )
            .on_hover_text("Use this maximum size for every video")
            .clicked()
        {
            let target = self.target.clone();
            let current = self.current;
            for item in &mut self.queue {
                if Self::item_locked(current, item) {
                    continue;
                }
                item.target = target.clone();
            }
        }
        if let Some(percent) = target_percent(&self.target) {
            let sizes: Vec<u64> = self
                .queue
                .iter()
                .filter(|item| item.target.trim().is_empty() && item.source_bytes > 0)
                .map(|item| percent_bytes(item.source_bytes, percent))
                .collect();
            if let (Some(min), Some(max)) = (sizes.iter().min(), sizes.iter().max()) {
                let label = if min == max {
                    human_size(*min)
                } else {
                    format!("{} – {}", human_size(*min), human_size(*max))
                };
                ui.label(
                    egui::RichText::new(format!("→ {label} per file"))
                        .small()
                        .color(MUTED),
                );
            }
        }
        ui.label(egui::RichText::new("Video bitrate").small().color(MUTED));
        ui.add(
            egui::Slider::new(&mut self.bitrate, 1.0..=50.0)
                .suffix(" Mbps")
                .fixed_decimals(1),
        );
        if ui
            .add_enabled(
                !self.queue.is_empty(),
                egui::Button::new("Set all"),
            )
            .on_hover_text("Set every video's target from this bitrate and its duration")
            .clicked()
        {
            self.apply_bitrate_to_all();
        }
        ui.add_space(6.0);

        ui.label(egui::RichText::new("Codec").small().color(MUTED));
        egui::ComboBox::from_id_salt("codec")
            .width(ui.available_width())
            .selected_text(match self.codec {
                Codec::Hevc => "HEVC (H.265)",
                Codec::H264 => "H.264",
            })
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut self.codec, Codec::Hevc, "HEVC (H.265)");
                ui.selectable_value(&mut self.codec, Codec::H264, "H.264");
            });
        ui.add_space(6.0);

        ui.label(egui::RichText::new("Encoder").small().color(MUTED));
        egui::ComboBox::from_id_salt("encoder")
            .width(ui.available_width())
            .selected_text(encoder_label(self.encoder))
            .show_ui(ui, |ui| {
                for (choice, label) in ENCODER_CHOICES {
                    ui.selectable_value(&mut self.encoder, *choice, *label);
                }
            });
        ui.add_space(6.0);
        ui.label(egui::RichText::new("Downscale").small().color(MUTED));
        egui::ComboBox::from_id_salt("downscale")
            .width(ui.available_width())
            .selected_text(self.downscale.label())
            .show_ui(ui, |ui| {
                for choice in Downscale::ALL {
                    ui.selectable_value(&mut self.downscale, choice, choice.label());
                }
            });
        if ui
            .add_enabled(!self.queue.is_empty(), egui::Button::new("Set all"))
            .on_hover_text("Use this downscale for every video")
            .clicked()
        {
            let downscale = self.downscale;
            let current = self.current;
            for item in &mut self.queue {
                if Self::item_locked(current, item) {
                    continue;
                }
                item.downscale = downscale;
            }
        }
        ui.add_space(6.0);

        ui.label(egui::RichText::new("Output folder").small().color(MUTED));
        ui.add(
            egui::TextEdit::singleline(&mut self.output_dir)
                .desired_width(f32::INFINITY)
                .hint_text("Same folder as each input"),
        );
        let browse = egui::Button::new("Browse folder…");
        #[cfg(target_os = "android")]
        let browse = browse.min_size(egui::vec2(ui.available_width(), 48.0));
        if ui.add(browse).clicked() {
            self.pick_output_dir();
        }
        ui.add_space(8.0);
        ui.checkbox(&mut self.force, "Re-encode files already under the limit");
        ui.add_space(10.0);
        ui.separator();
        if ui.button("Add files…").clicked() {
            self.pick_files();
        }
        ui.add_space(2.0);
        if ui
            .add_enabled(
                !self.is_active() && !self.queue.is_empty(),
                egui::Button::new("Clear finished"),
            )
            .clicked()
        {
            self.clear_finished();
        }
        #[cfg(target_os = "android")]
        let tip = "Tip: tap + Add to pick videos.";
        #[cfg(not(target_os = "android"))]
        let tip = "Tip: drop video files anywhere on this window.";
        ui.label(egui::RichText::new(tip).small().color(MUTED));
        ui.add_space(24.0);
    }

    fn footer_status(&self) -> (String, egui::Color32) {
        if !self.error.is_empty() {
            return (self.error.clone(), DANGER);
        }
        if self.is_active() {
            let paused = self
                .current
                .and_then(|id| self.item(id))
                .is_some_and(|item| item.status == Status::Paused);
            let state = if paused {
                "paused".to_string()
            } else {
                format!("{} encoding", usize::from(self.current.is_some()))
            };
            return (format!("{state} • {} queued", self.pending.len()), MUTED);
        }
        if let Some(summary) = self.batch_summary() {
            return (summary, MUTED);
        }
        (
            format!(
                "{} {} in queue",
                self.queue.len(),
                if self.queue.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            ),
            MUTED,
        )
    }

    fn footer(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
            ui.add_space(8.0);
            if cfg!(target_os = "android") {
                // Full-width primary action with the status underneath.
                let width = ui.available_width();
                if self.is_active() {
                    if ui
                        .add(
                            egui::Button::new(egui::RichText::new("Stop all").strong().color(DANGER))
                                .min_size(egui::vec2(width, 52.0)),
                        )
                        .clicked()
                    {
                        self.stop_all();
                    }
                } else if ui
                    .add_enabled(
                        self.queue.iter().any(Self::can_start),
                        egui::Button::new(egui::RichText::new("Start all").strong())
                            .fill(ACCENT)
                            .min_size(egui::vec2(width, 52.0)),
                    )
                    .clicked()
                {
                    self.start_all();
                }
                let (label, color) = self.footer_status();
                ui.label(egui::RichText::new(label).color(color));
            } else {
                ui.horizontal(|ui| {
                    if self.is_active() {
                        if ui
                            .add(
                                egui::Button::new(
                                    egui::RichText::new("Stop all").strong().color(DANGER),
                                )
                                .min_size(egui::vec2(110.0, 34.0)),
                            )
                            .clicked()
                        {
                            self.stop_all();
                        }
                    } else if ui
                        .add_enabled(
                            self.queue.iter().any(Self::can_start),
                            egui::Button::new(egui::RichText::new("Start all").strong())
                                .fill(ACCENT)
                                .min_size(egui::vec2(120.0, 34.0)),
                        )
                        .clicked()
                    {
                        self.start_all();
                    }
                    ui.add_space(8.0);
                    let (label, color) = self.footer_status();
                    ui.label(egui::RichText::new(label).color(color));
                });
            }
            ui.add_space(8.0);
        });
    }

    fn queue(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.heading("Queue");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(
                    egui::RichText::new(format!(
                        "{} {}",
                        self.queue.len(),
                        if self.queue.len() == 1 {
                            "file"
                        } else {
                            "files"
                        }
                    ))
                    .small()
                    .color(MUTED),
                );
            });
        });
        ui.add_space(6.0);
        if self.queue.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(80.0);
                ui.label(egui::RichText::new("No files yet").size(18.0).strong());
                #[cfg(target_os = "android")]
                let hint = "Tap + Add to pick videos.";
                #[cfg(not(target_os = "android"))]
                let hint = "Add videos with the button on the left, or drop them onto this window.";
                ui.label(egui::RichText::new(hint).color(MUTED));
                #[cfg(target_os = "android")]
                if ui
                    .add(egui::Button::new("Add videos").min_size(egui::vec2(220.0, 52.0)))
                    .clicked()
                {
                    self.pick_files();
                }
            });
            return;
        }
        let global_target = self.target.clone();
        let global_percent = target_percent(&self.target);
        let global_target_size = compression::parse_target(&self.target).ok();

        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                let current = self.current;
                let compact = ui.available_width() < 600.0;
                let mut start = None;
                let mut pause = None;
                let mut remove = None;
                let mut preview_open = None;
                let mut trim_open = None;
                for (index, item) in self.queue.iter_mut().enumerate() {
                    let locked = Self::item_locked(current, item);
                    egui::Frame::group(ui.style()).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let name = item
                            .input
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| item.input.display().to_string());
                        if compact {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(item.status.label())
                                        .small()
                                        .strong()
                                        .color(item.status.color()),
                                );
                                ui.add(
                                    egui::Label::new(egui::RichText::new(name).strong())
                                        .truncate(),
                                );
                            });
                            ui.horizontal_wrapped(|ui| {
                                let actions = queue_actions(ui, item, locked, false, 44.0);
                                start = start.or(actions.start);
                                pause = pause.or(actions.pause);
                                preview_open = preview_open.or(actions.preview);
                                trim_open = trim_open.or(actions.trim);
                                remove = remove.or(actions.remove);
                            });
                        } else {
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(item.status.label())
                                        .small()
                                        .strong()
                                        .color(item.status.color()),
                                );
                                ui.label(egui::RichText::new(name).strong());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if let Some(bytes) = item.output_bytes {
                                            ui.label(
                                                egui::RichText::new(human_size(bytes))
                                                    .color(SUCCESS),
                                            );
                                        } else if item.input_bytes > 0 {
                                            ui.label(
                                                egui::RichText::new(human_size(item.input_bytes))
                                                    .color(MUTED),
                                            );
                                        }
                                        let actions =
                                            queue_actions(ui, item, locked, true, 0.0);
                                        start = start.or(actions.start);
                                        pause = pause.or(actions.pause);
                                        preview_open = preview_open.or(actions.preview);
                                        trim_open = trim_open.or(actions.trim);
                                        remove = remove.or(actions.remove);
                                    },
                                );
                            });
                        }
                        let path = egui::RichText::new(item.input.display().to_string())
                            .monospace()
                            .small()
                            .color(MUTED);
                        if compact {
                            ui.add(egui::Label::new(path).truncate());
                        } else {
                            ui.label(path);
                        }
                        if let Some(details) =
                            source_details(&item.codec, item.bitrate, item.width, item.height)
                        {
                            ui.label(egui::RichText::new(details).small().color(MUTED));
                        }
                        let effective_target = if item.target.trim().is_empty() {
                            global_target_size
                        } else {
                            compression::parse_target(&item.target).ok()
                        };
                        let effective_percent = effective_target.and_then(|target| {
                            (item.source_bytes > 0).then(|| {
                                ((target.resolve(item.source_bytes) as f64
                                    / item.source_bytes as f64)
                                    * 100.0)
                                    .round()
                                    .clamp(1.0, 100.0) as u32
                            })
                        });
                        if let Some(bitrate) =
                            effective_target.and_then(|target| item.estimated_bitrate(target))
                        {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Estimated video bitrate: {}",
                                    bitrate_label(bitrate)
                                ))
                                .small()
                                .color(ACCENT),
                            );
                        }
                        let output = egui::RichText::new(format!("to {}", item.output.display()))
                            .monospace()
                            .small()
                            .color(MUTED);
                        if compact {
                            ui.add(egui::Label::new(output).truncate());
                        } else {
                            ui.label(output);
                        }
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new("Target").small().color(MUTED));
                            ui.add_enabled_ui(!locked, |ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut item.target)
                                        .desired_width(80.0)
                                        .hint_text(format!("default {global_target}")),
                                );
                                let mut percent =
                                    effective_percent.or(global_percent).unwrap_or(50);
                                if ui
                                    .add(egui::Slider::new(&mut percent, 1..=100).suffix("%"))
                                    .changed()
                                {
                                    item.target = format!("{percent}%");
                                }
                                let shown_percent = target_percent(&item.target)
                                    .or(effective_percent)
                                    .or(global_percent);
                                if item.source_bytes > 0 {
                                    if let Some(percent) = shown_percent {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "→ {}",
                                                human_size(percent_bytes(
                                                    item.source_bytes,
                                                    percent
                                                ))
                                            ))
                                            .small()
                                            .color(MUTED),
                                        );
                                    }
                                }
                            });
                        });
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("Downscale").small().color(MUTED));
                            ui.add_enabled_ui(!locked, |ui| {
                                egui::ComboBox::from_id_salt(("downscale", index))
                                    .selected_text(item.downscale.label())
                                    .show_ui(ui, |ui| {
                                        for choice in Downscale::ALL {
                                            ui.selectable_value(
                                                &mut item.downscale,
                                                choice,
                                                choice.label(),
                                            );
                                        }
                                    });
                            });
                        });
                        if item.trim_start > 0.0 || item.trim_end < 1.0 {
                            let media_duration = item
                                .probe
                                .as_ref()
                                .and_then(|probe| probe.duration().ok())
                                .unwrap_or(0.0);
                            let label = if media_duration > 0.0 {
                                format!(
                                    "Trim {} – {} ({})",
                                    duration(item.trim_start as f64 * media_duration),
                                    duration(item.trim_end as f64 * media_duration),
                                    duration(
                                        (item.trim_end - item.trim_start) as f64 * media_duration
                                    )
                                )
                            } else {
                                format!(
                                    "Trim {:.0}% – {:.0}%",
                                    item.trim_start * 100.0,
                                    item.trim_end * 100.0
                                )
                            };
                            ui.label(egui::RichText::new(label).small().color(MUTED));
                        }
                        if !item.encoder.is_empty() {
                            ui.label(egui::RichText::new(&item.encoder).small().color(MUTED));
                        }
                        if item.status == Status::Running || item.status == Status::Done {
                            ui.add(
                                egui::ProgressBar::new(item.progress)
                                    .desired_height(if compact { 10.0 } else { 6.0 })
                                    .fill(if item.status == Status::Done {
                                        SUCCESS
                                    } else {
                                        ACCENT
                                    }),
                            );
                        }
                        if item.status == Status::Running {
                            let mut parts = Vec::new();
                            if let Some(fps) = item.fps {
                                parts.push(format!("{fps:.1} fps"));
                            }
                            if let Some(remaining) = item.remaining {
                                parts.push(format!("ETA {}", duration(remaining)));
                            }
                            if item.elapsed > 0.0 {
                                parts.push(format!("{} elapsed", duration(item.elapsed)));
                            }
                            if !parts.is_empty() {
                                ui.label(
                                    egui::RichText::new(parts.join(" • ")).small().color(MUTED),
                                );
                            }
                        }
                        if let Some(run_time) = item.run_time {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Took {}",
                                    duration(run_time.as_secs_f64())
                                ))
                                .small()
                                .color(MUTED),
                            );
                        }
                        if !item.attempt.is_empty() {
                            ui.label(egui::RichText::new(&item.attempt).small().color(ACCENT));
                        }
                        if !item.message.is_empty() {
                            ui.label(egui::RichText::new(&item.message).small().color(MUTED));
                        }
                    });
                    ui.add_space(6.0);
                }
                if let Some(id) = start {
                    self.start_item(id);
                }
                if let Some(id) = pause {
                    self.pause_item(id);
                }
                if let Some(id) = preview_open {
                    self.open_preview(id);
                }
                if let Some(id) = trim_open {
                    self.open_trim(id);
                }
                if let Some(id) = remove {
                    self.remove_item(id);
                }
                if compact {
                    ui.add_space(24.0);
                }
            });
    }

    fn open_preview(&mut self, id: u64) {
        let Some(item) = self.queue.iter().find(|item| item.id == id) else {
            return;
        };
        let Some(probe) = item.probe.as_ref() else {
            return;
        };
        let Ok(duration) = probe.duration() else {
            return;
        };
        self.preview = Some(PreviewState {
            input: item.input.clone(),
            duration,
            position: 0.5,
            box_size: preview_box(item.width, item.height),
            texture: None,
            error: None,
            generation: 0,
            loading: false,
            thumbnails: Vec::new(),
            thumbnail_generation: 0,
            thumbnail_loading: false,
            thumbnail_error: None,
            sample_generation: 0,
            sample_loading: false,
            sample_seconds: 10,
            sample_clip: None,
            sample_error: None,
        });
        self.request_preview();
        self.request_thumbnails();
    }

    fn request_preview(&mut self) {
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        self.preview_generation += 1;
        preview.generation = self.preview_generation;
        preview.loading = true;
        preview.error = None;
        let request = PreviewRequest {
            generation: preview.generation,
            input: preview.input.clone(),
            time: preview_timestamp(preview.duration, preview.position),
            box_size: preview.box_size,
        };
        let _ = self.preview_requests.send(request);
    }

    fn poll_preview(&mut self, ctx: &egui::Context) {
        while let Ok(result) = self.preview_results.try_recv() {
            if let Some(preview) = self.preview.as_mut() {
                if preview.generation == result.generation {
                    preview.loading = false;
                    apply_frame(
                        &mut preview.texture,
                        &mut preview.error,
                        result.result,
                        result.generation,
                        ctx,
                    );
                    continue;
                }
            }
            if let Some(trim) = self.trim.as_mut() {
                if trim.generation == result.generation {
                    trim.loading = false;
                    apply_frame(
                        &mut trim.texture,
                        &mut trim.error,
                        result.result,
                        result.generation,
                        ctx,
                    );
                }
            }
        }
    }

    fn request_thumbnails(&mut self) {
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        if !preview.duration.is_finite() || preview.duration <= 0.0 {
            return;
        }
        self.preview_generation += 1;
        preview.thumbnail_generation = self.preview_generation;
        preview.thumbnail_loading = true;
        preview.thumbnail_error = None;
        let request = ThumbnailRequest {
            generation: preview.thumbnail_generation,
            input: preview.input.clone(),
            duration: preview.duration,
            count: THUMBNAIL_COUNT,
            tile: THUMBNAIL_SIZE,
        };
        let _ = self.thumbnail_requests.send(request);
    }

    fn poll_thumbnails(&mut self, ctx: &egui::Context) {
        while let Ok(result) = self.thumbnail_results.try_recv() {
            if let Some(preview) = self.preview.as_mut() {
                if preview.thumbnail_generation == result.generation {
                    apply_thumbnails(
                        &mut preview.thumbnails,
                        &mut preview.thumbnail_loading,
                        &mut preview.thumbnail_error,
                        result.result,
                        result.generation,
                        ctx,
                    );
                    continue;
                }
            }
            if let Some(trim) = self.trim.as_mut() {
                if trim.thumbnail_generation == result.generation {
                    apply_thumbnails(
                        &mut trim.thumbnails,
                        &mut trim.thumbnail_loading,
                        &mut trim.thumbnail_error,
                        result.result,
                        result.generation,
                        ctx,
                    );
                }
            }
        }
    }

    fn request_sample(&mut self) {
        let Some(preview) = self.preview.as_mut() else {
            return;
        };
        let Some(item) = self.queue.iter().find(|item| item.input == preview.input) else {
            return;
        };
        let target = if item.target.trim().is_empty() {
            compression::parse_target(&self.target).ok()
        } else {
            compression::parse_target(&item.target).ok()
        };
        let Some(target) = target else {
            preview.sample_error = Some("enter a valid target size first".into());
            return;
        };
        let (start, sample_duration) = trimmed_sample_bounds(
            preview.duration,
            item.trim_start,
            item.trim_end,
            preview.position,
            preview.sample_seconds as f64,
        );
        self.preview_generation += 1;
        preview.sample_generation = self.preview_generation;
        preview.sample_loading = true;
        preview.sample_error = None;
        let request = SampleRequest {
            generation: preview.sample_generation,
            input: preview.input.clone(),
            start,
            duration: sample_duration,
            target_bytes: target.resolve(item.source_bytes),
            codec: self.codec,
            encoder: self.encoder,
            downscale: item.downscale.height(),
            source: (item.width, item.height),
            output: sample_path(preview.sample_generation),
        };
        let _ = self.sample_requests.send(request);
    }

    fn poll_sample(&mut self) {
        while let Ok(result) = self.sample_results.try_recv() {
            let Some(preview) = self.preview.as_mut() else {
                continue;
            };
            if result.generation != preview.sample_generation {
                continue;
            }
            preview.sample_loading = false;
            preview.sample_clip = result.clip;
            preview.sample_error = result.error;
        }
    }

    fn preview_window(&mut self, ctx: &egui::Context) {
        if self.preview.is_none() {
            return;
        }
        self.poll_sample();
        let trim = self
            .preview
            .as_ref()
            .and_then(|preview| self.queue.iter().find(|item| item.input == preview.input))
            .map(|item| (item.trim_start, item.trim_end))
            .unwrap_or((0.0, 1.0));
        let mut request = false;
        let mut sample = false;
        let mut open = true;
        let width = (ctx.screen_rect().width() - 24.0).clamp(280.0, 660.0);
        {
            let preview = self.preview.as_mut().unwrap();
            let title = format!(
                "Preview — {}",
                preview
                    .input
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| preview.input.display().to_string())
            );
            egui::Window::new(title)
                .open(&mut open)
                .resizable(false)
                .default_width(width)
                .max_width(width)
                .show(ctx, |ui| {
                    if let Some(texture) = &preview.texture {
                        ui.add(
                            egui::Image::new((texture.id(), texture.size_vec2()))
                                .max_width(ui.available_width()),
                        );
                    }
                    if thumbnail_seekbar(
                        ui,
                        &mut preview.position,
                        trim,
                        &preview.thumbnails,
                        preview.thumbnail_loading,
                    ) {
                        request = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{} / {}",
                            duration(preview_timestamp(preview.duration, preview.position)),
                            duration(preview.duration)
                        ));
                        if preview.loading {
                            ui.add(egui::Spinner::new().size(16.0));
                            ui.label(
                                egui::RichText::new("Rendering frame…").small().color(MUTED),
                            );
                        }
                    });
                    if let Some(error) = &preview.thumbnail_error {
                        ui.colored_label(DANGER, error);
                    }
                    if let Some(error) = &preview.error {
                        ui.colored_label(DANGER, error);
                    }
                    ui.separator();
                    ui.horizontal_wrapped(|ui| {
                        ui.add(
                            egui::Slider::new(&mut preview.sample_seconds, 1..=30)
                                .suffix(" s")
                                .text("Sample length"),
                        );
                        if ui
                            .button(format!("Encode {}s sample", preview.sample_seconds))
                            .clicked()
                        {
                            sample = true;
                        }
                        if preview.sample_loading {
                            ui.spinner();
                            ui.label("Encoding sample…");
                        }
                    });
                    if let Some(clip) = preview.sample_clip.clone() {
                        let response = ui.button("Play sample");
                        if response.clicked() {
                            if let Err(error) = open_path(&clip) {
                                preview.sample_error =
                                    Some(format!("could not open sample: {error}"));
                            }
                        }
                        response.on_hover_text(clip.display().to_string());
                    }
                    if let Some(error) = &preview.sample_error {
                        ui.colored_label(DANGER, error);
                    }
                });
        }
        if request {
            self.request_preview();
        }
        if sample {
            self.request_sample();
        }
        if !open {
            self.preview = None;
        }
    }

    fn open_trim(&mut self, id: u64) {
        let Some(item) = self.queue.iter().find(|item| item.id == id) else {
            return;
        };
        self.trim = Some(TrimState {
            item: id,
            position: item.trim_start,
            box_size: preview_box(item.width, item.height),
            texture: None,
            generation: 0,
            loading: false,
            thumbnails: Vec::new(),
            thumbnail_generation: 0,
            thumbnail_loading: false,
            thumbnail_error: None,
            error: None,
        });
        self.request_trim_frame();
        self.request_trim_thumbnails();
    }

    fn request_trim_frame(&mut self) {
        let Some(trim) = self.trim.as_mut() else {
            return;
        };
        let id = trim.item;
        let Some(item) = self.queue.iter().find(|item| item.id == id) else {
            return;
        };
        let media_duration = item
            .probe
            .as_ref()
            .and_then(|probe| probe.duration().ok())
            .unwrap_or(0.0);
        self.preview_generation += 1;
        trim.generation = self.preview_generation;
        trim.loading = true;
        trim.error = None;
        let request = PreviewRequest {
            generation: trim.generation,
            input: item.input.clone(),
            time: preview_timestamp(media_duration, trim.position),
            box_size: trim.box_size,
        };
        let _ = self.preview_requests.send(request);
    }

    fn request_trim_thumbnails(&mut self) {
        let Some(trim) = self.trim.as_mut() else {
            return;
        };
        let id = trim.item;
        let Some(item) = self.queue.iter().find(|item| item.id == id) else {
            return;
        };
        let Some(duration) = item.probe.as_ref().and_then(|probe| probe.duration().ok()) else {
            return;
        };
        if !duration.is_finite() || duration <= 0.0 {
            return;
        }
        self.preview_generation += 1;
        trim.thumbnail_generation = self.preview_generation;
        trim.thumbnail_loading = true;
        trim.thumbnail_error = None;
        let request = ThumbnailRequest {
            generation: trim.thumbnail_generation,
            input: item.input.clone(),
            duration,
            count: THUMBNAIL_COUNT,
            tile: THUMBNAIL_SIZE,
        };
        let _ = self.thumbnail_requests.send(request);
    }

    fn trim_window(&mut self, ctx: &egui::Context) {
        if self.trim.is_none() {
            return;
        }
        let trim_item = self.trim.as_ref().map(|trim| trim.item);
        if let Some(id) = trim_item {
            if !self.queue.iter().any(|item| item.id == id) {
                self.trim = None;
                return;
            }
        }
        let mut request = false;
        let mut open = true;
        let width = (ctx.screen_rect().width() - 24.0).clamp(280.0, 660.0);
        {
            let trim = self.trim.as_mut().unwrap();
            let trim_item = trim.item;
            let Some(item) = self.queue.iter_mut().find(|item| item.id == trim_item) else {
                return;
            };
            let title = format!(
                "Trim — {}",
                item.input
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| item.input.display().to_string())
            );
            let media_duration = item
                .probe
                .as_ref()
                .and_then(|probe| probe.duration().ok())
                .unwrap_or(0.0);
            egui::Window::new(title)
                .open(&mut open)
                .resizable(false)
                .default_width(width)
                .max_width(width)
                .show(ctx, |ui| {
                    if let Some(texture) = &trim.texture {
                        ui.add(
                            egui::Image::new((texture.id(), texture.size_vec2()))
                                .max_width(ui.available_width()),
                        );
                    }
                    if thumbnail_seekbar(
                        ui,
                        &mut trim.position,
                        (item.trim_start, item.trim_end),
                        &trim.thumbnails,
                        trim.thumbnail_loading,
                    ) {
                        request = true;
                    }
                    ui.horizontal(|ui| {
                        ui.label(format!(
                            "{} / {}",
                            duration(preview_timestamp(media_duration, trim.position)),
                            duration(media_duration)
                        ));
                        if trim.loading {
                            ui.add(egui::Spinner::new().size(16.0));
                            ui.label(
                                egui::RichText::new("Rendering frame…").small().color(MUTED),
                            );
                        }
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Set start").clicked() {
                            item.trim_start = trim.position.min(item.trim_end);
                        }
                        if ui.button("Set end").clicked() {
                            item.trim_end = trim.position.max(item.trim_start);
                        }
                        if ui.button("Reset").clicked() {
                            item.trim_start = 0.0;
                            item.trim_end = 1.0;
                        }
                    });
                    let mut start = item.trim_start;
                    let mut end = item.trim_end;
                    ui.horizontal_wrapped(|ui| {
                        ui.label(egui::RichText::new("Start").small().color(MUTED));
                        ui.add(egui::Slider::new(&mut start, 0.0..=end).show_value(false));
                        ui.label(egui::RichText::new("End").small().color(MUTED));
                        ui.add(egui::Slider::new(&mut end, start..=1.0).show_value(false));
                    });
                    if start != item.trim_start || end != item.trim_end {
                        item.trim_start = start;
                        item.trim_end = end;
                    }
                    ui.label(format!(
                        "{} – {} ({})",
                        duration(item.trim_start as f64 * media_duration),
                        duration(item.trim_end as f64 * media_duration),
                        duration((item.trim_end - item.trim_start) as f64 * media_duration)
                    ));
                    if let Some(error) = &trim.thumbnail_error {
                        ui.colored_label(DANGER, error);
                    }
                    if let Some(error) = &trim.error {
                        ui.colored_label(DANGER, error);
                    }
                });
        }
        if request {
            self.request_trim_frame();
        }
        if !open {
            self.trim = None;
        }
    }

    fn handle_dropped_files(&mut self, ctx: &egui::Context) {
        let paths: Vec<PathBuf> = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .filter_map(|file| file.path.clone())
                .collect()
        });
        if !paths.is_empty() {
            self.add_paths(paths);
        }
    }
}

impl eframe::App for FpApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain_messages();
        self.handle_dropped_files(ctx);
        self.poll_preview(ctx);
        self.poll_thumbnails(ctx);

        self.header(ctx);
        self.footer(ctx);
        #[cfg(target_os = "android")]
        self.android_body(ctx);
        #[cfg(not(target_os = "android"))]
        {
            egui::SidePanel::left("settings")
                .resizable(false)
                .default_width(320.0)
                .show(ctx, |ui| self.settings(ui));
            egui::CentralPanel::default().show(ctx, |ui| self.queue(ui));
        }
        self.preview_window(ctx);
        self.trim_window(ctx);
        #[cfg(target_os = "android")]
        self.android_browser_window(ctx);

        if self.is_active() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }
}

fn configure_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = egui::Color32::from_rgb(11, 13, 18);
    visuals.window_fill = egui::Color32::from_rgb(18, 21, 28);
    visuals.extreme_bg_color = egui::Color32::from_rgb(8, 10, 14);
    visuals.faint_bg_color = egui::Color32::from_rgb(24, 28, 36);
    visuals.selection.bg_fill = egui::Color32::from_rgb(37, 99, 235);
    visuals.override_text_color = Some(egui::Color32::from_rgb(228, 231, 238));
    ctx.set_visuals(visuals);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(10.0, 8.0);
    style.spacing.button_padding = egui::vec2(12.0, 7.0);
    style
        .text_styles
        .insert(egui::TextStyle::Heading, egui::FontId::proportional(23.0));
    if cfg!(target_os = "android") {
        // Touch ergonomics: Android's minimum touch target is 48dp, and the
        // default egui type is too small to read comfortably on a phone.
        style.spacing.item_spacing = egui::vec2(10.0, 10.0);
        style.spacing.button_padding = egui::vec2(14.0, 10.0);
        style.spacing.interact_size = egui::vec2(48.0, 48.0);
        style.spacing.slider_width = 160.0;
        style.spacing.slider_rail_height = 8.0;
        style.spacing.icon_width = 22.0;
        style.spacing.icon_width_inner = 12.0;
        style.spacing.scroll.bar_width = 12.0;
        style.spacing.scroll.floating_width = 8.0;
        style.spacing.scroll.handle_min_length = 56.0;
        style.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::proportional(12.0),
        );
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(16.0));
        style
            .text_styles
            .insert(egui::TextStyle::Button, egui::FontId::proportional(16.0));
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(24.0));
        style
            .text_styles
            .insert(egui::TextStyle::Monospace, egui::FontId::monospace(13.0));
    }
    ctx.set_style(style);
}

fn encoder_label(encoder: EncoderChoice) -> &'static str {
    match encoder {
        EncoderChoice::Auto => "Auto (hardware when available)",
        EncoderChoice::Software => "Software",
        EncoderChoice::VideoToolbox => "VideoToolbox",
        EncoderChoice::Nvenc => "NVENC",
        EncoderChoice::Qsv => "Quick Sync",
        EncoderChoice::Amf => "AMF",
        EncoderChoice::Vaapi => "VA-API",
        EncoderChoice::MediaCodec => "MediaCodec (hardware)",
    }
}

#[cfg(target_os = "android")]
const ENCODER_CHOICES: &[(EncoderChoice, &str)] = &[
    (EncoderChoice::Auto, "Auto (hardware when available)"),
    (EncoderChoice::MediaCodec, "MediaCodec (hardware)"),
    (EncoderChoice::Software, "Software"),
];

#[cfg(not(target_os = "android"))]
const ENCODER_CHOICES: &[(EncoderChoice, &str)] = &[
    (EncoderChoice::Auto, "Auto (hardware when available)"),
    (EncoderChoice::Software, "Software"),
    (EncoderChoice::VideoToolbox, "VideoToolbox"),
    (EncoderChoice::Nvenc, "NVENC"),
    (EncoderChoice::Qsv, "Quick Sync"),
    (EncoderChoice::Amf, "AMF"),
    (EncoderChoice::Vaapi, "VA-API"),
];
fn target_percent(target: &str) -> Option<u32> {
    match compression::parse_target(target).ok()? {
        SizeTarget::Percent { value, scale } => {
            Some(((value as u128 * 2 + scale as u128) / (scale as u128 * 2)) as u32)
        }
        SizeTarget::Bytes(_) => None,
    }
}

fn percent_bytes(source_bytes: u64, percent: u32) -> u64 {
    SizeTarget::Percent {
        value: percent as u64,
        scale: 1,
    }
    .resolve(source_bytes)
}

fn bitrate_target_bytes(bitrate: f64, audio_bitrate: u64, duration: f64) -> Option<u64> {
    if !bitrate.is_finite() || bitrate <= 0.0 || !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    let bytes = (bitrate + audio_bitrate as f64) * duration / (8.0 * compression::SIZE_HEADROOM);
    (bytes >= 1.0).then(|| bytes.round() as u64)
}

fn source_details(codec: &str, bitrate: Option<u64>, width: u32, height: u32) -> Option<String> {
    let mut details = Vec::new();
    if !codec.is_empty() {
        details.push(codec_label(codec));
    }
    if let Some(bitrate) = bitrate {
        details.push(bitrate_label(bitrate));
    }
    if width > 0 && height > 0 {
        details.push(format!("{width}x{height}"));
    }
    (!details.is_empty()).then(|| details.join(" • "))
}

fn codec_label(codec: &str) -> String {
    match codec {
        "h264" => "H.264".into(),
        "hevc" => "HEVC".into(),
        "mpeg4" => "MPEG-4".into(),
        other => other.to_ascii_uppercase(),
    }
}

fn bitrate_label(bitrate: u64) -> String {
    if bitrate >= 1_000_000 {
        format!("{:.1} Mbps", bitrate as f64 / 1_000_000.0)
    } else {
        format!("{} kbps", bitrate / 1_000)
    }
}

#[derive(Default)]
struct QueueActions {
    start: Option<u64>,
    pause: Option<u64>,
    preview: Option<u64>,
    trim: Option<u64>,
    remove: Option<u64>,
}

/// Per-item action buttons. `small` keeps the desktop look; `min_height`
/// gives phones finger-sized targets.
fn queue_actions(
    ui: &mut egui::Ui,
    item: &QueueItem,
    locked: bool,
    small: bool,
    min_height: f32,
) -> QueueActions {
    let mut actions = QueueActions::default();
    let button = |label: &str| {
        let button = egui::Button::new(label);
        let button = if small { button.small() } else { button };
        button.min_size(egui::vec2(0.0, min_height))
    };
    if ui
        .add_enabled(FpApp::can_start(item), button("Start"))
        .clicked()
    {
        actions.start = Some(item.id);
    }
    if ui
        .add_enabled(
            matches!(item.status, Status::Running | Status::Queued),
            button("Pause"),
        )
        .clicked()
    {
        actions.pause = Some(item.id);
    }
    if ui
        .add_enabled(!locked && item.probe.is_some(), button("Preview"))
        .clicked()
    {
        actions.preview = Some(item.id);
    }
    if ui.add_enabled(!locked, button("Trim")).clicked() {
        actions.trim = Some(item.id);
    }
    if ui.add(button("Remove")).clicked() {
        actions.remove = Some(item.id);
    }
    actions
}

fn preview_box(width: u32, height: u32) -> (u32, u32) {
    const LONG_SIDE: u32 = 640;
    let short_side = LONG_SIDE * 9 / 16;
    if width > 0 && height > width {
        (short_side, LONG_SIDE)
    } else {
        (LONG_SIDE, short_side)
    }
}

fn apply_frame(
    texture: &mut Option<egui::TextureHandle>,
    error: &mut Option<String>,
    result: std::result::Result<egui::ColorImage, String>,
    generation: u64,
    ctx: &egui::Context,
) {
    match result {
        Ok(image) => {
            *texture = Some(ctx.load_texture(
                format!("fp-frame-{generation}"),
                image,
                egui::TextureOptions::LINEAR,
            ));
            *error = None;
        }
        Err(message) => *error = Some(message),
    }
}

fn apply_thumbnails(
    thumbnails: &mut Vec<egui::TextureHandle>,
    loading: &mut bool,
    error: &mut Option<String>,
    result: std::result::Result<Vec<egui::ColorImage>, String>,
    generation: u64,
    ctx: &egui::Context,
) {
    *loading = false;
    match result {
        Ok(images) => {
            *thumbnails = images
                .into_iter()
                .enumerate()
                .map(|(index, image)| {
                    ctx.load_texture(
                        format!("fp-thumb-{generation}-{index}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    )
                })
                .collect();
            *error = None;
        }
        Err(message) => *error = Some(message),
    }
}

fn preview_timestamp(duration: f64, position: f32) -> f64 {
    if !duration.is_finite() || duration <= 0.0 {
        return 0.0;
    }
    (position.clamp(0.0, 1.0) as f64 * duration).min((duration - 0.05).max(0.0))
}

fn seek_fraction(pointer_x: f32, bar_left: f32, bar_width: f32) -> f32 {
    if bar_width <= 0.0 {
        return 0.0;
    }
    ((pointer_x - bar_left) / bar_width).clamp(0.0, 1.0)
}

fn thumbnail_seekbar(
    ui: &mut egui::Ui,
    position: &mut f32,
    trim: (f32, f32),
    thumbnails: &[egui::TextureHandle],
    loading: bool,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), SEEKBAR_HEIGHT),
        egui::Sense::click_and_drag(),
    );
    let painter = ui.painter_at(rect);
    let visuals = ui.visuals();
    painter.rect_filled(rect, 4.0, visuals.extreme_bg_color);

    // Filmstrip: equal-width cells, each texture aspect-fit inside its cell.
    if !thumbnails.is_empty() {
        let cell_width = rect.width() / thumbnails.len() as f32;
        let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
        for (index, texture) in thumbnails.iter().enumerate() {
            let cell = egui::Rect::from_min_size(
                egui::pos2(rect.left() + index as f32 * cell_width, rect.top()),
                egui::vec2(cell_width, rect.height()),
            );
            let size = texture.size_vec2();
            let scale = (cell.width() / size.x).min(cell.height() / size.y);
            painter.image(
                texture.id(),
                egui::Rect::from_center_size(cell.center(), size * scale),
                uv,
                egui::Color32::WHITE,
            );
        }
    } else if loading {
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "Loading previews…",
            egui::FontId::proportional(12.0),
            MUTED,
        );
    }

    // Dim the regions outside the trim range and mark its edges.
    let low = trim.0.min(trim.1).clamp(0.0, 1.0);
    let high = trim.0.max(trim.1).clamp(0.0, 1.0);
    let low_x = rect.left() + low * rect.width();
    let high_x = rect.left() + high * rect.width();
    let shade = egui::Color32::from_black_alpha(150);
    if low_x > rect.left() {
        painter.rect_filled(
            egui::Rect::from_min_max(rect.min, egui::pos2(low_x, rect.bottom())),
            0.0,
            shade,
        );
    }
    if high_x < rect.right() {
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(high_x, rect.top()), rect.max),
            0.0,
            shade,
        );
    }
    for x in [low_x, high_x] {
        painter.line_segment(
            [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
            egui::Stroke::new(2.0_f32, ACCENT),
        );
    }

    // Playhead.
    let x = rect.left() + position.clamp(0.0, 1.0) * rect.width();
    painter.line_segment(
        [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
        egui::Stroke::new(2.0_f32, egui::Color32::WHITE),
    );
    painter.circle_filled(egui::pos2(x, rect.top() + 6.0), 5.0, ACCENT);
    painter.rect_stroke(
        rect,
        4.0,
        visuals.widgets.noninteractive.bg_stroke,
        egui::StrokeKind::Inside,
    );

    // Click or drag to scrub; a click always re-requests the frame at that spot.
    let mut changed = false;
    if response.clicked() || response.dragged() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let fraction = seek_fraction(pointer.x, rect.left(), rect.width());
            if response.clicked() || (*position - fraction).abs() > f32::EPSILON {
                *position = fraction;
                changed = true;
            }
        }
    }
    changed
}

fn extract_preview(
    input: &Path,
    time: f64,
    box_size: (u32, u32),
) -> std::result::Result<egui::ColorImage, String> {
    let (width, height) = box_size;
    let filter = format!(
        "scale={width}:{height}:force_original_aspect_ratio=decrease,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2:black"
    );
    let time = format!("{time:.3}");
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-ss", &time, "-i"])
        .arg(input)
        .args([
            "-frames:v",
            "1",
            "-vf",
            &filter,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .output()
        .map_err(|error| format!("could not run ffmpeg: {error}"))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    let expected = width as usize * height as usize * 4;
    if output.stdout.len() != expected {
        return Err(format!(
            "unexpected preview frame size: {} bytes (expected {expected})",
            output.stdout.len()
        ));
    }
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [width as usize, height as usize],
        &output.stdout,
    ))
}

fn preview_worker(
    requests: Receiver<PreviewRequest>,
    results: Sender<PreviewResult>,
    ctx: egui::Context,
) {
    while let Ok(request) = requests.recv() {
        let request = latest_request(&requests, request);
        let result = extract_preview(&request.input, request.time, request.box_size);
        if results
            .send(PreviewResult {
                generation: request.generation,
                result,
            })
            .is_err()
        {
            break;
        }
        ctx.request_repaint();
    }
}

fn thumbnail_worker(
    requests: Receiver<ThumbnailRequest>,
    results: Sender<ThumbnailResult>,
    ctx: egui::Context,
) {
    while let Ok(request) = requests.recv() {
        let request = latest_request(&requests, request);
        let result = extract_thumbnails(&request);
        if results
            .send(ThumbnailResult {
                generation: request.generation,
                result,
            })
            .is_err()
        {
            break;
        }
        ctx.request_repaint();
    }
}

fn extract_thumbnails(
    request: &ThumbnailRequest,
) -> std::result::Result<Vec<egui::ColorImage>, String> {
    (0..request.count)
        .map(|index| {
            extract_preview(
                &request.input,
                thumbnail_time(request.duration, request.count, index),
                request.tile,
            )
        })
        .collect()
}

fn thumbnail_time(duration: f64, count: usize, index: usize) -> f64 {
    if count == 0 {
        return 0.0;
    }
    let fraction = (index as f64 + 0.5) / count as f64;
    preview_timestamp(duration, fraction as f32)
}

fn latest_request<T>(requests: &Receiver<T>, mut request: T) -> T {
    while let Ok(newer) = requests.try_recv() {
        request = newer;
    }
    request
}

fn sample_worker(
    requests: Receiver<SampleRequest>,
    results: Sender<SampleResult>,
    ctx: egui::Context,
) {
    while let Ok(request) = requests.recv() {
        let request = latest_request(&requests, request);
        let result = encode_sample(&request);
        if results.send(result).is_err() {
            break;
        }
        ctx.request_repaint();
    }
}

fn encode_sample(request: &SampleRequest) -> SampleResult {
    let fail = |error: String| SampleResult {
        generation: request.generation,
        clip: None,
        error: Some(error),
    };
    let media = match ffprobe::inspect(&request.input) {
        Ok(media) => media,
        Err(error) => return fail(format!("{error:#}")),
    };
    let plan = match compression::plan(&media, request.target_bytes) {
        Ok(plan) => plan,
        Err(error) => return fail(format!("{error:#}")),
    };
    let scale = request
        .downscale
        .and_then(|max| compression::downscale_dimensions(request.source.0, request.source.1, max));
    let selection = match crate::ffmpeg::encoder::resolve(
        request.encoder,
        request.codec,
        &request.input,
        true,
        scale,
    ) {
        Ok(selection) => selection,
        Err(error) => return fail(format!("{error:#}")),
    };
    let Some(quality) = compression::QualitySearch::new(plan.target_bytes).next_quality() else {
        return fail("no quality candidates available".into());
    };
    let mut args = compression::arguments(
        &request.input,
        &request.output,
        selection.codec,
        selection.encoder,
        quality,
        plan.estimated_video_bitrate,
        plan.audio_bitrate,
        scale,
    );
    if compression::insert_sample_range(&mut args, request.start, request.duration).is_none() {
        return fail("could not build the sample command".into());
    }
    let output = match Command::new("ffmpeg").args(&args).output() {
        Ok(output) => output,
        Err(error) => return fail(format!("could not run ffmpeg: {error}")),
    };
    if !output.status.success() {
        return fail(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    SampleResult {
        generation: request.generation,
        clip: Some(request.output.clone()),
        error: None,
    }
}

fn trimmed_sample_bounds(
    duration: f64,
    trim_start: f32,
    trim_end: f32,
    position: f32,
    wanted: f64,
) -> (f64, f64) {
    if !duration.is_finite() || duration <= 0.0 {
        return (0.0, wanted);
    }
    let low = trim_start.min(trim_end).clamp(0.0, 1.0) as f64 * duration;
    let high = trim_end.max(trim_start).clamp(0.0, 1.0) as f64 * duration;
    let range = (high - low).max(0.0);
    let wanted = wanted.min(range).max(0.1).min(duration);
    let position = position.clamp(0.0, 1.0) as f64 * duration;
    let mut start = position.clamp(low, high);
    if start + wanted > high {
        start = (high - wanted).max(low);
    }
    let round = |value: f64| (value * 1000.0).round() / 1000.0;
    (round(start), round(wanted))
}

fn sample_path(generation: u64) -> PathBuf {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0);
    std::env::temp_dir().join(format!(
        "fp-preview-{}-{generation}-{stamp}.mp4",
        std::process::id()
    ))
}

#[cfg(target_os = "android")]
fn open_path(path: &Path) -> std::io::Result<()> {
    android::open_video(path)
}

#[cfg(not(target_os = "android"))]
fn open_path(path: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "macos")]
    let mut command = Command::new("open");
    #[cfg(target_os = "windows")]
    let mut command = Command::new("cmd");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    command.args(["/C", "start", ""]);
    command.arg(path);
    command.spawn().map(|_| ())
}

fn resolve_target(
    item: &QueueItem,
    default: SizeTarget,
) -> std::result::Result<SizeTarget, String> {
    if item.target.trim().is_empty() {
        Ok(default)
    } else {
        compression::parse_target(&item.target)
            .map_err(|error| format!("{}: {error}", item.input.display()))
    }
}

fn output_for(
    item: &QueueItem,
    output_dir: Option<&Path>,
) -> std::result::Result<PathBuf, String> {
    let default = compression::output_path(&item.input);
    match output_dir {
        Some(directory) => {
            let name = default
                .file_name()
                .ok_or_else(|| "invalid default output name".to_string())?;
            Ok(directory.join(name))
        }
        None => Ok(default),
    }
}

#[cfg(test)]
fn resolve_targets(
    items: &[QueueItem],
    default: SizeTarget,
) -> std::result::Result<Vec<SizeTarget>, String> {
    items.iter().map(|item| resolve_target(item, default)).collect()
}

#[cfg(test)]
fn build_jobs(
    items: &[QueueItem],
    output_dir: Option<&Path>,
) -> std::result::Result<Vec<(PathBuf, PathBuf)>, String> {
    let mut seen = HashSet::new();
    let mut jobs = Vec::with_capacity(items.len());
    for item in items {
        let output = output_for(item, output_dir)?;
        if !seen.insert(output.clone()) {
            return Err(format!(
                "two inputs map to the same output: {}",
                output.display()
            ));
        }
        jobs.push((item.input.clone(), output));
    }
    Ok(jobs)
}

fn worker(jobs: Receiver<JobSpec>, tx: Sender<Message>, ctx: egui::Context) {
    while let Ok(spec) = jobs.recv() {
        let id = spec.id;
        let _ = tx.send(Message::Started(id));
        ctx.request_repaint();
        let mut sink = |event| {
            let _ = tx.send(Message::Event(id, event));
        };
        match job::run(
            &spec.input,
            &spec.output,
            &spec.config,
            &spec.cancel,
            &spec.pause,
            &mut sink,
        ) {
            Ok(outcome) => {
                let _ = tx.send(Message::Finished(id, outcome));
            }
            Err(error) => {
                if matches!(
                    error.downcast_ref::<crate::error::AppError>(),
                    Some(crate::error::AppError::Cancelled)
                ) {
                    let _ = tx.send(Message::Cancelled(id));
                } else {
                    let _ = tx.send(Message::Failed(id, format!("{error:#}")));
                }
            }
        }
        let _ = tx.send(Message::Idle);
        ctx.request_repaint();
    }
}

fn summary_line(
    compressed: usize,
    compressed_bytes: u64,
    skipped: usize,
    failed: usize,
    cancelled: bool,
) -> String {
    let size = if compressed_bytes > 0 {
        format!(" ({})", human_size(compressed_bytes))
    } else {
        String::new()
    };
    if cancelled {
        format!("Cancelled: {compressed} compressed{size}, {failed} failed")
    } else {
        format!("{compressed} compressed{size}, {skipped} skipped, {failed} failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> (FpApp, Receiver<JobSpec>) {
        let (job_tx, job_rx) = mpsc::channel();
        let (_message_tx, rx) = mpsc::channel();
        let (preview_requests, _) = mpsc::channel();
        let (_, preview_results) = mpsc::channel();
        let (thumbnail_requests, _) = mpsc::channel();
        let (_, thumbnail_results) = mpsc::channel();
        let (sample_requests, _) = mpsc::channel();
        let (_, sample_results) = mpsc::channel();
        let app = FpApp {
            queue: Vec::new(),
            next_id: 0,
            pending: VecDeque::new(),
            current: None,
            worker_idle: true,
            job_tx,
            rx,
            target: "50%".into(),
            bitrate: 8.0,
            codec: Codec::Hevc,
            encoder: EncoderChoice::Auto,
            downscale: Downscale::Original,
            output_dir: String::new(),
            force: false,
            error: String::new(),
            preview: None,
            preview_generation: 0,
            preview_requests,
            preview_results,
            thumbnail_requests,
            thumbnail_results,
            sample_requests,
            sample_results,
            trim: None,
            #[cfg(target_os = "android")]
            android: android::AndroidState::new(),
        };
        (app, job_rx)
    }

    fn touch(directory: &Path, name: &str) -> PathBuf {
        let path = directory.join(name);
        std::fs::write(&path, vec![0u8; 100]).unwrap();
        path
    }

    fn outcome(skipped: bool) -> JobOutcome {
        JobOutcome {
            input_bytes: 1_000,
            target_bytes: 500,
            output_bytes: Some(400),
            encoder: None,
            quality: None,
            skipped,
            dry_run: false,
            elapsed: std::time::Duration::from_millis(10),
        }
    }

    #[test]
    fn downscale_choices_map_to_heights() {
        assert_eq!(Downscale::Original.height(), None);
        assert_eq!(Downscale::P1080.height(), Some(1080));
        assert_eq!(Downscale::P720.height(), Some(720));
    }

    #[test]
    fn builds_default_and_directory_outputs() {
        let items = vec![
            QueueItem::new(PathBuf::from("/videos/a.mov"), 0),
            QueueItem::new(PathBuf::from("/other/b.mp4"), 1),
        ];
        let defaults = build_jobs(&items, None).unwrap();
        assert_eq!(defaults[0].1, PathBuf::from("/videos/a-compressed.mov"));
        assert_eq!(defaults[1].1, PathBuf::from("/other/b-compressed.mp4"));

        let directory = PathBuf::from("/out");
        let jobs = build_jobs(&items, Some(&directory)).unwrap();
        assert_eq!(jobs[0].1, PathBuf::from("/out/a-compressed.mov"));
        assert_eq!(jobs[1].1, PathBuf::from("/out/b-compressed.mp4"));
    }

    #[test]
    fn rejects_colliding_outputs() {
        let items = vec![
            QueueItem::new(PathBuf::from("/a/clip.mp4"), 0),
            QueueItem::new(PathBuf::from("/b/clip.mp4"), 1),
        ];
        let error = build_jobs(&items, Some(Path::new("/out"))).unwrap_err();
        assert!(error.contains("same output"));
    }

    #[test]
    fn percentage_slider_values_round_from_targets() {
        assert_eq!(target_percent("50%"), Some(50));
        assert_eq!(target_percent("12.5%"), Some(13));
        assert_eq!(target_percent("25mb"), None);
        assert_eq!(target_percent("bogus"), None);
    }

    #[test]
    fn bitrate_targets_convert_to_size_budgets() {
        assert_eq!(
            bitrate_target_bytes(8_000_000.0, 0, 10.0),
            Some(11_363_636)
        );
        assert_eq!(
            bitrate_target_bytes(8_000_000.0, 128_000, 10.0),
            Some(11_545_455)
        );
        assert_eq!(bitrate_target_bytes(0.0, 0, 10.0), None);
        assert_eq!(bitrate_target_bytes(8_000_000.0, 0, 0.0), None);
    }

    #[test]
    fn percentage_sizes_resolve_from_source_bytes() {
        assert_eq!(percent_bytes(1_000, 50), 500);
        assert_eq!(percent_bytes(1_000, 100), 1_000);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mp4");
        std::fs::write(&path, vec![0u8; 1_234]).unwrap();
        assert_eq!(QueueItem::new(path, 0).source_bytes, 1_234);
    }

    #[test]
    fn resolves_per_item_targets_with_the_global_default() {
        let mut items = vec![
            QueueItem::new(PathBuf::from("/videos/a.mp4"), 0),
            QueueItem::new(PathBuf::from("/videos/b.mp4"), 1),
        ];
        items[1].target = "50%".into();
        let targets = resolve_targets(&items, SizeTarget::Bytes(25_000_000)).unwrap();
        assert_eq!(targets[0], SizeTarget::Bytes(25_000_000));
        assert_eq!(targets[1].resolve(1_000), 500);

        items[0].target = "nope".into();
        let error = resolve_targets(&items, SizeTarget::Bytes(1)).unwrap_err();
        assert!(error.contains("a.mp4"));
    }

    #[test]
    fn batch_summary_includes_compressed_size() {
        assert_eq!(
            summary_line(2, 12_000_000, 1, 0, false),
            "2 compressed (12.0 MB), 1 skipped, 0 failed"
        );
        assert_eq!(
            summary_line(0, 0, 0, 0, false),
            "0 compressed, 0 skipped, 0 failed"
        );
        assert_eq!(
            summary_line(1, 5_000_000, 0, 1, true),
            "Cancelled: 1 compressed (5.0 MB), 1 failed"
        );
    }

    #[test]
    fn starts_one_job_at_a_time_and_continues_after_finish() {
        let (mut app, job_rx) = test_app();
        let directory = tempfile::tempdir().unwrap();
        app.add_paths([
            touch(directory.path(), "a.mp4"),
            touch(directory.path(), "b.mp4"),
        ]);
        let first = app.queue[0].id;
        let second = app.queue[1].id;
        app.start_all();
        let spec = job_rx.try_recv().unwrap();
        assert_eq!(spec.id, first);
        assert_eq!(app.current, Some(first));
        assert_eq!(app.pending.len(), 1);
        assert!(app.queue.iter().all(|item| item.status == Status::Queued));
        app.apply_message(Message::Started(first));
        assert_eq!(app.queue[0].status, Status::Running);
        app.apply_message(Message::Finished(first, outcome(false)));
        assert_eq!(app.queue[0].status, Status::Done);
        app.apply_message(Message::Idle);
        let spec = job_rx.try_recv().unwrap();
        assert_eq!(spec.id, second);
        assert_eq!(app.current, Some(second));
        assert!(app.pending.is_empty());
    }

    #[test]
    fn pausing_a_running_item_stops_it_and_allows_restart() {
        let (mut app, job_rx) = test_app();
        let directory = tempfile::tempdir().unwrap();
        app.add_paths([touch(directory.path(), "a.mp4")]);
        let id = app.queue[0].id;
        app.start_all();
        let spec = job_rx.try_recv().unwrap();
        app.apply_message(Message::Started(id));
        app.pause_item(id);
        #[cfg(unix)]
        {
            assert!(spec.pause.load(Ordering::Relaxed));
            assert!(!spec.cancel.load(Ordering::Relaxed));
            assert_eq!(app.queue[0].status, Status::Paused);
            assert!(app.is_active());
            app.start_item(id);
            assert!(!spec.pause.load(Ordering::Relaxed));
            assert_eq!(app.queue[0].status, Status::Running);
            assert!(job_rx.try_recv().is_err());
        }
        #[cfg(not(unix))]
        {
            assert!(spec.cancel.load(Ordering::Relaxed));
            app.apply_message(Message::Cancelled(id));
            app.apply_message(Message::Idle);
            assert_eq!(app.queue[0].status, Status::Paused);
            assert!(!app.is_active());
            app.start_item(id);
            let spec = job_rx.try_recv().unwrap();
            assert_eq!(spec.id, id);
            assert_eq!(app.queue[0].status, Status::Queued);
        }
    }

    #[test]
    fn pausing_a_queued_item_unschedules_it() {
        let (mut app, job_rx) = test_app();
        let directory = tempfile::tempdir().unwrap();
        app.add_paths([
            touch(directory.path(), "a.mp4"),
            touch(directory.path(), "b.mp4"),
        ]);
        let first = app.queue[0].id;
        app.start_all();
        let _first_spec = job_rx.try_recv().unwrap();
        let queued = app.pending[0].id;
        app.pause_item(queued);
        assert!(app.pending.is_empty());
        assert_eq!(app.item(queued).unwrap().status, Status::Paused);
        app.apply_message(Message::Finished(first, outcome(false)));
        app.apply_message(Message::Idle);
        assert!(job_rx.try_recv().is_err());
    }

    #[test]
    fn removing_a_running_item_cancels_it_and_starts_the_next() {
        let (mut app, job_rx) = test_app();
        let directory = tempfile::tempdir().unwrap();
        app.add_paths([
            touch(directory.path(), "a.mp4"),
            touch(directory.path(), "b.mp4"),
        ]);
        let first = app.queue[0].id;
        let second = app.queue[1].id;
        app.start_all();
        let spec = job_rx.try_recv().unwrap();
        app.remove_item(first);
        assert!(spec.cancel.load(Ordering::Relaxed));
        assert!(app.queue.iter().all(|item| item.id != first));
        assert_eq!(app.current, Some(first));
        app.apply_message(Message::Cancelled(first));
        app.apply_message(Message::Idle);
        let spec = job_rx.try_recv().unwrap();
        assert_eq!(spec.id, second);
    }

    #[test]
    fn adding_files_while_a_job_runs_appends_ready_items() {
        let (mut app, job_rx) = test_app();
        let directory = tempfile::tempdir().unwrap();
        let first = touch(directory.path(), "a.mp4");
        let later = touch(directory.path(), "b.mp4");
        app.add_paths([first]);
        let id = app.queue[0].id;
        app.start_all();
        let _spec = job_rx.try_recv().unwrap();
        app.apply_message(Message::Started(id));
        app.add_paths([later]);
        assert_eq!(app.queue.len(), 2);
        let added = &app.queue[1];
        assert_eq!(added.status, Status::Ready);
        assert!(FpApp::can_start(added));
    }

    #[test]
    fn per_item_settings_are_snapshotted_into_the_job() {
        let (mut app, job_rx) = test_app();
        let directory = tempfile::tempdir().unwrap();
        let input = touch(directory.path(), "a.mp4");
        app.add_paths([input.clone()]);
        {
            let item = &mut app.queue[0];
            item.target = "25mb".into();
            item.downscale = Downscale::P720;
            item.trim_start = 0.25;
            item.trim_end = 0.75;
        }
        app.start_all();
        let spec = job_rx.try_recv().unwrap();
        assert_eq!(spec.config.target, SizeTarget::Bytes(25_000_000));
        assert_eq!(spec.config.downscale, Some(720));
        assert_eq!(spec.config.trim, Some((0.25, 0.75)));
        assert_eq!(spec.output, compression::output_path(&input));
    }

    #[test]
    fn source_details_show_codec_bitrate_and_resolution() {
        assert_eq!(
            source_details("hevc", Some(8_400_000), 3840, 2160).unwrap(),
            "HEVC • 8.4 Mbps • 3840x2160"
        );
        assert_eq!(
            source_details("h264", Some(850_000), 1920, 1080).unwrap(),
            "H.264 • 850 kbps • 1920x1080"
        );
        assert_eq!(source_details("", None, 0, 0), None);
    }

    #[test]
    fn probed_metadata_feeds_the_bitrate_estimate() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("clip.mp4");
        std::fs::write(&path, vec![0u8; 10_000_000]).unwrap();
        let mut item = QueueItem::new(path, 0);
        let media: Probe = serde_json::from_str(
            r#"{"format":{"duration":"10"},"streams":[{"codec_type":"video","codec_name":"hevc","width":1920,"height":1080,"bit_rate":"5000000"},{"codec_type":"audio","channels":2}]}"#,
        )
        .unwrap();
        item.apply_probe(media);
        assert_eq!(item.codec, "hevc");
        assert_eq!(item.bitrate, Some(5_000_000));
        assert_eq!((item.width, item.height), (1920, 1080));
        let estimate = item
            .estimated_bitrate(SizeTarget::Bytes(5_000_000))
            .unwrap();
        assert!(estimate > 0 && estimate < 5_000_000);
    }

    #[test]
    fn preview_box_follows_orientation_and_timestamp_clamps() {
        assert_eq!(preview_box(1920, 1080), (640, 360));
        assert_eq!(preview_box(1080, 1920), (360, 640));
        assert_eq!(preview_box(0, 0), (640, 360));

        assert_eq!(preview_timestamp(10.0, 0.5), 5.0);
        assert_eq!(preview_timestamp(10.0, 0.0), 0.0);
        assert_eq!(preview_timestamp(10.0, 1.0), 9.95);
        assert_eq!(preview_timestamp(0.0, 0.5), 0.0);
    }

    #[test]
    fn preview_requests_coalesce_to_the_newest() {
        let (tx, rx) = mpsc::channel();
        for generation in 1..=3 {
            tx.send(PreviewRequest {
                generation,
                input: PathBuf::from("clip.mp4"),
                time: generation as f64,
                box_size: (640, 360),
            })
            .unwrap();
        }
        let first = rx.recv().unwrap();
        let latest = latest_request(&rx, first);
        assert_eq!(latest.generation, 3);
    }

    #[test]
    fn sample_range_is_inserted_around_the_input() {
        let mut args = vec![
            "-hide_banner".to_string(),
            "-i".into(),
            "in.mp4".into(),
            "out.mp4".into(),
        ];
        compression::insert_sample_range(&mut args, 1.5, 3.0).unwrap();
        assert_eq!(
            args,
            vec![
                "-hide_banner",
                "-ss",
                "1.500",
                "-i",
                "in.mp4",
                "-t",
                "3.000",
                "out.mp4",
            ]
        );
    }

    #[test]
    fn trimmed_sample_bounds_respect_the_trim_range() {
        assert_eq!(trimmed_sample_bounds(10.0, 0.0, 1.0, 0.5, 3.0), (5.0, 3.0));
        assert_eq!(trimmed_sample_bounds(10.0, 0.2, 0.6, 0.5, 3.0), (3.0, 3.0));
        assert_eq!(trimmed_sample_bounds(10.0, 0.2, 0.8, 0.25, 3.0), (2.5, 3.0));
        assert_eq!(trimmed_sample_bounds(10.0, 0.4, 0.5, 0.45, 3.0), (4.0, 1.0));
    }

    #[test]
    fn thumbnail_times_center_each_segment() {
        assert_eq!(thumbnail_time(10.0, 4, 0), 1.25);
        assert_eq!(thumbnail_time(10.0, 4, 3), 8.75);
        assert_eq!(thumbnail_time(0.0, 4, 2), 0.0);
        assert_eq!(thumbnail_time(10.0, 0, 0), 0.0);
    }

    #[test]
    fn seek_fraction_clamps_to_the_bar() {
        assert_eq!(seek_fraction(60.0, 10.0, 100.0), 0.5);
        assert_eq!(seek_fraction(5.0, 10.0, 100.0), 0.0);
        assert_eq!(seek_fraction(200.0, 10.0, 100.0), 1.0);
        assert_eq!(seek_fraction(50.0, 10.0, 0.0), 0.0);
    }

    #[test]
    fn extracts_a_thumbnail_strip_from_a_real_video() {
        let available = Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        if !available.is_ok_and(|status| status.success()) {
            eprintln!("skipping thumbnail extraction test: ffmpeg is required");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("strip.mp4");
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=160x120:rate=10:duration=1")
            .args(["-c:v", "mpeg4", "-y"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        let request = ThumbnailRequest {
            generation: 1,
            input: path,
            duration: 1.0,
            count: 3,
            tile: (64, 36),
        };
        let frames = extract_thumbnails(&request).unwrap();
        assert_eq!(frames.len(), 3);
        for frame in frames {
            assert_eq!(frame.size, [64, 36]);
        }
    }
}
