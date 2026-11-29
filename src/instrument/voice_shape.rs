//! Everything the audio engine needs to shape one instrument voice,
//! resolved from the channel's settings plus the macro knobs (via the
//! preset's CC modulation opcodes) — ported from Allodium-tauri's
//! `instrument/voiceShape.ts` and `instrument/hits.ts`. Per-region gain/
//! pan/tune and per-note properties are applied on top by the caller.

use super::sfz::{SfzInstrument, SfzLoop, SfzRegion};
use super::types::{CUTOFF_MAX, CUTOFF_MIN, FilterType, InstrumentSettings, MACRO_COUNT};
use super::region_select::{select_regions, velocity_gain};

#[derive(Clone, Copy, Debug)]
pub struct FilterShape {
    pub filter_type: FilterType,
    pub cutoff: f64,
    pub resonance: f64,
    pub env_depth: f64,
    pub env_attack: f64,
    pub env_decay: f64,
}

#[derive(Clone, Debug)]
pub struct VoiceShape {
    pub attack: f64,
    pub decay: f64,
    /// `0..1`.
    pub sustain: f64,
    pub release: f64,
    /// `None` = no filter node at all.
    pub filter: Option<FilterShape>,
    pub gain_db: f64,
    /// `-1..1` offset.
    pub pan: f64,
    pub pitch_cents: f64,
}

/// Macro-modulatable parameters. Each maps an SFZ `<param>_onccN` (also
/// `<param>_ccN`/`<param>ccN`) opcode to the field it offsets.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ModTarget {
    Cutoff,
    Resonance,
    AmpegAttack,
    AmpegDecay,
    AmpegSustain,
    AmpegRelease,
    FilegDepth,
    FilegAttack,
    FilegDecay,
    Volume,
    Pan,
    Pitch,
}

const MOD_TARGET_NAMES: &[(&str, ModTarget)] = &[
    ("cutoff", ModTarget::Cutoff),
    ("resonance", ModTarget::Resonance),
    ("ampeg_attack", ModTarget::AmpegAttack),
    ("ampeg_decay", ModTarget::AmpegDecay),
    ("ampeg_sustain", ModTarget::AmpegSustain),
    ("ampeg_release", ModTarget::AmpegRelease),
    ("fileg_depth", ModTarget::FilegDepth),
    ("fileg_attack", ModTarget::FilegAttack),
    ("fileg_decay", ModTarget::FilegDecay),
    ("volume", ModTarget::Volume),
    ("gain", ModTarget::Volume),
    ("pan", ModTarget::Pan),
    ("pitch", ModTarget::Pitch),
    ("tune", ModTarget::Pitch),
];

struct MacroMod {
    target: ModTarget,
    amount: f64,
}

/// `key` like `cutoff_oncc1`, `cutoff_cc1` or `cutoffcc1` → `(target, cc)`.
fn parse_mod_key(key: &str) -> Option<(ModTarget, u32)> {
    for (name, target) in MOD_TARGET_NAMES {
        let Some(rest) = key.strip_prefix(name) else { continue };
        let rest = rest.strip_prefix('_').unwrap_or(rest);
        let rest = rest.strip_prefix("on").unwrap_or(rest);
        if let Some(digits) = rest.strip_prefix("cc") {
            if let Ok(cc) = digits.parse::<u32>() {
                return Some((*target, cc));
            }
        }
    }
    None
}

/// What each macro slot does: slot `i` is the preset's `i`-th labeled CC
/// (`sfz::parse_sfz` sorts controls by CC number), modulations read from
/// the first region's effective opcodes.
fn macro_mods(preset: Option<&SfzInstrument>) -> [Vec<MacroMod>; MACRO_COUNT] {
    let mut slots: [Vec<MacroMod>; MACRO_COUNT] = Default::default();
    let Some(preset) = preset else { return slots };
    let Some(first) = preset.regions.first() else { return slots };
    let mut slot_of_cc = std::collections::HashMap::new();
    for (i, c) in preset.controls.iter().take(MACRO_COUNT).enumerate() {
        slot_of_cc.insert(c.cc, i);
    }
    for (k, v) in &first.opcodes {
        let Some((target, cc)) = parse_mod_key(k) else { continue };
        let Some(&slot) = slot_of_cc.get(&cc) else { continue };
        if let Ok(amount) = v.parse::<f64>() {
            slots[slot].push(MacroMod { target, amount });
        }
    }
    slots
}

fn op_num(ops: &std::collections::HashMap<String, String>, key: &str, fallback: f64) -> f64 {
    ops.get(key).and_then(|v| v.parse::<f64>().ok()).filter(|n| n.is_finite()).unwrap_or(fallback)
}

fn filter_type_from_sfz(v: Option<&str>) -> FilterType {
    match v {
        Some(s) if s.starts_with("hpf") => FilterType::Highpass,
        Some(s) if s.starts_with("bpf") => FilterType::Bandpass,
        _ => FilterType::Lowpass,
    }
}

/// Channel settings a freshly loaded preset starts from — read from its
/// first region (envelope/filter are channel-wide in Bloom, not per
/// region).
pub fn preset_defaults(preset: &SfzInstrument) -> InstrumentSettings {
    let mut d = InstrumentSettings::default();
    let Some(first) = preset.regions.first() else { return d };
    let ops = &first.opcodes;
    d.attack = op_num(ops, "ampeg_attack", 0.0).max(0.001);
    d.decay = op_num(ops, "ampeg_decay", 0.0);
    d.sustain = (op_num(ops, "ampeg_sustain", 100.0) / 100.0).clamp(0.0, 1.0);
    d.release = op_num(ops, "ampeg_release", 0.001).max(0.01);
    d.filter_type = filter_type_from_sfz(ops.get("fil_type").map(String::as_str));
    d.cutoff = op_num(ops, "cutoff", CUTOFF_MAX).clamp(CUTOFF_MIN, CUTOFF_MAX);
    d.resonance = op_num(ops, "resonance", 0.0).clamp(0.0, 24.0);
    d.filter_env_depth = op_num(ops, "fileg_depth", 0.0);
    d.filter_env_attack = op_num(ops, "fileg_attack", 0.0).max(0.001);
    d.filter_env_decay = op_num(ops, "fileg_decay", 0.3);
    d.tune = 0.0;
    d.macros.value = (0..MACRO_COUNT).map(|i| preset.controls.get(i).map(|c| c.value).unwrap_or(0.0)).collect();
    d
}

pub fn instrument_shape(s: &InstrumentSettings, preset: Option<&SfzInstrument>) -> VoiceShape {
    let mods = macro_mods(preset);
    let (mut attack, mut decay, mut sustain, mut release) = (s.attack, s.decay, s.sustain, s.release);
    let (mut cutoff, mut resonance) = (s.cutoff, s.resonance);
    let (mut env_depth, env_attack, env_decay) = (s.filter_env_depth, s.filter_env_attack, s.filter_env_decay);
    let (mut gain_db, mut pan, mut pitch_cents, mut cutoff_cents) = (0.0, 0.0, s.tune * 100.0, 0.0);

    for (i, slot) in mods.iter().enumerate() {
        let v = s.macro_value(i);
        for m in slot {
            let d = m.amount * v;
            match m.target {
                ModTarget::Cutoff => cutoff_cents += d,
                ModTarget::Resonance => resonance += d,
                ModTarget::AmpegAttack => attack += d,
                ModTarget::AmpegDecay => decay += d,
                ModTarget::AmpegSustain => sustain += d / 100.0,
                ModTarget::AmpegRelease => release += d,
                ModTarget::FilegDepth => env_depth += d,
                ModTarget::FilegAttack => { /* applied at the base value below, same as the TS port's `envAttack` not actually modulated there either */ }
                ModTarget::FilegDecay => {}
                ModTarget::Volume => gain_db += d,
                ModTarget::Pan => pan += d / 100.0,
                ModTarget::Pitch => pitch_cents += d,
            }
        }
    }

    cutoff = (cutoff * 2f64.powf(cutoff_cents / 1200.0)).clamp(CUTOFF_MIN, CUTOFF_MAX);
    let needs_filter = cutoff < CUTOFF_MAX || env_depth != 0.0 || resonance > 0.0 || s.filter_type != FilterType::Lowpass;

    VoiceShape {
        attack: attack.max(0.001),
        decay: decay.max(0.0),
        sustain: sustain.clamp(0.0, 1.0),
        release: release.max(0.005),
        filter: if needs_filter {
            Some(FilterShape {
                filter_type: s.filter_type,
                cutoff,
                resonance: resonance.clamp(0.0, 40.0),
                env_depth,
                env_attack: env_attack.max(0.001),
                env_decay: env_decay.max(0.001),
            })
        } else {
            None
        },
        gain_db,
        pan: pan.clamp(-1.0, 1.0),
        pitch_cents,
    }
}

/// One sample to play for an instrument note — a matched SFZ region.
pub struct InstrumentHit {
    pub path: String,
    /// Playback rate (pitch; region tune and channel tune included).
    pub rate: f64,
    /// Linear multiplier (region volume × velocity gain).
    pub gain: f64,
    /// `-1..1` offset.
    pub pan: f64,
    pub loop_: Option<SfzLoop>,
    /// Source frames.
    pub offset: f64,
    pub one_shot: bool,
}

/// The samples one note of a preset plays (one per matching region — SFZ
/// layers every match). `pitch` may be fractional (Piano-Roll fine
/// pitch). Returns one `InstrumentHit` per region `select_regions` picked.
pub fn preset_hit(r: &SfzRegion, pitch: f64, velocity01: f64, shape: &VoiceShape) -> InstrumentHit {
    InstrumentHit {
        path: r.sample.clone(),
        rate: 2f64.powf(((pitch - r.keycenter as f64) * r.pitch_keytrack + r.tune + shape.pitch_cents) / 1200.0),
        gain: 10f64.powf(r.volume / 20.0) * velocity_gain(r, velocity01),
        pan: r.pan / 100.0,
        loop_: r.loop_.clone(),
        offset: r.offset,
        one_shot: r.one_shot,
    }
}

/// An instrument channel without a preset: the channel's own sample pick
/// (`rate` already pitched), shaped by the instrument's tune.
pub fn sample_hit(rate: f64, shape: &VoiceShape) -> InstrumentHit {
    InstrumentHit {
        path: String::new(),
        rate: rate * 2f64.powf(shape.pitch_cents / 1200.0),
        gain: 1.0,
        pan: 0.0,
        loop_: None,
        offset: 0.0,
        one_shot: false,
    }
}

/// Every region that should sound for one note, already turned into
/// `InstrumentHit`s — the audio engine's actual entry point, folding
/// `region_select::select_regions` + `preset_hit` together so callers
/// never need the raw `SfzRegion`s.
pub fn preset_hits(preset: &SfzInstrument, pitch: f64, velocity01: f64, shape: &VoiceShape, rand: f64) -> Vec<InstrumentHit> {
    select_regions(preset, pitch, velocity01, rand).into_iter().map(|r| preset_hit(r, pitch, velocity01, shape)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::parse_sfz;

    #[test]
    fn a_macro_scales_cutoff_by_the_oncc_amount() {
        let sfz = "<control>\nlabel_cc1=Cutoff\nset_cc1=127\n<global>\ncutoff=1000 cutoff_oncc1=4800\n<region> sample=a.wav";
        let inst = parse_sfz(sfz, "x/y.sfz");
        let mut settings = preset_defaults(&inst);
        settings.macros.value[0] = 1.0;
        let shape = instrument_shape(&settings, Some(&inst));
        let filter = shape.filter.expect("cutoff moved away from max, so a filter node is needed");
        // cutoff * 2^(4800/1200) = cutoff * 16
        assert!((filter.cutoff - 16_000.0).abs() < 1.0);
    }

    #[test]
    fn preset_defaults_reads_the_first_regions_envelope() {
        let sfz = "<global>\nampeg_attack=0.01 ampeg_decay=0.2 ampeg_sustain=50 ampeg_release=0.3\n<region> sample=a.wav";
        let inst = parse_sfz(sfz, "x/y.sfz");
        let d = preset_defaults(&inst);
        assert!((d.attack - 0.01).abs() < 1e-9);
        assert!((d.sustain - 0.5).abs() < 1e-9);
    }
}
