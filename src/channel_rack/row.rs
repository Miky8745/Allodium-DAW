//! One channel row: mute/solo dot, pan/volume dials, mixer-track route,
//! sample box (audition/rename/recolor/delete live here), the row
//! select-toggle, and the 16-step sequencer. Ports `ChannelRow.svelte`.

use gpui::assets::IconName;
use gpui::component::input::Input;
use gpui::component::menu::{ContextMenuExt, PopupMenuItem};
use gpui::component::{Icon, InteractiveElementExt as _, Sizable};
use gpui::{
    App, ClickEvent, Context, Div, Entity, Focusable, Hsla, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels,
    Point, Render, ScrollEvent, Styled, Window, div, prelude::*, px,
};

use crate::color_utils::{contrast_text_color, hsl_to_rgb_u32};
use crate::file_browser::SampleDragPayload;
use crate::project::{Note, STEP_PITCH};
use crate::theme;
use crate::widgets::{dial, scroll_field};

use super::drag::ParamKind;
use super::{ChannelRack, ChannelRackEvent};

/// Same per-entry-unique-id scheme as `piano_roll.rs`'s own `next_note_id`
/// — duplicated rather than shared, since each is private to its own
/// module and the two have no other reason to depend on each other.
fn next_note_id(notes: &[Note]) -> u32 {
    notes.iter().map(|n| n.id).max().unwrap_or(0) + 1
}

/// The step sequencer's own per-step cell width, shared with
/// `render_piano_preview`'s `CELL_W` so a piano-roll-authored channel's
/// mini preview still lines up step-for-step with a real step row above/
/// below it in the same rack.
const STEP_CELL_W: f32 = 20.0;

/// Whether a step-shaped note (the step sequencer's own domain: fixed
/// pitch, exactly one step long) sits at `step` — used both to light up
/// the step button and to find/remove it on toggle-off. Doesn't touch an
/// arbitrary piano-roll note of a different pitch/length that happens to
/// start at the same step; see `set_step`'s doc comment.
fn step_note_index(notes: &[Note], step: usize) -> Option<usize> {
    notes.iter().position(|n| n.pitch == STEP_PITCH && n.length == 1.0 && n.start as usize == step)
}

/// Carried by `on_drag`/`on_drop` on a row's select square (`row.rs`'s
/// `render_row`) to reorder channels by dragging one square onto another
/// — deliberately its own payload type, distinct from `SampleDragPayload`,
/// so a sample dragged in from the File Browser can never be mistaken for
/// a channel being reordered (and vice versa) by the `drag_over`/`on_drop`
/// type matching.
#[derive(Clone)]
struct ChannelDragPayload {
    channel_id: u32,
}

/// The floating ghost shown under the cursor while dragging a select
/// square to reorder channels — GPUI's drag API requires a real view, not
/// just a style, to render this (same reason `SampleDragPreview` exists).
struct ChannelDragPreview;

impl Render for ChannelDragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().w(px(14.0)).h(px(14.0)).rounded(theme::RADIUS_XS).border_1().border_color(theme::accent()).bg(theme::accent().alpha(0.5))
    }
}

fn channel_drag_preview(_payload: &ChannelDragPayload, _offset: Point<Pixels>, _window: &mut Window, cx: &mut App) -> Entity<ChannelDragPreview> {
    cx.new(|_| ChannelDragPreview)
}

/// Whether a channel's notes were drawn in the Piano Roll (arbitrary
/// pitch/length) rather than toggled on/off in the step sequencer here —
/// anything that isn't the exact `{ pitch: STEP_PITCH, length: 1.0 }`
/// shape `step_note_index` looks for. The step row can only ever show
/// on/off per step, so it can't represent such a channel faithfully; it
/// gets the mini piano-roll strip (`render_piano_preview`) instead.
fn is_piano_roll_authored(notes: &[Note]) -> bool {
    notes.iter().any(|n| n.pitch != STEP_PITCH || n.length != 1.0)
}

/// A read-only miniature of a channel's Piano Roll content, shown in the
/// step row's place when `is_piano_roll_authored` says the step grid can't
/// represent it: one plain background panel spanning the pattern (not the
/// step row's per-step on/off blocks — those read as a step grid, which
/// this channel isn't one of), with a thin playhead marker and each note
/// drawn as a small bar on top — x in the same step-unit scale the step
/// row uses, y auto-scaled to the channel's own pitch range (not the full
/// keyboard) padded to at least an octave, so a single held note still
/// draws as a visible bar instead of a hairline pinned to one edge.
fn render_piano_preview(id: u32, notes: &[Note], step_count: usize, current_step: f64) -> Div {
    const CELL_W: f32 = STEP_CELL_W;
    const GAP: f32 = 4.0;
    const ROW_H: f32 = 28.0;
    const NOTE_H: f32 = 3.0;

    let total_w = step_count as f32 * (CELL_W + GAP) - GAP;
    let mut preview = div()
        .relative()
        .w(px(total_w.max(0.0)))
        .h(px(ROW_H))
        .rounded(theme::RADIUS_XS)
        .bg(theme::STEP_OFF_GREY);

    if current_step >= 0.0 && current_step < step_count as f64 {
        // A thin line, at the exact (unfloored) playback position in the
        // same step-unit scale the notes below use — not the step row's
        // own per-step ring (this preview has no per-step cells to ring),
        // and not snapped to a step boundary, so it sweeps continuously
        // across a step's width instead of jumping from one step to the
        // next the way the step row's own playhead does.
        let x = current_step as f32 * (CELL_W + GAP);
        preview = preview.child(
            div().id(("piano-preview-playhead", id as usize)).absolute().left(px(x)).top_0().w(px(2.0)).h(px(ROW_H)).bg(theme::accent_hover()),
        );
    }

    let pitch_min = notes.iter().map(|n| n.pitch).min().unwrap_or(STEP_PITCH);
    let pitch_max = notes.iter().map(|n| n.pitch).max().unwrap_or(STEP_PITCH);
    let span = (pitch_max - pitch_min).max(12) as f32;
    let mid = (pitch_min + pitch_max) as f32 / 2.0;
    let lo = mid - span / 2.0;

    for (note_idx, note) in notes.iter().enumerate() {
        let x = note.start as f32 * (CELL_W + GAP);
        let w = (note.length as f32 * (CELL_W + GAP) - GAP).max(2.0);
        let t = ((note.pitch as f32 - lo) / span).clamp(0.0, 1.0);
        let y = (1.0 - t) * (ROW_H - NOTE_H);
        preview = preview.child(
            div()
                .id(("piano-preview-note", (id as usize) * 10_000 + note_idx))
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(w))
                .h(px(NOTE_H))
                .rounded(theme::RADIUS_XS)
                .bg(theme::accent()),
        );
    }
    preview.flex_none()
}

/// Blends two colors channel-by-channel, `t = 0` giving `from` and `t = 1`
/// giving `to` — used to fade a just-fired step's flash back down to its
/// resting color.
fn lerp_hsla(from: Hsla, to: Hsla, t: f32) -> Hsla {
    let t = t.clamp(0.0, 1.0);
    Hsla {
        h: from.h + (to.h - from.h) * t,
        s: from.s + (to.s - from.s) * t,
        l: from.l + (to.l - from.l) * t,
        a: from.a + (to.a - from.a) * t,
    }
}

impl ChannelRack {
    /// Left/right mousedown on a step button set it on/off explicitly
    /// (rather than toggling) — Allodium-tauri's own `stepMousedown`: left
    /// always activates (and auditions), right always erases, so a quick
    /// left-right flick never leaves a step in the wrong state the way a
    /// plain toggle could. A step is just a `Note { pitch: STEP_PITCH,
    /// length: 1.0, .. }` — the step row and the Piano Roll are the same
    /// backend, so this only ever touches a note matching that exact
    /// shape, never an arbitrary note drawn in the Piano Roll that happens
    /// to start at the same step.
    /// `audition` is only ever `true` from the initial mousedown, never
    /// from the drag-paint `on_mouse_move` that repeats this call for every
    /// step the pointer crosses while a button stays held — so painting a
    /// run of steps in one drag plays the sample once, at the start of the
    /// gesture, rather than once per step it turns on along the way.
    fn set_step(&mut self, channel_id: u32, step: usize, active: bool, audition: bool, cx: &mut Context<Self>) {
        let entry = self.content_for(channel_id);
        let existing = step_note_index(&entry.notes, step);
        match (active, existing) {
            (true, None) => {
                let id = next_note_id(&entry.notes);
                entry.notes.push(Note { id, pitch: STEP_PITCH, start: step as f64, length: 1.0, velocity: 1.0, ..Default::default() });
            }
            (false, Some(idx)) => {
                entry.notes.remove(idx);
            }
            _ => {}
        }
        if active && audition {
            self.audition(channel_id);
        }
        // Grows the pattern when a step reaches its current last bar, or
        // shrinks it back down once trailing bars go empty again (e.g.
        // right-click-erasing the last note in one) — always exactly one
        // spare empty bar past the content, mirroring
        // `PianoRoll::commit_live`'s own call.
        self.sync_pattern_length(cx);
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Fills every Nth step (0, N, 2N, …), clearing the rest — the row
    /// context menu's "Fill every N steps" (N = 2/4/8). Only ever adds/
    /// removes step-shaped notes (see `set_step`'s doc comment); any other
    /// note the Piano Roll drew for this channel is untouched. Never fills
    /// the pattern's own last bar — that's always `sync_pattern_length`'s
    /// spare empty bar, so a fill leaves it empty rather than immediately
    /// re-triggering its own growth.
    fn fill_every(&mut self, channel_id: u32, n: usize, cx: &mut Context<Self>) {
        let step_count = self.pattern_length_steps() as usize;
        let bar_steps = (self.beats_per_bar() as usize) * 4;
        let fill_count = step_count.saturating_sub(bar_steps);
        let entry = self.content_for(channel_id);
        entry.notes.retain(|note| !(note.pitch == STEP_PITCH && note.length == 1.0 && (note.start as usize) < step_count));
        let mut next_id = next_note_id(&entry.notes);
        for i in (0..fill_count).step_by(n) {
            entry.notes.push(Note { id: next_id, pitch: STEP_PITCH, start: i as f64, length: 1.0, velocity: 1.0, ..Default::default() });
            next_id += 1;
        }
        self.sync_pattern_length(cx);
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    fn toggle_mute(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            ch.muted = !ch.muted;
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Single-solo, matching the original: soloing one channel clears
    /// every other channel's solo instead of allowing several at once —
    /// except ctrl+clicking the mute button of the channel *already*
    /// soloed this way un-solos back to whatever was soloed right before,
    /// rather than just clearing everything (see `pre_solo_state`'s own
    /// doc comment).
    fn toggle_solo(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        let was_soloed = self.project.channels.items.iter().find(|c| c.id == channel_id).map(|c| c.soloed).unwrap_or(false);
        if was_soloed {
            let restore = self.pre_solo_state.take().unwrap_or_default();
            for ch in &mut self.project.channels.items {
                ch.soloed = restore.contains(&ch.id);
            }
        } else {
            self.pre_solo_state = Some(self.project.channels.items.iter().filter(|c| c.soloed).map(|c| c.id).collect());
            for ch in &mut self.project.channels.items {
                ch.soloed = ch.id == channel_id;
            }
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Forces `channel_id` to be the only soloed channel, remembering
    /// whatever solo set was active beforehand (same `pre_solo_state`
    /// mechanism `toggle_solo` uses) — used by the Piano Roll's own Play
    /// button (`piano_roll.rs`'s `toggle_solo_play`), which solos the open
    /// channel for the duration of playback rather than toggling solo via
    /// this row's own mute dot. A no-op if `channel_id` is already the
    /// sole soloed channel.
    pub fn solo_only(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        let already_only = self.project.channels.items.iter().all(|c| c.soloed == (c.id == channel_id));
        if already_only {
            return;
        }
        self.pre_solo_state = Some(self.project.channels.items.iter().filter(|c| c.soloed).map(|c| c.id).collect());
        for ch in &mut self.project.channels.items {
            ch.soloed = ch.id == channel_id;
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Undoes `solo_only`: restores whatever solo set was active right
    /// before it, or clears solo entirely if there was nothing to restore.
    pub fn restore_solo(&mut self, cx: &mut Context<Self>) {
        let restore = self.pre_solo_state.take().unwrap_or_default();
        for ch in &mut self.project.channels.items {
            ch.soloed = restore.contains(&ch.id);
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// The row `.sel-btn` toggle's ctrl/shift-click range selection —
    /// ports `ChannelRack.svelte`'s `handleSelect` verbatim.
    fn select_row(&mut self, idx: usize, channel_id: u32, modifiers: gpui::Modifiers, cx: &mut Context<Self>) {
        if modifiers.control {
            if !self.multi_selected.remove(&channel_id) {
                self.multi_selected.insert(channel_id);
            }
        } else if modifiers.shift {
            if let Some(last) = self.last_select_idx {
                let ids: Vec<u32> = self.project.channels.items.iter().map(|c| c.id).collect();
                let (lo, hi) = (last.min(idx), last.max(idx));
                self.multi_selected = ids.get(lo..=hi).map(|s| s.iter().copied().collect()).unwrap_or_default();
            } else {
                self.multi_selected = std::iter::once(channel_id).collect();
            }
        } else {
            self.multi_selected = std::iter::once(channel_id).collect();
        }
        self.last_select_idx = Some(idx);
        cx.notify();
    }

    fn remove_channel(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        self.project.channels.items.retain(|c| c.id != channel_id);
        self.project.content.items.retain(|e| e.channel_id != channel_id);
        self.multi_selected.remove(&channel_id);
        if self.selected_channel_id == Some(channel_id) {
            self.selected_channel_id = self.project.channels.items.first().map(|c| c.id);
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Dragging one row's select square onto another's reorders the
    /// channel list — moves `dragged_id` to sit at `target_id`'s current
    /// position, shifting everything between. A no-op if either id is
    /// missing or they're the same channel (dropping a square on itself).
    fn reorder_channel(&mut self, dragged_id: u32, target_id: u32, cx: &mut Context<Self>) {
        if dragged_id == target_id {
            return;
        }
        let Some(from) = self.project.channels.items.iter().position(|c| c.id == dragged_id) else { return };
        let channel = self.project.channels.items.remove(from);
        let to = self.project.channels.items.iter().position(|c| c.id == target_id).unwrap_or(from);
        self.project.channels.items.insert(to, channel);
        self.save();
        cx.notify();
    }

    fn start_rename(&mut self, channel_id: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ch) = self.project.channels.items.iter().find(|c| c.id == channel_id) else { return };
        let name = ch.name.clone();
        self.rename_input.update(cx, |s, cx| s.set_value(name, window, cx));
        self.renaming_channel_id = Some(channel_id);
        self.rename_input.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Enter or losing focus commits — this view has no Escape-cancels-
    /// without-saving affordance the way the original's popup-menu-based
    /// rename did (`InputState`'s own `InputEvent` has no Escape/cancel
    /// variant to hook), so this is a deliberate simplification, not a
    /// missed port. Called from `ChannelRack::new`'s own subscription to
    /// `rename_input`, hence `pub(super)`.
    pub(super) fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.renaming_channel_id.take() else { return };
        let value = self.rename_input.read(cx).value().trim().to_string();
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == id) {
            ch.name = value; // empty clears back to the auto-derived sample label
        }
        self.save();
        cx.notify();
    }

    /// "Recolor randomly" — ports `randomColorfulHex()` as a deterministic
    /// hue walk (see `recolor_seed`'s own doc comment) rather than pulling
    /// in a `rand` dependency for one context-menu item.
    fn recolor_randomly(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        self.recolor_seed = self.recolor_seed.wrapping_add(1);
        const GOLDEN_RATIO_CONJUGATE: f32 = 0.618_034;
        let hue = ((channel_id as f32 + self.recolor_seed as f32 * 7.0) * GOLDEN_RATIO_CONJUGATE).fract();
        let rgb = hsl_to_rgb_u32(hue, 0.55, 0.55);
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            ch.color = rgb;
        }
        self.save();
        cx.notify();
    }

    /// Cycles a channel's mixer routing forward through Master → track 1 →
    /// track 2 → … → back to Master — the row's sample-adjacent "route"
    /// readout's click behavior. `cycle_channel_route_by` (scroll) is the
    /// closer port of the original's `ScrollField`; this wrapping version
    /// stays for a single click to still do something sensible.
    fn cycle_channel_route(&mut self, channel_id: u32, cx: &mut Context<Self>) {
        let mut targets: Vec<u32> = vec![0];
        targets.extend(self.project.mixer_tracks.items.iter().map(|t| t.id));
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            let pos = targets.iter().position(|t| *t == ch.mixer_track).unwrap_or(0);
            ch.mixer_track = targets[(pos + 1) % targets.len()];
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    /// Steps a channel's mixer routing by `delta` targets, clamped (not
    /// wrapped) at either end — ports `ChannelRow.svelte`'s mixer-track
    /// `ScrollField`'s own clamped-range scroll behavior.
    fn cycle_channel_route_by(&mut self, channel_id: u32, delta: i32, cx: &mut Context<Self>) {
        let mut targets: Vec<u32> = vec![0];
        targets.extend(self.project.mixer_tracks.items.iter().map(|t| t.id));
        if let Some(ch) = self.project.channels.items.iter_mut().find(|c| c.id == channel_id) {
            let pos = targets.iter().position(|t| *t == ch.mixer_track).unwrap_or(0) as i32;
            let new_pos = (pos + delta).clamp(0, targets.len() as i32 - 1);
            ch.mixer_track = targets[new_pos as usize];
        }
        self.push_snapshot();
        self.save();
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_row(
        &mut self,
        idx: usize,
        id: u32,
        _playing: bool,
        current_step: i64,
        current_step_f64: f64,
        fired_fade: f32,
        pattern_id: u32,
        name_col_width: f32,
        rack: &Entity<ChannelRack>,
        cx: &mut Context<Self>,
    ) -> Div {
        let ch = self.project.channels.items.iter().find(|c| c.id == id).unwrap().clone();
        let notes = self
            .project
            .content
            .items
            .iter()
            .find(|e| e.pattern_id == pattern_id && e.channel_id == id)
            .map(|e| e.notes.clone())
            .unwrap_or_default();

        let step_count = self.pattern_length_steps() as usize;
        let grid_content: gpui::AnyElement = if is_piano_roll_authored(&notes) {
            render_piano_preview(id, &notes, step_count, current_step_f64).into_any_element()
        } else {
            let mut step_row = div().flex().flex_row().gap_1();
            for i in 0..step_count {
                let on = step_note_index(&notes, i).is_some();
            let is_current = current_step == i as i64;
            // 4-step beat-group banding, matching the Piano Roll's own
            // beat-group shading — the two grids should read as one
            // system, not two unrelated ones.
            let in_even_group = (i / 4) % 2 == 0;
            let bg = match (on, in_even_group) {
                (true, _) => theme::accent(),
                (false, true) => theme::STEP_OFF_GREY,
                (false, false) => theme::STEP_OFF_ORANGE,
            };
            step_row = step_row.child(
                div()
                    .id(("step", (id as usize) * 100 + i))
                    .w(px(STEP_CELL_W))
                    .h(px(28.0))
                    .rounded(theme::RADIUS_XS)
                    .bg(bg)
                    // The playhead marker: a bright ring around whichever
                    // step is currently playing. `accent_text()` (a
                    // near-black tint, meant for text drawn *on top of* an
                    // accent-filled surface) reads as an almost invisible
                    // black outline here instead of a highlight — use the
                    // same lightened `accent_hover()` the "just fired"
                    // select-indicator flash already uses, so the playhead
                    // is actually visible against every step color.
                    .when(is_current, |d| d.border_2().border_color(theme::accent_hover()))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::BG_PILL_HOVER))
                    .on_mouse_down(MouseButton::Left, cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.painting_step = true;
                        this.set_step(id, i, true, true, cx);
                    }))
                    .on_mouse_down(MouseButton::Right, cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                        this.painting_step = true;
                        this.set_step(id, i, false, false, cx);
                    }))
                    // Dragging across steps with a button still held paints
                    // them the same way clicking each one individually
                    // would, so a left/right-drag across the row fills or
                    // erases a run of steps in one motion instead of
                    // requiring a separate click per step. Gated on
                    // `painting_step` (set only by this row's own
                    // mousedown above), not just `ev.pressed_button` —
                    // otherwise an unrelated drag that happens to pass the
                    // pointer over the step grid with a button still held,
                    // e.g. resizing this panel, would paint steps too.
                    .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _, cx| {
                        if !this.painting_step {
                            return;
                        }
                        match ev.pressed_button {
                            Some(MouseButton::Left) => this.set_step(id, i, true, false, cx),
                            Some(MouseButton::Right) => this.set_step(id, i, false, false, cx),
                            _ => {}
                        }
                    })),
            );
        }
            step_row.flex_none().into_any_element()
        };

        let name_label = if !ch.name.is_empty() {
            ch.name.clone()
        } else if ch.plugin == crate::plugin::BLOOM_ID {
            "Bloom".to_string()
        } else {
            "Drop sample".to_string()
        };
        let is_renaming = self.renaming_channel_id == Some(id);
        let is_multi_selected = self.multi_selected.contains(&id);
        let is_piano_target = self.selected_channel_id == Some(id);

        let sample_box: gpui::AnyElement = if is_renaming {
            div()
                .id(("rename", id as usize))
                .w(px(name_col_width))
                .h(px(28.0))
                .rounded(theme::RADIUS_XS)
                .border_1()
                .border_color(theme::accent())
                .bg(theme::BG_APP.alpha(0.6))
                .flex()
                .items_center()
                .px_2()
                .child(Input::new(&self.rename_input).appearance(false).text_size(px(11.0)))
                .into_any_element()
        } else {
            let rack_open = rack.clone();
            let rack_fill2 = rack.clone();
            let rack_fill4 = rack.clone();
            let rack_fill8 = rack.clone();
            let rack_rename = rack.clone();
            let rack_recolor = rack.clone();
            let rack_delete = rack.clone();
            let rack_bloom = rack.clone();
            let rack_remove_plugin = rack.clone();
            let has_plugin = !ch.plugin.is_empty();
            div()
                .id(("sample", id as usize))
                .w(px(name_col_width))
                .h(px(28.0))
                .rounded(theme::RADIUS_XS)
                .border_1()
                .border_color(theme::BORDER)
                .when(ch.color != 0, |d| d.bg(gpui::rgb(ch.color)))
                .when(ch.color == 0 && !has_plugin, |d| d.bg(theme::BG_APP.alpha(0.5)))
                // A Bloom-assigned channel with no custom color gets a
                // faint tint in its own identity color instead of the
                // plain default background — the row-level cue that
                // something besides "just a sample" is attached here,
                // matching the Instrument window's own identity color.
                .when(ch.color == 0 && has_plugin, |d| d.bg(crate::instrument_window::IDENTITY_COLOR.alpha(0.16)))
                .when(is_piano_target, |d| d.border_color(theme::accent()))
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .overflow_hidden()
                .cursor_default()
                .text_size(px(11.0))
                .text_color(if ch.color != 0 { contrast_text_color(ch.color) } else { theme::MAIN_TEXT })
                .when(has_plugin, |d| d.child(Icon::new(IconName::Flower2).small().text_color(crate::instrument_window::IDENTITY_COLOR)))
                .child(name_label)
                // Dropping a sample dragged from the File Browser here
                // replaces this channel's sample in place — see
                // `ChannelRack::assign_sample`.
                .drag_over::<SampleDragPayload>(|style, _, _, _| style.border_color(theme::accent()).bg(theme::accent().alpha(0.18)))
                .on_drop(cx.listener(move |this, payload: &SampleDragPayload, _, cx| {
                    this.assign_sample(id, std::path::PathBuf::from(payload.path.clone()), cx);
                }))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _: &MouseDownEvent, _, _| this.audition(id)))
                // Double-click: opens the assigned plugin's own window
                // (today, always Bloom — `ChannelRack::open_bloom_window`,
                // which raises `PanelKind::Bloom(id)` via `AppShell`) when
                // one is assigned, or the Piano Roll otherwise — ports
                // Allodium-tauri's own "double-clicking the sample field
                // opens the assigned plugin, or the Piano Roll when
                // there is none."
                .on_click(cx.listener(move |this, ev: &ClickEvent, _window, cx| {
                    if ev.click_count() >= 2 {
                        if has_plugin {
                            this.open_bloom_window(id, cx);
                        } else {
                            this.select_channel(id, cx);
                        }
                    }
                }))
                .context_menu(move |menu, _, _| {
                    menu.item(PopupMenuItem::new("Open in Piano Roll").on_click({
                        let rack = rack_open.clone();
                        move |_, _, cx: &mut App| rack.update(cx, |r, cx| r.select_channel(id, cx))
                    }))
                    .separator()
                    .item(PopupMenuItem::new("Plugins: Bloom").on_click({
                        let rack = rack_bloom.clone();
                        move |_, _window, cx: &mut App| {
                            rack.update(cx, |r, cx| {
                                r.assign_bloom(id, cx);
                                r.open_bloom_window(id, cx);
                            });
                        }
                    }))
                    .item(PopupMenuItem::new("Remove plugin").on_click({
                        let rack = rack_remove_plugin.clone();
                        move |_, _, cx: &mut App| rack.update(cx, |r, cx| r.remove_plugin(id, cx))
                    }))
                    .separator()
                    .item(PopupMenuItem::new("Fill every 2 steps").on_click({
                        let rack = rack_fill2.clone();
                        move |_, _, cx: &mut App| rack.update(cx, |r, cx| r.fill_every(id, 2, cx))
                    }))
                    .item(PopupMenuItem::new("Fill every 4 steps").on_click({
                        let rack = rack_fill4.clone();
                        move |_, _, cx: &mut App| rack.update(cx, |r, cx| r.fill_every(id, 4, cx))
                    }))
                    .item(PopupMenuItem::new("Fill every 8 steps").on_click({
                        let rack = rack_fill8.clone();
                        move |_, _, cx: &mut App| rack.update(cx, |r, cx| r.fill_every(id, 8, cx))
                    }))
                    .separator()
                    .item(PopupMenuItem::new("Rename").on_click({
                        let rack = rack_rename.clone();
                        move |_, window, cx: &mut App| rack.update(cx, |r, cx| r.start_rename(id, window, cx))
                    }))
                    .item(PopupMenuItem::new("Recolor randomly").on_click({
                        let rack = rack_recolor.clone();
                        move |_, _, cx: &mut App| rack.update(cx, |r, cx| r.recolor_randomly(id, cx))
                    }))
                    .separator()
                    .item(PopupMenuItem::new("Delete channel").on_click({
                        let rack = rack_delete.clone();
                        move |_, _, cx: &mut App| rack.update(cx, |r, cx| r.remove_channel(id, cx))
                    }))
                })
                .into_any_element()
        };

        div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme::BORDER.alpha(0.4))
            .when(is_multi_selected, |d| d.bg(theme::accent().alpha(0.08)))
            .hover(|s| if is_multi_selected { s } else { s.bg(theme::BG_PILL.alpha(0.3)) })
            // Mute dot: plain click mutes; ctrl+click solos instead —
            // single-solo (`toggle_solo`), so soloing un-solos whichever
            // other channel was soloed. Ports `ChannelRow.svelte`'s
            // `toggleMuteOrSolo`.
            .child(
                div()
                    .id(("mute", id as usize))
                    .w(px(12.0))
                    .h(px(12.0))
                    .rounded_full()
                    .cursor_pointer()
                    .bg(if ch.soloed { theme::secondary() } else if ch.muted { theme::BTN_BORDER } else { theme::accent() })
                    .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| {
                        if ev.modifiers().control {
                            this.toggle_solo(id, cx);
                        } else {
                            this.toggle_mute(id, cx);
                        }
                    })),
            )
            .child(dial(
                ("pan", id as usize),
                ParamKind::Pan.name(),
                ParamKind::Pan.value_text(ch.pan),
                ch.pan,
                ParamKind::Pan.max(),
                ParamKind::Pan.sweep_start(),
                ParamKind::Pan.sweep_degrees(),
                24.0,
                cx.listener(move |this, ev: &MouseDownEvent, _, _| this.begin_param_drag(id, ParamKind::Pan, f32::from(ev.position.y))),
                {
                    let rack = rack.clone();
                    move |_: &mut Window, cx: &mut App| rack.update(cx, |r, cx| r.reset_param(id, ParamKind::Pan, cx))
                },
                cx.listener(move |_this, (hovering, name, value): &(bool, &'static str, String), _, cx| {
                    if *hovering {
                        cx.emit(ChannelRackEvent::HoverInfo(name, value.clone()));
                    }
                }),
            ))
            .child(dial(
                ("volume", id as usize),
                ParamKind::Volume.name(),
                ParamKind::Volume.value_text(ch.volume),
                ch.volume,
                ParamKind::Volume.max(),
                ParamKind::Volume.sweep_start(),
                ParamKind::Volume.sweep_degrees(),
                24.0,
                cx.listener(move |this, ev: &MouseDownEvent, _, _| this.begin_param_drag(id, ParamKind::Volume, f32::from(ev.position.y))),
                {
                    let rack = rack.clone();
                    move |_: &mut Window, cx: &mut App| rack.update(cx, |r, cx| r.reset_param(id, ParamKind::Volume, cx))
                },
                cx.listener(move |_this, (hovering, name, value): &(bool, &'static str, String), _, cx| {
                    if *hovering {
                        cx.emit(ChannelRackEvent::HoverInfo(name, value.clone()));
                    }
                }),
            ))
            .child(
                // `.relative()` here scopes the click-cycle overlay below to
                // just this wrapper's bounds — without it, `.absolute()`
                // escalates to the nearest positioned ancestor, which ended
                // up being the whole row (steps included), so clicking a
                // step elsewhere in the row was hitting this overlay and
                // cycling the mixer route instead of placing a note.
                div()
                    .relative()
                    .child(scroll_field(
                        ("route", id as usize),
                        if ch.mixer_track == 0 { "Mstr".to_string() } else { format!("Trk {}", ch.mixer_track) },
                        40.0,
                        cx.listener(move |this, ev: &ScrollEvent, _, cx| {
                            let dy = f32::from(ev.delta.pixel_delta(px(1.0)).y);
                            let sign: i32 = if dy > 0.0 { -1 } else if dy < 0.0 { 1 } else { 0 };
                            this.cycle_channel_route_by(id, sign, cx);
                        }),
                    ))
                    .child(
                        div()
                            .id(("route-click", id as usize))
                            .absolute() // overlays the scroll_field above for the click-cycle convenience; see cycle_channel_route's own doc comment
                            .size_full()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.cycle_channel_route(id, cx))),
                    ),
            )
            .child(sample_box)
            .child(
                {
                    // Lights up when this channel fires a hit on the
                    // current step, then fades back down over
                    // `fired_fade`'s decay window — a per-channel "it just
                    // played" indicator, not a static selection box.
                    let channel_fired = current_step >= 0 && step_note_index(&notes, current_step as usize).is_some();
                    let flash = if channel_fired { fired_fade } else { 0.0 };
                    let resting_bg = if is_multi_selected { theme::accent() } else { gpui::transparent_black() };
                    let bg = if flash > 0.0 { lerp_hsla(resting_bg, theme::accent_hover(), flash) } else { resting_bg };
                    div()
                        .id(("select", id as usize))
                        .w(px(14.0))
                        .h(px(14.0))
                        .rounded(theme::RADIUS_XS)
                        .border_1()
                        .border_color(if is_multi_selected { theme::accent() } else { theme::BTN_BORDER })
                        .bg(bg)
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, ev: &ClickEvent, _, cx| this.select_row(idx, id, ev.modifiers(), cx)))
                        // Dragging a select square onto another row's
                        // reorders the channel list — see
                        // `ChannelRack::reorder_channel`.
                        .on_drag(ChannelDragPayload { channel_id: id }, channel_drag_preview)
                        .drag_over::<ChannelDragPayload>(|style, _, _, _| style.border_color(theme::accent()).bg(theme::accent().alpha(0.35)))
                        .on_drop(cx.listener(move |this, payload: &ChannelDragPayload, _, cx| this.reorder_channel(payload.channel_id, id, cx)))
                },
            )
            // The viewport (this `.flex_1().min_w_0()` div) and its content
            // (`step_row` itself) have to be two separate elements: putting
            // both roles on `step_row` made it shrink to fit — and since
            // its own step buttons default to `flex_shrink: 1`, shrinking
            // the row squeezed every step narrower instead of clipping and
            // scrolling past the ones that don't fit. `flex_none()` here
            // keeps `step_row` at its natural (un-shrunk) width so there's
            // something for the viewport to actually overflow and scroll.
            // Every row tracks the *same* shared `steps_scroll` handle
            // (rather than each getting its own via `overflow_x_scrollbar`)
            // so scrolling one row's steps moves every row's steps in
            // lockstep; the one visible scrollbar for this lives in
            // `footer.rs`, not per row.
            .child(
                div()
                    .id(("steps-scroll", id as usize))
                    // GPUI's default display is `Block`, not `Flex` — a
                    // block parent ignores `flex_none`/etc entirely on its
                    // child (those only mean anything under a flex parent),
                    // so without this explicit `.flex().flex_row()`,
                    // `step_row` just stretched to the viewport's own
                    // (narrow) width like any other block child would.
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .track_scroll(&self.steps_scroll)
                    .lock_scroll_axis()
                    .child(grid_content),
            )
    }
}
