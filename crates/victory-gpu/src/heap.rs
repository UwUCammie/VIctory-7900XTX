//! The allocator for our own Rust code when built with `--features mimalloc`:
//! Microsoft's mimalloc by default, or the system heap when
//! `VICTORY_ALLOCATOR=system`.
//!
//! Under Wine/Proton and Windows, the default `System` allocator hits the
//! process heap (`RtlAllocateHeap` / `HeapAlloc`) across every recording,
//! submitting, and relay thread. `mimalloc` keeps a thread-local heap and
//! frees cross-thread blocks without taking a global heap lock.
//!
//! Only our own Rust allocations use this allocator (`override` is disabled so
//! the title, its CRT, D3D12/vkd3d-proton, and the driver keep the process
//! heap). The choice is latched once on the first allocation before worker
//! threads start, so every allocation is always returned to the allocator that
//! created it.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU8, Ordering};

const UNSET: u8 = 0;
const MIMALLOC: u8 = 1;
const SYSTEM: u8 = 2;

static CHOICE: AtomicU8 = AtomicU8::new(UNSET);

/// Reads `VICTORY_ALLOCATOR` without allocating. Returns `true` if `system`.
#[cfg(windows)]
fn system_asked() -> bool {
    use windows_sys::Win32::System::Environment::GetEnvironmentVariableA;
    let mut buf = [0u8; 16];
    // SAFETY: NUL-terminated variable name and valid writable buffer of length `buf.len()`.
    let len = unsafe {
        GetEnvironmentVariableA(
            c"VICTORY_ALLOCATOR".as_ptr().cast(),
            buf.as_mut_ptr(),
            buf.len() as u32,
        )
    } as usize;
    len > 0 && len < buf.len() && buf[..len].eq_ignore_ascii_case(b"system")
}

#[cfg(not(windows))]
fn system_asked() -> bool {
    false
}

#[inline(always)]
fn use_mimalloc() -> bool {
    let cur = CHOICE.load(Ordering::Relaxed);
    if cur != UNSET {
        return cur == MIMALLOC;
    }
    let picked = if system_asked() { SYSTEM } else { MIMALLOC };
    match CHOICE.compare_exchange(UNSET, picked, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => picked == MIMALLOC,
        Err(existing) => existing == MIMALLOC,
    }
}

/// Runtime-latched allocator: `mimalloc::MiMalloc` or `std::alloc::System`.
pub(crate) struct Heap;

// SAFETY: `use_mimalloc()` is latched permanently on the first allocation and
// delegates every operation unchanged to a sound `GlobalAlloc` implementation.
unsafe impl GlobalAlloc for Heap {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if use_mimalloc() {
            // SAFETY: caller's contract passed through.
            unsafe { mimalloc::MiMalloc.alloc(layout) }
        } else {
            // SAFETY: caller's contract passed through.
            unsafe { System.alloc(layout) }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if use_mimalloc() {
            // SAFETY: caller's contract passed through.
            unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) }
        } else {
            // SAFETY: caller's contract passed through.
            unsafe { System.alloc_zeroed(layout) }
        }
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if use_mimalloc() {
            // SAFETY: `ptr` was allocated by `mimalloc::MiMalloc` with `layout`.
            unsafe { mimalloc::MiMalloc.dealloc(ptr, layout) }
        } else {
            // SAFETY: `ptr` was allocated by `System` with `layout`.
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if use_mimalloc() {
            // SAFETY: caller's contract passed through.
            unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) }
        } else {
            // SAFETY: caller's contract passed through.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_alloc_realloc_dealloc_roundtrip() {
        let layout = Layout::from_size_align(64, 16).unwrap();
        // SAFETY: valid non-zero layout; pointer is checked non-null and freed with matching layout.
        unsafe {
            let p = Heap.alloc_zeroed(layout);
            assert!(!p.is_null());
            assert_eq!(std::slice::from_raw_parts(p, 64), &[0u8; 64]);
            std::slice::from_raw_parts_mut(p, 64).fill(0x5a);
            let p2 = Heap.realloc(p, layout, 256);
            assert!(!p2.is_null());
            assert_eq!(std::slice::from_raw_parts(p2, 64), &[0x5au8; 64]);
            let layout2 = Layout::from_size_align(256, 16).unwrap();
            Heap.dealloc(p2, layout2);
        }
    }
}
