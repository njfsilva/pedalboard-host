//! Test-only allocator probe: lets a test prove a code path makes no heap allocations.
//! It wraps the system allocator and counts allocations made on the current thread while
//! `count_allocations` is running, so other tests allocating in parallel don't interfere.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<usize> = const { Cell::new(0) };
}

static ACTIVE: AtomicBool = AtomicBool::new(false);

pub struct ProbeAllocator;

impl ProbeAllocator {
    #[inline]
    fn record() {
        if ACTIVE.load(Ordering::Relaxed) {
            let _ = COUNTING.try_with(|on| {
                if on.get() {
                    let _ = COUNT.try_with(|n| n.set(n.get() + 1));
                }
            });
        }
    }
}

unsafe impl GlobalAlloc for ProbeAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        Self::record();
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        Self::record();
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        Self::record();
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

/// Runs `f` and returns its result with the number of heap allocations it made on this thread.
pub fn count_allocations<T>(f: impl FnOnce() -> T) -> (T, usize) {
    COUNT.with(|n| n.set(0));
    COUNTING.with(|on| on.set(true));
    ACTIVE.store(true, Ordering::Relaxed);
    let result = f();
    COUNTING.with(|on| on.set(false));
    let count = COUNT.with(|n| n.get());
    (result, count)
}
