<div align="center">

<img alt="Modular Agent" width="150" height="150" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/crates/modular-agent-core/doc/images/Square150x150Logo.png">
<br/>
<br/>

<img alt="Modular Agent" width="343" height="60" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/apps/desktop/doc/images/modular_agent_title.svg">
<br>
<br>

![Developer Preview](https://img.shields.io/badge/Status-Developer_Preview-orange)
[![License](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE_APACHE-2.0)
[![Crates.io](https://img.shields.io/crates/v/modular-agent-core.svg)](https://crates.io/crates/modular-agent-core)
[![Documentation](https://docs.rs/modular-agent-core/badge.svg)](https://docs.rs/modular-agent-core)

![Tauri 2](https://img.shields.io/badge/Tauri_2-24C8D8?logo=tauri&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-DEA584?logo=rust&logoColor=white)
![Svelte 5](https://img.shields.io/badge/Svelte_5-FF3E00?logo=svelte&logoColor=white)
![Windows](https://img.shields.io/badge/-Windows-0078D4?logo=windows&logoColor=white)
![macOS](https://img.shields.io/badge/-macOS-000000?logo=apple&logoColor=white)
![Linux](https://img.shields.io/badge/-Linux-FCC624?logo=linux&logoColor=black)

[English](README.md) | [日本語](README_ja.md)

</div>

> [!WARNING]
> **0.37.0 には破壊的変更があります。** ストリームの実行モデルとモジュール API が変わり、リポジトリ外の既存の `custom_modules` は現在動作しません。
> 既存のパッチはコピーを作り、必要なモジュールと配線を確認してから実行してください。

モジュールをキャンバス上でつなぎ、入力した値を加工してリアルタイムに表示できます。

<div align="center">
<img alt="Workflow Editor" width="800" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/apps/desktop/doc/images/screenshot_editor.jpg">
</div>

Modular Agent は、シンセサイザーのモジュールを配線するようにモジュールを組み合わせてエージェントを作る、デスクトップアプリ + Rust フレームワークです。キャンバスにモジュールを置き、ポート同士を接続して Run スイッチを入れると、値がグラフをリアルタイムにストリームします。パッチは一度きりのスクリプトではなく、動き続けるパイプラインです。

## 仕組み

- **Patch** — JSON として保存されるワークフロー。モジュールの集合と、それらをつなぐ接続からなる
- **Module** — モジュール定義から作られる処理ユニット。名前付きの入出力ポートと config を持つ
- **Connection** — 出力ポートと入力ポートをつなぐ（docs では「ワイヤー」と表記）。特別なハンドル `config:<key>` を指定すると、値をモジュールの config に流し込める
- 値（`Value`）はグラフを非同期にストリームし、外部トリガごとに生成される `ModuleContext` が、モジュールをまたいで同一フローを識別する

実行中のパッチは、内蔵の [MCP サーバー](crates/modular-agent-core/README_ja.md#外部エージェントによる編集mcp-サーバー)を通じて、外部の AI エージェント（Claude Code など）からライブに参照・編集することもできます。

CLI と Desktop には JavaScript が組み込まれています。[JavaScript の使い方（英語）](examples/javascript.md)では、ストリームの変換、Script での状態の保持、MCP からのパッチ操作を試せます。

概念の詳細は [core README](crates/modular-agent-core/README_ja.md)、最初のパッチの作り方は[ドキュメントサイト](https://modular-agent.github.io/docs/ja/)を参照してください。

## クイックインストール

[Tauri の前提条件](https://v2.tauri.app/start/prerequisites/)（Rust、Node.js、各 OS のツールチェーン）を用意してください。
インストーラーはこのリポジトリの `main` を取得し、同梱のモジュールだけを使って Desktop または `ma` CLI をビルドします。
初回の Desktop ビルドには通常 20〜40 分と約 10 GB の空き容量が必要です。

macOS / Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/modular-agent/modular-agent/main/scripts/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://raw.githubusercontent.com/modular-agent/modular-agent/main/scripts/install.ps1 | iex
```

更新時は同じディレクトリで再実行します。以前に外部モジュールを選んだ場合は、既存のクローンを残し、
**別の空のディレクトリ**で上のコマンドを実行してください。以前の `ma-config.toml` は引き継がないでください。
詳細は [custom_modules の互換性](custom_modules/README.md)を参照してください。

## ドキュメント

> **Developer Preview** — ビルド済みバイナリはまだ提供されていません。docs ではソースからのビルド手順を案内しています。

- **[ドキュメントサイト](https://modular-agent.github.io/docs/ja/)** — [インストール](https://modular-agent.github.io/docs/ja/getting-started/installation/)、[はじめてのパッチ](https://modular-agent.github.io/docs/ja/getting-started/first-patch/)
- [デスクトップアプリ](apps/desktop) — ビジュアルパッチエディタ
- [`ma` CLI](apps/cli) — コマンドラインでパッチを実行
- [modular-agent-core](crates/modular-agent-core) — 組み込み可能なライブラリとしてのエンジン（[crates.io](https://crates.io/crates/modular-agent-core) / [docs.rs](https://docs.rs/modular-agent-core)）
- [tauri-plugin-modular-agent](crates/tauri-plugin-modular-agent) — 自作の Tauri アプリにエンジンを組み込む
- [モジュールライブラリ](#モジュールライブラリ)
- [CONTRIBUTING.md](CONTRIBUTING.md) / [GitHub Discussions](https://github.com/orgs/modular-agent/discussions)

## 構成

| Path | App / Crate | 説明 |
|---|---|---|
| [`apps/desktop`](apps/desktop) | `modular-agent-desktop` | ビジュアルワークフローエディタ（Tauri 2 + Svelte 5） |
| [`apps/cli`](apps/cli) | `modular-agent-cli` | `ma` コマンドラインパッチランナー |
| [`crates/modular-agent-core`](crates/modular-agent-core) | `modular-agent-core` | オーケストレーションエンジン、モジュールランタイム、パッチローダ |
| [`crates/modular-agent-macros`](crates/modular-agent-macros) | `modular-agent-macros` | `#[modular_agent]` 手続きマクロ |
| [`crates/modular-agent-std`](crates/modular-agent-std) | `modular-agent-std` | 標準ユーティリティモジュール |
| [`crates/modular-agent-javascript`](crates/modular-agent-javascript) | `modular-agent-javascript` | 組み込み JavaScript インタープリター |
| [`crates/modular-agent-llm`](crates/modular-agent-llm) | `modular-agent-llm` | OpenAI 互換の Chat Completions |
| [`crates/tauri-plugin-modular-agent`](crates/tauri-plugin-modular-agent) | `tauri-plugin-modular-agent` | Tauri プラグインブリッジ（Rust + guest-js） |
| [`tools/ma-config`](tools/ma-config) | `ma-config` | モジュール選択 / ビルド設定 TUI |

## モジュールライブラリ

Desktop と CLI は次のモジュールを同梱しています。

- [modular-agent-std](crates/modular-agent-std) でストリームを変換・分岐・集約し、JavaScript で処理を記述できます。
- [modular-agent-llm](crates/modular-agent-llm) で OpenAI または互換サーバーの Chat Completions を利用できます。

## コントリビューション

- ⭐ **スターで応援する** — プロジェクトを広めるのに役立ちます
- 🤝 PR 歓迎 — [CONTRIBUTING.md](CONTRIBUTING.md) を参照。質問やアイデアは [GitHub Discussions](https://github.com/orgs/modular-agent/discussions) へ

## License

このプロジェクトは [Apache License, Version 2.0](LICENSE_APACHE-2.0) の下でライセンスされています。
