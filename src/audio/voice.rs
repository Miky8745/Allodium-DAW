//! A currently-sounding one-shot (`Voice`) and the note-triggering
//! functions that build one from a scheduled step, a Bloom instrument
//! note, or a live-held (QWERTY/MIDI) key — the engine's actual sound
//! generation, as opposed to `audio::snapshot`'s UI-thread data prep or
//! `audio::engine`'s device I/O and scheduling.

use std::sync::Arc;

use crate::instrument::{self, EffectsSettings, SfzLoop};
use crate::project::Note;

use super::envelope::Envelope;
use super::filter::{Biquad, BiquadKind, FilterEnv, cents_to_rate_multiplier, mod_x_to_cutoff_hz, mod_y_to_q};
use super::pitch::{pitch_to_playback_rate, step_duration_secs};
use super::sample::SampleBuffer;
use super::snapshot::{ChannelVoiceData, InstrumentVoiceData, MixerBusVoiceData};

/// A note-to-note pitch glide in progress on a voice — `Note::slide`'s
/// own doc comment covers when one of these gets started.
struct Slide {
    start_rate: f64,
    target_rate: f64,
    start_frame: u64,
    duration_frames: u64,
}

/// A currently-sounding one-shot: a sample, an envelope, and a playback
/// position advancing at `playback_rate` (pitch shift combined with any
/// sample-rate/device-rate mismatch) frames per output frame.
pub(super) struct Voice {
    sample: Arc<SampleBuffer>,
    pos: f64,
    playback_rate: f64,
    /// The output device's own sample rate — needed by `filter_env`'s
    /// periodic coefficient recompute; everything else already bakes
    /// this into `playback_rate` at construction instead.
    out_sample_rate: u32,
    volume: f32,
    /// `0.0` = full left, `0.5` = center, `1.0` = full right (matches the
    /// project model's own pan convention, default `0.5`).
    pan: f32,
    pub(super) envelope: Envelope,
    pub(super) frames_played: u64,
    /// `0` = Master. Resolved to an accumulator slot each sample via
    /// `bus_index` rather than stored as an index, so a bus that's
    /// removed mid-note just falls back to Master instead of panicking
    /// on a stale index.
    pub(super) bus: u32,
    /// `Some(pitch)` for a QWERTY-"typing keyboard to piano" (or future
    /// MIDI) live-held note — how `EngineMessage::LiveNoteOff` finds the
    /// voice to release. `None` for every other kind of voice (step/
    /// piano-roll-scheduled, preview, metronome click).
    pub(super) live_pitch: Option<i32>,
    filter: Biquad,
    /// `Some` when this voice's filter has a time-varying cutoff
    /// (`instrument::FilterShape`'s `env_depth != 0`) — ticked once per
    /// frame in `render`, recomputing `filter`'s coefficients every
    /// `FILTER_ENV_RECOMPUTE_EVERY` frames. `None` for a static-cutoff
    /// filter (or no filter at all), which costs nothing extra per frame.
    filter_env: Option<FilterEnv>,
    /// `Some` when this voice's channel has Bloom's own insert-effects
    /// chain switched on (`instrument::EffectsSettings::any_enabled`) —
    /// routes this voice's render output into `audio::mod`'s per-channel
    /// `ChannelFx` accumulator instead of straight to its bus. `None`
    /// (every non-Bloom voice, and any Bloom voice with every effect off)
    /// takes the direct-to-bus fast path unchanged.
    pub(super) effects: Option<Arc<EffectsSettings>>,
    /// Which `ChannelVoiceData` (by `Channel::id`) and `Note::color` this
    /// voice came from — `0`/`0` (never a real match, channel ids start
    /// at 1 and `0` is the default/no-color sentinel colliding with any
    /// other default-colored note, which is fine: it's the same bucket a
    /// slide note with no explicit color would target too) for any voice
    /// not triggered through `trigger_channel_step`. Lets a slide note
    /// find exactly the voices it should bend, without needing a voice's
    /// own back-reference to the project model.
    pub(super) channel_id: u32,
    note_color: u32,
    slide: Option<Slide>,
    /// `Some((start, end))` (source frames): once playback position
    /// reaches `end`, wrap back to `start` instead of ending the voice —
    /// how a voice outlives its own sample data. `None` means "play
    /// through once and stop at the sample's natural end" (step/drum
    /// one-shots via `Envelope::ring`, and an SFZ region explicitly
    /// marked `one_shot` with no loop points — both cases where ringing
    /// out short is the intended, documented behavior, not a bug).
    /// Every other voice (a Piano-Roll/step note shaped to an envelope
    /// duration, a live-held note, an SFZ sustain region) gets a loop
    /// range — `(0, sample.frame_count())` when nothing more specific is
    /// known — so a note longer than its underlying sample's recorded
    /// length keeps sounding for its envelope's whole duration instead of
    /// silently running out of frames partway through. See
    /// `docs/stage-11-plugin-system.md`'s "signal duration vs. envelope
    /// duration" note for why this was a real bug, not a hypothetical one.
    loop_range: Option<(u64, u64)>,
}

impl Voice {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        sample: Arc<SampleBuffer>,
        pitch_rate: f64,
        volume: f32,
        pan: f32,
        envelope: Envelope,
        out_sample_rate: u32,
        bus: u32,
        channel_id: u32,
        note_color: u32,
        filter: Biquad,
        loop_range: Option<(u64, u64)>,
        filter_env: Option<FilterEnv>,
        effects: Option<Arc<EffectsSettings>>,
    ) -> Self {
        let rate_correction = sample.sample_rate as f64 / out_sample_rate as f64;
        Voice {
            sample,
            pos: 0.0,
            playback_rate: pitch_rate * rate_correction,
            out_sample_rate,
            volume,
            pan,
            envelope,
            frames_played: 0,
            bus,
            live_pitch: None,
            filter,
            filter_env,
            effects,
            channel_id,
            note_color,
            slide: None,
            loop_range,
        }
    }

    /// Every voice that isn't a Piano-Roll/step note triggered through
    /// `trigger_channel_step` (preview, metronome clicks, song-mode
    /// clips): none of those can ever be a slide target and none carry a
    /// note's own filter settings, so this just fills those in with their
    /// neutral values instead of making every one of those call sites
    /// spell them out.
    pub(super) fn new_plain(sample: Arc<SampleBuffer>, pitch_rate: f64, volume: f32, pan: f32, envelope: Envelope, out_sample_rate: u32, bus: u32) -> Self {
        Self::new(sample, pitch_rate, volume, pan, envelope, out_sample_rate, bus, 0, 0, Biquad::bypass(), None, None, None)
    }

    /// A live-held note (QWERTY keyboard-to-piano key-down): sustains at
    /// `Envelope::sustained` until `EngineMessage::LiveNoteOff` calls
    /// `release` on it, rather than cutting off at a fixed duration.
    /// Always routed to Master (`bus: 0`) — same simplification `preview`
    /// already makes, since there's no per-channel routing concept to
    /// thread through this message yet.
    pub(super) fn new_live(sample: Arc<SampleBuffer>, pitch: i32, volume: f32, pan: f32, out_sample_rate: u32) -> Self {
        let rate_correction = sample.sample_rate as f64 / out_sample_rate as f64;
        let playback_rate = pitch_to_playback_rate(pitch) * rate_correction;
        // Held indefinitely until key-up, so it must loop rather than go
        // silent the moment the sample's own recorded length runs out.
        let loop_range = Some((0, sample.frame_count()));
        Voice {
            sample,
            pos: 0.0,
            playback_rate,
            out_sample_rate,
            volume,
            pan,
            envelope: Envelope::sustained(out_sample_rate),
            frames_played: 0,
            bus: 0,
            live_pitch: Some(pitch),
            filter: Biquad::bypass(),
            filter_env: None,
            effects: None,
            channel_id: 0,
            note_color: 0,
            slide: None,
            loop_range,
        }
    }

    /// Starts (or re-targets, mid-glide) a pitch slide to `target_rate`
    /// over `duration_frames` — `Note::slide`'s own doc comment. Reads
    /// `self.playback_rate` as the glide's starting point, which is
    /// itself still being updated by any slide already in progress, so a
    /// slide arriving mid-glide naturally continues from wherever that
    /// one had gotten to rather than jumping back to the voice's
    /// original pitch first.
    fn begin_slide(&mut self, target_rate: f64, duration_frames: u64) {
        self.slide = Some(Slide { start_rate: self.playback_rate, target_rate, start_frame: self.frames_played, duration_frames });
    }

    /// Renders one output frame into `mix_l`/`mix_r`, advances position,
    /// and reports whether the voice is still alive.
    pub(super) fn render(&mut self, mix_l: &mut f32, mix_r: &mut f32) -> bool {
        let Some(env_gain) = self.envelope.gain_at(self.frames_played) else { return false };
        if let Some(slide) = &self.slide {
            let into = self.frames_played.saturating_sub(slide.start_frame);
            if into >= slide.duration_frames {
                self.playback_rate = slide.target_rate;
                self.slide = None;
            } else {
                let t = into as f64 / slide.duration_frames.max(1) as f64;
                self.playback_rate = slide.start_rate + (slide.target_rate - slide.start_rate) * t;
            }
        }
        let total_frames = self.sample.frame_count();
        if total_frames == 0 {
            return false;
        }
        match self.loop_range {
            Some((start, end)) => {
                // Clamped/defensive: a malformed or out-of-range SFZ loop
                // point (or a sample that got shorter than a stored
                // `(0, old_len)` range somehow) still loops something
                // sane rather than panicking or stalling.
                let end = end.clamp(start + 1, total_frames);
                if self.pos >= end as f64 {
                    let loop_len = (end - start) as f64;
                    self.pos = start as f64 + (self.pos - start as f64) % loop_len;
                }
            }
            None if self.pos >= total_frames as f64 => return false,
            None => {}
        }
        let idx = self.pos.floor() as u64;
        let frac = self.pos.fract() as f32;
        let s0 = self.read_mono(idx);
        let next_idx = idx + 1;
        let s1 = if next_idx < total_frames {
            match self.loop_range {
                // At the loop's own end (not just the sample's), the next
                // frame to interpolate towards is the loop's start, not
                // whatever raw sample data happens to sit right after it
                // — avoids a tiny click at every loop wrap.
                Some((start, end)) if next_idx >= end.min(total_frames) => self.read_mono(start),
                _ => self.read_mono(next_idx),
            }
        } else {
            s0
        };
        if let Some(env) = &mut self.filter_env {
            env.tick(self.frames_played, &mut self.filter, self.out_sample_rate);
        }
        let sample_val = self.filter.process(s0 + (s1 - s0) * frac);

        let gain = env_gain * self.volume;
        // Equal-power pan, matching the project model's 0..1 pan range.
        let angle = self.pan.clamp(0.0, 1.0) * std::f32::consts::FRAC_PI_2;
        *mix_l += sample_val * gain * angle.cos();
        *mix_r += sample_val * gain * angle.sin();

        self.pos += self.playback_rate;
        self.frames_played += 1;
        true
    }

    fn read_mono(&self, idx: u64) -> f32 {
        let ch = self.sample.channels.max(1) as u64;
        let base = (idx * ch) as usize;
        if self.sample.channels <= 1 {
            self.sample.data[base]
        } else {
            (self.sample.data[base] + self.sample.data[base + 1]) * 0.5
        }
    }
}

/// Shared by pattern mode and song mode: checks one channel's note content
/// against a single step index and schedules any voice it triggers. `step`
/// is pattern-relative in pattern mode, placement-local in song mode — the
/// caller picks which. The step sequencer and the Piano Roll are the same
/// backend (a step is a `Note { pitch: project::STEP_PITCH, length: 1.0,
/// .. }`), so there's only this one scheduling path now — no separate
/// boolean-step branch. No per-channel step-tiling here (stepping past a
/// channel's own note content in song mode for a longer placement just
/// plays silence) — that's the original's "per-channel independent
/// looping", still deferred per `02-feature-scope.md` in both modes, not a
/// new gap this stage introduces.
///
/// A `note.slide` note never starts a voice of its own — instead it bends
/// every still-ringing voice from this same channel and note color
/// (`Voice::begin_slide`), per `Note::slide`'s own doc comment.
pub(super) fn trigger_channel_step(ch: &ChannelVoiceData, step: i64, bpm: f64, out_sample_rate: u32, voices: &mut Vec<Voice>, rand_state: &mut u64) {
    if ch.muted || step < 0 {
        return;
    }
    for note in &ch.notes {
        if note.start.round() as i64 != step {
            continue;
        }
        let rate = pitch_to_playback_rate(note.pitch) * cents_to_rate_multiplier(note.fine_pitch);
        let duration_secs = note.length * step_duration_secs(bpm);
        let duration_frames = (duration_secs * out_sample_rate as f64).max(1.0) as u64;

        if note.slide {
            for voice in voices.iter_mut() {
                if voice.channel_id == ch.id && voice.note_color == note.color {
                    voice.begin_slide(rate, duration_frames);
                }
            }
            continue;
        }

        if let Some(inst) = &ch.instrument {
            trigger_instrument_note(ch, inst, note, duration_frames, out_sample_rate, voices, rand_state);
            continue;
        }

        let Some(sample) = ch.sample.clone() else { continue }; // see `ChannelVoiceData::sample`'s doc comment
        let pan = (ch.pan + (note.pan as f32 - 0.5)).clamp(0.0, 1.0);
        let filter = Biquad::new(BiquadKind::Lowpass, mod_x_to_cutoff_hz(note.mod_x), mod_y_to_q(note.mod_y), out_sample_rate);
        // Loops the whole sample rather than `Envelope::ring`'s "stop at
        // the sample's own natural end": a Piano-Roll/step note's length
        // is author-controlled and routinely outlasts a short one-shot
        // recording (a snapped-in drum hit stretched into a held pad, a
        // long sustained note), so the envelope — not the wav file's own
        // length — is what should decide when the voice actually stops.
        let loop_range = Some((0, sample.frame_count()));
        voices.push(Voice::new(
            sample,
            rate,
            ch.volume * note.velocity as f32,
            pan,
            Envelope::shaped_with_release(duration_frames, note.release, out_sample_rate),
            out_sample_rate,
            ch.bus,
            ch.id,
            note.color,
            filter,
            loop_range,
            None,
            None,
        ));
    }
}

/// An SFZ region's loop spec, in source frames, to a `Voice::loop_range`
/// (output-rate-agnostic — `Voice` always deals in the sample's own
/// stored frame indices, same as its existing `pos`/`frame_count`).
/// `None` for a one-shot region with no loop points at all mirrors
/// `Envelope::Ring`'s own "ring to the sample's natural end" — SFZ's own
/// documented one-shot behavior. Every other case (an explicit loop, a
/// `'whole'`-file loop, or — the fix this stage was actually about — a
/// *non*-one-shot region with no loop points of its own) loops rather
/// than risks going silent before its envelope ends; see this module's
/// own `Voice::loop_range` doc comment.
fn region_loop_range(hit: &instrument::InstrumentHit, total_frames: u64) -> Option<(u64, u64)> {
    match &hit.loop_ {
        Some(SfzLoop::Explicit { start, end }) => {
            let start = (*start as u64).min(total_frames);
            let end = (*end as u64).min(total_frames);
            if end > start { Some((start, end)) } else { Some((0, total_frames)) }
        }
        Some(SfzLoop::Whole) => Some((0, total_frames)),
        None if hit.one_shot => None,
        None => Some((0, total_frames)),
    }
}

/// `shape.filter`'s resonance (SFZ's own dB-of-peak-gain unit) to this
/// engine's `Biquad`'s linear RBJ `Q` — an approximation (`Q ≈
/// 10^(dB/20)`, the standard relationship between a resonant peak's gain
/// in dB and a 2-pole filter's linear Q), not an exact port of Web
/// Audio's own `BiquadFilterNode.Q` semantics (the engine this was
/// originally built against). Close enough to read as "this preset's
/// filter resonance," not meant to be bit-exact with the original.
fn resonance_db_to_q(db: f64) -> f32 {
    (10f64.powf(db / 20.0) as f32).clamp(0.5, 20.0)
}

/// `shape.filter` to a real filter node plus, when its own envelope
/// depth is non-zero, the `FilterEnv` that sweeps its cutoff over time —
/// shared by `trigger_instrument_note` and `trigger_live_note` (and their
/// own `*_for` closures below, since every hit of one note/preset layer
/// shares the same filter settings, just a fresh running `Biquad`/
/// `FilterEnv` instance each).
fn instrument_filter_for(f: &instrument::FilterShape, out_sample_rate: u32) -> (Biquad, Option<FilterEnv>) {
    let q = resonance_db_to_q(f.resonance);
    let kind = BiquadKind::from(f.filter_type);
    let filter = Biquad::new(kind, f.cutoff as f32, q, out_sample_rate);
    let filter_env = if f.env_depth != 0.0 {
        let attack_frames = (f.env_attack * out_sample_rate as f64) as u64;
        let decay_frames = (f.env_decay * out_sample_rate as f64) as u64;
        Some(FilterEnv::new(f.cutoff as f32, f.env_depth as f32, attack_frames, decay_frames, q))
    } else {
        None
    };
    (filter, filter_env)
}

/// Builds every voice one instrument (Bloom-assigned-and-on) channel's
/// note triggers — either its loaded preset's matching regions
/// (`instrument::preset_hits`, one voice per layered region), or, with no
/// preset loaded, the channel's own sample shaped by the instrument's
/// envelope/filter/tune (`instrument::sample_hit`). Always a full ADSR
/// envelope (`Envelope::adsr`) with a real attack stage, unlike the
/// fixed-shape/no-attack envelope a plain sample channel's notes get.
/// The static base cutoff/resonance plays through whichever `BiquadKind`
/// the preset/channel asked for (lowpass/highpass/bandpass, all real now
/// — `docs/stage-11-plugin-system.md`'s own "standard VCF" follow-up),
/// swept over time by `instrument_filter_for`'s `FilterEnv` whenever the
/// filter envelope's own depth is non-zero.
fn trigger_instrument_note(
    ch: &ChannelVoiceData,
    inst: &InstrumentVoiceData,
    note: &Note,
    duration_frames: u64,
    out_sample_rate: u32,
    voices: &mut Vec<Voice>,
    rand_state: &mut u64,
) {
    let shape = instrument::instrument_shape(&inst.settings, inst.preset.as_deref());
    let pitch = note.pitch as f64 + note.fine_pitch / 100.0;
    let pan = (ch.pan + (note.pan as f32 - 0.5) + shape.pan as f32).clamp(0.0, 1.0);
    let gain_mul = 10f64.powf(shape.gain_db / 20.0) as f32;
    let envelope_for = || Envelope::adsr(duration_frames, shape.attack, shape.decay, shape.sustain, shape.release, out_sample_rate);
    let effects = inst.settings.effects.any_enabled().then(|| Arc::new(inst.settings.effects.clone()));

    match &inst.preset {
        Some(preset) => {
            let rand = instrument::xorshift_rand01(rand_state);
            for hit in instrument::preset_hits(preset, pitch, note.velocity, &shape, rand) {
                let Some(sample) = inst.region_samples.get(&hit.path) else { continue };
                let total_frames = sample.frame_count();
                let (filter, filter_env) = match &shape.filter {
                    Some(f) => instrument_filter_for(f, out_sample_rate),
                    None => (Biquad::bypass(), None),
                };
                voices.push(Voice::new(
                    sample.clone(),
                    hit.rate,
                    ch.volume * note.velocity as f32 * hit.gain as f32 * gain_mul,
                    (pan + hit.pan as f32).clamp(0.0, 1.0),
                    envelope_for(),
                    out_sample_rate,
                    ch.bus,
                    ch.id,
                    note.color,
                    filter,
                    region_loop_range(&hit, total_frames),
                    filter_env,
                    effects.clone(),
                ));
            }
        }
        None => {
            let Some(sample) = ch.sample.clone() else { return };
            let rate = pitch_to_playback_rate(note.pitch) * cents_to_rate_multiplier(note.fine_pitch);
            let hit = instrument::sample_hit(rate, &shape);
            let (filter, filter_env) = match &shape.filter {
                Some(f) => instrument_filter_for(f, out_sample_rate),
                None => (Biquad::bypass(), None),
            };
            voices.push(Voice::new(
                sample.clone(),
                hit.rate,
                ch.volume * note.velocity as f32 * gain_mul,
                pan,
                envelope_for(),
                out_sample_rate,
                ch.bus,
                ch.id,
                note.color,
                filter,
                Some((0, sample.frame_count())),
                filter_env,
                effects,
            ));
        }
    }
}

/// `EngineMessage::LiveNoteOn`'s own voice-building — the live-note
/// counterpart to `trigger_instrument_note`: same preset-regions-or-plain-
/// sample branching and `instrument_shape`/filter/gain resolution, but
/// `Envelope::adsr_sustained` (holds until `LiveNoteOff` releases it)
/// instead of `Envelope::adsr`'s fixed `duration_frames`, and no `Note`/
/// `ChannelVoiceData` to read velocity/pan/color from (a QWERTY key has
/// none of those, so velocity is always full and pan is the channel's
/// own base pan plus the instrument's own pan shape). `instrument: None`
/// (no Bloom, or Bloom off) falls back to the pre-Bloom plain
/// `Voice::new_live` unchanged. Every voice built here is tagged
/// `live_pitch: Some(pitch)` so `LiveNoteOff`/a retrigger can find it,
/// same as `Voice::new_live` already does for the plain-sample case.
#[allow(clippy::too_many_arguments)]
pub(super) fn trigger_live_note(
    pitch: i32,
    sample: Option<Arc<SampleBuffer>>,
    instrument: Option<InstrumentVoiceData>,
    volume: f32,
    pan: f32,
    out_sample_rate: u32,
    voices: &mut Vec<Voice>,
    rand_state: &mut u64,
) {
    let Some(inst) = instrument else {
        let Some(sample) = sample else { return };
        voices.push(Voice::new_live(sample, pitch, volume, pan, out_sample_rate));
        return;
    };

    let shape = instrument::instrument_shape(&inst.settings, inst.preset.as_deref());
    let pan = (pan + shape.pan as f32).clamp(0.0, 1.0);
    let gain_mul = 10f64.powf(shape.gain_db / 20.0) as f32;
    let envelope_for = || Envelope::adsr_sustained(shape.attack, shape.decay, shape.sustain, shape.release, out_sample_rate);
    let effects = inst.settings.effects.any_enabled().then(|| Arc::new(inst.settings.effects.clone()));

    match &inst.preset {
        Some(preset) => {
            let rand = instrument::xorshift_rand01(rand_state);
            for hit in instrument::preset_hits(preset, pitch as f64, 1.0, &shape, rand) {
                let Some(hit_sample) = inst.region_samples.get(&hit.path) else { continue };
                let total_frames = hit_sample.frame_count();
                let (filter, filter_env) = match &shape.filter {
                    Some(f) => instrument_filter_for(f, out_sample_rate),
                    None => (Biquad::bypass(), None),
                };
                let mut voice = Voice::new(
                    hit_sample.clone(),
                    hit.rate,
                    volume * hit.gain as f32 * gain_mul,
                    (pan + hit.pan as f32).clamp(0.0, 1.0),
                    envelope_for(),
                    out_sample_rate,
                    0,
                    0,
                    0,
                    filter,
                    region_loop_range(&hit, total_frames),
                    filter_env,
                    effects.clone(),
                );
                voice.live_pitch = Some(pitch);
                voices.push(voice);
            }
        }
        None => {
            let Some(sample) = sample else { return };
            let hit = instrument::sample_hit(pitch_to_playback_rate(pitch), &shape);
            let (filter, filter_env) = match &shape.filter {
                Some(f) => instrument_filter_for(f, out_sample_rate),
                None => (Biquad::bypass(), None),
            };
            let mut voice = Voice::new(
                sample.clone(),
                hit.rate,
                volume * gain_mul,
                pan,
                envelope_for(),
                out_sample_rate,
                0,
                0,
                0,
                filter,
                Some((0, sample.frame_count())),
                filter_env,
                effects,
            );
            voice.live_pitch = Some(pitch);
            voices.push(voice);
        }
    }
}

/// Synthesizes a short decaying sine-burst click for the metronome, rather
/// than shipping/downloading a pre-recorded sample — the only sound this
/// engine needs that isn't user-provided content. The decay is baked
/// directly into the sample data (down to silence well before the buffer
/// ends) so it can play through `Voice`/`Envelope::ring` exactly like any
/// other one-shot, with no separate envelope concept for metronome voices.
pub(super) fn synth_click(sample_rate: u32, freq: f32) -> Arc<SampleBuffer> {
    const DURATION_SECS: f32 = 0.05;
    const DECAY_TAU_SECS: f32 = 0.012;
    let frame_count = (DURATION_SECS * sample_rate as f32) as usize;
    let data: Vec<f32> = (0..frame_count)
        .map(|i| {
            let t = i as f32 / sample_rate as f32;
            (2.0 * std::f32::consts::PI * freq * t).sin() * (-t / DECAY_TAU_SECS).exp()
        })
        .collect();
    Arc::new(SampleBuffer { channels: 1, sample_rate, data })
}

/// Resolves a channel/voice's `bus` id to a slot in the per-frame
/// accumulator: an unknown or `0` id falls back to `master_idx` (the
/// default "straight to Master" behavior, and a safety net if a bus was
/// removed while a voice targeting it was still ringing out).
pub(super) fn bus_index(buses: &[MixerBusVoiceData], bus_id: u32, master_idx: usize) -> usize {
    if bus_id == 0 {
        return master_idx;
    }
    buses.iter().position(|b| b.id == bus_id).unwrap_or(master_idx)
}

#[cfg(test)]
mod voice_loop_tests {
    use super::*;

    fn tiny_sample() -> Arc<SampleBuffer> {
        // 4 frames — much shorter than the envelope duration below, so a
        // naive "stop at the sample's own end" voice would go silent long
        // before the note is actually supposed to be over.
        Arc::new(SampleBuffer { channels: 1, sample_rate: 48000, data: vec![0.1, 0.2, 0.3, 0.4] })
    }

    #[test]
    fn a_shaped_note_longer_than_its_sample_keeps_sounding_via_looping() {
        let sample = tiny_sample();
        let duration_frames = 48000; // 1 second — way past the 4-frame sample
        let mut voice = Voice::new(
            sample.clone(),
            1.0,
            1.0,
            0.5,
            Envelope::shaped_with_release(duration_frames, 0.5, 48000),
            48000,
            0,
            0,
            0,
            Biquad::bypass(),
            Some((0, sample.frame_count())),
            None,
            None,
        );
        let (mut l, mut r) = (0.0f32, 0.0f32);
        let mut still_alive_near_end = false;
        for _ in 0..47000 {
            if !voice.render(&mut l, &mut r) {
                panic!("voice died before its envelope-scheduled end, despite its sample being shorter");
            }
            still_alive_near_end = true;
        }
        assert!(still_alive_near_end);
        // And it does eventually end once the envelope's own release tail
        // finishes — looping forever regardless of the envelope would be
        // its own bug.
        let mut ended = false;
        for _ in 0..5000 {
            if !voice.render(&mut l, &mut r) {
                ended = true;
                break;
            }
        }
        assert!(ended, "a shaped envelope must still end the voice eventually");
    }

    #[test]
    fn a_ring_one_shot_still_stops_at_its_own_sample_end_not_looping() {
        let sample = tiny_sample();
        let mut voice =
            Voice::new(sample.clone(), 1.0, 1.0, 0.5, Envelope::ring(48000), 48000, 0, 0, 0, Biquad::bypass(), None, None, None);
        let (mut l, mut r) = (0.0f32, 0.0f32);
        let mut frames = 0;
        while voice.render(&mut l, &mut r) {
            frames += 1;
            if frames > 1000 {
                panic!("a one-shot with no loop_range must stop at the sample's own natural end, not loop forever");
            }
        }
        assert!(frames > 0 && frames <= sample.frame_count() as usize);
    }
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    /// Feeds a filter white-noise-ish alternating `[-1, 1, -1, 1, ...]`
    /// (all its energy right at Nyquist) and returns the output's peak
    /// absolute value once it's settled — the standard way to probe
    /// whether a filter is actually attenuating high frequencies, without
    /// needing an FFT in a unit test.
    fn high_freq_response(mut filter: Biquad) -> f32 {
        let mut peak = 0.0f32;
        for i in 0..200 {
            let x = if i % 2 == 0 { 1.0 } else { -1.0 };
            let y = filter.process(x);
            if i > 100 {
                peak = peak.max(y.abs());
            }
        }
        peak
    }

    #[test]
    fn a_lowpass_attenuates_high_frequencies_more_than_bypass() {
        let lp = Biquad::new(BiquadKind::Lowpass, 500.0, 0.707, 48_000);
        let bypass = high_freq_response(Biquad::bypass());
        let filtered = high_freq_response(lp);
        assert!(filtered < bypass * 0.5, "a 500Hz lowpass should cut a near-Nyquist tone hard: {filtered} vs bypass {bypass}");
    }

    /// Closes `docs/stage-11-plugin-system.md`'s "Highpass/bandpass
    /// filter types fall back to unfiltered" scope cut: a highpass with a
    /// cutoff *above* the probe frequency should instead attenuate it
    /// (the mirror image of the lowpass case above).
    fn low_freq_response(mut filter: Biquad) -> f32 {
        let mut peak = 0.0f32;
        for i in 0..2000 {
            let x = (2.0 * std::f32::consts::PI * 20.0 * i as f32 / 48_000.0).sin();
            let y = filter.process(x);
            if i > 1500 {
                peak = peak.max(y.abs());
            }
        }
        peak
    }

    #[test]
    fn a_highpass_attenuates_low_frequencies() {
        let hp = Biquad::new(BiquadKind::Highpass, 2000.0, 0.707, 48_000);
        let bypass = low_freq_response(Biquad::bypass());
        let filtered = low_freq_response(hp);
        assert!(filtered < bypass * 0.5, "a 2kHz highpass should cut a 20Hz tone hard: {filtered} vs bypass {bypass}");
    }

    #[test]
    fn set_cutoff_preserves_running_state_instead_of_resetting_it() {
        let mut f = Biquad::new(BiquadKind::Lowpass, 500.0, 0.707, 48_000);
        for i in 0..50 {
            f.process(if i % 2 == 0 { 1.0 } else { -1.0 });
        }
        let Biquad::Active { x1, y1, .. } = f else { panic!("should be active, not bypassed") };
        f.set_cutoff(1000.0, 1.0, 48_000);
        let Biquad::Active { x1: x1_after, y1: y1_after, .. } = f else { panic!("should still be active") };
        assert_eq!(x1, x1_after, "recomputing coefficients must not touch the running sample history");
        assert_eq!(y1, y1_after);
    }

    #[test]
    fn filter_env_level_ramps_up_then_decays_to_zero_with_no_sustain() {
        let env = FilterEnv::new(1000.0, 4800.0, 480, 4800, 1.0); // 10ms attack, 100ms decay @ 48kHz
        assert_eq!(env.level_at(0), 0.0);
        let mid_attack = env.level_at(240);
        assert!(mid_attack > 0.0 && mid_attack < 1.0);
        let peak = env.level_at(480);
        assert!((peak - 1.0).abs() < 1e-6, "level should peak right at the attack/decay boundary");
        assert!(env.level_at(480 + 4800) <= 1e-6, "an AD envelope with no sustain stage must decay all the way to 0");
    }

    #[test]
    fn a_voice_with_filter_env_sweeps_its_cutoff_over_time() {
        // A 3kHz sine — deliberately *not* exactly at Nyquist: a lowpass's
        // numerator has a built-in double zero at Nyquist (`b1 == 2*b0`),
        // so an exact Nyquist-alternating probe signal would read as
        // "decaying to zero" regardless of cutoff, for a reason that has
        // nothing to do with the envelope sweep this test actually wants
        // to observe.
        let data: Vec<f32> = (0..48_000).map(|i| (2.0 * std::f32::consts::PI * 3000.0 * i as f32 / 48_000.0).sin()).collect();
        let sample = Arc::new(SampleBuffer { channels: 1, sample_rate: 48_000, data });
        let filter = Biquad::new(BiquadKind::Lowpass, 200.0, 0.707, 48_000);
        // Positive depth opens the filter from 200Hz up towards much
        // brighter over the attack stage, so a 3kHz tone should pass
        // through noticeably less attenuated later on.
        let filter_env = FilterEnv::new(200.0, 4800.0, 3200, 48_000, 0.707);
        let mut voice =
            Voice::new(sample, 1.0, 1.0, 0.5, Envelope::ring(48_000), 48_000, 0, 0, 0, filter, None, Some(filter_env), None);
        let (mut l, mut r) = (0.0f32, 0.0f32);
        let mut peak_over = |v: &mut Voice, n: usize| -> f32 {
            let mut peak = 0.0f32;
            for _ in 0..n {
                l = 0.0;
                v.render(&mut l, &mut r);
                peak = peak.max(l.abs());
            }
            peak
        };
        let early = peak_over(&mut voice, 200);
        let late = peak_over(&mut voice, 1500);
        assert!(late > early * 1.5, "an opening filter envelope should pass noticeably more of a 3kHz tone later on: {early} -> {late}");
    }
}
