//! Per-player audio output tap and output delay.
//!
//! The tap records the mono downmix actually handed to the output device
//! between a `begin_capture` and `take_capture` call (decimated to ~8 kHz
//! for the sync-group correlator), and holds an optional output delay that
//! a group sync uses to line delayed streams up without touching their
//! decoders. The callback feeds samples in place with a short mutex hold
//! per buffer; capture buffers are reserved at `begin_capture`, so the
//! real-time callback never allocates.

use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

/// Target capture rate for sync correlation (8 kHz).
pub const CAPTURE_RATE: u32 = 8_000;

pub struct TapState {
    pub(crate) active: bool,
    pub(crate) generation: u64,
    pub(crate) target: usize,
    pub(crate) samples: Vec<f32>,
    pub(crate) acc_sum: f32,
    pub(crate) acc_count: u32,
}

/// Shared between one player's UI handle and its output callback.
pub struct AudioTap {
    state: Mutex<TapState>,
    capturing: AtomicBool,
    delay: Mutex<Option<Instant>>,
    decimate: u32,
    capture_rate: u32,
}

impl AudioTap {
    #[must_use]
    pub fn new(device_rate: u32) -> Self {
        let decimate = (device_rate / CAPTURE_RATE).max(1);
        let capture_rate = (device_rate / decimate).max(1);
        Self {
            state: Mutex::new(TapState {
                active: false,
                generation: 0,
                target: 0,
                samples: Vec::new(),
                acc_sum: 0.0,
                acc_count: 0,
            }),
            capturing: AtomicBool::new(false),
            delay: Mutex::new(None),
            decimate,
            capture_rate,
        }
    }

    /// Rate of captured samples in hertz (8 kHz for a 48 kHz device).
    #[must_use]
    pub const fn capture_rate(&self) -> u32 {
        self.capture_rate
    }

    #[must_use]
    pub(crate) const fn decimate(&self) -> u32 {
        self.decimate
    }

    #[must_use]
    pub(crate) fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Relaxed)
    }

    pub(crate) fn lock_state(&self) -> std::sync::MutexGuard<'_, TapState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn mark_capture_done(&self) {
        self.capturing.store(false, Ordering::Relaxed);
    }

    /// Starts a capture for one sync pass; `target` is the number of
    /// downsampled mono samples to collect.
    pub fn begin_capture(&self, generation: u64, target: usize) {
        let mut state = self.lock_state();
        state.generation = generation;
        state.active = true;
        state.target = target;
        state.samples.clear();
        let spare = target.saturating_sub(state.samples.capacity());
        state.samples.reserve(spare);
        state.acc_sum = 0.0;
        state.acc_count = 0;
        drop(state);
        self.capturing.store(true, Ordering::Relaxed);
    }

    /// Takes the capture for `generation`. `None` when another pass
    /// replaced it; otherwise the samples collected (possibly empty for a
    /// silent/muted stream).
    #[must_use]
    pub fn take_capture(&self, generation: u64) -> Option<Vec<f32>> {
        let mut state = self.lock_state();
        if state.generation != generation {
            return None;
        }
        state.active = false;
        let samples = std::mem::take(&mut state.samples);
        drop(state);
        self.capturing.store(false, Ordering::Relaxed);
        Some(samples)
    }

    /// Pauses output for `delay` seconds from now: the callback emits
    /// silence without consuming the ring, which freezes the audio clock
    /// and therefore the video pacer too. Used by group sync to delay an
    /// early stream onto the group's latest stream.
    pub fn delay_by(&self, delay: Duration) {
        self.delay_until(Instant::now() + delay);
    }

    /// Pauses output until `at`; a shared deadline lets a group align
    /// several early streams against the same instant.
    pub fn delay_until(&self, at: Instant) {
        if Instant::now() >= at {
            self.clear_delay();
            return;
        }
        let mut until = self
            .delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *until = Some(at);
    }

    pub fn clear_delay(&self) {
        *self
            .delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    /// True while the callback should emit silence for an active delay.
    /// Clears an expired delay as a side effect.
    pub(crate) fn delay_active(&self) -> bool {
        let mut until = self
            .delay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(at) = *until else {
            return false;
        };
        if Instant::now() < at {
            true
        } else {
            *until = None;
            false
        }
    }
}

impl Default for AudioTap {
    fn default() -> Self {
        Self::new(48_000)
    }
}

/// Pushes one output frame's mono sample into a capture state.
#[inline]
pub fn push_capture(state: &mut TapState, mono: f32, decimate: u32) {
    if !state.active {
        return;
    }
    state.acc_sum += mono;
    state.acc_count += 1;
    if state.acc_count >= decimate {
        state.samples.push(state.acc_sum / state.acc_count as f32);
        state.acc_sum = 0.0;
        state.acc_count = 0;
        if state.samples.len() >= state.target {
            state.active = false;
        }
    }
}
