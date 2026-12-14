use crate::ffmpeg::encoder::{Codec, VideoEncoder};
use anyhow::{Context, Result};
use std::{
    fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

pub fn publish_candidate(candidate: &Path, output: &Path, target_bytes: u64) -> Result<u64> {
    let candidate_bytes = fs::metadata(candidate)
        .with_context(|| format!("could not inspect candidate {}", candidate.display()))?
        .len();
    if candidate_bytes > target_bytes {
        anyhow::bail!(
            "candidate is {} bytes, above the requested maximum of {} bytes",
            candidate_bytes,
            target_bytes
        );
    }
    match fs::hard_link(candidate, output) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(crate::error::AppError::OutputExists(output.display().to_string()).into());
        }
        // FUSE storage (Android shared storage) and some sandboxes reject hard
        // links. The candidate lives in a temp dir next to the output, so an
        // atomic rename is equivalent, minus the kernel-level no-clobber check.
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Unsupported
            ) =>
        {
            if output.exists() {
                return Err(
                    crate::error::AppError::OutputExists(output.display().to_string()).into(),
                );
            }
            fs::rename(candidate, output).with_context(|| {
                format!("could not safely publish output to {}", output.display())
            })?;
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!("could not safely publish output to {}", output.display())
            });
        }
    }
    let output_bytes = match fs::metadata(output) {
        Ok(metadata) => metadata.len(),
        Err(error) => {
            let _ = fs::remove_file(output);
            return Err(error)
                .with_context(|| format!("could not verify output {}", output.display()));
        }
    };
    if output_bytes > target_bytes {
        let _ = fs::remove_file(output);
        anyhow::bail!(
            "encoded output exceeded the requested maximum; no oversized output was kept"
        );
    }
    Ok(output_bytes)
}

pub struct CandidateRun {
    pub codec: Codec,
    pub encoder: VideoEncoder,
    pub quality: u8,
    pub video_bitrate: u64,
    pub audio_bitrate: u64,
    pub duration: f64,
    pub attempt: usize,
    pub max_attempts: usize,
    pub verbose: bool,
    pub scale: Option<(u32, u32)>,
    pub range: Option<(f64, f64)>,
}

/// Live encode metrics parsed from FFmpeg's `-progress` stream.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeProgress {
    pub fraction: f64,
    pub fps: Option<f32>,
    pub speed: Option<f64>,
    pub encoded_seconds: f64,
    pub elapsed_seconds: f64,
    pub remaining_seconds: Option<f64>,
}

pub fn execute_candidate(
    input: &Path,
    output: &Path,
    run: &CandidateRun,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    on_progress: &mut dyn FnMut(EncodeProgress),
) -> Result<u64> {
    #[cfg(not(unix))]
    let _ = pause;
    if cancel.load(Ordering::Relaxed) {
        return Err(crate::error::AppError::Cancelled.into());
    }
    let mut args = crate::planner::compression::arguments(
        input,
        output,
        run.codec,
        run.encoder,
        run.quality,
        run.video_bitrate,
        run.audio_bitrate,
        run.scale,
    );
    if let Some((start, length)) = run.range {
        crate::planner::compression::insert_sample_range(&mut args, start, length);
    }
    let mut child = Command::new("ffmpeg")
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(if run.verbose {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                anyhow::Error::from(crate::error::AppError::FfmpegMissing)
            } else {
                anyhow::Error::from(e)
            }
        })?;
    let stdout = child
        .stdout
        .take()
        .context("could not read FFmpeg progress")?;
    #[cfg(unix)]
    let pid = child.id();
    let progress_duration = run.range.map_or(run.duration, |(_, length)| length);
    let total_us = (progress_duration * 1_000_000.0).max(1.0);
    let started = std::time::Instant::now();
    let mut progress = EncodeProgress::default();
    let done = AtomicBool::new(false);
    let progress_result: std::io::Result<()> = std::thread::scope(|scope| {
        #[cfg(unix)]
        scope.spawn(|| monitor_encode(pid, cancel, pause, &done));
        let result = BufReader::new(stdout).lines().try_for_each(|line| {
            let line = line?;
            if let Some(value) = line.strip_prefix("out_time_us=") {
                if let Ok(us) = value.parse::<u64>() {
                    progress.encoded_seconds = us as f64 / 1_000_000.0;
                    progress.fraction = (us as f64 / total_us).clamp(0.0, 1.0);
                }
            } else if let Some(value) = line.strip_prefix("fps=") {
                progress.fps = value.trim().parse::<f32>().ok().filter(|fps| *fps > 0.0);
            } else if let Some(value) = line.strip_prefix("speed=") {
                progress.speed = value
                    .trim()
                    .trim_end_matches('x')
                    .parse::<f64>()
                    .ok()
                    .filter(|speed| *speed > 0.01);
            } else if line.starts_with("progress=") {
                progress.elapsed_seconds = started.elapsed().as_secs_f64();
                let remaining = (run.duration - progress.encoded_seconds).max(0.0);
                progress.remaining_seconds = match progress.speed {
                    Some(speed) => Some(remaining / speed),
                    None if progress.fraction > 0.01 => Some(
                        progress.elapsed_seconds * (1.0 - progress.fraction) / progress.fraction,
                    ),
                    None => None,
                };
                on_progress(progress);
                if cancel.load(Ordering::Relaxed) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled",
                    ));
                }
            }
            Ok(())
        });
        done.store(true, Ordering::Relaxed);
        result
    });
    if let Err(error) = progress_result {
        let _ = child.kill();
        let _ = child.wait();
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::error::AppError::Cancelled.into());
        }
        return Err(error).context("could not read FFmpeg progress; stopped the current encode");
    }
    let status = child.wait()?;
    if !status.success() {
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::error::AppError::Cancelled.into());
        }
        anyhow::bail!(
            "FFmpeg failed on attempt {}/{} ({}). Run again with --verbose to see diagnostics.",
            run.attempt,
            run.max_attempts,
            run.encoder.quality_label(run.quality)
        );
    }
    Ok(fs::metadata(output)
        .with_context(|| format!("FFmpeg did not create {}", output.display()))?
        .len())
}

#[cfg(unix)]
fn monitor_encode(pid: u32, cancel: &AtomicBool, pause: &AtomicBool, done: &AtomicBool) {
    let mut stopped = false;
    while !done.load(Ordering::Relaxed) {
        if cancel.load(Ordering::Relaxed) {
            if stopped {
                signal(pid, libc::SIGCONT);
            }
            return;
        }
        let paused = pause.load(Ordering::Relaxed);
        if paused != stopped {
            signal(pid, if paused { libc::SIGSTOP } else { libc::SIGCONT });
            stopped = paused;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    if stopped {
        signal(pid, libc::SIGCONT);
    }
}

#[cfg(unix)]
fn signal(pid: u32, signal: libc::c_int) {
    // SAFETY: the child is only reaped by the thread reading its progress, and
    // the monitor is joined before that wait finishes, so the pid is still ours.
    unsafe {
        libc::kill(pid as libc::pid_t, signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publishing_rejects_oversized_candidates_without_creating_output() {
        let dir = tempfile::tempdir().unwrap();
        let candidate = dir.path().join("candidate.mp4");
        let output = dir.path().join("output.mp4");
        fs::write(&candidate, vec![0; 11]).unwrap();
        assert!(publish_candidate(&candidate, &output, 10).is_err());
        assert!(!output.exists());
    }

    #[test]
    fn publishing_keeps_a_fitting_candidate_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let candidate = dir.path().join("candidate.mp4");
        let output = dir.path().join("output.mp4");
        fs::write(&candidate, vec![0; 10]).unwrap();
        assert_eq!(publish_candidate(&candidate, &output, 10).unwrap(), 10);
        assert_eq!(fs::metadata(&output).unwrap().len(), 10);
        assert!(matches!(
            publish_candidate(&candidate, &output, 10)
                .unwrap_err()
                .downcast_ref::<crate::error::AppError>(),
            Some(crate::error::AppError::OutputExists(_))
        ));
    }
}
