use crate::error::AppError;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::{path::Path, process::Command};

#[derive(Debug, Clone, Deserialize)]
pub struct Probe {
    #[serde(default)]
    pub streams: Vec<Stream>,
    #[serde(default)]
    pub format: Format,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Format {
    pub duration: Option<String>,
    pub bit_rate: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Stream {
    pub codec_type: Option<String>,
    pub codec_name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bit_rate: Option<String>,
    pub channels: Option<u32>,
}

impl Probe {
    pub fn duration(&self) -> Result<f64> {
        self.format
            .duration
            .as_deref()
            .context("duration is unavailable")?
            .parse()
            .context("invalid media duration")
    }
    pub fn video(&self) -> Option<&Stream> {
        self.streams
            .iter()
            .find(|s| s.codec_type.as_deref() == Some("video"))
    }
    pub fn audio(&self) -> Option<&Stream> {
        self.streams
            .iter()
            .find(|s| s.codec_type.as_deref() == Some("audio"))
    }
    /// Best available source bitrate: video stream, container, or file size over duration.
    pub fn bitrate(&self, input_bytes: u64) -> Option<u64> {
        parse_bitrate(self.video().and_then(|video| video.bit_rate.as_deref()))
            .or_else(|| parse_bitrate(self.format.bit_rate.as_deref()))
            .or_else(|| {
                let duration = self.duration().ok().filter(|duration| *duration > 0.0)?;
                Some((input_bytes as f64 * 8.0 / duration) as u64)
            })
    }
}

fn parse_bitrate(value: Option<&str>) -> Option<u64> {
    value?
        .parse::<f64>()
        .ok()
        .filter(|value| *value > 0.0)
        .map(|value| value as u64)
}

pub fn inspect(path: &Path) -> Result<Probe> {
    if !path.is_file() {
        return Err(AppError::MissingInput(path.display().to_string()).into());
    }
    inspect_command(path.as_os_str())
}

/// Inspect a media URL (for example `http://127.0.0.1:...`) instead of a
/// local file. The URL is passed directly to `ffprobe`.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn inspect_url(url: &str) -> Result<Probe> {
    inspect_command(url.as_ref())
}

fn inspect_command(input: &std::ffi::OsStr) -> Result<Probe> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(input)
        .output()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                AppError::FfprobeMissing
            } else {
                AppError::Unsupported(e.to_string())
            }
        })?;
    if !output.status.success() {
        return Err(AppError::Unsupported("ffprobe could not read the file".into()).into());
    }
    let result: Probe =
        serde_json::from_slice(&output.stdout).context("invalid ffprobe response")?;
    if result.video().is_none() {
        return Err(AppError::NoVideo.into());
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(json: &str) -> Probe {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn bitrate_prefers_stream_then_container_then_file_size() {
        let stream = probe(
            r#"{"streams":[{"codec_type":"video","bit_rate":"2500000"}],"format":{"duration":"10","bit_rate":"3000000"}}"#,
        );
        assert_eq!(stream.bitrate(100_000_000), Some(2_500_000));

        let container = probe(
            r#"{"streams":[{"codec_type":"video"}],"format":{"duration":"10","bit_rate":"3000000"}}"#,
        );
        assert_eq!(container.bitrate(100_000_000), Some(3_000_000));

        let derived = probe(r#"{"streams":[{"codec_type":"video"}],"format":{"duration":"10"}}"#);
        assert_eq!(derived.bitrate(100_000_000), Some(80_000_000));

        let unknown = probe(r#"{"streams":[{"codec_type":"video"}],"format":{}}"#);
        assert_eq!(unknown.bitrate(100_000_000), None);
    }
}
