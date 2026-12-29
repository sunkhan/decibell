//! Community lifecycle, channels, roles, the roster, moderation, invites, pictures
//! (`features/servers/useServerEvents.ts`, plus `useAuthEvents`' `server_list_received`).
//!
//! The message listeners of that hook (`channel_message_*`) belong to the message model
//! (`todo::m2`), and `voice_force_notify` to voice (`todo::m3`).

use decibell_core::events::{
    BanListReceivedPayload, ChannelActionRespondedPayload, ChannelListUpdatedPayload,
    ChannelOverwritesReceivedPayload, ChannelUpdatedPayload, CommunityAuthRespondedPayload, ConnectFailedPayload,
    ConnectionEventPayload, ForumTagsUpdatedPayload, InviteCreateRespondedPayload, InviteListReceivedPayload,
    InviteRevokeRespondedPayload, MemberListReceivedPayload, MemberRemovePayload, MemberUpsertPayload,
    MembershipRemovedPayload, MembershipRevokedPayload, MembershipsReceivedPayload, ModActionRespondedPayload,
    RoleActionRespondedPayload, RoleListReceivedPayload, ServerInfo, ServerListReceivedPayload,
    ServerMetaUpdatedPayload, ServerPictureChangedPayload, ServerPictureReceivedPayload,
    ServerPictureUpdateRespondedPayload, ThreadCreateRespondedPayload, ThreadCreatedPayload,
    ThreadDeleteRespondedPayload, ThreadDeletedPayload, ThreadListReceivedPayload, ThreadMemberUpdatedPayload,
    ThreadMembersReceivedPayload, ThreadUpdateRespondedPayload, ThreadUpdatedPayload,
};
use gpui::{App, SharedString};
use std::sync::Arc;

use super::todo;
use crate::Model;
use crate::actions;
use crate::ids::{ChannelId, ServerId};
use crate::stores::community::{
    Ban, Channel, ChannelKind, Community, ForumTag, Invite, Member, MemberPage, Overwrite, Role, RosterCounts, Thread,
};
use crate::stores::navigation::ActiveView;
use crate::stores::connections::ConnectTrouble;
use crate::stores::overlays::{AuthErrorNotice, MembershipRevocationNotice};
use crate::stores::servers::Server;

fn community(model: &Model, server: ServerId, cx: &mut App) -> Community {
    model.communities.update(cx, |c, cx| c.ensure(server, cx))
}

/// `message || fallback` as a toast title.
fn or_fallback(message: &str, fallback: &'static str) -> SharedString {
    if message.is_empty() { SharedString::new_static(fallback) } else { message.to_string().into() }
}

// ── Lists from central ──────────────────────────────────────────────────────

/// Central's public directory. Discovery results live in their own list; the server bar
/// reads the memberships, so this never touches the user's own tiles.
pub fn server_list_received(model: &Model, p: &ServerListReceivedPayload, cx: &mut App) {
    model.servers.update(cx, |s, cx| {
        s.set_discoverable(p.servers.iter().map(Server::from).collect(), cx);
        for server in &p.servers {
            s.set_picture_version(ServerId::from_central(server.id), &server.picture_version, cx);
        }
    });
}

/// Auto-rejoin: the sign-in reply's memberships become tiles marked "connecting…" (the
/// core connects to each by itself) until each community answers. One this device is
/// connected to already stays as it is: the core keeps its session (A-20).
pub fn memberships_received(model: &Model, p: &MembershipsReceivedPayload, cx: &mut App) {
    model.servers.update(cx, |s, cx| {
        s.merge(p.memberships.iter().map(Server::from), cx);
        for m in &p.memberships {
            s.set_picture_version(ServerId::from_central(m.id), &m.picture_version, cx);
        }
    });
    model
        .connections
        .update(cx, |c, cx| c.set_pending(p.memberships.iter().map(|m| ServerId::from_central(m.id)), cx));
}

/// Another device of ours joined a community: the core is connecting to it; its tile
/// shows now, "Connecting…" until the community answers (or saying why it can't, A-13).
pub fn membership_added(model: &Model, p: &ServerInfo, cx: &mut App) {
    let server = ServerId::from_central(p.id);
    model.servers.update(cx, |s, cx| {
        s.merge([Server::from(p)], cx);
        s.set_picture_version(server, &p.picture_version, cx);
    });
    model.connections.update(cx, |c, cx| c.add_pending(server, cx));
}

/// One of the account's memberships ended while this device wasn't in a session with that
/// community (MEMBERSHIP_REMOVED: left on another device, kicked or banned while away from
/// it): the core stopped connecting. A device in a session there hears it from the community
/// itself (`membership_revoked`).
pub fn membership_removed(model: &Model, p: &MembershipRemovedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let shown = {
        let c = model.connections.read(cx);
        c.is_connected(server) || c.is_pending(server)
    };
    model.connections.update(cx, |c, cx| {
        c.remove_pending(server, cx);
        c.remove_connected(server, cx);
    });
    todo::m3::clear_server_presence(model, server, None, cx);
    if shown {
        let name = model.servers.read(cx).get(server).map(|s| s.name.to_string());
        let name = name.as_deref().unwrap_or("a community server");
        model.toasts.update(cx, |t, cx| t.info(format!("You're no longer a member of {name}."), None, cx));
    }
    if model.nav.read(cx).active_server == Some(server) {
        model.nav.update(cx, |nav, cx| {
            nav.set_active_server(None, cx);
            nav.set_active_channel(None, cx);
            nav.set_active_view(ActiveView::Home, cx);
        });
    }
}

// ── A community answered our authentication ─────────────────────────────────

pub fn community_auth_responded(model: &Model, p: &CommunityAuthRespondedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    if !p.success {
        // The core's own connection (an auto-rejoin, a reconnect) refused. Only `not_member`
        // and `banned` say the community no longer has us (kicked or banned while away, or
        // left on another device): drop the stale membership at central and say so once.
        // Anything else is no reason to: `auth` is this token (expired after a long sleep, a
        // signed-out device, a community that couldn't record us), and the core tries again
        // with central's next one; other codes, an older server's empty one included, it
        // tries again on its back-off. The tile stays and says so (audit 2, V-1: every refused
        // reconnect used to end the membership).
        if p.rejoin || model.connections.read(cx).is_pending(server) {
            if !matches!(p.error_code.as_str(), "not_member" | "banned") {
                let trouble = if p.error_code == "auth" {
                    ConnectTrouble::refused_sign_in(&p.message)
                } else {
                    ConnectTrouble::new(or_fallback(&p.message, "The server refused the connection.").as_ref())
                };
                log::info!("[connections] {}: refused ({:?}: {}); the core tries again", server.wire(), p.error_code, p.message);
                model.connections.update(cx, |c, cx| {
                    c.add_pending(server, cx);
                    c.set_trouble(server, trouble, cx);
                });
                return;
            }
            model.connections.update(cx, |c, cx| c.remove_pending(server, cx));
            actions::servers::request_drop_membership(server, cx);
            let name = model.servers.read(cx).get(server).map(|s| s.name.to_string());
            let name = name.as_deref().unwrap_or("a community server");
            model.toasts.update(cx, |t, cx| {
                t.error("Membership revoked", Some(format!("You're no longer a member of {name}.").into()), cx)
            });
            return;
        }
        // The invite-redeem flow shows this inline…
        model.overlays.update(cx, |o, cx| {
            o.set_auth_error(
                Some(AuthErrorNotice {
                    server,
                    message: p.message.clone().into(),
                    error_code: p.error_code.clone().into(),
                }),
                cx,
            )
        });
        // …and a plain browse-view connect has nothing mounted to show it, so toast too.
        model.toasts.update(cx, |t, cx| {
            t.error("Couldn't join server", Some(or_fallback(&p.message, "Connection rejected.")), cx)
        });
        return;
    }
    // Invite joins open the connection under a provisional "host:port" id; the core
    // re-keys it onto central's id once the community reports it. Follow the re-key so
    // everything below lands under the real id.
    let requested = ServerId::from_wire(&p.requested_server_id);
    if !requested.is_none() && requested != server {
        if model.nav.read(cx).active_server == Some(requested) {
            model.nav.update(cx, |nav, cx| nav.set_active_server(Some(server), cx));
        }
        model.connections.update(cx, |c, cx| c.remove_connected(requested, cx));
    }
    // The community's message bucket is per session and starts full.
    todo::m2::reset_send_pacing(model, server, cx);
    // The voice / stream presence snapshot follows this answer and lists only non-empty
    // channels: drop what we had, or a channel that emptied while we were away keeps
    // ghost members.
    todo::m3::clear_server_presence(model, server, None, cx);
    // Make sure a tile exists: central's list may not name an unlisted community.
    model.servers.update(cx, |s, cx| {
        s.merge(
            [Server {
                id: server,
                name: p.server_name.clone().into(),
                description: p.server_description.clone().into(),
                host: p.host.clone().into(),
                port: p.port as i32,
                member_count: 0,
            }],
            cx,
        )
    });
    model.connections.update(cx, |c, cx| c.remove_pending(server, cx));
    // Nothing posted, edited or deleted while we were away reached the cached channels
    // (review B4): requests made on the old connection are never answered, cached
    // slices refetch or go windowed.
    let channels: Vec<Channel> = p.channels.iter().map(Channel::from).collect();
    todo::m2::community_authenticated(model, server, &channels, cx);

    let community = community(model, server, cx);
    let first_text = channels.iter().find(|c| c.kind == ChannelKind::Text).map(|c| c.id.clone());
    let has_channel = |id: &str| channels.iter().any(|c| &*c.id == id);
    // Auto-select the first text channel so the user lands somewhere after joining, but
    // only when this answer is for the community on screen and its channel isn't valid.
    // Auto-rejoin answers arrive one per membership: without the guard each would yank
    // the active channel.
    let select = {
        let nav = model.nav.read(cx);
        (nav.active_server == Some(server) && !nav.active_channel.as_deref().is_some_and(has_channel))
            .then_some(first_text)
            .flatten()
    };
    let last_ids: Vec<(ChannelId, i64)> = channels
        .iter()
        .filter(|c| c.kind == ChannelKind::Text)
        .map(|c| (c.id.clone(), c.last_message_id))
        .chain(p.threads.iter().map(|t| (t.id.clone().into(), t.last_message_id)))
        .collect();
    community.channels.update(cx, |c, cx| c.set_all(channels, cx));
    let initial_threads: Vec<Thread> = p.threads.iter().map(Thread::from).collect();
    community.threads.update(cx, |t, cx| t.set_initial(initial_threads, cx));
    model.read_state.update(cx, |rs, cx| rs.hydrate_server(server, last_ids, &p.read_states, cx));
    crate::stores::overlays::channel_list_replaced(model, server, cx);
    community.meta.update(cx, |m, cx| {
        m.set_identity(&p.server_name, &p.server_description, p.owner_uid, p.public_listing, cx);
        m.set_attachment_config(p.attachment_port, p.max_attachment_bytes, cx);
    });
    model.connections.update(cx, |c, cx| c.add_connected(server, cx));
    // The attachment endpoint and its token, for whoever transfers files.
    if p.attachment_port > 0 {
        todo::m2::attachment_target_changed(model, server, cx);
    }
    if let Some(channel) = select {
        model.nav.update(cx, |nav, cx| nav.set_active_channel(Some(channel), cx));
    }
    // The members sidebar: page 1 = the first stretch of the online-then-offline
    // sequence, our own row and the counts; deltas keep it live from here on. Always
    // fetched on (re)authentication.
    community.roster.update(cx, |r, cx| r.refetch(true, cx));
}

// ── Connection state of a community ─────────────────────────────────────────

/// A connect the core made on its own failed (A-13): a pending community's tile says why
/// and takes a click to retry; a changed certificate opens the re-trust prompt, as a typed
/// join's does, with the retry as its confirm.
pub fn connect_failed(model: &Model, p: &ConnectFailedPayload, cx: &mut App) {
    if p.server_type != "community" {
        return;
    }
    let Some(server) = p.server_id.as_deref().filter(|id| !id.is_empty()).map(ServerId::from_wire) else { return };
    let trouble = ConnectTrouble::reported(&p.message, p.retry_in_ms);
    let cert = trouble.cert.clone();
    log::info!("[connections] {}: connect failed ({}), next try in {:?} ms", server.wire(), p.message, p.retry_in_ms);
    model.connections.update(cx, |c, cx| c.set_trouble(server, trouble, cx));
    // The user is deciding about this very certificate already (a join of theirs met it): that
    // prompt stays, with its own retry; its Trust forgets the pin for the address, which this
    // loop's next try (a click on the tile) uses too.
    let asked = cert.as_ref().is_some_and(|c| {
        model.overlays.read(cx).cert_mismatch.as_ref().is_some_and(|n| n.cert.port == c.port && n.cert.host.eq_ignore_ascii_case(&c.host))
    });
    if let Some(cert) = cert.filter(|_| !asked) {
        // Trust tries again at once (not `retry_connect`, which would see the certificate
        // trouble and open this prompt again).
        let retry: crate::stores::overlays::Retry = std::rc::Rc::new(move |cx: &mut App| actions::servers::retry_connect_now(server, cx));
        model.overlays.update(cx, |o, cx| {
            o.set_cert_mismatch(Some(crate::stores::overlays::CertMismatchNotice { cert, retry: Some(retry) }), cx)
        });
    }
}

pub fn connection_lost(model: &Model, p: &ConnectionEventPayload, cx: &mut App) {
    let Some(server_id) = p.server_id.as_deref().filter(|id| !id.is_empty()) else { return };
    if p.server_type != "community" {
        return;
    }
    let server = ServerId::from_wire(server_id);
    // Still connected here: its link dropped and the core reconnects (a kick, a ban, a leave
    // or a refused sign-in took it out of `connected` before this event): the tile stays and
    // says so. Otherwise it is gone.
    model.connections.update(cx, |c, cx| c.link_dropped(server, cx));
    model.connections.update(cx, |c, cx| c.remove_connected(server, cx));
    // Their replies went down with the connection; the attachment token too.
    todo::m2::community_connection_lost(model, server, cx);
    // No updates arrive while we're cut off; show nothing rather than a roster that
    // silently goes stale.
    todo::m3::clear_server_presence(model, server, None, cx);
}

pub fn connection_restored(model: &Model, p: &ConnectionEventPayload, cx: &mut App) {
    let Some(server_id) = p.server_id.as_deref().filter(|id| !id.is_empty()) else { return };
    if p.server_type == "community" {
        let server = ServerId::from_wire(server_id);
        model.connections.update(cx, |c, cx| c.add_connected(server, cx));
    }
}

// ── Roster ──────────────────────────────────────────────────────────────────

/// Roster protocol: a paged snapshot plus live deltas with a revision. A delta that
/// doesn't continue the last applied revision means we missed one (a reconnect window):
/// page 1 is fetched again, once; deltas wait for it.
pub fn member_list_received(model: &Model, p: &MemberListReceivedPayload, cx: &mut App) {
    let roster = community(model, ServerId::from_wire(&p.server_id), cx).roster;
    if !p.lookup_uids.is_empty() {
        roster.update(cx, |r, cx| {
            if p.success {
                r.apply_lookup(p.extra.iter().map(Member::from).collect(), p.revision, cx);
            } else {
                r.lookup_refused(&p.lookup_uids, cx);
            }
        });
        return;
    }
    roster.update(cx, |r, cx| {
        if !p.success {
            // Refused (rate limited).
            r.page_refused(p.first_page, cx);
            return;
        }
        let consistent = r.apply_page(
            MemberPage {
                members: p.members.iter().map(Member::from).collect(),
                extra: p.extra.iter().map(Member::from).collect(),
                revision: p.revision,
                counts: RosterCounts { online_count: p.online_count, total_members: p.total_members },
                online_complete: p.online_complete,
                has_more: p.has_more,
                next_after: p.next_after.clone().into(),
                first_page: p.first_page,
            },
            cx,
        );
        if !consistent {
            r.refetch(false, cx);
        }
    });
}

pub fn member_upsert(model: &Model, p: &MemberUpsertPayload, cx: &mut App) {
    let roster = community(model, ServerId::from_wire(&p.server_id), cx).roster;
    let counts = RosterCounts { online_count: p.online_count, total_members: p.total_members };
    roster.update(cx, |r, cx| {
        if !r.upsert(Member::from(&p.member), p.revision, counts, cx) {
            r.refetch(false, cx);
        }
    });
}

pub fn member_remove(model: &Model, p: &MemberRemovePayload, cx: &mut App) {
    let roster = community(model, ServerId::from_wire(&p.server_id), cx).roster;
    let counts = RosterCounts { online_count: p.online_count, total_members: p.total_members };
    roster.update(cx, |r, cx| {
        if !r.remove(p.uid, p.revision, counts, cx) {
            r.refetch(false, cx);
        }
    });
}

// ── Channels, roles, overwrites ─────────────────────────────────────────────

/// The community's full ordered channel list, after any channel create / rename /
/// delete / reorder, or a permission change that moves what we can see.
pub fn channel_list_updated(model: &Model, p: &ChannelListUpdatedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let community = community(model, server, cx);
    let channels: Vec<Channel> = p.channels.iter().map(Channel::from).collect();
    let has = |id: &str| channels.iter().any(|c| &*c.id == id);
    // Drop cached state for channels that no longer exist: a future channel could reuse
    // the same slug and must refetch instead of inheriting stale history.
    let gone: Vec<_> =
        community.channels.read(cx).list().iter().filter(|c| !has(&c.id)).map(|c| c.id.clone()).collect();
    for channel in &gone {
        todo::m2::purge_channel_state(model, server, channel, cx);
    }
    // A channel we can no longer see (or that was deleted) gets no more presence
    // updates; drop its voice roster so it can't reappear stale.
    todo::m3::clear_server_presence(model, server, Some(&channels), cx);
    // If the active channel vanished, land on the first text channel.
    let reselect = {
        let nav = model.nav.read(cx);
        (nav.active_server == Some(server) && nav.active_channel.as_deref().is_some_and(|id| !has(id)))
            .then(|| channels.iter().find(|c| c.kind == ChannelKind::Text).map(|c| c.id.clone()))
    };
    let last_ids: Vec<(ChannelId, i64)> = channels
        .iter()
        .filter(|c| c.kind == ChannelKind::Text)
        .map(|c| (c.id.clone(), c.last_message_id))
        .collect();
    community.channels.update(cx, |c, cx| c.set_all(channels, cx));
    model.read_state.update(cx, |rs, cx| rs.update_channel_last_ids(server, last_ids, cx));
    crate::stores::overlays::channel_list_replaced(model, server, cx);
    if let Some(channel) = reselect {
        model.nav.update(cx, |nav, cx| nav.set_active_channel(channel, cx));
    }
}

pub fn channel_action_responded(model: &Model, p: &ChannelActionRespondedPayload, cx: &mut App) {
    if !p.success {
        model.toasts.update(cx, |t, cx| t.error(or_fallback(&p.message, "Channel action failed"), None, cx));
        return;
    }
    // Jump straight into a channel you just created (the list push that follows fills
    // in the sidebar entry).
    if p.action == "create"
        && let Some(channel) = &p.channel
        && (channel.r#type == "text" || channel.r#type == "forum")
        && model.nav.read(cx).active_server == Some(ServerId::from_wire(&p.server_id))
    {
        let id = channel.id.clone().into();
        model.nav.update(cx, |nav, cx| nav.set_active_channel(Some(id), cx));
    }
}

/// A channel's settings changed (retention, bitrate, slowmode, topic, a rename push).
pub fn channel_updated(model: &Model, p: &ChannelUpdatedPayload, cx: &mut App) {
    let Some(channel) = p.channel.as_ref().filter(|_| p.success) else { return };
    let server = ServerId::from_wire(&p.server_id);
    let community = community(model, server, cx);
    let previous_bitrate = community.channels.read(cx).get(&channel.id).map(|c| c.voice_bitrate_kbps);
    let channel = Channel::from(channel);
    // Live bitrate: the voice channel we're in is retuned in place, no rejoin.
    todo::m3::channel_updated(model, server, &channel, previous_bitrate, cx);
    community.channels.update(cx, |c, cx| c.upsert(channel, cx));
}

pub fn role_list_received(model: &Model, p: &RoleListReceivedPayload, cx: &mut App) {
    if !p.success {
        return;
    }
    let community = community(model, ServerId::from_wire(&p.server_id), cx);
    let roles: Vec<Role> = p.roles.iter().map(Role::from).collect();
    // A deleted role is announced only by this list: its holders get no member delta.
    community.roster.update(cx, |r, cx| r.prune_roles(&roles, cx));
    community.roles.update(cx, |r, cx| r.set(roles, cx));
}

pub fn channel_overwrites_received(model: &Model, p: &ChannelOverwritesReceivedPayload, cx: &mut App) {
    if !p.success {
        return;
    }
    let community = community(model, ServerId::from_wire(&p.server_id), cx);
    let overwrites = p.overwrites.iter().map(Overwrite::from).collect();
    community
        .channels
        .update(cx, |c, cx| c.set_overwrites(p.channel_id.clone().into(), overwrites, cx));
}

/// Successful role actions confirm themselves through the pushed role list and member
/// deltas: only denials need showing.
pub fn role_action_responded(model: &Model, p: &RoleActionRespondedPayload, cx: &mut App) {
    if !p.success {
        model.toasts.update(cx, |t, cx| t.error(or_fallback(&p.message, "Role action failed"), None, cx));
    }
}

// ── Moderation ──────────────────────────────────────────────────────────────

pub fn mod_action_responded(model: &Model, p: &ModActionRespondedPayload, cx: &mut App) {
    if !p.success {
        // A refused message already showed through the typed CHANNEL_MSG_REJECTED; this
        // legacy echo of it is for older clients.
        if p.action == "message" && todo::m2::legacy_rejection_suppressed(model, cx) {
            return;
        }
        // A refused leave: the tile and the view stayed while it waited (A-16); its dialog goes.
        if p.action == "leave" {
            let server = ServerId::from_wire(&p.server_id);
            model.connections.update(cx, |c, cx| c.end_leaving(server, cx));
            actions::servers::close_leave_dialog(model, cx);
        }
        // A refused voice join (e.g. full channel race or revoked CONNECT_VOICE): roll back
        // the optimistic voice session and stop the local audio engine.
        if p.action == "voice" {
            let server = ServerId::from_wire(&p.server_id);
            if model.live.voice.session.read(cx).server == Some(server) {
                actions::voice::disconnect(model, cx);
                if model.nav.read(cx).active_view == ActiveView::Voice {
                    model.nav.update(cx, |nav, cx| nav.set_active_view(ActiveView::Server, cx));
                }
                cx.spawn(async move |_| {
                    let _ = actions::voice::core(decibell_core::api::voice::leave_voice_channel()).await;
                })
                .detach();
            }
        }
        // The community denied the kick / ban / leave: say so instead of leaving the
        // member silently in the list.
        model.toasts.update(cx, |t, cx| t.error(or_fallback(&p.message, "Action failed"), None, cx));
        return;
    }
    if p.action == "leave" {
        // Left: only now do the tile and the community's view go (A-16: they went when the leave
        // was sent, and stayed gone when the community refused it).
        let server = ServerId::from_wire(&p.server_id);
        model.connections.update(cx, |c, cx| {
            c.end_leaving(server, cx);
            c.remove_connected(server, cx);
            c.remove_pending(server, cx);
        });
        actions::servers::close_leave_dialog(model, cx);
        let shown = model.nav.read(cx).active_server == Some(server);
        if shown && model.overlays.read(cx).is_open(crate::stores::overlays::modal::SERVER_SETTINGS) {
            model.overlays.update(cx, |o, cx| o.close_modal(cx));
        }
        model.nav.update(cx, |nav, cx| {
            if shown {
                nav.set_active_server(None, cx);
                nav.set_active_channel(None, cx);
            }
            nav.set_active_view(ActiveView::Browse, cx);
        });
    }
    // Kick / ban / nickname / unban confirm themselves through the pushed deltas.
}

/// We were kicked or banned.
pub fn membership_revoked(model: &Model, p: &MembershipRevokedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    model.connections.update(cx, |c, cx| c.remove_connected(server, cx));
    todo::m3::clear_server_presence(model, server, None, cx);
    model.overlays.update(cx, |o, cx| {
        o.set_membership_revocation(
            Some(MembershipRevocationNotice {
                server,
                action: p.action.clone().into(),
                reason: p.reason.clone().into(),
                actor: p.actor.clone().into(),
                expires_at: p.expires_at,
            }),
            cx,
        )
    });
    if model.nav.read(cx).active_server == Some(server) {
        model.nav.update(cx, |nav, cx| {
            nav.set_active_server(None, cx);
            nav.set_active_channel(None, cx);
            nav.set_active_view(ActiveView::Home, cx);
        });
    }
}

pub fn ban_list_received(model: &Model, p: &BanListReceivedPayload, cx: &mut App) {
    if !p.success {
        return;
    }
    let moderation = community(model, ServerId::from_wire(&p.server_id), cx).moderation;
    moderation.update(cx, |m, cx| m.set_bans(p.entries.iter().map(Ban::from).collect(), p.truncated, cx));
}

/// In-app rename / ownership transfer: the community pushes the new meta to everyone;
/// the roster deltas carry the owner flag flips.
pub fn server_meta_updated(model: &Model, p: &ServerMetaUpdatedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let meta = community(model, server, cx).meta;
    meta.update(cx, |m, cx| {
        m.set_identity(&p.server_name, &p.server_description, p.owner_uid, p.public_listing, cx)
    });
    // Keep the server bar tile's name in step too.
    model.servers.update(cx, |s, cx| s.rename(server, &p.server_name, &p.server_description, cx));
}

// ── Invites ─────────────────────────────────────────────────────────────────

pub fn invite_list_received(model: &Model, p: &InviteListReceivedPayload, cx: &mut App) {
    if !p.success {
        return;
    }
    let moderation = community(model, ServerId::from_wire(&p.server_id), cx).moderation;
    moderation.update(cx, |m, cx| m.set_invites(p.invites.iter().map(Invite::from).collect(), p.truncated, cx));
}

pub fn invite_create_responded(model: &Model, p: &InviteCreateRespondedPayload, cx: &mut App) {
    if let Some(invite) = p.invite.as_ref().filter(|_| p.success) {
        let moderation = community(model, ServerId::from_wire(&p.server_id), cx).moderation;
        moderation.update(cx, |m, cx| m.upsert_invite(Invite::from(invite), cx));
    } else if !p.success && p.request_id == 0 {
        // A request with an id (a personal invite) reports to its caller instead.
        model.toasts.update(cx, |t, cx| t.error(or_fallback(&p.message, "Failed to create invite"), None, cx));
    }
}

pub fn invite_revoke_responded(model: &Model, p: &InviteRevokeRespondedPayload, cx: &mut App) {
    if p.success {
        let moderation = community(model, ServerId::from_wire(&p.server_id), cx).moderation;
        moderation.update(cx, |m, cx| m.remove_invite(&p.code, cx));
    } else {
        model.toasts.update(cx, |t, cx| t.error(or_fallback(&p.message, "Failed to revoke invite"), None, cx));
    }
}

// ── Pictures ────────────────────────────────────────────────────────────────

pub fn server_picture_update_responded(model: &Model, p: &ServerPictureUpdateRespondedPayload, cx: &mut App) {
    // An open picture editor shows its own refusal. Success: the broadcast
    // (`server_picture_changed`) moves the version, and the editor closes on this answer.
    let server = ServerId::from_wire(&p.server_id);
    if !p.success && !model.servers.read(cx).picture_saves_in_flight.contains(&server) {
        model
            .toasts
            .update(cx, |t, cx| t.error("Couldn't update server picture", Some(p.message.clone().into()), cx));
    }
}

pub fn server_picture_changed(model: &Model, p: &ServerPictureChangedPayload, cx: &mut App) {
    model
        .servers
        .update(cx, |s, cx| s.set_picture_version(ServerId::from_central(p.server_id), &p.version, cx));
}

pub fn server_picture_received(model: &Model, p: ServerPictureReceivedPayload, cx: &mut App) {
    // Empty data means the community has no picture set (or the id is unknown). A fetch
    // for a version that is no longer current is dropped by the store.
    if p.data.is_empty() {
        return;
    }
    model
        .servers
        .update(cx, |s, cx| s.set_picture_data(ServerId::from_central(p.server_id), &p.version, p.data.into(), cx));
}

// ── Threads & Forums ────────────────────────────────────────────────────────

fn sync_parent_message_thread(model: &Model, server: ServerId, thread: &Thread, cx: &mut App) {
    if let Some(slice) = model.chat.channels.read(cx).get(server, &thread.parent_channel_id).cloned() {
        let summary = Arc::new(thread.summary());
        slice.update(cx, |s, cx| {
            s.apply_thread_summary(thread.parent_message_id, &thread.id, Some(summary), cx);
        });
    }
}

pub fn thread_create_responded(model: &Model, p: &ThreadCreateRespondedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    if !p.success {
        model.toasts.update(cx, |t, cx| {
            t.error(or_fallback(&p.message, "Couldn't create thread"), None, cx)
        });
        return;
    }
    if let Some(th) = p.thread.as_ref() {
        let thread = Thread::from(th);
        let comm = community(model, server, cx);
        comm.threads.update(cx, |t, cx| t.upsert(thread.clone(), false, cx));
        sync_parent_message_thread(model, server, &thread, cx);
        // Auto-open the thread/post the user just created if they are still on its parent channel.
        let on_parent = {
            let nav = model.nav.read(cx);
            nav.active_server == Some(server) && nav.active_channel.as_ref() == Some(&thread.parent_channel_id)
        };
        if on_parent {
            actions::threads::open_thread(server, thread.parent_channel_id, thread.id, cx);
        }
    }
}

pub fn thread_created(model: &Model, p: &ThreadCreatedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let own_uid = model.auth.read(cx).uid;
    let mut thread = Thread::from(&p.thread);
    if own_uid > 0 && thread.creator_uid == own_uid {
        thread.joined = true;
    }
    let comm = community(model, server, cx);
    comm.threads.update(cx, |t, cx| t.upsert(thread.clone(), true, cx));
    sync_parent_message_thread(model, server, &thread, cx);
}

pub fn thread_list_received(model: &Model, p: &ThreadListReceivedPayload, cx: &mut App) {
    if !p.success {
        return;
    }
    let server = ServerId::from_wire(&p.server_id);
    let list: Vec<Thread> = p.threads.iter().map(Thread::from).collect();
    let comm = community(model, server, cx);
    comm.threads.update(cx, |t, cx| {
        t.merge_list(&p.parent_channel_id, p.archived, list, false, cx);
    });
}

pub fn thread_update_responded(model: &Model, p: &ThreadUpdateRespondedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    if !p.success {
        model.toasts.update(cx, |t, cx| {
            t.error(or_fallback(&p.message, "Couldn't update thread"), None, cx)
        });
        return;
    }
    if let Some(th) = p.thread.as_ref() {
        let thread = Thread::from(th);
        let comm = community(model, server, cx);
        comm.threads.update(cx, |t, cx| t.upsert(thread.clone(), false, cx));
        sync_parent_message_thread(model, server, &thread, cx);
    }
}

pub fn thread_updated(model: &Model, p: &ThreadUpdatedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let thread = Thread::from(&p.thread);
    let comm = community(model, server, cx);
    comm.threads.update(cx, |t, cx| t.upsert(thread.clone(), true, cx));
    sync_parent_message_thread(model, server, &thread, cx);
}

pub fn thread_delete_responded(model: &Model, p: &ThreadDeleteRespondedPayload, cx: &mut App) {
    if !p.success {
        model.toasts.update(cx, |t, cx| {
            t.error(or_fallback(&p.message, "Couldn't delete thread"), None, cx)
        });
    }
}

pub fn thread_deleted(model: &Model, p: &ThreadDeletedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let comm = community(model, server, cx);
    comm.threads.update(cx, |t, cx| {
        t.remove(&p.thread_id, cx);
    });
    if let Some(slice) = model.chat.channels.read(cx).get(server, &p.parent_channel_id).cloned() {
        slice.update(cx, |s, cx| {
            s.apply_thread_summary(p.parent_message_id, &p.thread_id, None, cx);
        });
    }
    let close = {
        let nav = model.nav.read(cx);
        nav.active_server == Some(server) && nav.active_thread.as_deref() == Some(p.thread_id.as_str())
    };
    if close {
        model.nav.update(cx, |nav, cx| nav.close_thread(cx));
    }
    model.chat.channels.update(cx, |c, cx| c.purge(server, &p.thread_id.clone().into(), cx));
}

pub fn thread_members_received(model: &Model, p: &ThreadMembersReceivedPayload, cx: &mut App) {
    if !p.success {
        return;
    }
    let server = ServerId::from_wire(&p.server_id);
    let comm = community(model, server, cx);
    comm.threads.update(cx, |t, cx| {
        t.set_members(p.thread_id.clone().into(), p.member_uids.clone(), cx);
    });
    // Ensure member info is loaded into the roster for any uids not yet paged in.
    if !p.member_uids.is_empty() {
        comm.roster.update(cx, |r, cx| {
            for &uid in &p.member_uids {
                r.want(uid, cx);
            }
        });
    }
}

pub fn thread_member_updated(model: &Model, p: &ThreadMemberUpdatedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let own_uid = model.auth.read(cx).uid;
    let is_self = own_uid > 0 && p.uid == own_uid;
    let comm = community(model, server, cx);
    comm.threads.update(cx, |t, cx| {
        t.note_member_updated(&p.thread_id, p.uid, is_self, p.joined, p.member_count, cx);
    });
    if p.joined && p.uid > 0 {
        comm.roster.update(cx, |r, cx| r.want(p.uid, cx));
    }
}

pub fn forum_tags_updated(model: &Model, p: &ForumTagsUpdatedPayload, cx: &mut App) {
    let server = ServerId::from_wire(&p.server_id);
    let tags: Vec<ForumTag> = p.tags.iter().map(ForumTag::from).collect();
    let comm = community(model, server, cx);
    comm.channels.update(cx, |c, cx| c.set_forum_tags(&p.channel_id, tags, cx));
}
