//! `memcpy` and `memmove` of our own, in place of the C runtime's, for every
//! copy of bytes in this program.
//!
//! Under Wine the C runtime's copies end in ntdll's `memcpy`, a loop of one
//! byte at a step (`dlls/ntdll/string.c`): 8 % of the submitting thread's
//! processor time at the clothes shop (run 102, `CPU-BOTTLENECK-ANALYSIS.md`
//! section 11). Defined here, in the executable, the linker takes these before
//! the import library's (as for `memcmp` in zocram4cc/victory-linux-perf
//! `202c2f2c4`, DoubleGhosty `d78b9eb5b`); other modules keep their own.
//! Ours is `rep movsb`, which processors with fast short string moves (Zen 3
//! and later, Ice Lake and later) run at full speed from a few bytes up, and
//! which the compiler cannot turn back into a call of this function.
//!
//! On Windows itself the C runtime's own (`vcruntime140.dll`) is called
//! instead, found once: what runs there is what ran before this file.
//! `VICTORY_OWN_MEMCPY=0` (read here) uses the C runtime's under Wine too.

#[cfg(all(windows, target_arch = "x86_64"))]
type Copy = unsafe extern "C" fn(*mut core::ffi::c_void, *const core::ffi::c_void, usize) -> *mut core::ffi::c_void;

/// The functions to call: 0 not decided yet, 1 ours, else the address of the
/// C runtime's (`memcpy` and `memmove` each).
#[cfg(all(windows, target_arch = "x86_64"))]
static CHOSEN: [core::sync::atomic::AtomicUsize; 2] =
    [core::sync::atomic::AtomicUsize::new(0), core::sync::atomic::AtomicUsize::new(0)];

#[cfg(all(windows, target_arch = "x86_64"))]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetModuleHandleA(name: *const u8) -> *mut core::ffi::c_void;
    fn LoadLibraryA(name: *const u8) -> *mut core::ffi::c_void;
    fn GetProcAddress(module: *mut core::ffi::c_void, name: *const u8) -> usize;
    fn GetEnvironmentVariableA(name: *const u8, buffer: *mut u8, size: u32) -> u32;
}

/// Under Wine (its ntdll exports `wine_get_version`) ours, unless
/// `VICTORY_OWN_MEMCPY=0`; on Windows the C runtime's. Nothing here copies
/// bytes with this program's `memcpy` (the lookups are the system's code).
#[cfg(all(windows, target_arch = "x86_64"))]
#[cold]
fn choose(which: usize) -> usize {
    let name: &core::ffi::CStr = if which == 0 { c"memcpy" } else { c"memmove" };
    // SAFETY: plain module, export and environment lookups with NUL-terminated
    // names; the buffer holds 4 bytes.
    let runtime = unsafe {
        let ntdll = GetModuleHandleA(c"ntdll.dll".as_ptr().cast());
        let wine = !ntdll.is_null() && GetProcAddress(ntdll, c"wine_get_version".as_ptr().cast()) != 0;
        let mut value = [0u8; 4];
        let n = GetEnvironmentVariableA(c"VICTORY_OWN_MEMCPY".as_ptr().cast(), value.as_mut_ptr(), 4);
        let refused = n == 1 && value[0] == b'0';
        if wine && !refused {
            0
        } else {
            let mut module = GetModuleHandleA(c"vcruntime140.dll".as_ptr().cast());
            if module.is_null() {
                module = LoadLibraryA(c"vcruntime140.dll".as_ptr().cast());
            }
            if module.is_null() { 0 } else { GetProcAddress(module, name.as_ptr().cast()) }
        }
    };
    let chosen = if runtime > 1 { runtime } else { 1 };
    CHOSEN[which].store(chosen, core::sync::atomic::Ordering::Relaxed);
    chosen
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[inline(always)]
fn chosen(which: usize) -> usize {
    match CHOSEN[which].load(core::sync::atomic::Ordering::Relaxed) {
        0 => choose(which),
        c => c,
    }
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(dst: *mut core::ffi::c_void, src: *const core::ffi::c_void, n: usize) -> *mut core::ffi::c_void {
    let c = chosen(0);
    if c == 1 {
        // SAFETY: as the caller promised: `n` bytes, not overlapping.
        unsafe { forward(dst, src, n) };
        return dst;
    }
    // SAFETY: the C runtime's `memcpy`, with what the caller passed.
    unsafe { core::mem::transmute::<usize, Copy>(c)(dst, src, n) }
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(dst: *mut core::ffi::c_void, src: *const core::ffi::c_void, n: usize) -> *mut core::ffi::c_void {
    let c = chosen(1);
    if c == 1 {
        // SAFETY: as the caller promised: `n` bytes at each, perhaps overlapping.
        unsafe {
            if (dst as usize).wrapping_sub(src as usize) >= n {
                // The destination does not begin inside the source: a forward
                // copy never writes a byte it has still to read.
                forward(dst, src, n);
            } else {
                backward(dst, src, n);
            }
        }
        return dst;
    }
    // SAFETY: the C runtime's `memmove`, with what the caller passed.
    unsafe { core::mem::transmute::<usize, Copy>(c)(dst, src, n) }
}

/// `n` bytes from `src` to `dst`, lowest first. Small copies (`<= 64`) use
/// inline SSE2/integer loads and stores to avoid `rep movsb` startup latency;
/// larger copies use an overlap-safe AVX2 128-byte loop when AVX2 is enabled
/// (avoiding ERMS startup overhead and emitting full 32-byte stores for WC
/// buffers), or `rep movsb` otherwise.
#[cfg(all(windows, target_arch = "x86_64"))]
#[inline(always)]
unsafe fn forward(dst: *mut core::ffi::c_void, src: *const core::ffi::c_void, n: usize) {
    // SAFETY: caller guarantees `n` valid non-overlapping bytes (or dst <= src).
    unsafe {
        if n <= 64 {
            copy_small(dst.cast::<u8>(), src.cast::<u8>(), n);
            return;
        }
        #[cfg(target_feature = "avx2")]
        {
            let d = dst.cast::<u8>();
            let s = src.cast::<u8>();
            let dst_tail = d.add(n - 32);
            let src_tail = s.add(n - 32);
            let rem = n;
            core::arch::asm!(
                // Preload the original last 32 bytes before any store so
                // forward overlapping `memmove` (`dst < src`) stays exact.
                "vmovdqu ymm4, ymmword ptr [{src_tail}]",
                "cmp {rem}, 128",
                "jb 3f",
                "2:",
                "vmovdqu ymm0, ymmword ptr [{s}]",
                "vmovdqu ymm1, ymmword ptr [{s} + 32]",
                "vmovdqu ymm2, ymmword ptr [{s} + 64]",
                "vmovdqu ymm3, ymmword ptr [{s} + 96]",
                "vmovdqu ymmword ptr [{d}], ymm0",
                "vmovdqu ymmword ptr [{d} + 32], ymm1",
                "vmovdqu ymmword ptr [{d} + 64], ymm2",
                "vmovdqu ymmword ptr [{d} + 96], ymm3",
                "add {s}, 128",
                "add {d}, 128",
                "sub {rem}, 128",
                "cmp {rem}, 128",
                "jae 2b",
                "3:",
                "cmp {rem}, 32",
                "jb 4f",
                "vmovdqu ymm0, ymmword ptr [{s}]",
                "vmovdqu ymmword ptr [{d}], ymm0",
                "add {s}, 32",
                "add {d}, 32",
                "sub {rem}, 32",
                "jmp 3b",
                "4:",
                "vmovdqu ymmword ptr [{dst_tail}], ymm4",
                "vzeroupper",
                d = inout(reg) d => _,
                s = inout(reg) s => _,
                rem = inout(reg) rem => _,
                src_tail = in(reg) src_tail,
                dst_tail = in(reg) dst_tail,
                out("ymm0") _,
                out("ymm1") _,
                out("ymm2") _,
                out("ymm3") _,
                out("ymm4") _,
                options(nostack)
            );
            return;
        }
        #[cfg(not(target_feature = "avx2"))]
        core::arch::asm!(
            "rep movsb",
            inout("rdi") dst => _,
            inout("rsi") src => _,
            inout("rcx") n => _,
            options(nostack, preserves_flags)
        );
    }
}

/// Overlapping-safe copy for `n <= 64` bytes using inline asm (so LLVM cannot
/// fold this back into a recursive `memcpy`/`memmove` call). All loads finish
/// before any store, making it safe for both forward and backward overlaps.
#[cfg(all(windows, target_arch = "x86_64"))]
#[inline(always)]
unsafe fn copy_small(dst: *mut u8, src: *const u8, n: usize) {
    // SAFETY: caller guarantees `[src..src+n)` and `[dst..dst+n)` are valid.
    unsafe {
        if n >= 32 {
            core::arch::asm!(
                "movdqu xmm0, [{src}]",
                "movdqu xmm1, [{src} + 16]",
                "movdqu xmm2, [{src_end} - 32]",
                "movdqu xmm3, [{src_end} - 16]",
                "movdqu [{dst}], xmm0",
                "movdqu [{dst} + 16], xmm1",
                "movdqu [{dst_end} - 32], xmm2",
                "movdqu [{dst_end} - 16], xmm3",
                src = in(reg) src,
                dst = in(reg) dst,
                src_end = in(reg) src.add(n),
                dst_end = in(reg) dst.add(n),
                out("xmm0") _,
                out("xmm1") _,
                out("xmm2") _,
                out("xmm3") _,
                options(nostack, preserves_flags)
            );
        } else if n >= 16 {
            core::arch::asm!(
                "movdqu xmm0, [{src}]",
                "movdqu xmm1, [{src_end} - 16]",
                "movdqu [{dst}], xmm0",
                "movdqu [{dst_end} - 16], xmm1",
                src = in(reg) src,
                dst = in(reg) dst,
                src_end = in(reg) src.add(n),
                dst_end = in(reg) dst.add(n),
                out("xmm0") _,
                out("xmm1") _,
                options(nostack, preserves_flags)
            );
        } else if n >= 8 {
            core::arch::asm!(
                "mov {a}, qword ptr [{src}]",
                "mov {b}, qword ptr [{src_end} - 8]",
                "mov qword ptr [{dst}], {a}",
                "mov qword ptr [{dst_end} - 8], {b}",
                src = in(reg) src,
                dst = in(reg) dst,
                src_end = in(reg) src.add(n),
                dst_end = in(reg) dst.add(n),
                a = out(reg) _,
                b = out(reg) _,
                options(nostack, preserves_flags)
            );
        } else if n >= 4 {
            core::arch::asm!(
                "mov {a:e}, dword ptr [{src}]",
                "mov {b:e}, dword ptr [{src_end} - 4]",
                "mov dword ptr [{dst}], {a:e}",
                "mov dword ptr [{dst_end} - 4], {b:e}",
                src = in(reg) src,
                dst = in(reg) dst,
                src_end = in(reg) src.add(n),
                dst_end = in(reg) dst.add(n),
                a = out(reg) _,
                b = out(reg) _,
                options(nostack, preserves_flags)
            );
        } else if n >= 2 {
            core::arch::asm!(
                "mov {a:x}, word ptr [{src}]",
                "mov {b:l}, byte ptr [{src_end} - 1]",
                "mov word ptr [{dst}], {a:x}",
                "mov byte ptr [{dst_end} - 1], {b:l}",
                src = in(reg) src,
                dst = in(reg) dst,
                src_end = in(reg) src.add(n),
                dst_end = in(reg) dst.add(n),
                a = out(reg) _,
                b = out(reg) _,
                options(nostack, preserves_flags)
            );
        } else if n == 1 {
            core::arch::asm!(
                "mov {a:l}, byte ptr [{src}]",
                "mov byte ptr [{dst}], {a:l}",
                src = in(reg) src,
                dst = in(reg) dst,
                a = out(reg) _,
                options(nostack, preserves_flags)
            );
        }
    }
}

/// `n` bytes from `src` to `dst`, highest first (the destination begins inside
/// the source). Uses SSE2 32-byte high-to-low chunks instead of `std; rep movsb; cld`
/// (which serializes to ~1 byte/cycle in microcode and hit 4.3% of list workers).
#[cfg(all(windows, target_arch = "x86_64"))]
#[inline(never)]
unsafe fn backward(dst: *mut core::ffi::c_void, src: *const core::ffi::c_void, n: usize) {
    let dst = dst.cast::<u8>();
    let src = src.cast::<u8>();
    // SAFETY: caller guarantees `[src..src+n)` and `[dst..dst+n)` are valid.
    unsafe {
        if n <= 64 {
            copy_small(dst, src, n);
            return;
        }
        // Save the first 16 bytes before high-to-low chunks can overwrite `[dst..dst+16]`.
        core::arch::asm!(
            "movdqu xmm0, [{src}]",
            "2:",
            "sub {rem}, 32",
            "movdqu xmm1, [{src} + {rem}]",
            "movdqu xmm2, [{src} + {rem} + 16]",
            "movdqu [{dst} + {rem} + 16], xmm2",
            "movdqu [{dst} + {rem}], xmm1",
            "cmp {rem}, 32",
            "ja 2b",
            "cmp {rem}, 16",
            "jbe 3f",
            "sub {rem}, 16",
            "movdqu xmm1, [{src} + {rem}]",
            "movdqu [{dst} + {rem}], xmm1",
            "3:",
            "movdqu [{dst}], xmm0",
            src = in(reg) src,
            dst = in(reg) dst,
            rem = inout(reg) n => _,
            out("xmm0") _,
            out("xmm1") _,
            out("xmm2") _,
            options(nostack)
        );
    }
}

#[cfg(all(test, windows, target_arch = "x86_64"))]
mod tests {
    use super::{memcpy, memmove};

    #[test]
    fn copies_match_a_byte_at_a_time() {
        let src: Vec<u8> = (0..4099u32).map(|i| (i * 7 + 3) as u8).collect();
        for n in [0usize, 1, 7, 15, 16, 17, 63, 64, 65, 255, 4096, 4099] {
            for at in [0usize, 1, 3] {
                if at + n > src.len() {
                    continue;
                }
                let mut dst = vec![0xAAu8; n + 8];
                // SAFETY: both buffers hold the bytes copied.
                unsafe { memcpy(dst.as_mut_ptr().add(2).cast(), src.as_ptr().add(at).cast(), n) };
                assert_eq!(&dst[2..2 + n], &src[at..at + n], "memcpy n={n} at={at}");
                assert!(dst[..2].iter().chain(&dst[2 + n..]).all(|&b| b == 0xAA), "memcpy wrote outside, n={n}");
            }
        }
    }

    #[test]
    fn overlapping_moves_match_copy_within() {
        let mut cases: Vec<(usize, usize, usize)> = vec![
            (0, 1, 100), (1, 0, 100), (0, 37, 500), (37, 0, 500), (5, 5, 10), (0, 1, 1),
        ];
        for n in (0usize..=132).chain([255, 256, 257, 512, 1025]) {
            for off in [1usize, 2, 3, 7, 15, 16, 17, 31, 32, 33, 64] {
                if off < n {
                    cases.push((0, off, n));
                    cases.push((off, 0, n));
                }
            }
        }
        for (from, to, n) in cases {
            let len = from.max(to) + n + 8;
            let mut a: Vec<u8> = (0..len).map(|i| ((i * 13 + 5) & 0xff) as u8).collect();
            let mut b = a.clone();
            b.copy_within(from..from + n, to);
            // SAFETY: both ranges lie inside `a`.
            unsafe { memmove(a.as_mut_ptr().add(to).cast(), a.as_ptr().add(from).cast(), n) };
            assert_eq!(a, b, "memmove from={from} to={to} n={n}");
        }
    }
}
