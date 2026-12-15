use crate::ffmpeg::encoder::{Codec, EncoderChoice};
use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    name = "fp",
    version,
    about = "A simple media compressor with a CLI and local GUI, powered by FFmpeg.",
    after_help = "Examples:\n  fp compress video.mp4\n  fp compress video.mp4 --size 8mb\n  fp compress video.mp4 --size 50%\n  fp compress video.mp4 --size 8mb -o small.mp4\n  fp compress video.mp4 --size 8mb --dry-run\n  fp compress video.mp4 --size 8mb --downscale 1080p\n  fp compress a.mp4 b.mp4 --size 8mb -o compressed/\n  fp compress video.mp4 --size 8mb --encoder auto\n  fp compress video.mp4 --size 8mb --codec hevc --encoder auto\n  fp gui"
)]
pub struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    Compress {
        #[arg(required = true, num_args = 1..)]
        inputs: Vec<PathBuf>,
        /// Maximum output size: bytes (25mb) or a percentage of each input (50%).
        #[arg(long, short = 's', value_name = "SIZE")]
        size: Option<String>,
        #[arg(short, long)]
        output: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long, short)]
        verbose: bool,
        #[arg(long)]
        force: bool,
        /// Output video codec. HEVC falls back to H.264 when unavailable.
        #[arg(long, value_enum, default_value = "hevc")]
        codec: Codec,
        /// Downscale so the short side is at most this value (1080p: 1920x1080
        /// landscape, 1080x1920 portrait). Never upscales.
        #[arg(long, value_name = "SHORT_SIDE", value_parser = parse_downscale)]
        downscale: Option<u32>,
        /// Video encoder. "auto" picks a usable hardware encoder.
        #[arg(long, value_enum, default_value = "auto")]
        encoder: EncoderChoice,
    },
    #[cfg(not(target_os = "android"))]
    /// Open the native batch GUI.
    Gui {
        /// Files to add to the queue when the window opens.
        #[arg(value_name = "INPUT")]
        inputs: Vec<PathBuf>,
        /// Initial maximum size: bytes (25mb) or a percentage of each input (50%).
        #[arg(long, short = 's', value_name = "SIZE")]
        size: Option<String>,
        /// Start compressing immediately with the initial settings.
        #[arg(long)]
        start: bool,
    },
    /// Print a shell completion script for fp.
    Completions {
        shell: clap_complete::Shell,
    },
}

fn parse_downscale(input: &str) -> Result<u32, String> {
    let value = input.trim().trim_end_matches(['p', 'P']);
    let height: u32 = value
        .parse()
        .map_err(|_| format!("invalid resolution '{input}'. Try 1080p or 720p"))?;
    if !(240..=4320).contains(&height) {
        return Err(format!(
            "resolution must be between 240p and 4320p, got '{input}'"
        ));
    }
    Ok(height)
}

pub fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::Compress {
            inputs,
            size,
            output,
            dry_run,
            verbose,
            force,
            codec,
            encoder,
            downscale,
        } => crate::commands::compress::run(
            inputs,
            crate::commands::compress::CompressOptions {
                size,
                output,
                dry_run,
                verbose,
                force,
                codec,
                encoder,
                downscale,
            },
        ),
        #[cfg(not(target_os = "android"))]
        Commands::Gui {
            inputs,
            size,
            start,
        } => crate::gui::run(inputs, size, start),
        Commands::Completions { shell } => {
            let mut command = <Cli as clap::CommandFactory>::command();
            clap_complete::generate(shell, &mut command, "fp", &mut std::io::stdout());
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_completions_and_short_size_flag() {
        assert!(Cli::try_parse_from(["fp", "completions", "bash"]).is_ok());
        let cli = Cli::try_parse_from(["fp", "compress", "video.mp4", "-s", "25mb"]).unwrap();
        match cli.command {
            Commands::Compress { size, .. } => assert_eq!(size.as_deref(), Some("25mb")),
            _ => panic!("expected compress command"),
        }
    }

    #[test]
    fn parses_downscale_heights() {
        assert_eq!(parse_downscale("1080p").unwrap(), 1080);
        assert_eq!(parse_downscale("1080P").unwrap(), 1080);
        assert_eq!(parse_downscale(" 720p ").unwrap(), 720);
        assert_eq!(parse_downscale("1080").unwrap(), 1080);
        assert_eq!(parse_downscale("4320p").unwrap(), 4320);
        for invalid in ["", "4k", "1080i", "0", "239", "4321", "p"] {
            assert!(parse_downscale(invalid).is_err(), "{invalid}");
        }
    }
}
