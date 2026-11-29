//! Bloom's own floating window — ported from Allodium-tauri's
//! `InstrumentWindow.svelte`, but as an in-app dialog
//! (`gpui::component::dialog::Dialog`, same idiom `src/preferences.rs`
//! already uses) rather than a draggable/resizable `floating_panel.rs`
//! panel: adding a fifth `PanelKind` would mean touching that module,
//! `shell.rs`'s geometry/z-order bookkeeping and the toolbar's panel
//! pills for a window that — unlike Channel Rack/Piano Roll/Playlist/
//! Mixer — only ever needs to be open or closed, never dragged around
//! mid-session. See `docs/stage-11-plugin-system.md`.
//!
//! Every numeric knob here is the same `widgets::dial` rotary control the
//! Channel Rack's own pan/volume knobs use (drag to change, double-click
//! or right-click "Reset <name>" to default) — not a `scroll_field` text
//! box — so this reads as one more real instrument panel in the same
//! visual language as the rest of the app, not a settings form bolted on
//! next to it. Dragging one needs its own drag-tracking slot on
//! `ChannelRack` (`InstrumentParamDrag`, below) separate from
//! `channel_rack/drag.rs`'s `ActiveDrag`: that one only ever fires from
//! mouse events bubbling through `ChannelRack`'s own `Render` tree, and
//! this dialog is a window-level overlay GPUI's dialog layer renders
//! outside that tree entirely — so this module wires its own mouse-move/
//! up handlers directly on the dialog's own root div instead.
//!
//! Deliberately simplified versus the original's own `InstrumentPanel.svelte`
//! (noted, not silently dropped): no preset-browser search/rescan, no
//! `EnvelopeGraph` visualization, macro knobs show their preset-provided
//! label but not its live modulation amount.

use gpui::assets::IconName;
use gpui::component::button::{Button, ButtonVariants, Toggle, ToggleGroup, ToggleVariants};
use gpui::component::scroll::ScrollableElement;
use gpui::component::{Icon, Sizable, WindowExt};
use gpui::{
    App, ClickEvent, Div, Entity, Hsla, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Styled, Window, div,
    prelude::*, px,
};

use crate::channel_rack::ChannelRack;
use crate::instrument::{self, CUTOFF_MAX, CUTOFF_MIN, FilterType, InstrumentSettings, MACRO_COUNT};
use crate::theme;
use crate::widgets::dial;

/// Bloom's own identity color (a living, green "something is growing
/// here" tint) — this window's accent strip/power glow/row badge
/// (`channel_rack/row.rs`'s sample-box tint + `Flower2` icon), mirroring
/// `file_browser::IDENTITY_COLOR`'s own per-panel-identity convention.
pub const IDENTITY_COLOR: Hsla = Hsla { h: 132.0 / 360.0, s: 0.45, l: 0.58, a: 1.0 };

/// Opens (or re-raises — dialogs here just stack, matching Preferences'
/// own behavior) the dialog for `channel_id`'s Bloom settings. Called
/// from `channel_rack::row`'s "Plugins" menu and the sample box's
/// double-click.
pub fn open(channel_id: u32, rack: &Entity<ChannelRack>, window: &mut Window, cx: &mut App) {
    let rack = rack.clone();
    window.open_dialog(cx, move |dialog, _, cx| dialog.title("Bloom").w(px(720.0)).child(render(channel_id, &rack, cx)));
}

/// Every param this window's dials can touch — mirrors
/// `channel_rack/drag.rs`'s own `ParamKind` (channel pan/volume), just
/// for Bloom's own settings instead. `Macro(slot)` grows
/// `InstrumentSettings::macros` on write if a shorter/older list doesn't
/// cover `slot` yet (same defensive growth `row.rs`'s old `knob_row`
/// closures already did).
#[derive(Clone, Copy, PartialEq)]
pub enum InstrumentParam {
    Attack,
    Decay,
    Sustain,
    Release,
    Cutoff,
    Resonance,
    Tune,
    Macro(usize),
}

impl InstrumentParam {
    pub fn min(self) -> f64 {
        match self {
            Self::Attack => 0.001,
            Self::Decay | Self::Sustain | Self::Macro(_) => 0.0,
            Self::Release => 0.005,
            Self::Cutoff => CUTOFF_MIN,
            Self::Resonance => 0.0,
            Self::Tune => -24.0,
        }
    }

    pub fn max(self) -> f64 {
        match self {
            Self::Attack | Self::Decay | Self::Release => 4.0,
            Self::Sustain | Self::Macro(_) => 1.0,
            Self::Cutoff => CUTOFF_MAX,
            Self::Resonance => 24.0,
            Self::Tune => 24.0,
        }
    }

    pub fn default_value(self) -> f64 {
        self.get(&InstrumentSettings::default())
    }

    pub fn get(self, inst: &InstrumentSettings) -> f64 {
        match self {
            Self::Attack => inst.attack,
            Self::Decay => inst.decay,
            Self::Sustain => inst.sustain,
            Self::Release => inst.release,
            Self::Cutoff => inst.cutoff,
            Self::Resonance => inst.resonance,
            Self::Tune => inst.tune,
            Self::Macro(slot) => inst.macro_value(slot),
        }
    }

    pub fn set(self, inst: &mut InstrumentSettings, v: f64) {
        match self {
            Self::Attack => inst.attack = v,
            Self::Decay => inst.decay = v,
            Self::Sustain => inst.sustain = v,
            Self::Release => inst.release = v,
            Self::Cutoff => inst.cutoff = v,
            Self::Resonance => inst.resonance = v,
            Self::Tune => inst.tune = v,
            Self::Macro(slot) => {
                while inst.macros.value.len() <= slot {
                    inst.macros.value.push(0.5);
                }
                inst.macros.value[slot] = v;
            }
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Attack => "Attack",
            Self::Decay => "Decay",
            Self::Sustain => "Sustain",
            Self::Release => "Release",
            Self::Cutoff => "Cutoff",
            Self::Resonance => "Resonance",
            Self::Tune => "Tune",
            Self::Macro(_) => "Macro",
        }
    }

    pub fn value_text(self, v: f64) -> String {
        match self {
            Self::Attack | Self::Decay | Self::Release => format!("{:.0}ms", v * 1000.0),
            Self::Sustain | Self::Macro(_) => format!("{:.0}%", v * 100.0),
            Self::Cutoff => format!("{:.0}Hz", v),
            Self::Resonance => format!("{v:.1}dB"),
            Self::Tune => format!("{v:+.0}st"),
        }
    }
}

/// In-progress Instrument-window dial drag — see `ChannelRack::
/// instrument_drag`'s own doc comment for why this is a separate
/// mechanism from `channel_rack/drag.rs`'s `ActiveDrag`.
#[derive(Clone, Copy)]
pub struct InstrumentParamDrag {
    pub channel_id: u32,
    pub param: InstrumentParam,
    pub start_mouse_y: f32,
    pub start_value: f64,
}

const DIAL_SIZE: f32 = 44.0;
const MACRO_DIAL_SIZE: f32 = 38.0;

/// One real rotary `dial`, normalized to `param`'s own `min..max` (the
/// widget itself always sweeps a plain `0..max` range) and wired to
/// `ChannelRack`'s instrument-drag slot.
fn param_dial(channel_id: u32, param: InstrumentParam, rack: &Entity<ChannelRack>, inst: &InstrumentSettings, size: f32) -> impl IntoElement {
    let rack_drag = rack.clone();
    let rack_reset = rack.clone();
    let value = param.get(inst);
    let value_text = param.value_text(value);
    let span = (param.max() - param.min()).max(1e-9);
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .child(dial(
            ("bloom-dial", (channel_id as usize) * 1000 + param_id(param)),
            param.name(),
            value_text.clone(),
            value - param.min(),
            span,
            210.0,
            300.0,
            size,
            move |ev: &MouseDownEvent, _window, cx: &mut App| {
                let y = f32::from(ev.position.y);
                rack_drag.update(cx, |r, _| r.begin_instrument_param_drag(channel_id, param, y));
            },
            {
                let rack = rack_reset.clone();
                move |_: &mut Window, cx: &mut App| rack.update(cx, |r, cx| r.reset_instrument_param(channel_id, param, cx))
            },
            |_, _, _| {},
        ))
        .child(div().text_size(px(8.5)).text_color(theme::BTN_TEXT.alpha(0.75)).child(param.name()))
        .child(div().text_size(px(9.5)).font_weight(gpui::FontWeight::BOLD).text_color(theme::MAIN_TEXT).child(value_text))
}

fn param_id(param: InstrumentParam) -> usize {
    match param {
        InstrumentParam::Attack => 0,
        InstrumentParam::Decay => 1,
        InstrumentParam::Sustain => 2,
        InstrumentParam::Release => 3,
        InstrumentParam::Cutoff => 4,
        InstrumentParam::Resonance => 5,
        InstrumentParam::Tune => 6,
        InstrumentParam::Macro(slot) => 100 + slot,
    }
}

fn section(title: &'static str) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .rounded(theme::RADIUS_MD)
        .bg(theme::BG_PANEL)
        .border_1()
        .border_color(theme::BORDER)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(3.0)).h(px(12.0)).rounded(theme::RADIUS_XS).bg(IDENTITY_COLOR))
                .child(div().text_size(px(11.0)).font_weight(gpui::FontWeight::BOLD).text_color(theme::MAIN_TEXT).child(title)),
        )
}

pub fn render(channel_id: u32, rack: &Entity<ChannelRack>, cx: &mut App) -> impl IntoElement {
    let Some(ch) = rack.read(cx).channel(channel_id) else {
        return div().p_4().child("Channel no longer exists.").into_any_element();
    };
    let inst = ch.instrument.clone();
    let name = if ch.name.is_empty() { "Channel".to_string() } else { ch.name.clone() };

    let power_rack = rack.clone();
    let init_rack = rack.clone();
    let remove_rack = rack.clone();

    let header = div()
        .flex()
        .items_center()
        .gap_3()
        .p_3()
        .rounded(theme::RADIUS_MD)
        .bg(IDENTITY_COLOR.alpha(0.1))
        .border_1()
        .border_color(IDENTITY_COLOR.alpha(0.35))
        .child(
            div()
                .w(px(36.0))
                .h(px(36.0))
                .rounded(theme::RADIUS_MD)
                .flex()
                .items_center()
                .justify_center()
                .bg(IDENTITY_COLOR.alpha(0.22))
                .child(Icon::new(IconName::Flower2).text_color(IDENTITY_COLOR)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(div().text_size(px(15.0)).font_weight(gpui::FontWeight::BOLD).text_color(theme::MAIN_TEXT).child("Bloom"))
                .child(div().text_size(px(10.0)).text_color(theme::BTN_TEXT.alpha(0.8)).child(name)),
        )
        .child(div().flex_1())
        .child(
            // The power switch — a wider pill with a sliding dot and a
            // soft glow when on, rather than the Channel Rack row's own
            // small mute-style dot: this is the one control that decides
            // whether the whole plugin does anything at all, so it reads
            // as the dialog's own most important control, not a peer of
            // Init/Remove.
            div()
                .id("bloom-power")
                .w(px(44.0))
                .h(px(24.0))
                .rounded(theme::RADIUS_LG)
                .cursor_pointer()
                .relative()
                .bg(if inst.enabled { IDENTITY_COLOR.alpha(0.9) } else { theme::BTN_BORDER })
                .when(inst.enabled, |d| d.shadow(crate::toolbar::glow(IDENTITY_COLOR)))
                .child(
                    div()
                        .absolute()
                        .top(px(3.0))
                        .left(if inst.enabled { px(23.0) } else { px(3.0) })
                        .w(px(18.0))
                        .h(px(18.0))
                        .rounded_full()
                        .bg(theme::MAIN_TEXT),
                )
                .on_click(move |_: &ClickEvent, _, cx| {
                    power_rack.update(cx, |r, cx| r.update_instrument(channel_id, cx, |i| i.enabled = !i.enabled));
                }),
        )
        .child(Button::new("bloom-init").small().outline().label("Init").on_click(move |_, _, cx| {
            init_rack.update(cx, |r, cx| r.reset_instrument(channel_id, cx));
        }))
        .child(Button::new("bloom-remove").small().danger().label("Remove").on_click(move |_, _, cx| {
            remove_rack.update(cx, |r, cx| r.remove_plugin(channel_id, cx));
        }));

    let amp = section("Amp envelope").child(
        div()
            .flex()
            .gap_4()
            .child(param_dial(channel_id, InstrumentParam::Attack, rack, &inst, DIAL_SIZE))
            .child(param_dial(channel_id, InstrumentParam::Decay, rack, &inst, DIAL_SIZE))
            .child(param_dial(channel_id, InstrumentParam::Sustain, rack, &inst, DIAL_SIZE))
            .child(param_dial(channel_id, InstrumentParam::Release, rack, &inst, DIAL_SIZE)),
    );

    let filter_type_rack = rack.clone();
    let filter = section("Filter")
        .child(
            ToggleGroup::new("bloom-filter-type")
                .outline()
                .segmented()
                .single()
                .small()
                .child(Toggle::new("bloom-lowpass").label("Lowpass").checked(inst.filter_type == FilterType::Lowpass))
                .child(Toggle::new("bloom-highpass").label("Highpass").checked(inst.filter_type == FilterType::Highpass))
                .child(Toggle::new("bloom-bandpass").label("Bandpass").checked(inst.filter_type == FilterType::Bandpass))
                .on_click(move |checks: &Vec<bool>, _, cx| {
                    let next = if checks.get(1).copied().unwrap_or(false) {
                        FilterType::Highpass
                    } else if checks.get(2).copied().unwrap_or(false) {
                        FilterType::Bandpass
                    } else {
                        FilterType::Lowpass
                    };
                    filter_type_rack.update(cx, |r, cx| r.update_instrument(channel_id, cx, |i| i.filter_type = next));
                }),
        )
        .child(
            div()
                .flex()
                .gap_4()
                .child(param_dial(channel_id, InstrumentParam::Cutoff, rack, &inst, DIAL_SIZE))
                .child(param_dial(channel_id, InstrumentParam::Resonance, rack, &inst, DIAL_SIZE))
                .child(param_dial(channel_id, InstrumentParam::Tune, rack, &inst, DIAL_SIZE)),
        )
        .when(inst.filter_type != FilterType::Lowpass, |d| {
            d.child(
                div()
                    .text_size(px(8.5))
                    .text_color(theme::BTN_TEXT.alpha(0.6))
                    .child("Highpass/Bandpass are stored but play unfiltered in this build."),
            )
        });

    let preset = if inst.preset_path.is_empty() { None } else { instrument::load_preset(&inst.preset_path) };
    let mut macros_grid = div().flex().flex_wrap().gap_4();
    for slot in 0..MACRO_COUNT {
        let label: &'static str = preset
            .as_ref()
            .and_then(|p| p.controls.get(slot))
            .map(|c| Box::leak(c.label.clone().into_boxed_str()) as &'static str)
            .unwrap_or("Unused");
        macros_grid = macros_grid.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .child(param_dial(channel_id, InstrumentParam::Macro(slot), rack, &inst, MACRO_DIAL_SIZE))
                .child(div().text_size(px(8.0)).text_color(theme::accent_dim()).child(label)),
        );
    }
    let macros = section("Macros").child(macros_grid);

    let presets_rack = rack.clone();
    let preset_list = instrument::list_presets();
    let mut preset_list_div = div().flex().flex_col().gap_1().max_h(px(480.0)).overflow_y_scrollbar();
    let mut last_category = String::new();
    for (preset_idx, path) in preset_list.iter().enumerate() {
        let category = path.rsplit('/').nth(1).unwrap_or("").to_string();
        if category != last_category {
            preset_list_div = preset_list_div.child(
                div()
                    .text_size(px(8.5))
                    .font_weight(gpui::FontWeight::BOLD)
                    .text_color(IDENTITY_COLOR)
                    .mt_2()
                    .child(category.to_uppercase()),
            );
            last_category = category;
        }
        let label = instrument::preset_name_from_path(path);
        let is_active = preset.as_ref().map(|p| p.path == *path).unwrap_or(false);
        let path_owned = path.clone();
        let presets_rack = presets_rack.clone();
        preset_list_div = preset_list_div.child(
            div()
                .id(("bloom-preset", preset_idx))
                .px_2()
                .py_1()
                .rounded(theme::RADIUS_SM)
                .text_size(px(11.0))
                .cursor_pointer()
                .when(is_active, |d| d.bg(IDENTITY_COLOR.alpha(0.22)).text_color(IDENTITY_COLOR).font_weight(gpui::FontWeight::BOLD))
                .when(!is_active, |d| d.text_color(theme::MAIN_TEXT))
                .hover(|s| s.bg(theme::BTN_HOVER))
                .child(label)
                .on_click(move |_: &ClickEvent, _, cx| {
                    presets_rack.update(cx, |r, cx| r.apply_preset(channel_id, &path_owned, cx));
                }),
        );
    }
    let presets = div()
        .flex()
        .flex_col()
        .gap_2()
        .w(px(200.0))
        .p_3()
        .rounded(theme::RADIUS_MD)
        .bg(theme::BG_PANEL)
        .border_1()
        .border_color(theme::BORDER)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(Icon::new(IconName::Sparkles).small().text_color(IDENTITY_COLOR))
                .child(div().text_size(px(11.0)).font_weight(gpui::FontWeight::BOLD).text_color(theme::MAIN_TEXT).child("Presets")),
        )
        .child(if preset_list.is_empty() {
            div().text_size(px(10.0)).text_color(theme::BTN_TEXT.alpha(0.6)).child("No presets found in data/plugins/bloom/.").into_any_element()
        } else {
            preset_list_div.into_any_element()
        })
        .child(
            div()
                .text_size(px(9.0))
                .text_color(theme::accent_dim())
                .mt_1()
                .child(if inst.preset_path.is_empty() { "Playing this channel's own sample.".to_string() } else { "Loaded.".to_string() }),
        );

    div()
        .id("bloom-dialog")
        .flex()
        .flex_col()
        .gap_3()
        .on_mouse_move({
            let rack = rack.clone();
            move |ev: &MouseMoveEvent, _, cx| {
                rack.update(cx, |r, cx| r.update_instrument_param_drag(f32::from(ev.position.y), cx));
            }
        })
        .on_mouse_up(MouseButton::Left, {
            let rack = rack.clone();
            move |_: &MouseUpEvent, _window, cx: &mut App| {
                rack.update(cx, |r, _| r.end_instrument_param_drag());
            }
        })
        .child(header)
        .child(div().flex().gap_3().child(presets).child(div().flex().flex_col().gap_3().flex_1().child(amp).child(filter).child(macros)))
        .into_any_element()
}
