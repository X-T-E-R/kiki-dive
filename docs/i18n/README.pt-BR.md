# Kiki Dive

<div align="center">

**Assistente de desktop com IA para Windows em que você pode assumir o controle.**
**Veja funcionando. Assuma por um passo. Devolva o controle.**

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
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Pre-release 0.6.0" src="https://img.shields.io/badge/pre--release-0.6.0-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20x64-555555?style=flat-square">
</p>

</div>

O Kiki Dive trabalha nos aplicativos que já estão abertos no seu PC. Acompanhe o ponteiro e as teclas, pressione `Alt+T` para fazer uma alteração você mesmo e pressione de novo para devolver o controle. Traga o seu próprio modelo. Não precisa de máquina virtual.

A interface do desktop usa rótulos em chinês. O modo padrão executa direto. Pressione `Esc` duas vezes para parada de emergência. Um modelo hospedado pode receber o conteúdo da tela e cobrar pelo uso.

---

## Status da versão e build (0.6.0)

Esta captura de código é uma **pré-versão (source snapshot) 0.6.0**: por enquanto, o caminho disponível é compilar a partir do código-fonte. O `kiki-dive-0.6.0-windows-x64.zip` será publicado em [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases) quando a versão sair; até lá, gere o pacote localmente com `.\scripts\package-desktop.ps1` e confira qualquer download futuro com o `SHA256SUMS` da mesma página.

1. Quando o ZIP for publicado, extraia a pasta inteira e execute `kiki-dive.exe`. Mantenha as DLLs que acompanham o executável e a pasta `bin/` juntas.
2. Fechar a janela de configurações mantém o app na bandeja do sistema; use **Sair** na bandeja para encerrar.

---

## Primeira tarefa e retomada

- **Sem chave primeiro**: em **Execução e atalhos**, confirme que o serviço local de controle está on-line e use **Aparência e avisos → Prévia dos indicadores** para ver o HUD sem clicar nem digitar.
- **Primeira tarefa**: em **Conversa geral**, adicione um serviço de modelo (OpenAI, Anthropic, Gemini, Ollama ou um endpoint compatível, incluindo DeepSeek), escolha um modelo com ferramentas e imagens e teste a conexão. Abra um Bloco de Notas vazio e envie: "clique no Bloco de Notas, digite `hello world` no final e pressione Ctrl+A sem salvar". Verifique a seleção real no Bloco de Notas, não a resposta do chat.
- **Assumir e devolver**: peça "escreva `AI 1`, espere 5 segundos e escreva `AI 2` em uma nova linha". Pressione `Alt+T` assim que a primeira linha aparecer, digite `ME` você mesmo e pressione `Alt+T` de novo depois da espera. O resultado deve ser `AI 1`, `ME`, `AI 2`, nessa ordem.
- **Parada de emergência**: nos padrões, pressione `Esc` duas vezes ou `Ctrl+Alt+Shift+Backspace`. Dizer "pare" por voz encerra apenas a tarefa atual. A pausa automática ao mover o mouse é opcional e fica desligada por padrão.

---

## CLI e MCP (para desenvolvedores)

A CLI `kikidive` é um binário separado e não vem no ZIP do desktop. Requer Rust 1.97 ou mais recente.

```sh
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
./target/release/kikidive doctor --json
./target/release/kikidive mcp --print-config
```

O servidor stdio é `kikidive mcp` e expõe seis ferramentas de desktop: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume` e `session_stop`. A configuração fica em `~/.kikidive/deskdive.toml` e `~/.kikidive/env` (o diretório legado `~/.config/deskdive/` continua sendo lido como compatibilidade). Veja [docs/configuration.md](../configuration.md) e [docs/cli-and-tui.md](../cli-and-tui.md).

---

## Modelos e dados

- O **chat** aceita OpenAI, Anthropic, Gemini, Ollama e endpoints compatíveis, incluindo DeepSeek; escolha um modelo com suporte a ferramentas e imagens.
- A **conexão em tempo real SkyDive** é uma rota separada com acesso próprio; uma chave de chat não dá acesso ao SkyDive.
- Um modelo hospedado pode receber capturas de tela e texto. Reconhecimento e síntese de voz locais exigem arquivos de modelo e não tornam a inferência na nuvem offline.
- Esta versão desktop (`0.6.0`) tem foco em Windows x64. A build para Apple Silicon do macOS é uma prévia: inicialização e renderização foram verificadas, a entrada interativa não, e não há o HUD de Windows. Não há build desktop anunciada para Linux; a CLI e o daemon compilam para Windows, macOS e Linux.

---

## Documentação e comunidade

- **Guias**: [Arquitetura](../architecture.md) · [Configuração](../configuration.md) · [CLI e MCP](../cli-and-tui.md) · [Benchmarks e limites](../benchmarks.md) · [macOS](../macos.md) · [Wayland e X11](../wayland.md)
- **Projeto**: [Repositório](https://github.com/X-T-E-R/kiki-dive) · [Site](https://x-t-e-r.github.io/kiki-dive/) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md)
- **Licença**: `MIT OR Apache-2.0` (veja [NOTICE](../../NOTICE)).

---

## Créditos

O Kiki Dive é construído sobre o [DeskDive](https://github.com/lymvista/DeskDive) e outros projetos upstream; consulte [NOTICE](../../NOTICE) para os avisos de terceiros.
