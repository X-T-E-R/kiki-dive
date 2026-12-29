#!/usr/bin/env bash
# Build the Kiki Android input probe fixture (dev.kikidive.inputprobe) with only the
# Android SDK command-line tools + JDK: aapt2 -> javac -> d8 -> jar -> zipalign -> apksigner.
#
# Test fixture only; never shipped with the product. No Gradle wrapper is needed.
#
# Usage:
#   tools/android-input-probe/build.sh
# Environment:
#   ANDROID_HOME / ANDROID_SDK_ROOT  Android SDK root (auto-detected when unset)
#   JAVA_HOME                        JDK root (fallback: java tools on PATH)
# Output:
#   tools/android-input-probe/build/input-probe.apk   signed with a throwaway debug key
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
MANIFEST="$HERE/app/src/main/AndroidManifest.xml"
JAVA_SRC="$HERE/app/src/main/java/dev/kikidive/inputprobe/InputProbeActivity.java"
OUT="$HERE/build"
PKG_NAME="dev.kikidive.inputprobe"
MIN_SDK=29
TARGET_SDK=33

die() {
    echo "build.sh: $*" >&2
    exit 1
}

# --- locate Android SDK -------------------------------------------------------------------
SDK="${ANDROID_HOME:-${ANDROID_SDK_ROOT:-}}"
if [ -z "$SDK" ] && [ -n "${LOCALAPPDATA:-}" ] && [ -d "$LOCALAPPDATA/Android/Sdk" ]; then
    if command -v cygpath >/dev/null 2>&1; then
        SDK="$(cygpath -u "$LOCALAPPDATA")/Android/Sdk"
    else
        SDK="$LOCALAPPDATA/Android/Sdk"
    fi
fi
if [ -z "$SDK" ]; then
    for cand in "$HOME/Android/Sdk" "$HOME/Library/Android/sdk"; do
        if [ -d "$cand" ]; then
            SDK="$cand"
            break
        fi
    done
fi
[ -n "$SDK" ] && [ -d "$SDK" ] || die "Android SDK not found; set ANDROID_HOME"

# --- locate build-tools (prefer newest) ---------------------------------------------------
BT=""
if [ -d "$SDK/build-tools" ]; then
    BT_VER="$(ls -1 "$SDK/build-tools" | sort -V | tail -n 1)"
    BT="$SDK/build-tools/$BT_VER"
fi
[ -n "$BT" ] && [ -d "$BT" ] || die "no build-tools under $SDK/build-tools"

sdk_tool() {
    local name="$1"
    if [ -x "$BT/$name" ]; then
        echo "$BT/$name"
    elif [ -x "$BT/$name.exe" ]; then
        echo "$BT/$name.exe"
    elif [ -f "$BT/$name.bat" ]; then
        echo "$BT/$name.bat"
    elif command -v "$name" >/dev/null 2>&1; then
        command -v "$name"
    else
        die "missing $name in $BT"
    fi
}

run_bat() {
    # Run a .bat wrapper; MSYS bash can execute .bat directly, but go through cmd.exe when present.
    local tool="$1"
    shift
    case "$tool" in
        *.bat)
            if command -v cmd.exe >/dev/null 2>&1; then
                cmd.exe //c "$(cygpath -w "$tool" 2>/dev/null || echo "$tool")" "$@"
            else
                "$tool" "$@"
            fi
            ;;
        *)
            "$tool" "$@"
            ;;
    esac
}

AAPT2="$(sdk_tool aapt2)"
D8="$(sdk_tool d8)"
ZIPALIGN="$(sdk_tool zipalign)"
APKSIGNER="$(sdk_tool apksigner)"

# --- locate android.jar (prefer newest platform) ------------------------------------------
ANDROID_JAR=""
if [ -d "$SDK/platforms" ]; then
    for p in $(ls -1 "$SDK/platforms" | sort -V -r); do
        if [ -f "$SDK/platforms/$p/android.jar" ]; then
            ANDROID_JAR="$SDK/platforms/$p/android.jar"
            break
        fi
    done
fi
[ -n "$ANDROID_JAR" ] || die "no platforms/*/android.jar under $SDK"

# --- locate JDK tools ---------------------------------------------------------------------
JAVAC="${JAVA_HOME:+$JAVA_HOME/bin/}javac"
JAR="${JAVA_HOME:+$JAVA_HOME/bin/}jar"
KEYTOOL="${JAVA_HOME:+$JAVA_HOME/bin/}keytool"
command -v "$JAVAC" >/dev/null 2>&1 || JAVAC="$(command -v javac || true)"
command -v "$JAR" >/dev/null 2>&1 || JAR="$(command -v jar || true)"
command -v "$KEYTOOL" >/dev/null 2>&1 || KEYTOOL="$(command -v keytool || true)"
[ -n "$JAVAC" ] && [ -x "$JAVAC" ] || die "javac not found; set JAVA_HOME or add JDK bin to PATH"
[ -n "$JAR" ] && [ -x "$JAR" ] || die "jar not found; set JAVA_HOME or add JDK bin to PATH"
[ -n "$KEYTOOL" ] && [ -x "$KEYTOOL" ] || die "keytool not found; set JAVA_HOME or add JDK bin to PATH"

echo "SDK:         $SDK"
echo "build-tools: $BT"
echo "android.jar: $ANDROID_JAR"

rm -rf "$OUT"
mkdir -p "$OUT/gen" "$OUT/classes" "$OUT/dex" "$OUT/pkg"

# --- 1. link manifest/resources -----------------------------------------------------------
"$AAPT2" link \
    -o "$OUT/pkg/base.apk" \
    -I "$ANDROID_JAR" \
    --manifest "$MANIFEST" \
    --java "$OUT/gen" \
    --min-sdk-version "$MIN_SDK" \
    --target-sdk-version "$TARGET_SDK"

# --- 2. compile Java ----------------------------------------------------------------------
SOURCES=("$JAVA_SRC")
R_JAVA="$OUT/gen/$PKG_NAME/R.java"
[ -f "$R_JAVA" ] && SOURCES+=("$R_JAVA")
"$JAVAC" -encoding UTF-8 -source 8 -target 8 -Xlint:-options \
    -bootclasspath "$ANDROID_JAR" -classpath "$ANDROID_JAR" \
    -d "$OUT/classes" "${SOURCES[@]}"

(cd "$OUT/classes" && "$JAR" cf "$OUT/classes.jar" .)

# --- 3. dex -------------------------------------------------------------------------------
run_bat "$D8" --lib "$ANDROID_JAR" --min-api "$MIN_SDK" --output "$OUT/dex" "$OUT/classes.jar"

# --- 4. add classes.dex to the APK --------------------------------------------------------
cp "$OUT/pkg/base.apk" "$OUT/pkg/unaligned.apk"
(cd "$OUT/dex" && "$JAR" uf "$OUT/pkg/unaligned.apk" classes.dex)

# --- 5. align + sign with a throwaway debug key -------------------------------------------
"$ZIPALIGN" -f 4 "$OUT/pkg/unaligned.apk" "$OUT/pkg/aligned.apk"

KEYSTORE="$OUT/debug.keystore"
if [ ! -f "$KEYSTORE" ]; then
    "$KEYTOOL" -genkeypair -v \
        -keystore "$KEYSTORE" \
        -storepass android -keypass android \
        -alias probe -keyalg RSA -keysize 2048 -validity 10000 \
        -dname "CN=Kiki Input Probe, O=Probe Fixture, C=CN" >/dev/null
fi

run_bat "$APKSIGNER" sign \
    --ks "$KEYSTORE" --ks-key-alias probe \
    --ks-pass pass:android --key-pass pass:android \
    --out "$OUT/input-probe.apk" \
    "$OUT/pkg/aligned.apk"

run_bat "$APKSIGNER" verify "$OUT/input-probe.apk"

echo "Built: $OUT/input-probe.apk"
