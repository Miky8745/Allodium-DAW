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

These five starter presets (one per category: Bass, Synth Lead, Drums, Pads,
Keys) are copied from `Allodium-tauri/data/instruments/`, with their
`sample=` paths adjusted to this repo's own `data/samples/Old Samples/`
layout. They only reference the bundled LMMS sample library, which is
**GPL-2.0-or-later**, not MIT — see `data/samples/Old Samples/CREDITS.md`
and `data/samples/Old Samples/LICENSE`. That license applies to the sample
audio files themselves (and, transitively, to any preset shipped here that
only points at them); it does not relicense this repository's own source
code, which stays MIT (see the repository root `LICENSE`).

Only add presets/samples that may be redistributed (CC0 preferred, GPL-2.0+
like these acceptable with correct attribution). Keep personal or
non-redistributable libraries in another `data/plugins/` subfolder, which
stays gitignored by default.

The full ~140-preset bundle Allodium-tauri ships is **not** copied here yet
— see `PROGRESS.md`'s plugin-system entry for why (every preset's own
`sample=` path needs the same `Old Samples/` adjustment; worth scripting
rather than doing by hand one file at a time).
