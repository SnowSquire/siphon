//! FFT-based correlation primitives.
//!
//! Lag convention, used everywhere: for signals `a` and `b`, lag `d` means
//! `b[n + d] ~= a[n]` — `b` is `a` delayed by `d` samples. (If the same
//! clap lands at `a[1000]` and `b[1030]`, the lag is `+30`.)
//!
//! Two estimators share one FFT correlation:
//!
//! - plain cross-correlation (`xcorr`), for the 100 Hz log-RMS envelopes,
//!   where a full-length search over minutes of audio is one FFT;
//! - GCC-PHAT (`gcc_phat`), which whitens the cross-power spectrum before
//!   the inverse FFT. That is the standard estimator for time-difference
//!   between two microphones in a reverberant room: it discounts the
//!   frequencies where one feed happens to be loud (a close mic on its
//!   own speaker) and keeps the shared structure.

#[derive(Clone, Copy, Debug, Default)]
pub struct C64 {
    re: f64,
    im: f64,
}

impl C64 {
    #[inline]
    const fn new(re: f64, im: f64) -> Self {
        Self { re, im }
    }
    #[inline]
    const fn mul(self, other: Self) -> Self {
        Self::new(
            self.re * other.re - self.im * other.im,
            self.re * other.im + self.im * other.re,
        )
    }
    #[inline]
    const fn conj(self) -> Self {
        Self::new(self.re, -self.im)
    }
    #[inline]
    fn abs(self) -> f64 {
        self.re.hypot(self.im)
    }
    #[inline]
    const fn add(self, other: Self) -> Self {
        Self::new(self.re + other.re, self.im + other.im)
    }
    #[inline]
    const fn sub(self, other: Self) -> Self {
        Self::new(self.re - other.re, self.im - other.im)
    }
}

// Reusable scratch buffers. GCC measurement allocates several
// multi-megabyte spectra per window; handing the allocator fresh
// mmap'd pages every call costs ~20% of runtime in page faults and
// zeroing (measured). The pool keeps faulted pages in rotation.
// Thread-local: the DSP is called from one thread at a time here,
// and each caller thread simply gets its own pool.
thread_local! {
    static BUF_POOL: std::cell::RefCell<Vec<Vec<C64>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn take_buf(n: usize) -> Vec<C64> {
    BUF_POOL.with(|pool| {
        pool.borrow_mut().pop().map_or_else(
            || vec![C64::default(); n],
            |mut buf| {
                buf.resize(n, C64::default());
                buf
            },
        )
    })
}

fn give_buf(mut buf: Vec<C64>) {
    buf.clear();
    BUF_POOL.with(|pool| {
        let mut pool = pool.borrow_mut();
        if pool.len() < 8 {
            pool.push(buf);
        }
    });
}

/// Smallest power of two `>= n` (and at least 1).
#[must_use]
pub const fn next_pow2(n: usize) -> usize {
    let mut out = 1usize;
    while out < n {
        out <<= 1;
    }
    out
}

/// Stockham autosort FFT: out-of-place ping-pong stages transposing
/// one index digit per stage (no bit-reversal pass), sequential
/// access in every loop — the form that autovectorizes (measured
/// ~1.7x the in-place DIT kernel it replaced). `inverse`
/// conjugate-flips and scales by `1/n`, so
/// `fft(fft(x, false), true)` is the identity.
pub fn fft(data: &mut [C64], inverse: bool) {
    let n = data.len();
    if n <= 1 {
        return;
    }
    let mut src = take_buf(n);
    src[..data.len()].copy_from_slice(data);
    let mut dst = take_buf(n);
    let mut sub_len = 2;
    while sub_len <= n {
        let half = sub_len / 2;
        let blocks = n / sub_len;
        let twiddles = stage_twiddles(sub_len, inverse);
        for block in 0..blocks {
            for o in 0..half {
                let u = src[block * half + o];
                let v = src[block * half + o + n / 2].mul(twiddles[o]);
                dst[block * sub_len + o] = u.add(v);
                dst[block * sub_len + o + half] = u.sub(v);
            }
        }
        std::mem::swap(&mut src, &mut dst);
        sub_len <<= 1;
    }
    data.copy_from_slice(&src);
    give_buf(src);
    give_buf(dst);
    if inverse {
        let scale = C64::new(1.0 / n as f64, 0.0);
        for value in data.iter_mut() {
            *value = value.mul(scale);
        }
    }
}

/// Per-stage twiddle tables for Stockham sub-transforms, cached by
/// (sub-transform length, direction): entry `o` is
/// `exp(sign * 2πi * o / len)` for `o in 0..len/2`, sequential.
type StageTwiddles = std::rc::Rc<Vec<C64>>;

thread_local! {
    static STAGE_TWIDDLES: std::cell::RefCell<
        std::collections::HashMap<(usize, bool), StageTwiddles>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn stage_twiddles(len: usize, inverse: bool) -> StageTwiddles {
    STAGE_TWIDDLES.with(|cache| {
        let key = (len, inverse);
        if let Some(hit) = cache.borrow().get(&key) {
            return hit.clone();
        }
        let sign = if inverse { 1.0 } else { -1.0 };
        let mut table = Vec::with_capacity(len / 2);
        for k in 0..len / 2 {
            let angle = sign * 2.0 * std::f64::consts::PI * k as f64 / len as f64;
            table.push(C64::new(angle.cos(), angle.sin()));
        }
        let table = std::rc::Rc::new(table);
        cache.borrow_mut().insert(key, table.clone());
        table
    })
}

fn spectrum(signal: &[f64], n: usize) -> Vec<C64> {
    let mut buf = take_buf(n);
    for (slot, &value) in buf.iter_mut().zip(signal.iter()) {
        *slot = C64::new(value, 0.0);
    }
    for slot in buf.iter_mut().skip(signal.len()) {
        *slot = C64::default();
    }
    fft(&mut buf, false);
    buf
}

/// Linear cross-correlation of `a` and `b` at every lag, ascending.
/// Returns `(first_lag, values)` where `values[i]` is the correlation at
/// lag `first_lag + i`, i.e. `sum_n a[n] * b[n + lag]`.
#[must_use]
pub fn xcorr(a: &[f64], b: &[f64]) -> (i64, Vec<f64>) {
    let n = next_pow2(a.len() + b.len());
    let fa = spectrum(a, n);
    let fb = spectrum(b, n);
    let mut cross = take_buf(n);
    for (slot, (&x, &y)) in cross.iter_mut().zip(fa.iter().zip(&fb)) {
        *slot = x.conj().mul(y);
    }
    fft(&mut cross, true);
    let result = correlation_from_spectrum(&cross, a.len(), b.len());
    give_buf(cross);
    give_buf(fa);
    give_buf(fb);
    result
}

/// Reorder a circular correlation spectrum into ascending linear lags.
/// For `corr[lag] = sum_n a[n] * b[n + lag]`, lag runs
/// `-(a_len - 1) ..= b_len - 1` (a's last sample against b's first at
/// the low end, a's first against b's last at the high end) — note
/// this is *not* symmetric when the signals differ in length, and
/// getting it backwards clips true peaks for short-vs-long slices
/// (acquisition). Negative lags live at the tail of the circular
/// array, positive at the head: two slice copies, no per-element
/// modular arithmetic.
fn correlation_from_spectrum(circ: &[C64], a_len: usize, b_len: usize) -> (i64, Vec<f64>) {
    let n = circ.len();
    let first = -(a_len as i64) + 1;
    let mut out = Vec::with_capacity(a_len + b_len - 1);
    if a_len > 1 {
        out.extend(circ[n - (a_len - 1)..].iter().map(|value| value.re));
    }
    out.extend(circ[..b_len].iter().map(|value| value.re));
    (first, out)
}

/// Cross-spectrum weighting for generalized cross-correlation
/// (Knapp & Carter). `PhAT` divides by the cross-spectrum magnitude —
/// phase only, the most robust in reverb; `Scot` divides by the geometric
/// mean of the two auto-spectra — gentler whitening, better when the
/// feeds' spectra differ a lot (a close mic vs a room mic); `Plain` is
/// ordinary cross-correlation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)] // Plain is exercised by tests; kept as the unwhitened baseline.
pub enum Weighting {
    PhAT,
    Scot,
    Plain,
}

/// Whitened cross-spectrum `conj(A)·B` under `weighting`, zeroed outside
/// `band_hz` (and at DC). Returns `(spectrum, fft_len)`.
#[allow(clippy::imprecise_flops)] // sqrt(x*x+y*y) over hypot: bounded magnitudes, measured faster
fn gcc_spectrum(
    a: &[f64],
    b: &[f64],
    weighting: Weighting,
    band_hz: Option<(f64, f64)>,
    sample_rate: f64,
) -> (Vec<C64>, usize) {
    let n = next_pow2(a.len() + b.len());
    let fa = spectrum(a, n);
    let fb = spectrum(b, n);
    let mut cross = take_buf(n);
    for (index, (&x, &y)) in fa.iter().zip(&fb).enumerate() {
        if index == 0 {
            cross[index] = C64::default();
            continue;
        }
        if let Some((lo, hi)) = band_hz {
            let bin = index.min(n - index) as f64;
            let hz = bin * sample_rate / n as f64;
            if hz < lo || hz > hi {
                cross[index] = C64::default();
                continue;
            }
        }
        let r = x.conj().mul(y);
        // sqrt(x*x + y*y) instead of hypot: magnitudes here are FFT
        // sums of bounded audio (<< 1e150), so overflow is impossible
        // and hypot's branchy accuracy work is wasted speed (~5%).
        let denominator = match weighting {
            Weighting::PhAT => (r.re * r.re + r.im * r.im).sqrt(),
            Weighting::Scot => {
                (x.re * x.re + x.im * x.im).sqrt() * (y.re * y.re + y.im * y.im).sqrt()
            }
            Weighting::Plain => 1.0,
        };
        cross[index] = if denominator == 0.0 {
            C64::default()
        } else {
            r.mul(C64::new(1.0 / denominator, 0.0))
        };
    }
    give_buf(fa);
    give_buf(fb);
    (cross, n)
}

/// Continuous (fractional-lag) correlation of a whitened cross-spectrum:
/// `Re sum_k W_k e^{2πi k τ/N} / N`, the inverse-DFT definition evaluated
/// at real `τ` — i.e. sinc interpolation of the integer-lag correlation,
/// which is unbiased where parabolic interpolation of the peak is not.
fn continuous_corr(whitened: &[C64], n: usize, tau: f64) -> f64 {
    // Signed frequencies: bins above Nyquist are negative frequencies,
    // so the phase there runs backwards. (At integer lags both readings
    // coincide; at fractional lags only the signed one interpolates
    // the integer correlation correctly.)
    let step_angle = 2.0 * std::f64::consts::PI * tau / n as f64;
    let step_up = C64::new(step_angle.cos(), step_angle.sin());
    let step_down = C64::new(step_angle.cos(), -step_angle.sin());
    let mut sum = whitened.first().copied().unwrap_or_default();
    let mut power = C64::new(1.0, 0.0);
    for (index, &value) in whitened.iter().enumerate().skip(1) {
        if index > n / 2 {
            break;
        }
        if index % 4096 == 0 {
            let magnitude = power.abs();
            if magnitude > 0.0 {
                power = power.mul(C64::new(1.0 / magnitude, 0.0));
            }
        }
        power = power.mul(step_up);
        sum = sum.add(value.mul(power));
    }
    let mut power = C64::new(1.0, 0.0);
    for index in (n / 2..n).rev() {
        // Bin `index` is signed frequency `index - n` (≤ 0 here in the
        // second half, excluding Nyquist already counted above when
        // the loop reached it: indices n/2+1..n remain, plus n/2).
        if index == n / 2 {
            continue;
        }
        if index % 4096 == 0 {
            let magnitude = power.abs();
            if magnitude > 0.0 {
                power = power.mul(C64::new(1.0 / magnitude, 0.0));
            }
        }
        power = power.mul(step_down);
        sum = sum.add(whitened[index].mul(power));
    }
    sum.re / n as f64
}

/// Maximize `continuous_corr` over `lag ± 1` by golden-section search.
/// 10 iterations take the bracket from 2 samples to ~0.02 samples —
/// far below audio-sync relevance and half the cost of 20.
fn refine_subsample(whitened: &[C64], n: usize, lag: i64) -> f64 {
    let centre = lag as f64;
    let (mut lo, mut hi) = (centre - 1.0, centre + 1.0);
    let inv_phi = (5.0f64.sqrt() - 1.0) / 2.0;
    let mut c = hi - inv_phi * (hi - lo);
    let mut d = lo + inv_phi * (hi - lo);
    let mut fc = continuous_corr(whitened, n, c);
    let mut fd = continuous_corr(whitened, n, d);
    for _ in 0..10 {
        if fc > fd {
            hi = d;
            d = c;
            fd = fc;
            c = hi - inv_phi * (hi - lo);
            fc = continuous_corr(whitened, n, c);
        } else {
            lo = c;
            c = d;
            fc = fd;
            d = lo + inv_phi * (hi - lo);
            fd = continuous_corr(whitened, n, d);
        }
    }
    lo.midpoint(hi)
}

/// Generalized cross-correlation lag of `b` relative to `a`, searching
/// `center ± max_lag` samples, with `weighting` and an optional band
/// limit in Hz. With `refine`, sub-sample refinement is by continuous
/// maximization of the whitened correlation (sinc interpolation), not a
/// parabola; without it the parabolic estimate is returned (plenty for
/// acquisition and consensus checks, and much cheaper).
/// Returns `(lag, peak)`; `peak` is the whitened correlation at the
/// integer peak.
#[must_use]
#[allow(clippy::too_many_arguments)] // signals + search + weighting + band + refinement
pub fn gcc_weighted(
    a: &[f64],
    b: &[f64],
    center: i64,
    max_lag: i64,
    weighting: Weighting,
    band_hz: Option<(f64, f64)>,
    sample_rate: f64,
    refine: bool,
) -> (f64, f64) {
    let (whitened, n) = gcc_spectrum(a, b, weighting, band_hz, sample_rate);
    let mut circular_spectrum = take_buf(n);
    circular_spectrum.copy_from_slice(&whitened);
    fft(&mut circular_spectrum, true);
    let (first, values) = correlation_from_spectrum(&circular_spectrum, a.len(), b.len());
    give_buf(circular_spectrum);
    let (parabolic_lag, peak) = peak_in_range(&values, first, center, max_lag);
    if !refine {
        give_buf(whitened);
        return (parabolic_lag, peak);
    }
    let integer_lag = peak_lag(&values, first, center, max_lag);
    let refined = refine_subsample(&whitened, n, integer_lag);
    give_buf(whitened);
    (refined, peak)
}

/// Integer argmax lag within `center ± max_lag` (the bracket centre for
/// [`refine_subsample`]).
fn peak_lag(values: &[f64], first: i64, center: i64, max_lag: i64) -> i64 {
    let lo = (center - max_lag).max(first);
    let hi = (center + max_lag).min(first + values.len() as i64 - 1);
    let mut best_lag = lo;
    let mut best = f64::NEG_INFINITY;
    for lag in lo..=hi {
        let value = values[(lag - first) as usize];
        if value > best {
            best = value;
            best_lag = lag;
        }
    }
    best_lag
}

/// GCC-PHAT lag of `b` relative to `a`, searching `center ± max_lag`
/// samples. Returns `(lag, peak)` with a subsample-refined `lag`.
/// `peak` is the whitened correlation at the peak (dimensionless; a
/// perfect shared signal approaches the fraction of bins that agree).
#[must_use]
#[allow(dead_code)] // test/entry-point convenience wrapper; the tracker calls gcc_weighted.
pub fn gcc_phat(a: &[f64], b: &[f64], center: i64, max_lag: i64) -> (f64, f64) {
    gcc_weighted(a, b, center, max_lag, Weighting::PhAT, None, 16_000.0, true)
}

/// Argmax of `values` (at lags `first, first+1, ...`) within
/// `center ± max_lag`, with parabolic sub-sample refinement.
/// Returns `(fractional_lag, peak_value)`.
#[must_use]
pub fn peak_in_range(values: &[f64], first: i64, center: i64, max_lag: i64) -> (f64, f64) {
    assert!(!values.is_empty(), "peak search over an empty correlation");
    let lo = (center - max_lag).max(first);
    let hi = (center + max_lag).min(first + values.len() as i64 - 1);
    let mut best_index = (lo - first) as usize;
    let mut best = f64::NEG_INFINITY;
    for lag in lo..=hi {
        let value = values[(lag - first) as usize];
        if value > best {
            best = value;
            best_index = (lag - first) as usize;
        }
    }
    let lag = (first + best_index as i64) as f64;
    let refined = parabolic_offset(values, best_index);
    (lag + refined, best)
}

/// Fractional offset of a peak at `index` from its neighbours, in
/// `[-1, 1]` samples; 0 at the edges or when the peak is flat.
fn parabolic_offset(values: &[f64], index: usize) -> f64 {
    if index == 0 || index + 1 >= values.len() {
        return 0.0;
    }
    let left = values[index - 1];
    let center = values[index];
    let right = values[index + 1];
    let denominator = left - 2.0 * center + right;
    if denominator == 0.0 {
        return 0.0;
    }
    (0.5 * (left - right) / denominator).clamp(-1.0, 1.0)
}

/// Cosine similarity of `a` and `b` shifted by `lag` (the `b` lag
/// convention above): `sum a[n] b[n + lag]` over the overlap, normalised
/// by the overlapped energies. This is the plain-correlation number the
/// same-feed / split-feed transition is read from: identical audio is
/// ~1.0, one room heard by two mics is whatever their shared energy is.
#[must_use]
pub fn normalized_corr_at(a: &[f64], b: &[f64], lag: i64) -> f64 {
    let start_a = (-lag).max(0);
    let start_b = (lag).max(0);
    let count = (a.len() as i64 - start_a)
        .min(b.len() as i64 - start_b)
        .max(0);
    if count == 0 {
        return 0.0;
    }
    let (start_a, start_b, count) = (start_a as usize, start_b as usize, count as usize);
    let mut dot = 0.0f64;
    let mut energy_a = 0.0f64;
    let mut energy_b = 0.0f64;
    for offset in 0..count {
        let av = a[start_a + offset];
        let bv = b[start_b + offset];
        dot += av * bv;
        energy_a += av * av;
        energy_b += bv * bv;
    }
    if energy_a == 0.0 || energy_b == 0.0 {
        return 0.0;
    }
    dot / (energy_a * energy_b).sqrt()
}

/// RMS energy of a slice.
#[must_use]
pub fn rms(signal: &[f64]) -> f64 {
    if signal.is_empty() {
        return 0.0;
    }
    let sum: f64 = signal.iter().map(|value| value * value).sum();
    (sum / signal.len() as f64).sqrt()
}

/// Log-RMS envelope at `block` samples per step (160 samples at 16 kHz is
/// 100 Hz). Log keeps a close-mic shout in one feed from swamping the
/// shared speech rhythm the coarse search lines up on.
#[must_use]
pub fn envelope(signal: &[f64], block: usize) -> Vec<f64> {
    assert!(block > 0);
    let mut out = Vec::with_capacity(signal.len().div_ceil(block));
    for chunk in signal.chunks(block) {
        out.push((rms(chunk) + 1e-4).ln());
    }
    out
}

/// Demean a copy (correlations of raw log-envelopes are dominated by the
/// shared DC term).
#[must_use]
pub fn demeaned(signal: &[f64]) -> Vec<f64> {
    if signal.is_empty() {
        return Vec::new();
    }
    let mean = signal.iter().sum::<f64>() / signal.len() as f64;
    signal.iter().map(|value| value - mean).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic pseudo-noise (xorshift), no RNG dependency.
    fn noise(len: usize, seed: u64) -> Vec<f64> {
        let mut state = seed.max(1);
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state % 20001) as f64 / 10000.0 - 1.0
            })
            .collect()
    }

    /// `b` = `a` delayed by `delay` samples (zero-padded at the front),
    /// plus independent noise at `noise_ratio` of the signal RMS.
    fn delayed(a: &[f64], delay: usize, noise_ratio: f64, seed: u64) -> Vec<f64> {
        let extra = noise(a.len(), seed);
        let scale = rms(a) * noise_ratio;
        (0..a.len())
            .map(|i| {
                let source = if i >= delay { a[i - delay] } else { 0.0 };
                source + extra[i] * scale / rms(&extra).max(1e-9)
            })
            .collect()
    }

    /// Naive O(n²) DFT oracle for the Stockham kernel.
    fn naive_dft(input: &[C64]) -> Vec<C64> {
        let n = input.len();
        (0..n)
            .map(|k| {
                let mut sum = C64::default();
                for (t, &sample) in input.iter().enumerate() {
                    let angle = -2.0 * std::f64::consts::PI * t as f64 * k as f64 / n as f64;
                    sum = sum.add(sample.mul(C64::new(angle.cos(), angle.sin())));
                }
                sum
            })
            .collect()
    }

    #[test]
    fn fft_matches_naive_dft() {
        for n in [2usize, 4, 8, 16, 64, 256] {
            let signal = noise(n, 7);
            let input: Vec<C64> = signal.iter().map(|&value| C64::new(value, 0.3)).collect();
            let want = naive_dft(&input);
            let mut got = input;
            fft(&mut got, false);
            for index in 0..n {
                assert!(
                    (got[index].re - want[index].re).abs() < 1e-9
                        && (got[index].im - want[index].im).abs() < 1e-9,
                    "n={n} index={index} got=({:.6},{:.6}) want=({:.6},{:.6})",
                    got[index].re,
                    got[index].im,
                    want[index].re,
                    want[index].im
                );
            }
            // Round-trip through both directions.
            fft(&mut got, true);
            for (index, &want) in signal.iter().enumerate() {
                assert!(
                    (got[index].re - want).abs() < 1e-9 && (got[index].im - 0.3).abs() < 1e-9,
                    "round-trip n={n} index={index}"
                );
            }
        }
    }

    #[test]
    fn fft_round_trips() {
        let signal = noise(64, 7);
        let mut buf: Vec<C64> = signal.iter().map(|&v| C64::new(v, 0.3)).collect();
        fft(&mut buf, false);
        fft(&mut buf, true);
        for (value, &want) in buf.iter().zip(&signal) {
            assert!((value.re - want).abs() < 1e-9, "re {value:?} want {want}");
            // The constant imaginary part round-trips too.
            assert!((value.im - 0.3).abs() < 1e-9, "im {value:?}");
        }
    }

    #[test]
    fn xcorr_finds_the_delay() {
        let a = noise(512, 11);
        let b = delayed(&a, 37, 0.0, 3);
        let (first, values) = xcorr(&a, &b);
        let (lag, _) = peak_in_range(&values, first, 0, 512);
        assert!((lag - 37.0).abs() < 1.0, "lag {lag}");
    }

    #[test]
    fn xcorr_finds_a_delay_beyond_a_len_for_unequal_lengths() {
        // Regression: acquisition slices are short-vs-long (480k vs
        // 1.44M); the true slice lag can exceed a_len - 1. Lag range
        // is [-(a_len-1), b_len-1], and the peak must be found there.
        let a = noise(512, 67);
        // b = a embedded starting at offset 700 (> a_len), zeros elsewhere.
        let mut b = vec![0.0f64; 2048];
        b[700..700 + a.len()].copy_from_slice(&a);
        let (first, values) = xcorr(&a, &b);
        let (lag, _) = peak_in_range(&values, first, 700, 100);
        assert!((lag - 700.0).abs() < 1.0, "unequal-length lag {lag}");
        // And the mirror: short b against long a.
        let (first, values) = xcorr(&b, &a);
        let (lag, _) = peak_in_range(&values, first, -700, 100);
        assert!((lag + 700.0).abs() < 1.0, "mirror lag {lag}");
    }

    #[test]
    fn xcorr_finds_a_negative_delay() {
        let a = noise(512, 13);
        // b leads a by 41: b[n] = a[n + 41] truncated, i.e. lag -41.
        let mut b = a[41..].to_vec();
        b.resize(a.len(), 0.0);
        let (first, values) = xcorr(&a, &b);
        let (lag, _) = peak_in_range(&values, first, 0, 512);
        assert!((lag + 41.0).abs() < 1.0, "lag {lag}");
    }

    #[test]
    fn gcc_phat_finds_a_subsample_delay_under_noise() {
        let a = noise(8192, 17);
        let b = delayed(&a, 1234, 0.5, 19);
        let (lag, peak) = gcc_phat(&a, &b, 0, 4096);
        assert!((lag - 1234.0).abs() < 2.0, "lag {lag} peak {peak}");
        assert!(peak > 0.05, "peak {peak}");
    }

    #[test]
    fn gcc_weighted_recovers_a_fractional_delay() {
        // Fractional delay by spectral phase shift on the zero-padded
        // signal (sinc interpolation with zero boundary): b = a delayed
        // by exactly 100.4 samples. Broadband smoothed noise, because
        // PHAT on a sparse-spectrum signal mostly amplifies leakage
        // bins and is meaningless there — verified against numpy.
        let raw = noise(32768, 53);
        let mut a: Vec<f64> = raw;
        for _ in 0..10 {
            let mut smoothed = a.clone();
            for index in 1..a.len() - 1 {
                smoothed[index] = 0.25 * a[index - 1] + 0.5 * a[index] + 0.25 * a[index + 1];
            }
            a = smoothed;
        }
        let tau = 100.4f64;
        let n = a.len();
        let padded = 2 * n;
        let mut spectrum: Vec<C64> = vec![C64::default(); padded];
        for (slot, &value) in spectrum.iter_mut().zip(&a) {
            *slot = C64::new(value, 0.0);
        }
        fft(&mut spectrum, false);
        for (index, bin) in spectrum.iter_mut().enumerate() {
            let signed = if index <= padded / 2 {
                index as i64
            } else {
                index as i64 - padded as i64
            };
            let angle = -2.0 * std::f64::consts::PI * signed as f64 * tau / padded as f64;
            *bin = bin.mul(C64::new(angle.cos(), angle.sin()));
        }
        fft(&mut spectrum, true);
        let mut whisper = noise(n, 59);
        for _ in 0..6 {
            let mut smoothed = whisper.clone();
            for index in 1..n - 1 {
                smoothed[index] =
                    0.25 * whisper[index - 1] + 0.5 * whisper[index] + 0.25 * whisper[index + 1];
            }
            whisper = smoothed;
        }
        let whisper_rms = rms(&whisper).max(1e-9);
        let b: Vec<f64> = spectrum
            .iter()
            .zip(&whisper)
            .map(|(bin, noise)| bin.re + noise * 0.02 * rms(&a) / whisper_rms)
            .collect();
        let (lag, _) = gcc_weighted(
            &a,
            &b,
            0,
            1024,
            Weighting::PhAT,
            Some((100.0, 7000.0)),
            16_000.0,
            true,
        );
        // Finite-window PHAT peaks carry a ~0.2-0.3 sample bias on this
        // construction (parabolic interpolation lands in the same
        // place); the refinement's job is to remove the interpolation
        // error on top of that, which lands it within 0.4 of truth.
        assert!((lag - 100.4).abs() < 0.4, "fractional lag {lag}");
        // SCOT consensus agrees to within a couple of samples.
        let (scot_lag, _) = gcc_weighted(
            &a,
            &b,
            0,
            1024,
            Weighting::Scot,
            Some((100.0, 7000.0)),
            16_000.0,
            false,
        );
        assert!((scot_lag - lag).abs() < 2.0, "scot {scot_lag} phat {lag}");
        // Plain (unwhitened) correlation agrees on identical spectra.
        let (plain_lag, _) = gcc_weighted(
            &a,
            &b,
            0,
            1024,
            Weighting::Plain,
            Some((100.0, 7000.0)),
            16_000.0,
            false,
        );
        assert!(
            (plain_lag - lag).abs() < 2.0,
            "plain {plain_lag} phat {lag}"
        );
    }

    #[test]
    fn gcc_phat_survives_a_lowpass_difference() {
        // Feed B through a one-pole lowpass: the close-mic / far-mic case.
        // The delay must survive even though the waveforms no longer match.
        let a = noise(8192, 23);
        let raw = delayed(&a, 500, 0.05, 29);
        let mut b = Vec::with_capacity(raw.len());
        let mut state = 0.0f64;
        for &value in &raw {
            state += 0.15 * (value - state);
            b.push(state * 4.0);
        }
        let (lag, _peak) = gcc_phat(&a, &b, 0, 2048);
        assert!((lag - 500.0).abs() < 5.0, "lag {lag}");
        // And the plain correlation at the GCC lag is far from 1: filtering
        // alone decorrelates waveforms the spectrum still agrees on.
        let plain = normalized_corr_at(&a, &b, lag.round() as i64);
        assert!(plain < 0.9, "plain {plain}");
    }

    #[test]
    fn normalized_corr_at_counts_overlap_only() {
        let a = noise(256, 31);
        let b = delayed(&a, 100, 0.0, 37);
        assert!(normalized_corr_at(&a, &b, 100) > 0.99);
        assert!(normalized_corr_at(&a, &b, 0).abs() < 0.2);
    }

    #[test]
    #[ignore = "microbenchmark, run explicitly"]
    fn bench_gcc_components() {
        use std::time::Instant;
        let a = noise(128_000, 71);
        let b = delayed(&a, 5000, 0.1, 73);
        let reps = 30;
        let t = Instant::now();
        for _ in 0..reps {
            let _ = gcc_phat(&a, &b, 0, 12_000);
        }
        eprintln!("gcc_phat(refine) x{reps}: {:?}", t.elapsed());
        let t = Instant::now();
        for _ in 0..reps {
            let _ = gcc_weighted(&a, &b, 0, 12_000, Weighting::PhAT, None, 16_000.0, false);
        }
        eprintln!("gcc_weighted(parabolic) x{reps}: {:?}", t.elapsed());
        let (whitened, n) = gcc_spectrum(&a, &b, Weighting::PhAT, None, 16_000.0);
        let t = Instant::now();
        for _ in 0..reps {
            let _ = refine_subsample(&whitened, n, 5000);
        }
        eprintln!("refine_subsample x{reps}: {:?}", t.elapsed());
        let mut buf = vec![C64::default(); 262_144];
        let t = Instant::now();
        for _ in 0..reps {
            fft(&mut buf, false);
        }
        eprintln!("fft262k x{reps}: {:?}", t.elapsed());
    }

    #[test]
    fn envelope_correlation_finds_a_coarse_delay() {
        // Bursty signal: an aperiodic gate (a periodic one would alias
        // the envelope peak every period).
        let mut a = Vec::new();
        let mut state = 41u64;
        let mut gate = 1.0f64;
        for i in 0..160_000 {
            if i % 2000 == 0 {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                gate = if state.is_multiple_of(4) {
                    1.0
                } else if state % 4 == 1 {
                    0.4
                } else {
                    0.05
                };
            }
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let sample = (state % 20001) as f64 / 10000.0 - 1.0;
            a.push(sample * gate);
        }
        let b = delayed(&a, 16_000, 0.3, 43);
        let env_a = demeaned(&envelope(&a, 160));
        let env_b = demeaned(&envelope(&b, 160));
        let (first, values) = xcorr(&env_a, &env_b);
        let (lag_blocks, _) = peak_in_range(&values, first, 0, 1000);
        let lag_samples = lag_blocks * 160.0;
        assert!(
            (lag_samples - 16_000.0).abs() < 480.0,
            "envelope lag {lag_samples}"
        );
    }
}
