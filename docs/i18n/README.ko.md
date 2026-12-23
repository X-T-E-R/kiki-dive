# Kiki Dive

<div align="center">

**Windows에서 작업을 넘겨받을 수 있는 데스크톱 AI 어시스턴트.**
**지켜보고, 한 단계만 직접 고치고, 다시 맡기세요.**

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
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Pre-release 0.6.0" src="https://img.shields.io/badge/pre--release-0.6.0-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20x64-555555?style=flat-square">
</p>

</div>

Kiki Dive는 PC에서 이미 열어 둔 앱 안에서 동작합니다. 포인터와 키 입력을 따라가고, `Alt+T`로 직접 한 단계 수정한 뒤 다시 누르면 제어를 돌려줍니다. 모델은 직접 가져오며 VM은 필요 없습니다.

데스크톱 UI 라벨은 중국어입니다. 기본 모드는 바로 실행합니다. 긴급 정지는 `Esc` 두 번입니다. 호스팅 모델은 화면 내용을 받을 수 있으며 사용료가 부과될 수 있습니다.

---

## 릴리스 상태 및 빌드(0.6.0)

이 스냅샷은 **0.6.0 프리릴리스(source snapshot)**이며, 현재 사용 가능한 경로는 소스 빌드입니다. `kiki-dive-0.6.0-windows-x64.zip`은 정식 릴리스 후 [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases)에서 제공됩니다. 그때까지는 `.\scripts\package-desktop.ps1`로 로컬에서 패키지를 생성하고, 나중에 내려받을 때는 같은 페이지의 `SHA256SUMS`로 SHA-256을 확인하세요.

1. ZIP이 공개되면 폴더 전체를 압축 해제하고 `kiki-dive.exe`를 실행합니다. 함께 제공되는 DLL과 `bin/` 폴더를 분리하지 마세요.
2. 설정 창을 닫아도 트레이에 남습니다. 완전히 종료하려면 트레이의 **종료**를 사용합니다.

---

## 첫 작업과 이어받기

- **키 없이 확인**: **실행 및 단축키**에서 로컬 제어 서비스가 온라인인지 확인하고, **모양 및 안내 → 동작 안내 미리보기**로 클릭이나 입력 없이 HUD를 확인합니다.
- **첫 작업**: **일반 대화**에서 모델 서비스(OpenAI, Anthropic, Gemini, Ollama 또는 DeepSeek 등 호환 엔드포인트)를 추가하고 도구와 이미지를 지원하는 모델을 선택해 연결을 테스트합니다. 빈 메모장을 열고 "메모장을 클릭해 끝에 `hello world`를 입력하고 Ctrl+A를 누르세요. 저장하지 마세요"라고 보냅니다. 채팅 응답이 아니라 메모장의 실제 선택 영역을 확인하세요.
- **이어받기와 반환**: "`AI 1`을 쓰고 5초 기다린 뒤 새 줄에 `AI 2`를 쓰세요"라고 지시합니다. 첫 줄이 나오면 바로 `Alt+T`를 누르고 직접 `ME`를 입력한 뒤, 기다리던 시간이 지나면 다시 `Alt+T`를 누릅니다. 결과는 `AI 1`, `ME`, `AI 2` 순서여야 합니다.
- **긴급 정지**: 기본 설정에서 `Esc`를 연속 두 번 누르거나 `Ctrl+Alt+Shift+Backspace`를 누릅니다. 음성으로 "멈춰"라고 말하면 현재 작업만 종료됩니다. 마우스 이동 시 자동 일시 정지는 선택이며 기본적으로 꺼져 있습니다.

---

## CLI와 MCP(개발자용)

`kikidive` CLI는 별도 바이너리이며 데스크톱 ZIP에 포함되지 않습니다. Rust 1.97 이상이 필요합니다.

```sh
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
./target/release/kikidive doctor --json
./target/release/kikidive mcp --print-config
```

stdio 서버는 `kikidive mcp`이며 `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume`, `session_stop` 6개 데스크톱 도구를 제공합니다. 설정은 `~/.kikidive/deskdive.toml`과 `~/.kikidive/env`에 있으며 이전 `~/.config/deskdive/`도 호환을 위해 읽습니다. 자세한 내용은 [docs/configuration.md](../configuration.md)와 [docs/cli-and-tui.md](../cli-and-tui.md)를 참고하세요.

---

## 모델과 데이터

- **채팅**은 OpenAI, Anthropic, Gemini, Ollama 및 DeepSeek을 포함한 호환 엔드포인트를 지원합니다. 도구와 이미지를 지원하는 모델을 선택하세요.
- **SkyDive 실시간 연결**은 별도 경로이며 자체 접근 권한이 필요합니다. 채팅용 API 키로는 SkyDive를 사용할 수 없습니다.
- 호스팅 모델에는 스크린샷과 텍스트가 전송될 수 있습니다. 로컬 음성 인식과 합성에는 모델 파일이 필요하며, 클라우드 추론이 오프라인이 되는 것은 아닙니다.
- 이 데스크톱 버전(`0.6.0`)은 Windows x64를 대상으로 합니다. macOS Apple Silicon 빌드는 미리보기로 실행과 렌더링은 확인했지만 대화형 입력은 검증되지 않았고 Windows 화면 HUD가 없습니다. Linux 데스크톱 빌드는 제공하지 않으며 CLI와 데몬은 Windows, macOS, Linux에서 빌드할 수 있습니다.

---

## 문서와 커뮤니티

- **가이드**: [아키텍처](../architecture.md) · [설정](../configuration.md) · [CLI·MCP](../cli-and-tui.md) · [벤치마크와 한계](../benchmarks.md) · [macOS](../macos.md) · [Wayland/X11](../wayland.md)
- **프로젝트**: [저장소](https://github.com/X-T-E-R/kiki-dive) · [웹사이트](https://x-t-e-r.github.io/kiki-dive/) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md)
- **라이선스**: `MIT OR Apache-2.0`([NOTICE](../../NOTICE) 참고).

---

## 크레딧

Kiki Dive는 [DeskDive](https://github.com/lymvista/DeskDive)와 기타 업스트림 프로젝트를 기반으로 개발되었습니다. 타사 고지는 [NOTICE](../../NOTICE)를 참고하세요.
