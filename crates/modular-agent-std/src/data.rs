use std::time::Duration;
use std::{collections::VecDeque, vec};

use im::{HashMap, Vector};
use modular_agent_core::{
    AsModule, Error, FLOW_LOCAL_DEFAULT_CAPACITY, FlowLocal, ModularAgent, Module, ModuleContext,
    ModuleData, ModuleOutput, ModuleSpec, Result, Value, async_trait, modular_agent, parse_index,
};

use crate::dynamic_spec::{self, NumberedPorts, NumberedSpecOptions};

const CATEGORY: &str = "Std/Data";

const PORT_JSON: &str = "json";
const PORT_OBJECT: &str = "object";
const PORT_VALUE: &str = "value";

const CONFIG_KEY: &str = "key";
const CONFIG_VALUE: &str = "value";
const CONFIG_N: &str = "n";
const CONFIG_USE_CTX: &str = "use_ctx";
const CONFIG_TTL_SEC: &str = "ttl_sec";
const CONFIG_CAPACITY: &str = "capacity";

/// Extracts a nested value from each input, preserving Stream completion.
///
/// Missing keys produce a unit value. An empty key emits no values.
/// # Ports
/// - Input `value`: A Value or Stream of values to inspect.
/// - Output `value`: Extracted values, using the same protocol as the input.
/// # Configuration
/// - `key`: Dot-separated object keys or array indexes.
#[modular_agent(
    title = "Get Value",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_VALUE],
    input_mode(port = PORT_VALUE, mode = both),
    output_mode(port = PORT_VALUE, mode = both),
    string_config(name = CONFIG_KEY)
)]
struct GetValueModule {
    data: ModuleData,
    target_keys: Vec<String>,
}

impl GetValueModule {
    fn update_spec(spec: &mut ModuleSpec) -> Result<Vec<String>> {
        let key_str = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_string_or_default(CONFIG_KEY))
            .unwrap_or_default();
        if key_str.is_empty() {
            return Ok(Vec::new());
        }
        let target_keys = key_str.split('.').map(|s| s.to_string()).collect();
        Ok(target_keys)
    }

    fn extract(value: Value, target_keys: &[String]) -> Value {
        match value {
            // A root array broadcasts the key path over its elements — unless
            // the path starts with an index, which addresses the array itself.
            Value::Array(arr) if parse_index(&target_keys[0]).is_none() => {
                let extracted: Vector<Value> = arr
                    .iter()
                    .map(|item| get_nested_value(item, target_keys).unwrap_or(Value::Unit))
                    .collect();
                Value::Array(extracted)
            }

            other => get_nested_value(&other, target_keys).unwrap_or(Value::Unit),
        }
    }
}

#[async_trait]
impl AsModule for GetValueModule {
    async fn process_stream(
        &mut self,
        ctx: ModuleContext,
        _: String,
        input: modular_agent_core::StreamInput,
    ) -> Result<()> {
        let value = match &input.notification {
            modular_agent_core::StreamNotification::Item(value) if !self.target_keys.is_empty() => {
                Some(Self::extract(value.clone(), &self.target_keys))
            }
            _ => None,
        };
        crate::streams::forward(self.ma(), self.id(), ctx, input, vec![(PORT_VALUE, value)]).await
    }
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let target_keys = Self::update_spec(&mut spec)?;
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            target_keys,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let target_keys = Self::update_spec(&mut self.data.spec)?;
        self.target_keys = target_keys;
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if self.target_keys.is_empty() {
            return Ok(());
        }

        let output_value = Self::extract(value, &self.target_keys);
        self.output(ctx, PORT_VALUE, output_value).await
    }
}

// Set Value
#[modular_agent(
    title = "Set Value",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_VALUE],
    string_config(name = CONFIG_KEY),
    object_config(name = CONFIG_VALUE),
)]
struct SetValueModule {
    data: ModuleData,
    target_keys: Vec<String>,
    target_value: Value,
}

impl SetValueModule {
    fn update_spec(spec: &mut ModuleSpec) -> Result<(Vec<String>, Value)> {
        let key_str = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_string_or_default(CONFIG_KEY))
            .unwrap_or_default();
        let target_keys = if key_str.is_empty() {
            Vec::new()
        } else {
            key_str.split('.').map(|s| s.to_string()).collect()
        };
        let target_value = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get(CONFIG_VALUE).cloned().unwrap_or(Value::Unit))
            .unwrap_or(Value::Unit);
        Ok((target_keys, target_value))
    }
}

#[async_trait]
impl AsModule for SetValueModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let (target_keys, target_value) = Self::update_spec(&mut spec)?;
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            target_keys,
            target_value,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let (target_keys, target_value) = Self::update_spec(&mut self.data.spec)?;
        self.target_keys = target_keys;
        self.target_value = target_value;
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, mut value: Value) -> Result<()> {
        if self.target_keys.is_empty() {
            return Ok(());
        }

        set_nested_value(&mut value, &self.target_keys, self.target_value.clone())?;
        self.output(ctx, PORT_VALUE, value).await
    }
}

// To Object
#[modular_agent(
    title = "To Object",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_VALUE],
    string_config(name = CONFIG_KEY)
)]
struct ToObjectModule {
    data: ModuleData,
    target_keys: Vec<String>,
}

impl ToObjectModule {
    fn update_spec(spec: &mut ModuleSpec) -> Result<Vec<String>> {
        let key_str = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_string_or_default(CONFIG_KEY))
            .unwrap_or_default();
        if key_str.is_empty() {
            return Ok(Vec::new());
        }
        let target_keys = key_str.split('.').map(|s| s.to_string()).collect();
        Ok(target_keys)
    }
}

#[async_trait]
impl AsModule for ToObjectModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let target_keys = Self::update_spec(&mut spec)?;
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            target_keys,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let target_keys = Self::update_spec(&mut self.data.spec)?;
        self.target_keys = target_keys;
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        if self.target_keys.is_empty() {
            return Ok(());
        }

        let mut new_value = Value::object_default();
        set_nested_value(&mut new_value, &self.target_keys, value)?;

        self.output(ctx, PORT_VALUE, new_value).await
    }
}

// To JSON
#[modular_agent(
    title = "To JSON",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_JSON]
)]
struct ToJsonModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ToJsonModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let json =
            serde_json::to_string_pretty(&value).map_err(|e| Error::InvalidValue(e.to_string()))?;
        self.output(ctx, PORT_JSON, Value::string(json)).await?;
        Ok(())
    }
}

// From JSON
#[modular_agent(
    title = "From JSON",
    category = CATEGORY,
    inputs = [PORT_JSON],
    outputs = [PORT_VALUE]
)]
struct FromJsonModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for FromJsonModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let s = value
            .as_str()
            .ok_or_else(|| Error::InvalidValue("not a string".to_string()))?;
        let json_value: serde_json::Value =
            serde_json::from_str(s).map_err(|e| Error::InvalidValue(e.to_string()))?;
        let value = Value::from_json(json_value)?;
        self.output(ctx, PORT_VALUE, value).await?;
        Ok(())
    }
}

pub(crate) fn get_nested_value<K: AsRef<str>>(value: &Value, keys: &[K]) -> Option<Value> {
    let mut current = value.clone(); // cheap: Arc/im structures
    for key in keys {
        current = current.get_prop(key.as_ref())?;
    }
    Some(current)
}

fn set_nested_value<K: AsRef<str>>(root: &mut Value, keys: &[K], new_value: Value) -> Result<()> {
    let Some((first, rest)) = keys.split_first() else {
        return Ok(());
    };
    let key = first.as_ref();

    // A value without properties is overwritten with an empty Object, as before.
    if !root.has_props() {
        *root = Value::object_default();
    }

    if rest.is_empty() {
        root.set_prop(key, new_value)
    } else if let Some(obj) = root.as_object_mut() {
        let sub = obj
            .entry(key.to_string())
            .or_insert_with(Value::object_default);
        set_nested_value(sub, rest, new_value)
    } else {
        // Array: read-modify-write the materialized element, then store it
        // back through set_prop, which rejects a bad index with the root
        // untouched. A Message or an Image also lands here (their properties
        // materialize via get_prop) but their set_prop is always an error —
        // both are read-only through key paths.
        let mut sub = root.get_prop(key).unwrap_or_else(Value::object_default);
        set_nested_value(&mut sub, rest, new_value)?;
        root.set_prop(key, sub)
    }
}

/// Zips multiple inputs into an object.
///
/// The number of inputs n and keys are specified via configuration, and the input
/// ports are numbered `0`..`n-1`.
///
/// If n=2, it takes two inputs: `0` and `1`. Once all inputs are present,
/// it emits them as { k0: value of `0`, k1: value of `1` }.
///
/// If `1` arrives repeatedly before `0`, the `1` values are queued; when `0` arrives,
/// they’re paired in order from the head of the queue and emitted.
///
/// When the `use_ctx` config is true, inputs are matched by context key (including map frames)
/// so that mapped items zip correctly even when they interleave.
///
/// # Configuration
/// - `n`: Number of input ports (default: 2)
/// - `k0`..`k(n-1)`: Key each input is stored under (default: the port name)
/// - `use_ctx`: Match the inputs by flow instead of by arrival order (default: false)
/// - `ttl_sec`: With `use_ctx`, seconds the inputs of an incomplete set are kept after
///   the last one arrived before they are discarded; 0 keeps them without limit
///   (default: 0). Set it, or a smaller `capacity`, where large values such as images
///   can be left waiting in a patch that runs for long.
/// - `capacity`: With `use_ctx`, number of flows kept at a time; beyond it the flow
///   written to longest ago is discarded (default: 1024)
#[modular_agent(
    title = "ZipToObject",
    category = CATEGORY,
    inputs = ["0", "1"],
    outputs = [PORT_OBJECT],
    integer_config(name = CONFIG_N, default = 2),
    boolean_config(name = CONFIG_USE_CTX),
    integer_config(name = CONFIG_TTL_SEC, description = "0: no expiry"),
    integer_config(name = CONFIG_CAPACITY, default = FLOW_LOCAL_DEFAULT_CAPACITY as i64),
)]
struct ZipToObjectModule {
    data: ModuleData,
    n: usize,
    use_ctx: bool,
    ttl_sec: u64,
    capacity: usize,

    // Optimization: Pre-load and store key configuration (k0, k1...)
    keys: Vec<String>,

    // For simple mode: FIFO queues
    queues: Vec<VecDeque<Value>>,

    // For use_ctx mode
    ctx_buffers: FlowLocal<PendingZip>,
}

struct PendingZip {
    values: Vec<Option<Value>>,
    count: usize,
}

impl ZipToObjectModule {
    fn numbered_opts() -> NumberedSpecOptions<'static> {
        NumberedSpecOptions {
            prefix: "k",
            statics: &[CONFIG_N, CONFIG_USE_CTX, CONFIG_TTL_SEC, CONFIG_CAPACITY],
            index_default: |i| i.to_string(),
            ports: NumberedPorts::Inputs,
        }
    }

    fn update_spec(spec: &mut ModuleSpec) -> Result<(usize, bool, u64, usize, Vec<String>)> {
        let (n, keys) = dynamic_spec::update_numbered_spec(spec, &Self::numbered_opts())?;
        let (use_ctx, ttl_sec, capacity) = match spec.configs.as_ref() {
            Some(cfg) => (
                cfg.get_bool_or_default(CONFIG_USE_CTX),
                cfg.get_integer_or(CONFIG_TTL_SEC, 0) as u64,
                cfg.get_integer_or(CONFIG_CAPACITY, FLOW_LOCAL_DEFAULT_CAPACITY as i64) as usize,
            ),
            None => (false, 0, FLOW_LOCAL_DEFAULT_CAPACITY),
        };
        Ok((n, use_ctx, ttl_sec, capacity, keys))
    }

    fn reset_state(&mut self) {
        self.queues = vec![VecDeque::new(); self.n];
        let ttl = (self.ttl_sec > 0).then(|| Duration::from_secs(self.ttl_sec));
        self.ctx_buffers = FlowLocal::new(self.capacity, ttl);
    }
}

#[async_trait]
impl AsModule for ZipToObjectModule {
    fn new(ma: ModularAgent, id: String, mut spec: ModuleSpec) -> Result<Self> {
        let (n, use_ctx, ttl_sec, capacity, keys) = Self::update_spec(&mut spec)?;
        let ttl = (ttl_sec > 0).then(|| Duration::from_secs(ttl_sec));
        let ctx_buffers = FlowLocal::new(capacity, ttl);
        let data = ModuleData::new(ma, id, spec);
        Ok(Self {
            data,
            n,
            use_ctx,
            ttl_sec,
            capacity,
            keys,
            queues: vec![VecDeque::new(); n],
            ctx_buffers,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        let (n, use_ctx, ttl_sec, capacity, keys) = Self::update_spec(&mut self.data.spec)?;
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
        if keys != self.keys {
            self.keys = keys;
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

        // Context Mode
        if self.use_ctx {
            let mut entry = self
                .ctx_buffers
                .remove(&ctx)?
                .unwrap_or_else(|| PendingZip {
                    values: vec![None; self.n],
                    count: 0,
                });

            if entry.values[idx].is_none() {
                entry.count += 1;
            }
            entry.values[idx] = Some(value);

            if entry.count == self.n {
                // Zip keys and values, then collect
                let map: HashMap<String, Value> = self
                    .keys
                    .iter()
                    .zip(entry.values.into_iter().map(|v| v.unwrap()))
                    .map(|(k, v)| (k.clone(), v))
                    .collect();

                return self.output(ctx, PORT_OBJECT, Value::Object(map)).await;
            } else {
                self.ctx_buffers.insert(&ctx, entry)?;
            }
            return Ok(());
        }

        // Simple FIFO Mode
        self.queues[idx].push_back(value);

        if self.queues.iter().all(|q| !q.is_empty()) {
            // Take from head and combine with keys to create Map
            let map: HashMap<String, Value> = self
                .keys
                .iter()
                .zip(self.queues.iter_mut())
                .map(|(k, q)| (k.clone(), q.pop_front().unwrap()))
                .collect();

            self.output(ctx, PORT_OBJECT, Value::Object(map)).await
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use im::{hashmap, vector};
    use modular_agent_core::{ModuleConfigSpec, ModuleConfigSpecs, ModuleConfigs};

    use super::*;

    #[test]
    fn test_get_nested_value() {
        // Setup data: { "users": { "admin": { "name": "Alice" } } }
        let mut root = Value::object_default();
        let mut users = Value::object_default();
        let mut admin = Value::object_default();

        admin
            .set("name".to_string(), Value::string("Alice"))
            .unwrap();
        users.set("admin".to_string(), admin).unwrap();
        root.set("users".to_string(), users).unwrap();

        // Case 1: Successfully retrieve an existing value
        let keys = vec!["users", "admin", "name"];
        let result = get_nested_value(&root, &keys);
        assert_eq!(result, Some(Value::string("Alice")));

        // Case 2: Intermediate key does not exist (users -> guest)
        let keys_missing = vec!["users", "guest", "name"];
        let result_missing = get_nested_value(&root, &keys_missing);
        assert_eq!(result_missing, None);

        // Case 3: Intermediate path has no such property (users -> admin -> name -> something)
        // "name" is a string, so we cannot traverse deeper -> Should return None
        let keys_not_obj = vec!["users", "admin", "name", "length"];
        let result_not_obj = get_nested_value(&root, &keys_not_obj);
        assert_eq!(result_not_obj, None);

        // Case 4: Empty keys (Should return the root object)
        let keys_empty: Vec<&str> = vec![];
        let result_root = get_nested_value(&root, &keys_empty);
        assert_eq!(result_root, Some(root));
    }

    #[test]
    fn test_get_nested_value_through_message() {
        use modular_agent_core::llm::{Message, Usage};

        // Mattermost Listener shape: { message: Message, user, channel }
        let mut message = Message::user("hello world".to_string());
        message.usage = Some(Usage {
            input_tokens: 3,
            ..Default::default()
        });
        let root = Value::object(hashmap! {
            "message".to_string() => Value::message(message),
            "user".to_string() => Value::string("alice"),
            "channel".to_string() => Value::string("town-square"),
        });

        // Message at leaf
        let result = get_nested_value(&root, &["message"]);
        assert!(matches!(result, Some(Value::Message(_))));

        // Properties through the Message
        assert_eq!(
            get_nested_value(&root, &["message", "content"]),
            Some(Value::string("hello world"))
        );
        assert_eq!(
            get_nested_value(&root, &["message", "role"]),
            Some(Value::string("user"))
        );
        assert_eq!(
            get_nested_value(&root, &["message", "usage", "input_tokens"]),
            Some(Value::integer(3))
        );

        // Missing property on the Message
        assert_eq!(get_nested_value(&root, &["message", "nope"]), None);
    }

    #[cfg(feature = "image")]
    #[test]
    fn test_get_nested_value_through_image() {
        use modular_agent_core::PhotonImage;
        use modular_agent_core::llm::Message;
        use std::sync::Arc;

        let mut message = Message::user("pic".to_string());
        message.image = Some(Arc::new(PhotonImage::new(vec![0u8; 8], 2, 1)));
        let root = Value::object(hashmap! {
            "message".to_string() => Value::message(message),
        });

        // Dimensions through a Message-held Image
        assert_eq!(
            get_nested_value(&root, &["message", "image", "width"]),
            Some(Value::integer(2))
        );
        assert_eq!(
            get_nested_value(&root, &["message", "image", "height"]),
            Some(Value::integer(1))
        );
        assert_eq!(get_nested_value(&root, &["message", "image", "nope"]), None);

        // Bare Image root
        let img = Value::image(PhotonImage::new(vec![0u8; 8], 2, 1));
        assert_eq!(get_nested_value(&img, &["width"]), Some(Value::integer(2)));
    }

    /// Verify if a deeply nested structure (a.b.c) can be auto-generated from an empty state.
    #[test]
    fn test_create_deeply_nested_structure() {
        let mut root = Value::object_default();
        let keys = vec!["users", "admin", "name"];
        let value = Value::string("Alice");

        set_nested_value(&mut root, &keys, value).unwrap();

        // Verify: root["users"]["admin"]["name"] == "Alice"
        if let Some(users) = root.get_mut("users")
            && let Some(admin) = users.get_mut("admin")
            && let Some(name) = admin.get_mut("name")
        {
            assert_eq!(*name, Value::string("Alice"));
            return;
        }
        panic!("Nested structure was not created correctly: {:?}", root);
    }

    /// Verify if a new key can be added without breaking existing structures.
    #[test]
    fn test_add_to_existing_structure() {
        let mut root = Value::object_default();
        // Pre-create { "config": {} }
        root.set("config".to_string(), Value::object_default())
            .unwrap();

        let keys = vec!["config", "timeout"];
        let value = Value::string("30s");

        set_nested_value(&mut root, &keys, value).unwrap();

        // Verify
        let config = root.get_mut("config").unwrap();
        let timeout = config.get_mut("timeout").unwrap();
        assert_eq!(*timeout, Value::string("30s"));
    }

    /// Verify if an existing value can be overwritten.
    #[test]
    fn test_overwrite_existing_value() {
        let mut root = Value::object_default();
        // Pre-create { "app": { "version": "v1" } }
        let mut app = Value::object_default();
        app.set("version".to_string(), Value::string("v1")).unwrap();
        root.set("app".to_string(), app).unwrap();

        // Execute overwrite
        let keys = vec!["app", "version"];
        let new_val = Value::string("v2");
        set_nested_value(&mut root, &keys, new_val).unwrap();

        // Verify
        let app = root.get_mut("app").unwrap();
        let version = app.get_mut("version").unwrap();
        assert_eq!(*version, Value::string("v2"));
    }

    /// Regression test: update_spec must read ttl_sec/capacity by their config
    /// names and keep use_ctx/ttl_sec/capacity in the regenerated configs.
    #[test]
    fn test_zip_to_object_update_spec_preserves_configs() {
        let mut configs = ModuleConfigs::new();
        configs.set(CONFIG_N.to_string(), Value::integer(2));
        configs.set(CONFIG_USE_CTX.to_string(), Value::boolean(true));
        configs.set(CONFIG_TTL_SEC.to_string(), Value::integer(120));
        configs.set(CONFIG_CAPACITY.to_string(), Value::integer(5));

        let mut config_specs = ModuleConfigSpecs::default();
        for (key, type_, value) in [
            (CONFIG_N, "integer", Value::integer(2)),
            (CONFIG_USE_CTX, "boolean", Value::boolean(false)),
            (CONFIG_TTL_SEC, "integer", Value::integer(0)),
            (
                CONFIG_CAPACITY,
                "integer",
                Value::integer(FLOW_LOCAL_DEFAULT_CAPACITY as i64),
            ),
        ] {
            config_specs.insert(
                key.to_string(),
                ModuleConfigSpec {
                    value,
                    type_: Some(type_.to_string()),
                    ..Default::default()
                },
            );
        }

        let mut spec = ModuleSpec {
            configs: Some(configs),
            config_specs: Some(config_specs),
            ..Default::default()
        };

        let (n, use_ctx, ttl_sec, capacity, keys) =
            ZipToObjectModule::update_spec(&mut spec).unwrap();
        assert_eq!(n, 2);
        assert!(use_ctx);
        assert_eq!(ttl_sec, 120);
        assert_eq!(capacity, 5);
        assert_eq!(keys, vec!["0".to_string(), "1".to_string()]);

        let configs = spec.configs.as_ref().unwrap();
        assert!(configs.get_bool_or_default(CONFIG_USE_CTX));
        assert_eq!(configs.get_integer_or(CONFIG_TTL_SEC, 0), 120);
        assert_eq!(configs.get_integer_or(CONFIG_CAPACITY, 0), 5);

        let config_specs = spec.config_specs.as_ref().unwrap();
        assert!(config_specs.get(CONFIG_USE_CTX).is_some());
        assert!(config_specs.get(CONFIG_TTL_SEC).is_some());
        assert!(config_specs.get(CONFIG_CAPACITY).is_some());
    }

    /// Verify if an intermediate path is not an Object, forcibly overwrite it with an empty Object.
    /// Example: Try setting ["tags", "new_key"] against { "tags": "immutable_string" }
    #[test]
    fn test_overwrite_if_path_is_not_object() {
        let mut root = Value::object_default();
        // "tags" is a string, not an object
        root.set("tags".to_string(), Value::string("some_string"))
            .unwrap();

        let keys = vec!["tags", "new_key"];
        let value = Value::string("value");

        // Ensure it returns without crashing
        set_nested_value(&mut root, &keys, value).unwrap();

        // Verify that "tags" remains a string
        let tags = root.get_mut("tags").unwrap();
        assert_eq!(
            *tags,
            Value::object(hashmap! {
                "new_key".to_string() => Value::string("value")
            })
        );
    }

    /// A key path into a Message is an error instead of silently replacing
    /// the Message with an empty Object; the Message survives untouched.
    /// Inserting a Message as a value still works.
    #[test]
    fn test_set_nested_value_message_is_read_only() {
        use modular_agent_core::llm::{Message, Usage};

        let mut message = Message::user("hello".to_string());
        message.usage = Some(Usage {
            input_tokens: 3,
            output_tokens: 7,
            ..Default::default()
        });
        let mut root = Value::object(hashmap! {
            "message".to_string() => Value::message(message),
        });

        assert!(
            set_nested_value(&mut root, &["message", "content"], Value::string("edited"),).is_err()
        );
        assert!(
            set_nested_value(
                &mut root,
                &["message", "usage", "input_tokens"],
                Value::integer(99),
            )
            .is_err()
        );

        // A bare Message root rejects writes too, and stays intact
        let mut bare = Value::message(Message::user("hello".to_string()));
        assert!(set_nested_value(&mut bare, &["content"], Value::string("edited")).is_err());
        assert_eq!(bare.as_message().unwrap().text(), "hello");

        // The Message survives the failed writes intact
        let msg = root.get("message").unwrap().as_message().unwrap();
        assert_eq!(msg.role, "user");
        assert_eq!(msg.text(), "hello");
        let usage = msg.usage.as_ref().unwrap();
        assert_eq!(usage.input_tokens, 3);
        assert_eq!(usage.output_tokens, 7);

        // A Message as the new value is inserted as-is
        set_nested_value(
            &mut root,
            &["reply"],
            Value::message(Message::assistant("hi".to_string())),
        )
        .unwrap();
        assert!(root.get("reply").unwrap().is_message());
    }

    /// A key path into an Image is an error instead of silently replacing
    /// the Image with an empty Object; the Image survives untouched.
    #[cfg(feature = "image")]
    #[test]
    fn test_set_nested_value_image_is_read_only() {
        use modular_agent_core::PhotonImage;

        let mut root = Value::object(hashmap! {
            "image".to_string() => Value::image(PhotonImage::new(vec![0u8; 8], 2, 1)),
        });

        assert!(set_nested_value(&mut root, &["image", "width"], Value::integer(9)).is_err());

        let img = root.get("image").unwrap();
        assert!(img.is_image());
        assert_eq!(img.get_prop("width"), Some(Value::integer(2)));
        assert_eq!(img.get_prop("height"), Some(Value::integer(1)));

        // A bare Image root rejects writes too, and stays intact
        let mut bare = Value::image(PhotonImage::new(vec![0u8; 4], 1, 1));
        assert!(set_nested_value(&mut bare, &["width"], Value::integer(9)).is_err());
        assert!(bare.is_image());
    }

    /// Index segments resolve into arrays anywhere in the path.
    #[test]
    fn test_get_nested_value_through_array() {
        // { "items": [ { "name": "a" }, { "name": "b" } ] }
        let root = Value::object(hashmap! {
            "items".to_string() => Value::array(vector![
                Value::object(hashmap! {
                    "name".to_string() => Value::string("a"),
                }),
                Value::object(hashmap! {
                    "name".to_string() => Value::string("b"),
                }),
            ]),
        });

        assert_eq!(
            get_nested_value(&root, &["items", "0", "name"]),
            Some(Value::string("a"))
        );
        assert_eq!(
            get_nested_value(&root, &["items", "1", "name"]),
            Some(Value::string("b"))
        );

        // Out-of-range index and non-index key on the array
        assert_eq!(get_nested_value(&root, &["items", "2", "name"]), None);
        assert_eq!(get_nested_value(&root, &["items", "name"]), None);

        // Index on a root array
        let arr = Value::array(vector![Value::string("x"), Value::string("y"),]);
        assert_eq!(get_nested_value(&arr, &["1"]), Some(Value::string("y")));
    }

    /// Writing through an index segment updates the element in place instead
    /// of destroying the array.
    #[test]
    fn test_set_nested_value_through_array() {
        let mut root = Value::object(hashmap! {
            "items".to_string() => Value::array(vector![
                Value::object(hashmap! {
                    "name".to_string() => Value::string("a"),
                }),
                Value::object(hashmap! {
                    "name".to_string() => Value::string("b"),
                }),
            ]),
        });

        // Field inside an element
        set_nested_value(&mut root, &["items", "0", "name"], Value::string("edited")).unwrap();
        let items = root.get("items").unwrap().as_array().unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].get_str("name"), Some("edited"));
        assert_eq!(items[1].get_str("name"), Some("b"));

        // Direct element replacement
        set_nested_value(&mut root, &["items", "1"], Value::integer(42)).unwrap();
        let items = root.get("items").unwrap().as_array().unwrap();
        assert_eq!(items[1], Value::integer(42));
    }

    /// An out-of-range index or a non-index key on an array is an error
    /// instead of silently destroying the array.
    #[test]
    fn test_set_nested_value_array_errors() {
        let mut root = Value::object(hashmap! {
            "items".to_string() => Value::array(vector![Value::string("a")]),
        });

        assert!(set_nested_value(&mut root, &["items", "5"], Value::integer(1)).is_err());
        assert!(set_nested_value(&mut root, &["items", "5", "name"], Value::integer(1)).is_err());
        assert!(set_nested_value(&mut root, &["items", "foo"], Value::integer(1)).is_err());

        // The array survives the failed writes
        let items = root.get("items").unwrap().as_array().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0], Value::string("a"));
    }

    /// A root array broadcasts non-index key paths over its elements, but an
    /// index-first path addresses the array itself.
    #[test]
    fn test_get_value_extract_root_array() {
        let arr = Value::array(vector![
            Value::object(hashmap! {
                "name".to_string() => Value::string("a"),
            }),
            Value::object(hashmap! {
                "name".to_string() => Value::string("b"),
            }),
        ]);

        // Broadcast: "name" applies to each element
        assert_eq!(
            GetValueModule::extract(arr.clone(), &["name".to_string()]),
            Value::array(vector![Value::string("a"), Value::string("b")]),
        );

        // Index-first: "1.name" addresses the array
        assert_eq!(
            GetValueModule::extract(arr, &["1".to_string(), "name".to_string()]),
            Value::string("b"),
        );

        // Deliberate precedence: even when the elements themselves carry a
        // numeric string key, an index-first path addresses the array — the
        // key "0" returns the first element, not a broadcast of each
        // element's "0" property.
        let numeric_keyed = Value::array(vector![
            Value::object(hashmap! {
                "0".to_string() => Value::string("a"),
            }),
            Value::object(hashmap! {
                "0".to_string() => Value::string("b"),
            }),
        ]);
        assert_eq!(
            GetValueModule::extract(numeric_keyed, &["0".to_string()]),
            Value::object(hashmap! {
                "0".to_string() => Value::string("a"),
            }),
        );
    }

    /// An empty key config is a no-op selection, like Get Value / To Object.
    #[test]
    fn test_set_value_update_spec_empty_key() {
        let mut spec = ModuleSpec::default();
        let (target_keys, target_value) = SetValueModule::update_spec(&mut spec).unwrap();
        assert!(target_keys.is_empty());
        assert_eq!(target_value, Value::Unit);
    }
}
