# WU-1.2 力工 3：`cua-kiki-bridge` 形态 A 薄桥与 `src/mcp` 重构说明（给 WU-0.1）

## 结论

- 根 `Cargo.toml`、`Cargo.lock`、`build.rs`、`src/lib.rs`、`src/daemon/`、`donors/`、`integrations/`、`sdk/` 一字未改；`git diff --stat` 在根仓范围内只有 `src/mcp.rs`（重构）与 `tests/control_support.rs`（进入本 worktree 前已存在的他人格式化改动，未触碰）。
- `crates/cua-kiki-bridge/` 是自洽的独立 Cargo workspace（`Cargo.toml` 含空 `[workspace]` 表，自有 `Cargo.lock`），通过 `deskdive = { path = "../..", default-features = false }`、`cua-contract = { path = "../cua-contract" }` 只读引用根包，可独立 clippy/test；根 manifest 接入步骤见 §2。
- `src/mcp.rs` 拆为 `src/mcp.rs` + `src/mcp/{scheduler,tools,response,rmcp_adapter}.rs`，`deskdive::mcp` 原有公开 API（`McpError`、`serve_stdio`、`serve_stdio_over_ipc`、`serve_rw`、`serve_rw_attached`、`serve_rw_over_ipc`）与 `tests/mcp_suite.rs` 19 项行为全部保留；`src/mcp.rs:107` 满 32 队列停读 stdin 的缺陷已修复并做红→绿回归（§6）。
- `src/mcp/rmcp_adapter.rs` 已按 `rmcp = "3.5.1"` 真实源码在临时探针 crate 中编译 + clippy 校验通过（§4）；根 `Cargo.toml` 尚未声明 `rmcp` 依赖/feature，当前仓内构建只多 1 条 `unexpected_cfgs: rmcp` 警告，无其他新增 warning。

## 1. 产物清单

| 路径 | 职责与机制 |
|---|---|
| `crates/cua-kiki-bridge/Cargo.toml` | 独立 workspace 过渡清单（头部注释写明 WU-0.1 接入时删除 `[workspace]` 并把 `[lints]` 改为 `workspace = true`）；`[lints.rust]`/`[lints.clippy]` 显式镜像根 `Cargo.toml`（含 `unwrap_used`/`panic`/`get_unwrap`/`large_futures`/`clone_on_ref_ptr` 等）；禁止 crate 0 项 |
| `crates/cua-kiki-bridge/.gitignore` | 忽略过渡期 `/target/` 与 `/Cargo.lock`，防止误提交独立 workspace 产物 |
| `crates/cua-kiki-bridge/src/ipc_client.rs` | 纯客户端 Core IPC（无任何 listener/server 字面量，A4 合规）。帧格式与 `src/daemon/ipc.rs:186-313` 一致：4B 大端 u32 长度 + `rmp_serde::to_vec_named(IpcWireEnvelope::new(request))`，`MAX_REQUEST=1MiB`、`MAX_RESPONSE=64MiB`；每请求一条连接、15s 超时（`IPC_CLIENT_TIMEOUT`）。Windows 用 `ClientOptions::new().open`，`ERROR_PIPE_BUSY(231)` 每 10ms 重试上限 2s（同 `src/daemon/ipc/windows.rs:177-197`）；Unix 用 `UnixStream::connect`。`IpcClientError::{ConnectionRefused, Connect, Timeout, ProtocolMismatch, Server, Io}` + `is_connection_refused()`/`is_protocol_mismatch()`；`CoreIpcResponse::Error{ProtocolMismatch}` 映射为 `ProtocolMismatch`，其它 Error 为 `Server`。方法：`status/observe/acquire_lease/release_lease/submit/stop/pause/resume/update_coexistence/reset_session/shutdown` |
| `crates/cua-kiki-bridge/src/backend.rs` | `BridgeBackend` trait（object-safe `BoxFuture`）、`BackendMode`、`DEFAULT_COEXISTENCE = CoexistencePolicy{Preferred, auto_yield:false, deadband_px:6}`、`BridgeError`（`rpc_code/kind/data`）、`StatusSnapshot`/`ObservationFrame`/`WindowEntry`/`SubmitOutcome`。`EmbeddedBackend`：`CoreControlHandle::start(config, Arc<dyn DesktopBackend>)`（`ExecutionMode::Standard`、`InputDomain::local_desktop()`、30s action timeout）+ `desktop::platform_desktop()`；`submit` 无租约时 `submit_action(Some(GrantOwner::Mcp), ..)`，有租约时 `submit_with_lease`，`CoreControlError::Unavailable` 时回查 `status()`，blocked 则映射 `BridgeError::Blocked(state)`；`list_windows`→`desktop.list_windows()`（按 title/app/class 子串过滤），`focus_window`→`focus_window_by_id` + 反查条目，`release_all_inputs`→`desktop.release_all_inputs()`；`restore_window`/`clipboard*` 返回结构化 Unsupported（契约缺口，§3）。`IpcBackend`：`status` 校验 `instance.protocol_version == IPC_PROTOCOL_VERSION(2)`；`observe` 收到 `Accepted` 返回 Unsupported；`submit` 无租约时先借 `ttl_ms=5000` 短租、提交后释放；`shutdown` 不关闭共享 daemon |
| `crates/cua-kiki-bridge/src/protocol.rs` | 手写 CLI 解析（`--mode kiki\|mcp`、`--embedded`、`--ipc-endpoint <path>`、`--version`；`clap` 是 A2 禁用依赖，不引入）+ `usage()`；`open_backend`：`--embedded` 直接嵌入，显式 endpoint/`RUSTCUA_IPC_ENDPOINT` 走 IPC 且不降级，默认端点先试 IPC 仅在 `ConnectionRefused` 时回退嵌入。Kiki 驱动桥（§3 摘要）与 `--mode mcp` 无 Key MCP 服务共用 `BridgeBackend`；图像：按虚拟桌面像素裁剪（win32 同款 clamp）、`max_size` 等比缩放、PNG/JPEG(q30..95)、grid overlay（100..900 步长 100，5x7 位图数字标签）、FNV-1a 抽样 `pixelHash` |
| `crates/cua-kiki-bridge/src/main.rs` | stderr-only tracing（`with_writer(std::io::stderr)`、`with_ansi(false)`、`EnvFilter` 默认 `info`）；`--version` 写 stdout；参数错误写 stderr + `ExitCode::from(2)`；启动失败 exit 1；`BrokenPipe` 视为正常退出；无 `print!/println!/dbg!`（用 `std::io::Write` 显式写） |
| `crates/cua-kiki-bridge/src/lib.rs` | 模块导出与来源注释（`win32-bridge.mjs:29-329`、`src/daemon/ipc.rs:186-313`、`src/mcp.rs:52-129`） |
| `crates/cua-kiki-bridge/tests/bridge_kiki.rs` | Embedded + `FakeDesktop` 经真实 `serve_kiki` 端到端：ready 行、ping/status/listMonitors/getCursorPos、capture(PNG 缩放 / JPEG+crop+grid / hwnd 报 Unsupported)、预览不占租约、mouseMove/mouseClick/mouseDrag/keyChord/typeText(+submit Enter)/mouseScroll(-deltaY notches) → `FakeDesktop::recorded()` 断言、acquireRemoteLease→grant_owner=mcp→动作→releaseRemoteLease、setCoexistence 合并、listWindows/focusWindow、clipboard/restore/mouseDown/mouseUp/holdKey/横向滚动/clipboard 模式 typeText 的 -32004、releaseAll、stop→-32001 blocked→resume、takeover、shutdown 退出；另有解析错误/通知/越界/未知方法/右键 drag/click modifiers 校验 |
| `crates/cua-kiki-bridge/tests/scheduler_queue.rs` | 自定义阻塞 `BridgeBackend`（动作文本 `hold` 挂起直到 stop 唤醒；同 `CoreControlHandle::stop` 语义）：Kiki 1 活动 + 32 排队 + 2 溢出 → 立即 -32003（固定 message）+ stop <1s + 活动与 32 排队全 drained 为 -32001 terminated；MCP 1 活动 desktop_act + 32 排队（含 1 个后续 act）+ 3 溢出 -32003 + `session_stop` <1s、37 条纯 JSON 回复、后续 act -32001、pings 保序、stop 回复最后；两种协议的 `notifications/cancelled` 立即 stop 且无回复；MCP `initialize`/`tools/list` 5 工具/session_status 冒烟 |
| `crates/cua-kiki-bridge/tests/ipc_mode.rs` | Mock E1 core（Windows named pipe 采用与 `src/daemon/ipc/windows.rs` 相同 listener 模式：先建下一实例再交付已连接实例；Unix 用 `UnixListener`；均在本文件 `tests/` 下，A4 豁免）：`CoreIpcClient` 全量请求帧 ↔ 响应解码；`ProtocolMismatch` 错误与旧 `protocol_version` 均归类为协议不兼容，缺失 endpoint 归类 `ConnectionRefused`；`IpcBackend` observe 报 Unsupported、warm `submit` 的 acquire(5000ms)/submit/release 三帧顺序、lease 往返、coexistence、unsupported 方法集合 |
| `crates/cua-kiki-bridge/tests/mcp_mode.rs` | `--mode mcp` 经真实 `serve_mcp` + Embedded + `FakeDesktop`：initialize/ping/tools/list（恰 5 工具、无 oneOf）、desktop_observe（text+image、无 structuredContent、JPEG 可解码、roi+max_size 得到 320x240、越界 roi -32602 带 bounds、null 选项拒绝）、desktop_act（text→`Primitive::Text`、双 action/未知字段/仅 semantic_action 的对应错误）、session_status/session_stop/session_resume（terminated 后 -32001）、通知不执行不回复、未知方法 -32601 |
| `crates/cua-kiki-bridge/tests/cli_binary.rs` | 编译后的二进制 `--version` 只写 stdout；`--mode cli`/缺参 exit 2、stdout 为空、stderr 含错误与 `Usage:` |
| `src/mcp.rs` | 模块文档、`McpError` 原 5 变体、`serve_stdio`、`serve_stdio_over_ipc`、`serve_rw`、`pub use serve_rw as serve_rw_attached`、`serve_rw_over_ipc`（原签名与返回类型不变）；`mod response; #[cfg(feature="rmcp")] mod rmcp_adapter; mod scheduler; mod tools;` |
| `src/mcp/scheduler.rs` | `serve_loop` 与修复后的调度：`MAX_ORDINARY_QUEUE=32`、`OVERLOAD_CODE=-32003`、`OVERLOAD_MESSAGE="Request queue full (32 pending); wait for in-flight work or send session_stop"`；`Queued::{Pending(Packet), Ready(Value)}`；读分支 `if !eof` 永不因队列满停读；`notifications/cancelled` 立即 `host.stop().await` 无回复；`tools/call session_stop` 且状态不在 `Paused\|Terminated\|Editing` 时立即 `frame(host, packet, &mut None)` 并把回复作为 `Queued::Ready` 入队尾保 FIFO；合法通知丢弃；无 id 非法请求立即回 Invalid Request；Pending>=32 立即写 -32003。`frame`/`dispatch` 校验与错误码逐字保留（-32700/-32600/-32601/-32602）。文件内含 5 个 `#[cfg(test)]` 测试（自定义 Host 替身） |
| `src/mcp/tools.rs` | 原 `tools()`（6 工具、action 12 键、无 oneOf）、`Act/Annotate/Observe`（`deny_unknown_fields`）、`params`、`capture_params`（null 选项拒绝）、`envelope`、`call`、`submission_result`、`SentView`、`screenshot_encoded`（保留 Codex CLI text+image 无 structuredContent 注释与行为）全部从旧 `src/mcp.rs` 迁入；新增 `sanitize_unsigned_integer_formats`（移植 `donors/computer-use-linux/src/server.rs:384-408`）与 `sanitize_tool_schemas`（donor 437-471 思路，供 `tools/list` 与 rmcp 路由共用）；原 3 个单测迁入并把 `.unwrap()` 改为 `.expect`；新增 sanitize 单测 |
| `src/mcp/response.rs` | `error`、`state_name`（`SessionState`→wire 名，替掉 `state.as_str().unwrap()`）、`blocked`（仍用 `ERR_MCP_BLOCKED.replacen("{}", name, 1)` + `data.state`）、`host_error`、`control_error`（Busy -32002、Blocked、InvalidRoi、InvalidRequest/Desktop InvalidInput）、`structured_tool_result<T: Serialize>(output, Option<ImageBlock>, Option<bool>)`（移植 donor 5959-5983：image 块置首、JSON 文本 + structuredContent、`ok==false && background.retry_to_continue!=true` 推导 isError、可显式覆盖）、`tool_result`（委托前者并显式传 failed，行为与旧实现完全一致）；4 个单测 |
| `src/mcp/rmcp_adapter.rs` | `#[cfg(feature = "rmcp")]`，对标 `rmcp = "3.5.1"`，详见 §4 |
| `tests/wu-1.2/mcp_queue_stop.rs` | 经真实 `deskdive::mcp::serve_rw` + `tests/control_support.rs` Harness 的队列回归（见 §6：需根 manifest 注册或移至 `tests/` 才自动发现） |

## 2. 根 `Cargo.toml` 接入清单（WU-0.1 写域，精确改动）

1. `[workspace] members` 加入 `"crates/cua-kiki-bridge"`。
2. 删除 `crates/cua-kiki-bridge/Cargo.toml` 顶部的 `[workspace]` 表，把 `[lints.rust]` 与 `[lints.clippy]` 两块整体替换为：
   ```toml
   [lints]
   workspace = true
   ```
   （bridge 的显式 lints 是从根 `Cargo.toml` 逐项镜像的，不新增任何 lint。）
3. 可选 `rmcp` 依赖与 feature（供 `rmcp_adapter.rs` 与 Form B 使用）：
   ```toml
   [dependencies]
   rmcp = { version = "3.5.1", optional = true, features = ["transport-io"] }

   [features]
   rmcp = ["dep:rmcp"]
   ```
   - 对照 donor：`donors/computer-use-linux/Cargo.toml:69` 为 `rmcp = { version = "3.5.1", features = ["transport-io", "transport-streamable-http-server"] }`；本桥只用 stdio，不需要 streamable-http。
   - `src/mcp` 本身被根 `src/lib.rs` 的 `#[cfg(feature = "byok")]` 门控，`rmcp_adapter` 依赖 `crate::mcp` 与 `crate::host::Host`；若希望形态 B 默认携带 rmcp 适配器，可写 `rmcp = ["dep:rmcp", "byok"]`，否则要求调用方同时启用 `--features rmcp,byok` 或按根现有 feature 约定调整（推荐前者）。
   - 未启用 `rmcp` 时依赖图完全不出现 `rmcp`（形态 A 禁止 crate 检查仍为 0，实测见 §6）。
   - 声明 `rmcp` feature 后，`src/mcp.rs:21` 的 `#[cfg(feature = "rmcp")]` 不再是未知 feature，当前唯一的 `unexpected_cfgs` 警告消失（按 CODING_STANDARDS「禁止裸 `#[allow(...)]`」未写 `allow`/`expect`；`expect` 会在 feature 声明后变成 `unfulfilled_lint_expectations`）。
4. 刷新根 `Cargo.lock`（`cargo metadata`/`cargo check` 自动写回），纳入 `rmcp 3.5.1` 及其传递依赖；`crates/cua-contract` 不动。
5. `scripts/check_architecture.py`（WU-0.1 写域）：
   - 把 unwrap 棘轮基线由 `397` 下调为 `396`（本单已清零 `src/mcp.rs` 的原 1 处生产 `.unwrap()`，实测 `production bare .unwrap(): 396 across 69 file(s) (legacy baseline 397)`，脚本提示 `ratchet: baseline can be lowered from 397 to 396`）。
   - 若脚本以 `cargo metadata` 枚举包，把 bridge 纳入 workspace 后会自动覆盖 A2/A4/check-mcp-stdout；建议补跑一次确认 `crates/cua-kiki-bridge` 出现在扫描范围，并保留「形态 A 禁止 crate」校验对 `cua-kiki-bridge --no-default-features` 的覆盖。
6. CI/门禁沿用 `AGENTS.md` 已列命令：
   - `cargo clippy -p cua-kiki-bridge --no-default-features --all-targets -- -D warnings`
   - `cargo tree -p cua-kiki-bridge --no-default-features -e normal,build,features`
   - `cargo test -p cua-kiki-bridge --no-default-features`（无需额外 test harness；bridge 的 5 个测试文件都在 `tests/*.rs` 自动发现）
7. `tests/wu-1.2/mcp_queue_stop.rs` 不在 cargo 自动发现路径：在根 `Cargo.toml` 增加
   ```toml
   [[test]]
   name = "mcp_queue_stop"
   path = "tests/wu-1.2/mcp_queue_stop.rs"
   ```
   或把文件移到 `tests/mcp_queue_stop.rs`（文件内 `#[path = "../control_support.rs"]` 相应改为 `"control_support.rs"`）。WU-1.2 已通过临时复制到 `tests/` 实跑（§6）。
8. 独立 workspace 的 `crates/cua-kiki-bridge/Cargo.lock` 与 `target/` 已由 `crates/cua-kiki-bridge/.gitignore` 忽略；接入根 workspace 后不再使用，可删除该文件。
9. 直接依赖实测解析（独立 workspace 的 `cargo tree --depth 1`）：`base64 0.23.1`、`cua-contract 0.1.0 (path)`、`deskdive 0.4.1 (path, default-features=false)`、`image 0.25.10 (png,jpeg)`、`rmp-serde 1.3.1`、`serde 1.0.230`、`serde_json 1.0.157`、`thiserror 2.0.21`、`tokio 1.54.2 (macros,rt-multi-thread,sync,time,io-std,io-util,net)`、`tracing 0.1.45`、`tracing-subscriber 0.3.24 (fmt,env-filter,smallvec,tracing-log)`、`uuid 1.29.3 (v4,serde)`。若根引入 `[workspace.dependencies]`，需保证上表版本或兼容旧版仍在根 lock 内；注意 `serde_json` 根 lock 版本若不同，桥代码不使用版本敏感 API。

## 3. Kiki 驱动桥行为摘要与契约缺口

### 3.1 协议与调度

- 启动即向 stdout 写 ready 行：`{"jsonrpc":"2.0","method":"ready","params":{"backend":"cua-kiki-bridge","version":"0.1.0","protocol":"rust-cua-bridge-v1"}}`（与 `integrations/kiki-cua/lib/win32-bridge.mjs` 一致，无需 id）。
- 方法集合：参考驱动的 `ping`、`mouseMove`、`mouseClick`、`mouseDown`、`mouseUp`、`mouseDrag`、`mouseScroll`、`keyChord`、`holdKey`、`typeText`、`clipboardGet`、`clipboardSet`、`listMonitors`、`getCursorPos`、`listWindows`、`focusWindow`、`restoreWindow`、`capture`、`releaseAll`、`shutdown`，另加 `status`、`setCoexistence`、`acquireRemoteLease`、`releaseRemoteLease`、`stop`、`takeover`、`resume`、`pause` 与通知 `notifications/cancelled`。
- 带外高优先级方法（即使普通请求在飞也立即处理）：`stop`、`takeover`、`releaseAll`、`resume`、`pause`、`shutdown`、`setCoexistence`、`acquireRemoteLease`、`releaseRemoteLease`，以及 `notifications/cancelled`（立即 `backend.stop()`，无回复）；它们不占普通队列额度。
- 普通方法 FIFO 排队，最多 32 条等待；满时第 33 条起立即收到 `{"code":-32003,"message":"Request queue full (32 pending); wait for in-flight work or send session_stop"}`，读取分支永不停读 stdin。
- `capture` 只做预览（read-only `observe`），不申请写租约；支持 `originX/Y,targetW/H,hasCrop,cropX/Y/W/H,maxWidth/maxHeight,overlay=grid|som|none,format=png|jpeg,quality`，返回 `{mimeType,pixelHash,imageBase64,byteLength,imageSize,logicalSize,targetOrigin,cropBounds,cursor,foregroundWindow,accessibility:[]}`。`hwnd` 非空返回 -32004（窗口帧属 WinIO）。
- `listMonitors` 返回 `{monitors:[{id,index,deviceName,primary,bounds,workArea,dpiX,dpiY,scaleFactor}],virtualScreen,cursor,selfElevated:false}`；`getCursorPos` 返回 `{x,y}`；`mouseClick`/`mouseMove`/`mouseDrag`/`mouseScroll`/`keyChord`/`typeText` 返回 `{ok,blocked:false,cursor?,outcome}` 或失败时 -32001/-32002/-32602/-32004；`releaseAll` 返回 `{ok:true}`；`shutdown` 返回 `{ok:true,shutdown:true}` 后进程退出；`stop`/`takeover` 返回 `{ok:true,stopped:true,state,session}`。
- 坐标转换：Kiki `screenX/screenY` 为虚拟桌面像素，用当前 `Observation.bounds` 线性归一化到 `NormPoint`（`(x - bounds.x)/(bounds.width-1)`），`CoreControlHandle` 再经 `NormPoint::to_pixel` 还原，e2e 用 `FakeDesktop::recorded()` 验证动作落点。`mouseScroll.deltaY` 为 notches 且正数向下，映射 `CoreAction::Scroll.delta = round(-deltaY)`（0 时按符号取 ±1），对应驱动 `Primitive::Scroll.delta` 的 notch 数（正数=向上）。
- 无租约动作：Embedded 走 `CoreControlHandle::submit_action(Some(GrantOwner::Mcp), envelope, action)`（ephemeral grant）；IPC 模式先 `AcquireLease(ttl_ms=5000)` 再提交并释放。`acquireRemoteLease` 保存 token，后续动作带该租约，`releaseRemoteLease`/`shutdown` 释放。

### 3.2 契约缺口（需 WU-0.1 / E1 判断）

1. **`CoreIpcResponse` 缺观察载荷与提交回执**（`crates/cua-contract/src/ipc.rs:244-262`）：只有 `Status/LeaseGranted/LeaseReleased/Accepted/Busy/Error`。对照 `src/daemon/ipc.rs:137-147` 的内部 `IpcResponse::Observation`。现状：`IpcBackend::observe` 收到 `Accepted` 时返回 `-32004 unsupported`（不伪造截屏）；`submit` 返回 `SubmitOutcome::Accepted{observation_id}`。IPC 模式下依赖观察的 `capture`/`listMonitors`/`getCursorPos` 以及 `listWindows`/`focusWindow`/`restoreWindow`/`releaseAll`/`clipboardGet`/`clipboardSet` 均返回结构化 Unsupported；`status`/`setCoexistence`/`acquireRemoteLease`/`releaseRemoteLease`/`stop`/`pause`/`resume`/`mouseMove` 等提交类动作可用（`mouseMove` 需先有 bounds，见下）。
   - 说明：IPC 模式 `mouseMove` 等动作前会 `ensure_bounds`，在无缓存 bounds 时调 `observe` 得到 Unsupported，因此在契约扩展前 IPC 模式只能执行不依赖像素坐标的动作（`keyChord`/`typeText` 也走 `submit_kiki_action` 无需 bounds；`stop`/`pause`/`resume`/lease/coexistence/status 可用）。修复路径：扩展 `CoreIpcResponse` 增加 Observation（含 JPEG/RGBA、bounds、monitors、active_window、pointer）与 Submit 回执/`CommandOutcome`，然后在 `IpcBackend::observe` 与 `submit` 映射。
2. **`CoreAction` 缺按下/抬起与无状态释放**（`crates/cua-contract/src/ipc.rs:183-212`）：只有 `Move/Click/Drag/Scroll/Key/Text/Inspect/WaitMs/Stop`，无 `Press/Release`（或 `KeyDown/KeyUp`/`HoldKey`）与 `ReleaseInputs`。现状：`mouseDown`/`mouseUp`/`holdKey`、`mouseClick` 非空 `modifiers`、非左键 `mouseDrag`、`mouseScroll.deltaX != 0`、`typeText mode=clipboard` 均返回 -32004 `{"code":"unsupported",...}`，不伪造成功。`releaseAll` 在 Embedded 走 `desktop.release_all_inputs()`（释放驱动持有输入），但 `CoreAction` 本身无法表达“按下但不抬起”。
3. **窗口恢复与剪贴板**：`DesktopBackend`（`src/desktop/mod.rs`）目前只有 `focus_window_by_id`、`list_windows`、`release_all_inputs`；`restoreWindow`/`clipboardGet`/`clipboardSet` 返回 -32004，待 WU-1.1 `WinIO` 落地后接新方法或 `cua-kiki-bridge` 直接调用 WinIO。
4. **Kiki 扩展方法约定**：`acquireRemoteLease` 参数支持 `client_id`/`clientId` 与 `ttl_ms`/`ttlMs`；`setCoexistence` 接受完整或部分策略对象（按当前策略合并，未知字段 -32602）；`status` 返回 `{ok,backend,protocol,version,mode,session,coexistence,instance}`；`ping` 返回 `{ok,pid,backend,version,protocol}`。这些扩展返回结构尚未被 `integrations/kiki-cua` 消费，接入时以本单 `protocol.rs` 与 `tests/bridge_kiki.rs` 断言为准。

## 4. `src/mcp/rmcp_adapter.rs`（`#[cfg(feature = "rmcp")]`，对标 `rmcp = "3.5.1"`）

- 本机 registry 原本只有 `rmcp 3.1.4/3.10.0`；已从 crates.io 拉取真实 `rmcp = "=3.5.1"` 到仓外临时探针工程（`%LOCALAPPDATA%\Temp\rmcp-probe`，不在本仓），用与 `crate::host::Host`、`crate::mcp::tools` 同路径的桩模块 `#[path]` 引入真实 `src/mcp/rmcp_adapter.rs` 源文件（仅把文件头 `//!` 临时改 `//` 以适配 include 位置，源文件本身未改），执行 `cargo check` 与 `cargo clippy -- -D warnings -A dead_code` 均退出 0；格式化后再次校验仍通过。这验证了适配器对 3.5.1 的每个 rmcp 类型/方法签名（`ToolRouter/ToolRoute::new_dyn/ToolCallContext/ServerHandler/ServerConfig/ServerCapabilities/Implementation/ListToolsResult/PaginatedRequestParams/CallToolRequestParams/CallToolResponse/CallToolResult/ContentBlock/ErrorData/ErrorCode/ServiceExt::serve/transport::stdio/RunningService::waiting`）。
- 结构：
  - `DeskdiveMcp { host: Arc<dyn Host>, last: Arc<tokio::sync::Mutex<Option<SentView>>> }`，与 stdio 传输共用 `src/mcp/tools.rs` 的工具与执行路径。
  - `mcp_tool_router()`：用 `ToolRoute::new_dyn(Tool::new(name, desc, inputSchema), closure)` 注册 6 个工具（schema 直接取自 `tools::tools()`），随后按 donor `server.rs:437-471` 遍历 `router.map.values_mut()`，对 `Arc::make_mut(&mut route.attr.input_schema)` 与 `output_schema` 的每个 value 调用 `sanitize_unsigned_integer_formats`。
  - `impl ServerHandler for DeskdiveMcp`：手写 `get_info`（`ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_server_info(Implementation::new("deskdive", env!("CARGO_PKG_VERSION"))).with_instructions(...)`）、`list_tools`（`ListToolsResult { tools: self.mcp_tool_router().list_all(), ..Default::default() }`）、`get_tool`、`call_tool`（`ToolRouter::call(ToolCallContext::new(self, request, context)).await`）。
  - 结果转换：`tools::call` 的 JSON 结果 → `CallToolResult`：`content` 的 text/image 转 `ContentBlock::text` / `ContentBlock::image(data, mime_type)`（3.5.1 签名 data 在前）；存在 `structuredContent` 时用 `CallToolResult::structured(value)` 并覆写 content 保留多块布局；observation（无 structuredContent）用 `CallToolResult::success(content)`；`isError` 透传。JSON-RPC error → `ErrorData::new(ErrorCode(code), message, data)`。
  - `serve_stdio(host)`：`server.serve(rmcp::transport::stdio()).await` → `running.waiting().await`，错误映射 `McpError::Io(std::io::Error::other(..))`。
- 审计缺口/待补：本仓根 manifest 未接线（WU-0.1 写域），因此**尚未在本仓真实 `feature = "rmcp"` 下编译、clippy、运行 stdio 握手/工具调用**；接线后需补 `cargo clippy --features rmcp --all-targets -- -D warnings` 与一个真实 rmcp stdio 集成测试（initialize → tools/list → tools/call → 关闭）。
- 当前仓内构建仅有的新增警告：`warning: unexpected cfg condition value: rmcp`（`src/mcp.rs:21`），随 WU-0.1 在根 `Cargo.toml` 声明 `rmcp` feature 自动消失；未加任何 `allow`/`expect`。

## 5. `src/mcp` 重构要点

- 公开 API 与 `tests/mcp_suite.rs` 全部 19 项行为保持：`initialize` 版本协商（`2024-11-05`/`2025-03-26`/`2025-06-18`，默认 `2025-11-25`）、`serverInfo.name="deskdive"`、`ping`、`tools/list` 6 工具、`tools/call`（`desktop_observe`/`desktop_act`/`overlay_annotate`/`session_status`/`session_resume`/`session_stop`）。
- 错误与文案不变：`blocked(state)` 仍输出 `code=-32001`、`message=ERR_MCP_BLOCKED.replacen("{}", state_wire_name, 1)`、`data.state=state`；`control_error`（Busy -32002、Blocked、InvalidRoi -32602 带 `{monitor_id,bounds}`、InvalidRequest/Desktop InvalidInput -32602）、`host_error` 映射不变。
- `structured_tool_result`（`response.rs`）：按 donor `computer-use-linux/src/server.rs:5959-5983` 的规范：序列化输出，`isError = override.unwrap_or(ok==false && background.retry_to_continue != true)`，`content` 中 image 块置首再是 JSON 文本，同时写 `structuredContent`。现有 `tool_result(data, failed)` 委托它并显式传 `Some(failed)`，保证旧工具结果字节级一致；`screenshot_encoded` 保持“Codex CLI 见到 structuredContent 会丢弃同级图片”的注释和无 structuredContent 的 text+image 输出。
- `sanitize_unsigned_integer_formats`：逐字移植 donor 384-408（删除 `format` 为 `uint/uint8/uint16/uint32/uint64/usize` 的键并递归对象/数组；非 Object 根直接返回，与 donor 相同）。`tools/list` 派发时对返回 schema 调用 `sanitize_tool_schemas`（当前 schema 不含 `format: uint*`，无输出变化，确保非 rmcp 构建中该函数有生产调用点、无 dead_code 警告）。
- `tools.rs` 的 3 个原单测与 `response.rs` 4 个新单测（blocked 文案、Busy 映射、structured_tool_result 图片置首/推导规则）全部使用 `.expect`，生产代码与测试均无裸 `.unwrap()`。

## 6. 实测记录（Windows x86_64，rustc/cargo 1.99.1，最终候选）

### 6.1 红→绿回归（`tests/wu-1.2/mcp_queue_stop.rs`）

- 旧代码红测：在工作树内临时把 `src/mcp.rs` 还原为 `git show HEAD:src/mcp.rs`（仅该文件，属本单写域），并把 `tests/wu-1.2/mcp_queue_stop.rs` 临时复制为 `tests/__wu12_tmp_mcp_queue_stop.rs`（仅 `#[path]` 改为 `"control_support.rs"`），执行 `cargo test --test __wu12_tmp_mcp_queue_stop`：两项均 FAILED，1.02s 后于 `tests\__wu12_tmp_mcp_queue_stop.rs:48`（`next_frame` 的 1s `timeout().expect("reply must arrive within 1s")`）panic —— 旧 `queued.len() < 32` 读守卫使第 33 条溢出帧与随后的 `session_stop`/cancelled 通知永不被读取。
- 新代码绿测：恢复重构后 `src/mcp.rs` 与 `src/mcp/` 后重跑同一临时测试：`test result: ok. 2 passed; 0 failed; finished in 0.00s`（`stop_preempts_blocked_action_when_queue_is_full_and_overflow_is_rejected_immediately` 与 `cancelled_notification_preempts_blocked_action_without_a_reply`，两者用真实 `serve_rw` + `Harness` 的 60s `wait` 动作验证 1s 内 stop 抢占、32 排队被阻塞拒绝、3 条溢出即时 -32003 消息逐字匹配、通知无回复）。临时副本与备份文件已删除，`git diff src/mcp.rs` 为重构新版本。

### 6.2 门禁实跑

| 命令 | 结果 |
|---|---|
| `cargo clippy --manifest-path crates/cua-kiki-bridge/Cargo.toml --no-default-features --all-targets -- -D warnings` | exit 0, `Finished dev profile`（deskdive 路径依赖自身 31 条既有 warning 非桥代码产生） |
| `cargo tree --manifest-path crates/cua-kiki-bridge/Cargo.toml --no-default-features -e normal,build,features` | exit 0，834 行；`reqwest/clap/cpal/ratatui/crossterm/tokio-tungstenite/toml/cosmic-text/csv/sys-locale/cua-brain/rmcp` 均 `absent`（0 个禁止 crate） |
| `cargo test --manifest-path crates/cua-kiki-bridge/Cargo.toml --no-default-features` | exit 0：lib 7 + `bridge_kiki` 2 + `cli_binary` 1 + `ipc_mode` 3 + `mcp_mode` 2 + `scheduler_queue` 4 = **19 passed**, 0 failed |
| `cargo test --test mcp_suite` | exit 0：**19 passed**, 0 failed |
| `cargo test --lib mcp` | exit 0：**13 passed**（233 filtered；原 3 个工具测试 + 新增 4 response + 5 scheduler + 1 sanitize），0 failed |
| `python scripts/check_architecture.py . --skip-self-test --check-ratchet` | exit 0：`production bare .unwrap(): 396 across 69 file(s) (legacy baseline 397)`、`ratchet: baseline can be lowered from 397 to 396`、`architecture check passed` |
| `cargo check --lib`（根，默认 features） | exit 0，仅 1 条 `unexpected cfg condition value: rmcp`（见 §4） |
| `cargo check --no-default-features --lib`（根） | exit 0（`src/mcp` 受 byok 门控不参与；形态 A 既有结构未变） |
| 临时 `cargo test --test __wu12_tmp_mcp_queue_stop` | 红测 0 passed / 2 failed（基线 `src/mcp.rs`）；绿测 2 passed（重构后，已删除临时文件） |
| 仓外探针 `cargo clippy -- -D warnings -A dead_code`（真实 `rmcp 3.5.1` + `rmcp_adapter.rs`） | exit 0 |

### 6.3 静态红线自检

- 生产代码 grep：`src/mcp.rs`、`src/mcp/*.rs`、`crates/cua-kiki-bridge/src/*.rs` 中 `.unwrap()` 命中 0；`print!`/`println!`/`dbg!` 命中 0；`crates/cua-kiki-bridge/src/` 中 `Listener::bind`/`TcpListener::bind`/`UnixListener::bind`/`CreateNamedPipe`/`NamedPipeServer`/`ServerOptions`/`libc::listen` 命中 0（`UnixListener`/`ServerOptions` 仅出现在 `crates/cua-kiki-bridge/tests/ipc_mode.rs`，由 A4 的 tests 豁免覆盖，且 `check_architecture.py` 全量通过）。
- 禁止 crate 逐项检查见 6.2 `cargo tree` 行；桥依赖集合只有 `base64/cua-contract/deskdive/image/rmp-serde/serde/serde_json/thiserror/tokio/tracing/tracing-subscriber/uuid`。

## 7. 未验证项与已知边界

1. `rmcp_adapter.rs` 未在本仓真实 `feature = "rmcp"` 下编译/运行（根 `Cargo.toml` 属 WU-0.1）；目前只完成对 crates.io `rmcp 3.5.1` 源码的探针编译 + clippy 校验，接线后需补真实 feature 构建与 stdio 握手实测。
2. Unix 路径（`ipc_client.rs` 的 `UnixStream::connect`、`tests/ipc_mode.rs` 的 `UnixListener` mock）仅完成源码落地与静态类型检查，本机 Windows 未编译运行 Unix 分支；Windows Named Pipe 路径已实跑（含 `ERROR_PIPE_BUSY` 重试语义与 mock listener 的多连接实例轮换）。
3. IPC 模式受 §3.2 契约缺口限制：`observe` 无载荷变体导致 `capture/listMonitors/getCursorPos` 以及依赖 bounds 的坐标动作在默认 IPC 模式下返回结构化 Unsupported；`status`/lease/`setCoexistence`/`stop`/`pause`/`resume`/`keyChord`/`typeText` 等无观察依赖路径可用。Embedded 模式全链路已实测。
4. Kiki 驱动参考 `integrations/kiki-cua/lib/win32-bridge.mjs` 的 `ready`/方法名/返回形状按源码对齐；`integrations/kiki-cua/` 未改动，后续接线由对应负责人把驱动指向 `cua-kiki-bridge` 可执行文件。
5. 真实桌面（`Win32Desktop`）上的 Embedded 端到端未在本机跑（`EmbeddedBackend::start_local` 已编译、mock/E2E 使用 `FakeDesktop`）；真实输入注入依赖 WU-1.1 Win32 驱动落地，属跨包集成验收。
6. 本工作未提交 git commit；`crates/cua-kiki-bridge/`、`src/mcp/`、`src/mcp.rs`、`tests/wu-1.2/mcp_queue_stop.rs`、`evidence/wu-1.2/w3_root_cargo_notes.md` 为新增/修改内容，父级合并时需一并纳入；`crates/cua-kiki-bridge/Cargo.lock` 与 `target/` 已被该 crate 的 `.gitignore` 忽略，无需提交。
