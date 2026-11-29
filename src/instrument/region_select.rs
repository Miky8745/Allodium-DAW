//! Which of a preset's regions sound for one note. Ported from
//! Allodium-tauri's `instrument/regionSelect.ts`, with one deliberate
//! trim: that version keeps persistent round-robin counters
//! (`seq_length`/`seq_position`) and an active-keyswitch map across
//! notes, scoped per channel. This audio engine's real-time callback has
//! nowhere cheap to stash that kind of per-channel, note-to-note state
//! without a lock the callback can't afford to take, so round-robin here
//! always resolves to each group's first `seq_position`, and a keyswitch
//! region always uses the preset's own `sw_default` rather than
//! whichever switch key was pressed most recently. Noted as a real gap,
//! not a silent one — see `docs/stage-11-plugin-system.md`. Velocity
//! layering, velocity ranges, crossfades and `lorand`/`hirand` (the parts
//! that don't need note-to-note memory) are ported faithfully.

use super::sfz::{SfzInstrument, SfzRegion};

fn to_vel127(v01: f64) -> f64 {
    (v01 * 127.0).round().clamp(1.0, 127.0)
}

/// A tiny xorshift64 PRNG, advanced in place — stands in for `Math.random()`
/// (`lorand`/`hirand` random-layer selection, drawn once per note) without
/// pulling in a `rand` dependency for one opcode pair that most presets
/// never even set. Not cryptographic, just needs to look unpredictable
/// enough across notes; the audio engine keeps one `u64` seed alive for
/// its whole session (same "plain mutable local the callback closure
/// owns" convention `audio::mod`'s own `last_triggered_step` already
/// uses).
pub fn xorshift_rand01(state: &mut u64) -> f64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    (x >> 11) as f64 / (1u64 << 53) as f64
}

/// Every region that should sound for one note: all regions whose key and
/// velocity ranges match (SFZ layers them), filtered by the preset's
/// static keyswitch default and `lorand`/`hirand` (`rand` is drawn once
/// per note, like the original). A note inside the keyswitch range itself
/// plays nothing (it only exists to switch articulation).
pub fn select_regions(inst: &SfzInstrument, pitch: f64, velocity01: f64, rand: f64) -> Vec<&SfzRegion> {
    let vel = to_vel127(velocity01);
    let key = pitch.round() as i32;
    if let Some(ks) = &inst.keyswitches {
        if key >= ks.lo && key <= ks.hi {
            return Vec::new();
        }
    }
    let sw = inst.keyswitches.as_ref().map(|ks| ks.initial);
    inst.regions
        .iter()
        .filter(|r| {
            key >= r.lokey
                && key <= r.hikey
                && vel >= r.lovel
                && vel <= r.hivel
                && rand >= r.lorand
                && rand < r.hirand
                && (r.sw_last.is_none() || r.sw_last == sw)
                && velocity_gain(r, velocity01) > 0.0
        })
        .collect()
}

/// Velocity crossfade + `amp_veltrack`, as a multiplier on top of the
/// engine's own `volume × velocity` (so it divides that velocity back out
/// where the region tracks velocity less than fully).
pub fn velocity_gain(r: &SfzRegion, velocity01: f64) -> f64 {
    let vel = to_vel127(velocity01);
    let mut g = 1.0;
    if let Some((lo, hi)) = r.xfin {
        if hi > lo {
            g *= if vel <= lo { 0.0 } else if vel >= hi { 1.0 } else { ((vel - lo) / (hi - lo)).sqrt() };
        }
    }
    if let Some((lo, hi)) = r.xfout {
        if hi > lo {
            g *= if vel >= hi { 0.0 } else if vel <= lo { 1.0 } else { ((hi - vel) / (hi - lo)).sqrt() };
        }
    }
    if r.amp_veltrack < 1.0 {
        let v = velocity01.max(1.0 / 127.0);
        g *= (1.0 - r.amp_veltrack + r.amp_veltrack * v) / v;
    }
    g
}

/// Every sample a preset can play — for preloading.
pub fn presets_samples(inst: &SfzInstrument) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in &inst.regions {
        if !out.contains(&r.sample) {
            out.push(r.sample.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::parse_sfz;

    #[test]
    fn layers_every_matching_region_for_one_note() {
        let sfz = "<region> sample=a.wav lokey=0 hikey=127\n<region> sample=b.wav lokey=0 hikey=127";
        let inst = parse_sfz(sfz, "x/y.sfz");
        let hits = select_regions(&inst, 60.0, 1.0, 0.5);
        assert_eq!(hits.len(), 2);
    }

    #[test]
    fn a_keyswitch_note_plays_nothing_itself() {
        let sfz = "<region> sample=a.wav lokey=0 hikey=127 sw_lokey=0 sw_hikey=1 sw_last=0";
        let inst = parse_sfz(sfz, "x/y.sfz");
        // key 0 is inside the sw_lokey..sw_hikey range itself.
        assert!(select_regions(&inst, 0.0, 1.0, 0.5).is_empty());
    }

    #[test]
    fn velocity_crossfade_mutes_below_the_fade_in_floor() {
        let sfz = "<region> sample=a.wav xfin_lovel=100 xfin_hivel=127";
        let inst = parse_sfz(sfz, "x/y.sfz");
        let r = &inst.regions[0];
        assert_eq!(velocity_gain(r, 1.0 / 127.0), 0.0);
    }
}
