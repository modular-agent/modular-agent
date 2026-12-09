# Standard Modules of Modular Agent

[Modular Agent](https://github.com/modular-agent/modular-agent/tree/main/crates/modular-agent-core)

The optional **`structured-execution`** feature enables Run, For Each, Subflow
Return, finite-stream Collect, and the event operators (Debounce, Throttle, Sample,
Distinct Until Changed, Combine Latest, With Latest, Accumulate, and Buffer).
It also enables `modular-agent-core/structured-execution`. It is not part of the
default features or `test-utils`; macro type-alias support is available without it.

For Desktop and CLI, select this feature for `modular-agent-std` in ma-config, or
pass `--features modular-agent-std/structured-execution` to Cargo. Existing default
features remain selected unless you explicitly disable them. Without this feature,
patches retain new node definitions as unavailable, spec-only nodes, following the
existing missing-definition behavior. Those nodes cannot execute and are never
silently converted to legacy nodes.

See [examples and current wiring limits](../../examples/execution/README.md).

```sh
# Legacy behavior and feature-disabled registration
cargo test -p modular-agent-std --features test-utils --test main_test --test feature_test
# Execution, events, and feature-enabled registration
cargo test -p modular-agent-std --features test-utils,structured-execution --test execution_test --test events_test --test feature_test --test core_stream_compat_test
# Core enabled by another dependency, without the standard-library feature
cargo test -p modular-agent-std --features test-utils,modular-agent-core/structured-execution --test feature_test --test core_stream_compat_test
```
