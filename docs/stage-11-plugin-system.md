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
- `src/instrument_window.rs` — Bloom's own window, as an ordinary
  `floating_panel.rs` panel (`PanelKind::Bloom(channel_id)`, draggable/
  resizable/closable like Channel Rack/Piano Roll/Playlist/Mixer) rather
  than an in-app dialog it originally shipped as — see the "Follow-up"
  section below for why that changed.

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
- **No packs/downloadable instruments** (Allodium-tauri's `PackBrowser.svelte`,
  `src-tauri/src/packs.rs`) — a whole separate subsystem (GitHub-hosted
  catalogs, resumable per-file downloads) out of scope for "add a plugin
  system."
- **No macro-knob live-modulation readout** in the Instrument window — a
  macro's knob shows its preset-provided label but not how far a held
  modulation is currently pushing it. A preset-browser search box and a
  small amp-envelope preview graph were added in a later pass (see
  `src/instrument_window.rs`'s own module doc), so those are no longer
  gaps.

## Bundled presets

133 presets (`data/plugins/bloom/`) across 15 categories. Five are
hand-written starter presets — Bass ("Acid Bass"), Synth Lead ("Saw Lead"),
Drums ("Basic Kit"), Keys ("Soft Piano") — one per category not otherwise
covered by the generated set — copied from `Allodium-tauri/data/
instruments/`, with every `sample=` path adjusted from its own `../../
samples/...` to this repo's `../../../samples/Old Samples/...` layout (this
repo's preset root sits one folder deeper than the original's, and its
bundled LMMS samples sit one folder deeper again); plus a standalone
"Cowbell" (Drums), built from scratch around a synthesized sample
(`data/plugins/bloom/_samples/cowbell.wav`, `scripts/gen-cowbell.py`) rather
than ported from Allodium-tauri at all. The other 128 come from
`scripts/gen-bundled-presets.py`, a straight port of Allodium-tauri's own
script of the same name (same generator tables) pointed at this repo's own
preset root and sample layout — re-running it after editing the tables
rewrites (and prunes) only the presets it generates; the five hand-written
ones are untouched.
Pinned by a test (`instrument::preset_loader`'s own module tests) that
every bundled preset actually parses and every region's sample resolves to
a real file on disk — not just eyeballed.

**Licensing**: these presets only reference the bundled LMMS sample library,
which is GPL-2.0-or-later, not MIT — see `data/plugins/bloom/README.md` and
`data/samples/Old Samples/CREDITS.md`/`LICENSE`. That applies to the sample
audio files (and, transitively, any preset that only points at them); it
doesn't relicense this repo's own source, which stays MIT. One pre-existing
gap, not introduced by this stage: `data/samples/` (`CREDITS.md`/`LICENSE`
included) is `.gitignore`d wholesale, so that attribution currently only
exists on disk, not in git history — worth fixing separately if the sample
library itself is ever meant to ship with a fresh clone.

## Follow-up: a real "replays its own attack transient" bug in struck/plucked presets

Found once the preset count grew past the original 5: several presets built
on the `sampled_decay` archetype (plucked/struck instruments — guitar,
piano, bass, bells) set no SFZ `loop_mode` at all, and some of their own
`ampeg_decay`+`ampeg_release` tails genuinely outlast the raw recording
(`piano01.ogg` is ~0.9s against "Bright Piano"'s ~4.3s envelope). This
engine's own loop-range fallback (`audio::mod`'s `region_loop_range` —
anything *not* explicitly one-shot loops the whole sample, there specifically
so a long piano-roll/held note doesn't go silent early once a short drum
sample runs out) then wrapped these back to frame 0 and replayed the
strike's attack transient while the note was still ringing out — audible as
a repeating echo, not a single natural decay. Fixed by adding
`loop_mode=one_shot` to the `sampled_decay` archetype in
`scripts/gen-bundled-presets.py` and to the hand-written "Soft Piano" (same
shape, written before the archetype existed). Genuinely-sustained archetypes
(`sampled`, for organ/strings/pads/brass, which *do* need to loop to hold
past their own recorded length) are unaffected — only the decaying,
never-meant-to-loop ones were.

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

## Follow-up: Bloom on the QWERTY "typing keyboard to piano" live-note path

Previously a deliberate scope cut: `AudioEngine::note_on` always built a
plain `Voice::new_live`, so a Bloom channel playing live (QWERTY key-down,
or the Piano Roll's own click-to-preview, both funneling through
`ChannelRack::live_note_on`) got no preset regions, no envelope/filter
shaping — silence or the wrong thing entirely for a preset-only channel.

Closed by giving a live note the same treatment a scheduled Piano-Roll
note already gets, adapted for "no known end time":

- `ChannelRack::live_note_on` now resolves a channel's `InstrumentVoiceData`
  via `build_instrument_voice_data` (made `pub(crate)`, already used by
  `build_snapshot`/`build_song_snapshot`) the same way `audition` already
  resolves a preset for one-shot preview.
- `EngineMessage::LiveNoteOn` and `AudioEngine::note_on` carry that
  resolved instrument data (plus an now-optional plain sample, since a
  preset-only channel has none) across to the audio thread.
- `audio::mod`'s new `trigger_live_note` mirrors `trigger_instrument_note`'s
  preset-regions-or-plain-sample branching and filter/gain resolution, but
  with no fixed `duration_frames` to shape against — needing a new
  `Envelope::AdsrSustained` (real attack/decay stage like `Adsr`, but holds
  at `sustain_level` indefinitely until `LiveNoteOff` calls `release`,
  which starts the release ramp from whatever level the note was actually
  at — matters for a very short tap landing mid-attack).

## Follow-up: Bloom as a real floating panel, and QWERTY focus routing

Bloom originally shipped as a `gpui::component::dialog::Dialog` (see this
doc's own prior revision) rather than a fifth `floating_panel.rs`
`PanelKind` — deliberately, at the time, since a dialog needed no new
z-order/geometry bookkeeping for a window that was assumed to only ever
be open or closed. Converted to a real panel once that assumption stopped
holding: a dialog can't be dragged/resized/moved out of the way like
every other tool window in this app, and "which Bloom window is the user
currently looking at" needed a real answer for QWERTY-typing routing
(below) — which only the panel system's existing z-order already tracks.

- `floating_panel::PanelKind` gained a data-carrying `Bloom(u32)` variant
  (the channel it belongs to) — unlike the other four (one singleton
  `Entity` each), any number of Bloom panels can be open at once. This
  broke every `kind as u8` element-id cast in that module and `shell.rs`'s
  `toggle_pill` (Rust only allows a fieldless enum's own discriminant
  cast) — replaced with a new `PanelKind::id_tag()` method that also
  folds in the channel id so two Bloom panels' handles never collide.
- `shell.rs`'s `PanelGeometries` (previously one fixed field per panel)
  gained a `bloom: HashMap<u32, PanelGeometry>` side table, since there's
  no fixed slot to put a dynamic per-channel set of windows in.
- Opening/raising a Bloom window from `channel_rack/row.rs`'s "Plugins"
  menu or sample-box double-click now goes through a new
  `ChannelRackEvent::OpenBloom(channel_id)`, relayed by `AppShell` into
  `PanelKind::Bloom(channel_id)`'s own open+focus — the exact same
  indirection `OpenPianoRoll` already used, for the same reason: only
  `AppShell` owns panel z-order/open state.
- `AudioEngine`'s QWERTY "typing keyboard to piano" handler
  (`toolbar::on_qwerty_key_down`) now prefers a new `AppShell::
  frontmost_bloom_channel()` (the single frontmost floating window, if
  it's a Bloom one that's actually open) over `ChannelRack::
  selected_channel_id()` — so typing with a Bloom window focused plays
  *that* channel's sound, not whatever's merely selected in the Channel
  Rack behind it. Falls back to the old selected-channel behavior
  whenever no Bloom window is frontmost, unchanged.

## Follow-up: standard VCF + filter envelope closed, plus a new insert-effects chain

Closed the two filter-related scope cuts above, and added four new
insert effects (pitch shift, delay, reverb, limiter) the engine never had
at all before — user request: "pitch shifting, a standard VCF, a filter
envelope, delay, reverb and limiter."

- `audio::mod`'s filter (renamed `BiquadLowpass` → `Biquad`) is now a
  real 3-mode RBJ topology (`BiquadKind::{Lowpass,Highpass,Bandpass}`,
  mapped straight from `instrument::FilterType`) instead of lowpass-only
  — `trigger_instrument_note`/`trigger_live_note` build whichever kind
  the preset/channel actually asked for, closing "Highpass/bandpass
  filter types fall back to unfiltered."
- The filter envelope (`instrument::FilterShape`'s already-existing
  `env_depth`/`env_attack`/`env_decay`) now actually sweeps cutoff —
  `Voice::filter_env` (a new `FilterEnv`, an attack→decay-to-zero shape
  with no sustain stage, same as SFZ's own `fileg` opcodes) recomputes
  `Biquad::set_cutoff` every 32 frames (a block update, the standard way
  to amortize a sweeping filter's trig cost — not every sample).
  `Biquad::set_cutoff` recomputes coefficients in place, leaving the
  running `x1/x2/y1/y2` state untouched, so the sweep doesn't click at
  every recompute.
- New `instrument::EffectsSettings` (nested on `InstrumentSettings`):
  pitch shift (semitones + mix), delay (time/feedback/mix), reverb
  (size/damping/mix), limiter (threshold/release) — each independently
  on/off, run in that fixed order. Every numeric field has its own
  `#[serde(default = "...")]` (not just `bool::default()` for `enabled`),
  so a project saved before this struct existed still lands on a
  musically sensible knob position the first time a user switches a
  never-touched effect on, rather than `0.0`.
- New `src/audio/effects.rs` — none of these are ports (neither this
  engine nor Allodium-tauri ever had any of them; Allodium-tauri's own
  `docs/instrument.md` lists "effects (reverb/delay/chorus...)" as a
  stretch-scope item it never built either), just standard, well-known
  DSP shapes sized to be cheap enough per-channel on the real-time
  thread:
  - **Pitch shift**: a dual-tap granular shifter — two overlapping
    windowed reads of a short ring buffer, antiphase-offset so one tap
    is always near its window's peak while the other resets, no FFT.
  - **Delay**: a plain stereo feedback delay, each channel's own ring
    buffer feeding back into itself (no ping-pong).
  - **Reverb**: Freeverb's own topology (Jezar at Dreampoint's
    public-domain design: parallel combs with a damped feedback lowpass,
    into series allpasses, stereo via a small comb-length offset between
    ears) scaled down to 4 combs + 2 allpasses per ear instead of the
    original's 8+4, to keep the module small.
  - **Limiter**: feed-forward, no lookahead, instant attack + exponential
    release — the standard "simple limiter" shape, same simplification
    this engine's existing master-bus `tanh` soft-clip already leans on
    elsewhere.
- Wiring (`audio::mod`): a voice tags itself with `effects: Option<Arc
  <EffectsSettings>>` at trigger time whenever its channel's
  `EffectsSettings::any_enabled()`. Per output frame, such voices
  accumulate into a small scratch `Vec` (`fx_accum` — not a `HashMap`,
  since at most a handful of channels have effects active in any one
  frame) keyed by channel id instead of going straight to their bus; once
  every voice has rendered, each entry runs through that channel's own
  persistent `ChannelFx` (`channel_fx: HashMap<channel_id, ChannelFx>`,
  inserted lazily and never evicted, so a delay/reverb tail already
  ringing survives an unrelated settings edit) before joining its bus.
  Every other voice (no Bloom, or Bloom with every effect off) takes the
  pre-existing direct-to-bus path, completely unchanged — this only costs
  anything on a channel that actually turned an effect on.
- Instrument window: the filter envelope's three dials joined the
  existing Cutoff/Resonance/Tune knob group (one filter unit, not a
  separate section) instead of getting their own box; a new "Effects"
  section holds the four new effects, each its own small on/off pill
  (same sliding-dot shape as the header's power switch, just smaller)
  plus dials — dimmed, not hidden, while off, so a muscle-memory drag
  still sets an effect up before switching it on. Removed the
  now-closed "Highpass/Bandpass are stored but play unfiltered in this
  build" caveat text.

## Confirmed

`nix-shell --run "cargo build"`/`cargo test` clean — 56 tests (up from 24
before this stage, 46 before the VCF/filter-envelope/effects-chain
follow-up above), including the new envelope-loop tests, the
`AdsrSustained` live-note envelope tests, the SFZ parser/region-select/
voice-shape unit tests, the plugin-registry tests, the bundled-preset
parse-and-resolve test, a highpass/lowpass frequency-response test, a
`Biquad::set_cutoff`-preserves-running-state test, a filter-envelope
sweep test, and per-effect DSP tests (pitch shifter, delay echo timing,
limiter threshold, reverb tail). Not yet confirmed by ear (this
environment can't listen, per Stage 3's own note on that same limitation) —
worth a real listening pass once the app is open: assign Bloom to a channel,
load "Saw Lead" or "Analog Pad," and hold a long Piano-Roll note across the
sample's own loop point to hear the envelope-duration fix actually matter,
plus a pass over the new Effects section (pitch shift/delay/reverb/limiter)
and the filter envelope sweep on a bright preset like "Angry Saw Lead."

## Follow-up: "Soft Piano" sounded clipped, got a real long piano sample instead of a hack

A later session tried to fix `piano01.ogg` being too short for "Soft
Piano"'s own envelope (the `sampled_decay`/one-shot gap noted above) by
making `region_loop_range` loop a one-shot region's last 150ms once a held
note outlasted it. Reverted — that's a blind splice-point loop (no attempt
to find a clean cycle in the waveform), audible as clipping/buzzing, and it
doesn't address the actual problem (the sample being too short), just hides
it worse.

The real fix was content, not engine code: `voice.rs`'s `region_loop_range`
is back to its pre-hack state (`None` for a one-shot region with no loop
points — Stage 11's original "ring to the sample's own natural end," no
special case). "Soft Piano" now uses 66 real per-note recordings (2
velocity layers each) from the FreePats project's CC0 "Upright Piano KW"
sound bank instead of the two LMMS samples — long enough per note (2-9s)
that the preset's ~1.75s envelope decays naturally within the recording,
same as a real piano. Low notes keep the bank's own hand-picked
`loop_start`/`loop_end` for indefinite sustain on a held note; everything
else rings to its own end. See `data/samples/Old Samples/CREDITS.md`'s
own entry for sourcing/license (CC0 1.0, transcoded FLAC→Ogg Vorbis,
frame counts verified unchanged so the original loop points still line up).

One candidate considered and rejected: a local `local_samples/Legacy/
Instruments/Piano/Piano 1` folder with 88 long per-key recordings looked
perfect, but its `.dwp` header identifies it as an Image-Line (FL Studio)
DirectWave commercial patch (`C:\Users\Frederic\...\Image-Line\...
\directwave\Piano 1.dwp`) — not freely licensed, so not safe to bundle.

Pre-existing gap this doesn't fix: `data/samples` is still `.gitignore`d
wholesale (noted above), so these new CC0 files — small enough to
plausibly get the same un-ignore treatment `_samples/cowbell.wav` got —
still only exist on disk here, not in git history.
