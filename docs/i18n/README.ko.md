<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="300">
</picture>

# DeskDive

**Linux, macOS, Windows용 네이티브 Rust 오픈소스 데스크톱 제어 기반.**
**모델 제한 없음. ~10–14 MB 단일 바이너리. 바로 실행하고 즉시 멈춥니다.**

<sub>v0.3에서 업그레이드하시나요? <a href="https://github.com/lymvista/DeskDive/discussions">Discussions의 v0.4.0 업그레이드 및 아키텍처 가이드</a>를 확인해 주세요.</sub>

<p>
  <a href="../../README.md">English</a> |
  <a href="../../README.zh-CN.md">简体中文</a> |
  <a href="README.ja.md">日本語</a> |
  한국어 |
  <a href="README.es.md">Español</a> |
  <a href="README.pt-BR.md">Português</a> |
  <a href="README.ru.md">Русский</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.4.1"><img alt="Release v0.4.1" src="https://img.shields.io/badge/release-v0.4.1-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="../../skills/deskdive/SKILL.md"><img alt="Works with Claude Code, Codex, OpenCode, Cursor" src="https://img.shields.io/badge/works%20with-Claude%20Code%20|%20Codex%20|%20OpenCode%20|%20Cursor-111214?style=flat-square"></a>
</p>

<img alt="Google Chrome과 Excalidraw를 제어하는 DeskDive 실기 데모" src="../../assets/deskdive-demo.gif" width="880">

<sub>X11 실기 캡처(Google Chrome + Excalidraw): HUD를 프레임에서 제외하고 `Confirm action?` 카드는 선택 설정. `Stop` 응답 `10.74 ms`, `Cancel` 응답 `15.89 ms`.</sub>

</div>

DeskDive는 Electron이나 CUDA 없이도 어떤 AI 모델(또는 사용 중인 Coding Agent)에나 밀리초 단위 화면 관찰, 포인터/키보드 제어, 클릭 통과 오버레이를 제공합니다. 모든 작업은 승인 요청 없이 바로 실행되며, 정지 단축키로 언제든 즉시 멈출 수 있습니다. 마우스나 키보드를 만질 때의 일시 정지와 단계별 확인은 선택 설정입니다.

---

## 설치

### Coding Agent로 설치 및 연결

Claude Code, Codex, OpenCode, Cursor에 아래 내용을 붙여 넣으세요(`npx skills add lymvista/DeskDive`도 지원).

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor>` without changing existing providers or environment variables.
```

### 직접 설치

```sh
# Linux / macOS (Linux 릴리스에 Wayland 지원 포함)
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh

# 소스 빌드 (Rust 1.89+, Linux는 --features wayland 지정 가능)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

공식 사전 빌드 바이너리와 `SHA256SUMS`는 [GitHub Releases](https://github.com/lymvista/DeskDive/releases)에만 게시되며 [lymvista.github.io/DeskDive](https://lymvista.github.io/DeskDive/)에서 색인됩니다. 서드파티 다운로드 사이트와 커뮤니티 유지 관리 패키지는 본 프로젝트와 무관하며 이전 릴리스를 가리킬 수 있으므로 실행 전에 공식 릴리스의 `SHA256SUMS`로 검증하세요.

<details>
<summary>v0.4.1 릴리스 직접 다운로드 및 플랫폼별 첫 실행 안내</summary>

| 플랫폼 | 아카이브 (`SHA256SUMS` 포함) | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Authenticode 서명 전이므로 [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/SHA256SUMS)를 확인하고 SmartScreen이 표시되면 **추가 정보 -> 실행**을 선택하세요.
- **macOS**: 검증 후 `xattr -d com.apple.quarantine "$(command -v deskdive)"`를 실행하고 화면 기록 및 손쉬운 사용 권한을 허용하세요. 자세한 내용은 [docs/macos.md](../macos.md).
- **Linux X11 / Wayland**: `--features wayland`가 포함되며 `GLIBC 2.39`(Ubuntu 24.04) 기준입니다. KDE Plasma 사용자는 `deskdive register`를 한 번 실행하세요. 자세한 내용은 [docs/wayland.md](../wayland.md).

</details>

---

## 목적에 따른 시작 방법

| 방식 | 시작 명령 | 제공 기능 |
| --- | --- | --- |
| **독립 데스크톱 어시스턴트** | `deskdive ui`<br>`deskdive run --text-only` | 3단계 초기 마법사, 7개 언어 UI(러시아어 포함), 4개 뷰 터미널 콘솔(Live / Models / Activity / System), 선택형 로컬 화면 녹화 및 음성/텍스트 세션. |
| **Coding Agent용 MCP 도구** | `deskdive connect claude-code`<br><sub>지원: `codex`, `opencode`, `cursor`</sub> | `deskdive mcp`의 6개 도구(`desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume`, `session_stop`)를 안전하게 등록. |
| **스크립트 CLI 및 로컬 ACP** | `deskdive doctor --json`<br>`deskdive uplink list` | 19개 `--json` 지원 명령(`record` 포함)과 `qwen`, `gemini`, `claude-agent-acp`, `codex-acp`, `qodercli` 로컬 ACP 연동. |

자세한 사용법은 [docs/cli-and-tui.md](../cli-and-tui.md)와 [docs/configuration.md](../configuration.md)에 있습니다.

---

## 아키텍처 개요

![DeskDive v0.4 4계층 아키텍처](../../assets/deskdive-how-it-works.png)

DeskDive는 진입점 계층(`ui`, `cli`, `mcp`, `uplink`, 네이티브 HUD), 단일 작성자 상주 데몬과 로컬 안전 게이트, 5역할 추론 라우터(`Speech`, `Brain`, `Decide`, `Motor`, `Verify`, `Brain`만 필수), 통합된 4개 데스크톱 백엔드(`X11`, `Wayland`, `macOS`, `Windows`)로 분리됩니다. 자세한 내용은 [docs/architecture.md](../architecture.md)와 [v0.4.0 아키텍처 노트](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/ko/)를 확인하세요.

---

## 안전과 프라이버시

- **기본은 바로 실행**: 어떤 작업도 허락을 묻지 않습니다. `execution_mode = "step_confirm"`으로 설정하면 단계마다 로컬 카드에서 승인합니다. 카드를 표시할 수 없으면 해당 단계는 거부됩니다.
- **즉시 종료**: `Escape` 두 번 또는 HUD `Stop` 버튼으로 즉시 중단합니다.
- **선택적 일시 정지**: `auto_yield`를 켜면 마우스를 움직이거나 키를 누를 때 자동화가 일시 정지합니다.
- **HUD 제외**: 자체 오버레이는 스크린샷 프레임에서 제외됩니다.

---

## DeskDive vs OpenAI Skydive

![DeskDive v0.4와 OpenAI Skydive 비교](../../assets/deskdive-benchmarks.png)

| 항목 | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| **라이선스** | `MIT OR Apache-2.0` | 비공개(독점) |
| **모델** | 5역할 구성으로 모든 모델 사용 가능 | OpenAI 모델 전용 |
| **플랫폼** | Linux(X11/Wayland), macOS, Windows | macOS 및 Windows ChatGPT 앱(Linux 미지원) |
| **배포 및 비용** | ~10–14 MB 단일 바이너리, 로컬 $0 또는 BYO 키 | ChatGPT Pro(`$100–$500/월`) 또는 Business Premium(`$125/월`); Plus / Business Standard 2027년 1월 2일까지 주 1시간 한정 체험 |
| **인터페이스** | TUI(7개 언어), 19개 CLI(`--json`), MCP, 로컬 ACP | 소비자용 데스크톱 UI |

*2026년 12월 20일 기준 비교입니다.*

---

## 4개 데스크톱 환경 검증 요약

| 환경 | 바이너리 크기 | 주요 측정 결과 | 현재 경계 |
| --- | --- | --- | --- |
| **Linux X11** | `13.8 MiB` | `5.74 ms` 1080p 캡처, `10.74 ms` Stop 응답, `24.83 ms` Dexter | GPU Worker는 선택 사항(CUDA 전용) |
| **Linux Wayland** | `13.8 MiB` | KWin `ScreenShot2` `21.24 ms`, Sway `1.0 <-> 1.5` 스케일 전환 | 하드웨어 출처 미검증 시 Confirm/ACP 카드 거부 |
| **macOS Apple Silicon** | `10.2 MiB` | Apple M4 5개 케이스 제어권 해제 `5.57–10.63 ms p50` | quarantine 해제 및 화면 기록/손쉬운 사용 권한 필요 |
| **Windows 10/11** | `11.4 MiB` | 레이어드 HUD, 트레이 복구, TUI에서 `~872 ms` 데몬 시작 | 다중 모니터 동시 혼합 DPI 검증 대기 |

전체 방법론, Decider 벤치마크, 알려진 한계는 [docs/benchmarks.md](../benchmarks.md)를 참고하세요.

---

## 문서와 커뮤니티

- **가이드**: [아키텍처](../architecture.md) · [설정(`v1` 및 `v0.3` 마이그레이션)](../configuration.md) · [CLI·TUI·ACP](../cli-and-tui.md) · [벤치마크와 한계](../benchmarks.md) · [macOS](../macos.md) · [Wayland/X11](../wayland.md)
- **웹 및 AI 인덱스**: [Website](https://lymvista.github.io/DeskDive/) · [v0.4.0 아키텍처 노트(7개 언어)](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/ko/) · [`llms.txt`](https://lymvista.github.io/DeskDive/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **커뮤니티**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md) · [코드 서명 정책](../../SECURITY.md#code-signing-policy) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)
