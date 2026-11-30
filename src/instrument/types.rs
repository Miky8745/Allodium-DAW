//! Per-channel instrument settings — Bloom, this rewrite's first plugin
//! (`crate::plugin`). Ported from Allodium-tauri's `instrument/types.ts`
//! (see `docs/stage-11-plugin-system.md`). Saved on `Channel::instrument`;
//! when `enabled` is false the channel behaves exactly as before Bloom
//! existed (the audio engine's fixed envelope, step hits ring out). When
//! true, the envelope/filter below shape every voice, and the sound comes
//! from the SFZ preset at `preset_path`, or from the channel's own
//! sample when no preset is loaded.

use serde::{Deserialize, Serialize};

pub const MACRO_COUNT: usize = 8;
pub const CUTOFF_MIN: f64 = 20.0;
pub const CUTOFF_MAX: f64 = 20_000.0;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum FilterType {
    Lowpass,
    Highpass,
    Bandpass,
}

impl Default for FilterType {
    fn default() -> Self {
        FilterType::Lowpass
    }
}

/// `Vec<f64>` wrapped in its own struct so quick-xml writes one `<value>`
/// tag per macro instead of needing an `Option`-shaped bare list — the
/// same wrapper-struct convention `project.rs`'s own `ChannelsXml`/
/// `ContentXml`/etc. already use for every other list field.
#[derive(Serialize, Deserialize, Clone, Default)]
pub struct MacrosXml {
    #[serde(rename = "value", default)]
    pub value: Vec<f64>,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct InstrumentSettings {
    pub enabled: bool,
    #[serde(default)]
    pub preset_path: String,
    pub attack: f64,
    pub decay: f64,
    /// `0..1` of peak.
    pub sustain: f64,
    pub release: f64,
    pub filter_type: FilterType,
    /// Hz, `CUTOFF_MIN..CUTOFF_MAX` (max + no env depth = no filter).
    pub cutoff: f64,
    /// dB, `0..24` (SFZ's own unit).
    pub resonance: f64,
    /// Cents, `-9600..9600`.
    pub filter_env_depth: f64,
    pub filter_env_attack: f64,
    /// Decays back to the base cutoff.
    pub filter_env_decay: f64,
    /// Semitones, `-24..24`.
    pub tune: f64,
    /// `MACRO_COUNT` values, `0..1` — mapped by the preset's
    /// `label_cc`/`…_oncc` opcodes (`voice_shape::macro_mods`).
    pub macros: MacrosXml,
    /// Insert effects chain (pitch shift, delay, reverb, limiter) — see
    /// `EffectsSettings`'s own doc comment.
    #[serde(default)]
    pub effects: EffectsSettings,
}

fn default_pitch_shift_mix() -> f64 {
    1.0
}
fn default_delay_time_ms() -> f64 {
    250.0
}
fn default_delay_feedback() -> f64 {
    0.35
}
fn default_delay_mix() -> f64 {
    0.3
}
fn default_reverb_size() -> f64 {
    0.5
}
fn default_reverb_damping() -> f64 {
    0.5
}
fn default_reverb_mix() -> f64 {
    0.3
}
fn default_limiter_threshold_db() -> f64 {
    -1.0
}
fn default_limiter_release_ms() -> f64 {
    80.0
}

/// Bloom's own per-channel insert effects chain, applied (in this fixed
/// order: pitch shift → delay → reverb → limiter) to the sum of that
/// channel's own voices before it joins the mixer bus — `audio::mod`'s
/// `ChannelFx`. Each effect is independently on/off (`*_enabled`); when
/// off it costs nothing beyond the bypass check, same "no-op is free"
/// convention `BiquadLowpass::bypass` already uses. Every numeric field
/// still deserializes to a sensible non-zero value for a project saved
/// before this struct existed (`#[serde(default = "...")]` per field,
/// since `enabled: false` alone isn't enough — the moment a user flips a
/// never-before-touched effect on, it should land on a musically useful
/// starting point, not `0.0`).
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EffectsSettings {
    #[serde(default)]
    pub pitch_shift_enabled: bool,
    /// Semitones, `-24..24` — independent of `InstrumentSettings::tune`:
    /// this is a time-domain pitch shifter (dual overlapping grains) run
    /// as a post-voice effect, so it never changes the voice's own
    /// playback speed/duration the way `tune` does.
    #[serde(default)]
    pub pitch_shift_semitones: f64,
    /// Dry/wet, `0..1`.
    #[serde(default = "default_pitch_shift_mix")]
    pub pitch_shift_mix: f64,

    #[serde(default)]
    pub delay_enabled: bool,
    /// Milliseconds, `1..2000`.
    #[serde(default = "default_delay_time_ms")]
    pub delay_time_ms: f64,
    /// `0..0.95`.
    #[serde(default = "default_delay_feedback")]
    pub delay_feedback: f64,
    /// Dry/wet, `0..1`.
    #[serde(default = "default_delay_mix")]
    pub delay_mix: f64,

    #[serde(default)]
    pub reverb_enabled: bool,
    /// Room size, `0..1`.
    #[serde(default = "default_reverb_size")]
    pub reverb_size: f64,
    /// `0..1`.
    #[serde(default = "default_reverb_damping")]
    pub reverb_damping: f64,
    /// Dry/wet, `0..1`.
    #[serde(default = "default_reverb_mix")]
    pub reverb_mix: f64,

    #[serde(default)]
    pub limiter_enabled: bool,
    /// dB, `-24..0`.
    #[serde(default = "default_limiter_threshold_db")]
    pub limiter_threshold_db: f64,
    /// Milliseconds, `10..500`.
    #[serde(default = "default_limiter_release_ms")]
    pub limiter_release_ms: f64,
}

impl Default for EffectsSettings {
    fn default() -> Self {
        EffectsSettings {
            pitch_shift_enabled: false,
            pitch_shift_semitones: 0.0,
            pitch_shift_mix: default_pitch_shift_mix(),
            delay_enabled: false,
            delay_time_ms: default_delay_time_ms(),
            delay_feedback: default_delay_feedback(),
            delay_mix: default_delay_mix(),
            reverb_enabled: false,
            reverb_size: default_reverb_size(),
            reverb_damping: default_reverb_damping(),
            reverb_mix: default_reverb_mix(),
            limiter_enabled: false,
            limiter_threshold_db: default_limiter_threshold_db(),
            limiter_release_ms: default_limiter_release_ms(),
        }
    }
}

impl EffectsSettings {
    /// Whether this chain does anything at all — the gate `audio::mod`
    /// uses to decide whether a channel needs the (slightly more
    /// expensive) per-channel accumulation path at all, versus every
    /// other voice's direct-to-bus fast path.
    pub fn any_enabled(&self) -> bool {
        self.pitch_shift_enabled || self.delay_enabled || self.reverb_enabled || self.limiter_enabled
    }
}

impl Default for InstrumentSettings {
    /// The envelope defaults equal the audio engine's own fixed
    /// piano-roll envelope (`audio::envelope`'s `DECAY_SECS`/
    /// `SUSTAIN_LEVEL`/`RELEASE_SECS`), so enabling Bloom on a plain
    /// sample channel changes nothing until a knob moves.
    fn default() -> Self {
        InstrumentSettings {
            enabled: false,
            preset_path: String::new(),
            attack: 0.001,
            decay: 0.05,
            sustain: 0.7,
            release: 0.05,
            filter_type: FilterType::Lowpass,
            cutoff: CUTOFF_MAX,
            resonance: 0.0,
            filter_env_depth: 0.0,
            filter_env_attack: 0.001,
            filter_env_decay: 0.3,
            tune: 0.0,
            macros: MacrosXml { value: vec![0.5; MACRO_COUNT] },
            effects: EffectsSettings::default(),
        }
    }
}

impl InstrumentSettings {
    /// A macro slot's value, defaulting to `0.5` (the engine's own
    /// neutral default) for any slot a shorter/older saved list doesn't
    /// cover — so widening `MACRO_COUNT` later, or loading a save from
    /// before Bloom existed, never panics on an out-of-range index.
    pub fn macro_value(&self, slot: usize) -> f64 {
        self.macros.value.get(slot).copied().unwrap_or(0.5)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_instrument_matches_the_engines_old_fixed_envelope() {
        let d = InstrumentSettings::default();
        assert!(!d.enabled);
        assert_eq!(d.sustain, 0.7);
        assert_eq!(d.cutoff, CUTOFF_MAX);
        assert_eq!(d.macros.value.len(), MACRO_COUNT);
    }

    #[test]
    fn macro_value_falls_back_to_neutral_for_a_missing_slot() {
        let mut d = InstrumentSettings::default();
        d.macros.value.truncate(2);
        assert_eq!(d.macro_value(5), 0.5);
    }
}
