# fp

**Give it a size. It figures out the compression.**

> **AI-assisted:** This repository is developed with AI assistance, including code, documentation, and testing.

https://github.com/user-attachments/assets/2d6f609a-dc4c-4168-8f86-0d0eafe98aef


Need a video under 25 MB for Discord, email, or an upload form? Skip the bitrate math and the FFmpeg flags:

```
fp compress video.mp4 --size 25mb
```

`fp` tests a few quality settings, measures the real output size of each and keeps the best one that fits under your limit.

## Screenshots

![Desktop GUI with queue and settings](docs/screenshots/desktop.png)

| Android queue | Android settings |
| --- | --- |
| <img src="docs/screenshots/android-queue.png" alt="Android queue screen" width="300"> | <img src="docs/screenshots/android-settings.png" alt="Android settings screen" width="300"> |

## What is different from the original repo

This repository is a fork of [SATVIKsynopsis/fp](https://github.com/SATVIKsynopsis/fp). The original bounded quality-search pipeline is still the core; relative to upstream, this fork adds:

| Area | Added in this fork |
| --- | --- |
| Native GUI | `fp gui` (egui): batch queue, drag-and-drop, live settings, per-file size and downscale overrides, frame preview, trim, sample clips, progress, and persisted settings. |
| Android | Touch GUI with the system status bar and inset-safe layout, a local file browser that shows hidden files, hardware-accelerated compression, and an APK build script under `android/`. |
| SMB | An SMB2/3 client on Android for browsing shares and compressing remote videos. Outputs can upload to an SMB folder, or **Process SMB directly** can stream inputs and write outputs to the share without local copies (also enabled automatically when device storage is low). Remote browsers also show hidden files. |
| Codecs and encoders | `--codec` (`hevc`, `h264`, `av1`), `--encoder` (`auto` or a specific hardware encoder, with a one-frame probe), and `--downscale` for 16:9-aware resizing. |
| Batch and CLI | Multiple inputs to `compress`, directory outputs, continued processing after per-file errors, percentage sizes (`50%`), the `-s` alias, and `fp completions`. |
| Build and tests | Android FFmpeg soname patching, Linux GUI dependencies in the release workflow, and tests for the added behavior. |

## Example

A real run on a 1080p, 4:57 video (forced to the software encoder for maximum quality per byte):

```
$ fp compress without-me.mp4 --size 25mb --encoder software
Analyzing video...

Input:      without-me.mp4
Original:   99.8 MB
Duration:   4:57
Resolution: 1920x1080
Target max: 25.0 MB
Audio:      128 kbps AAC
Estimated video bitrate: 463 kbps (Very low)

Finding the best candidate under 25.0 MB...
Attempt 1/5: CRF 34 → 48.5 MB (over target)
Attempt 2/5: CRF 40 → 30.8 MB (over target)
Attempt 3/5: CRF 43 → 25.3 MB (over target)
Attempt 4/5: CRF 44 → 23.7 MB (fits)

✔ Best candidate found under 25.0 MB (CRF 44)

Original:  99.8 MB
Output:    23.7 MB
Reduction: 76.2%
```

## Install

`fp` needs **FFmpeg** (`ffmpeg` and `ffprobe` on your PATH). Install it first if you don't have it:

| System | Command |
| --- | --- |
| macOS | `brew install ffmpeg` |
| Ubuntu / Debian | `sudo apt install ffmpeg` |
| Windows | `winget install Gyan.FFmpeg` |

Check with `ffmpeg -version` and `ffprobe -version`.

### Option 1: download a prebuilt binary (no Rust needed)

Get the archive for your system from the [latest release](https://github.com/SATVIKsynopsis/fp/releases/latest):

| System | File |
| --- | --- |
| macOS, Apple Silicon (M1 and newer) | `fp-<version>-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `fp-<version>-x86_64-apple-darwin.tar.gz` |
| Linux, x86_64 | `fp-<version>-x86_64-unknown-linux-musl.tar.gz` |
| Windows, x86_64 | `fp-<version>-x86_64-pc-windows-msvc.zip` |

**macOS / Linux**
```
tar xzf fp-<version>-<target>.tar.gz
sudo mv fp-<version>-<target>/fp /usr/local/bin/
```

**macOS only:** the binary isn't signed, so macOS may block it the first time. Run this once:
```
xattr -d com.apple.quarantine /usr/local/bin/fp
```

**Windows:** unzip, then move `fp.exe` to a folder on your PATH or run it from that folder with `.\fp.exe`.

Optional: verify the download with the `.sha256` file from the release (`shasum -a 256 -c <file>.sha256` on macOS, `sha256sum -c <file>.sha256` on Linux).

Linux ARM (for example Raspberry Pi) has no prebuilt binary yet. Use Option 2.

### Option 2: with Cargo

```
cargo install ffrp
```

The crate is called `ffrp`; it installs the `fp` command.

## Usage

```
fp compress video.mp4                      # interactive: asks for size and output name
fp compress video.mp4 --size 25mb          # skip the size prompt
fp compress video.mp4 --size 50%           # 50% of the input size
fp compress video.mp4 --size 25mb -o out.mp4
fp compress a.mp4 b.mp4 --size 25mb        # batch: one output per input
fp compress a.mp4 b.mp4 --size 25mb -o compressed/
fp gui                                     # native batch GUI
```

| Option | What it does |
| --- | --- |
| `--size SIZE` | Maximum output size: bytes (`25mb`, `1gb`) or a percentage of each input (`50%`). Omit it to get the interactive prompt (presets: 50% (default), 10, 25, 50, 100 MB, or custom). |
| `-o`, `--output` | Output path. For multiple inputs this must be a directory. Default: `<input-name>-compressed.<ext>` next to each input. |
| `--force` | Compress even if the input is already under the limit. |
| `--dry-run` | Show the plan, run the quality search with estimated sizes, and print the FFmpeg command without encoding or writing anything. |
| `-v`, `--verbose` | Show FFmpeg diagnostics on stderr while encoding. |
| `--codec` | Output codec: `hevc` (default), `h264`, or `av1`. Falls back to `h264` if no HEVC encoder is available. |
| `--downscale HEIGHT` | Downscale to fit within a 16:9 box of `HEIGHT` (for example `1080p` or `720p`). Never upscales. |
| `--encoder` | `auto` (default), `software`, `videotoolbox`, `nvenc`, `qsv`, `amf`, or `vaapi`. |

**Sizes** accept decimals and these units, case-insensitive: `B`, `KB`, `MB`, `GB`, and `KiB`, `MiB`, `GiB`. Examples: `25mb`, `1.5 GB`, `500 KiB`, `8000000B`.

**Safety:** existing output files are never overwritten, and an oversized result is never published.

### Hardware encoding

Hardware encoders are much faster but generally need more bits for the same visual quality. `fp` uses `--encoder auto` by default: it picks a usable hardware encoder when one is available and otherwise falls back to software. Force software when you want maximum quality per byte:

```
fp compress video.mp4 --size 25mb
fp compress video.mp4 --size 25mb --codec h264
fp compress video.mp4 --size 25mb --encoder software
fp compress video.mp4 --size 25mb --encoder videotoolbox
```

`--encoder auto` detects a usable encoder and probes it with a one-frame encode before using it (skipped with `--dry-run`):

| Platform | Preference order |
| --- | --- |
| macOS | VideoToolbox |
| Windows | NVENC, QSV, AMF |
| Linux | NVENC, QSV, VA-API, AMF |

If no hardware encoder works, `auto` falls back to software. Naming a hardware encoder explicitly fails instead of switching to another hardware family; the only automatic codec fallback is HEVC to H.264.

HEVC (`libx265` or a hardware HEVC encoder) is the default codec. It usually produces smaller files at the same quality, but players and upload targets support it less consistently than H.264. If no HEVC encoder is available, `fp` prints a notice and falls back to H.264 automatically. Pass `--codec h264` when compatibility matters. HEVC output is tagged `hvc1` so QuickTime and Apple devices accept it.

AV1 (`--codec av1`) is encoded with SVT-AV1 (`libsvtav1`) in software, or a hardware AV1 encoder when one is available. It is the most efficient of the three codecs, at the cost of slower encodes and spottier playback support. AV1 has no automatic fallback: if no AV1 encoder is available, `fp` stops with an error.

Hardware encoders have a higher minimum bitrate than software encoders. If a very small target fails, retry with `--encoder software`.

### Downscaling

Use `--downscale` to shrink oversized video before encoding. It fits the picture inside a 16:9 box whose short side is the requested value (1920x1080 landscape, 1080x1920 portrait), preserving aspect ratio, and never upscales:

```
fp compress 4k-video.mp4 --size 25mb --downscale 1080p
fp compress 4k-video.mp4 --size 25mb --downscale 720p
```

`--downscale 1080p` maps 3840x2160 to 1920x1080, a vertical 2160x3840 to 1080x1920, and leaves 1280x720 or 1080x1920 inputs untouched. Ultrawide and DCI 4K sources fit inside the 1920x1080 landscape box, portrait sources fit inside 1080x1920, and dimensions are rounded to even numbers for 4:2:0 encoding. Downscaling still runs when the input already fits the size limit. HEVC-to-H.264 fallback still applies.

### Batch mode

Pass multiple files to `compress` to process them with one set of settings:

```
fp compress video-1.mp4 video-2.mp4 video-3.mp4 --size 25mb
fp compress *.mp4 --size 25mb --downscale 1080p -o compressed/
```

- All files share the target size, codec, encoder, downscale, and force settings.
- With multiple inputs, `-o/--output` must be a directory; it is created when missing.
- Default outputs are written next to their inputs.
- A failure on one file does not stop the rest. Each error is printed, the batch prints a summary, and the command exits nonzero if anything failed.
- `--dry-run` prints a plan per file without encoding.

## GUI

`fp gui` opens a native batch window built with egui:

```
fp gui
fp gui video-1.mp4 video-2.mp4
fp gui --size 25mb --start video-1.mp4 video-2.mp4
```

- Native desktop window; no browser or local server.
- On Android the same GUI uses a touch layout with the system status bar visible: one compact top bar with Queue/Settings tabs and Add, a full-screen file browser with Downloads/Movies/DCIM shortcuts (after granting file access) and **Connect to SMB...** for browsing videos on a NAS or computer share, stacked per-file options, a pinned Compress button, and an Open button on finished videos. Hidden files and folders are shown in both local and SMB browsers. Content stays clear of the status and navigation bars.
- Queue files with the native file picker, drag and drop, or by passing them on the command line. On Android, connect to SMB with a server name (`host` or `host:port`), optional share, username, password, and domain (leave share blank to list shares, username blank for guest). By default SMB videos are downloaded into app storage before compression and an SMB output folder is uploaded to after compression; turn on **Settings → Output → Process SMB directly (no download/upload)** to stream SMB inputs through a loopback bridge and write compressed outputs directly to the share without local copies. Direct SMB mode also turns on automatically when free storage is too low; when no output folder is selected, direct SMB inputs are written back next to the source (`<name>-compressed.<ext>`). Direct writes still reject existing remote files.
- Per-file status, progress, source codec/bitrate/resolution, encoder, output path, and optional size and downscale overrides; source info is probed as soon as files are queued; reorder or remove files and cancel a running batch.
- One maximum-size control with a %/KB/MB/GB/Mbps unit toggle. Settings apply to every queued file unless a file overrides its size or downscale; bitrate mode estimates each file's limit from its duration and audio.
- Codec, encoder, downscale, output folder, and force live under Settings (video options are collapsed to keep the size control prominent). Settings are remembered between desktop launches.
- Frame preview per queued file: scrub to a position and see the source frame rendered in a matching landscape or portrait box, with throttled background extraction.
- Trim range per queued file (its own **Trim** button): seek with a frame preview, set the start and end, and encode only that section. Sample clips also use the trimmed range.
- Encode a sample of 1–30 seconds (default 10) with the current codec, encoder, downscale, and target settings; the sample clip opens in your default player (for example VLC).
- `--size` sets the initial maximum size (bytes or a percentage) and `--start` begins immediately with the other initial settings.
- Uses the same compression pipeline as the CLI, so size limits and safety guarantees are identical.

## How it works

The size you give is a **maximum**, not an exact target. `fp` reads the input with `ffprobe`, picks an initial quality from the duration and target size, then runs a bounded set of test encodes and measures each result. It keeps the best candidate that fits.

A percentage like `50%` is applied to each input file's own size, so batch runs keep the same relative reduction per file.

- It does **not** try every possible setting.
- If no candidate fits, it fails instead of writing an oversized file.
- Very aggressive limits (like 25 MB for a long 1080p video) can cause visible quality loss. `fp` warns you and lets you continue.
- The quality shown by `--dry-run` comes from the simulated quality search with estimated sizes; the measured encodes may choose a different one. Software uses CRF; hardware encoders use their native quality control (CQ, ICQ, QP, or `q:v`).

## Limitations

- Video compression only for now.
- Needs `ffmpeg` and `ffprobe` installed.
- The result is "best that fits", not a guaranteed exact size.
- Hardware and HEVC support depend on the FFmpeg build, GPU, and drivers.
- Hardware encoders trade quality per byte for speed and may not reach very small targets.
- The GUI needs a desktop session; headless machines can use the CLI.

## Development

```
cargo test
```

## License

MIT.
