//! Stream operations. State belongs to one input stream or one pair of streams.
use std::collections::VecDeque;

use modular_agent_core::{
    AsModule, Error, ExpressionBinding, InterpreterConfig, ModularAgent, Module, ModuleContext,
    ModuleData, ModuleOutput, ModuleSpec, Result, SequenceWriter, StreamExpression, StreamReceiver,
    StreamStart, Value, ValueArray, async_trait, modular_agent,
};

mod joins;
pub use joins::MatchByKey;
use joins::{Input, Operation};

const CATEGORY: &str = "Std/Stream";
const VALUE: &str = "value";
const ARRAY: &str = "array";
const N: &str = "n";
const LANGUAGE: &str = "language";
const EXPR: &str = "expr";

/// Emit one stream per array, including an empty stream for an empty array.
#[modular_agent(title = "FromArray", category = CATEGORY, inputs = [ARRAY], outputs = [VALUE])]
struct FromArrayModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for FromArrayModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let Value::Array(items) = value else {
            return Err(Error::InvalidValue("FromArray expects an array".into()));
        };
        let mut output = self.open_sequence(ctx, VALUE).await?;
        for item in items {
            output.write(item).await?;
        }
        output.finish().await
    }
}

/// Transform one input stream without changing its boundaries. Return
/// `Ok(Some(value))` to emit a value or `Ok(None)` to skip it. Create a
/// fresh receiver in `open_stream` so the closure can keep per-stream state.
pub fn filter_map<F>(output: SequenceWriter, transform: F) -> Box<dyn StreamReceiver>
where
    F: FnMut(Value) -> Result<Option<Value>> + Send + 'static,
{
    Box::new(FilterMap { output, transform })
}

struct FilterMap<F> {
    output: SequenceWriter,
    transform: F,
}

#[async_trait]
impl<F> StreamReceiver for FilterMap<F>
where
    F: FnMut(Value) -> Result<Option<Value>> + Send + 'static,
{
    async fn write(&mut self, value: Value) -> Result<()> {
        if let Some(value) = (self.transform)(value)? {
            self.output.write(value).await?;
        }
        Ok(())
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        self.output.finish().await
    }
}

fn map_value(expr: &mut StreamExpression, value: Value) -> Result<Option<Value>> {
    expr.evaluate(value, None).map(Some)
}

fn filter_value(expr: &mut StreamExpression, value: Value) -> Result<Option<Value>> {
    match expr.evaluate(value.clone(), None)? {
        Value::Boolean(keep) => Ok(keep.then_some(value)),
        _ => Err(Error::InvalidValue(
            "Filter expression must return a boolean".into(),
        )),
    }
}

macro_rules! expression_module {
    ($(#[$doc:meta])* $module:ident, $title:literal, $default_expr:literal, $transform:ident) => {
        $(#[$doc])*
        #[modular_agent(
            title = $title,
            category = CATEGORY,
            inputs = [VALUE],
            outputs = [VALUE],
            string_config(name = LANGUAGE, default = "javascript", detail),
            text_config(name = EXPR, default = $default_expr),
        )]
        struct $module {
            data: ModuleData,
            binding: ExpressionBinding,
        }

        #[async_trait]
        impl AsModule for $module {
            fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
                let mut module = Self {
                    data: ModuleData::new(ma, id, spec),
                    binding: ExpressionBinding::default(),
                };
                // Keep a broken saved expression editable. The binding reports
                // its error on every new stream until the config is fixed.
                let _ = module.configs_changed();
                Ok(module)
            }

            fn configs_changed(&mut self) -> Result<()> {
                let configs = self.configs()?;
                let config = InterpreterConfig {
                    language: configs.get_string_or_default(LANGUAGE),
                    source: configs.get_string_or_default(EXPR),
                };
                self.binding.configure(&self.data.ma, &config)
            }

            fn config_error(&self) -> Option<&Error> {
                self.binding.error()
            }

            async fn open_stream(
                &mut self,
                start: StreamStart,
            ) -> Result<Option<Box<dyn StreamReceiver>>> {
                let mut expr = self.binding.start_stream(&start.ctx)?;
                let output = self.open_sequence(start.ctx, VALUE).await?;
                Ok(Some(filter_map(output, move |value| $transform(&mut expr, value))))
            }
        }
    };
}

expression_module!(
    /// Evaluate an expression for each input x and emit its result in order.
    MapModule,
    "Map",
    "x",
    map_value
);
expression_module!(
    /// Keep the original input x only when the expression returns true.
    /// A non-boolean result interrupts this stream and sends an error to err.
    FilterModule,
    "Filter",
    "true",
    filter_value
);

/// Emit the first n values of each stream. Close the output as soon as
/// the limit is reached, even when the input stays open.
#[modular_agent(
    title = "Take",
    category = CATEGORY,
    inputs = [VALUE],
    outputs = [VALUE],
    integer_config(name = N, default = 1),
)]
struct TakeModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for TakeModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        let n = usize::try_from(self.configs()?.get_integer(N)?)
            .map_err(|_| Error::InvalidConfig("n must be non-negative".into()))?;
        let output = self.open_sequence(start.ctx, VALUE).await?;
        Ok(Some(take(output, n).await?))
    }
}

/// Forward a prefix to an open output. A zero limit closes it immediately.
/// Keep consuming the rest of the input so other branches can progress.
pub async fn take(output: SequenceWriter, limit: usize) -> Result<Box<dyn StreamReceiver>> {
    let mut receiver = Take {
        output: Some(output),
        remaining: limit,
    };
    if limit == 0 {
        receiver.close().await?;
    }
    Ok(Box::new(receiver))
}

struct Take {
    output: Option<SequenceWriter>,
    remaining: usize,
}

impl Take {
    async fn close(&mut self) -> Result<()> {
        if let Some(output) = self.output.take() {
            output.finish().await?;
        }
        Ok(())
    }
}

#[async_trait]
impl StreamReceiver for Take {
    async fn write(&mut self, value: Value) -> Result<()> {
        if let Some(output) = &mut self.output {
            output.write(value).await?;
            self.remaining -= 1;
            if self.remaining == 0 {
                self.close().await?;
            }
        }
        Ok(())
    }

    async fn finish(mut self: Box<Self>) -> Result<()> {
        self.close().await
    }
}

/// Send values round-robin to n outputs (1 to 64), starting at port 0
/// for each stream. Unconnected ports still take their turn.
#[modular_agent(
    title = "Distribute",
    category = CATEGORY,
    inputs = [VALUE],
    outputs = ["0", "1"],
    integer_config(name = N, default = 2),
)]
struct DistributeModule {
    data: ModuleData,
}

impl DistributeModule {
    fn ports(spec: &ModuleSpec) -> Result<impl Iterator<Item = String> + use<>> {
        let n = spec
            .configs
            .as_ref()
            .ok_or(Error::NoConfig)?
            .get_integer(N)?;
        if !(1..=64).contains(&n) {
            return Err(Error::InvalidConfig("n must be between 1 and 64".into()));
        }
        Ok((0..n).map(|i| i.to_string()))
    }
}

#[async_trait]
impl AsModule for DistributeModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        spec.outputs = Some(Self::ports(&spec)?.collect());
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        self.data.spec.outputs = Some(Self::ports(&self.data.spec)?.collect());
        self.emit_module_spec_updated();
        Ok(())
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        let mut outputs = Vec::new();
        for port in Self::ports(&self.data.spec)? {
            outputs.push(self.open_sequence(start.ctx.clone(), port).await?);
        }
        Ok(Some(Box::new(Distribute { outputs, next: 0 })))
    }
}

struct Distribute {
    outputs: Vec<SequenceWriter>,
    next: usize,
}

#[async_trait]
impl StreamReceiver for Distribute {
    async fn write(&mut self, value: Value) -> Result<()> {
        self.outputs[self.next].write(value).await?;
        self.next = (self.next + 1) % self.outputs.len();
        Ok(())
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        for output in self.outputs {
            output.finish().await?;
        }
        Ok(())
    }
}

/// Emit one array per successfully completed stream, including empty streams.
#[modular_agent(title = "Collect", category = CATEGORY, inputs = [VALUE], outputs = [ARRAY])]
struct CollectModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for CollectModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn open_stream(&mut self, start: StreamStart) -> Result<Option<Box<dyn StreamReceiver>>> {
        Ok(Some(Box::new(Collect {
            ma: self.data.ma.clone(),
            id: self.data.id.clone(),
            ctx: start.ctx,
            items: ValueArray::new(),
        })))
    }
}

struct Collect {
    ma: ModularAgent,
    id: String,
    ctx: ModuleContext,
    items: ValueArray,
}

#[async_trait]
impl StreamReceiver for Collect {
    async fn write(&mut self, value: Value) -> Result<()> {
        self.items.push_back(value);
        Ok(())
    }

    async fn finish(self: Box<Self>) -> Result<()> {
        self.ma
            .send_module_out(self.id, self.ctx, ARRAY.into(), Value::array(self.items))
            .await
    }
}

// Pair the nth starts on the two ports, regardless of wire or flow. Only
// the first start opens an output. Its peer stays in the opposite FIFO
// even if the output closes before that peer starts.
macro_rules! join_module {
    ($module:ident, $title:literal, $operation:expr) => {
        #[modular_agent(title = $title, category = CATEGORY, inputs = ["left", "right"], outputs = [VALUE])]
        struct $module {
            data: ModuleData,
            waiting: [VecDeque<Input>; 2],
        }

        #[async_trait]
        impl AsModule for $module {
            fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
                Ok(Self {
                    data: ModuleData::new(ma, id, spec),
                    waiting: Default::default(),
                })
            }

            async fn open_stream(
                &mut self,
                start: StreamStart,
            ) -> Result<Option<Box<dyn StreamReceiver>>> {
                let side = joins::side(&start.port)?;
                let input = match self.waiting[side].pop_front() {
                    Some(peer) => peer,
                    None => {
                        // A blocked output opening can be interrupted. Reserve
                        // the peer first so cancellation cannot shift later pairs.
                        let (input, peer) = Input::pair(side);
                        self.waiting[1 - side].push_back(peer);
                        let output = self.open_sequence(start.ctx, VALUE).await?;
                        input.begin(output, $operation);
                        input
                    }
                };
                Ok(Some(Box::new(input)))
            }

            async fn stop(&mut self) -> Result<()> {
                self.waiting = Default::default();
                Ok(())
            }
        }
    };
}

join_module!(ZipModule, "Zip", Operation::Zip(Default::default()));
join_module!(MergeModule, "Merge", Operation::Merge);
join_module!(
    CombineLatestModule,
    "CombineLatest",
    Operation::CombineLatest(Default::default())
);
