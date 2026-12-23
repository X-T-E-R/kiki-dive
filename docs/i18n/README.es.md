# Kiki Dive — Controla cualquier cosa con pantalla

<div align="center">

**CUA open-source de nueva generación y alternativa abierta a OpenAI Skydive.**  
**Escritorios 4K, navegadores con sesión iniciada, teléfonos Android, máquinas remotas y MCP en un solo motor.**

<p>
  <a href="../../README.md">English</a> |
  <a href="../../README.zh-CN.md">简体中文</a> |
  <a href="README.ja.md">日本語</a> |
  <a href="README.ko.md">한국어</a> |
  Español |
  <a href="README.pt-BR.md">Português</a> |
  <a href="README.ru.md">Русский</a>
</p>

<p>
  <a href="https://x-t-e-r.github.io/kiki-dive/docs/"><img alt="Docs" src="https://img.shields.io/badge/Docs-Interactive_Site-111214?style=flat-square"></a>
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Desktop 0.6.0" src="https://img.shields.io/badge/Desktop-0.6.0-D94626?style=flat-square"></a>
  <a href="../../LICENSE"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
</p>

</div>

**Beyond OpenAI Skydive** — Mientras OpenAI Skydive queda encerrado dentro de la app de ChatGPT en un único equipo, **Kiki Dive** es de código abierto, te permite traer cualquier modelo (DeepSeek, OpenAI, Anthropic, Gemini, Ollama) junto con una ruta independiente en tiempo real de SkyDive, y controla escritorios 4K, navegadores Ego con sesión iniciada, teléfonos Android por ADB, escritorios remotos/VMs y herramientas MCP externas (sin Electron, sin WebView2 y sin VM obligatoria).

---

## Seis superficies unificadas (`crates/cua-targets`)

- **Escritorio 4K (`LocalDesktop`)**: Opera directamente en las apps abiertas en Windows. Incluye trazos continuos `stroke`, HUD en vivo con solicitud `WDA_EXCLUDEFROMCAPTURE` para mantener limpios los fotogramas del modelo, toma de control en el mismo turno con `Alt+T` y parada de emergencia (`Esc` ×2 o `Ctrl+Alt+Shift+Backspace`).
- **Navegador con sesión iniciada (`EgoBrowser`)**: Se conecta a tu sesión activa de Ego Chromium sin re-inicios de sesión ni scrapers frágiles.
- **Android real (`AndroidPhone`)**: Control directo por `adb` oficial (capturas PNG verificadas, toque, deslizamiento, texto y teclas).
- **PCs remotos, UU Remote y VMs (`RemoteDesktop` / `IsolatedSeat`)**: Bus `kiki.cua.provider.v1` con rechazo estructurado en `HumanTakeover` o desconexión y cero clics accidentales en el equipo local.
- **MCP bidireccional (`ExternalMcp` + `kikidive mcp`)**: Monta servidores MCP externos y ofrece `kikidive mcp` independiente con 6 herramientas de escritorio para Claude Code o Cursor.

---

## Inicio rápido y CLI / MCP

> Consulta el **[sitio interactivo](https://x-t-e-r.github.io/kiki-dive/)** y la **[documentación completa](https://x-t-e-r.github.io/kiki-dive/docs/)**.

```powershell
# Empaquetar la app de escritorio Windows x64 (instantánea fuente pre-release 0.6.0)
.\scripts\package-desktop.ps1

# Compilar la CLI independiente y el servidor MCP stdio (Rust >= 1.97 / cargo)
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

- **12 subcomandos CLI**: `run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`.
- **6 herramientas stdio MCP**: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume` (solo lectura), `session_stop`.
- **Configuración**: `~/.kikidive/deskdive.toml` y `~/.kikidive/env` (una clave BYOK de chat no concede acceso al servicio en tiempo real OpenAI Skydive).

---

## Plataformas, licencia y créditos

- **Plataformas (0.6.0)**: Windows x64 principal (etiquetas de UI en chino; runtime local de voz `voice-transcribe` / `sherpa-onnx` / `piper` incluido con modelos bajo demanda). macOS Apple Silicon en vista previa `.app` (sin HUD de escritorio). Linux soportado en núcleo/CLI (X11/Wayland).
- **Licencia**: Núcleo `MIT OR Apache-2.0`; `crates/zenpi-embedded` `MITNC-1.0`; `vendor/nsh` `Apache-2.0` ([NOTICE](../../NOTICE)).
- **Créditos**: Basado en [lymvista/DeskDive](https://github.com/lymvista/DeskDive) y [longbridge/nsh](https://github.com/longbridge/nsh).
