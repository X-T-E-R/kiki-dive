# WU-1.2 根 `Cargo.toml` / CI 接线与 `E1` 对齐清单（交 `WU-0.1`）

> 适用分支：`wu/1.2`（基线 `80e4a117cba0a3b48edf76cf21782dc5c5afc784`）
> 目标合流基线：`integration@4d7337379c210bf7c372267f5f9e945c741d49b1`（`WU-0.1` 在 `c8cc3e30` 之上新增 R1 修复：含 `Planned`、`StopReport`、`lock_root`、错误变体扩展与观察边界复核）
> 本包严格遵守写域边界，**未修改**根 `Cargo.toml`、`Cargo.lock`、`build.rs`、`src/lib.rs`、`scripts/check_architecture.py` 或 `crates/cua-contract/`。

---

## 1. 根 `Cargo.toml` 精确补丁（`WU-0.1` 执行）

### 1.1 `[workspace]` 成员纳入 `crates/cua-kiki-bridge`

```toml
[workspace]
members = [
    ".",
    "crates/cua-contract",
    "crates/cua-kiki-bridge",
]
resolver = "2"
```

同步修改 `crates/cua-kiki-bridge/Cargo.toml`（合流后可由 `WU-0.1` 或 `WU-1.2` 一行收口）：
1. 删除顶部的过渡 `[workspace]` 空表；
2. 将镜像的 `[lints.rust]` / `[lints.clippy]` 替换为：
   ```toml
   [lints]
   workspace = true
   ```
3. 删除未入库的过渡文件 `crates/cua-kiki-bridge/Cargo.lock`（已被 `.gitignore` 忽略）。

### 1.2 可选 `rmcp` 依赖与 feature（供 `src/mcp/rmcp_adapter.rs` 使用）

对标一手供体 `donors/computer-use-linux/Cargo.toml:69`（本仓 stdio 模式无需 `transport-streamable-http-server`）：

```toml
[features]
# ... 既有 features 保持不变 ...
rmcp = ["dep:rmcp", "byok"]

[dependencies]
# ... 既有 dependencies 保持不变 ...
rmcp = { version = "3.5.1", optional = true, features = ["transport-io"] }
```

说明：
- 默认构建与形态 A（`--no-default-features`）均**不启用** `rmcp`，`cua-kiki-bridge` 形态 A 依赖图保持 0 禁止 crate。
- 声明 `rmcp` feature 后，`src/mcp.rs:21` 上 `#[cfg(feature = "rmcp")]` 触发的 `unexpected_cfgs` 警告自动清零。
- `src/mcp/rmcp_adapter.rs` 已在仓外针对 crates.io 真实 `rmcp = "=3.5.1"` 完成 `cargo check` 与 `cargo clippy -- -D warnings` 实测（详见 `evidence/wu-1.2/w3_root_cargo_notes.md` §4）；根 `Cargo.toml` 接线后请补充运行 `cargo clippy --features rmcp --all-targets -- -D warnings`。

### 1.3 注册 `WU-1.2` 满 32 队列带外停止回归测试

`tests/wu-1.2/mcp_queue_stop.rs` 位于子目录，默认不被 Cargo 自动发现，需在根 `Cargo.toml` 注册：

```toml
[[test]]
name = "mcp_queue_stop"
path = "tests/wu-1.2/mcp_queue_stop.rs"
```

### 1.4 刷新根 `Cargo.lock`

完成 1.1–1.3 后运行 `cargo check --workspace --all-targets`（及 `--features rmcp`）刷新根 `Cargo.lock`，随 `WU-0.1` 集成提交落盘。

---

## 2. `scripts/check_architecture.py` 棘轮下调（`WU-0.1` 执行）

`WU-1.2` 已清零 `src/mcp.rs` 原有 1 处生产裸 `.unwrap()`（`state.as_str().unwrap()`），并在全部新增文件保持 0 生产 `.unwrap()`。实测：

```text
production bare .unwrap(): 396 across 69 file(s) (legacy baseline 397)
ratchet: baseline can be lowered from 397 to 396
architecture check passed
```

建议 `WU-0.1` 在 `scripts/check_architecture.py` 更新：
- `UNWRAP_BASELINE_TOTAL = 396`
- `RATCHET_TOUCHED_ZERO` 增加 `"src/mcp.rs"`、`"src/mcp/scheduler.rs"`、`"src/mcp/tools.rs"`、`"src/mcp/response.rs"`、`"src/mcp/rmcp_adapter.rs"`。

---

## 3. 与 `integration@c8cc3e30` 及 `4d733737`（`WU-0.1` E1）对齐说明

已只读核实主仓 `workspace/` 在 `c8cc3e30` 与最新 `4d7337379c210bf7c372267f5f9e945c741d49b1` 冻结的 `E1` 契约与导出：
1. `crates/cua-contract/src/ipc.rs`（`c8cc3e30` + `4d733737`）：
   - `CoreIpcResponse::Observation { observation_id: u64, bounds: Rect, image: Vec<u8>, monitors: Vec<MonitorInfo>, active_window: Option<WindowInfo>, pointer: Option<PointerState> }`
   - `CoreIpcResponse::Submitted { receipt: ExecutionReceipt }`
   - `CoreIpcResponse::Planned { observation_id: Option<u64>, planned_steps: Option<usize> }`（`4d733737` 新增）
   - `StopReport { latched_epoch: ExecutionEpoch, applied_prefix: usize, cleanup_confirmed: bool, cleanup_error: Option<String> }`（`4d733737` 新增）
2. `src/control/core_runtime.rs`（`4d733737` 新增）：
   - `CoreControlConfig::lock_root: Option<PathBuf>`（跨进程域锁测试与隔离根目录）
   - `CoreResultMsg::Planned { observation_id, planned_steps }`
   - `CoreControlError::{BackgroundStrictDenied, ConfirmationRequired, CleanupPending, Claim}`
3. `src/daemon/mod.rs:18-20` & `src/daemon/ipc.rs`：
   - 形态 A（`--no-default-features`）与形态 B 均已导出 `pub use ipc::{CoreDaemonServer, CoreLocalIpcClient, default_ipc_endpoint, spawn_core_ipc_server};`
   - `4d733737` 的 `CoreDaemonServer::observe` 在编码后、回发前复核 `boundary_snapshot()`（`W01-07`），避免停机或重置后仍回发旧帧；但当前 `CoreDaemonServer::observe` 仍拒绝暂停/终止态（`Paused`/`Terminated`）的观察请求，且尚未暴露暂停态被动只读观察与窗口枚举/恢复接口。

**合流后零漂移对接动作（按包分工）**：
- **`crates/cua-kiki-bridge/`（合流至 `4d733737` 时同步调整 4 处）**：
  1. `src/backend.rs` 结构体初始化 `CoreControlConfig` 补齐 `lock_root: None`（或由环境变量/测试传入）；
  2. `src/backend.rs` `submit_outcome()` 增加匹配 `CoreResultMsg::Planned { .. }`，`From<CoreControlError> for BridgeError` 增加匹配 `BackgroundStrictDenied` → `BridgeError::BackgroundStrictDenied`、`ConfirmationRequired` / `CleanupPending` / `Claim`；
  3. `IpcBackend` 复用 `deskdive::daemon::CoreLocalIpcClient`（删除过渡 `src/ipc_client.rs`）并完整解码 `CoreIpcResponse::{Observation, Submitted, Planned, Stopped}`（含消费 `StopReport` 清理确认结果）、`CoreIpcRequest::ObservePassive`（`18b59ce7` 已提供），并把过渡 `src/domain_lock.rs` 切换为直接复用 `deskdive::control::DesktopClaim`（两者已共享完全一致的 `RUSTCUA_LOCK_DIR` 与 `<root>/<domain.lock_key()>/runtime.lock` 布局）；
  4. **需与 `WU-0.1` / `WU-1.1` 协同补齐的外部 IPC 缺口（W12-06）**：
     - 对齐 `18b59ce7` 已落盘的 `ObservePassive` / `Stopped(StopReport)`；
     - 需 `WU-0.1` / `WU-1.1`（`WinIO`）按需通过 E1 暴露 `listWindows` / `focusWindow` / `restoreWindow` / `releaseAllInputs` / 窗口级帧捕获与面板人工输入接口，届时 `cua-kiki-bridge` 的 `capabilities` 再按真实生效能力同步放开（当前未实现项已诚实返回 `-32004 unsupported` 并从能力清单中移除）。
- **`sdk/`（独立 Cargo workspace）**：
  - `sdk/` 保持独立 workspace（`sdk/Cargo.toml` + `sdk/Cargo.lock`），只读 path 依赖 `../../../crates/cua-contract`，**无需改动根 `Cargo.toml`**。
  - `sdk/crates/cua-driver-sdk` 将任意 `CoreIpcResponse` 原样序列化透传为 JSON，合流 `4d733737` 后自动兼容 `Observation`、`Submitted` 与 `Planned` 变体，零代码破坏；后续可在 `sdk/crates/cua-driver-sdk/tests/ipc_roundtrip.rs` 增补真实变体断言。
  - 根 CI 增加独立步骤覆盖 SDK 与 Kiki 插件：
    1. `bash sdk/scripts/smoke.sh`（头文件 `--check`、`clippy -D warnings`、Rust 测试、真实 C 消费者编译与离线/实时运行、UniFFI Python 生成与 `py_compile`；Linux/macOS CI 将第 6 步库文件名切换为 `.so`/`.dylib` 并实跑 Unix UDS 分支）
    2. `node integrations/kiki-cua/scripts/sync-manifest.mjs --check`
    3. `node --test integrations/kiki-cua/test/*.test.mjs tests/wu-1.2/kiki_bridge_e2e.test.mjs`

---

## 4. 形态 A 零模型/零录制验证门禁命令

合流至根 workspace 后可直接沿用 `AGENTS.md` 既有命令：

```bash
cargo clippy -p cua-kiki-bridge --no-default-features --all-targets -- -D warnings
cargo tree -p cua-kiki-bridge --no-default-features -e normal,build,features
cargo test -p cua-kiki-bridge --no-default-features
cargo test --lib mcp
cargo test --test mcp_suite
cargo test --test mcp_queue_stop
python scripts/check_architecture.py . --skip-self-test --check-ratchet
```

完整分项记录参见同目录：
- `evidence/wu-1.2/k1_baseline.md` / `k1_baseline.json`（K1 原插件基线实测样本）
- `evidence/wu-1.2/w3_root_cargo_notes.md`（力工 3 桥与 MCP 详细契约与红→绿记录）
- `evidence/wu-1.2/w4_root_cargo_notes.md`（力工 4 SDK ABI 与 C/UniFFI 详细实测记录）

---

## 5. Wave 2 新增：`crates/cua-browser/` 独立无模型 Ego 驱动接线清单（交 `WU-0.1`）

> 适用分支：`wu/1.2-w2`（基线 `integration@391c55a81bee059ed948d6c2439104a1d254711e`）
> 严格遵守形态 A 硬红线：**`crates/cua-kiki-bridge/` 与 `integrations/kiki-cua/` 绝不依赖 `cua-browser`，绝不新增浏览器工具。**

### 5.1 根 `[workspace]` 成员纳入 `crates/cua-browser`

```toml
[workspace]
members = [
    ".",
    "crates/cua-contract",
    "crates/cua-a11y",
    "crates/cua-a11y/xa11y-core",
    "crates/cua-a11y/xa11y-windows",
    "crates/cua-a11y/xa11y-macos",
    "crates/cua-a11y/xa11y-linux",
    "crates/cua-kiki-bridge",
    "crates/cua-browser",
    "tools/cua-testkit",
]
resolver = "2"
```

同步清理 `crates/cua-browser/Cargo.toml`（合流时由 `WU-0.1` 或 `WU-1.2` 一并完成）：
1. 删除顶部的过渡 `[workspace]` 空表；
2. 将镜像的 `[lints.rust]` / `[lints.clippy]` 替换为：
   ```toml
   [lints]
   workspace = true
   ```
3. 清理未入库的过渡 `crates/cua-browser/Cargo.lock`。

### 5.2 根包挂可选 `ego-service` feature（仅服务侧按需编入 E1，绝不进入形态 A 桥）

```toml
[features]
# 供标准共存构建与形态 B 的 E1 执行服务按需编入无模型 Ego 驱动；
# 形态 A（`cua-kiki-bridge --no-default-features`）严禁启用或依赖该 crate。
ego-service = ["dep:cua-browser"]

[dependencies]
cua-browser = { path = "crates/cua-browser", optional = true }
```

### 5.3 与 `WU-0.1` W2-A（`integration@fc163c10705b797c0ee2c1024641f2c27f0835fb`）真实契约对齐与显式投影清单

已只读核对主仓 `workspace/` 在 `fc163c10705b797c0ee2c1024641f2c27f0835fb` 冻结的 `C1` 与 `E1` 真实定义。本地 `crates/cua-browser/src/contract.rs` 与 `fc163c10` 的 `crates/cua-contract/src/browser.rs` **并非字段 1:1 严格同构**；合流时须在 `src/control/browser.rs`（`BrowserServiceAdapter` 薄适配层）执行以下显式投影与约束统一：

1. **`C1` 浏览器协议显式投影点（`crates/cua-browser/src/contract.rs` ↔ `crates/cua-contract/src/browser.rs`）**：
   - `SessionOp`：`cua-browser` 含驱动层可选字段 `cli_path` / `server_name` / `profile_on_create`（`Check`/`Connect`），而 `C1` `SessionOp` 不直接暴露未审本地可执行路径；薄适配层须由服务端配置/连接注册表解析 `EgoTarget` 并投影至 `cua-browser`。
   - `RunOp::Steps`：`cua-browser` 使用强类型 `PageStep`（20 变体、结构化参数），`C1` 使用 `BrowserStep { op: BrowserStepOp, params: serde_json::Value }`；适配层需逐变体显式反序列化校验并投影，拒绝未知字段与非法 URL/坐标。
   - `RunOp::Node`：`cua-browser` 携带完整 `NodeScriptApproval { script_digest, approved_holder, target_fingerprint, epoch, expires_at_unix_ms }`，`C1` 的审批由 E1 受信宿主构造并绑定；适配层须由 E1 侧根据受信审批记录生成 `NodeScriptApproval`（绝不信任客户端 JSON 自报字段）。
   - `ArtifactRef` 与 `BrowserReceipt`：`cua-browser` 返回本地私有 `shotDir` 的 `path`、`width`/`height` 与结构化 `steps`/`status`/`data`，`C1` 使用受限附件句柄 `ArtifactRef` 与 `BrowserRejection`；合流时须在适配层完成附件托管/按需读取与字段投影，且实测附件真实读回。
   - `ResourceKind` ↔ `BrowserResource`：驱动层已真实分类上报 `PageOnly` / `SharedClipboard` / `WindowFocus` / `HostCommand`（`SharedDownload` 当前仅在 `contract.rs` 定义枚举以对齐协议，W2 尚无步骤发出）；适配层将其显式映射至 `BrowserResource::{PageOnly { space_key }, SharedClipboard, SharedDownloads, SharedFocus, HostNodeCommand}`。
2. **连接代际（`connection_generation`）统一约定**：
   - `crates/cua-browser/src/discovery.rs` 在 `connect`（重连成功）与 `disconnect` 时均递增 `generation`；主仓 `WU-0.1@84ee5120` 的 `src/control/browser.rs` 也已补齐断后重连升代。W2-B 合流时须统一由 E1 单一权威维护并下传连接代际，杜绝驱动与 E1 各自维护两套代际导致错配。
3. **`PrivateFileStore` 与 `src/host/private_file.rs` 无模型存储原语对接**：
   - `crates/cua-browser/src/storage.rs` 的 `PrivateFileStore` trait 由 E1 侧提供薄包装委托给 `src/host/private_file.rs`（`PrivateFile`、`FileRevision`、`FileLock`、`compare_and_swap`、`preserve_corrupt_copy`），`cua-browser` 始终不反向依赖 `deskdive`。
4. **`DispatchGate` 与 `BrowserDispatchGate::admit_next` 两阶段投递对接**：
   - 驱动保证每个独立可变分段均先建立空 `stdin` 管道并登记可取消进程句柄（Windows 绑定自有 `JobObject`，Unix 独立进程组），再调用 `DispatchGate::admit_next(command_id, step, resources)`（对应 `fc163c10` `BrowserDispatchGate::admit_next(&self, command_id, step, &[BrowserResource])`），仅在放行后写入单行 `await import(<file URI JSON>)` 并关闭管道。
5. **MCP / SDK 联调与 `fc163c10` 合流编译补齐点**：
   - `src/mcp/scheduler.rs` 仅允许显式 `session_stop` 触发全局 `host.stop()`；无目标/空值/未知目标的 `notifications/cancelled` 绝不触发全局停机，带 `requestId`/`command_id` 的定向取消经 `RequestCanceller` 派发并按原位取消目标请求；
   - 注意：当前默认 `NoopCanceller` 仅作解耦桩，且仅携带 `command_id`（无 `requestId`）时目前只转发给 `RequestCanceller` 钩子、尚未映射到未执行的排队 MCP 请求；W2-B 合流对接 `CoreIpcRequest::BrowserCancel` 时须实证 `command_id` 与排队/在飞 MCP 请求的真实映射以及 E1 真取消（不可仅凭钩子被调替代真取消证据）；
   - `sdk/crates/cua-driver-sdk/src/long_call.rs` 提供对齐 `15 s` 客户端超时的有界 `pending` / `result(command_id)` 轮询与定向取消辅助，合流后对接 `CoreIpcRequest::{Browser, BrowserCancel, BrowserResult}` 与 `CoreIpcResponse::Browser(BrowserReceipt)`，并补充无 Key MCP、C 与 UniFFI 的真实浏览器消费者端到端实测；
   - **SDK 测试穷举匹配同步点**（合流至 `fc163c10` 后随 `WU-1.2` 联调 PR 同步补齐）：
     - `sdk/crates/cua-driver-sdk/tests/ipc_roundtrip.rs:49,90`：`CoreIpcResponse::Status` 补 `capabilities: ServiceCapabilities::default()`，`match request` 补 `CoreIpcRequest::{Browser(..), BrowserCancel{..}, BrowserResult{..}}`；
     - `sdk/crates/cua-driver-sdk/tests/c_consumer_live.rs:46,83`：同上补齐 `capabilities` 字段与 3 个新请求变体。
6. **Windows 本机实机验证门禁命令**：
   - 离线回归：`cargo test --locked -p cua-browser`
   - Windows 本机实机矩阵：`cargo test --locked -p cua-browser --test ego_live -- --ignored --nocapture --test-threads=1`（或执行 `pwsh scripts/wu-1.2/ego/live.ps1`）
   - 形态 A 物理零依赖复验：`cargo tree -p cua-kiki-bridge --no-default-features -e normal,build,features --locked`（确认输出不含 `cua-browser`、`cua-brain`、模型/录制 crate）。
