//! The stream volume on a scrim (`VolumeControl` in `stage/StageTiles.tsx`): a mute toggle, an
//! 84 px range (`custom-slider`: a 14 px accent thumb in a 2 px black ring, the run up to it in the
//! accent, the rest `white/22`), the percentage.

use std::rc::Rc;

use decibell_ui::{ActiveTheme as _, Icon, IconName, title_tooltip};
use gpui::{
    App, Bounds, ClickEvent, DispatchPhase, ElementId, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, RenderOnce, SharedString, Window, canvas, div, prelude::*, px,
};

use crate::scrim::{black, scrim_base, scrim_text, white};

type ChangeHandler = Rc<dyn Fn(u16, &mut Window, &mut App)>;
type ToggleHandler = Rc<dyn Fn(&mut Window, &mut App)>;

/// The track's width (`w-21`), thumb diameter, and linear 0–300% range.
const TRACK: f32 = 84.;
const THUMB: f32 = 14.;
const MAX_VOLUME: f32 = 300.;

#[derive(IntoElement)]
pub struct VolumeControl {
    id: ElementId,
    /// The self-tests' probes: `<key>:mute` and `<key>:track`.
    probe: Option<SharedString>,
    volume: u16,
    on_change: Option<ChangeHandler>,
    on_toggle_mute: Option<ToggleHandler>,
}

impl VolumeControl {
    pub fn new(id: impl Into<ElementId>, volume: u16) -> Self {
        Self { id: id.into(), probe: None, volume: volume.min(300), on_change: None, on_toggle_mute: None }
    }

    /// Where the mute toggle and the track are, for the self-tests (`decibell_harness::probes`).
    pub fn probe(mut self, key: impl Into<SharedString>) -> Self {
        self.probe = Some(key.into());
        self
    }

    pub fn on_change(mut self, f: impl Fn(u16, &mut Window, &mut App) + 'static) -> Self {
        self.on_change = Some(Rc::new(f));
        self
    }

    pub fn on_toggle_mute(mut self, f: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_toggle_mute = Some(Rc::new(f));
        self
    }
}

/// The value under a pointer at `x` on a track laid out at `bounds` (0–300% linear,
/// snapping within ±3% of 100%).
fn value_at(x: Pixels, bounds: Bounds<Pixels>) -> u16 {
    let run = f32::from(bounds.size.width) - THUMB;
    let at = f32::from(x - bounds.left()) - THUMB / 2.;
    let pct = ((at / run).clamp(0., 1.) * MAX_VOLUME).round() as u16;
    if pct.abs_diff(100) <= 3 { 100 } else { pct }
}

impl RenderOnce for VolumeControl {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let dragging = window.use_keyed_state((self.id.clone(), "drag"), cx, |_, _| false);
        let theme = cx.theme();
        let volume = self.volume;
        let accent = theme.color_accent;
        let error = theme.color_error;
        let muted = volume == 0;
        let fill = (volume as f32 / MAX_VOLUME).clamp(0., 1.);
        let tick_100_x = (100. / MAX_VOLUME) * (TRACK - THUMB) + THUMB / 2. - 1.;
        let on_change = self.on_change.clone();
        let probe = |part: &str| self.probe.as_ref().and_then(|key| decibell_shell::probes::probe(format!("{key}:{part}")));
        let (track_probe, mute_probe) = (probe("track"), probe("mute"));
        let track = {
            let on_change = on_change.clone();
            let dragging = dragging.clone();
            let thumb_x = fill * (TRACK - THUMB);
            div()
                .id((self.id.clone(), "track"))
                .relative()
                .flex_none()
                .w(px(TRACK))
                .h_1()
                .rounded_full()
                .bg(white(0.22))
                .cursor_pointer()
                .children(track_probe)
                .child(div().absolute().left_0().top_0().h_1().w(px(thumb_x + THUMB / 2.)).rounded_full().bg(accent))
                .child(div().absolute().top(px(-2.)).left(px(tick_100_x)).w(px(2.)).h(px(8.)).rounded_full().bg(white(0.45)))
                .child(
                    div()
                        .absolute()
                        .top(px(-5.))
                        .left(px(thumb_x))
                        .size(px(THUMB))
                        .rounded_full()
                        .border_2()
                        .border_color(black(1.))
                        .bg(accent),
                )
                .tooltip(title_tooltip(SharedString::from(format!("Stream volume: {volume}%"))))
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, _, window, _| {
                            let on_down = on_change.clone();
                            let dragging_down = dragging.clone();
                            window.on_mouse_event(move |e: &MouseDownEvent, phase, window, cx| {
                                if phase == DispatchPhase::Bubble
                                    && e.button == MouseButton::Left
                                    && bounds.dilate(px(5.)).contains(&e.position)
                                {
                                    cx.stop_propagation();
                                    dragging_down.update(cx, |d, cx| {
                                        *d = true;
                                        cx.notify();
                                    });
                                    if let Some(f) = &on_down {
                                        f(value_at(e.position.x, bounds), window, cx);
                                    }
                                }
                            });
                            let on_move = on_change.clone();
                            let dragging_move = dragging.clone();
                            window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, cx| {
                                if phase == DispatchPhase::Bubble
                                    && *dragging_move.read(cx)
                                    && e.dragging()
                                    && let Some(f) = &on_move
                                {
                                    f(value_at(e.position.x, bounds), window, cx);
                                }
                            });
                            let dragging_up = dragging.clone();
                            window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                                if phase == DispatchPhase::Bubble && *dragging_up.read(cx) {
                                    dragging_up.update(cx, |d, cx| {
                                        *d = false;
                                        cx.notify();
                                    });
                                }
                            });
                        },
                    )
                    .absolute()
                    .size_full(),
                )
        };
        let toggle = self.on_toggle_mute.clone();
        scrim_base(cx)
            .id(self.id.clone())
            .h_8()
            .gap_2p5()
            .px_2p5()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(|_: &ClickEvent, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id((self.id.clone(), "mute"))
                    .relative()
                    .children(mute_probe)
                    .cursor_pointer()
                    .tooltip(title_tooltip(if muted { "Unmute stream" } else { "Mute stream" }))
                    .on_click(move |_: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        if let Some(f) = &toggle {
                            f(window, cx);
                        }
                    })
                    .child(
                        Icon::new(if muted { IconName::StageSpeakerMuted } else { IconName::StageSpeaker })
                            .size(px(15.))
                            .color(if muted { error } else { white(1.) }),
                    ),
            )
            .child(track)
            .child(div().w_9().child(scrim_text(format!("{volume}%"), white(0.7), cx)))
    }
}
