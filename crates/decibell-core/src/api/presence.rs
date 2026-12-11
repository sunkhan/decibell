//! User statuses (docs/superpowers/specs/2026-10-11-user-status-design.md):
//! the status menu and auto-away. Central saves the chosen status and fans
//! out what others may see; communities only learn "report me offline"
//! while the user is invisible. Invisible is the account's (multi-device):
//! this device's community connections follow it (`apply_hidden`, which
//! central's router calls when another device changes it).

use crate::api::CoreError;
use crate::net::connection::build_packet;
use crate::net::proto::{
    packet, PresenceSubscribe, PresenceVisibility, SetActivityRequest, SetIdleRequest,
    SetStatusMessageRequest, SetStatusRequest, UserActivity,
};
use crate::state;

/// Queue one packet on the central connection. Returns `true` when the packet
/// was handed to the active central write task; `false` when disconnected or timed out.
async fn send_to_central(ty: packet::Type, payload: packet::Payload) -> bool {
    let state_arc = state::shared();
    let (tx, data) = {
        let s = state_arc.lock().await;
        let Some(tx) = s.central.as_ref().and_then(|c| c.connection_write_tx()) else {
            return false;
        };
        if s.token.is_none() {
            return false;
        }
        (tx, build_packet(ty, payload, s.token.as_deref()))
    };
    matches!(
        tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(data)).await,
        Ok(Ok(()))
    )
}

/// Most accounts central watches for one connection (SessionManager::MAX_WATCH).
const MAX_WATCH: usize = 5000;

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct PresenceSubscribeArgs {
    /// Every account the renderer is showing; replaces the previous set.
    pub uids: Vec<i64>,
}

/// Presence by subscription (docs/superpowers/specs/2026-10-15-central-
/// scaling-design.md): central sends statuses and profile changes only for
/// these accounts. Kept here and re-sent after every central login.
pub async fn presence_subscribe(args: PresenceSubscribeArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let mut uids: Vec<i64> = args.uids.into_iter().filter(|u| *u > 0).collect();
        uids.truncate(MAX_WATCH);
        let state_arc = state::shared();
        let (tx, data) = {
            let mut s = state_arc.lock().await;
            if s.presence_watch == uids {
                return Ok(());
            }
            s.presence_watch = uids.clone();
            let (Some(tx), Some(token)) = (s.central.as_ref().and_then(|c| c.connection_write_tx()), s.token.as_deref())
            else {
                return Ok(());  // sent with the next login
            };
            (
                tx,
                build_packet(
                    packet::Type::PresenceSubscribe,
                    packet::Payload::PresenceSubscribe(PresenceSubscribe { uids }),
                    Some(token),
                ),
            )
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(data)).await;
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStatusArgs {
    /// "online" | "away" | "dnd" | "invisible"
    pub status: String,
}

pub async fn set_status(args: SetStatusArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let status = crate::presence::parse_status(&args.status)
            .ok_or_else(|| CoreError::invalid(format!("Unknown status: {}", args.status)))?;
        let hidden = status == crate::net::proto::PresenceStatus::PresenceInvisible;
        let was_hidden = crate::presence::set_hidden(hidden);

        send_to_central(
            packet::Type::SetStatusReq,
            packet::Payload::SetStatusReq(SetStatusRequest { status: status as i32 }),
        )
        .await;

        if hidden != was_hidden {
            crate::activity::set_hidden(hidden);
            crate::api::presence::tell_communities_hidden(hidden).await;
        }
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetStatusMessageArgs {
    pub text: String,
    pub emoji: String,
    /// Seconds until central clears it; 0 = keep until changed.
    pub clear_after: u32,
}

/// The custom status message (docs/superpowers/specs/2026-10-12-status-
/// messages-design.md). Central normalises and saves it, and everyone sees
/// it with our presence. Empty text and emoji clears it.
pub async fn set_status_message(args: SetStatusMessageArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        send_to_central(
            packet::Type::SetStatusMessageReq,
            packet::Payload::SetStatusMessageReq(SetStatusMessageRequest {
                text: args.text,
                emoji: args.emoji,
                clear_after: i64::from(args.clear_after),
            }),
        )
        .await;
        Ok(())
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetActivityArgs {
    /// None clears the session's activity.
    pub activity: Option<crate::events::UserActivityPayload>,
}

/// Update this device's live activity on central (ephemeral per-session; never persisted).
pub async fn set_activity(args: SetActivityArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        let proto: Vec<UserActivity> = args
            .activity
            .as_ref()
            .and_then(crate::presence::activity_to_proto)
            .into_iter()
            .collect();
        send_activities_to_central(proto).await;
        Ok(())
    })
    .await
}

/// Deduplicated central send shared by `api::presence::set_activity` and the
/// automatic activity supervisor.
///
/// Updates the desired local activity list and emits an optimistic `LocalActivityChanged`
/// event immediately, then queues `SET_ACTIVITY_REQ` on central if this exact list
/// hasn't already been sent on the current connection. Never poisons deduplication
/// when disconnected or if the send fails.
pub(crate) async fn send_activities_to_central(activities: Vec<UserActivity>) {
    let changed = crate::presence::set_current_activities(activities.clone());
    if changed {
        if activities.is_empty() {
            log::info!("[activity] cleared");
        } else {
            let names: Vec<&str> = activities.iter().map(|a| a.name.as_str()).collect();
            log::info!("[activity] active: {}", names.join(", "));
        }
        let payloads = crate::presence::activities_from_proto(None, activities.clone());
        crate::events::emit_local_activity_changed(payloads);
    }
    if crate::presence::is_activities_sent(&activities) {
        return;
    }
    let queued = send_to_central(
        packet::Type::SetActivityReq,
        packet::Payload::SetActivityReq(SetActivityRequest {
            activity: activities.first().cloned(),
            activities: activities.clone(),
        }),
    )
    .await;
    if queued {
        crate::presence::mark_activities_sent(activities);
    } else if !activities.is_empty() {
        log::warn!("[activity] central not ready; SET_ACTIVITY_REQ will retry on sign-in");
    }
}

/// Update the core's live activity detection config (called whenever Settings → Activity changes).
pub async fn update_activity_config(config: crate::activity::ActivityConfig) -> Result<(), CoreError> {
    crate::rt::run(async move {
        crate::activity::configure(config);
        Ok(())
    })
    .await
}

/// Snapshot of currently running non-system applications for Settings → Activity's "Add Game" picker.
pub async fn list_running_apps() -> Result<Vec<crate::activity::RunningApp>, CoreError> {
    crate::rt::run(async move {
        crate::rt::spawn_blocking(crate::activity::list_running_apps_snapshot)
            .await
            .map_err(|e| CoreError::other(e.to_string()))
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SystemIdleArgs {
    pub threshold_seconds: u32,
}

/// Auto-away's idle source where Electron's powerMonitor reads nothing
/// (Linux Wayland — see system_idle.rs): "idle" | "active" | "locked", or
/// "unsupported" and the renderer asks powerMonitor instead.
pub async fn system_idle_state(args: SystemIdleArgs) -> Result<String, CoreError> {
    crate::rt::run(async move {
        let threshold = args.threshold_seconds.max(1);
        crate::rt::spawn_blocking(move || crate::system_idle::state(threshold).to_string())
            .await
            .map_err(|e| CoreError::other(e.to_string()))
    })
    .await
}

/// Events instead of asking `system_idle_state` on a timer: true when
/// `SystemIdleChanged` will come for this threshold (Wayland with
/// ext-idle-notify), false where the state must still be asked for (it also
/// reports screen lock, which has no event). For a native client; the
/// Electron renderer keeps asking.
pub async fn subscribe_system_idle(args: SystemIdleArgs) -> Result<bool, CoreError> {
    crate::rt::run(async move {
        let threshold = args.threshold_seconds.max(1);
        crate::rt::spawn_blocking(move || crate::system_idle::subscribe(threshold))
            .await
            .map_err(|e| CoreError::other(e.to_string()))
    })
    .await
}

#[cfg_attr(feature = "napi", napi_derive::napi(object))]
pub struct SetIdleArgs {
    pub idle: bool,
}

/// Auto-away: no input for the user's idle threshold, a locked screen or
/// sleep (renderer-detected). Central turns an ONLINE user AWAY meanwhile.
pub async fn set_idle(args: SetIdleArgs) -> Result<(), CoreError> {
    crate::rt::run(async move {
        if crate::presence::set_idle(args.idle) == args.idle {
            return Ok(());
        }
        send_to_central(
            packet::Type::SetIdleReq,
            packet::Payload::SetIdleReq(SetIdleRequest { idle: args.idle }),
        )
        .await;
        Ok(())
    })
    .await
}

/// Another device of this account changed its status (OWN_PRESENCE,
/// multi-device): Invisible is the account's, so this device's communities
/// follow it too.
pub(crate) async fn apply_hidden(hidden: bool) {
    if crate::presence::set_hidden(hidden) != hidden {
        crate::activity::set_hidden(hidden);
        tell_communities_hidden(hidden).await;
    }
}

/// Entering or leaving Invisible: every connected community stops (or
/// resumes) reporting us online. New connections carry it in their auth.
pub(crate) async fn tell_communities_hidden(hidden: bool) {
    let state_arc = state::shared();
    let sends: Vec<_> = {
        let s = state_arc.lock().await;
        s.communities
            .values()
            .filter_map(|c| {
                c.connection_write_tx().map(|tx| {
                    let data = build_packet(
                        packet::Type::PresenceVisibility,
                        packet::Payload::PresenceVisibility(PresenceVisibility { hidden }),
                        None,
                    );
                    (tx, data)
                })
            })
            .collect()
    };
    for (tx, data) in sends {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), tx.send(data)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{testing, CoreEvent};
    use crate::net::proto::ActivityType;

    #[tokio::test]
    async fn send_activity_emits_local_event_without_poisoning_when_disconnected() {
        crate::state::init();
        testing::install_recording_sink();
        crate::presence::reset();
        let _ = testing::take_events(|e| matches!(e, CoreEvent::LocalActivityChanged(_)));

        let dota = UserActivity {
            r#type: ActivityType::ActivityPlaying as i32,
            name: "Dota 2".into(),
            app_id: "steam:570".into(),
            ..Default::default()
        };
        send_activities_to_central(vec![dota.clone()]).await;

        assert_eq!(crate::presence::current_activities(), vec![dota.clone()]);
        // Central is not connected in unit tests, so LAST_SENT_ACTIVITIES must NOT be marked sent.
        assert!(!crate::presence::is_activities_sent(std::slice::from_ref(&dota)));

        let evts = testing::take_events(|e| matches!(e, CoreEvent::LocalActivityChanged(_)));
        assert_eq!(evts.len(), 1);
        match &evts[0] {
            CoreEvent::LocalActivityChanged(p) => {
                assert_eq!(p.activity.as_ref().map(|a| a.name.as_str()), Some("Dota 2"));
                assert_eq!(p.activities.len(), 1);
            }
            _ => unreachable!(),
        }

        // Clearing emits LocalActivityChanged(empty).
        send_activities_to_central(Vec::new()).await;
        assert!(crate::presence::current_activities().is_empty());
        let evts = testing::take_events(|e| matches!(e, CoreEvent::LocalActivityChanged(_)));
        assert_eq!(evts.len(), 1);
        match &evts[0] {
            CoreEvent::LocalActivityChanged(p) => {
                assert!(p.activity.is_none());
                assert!(p.activities.is_empty());
            }
            _ => unreachable!(),
        }
    }
}
