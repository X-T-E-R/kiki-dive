# Kiki Dive

<div align="center">

**Windows で操作を引き継げるデスクトップ AI アシスタント。**
**見守り、途中で一手だけ自分で直し、また返す。**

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
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Pre-release 0.6.0" src="https://img.shields.io/badge/pre--release-0.6.0-D94E28?style=flat-square"></a>
  <a href="../../LICENSE-MIT"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/platform-Windows%20x64-555555?style=flat-square">
</p>

</div>

Kiki Dive は、PC ですでに開いているアプリの中で動きます。ポインターとキー操作を確認し、`Alt+T` で自分が一手変更し、もう一度押すと制御を返します。モデルはご自身で用意します。VM は不要です。

デスクトップ UI のラベルは中国語です。既定では直接実行します。緊急停止は `Esc` の 2 回押しです。ホスト型モデルは画面内容を受け取ることがあり、利用料がかかる場合があります。

---

## リリース状況とビルド（0.6.0）

本スナップショットは **0.6.0 のプレリリース（source snapshot）**であり、現時点で利用できる経路はソースコードからのビルドです。`kiki-dive-0.6.0-windows-x64.zip` は正式リリース後に [GitHub Releases](https://github.com/X-T-E-R/kiki-dive/releases) で公開されます。それまでは `.\scripts\package-desktop.ps1` でローカルにパッケージを生成し、将来ダウンロードする際は同じページの `SHA256SUMS` で SHA-256 を確認してください。

1. ZIP が公開されたら、フォルダごと展開して `kiki-dive.exe` を実行します。同梱の DLL と `bin/` は分離せずに一緒に置いてください。
2. 設定ウィンドウを閉じてもトレイに常駐します。終了はトレイの「終了」から行います。

---

## 最初のタスクと引き継ぎ

- **キー不要の確認**: 「実行とショートカット」でローカル制御サービスがオンラインであることを確認し、「外観とヒント → 操作ヒントの試写」でクリックや入力なしに HUD を確認できます。
- **最初のタスク**: 「汎用チャット」でモデルサービス（OpenAI、Anthropic、Gemini、Ollama、または DeepSeek を含む互換エンドポイント）を追加し、ツールと画像に対応したモデルを選んで接続をテストします。空のメモ帳を開き、「メモ帳をクリックし、末尾に `hello world` と入力して Ctrl+A を押す。保存はしない」と送信します。チャットの返答ではなく、メモ帳の実際の選択範囲を確認してください。
- **引き継ぎと返却**: 「`AI 1` と書き、5 秒待ってから改行して `AI 2` と書く」と指示します。1 行目が出たらすぐ `Alt+T` を押し、自分で `ME` と入力し、待ち時間が過ぎてからもう一度 `Alt+T` を押します。結果は `AI 1`、`ME`、`AI 2` の順になるはずです。
- **緊急停止**: 既定では `Esc` の 2 回押し、または `Ctrl+Alt+Shift+Backspace`。音声で「停止」と言うと現在のタスクだけが終わります。マウス移動時の自動一時停止は任意で、既定では無効です。

---

## CLI と MCP（開発者向け）

`kikidive` CLI は別バイナリで、デスクトップ版 ZIP には含まれません。Rust 1.97 以上が必要です。

```sh
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
./target/release/kikidive doctor --json
./target/release/kikidive mcp --print-config
```

stdio サーバーは `kikidive mcp` で、6 つのデスクトップツール（`desktop_observe`、`desktop_act`、`overlay_annotate`、`session_status`、`session_resume`、`session_stop`）を提供します。設定は `~/.kikidive/deskdive.toml` と `~/.kikidive/env` にあり、旧 `~/.config/deskdive/` も互換のため読み込まれます。詳細は [docs/configuration.md](../configuration.md) と [docs/cli-and-tui.md](../cli-and-tui.md) を参照してください。

---

## モデルとデータ

- **チャット**は OpenAI、Anthropic、Gemini、Ollama、および DeepSeek などの互換エンドポイントに対応します。ツールと画像に対応するモデルを選んでください。
- **SkyDive リアルタイム接続**は別ルートで独自のアクセスが必要です。チャット用 API キーでは SkyDive を使えません。
- ホスト型モデルにはスクリーンショットとテキストが送信される場合があります。ローカル音声認識・合成にはモデルファイルが必要で、クラウド推論がオフラインになるわけではありません。
- このデスクトップ版（`0.6.0`）は Windows x64 向けです。macOS Apple Silicon ビルドはプレビューで、起動と描画は確認済みですが対話入力は未検証で、Windows の画面 HUD はありません。Linux 向けのデスクトップビルドは提供していません。CLI とデーモンは Windows、macOS、Linux でビルドできます。

---

## ドキュメントとコミュニティ

- **ガイド**: [アーキテクチャ](../architecture.md) · [設定](../configuration.md) · [CLI・MCP](../cli-and-tui.md) · [ベンチマークと限界](../benchmarks.md) · [macOS](../macos.md) · [Wayland / X11](../wayland.md)
- **プロジェクト**: [リポジトリ](https://github.com/X-T-E-R/kiki-dive) · [公式サイト](https://x-t-e-r.github.io/kiki-dive/) · [Discussions](https://github.com/X-T-E-R/kiki-dive/discussions) · [CONTRIBUTING.md](../../CONTRIBUTING.md) · [GOVERNANCE.md](../../GOVERNANCE.md) · [CODE_OF_CONDUCT.md](../../CODE_OF_CONDUCT.md) · [SECURITY.md](../../SECURITY.md)
- **ライセンス**: `MIT OR Apache-2.0`（[NOTICE](../../NOTICE) を参照）。

---

## クレジット

Kiki Dive は [DeskDive](https://github.com/lymvista/DeskDive) およびその他のアップストリームプロジェクトに基づいて開発されています。第三者への帰属表示は [NOTICE](../../NOTICE) を参照してください。
