use crate::ffmpeg::encoder::{Codec, MAX_QUALITY, MIN_QUALITY, VideoEncoder};
use crate::probe::ffprobe::Probe;
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

pub const MAX_ATTEMPTS: usize = 5;
pub(crate) const SIZE_HEADROOM: f64 = 0.88;
const DEFAULT_AUDIO_BITRATE: u64 = 96_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeTarget {
    Bytes(u64),
    /// A share of each input file: `value / scale` percent (50% = 50/1).
    Percent {
        value: u64,
        scale: u64,
    },
}

impl SizeTarget {
    /// Resolve to a byte limit for one input file.
    pub fn resolve(self, input_bytes: u64) -> u64 {
        match self {
            Self::Bytes(bytes) => bytes,
            Self::Percent { value, scale } => {
                let bytes = input_bytes as u128 * value as u128 / (scale as u128 * 100);
                bytes.clamp(1, u64::MAX as u128) as u64
            }
        }
    }
}

pub fn parse_size(input: &str) -> Result<u64> {
    let value = input.trim().to_ascii_lowercase();
    let split = value
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(value.len());
    let number = &value[..split];
    let unit = value[split..].trim();
    let multiplier: u128 = match unit {
        "b" | "byte" | "bytes" => 1,
        "k" | "kb" => 1_000,
        "m" | "mb" => 1_000_000,
        "g" | "gb" => 1_000_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        _ => bail!("invalid target size '{input}'. Use B, KB, MB, or GB"),
    };
    let (numerator, scale) = decimal_parts(number).ok_or_else(|| {
        anyhow::anyhow!("invalid target size '{input}'. Try 8 MB, 500 KB, or 1.5 GB")
    })?;
    let numerator = numerator
        .checked_mul(multiplier)
        .ok_or_else(|| anyhow::anyhow!("target size '{input}' is too large"))?;
    let bytes = numerator / scale;
    if bytes == 0 || bytes > u64::MAX as u128 {
        bail!(
            "target size '{input}' must be between 1 byte and {} bytes",
            u64::MAX
        );
    }
    Ok(bytes as u64)
}

/// Parse an absolute size (`25mb`) or a percentage of each input (`50%`).
pub fn parse_target(input: &str) -> Result<SizeTarget> {
    let value = input.trim();
    let Some(number) = value.strip_suffix('%') else {
        return parse_size(value).map(SizeTarget::Bytes);
    };
    let (numerator, scale) = decimal_parts(number.trim()).ok_or_else(|| {
        anyhow::anyhow!("invalid maximum size '{input}'. Try 50%, 25 MB, or 1.5 GB")
    })?;
    let limit = scale
        .checked_mul(100)
        .ok_or_else(|| anyhow::anyhow!("maximum size '{input}' has too many digits"))?;
    if numerator == 0 {
        bail!("maximum size '{input}' must be greater than 0%");
    }
    if numerator > limit {
        bail!("maximum size '{input}' must be at most 100%");
    }
    let value = u64::try_from(numerator)
        .map_err(|_| anyhow::anyhow!("maximum size '{input}' has too many digits"))?;
    let scale = u64::try_from(scale)
        .map_err(|_| anyhow::anyhow!("maximum size '{input}' has too many digits"))?;
    Ok(SizeTarget::Percent { value, scale })
}

/// Split a decimal like `12.5` into `(125, 10)`: the value is numerator / scale.
fn decimal_parts(number: &str) -> Option<(u128, u128)> {
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if number.matches('.').count() > 1
        || (!whole.is_empty() && !whole.bytes().all(|b| b.is_ascii_digit()))
        || !fraction.bytes().all(|b| b.is_ascii_digit())
        || (whole.is_empty() && fraction.is_empty())
    {
        return None;
    }
    let scale = 10_u128.checked_pow(fraction.len() as u32)?;
    let whole = if whole.is_empty() {
        0
    } else {
        whole.parse::<u128>().ok()?
    };
    let fractional = if fraction.is_empty() {
        0
    } else {
        fraction.parse::<u128>().ok()?
    };
    Some((whole.checked_mul(scale)?.checked_add(fractional)?, scale))
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub duration: f64,
    pub target_bytes: u64,
    pub audio_bitrate: u64,
    pub estimated_video_bitrate: u64,
    pub quality: QualityEstimate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityLevel {
    VeryLow,
    Low,
    Good,
    VeryGood,
}

impl QualityLevel {
    pub fn label(self) -> &'static str {
        match self {
            Self::VeryLow => "Very low",
            Self::Low => "Low",
            Self::Good => "Good",
            Self::VeryGood => "Very good",
        }
    }
}

#[derive(Debug, Clone)]
pub struct QualityEstimate {
    pub level: QualityLevel,
    pub recommendations: [u64; 3],
}

#[derive(Debug)]
pub struct QualitySearch {
    target_bytes: u64,
    attempts: usize,
    best: Option<(u8, u64)>,
    samples: Vec<(u8, u64)>,
}

impl QualitySearch {
    pub fn new(target_bytes: u64) -> Self {
        Self {
            target_bytes,
            attempts: 0,
            best: None,
            samples: Vec::new(),
        }
    }

    pub fn next_quality(&self) -> Option<u8> {
        if self.attempts >= MAX_ATTEMPTS {
            None
        } else {
            let oversized = self
                .samples
                .iter()
                .filter(|(_, size)| *size > self.target_bytes)
                .max_by_key(|(quality, _)| *quality)
                .copied();
            let fitting = self
                .samples
                .iter()
                .filter(|(_, size)| *size <= self.target_bytes)
                .min_by_key(|(quality, _)| *quality)
                .copied();

            match (oversized, fitting) {
                (Some((over_quality, over_size)), Some((fit_quality, fit_size))) => {
                    let predicted = interpolate_quality(
                        (over_quality, over_size),
                        (fit_quality, fit_size),
                        self.target_bytes,
                    );
                    self.pick_untried(
                        over_quality.saturating_add(1),
                        fit_quality.saturating_sub(1),
                        predicted,
                    )
                }
                (Some(_), None) => {
                    let mut points: Vec<_> = self
                        .samples
                        .iter()
                        .filter(|(_, size)| *size > self.target_bytes)
                        .copied()
                        .collect();
                    points.sort_by_key(|(quality, _)| *quality);
                    let (base_quality, predicted) = if points.len() >= 2 {
                        let a = points[points.len() - 2];
                        let b = points[points.len() - 1];
                        (b.0, interpolate_quality(a, b, self.target_bytes))
                    } else {
                        let (quality, bytes) = points[0];
                        (
                            quality,
                            estimate_single_sample(quality, bytes, self.target_bytes),
                        )
                    };
                    if base_quality < MAX_QUALITY {
                        self.pick_untried(base_quality + 1, MAX_QUALITY, predicted)
                    } else {
                        None
                    }
                }
                (None, Some(_)) => {
                    let mut points: Vec<_> = self
                        .samples
                        .iter()
                        .filter(|(_, size)| *size <= self.target_bytes)
                        .copied()
                        .collect();
                    points.sort_by_key(|(quality, _)| *quality);
                    let (base_quality, predicted) = if points.len() >= 2 {
                        let a = points[0];
                        let b = points[1];
                        (a.0, interpolate_quality(a, b, self.target_bytes))
                    } else {
                        let (quality, bytes) = points[0];
                        (
                            quality,
                            estimate_single_sample(quality, bytes, self.target_bytes),
                        )
                    };
                    if base_quality > MIN_QUALITY {
                        self.pick_untried(MIN_QUALITY, base_quality - 1, predicted)
                    } else {
                        None
                    }
                }
                (None, None) => Some((MIN_QUALITY + MAX_QUALITY) / 2),
            }
        }
    }

    pub fn record(&mut self, quality: u8, output_bytes: u64) {
        if self.was_tested(quality) {
            return;
        }
        self.attempts += 1;
        self.samples.push((quality, output_bytes));
        if output_bytes <= self.target_bytes
            && self
                .best
                .is_none_or(|(best_quality, _)| quality < best_quality)
        {
            self.best = Some((quality, output_bytes));
        }
    }

    pub fn best(&self) -> Option<(u8, u64)> {
        self.best
    }
    pub fn attempts(&self) -> usize {
        self.attempts
    }

    fn was_tested(&self, quality: u8) -> bool {
        self.samples.iter().any(|(tested, _)| *tested == quality)
    }

    fn pick_untried(&self, low: u8, high: u8, preferred: Option<u8>) -> Option<u8> {
        if low > high {
            return None;
        }
        let preferred = preferred.unwrap_or((low + high) / 2).clamp(low, high);
        (low..=high)
            .filter(|quality| !self.was_tested(*quality))
            .min_by_key(|quality| quality.abs_diff(preferred))
    }
}

fn interpolate_quality(a: (u8, u64), b: (u8, u64), target: u64) -> Option<u8> {
    if a.0 == b.0 || a.1 == 0 || b.1 == 0 || target == 0 {
        return None;
    }
    let start = (a.1 as f64).ln();
    let end = (b.1 as f64).ln();
    let target = (target as f64).ln();
    let fraction = (target - start) / (end - start);
    let estimate = a.0 as f64 + fraction * (b.0 as f64 - a.0 as f64);
    (estimate.is_finite() && estimate >= MIN_QUALITY as f64 && estimate <= MAX_QUALITY as f64)
        .then_some(estimate.round() as u8)
}

fn estimate_single_sample(quality: u8, bytes: u64, target: u64) -> Option<u8> {
    if bytes == 0 || target == 0 {
        return None;
    }
    let delta = 6.0 * (bytes as f64 / target as f64).log2();
    let estimate = quality as f64 + delta;
    estimate.is_finite().then_some(
        estimate
            .round()
            .clamp(MIN_QUALITY as f64, MAX_QUALITY as f64) as u8,
    )
}

pub fn already_at_or_below_target(input_bytes: u64, target_bytes: u64) -> bool {
    input_bytes <= target_bytes
}

fn audio_bitrate(media: &Probe, duration: f64, target_bytes: u64) -> u64 {
    if media.audio().is_none() {
        return 0;
    }
    let fallback = match media.audio().and_then(|a| a.channels).unwrap_or(2) {
        1 => 64_000,
        2 => DEFAULT_AUDIO_BITRATE,
        _ => 128_000,
    };
    let source = media
        .audio()
        .and_then(|a| a.bit_rate.as_deref())
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(fallback);

    if (target_bytes as f64 * 8.0 / duration) < 400_000.0 {
        source.min(96_000)
    } else {
        source.min(192_000)
    }
}

pub fn plan(media: &Probe, target_bytes: u64) -> Result<Plan> {
    plan_with_duration(media, target_bytes, media.duration()?)
}

/// Plan for `target_bytes` over `duration` seconds instead of the whole file,
/// e.g. when only a trimmed range is encoded.
pub fn plan_with_duration(media: &Probe, target_bytes: u64, duration: f64) -> Result<Plan> {
    if !duration.is_finite() || duration <= 0.0 {
        bail!("media duration must be greater than zero");
    }
    let audio_bitrate = audio_bitrate(media, duration, target_bytes);
    let safe_total_bitrate = (target_bytes as f64 * 8.0 * SIZE_HEADROOM / duration) as u64;
    let estimated_video_bitrate = safe_total_bitrate.saturating_sub(audio_bitrate);
    let pixels = media.video().and_then(|v| v.width).unwrap_or(854) as f64
        * media.video().and_then(|v| v.height).unwrap_or(480) as f64;
    let scale = (pixels / (854.0 * 480.0)).clamp(0.5, 4.0);
    let level = if estimated_video_bitrate < (220_000.0 * scale) as u64 {
        QualityLevel::VeryLow
    } else if estimated_video_bitrate < (400_000.0 * scale) as u64 {
        QualityLevel::Low
    } else if estimated_video_bitrate < (700_000.0 * scale) as u64 {
        QualityLevel::Good
    } else {
        QualityLevel::VeryGood
    };
    let recommendation = |video_rate: u64| {
        ((video_rate + audio_bitrate) as f64 * duration / (8.0 * SIZE_HEADROOM)).ceil() as u64
    };
    let quality = QualityEstimate {
        level,
        recommendations: [
            recommendation((250_000.0 * scale) as u64),
            recommendation((500_000.0 * scale) as u64),
            recommendation((800_000.0 * scale) as u64),
        ],
    };
    Ok(Plan {
        duration,
        target_bytes,
        audio_bitrate,
        estimated_video_bitrate,
        quality,
    })
}

pub fn output_path(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("video");
    let extension = input
        .extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| !extension.is_empty())
        .unwrap_or("mp4");
    input
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!("{stem}-compressed.{extension}"))
}

/// Fit the source inside a 16:9 box whose short side is `max_short_side`.
/// Portrait sources get a 9:16 box (1080p = 1080x1920) instead of being
/// squeezed into a landscape box. Returns `None` when the source already
/// fits, so smaller videos are never upscaled.
pub fn downscale_dimensions(width: u32, height: u32, max_short_side: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let short = max_short_side & !1;
    let (max_width, max_height) = if height > width {
        (short, (short as u64 * 16 / 9) as u32)
    } else {
        ((short as u64 * 16 / 9) as u32, short)
    };
    if width <= max_width && height <= max_height {
        return None;
    }
    let scale = (max_width as f64 / width as f64)
        .min(max_height as f64 / height as f64)
        .min(1.0);
    let scaled_width = ((width as f64 * scale).round() as u32).max(2) & !1;
    let scaled_height = ((height as f64 * scale).round() as u32).max(2) & !1;
    Some((scaled_width, scaled_height))
}

/// Pick a representative slice for a quick quality search: a centered window
/// of 10% of the video, between 2 and 8 seconds. `None` for clips too short to
/// make sampling worthwhile.
pub fn sample_window(duration: f64) -> Option<(f64, f64)> {
    if !duration.is_finite() || duration < 10.0 {
        return None;
    }
    let length = (duration * 0.1).clamp(2.0, 8.0);
    Some((((duration - length) / 2.0).max(0.0), length))
}

/// Insert `-ss`/`-t` around the input so only a slice is encoded.
pub fn insert_sample_range(args: &mut Vec<String>, start: f64, length: f64) -> Option<()> {
    let index = args.iter().position(|arg| arg == "-i")?;
    args.insert(index, "-ss".into());
    args.insert(index + 1, format!("{start:.3}"));
    args.insert(index + 4, "-t".into());
    args.insert(index + 5, format!("{length:.3}"));
    Some(())
}

/// Absolute `(start, length)` for a normalized trim range over `duration`.
pub fn trim_window(range: (f32, f32), duration: f64) -> Option<(f64, f64)> {
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    let low = range.0.min(range.1).clamp(0.0, 1.0) as f64 * duration;
    let high = range.0.max(range.1).clamp(0.0, 1.0) as f64 * duration;
    let length = high - low;
    (length > 0.0).then_some((low, length))
}

fn base_arguments(
    input: &Path,
    codec: Codec,
    encoder: VideoEncoder,
    quality: u8,
    video_bitrate: u64,
    audio_bitrate: u64,
    scale: Option<(u32, u32)>,
) -> Vec<String> {
    let mut args: Vec<String> = ["-hide_banner", "-nostdin", "-n"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    args.extend(encoder.input_args());
    args.extend([
        "-i".into(),
        input.display().to_string(),
        "-map".into(),
        "0:v:0".into(),
    ]);
    if audio_bitrate > 0 {
        args.extend([
            "-map".into(),
            "0:a:0?".into(),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            format!("{}k", audio_bitrate / 1000),
        ]);
    } else {
        args.extend(["-an".into()]);
    }
    if let Some(filter) = encoder.video_filter(scale) {
        args.extend(["-vf".into(), filter]);
    }
    args.extend(encoder.video_args(codec, quality, video_bitrate));
    args
}

pub fn arguments(
    input: &Path,
    output: &Path,
    codec: Codec,
    encoder: VideoEncoder,
    quality: u8,
    video_bitrate: u64,
    audio_bitrate: u64,
    scale: Option<(u32, u32)>,
) -> Vec<String> {
    let mut args = base_arguments(
        input,
        codec,
        encoder,
        quality,
        video_bitrate,
        audio_bitrate,
        scale,
    );
    args.extend([
        "-movflags".into(),
        "+faststart".into(),
        "-progress".into(),
        "pipe:1".into(),
        "-nostats".into(),
        output.display().to_string(),
    ]);
    args
}

/// FFmpeg muxer used when streaming a compressed video to a pipe. The muxer
/// follows the destination file extension so a direct SMB output keeps its
/// name.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn stream_muxer(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("mov") => "mov",
        Some("mkv") => "matroska",
        Some("webm") => "webm",
        Some("ts") | Some("mts") | Some("m2ts") => "mpegts",
        Some("avi") => "avi",
        Some("flv") => "flv",
        Some("mpg") | Some("mpeg") => "mpeg",
        Some("wmv") => "asf",
        _ => "mp4",
    }
}

/// Build FFmpeg arguments that write the compressed video to stdout and
/// progress to stderr. Used for direct processing without a local file.
pub fn streaming_arguments(
    input: &Path,
    muxer: &str,
    codec: Codec,
    encoder: VideoEncoder,
    quality: u8,
    video_bitrate: u64,
    audio_bitrate: u64,
    scale: Option<(u32, u32)>,
) -> Vec<String> {
    let mut args = base_arguments(
        input,
        codec,
        encoder,
        quality,
        video_bitrate,
        audio_bitrate,
        scale,
    );
    if matches!(muxer, "mp4" | "mov") {
        // A pipe is not seekable, so moov cannot be moved to the front after
        // encoding. Fragmented MP4 is streamable and remains a valid video.
        args.extend([
            "-movflags".into(),
            "frag_keyframe+empty_moov+default_base_moof".into(),
        ]);
    }
    args.extend([
        "-f".into(),
        muxer.to_owned(),
        "-progress".into(),
        "pipe:2".into(),
        "-nostats".into(),
        "pipe:1".into(),
    ]);
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffmpeg::encoder::MAX_QUALITY;
    use crate::ffmpeg::encoder::MIN_QUALITY;
    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("8mb").unwrap(), 8_000_000);
        assert_eq!(parse_size("1.5 GB").unwrap(), 1_500_000_000);
        assert_eq!(parse_size("500 KB").unwrap(), 500_000);
        assert_eq!(parse_size("1 KiB").unwrap(), 1_024);
        assert_eq!(parse_size("0.1 KB").unwrap(), 100);
        assert_eq!(parse_size(".5 MB").unwrap(), 500_000);
    }
    #[test]
    fn rejects_bad_sizes() {
        assert!(parse_size("wat").is_err());
        assert!(parse_size("0 B").is_err());
        assert!(parse_size("1.2.3 MB").is_err());
        assert!(parse_size("18446744073709551616 B").is_err());
    }
    #[test]
    fn parses_and_resolves_percentage_targets() {
        let cases = [
            ("50%", 1_000, 500),
            ("50%", 1, 1),
            ("12.5%", 8_000_000, 1_000_000),
            ("100%", 4_321, 4_321),
            ("0.5%", 1_000_000, 5_000),
            (" 25 % ", 800, 200),
        ];
        for (input, input_bytes, expected) in cases {
            assert_eq!(
                parse_target(input).unwrap().resolve(input_bytes),
                expected,
                "{input}"
            );
        }
        assert_eq!(parse_target("25mb").unwrap(), SizeTarget::Bytes(25_000_000));
    }

    #[test]
    fn rejects_bad_percentage_targets() {
        for input in ["0%", "100.1%", "150%", "%", "-5%", "1.2.3%"] {
            assert!(parse_target(input).is_err(), "{input}");
        }
        assert!(
            parse_target("150%")
                .unwrap_err()
                .to_string()
                .contains("at most 100%")
        );
    }

    #[test]
    fn byte_size_parser_round_trips_integer_boundaries() {
        let values = [1, 2, 999, 1_000, 1_048_576, u32::MAX as u64, u64::MAX];
        for bytes in values {
            assert_eq!(parse_size(&format!("{bytes} B")).unwrap(), bytes);
        }
    }
    #[test]
    fn input_size_boundary_is_inclusive() {
        assert!(already_at_or_below_target(3_300_000, 8_000_000));
        assert!(already_at_or_below_target(8_000_000, 8_000_000));
        assert!(!already_at_or_below_target(8_000_001, 8_000_000));
    }
    fn fixture() -> Probe {
        serde_json::from_str(r#"{"format":{"duration":"296","size":"45600000"},"streams":[{"codec_type":"video","codec_name":"h264","width":854,"height":480},{"codec_type":"audio","bit_rate":"192000","channels":2}]}"#).unwrap()
    }
    #[test]
    fn quality_search_selects_best_fit_and_rejects_oversize() {
        let mut search = QualitySearch::new(8_000_000);
        let first = search.next_quality().unwrap();
        assert_eq!(first, (MIN_QUALITY + MAX_QUALITY) / 2);
        search.record(first, 12_000_000);
        assert!(search.best().is_none());
        let second = search.next_quality().unwrap();
        assert_eq!(second, 38);
        search.record(second, 9_000_000);
        let third = search.next_quality().unwrap();
        assert_eq!(third, 40);
        search.record(third, 7_900_000);
        let fourth = search.next_quality().unwrap();
        assert!(fourth < third && fourth > second);
        search.record(fourth, 8_100_000);
        assert_eq!(search.best(), Some((third, 7_900_000)));
        assert_eq!(search.attempts(), 4);
        assert!(search.next_quality().is_none());
    }
    #[test]
    fn quality_bounds_interpolation_and_single_sample_estimates_are_safe() {
        let estimate = interpolate_quality((34, 12_000_000), (51, 5_000_000), 8_000_000).unwrap();
        assert!((MIN_QUALITY..=MAX_QUALITY).contains(&estimate));
        assert!(interpolate_quality((34, 0), (51, 5_000_000), 8_000_000).is_none());
        assert!(interpolate_quality((34, 9_000_000), (34, 5_000_000), 8_000_000).is_none());
        assert_eq!(estimate_single_sample(18, u64::MAX, 1), Some(MAX_QUALITY));
        assert_eq!(estimate_single_sample(51, 0, 1), None);
    }

    #[test]
    fn search_handles_extreme_targets_and_measured_sizes_without_duplicate_values() {
        for target in [1, u64::MAX] {
            let mut search = QualitySearch::new(target);
            let mut seen = Vec::new();
            while let Some(quality) = search.next_quality() {
                assert!((MIN_QUALITY..=MAX_QUALITY).contains(&quality));
                assert!(!seen.contains(&quality));
                seen.push(quality);
                let measured = if seen.len() == 1 {
                    u64::MAX
                } else if seen.len() == 2 {
                    0
                } else {
                    u64::MAX / seen.len() as u64
                };
                search.record(quality, measured);
            }
            assert!(seen.len() <= MAX_ATTEMPTS);
            assert_eq!(search.attempts(), seen.len());
        }
    }
    #[test]
    fn estimate_flags_aggressive_target_and_recommends_more() {
        let plan = plan(&fixture(), 8_000_000).unwrap();
        assert_eq!(plan.audio_bitrate, 96_000);
        assert_eq!(plan.quality.level, QualityLevel::VeryLow);
        assert!(plan.quality.recommendations[0] > 8_000_000);
        assert!(plan.estimated_video_bitrate < 150_000);
    }
    #[test]
    fn bitrate_estimate_reserves_audio_and_size_headroom() {
        let target = 8_000_000;
        let plan = plan(&fixture(), target).unwrap();
        let safe_total = (target as f64 * 8.0 * SIZE_HEADROOM / plan.duration) as u64;
        assert_eq!(plan.audio_bitrate, 96_000);
        assert_eq!(
            plan.estimated_video_bitrate,
            safe_total.saturating_sub(plan.audio_bitrate)
        );
        assert!(plan.estimated_video_bitrate < safe_total);
    }

    #[test]
    fn maximum_target_does_not_overflow_quality_estimates() {
        let plan = plan(&fixture(), u64::MAX).unwrap();
        assert_eq!(plan.audio_bitrate, 192_000);
        assert_eq!(plan.quality.level, QualityLevel::VeryGood);
        assert!(plan.quality.recommendations.iter().all(|size| *size > 0));
    }
    #[test]
    fn recommendation_budget_includes_container_safety_margin() {
        let plan = plan(&fixture(), 8_000_000).unwrap();
        let raw_low_quality_bytes = (250_000_u64 + plan.audio_bitrate) as f64 * plan.duration / 8.0;
        assert!(plan.quality.recommendations[0] as f64 > raw_low_quality_bytes);
    }
    #[test]
    fn audio_budget_respects_mono_and_silent_inputs() {
        let mono: Probe = serde_json::from_str(r#"{"format":{"duration":"60"},"streams":[{"codec_type":"video"},{"codec_type":"audio","channels":1}]}"#).unwrap();
        let silent: Probe = serde_json::from_str(
            r#"{"format":{"duration":"60"},"streams":[{"codec_type":"video"}]}"#,
        )
        .unwrap();
        assert_eq!(plan(&mono, 10_000_000).unwrap().audio_bitrate, 64_000);
        assert_eq!(plan(&silent, 10_000_000).unwrap().audio_bitrate, 0);
        assert_eq!(plan(&fixture(), 25_000_000).unwrap().audio_bitrate, 192_000);
    }
    #[test]
    fn very_small_targets_are_warned_about_but_not_blocked_by_planner() {
        assert_eq!(
            plan(&fixture(), 100_000).unwrap().quality.level,
            QualityLevel::VeryLow
        );
    }
    #[test]
    fn makes_output_name() {
        assert_eq!(
            output_path(Path::new("/tmp/clip.mov")),
            PathBuf::from("/tmp/clip-compressed.mov")
        );
        assert_eq!(
            output_path(Path::new("/tmp/clip")),
            PathBuf::from("/tmp/clip-compressed.mp4")
        );
    }
    #[test]
    fn generates_quality_arguments() {
        let args = arguments(
            Path::new("a b.mp4"),
            Path::new("out.mp4"),
            Codec::H264,
            VideoEncoder::Software,
            29,
            2_000_000,
            96_000,
            None,
        );
        assert!(args.windows(2).any(|w| w == ["-i", "a b.mp4"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(args.windows(2).any(|w| w == ["-crf", "29"]));
        assert!(args.windows(2).any(|w| w == ["-b:a", "96k"]));
        assert!(args.contains(&"pipe:1".into()));
    }

    #[test]
    fn downscale_dimensions_fit_the_short_side_in_either_orientation() {
        assert_eq!(downscale_dimensions(3840, 2160, 1080), Some((1920, 1080)));
        assert_eq!(downscale_dimensions(4096, 2160, 1080), Some((1920, 1012)));
        assert_eq!(downscale_dimensions(3840, 1600, 1080), Some((1920, 800)));
        assert_eq!(downscale_dimensions(7680, 4320, 1080), Some((1920, 1080)));
        assert_eq!(downscale_dimensions(2160, 3840, 1080), Some((1080, 1920)));
        assert_eq!(downscale_dimensions(1080, 1920, 720), Some((720, 1280)));
        assert_eq!(downscale_dimensions(1080, 1920, 1080), None);
        assert_eq!(downscale_dimensions(608, 1080, 1080), None);
        assert_eq!(downscale_dimensions(1920, 1080, 1080), None);
        assert_eq!(downscale_dimensions(1280, 720, 1080), None);
        assert_eq!(downscale_dimensions(3840, 2160, 2160), None);
        assert_eq!(downscale_dimensions(0, 0, 1080), None);
        let (width, height) = downscale_dimensions(3840, 2160, 1081).unwrap();
        assert_eq!((width, height), (1920, 1080));
        assert_eq!(width % 2, 0);
        assert_eq!(height % 2, 0);
    }

    #[test]
    fn sample_windows_are_short_and_centered() {
        assert_eq!(sample_window(5.0), None);
        assert_eq!(sample_window(f64::NAN), None);
        assert_eq!(sample_window(10.0), Some((4.0, 2.0)));
        assert_eq!(sample_window(60.0), Some((27.0, 6.0)));
        assert_eq!(sample_window(3600.0), Some((1796.0, 8.0)));
        let mut args: Vec<String> = ["-i", "in.mp4"].iter().map(|s| s.to_string()).collect();
        assert_eq!(insert_sample_range(&mut args, 1.5, 3.0), Some(()));
        assert_eq!(args, ["-ss", "1.500", "-i", "in.mp4", "-t", "3.000"]);
    }

    #[test]
    fn plan_with_duration_scales_the_bitrate_budget() {
        let full = plan(&fixture(), 8_000_000).unwrap();
        let half = plan_with_duration(&fixture(), 8_000_000, full.duration / 2.0).unwrap();
        assert_eq!(half.duration, full.duration / 2.0);
        assert!(half.estimated_video_bitrate > full.estimated_video_bitrate);
        assert!(half.quality.recommendations[0] < full.quality.recommendations[0]);
    }

    #[test]
    fn trim_windows_map_normalized_ranges() {
        assert_eq!(trim_window((0.25, 0.75), 10.0), Some((2.5, 5.0)));
        assert_eq!(trim_window((0.75, 0.25), 10.0), Some((2.5, 5.0)));
        assert_eq!(trim_window((0.0, 1.0), 10.0), Some((0.0, 10.0)));
        assert_eq!(trim_window((0.5, 0.5), 10.0), None);
        assert_eq!(trim_window((0.0, 1.0), 0.0), None);
    }

    #[test]
    fn downscale_filter_is_added_to_the_argument_list() {
        let args = arguments(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            Codec::Hevc,
            VideoEncoder::Software,
            30,
            2_000_000,
            96_000,
            Some((1920, 1080)),
        );
        assert!(
            args.windows(2)
                .any(|pair| pair == ["-vf", "scale=1920:1080"])
        );
    }

    #[test]
    fn generates_hevc_arguments_with_mov_compatible_tag() {
        let args = arguments(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            Codec::Hevc,
            VideoEncoder::Software,
            30,
            2_000_000,
            96_000,
            None,
        );
        assert!(args.windows(2).any(|w| w == ["-c:v", "libx265"]));
        assert!(args.windows(2).any(|w| w == ["-tag:v", "hvc1"]));
        assert!(args.windows(2).any(|w| w == ["-crf", "30"]));
    }

    #[test]
    fn streaming_arguments_write_fragmented_mp4_to_stdout() {
        let args = streaming_arguments(
            Path::new("http://127.0.0.1:1234/token"),
            "mp4",
            Codec::H264,
            VideoEncoder::Software,
            28,
            2_000_000,
            96_000,
            None,
        );
        assert!(args.windows(2).any(|w| w == ["-f", "mp4"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["-movflags", "frag_keyframe+empty_moov+default_base_moof"]));
        assert!(args.windows(2).any(|w| w == ["-progress", "pipe:2"]));
        assert_eq!(args.last().map(String::as_str), Some("pipe:1"));
        assert!(!args.contains(&"+faststart".into()));
    }

    #[test]
    fn stream_muxer_follows_output_extension() {
        assert_eq!(stream_muxer(Path::new("clip.mp4")), "mp4");
        assert_eq!(stream_muxer(Path::new("clip.mkv")), "matroska");
        assert_eq!(stream_muxer(Path::new("clip.mov")), "mov");
        assert_eq!(stream_muxer(Path::new("clip.ts")), "mpegts");
        assert_eq!(stream_muxer(Path::new("clip")), "mp4");
    }
}
