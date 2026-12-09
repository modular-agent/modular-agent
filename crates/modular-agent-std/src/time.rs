use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::vec;

use chrono::{DateTime, Local, Utc};
use cron::Schedule;
use log;
use modular_agent_core::{
    AsModule, Error, ModularAgent, Module, ModuleContext, ModuleData, ModuleOutput, ModuleSpec,
    ModuleStatus, Result, Value, async_trait, modular_agent,
};
use regex::Regex;
use tokio::task::JoinHandle;

const CATEGORY: &str = "Std/Time";

const PORT_TIME: &str = "time";
const PORT_VALUE: &str = "value";
const PORT_UNIT: &str = "unit";

const CONFIG_DELAY: &str = "delay";
const CONFIG_DELAY_PATH: &str = "delay_path";
const CONFIG_CAPACITY: &str = "capacity";
const CONFIG_INTERVAL: &str = "interval";
const CONFIG_SCHEDULE: &str = "schedule";

const DELAY_MS_DEFAULT: i64 = 1000; // 1 second in milliseconds
const CAPACITY_DEFAULT: i64 = 10;
const INTERVAL_DEFAULT: &str = "10s";
const THROTTLE_INTERVAL_DEFAULT: &str = "1s";

/// Delays output by a specified time.
///
/// Each managed Stream snapshots its settings when it starts. Independent streams
/// can wait concurrently; exceeding the Stream capacity fails the execution.
/// # Ports
/// - Input `value`: A Value or Stream of values to delay.
/// - Output `value`: Delayed values and, for Streams, an explicit completion.
/// # Configuration
/// - `delay`: Fixed nonnegative delay in milliseconds (default 1000).
/// - `delay_path`: Optional input field selecting an integer delay in milliseconds.
/// - `capacity`: Maximum simultaneous waiting streams (default 10).
#[modular_agent(
    title = "Delay",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_VALUE],
    integer_config(name = CONFIG_DELAY, default = DELAY_MS_DEFAULT, title = "delay (ms)"),
    string_config(name = CONFIG_DELAY_PATH, default = "", description = "Optional input field containing a nonnegative delay in milliseconds", detail),
    integer_config(name = CONFIG_CAPACITY, default = CAPACITY_DEFAULT),
    hint(color=2),
)]
struct DelayModule {
    data: ModuleData,
    num_waiting_data: Arc<Mutex<i64>>,
    #[cfg(feature = "structured-execution")]
    stream_workers: Arc<
        Mutex<
            std::collections::HashMap<
                modular_agent_core::StreamId,
                modular_agent_core::ExecutionHandle,
            >,
        >,
    >,
}

fn item_delay(value: &Value, path: &str, fixed: i64) -> Result<Duration> {
    let ms = if path.is_empty() {
        fixed
    } else {
        crate::data::get_nested_value(value, &path.split('.').collect::<Vec<_>>())
            .and_then(|v| v.as_i64())
            .ok_or_else(|| Error::InvalidValue(format!("{path} must contain an integer delay")))?
    };
    if ms < 0 {
        return Err(Error::InvalidValue("delay must be nonnegative".into()));
    }
    Ok(Duration::from_millis(ms as u64))
}

#[cfg(feature = "structured-execution")]
struct DelayWorker {
    workers: Arc<
        Mutex<
            std::collections::HashMap<
                modular_agent_core::StreamId,
                modular_agent_core::ExecutionHandle,
            >,
        >,
    >,
    stream: modular_agent_core::StreamId,
}
#[cfg(feature = "structured-execution")]
impl Drop for DelayWorker {
    fn drop(&mut self) {
        self.workers.lock().unwrap().remove(&self.stream);
    }
}

#[async_trait]
impl AsModule for DelayModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            num_waiting_data: Arc::new(Mutex::new(0)),
            #[cfg(feature = "structured-execution")]
            stream_workers: Arc::new(Mutex::new(std::collections::HashMap::new())),
        })
    }

    #[cfg(feature = "structured-execution")]
    async fn stop(&mut self) -> Result<()> {
        let handles = self
            .stream_workers
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for handle in &handles {
            handle.cancel();
        }
        for handle in handles {
            handle.wait().await;
        }
        Ok(())
    }

    fn allows_stream_adapter(&self) -> bool {
        false
    }

    #[cfg(feature = "structured-execution")]
    async fn process_stream(
        &mut self,
        ctx: ModuleContext,
        _: String,
        input: modular_agent_core::StreamInput,
    ) -> Result<()> {
        use modular_agent_core::{ExecutionLocal, StreamInput, StreamNotification};
        let scope = ctx
            .execution()
            .ok_or_else(|| Error::ExecutionContract("missing execution".into()))?
            .clone();
        let key = ExecutionLocal::<tokio::sync::mpsc::Sender<(ModuleContext, StreamInput)>>::new(
            self.id(),
            format!("delay:{}", input.stream_id.0),
        );
        let sender = match key.with(&scope, |s| s.cloned())? {
            Some(sender) => sender,
            None => {
                let config = self.configs()?;
                let capacity = config.get_integer_or(CONFIG_CAPACITY, CAPACITY_DEFAULT);
                if capacity <= 0 {
                    return Err(Error::InvalidConfig("capacity must be positive".into()));
                }
                let delay = config.get_integer_or(CONFIG_DELAY, DELAY_MS_DEFAULT);
                let path = config.get_string_or_default(CONFIG_DELAY_PATH);
                {
                    let mut workers = self.stream_workers.lock().unwrap();
                    if workers.len() >= capacity as usize {
                        return Err(Error::ExecutionContract(
                            "Delay stream capacity exceeded".into(),
                        ));
                    }
                    workers.insert(input.stream_id, scope.handle());
                }
                let guard = DelayWorker {
                    workers: self.stream_workers.clone(),
                    stream: input.stream_id,
                };
                let (tx, mut rx) = tokio::sync::mpsc::channel::<(ModuleContext, StreamInput)>(1);
                let (ma, id) = (self.ma().clone(), self.id().to_owned());
                scope.spawn_task(async move {
                    let _guard = guard;
                    while let Some((ctx, input)) = rx.recv().await {
                        let end = matches!(&input.notification, StreamNotification::End(_));
                        let item = if let StreamNotification::Item(value) = &input.notification {
                            tokio::time::sleep(item_delay(value, &path, delay)?).await;
                            Some(value.clone())
                        } else {
                            None
                        };
                        crate::streams::forward(
                            &ma,
                            &id,
                            ctx.clone(),
                            input,
                            vec![(PORT_VALUE, item)],
                        )
                        .await?;
                        if end {
                            return Ok(());
                        }
                    }
                    Err(Error::ExecutionContract(
                        "Delay input closed without an end".into(),
                    ))
                })?;
                key.insert(&scope, tx.clone())?;
                tx
            }
        };
        let end = matches!(&input.notification, StreamNotification::End(_));
        sender
            .send((ctx, input))
            .await
            .map_err(|_| Error::ExecutionClosed)?;
        if end {
            key.take(&scope)?;
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        let config = self.configs()?;
        let delay_ms = config.get_integer_or(CONFIG_DELAY, DELAY_MS_DEFAULT);
        let delay = item_delay(
            &value,
            &config.get_string_or_default(CONFIG_DELAY_PATH),
            delay_ms,
        )?;
        let capacity = config.get_integer_or(CONFIG_CAPACITY, CAPACITY_DEFAULT);

        // To avoid generating too many timers
        {
            let num_waiting_data = self.num_waiting_data.clone();
            let mut num_waiting_data = num_waiting_data.lock().unwrap();
            if *num_waiting_data >= capacity {
                return Ok(());
            }
            *num_waiting_data += 1;
        }

        tokio::time::sleep(delay).await;

        self.output(ctx.clone(), port, value.clone()).await?;

        let mut num_waiting_data = self.num_waiting_data.lock().unwrap();
        *num_waiting_data -= 1;

        Ok(())
    }
}

// Interval Timer Module
#[modular_agent(
    title = "Interval Timer",
    description = "Outputs a unit signal at specified intervals",
    category = CATEGORY,
    outputs = [PORT_UNIT],
    string_config(name = CONFIG_INTERVAL, default = INTERVAL_DEFAULT, description = "(ex. 10s, 5m, 100ms, 1h, 1d)"),
    hint(color=2),
)]
struct IntervalTimerModule {
    data: ModuleData,
    timer_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    interval_ms: u64,
}

impl IntervalTimerModule {
    fn start_timer(&mut self) -> Result<()> {
        let timer_handle = self.timer_handle.clone();
        let interval_ms = self.interval_ms;

        let ma = self.ma().clone();
        let module_id = self.id().to_string();
        let handle = self.runtime()?.spawn(async move {
            loop {
                // Sleep for the configured interval
                tokio::time::sleep(tokio::time::Duration::from_millis(interval_ms)).await;

                // Check if we've been stopped
                if let Ok(handle) = timer_handle.lock()
                    && handle.is_none()
                {
                    break;
                }

                // Create a unit output. A full connection makes the timer
                // wait here, so ticks do not pile up behind a slow consumer.
                if let Err(e) = ma
                    .send_module_out(
                        module_id.clone(),
                        ModuleContext::new(),
                        PORT_UNIT.to_string(),
                        Value::unit(),
                    )
                    .await
                {
                    log::error!("Failed to send interval timer output: {}", e);
                }
            }
        });

        // Store the timer handle
        if let Ok(mut timer_handle) = self.timer_handle.lock() {
            *timer_handle = Some(handle);
        }

        Ok(())
    }

    fn stop_timer(&mut self) -> Result<()> {
        // Cancel the timer
        if let Ok(mut timer_handle) = self.timer_handle.lock()
            && let Some(handle) = timer_handle.take()
        {
            handle.abort();
        }
        Ok(())
    }
}

#[async_trait]
impl AsModule for IntervalTimerModule {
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
            "IntervalTimerModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let interval = spec
            .configs
            .as_ref()
            .ok_or(Error::NoConfig)?
            .get_string_or(CONFIG_INTERVAL, INTERVAL_DEFAULT);
        let interval_ms = parse_duration_to_ms(&interval)?;

        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            timer_handle: Default::default(),
            interval_ms,
        })
    }

    async fn start(&mut self) -> Result<()> {
        self.start_timer()
    }

    async fn stop(&mut self) -> Result<()> {
        self.stop_timer()
    }

    fn configs_changed(&mut self) -> Result<()> {
        // Check if interval has changed
        let interval = self.configs()?.get_string(CONFIG_INTERVAL)?;
        let new_interval = parse_duration_to_ms(&interval)?;
        if new_interval != self.interval_ms {
            self.interval_ms = new_interval;
            if *self.status() == ModuleStatus::Start {
                // Restart the timer with the new interval
                self.stop_timer()?;
                self.start_timer()?;
            }
        }
        Ok(())
    }
}

// OnStart
/// Outputs a unit signal once when the patch starts.
///
/// The signal is sent once every module of the patch can take input, so it
/// reaches the modules it is connected to wherever they are in the patch. A
/// module that is still starting up gets it when its startup is done.
///
/// Starting this module by itself in a running patch sends the signal again.
///
/// # Ports
/// - Output `unit`: The unit signal
///
/// # Configuration
/// - `delay`: Milliseconds to wait before sending the signal (default: 0).
///   Stopping the patch during the wait cancels the signal.
#[modular_agent(
    title = "On Start",
    category = CATEGORY,
    outputs = [PORT_UNIT],
    integer_config(name = CONFIG_DELAY, default = 0, title = "delay (ms)"),
    hint(color=2),
)]
struct OnStartModule {
    data: ModuleData,
}

#[async_trait]
impl AsModule for OnStartModule {
    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        Ok(Self {
            data: ModuleData::new(ma, id, spec),
        })
    }

    async fn patch_started(&mut self) -> Result<()> {
        let delay_ms = self.configs()?.get_integer_or(CONFIG_DELAY, 0);
        if delay_ms > 0 {
            // Waited here and not in a spawned task, so that stopping the
            // module drops the wait along with the signal.
            tokio::time::sleep(Duration::from_millis(delay_ms as u64)).await;
        }
        self.output(ModuleContext::new(), PORT_UNIT, Value::unit())
            .await
    }
}

// Schedule Timer Module
#[modular_agent(
    title = "Schedule Timer",
    category = CATEGORY,
    outputs = [PORT_TIME],
    string_config(name = CONFIG_SCHEDULE, default = "0 0 * * * *", description = "sec min hour day month week year"),
    hint(color=2),
)]
struct ScheduleTimerModule {
    data: ModuleData,
    cron_schedule: Option<Schedule>,
    timer_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl ScheduleTimerModule {
    fn start_timer(&mut self) -> Result<()> {
        let Some(schedule) = &self.cron_schedule else {
            return Err(Error::InvalidConfig("No schedule defined".into()));
        };

        let ma = self.ma().clone();
        let module_id = self.id().to_string();
        let timer_handle = self.timer_handle.clone();
        let schedule = schedule.clone();

        let handle = self.runtime()?.spawn(async move {
            loop {
                // Calculate the next time this schedule should run
                let now: DateTime<Utc> = Utc::now();
                let next = match schedule.upcoming(Utc).next() {
                    Some(next_time) => next_time,
                    None => {
                        log::error!("No upcoming schedule times found");
                        break;
                    }
                };

                // Calculate the duration until the next scheduled time
                let duration = match (next - now).to_std() {
                    Ok(duration) => duration,
                    Err(e) => {
                        log::error!("Failed to calculate duration until next schedule: {}", e);
                        // If we can't calculate the duration, sleep for a short time and try again
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        continue;
                    }
                };

                let next_local = next.with_timezone(&Local);
                log::debug!(
                    "Scheduling timer for '{}' to fire at {} (in {:?})",
                    module_id,
                    next_local.format("%Y-%m-%d %H:%M:%S %z"),
                    duration
                );

                // Sleep until the next scheduled time
                tokio::time::sleep(duration).await;

                // Check if we've been stopped
                if let Ok(handle) = timer_handle.lock()
                    && handle.is_none()
                {
                    break;
                }

                // Get the current local timestamp (in seconds)
                let current_local_time = Local::now().timestamp();

                // Output the timestamp as an integer
                if let Err(e) = ma
                    .send_module_out(
                        module_id.clone(),
                        ModuleContext::new(),
                        PORT_TIME.to_string(),
                        Value::integer(current_local_time),
                    )
                    .await
                {
                    log::error!("Failed to send schedule timer output: {}", e);
                }
            }
        });

        // Store the timer handle
        if let Ok(mut timer_handle) = self.timer_handle.lock() {
            *timer_handle = Some(handle);
        }

        Ok(())
    }

    fn stop_timer(&mut self) -> Result<()> {
        // Cancel the timer
        if let Ok(mut timer_handle) = self.timer_handle.lock()
            && let Some(handle) = timer_handle.take()
        {
            handle.abort();
        }
        Ok(())
    }

    fn parse_schedule(&mut self, schedule_str: &str) -> Result<()> {
        if schedule_str.trim().is_empty() {
            self.cron_schedule = None;
            return Ok(());
        }

        let schedule = Schedule::from_str(schedule_str).map_err(|e| {
            Error::InvalidConfig(format!("Invalid cron schedule '{}': {}", schedule_str, e))
        })?;
        self.cron_schedule = Some(schedule);
        Ok(())
    }
}

#[async_trait]
impl AsModule for ScheduleTimerModule {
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
            "ScheduleTimerModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let schedule_str = spec
            .configs
            .as_ref()
            .map(|cfg| cfg.get_string(CONFIG_SCHEDULE))
            .transpose()?;

        let mut module = Self {
            data: ModuleData::new(ma, id, spec),
            cron_schedule: None,
            timer_handle: Default::default(),
        };

        if let Some(schedule_str) = schedule_str
            && !schedule_str.is_empty()
        {
            module.parse_schedule(&schedule_str)?;
        }

        Ok(module)
    }

    async fn start(&mut self) -> Result<()> {
        if self.cron_schedule.is_some() {
            self.start_timer()?;
        }
        Ok(())
    }

    async fn stop(&mut self) -> Result<()> {
        self.stop_timer()
    }

    fn configs_changed(&mut self) -> Result<()> {
        // Check if schedule has changed
        let schedule_str = self.configs()?.get_string(CONFIG_SCHEDULE)?;
        self.parse_schedule(&schedule_str)?;

        if *self.status() == ModuleStatus::Start {
            // Restart the timer with the new schedule
            self.stop_timer()?;
            if self.cron_schedule.is_some() {
                self.start_timer()?;
            }
        }
        Ok(())
    }
}

// Throttle module
#[modular_agent(
    title = "Throttle Time",
    category = CATEGORY,
    inputs = [PORT_VALUE],
    outputs = [PORT_VALUE],
    string_config(name = CONFIG_INTERVAL, default = THROTTLE_INTERVAL_DEFAULT, description = "(ex. 10s, 5m, 100ms, 1h, 1d)"),
    integer_config(name = CONFIG_CAPACITY, description = "0: no data, -1: all data"),
    hint(color=2),
)]
struct ThrottleTimeModule {
    data: ModuleData,
    timer_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    interval_ms: u64,
    capacity: i64,
    waiting_data: Arc<Mutex<Vec<(ModuleContext, String, Value)>>>,
}

impl ThrottleTimeModule {
    fn start_timer(&mut self) -> Result<()> {
        let timer_handle = self.timer_handle.clone();
        let interval_ms = self.interval_ms;

        let waiting_data = self.waiting_data.clone();
        let ma = self.ma().clone();
        let module_id = self.id().to_string();

        let handle = self.runtime()?.spawn(async move {
            loop {
                // Sleep for the configured interval
                tokio::time::sleep(tokio::time::Duration::from_millis(interval_ms)).await;

                // Check if we've been stopped
                if timer_handle.lock().unwrap().is_none() {
                    break;
                }

                // If there are data waiting, output the first one. The locks
                // are released first: the send waits while the connection
                // is full.
                let next = {
                    let mut wd = waiting_data.lock().unwrap();
                    (!wd.is_empty()).then(|| wd.remove(0))
                };
                if let Some((ctx, port, data)) = next {
                    ma.send_module_out(module_id.clone(), ctx, port, data)
                        .await
                        .unwrap_or_else(|e| {
                            log::error!("Failed to send delayed output: {}", e);
                        });
                }

                // If there are no data waiting, we stop the timer
                let mut handle = timer_handle.lock().unwrap();
                if waiting_data.lock().unwrap().is_empty() {
                    handle.take();
                    break;
                }
            }
        });

        // Store the timer handle
        if let Ok(mut timer_handle) = self.timer_handle.lock() {
            *timer_handle = Some(handle);
        }

        Ok(())
    }

    fn stop_timer(&mut self) -> Result<()> {
        // Cancel the timer
        if let Ok(mut timer_handle) = self.timer_handle.lock()
            && let Some(handle) = timer_handle.take()
        {
            handle.abort();
        }
        Ok(())
    }
}

#[async_trait]
impl AsModule for ThrottleTimeModule {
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
            "ThrottleTimeModule does not yet support managed streams".into(),
        ))
    }

    fn new(ma: ModularAgent, id: String, spec: ModuleSpec) -> Result<Self> {
        let interval = spec
            .configs
            .as_ref()
            .ok_or(Error::NoConfig)?
            .get_string_or(CONFIG_INTERVAL, THROTTLE_INTERVAL_DEFAULT);
        let interval_ms = parse_duration_to_ms(&interval)?;

        let capacity = spec
            .configs
            .as_ref()
            .ok_or(Error::NoConfig)?
            .get_integer_or(CONFIG_CAPACITY, 0);

        Ok(Self {
            data: ModuleData::new(ma, id, spec),
            timer_handle: Default::default(),
            interval_ms,
            capacity,
            waiting_data: Arc::new(Mutex::new(vec![])),
        })
    }

    async fn stop(&mut self) -> Result<()> {
        self.stop_timer()
    }

    fn configs_changed(&mut self) -> Result<()> {
        // Check if interval has changed
        let interval = self.configs()?.get_string(CONFIG_INTERVAL)?;
        let new_interval = parse_duration_to_ms(&interval)?;
        if new_interval != self.interval_ms {
            self.interval_ms = new_interval;
        }

        // Check if capacity has changed
        let capacity = self.configs()?.get_integer(CONFIG_CAPACITY)?;
        if self.capacity != capacity {
            let mut wd = self.waiting_data.lock().unwrap();
            let wd_len = wd.len();
            if capacity >= 0 && wd_len > (capacity as usize) {
                // If we have reached the max data to keep, we drop the oldest one
                wd.drain(0..(wd_len - (capacity as usize)));
            }
            self.capacity = capacity;
        }
        Ok(())
    }

    async fn process(&mut self, ctx: ModuleContext, port: String, value: Value) -> Result<()> {
        if self.timer_handle.lock().unwrap().is_some() {
            // If the timer is running, we just add the data to the waiting list
            let mut wd = self.waiting_data.lock().unwrap();

            // If capacity is 0, we don't need to keep any data
            if self.capacity == 0 {
                return Ok(());
            }

            wd.push((ctx, port, value));
            if self.capacity > 0 && wd.len() > self.capacity as usize {
                // If we have reached the max data to keep, we drop the oldest one
                wd.remove(0);
            }

            return Ok(());
        }

        // Start the timer
        self.start_timer()?;

        // Output the data
        self.output(ctx, port, value).await?;

        Ok(())
    }
}

// Parse time duration strings like "2s", "10m", "200ms"
pub(crate) fn parse_duration_to_ms(duration_str: &str) -> Result<u64> {
    const MIN_DURATION: u64 = 10;

    // Regular expression to match number followed by optional unit
    let re = Regex::new(r"^(\d+)(?:([a-zA-Z]+))?$").expect("Failed to compile regex");

    if let Some(captures) = re.captures(duration_str.trim()) {
        let value: u64 = captures.get(1).unwrap().as_str().parse().map_err(|e| {
            Error::InvalidConfig(format!(
                "Invalid number in duration '{}': {}",
                duration_str, e
            ))
        })?;

        // Get the unit if present, default to "s" (seconds)
        let unit = captures
            .get(2)
            .map_or("s".to_string(), |m| m.as_str().to_lowercase());

        // Convert to milliseconds based on unit
        let milliseconds = match unit.as_str() {
            "ms" => value,               // already in milliseconds
            "s" => value * 1000,         // seconds to milliseconds
            "m" => value * 60 * 1000,    // minutes to milliseconds
            "h" => value * 3600 * 1000,  // hours to milliseconds
            "d" => value * 86400 * 1000, // days to milliseconds
            _ => {
                return Err(Error::InvalidConfig(format!("Unknown time unit: {}", unit)));
            }
        };

        // Ensure we don't return less than the minimum duration
        Ok(std::cmp::max(milliseconds, MIN_DURATION))
    } else {
        // If the string doesn't match the pattern, try to parse it as a plain number
        // and assume it's in seconds
        let value: u64 = duration_str.parse().map_err(|e| {
            Error::InvalidConfig(format!("Invalid duration format '{}': {}", duration_str, e))
        })?;
        Ok(std::cmp::max(value * 1000, MIN_DURATION)) // Convert to ms
    }
}
