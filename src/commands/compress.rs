use crate::commands::job::{self, JobConfig, JobEvent, JobOutcome};
use crate::ffmpeg::encoder::{Codec, EncoderChoice};
use crate::planner::compression::{self, QualityLevel, SizeTarget};
use crate::probe::ffprobe;
use crate::ui::prompts::{self, AggressiveChoice};
use anyhow::{Context, Result, bail};
use indicatif::{ProgressBar, ProgressStyle};
use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
    time::Duration,
};

pub struct CompressOptions {
    pub size: Option<String>,
    pub output: Option<PathBuf>,
    pub dry_run: bool,
    pub verbose: bool,
    pub force: bool,
    pub codec: Codec,
    pub encoder: EncoderChoice,
    pub downscale: Option<u32>,
}

pub fn run(inputs: Vec<PathBuf>, options: CompressOptions) -> Result<()> {
    let CompressOptions {
        size,
        output,
        dry_run,
        verbose,
        force,
        codec,
        encoder,
        downscale,
    } = options;
    if inputs.is_empty() {
        bail!("provide at least one input file");
    }
    let batch = inputs.len() > 1;
    let size_was_provided = size.is_some();
    let interactive = !batch && !size_was_provided;
    let probed = if interactive {
        let media = ffprobe::inspect(&inputs[0])?;
        let input_bytes = fs::metadata(&inputs[0])?.len();
        print_input_summary(&inputs[0], &media, input_bytes)?;
        Some((media, input_bytes))
    } else {
        None
    };
    let target = match size {
        Some(size) => compression::parse_target(&size)?,
        None => prompts::choose_size()?,
    };
    let outputs = resolve_outputs(&inputs, output, batch, interactive, dry_run)?;

    let mut config = JobConfig {
        target,
        codec,
        encoder,
        downscale,
        trim: None,
        force,
        verbose,
        warn_aggressive: !interactive,
        dry_run,
    };
    if let Some((media, input_bytes)) = &probed {
        if !interactive_preflight(&inputs[0], media, *input_bytes, &mut config)? {
            return Ok(());
        }
    }

    let cancel = AtomicBool::new(false);
    let pause = AtomicBool::new(false);
    let total = inputs.len();
    let mut compressed = 0;
    let mut skipped = 0;
    let mut dry_runs = 0;
    let mut failed = 0;
    for (index, (input, output)) in inputs.iter().zip(outputs.iter()).enumerate() {
        if batch {
            println!("\n[{}/{}] {}", index + 1, total, input.display());
        }
        let mut reporter = Reporter::new(input, output, interactive, batch);
        let result = job::run(input, output, &config, &cancel, &pause, &mut |event| {
            reporter.handle(event)
        });
        match result {
            Ok(outcome) => {
                reporter.finish(&outcome);
                if outcome.dry_run {
                    dry_runs += 1;
                } else if outcome.skipped {
                    skipped += 1;
                } else {
                    compressed += 1;
                }
            }
            Err(error) => {
                reporter.abandon();
                if batch {
                    eprintln!("  ✖ {error:#}");
                    failed += 1;
                } else {
                    return Err(error);
                }
            }
        }
    }

    if batch {
        if dry_run {
            println!(
                "\nSummary: {} planned, {skipped} skipped, {failed} failed",
                dry_runs
            );
        } else {
            println!("\nSummary: {compressed} compressed, {skipped} skipped, {failed} failed");
        }
        if failed > 0 {
            bail!("{failed} of {total} files failed");
        }
    }
    Ok(())
}

fn resolve_outputs(
    inputs: &[PathBuf],
    output: Option<PathBuf>,
    batch: bool,
    interactive: bool,
    dry_run: bool,
) -> Result<Vec<PathBuf>> {
    if batch {
        let output_dir = match output {
            Some(path) => {
                if path.exists() && !path.is_dir() {
                    bail!(
                        "--output must be a directory when compressing multiple files: {}",
                        path.display()
                    );
                }
                if !dry_run {
                    fs::create_dir_all(&path).with_context(|| {
                        format!("could not create output directory {}", path.display())
                    })?;
                }
                Some(path)
            }
            None => None,
        };
        let mut seen = HashSet::new();
        let mut outputs = Vec::with_capacity(inputs.len());
        for input in inputs {
            let default = compression::output_path(input);
            let output = match &output_dir {
                Some(directory) => {
                    let name = default.file_name().context("invalid default output name")?;
                    directory.join(name)
                }
                None => default,
            };
            if !seen.insert(output.clone()) {
                bail!(
                    "multiple inputs map to the same output file: {}",
                    output.display()
                );
            }
            outputs.push(output);
        }
        Ok(outputs)
    } else {
        let default = compression::output_path(&inputs[0]);
        let output = match output {
            Some(path) if path.is_dir() => {
                let name = default.file_name().context("invalid default output name")?;
                path.join(name)
            }
            Some(path) => path,
            None if interactive => prompts::choose_output_path(&default, dry_run)?,
            None => default,
        };
        Ok(vec![output])
    }
}

fn print_input_summary(input: &Path, media: &ffprobe::Probe, input_bytes: u64) -> Result<()> {
    let width = media.video().and_then(|v| v.width).unwrap_or(0);
    let height = media.video().and_then(|v| v.height).unwrap_or(0);
    println!(
        "\nInput:       {}\nOriginal:    {}\nDuration:    {}\nResolution:  {}x{} • {}\nAudio:       {}",
        input
            .file_name()
            .unwrap_or(input.as_os_str())
            .to_string_lossy(),
        prompts::human_size(input_bytes),
        prompts::duration(media.duration()?),
        width,
        height,
        media
            .video()
            .and_then(|v| v.codec_name.as_deref())
            .unwrap_or("unknown video codec"),
        media
            .audio()
            .and_then(|v| v.codec_name.as_deref())
            .unwrap_or("none")
    );
    Ok(())
}

fn interactive_preflight(
    _input: &Path,
    media: &ffprobe::Probe,
    input_bytes: u64,
    config: &mut JobConfig,
) -> Result<bool> {
    let target_bytes = config.target.resolve(input_bytes);
    let width = media.video().and_then(|v| v.width).unwrap_or(0);
    let height = media.video().and_then(|v| v.height).unwrap_or(0);
    println!("\nTarget:      {}", prompts::human_size(target_bytes));

    let scale = config
        .downscale
        .and_then(|max_height| compression::downscale_dimensions(width, height, max_height));
    if compression::already_at_or_below_target(input_bytes, target_bytes)
        && !config.force
        && scale.is_none()
    {
        println!(
            "\n✔ Input is already at or below the maximum size.\n\nCurrent: {}\nMaximum: {}\n\nNo compression needed.",
            prompts::human_size(input_bytes),
            prompts::human_size(target_bytes)
        );
        if !prompts::confirm_compress_anyway()? {
            return Ok(false);
        }
        config.force = true;
    }

    let plan = compression::plan(&media, target_bytes)?;
    if plan.quality.level == QualityLevel::VeryLow {
        match prompts::aggressive_target_choice(&plan, width, height)? {
            AggressiveChoice::Continue => {}
            AggressiveChoice::Recommended => {
                config.target = SizeTarget::Bytes(plan.quality.recommendations[1]);
                println!(
                    "Using recommended maximum: {}",
                    prompts::human_size(plan.quality.recommendations[1])
                );
            }
            AggressiveChoice::Cancel => {
                println!("Cancelled.");
                return Ok(false);
            }
        }
    }
    if !config.dry_run && !prompts::confirm()? {
        println!("Cancelled.");
        return Ok(false);
    }
    config.force = true;
    config.warn_aggressive = false;
    Ok(true)
}

struct Reporter {
    input: PathBuf,
    output: PathBuf,
    interactive: bool,
    batch: bool,
    bar: Option<ProgressBar>,
    bar_label: String,
}

impl Reporter {
    fn new(input: &Path, output: &Path, interactive: bool, batch: bool) -> Self {
        Self {
            input: input.to_path_buf(),
            output: output.to_path_buf(),
            interactive,
            batch,
            bar: None,
            bar_label: String::new(),
        }
    }

    fn indent(&self) -> &'static str {
        if self.batch { "  " } else { "" }
    }

    fn handle(&mut self, event: JobEvent) {
        match event {
            JobEvent::Source { .. } => {}
            JobEvent::Analyzed {
                input_bytes,
                plan,
                width,
                height,
            } => {
                if self.interactive {
                    return;
                }
                if self.batch {
                    println!(
                        "  Original: {} • {}x{} • {}\n  Target:   {} ({})",
                        prompts::human_size(input_bytes),
                        width,
                        height,
                        prompts::duration(plan.duration),
                        prompts::human_size(plan.target_bytes),
                        plan.quality.level.label()
                    );
                } else {
                    println!(
                        "\nInput:       {}\nOriginal:    {}\nDuration:    {}\nResolution:  {}x{}\nTarget max:  {}\nAudio:       {} kbps AAC\nEstimated video bitrate: {} kbps ({})",
                        self.input.display(),
                        prompts::human_size(input_bytes),
                        prompts::duration(plan.duration),
                        width,
                        height,
                        prompts::human_size(plan.target_bytes),
                        plan.audio_bitrate / 1000,
                        plan.estimated_video_bitrate / 1000,
                        plan.quality.level.label()
                    );
                }
            }
            JobEvent::Downscaling { from, to } => {
                println!(
                    "{}Downscaling: {}x{} → {}x{}",
                    self.indent(),
                    from.0,
                    from.1,
                    to.0,
                    to.1
                );
            }
            JobEvent::Encoder {
                codec,
                encoder,
                notice,
            } => {
                if let Some(notice) = notice {
                    eprintln!("⚠ {notice}");
                }
                println!("{}Encoder:     {}", self.indent(), encoder.describe(codec));
            }
            JobEvent::Warning(message) => eprintln!("{message}"),
            JobEvent::Notice(message) => println!("{}", message),
            JobEvent::Skipped {
                input_bytes,
                target_bytes,
            } => {
                if self.batch {
                    println!(
                        "  – skipped: {} is already at or below {}",
                        prompts::human_size(input_bytes),
                        prompts::human_size(target_bytes)
                    );
                } else {
                    println!(
                        "\n✔ Input is already at or below the maximum size.\n\nCurrent: {}\nMaximum: {}\n\nNo compression needed.",
                        prompts::human_size(input_bytes),
                        prompts::human_size(target_bytes)
                    );
                }
            }
            JobEvent::SearchStarted { target_bytes } => {
                if self.batch {
                    println!(
                        "  Finding the best candidate under {}...",
                        prompts::human_size(target_bytes)
                    );
                } else {
                    println!(
                        "\nFinding the best candidate under {}...",
                        prompts::human_size(target_bytes)
                    );
                }
            }
            JobEvent::AttemptStarted {
                attempt,
                max_attempts,
                label,
            } => self.start_bar(attempt, max_attempts, &label),
            JobEvent::Progress(progress) => {
                if let Some(bar) = &self.bar {
                    bar.set_position((progress.fraction * 1000.0) as u64);
                    let mut message = self.bar_label.clone();
                    if let Some(fps) = progress.fps {
                        message.push_str(&format!(" • {fps:.1} fps"));
                    }
                    if let Some(remaining) = progress.remaining_seconds {
                        message.push_str(&format!(" • ETA {}", prompts::duration(remaining)));
                    }
                    bar.set_message(message);
                }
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
                self.clear_bar();
                let qualifier = match (estimated, fits) {
                    (true, true) => "estimated fit",
                    (true, false) => "estimated over target",
                    (false, true) => "fits",
                    (false, false) => "over target",
                };
                println!(
                    "{}Attempt {attempt}/{max_attempts}: {label} → {}{} ({qualifier}) in {}",
                    self.indent(),
                    if estimated { "~" } else { "" },
                    prompts::human_size(bytes),
                    prompts::duration(elapsed.as_secs_f64())
                );
            }
            JobEvent::DryRun {
                args,
                initial,
                selected,
                max_attempts,
            } => {
                println!(
                    "\n{}Dry run: no encoding or output file will be created. Initial candidate: {initial}. Estimated quality search selection: {selected} (up to {max_attempts} attempts, sizes estimated).\n\n{}FFmpeg arguments:\n{}ffmpeg {}",
                    self.indent(),
                    self.indent(),
                    self.indent(),
                    args.iter()
                        .map(|s| format!("{:?}", s))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
        }
    }

    fn start_bar(&mut self, attempt: usize, max_attempts: usize, label: &str) {
        self.clear_bar();
        let bar = ProgressBar::new(1000);
        if let Ok(style) =
            ProgressStyle::with_template("{msg} [{bar:28.cyan/blue}] {percent}% • {elapsed}")
        {
            bar.set_style(style.progress_chars("█░"));
        }
        bar.set_message(format!("Attempt {attempt}/{max_attempts} • {label}"));
        self.bar_label = format!("Attempt {attempt}/{max_attempts} • {label}");
        bar.enable_steady_tick(Duration::from_millis(100));
        self.bar = Some(bar);
    }

    fn clear_bar(&mut self) {
        if let Some(bar) = self.bar.take() {
            bar.finish_and_clear();
        }
    }

    fn abandon(&mut self) {
        if let Some(bar) = self.bar.take() {
            bar.abandon();
        }
    }

    fn finish(&mut self, outcome: &JobOutcome) {
        self.clear_bar();
        if outcome.skipped || outcome.dry_run {
            return;
        }
        let Some(actual) = outcome.output_bytes else {
            return;
        };
        let reduction = if outcome.input_bytes > 0 {
            (1.0 - actual as f64 / outcome.input_bytes as f64).max(0.0) * 100.0
        } else {
            0.0
        };
        let quality = match (outcome.encoder, outcome.quality) {
            (Some(encoder), Some(quality)) => encoder.quality_label(quality),
            _ => "unknown quality".into(),
        };
        if self.batch {
            println!(
                "  ✔ {} → {} ({:.1}% smaller) in {}\n    Saved to: {}",
                prompts::human_size(outcome.input_bytes),
                prompts::human_size(actual),
                reduction,
                prompts::duration(outcome.elapsed.as_secs_f64()),
                self.output.display()
            );
        } else {
            println!(
                "\n✔ Best candidate found under {} ({})\n\nOriginal:    {}\nOutput:      {}\nReduction:   {:.1}%\nTime:        {}\n\nSaved to:\n{}",
                prompts::human_size(outcome.target_bytes),
                quality,
                prompts::human_size(outcome.input_bytes),
                prompts::human_size(actual),
                reduction,
                prompts::duration(outcome.elapsed.as_secs_f64()),
                self.output.display()
            );
        }
    }
}
