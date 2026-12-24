//! The conversation's header (`DmChatPanel.tsx`): the peer's avatar with its dot, name, status
//! pill, custom status, the encryption chip (`EncryptionBadge.tsx`), then the call button, "Show
//! chat" while the call stage fills the panel, search (inert, as in the renderer) and the friends
//! rail toggle.

use decibell_common::{ActivityBadge, ActivityLine, StatusMessageText, StreamingBadge, StreamingLine, UserAvatar, dot_presence};
use decibell_model::live::calls::CallStatus;
use decibell_model::live::e2ee::E2eeStatus;
use decibell_model::live::presence::{DisplayStatus, StatusMessage, UserActivity};
use decibell_model::{Model, Uid, actions};
use decibell_ui::{ActiveTheme as _, FontRole, Icon, IconName, Label, StatusDot, title_tooltip};
use gpui::{AnyElement, App, ClickEvent, ElementId, IntoElement, SharedString, Stateful, div, prelude::*, px};

use crate::e2ee::PeerInfo;
use crate::ui::{lock_glyph, status_pill};

/// What the header shows, read once per render of the conversation.
pub struct HeaderFacts {
    pub peer: Uid,
    pub name: SharedString,
    pub presence: DisplayStatus,
    pub message: Option<StatusMessage>,
    pub activity: Option<UserActivity>,
    pub streaming: bool,
    pub status: E2eeStatus,
    pub info: Option<PeerInfo>,
    pub call_status: CallStatus,
    pub call_signaling: bool,
    /// The call stage fills the panel; the count of messages since it did.
    pub theater: Option<usize>,
    pub rail_on: bool,
}

/// `EncryptionBadge`: nothing on a central without keys, nothing while the peer's state is being
/// looked up (no "Unencrypted" flash on open).
pub fn encryption_badge(f: &HeaderFacts, cx: &App) -> Option<AnyElement> {
    if f.status == E2eeStatus::Unavailable || (f.status == E2eeStatus::Ready && f.info.is_none()) {
        return None;
    }
    let on = f.status == E2eeStatus::Ready && f.info.as_ref().is_some_and(|i| i.has_keys);
    // A-11: a pinned peer whose keys are gone stays an encrypted conversation the core won't send
    // in, never "Unencrypted".
    let missing = f.status == E2eeStatus::Ready && f.info.as_ref().is_some_and(|i| !i.has_keys && i.pinned);
    let title: SharedString = if on {
        "End-to-end encrypted. Only you and this person can read these messages".into()
    } else if missing {
        format!("{}'s encryption keys are missing from the server. Messages can't be sent until they're back", f.name).into()
    } else {
        match f.status {
            E2eeStatus::Locked => "Encryption is locked on this device. Enter your passphrase in Settings → Privacy".into(),
            E2eeStatus::NotSetUp => "Set up end-to-end encryption in Settings → Privacy".into(),
            _ => format!("{} hasn't set up encryption yet, messages are not encrypted", f.name).into(),
        }
    };
    let t = cx.theme();
    let color = if on {
        t.color_success
    } else if missing {
        t.color_warning
    } else {
        t.color_text_muted
    };
    let label = encryption_label(on, missing);
    decibell_shell::probes::text("dm-encryption-badge", &SharedString::new_static(label));
    Some(
        div()
            .id("dm-encryption-badge")
            .flex()
            .flex_none()
            .h(px(22.))
            .items_center()
            .gap(px(5.))
            .rounded(t.radius_md)
            .border_1()
            .border_color(color.opacity(0.28))
            .px_2()
            .bg(color.opacity(0.09))
            .tooltip(title_tooltip(title))
            .child(if on || missing {
                lock_glyph(11., color)
            } else {
                Icon::new(IconName::HomeLockOpen).size(px(11.)).color(color)
            })
            .child(Label::new(label).font(FontRole::Meta).size(11.).weight(500.).color(color).nowrap())
            .into_any_element(),
    )
}

/// The chip's words: sealed, the pinned peer's keys missing (A-11), or plaintext.
pub fn encryption_label(on: bool, missing: bool) -> &'static str {
    match (on, missing) {
        (true, _) => "Encrypted",
        (false, true) => "Keys missing",
        (false, false) => "Unencrypted",
    }
}

/// One of the header's 32 px buttons: `h-8 w-8 rounded-sm text-text-muted hover:bg-surface-hover
/// hover:text-text-secondary`; disabled at 40 %, no hover.
pub fn header_button(id: impl Into<ElementId>, icon: IconName, title: impl Into<SharedString>, disabled: bool, cx: &App) -> Stateful<gpui::Div> {
    let t = cx.theme();
    let id: ElementId = id.into();
    let group: SharedString = format!("dm-header-{id}").into();
    let title: SharedString = title.into();
    let (hover, muted, secondary) = (t.color_surface_hover, t.color_text_muted, t.color_text_secondary);
    div()
        .id(id)
        .group(group.clone())
        .relative()
        .flex()
        .flex_none()
        .size_8()
        .items_center()
        .justify_center()
        .rounded(t.radius_sm)
        .when(!title.is_empty(), |this| this.tooltip(title_tooltip(title)))
        .map(|this| {
            if disabled {
                this.opacity(0.4).cursor_not_allowed().child(Icon::new(icon).size(px(18.)).color(muted))
            } else {
                this.cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .child(Icon::new(icon).size(px(18.)).color(muted).group_hover(group, secondary))
            }
        })
}

pub fn header(f: &HeaderFacts, cx: &mut App) -> impl IntoElement + use<> {
    let peer = f.peer;
    let badge = encryption_badge(f, cx);
    let online = f.presence.is_online();
    let idle = f.call_status == CallStatus::Idle;
    // Away and Do Not Disturb can still be called; Invisible looks offline.
    let call_title: SharedString = if !f.call_signaling {
        "Calls aren't available on this server yet".into()
    } else if !online {
        format!("{} is offline", f.name).into()
    } else if !idle {
        "Already in a call".into()
    } else {
        "Start a voice call".into()
    };
    let call_disabled = !online || !f.call_signaling || !idle;
    // What the last frame drew (a click reaches that frame's handlers, not the model's state).
    decibell_shell::probes::flag("dm-call-enabled", !call_disabled);
    let call = header_button("call", IconName::ShellPhone, call_title, call_disabled, cx)
        .children(decibell_shell::probes::probe("dm-call"))
        .when(!call_disabled, |this| this.on_click(move |_: &ClickEvent, _, cx| actions::calls::start_call(peer, cx)));
    let p2p_title: SharedString = if !online {
        format!("{} is offline", f.name).into()
    } else {
        "Send files via P2P (or drag & drop files/folders)".into()
    };
    let peer_name_for_p2p = f.name.clone();
    let p2p_send = header_button("p2p-send", IconName::ComposerUpload, p2p_title, !online, cx)
        .when(online, |this| {
            this.on_click(move |_: &ClickEvent, _, cx| {
                let peer_name = peer_name_for_p2p.clone();
                let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
                    files: true,
                    directories: !cfg!(target_os = "windows"),
                    multiple: true,
                    prompt: Some("Select files to send via P2P".into()),
                    filters: Vec::new(),
                });
                cx.spawn(async move |cx| {
                    let Ok(Ok(Some(paths))) = picked.await else { return };
                    let _ = cx.update(|cx| actions::p2p_transfer::send_files(peer, peer_name, paths, cx));
                })
                .detach();
            })
        });
    let theater = f.theater.map(|unread| {
        let t = cx.theme();
        let (error, bright) = (t.color_error, t.color_text_bright);
        header_button("show-chat", IconName::SettingsMessage, "Show chat", false, cx)
            .on_click(|_: &ClickEvent, _, cx| {
                let calls = Model::global(cx).live.calls.clone();
                calls.update(cx, |c, cx| c.set_theater(false, 0, cx));
            })
            .when(unread > 0, |this| {
                this.child(
                    div()
                        .absolute()
                        .right_0p5()
                        .top_0p5()
                        .flex()
                        .h_4()
                        .min_w_4()
                        .px_1()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .bg(error)
                        .child(
                            Label::new(SharedString::from(if unread > 99 { "99+".to_string() } else { unread.to_string() }))
                                .size(10.)
                                .weight(600.)
                                .color(bright),
                        ),
                )
            })
    });
    let search = header_button("search", IconName::HomeDmSearch, "", false, cx);
    // On looks the same as off, like the members toggle (owner, 2026-10-14).
    let rail = header_button("friends-rail", IconName::ShellPanel, if f.rail_on { "Hide user profile" } else { "Show user profile" }, false, cx)
        .on_click(|_: &ClickEvent, _, cx| {
            let layout = Model::global(cx).layout.clone();
            layout.update(cx, |l, cx| l.toggle_dm_friends_panel(cx));
        });
    let t = cx.theme();
    let (border, ring, bright) = (t.color_border, t.color_bg_tertiary, t.color_text_bright);
    let (title_size, weight, tracking) = (t.scaled.text_title, t.palette.font_weight_emphasis, t.palette.tracking_title);
    let muted = t.color_text_muted;
    div()
        .flex()
        .flex_none()
        .h(px(decibell_shell::HEADER_HEIGHT))
        .items_center()
        .gap_2p5()
        .border_b_1()
        .border_color(border)
        .px_4()
        .child(
            div()
                .relative()
                .flex_none()
                .child(UserAvatar::new(peer, f.name.clone(), 26.))
                .child(div().absolute().bottom(px(-1.)).right(px(-1.)).child(StatusDot::new(dot_presence(f.presence), ring).size(12.).ring_width(2.))),
        )
        .child(div().flex_none().child(Label::new(f.name.clone()).font(FontRole::Display).size(title_size).weight(weight).tracking(tracking).color(bright).nowrap()))
        .child(status_pill(f.presence, FontRole::Channel, cx))
        .children(match (f.message.clone(), f.streaming, f.activity.clone()) {
            (Some(message), streaming, activity) => Some(
                div()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .min_w_0()
                    .max_w(px(384.))
                    .when(streaming, |row| row.child(StreamingBadge::new(("dm-header-live", peer as u64)).size(16.)))
                    .when_some((!streaming).then_some(activity).flatten(), |row, act| {
                        row.child(ActivityBadge::new(("dm-header-act", peer as u64), act).size(20.).glyph_size(16.))
                    })
                    .child(
                        div().min_w_0().child(
                            StatusMessageText::new(message)
                                .font(FontRole::Channel)
                                .size(13.)
                                .color(muted)
                                .emoji_size(16.),
                        ),
                    )
                    .into_any_element(),
            ),
            (None, true, _) => Some(
                div()
                    .min_w_0()
                    .max_w(px(384.))
                    .child(StreamingLine::new().font(FontRole::Channel).size(13.).icon_size(16.))
                    .into_any_element(),
            ),
            (None, false, Some(activity)) => Some(
                div()
                    .min_w_0()
                    .max_w(px(384.))
                    .child(ActivityLine::new(activity).font(FontRole::Channel).size(13.).color(muted).icon_size(16.))
                    .into_any_element(),
            ),
            (None, false, None) => None,
        })
        .children(badge)
        .child(div().flex_1())
        .child(div().flex().flex_none().gap_1().child(call).child(p2p_send).children(theater).child(search).child(rail))
}
