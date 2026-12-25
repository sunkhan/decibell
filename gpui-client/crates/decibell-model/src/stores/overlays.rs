//! What is open over the app: the modal, the anchored popups, and the notices that open
//! one (`uiStore`'s `activeModal`, profile popup, context menu, `authError`,
//! `certMismatch`, `membershipRevocationNotice`).

use std::rc::Rc;

use gpui::{App, Context, SharedString};

use crate::error::CertMismatch;
use crate::ids::{ChannelId, ServerId, Uid};

/// The renderer's modal ids (`uiStore.openModal(id)`), kept as they are so a ported view
/// greps to its original. A modal a later feature adds is just another id.
pub mod modal {
    pub const SETTINGS: &str = "settings";
    pub const SERVER_SETTINGS: &str = "server-settings";
    pub const CHANNEL_SETTINGS: &str = "channel-settings";
    pub const USER_PROFILE: &str = "user-profile";
    pub const CUSTOM_STATUS: &str = "custom-status";
    pub const DELETE_MESSAGE_CONFIRM: &str = "delete-message-confirm";
    pub const INVITE_FRIENDS: &str = "invite-friends";
    pub const INVITE_MANAGE: &str = "invite-manage";
    pub const LEAVE_SERVER_CONFIRM: &str = "leave-server-confirm";
    /// The E2EE prompts (`features/e2ee`): set up, unlock, change the passphrase, reset.
    pub const E2EE_SETUP: &str = "setup";
    pub const E2EE_UNLOCK: &str = "unlock";
    pub const E2EE_CHANGE: &str = "change";
    pub const E2EE_RESET: &str = "reset";
    pub const CLIP_TRIMMER: &str = "clip-trimmer";
}

/// A point in window coordinates a popup opens at.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Anchor {
    pub x: f32,
    pub y: f32,
}

/// Which side of the anchor a profile popup prefers to open on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PopupSide {
    /// Open to the right of `anchor.x` (left edge at `anchor.x`).
    #[default]
    Right,
    /// Open to the left of `anchor.x` (right edge at `anchor.x`), e.g. from a right-hand list
    /// into the canvas beside it.
    Left,
}

/// Whom an anchored popup (profile popup, user context menu) is for.
#[derive(Debug, Clone, PartialEq)]
pub struct UserPopup {
    pub uid: Uid,
    pub anchor: Anchor,
    /// The community it was opened in, so it can show the nickname and roles.
    pub server: Option<ServerId>,
    /// Preferred side relative to `anchor.x` (used by `ProfilePopup`).
    pub side: PopupSide,
    /// Optional x coordinate on the opposite side to flip to if the preferred side overflows.
    pub flip_x: Option<f32>,
}

/// A community refused our authentication (`community_auth_responded` without success).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthErrorNotice {
    pub server: ServerId,
    pub message: SharedString,
    pub error_code: SharedString,
}

/// What to run again once a certificate was re-trusted.
pub type Retry = Rc<dyn Fn(&mut App)>;

/// A TLS connection was refused because the server's certificate no longer matches the
/// pinned / central-reported fingerprint. Drives the re-trust prompt; `retry` re-runs
/// the action after a deliberate re-trust (`api::servers::trust_certificate`).
#[derive(Clone)]
pub struct CertMismatchNotice {
    pub cert: CertMismatch,
    pub retry: Option<Retry>,
}

/// We were kicked or banned (`membership_revoked`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipRevocationNotice {
    pub server: ServerId,
    pub action: SharedString,
    pub reason: SharedString,
    pub actor: SharedString,
    /// Bans: unix seconds when the ban lifts (0 = permanent).
    pub expires_at: i64,
}

/// Context for the Clip Trimmer modal (which recent clip is open, plus optional community
/// server context enabling "Publish to Server Clips").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipTrimmerContext {
    pub clip_id: u64,
    pub server: Option<ServerId>,
    pub channel_id: Option<ChannelId>,
    pub initial_title: Option<SharedString>,
    /// Captured window / game name if the clip came from a direct window stream.
    pub source_app: Option<SharedString>,
    /// True when opened from a server private E2EE `.dcdvr` draft (temp file on disk).
    pub from_server_private: bool,
}

#[derive(Default)]
pub struct Overlays {
    pub active_modal: Option<SharedString>,
    /// Which channel the channel-settings modal targets.
    pub channel_settings_channel: Option<ChannelId>,
    /// The profile modal's person and the community it was opened from.
    pub user_profile_user: Option<Uid>,
    pub user_profile_server: Option<ServerId>,
    pub profile_popup: Option<UserPopup>,
    pub context_menu: Option<UserPopup>,
    pub auth_error: Option<AuthErrorNotice>,
    pub cert_mismatch: Option<CertMismatchNotice>,
    pub membership_revocation: Option<MembershipRevocationNotice>,
    /// The recent clip id open in the Clip Trimmer modal.
    pub clip_trimmer_id: Option<u64>,
    /// Optional server/channel context for the active Clip Trimmer session.
    pub clip_trimmer_ctx: Option<ClipTrimmerContext>,
}

impl Overlays {
    pub fn open_modal(&mut self, id: &'static str, cx: &mut Context<Self>) {
        self.active_modal = Some(SharedString::new_static(id));
        cx.notify();
    }

    pub fn close_modal(&mut self, cx: &mut Context<Self>) {
        if self.active_modal.take().is_some() {
            cx.notify();
        }
    }

    pub fn is_open(&self, id: &str) -> bool {
        self.active_modal.as_deref() == Some(id)
    }

    pub fn open_channel_settings(&mut self, channel: ChannelId, cx: &mut Context<Self>) {
        self.active_modal = Some(SharedString::new_static(modal::CHANNEL_SETTINGS));
        self.channel_settings_channel = Some(channel);
        cx.notify();
    }

    pub fn open_user_profile(&mut self, uid: Uid, server: Option<ServerId>, cx: &mut Context<Self>) {
        self.active_modal = Some(SharedString::new_static(modal::USER_PROFILE));
        self.user_profile_user = Some(uid);
        self.user_profile_server = server;
        // The anchored popup is what opened us; it has no place under a modal.
        self.profile_popup = None;
        cx.notify();
    }

    pub fn open_clip_trimmer(&mut self, clip_id: u64, cx: &mut Context<Self>) {
        self.open_clip_trimmer_with_ctx(
            ClipTrimmerContext {
                clip_id,
                server: None,
                channel_id: None,
                initial_title: None,
                source_app: None,
                from_server_private: false,
            },
            cx,
        );
    }

    pub fn open_clip_trimmer_with_ctx(&mut self, ctx: ClipTrimmerContext, cx: &mut Context<Self>) {
        self.active_modal = Some(SharedString::new_static(modal::CLIP_TRIMMER));
        self.clip_trimmer_id = Some(ctx.clip_id);
        self.clip_trimmer_ctx = Some(ctx);
        cx.notify();
    }

    pub fn close_clip_trimmer(&mut self, cx: &mut Context<Self>) {
        let mut changed = self.clip_trimmer_id.take().is_some();
        changed |= self.clip_trimmer_ctx.take().is_some();
        if self.active_modal.as_deref() == Some(modal::CLIP_TRIMMER) {
            self.active_modal = None;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    pub fn open_profile_popup(&mut self, uid: Uid, anchor: Anchor, server: Option<ServerId>, cx: &mut Context<Self>) {
        self.open_profile_popup_placed(uid, anchor, PopupSide::Right, None, server, cx);
    }

    pub fn open_profile_popup_placed(
        &mut self,
        uid: Uid,
        anchor: Anchor,
        side: PopupSide,
        flip_x: Option<f32>,
        server: Option<ServerId>,
        cx: &mut Context<Self>,
    ) {
        self.profile_popup = Some(UserPopup { uid, anchor, server, side, flip_x });
        cx.notify();
    }

    pub fn close_profile_popup(&mut self, cx: &mut Context<Self>) {
        if self.profile_popup.take().is_some() {
            cx.notify();
        }
    }

    pub fn open_context_menu(&mut self, uid: Uid, anchor: Anchor, server: Option<ServerId>, cx: &mut Context<Self>) {
        self.context_menu = Some(UserPopup { uid, anchor, server, side: PopupSide::Right, flip_x: None });
        cx.notify();
    }

    pub fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn set_auth_error(&mut self, notice: Option<AuthErrorNotice>, cx: &mut Context<Self>) {
        self.auth_error = notice;
        cx.notify();
    }

    pub fn set_cert_mismatch(&mut self, notice: Option<CertMismatchNotice>, cx: &mut Context<Self>) {
        self.cert_mismatch = notice;
        cx.notify();
    }

    pub fn set_membership_revocation(&mut self, notice: Option<MembershipRevocationNotice>, cx: &mut Context<Self>) {
        self.membership_revocation = notice;
        cx.notify();
    }

    /// Nothing open carries over to the next account (`logged_out`): the modal, the
    /// popup, the menu.
    pub fn close_all_for_logout(&mut self, cx: &mut Context<Self>) {
        self.active_modal = None;
        self.profile_popup = None;
        self.context_menu = None;
        cx.notify();
    }
}

/// The modals drawn for the community on screen, which `nav.active_server` names: their windows
/// are built for that community (Server Settings, Channel Settings) or follow it (the two invite
/// dialogs, as the renderer's `useEffect([open, serverId])`).
const COMMUNITY_MODALS: [&str; 2] = [modal::SERVER_SETTINGS, modal::CHANNEL_SETTINGS];
const FOLLOWING_MODALS: [&str; 2] = [modal::INVITE_MANAGE, modal::INVITE_FRIENDS];

/// The open modal when it is one about the community on screen.
fn community_modal(o: &Overlays) -> Option<&'static str> {
    let open = o.active_modal.as_deref()?;
    COMMUNITY_MODALS.iter().chain(FOLLOWING_MODALS.iter()).copied().find(|id| *id == open)
}

/// The community modal open and the community it was opened on.
type OpenedOn = Rc<std::cell::Cell<Option<(&'static str, Option<ServerId>)>>>;

/// A modal about a community or a channel closes, quietly, when what it is about goes (audit 2,
/// B-2). Its window draws nothing then, and an open modal id with nothing drawn is a modal that
/// owns the keyboard (type-to-focus stays off) and that no Escape reaches. Unsaved edits can't be
/// kept: what they were for is gone, so nothing shakes.
///
/// - The community stops being the one on screen (kicked or banned: `membership_revoked` takes
///   the view home; an invite join re-keying it; any switch): Server Settings and Channel Settings
///   close, and with no community at all the two invite dialogs too (on a switch to another one
///   they follow it, as the renderer's do).
/// - The channel leaves the community's list (deleted, or hidden from us: the community sends
///   each session only the channels it may view): Channel Settings closes ([`channel_list_replaced`]).
pub(crate) fn follow_targets(model: &crate::Model, cx: &mut App) {
    // The community modal open and the community it was opened on (`None`: no such modal open).
    // A modal opened in the same update as a switch (open the community, then its settings) is
    // for the community switched to: recorded by whichever observer runs first.
    let opened_on: OpenedOn = Rc::default();
    {
        let (nav, opened_on) = (model.nav.clone(), opened_on.clone());
        cx.observe(&model.overlays, move |overlays, cx| {
            let open = community_modal(overlays.read(cx));
            if open != opened_on.get().map(|(id, _)| id) {
                opened_on.set(open.map(|id| (id, nav.read(cx).active_server)));
            }
        })
        .detach();
    }
    let overlays = model.overlays.clone();
    cx.observe(&model.nav, move |nav, cx| {
        let now = nav.read(cx).active_server;
        let Some(open) = community_modal(overlays.read(cx)) else { return };
        match opened_on.get() {
            Some((id, on)) if id == open && on != now => {
                if COMMUNITY_MODALS.contains(&open) || now.is_none() {
                    opened_on.set(None);
                    overlays.update(cx, |o, cx| o.close_modal(cx));
                } else {
                    // The invite dialogs follow a switch to another community.
                    opened_on.set(Some((open, now)));
                }
            }
            Some((id, _)) if id == open => {}
            // Opened in this same update: for where we are now.
            _ => opened_on.set(Some((open, now))),
        }
    })
    .detach();
}

/// `server`'s channel list was replaced (a list push, or the answer to our authentication): if
/// Channel Settings is open on one of its channels that is no longer listed, it closes.
pub(crate) fn channel_list_replaced(model: &crate::Model, server: ServerId, cx: &mut App) {
    let overlays = model.overlays.read(cx);
    if !overlays.is_open(modal::CHANNEL_SETTINGS) || model.nav.read(cx).active_server != Some(server) {
        return;
    }
    let listed = overlays.channel_settings_channel.as_ref().is_some_and(|channel| {
        model.community(server, cx).is_some_and(|c| c.channels.read(cx).contains(channel))
    });
    if !listed {
        model.overlays.update(cx, |o, cx| o.close_modal(cx));
    }
}
