//! The copy buffer between the audio thread and the HD ANALYZER page. The audio thread copies the
//! plugin's final output (after the output gain) while the editor holds a lease; the editor reads
//! the copy at its own pace.
//!
//! The audio thread never locks, waits or allocates. With no lease held, [`Tap::write`] is one
//! atomic load and a compare. The editor renews the lease each time it reads, so the copy stops
//! once the editor stops asking.
//!
//! A frame lives in the slot of its index modulo [`CAPACITY`]. The writer stores a chunk of at most
//! [`PUBLISH_CHUNK`] frames and then publishes the frames-written count. A reader drops the frames
//! the writer may be overwriting while it copies (see [`Tap::read_since`]).

use std::sync::atomic::{fence, AtomicU32, AtomicU64, Ordering};

/// Frames kept: 2^19, about 10.9 s at 48 kHz.
pub(crate) const CAPACITY: usize = 1 << 19;

/// Frames the writer stores between two publishes of the count. A reader must allow for it: the
/// writer can be storing up to this many frames past the published count at any moment.
const PUBLISH_CHUNK: usize = 256;

/// The copy of the output, with its lease and the sample rate. Shared by the audio thread (the
/// writer) and the editor (the reader).
pub(crate) struct Tap {
    /// Samples as f32 bits, two per frame (left, right), `CAPACITY` frames.
    samples: Box<[AtomicU32]>,
    /// Frames written so far. Only the audio thread stores it.
    written: AtomicU64,
    /// Frames written at which the lease runs out. Zero until the first lease.
    lease_end: AtomicU64,
    /// The host sample rate, as f32 bits. Zero until the plugin is initialised.
    rate: AtomicU32,
}

/// What a read found. The frames it appended are intact in both cases; `Overrun` means some frames
/// since the cursor were lost, because the reader fell more than [`CAPACITY`] behind or the writer
/// overwrote them during the copy.
#[allow(dead_code, reason = "the editor reads the copy from the HD ANALYZER page (Task 5)")]
pub(crate) enum Read {
    Fresh { rate: f32 },
    Overrun { rate: f32 },
}

impl Tap {
    pub(crate) fn new() -> Self {
        Self {
            samples: (0..2 * CAPACITY).map(|_| AtomicU32::new(0)).collect(),
            written: AtomicU64::new(0),
            lease_end: AtomicU64::new(0),
            rate: AtomicU32::new(0),
        }
    }

    pub(crate) fn set_rate(&self, hz: f32) {
        self.rate.store(hz.to_bits(), Ordering::Relaxed);
    }

    /// Copies `frames` up to the lease end. Called by the audio thread once per block.
    pub(crate) fn write(&self, frames: &[[f32; 2]]) {
        let end = self.lease_end.load(Ordering::Relaxed);
        let mut at = self.written.load(Ordering::Relaxed);
        if at >= end {
            return;
        }
        let room = usize::try_from(end - at).unwrap_or(usize::MAX);
        for chunk in frames[..frames.len().min(room)].chunks(PUBLISH_CHUNK) {
            // Orders the previous publish before these stores, for a reader that sees one of them.
            fence(Ordering::Release);
            for (k, frame) in chunk.iter().enumerate() {
                let slot = slot(at + k as u64);
                self.samples[slot].store(frame[0].to_bits(), Ordering::Relaxed);
                self.samples[slot + 1].store(frame[1].to_bits(), Ordering::Relaxed);
            }
            at += chunk.len() as u64;
            self.written.store(at, Ordering::Release);
        }
    }

    /// Lets the writer copy `seconds` more of audio, counted from the frames written now.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the frame count is a non-negative product of seconds and rate, rounded down"
    )]
    #[allow(dead_code, reason = "the editor renews the lease from the HD ANALYZER page (Task 5)")]
    pub(crate) fn renew_lease(&self, seconds: f32) {
        let rate = f32::from_bits(self.rate.load(Ordering::Relaxed));
        let frames = (f64::from(seconds) * f64::from(rate)).max(0.0) as u64;
        let now = self.written.load(Ordering::Acquire);
        self.lease_end.store(now + frames, Ordering::Relaxed);
    }

    /// Appends every frame from `cursor` to the newest to `out`, then moves `cursor` to the newest.
    /// Frames the writer may have overwritten during the copy are dropped, and so are frames more
    /// than [`CAPACITY`] old. Either makes the read an overrun.
    #[allow(dead_code, reason = "the editor reads the copy from the HD ANALYZER page (Task 5)")]
    pub(crate) fn read_since(&self, cursor: &mut u64, out: &mut Vec<[f32; 2]>) -> Read {
        let rate = f32::from_bits(self.rate.load(Ordering::Relaxed));
        let newest = self.written.load(Ordering::Acquire);
        let capacity = CAPACITY as u64;
        let lapped = newest.saturating_sub(*cursor) > capacity;
        let first = (*cursor).max(newest.saturating_sub(capacity));
        let start = out.len();
        for index in first..newest {
            let slot = slot(index);
            out.push([
                f32::from_bits(self.samples[slot].load(Ordering::Relaxed)),
                f32::from_bits(self.samples[slot + 1].load(Ordering::Relaxed)),
            ]);
        }
        // Orders the copy before the count read below.
        fence(Ordering::Acquire);
        // The writer has stored at most PUBLISH_CHUNK frames past the count it published before
        // this read, so every frame below this index may have been overwritten.
        let published = self.written.load(Ordering::Relaxed);
        let unsafe_below = (published + PUBLISH_CHUNK as u64).saturating_sub(capacity);
        let dropped = usize::try_from(unsafe_below.min(newest).saturating_sub(first)).unwrap_or(usize::MAX);
        out.drain(start..start + dropped);
        *cursor = newest;
        if lapped || dropped > 0 {
            Read::Overrun { rate }
        } else {
            Read::Fresh { rate }
        }
    }
}

/// The first of frame `index`'s two samples.
fn slot(index: u64) -> usize {
    usize::try_from(index % CAPACITY as u64).unwrap_or(0) * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_no_alloc::assert_no_alloc;

    const RATE: f32 = 48_000.0;

    /// Frames whose left sample is their index, so a read can be checked against where it came from.
    #[allow(clippy::cast_precision_loss, reason = "test indices stay far below 2^24")]
    fn numbered(from: usize, n: usize) -> Vec<[f32; 2]> {
        (from..from + n).map(|i| [i as f32, -(i as f32)]).collect()
    }

    #[test]
    fn frames_arrive_once_in_order() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(1.0);
        let mut next = 0;
        for n in [1, 7, 8192, 3] {
            tap.write(&numbered(next, n));
            next += n;
        }
        let mut cursor = 0;
        let mut out = Vec::new();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Fresh { .. }));
        assert_eq!(out, numbered(0, next));
        assert_eq!(cursor, u64::try_from(next).unwrap());

        out.clear();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Fresh { .. }));
        assert_eq!(out.len(), 0, "a frame is delivered once");
    }

    #[test]
    fn nothing_is_copied_without_a_lease() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.write(&numbered(0, 1000));
        let mut cursor = 0;
        let mut out = Vec::new();
        tap.read_since(&mut cursor, &mut out);
        assert_eq!(out.len(), 0);
        assert_eq!(cursor, 0);
    }

    #[test]
    fn the_lease_runs_out() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(0.5);
        tap.write(&numbered(0, 30_000));
        let mut cursor = 0;
        let mut out = Vec::new();
        tap.read_since(&mut cursor, &mut out);
        assert_eq!(out, numbered(0, 24_000));
    }

    #[test]
    fn a_reader_lapped_gets_an_overrun_and_intact_frames() {
        let total = CAPACITY + 1000;
        let tap = Tap::new();
        tap.set_rate(RATE);
        tap.renew_lease(20.0);
        tap.write(&numbered(0, total));
        let mut cursor = 0;
        let mut out = Vec::new();
        assert!(matches!(tap.read_since(&mut cursor, &mut out), Read::Overrun { .. }));
        assert_eq!(cursor, u64::try_from(total).unwrap());
        assert_ne!(out.len(), 0);
        assert_eq!(out, numbered(total - out.len(), out.len()));
    }

    #[test]
    fn writing_does_not_allocate() {
        let tap = Tap::new();
        tap.set_rate(RATE);
        let block = numbered(0, 512);
        assert_no_alloc(|| tap.write(&block));
        tap.renew_lease(1.0);
        assert_no_alloc(|| tap.write(&block));
    }
}
