//! Buttons: the renderer's class strings as variants.
//!
//! | Variant | Renderer classes |
//! |---|---|
//! | [`ButtonVariant::Primary`] | `rounded-sm bg-accent px-4 py-2 text-[13px] font-semibold text-on-accent hover:bg-accent-hover disabled:opacity-50` (CLAUDE.md's idiom; no transition) |
//! | [`ButtonVariant::Secondary`] | `rounded-md border border-border bg-transparent font-medium text-text-primary transition-colors hover:bg-surface-hover` (ConfirmModal Cancel) |
//! | [`ButtonVariant::Ghost`] | `rounded-sm font-semibold text-text-secondary hover:bg-surface-hover hover:text-text-primary` (SaveBar Reset) |
//! | [`ButtonVariant::Danger`] | `rounded-md bg-error font-semibold text-on-error transition-colors hover:bg-error/90` (ConfirmModal) |
//! | [`ButtonVariant::DangerSoft`] | `rounded-md border border-error/20 bg-error/10 font-medium text-error transition-colors hover:bg-error/20` |
//! | [`ButtonVariant::DangerOutline`] | `rounded-sm border border-error/40 font-semibold text-error hover:border-error/70 hover:bg-error/10` |
//! | [`ButtonVariant::Soft`] | `rounded-sm bg-accent-soft font-medium text-accent-bright transition-colors hover:bg-accent-mid` |
//! | [`ButtonVariant::Outline`] | `rounded-sm border border-border font-medium text-text-secondary transition-colors hover:border-accent/40 hover:text-text-primary` (Record again, Test mic, Open system shortcut settings) |
//! | [`ButtonVariant::QuietOutline`] | `rounded-sm border border-border font-medium text-text-secondary transition-colors hover:bg-surface-hover hover:text-text-primary` (E2eeSection's `SecondaryButton`) |
//!
//! Sizes: [`ButtonSize::Lg`] `px-5 py-2.5 text-[13px]` (Account's Log Out), [`ButtonSize::Md`]
//! `px-4 py-2 text-[13px]`, [`ButtonSize::Sm`] `px-3 py-1.5 text-[12px]`, [`ButtonSize::Xs`]
//! `px-2 py-0.5 text-[12px]` (Test mic). [`Button::rounded_sm`] takes `rounded-sm` where a
//! variant has `rounded-md` (a device row's Sign out: `DangerSoft` at `Sm`).
//! Every button takes the theme's focus ring on keyboard focus (`focus-visible:shadow-ring`),
//! is activated by Enter / Space while focused, and goes to 50 % with a not-allowed cursor when
//! disabled. [`IconButton`] is the square glyph button (close, dismiss); [`LinkButton`] the text
//! link (a toast's action, "Reset" in a menu).

use gpui::{
    AnyElement, App, ClickEvent, ElementId, Hsla, IntoElement, Pixels, RenderOnce, SharedString,
    Window, div, prelude::*, px,
};

use crate::interaction::{focus_handle, ring};
use crate::{ActiveTheme as _, Icon, IconName, Label, Spinner};

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
    DangerSoft,
    DangerOutline,
    Soft,
    Outline,
    QuietOutline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonSize {
    /// `px-5 py-2.5 text-[13px]`: 39.5 px tall.
    Lg,
    /// `px-4 py-2 text-[13px]`: 35.5 px tall.
    Md,
    /// `px-3 py-1.5 text-[12px]`: 30 px tall.
    Sm,
    /// `px-2 py-0.5 text-[12px]`: 22 px tall.
    Xs,
}

/// The colours of one variant at rest and under the pointer.
struct Look {
    bg: Hsla,
    bg_hover: Hsla,
    text: Hsla,
    text_hover: Hsla,
    border: Option<(Hsla, Hsla)>,
    weight: f32,
    radius: Pixels,
}

impl ButtonVariant {
    fn look(self, cx: &App) -> Look {
        let t = cx.theme();
        let clear = Hsla::transparent_black();
        match self {
            ButtonVariant::Primary => Look {
                bg: t.color_accent,
                bg_hover: t.color_accent_hover,
                text: t.color_on_accent,
                text_hover: t.color_on_accent,
                border: None,
                weight: 600.,
                radius: t.radius_sm,
            },
            ButtonVariant::Secondary => Look {
                bg: clear,
                bg_hover: t.color_surface_hover,
                text: t.color_text_primary,
                text_hover: t.color_text_primary,
                border: Some((t.color_border, t.color_border)),
                weight: 500.,
                radius: t.radius_md,
            },
            ButtonVariant::Ghost => Look {
                bg: clear,
                bg_hover: t.color_surface_hover,
                text: t.color_text_secondary,
                text_hover: t.color_text_primary,
                border: None,
                weight: 600.,
                radius: t.radius_sm,
            },
            ButtonVariant::Danger => Look {
                bg: t.color_error,
                bg_hover: t.color_error.opacity(0.9),
                text: t.color_on_error,
                text_hover: t.color_on_error,
                border: None,
                weight: 600.,
                radius: t.radius_md,
            },
            ButtonVariant::DangerSoft => Look {
                bg: t.color_error.opacity(0.1),
                bg_hover: t.color_error.opacity(0.2),
                text: t.color_error,
                text_hover: t.color_error,
                border: Some((t.color_error.opacity(0.2), t.color_error.opacity(0.2))),
                weight: 500.,
                radius: t.radius_md,
            },
            ButtonVariant::DangerOutline => Look {
                bg: clear,
                bg_hover: t.color_error.opacity(0.1),
                text: t.color_error,
                text_hover: t.color_error,
                border: Some((t.color_error.opacity(0.4), t.color_error.opacity(0.7))),
                weight: 600.,
                radius: t.radius_sm,
            },
            ButtonVariant::Soft => Look {
                bg: t.color_accent_soft,
                bg_hover: t.color_accent_mid,
                text: t.color_accent_bright,
                text_hover: t.color_accent_bright,
                border: None,
                weight: 500.,
                radius: t.radius_sm,
            },
            ButtonVariant::Outline => Look {
                bg: clear,
                bg_hover: clear,
                text: t.color_text_secondary,
                text_hover: t.color_text_primary,
                border: Some((t.color_border, t.color_accent.opacity(0.4))),
                weight: 500.,
                radius: t.radius_sm,
            },
            ButtonVariant::QuietOutline => Look {
                bg: clear,
                bg_hover: t.color_surface_hover,
                text: t.color_text_secondary,
                text_hover: t.color_text_primary,
                border: Some((t.color_border, t.color_border)),
                weight: 500.,
                radius: t.radius_sm,
            },
        }
    }
}

/// A text button.
///
/// ```ignore
/// Button::new("save", "Save changes").on_click(|_, window, cx| save(window, cx))
/// Button::new("cancel", "Cancel").variant(ButtonVariant::Secondary).on_click(…)
/// Button::new("leave", "Leave Server").variant(ButtonVariant::Danger).full_width()
/// ```
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    variant: ButtonVariant,
    size: ButtonSize,
    icon: Option<IconName>,
    disabled: bool,
    loading: bool,
    full_width: bool,
    weight: Option<f32>,
    rounded_sm: bool,
    probe: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl Button {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            variant: ButtonVariant::Primary,
            size: ButtonSize::Md,
            icon: None,
            disabled: false,
            loading: false,
            full_width: false,
            weight: None,
            rounded_sm: false,
            probe: None,
            on_click: None,
        }
    }

    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    /// A leading glyph (`gap-1.5`), 14 px.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// A spinner before the label, and the button disabled (the label is the caller's: "Saving…").
    pub fn loading(mut self, loading: bool) -> Self {
        self.loading = loading;
        self
    }

    /// `w-full`, the label centred.
    pub fn full_width(mut self) -> Self {
        self.full_width = true;
        self
    }

    /// Overrides the variant's font weight (a few dialogs set `font-medium` on a primary).
    pub fn weight(mut self, weight: f32) -> Self {
        self.weight = Some(weight);
        self
    }

    /// `rounded-sm` in place of the variant's radius (a row's small `DangerSoft`: DevicesTab's
    /// Sign out).
    pub fn rounded_sm(mut self) -> Self {
        self.rounded_sm = true;
        self
    }

    /// Where the button is, for the self-tests (`decibell_harness::probes`; nothing unless
    /// `DECIBELL_TEST_PROBES=1`).
    pub fn probe(mut self, key: impl Into<SharedString>) -> Self {
        self.probe = Some(key.into());
        self
    }

    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let look = self.variant.look(cx);
        let disabled = self.disabled || self.loading;
        let focus = focus_handle(window, cx, (self.id.clone(), "focus"), !disabled);
        let (text_size, line_height) = match self.size {
            ButtonSize::Lg | ButtonSize::Md => (13., 19.5),
            ButtonSize::Sm | ButtonSize::Xs => (12., 18.),
        };
        let radius = if self.rounded_sm { cx.theme().radius_sm } else { look.radius };
        let icon_group = !disabled && self.icon.is_some() && !self.loading && look.text != look.text_hover;
        let ring = ring(cx);

        let census = decibell_harness::probes::control(|| format!("button “{}”", self.label));
        div()
            .id(self.id)
            .relative()
            .children(census)
            .track_focus(&focus)
            .when(icon_group, |this| this.group(SharedString::new_static("btn")))
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .gap_1p5()
            .map(|this| match self.size {
                ButtonSize::Lg => this.px_5().py_2p5(),
                ButtonSize::Md => this.px_4().py_2(),
                ButtonSize::Sm => this.px_3().py_1p5(),
                ButtonSize::Xs => this.px_2().py_0p5(),
            })
            .when(self.full_width, |this| this.w_full())
            .rounded(radius)
            .when_some(self.probe.and_then(decibell_harness::probes::probe), |this, probe| this.relative().child(probe))
            .bg(look.bg)
            .text_color(look.text)
            .when_some(look.border, |this, (rest, _)| {
                this.border_1().border_color(rest)
            })
            .focus_visible(move |style| style.shadow(ring))
            .map(|this| {
                if disabled {
                    this.opacity(0.5).cursor_not_allowed()
                } else {
                    let bg_hover = look.bg_hover;
                    let text_hover = look.text_hover;
                    let border = look.border;
                    this.cursor_pointer()
                        .hover(move |style| {
                            let style = style.bg(bg_hover).text_color(text_hover);
                            match border {
                                Some((_, hovered)) => style.border_color(hovered),
                                None => style,
                            }
                        })
                        .when_some(self.on_click, |this, handler| this.on_click(handler))
                }
            })
            .when(self.loading, |this| this.child(Spinner::new().size(px(14.)).color(look.text)))
            .when_some(self.icon.filter(|_| !self.loading), |this, icon| {
                this.child(
                    Icon::new(icon)
                        .size(px(14.))
                        .color(look.text)
                        .when(icon_group, |icon| icon.group_hover(SharedString::new_static("btn"), look.text_hover)),
                )
            })
            .child(
                Label::new(self.label)
                    .size(text_size)
                    .line_height(line_height)
                    .weight(self.weight.unwrap_or(look.weight)),
            )
    }
}

/// A square glyph button: `flex h-7 w-7 items-center justify-center rounded-sm text-text-muted
/// transition-colors hover:bg-surface-hover hover:text-text-secondary` (the settings close button,
/// 14 px glyph) or `h-6 w-6` with a 12 px glyph (a toast's dismiss).
///
/// ```ignore
/// IconButton::new("close", IconName::Close).on_click(|_, window, cx| close(window, cx))
/// ```
#[derive(IntoElement)]
pub struct IconButton {
    id: ElementId,
    icon: IconName,
    box_size: Pixels,
    icon_size: Pixels,
    color: Option<(Hsla, Hsla)>,
    hover_bg: Option<Hsla>,
    disabled: bool,
    on_click: Option<ClickHandler>,
}

impl IconButton {
    /// 28 px with a 14 px glyph.
    pub fn new(id: impl Into<ElementId>, icon: IconName) -> Self {
        Self {
            id: id.into(),
            icon,
            box_size: px(28.),
            icon_size: px(14.),
            color: None,
            hover_bg: None,
            disabled: false,
            on_click: None,
        }
    }

    /// `h-6 w-6` with a 12 px glyph.
    pub fn small(mut self) -> Self {
        self.box_size = px(24.);
        self.icon_size = px(12.);
        self
    }

    /// The glyph's colour at rest and under the pointer (default `text-muted` → `text-secondary`).
    pub fn color(mut self, rest: Hsla, hovered: Hsla) -> Self {
        self.color = Some((rest, hovered));
        self
    }

    /// The background under the pointer (default `surface-hover`).
    pub fn hover_bg(mut self, color: Hsla) -> Self {
        self.hover_bg = Some(color);
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for IconButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let (rest, hovered) = self
            .color
            .unwrap_or((theme.color_text_muted, theme.color_text_secondary));
        let hover_bg = self.hover_bg.unwrap_or(theme.color_surface_hover);
        let radius = theme.radius_sm;
        let focus = focus_handle(window, cx, (self.id.clone(), "focus"), !self.disabled);
        let ring = ring(cx);

        let census = decibell_harness::probes::control(|| format!("icon button {:?} ({})", self.icon, self.id));
        div()
            .id(self.id)
            .relative()
            .children(census)
            .track_focus(&focus)
            .when(!self.disabled, |this| this.group(SharedString::new_static("icon-btn")))
            .flex()
            .flex_none()
            .size(self.box_size)
            .items_center()
            .justify_center()
            .rounded(radius)
            .focus_visible(move |style| style.shadow(ring))
            .map(|this| {
                if self.disabled {
                    this.opacity(0.5).cursor_not_allowed()
                } else {
                    this.cursor_pointer()
                        .hover(move |style| style.bg(hover_bg))
                        .when_some(self.on_click, |this, handler| this.on_click(handler))
                }
            })
            .child(
                Icon::new(self.icon)
                    .size(self.icon_size)
                    .color(rest)
                    .when(!self.disabled, |icon| icon.group_hover(SharedString::new_static("icon-btn"), hovered)),
            )
    }
}

/// A text link: `text-[12px] font-semibold text-accent-bright underline-offset-2 hover:underline`
/// (a toast's action), or with [`LinkButton::recolor`] the menu idiom `text-[11px] font-medium
/// text-accent-bright transition-colors hover:text-accent`.
///
/// ```ignore
/// LinkButton::new("undo", "Undo").on_click(…)
/// LinkButton::new("reset", "Reset").size(11.).weight(500.).recolor().on_click(…)
/// ```
#[derive(IntoElement)]
pub struct LinkButton {
    id: ElementId,
    label: SharedString,
    size: f32,
    weight: f32,
    recolor: bool,
    on_click: Option<ClickHandler>,
    probe: Option<SharedString>,
}

impl LinkButton {
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            size: 12.,
            weight: 600.,
            recolor: false,
            on_click: None,
            probe: None,
        }
    }

    /// Where the link is and whether it holds the keyboard focus, for the self-tests
    /// (`decibell_harness::probes`: the bounds under `key`, the text `key:focus` "yes" / "no";
    /// nothing unless `DECIBELL_TEST_PROBES=1`).
    pub fn probe(mut self, key: impl Into<SharedString>) -> Self {
        self.probe = Some(key.into());
        self
    }

    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    pub fn weight(mut self, weight: f32) -> Self {
        self.weight = weight;
        self
    }

    /// Hover turns it `text-accent` instead of underlining it.
    pub fn recolor(mut self) -> Self {
        self.recolor = true;
        self
    }

    pub fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for LinkButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (rest, hovered_color, radius) = {
            let theme = cx.theme();
            (theme.color_accent_bright, theme.color_accent, theme.radius_sm)
        };
        let focus = focus_handle(window, cx, (self.id.clone(), "focus"), true);
        let ring = ring(cx);
        let recolor = self.recolor;
        if let Some(key) = self.probe.as_ref().filter(|_| decibell_harness::probes::enabled()) {
            let focused = focus.is_focused(window);
            decibell_harness::probes::text(format!("{key}:focus"), &SharedString::new_static(if focused { "yes" } else { "no" }));
        }

        let census = decibell_harness::probes::control(|| format!("link “{}”", self.label));
        div()
            .id(self.id)
            .relative()
            .children(census)
            .track_focus(&focus)
            .when_some(self.probe.and_then(decibell_harness::probes::probe), |this, probe| this.relative().child(probe))
            .flex_none()
            .cursor_pointer()
            .rounded(radius)
            .text_color(rest)
            .focus_visible(move |style| style.shadow(ring))
            // `hover:underline` (GPUI draws it at the font's underline position; the renderer's
            // `underline-offset-2` puts it 2 px under the baseline).
            .hover(move |style| {
                if recolor {
                    style.text_color(hovered_color)
                } else {
                    style.underline().text_decoration_color(rest)
                }
            })
            .when_some(self.on_click, |this, handler| this.on_click(handler))
            .child(
                Label::new(self.label)
                    .size(self.size)
                    .line_height(self.size * 1.5)
                    .weight(self.weight),
            )
    }
}

/// Lays out buttons the way dialogs do: `mt-5 flex flex-wrap justify-end gap-2`.
pub fn button_row(buttons: impl IntoIterator<Item = AnyElement>) -> impl IntoElement {
    div().flex().flex_wrap().justify_end().gap_2().children(buttons)
}
