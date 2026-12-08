# CLAUDE.md

See root CLAUDE.md for common module development patterns.

## Overview

Standard utility modules library with 50+ modules for data manipulation, file I/O, timing, and templating.

## Categories

| Category | Purpose | Key Modules |
| -------- | ------- | ---------- |
| Std/Array | Array operations | Map, Collect, Collect Ok, ArrayFirst, ArrayLength, ZipToArray |
| Std/Data | Object operations | Get Value, Set Value, To JSON, From JSON, ZipToObject |
| Std/File | File I/O | Read/Write Text, JSON, JSONL, Glob, List Files, Watch Directory |
| Std/Input | UI inputs | String/Integer/Boolean/Number/Text/Object Input |
| Std/Log | Operational logging (`ModuleLog` event) | Log |
| Std/String | Text operations | Template String, String Join, String Length Split |
| Std/Time | Timing | Delay, Interval Timer, Schedule Timer, Throttle, On Start |
| Std/Filter | Conditional routing | If, Switch, Match |
| Std/Image | Image processing | Resize, Resample, Scale, IsBlank, IsChanged |
| Std/Sequence | Control flow | Sequence, Sync |
| Std/Display | Debugging | Display Value, Debug Value |
| Std/Utils | Utilities | Counter |
| Std/UI | UI elements | Note, Router |
| Std/YAML | YAML support | To YAML, From YAML |

## Features

- `image` (default) - Image processing modules (photon-rs)
- `yaml` (default) - YAML serialization (serde_yaml_ng)
- `watch` (default) - Directory watching (notify-debouncer-full)

## Key Patterns

### Map/Collect

Array iteration with context preservation:

```text
[Array] → Map → [Process Each] → Collect → [Continue]
```

Maintains map frames (index, length) through pipeline.

A module that fails for an item sends the error from its `err` output with the item's
map frame. Wired to the collecting module, it stands in for the item, which otherwise
never arrives and leaves the array incomplete:

- **Collect** keeps the error as a value in the item's position.
- **Collect Ok** drops it and emits the remaining items.

```text
[Array] → Map → [Process Each] ──value──→ Collect Ok → [Continue]
                              └──err───↗
```

Both keep the items that wait for the rest of their map in a core `FlowLocal`, filed
under the context with the map's own frame taken off. Maps under way at the same time,
and the inner maps of an outer map's items, are therefore collected side by side,
whatever order their items arrive in. A map that never completes stays until `ttl_sec`
(default 0: no expiry, since one item can take longer than any ttl) or `capacity` lets
it go.

A flow that goes through the same Map and collecting module again is filed in the same
place. An item of another length than the map waiting there discards that map and
starts a new one; a map of the same length cannot be told apart, so the items left
over end up in the new array. Telling them apart would take an id per map in the
frame, which is a change in core.

### Sync

Multi-input synchronization with two modes:

- **FIFO Mode**: Simple queues, first complete set outputs
- **Context Mode** (`use_ctx=true`): Groups by context key, handles interleaved inputs

```text
Sequence(n=2) → [Process1] → Sync → [Continue]
             → [Process2] ↗
```

A set waits for every port unless `timeout_sec` (seconds after its first value) or
`min_inputs` (ports that have a value) lets it go ahead earlier. The port of an input
that did not arrive then emits an error value in its place, so every output port emits
once per set. An input that arrives after its set went ahead is dropped in context
mode; in FIFO mode nothing tells it apart from the next set, which it starts.

In context mode the sets are a core `FlowLocal`. An incomplete set, and the mark of one
that went ahead, stay until `ttl_sec` (default 0: no expiry, since a branch can take
longer than any ttl) or `capacity` lets the flow go.

### ZipToArray / ZipToObject

Combine multiple inputs into single output:

- Configurable number of inputs (`n` config)
- FIFO or context-aware mode (`use_ctx`)
- In context mode the waiting values are a core `FlowLocal`, bounded by `capacity` and,
  when set, `ttl_sec` (default 0: no expiry, as for Sync)

For these two and Sync, set `ttl_sec` or a smaller `capacity` where large values such as
images can be left waiting in a patch that runs for long.

### Template

Handlebars templating with built-in helpers:

- `{{to_json value}}` - JSON serialize
- `{{to_yaml value}}` - YAML serialize (with yaml feature)

No-escape mode enabled by default.

## File Modules

All file modules support dual inputs:

- Direct value (string, path)
- Doc object with `path` field override

JSONL modules support streaming append operations.

## Time Formats

- Duration: "10ms", "5s", "2m", "1h", "3d"
- Cron: Standard cron syntax for Schedule Timer
