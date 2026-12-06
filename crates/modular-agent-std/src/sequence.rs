use std::collections::VecDeque;
use std::time::Duration;

use modular_agent_core::{
    AsModule, Error, FLOW_LOCAL_DEFAULT_CAPACITY, FLOW_LOCAL_DEFAULT_TTL_SECS, FlowLocal,
    ModularAgent, ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Result, Value, async_trait,
    modular_agent,
};

const CONFIG_TTL_SEC: &str = "ttl_sec";
const CONFIG_CAPACITY: &str = "capacity";

const CATEGORY: &str = "Std/Sequence";

const PORT_VALUE: &str = "value";

const CONFIG_N: &str = "n";
const CONFIG_USE_CTX: &str = "use_ctx";

/// Receives an input and emits it sequentially to the n outputs `0`..`n-1`.
#[modular_agent(
    title = "Sequence",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = ["0", "1"],
    integer_config(name = CONFIG_N, default = 2),
    hint(color=2),
)]
struct SequenceModule {
    data: ModuleData,
    n: usize,
}

impl SequenceModule {
    fn update_spec(spec: &mut ModuleSpec) -> Result<usize> {
        let mut n = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_integer_or(CONFIG_N, 2))
            .unwrap_or(2) as usize;
        if n < 1 {
            n = 1;
        }

        spec.outputs = Some((0..n).map(|i| i.to_string()).collect());

        Ok(n)
    }
}

#[async_trait]
impl AsModule for SequenceModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let n = Self::update_spec(&mut spec)?;
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data, n })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let n = Self::update_spec(&mut self.data.spec)?;
        let mut changed = false;
        if n != self.n {
            self.n = n;
            changed = true;
        }
        if changed {
            self.emit_module_spec_updated();
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        for i in 0..self.n {
            self.output(ctx.clone(), i.to_string(), value.clone())
                .await?;
        }
        Ok(())
    }
}

/// Receives inputs on the n ports `0`..`n-1` in any order and, once all are present,
/// emits them sequentially on the output ports of the same names.
#[modular_agent(
    title = "Sync",
    category = CATEGORY,
    inputs = ["0", "1"],
    outputs = ["0", "1"],
    integer_config(name = CONFIG_N, default = 2),
    boolean_config(name = CONFIG_USE_CTX),
    integer_config(name = CONFIG_TTL_SEC, default = FLOW_LOCAL_DEFAULT_TTL_SECS as i64),
    integer_config(name = CONFIG_CAPACITY, default = FLOW_LOCAL_DEFAULT_CAPACITY as i64),
    hint(color=2),
)]
struct SyncModule {
    data: ModuleData,
    n: usize,
    use_ctx: bool,
    ttl_sec: u64,
    capacity: usize,

    // Optimization: Pre-generate and store output port names ("0", "1"...)
    output_ports: Vec<String>,

    // For simple mode
    queues: Vec<VecDeque<Value>>,

    // For use_ctx mode
    ctx_buffers: FlowLocal<PendingSync>,
}

struct PendingSync {
    // Each slot keeps the ctx its value arrived with: slots grouped by ctx_key can
    // still differ in per-branch state (non-map frames, vars), which must not leak
    // across slots on emit.
    slots: Vec<Option<(ModuleContext, Value)>>,
    count: usize,
}

impl SyncModule {
    fn update_spec(spec: &mut ModuleSpec) -> Result<(usize, bool, u64, usize, Vec<String>)> {
        let n = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_integer_or(CONFIG_N, 2))
            .unwrap_or(2) as usize;
        let n = if n < 1 { 1 } else { n };

        let use_ctx = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_bool_or_default(CONFIG_USE_CTX))
            .unwrap_or(false);

        let ttl_sec = spec
            .configs
            .as_ref()
            .map(|c| c.get_integer_or(CONFIG_TTL_SEC, FLOW_LOCAL_DEFAULT_TTL_SECS as i64) as u64)
            .unwrap_or(FLOW_LOCAL_DEFAULT_TTL_SECS);

        let capacity = spec
            .configs
            .as_ref()
            .map(|c| c.get_integer_or(CONFIG_CAPACITY, FLOW_LOCAL_DEFAULT_CAPACITY as i64) as usize)
            .unwrap_or(FLOW_LOCAL_DEFAULT_CAPACITY);

        let output_ports: Vec<String> = (0..n).map(|i| i.to_string()).collect();
        spec.inputs = Some(output_ports.clone());
        spec.outputs = Some(output_ports.clone());

        Ok((n, use_ctx, ttl_sec, capacity, output_ports))
    }

    fn reset_state(&mut self) {
        self.queues = vec![VecDeque::new(); self.n];
        self.ctx_buffers = FlowLocal::new(self.capacity, Some(Duration::from_secs(self.ttl_sec)));
    }
}

#[async_trait]
impl AsModule for SyncModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let (n, use_ctx, ttl_sec, capacity, output_ports) = Self::update_spec(&mut spec)?;

        let ctx_buffers = FlowLocal::new(capacity, Some(Duration::from_secs(ttl_sec)));

        let data = ModuleData::new(ma, id, spec);
        Ok(Self {
            data,
            n,
            use_ctx,
            ttl_sec,
            capacity,
            output_ports,
            queues: vec![VecDeque::new(); n],
            ctx_buffers,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let (n, use_ctx, ttl_sec, capacity, output_ports) = Self::update_spec(&mut self.data.spec)?;
        let mut changed = false;
        if n != self.n {
            self.n = n;
            changed = true;
        }
        if use_ctx != self.use_ctx {
            self.use_ctx = use_ctx;
            changed = true;
        }
        if ttl_sec != self.ttl_sec {
            self.ttl_sec = ttl_sec;
            changed = true;
        }
        if capacity != self.capacity {
            self.capacity = capacity;
            changed = true;
        }
        if changed {
            self.output_ports = output_ports;
            self.reset_state();
            self.emit_module_spec_updated();
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        // Clear input queues on stop
        self.reset_state();
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        // Parse port number
        let Some(idx) = port.parse::<usize>().ok().filter(|&i| i < self.n) else {
            return Err(Error::InvalidValue(format!("Invalid input port: {}", port)));
        };

        // Context Mode
        if self.use_ctx {
            let mut entry = self
                .ctx_buffers
                .remove(&ctx)?
                .unwrap_or_else(|| PendingSync {
                    slots: vec![None; self.n],
                    count: 0,
                });

            if entry.slots[idx].is_none() {
                entry.count += 1;
            }
            entry.slots[idx] = Some((ctx.clone(), value));

            if entry.count == self.n {
                // Output sequentially, each value with its own ctx
                for (i, slot) in entry.slots.into_iter().enumerate() {
                    if let Some((slot_ctx, val)) = slot {
                        self.output(slot_ctx, &self.output_ports[i], val).await?;
                    }
                }
            } else {
                self.ctx_buffers.insert(&ctx, entry)?;
            }
            return Ok(());
        }

        // Simple FIFO Mode
        self.queues[idx].push_back(value);

        // Check if all queues have data
        if self.queues.iter().all(|q| !q.is_empty()) {
            let ready_values: Vec<Value> = self
                .queues
                .iter_mut()
                .map(|q| q.pop_front().unwrap())
                .collect();

            for (i, val) in ready_values.into_iter().enumerate() {
                self.output(ctx.clone(), &self.output_ports[i], val).await?;
            }
        }

        Ok(())
    }
}
