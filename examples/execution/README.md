# Execution nodes: Desktop walkthrough

Open this directory as a Desktop workspace. The two patches do not start automatically.
Open a patch in the editor, use Fit View (bottom left) to see the entire graph,
and turn on Run patch (top right). Click inside an Object Input node's JSON field
and press Ctrl+Enter to send its current value, including when it is unchanged.
No API keys or external services are needed.

## Run policies

Open `run-policies`. Send A, B, C with Ctrl+Enter in their respective JSON fields,
in that order within three seconds. Each input feeds
four independent Run nodes. Their body paths are `Delay → Get Value → Subflow Return`.
Delay reads `delay_ms`: A waits 3000 ms, B 300 ms, C 900 ms.

| Policy | Expected successful results |
| --- | --- |
| sequential | `["A"]`, then `["B"]`, then `["C"]` |
| parallel (2) | Usually `["B"]`, `["C"]`, `["A"]` when sent quickly |
| latest | Only the latest request still running survives; quickly sending all three leaves `["C"]` |
| ignore_while_running | Requests sent while A runs are ignored; only `["A"]` |

The result Display shows the most recent array. The status Display shows the latest
event. Open Logs to inspect every state transition (`queued`, `started`, `completed`,
`cancelled`, `superseded`, `ignored`, `rejected`, `failed`) with request number and elapsed
milliseconds. Status delivery is best effort when its wire is full; log events are
emitted independently, so a slow status viewer cannot stall a job.

## For Each

Open `for-each`, start it, and send the array once. Two items run concurrently.
The log's `item_completed` events arrive B, C, A; the result is `["A","B","C"]`
because `order` defaults to `input`. Change `order` to `completion` and restart the
patch to obtain `["B","C","A"]`. An empty input array returns `[]`.

To try filtering, insert If before Get Value, set `cond` to `value != "B"`, and wire
only its `t` output to Get Value. The result becomes `["A","C"]`. An entirely filtered
input returns `[]`, since completion is explicit even when there are no values.

## Wiring and limits

- Ports use the same appearance and connection rules for values and streams.
  Stream items and completion remain distinct inside the engine.
- Run/For Each `body` must have one path ending in Subflow Return. Leave Return's
  `result` unconnected; connect the caller's `result` to Display instead.
- Item-wise transforms and filters work on the body path through core's default
  stream handling; Delay preserves ordering and completion explicitly. Branching,
  cycles, and missing Return are rejected. Operators whose stream lifetime is not
  implemented (such as legacy joins) reject stream input at runtime.
- Run snapshots policy/queue settings at start. For Each also snapshots concurrency,
  ordering, and limits. Restart after editing them or changing the body wiring.
- Delay snapshots its settings when each stream starts. `delay_path` must select a
  nonnegative integer in milliseconds. Its capacity defaults to 10 simultaneous
  streams; exceeding it fails explicitly. Increase it for larger parallel groups.
- Queues default to 32 waiting requests with `wait` admission. `reject` and
  `drop_oldest` are also supported. Result/item limits default to 1024.
- Stop the patch during a delay to cancel outstanding work. A failed item cancels
  the remaining For Each items; partial results are not published.
- Old patches retain their JSON format and Value behavior. To migrate Map/Collect
  manually, replace Map with For Each, connect the processing path to its `body`,
  replace Collect with Subflow Return, and move downstream connections to For Each
  `result`. Only migrate paths whose modules support Stream.

For local development, from `apps/desktop` run:

```sh
npm run tauri dev -- -- --workspace ../../examples/execution
```

The workspace path is relative to the launched executable's working directory;
an absolute path avoids ambiguity.

The same wiring, ordering, cancellation, filtering, queue admission, and reload
contracts are exercised headlessly with:

```sh
cargo test -p modular-agent-std --features test-utils --test execution_test
```
