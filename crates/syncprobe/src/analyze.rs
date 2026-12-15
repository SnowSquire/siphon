//! The sync algorithm: continuous offset+drift tracking.
//!
//! Two recordings of one room differ by an unknown offset (different
//! ingest pipelines) and a slow drift (different encoder clocks). A
//! single static shift — the `MAutoAlign` model — aligns them at one
//! instant and nowhere else. Instead, this tracks the alignment as a
//! clock problem (the ACES/Kalman offset-and-skew formulation):
//!
//! 1. **Acquire.** On a 30 s buffer from each feed (what the daemon
//!    keeps in RAM), GCC-PHAT over the speech band searches ±30 s around
//!    the PDT-predicted lag (0 in wall coordinates). If that fails, a
//!    full-length envelope correlation supplies the prediction and the
//!    search repeats around it. SCOT weighting is the consensus check.
//! 2. **Track.** Every hop, the state `[offset, skew]` is predicted to
//!    the window centre, a GCC-PHAT measurement is taken in a narrow
//!    gate around the prediction (sub-sample by sinc refinement of the
//!    continuous correlation), and a Kalman update weighted by the
//!    measurement's plain correlation folds it in. Outliers are gated;
//!    six rejects in a row trigger re-acquisition. The plain correlation
//!    at the tracked lag doubles as the same-feed detector: ~1.0 while
//!    both broadcasts carry the identical feed, dropping when each
//!    streamer switches to their own mic while the lag line continues.
//! 3. **Report.** A robust line fit over accepted measurements gives
//!    offset-at-0 and drift for humans; the per-window filtered state
//!    gives `offset(t)` for machines. To *play* B synced onto A, warp
//!    B by that offset(t) — a time-varying delay plus resampling by the
//!    skew ([`warp_pcm`]) — indefinitely, which a static shift cannot do.
//!
//! Cost: one window's measurement is a few FFTs of ≤262144 points plus
//! the refinement search — milliseconds, against hop intervals of
//! seconds. The tracker runs orders of magnitude faster than real time,
//! which is what makes it seamless on a live 30 s ring buffer: between
//! measurements the *prediction* carries the current offset.

use serde::Deserialize;
use serde::Serialize;

use crate::capture::SAMPLE_RATE;
use crate::capture::load_manifest;
use crate::dsp;
use crate::dsp::Weighting;
use crate::playlist::StreamManifest;

const SR: f64 = SAMPLE_RATE as f64;

/// Tunables for [`analyze_pair`].
#[derive(Clone, Copy, Debug)]
pub struct Params {
    /// Tracking window length, seconds.
    pub window_secs: f64,
    /// Hop between window centres, seconds.
    pub hop_secs: f64,
    /// Tracking search half-width around the prediction, seconds.
    pub search_secs: f64,
    /// Acquisition buffer length, seconds (the daemon's RAM ring: 30 s).
    pub acquisition_secs: f64,
    /// Acquisition search half-width around the PDT prediction, seconds.
    pub range_secs: f64,
    /// GCC band limits, Hz.
    pub band_lo_hz: f64,
    pub band_hi_hz: f64,
}

impl Default for Params {
    fn default() -> Self {
        Self {
            window_secs: 8.0,
            hop_secs: 4.0,
            search_secs: 0.75,
            acquisition_secs: 30.0,
            range_secs: 30.0,
            band_lo_hz: 100.0,
            band_hi_hz: 7_000.0,
        }
    }
}

/// One decoded stream plus the manifest that anchors it in time.
pub struct CapturedAudio {
    pub manifest: StreamManifest,
    /// Mono f32le PCM at [`SAMPLE_RATE`], sample 0 = first captured
    /// audio segment's first sample.
    pub pcm: Vec<f64>,
}

impl CapturedAudio {
    /// Load `<login_dir>/audio.pcm` + `manifest.json`.
    pub fn load(login_dir: &std::path::Path) -> Result<Self, String> {
        let manifest = load_manifest(login_dir)?;
        let bytes = std::fs::read(login_dir.join("audio.pcm"))
            .map_err(|error| format!("{}: {error}", login_dir.display()))?;
        let mut pcm = Vec::with_capacity(bytes.len() / 4);
        for chunk in bytes.as_chunks::<4>().0 {
            pcm.push(f64::from(f32::from_le_bytes(*chunk)));
        }
        Ok(Self { manifest, pcm })
    }

    /// Wall-clock sample offset of sample 0: `(pdt - first_start)` in
    /// samples, or the broadcast-relative start when no PDT exists
    /// (see [`Self::pdt_aligned`]).
    fn wall_offset_samples(&self) -> i64 {
        let first_start_ms = i64::try_from(self.manifest.audio_first_start_ms()).unwrap_or(0);
        let anchor_ms = self.manifest.audio_pdt_ms().map_or(first_start_ms, |pdt| {
            i64::try_from(pdt).unwrap_or(0) - first_start_ms
        });
        (anchor_ms * i64::from(SAMPLE_RATE)) / 1000
    }

    fn pdt_aligned(&self) -> bool {
        self.manifest.audio_pdt_ms().is_some()
    }

    /// Broadcast-relative time (seconds) of PCM sample `index`.
    fn rel_secs(&self, index: i64) -> f64 {
        let first_start_ms = i64::try_from(self.manifest.audio_first_start_ms()).unwrap_or(0);
        (first_start_ms + index * 1000 / i64::from(SAMPLE_RATE)) as f64 / 1000.0
    }

    /// Slice `len` samples starting at wall-sample `wall_start` (in the
    /// pair-normalised wall coordinates of [`analyze_pair`], where
    /// `offset_norm` has already been applied), zero-padding outside.
    fn wall_slice(&self, offset_norm: i64, wall_start: i64, len: usize) -> Vec<f64> {
        let start = wall_start - offset_norm;
        let mut out = vec![0.0; len];
        for (slot_index, slot) in out.iter_mut().enumerate() {
            let source = start + slot_index as i64;
            if source >= 0 && (source as usize) < self.pcm.len() {
                *slot = self.pcm[source as usize];
            }
        }
        out
    }
}

/// One tracked window.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WindowRow {
    /// Window centre, seconds into A's broadcast-relative timeline.
    pub t_rel_s: f64,
    /// Measured lag at this window (B wall time − A wall time of the
    /// same event), seconds, sub-sample refined.
    pub lag_s: f64,
    /// Plain waveform correlation at the measured lag. ~1.0 on a shared
    /// feed; the room-mix value on split feeds.
    pub corr: f64,
    /// GCC-PHAT peak height (dimensionless).
    pub phat: f64,
    pub rms_a: f64,
    pub rms_b: f64,
    /// Either window overlaps an ad segment: in the timeline, but the
    /// content is not the room, so the window is not fused.
    pub has_ad: bool,
    /// Measurement accepted by the tracker gates (energy, correlation,
    /// innovation) and not an ad window.
    pub usable: bool,
    /// Tracker prediction at this centre, seconds.
    pub predicted_lag_s: f64,
    /// Tracker offset after this window's update, seconds: the
    /// continuous `offset(t)` a player applies to B.
    pub filtered_offset_s: f64,
}

/// The result of aligning one pair.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PairReport {
    pub a: String,
    pub b: String,
    /// Both first segments carried a PDT, so wall coordinates are real.
    pub pdt_aligned: bool,
    /// Acquisition lag (B − A) in wall coordinates, seconds.
    pub acquisition_lag_s: f64,
    /// Full-length envelope coarse lag, seconds (fallback sanity check).
    pub coarse_lag_s: f64,
    /// Envelope cosine at the coarse lag.
    pub envelope_corr: f64,
    /// Robust line-fit lag at A broadcast-relative t = 0, seconds.
    pub offset_s: f64,
    /// Robust line-fit drift, parts per million (positive: B runs fast).
    pub drift_ppm: f64,
    /// Final Kalman skew state, parts per million.
    pub kalman_skew_ppm: f64,
    /// Median absolute residual of fitted windows, milliseconds.
    pub fit_residual_ms: f64,
    pub inlier_windows: usize,
    pub total_windows: usize,
    /// Median correlation over the first band of usable windows
    /// (first min(120 s, span/4)).
    pub early_corr: f64,
    /// Median correlation over the last band.
    pub late_corr: f64,
    /// First sustained collapse of the rolling-median correlation from
    /// its plateau — the shared-feed → own-feed switch, in A-relative
    /// seconds. `None` when no collapse was found.
    pub transition_t_s: Option<f64>,
    pub windows: Vec<WindowRow>,
}

/// Align `b` onto `a` with the continuous tracker. See module docs.
#[must_use]
pub fn analyze_pair(a: &CapturedAudio, b: &CapturedAudio, params: &Params) -> PairReport {
    let pdt_aligned = a.pdt_aligned() && b.pdt_aligned();
    // Pair-normalised wall offsets: the earlier stream sits at 0.
    let raw_a = a.wall_offset_samples();
    let raw_b = b.wall_offset_samples();
    let base = raw_a.min(raw_b);
    let (off_a, off_b) = (raw_a - base, raw_b - base);

    let (coarse_lag_samples, envelope_corr) = coarse_envelope_lag(a, b, off_a, off_b);

    // Earliest wall centre where a full acquisition buffer fits in A.
    let acq_len = (params.acquisition_secs * SR).round() as i64;
    let first_centre = off_a.max(off_b) + acq_len / 2;
    let mut acquisition: Option<(i64, f64)> = None; // (centre, lag samples)
    for pred_lag in [0.0f64, coarse_lag_samples as f64] {
        let mut centre = first_centre;
        let tries_end =
            (first_centre + (120.0 * SR) as i64).min(off_a + a.pcm.len() as i64 - acq_len / 2);
        while centre <= tries_end {
            if let Some((lag, corr)) = acquire_at(a, b, off_a, off_b, centre, pred_lag, params)
                && corr > 0.12
            {
                acquisition = Some((centre, lag));
                break;
            }
            centre += (10.0 * SR) as i64;
        }
        if acquisition.is_some() {
            break;
        }
    }
    let (acq_centre, acq_lag) = acquisition.unwrap_or((first_centre, coarse_lag_samples as f64));

    let mut tracker = Tracker::new(acq_centre as f64, acq_lag);
    let windows = track_windows(a, b, off_a, off_b, &mut tracker, acq_centre, params);

    let points: Vec<(f64, f64)> = windows
        .iter()
        .filter(|window| window.usable)
        .map(|window| (window.t_rel_s, window.lag_s))
        .collect();
    let (offset_s, slope_s_per_s, residual_ms, inliers) = robust_line_fit(&points);

    let series: Vec<(f64, f64)> = windows
        .iter()
        .filter(|window| window.usable)
        .map(|window| (window.t_rel_s, window.corr))
        .collect();
    let (early_corr, late_corr, transition_t_s) = correlation_bands(&series);

    PairReport {
        a: a.manifest.login.clone(),
        b: b.manifest.login.clone(),
        pdt_aligned,
        acquisition_lag_s: acq_lag / SR,
        coarse_lag_s: coarse_lag_samples as f64 / SR,
        envelope_corr,
        offset_s,
        drift_ppm: slope_s_per_s * 1e6,
        kalman_skew_ppm: tracker.skew * 1e6,
        fit_residual_ms: residual_ms,
        inlier_windows: inliers,
        total_windows: windows.len(),
        early_corr,
        late_corr,
        transition_t_s,
        windows,
    }
}

/// Continuous `[offset, skew]` Kalman state, offset in samples at time
/// `t` (wall samples), skew in samples per sample (≈ ppm · 1e-6).
struct Tracker {
    t: f64,
    offset: f64,
    skew: f64,
    /// Covariance [[p00, p01], [p01, p11]].
    p00: f64,
    p01: f64,
    p11: f64,
}

impl Tracker {
    fn new(t: f64, offset: f64) -> Self {
        Self {
            t,
            offset,
            skew: 0.0,
            // ±3 samples on acquisition, ±30 ppm on skew: honest doubt.
            p00: 9.0,
            p01: 0.0,
            p11: (30e-6) * (30e-6),
        }
    }

    /// Advance the state to time `t` (forward in the tracking loop).
    fn predict_to(&mut self, t: f64) {
        // White acceleration noise density (skew random walk) for Q.
        const QA: f64 = 1e-18;
        let dt = t - self.t;
        if dt == 0.0 {
            return;
        }
        self.offset += self.skew * dt;
        // F = [[1, dt], [0, 1]]; P = F P Fᵀ + Q.
        let adt = dt.abs();
        let q00 = QA * adt * adt * adt / 3.0;
        let q01 = QA * adt * adt / 2.0 * dt.signum();
        let q11 = QA * adt;
        let p00 = self.p00 + 2.0 * dt * self.p01 + dt * dt * self.p11 + q00;
        let p01 = self.p01 + dt * self.p11 + q01;
        self.p00 = p00;
        self.p01 = p01;
        self.p11 += q11;
        self.t = t;
    }

    /// Fuse a lag measurement (samples) with variance `var`.
    /// Returns the innovation.
    fn update(&mut self, measurement: f64, var: f64) -> f64 {
        let innovation = measurement - self.offset;
        let gain = self.p00 / (self.p00 + var);
        let gain_skew = self.p01 / (self.p00 + var);
        self.offset += gain * innovation;
        self.skew += gain_skew * innovation;
        let (old_p00, old_p01) = (self.p00, self.p01);
        self.p00 = (1.0 - gain) * old_p00;
        self.p01 = (1.0 - gain) * old_p01;
        self.p11 -= gain_skew * old_p01;
        self.p11 = self.p11.max(0.0);
        innovation
    }

    /// Innovation standard deviation for gating: sqrt(P00 + var).
    fn innovation_sd(&self, var: f64) -> f64 {
        (self.p00.max(0.0) + var).sqrt()
    }
}

/// One acquisition attempt: GCC-PHAT on an `acquisition_secs` A-slice
/// against a B-slice centred at the same wall time plus `pred_lag`,
/// searching ±`range_secs`. Returns `(wall_lag_samples, plain_corr)`.
fn acquire_at(
    a: &CapturedAudio,
    b: &CapturedAudio,
    off_a: i64,
    off_b: i64,
    centre: i64,
    pred_lag: f64,
    params: &Params,
) -> Option<(f64, f64)> {
    let acq_len = (params.acquisition_secs * SR).round() as usize;
    let range = (params.range_secs * SR).round() as i64;
    let a_start = centre - (acq_len as i64) / 2;
    let slice_a = a.wall_slice(off_a, a_start, acq_len);
    if dsp::rms(&slice_a) <= 2e-4 {
        return None;
    }
    let b_start = a_start + pred_lag.round() as i64 - range;
    let slice_b = b.wall_slice(off_b, b_start, acq_len + 2 * range as usize);
    if dsp::rms(&slice_b) <= 2e-4 {
        return None;
    }
    let (slice_lag, _peak_phat) = dsp::gcc_weighted(
        &slice_a,
        &slice_b,
        range,
        range,
        Weighting::PhAT,
        Some((params.band_lo_hz, params.band_hi_hz)),
        SR,
        false,
    );
    // SCOT consensus: a second weighting must land near the PHAT lag,
    // or the acquisition is treated as unproven (caller retries).
    let (scot_lag, _) = dsp::gcc_weighted(
        &slice_a,
        &slice_b,
        range,
        range,
        Weighting::Scot,
        Some((params.band_lo_hz, params.band_hi_hz)),
        SR,
        false,
    );
    if (scot_lag - slice_lag).abs() > 8.0 {
        return None;
    }
    let wall_lag = pred_lag + (slice_lag - range as f64);
    let corr = dsp::normalized_corr_at(&slice_a, &slice_b, slice_lag.round() as i64);
    Some((wall_lag, corr))
}

/// Stage 2: sequential GCC-PHAT measurements fused by the tracker.
#[allow(clippy::too_many_arguments)]
fn track_windows(
    a: &CapturedAudio,
    b: &CapturedAudio,
    off_a: i64,
    off_b: i64,
    tracker: &mut Tracker,
    acq_centre: i64,
    params: &Params,
) -> Vec<WindowRow> {
    let window_len = (params.window_secs * SR).round().max(1.0) as usize;
    let hop = (params.hop_secs * SR).round().max(1.0) as i64;
    let search = (params.search_secs * SR).round() as i64;
    let end_a = off_a + a.pcm.len() as i64;

    // First centre on the hop grid at or after acquisition.
    let mut centre = off_a + (window_len as i64) / 2;
    while centre < acq_centre {
        centre += hop;
    }

    let mut windows = Vec::new();
    let mut rejects = 0usize;
    while centre + (window_len as i64) / 2 <= end_a {
        tracker.predict_to(centre as f64);
        let predicted = tracker.offset;
        let start_wall = centre - (window_len as i64) / 2;
        let slice_a = a.wall_slice(off_a, start_wall, window_len);
        let base_b_start = start_wall + predicted.round() as i64;
        let slice_b = b.wall_slice(off_b, base_b_start, window_len);
        let rms_a = dsp::rms(&slice_a);
        let rms_b = dsp::rms(&slice_b);

        let rel_a_start_ms = (a.rel_secs(start_wall - off_a) * 1000.0) as u64;
        let rel_a_end_ms = (a.rel_secs(start_wall - off_a + window_len as i64) * 1000.0) as u64;
        let other_start_ms = (b.rel_secs(base_b_start - off_b) * 1000.0) as u64;
        let other_end_ms = (b.rel_secs(base_b_start - off_b + window_len as i64) * 1000.0) as u64;
        let has_ad = a.manifest.audio_covers_ad(rel_a_start_ms, rel_a_end_ms)
            || b.manifest.audio_covers_ad(other_start_ms, other_end_ms);

        let loud_enough = rms_a > 2e-4 && rms_b > 2e-4;
        let (mut lag_s, mut corr, mut phat) = (predicted / SR, 0.0, 0.0);
        let mut accepted = false;
        if loud_enough {
            let (offset_frac, peak) = dsp::gcc_weighted(
                &slice_a,
                &slice_b,
                0,
                search,
                Weighting::PhAT,
                Some((params.band_lo_hz, params.band_hi_hz)),
                SR,
                true,
            );
            let total_lag = predicted.round() + offset_frac;
            let b_slice = b.wall_slice(off_b, start_wall + total_lag.round() as i64, window_len);
            corr = dsp::normalized_corr_at(&slice_a, &b_slice, 0);
            lag_s = total_lag / SR;
            phat = peak;
            // Measurement sigma: a clean shared feed pins the lag to a
            // fraction of a sample; a low-correlation room mix is
            // honestly less certain (but still sub-millisecond).
            let sigma = 0.3 + 3.0 * (1.0 - corr.clamp(0.0, 1.0));
            let var = sigma * sigma;
            let innovation = total_lag - predicted;
            let gate = (6.0 * tracker.innovation_sd(var)).max(0.05 * SR);
            if !has_ad && corr > 0.08 && innovation.abs() <= gate {
                tracker.update(total_lag, var);
                accepted = true;
                rejects = 0;
            } else if !has_ad {
                rejects += 1;
            }
        }
        if rejects >= 6 && loud_enough {
            // Lost lock (a jump, a long ad stretch in one feed, a
            // restart): re-acquire widely around the prediction.
            if let Some((lag, acq_corr)) = acquire_at(a, b, off_a, off_b, centre, predicted, params)
                && acq_corr > 0.12
            {
                *tracker = Tracker::new(centre as f64, lag);
                lag_s = lag / SR;
                rejects = 0;
            }
        }
        windows.push(WindowRow {
            t_rel_s: a.rel_secs(centre - off_a),
            lag_s,
            corr,
            phat,
            rms_a,
            rms_b,
            has_ad,
            usable: accepted,
            predicted_lag_s: predicted / SR,
            filtered_offset_s: tracker.offset / SR,
        });
        centre += hop;
    }
    windows
}

/// Envelope coarse lag over the full overlap (acquisition fallback and
/// PDT sanity check), in wall-coordinate samples, plus its cosine.
fn coarse_envelope_lag(a: &CapturedAudio, b: &CapturedAudio, off_a: i64, off_b: i64) -> (i64, f64) {
    const BLOCK: usize = 160; // 10 ms at 16 kHz
    let env_a = dsp::envelope(&a.pcm, BLOCK);
    let env_b = dsp::envelope(&b.pcm, BLOCK);
    let start_a = (off_a / BLOCK as i64).max(0) as usize;
    let start_b = (off_b / BLOCK as i64).max(0) as usize;
    let total = (start_a + env_a.len()).max(start_b + env_b.len());
    let mut wall_a = vec![0.0f64; total];
    let mut wall_b = vec![0.0f64; total];
    let demeaned_a = dsp::demeaned(&env_a);
    let demeaned_b = dsp::demeaned(&env_b);
    wall_a[start_a..start_a + demeaned_a.len()].copy_from_slice(&demeaned_a);
    wall_b[start_b..start_b + demeaned_b.len()].copy_from_slice(&demeaned_b);
    let (first, values) = dsp::xcorr(&wall_a, &wall_b);
    let (lag_blocks, _) = dsp::peak_in_range(&values, first, 0, i64::MAX / 2);
    let lag_blocks = lag_blocks.round() as i64;
    let corr = dsp::normalized_corr_at(&wall_a, &wall_b, lag_blocks);
    (lag_blocks * BLOCK as i64, corr)
}

/// Modified Bessel function I₀ by its power series (for the Kaiser
/// window; arguments here are ≤ β ≈ 9, so ~30 terms converge tightly).
fn bessel_i0(x: f64) -> f64 {
    let mut sum = 1.0f64;
    let mut term = 1.0f64;
    let quarter_x2 = x * x / 4.0;
    for k in 1..64 {
        term *= quarter_x2 / (f64::from(k) * f64::from(k));
        sum += term;
        if term < sum * 1e-15 {
            break;
        }
    }
    sum
}

/// Warp `source` onto reference timeline sample `i`: output sample `i`
/// is `source[i + lag_fn(i)]`, evaluated by a Kaiser-windowed sinc
/// interpolator — the variable-ratio resampler Chrome/WebRTC ship as
/// `SincResampler` (32-tap Kaiser kernel, precomputed sub-sample
/// kernels) and `FFmpeg` ships as libsoxr. This is the right tool for
/// clock-drift correction: the rate change is ~ppm, so pitch moves
/// *with* the rate back to truth, transparently. (WSOLA/OLA tempo
/// stretching — `FFmpeg` `atempo`, `Rubber Band`, `mpv`'s optional
/// rubberband filter — is for perceptible tempo changes without
/// pitch shift; at ppm ratios it only adds comb artifacts.)
/// This is the continuous sync a player applies: time-varying delay
/// plus resampling by the tracked skew, however long the stream runs.
///
/// Discontinuities are the exception: when `lag_fn` jumps (a feed
/// switch repeat/skip), there is no splice at all. The warp servo
/// steers the playback rate (clamped 0.8x-2x, 4 s time constant)
/// until the offset error is absorbed — WSOLA-rendered tempo-stretched
/// catch-up segments — then settles back to sinc micro-correction.
#[must_use]
pub fn warp_pcm(source: &[f64], out_len: usize, lag_fn: impl Fn(f64) -> f64) -> Vec<f64> {
    const RADIUS: i64 = 16; // 32 taps, Chrome's kKernelSize
    const BETA: f64 = 9.0;
    const TAU: f64 = 4.0 * SR; // catch-up servo time constant, samples
    const EXPAND: usize = 512; // WSOLA segment edge expansion, samples
    const PHASES: usize = 1024; // sub-sample kernel table resolution
    // Precompute one normalized kernel per sub-sample phase: tap j
    // reads source[base + j - RADIUS], distance d = frac - (j - RADIUS).
    let taps = (2 * RADIUS) as usize;
    let i0_beta = bessel_i0(BETA);
    let mut kernels = vec![vec![0.0f64; taps]; PHASES];
    for (phase, kernel) in kernels.iter_mut().enumerate() {
        let frac = phase as f64 / PHASES as f64;
        let mut sum = 0.0f64;
        for (slot, weight) in kernel.iter_mut().enumerate() {
            let d = frac - (slot as i64 - RADIUS) as f64;
            if d.abs() >= RADIUS as f64 {
                *weight = 0.0;
                continue;
            }
            let sinc = if d.abs() < 1e-9 {
                1.0
            } else {
                (std::f64::consts::PI * d).sin() / (std::f64::consts::PI * d)
            };
            let ratio = d / RADIUS as f64;
            let window = bessel_i0(BETA * (1.0 - ratio * ratio).sqrt()) / i0_beta;
            *weight = sinc * window;
            sum += *weight;
        }
        if sum.abs() > 1e-12 {
            for weight in kernel.iter_mut() {
                *weight /= sum;
            }
        }
    }
    let sinc_at = |at: f64| -> f64 {
        let base = at.floor() as i64;
        let frac = at - base as f64;
        let phase = ((frac * PHASES as f64) as usize).min(PHASES - 1);
        let kernel = &kernels[phase];
        let mut sum = 0.0f64;
        let mut weight_sum = 0.0f64;
        for (slot, &weight) in kernel.iter().enumerate() {
            let k = base + slot as i64 - RADIUS;
            if k < 0 || (k as usize) >= source.len() {
                continue;
            }
            sum += weight * source[k as usize];
            weight_sum += weight;
        }
        if weight_sum.abs() > 1e-12 {
            sum / weight_sum
        } else {
            0.0
        }
    };
    // Servo trajectory: the actual source position tracks the desired
    // one (i + lag) with rate steering, never a jump. Rate is clamped
    // to [0.8, 2.0]; the error decays with a 4 s time constant, so a
    // 2 s feed-switch jump starts at 1.5x and settles smoothly, and
    // ppm drift rides at rate ~1 - drift with a few samples of
    // steady-state error. Where |rate - 1| is more than a whisper,
    // the segment is WSOLA-rendered (tempo without pitch shift);
    // elsewhere the Kaiser sinc above is exact and transparent.
    let mut pos: Vec<f64> = Vec::with_capacity(out_len);
    let mut rate: Vec<f64> = Vec::with_capacity(out_len);
    let mut p = lag_fn(0.0);
    for index in 0..out_len {
        let desired = index as f64 + lag_fn(index as f64);
        if index == 0 {
            p = desired;
        }
        let err = desired - p;
        let r = (1.0 + err / TAU).clamp(0.8, 2.0);
        pos.push(p);
        rate.push(r);
        p += r;
    }
    // Base render: Kaiser sinc everywhere.
    let mut out: Vec<f64> = pos.iter().map(|&at| sinc_at(at)).collect();
    // Catch-up segments (|rate-1| > 0.2%): WSOLA-render, expanded by
    // 512 samples each side and equal-power crossfaded with the sinc
    // render at both edges so the mode switch itself is inaudible.
    let mut index = 0usize;
    while index < out_len {
        if (rate[index] - 1.0).abs() <= 0.002 {
            index += 1;
            continue;
        }
        let mut end = index + 1;
        while end < out_len && (rate[end] - 1.0).abs() > 0.002 {
            end += 1;
        }
        let a = index.saturating_sub(EXPAND);
        let b = (end + EXPAND).min(out_len);
        let rendered = render_wsola(source, &pos, a, b);
        for j in a..b {
            let blend = if j < index {
                // fade in over [a, index + EXPAND]
                ((j - a) as f64 + 0.5) / (index + EXPAND - a) as f64
            } else if j >= end {
                1.0 - ((j - end) as f64 + 0.5) / (b - end) as f64
            } else {
                1.0
            }
            .clamp(0.0, 1.0);
            if blend <= 0.0 {
                continue;
            }
            let angle = blend * std::f64::consts::FRAC_PI_2;
            out[j] = angle.cos() * out[j] + angle.sin() * rendered[j - a];
        }
        index = end;
    }
    out
}

/// WSOLA time-stretch render of `source` over output `[start, end)`,
/// following the servo positions `pos` (source position per output
/// sample). Frames of 1024 Hann samples every 256 output samples;
/// each frame's source start is similarity-searched (±256 samples)
/// against the previous frame's overlap content, overlap-added, and
/// normalised by the accumulated window weight.
fn render_wsola(source: &[f64], pos: &[f64], start: usize, end: usize) -> Vec<f64> {
    const WINDOW: usize = 1024;
    const HOP: usize = 256;
    const CORR_LEN: usize = 256;
    const SEARCH: i64 = 256;
    let seg_len = end - start;
    let mut accum = vec![0.0f64; seg_len + WINDOW];
    let mut weight = vec![0.0f64; seg_len + WINDOW];
    let hann: Vec<f64> = (0..WINDOW)
        .map(|i| 0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / WINDOW as f64).cos()))
        .collect();
    let mut prev_src: Option<i64> = None;
    let mut frame = 0usize;
    while frame * HOP < seg_len {
        let out_at = start + frame * HOP;
        let nominal = pos[out_at].round() as i64;
        let chosen = prev_src.map_or(nominal, |prev| {
            // Best continuation of the previous frame's overlap:
            // candidate's first CORR_LEN samples should resemble
            // the previous frame's samples at +HOP.
            let score = |cand: i64| -> f64 {
                let (mut dot, mut e_prev, mut e_cand) = (0.0f64, 0.0f64, 0.0f64);
                for offset in 0..CORR_LEN as i64 {
                    let (Some(&pv), Some(&cv)) = (
                        usize::try_from(prev + HOP as i64 + offset)
                            .ok()
                            .and_then(|i| source.get(i)),
                        usize::try_from(cand + offset)
                            .ok()
                            .and_then(|i| source.get(i)),
                    ) else {
                        return f64::NEG_INFINITY;
                    };
                    dot += pv * cv;
                    e_prev += pv * pv;
                    e_cand += cv * cv;
                }
                if e_prev == 0.0 || e_cand == 0.0 {
                    f64::NEG_INFINITY
                } else {
                    dot / (e_prev * e_cand).sqrt()
                }
            };
            let (mut best, mut best_score) = (nominal, f64::NEG_INFINITY);
            for delta in (-SEARCH..=SEARCH).step_by(4) {
                let value = score(nominal + delta);
                if value > best_score {
                    best_score = value;
                    best = nominal + delta;
                }
            }
            for delta in -4..=4 {
                let value = score(best + delta);
                if value > best_score {
                    best_score = value;
                    best += delta;
                }
            }
            best
        });
        for (slot, &window) in hann.iter().enumerate() {
            let src = chosen + slot as i64;
            if let Ok(src_index) = usize::try_from(src)
                && let Some(&sample) = source.get(src_index)
            {
                accum[frame * HOP + slot] += window * sample;
                weight[frame * HOP + slot] += window;
            }
        }
        prev_src = Some(chosen);
        frame += 1;
    }
    (0..seg_len)
        .map(|i| {
            if weight[i].abs() > 1e-9 {
                accum[i] / weight[i]
            } else {
                0.0
            }
        })
        .collect()
}

/// Early/late correlation medians and the transition time.
fn correlation_bands(series: &[(f64, f64)]) -> (f64, f64, Option<f64>) {
    if series.is_empty() {
        return (0.0, 0.0, None);
    }
    let first_t = series.first().map_or(0.0, |row| row.0);
    let last_t = series.last().map_or(0.0, |row| row.0);
    let band = (120.0f64).min(((last_t - first_t) / 4.0).max(0.0));
    let early = median_of_band(series, f64::NEG_INFINITY, first_t + band);
    let late = median_of_band(series, last_t - band, f64::INFINITY);
    (early, late, detect_transition(series))
}

fn median_of_band(rows: &[(f64, f64)], lo: f64, hi: f64) -> f64 {
    let mut values: Vec<f64> = rows
        .iter()
        .filter(|row| row.0 >= lo && row.0 < hi)
        .map(|row| row.1)
        .collect();
    median(&mut values)
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        values[mid]
    } else {
        values[mid - 1].midpoint(values[mid])
    }
}

/// Robust line fit for the human summary: Theil–Sen seed, MAD
/// rejection, least squares on inliers.
/// Returns `(offset_at_t0, slope, median_abs_residual_ms, inliers)`.
fn robust_line_fit(points: &[(f64, f64)]) -> (f64, f64, f64, usize) {
    if points.is_empty() {
        return (0.0, 0.0, 0.0, 0);
    }
    if points.len() < 3 {
        let offset = median(&mut points.iter().map(|point| point.1).collect::<Vec<_>>());
        return (offset, 0.0, 0.0, points.len());
    }
    let mut slopes: Vec<f64> = Vec::new();
    for (index, left) in points.iter().enumerate() {
        for right in &points[index + 1..] {
            let dt = right.0 - left.0;
            if dt.abs() >= 30.0 {
                slopes.push((right.1 - left.1) / dt);
            }
        }
    }
    if slopes.is_empty() {
        for (index, left) in points.iter().enumerate() {
            for right in &points[index + 1..] {
                let dt = right.0 - left.0;
                if dt != 0.0 {
                    slopes.push((right.1 - left.1) / dt);
                }
            }
        }
    }
    let slope = median(&mut slopes);
    let intercept = median(
        &mut points
            .iter()
            .map(|point| point.1 - slope * point.0)
            .collect::<Vec<_>>(),
    );
    let (mut offset, mut slope) = (intercept, slope);
    let mut inliers = points.len();
    for _ in 0..2 {
        let mut residuals: Vec<f64> = points
            .iter()
            .map(|point| (point.1 - (offset + slope * point.0)).abs())
            .collect();
        let mad = median(&mut residuals);
        let threshold = (4.0 * 1.4826 * mad).max(0.005);
        let kept: Vec<(f64, f64)> = points
            .iter()
            .filter(|point| (point.1 - (offset + slope * point.0)).abs() <= threshold)
            .copied()
            .collect();
        if kept.len() < 3 {
            break;
        }
        inliers = kept.len();
        let (next_offset, next_slope) = least_squares(&kept);
        offset = next_offset;
        slope = next_slope;
    }
    let mut residuals: Vec<f64> = points
        .iter()
        .map(|point| (point.1 - (offset + slope * point.0)).abs())
        .collect();
    let residual_ms = median(&mut residuals) * 1000.0;
    (offset, slope, residual_ms, inliers)
}

fn least_squares(points: &[(f64, f64)]) -> (f64, f64) {
    let n = points.len() as f64;
    let mean_t = points.iter().map(|point| point.0).sum::<f64>() / n;
    let mean_y = points.iter().map(|point| point.1).sum::<f64>() / n;
    let mut cov = 0.0;
    let mut var_t = 0.0;
    for &(t, y) in points {
        cov += (t - mean_t) * (y - mean_y);
        var_t += (t - mean_t) * (t - mean_t);
    }
    let slope = if var_t == 0.0 { 0.0 } else { cov / var_t };
    (mean_y - slope * mean_t, slope)
}

/// First sustained collapse of rolling-median correlation below its
/// plateau (shared feed → own feeds). Plateau = highest rolling
/// median; collapse = below `plateau - 0.25` for 3 consecutive values.
fn detect_transition(rows: &[(f64, f64)]) -> Option<f64> {
    const SMOOTH: usize = 5;
    const SUSTAIN: usize = 3;
    if rows.len() < SMOOTH + SUSTAIN {
        return None;
    }
    let mut rolling: Vec<f64> = Vec::with_capacity(rows.len());
    for index in 0..rows.len() {
        let lo = index + 1 - SMOOTH.min(index + 1);
        let mut values: Vec<f64> = rows[lo..=index].iter().map(|row| row.1).collect();
        rolling.push(median(&mut values));
    }
    let plateau = rolling.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !plateau.is_finite() || plateau <= 0.0 {
        return None;
    }
    let threshold = plateau - 0.25;
    for (index, &value) in rolling.iter().enumerate().skip(SMOOTH) {
        if value < threshold
            && rolling
                .iter()
                .skip(index)
                .take(SUSTAIN)
                .all(|next| *next < threshold)
        {
            return Some(rows[index].0);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playlist::Segment;
    use crate::playlist::TrackManifest;

    fn manifest(login: &str, pdt_ms: u64) -> StreamManifest {
        StreamManifest {
            login: login.to_owned(),
            user_id: "1".to_owned(),
            stream_id: "2".to_owned(),
            created_at: "2026-12-14T19:57:24Z".to_owned(),
            created_ms: crate::playlist::parse_iso8601_millis("2026-12-14T19:57:24Z").unwrap_or(0),
            captured_at_ms: 0,
            audio: Some(TrackManifest {
                variant: "audio_only".to_owned(),
                playlist_url: "https://example/index-dvr.m3u8".to_owned(),
                segments: vec![Segment {
                    sequence: 0,
                    start_ms: 0,
                    duration_ms: 900_000,
                    pdt_ms: Some(pdt_ms),
                    uri: "https://example/0.ts".to_owned(),
                    file: None,
                    map_uri: None,
                    map_file: None,
                    is_ad: false,
                    discontinuity_before: false,
                }],
            }),
            video: None,
        }
    }

    /// Band-limited, amplitude-modulated noise: fractional-sample shifts
    /// stay correlated (raw white noise does not) and the envelope
    /// carries burst rhythm for the coarse stage.
    fn noise(len: usize, seed: u64) -> Vec<f64> {
        fn step(state: &mut u64) -> f64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            (*state % 20001) as f64 / 10000.0 - 1.0
        }
        let mut state = seed.max(1);
        let mut signal: Vec<f64> = (0..len).map(|_| step(&mut state)).collect();
        for _ in 0..8 {
            let mut smoothed = signal.clone();
            for index in 1..len.saturating_sub(1) {
                smoothed[index] =
                    0.25 * signal[index - 1] + 0.5 * signal[index] + 0.25 * signal[index + 1];
            }
            signal = smoothed;
        }
        let block = (SAMPLE_RATE / 4) as usize;
        let mut level = 1.0f64;
        for (index, value) in signal.iter_mut().enumerate() {
            if index % block == 0 {
                let pick = (step(&mut state) * 10000.0) as i64 % 4;
                level = [0.15, 0.5, 1.0, 0.75][pick.unsigned_abs() as usize % 4];
            }
            *value *= level;
        }
        signal
    }

    /// `b[n] = a[n - lag(n)]` by linear interpolation; `lag_fn` in
    /// samples as a function of seconds.
    fn drifted(a: &[f64], lag_fn: impl Fn(f64) -> f64) -> Vec<f64> {
        (0..a.len())
            .map(|index| {
                let source = index as f64 - lag_fn(index as f64 / SR);
                let base = source.floor();
                let frac = source - base;
                let at = |i: f64| -> f64 {
                    if i < 0.0 || i >= a.len() as f64 {
                        0.0
                    } else {
                        a[i as usize]
                    }
                };
                at(base) * (1.0 - frac) + at(base + 1.0) * frac
            })
            .collect()
    }

    fn params() -> Params {
        Params {
            window_secs: 8.0,
            hop_secs: 4.0,
            search_secs: 2.0,
            ..Params::default()
        }
    }

    #[test]
    fn tracker_recovers_offset_and_continuous_drift() {
        // 150 s shared room. B's PDT is 10 s after A's (broadcasts
        // started 10 s apart); B's content additionally lags 2.5 s in
        // wall time and drifts +20 ppm. Wall lag = 12.5 s at t=0.
        let a_pcm = noise(150 * SAMPLE_RATE as usize, 97);
        let b_pcm = drifted(&a_pcm, |t| 2.5 * SR + t * 20e-6 * SR);
        let base = 1_797_278_244_000u64;
        let a = CapturedAudio {
            manifest: manifest("a", base),
            pcm: a_pcm,
        };
        let b = CapturedAudio {
            manifest: manifest("b", base + 10_000),
            pcm: b_pcm,
        };
        let report = analyze_pair(&a, &b, &params());
        assert!(
            (report.offset_s - 12.5).abs() < 0.05,
            "offset {} acq {} coarse {}",
            report.offset_s,
            report.acquisition_lag_s,
            report.coarse_lag_s
        );
        assert!(
            (report.drift_ppm - 20.0).abs() < 8.0,
            "line drift {} ppm, kalman {} ppm",
            report.drift_ppm,
            report.kalman_skew_ppm
        );
        assert!(
            (report.kalman_skew_ppm - 20.0).abs() < 10.0,
            "kalman skew {} ppm",
            report.kalman_skew_ppm
        );
        assert!(
            report.fit_residual_ms < 5.0,
            "residual {}",
            report.fit_residual_ms
        );
        assert!(
            report.transition_t_s.is_none(),
            "identical feeds never transition"
        );
        assert!(report.early_corr > 0.5, "early corr {}", report.early_corr);
        // Continuous filtered offset at the end reflects the drift:
        // ~12.5 s + 20 ppm · 146 s ≈ +2.9 ms over the start.
        let first = report.windows.first().expect("windows");
        let last = report.windows.last().expect("windows");
        assert!(
            (last.filtered_offset_s - first.filtered_offset_s - 0.0029).abs() < 0.002,
            "filtered drift {} -> {}",
            first.filtered_offset_s,
            last.filtered_offset_s
        );
    }

    #[test]
    fn tracker_detects_the_shared_to_split_transition() {
        // 240 s. First 120 s: identical feed (lag +0.3 s). After: B's
        // own mic — same bursts lowpassed, plus an independent signal.
        let len = 240 * SAMPLE_RATE as usize;
        let a_pcm = noise(len, 101);
        let shared = drifted(&a_pcm, |_| 0.3 * SR);
        let other = noise(len, 103);
        let mut lowpassed = 0.0f64;
        let b_pcm: Vec<f64> = (0..len)
            .map(|index| {
                let t = index as f64 / SR;
                if t < 120.0 {
                    shared[index]
                } else {
                    lowpassed += 0.2 * (shared[index] - lowpassed);
                    lowpassed * 2.0 + other[index] * 0.8
                }
            })
            .collect();
        let base = 1_797_278_244_000u64;
        let a = CapturedAudio {
            manifest: manifest("a", base),
            pcm: a_pcm,
        };
        let b = CapturedAudio {
            manifest: manifest("b", base),
            pcm: b_pcm,
        };
        let report = analyze_pair(&a, &b, &params());
        assert!(
            (report.offset_s - 0.3).abs() < 0.05,
            "offset {}",
            report.offset_s
        );
        let transition = report.transition_t_s.expect("transition");
        assert!(
            (110.0..145.0).contains(&transition),
            "transition at {transition} s"
        );
        assert!(report.early_corr > 0.6, "early {}", report.early_corr);
        assert!(
            report.late_corr < report.early_corr - 0.25,
            "late {} early {}",
            report.late_corr,
            report.early_corr
        );
    }

    #[test]
    fn warp_removes_a_drifting_offset() {
        // B lags 1.25 s and drifts +30 ppm. After tracking and warping
        // B onto A's timeline with offset(t), the residual lag at
        // sampled windows is a couple of samples — the continuous
        // correction a static shift cannot give.
        let len = 150 * SAMPLE_RATE as usize;
        let a_pcm = noise(len, 163);
        let b_pcm = drifted(&a_pcm, |t| 1.25 * SR + t * 30e-6 * SR);
        let base = 1_797_278_244_000u64;
        let a = CapturedAudio {
            manifest: manifest("a", base),
            pcm: a_pcm.clone(),
        };
        let b = CapturedAudio {
            manifest: manifest("b", base),
            pcm: b_pcm,
        };
        let report = analyze_pair(&a, &b, &params());
        let offsets: Vec<(f64, f64)> = report
            .windows
            .iter()
            .filter(|window| window.usable)
            .map(|window| (window.t_rel_s, window.filtered_offset_s * SR))
            .collect();
        let lag_fn = |sample: f64| -> f64 {
            let t = sample / SR;
            if offsets.is_empty() {
                return 0.0;
            }
            if t <= offsets[0].0 {
                return offsets[0].1;
            }
            for pair in offsets.windows(2) {
                if t >= pair[0].0 && t <= pair[1].0 {
                    let span = pair[1].0 - pair[0].0;
                    let frac = if span == 0.0 {
                        0.0
                    } else {
                        (t - pair[0].0) / span
                    };
                    return pair[0].1 + frac * (pair[1].1 - pair[0].1);
                }
            }
            offsets.last().map_or(0.0, |last| last.1)
        };
        let warped = warp_pcm(&b.pcm, a_pcm.len(), lag_fn);
        for centre_s in [30.0f64, 90.0, 140.0] {
            let start = ((centre_s - 4.0) * SR) as usize;
            let width = (8.0 * SR) as usize;
            let (lag, _peak) = dsp::gcc_phat(
                &a_pcm[start..start + width],
                &warped[start..start + width],
                0,
                16_000,
            );
            assert!(
                lag.abs() < 4.0,
                "residual lag after warp at {centre_s}s: {lag} samples"
            );
        }
    }

    #[test]
    fn warp_catches_up_a_lag_jump_by_tempo_not_by_splicing() {
        // Feed switch mid-stream: the lag jumps +2 s at 60 s. No splice:
        // the servo plays catch-up at up to ~1.5x (WSOLA tempo), the
        // offset error decays exponentially (τ = 4 s), and by +40 s the
        // warp is locked onto the post-jump trajectory.
        let len = 110 * SAMPLE_RATE as usize;
        let source = noise(len, 211);
        let jump_at = 60 * SAMPLE_RATE as usize;
        let jump = 2.0 * SR;
        let warped = warp_pcm(&source, len - 40_000, |sample| {
            if sample < jump_at as f64 { 0.0 } else { jump }
        });
        // No click anywhere: every sample-to-sample step stays in
        // family with the signal's natural steps before the jump.
        let diffs: Vec<f64> = warped
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .collect();
        let natural = diffs[..jump_at - 1000]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        let worst = diffs[jump_at - 1000..]
            .iter()
            .copied()
            .fold(0.0f64, f64::max);
        assert!(
            worst < 3.0 * natural,
            "catch-up click {worst} vs natural max step {natural}"
        );
        // Mid-catch-up the output is *between* trajectories — proof it
        // tempo-stretched through the gap instead of splicing: at
        // +0.5 s a splice would already match the post-jump trajectory
        // exactly (corr ~1); the servo output matches neither the
        // pre- nor post-jump unstretched content.
        let probe_at = jump_at + (0.5 * SR) as usize;
        let window = &warped[probe_at..probe_at + 8000];
        let corr_post = dsp::normalized_corr_at(
            window,
            &source[probe_at + 32000..probe_at + 32000 + 8000],
            0,
        );
        let corr_pre = dsp::normalized_corr_at(window, &source[probe_at..probe_at + 8000], 0);
        assert!(
            corr_post < 0.5 && corr_pre < 0.5,
            "mid-catch-up matches a trajectory (pre {corr_pre}, post {corr_post})"
        );
        // After catch-up the warp is locked on the post-jump trajectory:
        // residual servo error is ~1.5 samples there (the exponential
        // tail), so assert by GCC lag, not raw correlation.
        let after_at = jump_at + (40.0 * SR) as usize;
        let after = &warped[after_at..after_at + 8000];
        let expect = &source[after_at + 32000..after_at + 32000 + 8000];
        let (residual_lag, _peak) = dsp::gcc_phat(after, expect, 0, 1000);
        assert!(
            residual_lag.abs() < 4.0,
            "post-catch-up residual lag {residual_lag} samples"
        );
        let corr = dsp::normalized_corr_at(after, expect, residual_lag.round() as i64);
        assert!(corr > 0.95, "post-catch-up lock corr at best lag {corr}");
    }

    #[test]
    fn warp_burst_timing_follows_the_servo_through_a_jump() {
        // Event-timing verification (the stretched output itself is
        // never correlated back): bursts at known source positions
        // must land in the output where the servo trajectory predicts
        // — sample-exact before the jump, between trajectories during
        // catch-up, locked after it.
        let len = 115 * SAMPLE_RATE as usize;
        let mut source: Vec<f64> = noise(len, 307).iter().map(|value| value * 0.03).collect();
        let burst = |source: &mut [f64], at: usize| {
            for n in 0..480 {
                let window = 0.5 * (1.0 - (2.0 * std::f64::consts::PI * n as f64 / 480.0).cos());
                let tone = (2.0 * std::f64::consts::PI * 200.0 * n as f64 / SR).sin();
                source[at + n] += 0.8 * window * tone;
            }
        };
        let mut burst_positions: Vec<usize> = Vec::new();
        let mut at = 4000usize;
        while at + 480 < len {
            burst_positions.push(at);
            burst(&mut source, at);
            at += 80_000;
        }
        let jump_at = 60 * SAMPLE_RATE as usize;
        let jump = 2.0 * SR;
        let lag_fn = |sample: f64| {
            if sample < jump_at as f64 { 0.0 } else { jump }
        };
        let out_len = len - 40_000;
        let warped = warp_pcm(&source, out_len, lag_fn);
        // Independent servo simulation: where does the warp expect
        // each source position to land in the output?
        let servo_pos_of = |target: usize| -> usize {
            let mut p = lag_fn(0.0);
            for index in 0..out_len {
                let desired = index as f64 + lag_fn(index as f64);
                if index == 0 {
                    p = desired;
                }
                if p >= target as f64 {
                    return index;
                }
                let r = (1.0 + (desired - p) / (4.0 * SR)).clamp(0.8, 2.0);
                p += r;
            }
            out_len
        };
        // Burst onsets in the output: first 10 ms block over threshold
        // after at least 1 s of quiet.
        let detected: Vec<usize> = {
            let mut found = Vec::new();
            let mut quiet = 0usize;
            for (block, chunk) in warped.chunks(160).enumerate() {
                if dsp::rms(chunk) > 0.15 {
                    if quiet >= 100 {
                        found.push(block * 160);
                    }
                    quiet = 0;
                } else {
                    quiet += 1;
                }
            }
            found
        };
        // (source burst, tolerance): pre-jump, mid-catch-up, post-lock.
        for (source_burst, tolerance) in [
            (884_000usize, 800usize),
            (1_044_000, 3000),
            (1_604_000, 3000),
        ] {
            assert!(burst_positions.contains(&source_burst));
            let expected = servo_pos_of(source_burst);
            let nearest = detected
                .iter()
                .min_by_key(|&&start| start.abs_diff(expected))
                .copied()
                .expect("a burst must land in the output");
            assert!(
                nearest.abs_diff(expected) <= tolerance,
                "burst {source_burst}: landed at {nearest}, servo expects {expected}"
            );
        }
    }
}
