<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="../../assets/deskdive-logo-dark.png">
  <source media="(prefers-color-scheme: light)" srcset="../../assets/deskdive-logo-light.png">
  <img alt="DeskDive" src="../../assets/deskdive-logo-light.png" width="300">
</picture>

# DeskDive

**Linux・macOS・Windows 向けのネイティブ Rust 製オープンソース・デスクトップ操作基盤。**
**任意のモデルに対応。単一 ~10–14 MB バイナリ。操作は直接実行、停止は即時。**

<sub>v0.3 からのアップグレードは <a href="https://github.com/lymvista/DeskDive/discussions">Discussions の v0.4.0 アップグレード・アーキテクチャ案内</a>をご覧ください。</sub>

<p>
  <a href="../../README.md">English</a> |
  <a href="../../README.zh-CN.md">简体中文</a> |
  日本語 |
  <a href="README.ko.md">한국어</a> |
  <a href="README.es.md">Español</a> |
  <a href="README.pt-BR.md">Português</a> |
  <a href="README.ru.md">Русский</a>
</p>

<p>
  <a href="https://github.com/lymvista/DeskDive/releases/tag/v0.4.1"><img alt="Release v0.4.1" src="https://img.shields.io/badge/release-v0.4.1-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Linux%20|%20macOS%20|%20Windows-555555?style=flat-square">
  <a href="../../skills/deskdive/SKILL.md"><img alt="Works with Claude Code, Codex, OpenCode, Cursor" src="https://img.shields.io/badge/works%20with-Claude%20Code%20|%20Codex%20|%20OpenCode%20|%20Cursor-111214?style=flat-square"></a>
</p>

<img alt="Google Chrome と Excalidraw を操作する DeskDive の実機デモ" src="../../assets/deskdive-demo.gif" width="880">

<sub>X11 実機キャプチャ（Google Chrome + Excalidraw）：HUD をフレームから除外し、`Confirm action?` カードは任意設定。`Stop` 応答 `10.74 ms`、`Cancel` 応答 `15.89 ms`。</sub>

</div>

DeskDive は、任意の AI モデル（または普段使いの Coding Agent）に、Electron や CUDA を必要としない高速なローカル画面取得・ポインタ／キーボード操作・クリックスルー HUD を提供します。操作は確認なしで直接実行され、停止ショートカットでいつでも即座に止められます。マウスやキーボードに触れたときの一時停止と、ステップごとの確認は任意の設定です。

---

## インストール

### Coding Agent から導入・接続する

Claude Code、Codex、OpenCode、Cursor に以下を貼り付けてください（`npx skills add lymvista/DeskDive` でも導入できます）。

```text
Read https://raw.githubusercontent.com/lymvista/DeskDive/main/skills/deskdive/SKILL.md and set up DeskDive for me. Install the binary, run `deskdive doctor --json`, and register it with `deskdive connect <claude-code|codex|opencode|cursor>` without changing existing providers or environment variables.
```

### 直接インストール

```sh
# Linux / macOS（Linux 版は Wayland 機能を同梱）
curl -fsSL https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.sh | sh

# ソースビルド（Rust 1.89+、Linux では --features wayland を指定可能）
cargo install --locked --git https://github.com/lymvista/DeskDive
```

```powershell
# Windows（PowerShell）
irm https://raw.githubusercontent.com/lymvista/DeskDive/main/scripts/install.ps1 | iex
```

公式のビルド済みバイナリと `SHA256SUMS` は [GitHub Releases](https://github.com/lymvista/DeskDive/releases) のみで公開され、[lymvista.github.io/DeskDive](https://lymvista.github.io/DeskDive/) に掲載されています。サードパーティのダウンロードサイトやコミュニティ管理のパッケージは非公式であり、古いリリースを指している場合があります。実行前に公式リリースの `SHA256SUMS` と照合してください。

<details>
<summary>v0.4.1 バイナリ直リンクと各プラットフォームの初回設定</summary>

| プラットフォーム | アーカイブ（`SHA256SUMS` 同梱） | Target triple |
| --- | --- | --- |
| Windows x64 | [`deskdive-x86_64-pc-windows-msvc.zip`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-pc-windows-msvc.zip) | `x86_64-pc-windows-msvc` |
| macOS Apple Silicon | [`deskdive-aarch64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-apple-darwin.tar.gz) | `aarch64-apple-darwin` |
| macOS Intel | [`deskdive-x86_64-apple-darwin.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-apple-darwin.tar.gz) | `x86_64-apple-darwin` |
| Linux x86_64 | [`deskdive-x86_64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-x86_64-unknown-linux-gnu.tar.gz) | `x86_64-unknown-linux-gnu` |
| Linux ARM64 | [`deskdive-aarch64-unknown-linux-gnu.tar.gz`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/deskdive-aarch64-unknown-linux-gnu.tar.gz) | `aarch64-unknown-linux-gnu` |

- **Windows**: Authenticode 署名前のため、[`SHA256SUMS`](https://github.com/lymvista/DeskDive/releases/download/v0.4.1/SHA256SUMS) を確認のうえ SmartScreen が表示された場合は「詳細情報 -> 実行」を選択してください。
- **macOS**: 検証後に `xattr -d com.apple.quarantine "$(command -v deskdive)"` を実行し、画面収録とアクセシビリティを許可してください。詳細は [docs/macos.md](../macos.md)。
- **Linux X11 / Wayland**: `--features wayland` を含み、Ubuntu 24.04（`GLIBC 2.39`）基準です。KDE Plasma は初回に `deskdive register` を実行してください。詳細は [docs/wayland.md](../wayland.md)。

</details>

---

## 使い方に合わせた入口

| 用途 | 開始コマンド | できること |
| --- | --- | --- |
| **単体デスクトップアシスタント** | `deskdive ui`<br>`deskdive run --text-only` | 3 ステップの初回ウィザード、7 言語 UI（ロシア語対応）、4 画面コンソール（Live / Models / Activity / System）、任意のローカル画面録画に対応。 |
| **Coding Agent への MCP 接続** | `deskdive connect claude-code`<br><sub>他: `codex`、`opencode`、`cursor`</sub> | `deskdive mcp` の 6 ツール（`desktop_observe`、`desktop_act`、`overlay_annotate`、`session_status`、`session_resume`、`session_stop`）を非破壊で登録。 |
| **スクリプト CLI・ローカル ACP** | `deskdive doctor --json`<br>`deskdive uplink list` | 19 コマンド（`record` を含む、すべて `--json` 対応）と、`qwen`、`gemini`、`claude-agent-acp`、`codex-acp`、`qodercli` などのローカル ACP 連携。 |

詳細は [docs/cli-and-tui.md](../cli-and-tui.md) と [docs/configuration.md](../configuration.md) を参照してください。

---

## アーキテクチャ概要

![DeskDive v0.4 の 4 層アーキテクチャ](../../assets/deskdive-how-it-works.png)

DeskDive は、入口層（`ui` / `cli` / `mcp` / `uplink` / ネイティブ HUD）、単一ライター常駐デーモンとローカル安全ゲート、5 ロール推論ルーター（`Speech` / `Brain` / `Decide` / `Motor` / `Verify`、`Brain` のみ必須）、統一された 4 プラットフォームバックエンド（`X11` / `Wayland` / `macOS` / `Windows`）の 4 層で構成されています。詳しくは [docs/architecture.md](../architecture.md) と [v0.4.0 設計ノート](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/ja/)をご覧ください。

---

## 安全性とプライバシー

- **既定は直接実行**: どの操作も許可を求めません。`execution_mode = "step_confirm"` にすると各ステップをローカルのカードで承認します。カードを表示できない環境では、そのステップは拒否されます。
- **緊急停止**: `Escape` 2 回押しまたは HUD の `Stop` で即座に停止します。
- **任意の一時停止**: `auto_yield` を有効にすると、マウス移動やキー入力で自動操作が一時停止します。
- **HUD 除外**: 自身のフローティング表示はキャプチャから除外されます。

---

## DeskDive vs OpenAI Skydive

![DeskDive v0.4 と OpenAI Skydive の比較](../../assets/deskdive-benchmarks.png)

| 項目 | DeskDive | OpenAI Skydive |
| --- | --- | --- |
| **ライセンス** | `MIT OR Apache-2.0` | プロプライエタリ |
| **モデル** | 5 ロール構成で任意モデル | OpenAI モデルのみ |
| **対応 OS** | Linux（X11 / Wayland）・macOS・Windows | macOS / Windows の ChatGPT アプリ（Linux 非対応） |
| **配布・費用** | ~10–14 MB 単一バイナリ、ローカル $0 または BYO キー | ChatGPT Pro（`$100–$500/月`）または Business Premium（`$125/月`）。Plus / Business Standard は 2027 年 1 月 2 日まで週 1 時間限定 |
| **連携形態** | TUI（7 言語）、19 コマンド CLI（`--json`）、MCP、ローカル ACP | コンシューマ向けデスクトップ UI |

*2026 年 12 月 20 日時点の比較です。*

---

## 4 環境での検証結果

| 環境 | バイナリサイズ | 主な計測値 | 現在の境界 |
| --- | --- | --- | --- |
| **Linux X11** | `13.8 MiB` | `5.74 ms` 1080p 取得、`10.74 ms` Stop 応答、`24.83 ms` Dexter | GPU Worker は任意（CUDA のみ） |
| **Linux Wayland** | `13.8 MiB` | KWin `ScreenShot2` `21.24 ms`、Sway `1.0 <-> 1.5` 動的スケール | ハードウェア由来未検証のため Confirm/ACP カードは拒否 |
| **macOS Apple Silicon** | `10.2 MiB` | Apple M4 で 5 ケースの操作解放 `5.57–10.63 ms p50` | quarantine 解除と画面収録・アクセシビリティ許可が必要 |
| **Windows 10/11** | `11.4 MiB` | レイヤード HUD・トレイ復旧・TUI から `~872 ms` で起動 | マルチモニタ同時混在 DPI は未検証 |

詳細な計測方法・Decider 比較・既知の制限は [docs/benchmarks.md](../benchmarks.md) にまとめています。

---

## ドキュメントとコミュニティ

- **ガイド**: [アーキテクチャ](../architecture.md) · [設定（`v1`・`v0.3` 移行）](../configuration.md) · [CLI・TUI・ACP](../cli-and-tui.md) · [ベンチマークと制限](../benchmarks.md) · [macOS](../macos.md) · [Wayland / X11](../wayland.md)
- **Web・AI インデックス**: [Website](https://lymvista.github.io/DeskDive/) · [v0.4.0 設計ノート（7 言語）](https://lymvista.github.io/DeskDive/notes/v0-4-architecture/ja/) · [`llms.txt`](https://lymvista.github.io/DeskDive/llms.txt) · [`SKILL.md`](../../skills/deskdive/SKILL.md)
- **コミュニティ**: [Discussions](https://github.com/lymvista/DeskDive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md) · [コード署名ポリシー](../../SECURITY.md#code-signing-policy) · [NOTICE](../../NOTICE) · [`MIT`](../../LICENSE-MIT) OR [`Apache-2.0`](../../LICENSE-APACHE)
