# Kiki Dive — 화면이 있는 모든 것을 제어하세요

<div align="center">

**차세대 오픈소스 CUA · 오픈소스 OpenAI Skydive 진화체.**  
**데스크톱 · 로그인된 브라우저 · Android 실기기 · 원격 VM · MCP를 하나의 엔진으로.**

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
  <a href="https://x-t-e-r.github.io/kiki-dive/docs/"><img alt="Docs" src="https://img.shields.io/badge/Docs-Interactive_Site-111214?style=flat-square"></a>
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Desktop 0.6.0" src="https://img.shields.io/badge/Desktop-0.6.0-D94626?style=flat-square"></a>
  <a href="../../LICENSE"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
</p>

</div>

**Beyond OpenAI Skydive** — OpenAI Skydive가 ChatGPT 데스크톱 단일 PC 안에 갇혀 있다면, **Kiki Dive**는 DeepSeek · OpenAI · Anthropic · Gemini · Ollama 등 원하는 모델(BYOK)과 별도의 SkyDive 실시간 경로를 모두 지원하며 Windows 4K 데스크톱, 로그인된 Ego 브라우저, ADB Android 실기기, 원격 데스크톱/VM, 외부 MCP까지 하나의 엔진으로 제어합니다(Electron / WebView2 / VM 샌드박스 불필요).

---

## 6대 통합 타깃 (`crates/cua-targets`)

- **4K 데스크톱 (`LocalDesktop`)**: 이미 열어 둔 Windows 앱에서 바로 동작. 연속 좌표 `stroke` 드로잉, `WDA_EXCLUDEFROMCAPTURE`를 요청하는 실시간 HUD(다트 커서·궤적·키 입력 버블), `Alt+T` 동일 턴 인계·반환, `Esc` 두 번 / `Ctrl+Alt+Shift+Backspace` 하드웨어 긴급 정지 지원.
- **로그인된 브라우저 (`EgoBrowser`)**: 로그인 상태가 유지된 Ego Chromium 세션에 바로 연결.
- **Android 실기기 (`AndroidPhone`)**: 공식 `adb` 기반 화면 캡처·탭·스와이프·텍스트·키 입력.
- **원격 PC / UU Remote / VM (`RemoteDesktop` / `IsolatedSeat`)**: `kiki.cua.provider.v1` 버스로 제어하며 `HumanTakeover` 또는 오프라인 시 구조화된 거부를 반환하고 로컬 데스크톱으로 오동작하지 않습니다.
- **양방향 MCP (`ExternalMcp` + `kikidive mcp`)**: 외부 MCP 서버 연결과 동시에 독립 단일 파일 `kikidive mcp`로 Claude Code / Cursor에 6개 데스크톱 도구를 제공합니다.

---

## 빠른 시작 & CLI / MCP

> 전체 가이드와 인터랙티브 플레이그라운드는 **[공식 웹사이트](https://x-t-e-r.github.io/kiki-dive/)** 및 **[문서 사이트](https://x-t-e-r.github.io/kiki-dive/docs/)** 에서 확인하세요.

```powershell
# Windows x64 데스크톱 번들 패키징 (0.6.0 프리릴리스 소스 스냅샷)
.\scripts\package-desktop.ps1

# 독립 단일 파일 CLI & stdio MCP 서버 빌드 (Rust >= 1.97 / cargo)
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

- **12개 CLI 하위 명령**: `run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`
- **6개 stdio MCP 도구**: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume`(읽기 전용 확인), `session_stop`
- **설정**: `~/.kikidive/deskdive.toml` 및 `~/.kikidive/env` (BYOK 채팅 키는 OpenAI Skydive 실시간 접근 권한을 부여하지 않습니다).

---

## 플랫폼 · 라이선스 · 크레딧

- **플랫폼 (0.6.0)**: Windows x64 주력(데스크톱 UI 라벨 중국어, `voice-transcribe` / `sherpa-onnx` / `piper` 로컬 음성 런타임 동봉, 음성 모델은 필요 시 다운로드). macOS Apple Silicon은 프리뷰 `.app`(실행·렌더링 검증, 화면 HUD 미포함). Linux는 코어/CLI에서 X11·Wayland 지원.
- **라이선스**: 코어 `MIT OR Apache-2.0`, `crates/zenpi-embedded` `MITNC-1.0`, `vendor/nsh` `Apache-2.0` ([NOTICE](../../NOTICE)).
- **크레딧**: [lymvista/DeskDive](https://github.com/lymvista/DeskDive) 및 [longbridge/nsh](https://github.com/longbridge/nsh) 기반.
