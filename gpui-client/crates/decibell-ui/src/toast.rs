//! Toasts (`stores/toastStore.ts` + `components/ToastStack.tsx`): a store anyone can push to and
//! the stack the app draws centred in the active middle column (or under the title bar when there
//! is no middle view), above every dialog.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    Animation, AnimationExt as _, App, AppContext as _, Bounds, Context, ElementId, Entity, Global,
    IntoElement, Pixels, Point, RenderOnce, SharedString, Size, Task, Window, WindowId, canvas,
    div, point, prelude::*, px,
};

use crate::popover::{MENU_MARGIN, Placed, Placement};
use crate::{ActiveTheme as _, IconButton, IconName, Label, LinkButton, TITLEBAR_HEIGHT, motion};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastSeverity {
    Error,
    Warning,
    Info,
    Success,
}

/// What a toast's action runs.
pub type ActionHandler = Rc<dyn Fn(&mut Window, &mut App) + 'static>;

/// A button on a toast; running it dismisses the toast.
#[derive(Clone)]
pub struct ToastAction {
    pub label: SharedString,
    pub run: ActionHandler,
}

/// What to show. `duration` defaults to 5 s.
#[derive(Clone)]
pub struct Toast {
    pub severity: ToastSeverity,
    pub title: SharedString,
    pub body: Option<SharedString>,
    pub duration: Duration,
    pub action: Option<ToastAction>,
}

impl Toast {
    fn new(severity: ToastSeverity, title: impl Into<SharedString>) -> Self {
        Self {
            severity,
            title: title.into(),
            body: None,
            duration: Duration::from_secs(5),
            action: None,
        }
    }

    pub fn error(title: impl Into<SharedString>) -> Self {
        Self::new(ToastSeverity::Error, title)
    }

    pub fn warning(title: impl Into<SharedString>) -> Self {
        Self::new(ToastSeverity::Warning, title)
    }

    pub fn info(title: impl Into<SharedString>) -> Self {
        Self::new(ToastSeverity::Info, title)
    }

    pub fn success(title: impl Into<SharedString>) -> Self {
        Self::new(ToastSeverity::Success, title)
    }

    /// The line under the title. An empty body is no body ([`toast_body`]): the toast is a
    /// title-only one (closed by a click on it, no ✕).
    pub fn body(mut self, body: impl Into<SharedString>) -> Self {
        self.body = toast_body(Some(body.into()));
        self
    }

    pub fn duration(mut self, duration: Duration) -> Self {
        self.duration = duration;
        self
    }

    pub fn action(mut self, label: impl Into<SharedString>, run: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.action = Some(ToastAction {
            label: label.into(),
            run: Rc::new(run),
        });
        self
    }
}

/// What a toast shows under its title: none for an empty one. The one definition the kit's store
/// (deduping, the title-only card) and the model's toasts (`decibell_model::stores::toasts`, whose
/// `push` keeps the same rule) go by: the renderer's `toast.body &&` and `(t.body ?? "") ===
/// (input.body ?? "")`.
pub fn toast_body(body: Option<SharedString>) -> Option<SharedString> {
    body.filter(|body| !body.is_empty())
}

/// A shown toast's id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToastId(u64);

impl ToastId {
    /// The number its probes are keyed by (`toast:<n>`, `toast-dismiss:<n>`).
    pub fn get(self) -> u64 {
        self.0
    }
}

struct Shown {
    id: ToastId,
    toast: Toast,
    /// The dismiss timer: it exists only while the toast is shown (dropping it cancels it).
    _timer: Task<()>,
}

/// The toasts on screen. Push with [`Toasts::push`] from anywhere that has the app.
pub struct ToastStore {
    shown: Vec<Shown>,
    next: u64,
}

struct ToastsGlobal(Entity<ToastStore>);

impl Global for ToastsGlobal {}

/// The toast store's API (the renderer's `toast.error(…)` & co.).
///
/// ```ignore
/// Toasts::push(cx, Toast::error("Voice moderation failed").body(error.to_string()));
/// Toasts::push(cx, Toast::info("Copied").duration(Duration::from_secs(2)));
/// ```
pub struct Toasts;

impl Toasts {
    /// The store, made on first use.
    pub fn store(cx: &mut App) -> Entity<ToastStore> {
        if let Some(global) = cx.try_global::<ToastsGlobal>() {
            return global.0.clone();
        }
        let store = cx.new(|_| ToastStore {
            shown: Vec::new(),
            next: 1,
        });
        cx.set_global(ToastsGlobal(store.clone()));
        store
    }

    /// Shows a toast, or returns the id of the identical one already shown (same severity, title
    /// and body: a flapping event source doesn't stack copies).
    pub fn push(cx: &mut App, toast: Toast) -> ToastId {
        Self::store(cx).update(cx, |store, cx| store.push(toast, cx))
    }

    pub fn dismiss(cx: &mut App, id: ToastId) {
        Self::store(cx).update(cx, |store, cx| store.dismiss(id, cx))
    }

    /// Dismisses every toast (signing out, closing the window they belong to).
    pub fn dismiss_all(cx: &mut App) {
        Self::store(cx).update(cx, |store, cx| {
            if !store.shown.is_empty() {
                store.shown.clear();
                cx.notify();
            }
        })
    }

    /// How many toasts are shown (and so how many dismiss timers exist).
    pub fn count(cx: &mut App) -> usize {
        Self::store(cx).read(cx).shown.len()
    }

    /// Whether toast `id` is still shown (not dismissed by its ✕, its action or its timer).
    pub fn is_shown(cx: &mut App, id: ToastId) -> bool {
        Self::store(cx).read(cx).shown.iter().any(|shown| shown.id == id)
    }
}

impl ToastStore {
    fn push(&mut self, mut toast: Toast, cx: &mut Context<Self>) -> ToastId {
        toast.body = toast_body(toast.body.take());
        if let Some(existing) = self.shown.iter().find(|shown| {
            shown.toast.severity == toast.severity
                && shown.toast.title == toast.title
                && shown.toast.body == toast.body
        }) {
            return existing.id;
        }
        let id = ToastId(self.next);
        self.next += 1;
        let duration = toast.duration;
        let timer = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            this.update(cx, |store, cx| store.dismiss(id, cx)).ok();
        });
        self.shown.push(Shown {
            id,
            toast,
            _timer: timer,
        });
        cx.notify();
        id
    }

    fn dismiss(&mut self, id: ToastId, cx: &mut Context<Self>) {
        let before = self.shown.len();
        self.shown.retain(|shown| shown.id != id);
        if self.shown.len() != before {
            cx.notify();
        }
    }
}

/// Breathing room between the top of the middle column's content (or the title bar when there is
/// no middle view) and the first toast card.
const TOAST_GAP: Pixels = px(14.);

#[derive(Clone, Copy)]
struct Recorded {
    view: &'static str,
    bounds: Bounds<Pixels>,
    header: Pixels,
}

#[derive(Clone, Copy, Default)]
struct Area {
    pane: Option<Recorded>,
    column: Option<Recorded>,
}

thread_local! {
    static AREAS: RefCell<HashMap<WindowId, Area>> = RefCell::new(HashMap::new());
}

fn record(window: &Window, update: impl FnOnce(&mut Area)) {
    let id = window.window_handle().window_id();
    AREAS.with(|areas| update(areas.borrow_mut().entry(id).or_default()));
}

fn anchor_of(area: Area) -> Option<(Pixels, Pixels)> {
    let chosen = match (area.pane, area.column) {
        (Some(pane), Some(column)) if column.view == pane.view => column,
        (Some(pane), _) => pane,
        _ => return None,
    };
    Some((chosen.bounds.center().x, chosen.bounds.top() + chosen.header))
}

/// An invisible child filling its `relative()` parent: the pane toasts centre on when the active
/// view records no narrower [`toast_column`]. `header` is the height of any header at the top of
/// the pane so toasts sit below it.
pub fn toast_pane(view: &'static str, header: Pixels) -> impl IntoElement {
    canvas(
        move |bounds, window, _| {
            record(window, |area| area.pane = Some(Recorded { view, bounds, header }));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// An invisible child filling its `relative()` parent: the narrower middle column (chat column,
/// DM conversation) toasts centre on while [`toast_pane`] carries the same `view`.
pub fn toast_column(view: &'static str, header: Pixels) -> impl IntoElement {
    canvas(
        move |bounds, window, _| {
            record(window, |area| area.column = Some(Recorded { view, bounds, header }));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

/// Forgets the recorded toast area for `window` (when leaving the signed-in layout, so the
/// sign-in page falls back to the window rather than reusing the last main view's box).
pub fn clear_toast_area(window: &Window) {
    let id = window.window_handle().window_id();
    AREAS.with(|areas| {
        areas.borrow_mut().remove(&id);
    });
}

/// `(centre x, top of the content under the header)` for `window`, or `None` when no pane is
/// recorded.
pub(crate) fn toast_anchor(window: &Window) -> Option<(Pixels, Pixels)> {
    let id = window.window_handle().window_id();
    AREAS.with(|areas| areas.borrow().get(&id).copied().and_then(anchor_of))
}

/// Top-left corner of the toast stack in window coordinates: centred on `anchor` (or on the
/// visible window, under [`TITLEBAR_HEIGHT`], when there is no middle view), [`TOAST_GAP`] below
/// it, and clamped at least [`MENU_MARGIN`] inside the visible window on both sides.
pub(crate) fn toast_origin(
    anchor: Option<(Pixels, Pixels)>,
    window: Bounds<Pixels>,
    stack: Size<Pixels>,
) -> Point<Pixels> {
    let (centre, top) = anchor.unwrap_or((window.center().x, window.top() + TITLEBAR_HEIGHT));
    let min_left = window.left() + MENU_MARGIN;
    let max_left = (window.right() - stack.width - MENU_MARGIN).max(min_left);
    let left = (centre - stack.width / 2.).clamp(min_left, max_left);
    point(left, top + TOAST_GAP)
}

/// The toast stack: centred in the active middle column (recorded with [`toast_pane`] /
/// [`toast_column`]), 14 px below its header, or 14 px below the title bar when there is no
/// middle view, drawn above every dialog (`TOAST_PRIORITY`). Each toast is a compact,
/// Discord-style rounded dark card with a crisp status-colored outline and a filled circular
/// status icon, entering with a short pop-down animation. Draw one in the root view; it reads the
/// store, so pushing a toast redraws it.
///
/// ```ignore
/// div().size_full().child(content).child(ToastStack::new())
/// ```
#[derive(IntoElement, Default)]
pub struct ToastStack;

impl ToastStack {
    pub fn new() -> Self {
        Self
    }
}

impl RenderOnce for ToastStack {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let store = Toasts::store(cx);
        let toasts: Vec<(ToastId, Toast)> = store
            .read(cx)
            .shown
            .iter()
            .map(|shown| (shown.id, shown.toast.clone()))
            .collect();
        if toasts.is_empty() {
            return div().into_any_element();
        }
        let cards: Vec<_> = toasts
            .into_iter()
            .map(|(id, toast)| toast_card(id, toast, window, cx))
            .collect();
        crate::layer::layer(
            crate::layer::TOAST_PRIORITY,
            Placed::new(Placement::Toasts).child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .children(cards),
            ),
        )
        .into_any_element()
    }
}

/// Filled 20 px circular status disc with a crisp cutout glyph inside (Discord toast style):
/// checkmark for success, X for error, `!` for warning, `i` for info.
fn toast_badge(severity: ToastSeverity, tone: gpui::Hsla, cutout: gpui::Hsla) -> gpui::Div {
    let disc = div()
        .flex()
        .flex_none()
        .size(px(20.))
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(tone);
    match severity {
        ToastSeverity::Success => disc.child(
            crate::Icon::new(IconName::Checkmark)
                .size(px(12.))
                .stroke_width(3.2)
                .color(cutout),
        ),
        ToastSeverity::Error => disc.child(
            crate::Icon::new(IconName::Close)
                .size(px(11.5))
                .stroke_width(3.2)
                .color(cutout),
        ),
        ToastSeverity::Warning => disc.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(2.))
                .child(div().w(px(2.2)).h(px(6.)).rounded_full().bg(cutout))
                .child(div().size(px(2.4)).rounded_full().bg(cutout)),
        ),
        ToastSeverity::Info => disc.child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(2.))
                .child(div().size(px(2.4)).rounded_full().bg(cutout))
                .child(div().w(px(2.2)).h(px(6.)).rounded_full().bg(cutout)),
        ),
    }
}

fn toast_card(id: ToastId, toast: Toast, window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
    // A title-only toast's card is the control (a click or Enter / Space / Escape closes it), so it
    // is in the tab order as its ✕ is on the others (D-24).
    let compact = toast.body.is_none() && toast.action.is_none();
    let element_id = ElementId::Integer(id.0);
    let focus = compact.then(|| crate::interaction::focus_handle(window, cx, (element_id.clone(), "focus"), true));
    let ring = crate::interaction::ring(cx);
    let theme = cx.theme();
    let tone = match toast.severity {
        ToastSeverity::Error => theme.color_error,
        ToastSeverity::Warning => theme.color_warning,
        ToastSeverity::Info => theme.color_info,
        ToastSeverity::Success => theme.color_success,
    };
    let cutout = if theme.color_bg_primary.l < 0.5 {
        theme.color_bg_primary
    } else {
        theme.color_on_error
    };
    // Subtle dark tinted fill + crisp status outline, matching Discord's toast style.
    let fill = motion::mix(theme.color_bg_secondary, tone, 0.06);
    let outline = tone.opacity(match toast.severity {
        ToastSeverity::Error => 0.75,
        ToastSeverity::Success | ToastSeverity::Warning => 0.68,
        ToastSeverity::Info => 0.58,
    });
    let card = div()
        .id(element_id.clone())
        .relative()
        .children(decibell_harness::probes::enabled().then(|| format!("toast:{}", id.0)).and_then(decibell_harness::probes::probe))
        .occlude()
        // Escape closes the toast the focus is in (its ✕, its action, or a title-only card), as
        // the kit's menus and popovers close on it.
        .on_key_down(move |event, _, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                Toasts::dismiss(cx, id);
            }
        })
        .flex()
        .max_w(px(440.))
        .rounded(px(12.))
        .border_1()
        .border_color(outline)
        .bg(fill)
        .shadow(theme.shadow_float.clone());

    if let Some(focus) = &focus
        && decibell_harness::probes::enabled()
    {
        let focused = SharedString::new_static(if focus.is_focused(window) { "yes" } else { "no" });
        decibell_harness::probes::text(format!("toast-focus:{}", id.0), &focused);
    }
    let card = if let Some(focus) = focus {
        card.items_center()
            .gap_2p5()
            .px_4()
            .py_2p5()
            .cursor_pointer()
            .track_focus(&focus)
            .focus_visible(move |style| style.shadow(ring.clone()))
            .on_key_down(move |event, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    Toasts::dismiss(cx, id);
                }
            })
            .on_click(move |_, _, cx| Toasts::dismiss(cx, id))
            .child(toast_badge(toast.severity, tone, cutout))
            .child(
                Label::new(toast.title)
                    .size(14.)
                    .weight(500.)
                    .color(theme.color_text_bright),
            )
    } else {
        card.items_start()
            .gap_2p5()
            .pl_4()
            .pr_3()
            .py_3()
            .child(div().mt(px(1.)).child(toast_badge(toast.severity, tone, cutout)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .child(
                        Label::new(toast.title)
                            .size(13.5)
                            .weight(500.)
                            .color(theme.color_text_bright),
                    )
                    .when_some(toast.body, |this, body| {
                        this.child(
                            div().mt_0p5().child(
                                Label::new(body)
                                    .size(12.)
                                    .line_height(12. * 1.45)
                                    .color(theme.color_text_secondary),
                            ),
                        )
                    })
                    .when_some(toast.action, |this, action| {
                        let probe = decibell_harness::probes::probe(SharedString::from(format!("toast-action:{}", action.label)));
                        this.child(
                            div().mt_1p5().flex().child(
                                // A flex box: the probe's canvas (absolute, no insets) sits on the link.
                                div()
                                    .relative()
                                    .flex()
                                    .child(LinkButton::new((element_id.clone(), "action"), action.label).on_click(
                                        move |_, window, cx| {
                                            Toasts::dismiss(cx, id);
                                            (action.run)(window, cx);
                                        },
                                    ))
                                    .children(probe),
                            ),
                        )
                    }),
            )
            .child(
                div()
                    .ml_1()
                    .relative()
                    .child(
                        IconButton::new((element_id.clone(), "dismiss"), IconName::Close)
                            .small()
                            .on_click(move |_, _, cx| Toasts::dismiss(cx, id)),
                    )
                    .children(
                        decibell_harness::probes::enabled()
                            .then(|| format!("toast-dismiss:{}", id.0))
                            .and_then(decibell_harness::probes::probe),
                    ),
            )
    };

    card.with_animation(
        (element_id, "toast-in"),
        Animation::new(Duration::from_millis(200)).with_easing(motion::EASE.easing()),
        |card, t| card.opacity(t).top(px(-8. * (1. - t))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D-23: an empty body is no body, in the builder and for a toast built field by field: the
    /// same toast as one without a body (deduped), and a title-only card.
    #[gpui::test]
    fn an_empty_body_is_no_body(cx: &mut gpui::TestAppContext) {
        let (a, b, c) = cx.update(|cx| {
            let a = Toasts::push(cx, Toast::info("Moved").body(""));
            let b = Toasts::push(cx, Toast::info("Moved"));
            let mut raw = Toast::warning("Raw");
            raw.body = Some(SharedString::default());
            let c = Toasts::push(cx, raw);
            (a, b, c)
        });
        assert_eq!(a, b, "no body and an empty one are the same toast");
        cx.update(|cx| {
            assert_eq!(Toasts::count(cx), 2);
            let store = Toasts::store(cx);
            let store = store.read(cx);
            assert!(store.shown.iter().all(|shown| shown.toast.body.is_none()), "an empty body is stored as none");
            assert!(store.shown.iter().any(|shown| shown.id == c));
        });
        assert_eq!(toast_body(Some("x".into())).as_deref(), Some("x"));
        assert_eq!(toast_body(Some("".into())), None);
    }

    struct Stack;

    impl gpui::Render for Stack {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            crate::focus_navigation(div()).size_full().child(ToastStack::new())
        }
    }

    /// D-24: a title-only toast is a tab stop; Escape closes it (and Enter / Space).
    #[gpui::test]
    fn a_title_only_toast_closes_from_the_keyboard(cx: &mut gpui::TestAppContext) {
        decibell_harness::probes::enable_for_selftest();
        cx.update(|cx| crate::Theme::init(cx, decibell_theme::ThemeId::PureBlack));
        let window = cx.add_window(|_, _| Stack);
        let id = cx.update(|cx| Toasts::push(cx, Toast::info("Copied").duration(Duration::from_secs(60))));
        cx.run_until_parked();
        let key = format!("toast-focus:{}", id.get());
        assert_eq!(decibell_harness::probes::text_of(&key).as_deref(), Some("no"));
        let any: gpui::AnyWindowHandle = window.into();
        cx.update_window(any, |_, window, cx| window.focus_next(cx)).unwrap();
        cx.run_until_parked();
        assert_eq!(decibell_harness::probes::text_of(&key).as_deref(), Some("yes"), "focus_next reached the title-only toast");
        cx.update_window(any, |_, window, cx| {
            window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert!(!cx.update(|cx| Toasts::is_shown(cx, id)), "Escape on the focused title-only toast closes it");
    }

    #[test]
    fn toast_origin_places_and_clamps() {
        let window = Bounds::new(point(px(10.), px(10.)), gpui::size(px(1280.), px(800.)));
        let stack = gpui::size(px(300.), px(48.));
        // Centred on the anchor, 14 px below it.
        assert_eq!(
            toast_origin(Some((px(640.), px(155.))), window, stack),
            point(px(490.), px(169.))
        );
        // Too close to the left edge: clamped 8 px inside the visible window.
        assert_eq!(
            toast_origin(Some((px(50.), px(155.))), window, stack),
            point(px(18.), px(169.))
        );
        // Too close to the right edge: clamped 8 px inside the visible window.
        assert_eq!(
            toast_origin(Some((px(1250.), px(155.))), window, stack),
            point(px(982.), px(169.))
        );
        // No anchor (no middle view): 46 px under the visible top, centred on the visible window.
        assert_eq!(
            toast_origin(None, window, stack),
            point(px(500.), px(56.))
        );
    }

    #[gpui::test]
    fn toast_area_ignores_mismatched_column_and_clears(cx: &mut gpui::TestAppContext) {
        let window = cx.add_window(|_, _| Stack);
        let any: gpui::AnyWindowHandle = window.into();
        let pane = Bounds::new(point(px(249.), px(97.)), gpui::size(px(1022.), px(695.)));
        let column = Bounds::new(point(px(249.), px(145.)), gpui::size(px(762.), px(647.)));
        cx.update_window(any, |_, window, _| {
            assert_eq!(toast_anchor(window), None);
            record(window, |area| {
                area.pane = Some(Recorded { view: "server", bounds: pane, header: px(48.) });
            });
            assert_eq!(toast_anchor(window), Some((px(760.), px(145.))));
            record(window, |area| {
                area.column = Some(Recorded { view: "server", bounds: column, header: px(0.) });
            });
            assert_eq!(toast_anchor(window), Some((px(630.), px(145.))));
            // Switching views updates the pane tag: the stale column from "server" is ignored.
            record(window, |area| {
                area.pane = Some(Recorded { view: "home", bounds: pane, header: px(48.) });
            });
            assert_eq!(toast_anchor(window), Some((px(760.), px(145.))));
            // Leaving the signed-in layout clears the recorded area.
            clear_toast_area(window);
            assert_eq!(toast_anchor(window), None);
        })
        .unwrap();
    }
}
