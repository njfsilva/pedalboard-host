//! Real-time audio thread helpers.
//!
//! The output/input callbacks are the latency-critical part of the host. This module keeps
//! their threads out of the Windows power scheduler's way, asks the multimedia scheduler for
//! the Pro Audio profile, and locks the buffers the callback touches into physical memory so a
//! page fault can't turn a short buffer into a dropout. All calls are best-effort: failing to
//! raise priority or lock memory never stops audio.

#[cfg(windows)]
mod imp {
    use std::cell::{Cell, RefCell};
    use std::ffi::c_void;
    use std::ptr::null_mut;

    struct Realtime {
        mmcss: *mut c_void,
    }

    impl Drop for Realtime {
        #[mutants::skip]
        // Releases the Windows MMCSS thread characteristic; only observable to the OS scheduler.
        fn drop(&mut self) {
            if !self.mmcss.is_null() {
                unsafe {
                    windows_sys::Win32::System::Threading::AvRevertMmThreadCharacteristics(self.mmcss);
                }
            }
        }
    }

    thread_local! {
        static ENTERED: Cell<bool> = const { Cell::new(false) };
        static STATE: RefCell<Option<Realtime>> = const { RefCell::new(None) };
    }

    pub(super) fn has_mmcss(handle: *mut c_void) -> bool {
        !handle.is_null()
    }

    /// Promote the calling thread once. Calling it again on the same thread is a single
    /// thread-local read, so the audio callback can call it every block without overhead.
    pub fn enter_audio_thread() {
        if ENTERED.with(|c| c.get()) {
            return;
        }
        STATE.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.is_some() {
                return;
            }
            let mut mmcss = null_mut();
            unsafe {
                let name: Vec<u16> = "Pro Audio".encode_utf16().chain(std::iter::once(0)).collect();
                let mut task = 0u32;
                let handle = windows_sys::Win32::System::Threading::AvSetMmThreadCharacteristicsW(name.as_ptr(), &mut task);
                if has_mmcss(handle) {
                    windows_sys::Win32::System::Threading::AvSetMmThreadPriority(
                        handle,
                        windows_sys::Win32::System::Threading::AVRT_PRIORITY_CRITICAL,
                    );
                    mmcss = handle;
                }
                // Fallback (and complement) when MMCSS isn't available: time-critical base priority.
                windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    windows_sys::Win32::System::Threading::THREAD_PRIORITY_TIME_CRITICAL,
                );
            }
            *slot = Some(Realtime { mmcss });
        });
        ENTERED.with(|c| c.set(true));
    }

    pub(super) fn needs_lock(ptr: *const u8, len: usize) -> bool {
        !ptr.is_null() && len > 0
    }

    /// Best-effort lock of a buffer's pages. Quotas differ per machine, so failure is ignored.
    #[mutants::skip]
    // VirtualLock is an OS call whose resident-page effect isn't observable in a unit test.
    pub fn lock_memory(ptr: *const u8, len: usize) {
        if needs_lock(ptr, len) {
            unsafe {
                let _ = windows_sys::Win32::System::Memory::VirtualLock(ptr as *const c_void, len);
            }
        }
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn enter_audio_thread() {}
    pub fn lock_memory(_ptr: *const u8, _len: usize) {}
}

pub use imp::enter_audio_thread;

/// Best-effort lock for a slice. Kept separate so tests can exercise the helper portably.
#[mutants::skip]
// Locks pages via VirtualLock; the OS call's effect isn't observable in a unit test.
pub fn lock_slice<T>(slice: &[T]) {
    imp::lock_memory(slice.as_ptr() as *const u8, std::mem::size_of_val(slice));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promoting_and_locking_are_idempotent_and_never_panic() {
        // Use a throwaway thread so the test runner's own priority is never changed.
        std::thread::spawn(|| {
            enter_audio_thread();
            enter_audio_thread();
        })
        .join()
        .unwrap();
        let data = vec![0.0f32; 4096];
        lock_slice(&data);
        let empty: [f32; 0] = [];
        lock_slice(&empty);
    }

    #[test]
    fn only_real_buffers_are_locked() {
        #[cfg(windows)]
        {
            assert!(!imp::needs_lock(std::ptr::null(), 16));
            assert!(!imp::needs_lock(1usize as *const u8, 0));
            assert!(!imp::needs_lock(std::ptr::null(), 0));
            assert!(imp::needs_lock(1usize as *const u8, 1));
        }
    }

    #[cfg(windows)]
    #[test]
    fn promoting_the_audio_thread_sets_time_critical_priority_when_the_os_allows_it() {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_TIME_CRITICAL};
        assert!(!imp::has_mmcss(std::ptr::null_mut()));
        assert!(imp::has_mmcss(1usize as *mut std::ffi::c_void));
        // Check whether this process is allowed to raise a thread priority at all (restricted job
        // objects or policies can refuse). Both probes run on throwaway threads that then exit.
        let allowed = std::thread::spawn(|| {
            let ok = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL) };
            let got = unsafe { GetThreadPriority(GetCurrentThread()) };
            ok != 0 && got == THREAD_PRIORITY_TIME_CRITICAL
        })
        .join()
        .unwrap_or(false);
        let got = std::thread::spawn(|| {
            enter_audio_thread();
            enter_audio_thread();
            unsafe { GetThreadPriority(GetCurrentThread()) }
        })
        .join()
        .unwrap();
        if allowed {
            assert_eq!(got, THREAD_PRIORITY_TIME_CRITICAL);
        }
    }
}
