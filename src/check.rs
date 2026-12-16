//! Finds the log calls whose arguments allocate while their message is formatted.
//!
//! [`CheckingAllocator`] notes an allocation on a thread while that thread's logger is
//! formatting a message. The logger marks such a line, and counts it. Nothing is reported from
//! inside the allocator, which must not unwind or call back into the logger.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

thread_local! {
    static ARMED: Cell<bool> = const { Cell::new(false) };
    static ALLOCATED: Cell<bool> = const { Cell::new(false) };
}

static ALLOCATING_CALLS: AtomicU64 = AtomicU64::new(0);

/// A global allocator that lets the logger see allocations made while it formats a message.
/// It passes every call on to the inner allocator.
///
/// ```ignore
/// #[cfg(debug_assertions)]
/// #[global_allocator]
/// static ALLOCATOR: dont_stop_me_now::CheckingAllocator =
///     dont_stop_me_now::CheckingAllocator::system();
/// ```
pub struct CheckingAllocator<A = System>(A);

impl CheckingAllocator<System> {
    /// Checks on top of the system allocator.
    pub const fn system() -> Self {
        CheckingAllocator(System)
    }
}

impl<A> CheckingAllocator<A> {
    /// Checks on top of another allocator.
    pub const fn new(inner: A) -> Self {
        CheckingAllocator(inner)
    }
}

fn note() {
    // `try_with`, since the allocator also runs while thread-locals are torn down.
    if ARMED.try_with(Cell::get).unwrap_or(false) {
        let _ = ALLOCATED.try_with(|a| a.set(true));
    }
}

unsafe impl<A: GlobalAlloc> GlobalAlloc for CheckingAllocator<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        unsafe { self.0.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        unsafe { self.0.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        unsafe { self.0.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        note();
        unsafe { self.0.dealloc(ptr, layout) }
    }
}

/// The number of log calls so far whose formatting allocated or freed memory.
/// Stays 0 unless [`CheckingAllocator`] is the global allocator.
pub fn allocating_log_calls() -> u64 {
    ALLOCATING_CALLS.load(Ordering::Relaxed)
}

/// Runs `format` with the check armed, and tells whether it allocated.
/// A log call made while formatting another one counts for both.
pub(crate) fn check(format: impl FnOnce()) -> bool {
    let was_armed = ARMED.replace(true);
    let was_allocated = ALLOCATED.replace(false);
    format();
    let allocated = ALLOCATED.get();
    ALLOCATED.set(was_allocated || allocated);
    ARMED.set(was_armed);
    if allocated {
        ALLOCATING_CALLS.fetch_add(1, Ordering::Relaxed);
    }
    allocated
}
