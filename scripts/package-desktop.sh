#!/bin/bash
# Builds "dist/Kiki Dive.app" for the Mac it runs on, with the speech libraries
# and the transcription worker inside. Signed ad hoc unless
# KIKIDIVE_SIGN_IDENTITY names a certificate.
#   scripts/package-desktop.sh [--no-build] [--profile <cargo profile>]
set -euo pipefail
cd "$(dirname "$0")/.."

build=1 profile=release
while [ $# -gt 0 ]; do
  case $1 in
    --no-build) build=0 ;;
    --profile) profile=$2; shift ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
target=${CARGO_TARGET_DIR:-$PWD/target}
worker=$PWD/workers/voice-transcribe
worker_target=$target/voice-transcribe
dir=$([ "$profile" = dev ] && echo debug || echo "$profile")
if [ "$(uname -m)" = arm64 ]; then
  worker_features=(--no-default-features --features metal)
else
  worker_features=(--no-default-features)
fi

if [ $build = 1 ]; then
  cargo build --locked --profile "$profile" -p kiki-dive
  CARGO_TARGET_DIR=$worker_target cargo build --locked --profile "$profile" \
    --manifest-path "$worker/Cargo.toml" "${worker_features[@]}"
fi

version=$(sed -n 's/^version = "\(.*\)"/\1/p' apps/kiki-dive/Cargo.toml | head -1)
app="$PWD/dist/Kiki Dive.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS/assets" "$app/Contents/Frameworks" "$app/Contents/Resources"
cp "$target/$dir/kiki-dive" "$worker_target/$dir/voice-transcribe" "$app/Contents/MacOS/"
# R7-01: Bundle verified scrcpy-server v4.0 JAR at <exe_dir>/assets/scrcpy-server-v4.0.jar
scrcpy_jar="crates/cua-devices-android/assets/scrcpy-server-v4.0.jar"
[ -f "$scrcpy_jar" ] || { echo "Missing required $scrcpy_jar" >&2; exit 1; }
cp "$scrcpy_jar" "$app/Contents/MacOS/assets/scrcpy-server-v4.0.jar"
if [ -f "crates/cua-devices-android/assets/scrcpy-server-LICENSE" ]; then
  cp "crates/cua-devices-android/assets/scrcpy-server-LICENSE" "$app/Contents/MacOS/assets/scrcpy-server-LICENSE"
  cp "crates/cua-devices-android/assets/scrcpy-server-LICENSE" "$app/Contents/Resources/scrcpy-server-LICENSE"
fi
cp LICENSE-MIT LICENSE-APACHE NOTICE "$app/Contents/Resources/"
cp -R THIRD_PARTY_LICENSES "$app/Contents/Resources/"

# The libraries the executable names by @rpath, and those they name in turn.
exe="$app/Contents/MacOS/kiki-dive"
pending=("$exe")
while [ ${#pending[@]} -gt 0 ]; do
  file=${pending[0]}
  pending=("${pending[@]:1}")
  while read -r library; do
    [ -e "$app/Contents/Frameworks/$library" ] && continue
    # Beside the executable, or in deps/ where this version of Cargo has one.
    source=$(find "$target/$dir" -maxdepth 2 -name "$library" | head -1)
    [ -n "$source" ] || { echo "$library, which $(basename "$file") needs, was not built" >&2; exit 1; }
    cp -L "$source" "$app/Contents/Frameworks/$library"
    chmod u+w "$app/Contents/Frameworks/$library"
    pending+=("$app/Contents/Frameworks/$library")
  done < <(otool -L "$file" | sed -n 's/^[[:space:]]*@rpath\/\([^ ]*\) .*/\1/p')
done
# Only the bundle's own copies: a build machine's paths mean nothing elsewhere.
otool -l "$exe" | sed -n '/LC_RPATH/,/path/s/^ *path \(.*\) (offset.*/\1/p' | while read -r path; do
  install_name_tool -delete_rpath "$path" "$exe"
done
install_name_tool -add_rpath @executable_path/../Frameworks "$exe"

icons=$(mktemp -d)/AppIcon.iconset
mkdir "$icons"
for size in 16 32 128 256 512; do
  sips -z $size $size apps/kiki-dive/assets/app/icon.png --out "$icons/icon_${size}x$size.png" >/dev/null
  sips -z $((size * 2)) $((size * 2)) apps/kiki-dive/assets/app/icon.png --out "$icons/icon_${size}x$size@2x.png" >/dev/null
done
iconutil -c icns "$icons" -o "$app/Contents/Resources/AppIcon.icns"
rm -rf "$(dirname "$icons")"

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>zh_CN</string>
  <key>CFBundleDisplayName</key><string>Kiki Dive</string>
  <key>CFBundleExecutable</key><string>kiki-dive</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundleIdentifier</key><string>dev.kikidive.desktop</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Kiki Dive</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>用于语音输入、唤醒词和麦克风测试。</string>
  <key>NSAppleEventsUsageDescription</key><string>用于按你的要求操作其他应用。</string>
</dict>
</plist>
PLIST

identity=${KIKIDIVE_SIGN_IDENTITY:--}
find "$app/Contents/Frameworks" "$app/Contents/MacOS" -maxdepth 1 -type f -print0 |
  xargs -0 codesign --force --timestamp=none --sign "$identity"
codesign --force --timestamp=none --sign "$identity" "$app"
codesign --verify --deep --strict "$app"
du -sh "$app"
