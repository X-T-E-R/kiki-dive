<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="300">
</picture>

# DeskDive

**Controle de desktop open source em Rust nativo para Linux, macOS e Windows.**
**Qualquer modelo. Um único binário de ~10–14 MB. Execução direta e parada imediata.**

<sub>Atualizando da v0.3? Leia o <a href="https://github.com/lymvista/DeskDive/discussions">guia de atualização e arquitetura v0.4.0 em Discussions</a>.</sub>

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
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.4.1"><img alt="Release v0.4.1" src="https://img.shields.io/badge/release-v0.4.1-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="../../skills/deskdive/SKILL.md"><img alt="Works with Claude Code, Codex, OpenCode, Cursor" src="https://img.shields.io/badge/works%20with-Claude%20Code%20|%20Codex%20|%20OpenCode%20|%20Cursor-111214?style=flat-square"></a>
</p>

<img alt="DeskDive operando Google Chrome e Excalidraw ao vivo" src="../../assets/deskdive-demo.gif" width="880">

<sub>Captura real em X11 (Google Chrome + Excalidraw): HUD excluído dos quadros, card opcional `Confirm action?`, `Stop` em `10.74 ms` e `Cancel` em `15.89 ms`.</sub>

</div>

O DeskDive entrega observação rápida de tela, controle de ponteiro/teclado e overlays transparentes para qualquer modelo de IA (ou seu coding agent atual), sem Electron nem exigência de CUDA. As ações são executadas diretamente, sem pedir aprovação, e o atalho de parada interrompe tudo na hora. A pausa ao tocar no mouse ou teclado e a confirmação passo a passo são opcionais.

---

## Instalação

### Instalar e conectar pelo seu coding agent

Cole no Claude Code, Codex, OpenCode ou Cursor (ou use `npx skills add lymvista/DeskDive`):

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor>` without changing existing providers or environment variables.
```

### Instalação direta

```sh
# Linux ou macOS (builds Linux já incluem Wayland)
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh

# Pelo código-fonte (Rust 1.89+; adicione --features wayland no Linux)
cargo install --locked --git https://github.com/lymvista/DeskDive
```

```powershell
# Windows (PowerShell)
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

Os binários pré-compilados oficiais e o `SHA256SUMS` são publicados apenas no [GitHub Releases](https://github.com/lymvista/DeskDive/releases) e indexados em [lymvista.github.io/DeskDive](https://lymvista.github.io/DeskDive/). Sites de download de terceiros e pacotes mantidos pela comunidade não têm vínculo com o projeto e podem apontar para versões antigas; verifique os downloads contra o `SHA256SUMS` da release antes de executá-los.

<details>
<summary>Downloads diretos v0.4.1 e notas do primeiro uso</summary>

| Plataforma | Arquivo (`SHA256SUMS` ao lado) | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Ainda sem assinatura Authenticode; valide [`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/SHA256SUMS) e clique em **Mais informações -> Executar assim mesmo** se o SmartScreen aparecer.
- **macOS**: Remova a quarentena (`xattr -d com.apple.quarantine "$(command -v deskdive)"`) e libere Gravação de Tela e Acessibilidade. Veja [docs/macos.md](../macos.md).
- **Linux X11 / Wayland**: Inclui `--features wayland` com base `GLIBC 2.39` (Ubuntu 24.04). No KDE Plasma execute `deskdive register` uma vez. Veja [docs/wayland.md](../wayland.md).

</details>

---

## Escolha como usar

| Cenário | Comando inicial | O que entrega |
| --- | --- | --- |
| **Assistente independente** | `deskdive ui`<br>`deskdive run --text-only` | Assistente inicial de 3 passos, 7 idiomas de interface (inclui russo), console de terminal em 4 telas (`Live`, `Models`, `Activity`, `System`), gravação local opcional e sessões por voz ou texto. |
| **Ferramentas para agentes (MCP)** | `deskdive connect claude-code`<br><sub>Também: `codex`, `opencode`, `cursor`</sub> | Registra `deskdive mcp` sem tocar em outros provedores (6 ferramentas: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume`, `session_stop`). |
| **CLI para scripts e ACP local** | `deskdive doctor --json`<br>`deskdive uplink list` | 19 comandos com `--json` (inclui `record`) e uplinks ACP locais para `qwen`, `gemini`, `claude-agent-acp`, `codex-acp` e `qodercli`. |

Veja [docs/cli-and-tui.md](../cli-and-tui.md) e [docs/configuration.md](../configuration.md).

---

## Arquitetura

![Arquitetura em quatro camadas do DeskDive v0.4](../../assets/deskdive-how-it-works.png)

Quatro camadas diretas: pontos de entrada (`ui`, `cli`, `mcp`, `uplink`, HUD nativo), daemon residente com trava de segurança local, roteador de inferência com 5 papéis (`Speech`, `Brain`, `Decide`, `Motor`, `Verify`, apenas `Brain` obrigatório) e 4 backends unificados (`X11`, `Wayland`, `macOS`, `Windows`). Detalhes em [docs/architecture.md](../architecture.md) e na [nota de arquitetura v0.4.0](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/pt-br/).

---

## Segurança e privacidade

- **Execução direta**: Nenhuma ação pede permissão. Com `execution_mode = "step_confirm"` você aprova cada passo em um card local; se o card não puder ser exibido, o passo é recusado.
- **Parada instantânea**: Duplo `Escape` ou botão `Stop` no HUD.
- **Pausa opcional**: Ative `auto_yield` para pausar a automação ao mover o mouse ou pressionar uma tecla.
- **Exclusão do HUD**: O próprio overlay não aparece nas capturas.

---

## DeskDive vs OpenAI Skydive

![DeskDive v0.4 comparado ao OpenAI Skydive](../../assets/deskdive-benchmarks.png)

| Dimensão | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| **Licença** | `MIT OR Apache-2.0` | Proprietária |
| **Modelos** | Qualquer modelo em 5 papéis trocáveis | Somente modelos OpenAI |
| **Plataformas** | Linux (X11 e Wayland), macOS, Windows | App do ChatGPT para macOS e Windows (sem Linux) |
| **Distribuição e custo** | Binário único ~10–14 MB; $0 local ou suas chaves | ChatGPT Pro (`$100–$500/mês`) ou Business Premium (`$125/mês`); promo de 1 h/sem no Plus e Business Standard até 2 de janeiro de 2027 |
| **Interfaces** | TUI (7 idiomas), CLI de 19 comandos (`--json`), MCP, ACP local | UI desktop de consumo |

*Comparação atualizada em 20 de dezembro de 2026.*

---

## Verificado em 4 ambientes de desktop

| Ambiente | Tamanho | Medição principal | Limite atual |
| --- | --- | --- | --- |
| **Linux X11** | `13.8 MiB` | `5.74 ms` captura 1080p, `10.74 ms` Stop, `24.83 ms` Dexter | Workers GPU opcionais (apenas CUDA) |
| **Linux Wayland** | `13.8 MiB` | KWin `ScreenShot2` `21.24 ms`, Sway escala `1.0 <-> 1.5` | Cards Confirm/ACP recusados sem prova de origem física |
| **macOS Apple Silicon** | `10.2 MiB` | `5.57–10.63 ms p50` liberação de controle no Apple M4 | Remover quarentena e liberar permissões do sistema |
| **Windows 10/11** | `11.4 MiB` | HUD em camadas, recuperação da bandeja, início TUI em `~872 ms` | Multim monitor com DPI misto simultâneo pendente |

Metodologia completa e limites conhecidos em [docs/benchmarks.md](../benchmarks.md).

---

## Documentação e comunidade

- **Guias**: [Arquitetura](../architecture.md) · [Configuração (`v1` e migração `v0.3`)](../configuration.md) · [CLI, TUI e ACP](../cli-and-tui.md) · [Benchmarks e limites](../benchmarks.md) · [macOS](../macos.md) · [Wayland e X11](../wayland.md)
- **Web e índice IA**: [Website](https://lymvista.github.io/DeskDive/) · [Nota v0.4.0 (7 idiomas)](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/pt-br/) · [`llms.txt`](https://lymvista.github.io/DeskDive/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **Comunidade**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md) · [Política de assinatura de código](../../SECURITY.md#code-signing-policy) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)
