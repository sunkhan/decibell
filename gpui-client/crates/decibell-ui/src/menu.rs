//! Context menus and the menus of settings popovers: `features/servers/tabs/settingsUi.tsx`
//! (`Popover`, `MenuItem`, `MenuDivider`), `features/voice/UserContextMenu.tsx` (section labels,
//! the volume slider row, "Move to…" unfolding in place), `features/voice/DeviceContextMenu.tsx`
//! (checkable rows).

use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, ElementId, FocusHandle, IntoElement, Keystroke, Pixels, Point, RenderOnce,
    SharedString, Transformation, Window, div, prelude::*, px, radians, svg,
};

use crate::icon::icon_path;
use crate::interaction::focus_handle;
use crate::motion::{self, Transition, mix};
use crate::popover::{DismissEvent, Dismissal, MENU_MARGIN, Placed, Placement, Side, drop_in, visible_window_bounds};
use crate::{ActiveTheme as _, FontRole, Icon, IconName, Label};

type Handler = Rc<dyn Fn(&mut Window, &mut App) + 'static>;
type ClickHandler = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// One row of a [`ContextMenu`]: `flex items-center gap-2.5 rounded-md px-2.5 py-2 text-[13px]
/// font-medium text-text-primary hover:bg-surface-hover focus-visible:bg-surface-hover`, a 15 px
/// `text-text-muted` icon; danger rows `text-error hover:bg-error/10`; disabled at 40 %.
pub struct MenuItem {
    label: SharedString,
    icon: Option<IconName>,
    danger: bool,
    disabled: bool,
    checked: Option<bool>,
    hint: Option<SharedString>,
    expanded: Option<bool>,
    keep_open: bool,
    on_click: Option<ClickHandler>,
}

impl MenuItem {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            danger: false,
            disabled: false,
            checked: None,
            hint: None,
            expanded: None,
            keep_open: false,
            on_click: None,
        }
    }

    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A choice row (`DeviceContextMenu`): a 12 px accent tick when checked, its space kept when not.
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    /// Muted text at the row's end (a shortcut).
    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// A row that unfolds the rows after it in place ("Move to…"): a chevron that turns 90° and
    /// takes the accent while `expanded`. Clicking it keeps the menu open.
    pub fn expander(mut self, expanded: bool) -> Self {
        self.expanded = Some(expanded);
        self.keep_open = true;
        self
    }

    /// Don't close the menu after running the action (a toggle such as Mute).
    pub fn keep_open(mut self) -> Self {
        self.keep_open = true;
        self
    }

    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Rc::new(handler));
        self
    }
}

/// What a [`ContextMenu`] holds.
pub enum MenuEntry {
    Item(MenuItem),
    /// `mx-2.5 my-1 h-px bg-border-divider`.
    Separator,
    /// A section heading: `px-2.5 pb-1 pt-1.5 text-[10px] font-semibold uppercase
    /// tracking-[0.07em] text-text-muted` ("Moderation").
    Label(SharedString),
    /// Anything else (a header with an avatar, the volume slider row).
    Custom(AnyElement),
}

impl From<MenuItem> for MenuEntry {
    fn from(item: MenuItem) -> Self {
        MenuEntry::Item(item)
    }
}

/// A menu at a point (a right click, or under a button): `rounded-lg border border-border
/// bg-bg-light p-1 shadow-float`, entering with `dropIn`, kept inside the window (flipped above or
/// to the left of the anchor when it does not fit, as `useMenuPosition` does) and scrolling when
/// taller than the window. The first row takes focus; ↑ / ↓ move, Enter / Space run, Escape, a
/// press outside or the window losing focus close it (`on_dismiss`). A row's action closes it
/// unless the row says otherwise.
///
/// ```ignore
/// ContextMenu::new("member-menu", position)
///     .entry(MenuItem::new("Copy ID").icon(IconName::SettingsKey).on_click(…))
///     .entry(MenuEntry::Separator)
///     .entry(MenuItem::new("Kick").icon(IconName::SettingsUserX).danger().on_click(…))
///     .on_dismiss(cx.listener(|this, _: &DismissEvent, _, cx| { this.menu = None; cx.notify() }))
/// ```
#[derive(IntoElement)]
pub struct ContextMenu {
    id: ElementId,
    anchor: Point<Pixels>,
    prefer: Side,
    width: Option<Pixels>,
    entries: Vec<MenuEntry>,
    on_dismiss: Option<Handler>,
    sidebar: bool,
}

impl ContextMenu {
    pub fn new(id: impl Into<ElementId>, anchor: Point<Pixels>) -> Self {
        Self {
            id: id.into(),
            anchor,
            prefer: Side::Below,
            width: None,
            entries: Vec::new(),
            on_dismiss: None,
            sidebar: false,
        }
    }

    /// The channel list's menu (`ServerChannelsSidebar`'s context menu and its `ContextMenuItem`
    /// rows): `rounded-md p-[5px]`, rows `rounded-sm px-2.5 py-[8px] text-[13px]` in
    /// `text-text-secondary` (danger: `text-text-muted`, `hover:text-error hover:bg-error/10`),
    /// no icons.
    pub fn sidebar(mut self) -> Self {
        self.sidebar = true;
        self
    }

    pub fn prefer(mut self, side: Side) -> Self {
        self.prefer = side;
        self
    }

    /// A fixed width (`w-[220px]`); else as wide as the widest row.
    pub fn width(mut self, width: Pixels) -> Self {
        self.width = Some(width);
        self
    }

    pub fn entry(mut self, entry: impl Into<MenuEntry>) -> Self {
        self.entries.push(entry.into());
        self
    }

    pub fn entries(mut self, entries: impl IntoIterator<Item = MenuEntry>) -> Self {
        self.entries.extend(entries);
        self
    }

    pub fn on_dismiss(mut self, handler: impl Fn(&DismissEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_dismiss = Some(Rc::new(move |window, cx| handler(&DismissEvent, window, cx)));
        self
    }
}

impl RenderOnce for ContextMenu {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let id = self.id;
        let on_dismiss: Handler = self.on_dismiss.unwrap_or_else(|| Rc::new(|_, _| {}));
        let dismissal = Dismissal::new(window, cx, &id, on_dismiss);
        let dismiss = dismissal.handler();

        // Every enabled row's focus handle, in order, for the arrow keys.
        let mut handles: Vec<FocusHandle> = Vec::new();
        let mut rows: Vec<AnyElement> = Vec::new();
        for (index, entry) in self.entries.into_iter().enumerate() {
            let row_id = ElementId::NamedChild(Arc::new(id.clone()), SharedString::from(index.to_string()));
            match entry {
                MenuEntry::Item(item) => {
                    let focus = focus_handle(window, cx, (row_id.clone(), "focus"), false);
                    if !item.disabled {
                        handles.push(focus.clone());
                    }
                    rows.push(menu_row(row_id, item, focus, dismiss.clone(), self.sidebar, window, cx));
                }
                MenuEntry::Separator => {
                    let theme = cx.theme();
                    rows.push(
                        div()
                            .mx_2p5()
                            .my_1()
                            .h(px(1.))
                            .bg(theme.color_border_divider)
                            .into_any_element(),
                    );
                }
                MenuEntry::Label(label) => {
                    let theme = cx.theme();
                    rows.push(
                        div()
                            .px_2p5()
                            .pb_1()
                            .pt_1p5()
                            .child(
                                Label::new(SharedString::from(label.to_uppercase()))
                                    .size(10.)
                                    .weight(600.)
                                    .color(theme.color_text_muted),
                            )
                            .into_any_element(),
                    );
                }
                MenuEntry::Custom(element) => rows.push(element),
            }
        }

        // The first row takes focus as the menu opens (settingsUi's Popover).
        let first_focus = window.use_keyed_state((id.clone(), "first-focus"), cx, |_, _| false);
        if !*first_focus.read(cx)
            && let Some(first) = handles.first().cloned()
        {
            first_focus.update(cx, |done, _| *done = true);
            window.defer(cx, move |window, cx| first.focus(window, cx));
        }

        let theme = cx.theme();
        let max_height = visible_window_bounds(window, cx).size.height - MENU_MARGIN * 2.;
        let menu = div()
            .id(id.clone())
            .occlude()
            .flex()
            .flex_col()
            .min_w(px(180.))
            .when_some(self.width, |this, width| this.w(width))
            .max_h(max_height)
            .overflow_hidden()
            .rounded(if self.sidebar { theme.radius_md } else { theme.radius_lg })
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_light)
            .shadow(theme.shadow_float.clone())
            .map(|this| if self.sidebar { this.p(px(5.)) } else { this.p_1() })
            .on_key_down(move |event, window, cx| {
                if move_menu_focus(&handles, &event.keystroke, window, cx) {
                    cx.stop_propagation();
                }
            })
            .children(rows);
        crate::layer::layer(
            4,
            Placed::new(Placement::Menu {
                anchor: self.anchor,
                prefer: self.prefer,
            })
            .child(drop_in(id, dismissal.attach(menu))),
        )
    }
}

/// The keyboard's way into a context menu, as the desktops have it: the context-menu key (the
/// `Menu` keysym on Linux, `VK_APPS` on Windows: GPUI names both "menu") or Shift+F10. An element
/// that opens a menu on a right click opens it on these while it has the keyboard focus.
pub fn opens_context_menu(keystroke: &Keystroke) -> bool {
    let m = &keystroke.modifiers;
    let plain = !m.control && !m.alt && !m.platform && !m.function;
    match keystroke.key.as_str() {
        "menu" => plain && !m.shift,
        "f10" => plain && m.shift,
        _ => false,
    }
}

/// A menu's arrow keys over its focusable rows, in order (what [`ContextMenu`] does): ↓ / ↑ move to
/// the next / previous row and wrap, Home / End to the first / last; with no row focused ↓ takes the
/// first and ↑ the last. True when the key was one of those and focus moved (the caller stops the
/// key there).
pub fn move_menu_focus(handles: &[FocusHandle], keystroke: &Keystroke, window: &mut Window, cx: &mut App) -> bool {
    let key = keystroke.key.as_str();
    if !matches!(key, "down" | "up" | "home" | "end") || handles.is_empty() {
        return false;
    }
    let at = handles.iter().position(|handle| handle.is_focused(window));
    let len = handles.len();
    let next = match (key, at) {
        ("home", _) => 0,
        ("end", _) => len - 1,
        ("down", Some(at)) => (at + 1) % len,
        ("up", Some(at)) => (at + len - 1) % len,
        ("down", None) => 0,
        _ => len - 1,
    };
    handles[next].focus(window, cx);
    true
}

fn menu_row(
    id: ElementId,
    item: MenuItem,
    focus: FocusHandle,
    dismiss: Handler,
    sidebar: bool,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    if sidebar {
        return sidebar_row(id, item, focus, dismiss, window, cx);
    }
    let expand_t = item.expanded.map(|expanded| {
        motion::transition_flag(window, cx, (id.clone(), "expanded"), expanded, Transition::TAILWIND)
    });
    let theme = cx.theme();
    let focused = focus.is_focused(window) && window.last_input_was_keyboard();
    let (text, icon_color, hover_bg) = if item.danger {
        (theme.color_error, theme.color_error, theme.color_error.opacity(0.1))
    } else {
        (theme.color_text_primary, theme.color_text_muted, theme.color_surface_hover)
    };
    let disabled = item.disabled;
    let keep_open = item.keep_open;
    let on_click = item.on_click.clone();
    // Where the row is, for the self-tests (`menu-item:<label>`; nothing unless probes are on).
    let probe = decibell_harness::probes::enabled().then(|| decibell_harness::probes::probe(format!("menu-item:{}", item.label))).flatten();

    div()
        .id(id)
        .track_focus(&focus)
        .when_some(probe, |this, probe| this.relative().child(probe))
        .flex()
        .w_full()
        .items_center()
        .gap_2p5()
        .rounded(theme.radius_md)
        .px_2p5()
        .py_2()
        .when(focused, |this| this.bg(hover_bg))
        .map(|this| {
            if disabled {
                this.opacity(0.4)
            } else {
                this.cursor_pointer()
                    .hover(move |style| style.bg(hover_bg))
                    .on_click(move |event, window, cx| {
                        if let Some(handler) = &on_click {
                            handler(event, window, cx);
                        }
                        if !keep_open {
                            dismiss(window, cx);
                        }
                    })
            }
        })
        .when_some(item.checked, |this, checked| {
            this.child(div().flex_none().size(px(12.)).when(checked, |this| {
                this.child(
                    Icon::new(IconName::Checkmark)
                        .size(px(12.))
                        .stroke_width(3.)
                        .color(theme.color_accent),
                )
            }))
        })
        .when_some(item.icon, |this, icon| this.child(Icon::new(icon).size(px(15.)).color(icon_color)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Label::new(item.label).size(13.).weight(500.).color(text).truncate()),
        )
        .when_some(item.hint, |this, hint| {
            this.child(
                Label::new(hint)
                    .font(FontRole::Meta)
                    .size(11.)
                    .color(theme.color_text_muted),
            )
        })
        .when_some(expand_t, |this, t| {
            this.child(
                svg()
                    .path(icon_path(IconName::ChevronRight, None))
                    .size(px(12.))
                    .flex_none()
                    .text_color(mix(theme.color_text_muted, theme.color_accent, t.round()))
                    .with_transformation(Transformation::rotate(radians(std::f32::consts::FRAC_PI_2 * t))),
            )
        })
        .into_any_element()
}

/// `ContextMenuItem` (ServerChannelsSidebar): `flex w-full items-center rounded-sm px-2.5 py-[8px]
/// text-[13px]`, `text-text-secondary hover:bg-surface-hover hover:text-text-primary`; danger
/// `text-text-muted hover:bg-error/10 hover:text-error`. The label takes the row's colour (it
/// changes on hover).
fn sidebar_row(id: ElementId, item: MenuItem, focus: FocusHandle, dismiss: Handler, window: &mut Window, cx: &mut App) -> AnyElement {
    let theme = cx.theme();
    let focused = focus.is_focused(window) && window.last_input_was_keyboard();
    let (fg, fg_hover, bg_hover) = if item.danger {
        (theme.color_text_muted, theme.color_error, theme.color_error.opacity(0.1))
    } else {
        (theme.color_text_secondary, theme.color_text_primary, theme.color_surface_hover)
    };
    let keep_open = item.keep_open;
    let on_click = item.on_click.clone();
    div()
        .id(id)
        .track_focus(&focus)
        .flex()
        .w_full()
        .items_center()
        .rounded(theme.radius_sm)
        .px_2p5()
        .py(px(8.))
        .text_color(fg)
        .when(focused, |this| this.bg(bg_hover).text_color(fg_hover))
        .map(|this| {
            if item.disabled {
                this.opacity(0.4)
            } else {
                this.cursor_pointer().hover(move |style| style.bg(bg_hover).text_color(fg_hover)).on_click(move |event, window, cx| {
                    if let Some(handler) = &on_click {
                        handler(event, window, cx);
                    }
                    if !keep_open {
                        dismiss(window, cx);
                    }
                })
            }
        })
        .child(Label::new(item.label).size(13.).truncate())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use gpui::{Context, KeyUpEvent, Render, TestAppContext, VisualTestContext};

    use super::*;
    use crate::Slider;

    fn key(text: &'static str) -> Keystroke {
        Keystroke::parse(text).expect("a keystroke")
    }

    #[test]
    fn the_context_menu_key_and_shift_f10_open_a_menu_and_nothing_else_does() {
        assert!(opens_context_menu(&key("menu")));
        assert!(opens_context_menu(&key("shift-f10")));
        for other in ["f10", "ctrl-shift-f10", "alt-shift-f10", "shift-menu", "ctrl-menu", "escape", "enter", "m"] {
            assert!(!opens_context_menu(&key(other)), "{other} opened a menu");
        }
    }

    /// A menu as the stream menu builds one: a row, a slider that takes focus through a handle the
    /// menu owns, a row; ↑ / ↓ moved over all three before the slider sees them (it keeps ← / →).
    struct Menu {
        rows: [FocusHandle; 3],
        value: Rc<Cell<f32>>,
        clicks: Rc<Cell<usize>>,
    }

    impl Render for Menu {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            let nav: Rc<[FocusHandle]> = self.rows.iter().cloned().collect();
            let ends = nav.clone();
            let (value, clicks) = (self.value.clone(), self.clicks.clone());
            div()
                .id("menu")
                .w(px(200.))
                .capture_key_down(move |e, window, cx| {
                    if matches!(e.keystroke.key.as_str(), "up" | "down") && move_menu_focus(&nav, &e.keystroke, window, cx) {
                        cx.stop_propagation();
                    }
                })
                .on_key_down(move |e, window, cx| {
                    if matches!(e.keystroke.key.as_str(), "home" | "end") && move_menu_focus(&ends, &e.keystroke, window, cx) {
                        cx.stop_propagation();
                    }
                })
                .child(div().id("first").track_focus(&self.rows[0]).h(px(20.)))
                .child(
                    div().py(px(5.)).child(
                        Slider::new("slider", self.value.get(), 0., 100.)
                            .focus_handle(self.rows[1].clone())
                            .on_change(move |v, _, _| value.set(*v)),
                    ),
                )
                .child(div().id("last").track_focus(&self.rows[2]).h(px(20.)).on_click(move |_, _, _| clicks.set(clicks.get() + 1)))
        }
    }

    fn focused(rows: &[FocusHandle; 3], cx: &mut VisualTestContext) -> Option<usize> {
        cx.update(|window, _| rows.iter().position(|h| h.is_focused(window)))
    }

    #[gpui::test]
    fn the_arrow_keys_move_over_a_menus_rows_and_its_slider_and_enter_presses_a_row(cx: &mut TestAppContext) {
        cx.update(|cx| crate::Theme::init(cx, decibell_theme::ThemeId::PureBlack));
        let value = Rc::new(Cell::new(50.));
        let clicks = Rc::new(Cell::new(0));
        let mut rows = None;
        let (_menu, cx) = cx.add_window_view(|_, cx| {
            let handles = [(); 3].map(|_| cx.focus_handle());
            rows = Some(handles.clone());
            Menu { rows: handles, value: value.clone(), clicks: clicks.clone() }
        });
        let rows = rows.expect("made");
        cx.run_until_parked();
        // The first row has the focus, as a menu's first row takes it when it opens.
        let first = rows[0].clone();
        cx.update(|window, cx| first.focus(window, cx));
        cx.run_until_parked();
        assert_eq!(focused(&rows, cx), Some(0));
        cx.simulate_keystrokes("down");
        assert_eq!(focused(&rows, cx), Some(1), "↓ onto the slider");
        // On the slider, → moves it; ↑ / ↓ are the menu's, not its.
        cx.simulate_keystrokes("right");
        assert_eq!(value.get(), 51., "→ moves the slider it focused");
        cx.simulate_keystrokes("down");
        assert_eq!(focused(&rows, cx), Some(2), "↓ leaves the slider");
        assert_eq!(value.get(), 51., "↓ didn't move the slider");
        cx.simulate_keystrokes("down");
        assert_eq!(focused(&rows, cx), Some(0), "↓ wraps");
        cx.simulate_keystrokes("up");
        assert_eq!(focused(&rows, cx), Some(2), "↑ wraps");
        cx.simulate_keystrokes("home");
        assert_eq!(focused(&rows, cx), Some(0));
        cx.simulate_keystrokes("end");
        assert_eq!(focused(&rows, cx), Some(2));
        // Enter on a row presses it (GPUI's keyboard click: the key down, then its key up).
        cx.simulate_keystrokes("enter");
        cx.simulate_event(KeyUpEvent { keystroke: key("enter"), code: gpui::KeyCode::Unknown });
        assert_eq!(clicks.get(), 1, "Enter pressed the focused row");
        // On the slider Home / End are its own (its ends), not the menu's.
        cx.simulate_keystrokes("up");
        assert_eq!(focused(&rows, cx), Some(1));
        cx.simulate_keystrokes("end");
        assert_eq!((focused(&rows, cx), value.get()), (Some(1), 100.), "End on the slider is its maximum");
    }
}
