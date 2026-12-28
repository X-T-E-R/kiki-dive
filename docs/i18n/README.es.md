<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="300">
</picture>

# DeskDive

**Control de escritorio de código abierto en Rust nativo para Linux, macOS y Windows.**
**Cualquier modelo. Un solo binario de ~10–14 MB. Ejecución directa y parada inmediata.**

<sub>¿Actualizas desde v0.3? Lee la <a href="https://github.com/lymvista/DeskDive/discussions">guía de actualización y arquitectura v0.4.0 en Discussions</a>.</sub>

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
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.4.1"><img alt="Release v0.4.1" src="https://img.shields.io/badge/release-v0.4.1-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="../../skills/deskdive/SKILL.md"><img alt="Works with Claude Code, Codex, OpenCode, Cursor" src="https://img.shields.io/badge/works%20with-Claude%20Code%20|%20Codex%20|%20OpenCode%20|%20Cursor-111214?style=flat-square"></a>
</p>

<img alt="DeskDive operando Google Chrome y Excalidraw en vivo" src="../../assets/deskdive-demo.gif" width="880">

<sub>Captura real en X11 (Google Chrome + Excalidraw): HUD excluido de los fotogramas, tarjeta opcional `Confirm action?`, `Stop` en `10.74 ms` y `Cancel` en `15.89 ms`.</sub>

</div>

DeskDive ofrece a cualquier modelo de IA (o al agente de código que ya usas) observación rápida de pantalla, control de puntero y teclado, y superposiciones transparentes sin Electron ni requisito de CUDA. Las acciones se ejecutan directamente, sin pedir aprobación, y el atajo de parada lo detiene todo al instante. La pausa al tocar el ratón o el teclado y la confirmación paso a paso son opcionales.

---

## Instalación

### Instalar y conectar con tu agente de código

Pega esto en Claude Code, Codex, OpenCode o Cursor (o usa `npx skills add lymvista/DeskDive`):

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor>` without changing existing providers or environment variables.
```

### Instalación directa

```sh
# Linux o macOS (las compilaciones Linux incluyen Wayland)
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh

# Desde código fuente (Rust 1.89+; añade --features wayland en Linux)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

Los binarios precompilados oficiales y `SHA256SUMS` se publican únicamente en [GitHub Releases](https://github.com/lymvista/DeskDive/releases) y se indexan en [lymvista.github.io/DeskDive](https://lymvista.github.io/DeskDive/). Los sitios de descarga de terceros y los paquetes mantenidos por la comunidad no están afiliados y pueden apuntar a versiones anteriores; verifica las descargas contra el archivo `SHA256SUMS` del lanzamiento antes de ejecutarlas.

<details>
<summary>Descargas directas v0.4.1 y notas de primer inicio</summary>

| Plataforma | Archivo (`SHA256SUMS` junto al binario) | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Sin firma Authenticode aún; verifica [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/SHA256SUMS) y pulsa **Más información -> Ejecutar de todas formas** si aparece SmartScreen.
- **macOS**: Quita cuarentena (`xattr -d com.apple.quarantine "$(command -v deskdive)"`) y concede Grabación de pantalla y Accesibilidad. Ver [docs/macos.md](../macos.md).
- **Linux X11 / Wayland**: Incluye `--features wayland` con base `GLIBC 2.39` (Ubuntu 24.04). En KDE Plasma ejecuta `deskdive register` una vez. Ver [docs/wayland.md](../wayland.md).

</details>

---

## Elige tu entrada

| Caso de uso | Comando inicial | Qué incluye |
| --- | --- | --- |
| **Asistente independiente** | `deskdive ui`<br>`deskdive run --text-only` | Asistente inicial de 3 pasos, 7 idiomas de interfaz (incluye ruso), consola de terminal en 4 vistas (`Live`, `Models`, `Activity`, `System`), grabación local opcional y sesiones por voz o texto. |
| **Herramientas para agentes (MCP)** | `deskdive connect claude-code`<br><sub>También: `codex`, `opencode`, `cursor`</sub> | Registra `deskdive mcp` de forma no destructiva (6 herramientas: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume`, `session_stop`). |
| **CLI con scripts y ACP local** | `deskdive doctor --json`<br>`deskdive uplink list` | 19 comandos con `--json` (incluye `record`) y enlaces ACP locales para `qwen`, `gemini`, `claude-agent-acp`, `codex-acp` y `qodercli`. |

Consulta [docs/cli-and-tui.md](../cli-and-tui.md) y [docs/configuration.md](../configuration.md).

---

## Arquitectura

![Arquitectura de cuatro capas de DeskDive v0.4](../../assets/deskdive-how-it-works.png)

Cuatro capas limpias: puntos de entrada (`ui`, `cli`, `mcp`, `uplink`, HUD nativo), demonio residente con control local y compuerta de seguridad, enrutador de inferencia de 5 roles (`Speech`, `Brain`, `Decide`, `Motor`, `Verify`, solo `Brain` es obligatorio) y 4 backends unificados (`X11`, `Wayland`, `macOS`, `Windows`). Detalles en [docs/architecture.md](../architecture.md) y en la [nota de arquitectura v0.4.0](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/es/).

---

## Seguridad y privacidad

- **Ejecución directa**: Ninguna acción pide permiso. Con `execution_mode = "step_confirm"` apruebas cada paso en una tarjeta local; si la tarjeta no se puede mostrar, ese paso se rechaza.
- **Parada instantánea**: Doble `Escape` o botón `Stop` en el HUD.
- **Pausa opcional**: Activa `auto_yield` para pausar la automatización cuando muevas el ratón o pulses una tecla.
- **Exclusión del HUD**: El panel flotante no aparece en las capturas propias.

---

## DeskDive vs OpenAI Skydive

![DeskDive v0.4 comparado con OpenAI Skydive](../../assets/deskdive-benchmarks.png)

| Dimensión | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| **Licencia** | `MIT OR Apache-2.0` | Propietaria |
| **Modelos** | Cualquier modelo en 5 roles intercambiables | Solo modelos de OpenAI |
| **Plataformas** | Linux (X11 y Wayland), macOS, Windows | App de ChatGPT en macOS y Windows (sin Linux) |
| **Distribución y coste** | Binario único ~10–14 MB; $0 local o tus claves | ChatGPT Pro (`$100–$500/mes`) o Business Premium (`$125/mes`); promo de 1 h/sem en Plus y Business Standard hasta el 2 de enero de 2027 |
| **Interfaces** | TUI (7 idiomas), CLI de 19 comandos (`--json`), MCP, ACP local | UI de escritorio de consumo |

*Datos de comparación verificados el 20 de diciembre de 2026.*

---

## Verificado en 4 entornos de escritorio

| Entorno | Tamaño | Medición destacada | Límite actual |
| --- | --- | --- | --- |
| **Linux X11** | `13.8 MiB` | `5.74 ms` captura 1080p, `10.74 ms` Stop, `24.83 ms` Dexter | Workers GPU opcionales (solo CUDA) |
| **Linux Wayland** | `13.8 MiB` | KWin `ScreenShot2` `21.24 ms`, Sway escala `1.0 <-> 1.5` | Tarjetas Confirm/ACP rechazadas sin origen físico verificable |
| **macOS Apple Silicon** | `10.2 MiB` | `5.57–10.63 ms p50` liberación de control en Apple M4 | Quitar cuarentena y conceder permisos del sistema |
| **Windows 10/11** | `11.4 MiB` | HUD con capas, recuperación de bandeja, inicio TUI en `~872 ms` | Multim monitor con DPI mixto simultáneo pendiente |

Metodología completa y límites conocidos en [docs/benchmarks.md](../benchmarks.md).

---

## Documentación y comunidad

- **Guías**: [Arquitectura](../architecture.md) · [Configuración (`v1` y migración `v0.3`)](../configuration.md) · [CLI, TUI y ACP](../cli-and-tui.md) · [Benchmarks y límites](../benchmarks.md) · [macOS](../macos.md) · [Wayland y X11](../wayland.md)
- **Web e índice IA**: [Website](https://lymvista.github.io/DeskDive/) · [Nota v0.4.0 (7 idiomas)](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/es/) · [`llms.txt`](https://lymvista.github.io/DeskDive/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **Comunidad**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md) · [Política de firma de código](../../SECURITY.md#code-signing-policy) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)
