<p align="center">
  <img src="banner.svg" alt="banner" width="100%">
</p>

# VANTA-ALLOC

**ZERO-DEPENDENCY BUMP ALLOCATOR.**

## Overview

`VANTA-ALLOC` is a global bump allocator. `BumpAllocator::new` reserves one region with native Linux `mmap` or Windows `VirtualAlloc` on first use and serves allocations by advancing an atomic cursor. Individual `deallocate` of a pointer inside that region does not rewind the cursor. If the region cannot satisfy a layout, `try_alloc` returns `Err(AllocError)` and the `GlobalAlloc` implementation falls back to the system allocator.

The release binary prints the cursor before and after it builds two `Vec`s, the bump-allocation counter, and the mapped base address.

Supported targets are Linux and Windows. Other operating systems are rejected at compile time until a native mapping backend is added.

## Behavior

1. **Mapped region:** Linux uses `mmap`; Windows uses `VirtualAlloc`.
2. **Bump allocation:** compare-and-swap reserves an aligned span and returns a pointer into the region.
3. **No individual reclaim:** `deallocate` of an in-region pointer leaves the cursor where it is.
4. **Exhaustion:** `try_alloc` fails when the cursor would pass the end of the region.
5. **Arena reuse:** `unsafe reset(&mut self)` rewinds the cursor only when the caller has retired every previous allocation; it does not run destructors.

Most unit tests use caller-provided buffers; a separate backend test exercises the native lazy mapping path.

## Build & Run

```bash
cargo test
cargo build --release
./target/release/vanta-alloc
```

## Benchmark

Run the allocation-only comparison against the platform system allocator:

```bash
cargo bench --bench alloc
```

The benchmark warms both allocators, retains allocations during the timed
section, reports the median of nine rounds, and excludes deallocation and
arena construction. Treat the result as machine-specific measurement, not a
portable speed guarantee.
