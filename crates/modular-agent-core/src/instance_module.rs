//! The module that lists the instances with saved values.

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

const CONFIG_FRAME_ID: &str = "frame_id";

/// Lists the keys of the instances a frame has saved values for.
///
/// An instance is named by the key a value had when it entered the frame,
/// and the modules copied for it can save values: a Messages module saves its
/// conversation. On any input, the keys of the frame's instances that have
/// something saved are emitted as an array of strings, sorted. Each of them
/// is a key to send into the frame to go on where that instance left off.
///
/// An instance is listed whether it is running or not, and from the moment
/// one of the modules in the frame has saved a value for it. Another frame's
/// instances are not listed, also when they have the same keys, nor is what
/// the frame's modules save when they run without a key. The list is empty
/// in a patch without a name, whose values are not saved.
///
/// It is an error when `frame_id` is empty or names no frame of the patch.
///
/// # Ports
/// - Input `unit`: Any value; emits the list
/// - Output `keys`: Array of the keys, as strings
///
/// # Configuration
/// - `frame_id`: Id of the frame to list the instances of: the `id` the
///   frame has in the patch file
///
/// # Example
/// With one conversation per chat thread, after the threads `a` and `b` have
/// each had a message, the output is `["a", "b"]`.
#[modular_agent(
    title = "Saved Instances",
    category = CATEGORY,
    inputs = [PORT_UNIT],
    outputs = [PORT_KEYS],
    string_config(
        name = CONFIG_FRAME_ID,
    )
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
        let frame_id = self.configs()?.get_string_or_default(CONFIG_FRAME_ID);
        if frame_id.is_empty() {
            return Err(Error::InvalidConfig("frame_id is not set".to_string()));
        }
        let keys = self.ma().saved_instance_keys(self.patch_id(), &frame_id)?;
        let keys = keys.into_iter().map(Value::string).collect();
        self.output(ctx, PORT_KEYS, Value::array(keys)).await
    }
}
