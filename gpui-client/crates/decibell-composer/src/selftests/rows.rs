//! Live checks of what a row does with other people's messages, in Daily Gaming's `#off-topic`
//! (and `#general` for a reply to an old message), a headless peer posting the other member's:
//!
//! - `chat-delete-others` (as `carol`, Moderator: Manage Messages): the trash shows on another
//!   member's message; it and its confirmation delete it for both.
//! - `chat-delete-refused` (as `perf2`, a Member): no trash on another member's message; a delete
//!   asked anyway (as a stale permission would) takes the row away, the server refuses, the row
//!   comes back and the toast gives the server's reason.
//! - `chat-replies` (as `perf2`): a reply to us carries the rail and one to someone else doesn't;
//!   the quoted name opens its author's profile; Reply rails the message answered and Escape
//!   cancels; a parent deleted, the reply loaded again shows "Original message was deleted",
//!   which isn't a button; a reply to a message far back in `#general` jumps to it, loading it.

use super::media::{COMMUNITY, Peer};
use super::*;

/// The account whose messages the peer posts in `chat-delete-others`, and the moderator whose
/// messages it posts in `chat-delete-refused`.
const MEMBER: &str = "perf1";
const MODERATOR: &str = "carol";
/// The other member of `chat-replies`.
const REPLIER: &str = "erin";

fn password() -> Result<String> {
    std::env::var("DECIBELL_DEV_PASSWORD").context("no DECIBELL_DEV_PASSWORD")
}

/// The newest loaded row of `channel` with `content` that isn't ours.
fn others_row(channel: &str, content: &str, cx: &App) -> Option<std::sync::Arc<Message>> {
    let model = model(cx);
    let own = model.auth.read(cx).uid;
    let slice = model.chat.channels.read(cx).get(daily_gaming(), channel)?.clone();
    let slice = slice.read(cx);
    slice.rows().iter().rev().find(|m| m.id > 0 && m.sender_uid != own && *m.content == *content).cloned()
}

fn toasts(cx: &App) -> Vec<(String, Option<String>)> {
    model(cx).toasts.read(cx).toasts().iter().map(|t| (t.title.to_string(), t.body.as_ref().map(|b| b.to_string()))).collect()
}

/// The pointer over row `id`'s text (its hover actions show), after a frame.
async fn hover(cx: &TestCx, list: &Entity<MessageList>, id: i64) -> Result<()> {
    let body = cx.update(|_, cx| list.read(cx).body_point(id, 0.5))?.context("the row's text on screen")?;
    cx.mouse_move(body)?;
    cx.sleep(Duration::from_millis(120)).await;
    Ok(())
}

pub(super) async fn check_delete_others(cx: TestCx) -> Result<()> {
    let composer = open(&cx, OFF_TOPIC).await?;
    ensure!(cx.update(|_, cx| actions::chat::can_delete_others(daily_gaming(), cx))?, "{MODERATOR} may not delete others' messages here");
    let text = format!("moderated {}", tag());
    let password = password()?;
    let mut peer = Peer::start(
        "member",
        &[
            "login-as", MEMBER, &password, "wait", "logged-in", "wait", "connected", COMMUNITY, "open-server", COMMUNITY, "history", OFF_TOPIC, "send", OFF_TOPIC,
            &text, "wait-sent", OFF_TOPIC, "print", "posted", "wait-gone", OFF_TOPIC, &text, "print", "gone", "logout", "wait", "logged-out",
        ],
    )?;
    peer.mark(&cx, "posted").await?;
    let t = text.clone();
    wait_for(&cx, Duration::from_secs(20), "the other member's message", move |cx| others_row(OFF_TOPIC, &t, cx).is_some()).await?;
    let id = cx.update(|_, cx| others_row(OFF_TOPIC, &text, cx).map(|m| m.id))?.context("the row")?;
    let result = async {
        let list = list_of(&cx, &composer)?;
        hover(&cx, &list, id).await?;
        let trash = cx
            .update(|_, cx| list.read(cx).action_point(id, decibell_chat::RowAction::Delete, cx))?
            .context("no trash on another member's message for a member with Manage Messages")?;
        cx.click(trash)?;
        wait_for(&cx, Duration::from_secs(5), "the delete confirmation", move |cx| {
            decibell_chat::shown_pane(cx).is_some_and(|pane| pane.read(cx).confirming_delete() == Some(id))
        })
        .await?;
        // Enter confirms as the dialog opens, after its entrance.
        cx.sleep(Duration::from_millis(350)).await;
        cx.keystroke("enter")?;
        wait_for(&cx, Duration::from_secs(20), "the server to confirm the delete", move |cx| {
            let slice = model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).cloned();
            row(OFF_TOPIC, id, cx).is_none() && !slice.is_some_and(|s| s.read(cx).is_deleting(id))
        })
        .await?;
        peer.mark(&cx, "gone").await?;
        cx.log(format_args!("{MEMBER}'s message {id}: the trash and its confirmation deleted it here and for {MEMBER}"));
        anyhow::Ok(())
    }
    .await;
    if result.is_err() && cx.update(|_, cx| row(OFF_TOPIC, id, cx).is_some())? {
        // The moderator takes it away whatever happened.
        delete(&cx, OFF_TOPIC, &[id]).await?;
    }
    result
}

pub(super) async fn check_delete_refused(cx: TestCx) -> Result<()> {
    let composer = open(&cx, OFF_TOPIC).await?;
    ensure!(!cx.update(|_, cx| actions::chat::can_delete_others(daily_gaming(), cx))?, "{ACCOUNT} may delete others' messages here");
    let text = format!("not yours {}", tag());
    let password = password()?;
    let dir = TempDir::new("delete-refused")?;
    let go = dir.0.join("go").to_string_lossy().into_owned();
    let mut peer = Peer::start(
        "moderator",
        &[
            "login-as", MODERATOR, &password, "wait", "logged-in", "wait", "connected", COMMUNITY, "open-server", COMMUNITY, "history", OFF_TOPIC, "send",
            OFF_TOPIC, &text, "wait-sent", OFF_TOPIC, "print", "posted", "wait-file", &go, "delete", OFF_TOPIC, "last", "wait-gone", OFF_TOPIC, &text, "print",
            "gone", "logout", "wait", "logged-out",
        ],
    )?;
    peer.mark(&cx, "posted").await?;
    let t = text.clone();
    wait_for(&cx, Duration::from_secs(20), "the moderator's message", move |cx| others_row(OFF_TOPIC, &t, cx).is_some()).await?;
    let id = cx.update(|_, cx| others_row(OFF_TOPIC, &text, cx).map(|m| m.id))?.context("the row")?;
    let result = async {
        let list = list_of(&cx, &composer)?;
        hover(&cx, &list, id).await?;
        let (trash, reply) = cx.update(|_, cx| {
            let l = list.read(cx);
            (l.action_point(id, decibell_chat::RowAction::Delete, cx), l.action_point(id, decibell_chat::RowAction::Reply, cx))
        })?;
        ensure!(reply.is_some() && trash.is_none(), "another member's message without Manage Messages: Reply {reply:?}, trash {trash:?}");
        cx.log("another member's message, no Manage Messages: Reply shows, no trash");
        // Asked anyway: the row goes at once, the server refuses, the row comes back.
        cx.update(|_, cx| actions::chat::delete_message(daily_gaming(), OFF_TOPIC.into(), id, cx))?;
        ensure!(cx.update(|_, cx| row(OFF_TOPIC, id, cx).is_none())?, "the row didn't go at once");
        wait_for(&cx, Duration::from_secs(4), "the refusal to put the row back", move |cx| {
            let slice = model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).cloned();
            row(OFF_TOPIC, id, cx).is_some() && !slice.is_some_and(|s| s.read(cx).is_deleting(id))
        })
        .await?;
        let toast = cx.update(|_, cx| toasts(cx).into_iter().find(|(title, _)| title == "Couldn't delete message"))?;
        let (_, reason) = toast.context("no \"Couldn't delete message\" toast")?;
        ensure!(reason.as_deref().is_some_and(|r| !r.is_empty()), "the toast gives no reason");
        let visible = cx.update(|_, cx| list.read(cx).row(id).is_some())?;
        ensure!(visible, "the list doesn't hold the restored row");
        cx.log(format_args!("refused: the row came back, the toast \"Couldn't delete message\": {:?}", reason.unwrap_or_default()));
        anyhow::Ok(())
    }
    .await;
    std::fs::write(&go, b"go")?;
    let gone = peer.mark(&cx, "gone").await;
    result?;
    gone?;
    let t = text.clone();
    wait_for(&cx, Duration::from_secs(10), "the moderator's delete here", move |cx| others_row(OFF_TOPIC, &t, cx).is_none()).await?;
    Ok(())
}

/// An old message of `#general` (far above the newest page): its id, from the community's
/// database.
fn old_general_message() -> Option<i64> {
    let db = super::media::server_db()?;
    let out = Command::new("sqlite3")
        .arg("-readonly")
        .arg(&db)
        .arg("SELECT id FROM messages WHERE channel_id = 'general' AND content <> '' ORDER BY id LIMIT 1 OFFSET 300;")
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

fn facts_of(channel: &str, id: i64, cx: &App) -> Option<decibell_model::chat::RowFacts> {
    let slice = model(cx).chat.channels.read(cx).get(daily_gaming(), channel)?.clone();
    let slice = slice.read(cx);
    slice.rows().iter().zip(slice.facts()).find(|(m, _)| m.id == id).map(|(_, f)| *f)
}

pub(super) async fn check_replies(cx: TestCx) -> Result<()> {
    let composer = open(&cx, OFF_TOPIC).await?;
    let tag = tag();
    let parent = format!("parent {tag}");
    let to_us = format!("erin replies {tag}");
    let own = format!("erin own {tag}");
    let to_erin = format!("erin to erin {tag}");
    let parent_id = send(&cx, &composer, OFF_TOPIC, &parent).await?;
    let mut posted = vec![parent_id];
    let password = password()?;
    let dir = TempDir::new("replies")?;
    let go = dir.0.join("go").to_string_lossy().into_owned();
    let mut peer = Peer::start(
        "replier",
        &[
            "login-as", REPLIER, &password, "wait", "logged-in", "wait", "connected", COMMUNITY, "open-server", COMMUNITY, "history", OFF_TOPIC, "wait-message",
            OFF_TOPIC, &parent, "send-reply", OFF_TOPIC, &parent, &to_us, "wait-sent", OFF_TOPIC, "send", OFF_TOPIC, &own, "wait-sent", OFF_TOPIC, "send-reply",
            OFF_TOPIC, &own, &to_erin, "wait-sent", OFF_TOPIC, "print", "replied", "wait-file", &go, "delete", OFF_TOPIC, "prefix:erin ", "wait-gone", OFF_TOPIC,
            &to_erin, "print", "gone", "logout", "wait", "logged-out",
        ],
    )?;
    let result = async {
        peer.mark(&cx, "replied").await?;
        let (a, b, c) = (to_us.clone(), own.clone(), to_erin.clone());
        wait_for(&cx, Duration::from_secs(20), "erin's three messages", move |cx| {
            others_row(OFF_TOPIC, &a, cx).is_some() && others_row(OFF_TOPIC, &b, cx).is_some() && others_row(OFF_TOPIC, &c, cx).is_some()
        })
        .await?;
        let (reply_to_us, reply_to_erin) = cx.update(|_, cx| (others_row(OFF_TOPIC, &to_us, cx), others_row(OFF_TOPIC, &to_erin, cx)))?;
        let (reply_to_us, reply_to_erin) = (reply_to_us.context("the reply to us")?, reply_to_erin.context("erin's reply to erin")?);
        ensure!(reply_to_us.reply.as_ref().is_some_and(|r| r.id == parent_id), "erin's reply quotes {:?}, not our {parent_id}", reply_to_us.reply);

        // The reply-to-you rail: on the reply to us only.
        let (railed, not_railed, ours) = cx.update(|_, cx| {
            (facts_of(OFF_TOPIC, reply_to_us.id, cx).map(|f| f.replies_to_me), facts_of(OFF_TOPIC, reply_to_erin.id, cx).map(|f| f.replies_to_me), facts_of(OFF_TOPIC, parent_id, cx).map(|f| f.replies_to_me))
        })?;
        ensure!(railed == Some(true) && not_railed == Some(false) && ours == Some(false), "the reply-to-you rail: to us {railed:?}, to erin {not_railed:?}, our own {ours:?}");
        cx.log("the reply-to-you rail: on erin's reply to us, not on erin's reply to erin nor on our message");

        // The quoted name opens its author's profile.
        let list = list_of(&cx, &composer)?;
        let name = cx.update(|_, cx| list.read(cx).name_bounds(reply_to_erin.id, true))?.context("the quoted name on screen")?;
        cx.mouse_move(name.center())?;
        cx.sleep(Duration::from_millis(100)).await;
        cx.click(name.center())?;
        let erin = reply_to_erin.sender_uid;
        wait_for(&cx, Duration::from_secs(3), "erin's profile", move |cx| model(cx).overlays.read(cx).profile_popup.as_ref().is_some_and(|p| p.uid == erin)).await?;
        cx.keystroke("escape")?;
        wait_for(&cx, Duration::from_secs(3), "the profile to close", |cx| model(cx).overlays.read(cx).profile_popup.is_none()).await?;
        cx.log("the quoted name opened erin's profile (Escape closed it)");

        // Reply on our message: its row carries the rail while the bar is up; Escape cancels.
        hover(&cx, &list, parent_id).await?;
        let reply = cx.update(|_, cx| list.read(cx).action_point(parent_id, decibell_chat::RowAction::Reply, cx))?.context("the Reply action")?;
        cx.click(reply)?;
        wait_for(&cx, Duration::from_secs(3), "the reply bar", move |cx| {
            composer_of(OFF_TOPIC, cx).is_some_and(|c| c.read(cx).reply() == Some(parent_id)) && decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).reply_target() == Some(parent_id))
        })
        .await?;
        focus_input(&cx, &composer)?;
        cx.keystroke("escape")?;
        wait_for(&cx, Duration::from_secs(3), "Escape to cancel the reply", |cx| {
            composer_of(OFF_TOPIC, cx).is_some_and(|c| c.read(cx).reply().is_none()) && decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).reply_target().is_none())
        })
        .await?;
        cx.log("Reply: the bar up and the rail on the message answered; Escape cancelled both");

        // Our message deleted: loaded again, erin's reply quotes "Original message was deleted".
        delete(&cx, OFF_TOPIC, &[parent_id]).await?;
        posted.retain(|id| *id != parent_id);
        cx.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some("general".into()), cx)))?;
        wait_for(&cx, Duration::from_secs(10), "#general", |cx| decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).row_count() > 0) && composer_of("general", cx).is_some()).await?;
        cx.update(|_, cx| model(cx).chat.channels.update(cx, |c, cx| c.purge(daily_gaming(), &ChannelId::from(OFF_TOPIC), cx)))?;
        cx.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some(OFF_TOPIC.into()), cx)))?;
        let a = to_us.clone();
        wait_for(&cx, Duration::from_secs(15), "#off-topic loaded again", move |cx| {
            model(cx).chat.channels.read(cx).get(daily_gaming(), OFF_TOPIC).is_some_and(|s| s.read(cx).fetched) && others_row(OFF_TOPIC, &a, cx).is_some()
        })
        .await?;
        let reloaded = cx.update(|_, cx| others_row(OFF_TOPIC, &to_us, cx))?.context("erin's reply after the reload")?;
        ensure!(reloaded.reply.as_ref().is_some_and(|r| r.sender.is_empty()), "the reloaded reply still names its parent: {:?}", reloaded.reply);
        let list = cx.update(|_, cx| decibell_chat::shown_list(cx))?.context("the list")?;
        let rid = reloaded.id;
        wait_for(&cx, Duration::from_secs(5), "the reply laid out", move |cx| decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).quoted_line_point(rid).is_some())).await?;
        let (at, named) = cx.update(|_, cx| list.read(cx).quoted_line_point(rid))?.context("the quoted line")?;
        ensure!(!named, "the deleted parent's line still names someone");
        let target = cx.update(|_, cx| list.read(cx).target_at(at, cx))?;
        ensure!(!target.as_ref().is_some_and(|(_, t)| t.starts_with("Reply")), "the deleted parent's line is a button: {target:?}");
        cx.mouse_move(at)?;
        cx.sleep(Duration::from_millis(100)).await;
        cx.click(at)?;
        cx.sleep(Duration::from_millis(400)).await;
        let (highlighted, popup) = cx.update(|_, cx| (list.read(cx).highlighted(), model(cx).overlays.read(cx).profile_popup.is_some()))?;
        ensure!(highlighted.is_none() && !popup, "a click on the deleted parent's line did something: highlighted {highlighted:?}, profile {popup}");
        cx.log("our message deleted: loaded again, erin's reply reads \"Original message was deleted\", and a click on it does nothing");

        // A reply to a message far back in #general: its quoted line jumps there, loading it.
        let old = old_general_message().context("no old #general message (the community's database through sqlite3)")?;
        let general = open(&cx, "general").await?;
        let loaded = cx.update(|_, cx| row("general", old, cx).is_some())?;
        ensure!(!loaded, "message {old} is loaded already: pick an older one");
        let far = format!("far back {tag}");
        cx.update(|_, cx| actions::chat::send_message(daily_gaming(), "general".into(), &far, old, cx))?;
        let far_id = echoed(&cx, "general", &far).await?;
        let list = list_of(&cx, &general)?;
        let fid = far_id;
        wait_for(&cx, Duration::from_secs(5), "the reply laid out", move |cx| decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).reply_line_point(fid).is_some())).await?;
        let line = cx.update(|_, cx| list.read(cx).reply_line_point(far_id))?.context("the quoted line")?;
        cx.mouse_move(line)?;
        cx.sleep(Duration::from_millis(100)).await;
        cx.click(line)?;
        let took = wait_for(&cx, Duration::from_secs(15), "the jump to the old message", move |cx| {
            decibell_chat::shown_list(cx).is_some_and(|l| l.read(cx).highlighted() == Some(old) && l.read(cx).row_screen_y(old).is_some())
        })
        .await;
        // Back to the present and the reply deleted, whatever the jump did.
        let present = cx.update(|_, cx| actions::chat::jump_to_present(daily_gaming(), "general".into(), cx))?;
        wait_for(&cx, Duration::from_secs(15), "the present again", move |cx| row("general", far_id, cx).is_some()).await?;
        drop(present);
        delete(&cx, "general", &[far_id]).await?;
        let took = took?;
        cx.log(format_args!("a reply to message {old} (not loaded): its quoted line jumped there in {} ms and flashed it", took.as_millis()));
        cx.update(|_, cx| model(cx).nav.update(cx, |nav, cx| nav.set_active_channel(Some(OFF_TOPIC.into()), cx)))?;
        anyhow::Ok(())
    }
    .await;
    std::fs::write(&go, b"go")?;
    let gone = peer.mark(&cx, "gone").await;
    let _ = open(&cx, OFF_TOPIC).await;
    delete(&cx, OFF_TOPIC, &posted).await?;
    result?;
    gone?;
    Ok(())
}
