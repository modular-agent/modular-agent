//! The module that lists the instances with saved values.

use async_trait::async_trait;

use modular_agent_macros::modular_agent;

use crate::context::ModuleContext;
use crate::error::Result;
use crate::modular_agent::ModularAgent;
use crate::module::{AsModule, Module, ModuleData};
use crate::output::ModuleOutput;
use crate::spec::ModuleSpec;
use crate::value::Value;

const CATEGORY: &str = "Core/Instance";

const PORT_KEYS: &str = "keys";
const PORT_UNIT: &str = "unit";

/// Lists the keys of the instances the patch has saved values for.
///
/// An instance is named by the key a value had when it entered a frame, and
/// the modules copied for it can save values: a Messages module saves its
/// conversation. On any input, the keys of the instances that have something
/// saved are emitted as an array of strings, sorted. Each of them is a key to
/// send into the frame to go on where that instance left off.
///
/// An instance is listed whether it is running or not, and from the moment
/// one of its modules has saved a value. The modules that run without a key
/// are not listed. The list is empty in a patch without a name, whose values
/// are not saved.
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
