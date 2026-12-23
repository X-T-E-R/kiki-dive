#!/bin/sh
set -eu

version=${KIKIDIVE_VERSION:-${DESKDIVE_VERSION:-latest}}
bin=${KIKIDIVE_INSTALL_DIR:-${DESKDIVE_INSTALL_DIR:-${XDG_BIN_HOME:-$HOME/.local/bin}}}
repo=https://github.com/X-T-E-R/kiki-dive
base_url=${KIKIDIVE_BASE_URL:-${DESKDIVE_BASE_URL:-}}
if [ "$version" = latest ]; then
    base=${base_url:-$repo/releases/latest/download}
else
    base=${base_url:-$repo/releases/download/$version}
fi

fail() {
    printf 'Kiki Dive: %s\n' "$1" >&2
    exit 1
}

case "$(uname -s):$(uname -m)" in
    Linux:x86_64|Linux:amd64)
        arch=x86_64
        platform=unknown-linux-gnu
        prebuilt=1
        ;;
    Linux:arm64|Linux:aarch64)
        arch=aarch64
        platform=unknown-linux-gnu
        prebuilt=0
        ;;
    Darwin:arm64|Darwin:aarch64)
        arch=aarch64
        platform=apple-darwin
        prebuilt=1
        ;;
    Darwin:x86_64|Darwin:amd64)
        arch=x86_64
        platform=apple-darwin
        prebuilt=0
        ;;
    *) fail "Unsupported platform: $(uname -s) $(uname -m)" ;;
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

if [ "$prebuilt" = 1 ] && fetch "$asset"; then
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
    # Extract only the binary, whether at the root or in a release directory.
    tar -tzf "$stage/$asset" >"$stage/contents"
    entry=$(awk -F/ '$NF == "kikidive" { n++; file=$0 } END { if (n != 1) exit 1; print file }' "$stage/contents") ||
        fail "Expected one kikidive executable in $asset."
    tar -xOzf "$stage/$asset" -- "$entry" >"$stage/kikidive"
else
    status=$?
    if [ "$prebuilt" = 1 ]; then
        [ "$status" = 44 ] || fail "Could not download $asset."
    fi
    if [ "${KIKIDIVE_NO_BUILD:-${DESKDIVE_NO_BUILD:-0}}" = 1 ] || ! command -v cargo >/dev/null 2>&1; then
        fail "No prebuilt archive available for $arch-$platform at $version."
    fi
    printf 'No %s available. Building the Kiki Dive CLI with Cargo.\n' "$asset" >&2
    set -- install --locked --no-default-features --git "${repo}.git" rust-cua --bin kikidive --root "$stage/build"
    if [ "$version" != latest ]; then set -- "$@" --tag "$version"; fi
    cargo "$@"
    mv "$stage/build/bin/kikidive" "$stage/kikidive"
fi

[ -s "$stage/kikidive" ] || fail 'The downloaded executable is empty.'
chmod 755 "$stage/kikidive"
mv -f "$stage/kikidive" "$bin/kikidive"
printf 'Installed %s/kikidive\n' "$bin"
case ":${PATH:-}:" in
    *":$bin:"*) ;;
    *)
        quoted=$(printf '%s' "$bin" | sed "s/'/'\\\\''/g")
        printf "Install directory is not on PATH. Run:\nexport PATH='%s':\$PATH\n" "$quoted" >&2
        ;;
esac
printf 'Next step: kikidive doctor\n'
printf 'Desktop app (Windows x64): download kiki-dive-<version>-windows-x64.zip from %s/releases\n' "$repo"
