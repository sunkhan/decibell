//! The composer card's small pieces, each copied from its TSX: the 34 px buttons, the reply bar
//! (`ReplyComposerBar`), the attachment chips (`PendingAttachmentsRow`), the slowmode pill
//! (`SlowmodeIndicator`), the send button, the drop overlay and the drop pulse.

use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use decibell_attachments::AttachmentKind;
use decibell_common::{UserAvatar, display_name, person_name_color, user_name};
use decibell_model::chat::Message;
use decibell_model::chat::composer::{MAX_ATTACHMENTS_PER_MESSAGE, PendingAttachment, PendingStatus, strip_spoiler_prefix};
use decibell_model::ServerId;
use decibell_text::input::{Colorizer, InlineFormat, InputState};
use decibell_text::{Chip, Engine, FontSpec, LineHeight, TextStyle};
use decibell_ui::motion::CubicBezier;
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, title_tooltip};
use gpui::{
    Animation, AnimationExt as _, AnyElement, App, BoxShadow, ClickEvent, Div, ElementId, Entity, FocusHandle,
    Focusable as _, Hsla, ImageSource, KeyDownEvent, MouseButton, MouseDownEvent, ObjectFit, SharedString, Stateful,
    Window, div, img, point, prelude::*, px, relative,
};

/// `h-[34px] w-[34px]` icon buttons beside the input.
pub const BUTTON: f32 = 34.;

pub type OnClick = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// A 34 px square icon button: `flex items-center justify-center rounded-md transition-colors`.
/// `active`: `bg-surface-hover text-text-secondary` (its menu or picker is open); otherwise
/// `text-text-muted hover:text-text-secondary`.
pub fn square_button(id: &'static str, icon: IconName, icon_px: f32, active: bool, rounded_sm: bool, title: Option<&'static str>, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let radius = if rounded_sm { theme.radius_sm } else { theme.radius_md };
    let (muted, secondary) = (theme.color_text_muted, theme.color_text_secondary);
    let group = SharedString::new_static(id);
    let button = div()
        .id(id)
        .group(group.clone())
        .size(px(BUTTON))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius)
        .cursor_pointer()
        .when(active, |this| this.bg(theme.color_surface_hover))
        .child(
            Icon::new(icon)
                .size(px(icon_px))
                .color(if active { secondary } else { muted })
                .group_hover(group, secondary),
        );
    match title {
        Some(title) => button.tooltip(title_tooltip(title)),
        None => button,
    }
}

/// `attachmentPreviewLabel`: "Image", "2 Videos", "3 Attachments".
pub fn kinds_label(kinds: &[AttachmentKind]) -> String {
    let label = |kind: AttachmentKind| match kind {
        AttachmentKind::Image => "Image",
        AttachmentKind::Video => "Video",
        AttachmentKind::Document => "File",
        AttachmentKind::Audio => "Audio",
    };
    if kinds.len() == 1 {
        return label(kinds[0]).to_string();
    }
    let first = kinds[0];
    if kinds.iter().all(|k| *k == first) {
        format!("{} {}s", kinds.len(), label(first))
    } else {
        format!("{} Attachments", kinds.len())
    }
}

fn kinds_glyph(kinds: &[AttachmentKind]) -> IconName {
    match kinds.iter().all(|k| *k == kinds[0]).then(|| kinds[0]) {
        Some(AttachmentKind::Image) => IconName::ChatKindImage,
        Some(AttachmentKind::Video) => IconName::ChatKindVideo,
        Some(AttachmentKind::Audio) => IconName::ChatKindAudio,
        Some(AttachmentKind::Document) => IconName::ChatKindDocument,
        None => IconName::ChatKindMixed,
    }
}

/// `ReplyComposerBar`: "Replying to <avatar> Name  snippet…  ×", ruled off from the input
/// (`flex min-w-0 items-center gap-1.5 border-b border-border-divider pb-2 text-reply
/// text-text-muted`).
pub fn reply_bar(server: Option<ServerId>, parent: &Arc<Message>, on_cancel: OnClick, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let size = theme.scaled.text_reply;
    let line = theme.scaled.text_reply_line_height;
    let muted = theme.color_text_muted;
    let uid = parent.sender_uid;
    let shown = display_name(server, uid, &parent.sender, cx);
    let account = user_name(uid, &parent.sender, cx);
    let name_color = person_name_color(server, uid, cx);
    let kinds: Vec<AttachmentKind> = parent.attachments.iter().map(|a| a.kind).collect();
    let has_text = !parent.content.trim().is_empty();
    // MessageText's preview form: one line, markup gone (as the list's reply line draws it).
    let snippet = if has_text {
        let document = decibell_richtext::plain::preview(&parent.content);
        Some(decibell_richtext::plain::as_displayed(&document, &parent.content).replace('\n', " "))
    } else if !kinds.is_empty() {
        Some(kinds_label(&kinds))
    } else {
        None
    };
    let cancel_group = SharedString::new_static("reply-cancel");
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_1p5()
        .pb_2()
        .border_b_1()
        .border_color(theme.color_border_divider)
        .child(Icon::new(IconName::ChatReply).size(px(14.)).color(theme.color_accent))
        .child(div().flex_none().child(Label::new("Replying to").size(size).line_height(line).color(muted).nowrap()))
        .child(div().flex_none().child(UserAvatar::new(uid, account.clone(), 16.)))
        .child(
            div()
                .flex_none()
                .max_w(gpui::relative(0.5))
                .min_w_0()
                .child(Label::new(shown).font(FontRole::Channel).size(size).line_height(line).weight(theme.palette.t_fw_emphasis).color(name_color).truncate()),
        )
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1p5()
                .children(snippet.map(|s| div().min_w_0().child(Label::new(s).size(size).line_height(line).color(muted).truncate())))
                .when(!kinds.is_empty(), |this| this.child(Icon::new(kinds_glyph(&kinds)).size(px(14.)).color(muted))),
        )
        .child(
            div()
                .id("reply-cancel")
                .group(cancel_group.clone())
                .flex_none()
                .size_6()
                .flex()
                .items_center()
                .justify_center()
                .rounded(theme.radius_sm)
                .cursor_pointer()
                .hover(|s| s.bg(theme.color_surface_hover))
                .tooltip(title_tooltip("Cancel reply (Esc)"))
                .on_click(on_cancel)
                .child(Icon::new(IconName::ComposerX).size(px(14.)).color(muted).group_hover(cancel_group, theme.color_text_primary)),
        )
        .into_any_element()
}

/// Callbacks wired into [`chips`] for removing, previewing, toggling spoiler, retrying, adding,
/// and clearing staged attachments.
pub struct ChipActions {
    pub on_remove: Rc<dyn Fn(SharedString, &mut Window, &mut App)>,
    pub on_preview: Rc<dyn Fn(SharedString, &mut Window, &mut App)>,
    pub on_toggle_spoiler: Rc<dyn Fn(SharedString, &mut Window, &mut App)>,
    pub on_retry: Rc<dyn Fn(SharedString, &mut Window, &mut App)>,
    pub on_add: Option<Rc<dyn Fn(&mut Window, &mut App)>>,
    pub on_clear_all: Rc<dyn Fn(&mut Window, &mut App)>,
}

/// Human-readable file size (`428 B`, `184 KB`, `2.4 MB`, `1.2 GB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.;
    const MB: f64 = 1024. * 1024.;
    const GB: f64 = 1024. * 1024. * 1024.;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn format_speed(bps: f64) -> Option<String> {
    if bps < 1024. {
        return None;
    }
    Some(format!("{}/s", format_bytes(bps as u64)))
}

/// Formats media duration in milliseconds as `M:SS` or `H:MM:SS`.
pub fn format_duration_ms(ms: u32) -> Option<String> {
    if ms == 0 {
        return None;
    }
    let total = (ms / 1000).max(1);
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    Some(if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    })
}

fn file_ext(filename: &str) -> Option<String> {
    let ext = filename.rsplit_once('.')?.1.trim();
    if ext.is_empty() || ext.len() > 6 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    Some(ext.to_ascii_uppercase())
}

/// Proposal A: Media-first attachment gallery tray above the composer input row.
///
/// Renders large 136 px cards with real image & video poster thumbnails, distinct audio/document
/// badges, clean file size / upload progress metadata (never `"0% · queued"`), translucent
/// floating hover action pills (Preview / Retry / Remove), a compact `+ Add` tile when under the
/// per-message cap, and a `Clear all` header when 2+ files are staged.
pub fn chips<'a>(items: impl Iterator<Item = &'a PendingAttachment>, actions: ChipActions, cx: &App) -> Option<AnyElement> {
    let items: Vec<&PendingAttachment> = items.collect();
    if items.is_empty() {
        return None;
    }
    let count = items.len();
    let theme = cx.theme();
    let (
        bg_dark,
        bg_lighter,
        border,
        divider,
        bright,
        secondary,
        muted,
        accent,
        accent_bright,
        accent_soft,
        success,
        error_color,
        surface_hover,
        radius_sm,
        radius_md,
        radius_lg,
    ) = (
        theme.color_bg_dark,
        theme.color_bg_lighter,
        theme.color_border,
        theme.color_border_divider,
        theme.color_text_bright,
        theme.color_text_secondary,
        theme.color_text_muted,
        theme.color_accent,
        theme.color_accent_bright,
        theme.color_accent_soft,
        theme.color_success,
        theme.color_error,
        theme.color_surface_hover,
        theme.radius_sm,
        theme.radius_md,
        theme.radius_lg,
    );

    let mut strip = div()
        .id("composer-attachments-strip")
        .flex()
        .items_stretch()
        .gap_2p5()
        .overflow_x_scroll()
        .restrict_scroll_to_axis()
        .pb_0p5();

    for p in &items {
        let is_err = p.status == PendingStatus::Failed;
        let is_uploading = p.status == PendingStatus::Uploading;
        let is_ready = p.status == PendingStatus::Ready;
        let can_spoiler = matches!(p.kind, AttachmentKind::Image | AttachmentKind::Video) && !p.claimed;
        let is_spoiler = p.spoiler;
        let display_name = SharedString::from(strip_spoiler_prefix(&p.filename).to_string());
        let pct = if p.total_bytes > 0 {
            ((p.transferred_bytes as f64 / p.total_bytes as f64) * 100.).round().min(100.) as u32
        } else {
            0
        };
        let ratio = if p.total_bytes > 0 {
            (p.transferred_bytes as f32 / p.total_bytes as f32).clamp(0., 1.)
        } else {
            0.
        };
        let size_text = SharedString::from(format_bytes(p.total_bytes));
        let duration = format_duration_ms(p.duration_ms);
        let dims = (p.width > 0 && p.height > 0).then(|| SharedString::from(format!("{}×{}", p.width, p.height)));
        let ext = file_ext(&display_name);
        let card_group: SharedString = format!("att-card-{}", p.id).into();
        let card_border = if is_err {
            error_color.opacity(0.55)
        } else if is_spoiler {
            accent.opacity(0.42)
        } else {
            border
        };

        let card_inner = (radius_lg - px(1.)).max(px(0.));
        let visual: AnyElement = match (&p.preview, p.kind) {
            (Some(preview), AttachmentKind::Image) => {
                let id = p.id.clone();
                let on_preview = actions.on_preview.clone();
                div()
                    .id(ElementId::Name(format!("att-preview-{}", p.id).into()))
                    .relative()
                    .h(px(86.))
                    .w_full()
                    .overflow_hidden()
                    .rounded_t(card_inner)
                    .bg(bg_dark)
                    .cursor_pointer()
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        on_preview(id.clone(), window, cx);
                    })
                    .child(img(preview.clone()).size_full().object_fit(ObjectFit::Cover).rounded_t(card_inner))
                    .when_some(dims, |this, dims| {
                        this.child(
                            div()
                                .absolute()
                                .bottom_1p5()
                                .left_1p5()
                                .rounded(radius_sm)
                                .bg(gpui::black().opacity(0.68))
                                .px_1p5()
                                .py(px(1.))
                                .opacity(0.)
                                .group_hover(card_group.clone(), |s| s.opacity(1.))
                                .child(Label::new(dims).font(FontRole::Mono).size(10.).color(gpui::white().opacity(0.9))),
                        )
                    })
                    .into_any_element()
            }
            (Some(preview), AttachmentKind::Video) => div()
                .relative()
                .h(px(86.))
                .w_full()
                .overflow_hidden()
                .rounded_t(card_inner)
                .bg(bg_dark)
                .child(img(preview.clone()).size_full().object_fit(ObjectFit::Cover).rounded_t(card_inner))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .size_8()
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .border_1()
                                .border_color(gpui::white().opacity(0.16))
                                .bg(gpui::black().opacity(0.62))
                                .child(Icon::new(IconName::ContentPlay).size(px(13.)).color(gpui::white())),
                        ),
                )
                .when_some(duration, |this, dur| {
                    this.child(
                        div()
                            .absolute()
                            .bottom_1p5()
                            .right_1p5()
                            .rounded(radius_sm)
                            .bg(gpui::black().opacity(0.72))
                            .px_1p5()
                            .py(px(1.))
                            .child(Label::new(dur).font(FontRole::Mono).tabular().size(10.).color(gpui::white().opacity(0.92))),
                    )
                })
                .into_any_element(),
            (_, AttachmentKind::Audio) => div()
                .h(px(86.))
                .w_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_1p5()
                .rounded_t(card_inner)
                .bg(bg_dark)
                .child(
                    div()
                        .size_9()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius_lg)
                        .bg(if is_err { error_color.opacity(0.14) } else { accent_soft })
                        .child(Icon::new(if is_err { IconName::AlertCircle } else { IconName::ChatKindAudio }).size(px(19.)).color(if is_err { error_color } else { accent_bright })),
                )
                .when_some(duration, |this, dur| {
                    this.child(Label::new(dur).font(FontRole::Mono).tabular().size(10.).color(muted))
                })
                .into_any_element(),
            (_, kind) => {
                let icon = if is_err {
                    IconName::AlertCircle
                } else {
                    match kind {
                        AttachmentKind::Video => IconName::ChatKindVideo,
                        AttachmentKind::Image => IconName::ChatKindImage,
                        _ => IconName::ChatKindDocument,
                    }
                };
                div()
                    .h(px(86.))
                    .w_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1p5()
                    .rounded_t(card_inner)
                    .bg(bg_dark)
                    .child(
                        div()
                            .size_9()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius_lg)
                            .bg(if is_err { error_color.opacity(0.14) } else { bg_lighter })
                            .child(Icon::new(icon).size(px(19.)).color(if is_err { error_color } else { secondary })),
                    )
                    .when_some(ext, |this, ext| {
                        this.child(
                            div()
                                .rounded(radius_sm)
                                .bg(bg_lighter)
                                .px_1p5()
                                .py(px(1.))
                                .child(Label::new(ext).font(FontRole::Mono).size(10.).weight(600.).tracking(0.05).color(muted)),
                        )
                    })
                    .into_any_element()
            }
        };

        // Translucent floating action pill (always visible on errors or marked spoilers).
        let id_spoiler = p.id.clone();
        let on_toggle_spoiler = actions.on_toggle_spoiler.clone();
        let id_retry = p.id.clone();
        let on_retry = actions.on_retry.clone();
        let id_remove = p.id.clone();
        let on_remove = actions.on_remove.clone();
        let action_pill = div()
            .absolute()
            .top_1p5()
            .right_1p5()
            .flex()
            .items_center()
            .gap_0p5()
            .rounded(radius_md)
            .border_1()
            .border_color(gpui::white().opacity(0.10))
            .bg(gpui::black().opacity(0.76))
            .p_0p5()
            .when(!is_err && !is_spoiler, |this| this.opacity(0.).group_hover(card_group.clone(), |s| s.opacity(1.)))
            .when(can_spoiler, |this| {
                this.child(
                    div()
                        .id(ElementId::Name(format!("att-spoiler-{}", p.id).into()))
                        .size_6()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius_sm)
                        .when(is_spoiler, |b| b.bg(accent_soft).text_color(accent_bright))
                        .when(!is_spoiler, |b| b.text_color(gpui::white().opacity(0.85)))
                        .cursor_pointer()
                        .tooltip(title_tooltip(if is_spoiler { "Remove spoiler" } else { "Mark as spoiler" }))
                        .hover(|s| s.bg(gpui::white().opacity(0.16)).text_color(gpui::white()))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_toggle_spoiler(id_spoiler.clone(), window, cx);
                        })
                        .child(Icon::new(if is_spoiler { IconName::StageEyeOff } else { IconName::StageEye }).size(px(13.))),
                )
            })
            .when(is_err, |this| {
                this.child(
                    div()
                        .id(ElementId::Name(format!("att-retry-{}", p.id).into()))
                        .size_6()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius_sm)
                        .text_color(accent_bright)
                        .cursor_pointer()
                        .tooltip(title_tooltip("Retry upload"))
                        .hover(|s| s.bg(gpui::white().opacity(0.16)).text_color(gpui::white()))
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_retry(id_retry.clone(), window, cx);
                        })
                        .child(Icon::new(IconName::TransfersRetry).size(px(13.))),
                )
            })
            .child(
                div()
                    .id(ElementId::Name(format!("chip-remove-{}", p.id).into()))
                    .size_6()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(radius_sm)
                    .text_color(gpui::white().opacity(0.82))
                    .cursor_pointer()
                    .tooltip(title_tooltip("Remove"))
                    .hover(move |s| s.bg(error_color).text_color(gpui::white()))
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        on_remove(id_remove.clone(), window, cx);
                    })
                    .child(Icon::new(IconName::ComposerX).size(px(13.))),
            );

        let meta_line: AnyElement = if is_err {
            let err_msg = p.error.clone().unwrap_or_else(|| SharedString::new_static("Upload failed"));
            div()
                .id(ElementId::Name(format!("att-err-{}", p.id).into()))
                .min_w_0()
                .tooltip(title_tooltip(err_msg.clone()))
                .child(Label::new(err_msg).size(10.5).color(error_color).truncate())
                .into_any_element()
        } else if is_uploading {
            let speed = format_speed(p.speed_bps);
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(Label::new(format!("{pct}%")).font(FontRole::Mono).tabular().size(10.5).color(accent_bright).nowrap())
                .when_some(speed, |row, speed| {
                    row.child(Label::new(format!("· {speed}")).size(10.5).color(muted).truncate())
                })
                .into_any_element()
        } else if is_ready {
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .child(Icon::new(IconName::ContentCheck).size(px(11.)).color(success))
                .child(Label::new("Ready").size(10.5).weight(500.).color(success).nowrap())
                .child(Label::new(format!("· {size_text}")).size(10.5).color(muted).truncate())
                .into_any_element()
        } else {
            Label::new(size_text).size(10.5).color(muted).truncate().into_any_element()
        };

        strip = strip.child(
            div()
                .id(ElementId::Name(card_group.clone()))
                .group(card_group.clone())
                .relative()
                .w(px(136.))
                .flex_none()
                .flex()
                .flex_col()
                .overflow_hidden()
                .rounded(radius_lg)
                .border_1()
                .border_color(card_border)
                .bg(bg_lighter)
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(
                    div()
                        .relative()
                        .child(visual)
                        .when(is_spoiler, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .rounded_t(card_inner)
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .bg(gpui::hsla(0., 0., 0.03, 0.86))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .rounded(radius_md)
                                            .border_1()
                                            .border_color(gpui::white().opacity(0.16))
                                            .bg(gpui::hsla(0., 0., 0.08, 0.92))
                                            .px_2()
                                            .py(px(3.))
                                            .child(Icon::new(IconName::StageEyeOff).size(px(11.)).color(gpui::white().opacity(0.92)))
                                            .child(
                                                Label::new("SPOILER")
                                                    .size(9.5)
                                                    .weight(600.)
                                                    .tracking(0.08)
                                                    .color(gpui::white().opacity(0.92))
                                                    .nowrap(),
                                            ),
                                    ),
                            )
                        })
                        .when(is_uploading, |this| {
                            this.child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .h(px(3.))
                                    .bg(gpui::white().opacity(0.08))
                                    .child(div().h_full().w(relative(ratio)).bg(accent)),
                            )
                        })
                        .child(action_pill),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .border_t_1()
                        .border_color(divider)
                        .px_2p5()
                        .py_2()
                        .child(
                            div()
                                .id(ElementId::Name(format!("att-name-{}", p.id).into()))
                                .min_w_0()
                                .tooltip(title_tooltip(display_name.clone()))
                                .child(Label::new(display_name).font(FontRole::Channel).size(12.).weight(500.).color(bright).truncate()),
                        )
                        .child(meta_line),
                ),
        );
    }

    // Balanced "+ Add" card when under the per-message limit.
    if count < MAX_ATTACHMENTS_PER_MESSAGE
        && let Some(on_add) = actions.on_add
    {
        let add_group = SharedString::new_static("att-add-more");
        strip = strip.child(
            div()
                .id("att-add-more")
                .group(add_group.clone())
                .w(px(104.))
                .flex_none()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .rounded(radius_lg)
                .border_1()
                .border_color(border)
                .bg(bg_dark)
                .cursor_pointer()
                .tooltip(title_tooltip("Attach more files"))
                .hover(move |s| s.bg(surface_hover).border_color(accent.opacity(0.45)))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    on_add(window, cx);
                })
                .child(
                    div()
                        .size_9()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius_lg)
                        .bg(bg_lighter)
                        .group_hover(add_group.clone(), move |s| s.bg(accent_soft))
                        .child(
                            Icon::new(IconName::SettingsPlus)
                                .size(px(17.))
                                .color(secondary)
                                .group_hover(add_group.clone(), accent_bright),
                        ),
                )
                .child(Label::new("Add files").size(11.).weight(500.).color(muted)),
        );
    }

    let clear_all = actions.on_clear_all;
    Some(
        div()
            .flex()
            .flex_col()
            .gap_2()
            .border_b_1()
            .border_color(divider)
            .pb_2p5()
            .when(count >= 2, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(Label::new(format!("{count} attachments")).size(11.5).weight(500.).color(secondary))
                                .child(Label::new("·").size(11.5).color(muted))
                                .child(
                                    Label::new(format!("{count} / {MAX_ATTACHMENTS_PER_MESSAGE}"))
                                        .font(FontRole::Mono)
                                        .tabular()
                                        .size(11.)
                                        .color(muted),
                                ),
                        )
                        .child(
                            div()
                                .id("att-clear-all")
                                .rounded(radius_sm)
                                .px_1p5()
                                .py_0p5()
                                .text_color(muted)
                                .cursor_pointer()
                                .hover(move |s| s.bg(surface_hover).text_color(bright))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    clear_all(window, cx);
                                })
                                .child(Label::new("Clear all").size(11.5).weight(500.)),
                        ),
                )
            })
            .child(strip)
            .into_any_element(),
    )
}

/// A simple UI action callback without a pointer event (usable from both clicks and keybindings).
pub type ActionCb = Rc<dyn Fn(&mut Window, &mut App)>;

/// Full-window local lightbox for previewing a staged image before sending.
#[allow(clippy::too_many_arguments)]
pub fn staged_preview_modal(
    image: Arc<gpui::Image>,
    filename: SharedString,
    size_bytes: u64,
    dims: Option<(u32, u32)>,
    position: Option<(usize, usize)>,
    focus: &FocusHandle,
    on_prev: Option<ActionCb>,
    on_next: Option<ActionCb>,
    on_remove: ActionCb,
    on_close: ActionCb,
    window: &Window,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let (bg_darkest, bg_light, bg_lighter, border, divider, bright, secondary, error_color, surface_hover, radius_md, radius_xl) = (
        theme.color_bg_darkest,
        theme.color_bg_light,
        theme.color_bg_lighter,
        theme.color_border,
        theme.color_border_divider,
        theme.color_text_bright,
        theme.color_text_secondary,
        theme.color_error,
        theme.color_surface_hover,
        theme.radius_md,
        theme.radius_xl,
    );
    let shadow = theme.shadow_modal.clone();
    let viewport = window.viewport_size();
    let max_img_h = (f32::from(viewport.height) - 210.).max(180.);
    let max_img_w = (f32::from(viewport.width) - 96.).min(860.).max(280.);
    let (display_w, display_h) = match dims {
        Some((w, h)) if w > 0 && h > 0 => {
            let (w, h) = (w as f32, h as f32);
            let scale = (max_img_w / w).min(max_img_h / h).min(1.0);
            ((w * scale).round().max(1.), (h * scale).round().max(1.))
        }
        _ => (max_img_w.min(520.), max_img_h.min(420.)),
    };
    let meta = match dims {
        Some((w, h)) if w > 0 && h > 0 => format!("{} · {w}×{h}", format_bytes(size_bytes)),
        _ => format_bytes(size_bytes),
    };
    let cache = decibell_common::shared_image_cache(cx);
    let close_backdrop = on_close.clone();
    let close_key = on_close.clone();
    let close_btn = on_close;
    let prev_key = on_prev.clone();
    let next_key = on_next.clone();
    let prev_btn = on_prev;
    let next_btn = on_next;

    decibell_ui::layer(
        5,
        gpui::anchored()
            .position_mode(gpui::AnchoredPositionMode::Window)
            .position(point(px(0.), px(0.)))
            .child(
                div()
                    .id("staged-preview-overlay")
                    .occlude()
                    .track_focus(focus)
                    .w(viewport.width)
                    .h(viewport.height)
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(gpui::black().opacity(0.80))
                    .on_key_down(move |e: &KeyDownEvent, window, cx| match e.keystroke.key.as_str() {
                        "escape" => {
                            cx.stop_propagation();
                            close_key(window, cx);
                        }
                        "left" => {
                            if let Some(prev) = &prev_key {
                                cx.stop_propagation();
                                prev(window, cx);
                            }
                        }
                        "right" => {
                            if let Some(next) = &next_key {
                                cx.stop_propagation();
                                next(window, cx);
                            }
                        }
                        _ => {}
                    })
                    .on_mouse_down(MouseButton::Left, move |_: &MouseDownEvent, window, cx| {
                        close_backdrop(window, cx);
                    })
                    .child(
                        div()
                            .id("staged-preview-card")
                            .occlude()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .min_w(px(360.))
                            .flex()
                            .flex_col()
                            .overflow_hidden()
                            .rounded(radius_xl)
                            .border_1()
                            .border_color(border)
                            .bg(bg_light)
                            .shadow(shadow)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded_t((radius_xl - px(1.)).max(px(0.)))
                                    .bg(bg_darkest)
                                    .p_4()
                                    .child(
                                        img(ImageSource::Image(image))
                                            .image_cache(&cache)
                                            .w(px(display_w))
                                            .h(px(display_h))
                                            .object_fit(ObjectFit::Contain),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_4()
                                    .border_t_1()
                                    .border_color(divider)
                                    .px_4()
                                    .py_3()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .flex_col()
                                            .gap_0p5()
                                            .child(Label::new(filename).size(13.5).weight(600.).color(bright).truncate())
                                            .child(Label::new(meta).size(11.5).color(secondary).truncate()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_none()
                                            .items_center()
                                            .gap_1p5()
                                            .when_some(position, |row, (idx, total)| {
                                                row.when_some(prev_btn, |row, prev| {
                                                    row.child(
                                                        div()
                                                            .id("staged-preview-prev")
                                                            .size_7()
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .rounded(radius_md)
                                                            .bg(bg_lighter)
                                                            .text_color(secondary)
                                                            .cursor_pointer()
                                                            .tooltip(title_tooltip("Previous image (←)"))
                                                            .hover(move |s| s.bg(surface_hover).text_color(bright))
                                                            .on_click(move |_, window, cx| prev(window, cx))
                                                            .child(Label::new("‹").size(15.).weight(600.)),
                                                    )
                                                })
                                                .child(
                                                    Label::new(format!("{} / {total}", idx + 1))
                                                        .font(FontRole::Mono)
                                                        .tabular()
                                                        .size(11.)
                                                        .color(secondary)
                                                        .nowrap(),
                                                )
                                                .when_some(next_btn, |row, next| {
                                                    row.child(
                                                        div()
                                                            .id("staged-preview-next")
                                                            .size_7()
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .rounded(radius_md)
                                                            .bg(bg_lighter)
                                                            .text_color(secondary)
                                                            .cursor_pointer()
                                                            .tooltip(title_tooltip("Next image (→)"))
                                                            .hover(move |s| s.bg(surface_hover).text_color(bright))
                                                            .on_click(move |_, window, cx| next(window, cx))
                                                            .child(Label::new("›").size(15.).weight(600.)),
                                                    )
                                                })
                                            })
                                            .child(
                                                div()
                                                    .id("staged-preview-remove")
                                                    .h_7()
                                                    .px_2p5()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1()
                                                    .rounded(radius_md)
                                                    .bg(bg_lighter)
                                                    .text_color(error_color)
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(error_color).text_color(gpui::white()))
                                                    .on_click(move |_, window, cx| on_remove(window, cx))
                                                    .child(Label::new("Remove").size(12.).weight(500.)),
                                            )
                                            .child(
                                                div()
                                                    .id("staged-preview-close")
                                                    .h_7()
                                                    .px_2p5()
                                                    .flex()
                                                    .items_center()
                                                    .rounded(radius_md)
                                                    .bg(bg_lighter)
                                                    .text_color(bright)
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(surface_hover))
                                                    .on_click(move |_, window, cx| close_btn(window, cx))
                                                    .child(Label::new("Close").size(12.).weight(500.)),
                                            ),
                                    ),
                            ),
                    ),
            ),
    )
    .into_any_element()
}

/// SlowmodeIndicator's `short`: "30s", "1m 30s", "2h".
pub fn slowmode_short(total: u32) -> String {
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    let parts: Vec<String> = [(h, "h"), (m, "m"), (s, "s")].iter().filter(|(n, _)| *n > 0).map(|(n, unit)| format!("{n}{unit}")).collect();
    if parts.is_empty() { "0s".into() } else { parts.join(" ") }
}

/// `spoken`: "24 seconds", "1 minute 30 seconds".
pub fn slowmode_spoken(total: u32) -> String {
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    let part = |n: u32, unit: &str| if n > 0 { format!("{n} {unit}{}", if n == 1 { "" } else { "s" }) } else { String::new() };
    let parts: Vec<String> = [part(h, "hour"), part(m, "minute"), part(s, "second")].into_iter().filter(|p| !p.is_empty()).collect();
    if parts.is_empty() { "0 seconds".into() } else { parts.join(" ") }
}

/// `clock`: "0:24", "4:59", "1:05:00".
pub fn slowmode_clock(total: u32) -> String {
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

/// `barNudge` (0.36 s `ease`): translateX 0 → −6 → 5 → −3 → 2 → 0 at 0/20/40/60/80/100 %.
fn nudge_x(t: f32) -> f32 {
    let keys = [(0., 0.), (0.2, -6.), (0.4, 5.), (0.6, -3.), (0.8, 2.), (1., 0.)];
    for pair in keys.windows(2) {
        let ((t0, x0), (t1, x1)) = (pair[0], pair[1]);
        if t <= t1 {
            // CSS applies the timing function per keyframe interval.
            let local = ((t - t0) / (t1 - t0)).clamp(0., 1.);
            let eased = CubicBezier::new(0.25, 0.1, 0.25, 1.).y(local as f64) as f32;
            return x0 + (x1 - x0) * eased;
        }
    }
    0.
}

/// `SlowmodeIndicator`: the interval while you may post, a countdown after each message;
/// `nudge` > 0 shakes it (a send held back), keyed so each new nudge shakes once.
pub fn slowmode_pill(interval: u32, remaining: u32, nudge: u32, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let waiting = remaining > 0;
    let label = if waiting {
        format!("Slowmode: you can send again in {}.", slowmode_spoken(remaining))
    } else {
        format!("Slowmode: one message every {}.", slowmode_spoken(interval))
    };
    let color = if waiting { theme.color_accent_bright } else { theme.color_text_muted };
    let pill = div()
        .id("slowmode")
        .relative()
        .h(px(BUTTON))
        .flex_none()
        .flex()
        .items_center()
        .gap_1p5()
        .px_2()
        .rounded(theme.radius_md)
        .when(waiting, |this| this.bg(theme.color_accent_soft))
        .tooltip(title_tooltip(label))
        .child(Icon::new(IconName::SettingsHourglass).size(px(14.)).color(color))
        .child(Label::new(if waiting { slowmode_clock(remaining) } else { slowmode_short(interval) }).tabular().size(12.).weight(600.).color(color).nowrap());
    if nudge == 0 {
        return pill.into_any_element();
    }
    pill.with_animation(("slowmode-nudge", nudge as usize), Animation::new(Duration::from_millis(360)), |this, t| this.left(px(nudge_x(t))))
        .into_any_element()
}

/// The send button (`SendButton` / `DmSendButton`): 34 px, the paper plane; disabled without
/// anything to send (`disabled:bg-surface-active disabled:text-text-muted`), "held" during a
/// slowmode wait (looks off but takes the click, which shakes the pill).
pub fn send_button(enabled: bool, held: bool, dm: bool, cx: &App) -> Stateful<Div> {
    let theme = cx.theme();
    let off = !enabled || held;
    let (bg, fg) = if off { (theme.color_surface_active, theme.color_text_muted) } else { (theme.color_accent, theme.color_on_accent) };
    let hover = theme.color_accent_hover;
    let button = div()
        .id("send")
        .size(px(BUTTON))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(if dm { theme.radius_sm } else { theme.radius_md })
        .bg(bg)
        .when(!off, |this| this.cursor_pointer().hover(move |s| s.bg(hover)))
        .when(off && !dm, |this| this.cursor(gpui::CursorStyle::OperationNotAllowed))
        .when(dm && !enabled, |this| this.cursor(gpui::CursorStyle::OperationNotAllowed))
        .when(dm && enabled, |this| this.cursor_pointer())
        .child(Icon::new(IconName::ComposerSend).size(px(16.)).color(fg));
    if dm {
        button
    } else {
        button.tooltip(title_tooltip(if held { "Slowmode is on" } else { "Send" }))
    }
}

/// The drop overlay over the card while a file is dragged directly over it.
pub fn drop_overlay(target_name: &str, is_dm: bool, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let accent = theme.color_accent;
    let soft = theme.color_accent_soft;
    let top = Hsla { a: soft.a * 0.72, ..soft };
    let bottom = Hsla { a: soft.a * 0.36, ..soft };
    let label = if is_dm {
        format!("Drop to send to @{target_name} (P2P)")
    } else {
        format!("Drop to upload to #{target_name}")
    };
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(theme.radius_lg)
        .bg(gpui::linear_gradient(180., gpui::linear_color_stop(top, 0.), gpui::linear_color_stop(bottom, 1.)))
        .shadow(vec![BoxShadow {
            color: accent.opacity(0.28),
            offset: point(px(0.), px(0.)),
            blur_radius: px(10.),
            spread_radius: px(0.),
            inset: true,
        }])
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(8.))
                .bottom(px(8.))
                .w(px(2.))
                .rounded_full()
                .bg(accent),
        )
        .child(Icon::new(IconName::ComposerUpload).size(px(20.)).color(theme.color_accent_bright))
        .child(Label::new(label).size(13.).weight(600.).color(theme.color_accent_bright).nowrap())
        .into_any_element()
}

/// Contained breathing drop-target highlight for the composer card (matches the channel sidebar's
/// `drop_pulse`): crisp 1 px accent border, breathing 2 px left accent rail, subtle left-to-right
/// ambient sheen, and inset-only glow so surrounding chat rows stay crisp and unobstructed.
pub fn drop_pulse(cx: &App) -> AnyElement {
    let theme = cx.theme();
    let accent = theme.color_accent;
    div()
        .absolute()
        .inset_0()
        .rounded(theme.radius_lg)
        .border_1()
        .border_color(accent.opacity(0.6))
        .bg(gpui::linear_gradient(
            90.,
            gpui::linear_color_stop(accent.opacity(0.14), 0.),
            gpui::linear_color_stop(accent.opacity(0.02), 1.),
        ))
        .shadow(vec![BoxShadow {
            color: accent.opacity(0.24),
            offset: point(px(0.), px(0.)),
            blur_radius: px(8.),
            spread_radius: px(0.),
            inset: true,
        }])
        .child(
            div()
                .absolute()
                .left_0()
                .top(px(8.))
                .bottom(px(8.))
                .w(px(2.))
                .rounded_full()
                .bg(accent),
        )
        .with_animation(
            "drop-pulse",
            Animation::new(Duration::from_millis(1800)).repeat(),
            |this, delta| {
                let half = if delta < 0.5 { delta * 2. } else { (1. - delta) * 2. };
                this.opacity(0.42 + 0.58 * decibell_ui::motion::EASE_IN_OUT.y(half as f64) as f32)
            },
        )
        .into_any_element()
}

/// Live inline markdown colorizer for the composer and inline message editor: styles `*italic*`,
/// `**bold**`, `__underline__`, `~~strikethrough~~`, `||spoiler||`, and `` `inline code` `` directly
/// inside the input field while dimming their syntax markers (leaving code blocks and math for the
/// preview strip).
pub fn markdown_colorizer(cx: &mut App) -> Colorizer {
    let engine = Engine::global(cx);
    markdown_colorizer_with_mentions(&engine, None, cx)
}

pub fn markdown_colorizer_for_composer(
    resolved_mentions: std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, String>>>,
    cx: &mut App,
) -> Colorizer {
    let engine = Engine::global(cx);
    markdown_colorizer_with_mentions(&engine, Some(resolved_mentions), cx)
}

pub fn markdown_colorizer_with(engine: &Engine, cx: &App) -> Colorizer {
    markdown_colorizer_with_mentions(engine, None, cx)
}

fn markdown_colorizer_with_mentions(
    engine: &Engine,
    resolved_mentions: Option<std::rc::Rc<std::cell::RefCell<std::collections::HashMap<String, String>>>>,
    cx: &App,
) -> Colorizer {
    let theme = cx.theme();
    let body_size = decibell_chat::style::chat_body_size(theme);
    let leading = theme.palette.t_lh_body;
    let tracking = theme.palette.t_ls_body * 16.;
    let sans = theme.font(FontRole::Sans);
    let mono = theme.font(FontRole::Mono);

    let face_regular = engine.face(&FontSpec { family: sans.clone(), weight: 400, italic: false });
    let face_bold = engine.face(&FontSpec { family: sans.clone(), weight: 700, italic: false });
    let face_italic = engine.face(&FontSpec { family: sans.clone(), weight: 400, italic: true });
    let face_bold_italic = engine.face(&FontSpec { family: sans, weight: 700, italic: true });
    let face_mono = engine.face(&FontSpec { family: mono, weight: 400, italic: false });

    let mut base = TextStyle::new(face_regular, body_size, theme.color_text_primary);
    base.line_height = LineHeight::Factor(leading);
    base.letter_spacing = tracking;

    let marker_style = TextStyle {
        color: theme.color_text_muted,
        ..base
    };
    let spoiler_bg = if theme.color_bg_mid.l < 0.5 {
        Hsla { a: 0.14, ..theme.color_text_primary }
    } else {
        Hsla { a: 0.10, ..theme.color_text_primary }
    };
    let spoiler_chip = Chip {
        background: spoiler_bg,
        radius: f32::from(theme.radius_sm).max(4.),
        pad_x: 0.,
        pad_y: 1.5,
    };
    let code_chip = Chip {
        background: decibell_ui::hsla(theme.style.code_block_bg),
        radius: f32::from(theme.radius_sm),
        pad_x: 0.,
        pad_y: 1.5,
    };
    let mention_style = TextStyle {
        color: theme.color_accent_bright,
        chip: Some(Chip {
            background: Hsla { a: 0.16, ..theme.color_accent },
            radius: f32::from(theme.radius_sm).max(4.),
            pad_x: 0.,
            pad_y: 1.5,
        }),
        ..base
    };

    Rc::new(move |text: &str| {
        if text.is_empty() || !text.bytes().any(|b| matches!(b, b'*' | b'_' | b'~' | b'|' | b'`' | b'\\' | b'@')) {
            return Vec::new();
        }
        let doc = decibell_richtext::parse(text, &decibell_richtext::ParseOptions::default());
        if doc.is_plain() && !text.as_bytes().contains(&b'@') {
            return Vec::new();
        }

        let is_block_or_math = |kind: decibell_richtext::SpanKind| {
            matches!(
                kind,
                decibell_richtext::SpanKind::CodeBlock { .. }
                    | decibell_richtext::SpanKind::Math
                    | decibell_richtext::SpanKind::DisplayMath
            )
        };

        let mut out: Vec<(std::ops::Range<usize>, TextStyle)> = Vec::new();
        let push_gap = |out: &mut Vec<(std::ops::Range<usize>, TextStyle)>,
                        gap_start: usize,
                        gap_end: usize,
                        prev_sp: Option<u16>,
                        next_sp: Option<u16>,
                        allow: bool| {
            if !allow || gap_start >= gap_end {
                return;
            }
            let slice = &text[gap_start..gap_end];
            if slice.contains('\n') {
                return;
            }
            let spoiler_marker = TextStyle { chip: Some(spoiler_chip), ..marker_style };
            if prev_sp.is_some() && prev_sp == next_sp {
                out.push((gap_start..gap_end, spoiler_marker));
                return;
            }
            // Split gaps bordering a spoiler so `||` markers share the spoiler pill background.
            let mut pos = gap_start;
            if prev_sp.is_some()
                && let Some(rel) = text[pos..gap_end].find("||")
            {
                let close_end = pos + rel + 2;
                out.push((pos..close_end, spoiler_marker));
                pos = close_end;
            }
            if pos < gap_end {
                if next_sp.is_some()
                    && let Some(rel) = text[pos..gap_end].rfind("||")
                {
                    let open_start = pos + rel;
                    if pos < open_start {
                        out.push((pos..open_start, marker_style));
                    }
                    out.push((open_start..gap_end, spoiler_marker));
                } else {
                    out.push((pos..gap_end, marker_style));
                }
            }
        };

        let mut cursor = 0usize;
        let mut prev_sp: Option<u16> = None;
        let mut prev_block_or_math = false;

        for (index, span) in doc.spans().iter().enumerate() {
            let start = (span.src.start as usize).min(text.len());
            let end = (span.src.end as usize).min(text.len());
            if start >= end || end <= cursor {
                continue;
            }
            let start = start.max(cursor);
            let cur_sp = doc.spoiler_group(index);
            let cur_block_or_math = is_block_or_math(span.kind);

            push_gap(&mut out, cursor, start, prev_sp, cur_sp, !prev_block_or_math && !cur_block_or_math);

            if matches!(span.kind, decibell_richtext::SpanKind::Mention(_)) {
                out.push((start..end, mention_style));
            } else if !cur_block_or_math && span.style != decibell_richtext::Style::NONE {
                let code = span.style.is_code();
                let bold = span.style.is_bold();
                let italic = span.style.is_italic();
                let face = if code {
                    face_mono
                } else if bold && italic {
                    face_bold_italic
                } else if bold {
                    face_bold
                } else if italic {
                    face_italic
                } else {
                    face_regular
                };
                let mut st = TextStyle {
                    face,
                    size: if code { base.size * 0.9 } else { base.size },
                    underline: span.style.is_underline(),
                    strikethrough: span.style.is_strike(),
                    ..base
                };
                if span.style.is_spoiler() {
                    st.chip = Some(spoiler_chip);
                } else if code {
                    st.chip = Some(code_chip);
                }
                out.push((start..end, st));
            }

            cursor = end;
            prev_sp = cur_sp;
            prev_block_or_math = cur_block_or_math;
        }

        push_gap(&mut out, cursor, text.len(), prev_sp, None, !prev_block_or_math);

        if let Some(mentions) = &resolved_mentions {
            let map = mentions.borrow();
            let resolved = crate::mentions::find_resolved_mention_ranges(text, &map);
            if !resolved.is_empty() {
                let mut added = false;
                for (range, _) in resolved {
                    // Don't overlap existing inline-code / mention / styled spans.
                    if !out.iter().any(|(existing, _)| existing.start < range.end && range.start < existing.end) {
                        out.push((range, mention_style));
                        added = true;
                    }
                }
                if added {
                    out.sort_by_key(|(r, _)| r.start);
                }
            }
        }
        out
    })
}

/// Handles `Ctrl+B` (bold), `Ctrl+I` (italic), and `Ctrl+U` (underline) when `input` has a
/// non-empty selection. Returns `true` if handled.
pub fn handle_format_shortcut(event: &KeyDownEvent, input: &Entity<InputState>, cx: &mut App) -> bool {
    let m = event.keystroke.modifiers;
    let primary = if cfg!(target_os = "macos") {
        m.platform && !m.control && !m.alt
    } else {
        m.control && !m.platform && !m.alt
    };
    if !primary || m.shift {
        return false;
    }
    let format = match event.keystroke.key.as_str() {
        "b" => InlineFormat::Bold,
        "i" => InlineFormat::Italic,
        "u" => InlineFormat::Underline,
        _ => return false,
    };
    let has_selection = input
        .read(cx)
        .selected_text()
        .is_some_and(|s| !s.trim().is_empty());
    if !has_selection {
        return false;
    }
    input.update(cx, |state, cx| state.toggle_format_selection(format, cx))
}

/// Floating inline-formatting toolbar (`Bold`, `Italic`, `Underline`, `Strikethrough`, `Spoiler`)
/// anchored directly above a non-empty text selection in `input` (composer or inline editor).
/// Hidden while dragging, composing IME preedit, blurred, or when only whitespace is selected.
pub fn selection_format_bar(input: &Entity<InputState>, id: &'static str, window: &Window, cx: &App) -> Option<AnyElement> {
    let state = input.read(cx);
    if !state.focus_handle(cx).is_focused(window) || state.is_dragging() || state.is_composing() {
        return None;
    }
    let selected = state.selected_text()?;
    if selected.trim().is_empty() {
        return None;
    }
    let sel = state.selection_bounds()?;
    let active_bold = state.selection_has_format(InlineFormat::Bold);
    let active_italic = state.selection_has_format(InlineFormat::Italic);
    let active_underline = state.selection_has_format(InlineFormat::Underline);
    let active_strike = state.selection_has_format(InlineFormat::Strikethrough);
    let active_spoiler = state.selection_has_format(InlineFormat::Spoiler);

    const BAR_H: f32 = 32.;
    const BTN: f32 = 26.;
    const GAP: f32 = 6.;
    // 5 buttons (26 px each) + 4 gaps (2 px) + divider (5 px) + padding (8 px).
    const EST_W: f32 = 151.;
    let vp = window.viewport_size();
    let center_x = f32::from(sel.left() + sel.size.width / 2.);
    let x = (center_x - EST_W / 2.).clamp(8., (f32::from(vp.width) - EST_W - 8.).max(8.));
    let y = (f32::from(sel.top()) - BAR_H - GAP).max(8.);

    let theme = cx.theme();
    let bg = theme.color_bg_lighter;
    let hover_bg = theme.color_surface_hover;
    let border = theme.color_border;
    let divider = theme.color_border_divider;
    let accent_soft = theme.color_accent_soft;
    let accent_bright = theme.color_accent_bright;
    let text_primary = theme.color_text_primary;
    let radius_md = theme.radius_md;
    let radius_sm = theme.radius_sm;
    let shadow = theme.shadow_float.clone();

    let fmt_btn = |suffix: &'static str, fmt: InlineFormat, active: bool, tip: &'static str, content: AnyElement| {
        let input = input.clone();
        div()
            .id(ElementId::Name(format!("{id}-{suffix}").into()))
            .size(px(BTN))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(radius_sm)
            .when(active, |d| d.bg(accent_soft))
            .cursor_pointer()
            .hover(move |s| s.bg(if active { accent_soft } else { hover_bg }))
            .tooltip(title_tooltip(tip))
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                cx.stop_propagation();
                window.prevent_default();
                let _ = input.update(cx, |state, cx| {
                    state.toggle_format_selection(fmt, cx);
                });
            })
            .child(content)
    };

    let color_of = |active: bool| if active { accent_bright } else { text_primary };
    let bold_glyph = Label::new("B").size(13.).weight(700.).color(color_of(active_bold)).nowrap().into_any_element();
    let italic_glyph = Label::new("I").size(13.).weight(500.).italic().color(color_of(active_italic)).nowrap().into_any_element();
    let underline_glyph = Label::new("U").size(13.).weight(500.).underline().color(color_of(active_underline)).nowrap().into_any_element();
    let strike_glyph = Label::new("S").size(13.).weight(500.).strikethrough().color(color_of(active_strike)).nowrap().into_any_element();
    let spoiler_glyph = Icon::new(if active_spoiler { IconName::StageEyeOff } else { IconName::StageEye })
        .size(px(14.))
        .color(color_of(active_spoiler))
        .into_any_element();

    let bar = div()
        .id(id)
        .h(px(BAR_H))
        .px_1()
        .flex()
        .items_center()
        .gap_0p5()
        .rounded(radius_md)
        .border_1()
        .border_color(border)
        .bg(bg)
        .shadow(shadow)
        .child(fmt_btn("bold", InlineFormat::Bold, active_bold, if active_bold { "Remove bold (Ctrl+B)" } else { "Bold (Ctrl+B)" }, bold_glyph))
        .child(fmt_btn("italic", InlineFormat::Italic, active_italic, if active_italic { "Remove italic (Ctrl+I)" } else { "Italic (Ctrl+I)" }, italic_glyph))
        .child(fmt_btn("underline", InlineFormat::Underline, active_underline, if active_underline { "Remove underline (Ctrl+U)" } else { "Underline (Ctrl+U)" }, underline_glyph))
        .child(fmt_btn("strike", InlineFormat::Strikethrough, active_strike, if active_strike { "Remove strikethrough" } else { "Strikethrough" }, strike_glyph))
        .child(div().w(px(1.)).h(px(16.)).mx(px(2.)).bg(divider))
        .child(fmt_btn(
            "spoiler",
            InlineFormat::Spoiler,
            active_spoiler,
            if active_spoiler { "Remove spoiler" } else { "Mark as spoiler" },
            spoiler_glyph,
        ));

    Some(
        decibell_ui::layer(
            4,
            gpui::anchored()
                .position_mode(gpui::AnchoredPositionMode::Window)
                .position(point(px(x), px(y)))
                .child(bar),
        )
        .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SlowmodeIndicator's three formats.
    #[test]
    fn slowmode_labels_read_as_the_renderers() {
        assert_eq!(slowmode_short(30), "30s");
        assert_eq!(slowmode_short(90), "1m 30s");
        assert_eq!(slowmode_short(7200), "2h");
        assert_eq!(slowmode_short(0), "0s");
        assert_eq!(slowmode_spoken(1), "1 second");
        assert_eq!(slowmode_spoken(90), "1 minute 30 seconds");
        assert_eq!(slowmode_spoken(3601), "1 hour 1 second");
        assert_eq!(slowmode_clock(24), "0:24");
        assert_eq!(slowmode_clock(299), "4:59");
        assert_eq!(slowmode_clock(3900), "1:05:00");
    }

    /// The reply bar's label for a parent with attachments only.
    #[test]
    fn attachment_only_parents_are_named_by_kind() {
        assert_eq!(kinds_label(&[AttachmentKind::Image]), "Image");
        assert_eq!(kinds_label(&[AttachmentKind::Video, AttachmentKind::Video]), "2 Videos");
        assert_eq!(kinds_label(&[AttachmentKind::Document, AttachmentKind::Image, AttachmentKind::Audio]), "3 Attachments");
        assert_eq!(kinds_glyph(&[AttachmentKind::Audio, AttachmentKind::Image]), IconName::ChatKindMixed);
    }

    /// barNudge's keyframes: at rest at both ends, −6 px a fifth of the way in.
    #[test]
    fn the_nudge_shakes_and_settles() {
        assert_eq!(nudge_x(0.), 0.);
        assert!((nudge_x(0.2) + 6.).abs() < 1e-4);
        assert!((nudge_x(0.4) - 5.).abs() < 1e-4);
        assert_eq!(nudge_x(1.), 0.);
    }

    #[test]
    fn attachment_meta_formats_cleanly() {
        assert_eq!(format_bytes(428), "428 B");
        assert_eq!(format_bytes(184 * 1024), "184 KB");
        assert_eq!(format_bytes(2_516_582), "2.4 MB");
        assert_eq!(format_duration_ms(0), None);
        assert_eq!(format_duration_ms(42_000).as_deref(), Some("0:42"));
        assert_eq!(format_duration_ms(3_912_000).as_deref(), Some("1:05:12"));
        assert_eq!(file_ext("report.pdf").as_deref(), Some("PDF"));
        assert_eq!(file_ext("no_extension"), None);
    }
}
