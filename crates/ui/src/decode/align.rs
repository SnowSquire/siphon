//! Live-audio lag estimation for sync groups.
//!
//! Given two mono ~8 kHz capture buffers taken over the same wall window,
//! find the integer sample lag `d` with `other[n + d] ~= reference[n]`
//! (the syncprobe convention: positive means `other` is late). A
//! box-decimated waveform correlation finds the coarse lag over +/-2 s,
//! then a full-rate normalized waveform correlation over a fixed central
//! window refines it to one sample. Low peaks are rejected rather than
//! applied as a bogus shift.

/// Maximum lag searched, in seconds.
pub const MAX_LAG_SECS: f64 = 2.0;
/// Capture duration for a sync pass, in seconds.
pub const CAPTURE_SECS: f64 = 5.0;
/// Minimum peak waveform correlation to treat two feeds as shared audio.
pub const MIN_PEAK: f64 = 0.15;
const COARSE_DECIMATE: usize = 8;

/// Finds the waveform lag of `other` relative to `reference` in samples.
/// Returns `None` when the captures are too short or no shared signal is
/// strong enough (`peak` below [`MIN_PEAK`]).
#[must_use]
pub fn find_lag(reference: &[f32], other: &[f32], sample_rate: u32) -> Option<(i64, f64)> {
    let rate = f64::from(sample_rate);
    let len = reference.len().min(other.len());
    if sample_rate == 0 {
        return None;
    }
    // Search up to MAX_LAG_SECS, shrinking the search when a capture is
    // short (an underrun during the pass) so at least half a second of
    // central waveform remains for the normalized correlation refine.
    let min_central = (sample_rate / 2) as usize;
    if len < min_central {
        return None;
    }
    let wanted = (MAX_LAG_SECS * rate).round() as i64;
    let max_lag = wanted.min(i64::try_from((len - min_central) / 2).ok()?);
    if max_lag <= 0 {
        return None;
    }
    let coarse = coarse_lag(reference, other, max_lag)?;
    // Refine +/- 2 decimated samples around the coarse peak with
    // normalized waveform correlation over a fixed central window.
    let margin = usize::try_from(max_lag).ok()?;
    let central = len.saturating_sub(2 * margin);
    if central < min_central {
        return None;
    }
    let half_window = i64::try_from(COARSE_DECIMATE * 2).ok()?;
    let lo = (coarse - half_window).max(-max_lag);
    let hi = (coarse + half_window).min(max_lag);
    let mut best_lag = coarse;
    let mut best = f64::NEG_INFINITY;
    for lag in lo..=hi {
        let score = waveform_corr(reference, other, lag, margin, central)?;
        if score > best {
            best = score;
            best_lag = lag;
        }
    }
    if best < MIN_PEAK {
        None
    } else {
        Some((best_lag, best))
    }
}

fn downsample(samples: &[f32], factor: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(samples.len() / factor);
    for chunk in samples.chunks_exact(factor) {
        let sum: f64 = chunk.iter().map(|value| f64::from(*value)).sum();
        out.push(sum / factor as f64);
    }
    out
}

fn prefix_energy(samples: &[f64]) -> Vec<f64> {
    let mut out = Vec::with_capacity(samples.len() + 1);
    let mut total = 0.0f64;
    out.push(total);
    for value in samples {
        total = value.mul_add(*value, total);
        out.push(total);
    }
    out
}

fn coarse_lag(reference: &[f32], other: &[f32], max_lag: i64) -> Option<i64> {
    let factor = COARSE_DECIMATE;
    let a = downsample(reference, factor);
    let b = downsample(other, factor);
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let energy_a = prefix_energy(&a);
    let energy_b = prefix_energy(&b);
    let max_coarse = max_lag / i64::try_from(factor).ok()?;
    let mut best_lag = 0_i64;
    let mut best = f64::NEG_INFINITY;
    for lag in -max_coarse..=max_coarse {
        let start_a = (-lag).max(0) as usize;
        let start_b = lag.max(0) as usize;
        let count = a
            .len()
            .saturating_sub(start_a)
            .min(b.len().saturating_sub(start_b));
        if count < 16 {
            continue;
        }
        let mut dot = 0.0f64;
        for i in 0..count {
            dot = a[start_a + i].mul_add(b[start_b + i], dot);
        }
        let ea = energy_a[start_a + count] - energy_a[start_a];
        let eb = energy_b[start_b + count] - energy_b[start_b];
        if ea <= 1e-12 || eb <= 1e-12 {
            continue;
        }
        let score = dot / (ea * eb).sqrt();
        if score > best {
            best = score;
            best_lag = lag;
        }
    }
    if best <= f64::NEG_INFINITY {
        return None;
    }
    best_lag.checked_mul(i64::try_from(factor).ok()?)
}

fn waveform_corr(a: &[f32], b: &[f32], lag: i64, margin: usize, central: usize) -> Option<f64> {
    let lag = isize::try_from(lag).ok()?;
    let start_b = margin.checked_add_signed(lag)?;
    let start_a = margin;
    let end_b = start_b.checked_add(central)?;
    if end_b > b.len() || start_a + central > a.len() {
        return None;
    }
    let mut dot = 0.0f64;
    let mut ea = 0.0f64;
    let mut eb = 0.0f64;
    for i in 0..central {
        let av = f64::from(a[start_a + i]);
        let bv = f64::from(b[start_b + i]);
        dot = av.mul_add(bv, dot);
        ea = av.mul_add(av, ea);
        eb = bv.mul_add(bv, eb);
    }
    if ea <= 1e-12 || eb <= 1e-12 {
        return None;
    }
    Some(dot / (ea * eb).sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_noise(frames: usize) -> Vec<f32> {
        let mut state = 0x1234_5678u32;
        let mut out = Vec::with_capacity(frames);
        for _ in 0..frames {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = ((state >> 8) as f32 / 8_388_608.0) - 1.0;
            out.push(noise * 0.25);
        }
        // Give the noise a slow speech-like envelope so the coarse RMS
        // envelope finds the lag too.
        for (index, value) in out.iter_mut().enumerate() {
            let t = index as f32 / 8000.0;
            let envelope = 0.8f32.mul_add((t * 2.3).sin().abs(), 0.2);
            *value *= envelope;
        }
        out
    }

    #[test]
    fn finds_a_known_waveform_lag() {
        let rate = 8000;
        let len = rate as usize * 5;
        let reference = pseudo_noise(len);
        let shift = 1234_i64;
        let mut other = vec![0.0f32; len];
        for (index, out) in other.iter_mut().enumerate() {
            let source = index as i64 - shift;
            if source >= 0 && (source as usize) < len {
                *out = reference[source as usize];
            }
        }
        let (lag, peak) = find_lag(&reference, &other, rate).expect("shared signal");
        assert!((lag - shift).abs() <= 2, "lag {lag} vs {shift}");
        assert!(peak > 0.8, "peak {peak}");
    }

    #[test]
    fn finds_a_known_lag_in_a_short_capture() {
        let rate = 8000;
        let len = rate as usize * 4;
        let reference = pseudo_noise(len);
        let shift = 5000_i64;
        let mut other = vec![0.0f32; len];
        for (index, out) in other.iter_mut().enumerate() {
            let source = index as i64 - shift;
            if source >= 0 && (source as usize) < len {
                *out = reference[source as usize];
            }
        }
        let (lag, peak) = find_lag(&reference, &other, rate).expect("shared signal");
        assert!((lag - shift).abs() <= 2, "lag {lag} vs {shift}");
        assert!(peak > 0.8, "peak {peak}");
    }

    #[test]
    fn rejects_unrelated_noise() {
        let rate = 8000;
        let len = rate as usize * 5;
        let a = pseudo_noise(len);
        let mut b = pseudo_noise(len);
        // Decorrelate by reversing.
        b.reverse();
        assert!(find_lag(&a, &b, rate).is_none());
    }
}
