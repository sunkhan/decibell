//! User statuses (docs/superpowers/specs/2026-10-11-user-status-design.md).
//!
//! Central owns the chosen status; native only keeps what it must replay on
//! its own: whether communities should report us offline (Invisible — sent
//! in every COMMUNITY_AUTH_REQ, so a reconnect never shows us online), and
//! the auto-away idle flag (session-only on central, so it is re-sent after
//! a central reconnect). Lock-free so the connect paths never take AppState.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::events::UserActivityPayload;
use crate::net::proto::{ActivityType, PresenceStatus, UserActivity};

static HIDDEN: AtomicBool = AtomicBool::new(false);
static IDLE: AtomicBool = AtomicBool::new(false);
static CURRENT_ACTIVITY: Mutex<Option<UserActivity>> = Mutex::new(None);

pub fn hidden() -> bool {
    HIDDEN.load(Ordering::SeqCst)
}

/// Returns the previous value.
pub fn set_hidden(hidden: bool) -> bool {
    HIDDEN.swap(hidden, Ordering::SeqCst)
}

pub fn idle() -> bool {
    IDLE.load(Ordering::SeqCst)
}

/// Returns the previous value.
pub fn set_idle(idle: bool) -> bool {
    IDLE.swap(idle, Ordering::SeqCst)
}

/// Current session-local activity replayed on central reconnect.
pub fn current_activity() -> Option<UserActivity> {
    CURRENT_ACTIVITY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Replace the session-local activity. Returns `true` if it changed.
pub fn set_current_activity(next: Option<UserActivity>) -> bool {
    let mut guard = CURRENT_ACTIVITY.lock().unwrap_or_else(|e| e.into_inner());
    if *guard == next {
        return false;
    }
    *guard = next;
    true
}

/// Logout: the next account starts visible, active, and with no activity.
pub fn reset() {
    HIDDEN.store(false, Ordering::SeqCst);
    IDLE.store(false, Ordering::SeqCst);
    *CURRENT_ACTIVITY.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn activity_type_name(raw: i32) -> &'static str {
    match ActivityType::try_from(raw) {
        Ok(ActivityType::ActivityListening) => "listening",
        Ok(ActivityType::ActivityWatching) => "watching",
        Ok(ActivityType::ActivityCompeting) => "competing",
        _ => "playing",
    }
}

pub fn parse_activity_type(name: &str) -> ActivityType {
    match name {
        "listening" => ActivityType::ActivityListening,
        "watching" => ActivityType::ActivityWatching,
        "competing" => ActivityType::ActivityCompeting,
        _ => ActivityType::ActivityPlaying,
    }
}

pub fn activity_from_proto(a: Option<UserActivity>) -> Option<UserActivityPayload> {
    let a = a?;
    if a.name.is_empty() {
        return None;
    }
    Some(UserActivityPayload {
        activity_type: activity_type_name(a.r#type).to_string(),
        name: a.name,
        details: a.details,
        state: a.state,
        started_at: a.started_at,
        ends_at: a.ends_at,
        large_text: a.large_text,
        app_id: a.app_id,
    })
}

pub fn activity_to_proto(a: &UserActivityPayload) -> Option<UserActivity> {
    let name = a.name.trim();
    if name.is_empty() {
        return None;
    }
    Some(UserActivity {
        r#type: parse_activity_type(&a.activity_type) as i32,
        name: name.to_string(),
        details: a.details.clone(),
        state: a.state.clone(),
        started_at: a.started_at.max(0),
        ends_at: if a.ends_at > a.started_at.max(0) { a.ends_at } else { 0 },
        large_text: a.large_text.clone(),
        app_id: a.app_id.clone(),
    })
}

/// Wire value → the renderer's name. INVISIBLE only ever describes the
/// local user (others who are invisible are simply absent).
pub fn status_name(raw: i32) -> &'static str {
    match PresenceStatus::try_from(raw) {
        Ok(PresenceStatus::PresenceAway) => "away",
        Ok(PresenceStatus::PresenceDnd) => "dnd",
        Ok(PresenceStatus::PresenceInvisible) => "invisible",
        _ => "online",
    }
}

pub fn parse_status(name: &str) -> Option<PresenceStatus> {
    match name {
        "online" => Some(PresenceStatus::PresenceOnline),
        "away" => Some(PresenceStatus::PresenceAway),
        "dnd" => Some(PresenceStatus::PresenceDnd),
        "invisible" => Some(PresenceStatus::PresenceInvisible),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_names_round_trip() {
        for name in ["online", "away", "dnd", "invisible"] {
            let s = parse_status(name).expect("known status");
            assert_eq!(status_name(s as i32), name);
        }
        assert_eq!(parse_status("busy"), None);
        // An unknown wire value from a newer central reads as online.
        assert_eq!(status_name(42), "online");
    }
}
