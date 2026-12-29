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
  <a href="LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20|%20macOS%20|%20Linux-555555?style=flat-square">
  <a href="skills/kiki-dive/SKILL.md"><img alt="支持 Claude Code、Codex、OpenCode、Cursor" src="https://img.shields.io/badge/works%20with-Claude%20Code%20|%20Codex%20|%20OpenCode%20|%20Cursor-111214?style=flat-square"></a>
</p>

</div>

Kiki Dive 为任意大模型或现有 Coding Agent 提供低延迟截屏与原生键鼠/触控操作，统一覆盖本机桌面、物理 Android 手机（ADB + 随包 `scrcpy-server` v4.0）以及远端电脑（UU 远程、Proxmox VE RFB/QMP、VNC、V42），无 Electron 壳，支持全双工语音与透明悬浮标注。

---

## 交付形态与版本对应

| 交付形态 | 可执行文件 / 产物 | Crate 与版本 | 构建与打包方式 |
| --- | --- | --- | --- |
| **CLI、常驻守护进程与 stdio MCP** | `kikidive`（`kikidive.exe`） | `apps/rust-cua`（`0.1.0`） | `cargo build --release --locked -p rust-cua --bin kikidive` · 由 `.github/workflows/release.yml` 发布 `kikidive-*`、`SHA256SUMS`、运行时动态库及 `assets/scrcpy-server-v4.0.jar` |
| **原生桌面应用** | `kiki-dive`（`kiki-dive.exe` / `Kiki Dive.app`） | `apps/kiki-dive`（`0.6.0`） | `scripts/package-desktop.ps1`（Windows x64）/ `scripts/package-desktop.sh`（macOS 13+）· 随包附带语音动态库、`voice-transcribe` 与 `assets/scrcpy-server-v4.0.jar` |
| **形态 A 纯桌面兼容桥** | `deskdive` / `cua-kiki-bridge` | 根包 `deskdive`（`0.4.1`） | `cargo check -p cua-kiki-bridge --no-default-features` · 纯本机桌面桥（`cua-kiki-bridge` MCP 含 2 桌面 + 3 会话工具；兼容 JS 层为 4 桌面工具），不带模型、语音、手机与浏览器栈 |

> **设备与能力分层**：受控设备层（本机桌面、远端电脑 `uu:*`/`pve:*`/`vnc:*`/`v42:*`、Android 手机 `phone:*`）统一由纯 Rust 设备库 `cua-devices` 承载（`cua-devices` 投影 4 项设备工具；Kiki Dive 插件共 6 项 = 4 设备工具 + 2 Operator 工具；`kikidive mcp` stdio 暴露 6 本机桌面工具 + 在线时条件暴露 `operator_run`/`operator_control`）。软件能力层（Ego 浏览器、工作区/终端、外部 MCP）独立于设备层，选中某台设备不代表自动开启软件能力。
>
> 判断服务实际支持的能力请直接运行 `kikidive doctor --no-hud --json` 与 `kikidive daemon status --json`，不要比较各 crate 的 SemVer 编号。

---

## 安装 `kikidive`

Windows 与 macOS/Linux 安装脚本均默认安装到 `~/.kikidive/bin`（Windows 为 `%USERPROFILE%\.kikidive\bin`，可用 `KIKIDIVE_INSTALL_DIR` 覆盖）。脚本先将完整版本（可执行文件、动态库与 `assets/scrcpy-server-v4.0.jar`）解包至私有版本目录并校验完整，再原子切换命令入口；升级失败不会留下新旧混装文件，也不会改动同目录下其他程序的动态库。

### 通过 Coding Agent 安装并接入

将下面这段指令发给 Claude Code、Codex、OpenCode 或 Cursor（也可先执行 `npx skills add X-T-E-R/kiki-dive` 安装技能）：

```text
Read https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/skills/kiki-dive/SKILL.md and set up Kiki Dive for me. Install the binary, run `kikidive doctor --no-hud --json`, and register its stdio MCP config with `kikidive mcp --print-config --client <claude|codex|cursor|generic>` (or start a SkyDive session with `kikidive skydive connect`) without changing existing providers or environment variables.
```

### 直接安装

```sh
# Linux 或 macOS（默认安装目录：~/.kikidive/bin）
curl -fsSL https://raw.githubusercontent.com/X-T-E-R/kiki-dive/main/scripts/install.sh | sh

# 源码构建 CLI（Rust 1.90+）
cargo build --release --locked -p rust-cua --bin kikidive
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

- **Windows**：安装前校验 `SHA256SUMS`。压缩包已随附语音运行时 DLL 与 `assets\scrcpy-server-v4.0.jar`。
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
| **接入 Coding Agent MCP（0–1 坐标）** | `kikidive mcp --print-config --client claude` | 输出 `kikidive mcp` 启动配置（支持 `claude`、`codex`、`cursor`、`generic`）；桌面工具使用全源 0–1 坐标，Operator 在线时自动暴露 `operator_run` / `operator_control`。 |

### 原生桌面应用（`kiki-dive`）

包含悬浮胶囊、设置窗口、系统托盘与内嵌常驻服务，支持 Windows 和 macOS：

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
- **私有凭据隔离**：密钥仅保存在私有凭据文件或环境变量中，不以明文写入 `config.toml`，也不提交至 Git 仓库。

---

## 文档与治理

- **Agent 技能**：[`skills/kiki-dive/SKILL.md`](skills/kiki-dive/SKILL.md)（[原子 CLI](skills/kiki-dive/references/atomic.md) · [Operator v2](skills/kiki-dive/references/operator.md) · [SkyDive](skills/kiki-dive/references/skydive.md) · [MCP](skills/kiki-dive/references/mcp.md) · [故障排查](skills/kiki-dive/references/troubleshooting.md)）
- **专题文档**：[架构与扩展](docs/architecture.md) · [桌面应用架构](docs/architecture/desktop-app.md) · [配置指南](docs/configuration.md) · [macOS](docs/macos.md) · [Wayland 与 X11](docs/wayland.md)
- **治理与许可**：[CONTRIBUTING.md](CONTRIBUTING.md) · [SECURITY.md](SECURITY.md) · [NOTICE](NOTICE) · [`MIT`](LICENSE-MIT) OR [`Apache-2.0`](LICENSE-APACHE)
