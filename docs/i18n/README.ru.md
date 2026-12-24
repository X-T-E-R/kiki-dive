# Kiki Dive — Управляйте любым экраном

<div align="center">

**Открытый CUA нового поколения и открытая альтернатива OpenAI Skydive.**  
**Рабочий стол 4K, браузер с вашими сессиями, Android по ADB, удалённые ВМ и MCP в одном движке.**

<p>
  <a href="../../README.md">English</a> |
  <a href="../../README.zh-CN.md">简体中文</a> |
  <a href="README.ja.md">日本語</a> |
  <a href="README.ko.md">한국어</a> |
  <a href="README.es.md">Español</a> |
  <a href="README.pt-BR.md">Português</a> |
  Русский
</p>

<p>
  <a href="https://x-t-e-r.github.io/kiki-dive/docs/"><img alt="Docs" src="https://img.shields.io/badge/Docs-Interactive_Site-111214?style=flat-square"></a>
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Desktop · Windows x64" src="https://img.shields.io/badge/Desktop-Windows_x64-D94626?style=flat-square"></a>
  <a href="../../LICENSE"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
</p>

</div>

**Beyond OpenAI Skydive** — OpenAI Skydive привязан к закрытому клиенту ChatGPT на одном ПК. **Kiki Dive** полностью открыт, поддерживает любые модели (DeepSeek, OpenAI, Anthropic, Gemini, Ollama) наряду с независимым realtime-маршрутом SkyDive и управляет рабочим столом 4K, браузером Ego с активными сессиями, смартфонами Android по ADB, удалёнными ПК/ВМ и внешними MCP-серверами (без Electron, без WebView2 и без обязательной ВМ).

---

## Шесть единых поверхностей (`crates/cua-targets`)

- **Рабочий стол 4K (`LocalDesktop`)**: Работает в уже открытых программах Windows. Непрерывный примитив рисования `stroke`, живой HUD с запросом `WDA_EXCLUDEFROMCAPTURE` для чистых кадров модели, перехват и возврат в том же ходе по `Alt+T` и аппаратная аварийная остановка (`Esc` ×2 или `Ctrl+Alt+Shift+Backspace`).
- **Браузер с вашими сессиями (`EgoBrowser`)**: Прямое подключение к авторизованному Ego Chromium без повторных входов.
- **Смартфоны Android (`AndroidPhone`)**: Прямое управление через официальный `adb` (проверенные PNG-скриншоты, касания, свайпы, текст, клавиши).
- **Удалённые ПК, UU Remote и ВМ (`RemoteDesktop` / `IsolatedSeat`)**: Общая шина `kiki.cua.provider.v1` со структурированным отказом при `HumanTakeover` или обрыве связи и нулём случайных кликов по локальному ПК.
- **Двусторонний MCP (`ExternalMcp` + `kikidive mcp`)**: Подключает внешние MCP-серверы и предоставляет отдельный однофайловый `kikidive mcp` с 6 инструментами рабочего стола для Claude Code и Cursor.

---

## Быстрый старт и CLI / MCP

> См. **[интерактивный сайт](https://x-t-e-r.github.io/kiki-dive/ru/)** и **[полную документацию](https://x-t-e-r.github.io/kiki-dive/docs/)**.

```powershell
# Сборка настольного пакета Windows x64 (предварительная сборка из исходников)
.\scripts\package-desktop.ps1

# Сборка отдельного однофайлового CLI и stdio MCP-сервера (Rust >= 1.97 / cargo)
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

- **12 подкоманд CLI**: `run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`.
- **6 stdio MCP-инструментов**: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume` (только чтение), `session_stop`.
- **Конфигурация**: `~/.kikidive/deskdive.toml` и `~/.kikidive/env` (ключ BYOK-чата не даёт доступа к сервису OpenAI Skydive realtime).

---

## Платформы, лицензия и благодарности

- **Платформы**: Windows x64 — основная (подписи UI на китайском; локальный голосовой рантайм `voice-transcribe` / `sherpa-onnx` / `piper` в комплекте, модели загружаются по требованию). macOS Apple Silicon — предварительная сборка `.app` (без экранного HUD). Linux поддерживается в ядре/CLI (X11/Wayland).
- **Лицензия**: Ядро `MIT OR Apache-2.0`; `crates/zenpi-embedded` `MITNC-1.0`; `vendor/nsh` `Apache-2.0` ([NOTICE](../../NOTICE)).
- **Благодарности**: Построено на базе [lymvista/DeskDive](https://github.com/lymvista/DeskDive) и [longbridge/nsh](https://github.com/longbridge/nsh).
