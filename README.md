<p align="center">
  <img src="banner.svg" alt="VANTA-ALLOC — native mapped arena allocator" width="100%">
</p>

# VANTA-ALLOC

**A zero-dependency bump allocator backed by native virtual memory.**

VANTA-ALLOC reserves a contiguous region and serves aligned allocations by advancing an atomic cursor. The implementation provides Linux, macOS and Windows mapping backends, a caller-visible allocation path, and an explicit arena reset contract.

## Allocation model

```text
BumpAllocator::new
       │
       ▼
reserve virtual memory
  Linux: mmap
  Windows: VirtualAlloc
       │
       ▼
atomic cursor reservation
       │
       ├── layout fits ──► return aligned arena pointer
       │
       └── exhausted ───► try_alloc returns AllocError
                              │
                              ▼
                    GlobalAlloc fallback
                    to system allocator
```

## Semantics

- **One mapped region:** native memory is reserved lazily on first use.
- **Atomic bump cursor:** compare-and-swap reserves a non-overlapping aligned span.
- **No individual reclaim:** deallocating an in-region pointer does not rewind the cursor.
- **Explicit reset:** `unsafe reset(&mut self)` rewinds the arena only after every prior allocation has been retired. It does not run destructors.
- **Exhaustion:** `try_alloc` returns `AllocError` when the requested layout does not fit.
- **Fallback:** the `GlobalAlloc` implementation delegates an allocation to the system allocator when the arena cannot satisfy it.

Linux, macOS and Windows are supported. Other operating systems are rejected at compile time until a native mapping backend is implemented.

## Build and run

```bash
cargo test
cargo build --release
./target/release/vanta-alloc
```

The release executable reports the cursor before and after constructing two `Vec` values, the bump-allocation counter, and the mapped base address.

## Runtime controls and diagnostics

```rust
use std::alloc::Layout;
use vanta_alloc::BumpAllocator;

let arena = BumpAllocator::new(1024 * 1024);
arena.warm_up()?; // perform the OS mapping before latency-sensitive work

let layout = Layout::from_size_align(128, 64)?;
let block = arena.try_alloc_zeroed(layout)?;
let snapshot = arena.stats();
assert!(snapshot.mapped);
assert!(snapshot.bump_allocations >= 1);
# Ok::<(), Box<dyn std::error::Error>>(())
```

- warm_up maps the backing region without consuming arena capacity.
- try_alloc_zeroed reserves a normally aligned block and clears the complete requested layout before returning it.
- stats reports capacity, cursor, remaining bytes, successful bump reservations and mapping state. Its fields are independent atomic snapshots, not a linearizable view during concurrent allocation.

## Benchmark

```bash
cargo bench --bench alloc
```

The benchmark warms both the arena and platform allocator, retains allocations during the timed section, reports the median of nine rounds, and excludes deallocation and arena construction. Results are machine-specific measurements, not portable speed guarantees.

## Safety contract

Reset is an unsafe lifetime boundary: callers must ensure that no live object, reference, or pointer still relies on any allocation in the region. The allocator does not track object lifetimes and cannot run destructors on reset. Use the system allocator fallback for allocations that do not fit the mapped region.

## License

See [LICENSE](LICENSE).
