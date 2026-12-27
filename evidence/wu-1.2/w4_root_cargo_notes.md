# WU-1.2 力工 4：`sdk/` 独立 workspace 接入与构建说明（给 WU-0.1）

## 结论

`sdk/` 是自洽的独立 Cargo workspace（`sdk/Cargo.toml` 只有 `[workspace]`，自有 `sdk/Cargo.lock`，成员 `crates/cua-driver-sdk` 与 `crates/cua-driver-bindgen`）。**根 `Cargo.toml`、`Cargo.lock`、`build.rs`、`src/`、`crates/` 一字未改，也不需要改**：

- 根 `git diff --stat` 为空；根 `cargo metadata --no-deps` 仍只列出 `['deskdive', 'cua-contract']`；`sdk/` 下的 `cargo metadata --no-deps` 只列出 `['cua-driver-bindgen', 'cua-driver-sdk']`。
- 唯一的跨 workspace 引用是 `cua-driver-sdk` 的 `cua-contract = { path = "../../../crates/cua-contract" }`（只读依赖，未修改 `crates/cua-contract`）。
- `sdk/target/` 由 `sdk/.gitignore`（仅 `/target/`）忽略；`sdk/Cargo.lock` 属于 `sdk/` 需随 `sdk/` 一起纳入版本管理。
- 构建、测试、头文件与绑定生成全部在 `sdk/` 内执行；根仓 `cargo test` / `cargo clippy` / `cargo xtask verify` 不会自动覆盖 `sdk/`，需要单独一步调用 `bash sdk/scripts/smoke.sh`（见下）。
- 架构边界：`sdk/` 生产代码只做 IPC client，不链接原生桌面写端、不打开任何 listener/server；`cargo tree -p cua-driver-sdk -e normal` 无 `platform-windows/macos/linux` crate。`cua-driver-sdk` 的直接依赖只有允许的 9 项，无 `windows-sys` 直接依赖；`windows-sys 0.61.2` 仅作为 `tokio`（`mio`/`socket2`）与 `uniffi`（`tempfile`）的平台传递依赖出现，`cua-driver-bindgen` 的 `windows-sys 0.101.0` 来自 `clap`/`anstyle` 终端着色，均不涉及桌面输入注入。

## 1. 目录与产物

| 路径 | 作用 |
|---|---|
| `sdk/Cargo.toml`、`sdk/Cargo.lock`、`sdk/clippy.toml`、`sdk/rustfmt.toml` | 独立 workspace 清单与 lint/fmt 配置（lint 集镜像根仓：`undocumented_unsafe_blocks`、`unwrap_used`、`panic`、`mem_forget`、`large_futures` 等） |
| `sdk/crates/cua-driver-sdk/` | `crate-type = ["rlib", "cdylib"]`；UniFFI 壳层 + 版本化 C ABI + IPC client + observer |
| `sdk/crates/cua-driver-sdk/src/{lib.rs,abi.rs,activity_observer.rs,ipc.rs,ipc/windows.rs,ipc/unix.rs,runtime.rs,tools.rs}` | 生产源码；`activity_observer.rs` 完整保留供体 trait/事件 |
| `sdk/crates/cua-driver-sdk/{cbindgen.toml,uniffi.toml}` | 头文件与 Python 绑定配置 |
| `sdk/crates/cua-driver-bindgen/` | 两个 bin：`cua-driver-bindgen`（`uniffi::uniffi_bindgen_main()`）与 `cua-driver-abi-header`（cbindgen，支持 `--check`） |
| `sdk/include/cua_driver_abi.h` | 生成的 C 头文件（当前 10,296 字节，含全部 15 个 `*_v1` 声明） |
| `sdk/tests/c_consumer_smoke.c` | 真实 C11 消费者（602 行），`#include "cua_driver_abi.h"` |
| `sdk/crates/cua-driver-sdk/tests/ipc_roundtrip.rs`、`tests/c_consumer_live.rs` | 真实 Named Pipe/UDS 回环集成测试 |
| `sdk/scripts/smoke.sh` | 一键复现全部检查与实跑 |

## 2. 依赖与版本（实测解析值）

- `cua-driver-sdk` 直接依赖（`cargo tree --depth 1`）：
  `cua-contract 0.1.0 (path)`、`rmp-serde 1.3.1`、`serde 1.0.230`、`serde_json 1.0.157`、`thiserror 2.0.21`、`tokio 1.54.2`（`rt`/`rt-multi-thread`/`sync`/`time`/`net`/`io-util`/`macros`）、`tracing 0.1.45`、`uniffi 0.32.2`（feature `tokio`）、`uuid 1.29.3`（feature `v4`）。
- `cua-driver-bindgen` 直接依赖：`cbindgen 0.29.4`、`uniffi 0.32.2`（feature `cli`）。
- `uniffi` 锁定 `=0.32.2`：供体用 `0.31.0`，本机缓存已有 `0.32.2`（未使用供体版本，也未手搓）。`cbindgen =0.29.4` 与 `uniffi_bindgen` 从 crates.io 实际拉取成功；`sdk/Cargo.lock` 现有 123 个 `[[package]]` 条目。
- 主机工具链：`rustc/cargo 1.99.1`（`stable-x86_64-pc-windows-msvc`）、`gcc 13.2.0`（Strawberry MinGW-w64 UCRT，`/c/Strawberry/c/bin/gcc.exe`）、Python 3.11.15。

## 3. 构建与验证结果（当前候选实测）

完整复现命令：`bash sdk/scripts/smoke.sh`（从任意目录执行均可，脚本自行定位 `sdk/`），最终一次运行退出码 **0**，完整日志在 `sdk/target/smoke_run.log`。

分项实测：

1. **头文件生成与同步**
   - `cd sdk && cargo run -q -p cua-driver-bindgen --bin cua-driver-abi-header` → 写出 `sdk/include/cua_driver_abi.h`。
   - 加 `-- --check` → 输出 `...\sdk\include\cua_driver_abi.h is in sync`，退出 0。
2. **格式化**
   - `rustfmt --edition 2024 --config-path rustfmt.toml --check <12 个 sdk 源文件>` 退出 0（仅提示 `imports_granularity`/`group_imports` 为 nightly-only 选项的 warning）。**不要用 `cargo fmt --all`**：根仓 `build.rs` 会被卷进格式化产生无关 diff；只对 `sdk/` 文件调用 `rustfmt`。
3. **Clippy**
   - `cd sdk && cargo clippy --workspace --all-targets -- -D warnings` 退出 0。
4. **Rust 测试**
   - `cd sdk && cargo test --workspace`：9 个 lib 单测（`abi_layout_and_status_values_are_stable`、`abi_can_own_two_runtime_handles_concurrently`、`invalid_options_fail_closed`、`null_pointer_defenses_return_null_pointer_status`、`owned_buffers_and_handles_are_idempotently_released`、`panic_is_contained_as_status`、`generated_header_exposes_the_exported_v1_contract`、`cancellation_completes_once_and_release_is_idempotent`、`metadata_and_tool_inventory_report_ipc_only_surface`）+ `ipc_roundtrip` 3 个（`driver_options_reject_unknown_fields`、`unreachable_endpoint_reports_runtime_unavailable_and_observer_failure`、`ipc_roundtrip_holds_lease_submits_action_and_stops_with_observer_events`）+ `c_consumer_live` 1 个全部通过；bindgen 两个 bin 与 doctest 为 0 测试。
   - `CUA_REQUIRE_C_COMPILER=1 cargo test -p cua-driver-sdk --test c_consumer_live -- --nocapture`：1 passed（找不到 C 编译器会直接失败，不会静默跳过）。
   - `ipc_roundtrip` 关键断言：真实回环命名管道/UDS 上记录 7 个帧（`Status`、`Observe(max_size=[640,480])`、`AcquireLease`、`Submit(CoreAction::WaitMs(10) + Envelope)`、`Stop`、`ReleaseLease`、`Pause`）以及 1 次非法 `observe` 参数在发帧前被拒；每个帧 `prefix_bytes == (payload_len as u32).to_be_bytes()`、重编码与原始 payload 完全相等、`protocol_version == 2`。observer 校验：`SessionStarted` 1、`GrantIssued` 1、`GrantRevoked` 1、`AuthorizationRefused`（`pause`，`refusal_code="busy"`）、`ActionFailed`（非法 `observe`，`public_session=Some("integration")`）、`SessionEnded` 1、`submit` 事件 `risk_class="r1"` 且 `adapter_ids==["ipc_core"]`、全部 `unix_ms > 0`；另有不可达 endpoint 测试确认 `RuntimeUnavailable` + observer `ActionFailed`。
5. **真实 C 消费者编译与离线/实时实跑**
   - 直接编译（MinGW gcc 可链接 MSVC rustc 生成的 cdylib 导入库）：
     ```bash
     cd sdk && cargo build -p cua-driver-sdk
     /c/Strawberry/c/bin/gcc -std=c11 -Wall -Wextra -Werror -I include tests/c_consumer_smoke.c \
       -L target/debug -lcua_driver_sdk -o target/debug/c_consumer_smoke.exe
     ./target/debug/c_consumer_smoke.exe
     ```
     产物：`sdk/target/debug/cua_driver_sdk.dll`（2,907,136 B）、`cua_driver_sdk.dll.lib`（45,604 B）、`c_consumer_smoke.exe`（84,936 B）。
   - 离线实跑尾部输出：
     ```
     abi version: 1.1.0 struct_size=12 compatible=ok
     null-pointer defenses: ok
     metadata: {... "embedded":false,"transport":"ipc","native_desktop_write":false,"ipc_protocol_version":2,"ipc_endpoint":"\\\\.\\pipe\\cua-wu12-c-smoke-absent-85008"}
     session create: public_session=c-consumer-smoke
     offline invoke error: IPC runtime unavailable at \\.\pipe\cua-wu12-c-smoke-absent-85008: 系统找不到指定的文件。 (os error 2)
     shutdown result: null
     C_SMOKE_OK mode=offline
     ```
   - 实时实跑（`c_consumer_live` 在测试内起真实 Named Pipe 桩并通过 `--endpoint <path>` 传给 C 程序）：记录恰好 5 个请求，依次为 `Status`、`Observe(max_size=[640,480])`、`AcquireLease`（`client_id` 前缀 `cua-driver-sdk:session:`、`owner=cli`、`domain=local:desktop`、`ttl_ms=5000`）、`Stop`、`Pause`；同样断言 `u32 BE` 前缀、重编码相等、`protocol_version==2`；C 程序断言 `status` 成功、`observe` 成功、`acquire_lease` 返回 `lease_granted`、`stop` 成功、`pause` 返回结构化 `busy`（`is_error:true`,`error_code:"busy"`），尾部输出 `C_SMOKE_OK mode=live`。
   - C 冒烟覆盖：ABI 版本/兼容性（1.0/1.1 兼容，1.2/2.0 拒绝）、空指针防御、非法 options fail closed、`metadata` 固定字段、11 个工具清单、session 创建、离线 `CUA_DRIVER_STATUS_RUNTIME_UNAVAILABLE` 且无假结果、实时结构化 busy、buffer 重复 `free`、session/destroy 幂等、shutdown 后返回 `SHUTDOWN`、shutdown 结果为 `"null"`。
6. **UniFFI Python 绑定生成**
   - `cd sdk && cargo run -q -p cua-driver-bindgen --bin cua-driver-bindgen -- generate target/debug/cua_driver_sdk.dll --language python --out-dir target/uniffi-python` 成功写出 `sdk/target/uniffi-python/cua_driver_sdk.py`（92,526 字节），`python -m py_compile` 退出 0。

## 4. 给 WU-0.1 / E1 的契约对齐项

### 4.1 IPC 帧格式与连接模型

实现位置：`sdk/crates/cua-driver-sdk/src/ipc.rs`（`CoreIpcClient`，别名 `LocalIpcClient`）。

- 每次请求新建一条连接、发一帧请求、读一帧响应后关闭（与根 `src/daemon/ipc.rs` 一致）。
- 请求帧：`u32 BE` 长度前缀 + `rmp_serde::to_vec_named(&IpcWireEnvelope::new(request))`；响应帧：`u32 BE` 长度前缀 + `rmp_serde::from_slice::<CoreIpcResponse>(&bytes)`；`protocol_version` 由 `cua-contract` 的 `IpcWireEnvelope::new` 填 2。
- 上限与超时：`MAX_REQUEST = 1 MiB`、`MAX_RESPONSE = 64 MiB`、默认 `IPC_CLIENT_TIMEOUT = 15s`（`DriverOptions.timeout_ms` 可覆盖）。
- 对端校验：Windows 打开 pipe 后校验 owner SID 等于当前用户 SID（raw `advapi32` FFI，无 `windows-sys` 依赖）；Unix 校验 `peer_cred().uid()`。
- 响应错误映射：`CoreIpcResponse::Error{code,message}` → `ToolResult.is_error=true`、`error_code=code.as_str()`；权限/租约类 code（`Busy`、`Blocked`、`LeaseInvalid`、`LeaseExpired`、`DomainMismatch`、`InstanceMismatch`、`HolderMismatch`、`HumanTakeoverActive`、`UipiElevatedWindow`、`BackgroundStrictDenied`）额外触发 observer `AuthorizationRefused`，其余 server 错误触发 `ActionFailed`；传输/超时失败返回 `DriverError::RuntimeUnavailable`（C ABI 映射 `CUA_DRIVER_STATUS_RUNTIME_UNAVAILABLE`），协议解码/超长帧失败返回 `DriverError::Protocol`（C ABI 映射 `CUA_DRIVER_STATUS_INTERNAL`），均触发 `ActionFailed`。

### 4.2 默认 endpoint（Windows 已对齐；Unix 长路径有差异）

- Windows：`\\.\pipe\deskdive-ipc-{user_sid}`，与根 `src/daemon/ipc.rs:197`、`src/daemon/ipc/windows.rs` 一致。
- Unix：正常长度下 `$HOME/.config/deskdive/run/deskdive.sock`（等价根 `default_config_dir()` 的 `$HOME/.config/deskdive/run/deskdive.sock`，上限 macOS 100 / 其他 104 字节）。
- **已知差异**：根 `src/daemon/ipc/unix.rs::resolve_endpoint` 在 preferred 路径超长时用 `xxhash_rust::xxh3::xxh3_64` 哈希并优先 `XDG_RUNTIME_DIR`，生成 `/tmp/deskdive-{uid}-{hash}/daemon.sock`；SDK 受允许依赖清单限制未引入 `xxhash-rust`，超长时退到 `/tmp/deskdive-{uid}/deskdive.sock`。正常 HOME 长度下两者一致；若部署环境 `$HOME` 很长（导致 socket 路径超过 100/104 字节），请通过 `DriverOptions.ipc_endpoint` 显式指定，或由 WU-0.1 规定短路径/环境变量覆盖，避免双端默认值不同。

### 4.3 工具 → `CoreIpcRequest` 映射

| 工具名 | 请求 | 允许参数 | risk |
|---|---|---|---|
| `status` | `Status` | 无 | `r0` |
| `observe` | `Observe(CaptureRequest{monitor_id,max_size})` | `monitor_id`(字符串/可空)、`max_size`(`[u32,u32]` 且两维>0/可空) | `r0` |
| `acquire_lease` | `AcquireLease{holder,domain,ttl_ms}` | `holder`(`ClientIdentity`/可空)、`domain`(默认 `local:desktop`，非空)、`ttl_ms`(u64/可空) | `r1` |
| `release_lease` | `ReleaseLease{lease_id,holder}` | `lease_id`(必填 u64)、`holder`(可空) | `r1` |
| `submit` | `Submit{lease,envelope,action}` | 三字段必填，按 `cua-contract` 类型反序列化 | `r1` |
| `stop` / `pause` / `resume` / `reset_session` | `Stop` / `Pause` / `Resume` / `ResetSession` | 无 | `r1` |
| `update_coexistence` | `UpdateCoexistence(policy)` | `policy` 必填 | `r1` |
| `service_shutdown` | `Shutdown` | 无 | `r2` |

- 所有工具拒绝未知参数键（`ensure_allowed_keys`）；参数非对象、缺必填、类型错均在发帧前返回 `INVALID_ARGUMENT` 且不建连接（Rust 侧仍触发 observer `ActionFailed`）。
- 默认 holder：driver 级 `ClientIdentity{"cua-driver-sdk:<uuid>", owner=cli, pid=当前进程}`；session 级 `{"cua-driver-sdk:session:<uuid>", owner=cli, pid=当前进程}`。省略 `holder` 的 `acquire_lease`/`release_lease` 用该默认身份；若 E1 侧策略需要别的 `client_id`/`owner`，调用方可在参数里显式传 `holder`，或 WU-0.1 告知 SDK 调整前缀约定。
- `submit` 事件的 `adapter_ids` 固定为 `["ipc_core"]`；其余工具为空数组。
- 工具清单 JSON 由 `tools::tool_inventory` 生成：`{"transport":"ipc","ipc_protocol_version":2,"tools":[{"name","description","riskClass","inputSchema"},...]}`。

### 4.4 `observe` 响应契约缺口（需要 WU-0.1 关注）

当前 `crates/cua-contract/src/ipc.rs:246-262` 的 `CoreIpcResponse` 只有 `Status`、`LeaseGranted`、`LeaseReleased`、`Accepted`、`Busy`、`Error` 六种变体，**没有携带截图/窗口/观察数据的变体**。SDK 不自行发明响应类型：`ToolResult` 对任意 `CoreIpcResponse` 做 `serde_json::to_value` 并原样放进 `response` 字段，所以目前 `observe` 在 mock 桩上返回 `Accepted`（`"response":"accepted"`）。

- 若 E1 保持 `Observe` 只返回 `Accepted`（例如观察数据另经宿主通道），现有 SDK 可直接工作。
- 若 E1 需要通过 IPC 返回观察负载，需要在 `cua-contract` 扩展 `CoreIpcResponse`（位于 WU-0.1 写域，SDK 不改）；扩展后 SDK 自动透传新变体的 JSON，无需改 SDK 代码，但 C 消费者/测试若要断言具体字段需同步补断言。

### 4.5 本地关闭 vs 服务停机

- `cua_driver_shutdown_v1`（以及 UniFFI `CuaDriver.shutdown()`）只关闭本地 SDK 客户端：停止接收新调用、等待已进入调用结束、之后 `metadata`/`invoke` 返回 `DriverError::Shutdown`（C ABI `CUA_DRIVER_STATUS_SHUTDOWN`），回调结果文本为 `"null"`；**不发送 `CoreIpcRequest::Shutdown`**。
- 真正请求 E1 停机是工具 `service_shutdown`（发送 `CoreIpcRequest::Shutdown`）。C 消费者测试结束调用 `cua_driver_shutdown_v1` 不会停掉 mock 服务，这是有意设计。

### 4.6 Options 与权限边界

- `DriverOptions`（C `cua_driver_create_v1` 的 `options_json`、UniFFI `CuaDriver.create(options)`）：仅接受 `ipc_endpoint: Option<String>` 与 `timeout_ms: Option<u64>`；`serde(deny_unknown_fields)`，未知字段返回 `INVALID_ARGUMENT`。空 `options_json` 用默认值。不接收供体 SDK 的 `claude_code_compatibility`/`authorization` 字段，权限判定和 manifest 由 E1 负责；若未来需要兼容旧调用方，需在适配层显式声明。
- `TrustedSessionOptions`（C `cua_driver_session_create_v1` 的 `options_json`、UniFFI `create_session`）：四字段全部必填且未知字段 fail closed：`public_session`（非空、无控制字符）、`mode`（`standard`/`bounded`/`unrestricted`）、`ttl_seconds`（>0）、`idle_ttl_seconds`（>0）。session 创建不建立 IPC 连接、不申请租约；只是绑定公开会话名与不可变 SDK 身份并向 observer 发 `SessionStarted`。`close()` 幂等，`Drop` 兜底发一次 `SessionEnded`。
- C ABI `cua_driver_is_available_v1` 返回本地客户端是否仍在接收操作（创建后为 true，shutdown 后 false），不代表 E1 是否在线；真实连通性由 `call_tool`/`invoke` 返回 `RuntimeUnavailable` 体现。

### 4.7 C ABI 契约摘要

- 常量：`CUA_DRIVER_ABI_MAJOR=1`、`MINOR=1`、`PATCH=0`；兼容规则 `major==1 && minor<=1`。
- 类型：`CuaDriverAbiVersion`（12 字节，含 `struct_size/reserved`）、`CuaDriverStatus`（`Ok=0, InvalidArgument=1, NullPointer=2, RuntimeUnavailable=3, Shutdown=4, Cancelled=5, Internal=6, Panic=7, RuntimeConflict=8`；`DriverError::Configuration`/`InvalidArguments` → `InvalidArgument`，`RuntimeUnavailable` → `RuntimeUnavailable`，`Protocol` → `Internal`，`Shutdown` → `Shutdown`）、`CuaDriverBuffer`、`CuaDriverHandle`、`CuaDriverSessionHandle`、`CuaDriverOperation`、`CuaDriverCompletionV1`。
- 15 个导出符号：`cua_driver_abi_version_v1`、`cua_driver_abi_is_compatible_v1`、`cua_driver_buffer_free_v1`、`cua_driver_create_v1`、`cua_driver_destroy_v1`、`cua_driver_is_available_v1`、`cua_driver_metadata_json_v1`、`cua_driver_list_tools_json_v1`、`cua_driver_invoke_v1`、`cua_driver_session_create_v1`、`cua_driver_session_destroy_v1`、`cua_driver_session_invoke_v1`、`cua_driver_shutdown_v1`、`cua_driver_operation_cancel_v1`、`cua_driver_operation_release_v1`。
- 每个 FFI 入口外层 `catch_unwind`；回调在异步任务完成后恰好调用一次（成功 `Ok` 带 result buffer；失败带 status 与 error buffer）；`cancel` 通过 `tokio::select!` abort 并回调 `Cancelled`；operation token 由 `operation_release_v1` 幂等释放；`buffer_free_v1` 与 destroy/session_destroy 均幂等且清空指针。
- `metadata` 固定字段：`driver_version="0.1.0"`、`contract_version="cua-contract/ipc-v2"`、`tools_list_schema_version="cua-driver-sdk.tools.v1"`、`capability_version="cua-driver-sdk-abi-1.1.0"`、`mcp_protocol_version="none"`、`pid`、`embedded=false`、`host_bundle_id=null`、`transport="ipc"`、`native_desktop_write=false`、`ipc_protocol_version=2`、`ipc_endpoint`。

## 5. 根仓接入建议与边界

- 根仓当前不包含 `sdk/`：`scripts/check_architecture.py` 通过根 `cargo metadata`/`cargo tree` 枚举包，只能看到 `deskdive` 与 `cua-contract`，不会扫描或检查 `sdk/`；根 CI 若需覆盖 SDK，需要 WU-0.1 在其写域增加独立步骤（例如 `bash sdk/scripts/smoke.sh`），或明确把 `sdk` 纳入总门禁说明。
- 生产源码扫描（`sdk/crates/cua-driver-sdk/src/**/*.rs` 中 `#[cfg(test)]` 之前）：`.unwrap()`、`println!`、`dbg!`、`TcpListener`、`UnixListener`、`NamedPipeServer`、`ServerOptions`、`CreateNamedPipe`、`platform_windows/macos/linux`、`windows_sys` 命中均为 `NONE`。
- 两个集成测试文件顶部允许了少量测试专用 clippy lint（`ipc_roundtrip.rs`：`unwrap_used`、`clone_on_ref_ptr`；`c_consumer_live.rs`：`unwrap_used`、`panic`、`clone_on_ref_ptr`），因为 `sdk/clippy.toml` 的 `allow-unwrap-in-tests` 不覆盖集成测试里的辅助函数/回环 server；`src/` 生产代码没有任何 allow 兜底。
- 移植文件顶部均标明来源：Rust 文件用 `// Ported from donors/cua/...`（`runtime.rs` 为 `// Adapted from donors/cua/...`），TOML 文件用 `# Ported from donors/cua/...`（TOML 不支持 `//`）。
- `sdk/scripts/smoke.sh` 第 6 步的 UniFFI 绑定生成命令当前硬编码 Windows 输出文件名 `target/debug/cua_driver_sdk.dll`；在 Linux/macOS 上运行需换成 `libcua_driver_sdk.so`/`libcua_driver_sdk.dylib`（或先用 `cargo metadata` 推导文件名）。其余测试含 `#[cfg(windows)]` 与 `#[cfg(unix)]` 两套回环实现，C 编译器查找也同时覆盖两平台候选，但本机为 Windows，**Unix 分支仅完成源码落地、尚未在本机编译/实跑**，需在 Unix CI 上复核。

## 6. 未验证项与已知边界

- 当前全部真实编译、clippy、头文件 `--check`、Rust 回环测试、C 编译/离线/实时实跑和 UniFFI Python 生成均在 Windows x86_64 主机完成；Linux/macOS 的 `ipc/unix.rs` 与 UDS 回环测试未在本机执行。
- `observe` 的实际观察数据字段取决于 `cua-contract::CoreIpcResponse` 是否扩展（见 4.4），当前 mock 仅断言 `Accepted` 透传。
- Unix 超长 endpoint 的 xxh3 回退未复刻（见 4.2），需要显式 `ipc_endpoint` 或保持短路径。
- 本工作未提交 git commit；`sdk/` 与 `evidence/wu-1.2/w4_root_cargo_notes.md` 为新增未跟踪内容，父级合并时需一并纳入。
