//! Core data model + XML persistence, ported from Allodium-tauri's
//! `project.rs`. See `docs/stage-02-data-model.md` for the design choices
//! (which parts were kept, which were trimmed for the MVP scope).
//!
//! Conventions carried over deliberately:
//! - String fields use `""` as "none" rather than `Option<String>` —
//!   quick-xml round-trips `Option::None` as an empty tag that
//!   deserializes back as `Some("")`, not `None`, so a plain sentinel
//!   value sidesteps the mismatch instead of fighting it.
//! - Numeric "none" fields use a sentinel too (`0` = no routing target),
//!   since an empty tag's content isn't even valid text for a numeric
//!   `Option` to parse.
//! - Every field added after the first cut gets `#[serde(default)]` so
//!   older project files keep loading.
//! - A bare `Vec<T>` field repeats its own tag name per element in
//!   quick-xml rather than emitting one wrapper tag, so lists get a
//!   small wrapper struct with a renamed inner field instead.

use serde::{Deserialize, Serialize};

use crate::instrument::InstrumentSettings;

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Channel {
    pub id: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub sample_path: String,
    pub muted: bool,
    #[serde(default)]
    pub soloed: bool,
    pub pan: f64,
    pub volume: f64,
    /// `0` = routed straight to Master; otherwise a `MixerTrack` id.
    pub mixer_track: u32,
    /// Packed `0xRRGGBB` tinting the Channel Rack's sample-name box —
    /// ports Allodium-tauri's own `channel.color` (its `ChannelRow.svelte`
    /// right-click "Recolor"/"Recolor randomly"). `0` = no tint, the same
    /// numeric-sentinel convention `mixer_track` above uses — not
    /// `Option<u32>`, per this file's own top-of-file note on why numeric
    /// fields here use a sentinel rather than `Option`.
    #[serde(default)]
    pub color: u32,
    /// Which `crate::plugin` entry is assigned, `""` = none — same
    /// empty-string-sentinel convention `sample_path` above uses.
    /// `crate::plugin::BLOOM_ID` is the only one today. See
    /// `docs/stage-11-plugin-system.md`.
    #[serde(default)]
    pub plugin: String,
    /// Bloom's own settings, read only while `plugin == BLOOM_ID`.
    /// `#[serde(default)]` so every project saved before Bloom existed
    /// loads straight into its (inert) defaults.
    #[serde(default)]
    pub instrument: InstrumentSettings,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Note {
    pub id: u32,
    pub pitch: i32,
    pub start: f64,
    pub length: f64,
    pub velocity: f64,
    /// Offset on top of the channel's own pan, `0.5` = none (same
    /// 0..1 convention `Channel::pan` uses) — Allodium-tauri's own
    /// per-note `pan`. Added after the first cut, so `#[serde(default)]`
    /// (defaulting to `0.5`, i.e. no offset) per this file's own
    /// top-of-file convention.
    #[serde(default = "default_note_pan")]
    pub pan: f64,
    /// `0..1`; `0.5` is the engine's old fixed ~50ms release, higher
    /// rings on past the note's own scheduled end (up to ~2s) —
    /// Allodium-tauri's own per-note `release`.
    #[serde(default = "default_note_release")]
    pub release: f64,
    /// Lowpass filter cutoff, `0..1` mapped to 50Hz–20kHz (`1.0` = fully
    /// open, no audible filtering) — Allodium-tauri's own `modX`.
    #[serde(default = "default_note_mod_x")]
    pub mod_x: f64,
    /// Lowpass filter resonance/Q, `0..1` — Allodium-tauri's own `modY`.
    #[serde(default)]
    pub mod_y: f64,
    /// Fine pitch offset in cents, `-1200..=1200` — Allodium-tauri's own
    /// `finePitch` ("pitch bend").
    #[serde(default)]
    pub fine_pitch: f64,
    /// Packed `0xRRGGBB`, same sentinel convention `Channel::color` uses
    /// (`0` = unset, falls back to the channel's own color when drawn).
    #[serde(default)]
    pub color: u32,
    /// A slide note never sounds on its own; when its step fires, every
    /// still-ringing voice of this same channel *and* same `color`
    /// glides its pitch to this note's own (`pitch` + `fine_pitch`) over
    /// `length`, then holds there — Allodium-tauri's own `slide`.
    #[serde(default)]
    pub slide: bool,
}

fn default_note_pan() -> f64 {
    0.5
}

fn default_note_release() -> f64 {
    0.5
}

fn default_note_mod_x() -> f64 {
    1.0
}

impl Default for Note {
    fn default() -> Self {
        Note {
            id: 0,
            pitch: STEP_PITCH,
            start: 0.0,
            length: 1.0,
            velocity: 1.0,
            pan: default_note_pan(),
            release: default_note_release(),
            mod_x: default_note_mod_x(),
            mod_y: 0.0,
            fine_pitch: 0.0,
            color: 0,
            slide: false,
        }
    }
}

/// A channel's note content for one specific pattern. Channels are shared
/// across all patterns; their actual note data is stashed per pattern here
/// instead, mirroring Allodium-tauri's "pattern-scoped content" model (see
/// `docs/audio-playback.md` there).
///
/// `steps` only exists to deserialize project files saved before the step
/// sequencer and Piano Roll were unified onto one `notes` backend — see
/// `migrate_steps_to_notes` below, run once on every load. Nothing in this
/// app writes a non-empty `steps` anymore; a step is a `Note { pitch:
/// STEP_PITCH, length: 1.0, .. }` like any other.
#[derive(Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct PatternContentEntry {
    pub pattern_id: u32,
    pub channel_id: u32,
    #[serde(default)]
    pub steps: Vec<bool>,
    #[serde(default)]
    pub notes: Vec<Note>,
}

/// The step sequencer's fixed pitch — ported from the original's "step
/// channels play unshifted," i.e. the piano roll's own "60 = unity
/// playback rate" reference pitch (`audio::pitch`). Public so
/// `channel_rack::row` (which owns step toggling) and `audio::mod` (which
/// no longer needs it directly now that `steps` is dead weight, but keeps
/// it available for anything that wants to recognize a step-shaped note)
/// can both refer to the same constant instead of repeating the literal.
pub const STEP_PITCH: i32 = 60;

/// One-time upgrade for project files saved before steps/notes were
/// unified: turns each `true` entry in `steps` into an equivalent
/// `Note { pitch: STEP_PITCH, length: 1.0, velocity: 1.0, .. }` and clears
/// `steps`, so every other part of the app can assume `notes` is the only
/// source of truth. Note ids only need to be unique within their own
/// entry's `notes` (nothing compares ids across entries), so a simple
/// per-entry counter starting past whatever's already there is enough —
/// same scheme `piano_roll.rs`'s own `next_note_id` uses.
fn migrate_steps_to_notes(project: &mut ProjectFile) {
    for entry in &mut project.content.items {
        if entry.steps.is_empty() {
            continue;
        }
        let mut next_id = entry.notes.iter().map(|n| n.id).max().unwrap_or(0) + 1;
        for (i, &on) in entry.steps.iter().enumerate() {
            if on {
                entry.notes.push(Note { id: next_id, pitch: STEP_PITCH, start: i as f64, length: 1.0, velocity: 1.0, ..Default::default() });
                next_id += 1;
            }
        }
        entry.steps.clear();
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Pattern {
    pub id: u32,
    #[serde(default)]
    pub name: String,
    pub length_beats: f64,
    /// Packed `0xRRGGBB` — same numeric-sentinel convention as
    /// `Channel::color`: `0` means "no override, derive a color from
    /// `id`" (see `theme::pattern_color`), set only by the Playlist
    /// patterns panel's "Recolor randomly".
    #[serde(default)]
    pub color: u32,
}

/// A block placed on a Playlist track — either a pattern (the common
/// case, length looked up live from the referenced `Pattern.length_beats`)
/// or a one-shot sample "clip" dragged straight in from the File Browser.
/// Distinguished by the same sentinel-over-`kind`-field convention this
/// file already uses elsewhere: `sample_path` empty means "pattern
/// placement, `pattern_id` is the real id"; non-empty means "clip,
/// `pattern_id` is `0`" (pattern ids start at 1, so `0` never collides
/// with a real one). A clip stores its own `length_beats` (computed once
/// from the sample's real duration when dropped) since there's no pattern
/// to look it up from; `0.0` there means "pattern placement, ignore this
/// field."
#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Placement {
    pub id: u32,
    pub pattern_id: u32,
    pub track_id: u32,
    pub start_beat: f64,
    #[serde(default)]
    pub sample_path: String,
    #[serde(default)]
    pub length_beats: f64,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MixerTrack {
    pub id: u32,
    pub volume: f64,
    pub pan: f64,
    pub muted: bool,
    #[serde(default)]
    pub soloed: bool,
    /// `0` = routed straight to Master; otherwise another `MixerTrack` id.
    #[serde(default)]
    pub routes_to: u32,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct ChannelsXml {
    #[serde(rename = "channel", default)]
    pub items: Vec<Channel>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct ContentXml {
    #[serde(rename = "entry", default)]
    pub items: Vec<PatternContentEntry>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct PatternsXml {
    #[serde(rename = "pattern", default)]
    pub items: Vec<Pattern>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct PlacementsXml {
    #[serde(rename = "placement", default)]
    pub items: Vec<Placement>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
pub struct MixerTracksXml {
    #[serde(rename = "track", default)]
    pub items: Vec<MixerTrack>,
}

fn default_step_count() -> u32 {
    16
}

fn default_master_volume() -> f64 {
    1.0
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFile {
    pub beats_per_bar: u32,
    #[serde(default = "default_step_count")]
    pub step_count: u32,
    pub tempo: f64,
    pub selected_pattern_id: u32,
    #[serde(default)]
    pub channels: ChannelsXml,
    #[serde(default)]
    pub content: ContentXml,
    #[serde(default)]
    pub patterns: PatternsXml,
    #[serde(default)]
    pub placements: PlacementsXml,
    #[serde(default)]
    pub mixer_tracks: MixerTracksXml,
    /// Master strip's own volume fader. Per `docs/mixer.md`'s documented
    /// behavior, Master has no pan/mute/solo of its own (never mutable or
    /// soloable), so this is its only control — no separate `MasterTrack`
    /// struct needed for one field.
    #[serde(default = "default_master_volume")]
    pub master_volume: f64,
}

impl Default for ProjectFile {
    fn default() -> Self {
        Self {
            beats_per_bar: 4,
            step_count: default_step_count(),
            tempo: 120.0,
            selected_pattern_id: 1,
            channels: ChannelsXml::default(),
            content: ContentXml::default(),
            patterns: PatternsXml {
                items: vec![Pattern { id: 1, name: "Pattern 1".to_string(), length_beats: 4.0, color: 0 }],
            },
            placements: PlacementsXml::default(),
            mixer_tracks: MixerTracksXml::default(),
            master_volume: default_master_volume(),
        }
    }
}

const PROJECT_EXT: &str = "alp";

fn validate_project_name(name: &str) -> Result<&str, String> {
    let clean = name.trim();
    if clean.is_empty() {
        return Err("Project name cannot be empty".to_string());
    }
    if clean.contains('/') || clean.contains('\\') || clean.contains("..") {
        return Err("Project name contains invalid characters".to_string());
    }
    Ok(clean)
}

/// `data/projects`, relative to the repo root — same convention
/// `file_browser.rs`'s own `DATA_ROOT` uses (this only works because
/// `nix-shell --run "cargo run"`, this repo's only supported way to
/// launch, always runs from there). Moved here from
/// `~/.local/share/allodium/projects` so a project's files sit next to
/// `data/samples`/`data/plugins` and show up in the File Browser's own
/// "projects" tab, and so the startup project menu (`src/startup.rs`) can
/// list/create/delete them without touching `$HOME`.
pub fn projects_root() -> Result<std::path::PathBuf, String> {
    Ok(std::path::PathBuf::from("data/projects"))
}

/// Every project folder under `projects_root()` that actually has a
/// `<name>.alp` save file in it — i.e. real projects, not an empty
/// directory left behind by some other process. Sorted for a stable,
/// predictable startup-menu order.
pub fn list_projects() -> Result<Vec<String>, String> {
    let root = projects_root()?;
    std::fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    for entry in std::fs::read_dir(&root).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.path().is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
        if entry.path().join(format!("{name}.{PROJECT_EXT}")).is_file() {
            names.push(name);
        }
    }
    names.sort();
    Ok(names)
}

/// A plain marker file recording which project was open last, next to
/// `projects_root()` itself (not inside it, so it never gets mistaken for
/// a project folder by `list_projects`). Backs the "auto-open the last
/// project" startup behavior (`src/startup.rs`'s `AppRoot::new`) — just
/// the project's own name, nothing else.
fn last_opened_marker() -> std::path::PathBuf {
    std::path::PathBuf::from("data/.last_project")
}

/// The project to skip the startup menu for, if any: whatever
/// `record_last_opened` last wrote, as long as that project still
/// actually exists (a deleted project's name left behind in the marker
/// falls through to showing the menu instead, same as a first run).
pub fn last_opened_project() -> Option<String> {
    let name = std::fs::read_to_string(last_opened_marker()).ok()?.trim().to_string();
    if name.is_empty() {
        return None;
    }
    list_projects().ok()?.into_iter().find(|p| *p == name)
}

/// Called every time a project is actually opened (both "Open" and
/// "New Project" in the startup menu funnel into the same `AppRoot::
/// open_project`) — best-effort, since failing to remember the last
/// project just means the next launch shows the menu instead of
/// skipping it, not real data loss.
pub fn record_last_opened(name: &str) {
    let _ = std::fs::create_dir_all("data");
    let _ = std::fs::write(last_opened_marker(), name);
}

/// Creates a brand-new, empty project on disk under `name` so it shows up
/// in `list_projects()` immediately — the startup menu's "New Project"
/// flow calls this then opens the same name, rather than opening an
/// in-memory `ProjectFile::default()` that wouldn't exist on disk until
/// the first autosave. Errors if a project with that name already exists,
/// rather than silently overwriting it.
pub fn create_project(name: &str) -> Result<(), String> {
    let clean = validate_project_name(name)?;
    let path = projects_root()?.join(clean).join(format!("{clean}.{PROJECT_EXT}"));
    if path.exists() {
        return Err(format!("A project named \"{clean}\" already exists"));
    }
    save_project(clean, &ProjectFile::default())
}

/// Deletes a project's entire folder (its `.alp` save file and anything
/// else saved alongside it) from `projects_root()`.
pub fn delete_project(name: &str) -> Result<(), String> {
    let clean = validate_project_name(name)?;
    let dir = projects_root()?.join(clean);
    if dir.is_dir() {
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn save_project(name: &str, project: &ProjectFile) -> Result<(), String> {
    let clean = validate_project_name(name)?;
    let dir = projects_root()?.join(clean);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{clean}.{PROJECT_EXT}"));
    let mut body = String::new();
    let mut ser = quick_xml::se::Serializer::new(&mut body);
    ser.indent(' ', 2);
    project.serialize(ser).map_err(|e| e.to_string())?;
    let xml = format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{body}\n");
    std::fs::write(&path, xml).map_err(|e| e.to_string())
}

pub fn load_project(name: &str) -> Result<Option<ProjectFile>, String> {
    let clean = validate_project_name(name)?;
    let path = projects_root()?.join(clean).join(format!("{clean}.{PROJECT_EXT}"));
    if !path.exists() {
        return Ok(None);
    }
    let xml = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let mut project: ProjectFile = quick_xml::de::from_str(&xml).map_err(|e| e.to_string())?;
    migrate_steps_to_notes(&mut project);
    Ok(Some(project))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_a_channel_through_xml() {
        let mut project = ProjectFile::default();
        project.channels.items.push(Channel {
            id: 1,
            name: "Kick".to_string(),
            sample_path: "samples/kick.wav".to_string(),
            muted: false,
            soloed: false,
            pan: 0.5,
            volume: 0.8,
            mixer_track: 0,
            color: 0,
            plugin: String::new(),
            instrument: Default::default(),
        });
        project.content.items.push(PatternContentEntry {
            pattern_id: 1,
            channel_id: 1,
            steps: vec![true, false, false, false],
            notes: vec![],
        });

        let mut body = String::new();
        let ser = quick_xml::se::Serializer::new(&mut body);
        project.serialize(ser).unwrap();
        let back: ProjectFile = quick_xml::de::from_str(&body).unwrap();

        assert_eq!(back.channels.items[0].name, "Kick");
        assert_eq!(back.content.items[0].steps, vec![true, false, false, false]);
    }

    #[test]
    fn migrates_old_steps_into_equivalent_notes() {
        let mut project = ProjectFile::default();
        project.content.items.push(PatternContentEntry {
            pattern_id: 1,
            channel_id: 1,
            steps: vec![true, false, false, true],
            notes: vec![Note { id: 1, pitch: 72, start: 10.0, length: 2.0, velocity: 0.5, ..Default::default() }],
        });

        migrate_steps_to_notes(&mut project);

        let entry = &project.content.items[0];
        assert!(entry.steps.is_empty());
        // The pre-existing piano-roll note survives untouched...
        assert!(entry.notes.iter().any(|n| n.id == 1 && n.pitch == 72 && n.start == 10.0));
        // ...alongside the two migrated steps, at the fixed step pitch/length.
        let migrated: Vec<&Note> = entry.notes.iter().filter(|n| n.pitch == STEP_PITCH).collect();
        assert_eq!(migrated.len(), 2);
        assert!(migrated.iter().any(|n| n.start == 0.0 && n.length == 1.0));
        assert!(migrated.iter().any(|n| n.start == 3.0 && n.length == 1.0));
    }

    #[test]
    fn missing_mixer_tracks_and_step_count_default_on_old_files() {
        let old = r#"<ProjectFile>
            <beatsPerBar>4</beatsPerBar><tempo>120</tempo><selectedPatternId>1</selectedPatternId>
            <channels/><content/><patterns/><placements/>
        </ProjectFile>"#;
        let p: ProjectFile = quick_xml::de::from_str(old).unwrap();
        assert_eq!(p.step_count, 16);
        assert!(p.mixer_tracks.items.is_empty());
        assert_eq!(p.master_volume, 1.0);
    }
}
