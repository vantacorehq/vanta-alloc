# VANTA-ALLOC

[![CI](https://github.com/vantacorehq/vanta-alloc/actions/workflows/ci.yml/badge.svg)](https://github.com/vantacorehq/vanta-alloc/actions/workflows/ci.yml) ![Rust](https://img.shields.io/badge/Rust-2021-DEA584?logo=rust&logoColor=white) ![License: MIT](https://img.shields.io/badge/License-MIT-8A7BDA)

<p align="center">
  <img src="docs/architecture.svg" alt="Arena allocation" width="100%">
</p>
A Rust bump allocator backed by native virtual memory.

VANTA-ALLOC reserves a contiguous region and serves aligned allocations by advancing an atomic cursor. It provides platform mapping backends for Linux, macOS, and Windows, an explicit arena reset contract, and a `GlobalAlloc` fallback to the system allocator when the region cannot satisfy an allocation.

## Allocation path

```text
BumpAllocator::new
       |
reserve virtual memory
       |
atomic cursor reservation
       |
  +----+-------------------+
  |                        |
layout fits             exhausted
  |                        |
arena pointer         AllocError / system fallback
```

## Behavior

- The mapping is created lazily on first use; `warm_up()` can perform it in advance.
- An atomic compare-and-swap cursor reserves non-overlapping aligned spans.
- Individual deallocation does not reclaim arena space.
- `try_alloc` returns `AllocError` when the requested layout does not fit.
- `GlobalAlloc` delegates allocations that do not fit to the system allocator.
- `try_alloc_zeroed` clears the complete requested layout.
- `stats()` reports capacity, cursor, remaining bytes, successful bump reservations, and mapping state.

The statistics fields are independent atomic snapshots; they are not a linearizable view during concurrent allocation.

## Rust API

```rust
use std::alloc::Layout;
use vanta_alloc::BumpAllocator;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let arena = BumpAllocator::new(1024 * 1024);
    arena.warm_up()?;

    let layout = Layout::from_size_align(128, 64)?;
    let _block = arena.try_alloc_zeroed(layout)?;

    let snapshot = arena.stats();
    assert!(snapshot.mapped);
    assert!(snapshot.bump_allocations >= 1);
    Ok(())
}
```

## Build and verify

```bash
cargo test
cargo build --release
cargo bench --bench alloc
```

The release executable reports allocator state around sample `Vec` allocations. The benchmark warms both the arena and platform allocator, retains allocations during the timed section, reports p50/p99 latency and p50 throughput across 51 rounds, and excludes deallocation and arena construction. CI archives the release benchmark output from Ubuntu; results are specific to that runner. Results are machine-specific measurements, not portable performance guarantees.

## Safety contract

`reset(&mut self)` is unsafe. Before resetting, the caller must ensure that no live object, reference, or pointer relies on any allocation in the region. Reset does not run destructors. The allocator does not track object lifetimes.

The allocator supports Linux, macOS, and Windows. Other operating systems are rejected at compile time until a native mapping backend is provided.

## License

See [LICENSE](LICENSE).
