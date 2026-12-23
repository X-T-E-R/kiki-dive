# Kiki Dive — 只要有屏幕，就能动手操作

**下一代开源 CUA · 开源版 OpenAI Skydive 进化体 — 一套引擎直接操作电脑、已登录浏览器、安卓真机、远程虚拟机与外部 MCP。**

自带 DeepSeek、OpenAI、Anthropic、Gemini、Ollama 或任意兼容模型，同时独立支持 SkyDive 实时音画链路。真屏飞镖与按键提示一目了然，按 `Alt+T` 随时插手改一步再无缝交还；不塞 Electron、不塞 WebView2、无需另开虚拟机。

[![Desktop 0.6.0](https://img.shields.io/badge/Desktop-0.6.0-D94626?style=flat-square)](#源码构建) [![中文文档站](https://img.shields.io/badge/文档站-三栏交互文档-111214?style=flat-square)](https://x-t-e-r.github.io/kiki-dive/zh/docs/) [![MCP: 6 工具](https://img.shields.io/badge/MCP-kikidive_mcp-1B7A4E?style=flat-square)](#cli-与-mcp) [![许可: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-111214?style=flat-square)](LICENSE)

[中文官网与交互演练场](https://x-t-e-r.github.io/kiki-dive/zh/) · [中文文档站](https://x-t-e-r.github.io/kiki-dive/zh/docs/) · [超越 Skydive](#超越-skydive) · [CLI 与 MCP](#cli-与-mcp) · [源码构建](#源码构建) · [English](README.md)

---

## 超越 Skydive

OpenAI Skydive 被锁在闭源 ChatGPT 桌面端的单机黑盒里；**Kiki Dive** 把模型、屏幕和工具协议全部打开：

| 对比维度 | **Kiki Dive（开源）** | OpenAI Skydive |
| --- | --- | --- |
| **模型与实时通道** | **BYOK + SkyDive 实时链路** — DeepSeek、OpenAI、Anthropic、Gemini、Ollama 或任意兼容端点，并独立支持 SkyDive WebRTC 实时音画路由。 | 绑定 OpenAI 模型、订阅档位与地区资格。 |
| **操控屏幕范围** | **六大统一操控面** — 4K 多屏本机桌面 + 已登录 Ego 浏览器 + 安卓真机 `adb` + 远程电脑/UU 远程/虚拟机（`kiki.cua.provider.v1`）+ 隔离席位 + 外部 MCP。 | 仅限 ChatGPT 所在的单台桌面电脑。 |
| **双向 MCP 生态** | **既是手脚也能挂工具** — 独立 `kikidive mcp` 给 Claude Code / Cursor / Codex 提供桌面操控能力，自身也可挂载外部 MCP Server。 | 封闭消费端应用，无本地 stdio MCP 服务。 |
| **真屏 HUD 与绘图精度** | 飞镖指针、彗星拖尾、点击涟漪、按键气泡请求 `WDA_EXCLUDEFROMCAPTURE` 排除自扰；原生支持连续点列 `stroke` 手绘原语。 | 黑盒覆盖层，不可自定义扩展。 |
| **接管与急停主权** | 默认直接执行，`Alt+T` 同轮接管交还，动鼠标自动让路（`auto_yield`）自由配置，双 `Esc` / `Ctrl+Alt+Shift+Backspace` 硬件级急停。 | 客户端写死的固定策略。 |

---

## 只要有屏幕，就能动手操作

对应 [`crates/cua-targets/src/lib.rs`](crates/cua-targets/src/lib.rs) 中的六大真实操控面：

1. **本机 4K 多屏桌面（`LocalDesktop`）** — 直接在你已打开的 Windows 软件里操作，采用轻量化 Native Shell 悬浮助手（无 Electron / 无 WebView2）。精准映射 4K 混合 DPI 坐标，支持连续点列 `stroke` 在画图/Photoshop/白板中一气呵成绘图，并向系统请求 `WDA_EXCLUDEFROMCAPTURE` 让模型观察帧保持纯净。
2. **已登录浏览器（`EgoBrowser`）** — 直连你已经登录好的 Ego Chromium 会话，告别重复扫码与脆皮无头爬虫。
3. **安卓真机（`AndroidPhone`）** — 通过官方 `adb` 直连真机，支持带回读校验的 `phone_screenshot`、`phone_tap`、`phone_swipe`、`phone_text`、`phone_keyevent`。
4. **远程电脑、UU 远程与虚拟机（`RemoteDesktop` / `IsolatedSeat`）** — 经由统一协议总线 `kiki.cua.provider.v1` 接管远程主机、网易 UU 远程与 Proxmox/VNC 虚拟机；一旦远端处于 `HumanTakeover`、`Offline`、`Unauthorized` 或 `ViewOnly`，立刻返回结构化拒绝，**绝不静默回退误点本机**。
5. **外部 MCP 与工具扩展（`ExternalMcp`）** — 基于 `rmcp` 挂载外部 stdio 或 Streamable HTTP/SSE MCP Server，支持引用式密钥（`KeyRef`）与工具白名单。

---

## 真屏 HUD、`Alt+T` 接管与硬件急停

- **人眼清晰、模型纯净：** 弹簧动力学飞镖指针、轨迹拖尾、点击波纹与按键气泡绘制在独立穿透浮层，并请求 Windows `WDA_EXCLUDEFROMCAPTURE` 排除在模型观察截图之外。
- **同轮 `Alt+T` 接管与交还：** 随时按 `Alt+T`（或点击悬浮卡片）立刻停住排队动作，自己画一笔或改个选项，再按一次 `Alt+T` 重新看屏并在同一轮无缝续跑。
- **硬件级急停：** 连按两次 `Esc` 或按 `Ctrl+Alt+Shift+Backspace` 立刻停发并原地松开全部键鼠；“动鼠标自动让路（`auto_yield`）”默认关闭，可在设置页自由开关与调参。

---

## 快速开始

> 完整图文与交互速查请访问 **[中文文档站（x-t-e-r.github.io/kiki-dive/zh/docs/）](https://x-t-e-r.github.io/kiki-dive/zh/docs/)**。

### 桌面端（Windows x64）

当前 `0.6.0` 为预发布源码快照（Windows x64 绿色压缩包随正式版本发布，请关注 [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases)）。本地运行 `.\scripts\package-desktop.ps1` 打包后，完整解压整个目录（保留伴随 DLL 与 `bin/`），运行 `kiki-dive.exe`。

1. **零密钥先试看 HUD：** 打开 **外观与提示 → 试看操作提示 → 试看**，主屏立刻演示飞镖指针、拖尾、涟漪与按键气泡。
2. **接入你的视觉模型：** 在 **通用对话 → 添加一个模型服务** 配置 DeepSeek、OpenAI、Anthropic、Gemini、Ollama 或自定义 OpenAI 兼容端点（SkyDive 实时 WebRTC 通道独立配置，通用对话密钥不代表 OpenAI Skydive 账号权限）。
3. **试两句真正好玩的指令：**
   - *“打开画图或 Photoshop，选中黑色画笔，用连续 `stroke` 一笔画一只极简小兔子；画到一半我按 `Alt+T` 给它添顶帽子再交还给你。”*
   - *“在我已经登录的财务后台标签页里筛选 Q4 待结账单，确认总额后点击导出 CSV。”*

---

<a name="cli-与-mcp"></a>

## CLI 与 MCP

单独构建零语音 DLL 依赖的单文件 `kikidive` 二进制，即可把 Kiki Dive 接进 Claude Code、Cursor、Codex 或任意 MCP 客户端：

```powershell
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

将二进制绝对路径填入 MCP 客户端配置：

```json
{
  "mcpServers": {
    "kiki-dive": {
      "command": "C:/path/to/kikidive.exe",
      "args": ["mcp"]
    }
  }
}
```

- **6 个 stdio MCP 工具（`kikidive mcp`）：** `desktop_observe`、`desktop_act`、`overlay_annotate`、`session_status`、`session_resume`（只读状态检查，不会越权解除人工暂停）、`session_stop`。
- **12 个真实 CLI 子命令：** `run`、`daemon`、`mcp`、`history`、`doctor`、`bench`、`skydive`、`console`、`targets`、`observe`、`act`、`windows`。详见 [中文文档站 → CLI 与 MCP](https://x-t-e-r.github.io/kiki-dive/zh/docs/#cli-mcp) 与 [`docs/cli-and-tui.md`](docs/cli-and-tui.md)。

---

## 能力矩阵（`0.6.0`）

| 形态 / 通道 | 当前状态 | 范围与边界 |
| --- | --- | --- |
| **Windows x64 桌面端**（`apps/kiki-dive`） | 主力平台 | Native Shell 悬浮助手（约 43 MB ZIP），4K 多屏混合 DPI，`WDA_EXCLUDEFROMCAPTURE` 提示层请求，连续 `stroke`，`Alt+T` 接管交还，双 `Esc` 急停，内附 `voice-transcribe` 与 `sherpa-onnx`/`piper` 本地语音运行时（语音模型按需下载）。 |
| **macOS Apple Silicon**（`apps/kiki-dive`） | 预览版 | 临时签名 `.app`（约 36 MB），已验启动、渲染与退出；暂无 Windows 风格屏上键鼠 HUD。 |
| **浏览器 · 安卓 · 远程/虚拟机 · 外部 MCP** | 已集成 | 已登录 Ego Chromium、安卓官方 `adb`、`kiki.cua.provider.v1` 远程主机/UU 远程/虚拟机与 `rmcp` 客户端（独立于 6 个本机桌面 MCP 工具）。 |
| **`kikidive` CLI 与 MCP**（`apps/rust-cua`） | 独立分发 | `--no-default-features` 单文件二进制，12 个子命令 + 6 个 stdio MCP 工具。 |
| **Linux** | 核心 / CLI | 暂不打包图形桌面安装包；底层核心与 CLI 保留 X11 / Wayland 支持（[`docs/wayland.md`](docs/wayland.md)）。 |

配置文件位于 `~/.kikidive/deskdive.toml`，所有密钥隔离存于环境变量或 `~/.kikidive/env`，绝不写入 TOML 或脱敏日志。

---

<a name="源码构建"></a>

## 源码构建

编译环境需要 Rust `>= 1.97` 工具链（`cargo`）；Windows 需同时安装 Visual Studio C++ 生成工具、CMake 与 libclang：

```powershell
# 打包 Windows x64 桌面应用（输出 dist\kiki-dive-0.6.0-windows-x64.zip）
.\scripts\package-desktop.ps1

# 构建独立单文件 CLI 与 stdio MCP 服务
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive

# 快速校验核心包编译
cargo check --locked -p cua-kiki-bridge --no-default-features
cargo check --locked -p kiki-dive
cargo check --locked --no-default-features -p rust-cua --bin kikidive
```

macOS Apple Silicon 运行 `./scripts/package-desktop.sh` 生成预览版 `.app`。

---

## 文档、许可与致谢

- **文档与索引：** [中文文档站](https://x-t-e-r.github.io/kiki-dive/zh/docs/) · [配置说明](docs/configuration.md) · [CLI 与 MCP](docs/cli-and-tui.md) · [架构总览](docs/architecture.md) · [桌面端架构](docs/architecture/desktop-app.md) · [macOS 说明](docs/macos.md) · [Wayland 与 X11](docs/wayland.md) · [llms.txt](llms.txt)
- **社区与安全：** [Issues](https://github.com/X-T-E-R/kiki-dive/issues) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [贡献指南](CONTRIBUTING.md) · [安全报告](SECURITY.md)
- **许可说明：** 核心 crate 与桌面应用采用 `MIT OR Apache-2.0` 双许可（[LICENSE](LICENSE)、[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)）。内嵌 `crates/zenpi-embedded` 适用 `MITNC-1.0`（`crates/zenpi-embedded/LICENSE`），`vendor/nsh` 适用 `Apache-2.0`，详见 [NOTICE](NOTICE) 与 [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md)。
- **致谢：** Kiki Dive 基于上游 [lymvista/DeskDive](https://github.com/lymvista/DeskDive) 与 [Native Shell (`nsh`)](https://github.com/longbridge/nsh) 构建演进。
