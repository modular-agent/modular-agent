# Stream examples

The eight patches in `standard` and `extra` run locally without API keys or external services.
None starts automatically.

## Try a patch in Desktop

Open `examples/streams` as a workspace. Start with [boundaries](.modular_agent/patches/standard/boundaries.json).
Run the patch and press **Unit Input** on the left. The note at the top explains what to try.
The **Display Value** modules on the right show the latest results. Open the log to see
multiple results in order. Editing an input field also sends its new value.

- **standard** contains three patches that work with a default build.
- **extra** contains five patches that use [six example modules](../../crates/modular-agent-std/src/stream_examples.rs).
  To enable both sets in the [Desktop development environment](../../apps/desktop/README.md), run the following commands from the repository root.

```sh
cd apps/desktop
npm run tauri -- dev --features modular-agent-std/stream-examples
```

To try the patches without opening Desktop, run the [integration tests](../../crates/modular-agent-std/tests/stream_patches.rs)
from the repository root. They load the saved JSON, simulate button presses and external inputs,
and print channel values and logs.

```sh
cargo test --locked -p modular-agent-std --features stream-examples --test stream_patches -- --nocapture --test-threads=1
```

## What to try

| Patch | Action | Expected result |
|---|---|---|
| 01 [boundaries](.modular_agent/patches/standard/boundaries.json) | Send `[1,2]`, then change the input to `[]`. | The top path treats the array as one item and emits `[[1,2]]`, then `[[]]`. The bottom path uses FromArray and emits `[1,2]`, then `[]`. |
| 02 [distribute](.modular_agent/patches/standard/distribute.json) | Send `["A","B","C"]`. | Output 0 gets `["A","C"]` and output 1 gets `["B"]`. Disconnecting output 1 leaves output 0 unchanged. |
| 03 [joins](.modular_agent/patches/standard/joins.json) | Send `[1,10,2,20,3]` to alternate items between the two inputs. | Zip emits `[[1,10],[2,20]]`. Merge follows arrival order. CombineLatest emits the latest pair on each update once both inputs have a value. |
| 04 [map-error](.modular_agent/patches/extra/map-error.json) | Press the top button, then the bottom, then the top again. | The first and last runs produce `[2,4,6]`. The string in `[1,2,"x"]` sends an error through `err` to Log. Collect discards the partial result `[2,4]`. |
| 05 [branches](.modular_agent/patches/extra/branches.json) | Send `[1,2,3,4]`. | Take(2) keeps `[1,2]` and the even-number filter keeps `[2,4]`. The shared Collect in the middle gathers the two streams separately. |
| 06 [match](.modular_agent/patches/extra/match.json) | Send requests with the top button, then replies with the bottom one. Repeat in reverse order. | Sending requests first produces `["B(x)","Sapporo"]` followed by `["A(x)","Kyoto"]`. Sending replies first reverses the order while preserving the pairs. |
| 07 [feedback](.modular_agent/patches/extra/feedback.json) | Press the three buttons from top to bottom. | The log shows `[1,2]`, then `[-1]` and `[1]`, then `[-2]` and `[]`. The feedback wire carries even an empty stream. |
| 08 [agent](.modular_agent/patches/extra/agent.json) | Send the questions, then complete pending requests in order `1 → 0 → 0`. | B gets the Sapporo forecast first. Only A asks a follow-up about Kyoto. Each conversation gets one final reply. |

### Step through two conversations

1. In `extra/agent`, press the top button once. The mock Inference module uses call ID `x` for both A and B. Wait for **Tool request** to show B.
2. Press the button to the left of **1**. The second pending request completes and the log shows `B → Snow in Sapporo`.
3. Press the button to the left of **0**. A asks about the chance of rain. The new tool request has ID `y`.
4. Press **0** again. The log shows `A → Sunny in Kyoto, 20% chance of rain`. The conversation history includes the Kyoto question, both calls and their results.

The numbers are zero-based positions in the current list of pending requests.
Stop and restart the patch to try again.

## Send input from the CLI

Run these commands from the repository root. Each line arrives on `input` as a separate
JSON value. The `--drain` option allows time for results after standard input closes.

```sh
cargo build --locked -p modular-agent-cli --features modular-agent-std/stream-examples
./target/debug/ma check examples/streams
echo '[1,2,3,4]' | ./target/debug/ma run --workspace examples/streams --json --drain 1s extra/branches
echo '[1,2,"x"]' | ./target/debug/ma run --workspace examples/streams --json --drain 1s extra/map-error
```

With a default build, run `ma check examples/streams/.modular_agent/patches/standard`.
Run one patch at a time when sending external input because the patches share channel names.

### Control the order and end of each stream

Values on different wires can arrive in any order. The integration tests control when
each input arrives and when each stream ends. To run the join example alone, use
`cargo test --locked -p modular-agent-std --test stream_patches -- joins --nocapture`.

- `boundaries` opens two streams on `single` in one flow and alternates writes. The `wrapped` channel receives `[1,2]` and `[10,20]`.
- `joins` opens streams on `left` and `right`. Zip closes when the right stream ends at 20. When 3 arrives on the left, Merge adds 3 and CombineLatest adds `[3,20]`.
- `extra::agent` also runs with an external `input` stream that stays open until both replies arrive. Sending a pending position to `finish` has the same effect as pressing its button.
- In `extra/branches`, the wire to Take uses the `wait` policy with capacity 2. When the queue fills up, the sender waits for space.
