//! The message router against hand-built event sequences, through the real queue and
//! pump (`Model::init` without the core: every core call answers "not running").

use std::time::Duration;

use decibell_core::events::*;
use gpui::{Entity, TestAppContext};

use crate::Model;
use crate::chat::drafts::DraftKey;
use crate::chat::history::{HistoryRequest, WaitKey};
use crate::chat::slice::MessageSlice;
use crate::ids::ServerId;
use crate::pump::Incoming;
use crate::stores::navigation::ActiveView;
use crate::stores::permissions::perm;

const ME: i64 = 7;

fn gaming() -> ServerId {
    ServerId::from_central(1)
}

fn deliver(model: &Model, cx: &mut TestAppContext, events: impl IntoIterator<Item = CoreEvent>) {
    for event in events {
        model.sink().queue().push(Incoming::Core(event));
    }
    cx.run_until_parked();
}

fn channel(id: &str, slowmode: i32, perms: u64) -> ChannelInfoPayload {
    ChannelInfoPayload {
        id: id.into(),
        name: id.into(),
        r#type: "text".into(),
        voice_bitrate_kbps: 0,
        retention_days_text: 0,
        retention_days_image: 0,
        retention_days_video: 0,
        retention_days_document: 0,
        retention_days_audio: 0,
        my_permissions: perms,
        slowmode_seconds: slowmode,
        encrypted: false,
        permissions_synced: false,
        category_sync: false,
        topic: String::new(),
        forum_tags: vec![],
        default_auto_archive_minutes: 0,
        default_forum_sort: 0,
        require_forum_tag: false,
        last_message_id: 0,
        voice_user_limit: 0,
    }
}

const SEND: u64 = perm::VIEW_CHANNEL | perm::SEND_MESSAGES | perm::READ_HISTORY;

fn auth_ok(channels: Vec<ChannelInfoPayload>) -> CoreEvent {
    CoreEvent::CommunityAuthResponded(CommunityAuthRespondedPayload {
        server_id: "1".into(),
        requested_server_id: "1".into(),
        host: "127.0.0.11".into(),
        port: 8082,
        success: true,
        message: String::new(),
        channels,
        error_code: String::new(),
        server_name: "Daily Gaming".into(),
        server_description: "d".into(),
        owner_username: "alice".into(),
        owner_uid: 1,
        attachment_port: 0,
        max_attachment_bytes: 0,
        public_listing: true,
        rejoin: false,
        threads: vec![],
        read_states: vec![],
    })
}

fn stored(id: i64, sender_uid: i64, content: &str, nonce: &str) -> ChannelMessagePayload {
    ChannelMessagePayload {
        id,
        sender: format!("u{sender_uid}"),
        sender_uid,
        channel_id: "general".into(),
        content: content.into(),
        timestamp: 1_764_000_000 + id,
        attachments: vec![],
        nonce: nonce.into(),
        edited_at: 0,
        reply_to: 0,
        reply_to_sender: String::new(),
        reply_to_sender_uid: 0,
        reply_to_content: String::new(),
        reply_to_attachment_kinds: vec![],
        encrypted: false,
        decrypt_error: String::new(),
        encrypted_attachments: vec![],
        suppress_embeds: false,
        thread_id: String::new(),
        thread_name: String::new(),
        thread_message_count: 0,
        thread_archived: false,
        thread_last_activity_at: 0,
        thread_locked: false,
        mentions_everyone: false,
        mentioned_uids: vec![],
        mentioned_role_ids: vec![],
        reactions: vec![],
    }
}

fn live(channel: &str, id: i64, sender_uid: i64, content: &str, nonce: &str) -> CoreEvent {
    CoreEvent::MessageReceived(MessageReceivedPayload {
        context: channel.into(),
        server_id: "1".into(),
        sender: format!("u{sender_uid}"),
        sender_uid,
        recipient: String::new(),
        recipient_uid: 0,
        content: content.into(),
        timestamp: (1_764_000_000 + id).to_string(),
        id,
        attachments: vec![],
        nonce: nonce.into(),
        edited_at: 0,
        reply_to: 0,
        reply_to_sender: String::new(),
        reply_to_sender_uid: 0,
        reply_to_content: String::new(),
        reply_to_attachment_kinds: vec![],
        encrypted: false,
        decrypt_error: String::new(),
        encrypted_attachments: vec![],
        suppress_embeds: false,
        thread_id: String::new(),
        thread_name: String::new(),
        thread_message_count: 0,
        thread_archived: false,
        thread_last_activity_at: 0,
        thread_locked: false,
        mentions_everyone: false,
        mentioned_uids: vec![],
        mentioned_role_ids: vec![],
        reactions: vec![],
    })
}

fn dm(id: i64, sender_uid: i64, recipient_uid: i64, content: &str, nonce: &str) -> CoreEvent {
    let mut e = live("dm", id, sender_uid, content, nonce);
    if let CoreEvent::MessageReceived(p) = &mut e {
        p.server_id = String::new();
        p.recipient = format!("u{recipient_uid}");
        p.recipient_uid = recipient_uid;
    }
    e
}

fn history(range: std::ops::RangeInclusive<i64>, before_id: i64, has_more: bool) -> CoreEvent {
    CoreEvent::ChannelHistoryReceived(ChannelHistoryReceivedPayload {
        server_id: "1".into(),
        channel_id: "general".into(),
        messages: range.rev().map(|id| stored(id, 2, &format!("m{id}"), "")).collect(),
        has_more,
        has_more_after: false,
        around_id: 0,
        after_id: 0,
        before_id,
    })
}

fn signed_in(cx: &mut TestAppContext, channels: Vec<ChannelInfoPayload>) -> Model {
    let model = cx.update(|cx| Model::init(cx, None));
    deliver(
        &model,
        cx,
        [
            CoreEvent::LoginSucceeded(LoginSucceededPayload { username: "perf2".into(), uid: ME, renames: true, devices: true }),
            auth_ok(channels),
        ],
    );
    model
}

fn general(model: &Model, cx: &mut TestAppContext) -> Option<Entity<MessageSlice>> {
    cx.read(|cx| model.chat.channels.read(cx).get(gaming(), "general").cloned())
}

fn ids(slice: &Entity<MessageSlice>, cx: &mut TestAppContext) -> Vec<i64> {
    slice.read_with(cx, |s, _| s.rows().iter().map(|m| m.id).collect())
}

fn toasts(model: &Model, cx: &mut TestAppContext) -> Vec<(String, Option<String>)> {
    model.toasts.read_with(cx, |t, _| t.toasts().iter().map(|t| (t.title.to_string(), t.body.as_ref().map(|b| b.to_string()))).collect())
}

#[gpui::test]
fn live_messages_pages_and_our_echo(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    // Never loaded, nothing in flight: not cached.
    deliver(&model, cx, [live("general", 100, 2, "hi", "")]);
    assert!(general(&model, cx).is_none());
    // The newest page, then live traffic.
    deliver(&model, cx, [history(51..=100, 0, true), live("general", 101, 2, "x", "")]);
    let slice = general(&model, cx).unwrap();
    assert_eq!(ids(&slice, cx), (51..=101).collect::<Vec<_>>());
    slice.read_with(cx, |s, _| assert!(s.fetched && s.has_more_before && !s.loading));
    // An older page.
    deliver(&model, cx, [history(1..=50, 51, false)]);
    assert_eq!(ids(&slice, cx).len(), 101);
    slice.read_with(cx, |s, _| assert!(!s.has_more_before));
    // Our send: the bubble, then its echo (another device of ours would echo the same).
    model.nav.update(cx, |nav, cx| {
        nav.set_active_server(Some(gaming()), cx);
        nav.set_active_view(ActiveView::Server, cx);
        nav.set_active_channel(Some("general".into()), cx);
    });
    let outcome = cx.update(|cx| crate::actions::chat::send_message(gaming(), "general".into(), "  hello  ", 0, cx));
    let crate::actions::chat::SendOutcome::Sent { nonce } = outcome else { panic!("{outcome:?}") };
    slice.read_with(cx, |s, _| {
        let b = s.rows().last().unwrap();
        assert!(b.pending && &*b.content == "hello" && b.sent_after_id == 101);
        assert_eq!(b.nonce.as_ref(), Some(&nonce));
    });
    cx.run_until_parked();
    // The send failed ("not running"): the bubble went, the text is back, a toast says so.
    assert_eq!(ids(&slice, cx).last(), Some(&101));
    assert_eq!(&*model.chat.drafts.read_with(cx, |d, _| d.get(&DraftKey::Channel(gaming(), "general".into()))), "hello");
    assert!(toasts(&model, cx).iter().any(|(t, _)| t == "Failed to send message"));
}

#[gpui::test]
fn a_refusal_withdraws_the_bubble_and_corrects_slowmode(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 30, SEND)]);
    deliver(&model, cx, [history(1..=10, 0, false)]);
    let slice = general(&model, cx).unwrap();
    // Our own message (from another device) starts the window.
    deliver(&model, cx, [live("general", 11, ME, "mine", "")]);
    let key = (gaming(), crate::ids::ChannelId::from("general"));
    let until = model.chat.slowmode.read_with(cx, |s, _| s.until(&key));
    assert!(until.is_some());
    // A bubble the server refuses: withdrawn, its text back, the wait corrected.
    slice.update(cx, |s, cx| {
        s.push_bubble(std::sync::Arc::new(crate::chat::message::Message::optimistic("perf2".into(), ME, "again".into(), 0, "n9".into(), 0, 11)), cx)
    });
    deliver(
        &model,
        cx,
        [CoreEvent::ChannelMessageRejected(ChannelMessageRejectedPayload {
            server_id: "1".into(),
            channel_id: "general".into(),
            nonce: "n9".into(),
            reason: "Slow down.".into(),
            retry_after_seconds: 12,
        })],
    );
    assert_eq!(ids(&slice, cx).last(), Some(&11));
    assert_eq!(&*model.chat.drafts.read_with(cx, |d, _| d.get(&DraftKey::Channel(gaming(), "general".into()))), "again");
    assert!(toasts(&model, cx).contains(&("Message not sent".into(), Some("Slow down. Your text is back in the message box.".into()))));
    let now = cx.executor().now();
    assert_eq!(model.chat.slowmode.read_with(cx, |s, _| s.remaining(&key, 30, now)), 12);
    // The legacy echo of the same refusal stays silent for a beat.
    deliver(
        &model,
        cx,
        [CoreEvent::ModActionResponded(ModActionRespondedPayload {
            server_id: "1".into(),
            success: false,
            message: "legacy".into(),
            action: "message".into(),
            username: String::new(),
            uid: 0,
        })],
    );
    assert!(!toasts(&model, cx).iter().any(|(t, _)| t == "legacy"));
    // A send now is held (text kept), and the channel's timer shakes.
    let held = cx.update(|cx| crate::actions::chat::send_message(gaming(), "general".into(), "third", 0, cx));
    assert_eq!(held, crate::actions::chat::SendOutcome::HeldBySlowmode);
}

#[gpui::test]
fn sending_a_reply_while_windowed_sends_without_jumping(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    deliver(&model, cx, [history(1..=10, 0, false)]);
    let slice = general(&model, cx).unwrap();
    // Mark the slice windowed (as after scrolling far up into history or jumping to an old message).
    slice.update(cx, |s, cx| s.mark_windowed(cx));
    assert!(slice.read_with(cx, |s, _| s.list_windowed()));
    let outcome = cx.update(|cx| crate::actions::chat::send_message(gaming(), "general".into(), "replying from afar", 4, cx));
    assert!(matches!(outcome, crate::actions::chat::SendOutcome::Sent { .. }), "{outcome:?}");
    slice.read_with(cx, |s, _| {
        assert!(s.list_windowed(), "stays in the history window instead of jumping to the bottom");
        assert_eq!(s.rows().len(), 10, "does not insert a bubble past the hidden gap");
    });
}

#[gpui::test]
fn a_refusal_withdraws_exactly_its_bubble(cx: &mut TestAppContext) {
    // Two sends pending in one channel (CLAUDE.md: "exactly that optimistic bubble is withdrawn").
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    deliver(&model, cx, [history(1..=10, 0, false)]);
    let slice = general(&model, cx).unwrap();
    for (text, nonce) in [("first", "na"), ("second", "nb")] {
        slice.update(cx, |s, cx| {
            s.push_bubble(std::sync::Arc::new(crate::chat::message::Message::optimistic("perf2".into(), ME, text.into(), 0, nonce.into(), 0, 10)), cx)
        });
    }
    deliver(
        &model,
        cx,
        [CoreEvent::ChannelMessageRejected(ChannelMessageRejectedPayload {
            server_id: "1".into(),
            channel_id: "general".into(),
            nonce: "nb".into(),
            reason: "Too long.".into(),
            retry_after_seconds: 0,
        })],
    );
    let pending: Vec<String> = slice.read_with(cx, |s, _| s.rows().iter().filter(|m| m.pending).map(|m| m.content.to_string()).collect());
    assert_eq!(pending, vec!["first".to_string()], "only the refused bubble goes");
    assert_eq!(&*model.chat.drafts.read_with(cx, |d, _| d.get(&DraftKey::Channel(gaming(), "general".into()))), "second");
    // Its echo settles the other one.
    deliver(&model, cx, [live("general", 11, ME, "first", "na")]);
    assert!(slice.read_with(cx, |s, _| s.rows().iter().all(|m| !m.pending)));
    assert_eq!(ids(&slice, cx).last(), Some(&11));
}

#[gpui::test]
fn a_reconnect_drops_caught_up_slices_and_windows_scrolled_up_ones(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 0, SEND), channel("clips", 0, SEND), channel("old", 0, SEND)]);
    deliver(&model, cx, [history(1..=10, 0, false)]);
    let mut clips = history(1..=10, 0, false);
    let mut old = history(1..=10, 0, false);
    for (e, ch) in [(&mut clips, "clips"), (&mut old, "old")] {
        if let CoreEvent::ChannelHistoryReceived(p) = e {
            p.channel_id = ch.into();
        }
    }
    deliver(&model, cx, [clips, old]);
    let clips = cx.read(|cx| model.chat.channels.read(cx).get(gaming(), "clips").cloned()).unwrap();
    clips.update(cx, |s, _| s.set_scroll(crate::chat::slice::ScrollPosition { at_bottom: false, anchor_id: 3, offset: 0.0 }));
    // general is on screen: left to its panel.
    model.chat.channels.update(cx, |c, _| c.set_displayed(Some((gaming(), "general".into()))));
    let epoch = cx.read(|cx| model.chat.channels.read(cx).resync_epoch(gaming()));
    // Back with "old" deleted.
    deliver(&model, cx, [auth_ok(vec![channel("general", 0, SEND), channel("clips", 0, SEND)])]);
    cx.read(|cx| {
        let channels = model.chat.channels.read(cx);
        assert_eq!(channels.resync_epoch(gaming()), epoch + 1);
        assert!(channels.get(gaming(), "old").is_none(), "gone channel: dropped");
        assert!(channels.get(gaming(), "general").is_some(), "on screen: the panel's");
        assert!(channels.get(gaming(), "clips").unwrap().read(cx).has_more_after, "scrolled up: windowed");
    });
    // The panel re-syncs the displayed channel: caught up → windowed while the newest page loads.
    cx.update(|cx| crate::actions::chat::resync_displayed(gaming(), "general".into(), true, cx));
    let slice = general(&model, cx).unwrap();
    slice.read_with(cx, |s, _| assert!(s.resyncing && s.has_more_after && !s.list_windowed()));
    // ("not running": every attempt goes unanswered; after three the re-sync ends.)
    for _ in 0..3 {
        cx.executor().advance_clock(crate::chat::history::RETRY_DELAY);
        cx.run_until_parked();
    }
    slice.read_with(cx, |s, _| assert!(!s.resyncing));
}

#[gpui::test]
fn an_older_page_without_its_echo_never_reads_as_the_newest(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    deliver(&model, cx, [history(51..=100, 0, true)]);
    let slice = general(&model, cx).unwrap();
    // An older-page request waits (a sender that says "sent").
    model.chat.history.update(cx, |h, _| h.set_sender(std::rc::Rc::new(|_, _, cx, done| done(true, cx))));
    let key = WaitKey::Channel(gaming(), "general".into());
    let _wait = model.chat.history.update(cx, |h, cx| h.request(key.clone(), HistoryRequest::before(51, 50), cx));
    assert_eq!(model.chat.history.read_with(cx, |h, _| h.waiting_before_cursor(&key)), Some(51));
    // An older server answers with no cursor echoed: merged as an older page.
    deliver(&model, cx, [history(1..=50, 0, false)]);
    assert_eq!(ids(&slice, cx), (1..=100).collect::<Vec<_>>(), "nothing above the page was dropped");
}

#[gpui::test]
fn deletes_edits_and_their_answers(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    deliver(&model, cx, [history(1..=5, 0, false)]);
    let slice = general(&model, cx).unwrap();
    cx.update(|cx| crate::actions::chat::delete_message(gaming(), "general".into(), 3, cx));
    cx.run_until_parked();
    // The call failed ("not running"): the row came back with a toast.
    assert_eq!(ids(&slice, cx), vec![1, 2, 3, 4, 5]);
    assert!(toasts(&model, cx).iter().any(|(t, _)| t == "Failed to delete message"));
    // A refused delete: the row comes back; a broadcast removes it for good.
    slice.update(cx, |s, cx| s.snapshot_and_remove(4, None, cx));
    deliver(
        &model,
        cx,
        [CoreEvent::ChannelMessageDeleteResponded(ChannelMessageDeleteRespondedPayload {
            success: false,
            message: String::new(),
            server_id: "1".into(),
            channel_id: "general".into(),
            message_id: 4,
        })],
    );
    assert_eq!(ids(&slice, cx), vec![1, 2, 3, 4, 5]);
    deliver(
        &model,
        cx,
        [
            CoreEvent::ChannelMessageDeleted(ChannelMessageDeletedPayload {
                server_id: "1".into(),
                channel_id: "general".into(),
                message_id: 2,
                deleted_at: 1,
                deleted_by: "x".into(),
                deleted_by_uid: 2,
            }),
            CoreEvent::ChannelMessageEdited(ChannelMessageEditedPayload {
                server_id: "1".into(),
                channel_id: "general".into(),
                message_id: 5,
                content: "five!".into(),
                edited_at: 99,
                editor: "u2".into(),
                editor_uid: 2,
                encrypted: false,
                decrypt_error: String::new(),
                encrypted_attachments: vec![],
                suppress_embeds: false,
            }),
        ],
    );
    slice.read_with(cx, |s, _| {
        assert_eq!(s.rows().iter().map(|m| m.id).collect::<Vec<_>>(), vec![1, 3, 4, 5]);
        assert_eq!(&*s.rows()[3].content, "five!");
        assert!(s.facts()[3].edited);
    });
    // The 5 s delete watchdog of a delete nobody answers.
    slice.update(cx, |s, cx| s.snapshot_and_remove(1, None, cx));
    cx.executor().advance_clock(Duration::from_secs(6));
    cx.run_until_parked();
}

/// `DmChatPanel`'s `sending`: set while a text send's call runs (the button is disabled), not
/// for a GIF; a failed call (here the core isn't running) ends it with the inline error.
#[gpui::test]
fn a_dm_text_send_holds_the_send_button_until_its_call_returns(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![]);
    deliver(&model, cx, [dm(1, 3, ME, "hi", "")]);
    cx.update(|cx| {
        crate::actions::dm::send_dm(3, "hello", 0, cx);
    });
    cx.read(|cx| assert!(model.dm.list.read(cx).sending(3)));
    cx.run_until_parked();
    cx.read(|cx| {
        let list = model.dm.list.read(cx);
        assert!(!list.sending(3));
        assert!(list.send_error.as_ref().is_some_and(|(peer, _)| *peer == 3), "the failure shows inline");
    });
    cx.update(|cx| {
        crate::actions::dm::send_gif(3, "https://example.test/a.gif", 0, cx);
    });
    cx.read(|cx| assert!(!model.dm.list.read(cx).sending(3), "a GIF doesn't hold the button"));
    cx.run_until_parked();
}

#[gpui::test]
fn dms_route_by_the_other_side_and_read_sync(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![]);
    deliver(&model, cx, [dm(1, 3, ME, "hi", ""), dm(2, 3, ME, "there", ""), dm(3, ME, 3, "yo", "")]);
    cx.read(|cx| {
        let list = model.dm.list.read(cx);
        let c = list.get(3).unwrap();
        assert_eq!((c.unread, c.last_message.as_ref().unwrap().id), (2, 3), "our own (to 3) files under 3");
        assert_eq!(list.slice(3).unwrap().read(cx).rows().len(), 3);
    });
    // Another device of ours read it.
    deliver(&model, cx, [CoreEvent::DmReadSynced(DmReadSyncedPayload { peer_uid: 3, up_to_id: 3, manual_unread: false, unread_count: 0 })]);
    cx.read(|cx| assert_eq!(model.dm.list.read(cx).get(3).unwrap().unread, 0));
    // Open on screen but not being read (the window unfocused, or the list scrolled up: the
    // view says): unread, the native client's rule (owner, 2026-11-26).
    model.dm.list.update(cx, |l, cx| l.set_active(Some(3), cx));
    model.nav.update(cx, |n, cx| n.set_active_view(ActiveView::Dm, cx));
    deliver(&model, cx, [dm(4, 3, ME, "unseen", "")]);
    cx.read(|cx| assert_eq!(model.dm.list.read(cx).get(3).unwrap().unread, 1));
    model.dm.list.update(cx, |l, cx| l.mark_read(3, 4, cx));
    // Being read: new ones aren't unread.
    model.dm.list.update(cx, |l, _| l.set_reading(3, true));
    deliver(&model, cx, [dm(5, 3, ME, "seen", "")]);
    cx.read(|cx| assert_eq!(model.dm.list.read(cx).get(3).unwrap().unread, 0));
    // Another conversation stops nothing; this one's view stopping does.
    model.dm.list.update(cx, |l, _| l.set_reading(7, false));
    cx.read(|cx| assert_eq!(model.dm.list.read(cx).reading(), Some(3)));
    model.dm.list.update(cx, |l, _| l.set_reading(3, false));
    deliver(&model, cx, [dm(6, 3, ME, "later", "")]);
    cx.read(|cx| assert_eq!(model.dm.list.read(cx).get(3).unwrap().unread, 1));
    // Central's error reply to a send of ours withdraws its bubble with the reason.
    let bubble = std::sync::Arc::new(crate::chat::message::Message::optimistic("perf2".into(), ME, "nope".into(), 0, "nz".into(), 0, 6));
    model.dm.list.update(cx, |l, cx| l.add_message(3, bubble, true, "u3".into(), true, cx));
    deliver(&model, cx, [dm(0, ME, 3, "They only accept DMs from friends.", "nz")]);
    cx.read(|cx| assert!(model.dm.list.read(cx).slice(3).unwrap().read(cx).bubble("nz").is_none()));
    assert!(toasts(&model, cx).contains(&("Message not sent".into(), Some("They only accept DMs from friends.".into()))));
}

#[gpui::test]
fn sign_out_leaves_nothing(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    deliver(&model, cx, [history(1..=5, 0, false), dm(1, 3, ME, "hi", "")]);
    model.chat.drafts.update(cx, |d, cx| d.set(DraftKey::Dm(3), "draft".into(), cx));
    deliver(&model, cx, [CoreEvent::LoggedOut(LoggedOutPayload { reason: None })]);
    cx.read(|cx| {
        assert!(model.chat.channels.read(cx).is_empty());
        assert!(model.dm.list.read(cx).is_empty());
        assert!(model.chat.drafts.read(cx).is_empty());
    });
}

/// Row 6.12's rule, `checkEcho`: the echo check never withdraws a send while its community is
/// down. An ask that a drop leaves unanswered (the requests of the old connection are abandoned
/// when it authenticates again) is asked again on the new connection; only an answer without our
/// send withdraws it. (Electron withdraws on the unanswered ask: quirk #59.)
#[gpui::test]
fn an_echo_check_a_drop_leaves_unanswered_asks_again(cx: &mut TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    deliver(&model, cx, [history(1..=10, 0, false)]);
    let slice = general(&model, cx).unwrap();
    // Requests are "sent" and wait for their answer; each one recorded.
    let asked: Rc<RefCell<Vec<HistoryRequest>>> = Rc::default();
    let record = asked.clone();
    model.chat.history.update(cx, |h, _| h.set_sender(Rc::new(move |_, request, cx, sent| {
        record.borrow_mut().push(request);
        sent(true, cx)
    })));
    // A send whose packet never reached the server: its bubble, watched.
    let nonce: gpui::SharedString = "n-1".into();
    cx.update(|cx| {
        let mut bubble = crate::chat::Message::optimistic("perf2".into(), ME, "lost".into(), 1_764_000_100, nonce.clone(), 0, 10);
        bubble.channel = "general".into();
        slice.update(cx, |s, cx| s.push_bubble(std::sync::Arc::new(bubble), cx));
        crate::actions::chat::watch_echo(gaming(), "general".into(), nonce.clone(), cx);
    });
    let pending = |cx: &mut TestAppContext| slice.read_with(cx, |s, _| s.bubble(&nonce).is_some_and(|m| m.pending));
    cx.executor().advance_clock(crate::actions::chat::ECHO_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(asked.borrow().len(), 1, "connected at 30 s: the server is asked");
    // The community drops and comes back before it answers: that ask is abandoned.
    deliver(
        &model,
        cx,
        [
            CoreEvent::ConnectionLost(ConnectionEventPayload { server_type: "community".into(), server_id: Some("1".into()) }),
            auth_ok(vec![channel("general", 0, SEND)]),
        ],
    );
    assert!(pending(cx), "a drop left the ask unanswered: withdrawn on a guess");
    assert_eq!(asked.borrow().len(), 2, "the server is asked again on the new connection");
    assert_eq!(asked.borrow()[1].after_id, 10);
    // Its answer: nothing of ours after 10. Withdrawn, the text back.
    deliver(
        &model,
        cx,
        [CoreEvent::ChannelHistoryReceived(ChannelHistoryReceivedPayload {
            server_id: "1".into(),
            channel_id: "general".into(),
            messages: vec![],
            has_more: false,
            has_more_after: false,
            around_id: 0,
            after_id: 10,
            before_id: 0,
        })],
    );
    assert!(!pending(cx), "answered without our send: withdrawn");
    assert!(toasts(&model, cx).iter().any(|(t, _)| t == "Message not sent"));
}

/// An echo ask the core can't send (its connection is closing and the model hasn't heard of the
/// drop yet: the community still shows connected) withdraws nothing: the check waits for the next
/// authentication and asks again there. Only a connection that stays as it was for as long as an
/// answer is waited for (`REPLY_TIMEOUT`) withdraws it, as a silent one does.
#[gpui::test]
fn an_echo_ask_that_never_left_is_asked_again(cx: &mut TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    deliver(&model, cx, [history(1..=10, 0, false)]);
    let slice = general(&model, cx).unwrap();
    // The first two asks are refused by the core; the others leave and wait for their answer.
    let asked: Rc<RefCell<Vec<HistoryRequest>>> = Rc::default();
    let record = asked.clone();
    model.chat.history.update(cx, |h, _| h.set_sender(Rc::new(move |_, request, cx, sent| {
        record.borrow_mut().push(request);
        let n = record.borrow().len();
        sent(n > 2, cx)
    })));
    let pending = |nonce: &str, cx: &mut TestAppContext| slice.read_with(cx, |s, _| s.bubble(nonce).is_some_and(|m| m.pending));
    let watch = |nonce: &'static str, cx: &mut TestAppContext| {
        cx.update(|cx| {
            let mut bubble = crate::chat::Message::optimistic("perf2".into(), ME, nonce.into(), 1_764_000_100, nonce.into(), 0, 10);
            bubble.channel = "general".into();
            slice.update(cx, |s, cx| s.push_bubble(std::sync::Arc::new(bubble), cx));
            crate::actions::chat::watch_echo(gaming(), "general".into(), nonce.into(), cx);
        });
    };
    watch("n-1", cx);
    cx.executor().advance_clock(crate::actions::chat::ECHO_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(asked.borrow().len(), 1, "connected at 30 s: the server is asked");
    assert!(pending("n-1", cx), "an ask that never left withdrew the send while the community still showed connected");
    // The drop reaches the model, then the community authenticates again: asked again there.
    deliver(
        &model,
        cx,
        [
            CoreEvent::ConnectionLost(ConnectionEventPayload { server_type: "community".into(), server_id: Some("1".into()) }),
            auth_ok(vec![channel("general", 0, SEND)]),
        ],
    );
    assert!(pending("n-1", cx));
    assert_eq!(asked.borrow().len(), 2, "asked again on the new connection");
    // That one is refused too, and the connection stays as it was: after REPLY_TIMEOUT it
    // counts as a silent live connection, and the send is withdrawn.
    cx.executor().advance_clock(crate::chat::history::REPLY_TIMEOUT - std::time::Duration::from_millis(1));
    cx.run_until_parked();
    assert!(pending("n-1", cx), "withdrawn before an answer would have been given up on");
    cx.executor().advance_clock(std::time::Duration::from_millis(1));
    cx.run_until_parked();
    assert!(!pending("n-1", cx), "a connection that refuses the ask for REPLY_TIMEOUT withdraws it");
    assert!(toasts(&model, cx).iter().any(|(t, _)| t == "Message not sent"));
}

/// The DM twin (`checkDmEcho`): an ask that central's drop leaves unanswered is asked again once
/// central has signed us in again; only its answer withdraws the send.
#[gpui::test]
fn a_dm_echo_check_a_drop_leaves_unanswered_asks_again(cx: &mut TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;
    let model = signed_in(cx, vec![]);
    deliver(&model, cx, [dm(1, 3, ME, "hi", "")]);
    let asked: Rc<RefCell<Vec<HistoryRequest>>> = Rc::default();
    let record = asked.clone();
    model.chat.history.update(cx, |h, _| h.set_sender(Rc::new(move |_, request, cx, sent| {
        record.borrow_mut().push(request);
        sent(true, cx)
    })));
    let nonce: gpui::SharedString = "dn-1".into();
    cx.update(|cx| {
        let bubble = std::sync::Arc::new(crate::chat::message::Message::optimistic("perf2".into(), ME, "lost".into(), 0, nonce.clone(), 0, 1));
        model.dm.list.update(cx, |l, cx| l.add_message(3, bubble, true, "u3".into(), true, cx));
        crate::actions::dm::watch_echo(3, nonce.clone(), cx);
    });
    let pending = |cx: &mut TestAppContext| model.dm.list.read_with(cx, |l, cx| l.slice(3).unwrap().read(cx).bubble(&nonce).is_some_and(|m| m.pending));
    cx.executor().advance_clock(crate::actions::chat::ECHO_TIMEOUT);
    cx.run_until_parked();
    assert_eq!(asked.borrow().len(), 1, "signed in at 30 s: central is asked");
    deliver(
        &model,
        cx,
        [
            CoreEvent::ConnectionLost(ConnectionEventPayload { server_type: "central".into(), server_id: None }),
            CoreEvent::ConnectionRestored(ConnectionEventPayload { server_type: "central".into(), server_id: None }),
            CoreEvent::LoginSucceeded(LoginSucceededPayload { username: "perf2".into(), uid: ME, renames: true, devices: true }),
        ],
    );
    assert!(pending(cx), "a drop left the ask unanswered: withdrawn on a guess");
    assert_eq!(asked.borrow().len(), 2, "central is asked again once it signed us in");
    assert_eq!(asked.borrow()[1].after_id, 1);
    deliver(
        &model,
        cx,
        [CoreEvent::DmHistoryReceived(DmHistoryReceivedPayload {
            peer: "u3".into(),
            peer_uid: 3,
            messages: vec![],
            has_more: false,
            has_more_after: false,
            around_id: 0,
            after_id: 1,
            before_id: 0,
        })],
    );
    assert!(!pending(cx), "answered without our send: withdrawn");
    assert!(toasts(&model, cx).iter().any(|(t, _)| t == "Message not sent"));
}

/// Audit 2, B-5: the retention sweep's CHANNEL_PRUNED. Its messages leave the loaded rows, and its
/// attachment tombstones reach them: the renderer took the message ids only, so a purged picture
/// stayed until the channel was fetched again (and failed to load when opened).
#[gpui::test]
fn the_retention_sweep_turns_a_loaded_attachment_into_its_tombstone(cx: &mut TestAppContext) {
    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    let mut page = history(1..=5, 0, false);
    if let CoreEvent::ChannelHistoryReceived(p) = &mut page {
        let m3 = p.messages.iter_mut().find(|m| m.id == 3).unwrap();
        m3.attachments.push(AttachmentPayload {
            id: 30,
            message_id: 3,
            kind: "image".into(),
            filename: "a.jpg".into(),
            mime: "image/jpeg".into(),
            size_bytes: 100,
            url: "u".into(),
            position: 0,
            created_at: 1,
            purged_at: 0,
            width: 10,
            height: 10,
            thumbnail_size_bytes: 0,
            thumbnail_sizes_mask: 0,
            duration_ms: 0,
            placeholder: String::new(),
            encrypted: false,
        });
    }
    deliver(&model, cx, [page]);
    let slice = general(&model, cx).unwrap();
    deliver(
        &model,
        cx,
        [CoreEvent::ChannelPruned(ChannelPrunedPayload {
            server_id: "1".into(),
            channel_id: "general".into(),
            deleted_message_ids: vec![1, 2],
            purged_attachments: vec![AttachmentTombstonePayload { attachment_id: 30, purged_at: 1_790_000_000 }],
        })],
    );
    assert_eq!(ids(&slice, cx), [3, 4, 5]);
    let purged = slice.read_with(cx, |s, _| s.rows().iter().find(|m| m.id == 3).unwrap().attachments[0].purged_at);
    assert_eq!(purged, 1_790_000_000);
    // A tombstone for an attachment nobody holds changes nothing.
    deliver(
        &model,
        cx,
        [CoreEvent::ChannelPruned(ChannelPrunedPayload {
            server_id: "1".into(),
            channel_id: "general".into(),
            deleted_message_ids: vec![],
            purged_attachments: vec![AttachmentTombstonePayload { attachment_id: 999, purged_at: 5 }],
        })],
    );
    assert_eq!(ids(&slice, cx), [3, 4, 5]);
}

#[test]
fn mentions_user_respects_word_boundaries() {
    use crate::stores::notifications::parse_client_mentions;
    assert!(parse_client_mentions("hey <@7>!", ME, &[]).direct_or_reply);
    assert!(parse_client_mentions("ping @everyone now", ME, &[]).everyone);
    assert!(parse_client_mentions("ping @here", ME, &[]).everyone);
    assert!(!parse_client_mentions("email foo@everyone.com", ME, &[]).any());
    assert!(!parse_client_mentions("hey @everyone0", ME, &[]).any());
    assert!(!parse_client_mentions("just a normal message", ME, &[]).any());
}

#[gpui::test]
fn chat_and_dm_messages_emit_expected_notification_cues(cx: &mut TestAppContext) {
    use std::cell::RefCell;
    use std::rc::Rc;
    use crate::live::{Cue, Sound};

    let model = signed_in(cx, vec![channel("general", 0, SEND)]);
    let heard: Rc<RefCell<Vec<Cue>>> = Rc::default();
    let rec = heard.clone();
    cx.update(|cx| {
        cx.subscribe(&model.live.cues, move |_, cue: &Cue, _| rec.borrow_mut().push(*cue)).detach();
    });

    // Own message produces no sound.
    deliver(&model, cx, [live("general", 1, ME, "hi", "")]);
    assert!(heard.borrow().is_empty());

    // Someone else's channel message → Message.
    deliver(&model, cx, [live("general", 2, 9, "hello world", "")]);
    assert_eq!(*heard.borrow(), vec![Cue::Play(Sound::Message)]);
    heard.borrow_mut().clear();

    // Channel message mentioning us → Mention + Flash (window unfocused).
    let mut mention_ev = live("general", 3, 9, "hey <@7> look", "");
    if let CoreEvent::MessageReceived(p) = &mut mention_ev {
        p.mentioned_uids = vec![ME];
    }
    deliver(&model, cx, [mention_ev]);
    assert_eq!(*heard.borrow(), vec![Cue::Play(Sound::Mention), Cue::Flash]);
    heard.borrow_mut().clear();

    // Direct message from another user → Dm + Flash (window unfocused).
    deliver(
        &model,
        cx,
        [CoreEvent::MessageReceived(MessageReceivedPayload {
            context: "dm".into(),
            server_id: String::new(),
            sender: "u9".into(),
            sender_uid: 9,
            recipient: "perf2".into(),
            recipient_uid: ME,
            content: "secret".into(),
            timestamp: "1764000050".into(),
            id: 4,
            attachments: vec![],
            nonce: String::new(),
            edited_at: 0,
            reply_to: 0,
            reply_to_sender: String::new(),
            reply_to_sender_uid: 0,
            reply_to_content: String::new(),
            reply_to_attachment_kinds: vec![],
            encrypted: false,
            decrypt_error: String::new(),
            encrypted_attachments: vec![],
            suppress_embeds: false,
            thread_id: String::new(),
            thread_name: String::new(),
            thread_message_count: 0,
            thread_archived: false,
            thread_last_activity_at: 0,
            thread_locked: false,
            mentions_everyone: false,
            mentioned_uids: vec![],
            mentioned_role_ids: vec![],
            reactions: vec![],
        })],
    );
    assert_eq!(*heard.borrow(), vec![Cue::Play(Sound::Dm), Cue::Flash]);
    heard.borrow_mut().clear();

    // DND silences message, mention, and DM cues.
    deliver(
        &model,
        cx,
        [CoreEvent::OwnPresence(OwnPresencePayload {
            supported: true,
            status: "dnd".into(),
            status_text: String::new(),
            status_emoji: String::new(),
            status_clear_in: 0.0,
            dm_friends_only: false,
            account_idle: false,
            activity: None,
            activities: vec![],
        })],
    );
    deliver(&model, cx, [live("general", 5, 9, "hey @perf2", "")]);
    assert!(heard.borrow().is_empty());
}

#[gpui::test]
fn sound_settings_actions_toggle_customize_and_reset(cx: &mut TestAppContext) {
    use crate::actions::sounds;
    use crate::live::Sound;

    let model = signed_in(cx, vec![]);
    cx.update(|cx| {
        assert_eq!(model.settings.read(cx).get().notification_volume, 1.0);
        assert!(sounds::is_sound_enabled(model.settings.read(cx).get(), Sound::Dm));

        sounds::set_notification_volume(1.35, cx);
        sounds::set_sound_enabled(Sound::Dm, false, cx);
        sounds::set_custom_sound(Sound::Mention, Some("C:/sounds/ping.mp3".into()), cx);

        let s = model.settings.read(cx).get();
        assert_eq!(s.notification_volume, 1.35);
        assert!(!sounds::is_sound_enabled(s, Sound::Dm));
        assert!(sounds::is_sound_enabled(s, Sound::Message));
        assert_eq!(sounds::custom_sound_path(s, Sound::Mention), Some("C:/sounds/ping.mp3"));

        sounds::reset_all_sounds(cx);
        let s = model.settings.read(cx).get();
        assert_eq!(s.notification_volume, 1.0);
        assert!(sounds::is_sound_enabled(s, Sound::Dm));
        assert_eq!(sounds::custom_sound_path(s, Sound::Mention), None);
    });
}
