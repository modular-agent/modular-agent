//! Event operators for plain values and managed streams.
//!
//! Plain values retain state in the module instance. Managed streams default to
//! independent state; `state_scope=instance` shares only values, never execution
//! capabilities. Stop clears both. Configuration is snapshotted per stream.
mod operators;
mod runtime;

use modular_agent_core::*;
use operators::*;
use runtime::{Engine, Operator};

/// The module adapter is shared through ordinary trait implementations.
/// Operator supplies the behavior; Engine supplies delivery and ownership.
struct EventModule<O: Operator> {
    data: ModuleData,
    engine: Engine<O>,
}

impl<O: Operator> HasModuleData for EventModule<O> {
    fn data(&self) -> &ModuleData {
        &self.data
    }
    fn mut_data(&mut self) -> &mut ModuleData {
        &mut self.data
    }
}

#[async_trait]
impl<O: Operator> AsModule for EventModule<O> {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let engine = Engine::<O>::new(&mut spec)?;
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            engine,
        })
    }
    fn configs_changed(&mut self) -> Result<()> {
        self.engine.configure(&mut self.data)?;
        self.emit_module_spec_updated();
        Ok(())
    }
    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        self.engine.process(&self.data, ctx, port, value).await
    }
    async fn process_stream(
        &mut self,
        ctx: ModuleContext,
        port: String,
        input: StreamInput,
    ) -> Result<()> {
        self.engine.stream(&self.data, ctx, port, input).await
    }
}

const CATEGORY: &str = "Std/Events";

/// Emits the latest value after a quiet interval. Success flushes the pending
/// value; failure/cancellation discards it. Plain values share an instance timer.
#[modular_agent(
    title = "Debounce",
    category = CATEGORY,
    inputs = ["value"],
    outputs = ["value"],
    string_config(name = "interval", default = "1s", description = "Positive quiet interval, e.g. 100ms"),
)]
type DebounceModule = EventModule<Debounce>;

/// Leading-only throttle. The first item opens a window; subsequent items in
/// that window are discarded. Unlike Throttle Time this has no waiting queue.
#[modular_agent(
    title = "Throttle",
    category = CATEGORY,
    inputs = ["value"],
    outputs = ["value"],
    string_config(name = "interval", default = "1s", description = "Positive suppression interval"),
)]
type ThrottleModule = EventModule<Throttle>;

/// Emits the latest changed value at sampling ticks. No final flush on end.
#[modular_agent(
    title = "Sample",
    category = CATEGORY,
    inputs = ["value"],
    outputs = ["value"],
    string_config(name = "interval", default = "1s", description = "Positive sampling interval"),
)]
type SampleModule = EventModule<Sample>;

/// Suppresses consecutive equal values using Value equality. Instance scope
/// retains the previous value across executions; plain values always use it.
#[modular_agent(
    title = "Distinct Until Changed",
    category = CATEGORY,
    inputs = ["value"],
    outputs = ["value"],
    string_config(name = "state_scope", default = "stream", description = "stream or instance; plain values always use instance state"),
)]
type DistinctUntilChangedModule = EventModule<Distinct>;

/// Emits a port-ordered array whenever any input changes after all have values.
/// Inputs 0..n-1 accept one stream each per execution. Output uses the triggering
/// context and carries identifier-only provenance for every retained input.
#[modular_agent(
    title = "Combine Latest",
    category = CATEGORY,
    inputs = ["0", "1"],
    outputs = ["value"],
    integer_config(name = "n", default = 2, description = "Total inputs, 2..64"),
    string_config(name = "state_scope", default = "stream", description = "stream or instance; plain values always use instance state"),
)]
type CombineLatestModule = EventModule<Combine>;

/// Samples auxiliary inputs 1..n-1 when the main value input arrives. Output is
/// [main, auxiliary 1, ...] with the main context; the main stream owns the end.
#[modular_agent(
    title = "With Latest",
    category = CATEGORY,
    inputs = ["value", "1"],
    outputs = ["value"],
    integer_config(name = "n", default = 2, description = "Total inputs including main, 2..64"),
    string_config(name = "state_scope", default = "stream", description = "stream or instance; plain values always use instance state"),
)]
type WithLatestModule = EventModule<WithLatest>;

/// Emits every updated accumulator, initially 0 for count/sum or [] for append.
/// Instance scope persists across executions; plain values always use instance
/// state. Append is bounded, sum rejects nonnumeric/nonfinite values and overflow.
#[modular_agent(
    title = "Accumulate",
    category = CATEGORY,
    inputs = ["value"],
    outputs = ["value"],
    string_config(name = "operation", default = "count", description = "count, sum, or append"),
    string_config(name = "state_scope", default = "stream", description = "stream or instance; plain values always use instance state"),
    integer_config(name = "capacity", default = 1024, description = "Maximum retained append values"),
)]
type AccumulateModule = EventModule<Accumulate>;

/// Emits nonempty arrays on count, interval from first buffered item, or flush.
/// A successful value-stream end flushes the remainder; auxiliary flush end does
/// not finish the value stream. Each batch uses its last value's context.
#[modular_agent(
    title = "Buffer",
    category = CATEGORY,
    inputs = ["value", "flush"],
    outputs = ["value"],
    integer_config(name = "count", default = 10, description = "Emit after this many values"),
    string_config(name = "interval", default = "", description = "Optional positive interval, e.g. 1s"),
    integer_config(name = "capacity", default = 1024, description = "Maximum retained values"),
)]
type BufferModule = EventModule<Buffer>;
