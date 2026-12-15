use crate::ffmpeg::encoder::{self, Codec, EncoderChoice, VideoEncoder};
use crate::ffmpeg::runner::{self, CandidateRun, DirectWriter, EncodeProgress};
use crate::planner::compression::{self, Plan, QualityLevel, QualitySearch, SizeTarget};
use crate::probe::ffprobe::{self, Probe};
use anyhow::{Context, Result, bail};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

/// A media input ready for probing-independent encoding. For remote inputs,
/// `input` is a loopback URL and the bridge that serves it must stay alive for
/// the duration of the job.
#[derive(Debug, Clone)]
pub struct JobSource {
    pub input: PathBuf,
    pub media: Probe,
    pub input_bytes: u64,
}

impl JobSource {
    pub fn local(input: &Path) -> Result<Self> {
        let media = ffprobe::inspect(input)?;
        let input_bytes = fs::metadata(input)?.len();
        Ok(Self {
            input: input.to_path_buf(),
            media,
            input_bytes,
        })
    }
}

/// A remote input that can expose itself to FFmpeg. `prepare` starts the
/// bridge/connection; the caller keeps this object alive while the job runs.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub trait RemoteJobInput: Send {
    fn prepare(&mut self) -> std::result::Result<JobSource, String>;
}

/// A destination that receives the compressed video directly, without a
/// local staging file. `begin_attempt` starts one candidate file on the
/// destination; the returned writer publishes it on `finish` or discards it
/// on `abort`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub trait DirectTarget: Send {
    fn check_ready(&mut self) -> std::result::Result<(), String>;
    fn begin_attempt(
        &mut self,
        attempt: usize,
    ) -> std::result::Result<Box<dyn DirectWriter>, String>;
    fn muxer(&self) -> &'static str;
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
enum Destination<'a> {
    Local(&'a Path),
    Direct(&'a mut dyn DirectTarget),
}

#[derive(Debug, Clone, Copy)]
pub struct JobConfig {
    pub target: SizeTarget,
    pub codec: Codec,
    pub encoder: EncoderChoice,
    pub downscale: Option<u32>,
    pub trim: Option<(f32, f32)>,
    pub force: bool,
    pub verbose: bool,
    pub warn_aggressive: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub enum JobEvent {
    Analyzed {
        input_bytes: u64,
        plan: Plan,
        width: u32,
        height: u32,
    },
    Source {
        input_bytes: u64,
        width: u32,
        height: u32,
        codec: Option<String>,
        bitrate: Option<u64>,
    },
    Downscaling {
        from: (u32, u32),
        to: (u32, u32),
    },
    Encoder {
        codec: Codec,
        encoder: VideoEncoder,
        notice: Option<String>,
    },
    Warning(String),
    Notice(String),
    Skipped {
        input_bytes: u64,
        target_bytes: u64,
    },
    SearchStarted {
        target_bytes: u64,
    },
    AttemptStarted {
        attempt: usize,
        max_attempts: usize,
        label: String,
    },
    Progress(EncodeProgress),
    AttemptFinished {
        attempt: usize,
        max_attempts: usize,
        label: String,
        bytes: u64,
        fits: bool,
        estimated: bool,
        elapsed: std::time::Duration,
    },
    DryRun {
        args: Vec<String>,
        initial: String,
        selected: String,
        max_attempts: usize,
    },
}

#[derive(Debug, Clone)]
pub struct JobOutcome {
    pub input_bytes: u64,
    pub target_bytes: u64,
    pub output_bytes: Option<u64>,
    pub encoder: Option<VideoEncoder>,
    pub quality: Option<u8>,
    pub skipped: bool,
    pub dry_run: bool,
    pub elapsed: std::time::Duration,
}

/// Compress one local file to a local output path.
pub fn run(
    input: &Path,
    output: &Path,
    config: &JobConfig,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    events: &mut dyn FnMut(JobEvent),
) -> Result<JobOutcome> {
    if cancel.load(Ordering::Relaxed) {
        return Err(crate::error::AppError::Cancelled.into());
    }
    let source = JobSource::local(input)?;
    run_core(
        &source,
        Destination::Local(output),
        config,
        cancel,
        pause,
        events,
    )
}

/// Compress an already-prepared source (local or a loopback URL from a
/// [`RemoteJobInput`]) to a local output path.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn run_source(
    source: &JobSource,
    output: &Path,
    config: &JobConfig,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    events: &mut dyn FnMut(JobEvent),
) -> Result<JobOutcome> {
    run_core(
        source,
        Destination::Local(output),
        config,
        cancel,
        pause,
        events,
    )
}

/// Compress a prepared source directly into a [`DirectTarget`] without
/// creating a local output file or candidate directory.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn run_direct(
    source: &JobSource,
    target: &mut dyn DirectTarget,
    config: &JobConfig,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    events: &mut dyn FnMut(JobEvent),
) -> Result<JobOutcome> {
    run_core(
        source,
        Destination::Direct(target),
        config,
        cancel,
        pause,
        events,
    )
}

fn run_core(
    source: &JobSource,
    mut destination: Destination<'_>,
    config: &JobConfig,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    events: &mut dyn FnMut(JobEvent),
) -> Result<JobOutcome> {
    let started = std::time::Instant::now();
    if cancel.load(Ordering::Relaxed) {
        return Err(crate::error::AppError::Cancelled.into());
    }
    let input = source.input.as_path();
    let media = &source.media;
    let input_bytes = source.input_bytes;
    let target_bytes = config.target.resolve(input_bytes);
    let source = (
        media.video().and_then(|v| v.width).unwrap_or(0),
        media.video().and_then(|v| v.height).unwrap_or(0),
    );
    events(JobEvent::Source {
        input_bytes,
        width: source.0,
        height: source.1,
        codec: media.video().and_then(|video| video.codec_name.clone()),
        bitrate: media.bitrate(input_bytes),
    });
    let scale = config
        .downscale
        .and_then(|max_height| compression::downscale_dimensions(source.0, source.1, max_height));
    let full_duration = media.duration().unwrap_or(0.0);
    let trim = config
        .trim
        .and_then(|range| compression::trim_window(range, full_duration));

    let already_fits = compression::already_at_or_below_target(input_bytes, target_bytes);
    if already_fits && !config.force && scale.is_none() && trim.is_none() {
        events(JobEvent::Skipped {
            input_bytes,
            target_bytes,
        });
        return Ok(JobOutcome {
            input_bytes,
            target_bytes,
            output_bytes: None,
            encoder: None,
            quality: None,
            skipped: true,
            dry_run: false,
            elapsed: started.elapsed(),
        });
    }
    if already_fits && !config.force && scale.is_some() {
        events(JobEvent::Notice(
            "Input is already at or below the maximum size, but downscaling was requested; continuing."
                .into(),
        ));
    }

    let plan = match trim {
        Some((_, length)) => compression::plan_with_duration(media, target_bytes, length)?,
        None => compression::plan(media, target_bytes)?,
    };
    events(JobEvent::Analyzed {
        input_bytes,
        plan: plan.clone(),
        width: source.0,
        height: source.1,
    });
    if let Some(to) = scale {
        events(JobEvent::Downscaling { from: source, to });
    }
    if config.warn_aggressive && plan.quality.level == QualityLevel::VeryLow {
        events(JobEvent::Warning(format!(
            "⚠ {} is a very aggressive maximum for this video. Significant quality loss may occur at this size. fp will still try to fit the output under the maximum (estimated video bitrate: {} kbps).",
            crate::ui::prompts::human_size(target_bytes),
            plan.estimated_video_bitrate / 1000
        )));
    }

    if !config.dry_run {
        match &mut destination {
            Destination::Local(output) => {
                if output.exists() {
                    return Err(
                        crate::error::AppError::OutputExists(output.display().to_string()).into(),
                    );
                }
            }
            Destination::Direct(target) => {
                target
                    .check_ready()
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
            }
        }
    }

    let selection = encoder::resolve(config.encoder, config.codec, input, !config.dry_run, scale)?;
    let codec = selection.codec;
    let encoder = selection.encoder;
    events(JobEvent::Encoder {
        codec,
        encoder,
        notice: selection.notice,
    });

    let mut search = QualitySearch::new(plan.target_bytes);
    let first_quality = search
        .next_quality()
        .context("no quality candidates available")?;
    if config.dry_run {
        // Dry runs exercise the same quality search without encoding: each
        // candidate's size is estimated from the input with the shared
        // six-quality-step halving heuristic.
        let base_bytes =
            dry_run_base_bytes(input_bytes, plan.duration, full_duration, source, scale);
        let mut next_quality = Some(first_quality);
        let mut attempt = 0;
        let mut last_quality = first_quality;
        while let Some(quality) = next_quality {
            if attempt >= compression::MAX_ATTEMPTS {
                break;
            }
            attempt += 1;
            let estimated = estimated_dry_run_bytes(base_bytes, quality);
            events(JobEvent::AttemptFinished {
                attempt,
                max_attempts: compression::MAX_ATTEMPTS,
                label: encoder.quality_label(quality),
                bytes: estimated,
                fits: estimated <= plan.target_bytes,
                estimated: true,
                elapsed: std::time::Duration::ZERO,
            });
            search.record(quality, estimated);
            last_quality = quality;
            next_quality = search.next_quality();
        }
        let selected_quality = search
            .best()
            .map(|(quality, _)| quality)
            .unwrap_or(last_quality);
        let dry_output = match &destination {
            Destination::Local(output) => *output,
            Destination::Direct(_) => Path::new("output.mp4"),
        };
        let args = compression::arguments(
            input,
            dry_output,
            codec,
            encoder,
            selected_quality,
            plan.estimated_video_bitrate,
            plan.audio_bitrate,
            scale,
        );
        events(JobEvent::DryRun {
            args,
            initial: encoder.quality_label(first_quality),
            selected: encoder.quality_label(selected_quality),
            max_attempts: compression::MAX_ATTEMPTS,
        });
        return Ok(JobOutcome {
            input_bytes,
            target_bytes: plan.target_bytes,
            output_bytes: None,
            encoder: Some(encoder),
            quality: None,
            skipped: false,
            elapsed: started.elapsed(),
            dry_run: true,
        });
    }

    events(JobEvent::SearchStarted {
        target_bytes: plan.target_bytes,
    });
    let direct = matches!(destination, Destination::Direct(_));
    let stream_muxer = match &destination {
        Destination::Direct(target) => target.muxer(),
        Destination::Local(_) => "mp4",
    };
    let temp = match &destination {
        Destination::Local(output) => {
            let parent = output
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            Some(
                tempfile::tempdir_in(parent)
                    .context("could not create temporary output directory beside the destination")?,
            )
        }
        Destination::Direct(_) => None,
    };
    const SAMPLE_ATTEMPTS: usize = 3;
    const FULL_ATTEMPTS: usize = 2;
    let sample = compression::sample_window(plan.duration);
    let max_attempts = if sample.is_some() {
        SAMPLE_ATTEMPTS + FULL_ATTEMPTS
    } else {
        compression::MAX_ATTEMPTS
    };
    let mut attempt = 0;
    let mut chosen: Option<(u8, PathBuf)> = None;

    if let Some((start, length)) = sample {
        let start = start + trim.map_or(0.0, |(trim_start, _)| trim_start);
        // Rank qualities on a short slice instead of the whole video; the
        // final candidate is encoded in full and verified below.
        while search.attempts() < SAMPLE_ATTEMPTS {
            let Some(quality) = search.next_quality() else {
                break;
            };
            if cancel.load(Ordering::Relaxed) {
                return Err(crate::error::AppError::Cancelled.into());
            }
            attempt += 1;
            let label = format!("{} • sample", encoder.quality_label(quality));
            events(JobEvent::AttemptStarted {
                attempt,
                max_attempts,
                label: label.clone(),
            });
            let attempt_started = std::time::Instant::now();
            let candidate_run = CandidateRun {
                codec,
                encoder,
                quality,
                audio_bitrate: plan.audio_bitrate,
                video_bitrate: plan.estimated_video_bitrate,
                duration: plan.duration,
                attempt,
                max_attempts,
                verbose: config.verbose,
                scale,
                range: Some((start, length)),
            };
            let bytes = if direct {
                runner::execute_candidate_counting(
                    input,
                    stream_muxer,
                    &candidate_run,
                    cancel,
                    pause,
                    &mut |progress| events(JobEvent::Progress(progress)),
                )?
            } else {
                let candidate = temp
                    .as_ref()
                    .expect("local job temp directory")
                    .path()
                    .join(format!("sample-{quality}.mp4"));
                let bytes = runner::execute_candidate(
                    input,
                    &candidate,
                    &candidate_run,
                    cancel,
                    pause,
                    &mut |progress| events(JobEvent::Progress(progress)),
                )?;
                let _ = fs::remove_file(&candidate);
                bytes
            };
            let estimated = (bytes as f64 * plan.duration / length).ceil() as u64;
            events(JobEvent::AttemptFinished {
                attempt,
                max_attempts,
                label,
                bytes: estimated,
                fits: estimated <= plan.target_bytes,
                estimated: true,
                elapsed: attempt_started.elapsed(),
            });
            search.record(quality, estimated);
        }
    }

    let mut next_quality = if sample.is_some() {
        Some(
            search
                .best()
                .map(|(quality, _)| quality)
                .or_else(|| search.next_quality())
                .unwrap_or(encoder::MAX_QUALITY),
        )
    } else {
        search.next_quality()
    };
    while let Some(quality) = next_quality {
        if attempt >= max_attempts {
            break;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(crate::error::AppError::Cancelled.into());
        }
        attempt += 1;
        let label = encoder.quality_label(quality);
        events(JobEvent::AttemptStarted {
            attempt,
            max_attempts,
            label: label.clone(),
        });
        let attempt_started = std::time::Instant::now();
        let candidate_run = CandidateRun {
            codec,
            encoder,
            quality,
            audio_bitrate: plan.audio_bitrate,
            video_bitrate: plan.estimated_video_bitrate,
            duration: plan.duration,
            attempt,
            max_attempts,
            verbose: config.verbose,
            scale,
            range: trim,
        };
        let bytes = match &mut destination {
            Destination::Direct(target) => {
                let writer = target
                    .begin_attempt(attempt)
                    .map_err(|error| anyhow::anyhow!("{error}"))?;
                let (bytes, writer) = runner::execute_candidate_streaming(
                    input,
                    stream_muxer,
                    writer,
                    &candidate_run,
                    cancel,
                    pause,
                    &mut |progress| events(JobEvent::Progress(progress)),
                )?;
                let fits = bytes <= plan.target_bytes;
                events(JobEvent::AttemptFinished {
                    attempt,
                    max_attempts,
                    label: label.clone(),
                    bytes,
                    fits,
                    estimated: false,
                    elapsed: attempt_started.elapsed(),
                });
                search.record(quality, bytes);
                if fits {
                    let actual = writer
                        .finish()
                        .map_err(|error| anyhow::anyhow!("{error}"))?;
                    return Ok(JobOutcome {
                        input_bytes,
                        target_bytes: plan.target_bytes,
                        output_bytes: Some(actual),
                        encoder: Some(encoder),
                        quality: Some(quality),
                        skipped: false,
                        dry_run: false,
                        elapsed: started.elapsed(),
                    });
                }
                writer.abort();
                bytes
            }
            Destination::Local(_) => {
                let candidate = temp
                    .as_ref()
                    .expect("local job temp directory")
                    .path()
                    .join(format!("candidate-{quality}.mp4"));
                let bytes = runner::execute_candidate(
                    input,
                    &candidate,
                    &candidate_run,
                    cancel,
                    pause,
                    &mut |progress| events(JobEvent::Progress(progress)),
                )?;
                let fits = bytes <= plan.target_bytes;
                events(JobEvent::AttemptFinished {
                    attempt,
                    max_attempts,
                    label,
                    bytes,
                    fits,
                    estimated: false,
                    elapsed: attempt_started.elapsed(),
                });
                search.record(quality, bytes);
                if fits {
                    chosen = Some((quality, candidate));
                } else {
                    let _ = fs::remove_file(&candidate);
                }
                bytes
            }
        };
        if chosen.is_some() {
            break;
        }
        next_quality = if sample.is_some() {
            // Roughly six quality steps halve the output size, for both CRF
            // and bitrate-controlled encoders.
            let ratio = bytes as f64 / plan.target_bytes as f64;
            let step = (6.0 * ratio.log2()).ceil().max(1.0) as u8;
            let corrected = quality.saturating_add(step).min(encoder::MAX_QUALITY);
            (corrected > quality).then_some(corrected)
        } else {
            search.next_quality()
        };
    }
    let Some((best_quality, best_path)) = chosen else {
        let hint = if encoder.is_hardware() {
            " Hardware encoders have a higher minimum bitrate; try --encoder software."
        } else {
            ""
        };
        bail!(
            "no candidate fit under {} after {} of {} quality-search attempts; no output was kept. Try a larger target.{}",
            crate::ui::prompts::human_size(plan.target_bytes),
            attempt,
            max_attempts,
            hint
        );
    };
    if cancel.load(Ordering::Relaxed) {
        return Err(crate::error::AppError::Cancelled.into());
    }
    let output = match &destination {
        Destination::Local(output) => *output,
        Destination::Direct(_) => unreachable!("direct jobs publish before leaving the loop"),
    };
    let actual = runner::publish_candidate(&best_path, output, plan.target_bytes)?;
    Ok(JobOutcome {
        input_bytes,
        target_bytes: plan.target_bytes,
        output_bytes: Some(actual),
        encoder: Some(encoder),
        quality: Some(best_quality),
        skipped: false,
        dry_run: false,
        elapsed: started.elapsed(),
    })
}

/// Estimated bytes before the quality-scale adjustment: trimmed ranges reduce
/// the duration and downscaling reduces the pixel count.
fn dry_run_base_bytes(
    input_bytes: u64,
    duration: f64,
    full_duration: f64,
    source: (u32, u32),
    scale: Option<(u32, u32)>,
) -> u64 {
    let mut bytes = input_bytes as f64;
    if full_duration > 0.0 {
        bytes *= (duration / full_duration).clamp(0.0, 1.0);
    }
    if let Some((width, height)) = scale {
        if source.0 > 0 && source.1 > 0 {
            bytes *= (f64::from(width) * f64::from(height)
                / (f64::from(source.0) * f64::from(source.1)))
            .clamp(0.0, 1.0);
        }
    }
    bytes.max(1.0) as u64
}

/// Estimated total bytes for one candidate quality on the shared scale.
/// Six quality steps halve the estimated size, anchored at the input size at
/// the middle of the scale.
fn estimated_dry_run_bytes(base_bytes: u64, quality: u8) -> u64 {
    let center = f64::from(encoder::MIN_QUALITY + encoder::MAX_QUALITY) / 2.0;
    let steps = (center - f64::from(quality)) / 6.0;
    (base_bytes as f64 * 2f64.powf(steps)).round().max(1.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::process::{Command, Stdio};

    fn ffmpeg_available() -> bool {
        Command::new("ffmpeg")
            .arg("-version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn trim_range_limits_the_encoded_output() {
        if !ffmpeg_available() {
            eprintln!("skipping trim encode test: ffmpeg is required");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("trim.mp4");
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=160x120:rate=10:duration=2")
            .args(["-c:v", "mpeg4", "-y"])
            .arg(&input)
            .status()
            .unwrap();
        assert!(status.success());
        let output = directory.path().join("trimmed.mp4");
        let config = JobConfig {
            target: SizeTarget::Bytes(1_000_000),
            codec: Codec::H264,
            encoder: EncoderChoice::Software,
            downscale: None,
            trim: Some((0.25, 0.5)),
            force: false,
            verbose: false,
            warn_aggressive: false,
            dry_run: false,
        };
        let cancel = AtomicBool::new(false);
        let pause = AtomicBool::new(false);
        let mut events = |_event| {};
        let outcome = run(&input, &output, &config, &cancel, &pause, &mut events).unwrap();
        assert!(!outcome.skipped);
        let duration = ffprobe::inspect(&output).unwrap().duration().unwrap();
        assert!(
            (duration - 0.5).abs() < 0.2,
            "trimmed output is {duration}s, expected about 0.5s"
        );
    }

    struct TestDirectTarget {
        final_path: PathBuf,
        staging: PathBuf,
    }

    struct TestDirectWriter {
        file: fs::File,
        temp: PathBuf,
        final_path: PathBuf,
    }

    impl std::io::Write for TestDirectWriter {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.file.write(data)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.file.flush()
        }
    }

    impl DirectWriter for TestDirectWriter {
        fn finish(mut self: Box<Self>) -> std::result::Result<u64, String> {
            self.file.flush().map_err(|error| error.to_string())?;
            let bytes = self
                .file
                .metadata()
                .map_err(|error| error.to_string())?
                .len();
            fs::rename(&self.temp, &self.final_path).map_err(|error| error.to_string())?;
            Ok(bytes)
        }

        fn abort(self: Box<Self>) {
            drop(self.file);
            let _ = fs::remove_file(&self.temp);
        }
    }

    impl DirectTarget for TestDirectTarget {
        fn check_ready(&mut self) -> std::result::Result<(), String> {
            if self.final_path.exists() {
                Err("output already exists".into())
            } else {
                Ok(())
            }
        }

        fn begin_attempt(
            &mut self,
            attempt: usize,
        ) -> std::result::Result<Box<dyn DirectWriter>, String> {
            let temp = self.staging.join(format!("candidate-{attempt}.part"));
            let file = fs::File::create(&temp).map_err(|error| error.to_string())?;
            Ok(Box::new(TestDirectWriter {
                file,
                temp,
                final_path: self.final_path.clone(),
            }))
        }

        fn muxer(&self) -> &'static str {
            "mp4"
        }
    }

    #[test]
    fn direct_job_publishes_streamed_output() {
        if !ffmpeg_available() {
            eprintln!("skipping direct encode test: ffmpeg is required");
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let input = directory.path().join("direct-input.mp4");
        let status = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=160x120:rate=10:duration=2")
            .args(["-c:v", "mpeg4", "-y"])
            .arg(&input)
            .status()
            .unwrap();
        assert!(status.success());
        let output = directory.path().join("direct-output.mp4");
        let staging = directory.path().join("staging");
        fs::create_dir_all(&staging).unwrap();
        let config = JobConfig {
            target: SizeTarget::Bytes(5_000_000),
            codec: Codec::H264,
            encoder: EncoderChoice::Software,
            downscale: None,
            trim: None,
            force: true,
            verbose: false,
            warn_aggressive: false,
            dry_run: false,
        };
        let cancel = AtomicBool::new(false);
        let pause = AtomicBool::new(false);
        let mut events = |_event| {};
        let source = JobSource::local(&input).unwrap();
        let mut target = TestDirectTarget {
            final_path: output.clone(),
            staging: staging.clone(),
        };
        let outcome =
            run_direct(&source, &mut target, &config, &cancel, &pause, &mut events).unwrap();
        assert!(outcome.output_bytes.is_some_and(|bytes| bytes > 0));
        assert!(output.is_file());
        let remaining: Vec<_> = fs::read_dir(&staging)
            .unwrap()
            .filter_map(|entry| entry.ok())
            .collect();
        assert!(remaining.is_empty(), "temporary direct streams were left behind");
        let duration = ffprobe::inspect(&output).unwrap().duration().unwrap();
        assert!((duration - 2.0).abs() < 0.4, "unexpected duration {duration}s");
    }
}
