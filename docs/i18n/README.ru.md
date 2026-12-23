# Kiki Dive

<div align="center">

**Настольный ИИ-помощник для Windows, у которого можно перехватить управление.**
**Смотрите за работой. Возьмите управление на один шаг. Верните его.**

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
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Pre-release 0.6.0" src="https://img.shields.io/badge/pre--release-0.6.0-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20x64-555555?style=flat-square">
</p>

</div>

Kiki Dive работает в приложениях, которые уже открыты на вашем ПК. Следите за указателем и нажатиями клавиш, нажмите `Alt+T`, чтобы внести свою правку, и нажмите снова, чтобы вернуть управление. Модель подключаете свою. Виртуальная машина не нужна.

Подписи интерфейса на китайском. По умолчанию действия выполняются сразу. Аварийная остановка — двойное нажатие `Esc`. Облачная модель может получать содержимое экрана, за использование может взиматься плата.

---

## Статус версии и сборка (0.6.0)

Этот снимок кода — **предварительная публикация (source snapshot) 0.6.0**: сейчас доступен путь сборки из исходников. Архив `kiki-dive-0.6.0-windows-x64.zip` будет опубликован в [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases) после выпуска версии; до этого соберите пакет локально командой `.\scripts\package-desktop.ps1`, а при будущей загрузке сверяйте SHA-256 с `SHA256SUMS` на той же странице.

1. Когда ZIP появится, распакуйте папку целиком и запустите `kiki-dive.exe`. Не отделяйте EXE от прилагаемых DLL и папки `bin/`.
2. Закрытие окна настроек оставляет приложение в трее; для полного выхода используйте **Выход** в трее.

---

## Первая задача и перехват управления

- **Сначала без ключа**: в разделе **Выполнение и горячие клавиши** проверьте, что локальная служба управления в сети, а затем в разделе **Внешний вид и подсказки → Просмотр подсказок** посмотрите HUD без клика и ввода.
- **Первая задача**: в разделе **Обычный чат** добавьте сервис модели (OpenAI, Anthropic, Gemini, Ollama или совместимый endpoint, включая DeepSeek), выберите модель с поддержкой инструментов и изображений и проверьте подключение. Откройте пустой Блокнот и отправьте: «нажми в Блокноте, введи `hello world` в конец и нажми Ctrl+A, не сохраняй». Проверяйте реальное выделение в Блокноте, а не ответ в чате.
- **Перехват и возврат**: попросите «напиши `AI 1`, подожди 5 секунд и напиши `AI 2` с новой строки». Как только появится первая строка, нажмите `Alt+T`, сами введите `ME` и после окончания ожидания снова нажмите `Alt+T`. Должно получиться по порядку: `AI 1`, `ME`, `AI 2`.
- **Аварийная остановка**: по умолчанию — двойное нажатие `Esc` или `Ctrl+Alt+Shift+Backspace`. Голосовое «стоп» завершает только текущую задачу. Автоматическая пауза при движении мыши необязательна и по умолчанию выключена.

---

## CLI и MCP (для разработчиков)

CLI `kikidive` — отдельный бинарник, он не входит в настольный ZIP. Требуется Rust 1.97 или новее.

```sh
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
./target/release/kikidive doctor --json
./target/release/kikidive mcp --print-config
```

stdio-сервер — `kikidive mcp`; он предоставляет шесть настольных инструментов: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume` и `session_stop`. Конфигурация хранится в `~/.kikidive/deskdive.toml` и `~/.kikidive/env` (старый каталог `~/.config/deskdive/` по-прежнему читается для совместимости). Подробнее см. [docs/configuration.md](../configuration.md) и [docs/cli-and-tui.md](../cli-and-tui.md).

---

## Модели и данные

- **Чат** поддерживает OpenAI, Anthropic, Gemini, Ollama и совместимые endpoint, включая DeepSeek; выбирайте модель с поддержкой инструментов и изображений.
- **Realtime-подключение SkyDive** — отдельный маршрут со своим доступом; ключ чата не даёт доступа к SkyDive.
- Облачная модель может получать снимки экрана и текст. Локальным распознаванию и синтезу речи нужны файлы моделей, и это не делает облачный вывод офлайн.
- Настольная версия (`0.6.0`) ориентирована на Windows x64. Сборка для Apple Silicon macOS — предварительная: запуск и отрисовка проверены, интерактивный ввод нет, а HUD для Windows отсутствует. Настольная сборка для Linux не заявлена; CLI и демон собираются для Windows, macOS и Linux.

---

## Документация и сообщество

- **Руководства**: [Архитектура](../architecture.md) · [Конфигурация](../configuration.md) · [CLI и MCP](../cli-and-tui.md) · [Бенчмарки и ограничения](../benchmarks.md) · [macOS](../macos.md) · [Wayland и X11](../wayland.md)
- **Проект**: [Репозиторий](https://github.com/X-T-E-R/kiki-dive) · [Сайт](https://x-t-e-r.github.io/kiki-dive/) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md)
- **Лицензия**: `MIT OR Apache-2.0` (см. [NOTICE](../../NOTICE)).

---

## Благодарности

Kiki Dive построен на основе [DeskDive](https://github.com/lymvista/DeskDive) и других upstream-проектов; уведомления третьих сторон см. в [NOTICE](../../NOTICE).
