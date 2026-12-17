//! The inflight slot (`BubbleInflightAttachments.tsx`): in our own optimistic bubble, one strip
//! per upload still in the composer's store: the preview (pictures) or the file glyph, the name,
//! a progress bar and the status. When the echo arrives the bubble stops naming its pendings and
//! the attachment list takes over.
//!
//! Progress ticks redraw the lists showing the bubble (no re-measure); a pending appearing or
//! going changes the slot's height, which re-measures the rows (`invalidate_slots`).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use decibell_attachments::AttachmentKind;
use decibell_chat::{RowSlot, SlotSpace};
use decibell_model::chat::Message;
use decibell_model::chat::composer::{ComposerEvent, PendingAttachment, PendingStatus, strip_spoiler_prefix};
use decibell_model::{Model, ServerId};
use decibell_ui::{ActiveTheme as _, Icon, IconName};
use gpui::{AnyElement, App, Corners, EntityId, SharedString, Subscription, Window, div, prelude::*, px};

use crate::attachments::{ext_color, file_ext, format_file_size};
use crate::pictures::{Fit, PicKey, Pictures, Source, Spec};
use crate::style::{ContentStyle, label, label_in};
use crate::tile::Tile;

/// `mt-2 flex flex-col gap-1.5` around the strips.
const MARGIN: f32 = 8.;
const GAP: f32 = 6.;
/// Matches chat document/audio cards (`max-w-[400px]`).
const MAX_W: f32 = 400.;

/// The strips a message shows now: its pendings still in the composer's store.
fn visible<'a>(message: &Message, pendings: &'a decibell_model::chat::composer::ComposerAttachments) -> Vec<&'a PendingAttachment> {
    message.pending_attachments.iter().filter_map(|id| pendings.get(id)).collect()
}

fn item_height(_p: &PendingAttachment, style: &ContentStyle) -> f32 {
    let text = style.line(&style.file_name) + style.line(&style.upload_status);
    // 2 px border + 20 px vertical padding + max(36 px tile, 2 lines) + 2 px flush bottom progress rail.
    2. + 20. + text.max(36.) + 2.
}

/// The slot. See the module doc.
pub struct InflightSlot {
    /// Pending ids each list shows (from `near`), to redraw it on progress.
    shown: Rc<RefCell<HashMap<EntityId, HashSet<SharedString>>>>,
    _subscription: Option<Subscription>,
}

impl InflightSlot {
    pub fn new(cx: &mut App) -> InflightSlot {
        let shown: Rc<RefCell<HashMap<EntityId, HashSet<SharedString>>>> = Rc::default();
        let known: Rc<RefCell<HashSet<SharedString>>> = Rc::default();
        let subscription = cx.try_global::<Model>().cloned().map(|model| {
            let (shown, known) = (shown.clone(), known.clone());
            cx.subscribe(&model.chat.composer, move |composer, _: &ComposerEvent, cx| {
                let now: HashSet<SharedString> = composer.read(cx).iter().map(|p| p.id.clone()).collect();
                let gone = known.borrow().iter().any(|id| !now.contains(id));
                *known.borrow_mut() = now;
                if gone {
                    decibell_chat::invalidate_slots(cx);
                    return;
                }
                let lists: Vec<EntityId> = shown.borrow().iter().filter(|(_, ids)| !ids.is_empty()).map(|(list, _)| *list).collect();
                for list in lists {
                    cx.notify(list);
                }
            })
        });
        InflightSlot { shown, _subscription: subscription }
    }
}

impl RowSlot for InflightSlot {
    fn height(&self, message: &Message, _: Option<ServerId>, space: SlotSpace, cx: &App) -> f32 {
        if message.pending_attachments.is_empty() {
            return 0.;
        }
        let Some(model) = cx.try_global::<Model>() else { return 0. };
        let composer = model.chat.composer.read(cx);
        let items = visible(message, composer);
        if items.is_empty() {
            return 0.;
        }
        let style = ContentStyle::get(cx, space.scale);
        MARGIN + items.iter().map(|p| item_height(p, &style)).sum::<f32>() + GAP * (items.len() - 1) as f32
    }

    fn element(&self, message: &Arc<Message>, _: Option<ServerId>, space: SlotSpace, _: &mut Window, cx: &mut App) -> AnyElement {
        let Some(model) = cx.try_global::<Model>().cloned() else { return div().into_any_element() };
        let style = ContentStyle::get(cx, space.scale);
        let items: Vec<PendingAttachment> = visible(message, model.chat.composer.read(cx)).into_iter().cloned().collect();
        let mut root = div().w(px(space.width)).pt(px(MARGIN)).flex().flex_col().gap(px(GAP));
        for p in &items {
            root = root.child(strip(p, space, &style, cx));
        }
        root.into_any_element()
    }

    fn near(&self, list: EntityId, _: Option<ServerId>, _: SlotSpace, near: &[Arc<Message>], _: std::ops::Range<usize>, _: &mut App) {
        let ids: HashSet<SharedString> = near.iter().flat_map(|m| m.pending_attachments.iter().cloned()).collect();
        let mut shown = self.shown.borrow_mut();
        if ids.is_empty() {
            shown.remove(&list);
        } else {
            shown.insert(list, ids);
        }
    }
}

/// The preview of a pending picture through the pipeline (decoded from the composer's 320 px
/// JPEG, which is handed over as a local file).
pub fn preview_key(image: &Arc<gpui::Image>, size: f32, scale: f32, cx: &mut App) -> Option<PicKey> {
    let pictures = Pictures::global(cx)?;
    let source = Source::Local(image.id);
    let bytes = bytes::Bytes::copy_from_slice(&image.bytes);
    pictures.update(cx, |p, _| p.provide(source.clone(), bytes));
    Some(PicKey::new(source, Spec { width: size, height: size, scale, fit: Fit::Cover, upscale: true }))
}

fn strip(p: &PendingAttachment, space: SlotSpace, style: &Rc<ContentStyle>, cx: &mut App) -> AnyElement {
    let (bg, border, secondary, accent, error, muted, text_secondary) = {
        let theme = cx.theme();
        (
            theme.color_bg_light,
            theme.color_border,
            theme.color_bg_secondary,
            theme.color_accent,
            theme.color_error,
            theme.color_text_muted,
            theme.color_text_secondary,
        )
    };
    let pct = if p.total_bytes > 0 { ((p.transferred_bytes as f64 / p.total_bytes as f64) * 100.).round().min(100.) as u32 } else { 0 };
    let size_text = if p.total_bytes > 0 { Some(format_file_size(p.total_bytes as i64)) } else { None };
    let (status, status_color): (SharedString, gpui::Hsla) = match p.status {
        PendingStatus::Failed => (p.error.clone().unwrap_or_else(|| SharedString::new_static("Upload failed")), error),
        PendingStatus::Ready => (
            match &size_text {
                Some(sz) => format!("Ready · {sz}").into(),
                None => SharedString::new_static("Ready"),
            },
            muted,
        ),
        _ if p.paused => (
            match &size_text {
                Some(sz) => format!("Paused · {sz}").into(),
                None => SharedString::new_static("Paused"),
            },
            muted,
        ),
        _ => (
            match &size_text {
                Some(sz) => format!("Uploading · {sz}").into(),
                None => SharedString::new_static("Uploading"),
            },
            muted,
        ),
    };
    let fill = if p.status == PendingStatus::Failed {
        error
    } else if p.paused {
        muted
    } else {
        accent
    };
    let display_name = SharedString::from(strip_spoiler_prefix(&p.filename).to_string());
    let has_media_preview = !p.spoiler && matches!(p.kind, AttachmentKind::Image | AttachmentKind::Video);
    let picture = has_media_preview.then(|| p.preview.clone()).flatten();
    let preview: AnyElement = if p.spoiler {
        div()
            .size(px(36.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(secondary)
            .child(Icon::new(IconName::StageEyeOff).size(px(16.)).color(muted))
            .into_any_element()
    } else if let Some(key) = picture.and_then(|image| preview_key(&image, 36., space.scale, cx)) {
        let tile = Tile { key: Some(key), placeholder: SharedString::default(), corners: Corners::all(px(7.)), background: None, alt: SharedString::default(), veil: None };
        div()
            .size(px(36.))
            .flex_none()
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .child(tile.element())
            .into_any_element()
    } else if let Some(ext) = file_ext(&p.filename) {
        let tint = ext_color(&ext, cx.theme());
        div()
            .size(px(36.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(secondary)
            .child(label_in(ext, &style.ext_badge, decibell_text::Wrapping::NOWRAP, tint))
            .into_any_element()
    } else {
        let icon = match p.kind {
            AttachmentKind::Audio => IconName::TransfersKindAudio,
            AttachmentKind::Video => IconName::TransfersKindVideo,
            AttachmentKind::Image => IconName::TransfersKindImage,
            AttachmentKind::Document => IconName::TransfersKindDocument,
        };
        div()
            .size(px(36.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.))
            .border_1()
            .border_color(border)
            .bg(secondary)
            .child(Icon::new(icon).size(px(17.)).color(text_secondary))
            .into_any_element()
    };
    let right_indicator: AnyElement = match p.status {
        PendingStatus::Failed => Icon::new(IconName::ContentErrorX).size(px(13.)).color(error).into_any_element(),
        PendingStatus::Ready => Icon::new(IconName::ContentCheck).size(px(14.)).color(accent).into_any_element(),
        _ => label_in(format!("{pct}%"), &style.upload_status, decibell_text::Wrapping::NOWRAP, if p.paused { muted } else { accent }).into_any_element(),
    };
    let width = space.width.min(MAX_W);
    div()
        .w(px(width))
        .h(px(item_height(p, style)))
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .overflow_hidden()
        .child(
            div()
                .flex_1()
                .flex()
                .items_center()
                .gap(px(12.))
                .px(px(12.))
                .py(px(10.))
                .child(preview)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(label(display_name, &style.file_name, decibell_text::Wrapping::TRUNCATE))
                        .child(label_in(status, &style.upload_status, decibell_text::Wrapping::TRUNCATE, status_color)),
                )
                .child(div().flex_none().child(right_indicator)),
        )
        .child(
            div()
                .h(px(2.))
                .w_full()
                .bg(secondary)
                .child(div().h_full().w(gpui::relative(pct as f32 / 100.)).bg(fill)),
        )
        .into_any_element()
}
