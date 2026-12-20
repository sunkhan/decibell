//! The list's element: one box that paints the visible rows itself.
//!
//! `prepaint` brings the view's state up to date for this frame (rows in step with the slice,
//! the viewport's rows measured, the position); `paint` draws the rows that meet the viewport
//! straight from their cached layouts, the scrollbar, and registers the list's four pointer
//! listeners. Rows are not elements: nothing is built per row per frame. The only elements made
//! here are the ones other crates put into a row's slots (attachments, embeds, the editor).

use std::time::Instant;

use decibell_model::Model;
use decibell_text::PaintOptions;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ContentMask, CursorStyle, DispatchPhase, Element, ElementId, Entity, GlobalElementId,
    Hitbox, HitboxBehavior, InspectorElementId, IntoElement as _, LayoutId, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement as _,
    Pixels, ScrollEvent, Style, Styled as _, Window, canvas, div, fill, point, px, relative, size,
};

use super::view::MessageList;
use crate::media::{SlotSpace, slots};
use crate::row::{RowPaint, Target};
use crate::style::{BAR, ChatStyle};

/// The smallest thumb (the kit's `ScrollArea`, which measured Chromium's).
const MIN_THUMB: f32 = 20.;

pub struct ListElement {
    view: Entity<MessageList>,
}

impl ListElement {
    pub fn new(view: Entity<MessageList>) -> Self {
        Self { view }
    }
}

pub struct ListPrepaint {
    hitbox: Hitbox,
    /// Newly-appended rows painting inside opacity wrappers while their entrance runs.
    fades: Vec<AnyElement>,
    /// Elements other crates draw in rows' slots, already laid out at their boxes.
    slots: Vec<AnyElement>,
}

/// The bar in the list's viewport, px (the kit's `BarGeometry`: square arrow zones, the thumb
/// in between).
#[derive(Clone, Copy, Debug)]
pub struct BarGeometry {
    pub track_top: f32,
    pub track_len: f32,
    pub thumb_top: f32,
    pub thumb_len: f32,
}

impl BarGeometry {
    pub fn new(height: f32, content: f32, progress: f32) -> Self {
        let track_len = (height - 2. * BAR).max(0.);
        let thumb_len = (track_len * height / content.max(1.)).round().max(MIN_THUMB).min(track_len);
        Self { track_top: BAR, track_len, thumb_top: BAR + ((track_len - thumb_len) * progress).round(), thumb_len }
    }

    pub(super) fn of(list: &MessageList) -> Self {
        let (min, max) = list.core.scroller.range();
        let progress = if max > min { ((list.drawn.position - min) / (max - min)).clamp(0., 1.) } else { 0. };
        Self::new(list.core.viewport_height as f32, list.core.content_height() as f32, progress as f32)
    }

    /// The share of the scroll range (0–1) that puts the thumb's top at `thumb_top`.
    pub fn position_for(&self, thumb_top: f32) -> f32 {
        let travel = self.track_len - self.thumb_len;
        if travel <= 0. { 0. } else { ((thumb_top - self.track_top) / travel).clamp(0., 1.) }
    }
}

/// Whether the attachment slot provider is registered (and therefore hover actions are painted
/// after slots in `ListElement::paint` rather than inside `RowLayout::paint_bubble`).
fn slots_filled(cx: &App) -> bool {
    cx.try_global::<crate::media::ChatSlots>().is_some_and(|slots| slots.attachments.is_some())
}

/// The box the list reserves for the editor until the text-input crate fills the slot:
/// `InlineEditor`'s one-line textarea (`border px-3 py-2`, the body's line) and its hint line
/// (`mt-1 text-meta`).
pub(crate) fn placeholder_editor_height(style: &ChatStyle) -> f32 {
    let line = crate::style::layout_unit(style.rich.size * style.rich.leading);
    let hint = crate::style::layout_unit(style.time.size * 1.5);
    2. + 16. + line + 4. + hint
}

impl Element for ListElement {
    type RequestLayoutState = ();
    type PrepaintState = ListPrepaint;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, None, cx), ())
    }

    fn prepaint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App) -> ListPrepaint {
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let (fades, slots) = self.view.update(cx, |list, cx| {
            list.frame_prepaint(bounds, window, cx);
            list.after_autoscroll(cx);
            let fades = list.fade_elements(bounds, window, cx);
            let slots = list.slot_elements(window, cx);
            if let Some(bench) = &mut list.bench {
                bench.phase(0);
            }
            (fades, slots)
        });
        ListPrepaint { hitbox, fades, slots }
    }

    fn paint(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, bounds: Bounds<Pixels>, _: &mut (), prepaint: &mut ListPrepaint, window: &mut Window, cx: &mut App) {
        let started = Instant::now();
        let hitbox = &prepaint.hitbox;
        self.view.update(cx, |list, cx| {
            if let Some(bench) = &mut list.bench {
                bench.phase(3);
            }
            // The content moved under a resting pointer: what it is over may have changed.
            if hitbox.is_hovered(window) {
                let position = window.mouse_position();
                list.update_hover(position, true, cx);
            }
            list.frame_paint(bounds, hitbox, window, cx);
            if let Some(bench) = &mut list.bench {
                bench.phase(1);
            }
        });
        // Four listeners for the whole list (one boxed closure each: what GPUI needs to route
        // an event to an element). Registered before the slots' elements paint, so a press an
        // element takes (a picture, a button) can stop it reaching the list: GPUI bubbles to the
        // last registered first.
        let view = self.view.clone();
        let target = hitbox.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |list, cx| list.mouse_move(event, &target, window, cx));
            }
        });
        let view = self.view.clone();
        let target = hitbox.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |list, cx| list.mouse_down(event, &target, window, cx));
            }
        });
        let view = self.view.clone();
        let target = hitbox.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |list, cx| list.mouse_up(event, &target, window, cx));
            }
        });
        let view = self.view.clone();
        let target = hitbox.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                view.update(cx, |list, cx| list.scroll_wheel(event, &target, window, cx));
            }
        });
        if !prepaint.fades.is_empty() {
            for fade in &mut prepaint.fades {
                fade.paint(window, cx);
            }
        }
        if !prepaint.slots.is_empty() {
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                for slot in &mut prepaint.slots {
                    slot.paint(window, cx);
                }
            });
        }
        // Paint the hovered row's overhanging floating action dock last so it always renders
        // above neighbouring rows and any media/embed slots.
        self.view.update(cx, |list, cx| list.paint_hover_actions(bounds, window, cx));
        self.view.update(cx, |list, _| {
            list.stats.paint_us = started.elapsed().as_micros() as u32;
            if let Some(bench) = &mut list.bench {
                bench.phase(2);
                bench.frame_painted(list.stats.prepaint_us, list.stats.paint_us, list.stats.layouts, std::mem::take(&mut list.stats.between_us));
            }
        });
    }
}

impl MessageList {
    /// Screen origin of row `index` for this frame: whole device pixels.
    pub(super) fn row_origin(&self, index: usize, bounds: Bounds<Pixels>, scale: f32) -> gpui::Point<Pixels> {
        let device = (self.core.top(index) * scale as f64).round() - (self.drawn.position * scale as f64).round();
        point(bounds.left(), bounds.top() + px(device as f32 / scale + self.drawn.slide + self.row_delete_offset(index)))
    }

    /// Opacity-wrapped overlays for newly-appended rows playing their entrance and just-deleted
    /// rows dissolving out (empty outside brief animation windows: zero elements on normal frames).
    fn fade_elements(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut gpui::Context<Self>) -> Vec<AnyElement> {
        let now = cx.background_executor().now();
        let active = self.appearing_rows(now);
        let deleting = self.deleting_ghosts();
        let exiting_rx = self.exiting_reaction_ghosts(now, window);
        if active.is_empty() && deleting.is_empty() && exiting_rx.is_empty() {
            return Vec::new();
        }
        let view = cx.entity();
        let space = size(AvailableSpace::Definite(bounds.size.width), AvailableSpace::Definite(bounds.size.height));
        let mut elements = Vec::with_capacity(active.len() + deleting.len() + exiting_rx.len());
        for (index, opacity, extra_lift) in active {
            if index < self.drawn.first || index >= self.drawn.last {
                continue;
            }
            let view = view.clone();
            let mut element = div()
                .size_full()
                .opacity(opacity)
                .child(canvas(|_, _, _| {}, move |_, _, window, cx| view.update(cx, |list, cx| list.paint_appearing_row(index, extra_lift, window, cx))).size_full())
                .into_any_element();
            element.prepaint_as_root(bounds.origin, space, window, cx);
            elements.push(element);
        }
        for (index, opacity) in deleting {
            let view = view.clone();
            let mut element = div()
                .size_full()
                .opacity(opacity)
                .child(canvas(|_, _, _| {}, move |_, _, window, cx| view.update(cx, |list, cx| list.paint_deleting_row(index, window, cx))).size_full())
                .into_any_element();
            element.prepaint_as_root(bounds.origin, space, window, cx);
            elements.push(element);
        }
        for (ghost_idx, opacity) in exiting_rx {
            let view = view.clone();
            let mut element = div()
                .size_full()
                .opacity(opacity)
                .child(canvas(|_, _, _| {}, move |_, _, window, cx| view.update(cx, |list, cx| list.paint_exiting_reaction(ghost_idx, window, cx))).size_full())
                .into_any_element();
            element.prepaint_as_root(bounds.origin, space, window, cx);
            elements.push(element);
        }
        elements
    }

    /// The elements of filled slots for the rows on screen (none while no crate registered a
    /// slot and nothing is edited: the common frame builds no element at all).
    fn slot_elements(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> Vec<AnyElement> {
        let registry = slots(cx);
        let providers = [registry.attachments.clone(), registry.inflight.clone(), registry.embeds.clone()];
        let editor = registry.editor.clone();
        if providers.iter().all(Option::is_none) && self.editing.is_none() {
            return Vec::new();
        }
        let Some(style) = self.style.clone() else { return Vec::new() };
        let now = cx.background_executor().now();
        let server = self.source.server();
        let bounds = self.bounds;
        // The same space `height` was asked with (the pane's size), so a slot lays out at the box
        // it reserved.
        let space = SlotSpace { scale: style.scale, ..self.slot_space() };
        let mut elements = Vec::new();
        for index in self.drawn.first..self.drawn.last.min(self.core.len()) {
            let entry = &self.core.entries[index];
            let Some(layout) = entry.layout.clone() else { continue };
            let appear = self.appearing_for_row(index, now);
            let mut origin = self.row_origin(index, bounds, style.scale);
            if let Some((_, extra_lift)) = appear {
                origin.y += px(extra_lift);
            }
            let mut place = |element: AnyElement, b: [f32; 4], window: &mut Window, cx: &mut App| {
                let mut element = match appear {
                    Some((opacity, _)) => div().size_full().opacity(opacity).child(element).into_any_element(),
                    None => element,
                };
                let space = size(AvailableSpace::Definite(px(b[2])), AvailableSpace::Definite(px(b[3])));
                element.prepaint_as_root(point(origin.x + px(b[0]), origin.y + px(b[1])), space, window, cx);
                elements.push(element);
            };
            for (slot, provider) in providers.iter().enumerate() {
                if let (Some(provider), Some(b)) = (provider, layout.slot_bounds(slot)) {
                    let space = SlotSpace { width: b[2], ..space };
                    place(provider.element(&entry.message, server, space, window, cx), b, window, cx);
                }
            }
            if let (Some(b), Some(editor)) = (layout.editor_bounds(), &editor) {
                let view = cx.weak_entity();
                let submit: crate::media::SubmitEdit = {
                    let view = view.clone();
                    std::rc::Rc::new(move |text: String, _: &mut Window, cx: &mut App| {
                        view.update(cx, |list, cx| list.submit_edit(&text, cx)).ok().flatten()
                    })
                };
                let cancel: crate::media::CancelEdit = std::rc::Rc::new(move |_: &mut Window, cx: &mut App| {
                    let _ = view.update(cx, |list, cx| list.cancel_edit(cx));
                });
                place(editor.element(&entry.message, b[2], submit, cancel, window, cx), b, window, cx);
            }
        }
        elements
    }

    /// The hovered row's 3D floating action dock, painted above neighbouring rows and slots.
    fn paint_hover_actions(&mut self, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut gpui::Context<Self>) {
        const APPEAR_MS: f32 = 110.;
        const EASE_OUT: decibell_ui::motion::CubicBezier = decibell_ui::motion::CubicBezier::new(0.16, 1.0, 0.3, 1.0);
        let Some(style) = self.style.clone() else { return };
        let Some((index, target)) = self.hover else { return };
        let Some((layout, entry_key, can_delete_row)) = self.core.entries.get(index).and_then(|entry| {
            let layout = entry.layout.clone()?;
            Some((layout, entry.key.clone(), entry.facts.can_delete(self.source.can_delete_others(cx))))
        }) else {
            return;
        };
        let origin = self.row_origin(index, bounds, style.scale);
        let min_top = f32::from(bounds.top() + px(4.) - origin.y);
        let appear = if cx.reduce_motion() {
            1.
        } else if let Some((row, started)) = self.hover_started
            && row == index
        {
            let elapsed = cx.background_executor().now().saturating_duration_since(started).as_secs_f32() * 1000.;
            if elapsed < APPEAR_MS {
                window.request_animation_frame();
                EASE_OUT.y((elapsed / APPEAR_MS) as f64) as f32
            } else {
                1.
            }
        } else {
            1.
        };
        let (pills, exiting, quick_assets, quick_pop) = self.build_hover_reaction_frame(index, window, cx);
        let reaction_frame = crate::row::ReactionAnimFrame {
            pills: &pills,
            exiting: &exiting,
            quick_react: self.quick_react_emojis(),
            quick_react_assets: quick_assets,
            quick_react_pop: quick_pop,
        };
        let paint = RowPaint {
            hovered: true,
            target,
            can_delete: can_delete_row,
            can_react: self.source.can_add_reactions(cx),
            reactions_anim: Some(&reaction_frame),
            message_copied: self.copied_message.as_ref() == Some(&entry_key),
            ..RowPaint::default()
        };
        let width = self.width;
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            layout.paint_actions(origin, width, min_top, appear, &paint, &style, window, cx)
        });
    }

    pub(super) fn frame_paint(&mut self, bounds: Bounds<Pixels>, hitbox: &Hitbox, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let Some(style) = self.style.clone() else { return };
        let scale = style.scale;
        let width = self.width;
        let can_delete_others = self.source.can_delete_others(cx);
        let can_react = self.source.can_add_reactions(cx);
        let slots_filled = slots_filled(cx);
        let has_editor = cx.try_global::<crate::media::ChatSlots>().is_some_and(|slots| slots.editor.is_some());
        let avatars = cx.try_global::<Model>().map(|model| model.live.presence.avatars.clone());
        let image_cache = avatars.as_ref().map(|_| decibell_common::shared_image_cache(cx));

        // The cursor: what the pointer is over.
        match self.hover {
            Some((_, Target::Text)) => window.set_cursor_style(CursorStyle::IBeam, hitbox),
            // The header's time is selectable text; a grouped row's gutter time is not.
            Some((row, Target::Time)) => {
                if self.core.entries.get(row).and_then(|entry| entry.layout.as_ref()).is_some_and(|layout| !layout.grouped) {
                    window.set_cursor_style(CursorStyle::IBeam, hitbox)
                }
            }
            Some((row, Target::Reaction(i))) => {
                let interactive = can_react
                    || self
                        .core
                        .entries
                        .get(row)
                        .and_then(|e| e.message.reactions.get(i as usize))
                        .is_some_and(|r| r.me);
                if interactive {
                    window.set_cursor_style(CursorStyle::PointingHand, hitbox);
                }
            }
            Some((_, Target::Link(_) | Target::MentionUser(_) | Target::Spoiler(_) | Target::Emoji(_) | Target::Sender | Target::ReplyLine | Target::ReplyName | Target::Action(_) | Target::CodeCopy(_) | Target::CodeToggle(_) | Target::Media | Target::ThreadCard | Target::AddReaction)) => {
                window.set_cursor_style(CursorStyle::PointingHand, hitbox)
            }
            _ => {}
        }

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for index in self.drawn.first..self.drawn.last.min(self.core.len()) {
                let row_anim = self.build_row_reaction_frame(index, window, cx);
                let entry = &self.core.entries[index];
                let Some(layout) = &entry.layout else { continue };
                let origin = self.row_origin(index, bounds, scale);
                let hover = self.hover.filter(|(row, _)| *row == index);
                // Scroll offsets of this row's code blocks, if any was scrolled (rare).
                let mut code_scroll = [(0u32, 0f32, 0f32); 4];
                let mut scrolled = 0;
                if !self.code_scroll.is_empty() && !layout.codes.is_empty() {
                    for (key, span, x, y) in &self.code_scroll {
                        if key == &entry.key && scrolled < code_scroll.len() {
                            code_scroll[scrolled] = (*span, *x, *y);
                            scrolled += 1;
                        }
                    }
                }
                // A sender's (and quoted author's) picture, once the avatar store has decoded it.
                let load_avatar = |uid, window: &mut Window, cx: &mut gpui::Context<Self>| {
                    let (Some(avatars), Some(image_cache)) = (&avatars, &image_cache) else { return None };
                    avatars
                        .read(cx)
                        .image(uid)
                        .cloned()
                        .and_then(|image| image_cache.update(cx, |cache, cx| cache.load_image(&image, window, cx)).and_then(Result::ok))
                };
                let avatar = if !layout.grouped { load_avatar(layout.sender(), window, cx) } else { None };
                let reply_avatar = layout.reply_author().and_then(|(uid, ..)| load_avatar(uid, window, cx));
                let thread_avatar = layout.thread_preview_author().and_then(|(uid, ..)| load_avatar(uid, window, cx));
                let frame_storage = row_anim.as_ref().map(|(pills, exiting, assets, pop)| crate::row::ReactionAnimFrame {
                    pills,
                    exiting,
                    quick_react: self.quick_react_emojis(),
                    quick_react_assets: *assets,
                    quick_react_pop: *pop,
                });
                let paint = RowPaint {
                    hovered: hover.is_some(),
                    target: hover.map_or(Target::None, |(_, target)| target),
                    highlighted: self.highlighted == Some(entry.message.id) && entry.message.id > 0,
                    reply_target: self.reply_target == Some(entry.message.id) && entry.message.id > 0,
                    can_delete: entry.facts.can_delete(can_delete_others),
                    can_react,
                    reactions_anim: frame_storage.as_ref(),
                    selection: self.selection_in(index),
                    copied: self.copied.as_ref().filter(|(key, _)| key == &entry.key).map(|(_, span)| *span),
                    message_copied: false,
                    code_scroll: &code_scroll[..scrolled],
                    revealed_spoilers: self.revealed_spoilers_for(&entry.key),
                    avatar: avatar.as_ref(),
                    reply_avatar: reply_avatar.as_ref(),
                    thread_avatar: thread_avatar.as_ref(),
                    slots_filled,
                };
                layout.paint(origin, width, &paint, &style, window, cx);
                if let (Some(b), false) = (layout.editor_bounds(), has_editor) {
                    paint_placeholder_editor(&entry.message.content, point(origin.x + px(b[0]), origin.y + px(b[1])), b[2], &style, window, cx);
                }
            }
        });

        // The scrollbar: the kit's look (the thumb 2 device px in, the arrows as rows of pixels).
        if self.core.content_height() > self.core.viewport_height + 0.5 {
            let geometry = BarGeometry::of(self);
            let device = |value: f32| px(value / scale);
            let thickness = (BAR * scale).round();
            let left = bounds.right() - device(thickness);
            window.paint_quad(fill(
                Bounds { origin: point(left + device(2.), bounds.top() + px(geometry.thumb_top)), size: size(device(thickness - 4.), px(geometry.thumb_len)) },
                style.scrollbar,
            ));
            let rows = ((thickness + 1.) / 4.).floor();
            let first_row = ((thickness - rows + 1.) / 2.).ceil();
            let first_width = if thickness as i32 % 2 == 0 { 2. } else { 1. };
            for row in 0..rows as i32 {
                let row_width = first_width + 2. * row as f32;
                let x = left + device((thickness - row_width) / 2.);
                for y in [bounds.top() + device(first_row + row as f32), bounds.bottom() - device(first_row + row as f32 + 1.)] {
                    window.paint_quad(fill(Bounds { origin: point(x, y), size: size(device(row_width), device(1.)) }, style.scrollbar));
                }
            }
        }

        // A scroll came to rest: layouts far from the viewport are let go.
        if !self.core.scroller.is_animating() {
            self.release_far_layouts();
        }
    }
}

/// `InlineEditor` as a still: the bordered field with the message's text and the hint under it.
fn paint_placeholder_editor(text: &str, origin: gpui::Point<Pixels>, width: f32, style: &ChatStyle, window: &mut Window, cx: &mut App) {
    use gpui::{BorderStyle, Corners, Edges, quad};
    let engine = decibell_text::Engine::global(cx);
    let body = style.rich.body(&engine);
    let line = engine.label_layout(text, &body, decibell_text::Wrapping::TRUNCATE, (width - 26.).max(1.), style.scale);
    let field = Bounds::new(origin, size(px(width), px(18. + line.height())));
    window.paint_quad(quad(field, Corners::all(style.radius_md), style.bg_light, Edges::all(px(1.)), style.accent, BorderStyle::default()));
    line.paint(point(origin.x + px(13.), origin.y + px(9.)), &PaintOptions::default(), window, cx);
    let hint = engine.label_layout("escape to cancel • enter to save", &style.time, decibell_text::Wrapping::NOWRAP, f32::INFINITY, style.scale);
    let options = PaintOptions { color: Some(style.text_muted), ..PaintOptions::default() };
    hint.paint(point(origin.x, origin.y + px(18. + line.height() + 4.)), &options, window, cx);
}
