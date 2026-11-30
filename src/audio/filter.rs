//! The engine's "standard VCF": a biquad filter (`Biquad`) plus a filter
//! envelope (`FilterEnv`) that sweeps its cutoff over time — shared by
//! `audio::voice`'s per-note/per-channel filtering (the original's
//! per-note `modX`/`modY` filter, and Bloom's instrument filter alike).

use crate::instrument;

/// Which RBJ biquad topology `Biquad` computes coefficients for — this
/// engine's "standard VCF": one 2-pole filter node that can be any of the
/// three types a synth voice typically wants, rather than the lowpass-only
/// topology this engine shipped with before (see `docs/stage-11-plugin-
/// system.md`'s "Highpass/bandpass filter types fall back to unfiltered"
/// scope cut, now closed).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum BiquadKind {
    Lowpass,
    Highpass,
    /// Constant 0dB peak gain — RBJ's "BPF (constant 0 dB peak gain)"
    /// variant, so sweeping cutoff doesn't also sweep perceived loudness.
    Bandpass,
}

impl From<instrument::FilterType> for BiquadKind {
    fn from(t: instrument::FilterType) -> Self {
        match t {
            instrument::FilterType::Lowpass => BiquadKind::Lowpass,
            instrument::FilterType::Highpass => BiquadKind::Highpass,
            instrument::FilterType::Bandpass => BiquadKind::Bandpass,
        }
    }
}

/// A one-pole-per-stage RBJ biquad (lowpass/highpass/bandpass), applied to
/// a voice's mono sample before its pan split — Allodium-tauri's own
/// per-note `modX` (cutoff)/`modY` (resonance/Q) filter uses this as a
/// fixed lowpass; Bloom's instrument filter (`trigger_instrument_note`/
/// `trigger_live_note`) picks whichever `BiquadKind` the preset/channel
/// asks for. `bypass()` (the no-filter case) skips the coefficient math
/// entirely rather than running an identity filter, so the common "no
/// filtering" case costs nothing extra per sample. `set_cutoff` recomputes
/// coefficients in place, preserving the running `x1/x2/y1/y2` state, so a
/// filter envelope (`Voice::filter_env`) can sweep cutoff over time
/// without a click at every recompute.
#[derive(Clone, Copy)]
pub(super) enum Biquad {
    Bypass,
    Active { kind: BiquadKind, b0: f32, b1: f32, b2: f32, a1: f32, a2: f32, x1: f32, x2: f32, y1: f32, y2: f32 },
}

impl Biquad {
    pub(super) fn bypass() -> Self {
        Biquad::Bypass
    }

    /// `cutoff_hz` at/above ~49% of `sample_rate` (Nyquist) is treated as
    /// "fully open" for a lowpass — the RBJ formula's `sin`/`cos` terms
    /// become numerically unstable right at Nyquist, and a note's default
    /// `mod_x: 1.0` maps to 20kHz, which is above Nyquist at common sample
    /// rates anyway. A highpass has no such bypass range (its "fully open"
    /// end is a near-zero cutoff, which the RBJ formula handles fine); a
    /// bandpass is never bypassed — it always filters by definition.
    pub(super) fn new(kind: BiquadKind, cutoff_hz: f32, q: f32, sample_rate: u32) -> Self {
        if kind == BiquadKind::Lowpass {
            let nyquist = sample_rate as f32 * 0.5;
            if cutoff_hz >= nyquist * 0.98 {
                return Biquad::Bypass;
            }
        }
        let mut f = Biquad::Active { kind, b0: 0.0, b1: 0.0, b2: 0.0, a1: 0.0, a2: 0.0, x1: 0.0, x2: 0.0, y1: 0.0, y2: 0.0 };
        f.set_cutoff(cutoff_hz, q, sample_rate);
        f
    }

    /// Recomputes this filter's coefficients for a new cutoff/Q, leaving
    /// its running state (and `Bypass`-ness) untouched — a no-op on
    /// `Bypass`, since nothing ever un-bypasses mid-voice.
    pub(super) fn set_cutoff(&mut self, cutoff_hz: f32, q: f32, sample_rate: u32) {
        let Biquad::Active { kind, b0, b1, b2, a1, a2, .. } = self else { return };
        let omega = 2.0 * std::f32::consts::PI * cutoff_hz.max(20.0) / sample_rate as f32;
        let (sin_o, cos_o) = (omega.sin(), omega.cos());
        let alpha = sin_o / (2.0 * q.max(0.01));
        let a0 = 1.0 + alpha;
        let (nb0, nb1, nb2) = match kind {
            BiquadKind::Lowpass => (((1.0 - cos_o) / 2.0) / a0, ((1.0 - cos_o)) / a0, ((1.0 - cos_o) / 2.0) / a0),
            BiquadKind::Highpass => (((1.0 + cos_o) / 2.0) / a0, (-(1.0 + cos_o)) / a0, ((1.0 + cos_o) / 2.0) / a0),
            BiquadKind::Bandpass => ((alpha) / a0, 0.0, (-alpha) / a0),
        };
        *b0 = nb0;
        *b1 = nb1;
        *b2 = nb2;
        *a1 = (-2.0 * cos_o) / a0;
        *a2 = (1.0 - alpha) / a0;
    }

    pub(super) fn process(&mut self, x: f32) -> f32 {
        let Biquad::Active { b0, b1, b2, a1, a2, x1, x2, y1, y2, .. } = self else { return x };
        let y = *b0 * x + *b1 * *x1 + *b2 * *x2 - *a1 * *y1 - *a2 * *y2;
        *x2 = *x1;
        *x1 = x;
        *y2 = *y1;
        *y1 = y;
        y
    }
}

/// A voice's own filter-envelope state (`instrument::FilterShape`'s
/// `env_depth`/`env_attack`/`env_decay`) — modulates the voice's `filter`
/// cutoff over time rather than leaving it at its static base value,
/// closing `docs/stage-11-plugin-system.md`'s "filter envelope parsed but
/// not applied" scope cut. An attack→decay-to-zero shape (no sustain
/// stage — SFZ's own `fileg` opcodes don't have one either), added to the
/// base cutoff in cents so `depth_cents` can push the filter either open
/// or closed from wherever the static knobs left it. Coefficients are
/// only recomputed every `RECOMPUTE_EVERY` frames (a block update, the
/// standard way real synths amortize a sweeping filter's trig cost)
/// rather than every single sample.
pub(super) struct FilterEnv {
    base_cutoff_hz: f32,
    depth_cents: f32,
    attack_frames: u64,
    decay_frames: u64,
    q: f32,
    countdown: u32,
}

const FILTER_ENV_RECOMPUTE_EVERY: u32 = 32;

impl FilterEnv {
    pub(super) fn new(base_cutoff_hz: f32, depth_cents: f32, attack_frames: u64, decay_frames: u64, q: f32) -> Self {
        FilterEnv { base_cutoff_hz, depth_cents, attack_frames, decay_frames, q, countdown: 0 }
    }

    /// `0..1`: ramps up over `attack_frames`, then back down to `0` over
    /// `decay_frames` — never sustains.
    pub(super) fn level_at(&self, frame: u64) -> f32 {
        if frame < self.attack_frames {
            frame as f32 / self.attack_frames.max(1) as f32
        } else {
            let into = frame - self.attack_frames;
            if into >= self.decay_frames {
                0.0
            } else {
                1.0 - into as f32 / self.decay_frames.max(1) as f32
            }
        }
    }

    /// Advances this voice's block countdown and, when it elapses,
    /// recomputes `filter`'s cutoff for the envelope's level at `frame`.
    pub(super) fn tick(&mut self, frame: u64, filter: &mut Biquad, sample_rate: u32) {
        if self.countdown == 0 {
            let mod_cents = self.depth_cents * self.level_at(frame);
            let cutoff = (self.base_cutoff_hz * 2f32.powf(mod_cents / 1200.0)).clamp(instrument::CUTOFF_MIN as f32, instrument::CUTOFF_MAX as f32);
            filter.set_cutoff(cutoff, self.q, sample_rate);
            self.countdown = FILTER_ENV_RECOMPUTE_EVERY;
        }
        self.countdown -= 1;
    }
}

/// `Note::mod_x` (`0..1`) to a filter cutoff in Hz, logarithmic 50Hz–20kHz
/// so the control feels even across its range (a linear Hz mapping would
/// spend most of the knob's travel on frequencies nobody can hear the
/// difference between). `1.0` (the default) lands at 20kHz, i.e.
/// `Biquad::new`'s own "fully open" bypass range.
pub(super) fn mod_x_to_cutoff_hz(mod_x: f64) -> f32 {
    const MIN_HZ: f32 = 50.0;
    const MAX_HZ: f32 = 20_000.0;
    MIN_HZ * (MAX_HZ / MIN_HZ).powf(mod_x.clamp(0.0, 1.0) as f32)
}

/// `Note::mod_y` (`0..1`) to filter Q (resonance) — `0.0` (the default) is
/// a gentle non-resonant rolloff, `1.0` a sharp resonant peak at cutoff.
pub(super) fn mod_y_to_q(mod_y: f64) -> f32 {
    const MIN_Q: f32 = 0.5;
    const MAX_Q: f32 = 10.0;
    MIN_Q + (MAX_Q - MIN_Q) * mod_y.clamp(0.0, 1.0) as f32
}

/// `Note::fine_pitch` (cents, `-1200..=1200`) to a playback-rate
/// multiplier — same `2^(n/12)` family `pitch_to_playback_rate` uses, just
/// in cents (1/100 semitone) instead of whole semitones.
pub(super) fn cents_to_rate_multiplier(cents: f64) -> f64 {
    2f64.powf(cents / 1200.0)
}
