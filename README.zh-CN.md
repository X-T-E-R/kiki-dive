<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="assets/deskdive-logo-light.png" width="300">
</picture>

# DeskDive

**原生 Rust 编写的开源跨平台桌面控制工具，支持 Linux、macOS 和 Windows。**
**单个 10–14 MB 可执行文件，支持接入任意模型，操作直接执行，随时一键急停。**

<sub>从 v0.3 升级请参考 <a href="https://github.com/lymvista/DeskDive/discussions">Discussions 中的 v0.4.0 升级与架构说明</a>。</sub>

<p>
  <a href="README.md">English</a> |
  简体中文 |
  <a href="docs/i18n/README.ja.md">日本語</a> |
  <a href="docs/i18n/README.ko.md">한국어</a> |
  <a href="docs/i18n/README.es.md">Español</a> |
  <a href="docs/i18n/README.pt-BR.md">Português</a> |
  <a href="docs/i18n/README.ru.md">Русский</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.4.1"><img alt="Release v0.4.1" src="https://img.shields.io/badge/release-v0.4.1-D94E28?style=flat-square"></a>
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="skills/kiki-dive/SKILL.md"><img alt="支持 Claude Code、Codex、OpenCode、Cursor" src="https://img.shields.io/badge/works%20with-Claude%20Code%20|%20Codex%20|%20OpenCode%20|%20Cursor-111214?style=flat-square"></a>
</p>

<img alt="DeskDive 驱动 Google Chrome 与 Excalidraw 的实机录制，包含点击演示、可选的逐步确认与急停" src="assets/deskdive-demo.gif" width="880">

<sub>X11 实机演示（Google Chrome + Excalidraw）：悬浮窗自动避开屏幕抓帧，开启逐步确认时停在 `Confirm action?` 卡片，`Stop` 响应 `10.74 ms`，`Cancel` 响应 `15.89 ms`。</sub>

</div>

DeskDive 为任意大模型或现有 Coding Agent 提供低延迟截屏、键鼠控制和透明悬浮标注功能，无 Electron 依赖，默认纯 CPU 运行。所有操作默认直接执行，不弹确认；急停快捷键随时停下一切。动键鼠自动暂停、逐步确认都是可选设置。

---

## 安装

### 通过 Coding Agent 安装并接入

将下面这段指令发给 Claude Code、Codex、OpenCode 或 Cursor（也可先执行 `npx skills add X-T-E-R/kiki-dive` 安装技能）：

```text
Read https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/skills/kiki-dive/SKILL.md and set up Kiki Dive for me. Install the binary, run `kikidive doctor --no-hud --json`, and register its stdio MCP config with `kikidive mcp --print-config --client <claude|codex|cursor|generic>` (or start a SkyDive session with `kikidive skydive connect`) without changing existing providers or environment variables.
```

### 直接安装

```sh
# Linux 或 macOS（Linux 发行包已包含 Wayland 支持）
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh

# 源码构建（Rust 1.89+；Linux 可加 --features wayland）
cargo install --locked --git https://github.com/lymvista/DeskDive
```

```powershell
# Windows（PowerShell）
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

官方预编译包与 `SHA256SUMS` 仅发布在 [GitHub Releases](https://github.com/lymvista/DeskDive/releases)，并通过 [lymvista.github.io/DeskDive](https://lymvista.github.io/DeskDive/zh/) 提供索引。第三方下载站及社区维护的软件源均与本项目无隶属关系，版本可能滞后；安装前请对照官方 `SHA256SUMS` 校验。

<details>
<summary>v0.4.1 预编译包下载与各平台首次运行说明</summary>

| 平台 | 压缩包（附 `SHA256SUMS`） | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**：二进制尚未做 Authenticode 签名。校验 [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/SHA256SUMS) 后，如出现 SmartScreen 提示，可点击「更多信息 -> 仍要运行」。
- **macOS**：校验后执行 `xattr -d com.apple.quarantine "$(command -v deskdive)"`，再授予「录屏」和「辅助功能」权限。详见 [docs/macos.md](docs/macos.md)。
- **Linux X11 / Wayland**：发行包已启用 `--features wayland`，构建基线为 `GLIBC 2.39`（Ubuntu 24.04）。KDE Plasma 用户需先执行一次 `deskdive register`。详见 [docs/wayland.md](docs/wayland.md)。

</details>

---

## 常用方式

| 使用方式 | 起始命令 | 功能说明 |
| --- | --- | --- |
| **独立运行** | `deskdive ui`<br>`deskdive run --text-only` | 首次三步配置向导、7 种界面语言（含俄语）、四视图终端控制台（实时、模型、记录、系统），支持可选本地录屏及语音/文本控制桌面。 |
| **接入 Coding Agent (MCP)** | `deskdive connect claude-code`<br><sub>也支持 `codex`、`opencode`、`cursor`</sub> | 注册 `deskdive mcp` 且不改动现有提供商配置，提供 6 个工具：`desktop_observe`、`desktop_act`、`overlay_annotate`、`session_status`、`session_resume`、`session_stop`。 |
| **CLI 与本地 ACP** | `deskdive doctor --json`<br>`deskdive uplink list` | 19 个支持 `--json` 的子命令（`provider`、`credential`、`daemon`、`session`、`record`、`memory`、`usage`、`history`），支持接入本机 `qwen`、`gemini`、`claude-agent-acp`、`codex-acp`、`qodercli`。 |

### 桌面应用 Kiki Dive

同一套引擎之上的设置窗口、悬浮助手和托盘图标，支持 Windows 与 macOS。目前从源码构建：

```sh
cargo run -p kiki-dive             # 直接启动
scripts/package-desktop.sh         # macOS：生成 dist/Kiki Dive.app
scripts/package-desktop.ps1        # Windows：生成可在干净电脑上运行的文件夹和 zip
```

结构说明见 [docs/architecture/desktop-app.md](docs/architecture/desktop-app.md)。

详细命令与示例见 [docs/cli-and-tui.md](docs/cli-and-tui.md) 和 [docs/configuration.md](docs/configuration.md)。未配置 API Key 时也可以直接运行 `deskdive doctor --json` 或 `deskdive self-check` 检查本机环境。

---

## 架构概览

![DeskDive v0.4 四层架构图](assets/deskdive-how-it-works.png)

DeskDive 分为四层：交互入口层（`ui`、`cli`、`mcp`、`uplink`、原生 HUD 与托盘）、单写常驻服务与本地安全门控、五角色推理路由（`Speech`、`Brain`、`Decide`、`Motor`、`Verify`，仅 `Brain` 必填，默认动作与校验无需 CUDA），以及统一的四平台桌面后端（`X11`、`Wayland`、`macOS`、`Windows`）。具体模块边界与扩展位置见 [docs/architecture.md](docs/architecture.md) 和 [v0.4.0 架构说明](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/zh-cn/)。

---

## 安全与数据边界

- **默认直接执行**：任何操作都不询问。需要逐步确认时设 `execution_mode = "step_confirm"`，每一步在本地卡片上点确认；这种模式下若无法显示卡片（例如 Wayland 指针后端无法确认输入来自物理设备），该步骤会被拒绝。
- **即时停止**：双击 `Escape` 或点击悬浮窗 `Stop` 立即结束当前会话，并释放已按下的键鼠。
- **可选的动键鼠暂停**：默认可以和你同时使用桌面。开启 `auto_yield` 后，鼠标移动超过死区或按下任意键会自动暂停。
- **悬浮窗抓帧排除**：截屏时排除 DeskDive 自身的悬浮窗口。

| 运行模式 | 离开本机的数据 | 发送去向 |
| --- | --- | --- |
| `doctor` / `self-check` / `bench` | 无（仅对已配置端点做连通探测） | 仅本机 |
| 本地 `Ollama` + Whisper + `direct` / `os` | 无 | `127.0.0.1` 或局域网地址 |
| 回合制 API（`DeepSeek`、OpenAI 兼容、Anthropic） | 不含 HUD 的截图与文本指令 | 配置的 API 地址 |
| 实时语音加屏幕（`Gemini 4 Live`、`Qwen Omni`） | 麦克风音频与周期性画面 | 配置的实时接口 |

---

## DeskDive 对比 OpenAI Skydive

![DeskDive v0.4 与 OpenAI Skydive 对比](assets/deskdive-benchmarks.png)

| 维度 | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| **开源协议** | `MIT OR Apache-2.0` | 闭源 |
| **模型支持** | 任意模型，五个角色可独立配置 | 仅限 OpenAI 模型 |
| **支持平台** | Linux（X11 和 Wayland）、macOS、Windows | macOS 与 Windows ChatGPT 桌面端（无 Linux） |
| **分发与成本** | 单个 ~10–14 MB 可执行文件；本地零费用或自带 Key | ChatGPT Pro（`$100–$500/月`）或 Business Premium（`$125/月`）；Plus / Business Standard 限时每周 1 小时试用到 2027 年 1 月 2 日 |
| **接入形态** | TUI（7 种语言）、19 个 CLI（`--json`）、MCP、本地 ACP | 消费级桌面界面 |

*对比信息核对截至 2026 年 12 月 20 日。*

---

## 四平台支持与实测

| 环境 | 二进制体积 | 实测数据 | 支持范围与说明 |
| --- | --- | --- | --- |
| **Linux X11** | `13.8 MiB` | `5.74 ms` 1080p 截屏、`10.74 ms` Stop 响应、`24.83 ms` Dexter 指针 | 完整支持抓屏、输入、HUD 与本地确认；GPU Worker 为可选项 |
| **Linux Wayland** | `13.8 MiB` | KWin `ScreenShot2` `21.24 ms`，Sway 动态缩放 `1.0 <-> 1.5` | 发行包已内置；未验证硬件指针来源的合成器保持 fail-closed（可用 `--session x11` 走 XWayland） |
| **macOS Apple Silicon** | `10.2 MiB` | Apple M4 五类场景让权 `5.57–10.63 ms p50` | 首次运行清除隔离属性并授予录屏与辅助功能权限 |
| **Windows 10/11** | `11.4 MiB` | 100%/150% DPI 分层 HUD、托盘重启恢复、`~872 ms` 从 TUI 启动后台 | 多屏同时混合 DPI 支持规划在 `v0.4.x` |

完整测试方法、Decider 评测和已知限制见 [docs/benchmarks.md](docs/benchmarks.md)。

---

## 文档与社区

- **专题文档**：[架构与扩展](docs/architecture.md) · [配置指南（`v1` 与 `v0.3` 迁移）](docs/configuration.md) · [CLI、TUI 与 ACP](docs/cli-and-tui.md) · [基准与说明](docs/benchmarks.md) · [macOS](docs/macos.md) · [Wayland 与 X11](docs/wayland.md)
- **站点与 AI 索引**：[官网](https://lymvista.github.io/DeskDive/zh/) · [v0.4.0 架构说明（7 语种）](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/zh-cn/) · [`llms.txt`](https://lymvista.github.io/DeskDive/llms.txt) · [`SKILL.md`](skills/kiki-dive/SKILL.md)
- **社区与治理**：[Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](CONTRIBUTING.md) · [GOVERNANCE.md](GOVERNANCE.md) · [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md) · [SECURITY.md](SECURITY.md) · [代码签名策略](SECURITY.md#code-signing-policy) · [NOTICE](NOTICE) · [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE)
