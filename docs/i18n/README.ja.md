# Kiki Dive — 画面があるものすべてを操作する

<div align="center">

**次世代オープンソース CUA ・ オープンソース版 OpenAI Skydive 進化体。**  
**デスクトップ・ログイン済みブラウザ・Android 実機・リモート VM・MCP をひとつのエンジンで。**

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
  <a href="https://x-t-e-r.github.io/kiki-dive/docs/"><img alt="Docs" src="https://img.shields.io/badge/Docs-Interactive_Site-111214?style=flat-square"></a>
  <a href="https://github.com/X-T-E-R/kiki-dive/releases"><img alt="Desktop · Windows x64" src="https://img.shields.io/badge/Desktop-Windows_x64-D94626?style=flat-square"></a>
  <a href="../../LICENSE"><img alt="License: MIT OR Apache-2.0" src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-111214?style=flat-square"></a>
</p>

</div>

**Beyond OpenAI Skydive** — OpenAI Skydive が ChatGPT デスクトップ単体と単一ベンダーのモデルに閉ざされているのに対し、**Kiki Dive** は DeepSeek・OpenAI・Anthropic・Gemini・Ollama などの BYOK モデルと独立した SkyDive リアルタイム経路に対応し、Windows 4K デスクトップ、ログイン済み Ego ブラウザ、ADB 経由の Android 実機、リモートデスクトップ / VM、外部 MCP までひとつのエンジンで扱えます（Electron / WebView2 / VM サンドボックス不要）。

---

## 6 つの統合ターゲット（`crates/cua-targets`）

- **4K デスクトップ（`LocalDesktop`）**: すでに開いている Windows アプリをそのまま操作。連続点列 `stroke` 描画、`WDA_EXCLUDEFROMCAPTURE` を要求するライブ HUD（ダーツカーソル・軌跡・キー入力バブル）、`Alt+T` による同一ターン引き継ぎ・返却、`Esc` 2 回押し / `Ctrl+Alt+Shift+Backspace` による緊急停止に対応。
- **ログイン済みブラウザ（`EgoBrowser`）**: 既存の Ego Chromium セッションに直接接続し、再ログインなしで操作。
- **Android 実機（`AndroidPhone`）**: 公式 `adb` による画面取得・タップ・スワイプ・入力・キー操作。
- **リモート PC / UU Remote / VM（`RemoteDesktop` / `IsolatedSeat`）**: `kiki.cua.provider.v1` バスで制御。`HumanTakeover` や切断時は構造化拒否を返し、ローカル PC に誤クリックしません。
- **双方向 MCP（`ExternalMcp` + `kikidive mcp`）**: 外部 MCP サーバーをマウントできるほか、独立した単一ファイル CLI `kikidive mcp` で Claude Code / Cursor に 6 つのデスクトップツールを提供できます。

---

## クイックスタート・CLI / MCP

> 詳しいガイドとインタラクティブ演練場は **[公式サイト](https://x-t-e-r.github.io/kiki-dive/)** および **[ドキュメント](https://x-t-e-r.github.io/kiki-dive/docs/)** をご覧ください。

```powershell
# Windows x64 デスクトップ版をソースからパッケージ化（プレリリーススナップショット）
.\scripts\package-desktop.ps1

# 単一ファイル CLI & stdio MCP サーバーをビルド（Rust >= 1.97 / cargo）
cargo build --locked --no-default-features --release -p rust-cua --bin kikidive
.\target\release\kikidive.exe doctor --json
.\target\release\kikidive.exe mcp --print-config
```

- **12 CLI サブコマンド**: `run`, `daemon`, `mcp`, `history`, `doctor`, `bench`, `skydive`, `console`, `targets`, `observe`, `act`, `windows`
- **6 stdio MCP ツール**: `desktop_observe`, `desktop_act`, `overlay_annotate`, `session_status`, `session_resume`（読み取り専用確認）, `session_stop`
- **設定**: `~/.kikidive/deskdive.toml` と `~/.kikidive/env`（BYOK チャットキーでは OpenAI Skydive リアルタイム権限は付与されません）。

---

## プラットフォーム・ライセンス・クレジット

- **プラットフォーム**: Windows x64 が主力（デスクトップ UI ラベルは中国語、`voice-transcribe` / `sherpa-onnx` / `piper` 音声ランタイム同梱、音声モデルは必要時取得）。macOS Apple Silicon はプレビュー `.app`（起動・描画確認済み、画面 HUD 未搭載）。Linux はコア / CLI で X11・Wayland 対応。
- **ライセンス**: コアは `MIT OR Apache-2.0`、`crates/zenpi-embedded` は `MITNC-1.0`、`vendor/nsh` は `Apache-2.0`（[NOTICE](../../NOTICE)）。
- **クレジット**: [lymvista/DeskDive](https://github.com/lymvista/DeskDive) および [longbridge/nsh](https://github.com/longbridge/nsh) を基盤としています。
