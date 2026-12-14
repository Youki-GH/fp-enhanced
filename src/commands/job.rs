use crate::ffmpeg::encoder::{self, Codec, EncoderChoice, VideoEncoder};
use crate::ffmpeg::runner::{self, CandidateRun, EncodeProgress};
use crate::planner::compression::{self, Plan, QualityLevel, QualitySearch, SizeTarget};
use crate::probe::ffprobe;
use anyhow::{Context, Result, bail};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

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

/// Compress one file without prompting. All user-facing updates arrive through
/// `events`, which lets the CLI and GUI share the same pipeline.
pub fn run(
    input: &Path,
    output: &Path,
    config: &JobConfig,
    cancel: &AtomicBool,
    pause: &AtomicBool,
    events: &mut dyn FnMut(JobEvent),
) -> Result<JobOutcome> {
    let started = std::time::Instant::now();
    if cancel.load(Ordering::Relaxed) {
        return Err(crate::error::AppError::Cancelled.into());
    }
    let media = ffprobe::inspect(input)?;
    let input_bytes = fs::metadata(input)?.len();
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
        Some((_, length)) => compression::plan_with_duration(&media, target_bytes, length)?,
        None => compression::plan(&media, target_bytes)?,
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

    if !config.dry_run && output.exists() {
        return Err(crate::error::AppError::OutputExists(output.display().to_string()).into());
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
        let args = compression::arguments(
            input,
            output,
            codec,
            encoder,
            first_quality,
            plan.estimated_video_bitrate,
            plan.audio_bitrate,
            scale,
        );
        events(JobEvent::DryRun {
            args,
            initial: encoder.quality_label(first_quality),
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
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let temp = tempfile::tempdir_in(parent)
        .context("could not create temporary output directory beside the destination")?;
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
            let candidate = temp.path().join(format!("sample-{quality}.mp4"));
            let attempt_started = std::time::Instant::now();
            let bytes = runner::execute_candidate(
                input,
                &candidate,
                &CandidateRun {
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
                },
                cancel,
                pause,
                &mut |progress| events(JobEvent::Progress(progress)),
            )?;
            let _ = fs::remove_file(&candidate);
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
        let candidate = temp.path().join(format!("candidate-{quality}.mp4"));
        let attempt_started = std::time::Instant::now();
        let bytes = runner::execute_candidate(
            input,
            &candidate,
            &CandidateRun {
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
            },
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
