//! Form fields: the label / help / error frame around a control ([`Field`]) and the text field's
//! shell ([`TextField`]).

use decibell_text::input::{InputState, InputStyle, TextArea, TextInput};
use decibell_text::{Engine, FontSpec, LineHeight, TextStyle};
use gpui::{
    AnyElement, App, ElementId, Entity, FocusHandle, Focusable as _, IntoElement, ParentElement, RenderOnce, SharedString,
    Window, div, prelude::*, px,
};

use crate::structure::SectionLabel;
use crate::{ActiveTheme as _, FontRole, Icon, IconName, Label, ScrollAlign, ScrollArea, ScrollHandle};

/// A setting with its label (channel settings' `Field`): the uppercase [`SectionLabel`] over the
/// control (`mb-2.5 flex h-3 items-center justify-between`, an optional element at its right),
/// then a hint (`mt-2 text-[12px] leading-[1.55] text-text-muted`) or an error in `text-error`.
/// [`Field::plain`] is the dialogs' label instead (`mb-1.5 text-[12px] font-medium
/// text-text-secondary`, InviteModal).
///
/// ```ignore
/// Field::new("Slowmode").hint("Members wait this long between messages.").child(select)
/// ```
#[derive(IntoElement)]
pub struct Field {
    label: SharedString,
    plain: bool,
    aside: Option<AnyElement>,
    hint: Option<SharedString>,
    error: Option<SharedString>,
    children: Vec<AnyElement>,
}

impl Field {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            plain: false,
            aside: None,
            hint: None,
            error: None,
            children: Vec::new(),
        }
    }

    /// The dialog form label.
    pub fn plain(label: impl Into<SharedString>) -> Self {
        Self {
            plain: true,
            ..Self::new(label)
        }
    }

    pub fn aside(mut self, aside: impl IntoElement) -> Self {
        self.aside = Some(aside.into_any_element());
        self
    }

    pub fn hint(mut self, hint: impl Into<SharedString>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Shown in place of the hint.
    pub fn error(mut self, error: Option<SharedString>) -> Self {
        self.error = error;
        self
    }
}

impl ParentElement for Field {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.children.extend(elements)
    }
}

impl RenderOnce for Field {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.theme();
        let header = if self.plain {
            div()
                .mb_1p5()
                .child(Label::new(self.label).size(12.).weight(500.).color(theme.color_text_secondary))
        } else {
            div()
                .mb_2p5()
                .flex()
                .h_3()
                .items_center()
                .justify_between()
                .gap_3()
                .child(SectionLabel::new(self.label))
                .children(self.aside)
        };
        let note = match (self.error, self.hint) {
            (Some(error), _) => Some((error, theme.color_error)),
            (None, Some(hint)) => Some((hint, theme.color_text_muted)),
            (None, None) => None,
        };
        div()
            .flex()
            .flex_col()
            .child(header)
            .children(self.children)
            .when_some(note, |this, (text, color)| {
                this.child(div().mt_2().child(Label::new(text).size(12.).line_height(12. * 1.55).color(color)))
            })
    }
}

/// The text field: the renderer's `FIELD` (channel settings) / SearchField box: `h-10 w-full
/// rounded-md border border-border bg-bg-lighter px-3 text-[13px] text-text-primary
/// transition-all placeholder:text-text-muted hover:border-accent/40 focus:border-accent
/// focus:shadow-ring disabled:opacity-60`, an error state (`border-error`), an optional leading
/// icon (SearchField's 15 px magnifier, `pl-9`).
///
/// The text lives in an [`InputState`] the view owns (`decibell_text::input`): the view makes
/// it once, reads `value()` and subscribes to its `InputEvent`s (`Change`, `Submit` on Enter,
/// `Escape`), and passes it to [`TextField::editor`] every render. A multi-line state grows the
/// box with its text up to [`TextField::max_height`], then scrolls.
///
/// ```ignore
/// // in the view's constructor
/// let name = cx.new(|cx| InputState::single_line(window, cx).placeholder("My server").max_bytes(64));
/// cx.subscribe(&name, |this, _, event: &InputEvent, cx| if *event == InputEvent::Submit { this.save(cx) }).detach();
/// // in render
/// TextField::new("server-name").editor(&self.name).error(self.name_error.is_some())
/// ```
///
/// Without an editor it shows `value` (or the placeholder) as static text.
///
/// [`TextField::variant`] gives the other two boxes the renderer draws ([`TextFieldVariant`]).
#[derive(IntoElement)]
pub struct TextField {
    id: ElementId,
    variant: TextFieldVariant,
    value: SharedString,
    placeholder: SharedString,
    focus: Option<FocusHandle>,
    error: bool,
    disabled: bool,
    leading_icon: Option<IconName>,
    input: Option<AnyElement>,
    editor: Option<Entity<InputState>>,
    max_height: f32,
    trailing: Option<AnyElement>,
}

/// The boxes the renderer draws around an `<input>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TextFieldVariant {
    /// Channel settings' `FIELD` / SearchField (the default): `h-10 w-full rounded-md border
    /// border-border bg-bg-lighter px-3 text-[13px] transition-all hover:border-accent/40
    /// focus:border-accent focus:shadow-ring disabled:opacity-60`.
    #[default]
    Field,
    /// The form dialogs' inputs (rename, change password, the passphrase): `w-full rounded-sm
    /// border border-border bg-bg-dark px-3 py-2 text-[13px] text-text-primary outline-none
    /// transition-colors placeholder:text-text-muted focus:border-accent` (37.5 px: the input
    /// inherits the body's line-height, 1.5).
    Dialog,
    /// Settings → Network's custom speed: `w-28 rounded-sm border border-border bg-bg-mid
    /// px-2.5 py-1.5 text-[12px] text-text-primary outline-none transition-colors
    /// focus:border-accent` (32 px), its placeholder Tailwind's default (the text colour at 50 %).
    Compact,
}

impl TextField {
    pub fn new(id: impl Into<ElementId>) -> Self {
        Self {
            id: id.into(),
            variant: TextFieldVariant::Field,
            value: SharedString::default(),
            placeholder: SharedString::default(),
            focus: None,
            error: false,
            disabled: false,
            leading_icon: None,
            input: None,
            editor: None,
            max_height: 160.,
            trailing: None,
        }
    }

    /// An element after the text, inside the box (a number input's spin button), which takes its
    /// width from the text's.
    pub fn trailing(mut self, trailing: impl IntoElement) -> Self {
        self.trailing = Some(trailing.into_any_element());
        self
    }

    pub fn variant(mut self, variant: TextFieldVariant) -> Self {
        self.variant = variant;
        self
    }

    pub fn value(mut self, value: impl Into<SharedString>) -> Self {
        self.value = value.into();
        self
    }

    pub fn placeholder(mut self, placeholder: impl Into<SharedString>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    /// The editor's focus handle: the shell shows the focus look while it is focused.
    pub fn focus(mut self, focus: &FocusHandle) -> Self {
        self.focus = Some(focus.clone());
        self
    }

    pub fn error(mut self, error: bool) -> Self {
        self.error = error;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn leading_icon(mut self, icon: IconName) -> Self {
        self.leading_icon = Some(icon);
        self
    }

    /// An element of your own drawn in place of the static value.
    pub fn input(mut self, input: impl IntoElement) -> Self {
        self.input = Some(input.into_any_element());
        self
    }

    /// The field's text and editing state: this makes it a working field. Its placeholder,
    /// limits and Enter policy are the state's; `disabled` here disables it too.
    pub fn editor(mut self, editor: &Entity<InputState>) -> Self {
        self.editor = Some(editor.clone());
        self
    }

    /// How high a multi-line editor's text may grow before it scrolls, px (default 160, the
    /// composer's).
    pub fn max_height(mut self, max_height: f32) -> Self {
        self.max_height = max_height;
        self
    }

    /// The style a field's text is drawn in: the theme's `font` at `size` px with a line
    /// height factor, `text-text-primary`, placeholder `text-text-muted`, Chromium's default
    /// selection colours (the renderer has no `::selection` rule) and a caret in the text
    /// colour (`caret-color: auto`). For editors drawn outside a `TextField` (the composer).
    pub fn input_style(font: FontRole, size: f32, leading: f32, cx: &mut App) -> InputStyle {
        let engine = Engine::global(cx);
        let theme = cx.theme();
        let face = engine.face(&FontSpec {
            family: theme.font(font),
            weight: 400,
            italic: false,
        });
        let mut text = TextStyle::new(face, size, theme.color_text_primary);
        text.line_height = LineHeight::Factor(leading);
        // The body's letter-spacing is inherited as px of the 16 px root size (see `Label`).
        text.letter_spacing = theme.palette.t_ls_body * 16.;
        let (selection_background, selection_color) = theme.selection_colors();
        InputStyle {
            placeholder_color: theme.color_text_muted,
            selection_background,
            selection_color,
            ..InputStyle::new(text)
        }
    }
}

impl RenderOnce for TextField {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let variant = self.variant;
        let mut focus = self.focus;
        let mut multiline = false;
        // Follow the theme's body text scale and leading so form inputs match surrounding UI text.
        let (text_size, leading) = {
            let theme = cx.theme();
            match variant {
                TextFieldVariant::Field | TextFieldVariant::Dialog => (theme.scaled.text_body, theme.palette.t_lh_body),
                TextFieldVariant::Compact => ((13. * theme.scaled.ui_text_scale).clamp(11., 15.), theme.palette.t_lh_body),
            }
        };
        let placeholder_color = match variant {
            TextFieldVariant::Compact => cx.theme().color_text_primary.opacity(0.5),
            _ => cx.theme().color_text_muted,
        };
        let editor = self.editor.map(|editor| {
            let style = InputStyle {
                placeholder_color,
                ..Self::input_style(FontRole::Sans, text_size, leading, cx)
            };
            let disabled = self.disabled;
            editor.update(cx, |state, cx| state.set_disabled(disabled, cx));
            let state = editor.read(cx);
            focus = Some(state.focus_handle(cx));
            multiline = state.rules().multiline;
            let hooked = state.has_reveal_hook();
            if !multiline {
                return TextInput::new(&editor, style).into_any_element();
            }
            // A text area grows to `max_height`, then scrolls with the caret kept in view.
            let scroll = window
                .use_keyed_state((self.id.clone(), "scroll"), cx, |_, _| ScrollHandle::new())
                .read(cx)
                .clone();
            if !hooked {
                let scroll = scroll.clone();
                editor.update(cx, |state, _| {
                    state.on_reveal_caret(move |caret, _| {
                        let (top, bottom) = (caret.top(), caret.bottom());
                        let (from, to) = (scroll.offset(), scroll.offset() + scroll.viewport_height());
                        if top < from || bottom > to {
                            scroll.scroll_into_view(top, caret.size.height, ScrollAlign::Nearest);
                        }
                    })
                });
            }
            ScrollArea::new((self.id.clone(), "area"))
                .track_scroll(&scroll)
                .without_keys()
                .w_full()
                .max_h(px(self.max_height))
                .child(TextArea::new(&editor, style))
                .into_any_element()
        });
        let focused = focus.as_ref().is_some_and(|focus| focus.is_focused(window));
        let theme = cx.theme();
        let field = variant == TextFieldVariant::Field;
        let border = if self.error {
            theme.color_error
        } else if focused {
            theme.color_accent
        } else {
            theme.color_border
        };
        let hover_border = theme.color_accent.opacity(0.4);
        let line_height = (text_size * leading * 64.).round() / 64.;
        let content = match editor.or(self.input) {
            Some(input) => input,
            None if self.value.is_empty() => Label::new(self.placeholder)
                .size(text_size)
                .line_height(line_height)
                .color(placeholder_color)
                .truncate()
                .into_any_element(),
            None => Label::new(self.value)
                .size(text_size)
                .line_height(line_height)
                .color(theme.color_text_primary)
                .truncate()
                .into_any_element(),
        };
        let (radius, bg) = match variant {
            TextFieldVariant::Field => (theme.radius_md, theme.color_bg_lighter),
            TextFieldVariant::Dialog => (theme.radius_sm, theme.color_bg_dark),
            TextFieldVariant::Compact => (theme.radius_sm, theme.color_bg_mid),
        };
        let census = decibell_harness::probes::control(|| format!("field ({})", self.id));
        div()
            .id(self.id)
            .when_some(focus.as_ref(), |this, focus| this.track_focus(focus))
            .relative()
            .children(census)
            .flex()
            .map(|this| match variant {
                // A text area: at least the field's 40 px, `py-2.5` around its lines.
                TextFieldVariant::Field if multiline => this.min_h_10().py_2p5().w_full(),
                TextFieldVariant::Field => this.h_10().w_full(),
                TextFieldVariant::Dialog => this.py_2().w_full(),
                TextFieldVariant::Compact => this.py_1p5().w(px(112.)).flex_none(),
            })
            .min_w_0()
            .items_center()
            .rounded(radius)
            .border_1()
            .border_color(border)
            .bg(bg)
            .map(|this| match variant {
                TextFieldVariant::Field if self.leading_icon.is_some() => this.pl_9().pr_8(),
                TextFieldVariant::Compact => this.px_2p5(),
                _ => this.px_3(),
            })
            .when(field && focused && !self.error, |this| this.shadow(theme.shadow_ring.clone()))
            // The boxes without `disabled:` classes keep their look (a busy dialog's fields).
            .when(self.disabled && field, |this| this.opacity(0.6).cursor_not_allowed())
            .when(!self.disabled, |this| this.cursor_text())
            .when(field && !self.error && !focused && !self.disabled, move |this| {
                this.hover(move |style| style.border_color(hover_border))
            })
            .when_some(self.leading_icon, |this, icon| {
                this.child(
                    div()
                        .absolute()
                        .left_3()
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .child(Icon::new(icon).size(px(15.)).color(theme.color_text_muted)),
                )
            })
            .child(div().flex_1().min_w_0().child(content))
            .children(self.trailing)
    }
}
