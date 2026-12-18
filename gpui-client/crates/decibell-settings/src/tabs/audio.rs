//! Settings → Audio (`AudioTab.tsx`): the input and output devices ("Default" follows the OS; a
//! saved device that is unplugged keeps showing as "Not connected"), voice activity or push to
//! talk (the PTT keys live in Keybinds; the release delay here), the voice activity threshold with
//! the live mic meter, echo cancellation / noise suppression / gain control, and stream audio
//! (a separate output device, stereo). Every control applies at once (`actions::voice::set_*`:
//! the setting is saved and the running engine retuned).
//!
//! **The meter** (`VoiceThresholdBar`). In voice the core reports our mic level
//! (`voice_input_level`, ~16 a second) only while a meter asks for it: the tab holds the model's
//! input-level reporting (`InputLevel::retain_meter`) while the threshold bar is shown and lets go
//! when it goes (push to talk, another tab, the window closing). Outside voice the level comes from
//! the mic test ([`crate::MicTest`]: the core's, through the same processing as voice), which runs
//! only while the user asked for it and starts over when the input device or one of the processing
//! switches changes under it. Each report is one smoothed step and one frame; nothing animates
//! between reports.
//!
//! **The device lists** are the model's (`voice.devices`). The tab holds a watch on them while it
//! is shown (`AudioDevices::watch`): the lists are read again when it opens and whenever the core
//! reports a device appearing or going, never on a timer. A saved device that is not in the list
//! shows as "Not connected" (derived when drawn, so it follows every refresh).

use std::cell::Cell;
use std::rc::Rc;

use decibell_common::Watch;
use decibell_core::config::AppSettings;
use decibell_model::live::hotkeys::{InputMode, MAX_PTT_RELEASE_DELAY_MS, ptt_release_delay_ms};
use decibell_model::live::voice::devices::AudioDevice;
use decibell_model::{Model, actions};
use decibell_ui::{
    ActiveTheme as _, Badge, BadgeTone, Button, ButtonSize, ButtonVariant, Icon, IconName, Label, LinkButton, ScrollHandle,
    Segment, SegmentedControl, Select, SelectOption, Slider, motion, title_tooltip,
};
use gpui::{
    AnyElement, App, Bounds, Context, DispatchPhase, IntoElement, MouseButton, MouseMoveEvent, MouseUpEvent, Pixels,
    Render, SharedString, Subscription, Task, Window, canvas, div, prelude::*, px, relative,
};

use super::TabId;
use super::keybinds::{assigned_trigger, is_swallowed, key_chips, swallow_badge, types_text};
use crate::hooks::SettingsHooks;
use crate::mic_test::{LevelSink, Processing, smooth};
use crate::rows::{TextLink, ToggleRow, section_label};
use crate::window::CloseLink;

const MIN_THRESHOLD_DB: f32 = -60.;
const MAX_THRESHOLD_DB: f32 = 0.;
/// The threshold before the user picks one (`voice_threshold_db` unset: the core's −50).
const DEFAULT_THRESHOLD_DB: f64 = -50.;
const SECONDARY_REVEAL: motion::Transition = motion::Transition::new(240, motion::CubicBezier::new(0.22, 1.0, 0.36, 1.0));

#[derive(Clone, PartialEq)]
struct Shown {
    input_device: Option<String>,
    secondary_input_enabled: bool,
    secondary_input_device: Option<String>,
    secondary_input_volume: f64,
    secondary_input_processing: bool,
    output_device: Option<String>,
    input_volume: f64,
    output_volume: f64,
    stream_output_device: Option<String>,
    separate_stream_output: bool,
    stream_stereo: bool,
    stream_ducking_enabled: bool,
    stream_ducking_amount: u8,
    aec: bool,
    ns: u8,
    agc: bool,
    studio_mode: bool,
    spatial_audio: bool,
    spatial_ignore_studio: bool,
    auto_sensitivity: bool,
    threshold: f64,
    input_mode: InputMode,
    release_delay: u32,
    ptt_sounds_enabled: bool,
    ptt_keys: Vec<(String, Vec<String>)>,
}

impl Shown {
    /// What the mic test meters (and optionally loops back) through: the exact
    /// switches a voice session would use.
    fn processing(&self, loopback: bool) -> Processing {
        let threshold_db = if self.input_mode == InputMode::VoiceActivity {
            Some(if self.threshold <= MIN_THRESHOLD_DB as f64 { -96.0 } else { self.threshold as f32 })
        } else {
            None
        };
        Processing {
            echo_cancellation: self.aec,
            noise_suppression_level: self.ns,
            auto_gain: self.agc,
            input_gain: self.input_volume.clamp(0.0, 2.0) as f32,
            output_volume: self.output_volume.clamp(0.0, 2.0) as f32,
            loopback,
            output_device: (loopback || (self.aec && !self.studio_mode)).then(|| self.output_device.clone()).flatten(),
            threshold_db,
            auto_sensitivity: self.auto_sensitivity,
            studio_mode: self.studio_mode,
            secondary_enabled: self.secondary_input_enabled,
            secondary_device: self.secondary_input_device.clone(),
            secondary_volume: self.secondary_input_volume.clamp(0.0, 2.0) as f32,
            secondary_processing: self.secondary_input_processing,
        }
    }
}

fn shown(s: &AppSettings) -> Shown {
    Shown {
        input_device: s.input_device.clone(),
        secondary_input_enabled: s.secondary_input_enabled,
        secondary_input_device: s.secondary_input_device.clone(),
        secondary_input_volume: s.secondary_input_volume.clamp(0.0, 2.0),
        secondary_input_processing: s.secondary_input_processing,
        output_device: s.output_device.clone(),
        input_volume: s.input_volume.clamp(0.0, 2.0),
        output_volume: s.output_volume.clamp(0.0, 2.0),
        stream_output_device: s.stream_output_device.clone(),
        separate_stream_output: s.separate_stream_output,
        stream_stereo: s.stream_stereo,
        stream_ducking_enabled: s.stream_ducking_enabled,
        stream_ducking_amount: s.stream_ducking_amount.min(100),
        aec: s.aec_enabled,
        ns: s.noise_suppression_level,
        agc: s.agc_enabled,
        studio_mode: s.studio_mode,
        spatial_audio: s.spatial_audio_enabled,
        spatial_ignore_studio: s.spatial_ignore_studio_mode,
        auto_sensitivity: s.auto_sensitivity,
        threshold: s.voice_threshold_db.unwrap_or(DEFAULT_THRESHOLD_DB),
        input_mode: InputMode::of(s),
        release_delay: ptt_release_delay_ms(s),
        ptt_sounds_enabled: s.ptt_sounds_enabled,
        ptt_keys: s
            .hotkeys
            .iter()
            .filter(|b| b.action == "push_to_talk" && !b.keys.is_empty())
            .map(|b| (b.id.clone(), b.keys.clone()))
            .collect(),
    }
}

/// The mic test outside voice: running, and the task that brings its levels to the UI thread.
struct MicTestRun {
    _levels: Task<()>,
}

pub struct AudioTab {
    scroll: ScrollHandle,
    close: CloseLink,
    shown: Shown,
    connected: bool,
    /// The meter's smoothed level, dB.
    level: f32,
    /// Whether the transmit gate is currently open (transmitting speech) — used to highlight
    /// when Auto Input Sensitivity activates during mic test or in a voice session.
    gate_open: bool,
    /// Whether raw/pre-limiter microphone clipping at 0 dBFS was recently detected.
    clipping: bool,
    /// The model's input-level reporting is held (the threshold bar is shown).
    meter_held: bool,
    /// "Test mic" pressed (the renderer's `micTestActive`), and the test running.
    test_active: bool,
    /// "Hear myself" loopback active during the mic test.
    loopback: bool,
    test: Option<MicTestRun>,
    /// The threshold drag: the bar's bounds as last laid out, and whether a drag runs.
    bar: Rc<Cell<Bounds<Pixels>>>,
    dragging: bool,
    /// Measured full height of the expanded secondary-input settings block for smooth slide reveal.
    secondary_h: Rc<Cell<f32>>,
    _subscriptions: Vec<Subscription>,
    _watch: Watch,
}

impl AudioTab {
    /// Whether the tab meters a voice session (a channel or a DM call) rather than a mic test.
    pub fn in_session(&self) -> bool {
        self.connected
    }

    /// Whether the tab draws the stream output's device select (the separate output is on).
    pub fn stream_output_shown(&self) -> bool {
        self.shown.separate_stream_output
    }

    pub fn new(close: CloseLink, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store(&model.live.voice.devices, cx).store(&model.live.hotkeys, cx);
        let subscriptions = vec![
            cx.observe(&model.settings, |this, settings, cx| {
                let next = shown(settings.read(cx).get());
                if next != this.shown {
                    let metered = (this.shown.input_device.clone(), this.shown.processing(this.loopback));
                    this.shown = next;
                    this.hold_meter(cx);
                    // A running test meters/plays what was chosen now.
                    if this.test.is_some() && metered != (this.shown.input_device.clone(), this.shown.processing(this.loopback)) {
                        let loopback = this.loopback;
                        this.stop_test(cx);
                        this.loopback = loopback;
                        this.start_test(cx);
                    }
                    cx.notify();
                }
            }),
            cx.observe(&model.live.voice.session, |this, session, cx| {
                // A voice channel or a DM call (`mediaSessionActive`: the renderer's meter follows a call too).
                let connected = session.read(cx).media_session_active();
                if connected != this.connected {
                    this.connected = connected;
                    // A call takes the mic: the test stops (the pipeline's meter takes over).
                    if connected {
                        this.stop_test(cx);
                    }
                    this.level = -96.;
                    this.gate_open = false;
                    this.clipping = false;
                    cx.notify();
                }
            }),
            cx.observe(&model.live.voice.input_level, |this, level, cx| {
                if this.connected && this.meter_held {
                    let (db, clipping) = {
                        let l = level.read(cx);
                        (l.db, l.clipping)
                    };
                    let model = Model::global(cx);
                    let me = model.auth.read(cx).uid;
                    let gate_open = model.live.voice.speaking.read(cx).is_speaking(me);
                    this.set_level(db, gate_open, clipping, cx);
                }
            }),
            cx.observe(&model.live.voice.speaking, |this, speaking, cx| {
                if this.connected && this.meter_held && this.shown.auto_sensitivity {
                    let me = Model::global(cx).auth.read(cx).uid;
                    let gate_open = speaking.read(cx).is_speaking(me);
                    if gate_open != this.gate_open {
                        this.gate_open = gate_open;
                        cx.notify();
                    }
                }
            }),
            cx.on_release(|this: &mut AudioTab, cx| {
                let model = Model::global(cx).clone();
                if this.meter_held {
                    model.live.voice.input_level.update(cx, |l, cx| l.release_meter(cx));
                }
                if this.test.is_some() {
                    SettingsHooks::get(cx).mic_test.clone().stop();
                }
                model.live.voice.devices.update(cx, |d, _| d.unwatch());
            }),
        ];
        // The lists are fresh whenever the tab opens and follow the devices while it shows: the
        // first watch lists again and switches the core's device notifications on (nothing
        // without a core: a screen draws the fixture's lists).
        model.live.voice.devices.update(cx, |d, cx| d.watch(cx));
        let mut tab = Self {
            scroll: ScrollHandle::new(),
            close,
            shown: shown(model.settings.read(cx).get()),
            connected: model.live.voice.session.read(cx).media_session_active(),
            level: SettingsHooks::get(cx).staged.meter_level.unwrap_or(-96.),
            gate_open: false,
            clipping: false,
            meter_held: false,
            test_active: false,
            loopback: false,
            test: None,
            bar: Rc::default(),
            dragging: false,
            secondary_h: Rc::new(Cell::new(0.)),
            _subscriptions: subscriptions,
            _watch: watch,
        };
        tab.hold_meter(cx);
        // A screen of the controls further down (no core, no input): applied at the first frame.
        if let Some(offset) = SettingsHooks::get(cx).staged.audio_scroll {
            tab.scroll.scroll_to(px(offset));
        }
        tab
    }

    /// The input-level reporting is held exactly while the threshold bar is on screen.
    fn hold_meter(&mut self, cx: &mut Context<Self>) {
        let want = self.shown.input_mode == InputMode::VoiceActivity;
        if want == self.meter_held {
            return;
        }
        self.meter_held = want;
        let level = Model::global(cx).live.voice.input_level.clone();
        if want {
            level.update(cx, |l, _| l.retain_meter());
        } else {
            level.update(cx, |l, cx| l.release_meter(cx));
            self.stop_test(cx);
        }
    }

    pub fn meter_held(&self) -> bool {
        self.meter_held
    }

    /// The meter's level as drawn, dB (−96 at rest).
    pub fn level(&self) -> f32 {
        self.level
    }

    /// "Test mic" is pressed and a test runs.
    pub fn test_running(&self) -> bool {
        self.test.is_some()
    }

    fn set_level(&mut self, db: f32, gate_open: bool, clipping: bool, cx: &mut Context<Self>) {
        let next = smooth(self.level, db);
        if next != self.level || gate_open != self.gate_open || clipping != self.clipping {
            self.level = next;
            self.gate_open = gate_open;
            self.clipping = clipping;
            cx.notify();
        }
    }

    /// "Test mic" / "Stop test".
    pub fn toggle_test(&mut self, cx: &mut Context<Self>) {
        if self.test_active {
            self.stop_test(cx);
        } else {
            self.start_test(cx);
        }
        cx.notify();
    }

    /// "Hear myself" loopback toggle: starts the mic test with loopback if not running,
    /// or toggles loopback while keeping the meter running.
    pub fn toggle_loopback(&mut self, cx: &mut Context<Self>) {
        let want = !self.loopback;
        if self.test_active {
            self.stop_test(cx);
            self.loopback = want;
            self.start_test(cx);
        } else {
            self.loopback = true;
            self.start_test(cx);
        }
        cx.notify();
    }

    fn start_test(&mut self, cx: &mut Context<Self>) {
        self.test_active = true;
        let test = SettingsHooks::get(cx).mic_test.clone();
        let (tx, mut rx) = futures::channel::mpsc::unbounded::<f32>();
        let sink: LevelSink = std::sync::Arc::new(move |db| {
            let _ = tx.unbounded_send(db);
        });
        if let Err(e) = test.start(self.shown.input_device.as_deref(), self.shown.processing(self.loopback), sink) {
            // The renderer only logged a failed getUserMedia; the button still reads "Stop test".
            log::warn!("[AudioTab] mic test setup failed: {e}");
            return;
        }
        // One wake per burst of reports, for as long as the test runs.
        let levels = cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some(mut db) = rx.next().await {
                while let Ok(more) = rx.try_recv() {
                    db = more;
                }
                if this
                    .update(cx, |this, cx| {
                        let mic = &SettingsHooks::get(cx).mic_test;
                        let gate_open = mic.gate_open();
                        let clipping = mic.clipping();
                        this.set_level(db, gate_open, clipping, cx);
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
        self.test = Some(MicTestRun { _levels: levels });
    }

    fn stop_test(&mut self, cx: &mut Context<Self>) {
        if self.test.take().is_some() {
            SettingsHooks::get(cx).mic_test.clone().stop();
        }
        self.loopback = false;
        self.gate_open = false;
        self.clipping = false;
        if self.test_active {
            self.test_active = false;
            self.level = -96.;
        }
    }

    /// A level as a meter shows it (the fixtures' and the tests' way in).
    pub fn show_level(&mut self, db: f32, cx: &mut Context<Self>) {
        self.level = db;
        cx.notify();
    }

    fn threshold_at(&self, x: Pixels) -> f64 {
        let bounds = self.bar.get();
        let width = f32::from(bounds.size.width).max(1.);
        let f = (f32::from(x - bounds.left()) / width).clamp(0., 1.);
        let raw = MIN_THRESHOLD_DB + f * (MAX_THRESHOLD_DB - MIN_THRESHOLD_DB);
        js_round(f64::from(raw) * 2.) / 2.
    }
}

/// What a click on "Automatically determine input sensitivity" saves. In Studio Mode the switch
/// shows the forced state (off: the manual threshold gates) and a click changes nothing: the
/// saved choice waits, as the person left it, for Studio Mode to end (audit 2, C-25: each click
/// flipped the hidden value while the switch kept reading off).
fn auto_sensitivity_toggled(studio: bool, saved: bool) -> Option<bool> {
    (!studio).then_some(!saved)
}

/// Description of "Automatically determine input sensitivity" in Studio Mode (owner decision a7).
pub(crate) const AUTO_SENSITIVITY_DESC_STUDIO: &str = "Bypassed while Music / Studio Mode is active — using manual threshold below";

/// Description of "Automatically determine input sensitivity" when Noise Suppression is Off: there
/// is no speech probability, so the gate only follows loudness (audit 2, C-13; owner decision a7).
pub(crate) const AUTO_SENSITIVITY_DESC_NS_OFF: &str = "With Noise Suppression off this only follows loudness — steady noise such as a fan can hold your mic open";

/// Description of "Automatically determine input sensitivity" with Noise Suppression on (Standard
/// or Enhanced).
pub(crate) const AUTO_SENSITIVITY_DESC_DEFAULT: &str = "Adapt to background noise and use speech detection to ignore clicks and bumps";

/// Description of "Automatically determine input sensitivity". Studio Mode keeps priority (the
/// switch reads off and suppression is bypassed anyway); otherwise Noise Suppression Off says the
/// gate only follows loudness (audit 2, C-13; owner decision a7).
fn auto_sensitivity_description(studio: bool, ns: u8) -> &'static str {
    if studio {
        AUTO_SENSITIVITY_DESC_STUDIO
    } else if NsMode::from_level(ns) == NsMode::Off {
        AUTO_SENSITIVITY_DESC_NS_OFF
    } else {
        AUTO_SENSITIVITY_DESC_DEFAULT
    }
}

/// The caption under the bar in automatic mode with Noise Suppression Off: the gate follows
/// loudness, not speech (owner decision a7).
pub(crate) const SENSITIVITY_CAPTION_NS_OFF: &str = "Bar turns green when your mic opens";

/// The caption under the bar in automatic mode with Noise Suppression on.
pub(crate) const SENSITIVITY_CAPTION_DEFAULT: &str = "Bar turns green when speech opens your mic";

/// The caption under the threshold bar in automatic mode for the suppression level `ns`.
fn sensitivity_caption(ns: u8) -> &'static str {
    if NsMode::from_level(ns) == NsMode::Off { SENSITIVITY_CAPTION_NS_OFF } else { SENSITIVITY_CAPTION_DEFAULT }
}

/// What a click on Echo Cancellation, Noise Suppression or Automatic Gain Control saves. In Studio
/// Mode the three are bypassed and drawn dimmed, and a click changes nothing: each saved choice
/// waits, as the person left it, for Studio Mode to end (audit 2, C-25, D-18; owner decision a3).
fn processing_change<T>(studio: bool, next: T) -> Option<T> {
    (!studio).then_some(next)
}

/// The Clipping badge's tooltip when Input Volume is 100 % or less: only the signal as delivered
/// by the microphone can clip (lowering Input Volume won't clear it; audit 2, C-37; owner
/// decision a5).
pub(crate) const CLIPPING_TIP_RAW: &str = "The microphone's signal reaches full scale (0 dBFS) before Input Volume is applied — lower the mic's level in your system's sound settings, or move back from it";

/// The Clipping badge's tooltip when Input Volume is above 100 %: either Input Volume or the raw
/// signal can clip, so advise lowering Input Volume first (audit 2, C-37; owner decision a5).
pub(crate) const CLIPPING_TIP_GAIN: &str = "The microphone's signal reaches full scale (0 dBFS) — lower Input Volume; if it still clips, lower the mic's level in your system's sound settings, or move back from it";

/// The Clipping badge's tooltip for the saved Input Volume (`1.0` is 100 %).
fn clipping_tip(input_volume: f64) -> &'static str {
    if input_volume > 1.0 { CLIPPING_TIP_GAIN } else { CLIPPING_TIP_RAW }
}

/// JavaScript's `Math.round`: halves go up (-50.5 → -50), where Rust's `round` goes away from 0.
fn js_round(x: f64) -> f64 {
    (x + 0.5).floor()
}

fn percent(db: f32) -> f32 {
    (db.clamp(MIN_THRESHOLD_DB, MAX_THRESHOLD_DB) - MIN_THRESHOLD_DB) / (MAX_THRESHOLD_DB - MIN_THRESHOLD_DB)
}

/// A compact volume / percentage slider card (`0%–max%`).
// Each argument is a part of the card its callers spell out at the call (the card's label, value,
// range, default and handler): a struct for them would only move the list.
#[allow(clippy::too_many_arguments)]
fn percent_slider_card(
    id: &'static str,
    title: &'static str,
    description: Option<&'static str>,
    pct: u32,
    max_pct: u32,
    default_pct: Option<u32>,
    cx: &App,
    on_change: impl Fn(u32, &mut App) + 'static,
) -> AnyElement {
    let theme = cx.theme();
    let on_reset = default_pct.filter(|&d| d != pct);
    let on_change = Rc::new(on_change);
    let on_change_reset = on_change.clone();
    let mut slider = Slider::new(id, pct as f32, 0., max_pct as f32).step(1.).fill().on_change(move |v: &f32, _, cx| {
        on_change(v.round().clamp(0., max_pct as f32) as u32, cx);
    });
    decibell_shell::probes::text(SharedString::from(format!("{id}-value")), &SharedString::from(format!("{pct}%")));
    if let Some(tick) = default_pct.filter(|&t| t > 0 && t < max_pct) {
        slider = slider.ticks([tick as f32]);
    }
    div()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_light)
        .p_4()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .child(Label::new(title).size(13.).weight(500.).color(theme.color_text_primary))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .when_some(on_reset, |this, def| {
                            // A tab stop that Enter / Space press, with the focus ring (audit 2, D-20).
                            let key = SharedString::from(format!("{id}-reset"));
                            this.child(
                                LinkButton::new(key.clone(), "Reset")
                                    .size(11.)
                                    .weight(500.)
                                    .recolor()
                                    .probe(key)
                                    .on_click(move |_, _, cx| on_change_reset(def, cx)),
                            )
                        })
                        .child(Badge::new(format!("{pct}%")).tone(BadgeTone::Value)),
                ),
        )
        .when_some(description, |this, desc| {
            this.child(
                div().mt_1().child(
                    Label::new(desc).size(12.).line_height(12. * 1.5).color(theme.color_text_muted),
                ),
            )
        })
        .child(div().mt_2p5().py(px(5.)).relative().children(decibell_shell::probes::probe(id)).child(slider))
        .into_any_element()
}

/// `DeviceSelector`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NsMode {
    Off,
    Standard,
    Enhanced,
}

impl NsMode {
    fn from_level(level: u8) -> Self {
        match level {
            0 => Self::Off,
            1 => Self::Standard,
            _ => Self::Enhanced,
        }
    }

    fn level(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Standard => 1,
            Self::Enhanced => 2,
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Off => "No background noise filtering — raw microphone signal",
            Self::Standard => "RNNoise — ultra-lightweight filtering with minimal CPU and lowest latency",
            Self::Enhanced => "DeepFilterNet3 — strongest AI removal for keyboards, fans, and room noise",
        }
    }
}

fn noise_suppression_card(level: u8, studio: bool, cx: &mut App) -> AnyElement {
    let theme = cx.theme();
    let mode = NsMode::from_level(level);
    div()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_light)
        .px_4()
        .py_3p5()
        .flex()
        .flex_col()
        .gap_3()
        .child(
            div()
                .child(Label::new("Noise Suppression").size(14.).weight(500.).color(theme.color_text_primary))
                .child(
                    div().mt_1().child(
                        Label::new(mode.description())
                            .size(12.)
                            .line_height(12. * 1.55)
                            .color(theme.color_text_muted),
                    ),
                ),
        )
        .child(
            SegmentedControl::new(
                "audio-ns",
                vec![
                    Segment::new(NsMode::Off, "Off").title("Disable background noise suppression"),
                    Segment::new(NsMode::Standard, "Standard").title("RNNoise — ultra-lightweight (~0.3% CPU, 10 ms latency)"),
                    Segment::new(NsMode::Enhanced, "Enhanced")
                        .title("DeepFilterNet3 — strongest suppression for keyboards, fans, and background noise (~1–2% CPU, 30 ms latency)"),
                ],
                mode,
            )
            .probe("audio-ns")
            .on_change(move |next: &NsMode, _, cx| {
                if let Some(level) = processing_change(studio, next.level()) {
                    actions::voice::set_noise_suppression_level(level, cx);
                }
            }),
        )
        .into_any_element()
}

fn device_selector(
    id: &'static str,
    label: &'static str,
    icon: IconName,
    devices: &[AudioDevice],
    selected: Option<&str>,
    on_change: impl Fn(Option<String>, &mut App) + 'static,
    cx: &App,
) -> AnyElement {
    use decibell_model::actions::voice::DEFAULT_COMMUNICATIONS_DEVICE;
    let theme = cx.theme();
    let effective_selected = match selected.filter(|s| !s.is_empty()) {
        #[cfg(not(target_os = "windows"))]
        Some(s) if s == DEFAULT_COMMUNICATIONS_DEVICE => None,
        other => other,
    };
    let missing = effective_selected
        .filter(|s| *s != DEFAULT_COMMUNICATIONS_DEVICE && !devices.iter().any(|d| d.name.as_ref() == *s));
    let mut options = vec![SelectOption::new(SharedString::default(), "Default").hint("Follows the system")];
    #[cfg(target_os = "windows")]
    options.push(
        SelectOption::new(SharedString::new_static(DEFAULT_COMMUNICATIONS_DEVICE), "Default (Communications)")
            .hint("Follows Windows communications device"),
    );
    options.extend(devices.iter().map(|d| SelectOption::new(d.name.clone(), d.label.clone())));
    if let Some(m) = missing {
        options.push(SelectOption::new(SharedString::from(m.to_string()), m.to_string()).hint("Not connected").disabled(true));
    }
    let value = SharedString::from(effective_selected.unwrap_or("").to_string());
    div()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_light)
        .p_4()
        .child(
            div()
                .mb_2p5()
                .flex()
                .items_center()
                .gap_2p5()
                .child(Icon::new(icon).size(px(16.)).color(theme.color_text_muted))
                .child(Label::new(label).size(13.).weight(500.).color(theme.color_text_secondary)),
        )
        .child(Select::options(id, Some(value), options).on_change(move |v: &SharedString, _, cx| {
            on_change((!v.is_empty()).then(|| v.to_string()), cx)
        }))
        .into_any_element()
}

impl AudioTab {
    fn input_mode_card(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.shown;
        let model = Model::global(cx).clone();
        let status = model.live.hotkeys.read(cx).status.clone();
        let theme = cx.theme();
        let ptt = s.input_mode == InputMode::PushToTalk;
        let open_keybinds = |_: &gpui::ClickEvent, _: &mut Window, cx: &mut App| {
            let nav = Model::global(cx).nav.clone();
            nav.update(cx, |n, cx| n.set_settings_tab("keybinds", cx));
        };
        let mut card = div()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_light)
            .p_4()
            .child(
                SegmentedControl::new(
                    "audio-input-mode",
                    vec![Segment::new(InputMode::VoiceActivity, "Voice activity"), Segment::new(InputMode::PushToTalk, "Push to talk")],
                    s.input_mode,
                )
                .on_change(|mode: &InputMode, _, cx| actions::hotkeys::set_input_mode(*mode == InputMode::PushToTalk, None, cx)),
            );
        if ptt {
            if s.ptt_keys.is_empty() {
                card = card.child(
                    div()
                        .mt_3()
                        .relative()
                        .children(decibell_harness::probes::probe("audio-no-ptt-hint"))
                        .flex()
                        .flex_wrap()
                        .items_baseline()
                        .child(
                            Label::new("No push to talk key yet — your mic stays closed.\u{a0}")
                                .size(12.)
                                .line_height(12. * 1.55)
                                .color(theme.color_danger),
                        )
                        .child(
                            TextLink::new("audio-add-ptt", "Add one in Keybinds", theme.color_accent_bright, theme.color_accent_bright)
                                .text(12., 500.)
                                .on_click(open_keybinds),
                        ),
                );
            } else {
                let mut keys = div().flex().min_w_0().flex_col().items_end().gap_1p5();
                for (i, (id, binding_keys)) in s.ptt_keys.iter().enumerate() {
                    let assigned = assigned_trigger(id, binding_keys, status.as_ref());
                    let swallowed = is_swallowed(id, binding_keys, decibell_core::hotkeys::Action::PushToTalk, status.as_ref());
                    keys = keys.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_end()
                            .gap_2()
                            .when(i > 0, |this| this.child(Label::new("or").size(11.).color(theme.color_text_muted)))
                            .child(key_chips(binding_keys, cx))
                            .when(swallowed, |this| this.child(swallow_badge(("audio-ptt-swallow", i), types_text(binding_keys), cx)))
                            .when_some(assigned, |this, a| {
                                this.child(Label::new(format!("(your desktop: {a})")).size(11.).color(theme.color_text_muted))
                            }),
                    );
                }
                keys = keys.child(
                    TextLink::new("audio-change-ptt", "Change in Keybinds", theme.color_accent_bright, theme.color_accent_bright)
                        .text(12., 500.)
                        .on_click(open_keybinds),
                );
                card = card.child(
                    div()
                        .mt_4()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap_4()
                        .child(
                            div().pt_0p5().child(
                                Label::new(if s.ptt_keys.len() > 1 { "Push to talk keys" } else { "Push to talk key" })
                                    .size(13.)
                                    .weight(500.)
                                    .color(theme.color_text_secondary),
                            ),
                        )
                        .child(keys),
                );
            }
            let delay = s.release_delay;
            card = card
                .child(
                    div()
                        .mt_4()
                        .flex()
                        .items_baseline()
                        .justify_between()
                        .child(Label::new("Release delay").size(13.).weight(500.).color(theme.color_text_secondary))
                        .child(Badge::new(format!("{delay} ms")).tone(BadgeTone::Value)),
                )
                .child(
                    div().mt_2p5().py(px(5.)).child(
                        Slider::new("audio-ptt-delay", delay as f32, 0., MAX_PTT_RELEASE_DELAY_MS as f32)
                            .step(10.)
                            .on_change(|ms: &f32, _, cx| actions::hotkeys::set_input_mode(true, Some(*ms as u32), cx)),
                    ),
                )
                .child(
                    div().mt_2().child(
                        Label::new("Keeps your mic open briefly after you let go, so the end of a word isn't cut off.")
                            .size(12.)
                            .line_height(12. * 1.55)
                            .color(theme.color_text_muted),
                    ),
                );
        }
        card.into_any_element()
    }

    fn threshold_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let auto = self.shown.auto_sensitivity && !self.shown.studio_mode;
        let threshold = self.shown.threshold as f32;
        let open_mic = threshold <= MIN_THRESHOLD_DB;
        let above = if auto { self.gate_open } else { open_mic || self.level >= threshold };
        let level_pct = percent(self.level);
        let threshold_pct = percent(threshold);
        let accent = theme.color_accent;
        let success = theme.color_success;
        let danger = theme.color_danger;
        let clipping_badge = self.clipping.then(|| {
            div()
                .id("audio-mic-clipping")
                .flex()
                .items_center()
                .gap_1p5()
                .rounded(theme.radius_sm)
                .bg(danger.opacity(0.16))
                .px_2()
                .py_0p5()
                .tooltip(title_tooltip(clipping_tip(self.shown.input_volume)))
                .child(div().size(px(6.)).rounded_full().bg(danger))
                .child(Label::new("Clipping").size(12.).weight(600.).color(danger).nowrap())
        });
        let status_text: SharedString = if auto && self.gate_open {
            "Active".into()
        } else if auto {
            "Auto".into()
        } else if open_mic {
            "Off".into()
        } else {
            format!("{} dB", js_round(f64::from(threshold)) as i64).into()
        };
        decibell_shell::probes::text("audio-sensitivity-badge", &status_text);
        let status_badge: AnyElement = if auto && self.gate_open {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .rounded(theme.radius_sm)
                .bg(success.opacity(0.16))
                .px_2()
                .py_0p5()
                .child(div().size(px(6.)).rounded_full().bg(success))
                .child(Label::new("Active").size(12.).weight(500.).color(success).nowrap())
                .into_any_element()
        } else {
            Badge::new(status_text).tone(BadgeTone::Value).into_any_element()
        };

        // What the meter's fill is drawn in, for the self-tests: red while clipping (C-36).
        decibell_shell::probes::text(
            "audio-meter-fill",
            &SharedString::new_static(if self.clipping { "clipping" } else if above { "above" } else { "below" }),
        );
        let bar_bounds = self.bar.clone();
        let mut bar = div()
            .id("audio-threshold-bar")
            .relative()
            .children(decibell_harness::probes::probe("audio-threshold-bar"))
            .h(px(6.))
            .w_full()
            .rounded_full()
            .bg(theme.color_track)
            .when(!auto, |this| {
                this.cursor_pointer().on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &gpui::MouseDownEvent, _, cx| {
                        let db = this.threshold_at(event.position.x);
                        this.dragging = true;
                        actions::voice::set_voice_threshold(db, cx);
                        cx.notify();
                    }),
                )
            })
            .child(canvas(move |b, _, _| bar_bounds.set(b), |_, _, _, _| {}).absolute().size_full())
            .children(decibell_shell::probes::probe("audio-threshold-bar"))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(relative(level_pct))
                    .rounded_full()
                    .bg(if self.clipping {
                        theme.color_danger.opacity(0.75)
                    } else if above {
                        theme.color_success.opacity(0.5)
                    } else {
                        theme.color_text_muted.opacity(0.25)
                    }),
            )
            .when(!auto, |this| {
                // The thumb, centred on the threshold: `h-[18px] w-[18px] rounded-full border-2
                // border-accent bg-bg-mid shadow-[0_0_8px_color-mix(accent 35%)]`.
                this.child(
                    div()
                        .absolute()
                        .top(px(-6.))
                        .left(relative(threshold_pct))
                        .ml(px(-9.))
                        .size(px(18.))
                        .rounded_full()
                        .border_2()
                        .border_color(accent)
                        .bg(theme.color_bg_mid)
                        .shadow(vec![gpui::BoxShadow::new(px(0.), px(0.), accent.opacity(0.35)).blur_radius(px(4.))]),
                )
            });
        if self.dragging {
            // Follow the pointer anywhere in the window until the button is released.
            let entity = cx.entity();
            bar = bar.child(
                canvas(
                    |_, _, _| {},
                    move |_, _, window, _| {
                        let e = entity.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture && event.pressed_button == Some(MouseButton::Left) {
                                e.update(cx, |this, cx| {
                                    let db = this.threshold_at(event.position.x);
                                    if db != this.shown.threshold {
                                        actions::voice::set_voice_threshold(db, cx);
                                    }
                                });
                            }
                        });
                        let e = entity.clone();
                        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                            if phase == DispatchPhase::Capture {
                                e.update(cx, |this, cx| {
                                    this.dragging = false;
                                    cx.notify();
                                });
                            }
                        });
                    },
                )
                .absolute()
                .size_0(),
            );
        }
        let _ = window;

        let header = div()
            .mb_3()
            .flex()
            .items_center()
            .gap_2p5()
            .child(Icon::new(IconName::SettingsUiMic).size(px(16.)).color(theme.color_text_muted))
            .child(Label::new("Voice Activity Threshold").size(14.).weight(500.).color(theme.color_text_primary))
            .child(div().flex_1())
            .when(!self.connected, |this| {
                this.child(
                    Button::new("audio-hear-myself", if self.loopback { "Hearing mic" } else { "Hear myself" })
                        .variant(if self.loopback { ButtonVariant::Primary } else { ButtonVariant::Outline })
                        .size(ButtonSize::Xs)
                        .probe("audio-hear-myself")
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_loopback(cx))),
                )
                .child(
                    Button::new("audio-test-mic", if self.test_active { "Stop test" } else { "Test mic" })
                        .variant(ButtonVariant::Outline)
                        .size(ButtonSize::Xs)
                        .probe("audio-test-mic")
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_test(cx))),
                )
            })
            .children(clipping_badge)
            .child(status_badge);
        let theme = cx.theme();
        div()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_light)
            .p_4()
            .child(header)
            .child(bar)
            .when(!auto, |this| {
                this.child(
                    div()
                        .mt_2p5()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new("Sensitive").size(11.).color(theme.color_text_muted))
                        .child(Label::new("Aggressive").size(11.).color(theme.color_text_muted)),
                )
            })
            .when(auto, |this| {
                let caption = sensitivity_caption(self.shown.ns);
                decibell_shell::probes::text("audio-sensitivity-caption", &SharedString::new_static(caption));
                this.child(
                    div().mt_2p5().child(
                        Label::new(caption)
                            .size(11.)
                            .color(theme.color_text_muted),
                    ),
                )
            })
            .into_any_element()
    }
}

impl Render for AudioTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let devices = model.live.voice.devices.read(cx);
        let (inputs, outputs) = (devices.inputs.clone(), devices.outputs.clone());
        let s = self.shown.clone();

        let input_pct = (s.input_volume * 100.0).round() as u32;
        let secondary_pct = (s.secondary_input_volume * 100.0).round() as u32;
        let output_pct = (s.output_volume * 100.0).round() as u32;
        let sec_enabled = s.secondary_input_enabled;
        let sec_processing = s.secondary_input_processing;
        let studio = s.studio_mode;
        let sec_matches_primary = sec_enabled && s.input_device == s.secondary_input_device;
        let warning_color = cx.theme().color_warning;
        let sec_t = motion::transition_flag(window, cx, "audio-secondary-input-reveal", sec_enabled, SECONDARY_REVEAL);
        let secondary_controls: Option<AnyElement> = (sec_enabled || sec_t > 0.).then(|| {
            let h_slot = self.secondary_h.clone();
            let reveal = ((sec_t - 0.12) / 0.88).clamp(0., 1.);
            let fallback_h = if sec_matches_primary { 330. } else { 306. };
            let target_h = {
                let measured = self.secondary_h.get();
                if measured > 0. { measured } else { fallback_h }
            };
            let record_h = canvas(
                move |bounds, _, _| {
                    h_slot.set(f32::from(bounds.size.height));
                },
                |_, _, _, _| {},
            )
            .absolute()
            .size_full();
            let content = div()
                .relative()
                .top(px(-8. * (1. - reveal)))
                .opacity(reveal)
                .flex()
                .flex_col()
                .gap_2p5()
                .child(device_selector(
                    "audio-secondary-input-device",
                    "Secondary Input Device",
                    IconName::SettingsUiMic,
                    &inputs,
                    s.secondary_input_device.as_deref(),
                    actions::voice::set_secondary_input_device,
                    cx,
                ))
                .when(sec_matches_primary, |this| {
                    this.child(
                        div().px_1().child(
                            Label::new("Matches your primary input — pick a different device to mix two inputs")
                                .size(12.)
                                .color(warning_color),
                        ),
                    )
                })
                .child(percent_slider_card(
                    "audio-secondary-input-volume",
                    "Secondary Input Volume",
                    None,
                    secondary_pct,
                    200,
                    Some(100),
                    cx,
                    |pct, cx| actions::voice::set_secondary_input_volume(pct as f64 / 100.0, cx),
                ))
                .child(
                    div().when(studio, |this| this.opacity(0.45)).child(
                        ToggleRow::new(
                            "audio-secondary-input-processing",
                            "Apply voice processing to secondary input",
                            "Run noise suppression and automatic gain on the secondary input — leave off for music, instruments, or soundboards",
                            sec_processing && !studio,
                        )
                        .probe("audio-secondary-input-processing")
                        .on_toggle(move |_, _, cx| {
                            if let Some(on) = processing_change(studio, !sec_processing) {
                                actions::voice::set_secondary_input_processing(on, cx);
                            }
                        }),
                    ),
                );
            let inner = div()
                .flex_none()
                .relative()
                .pt_2p5()
                .child(record_h)
                .child(content);
            if sec_t >= 1. {
                inner.into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .h(px(target_h * sec_t))
                    .overflow_hidden()
                    .child(inner)
                    .into_any_element()
            }
        });
        let device_section = div()
            .child(section_label("Devices", true, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(device_selector(
                        "audio-input-device",
                        "Input Device",
                        IconName::SettingsUiMic,
                        &inputs,
                        s.input_device.as_deref(),
                        actions::voice::set_input_device,
                        cx,
                    ))
                    .child(percent_slider_card(
                        "audio-input-volume",
                        "Input Volume",
                        None,
                        input_pct,
                        200,
                        Some(100),
                        cx,
                        |pct, cx| actions::voice::set_input_volume(pct as f64 / 100.0, cx),
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                ToggleRow::new(
                                    "audio-secondary-input",
                                    "Secondary input device",
                                    "Mix a second audio input (e.g. instrument, soundboard, or second mic) into your voice",
                                    sec_enabled,
                                )
                                .probe("audio-secondary-input")
                                .on_toggle(move |_, _, cx| actions::voice::set_secondary_input_enabled(!sec_enabled, cx)),
                            )
                            .children(secondary_controls),
                    )
                    .child(device_selector(
                        "audio-output-device",
                        "Output Device",
                        IconName::SettingsUiSpeaker,
                        &outputs,
                        s.output_device.as_deref(),
                        actions::voice::set_output_device,
                        cx,
                    ))
                    .child(percent_slider_card(
                        "audio-output-volume",
                        "Output Volume",
                        None,
                        output_pct,
                        200,
                        Some(100),
                        cx,
                        |pct, cx| actions::voice::set_output_volume(pct as f64 / 100.0, cx),
                    )),
            );
        let ptt_sounds = s.ptt_sounds_enabled;
        let mode_section = div()
            .child(section_label("Input Mode", true, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2p5()
                    .child(self.input_mode_card(cx))
                    .child(
                        ToggleRow::new(
                            "audio-ptt-sounds",
                            "Push-to-talk & push-to-mute sounds",
                            "Play subtle audio cues when pressing and releasing PTT or PTM keys",
                            ptt_sounds,
                        )
                        .probe("audio-ptt-sounds")
                        .on_toggle(move |_, _, cx| actions::voice::set_ptt_sounds_enabled(!ptt_sounds, cx)),
                    ),
            );
        let auto_sens = s.auto_sensitivity;
        let studio = s.studio_mode;
        let spatial = s.spatial_audio;
        let ignore_studio = s.spatial_ignore_studio;
        // What the self-tests read of the drawn state: the auto-sensitivity switch as drawn, and
        // whether the processing controls are drawn dimmed and inert (Studio Mode).
        decibell_shell::probes::text("audio-auto-sensitivity-drawn", &SharedString::new_static(if auto_sens && !studio { "on" } else { "off" }));
        decibell_shell::probes::text("audio-processing-drawn", &SharedString::new_static(if studio { "dimmed" } else { "live" }));
        let sensitivity = (s.input_mode == InputMode::VoiceActivity).then(|| {
            let auto_desc = auto_sensitivity_description(studio, s.ns);
            decibell_shell::probes::text("audio-auto-sensitivity-text", &SharedString::new_static(auto_desc));
            div()
                .child(section_label("Input Sensitivity", true, cx))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .child(
                            div().when(studio, |this| this.opacity(0.45)).child(
                                ToggleRow::new(
                                    "audio-auto-sensitivity",
                                    "Automatically determine input sensitivity",
                                    auto_desc,
                                    auto_sens && !studio,
                                )
                                .probe("audio-auto-sensitivity")
                                .on_toggle(move |_, _, cx| {
                                    if let Some(on) = auto_sensitivity_toggled(studio, auto_sens) {
                                        actions::voice::set_auto_sensitivity(on, cx);
                                    }
                                }),
                            ),
                        )
                        .child(self.threshold_bar(window, cx)),
                )
        });
        let processing = div().child(section_label("Voice Processing", true, cx)).child(
            div()
                .flex()
                .flex_col()
                .gap_2p5()
                .child(
                    ToggleRow::new(
                        "audio-studio-mode",
                        "Music / Studio Mode",
                        "Unprocessed full-range stereo audio (Opus Audio, complexity 10, no DTX) for music, instruments, and studio mics — use headphones to prevent echo",
                        studio,
                    )
                    .probe("audio-studio-mode")
                    .on_toggle(move |_, _, cx| actions::voice::set_studio_mode(!studio, cx)),
                )
                .child(
                    ToggleRow::new(
                        "audio-spatial-audio",
                        "Spatial Audio",
                        "Position people in 2D space around you for binaural headphone audio — arrange seats from the Spatial Audio button while in voice",
                        spatial,
                    )
                    .probe("audio-spatial-audio")
                    .on_toggle(move |_, _, cx| actions::voice::set_spatial_audio_enabled(!spatial, cx)),
                )
                .when(spatial, |this| {
                    this.child(
                        ToggleRow::new(
                            "audio-spatial-ignore-studio",
                            "Ignore spatial position for Studio Mode",
                            "Hear people using Music / Studio Mode in stereo as they send it, and leave them off the Spatial Audio stage. Off: their sound is folded to mono and placed like everyone else's",
                            ignore_studio,
                        )
                        .probe("audio-spatial-ignore-studio")
                        .on_toggle(move |_, _, cx| actions::voice::set_spatial_ignore_studio_mode(!ignore_studio, cx)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2p5()
                        .when(studio, |this| this.opacity(0.45))
                        .child(
                            ToggleRow::new("audio-aec", "Echo Cancellation", "Remove speaker audio bleeding into your microphone", s.aec)
                                .probe("audio-aec")
                                .on_toggle(move |_, _, cx| {
                                    if let Some(on) = processing_change(studio, !s.aec) {
                                        actions::voice::set_aec_enabled(on, cx);
                                    }
                                }),
                        )
                        .child(noise_suppression_card(s.ns, studio, cx))
                        .child(
                            ToggleRow::new("audio-agc", "Automatic Gain Control", "Normalize your microphone volume for consistent levels", s.agc)
                                .probe("audio-agc")
                                .on_toggle(move |_, _, cx| {
                                    if let Some(on) = processing_change(studio, !s.agc) {
                                        actions::voice::set_agc_enabled(on, cx);
                                    }
                                }),
                        ),
                ),
        );
        let separate = s.separate_stream_output;
        let stereo = s.stream_stereo;
        let ducking = s.stream_ducking_enabled;
        let ducking_amount = s.stream_ducking_amount as u32;
        let stream = div().child(section_label("Stream Audio", true, cx)).child(
            div()
                .flex()
                .flex_col()
                .gap_2p5()
                .child(
                    ToggleRow::new(
                        "audio-separate-stream",
                        "Separate stream output device",
                        "Route stream audio to a different output device than voice chat",
                        separate,
                    )
                    .probe("audio-separate-stream")
                    .on_toggle(move |_, _, cx| actions::voice::set_separate_stream_output(!separate, cx)),
                )
                .when(separate, |this| {
                    this.child(device_selector(
                        "audio-stream-output-device",
                        "Stream Output Device",
                        IconName::SettingsUiMusic,
                        &outputs,
                        s.stream_output_device.as_deref(),
                        actions::voice::set_stream_output_device,
                        cx,
                    ))
                })
                .child(
                    ToggleRow::new(
                        "audio-stereo",
                        "Stereo stream audio",
                        "Preserve left/right stereo positioning when watching streams",
                        stereo,
                    )
                    .probe("audio-stereo")
                    .on_toggle(move |_, _, cx| actions::voice::set_stream_stereo(!stereo, cx)),
                )
                .child(
                    ToggleRow::new(
                        "audio-stream-ducking",
                        "Stream audio ducking",
                        "Automatically lower watched stream volume when others speak in voice",
                        ducking,
                    )
                    .probe("audio-stream-ducking")
                    .on_toggle(move |_, _, cx| actions::voice::set_stream_ducking_enabled(!ducking, cx)),
                )
                .when(ducking, |this| {
                    this.child(percent_slider_card(
                        "audio-stream-ducking-amount",
                        "Ducking amount",
                        Some("How much to dampen stream audio while people are talking"),
                        ducking_amount,
                        100,
                        Some(50),
                        cx,
                        |pct, cx| actions::voice::set_stream_ducking_amount(pct as u8, cx),
                    ))
                }),
        );

        let body = div()
            .flex()
            .flex_col()
            .gap_6()
            .child(device_section)
            .child(mode_section)
            .children(sensitivity)
            .child(processing)
            .child(stream);
        super::pane(TabId::Audio, &self.scroll, &self.close).child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rounds_as_javascript() {
        assert_eq!(js_round(-50.5), -50.);
        assert_eq!(js_round(-50.6), -51.);
        assert_eq!(js_round(2.5), 3.);
        assert_eq!(js_round(-101.5) / 2., -50.5);
    }

    /// In Studio Mode the dimmed switch is inert: the saved choice stays what it was (C-25).
    #[test]
    fn the_auto_sensitivity_switch_changes_nothing_in_studio_mode() {
        assert_eq!(auto_sensitivity_toggled(true, true), None);
        assert_eq!(auto_sensitivity_toggled(true, false), None);
        assert_eq!(auto_sensitivity_toggled(false, true), Some(false));
        assert_eq!(auto_sensitivity_toggled(false, false), Some(true));
    }

    /// In Studio Mode the three dimmed processing controls are inert: each saved choice stays as
    /// left until Studio Mode ends (audit 2, C-25, D-18; owner decision a3).
    #[test]
    fn the_processing_controls_change_nothing_in_studio_mode() {
        assert_eq!(processing_change(true, false), None);
        assert_eq!(processing_change(true, true), None);
        assert_eq!(processing_change(true, NsMode::Off.level()), None);
        assert_eq!(processing_change(true, NsMode::Enhanced.level()), None);
        assert_eq!(processing_change(false, false), Some(false));
        assert_eq!(processing_change(false, true), Some(true));
        assert_eq!(processing_change(false, NsMode::Off.level()), Some(0));
        assert_eq!(processing_change(false, NsMode::Enhanced.level()), Some(2));
    }

    /// At Input Volume ≤ 100 % only the raw signal can clip; above 100 % Input Volume can too
    /// (audit 2, C-37; owner decision a5).
    #[test]
    fn the_clipping_tip_follows_input_volume() {
        assert_eq!(clipping_tip(0.5), CLIPPING_TIP_RAW);
        assert_eq!(clipping_tip(1.0), CLIPPING_TIP_RAW);
        assert_eq!(clipping_tip(1.01), CLIPPING_TIP_GAIN);
        assert_eq!(clipping_tip(2.0), CLIPPING_TIP_GAIN);
    }

    /// Studio Mode keeps priority for the auto-sensitivity description; otherwise Noise
    /// Suppression Off warns that the gate only follows loudness (audit 2, C-13; owner
    /// decision a7).
    #[test]
    fn the_auto_sensitivity_text_follows_noise_suppression() {
        for ns in [0, 1, 2] {
            assert_eq!(auto_sensitivity_description(true, ns), AUTO_SENSITIVITY_DESC_STUDIO);
        }
        assert_eq!(auto_sensitivity_description(false, 0), AUTO_SENSITIVITY_DESC_NS_OFF);
        assert_eq!(auto_sensitivity_description(false, 1), AUTO_SENSITIVITY_DESC_DEFAULT);
        assert_eq!(auto_sensitivity_description(false, 2), AUTO_SENSITIVITY_DESC_DEFAULT);
    }

    /// The caption under the bar in automatic mode says "speech" only where the gate listens for
    /// speech: not with Noise Suppression Off (owner decision a7).
    #[test]
    fn the_bar_caption_follows_noise_suppression() {
        assert_eq!(sensitivity_caption(0), "Bar turns green when your mic opens");
        assert_eq!(sensitivity_caption(1), "Bar turns green when speech opens your mic");
        assert_eq!(sensitivity_caption(2), "Bar turns green when speech opens your mic");
    }

    #[test]
    fn the_bar_maps_decibels_to_its_width() {
        assert_eq!(percent(-60.), 0.);
        assert_eq!(percent(-96.), 0.);
        assert_eq!(percent(0.), 1.);
        assert_eq!(percent(-30.), 0.5);
    }

    #[test]
    fn shown_tracks_spatial_ignore_studio_mode() {
        let mut cfg = AppSettings::default();
        let s = shown(&cfg);
        assert!(!s.spatial_audio);
        assert!(s.spatial_ignore_studio);
        cfg.spatial_audio_enabled = true;
        cfg.spatial_ignore_studio_mode = false;
        let s = shown(&cfg);
        assert!(s.spatial_audio);
        assert!(!s.spatial_ignore_studio);
    }
}
