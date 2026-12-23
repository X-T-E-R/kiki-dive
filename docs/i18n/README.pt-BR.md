# Kiki Dive — Controle qualquer coisa com uma tela

<div align="center">

**CUA open-source de nova geração e alternativa aberta ao OpenAI Skydive.**  
**Desktops 4K, navegadores logados, celulares Android, máquinas remotas e MCP em um único motor.**

<p>
  <a href="../../README.md">English</a> |
  <a href="../../README.zh-CN.md">简体中文</a> |
  <a href="README.ja.md">日本語</a> |
  <a href="README.ko.md">한국어</a> |
  <a href="README.es.md">Español</a> |
  Português |
  <a href="README.ru.md">Русский</a>
</p>

<p>
  <a href="https://x-t-e-r.github.io/kiki-dive/docs/"><img alt="Docs" src="https://img.shields.io/badge/Docs-Interactive_Site-111214?style=flat-square"></a>
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Desktop 0.6.0" src="https://img.shields.io/badge/Desktop-0.6.0-D94626?style=flat-square"></a>
  <a href="../../LICENSE"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
</p>

</div>

**Beyond OpenAI Skydive** — Enquanto o OpenAI Skydive fica preso ao app do ChatGPT em um único PC, o **Kiki Dive** é aberto, aceita qualquer modelo (DeepSeek, OpenAI, Anthropic, Gemini, Ollama) além de uma rota independente SkyDive em tempo real, e controla desktops 4K, navegadores Ego já logados, Android via ADB, PCs remotos/VMs e servidores MCP externos (sem Electron, sem WebView2 e sem VM obrigatória).

---

## Seis superfícies unificadas (`crates/cua-targets`)

- **Desktop 4K (`LocalDesktop`)**: Trabalha direto nos apps abertos no Windows com traços contínuos `stroke`, HUD ao vivo solicitando `WDA_EXCLUDEFROMCAPTURE` para manter os quadros do modelo limpos, retomada no mesmo turno com `Alt+T` e parada de emergência (`Esc` ×2 ou `Ctrl+Alt+Shift+Backspace`).
- **Navegador logado (`EgoBrowser`)**: Conecta-se à sua sessão ativa do Ego Chromium sem logins repetidos nem scrapers frágeis.
- **Android real (`AndroidPhone`)**: Controle direto via `adb` oficial (captura PNG verificada, toque, deslize, texto e teclas).
- **PCs remotos, UU Remote e VMs (`RemoteDesktop` / `IsolatedSeat`)**: Barramento `kiki.cua.provider.v1` com recusa estruturada em `HumanTakeover` ou desconexão — nunca clica por engano no desktop local.
- **MCP bidirecional (`ExternalMcp` + `kikidive mcp`)**: Conecta servidores MCP externos e expõe `kikidive mcp` independente com 6 ferramentas de desktop para Claude Code e Cursor.

---

## Início rápido e CLI / MCP

> Explore o **[site interativo](https://x-t-e-r.github.io/kiki-dive/)** e a **[documentação completa](https://x-t-e-r.github.io/kiki-dive/docs/)**.

```powershell
# Empacotar o app desktop Windows x64 (snapshot de código pré-lançamento 0.6.0)
.\scripts\package-desktop.ps1

# Compilar a CLI independente e o servidor MCP stdio (Rust >= 1.97 / cargo)
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

- **12 subcomandos CLI**: `run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`.
- **6 ferramentas stdio MCP**: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume` (somente leitura), `session_stop`.
- **Configuração**: `~/.kikidive/deskdive.toml` e `~/.kikidive/env` (uma chave BYOK de chat não concede acesso ao serviço em tempo real OpenAI Skydive).

---

## Plataformas, licença e créditos

- **Plataformas (0.6.0)**: Windows x64 principal (UI desktop em chinês; runtime local de voz `voice-transcribe` / `sherpa-onnx` / `piper` incluso com modelos sob demanda). macOS Apple Silicon em prévia `.app` (sem HUD na tela). Linux suportado no núcleo/CLI (X11/Wayland).
- **Licença**: Núcleo `MIT OR Apache-2.0`; `crates/zenpi-embedded` `MITNC-1.0`; `vendor/nsh` `Apache-2.0` ([NOTICE](../../NOTICE)).
- **Créditos**: Construído sobre [lymvista/DeskDive](https://github.com/lymvista/DeskDive) e [longbridge/nsh](https://github.com/longbridge/nsh).
