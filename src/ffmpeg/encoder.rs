use crate::error::AppError;
use anyhow::Result;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::{Command, Stdio};

/// Quality scale shared by every encoder. Higher values mean more compression.
pub const MIN_QUALITY: u8 = 18;
pub const MAX_QUALITY: u8 = 51;
const PROBE_QUALITY: u8 = (MIN_QUALITY + MAX_QUALITY) / 2;
const VAAPI_DEVICE: &str = "/dev/dri/renderD128";

/// SVT-AV1 preset for software AV1: fast enough for interactive use while
/// keeping most of the efficiency.
const SVT_AV1_PRESET: &str = "8";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum Codec {
    /// H.264 / AVC, the most compatible choice.
    #[value(name = "h264", alias = "avc")]
    H264,
    /// H.265 / HEVC, smaller files but less compatible.
    #[value(alias = "h265")]
    Hevc,
    /// AV1, the most efficient codec, with the least playback support.
    #[value(alias = "av01")]
    Av1,
}

impl Codec {
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum EncoderChoice {
    /// Pick a usable hardware encoder, falling back to software.
    Auto,
    /// Use the software encoder (libx264, libx265, or libsvtav1).
    Software,
    /// Use Apple VideoToolbox.
    #[value(name = "videotoolbox", alias = "h264_videotoolbox", alias = "vt")]
    VideoToolbox,
    /// Use NVIDIA NVENC.
    #[value(alias = "h264_nvenc")]
    Nvenc,
    /// Use Intel Quick Sync.
    #[value(alias = "h264_qsv")]
    Qsv,
    /// Use AMD AMF.
    #[value(alias = "h264_amf")]
    Amf,
    /// Use VA-API (Linux).
    #[value(alias = "h264_vaapi")]
    Vaapi,
    /// Use Android MediaCodec hardware encoding.
    #[value(
        name = "mediacodec",
        alias = "media-codec",
        alias = "h264_mediacodec",
        alias = "mc"
    )]
    MediaCodec,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoEncoder {
    Software,
    VideoToolbox,
    Nvenc,
    Qsv,
    Amf,
    Vaapi,
    MediaCodec,
}

impl EncoderChoice {
    fn encoder(self) -> VideoEncoder {
        match self {
            Self::Auto => unreachable!("auto is resolved before an encoder is chosen"),
            Self::Software => VideoEncoder::Software,
            Self::VideoToolbox => VideoEncoder::VideoToolbox,
            Self::Nvenc => VideoEncoder::Nvenc,
            Self::Qsv => VideoEncoder::Qsv,
            Self::Amf => VideoEncoder::Amf,
            Self::Vaapi => VideoEncoder::Vaapi,
            Self::MediaCodec => VideoEncoder::MediaCodec,
        }
    }
}

impl VideoEncoder {
    pub fn ffmpeg_name(self, codec: Codec) -> &'static str {
        match (self, codec) {
            (Self::Software, Codec::H264) => "libx264",
            (Self::Software, Codec::Hevc) => "libx265",
            (Self::VideoToolbox, Codec::H264) => "h264_videotoolbox",
            (Self::VideoToolbox, Codec::Hevc) => "hevc_videotoolbox",
            (Self::Nvenc, Codec::H264) => "h264_nvenc",
            (Self::Nvenc, Codec::Hevc) => "hevc_nvenc",
            (Self::Qsv, Codec::H264) => "h264_qsv",
            (Self::Qsv, Codec::Hevc) => "hevc_qsv",
            (Self::Amf, Codec::H264) => "h264_amf",
            (Self::Amf, Codec::Hevc) => "hevc_amf",
            (Self::Vaapi, Codec::H264) => "h264_vaapi",
            (Self::Vaapi, Codec::Hevc) => "hevc_vaapi",
            (Self::MediaCodec, Codec::H264) => "h264_mediacodec",
            (Self::MediaCodec, Codec::Hevc) => "hevc_mediacodec",
            (Self::Software, Codec::Av1) => "libsvtav1",
            (Self::VideoToolbox, Codec::Av1) => "av1_videotoolbox",
            (Self::Nvenc, Codec::Av1) => "av1_nvenc",
            (Self::Qsv, Codec::Av1) => "av1_qsv",
            (Self::Amf, Codec::Av1) => "av1_amf",
            (Self::Vaapi, Codec::Av1) => "av1_vaapi",
            (Self::MediaCodec, Codec::Av1) => "av1_mediacodec",
        }
    }

    pub fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }

    pub fn describe(self, codec: Codec) -> String {
        format!(
            "{} ({}, {})",
            self.ffmpeg_name(codec),
            if self.is_hardware() {
                "hardware"
            } else {
                "software"
            },
            codec.label()
        )
    }

    /// Human-readable label for a value on the shared quality scale.
    pub fn quality_label(self, quality: u8) -> String {
        match self {
            Self::Software => format!("CRF {quality}"),
            Self::VideoToolbox => format!("q:v {}", videotoolbox_quality(quality)),
            Self::Nvenc => format!("CQ {quality}"),
            Self::Qsv => format!("ICQ {quality}"),
            Self::Amf | Self::Vaapi => format!("QP {quality}"),
            Self::MediaCodec => format!("Q {quality}"),
        }
    }

    /// Options that must appear before `-i`.
    pub fn input_args(self) -> Vec<String> {
        match self {
            Self::Vaapi => vec!["-vaapi_device".into(), VAAPI_DEVICE.into()],
            _ => Vec::new(),
        }
    }

    /// Video filter chain for optional downscaling. VA-API also needs its
    /// frames uploaded to the hardware surface.
    pub fn video_filter(self, scale: Option<(u32, u32)>) -> Option<String> {
        let scale = scale.map(|(width, height)| format!("scale={width}:{height}"));
        match self {
            Self::Vaapi => Some(match scale {
                Some(scale) => format!("{scale},format=nv12,hwupload"),
                None => "format=nv12,hwupload".into(),
            }),
            _ => scale,
        }
    }

    /// Video codec and rate-control options for a value on the shared quality
    /// scale. Every encoder maps higher values to smaller output.
    pub fn video_args(self, codec: Codec, quality: u8, video_bitrate: u64) -> Vec<String> {
        let quality_value = quality.clamp(MIN_QUALITY, MAX_QUALITY);
        let quality = quality_value.to_string();
        let mut args: Vec<String> = Vec::new();
        macro_rules! add {
            ($($arg:expr),+ $(,)?) => {
                args.extend([$($arg),+].map(str::to_owned))
            };
        }
        match self {
            Self::Software => {
                add!(
                    "-c:v",
                    self.ffmpeg_name(codec),
                    "-preset",
                    match codec {
                        Codec::Av1 => SVT_AV1_PRESET,
                        Codec::H264 | Codec::Hevc => "medium",
                    },
                    "-crf"
                );
                args.push(quality);
                add!("-pix_fmt", "yuv420p");
            }
            Self::VideoToolbox => {
                let vt_quality =
                    videotoolbox_quality(quality.parse().unwrap_or(MAX_QUALITY)).to_string();
                add!(
                    "-c:v",
                    self.ffmpeg_name(codec),
                    "-q:v",
                    vt_quality.as_str(),
                    "-pix_fmt",
                    "yuv420p"
                );
            }
            Self::Nvenc => {
                add!(
                    "-c:v",
                    self.ffmpeg_name(codec),
                    "-preset",
                    "medium",
                    "-tune",
                    "hq",
                    "-rc",
                    "vbr",
                    "-cq"
                );
                args.push(quality);
                add!("-b:v", "0", "-pix_fmt", "yuv420p");
            }
            Self::Qsv => {
                add!(
                    "-c:v",
                    self.ffmpeg_name(codec),
                    "-preset",
                    "medium",
                    "-global_quality"
                );
                args.push(quality);
                add!("-pix_fmt", "yuv420p");
            }
            Self::Amf => {
                add!("-c:v", self.ffmpeg_name(codec), "-rc", "cqp", "-qp_i");
                args.push(quality.clone());
                add!("-qp_p");
                args.push(quality.clone());
                if codec == Codec::H264 {
                    add!("-qp_b");
                    args.push(quality);
                }
                add!("-pix_fmt", "yuv420p");
            }
            Self::Vaapi => {
                add!("-c:v", self.ffmpeg_name(codec), "-qp");
                args.push(quality);
            }
            Self::MediaCodec => {
                let bitrate = mediacodec_bitrate(video_bitrate, quality_value).to_string();
                add!(
                    "-c:v",
                    self.ffmpeg_name(codec),
                    "-b:v",
                    bitrate.as_str(),
                    "-pix_fmt",
                    "nv12",
                    "-g",
                    "60"
                );
            }
        }
        if codec == Codec::Hevc {
            add!("-tag:v", "hvc1");
        }
        args
    }

    fn is_available(self, codec: Codec, encoder_list: &str) -> bool {
        encoder_list
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(self.ffmpeg_name(codec)))
    }

    /// Try a one-frame encode so auto-detection does not pick an encoder that
    /// is compiled in but unusable on this machine or input.
    fn probe(
        self,
        codec: Codec,
        input: &Path,
        scale: Option<(u32, u32)>,
    ) -> std::result::Result<(), String> {
        let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-loglevel", "error"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        args.extend(self.input_args());
        args.push("-i".into());
        args.push(input.display().to_string());
        args.extend(
            ["-map", "0:v:0", "-frames:v", "1"]
                .into_iter()
                .map(str::to_owned),
        );
        if let Some(filter) = self.video_filter(scale) {
            args.extend(["-vf".into(), filter]);
        }
        args.extend(self.video_args(codec, PROBE_QUALITY, 2_000_000));
        args.extend(
            ["-an", "-sn", "-dn", "-f", "null", "-"]
                .into_iter()
                .map(str::to_owned),
        );
        let output = Command::new("ffmpeg")
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        let details: Vec<_> = stderr
            .lines()
            .filter(|line| !line.trim().is_empty())
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        if details.is_empty() {
            Err("FFmpeg exited with an error".into())
        } else {
            Err(details.join(" | "))
        }
    }
}

fn videotoolbox_quality(quality: u8) -> u8 {
    let quality = quality.clamp(MIN_QUALITY, MAX_QUALITY);
    ((MAX_QUALITY - quality) as u16 * 100 / (MAX_QUALITY - MIN_QUALITY) as u16) as u8
}

/// MediaCodec takes a target bitrate instead of a CRF. The quality scale maps
/// onto the plan's video budget: every six steps halves or doubles it.
fn mediacodec_bitrate(video_bitrate: u64, quality: u8) -> u64 {
    let center = f64::from(MIN_QUALITY + MAX_QUALITY) / 2.0;
    let steps = (center - f64::from(quality)) / 6.0;
    (video_bitrate as f64 * 2f64.powf(steps)).clamp(100_000.0, 100_000_000.0) as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    MacOs,
    Windows,
    Linux,
    Android,
    Other,
}

fn current_platform() -> Platform {
    if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(target_os = "windows") {
        Platform::Windows
    } else if cfg!(target_os = "linux") {
        Platform::Linux
    } else if cfg!(target_os = "android") {
        Platform::Android
    } else {
        Platform::Other
    }
}

fn auto_candidates(platform: Platform) -> &'static [VideoEncoder] {
    match platform {
        Platform::MacOs => &[VideoEncoder::VideoToolbox],
        Platform::Windows => &[VideoEncoder::Nvenc, VideoEncoder::Qsv, VideoEncoder::Amf],
        Platform::Linux => &[
            VideoEncoder::Nvenc,
            VideoEncoder::Qsv,
            VideoEncoder::Vaapi,
            VideoEncoder::Amf,
        ],
        Platform::Android => &[VideoEncoder::MediaCodec],
        Platform::Other => &[],
    }
}

fn encoder_list() -> Result<String> {
    let output = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow::Error::from(AppError::FfmpegMissing)
            } else {
                anyhow::Error::from(error).context("could not list FFmpeg encoders")
            }
        })?;
    if !output.status.success() {
        return Err(AppError::Unsupported("ffmpeg could not list its encoders".into()).into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selection {
    pub codec: Codec,
    pub encoder: VideoEncoder,
    pub notice: Option<String>,
}

/// Resolve a CLI encoder choice. Hardware choices are probed with a one-frame
/// encode unless `probe` is false (dry runs do not encode anything). When HEVC
/// cannot be encoded, resolution is retried with H.264.
pub fn resolve(
    choice: EncoderChoice,
    codec: Codec,
    input: &Path,
    probe: bool,
    scale: Option<(u32, u32)>,
) -> Result<Selection> {
    let encoders = encoder_list()?;
    resolve_with_encoders(choice, codec, input, probe, scale, &encoders)
}

fn resolve_with_encoders(
    choice: EncoderChoice,
    codec: Codec,
    input: &Path,
    probe: bool,
    scale: Option<(u32, u32)>,
    encoders: &str,
) -> Result<Selection> {
    match resolve_codec(choice, codec, input, probe, scale, encoders) {
        Ok(selection) => Ok(selection),
        Err(error) if codec == Codec::Hevc => {
            let fallback =
                resolve_codec(choice, Codec::H264, input, probe, scale, encoders).map_err(
                    |fallback_error| {
                        fallback_error.context(format!(
                            "HEVC encoding is unavailable ({error:#}), and the H.264 fallback also failed"
                        ))
                    },
                )?;
            let mut notice = "HEVC encoding is unavailable; falling back to H.264.".to_string();
            if let Some(fallback_notice) = fallback.notice {
                notice.push(' ');
                notice.push_str(&fallback_notice);
            }
            Ok(Selection {
                codec: Codec::H264,
                encoder: fallback.encoder,
                notice: Some(notice),
            })
        }
        Err(error) => Err(error),
    }
}

fn resolve_codec(
    choice: EncoderChoice,
    codec: Codec,
    input: &Path,
    probe: bool,
    scale: Option<(u32, u32)>,
    encoders: &str,
) -> Result<Selection> {
    if choice == EncoderChoice::Auto {
        for &encoder in auto_candidates(current_platform()) {
            if !encoder.is_available(codec, encoders) {
                continue;
            }
            if !probe || encoder.probe(codec, input, scale).is_ok() {
                return Ok(Selection {
                    codec,
                    encoder,
                    notice: None,
                });
            }
        }
        if VideoEncoder::Software.is_available(codec, encoders) {
            return Ok(Selection {
                codec,
                encoder: VideoEncoder::Software,
                notice: Some(format!(
                    "no usable hardware {} encoder was found; using {}",
                    codec.label(),
                    VideoEncoder::Software.ffmpeg_name(codec)
                )),
            });
        }
        return Err(AppError::NoEncoder.into());
    }

    let encoder = choice.encoder();
    if !encoder.is_available(codec, encoders) {
        return Err(AppError::EncoderUnavailable(encoder.ffmpeg_name(codec).into()).into());
    }
    if probe && encoder.is_hardware() {
        encoder
            .probe(codec, input, scale)
            .map_err(|details| AppError::EncoderFailed {
                encoder: encoder.ffmpeg_name(codec).into(),
                details,
            })?;
    }
    Ok(Selection {
        codec,
        encoder,
        notice: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "Encoders:\n V..... = Video\n ------\n V....D libx264              H.264\n V....D libx265              H.265\n V....D h264_videotoolbox    VideoToolbox H.264\n V....D hevc_videotoolbox    VideoToolbox H.265\n V....D h264_nvenc           NVIDIA NVENC H.264\n V....D hevc_nvenc           NVIDIA NVENC H.265\n V....D h264_qsv             QSV H.264\n V....D hevc_qsv             QSV H.265\n V....D h264_amf             AMD AMF H.264\n V....D hevc_amf             AMD AMF H.265\n V....D h264_vaapi           VAAPI H.264\n V....D hevc_vaapi           VAAPI H.265\n";

    const H264_ONLY: &str = "Encoders:\n V..... = Video\n ------\n V....D libx264              H.264\n V....D h264_videotoolbox    VideoToolbox H.264\n V....D h264_nvenc           NVIDIA NVENC H.264\n V....D h264_qsv             QSV H.264\n V....D h264_amf             AMD AMF H.264\n V....D h264_vaapi           VAAPI H.264\n";

    #[test]
    fn detects_encoders_by_exact_name_and_codec() {
        for encoder in [
            VideoEncoder::Software,
            VideoEncoder::VideoToolbox,
            VideoEncoder::Nvenc,
            VideoEncoder::Qsv,
            VideoEncoder::Amf,
            VideoEncoder::Vaapi,
        ] {
            assert!(encoder.is_available(Codec::H264, LIST), "{encoder:?}");
            assert!(encoder.is_available(Codec::Hevc, LIST), "{encoder:?}");
        }
        assert!(!VideoEncoder::Nvenc.is_available(Codec::H264, "V....D libx264"));
        assert!(!VideoEncoder::Software.is_available(Codec::Hevc, "V....D libx264"));
        assert!(!VideoEncoder::Software.is_available(Codec::Hevc, "V....D libx265_extra"));
    }

    #[test]
    fn codec_choices_map_to_the_expected_ffmpeg_names() {
        assert_eq!(VideoEncoder::Software.ffmpeg_name(Codec::H264), "libx264");
        assert_eq!(VideoEncoder::Software.ffmpeg_name(Codec::Hevc), "libx265");
        assert_eq!(
            VideoEncoder::VideoToolbox.ffmpeg_name(Codec::Hevc),
            "hevc_videotoolbox"
        );
        assert_eq!(VideoEncoder::Nvenc.ffmpeg_name(Codec::Hevc), "hevc_nvenc");
        assert_eq!(VideoEncoder::Qsv.ffmpeg_name(Codec::Hevc), "hevc_qsv");
        assert_eq!(VideoEncoder::Amf.ffmpeg_name(Codec::Hevc), "hevc_amf");
        assert_eq!(VideoEncoder::Vaapi.ffmpeg_name(Codec::Hevc), "hevc_vaapi");
    }

    #[test]
    fn videotoolbox_quality_inverts_the_shared_scale() {
        assert_eq!(videotoolbox_quality(MIN_QUALITY), 100);
        assert_eq!(videotoolbox_quality((MIN_QUALITY + MAX_QUALITY) / 2), 51);
        assert_eq!(videotoolbox_quality(MAX_QUALITY), 0);
        assert_eq!(videotoolbox_quality(0), 100);
        assert_eq!(videotoolbox_quality(255), 0);
    }

    #[test]
    fn every_encoder_emits_quality_controls_and_pixel_format() {
        for codec in [Codec::H264, Codec::Hevc] {
            for encoder in [
                VideoEncoder::Software,
                VideoEncoder::VideoToolbox,
                VideoEncoder::Nvenc,
                VideoEncoder::Qsv,
                VideoEncoder::Amf,
            ] {
                let args = encoder.video_args(codec, 34, 2_000_000);
                assert_eq!(args[0], "-c:v");
                assert_eq!(args[1], encoder.ffmpeg_name(codec));
                assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));
            }
        }
        assert!(
            VideoEncoder::Software
                .video_args(Codec::H264, 29, 2_000_000)
                .windows(2)
                .any(|pair| pair == ["-crf", "29"])
        );
        assert!(
            VideoEncoder::Nvenc
                .video_args(Codec::H264, 29, 2_000_000)
                .windows(2)
                .any(|pair| pair == ["-cq", "29"])
        );
        assert!(
            VideoEncoder::Qsv
                .video_args(Codec::H264, 29, 2_000_000)
                .windows(2)
                .any(|pair| pair == ["-global_quality", "29"])
        );
        assert!(
            VideoEncoder::Amf
                .video_args(Codec::H264, 29, 2_000_000)
                .windows(2)
                .any(|pair| pair == ["-qp_i", "29"])
        );
    }

    #[test]
    fn hevc_outputs_are_tagged_hvc1_and_amf_skips_absent_b_frames() {
        for encoder in [
            VideoEncoder::Software,
            VideoEncoder::VideoToolbox,
            VideoEncoder::Nvenc,
            VideoEncoder::Qsv,
            VideoEncoder::Amf,
            VideoEncoder::Vaapi,
        ] {
            let args = encoder.video_args(Codec::Hevc, 30, 2_000_000);
            assert!(
                args.windows(2).any(|pair| pair == ["-tag:v", "hvc1"]),
                "{encoder:?}"
            );
        }
        let amf = VideoEncoder::Amf.video_args(Codec::Hevc, 30, 2_000_000);
        assert!(amf.windows(2).any(|pair| pair == ["-qp_i", "30"]));
        assert!(amf.windows(2).any(|pair| pair == ["-qp_p", "30"]));
        assert!(!amf.contains(&"-qp_b".to_string()));
        assert!(
            VideoEncoder::Amf
                .video_args(Codec::H264, 30, 2_000_000)
                .contains(&"-qp_b".to_string())
        );
    }

    #[test]
    fn vaapi_uploads_frames_and_skips_yuv420p_pix_fmt() {
        for codec in [Codec::H264, Codec::Hevc] {
            let encoder = VideoEncoder::Vaapi;
            assert_eq!(
                encoder.input_args(),
                ["-vaapi_device", "/dev/dri/renderD128"]
            );
            assert_eq!(
                encoder.video_filter(None).as_deref(),
                Some("format=nv12,hwupload")
            );
            assert_eq!(
                encoder.video_filter(Some((1920, 1080))).as_deref(),
                Some("scale=1920:1080,format=nv12,hwupload")
            );
            let args = encoder.video_args(codec, 29, 2_000_000);
            assert!(
                args.windows(2)
                    .any(|pair| pair == ["-c:v", encoder.ffmpeg_name(codec)])
            );
            assert!(args.windows(2).any(|pair| pair == ["-qp", "29"]));
            assert!(!args.contains(&"yuv420p".to_string()));
        }
    }

    #[test]
    fn downscale_filter_is_emitted_for_software_and_hardware_encoders() {
        assert_eq!(VideoEncoder::Software.video_filter(None), None);
        assert_eq!(
            VideoEncoder::Software
                .video_filter(Some((1920, 1080)))
                .as_deref(),
            Some("scale=1920:1080")
        );
        assert_eq!(
            VideoEncoder::VideoToolbox
                .video_filter(Some((1280, 720)))
                .as_deref(),
            Some("scale=1280:720")
        );
    }

    #[test]
    fn hardware_quality_labels_show_effective_parameters() {
        assert_eq!(VideoEncoder::Software.quality_label(30), "CRF 30");
        assert_eq!(
            VideoEncoder::VideoToolbox.quality_label(MIN_QUALITY),
            "q:v 100"
        );
        assert_eq!(
            VideoEncoder::VideoToolbox.quality_label(MAX_QUALITY),
            "q:v 0"
        );
        assert_eq!(VideoEncoder::Nvenc.quality_label(30), "CQ 30");
        assert_eq!(VideoEncoder::Qsv.quality_label(30), "ICQ 30");
        assert_eq!(VideoEncoder::Amf.quality_label(30), "QP 30");
    }

    #[test]
    fn auto_prefers_platform_appropriate_hardware() {
        assert_eq!(
            auto_candidates(Platform::MacOs),
            [VideoEncoder::VideoToolbox]
        );
        assert_eq!(
            auto_candidates(Platform::Windows),
            [VideoEncoder::Nvenc, VideoEncoder::Qsv, VideoEncoder::Amf]
        );
        assert_eq!(
            auto_candidates(Platform::Linux),
            [
                VideoEncoder::Nvenc,
                VideoEncoder::Qsv,
                VideoEncoder::Vaapi,
                VideoEncoder::Amf
            ]
        );
    }

    #[test]
    fn available_hevc_is_used_without_falling_back() {
        for choice in [
            EncoderChoice::Software,
            EncoderChoice::VideoToolbox,
            EncoderChoice::Nvenc,
            EncoderChoice::Qsv,
            EncoderChoice::Amf,
            EncoderChoice::Vaapi,
        ] {
            let selection =
                resolve_with_encoders(choice, Codec::Hevc, Path::new("in.mp4"), false, None, LIST)
                    .unwrap();
            assert_eq!(selection.codec, Codec::Hevc, "{choice:?}");
            assert!(selection.notice.is_none(), "{choice:?}");
        }
    }

    #[test]
    fn unavailable_hevc_falls_back_to_the_same_h264_encoder() {
        for choice in [
            EncoderChoice::Software,
            EncoderChoice::VideoToolbox,
            EncoderChoice::Nvenc,
            EncoderChoice::Qsv,
            EncoderChoice::Amf,
            EncoderChoice::Vaapi,
        ] {
            let selection = resolve_with_encoders(
                choice,
                Codec::Hevc,
                Path::new("in.mp4"),
                false,
                None,
                H264_ONLY,
            )
            .unwrap();
            assert_eq!(selection.codec, Codec::H264, "{choice:?}");
            assert_eq!(selection.encoder, choice.encoder(), "{choice:?}");
            assert!(
                selection.notice.unwrap().contains("falling back to H.264"),
                "{choice:?}"
            );
        }
    }

    #[test]
    fn auto_hevc_falls_back_to_auto_h264() {
        let selection = resolve_with_encoders(
            EncoderChoice::Auto,
            Codec::Hevc,
            Path::new("in.mp4"),
            false,
            None,
            H264_ONLY,
        )
        .unwrap();
        assert_eq!(selection.codec, Codec::H264);
        assert!(selection.encoder.is_hardware());
        assert!(selection.notice.unwrap().contains("falling back to H.264"));
    }

    #[test]
    fn fallback_failure_reports_both_codecs() {
        let error = resolve_with_encoders(
            EncoderChoice::Software,
            Codec::Hevc,
            Path::new("in.mp4"),
            false,
            None,
            "",
        )
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("HEVC encoding is unavailable"),
            "{message}"
        );
        assert!(message.contains("H.264 fallback also failed"), "{message}");
    }
    const AV1_LIST: &str = "Encoders:\n V..... = Video\n ------\n V....D libsvtav1           AV1 (SVT-AV1)\n";

    #[test]
    fn software_av1_uses_svt_preset_and_crf() {
        let args = VideoEncoder::Software.video_args(Codec::Av1, 29, 2_000_000);
        assert_eq!(args[0], "-c:v");
        assert_eq!(args[1], "libsvtav1");
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-preset", SVT_AV1_PRESET])
        );
        assert!(args.windows(2).any(|pair| pair == ["-crf", "29"]));
        assert!(args.windows(2).any(|pair| pair == ["-pix_fmt", "yuv420p"]));
    }

    #[test]
    fn software_av1_resolves_and_does_not_fall_back_to_h264() {
        let selection = resolve_with_encoders(
            EncoderChoice::Software,
            Codec::Av1,
            Path::new("in.mp4"),
            false,
            None,
            AV1_LIST,
        )
        .unwrap();
        assert_eq!(selection.codec, Codec::Av1);
        assert_eq!(selection.encoder, VideoEncoder::Software);
        assert!(selection.notice.is_none());

        let error = resolve_with_encoders(
            EncoderChoice::Software,
            Codec::Av1,
            Path::new("in.mp4"),
            false,
            None,
            H264_ONLY,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("libsvtav1"));
    }
}
