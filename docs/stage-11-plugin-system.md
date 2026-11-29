# Stage 11: Plugin system (Bloom)

Not one of the original 8 MVP stages (`daw-rewrite-starter/stages/`) — the
MVP's own feature-scope brief explicitly deferred "the Bloom/SFZ instrument
system and instrument packs" (`02-feature-scope.md`). Picked up once the MVP
was done and the user asked for a plugin system "similar to allodium-tauri,"
plus a real audio-engine bug it surfaced along the way.

## What "plugin system" means here

Allodium-tauri's own "plugin system" (`src/lib/plugins/registry.ts`) isn't a
third-party plugin host (no VST/CLAP, no dynamically loaded code) — it's a
small internal registry: a `PluginDef` has `assign`/`remove`/`open` hooks and
is assignable to a channel via `ChannelData.plugin`. Bloom (its SFZ sample
instrument, `Allodium-tauri/docs/instrument.md`) is the only plugin in it.

This rewrite ports that shape as closely as Rust's ownership model allows:

- `src/plugin.rs` — `PluginDef { id, name, assign: fn(&mut Channel), remove:
  fn(&mut Channel) }`, a `PLUGINS` slice, `channel_plugin`/`assign_plugin`/
  `remove_plugin`. No `open` hook here: opening a window needs `Entity`/
  `Window` context neither this registry nor `project::Channel` has —
  `channel_rack::row`'s "Plugins" menu and double-click call
  `instrument_window::open` directly instead of indirecting through a
  stored function pointer for one plugin.
- `project::Channel` gained `plugin: String` (`""` = none, same sentinel
  convention `sample_path` already uses) and `instrument:
  instrument::InstrumentSettings`.
- `src/instrument/` — Bloom itself: `types` (`InstrumentSettings`), `sfz`
  (the SFZ text format parser), `region_select` (which regions sound for a
  note), `voice_shape` (settings + preset + macros → one resolved envelope/
  filter/gain/pan/pitch shape), `preset_loader` (listing/reading/caching
  `.sfz` files).
- `audio::mod`'s `trigger_channel_step` branches into a new
  `trigger_instrument_note` for any channel with `instrument.is_some()`
  (built per-snapshot by `build_instrument_voice_data`, itself gated on
  `plugin == BLOOM_ID && instrument.enabled`), instead of the plain-sample
  path every other channel still takes unchanged.
- `src/instrument_window.rs` — Bloom's own window, as a `gpui::component::
  dialog::Dialog` (same idiom `src/preferences.rs` already uses) rather than
  a fifth draggable `floating_panel.rs` `PanelKind` — see that file's own
  module doc for why a dialog was the right call here, not a corner cut.

## Zero new crate dependencies

Specifically checked, since this was the explicit ask alongside the feature
itself: Bloom adds **no new entries to `Cargo.toml`**. The SFZ parser is
hand-rolled (a small manual tokenizer, not a `regex` crate dependency — SFZ's
own `key=value`/`<header>` shape is simple enough to scan directly), and
every other piece (preset loading, region selection, envelope/filter math)
is plain Rust over the project's existing data model. The only licensing
surface this feature actually introduces is **content**, not code: the
bundled `.sfz` presets (below).

For the record, the project's existing dependencies are all permissive:
`gpui-kit`/`gpui-component` (Apache-2.0), `cpal`/`rustfft`/`ureq` (Apache-2.0
or MIT/Apache-2.0 dual), `serde`/`quick-xml` (MIT or MIT/Apache-2.0), and
`symphonia` (MPL-2.0 — weak copyleft at the file level, not a redistribution
obligation on this binary). A root `LICENSE` (MIT) was added — this repo
didn't have one on disk yet, unlike its `Allodium-tauri` sibling.

## The envelope/signal-duration bug (the other half of the ask)

Before this stage, `Voice::render` (`audio::mod`) killed a voice outright
once its playback position passed the sample's own recorded frame count —
regardless of what its envelope said. For a one-shot step hit (`Envelope::
Ring`) that's correct, documented behavior ("ring to the sample's own
natural end"). But for a Piano-Roll/step note shaped to an envelope duration
longer than its underlying sample, or a live-held QWERTY note, the voice
went **silent partway through its own scheduled length** the moment the wav
data ran out — a real bug, not hypothetical: any short one-shot drum sample
stretched into a long Piano-Roll note, or Bloom's own looped-synth-waveform
presets (`Saw Lead.sfz`, `Analog Pad.sfz` below) held past their single
loop-point without a loop, would have hit this immediately.

Fixed by giving `Voice` an explicit `loop_range: Option<(u64, u64)>`
(`audio::mod`'s own doc comment on that field has the full reasoning):
`None` keeps the old "play once, stop at the sample's natural end" behavior
for anything that's supposed to ring out short (step hits, SFZ `one_shot`
regions with no loop points); every other voice gets a loop range — the
whole sample by default, or an SFZ region's own explicit `loop_start`/
`loop_end`/`'whole'` — so the **envelope**, not the wav file's own length,
decides when a voice actually ends. Covered by `audio::voice_loop_tests`.

## Deliberate scope cuts (noted, not silently dropped)

- **Round-robin/keyswitch state isn't persistent across notes**
  (`instrument::region_select`'s own module doc). The real-time audio
  callback has nowhere cheap to stash per-channel, note-to-note state
  without a lock it can't afford to take, so a `seq_length`-grouped region
  always resolves to its first `seq_position`, and a keyswitch region always
  uses the preset's static `sw_default` rather than whichever switch key was
  pressed most recently. `Basic Kit.sfz`'s closed-hat round robin (below)
  only ever plays `hihat_closed01.ogg` as a result — audible, not a crash.
- **The filter envelope's own attack/decay/depth are parsed and stored but
  not applied** — only the static base cutoff/resonance plays, same
  limitation this engine's pre-existing per-note mod X/Y filter already has
  (no time-varying biquad-coefficient path at all). A full per-frame
  filter-envelope sweep is real future work, not done here.
- **Highpass/bandpass filter types fall back to unfiltered.**
  `BiquadLowpass` (the engine's one filter implementation) is a lowpass-only
  topology; `InstrumentSettings::filter_type` is still saved and shown in the
  Instrument window, it just doesn't do anything for the other two yet.
- **No packs/downloadable instruments** (Allodium-tauri's `PackBrowser.svelte`,
  `src-tauri/src/packs.rs`) — a whole separate subsystem (GitHub-hosted
  catalogs, resumable per-file downloads) out of scope for "add a plugin
  system."
- **No macro-knob live-modulation readout, no `EnvelopeGraph` visualization,
  no preset-browser search** in the Instrument window — see
  `src/instrument_window.rs`'s own module doc.
- **Bloom isn't wired into the QWERTY "typing keyboard to piano" live-note
  path** (`AudioEngine::note_on`/`note_off` still always builds a plain
  `Voice::new_live`). Piano-Roll/step notes (the common case) get the full
  Bloom treatment; live preview doesn't yet.

## Bundled presets

Five starter presets (`data/plugins/bloom/`), one per category — Bass
("Acid Bass"), Synth Lead ("Saw Lead"), Drums ("Basic Kit"), Pads
("Analog Pad"), Keys ("Soft Piano") — copied from `Allodium-tauri/data/
instruments/`, with every `sample=` path adjusted from its own `../../
samples/...` to this repo's `../../samples/Old Samples/...` layout (this
repo's bundled LMMS samples sit one folder deeper than the original's).
Pinned by a test (`instrument::preset_loader`'s own module tests) that
every bundled preset actually parses and every region's sample resolves to
a real file on disk — not just eyeballed.

**Not done**: the original's full ~140-preset bundle. Only `sample=` paths
needed adjusting (not the presets' own envelope/filter/macro content), but
doing that by hand one file at a time for 140 files wasn't worth it this
session — scripting the same adjustment `gen-bundled-presets.py` already
does for generation would be the right follow-up, not a repeat of this
manual five.

**Licensing**: these presets only reference the bundled LMMS sample library,
which is GPL-2.0-or-later, not MIT — see `data/plugins/bloom/README.md` and
`data/samples/Old Samples/CREDITS.md`/`LICENSE`. That applies to the sample
audio files (and, transitively, any preset that only points at them); it
doesn't relicense this repo's own source, which stays MIT. One pre-existing
gap, not introduced by this stage: `data/samples/` (`CREDITS.md`/`LICENSE`
included) is `.gitignore`d wholesale, so that attribution currently only
exists on disk, not in git history — worth fixing separately if the sample
library itself is ever meant to ship with a fresh clone.

## Follow-up pass: presets' home, a real channel-rack bug, and the window's own feel

Three things fixed/reworked after the first pass landed, all from using it:

- **Presets moved**: `data/instruments/` → `data/plugins/bloom/`. Bloom is a
  plugin (`crate::plugin::BLOOM_ID`), and `file_browser.rs` already has a
  "plugins" tab over `data/plugins/` for exactly this kind of installed-
  plugin content — a second top-level folder for the same concept was just
  a second place to look. `.gitignore`'s blanket `data/plugins` became
  `data/plugins/*` plus `!data/plugins/bloom`, so the rest of that folder
  stays the usual gitignored drop-in spot for a user's own plugin content,
  while Bloom's own starter presets still ship with a fresh clone. Every
  preset's `sample=` path gained one more `../` for the deeper nesting.
- **A real bug**: a channel with Bloom assigned (and no sample of its own)
  kept showing the row's "Drop sample" placeholder and did nothing on
  audition-click. Both traced to the same root cause — `row.rs`'s label and
  `ChannelRack::audition` both only ever looked at `Channel::name`/
  `sample_path`, neither of which a Bloom-only channel necessarily has.
  Fixed on both ends: `assign_bloom`/`apply_preset` now set a channel's name
  (`"Bloom"`, or the preset's own name — mirrors `assign_sample`'s existing
  "dropping something new renames to match" convention) instead of leaving
  it for the row to paper over, and `audition` now resolves a preset's own
  regions (`instrument::preset_hits` at the step sequencer's reference
  pitch) when there's no plain sample to fall back to.
- **The Instrument window itself**: rebuilt around the same `widgets::dial`
  rotary control the Channel Rack's own pan/volume knobs use, not
  `scroll_field` text boxes — every ADSR/filter/macro knob is a real drag-
  to-turn dial now, sized larger (44px, 38px for the 8 macros) than the
  Channel Rack's own 24px ones, since this window has the room and nothing
  else competing for it. Needed its own drag-tracking slot on `ChannelRack`
  (`instrument_drag`, parallel to `channel_rack/drag.rs`'s `ActiveDrag` —
  see that field's own doc comment for why it has to be separate: this
  dialog is a window-level overlay outside `ChannelRack`'s own `Render`
  tree, so it wires its own mouse-move/up handlers rather than relying on
  anything bubbling through that tree). Gained its own identity color
  (`instrument_window::IDENTITY_COLOR`, a green "something's growing here"
  tint — same per-panel-identity convention `file_browser::IDENTITY_COLOR`
  already set) used consistently for the power switch's glow, section
  accent bars, the preset list's selected row, and now `channel_rack/row.rs`'s
  own sample-box tint + a small `Flower2` icon badge for any channel Bloom
  is actually assigned to — so a plugin-bearing channel reads as one at a
  glance in the rack, not just inside the dialog.

## Confirmed

`nix-shell --run "cargo build"`/`cargo test` clean — 44 tests (up from 24
before this stage), including the new envelope-loop tests, the SFZ
parser/region-select/voice-shape unit tests, the plugin-registry tests, and
the bundled-preset parse-and-resolve test. Not yet confirmed by ear (this
environment can't listen, per Stage 3's own note on that same limitation) —
worth a real listening pass once the app is open: assign Bloom to a channel,
load "Saw Lead" or "Analog Pad," and hold a long Piano-Roll note across the
sample's own loop point to hear the envelope-duration fix actually matter.
