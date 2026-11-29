//! Listing/reading/caching `.sfz` presets. No IPC boundary to route
//! through (native app, same reasoning `project.rs`'s own module doc
//! gives for `save_project`/`load_project`), so this is plain synchronous
//! filesystem access called from the UI thread — never the audio
//! callback, which only ever touches the already-parsed `SfzInstrument`
//! this hands it.
//!
//! Paths here use the same full-repo-relative convention
//! `Channel::sample_path`/`file_browser.rs` already use (`"data/plugins/
//! bloom/Bass/Acid Bass.sfz"`, not data-relative) — so a preset path can
//! be stashed on `InstrumentSettings::preset_path` and handed straight to
//! `decode_sample`-adjacent code without translation. Presets live under
//! `data/plugins/bloom/`, not a separate `data/instruments/` — Bloom is
//! a plugin (`crate::plugin::BLOOM_ID`), and `file_browser.rs` already
//! has a "plugins" tab over `data/plugins/` for exactly this kind of
//! installed-plugin-content, so a second top-level content folder would
//! just be a second place to look for the same kind of thing.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use super::sfz::{SfzInstrument, parse_sfz};

const PRESET_ROOT: &str = "data/plugins/bloom";

fn cache() -> &'static Mutex<HashMap<String, Arc<SfzInstrument>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Arc<SfzInstrument>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Parses (and caches) the preset at `path`. `None` if it couldn't be
/// read/parsed — logged, not propagated, matching `channel_rack.rs`'s own
/// "log and skip" convention for a sample that fails to decode.
pub fn load_preset(path: &str) -> Option<Arc<SfzInstrument>> {
    if let Some(hit) = cache().lock().unwrap().get(path) {
        return Some(hit.clone());
    }
    if path.contains("..") {
        eprintln!("[instrument] rejected preset path with '..': {path}");
        return None;
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("[instrument] failed to load preset '{path}': {e}");
            return None;
        }
    };
    let parsed = Arc::new(parse_sfz(&text, path));
    cache().lock().unwrap().insert(path.to_string(), parsed.clone());
    Some(parsed)
}

/// Drops every cached preset so the next `load_preset` call re-reads it
/// from disk — the preset browser's "rescan," handy while hand-editing an
/// `.sfz`.
pub fn forget_presets() {
    cache().lock().unwrap().clear();
}

fn collect_presets(dir: &Path, depth: u32, out: &mut Vec<String>) {
    if depth > 10 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.filter_map(|e| e.ok()) {
        let path = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() {
            collect_presets(&path, depth + 1, out);
        } else if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("sfz")).unwrap_or(false) {
            out.push(path.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Every `.sfz` under `data/instruments/` (recursive), sorted
/// case-insensitively. The first folder level is the preset browser's
/// category grouping.
pub fn list_presets() -> Vec<String> {
    let mut out = Vec::new();
    collect_presets(Path::new(PRESET_ROOT), 0, &mut out);
    out.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instrument::presets_samples;

    /// Pins the bundled starter presets actually working end to end
    /// (`list_presets` finds them, `load_preset` parses them, and every
    /// region's `sample=` path — adjusted from Allodium-tauri's own
    /// `../../samples/...` to this repo's `../../samples/Old Samples/...`
    /// layout — resolves to a real file on disk) rather than trusting
    /// that by eye. Runs from the crate root (`cargo test`'s own cwd),
    /// same assumption the whole app already makes.
    #[test]
    fn every_bundled_preset_parses_and_its_samples_exist_on_disk() {
        let presets = list_presets();
        assert!(presets.len() >= 5, "expected at least the 5 curated starter presets, found {}", presets.len());
        for path in &presets {
            let inst = load_preset(path).unwrap_or_else(|| panic!("failed to load bundled preset {path}"));
            assert!(!inst.regions.is_empty(), "{path} parsed with zero regions");
            for sample_path in presets_samples(&inst) {
                assert!(std::path::Path::new(&sample_path).is_file(), "{path} references missing sample {sample_path}");
            }
        }
        forget_presets();
    }
}
