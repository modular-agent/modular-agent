//! The modules that mark where the instances of a patch begin and end, and
//! the one that lists the instances with saved values.
//!
//! The first two are shared modules with one port on the instance side: the
//! output of [`EnterInstanceModule`] and the input of [`ExitInstanceModule`].
//! What is connected between the two is copied for each instance (see
//! [`instance`](crate::instance)).
//!
//! ```text
//! [Listener] --> [Enter Instance] --> [Messages] --> [Chat] --> [Exit Instance] --> [Post]
//!   shared          key: thread          one copy per thread                          shared
//! ```

use async_trait::async_trait;

use modular_agent_macros::modular_agent;

use crate::context::ModuleContext;
use crate::error::{Error, Result};
use crate::modular_agent::ModularAgent;
use crate::module::{AsModule, Module, ModuleData};
use crate::output::ModuleOutput;
use crate::spec::ModuleSpec;
use crate::value::Value;

const CATEGORY: &str = "Core/Instance";

const PORT_KEYS: &str = "keys";
const PORT_UNIT: &str = "unit";
const PORT_VALUE: &str = "value";

const CONFIG_KEY: &str = "key";

/// Runs what follows as a separate instance for each key.
///
/// The modules connected to the output, up to the next Exit Instance, are
/// copied for each key. Every copy has state of its own (a history, a
/// counter), and values with the same key always reach the same copy. The
/// copy for a key is made when the first value with that key arrives. The
/// value itself is passed on unchanged.
///
/// The key is read from the value at `key`. When the value has none there:
///
/// - A value that left an instance of this patch through Exit Instance and
///   comes back returns to that instance.
/// - With `key` empty, any other value runs in the patch as the editor shows
///   it, which is how a patch behaves without this module.
/// - With `key` set, any other value is an error and is not passed on.
///
/// The modules between Enter Instance and Exit Instance connect to the rest
/// of the patch only through these two. A connection that bypasses them
/// delivers nothing.
///
/// # Ports
/// - Input `value`: Any value
/// - Output `value`: The same value, in the instance its key names
///
/// # Configuration
/// - `key`: Dot-separated path to the key in the value, such as `thread_ts`
///   or `message.channel` (default: empty). The key must be a string or an
///   integer
///
/// # Example
/// With `key` set to `thread`, the values `{"thread": "a", "text": "hi"}` and
/// `{"thread": "b", "text": "hello"}` run in two instances, and a later
/// `{"thread": "a", "text": "again"}` runs in the first.
#[modular_agent(
    title = "Enter Instance",
    category = CATEGORY,
    shared,
    inputs = [PORT_VALUE],
    instance_outputs = [PORT_VALUE],
    string_config(name = CONFIG_KEY),
)]
struct EnterInstanceModule {
    data: ModuleData,
    path: Vec<String>,
}

impl EnterInstanceModule {
    fn path_of(spec: &ModuleSpec) -> Vec<String> {
        let path = spec
            .configs
            .as_ref()
            .map(|configs| configs.get_string_or_default(CONFIG_KEY))
            .unwrap_or_default();
        if path.is_empty() {
            return Vec::new();
        }
        path.split('.').map(str::to_string).collect()
    }

    /// The key `value` has at the configured path, if it has one.
    fn key_of(&self, value: &Value) -> Result<Option<String>> {
        if self.path.is_empty() {
            return Ok(None);
        }
        let mut current = value.clone();
        for name in &self.path {
            match current.get_prop(name) {
                Some(next) => current = next,
                None => return Ok(None),
            }
        }
        match &current {
            Value::Unit => Ok(None),
            Value::Integer(key) => Ok(Some(key.to_string())),
            _ => match current.as_str() {
                Some("") => Ok(None),
                Some(key) => Ok(Some(key.to_string())),
                None => Err(Error::InvalidValue(format!(
                    "key at `{}`: not a string or an integer",
                    self.path.join(".")
                ))),
            },
        }
    }
}

#[async_trait]
impl AsModule for EnterInstanceModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let path = Self::path_of(&spec);
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            path,
        })
    }

    fn configs_changed(&mut self) -> Result<()> {
        self.path = Self::path_of(&self.data.spec);
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        let in_instance = ctx
            .key()
            .is_some_and(|key| key.patch_id() == self.patch_id());
        let ctx = match self.key_of(&value)? {
            Some(key) => self.keyed(&ctx, key),
            None if in_instance || self.path.is_empty() => ctx,
            None => {
                return Err(Error::InvalidValue(format!(
                    "key at `{}`: missing",
                    self.path.join(".")
                )));
            }
        };
        self.output(ctx, PORT_VALUE, value).await
    }
}

/// Passes values from the instances of a patch on to the modules they share.
///
/// Ends the part of the patch that Enter Instance starts: the modules
/// connected to the input are copied for each instance, and what is
/// connected to the output exists once and receives the values of every
/// instance. The value is passed on unchanged.
///
/// A value that goes on to an Enter Instance returns to the instance it left.
///
/// # Ports
/// - Input `value`: Any value, from the modules of an instance
/// - Output `value`: The same value
#[modular_agent(
    title = "Exit Instance",
    category = CATEGORY,
    shared,
    instance_inputs = [PORT_VALUE],
    outputs = [PORT_VALUE],
)]
struct ExitInstanceModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for ExitInstanceModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, value: Value) -> Result<()> {
        self.output(ctx, PORT_VALUE, value).await
    }
}

/// Lists the keys of the instances the patch has saved values for.
///
/// An instance is named by the key an Enter Instance gave it, and the modules
/// copied for it can save values: a Messages module saves its conversation.
/// On any input, the keys of the instances that have something saved are
/// emitted as an array of strings, sorted. Each of them is a key to send
/// through the Enter Instance to go on where that instance left off.
///
/// An instance is listed whether it is running or not, and from the moment
/// one of its modules has saved a value. The part of the patch outside the
/// instances has no key and is not listed. The list is empty in a patch
/// without a name, whose values are not saved.
///
/// # Ports
/// - Input `unit`: Any value; emits the list
/// - Output `keys`: Array of the keys, as strings
///
/// # Example
/// With one conversation per chat thread, after the threads `a` and `b` have
/// each had a message, the output is `["a", "b"]`.
#[modular_agent(
    title = "Saved Instances",
    category = CATEGORY,
    shared,
    inputs = [PORT_UNIT],
    outputs = [PORT_KEYS],
)]
struct SavedInstancesModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for SavedInstancesModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn process(&mut self, ctx: ModuleContext, _port: String, _value: Value) -> Result<()> {
        let keys = self.ma().saved_instance_keys(self.patch_id())?;
        let keys = keys.into_iter().map(Value::string).collect();
        self.output(ctx, PORT_KEYS, Value::array(keys)).await
    }
}
