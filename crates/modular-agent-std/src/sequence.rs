use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use modular_agent_core::{
    AsModule, Error, FLOW_LOCAL_DEFAULT_CAPACITY, FlowLocal, ModularAgent, Module, ModuleContext,
    ModuleData, ModuleOutput, ModuleSpec, Result, Value, async_trait, modular_agent,
};
use tokio::task::JoinHandle;
use tokio::time::Instant;

const CONFIG_TTL_SEC: &str = "ttl_sec";
const CONFIG_CAPACITY: &str = "capacity";
const CONFIG_TIMEOUT_SEC: &str = "timeout_sec";
const CONFIG_MIN_INPUTS: &str = "min_inputs";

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

/// Waits for a value on each of the n input ports `0`..`n-1`, then emits them in port
/// order on the output ports of the same names.
///
/// The values may arrive in any order. Unless configured otherwise nothing is emitted
/// until every port has a value. With `timeout_sec` or `min_inputs` a set goes ahead
/// without the inputs that are late or never come: the port of an input that did not
/// arrive emits an error value in its place, so every output port still emits once per
/// set and the errors tell which inputs are missing.
///
/// Which values make up a set depends on `use_ctx`:
///
/// - Off: each port queues its values, and a set is the oldest value of each port. An
///   input that arrives after its set went ahead becomes the first value of the next
///   set, so use this mode with `timeout_sec` or `min_inputs` only where that is
///   acceptable.
/// - On: a set is the values of one flow (inside a Map, of one item). An input that
///   arrives after its set went ahead is dropped, and so is every later input of that
///   flow until `ttl_sec` or `capacity` lets the flow go.
///
/// # Ports
/// - Input `0`..`n-1`: The values to wait for.
/// - Output `0`..`n-1`: The value received on the input of the same name, or an error
///   value when it did not arrive.
///
/// # Configuration
/// - `n`: Number of input and output ports (default: 2)
/// - `use_ctx`: Group the values by flow instead of by arrival order (default: false)
/// - `timeout_sec`: Seconds to wait after the first value of a set before emitting what
///   has arrived; 0 waits without limit (default: 0)
/// - `min_inputs`: Emit as soon as this many ports have a value; 0 waits for all of
///   them (default: 0)
/// - `ttl_sec`: With `use_ctx`, seconds an incomplete set is kept after its last value
///   before it is discarded, and seconds the late inputs of a set that went ahead are
///   dropped; 0 is without limit (default: 0). `timeout_sec` is added to it, so a set
///   is not discarded before it times out. Set it, or a smaller `capacity`, where large
///   values such as images can be left waiting in a patch that runs for long.
/// - `capacity`: With `use_ctx`, number of flows kept at a time; beyond it the flow
///   written to longest ago is discarded (default: 1024)
#[modular_agent(
    title = "Sync",
    category = CATEGORY,
    inputs = ["0", "1"],
    outputs = ["0", "1"],
    integer_config(name = CONFIG_N, default = 2),
    boolean_config(name = CONFIG_USE_CTX),
    integer_config(name = CONFIG_TIMEOUT_SEC, description = "0: no timeout", detail),
    integer_config(name = CONFIG_MIN_INPUTS, description = "0: all inputs", detail),
    integer_config(name = CONFIG_TTL_SEC, description = "0: no expiry", detail),
    integer_config(name = CONFIG_CAPACITY, default = FLOW_LOCAL_DEFAULT_CAPACITY as i64, detail),
    hint(color=2),
)]
struct SyncModule {
    data: ModuleData,
    settings: SyncSettings,

    // Optimization: Pre-generate and store output port names ("0", "1"...)
    output_ports: Vec<String>,

    // Shared with the timer task, which emits the sets that time out.
    state: Arc<Mutex<SyncState>>,
}

#[derive(Clone, Copy, PartialEq)]
struct SyncSettings {
    n: usize,
    use_ctx: bool,
    /// How long a set waits after its first value before it goes ahead incomplete.
    timeout: Option<Duration>,
    /// Number of ports that need a value for a set to go ahead.
    need: usize,
    ttl_sec: u64,
    capacity: usize,
}

struct SyncState {
    /// Simple mode: the values of each port, oldest first.
    queues: Vec<VecDeque<Arrival>>,

    /// use_ctx mode: the set of each flow.
    flows: FlowLocal<FlowSet>,

    /// use_ctx mode: the first arrival of each set that can time out, oldest first.
    /// An entry stays when its set completes in time; `take_due` skips it.
    started: VecDeque<(Instant, ModuleContext)>,

    timer: Option<JoinHandle<()>>,
}

struct Arrival {
    ctx: ModuleContext,
    value: Value,
    at: Instant,
}

enum FlowSet {
    Waiting {
        // Each slot keeps the ctx its value arrived with: slots grouped by ctx_key can
        // still differ in per-branch state (non-map frames, vars), which must not leak
        // across slots on emit.
        slots: Vec<Option<(ModuleContext, Value)>>,
        /// The ctx of the first arrival, which the error values of the missing
        /// inputs are emitted with.
        first: ModuleContext,
        started: Instant,
    },
    /// The set went ahead incomplete. Kept so that the inputs still on their way are
    /// dropped instead of starting a set of their own.
    Emitted,
}

/// One value per output port, in port order.
type Outputs = Vec<(ModuleContext, Value)>;

/// Why a set goes ahead without an input.
enum Missing {
    TimedOut(Duration),
    NotWaitedFor(usize),
}

impl Missing {
    fn error(&self, port: usize) -> Value {
        match self {
            Missing::TimedOut(timeout) => Error::Timeout(format!(
                "input {port} did not arrive within {} s",
                timeout.as_secs()
            )),
            Missing::NotWaitedFor(need) => Error::Other(format!(
                "input {port} had not arrived when {need} inputs were in"
            )),
        }
        .into()
    }
}

impl SyncState {
    fn new(settings: &SyncSettings) -> Self {
        // A set that can time out has to be there when it does, however the two
        // settings compare.
        let ttl = (settings.ttl_sec > 0).then(|| {
            Duration::from_secs(settings.ttl_sec)
                .saturating_add(settings.timeout.unwrap_or_default())
        });
        Self {
            queues: (0..settings.n).map(|_| VecDeque::new()).collect(),
            flows: FlowLocal::new(settings.capacity, ttl),
            started: VecDeque::new(),
            timer: None,
        }
    }

    /// Simple mode: queues a value and returns the oldest set once enough ports have
    /// one.
    fn put_queued(
        &mut self,
        settings: &SyncSettings,
        ctx: ModuleContext,
        idx: usize,
        value: Value,
    ) -> Option<Outputs> {
        self.queues[idx].push_back(Arrival {
            ctx,
            value,
            at: Instant::now(),
        });
        let filled = self.queues.iter().filter(|q| !q.is_empty()).count();
        (filled >= settings.need).then(|| self.take_queued(Missing::NotWaitedFor(settings.need)))
    }

    /// Simple mode: takes the oldest value of each port. The whole set is emitted
    /// with the ctx of its latest arrival, which for a set that goes ahead on an
    /// arrival is that arrival's.
    fn take_queued(&mut self, missing: Missing) -> Outputs {
        let heads: Vec<Option<Arrival>> = self.queues.iter_mut().map(VecDeque::pop_front).collect();
        let Some(ctx) = heads
            .iter()
            .flatten()
            .max_by_key(|arrival| arrival.at)
            .map(|arrival| arrival.ctx.clone())
        else {
            return Vec::new();
        };
        heads
            .into_iter()
            .enumerate()
            .map(|(i, head)| {
                let value = head.map_or_else(|| missing.error(i), |arrival| arrival.value);
                (ctx.clone(), value)
            })
            .collect()
    }

    /// use_ctx mode: adds a value to the set of its flow and returns the set once
    /// enough ports have one.
    fn put_flow(
        &mut self,
        settings: &SyncSettings,
        ctx: ModuleContext,
        idx: usize,
        value: Value,
    ) -> Result<Option<Outputs>> {
        if matches!(self.flows.get(&ctx)?, Some(FlowSet::Emitted)) {
            return Ok(None);
        }

        let (mut slots, first, started) = match self.flows.remove(&ctx)? {
            Some(FlowSet::Waiting {
                slots,
                first,
                started,
            }) => (slots, first, started),
            _ => {
                let now = Instant::now();
                if settings.timeout.is_some() {
                    self.started.push_back((now, ctx.clone()));
                }
                (vec![None; settings.n], ctx.clone(), now)
            }
        };
        slots[idx] = Some((ctx.clone(), value));

        let filled = slots.iter().flatten().count();
        if filled < settings.need {
            self.flows.insert(
                &ctx,
                FlowSet::Waiting {
                    slots,
                    first,
                    started,
                },
            )?;
            return Ok(None);
        }
        if filled < settings.n {
            self.flows.insert(&ctx, FlowSet::Emitted)?;
        }
        Ok(Some(Self::fill(
            slots,
            &first,
            Missing::NotWaitedFor(settings.need),
        )))
    }

    fn fill(
        slots: Vec<Option<(ModuleContext, Value)>>,
        first: &ModuleContext,
        missing: Missing,
    ) -> Outputs {
        slots
            .into_iter()
            .enumerate()
            .map(|(i, slot)| slot.unwrap_or_else(|| (first.clone(), missing.error(i))))
            .collect()
    }

    /// When the oldest waiting set times out.
    fn next_deadline(&self, settings: &SyncSettings) -> Option<Instant> {
        let timeout = settings.timeout?;
        let first = if settings.use_ctx {
            self.started.front().map(|(at, _)| *at)
        } else {
            self.queues
                .iter()
                .filter_map(|q| q.front())
                .map(|arrival| arrival.at)
                .min()
        };
        first.map(|at| at + timeout)
    }

    /// Takes the sets that have timed out by `now`.
    fn take_due(&mut self, settings: &SyncSettings, now: Instant) -> Result<Vec<Outputs>> {
        let Some(timeout) = settings.timeout else {
            return Ok(Vec::new());
        };
        let mut due = Vec::new();
        while self.next_deadline(settings).is_some_and(|at| at <= now) {
            if !settings.use_ctx {
                due.push(self.take_queued(Missing::TimedOut(timeout)));
                continue;
            }
            let Some((started, ctx)) = self.started.pop_front() else {
                break;
            };
            // The flow may have completed that set and be waiting on a later one.
            let still_waiting = matches!(
                self.flows.get(&ctx)?,
                Some(FlowSet::Waiting { started: at, .. }) if *at == started
            );
            if !still_waiting {
                continue;
            }
            if let Some(FlowSet::Waiting { slots, first, .. }) = self.flows.remove(&ctx)? {
                self.flows.insert(&ctx, FlowSet::Emitted)?;
                due.push(Self::fill(slots, &first, Missing::TimedOut(timeout)));
            }
        }
        Ok(due)
    }
}

// A panic elsewhere while the lock was held leaves the state as it was between two
// updates, which is safe to go on from.
fn lock(state: &Mutex<SyncState>) -> MutexGuard<'_, SyncState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl SyncModule {
    fn update_spec(spec: &mut ModuleSpec) -> Result<(SyncSettings, Vec<String>)> {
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

        let timeout_sec = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_integer_or_default(CONFIG_TIMEOUT_SEC))
            .unwrap_or(0);
        let timeout = (timeout_sec > 0).then(|| Duration::from_secs(timeout_sec as u64));

        let min_inputs = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_integer_or_default(CONFIG_MIN_INPUTS))
            .unwrap_or(0);
        let need = if min_inputs > 0 {
            (min_inputs as usize).min(n)
        } else {
            n
        };

        let ttl_sec = spec
            .configs
            .as_ref()
            .map(|c| c.get_integer_or(CONFIG_TTL_SEC, 0) as u64)
            .unwrap_or(0);

        let capacity = spec
            .configs
            .as_ref()
            .map(|c| c.get_integer_or(CONFIG_CAPACITY, FLOW_LOCAL_DEFAULT_CAPACITY as i64) as usize)
            .unwrap_or(FLOW_LOCAL_DEFAULT_CAPACITY);

        let output_ports: Vec<String> = (0..n).map(|i| i.to_string()).collect();
        spec.inputs = Some(output_ports.clone());
        spec.outputs = Some(output_ports.clone());

        let settings = SyncSettings {
            n,
            use_ctx,
            timeout,
            need,
            ttl_sec,
            capacity,
        };
        Ok((settings, output_ports))
    }

    fn reset_state(&mut self) {
        let mut state = lock(&self.state);
        if let Some(timer) = state.timer.take() {
            timer.abort();
        }
        *state = SyncState::new(&self.settings);
    }

    /// Starts the task that emits the sets that time out. It ends by itself once no
    /// set is waiting.
    fn spawn_timer(&self) -> Result<JoinHandle<()>> {
        let state = self.state.clone();
        let settings = self.settings;
        let output_ports = self.output_ports.clone();
        let ma = self.ma().clone();
        let module_id = self.id().to_string();

        Ok(self.runtime()?.spawn(async move {
            loop {
                let deadline = {
                    let mut state = lock(&state);
                    let Some(deadline) = state.next_deadline(&settings) else {
                        state.timer = None;
                        return;
                    };
                    deadline
                };
                tokio::time::sleep_until(deadline).await;

                // The lock is released before sending: the send waits while a
                // connection is full.
                let due = lock(&state).take_due(&settings, Instant::now());
                let sets = due.unwrap_or_else(|e| {
                    log::error!("Failed to take the timed out inputs: {}", e);
                    Vec::new()
                });
                for outputs in sets {
                    for (port, (ctx, value)) in output_ports.iter().zip(outputs) {
                        ma.send_module_out(module_id.clone(), ctx, port.clone(), value)
                            .await
                            .unwrap_or_else(|e| {
                                log::error!("Failed to send timed out output: {}", e);
                            });
                    }
                }
            }
        }))
    }
}

#[async_trait]
impl AsModule for SyncModule {
    // This operator has a separate lifetime/buffering contract. Reject before
    // changing state until its managed-stream semantics are implemented.
    fn allows_stream_adapter(&self) -> bool {
        false
    }

    #[cfg(feature = "structured-execution")]
    async fn process_stream(
        &mut self,
        _: ModuleContext,
        _: String,
        _: modular_agent_core::StreamInput,
    ) -> Result<()> {
        Err(Error::ExecutionContract(
            "SyncModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let (settings, output_ports) = Self::update_spec(&mut spec)?;
        let state = Arc::new(Mutex::new(SyncState::new(&settings)));

        let data = ModuleData::new(ma, id, spec);
        Ok(Self {
            data,
            settings,
            output_ports,
            state,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let (settings, output_ports) = Self::update_spec(&mut self.data.spec)?;
        if settings != self.settings {
            self.settings = settings;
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
        let Some(idx) = port.parse::<usize>().ok().filter(|&i| i < self.settings.n) else {
            return Err(Error::InvalidValue(format!("Invalid input port: {}", port)));
        };

        let ready = {
            let mut state = lock(&self.state);
            let ready = if self.settings.use_ctx {
                state.put_flow(&self.settings, ctx, idx, value)?
            } else {
                state.put_queued(&self.settings, ctx, idx, value)
            };
            if state.timer.is_none() && state.next_deadline(&self.settings).is_some() {
                state.timer = Some(self.spawn_timer()?);
            }
            ready
        };

        if let Some(outputs) = ready {
            for (port, (ctx, value)) in self.output_ports.iter().zip(outputs) {
                self.output(ctx, port, value).await?;
            }
        }
        Ok(())
    }
}
