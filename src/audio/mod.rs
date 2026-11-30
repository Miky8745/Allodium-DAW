//! The audio engine: `cpal` device I/O, a sample-accurate scheduler, and
//! voice mixing. See `docs/stage-03-audio-engine.md` and
//! `docs/stage-04-channel-rack.md` for the design decisions (single-clock
//! scheduling inside the callback, the message-passing hot-swap path that
//! replaced Stage 3's immutable-snapshot simplification once Channel Rack
//! actually needed live edits mid-playback).

mod effects;
mod envelope;
mod pitch;
mod sample;
mod system_capture;

pub use envelope::Envelope;
pub use pitch::{pitch_to_playback_rate, step_duration_secs};
pub use sample::{SampleBuffer, decode_sample};

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use rustfft::num_complex::Complex32;

use effects::ChannelFx;
use system_capture::SystemCapture;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

use crate::instrument::{self, EffectsSettings, InstrumentSettings, SfzInstrument, SfzLoop};
use crate::project::{Channel, Note, ProjectFile};

/// An instrument-enabled (`crate::plugin::BLOOM_ID`-assigned) channel's
/// audio-thread-ready data: its settings plus whichever preset is
/// loaded, if any, plus just that preset's own subset of the engine's
/// shared sample cache — resolved once here (UI thread, at snapshot-build
/// time) rather than making the real-time callback reach into the
/// UI-owned `samples` map itself. `None` on `ChannelVoiceData::instrument`
/// means "plain sample channel, no instrument" — the pre-Bloom behavior,
/// completely unchanged.
pub struct InstrumentVoiceData {
    pub settings: InstrumentSettings,
    pub preset: Option<Arc<SfzInstrument>>,
    pub region_samples: HashMap<String, Arc<SampleBuffer>>,
}

/// Builds a channel's `InstrumentVoiceData` if Bloom is actually on for
/// it (`crate::instrument::channel_sound`-equivalent gate: assigned *and*
/// switched on — see `project::Channel`'s own doc comment on `plugin`).
/// Loads (and caches, via `instrument::load_preset`) the preset text
/// itself from disk if one is set — a cheap, already-cached lookup after
/// the first time, same cost `instrument::load_preset` already pays for
/// the Instrument window's own preset browser.
pub(crate) fn build_instrument_voice_data(ch: &Channel, samples: &HashMap<String, Arc<SampleBuffer>>) -> Option<InstrumentVoiceData> {
    if ch.plugin != crate::plugin::BLOOM_ID || !ch.instrument.enabled {
        return None;
    }
    let preset = if ch.instrument.preset_path.is_empty() { None } else { instrument::load_preset(&ch.instrument.preset_path) };
    let mut region_samples = HashMap::new();
    if let Some(preset) = &preset {
        for path in instrument::presets_samples(preset) {
            if let Some(sample) = samples.get(&path) {
                region_samples.insert(path, sample.clone());
            }
        }
    }
    Some(InstrumentVoiceData { settings: ch.instrument.clone(), preset, region_samples })
}

/// One Playlist placement's audio-thread-ready data: the step range it
/// occupies in the song timeline, plus that placement's pattern's channel
/// content (same shape `build_snapshot` produces for pattern mode).
pub struct SongPlacementVoiceData {
    pub start_step: u32,
    pub length_steps: u32,
    pub channels: Vec<ChannelVoiceData>,
}

/// A dragged-straight-into-the-Playlist sample clip's audio-thread-ready
/// data — just where it fires and what it plays. Unlike a pattern
/// placement it has no channel/mixer-track identity of its own: it always
/// plays as a one-shot straight to Master, same as the original's
/// documented `kind: 'clip'` behavior.
pub struct ClipVoiceData {
    pub start_step: u32,
    pub sample: Arc<SampleBuffer>,
}

pub struct SongSnapshot {
    pub placements: Vec<SongPlacementVoiceData>,
    pub clips: Vec<ClipVoiceData>,
    pub song_length_steps: u32,
}

/// Builds the song-mode schedule from every Playlist placement. Each
/// pattern placement's length is its content-driven length (every
/// channel's notes, rounded up to a whole bar — see
/// `pattern_content_length_steps`), matching what the Playlist actually
/// draws for that placement, not the pattern's own stored `length_beats`
/// (which `ChannelRack::sync_pattern_length` deliberately pads with one
/// spare empty bar for editing — that bar is never meant to play). A
/// `Placement` with a non-empty `sample_path` is a clip, not a pattern
/// block — it's collected into `clips` instead, using its own stored
/// `length_beats` rather than looking one up from a pattern.
pub fn build_song_snapshot(project: &ProjectFile, samples: &HashMap<String, Arc<SampleBuffer>>) -> SongSnapshot {
    let any_soloed = project.channels.items.iter().any(|c| c.soloed);
    let steps_per_bar = project.beats_per_bar.max(1) * 4;

    let mut placements = Vec::new();
    let mut clips = Vec::new();
    let mut song_length_steps: u32 = 0;

    for placement in &project.placements.items {
        if !placement.sample_path.is_empty() {
            let Some(sample) = samples.get(&placement.sample_path) else { continue };
            let start_step = (placement.start_beat * 4.0).round().max(0.0) as u32;
            let length_steps = (placement.length_beats * 4.0).round().max(1.0) as u32;
            song_length_steps = song_length_steps.max(start_step + length_steps);
            clips.push(ClipVoiceData { start_step, sample: sample.clone() });
            continue;
        }

        let Some(pattern) = project.patterns.items.iter().find(|p| p.id == placement.pattern_id) else { continue };
        let length_steps = pattern_content_length_steps(project, pattern.id);
        let start_step = (placement.start_beat * 4.0).round().max(0.0) as u32;

        let channels = project
            .channels
            .items
            .iter()
            .filter_map(|ch| {
                let instrument = build_instrument_voice_data(ch, samples);
                let has_preset = instrument.as_ref().map(|i| i.preset.is_some()).unwrap_or(false);
                let sample = if has_preset { None } else { samples.get(&ch.sample_path).cloned() };
                if sample.is_none() && !has_preset {
                    return None;
                }
                let content = project
                    .content
                    .items
                    .iter()
                    .find(|e| e.pattern_id == pattern.id && e.channel_id == ch.id);
                Some(ChannelVoiceData {
                    id: ch.id,
                    sample,
                    notes: content.map(|c| c.notes.clone()).unwrap_or_default(),
                    volume: ch.volume as f32,
                    pan: ch.pan as f32,
                    muted: ch.muted || (any_soloed && !ch.soloed),
                    bus: ch.mixer_track,
                    instrument,
                })
            })
            .collect();

        song_length_steps = song_length_steps.max(start_step + length_steps);
        placements.push(SongPlacementVoiceData { start_step, length_steps, channels });
    }

    // Round the song's length up to a whole bar; a totally empty
    // arrangement still reports one bar rather than zero.
    song_length_steps = ((song_length_steps.max(1) + steps_per_bar - 1) / steps_per_bar) * steps_per_bar;

    SongSnapshot { placements, clips, song_length_steps }
}

/// One channel's audio-thread-ready playback data for a single pattern,
/// flattened out of `ProjectFile`'s pattern-scoped content so the audio
/// callback never has to walk the project model's structure itself.
pub struct ChannelVoiceData {
    /// `Channel::id` — needed so `trigger_channel_step` can match a
    /// slide note's target voices to exactly this channel's own, not
    /// some other channel's that happens to use the same note color.
    pub id: u32,
    /// `None` for an instrument channel playing entirely from a loaded
    /// preset (`instrument.preset.is_some()`) with no sample of its own
    /// assigned — every other channel (plain, or an instrument with no
    /// preset loaded yet) always has one, enforced by `build_snapshot`/
    /// `build_song_snapshot` skipping the channel entirely otherwise.
    pub sample: Option<Arc<SampleBuffer>>,
    pub notes: Vec<Note>,
    pub volume: f32,
    pub pan: f32,
    /// Already folded in: an explicit mute, or (any channel soloed and
    /// this one isn't) — see `build_snapshot`'s "isAudible" logic, ported
    /// from the original's same-named rule ("explicit mute always wins
    /// regardless of solo").
    pub muted: bool,
    /// Which mixer bus this channel's voices render into — `0` means
    /// straight to Master (the default, per `stages/07-mixer.md`:
    /// "every channel routes to Master until explicitly assigned
    /// elsewhere"), otherwise a `MixerTrack` id.
    pub bus: u32,
    /// `Some` when Bloom is assigned and switched on for this channel —
    /// see `build_instrument_voice_data`.
    pub instrument: Option<InstrumentVoiceData>,
}

pub struct PlaybackSnapshot {
    pub channels: Vec<ChannelVoiceData>,
    pub pattern_length_steps: u32,
    /// Project-wide, not pattern-scoped, but piggybacked onto this
    /// snapshot (rather than its own message) since `push_snapshot` already
    /// rebuilds it on every edit, including `set_beats_per_bar` — see
    /// `AudioEngine::set_metronome`'s doc comment for how this is used.
    pub steps_per_bar: u32,
}

/// One mixer-bus strip's audio-thread-ready data (Master itself is
/// handled separately — it has no mute/solo per `docs/mixer.md`'s
/// documented "Master is never mutable/soloable" rule, just the
/// `master_volume` carried alongside this list).
pub struct MixerBusVoiceData {
    pub id: u32,
    pub volume: f32,
    pub pan: f32,
    /// Already folded in: explicit mute, or (any bus soloed and this one
    /// isn't) — same "mute always wins" rule as channels, but *multi*-solo
    /// here (unlike the Channel Rack's single-solo), per the original's
    /// documented "standard multi-solo mixer semantics."
    pub muted: bool,
}

/// Builds the mixer-bus list + Master volume from the project — called
/// alongside `build_snapshot`/`build_song_snapshot` on every edit, since
/// routing/volume/pan/mute/solo on a bus affects both pattern and song
/// mode identically and isn't pattern-scoped content.
pub fn build_mixer_buses(project: &ProjectFile) -> (Vec<MixerBusVoiceData>, f32) {
    let any_soloed = project.mixer_tracks.items.iter().any(|t| t.soloed);
    let buses = project
        .mixer_tracks
        .items
        .iter()
        .map(|t| MixerBusVoiceData {
            id: t.id,
            volume: t.volume as f32,
            pan: t.pan as f32,
            muted: t.muted || (any_soloed && !t.soloed),
        })
        .collect();
    (buses, project.master_volume as f32)
}

/// A pattern's actual *playback* length in steps: its content (every
/// channel's notes, across the whole project, not just one), rounded up
/// to a whole bar — as opposed to its stored, editable `length_beats`,
/// which `ChannelRack::sync_pattern_length` deliberately keeps one bar
/// longer than this so there's always a spare empty bar to edit into.
/// Using this instead of the nominal length for the scheduler's loop
/// point means that spare bar is never actually played as a bar of
/// silence before looping back to step 0. An empty pattern still
/// reports one bar, not zero, so there's always something to loop.
fn pattern_content_length_steps(project: &ProjectFile, pattern_id: u32) -> u32 {
    let steps_per_bar = project.beats_per_bar.max(1) * 4;
    let used_steps = project
        .content
        .items
        .iter()
        .filter(|e| e.pattern_id == pattern_id)
        .flat_map(|e| e.notes.iter())
        .map(|n| n.start + n.length)
        .fold(0.0_f64, f64::max);
    let used_bars = (used_steps / steps_per_bar as f64).ceil() as u32;
    used_bars.max(1) * steps_per_bar
}

/// Builds a `PlaybackSnapshot` for the project's currently selected
/// pattern. A channel with no sample loaded in `samples` is skipped
/// (silent) rather than erroring — matches the original's "no sample
/// assigned yet" behavior.
pub fn build_snapshot(
    project: &ProjectFile,
    samples: &HashMap<String, Arc<SampleBuffer>>,
) -> Result<PlaybackSnapshot, String> {
    let pattern = project
        .patterns
        .items
        .iter()
        .find(|p| p.id == project.selected_pattern_id)
        .ok_or_else(|| "selected pattern not found".to_string())?;
    let pattern_length_steps = pattern_content_length_steps(project, pattern.id);

    let any_soloed = project.channels.items.iter().any(|c| c.soloed);

    let channels = project
        .channels
        .items
        .iter()
        .filter_map(|ch| {
            let instrument = build_instrument_voice_data(ch, samples);
            let has_preset = instrument.as_ref().map(|i| i.preset.is_some()).unwrap_or(false);
            let sample = if has_preset { None } else { samples.get(&ch.sample_path).cloned() };
            if sample.is_none() && !has_preset {
                return None;
            }
            let content = project
                .content
                .items
                .iter()
                .find(|e| e.pattern_id == pattern.id && e.channel_id == ch.id);
            Some(ChannelVoiceData {
                id: ch.id,
                sample,
                notes: content.map(|c| c.notes.clone()).unwrap_or_default(),
                volume: ch.volume as f32,
                pan: ch.pan as f32,
                muted: ch.muted || (any_soloed && !ch.soloed),
                bus: ch.mixer_track,
                instrument,
            })
        })
        .collect();

    Ok(PlaybackSnapshot { channels, pattern_length_steps, steps_per_bar: project.beats_per_bar.max(1) * 4 })
}

/// Which RBJ biquad topology `Biquad` computes coefficients for — this
/// engine's "standard VCF": one 2-pole filter node that can be any of the
/// three types a synth voice typically wants, rather than the lowpass-only
/// topology this engine shipped with before (see `docs/stage-11-plugin-
/// system.md`'s "Highpass/bandpass filter types fall back to unfiltered"
/// scope cut, now closed).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BiquadKind {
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
enum Biquad {
    Bypass,
    Active { kind: BiquadKind, b0: f32, b1: f32, b2: f32, a1: f32, a2: f32, x1: f32, x2: f32, y1: f32, y2: f32 },
}

impl Biquad {
    fn bypass() -> Self {
        Biquad::Bypass
    }

    /// `cutoff_hz` at/above ~49% of `sample_rate` (Nyquist) is treated as
    /// "fully open" for a lowpass — the RBJ formula's `sin`/`cos` terms
    /// become numerically unstable right at Nyquist, and a note's default
    /// `mod_x: 1.0` maps to 20kHz, which is above Nyquist at common sample
    /// rates anyway. A highpass has no such bypass range (its "fully open"
    /// end is a near-zero cutoff, which the RBJ formula handles fine); a
    /// bandpass is never bypassed — it always filters by definition.
    fn new(kind: BiquadKind, cutoff_hz: f32, q: f32, sample_rate: u32) -> Self {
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
    fn set_cutoff(&mut self, cutoff_hz: f32, q: f32, sample_rate: u32) {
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

    fn process(&mut self, x: f32) -> f32 {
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
struct FilterEnv {
    base_cutoff_hz: f32,
    depth_cents: f32,
    attack_frames: u64,
    decay_frames: u64,
    q: f32,
    countdown: u32,
}

const FILTER_ENV_RECOMPUTE_EVERY: u32 = 32;

impl FilterEnv {
    fn new(base_cutoff_hz: f32, depth_cents: f32, attack_frames: u64, decay_frames: u64, q: f32) -> Self {
        FilterEnv { base_cutoff_hz, depth_cents, attack_frames, decay_frames, q, countdown: 0 }
    }

    /// `0..1`: ramps up over `attack_frames`, then back down to `0` over
    /// `decay_frames` — never sustains.
    fn level_at(&self, frame: u64) -> f32 {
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
    fn tick(&mut self, frame: u64, filter: &mut Biquad, sample_rate: u32) {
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
fn mod_x_to_cutoff_hz(mod_x: f64) -> f32 {
    const MIN_HZ: f32 = 50.0;
    const MAX_HZ: f32 = 20_000.0;
    MIN_HZ * (MAX_HZ / MIN_HZ).powf(mod_x.clamp(0.0, 1.0) as f32)
}

/// `Note::mod_y` (`0..1`) to filter Q (resonance) — `0.0` (the default) is
/// a gentle non-resonant rolloff, `1.0` a sharp resonant peak at cutoff.
fn mod_y_to_q(mod_y: f64) -> f32 {
    const MIN_Q: f32 = 0.5;
    const MAX_Q: f32 = 10.0;
    MIN_Q + (MAX_Q - MIN_Q) * mod_y.clamp(0.0, 1.0) as f32
}

/// `Note::fine_pitch` (cents, `-1200..=1200`) to a playback-rate
/// multiplier — same `2^(n/12)` family `pitch_to_playback_rate` uses, just
/// in cents (1/100 semitone) instead of whole semitones.
fn cents_to_rate_multiplier(cents: f64) -> f64 {
    2f64.powf(cents / 1200.0)
}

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
struct Voice {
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
    envelope: Envelope,
    frames_played: u64,
    /// `0` = Master. Resolved to an accumulator slot each sample via
    /// `bus_index` rather than stored as an index, so a bus that's
    /// removed mid-note just falls back to Master instead of panicking
    /// on a stale index.
    bus: u32,
    /// `Some(pitch)` for a QWERTY-"typing keyboard to piano" (or future
    /// MIDI) live-held note — how `EngineMessage::LiveNoteOff` finds the
    /// voice to release. `None` for every other kind of voice (step/
    /// piano-roll-scheduled, preview, metronome click).
    live_pitch: Option<i32>,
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
    effects: Option<Arc<EffectsSettings>>,
    /// Which `ChannelVoiceData` (by `Channel::id`) and `Note::color` this
    /// voice came from — `0`/`0` (never a real match, channel ids start
    /// at 1 and `0` is the default/no-color sentinel colliding with any
    /// other default-colored note, which is fine: it's the same bucket a
    /// slide note with no explicit color would target too) for any voice
    /// not triggered through `trigger_channel_step`. Lets a slide note
    /// find exactly the voices it should bend, without needing a voice's
    /// own back-reference to the project model.
    channel_id: u32,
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
    fn new(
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
    fn new_plain(sample: Arc<SampleBuffer>, pitch_rate: f64, volume: f32, pan: f32, envelope: Envelope, out_sample_rate: u32, bus: u32) -> Self {
        Self::new(sample, pitch_rate, volume, pan, envelope, out_sample_rate, bus, 0, 0, Biquad::bypass(), None, None, None)
    }

    /// A live-held note (QWERTY keyboard-to-piano key-down): sustains at
    /// `Envelope::sustained` until `EngineMessage::LiveNoteOff` calls
    /// `release` on it, rather than cutting off at a fixed duration.
    /// Always routed to Master (`bus: 0`) — same simplification `preview`
    /// already makes, since there's no per-channel routing concept to
    /// thread through this message yet.
    fn new_live(sample: Arc<SampleBuffer>, pitch: i32, volume: f32, pan: f32, out_sample_rate: u32) -> Self {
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
    fn render(&mut self, mix_l: &mut f32, mix_r: &mut f32) -> bool {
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
fn trigger_channel_step(ch: &ChannelVoiceData, step: i64, bpm: f64, out_sample_rate: u32, voices: &mut Vec<Voice>, rand_state: &mut u64) {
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
fn trigger_live_note(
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
fn synth_click(sample_rate: u32, freq: f32) -> Arc<SampleBuffer> {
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
fn bus_index(buses: &[MixerBusVoiceData], bus_id: u32, master_idx: usize) -> usize {
    if bus_id == 0 {
        return master_idx;
    }
    buses.iter().position(|b| b.id == bus_id).unwrap_or(master_idx)
}

struct PlaybackState {
    playing: AtomicBool,
    bpm_centibeats: AtomicU32,
    samples_played: AtomicU64,
    sample_rate: AtomicU32,
    pattern_length_steps: AtomicU32,
    /// Independent of `playing` — toggling Pattern/Song mode is a UI choice
    /// that can happen whether or not the transport is running; `play()`
    /// just starts the transport in whichever mode this is currently set
    /// to.
    song_mode: AtomicBool,
    song_length_steps: AtomicU32,
    /// Toolbar's metronome toggle — read once per new scheduled step inside
    /// the audio callback, same live-flag convention as `playing`/`song_
    /// mode`, rather than threaded through as a per-snapshot field (it has
    /// no content to rebuild, just an on/off read).
    metronome: AtomicBool,
}

/// Toolbar's audio monitor + peak meter (`src/toolbar.rs`'s `oscilloscope`
/// and `peak_meter`) — real master-bus metering, not the placeholder
/// "no hook yet" chrome this rewrite shipped with before. All three
/// fields are written from inside the audio callback every output frame,
/// so they're plain atomics (an `f32` stored as its bit pattern via
/// `to_bits`/`from_bits`, same trick `bpm_centibeats` already uses for
/// BPM) rather than anything that could block that thread.
struct MeterState {
    /// Windowed max `|sample|` since the last `take_frame_peak` call —
    /// see that method's doc comment.
    peak_l: AtomicU32,
    peak_r: AtomicU32,
    /// A non-decimated ring buffer of the mono mix, shared by both the
    /// oscilloscope and the spectrum analyzer — exactly how
    /// Allodium-tauri's own `BlackBox.svelte` reads both views off the
    /// same `AnalyserNode` (`getByteTimeDomainData`/`getByteFrequencyData`
    /// against one buffer). An earlier version here gave the oscilloscope
    /// its own *decimated* (16x) ring buffer sized for "tens of
    /// milliseconds," on the theory that the spectrum analyzer needed
    /// full resolution but the oscilloscope didn't. That was wrong: at
    /// 44.1kHz, 16x decimation drops the effective sample rate to
    /// ~2.7kHz, well under Nyquist for anything above ~1.4kHz — a user
    /// report ("a perfect sine wave shows up bit-crushed") confirmed it
    /// visibly aliased ordinary tones into a jagged trace. Reading the
    /// same full-rate buffer the spectrum analyzer already needed fixes
    /// this for free and removes a whole field's worth of bookkeeping.
    fft_buf: [AtomicU32; FFT_LEN],
    fft_write: AtomicUsize,
    /// The per-channel counterpart to `fft_buf`, same write cursor (so
    /// index `i` here and in `fft_buf` are always the same output
    /// frame) — the toolbar's XY (Lissajous) oscilloscope's source:
    /// plotting `(xy_l[i], xy_r[i])` as a point per frame is how an
    /// actual X-Y oscilloscope (and "oscilloscope music," tracks
    /// specifically authored to draw a shape when their two channels
    /// drive a scope's X/Y inputs instead of being played as stereo
    /// audio) reads a stereo signal. Not part of Allodium-tauri — a new
    /// addition, not a port — so there's no original `BlackBox.svelte`
    /// code to match here.
    xy_l: [AtomicU32; FFT_LEN],
    xy_r: [AtomicU32; FFT_LEN],
    /// The spectrum analyzer's already-binned (`bin_edge`-bucketed, but
    /// *not* autoscaled — `toolbar::ToolbarState::freq_gain` still owns
    /// that) magnitudes, written by a dedicated background thread
    /// (`spawn_spectrum_worker`) at its own fixed cadence, independent of
    /// render rate. Moving the FFT off the render path entirely — rather
    /// than throttling how often it ran there — is what actually fixed
    /// spectrum mode's lag; see that function's doc comment.
    spectrum_bins: [AtomicU32; SPECTRUM_BARS],
}

/// Public so `toolbar::spectrogram` can size its own `rustfft` plan to
/// match. A power of two (`rustfft` doesn't require it, but it's the
/// efficient case) spanning ~23ms at 44.1kHz — short enough to feel live,
/// long enough for the exponential-bucket bar mapping (`toolbar::
/// bin_edge`) to have real low-frequency resolution to work with.
pub(crate) const FFT_LEN: usize = 1024;

/// How many bars `toolbar::spectrogram` draws — also the width of
/// `MeterState::spectrum_bins`, since the background spectrum worker
/// (`spawn_spectrum_worker`) now does the exponential bucketing itself
/// (see `bin_edge`) rather than handing the render path raw FFT bins.
pub(crate) const SPECTRUM_BARS: usize = 44;

impl MeterState {
    fn new() -> Self {
        Self {
            peak_l: AtomicU32::new(0),
            peak_r: AtomicU32::new(0),
            fft_buf: std::array::from_fn(|_| AtomicU32::new(0)),
            fft_write: AtomicUsize::new(0),
            xy_l: std::array::from_fn(|_| AtomicU32::new(0)),
            xy_r: std::array::from_fn(|_| AtomicU32::new(0)),
            spectrum_bins: std::array::from_fn(|_| AtomicU32::new(0)),
        }
    }

    fn bump_max(slot: &AtomicU32, level: f32) {
        let mut current = slot.load(Ordering::Relaxed);
        loop {
            if level <= f32::from_bits(current) {
                return;
            }
            match slot.compare_exchange_weak(current, level.to_bits(), Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => return,
                Err(actual) => current = actual,
            }
        }
    }

    /// Called once per output sample-frame from the audio callback with
    /// that frame's final (post-soft-clip) mix.
    fn push_frame(&self, mix_l: f32, mix_r: f32) {
        Self::bump_max(&self.peak_l, mix_l.abs());
        Self::bump_max(&self.peak_r, mix_r.abs());

        let mono = (mix_l + mix_r) * 0.5;

        let fft_idx = self.fft_write.fetch_add(1, Ordering::Relaxed) % FFT_LEN;
        self.fft_buf[fft_idx].store(mono.to_bits(), Ordering::Relaxed);
        self.xy_l[fft_idx].store(mix_l.to_bits(), Ordering::Relaxed);
        self.xy_r[fft_idx].store(mix_r.to_bits(), Ordering::Relaxed);
    }

    /// The max `|sample|` seen on each channel since the *previous* call
    /// to this method — a windowed instantaneous peak, consumed on read
    /// (reset to 0 as part of the same atomic swap), not a smoothed
    /// envelope. Matches Allodium-tauri's own split: its `peakOf` is this
    /// same per-poll raw max, and the attack/release envelope
    /// (`PeakMeter.svelte`'s `ampL = peakL > ampL ? peakL : ampL *
    /// RELEASE`) is applied by the *caller*, once per animation frame —
    /// not something that belongs at audio-sample rate, which has no
    /// well-defined "per frame" to release across. `toolbar::
    /// ToolbarState` is this app's equivalent caller.
    fn take_frame_peak(&self) -> (f32, f32) {
        let l = f32::from_bits(self.peak_l.swap(0.0f32.to_bits(), Ordering::Relaxed));
        let r = f32::from_bits(self.peak_r.swap(0.0f32.to_bits(), Ordering::Relaxed));
        (l, r)
    }

    /// The last `FFT_LEN` raw (non-decimated) samples, oldest first — the
    /// shared input window for both the oscilloscope and the spectrum
    /// analyzer.
    fn fft_snapshot(&self) -> Vec<f32> {
        let write = self.fft_write.load(Ordering::Relaxed);
        (0..FFT_LEN).map(|i| f32::from_bits(self.fft_buf[(write + i) % FFT_LEN].load(Ordering::Relaxed))).collect()
    }

    /// The last `FFT_LEN` `(l, r)` sample pairs, oldest first, index-
    /// aligned with `fft_snapshot` (same write cursor) — the XY
    /// oscilloscope's source.
    fn xy_snapshot(&self) -> (Vec<f32>, Vec<f32>) {
        let write = self.fft_write.load(Ordering::Relaxed);
        let l = (0..FFT_LEN).map(|i| f32::from_bits(self.xy_l[(write + i) % FFT_LEN].load(Ordering::Relaxed))).collect();
        let r = (0..FFT_LEN).map(|i| f32::from_bits(self.xy_r[(write + i) % FFT_LEN].load(Ordering::Relaxed))).collect();
        (l, r)
    }

    /// Called by `spawn_spectrum_worker`'s background thread only.
    fn write_spectrum_bins(&self, bins: &[f32]) {
        for (slot, v) in self.spectrum_bins.iter().zip(bins) {
            slot.store(v.to_bits(), Ordering::Relaxed);
        }
    }

    /// The spectrum analyzer's most recent already-binned magnitudes —
    /// cheap enough (`SPECTRUM_BARS` atomic loads) to call every render,
    /// unlike the FFT that produces them.
    fn spectrum_bins_snapshot(&self) -> Vec<f32> {
        self.spectrum_bins.iter().map(|b| f32::from_bits(b.load(Ordering::Relaxed))).collect()
    }
}

/// Real linear-amplitude magnitude per positive-frequency FFT bin (length
/// `samples.len() / 2`, DC..Nyquist) — a Hann-windowed (reduces spectral
/// leakage into neighboring bins) forward FFT via the cached plan in
/// `fft`, normalized by `len/2` so a full-scale sinusoid's own bin reads
/// back out at roughly its original time-domain amplitude (the same units
/// `toolbar`'s `freq_gain` floor is calibrated against).
pub(crate) fn spectrum_magnitude(samples: &[f32], fft: &dyn rustfft::Fft<f32>) -> Vec<f32> {
    let n = samples.len();
    let mut buf: Vec<Complex32> = samples
        .iter()
        .enumerate()
        .map(|(i, s)| {
            // Hann window.
            let w = 0.5 - 0.5 * (2.0 * std::f32::consts::PI * i as f32 / (n - 1) as f32).cos();
            Complex32::new(s * w, 0.0)
        })
        .collect();
    fft.process(&mut buf);
    let norm = n as f32 / 2.0;
    buf[..n / 2].iter().map(|c| c.norm() / norm).collect()
}

/// Maps bar `i` of `bar_count` onto a bin index, exponentially rather than
/// linearly — Allodium-tauri's own `binEdge`, ported verbatim: "exponential
/// bucket edges so low frequencies (where most musical energy sits) get
/// more than the first pixel or two of a linear bin->pixel map."
pub(crate) fn bin_edge(bar: usize, bar_count: usize, bins: usize) -> usize {
    let frac = bar as f32 / bar_count as f32;
    (bins as f32).powf(frac).round().clamp(1.0, (bins - 1) as f32) as usize
}

/// Runs the spectrum analyzer's FFT on a dedicated background thread at a
/// fixed ~30Hz cadence, decoupled from render rate entirely — the original
/// Allodium-tauri's equivalent (`AnalyserNode`) is computed by the
/// browser's own audio pipeline, off the UI's main thread, which is why
/// its spectrum view never cost that app any frame time at all.
///
/// This rewrite's first spectrum implementation ran the FFT inline during
/// `toolbar::render_toolbar` and only throttled *how often* (every third
/// render) — see `PROGRESS.md`'s "click-to-switch spectrum analyzer"
/// follow-up. That still measured 9-16fps whenever the throttled frame
/// landed, under an unconfirmed "SIMD/AVX frequency-or-power-state
/// transition tax" theory: the FFT call's own wall-clock cost was
/// microseconds, yet the *frame that ran it* cost tens of milliseconds
/// more than frames that didn't, as if running vectorized code briefly
/// throttled the rest of that frame's GPU paint work. Whether or not
/// that's the exact mechanism, moving the FFT off the render path
/// entirely sidesteps it the same way the browser's `AnalyserNode` does:
/// the render path now only ever does `SPECTRUM_BARS` atomic loads plus
/// the existing autoscale (`toolbar::ToolbarState::freq_gain`), regardless
/// of how expensive any given FFT call happens to be on this machine.
fn spawn_spectrum_worker(meter: Arc<MeterState>) {
    thread::spawn(move || {
        let fft = rustfft::FftPlanner::new().plan_fft_forward(FFT_LEN);
        loop {
            thread::sleep(Duration::from_millis(33));
            let raw = meter.fft_snapshot();
            let magnitudes = spectrum_magnitude(&raw, fft.as_ref());
            let n = magnitudes.len();
            let bins: Vec<f32> = (0..SPECTRUM_BARS)
                .map(|i| {
                    let lo = bin_edge(i, SPECTRUM_BARS, n);
                    let hi = bin_edge(i + 1, SPECTRUM_BARS, n).max(lo + 1).min(n);
                    magnitudes.get(lo..hi).map(|s| s.iter().cloned().fold(0.0f32, f32::max)).unwrap_or(0.0)
                })
                .collect();
            meter.write_spectrum_bins(&bins);
        }
    });
}

/// Sent from the UI thread into the running audio callback. Applied at
/// the top of each buffer (not per-frame — up to one buffer's worth of
/// latency, a few milliseconds, which is imperceptible for a UI edit).
enum EngineMessage {
    /// Replaces the content the scheduler plays from — pushed on every
    /// step/volume/pan/mute/solo/channel-list edit so changes take effect
    /// immediately without interrupting playback position.
    UpdateContent { channels: Vec<ChannelVoiceData>, pattern_length_steps: u32, steps_per_bar: u32 },
    /// A one-shot outside the scheduler, for click-to-audition. Plays
    /// regardless of transport state.
    Preview { sample: Arc<SampleBuffer>, volume: f32, pan: f32 },
    /// A live-held note (QWERTY "typing keyboard to piano" key-down):
    /// starts one or more voices (`trigger_live_note`) that sustain until
    /// the matching `LiveNoteOff` arrives. `instrument` is `Some` when the
    /// channel has Bloom on with a preset/shape to apply (resolved on the
    /// UI thread, same `build_instrument_voice_data` a pattern/song
    /// snapshot already uses); `sample` alone (no `instrument`) is the
    /// pre-Bloom plain-sample path. Also releases any existing voice
    /// already holding `pitch` first — only a defensive retrigger guard
    /// (the UI side already ignores a key that's already down), not a
    /// path this is expected to normally hit.
    LiveNoteOn { pitch: i32, sample: Option<Arc<SampleBuffer>>, instrument: Option<InstrumentVoiceData>, volume: f32, pan: f32 },
    /// Key-up for a note started by `LiveNoteOn` — starts that voice's
    /// release stage rather than cutting it instantly.
    LiveNoteOff { pitch: i32 },
    /// Replaces the Playlist's song-mode schedule. Pushed on every project
    /// edit alongside `UpdateContent` (patterns, placements, channel
    /// content can all affect it), same reasoning as that variant.
    UpdateSongContent { placements: Vec<SongPlacementVoiceData>, clips: Vec<ClipVoiceData>, song_length_steps: u32 },
    /// Replaces the mixer-bus list + Master volume. Applies to both
    /// pattern and song mode identically, so it's pushed independently of
    /// either rather than duplicated into both snapshot kinds.
    UpdateMixer { buses: Vec<MixerBusVoiceData>, master_volume: f32 },
}

/// Owns a *persistent* `cpal` output stream (built once, alive for the
/// engine's whole life) plus the cross-thread playback state the UI
/// thread can read/write without ever taking a lock the audio thread
/// (real-time, must never block) could also be holding. Kept alive even
/// while stopped so click-to-audition previews work regardless of
/// transport state, and so play/stop never pays a device-reopen cost —
/// cheaper than Stage 3's original rebuild-per-play design, which this
/// replaced once Channel Rack needed previews to work while stopped too.
pub struct AudioEngine {
    _stream: cpal::Stream,
    sender: mpsc::Sender<EngineMessage>,
    state: Arc<PlaybackState>,
    meter: Arc<MeterState>,
    /// "System audio" monitor source — see `system_capture.rs`. A
    /// separate `MeterState` from `meter` (which only ever reflects this
    /// engine's own mix), started/stopped by `{start,stop}_
    /// system_capture` in response to the toolbar's monitor-source
    /// toggle, not running by default.
    system_meter: Arc<MeterState>,
    system_capture: Mutex<Option<SystemCapture>>,
    system_error: Mutex<Option<String>>,
}

/// Picks the `(StreamConfig, SampleFormat)` to open the device with, by
/// actually probing: build (and immediately drop) a throwaway output
/// stream for each candidate until one succeeds. We can't rely on
/// `supported_output_configs()` to tell us up front — on some Windows
/// WASAPI drivers, its own internal check of the device's default mix
/// format fails outright ("Could not determine support for default
/// `WAVEFORMATEX`"), even though `build_output_stream` happily accepts
/// a plain config for the very same device. `default_output_config()`
/// itself doesn't do that check, so its config/format are always tried
/// first — on Linux this succeeds immediately and the probe is a
/// single cheap open+drop. If the device's own default format isn't
/// accepted either (observed on some Windows drivers), we also try
/// common sample formats besides F32, since a handful of drivers only
/// accept shared-mode streams in an integer format.
fn select_output_config(device: &cpal::Device) -> Result<(cpal::StreamConfig, cpal::SampleFormat), String> {
    let default_config = device.default_output_config().map_err(|e| e.to_string())?;
    eprintln!(
        "[audio] device {:?}, default config: {:?}ch @ {}Hz, {:?}",
        device.name().unwrap_or_else(|_| "<unknown>".to_string()),
        default_config.channels(),
        default_config.sample_rate().0,
        default_config.sample_format(),
    );
    let default_format = default_config.sample_format();
    let default_stream_config: cpal::StreamConfig = default_config.into();

    let mut configs = vec![default_stream_config.clone()];
    for &channels in &[default_stream_config.channels, 2, 1] {
        for &rate in &[default_stream_config.sample_rate.0, 48_000, 44_100] {
            let candidate = cpal::StreamConfig { channels, sample_rate: cpal::SampleRate(rate), buffer_size: cpal::BufferSize::Default };
            if !configs.contains(&candidate) {
                configs.push(candidate);
            }
        }
    }

    let mut formats = vec![default_format];
    for &fmt in &[cpal::SampleFormat::F32, cpal::SampleFormat::I16, cpal::SampleFormat::U16, cpal::SampleFormat::I32] {
        if !formats.contains(&fmt) {
            formats.push(fmt);
        }
    }

    let mut last_err = String::new();
    for format in &formats {
        for config in &configs {
            match probe_output_stream(device, config, *format) {
                Ok(_) => return Ok((config.clone(), *format)),
                Err(e) => {
                    last_err = format!("{format:?} {}ch@{}Hz: {e}", config.channels, config.sample_rate.0);
                    eprintln!("[audio] probe failed: {last_err}");
                }
            }
        }
    }

    Err(format!("no output stream configuration the device would accept (last attempt: {last_err})"))
}

fn probe_output_stream(device: &cpal::Device, config: &cpal::StreamConfig, format: cpal::SampleFormat) -> Result<cpal::Stream, cpal::BuildStreamError> {
    match format {
        cpal::SampleFormat::F32 => device.build_output_stream(config, |_: &mut [f32], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        cpal::SampleFormat::I16 => device.build_output_stream(config, |_: &mut [i16], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        cpal::SampleFormat::U16 => device.build_output_stream(config, |_: &mut [u16], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        cpal::SampleFormat::I32 => device.build_output_stream(config, |_: &mut [i32], _: &cpal::OutputCallbackInfo| {}, |_| {}, None),
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    }
}

/// Builds the real output stream for whichever `(config, format)`
/// `select_output_config` settled on. `render` fills one callback's
/// worth of interleaved f32 samples; for any format besides F32 those
/// get converted into a same-length scratch-to-output pass so the
/// mixing/scheduling logic in `render` only ever has to deal with f32.
fn build_output_stream_for(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    format: cpal::SampleFormat,
    mut render: impl FnMut(&mut [f32]) + Send + 'static,
    error_callback: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, cpal::BuildStreamError> {
    fn converting<T: cpal::SizedSample + cpal::FromSample<f32>>(
        device: &cpal::Device,
        config: &cpal::StreamConfig,
        mut render: impl FnMut(&mut [f32]) + Send + 'static,
        error_callback: impl FnMut(cpal::StreamError) + Send + 'static,
    ) -> Result<cpal::Stream, cpal::BuildStreamError> {
        let mut scratch: Vec<f32> = Vec::new();
        device.build_output_stream(
            config,
            move |data: &mut [T], _: &cpal::OutputCallbackInfo| {
                scratch.resize(data.len(), 0.0);
                render(&mut scratch);
                for (out, &sample) in data.iter_mut().zip(scratch.iter()) {
                    *out = T::from_sample(sample);
                }
            },
            error_callback,
            None,
        )
    }

    match format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| render(data),
            error_callback,
            None,
        ),
        cpal::SampleFormat::I16 => converting::<i16>(device, config, render, error_callback),
        cpal::SampleFormat::U16 => converting::<u16>(device, config, render, error_callback),
        cpal::SampleFormat::I32 => converting::<i32>(device, config, render, error_callback),
        _ => Err(cpal::BuildStreamError::StreamConfigNotSupported),
    }
}

impl AudioEngine {
    pub fn new() -> Result<Self, String> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or_else(|| "no default audio output device".to_string())?;
        let (config, sample_format) = select_output_config(&device)?;
        let out_sample_rate = config.sample_rate.0;
        let out_channels = config.channels as usize;

        let state = Arc::new(PlaybackState {
            playing: AtomicBool::new(false),
            bpm_centibeats: AtomicU32::new(12000),
            samples_played: AtomicU64::new(0),
            sample_rate: AtomicU32::new(out_sample_rate),
            pattern_length_steps: AtomicU32::new(16),
            song_mode: AtomicBool::new(false),
            song_length_steps: AtomicU32::new(16),
            metronome: AtomicBool::new(false),
        });

        let meter = Arc::new(MeterState::new());

        // One quiet regular click and one louder, higher-pitched accent —
        // distinguished by pitch/volume rather than a second recorded
        // sample, since both are synthesized (see `synth_click`).
        let click_sample = synth_click(out_sample_rate, 1500.0);
        let accent_sample = synth_click(out_sample_rate, 2200.0);

        let (sender, receiver) = mpsc::channel::<EngineMessage>();
        let callback_state = state.clone();
        let callback_meter = meter.clone();
        let mut channels: Vec<ChannelVoiceData> = Vec::new();
        let mut pattern_length_steps: i64 = 16;
        let mut steps_per_bar: i64 = 16;
        let mut song_placements: Vec<SongPlacementVoiceData> = Vec::new();
        let mut song_clips: Vec<ClipVoiceData> = Vec::new();
        let mut song_length_steps: i64 = 16;
        let mut voices: Vec<Voice> = Vec::new();
        let mut last_triggered_step: i64 = -1;
        // `instrument::xorshift_rand01`'s running seed — Bloom's
        // `lorand`/`hirand` random-layer draw, one advance per instrument
        // note triggered. Never 0 (xorshift64 stalls at a 0 seed).
        let mut rand_state: u64 = 0x2545_f491_4f6c_dd1d;
        let mut buses: Vec<MixerBusVoiceData> = Vec::new();
        let mut master_volume: f32 = 1.0;
        // Per-bus accumulators for one output sample-frame; index
        // `buses.len()` is reserved for Master. Resized only when `buses`
        // changes (on an `UpdateMixer` message), zeroed every frame —
        // no per-sample allocation.
        let mut bus_l: Vec<f32> = vec![0.0];
        let mut bus_r: Vec<f32> = vec![0.0];
        // One `ChannelFx` per Bloom channel id that's ever had an insert
        // effect enabled — inserted lazily, kept alive for the engine's
        // whole life afterwards (even once every effect on that channel
        // gets switched back off) so a delay/reverb tail already ringing
        // out never gets silently reset by an unrelated settings edit.
        let mut channel_fx: HashMap<u32, ChannelFx> = HashMap::new();
        // This frame's per-channel accumulator for any voice whose
        // channel has effects enabled (`Voice::effects`) — cleared every
        // frame, reused across frames (no per-frame allocation once
        // warmed up). Tiny by construction: only as many entries as
        // distinct fx-enabled channels have a voice ringing *this* frame,
        // so a linear scan to find/insert a channel's entry is cheaper
        // than hashing for the common case of zero or one.
        let mut fx_accum: Vec<(u32, u32, f32, f32, Arc<EffectsSettings>)> = Vec::new();

        let stream = build_output_stream_for(
            &device,
            &config,
            sample_format,
            move |data: &mut [f32]| {
                    for msg in receiver.try_iter() {
                        match msg {
                            EngineMessage::UpdateContent {
                                channels: new_channels,
                                pattern_length_steps: new_len,
                                steps_per_bar: new_bar,
                            } => {
                                channels = new_channels;
                                pattern_length_steps = new_len.max(1) as i64;
                                steps_per_bar = new_bar.max(1) as i64;
                            }
                            EngineMessage::Preview { sample, volume, pan } => {
                                voices.push(Voice::new_plain(sample, 1.0, volume, pan, Envelope::ring(out_sample_rate), out_sample_rate, 0));
                            }
                            EngineMessage::LiveNoteOn { pitch, sample, instrument, volume, pan } => {
                                for v in voices.iter_mut() {
                                    if v.live_pitch == Some(pitch) {
                                        v.envelope.release(v.frames_played);
                                    }
                                }
                                trigger_live_note(pitch, sample, instrument, volume, pan, out_sample_rate, &mut voices, &mut rand_state);
                            }
                            EngineMessage::LiveNoteOff { pitch } => {
                                for v in voices.iter_mut() {
                                    if v.live_pitch == Some(pitch) {
                                        v.envelope.release(v.frames_played);
                                    }
                                }
                            }
                            EngineMessage::UpdateSongContent { placements, clips, song_length_steps: new_len } => {
                                song_placements = placements;
                                song_clips = clips;
                                song_length_steps = new_len.max(1) as i64;
                            }
                            EngineMessage::UpdateMixer { buses: new_buses, master_volume: new_master } => {
                                buses = new_buses;
                                master_volume = new_master;
                                bus_l = vec![0.0; buses.len() + 1];
                                bus_r = vec![0.0; buses.len() + 1];
                            }
                        }
                    }

                    for frame in data.chunks_mut(out_channels) {
                        if callback_state.playing.load(Ordering::Relaxed) {
                            let samples_played = callback_state.samples_played.fetch_add(1, Ordering::Relaxed);
                            let t = samples_played as f64 / out_sample_rate as f64;
                            let bpm = callback_state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
                            let steps_per_sec = bpm / 60.0 * 4.0;
                            let whole_step = (t * steps_per_sec).floor() as i64;
                            let is_new_step = whole_step != last_triggered_step;

                            // One click per quarter note (every 4 sixteenth
                            // steps, the fixed step convention everywhere
                            // else in this engine), accented on beat 1 of
                            // every bar — ticks on the absolute step clock
                            // so it stays steady across a pattern loop or a
                            // song-mode arrangement alike, independent of
                            // the mode-specific triggering below. Read
                            // before either branch below updates
                            // `last_triggered_step`, so it never
                            // double-fires on the same step.
                            if is_new_step && callback_state.metronome.load(Ordering::Relaxed) && whole_step >= 0 {
                                if whole_step % steps_per_bar == 0 {
                                    voices.push(Voice::new_plain(
                                        accent_sample.clone(),
                                        1.0,
                                        0.9,
                                        0.5,
                                        Envelope::ring(out_sample_rate),
                                        out_sample_rate,
                                        0,
                                    ));
                                } else if whole_step % 4 == 0 {
                                    voices.push(Voice::new_plain(
                                        click_sample.clone(),
                                        1.0,
                                        0.7,
                                        0.5,
                                        Envelope::ring(out_sample_rate),
                                        out_sample_rate,
                                        0,
                                    ));
                                }
                            }

                            if callback_state.song_mode.load(Ordering::Relaxed) {
                                // Song mode: play the arrangement once,
                                // stopping cleanly at the end rather than
                                // looping (matches the original's
                                // documented "stop-at-end" behavior).
                                if whole_step >= song_length_steps {
                                    callback_state.playing.store(false, Ordering::Relaxed);
                                } else if whole_step != last_triggered_step {
                                    last_triggered_step = whole_step;
                                    for placement in &song_placements {
                                        let start = placement.start_step as i64;
                                        let end = start + placement.length_steps as i64;
                                        if whole_step < start || whole_step >= end {
                                            continue;
                                        }
                                        let local_step = whole_step - start;
                                        for ch in &placement.channels {
                                            trigger_channel_step(ch, local_step, bpm, out_sample_rate, &mut voices, &mut rand_state);
                                        }
                                    }
                                    // Dragged-into-the-Playlist clips: a
                                    // plain one-shot the instant their
                                    // start step arrives, center-panned
                                    // straight to Master (no channel/
                                    // mixer-track identity of their own),
                                    // ringing out to its own natural
                                    // length rather than being cut at
                                    // `length_beats` — that field only
                                    // controls how much timeline space the
                                    // Playlist block reserves.
                                    for clip in &song_clips {
                                        if clip.start_step as i64 == whole_step {
                                            voices.push(Voice::new_plain(
                                                clip.sample.clone(),
                                                1.0,
                                                1.0,
                                                0.5,
                                                Envelope::ring(out_sample_rate),
                                                out_sample_rate,
                                                0,
                                            ));
                                        }
                                    }
                                }
                            } else if whole_step != last_triggered_step {
                                last_triggered_step = whole_step;
                                let pattern_step = whole_step.rem_euclid(pattern_length_steps);
                                for ch in &channels {
                                    trigger_channel_step(ch, pattern_step, bpm, out_sample_rate, &mut voices, &mut rand_state);
                                }
                            }
                        }

                        // Voices (scheduled or previewed) keep rendering
                        // regardless of transport state, so a preview
                        // click plays out even while stopped.
                        let master_idx = buses.len();
                        for x in bus_l.iter_mut() {
                            *x = 0.0;
                        }
                        for x in bus_r.iter_mut() {
                            *x = 0.0;
                        }
                        fx_accum.clear();
                        voices.retain_mut(|v| {
                            let mut l = 0.0f32;
                            let mut r = 0.0f32;
                            let alive = v.render(&mut l, &mut r);
                            match &v.effects {
                                // Bloom's own insert-effects chain is on
                                // for this voice's channel — route into
                                // this frame's per-channel accumulator
                                // instead of straight to its bus, so the
                                // whole channel's voices get summed
                                // *before* the effects chain runs once on
                                // the result (not once per voice).
                                Some(effects) => match fx_accum.iter_mut().find(|e| e.0 == v.channel_id) {
                                    Some(entry) => {
                                        entry.2 += l;
                                        entry.3 += r;
                                    }
                                    None => fx_accum.push((v.channel_id, v.bus, l, r, effects.clone())),
                                },
                                None => {
                                    let idx = bus_index(&buses, v.bus, master_idx);
                                    bus_l[idx] += l;
                                    bus_r[idx] += r;
                                }
                            }
                            alive
                        });
                        for (channel_id, bus, l, r, effects) in fx_accum.drain(..) {
                            let fx = channel_fx.entry(channel_id).or_insert_with(|| ChannelFx::new(out_sample_rate));
                            let (l, r) = fx.process(l, r, &effects, out_sample_rate);
                            let idx = bus_index(&buses, bus, master_idx);
                            bus_l[idx] += l;
                            bus_r[idx] += r;
                        }

                        // Mix every non-Master bus's own volume/pan/mute
                        // down into Master — a channel routed straight to
                        // Master (`bus == 0`, the default) already landed
                        // in `master_idx` above and skips this entirely,
                        // so only an explicitly-routed channel's sound is
                        // affected by its bus's controls, independent of
                        // the channel's own volume/pan/mute.
                        for (i, bus) in buses.iter().enumerate() {
                            if bus.muted {
                                continue;
                            }
                            let bl = bus_l[i] * bus.volume;
                            let br = bus_r[i] * bus.volume;
                            // A balance control, not the channel-level
                            // equal-power pan above — the source here is
                            // already a stereo sub-mix, not a mono
                            // sample being positioned in the field.
                            let pan = bus.pan.clamp(0.0, 1.0);
                            let left_gain = 1.0 - (pan - 0.5).max(0.0) * 2.0;
                            let right_gain = 1.0 - (0.5 - pan).max(0.0) * 2.0;
                            bus_l[master_idx] += bl * left_gain;
                            bus_r[master_idx] += br * right_gain;
                        }

                        // Soft clip rather than a hard clamp, so a loud
                        // mix compresses gracefully instead of crackling.
                        let mix_l = (bus_l[master_idx] * master_volume).tanh();
                        let mix_r = (bus_r[master_idx] * master_volume).tanh();
                        callback_meter.push_frame(mix_l, mix_r);

                        match frame.len() {
                            1 => frame[0] = (mix_l + mix_r) * 0.5,
                            _ => {
                                for (i, s) in frame.iter_mut().enumerate() {
                                    *s = if i % 2 == 0 { mix_l } else { mix_r };
                                }
                            }
                        }
                    }
            },
            |err| eprintln!("[audio] stream error: {err}"),
        )
        .map_err(|e| e.to_string())?;
        stream.play().map_err(|e| e.to_string())?;

        let system_meter = Arc::new(MeterState::new());
        spawn_spectrum_worker(meter.clone());
        spawn_spectrum_worker(system_meter.clone());

        Ok(Self {
            _stream: stream,
            sender,
            state,
            meter,
            system_meter,
            system_capture: Mutex::new(None),
            system_error: Mutex::new(None),
        })
    }

    pub fn is_playing(&self) -> bool {
        self.state.playing.load(Ordering::Relaxed)
    }

    pub fn set_bpm(&self, bpm: f64) {
        self.state.bpm_centibeats.store((bpm * 100.0).round() as u32, Ordering::Relaxed);
    }

    /// (L, R) max `|sample|` since the last call — see
    /// `MeterState::take_frame_peak`. Call once per UI frame; the caller
    /// (`toolbar::ToolbarState`) applies its own attack/release envelope
    /// on top, at render cadence.
    pub fn peak_levels(&self) -> (f32, f32) {
        self.meter.take_frame_peak()
    }

    /// The toolbar oscilloscope's most recent window of the master mix,
    /// oldest sample first — the same raw, non-decimated buffer the
    /// spectrum analyzer reads, so the oscilloscope renders at full
    /// sample-rate resolution.
    pub fn scope_snapshot(&self) -> Vec<f32> {
        self.meter.fft_snapshot()
    }

    /// The toolbar XY oscilloscope's most recent `(l, r)` sample pairs,
    /// oldest first, index-aligned with `scope_snapshot`.
    pub fn xy_snapshot(&self) -> (Vec<f32>, Vec<f32>) {
        self.meter.xy_snapshot()
    }

    /// The toolbar spectrum analyzer's most recent already-binned
    /// magnitudes (`SPECTRUM_BARS` long), produced by a background thread
    /// — see `spawn_spectrum_worker`. Cheap to call every render.
    pub fn spectrum_bins(&self) -> Vec<f32> {
        self.meter.spectrum_bins_snapshot()
    }

    /// Starts "System audio" capture (see `system_capture.rs`) if it
    /// isn't already running. Replaces any previous failure recorded in
    /// `system_capture_error` with the result of this attempt.
    pub fn start_system_capture(&self) {
        let mut capture = self.system_capture.lock().unwrap();
        if capture.is_some() {
            return;
        }
        match SystemCapture::start(self.system_meter.clone()) {
            Ok(c) => {
                *capture = Some(c);
                *self.system_error.lock().unwrap() = None;
            }
            Err(e) => *self.system_error.lock().unwrap() = Some(e),
        }
    }

    /// Stops "System audio" capture (dropping it kills the `pw-record`
    /// child process) and clears any recorded error.
    pub fn stop_system_capture(&self) {
        *self.system_capture.lock().unwrap() = None;
        *self.system_error.lock().unwrap() = None;
    }

    pub fn system_peak_levels(&self) -> (f32, f32) {
        self.system_meter.take_frame_peak()
    }

    pub fn system_scope_snapshot(&self) -> Vec<f32> {
        self.system_meter.fft_snapshot()
    }

    pub fn system_xy_snapshot(&self) -> (Vec<f32>, Vec<f32>) {
        self.system_meter.xy_snapshot()
    }

    pub fn system_spectrum_bins(&self) -> Vec<f32> {
        self.system_meter.spectrum_bins_snapshot()
    }

    /// Why `start_system_capture` last failed, if it did — e.g. PipeWire's
    /// CLI tools aren't on `PATH`. `None` once capture is running (or
    /// before it's ever been attempted).
    pub fn system_capture_error(&self) -> Option<String> {
        self.system_error.lock().unwrap().clone()
    }

    /// Continuous (non-floored) step position within the loop, suitable
    /// for driving a smooth playhead (Channel Rack's step highlight).
    pub fn current_step(&self) -> f64 {
        let sr = self.state.sample_rate.load(Ordering::Relaxed).max(1) as f64;
        let bpm = self.state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
        let samples = self.state.samples_played.load(Ordering::Relaxed) as f64;
        let len = self.state.pattern_length_steps.load(Ordering::Relaxed).max(1) as f64;
        let steps_per_sec = bpm / 60.0 * 4.0;
        (samples / sr * steps_per_sec).rem_euclid(len)
    }

    /// Pushes new content for the scheduler to play from — call on every
    /// edit (step toggle, volume/pan, mute/solo, add/remove channel).
    /// Does not touch transport state, so playback position continues
    /// uninterrupted while content changes under it.
    pub fn set_content(&self, snapshot: PlaybackSnapshot) {
        self.state.pattern_length_steps.store(snapshot.pattern_length_steps.max(1), Ordering::Relaxed);
        let _ = self.sender.send(EngineMessage::UpdateContent {
            channels: snapshot.channels,
            pattern_length_steps: snapshot.pattern_length_steps,
            steps_per_bar: snapshot.steps_per_bar,
        });
    }

    /// Toolbar's metronome toggle. Takes effect on the very next scheduled
    /// step, no restart needed — same live-flag convention as `set_bpm`.
    pub fn set_metronome(&self, enabled: bool) {
        self.state.metronome.store(enabled, Ordering::Relaxed);
    }

    pub fn play(&self, bpm: f64) {
        self.state.bpm_centibeats.store((bpm * 100.0).round() as u32, Ordering::Relaxed);
        self.state.samples_played.store(0, Ordering::Relaxed);
        self.state.playing.store(true, Ordering::Relaxed);
    }

    /// Cheap by design: no device stream is torn down, just an atomic
    /// flip — the stream itself lives for the engine's whole lifetime.
    pub fn stop(&self) {
        self.state.playing.store(false, Ordering::Relaxed);
    }

    /// A one-shot outside the scheduler, for click-to-audition. Plays
    /// regardless of whether the transport is running.
    pub fn preview(&self, sample: Arc<SampleBuffer>, volume: f32, pan: f32) {
        let _ = self.sender.send(EngineMessage::Preview { sample, volume, pan });
    }

    /// QWERTY "typing keyboard to piano" (or future MIDI) key-down:
    /// starts a note at `pitch` that sustains until `note_off` with the
    /// same `pitch` arrives. `instrument` carries a Bloom channel's
    /// resolved preset/settings (`build_instrument_voice_data`, called by
    /// the caller on the UI thread) so a live-held note gets the same
    /// preset regions/envelope/filter shaping a Piano-Roll note already
    /// does — `None` falls back to the plain-sample path.
    pub fn note_on(&self, pitch: i32, sample: Option<Arc<SampleBuffer>>, instrument: Option<InstrumentVoiceData>, volume: f32, pan: f32) {
        let _ = self.sender.send(EngineMessage::LiveNoteOn { pitch, sample, instrument, volume, pan });
    }

    /// Key-up for a note started by `note_on`.
    pub fn note_off(&self, pitch: i32) {
        let _ = self.sender.send(EngineMessage::LiveNoteOff { pitch });
    }

    /// Pushes a fresh song-mode schedule — call on every edit that could
    /// affect it (placements, patterns, or any channel content), same
    /// "always push, let the callback hold the latest" convention as
    /// `set_content`.
    pub fn set_song_content(&self, snapshot: SongSnapshot) {
        self.state.song_length_steps.store(snapshot.song_length_steps.max(1), Ordering::Relaxed);
        let _ = self.sender.send(EngineMessage::UpdateSongContent {
            placements: snapshot.placements,
            clips: snapshot.clips,
            song_length_steps: snapshot.song_length_steps,
        });
    }

    /// Pushes a fresh mixer-bus list + Master volume — call on every edit
    /// that could affect it (a bus's own volume/pan/mute/solo, adding/
    /// removing a bus, or a channel's routing).
    pub fn set_mixer(&self, buses: Vec<MixerBusVoiceData>, master_volume: f32) {
        let _ = self.sender.send(EngineMessage::UpdateMixer { buses, master_volume });
    }

    /// Selects which mode `play()` starts in. Independent of `playing` —
    /// can be toggled whether the transport is running or stopped; if it's
    /// running, the caller is responsible for restarting it (stop + play)
    /// so the switch takes effect immediately rather than on the next
    /// manual play, mirroring the original's "flipping the toggle while
    /// playing restarts in the new mode" behavior.
    pub fn set_song_mode(&self, enabled: bool) {
        self.state.song_mode.store(enabled, Ordering::Relaxed);
    }

    pub fn is_song_mode(&self) -> bool {
        self.state.song_mode.load(Ordering::Relaxed)
    }

    /// Continuous, unwrapped step position since the transport started —
    /// the Song-mode equivalent of `current_step()`'s wrapped pattern
    /// position, for the Playlist's playhead.
    pub fn song_step(&self) -> f64 {
        let sr = self.state.sample_rate.load(Ordering::Relaxed).max(1) as f64;
        let bpm = self.state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
        let samples = self.state.samples_played.load(Ordering::Relaxed) as f64;
        let steps_per_sec = bpm / 60.0 * 4.0;
        samples / sr * steps_per_sec
    }

    /// Jumps the transport clock to `step` — the Playlist ruler's
    /// click-to-seek. Works whether playing or stopped (the scheduler
    /// picks up the new position on its very next frame either way, since
    /// it only ever reads `samples_played` fresh); has no lasting effect
    /// if stopped, though, since `play()` always resets to step 0.
    pub fn seek_to_step(&self, step: f64) {
        let sr = self.state.sample_rate.load(Ordering::Relaxed).max(1) as f64;
        let bpm = self.state.bpm_centibeats.load(Ordering::Relaxed) as f64 / 100.0;
        let steps_per_sec = bpm / 60.0 * 4.0;
        let samples = (step.max(0.0) / steps_per_sec * sr).round() as u64;
        self.state.samples_played.store(samples, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod song_snapshot_tests {
    use super::*;
    use crate::project::{Pattern, Placement, ProjectFile};

    #[test]
    fn an_empty_arrangement_is_one_bar_long() {
        let project = ProjectFile::default();
        let snapshot = build_song_snapshot(&project, &HashMap::new());
        assert_eq!(snapshot.song_length_steps, 16);
        assert!(snapshot.placements.is_empty());
    }

    #[test]
    fn placement_steps_come_from_the_pattern_not_a_manual_length() {
        let mut project = ProjectFile::default();
        project.patterns.items.push(Pattern { id: 2, name: "B".to_string(), length_beats: 4.0, color: 0 });
        project.placements.items.push(Placement { id: 1, pattern_id: 2, track_id: 0, start_beat: 4.0, sample_path: String::new(), length_beats: 0.0 });

        let snapshot = build_song_snapshot(&project, &HashMap::new());
        assert_eq!(snapshot.placements.len(), 1);
        assert_eq!(snapshot.placements[0].start_step, 16);
        assert_eq!(snapshot.placements[0].length_steps, 16);
        // End step 32 is already a whole-bar boundary at 16 steps/bar.
        assert_eq!(snapshot.song_length_steps, 32);
    }

    #[test]
    fn song_length_rounds_up_to_a_whole_bar() {
        let mut project = ProjectFile::default();
        // Default pattern 1 is 4 beats (16 steps); starting at beat 1
        // makes the arrangement end mid-bar (step 20), which must round
        // up to the next whole bar (32), not truncate to 16.
        project.placements.items.push(Placement { id: 1, pattern_id: 1, track_id: 0, start_beat: 1.0, sample_path: String::new(), length_beats: 0.0 });

        let snapshot = build_song_snapshot(&project, &HashMap::new());
        assert_eq!(snapshot.song_length_steps, 32);
    }

    #[test]
    fn placement_length_skips_the_pattern_s_trailing_spare_bar() {
        use crate::project::{Note, PatternContentEntry};

        let mut project = ProjectFile::default();
        // Pattern's own stored length is 3 bars (2 content + 1 spare,
        // same shape `ChannelRack::sync_pattern_length` leaves behind),
        // but its one note only reaches bar 2 — the placement should
        // only occupy 2 bars (32 steps), not the padded 3 (48).
        project.patterns.items.push(Pattern { id: 2, name: "B".to_string(), length_beats: 12.0, color: 0 });
        project.content.items.push(PatternContentEntry {
            pattern_id: 2,
            channel_id: 1,
            notes: vec![Note { id: 1, pitch: 60, start: 18.0, length: 2.0, velocity: 1.0, ..Default::default() }],
            ..Default::default()
        });
        project.placements.items.push(Placement { id: 1, pattern_id: 2, track_id: 0, start_beat: 0.0, sample_path: String::new(), length_beats: 0.0 });

        let snapshot = build_song_snapshot(&project, &HashMap::new());
        assert_eq!(snapshot.placements[0].length_steps, 32);
    }
}

#[cfg(test)]
mod pattern_snapshot_tests {
    use super::*;
    use crate::project::{Note, PatternContentEntry, ProjectFile};

    #[test]
    fn an_empty_pattern_loops_one_bar_not_its_nominal_length() {
        // Default pattern 1 is already 4 beats (16 steps = 1 bar) with no
        // notes, so this just pins the "zero content -> 1 bar, never 0"
        // floor rather than exercising a shrink.
        let project = ProjectFile::default();
        let snapshot = build_snapshot(&project, &HashMap::new()).unwrap();
        assert_eq!(snapshot.pattern_length_steps, 16);
    }

    #[test]
    fn playback_length_follows_content_not_the_padded_editing_length() {
        // A note ending at step 20 (mid-way through the pattern's 2nd
        // bar) needs 2 bars of content, even while `sync_pattern_length`
        // would keep the pattern's own stored `length_beats` at 3 bars (2
        // content + 1 spare) for editing — the engine should loop after 2
        // bars (32 steps), not 3 (48).
        let mut project = ProjectFile::default();
        project.patterns.items[0].length_beats = 12.0; // 3 bars @ 4 beats/bar
        project.content.items.push(PatternContentEntry {
            pattern_id: 1,
            channel_id: 1,
            notes: vec![Note { id: 1, pitch: 60, start: 18.0, length: 2.0, velocity: 1.0, ..Default::default() }],
            ..Default::default()
        });

        let snapshot = build_snapshot(&project, &HashMap::new()).unwrap();
        assert_eq!(snapshot.pattern_length_steps, 32);
    }
}

#[cfg(test)]
mod spectrum_tests {
    use super::*;

    /// A synthetic signal, not a live capture — unlike `pw-record`'s own
    /// round trip (checked interactively while building this, not as a
    /// committed test: a live loopback capture on this machine showed
    /// real low-frequency content *alongside* the test tone, which is a
    /// property of this machine's audio chain, not something either this
    /// function or that test could fix), this isolates `spectrum_
    /// magnitude`'s own math from anything the audio chain might do.
    #[test]
    fn spectrum_magnitude_peaks_near_the_right_bin() {
        let rate = 44_100.0f32;
        let freq = 440.0f32;
        let samples: Vec<f32> = (0..FFT_LEN).map(|i| (2.0 * std::f32::consts::PI * freq * i as f32 / rate).sin()).collect();
        let mut planner = rustfft::FftPlanner::new();
        let fft = planner.plan_fft_forward(FFT_LEN);
        let mags = spectrum_magnitude(&samples, fft.as_ref());

        let (peak_bin, _) = mags.iter().enumerate().fold((0, 0.0f32), |acc, (i, &m)| if m > acc.1 { (i, m) } else { acc });
        let bin_hz = rate / FFT_LEN as f32;
        let peak_hz = peak_bin as f32 * bin_hz;
        assert!((400.0..480.0).contains(&peak_hz), "expected the peak near 440Hz, got {peak_hz:.0}Hz");
    }

    #[test]
    fn bin_edge_is_monotonic_and_spans_the_full_bin_range() {
        let bins = 512;
        let mut prev = 0;
        for bar in 0..SPECTRUM_BARS {
            let edge = bin_edge(bar, SPECTRUM_BARS, bins);
            assert!(edge >= prev, "bin_edge should never go backwards (bar {bar}: {edge} < {prev})");
            prev = edge;
        }
        assert_eq!(bin_edge(SPECTRUM_BARS, SPECTRUM_BARS, bins), bins - 1, "the last edge should reach the top of the bin range");
    }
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

#[cfg(test)]
mod mixer_bus_tests {
    use super::*;
    use crate::project::{MixerTrack, ProjectFile};

    fn track(id: u32, muted: bool, soloed: bool) -> MixerTrack {
        MixerTrack { id, volume: 0.8, pan: 0.5, muted, soloed, routes_to: 0 }
    }

    #[test]
    fn an_explicit_mute_wins_even_if_nothing_else_is_soloed() {
        let mut project = ProjectFile::default();
        project.mixer_tracks.items.push(track(1, true, false));
        let (buses, _) = build_mixer_buses(&project);
        assert!(buses[0].muted);
    }

    #[test]
    fn soloing_one_track_silences_the_others_even_if_unmuted() {
        let mut project = ProjectFile::default();
        project.mixer_tracks.items.push(track(1, false, false));
        project.mixer_tracks.items.push(track(2, false, true));
        let (buses, _) = build_mixer_buses(&project);
        assert!(buses[0].muted, "track 1 isn't soloed and another track is, so it should be silenced");
        assert!(!buses[1].muted, "the soloed track itself must stay audible");
    }

    #[test]
    fn an_unknown_or_zero_bus_id_falls_back_to_master() {
        let mut project = ProjectFile::default();
        project.mixer_tracks.items.push(track(1, false, false));
        let (buses, _) = build_mixer_buses(&project);
        let master_idx = buses.len();
        assert_eq!(bus_index(&buses, 0, master_idx), master_idx);
        assert_eq!(bus_index(&buses, 99, master_idx), master_idx, "a removed/unknown bus id must not panic or alias another bus");
        assert_eq!(bus_index(&buses, 1, master_idx), 0);
    }
}
