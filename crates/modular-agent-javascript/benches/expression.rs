//! cargo bench -p modular-agent-javascript --bench expression
//! Each row runs in a new process so peaks do not carry across cases.
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Instant;

use modular_agent_core::{
    CancellationToken, ExpressionBinding, InterpreterConfig, ModularAgent, ModuleContext, Value,
};
use modular_agent_javascript::JavaScriptInterpreter;

#[cfg(windows)]
fn memory_kib() -> (usize, usize) {
    use windows_sys::Win32::System::{
        ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
        Threading::GetCurrentProcess,
    };
    let mut counters = PROCESS_MEMORY_COUNTERS::default();
    // SAFETY: the pseudo-handle denotes this process. The buffer is a
    // writable PROCESS_MEMORY_COUNTERS of the exact size passed to Windows.
    unsafe {
        assert_ne!(
            GetProcessMemoryInfo(
                GetCurrentProcess(),
                &mut counters,
                size_of::<PROCESS_MEMORY_COUNTERS>() as u32
            ),
            0
        );
    }
    (
        counters.WorkingSetSize / 1024,
        counters.PeakWorkingSetSize / 1024,
    )
}

#[cfg(target_os = "linux")]
fn memory_kib() -> (usize, usize) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let read = |key: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    (read("VmRSS:"), read("VmHWM:"))
}

#[cfg(not(any(windows, target_os = "linux")))]
fn memory_kib() -> (usize, usize) {
    // Use the platform profiler when resident memory is unavailable here.
    (0, 0)
}

fn measure(case: &str, workers: usize) {
    let agent = ModularAgent::new();
    agent.register_interpreter("javascript", Arc::new(JavaScriptInterpreter));
    let mut module = ExpressionBinding::default();
    // Count first calls using the actual JS global, independently of the
    // expected number of contexts. Configuration time is outside the timer.
    module
        .configure(
            &agent,
            &InterpreterConfig {
                language: "javascript".into(),
                source: "globalThis.seen ? x * 2 : (globalThis.seen = true, -1)".into(),
            },
        )
        .unwrap();
    let (streams, length) = match case {
        "fresh" | "single" => (100_000 / workers, 1),
        "short" => (10_000 / workers, 10),
        "long" => (1, 100_000),
        _ => unreachable!(),
    };
    let start = Barrier::new(workers + 1);
    let ready = Barrier::new(workers + 1);
    let worker = || {
        ready.wait();
        start.wait();
        let mut starts = 0;
        let mut flow = ModuleContext::new().with_cancel_token(CancellationToken::new());
        for _ in 0..streams {
            if case == "fresh" {
                flow = ModuleContext::new().with_cancel_token(CancellationToken::new());
            }
            let mut handle = module.start_stream(&flow).unwrap();
            for i in 0..length {
                let output = handle.evaluate(Value::integer(i as i64), None).unwrap();
                if output == Value::integer(-1) {
                    starts += 1;
                } else {
                    assert_eq!(output, Value::integer(i as i64 * 2));
                }
            }
        }
        starts
    };
    let (baseline, elapsed, starts) = thread::scope(|scope| {
        let threads: Vec<_> = (0..workers).map(|_| scope.spawn(worker)).collect();
        ready.wait();
        let (baseline, _) = memory_kib();
        let time = Instant::now();
        start.wait();
        let starts: usize = threads.into_iter().map(|t| t.join().unwrap()).sum();
        (baseline, time.elapsed(), starts)
    });
    assert_eq!(starts, workers * streams);
    let n = workers * streams * length;
    let (after, peak) = memory_kib();
    println!(
        "{case},{workers},{n},{starts},{:.2},{},{baseline},{peak},{after}",
        elapsed.as_secs_f64() * 1000.,
        elapsed.as_nanos() / n as u128
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("--case") {
        measure(&args.next().unwrap(), args.next().unwrap().parse().unwrap());
        return;
    }
    println!("case,workers,items,VMs,ms,ns/item,baseline_KiB,peak_KiB,after_KiB");
    for case in ["single", "short", "long", "fresh"] {
        for workers in ["1", "2", "4", "8"] {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["--case", case, workers])
                .status()
                .unwrap();
            assert!(status.success());
        }
    }
}
