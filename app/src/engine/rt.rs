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
                if !handle.is_null() {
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

    /// Best-effort lock of a buffer's pages. Quotas differ per machine, so failure is ignored.
    pub fn lock_memory(ptr: *const u8, len: usize) {
        if ptr.is_null() || len == 0 {
            return;
        }
        unsafe {
            let _ = windows_sys::Win32::System::Memory::VirtualLock(ptr as *const c_void, len);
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
pub fn lock_slice<T>(slice: &[T]) {
    imp::lock_memory(slice.as_ptr() as *const u8, std::mem::size_of_val(slice));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promoting_and_locking_are_idempotent_and_never_panic() {
        enter_audio_thread();
        enter_audio_thread();
        let data = vec![0.0f32; 4096];
        lock_slice(&data);
        let empty: [f32; 0] = [];
        lock_slice(&empty);
    }
}
