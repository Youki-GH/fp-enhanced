use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::OnceLock,
};

struct Fixtures {
    _directory: tempfile::TempDir,
    audio_video: PathBuf,
    silent_video: PathBuf,
}

static FIXTURES: OnceLock<Option<Fixtures>> = OnceLock::new();

fn has_command(program: &str) -> bool {
    Command::new(program)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn has_encoder(name: &str) -> bool {
    Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .is_ok_and(|output| {
            output.status.success()
                && String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .any(|line| line.split_whitespace().nth(1) == Some(name))
        })
}

fn fixtures() -> Option<&'static Fixtures> {
    FIXTURES
        .get_or_init(|| {
            if !has_command("ffmpeg") || !has_command("ffprobe") {
                eprintln!("skipping FFmpeg integration tests: ffmpeg and ffprobe are required");
                return None;
            }
            let directory = tempfile::tempdir().expect("create media fixture directory");
            let audio_video = directory.path().join("deterministic-av.mp4");
            let silent_video = directory.path().join("deterministic-video.mp4");
            let common_video = [
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x120:rate=10:duration=1.5",
            ];
            let audio_result = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error"])
                .args(common_video)
                .args([
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=1000:sample_rate=44100:duration=1.5",
                    "-map",
                    "0:v:0",
                    "-map",
                    "1:a:0",
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    "22",
                    "-c:a",
                    "aac",
                    "-b:a",
                    "64k",
                    "-shortest",
                    "-y",
                ])
                .arg(&audio_video)
                .output()
                .expect("run ffmpeg to generate A/V fixture");
            assert!(
                audio_result.status.success(),
                "could not create A/V fixture: {}",
                String::from_utf8_lossy(&audio_result.stderr)
            );
            let silent_result = Command::new("ffmpeg")
                .args(["-hide_banner", "-loglevel", "error"])
                .args(common_video)
                .args([
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    "22",
                    "-an",
                    "-y",
                ])
                .arg(&silent_video)
                .output()
                .expect("run ffmpeg to generate silent fixture");
            assert!(
                silent_result.status.success(),
                "could not create silent fixture: {}",
                String::from_utf8_lossy(&silent_result.stderr)
            );
            Some(Fixtures {
                _directory: directory,
                audio_video,
                silent_video,
            })
        })
        .as_ref()
}

fn invoke(input: &Path, target_bytes: u64, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fp"))
        .arg("compress")
        .arg(input)
        .arg("--size")
        .arg(format!("{target_bytes}B"))
        .arg("--output")
        .arg(output)
        .output()
        .expect("run tool CLI")
}

fn assert_output_fits(output: &Path, target: u64) {
    let output_size = fs::metadata(output)
        .unwrap_or_else(|error| panic!("expected output {}: {error}", output.display()))
        .len();
    assert!(
        output_size <= target,
        "output was {output_size} bytes, target was {target} bytes"
    );
}

fn stream_types(path: &Path) -> Vec<String> {
    let result = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe on compressed output");
    assert!(result.status.success());
    String::from_utf8_lossy(&result.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

fn video_codec(path: &Path) -> String {
    let result = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "default=nw=1:nk=1",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe on compressed output");
    assert!(result.status.success());
    String::from_utf8_lossy(&result.stdout).trim().to_owned()
}

fn video_dimensions(path: &Path) -> (u32, u32) {
    let result = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .expect("run ffprobe on compressed output");
    assert!(result.status.success());
    let dimensions = String::from_utf8_lossy(&result.stdout);
    let (width, height) = dimensions.trim().split_once(',').unwrap();
    (width.parse().unwrap(), height.parse().unwrap())
}

fn test_directory() -> tempfile::TempDir {
    tempfile::tempdir().expect("create CLI test directory")
}

#[test]
fn input_smaller_than_target_skips_compression() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("must-not-exist.mp4");
    let result = invoke(&media.audio_video, u64::MAX, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("No compression needed."));
    assert!(!output.exists());
}

#[test]
fn input_equal_to_target_skips_compression() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("must-not-exist.mp4");
    let input_size = fs::metadata(&media.audio_video).unwrap().len();
    let result = invoke(&media.audio_video, input_size, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("No compression needed."));
    assert!(!output.exists());
}

#[test]
fn normal_compression_succeeds_under_target() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let input = work.path().join("normal-input.mp4");
    fs::copy(&media.audio_video, &input).unwrap();
    let output = work.path().join("normal-input-compressed.mp4");
    let input_size = fs::metadata(&input).unwrap().len();
    let target = input_size * 9 / 10;
    let result = Command::new(env!("CARGO_BIN_EXE_fp"))
        .args(["compress"])
        .arg(&input)
        .arg("--size")
        .arg(format!("{target}B"))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
    let stderr = String::from_utf8_lossy(&result.stderr);
    let expected_codec = if stderr.contains("falling back to H.264") {
        "h264"
    } else {
        "hevc"
    };
    assert_eq!(video_codec(&output), expected_codec);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("Best candidate found under"));
    assert!(!stdout.contains("Maximum file size"));
    assert!(!stdout.contains("Output file (press Enter"));
}

#[test]
fn percentage_target_compresses_under_input_share() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let input = work.path().join("percentage-input.mp4");
    fs::copy(&media.audio_video, &input).unwrap();
    let output = work.path().join("percentage-input-compressed.mp4");
    let input_size = fs::metadata(&input).unwrap().len();
    let target = input_size * 9 / 10;
    let result = Command::new(env!("CARGO_BIN_EXE_fp"))
        .args(["compress"])
        .arg(&input)
        .arg("--size")
        .arg("90%")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
}

#[test]
fn aggressive_compression_succeeds_under_target() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("aggressive.mp4");
    let input_size = fs::metadata(&media.audio_video).unwrap().len();
    let target = input_size * 3 / 5;
    let result = invoke(&media.audio_video, target, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
}

#[test]
fn video_with_audio_keeps_an_audio_stream_and_fits_target() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("with-audio.mp4");
    let input_size = fs::metadata(&media.audio_video).unwrap().len();
    let target = input_size * 9 / 10;
    let result = invoke(&media.audio_video, target, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
    assert!(stream_types(&output).iter().any(|kind| kind == "audio"));
}

#[test]
fn video_without_audio_stays_silent_and_fits_target() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("silent.mp4");
    let input_size = fs::metadata(&media.silent_video).unwrap().len();
    let target = input_size * 4 / 5;
    let result = invoke(&media.silent_video, target, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
    assert!(!stream_types(&output).iter().any(|kind| kind == "audio"));
}

#[test]
fn successful_output_never_exceeds_requested_maximum() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("bounded.mp4");
    let target = fs::metadata(&media.audio_video).unwrap().len() * 9 / 10;
    let result = invoke(&media.audio_video, target, &output);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
}

#[test]
fn existing_output_is_not_overwritten() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("existing.mp4");
    fs::write(&output, b"keep this file").unwrap();
    let target = fs::metadata(&media.audio_video).unwrap().len() / 2;
    let result = invoke(&media.audio_video, target, &output);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("output file already exists"));
    assert_eq!(fs::read(&output).unwrap(), b"keep this file");
}

#[cfg(unix)]
#[test]
fn failed_encoding_leaves_no_final_output_or_candidate_directory() {
    use std::os::unix::fs::PermissionsExt;

    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let fake_bin = work.path().join("bin");
    fs::create_dir(&fake_bin).unwrap();
    let fake_ffmpeg = fake_bin.join("ffmpeg");
    fs::write(
        &fake_ffmpeg,
        "#!/bin/sh\nif [ \"$2\" = \"-encoders\" ]; then\n  echo ' V....D libx264              H.264'\n  exit 0\nfi\nexit 17\n",
    )
    .unwrap();
    let mut permissions = fs::metadata(&fake_ffmpeg).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&fake_ffmpeg, permissions).unwrap();

    let output_dir = work.path().join("outputs");
    fs::create_dir(&output_dir).unwrap();
    let output = output_dir.join("failed.mp4");
    let target = fs::metadata(&media.audio_video).unwrap().len() / 2;
    let mut paths = vec![fake_bin];
    if let Some(path) = env::var_os("PATH") {
        paths.extend(env::split_paths(&path));
    }
    let path = env::join_paths(paths).unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_fp"))
        .args(["compress"])
        .arg(&media.audio_video)
        .arg("--size")
        .arg(format!("{target}B"))
        .arg("--encoder")
        .arg("software")
        .arg("-o")
        .arg(&output)
        .env("PATH", path)
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("FFmpeg failed on attempt"));
    assert!(!output.exists());
    assert_eq!(fs::read_dir(&output_dir).unwrap().count(), 0);
}

#[test]
fn batch_compression_continues_after_a_missing_input() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let input_a = work.path().join("batch-a.mp4");
    let input_b = work.path().join("batch-b.mp4");
    fs::copy(&media.audio_video, &input_a).unwrap();
    fs::copy(&media.audio_video, &input_b).unwrap();
    let missing = work.path().join("missing.mp4");
    let output_dir = work.path().join("compressed");
    let target = fs::metadata(&input_a).unwrap().len() * 3 / 4;
    let result = Command::new(env!("CARGO_BIN_EXE_fp"))
        .args(["compress"])
        .arg(&input_a)
        .arg(&missing)
        .arg(&input_b)
        .arg("--size")
        .arg(format!("{target}B"))
        .args(["--codec", "h264", "--encoder", "software"])
        .arg("-o")
        .arg(&output_dir)
        .output()
        .unwrap();
    assert!(!result.status.success());
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        stdout.contains("Summary: 2 compressed, 0 skipped, 1 failed"),
        "{stdout}"
    );
    let output_a = output_dir.join("batch-a-compressed.mp4");
    let output_b = output_dir.join("batch-b-compressed.mp4");
    assert_output_fits(&output_a, target);
    assert_output_fits(&output_b, target);
    assert!(String::from_utf8_lossy(&result.stderr).contains("missing.mp4"));
}

#[test]
fn downscale_limits_output_dimensions() {
    let Some(_media) = fixtures() else { return };
    let work = test_directory();
    let input = work.path().join("wide.mp4");
    let generated = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=10:duration=1",
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "22",
            "-an",
            "-y",
        ])
        .arg(&input)
        .output()
        .expect("generate downscale fixture");
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let output = work.path().join("wide-downscaled.mp4");
    let target = fs::metadata(&input).unwrap().len() * 2;
    let result = Command::new(env!("CARGO_BIN_EXE_fp"))
        .args(["compress"])
        .arg(&input)
        .arg("--size")
        .arg(format!("{target}B"))
        .args([
            "--downscale",
            "240p",
            "--codec",
            "h264",
            "--encoder",
            "software",
        ])
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
    assert_eq!(video_dimensions(&output), (426, 240));
}

#[test]
fn hevc_compression_succeeds_and_tags_hvc1() {
    if !has_encoder("libx265") {
        eprintln!("skipping HEVC test: libx265 is not available");
        return;
    }
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("hevc.mp4");
    let target = fs::metadata(&media.audio_video).unwrap().len() * 9 / 10;
    let result = Command::new(env!("CARGO_BIN_EXE_fp"))
        .args(["compress"])
        .arg(&media.audio_video)
        .arg("--size")
        .arg(format!("{target}B"))
        .arg("--codec")
        .arg("hevc")
        .arg("--encoder")
        .arg("software")
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_output_fits(&output, target);
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=codec_name,codec_tag_string",
            "-of",
            "default=nw=1",
        ])
        .arg(&output)
        .output()
        .unwrap();
    assert!(probe.status.success());
    let streams = String::from_utf8_lossy(&probe.stdout);
    assert!(streams.contains("codec_name=hevc"), "{streams}");
    assert!(streams.contains("codec_tag_string=hvc1"), "{streams}");
}

#[test]
fn dry_run_shows_initial_plan_without_running_or_modifying_destination() {
    let Some(media) = fixtures() else { return };
    let work = test_directory();
    let output = work.path().join("dry-run.mp4");
    fs::write(&output, b"existing destination").unwrap();
    let target = fs::metadata(&media.audio_video).unwrap().len() / 2;
    let result = Command::new(env!("CARGO_BIN_EXE_fp"))
        .args(["compress"])
        .arg(&media.audio_video)
        .arg("--size")
        .arg(format!("{target}B"))
        .arg("--dry-run")
        .arg("--encoder")
        .arg("software")
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("Dry run:"));
    assert!(stdout.contains("Initial candidate: CRF"));
    assert!(stdout.contains("Estimated quality search selection: CRF"));
    assert!(stdout.contains("no encoding or output file will be created"));
    assert!(stdout.contains("estimated fit"));
    assert!(stdout.contains("-crf"));
    assert_eq!(fs::read(&output).unwrap(), b"existing destination");
}
