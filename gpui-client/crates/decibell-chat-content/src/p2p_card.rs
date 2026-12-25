//! Inline Direct P2P file/folder transfer card for the DM message timeline.
//!
//! Styled directly after `document_card` (`attachments.rs`), `InflightSlot` (`inflight.rs`),
//! `audio_card`, and `banner.rs`: `max-w-[400px]`, `rounded-[10px]`, flat `1 px` `color_border`
//! on `color_bg_light`, a `36×36 px` extension/folder/lock tile on `color_bg_secondary`, a flush
//! `2 px` bottom progress rail, and cool monochrome controls (accent `#74ade8` in Pure Black,
//! zero orange/amber tones).

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::Duration;

use decibell_chat::SlotSpace;
use decibell_model::live::transfers::{
    P2pReceiptOutcome, P2pTransferDirection, P2pTransferReceipt, P2pTransferSnapshot, P2pTransferState, format_eta,
    format_progress, format_size, format_speed,
};
use decibell_model::stores::settings::TimeFormat;
use decibell_model::{Model, actions};
use decibell_text::Wrapping;
use decibell_ui::{ActiveTheme as _, Icon, IconName, Label as UiLabel, title_tooltip};
use gpui::{Animation, AnimationExt as _, AnyElement, App, Hsla, MouseButton, SharedString, div, prelude::*, px};

use crate::attachments::{ext_color, file_ext};
use crate::style::{ContentStyle, label, label_in};

/// Matches `document_card`, `audio_card`, and `InflightSlot` (`max-w-[400px]`).
const MAX_W: f32 = 400.;
/// Fixed heights of optional sub-sections so `card_height` and painting agree to the pixel.
const FOLDER_ROW_H: f32 = 18.;
const FOLDER_ROW_GAP: f32 = 4.;
const FOLDER_PAD_Y: f32 = 16.;
const FOOTER_H: f32 = 41.; // 1 px top divider + 16 px vertical padding + 24 px compact buttons
const RAIL_H: f32 = 2.;
const COLLAPSED_PREVIEW: usize = 2;
const EXPANDED_PREVIEW: usize = 6;

/// Height-affecting shape of a P2P transfer card; when this changes, `InflightSlot` calls
/// `decibell_chat::invalidate_slots` to re-measure the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardShape {
    pub state: P2pTransferState,
    pub resumable: bool,
    pub has_folder_preview: bool,
    pub preview_len: usize,
}

impl CardShape {
    pub(crate) fn of(p: &P2pTransferSnapshot) -> Self {
        Self {
            state: p.state,
            resumable: p.resumable,
            has_folder_preview: show_folder_drawer(p),
            preview_len: p.preview_items.len().min(EXPANDED_PREVIEW),
        }
    }
}

fn show_folder_drawer(p: &P2pTransferSnapshot) -> bool {
    p.direction == P2pTransferDirection::Receive
        && p.state == P2pTransferState::Offered
        && p.is_folder
        && !p.preview_items.is_empty()
}

fn show_footer(p: &P2pTransferSnapshot) -> bool {
    (p.direction == P2pTransferDirection::Receive && p.state == P2pTransferState::Offered)
        || (p.state == P2pTransferState::Failed && p.resumable)
}

fn show_rail(p: &P2pTransferSnapshot) -> bool {
    matches!(
        p.state,
        P2pTransferState::Preparing
            | P2pTransferState::Connecting
            | P2pTransferState::Active
            | P2pTransferState::Paused
            | P2pTransferState::Reconnecting
    ) || (p.direction == P2pTransferDirection::Send && p.state == P2pTransferState::Offered)
        || (p.state == P2pTransferState::Failed && p.resumable)
}

fn folder_drawer_height(p: &P2pTransferSnapshot, expanded: bool) -> f32 {
    if !show_folder_drawer(p) {
        return 0.;
    }
    let cap = if expanded { EXPANDED_PREVIEW } else { COLLAPSED_PREVIEW };
    let shown = p.preview_items.len().min(cap);
    let has_toggle = p.preview_items.len() > COLLAPSED_PREVIEW || p.file_count as usize > shown;
    let rows = shown + usize::from(has_toggle);
    if rows == 0 {
        return 0.;
    }
    1. + FOLDER_PAD_Y + rows as f32 * FOLDER_ROW_H + (rows.saturating_sub(1)) as f32 * FOLDER_ROW_GAP
}

/// Exact pixel height of the inline P2P transfer card (excluding outer slot top margin).
pub(crate) fn card_height(p: &P2pTransferSnapshot, expanded: bool, style: &ContentStyle) -> f32 {
    let text_h = style.line(&style.file_name) + style.line(&style.upload_status);
    let top_row = 20. + text_h.max(36.);
    let drawer = folder_drawer_height(p, expanded);
    let footer = if show_footer(p) { FOOTER_H } else { 0. };
    let rail = if show_rail(p) { RAIL_H } else { 0. };
    // 2 px outer top+bottom border + top row + optional sections
    2. + top_row + drawer + footer + rail
}

fn pct_of(p: &P2pTransferSnapshot) -> u32 {
    if p.total_bytes > 0 {
        ((p.transferred_bytes as f64 / p.total_bytes as f64) * 100.).round().clamp(0., 100.) as u32
    } else {
        0
    }
}

fn fraction_of(p: &P2pTransferSnapshot) -> f32 {
    if p.total_bytes > 0 {
        (p.transferred_bytes as f64 / p.total_bytes as f64).clamp(0., 1.) as f32
    } else {
        0.
    }
}

fn peer_label(p: &P2pTransferSnapshot, cx: &App) -> SharedString {
    let fallback: SharedString = p.peer_name.clone().into();
    cx.try_global::<Model>().map_or(fallback.clone(), |m| m.name_of(p.peer_uid, &fallback, cx))
}

fn subtitle_of(p: &P2pTransferSnapshot, peer: &str, cx: &App) -> (String, Hsla, bool) {
    let theme = cx.theme();
    let muted = theme.color_text_muted;
    let secondary = theme.color_text_secondary;
    let error = theme.color_error;
    let size = format_size(p.total_bytes);
    let path_label = match p.path_kind.as_deref() {
        Some("LAN") => "P2P LAN",
        _ => "Direct P2P",
    };

    match p.state {
        P2pTransferState::Preparing => (format!("Preparing · {size}"), muted, false),
        P2pTransferState::Offered => match p.direction {
            P2pTransferDirection::Send => (format!("Waiting for {peer} · {size}"), muted, false),
            P2pTransferDirection::Receive => {
                let mut parts = vec![size];
                if p.is_folder && p.file_count > 1 {
                    parts.push(format!("{} files", p.file_count));
                }
                parts.push("Direct P2P".to_string());
                if !p.verified {
                    parts.push("Unverified".to_string());
                }
                (parts.join(" · "), muted, p.verified)
            }
        },
        P2pTransferState::Connecting => ("Connecting P2P…".to_string(), muted, false),
        P2pTransferState::Active => {
            let mut parts = vec![format_progress(p.transferred_bytes, p.total_bytes)];
            if p.speed_bps > 0. {
                parts.push(format_speed(p.speed_bps));
            }
            let eta = format_eta(p.eta_s);
            if !eta.is_empty() {
                parts.push(eta);
            }
            if p.path_kind.as_deref() == Some("LAN") {
                parts.push("LAN".to_string());
            }
            (parts.join(" · "), muted, false)
        }
        P2pTransferState::Paused => {
            let lead = if p.paused_by_peer { format!("Paused by {peer}") } else { "Paused".to_string() };
            (format!("{lead} · {}", format_progress(p.transferred_bytes, p.total_bytes)), muted, false)
        }
        P2pTransferState::Reconnecting => {
            let head = if p.retry_attempt > 0 && p.max_retries > 0 {
                format!("Reconnecting ({}/{})", p.retry_attempt, p.max_retries)
            } else {
                "Reconnecting".to_string()
            };
            let text = if p.transferred_bytes > 0 {
                format!("{head} · {}", format_progress(p.transferred_bytes, p.total_bytes))
            } else {
                format!("{head}…")
            };
            (text, secondary, false)
        }
        P2pTransferState::Done => {
            let mut parts = vec![size, path_label.to_string()];
            if p.is_folder && p.file_count > 1 {
                parts.insert(1, format!("{} files", p.file_count));
            }
            (parts.join(" · "), muted, p.verified)
        }
        P2pTransferState::Declined => {
            let text = match p.direction {
                P2pTransferDirection::Send => format!("Declined by {peer}"),
                P2pTransferDirection::Receive => "Declined".to_string(),
            };
            (text, muted, false)
        }
        P2pTransferState::Cancelled => (p.error.clone().unwrap_or_else(|| "Cancelled".to_string()), muted, false),
        P2pTransferState::Failed if p.resumable => {
            let lead = p.error.clone().unwrap_or_else(|| "Connection interrupted".to_string());
            let text = if p.transferred_bytes > 0 {
                format!("{lead} · {}", format_progress(p.transferred_bytes, p.total_bytes))
            } else {
                lead
            };
            (text, error, false)
        }
        P2pTransferState::Failed => (p.error.clone().unwrap_or_else(|| "Transfer unavailable".to_string()), muted, false),
    }
}

fn ghost_icon_btn(
    id: SharedString,
    icon: IconName,
    tooltip: &'static str,
    danger: bool,
    on_click: impl Fn(&mut App) + 'static,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let muted = theme.color_text_muted;
    let hover_fg = if danger { theme.color_error } else { theme.color_text_primary };
    let hover_bg = theme.color_surface_hover;
    let group: SharedString = format!("{id}-g").into();
    div()
        .id(id)
        .group(group.clone())
        .size(px(26.))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(title_tooltip(tooltip))
        .child(Icon::new(icon).size(px(14.)).color(muted).group_hover(group, hover_fg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            on_click(cx);
        })
        .into_any_element()
}

fn open_completed(p: &P2pTransferSnapshot, cx: &mut App) {
    let Some(dest) = p.dest_path.as_deref() else { return };
    let path = std::path::PathBuf::from(dest);
    if !p.is_folder && decibell_attachments::names::is_risky_file(&p.display_name) {
        crate::transfers::show_p2p_in_folder(&path, cx);
        if let Some(model) = cx.try_global::<Model>().cloned() {
            model.toasts.update(cx, |t, cx| {
                t.push(
                    decibell_model::stores::toasts::Severity::Info,
                    "Executable revealed in folder",
                    Some(format!("{} was revealed in your folder instead of launching directly.", p.display_name).into()),
                    Some(Duration::from_secs(6)),
                    None,
                    cx,
                );
            });
        }
    } else {
        crate::transfers::open_p2p_path(&path, cx);
    }
}

/// Render the inline DM P2P transfer card.
pub(crate) fn render_card(
    p: &P2pTransferSnapshot,
    space: SlotSpace,
    style: &Rc<ContentStyle>,
    expanded_folders: &Rc<RefCell<HashSet<String>>>,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let (bg, secondary, border, divider, accent, accent_hover, on_accent, muted, text_secondary, text_primary, error, surface_hover) = (
        theme.color_bg_light,
        theme.color_bg_secondary,
        theme.color_border,
        theme.color_border_divider,
        theme.color_accent,
        theme.color_accent_hover,
        theme.color_on_accent,
        theme.color_text_muted,
        theme.color_text_secondary,
        theme.color_text_primary,
        theme.color_error,
        theme.color_surface_hover,
    );
    let reduce_motion = cx.reduce_motion();
    let tid = p.transfer_id.clone();
    let peer = peer_label(p, cx);
    let expanded = expanded_folders.borrow().contains(&tid);
    let width = space.width.min(MAX_W);
    let height = card_height(p, expanded, style);

    // 1. Left 36x36 identity tile (matches document_card & inflight.rs)
    let tile: AnyElement = if p.state == P2pTransferState::Failed && !p.resumable {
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
            .child(Icon::new(IconName::ChatLock).size(px(15.)).color(muted))
            .into_any_element()
    } else if p.is_folder {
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
            .child(Icon::new(IconName::TransfersFolder).size(px(17.)).color(text_secondary))
            .into_any_element()
    } else if let Some(ext) = file_ext(&p.display_name) {
        let tint = ext_color(&ext, theme);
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
            .child(label_in(ext, &style.ext_badge, Wrapping::NOWRAP, tint))
            .into_any_element()
    } else {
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
            .child(Icon::new(IconName::TransfersKindDocument).size(px(17.)).color(text_secondary))
            .into_any_element()
    };

    // 2. Title + calm metadata line
    let struck = matches!(p.state, P2pTransferState::Cancelled | P2pTransferState::Declined);
    let mut title_style = style.file_name.clone();
    if struck {
        title_style.color = muted;
        title_style.strikethrough = true;
    }
    let (sub_text, sub_color, show_verified_shield) = subtitle_of(p, &peer, cx);
    let subtitle_el: AnyElement = if show_verified_shield {
        div()
            .flex()
            .items_center()
            .gap(px(4.))
            .min_w_0()
            .child(div().min_w_0().child(label_in(sub_text, &style.upload_status, Wrapping::TRUNCATE, sub_color)))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(label_in("·", &style.upload_status, Wrapping::NOWRAP, sub_color))
                    .child(Icon::new(IconName::SettingsShield).size(px(11.)).color(sub_color))
                    .child(label_in("Verified", &style.upload_status, Wrapping::NOWRAP, sub_color)),
            )
            .into_any_element()
    } else {
        label_in(sub_text, &style.upload_status, Wrapping::TRUNCATE, sub_color).into_any_element()
    };

    // 3. Right control cluster (tabular pct / check + vertical hairline + 26px ghost icons)
    let pct = pct_of(p);
    let right_cluster: Option<AnyElement> = match p.state {
        P2pTransferState::Preparing | P2pTransferState::Connecting => {
            let cancel_id = tid.clone();
            Some(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(8.))
                    .border_l_1()
                    .border_color(divider)
                    .child(ghost_icon_btn(
                        format!("p2p-cancel-{tid}").into(),
                        IconName::TransfersClose,
                        "Cancel",
                        true,
                        move |cx| actions::p2p_transfer::cancel(cancel_id.clone(), cx),
                        cx,
                    ))
                    .into_any_element(),
            )
        }
        P2pTransferState::Offered if p.direction == P2pTransferDirection::Send => {
            let cancel_id = tid.clone();
            Some(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .pl(px(8.))
                    .border_l_1()
                    .border_color(divider)
                    .child(ghost_icon_btn(
                        format!("p2p-cancel-{tid}").into(),
                        IconName::TransfersClose,
                        "Cancel offer",
                        true,
                        move |cx| actions::p2p_transfer::cancel(cancel_id.clone(), cx),
                        cx,
                    ))
                    .into_any_element(),
            )
        }
        P2pTransferState::Active => {
            let (pause_id, cancel_id) = (tid.clone(), tid.clone());
            Some(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(label_in(format!("{pct}%"), &style.upload_status, Wrapping::NOWRAP, accent))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .pl(px(8.))
                            .border_l_1()
                            .border_color(divider)
                            .child(ghost_icon_btn(
                                format!("p2p-pause-{tid}").into(),
                                IconName::TransfersPause,
                                "Pause",
                                false,
                                move |cx| actions::p2p_transfer::pause(pause_id.clone(), cx),
                                cx,
                            ))
                            .child(ghost_icon_btn(
                                format!("p2p-cancel-{tid}").into(),
                                IconName::TransfersClose,
                                "Cancel",
                                true,
                                move |cx| actions::p2p_transfer::cancel(cancel_id.clone(), cx),
                                cx,
                            )),
                    )
                    .into_any_element(),
            )
        }
        P2pTransferState::Paused => {
            let (resume_id, cancel_id) = (tid.clone(), tid.clone());
            Some(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(label_in(format!("{pct}%"), &style.upload_status, Wrapping::NOWRAP, muted))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .pl(px(8.))
                            .border_l_1()
                            .border_color(divider)
                            .child(ghost_icon_btn(
                                format!("p2p-resume-{tid}").into(),
                                IconName::TransfersPlay,
                                "Resume",
                                false,
                                move |cx| actions::p2p_transfer::resume(resume_id.clone(), cx),
                                cx,
                            ))
                            .child(ghost_icon_btn(
                                format!("p2p-cancel-{tid}").into(),
                                IconName::TransfersClose,
                                "Cancel",
                                true,
                                move |cx| actions::p2p_transfer::cancel(cancel_id.clone(), cx),
                                cx,
                            )),
                    )
                    .into_any_element(),
            )
        }
        P2pTransferState::Reconnecting => {
            let cancel_id = tid.clone();
            Some(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(label_in(format!("{pct}%"), &style.upload_status, Wrapping::NOWRAP, muted))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .pl(px(8.))
                            .border_l_1()
                            .border_color(divider)
                            .child(ghost_icon_btn(
                                format!("p2p-cancel-{tid}").into(),
                                IconName::TransfersClose,
                                "Cancel",
                                true,
                                move |cx| actions::p2p_transfer::cancel(cancel_id.clone(), cx),
                                cx,
                            )),
                    )
                    .into_any_element(),
            )
        }
        P2pTransferState::Failed if p.resumable => Some(
            div()
                .flex_none()
                .child(label_in(format!("{pct}%"), &style.upload_status, Wrapping::NOWRAP, muted))
                .into_any_element(),
        ),
        P2pTransferState::Done => {
            let mut right = div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(Icon::new(IconName::ContentCheck).size(px(14.)).color(accent));
            if let Some(dest) = p.dest_path.clone() {
                let open_snap = p.clone();
                let dir_path = std::path::PathBuf::from(dest);
                right = right.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .pl(px(8.))
                        .border_l_1()
                        .border_color(divider)
                        .child(ghost_icon_btn(
                            format!("p2p-open-{tid}").into(),
                            IconName::ViewerExternal,
                            if p.is_folder { "Open folder" } else { "Open file" },
                            false,
                            move |cx| open_completed(&open_snap, cx),
                            cx,
                        ))
                        .child(ghost_icon_btn(
                            format!("p2p-folder-{tid}").into(),
                            IconName::TransfersFolder,
                            "Show in folder",
                            false,
                            move |cx| crate::transfers::show_p2p_in_folder(&dir_path, cx),
                            cx,
                        )),
                );
            }
            Some(right.into_any_element())
        }
        _ => None,
    };

    // 4. Optional folder preview drawer (incoming folder offer only)
    let drawer: Option<AnyElement> = show_folder_drawer(p).then(|| {
        let cap = if expanded { EXPANDED_PREVIEW } else { COLLAPSED_PREVIEW };
        let shown = p.preview_items.len().min(cap);
        let remaining_total = (p.file_count as usize).saturating_sub(shown);
        let has_toggle = p.preview_items.len() > COLLAPSED_PREVIEW || remaining_total > 0;
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(FOLDER_ROW_GAP))
            .px(px(12.))
            .py(px(8.))
            .border_t_1()
            .border_color(divider);
        for item in p.preview_items.iter().take(shown) {
            col = col.child(
                div()
                    .h(px(FOLDER_ROW_H))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(div().min_w_0().flex_1().child(label_in(
                        item.rel_path.clone(),
                        &style.upload_status,
                        Wrapping::TRUNCATE,
                        text_primary,
                    )))
                    .child(div().flex_none().child(label_in(
                        format_size(item.size_bytes),
                        &style.upload_status,
                        Wrapping::NOWRAP,
                        muted,
                    ))),
            );
        }
        if has_toggle {
            let toggle_text = if expanded {
                if remaining_total > 0 {
                    format!("Show fewer (+ {remaining_total} more in folder)")
                } else {
                    "Show fewer".to_string()
                }
            } else {
                let more = (p.file_count as usize).saturating_sub(shown).max(p.preview_items.len().saturating_sub(shown));
                format!("+ {more} more files")
            };
            let set_ref = expanded_folders.clone();
            let toggle_tid = tid.clone();
            col = col.child(
                div()
                    .id(SharedString::from(format!("p2p-folder-toggle-{tid}")))
                    .h(px(FOLDER_ROW_H))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .child(label_in(toggle_text, &style.upload_status, Wrapping::NOWRAP, text_secondary))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let mut set = set_ref.borrow_mut();
                        if !set.remove(&toggle_tid) {
                            set.insert(toggle_tid.clone());
                        }
                        drop(set);
                        decibell_chat::invalidate_slots(cx);
                    }),
            );
        }
        col.into_any_element()
    });

    // 5. Optional hairline action footer (Incoming Offer or Resumable Interrupted)
    let footer: Option<AnyElement> = if p.direction == P2pTransferDirection::Receive && p.state == P2pTransferState::Offered {
        let (acc_id, save_id, dec_id) = (tid.clone(), tid.clone(), tid.clone());
        let save_name = p.display_name.clone();
        let save_is_folder = p.is_folder;
        Some(
            div()
                .h(px(FOOTER_H))
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(12.))
                .border_t_1()
                .border_color(divider)
                .child(
                    div()
                        .id(SharedString::from(format!("p2p-dm-accept-{tid}")))
                        .h(px(24.))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .bg(accent)
                        .text_color(on_accent)
                        .cursor_pointer()
                        .hover(move |s| s.bg(accent_hover))
                        .child(UiLabel::new("Accept").size(12.).weight(600.).color(on_accent))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            actions::p2p_transfer::accept(acc_id.clone(), None, cx);
                        }),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("p2p-dm-saveas-{tid}")))
                        .h(px(24.))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(border)
                        .cursor_pointer()
                        .hover(move |s| s.bg(surface_hover))
                        .child(UiLabel::new(if save_is_folder { "Save to…" } else { "Save as…" }).size(12.).weight(500.).color(text_secondary))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            crate::transfers::save_p2p_as(save_id.clone(), save_name.clone(), save_is_folder, cx);
                        }),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("p2p-dm-decline-{tid}")))
                        .ml_auto()
                        .h(px(24.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(surface_hover))
                        .child(UiLabel::new("Decline").size(12.).weight(500.).color(muted))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            actions::p2p_transfer::decline(dec_id.clone(), cx);
                        }),
                )
                .into_any_element(),
        )
    } else if p.state == P2pTransferState::Failed && p.resumable {
        let (res_id, can_id) = (tid.clone(), tid.clone());
        Some(
            div()
                .h(px(FOOTER_H))
                .flex()
                .items_center()
                .gap(px(8.))
                .px(px(12.))
                .border_t_1()
                .border_color(divider)
                .child(
                    div()
                        .id(SharedString::from(format!("p2p-dm-resume-{tid}")))
                        .h(px(24.))
                        .px(px(12.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .bg(accent)
                        .text_color(on_accent)
                        .cursor_pointer()
                        .hover(move |s| s.bg(accent_hover))
                        .child(UiLabel::new("Resume").size(12.).weight(600.).color(on_accent))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            actions::p2p_transfer::resume(res_id.clone(), cx);
                        }),
                )
                .child(
                    div()
                        .id(SharedString::from(format!("p2p-dm-cancel-{tid}")))
                        .ml_auto()
                        .h(px(24.))
                        .px(px(8.))
                        .flex()
                        .items_center()
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(move |s| s.bg(surface_hover))
                        .child(UiLabel::new("Cancel").size(12.).weight(500.).color(muted))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            actions::p2p_transfer::cancel(can_id.clone(), cx);
                        }),
                )
                .into_any_element(),
        )
    } else {
        None
    };

    // 6. Flush 2 px bottom progress rail (identical to InflightSlot)
    let rail: Option<AnyElement> = show_rail(p).then(|| {
        // Offered sender cards can sit idle for minutes waiting for peer acceptance — render a
        // static subtle bar instead of spinning a 60/120 fps animation at idle.
        let waiting_offer = p.direction == P2pTransferDirection::Send && p.state == P2pTransferState::Offered;
        let indeterminate = matches!(p.state, P2pTransferState::Preparing | P2pTransferState::Connecting);
        if waiting_offer {
            let bar = div().h_full().w(gpui::relative(0.35)).bg(accent.opacity(0.45));
            div().h(px(RAIL_H)).w_full().bg(secondary).child(bar).into_any_element()
        } else if indeterminate {
            let bar: AnyElement = if reduce_motion {
                div().h_full().w(gpui::relative(0.35)).bg(accent.opacity(0.75)).into_any_element()
            } else {
                let sweep_w = (width * 0.34).max(48.);
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .w(px(sweep_w))
                    .bg(accent.opacity(0.75))
                    .with_animation(
                        SharedString::from(format!("p2p-sweep-{tid}")),
                        Animation::new(Duration::from_millis(1500)).repeat(),
                        move |el, t| {
                            let x = -sweep_w + t * (width + sweep_w);
                            el.left(px(x))
                        },
                    )
                    .into_any_element()
            };
            div().relative().h(px(RAIL_H)).w_full().bg(secondary).overflow_hidden().child(bar).into_any_element()
        } else {
            let frac = fraction_of(p);
            let fill = match p.state {
                P2pTransferState::Paused => muted,
                P2pTransferState::Failed => error.opacity(0.75),
                _ => accent,
            };
            let bar: AnyElement = if p.state == P2pTransferState::Reconnecting && !reduce_motion {
                div()
                    .h_full()
                    .w(gpui::relative(frac))
                    .bg(accent)
                    .with_animation(
                        SharedString::from(format!("p2p-pulse-{tid}")),
                        Animation::new(Duration::from_millis(1300)).repeat(),
                        |el, t| {
                            let wave = (t * std::f32::consts::TAU).cos();
                            let op = 0.62 - 0.30 * wave;
                            el.opacity(op)
                        },
                    )
                    .into_any_element()
            } else {
                div().h_full().w(gpui::relative(frac)).bg(fill).into_any_element()
            };
            div().h(px(RAIL_H)).w_full().bg(secondary).child(bar).into_any_element()
        }
    });

    // Clickable whole-row open when receiver transfer is Done (mirrors document_card).
    let clickable_done = p.state == P2pTransferState::Done && p.dest_path.is_some();
    let top_row_h = 20. + (style.line(&style.file_name) + style.line(&style.upload_status)).max(36.);
    let mut top = div()
        .id(SharedString::from(format!("p2p-card-top-{tid}")))
        .h(px(top_row_h))
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(12.))
        .py(px(10.))
        .child(tile)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(label(p.display_name.clone(), &title_style, Wrapping::TRUNCATE))
                .child(subtitle_el),
        )
        .children(right_cluster);
    if clickable_done {
        let open_snap = p.clone();
        top = top
            .cursor_pointer()
            .hover(move |s| s.bg(secondary))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                open_completed(&open_snap, cx);
            });
    }

    div()
        .w(px(width))
        .h(px(height))
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .overflow_hidden()
        .child(top)
        .children(drawer)
        .children(footer)
        .children(rail)
        .into_any_element()
}

fn show_receipt_drawer(r: &P2pTransferReceipt) -> bool {
    (r.is_folder || r.file_count > 1) && !r.items.is_empty()
}

fn receipt_drawer_height(r: &P2pTransferReceipt, expanded: bool) -> f32 {
    if !show_receipt_drawer(r) {
        return 0.;
    }
    let cap = if expanded { EXPANDED_PREVIEW } else { COLLAPSED_PREVIEW };
    let shown = r.items.len().min(cap);
    let has_toggle = r.items.len() > COLLAPSED_PREVIEW || r.file_count as usize > shown;
    let rows = shown + usize::from(has_toggle);
    if rows == 0 {
        return 0.;
    }
    1. + FOLDER_PAD_Y + rows as f32 * FOLDER_ROW_H + (rows.saturating_sub(1)) as f32 * FOLDER_ROW_GAP
}

/// Exact pixel height of a persisted P2P transfer receipt card in DM history.
pub(crate) fn receipt_card_height(r: &P2pTransferReceipt, expanded: bool, style: &ContentStyle) -> f32 {
    let text_h = style.line(&style.file_name) + style.line(&style.upload_status);
    let top_row = 20. + text_h.max(36.);
    let drawer = receipt_drawer_height(r, expanded);
    2. + top_row + drawer
}

fn receipt_subtitle(
    r: &P2pTransferReceipt,
    fallback_ts_secs: Option<i64>,
    time_format: TimeFormat,
    cx: &App,
) -> (String, Hsla, bool) {
    let theme = cx.theme();
    let muted = theme.color_text_muted;
    let error = theme.color_error;
    let size = format_size(r.total_bytes);
    // Prefer central's authoritative message timestamp so neither peer can spoof the date/time.
    let stamp_secs = fallback_ts_secs.filter(|&t| t > 0).or_else(|| {
        if r.finished_at > 0 {
            Some(r.finished_at / 1000)
        } else if r.started_at > 0 {
            Some(r.started_at / 1000)
        } else {
            None
        }
    });
    let when = crate::fmt::posted_at(stamp_secs, time_format);
    let path_label = match r.path.as_deref() {
        Some("LAN") => "P2P LAN",
        _ => "Direct P2P",
    };

    let mut parts: Vec<String> = Vec::with_capacity(6);
    match r.outcome {
        P2pReceiptOutcome::Done => {
            parts.push("Completed".to_string());
            if r.is_folder && r.file_count > 1 {
                parts.push(format!("{} files", r.file_count));
            }
            parts.push(size);
            if !when.is_empty() {
                parts.push(when);
            }
            parts.push(path_label.to_string());
            (parts.join(" · "), muted, r.verified)
        }
        P2pReceiptOutcome::Declined => {
            parts.push("Declined".to_string());
            if r.is_folder && r.file_count > 1 {
                parts.push(format!("{} files", r.file_count));
            }
            parts.push(size);
            if !when.is_empty() {
                parts.push(when);
            }
            (parts.join(" · "), muted, false)
        }
        P2pReceiptOutcome::Cancelled => {
            parts.push("Cancelled".to_string());
            if r.transferred_bytes > 0 && r.transferred_bytes < r.total_bytes {
                parts.push(format_progress(r.transferred_bytes, r.total_bytes));
            } else {
                if r.is_folder && r.file_count > 1 {
                    parts.push(format!("{} files", r.file_count));
                }
                parts.push(size);
            }
            if !when.is_empty() {
                parts.push(when);
            }
            (parts.join(" · "), muted, false)
        }
        P2pReceiptOutcome::Failed => {
            parts.push("Failed".to_string());
            if r.transferred_bytes > 0 && r.transferred_bytes < r.total_bytes {
                parts.push(format_progress(r.transferred_bytes, r.total_bytes));
            } else {
                parts.push(size);
            }
            if !when.is_empty() {
                parts.push(when);
            }
            if let Some(reason) = r.reason.as_deref().filter(|s| !s.is_empty()) {
                parts.push(reason.to_string());
            }
            (parts.join(" · "), error, false)
        }
    }
}

/// Render a persisted P2P transfer log card from central DM history (matching the live card's
/// Pure Black design and reusing local open/reveal actions when the file was saved this session).
pub(crate) fn render_receipt_card(
    r: &P2pTransferReceipt,
    fallback_ts_secs: Option<i64>,
    space: SlotSpace,
    style: &Rc<ContentStyle>,
    expanded_folders: &Rc<RefCell<HashSet<String>>>,
    cx: &mut App,
) -> AnyElement {
    let theme = cx.theme();
    let (bg, secondary, border, divider, accent, muted, text_secondary, text_primary, error) = (
        theme.color_bg_light,
        theme.color_bg_secondary,
        theme.color_border,
        theme.color_border_divider,
        theme.color_accent,
        theme.color_text_muted,
        theme.color_text_secondary,
        theme.color_text_primary,
        theme.color_error,
    );
    let time_format = cx
        .try_global::<Model>()
        .map(|m| TimeFormat::from_setting(&m.settings.read(cx).get().time_format))
        .unwrap_or(TimeFormat::Auto);
    let local_snap = (r.outcome == P2pReceiptOutcome::Done).then(|| {
        cx.try_global::<Model>().and_then(|m| {
            m.live
                .transfers
                .read(cx)
                .p2p()
                .iter()
                .find(|t| t.transfer_id == r.id && t.dest_path.is_some())
                .cloned()
        })
    }).flatten();

    let expand_key = format!("rcpt:{}", r.id);
    let expanded = expanded_folders.borrow().contains(&expand_key);
    let width = space.width.min(MAX_W);
    let height = receipt_card_height(r, expanded, style);

    let tile: AnyElement = if r.is_folder {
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
            .child(Icon::new(IconName::TransfersFolder).size(px(17.)).color(text_secondary))
            .into_any_element()
    } else if let Some(ext) = file_ext(&r.name) {
        let tint = ext_color(&ext, theme);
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
            .child(label_in(ext, &style.ext_badge, Wrapping::NOWRAP, tint))
            .into_any_element()
    } else {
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
            .child(Icon::new(IconName::TransfersKindDocument).size(px(17.)).color(text_secondary))
            .into_any_element()
    };

    let struck = matches!(r.outcome, P2pReceiptOutcome::Cancelled | P2pReceiptOutcome::Declined);
    let mut title_style = style.file_name.clone();
    if struck {
        title_style.color = muted;
        title_style.strikethrough = true;
    }
    let (sub_text, sub_color, show_verified_shield) = receipt_subtitle(r, fallback_ts_secs, time_format, cx);
    let subtitle_el: AnyElement = if show_verified_shield {
        div()
            .flex()
            .items_center()
            .gap(px(4.))
            .min_w_0()
            .child(div().min_w_0().child(label_in(sub_text, &style.upload_status, Wrapping::TRUNCATE, sub_color)))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(2.))
                    .child(label_in("·", &style.upload_status, Wrapping::NOWRAP, sub_color))
                    .child(Icon::new(IconName::SettingsShield).size(px(11.)).color(sub_color))
                    .child(label_in("Verified", &style.upload_status, Wrapping::NOWRAP, sub_color)),
            )
            .into_any_element()
    } else {
        label_in(sub_text, &style.upload_status, Wrapping::TRUNCATE, sub_color).into_any_element()
    };

    let right_cluster: Option<AnyElement> = match r.outcome {
        P2pReceiptOutcome::Done => {
            let mut right = div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.))
                .child(Icon::new(IconName::ContentCheck).size(px(14.)).color(accent));
            if let Some(ref snap) = local_snap
                && let Some(dest) = snap.dest_path.clone()
            {
                let open_snap = snap.clone();
                let dir_path = std::path::PathBuf::from(dest);
                let tid = r.id.clone();
                right = right.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .pl(px(8.))
                        .border_l_1()
                        .border_color(divider)
                        .child(ghost_icon_btn(
                            format!("p2p-rcpt-open-{tid}").into(),
                            IconName::ViewerExternal,
                            if r.is_folder { "Open folder" } else { "Open file" },
                            false,
                            move |cx| open_completed(&open_snap, cx),
                            cx,
                        ))
                        .child(ghost_icon_btn(
                            format!("p2p-rcpt-folder-{tid}").into(),
                            IconName::TransfersFolder,
                            "Show in folder",
                            false,
                            move |cx| crate::transfers::show_p2p_in_folder(&dir_path, cx),
                            cx,
                        )),
                );
            }
            Some(right.into_any_element())
        }
        P2pReceiptOutcome::Failed => Some(
            div()
                .flex_none()
                .child(Icon::new(IconName::ContentErrorX).size(px(13.)).color(error))
                .into_any_element(),
        ),
        P2pReceiptOutcome::Declined | P2pReceiptOutcome::Cancelled => None,
    };

    let drawer: Option<AnyElement> = show_receipt_drawer(r).then(|| {
        let cap = if expanded { EXPANDED_PREVIEW } else { COLLAPSED_PREVIEW };
        let shown = r.items.len().min(cap);
        let remaining_total = (r.file_count as usize).saturating_sub(shown);
        let has_toggle = r.items.len() > COLLAPSED_PREVIEW || remaining_total > 0;
        let mut col = div()
            .flex()
            .flex_col()
            .gap(px(FOLDER_ROW_GAP))
            .px(px(12.))
            .py(px(8.))
            .border_t_1()
            .border_color(divider);
        for item in r.items.iter().take(shown) {
            col = col.child(
                div()
                    .h(px(FOLDER_ROW_H))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.))
                    .child(div().min_w_0().flex_1().child(label_in(
                        item.name.clone(),
                        &style.upload_status,
                        Wrapping::TRUNCATE,
                        text_primary,
                    )))
                    .child(div().flex_none().child(label_in(
                        format_size(item.size),
                        &style.upload_status,
                        Wrapping::NOWRAP,
                        muted,
                    ))),
            );
        }
        if has_toggle {
            let toggle_text = if expanded {
                if remaining_total > 0 {
                    format!("Show fewer (+ {remaining_total} more in folder)")
                } else {
                    "Show fewer".to_string()
                }
            } else {
                let more = (r.file_count as usize).saturating_sub(shown).max(r.items.len().saturating_sub(shown));
                format!("+ {more} more files")
            };
            let set_ref = expanded_folders.clone();
            let key_clone = expand_key.clone();
            let toggle_id = r.id.clone();
            col = col.child(
                div()
                    .id(SharedString::from(format!("p2p-rcpt-toggle-{toggle_id}")))
                    .h(px(FOLDER_ROW_H))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .child(label_in(toggle_text, &style.upload_status, Wrapping::NOWRAP, text_secondary))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        let mut set = set_ref.borrow_mut();
                        if !set.remove(&key_clone) {
                            if set.len() >= 64 {
                                set.clear();
                            }
                            set.insert(key_clone.clone());
                        }
                        drop(set);
                        decibell_chat::invalidate_slots(cx);
                    }),
            );
        }
        col.into_any_element()
    });

    let top_row_h = 20. + (style.line(&style.file_name) + style.line(&style.upload_status)).max(36.);
    let mut top = div()
        .id(SharedString::from(format!("p2p-rcpt-top-{}", r.id)))
        .h(px(top_row_h))
        .flex()
        .items_center()
        .gap(px(12.))
        .px(px(12.))
        .py(px(10.))
        .child(tile)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(label(r.name.clone(), &title_style, Wrapping::TRUNCATE))
                .child(subtitle_el),
        )
        .children(right_cluster);
    if let Some(open_snap) = local_snap {
        top = top
            .cursor_pointer()
            .hover(move |s| s.bg(secondary))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                open_completed(&open_snap, cx);
            });
    }

    div()
        .w(px(width))
        .h(px(height))
        .flex()
        .flex_col()
        .rounded(px(10.))
        .border_1()
        .border_color(border)
        .bg(bg)
        .overflow_hidden()
        .child(top)
        .children(drawer)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use decibell_model::live::transfers::P2pTransferItemSummary;

    fn sample(direction: P2pTransferDirection, state: P2pTransferState) -> P2pTransferSnapshot {
        P2pTransferSnapshot {
            transfer_id: "t-1".into(),
            direction,
            state,
            peer_uid: 42,
            peer_name: "burak".into(),
            display_name: "burakoyunda_master.wav".into(),
            is_folder: false,
            file_count: 1,
            total_bytes: 187 * 1024 * 1024,
            transferred_bytes: 64 * 1024 * 1024,
            speed_bps: 18.4 * 1024. * 1024.,
            eta_s: 7,
            verified: true,
            path_kind: Some("Direct".into()),
            dest_path: Some("/tmp/burakoyunda_master.wav".into()),
            preview_items: Vec::new(),
            error: None,
            started_at: 1_700_000_000_000,
            finished_at: None,
            paused_by_peer: false,
            retry_attempt: 0,
            max_retries: 3,
            resumable: true,
        }
    }

    #[test]
    fn sections_follow_transfer_lifecycle() {
        let offer = sample(P2pTransferDirection::Receive, P2pTransferState::Offered);
        assert!(show_footer(&offer));
        assert!(!show_rail(&offer));
        assert!(!show_folder_drawer(&offer));

        let waiting = sample(P2pTransferDirection::Send, P2pTransferState::Offered);
        assert!(!show_footer(&waiting));
        assert!(show_rail(&waiting));

        let active = sample(P2pTransferDirection::Receive, P2pTransferState::Active);
        assert!(!show_footer(&active));
        assert!(show_rail(&active));

        let reconnecting = sample(P2pTransferDirection::Receive, P2pTransferState::Reconnecting);
        assert!(!show_footer(&reconnecting));
        assert!(show_rail(&reconnecting));

        let interrupted = sample(P2pTransferDirection::Receive, P2pTransferState::Failed);
        assert!(show_footer(&interrupted));
        assert!(show_rail(&interrupted));

        let mut refused = sample(P2pTransferDirection::Send, P2pTransferState::Failed);
        refused.resumable = false;
        assert!(!show_footer(&refused));
        assert!(!show_rail(&refused));

        let done = sample(P2pTransferDirection::Receive, P2pTransferState::Done);
        assert!(!show_footer(&done));
        assert!(!show_rail(&done));

        let mut folder = sample(P2pTransferDirection::Receive, P2pTransferState::Offered);
        folder.is_folder = true;
        folder.file_count = 14;
        folder.preview_items = (0..5)
            .map(|i| P2pTransferItemSummary {
                item_index: i,
                rel_path: format!("stem_{i}.wav"),
                size_bytes: 1024 * 1024,
                is_dir: false,
            })
            .collect();
        assert!(show_folder_drawer(&folder));
        assert!(folder_drawer_height(&folder, true) > folder_drawer_height(&folder, false));
    }
}
