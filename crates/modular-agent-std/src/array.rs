use std::collections::VecDeque;
use std::time::Duration;

use im::{Vector, vector};
use modular_agent_core::{
    AsModule, Error, FLOW_LOCAL_DEFAULT_CAPACITY, FlowLocal, ModularAgent, ModuleContext,
    ModuleData, ModuleOutput, ModuleSpec, Result, Value, async_trait, modular_agent,
};

const CATEGORY: &str = "Std/Array";

// Only a build with the stream Collect has to tell these apart from it.
#[cfg(feature = "structured-execution")]
const TITLE_COLLECT: &str = "Legacy Collect";
#[cfg(not(feature = "structured-execution"))]
const TITLE_COLLECT: &str = "Collect";
#[cfg(feature = "structured-execution")]
const TITLE_COLLECT_OK: &str = "Legacy Collect Ok";
#[cfg(not(feature = "structured-execution"))]
const TITLE_COLLECT_OK: &str = "Collect Ok";

const PORT_ARRAY: &str = "array";
const PORT_T: &str = "t";
const PORT_F: &str = "f";
const PORT_VALUE: &str = "value";

const CONFIG_N: &str = "n";
const CONFIG_USE_CTX: &str = "use_ctx";
const CONFIG_TTL_SEC: &str = "ttl_sec";
const CONFIG_CAPACITY: &str = "capacity";

/// Check if an input is an array.
#[modular_agent(
    title = "IsArray",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_T, PORT_F],
)]
struct IsArrayModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for IsArrayModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }
    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if value.is_array() {
            self.output(ctx, PORT_T, value).await
        } else {
            self.output(ctx, PORT_F, value).await
        }
    }
}

/// Checks if an input array is empty, emitting to t or f accordingly.
/// If the input is not an array, it is treated as non-empty.
#[modular_agent(
    title = "IsEmptyArray",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_T, PORT_F],
)]
struct IsEmptyArrayModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for IsEmptyArrayModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let mut is_empty = false;
        if value.is_array() {
            let arr = value.as_array().unwrap();
            if arr.is_empty() {
                is_empty = true;
            }
        }
        if is_empty {
            self.output(ctx, PORT_T, value).await
        } else {
            self.output(ctx, PORT_F, value).await
        }
    }
}

/// Outputs the length of the input array.
/// If the input is not an array, outputs 1.
/// This is different from IsEmpty, but is designed for consistency with Map.
#[modular_agent(
    title = "ArrayLength",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_VALUE],
)]
struct ArrayLengthModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ArrayLengthModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let length = if value.is_array() {
            let arr = value.as_array().unwrap();
            arr.len() as i64
        } else {
            1
        };
        self.output(ctx, PORT_VALUE, Value::integer(length)).await
    }
}

/// Output the first item of the input array.
/// If the input is not an array, outputs the input itself.
/// Errors if the input array is empty.
#[modular_agent(
    title = "ArrayFirst",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_VALUE],
)]
struct ArrayFirstModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ArrayFirstModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        match value {
            Value::Array(mut arr) => {
                if let Some(first_item) = arr.pop_front() {
                    self.output(ctx, PORT_VALUE, first_item).await
                } else {
                    Err(Error::InvalidValue(
                        "Input array is empty, no first item".into(),
                    ))
                }
            }
            other => self.output(ctx, PORT_VALUE, other).await,
        }
    }
}

/// Output the rest of the input array after removing the first item.
/// If the input is not an array, outputs an empty array.
/// Output an empty array if the input array is empty.
#[modular_agent(
    title = "ArrayRest",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_ARRAY],
)]
struct ArrayRestModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ArrayRestModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if let Some(mut arr) = value.into_array() {
            if arr.is_empty() {
                return self.output(ctx, PORT_ARRAY, Value::array_default()).await;
            }
            arr.pop_front();
            self.output(ctx, PORT_ARRAY, Value::array(arr)).await
        } else {
            self.output(ctx, PORT_ARRAY, Value::array_default()).await
        }
    }
}

//// Output the last item of the input array.
/// If the input is not an array, outputs the input itself.
/// Errors if the input array is empty.
#[modular_agent(
    title = "ArrayLast",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_VALUE],
)]
struct ArrayLastModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ArrayLastModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        match value {
            Value::Array(mut arr) => {
                if let Some(last_item) = arr.pop_back() {
                    self.output(ctx, PORT_VALUE, last_item).await
                } else {
                    Err(Error::InvalidValue(
                        "Input array is empty, no last item".into(),
                    ))
                }
            }
            other => self.output(ctx, PORT_VALUE, other).await,
        }
    }
}

/// Output the nth-item of the input array.
/// If the input is not an array, outputs the input itself if n=0, else errors.
/// Errors if the input array is shorter than n+1.
#[modular_agent(
    title = "ArrayNth",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_VALUE],
    integer_config(name = CONFIG_N, default = 0),
)]
struct ArrayNthModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ArrayNthModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let n = self
            .data
            .spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_integer_or(CONFIG_N, 0))
            .unwrap_or(0);
        if n < 0 {
            return Err(Error::InvalidConfig("n must be non-negative".into()));
        }
        let n = n as usize;

        match value {
            Value::Array(arr) => {
                if let Some(item) = arr.get(n) {
                    self.output(ctx, PORT_VALUE, item.clone()).await
                } else {
                    Err(Error::InvalidValue(format!(
                        "Input array length {} is less than n+1={}",
                        arr.len(),
                        n + 1
                    )))
                }
            }
            other => {
                if n == 0 {
                    self.output(ctx, PORT_VALUE, other).await
                } else {
                    Err(Error::InvalidValue(
                        "Input is not an array and n != 0".into(),
                    ))
                }
            }
        }
    }
}

/// Takes the first n items from the input array.
/// If the input is not an array, outputs an array with the input as the only item.
/// If n is greater than the array length, outputs the entire array.
#[modular_agent(
    title = "ArrayTake",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_ARRAY],
    integer_config(name = CONFIG_N, default = 0),
)]
struct ArrayTakeModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ArrayTakeModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let n = self
            .data
            .spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_integer_or(CONFIG_N, 0))
            .unwrap_or(0);
        if n <= 0 {
            // output empty array
            return self.output(ctx, PORT_ARRAY, Value::array_default()).await;
        }
        let n = n as usize;

        if value.is_array() {
            let arr = value.as_array().unwrap();
            if n >= arr.len() {
                return self.output(ctx, PORT_ARRAY, value).await;
            }
            let taken_items = arr.take(n);
            self.output(ctx, PORT_ARRAY, Value::array(taken_items))
                .await
        } else {
            self.output(ctx, PORT_ARRAY, Value::array(vector![value]))
                .await
        }
    }
}

/// Maps over an input array, emitting each item individually with a `map` frame that captures the index and length.
/// Nested maps accumulate frames to preserve lineage. If the input is not an array, it is treated as a single-item array.
#[modular_agent(
    title = "Map",
    category = CATEGORY,
    inputs = [PORT_ARRAY],
    outputs = [PORT_VALUE],
)]
struct MapModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for MapModule {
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
            "MapModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        match value {
            Value::Array(arr) => {
                let n = arr.len();
                for (i, item) in arr.into_iter().enumerate() {
                    let c = ctx.push_map_frame(i, n)?;
                    self.output(c, PORT_VALUE, item).await?;
                }
            }
            other => {
                let c = ctx.push_map_frame(0, 1)?;
                self.output(c, PORT_VALUE, other).await?;
            }
        }
        Ok(())
    }
}

/// Collects the items of a Map into an array.
///
/// Each input takes the position its `map` frame gives it, and the array is emitted once
/// every item of the map has arrived. Nested maps stack frames, and Collect takes the
/// innermost one off. An input without a `map` frame is emitted as it is.
///
/// An error counts as an item. Connect the `err` output of a module between Map and
/// Collect to `value`, and the error takes the position of the item that failed, so the
/// array keeps the length and the order of the mapped one. Without that connection a
/// failed item never arrives and the array is not emitted. To leave the failed items
/// out, use Collect Ok.
///
/// Each map is collected on its own. The items of maps that are under way at the same
/// time can arrive in any order, and inside an outer Map every outer item gets an array
/// of its own. A map that never completes is kept until `ttl_sec` or `capacity` lets it
/// go.
///
/// When a flow comes around again while its previous map is still incomplete, a map of
/// another length discards the previous one and starts a new array. A map of the same
/// length cannot be told apart from the previous one: the items left over from it end
/// up in the new array.
///
/// # Ports
/// - Input `value`: An item of a Map, or the error of one
/// - Output `array`: The items, in the order of the mapped array
///
/// # Configuration
/// - `ttl_sec`: Seconds an incomplete map is kept after its last item before it is
///   discarded; 0 keeps it without limit (default: 0)
/// - `capacity`: Number of incomplete maps kept at a time; beyond it the one that got an
///   item longest ago is discarded (default: 1024)
#[modular_agent(
    title = TITLE_COLLECT,
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_ARRAY],
    integer_config(name = CONFIG_TTL_SEC, description = "0: no expiry", detail),
    integer_config(name = CONFIG_CAPACITY, default = FLOW_LOCAL_DEFAULT_CAPACITY as i64, detail),
)]
struct CollectModule {
    data: ModuleData,
    items: MapItems,
}

#[async_trait]
impl AsModule for CollectModule {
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
            "CollectModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let items = MapItems::new(&spec);
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data, items })
    }

    fn configs_changed(&mut self) -> Result<()> {
        self.items.configs_changed(&self.data.spec);
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.items.clear();
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        // If not within a map, pass the value through as-is.
        let Some((idx, n)) = ctx.current_map_frame()? else {
            return self.output(ctx, PORT_ARRAY, value).await;
        };
        let parent = ctx.pop_map_frame()?;
        let Some(items) = self.items.push(&parent, idx, n, value)? else {
            return Ok(());
        };
        self.output(parent, PORT_ARRAY, Value::array(items)).await
    }
}

/// Collects the items of a Map into an array, leaving out the ones that failed.
///
/// Works like Collect, except that an error is dropped instead of taking a position:
/// the array holds the remaining items in the order of the mapped one, and is shorter
/// by the number of failures. It is empty when every item failed.
///
/// Connect the `err` output of each module between Map and Collect Ok that can fail to
/// `value`. Without that connection a failed item never arrives and the array is not
/// emitted. What failed and why is the error itself: connect the same `err` output to
/// whatever should receive it.
///
/// An input without a `map` frame is emitted as it is. As with Collect, each map is
/// collected on its own, and one that never completes is kept until `ttl_sec` or
/// `capacity` lets it go.
///
/// When a flow comes around again while its previous map is still incomplete, a map of
/// another length discards the previous one and starts a new array. A map of the same
/// length cannot be told apart from the previous one: the items left over from it end
/// up in the new array.
///
/// # Ports
/// - Input `value`: An item of a Map, or the error of one
/// - Output `array`: The items that did not fail, in the order of the mapped array
///
/// # Configuration
/// - `ttl_sec`: Seconds an incomplete map is kept after its last item before it is
///   discarded; 0 keeps it without limit (default: 0)
/// - `capacity`: Number of incomplete maps kept at a time; beyond it the one that got an
///   item longest ago is discarded (default: 1024)
///
/// # Example
/// Mapping `[1, 2, 3]` where the second item fails outputs `[1, 3]`.
#[modular_agent(
    title = TITLE_COLLECT_OK,
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_ARRAY],
    integer_config(name = CONFIG_TTL_SEC, description = "0: no expiry", detail),
    integer_config(name = CONFIG_CAPACITY, default = FLOW_LOCAL_DEFAULT_CAPACITY as i64, detail),
)]
struct CollectOkModule {
    data: ModuleData,
    items: MapItems,
}

#[async_trait]
impl AsModule for CollectOkModule {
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
            "CollectOkModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let items = MapItems::new(&spec);
        let data = ModuleData::new(ma, id, spec);
        Ok(Self { data, items })
    }

    fn configs_changed(&mut self) -> Result<()> {
        self.items.configs_changed(&self.data.spec);
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.items.clear();
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let Some((idx, n)) = ctx.current_map_frame()? else {
            return self.output(ctx, PORT_ARRAY, value).await;
        };
        let parent = ctx.pop_map_frame()?;
        let Some(mut items) = self.items.push(&parent, idx, n, value)? else {
            return Ok(());
        };
        items.retain(|item| !matches!(item, Value::Error(_)));
        self.output(parent, PORT_ARRAY, Value::array(items)).await
    }
}

/// The items of the maps under way, held map by map until all the items of one have
/// arrived.
///
/// A map is filed under the flow it was started in — the context of its items with the
/// map's own frame taken off — so maps of different flows, and the inner maps of an
/// outer map's items, fill up side by side.
struct MapItems {
    settings: MapItemsSettings,
    maps: FlowLocal<PendingMap>,
}

#[derive(Clone, Copy, PartialEq)]
struct MapItemsSettings {
    /// 0 keeps an incomplete map without limit: one item can take longer than any ttl.
    ttl_sec: u64,
    capacity: usize,
}

struct PendingMap {
    values: Vec<Option<Value>>,
    count: usize,
}

impl MapItemsSettings {
    fn read(spec: &ModuleSpec) -> Self {
        let configs = spec.configs.as_ref();
        Self {
            ttl_sec: configs.map_or(0, |c| c.get_integer_or(CONFIG_TTL_SEC, 0) as u64),
            capacity: configs.map_or(FLOW_LOCAL_DEFAULT_CAPACITY, |c| {
                c.get_integer_or(CONFIG_CAPACITY, FLOW_LOCAL_DEFAULT_CAPACITY as i64) as usize
            }),
        }
    }
}

impl MapItems {
    fn new(spec: &ModuleSpec) -> Self {
        Self::with(MapItemsSettings::read(spec))
    }

    fn with(settings: MapItemsSettings) -> Self {
        let ttl = (settings.ttl_sec > 0).then(|| Duration::from_secs(settings.ttl_sec));
        Self {
            settings,
            maps: FlowLocal::new(settings.capacity, ttl),
        }
    }

    /// Takes over changed settings, which drops the maps under way.
    fn configs_changed(&mut self, spec: &ModuleSpec) {
        let settings = MapItemsSettings::read(spec);
        if settings != self.settings {
            *self = Self::with(settings);
        }
    }

    fn clear(&mut self) {
        self.maps.clear();
    }

    /// Stores the item at `idx` of the `n` of the map started in `parent`, and returns
    /// all of them in map order once the last one has arrived.
    fn push(
        &mut self,
        parent: &ModuleContext,
        idx: usize,
        n: usize,
        value: Value,
    ) -> Result<Option<Vector<Value>>> {
        if idx >= n {
            return Err(Error::InvalidValue(
                "Map frame index is out of bounds".into(),
            ));
        }

        let mut map = self
            .maps
            .remove(parent)?
            // An item of another length means the flow has started a new map, which
            // leaves the one under way with no way to complete.
            .filter(|map| map.values.len() == n)
            .unwrap_or_else(|| PendingMap {
                values: vec![None; n],
                count: 0,
            });
        if map.values[idx].replace(value).is_none() {
            map.count += 1;
        }
        if map.count < n {
            self.maps.insert(parent, map)?;
            return Ok(None);
        }
        Ok(Some(map.values.into_iter().flatten().collect()))
    }
}

/// Zips multiple inputs into an array.
///
/// The number of inputs n is specified via configuration, and the input ports are
/// numbered `0`..`n-1`.
///
/// If n=2, it takes two inputs: `0` and `1`. Once all inputs are present,
/// it emits them as [`0`, `1`].
///
/// If `1` arrives repeatedly before `0`, the `1` values are queued; when `0` arrives,
/// they’re paired in order from the head of the queue and emitted.
///
/// When the `use_ctx` config is true, inputs are matched by context key (including map frames)
/// so that mapped items zip correctly even when they interleave.
///
/// # Configuration
/// - `n`: Number of input ports (default: 2)
/// - `use_ctx`: Match the inputs by flow instead of by arrival order (default: false)
/// - `ttl_sec`: With `use_ctx`, seconds the inputs of an incomplete set are kept after
///   the last one arrived before they are discarded; 0 keeps them without limit
///   (default: 0). Set it, or a smaller `capacity`, where large values such as images
///   can be left waiting in a patch that runs for long.
/// - `capacity`: With `use_ctx`, number of flows kept at a time; beyond it the flow
///   written to longest ago is discarded (default: 1024)
#[modular_agent(
    title = "ZipToArray",
    category = CATEGORY,
    inputs = ["0", "1"],
    outputs = [PORT_ARRAY],
    integer_config(name = CONFIG_N, default = 2),
    boolean_config(name = CONFIG_USE_CTX),
    integer_config(name = CONFIG_TTL_SEC, description = "0: no expiry"),
    integer_config(name = CONFIG_CAPACITY, default = FLOW_LOCAL_DEFAULT_CAPACITY as i64),
)]
struct ZipToArrayModule {
    data: ModuleData,
    n: usize,
    use_ctx: bool,

    ttl_sec: u64,
    capacity: usize,
    queues: Vec<VecDeque<Value>>, // for non-ctx mode

    // For use_ctx mode
    ctx_buffers: FlowLocal<PendingZip>,
}

struct PendingZip {
    values: Vec<Option<Value>>,
    count: usize,
}

impl ZipToArrayModule {
    fn update_spec(spec: &mut ModuleSpec) -> Result<(usize, bool, u64, usize)> {
        let mut n = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_integer_or(CONFIG_N, 2))
            .unwrap_or(2) as usize;
        if n < 1 {
            n = 1;
        }

        let use_ctx = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_bool_or_default(CONFIG_USE_CTX))
            .unwrap_or(false);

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

        spec.inputs = Some((0..n).map(|i| i.to_string()).collect());

        Ok((n, use_ctx, ttl_sec, capacity))
    }

    fn reset_state(&mut self) {
        self.queues = vec![VecDeque::new(); self.n];
        let ttl = (self.ttl_sec > 0).then(|| Duration::from_secs(self.ttl_sec));
        self.ctx_buffers = FlowLocal::new(self.capacity, ttl);
    }
}

#[async_trait]
impl AsModule for ZipToArrayModule {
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
            "ZipToArrayModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let (n, use_ctx, ttl_sec, capacity) = Self::update_spec(&mut spec)?;

        let ttl = (ttl_sec > 0).then(|| Duration::from_secs(ttl_sec));
        let ctx_buffers = FlowLocal::new(capacity, ttl);

        let data = ModuleData::new(ma, id, spec);

        Ok(Self {
            data,
            n,
            use_ctx,
            ttl_sec,
            capacity,
            queues: vec![VecDeque::new(); n],
            ctx_buffers,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let (n, use_ctx, ttl_sec, capacity) = Self::update_spec(&mut self.data.spec)?;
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
            self.reset_state();
            self.emit_module_spec_updated();
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.reset_state();
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        // Parse port number
        let Some(idx) = port.parse::<usize>().ok().filter(|&i| i < self.n) else {
            return Err(Error::InvalidValue(format!("Invalid input port: {}", port)));
        };

        if self.use_ctx {
            let mut entry = self
                .ctx_buffers
                .remove(&ctx)?
                .unwrap_or_else(|| PendingZip {
                    values: vec![None; self.n],
                    count: 0,
                });

            // Update
            if entry.values[idx].is_none() {
                entry.count += 1;
            }
            entry.values[idx] = Some(value);

            // Check for completion
            if entry.count == self.n {
                let arr: Vector<Value> = entry.values.into_iter().map(|v| v.unwrap()).collect();

                return self.output(ctx, PORT_ARRAY, Value::array(arr)).await;
            }

            self.ctx_buffers.insert(&ctx, entry)?;
            return Ok(());
        }

        // Simple FIFO mode processing
        self.queues[idx].push_back(value);

        // Check if all queues have data
        if self.queues.iter().all(|q| !q.is_empty()) {
            let arr: Vector<Value> = self
                .queues
                .iter_mut()
                .map(|q| q.pop_front().unwrap())
                .collect();

            self.output(ctx, PORT_ARRAY, Value::array(arr)).await
        } else {
            Ok(())
        }
    }
}
