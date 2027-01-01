use modular_agent_core::{
    AsModule, Error, ModularAgent, ModuleContext, ModuleData, ModuleOutput, ModuleSpec, Result,
    Value, async_trait, modular_agent, value_array,
};

const CATEGORY: &str = "Std/Array";

const PORT_ARRAY: &str = "array";
const PORT_T: &str = "t";
const PORT_F: &str = "f";
const PORT_VALUE: &str = "value";

const CONFIG_N: &str = "n";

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
            self.output(ctx, PORT_ARRAY, Value::array(value_array![value]))
                .await
        }
    }
}
