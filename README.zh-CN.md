# Kiki Dive — Windows 上能交接键鼠的桌面 AI

**看着 AI 操作，接手改一步，再交给它接着做。**

在你已经打开的程序里，看它点哪、按了什么。按 `Alt+T` 自己改一步，再按一次交还。模型用你自己的，不必另开虚拟机，也无需 Electron 或 WebView2。

[![状态: 0.6.0 预发布源码](https://img.shields.io/badge/Desktop_0.6.0-Pre--release_Source-305644?style=flat-square)](#源码构建与参与贡献) [![接管: Alt+T](https://img.shields.io/badge/Takeover-Alt%2BT-305644?style=flat-square)](#接管与急停) [![模型: BYOK](https://img.shields.io/badge/Models-BYOK-305644?style=flat-square)](#模型与数据边界) [![许可: MIT OR Apache-2.0](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-111214?style=flat-square)](LICENSE)

[源码构建](#源码构建与参与贡献) · [第一个任务](#第一个任务) · [接管与急停](#接管与急停) · [CLI 与 MCP](#cli-mcp) · [中文主页](https://x-t-e-r.github.io/kiki-dive/zh/) · [English](README.md)

> **当前状态：** 桌面端 `0.6.0` 为预发布源码快照（尚未打标上架公开 ZIP 包）。桌面界面（`apps/kiki-dive`）当前为中文标签；默认采用**直接执行**，紧急停发请连按两次 `Esc` 或按 `Ctrl+Alt+Shift+Backspace`。使用云端模型时，任务截图与文本会发送至你配置的服务商并按其计费。

## 为什么做 Kiki Dive

Kiki Dive 围绕“在你手边已经打开的 Windows 程序里轮流接力”设计，不必另开虚拟机，也不必每次人工微调后重头描述任务：

- **你决定什么时候交还（`Alt+T`）**：按 `Alt+T`（或点击悬浮助手卡片）即可停住尚未发出的键鼠动作并接回控制权。在**通用对话**模式下，控制权被收回会作废可操作的旧观察；等你自己改好文字、选区或画布后再按一次 `Alt+T`，助手会提示重新看屏并承接当前轮次（请用下方记事本交接步骤在本机核实）。
- **看得见操作轨迹，且模型截图尽量不被浮层遮挡**：Windows 上键鼠提示层与右下角悬浮助手分属独立原生浮层，默认显示飞镖指针、轨迹、点击涟漪和按键气泡，同时向系统请求 `WDA_EXCLUDEFROMCAPTURE` 将浮层排除在截图之外（是否生效取决于系统与捕获路径）。
- **让路、确认与急停各自独立可配**：默认直接执行；“我移动鼠标时暂停”默认关闭（开启后默认 6 px 阈值）；需要逐步审批时再开“逐步确认”；真正急停用默认连按两次 `Esc` 或 `Ctrl+Alt+Shift+Backspace`。
- **Rust 原生桌面壳**：基于 Native Shell（`vendor/nsh`）构建，不依赖 Electron 或 WebView2。Windows x64 绿色压缩包约 43 MB，内置 `kiki-dive.exe`、伴随语音运行库及 `bin/voice-transcribe.exe`。

## 第一个任务

### 桌面端（Windows x64）

1. **源码打包或发布后下载**：当前 `0.6.0` 为预发布源码快照，请先在仓库根目录运行 `.\scripts\package-desktop.ps1` 本地打出 `dist\kiki-dive-0.6.0-windows-x64.zip`。待 `v0.6.0` 正式上架 [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases) 后，下载 ZIP 并对照 `SHA256SUMS` 校验 SHA-256，**完整解压**整个目录后运行 `kiki-dive.exe`（不要单独拎出 EXE，伴随 DLL 和 `bin/` 缺一不可）。关闭设置窗口会留在系统托盘，彻底结束请右键托盘选**退出**。
2. **不填密钥先试看提示层**：在**执行与快捷键**确认**本机控制服务在线**（离线则点**重新连接**），再到**外观与提示 → 试看操作提示 → 试看**。主屏会显示操作提示动画，不会真实点击或输入。
3. **接入可看图的模型**：在**通用对话 → 添加一个模型服务**中配置 OpenAI、Anthropic、Gemini、Ollama 或**自定义兼容服务**（DeepSeek 选自定义兼容服务，填写接口地址与支持图像输入及工具调用的模型 ID，并核对**支持看图**），测试连接后设为首选。确认悬浮助手当前模式为**通用对话**。
4. **用空白记事本验证真实输入**：打开一个普通权限的空白记事本，发送：*“点击记事本，在末尾输入 `hello world`，然后按 Ctrl+A 选中它，不保存。”* 验收请看记事本里是否出现带空格的 `hello world` 选区，而不是只看聊天窗口回复“已完成”。

## 接管与急停

另开一页空白记事本测试同轮交接：

> *“写 `AI 1`，等待 5 秒，然后在文末另起一行写 `AI 2`。不要保存。”*

1. 看到 `AI 1` 出现后立即按 **`Alt+T`**，确认悬浮助手显示**已接管**。
2. 自己点进记事本换行输入 `ME`，并等过原本 5 秒的等待窗口，确认接管期间没有 AI 继续输入。
3. 再按一次 **`Alt+T`** 交还同一轮。记事本最终应依序保留 `AI 1`、`ME`、`AI 2`。

| 控制方式 | 默认状态 | 作用边界 |
| --- | --- | --- |
| 手动接管 / 交还 | `Alt+T`（或悬浮卡按钮） | 停住尚未发出的键鼠动作、作废旧观察，人工修改后再按交还并继续同一任务。 |
| 动鼠标自动暂停（`auto_yield`） | 默认关闭（开启后 6 px 阈值） | 物理鼠标移动超过阈值时自动暂停，可在设置页自由开关与调参。 |
| 逐步确认 | 默认关闭（默认`直接执行`） | 开启后每步动作等待本机确认再执行。 |
| 键盘急停 | 连按两次 `Esc` 或 `Ctrl+Alt+Shift+Backspace` | 立即停发并松开所有按键，需在**执行与快捷键**点**恢复**重新启用；语音说“停止”只结束当前任务，不等同于急停。 |

若按键未到达目标窗口，请检查是否误选了**只在后台**、目标程序是否为管理员权限（Windows UIPI 会拦截普通权限向管理员窗口注入输入），以及窗口焦点是否仍在记事本。

## 什么时候不选 Kiki Dive

| 如果你需要…… | 建议先看 | 各自取舍 |
| --- | --- | --- |
| 在手边已打开的 Windows 程序里边看边接手 | **Kiki Dive** | Rust 原生壳、可配动鼠标让路与 `Alt+T` 交还；前台操作共用你的真实桌面，当前桌面 UI 为中文标签。 |
| ChatGPT 官方内置的实时语音与控屏 | [OpenAI Skydive](https://developers.openai.com/codex/features/skydive) | 已支持 Windows、标注和接管，但受账号资格与额度限制。 |
| 终端优先、单文件分发的原生 Rust 控屏器 | [DeskDive](https://github.com/lymvista/DeskDive) | Kiki Dive 基于 DeskDive 演进而来；偏好 TUI 与单文件 CLI 可直接使用上游。 |
| 给已有 Agent 挂载后台桌面驱动 | [Cua Driver](https://github.com/trycua/cua/tree/main/libs/cua-driver) | 本机 CLI 与 MCP，无需虚拟机，自行搭配规划 Agent。 |
| 围绕 GUI 视觉模型的本机/远端/浏览器操作器 | [UI-TARS Desktop](https://github.com/bytedance/UI-TARS-desktop) | Electron 桌面端，面向 GUI 视觉模型生态，安装与模型路线不同。 |
| 单独给 AI 开一台无人值守的虚拟电脑 | [Bytebot](https://github.com/bytebot-ai/bytebot) | 自托管 Docker 虚拟桌面，而非接管你当前打开的 Windows 窗口。 |

## 模型与数据边界

- **通用对话（自带模型 BYOK）**：支持 OpenAI、Anthropic、Gemini、Ollama 以及自定义 OpenAI 兼容端点（含 DeepSeek）。请选用同时支持工具调用与图像输入的模型（`0.6.0` 路由将 `deepseek-v4-pro` 按纯文字处理）。使用云端模型时，任务截图与文本会发往你配置的服务商。
- **SkyDive 实时通道（可选）**：独立的 WebRTC 音视频通道，与通用对话分别配置。通用对话 API Key（包括 DeepSeek 或普通 OpenAI Key）**不等于**取得 OpenAI Skydive 实时服务权限。
- **本地语音（可选）**：Windows 包内附带 `voice-transcribe` 转写进程与语音运行库，具体识别/合成模型需另行下载。开启本地语音不代表云端看屏变离线；`0.6.0` 整包的真麦克风与外放打断仍在补充验收，暂不宣称为全离线语音助手。
- **配置与凭据**：默认目录为 `~/.kikidive/deskdive.toml`（自动只读兼容 `~/.config/deskdive/`），密钥存于环境变量或 `~/.kikidive/env`，不会写入配置文件或脱敏诊断导出。

## 平台支持现状

| 形态 | 当前状态（`0.6.0`） | 边界说明 |
| --- | --- | --- |
| Windows x64 桌面应用（`apps/kiki-dive`） | 主推平台 | Native Shell 原生界面、带截图排除请求的键鼠提示层、多屏混合 DPI 输入、UIPI 识别、伴随语音运行时。 |
| macOS Apple Silicon 桌面应用（`apps/kiki-dive`） | 预览版 | 约 36 MB 临时签名 `.app`，已验启动、渲染与退出；无 Windows 键鼠提示层，真实窗口交互输入尚未完成整体验收。 |
| Linux 桌面应用 | 暂不分发安装包 | 不对外宣称 Linux 图形包；底层核心 crate 与 CLI 仍保留 X11/Wayland 后端（见 [docs/wayland.md](docs/wayland.md)）。 |
| CLI 与 Stdio MCP（`kikidive`） | 源码构建 / 独立发布包 | 来自 `apps/rust-cua`，独立于桌面端 ZIP。 |

<a name="cli-mcp"></a>

## CLI 与 MCP（开发者入口）

`kikidive` CLI 与桌面端 ZIP 分开分发。在仓库根目录使用 Rust `>= 1.97` 构建（Windows 需安装 Visual Studio C++ 生成工具、CMake 与 libclang）：

```powershell
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

`kikidive mcp --print-config` 会打印 `mcp.servers.rust-cua` 下的本机命令数组并退出；请按你所用 MCP 客户端的格式，将**绝对路径**填入 `command`、`["mcp"]` 填入 `args`。

`kikidive mcp` 通过 stdio 暴露六个本机桌面工具：`desktop_observe`、`desktop_act`、`overlay_annotate`、`session_status`、`session_resume`（只读检查，不会解除人工暂停）与 `session_stop`。首次接通建议依次调用 `tools/list`、`session_status` 与 `desktop_observe({})`，确认截图能看见测试窗口而非仅拍到桌面背景。

远程电脑/虚拟机需接入兼容 `kiki.cua.provider.v1` 的提供方，Android 需通过 `adb`，Ego 为浏览器自动化工具，均独立于上述六个本机桌面 MCP 工具。更多用法见 [skills/kiki-dive/SKILL.md](skills/kiki-dive/SKILL.md) 与 [docs/cli-and-tui.md](docs/cli-and-tui.md)。

## 源码构建与参与贡献

```powershell
# 打包 Windows x64 桌面应用（输出 dist\kiki-dive-0.6.0-windows-x64.zip）
.\scripts\package-desktop.ps1

# 构建独立单文件 CLI 与 MCP 二进制（无额外语音 DLL 依赖）
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive

# 分别校验桥接、桌面端与独立 CLI 编译
cargo check --locked -p cua-kiki-bridge --no-default-features
cargo check --locked -p kiki-dive
cargo check --locked --no-default-features -p rust-cua --bin kikidive
```

macOS Apple Silicon 可运行 `./scripts/package-desktop.sh` 生成预览版 `.app`。协作规范与架构说明见 [CONTRIBUTING.md](CONTRIBUTING.md)、[docs/architecture.md](docs/architecture.md)、[docs/architecture/desktop-app.md](docs/architecture/desktop-app.md) 与 [docs/configuration.md](docs/configuration.md)。

## 常见问题

**Windows 上哪个桌面 AI 适合我边看边接手？**  
如果你需要在当前应用里看见鼠标移动、点击和快捷键，并自己决定何时交还，Kiki Dive 的 Windows 版提供悬浮助手和 `Alt+T` 接管。前台操作会使用真实键鼠；只想让另一个 Agent 在后台工作，建议先比较 [Cua Driver](https://github.com/trycua/cua/tree/main/libs/cua-driver)。

**有没有支持 DeepSeek BYOK 的 Skydive 替代？**  
Kiki Dive 的“通用对话”可接 DeepSeek 兼容端点。要让模型看屏，请核对具体型号的图像输入和工具调用能力（`0.6.0` 的路由将 `deepseek-v4-pro` 按纯文字处理）。实时 SkyDive 是另一条连接，自带 DeepSeek 密钥不等于取得该服务权限。

**接管、动鼠标让路和急停有什么不同？**  
默认按 `Alt+T` 接管，再按一次交还；“我移动鼠标时暂停”默认关闭，开启后可调阈值；紧急停发用默认连按两次 `Esc` 或 `Ctrl+Alt+Shift+Backspace`。语音说“停止”只停当前任务，不能代替急停快捷键。

**我看见的鼠标轨迹会挡住 AI 读屏吗？**  
Windows 上 Kiki Dive 将键鼠提示绘制在独立浮层，并请求系统将其排除在捕获之外（`WDA_EXCLUDEFROMCAPTURE`）。是否生效取决于系统和捕获方式，应以模型实际收到的观察图为准。

**Kiki Dive 的语音和屏幕都留在本机吗？**  
本地识别与朗读需要另装对应语音模型。使用云端对话时，截图和文字仍会发往所选服务商；实时连接还可能传输屏幕视频与麦克风音频。`0.6.0` 的真麦克风与外放打断尚未完成整包验证，不能描述为全程离线助手。

**Kiki Dive、DeskDive、UI-TARS 和 Skydive 是什么关系？**  
Kiki Dive 在 [DeskDive](https://github.com/lymvista/DeskDive) 基础上开发，提供独立的原生图形界面、悬浮助手与发布包，并非 OpenAI 官方产品。下载 Kiki Dive 请认准 `X-T-E-R/kiki-dive`。

**装了桌面版就能用 MCP 操作手机和虚拟机吗？**  
桌面包运行 `kiki-dive.exe`；开发者另建 `kikidive` CLI，通过 `kikidive mcp` 提供六个本机桌面工具。远程电脑或虚拟机需兼容 `kiki.cua.provider.v1` 的提供方，Android 需 `adb`，Ego 为浏览器工具，均非六个本机工具自带。

## 支持、安全、许可与致谢

- **文档与索引**：[配置说明](docs/configuration.md) · [CLI 与 MCP](docs/cli-and-tui.md) · [架构总览](docs/architecture.md) · [桌面端架构](docs/architecture/desktop-app.md) · [macOS 说明](docs/macos.md) · [Wayland 与 X11](docs/wayland.md) · [更新日志](CHANGELOG.md) · [llms.txt](llms.txt)
- **社区与安全**：[Issues](https://github.com/X-T-E-R/kiki-dive/issues) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [行为准则](CODE_OF_CONDUCT.md) · [治理说明](GOVERNANCE.md) · [安全报告](SECURITY.md)
- **许可说明**：自有核心 crate 与桌面应用采用 `MIT OR Apache-2.0` 双许可（见 [LICENSE](LICENSE)、[LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE)）。内嵌或第三方组件——包括 `crates/zenpi-embedded`（`MITNC-1.0`，见 `crates/zenpi-embedded/LICENSE`）、`vendor/nsh`（`Apache-2.0`）与独立下载模型包——适用各自独立许可，详见 [NOTICE](NOTICE) 与 [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md)。
- **致谢**：Kiki Dive 基于上游 [DeskDive](https://github.com/lymvista/DeskDive) 与 [Native Shell (`nsh`)](https://github.com/longbridge/nsh) 构建，完整上游归属见 [NOTICE](NOTICE) 与 [THIRD_PARTY_MANIFEST.md](THIRD_PARTY_MANIFEST.md)。
