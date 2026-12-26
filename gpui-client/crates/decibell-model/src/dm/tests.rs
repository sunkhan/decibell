//! The conversation list: unread arithmetic, the echo of our sends, previews, pages,
//! read marks and read sync across devices, a re-sync after central signed us in again.

use gpui::TestAppContext;

use super::*;
use crate::chat::message::testing::{bubble, stored, with_nonce};

const ME: Uid = 7;
const PEER: Uid = 3;

fn list(cx: &mut TestAppContext) -> Entity<DmList> {
    let l = cx.new(|_| DmList::default());
    l.update(cx, |l, _| l.set_own_uid(ME));
    l
}

fn rows(l: &DmList, cx: &gpui::App) -> Vec<i64> {
    l.slice(PEER).map(|s| s.read(cx).rows().iter().map(|m| m.id).collect()).unwrap_or_default()
}

fn preview(id: i64, ts: i64, unread: i64) -> PreviewInput {
    PreviewInput {
        peer: PEER,
        username: "carol".into(),
        row: Arc::new(Message::dm_preview(id, "carol".into(), PEER, "last".into(), ts, false, None)),
        last_timestamp: ts,
        unread,
    }
}

#[gpui::test]
fn unread_counts_follow_who_sent_and_who_is_reading(cx: &mut TestAppContext) {
    let l = list(cx);
    l.update(cx, |l, cx| {
        l.add_message(PEER, stored(1, PEER, "hi", 100), false, "carol".into(), false, cx);
        l.add_message(PEER, stored(2, PEER, "there", 101), false, "carol".into(), false, cx);
        assert_eq!(l.get(PEER).unwrap().unread, 2);
        // Ours (from any device): no bump.
        l.add_message(PEER, stored(3, ME, "yo", 102), true, "carol".into(), false, cx);
        // Being read right now: no bump.
        l.add_message(PEER, stored(4, PEER, "!", 103), false, "carol".into(), true, cx);
        assert_eq!(l.get(PEER).unwrap().unread, 2);
        // A replay is never counted twice.
        assert!(matches!(l.add_message(PEER, stored(2, PEER, "there", 101), false, "carol".into(), false, cx), DmAdd::Ignored));
        assert_eq!(l.get(PEER).unwrap().unread, 2);
        assert_eq!(l.get(PEER).unwrap().last_message.as_ref().unwrap().id, 4);
        assert_eq!(l.total_unread(), 2);
        // Read up to 4: cleared; a later message at or below the marker isn't unread.
        assert!(l.mark_read(PEER, 4, cx));
        assert!(!l.mark_read(PEER, 4, cx), "nothing new to mark");
        assert_eq!(l.get(PEER).unwrap().unread, 0);
    });
}

#[gpui::test]
fn our_echo_replaces_its_bubble_and_the_preview(cx: &mut TestAppContext) {
    let l = list(cx);
    l.update(cx, |l, cx| {
        l.add_message(PEER, stored(1, PEER, "hi", 100), false, "carol".into(), false, cx);
        l.add_message(PEER, bubble("n1", ME, "reply", 101, 1), true, "carol".into(), true, cx);
        // A live DM lands after our pending bubble (DMs append where they land).
        l.add_message(PEER, stored(2, PEER, "and", 102), false, "carol".into(), false, cx);
        assert_eq!(rows(l, cx), vec![1, 0, 2]);
        let echo = with_nonce(&stored(3, ME, "reply", 101), "n1");
        assert!(matches!(l.add_message(PEER, echo, true, "carol".into(), false, cx), DmAdd::ReplacedEcho { .. }));
        assert_eq!(rows(l, cx), vec![1, 3, 2], "in place");
        assert_eq!(l.get(PEER).unwrap().unread, 2, "theirs; the echo isn't unread");
        // The next page sorts it out.
        let page = vec![stored(1, PEER, "hi", 100), stored(2, PEER, "and", 102), stored(3, ME, "reply", 101)];
        l.append_history(PEER, &page, false, true, cx);
        assert_eq!(rows(l, cx), vec![1, 2, 3]);
    });
}

#[gpui::test]
fn previews_stand_in_until_the_first_page(cx: &mut TestAppContext) {
    let l = list(cx);
    l.update(cx, |l, cx| {
        l.hydrate(vec![preview(40, 1_700_000_000, 2)], cx);
        let c = l.get(PEER).unwrap();
        assert_eq!((c.unread, c.last_message_time_ms, c.created_at_ms), (2, 1_700_000_000_000, 0));
        assert_eq!(rows(l, cx), vec![40]);
        assert!(l.slice(PEER).unwrap().read(cx).rows()[0].preview);
        // The first page replaces the preview row.
        let page: Vec<_> = (31..=40).map(|id| stored(id, PEER, "x", 1_700_000_000 - (40 - id))).collect();
        l.append_history(PEER, &page, true, true, cx);
        assert_eq!(rows(l, cx), (31..=40).collect::<Vec<_>>());
        assert!(!l.slice(PEER).unwrap().read(cx).rows()[9].preview);
        let s = l.slice(PEER).unwrap().read(cx);
        assert!(s.fetched && s.has_more_before);
        // A second sign-in's previews keep the loaded rows.
        l.hydrate(vec![preview(41, 1_700_000_100, 1)], cx);
        assert_eq!(rows(l, cx), (31..=40).collect::<Vec<_>>());
        assert_eq!(l.get(PEER).unwrap().last_message.as_ref().unwrap().id, 41);
    });
}

#[gpui::test]
fn read_sync_from_another_device(cx: &mut TestAppContext) {
    let l = list(cx);
    l.update(cx, |l, cx| {
        for id in 1..=4 {
            l.add_message(PEER, stored(id, PEER, "x", 100 + id), false, "carol".into(), false, cx);
        }
        assert_eq!(l.get(PEER).unwrap().unread, 4);
        // Read up to 2 elsewhere: the two above it stay unread.
        l.apply_read_sync(PEER, 2, false, 0, cx);
        assert_eq!((l.get(PEER).unwrap().unread, l.get(PEER).unwrap().last_read_id), (2, 2));
        // A live message at or below the marker another device set isn't unread.
        l.apply_read_sync(PEER, 4, false, 0, cx);
        assert_eq!(l.get(PEER).unwrap().unread, 0);
        l.add_message(PEER, stored(5, PEER, "x", 106), false, "carol".into(), false, cx);
        assert_eq!(l.get(PEER).unwrap().unread, 1);
        // Ignored for an unknown conversation or a zero cursor.
        l.apply_read_sync(99, 4, false, 0, cx);
        l.apply_read_sync(PEER, 0, false, 0, cx);
        assert_eq!(l.get(PEER).unwrap().unread, 1);
    });
}

#[gpui::test]
fn a_new_sign_in_drops_loaded_conversations_but_keeps_unconfirmed_sends(cx: &mut TestAppContext) {
    let l = list(cx);
    l.update(cx, |l, cx| {
        let page: Vec<_> = (1..=5).map(|id| stored(id, PEER, "x", 100 + id)).collect();
        l.append_history(PEER, &page, false, true, cx);
        l.append_history(9, &[stored(10, 9, "y", 200)], false, true, cx);
        l.add_message(9, bubble("n", ME, "pending", 201, 10), true, "z".into(), true, cx);
        l.set_displayed(Some(4));
        l.mark_histories_stale(cx);
        assert_eq!(l.resync_epoch(), 1);
        assert!(rows(l, cx).is_empty(), "reloads on open");
        assert!(!l.slice(PEER).unwrap().read(cx).fetched);
        let nine = l.slice(9).unwrap().read(cx);
        assert_eq!(nine.rows().len(), 2, "a conversation with a send in flight keeps its rows");
        assert!(nine.has_more_after);
    });
}

#[gpui::test]
fn deletes_and_edits_move_the_preview(cx: &mut TestAppContext) {
    let l = list(cx);
    l.update(cx, |l, cx| {
        for id in 1..=3 {
            l.add_message(PEER, stored(id, PEER, "x", 100 + id), false, "carol".into(), false, cx);
        }
        let edit = crate::chat::message::Edit {
            content: "edited".into(),
            edited_at: 500,
            encrypted: false,
            decrypt_error: None,
            suppress_embeds: None,
        };
        l.apply_edit(PEER, 3, &edit, cx);
        assert_eq!(&*l.get(PEER).unwrap().last_message.as_ref().unwrap().content, "edited");
        l.remove_message(PEER, 3, cx);
        assert_eq!(l.get(PEER).unwrap().last_message.as_ref().unwrap().id, 2);
        assert!(l.snapshot_and_remove(PEER, 2, None, cx).is_some());
        assert_eq!(l.get(PEER).unwrap().last_message.as_ref().unwrap().id, 1);
        assert!(l.restore_pending_deletion(PEER, 2, cx));
        assert_eq!(rows(l, cx), vec![1, 2]);
        assert_eq!(l.get(PEER).unwrap().last_message.as_ref().unwrap().id, 2);
        // The sidebar order: most recent activity first.
        l.add_message(5, stored(9, 5, "new", 900), false, "e".into(), false, cx);
        assert_eq!(&*l.sorted(), &[5, PEER]);
    });
}

#[gpui::test]
fn close_dm_hides_persists_and_reopens_on_new_message_or_open(cx: &mut TestAppContext) {
    use decibell_core::events::{DmConversationPreviewPayload, DmConversationsReceivedPayload, MessageReceivedPayload};
    use crate::Model;
    use crate::stores::navigation::ActiveView;

    let model = cx.update(|cx| {
        let model = Model::init(cx, None);
        model.auth.update(cx, |a, cx| {
            a.uid = ME;
            a.username = Some("me".into());
            a.is_authenticated = true;
            cx.notify();
        });
        model.dm.list.update(cx, |l, _| l.set_own_uid(ME));
        model
    });

    let preview = |peer_uid: Uid, name: &str, last_message_id: i64, unread_count: i64| DmConversationPreviewPayload {
        peer: name.into(),
        peer_uid,
        last_message_id,
        last_message_sender: name.into(),
        last_message_sender_uid: peer_uid,
        last_message_content: format!("msg {last_message_id}"),
        last_timestamp: 1000 + last_message_id,
        unread_count,
        encrypted: false,
        decrypt_error: String::new(),
    };

    // Hydrate two conversations and open PEER (4) while peer 5 stays inactive.
    cx.update(|cx| {
        crate::events::dm::dm_conversations_received(
            &model,
            DmConversationsReceivedPayload {
                conversations: vec![preview(PEER, "carol", 10, 0), preview(5, "dave", 20, 1)],
            },
            cx,
        );
        crate::actions::dm::open_dm(PEER, "carol".into(), cx);
    });
    cx.read(|cx| {
        assert_eq!(model.nav.read(cx).active_view, ActiveView::Dm);
        assert_eq!(model.dm.list.read(cx).active_peer, Some(PEER));
        assert!(model.dm.list.read(cx).get(5).is_some());
    });

    // 1. Closing inactive peer 5 removes it from the list without leaving PEER's view.
    cx.update(|cx| crate::actions::dm::close_dm(5, cx));
    cx.read(|cx| {
        assert!(model.dm.list.read(cx).get(5).is_none());
        assert_eq!(model.dm.list.read(cx).active_peer, Some(PEER));
        assert_eq!(model.nav.read(cx).active_view, ActiveView::Dm);
        assert_eq!(model.settings.read(cx).get().closed_dm_uids.get("5"), Some(&20));
    });

    // 2. Closing active PEER removes it, clears active_peer, and switches view to Home.
    cx.update(|cx| crate::actions::dm::close_dm(PEER, cx));
    cx.read(|cx| {
        assert!(model.dm.list.read(cx).get(PEER).is_none());
        assert_eq!(model.dm.list.read(cx).active_peer, None);
        assert_eq!(model.nav.read(cx).active_view, ActiveView::Home);
        assert_eq!(model.settings.read(cx).get().closed_dm_uids.get(&PEER.to_string()), Some(&10));
    });

    // 3. Re-hydration on reconnect/restart with no newer messages keeps both closed.
    cx.update(|cx| {
        crate::events::dm::dm_conversations_received(
            &model,
            DmConversationsReceivedPayload {
                conversations: vec![preview(PEER, "carol", 10, 0), preview(5, "dave", 20, 1)],
            },
            cx,
        );
    });
    cx.read(|cx| {
        assert!(model.dm.list.read(cx).is_empty(), "closed DMs stay hidden until a newer message arrives");
    });

    // 4. Re-hydration with a newer message for peer 5 (id 21 > 20) reopens peer 5 only.
    cx.update(|cx| {
        crate::events::dm::dm_conversations_received(
            &model,
            DmConversationsReceivedPayload {
                conversations: vec![preview(PEER, "carol", 10, 0), preview(5, "dave", 21, 2)],
            },
            cx,
        );
    });
    cx.read(|cx| {
        assert!(model.dm.list.read(cx).get(PEER).is_none());
        assert!(model.dm.list.read(cx).get(5).is_some());
        assert!(!model.settings.read(cx).get().closed_dm_uids.contains_key("5"));
    });

    // 5. Live incoming DM for closed PEER automatically un-closes and reappears with unread.
    cx.update(|cx| {
        crate::events::dm::message_received(
            &model,
            MessageReceivedPayload {
                context: "dm".into(),
                server_id: String::new(),
                id: 11,
                sender: "carol".into(),
                sender_uid: PEER,
                recipient: "me".into(),
                recipient_uid: ME,
                content: "hey again".into(),
                timestamp: "2000".into(),
                nonce: String::new(),
                encrypted: false,
                decrypt_error: String::new(),
                reply_to: 0,
                reply_to_sender: String::new(),
                reply_to_sender_uid: 0,
                reply_to_content: String::new(),
                reply_to_attachment_kinds: Vec::new(),
                edited_at: 0,
                attachments: Vec::new(),
                encrypted_attachments: Vec::new(),
                suppress_embeds: false,
                thread_id: String::new(),
                thread_name: String::new(),
                thread_message_count: 0,
                thread_last_activity_at: 0,
                thread_archived: false,
                thread_locked: false,
                mentions_everyone: false,
                mentioned_uids: Vec::new(),
                mentioned_role_ids: Vec::new(),
                reactions: Vec::new(),
            },
            cx,
        );
    });
    cx.read(|cx| {
        let conv = model.dm.list.read(cx).get(PEER).expect("reappeared on live DM");
        assert_eq!(conv.unread, 1);
        assert!(!model.settings.read(cx).get().closed_dm_uids.contains_key(&PEER.to_string()));
    });

    // 6. Closing again and manually re-opening via open_dm restores it and clears closed_dm_uids.
    cx.update(|cx| {
        crate::actions::dm::close_dm(PEER, cx);
        assert!(model.dm.list.read(cx).get(PEER).is_none());
        crate::actions::dm::open_dm(PEER, "carol".into(), cx);
    });
    cx.read(|cx| {
        assert!(model.dm.list.read(cx).get(PEER).is_some());
        assert_eq!(model.dm.list.read(cx).active_peer, Some(PEER));
        assert_eq!(model.nav.read(cx).active_view, ActiveView::Dm);
        assert!(!model.settings.read(cx).get().closed_dm_uids.contains_key(&PEER.to_string()));
    });
}
