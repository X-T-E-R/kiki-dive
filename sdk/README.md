# cua-driver-sdk

Kiki Dive 的 IPC-only 驱动 SDK：版本化 C ABI、UniFFI 壳层、头文件与绑定生成工具链。所有操作只通过 `CoreIpcClient` 向本机驻留服务发 `IpcWireEnvelope<CoreIpcRequest>`，不链接原生桌面写端，也不在 `sdk/` 生产代码里打开任何 listener/server。

## 布局

- `sdk/`：独立 Cargo workspace（`[workspace]`，自有 `Cargo.lock`），不进入根仓 workspace。
  - `crates/cua-driver-sdk/`：`rlib` + `cdylib`。源文件 `lib.rs`（UniFFI 壳层）、`abi.rs`（15 个 `_v1` C 符号）、`activity_observer.rs`、`ipc.rs` + `ipc/{windows,unix}.rs`、`runtime.rs`、`tools.rs`。
  - `crates/cua-driver-bindgen/`：两个 bin，`cua-driver-bindgen`（UniFFI 绑定）与 `cua-driver-abi-header`（cbindgen 头文件，支持 `--check`）。
  - `include/cua_driver_abi.h`：由 `cua-driver-abi-header` 生成并受 `--check` 校验。
  - `tests/c_consumer_smoke.c`：真实 C11 消费者；`crates/cua-driver-sdk/tests/`：真实 Named Pipe / UDS 回环集成测试与 C 消费者实跑测试。
  - `scripts/smoke.sh`：一键复现下方全部检查。

## 构建与验证

Windows 主机实测（rustc/cargo 1.99.1，Strawberry MinGW-w64 gcc 13.2.0，Python 3.11.15）：

```bash
cd sdk
cargo run -q -p cua-driver-bindgen --bin cua-driver-abi-header
cargo run -q -p cua-driver-bindgen --bin cua-driver-abi-header -- --check
rustfmt --edition 2024 --config-path rustfmt.toml --check \
  crates/cua-driver-sdk/src/lib.rs crates/cua-driver-sdk/src/abi.rs \
  crates/cua-driver-sdk/src/activity_observer.rs crates/cua-driver-sdk/src/ipc.rs \
  crates/cua-driver-sdk/src/ipc/windows.rs crates/cua-driver-sdk/src/ipc/unix.rs \
  crates/cua-driver-sdk/src/runtime.rs crates/cua-driver-sdk/src/tools.rs \
  crates/cua-driver-sdk/tests/ipc_roundtrip.rs crates/cua-driver-sdk/tests/c_consumer_live.rs \
  crates/cua-driver-bindgen/src/main.rs crates/cua-driver-bindgen/src/abi_header.rs
cargo clippy --workspace --all-targets -- -D warnings
cargo build -p cua-driver-sdk
cargo test --workspace
CUA_REQUIRE_C_COMPILER=1 cargo test -p cua-driver-sdk --test c_consumer_live -- --nocapture
```

直接编译并运行 C 消费者（离线模式，不依赖驻留服务）：

```bash
cd sdk
cargo build -p cua-driver-sdk
/c/Strawberry/c/bin/gcc -std=c11 -Wall -Wextra -Werror \
  -I include tests/c_consumer_smoke.c -L target/debug -lcua_driver_sdk \
  -o target/debug/c_consumer_smoke.exe
./target/debug/c_consumer_smoke.exe
```

生成 UniFFI Python 绑定（Windows 上输出 `cua_driver_sdk.dll`）：

```bash
cd sdk
cargo run -q -p cua-driver-bindgen --bin cua-driver-bindgen -- generate \
  target/debug/cua_driver_sdk.dll --language python --out-dir target/uniffi-python
python -m py_compile target/uniffi-python/cua_driver_sdk.py
```

完整复现：`bash sdk/scripts/smoke.sh`。`sdk/.gitignore` 仅忽略 `/target/`。

## 工具到 IPC 请求的映射

| 工具 | `CoreIpcRequest` | risk |
|---|---|---|
| `status` | `Status` | `r0` |
| `observe` | `Observe(CaptureRequest { monitor_id, max_size })` | `r0` |
| `acquire_lease` | `AcquireLease { holder, domain, ttl_ms }` | `r1` |
| `release_lease` | `ReleaseLease { lease_id, holder }` | `r1` |
| `submit` | `Submit { lease, envelope, action }` | `r1` |
| `stop` | `Stop` | `r1` |
| `pause` | `Pause` | `r1` |
| `resume` | `Resume` | `r1` |
| `reset_session` | `ResetSession` | `r1` |
| `update_coexistence` | `UpdateCoexistence(policy)` | `r1` |
| `service_shutdown` | `Shutdown` | `r2` |

- 未知工具、未知参数键、非对象 JSON 一律在发帧前 fail closed；每次调用一连接一请求一响应。
- 省略 `holder` 时使用 SDK 身份：driver 为 `cua-driver-sdk:<uuid>`，session 为 `cua-driver-sdk:session:<uuid>`，`owner = cli`，`pid = 当前进程`。`acquire_lease` 默认 `domain = local:desktop`。
- 返回结果统一为 JSON 信封：`{"tool","transport":"ipc","is_error","error_code","message","response"}`。`CoreIpcResponse::Busy` 与 `Error` 映射为 `is_error: true`（`Busy` 的 `error_code = "busy"`）。
- 观察者事件：`SessionStarted` / `SessionEnded`、`AuthorizedAction`、`AuthorizationRefused`（busy / 权限拒绝类 `IpcErrorCode`）、`ActionFailed`、`GrantIssued` / `GrantRevoked`；`submit` 的 `adapter_ids = ["ipc_core"]`。
- `cua_driver_shutdown_v1` 只关闭本地 SDK 客户端（回调结果为 JSON `null`），不发送 `CoreIpcRequest::Shutdown`；需要请求驻留服务停机时调用 `service_shutdown` 工具。

## 长调用轮询基础（Rust）

`long_call` 模块为已派发的长调用提供传输预算对齐的有界轮询与定向取消基础，**不编码任何 `ego.v1` IPC 帧**（待 `cua-contract` 冻结后由上层注入只读结果查询/定向取消回调）：

- `DEFAULT_POLL_SLICE_MS = 5000` 严格小于 `IPC_CLIENT_TIMEOUT = 15000`；`LongCallPolicy { total_budget (120s), poll_wait (5s), poll_interval (150ms), max_reconnect_retries (3) }` 的 `validate(client_timeout)` 拒绝 `poll_wait >= client_timeout`。
- `poll_long_call(command_id, fetch_result, send_cancel, cancel_signal, policy, client_timeout)` 始终以同一 `command_id` 和严格小于客户端超时的 `bounded_wait` 查询；`RuntimeUnavailable` 仅在重试预算内重查同一号，不自动重投写调用；总预算或重连预算耗尽返回 `Pending { command_id, .. }` 保留对账入口。
- 定向取消立即中断轮询并最多调用一次 `send_cancel(command_id)`，返回 `Cancelled { command_id, remote_cancel_sent }`，绝不发全局 `Stop`。
- `LongCallHandle` 封装 `command_id` 与 `LongCallCancel` 信号；后者与 C ABI `cua_driver_operation_cancel_v1` 的操作取消共用同一原语，可用 `with_cancel` 共享信号。

## 安全与边界

- `metadata` 固定报告 `transport: "ipc"`、`native_desktop_write: false`、`embedded: false`、`ipc_protocol_version: 2`。
- C ABI 每个入口外层 `catch_unwind`；Rust 2024 `#[unsafe(no_mangle)]`；全部 `unsafe` 块带 `// SAFETY:`；生产代码零裸 `.unwrap()`、零 `println!`/`dbg!`、零 listener/server。
- 默认 IPC endpoint 与根 `src/daemon/ipc.rs` 使用同名的 pipe/socket：Windows 为 `\\.\pipe\deskdive-ipc-{user_sid}`；Unix 下 SDK 默认连接兼容路径 `$HOME/.config/deskdive/run/deskdive.sock`（超过 socket 路径上限时退到 `/tmp/deskdive-{uid}/deskdive.sock`）。根守护进程默认改用 `~/.kikidive/run/deskdive.sock`（`KIKIDIVE_HOME` 可覆盖），路径不一致时请用 `DriverOptions.ipc_endpoint` 显式指定；根实现的长路径 xxh3 回退未在 SDK 中复刻。客户端校验对端归属（Windows pipe owner SID / Unix peer uid）。
- `observe` 目前把 `CoreIpcResponse` 原样透传；`cua-contract` 尚无观察结果变体，若驻留服务扩展响应枚举，SDK 会自动序列化新变体。
