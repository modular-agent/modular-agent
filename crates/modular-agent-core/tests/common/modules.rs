use modular_agent_core::{
    AsModule, Error, ModularAgent, Module, ModuleConfigSpec, ModuleConfigSpecs, ModuleConfigs,
    ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Result, Saved, Value, async_trait,
    modular_agent,
};

const CATEGORY: &str = "Core/Utils";

pub const PORT_IN: &str = "in";
pub const PORT_OUT: &str = "out";
const PORT_RESET: &str = "reset";
pub const PORT_COUNT: &str = "count";
const CONFIG_INITIAL_COUNT: &str = "initial_count";
const GLOBAL_STRING: &str = "global_string";
pub const CONFIG_DYN: &str = "dyn";
pub const PORT_DYN_OUT: &str = "dyn_out";
pub const CONFIG_N: &str = "n";
pub const CONFIG_VALUE: &str = "value";
const CONFIG_C0: &str = "c0";
const CONFIG_C1: &str = "c1";
const PORT_0: &str = "0";
const PORT_1: &str = "1";

/// Counter
#[modular_agent(
    title = "Counter",
    category = CATEGORY,
    inputs = [PORT_IN, PORT_RESET],
    outputs = [PORT_COUNT],
    integer_config(name = CONFIG_INITIAL_COUNT, default = 1),
    string_global_config(name = GLOBAL_STRING, default = "gs"),
)]
pub struct CounterModule {
    data: ModuleData,
    pub count: i64,
}

/// Emits "started", then sleeps for a long time without observing
/// cancellation. Used to verify that stop_module does not block behind a
/// long-running process().
#[modular_agent(
    title = "Stuck Sleep",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
)]
pub struct StuckSleepModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for StuckSleepModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        self.output(ctx.clone(), PORT_OUT, Value::string("started"))
            .await?;
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        self.output(ctx, PORT_OUT, Value::string("done")).await
    }
}

/// Fails in start(). stop() fails too, so a stop_module that returns Ok
/// proves the engine skipped stop() for the never-started module.
#[modular_agent(
    title = "Fail Start",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
    string_config(name = CONFIG_VALUE),
)]
pub struct FailStartModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for FailStartModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn start(&mut self) -> Result<()> {
        Err(Error::Other("start failed on purpose".into()))
    }

    async fn stop(&mut self) -> Result<()> {
        Err(Error::Other(
            "stop() must not run for a failed start".into(),
        ))
    }

    async fn patch_started(&mut self) -> Result<()> {
        self.output(
            ModuleContext::new(),
            PORT_OUT,
            Value::string("patch_started"),
        )
        .await
    }
}

/// Blocks its thread in start(), which holds up the start of the modules
/// after it in the patch.
#[modular_agent(
    title = "Blocking Start",
    category = CATEGORY,
)]
pub struct BlockingStartModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for BlockingStartModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn start(&mut self) -> Result<()> {
        std::thread::sleep(std::time::Duration::from_millis(50));
        Ok(())
    }
}

/// Emits "start" from start() and "patch_started" from patch_started(), so
/// a test can tell which of the two reaches a module started after this one.
#[modular_agent(
    title = "Announce Start",
    category = CATEGORY,
    outputs = [PORT_OUT],
)]
pub struct AnnounceStartModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for AnnounceStartModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn start(&mut self) -> Result<()> {
        self.output(ModuleContext::new(), PORT_OUT, Value::string("start"))
            .await
    }

    async fn patch_started(&mut self) -> Result<()> {
        self.output(
            ModuleContext::new(),
            PORT_OUT,
            Value::string("patch_started"),
        )
        .await
    }
}

/// Emits "started", then waits on the context cancel token. Emits "aborted"
/// (marked as wind-down) when the flow is cancelled, "done" if it times out
/// after a long sleep.
#[modular_agent(
    title = "Cancel Wait",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
)]
pub struct CancelWaitModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for CancelWaitModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        self.output(ctx.clone(), PORT_OUT, Value::string("started"))
            .await?;
        let Some(token) = ctx.cancel_token().cloned() else {
            return Err(Error::Other("no cancel token in context".into()));
        };
        tokio::select! {
            _ = token.cancelled() => {
                self.output(ctx.with_wind_down(), PORT_OUT, Value::string("aborted")).await
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {
                self.output(ctx, PORT_OUT, Value::string("done")).await
            }
        }
    }
}

/// Never returns from stop(). Used to verify that shutdown gives up after
/// its timeout instead of hanging on a misbehaving module.
#[modular_agent(
    title = "Pending Stop",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
)]
pub struct PendingStopModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for PendingStopModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn stop(&mut self) -> Result<()> {
        std::future::pending().await
    }
}

/// Mutates its spec in new(): adds a dynamic config and output port.
/// Models modules like ZipToObject that generate configs/ports at
/// construction time; the mutation must survive into the patch spec.
#[modular_agent(
    title = "Dyn Spec",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
)]
pub struct DynSpecModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for DynSpecModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let mut configs = spec.configs.take().unwrap_or_default();
        configs.set(CONFIG_DYN.to_string(), Value::integer(42));
        spec.configs = Some(configs);

        let mut outputs = spec.outputs.take().unwrap_or_default();
        if !outputs.iter().any(|p| p == PORT_DYN_OUT) {
            outputs.push(PORT_DYN_OUT.to_string());
        }
        spec.outputs = Some(outputs);

        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }
}

/// Regenerates `c0`..`c(n-1)` and the numbered output ports from the `n`
/// config, in new() as well as in configs_changed(). Models the Switch /
/// Match modules, whose live spec - not their definition - knows which config
/// keys currently exist.
#[modular_agent(
    title = "Numbered Config",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_0, PORT_1],
    integer_config(name = CONFIG_N, default = 2),
    string_config(name = CONFIG_C0),
    string_config(name = CONFIG_C1),
)]
pub struct NumberedConfigModule {
    data: ModuleData,
}

/// A condition value that update_numbered_spec rejects AFTER committing it,
/// the way Switch keeps an unparsable condition as never-matching.
pub const INVALID_CONDITION: &str = "#err";

/// Rebuilds the numbered configs, their config specs and the output ports
/// from `n`.
fn update_numbered_spec(spec: &mut ModuleSpec) -> Result<usize> {
    let n = spec
        .configs
        .as_ref()
        .map(|configs| configs.get_integer_or(CONFIG_N, 2))
        .unwrap_or(2)
        .clamp(1, 16) as usize;

    let Some(n_spec) = spec
        .config_specs
        .as_ref()
        .and_then(|specs| specs.get(CONFIG_N))
        .cloned()
    else {
        return Err(Error::InvalidConfig(format!(
            "config {} must be present",
            CONFIG_N
        )));
    };

    let mut configs = ModuleConfigs::new();
    let mut config_specs = ModuleConfigSpecs::default();
    configs.set(CONFIG_N.to_string(), Value::integer(n as i64));
    config_specs.insert(CONFIG_N.to_string(), n_spec);

    for i in 0..n {
        let name = format!("c{}", i);
        // `ModuleDefinition::reconcile_spec` parks every config the definition
        // does not declare - which includes the generated ones - under a
        // `_`-prefixed key, so fall back to it to survive a reload.
        let value = spec
            .configs
            .as_ref()
            .map(|cfg| {
                if cfg.contains_key(&name) {
                    cfg.get_string_or(&name, "")
                } else {
                    cfg.get_string_or(&format!("_{}", name), "")
                }
            })
            .unwrap_or_default();
        configs.set(name.clone(), Value::string(value));
        config_specs.insert(
            name,
            ModuleConfigSpec {
                value: Value::string_default(),
                type_: Some("string".to_string()),
                ..Default::default()
            },
        );
    }

    spec.configs = Some(configs);
    spec.config_specs = Some(config_specs);
    spec.outputs = Some((0..n).map(|i| i.to_string()).collect());

    // Reported after the commit above, like Switch reporting a condition it
    // parsed and stored as never-matching: callers must see the error while
    // the spec keeps the value.
    if let Some(configs) = &spec.configs {
        for i in 0..n {
            if configs.get_string_or(&format!("c{}", i), "") == INVALID_CONDITION {
                return Err(Error::InvalidConfig(format!(
                    "condition c{} is not parsable",
                    i
                )));
            }
        }
    }

    Ok(n)
}

#[async_trait]
impl AsModule for NumberedConfigModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        update_numbered_spec(&mut spec)?;
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        update_numbered_spec(&mut self.data.spec)?;
        self.emit_module_spec_updated();
        Ok(())
    }
}

#[async_trait]
impl AsModule for CounterModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            count: 0,
        })
    }

    async fn start(&mut self) -> Result<()> {
        self.count = 0;
        // self.emit_display(DISPLAY_COUNT, ModuleData::new_integer(0))?;
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, _value: Value) -> Result<()> {
        if port == PORT_RESET {
            self.count = 0;
        } else if port == PORT_IN {
            self.count += 1;
        }
        self.output(ctx, PORT_COUNT, Value::integer(self.count))
            .await?;
        // self.emit_display(DISPLAY_COUNT, Value::integer(self.count))?;
        Ok(())
    }
}

pub const CONFIG_DELAY_MS: &str = "delay_ms";
pub const CONFIG_ADD: &str = "add";
pub const PORT_LOOP: &str = "loop";
pub const PORT_DONE: &str = "done";

/// Forwards each input after sleeping `delay_ms`: a consumer as slow as a
/// test needs, or a plain pass-through at 0.
#[modular_agent(
    title = "Slow Forward",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
    integer_config(name = CONFIG_DELAY_MS, default = 0),
)]
pub struct SlowForwardModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SlowForwardModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let delay_ms = self.configs()?.get_integer_or(CONFIG_DELAY_MS, 0);
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
        }
        self.output(ctx, PORT_OUT, value).await
    }
}

/// [`SlowForwardModule`] whose input port declares "latest only" as the
/// default for its connections.
#[modular_agent(
    title = "Latest Slow Forward",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
    input_policy(port = PORT_IN, policy = drop_old, capacity = 1),
    integer_config(name = CONFIG_DELAY_MS, default = 0),
)]
pub struct LatestSlowForwardModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for LatestSlowForwardModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let delay_ms = self.configs()?.get_integer_or(CONFIG_DELAY_MS, 0);
        if delay_ms > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms as u64)).await;
        }
        self.output(ctx, PORT_OUT, value).await
    }
}

/// Adds the `add` config to each integer input.
#[modular_agent(
    title = "Add",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
    integer_config(name = CONFIG_ADD, default = 0),
)]
pub struct AddModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for AddModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let add = self.configs()?.get_integer_or(CONFIG_ADD, 0);
        let n = value
            .as_i64()
            .ok_or_else(|| Error::InvalidValue("expected an integer".into()))?;
        self.output(ctx, PORT_OUT, Value::integer(n + add)).await
    }
}

/// Counts an integer down around a cycle: a positive input goes out
/// decremented on `loop`, zero goes out on `done`.
#[modular_agent(
    title = "Countdown",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_LOOP, PORT_DONE],
)]
pub struct CountdownModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for CountdownModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let n = value
            .as_i64()
            .ok_or_else(|| Error::InvalidValue("expected an integer".into()))?;
        if n > 0 {
            self.output(ctx, PORT_LOOP, Value::integer(n - 1)).await
        } else {
            self.output(ctx, PORT_DONE, value).await
        }
    }
}

pub const CONFIG_HOLD: &str = "hold";

/// Answers each input with its `value` config, whatever the input is.
#[modular_agent(
    title = "Emit Config",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
    object_config(name = CONFIG_VALUE),
)]
pub struct EmitConfigModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for EmitConfigModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let value = self.configs()?.get(CONFIG_VALUE)?.clone();
        self.output(ctx, PORT_OUT, value).await
    }
}

/// Passes each input on in a flow of its own, the way a timer or a listener
/// starts one.
#[modular_agent(
    title = "Fresh Context",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
)]
pub struct FreshContextModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for FreshContextModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, _ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        self.output(ModuleContext::new(), PORT_OUT, value).await
    }
}

/// Number of [`TrackedForwardModule`]s alive in the process. Tests that read
/// it must not run alongside others that use the module.
pub static TRACKED_ALIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Passes each input on. Counts itself in [`TRACKED_ALIVE`] until it is
/// dropped, and with `hold` set keeps every context it receives, the way a
/// module that cancels the previous flow or buffers values does.
#[modular_agent(
    title = "Tracked Forward",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
    integer_config(name = CONFIG_HOLD, default = 0),
)]
pub struct TrackedForwardModule {
    data: ModuleData,
    held: Vec<ModuleContext>,
}

#[async_trait]
impl AsModule for TrackedForwardModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        TRACKED_ALIVE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            held: Vec::new(),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if self.configs()?.get_integer_or(CONFIG_HOLD, 0) != 0 {
            self.held.push(ctx.clone());
        }
        self.output(ctx, PORT_OUT, value).await
    }
}

impl Drop for TrackedForwardModule {
    fn drop(&mut self) {
        TRACKED_ALIVE.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Counts its inputs in a saved value.
#[modular_agent(
    title = "Saved Counter",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_COUNT],
)]
pub struct SavedCounterModule {
    data: ModuleData,
    count: Saved<i64>,
}

#[async_trait]
impl AsModule for SavedCounterModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            count: Saved::new(0),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let count = self.count.get() + 1;
        self.count.set(count);
        self.output(ctx, PORT_COUNT, Value::integer(count)).await
    }
}

/// Sets a saved value, says so, then sleeps for a long time: a process()
/// that a stop drops after the value changed.
#[modular_agent(
    title = "Saved Then Stuck",
    category = CATEGORY,
    inputs = [PORT_IN],
    outputs = [PORT_OUT],
)]
pub struct SavedThenStuckModule {
    data: ModuleData,
    seen: Saved<Vec<String>>,
}

#[async_trait]
impl AsModule for SavedThenStuckModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            seen: Saved::new(Vec::new()),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _v: Value) -> Result<()> {
        let mut seen = self.seen.get().clone();
        seen.push("value".to_string());
        self.seen.set(seen);
        self.output(ctx, PORT_OUT, Value::string("set")).await?;
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        Ok(())
    }
}
