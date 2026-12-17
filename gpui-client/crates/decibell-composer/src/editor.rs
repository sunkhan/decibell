//! The inline editor (`InlineEditor` in MessageBubble.tsx): what the message list shows in place of
//! a message's body while it is edited (the list's `editor` slot).
//!
//! A plain text area over the raw wire string (no emoji atoms, no shortcode expansion, no
//! preview), `rounded-md border bg-bg-lighter px-3 py-2 text-body leading-body`, focused with the
//! caret at the end, and the hint under it: "escape to **cancel** • enter to **save**" (or
//! **delete** when the field is empty). Enter saves the trimmed text — or triggers the delete
//! action when empty — Shift+Enter breaks the line, Escape cancels. The list asks for the editor's height before it lays the row out
//! ([`InlineEditorSlot::height`]): it is computed from the text exactly as the field lays it out
//! (one paragraph per hard line, an empty line as a space), so the row never jumps; when an edit
//! changes the number of lines the list is asked to measure again (`invalidate_slots`).
//!
//! A save the client can't send (central's link down, encryption locked, a pinned peer's keys
//! missing; a channel's link or key) keeps the editor open with the text, and the reason shows
//! under the field in the error colour, as a send in the same state keeps its text and says why
//! (audit 2, A-9). Typing again clears it; Enter tries again.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use decibell_chat::{CancelEdit, EditorSlot, SubmitEdit};
use decibell_model::chat::Message;
use decibell_text::input::{Enter, InputEvent, InputState, InputStyle, TextArea};
use decibell_text::{Engine, FontSpec, Layout, LineHeight, ParagraphBuilder, TextStyle, Wrapping};
use decibell_ui::{ActiveTheme as _, FontRole, Label};
use gpui::Focusable as _;
use gpui::{AnyElement, App, AppContext as _, Context, Entity, IntoElement, KeyDownEvent, Render, SharedString, Subscription, Task, Window, div, prelude::*, px};

use crate::ink::Ink;

/// `border` (2) + `py-2` (16).
const FIELD_CHROME: f32 = 2. + 16.;
/// `px-3` + the border: the text's width is the column's less this.
const FIELD_INSET_X: f32 = 2. * 12. + 2.;
/// The hint's `mt-1`.
const HINT_GAP: f32 = 4.;

/// The editor's text style: the message body's (`text-body leading-body`, the body face and
/// tracking), built from the theme and the engine without `&mut App` (the list measures with `&App`).
fn body_style(engine: &Engine, cx: &App) -> TextStyle {
    let theme = cx.theme();
    let face = engine.face(&FontSpec { family: theme.font(FontRole::Sans), weight: 400, italic: false });
    let mut style = TextStyle::new(face, decibell_chat::style::chat_body_size(theme), theme.color_text_primary);
    style.line_height = LineHeight::Factor(theme.palette.t_lh_body);
    // The body's letter-spacing, px of the 16 px root size (as `Label` and the rows take it).
    style.letter_spacing = theme.palette.t_ls_body * 16.;
    style
}

/// The hint line's style: `text-meta` in the body face, line-height 1.5 (inherited).
fn hint_height(cx: &App) -> f32 {
    decibell_chat::style::layout_unit(cx.theme().scaled.text_meta * 1.5)
}

/// The text's height at `width` as the field lays it out: a paragraph per hard line (an empty one
/// as a space), wrapped `pre-wrap`; whole device pixels.
pub fn text_height(text: &str, style: &TextStyle, width: f32, scale: f32, engine: &Engine) -> f32 {
    text_height_styled(text, style, &[], width, scale, engine)
}

fn text_height_styled(
    text: &str,
    style: &TextStyle,
    colors: &[(std::ops::Range<usize>, TextStyle)],
    width: f32,
    scale: f32,
    engine: &Engine,
) -> f32 {
    let mut height = 0.;
    let mut start = 0usize;
    for line in text.split('\n') {
        let end = start + line.len();
        let mut builder = ParagraphBuilder::new(engine, style, Wrapping::PRE_WRAP, scale);
        if line.is_empty() {
            builder.text(" ", style, 0);
        } else {
            let first = colors.partition_point(|(r, _)| r.end <= start);
            let line_colors = &colors[first..];
            let line_colors = &line_colors[..line_colors.partition_point(|(r, _)| r.start < end)];
            let mut at = 0usize;
            for (range, color) in line_colors {
                let from = range.start.max(start) - start;
                let to = range.end.min(end) - start;
                let (from, to) = (from.clamp(at, line.len()), to.clamp(at, line.len()));
                if from >= to {
                    continue;
                }
                if at < from {
                    builder.text(&line[at..from], style, 0);
                }
                builder.text(&line[from..to], color, 0);
                at = to;
            }
            if at < line.len() {
                builder.text(&line[at..], style, 0);
            }
        }
        let layout = Layout::new(Rc::new(builder.build()), width, engine);
        height += layout.height();
        start = end + 1;
    }
    (height * scale).ceil() / scale
}

/// The editor's whole height (field, gap, hint, and the reason a save failed, when one did) for
/// `text` at the content column's `width`.
pub fn editor_height(text: &str, error: Option<&str>, width: f32, scale: f32, engine: &Engine, cx: &App) -> f32 {
    let style = body_style(engine, cx);
    let colors = (crate::chrome::markdown_colorizer_with(engine, cx))(text);
    let error = error.map_or(0., |e| HINT_GAP + error_height(e, width, scale, engine, cx));
    FIELD_CHROME + text_height_styled(text, &style, &colors, (width - FIELD_INSET_X).max(1.), scale, engine) + HINT_GAP + hint_height(cx) + error
}

/// The failed save's line under the hint: `text-meta`, line-height 1.5, wrapped to the column.
fn error_style(engine: &Engine, cx: &App) -> TextStyle {
    let theme = cx.theme();
    let face = engine.face(&FontSpec { family: theme.font(FontRole::Sans), weight: 400, italic: false });
    let mut style = TextStyle::new(face, theme.scaled.text_meta, theme.color_error);
    style.line_height = LineHeight::Factor(1.5);
    style
}

fn error_height(error: &str, width: f32, scale: f32, engine: &Engine, cx: &App) -> f32 {
    text_height(error, &error_style(engine, cx), width.max(1.), scale, engine)
}

type Current = Rc<RefCell<Option<(i64, Entity<InlineEditor>)>>>;

/// The registered slot (the self-tests read the editor on screen through it).
pub struct EditorRegistry(pub Rc<InlineEditorSlot>);

impl gpui::Global for EditorRegistry {}

/// The inline editor on screen, if a message is being edited.
pub fn current_editor(cx: &App) -> Option<Entity<InlineEditor>> {
    cx.try_global::<EditorRegistry>().and_then(|registry| registry.0.current())
}

/// The list's `editor` slot: one [`InlineEditor`] for the message being edited.
#[derive(Default)]
pub struct InlineEditorSlot {
    engine: Option<Rc<Engine>>,
    current: Current,
}

impl InlineEditorSlot {
    pub fn new(engine: Rc<Engine>) -> Self {
        Self { engine: Some(engine), current: Rc::default() }
    }

    /// The editor on screen, if a message is being edited.
    pub fn current(&self) -> Option<Entity<InlineEditor>> {
        self.current.borrow().as_ref().map(|(_, editor)| editor.clone())
    }
}

impl EditorSlot for InlineEditorSlot {
    fn height(&self, message: &Message, width: f32, scale: f32, cx: &App) -> f32 {
        let Some(engine) = &self.engine else { return 0. };
        let current = self.current.borrow();
        let (text, error) = match current.as_ref() {
            Some((id, editor)) if *id == message.id => {
                let editor = editor.read(cx);
                (editor.input.read(cx).value().to_string(), editor.error.clone())
            }
            _ => (message.content.to_string(), None),
        };
        editor_height(&text, error.as_deref(), width, scale, engine, cx)
    }

    fn element(&self, message: &Arc<Message>, width: f32, submit: SubmitEdit, cancel: CancelEdit, window: &mut Window, cx: &mut App) -> AnyElement {
        let existing = self.current.borrow().as_ref().filter(|(id, _)| *id == message.id).map(|(_, editor)| editor.clone());
        let editor = match existing {
            Some(editor) => editor,
            None => {
                let current = self.current.clone();
                let editor = cx.new(|cx| InlineEditor::new(message, current, window, cx));
                *self.current.borrow_mut() = Some((message.id, editor.clone()));
                editor
            }
        };
        editor.update(cx, |editor, _| {
            editor.submit = Some(submit);
            editor.cancel = Some(cancel);
            editor.width.set(width);
        });
        editor.into_any_element()
    }
}

/// The edit box of one message.
pub struct InlineEditor {
    pub message_id: i64,
    input: Entity<InputState>,
    submit: Option<SubmitEdit>,
    cancel: Option<CancelEdit>,
    current: Current,
    /// The column width it was last laid out at, and the height the list was last told.
    width: Cell<f32>,
    told: Cell<f32>,
    /// A save is on its way (Enter does nothing meanwhile).
    saving: Option<Task<()>>,
    /// Why the last save couldn't go out (shown under the field until the text changes).
    error: Option<SharedString>,
    /// Whether the trimmed input is currently empty (switches the hint from "save" to "delete").
    empty: bool,
    colorizer_stamp: (usize, u32, u32),
    _subscriptions: Vec<Subscription>,
}

impl InlineEditor {
    fn new(message: &Message, current: Current, window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Enter saves, Shift+Enter breaks the line (no fence rule here).
        let input = cx.new(|cx| InputState::multi_line(window, cx).with_value(&message.content).enter(Enter::Custom(|_, shift| !shift)));
        let colorizer = crate::chrome::markdown_colorizer(cx);
        let colorizer_stamp = {
            let theme = cx.theme();
            (theme.id.index(), decibell_chat::style::chat_body_size(theme).to_bits(), theme.palette.t_lh_body.to_bits())
        };
        input.update(cx, |state, cx| state.set_colorizer(Some(colorizer), cx));
        let focus = input.clone();
        window.defer(cx, move |window, cx| focus.update(cx, |input, cx| input.focus(window, cx)));
        let subscriptions = vec![cx.subscribe_in(&input, window, |this, input, event: &InputEvent, window, cx| match event {
            InputEvent::Submit => {
                let trimmed = input.read(cx).value().trim().to_string();
                this.finish(Some(trimmed), window, cx);
            }
            InputEvent::Escape => this.finish(None, window, cx),
            InputEvent::Change => {
                let empty = input.read(cx).value().trim().is_empty();
                let mut dirty = this.error.take().is_some();
                if this.empty != empty {
                    this.empty = empty;
                    dirty = true;
                }
                if dirty {
                    cx.notify();
                }
                this.text_changed(window, cx)
            }
            InputEvent::Selection | InputEvent::Focus | InputEvent::Blur => cx.notify(),
            _ => {}
        })];
        Self {
            message_id: message.id,
            input,
            submit: None,
            cancel: None,
            current,
            width: Cell::new(0.),
            told: Cell::new(0.),
            saving: None,
            error: None,
            empty: message.content.trim().is_empty(),
            colorizer_stamp,
            _subscriptions: subscriptions,
        }
    }

    pub fn input(&self) -> &Entity<InputState> {
        &self.input
    }

    /// Why the last save couldn't go out, while it shows.
    pub fn error(&self) -> Option<&SharedString> {
        self.error.as_ref()
    }

    /// A save is on its way.
    pub fn saving(&self) -> bool {
        self.saving.is_some()
    }

    /// A different number of lines: the list measures the row again.
    fn text_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let width = self.width.get();
        if width <= 0. {
            return;
        }
        let stamp = {
            let theme = cx.theme();
            (theme.id.index(), decibell_chat::style::chat_body_size(theme).to_bits(), theme.palette.t_lh_body.to_bits())
        };
        if self.colorizer_stamp != stamp {
            self.colorizer_stamp = stamp;
            let colorizer = crate::chrome::markdown_colorizer(cx);
            self.input.update(cx, |input, cx| input.set_colorizer(Some(colorizer), cx));
        }
        let engine = Engine::global(cx);
        let height = editor_height(self.input.read(cx).value(), self.error.as_deref(), width, window.scale_factor(), &engine, cx);
        if (height - self.told.get()).abs() > 0.01 {
            self.told.set(height);
            decibell_chat::invalidate_slots(cx);
        }
    }

    /// Save (`Some(text)`) or cancel; the focus goes back to the composer. A save stays open
    /// until it went out, and stays open with the reason when it can't go (A-9).
    pub fn finish(&mut self, text: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = text else {
            self.saving = None;
            self.current.borrow_mut().take();
            if let Some(cancel) = self.cancel.clone() {
                cancel(window, cx);
            }
            crate::composer::focus_active_composer(window, cx);
            return;
        };
        if self.saving.is_some() {
            return;
        }
        let sent = self.submit.clone().and_then(|submit| submit(text, window, cx));
        let Some(sent) = sent else {
            // Nothing to send: closed.
            self.current.borrow_mut().take();
            crate::composer::focus_active_composer(window, cx);
            return;
        };
        self.saving = Some(cx.spawn_in(window, async move |this, cx| {
            let result = sent.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = None;
                match result {
                    Ok(()) => {
                        this.current.borrow_mut().take();
                        crate::composer::focus_active_composer(window, cx);
                    }
                    Err(reason) => {
                        log::info!("[editor] the edit didn't go out: {reason}");
                        this.error = Some(reason);
                        this.text_changed(window, cx);
                        cx.notify();
                    }
                }
            });
        }));
    }
}

impl Render for InlineEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stamp = {
            let theme = cx.theme();
            (theme.id.index(), decibell_chat::style::chat_body_size(theme).to_bits(), theme.palette.t_lh_body.to_bits())
        };
        if self.colorizer_stamp != stamp {
            self.colorizer_stamp = stamp;
            let colorizer = crate::chrome::markdown_colorizer(cx);
            self.input.update(cx, |input, cx| input.set_colorizer(Some(colorizer), cx));
        }
        let engine = Engine::global(cx);
        let mut style = InputStyle::new(body_style(&engine, cx));
        let (selection_background, selection_color) = cx.theme().selection_colors();
        style.placeholder_color = cx.theme().color_text_muted;
        style.selection_background = selection_background;
        style.selection_color = selection_color;
        let ink = Ink::of(cx);
        let focused = self.input.read(cx).focus_handle(cx).is_focused(window);
        // The self-tests read why a save didn't go out (empty while nothing failed).
        decibell_harness::probes::text("edit-error", &self.error.clone().unwrap_or_default());
        if self.told.get() == 0. {
            self.told.set(editor_height(self.input.read(cx).value(), self.error.as_deref(), self.width.get().max(1.), window.scale_factor(), &engine, cx));
        }
        let hint = |text: &'static str, color| Label::new(text).size(ink.text_meta).color(color).nowrap();
        // The hint's words as the renderer spaces them (one space between the pieces).
        let space = {
            let theme = cx.theme();
            let face = engine.face(&FontSpec { family: theme.font(FontRole::Sans), weight: 400, italic: false });
            let s = TextStyle::new(face, ink.text_meta, ink.color_text_muted);
            let scale = window.scale_factor();
            engine.label_layout("a b", &s, Wrapping::NOWRAP, f32::INFINITY, scale).width() - engine.label_layout("ab", &s, Wrapping::NOWRAP, f32::INFINITY, scale).width()
        };
        let selection_format_layer = crate::chrome::selection_format_bar(&self.input, "editor-selection-format", window, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if crate::chrome::handle_format_shortcut(event, &this.input, cx) {
                    cx.stop_propagation();
                }
            }))
            .child(
                div()
                    .w_full()
                    .rounded(ink.radius_md)
                    .border_1()
                    .border_color(if focused { ink.color_accent } else { ink.color_border })
                    .bg(ink.color_bg_lighter)
                    .px_3()
                    .py_2()
                    .child(TextArea::new(&self.input, style)),
            )
            .child(
                div()
                    .mt_1()
                    .flex()
                    .gap(px(space))
                    .child(hint("escape to", ink.color_text_muted))
                    .child(
                        div()
                            .id("edit-cancel")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| this.finish(None, window, cx)))
                            .child(Label::new("cancel").size(ink.text_meta).color(ink.color_accent).nowrap()),
                    )
                    .child(hint("•", ink.color_text_muted))
                    .child(hint("enter to", ink.color_text_muted))
                    .child(
                        div()
                            .id("edit-submit")
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                let trimmed = this.input.read(cx).value().trim().to_string();
                                this.finish(Some(trimmed), window, cx);
                            }))
                            .child(
                                Label::new(if self.empty { "delete" } else { "save" })
                                    .size(ink.text_meta)
                                    .color(if self.empty { ink.color_error } else { ink.color_accent })
                                    .nowrap(),
                            ),
                    ),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .mt_1()
                        .w_full()
                        .relative()
                        .children(decibell_harness::probes::probe("edit-error"))
                        .child(Label::new(error).size(ink.text_meta).line_height(ink.text_meta * 1.5).color(ink.color_error)),
                )
            })
            .children(selection_format_layer)
    }
}
