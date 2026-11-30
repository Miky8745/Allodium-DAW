# Bloom presets

Each `.sfz` file here is a preset for Bloom, this rewrite's first plugin
(`src/instrument.rs`/`src/plugin.rs`; see `docs/stage-11-plugin-system.md`).
The first folder level is the category shown in the preset browser. This
lives under `data/plugins/` (not a separate `data/instruments/`) because
Bloom *is* a plugin — `data/plugins/` is otherwise where any other
installed plugin's own content would go too.

Unlike the rest of `data/plugins/` (gitignored — user-installed content,
not meant to ship with the repo), this `bloom/` folder is explicitly
un-ignored (see the root `.gitignore`) so Bloom always has a few starter
presets to open with on a fresh clone.

Most of these (128 of them, `scripts/gen-bundled-presets.py`) are generated
from the same tables Allodium-tauri's own `scripts/gen-bundled-presets.py`
uses, just pointed at this repo's own preset root (`data/plugins/bloom/`,
three folders below `data/`, not Allodium-tauri's `data/instruments/`, two
folders below) and its `data/samples/Old Samples/` layout. A file starting
with that script's `GENERATED_MARK` comment is safe to regenerate —
re-running the script after editing its tables rewrites (and prunes) only
those; anything else here is hand-written and never touched by it. Five
hand-written starter presets (Bass, Synth Lead, Drums, Keys, plus a
standalone "Cowbell" — one per category not otherwise covered, plus the
cowbell) predate the generated set and stay as-is.

Most presets reference the bundled LMMS sample library, which is
**GPL-2.0-or-later**, not MIT — see `data/samples/Old Samples/CREDITS.md`
and `data/samples/Old Samples/LICENSE`. That license applies to the sample
audio files themselves (and, transitively, to any preset shipped here that
only points at them); it does not relicense this repository's own source
code, which stays MIT (see the repository root `LICENSE`). The one
exception is `_samples/cowbell.wav` (see its own `README.md`) — synthesized
here, not LMMS content, so it's committed to git and ships with a fresh
clone instead of depending on a sample library that isn't in the repo.

Only add presets/samples that may be redistributed (CC0 preferred, GPL-2.0+
like these acceptable with correct attribution). Keep personal or
non-redistributable libraries in another `data/plugins/` subfolder, which
stays gitignored by default.
