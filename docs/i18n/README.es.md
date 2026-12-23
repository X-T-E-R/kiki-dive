# Kiki Dive

<div align="center">

**Asistente de escritorio con IA para Windows al que puedes tomar el control.**
**Míralo trabajar. Toma el control un paso. Devuélvelo.**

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
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Pre-release 0.6.0" src="https://img.shields.io/badge/pre--release-0.6.0-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20x64-555555?style=flat-square">
</p>

</div>

Kiki Dive trabaja en las aplicaciones que ya tienes abiertas en tu PC. Sigue el puntero y las pulsaciones de teclado, pulsa `Alt+T` para hacer un cambio tú mismo y vuelve a pulsarlo para devolver el control. Usa tu propio modelo. No necesita máquina virtual.

La interfaz de escritorio usa etiquetas en chino. El modo predeterminado ejecuta las acciones directamente. Pulsa `Esc` dos veces para la parada de emergencia. Un modelo alojado puede recibir el contenido de la pantalla y cobrar por el uso.

---

## Estado de la versión y compilación (0.6.0)

Esta instantánea es una **pre-publicación (source snapshot) 0.6.0**: la vía disponible ahora es compilar desde el código fuente. El paquete `kiki-dive-0.6.0-windows-x64.zip` se publicará en [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases) cuando salga la versión; hasta entonces, genera el paquete localmente con `.\scripts\package-desktop.ps1` y verifica cualquier descarga futura con el `SHA256SUMS` de la misma página.

1. Cuando el ZIP esté publicado, extrae la carpeta completa y ejecuta `kiki-dive.exe`. No separes el EXE de sus DLL acompañantes ni de la carpeta `bin/`.
2. Cerrar la ventana de ajustes deja la aplicación en la bandeja del sistema; usa **Salir** en la bandeja para terminar.

---

## Primera tarea y toma de control

- **Sin clave primero**: en **Ejecución y atajos** comprueba que el servicio local de control esté en línea, y en **Apariencia y avisos → Vista previa de indicaciones** revisa el HUD sin hacer clic ni escribir.
- **Primera tarea**: en **Chat general** añade un servicio de modelo (OpenAI, Anthropic, Gemini, Ollama o un endpoint compatible, incluido DeepSeek), elige un modelo con herramientas e imágenes y prueba la conexión. Abre un Bloc de notas vacío y envía: «haz clic en el Bloc de notas, escribe `hello world` al final y pulsa Ctrl+A sin guardar». Comprueba la selección real en el Bloc de notas, no el mensaje del chat.
- **Toma y devolución**: pide «escribe `AI 1`, espera 5 segundos y escribe `AI 2` en una nueva línea». Pulsa `Alt+T` en cuanto aparezca la primera línea, escribe `ME` tú mismo y pulsa `Alt+T` de nuevo tras la espera. El resultado debe ser `AI 1`, `ME`, `AI 2` en orden.
- **Parada de emergencia**: con los valores predeterminados pulsa `Esc` dos veces seguidas o `Ctrl+Alt+Shift+Backspace`. Decir «detente» por voz solo termina la tarea actual. La pausa automática al mover el ratón es opcional y está desactivada por defecto.

---

## CLI y MCP (para desarrolladores)

La CLI `kikidive` es un binario aparte y no viene dentro del ZIP de escritorio. Requiere Rust ≥ 1.97.

```sh
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
./target/release/kikidive doctor --json
./target/release/kikidive mcp --print-config
```

El servidor stdio es `kikidive mcp` y expone seis herramientas de escritorio: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume` y `session_stop`. La configuración vive en `~/.kikidive/deskdive.toml` y `~/.kikidive/env`; el directorio `~/.config/deskdive/` se sigue leyendo como compatibilidad. Consulta [docs/configuration.md](../configuration.md) y [docs/cli-and-tui.md](../cli-and-tui.md).

---

## Modelos y datos

- El **chat** admite OpenAI, Anthropic, Gemini, Ollama y endpoints compatibles, incluido DeepSeek; elige un modelo con soporte de herramientas e imágenes.
- La **conexión en tiempo real SkyDive** es una ruta aparte con su propio acceso; una clave de chat no da acceso a SkyDive.
- Un modelo alojado puede recibir capturas de pantalla y texto. El reconocimiento y la síntesis de voz locales necesitan archivos de modelo y no hacen que la inferencia en la nube sea offline.
- Esta versión de escritorio (`0.6.0`) se centra en Windows x64. La compilación para Apple Silicon de macOS es una vista previa: se verificaron el arranque y el renderizado, no la entrada interactiva, y no incluye el HUD de Windows. No se anuncia compilación de escritorio para Linux; la CLI y el daemon se compilan para Windows, macOS y Linux.

---

## Documentación y comunidad

- **Guías**: [Arquitectura](../architecture.md) · [Configuración](../configuration.md) · [CLI y MCP](../cli-and-tui.md) · [Benchmarks y límites](../benchmarks.md) · [macOS](../macos.md) · [Wayland y X11](../wayland.md)
- **Proyecto**: [Repositorio](https://github.com/X-T-E-R/kiki-dive) · [Sitio web](https://x-t-e-r.github.io/kiki-dive/) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md)
- **Licencia**: `MIT OR Apache-2.0` (ver [NOTICE](../../NOTICE)).

---

## Créditos

Kiki Dive se construye sobre [DeskDive](https://github.com/lymvista/DeskDive) y otros proyectos upstream; consulta [NOTICE](../../NOTICE) para los avisos de terceros.
