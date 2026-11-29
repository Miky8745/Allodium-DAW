//! ADSR-style envelope shaping, ported from Allodium-tauri's fixed
//! constants (`docs/audio-playback.md`'s "ADSR envelope on piano-roll
//! notes" — attack is `0` since samples already carry their own natural
//! attack; this only shapes decay/sustain/release). Per-channel/UI-exposed
//! envelope controls are stretch scope.

const DECAY_SECS: f32 = 0.05;
const SUSTAIN_LEVEL: f32 = 0.7;
const RELEASE_SECS: f32 = 0.05;
/// Not from the original — a short linear fade-in applied to every voice
/// (step one-shots included) so starting mid-waveform never clicks.
const DECLICK_SECS: f32 = 0.003;

pub enum Envelope {
    /// Step one-shot: ring out to the sample's own natural end, with just
    /// the de-click fade-in — a "length" concept doesn't apply, and
    /// cutting it short would regress drum-style hits.
    Ring { declick_frames: u64 },
    /// Piano-roll note: decay/sustain/release shaped to fit the note's
    /// own length, with an explicit cutoff — this is what makes a note
    /// actually stop when its length says to, instead of ringing to the
    /// sample's full recorded duration.
    Shaped { decay_frames: u64, sustain_frames: u64, release_frames: u64, declick_frames: u64 },
    /// A live-held note (QWERTY "typing keyboard to piano" / future MIDI
    /// input): decays to sustain and then holds there indefinitely —
    /// `release_at` starts `None` and stays that way until `release` is
    /// called (key-up), at which point it ramps to silence over
    /// `RELEASE_SECS` from whatever level it was at.
    Sustained { declick_frames: u64, decay_frames: u64, release_frames: u64, release_at: Option<u64> },
    /// Bloom's own amp envelope (`instrument::VoiceShape`'s
    /// attack/decay/sustain/release, all real seconds, unlike `Shaped`'s
    /// fixed `DECAY_SECS`/`SUSTAIN_LEVEL`/`RELEASE_SECS` and its
    /// "attack is 0, samples carry their own" assumption). The release
    /// tail is appended *after* `duration_frames`, same as
    /// `shaped_with_release` — ringing on past the note's own scheduled
    /// end rather than being squeezed inside it.
    Adsr { attack_frames: u64, decay_frames: u64, duration_frames: u64, sustain_level: f32, release_frames: u64 },
    /// Bloom's own amp envelope, but for a live-held note (QWERTY/future
    /// MIDI key-down) instead of a fixed-duration Piano-Roll one: ramps
    /// through a real attack/decay stage same as `Adsr`, then holds at
    /// `sustain_level` indefinitely rather than cutting to a release tail
    /// at some pre-known `duration_frames` — `release_at` starts `None`
    /// and stays that way until `release` (key-up) is called, same idiom
    /// as `Sustained`. Unlike `Sustained`'s fixed `SUSTAIN_LEVEL`/
    /// `DECAY_SECS`/`RELEASE_SECS`, every stage here comes from the
    /// instrument's own `VoiceShape`.
    AdsrSustained { attack_frames: u64, decay_frames: u64, sustain_level: f32, release_frames: u64, release_at: Option<u64> },
}

fn declick_frames(sample_rate: u32) -> u64 {
    (DECLICK_SECS * sample_rate as f32) as u64
}

/// `Note::release` (`0..1`) to an actual release-stage duration in
/// seconds: `0.5` is `RELEASE_SECS` (the old fixed default), linear down
/// to `0` at `release_param: 0.0` and up to 2 seconds at `release_param:
/// 1.0` — Allodium-tauri's own `releaseSeconds()`.
fn release_seconds(release_param: f64) -> f32 {
    const MAX_RELEASE_SECS: f32 = 2.0;
    let r = release_param.clamp(0.0, 1.0) as f32;
    if r <= 0.5 { (r / 0.5) * RELEASE_SECS } else { RELEASE_SECS + ((r - 0.5) / 0.5) * (MAX_RELEASE_SECS - RELEASE_SECS) }
}

impl Envelope {
    pub fn ring(sample_rate: u32) -> Self {
        Envelope::Ring { declick_frames: declick_frames(sample_rate) }
    }

    /// Decay/release stage lengths are clamped to fit inside very short
    /// notes so a 1-step note doesn't produce a negative sustain. Release
    /// always fits *inside* `duration_frames` here — this is the fixed
    /// `RELEASE_SECS` behavior from before per-note release existed;
    /// `shaped_with_release`'s own doc comment covers how a real
    /// `Note::release` value changes that.
    pub fn shaped(duration_frames: u64, sample_rate: u32) -> Self {
        let mut decay = (DECAY_SECS * sample_rate as f32) as u64;
        let mut release = (RELEASE_SECS * sample_rate as f32) as u64;
        if decay + release > duration_frames {
            let scale = duration_frames as f64 / (decay + release).max(1) as f64;
            decay = (decay as f64 * scale) as u64;
            release = (release as f64 * scale) as u64;
        }
        let sustain = duration_frames.saturating_sub(decay).saturating_sub(release);
        Envelope::Shaped {
            decay_frames: decay,
            sustain_frames: sustain,
            release_frames: release,
            declick_frames: declick_frames(sample_rate),
        }
    }

    /// Like `shaped`, but `release_param` (`Note::release`, `0..1`) picks
    /// how long the release tail actually is — and, unlike `shaped`'s own
    /// fixed `RELEASE_SECS`, that tail is appended *after*
    /// `duration_frames` rather than fit inside it, so a longer release
    /// really does ring on past the note's own scheduled end (up to ~2s
    /// at `release_param: 1.0`), matching Allodium-tauri's own per-note
    /// `release`. At exactly `0.5` (the default/sentinel — "the engine's
    /// old fixed ~50ms release") this delegates straight to `shaped`,
    /// preserving that exact pre-existing behavior rather than
    /// reinterpreting the same nominal value two different ways.
    pub fn shaped_with_release(duration_frames: u64, release_param: f64, sample_rate: u32) -> Self {
        if (release_param - 0.5).abs() < 1e-9 {
            return Self::shaped(duration_frames, sample_rate);
        }
        let decay = ((DECAY_SECS * sample_rate as f32) as u64).min(duration_frames.max(1));
        let sustain = duration_frames.saturating_sub(decay);
        let release = ((release_seconds(release_param) * sample_rate as f32) as u64).max(1);
        Envelope::Shaped { decay_frames: decay, sustain_frames: sustain, release_frames: release, declick_frames: declick_frames(sample_rate) }
    }

    /// `attack`/`decay`/`release` in seconds, `sustain` `0..1` of peak —
    /// straight from `instrument::VoiceShape`.
    pub fn adsr(duration_frames: u64, attack: f64, decay: f64, sustain: f64, release: f64, sample_rate: u32) -> Self {
        Envelope::Adsr {
            attack_frames: (attack * sample_rate as f64).max(1.0) as u64,
            decay_frames: (decay * sample_rate as f64) as u64,
            duration_frames,
            sustain_level: sustain.clamp(0.0, 1.0) as f32,
            release_frames: ((release * sample_rate as f64) as u64).max(1),
        }
    }

    /// `attack`/`decay`/`release` in seconds, `sustain` `0..1` of peak —
    /// same `instrument::VoiceShape` fields `adsr` reads, but for a note
    /// with no pre-known length (see `AdsrSustained`'s own doc comment).
    pub fn adsr_sustained(attack: f64, decay: f64, sustain: f64, release: f64, sample_rate: u32) -> Self {
        Envelope::AdsrSustained {
            attack_frames: (attack * sample_rate as f64).max(1.0) as u64,
            decay_frames: (decay * sample_rate as f64) as u64,
            sustain_level: sustain.clamp(0.0, 1.0) as f32,
            release_frames: ((release * sample_rate as f64) as u64).max(1),
            release_at: None,
        }
    }

    pub fn sustained(sample_rate: u32) -> Self {
        Envelope::Sustained {
            declick_frames: declick_frames(sample_rate),
            decay_frames: (DECAY_SECS * sample_rate as f32) as u64,
            release_frames: (RELEASE_SECS * sample_rate as f32) as u64,
            release_at: None,
        }
    }

    /// Starts the release stage of a `Sustained` envelope at `frame`
    /// (idempotent — a second call once already releasing is a no-op, so
    /// a stray duplicate key-up can't restart the fade). No-op on any
    /// other variant.
    pub fn release(&mut self, frame: u64) {
        let release_at = match self {
            Envelope::Sustained { release_at, .. } => release_at,
            Envelope::AdsrSustained { release_at, .. } => release_at,
            _ => return,
        };
        if release_at.is_none() {
            *release_at = Some(frame);
        }
    }

    fn decay_shape(frame: u64, decay_frames: u64) -> f32 {
        if frame < decay_frames {
            let t = frame as f32 / decay_frames.max(1) as f32;
            1.0 - t * (1.0 - SUSTAIN_LEVEL)
        } else {
            SUSTAIN_LEVEL
        }
    }

    /// `AdsrSustained`'s own attack/decay ramp — same shape `Adsr`'s
    /// `level_at` closure computes, pulled out here since `release` also
    /// needs the level a note was at whenever key-up happened, possibly
    /// mid-attack or mid-decay for a very short tap.
    fn attack_decay_shape(frame: u64, attack_frames: u64, decay_frames: u64, sustain_level: f32) -> f32 {
        if frame < attack_frames {
            frame as f32 / attack_frames.max(1) as f32
        } else if frame < attack_frames + decay_frames {
            let t = (frame - attack_frames) as f32 / decay_frames.max(1) as f32;
            1.0 + (sustain_level - 1.0) * t
        } else {
            sustain_level
        }
    }

    /// `None` once the voice should be cut (`Shaped` once its release
    /// ends; `Sustained` once *its* release — started by `release` —
    /// ends; `Ring` never does).
    pub fn gain_at(&self, frame: u64) -> Option<f32> {
        match *self {
            Envelope::Ring { declick_frames } => Some(declick(frame, declick_frames)),
            Envelope::Shaped { decay_frames, sustain_frames, release_frames, declick_frames } => {
                let shape = if frame < decay_frames {
                    let t = frame as f32 / decay_frames.max(1) as f32;
                    1.0 - t * (1.0 - SUSTAIN_LEVEL)
                } else if frame < decay_frames + sustain_frames {
                    SUSTAIN_LEVEL
                } else if frame < decay_frames + sustain_frames + release_frames {
                    let into_release = frame - decay_frames - sustain_frames;
                    let t = into_release as f32 / release_frames.max(1) as f32;
                    SUSTAIN_LEVEL * (1.0 - t)
                } else {
                    return None;
                };
                Some(declick(frame, declick_frames) * shape)
            }
            Envelope::Sustained { decay_frames, release_frames, declick_frames, release_at } => {
                let shape = match release_at {
                    None => Self::decay_shape(frame, decay_frames),
                    Some(r) if frame < r => Self::decay_shape(frame, decay_frames),
                    Some(r) => {
                        let level_at_release = Self::decay_shape(r, decay_frames);
                        let into_release = frame - r;
                        if into_release >= release_frames {
                            return None;
                        }
                        let t = into_release as f32 / release_frames.max(1) as f32;
                        level_at_release * (1.0 - t)
                    }
                };
                Some(declick(frame, declick_frames) * shape)
            }
            Envelope::Adsr { attack_frames, decay_frames, duration_frames, sustain_level, release_frames } => {
                let level_at = |x: u64| -> f32 {
                    if x < attack_frames {
                        x as f32 / attack_frames.max(1) as f32
                    } else if x < attack_frames + decay_frames {
                        let t = (x - attack_frames) as f32 / decay_frames.max(1) as f32;
                        1.0 + (sustain_level - 1.0) * t
                    } else {
                        sustain_level
                    }
                };
                if frame < duration_frames {
                    Some(level_at(frame))
                } else {
                    let into_release = frame - duration_frames;
                    if into_release >= release_frames {
                        return None;
                    }
                    let level_at_release_start = level_at(duration_frames);
                    let t = into_release as f32 / release_frames.max(1) as f32;
                    Some(level_at_release_start * (1.0 - t))
                }
            }
            Envelope::AdsrSustained { attack_frames, decay_frames, sustain_level, release_frames, release_at } => {
                let shape = match release_at {
                    None => Self::attack_decay_shape(frame, attack_frames, decay_frames, sustain_level),
                    Some(r) if frame < r => Self::attack_decay_shape(frame, attack_frames, decay_frames, sustain_level),
                    Some(r) => {
                        let level_at_release = Self::attack_decay_shape(r, attack_frames, decay_frames, sustain_level);
                        let into_release = frame - r;
                        if into_release >= release_frames {
                            return None;
                        }
                        let t = into_release as f32 / release_frames.max(1) as f32;
                        level_at_release * (1.0 - t)
                    }
                };
                Some(shape)
            }
        }
    }
}

fn declick(frame: u64, declick_frames: u64) -> f32 {
    if frame < declick_frames { frame as f32 / declick_frames.max(1) as f32 } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_envelope_never_cuts_off() {
        let env = Envelope::ring(48000);
        assert!(env.gain_at(0).is_some());
        assert!(env.gain_at(1_000_000).is_some());
    }

    #[test]
    fn shaped_envelope_cuts_off_at_its_duration() {
        let env = Envelope::shaped(4800, 48000); // 0.1s
        assert!(env.gain_at(4799).is_some());
        assert!(env.gain_at(4800).is_none());
    }

    #[test]
    fn very_short_note_still_has_a_valid_envelope() {
        // Shorter than decay+release (0.1s) combined.
        let env = Envelope::shaped(10, 48000);
        assert!(env.gain_at(0).is_some());
        assert!(env.gain_at(9).is_some());
        assert!(env.gain_at(10).is_none());
    }

    #[test]
    fn adsr_envelope_ramps_up_through_a_real_attack_stage() {
        let env = Envelope::adsr(48000, 0.1, 0.05, 0.6, 0.05, 48000); // 100ms attack
        let early = env.gain_at(1000).unwrap();
        let later = env.gain_at(4000).unwrap();
        assert!(early < later, "gain should still be climbing partway through the attack stage");
        assert!(early > 0.0);
    }

    #[test]
    fn adsr_envelope_rings_past_duration_for_its_release_tail_then_ends() {
        let env = Envelope::adsr(1000, 0.001, 0.001, 0.7, 0.1, 48000); // 0.1s release, appended after duration
        assert!(env.gain_at(999).is_some());
        assert!(env.gain_at(1000).is_some(), "release tail starts right at duration, not before");
        assert!(env.gain_at(1000 + (0.1 * 48000.0) as u64 - 1).is_some());
        assert!(env.gain_at(1000 + (0.1 * 48000.0) as u64).is_none());
    }

    #[test]
    fn sustained_envelope_holds_until_released() {
        let env = Envelope::sustained(48000);
        assert!(env.gain_at(0).is_some());
        assert!(env.gain_at(1_000_000).is_some()); // still held, way past decay
    }

    #[test]
    fn sustained_envelope_cuts_off_after_release() {
        let mut env = Envelope::sustained(48000);
        env.release(1000);
        assert!(env.gain_at(999).is_some()); // not released yet at this frame
        assert!(env.gain_at(1000).is_some()); // release just started
        assert!(env.gain_at(1000 + (RELEASE_SECS * 48000.0) as u64).is_none());
    }

    #[test]
    fn adsr_sustained_holds_at_sustain_until_released() {
        let env = Envelope::adsr_sustained(0.01, 0.01, 0.6, 0.05, 48000);
        assert!(env.gain_at(0).is_some());
        assert!(env.gain_at(1_000_000).is_some()); // held past attack+decay, way past
    }

    #[test]
    fn adsr_sustained_releases_from_whatever_level_it_was_at() {
        let mut env = Envelope::adsr_sustained(0.1, 0.05, 0.6, 0.05, 48000); // long attack
        env.release(100); // key-up mid-attack, long before sustain is reached
        let release_frames = (0.05 * 48000.0) as u64;
        assert!(env.gain_at(99).is_some());
        assert!(env.gain_at(100 + release_frames - 1).is_some());
        assert!(env.gain_at(100 + release_frames).is_none());
    }

    #[test]
    fn a_second_release_call_does_not_restart_the_fade() {
        let mut env = Envelope::sustained(48000);
        env.release(1000);
        env.release(5000); // should be ignored — already releasing from 1000
        let cutoff = 1000 + (RELEASE_SECS * 48000.0) as u64;
        assert!(env.gain_at(cutoff).is_none());
    }
}
