# CLAUDE.md

See root CLAUDE.md for common module development patterns.

## Overview

The inventory test in `tests/main_test.rs` checks the standard modules registered with Core.

## Categories

| Category | Purpose | Key Modules |
| -------- | ------- | ---------- |
| Std/Array | Array operations | ArrayFirst, ArrayLength, ArrayNth, ArrayTake |
| Std/Data | Object operations | Get Value, Set Value, To Object, To JSON, From JSON |
| Std/Input | UI inputs | Unit/String/Integer/Boolean/Number/Text/Object Input |
| Std/Log | Operational logging (`ModuleLog` event) | Log |
| Std/Script | Stateful processing with named input and output ports | Script |
| Std/Stream | Stream generation, transformation, branching, aggregation and joins | FromArray, Map, Filter, Take, Distribute, Collect, Zip, Merge, CombineLatest |
| Std/String | Text operations | Template String, String Join, String Length Split |
| Std/Display | Debugging | Display Value, Debug Value |
| Std/Utils | Utilities | Counter |
| Std/UI | UI elements | Note, Router |

## Features

- `test-utils` enables the integration test harness and Core probes.
- `cargo test --locked -p modular-agent-std --test stream_operations` exercises stream patches without `test-utils`.

## Templates

Handlebars templates support a helper for JSON serialization.

- `{{to_json value}}` - JSON serialize

No-escape mode enabled by default.
