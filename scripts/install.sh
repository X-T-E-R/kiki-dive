#!/bin/sh
set -eu

version=${KIKIDIVE_VERSION:-latest}
# R7-04: Align default Unix install path with Windows installer, troubleshooting guide, and dive-cli.mjs.
bin=${KIKIDIVE_INSTALL_DIR:-$HOME/.kikidive/bin}
repo=https://github.com/X-T-E-R/kiki-dive
if [ "$version" = latest ]; then
    base=${KIKIDIVE_BASE_URL:-$repo/releases/latest/download}
else
    base=${KIKIDIVE_BASE_URL:-$repo/releases/download/$version}
fi

fail() {
    printf 'Kiki Dive: %s\n' "$1" >&2
    exit 1
}

case "$(uname -s)" in
    Linux) platform=unknown-linux-gnu ;;
    Darwin) platform=apple-darwin ;;
    *) fail "Unsupported operating system: $(uname -s)" ;;
esac
case "$(uname -m)" in
    x86_64|amd64) arch=x86_64 ;;
    arm64|aarch64) arch=aarch64 ;;
    *) fail "Unsupported architecture: $(uname -m)" ;;
esac
asset=kikidive-$arch-$platform.tar.gz
mkdir -p "$bin"
bin=$(CDPATH='' cd "$bin" && pwd)
[ ! -d "$bin/kikidive" ] || fail "$bin/kikidive is a directory"

# R7-01: Unpack every release into an immutable private versioned directory
# (keeping runtime shared libraries and `assets/scrcpy-server-v4.0.jar` isolated
# from shared `$bin`) and switch `$bin/kikidive` with a single atomic rename.
case "$bin" in
    */.kikidive/bin) releases_root="$(dirname "$bin")/releases" ;;
    *) releases_root="$bin/.kikidive-releases" ;;
esac
mkdir -p "$releases_root"

stage=$(mktemp -d "$releases_root/.stage.XXXXXXXX")
release_dir=""
activated=0
cleanup() {
    if [ "$activated" -ne 1 ] && [ -n "$release_dir" ] && [ -d "$release_dir" ]; then
        rm -rf "$release_dir"
    fi
    rm -rf "$stage"
}
trap cleanup 0
trap 'exit 1' HUP INT TERM

# Only an absent release asset permits a source build. A transport error or
# a missing checksum must never turn a failed verification into an install.
fetch() {
    url=${base%/}/$1
    if command -v curl >/dev/null 2>&1; then
        if code=$(curl -fsSL -o "$stage/$1" -w '%{http_code}' "$url"); then
            return 0
        fi
    elif command -v wget >/dev/null 2>&1; then
        if wget -S -O "$stage/$1" "$url" 2>"$stage/response"; then
            return 0
        fi
        code=$(awk '/^[[:space:]]*HTTP\// {code=$2} END {print code}' "$stage/response")
    else
        fail 'Install curl or wget to download Kiki Dive.'
    fi
    case "$code" in
        404|410) return 44 ;;
        *) return 1 ;;
    esac
}

if fetch "$asset"; then
    fetch SHA256SUMS || fail 'Could not download SHA256SUMS.'
    expected=$(awk -v name="$asset" '
        { sub(/\r$/, ""); sub(/^\*/, "", $2); sub(/^\.\//, "", $2) }
        NF == 2 && $2 == name { n++; hash=tolower($1) }
        END { if (n != 1 || length(hash) != 64 || hash ~ /[^0-9a-f]/) exit 1; print hash }
    ' "$stage/SHA256SUMS") || fail "Missing or invalid SHA256SUMS entry for $asset."
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum <"$stage/$asset")
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 <"$stage/$asset")
    else
        fail 'Install sha256sum or shasum to verify the download.'
    fi
    [ "${actual%% *}" = "$expected" ] || fail "SHA256 mismatch for $asset."
    printf 'SHA256 verified: %s\n' "$asset"
    # Reject unsafe paths before unpacking.
    tar -tzf "$stage/$asset" >"$stage/contents"
    if awk '/^\// || /(^|\/)\.\.(\/|$)/ { found=1 } END { exit !found }' "$stage/contents"; then
        fail "Archive $asset contains unsafe paths."
    fi
    entry=$(awk -F/ '$NF == "kikidive" { n++; file=$0 } END { if (n != 1) exit 1; print file }' "$stage/contents") ||
        fail "Expected one kikidive executable in $asset."
    mkdir -p "$stage/unpacked"
    tar -xzf "$stage/$asset" -C "$stage/unpacked"
    exe_src="$stage/unpacked/$entry"
    src_dir=$(dirname "$exe_src")
else
    status=$?
    [ "$status" = 44 ] || fail "Could not download $asset."
    if [ "${KIKIDIVE_NO_BUILD:-0}" = 1 ] || ! command -v cargo >/dev/null 2>&1; then
        fail "No prebuilt archive available for $arch-$platform at $version."
    fi
    command -v git >/dev/null 2>&1 || fail 'Install git to build Kiki Dive from source.'
    printf 'No %s available. Building kikidive with Cargo.\n' "$asset" >&2
    if [ "$version" = latest ]; then
        git clone --depth 1 "$repo" "$stage/src"
    else
        git clone --depth 1 --branch "$version" "$repo" "$stage/src"
    fi
    (
        cd "$stage/src"
        CARGO_TARGET_DIR="$stage/target" cargo build --release --locked -p rust-cua --bin kikidive
    )
    src_dir="$stage/target/release"
    exe_src="$src_dir/kikidive"
    if [ -f "$stage/src/crates/cua-devices-android/assets/scrcpy-server-v4.0.jar" ]; then
        mkdir -p "$src_dir/assets"
        cp "$stage/src/crates/cua-devices-android/assets/scrcpy-server-v4.0.jar" "$src_dir/assets/"
        if [ -f "$stage/src/crates/cua-devices-android/assets/scrcpy-server-LICENSE" ]; then
            cp "$stage/src/crates/cua-devices-android/assets/scrcpy-server-LICENSE" "$src_dir/assets/"
        fi
    fi
fi

[ -s "$exe_src" ] || fail 'The built or downloaded executable is empty.'
chmod 755 "$exe_src"

# Assemble complete immutable release payload before switching `$bin/kikidive`.
mkdir -p "$stage/release"
cp -p "$exe_src" "$stage/release/kikidive"
chmod 755 "$stage/release/kikidive"
for lib in "$src_dir"/*.dylib "$src_dir"/*.so "$src_dir"/*.so.*; do
    if [ -e "$lib" ] || [ -L "$lib" ]; then
        cp -a "$lib" "$stage/release/"
    fi
done
if [ -d "$src_dir/assets" ]; then
    cp -R "$src_dir/assets" "$stage/release/assets"
fi
for notice in LICENSE-MIT LICENSE-APACHE NOTICE THIRD_PARTY_LICENSES; do
    if [ -e "$src_dir/$notice" ]; then
        cp -R "$src_dir/$notice" "$stage/release/$notice"
    fi
done

safe_version=$(printf '%s' "$version" | tr -c 'A-Za-z0-9._-' '_')
stamp=$(date -u +%Y%m%d%H%M%S 2>/dev/null || echo 0)
release_dir="$releases_root/${safe_version}-${stamp}-$$"
mv "$stage/release" "$release_dir"

# Atomic single-rename entrypoint swap; sibling libraries in `$bin` are never modified.
ln -s "$release_dir/kikidive" "$stage/kikidive.link"
mv -f "$stage/kikidive.link" "$bin/kikidive"
activated=1

printf 'Installed %s/kikidive -> %s/kikidive\n' "$bin" "$release_dir"
case ":${PATH:-}:" in
    *":$bin:"*) ;;
    *)
        quoted=$(printf '%s' "$bin" | sed "s/'/'\\\\''/g")
        printf "Install directory is not on PATH. Run:\nexport PATH='%s':\$PATH\n" "$quoted" >&2
        ;;
esac
printf 'Default config path: ~/.kikidive/config.toml\n'
printf 'Next step: kikidive doctor --no-hud\n'
