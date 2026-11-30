//! Channel Rack: a vertical list of channels, each with a sample slot, a
//! 16-step sequencer row, pan/volume dials, and mute/solo — wired live to
//! the Stage 2 project model and the Stage 3/4 audio engine. Layout and
//! interaction model ported from Allodium-tauri's own `ChannelRack.svelte`
//! + `ChannelRow.svelte` (see `docs/stage-04-channel-rack.md` for the
//! Stage 4 baseline this builds on).
//!
//! Split by concern rather than kept as one file:
//! - `engine.rs` — thin proxies to `AudioEngine` (playback/transport/
//!   metering).
//! - `patterns.rs` — channel/pattern/placement bookkeeping the Piano
//!   Roll and Playlist read.
//! - `mixer_bus.rs` — mixer-track bookkeeping the Mixer panel reads.
//! - `header.rs` / `row.rs` / `footer.rs` — the three pieces of UI this
//!   view actually draws.
//! - `drag.rs` — the one drag-tracking slot every click-and-drag control
//!   here shares.
//!
//! This file itself keeps only shared state, the handful of methods that
//! don't cleanly belong to one of those (`new`, `push_snapshot`, `save`,
//! `content_for`, `audition`, `add_channel`, `toggle_play`), and the
//! `Render` impl that stitches header/rows/footer together. The
//! `dial`/`scroll_field`/`icon_toggle` controls those UI files build with
//! are themselves in `crate::widgets`, not duplicated per call site.
//!
//! Deliberately **not** ported from the original: the file-picker-based
//! channel creation ("+ Channel" now always creates an empty channel; the
//! only way to give it a sound is dragging a sample onto it from the File
//! Browser), the original's manual `Add steps…`/`Trim steps` menu items
//! (the step row's length instead tracks the selected pattern's own
//! `length_beats` live, and grows itself by one bar once a step in its
//! current last bar is used — see `ChannelRack::ensure_spare_bar`), the
//! mini note-roll row preview for note-based channels, and the plugin/
//! MIDI-out sections of the row context menu (no plugin system in this
//! rewrite). Several header toggles (loop start, loop
//! mode, graph editor, piano-roll overview, the options dropdown, the
//! filter dropdown) are carried over as the same **cosmetic, no-op**
//! controls they already are in the original — confirmed against its own
//! source, not a corner cut on this rewrite's part.

mod drag;
mod engine;
mod footer;
mod header;
mod mixer_bus;
mod patterns;
mod row;

use std::collections::HashSet;
use std::sync::Arc;

use gpui::component::input::{InputEvent, InputState};
use gpui::component::scroll::ScrollableElement;
use gpui::{Context, Entity, EventEmitter, IntoElement, Render, Window, prelude::*};

use crate::audio::{self, AudioEngine, SampleBuffer};
use crate::instrument::{self, InstrumentSettings};
use crate::plugin;
use crate::project::{self, Channel, PatternContentEntry, ProjectFile};

use drag::ActiveDrag;

/// Emitted for anything outside the Channel Rack that needs to react to
/// it — today just a dial's hover info, relayed by `AppShell` into the
/// toolbar's own hover-info readout (`ToolbarState::hover`), the same
/// sink every other hoverable control in the app already reports to.
pub enum ChannelRackEvent {
    HoverInfo(&'static str, String),
    /// "Open in Piano Roll" (row context menu) and double-clicking a
    /// row's sample box both call `select_channel` to pick which
    /// channel's notes the Piano Roll shows — but that alone doesn't
    /// raise or un-close the Piano Roll's own floating panel if it's
    /// behind another one or closed, so `AppShell` (the only thing that
    /// knows panel z-order/open state) needs its own signal to do that
    /// part.
    OpenPianoRoll,
    /// A row's "Plugins" menu or sample-box double-click wants `channel_id`'s
    /// Bloom window open and raised — only `AppShell` owns the floating-panel
    /// z-order/geometry Bloom's window now lives in (`PanelKind::Bloom`), same
    /// reasoning as `OpenPianoRoll`.
    OpenBloom(u32),
}

impl EventEmitter<ChannelRackEvent> for ChannelRack {}

const DIAL_SENSITIVITY: f32 = 150.0; // matches Allodium-tauri's Dial.svelte

#[derive(Clone, Copy, PartialEq, Eq)]
enum RackFilter {
    All,
    Unsorted,
}

pub struct ChannelRack {
    engine: Arc<AudioEngine>,
    /// Which `data/projects/<name>` folder `save`/the constructor's own
    /// `project::load_project` call read from — chosen in the startup
    /// project menu (`src/startup.rs`), not a hardcoded constant anymore.
    project_name: String,
    project: ProjectFile,
    samples: std::collections::HashMap<String, Arc<SampleBuffer>>,
    next_channel_id: u32,
    next_pattern_id: u32,
    next_placement_id: u32,
    next_mixer_track_id: u32,
    drag: Option<ActiveDrag>,
    /// Which channel's notes/content the Piano Roll currently shows — set
    /// by double-clicking a row's sample box or "Open in Piano Roll" in
    /// its context menu, same as the original's `onOpenPianoRoll`.
    selected_channel_id: Option<u32>,
    /// The row `.sel-btn` toggle's own selection set — ctrl/shift-click
    /// range semantics, matching `ChannelRack.svelte`'s `handleSelect`.
    /// Separate from `selected_channel_id`: in the original these are two
    /// unrelated concepts (bulk-select vs. "what the Piano Roll shows").
    multi_selected: HashSet<u32>,
    last_select_idx: Option<usize>,
    renaming_channel_id: Option<u32>,
    rename_input: Entity<InputState>,
    name_col_width: f32,
    // Header toggles below are cosmetic/local-only, same as in the
    // original — see this module's own top doc comment.
    loop_start: bool,
    filter: RackFilter,
    swing: f64,
    loop_mode: bool,
    graph_editor: bool,
    piano_roll_overview: bool,
    /// Bumped on every "Recolor randomly" so repeated clicks keep landing
    /// on different hues instead of recomputing the same one — this
    /// rewrite's stand-in for the original's real RNG (`randomColorfulHex`),
    /// without pulling in a `rand` dependency for one button.
    recolor_seed: u32,
    /// Which channels were soloed right before the last ctrl+click-to-solo
    /// overrode them — ctrl+clicking that same channel's mute button again
    /// un-solos it back to exactly this set instead of just clearing every
    /// solo, so a quick "let me hear just this one" doesn't lose whichever
    /// solo you had going before it. Cleared once restored; overwritten
    /// (not stacked) if you solo a different channel before reverting.
    pre_solo_state: Option<Vec<u32>>,
    /// The step sequencer's last-seen integer step and when it last
    /// changed, so each row can fade its fired step's flash out over
    /// wall-clock time rather than it just sitting lit for as long as the
    /// playhead happens to linger on that step.
    last_step_index: i64,
    last_step_change: std::time::Instant,
    /// Pitches currently held by a live note source (today: the
    /// toolbar's QWERTY "typing keyboard to piano" toggle, see
    /// `AppShell::on_qwerty_key_down`/`_up` in `toolbar.rs`) — read by
    /// the Piano Roll's `piano_keys` to glow the matching key rows,
    /// Allodium-tauri's `liveNotes.held` equivalent.
    held_pitches: HashSet<i32>,
    /// One shared horizontal `ScrollHandle` every row's step grid tracks
    /// (`row.rs`'s `render_row`) instead of each row owning its own — so
    /// scrolling any single row's steps moves them all in lockstep, the
    /// same way the whole rack scrolled together before vertical and
    /// horizontal scrolling were split onto separate elements.
    steps_scroll: gpui::ScrollHandle,
    /// Set while a step's own mousedown is actively painting a run of
    /// steps (`row.rs`'s drag-to-paint) and cleared on mouseup anywhere in
    /// the panel — gates the per-step `on_mouse_move` paint handler so it
    /// only fires for a drag that actually started on a step. Without it,
    /// an unrelated drag that happens to pass the pointer over the step
    /// grid with a button still held — e.g. resizing this very panel —
    /// would paint steps as a side effect, since a plain `MouseMoveEvent`
    /// can't otherwise tell "painting steps" apart from "some other drag,
    /// physically over the steps right now".
    painting_step: bool,
    /// File → Autosave (`toolbar::file_menu`) — on by default, matching
    /// this module's own prior behavior of writing to disk after every
    /// edit. See `save`/`save_now`'s own doc comments for what turning it
    /// off actually changes.
    autosave: bool,
    /// The Instrument window's own dial drags (`instrument_window.rs`) —
    /// a separate slot from `drag` above, which only ever fires from
    /// mouse events bubbling through *this* entity's own `Render` tree.
    /// The Instrument window is a `gpui::component::dialog::Dialog`, not
    /// a descendant of `ChannelRack`'s own rendered div — GPUI's dialog
    /// layer renders it as a window-level overlay instead — so its own
    /// mouse-move/up handlers (wired directly on its content div in
    /// `instrument_window::render`) drive this drag by calling back into
    /// `ChannelRack` through its `Entity` handle, independent of
    /// whatever `self.drag` is doing.
    instrument_drag: Option<crate::instrument_window::InstrumentParamDrag>,
    /// Channels whose Bloom window has its preset list collapsed —
    /// absent (the default) means expanded. FLEX keeps its own preset
    /// browser tucked away behind the name/arrows nav most of the time;
    /// this mirrors that without forcing it closed for every session.
    bloom_browser_collapsed: HashSet<u32>,
    /// One preset-search `InputState` per channel that has ever opened a
    /// Bloom window — created lazily (`bloom_search_input`) since this
    /// struct has no way to know ahead of time which channels will ever
    /// open one, unlike `rename_input`'s single always-present slot.
    bloom_search: std::collections::HashMap<u32, Entity<InputState>>,
}

impl ChannelRack {
    pub fn new(engine: Arc<AudioEngine>, project_name: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let project = project::load_project(&project_name).ok().flatten().unwrap_or_default();

        let mut samples = std::collections::HashMap::new();
        for ch in &project.channels.items {
            if !ch.sample_path.is_empty() {
                match audio::decode_sample(std::path::Path::new(&ch.sample_path)) {
                    Ok(buf) => {
                        samples.insert(ch.sample_path.clone(), buf);
                    }
                    Err(e) => eprintln!("[channel rack] couldn't load '{}': {e}", ch.sample_path),
                }
            }
            // A Bloom channel's preset region samples aren't `sample_path` —
            // `apply_preset` caches them the moment a preset is picked, but
            // that never runs again for a preset already saved from a prior
            // session, so a project loaded fresh needs the same caching done
            // here too, or every region hit silently finds nothing in
            // `self.samples` (`build_instrument_voice_data`'s own doc
            // comment) and the channel plays nothing at all.
            if ch.plugin == plugin::BLOOM_ID && ch.instrument.enabled && !ch.instrument.preset_path.is_empty() {
                if let Some(preset) = instrument::load_preset(&ch.instrument.preset_path) {
                    for sample_path in instrument::presets_samples(&preset) {
                        if samples.contains_key(&sample_path) {
                            continue;
                        }
                        match audio::decode_sample(std::path::Path::new(&sample_path)) {
                            Ok(buf) => {
                                samples.insert(sample_path, buf);
                            }
                            Err(e) => eprintln!("[channel rack] couldn't load preset region sample '{sample_path}': {e}"),
                        }
                    }
                }
            }
        }

        let next_channel_id = project.channels.items.iter().map(|c| c.id).max().unwrap_or(0) + 1;
        let next_pattern_id = project.patterns.items.iter().map(|p| p.id).max().unwrap_or(0) + 1;
        let next_placement_id = project.placements.items.iter().map(|p| p.id).max().unwrap_or(0) + 1;
        let next_mixer_track_id = project.mixer_tracks.items.iter().map(|t| t.id).max().unwrap_or(0) + 1;
        let selected_channel_id = project.channels.items.first().map(|c| c.id);

        let rename_input = cx.new(|cx| InputState::new(window, cx));
        cx.subscribe(&rename_input, |this: &mut Self, _input, event: &InputEvent, cx| match event {
            InputEvent::PressEnter { .. } | InputEvent::Blur => this.commit_rename(cx),
            _ => {}
        })
        .detach();

        let mut rack = Self {
            engine,
            project_name,
            project,
            samples,
            next_channel_id,
            next_pattern_id,
            next_placement_id,
            next_mixer_track_id,
            drag: None,
            selected_channel_id,
            multi_selected: HashSet::new(),
            last_select_idx: None,
            renaming_channel_id: None,
            rename_input,
            name_col_width: 140.0,
            loop_start: false,
            filter: RackFilter::All,
            swing: 0.0,
            loop_mode: false,
            graph_editor: false,
            piano_roll_overview: false,
            recolor_seed: 0,
            pre_solo_state: None,
            last_step_index: -1,
            last_step_change: std::time::Instant::now(),
            held_pitches: HashSet::new(),
            steps_scroll: gpui::ScrollHandle::new(),
            painting_step: false,
            autosave: true,
            instrument_drag: None,
            bloom_browser_collapsed: HashSet::new(),
            bloom_search: std::collections::HashMap::new(),
        };
        rack.push_snapshot();
        rack
    }

    fn push_snapshot(&mut self) {
        match audio::build_snapshot(&self.project, &self.samples) {
            Ok(snapshot) => self.engine.set_content(snapshot),
            Err(e) => eprintln!("[channel rack] couldn't build snapshot: {e}"),
        }
        self.engine.set_song_content(audio::build_song_snapshot(&self.project, &self.samples));
        let (buses, master_volume) = audio::build_mixer_buses(&self.project);
        self.engine.set_mixer(buses, master_volume);
    }

    /// Called after every mutating edit throughout this module and its
    /// submodules. Writes to disk only when `autosave` is on (File →
    /// Autosave, `toolbar::file_menu`) — with it off, edits stay in
    /// memory until `save_now` runs them through explicitly (File → Save,
    /// or quitting via File → Exit).
    fn save(&self) {
        if self.autosave {
            self.save_now();
        }
    }

    /// Writes to disk unconditionally, bypassing the `autosave` flag —
    /// File → Save's own handler, and the fallback this app's own exit
    /// path (`toolbar::file_menu`'s Exit item) runs so a session with
    /// autosave off still doesn't lose its last edits on quit.
    pub(crate) fn save_now(&self) {
        if let Err(e) = project::save_project(&self.project_name, &self.project) {
            eprintln!("[channel rack] save failed: {e}");
        }
    }

    pub(crate) fn autosave(&self) -> bool {
        self.autosave
    }

    pub(crate) fn set_autosave(&mut self, on: bool) {
        self.autosave = on;
        if on {
            // Catches up on whatever changed while it was off, rather
            // than silently leaving the on-disk file stale until the
            // next edit.
            self.save_now();
        }
    }

    fn content_for(&mut self, channel_id: u32) -> &mut PatternContentEntry {
        let pattern_id = self.project.selected_pattern_id;
        if !self.project.content.items.iter().any(|e| e.pattern_id == pattern_id && e.channel_id == channel_id) {
            self.project.content.items.push(PatternContentEntry {
                pattern_id,
                channel_id,
                steps: Vec::new(),
                notes: vec![],
            });
        }
        self.project
            .content
            .items
            .iter_mut()
            .find(|e| e.pattern_id == pattern_id && e.channel_id == channel_id)
            .unwrap()
    }

    /// Click-to-audition a channel's own sample box. Previously assumed
    /// every channel plays straight off `Channel::sample_path` — true
    /// before Bloom existed, but a Bloom channel playing a loaded preset
    /// has no sample of its own at all (`ChannelVoiceData::sample` is
    /// `None` for exactly that case — see its own doc comment), so this
    /// silently did nothing for one. Now resolves a preset's own regions
    /// (reference pitch C5/`project::STEP_PITCH`, full velocity) the same
    /// way the audio engine's own `trigger_instrument_note` would, and
    /// previews each one; a Bloom channel with no preset still falls
    /// back to its own sample, same as a plain channel.
    fn audition(&self, channel_id: u32) {
        let Some(ch) = self.project.channels.items.iter().find(|c| c.id == channel_id) else { return };
        if ch.plugin == plugin::BLOOM_ID && ch.instrument.enabled && !ch.instrument.preset_path.is_empty() {
            let Some(preset) = instrument::load_preset(&ch.instrument.preset_path) else { return };
            let shape = instrument::instrument_shape(&ch.instrument, Some(&preset));
            for hit in instrument::preset_hits(&preset, project::STEP_PITCH as f64, 1.0, &shape, 0.5) {
                let Some(sample) = self.samples.get(&hit.path) else { continue };
                let pan = (ch.pan as f32 + hit.pan as f32).clamp(0.0, 1.0);
                self.engine.preview(sample.clone(), ch.volume as f32 * hit.gain as f32, pan);
            }
            return;
        }
        let Some(sample) = self.samples.get(&ch.sample_path) else { return };
        self.engine.preview(sample.clone(), ch.volume as f32, ch.pan as f32);
    }

    /// The Piano Roll's keyboard-glow source — see `held_pitches`' own
    /// doc comment.
    pub fn held_pitches(&self) -> &HashSet<i32> {
        &self.held_pitches
    }

    /// QWERTY keyboard-to-piano key-down, routed here (rather than
    /// straight from `AppShell` to `AudioEngine`) because it needs the
    /// selected channel's sample/volume/pan the same way `audition`
    /// already does, plus `held_pitches` for the on-screen glow. Resolves
    /// a Bloom channel's own preset/settings the same way `audition` and
    /// `build_snapshot` already do (`build_instrument_voice_data`), so a
    /// held QWERTY note gets Bloom's envelope/filter/regions too instead
    /// of only ever working for a plain-sample channel. A no-op if
    /// there's neither a preset nor a plain sample to play — matches
    /// `audition`'s own silent-fail shape.
    pub fn live_note_on(&mut self, channel_id: u32, pitch: i32, cx: &mut Context<Self>) {
        let Some(ch) = self.project.channels.items.iter().find(|c| c.id == channel_id) else { return };
        let instrument = crate::audio::build_instrument_voice_data(ch, &self.samples);
        let has_preset = instrument.as_ref().map(|i| i.preset.is_some()).unwrap_or(false);
        let sample = if has_preset { None } else { self.samples.get(&ch.sample_path).cloned() };
        if sample.is_none() && !has_preset {
            return;
        }
        self.engine.note_on(pitch, sample, instrument, ch.volume as f32, ch.pan as f32);
        self.held_pitches.insert(pitch);
        cx.notify();
    }

    pub fn live_note_off(&mut self, pitch: i32, cx: &mut Context<Self>) {
        self.engine.note_off(pitch);
        self.held_pitches.remove(&pitch);
        cx.notify();
    }

    /// Releases every currently-held live note at once — the QWERTY
    /// toggle switching off, or the window losing focus (matching
    /// Allodium-tauri's own `qwertyKeyboard.releaseAll()` on blur), so a
    /// note doesn't ring forever because its key-up never reached us.
    pub fn release_all_live_notes(&mut self, cx: &mut Context<Self>) {
        let pitches: Vec<i32> = self.held_pitches.drain().collect();
        for pitch in pitches {
            self.engine.note_off(pitch);
        }
        cx.notify();
    }

    /// "+ Channel" creates an empty channel outright — no sample picker —
    /// so the only way to give it a sound is dragging a file onto it from
    /// the File Browser (`row.rs`'s `assign_sample` drop target). Shows up
    /// as the row's "Drop sample" placeholder until then.
    fn add_channel(&mut self, cx: &mut Context<Self>) {
        let id = self.next_channel_id;
        self.next_channel_id += 1;
        self.project.channels.items.push(Channel {
            id,
            name: String::new(),
            sample_path: String::new(),
            muted: false,
            soloed: false,
            pan: 0.5,
            volume: 0.8,
            mixer_track: 0,
            color: 0,
            plugin: String::new(),
            instrument: Default::default(),
        });
        let pattern_id = self.project.selected_pattern_id;
        self.project.content.items.push(PatternContentEntry {
            pattern_id,
            channel_id: id,
            steps: Vec::new(),
            notes: vec![],
        });

        self.selected_channel_id = Some(id);
        self.save();
        cx.notify();
    }

    /// Shared by the `rfd` file picker (`add_channel`) and dropping a
    /// sample from the File Browser straight onto the "+ Channel" button
    /// (`footer.rs`) — the feature-scope brief's own "drag/drop (or at
    /// least pick) a sample file onto a channel," the drag/drop half of
    /// that pair now that a file-explorer panel actually exists to drag
    /// *from* (see `channel_rack.rs`'s own top doc comment, which used to
    /// explain why this wasn't ported yet).
    pub(super) fn add_channel_from_path(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let path_str = path.to_string_lossy().to_string();
        let sample = match audio::decode_sample(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[channel rack] couldn't decode {path_str}: {e}");
                return;
            }
        };
        self.samples.insert(path_str.clone(), sample);

        let id = self.next_channel_id;
        self.next_channel_id += 1;
        let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "Channel".to_string());
        self.project.channels.items.push(Channel {
            id,
            name,
            sample_path: path_str,
            muted: false,
            soloed: false,
            pan: 0.5,
            volume: 0.8,
            mixer_track: 0,
            color: 0,
            plugin: String::new(),
            instrument: Default::default(),
        });
        let pattern_id = self.project.selected_pattern_id;
        self.project.content.items.push(PatternContentEntry {
            pattern_id,
            channel_id: id,
            steps: Vec::new(),
            notes: vec![],
        });

        self.selected_channel_id = Some(id);
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Dropping a sample from the File Browser onto an *existing* row's
    /// sample box (`row.rs`) replaces that channel's sample in place,
    /// rather than adding a new channel — the drop target decides which
    /// of the two `add_channel_from_path`/`assign_sample` this becomes.
    pub(super) fn assign_sample(&mut self, channel_id: u32, path: std::path::PathBuf, cx: &mut Context<Self>) {
        let path_str = path.to_string_lossy().to_string();
        let sample = match audio::decode_sample(&path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("[channel rack] couldn't decode {path_str}: {e}");
                return;
            }
        };
        self.samples.insert(path_str.clone(), sample);
        let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) else { return };
        // Dropping a sample onto a channel renames it to match, same as a
        // freshly added channel would be named after its sample.
        ch.name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_else(|| "Channel".to_string());
        ch.sample_path = path_str;
        self.audition(channel_id);
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Decodes and caches a sample by path if it isn't already cached —
    /// shared infrastructure for the Playlist's drag-a-sample-straight-
    /// onto-the-timeline drop, which (unlike `assign_sample`/
    /// `add_channel_from_path`) has no channel to assign the result to.
    pub fn cache_sample(&mut self, path: &std::path::Path) -> Result<Arc<SampleBuffer>, String> {
        let path_str = path.to_string_lossy().to_string();
        if let Some(sample) = self.samples.get(&path_str) {
            return Ok(sample.clone());
        }
        let sample = audio::decode_sample(path)?;
        self.samples.insert(path_str, sample.clone());
        Ok(sample)
    }

    /// A cached sample's decoded data, if it's been loaded — the
    /// Playlist's clip-block waveform reads through this rather than
    /// holding its own copy of `samples`.
    pub fn sample_for(&self, path: &str) -> Option<Arc<SampleBuffer>> {
        self.samples.get(path).cloned()
    }

    /// A channel's live record, for the Instrument window to read from —
    /// `row.rs`'s own `render_row` already clones a `Channel` out of
    /// `self.project` for the same reason (rendering needs a plain owned
    /// value it can hold across the borrow of `self`).
    pub fn channel(&self, channel_id: u32) -> Option<Channel> {
        self.project.channels.items.iter().find(|c| c.id == channel_id).cloned()
    }

    /// Assigns Bloom (`crate::plugin::BLOOM_ID`) to a channel — the row
    /// context menu's "Plugins → Bloom".
    pub fn assign_bloom(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            plugin::assign_plugin(ch, plugin::BLOOM_ID);
            // Only an empty name — a channel that already has one (its
            // own sample's name, or a user rename) keeps it; this just
            // turns Bloom on for whatever's already there. Needed either
            // way: the row's own "Drop sample" placeholder
            // (`row.rs::render_row`) reads `Channel::name`, not whether a
            // plugin is assigned, so an empty-named channel with Bloom
            // just turned on used to still show "Drop sample" even though
            // it now has a sound.
            if ch.name.is_empty() {
                ch.name = "Bloom".to_string();
            }
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Opens (or raises, if already open behind another panel) `channel_id`'s
    /// Bloom window — the row's "Plugins" menu and sample-box double-click.
    /// Just relays an event: only `AppShell` owns the floating-panel
    /// z-order/geometry Bloom's window lives in now, same as `OpenPianoRoll`.
    pub fn open_bloom_window(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        cx.emit(ChannelRackEvent::OpenBloom(channel_id));
    }

    /// The row context menu's "Remove plugin".
    pub fn remove_plugin(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            plugin::remove_plugin(ch);
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Loads an `.sfz` preset onto a channel: assigns Bloom (if it isn't
    /// already) and resets its envelope/filter/macros to the preset's own
    /// values — ports Allodium-tauri's own `applyPreset()`. Every sample
    /// the preset's regions reference is decoded and cached up front
    /// (`cache_sample`, same decode-and-insert `assign_sample` already
    /// does for a plain channel's own sample) so the audio engine's next
    /// `push_snapshot` finds them all already in `self.samples` — a
    /// region whose sample fails to decode just doesn't sound, logged by
    /// `cache_sample`'s own error path, not a hard failure for the whole
    /// preset.
    pub fn apply_preset(&mut self, channel_id: u32, path: &str, cx: &mut Context<Self>) {
        let Some(preset) = instrument::load_preset(path) else {
            eprintln!("[channel rack] couldn't load preset '{path}'");
            return;
        };
        for sample_path in instrument::presets_samples(&preset) {
            if let Err(e) = self.cache_sample(std::path::Path::new(&sample_path)) {
                eprintln!("[channel rack] preset '{path}': couldn't decode region sample '{sample_path}': {e}");
            }
        }
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            plugin::assign_plugin(ch, plugin::BLOOM_ID);
            let mut settings = instrument::preset_defaults(&preset);
            settings.enabled = true;
            settings.preset_path = path.to_string();
            ch.instrument = settings;
            // Loading a preset is assigning new sound content, same as
            // dropping a sample onto a channel (`assign_sample`) — that
            // unconditionally renames to match too, even over a channel's
            // existing custom name, since the old name describes sound
            // that's no longer there.
            ch.name = instrument::preset_name_from_path(path);
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Bloom's own "Init" button: settings back to defaults (preset
    /// removed), still switched on.
    pub fn reset_instrument(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            ch.instrument = InstrumentSettings { enabled: true, ..Default::default() };
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Every other Bloom control (power toggle, envelope/filter/tune/
    /// macro knobs) funnels through here rather than each getting its own
    /// near-identical method — same "one generic mutator" shape
    /// `content_for` already is for pattern content.
    pub fn update_instrument(&mut self, channel_id: u32, cx: &mut Context<Self>, f: impl FnOnce(&mut InstrumentSettings)) {
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            f(&mut ch.instrument);
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Like `update_instrument`, but skips `save()` — every in-progress
    /// tick of an Instrument-window dial drag
    /// (`update_instrument_param_drag`) goes through this instead, same
    /// "mutate + repaint live, write to disk once at drag-end" split
    /// `channel_rack/drag.rs`'s own `ActiveDrag::Param` arm already uses
    /// for the row's pan/volume dials — a continuous drag saving on every
    /// single pixel of travel would be needless disk churn.
    fn update_instrument_live(&mut self, channel_id: u32, cx: &mut Context<Self>, f: impl FnOnce(&mut InstrumentSettings)) {
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            f(&mut ch.instrument);
        }
        self.push_snapshot();
        cx.notify();
    }

    /// Starts an Instrument-window dial drag — see
    /// `instrument_drag`'s own doc comment for why this is a separate
    /// mechanism from `begin_param_drag`.
    pub fn begin_instrument_param_drag(&mut self, channel_id: u32, param: crate::instrument_window::InstrumentParam, start_mouse_y: f32) {
        let start_value = self.channel(channel_id).map(|c| param.get(&c.instrument)).unwrap_or(param.default_value());
        self.instrument_drag = Some(crate::instrument_window::InstrumentParamDrag { channel_id, param, start_mouse_y, start_value });
    }

    pub fn update_instrument_param_drag(&mut self, mouse_y: f32, cx: &mut Context<Self>) {
        const SENSITIVITY: f32 = 150.0;
        let Some(drag) = self.instrument_drag else { return };
        let dy = drag.start_mouse_y - mouse_y;
        let span = drag.param.max() - drag.param.min();
        let new_value = (drag.start_value + (dy / SENSITIVITY) as f64 * span).clamp(drag.param.min(), drag.param.max());
        self.update_instrument_live(drag.channel_id, cx, |inst| drag.param.set(inst, new_value));
    }

    pub fn end_instrument_param_drag(&mut self) {
        if self.instrument_drag.take().is_some() {
            self.save();
        }
    }

    pub fn reset_instrument_param(&mut self, channel_id: u32, param: crate::instrument_window::InstrumentParam, cx: &mut Context<Self>) {
        self.update_instrument(channel_id, cx, |inst| param.set(inst, param.default_value()));
    }

    pub fn bloom_browser_collapsed(&self, channel_id: u32) -> bool {
        self.bloom_browser_collapsed.contains(&channel_id)
    }

    pub fn toggle_bloom_browser(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        if !self.bloom_browser_collapsed.remove(&channel_id) {
            self.bloom_browser_collapsed.insert(channel_id);
        }
        cx.notify();
    }

    /// The preset-search box for one channel's Bloom window, created the
    /// first time it's asked for. Subscribed to `InputEvent::Change` (not
    /// just `PressEnter`/`Blur` like `rename_input`) since the preset list
    /// needs to filter live as the user types, not just once they commit.
    pub fn bloom_search_input(&mut self, channel_id: u32, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        if let Some(existing) = self.bloom_search.get(&channel_id) {
            return existing.clone();
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search presets…"));
        cx.subscribe(&input, |_this: &mut Self, _input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        })
        .detach();
        self.bloom_search.insert(channel_id, input.clone());
        input
    }

    pub fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if self.engine.is_playing() {
            self.engine.stop();
        } else {
            self.engine.play(self.project.tempo);
        }
        cx.notify();
    }
}

impl Render for ChannelRack {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui::{MouseButton, MouseMoveEvent, MouseUpEvent, ParentElement, Styled, div};

        window.request_animation_frame();
        cx.notify();

        let playing = self.engine.is_playing();
        let song_mode = self.engine.is_song_mode();
        // Continuous (unfloored) playback position in steps — the step
        // row only ever needs to know *which* step is current (hence the
        // floored `current_step` below), but the mini Piano-Roll preview
        // (`row.rs`'s `render_piano_preview`) draws its playhead as a line
        // that sweeps smoothly across a step's width instead of jumping
        // from one step to the next.
        let current_step_f64 = if playing { self.engine.current_step() } else { -1.0 };
        let current_step = if playing { self.engine.current_step().floor() as i64 } else { -1 };
        if current_step != self.last_step_index {
            self.last_step_index = current_step;
            self.last_step_change = std::time::Instant::now();
        }
        // Each fired step flashes, then fades back to its resting color
        // over this window — independent of how long the playhead
        // actually dwells on that step.
        const STEP_FLASH_FADE_SECS: f32 = 0.18;
        let fired_fade = if current_step >= 0 {
            (1.0 - self.last_step_change.elapsed().as_secs_f32() / STEP_FLASH_FADE_SECS).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let channel_ids: Vec<u32> = self.project.channels.items.iter().map(|c| c.id).collect();
        let pattern_id = self.project.selected_pattern_id;
        let name_col_width = self.name_col_width;
        let rack = cx.entity();

        let header = self.render_header(cx);

        // `flex_1` (not `size_full`) so this shrinks to whatever room the
        // header/footer leave rather than growing to its own content
        // height — `overflow_scrollbar()` below needs that shrink to
        // detect overflow and actually scroll instead of just pushing the
        // footer out of the panel. Matches gpui-component's own tested
        // scrollable-flex-item recipe (no intermediate wrapper div).
        // `min_h_0()` on top of that: a flex item's automatic minimum size
        // otherwise still floors it at its content height (every row's
        // real height summed), so it never actually shrinks below that —
        // no overflow is ever detected and nothing scrolls.
        let mut rows = div().flex_1().min_h_0().flex().flex_col();
        for (idx, id) in channel_ids.iter().copied().enumerate() {
            rows = rows.child(self.render_row(idx, id, playing, current_step, current_step_f64, fired_fade, pattern_id, name_col_width, &rack, cx));
        }

        let footer = self.render_footer(song_mode, cx);

        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family(crate::theme::FONT_UI)
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _, cx| {
                if this.drag.is_some() {
                    this.update_drag(ev.position, cx);
                }
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| {
                this.end_drag();
                this.painting_step = false;
            }))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|this, _: &MouseUpEvent, _, _| {
                this.end_drag();
                this.painting_step = false;
            }))
            .child(header)
            // Vertical-only: `ScrollbarAxis::Both` was silently failing to
            // ever detect vertical overflow here (only the horizontal axis
            // worked), for reasons that didn't resolve even after matching
            // gpui-component's own tested shrink-to-fit recipe — so this
            // drops down to the single-axis variant every other scrollable
            // in this codebase (e.g. `mixer.rs`'s `overflow_x_scrollbar`)
            // already uses reliably. Every row's own step grid tracks the
            // shared `steps_scroll` handle instead of each owning its own
            // (`row.rs`'s `render_row`), so a long pattern still scrolls
            // horizontally when wider than the panel — and all rows move
            // together rather than drifting out of sync.
            .child(rows.overflow_y_scrollbar())
            .child(
                div()
                    .relative()
                    .h(gpui::px(10.0))
                    .w_full()
                    .flex_shrink_0()
                    .bg(crate::theme::HEADER_BG)
                    .child(
                        // `viewport_from_layout()`: without it the
                        // scrollbar anchors to `scroll_handle`'s own
                        // tracked viewport bounds — wherever `track_scroll`
                        // was last called, i.e. one of the per-row step
                        // viewports — instead of to this strip, so it drew
                        // on top of the steps instead of down here.
                        gpui::component::scroll::Scrollbar::new(&self.steps_scroll)
                            .axis(gpui::component::scroll::ScrollbarAxis::Horizontal)
                            .viewport_from_layout(),
                    ),
            )
            .child(footer)
    }
}
