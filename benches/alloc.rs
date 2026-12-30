//! Small reproducible allocation-throughput comparison.
//!
//! Run with: cargo bench --bench alloc
//!
//! This measures allocation only. System allocations are retained until the
//! timed section ends; deallocation and arena construction are excluded.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::time::{Duration, Instant};
use vanta_alloc::BumpAllocator;

const OPS: usize = 100_000;
const ROUNDS: usize = 51;
const BLOCK_SIZE: usize = 64;
const ALIGNMENT: usize = 16;

fn bump_round() -> Duration {
    let arena = BumpAllocator::new(OPS * BLOCK_SIZE + 4096);
    let layout = Layout::from_size_align(BLOCK_SIZE, ALIGNMENT).unwrap();
    let warmup = arena.try_alloc(layout).unwrap();
    black_box(warmup);

    let mut allocations = Vec::with_capacity(OPS);
    let started = Instant::now();
    for _ in 0..OPS {
        let ptr = arena.try_alloc(layout).unwrap();
        allocations.push(black_box(ptr));
    }
    let elapsed = started.elapsed();
    black_box(&allocations);
    elapsed
}

fn system_round() -> Duration {
    let layout = Layout::from_size_align(BLOCK_SIZE, ALIGNMENT).unwrap();
    let warmup = unsafe { System.alloc(layout) };
    assert!(!warmup.is_null());
    unsafe { System.dealloc(warmup, layout) };

    let mut allocations = Vec::with_capacity(OPS);
    let started = Instant::now();
    for _ in 0..OPS {
        let ptr = unsafe { System.alloc(layout) };
        assert!(!ptr.is_null());
        allocations.push(black_box(ptr));
    }
    let elapsed = started.elapsed();
    for ptr in allocations {
        unsafe { System.dealloc(ptr, layout) };
    }
    elapsed
}

fn percentile(samples: &mut [Duration], percentile: usize) -> Duration {
    samples.sort_unstable();
    samples[((samples.len() - 1) * percentile).div_ceil(100)]
}

fn report(name: &str, p50: Duration, p99: Duration) {
    let p50_seconds = p50.as_secs_f64();
    println!(
        "{name:>12}: throughput_p50={:>10.2} M alloc/s latency_p50={:>8.2} ns latency_p99={:>8.2} ns",
        OPS as f64 / p50_seconds / 1_000_000.0,
        p50_seconds * 1_000_000_000.0 / OPS as f64,
        p99.as_secs_f64() * 1_000_000_000.0 / OPS as f64
    );
}

fn main() {
    println!(
        "allocation-only benchmark: {OPS} blocks/round, {BLOCK_SIZE}-byte blocks, {ALIGNMENT}-byte alignment, median of {ROUNDS} rounds"
    );
    let mut bump_samples = (0..ROUNDS).map(|_| bump_round()).collect::<Vec<_>>();
    let mut system_samples = (0..ROUNDS).map(|_| system_round()).collect::<Vec<_>>();
    let bump_p50 = percentile(&mut bump_samples, 50);
    let bump_p99 = percentile(&mut bump_samples, 99);
    let system_p50 = percentile(&mut system_samples, 50);
    let system_p99 = percentile(&mut system_samples, 99);
    report("vanta-alloc", bump_p50, bump_p99);
    report("System", system_p50, system_p99);
    println!("No universal performance claim: results depend on CPU, OS and allocator.");
}
