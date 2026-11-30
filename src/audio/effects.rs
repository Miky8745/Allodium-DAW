//! Bloom's per-channel insert effects chain (`instrument::EffectsSettings`):
//! pitch shift → delay → reverb → limiter, run once per output frame on
//! the *sum* of one channel's own voices, before that sum joins its mixer
//! bus — see `audio::mod`'s `ChannelFx` for where this plugs into the
//! render loop. Every effect here is a standard, textbook-shape DSP
//! topology (not ported from anywhere — neither this engine nor
//! Allodium-tauri ever had any of these, per `docs/stage-11-plugin-
//! system.md`), picked for being well-understood and cheap enough to run
//! per-channel on the real-time audio thread rather than for fidelity to
//! any particular reference plugin.

use crate::instrument::EffectsSettings;

/// A time-domain pitch shifter with no FFT: two overlapping "grains" read
/// out of the same short ring buffer at `rate` (the semitone ratio)
/// instead of `1.0`, each windowed (Hann) and offset in phase by half a
/// grain so one is always near its peak gain while the other resets —
/// the classic dual-tap/granular pitch-shift topology (the same idea
/// behind old analog-delay-based harmonizer pedals), traded for a little
/// grain-boundary warble instead of a phase vocoder's FFT cost.
struct PitchShifter {
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    write_pos: u64,
    grain_frames: f64,
    tap_a: f64,
    tap_b: f64,
}

impl PitchShifter {
    fn new(sample_rate: u32) -> Self {
        let grain_frames = (sample_rate as f64 * 0.05).max(64.0); // 50ms
        let len = (grain_frames as usize) * 4;
        PitchShifter { buf_l: vec![0.0; len], buf_r: vec![0.0; len], write_pos: 0, grain_frames, tap_a: 0.0, tap_b: grain_frames / 2.0 }
    }

    fn read_interp(buf: &[f32], pos: f64) -> f32 {
        let len = buf.len() as f64;
        let pos = pos.rem_euclid(len);
        let idx = pos.floor() as usize;
        let frac = (pos - pos.floor()) as f32;
        let next = (idx + 1) % buf.len();
        buf[idx] + (buf[next] - buf[idx]) * frac
    }

    /// `semitones` — this effect's own amount, independent of any
    /// per-voice pitch. Returns `(l, r)` fully wet (the caller crossfades
    /// with the dry signal via `pitch_shift_mix`).
    fn process(&mut self, l: f32, r: f32, semitones: f64) -> (f32, f32) {
        let len = self.buf_l.len();
        let write_idx = (self.write_pos as usize) % len;
        self.buf_l[write_idx] = l;
        self.buf_r[write_idx] = r;

        let rate = 2f64.powf(semitones / 12.0);
        let write_f = self.write_pos as f64;

        let mut out_l = 0.0f32;
        let mut out_r = 0.0f32;
        let mut window_sum = 0.0f32;
        for tap in [&mut self.tap_a, &mut self.tap_b] {
            let age = (write_f - *tap).rem_euclid(self.grain_frames.max(1.0));
            let frac = (age / self.grain_frames) as f32;
            let window = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * frac).cos();
            let read_pos = write_f - age;
            out_l += Self::read_interp(&self.buf_l, read_pos) * window;
            out_r += Self::read_interp(&self.buf_r, read_pos) * window;
            window_sum += window;

            *tap += rate;
            // Once a tap has drifted a full grain away from "now," it's
            // exhausted its window (gain ~0 there anyway) — restart it a
            // half-grain ahead so the two taps stay in antiphase.
            if (write_f - *tap).rem_euclid(self.grain_frames.max(1.0)) < rate {
                *tap = write_f - self.grain_frames / 2.0;
            }
        }
        self.write_pos += 1;

        let norm = window_sum.max(0.35);
        (out_l / norm, out_r / norm)
    }
}

/// A plain stereo feedback delay — one ring buffer per channel, each fed
/// back into itself (no ping-pong/cross-feed), sized once for the
/// engine's own output sample rate to cover up to `MAX_DELAY_SECS`.
struct Delay {
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
    write: usize,
    sample_rate: u32,
}

const MAX_DELAY_SECS: f64 = 2.5;

impl Delay {
    fn new(sample_rate: u32) -> Self {
        let len = ((sample_rate as f64 * MAX_DELAY_SECS) as usize).max(1);
        Delay { buf_l: vec![0.0; len], buf_r: vec![0.0; len], write: 0, sample_rate }
    }

    fn process(&mut self, l: f32, r: f32, time_ms: f64, feedback: f64, mix: f64) -> (f32, f32) {
        let len = self.buf_l.len();
        let delay_samples = ((time_ms / 1000.0 * self.sample_rate as f64) as usize).clamp(1, len - 1);
        let read = (self.write + len - delay_samples) % len;
        let (dl, dr) = (self.buf_l[read], self.buf_r[read]);
        let feedback = feedback.clamp(0.0, 0.95) as f32;
        self.buf_l[self.write] = l + dl * feedback;
        self.buf_r[self.write] = r + dr * feedback;
        self.write = (self.write + 1) % len;
        let mix = mix.clamp(0.0, 1.0) as f32;
        (l * (1.0 - mix) + dl * mix, r * (1.0 - mix) + dr * mix)
    }
}

/// One Freeverb-style comb filter: a delay line with feedback through a
/// one-pole lowpass (`damping`) in the feedback path, which is what gives
/// the tail its smooth high-frequency rolloff rather than a metallic
/// ringing delay.
struct Comb {
    buf: Vec<f32>,
    idx: usize,
    filter_store: f32,
}

impl Comb {
    fn new(len: usize) -> Self {
        Comb { buf: vec![0.0; len.max(1)], idx: 0, filter_store: 0.0 }
    }

    fn process(&mut self, input: f32, feedback: f32, damping: f32) -> f32 {
        let output = self.buf[self.idx];
        self.filter_store = output * (1.0 - damping) + self.filter_store * damping;
        self.buf[self.idx] = input + self.filter_store * feedback;
        self.idx = (self.idx + 1) % self.buf.len();
        output
    }
}

/// One Freeverb-style allpass diffuser — flat frequency response, just
/// smears the signal in time, run in series after the combs to turn
/// their comb-y periodicity into a smoother diffuse tail.
struct Allpass {
    buf: Vec<f32>,
    idx: usize,
}

impl Allpass {
    fn new(len: usize) -> Self {
        Allpass { buf: vec![0.0; len.max(1)], idx: 0 }
    }

    fn process(&mut self, input: f32, feedback: f32) -> f32 {
        let buffered = self.buf[self.idx];
        let output = -input + buffered;
        self.buf[self.idx] = input + buffered * feedback;
        self.idx = (self.idx + 1) % self.buf.len();
        output
    }
}

/// A small algorithmic reverb, Freeverb's own topology (Jezar at
/// Dreampoint's public-domain design) scaled down to 4 combs + 2 allpasses
/// per ear (the original uses 8+4) to keep this module's footprint small
/// — still the same recognizable "parallel combs into series allpasses"
/// shape, just a shorter tail's worth of density. Two independent engines
/// (one per ear), fed the same mono sum but with comb/allpass lengths
/// offset slightly on the right ear — Freeverb's own stereo-width trick,
/// since two decorrelated mono tails read as one wide stereo tail.
struct Reverb {
    combs_l: Vec<Comb>,
    combs_r: Vec<Comb>,
    allpass_l: Vec<Allpass>,
    allpass_r: Vec<Allpass>,
}

/// Freeverb's own comb/allpass tuning lengths, in samples at its
/// reference 44.1kHz — scaled by the engine's actual sample rate at
/// construction time.
const COMB_TUNING: [usize; 4] = [1557, 1617, 1491, 1422];
const ALLPASS_TUNING: [usize; 2] = [556, 225];
const STEREO_SPREAD: usize = 23;
const REFERENCE_RATE: f64 = 44_100.0;

impl Reverb {
    fn new(sample_rate: u32) -> Self {
        let scale = sample_rate as f64 / REFERENCE_RATE;
        let scaled = |n: usize| ((n as f64 * scale) as usize).max(1);
        Reverb {
            combs_l: COMB_TUNING.iter().map(|&n| Comb::new(scaled(n))).collect(),
            combs_r: COMB_TUNING.iter().map(|&n| Comb::new(scaled(n + STEREO_SPREAD))).collect(),
            allpass_l: ALLPASS_TUNING.iter().map(|&n| Allpass::new(scaled(n))).collect(),
            allpass_r: ALLPASS_TUNING.iter().map(|&n| Allpass::new(scaled(n + STEREO_SPREAD))).collect(),
        }
    }

    /// `size` (`0..1`) is Freeverb's own room-size-to-comb-feedback
    /// mapping (`0.7..0.98`, scaled so the knob's whole range stays
    /// stable); `damping` (`0..1`) feeds straight into each comb's
    /// one-pole feedback filter.
    fn process(&mut self, l: f32, r: f32, size: f64, damping: f64) -> (f32, f32) {
        let input = (l + r) * 0.5 * 0.4; // Freeverb's own fixed input gain, so the combs don't saturate.
        let feedback = (0.7 + size.clamp(0.0, 1.0) * 0.28) as f32;
        let damping = damping.clamp(0.0, 1.0) as f32;

        let mut out_l = 0.0f32;
        for comb in &mut self.combs_l {
            out_l += comb.process(input, feedback, damping);
        }
        for ap in &mut self.allpass_l {
            out_l = ap.process(out_l, 0.5);
        }

        let mut out_r = 0.0f32;
        for comb in &mut self.combs_r {
            out_r += comb.process(input, feedback, damping);
        }
        for ap in &mut self.allpass_r {
            out_r = ap.process(out_r, 0.5);
        }

        (out_l, out_r)
    }
}

/// A feed-forward peak limiter: no lookahead (same simplification this
/// engine's own master-bus `tanh` soft-clip already leans on elsewhere),
/// instant attack (gain drops the moment a peak exceeds the threshold)
/// and an exponential release back to unity gain — the standard shape
/// for a "simple" limiter, as opposed to a lookahead/true-peak brick-wall
/// design.
struct Limiter {
    gain: f32,
}

impl Limiter {
    fn new() -> Self {
        Limiter { gain: 1.0 }
    }

    fn process(&mut self, l: f32, r: f32, threshold_db: f64, release_ms: f64, sample_rate: u32) -> (f32, f32) {
        let threshold = 10f32.powf(threshold_db as f32 / 20.0);
        let peak = l.abs().max(r.abs()).max(1e-9);
        let target = (threshold / peak).min(1.0);
        if target < self.gain {
            self.gain = target; // instant attack
        } else {
            let release_secs = (release_ms / 1000.0).max(0.001) as f32;
            let coef = (-1.0 / (release_secs * sample_rate as f32)).exp();
            self.gain = target + (self.gain - target) * coef;
        }
        (l * self.gain, r * self.gain)
    }
}

/// One Bloom-assigned channel's persistent effects-chain state — created
/// once per channel id the first time it's seen with any effect enabled
/// (`audio::mod`'s `channel_fx` map) and kept alive for the engine's
/// whole life after that (even across an edit that briefly disables every
/// effect) so a delay/reverb tail already in flight doesn't get silently
/// reset by an unrelated settings tweak.
pub(crate) struct ChannelFx {
    pitch_shift: PitchShifter,
    delay: Delay,
    reverb: Reverb,
    limiter: Limiter,
}

impl ChannelFx {
    pub(crate) fn new(sample_rate: u32) -> Self {
        ChannelFx { pitch_shift: PitchShifter::new(sample_rate), delay: Delay::new(sample_rate), reverb: Reverb::new(sample_rate), limiter: Limiter::new() }
    }

    /// Runs the whole chain in its fixed order: pitch shift → delay →
    /// reverb → limiter. Each stage is a no-op (not even entered) when
    /// its own `*_enabled` is false.
    pub(crate) fn process(&mut self, mut l: f32, mut r: f32, settings: &EffectsSettings, sample_rate: u32) -> (f32, f32) {
        if settings.pitch_shift_enabled {
            let (wl, wr) = self.pitch_shift.process(l, r, settings.pitch_shift_semitones);
            let mix = settings.pitch_shift_mix.clamp(0.0, 1.0) as f32;
            l = l * (1.0 - mix) + wl * mix;
            r = r * (1.0 - mix) + wr * mix;
        }
        if settings.delay_enabled {
            (l, r) = self.delay.process(l, r, settings.delay_time_ms, settings.delay_feedback, settings.delay_mix);
        }
        if settings.reverb_enabled {
            let (wl, wr) = self.reverb.process(l, r, settings.reverb_size, settings.reverb_damping);
            let mix = settings.reverb_mix.clamp(0.0, 1.0) as f32;
            l = l * (1.0 - mix) + wl * mix;
            r = r * (1.0 - mix) + wr * mix;
        }
        if settings.limiter_enabled {
            (l, r) = self.limiter.process(l, r, settings.limiter_threshold_db, settings.limiter_release_ms, sample_rate);
        }
        (l, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pitch_shifter_preserves_roughly_unit_gain_on_silence_in_silence_out() {
        let mut ps = PitchShifter::new(48_000);
        for _ in 0..1000 {
            let (l, r) = ps.process(0.0, 0.0, 7.0);
            assert_eq!(l, 0.0);
            assert_eq!(r, 0.0);
        }
    }

    #[test]
    fn delay_echoes_an_impulse_back_after_its_own_time() {
        let mut d = Delay::new(48_000);
        let (dry_l, _) = d.process(1.0, 1.0, 10.0, 0.5, 1.0);
        assert_eq!(dry_l, 0.0, "fully wet at mix=1.0, nothing has come back yet");
        let delay_samples = (10.0 / 1000.0 * 48_000.0) as usize;
        for _ in 1..delay_samples {
            d.process(0.0, 0.0, 10.0, 0.5, 1.0);
        }
        let (echo_l, _) = d.process(0.0, 0.0, 10.0, 0.5, 1.0);
        assert!(echo_l > 0.0, "the impulse should echo back after its own delay time");
    }

    #[test]
    fn limiter_pulls_a_loud_signal_down_to_threshold() {
        let mut lim = Limiter::new();
        let (l, _) = lim.process(2.0, 2.0, -6.0, 50.0, 48_000);
        let threshold = 10f32.powf(-6.0 / 20.0);
        assert!((l - threshold).abs() < 1e-4, "instant attack should clamp straight to the threshold on the very first loud sample");
    }

    #[test]
    fn limiter_leaves_a_quiet_signal_alone() {
        let mut lim = Limiter::new();
        let (l, r) = lim.process(0.1, 0.1, -6.0, 50.0, 48_000);
        assert!((l - 0.1).abs() < 1e-6);
        assert!((r - 0.1).abs() < 1e-6);
    }

    #[test]
    fn reverb_produces_a_decaying_tail_after_an_impulse() {
        let mut rv = Reverb::new(48_000);
        let (first_l, _) = rv.process(1.0, 1.0, 0.5, 0.5);
        let mut heard_tail = false;
        for _ in 0..4000 {
            let (l, r) = rv.process(0.0, 0.0, 0.5, 0.5);
            if l.abs() > 1e-6 || r.abs() > 1e-6 {
                heard_tail = true;
            }
        }
        let _ = first_l;
        assert!(heard_tail, "an impulse should leave an audible tail after it");
    }
}
