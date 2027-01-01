//! Test-only steps of `decibell-headless` for a community's owner or moderator on the local stack:
//! a throwaway channel with an @everyone overwrite (the voice self-tests' channel without STREAM),
//! removed again by its name's prefix (also after a failed test), and voice moderation by name.
//! Each waits for the community's answer and fails on a refusal.

use std::time::{Duration, Instant};

use decibell_core::api::{channels, community};
use decibell_core::events::CoreEvent;
use decibell_model::stores::community::ChannelKind;
use decibell_model::{Model, ServerId};
use gpui::AsyncApp;

pub const USAGE: &str = "\
Admin steps (test only: the open community's owner or a moderator):
  channel-create <name> <text|voice>
                                  create a channel at the end of the uncategorized ones, waited
                                  for until it is listed
  channel-everyone <name> <allow> <deny>
                                  set the @everyone overwrite of that channel (bit masks as
                                  decimals; 0 0 clears it), waited for until the community answers
  channel-delete-prefix <prefix>  delete every channel whose name starts with <prefix> (none is
                                  fine), each waited for until it is gone
  voice-mod <user> <action>       server_mute | server_unmute | server_deafen | server_undeafen |
                                  disconnect, on a member by name (in voice or not: the flags are
                                  kept on the member), waited for until the community answers";

#[derive(Debug, Clone)]
pub enum AdminStep {
    ChannelCreate { name: String, kind: String },
    ChannelEveryone { name: String, allow: i64, deny: i64 },
    ChannelDeletePrefix(String),
    VoiceMod { user: String, action: String },
}

type Args = std::vec::IntoIter<String>;

fn next(what: &str, it: &mut Args) -> Result<String, String> {
    it.next().ok_or(format!("{what}: missing argument"))
}

fn mask(what: &str, it: &mut Args) -> Result<i64, String> {
    next(what, it)?.parse().map_err(|_| format!("{what}: not a bit mask"))
}

pub fn parse(arg: &str, it: &mut Args) -> Result<Option<AdminStep>, String> {
    Ok(Some(match arg {
        "channel-create" => {
            let name = next(arg, it)?;
            let kind = next(arg, it)?;
            if kind != "text" && kind != "voice" {
                return Err(format!("channel-create: text or voice, not {kind:?}"));
            }
            AdminStep::ChannelCreate { name, kind }
        }
        "channel-everyone" => AdminStep::ChannelEveryone { name: next(arg, it)?, allow: mask(arg, it)?, deny: mask(arg, it)? },
        "channel-delete-prefix" => {
            let prefix = next(arg, it)?;
            if prefix.len() < 4 {
                return Err("channel-delete-prefix: a prefix of 4 characters at least".into());
            }
            AdminStep::ChannelDeletePrefix(prefix)
        }
        "voice-mod" => {
            let user = next(arg, it)?;
            let action = next(arg, it)?;
            if !["server_mute", "server_unmute", "server_deafen", "server_undeafen", "disconnect"].contains(&action.as_str()) {
                return Err(format!("voice-mod: unknown action {action:?}"));
            }
            AdminStep::VoiceMod { user, action }
        }
        _ => return Ok(None),
    }))
}

fn open_server(model: &Model, cx: &mut AsyncApp) -> Result<ServerId, String> {
    cx.update(|cx| model.nav.read(cx).active_server).ok_or("no community open (open-server first)".into())
}

/// The ids of the open community's channels whose name `matches`.
fn channels_where(model: &Model, server: ServerId, cx: &mut AsyncApp, matches: impl Fn(&str) -> bool) -> Vec<String> {
    cx.update(|cx| {
        model
            .community(server, cx)
            .map(|c| c.channels.read(cx).list().iter().filter(|c| matches(&c.name)).map(|c| c.id.to_string()).collect())
            .unwrap_or_default()
    })
}

/// Waits for the core's next answer that `pick` takes (Some(Ok) / Some(Err)), subscribed before
/// `send` runs so a quick answer isn't missed.
async fn answered(
    model: &Model,
    timeout: Duration,
    cx: &mut AsyncApp,
    what: &str,
    send: impl std::future::Future<Output = Result<(), decibell_core::api::CoreError>>,
    pick: impl Fn(&CoreEvent) -> Option<Result<(), String>> + 'static,
) -> Result<(), String> {
    let (tx, rx) = futures::channel::oneshot::channel::<Result<(), String>>();
    let tx = std::cell::RefCell::new(Some(tx));
    let _sub = cx.update(|cx| {
        cx.subscribe(&model.answers, move |_, event: &CoreEvent, _| {
            if let Some(result) = pick(event)
                && let Some(tx) = tx.borrow_mut().take()
            {
                let _ = tx.send(result);
            }
        })
    });
    send.await.map_err(|e| format!("{what}: {e}"))?;
    let timer = cx.background_executor().timer(timeout);
    futures::pin_mut!(rx, timer);
    match futures::future::select(rx, timer).await {
        futures::future::Either::Left((Ok(result), _)) => result.map_err(|e| format!("{what}: refused: {e}")),
        futures::future::Either::Left((Err(_), _)) => Err(format!("{what}: the answer was dropped")),
        futures::future::Either::Right(_) => Err(format!("{what}: no answer in {} s", timeout.as_secs())),
    }
}

async fn wait_until(timeout: Duration, cx: &mut AsyncApp, what: &str, mut done: impl FnMut(&mut AsyncApp) -> bool) -> Result<(), String> {
    let started = Instant::now();
    while !done(cx) {
        if started.elapsed() > timeout {
            return Err(format!("{what}: not seen in {} s", timeout.as_secs()));
        }
        cx.background_executor().timer(Duration::from_millis(50)).await;
    }
    Ok(())
}

pub async fn run(step: &AdminStep, model: &Model, timeout: Duration, cx: &mut AsyncApp) -> Result<(), String> {
    let server = open_server(model, cx)?;
    match step {
        AdminStep::ChannelCreate { name, kind } => {
            channels::create_channel(channels::CreateChannelArgs {
                server_id: server.wire(),
                name: name.clone(),
                channel_type: kind.clone(),
                voice_bitrate_kbps: 0,
                voice_user_limit: None,
                category_id: None,
                encrypted: None,
            })
            .await
            .map_err(|e| format!("channel-create: {e}"))?;
            let want = if kind == "voice" { ChannelKind::Voice } else { ChannelKind::Text };
            let named = name.clone();
            wait_until(timeout, cx, "channel-create", |cx| {
                cx.update(|cx| {
                    model.community(server, cx).is_some_and(|c| c.channels.read(cx).list().iter().any(|c| *c.name == *named && c.kind == want))
                })
            })
            .await?;
            let id = channels_where(model, server, cx, |n| n == name.as_str()).into_iter().next().unwrap_or_default();
            crate::say(format!("CHANNEL-CREATED {name} {id}"));
        }
        AdminStep::ChannelEveryone { name, allow, deny } => {
            let id = channels_where(model, server, cx, |n| n == name.as_str()).into_iter().next().ok_or(format!("channel-everyone: no channel {name:?}"))?;
            // The default role's id, from the role list (asked for: it isn't sent at sign-in).
            let everyone = |cx: &mut AsyncApp| {
                cx.update(|cx| model.community(server, cx).and_then(|c| c.roles.read(cx).list().iter().find(|r| r.is_default).map(|r| r.id)))
            };
            if everyone(cx).is_none() {
                community::list_roles(community::ListRolesArgs { server_id: server.wire() }).await.map_err(|e| format!("channel-everyone: {e}"))?;
                wait_until(timeout, cx, "channel-everyone: the role list", |cx| everyone(cx).is_some()).await?;
            }
            let role = everyone(cx).ok_or("channel-everyone: no default role")?;
            let send = channels::set_channel_overwrite(channels::SetChannelOverwriteArgs {
                server_id: server.wire(),
                channel_id: id.clone(),
                target_type: "role".into(),
                target_id: role.to_string(),
                target_uid: None,
                allow: *allow,
                deny: *deny,
            });
            let wire = server.wire();
            answered(model, timeout, cx, "channel-everyone", send, move |event| match event {
                CoreEvent::ChannelActionResponded(p) if p.server_id == wire && p.action == "overwrite" => {
                    Some(if p.success { Ok(()) } else { Err(p.message.clone()) })
                }
                _ => None,
            })
            .await?;
            crate::say(format!("CHANNEL-EVERYONE {name} allow {allow} deny {deny}"));
        }
        AdminStep::ChannelDeletePrefix(prefix) => {
            let ids = channels_where(model, server, cx, |n| n.starts_with(prefix.as_str()));
            for id in &ids {
                channels::delete_channel(channels::DeleteChannelArgs { server_id: server.wire(), channel_id: id.clone() })
                    .await
                    .map_err(|e| format!("channel-delete-prefix: {e}"))?;
                let gone = id.clone();
                wait_until(timeout, cx, "channel-delete-prefix", |cx| {
                    cx.update(|cx| {
                        model.community(server, cx).is_none_or(|c| !c.channels.read(cx).list().iter().any(|c| c.id == gone))
                    })
                })
                .await?;
            }
            crate::say(format!("CHANNELS-DELETED {prefix} {}", ids.len()));
        }
        AdminStep::VoiceMod { user, action } => {
            let uid = crate::live::uid_by_name(model, user, cx)?;
            let send = community::voice_mod(community::VoiceModArgs {
                server_id: server.wire(),
                username: Some(user.clone()),
                uid,
                action: action.clone(),
                channel_id: None,
                frequency: None,
            });
            let wire = server.wire();
            // The community answers every voice moderation as "voice_mod" (`src/community/main.cpp`).
            answered(model, timeout, cx, "voice-mod", send, move |event| match event {
                CoreEvent::ModActionResponded(p) if p.server_id == wire && p.action == "voice_mod" && p.uid == uid => {
                    Some(if p.success { Ok(()) } else { Err(p.message.clone()) })
                }
                _ => None,
            })
            .await?;
            crate::say(format!("VOICE-MOD {user} {action}"));
        }
    }
    Ok(())
}
