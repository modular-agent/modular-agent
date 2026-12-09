//! Each operator owns its configuration, state, and completion semantics.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use modular_agent_core::*;
use tokio::time::Instant;

use super::runtime::{Emission, Operator};

fn positive(config: &ModuleConfigs, key: &str, default: i64) -> Result<usize> {
    let n = config.get_integer_or(key, default);
    if n <= 0 {
        return Err(Error::InvalidConfig(format!("{key} must be positive")));
    }
    usize::try_from(n).map_err(|_| Error::InvalidConfig(format!("{key} is too large")))
}

// Same duration syntax as Std/Time, without its legacy minimum/clamping.
fn duration(text: &str) -> Result<Duration> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let value = text[..split]
        .parse::<u64>()
        .map_err(|_| Error::InvalidConfig("invalid interval".into()))?;
    let multiplier = match text[split..].to_ascii_lowercase().as_str() {
        "ms" => 1,
        "" | "s" => 1000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(Error::InvalidConfig("unknown interval unit".into())),
    };
    let ms = value
        .checked_mul(multiplier)
        .filter(|n| *n > 0)
        .ok_or_else(|| {
            Error::InvalidConfig("interval must be positive and fit in milliseconds".into())
        })?;
    let duration = Duration::from_millis(ms);
    if Instant::now().checked_add(duration).is_none() {
        return Err(Error::InvalidConfig("interval is too large".into()));
    }
    Ok(duration)
}

fn interval(spec: &ModuleSpec) -> Result<Duration> {
    duration(
        &spec
            .configs
            .clone()
            .unwrap_or_default()
            .get_string_or("interval", "1s"),
    )
}

fn instance_state(config: &ModuleConfigs) -> Result<bool> {
    match config.get_string_or("state_scope", "stream").as_str() {
        "stream" => Ok(false),
        "instance" => Ok(true),
        _ => Err(Error::InvalidConfig(
            "state_scope must be stream or instance".into(),
        )),
    }
}

pub(super) struct Debounce {
    interval: Duration,
    pending: Option<Emission>,
    deadline: Option<Instant>,
}

impl Operator for Debounce {
    type Settings = Duration;
    type Memory = ();

    fn settings(spec: &mut ModuleSpec) -> Result<Duration> {
        interval(spec)
    }
    fn new(interval: Duration, _: Arc<Mutex<()>>) -> Self {
        Self {
            interval,
            pending: None,
            deadline: None,
        }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        _: usize,
        _: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        self.pending = Some((ctx, value));
        self.deadline = Some(Instant::now() + self.interval);
        Ok(None)
    }
    fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    fn tick(&mut self) -> Option<Emission> {
        self.deadline = None;
        self.pending.take()
    }
    fn finish(&mut self) -> Option<Emission> {
        self.tick()
    }
}

pub(super) struct Throttle {
    interval: Duration,
    until: Option<Instant>,
}

impl Operator for Throttle {
    type Settings = Duration;
    type Memory = ();

    fn settings(spec: &mut ModuleSpec) -> Result<Duration> {
        interval(spec)
    }
    fn new(interval: Duration, _: Arc<Mutex<()>>) -> Self {
        Self {
            interval,
            until: None,
        }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        _: usize,
        _: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        let now = Instant::now();
        if self.until.is_none_or(|at| now >= at) {
            self.until = Some(now + self.interval);
            Ok(Some((ctx, value)))
        } else {
            Ok(None)
        }
    }
}

pub(super) struct Sample {
    interval: Duration,
    pending: Option<Emission>,
    deadline: Option<Instant>,
}

impl Operator for Sample {
    type Settings = Duration;
    type Memory = ();

    fn settings(spec: &mut ModuleSpec) -> Result<Duration> {
        interval(spec)
    }
    fn new(interval: Duration, _: Arc<Mutex<()>>) -> Self {
        Self {
            interval,
            pending: None,
            deadline: None,
        }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        _: usize,
        _: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        self.pending = Some((ctx, value));
        self.deadline
            .get_or_insert_with(|| Instant::now() + self.interval);
        Ok(None)
    }
    fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    fn tick(&mut self) -> Option<Emission> {
        self.pending.take()
    }
    fn timer_completed(&mut self) {
        // Preserve the cadence, skipping ticks missed during downstream waits.
        // The timer that completed was armed from this deadline, and nothing clears it.
        let mut next = self.deadline.expect("active sample timer") + self.interval;
        if next <= Instant::now() {
            next = Instant::now() + self.interval;
        }
        self.deadline = Some(next);
    }
}

pub(super) struct Distinct {
    previous: Arc<Mutex<Option<Value>>>,
}

impl Operator for Distinct {
    type Settings = bool;
    type Memory = Option<Value>;

    fn settings(spec: &mut ModuleSpec) -> Result<bool> {
        instance_state(&spec.configs.clone().unwrap_or_default())
    }
    fn instance_state(settings: &bool) -> bool {
        *settings
    }
    fn new(_: bool, previous: Arc<Mutex<Option<Value>>>) -> Self {
        Self { previous }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        _: usize,
        _: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        let mut previous = self.previous.lock().unwrap();
        if previous.as_ref() == Some(&value) {
            return Ok(None);
        }
        *previous = Some(value.clone());
        Ok(Some((ctx, value)))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct LatestSettings {
    ports: Vec<String>,
    instance: bool,
}

impl LatestSettings {
    fn read(spec: &mut ModuleSpec, first: &str) -> Result<Self> {
        let config = spec.configs.clone().unwrap_or_default();
        let n = positive(&config, "n", 2)?;
        if !(2..=64).contains(&n) {
            return Err(Error::InvalidConfig("n must be between 2 and 64".into()));
        }
        let ports: Vec<_> = std::iter::once(first.to_owned())
            .chain((1..n).map(|i| i.to_string()))
            .collect();
        spec.inputs = Some(ports.clone());
        Ok(Self {
            ports,
            instance: instance_state(&config)?,
        })
    }
}

#[derive(Clone)]
pub(super) struct Retained {
    value: Value,
    origin: InputOrigin,
}

struct LatestValues(Arc<Mutex<Vec<Option<Retained>>>>);

impl LatestValues {
    fn new(memory: Arc<Mutex<Vec<Option<Retained>>>>, n: usize) -> Self {
        memory.lock().unwrap().resize(n, None);
        Self(memory)
    }
    /// Update and take a snapshot atomically. A missing output context updates
    /// the auxiliary input without triggering an output.
    fn update(
        &self,
        port: usize,
        value: Value,
        origin: InputOrigin,
        ctx: Option<ModuleContext>,
    ) -> Option<Emission> {
        let mut latest = self.0.lock().unwrap();
        latest[port] = Some(Retained { value, origin });
        let ctx = ctx?;
        if !latest.iter().all(Option::is_some) {
            return None;
        }
        let values = Value::array(latest.iter().flatten().map(|v| v.value.clone()).collect());
        let origins = latest.iter().flatten().map(|v| v.origin.clone()).collect();
        Some((ctx.with_input_origins(origins), values))
    }
    fn missing(&self, port: usize) -> bool {
        self.0.lock().unwrap()[port].is_none()
    }
}

pub(super) struct Combine {
    latest: LatestValues,
}

impl Operator for Combine {
    type Settings = LatestSettings;
    type Memory = Vec<Option<Retained>>;
    const COMBINED: bool = true;

    fn settings(spec: &mut ModuleSpec) -> Result<LatestSettings> {
        LatestSettings::read(spec, "0")
    }
    fn ports(settings: &LatestSettings) -> Vec<String> {
        settings.ports.clone()
    }
    fn instance_state(settings: &LatestSettings) -> bool {
        settings.instance
    }
    fn new(settings: LatestSettings, memory: Arc<Mutex<Self::Memory>>) -> Self {
        Self {
            latest: LatestValues::new(memory, settings.ports.len()),
        }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        port: usize,
        origin: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        Ok(self.latest.update(port, value, origin, Some(ctx)))
    }
    fn completes(&self, port: usize, ended: &[bool]) -> bool {
        ended.iter().all(|v| *v) || self.latest.missing(port)
    }
}

pub(super) struct WithLatest {
    latest: LatestValues,
}

impl Operator for WithLatest {
    type Settings = LatestSettings;
    type Memory = Vec<Option<Retained>>;
    const COMBINED: bool = true;

    fn settings(spec: &mut ModuleSpec) -> Result<LatestSettings> {
        LatestSettings::read(spec, "value")
    }
    fn ports(settings: &LatestSettings) -> Vec<String> {
        settings.ports.clone()
    }
    fn instance_state(settings: &LatestSettings) -> bool {
        settings.instance
    }
    fn new(settings: LatestSettings, memory: Arc<Mutex<Self::Memory>>) -> Self {
        Self {
            latest: LatestValues::new(memory, settings.ports.len()),
        }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        port: usize,
        origin: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        Ok(self
            .latest
            .update(port, value, origin, (port == 0).then_some(ctx)))
    }
    fn completes(&self, port: usize, _: &[bool]) -> bool {
        port == 0
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct AccumulateSettings {
    operation: String,
    capacity: usize,
    instance: bool,
}

pub(super) struct Accumulate {
    settings: AccumulateSettings,
    accumulator: Arc<Mutex<Option<Value>>>,
}

impl Operator for Accumulate {
    type Settings = AccumulateSettings;
    type Memory = Option<Value>;

    fn settings(spec: &mut ModuleSpec) -> Result<AccumulateSettings> {
        let config = spec.configs.clone().unwrap_or_default();
        let operation = config.get_string_or("operation", "count");
        if !matches!(operation.as_str(), "count" | "sum" | "append") {
            return Err(Error::InvalidConfig(
                "operation must be count, sum, or append".into(),
            ));
        }
        Ok(AccumulateSettings {
            operation,
            capacity: positive(&config, "capacity", 1024)?,
            instance: instance_state(&config)?,
        })
    }
    fn instance_state(settings: &AccumulateSettings) -> bool {
        settings.instance
    }
    fn new(settings: AccumulateSettings, accumulator: Arc<Mutex<Option<Value>>>) -> Self {
        Self {
            settings,
            accumulator,
        }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        _: usize,
        _: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        let mut accumulator = self.accumulator.lock().unwrap();
        let next = accumulate(
            &self.settings.operation,
            accumulator.as_ref(),
            value,
            self.settings.capacity,
        )?;
        *accumulator = Some(next.clone());
        Ok(Some((ctx, next)))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct BufferSettings {
    interval: Option<Duration>,
    count: usize,
    capacity: usize,
}

pub(super) struct Buffer {
    settings: BufferSettings,
    values: Vec<Value>,
    context: Option<ModuleContext>,
    deadline: Option<Instant>,
}

impl Buffer {
    fn flush(&mut self) -> Option<Emission> {
        self.deadline = None;
        let ctx = self.context.take()?;
        let values = std::mem::take(&mut self.values);
        Some((ctx, Value::array(values.into_iter().collect())))
    }
}

impl Operator for Buffer {
    type Settings = BufferSettings;
    type Memory = ();
    const COMBINED: bool = true;

    fn settings(spec: &mut ModuleSpec) -> Result<BufferSettings> {
        let config = spec.configs.clone().unwrap_or_default();
        let count = positive(&config, "count", 10)?;
        let capacity = positive(&config, "capacity", 1024)?;
        if count > capacity {
            return Err(Error::InvalidConfig(
                "count must not exceed capacity".into(),
            ));
        }
        let text = config.get_string_or_default("interval");
        let interval = if text.is_empty() {
            None
        } else {
            Some(duration(&text)?)
        };
        Ok(BufferSettings {
            interval,
            count,
            capacity,
        })
    }
    fn ports(_: &BufferSettings) -> Vec<String> {
        vec!["value".into(), "flush".into()]
    }
    fn new(settings: BufferSettings, _: Arc<Mutex<()>>) -> Self {
        Self {
            settings,
            values: Vec::new(),
            context: None,
            deadline: None,
        }
    }
    fn item(
        &mut self,
        ctx: ModuleContext,
        port: usize,
        _: InputOrigin,
        value: Value,
    ) -> Result<Option<Emission>> {
        if port == 1 {
            return Ok(self.flush());
        }
        if self.values.len() >= self.settings.capacity {
            return Err(Error::ExecutionContract("buffer capacity exceeded".into()));
        }
        self.values.push(value);
        self.context = Some(ctx);
        if self.deadline.is_none() {
            self.deadline = self.settings.interval.map(|d| Instant::now() + d);
        }
        if self.values.len() >= self.settings.count {
            Ok(self.flush())
        } else {
            Ok(None)
        }
    }
    fn deadline(&self) -> Option<Instant> {
        self.deadline
    }
    fn tick(&mut self) -> Option<Emission> {
        self.flush()
    }
    fn completes(&self, port: usize, _: &[bool]) -> bool {
        port == 0
    }
    fn finish(&mut self) -> Option<Emission> {
        self.flush()
    }
}

fn accumulate(
    operation: &str,
    previous: Option<&Value>,
    value: Value,
    capacity: usize,
) -> Result<Value> {
    let overflow = || Error::InvalidValue("accumulator overflow or non-finite number".into());
    match operation {
        "count" => Ok(Value::integer(
            previous
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(overflow)?,
        )),
        "sum" => {
            let zero = Value::integer(0);
            let previous = previous.unwrap_or(&zero);
            if let (Value::Integer(a), Value::Integer(b)) = (previous, &value) {
                return Ok(Value::integer(a.checked_add(*b).ok_or_else(overflow)?));
            }
            let number = |v: &Value| match v {
                Value::Integer(v) => Some(*v as f64),
                Value::Number(v) => Some(*v),
                _ => None,
            };
            let result = number(previous)
                .zip(number(&value))
                .map(|(a, b)| a + b)
                .ok_or_else(|| Error::InvalidValue("sum expects numeric values".into()))?;
            if !result.is_finite() {
                return Err(overflow());
            }
            Ok(Value::number(result))
        }
        "append" => {
            let mut values = match previous {
                Some(Value::Array(v)) => v.clone(),
                _ => im::Vector::new(),
            };
            if values.len() >= capacity {
                return Err(Error::ExecutionContract(
                    "accumulator capacity exceeded".into(),
                ));
            }
            values.push_back(value);
            Ok(Value::array(values))
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strict_intervals_reject_zero_overflow_and_unknown_units() {
        assert_eq!(duration("1ms").unwrap(), Duration::from_millis(1));
        assert_eq!(duration("2m").unwrap(), Duration::from_secs(120));
        for text in ["0", "0ms", "-1s", "1fortnight", "18446744073709551615d"] {
            assert!(duration(text).is_err(), "{text}");
        }
    }

    #[test]
    fn sum_checks_integer_overflow_and_nonfinite_values() {
        assert!(
            accumulate(
                "sum",
                Some(&Value::integer(i64::MAX)),
                Value::integer(1),
                10
            )
            .is_err()
        );
        assert!(accumulate("sum", None, Value::number(f64::INFINITY), 10).is_err());
        assert!(accumulate("sum", None, Value::string("1"), 10).is_err());
        assert_eq!(
            accumulate("sum", Some(&Value::integer(2)), Value::number(0.5), 10).unwrap(),
            Value::number(2.5)
        );
        assert!(accumulate("count", Some(&Value::integer(i64::MAX)), Value::unit(), 10).is_err());
    }
}
