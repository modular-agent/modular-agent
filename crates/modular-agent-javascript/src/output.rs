use std::collections::HashMap;

use modular_agent_core::{Value, ValueArray, ValueObject, parse_index};
use rquickjs::{
    Class, Coerced, Ctx, Exception, FromJs, Function, Object, Result, Value as JsValue,
};

use super::{MAX_SAFE, Native, encode};

pub(super) fn finish<'js>(
    ctx: Ctx<'js>,
    original: Function<'js>,
    result: JsValue<'js>,
) -> Result<Class<'js, Native>> {
    let value = Decoder::new(original).decode(result)?;
    Class::instance(ctx, Native { value })
}

pub(super) fn update<'js>(
    ctx: Ctx<'js>,
    original: Function<'js>,
    root: Class<'js, Native>,
    path: JsValue<'js>,
    replacement: JsValue<'js>,
) -> Result<JsValue<'js>> {
    let mut decoder = Decoder::new(original);
    let Value::Array(path) = decoder.decode(path)? else {
        return Err(Exception::throw_type(&ctx, "Expected a path array"));
    };
    if path.is_empty() {
        return Err(Exception::throw_type(&ctx, "Empty update path"));
    }

    // Rebuild from the leaf up, sharing all off-path children. Only the last
    // segment may create a property, and only on a Core object.
    let mut current = root.borrow().value.clone();
    let mut parents = Vec::new();
    for (i, segment) in path.iter().enumerate() {
        let key = match segment {
            Value::String(s) => s.to_string(),
            Value::Integer(n) if (0..=MAX_SAFE).contains(n) => n.to_string(),
            _ => return Err(Exception::throw_type(&ctx, "Invalid path segment")),
        };
        if i + 1 == path.len() {
            parents.push((current, key));
            break;
        }
        let next = current
            .get_prop(&key)
            .ok_or_else(|| Exception::throw_type(&ctx, "Missing intermediate property"))?;
        parents.push((current, key));
        current = next;
    }

    let mut value = decoder.decode(replacement)?;
    for (mut parent, key) in parents.into_iter().rev() {
        parent
            .set_prop(&key, value)
            .map_err(|err| Exception::throw_type(&ctx, &err.to_string()))?;
        value = parent;
    }
    encode(&ctx, value)
}

struct Decoder<'js> {
    original: Function<'js>,
    // None marks an ancestor still being decoded. Reuse completed children
    // so a graph with many paths to one object is not expanded into a tree.
    objects: HashMap<Object<'js>, Option<Value>>,
    depth: usize,
}

impl<'js> Decoder<'js> {
    fn new(original: Function<'js>) -> Self {
        Self {
            original,
            objects: HashMap::new(),
            depth: 0,
        }
    }

    fn decode(&mut self, value: JsValue<'js>) -> Result<Value> {
        let ctx = value.ctx();
        if value.is_null() {
            return Ok(Value::Unit);
        }
        if let Some(b) = value.as_bool() {
            return Ok(Value::Boolean(b));
        }
        if let Some(n) = value.as_number() {
            if !n.is_finite() {
                return Err(Exception::throw_range(ctx, "Non-finite Number"));
            }
            if n.fract() != 0.0 || (n == 0.0 && n.is_sign_negative()) {
                return Ok(Value::Number(n));
            }
            if n.abs() > MAX_SAFE as f64 {
                return Err(Exception::throw_range(
                    ctx,
                    "Unsafe integer Number, use BigInt",
                ));
            }
            return Ok(Value::Integer(n as i64));
        }
        if value.is_big_int() {
            // QuickJS's to_i64 truncates oversized values. Parse the exact
            // decimal representation so no narrowing occurs before the check.
            let Coerced(digits) = Coerced::<String>::from_js(ctx, value.clone())?;
            return digits
                .parse::<i64>()
                .map(Value::Integer)
                .map_err(|_| Exception::throw_range(ctx, "BigInt outside i64 range"));
        }
        if value.is_function() || value.is_promise() || !(value.is_string() || value.is_object()) {
            return Err(Exception::throw_type(
                ctx,
                &format!("Unsupported result: {}", value.type_name()),
            ));
        }

        let native: Option<Class<Native>> = self.original.call((value.clone(),))?;
        if let Some(raw) = native {
            return Ok(raw.borrow().value.clone());
        }
        if let Some(s) = value.as_string() {
            return Ok(Value::string(s.to_string()?));
        }
        if value.is_proxy() {
            return Err(Exception::throw_type(ctx, "Unsupported result proxy"));
        }

        let object = value.as_object().unwrap();
        if let Some(previous) = self.objects.get(object) {
            return previous
                .clone()
                .ok_or_else(|| Exception::throw_type(ctx, "Cyclic result"));
        }
        // Bound Rust recursion independently of the JS stack. Original Core
        // branches are opaque here and never count towards this limit.
        if self.depth >= 64 {
            return Err(Exception::throw_range(ctx, "Result too deeply nested"));
        }
        self.objects.insert(object.clone(), None);
        self.depth += 1;
        let result = self.container(object)?;
        self.depth -= 1;
        self.objects.insert(object.clone(), Some(result.clone()));
        Ok(result)
    }

    fn container(&mut self, object: &Object<'js>) -> Result<Value> {
        if let Some(array) = object.as_array() {
            // Enumerate own indices instead of reading through holes from
            // Array.prototype or reserving space for a sparse length.
            let mut values = ValueArray::new();
            let len = array.len();
            for key in object.keys::<String>() {
                if parse_index(&key?) != Some(values.len()) {
                    return Err(Exception::throw_type(
                        object.ctx(),
                        "Expected dense array indices",
                    ));
                }
                values.push_back(self.decode(array.get(values.len())?)?);
            }
            if values.len() != len {
                return Err(Exception::throw_type(object.ctx(), "Sparse array"));
            }
            Ok(Value::Array(values))
        } else {
            let mut fields = ValueObject::new();
            for entry in object.props::<String, JsValue>() {
                let (key, child) = entry?;
                fields.insert(key, self.decode(child)?);
            }
            Ok(Value::Object(fields))
        }
    }
}
