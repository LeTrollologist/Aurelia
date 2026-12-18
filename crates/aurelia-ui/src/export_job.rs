//! Background animation export: a worker thread composites and encodes frames while the UI keeps
//! rendering. Progress is a frame counter and cancellation is an atomic flag; the exporters treat
//! a cancelled frame as an invalid frame, so every format unwinds through its normal error path
//! and removes its temp file.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use aurelia_core::animation::AnimationFrame;
use aurelia_io::{ExportLimits, VideoFormat};

use crate::state::AppState;

/// Final result handed from the worker to the UI thread.
#[derive(Debug, Clone)]
pub enum ExportOutcome {
    Success(String),
    Cancelled,
    Failed(String),
}

/// One running export. The UI polls it each frame and never blocks on the worker.
pub struct ExportJob {
    pub label: String,
    pub output: PathBuf,
    pub total_frames: usize,
    pub frames_done: Arc<AtomicU32>,
    pub cancel: Arc<AtomicBool>,
    result: Arc<Mutex<Option<ExportOutcome>>>,
    handle: Option<JoinHandle<()>>,
    pub started: Instant,
}

impl ExportJob {
    pub fn progress(&self) -> (u32, usize) {
        (self.frames_done.load(Ordering::Relaxed), self.total_frames)
    }

    pub fn is_cancelling(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn take_outcome(&self) -> Option<ExportOutcome> {
        self.result
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().cloned())
    }
}

struct ExportConfig {
    format: u8,
    frames: Vec<AnimationFrame>,
    width: u32,
    height: u32,
    background_value: u8,
    include_background: bool,
    fps: u32,
    repeat: bool,
    sprite_columns: u32,
    out_dir: PathBuf,
    limits: ExportLimits,
}

/// Streams composited frames, counts them, and turns cancellation into an invalid frame so the
/// underlying exporter stops through its existing validation path.
struct FrameProducer {
    frames: std::vec::IntoIter<AnimationFrame>,
    width: u32,
    height: u32,
    include_background: bool,
    background_value: u8,
    done: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
}

impl Iterator for FrameProducer {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Vec<u8>> {
        if self.cancel.load(Ordering::Relaxed) {
            // Wrong length on purpose: every exporter checks frame geometry before encoding.
            return Some(Vec::new());
        }
        let frame = self.frames.next()?;
        let data = frame.composite_layers(
            self.width,
            self.height,
            self.include_background,
            self.background_value,
        );
        self.done.fetch_add(1, Ordering::Relaxed);
        Some(data)
    }
}

impl ExactSizeIterator for FrameProducer {
    fn len(&self) -> usize {
        self.frames.len()
    }
}

fn producer(
    frames: Vec<AnimationFrame>,
    width: u32,
    height: u32,
    include_background: bool,
    background_value: u8,
    done: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
) -> FrameProducer {
    FrameProducer {
        frames: frames.into_iter(),
        width,
        height,
        include_background,
        background_value,
        done,
        cancel,
    }
}

fn run_export(
    config: ExportConfig,
    done: Arc<AtomicU32>,
    cancel: Arc<AtomicBool>,
) -> Result<String, String> {
    let ExportConfig {
        format,
        frames,
        width,
        height,
        background_value,
        include_background,
        fps,
        repeat,
        sprite_columns,
        out_dir,
        limits,
    } = config;
    let frame_count = frames.len();
    let make = |frames: Vec<AnimationFrame>, done: Arc<AtomicU32>, cancel: Arc<AtomicBool>| {
        producer(
            frames,
            width,
            height,
            include_background,
            background_value,
            done,
            cancel,
        )
    };
    match format {
        0 => {
            let path = out_dir.join("animation.gif");
            let stream = make(frames, done, cancel);
            aurelia_io::export_animated_gif_stream(
                stream, width, height, fps, repeat, &path, &limits,
            )
            .map(|()| format!("Exported animated GIF to {}", path.display()))
            .map_err(|error| error.to_string())
        }
        1 => {
            let path = out_dir.join("spritesheet.png");
            let stream = make(frames, done, cancel);
            aurelia_io::export_sprite_sheet_stream(
                stream,
                width,
                height,
                sprite_columns,
                &path,
                &limits,
            )
            .map(|(sw, sh)| {
                format!(
                    "Exported {sw}×{sh} sprite sheet ({frame_count} frames) to {}",
                    path.display()
                )
            })
            .map_err(|error| error.to_string())
        }
        2 => {
            let stream = make(frames, done, cancel);
            aurelia_io::export_frame_sequence_stream(
                stream,
                width,
                height,
                &out_dir,
                "frame",
                aurelia_io::ExportFormat::Png,
                &limits,
            )
            .map(|paths| format!("Exported {} frames to {}", paths.len(), out_dir.display()))
            .map_err(|error| error.to_string())
        }
        3 => {
            let path = out_dir.join("animation.png");
            let stream = make(frames, done, cancel);
            aurelia_io::export_animated_apng_stream(
                stream,
                frame_count,
                width,
                height,
                fps,
                repeat,
                &path,
                &limits,
            )
            .map(|()| format!("Exported animated PNG (APNG) to {}", path.display()))
            .map_err(|error| error.to_string())
        }
        4 => {
            let path = out_dir.join("animation.mp4");
            let stream = make(frames, done, cancel);
            aurelia_io::export_video_stream(
                stream,
                width,
                height,
                fps,
                VideoFormat::Mp4H264,
                &path,
                &limits,
            )
            .map(|()| format!("Exported MP4 (H.264) to {}", path.display()))
            .map_err(|error| error.to_string())
        }
        _ => {
            let path = out_dir.join("animation.webm");
            let stream = make(frames, done, cancel);
            aurelia_io::export_video_stream(
                stream,
                width,
                height,
                fps,
                VideoFormat::WebmVP9,
                &path,
                &limits,
            )
            .map(|()| format!("Exported WebM (VP9) to {}", path.display()))
            .map_err(|error| error.to_string())
        }
    }
}

impl AppState {
    /// Starts a background export for the current animation settings. Returns false (with a
    /// status message) when one is already running, there are no frames, or video dimensions are
    /// odd.
    pub fn start_animation_export(&mut self, out_dir: PathBuf) -> bool {
        if self.export_job.is_some() {
            self.set_status("An export is already running");
            return false;
        }
        self.timeline.sync_from_document(&self.session.document);
        let frame_count = self.timeline.frames.len();
        if frame_count == 0 {
            self.set_status("No animation frames to export");
            return false;
        }
        let format = self.export_anim_format;
        let width = self.session.document.width;
        let height = self.session.document.height;
        let is_video = format >= 4;
        if is_video && (width % 2 != 0 || height % 2 != 0) {
            self.set_status(format!(
                "MP4/WebM needs even dimensions; canvas is {width}x{height}"
            ));
            return false;
        }
        let label = match format {
            0 => "GIF",
            1 => "Sprite sheet",
            3 => "APNG",
            4 => "MP4 (H.264)",
            5 => "WebM (VP9)",
            _ => "PNG sequence",
        };
        let output = match format {
            0 => out_dir.join("animation.gif"),
            1 => out_dir.join("spritesheet.png"),
            3 => out_dir.join("animation.png"),
            4 => out_dir.join("animation.mp4"),
            5 => out_dir.join("animation.webm"),
            _ => out_dir.clone(),
        };
        if std::fs::create_dir_all(&out_dir).is_err() {
            self.set_status("Could not create the exports directory");
            return false;
        }
        let config = ExportConfig {
            format,
            frames: self.timeline.frames.clone(),
            width,
            height,
            background_value: self.session.document.background_value,
            include_background: is_video || !self.session.document.is_transparent,
            fps: self.export_anim_fps,
            repeat: self.export_anim_loop,
            sprite_columns: self.sprite_columns,
            out_dir,
            limits: ExportLimits::default(),
        };
        let frames_done = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let result: Arc<Mutex<Option<ExportOutcome>>> = Arc::new(Mutex::new(None));

        let worker_done = frames_done.clone();
        let worker_cancel = cancel.clone();
        let worker_result = result.clone();
        let handle = std::thread::Builder::new()
            .name("aurelia-export".into())
            .spawn(move || {
                let outcome = match run_export(config, worker_done, worker_cancel.clone()) {
                    Ok(message) => ExportOutcome::Success(message),
                    Err(error) => {
                        if worker_cancel.load(Ordering::Relaxed) {
                            ExportOutcome::Cancelled
                        } else {
                            ExportOutcome::Failed(error)
                        }
                    }
                };
                if let Ok(mut slot) = worker_result.lock() {
                    *slot = Some(outcome);
                }
            });
        let Ok(handle) = handle else {
            self.set_status("Could not start the export worker");
            return false;
        };
        self.export_job = Some(ExportJob {
            label: label.to_string(),
            output,
            total_frames: frame_count,
            frames_done,
            cancel,
            result,
            handle: Some(handle),
            started: Instant::now(),
        });
        self.set_status(format!("Exporting {label} in the background…"));
        true
    }

    /// Polls the worker; on completion joins it and publishes the outcome through the status bar.
    pub fn poll_export_job(&mut self) {
        let Some(outcome) = self.export_job.as_ref().and_then(|job| job.take_outcome()) else {
            return;
        };
        if let Some(mut job) = self.export_job.take() {
            if let Some(handle) = job.handle.take() {
                let _ = handle.join();
            }
        }
        match outcome {
            ExportOutcome::Success(message) => self.set_status(message),
            ExportOutcome::Cancelled => self.set_status("Export cancelled"),
            ExportOutcome::Failed(error) => self.set_status(format!("Export failed: {error}")),
        }
    }

    pub fn cancel_export_job(&mut self) {
        if let Some(job) = &self.export_job {
            job.request_cancel();
        }
        self.set_status("Cancelling export…");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;
    use aurelia_core::animation::AnimationFrame;

    fn test_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir");
        dir
    }

    fn state_with_frames(width: u32, height: u32, frames: usize) -> AppState {
        let mut state = AppState::new(width, height);
        state.timeline.frames = (0..frames)
            .map(|i| AnimationFrame::new(i as u64 + 1, format!("f{i}"), width, height))
            .collect();
        state.timeline.fps = 12;
        state.export_anim_fps = 12;
        state.session.document.is_transparent = true;
        state
    }

    fn wait_for_job(state: &mut AppState, timeout_ms: u128) -> bool {
        let deadline = Instant::now() + std::time::Duration::from_millis(timeout_ms as u64);
        while Instant::now() < deadline {
            state.poll_export_job();
            if state.export_job.is_none() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        false
    }

    #[test]
    fn background_apng_export_completes_and_reports_progress() {
        let mut state = state_with_frames(16, 16, 3);
        state.export_anim_format = 3;
        let dir = test_dir("job-apng");
        assert!(state.start_animation_export(dir.clone()));
        assert!(state.export_job.is_some(), "job is exposed to the UI");
        assert!(wait_for_job(&mut state, 10_000), "worker finishes");
        assert!(dir.join("animation.png").exists());
        assert!(
            state.status_message.contains("Exported animated PNG"),
            "status: {}",
            state.status_message
        );
    }

    #[test]
    fn cancel_flag_is_exposed_and_cancelled_frames_stop_the_encoder() {
        let mut state = state_with_frames(16, 16, 2);
        state.export_anim_format = 0;
        let dir = test_dir("job-cancel");
        assert!(state.start_animation_export(dir));
        state.cancel_export_job();
        assert!(state
            .export_job
            .as_ref()
            .is_some_and(|job| job.is_cancelling()));
        let _ = wait_for_job(&mut state, 10_000);

        // A cancelled producer yields an invalid frame so the exporter errors out.
        let config = ExportConfig {
            format: 0,
            frames: Vec::new(),
            width: 16,
            height: 16,
            background_value: 0,
            include_background: false,
            fps: 12,
            repeat: true,
            sprite_columns: 4,
            out_dir: PathBuf::new(),
            limits: ExportLimits::default(),
        };
        let done = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(true));
        let mut producer = producer(
            Vec::new(),
            config.width,
            config.height,
            config.include_background,
            config.background_value,
            done,
            cancel,
        );
        assert_eq!(producer.next(), Some(Vec::new()));
    }

    #[test]
    fn odd_video_dimensions_are_refused_before_spawning() {
        let mut state = state_with_frames(17, 16, 2);
        state.export_anim_format = 4;
        let dir = test_dir("job-odd");
        assert!(!state.start_animation_export(dir));
        assert!(state.export_job.is_none());
        assert!(state.status_message.contains("even dimensions"));
    }
}

#[cfg(test)]
mod video_job_tests {
    use super::*;
    use crate::state::AppState;
    use aurelia_core::animation::AnimationFrame;

    fn test_dir(tag: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("test-tmp")
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("test dir");
        dir
    }

    #[test]
    fn background_mp4_export_completes_when_ffmpeg_is_available() {
        if !aurelia_io::ffmpeg_available() {
            eprintln!("skipping background MP4 test: FFmpeg not on PATH");
            return;
        }
        let mut state = AppState::new(16, 16);
        state.timeline.frames = (0..2)
            .map(|i| AnimationFrame::new(i + 1, format!("f{i}"), 16, 16))
            .collect();
        state.export_anim_format = 4;
        state.export_anim_fps = 12;
        let dir = test_dir("job-mp4");
        assert!(state.start_animation_export(dir.clone()));
        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        while Instant::now() < deadline {
            state.poll_export_job();
            if state.export_job.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(state.export_job.is_none(), "job finished");
        assert!(dir.join("animation.mp4").exists());
        assert!(
            state.status_message.contains("Exported MP4"),
            "status: {}",
            state.status_message
        );
    }
}
