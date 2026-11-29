//! Lock-free seqlock slab mirroring [`super::Views`] table entries so
//! recording threads and heap workers can read views and check record liveness
//! without taking `VIEWS.read()`.
//!
//! Writers hold `VIEWS.write()` (single writer at a time) and publish entries
//! and generation updates here. Readers load behind a per-entry sequence number
//! and fall back to the lock only on an unpopulated slot or concurrent write.
//! `VICTORY_VIEWS_LOCK_FREE=0` disables the lock-free read path.

use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering, fence};

use super::View;

const CHUNK: usize = 1024;
const CHUNKS: usize = 4096;
/// Longest encoded view (`View::Placed`: tag + 14 resource + 16 desc = 31 words).
const WORDS: usize = 32;

/// Whether lock-free view reads are enabled (`VICTORY_VIEWS_LOCK_FREE`, on by default).
pub(super) fn on() -> bool {
    crate::toggled!("VICTORY_VIEWS_LOCK_FREE")
}

struct Entry {
    /// Odd while a writer is updating `words` or `generation`.
    seq: AtomicU32,
    /// 0: never published here (caller falls back to `VIEWS.read()`).
    generation: AtomicU32,
    words: [AtomicU32; WORDS],
}

impl Entry {
    fn new() -> Self {
        Self {
            seq: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            words: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }
}

struct Chunks<T> {
    chunks: [AtomicPtr<[T; CHUNK]>; CHUNKS],
}

impl<T> Chunks<T> {
    const fn new() -> Self {
        Self { chunks: [const { AtomicPtr::new(std::ptr::null_mut()) }; CHUNKS] }
    }

    #[inline]
    fn get(&self, i: usize) -> Option<&T> {
        let chunk = self.chunks.get(i / CHUNK)?.load(Ordering::Acquire);
        // SAFETY: chunks live for the rest of the process once published.
        (!chunk.is_null()).then(|| unsafe { &(*chunk)[i % CHUNK] })
    }

    fn get_or_make(&self, i: usize, make: impl Fn() -> T) -> Option<&T> {
        let at = self.chunks.get(i / CHUNK)?;
        let mut chunk = at.load(Ordering::Acquire);
        if chunk.is_null() {
            let made: Box<[T]> = (0..CHUNK).map(|_| make()).collect();
            let made: Box<[T; CHUNK]> = made.try_into().ok()?;
            let made = Box::into_raw(made);
            match at.compare_exchange(std::ptr::null_mut(), made, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => chunk = made,
                Err(other) => {
                    // SAFETY: never published.
                    drop(unsafe { Box::from_raw(made) });
                    chunk = other;
                }
            }
        }
        // SAFETY: as in `get`.
        Some(unsafe { &(*chunk)[i % CHUNK] })
    }
}

static ENTRIES: Chunks<Entry> = Chunks::new();

/// Publishes entry `i` with `view` at `generation` (caller holds `VIEWS.write()`).
pub(super) fn set(i: u32, view: &View, generation: u32) {
    let Some(entry) = ENTRIES.get_or_make(i as usize, Entry::new) else {
        return;
    };
    let words = encode(view);
    let seq = entry.seq.load(Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    for (to, word) in entry.words.iter().zip(words) {
        to.store(word, Ordering::Relaxed);
    }
    entry.generation.store(generation, Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(2), Ordering::Release);
}

/// Updates entry `i`'s generation on `forget` (caller holds `VIEWS.write()`).
pub(super) fn set_generation(i: u32, generation: u32) {
    let Some(entry) = ENTRIES.get(i as usize) else {
        return;
    };
    let seq = entry.seq.load(Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
    fence(Ordering::Release);
    entry.generation.store(generation, Ordering::Relaxed);
    entry.seq.store(seq.wrapping_add(2), Ordering::Release);
}

/// Lock-free read of entry `i` at `generation`.
/// Returns `Some(Some(view))` on match, `Some(None)` on stale generation,
/// or `None` if unpopulated or torn (caller falls back to `VIEWS.read()`).
#[inline]
pub(super) fn get(i: u32, generation: u32) -> Option<Option<View>> {
    let entry = ENTRIES.get(i as usize)?;
    let seq = entry.seq.load(Ordering::Acquire);
    if seq & 1 != 0 {
        return None;
    }
    let current = entry.generation.load(Ordering::Relaxed);
    if current == 0 {
        return None;
    }
    if current != generation {
        fence(Ordering::Acquire);
        return (entry.seq.load(Ordering::Relaxed) == seq).then_some(None);
    }
    let words: [u32; WORDS] = std::array::from_fn(|k| entry.words[k].load(Ordering::Relaxed));
    fence(Ordering::Acquire);
    if entry.seq.load(Ordering::Relaxed) != seq {
        return None;
    }
    Some(decode(&words))
}

/// Lock-free liveness check for entry `i` at `generation`; `None` if unpopulated.
#[inline]
pub(super) fn alive(i: u32, generation: u32) -> Option<bool> {
    let current = ENTRIES.get(i as usize)?.generation.load(Ordering::Acquire);
    (current != 0).then_some(current == generation)
}

#[inline]
fn split(x: u64) -> [u32; 2] {
    [x as u32, (x >> 32) as u32]
}

#[inline]
fn join(lo: u32, hi: u32) -> u64 {
    u64::from(lo) | (u64::from(hi) << 32)
}

fn encode(view: &View) -> [u32; WORDS] {
    let mut w = [0u32; WORDS];
    match view {
        View::Constant(address, size) => {
            w[0] = 0;
            w[1..3].copy_from_slice(&split(*address));
            w[3] = *size;
        }
        View::Shader(resource, desc) => {
            w[0] = 1;
            w[1..3].copy_from_slice(&split(*resource as u64));
            if let Some(desc) = desc {
                w[3] = 1;
                w[4..14].copy_from_slice(desc);
            }
        }
        View::Unordered(resource, counter, desc) => {
            w[0] = 2;
            w[1..3].copy_from_slice(&split(*resource as u64));
            w[3..5].copy_from_slice(&split(*counter as u64));
            if let Some(desc) = desc {
                w[5] = 1;
                w[6..16].copy_from_slice(desc);
            }
        }
        View::Sampler(desc) => {
            w[0] = 3;
            w[1..14].copy_from_slice(desc);
        }
        View::ConsoleSampler(desc) => {
            w[0] = 4;
            w[1..28].copy_from_slice(desc);
        }
        View::Placed(unordered, resource, desc) => {
            w[0] = 5 | (u32::from(*unordered) << 8);
            w[1..15].copy_from_slice(resource);
            w[15..31].copy_from_slice(desc);
        }
    }
    w
}

fn decode(w: &[u32; WORDS]) -> Option<View> {
    let array = |from: usize| -> [u32; 10] { std::array::from_fn(|k| w[from + k]) };
    Some(match w[0] & 0xff {
        0 => View::Constant(join(w[1], w[2]), w[3]),
        1 => View::Shader(join(w[1], w[2]) as usize, (w[3] != 0).then(|| array(4))),
        2 => View::Unordered(
            join(w[1], w[2]) as usize,
            join(w[3], w[4]) as usize,
            (w[5] != 0).then(|| array(6)),
        ),
        3 => View::Sampler(std::array::from_fn(|k| w[1 + k])),
        4 => View::ConsoleSampler(std::array::from_fn(|k| w[1 + k])),
        5 => View::Placed(
            w[0] >> 8 != 0,
            std::array::from_fn(|k| w[1 + k]),
            std::array::from_fn(|k| w[15 + k]),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_roundtrip_through_slab() {
        let views = [
            View::Constant(0x7_ffff_1234_5600, 0x4000),
            View::Shader(0x7ff8_1234_5678, None),
            View::Shader(0x7ff8_1234_5678, Some([1, 2, 3, 4, 5, 6, 7, 8, 9, 10])),
            View::Unordered(0x1000, 0x2000, Some([10; 10])),
            View::Unordered(0x1000, 0, None),
            View::Sampler(std::array::from_fn(|k| k as u32 * 3)),
            View::ConsoleSampler(std::array::from_fn(|k| k as u32 + 100)),
            View::Placed(true, std::array::from_fn(|k| k as u32), std::array::from_fn(|k| 0xffff_0000 | k as u32)),
            View::Placed(false, [7; 14], [9; 16]),
        ];
        for view in views {
            assert_eq!(decode(&encode(&view)), Some(view));
        }
    }

    #[test]
    fn slab_tracks_generation_and_bounds() {
        let i = ((CHUNKS - 1) * CHUNK + 5) as u32;
        assert_eq!(get(i, 1), None);
        assert_eq!(alive(i, 1), None);
        let view = View::Shader(0x1234, None);
        set(i, &view, 3);
        assert_eq!(get(i, 3), Some(Some(view)));
        assert_eq!(get(i, 2), Some(None));
        assert_eq!(alive(i, 3), Some(true));
        set_generation(i, 4);
        assert_eq!(get(i, 3), Some(None));
        assert_eq!(alive(i, 3), Some(false));
        assert_eq!(get(u32::MAX, 1), None);
    }
}
