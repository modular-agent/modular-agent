<div align="center">

<img alt="Modular Agent" width="150" height="150" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/crates/modular-agent-core/doc/images/Square150x150Logo.png">
<br/>

<img alt="modular-agent-core" height="40" src="https://raw.githubusercontent.com/modular-agent/modular-agent/main/crates/modular-agent-core/doc/images/modular_agent_core_title.svg">
<br/>
<br/>

![Language](https://img.shields.io/github/languages/top/modular-agent/modular-agent)
[![Crates.io](https://img.shields.io/crates/v/modular-agent-core.svg)](https://crates.io/crates/modular-agent-core)
[![Documentation](https://docs.rs/modular-agent-core/badge.svg)](https://docs.rs/modular-agent-core)
[![License](https://img.shields.io/crates/l/modular-agent-core.svg)](https://github.com/modular-agent/modular-agent#license)

[English](https://github.com/modular-agent/modular-agent/blob/main/crates/modular-agent-core/README.md) | [日本語](https://github.com/modular-agent/modular-agent/blob/main/crates/modular-agent-core/README_ja.md)

</div>

ストリームベースのメッセージオーケストレーションで、モジュールを組み合わせてエージェントを構築するための Rust フレームワークです。

## 概要

modular-agent-core は [Modular Agent](https://github.com/modular-agent/modular-agent) プロジェクトのオーケストレーションエンジンです。モジュールは **Patch** — JSON で定義される、接続されたモジュールのグラフ — として配線され、値はその中を非同期にストリームします。このクレートはランタイム（モジュールのライフサイクル、メッセージルーティング、パッチのロード）とモジュール定義用の `#[modular_agent]` マクロを提供します。依存関係を意図的に最小限に抑えており、CLI ツール、デスクトップアプリ、サーバーに組み込めます。

モジュールの実装は別クレートにあります: 同一リポジトリ内の [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std)（ユーティリティ）、および各自のリポジトリで増え続ける[モジュールライブラリ](https://github.com/modular-agent/modular-agent/blob/main/README_ja.md#モジュールライブラリ)群です。[Modular Agent デスクトップアプリ](https://github.com/modular-agent/modular-agent/tree/main/apps/desktop)は、このクレートの上に構築されたビジュアルエディタです。

## インストール

```toml
[dependencies]
modular-agent-core = "0.35"
```

デフォルト Feature を無効にする場合:

```toml
[dependencies]
modular-agent-core = { version = "0.35", default-features = false }
```

## クイックスタート

```rust
use std::time::Duration;

use modular_agent_core::{
    ChannelKey, Error, ModularAgent, ModularAgentEvent, ModuleContext, Value,
};

#[tokio::main]
async fn main() -> Result<(), Error> {
    // 1. 初期化
    let ma = ModularAgent::init()?;
    ma.ready().await?;

    // 2. 出力をサブスクライブ（レースコンディション回避のため開始前に行う）
    let output = ChannelKey::global("output");
    let mut rx = ma.subscribe_to_event(move |envelope| {
        if let ModularAgentEvent::ChannelUpdated { channel, value } = envelope.event {
            if channel == output { return Some(value); }
        }
        None
    });

    // 3. Patch を読み込み・開始
    let patch_id = ma.open_patch_from_file("patch.json", None).await?;
    ma.start_patch(&patch_id).await?;

    // 4. 入力を送信・出力を受信
    ma.write_channel(&ChannelKey::global("input"), ModuleContext::new(), Value::string("hello"))
        .await;
    if let Some(value) = rx.recv().await {
        println!("Output: {:?}", value);
    }

    // 5. クリーンアップ
    ma.shutdown(Duration::from_secs(5)).await?;
    Ok(())
}
```

## 概念

### ModularAgent

`ModularAgent` はオーケストレータです。`init()` がバイナリに登録されたすべてのモジュール定義を収集し、`ready().await` でランタイムが起動します。パッチは `open_patch_from_file` で読み込み（プログラムからの構築も可能）、`start_patch` / `stop_patch` で制御します。`write_channel` でチャネルに値を書き込み、`subscribe_to_event` でエンジンが emit するすべてのイベント（チャネルの更新、モジュールエラー、構造変更）を観測し、`shutdown(timeout)` でランタイムを終了します。`shutdown` は実行中のパッチを停止し、タスクの完了を待ち、MCP 接続を閉じ、タイムアウトを超えると `Error::ShutdownTimeout` を返します。`quit()` はテストや簡易用途向けに残っています。

### 定義（Definition）とスペック（Spec）

**`ModuleDefinition`** は `#[modular_agent]` マクロが生成・登録する設計図です: kind、title、description、category、UI ヒント、ポート一覧、config spec（各 config キーの型とデフォルト値）。**`ModuleSpec`** はパッチ内の定義のインスタンス 1 つです: id、定義を参照する `def_name`、そのインスタンスのポートと config 値、位置などのエディタメタデータ。

モジュールには id が 2 つあります。パッチファイルの `id` は**ノード id** です: 保存と読み込みをまたいで変わらず、connections はこれを参照します。読み込んだパッチに追加したモジュールには、ランダムな 16 桁の hex のノード id が付きます。手で書いた id はそのまま使われます。読み込んだパッチの `id` は**実行時 id** です: プロセス内で一意で、読み込みのたびに振り直され、ノード id は `node_id` に入ります。`PatchSpec::to_json` はファイルの形で書き出します。

古い定義に対して書かれたパッチを開くと、`reconcile_spec()` が各 spec を移行します: 欠けている config キーは現在のデフォルト値で埋められ、定義に存在しなくなったキーは `_` 接頭辞にリネームされ（モジュールは `new()` の中で一度だけ読み取れるため lazy migration が可能。その後は取り除かれる）、ポートと config spec は現在の定義で上書きされます。

### Patch の JSON 形式

パッチは `modules` と `connections` を持つ JSON ファイルです。以下は外部入力を外部出力へそのまま流す [`examples/patches/echo.json`](https://github.com/modular-agent/modular-agent/blob/main/crates/modular-agent-core/examples/patches/echo.json) です:

```jsonc
{
  "id": "echo",
  "name": "Echo",
  "modules": [
    {
      "id": "in", // ノード id。読み込みをまたいで変わらず、connections から参照される
      "def_name": "modular_agent_core::channel_module::ExternalChannelInModule",
      "outputs": ["value"], // このモジュールの出力ポート
      "configs": { "name": "input" } // このインスタンスの config 値
    },
    {
      "id": "out",
      "def_name": "modular_agent_core::channel_module::ExternalChannelOutModule",
      "inputs": ["value"], // このモジュールの入力ポート
      "configs": { "name": "output" }
    }
  ],
  "connections": [
    {
      "source": "in", // 送信元モジュール id
      "source_handle": "value", // 送信元の出力ポート
      "target": "out", // 送信先モジュール id
      "target_handle": "value" // 送信先の入力ポート
    }
  ]
}
```

### ポートと `config:` ハンドル

接続は通常入力ポートを指しますが、`target_handle` を `config:<key>` の形にすると、値は送信先の **config** に流し込まれます — config 値を静的に設定する代わりに、グラフが実行時に計算できるということです。たとえば String Join モジュールに区切り文字を与える場合:

```json
{
  "source": "sep_input",
  "source_handle": "value",
  "target": "join",
  "target_handle": "config:sep"
}
```

### Value

`Value` は接続を流れる値の型です。複製時には大きなデータを `Arc` で共有し、配列とオブジェクトには永続コレクションを使います。Core の `value_array!` と `value_object!` で、それぞれ `ValueArray` と `ValueObject` を作れます。

| 変種 | 内容 |
| --- | --- |
| `Unit` | 空の値。トリガ信号として使う |
| `Boolean` | `bool` |
| `Integer` | `i64` |
| `Number` | `f64` |
| `String` | UTF-8 文字列 |
| `Image` | 画像データ（`image` feature） |
| `Array` | 値の順序付き配列 |
| `Object` | 文字列キーの値マップ |
| `Tensor` | `f32` テンソル。埋め込みなどに |
| `Error` | 値として運ばれる `Error` |

### ModuleContext

外部入力ごとに生成される `ModuleContext` は、値と一緒にモジュール間を移動します。フローを識別する ID、変数、キャンセル用の `CancellationToken`、中断後も終了通知を届けるためのフラグを保持します。

### 組み込みのチャネルモジュール

4 つの組み込みモジュールが、モジュールネットワークと外の世界を橋渡しします:

| モジュール | タイトル | 役割 |
| --- | --- | --- |
| `ExternalChannelInModule` | `ExtIn->` | 入口: プロセス全体のチャネル `name` に書き込まれた値を出力する（`write_channel()` や同名の `->ExtOut` から） |
| `ExternalChannelOutModule` | `->ExtOut` | 出口: 受け取った値をプロセス全体のチャネル `name` に書き込む（`ModularAgentEvent::ChannelUpdated` が emit される） |
| `LocalChannelInModule` | `LocalIn->` | `ExtIn->` と同じ。ただしチャネルはそのパッチの中だけで共有される |
| `LocalChannelOutModule` | `->LocalOut` | `->ExtOut` と同じ。ただしチャネルはそのパッチの中だけで共有される |

### 登録の仕組み

`#[modular_agent]` マクロは各定義をリンク時に [inventory](https://crates.io/crates/inventory) クレートへ登録し、`ModularAgent::init()` がそれらをすべて収集します。モジュール crate をリンクするだけで（`use` 1 つで十分）そのモジュールが使えるようになります。ここから 1 つの制約が生じます: **依存グラフの中に modular-agent-core はちょうど 1 コピーだけ**存在しなければなりません。2 コピーあると inventory のレジストリが 2 つに分裂し、片方に登録されたモジュールはもう片方から見えなくなります — モジュール crate は同じ core に依存する必要があります（Modular Agent workspace ではパス依存で実現）。

## モジュールを書く

`#[modular_agent]` マクロを付けた struct を定義し、`AsModule` を実装します:

```rust
use modular_agent_core::{
    ModuleContext, ModuleData, Error, ModuleSpec, Value, AsModule, ModularAgent,
    async_trait, modular_agent,
};

/// Repeats the input string.
///
/// # Ports
/// - Input `input`: String to repeat
/// - Output `output`: The repeated string
///
/// # Configuration
/// - `count`: Number of repetitions
#[modular_agent(
    title = "Repeat",
    category = "Example",
    inputs = ["input"],
    outputs = ["output"],
    integer_config(name = "count", default = 2),
)]
struct RepeatModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for RepeatModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self, Error> {
        Ok(Self { data: ModuleData::new(ma, id, spec) })
    }

    async fn process(
        &mut self,
        ctx: ModuleContext,
        _port: String,
        value: Value,
    ) -> Result<(), Error> {
        let count = self.configs()?.get_integer_or("count", 2);
        let out = value.as_str().unwrap_or_default().repeat(count as usize);
        self.output(ctx, "output".into(), Value::string(out)).await
    }
}
```

- struct の `///` doc コメントが定義の `description` になり、デスクトップアプリで markdown としてレンダリングされます — ワークフローを配線する人に向けて書いてください。
- config マクロ: `string_config`、`integer_config`、`number_config`、`boolean_config`、`text_config`、`object_config`、`array_config`。
- 任意のライフサイクルメソッド: `start()`、`stop()`、一緒に起動されたモジュールがすべて入力を受け取れるようになってから呼ばれる `patch_started()`（起動時の値はここで出す）、および実行時の config 変更に反応する `configs_changed()`。

参照実装: in-tree の [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std)、独立したモジュール crate の例として [SlackPostModule](https://github.com/modular-agent/modular-agent-slack/blob/main/src/modules.rs)。

## パッチを実行する

同梱の CLI example は、stdin/stdout を指定した外部チャンネルにつないでパッチを実行します（デフォルトの `file` feature が必要）:

```bash
cargo run --example cli -- examples/patches/echo.json -i input -o output
```

実用には、このクレートの上に構築されたパッチランナー [`ma` CLI](https://github.com/modular-agent/modular-agent/tree/main/apps/cli) があります:

```bash
echo "Hello" | ma run ./patch.json
ma serve --workspace ./my-workspace --listen 127.0.0.1:8080
```

## ワークスペース

`workspace` feature を有効にすると、ホストはワークスペースからパッチを動かせます。ワークスペースは `.modular_agent/` を持つ任意のディレクトリで、その中に `settings.json`（グローバル config、内蔵 MCP サーバーの設定、自動起動するパッチ）と `patches/` を置きます。設定は階層になっています: ユーザーの `~/.modular_agent/settings.json` がすべてのワークスペースの土台になり、ワークスペース自身の `settings.json` がそれをキー単位で上書きし、ホストがコマンドラインから受け取った設定がその両方を上書きします。デスクトップアプリと `ma serve` の両方がこれを使うので、エディタで組んだワークスペースをそのままサーバーとして動かせます。

```rust
use modular_agent_core::user_config_dir;
use modular_agent_core::workspace::{OpenOptions, Workspace};

let ws = Workspace::open(
    "./my-workspace",
    OpenOptions {
        // ユーザーの設定ディレクトリ: `$MA_CONFIG_DIR`、なければ `~/.modular_agent`。
        // `None` ならユーザー設定なしでワークスペースを開く。
        config_dir: user_config_dir(),
        // コマンドラインからの設定（`Settings::from_arg`）。なければ None。
        overrides: None,
    },
)?;
// グローバル config の値の `${VAR}` はここで環境変数から展開される。適用できない
// 項目（未知のモジュールやキー、未定義の変数）は警告として返り、扱いはホストが決める。
for warning in ws.apply_global_configs(&ma) {
    eprintln!("{warning}");
}
// 失敗はパッチごとに返り、残りのパッチは起動を続ける。
for (name, err) in ws.auto_start(&ma).await {
    eprintln!("{name}: {err}");
}
```

## Feature Flags

| Feature           | デフォルト | 説明                                                  |
| ----------------- | ---------- | ----------------------------------------------------- |
| `file`            | 有効       | Patch のファイル読み込みサポート                      |
| `image`           | 有効       | photon-rs による画像処理                              |
| `mcp-server`      | 無効       | 内蔵 MCP サーバー（`file` を含む）                    |
| `workspace`       | 無効       | ワークスペースのディレクトリ: `.modular_agent/` 内の階層化された settings.json と patches/（`file` を含む） |
| `test-utils`      | 無効       | テストユーティリティ                                  |

## 外部エージェントによる編集（MCP サーバー）

`mcp-server` feature を有効にすると、ホストアプリケーションは実行中の `ModularAgent` を MCP エンドポイントとして公開でき、Claude Code などの外部 AI エージェントが自然言語からモジュール定義の参照、パッチの構築・編集、実行中フローの動作確認を行えるようになります。

```toml
modular-agent-core = { version = "0.35", features = ["mcp-server"] }
```

```rust
use modular_agent_core::mcp_server::{McpServerConfig, mcp_router};

// /mcp で streamable HTTP を提供する Router。listener はホストが持つ。
let (router, handle) = mcp_router(
    ma.clone(),
    McpServerConfig {
        // save_patch ツールの保存先ルート。None なら保存不可。
        patches_dir: Some("/path/to/patches".into()),
        // 必須の Bearer トークン。None なら認証なし。
        token: Some("secret".into()),
        // loopback 以外で待ち受けるときに受け付ける Host ヘッダ。
        allowed_hosts: vec![],
    },
);
let listener = tokio::net::TcpListener::bind("127.0.0.1:8765").await?;
let shutdown = CancellationToken::new();
let server = tokio::spawn(
    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown.clone().cancelled_owned())
        .into_future(),
);
// ... MCP のセッションを先に止めてから HTTP サーバを止める:
handle.stop().await;
shutdown.cancel();
server.await??;
```

Claude Code からの接続:

```bash
claude mcp add --transport http modular-agent http://127.0.0.1:8765/mcp \
    --header "Authorization: Bearer secret"
```

たとえば次のように依頼します:

> 外部チャネル input に書いた値を、そのまま外部チャネル output に送るパッチを作ってください。

サーバーは 17 の個別ツールと、複数の操作をまとめて実行できる `run_script` を公開します。

- **定義参照** — `list_module_definitions`、`get_module_definition`
- **パッチ CRUD** — `list_patches`、`create_patch`、`get_patch_spec`、`save_patch`
- **モジュール / 接続編集** — `add_module`、`update_module_spec`、`set_module_configs`、`remove_module`、`add_connection`、`remove_connection`
- **実行・検証** — `start_patch`、`stop_patch`、`write_channel`、`get_module_errors`、`get_external_outputs`

典型的なセッション: `list_module_definitions` でカタログを取得し、`create_patch` → `add_module` ×2 (ExternalChannelIn, ExternalChannelOut) → `add_connection` → `save_patch`。さらに `start_patch` で実行し、`write_channel` でテスト値を投入して `get_external_outputs` / `get_module_errors` をポーリングすれば、フローをエンドツーエンドで動作確認できます。両ポーリングツールは `latest_seq`（そのレスポンスで返した最後のレコードの seq）を返し、次の呼び出しで `since_seq` として渡すと新しいレコードだけを受け取れます。`dropped > 0` はイベントコレクタが broadcast ストリームに追いつけず、一部のイベントをキャプチャできなかったことを示します。なお、キャプチャバッファ自体は種別ごとに最新 200 レコードのみ保持するため、ポーリングが間に合わなかったレコードは `dropped` に反映されずに押し出されることがあります。構造変更は `ModularAgentEvent::PatchStructureChanged` を emit するため、ホスト（modular-agent-desktop など）は UI をライブ更新できます。

`mcp_router` は Router を作るだけで、listener はホストが持ち、どこで待ち受けるかもホストが決めます。`token` を設定した場合、すべてのリクエストに `Authorization: Bearer <token>` ヘッダーが必須で、ない場合は 401 で拒否されます。トークンなしでは認証がないため、loopback での待ち受けに留めてください。`Host` が loopback でも `allowed_hosts` にも無いリクエストは拒否されます（DNS rebinding 対策）。`modular-agent-desktop` では Settings → Core から `127.0.0.1` で公開し（トークンは自動生成）、`ma` では `--listen` で公開します。`ma` はトークンを `MA_TOKEN` から読み、loopback 以外での待ち受けにはこれを必須とします。

### JavaScript でパッチを操作する Control

CLI と Desktop では `run_script` を使って、1 回の MCP リクエストでパッチの編集と動作確認ができます。
独自のホストで使用する場合は、`InterpreterPurpose::Control` に対応するインタープリターを
`javascript` として登録してください。個別ツールは未登録でも使用できます。

例えば、新しいパッチを作成して仕様を取得するには、次の引数で `run_script` を呼び出します。

```json
{
  "source": "{ const patch = await ma.create_patch(x.name); return await patch.get_spec(); }",
  "input": {"name": "Demo"},
  "timeout_ms": 30000
}
```

`source` には JavaScript の式、または `return` を含むブロックを書きます。
`ma` はインポートせずに使えます。`x` は `input` の値で、既定値は `null` です。各操作は `await` で待ちます。

| 対象 | メソッド |
| --- | --- |
| `ma` | `create_patch(name)`、`list_patches()`、`get_patch(id)`、`list_module_definitions()`、`get_module_definition(name)` |
| パッチ | `get_spec()`、`get_modules()`、`add_module(name, configs?, layout?)`、`connect(source, output, target, input)`、`disconnect(source, output, target, input)`、`start()`、`stop()`、`save(name?)`、`get_errors(options?)` |
| モジュール | `update(changes)`、`set_configs(configs)`、`remove()` |
| `ma` のチャネル操作 | `write_channel(channel, value)`、`wait_external_output(channel, options?)`、`get_external_outputs(options?)` |

モジュール名には `ma.list_module_definitions()` に表示される `def_name`（例 `modular_agent_core::channel_module::ExternalChannelInModule`）をそのまま指定します。
`layout` には `x`、`y`、`width`、`height` を指定できます。`connect` と `disconnect` には同じパッチのモジュールを渡します。
パッチの `id`、`name`、`running` とモジュールの `id`、`patch_id`、`spec` は取得時点の値です。
別の呼び出しで作業を続けるときは、`patch.id` を返しておき、`await ma.get_patch(id)` で再取得します。
失敗は `try / catch` で処理できます。
既存パッチの編集や実行もできるため、信頼できるエージェントだけを接続してください。

`ma` は MCP 専用です。パッチ内の [Script モジュール](../../examples/javascript.md#keep-a-running-total-with-script) では、
`async process(port, value) { … }` を定義し、`await this.output(port, value)` で値を送信します。
`start()` と `stop()` も定義でき、入力間で共有する状態は `this` に保持できます。

[echo.js](../../examples/control/echo.js) の内容を `source` に、未使用のパッチ名を `input.name` に渡すと、
入出力モジュールを接続し、起動、2 件のメッセージの送受信と照合、停止までを実行します。

`await ma.wait_external_output(channel)` は今回の `run_script` の開始後に記録された次の出力を返します。
値は戻り値の `value` で取得できます。`since_seq` を省略するか `null` にすると、チャネルごとに読み取り位置を管理します。
同じチャネルで `Promise.all` を使って並行して待っても、呼び出し順に 1 件ずつ取得できます。
読み取り位置は取得に成功したときだけ進みます。

第 2 引数に `{since_seq: n}` を指定すると、順番を待たずに、そのチャネルの履歴に残っている
`seq > n` の最初の出力を取得できます。この再読は通常の読み取り位置を変更しません。
`timeout_ms`（既定 3,000 ミリ秒）には順番待ちの時間も含まれます。

応答の `result` は戻り値、`error` は未捕捉のエラー、`operations` は操作履歴です。
途中で失敗しても完了した変更は残ります。呼び出し全体の期限（既定 30 秒）やキャンセルで停止すると、
`finally` 内の処理も中断されることがあります。`list_patches` で状態を確認し、必要に応じて
`stop_patch` を呼び出してください。明示的にキャンセルした場合は応答が破棄されるため、
操作の状態をサーバーの INFO ログに記録します。

## ドキュメント

- API ドキュメント: [docs.rs/modular-agent-core](https://docs.rs/modular-agent-core)
- プロジェクトドキュメント: [modular-agent.github.io/docs](https://modular-agent.github.io/docs/ja/)

## 関連リポジトリ

### アプリケーション

- [modular-agent-desktop](https://github.com/modular-agent/modular-agent/tree/main/apps/desktop) - ビジュアル Patch エディタ (Tauri 2 + Svelte 5)
- [modular-agent-cli](https://github.com/modular-agent/modular-agent/tree/main/apps/cli) - `ma` コマンドラインパッチランナー

### In-tree モジュールライブラリ

- [modular-agent-std](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-std) - 標準ユーティリティモジュール

さらに多くのモジュールライブラリ — Web、メッセージング、メディア、データベース — が各自のリポジトリにあります。[全一覧](https://github.com/modular-agent/modular-agent/blob/main/README_ja.md#モジュールライブラリ)を参照してください。

### プラグイン

- [tauri-plugin-modular-agent](https://github.com/modular-agent/modular-agent/tree/main/crates/tauri-plugin-modular-agent) - Tauri プラグインブリッジ

## License

[Apache License, Version 2.0](https://github.com/modular-agent/modular-agent/blob/main/LICENSE_APACHE-2.0) の下でライセンスされています。
