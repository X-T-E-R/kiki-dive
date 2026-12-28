#!/bin/sh
set -eu

version=${KIKIDIVE_VERSION:-latest}
bin=${KIKIDIVE_INSTALL_DIR:-${XDG_BIN_HOME:-$HOME/.local/bin}}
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
stage=$(mktemp -d "$bin/.kikidive.XXXXXXXX")
trap 'rm -rf "$stage"' 0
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
    # Extract kikidive and any sibling runtime shared libraries (*.dylib / *.so*),
    # rejecting unsafe paths before unpacking.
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
fi

[ -s "$exe_src" ] || fail 'The built or downloaded executable is empty.'
chmod 755 "$exe_src"
for lib in "$src_dir"/*.dylib "$src_dir"/*.so "$src_dir"/*.so.*; do
    if [ -e "$lib" ] || [ -L "$lib" ]; then
        name=$(basename "$lib")
        rm -f "$bin/$name"
        cp -a "$lib" "$bin/$name"
    fi
done
mv -f "$exe_src" "$bin/kikidive"
printf 'Installed %s/kikidive\n' "$bin"
case ":${PATH:-}:" in
    *":$bin:"*) ;;
    *)
        quoted=$(printf '%s' "$bin" | sed "s/'/'\\\\''/g")
        printf "Install directory is not on PATH. Run:\nexport PATH='%s':\$PATH\n" "$quoted" >&2
        ;;
esac
printf 'Default config path: ~/.kikidive/config.toml\n'
printf 'Next step: kikidive doctor\n'
