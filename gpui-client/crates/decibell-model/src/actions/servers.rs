//! Communities: opening, joining, leaving, the roster's requests, invite lookups
//! (`features/servers/openServer.ts`, `ServerBrowseView.tsx`, `ServerBar.tsx`,
//! `useServerEvents.ts`' `refetchRoster`, `features/members/memberLookup.ts`).

use decibell_core::api;
use gpui::{App, SharedString};

use crate::Model;
use crate::call::{call, offer_retrust};
use crate::error::{CertMismatch, UiError};
use crate::ids::ServerId;
use crate::invite_link::parse_invite_link;
use crate::stores::community::MemberRequest;
use crate::stores::invites::ResolvedInvite;
use crate::stores::navigation::ActiveView;
use crate::stores::overlays::Retry;
use crate::stores::roster_order::{ROSTER_FIRST_PAGE, ROSTER_PAGE};

/// Ask central for the public directory; the answer is `server_list_received`.
pub fn request_server_list(cx: &mut App) {
    call(cx, api::servers::request_server_list(), |result, _| {
        if let Err(e) = result {
            log::debug!("request_server_list: {e}");
        }
    });
}

/// Show a community (`openServer`): make it the active one, switch to the server view,
/// and land on a channel. The current channel stays if it belongs to this community;
/// otherwise the first text channel. With no channels yet (a join in flight) there is
/// nothing to pick: the authentication answer's handler selects the first text channel
/// once it lands, because the community is active by then.
pub fn open_server(server: ServerId, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let current = model.nav.read(cx).active_channel.clone();
    model.nav.update(cx, |nav, cx| {
        nav.set_active_server(Some(server), cx);
        nav.set_active_view(ActiveView::Server, cx);
    });
    let (holds_current, first_text) = match model.community(server, cx) {
        Some(community) => {
            let channels = community.channels.read(cx);
            (
                current.as_ref().is_some_and(|id| channels.contains(id)),
                channels.first_text().map(|c| c.id.clone()),
            )
        }
        None => (false, None),
    };
    if holds_current {
        return;
    }
    // Clear first: a stale channel from another community must never sit under this one.
    model.nav.update(cx, |nav, cx| {
        nav.set_active_channel(None, cx);
        if let Some(first_text) = first_text {
            nav.set_active_channel(Some(first_text), cx);
        }
    });
}

/// Switch directly to the Home / Friends page.
pub fn go_home(cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.nav.update(cx, |nav, cx| {
        nav.set_active_server(None, cx);
        nav.set_active_channel(None, cx);
        nav.set_active_view(ActiveView::Home, cx);
    });
}

/// The server bar's Home tile: when returning from a server or Browse, lands back on the
/// previously open DM conversation if the user left from a DM; clicking Home while already
/// in a DM goes to the Friends / Home page.
pub fn open_home(cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let (current_view, last_home_was_dm) = {
        let nav = model.nav.read(cx);
        (nav.active_view, nav.last_home_was_dm)
    };
    let has_active_dm = model.dm.list.read(cx).active_peer.is_some();
    let target_view = if !matches!(current_view, ActiveView::Home | ActiveView::Dm)
        && last_home_was_dm
        && has_active_dm
    {
        ActiveView::Dm
    } else {
        ActiveView::Home
    };
    model.nav.update(cx, |nav, cx| {
        nav.set_active_server(None, cx);
        nav.set_active_channel(None, cx);
        nav.set_active_view(target_view, cx);
    });
}

/// Join a community from the directory (`handleConnect`): connect, then show it. A
/// certificate that no longer matches its pin opens the re-trust prompt instead of an
/// error (`done` then gets `Ok`). `done`: the browse view clears its "connecting" state
/// and shows a failure inline (as `String(err)`: [`UiError::js_string`]).
pub fn connect(
    server: ServerId,
    host: String,
    port: i32,
    cx: &mut App,
    done: impl FnOnce(Result<(), UiError>, &mut App) + 'static,
) {
    let args = api::servers::ConnectToCommunityArgs { server_id: server.wire(), host, port };
    call(cx, api::servers::connect_to_community(args), move |result, cx| match result {
        Ok(()) => {
            open_server(server, cx);
            done(Ok(()), cx);
        }
        Err(e) if offer_retrust(&e, None, cx) => done(Ok(()), cx),
        Err(e) => done(Err(e), cx),
    });
}

/// Join with an invite at a known endpoint (`handleRedeemInvite`'s last step, the
/// deep-link prompt, an invite card's Join). The connection opens under the provisional
/// id `"host:port"`; the community's answer re-keys it onto central's id
/// (`events/servers.rs`), and the active community follows.
pub fn redeem_invite(
    host: String,
    port: u16,
    code: String,
    cx: &mut App,
    done: impl FnOnce(Result<(), UiError>, &mut App) + 'static,
) {
    redeem_invite_retrying(host, port, code, None, cx, done)
}

/// [`redeem_invite`] whose certificate prompt, when the community's certificate no longer
/// matches its pin, runs `retry` after "Trust new certificate" (`handleCertMismatch(err, join)`:
/// an invite card's Join joins again). The prompt counts as handled: `done` gets `Ok`.
pub fn redeem_invite_retrying(
    host: String,
    port: u16,
    code: String,
    retry: Option<Retry>,
    cx: &mut App,
    done: impl FnOnce(Result<(), UiError>, &mut App) + 'static,
) {
    if let Some(joined) = connected_at(&host, port, cx) {
        open_server(joined, cx);
        done(Ok(()), cx);
        return;
    }
    let server = ServerId::from_wire(&format!("{host}:{port}"));
    let args = api::servers::RedeemInviteArgs {
        server_id: server.wire(),
        host,
        port: port as i32,
        invite_code: code,
    };
    call(cx, api::servers::redeem_invite(args), move |result, cx| settle_redeem(server, result, retry, cx, done));
}

/// A community this device is connected to at host:port. A join by invite of one already
/// joined opens it: a second session would take the first one's place at the community (the
/// core's re-key drops the older client), and the user's voice channel and stream with it.
pub fn connected_at(host: &str, port: u16, cx: &App) -> Option<ServerId> {
    let model = cx.try_global::<Model>()?;
    let servers = model.servers.read(cx);
    model.connections.read(cx).connected().find(|id| {
        servers.get(*id).is_some_and(|s| s.port == port as i32 && s.host.eq_ignore_ascii_case(host))
    })
}

/// What a redeem's answer does: open the community, or offer the re-trust prompt (with `retry`),
/// or hand the error on.
pub(crate) fn settle_redeem(
    server: ServerId,
    result: Result<(), UiError>,
    retry: Option<Retry>,
    cx: &mut App,
    done: impl FnOnce(Result<(), UiError>, &mut App) + 'static,
) {
    match result {
        Ok(()) => {
            open_server(server, cx);
            done(Ok(()), cx);
        }
        Err(e) if offer_retrust(&e, retry, cx) => done(Ok(()), cx),
        Err(e) => done(Err(e), cx),
    }
}

/// Leave a community. The answer is `mod_action_responded` with action `leave`, which
/// marks it disconnected and shows the browse view.
pub fn leave(server: ServerId, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    // FEATURES 4: the owner can't leave (transfer ownership first). No way in offers it; a
    // leave asked anyway is never sent (the community would refuse it).
    if model.is_owner(server, cx) {
        log::warn!("[servers] leave {}: we own it, not sent", server.wire());
        return;
    }
    // The tile and the view stay until the community answers (`mod_action_responded`): a
    // refusal, a leave that can't go out or no answer leaves everything as it was (A-16).
    if !model.connections.update(cx, |c, cx| c.start_leaving(server, cx)) {
        return;
    }
    let args = api::community::LeaveServerArgs { server_id: server.wire() };
    call(cx, api::community::leave_server(args), move |result, cx| {
        if let Err(e) = result {
            log::error!("leave_server: {e}");
            leave_failed(server, Some(e.plain()), cx);
        }
    });
    cx.spawn(async move |cx| {
        cx.background_executor().timer(LEAVE_TIMEOUT).await;
        cx.update(|cx| {
            if cx.try_global::<Model>().is_some_and(|m| m.connections.read(cx).is_leaving(server)) {
                leave_failed(server, Some("The server didn't answer. You're still a member.".into()), cx);
            }
        });
    })
    .detach();
}

/// How long a leave waits for the community's answer.
pub const LEAVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// A leave that ended without leaving (it couldn't be sent, or got no answer): the dialog that
/// waited for it closes, and the toast says why. A refusal comes with the community's own words
/// (`mod_action_responded`).
pub(crate) fn leave_failed(server: ServerId, why: Option<SharedString>, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    if !model.connections.update(cx, |c, cx| c.end_leaving(server, cx)) {
        return;
    }
    close_leave_dialog(&model, cx);
    let name = model.servers.read(cx).get(server).map(|s| s.name.to_string()).unwrap_or_else(|| "the server".into());
    model.toasts.update(cx, |t, cx| t.error(SharedString::from(format!("Couldn't leave {name}")), why, cx));
}

/// The "Leave server" confirmation waits on screen while a leave is out: it goes when the leave
/// ends, whichever way.
pub(crate) fn close_leave_dialog(model: &Model, cx: &mut App) {
    if model.overlays.read(cx).is_open(crate::stores::overlays::modal::LEAVE_SERVER_CONFIRM) {
        model.overlays.update(cx, |o, cx| o.close_modal(cx));
    }
}

/// A clicked or forwarded `decibell://invite/…` link (`openInviteLink`, the
/// `deep_link_received` listener): the confirm-then-join prompt reads
/// `ServersStore::pending_invite`. False when the link doesn't parse.
pub fn open_invite_link(url: &str, cx: &mut App) -> bool {
    let Some(parsed) = parse_invite_link(url) else {
        log::warn!("[deep-link] could not parse: {url}");
        return false;
    };
    let Some(model) = cx.try_global::<Model>().cloned() else { return false };
    model.servers.update(cx, |s, cx| s.set_pending_invite(Some(parsed), cx));
    true
}

/// A tile saw a picture version without bytes (`ServerBar`'s fetch effect): ask central
/// for the picture; it arrives as `server_picture_received`.
pub fn fetch_server_picture(server: ServerId, cx: &mut App) {
    let Some(server_id) = server.central() else { return };
    let args = api::servers::FetchServerPictureArgs { server_id };
    call(cx, api::servers::fetch_server_picture(args), |result, _| {
        if let Err(e) = result {
            log::debug!("fetch_server_picture: {e}");
        }
    });
}

/// Trust the certificate a server now presents (the re-trust prompt's confirm,
/// `CertMismatchModal.trust`): the prompt closes and the notice's retry runs; a failure is a
/// toast and the prompt stays. `done` runs either way (the prompt's busy state ends).
pub fn trust_certificate(cert: CertMismatch, retry: Option<Retry>, cx: &mut App, done: impl FnOnce(&mut App) + 'static) {
    let args = api::servers::TrustCertificateArgs {
        host: cert.host.to_string(),
        port: cert.port,
    };
    call(cx, api::servers::trust_certificate(args), move |result, cx| {
        match result {
            Ok(()) => {
                if let Some(model) = cx.try_global::<Model>().cloned() {
                    model.overlays.update(cx, |o, cx| o.set_cert_mismatch(None, cx));
                }
                if let Some(retry) = retry {
                    retry(cx);
                }
            }
            // `toast.error("Couldn't re-trust certificate", String(err))`: the body keeps JS's
            // "Error: " prefix, as `String(err)` gives it.
            Err(e) => {
                if let Some(model) = cx.try_global::<Model>().cloned() {
                    model.toasts.update(cx, |t, cx| t.error("Couldn't re-trust certificate", Some(e.js_string()), cx));
                }
            }
        }
        done(cx);
    });
}

/// A community the core can't get into (A-13: its tile, or Browse's card, clicked; a
/// certificate trusted): a changed certificate opens the re-trust prompt again, whose
/// confirm comes back here; anything else tries again now (the core's connect loop skips
/// the rest of its back-off, or starts again when it had stopped).
pub fn retry_connect(server: ServerId, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    let cert = model.connections.read(cx).trouble(server).and_then(|t| t.cert.clone());
    if let Some(cert) = cert {
        // Trusted: the pin is forgotten; the loop starts again.
        let retry: Retry = std::rc::Rc::new(move |cx: &mut App| retry_connect_now(server, cx));
        model.overlays.update(cx, |o, cx| {
            o.set_cert_mismatch(Some(crate::stores::overlays::CertMismatchNotice { cert, retry: Some(retry) }), cx)
        });
        return;
    }
    retry_connect_now(server, cx);
}

/// Ask the core to try `server` again now, whatever stopped it (the re-trust prompt's Trust
/// lands here: a changed certificate's trouble must not open the prompt again); the tile shows
/// "Connecting…" until the next answer or failure.
pub fn retry_connect_now(server: ServerId, cx: &mut App) {
    let Some(model) = cx.try_global::<Model>().cloned() else { return };
    model.connections.update(cx, |c, cx| c.clear_trouble(server, cx));
    let Some((host, port)) = model.servers.read(cx).get(server).map(|s| (s.host.to_string(), s.port)) else {
        log::warn!("[connections] retry: {} is not a known community", server.wire());
        return;
    };
    let args = api::servers::RetryCommunityArgs { server_id: server.wire(), host, port };
    call(cx, api::servers::retry_community(args), move |result: Result<(), UiError>, _| {
        if let Err(e) = result {
            log::error!("retry_community: {e}");
        }
    });
}

/// The roster's page sizes: [`ROSTER_FIRST_PAGE`] then [`ROSTER_PAGE`] (a self-test may ask for
/// smaller ones, `fixtures` only: audit 2, A-17).
fn roster_pages() -> (i32, i32) {
    #[cfg(feature = "fixtures")]
    return crate::test_seams::roster_pages((ROSTER_FIRST_PAGE, ROSTER_PAGE));
    #[cfg(not(feature = "fixtures"))]
    (ROSTER_FIRST_PAGE, ROSTER_PAGE)
}

/// The roster's requests (`Communities` hands this to every `Roster`).
pub(crate) fn send_member_request(server: ServerId, request: MemberRequest, cx: &mut App) {
    let server_id = server.wire();
    let first_page = request == MemberRequest::FirstPage;
    let (first_limit, next_limit) = roster_pages();
    let args = match request {
        MemberRequest::FirstPage => api::community::ListMembersArgs {
            server_id,
            after: Some(String::new()),
            limit: Some(first_limit),
            uids: None,
        },
        MemberRequest::NextPage { after } => api::community::ListMembersArgs {
            server_id,
            after: Some(after.to_string()),
            limit: Some(next_limit),
            uids: None,
        },
        MemberRequest::Lookup(uids) => api::community::ListMembersArgs {
            server_id,
            after: None,
            limit: None,
            uids: Some(uids),
        },
    };
    call(cx, api::community::list_members(args), move |result: Result<(), UiError>, cx| {
        let Err(e) = result else { return };
        log::error!("list_members: {e}");
        // Not sent (the connection is gone): the reconnect's first page starts over.
        if let Some(community) = cx.try_global::<Model>().and_then(|m| m.community(server, cx)) {
            community.roster.update(cx, |roster, cx| {
                if first_page {
                    roster.set_refetching(false, cx);
                } else {
                    roster.set_loading_more(false, cx);
                }
            });
        }
    });
}

/// The invite cards' lookup (`InviteResolve`'s resolver).
pub(crate) fn resolve_invite(code: SharedString, cx: &mut App) {
    let args = api::servers::ResolveInviteCodeArgs { code: code.to_string() };
    call(cx, api::servers::resolve_invite_code(args), move |result, cx| {
        let result = result.map(|r| ResolvedInvite {
            host: r.host.into(),
            port: r.port,
            code: r.code.into(),
            server_id: r.server_id,
            server_name: r.server_name.into(),
            server_description: r.server_description.into(),
            member_count: r.member_count,
            picture_version: r.picture_version.into(),
        });
        if let Some(model) = cx.try_global::<Model>().cloned() {
            model.invites.update(cx, |invites, cx| invites.finish(code, result, cx));
        }
    });
}

/// Tell central to drop a membership a community no longer honours (auto-rejoin refused:
/// kicked or banned while offline).
pub(crate) fn request_drop_membership(server: ServerId, cx: &mut App) {
    let args = api::servers::DropMembershipArgs { server_id: server.wire() };
    call(cx, api::servers::request_drop_membership(args), |result: Result<(), UiError>, _| {
        if let Err(e) = result {
            log::error!("[auto-rejoin] request_drop_membership: {e}");
        }
    });
}


#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use decibell_core::api::CoreError;
    use gpui::TestAppContext;

    use super::*;
    use crate::stores::toasts::Severity;

    /// `handleCertMismatch(err, join)`: a community whose certificate no longer matches its pin
    /// opens the prompt holding the join as its retry, and the join counts as handled.
    #[gpui::test]
    fn a_refused_certificate_offers_the_prompt_with_the_join_as_its_retry(cx: &mut TestAppContext) {
        let model = cx.update(|cx| Model::init(cx, None));
        let ran = Rc::new(Cell::new(0));
        let retry: Retry = {
            let ran = ran.clone();
            Rc::new(move |_: &mut App| ran.set(ran.get() + 1))
        };
        let error: UiError = CoreError::other("connect: CERT_MISMATCH:127.0.0.12:8082:ab12").into();
        let settled = Rc::new(Cell::new(None));
        cx.update(|cx| {
            let settled = settled.clone();
            settle_redeem(ServerId::from_wire("127.0.0.12:8082"), Err(error), Some(retry), cx, move |r, _| settled.set(Some(r.is_ok())))
        });
        assert_eq!(settled.get(), Some(true), "the prompt is the answer: no error under the card");
        let notice = model.overlays.read_with(cx, |o, _| o.cert_mismatch.clone()).expect("the prompt");
        assert_eq!((&*notice.cert.host, notice.cert.port, &*notice.cert.fingerprint), ("127.0.0.12", 8082, "ab12"));
        cx.update(|cx| (notice.retry.expect("the join as the retry"))(cx));
        assert_eq!(ran.get(), 1);

        // Any other failure is the caller's to show; no prompt.
        model.overlays.update(cx, |o, cx| o.set_cert_mismatch(None, cx));
        cx.update(|cx| {
            let settled = settled.clone();
            settle_redeem(ServerId::from_wire("127.0.0.12:8082"), Err(CoreError::other("Invalid invite").into()), None, cx, move |r, _| {
                settled.set(Some(r.is_ok()))
            })
        });
        assert_eq!(settled.get(), Some(false));
        assert!(model.overlays.read_with(cx, |o, _| o.cert_mismatch.is_none()));
    }

    /// `toast.error("Couldn't re-trust certificate", String(err))`, and the prompt's wait ends
    /// (`finally { setBusy(false) }`); the prompt stays open.
    #[gpui::test]
    fn a_failed_re_trust_is_the_renderers_toast(cx: &mut TestAppContext) {
        let model = cx.update(|cx| Model::init(cx, None));
        let cert = CertMismatch { host: "127.0.0.1".into(), port: 18080, fingerprint: "ab".into() };
        model.overlays.update(cx, |o, cx| {
            o.set_cert_mismatch(Some(crate::stores::overlays::CertMismatchNotice { cert: cert.clone(), retry: None }), cx)
        });
        let ended = Rc::new(Cell::new(false));
        cx.update(|cx| {
            let ended = ended.clone();
            trust_certificate(cert, None, cx, move |_| ended.set(true))
        });
        cx.run_until_parked();
        assert!(ended.get());
        let toasts: Vec<(Severity, String, Option<String>)> = model.toasts.read_with(cx, |t, _| {
            t.toasts().iter().map(|t| (t.severity, t.title.to_string(), t.body.as_ref().map(|b| b.to_string()))).collect()
        });
        assert_eq!(
            toasts,
            vec![(Severity::Error, "Couldn't re-trust certificate".to_string(), Some("Error: Not connected to central server".to_string()))]
        );
        assert!(model.overlays.read_with(cx, |o, _| o.cert_mismatch.is_some()), "the prompt stays");
    }

    #[gpui::test]
    fn open_home_remembers_dm_or_friends_state_across_server_switches(cx: &mut TestAppContext) {
        let model = cx.update(|cx| Model::init(cx, None));
        let server = ServerId::from_wire("42");

        // Starting on Friends (Home): leaving for a server and pressing Home returns to Friends.
        cx.update(|cx| open_server(server, cx));
        assert_eq!(model.nav.read_with(cx, |n, _| n.active_view), ActiveView::Server);
        cx.update(open_home);
        assert_eq!(model.nav.read_with(cx, |n, _| (n.active_view, n.active_server)), (ActiveView::Home, None));

        // Open a DM, switch to a server, press Home -> lands back on the same DM conversation.
        cx.update(|cx| crate::actions::dm::open_dm(7, "alice".into(), cx));
        assert_eq!(model.nav.read_with(cx, |n, _| (n.active_view, n.last_home_was_dm)), (ActiveView::Dm, true));
        assert_eq!(model.dm.list.read_with(cx, |l, _| l.active_peer), Some(7));

        cx.update(|cx| open_server(server, cx));
        assert_eq!(model.nav.read_with(cx, |n, _| (n.active_view, n.active_server, n.last_home_was_dm)), (ActiveView::Server, Some(server), true));

        cx.update(open_home);
        assert_eq!(model.nav.read_with(cx, |n, _| (n.active_view, n.active_server)), (ActiveView::Dm, None));
        assert_eq!(model.dm.list.read_with(cx, |l, _| l.active_peer), Some(7));

        // Pressing Home while already in a DM switches to Friends and remembers Home.
        cx.update(open_home);
        assert_eq!(model.nav.read_with(cx, |n, _| (n.active_view, n.last_home_was_dm)), (ActiveView::Home, false));

        // Leaving from Friends to a server and pressing Home returns to Friends (not the old DM).
        cx.update(|cx| open_server(server, cx));
        cx.update(open_home);
        assert_eq!(model.nav.read_with(cx, |n, _| n.active_view), ActiveView::Home);

        // If the active DM peer was cleared (e.g. sign-out) while away, Home falls back to Friends.
        cx.update(|cx| crate::actions::dm::open_dm(9, "bob".into(), cx));
        cx.update(|cx| open_server(server, cx));
        model.dm.list.update(cx, |l, cx| l.set_active(None, cx));
        cx.update(open_home);
        assert_eq!(model.nav.read_with(cx, |n, _| n.active_view), ActiveView::Home);
    }
}
