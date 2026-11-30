//! Audio-thread-ready snapshots built from `ProjectFile` on the UI thread:
//! `build_snapshot` (pattern mode), `build_song_snapshot` (song mode), and
//! `build_mixer_buses` — see `audio::mod`'s own doc comment for why these
//! exist as a UI-thread build step rather than the callback reaching into
//! the project model directly.

use std::collections::HashMap;
use std::sync::Arc;

use crate::instrument::{self, InstrumentSettings, SfzInstrument};
use crate::project::{Channel, Note, ProjectFile};

use super::sample::SampleBuffer;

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
mod mixer_bus_tests {
    use super::*;
    use crate::audio::voice::bus_index;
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
