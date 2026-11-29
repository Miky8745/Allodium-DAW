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
