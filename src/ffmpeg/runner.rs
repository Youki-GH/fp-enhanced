use crate::ffmpeg::encoder::{Codec, VideoEncoder};
use anyhow::{Context, Result};
use std::{
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
};

/// A destination that consumes an encoded video without a local temporary
/// file. `finish` publishes the completed stream; `abort` discards it.
pub trait DirectWriter: Write + Send {
    fn finish(self: Box<Self>) -> std::result::Result<u64, String>;
    fn abort(self: Box<Self>);
}

struct CountingWriter {
    bytes: u64,
}

impl Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes += buf.len() as u64;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl DirectWriter for CountingWriter {
    fn finish(self: Box<Self>) -> std::result::Result<u64, String> {
        Ok(self.bytes)
    }

    fn abort(self: Box<Self>) {}
}

/// Encode a candidate to a streaming writer with no local output file, only
/// counting the resulting bytes. Used to estimate sample sizes in direct mode.
pub fn execute_candidate_counting(
    input: &Path,
    muxer: &str,
    run: &CandidateRun,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    on_progress: &mut dyn FnMut(EncodeProgress),
) -> Result<u64> {
    let writer: Box<dyn DirectWriter> = Box::new(CountingWriter { bytes: 0 });
    let (bytes, writer) =
        execute_candidate_streaming(input, muxer, writer, run, cancel, pause, on_progress)?;
    let finished = writer
        .finish()
        .map_err(|error| anyhow::anyhow!("could not finish encoded stream: {error}"))?;
    Ok(bytes.max(finished))
}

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

/// Stream an encoded candidate to `writer` using `pipe:1`. Progress is read
/// from stderr (`-progress pipe:2`) so stdout carries only media bytes.
/// Returns the encoded byte count and the still-open writer so the caller can
/// publish or abort it after checking the target size.
pub fn execute_candidate_streaming(
    input: &Path,
    muxer: &str,
    mut writer: Box<dyn DirectWriter>,
    run: &CandidateRun,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    on_progress: &mut dyn FnMut(EncodeProgress),
) -> Result<(u64, Box<dyn DirectWriter>)> {
    #[cfg(not(unix))]
    let _ = pause;
    if cancel.load(Ordering::Relaxed) {
        writer.abort();
        return Err(crate::error::AppError::Cancelled.into());
    }
    let mut args = crate::planner::compression::streaming_arguments(
        input,
        muxer,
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
    let mut child = match Command::new("ffmpeg")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            writer.abort();
            return Err(if error.kind() == std::io::ErrorKind::NotFound {
                anyhow::Error::from(crate::error::AppError::FfmpegMissing)
            } else {
                anyhow::Error::from(error)
            });
        }
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        writer.abort();
        anyhow::bail!("could not read encoded video stream");
    };
    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill();
        let _ = child.wait();
        writer.abort();
        anyhow::bail!("could not read FFmpeg progress");
    };
    #[cfg(unix)]
    let pid = child.id();
    let progress_duration = run.range.map_or(run.duration, |(_, length)| length);
    let total_us = (progress_duration * 1_000_000.0).max(1.0);
    let started = std::time::Instant::now();
    let mut progress = EncodeProgress::default();
    let done = AtomicBool::new(false);
    let (writer, progress_result, write_result, last_line) = std::thread::scope(|scope| {
        #[cfg(unix)]
        scope.spawn(|| monitor_encode(pid, cancel, pause, &done));

        let stdout_handle = scope.spawn(move || -> (Box<dyn DirectWriter>, io::Result<u64>) {
            let mut reader = stdout;
            let mut buffer = vec![0u8; 256 * 1024];
            let mut total = 0u64;
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return (
                        writer,
                        Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")),
                    );
                }
                match reader.read(&mut buffer) {
                    Ok(0) => return (writer, Ok(total)),
                    Ok(read) => {
                        if let Err(error) = (&mut *writer).write_all(&buffer[..read]) {
                            return (writer, Err(error));
                        }
                        total += read as u64;
                    }
                    Err(error) => return (writer, Err(error)),
                }
            }
        });

        let mut progress_result = Ok(());
        let mut last_line = String::new();
        for line in BufReader::new(stderr).lines() {
            let line = match line {
                Ok(line) => line,
                Err(error) => {
                    progress_result = Err(error);
                    break;
                }
            };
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
                    progress_result = Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "cancelled",
                    ));
                    break;
                }
            } else if !line.trim().is_empty()
                && !line.starts_with("frame=")
                && !line.starts_with("bitrate=")
                && !line.starts_with("total_size=")
                && !line.starts_with("out_time=")
                && !line.starts_with("dup_frames=")
                && !line.starts_with("drop_frames=")
            {
                last_line = line;
            }
        }
        if progress_result.is_err() {
            let _ = child.kill();
        }
        done.store(true, Ordering::Relaxed);
        let (writer, write_result) = match stdout_handle.join() {
            Ok(result) => result,
            Err(_) => (
                Box::new(CountingWriter { bytes: 0 }) as Box<dyn DirectWriter>,
                Err(io::Error::other("encoded stream reader stopped")),
            ),
        };
        if write_result.is_err() {
            let _ = child.kill();
        }
        (writer, progress_result, write_result, last_line)
    });
    let status = match child.wait() {
        Ok(status) => status,
        Err(error) => {
            writer.abort();
            return Err(error.into());
        }
    };
    if let Err(error) = progress_result {
        writer.abort();
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::error::AppError::Cancelled.into());
        }
        return Err(error).context("could not read FFmpeg progress; stopped the current encode");
    }
    let bytes = match write_result {
        Ok(bytes) => bytes,
        Err(error) => {
            writer.abort();
            if cancel.load(Ordering::Relaxed) {
                return Err(crate::error::AppError::Cancelled.into());
            }
            return Err(error).context("could not write compressed video");
        }
    };
    if !status.success() {
        writer.abort();
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::error::AppError::Cancelled.into());
        }
        if last_line.is_empty() {
            anyhow::bail!(
                "FFmpeg failed on attempt {}/{} ({}). Run again with --verbose to see diagnostics.",
                run.attempt,
                run.max_attempts,
                run.encoder.quality_label(run.quality)
            );
        }
        anyhow::bail!(
            "FFmpeg failed on attempt {}/{} ({}): {}",
            run.attempt,
            run.max_attempts,
            run.encoder.quality_label(run.quality),
            last_line
        );
    }
    Ok((bytes, writer))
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
