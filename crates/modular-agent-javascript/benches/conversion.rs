//! cargo bench -p modular-agent-javascript --bench conversion
use std::{alloc::System, hint::black_box, time::Instant};

use modular_agent_core::{Value, value_object};
use modular_agent_javascript::ValueAdapter;
use rquickjs::{CatchResultExt, Context, Function, Runtime, allocator::RustAllocator};
use stats_alloc::{INSTRUMENTED_SYSTEM, Region, StatsAlloc};

#[global_allocator]
static ALLOC: &StatsAlloc<System> = &INSTRUMENTED_SYSTEM;

fn measure(n: usize, mut run: impl FnMut() -> Value) -> (usize, usize, u128) {
    black_box(run());
    let mut samples = [(); 5].map(|_| {
        let region = Region::new(ALLOC);
        let start = Instant::now();
        for _ in 0..n {
            black_box(run());
        }
        let time = start.elapsed();
        let stats = region.change();
        (
            (stats.allocations + stats.reallocations) / n,
            stats.bytes_allocated / n,
            time.as_nanos() / n as u128,
        )
    });
    samples.sort_by_key(|sample| sample.2);
    samples[2]
}

fn main() {
    // Route QuickJS allocations through the counting allocator only in this bench.
    let runtime = Runtime::new_with_alloc(RustAllocator).unwrap();
    let context = Context::full(&runtime).unwrap();
    context.with(|ctx| {
        let adapter = ValueAdapter::new(&ctx).catch(&ctx).unwrap();
        let inputs = [1, 1024, 102400].map(|kib| {
            let docs = (0..kib).map(|_| Value::string("a".repeat(1024))).collect();
            (
                kib,
                Value::object(value_object! {
                    "docs" => Value::array(docs),
                    "meta" => Value::object(value_object! {"active" => Value::Boolean(true)}),
                }),
            )
        });
        println!("expression,KiB,allocations/op,bytes/op,ns/op");
        for expression in [
            "x.meta.active",
            "x",
            "({data:x})",
            "update(x,['meta','active'],false)",
            "x.docs.length",
            "x.docs[0]",
        ] {
            let function: Function = ctx.eval(format!("(x, update) => {expression}")).unwrap();
            let mut baseline = None;
            for (kib, input) in &inputs {
                let (count, bytes, time) = measure(1000, || {
                    adapter.call(&function, input.clone()).catch(&ctx).unwrap()
                });
                println!("\"{expression}\",{kib},{count},{bytes},{time}");
                // Allow small variations in VM bookkeeping, never payload growth.
                assert!(bytes <= *baseline.get_or_insert(bytes) + 1024);
            }
        }
        let length: Function = ctx.eval("x => x.length").unwrap();
        for (kib, _) in &inputs {
            let input = Value::string("a".repeat(*kib * 1024));
            let (count, bytes, time) = measure(1, || {
                adapter.call(&length, input.clone()).catch(&ctx).unwrap()
            });
            println!("string.length,{kib},{count},{bytes},{time}");
        }
    });
}
