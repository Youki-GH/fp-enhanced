use thiserror::Error;

#[derive(Debug, Error)]
pub enum AppError {
    #[error("input file does not exist: {0}")]
    MissingInput(String),
    #[error(
        "FFmpeg was not found. Install it with `brew install ffmpeg` (macOS), `sudo apt install ffmpeg` (Ubuntu/Debian), or `sudo dnf install ffmpeg` (Fedora)."
    )]
    FfmpegMissing,
    #[error("ffprobe was not found. Install FFmpeg; it includes ffprobe.")]
    FfprobeMissing,
    #[error("no video stream was found in this file")]
    NoVideo,
    #[error("output file already exists: {0}")]
    OutputExists(String),
    #[error("could not analyze this media file: {0}")]
    Unsupported(String),
    #[error(
        "{0} is not available in this FFmpeg build. Try --codec h264, or --encoder auto to pick an available hardware encoder for this codec."
    )]
    EncoderUnavailable(String),
    #[error(
        "{encoder} could not encode this input ({details}). Try --encoder software or --codec h264."
    )]
    EncoderFailed { encoder: String, details: String },
    #[error(
        "no usable video encoder was found in this FFmpeg build. Install FFmpeg with libx264/libx265 or a supported hardware encoder, or try --codec h264."
    )]
    NoEncoder,
    #[error("cancelled")]
    Cancelled,
}
