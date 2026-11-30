//! Bloom's own floating window — ported from Allodium-tauri's
//! `InstrumentWindow.svelte`, as an ordinary `floating_panel.rs` panel
//! (`PanelKind::Bloom(channel_id)`) rather than an in-app dialog: a dialog
//! couldn't be dragged/resized/multiple-at-once the way every other
//! instrument-ish window in this app can, and the QWERTY typing-keyboard
//! routing wants a real notion of "this Bloom window is focused" that
//! only the panel system's z-order already tracks (see `shell.rs`'s
//! `frontmost_bloom_channel`). `AppShell` owns opening/raising it
//! (`ChannelRack::open_bloom_window` just emits `ChannelRackEvent::
//! OpenBloom`, same indirection `OpenPianoRoll` already uses) — this
//! module only renders the panel's *body* (`render`, below); its
//! chrome/dragging/geometry all come from `floating_panel::render_panel`
//! like the other four panels. See `docs/stage-11-plugin-system.md`.
//!
//! Every numeric knob here is the same `widgets::dial` rotary control the
//! Channel Rack's own pan/volume knobs use (drag to change, double-click
//! or right-click "Reset <name>" to default) — not a `scroll_field` text
//! box — so this reads as one more real instrument panel in the same
//! visual language as the rest of the app, not a settings form bolted on
//! next to it. Dragging one needs its own drag-tracking slot on
//! `ChannelRack` (`InstrumentParamDrag`, below) separate from
//! `channel_rack/drag.rs`'s `ActiveDrag`, which only ever fires from
//! mouse events bubbling through *that* panel's own body — Bloom's own
//! dials live in a different panel body entirely, so they need their own
//! slot regardless of which chrome renders around them.
//!
//! Deliberately simplified versus the original's own `InstrumentPanel.svelte`
//! (noted, not silently dropped): no preset-browser rescan button, macro
//! knobs show their preset-provided label but not its live modulation
//! amount.
//!
//! Browsing is now primarily a name-plate with prev/next arrows
//! (`preset_nav`) that cycles every preset regardless of category, plus a
//! row of per-category icon tabs (`category_tab`) that jumps straight to
//! that category's first preset — the always-visible list from the first
//! pass (`preset_list_div`, still here) is secondary now, collapsed by
//! default behind a "Browse" toggle (`ChannelRack::bloom_browser_collapsed`)
//! rather than permanently occupying a sidebar, and filterable by a search
//! box (`ChannelRack::bloom_search_input`, one `InputState` per channel
//! since several Bloom windows can be open at once) now that the bundled
//! preset count makes scrolling the whole list impractical. The envelope
//! and filter knobs that used to live in two separate boxed sections are
//! one flat "Shape" strip, and a small `LineChart` (`envelope_curve`)
//! previews the amp envelope's actual resolved shape — attack/decay/
//! sustain/release after live macro modulation, same values the audio
//! engine's own `instrument::instrument_shape` computes — right below it.
//! Every row that can run wider than the panel (`category_tabs`, the
//! "Shape" knob strip, the sidebar-plus-knobs row) wraps or scrolls in its
//! own lane instead of clipping when the panel is resized narrow.

use gpui::assets::IconName;
use gpui::component::button::{Button, ButtonVariants, Toggle, ToggleGroup, ToggleVariants};
use gpui::component::chart::LineChart;
use gpui::component::input::{Input, InputState};
use gpui::component::scroll::ScrollableElement;
use gpui::component::{Icon, Sizable};
use gpui::{
    AnyElement, App, ClickEvent, Div, Entity, Hsla, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Styled,
    Window, div, prelude::*, px,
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

/// A preset path's category — its first folder level under
/// `data/plugins/bloom/` (`preset_loader::list_presets`'s own doc
/// comment on what that grouping means).
fn category_of(path: &str) -> &str {
    path.rsplit('/').nth(1).unwrap_or("")
}

/// One icon per starter category (`data/plugins/bloom/README.md`'s own
/// list) so the tab row reads at a glance instead of as plain text;
/// anything else (a user's own installed category) falls back to a
/// generic note icon rather than guessing.
fn category_icon(category: &str) -> IconName {
    match category {
        "Bass" => IconName::Guitar,
        "Synth Lead" => IconName::AudioWaveform,
        "Drums" => IconName::Drum,
        "Pads" => IconName::Wind,
        "Keys" => IconName::Piano,
        _ => IconName::Music,
    }
}

/// Shape points for a small amp-envelope preview (`envelope_graph`,
/// below): `(time label, gain 0..1)` pairs tracing attack → decay →
/// sustain (held for a fixed-width plateau, since nothing here knows how
/// long a note is actually held) → release. Stage widths use `ln(1+ms)`,
/// not literal seconds, so a 1ms attack next to a 2s release both stay
/// visible rather than the fast stage collapsing to a sliver — same
/// compromise most hardware/softsynth envelope displays make, this isn't
/// meant to be a literal timeline.
const ENVELOPE_POINTS: usize = 48;
const ENVELOPE_SUSTAIN_WIDTH: f64 = 1.4;

fn envelope_curve(attack: f64, decay: f64, sustain: f64, release: f64) -> Vec<(String, f64)> {
    let stage_width = |secs: f64| (1.0 + (secs * 1000.0).max(0.0)).ln() + 0.3;
    let (wa, wd, ws, wr) = (stage_width(attack), stage_width(decay), ENVELOPE_SUSTAIN_WIDTH, stage_width(release));
    let total = wa + wd + ws + wr;
    let sustain = sustain.clamp(0.0, 1.0);

    let gain_at = |t: f64| -> f64 {
        if t < wa {
            t / wa.max(1e-9)
        } else if t < wa + wd {
            let into = (t - wa) / wd.max(1e-9);
            1.0 + (sustain - 1.0) * into
        } else if t < wa + wd + ws {
            sustain
        } else {
            let into = (t - wa - wd - ws) / wr.max(1e-9);
            sustain * (1.0 - into).max(0.0)
        }
    };

    (0..=ENVELOPE_POINTS)
        .map(|i| {
            let t = total * i as f64 / ENVELOPE_POINTS as f64;
            (i.to_string(), gain_at(t))
        })
        .collect()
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
    /// Cents, `-9600..9600` — how far (and which direction) the filter
    /// envelope pushes cutoff away from its static `Cutoff` value.
    FilterEnvDepth,
    FilterEnvAttack,
    FilterEnvDecay,
    PitchShiftSemitones,
    PitchShiftMix,
    DelayTime,
    DelayFeedback,
    DelayMix,
    ReverbSize,
    ReverbDamping,
    ReverbMix,
    LimiterThreshold,
    LimiterRelease,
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
            Self::FilterEnvDepth => -9600.0,
            Self::FilterEnvAttack | Self::FilterEnvDecay => 0.001,
            Self::PitchShiftSemitones => -24.0,
            Self::PitchShiftMix | Self::DelayFeedback | Self::DelayMix | Self::ReverbSize | Self::ReverbDamping | Self::ReverbMix => 0.0,
            Self::DelayTime => 1.0,
            Self::LimiterThreshold => -24.0,
            Self::LimiterRelease => 10.0,
        }
    }

    pub fn max(self) -> f64 {
        match self {
            Self::Attack | Self::Decay | Self::Release => 4.0,
            Self::Sustain | Self::Macro(_) => 1.0,
            Self::Cutoff => CUTOFF_MAX,
            Self::Resonance => 24.0,
            Self::Tune => 24.0,
            Self::FilterEnvDepth => 9600.0,
            Self::FilterEnvAttack | Self::FilterEnvDecay => 4.0,
            Self::PitchShiftSemitones => 24.0,
            Self::PitchShiftMix | Self::DelayFeedback | Self::DelayMix | Self::ReverbSize | Self::ReverbDamping | Self::ReverbMix => 1.0,
            Self::DelayTime => 2000.0,
            Self::LimiterThreshold => 0.0,
            Self::LimiterRelease => 500.0,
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
            Self::FilterEnvDepth => inst.filter_env_depth,
            Self::FilterEnvAttack => inst.filter_env_attack,
            Self::FilterEnvDecay => inst.filter_env_decay,
            Self::PitchShiftSemitones => inst.effects.pitch_shift_semitones,
            Self::PitchShiftMix => inst.effects.pitch_shift_mix,
            Self::DelayTime => inst.effects.delay_time_ms,
            Self::DelayFeedback => inst.effects.delay_feedback,
            Self::DelayMix => inst.effects.delay_mix,
            Self::ReverbSize => inst.effects.reverb_size,
            Self::ReverbDamping => inst.effects.reverb_damping,
            Self::ReverbMix => inst.effects.reverb_mix,
            Self::LimiterThreshold => inst.effects.limiter_threshold_db,
            Self::LimiterRelease => inst.effects.limiter_release_ms,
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
            Self::FilterEnvDepth => inst.filter_env_depth = v,
            Self::FilterEnvAttack => inst.filter_env_attack = v,
            Self::FilterEnvDecay => inst.filter_env_decay = v,
            Self::PitchShiftSemitones => inst.effects.pitch_shift_semitones = v,
            Self::PitchShiftMix => inst.effects.pitch_shift_mix = v,
            Self::DelayTime => inst.effects.delay_time_ms = v,
            Self::DelayFeedback => inst.effects.delay_feedback = v,
            Self::DelayMix => inst.effects.delay_mix = v,
            Self::ReverbSize => inst.effects.reverb_size = v,
            Self::ReverbDamping => inst.effects.reverb_damping = v,
            Self::ReverbMix => inst.effects.reverb_mix = v,
            Self::LimiterThreshold => inst.effects.limiter_threshold_db = v,
            Self::LimiterRelease => inst.effects.limiter_release_ms = v,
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
            Self::FilterEnvDepth => "Env Depth",
            Self::FilterEnvAttack => "Env Attack",
            Self::FilterEnvDecay => "Env Decay",
            Self::PitchShiftSemitones => "Pitch",
            Self::PitchShiftMix => "Mix",
            Self::DelayTime => "Time",
            Self::DelayFeedback => "Feedback",
            Self::DelayMix => "Mix",
            Self::ReverbSize => "Size",
            Self::ReverbDamping => "Damping",
            Self::ReverbMix => "Mix",
            Self::LimiterThreshold => "Threshold",
            Self::LimiterRelease => "Release",
        }
    }

    pub fn value_text(self, v: f64) -> String {
        match self {
            Self::Attack | Self::Decay | Self::Release | Self::FilterEnvAttack | Self::FilterEnvDecay => format!("{:.0}ms", v * 1000.0),
            Self::Sustain | Self::Macro(_) | Self::PitchShiftMix | Self::DelayFeedback | Self::DelayMix | Self::ReverbSize | Self::ReverbDamping | Self::ReverbMix => {
                format!("{:.0}%", v * 100.0)
            }
            Self::Cutoff => format!("{:.0}Hz", v),
            Self::Resonance => format!("{v:.1}dB"),
            Self::Tune | Self::PitchShiftSemitones => format!("{v:+.0}st"),
            Self::FilterEnvDepth => format!("{v:+.0}¢"),
            Self::DelayTime => format!("{:.0}ms", v),
            Self::LimiterThreshold => format!("{v:.1}dB"),
            Self::LimiterRelease => format!("{:.0}ms", v),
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
        InstrumentParam::FilterEnvDepth => 7,
        InstrumentParam::FilterEnvAttack => 8,
        InstrumentParam::FilterEnvDecay => 9,
        InstrumentParam::PitchShiftSemitones => 10,
        InstrumentParam::PitchShiftMix => 11,
        InstrumentParam::DelayTime => 12,
        InstrumentParam::DelayFeedback => 13,
        InstrumentParam::DelayMix => 14,
        InstrumentParam::ReverbSize => 15,
        InstrumentParam::ReverbDamping => 16,
        InstrumentParam::ReverbMix => 17,
        InstrumentParam::LimiterThreshold => 18,
        InstrumentParam::LimiterRelease => 19,
        InstrumentParam::Macro(slot) => 100 + slot,
    }
}

/// One row of `Effects`: a small sliding-pill on/off switch (same shape
/// as the header's own power switch, just smaller — a peer control, not
/// the dialog's single most important one) plus a title, then that
/// effect's own dials — dimmed (not hidden) while off, so a muscle-memory
/// drag still works to set an effect up before switching it on.
fn fx_row(
    channel_id: u32,
    rack: &Entity<ChannelRack>,
    title: &'static str,
    toggle_id: &'static str,
    enabled: bool,
    on_toggle: impl Fn(&mut InstrumentSettings) + 'static,
    dials: Vec<AnyElement>,
) -> impl IntoElement {
    let toggle_rack = rack.clone();
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .rounded(theme::RADIUS_SM)
        .when(enabled, |d| d.bg(IDENTITY_COLOR.alpha(0.06)))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .id(toggle_id)
                        .w(px(32.0))
                        .h(px(18.0))
                        .rounded(theme::RADIUS_LG)
                        .cursor_pointer()
                        .relative()
                        .bg(if enabled { IDENTITY_COLOR.alpha(0.9) } else { theme::BTN_BORDER })
                        .child(
                            div()
                                .absolute()
                                .top(px(2.0))
                                .left(if enabled { px(16.0) } else { px(2.0) })
                                .w(px(14.0))
                                .h(px(14.0))
                                .rounded_full()
                                .bg(theme::MAIN_TEXT),
                        )
                        .on_click(move |_: &ClickEvent, _, cx| {
                            toggle_rack.update(cx, |r, cx| r.update_instrument(channel_id, cx, |i| on_toggle(i)));
                        }),
                )
                .child(div().text_size(px(10.5)).font_weight(gpui::FontWeight::BOLD).text_color(theme::MAIN_TEXT).child(title)),
        )
        .child(div().flex().flex_wrap().gap_3().when(!enabled, |d| d.opacity(0.4)).children(dials))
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

pub fn render(channel_id: u32, rack: &Entity<ChannelRack>, window: &mut Window, cx: &mut App) -> impl IntoElement {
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

    // One flat strip for both the envelope and the filter — the two used
    // to be their own boxed sections; reading every shaping knob off a
    // single row is closer to how a compact single-screen instrument
    // feels than hunting across two stacked panels for it.
    let filter_type_rack = rack.clone();
    let shape = section("Shape")
        .child(
            // `flex_wrap` so a narrow panel stacks the two knob groups
            // instead of clipping whichever one runs out of room — the
            // border (not a separate divider child) travels with the amp
            // group either way, rather than being left stranded alone on
            // its own wrapped row.
            div()
                .flex()
                .flex_wrap()
                .items_end()
                .gap_5()
                .child(
                    div()
                        .flex()
                        .gap_4()
                        .pr_5()
                        .border_r_1()
                        .border_color(theme::BORDER)
                        .child(param_dial(channel_id, InstrumentParam::Attack, rack, &inst, DIAL_SIZE))
                        .child(param_dial(channel_id, InstrumentParam::Decay, rack, &inst, DIAL_SIZE))
                        .child(param_dial(channel_id, InstrumentParam::Sustain, rack, &inst, DIAL_SIZE))
                        .child(param_dial(channel_id, InstrumentParam::Release, rack, &inst, DIAL_SIZE)),
                )
                .child(
                    div()
                        .flex()
                        .gap_4()
                        .pr_5()
                        .border_r_1()
                        .border_color(theme::BORDER)
                        .child(param_dial(channel_id, InstrumentParam::Cutoff, rack, &inst, DIAL_SIZE))
                        .child(param_dial(channel_id, InstrumentParam::Resonance, rack, &inst, DIAL_SIZE))
                        .child(param_dial(channel_id, InstrumentParam::Tune, rack, &inst, DIAL_SIZE)),
                )
                .child(
                    // The filter envelope's own attack/decay/depth — a
                    // standard VCF's other half, not a separate section:
                    // it only ever matters alongside the Cutoff/Resonance
                    // dials it sweeps, so it reads as one filter unit with
                    // them rather than its own disconnected box.
                    div()
                        .flex()
                        .gap_4()
                        .child(param_dial(channel_id, InstrumentParam::FilterEnvDepth, rack, &inst, DIAL_SIZE))
                        .child(param_dial(channel_id, InstrumentParam::FilterEnvAttack, rack, &inst, DIAL_SIZE))
                        .child(param_dial(channel_id, InstrumentParam::FilterEnvDecay, rack, &inst, DIAL_SIZE)),
                ),
        )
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
        );

    let preset = if inst.preset_path.is_empty() { None } else { instrument::load_preset(&inst.preset_path) };

    // The amp envelope's actual resolved shape (macro modulation
    // included, same `instrument_shape` the audio engine itself calls),
    // not just the raw knob values — so the curve moves when a macro
    // that targets the envelope moves, not only when the ADSR dials do.
    let voice_shape = instrument::instrument_shape(&inst, preset.as_deref());
    let envelope_graph = section("Envelope").child(
        div().h(px(80.0)).w_full().child(
            LineChart::new(envelope_curve(voice_shape.attack, voice_shape.decay, voice_shape.sustain, voice_shape.release))
                .id(("bloom-envelope", channel_id as usize))
                .x(|p: &(String, f64)| p.0.clone())
                .y(|p: &(String, f64)| p.1)
                .stroke(IDENTITY_COLOR)
                .x_axis(false)
                .grid(false)
                .interactive(false)
                .appear(false),
        ),
    );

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
    let macros = section("Mods").child(macros_grid);

    // Bloom's own insert-effects chain (`instrument::EffectsSettings`,
    // `audio::effects::ChannelFx`) — pitch shift, delay, reverb, limiter,
    // in that fixed processing order, each its own on/off row rather than
    // nested sub-sections, since there are only 2-3 dials per effect.
    let effects = section("Effects").child(
        div()
            .flex()
            .flex_wrap()
            .gap_4()
            .child(fx_row(
                channel_id,
                rack,
                "Pitch Shift",
                "bloom-fx-pitch",
                inst.effects.pitch_shift_enabled,
                |i| i.effects.pitch_shift_enabled = !i.effects.pitch_shift_enabled,
                vec![
                    param_dial(channel_id, InstrumentParam::PitchShiftSemitones, rack, &inst, DIAL_SIZE).into_any_element(),
                    param_dial(channel_id, InstrumentParam::PitchShiftMix, rack, &inst, DIAL_SIZE).into_any_element(),
                ],
            ))
            .child(fx_row(
                channel_id,
                rack,
                "Delay",
                "bloom-fx-delay",
                inst.effects.delay_enabled,
                |i| i.effects.delay_enabled = !i.effects.delay_enabled,
                vec![
                    param_dial(channel_id, InstrumentParam::DelayTime, rack, &inst, DIAL_SIZE).into_any_element(),
                    param_dial(channel_id, InstrumentParam::DelayFeedback, rack, &inst, DIAL_SIZE).into_any_element(),
                    param_dial(channel_id, InstrumentParam::DelayMix, rack, &inst, DIAL_SIZE).into_any_element(),
                ],
            ))
            .child(fx_row(
                channel_id,
                rack,
                "Reverb",
                "bloom-fx-reverb",
                inst.effects.reverb_enabled,
                |i| i.effects.reverb_enabled = !i.effects.reverb_enabled,
                vec![
                    param_dial(channel_id, InstrumentParam::ReverbSize, rack, &inst, DIAL_SIZE).into_any_element(),
                    param_dial(channel_id, InstrumentParam::ReverbDamping, rack, &inst, DIAL_SIZE).into_any_element(),
                    param_dial(channel_id, InstrumentParam::ReverbMix, rack, &inst, DIAL_SIZE).into_any_element(),
                ],
            ))
            .child(fx_row(
                channel_id,
                rack,
                "Limiter",
                "bloom-fx-limiter",
                inst.effects.limiter_enabled,
                |i| i.effects.limiter_enabled = !i.effects.limiter_enabled,
                vec![
                    param_dial(channel_id, InstrumentParam::LimiterThreshold, rack, &inst, DIAL_SIZE).into_any_element(),
                    param_dial(channel_id, InstrumentParam::LimiterRelease, rack, &inst, DIAL_SIZE).into_any_element(),
                ],
            )),
    );

    let presets_rack = rack.clone();
    let preset_list = instrument::list_presets();

    // The category tab row — one icon per first-folder-level category
    // found in `preset_list` (already alphabetically grouped by
    // `list_presets`), deduplicated in that same order. Clicking one
    // jumps straight to that category's first preset, same shortcut a
    // name-plate-and-arrows browser leans on instead of always showing
    // the full list.
    let mut categories: Vec<(String, String)> = Vec::new();
    for path in &preset_list {
        let cat = category_of(path).to_string();
        if !categories.iter().any(|(c, _)| *c == cat) {
            categories.push((cat, path.clone()));
        }
    }
    let active_category = if inst.preset_path.is_empty() { String::new() } else { category_of(&inst.preset_path).to_string() };
    let mut category_tabs = div().flex().gap_2();
    for (cat_idx, (cat, first_path)) in categories.iter().enumerate() {
        let is_active = *cat == active_category;
        let tabs_rack = presets_rack.clone();
        let jump_path = first_path.clone();
        let cat_label = cat.clone();
        category_tabs = category_tabs.child(
            div()
                .id(("bloom-category", cat_idx))
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .px_2()
                .py_1p5()
                .rounded(theme::RADIUS_SM)
                .cursor_pointer()
                .when(is_active, |d| d.bg(IDENTITY_COLOR.alpha(0.18)))
                .hover(|s| s.bg(theme::BTN_HOVER))
                .child(Icon::new(category_icon(cat)).small().text_color(if is_active { IDENTITY_COLOR } else { theme::BTN_TEXT.alpha(0.75) }))
                .child(
                    div()
                        .text_size(px(8.0))
                        .when(is_active, |d| d.text_color(IDENTITY_COLOR).font_weight(gpui::FontWeight::BOLD))
                        .when(!is_active, |d| d.text_color(theme::BTN_TEXT.alpha(0.7)))
                        .child(cat_label),
                )
                .on_click(move |_: &ClickEvent, _, cx| {
                    tabs_rack.update(cx, |r, cx| r.apply_preset(channel_id, &jump_path, cx));
                }),
        );
    }

    // The name-plate-and-arrows nav — cycles every preset in `preset_list`
    // regardless of category, wrapping at either end, so flipping through
    // sounds doesn't need the list open at all.
    let current_idx = preset_list.iter().position(|p| *p == inst.preset_path);
    let nav_rack_prev = presets_rack.clone();
    let nav_rack_next = presets_rack.clone();
    let prev_path = current_idx.and_then(|i| preset_list.get((i + preset_list.len() - 1) % preset_list.len().max(1)).cloned());
    let next_path = current_idx.and_then(|i| preset_list.get((i + 1) % preset_list.len().max(1)).cloned());
    let display_name =
        if inst.preset_path.is_empty() { "No preset".to_string() } else { instrument::preset_name_from_path(&inst.preset_path) };
    let browser_collapsed = rack.read(cx).bloom_browser_collapsed(channel_id);
    let browser_toggle_rack = rack.clone();
    let preset_nav = div()
        .flex()
        .items_center()
        .gap_2()
        .flex_1()
        .child(
            div()
                .id("bloom-preset-prev")
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(theme::RADIUS_SM)
                .cursor_pointer()
                .when(prev_path.is_none(), |d| d.opacity(0.35))
                .hover(|s| s.bg(theme::BTN_HOVER))
                .child(Icon::new(IconName::ChevronLeft).small())
                .on_click(move |_: &ClickEvent, _, cx| {
                    if let Some(p) = prev_path.clone() {
                        nav_rack_prev.update(cx, |r, cx| r.apply_preset(channel_id, &p, cx));
                    }
                }),
        )
        .child(
            div()
                .flex_1()
                .flex()
                .flex_col()
                .items_center()
                .child(div().text_size(px(13.0)).font_weight(gpui::FontWeight::BOLD).text_color(theme::MAIN_TEXT).child(display_name))
                .when(!active_category.is_empty(), |d| {
                    d.child(div().text_size(px(8.5)).text_color(IDENTITY_COLOR).child(active_category.to_uppercase()))
                }),
        )
        .child(
            div()
                .id("bloom-preset-next")
                .flex()
                .items_center()
                .justify_center()
                .size(px(22.0))
                .rounded(theme::RADIUS_SM)
                .cursor_pointer()
                .when(next_path.is_none(), |d| d.opacity(0.35))
                .hover(|s| s.bg(theme::BTN_HOVER))
                .child(Icon::new(IconName::ChevronRight).small())
                .on_click(move |_: &ClickEvent, _, cx| {
                    if let Some(p) = next_path.clone() {
                        nav_rack_next.update(cx, |r, cx| r.apply_preset(channel_id, &p, cx));
                    }
                }),
        )
        .child(Button::new("bloom-browse").small().outline().label(if browser_collapsed { "Browse" } else { "Hide list" }).on_click(
            move |_, _, cx| {
                browser_toggle_rack.update(cx, |r, cx| r.toggle_bloom_browser(channel_id, cx));
            },
        ));

    let browser_bar = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_3()
        .p_2()
        .rounded(theme::RADIUS_MD)
        .bg(theme::BG_PANEL)
        .border_1()
        .border_color(theme::BORDER)
        // The category row can run wider than the panel once every
        // category shows up (15+, now that the preset bundle is no
        // longer just 5 hand-picked ones) — scrolls horizontally in its
        // own lane instead of pushing the prev/next nav out of view or
        // getting clipped outright.
        .child(category_tabs.max_w(px(360.0)).overflow_x_scrollbar())
        .child(div().w(px(1.0)).h(px(28.0)).bg(theme::BORDER))
        .child(preset_nav);
    let search_input = rack.update(cx, |r, cx| r.bloom_search_input(channel_id, window, cx));
    let query = search_input.read(cx).value().trim().to_lowercase();
    let filtered_presets: Vec<String> = if query.is_empty() {
        preset_list.clone()
    } else {
        preset_list
            .iter()
            .filter(|p| instrument::preset_name_from_path(p).to_lowercase().contains(&query) || category_of(p).to_lowercase().contains(&query))
            .cloned()
            .collect()
    };

    let mut preset_list_div = div().flex().flex_col().gap_1().max_h(px(480.0)).overflow_y_scrollbar();
    let mut last_category = String::new();
    for (preset_idx, path) in filtered_presets.iter().enumerate() {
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
        .child(Input::new(&search_input).small())
        .child(if preset_list.is_empty() {
            div().text_size(px(10.0)).text_color(theme::BTN_TEXT.alpha(0.6)).child("No presets found in data/plugins/bloom/.").into_any_element()
        } else if filtered_presets.is_empty() {
            div().text_size(px(10.0)).text_color(theme::BTN_TEXT.alpha(0.6)).child("No presets match.").into_any_element()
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
        .id("bloom-panel")
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .size_full()
        .overflow_y_scrollbar()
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
        .child(browser_bar)
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .when(!browser_collapsed, |d| d.child(presets))
                .child(div().flex().flex_col().gap_3().flex_1().min_w(px(360.0)).child(shape).child(envelope_graph).child(macros).child(effects)),
        )
        .into_any_element()
}
