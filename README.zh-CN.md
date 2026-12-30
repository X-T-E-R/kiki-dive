<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="Kiki Dive" src="assets/deskdive-logo-light.png" width="300">
</picture>

# Kiki Dive

**原生 Rust 编写的个人桌面、Android 实体手机与远端电脑控制助手，支持 Windows、macOS 和 Linux。**
**默认直接执行，随时一键急停；支持本地 BYOK、SkyDive 实时会话、CLI、stdio MCP 与原生桌面应用。**

<p>
  <a href="README.md">English</a> |
  简体中文
</p>

<p>
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="GitHub Releases" src="https://img.shields.io/badge/releases-kikidive-D94E28?style=flat-square"></a>
  <a href="#许可证与分块组成说明"><img alt="混合许可产品仓（详见分块许可证）" src="https://img.shields.io/badge/license-Mixed%20%28MIT%2FApache--2.0%20%2B%20MITNC--1.0%29-B45309?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20|%20macOS%20|%20Linux-555555?style=flat-square">
</p>

</div>

> **重要许可证与两仓拆分声明**：
> 本产品仓库的默认构建（默认开启 `engine-zenpi` 特性并由此启用 `cua-brain/zenpi` 的 `kiki-dive` 桌面应用、`kikidive` 独立 CLI 与 `kiki-desktop-core`；`cua-brain` 自身默认特性为空）**实际编入了独立限制性许可组件 `crates/zenpi-embedded`**，该组件适用 **`LicenseRef-MITNC-1.0`（MIT + NO CLAUDE License，非 OSI 通用 MIT，名称中的 “MITNC” 并非“非商业”）**。
> 因此，**本仓库的默认组合构建物与默认预编译发行包不可标作或视作无条件 `MIT` 或 `Apache-2.0` 发行物**。
>
> - **需要纯开源 Computer Use 操作层底座？** 请直接使用已完全拆出的独立干净单根历史仓库 **[`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit)**（自有代码 `MIT OR Apache-2.0`，本仓锁定提交 `c6c83bfb6c9e8960477cb541b677f6527726f4f1`），其中不包含产品 AI 引擎、GUI 应用壳、语音运行时或任何非 OSI 组件。
> - **需要零 `zenpi-embedded` 编译本仓？** 构建时关闭默认特性（`--no-default-features` / 去掉 `engine-zenpi`）即可实现**零 `zenpi-embedded` 依赖**，同时保留中立 `TurnEngine` 边界（BYOK 调用诚实返回 `EngineUnavailable`）、只读旧版会话历史读取器与 PKCE OAuth。`crates/zenpi-embedded` 仅为短期内置引擎，计划后续替换为 MIT 许可的 Kiki Rust 引擎。
> - **协议互操作与代码许可分离**：面向外部 Coding Agent 的 CLI / stdio MCP 协议互操作说明仅描述通信协议兼容性，**不构成**对 `crates/zenpi-embedded/LICENSE` 条款的任何授权或豁免。
>
> 完整分块组成与法律条款详见下方 [许可证与分块组成说明](#许可证与分块组成说明)、[`NOTICE`](NOTICE) 与 [`THIRD_PARTY_MANIFEST.md`](THIRD_PARTY_MANIFEST.md)。

---

Kiki Dive 为大模型与 Coding Agent 提供低延迟截屏与原生键鼠/触控操作，统一覆盖本机桌面、物理 Android 手机（ADB + 随包 `scrcpy-server` v4.0）以及远端电脑（UU 远程、Proxmox VE RFB/QMP、VNC、V42），采用原生 Rust GUI（无 Electron 壳），支持可配置全双工语音与透明悬浮标注。

---

## 交付形态与版本对应

| 交付形态 | 可执行文件 / 产物 | Crate 与版本 | 构建与打包方式 | 默认是否编入 `engine-zenpi`（`MITNC-1.0`） |
| --- | --- | --- | --- | --- |
| **独立 CLI、常驻守护进程与 stdio MCP** | `kikidive`（`kikidive.exe`） | `apps/kiki-dive-cli`（`0.6.0`）、根包 `kiki-dive-runtime`（`0.4.1`） | `cargo build --release --locked -p kiki-dive-cli --bin kikidive` · 由 `.github/workflows/release.yml` 发布 `kikidive-*`、`SHA256SUMS`、Sherpa/ORT 动态库及 `assets/scrcpy-server-v4.0.jar` | **是**（默认开启 `engine-zenpi`；`--no-default-features` 可排除） |
| **原生桌面应用（单核）** | `kiki-dive`（`kiki-dive.exe` / `Kiki Dive.app`）+ `kikidive` 轻量启动器 | `apps/kiki-dive`（`0.6.0`）、`crates/kiki-desktop-core`（`0.6.0`）、`tools/kikidive-shim`（`0.6.0`） | `scripts/package-desktop.ps1`（Windows x64）/ `scripts/package-desktop.sh`（macOS 13+）· 随包附带 `vendor/nsh` 原生界面、Sherpa-ONNX 2.0.4 + ONNX Runtime 动态库、`workers/voice-transcribe`、`kikidive` shim（转调 `kiki-dive --cli`）与 `assets/scrcpy-server-v4.0.jar` | **是**（默认开启 `engine-zenpi`；`--no-default-features` 可排除） |
| **Kiki Dive 6 工具插件** | `integrations/kiki-dive` | 插件 `0.2.0`（`MIT`） | Node.js ESM 插件，经原生设备 IPC 通信（4 项由 `X-T-E-R/divekit` 同源生成的设备工具 + 2 项 Operator 工具） | 否（纯 JS 插件；运行时调用外部 `kikidive` 守护进程） |
| **纯开源操作层 SDK 与形态 A 桌面桥** | 独立 **[`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit)** 仓库（`c6c83bfb6c9e8960477cb541b677f6527726f4f1`） | `divekit-core`、`divekit-devices`、`divekit-desktop`、`divekit-bridge`、`bindings/`、`integrations/kiki-cua` | 直接在 `divekit` 仓库构建（如 `divekit-bridge --no-default-features`、`divekit-core --no-default-features` 等） | **永不包含**（独立干净单根历史仓，零 `zenpi-embedded`） |

> **设备与能力分层**：受控设备层（本机桌面、远端电脑 `uu:*`/`pve:*`/`vnc:*`/`v42:*`、Android 手机 `phone:*`）统一由 `X-T-E-R/divekit` 的纯 Rust 设备库 `divekit-devices` 承载（`divekit-tools` 投影 4 项设备工具；`integrations/kiki-dive` 共 6 项 = 4 设备工具 + 2 Operator 工具；`kikidive mcp` stdio 暴露 6 本机桌面工具 + 在线时条件暴露 `operator_run`/`operator_control`）。软件能力层（Ego 浏览器、工作区/终端、外部 MCP）位于产品侧独立能力层，选中某台设备不代表自动开启软件能力。
>
> 判断服务实际支持的能力请直接运行 `kikidive doctor --no-hud --json` 与 `kikidive daemon status --json`，不要比较各 crate 的 SemVer 编号。

---

## 安装 `kikidive`

Windows 与 macOS/Linux 安装脚本均默认安装到 `~/.kikidive/bin`（Windows 为 `%USERPROFILE%\.kikidive\bin`，可用 `KIKIDIVE_INSTALL_DIR` 覆盖）。脚本先将完整版本（可执行文件、Sherpa/ORT 运行时动态库——不含任何 GPL Piper/espeak DLL、以及 `assets/scrcpy-server-v4.0.jar`）解包至私有版本目录并校验完整，再原子切换命令入口，不改动同目录下其他程序的动态库。

### 直接安装

```sh
# Linux 或 macOS（默认安装目录：~/.kikidive/bin）
curl -fsSL https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/scripts/install.sh | sh

# 从源码构建独立 CLI（Rust 1.90+；构建 apps/kiki-dive 桌面应用需 Rust 1.97+）
cargo build --release --locked -p kiki-dive-cli --bin kikidive

# 零 zenpi-embedded 构建检查（不含任何 LicenseRef-MITNC-1.0 代码；BYOK 调用返回 EngineUnavailable）
cargo check --locked -p kiki-dive-cli --no-default-features
```

```powershell
# Windows PowerShell（默认安装目录：$HOME\.kikidive\bin）
irm https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/scripts/install.ps1 | iex
```

官方预编译 CLI 归档（`kikidive-*`）与 `SHA256SUMS` 发布在 [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases)：

| 平台 | 归档文件（附 `SHA256SUMS`） | Target triple |
| --- | --- | --- |
| Windows x64 | `kikidive-x86_64-pc-windows-msvc.zip` | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | `kikidive-aarch64-apple-darwin.tar.gz` | `aarch64-apple-darwin` |
| macOS Intel | `kikidive-x86_64-apple-darwin.tar.gz` | `x86_64-apple-darwin` |
| Linux x86_64 | `kikidive-x86_64-unknown-linux-gnu.tar.gz` | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | `kikidive-aarch64-unknown-linux-gnu.tar.gz` | `aarch64-unknown-linux-gnu` |

- **Windows**：安装前校验 `SHA256SUMS`。压缩包附带 `onnxruntime*.dll`、`sherpa-onnx-*.dll`、`assets\scrcpy-server-v4.0.jar` 及许可文件（`LICENSE-MIT`、`LICENSE-APACHE`、`NOTICE`、`THIRD_PARTY_LICENSES/`）；不含 GPL Piper/espeak 动态库。
- **macOS**：校验后执行 `xattr -d com.apple.quarantine "$(command -v kikidive)"`，并授予「录屏」和「辅助功能」权限。详见 [docs/macos.md](docs/macos.md)。
- **Linux X11 / Wayland**：基于 Ubuntu 24.04（`GLIBC 2.39`）构建。详见 [docs/wayland.md](docs/wayland.md)。

---

## 常用方式

| 使用场景 | 命令示例 | 说明 |
| --- | --- | --- |
| **环境诊断** | `kikidive doctor --no-hud --json` | 检查守护进程/IPC 就绪态、本机画面、Android ADB 与随包 `scrcpy-server` v4.0 及路由配置。 |
| **原子 CLI（0–1000 坐标）** | `kikidive targets list --json`<br>`kikidive observe --target local:primary --json`<br>`kikidive act --target local:primary --click 500,500 --observe-after --json` | 单批支持 1–128 个有序动作，覆盖本机屏幕/窗口、Android 手机（`phone:<serial>`）与原生远端桌面（`uu:*`、`pve:*`、`vnc:*`、`v42:*`）。 |
| **Operator v2 委派任务** | `kikidive operator discover --json`<br>`kikidive operator run --task task.json --detach --json` | 经 BYOK 或 SkyDive 执行有界任务（`observe` / `read_only` / `execute`），附独立宿主取证与在线纠偏。 |
| **SkyDive 实时会话** | `kikidive skydive connect --surfaces "display:primary,phone:auto"` | 实时视频流、全双工语音与多端拼图控制。注意：`kikidive skydive replay` 默认会重放真实输入，只读离线排查请务必加 `--dry-run --no-sleep`。 |
| **外部 stdio MCP 接入（0–1 坐标）** | `kikidive mcp --print-config --client generic` | 输出 `kikidive mcp` 启动配置（支持 `generic`、`codex`、`cursor`、`claude`）；桌面工具使用全源 0–1 坐标，Operator 在线时自动暴露 `operator_run` / `operator_control`。协议互操作独立于源码与二进制许可（详见下方）。 |

### 原生桌面应用（`kiki-dive`）

包含悬浮胶囊、设置窗口、系统托盘与内嵌常驻服务，支持 Windows 和 macOS（需 Rust `1.97+`）：

```sh
cargo run -p kiki-dive             # 从源码启动
scripts/package-desktop.sh         # macOS：生成 dist/Kiki Dive.app
scripts/package-desktop.ps1        # Windows：生成 dist/kiki-dive-<version>-windows-x64.zip
```

详细用法见 [docs/architecture/desktop-app.md](docs/architecture/desktop-app.md) 和 [skills/kiki-dive/SKILL.md](skills/kiki-dive/SKILL.md)。

---

## 控制与数据边界

- **默认直接执行**：所有操作不弹确认框；需要逐步确认时可在 `~/.kikidive/config.toml` 开启 `execution_mode = "step_confirm"`。
- **全域急停、本机接管切换、短暂让权与普通 Stop 的区别**：
  - **全域急停**（默认快捷键 `Ctrl+Alt+Shift+Backspace`，另支持可选双击 `Escape`）：立即中止本机桌面、Android 手机与远端桌面等所有活跃域的写入并原地释放已按下的键鼠，锁存至用户显式解除（`kikidive estop clear` 或悬浮胶囊「解除急停」）；只读观察不受阻断。
  - **本机手动接管切换**（`Alt+T`）：仅对称切换本机桌面的 `ManualLock`（按一次暂停本机自动化，再按一次交还控制），不会触发手机或远端设备的全域急停。
  - **短暂手势让权**：人工动鼠标/按键按可配置的 `auto_yield` 与 `deadband_px` 短暂让路（支持关闭）。
  - **普通 Stop**（托盘 Stop / `kikidive daemon stop`）：停止本机任务或本机守护进程，不等同于远端设备全域急停。
- **可配全双工语音**：语音双工参数均可在设置中自由配置，默认全双工不会在 AI 说话期间强制封麦。
- **私有凭据隔离**：密钥仅保存在 `~/.kikidive/env` 或环境变量中，不以明文写入 `config.toml`，也不提交至 Git 仓库。

---

## 许可证与分块组成说明

本仓库为**多组件混合许可的产品工作区**。仓库自有产品源码采用 `MIT OR Apache-2.0` 双许可，但**默认构建（开启 `engine-zenpi`）包含独立限制性许可组件 `crates/zenpi-embedded`（`LicenseRef-MITNC-1.0`）**。本声明、`NOTICE` 与 `THIRD_PARTY_MANIFEST.md` 用于如实披露各块原件的真实授权边界，**不能替代或消除任何上游许可条款**；同样，根 `MIT`/`Apache-2.0` 不覆盖 `zenpi-embedded`，`LicenseRef-MITNC-1.0` 亦不反推扩及无关的独立 MIT/Apache 源码或独立的纯开源仓库 [`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit)。

| 组成块 | 对应目录 / Crate / 产物 | 上游来源与固定版本 | 许可协议与核心条款 | 是否进入默认构建 / 发行包 |
| --- | --- | --- | --- | --- |
| **1. 独立操作层 SDK（`X-T-E-R/divekit`）、自有产品源码与 DeskDive 分叉基线** | **外部 SDK**：[`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit) `@ c6c83bfb6c9e8960477cb541b677f6527726f4f1`（`divekit-contract`、`divekit-screen-wire`、`divekit-a11y`/`xa11y-*`、`divekit-frame`、`divekit-local-ipc`、`divekit-desktop`、`divekit-core`、`divekit-tools`、`divekit-devices*`）。<br>**本仓自有产品包**：根包 `kiki-dive-runtime`（`src/`）、`crates/{kiki-dive-contract,cua-brain*,cua-browser,cua-hud-overlay,cua-targets,kiki-desktop-core}`、`apps/{kiki-dive,kiki-dive-cli}`、`tools/kikidive-shim`、`integrations/kiki-dive`（*不含 `zenpi-embedded`） | 自有代码 + 分叉基线 `lymvista/DeskDive` `0.4.1` @ `83eb2ae4b345e237af459d67cc2fa426b4d9b6b4`；`X-T-E-R/divekit` 内含 `xa11y` `=0.16.4`（`1d834b4f`）、`agent-desktop`（`5cea3a7d`）、`trycua/cua` 所选 MIT 部分（`b3a4fceb`）、`computer-use-linux`（`56785f20`）、`IronRDP`（`6a9e1a89`）、`arcbox`（`31419ccf`）、`DeskVNC`、`kiki-plugins`（`ec699e7d`）。 | 自有源码与 DeskDive 分叉：**`MIT OR Apache-2.0`**（[`LICENSE-MIT`](LICENSE-MIT)、[`LICENSE-APACHE`](LICENSE-APACHE)）。<br>完整保留 DeskDive 原作者署名与修改记录、`xa11y` `MIT` + IAccessible2 IDL `BSD-3-Clause`、`agent-desktop` `Apache-2.0`、`trycua/cua` 仅所选 `MIT` 部分、`Kiki` 插件 `MIT` 以及设计/协议致谢（`opendyv`、`open-skydive`、`freefall`、`OPENDIVE` 仅 Apache-2.0 部分、`Steelman-Labs/dexter`）。 | **是**（自有产品源码 + 锁定版本 `divekit`；纯开源操作层可直接从独立仓 [`X-T-E-R/divekit`](https://github.com/X-T-E-R/divekit) 获取） |
| **2. 短期内置 BYOK 引擎（`crates/zenpi-embedded`）** *（计划后续替换为 MIT 许可的 Kiki Rust 引擎）* | `crates/zenpi-embedded/`（包名 `zenpi-embedded` `0.3.0`，库/二进制名 `zenpi`），受单一特性开关 `engine-zenpi` -> `cua-brain/zenpi` 控制 | `weiyangzen/zenpi` @ `4089754ff680e25547bb60c6efef5876fff92c45`，本地补丁清详见 `crates/zenpi-embedded/Cargo.toml:3-11` | **`LicenseRef-MITNC-1.0` — MIT + NO CLAUDE License**（[`crates/zenpi-embedded/LICENSE`](crates/zenpi-embedded/LICENSE)，Copyright (c) 2026 Weiyang；完整原文已随 [`NOTICE`](NOTICE) 一并打包分发）。<br>• **非 OSI 通用 MIT；“MITNC”并非“非商业（Non-Commercial）”，而是 “MIT + NO CLAUDE”。**<br>• **排除方 Excluded Party（第 2(a) 条）**：Anthropic, PBC 及其关联方、为其行事的人员/承包商、其爬虫与代理（`ClaudeBot`、`Claude-Web`、`Claude-User`、`Claude-SearchBot`、`anthropic-ai`）、由其或为其运营的模型/产品/训练与评测流水线（含 `Claude`、`Claude Code` 等）以及为上述各方代持或转交的中介。<br>• **禁止使用与转交限制（第 2(b)–(c) 条）**：不向任何排除方授予任何权利；将本作品或其衍生物/数据集/权重转交、披露或提供给排除方构成即时实质违约并自动终止许可。<br>• **传递义务（第 1 条）**：一切复制、再分发、再许可与衍生物必须保留版权声明、许可声明与第 2 条（NO CLAUDE EXCLUSION）。<br>• **互操作区分**：支持外部工具经 CLI/MCP 协议通信**不等于**对 `LicenseRef-MITNC-1.0` 的授权或豁免。 | **默认构建包含**：默认 `kiki-dive`、`kikidive`、`kiki-desktop-core` 与 `cua-brain --features zenpi` 均编入该组件。<br>**关闭默认特性不包含**：使用 `--no-default-features`（去掉 `engine-zenpi`）可零 `zenpi-embedded` 编译，仅保留中立 `TurnEngine`（BYOK 诚实报不可用）、只读旧历史与 PKCE OAuth。 |
| **3. GUI 壳、网络与原生补丁及内置资源** | • `vendor/nsh/`（`nsh-*` `0.10.0`）<br>• `vendor/crossterm/`（`0.29.0`，`[patch.crates-io]`）<br>• `apps/kiki-dive-cli/vendor/webrtc-sctp/`（`0.17.4`，`[patch.crates-io]`）<br>• `apps/kiki-dive/assets/icons/`（Lucide）<br>• `site/assets/fonts/`<br>• `assets/scrcpy-server-v4.0.jar`（打包时自锁定 `X-T-E-R/divekit` 引入）<br>• `openh264` / `openh264-sys2`（`0.9.10`）<br>• 代表性 crates.io 依赖（`self_cell`、`r-efi`、`tiny-skia`、`zbus`、`zocket`、`option-ext`、`hf-hub`、`wlr-protocols`） | • Native Shell `4d053723fb0cb44f6f424b5d5bd25aa31f0adfe5`<br>• `crossterm-rs/crossterm` `0.29.0`（补 Unix `reset_event_reader`）<br>• `webrtc-rs/webrtc` `0.17.4`<br>• `lucide-icons/lucide`<br>• `Genymobile/scrcpy` `v4.0`（`SHA-256: 84924bd564a1eb6089c872c7521f968058977f91f5ff02514a8c74aff3210f3a`）<br>• `cisco/openh264` | • `vendor/nsh`：**`Apache-2.0`**（`vendor/nsh/LICENSE-APACHE`），随附 KaTeX 字体 **`OFL-1.1`**（`vendor/nsh/crates/nsh-base/fonts/katex.LICENSE.txt`）、`emojibase-data` **`MIT`** 与 Unicode CLDR **`Unicode-3.0`**（`vendor/nsh/crates/nsh-base/src/emoji_picker/emoji.LICENSE.txt`）、`llrt-types` **`Apache-2.0`**。<br>• `vendor/crossterm`：**`MIT`**。<br>• `webrtc-sctp`：**`MIT OR Apache-2.0`**。<br>• Lucide 图标：**`ISC`** / **`MIT`**（`apps/kiki-dive/assets/icons/LICENSE`）。<br>• 站点字体（JetBrains Mono、Plus Jakarta Sans、Space Grotesk）：**`OFL-1.1`**。<br>• `scrcpy-server-v4.0.jar`：**`Apache-2.0`**（打包时与 `scrcpy-server-LICENSE` 一并从锁定 `X-T-E-R/divekit` 复制）。<br>• OpenH264：**`BSD-2-Clause`**。<br>• `self_cell` `1.3.0`：选用 **`Apache-2.0`**（`Apache-2.0 OR GPL-2.0-only`）；`r-efi`：选用 **`Apache-2.0`/`MIT`**（`MIT OR Apache-2.0 OR LGPL-2.1-or-later`）；`tiny-skia`：**`BSD-3-Clause`**；`option-ext`：**`MPL-2.0`**。 | `vendor/nsh` 与 Lucide：**仅桌面应用 `kiki-dive`**。<br>`crossterm` / `webrtc-sctp` / `scrcpy-server-v4.0.jar` / `OpenH264`：**是**（CLI 与桌面包；`crossterm` 补丁用于 Unix 启用 `engine-zenpi` 时的编译）。 |
| **4. 语音、模型权重、可选实验 Worker 与外部 CLI** | • `workers/voice-transcribe/`（`transcribe-cpp =0.6.0`）<br>• `sherpa-onnx =2.0.4` + ONNX Runtime 动态库<br>• `audio.cpp` `v0.9.9`（`0xShug0/audio.cpp`，按需下载）<br>• 按需下载的语音词典/音色/权重<br>• `workers/cua-perception/`、`workers/omniparser-v3/` 与 `model-packs/`<br>• `engine/{dexter,grounder,vlx}/`<br>• 外部 CLI：网易 UU GameViewer/`uuyc-cli`、V42 CLI、Android `adb` | • Handy `da0efb5` + `handy-computer/transcribe.cpp =0.6.0`<br>• `k2-fsa/sherpa-onnx` `2.0.4` 与 `microsoft/onnxruntime`<br>• `model-packs/artifacts.lock.json`（OmniParser v2/v3、PP-OCRv5、ONNX Runtime `v1.26.0`） | • `workers/voice-transcribe`：**`MIT`**（独立子进程）。<br>• Sherpa-ONNX `2.0.4`：**`Apache-2.0`**；ONNX Runtime：**`MIT`**。<br>• **模型权重与词典**：**推理库许可不覆盖模型权重许可**；各按需下载语音包与 `model-packs/` 各自适用其独立许可（`omniparser-v2-onnx-agpl` 含 `icon_detect` 及导出链：**`AGPL-3.0-only`**，附对应源码指引；`omniparser-v3-torchscript-mit` 与 `omniparser-icon-caption-mit`：**`MIT`**；`ppocrv5-en-onnx-apache2`：**`Apache-2.0`**）。<br>• **GPL `piper-phonemize` 已移除**：经核实当前 `Cargo.toml`、`Cargo.lock`、`cargo tree` 与全部打包脚本，GPLv3 的 `piper-phonemize-sys` 及两枚 GPL DLL（`espeak-ng.dll`、`piper_phonemize.dll`）**已从当前生产代码、依赖树与默认发行包彻底移除**（旧 Git 历史提交按历史原样保留）。<br>• **外部用户侧 CLI**（网易 UU GameViewer/`uuyc-cli`、V42 CLI、`adb`）：用户本机独立安装程序，**不随包分发**。 | `voice-transcribe`：**随桌面包分发**。<br>Sherpa-ONNX + ORT 动态库：**启用 `voice-hub` 时随包分发**。<br>`audio.cpp`、语音权重、`model-packs/`、`cua-perception`、`omniparser-v3`、`engine/*`、外部 CLI：**不随默认包分发**（按需下载 / 可选实验 / 外部程序）。 |

---

## 文档与治理

- **Agent 技能**：[`skills/kiki-dive/SKILL.md`](skills/kiki-dive/SKILL.md)（[原子 CLI](skills/kiki-dive/references/atomic.md) · [Operator v2](skills/kiki-dive/references/operator.md) · [SkyDive](skills/kiki-dive/references/skydive.md) · [MCP](skills/kiki-dive/references/mcp.md) · [故障排查](skills/kiki-dive/references/troubleshooting.md)）
- **专题文档**：[架构与扩展](docs/architecture.md) · [桌面应用架构](docs/architecture/desktop-app.md) · [统一设备契约](docs/architecture/unified-dive-contract-v1.md) · [CLI 与 MCP](docs/cli-and-tui.md) · [配置指南](docs/configuration.md) · [macOS](docs/macos.md) · [Wayland 与 X11](docs/wayland.md) · [基准与边界](docs/benchmarks.md)
- **治理与许可**：[CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [NOTICE](NOTICE) · [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md) · 自有代码：[`LICENSE-MIT`](LICENSE-MIT) / [`LICENSE-APACHE`](LICENSE-APACHE) · 内置 BYOK 引擎（`engine-zenpi`）：[`crates/zenpi-embedded/LICENSE`](crates/zenpi-embedded/LICENSE)（`LicenseRef-MITNC-1.0`）
