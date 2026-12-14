#!/bin/bash
# Builds the Android GUI APK (arm64).
#
# Requires: the aarch64-linux-android Rust target, an Android SDK with a
# platform and build-tools, and an NDK.
#
# Optional: set FP_FFMPEG_ROOT to a directory containing bin/ffmpeg,
# bin/ffprobe and lib/*.so (for example an extracted Termux ffmpeg tree).
# Without it the APK builds, but compression cannot run on the device.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
SDK=${ANDROID_SDK_ROOT:-${ANDROID_HOME:-$HOME/Library/Android/sdk}}
API=${ANDROID_API:-35}
TARGET=aarch64-linux-android
OUT=$ROOT/target/android-apk

if [ ! -d "$SDK/platforms" ]; then
  echo "error: Android SDK not found; set ANDROID_SDK_ROOT" >&2
  exit 1
fi
BT=$(ls -d "$SDK"/build-tools/* | sort | tail -1)
ANDROID_JAR=$SDK/platforms/android-$API/android.jar
NDK=${ANDROID_NDK_HOME:-$(ls -d "$SDK"/ndk/* | sort | tail -1)}
HOST_TAG=darwin-x86_64
if [ -d "$NDK/toolchains/llvm/prebuilt/linux-x86_64" ]; then
  HOST_TAG=linux-x86_64
fi
CLANG=$NDK/toolchains/llvm/prebuilt/$HOST_TAG/bin/aarch64-linux-android24-clang

mkdir -p "$OUT"
CARGO_TARGET_AARCH64_LINUX_ANDROID_LINKER=$CLANG \
  cargo build --release --target "$TARGET" --lib

STAGE=$OUT/apk
rm -rf "$STAGE" "$OUT/base.apk" "$OUT/aligned.apk" "$OUT/fp.apk"
mkdir -p "$STAGE/lib/arm64-v8a"
cp "$ROOT/target/$TARGET/release/libffrp.so" "$STAGE/lib/arm64-v8a/"

if [ -n "${FP_FFMPEG_ROOT:-}" ]; then
  python3 "$ROOT/android/patch_sonames.py" "$FP_FFMPEG_ROOT" "$OUT/ffmpeg"
  cp "$OUT/ffmpeg/bin/ffmpeg" "$STAGE/lib/arm64-v8a/libffmpeg.so"
  cp "$OUT/ffmpeg/bin/ffprobe" "$STAGE/lib/arm64-v8a/libffprobe.so"
  cp "$OUT"/ffmpeg/lib/* "$STAGE/lib/arm64-v8a/"
else
  echo "warning: FP_FFMPEG_ROOT is unset; the APK will not bundle FFmpeg" >&2
fi

cd "$OUT"
"$BT/aapt2" link -o base.apk -I "$ANDROID_JAR" --manifest "$ROOT/android/AndroidManifest.xml"
(cd "$STAGE" && zip -q -r "$OUT/base.apk" lib)
"$BT/zipalign" -f -p 4 base.apk aligned.apk

if [ ! -f debug.keystore ]; then
  keytool -genkeypair -keystore debug.keystore -storepass android -keypass android \
    -alias androiddebugkey -dname "CN=Android Debug,O=Android,C=US" \
    -keyalg RSA -keysize 2048 -validity 10000
fi

"$BT/apksigner" sign --ks debug.keystore --ks-pass pass:android \
  --key-pass pass:android --out fp.apk aligned.apk
echo "built $OUT/fp.apk"
