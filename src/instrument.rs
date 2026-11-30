//! Bloom: Allodium's SFZ preset-based sample instrument, this rewrite's
//! first `crate::plugin` plugin. See `docs/stage-11-plugin-system.md` and
//! Allodium-tauri's own `docs/instrument.md` (the behavior spec this was
//! ported from).
//!
//! Split the same way Allodium-tauri's `src/lib/instrument/` is:
//! - `types` — per-channel settings (`InstrumentSettings`), saved on
//!   `project::Channel`.
//! - `sfz` — the SFZ text format parser.
//! - `region_select` — which of a preset's regions sound for one note.
//! - `voice_shape` — settings + preset + macros → one resolved envelope/
//!   filter/gain/pan/pitch shape for the audio engine to build voices from.
//! - `preset_loader` — listing/reading/caching `.sfz` files under
//!   `data/instruments/`.

mod preset_loader;
mod region_select;
mod sfz;
mod types;
mod voice_shape;

pub use preset_loader::{forget_presets, list_presets, load_preset};
pub use region_select::{presets_samples, select_regions, velocity_gain, xorshift_rand01};
pub use sfz::{SfzInstrument, SfzLoop, SfzRegion, parse_sfz, preset_name_from_path};
pub use types::{CUTOFF_MAX, CUTOFF_MIN, EffectsSettings, FilterType, InstrumentSettings, MACRO_COUNT, MacrosXml};
pub use voice_shape::{FilterShape, InstrumentHit, VoiceShape, instrument_shape, preset_defaults, preset_hits, sample_hit};
