//! Real-time WSOLA tempo stretching for the player's audio ring.
//!
//! Adapted from the WSOLA renderer in `syncprobe/src/analyze.rs` (itself
//! the scirc/mpv `scaletempo2` family): 8 ms synthesis hop, 16 ms Hann
//! window (50% overlap), similarity search of the new frame's overlap
//! against the previous frame's continuation, overlap-add normalised by
//! the window weight. Here it runs online over decoded PCM chunks instead
//! of an offline `&[f64]` buffer, and at the device's channel count and
//! rate, so a catch-up can stretch audio without changing pitch.
//!
//! The search radius is bounded by the tempo deviation itself: if it were
//! allowed to reach the previous frame's exact continuation the search
//! would neutralise the stretch and quietly play at 1x. The source cursor
//! advances at the requested speed; similarity search only nudges the
//! frame phase around that cursor.

/// Streaming WSOLA over interleaved `f32` PCM at `sample_rate`.
pub struct TempoStretcher {
    channels: usize,
    sample_rate: u32,
    timescale: u32,
    /// Synthesis hop in frames (8 ms at 48 kHz) and window in frames
    /// (2 * hop, so consecutive frames overlap by one hop).
    hop: usize,
    window: usize,
    corr_len: usize,
    search_max: i64,
    hann: Vec<f32>,
    /// Interleaved source samples from `head_frame` onward.
    source: Vec<f32>,
    /// Absolute source frame index of `source[0]`.
    head_frame: i64,
    /// Track ticks of absolute source frame 0, once a chunk has arrived.
    base_pts: Option<i64>,
    /// Absolute source frame position of the next synthesis frame.
    frame_pos: f64,
    /// Absolute source frame chosen for the previous synthesis frame.
    prev_chosen: Option<i64>,
    /// Overlap-add accumulator for the next `window` output frames;
    /// the first `hop` frames are finalized after each added frame.
    accum: Vec<f32>,
    weight: Vec<f32>,
}

impl TempoStretcher {
    #[must_use]
    pub fn new(channels: u16, sample_rate: u32, timescale: u32) -> Self {
        let channels = usize::from(channels).max(1);
        let hop = ((f64::from(sample_rate) * 0.008).round() as usize).max(16);
        let window = hop * 2;
        let hann = (0..window)
            .map(|i| {
                (0.5 * (1.0 - (2.0 * std::f64::consts::PI * i as f64 / window as f64).cos())) as f32
            })
            .collect();
        let source = Vec::with_capacity(sample_rate as usize * channels * 2);
        Self {
            channels,
            sample_rate,
            timescale,
            hop,
            window,
            corr_len: hop,
            search_max: ((f64::from(sample_rate) * 0.005).round() as i64).max(8),
            hann,
            source,
            head_frame: 0,
            base_pts: None,
            frame_pos: 0.0,
            prev_chosen: None,
            accum: vec![0.0; window * channels],
            weight: vec![0.0; window],
        }
    }

    /// Drops all buffered source and timing (seek, config change, mute).
    pub fn clear(&mut self) {
        self.source.clear();
        self.head_frame = 0;
        self.base_pts = None;
        self.frame_pos = 0.0;
        self.prev_chosen = None;
        self.accum.fill(0.0);
        self.weight.fill(0.0);
    }

    const fn end_frame(&self) -> i64 {
        self.head_frame + (self.source.len() / self.channels) as i64
    }

    #[inline]
    fn sample(&self, frame: i64, channel: usize) -> f32 {
        let index = (frame - self.head_frame) as usize * self.channels + channel;
        self.source[index]
    }

    /// Appends one decoded chunk. `pts` is the track-tick timestamp of its
    /// first frame. A timestamp discontinuity (a gap or a replay) starts a
    /// fresh source timeline.
    pub fn push(&mut self, pts: i64, samples: &[f32]) {
        let frames = samples.len() / self.channels;
        if frames == 0 {
            return;
        }
        let keep = frames * self.channels;
        if let Some(base) = self.base_pts {
            let expected = base
                + (self.end_frame() as f64 * f64::from(self.timescale)
                    / f64::from(self.sample_rate))
                .round() as i64;
            let tolerance = (i64::from(self.timescale) / 20).max(1);
            if (pts - expected).abs() > tolerance {
                self.clear();
            }
        }
        if self.base_pts.is_none() {
            self.base_pts = Some(pts);
        }
        self.source.extend_from_slice(&samples[..keep]);
    }

    /// Emits the next overlap-add hop at `speed` (media seconds per output
    /// second) into `out`, returning the track-tick time of the chunk's
    /// first output sample. `None` means more source is needed.
    pub fn next_chunk(&mut self, speed: f32, out: &mut Vec<f32>) -> Option<i64> {
        let base_pts = self.base_pts?;
        let speed = if speed.is_finite() {
            speed.clamp(0.25, 4.0)
        } else {
            1.0
        };
        let window = self.window as i64;
        let nominal = self.frame_pos.round() as i64;
        let end = self.end_frame();
        let mut need_end = nominal + window;
        if let Some(prev) = self.prev_chosen {
            need_end = need_end.max(prev + window);
        }
        if end < need_end {
            return None;
        }

        let chosen = self.prev_chosen.map_or(nominal, |prev| {
            if (speed - 1.0).abs() < 0.001 {
                nominal
            } else {
                self.best_overlap(prev, nominal, speed, end)
            }
        });

        let rel = chosen - self.head_frame;
        let rel = usize::try_from(rel).ok()?;
        let channels = self.channels;
        for (slot, &window_weight) in self.hann.iter().enumerate() {
            let src = (rel + slot) * channels;
            let dst = slot * channels;
            for channel in 0..channels {
                self.accum[dst + channel] =
                    window_weight.mul_add(self.source[src + channel], self.accum[dst + channel]);
            }
            self.weight[slot] += window_weight;
        }

        out.clear();
        out.reserve(self.hop * channels);
        let h = self.hop;
        for slot in 0..h {
            let weight = self.weight[slot];
            let base = slot * channels;
            if weight.abs() > 1e-9 {
                for channel in 0..channels {
                    out.push(self.accum[base + channel] / weight);
                }
            } else {
                out.extend(std::iter::repeat_n(0.0f32, channels));
            }
        }
        // Keep the just-added frame's second half as the carry into the
        // next overlap, and clear the tail for the next frame.
        for slot in 0..h {
            self.weight[slot] = self.weight[h + slot];
            let src = (h + slot) * channels;
            let dst = slot * channels;
            self.accum.copy_within(src..src + channels, dst);
        }
        for slot in h..self.window {
            self.weight[slot] = 0.0;
            let base = slot * channels;
            self.accum[base..base + channels].fill(0.0);
        }

        let start = base_pts
            + (self.frame_pos * f64::from(self.timescale) / f64::from(self.sample_rate)).round()
                as i64;
        self.frame_pos = (h as f64).mul_add(f64::from(speed), self.frame_pos);
        self.prev_chosen = Some(chosen);
        self.trim(chosen);
        Some(start)
    }

    /// Finds a source frame near `nominal` whose leading overlap best
    /// matches the previous frame's continuation at `prev + hop`.
    fn best_overlap(&self, prev: i64, nominal: i64, speed: f32, end: i64) -> i64 {
        let hop = self.hop as i64;
        let window = self.window as i64;
        let target = prev + hop;
        if target < self.head_frame || target + hop > end {
            return nominal;
        }
        // Keep the search narrower than the frame advance the tempo asks
        // for: matching the previous frame's exact continuation would
        // cancel the stretch and play at 1x until the search loses it.
        let natural = ((speed - 1.0).abs() * self.hop as f32 * 0.5) as i64;
        let radius = natural.min(self.search_max).max(0);
        if radius < 1 {
            return nominal;
        }
        let score = |cand: i64| -> f32 {
            if cand < self.head_frame || cand + window > end {
                return f32::NEG_INFINITY;
            }
            let (mut dot, mut e_prev, mut e_cand) = (0.0f32, 0.0f32, 0.0f32);
            for offset in 0..self.corr_len as i64 {
                for channel in 0..self.channels {
                    let pv = self.sample(target + offset, channel);
                    let cv = self.sample(cand + offset, channel);
                    dot = pv.mul_add(cv, dot);
                    e_prev = pv.mul_add(pv, e_prev);
                    e_cand = cv.mul_add(cv, e_cand);
                }
            }
            if e_prev <= 0.0 || e_cand <= 0.0 {
                f32::NEG_INFINITY
            } else {
                dot / (e_prev * e_cand).sqrt()
            }
        };
        let mut best = nominal;
        let mut best_score = score(nominal);
        let mut delta = -radius;
        while delta <= radius {
            if delta != 0 {
                let value = score(nominal + delta);
                if value > best_score {
                    best_score = value;
                    best = nominal + delta;
                }
            }
            delta += 4;
        }
        for delta in -3..=3 {
            if delta == 0 {
                continue;
            }
            let value = score(best + delta);
            if value > best_score {
                best_score = value;
                best += delta;
            }
        }
        best
    }

    /// Drops source frames no future search can reach. Compaction is
    /// deferred until a few thousand frames are behind the cursor so the
    /// steady stream costs no per-chunk move.
    fn trim(&mut self, chosen: i64) {
        let keep = (self.frame_pos.round() as i64)
            .min(chosen)
            .saturating_sub(self.search_max)
            .saturating_sub(self.window as i64)
            .saturating_sub(8);
        if keep <= self.head_frame + 4096 {
            return;
        }
        let drop_frames = (keep - self.head_frame) as usize;
        let available = self.source.len() / self.channels;
        let drop_frames = drop_frames.min(available);
        self.source.drain(..drop_frames * self.channels);
        self.head_frame += drop_frames as i64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(frames: usize, channels: usize, rate: u32) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * channels);
        for i in 0..frames {
            let value = (2.0 * std::f32::consts::PI * 440.0 * i as f32 / rate as f32).sin() * 0.5;
            for _ in 0..channels {
                out.push(value);
            }
        }
        out
    }

    #[test]
    fn speed_up_consumes_source_faster_without_pitch_shift() {
        let rate = 48_000;
        let channels = 2;
        let mut tempo = TempoStretcher::new(channels as u16, rate, 90_000);
        let input_frames = rate as usize / 2; // 0.5 s
        let pcm = sine(input_frames, channels, rate);
        tempo.push(90_000, &pcm);
        let mut out = Vec::with_capacity(tempo.hop * channels);
        let mut out_frames = 0usize;
        let mut last_pts = 0i64;
        while let Some(pts) = tempo.next_chunk(1.5, &mut out) {
            assert!(pts >= last_pts, "anchor timestamps stay monotonic");
            last_pts = pts;
            out_frames += out.len() / channels;
        }
        // What was emitted at 1.5x takes 1.5 * output time of source, and
        // the lookahead window is the only input left unrendered.
        let consumed = out_frames as f64 * 1.5;
        let expected = (input_frames - tempo.window) as f64;
        assert!(
            (consumed - expected).abs() <= 2.0 * tempo.hop as f64,
            "emitted {out_frames} frames = {consumed} source, expected ~{expected}"
        );
        // Peak amplitude of the stretched sine stays intact (no gain blowup
        // from the window normalisation).
        let peak = out.iter().fold(0.0f32, |m, &v| m.max(v.abs()));
        assert!(peak <= 0.75, "peak {peak} stayed bounded");
    }

    #[test]
    fn unity_speed_reproduces_the_input_after_the_half_window() {
        let rate = 48_000;
        let channels = 2;
        let mut tempo = TempoStretcher::new(channels as u16, rate, 90_000);
        let input_frames = 4_000;
        let pcm: Vec<f32> = (0..input_frames * channels)
            .map(|i| (i / channels) as f32 / 4_000.0)
            .collect();
        tempo.push(90_000, &pcm);
        let mut out = Vec::with_capacity(tempo.hop * channels);
        let mut out_frames = 0usize;
        let mut first_pts = None;
        while let Some(pts) = tempo.next_chunk(1.0, &mut out) {
            if first_pts.is_none() {
                first_pts = Some(pts);
            }
            // Once into steady state the normalized overlap-add reproduces
            // the ramp at the source cursor.
            for frame in 0..out.len() / channels {
                let expected = (out_frames + frame) as f32 / 4_000.0;
                let got = out[frame * channels];
                if out_frames + frame >= tempo.window {
                    assert!((got - expected).abs() < 1e-4, "{got} != {expected}");
                }
            }
            out_frames += out.len() / channels;
        }
        assert_eq!(first_pts, Some(90_000));
        assert!(out_frames > input_frames - tempo.window);
    }

    #[test]
    fn clear_restarts_the_timeline() {
        let mut tempo = TempoStretcher::new(2, 48_000, 90_000);
        let pcm = sine(1_200, 2, 48_000);
        tempo.push(90_000, &pcm);
        let mut out = Vec::new();
        assert!(tempo.next_chunk(1.0, &mut out).is_some());
        tempo.clear();
        assert!(tempo.next_chunk(1.0, &mut out).is_none());
        tempo.push(180_000, &pcm);
        let pts = tempo.next_chunk(1.0, &mut out).unwrap();
        assert_eq!(pts, 180_000);
    }
}
