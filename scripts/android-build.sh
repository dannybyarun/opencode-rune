#!/usr/bin/env bash
# Build an APK for the OpenCode (Rune) Android shell without Gradle.
#
# Adapted from Rune's `scripts/android-run.sh`: same aapt2/d8/zip/zipalign/apksigner pipeline,
# different repo root and app path, and the Kotlin host is fetched from the Rune revision this
# workspace pins instead of living in-tree.
#
# Usage: scripts/android-build.sh [--release] [--abi arm64-v8a|x86_64] [--build-only]
#
# Requires: ANDROID_HOME (or ANDROID_SDK_ROOT) with platform-tools, a platforms/android-35,
# build-tools (aapt2, d8, zipalign, apksigner), an NDK; a Rust target for the ABI; JDK for
# keytool; and kotlinc on PATH.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="apps/android"
PKG="opencode-android"
LIB_STEM="opencode_android"
PROFILE="debug"
CARGO_PROFILE_ARGS=()
ABI="arm64-v8a"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --release) PROFILE="release"; CARGO_PROFILE_ARGS=(--release) ;;
    --abi) shift; ABI="$1" ;;
    --build-only) : ;;
    --help|-h) sed -n '2,14p' "$0"; exit 0 ;;
    *) echo "unknown argument: $1" >&2; exit 2 ;;
  esac
  shift
done

case "$ABI" in
  arm64-v8a) TARGET="aarch64-linux-android" ;;
  x86_64) TARGET="x86_64-linux-android" ;;
  *) echo "unsupported ABI: $ABI (expected arm64-v8a or x86_64)" >&2; exit 2 ;;
esac

SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$SDK" ] || [ ! -d "$SDK" ]; then
  echo "ANDROID_HOME (or ANDROID_SDK_ROOT) is not set" >&2
  exit 1
fi

NDK="${ANDROID_NDK_LATEST_HOME:-${ANDROID_NDK_HOME:-}}"
if [ -z "$NDK" ] && [ -d "$SDK/ndk" ]; then
  NDK="$(ls -1d "$SDK"/ndk/* 2>/dev/null | sort -V | tail -n 1)"
fi
if [ -z "$NDK" ] || [ ! -d "$NDK" ]; then
  echo "Android NDK not found (set ANDROID_NDK_LATEST_HOME or ANDROID_NDK_HOME)" >&2
  exit 1
fi

PLATFORM_DIR="$(ls -1d "$SDK"/platforms/android-* 2>/dev/null | sort -V | tail -n 1)"
BUILD_TOOLS="$(ls -1d "$SDK"/build-tools/* 2>/dev/null | sort -V | tail -n 1)"
ANDROID_JAR="$PLATFORM_DIR/android.jar"
for tool in aapt2 d8 zipalign apksigner; do
  if [ ! -x "$BUILD_TOOLS/$tool" ]; then
    echo "missing $BUILD_TOOLS/$tool (Android SDK build-tools)" >&2
    exit 1
  fi
done
if [ ! -f "$ANDROID_JAR" ]; then
  echo "missing $ANDROID_JAR (Android SDK platform)" >&2
  exit 1
fi

HOST_OS="$(uname -s)"
case "$HOST_OS" in
  Linux) PREBUILT="linux-x86_64" ;;
  Darwin) PREBUILT="darwin-x86_64" ;;
  *) echo "unsupported host OS: $HOST_OS" >&2; exit 1 ;;
esac

NDK_BIN="$NDK/toolchains/llvm/prebuilt/$PREBUILT/bin"
CC_PATH="$(ls -1 "$NDK_BIN/$TARGET"*-clang 2>/dev/null | sort -V | tail -n 1)"
AR_PATH="$NDK_BIN/llvm-ar"
if [ -z "$CC_PATH" ] || [ ! -x "$CC_PATH" ]; then
  echo "Android NDK clang not found for $TARGET in $NDK_BIN" >&2
  exit 1
fi

TARGET_ENV="${TARGET//-/_}"
TARGET_UPPER="$(printf '%s' "$TARGET_ENV" | tr '[:lower:]' '[:upper:]')"
export "CC_${TARGET_ENV}=$CC_PATH"
export "AR_${TARGET_ENV}=$AR_PATH"
export "CARGO_TARGET_${TARGET_UPPER}_LINKER=$CC_PATH"

# Rune pins every git dependency to one revision; the Kotlin host in `crates/rune/android`
# must be that revision's, because it loads this crate's `.so` by name.
RUNE_PIN="$(grep -o '"https://github.com/anomalyco/rune", rev = "[0-9a-f]*' "$ROOT/Cargo.toml" | head -1 | sed 's/.*rev = "//')"
if [ -z "$RUNE_PIN" ]; then
  echo "could not read the Rune revision pin from Cargo.toml" >&2
  exit 1
fi

HOST_DIR="${RUNE_ANDROID_HOST_DIR:-$ROOT/target/rune-android-host/$RUNE_PIN}"
KOTLIN_SRC="$HOST_DIR/crates/rune/android/src/main/java/dev/rune"
# A restored build cache can leave the directory behind without the sources; check for .kt files.
if [ ! -d "$KOTLIN_SRC" ] || ! compgen -G "$KOTLIN_SRC/*.kt" >/dev/null; then
  echo "Fetching Rune $RUNE_PIN Android host..."
  rm -rf "$HOST_DIR"
  mkdir -p "$HOST_DIR"
  curl -fsSL "https://codeload.github.com/anomalyco/rune/tar.gz/$RUNE_PIN" \
    | tar xz -C "$HOST_DIR" --strip-components=1 \
        "rune-$RUNE_PIN/crates/rune/android/src/main/java"
  if ! compgen -G "$KOTLIN_SRC/*.kt" >/dev/null; then
    echo "Rune Android host sources are missing after the download" >&2
    exit 1
  fi
fi

echo "Building $PKG ($TARGET, $PROFILE)..."
cargo build --manifest-path "$ROOT/Cargo.toml" --target "$TARGET" -p "$PKG" "${CARGO_PROFILE_ARGS[@]}"

SO_PATH="$ROOT/target/$TARGET/$PROFILE/lib${LIB_STEM}.so"
if [ ! -f "$SO_PATH" ]; then
  echo "expected shared library not found: $SO_PATH" >&2
  exit 1
fi

OUT="$ROOT/target/android/$PKG/$ABI"
rm -rf "$OUT"
mkdir -p "$OUT/classes" "$OUT/dex" "$OUT/apk/lib/$ABI"

# The bundled server (Alpine rootfs + opencode + proot) only exists for arm64; other ABIs build
# the client alone. Downloads are cached under target/android-runtime-work.
if [ "$ABI" = "arm64-v8a" ] && [ "${SKIP_RUNTIME:-0}" != "1" ]; then
  echo "Staging the bundled OpenCode runtime (rootfs + proot)..."
  python3 "$ROOT/scripts/android-runtime.py" \
    --work "$ROOT/target/android-runtime-work" \
    --assets "$OUT/apk/assets/opencode" \
    --jni "$OUT/apk/lib/$ABI"
elif [ "$ABI" != "arm64-v8a" ]; then
  echo "warning: no bundled server for $ABI; building the client only" >&2
fi

echo "Compiling Kotlin host (dev.rune) and app services..."
KOTLIN_APP_SRC="$ROOT/$APP_DIR/kotlin"
KOTLIN_FILES=("$KOTLIN_SRC"/*.kt)
if [ -d "$KOTLIN_APP_SRC" ]; then
  while IFS= read -r f; do KOTLIN_FILES+=("$f"); done < <(find "$KOTLIN_APP_SRC" -name '*.kt' -print)
fi
kotlinc -cp "$ANDROID_JAR" -jvm-target 11 -d "$OUT/classes.jar" "${KOTLIN_FILES[@]}"

KOTLINC_BIN="$(command -v kotlinc)"
KOTLIN_HOME="$(cd "$(dirname "$KOTLINC_BIN")/.." && pwd)"
KOTLIN_STDLIB=""
for candidate in "$KOTLIN_HOME/lib/kotlin-stdlib.jar" "$KOTLIN_HOME/libexec/lib/kotlin-stdlib.jar"; do
  if [ -f "$candidate" ]; then KOTLIN_STDLIB="$candidate"; break; fi
done

D8_INPUTS=("$OUT/classes.jar")
if [ -n "$KOTLIN_STDLIB" ]; then
  D8_INPUTS+=("$KOTLIN_STDLIB")
else
  echo "warning: kotlin-stdlib.jar not found; the APK will crash at runtime" >&2
fi

"$BUILD_TOOLS/d8" --lib "$ANDROID_JAR" --min-api 26 --output "$OUT/dex" "${D8_INPUTS[@]}"

echo "Packaging APK..."
"$BUILD_TOOLS/aapt2" link -I "$ANDROID_JAR" --manifest "$ROOT/$APP_DIR/AndroidManifest.xml" -o "$OUT/unaligned.apk"

cp "$OUT/dex/classes.dex" "$OUT/apk/classes.dex"
cp "$SO_PATH" "$OUT/apk/lib/$ABI/lib${LIB_STEM}.so"
(cd "$OUT/apk" && zip -q -r "$OUT/unaligned.apk" classes.dex "lib/$ABI")
if [ -d "$OUT/apk/assets" ]; then
  (cd "$OUT/apk" && zip -q -r "$OUT/unaligned.apk" assets)
fi

"$BUILD_TOOLS/zipalign" -f -p 4 "$OUT/unaligned.apk" "$OUT/aligned.apk"

KEYSTORE="$OUT/debug.keystore"
keytool -genkeypair -noprompt \
  -keystore "$KEYSTORE" -storepass android -keypass android \
  -alias androiddebugkey -keyalg RSA -keysize 2048 -validity 10000 \
  -dname "CN=Rune Debug,O=Rune,C=US" >/dev/null 2>&1

APK="$OUT/${PKG}-${ABI}.apk"
"$BUILD_TOOLS/apksigner" sign --ks "$KEYSTORE" --ks-pass pass:android --key-pass pass:android \
  --out "$APK" "$OUT/aligned.apk"

echo "Built APK: $APK"
