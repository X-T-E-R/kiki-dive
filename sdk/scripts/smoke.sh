#!/usr/bin/env bash
# Reproducible verification for the WU-1.2 RustCUA C ABI + UniFFI SDK workspace.
# Runs: header generation + --check, fmt check, clippy, workspace tests,
#       real C consumer compile/link, offline C smoke, live C smoke against a
#       loopback Named Pipe / UDS E1 stub, and UniFFI Python binding generation.
set -euo pipefail

sdk_dir="$(cd "$(dirname "$0")/.." && pwd)"
cd "$sdk_dir"

echo "== 1. header generate + --check =="
cargo run -q -p cua-driver-bindgen --bin cua-driver-abi-header
cargo run -q -p cua-driver-bindgen --bin cua-driver-abi-header -- --check

echo "== 2. rustfmt check (sdk sources) =="
rustfmt --edition 2024 --config-path rustfmt.toml --check \
  crates/cua-driver-sdk/src/lib.rs \
  crates/cua-driver-sdk/src/abi.rs \
  crates/cua-driver-sdk/src/activity_observer.rs \
  crates/cua-driver-sdk/src/ipc.rs \
  crates/cua-driver-sdk/src/ipc/windows.rs \
  crates/cua-driver-sdk/src/ipc/unix.rs \
  crates/cua-driver-sdk/src/long_call.rs \
  crates/cua-driver-sdk/src/runtime.rs \
  crates/cua-driver-sdk/src/tools.rs \
  crates/cua-driver-sdk/tests/ipc_roundtrip.rs \
  crates/cua-driver-sdk/tests/c_consumer_live.rs \
  crates/cua-driver-sdk/tests/long_call_polling.rs \
  crates/cua-driver-bindgen/src/main.rs \
  crates/cua-driver-bindgen/src/abi_header.rs

echo "== 3. clippy =="
cargo clippy --workspace --all-targets -- -D warnings

echo "== 4. build + workspace tests =="
cargo build -p cua-driver-sdk
cargo test --workspace
CUA_REQUIRE_C_COMPILER=1 cargo test -p cua-driver-sdk --test c_consumer_live -- --nocapture

echo "== 5. direct C consumer compile + offline run =="
cc="${CC:-}"
if [ -z "$cc" ]; then
  for candidate in "C:/Strawberry/c/bin/gcc.exe" /c/Strawberry/c/bin/gcc gcc cc clang; do
    if command -v "$candidate" >/dev/null 2>&1; then
      cc="$candidate"
      break
    fi
  done
fi
if [ -z "$cc" ]; then
  echo "no C compiler found" >&2
  exit 1
fi
if [ -f "$sdk_dir/target/debug/cua_driver_sdk.dll" ]; then
  exe="$sdk_dir/target/debug/c_consumer_smoke.exe"
else
  exe="$sdk_dir/target/debug/c_consumer_smoke"
fi
"$cc" -std=c11 -Wall -Wextra -Werror \
  -I "$sdk_dir/include" \
  "$sdk_dir/tests/c_consumer_smoke.c" \
  -L "$sdk_dir/target/debug" -lcua_driver_sdk \
  -o "$exe"
"$exe"

echo "== 6. UniFFI Python binding generation =="
rm -rf "$sdk_dir/target/uniffi-python"
mkdir -p "$sdk_dir/target/uniffi-python"
cargo run -q -p cua-driver-bindgen --bin cua-driver-bindgen -- generate \
  "$sdk_dir/target/debug/cua_driver_sdk.dll" \
  --language python \
  --out-dir "$sdk_dir/target/uniffi-python"
python -m py_compile "$sdk_dir/target/uniffi-python/cua_driver_sdk.py"

echo "== smoke complete =="
