//! Dialogs: [`Modal`] (the backdrop, the fade, Escape and backdrop-click requests, the focus trap)
//! and [`ConfirmModal`] (`components/ConfirmModal.tsx`).

use std::rc::Rc;

use gpui::{
    AnyElement, App, Bounds, ClickEvent, Element, ElementId, FocusHandle, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, MouseButton, ParentElement, Pixels, RenderOnce,
    SharedString, Window, div, prelude::*, px,
};

use crate::motion::{self, CubicBezier, Transition};
use crate::popover::{Placed, Placement, visible_window_bounds};
use crate::{ActiveTheme as _, Button, ButtonVariant, Label};

/// Why a modal asks to close. The owner decides: close it (`open = false`), or refuse and say
/// why (a settings window with unsaved changes shakes its save bar instead).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseRequest {
    Escape,
    Backdrop,
}

type CloseHandler = Rc<dyn Fn(CloseRequest, &mut Window, &mut App) + 'static>;
type KeyHandler = Rc<dyn Fn(&mut Window, &mut App) + 'static>;

/// Backdrop fade timings for modal open & close.
const BACKDROP_OPEN: Transition = Transition::new(180, CubicBezier::new(0.16, 1.0, 0.3, 1.0));
const BACKDROP_CLOSE: Transition = Transition::new(150, CubicBezier::new(0.4, 0.0, 1.0, 1.0));
/// Crisp spring-deceleration pop-in from thin air (`scale 0.80 → 1.0` with a tiny ~1.015 settle)
/// and matching fast shrink-out (`1.0 → 0.84`) on close.
const POP_OPEN: Transition = Transition::new(190, CubicBezier::new(0.2, 1.14, 0.32, 1.0));
const POP_CLOSE: Transition = Transition::new(145, CubicBezier::new(0.4, 0.0, 0.85, 0.35));

/// Slightly slower, more composed timings for large near-full-window surfaces (Settings windows)
/// whose edges travel further across the screen.
const LARGE_BACKDROP_OPEN: Transition = Transition::new(220, CubicBezier::new(0.16, 1.0, 0.3, 1.0));
const LARGE_BACKDROP_CLOSE: Transition = Transition::new(190, CubicBezier::new(0.4, 0.0, 1.0, 1.0));
const LARGE_POP_OPEN: Transition = Transition::new(240, CubicBezier::new(0.2, 1.10, 0.32, 1.0));
const LARGE_POP_CLOSE: Transition = Transition::new(185, CubicBezier::new(0.4, 0.0, 0.85, 0.35));

/// Wraps a single child element and paints its entire scene subtree uniformly scaled around its
/// geometric center without changing layout or triggering text reflow.
struct Scaled {
    scale: f32,
    child: AnyElement,
}

impl Element for Scaled {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_scene_scale(bounds.center(), self.scale, |window| {
            self.child.paint(window, cx);
        });
    }
}

/// The renderer's dialog backdrop: `rgba(0,0,0,0.65)` (inline in ConfirmModal / SettingsModal,
/// not a theme token).
const BACKDROP: Hsla = Hsla {
    h: 0.,
    s: 0.,
    l: 0.,
    a: 0.65,
};

struct ModalState {
    /// Where focus was before the modal opened, to go back to as it closes.
    restore: Option<FocusHandle>,
    was_open: bool,
}

/// The modals open now, in the order they opened (their layers' focus handles): where the focus
/// goes back to when something drops it while one is up ([`topmost_modal`]).
#[derive(Default)]
struct OpenModals(Vec<gpui::WeakFocusHandle>);

impl gpui::Global for OpenModals {}

fn open_modals(cx: &mut App) -> &mut OpenModals {
    cx.default_global::<OpenModals>()
}

/// The layer of the modal opened last that is still open, if any: the window's root gives the
/// focus there instead of taking it when the focus is dropped (an explicit `blur()`, a focused
/// control that went away) while a modal is up, so the modal keeps its Esc, Enter and Tab.
pub fn topmost_modal(cx: &mut App) -> Option<FocusHandle> {
    let open = open_modals(cx);
    open.0.retain(|weak| weak.upgrade().is_some());
    open.0.last().and_then(gpui::WeakFocusHandle::upgrade)
}

/// A modal layer over the whole window: the backdrop darkens and the content fades in over
/// 300 ms as `open` turns true, and out as it turns false (render it whether open or not, as
/// ConfirmModal is: it stays drawn through the fade-out, then draws nothing). The renderer's
/// `scale(0.95 → 1)` is left out: GPUI cannot scale a box. While open: focus moves into it and
/// Tab / Shift-Tab cycle inside it; Escape and a press on the backdrop call `on_close` (the owner
/// may refuse); closing gives focus back. A modal opened from inside another one draws over it
/// and takes the keys first. The content must `.occlude()` (as [`dialog_card`] does) so that a
/// press on it is not a press on the backdrop.
///
/// ```ignore
/// Modal::new("leave-server", self.confirming)
///     .on_close(cx.listener(|this, _: &CloseRequest, _, cx| { this.confirming = false; cx.notify() }))
///     .child(card)
/// ```
#[derive(IntoElement)]
pub struct Modal {
    id: ElementId,
    open: bool,
    large: bool,
    on_close: Option<CloseHandler>,
    on_enter: Option<KeyHandler>,
    within: Option<(Bounds<Pixels>, Pixels)>,
    padding: Option<(f32, f32)>,
    children: Vec<AnyElement>,
}

impl Modal {
    pub fn new(id: impl Into<ElementId>, open: bool) -> Self {
        Self {
            id: id.into(),
            open,
            large: false,
            on_close: None,
            on_enter: None,
            within: None,
            padding: None,
            children: Vec::new(),
        }
    }

    /// Uses the slightly slower, more composed open/close curve suited to large near-full-window
    /// frames such as Settings windows.
    pub fn large(mut self) -> Self {
        self.large = true;
        self
    }

    /// Enter (unmodified) anywhere in the modal while it is open, before the focused control
    /// sees it: the renderer's document-level Enter (`ConfirmModal`: confirms with nothing
    /// focused, and with Cancel focused too). Leave it unset where Enter belongs to the controls
    /// (a form submits from its inputs only).
    pub fn on_enter(mut self, handler: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.on_enter = Some(Rc::new(handler));
        self
    }

    /// Dim `region` (window coordinates, corners of `radius`) instead of the whole window and
    /// centre the content in it; a press outside it is still a press on the backdrop. The
    /// renderer's rename and change-password dialogs are `fixed inset-0` inside the Settings
    /// window, whose `transform` makes the window their containing block (and its `overflow-hidden
    /// rounded-xl` their clip): they dim the Settings window only
    /// ([`crate::settings::dialog_region`]).
    pub fn within(mut self, region: Bounds<Pixels>, radius: Pixels) -> Self {
        self.within = Some((region, radius));
        self
    }

    pub fn on_close(mut self, handler: impl Fn(&CloseRequest, &mut Window, &mut App) + 'static) -> Self {
        self.on_close = Some(Rc::new(move |request, window, cx| handler(&request, window, cx)));
        self
    }

    /// The backdrop's padding (x, y), which sets a large window's margin.
    pub fn padding(mut self, x: f32, y: f32) -> Self {
        self.padding = Some((x, y));
        self
    }
}

impl ParentElement for Modal {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl RenderOnce for Modal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = self.id;
        let (backdrop_open, backdrop_close, pop_open, pop_close) = if self.large {
            (LARGE_BACKDROP_OPEN, LARGE_BACKDROP_CLOSE, LARGE_POP_OPEN, LARGE_POP_CLOSE)
        } else {
            (BACKDROP_OPEN, BACKDROP_CLOSE, POP_OPEN, POP_CLOSE)
        };
        let backdrop_t = motion::transition_from(
            window,
            cx,
            (id.clone(), "shown"),
            0.,
            if self.open { 1. } else { 0. },
            if self.open { backdrop_open } else { backdrop_close },
        )
        .clamp(0., 1.);
        let pop_t = motion::transition_from(
            window,
            cx,
            (id.clone(), "pop"),
            0.,
            if self.open { 1. } else { 0. },
            if self.open { pop_open } else { pop_close },
        );
        let focus = crate::interaction::focus_handle(window, cx, (id.clone(), "focus"), false);
        let state = window.use_keyed_state((id.clone(), "modal"), cx, |_, _| ModalState {
            restore: None,
            was_open: false,
        });
        let was_open = state.read(cx).was_open;
        if self.open && !was_open {
            // Opening: remember where focus was, then take it.
            let restore = window.focused(cx);
            state.update(cx, |state, _| {
                state.restore = restore;
                state.was_open = true;
            });
            open_modals(cx).0.push(focus.downgrade());
            let focus = focus.clone();
            window.defer(cx, move |window, cx| {
                if !focus.contains_focused(window, cx) {
                    focus.focus(window, cx);
                }
            });
        } else if !self.open && was_open {
            let restore = state.update(cx, |state, _| {
                state.was_open = false;
                state.restore.take()
            });
            let closed = focus.clone();
            open_modals(cx).0.retain(|weak| weak.upgrade().is_some_and(|handle| handle != closed));
            if let Some(restore) = restore {
                window.defer(cx, move |window, cx| restore.focus(window, cx));
            }
        }
        if !self.open && backdrop_t <= 0. && pop_t <= 0. {
            return div().into_any_element();
        }

        let bounds = visible_window_bounds(window, cx);
        let on_close = self.on_close;
        let open = self.open;
        let (pad_x, pad_y) = self.padding.unwrap_or((16., 16.));
        // Pop out of thin air from 0.80 → 1.0 (with tiny overshoot) on open; shrink smoothly to
        // 0.84 on close. Under reduce_motion both `pop_t` and `backdrop_t` snap immediately to 0/1.
        let (open_from, close_to) = if self.large { (0.84, 0.88) } else { (0.80, 0.84) };
        let card_scale = if self.open {
            open_from + (1. - open_from) * pop_t
        } else {
            close_to + (1. - close_to) * pop_t.clamp(0., 1.)
        };
        let card_opacity = if self.open {
            (pop_t / 0.72).clamp(0., 1.)
        } else {
            pop_t.clamp(0., 1.)
        };
        let content = Scaled {
            scale: card_scale,
            child: div()
                .id((id.clone(), "content"))
                .flex()
                .justify_center()
                .size_full()
                .items_center()
                .opacity(card_opacity)
                .children(self.children)
                .into_any_element(),
        };
        let content = match self.within {
            None => content.into_any_element(),
            Some((region, radius)) => div()
                .absolute()
                .left(region.origin.x - bounds.origin.x)
                .top(region.origin.y - bounds.origin.y)
                .w(region.size.width)
                .h(region.size.height)
                .overflow_hidden()
                .rounded(radius)
                .bg(BACKDROP.opacity(backdrop_t))
                .child(content)
                .into_any_element(),
        };
        let layer = div()
            .id(id.clone())
            .track_focus(&focus)
            .occlude()
            .w(bounds.size.width)
            .h(bounds.size.height)
            .when(self.within.is_none(), |this| {
                this.flex()
                    .items_center()
                    .justify_center()
                    .px(px(pad_x))
                    .py(px(pad_y))
                    .bg(BACKDROP.opacity(backdrop_t))
            })
            .when_some(self.on_enter, |this, handler| {
                this.capture_key_down(move |event, window, cx| {
                    let keystroke = &event.keystroke;
                    if open && keystroke.key == "enter" && !keystroke.modifiers.modified() {
                        // Taken here, the focused control (a button Enter would click) never
                        // sees it.
                        cx.stop_propagation();
                        window.prevent_default();
                        handler(window, cx);
                    }
                })
            })
            .on_mouse_down(MouseButton::Left, {
                let on_close = on_close.clone();
                move |_, window, cx| {
                    // Only a press on the backdrop itself: the content occludes it.
                    if open && let Some(handler) = &on_close {
                        handler(CloseRequest::Backdrop, window, cx);
                    }
                }
            })
            .on_action({
                let focus = focus.clone();
                move |_: &crate::FocusNext, window, cx| trap_tab(&focus, false, window, cx)
            })
            .on_action({
                let focus = focus.clone();
                move |_: &crate::FocusPrev, window, cx| trap_tab(&focus, true, window, cx)
            })
            .on_key_down({
                move |event, window, cx| {
                    let keystroke = &event.keystroke;
                    match keystroke.key.as_str() {
                        "escape" if !keystroke.modifiers.modified() => {
                            cx.stop_propagation();
                            if open && let Some(handler) = &on_close {
                                handler(CloseRequest::Escape, window, cx);
                            }
                        }
                        _ => {}
                    }
                }
            })
            .child(content);
        // A modal opened inside another layer (a confirmation in a settings window) stacks above
        // it (`crate::layer`).
        crate::layer::layer(crate::popover::MODAL_PRIORITY, Placed::new(Placement::At(bounds.origin)).child(layer))
            .into_any_element()
    }
}

/// Tab / Shift-Tab inside a modal: move to the next tab stop, skipping (and so cycling past)
/// everything outside it. Nothing focusable inside: the modal itself keeps focus.
fn trap_tab(modal: &FocusHandle, backwards: bool, window: &mut Window, cx: &mut App) {
    for _ in 0..256 {
        if backwards {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        if modal.contains_focused(window, cx) && !modal.is_focused(window) {
            return;
        }
        if window.focused(cx).is_none() {
            break;
        }
    }
    modal.focus(window, cx);
}

/// The look of a dialog card: `w-full max-w-[400px] rounded-xl border border-border
/// bg-bg-secondary p-6 shadow-modal` (`max_width` overrides the 400).
/// `DeleteMessageConfirmModal`'s second paragraph (`mt-3 text-[11px] text-text-muted`): "Tip: hold
/// [Shift] while clicking the trash icon to skip this confirmation next time.", the key cap a
/// `<kbd>` (`rounded-sm border border-border bg-bg-darkest px-1.5 py-0.5 font-mono text-[10px]
/// text-text-secondary`). The paragraph wraps between words as the browser's does; the key cap's
/// vertical padding doesn't grow its line (an inline box's padding doesn't in CSS).
pub fn delete_message_tip(cx: &App) -> gpui::AnyElement {
    let theme = cx.theme();
    // 11 px at the inherited 1.5 line height.
    const LINE: f32 = 16.5;
    let word = |text: &'static str| Label::new(text).size(11.).line_height(LINE).color(theme.color_text_muted).into_any_element();
    let key = div()
        // `py-0.5` (2 px) above and below a 15 px line and a 1 px border: 21 px, laid out in 16.5.
        .my(px(-(2. + 1. + 15. - LINE) / 2.))
        .rounded(theme.radius_sm)
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_darkest)
        .px_1p5()
        .py_0p5()
        .child(Label::new("Shift").font(crate::FontRole::Mono).size(10.).line_height(15.).color(theme.color_text_secondary))
        .into_any_element();
    let mut words = vec![word("Tip:"), word("hold"), key];
    for w in "while clicking the trash icon to skip this confirmation next time.".split(' ') {
        // `split` borrows from a static string: every piece is static too.
        words.push(word(w));
    }
    div()
        .mt_3()
        .flex()
        .flex_wrap()
        .items_center()
        // A space at 11 px Inter.
        .gap_x(px(3.))
        .children(words)
        .into_any_element()
}

pub fn dialog_card(max_width: f32, cx: &App) -> gpui::Div {
    let theme = cx.theme();
    div()
        .occlude()
        .relative()
        .children(decibell_harness::probes::control(|| "dialog".into()))
        .w_full()
        .max_w(px(max_width))
        .rounded(theme.radius_xl)
        .border_1()
        .border_color(theme.color_border)
        .bg(theme.color_bg_secondary)
        .p_6()
        .shadow(theme.shadow_modal.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConfirmTone {
    /// The destructive button (`bg-error`).
    #[default]
    Danger,
    /// An ordinary choice (the primary button).
    Accent,
}

type Handler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// The small confirmation dialog (delete message, leave server): title, body, Cancel and the
/// confirm button; Escape or the backdrop cancels, Enter confirms (as the renderer's document
/// listener: with nothing in the dialog focused, and with Cancel focused too; Space activates a
/// focused button). `busy` shows a spinner on the confirm button and ignores Enter.
///
/// ```ignore
/// ConfirmModal::new("delete-message", self.confirm.is_some(), "Delete message", "Delete")
///     .message("Delete this message? This cannot be undone.")
///     .on_confirm(cx.listener(|this, _: &ClickEvent, window, cx| this.delete(window, cx)))
///     .on_cancel(cx.listener(|this, _: &ClickEvent, _, cx| { this.confirm = None; cx.notify() }))
/// ```
#[derive(IntoElement)]
pub struct ConfirmModal {
    id: ElementId,
    open: bool,
    title: SharedString,
    confirm_label: SharedString,
    cancel_label: SharedString,
    /// Enter answers Cancel instead of the confirm button.
    default_cancel: bool,
    message: Option<SharedString>,
    body: Vec<AnyElement>,
    tone: ConfirmTone,
    confirm_disabled: bool,
    busy: bool,
    secondary: Option<(SharedString, Handler)>,
    on_confirm: Option<Handler>,
    on_cancel: Option<Handler>,
}

impl ConfirmModal {
    pub fn new(
        id: impl Into<ElementId>,
        open: bool,
        title: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            open,
            title: title.into(),
            confirm_label: confirm_label.into(),
            cancel_label: SharedString::new_static("Cancel"),
            default_cancel: false,
            message: None,
            body: Vec::new(),
            tone: ConfirmTone::Danger,
            confirm_disabled: false,
            busy: false,
            secondary: None,
            on_confirm: None,
            on_cancel: None,
        }
    }

    /// The body as one paragraph (`mt-2 text-[13px] text-text-secondary`). It is kept while the
    /// dialog fades out, so an owner clearing its state on confirm doesn't blank it.
    pub fn message(mut self, message: impl Into<SharedString>) -> Self {
        self.message = Some(message.into());
        self
    }

    /// The cancel button's label ("Cancel" unless the dialog names it: "Keep uploading").
    pub fn cancel_label(mut self, label: impl Into<SharedString>) -> Self {
        self.cancel_label = label.into();
        self
    }

    /// Enter answers Cancel (the safe choice is the default: a message box's `defaultId: 0`).
    pub fn default_cancel(mut self) -> Self {
        self.default_cancel = true;
        self
    }

    pub fn tone(mut self, tone: ConfirmTone) -> Self {
        self.tone = tone;
        self
    }

    /// Greys the confirm button out; Enter does nothing.
    pub fn confirm_disabled(mut self, disabled: bool) -> Self {
        self.confirm_disabled = disabled;
        self
    }

    pub fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self
    }

    /// A middle choice between Cancel and the confirm button (the card widens to `max-w-lg`).
    pub fn secondary(mut self, label: impl Into<SharedString>, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.secondary = Some((label.into(), Rc::new(handler)));
        self
    }

    pub fn on_confirm(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_confirm = Some(Rc::new(handler));
        self
    }

    /// Cancel, Escape and a press on the backdrop.
    pub fn on_cancel(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_cancel = Some(Rc::new(handler));
        self
    }
}

impl ParentElement for ConfirmModal {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.body.extend(elements)
    }
}

impl RenderOnce for ConfirmModal {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = self.id.clone();
        let open = self.open;
        // The last message shown while open, for the fade-out.
        let frozen = window.use_keyed_state((id.clone(), "frozen"), cx, |_, _| None::<SharedString>);
        if open && self.message.is_some() && frozen.read(cx).as_ref() != self.message.as_ref() {
            let message = self.message.clone();
            frozen.update(cx, |frozen, _| *frozen = message);
        }
        let message = if open { self.message.clone() } else { frozen.read(cx).clone() };
        let confirmable = !self.confirm_disabled && !self.busy;
        let on_confirm = self.on_confirm.clone();
        let on_cancel = self.on_cancel.clone();
        let theme = cx.theme();
        let secondary_text = theme.color_text_secondary;

        let confirm = {
            let on_confirm = on_confirm.clone();
            Button::new((id.clone(), "confirm"), self.confirm_label.clone())
                .variant(match self.tone {
                    ConfirmTone::Danger => ButtonVariant::Danger,
                    ConfirmTone::Accent => ButtonVariant::Primary,
                })
                .disabled(self.confirm_disabled)
                .loading(self.busy)
                .map(|button| if decibell_harness::probes::enabled() { button.probe(format!("{id}-confirm")) } else { button })
                .on_click(move |event, window, cx| {
                    if open && confirmable && let Some(handler) = &on_confirm {
                        handler(event, window, cx);
                    }
                })
        };
        let cancel = {
            let on_cancel = on_cancel.clone();
            Button::new((id.clone(), "cancel"), self.cancel_label.clone())
                .variant(ButtonVariant::Secondary)
                .map(|button| if decibell_harness::probes::enabled() { button.probe(format!("{id}-cancel")) } else { button })
                .on_click(move |event, window, cx| {
                    if open && let Some(handler) = &on_cancel {
                        handler(event, window, cx);
                    }
                })
        };
        let secondary = self.secondary.map(|(label, handler)| {
            Button::new((id.clone(), "secondary"), label)
                .variant(ButtonVariant::Secondary)
                .on_click(move |event, window, cx| {
                    if open {
                        handler(event, window, cx);
                    }
                })
        });
        let wide = secondary.is_some();

        let default_cancel = self.default_cancel;
        let card = dialog_card(if wide { 512. } else { 400. }, cx)
            .child(
                Label::new(self.title)
                    .size(16.)
                    .weight(600.)
                    .color(theme.color_text_primary),
            )
            .when_some(message, |this, message| {
                this.child(div().mt_2().child(Label::new(message).size(13.).color(secondary_text)))
            })
            .children(self.body)
            .child(
                div()
                    .mt_5()
                    .flex()
                    .flex_wrap()
                    .justify_end()
                    .gap_2()
                    .child(cancel)
                    .children(secondary)
                    .child(confirm),
            );

        let on_cancel_enter = on_cancel.clone();
        Modal::new(id, open)
            .on_close(move |_, window, cx| {
                if let Some(handler) = &on_cancel {
                    handler(&ClickEvent::default(), window, cx);
                }
            })
            // `onKeyDown` on the document: Enter confirms whatever is focused (the modal's own
            // layer when it opens, Cancel after a Tab), unless the button is disabled or busy.
            // With `default_cancel` Enter takes the safe choice instead (the quit guard's "Keep
            // uploading").
            .on_enter(move |window, cx| {
                if default_cancel {
                    if let Some(handler) = &on_cancel_enter {
                        handler(&ClickEvent::default(), window, cx);
                    }
                } else if confirmable && let Some(handler) = &on_confirm {
                    handler(&ClickEvent::default(), window, cx);
                }
            })
            .child(card)
    }
}
