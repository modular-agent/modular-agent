# JavaScript in the CLI and Desktop

Both apps bundle QuickJS. You can run patches without installing Node.js.
Leave `language` set to `javascript` in the advanced settings for Map, Filter and Script.

| Goal | Where to write code | How state works |
|---|---|---|
| Transform or filter values | Map or Filter → `expr` (Expression) | The expression evaluates `x` synchronously. State lasts for one stream. |
| Keep a running total across inputs | Script → `source` | Each module has its own `this` and sends values to named output ports. |
| Edit and run patches from an agent | MCP → `run_script` (Control) | Each call gets a fresh JavaScript environment with access to patches and channels through `ma`. |

## Process an array with Map and Filter

In Desktop, open [examples/streams](streams/README.md) as a workspace.
Run [standard/map-filter](streams/.modular_agent/patches/standard/map-filter.json)
and press **Unit Input** on the left. The display on the right should show **`[4,6]`**.

1. FromArray sends the items in `[1,2,3]` one at a time.
2. Map evaluates `x * 2` for each item, producing `2`, `4` and `6`.
3. Filter keeps the values that satisfy `x > 2`. Collect gathers them into an array.

Change Filter to `x > 6` and press the button again. Nothing passes the filter, so Collect emits `[]`.

You can run the same patch from the repository root with a release build of the CLI.

```sh
echo '[1,2,3]' | ./target/release/ma run --workspace examples/streams --json --drain 1s standard/map-filter
```

To return an object from Map, wrap the expression in parentheses, as in `({ value: x })`.
For multiple statements, use a block with a return value, such as `{ const y = x * 2; return y; }`.
Filter must return a boolean. Each value sent on its own starts a separate stream.
Use Script to keep state across streams.

## Keep a running total with Script

Run [standard/script](streams/.modular_agent/patches/standard/script.json).
Press the top button twice, then the bottom one. Watch `sum` change from **1** to **2** to **0**.

To build a simpler version that only emits the total, set `inputs` to `["add","reset"]`
and `outputs` to `["sum"]`. Enter the methods directly in `source`.

```js
start() {
    this.total = 0;
}

async process(port, value) {
    if (port === "reset") {
        this.total = 0;
    } else {
        this.total += value ?? 1;
    }
    await this.output("sum", this.total);
}
```

Script calls the required `process` method for each input. A button sends `null`,
so `value ?? 1` adds one. Use `await this.output(...)` to wait for delivery.
Script ignores the method's return value.

The optional `start` method runs at initialization and `stop` runs during normal shutdown.
A restart, configuration change, uncaught exception or interruption gives the module
a fresh instance. The patch does not store the total.

From the CLI, send two numbers on separate lines. Each run starts at zero and prints **2** and **5**.
In PowerShell, replace `printf '2\n3\n'` with `2, 3`.

```sh
printf '2\n3\n' | ./target/release/ma run --workspace examples/streams --json --drain 1s standard/script
```

## Control patches over MCP

Enable [Settings → MCP Server](../apps/desktop/README.md#mcp-server) in Desktop
or start the CLI server from the repository root.

```sh
./target/release/ma serve --workspace examples/streams --listen 127.0.0.1:8765
```

Connect your MCP client to `http://127.0.0.1:8765/mcp`. For Desktop, use the Bearer token
from Settings. For the CLI, set `MA_TOKEN` before starting the server and use its value
as the Bearer token. If you omit it on the loopback interface, the CLI accepts
unauthenticated requests. Connect only trusted clients.

Pass the following arguments to `run_script` to get the names of open patches in `result`.

```json
{"source":"(await ma.list_patches()).map(p => p.name)"}
```

In a test workspace, pass the full contents of [echo.js](control/echo.js) as `source`
and `{"name":"Control echo"}` as `input`. The script reads `input` as `x`.
It creates a patch, sends `hello` and `again`, and checks both replies.
On success, **`result.verified` is `true`**. The patch stays open after it stops,
so choose a different name for the next run.

Control can edit and run existing patches. It cannot change global settings or call
`run_script` recursively. JavaScript has no direct file or network API, but saving
patches and running modules can have side effects. Changes completed before an error
or timeout persist. Inspect `error` and `operations`, check running patches with
`list_patches` and use `stop_patch` if needed.

## Convert values and update nested data

| Input | JavaScript representation |
|---|---|
| Unit or a missing key | Unit becomes `null`. A missing key returns `undefined`. Use `x.name ?? "unset"` for a default. |
| Boolean, String, Number | `boolean`, `string`, `number` |
| Integer | Safe integers become `number`. Larger magnitudes become `bigint`, so use `x + 1n` to add one. |
| Array or Object | Read-only. Access individual fields as needed, for example `x.docs[0].title`. |
| Image, Tensor or Error | Pass the original value through unchanged. Images also expose `width` and `height`. |

Given `{"meta":{"active":false},"docs":[1,2]}`, return `update(x, ["meta", "active"], true)`
from Map. The result shares `docs` with the input and sets `active` to `true`.
The original input stays unchanged. Intermediate keys and array indices must exist.

New safe integers become Integer values. Fractions and negative zero become Number values.
A `bigint` must fit in a signed 64-bit integer. Results cannot contain non-finite numbers,
unsafe integer values of type `number`, `undefined`, functions, sparse arrays or circular
references. New arrays and objects can nest up to 64 levels deep.

## Troubleshooting

| Symptom | What to check |
|---|---|
| Configuration error for `language: missing` or `x +` | Open the saved patch, select `javascript` and correct the expression. The previous expression is not restored automatically. |
| Filter fails on `x % 2` | Return a boolean such as `x % 2 === 0`. An evaluation failure ends that stream and sends the error to `err`. |
| Map returns `Promise.resolve(x)` | Expressions run synchronously. Move asynchronous work to Script. |
| `await this.output("total", value)` fails | Check that `outputs` includes `total`. Uncaught exceptions go to `err`. Line numbers in `script.js` start at the first line of `source`. |
| Control cannot find a module definition | Use the full definition name from `ma.list_module_definitions()`. Short names do not work. |

The default Expression timeout is one second per evaluation. During normal shutdown,
Script allows up to one second for `stop`. Control defaults to 30,000 ms for `timeout_ms`
and 3,000 ms for `ma.wait_external_output`.
