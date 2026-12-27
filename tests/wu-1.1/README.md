# WU-1.1 Windows 判别实验（可复现命令）

WU-1.1 的 Windows 真实宿主判别实验。4 个实验各自启动独立的原生 Win32 接收器夹具进程，通过生产路径（`deskdive` / `cua-a11y`）驱动，并独立回读夹具状态文件、JSONL 消息日志、抓帧与 Win32 状态。

## 前置条件

- Windows 10/11 交互式桌面会话，DWM 合成可用。锁屏、Session 0 或无交互桌面时 WGC / 前台操作不可用，实验会记 `gap` 或断言失败。
- 必须在交互桌面上**串行**执行：实验 3、4 会真实移动鼠标并切换前台窗口，执行期间不要并行其它抢占焦点或指针的任务。
- Rust stable（edition 2024）；首次构建需要可用的 crates 缓存或网络。
- `tools/cua-testkit` 是独立 workspace（`[workspace] members = ["."]`），未加入根 `Cargo.toml` 的 members；根 workspace 归属 WU-0.1，合流接线记录见 `evidence/wu-1.1/root_cargo_wiring.md`。
- 编译 `cua-testkit` 依赖根 crate 公开 `deskdive::desktop::win32::{actions,capture}`，即 `src/desktop/mod.rs` 的 `mod win32` 需为 `pub`（归属 WU-0.1）。若仍是 `pub(crate) mod win32;`，构建会报 `E0603: module win32 is private`。

## 1. 纯逻辑单测（不需要桌面，不弹窗、不动鼠标）

```powershell
cd tools/cua-testkit
cargo test --lib
```

覆盖：E2E 契约序列化与报告结构（`src/e2e.rs`）、夹具线协议（`src/protocol.rs`）、接收器日志解析与拖动反拉红/绿判例（`src/log_parse.rs`）、UIA 桥接与控件识别纯逻辑（`src/bridge.rs`）。

## 2. 构建夹具与执行器

```powershell
cd tools/cua-testkit
cargo build --bins
```

产物位于本包 `target\debug\`：

- `cua-win32-fixture.exe`：三种真实 Win32 接收器模式 `foreground-a` / `background-form-b` / `canvas-b`
- `cua-wu11-harness.exe`：实验执行器

## 3. 真机运行

全部实验（一次串行跑完）：

```powershell
cd tools/cua-testkit
cargo run --bin cua-wu11-harness -- --evidence-dir ../../tests/wu-1.1/evidence --exp all
```

单个实验（`--exp` 取 `1` / `2` / `3` / `4` / `all`，默认 `all`）：

```powershell
cargo run --bin cua-wu11-harness -- --evidence-dir ../../tests/wu-1.1/evidence --exp 1
cargo run --bin cua-wu11-harness -- --evidence-dir ../../tests/wu-1.1/evidence --exp 2
cargo run --bin cua-wu11-harness -- --evidence-dir ../../tests/wu-1.1/evidence --exp 3
cargo run --bin cua-wu11-harness -- --evidence-dir ../../tests/wu-1.1/evidence --exp 4
```

或直接运行已构建二进制：

```powershell
.\target\debug\cua-wu11-harness.exe --evidence-dir ..\..\tests\wu-1.1\evidence --exp all
```

夹具可执行文件查找顺序：环境变量 `CUA_WU11_FIXTURE_BIN` → 执行器同目录的 `cua-win32-fixture.exe` → `tools/cua-testkit/target/{debug,release}` → 仓库根 `target/{debug,release}`。若把两个 exe 移到其它目录，需显式设置：

```powershell
$env:CUA_WU11_FIXTURE_BIN = "C:\path\to\cua-win32-fixture.exe"
```

## 退出码与产物

| 退出码 | 含义 |
|---|---|
| `0` | 所跑实验全部 `pass` |
| `1` | 至少一个实验 `fail`（断言失败、夹具启动失败、前台获取失败等） |
| `2` | 至少一个 `gap`（无交互式桌面 / UIA 不可用）或命令行、落盘错误 |

`--evidence-dir` 下的产物：

- `expN_report.json`：每个实验的脱敏报告，字段 `case_id / host_os / started_utc / status / inputs / independent_readback / assertions / artifacts`
- `wu11_summary.json`：本次运行汇总（`overall_status` 与各实验断言计数）
- `exp1/foreground_a_state.json`、`exp1/form_b_save.json`、`exp1/winio_form_b_capture.png`
- `exp2/form_b_rebuild_state.json`
- `exp3/foreground_a_state.json`、`exp3/canvas_events.jsonl`
- `exp4/canvas_events.jsonl`

报告只含夹具几何、协议载荷与断言结果；不写入用户主目录路径、凭据或剪贴板内容（只记录 `GetClipboardSequenceNumber` 计数器）。执行器在离开每个实验时结束对应夹具子进程。

## 四组实验的判别内容

1. `wu11-exp1-background-directed-save-foreground-intact`：前台窗口 A 处于前台并持有 EDIT 选区 `[5,25]`；后台 Form B 启动不抢焦点；`BackgroundStrict` 下通过 `Win32.EM_REPLACESEL` 写入载荷并以 `InvokePattern.Invoke` 触发 `Save Form`，独立读回 B 的保存文件；A 的选区、文本、`kill_focus_count`、前台句柄、指针位置、剪贴板序号均保持不变；经 `capture_window_with_extensions` 加 WGC/DXGI 扩展抓取 B 窗口帧并落盘 PNG（非黑像素占比 > 0.5）。
2. `wu11-exp2-saved-ref-replacement-approval-invalidated`：捕获 Form B EDIT 的 `SavedRef`（retained identity + 唯一 capture proof + 旧审批 token）；首次解析落 `Original` 且审批连续性通过；销毁并重建 EDIT 后再次解析落 `Replacement`、identity 变化且指向新 HWND；`enforce_approval_continuity` 返回 `ApprovalInvalidatedOnReplacement`。
3. `wu11-exp3-treeless-canvas-strict-vs-foreground-click`：无 UIA 子树的 Canvas 在 `BackgroundStrict` 下点击返回 `PolicyDenied`，接收器日志零鼠标消息，指针、前台、剪贴板不变；切到前台后经 UIA 与 Win32 双源命中一致性放行 `SharedForeground.Click`，接收器日志出现成对 `WM_LBUTTONDOWN`/`WM_LBUTTONUP`，落在预期屏幕点 ±3px、按下到抬起 ≤4px。
4. `wu11-exp4-drag-cancel-stops-in-place`：经 `Win32Desktop` 的 `Primitive::Drag` + `CancellationToken` 发起真实拖拽；接收器日志出现 `WM_LBUTTONDOWN` 且至少 2 条 `WM_MOUSEMOVE` 后取消；断言收到 `DesktopError::Cancelled`、`WM_LBUTTONUP` 停在最后一次移动位置（±4px）且离起点 ≥15px（无回拉）、松键后左键未保持按下。
