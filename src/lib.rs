//! Fixed-capacity atomic bump allocator backed by native virtual memory.
//!
//! Individual deallocation does not rewind the cursor. The mapped region is
//! requested through the native OS mapping backend on first use of a [`BumpAllocator::new`] value.
//! A caller-provided region ([`BumpAllocator::from_region`]) is used by tests
//! and does not call `mmap`. When the bump region cannot satisfy a layout,
//! [`try_alloc`] returns `Err`. The `GlobalAlloc` impl falls back to the
//! system allocator in that case so a process is not aborted, and
//! `dealloc` of those system pointers is forwarded. Pointers inside the bump
//! region are not reclaimed.

use std::alloc::{GlobalAlloc, Layout, System};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::raw::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[cfg(any(target_os = "linux", target_os = "macos"))]
const PROT_READ: i32 = 1;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const PROT_WRITE: i32 = 2;
#[cfg(any(target_os = "linux", target_os = "macos"))]
const MAP_PRIVATE: i32 = 0x02;
#[cfg(target_os = "linux")]
const MAP_ANONYMOUS: i32 = 0x20;
#[cfg(target_os = "macos")]
const MAP_ANONYMOUS: i32 = 0x1000;

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe extern "C" {
    fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> i32;
}

#[cfg(windows)]
use std::ffi::c_void;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(
        address: *mut c_void,
        size: usize,
        allocation_type: u32,
        protect: u32,
    ) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, free_type: u32) -> i32;
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
compile_error!("vanta-alloc currently supports Linux, macOS and Windows targets");

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn map_region(size: usize) -> Option<*mut u8> {
    let ptr = unsafe {
        mmap(
            std::ptr::null_mut(),
            size,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if ptr.is_null() || ptr == usize::MAX as *mut c_void {
        None
    } else {
        Some(ptr.cast())
    }
}

#[cfg(windows)]
fn map_region(size: usize) -> Option<*mut u8> {
    const MEM_COMMIT_RESERVE: u32 = 0x3000;
    const PAGE_READWRITE: u32 = 0x04;
    let ptr = unsafe {
        VirtualAlloc(
            std::ptr::null_mut(),
            size,
            MEM_COMMIT_RESERVE,
            PAGE_READWRITE,
        )
    };
    (!ptr.is_null()).then(|| ptr.cast())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
unsafe fn unmap_region(ptr: *mut u8, size: usize) {
    let _ = unsafe { munmap(ptr.cast(), size) };
}

#[cfg(windows)]
unsafe fn unmap_region(ptr: *mut u8, _size: usize) {
    const MEM_RELEASE: u32 = 0x8000;
    let _ = unsafe { VirtualFree(ptr.cast(), 0, MEM_RELEASE) };
}

/// Failure to initialize or reserve memory from the fixed bump region.
///
/// The error implements [`std::error::Error`], so allocation failures can be
/// propagated with `?` from functions returning a boxed error.
///
/// ```
/// use std::alloc::Layout;
/// use vanta_alloc::BumpAllocator;
///
/// fn main() -> Result<(), Box<dyn std::error::Error>> {
///     let arena = BumpAllocator::new(1024);
///     arena.warm_up()?;
///     let layout = Layout::from_size_align(128, 64)?;
///     let _block = arena.try_alloc_zeroed(layout)?;
///     Ok(())
/// }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocError;

impl std::fmt::Display for AllocError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the bump allocator cannot satisfy the requested allocation")
    }
}

impl std::error::Error for AllocError {}

/// A diagnostic snapshot of allocator state.
///
/// Fields are loaded independently; concurrent allocations can make the
/// snapshot internally approximate rather than a linearizable transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocatorStats {
    pub capacity: usize,
    pub cursor: usize,
    pub remaining_capacity: usize,
    pub bump_allocations: usize,
    pub mapped: bool,
}

/// Atomic bump cursor over a fixed region.
pub struct BumpAllocator {
    offset: AtomicUsize,
    start: AtomicUsize,
    capacity: usize,
    owns_region: AtomicBool,
    /// Successful bump allocations (not system-allocator fallbacks).
    bump_allocs: AtomicUsize,
}

unsafe impl Sync for BumpAllocator {}
unsafe impl Send for BumpAllocator {}

impl BumpAllocator {
    /// Empty OS-backed arena. The mapping is created on the first allocation.
    pub const fn new(capacity: usize) -> Self {
        Self {
            offset: AtomicUsize::new(0),
            start: AtomicUsize::new(0),
            capacity,
            owns_region: AtomicBool::new(false),
            bump_allocs: AtomicUsize::new(0),
        }
    }

    /// Bump allocator over an existing writable region.
    ///
    /// # Safety
    ///
    /// `start` must point at `capacity` writable bytes that stay alive and
    /// are not mutated except through this allocator, for the allocator's
    /// lifetime. The allocator aligns each returned address; the base itself
    /// does not need to satisfy every requested alignment.
    pub unsafe fn from_region(start: *mut u8, capacity: usize) -> Self {
        Self {
            offset: AtomicUsize::new(0),
            start: AtomicUsize::new(start as usize),
            capacity,
            owns_region: AtomicBool::new(false),
            bump_allocs: AtomicUsize::new(0),
        }
    }

    /// Ensure the backing region is mapped before latency-sensitive work.
    ///
    /// This is useful during process initialization when the first allocation
    /// must not pay the operating-system mapping cost.
    pub fn warm_up(&self) -> Result<(), AllocError> {
        self.init_region()
    }

    /// Return a best-effort snapshot of the allocator's current state.
    pub fn stats(&self) -> AllocatorStats {
        let cursor = self.offset.load(Ordering::Relaxed);
        AllocatorStats {
            capacity: self.capacity,
            cursor,
            remaining_capacity: self.capacity.saturating_sub(cursor),
            bump_allocations: self.bump_allocs.load(Ordering::Relaxed),
            mapped: self.start.load(Ordering::Acquire) != 0,
        }
    }

    /// Reserve a block and initialize every byte to zero.
    ///
    /// The returned block has the same layout and ownership contract as try_alloc.
    /// Initialization happens before the pointer is returned.
    pub fn try_alloc_zeroed(&self, layout: Layout) -> Result<*mut u8, AllocError> {
        let ptr = self.try_alloc(layout)?;
        unsafe { ptr.write_bytes(0, layout.size()) };
        Ok(ptr)
    }

    pub fn cursor(&self) -> usize {
        self.offset.load(Ordering::Relaxed)
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Remaining bytes after the current cursor; future alignment padding can reduce usable capacity.
    pub fn remaining_capacity(&self) -> usize {
        self.capacity
            .saturating_sub(self.offset.load(Ordering::Relaxed))
    }

    /// Reset the bump cursor so the region can be reused.
    ///
    /// # Safety
    ///
    /// The caller must ensure that no pointers or references to previous
    /// allocations are still used. Resetting does not run destructors and
    /// allows subsequent allocations to overlap every previous allocation.
    pub unsafe fn reset(&mut self) {
        self.offset.store(0, Ordering::Relaxed);
        self.bump_allocs.store(0, Ordering::Relaxed);
    }

    pub fn bump_allocs(&self) -> usize {
        self.bump_allocs.load(Ordering::Relaxed)
    }

    /// Base address of the region, or 0 if the OS mapping has not run yet.
    pub fn region_start(&self) -> usize {
        self.start.load(Ordering::Acquire)
    }

    fn init_region(&self) -> Result<(), AllocError> {
        if self.start.load(Ordering::Acquire) != 0 {
            return Ok(());
        }
        if self.capacity == 0 {
            return Err(AllocError);
        }
        let ptr = map_region(self.capacity).ok_or(AllocError)?;
        if self
            .start
            .compare_exchange(0, ptr as usize, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            unsafe {
                unmap_region(ptr.cast(), self.capacity);
            }
        } else {
            self.owns_region.store(true, Ordering::Release);
        }
        Ok(())
    }

    #[inline]
    fn record_allocations(&self, count: usize) {
        let mut current = self.bump_allocs.load(Ordering::Relaxed);
        loop {
            let next = current.saturating_add(count);
            match self.bump_allocs.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => current = actual,
            }
        }
    }

    /// Reserve `layout` from the bump region.
    ///
    /// Returns `Err(AllocError)` when the region is exhausted. Does not fall back to
    /// the system allocator and does not rewind on failure.
    pub fn try_alloc(&self, layout: Layout) -> Result<*mut u8, AllocError> {
        if self.start.load(Ordering::Acquire) == 0 {
            self.init_region()?;
        }
        let size = layout.size().max(1);
        let align = layout.align();
        let mut current = self.offset.load(Ordering::Relaxed);
        loop {
            let base = self.start.load(Ordering::Acquire);
            let current_addr = base.checked_add(current).ok_or(AllocError)?;
            let aligned_addr =
                current_addr.checked_add(align - 1).ok_or(AllocError)? & !(align - 1);
            let aligned = aligned_addr.checked_sub(base).ok_or(AllocError)?;
            let new_offset = aligned.checked_add(size).ok_or(AllocError)?;
            if new_offset > self.capacity {
                return Err(AllocError);
            }
            // The cursor only reserves disjoint ranges; it does not publish
            // initialized objects. Atomic modification order is sufficient.
            match self.offset.compare_exchange_weak(
                current,
                new_offset,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    let start = self.start.load(Ordering::Acquire);
                    self.record_allocations(1);
                    return Ok((start + aligned) as *mut u8);
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Copy a slice into arena storage and return its initialized element pointer.
    ///
    /// The allocation is aligned for `T` and reserves exactly the layout
    /// required by the slice (with the allocator's one-byte minimum for ZSTs).
    /// The returned pointer remains valid until the arena is reset or dropped.
    /// Since `T: Copy`, no destructor tracking is required.
    pub fn try_alloc_copy_slice<T: Copy>(&self, values: &[T]) -> Result<*mut T, AllocError> {
        let layout = Layout::array::<T>(values.len()).map_err(|_| AllocError)?;
        let destination = self.try_alloc(layout)?.cast::<T>();
        unsafe { std::ptr::copy_nonoverlapping(values.as_ptr(), destination, values.len()) };
        Ok(destination)
    }

    /// Atomically reserve several differently aligned blocks with one cursor update.
    ///
    /// The operation is all-or-nothing: if any layout does not fit, no cursor
    /// space is consumed. The returned fixed-size array avoids allocating a
    /// descriptor vector on the allocator's hot path. Zero-sized layouts still
    /// receive distinct, non-overlapping one-byte reservations, matching
    /// try_alloc.
    pub fn try_alloc_batch<const M: usize>(
        &self,
        layouts: [Layout; M],
    ) -> Result<[*mut u8; M], AllocError> {
        if M == 0 {
            return Ok(core::array::from_fn(|_| core::ptr::null_mut()));
        }
        if self.start.load(Ordering::Acquire) == 0 {
            self.init_region()?;
        }

        let base = self.start.load(Ordering::Acquire);
        let mut current = self.offset.load(Ordering::Relaxed);
        loop {
            let mut offsets = [0usize; M];
            let mut next = current;

            for (index, layout) in layouts.iter().enumerate() {
                let address = base.checked_add(next).ok_or(AllocError)?;
                let aligned_address = address.checked_add(layout.align() - 1).ok_or(AllocError)?
                    & !(layout.align() - 1);
                let aligned_offset = aligned_address.checked_sub(base).ok_or(AllocError)?;
                next = aligned_offset
                    .checked_add(layout.size().max(1))
                    .ok_or(AllocError)?;
                if next > self.capacity {
                    return Err(AllocError);
                }
                offsets[index] = aligned_offset;
            }

            match self.offset.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.record_allocations(M);
                    return Ok(core::array::from_fn(|index| {
                        (base + offsets[index]) as *mut u8
                    }));
                }
                Err(actual) => current = actual,
            }
        }
    }

    /// Drop a block.
    ///
    /// Pointers inside the bump region are ignored: the cursor is not rewound.
    /// Pointers outside the region (system-allocator fallback) are passed to
    /// the system allocator.
    /// # Safety
    /// `ptr` and `layout` must be the exact pair returned by this allocator
    /// or its GlobalAlloc fallback path, and must not be deallocated twice.
    pub unsafe fn deallocate(&self, ptr: *mut u8, layout: Layout) {
        if ptr.is_null() {
            return;
        }
        let start = self.start.load(Ordering::Acquire);
        let addr = ptr as usize;
        let in_region = start != 0 && addr >= start && addr < start.saturating_add(self.capacity);
        if !in_region {
            unsafe { System.dealloc(ptr, layout) };
        }
    }
}

impl Drop for BumpAllocator {
    fn drop(&mut self) {
        if self.owns_region.swap(false, Ordering::AcqRel) {
            let start = self.start.load(Ordering::Acquire);
            if start != 0 {
                unsafe {
                    unmap_region(start as *mut u8, self.capacity);
                }
            }
        }
    }
}

unsafe impl GlobalAlloc for BumpAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match self.try_alloc(layout) {
            Ok(ptr) => ptr,
            Err(_) => System.alloc(layout),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.deallocate(ptr, layout) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{alloc, dealloc, Layout};

    struct Region {
        ptr: *mut u8,
        layout: Layout,
    }

    impl Region {
        fn new(size: usize, align: usize) -> Self {
            let layout = Layout::from_size_align(size, align).unwrap();
            let ptr = unsafe { alloc(layout) };
            assert!(!ptr.is_null());
            Self { ptr, layout }
        }

        fn arena(&self) -> BumpAllocator {
            unsafe { BumpAllocator::from_region(self.ptr, self.layout.size()) }
        }
    }

    impl Drop for Region {
        fn drop(&mut self) {
            unsafe { dealloc(self.ptr, self.layout) }
        }
    }

    #[test]
    fn aligns_absolute_addresses_from_unaligned_regions() {
        let region = Region::new(512, 16);
        let start = unsafe { region.ptr.add(1) };
        let arena = unsafe { BumpAllocator::from_region(start, 511) };
        let layout = Layout::from_size_align(32, 64).unwrap();
        let ptr = arena.try_alloc(layout).unwrap();
        assert_eq!((ptr as usize) % 64, 0);
    }

    #[test]
    fn concurrent_allocations_never_overlap() {
        use std::sync::Arc;
        use std::thread;

        let region = Region::new(64 * 1024, 64);
        let arena = Arc::new(region.arena());
        let workers = (0..8)
            .map(|_| {
                let arena = Arc::clone(&arena);
                thread::spawn(move || {
                    let layout = Layout::from_size_align(32, 16).unwrap();
                    (0..128)
                        .map(|_| arena.try_alloc(layout).unwrap() as usize)
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();

        let mut addresses = workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        addresses.sort_unstable();

        assert_eq!(addresses.len(), 8 * 128);
        assert!(addresses.windows(2).all(|pair| pair[1] - pair[0] >= 32));
    }

    #[test]
    fn concurrent_exhaustion_never_reserves_outside_the_region() {
        use std::sync::Arc;
        use std::thread;

        const CAPACITY: usize = 4096;
        const BLOCK: usize = 64;
        let region = Region::new(CAPACITY, 64);
        let arena = Arc::new(region.arena());
        let workers = (0..8)
            .map(|_| {
                let arena = Arc::clone(&arena);
                thread::spawn(move || {
                    let layout = Layout::from_size_align(BLOCK, 16).unwrap();
                    let mut allocations = Vec::new();
                    while let Ok(ptr) = arena.try_alloc(layout) {
                        allocations.push(ptr as usize);
                    }
                    allocations
                })
            })
            .collect::<Vec<_>>();

        let mut addresses = workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        addresses.sort_unstable();

        assert_eq!(addresses.len(), CAPACITY / BLOCK);
        assert!(addresses.windows(2).all(|pair| pair[1] - pair[0] == BLOCK));
        assert!(arena.cursor() <= arena.capacity());
        assert_eq!(arena.bump_allocs(), CAPACITY / BLOCK);
    }

    #[test]
    fn allocation_counter_saturates_instead_of_wrapping() {
        let region = Region::new(64, 16);
        let arena = region.arena();
        arena.bump_allocs.store(usize::MAX, Ordering::Relaxed);
        let layout = Layout::from_size_align(8, 8).unwrap();
        arena.try_alloc(layout).unwrap();
        assert_eq!(arena.bump_allocs(), usize::MAX);
    }

    #[test]
    fn concurrent_first_allocations_share_one_live_mapping() {
        use std::sync::Arc;
        use std::thread;

        let arena = Arc::new(BumpAllocator::new(64 * 1024));
        let workers = (0..8)
            .map(|_| {
                let arena = Arc::clone(&arena);
                thread::spawn(move || {
                    let layout = Layout::from_size_align(32, 16).unwrap();
                    (0..128)
                        .map(|_| arena.try_alloc(layout).unwrap() as usize)
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();

        let mut addresses = workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        addresses.sort_unstable();

        assert_eq!(addresses.len(), 8 * 128);
        assert_ne!(arena.region_start(), 0);
        assert!(addresses.windows(2).all(|pair| pair[1] - pair[0] >= 32));
        assert_eq!(arena.bump_allocs(), 8 * 128);
    }

    #[test]
    fn warm_up_maps_once_without_consuming_arena_capacity() {
        let arena = BumpAllocator::new(4096);
        let before = arena.stats();
        assert!(!before.mapped);
        assert_eq!(before.cursor, 0);
        arena.warm_up().unwrap();
        let after = arena.stats();
        assert!(after.mapped);
        assert_eq!(after.cursor, 0);
        assert_eq!(after.remaining_capacity, 4096);
        assert_ne!(arena.region_start(), 0);
    }

    #[test]
    fn zeroed_allocation_initializes_the_entire_layout() {
        let region = Region::new(256, 64);
        let arena = region.arena();
        let layout = Layout::from_size_align(73, 32).unwrap();
        let ptr = arena.try_alloc_zeroed(layout).unwrap();
        let bytes = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
        assert!(bytes.iter().all(|byte| *byte == 0));
        assert_eq!((ptr as usize) % layout.align(), 0);
        assert_eq!(arena.stats().bump_allocations, 1);
    }

    #[test]
    fn stats_report_exhaustion_and_alignment_consumption() {
        let region = Region::new(128, 64);
        let arena = region.arena();
        let layout = Layout::from_size_align(1, 64).unwrap();
        arena.try_alloc(layout).unwrap();
        arena.try_alloc(layout).unwrap();
        let stats = arena.stats();
        assert_eq!(stats.capacity, 128);
        assert_eq!(stats.cursor, 65);
        assert_eq!(stats.remaining_capacity, 63);
        assert_eq!(stats.bump_allocations, 2);
        assert!(stats.mapped);
    }

    #[test]
    fn lazy_mapping_backend_returns_aligned_memory() {
        let arena = BumpAllocator::new(4096);
        let layout = Layout::from_size_align(128, 64).unwrap();
        let ptr = arena.try_alloc(layout).unwrap();
        assert_eq!((ptr as usize) % 64, 0);
        assert_ne!(arena.region_start(), 0);
        assert!(arena.cursor() >= layout.size());
    }

    #[test]
    fn global_allocator_falls_back_to_system_after_arena_exhaustion() {
        let arena = BumpAllocator::new(64);
        let layout = Layout::from_size_align(128, 16).unwrap();

        let ptr = unsafe { GlobalAlloc::alloc(&arena, layout) };
        assert!(!ptr.is_null());
        assert_eq!(arena.bump_allocs(), 0);
        assert_ne!(arena.region_start(), 0);

        unsafe { GlobalAlloc::dealloc(&arena, ptr, layout) };
    }

    #[test]
    fn empty_batch_is_a_noop_even_for_zero_capacity() {
        let arena = BumpAllocator::new(0);
        let blocks = arena.try_alloc_batch([]).unwrap();
        assert!(blocks.is_empty());
        let stats = arena.stats();
        assert!(!stats.mapped);
        assert_eq!(stats.cursor, 0);
        assert_eq!(stats.bump_allocations, 0);
    }

    #[test]
    fn zero_capacity_returns_error_without_panicking() {
        let arena = BumpAllocator::new(0);
        let layout = Layout::from_size_align(1, 1).unwrap();
        assert_eq!(arena.try_alloc(layout), Err(AllocError));
    }

    #[test]
    fn allocation_error_implements_standard_error_traits() {
        let error: Box<dyn std::error::Error> = Box::new(AllocError);
        assert_eq!(
            error.to_string(),
            "the bump allocator cannot satisfy the requested allocation"
        );
    }

    #[test]
    fn zero_sized_requests_receive_distinct_aligned_addresses() {
        let region = Region::new(64, 16);
        let arena = region.arena();
        let layout = Layout::from_size_align(0, 16).unwrap();
        let first = arena.try_alloc(layout).unwrap();
        let second = arena.try_alloc(layout).unwrap();
        assert_ne!(first, second);
        assert_eq!((first as usize) % 16, 0);
        assert_eq!((second as usize) % 16, 0);
    }

    #[test]
    fn zeroed_allocation_initializes_the_entire_requested_layout() {
        let region = Region::new(512, 64);
        let arena = region.arena();
        let layout = Layout::from_size_align(137, 32).unwrap();
        let ptr = arena.try_alloc_zeroed(layout).unwrap();
        assert_eq!((ptr as usize) % layout.align(), 0);
        let bytes = unsafe { std::slice::from_raw_parts(ptr, layout.size()) };
        assert!(bytes.iter().all(|byte| *byte == 0));
        assert_eq!(arena.bump_allocs(), 1);
        assert!(arena.cursor() >= layout.size());
    }

    #[test]
    fn two_blocks_do_not_overlap() {
        let region = Region::new(4096, 64);
        let arena = region.arena();
        let first_layout = Layout::from_size_align(100, 8).unwrap();
        let second_layout = Layout::from_size_align(50, 8).unwrap();
        let a = arena.try_alloc(first_layout).unwrap();
        let b = arena.try_alloc(second_layout).unwrap();
        assert!(!a.is_null() && !b.is_null());
        let a_end = a as usize + first_layout.size();
        let b_addr = b as usize;
        assert!(a_end <= b_addr, "blocks overlap: {a:p} then {b:p}");
    }

    #[test]
    fn cursor_advances() {
        let region = Region::new(1024, 64);
        let arena = region.arena();
        assert_eq!(arena.cursor(), 0);
        let layout = Layout::from_size_align(64, 8).unwrap();
        arena.try_alloc(layout).unwrap();
        let mid = arena.cursor();
        assert!(mid >= 64, "cursor {mid}");
        arena.try_alloc(layout).unwrap();
        assert!(arena.cursor() > mid);
        assert_eq!(arena.bump_allocs(), 2);
    }

    #[test]
    fn reset_reuses_the_region_after_the_caller_retires_old_allocations() {
        let region = Region::new(256, 64);
        let mut arena = region.arena();
        let layout = Layout::from_size_align(64, 16).unwrap();
        let first = arena.try_alloc(layout).unwrap();
        assert_eq!(arena.bump_allocs(), 1);
        assert!(arena.remaining_capacity() < arena.capacity());

        unsafe { arena.reset() };
        assert_eq!(arena.cursor(), 0);
        assert_eq!(arena.bump_allocs(), 0);
        assert_eq!(arena.remaining_capacity(), arena.capacity());

        let reused = arena.try_alloc(layout).unwrap();
        assert_eq!(reused, first);
    }

    #[test]
    fn exhaustion_returns_err() {
        let region = Region::new(128, 16);
        let arena = region.arena();
        let layout = Layout::from_size_align(80, 8).unwrap();
        assert!(arena.try_alloc(layout).is_ok());
        assert_eq!(arena.try_alloc(layout), Err(AllocError));
        assert!(arena.cursor() <= arena.capacity());
    }

    #[test]
    fn dealloc_does_not_rewind_cursor() {
        let region = Region::new(256, 16);
        let arena = region.arena();
        let layout = Layout::from_size_align(32, 8).unwrap();
        let first = arena.try_alloc(layout).unwrap();
        let cursor = arena.cursor();
        assert!(cursor > 0);
        unsafe { arena.deallocate(first, layout) };
        assert_eq!(arena.cursor(), cursor, "dealloc rewound the bump cursor");
        let second = arena.try_alloc(layout).unwrap();
        assert_ne!(first, second);
        assert!(arena.cursor() > cursor);
    }

    #[test]
    fn batch_allocation_preserves_alignment_and_reserves_all_blocks() {
        let region = Region::new(1024, 64);
        let arena = region.arena();
        let layouts = [
            Layout::from_size_align(13, 8).unwrap(),
            Layout::from_size_align(17, 64).unwrap(),
            Layout::from_size_align(9, 16).unwrap(),
        ];
        let blocks = arena.try_alloc_batch(layouts).unwrap();

        for (ptr, layout) in blocks.iter().zip(layouts.iter()) {
            assert_eq!((*ptr as usize) % layout.align(), 0);
        }
        let mut ranges = blocks
            .iter()
            .zip(layouts.iter())
            .map(|(ptr, layout)| (*ptr as usize, *ptr as usize + layout.size().max(1)))
            .collect::<Vec<_>>();
        ranges.sort_unstable();
        assert!(ranges.windows(2).all(|pair| pair[0].1 <= pair[1].0));
        assert_eq!(arena.bump_allocs(), layouts.len());
    }

    #[test]
    fn failed_batch_does_not_consume_any_capacity() {
        let region = Region::new(96, 16);
        let arena = region.arena();
        let before = arena.cursor();
        let layouts = [
            Layout::from_size_align(32, 8).unwrap(),
            Layout::from_size_align(80, 16).unwrap(),
        ];

        assert_eq!(arena.try_alloc_batch(layouts), Err(AllocError));
        assert_eq!(arena.cursor(), before);
        assert_eq!(arena.bump_allocs(), 0);
        assert!(arena
            .try_alloc(Layout::from_size_align(96, 1).unwrap())
            .is_ok());
    }

    #[test]
    fn concurrent_batches_reserve_disjoint_ranges() {
        use std::sync::Arc;
        use std::thread;

        let region = Region::new(64 * 1024, 64);
        let arena = Arc::new(region.arena());
        let workers = (0..8)
            .map(|_| {
                let arena = Arc::clone(&arena);
                thread::spawn(move || {
                    let layouts = [
                        Layout::from_size_align(16, 16).unwrap(),
                        Layout::from_size_align(16, 16).unwrap(),
                        Layout::from_size_align(16, 16).unwrap(),
                        Layout::from_size_align(16, 16).unwrap(),
                    ];
                    (0..100)
                        .flat_map(|_| arena.try_alloc_batch(layouts).unwrap())
                        .map(|ptr| ptr as usize)
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>();

        let mut addresses = workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect::<Vec<_>>();
        addresses.sort_unstable();

        assert_eq!(addresses.len(), 8 * 100 * 4);
        assert!(addresses.windows(2).all(|pair| pair[1] - pair[0] >= 16));
        assert_eq!(arena.bump_allocs(), addresses.len());
    }

    #[test]
    fn typed_slice_copy_preserves_values_alignment_and_empty_slices() {
        let region = Region::new(1024, 64);
        let arena = region.arena();
        let values = [0x1020_3040u64, 0x5060_7080, 0x90A0_B0C0];
        let copied = arena.try_alloc_copy_slice(&values).unwrap();
        assert_eq!((copied as usize) % std::mem::align_of::<u64>(), 0);
        assert_eq!(
            unsafe { std::slice::from_raw_parts(copied, values.len()) },
            &values
        );

        #[repr(align(64))]
        #[derive(Clone, Copy)]
        struct Aligned(u8);

        let empty: [Aligned; 0] = [];
        let empty_copy = arena.try_alloc_copy_slice(&empty).unwrap();
        assert_eq!((empty_copy as usize) % 64, 0);
        assert_eq!(arena.bump_allocs(), 2);
    }
}
