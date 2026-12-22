#!/usr/bin/env bash
# Build and package a standalone armeabi-v7a (ARM32) Android APK for rustudio.
#
# xbuild (pinned commit e67b501) only supports --arch arm64 and --arch x64.
# This script compiles crates/rustudio-android for armv7-linux-androideabi with
# the Android NDK (API 26, matching manifest.yaml min_sdk_version) and packages
# a standalone signed APK with aapt2 + zipalign + apksigner.
#
# Environment variables:
#   PROFILE                release (default) or debug
#   CARGO_FEATURES         Cargo features (default: live)
#   ANDROID_API            NDK API level for clang wrapper (default: 26)
#   ANDROID_NDK_HOME       Path to Android NDK r25+ (auto-detected if unset)
#   ANDROID_HOME           Path to Android SDK with platforms;android-33 and build-tools
#   OUT_APK                Output APK path (default: dist/rustudio-arm32-<profile>.apk)
#   ARM32_TARGET_FEATURES  Rust target-feature list (default: +vfp3,+neon)
#   X_PEM                  Optional PEM (private key + cert) for release signing

set -euo pipefail

repo="$(CDPATH='' cd -- "$(dirname -- "$0")/../.." && pwd)"
profile="${PROFILE:-release}"
features="${CARGO_FEATURES:-live}"
api="${ANDROID_API:-26}"
out_apk="${OUT_APK:-$repo/dist/rustudio-arm32-${profile}.apk}"
arm32_features="${ARM32_TARGET_FEATURES:-+vfp3,+neon}"
triple="armv7-linux-androideabi"
clang_prefix="armv7a-linux-androideabi"

# Locate Android SDK
sdk="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$sdk" ] || [ ! -d "$sdk" ]; then
  echo "error: set ANDROID_HOME (or ANDROID_SDK_ROOT) to an Android SDK directory" >&2
  exit 1
fi

android_jar="$sdk/platforms/android-33/android.jar"
if [ ! -f "$android_jar" ]; then
  android_jar="$(find "$sdk/platforms" -maxdepth 2 -name android.jar 2>/dev/null | sort -V | tail -n 1 || true)"
fi
if [ -z "$android_jar" ] || [ ! -f "$android_jar" ]; then
  echo "error: no android.jar found under $sdk/platforms (install platforms;android-33)" >&2
  exit 1
fi

build_tools_dir=""
if [ -d "$sdk/build-tools/33.0.2" ]; then
  build_tools_dir="$sdk/build-tools/33.0.2"
else
  build_tools_dir="$(find "$sdk/build-tools" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort -V | tail -n 1 || true)"
fi
if [ -z "$build_tools_dir" ] || [ ! -x "$build_tools_dir/aapt2" ]; then
  echo "error: Android build-tools (aapt2, zipalign, apksigner) not found under $sdk/build-tools" >&2
  exit 1
fi
aapt2="$build_tools_dir/aapt2"
zipalign="$build_tools_dir/zipalign"
apksigner="$build_tools_dir/apksigner"

# Locate Android NDK
ndk="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-${ANDROID_NDK_LATEST_HOME:-}}}"
if [ -z "$ndk" ] || [ ! -d "$ndk" ]; then
  if [ -d "$sdk/ndk" ]; then
    ndk="$(find "$sdk/ndk" -mindepth 1 -maxdepth 1 -type d 2>/dev/null | sort -V | tail -n 1 || true)"
  fi
fi
if [ -z "$ndk" ] || [ ! -d "$ndk" ]; then
  echo "error: set ANDROID_NDK_HOME to an Android NDK r25+ directory" >&2
  exit 1
fi

case "$(uname -s)" in
  Darwin) host_tag="darwin-x86_64" ;;
  *) host_tag="linux-x86_64" ;;
esac
ndk_bin="$ndk/toolchains/llvm/prebuilt/$host_tag/bin"
cc="$ndk_bin/${clang_prefix}${api}-clang"
cxx="$ndk_bin/${clang_prefix}${api}-clang++"
ar="$ndk_bin/llvm-ar"
strip_bin="$ndk_bin/llvm-strip"
readelf_bin="$ndk_bin/llvm-readelf"

for tool in "$cc" "$cxx" "$ar"; do
  if [ ! -x "$tool" ]; then
    echo "error: missing NDK tool: $tool" >&2
    exit 1
  fi
done

if command -v rustup >/dev/null 2>&1; then
  rustup target add "$triple" >/dev/null
fi

cd "$repo"

# Parse workspace version from Cargo.toml (e.g. 0.5.2 -> versionCode 502)
version_name="$(awk -F'"' '/^version *= *"/{print $2; exit}' "$repo/Cargo.toml")"
version_name="${version_name:-0.1.0}"
IFS='.' read -r v_maj v_min v_pat _ <<<"$version_name"
version_code="$(( ${v_maj:-0} * 10000 + ${v_min:-0} * 100 + ${v_pat:-1} ))"
if [ "$version_code" -lt 1 ]; then
  version_code=1
fi

rustflags="${CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_RUSTFLAGS:-}"
if [ -n "$arm32_features" ]; then
  rustflags="-C target-feature=${arm32_features} ${rustflags}"
fi

# The Java side (ImeBridge + WebViewBridge) is embedded as a dex built from
# tools/android/java. The committed dex goes stale when the Java changes, so
# rebuild it whenever a JDK + SDK are at hand (this script already requires
# the SDK); without them, warn instead of silently shipping the old dex.
if [ "${RUSTUDIO_SKIP_DEX:-0}" != "1" ]; then
  if command -v javac >/dev/null 2>&1; then
    if ! bash "$repo/tools/android/build-dex.sh"; then
      echo "warning: build-dex.sh failed; packaging the committed assets/android/ImeBridge.dex (WebViewBridge may be missing)" >&2
    fi
  else
    echo "warning: no javac; packaging the committed assets/android/ImeBridge.dex as-is (run tools/android/build-dex.sh on an SDK machine to refresh it)" >&2
  fi
fi

cargo_args=(build -p rustudio-android --target "$triple" --locked --features "$features")
if [ "$profile" = "release" ]; then
  cargo_args+=(--release)
fi

echo "Building rustudio-android for $triple (armeabi-v7a, profile=$profile, features=$features, api=$api)"
echo "NDK: $ndk"
echo "SDK build-tools: $build_tools_dir"

env \
  "CC_armv7_linux_androideabi=$cc" \
  "CXX_armv7_linux_androideabi=$cxx" \
  "AR_armv7_linux_androideabi=$ar" \
  "CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER=$cc" \
  "CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_RUSTFLAGS=$rustflags" \
  cargo "${cargo_args[@]}"

so_src="$repo/target/$triple/$profile/librustudio_android.so"
if [ ! -f "$so_src" ]; then
  echo "error: expected built library at $so_src" >&2
  exit 1
fi

stage="$(mktemp -d)"
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/res/mipmap-xxxhdpi" "$stage/assets" "$stage/lib/armeabi-v7a"
cp "$so_src" "$stage/lib/armeabi-v7a/librustudio_android.so"

if [ "$profile" = "release" ] && [ -x "$strip_bin" ]; then
  "$strip_bin" --strip-unneeded "$stage/lib/armeabi-v7a/librustudio_android.so"
fi

# Verify ELF architecture and ensure libc++_shared.so is not dynamically needed.
# The architecture verdict comes from the ELF header itself (EI_CLASS=1,
# e_machine=EM_ARM=40, endianness per EI_DATA), not from llvm-readelf's
# human-readable Machine line: piping readelf into `grep -q` under
# `set -o pipefail` can fail a good ARM binary (readelf's output format and
# flush timing are not ours to depend on), which is how a correctly linked
# armv7 .so got rejected here. The readelf header dump is still printed on
# failure so a genuinely wrong-arch artifact stays diagnosable from the log.
so_path="$stage/lib/armeabi-v7a/librustudio_android.so"
if ! python3 - "$so_path" <<'PY'
import struct, sys
with open(sys.argv[1], "rb") as f:
    ident = f.read(20)
if len(ident) < 20 or ident[:4] != b"\x7fELF":
    sys.exit(1)
ei_class, ei_data = ident[4], ident[5]
e_machine = struct.unpack("<H" if ei_data == 1 else ">H", ident[18:20])[0]
sys.exit(0 if (ei_class == 1 and e_machine == 40) else 1)
PY
then
  echo "error: librustudio_android.so is not an ARM32 ELF binary" >&2
  if [ -x "$readelf_bin" ]; then
    "$readelf_bin" -h "$so_path" >&2 || true
  fi
  exit 1
fi
if [ -x "$readelf_bin" ]; then
  dynamic_dump="$("$readelf_bin" -d "$so_path" 2>/dev/null || true)"
  case "$dynamic_dump" in
    *libc++_shared.so*)
      echo "error: librustudio_android.so unexpectedly links libc++_shared.so (expected c++_static)" >&2
      exit 1
      ;;
  esac
fi

cp "$repo/assets/icons/rustudio-512.png" "$stage/res/mipmap-xxxhdpi/ic_launcher.png"
cp "$repo/api-dump.json" "$stage/assets/api-dump.json"

# AndroidManifest.xml matching crates/rustudio-android/manifest.yaml.
# Note: aapt2 unescapes one backslash layer in android:pathPattern, so `.*\\.rbxl`
# compiles to `.*\.rbxl` for Android's PatternMatcher (literal dot).
cat >"$stage/AndroidManifest.xml" <<'EOF'
<?xml version="1.0" encoding="utf-8"?>
<manifest xmlns:android="http://schemas.android.com/apk/res/android"
    package="dev.rustudio.studio">

    <uses-permission android:name="android.permission.INTERNET" />
    <uses-permission android:name="android.permission.ACCESS_NETWORK_STATE" />
    <uses-permission android:name="android.permission.VIBRATE" />
    <uses-permission android:name="android.permission.REORDER_TASKS" />
    <uses-permission android:name="android.permission.MANAGE_EXTERNAL_STORAGE" />
    <uses-permission
        android:name="android.permission.READ_EXTERNAL_STORAGE"
        android:maxSdkVersion="32" />
    <uses-permission
        android:name="android.permission.WRITE_EXTERNAL_STORAGE"
        android:maxSdkVersion="29" />

    <uses-feature
        android:name="android.hardware.vulkan.level"
        android:version="0"
        android:required="false" />
    <uses-feature
        android:name="android.hardware.vulkan.version"
        android:version="4194307"
        android:required="false" />
    <uses-feature
        android:name="android.hardware.touchscreen.multitouch"
        android:required="false" />
    <uses-feature
        android:name="android.hardware.sensor.accelerometer"
        android:required="false" />
    <uses-feature
        android:name="android.hardware.sensor.gyroscope"
        android:required="false" />

    <application
        android:label="rustudio"
        android:icon="@mipmap/ic_launcher"
        android:hasCode="false"
        android:extractNativeLibs="true"
        android:theme="@android:style/Theme.DeviceDefault.NoActionBar.Fullscreen">

        <activity
            android:name="android.app.NativeActivity"
            android:exported="true"
            android:launchMode="standard"
            android:configChanges="orientation|keyboardHidden|keyboard|screenSize|smallestScreenSize|locale|layoutDirection|fontScale|screenLayout|density|uiMode|touchscreen|navigation|mcc|mnc|colorMode|fontWeightAdjustment"
            android:windowSoftInputMode="adjustResize">

            <meta-data
                android:name="android.app.lib_name"
                android:value="rustudio_android" />
            <meta-data
                android:name="android.app.func_name"
                android:value="rustudio_on_create" />

            <intent-filter>
                <action android:name="android.intent.action.MAIN" />
                <category android:name="android.intent.category.LAUNCHER" />
            </intent-filter>

            <intent-filter>
                <action android:name="android.intent.action.VIEW" />
                <category android:name="android.intent.category.DEFAULT" />
                <category android:name="android.intent.category.BROWSABLE" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\.rbxl" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\..*\\.rbxl" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\.rbxlx" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\..*\\.rbxlx" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\.rbxm" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\..*\\.rbxm" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\.rbxmx" />
                <data android:scheme="content" android:mimeType="*/*" android:pathPattern=".*\\..*\\.rbxmx" />
                <data android:scheme="file" android:pathPattern=".*\\.rbxl" />
                <data android:scheme="file" android:pathPattern=".*\\..*\\.rbxl" />
                <data android:scheme="file" android:pathPattern=".*\\.rbxlx" />
                <data android:scheme="file" android:pathPattern=".*\\..*\\.rbxlx" />
                <data android:scheme="file" android:pathPattern=".*\\.rbxm" />
                <data android:scheme="file" android:pathPattern=".*\\..*\\.rbxm" />
                <data android:scheme="file" android:pathPattern=".*\\.rbxmx" />
                <data android:scheme="file" android:pathPattern=".*\\..*\\.rbxmx" />
            </intent-filter>
        </activity>
    </application>
</manifest>
EOF

"$aapt2" compile -o "$stage/res.zip" --dir "$stage/res"
"$aapt2" link \
  -o "$stage/unaligned.apk" \
  -I "$android_jar" \
  --manifest "$stage/AndroidManifest.xml" \
  -A "$stage/assets" \
  --min-sdk-version 26 \
  --target-sdk-version 33 \
  --version-code "$version_code" \
  --version-name "$version_name" \
  "$stage/res.zip"

python3 - "$stage/unaligned.apk" "$stage/lib/armeabi-v7a/librustudio_android.so" <<'PY'
import sys, zipfile
apk_path, so_path = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(apk_path, "a", compression=zipfile.ZIP_DEFLATED) as zf:
    zf.write(so_path, "lib/armeabi-v7a/librustudio_android.so")
PY

"$zipalign" -p -f 4 "$stage/unaligned.apk" "$stage/aligned.apk"

mkdir -p "$(dirname -- "$out_apk")"
if [ -n "${X_PEM:-}" ]; then
  printf '%s\n' "$X_PEM" >"$stage/signing.pem"
  openssl pkcs8 -topk8 -nocrypt -in "$stage/signing.pem" -outform DER -out "$stage/key.pk8"
  openssl x509 -in "$stage/signing.pem" -outform PEM -out "$stage/cert.pem"
  "$apksigner" sign \
    --key "$stage/key.pk8" \
    --cert "$stage/cert.pem" \
    --out "$out_apk" \
    "$stage/aligned.apk"
else
  keytool -genkeypair \
    -keystore "$stage/debug.keystore" \
    -storepass android \
    -alias androiddebugkey \
    -keypass android \
    -keyalg RSA \
    -keysize 2048 \
    -validity 10000 \
    -dname "CN=Android Debug,O=Android,C=US" >/dev/null 2>&1
  "$apksigner" sign \
    --ks "$stage/debug.keystore" \
    --ks-pass pass:android \
    --key-pass pass:android \
    --ks-key-alias androiddebugkey \
    --out "$out_apk" \
    "$stage/aligned.apk"
fi

"$apksigner" verify "$out_apk"
echo "Packaged signed armeabi-v7a APK: $out_apk"
