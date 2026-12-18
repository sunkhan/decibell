//! Live typing indicators for community channels/threads and DMs.
//!
//! Zero-idle-work guarantee:
//! - No timers run when nobody is typing (`expiry_timer == None`).
//! - When one or more users are typing across any number of servers/DMs, a SINGLE shared
//!   GPUI timer sleeps until the earliest 8 s expiry.
//! - Emits keyed [`TypingChanged(TypingTarget)`] events so typing in a background server
//!   never redraws the active chat pane or DM view.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::{Context, EventEmitter, SharedString, Task};

use crate::ids::{ChannelId, ServerId, Uid};

/// How long a `TYPING_EVENT` / `DM_TYPING_EVENT` stays visible without a refresh.
pub const TYPING_TTL: Duration = Duration::from_secs(8);

/// Minimum interval between outbound `TYPING_START` / `DM_TYPING_START` packets per target.
pub const TYPING_SEND_THROTTLE: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypingTarget {
    Channel(ServerId, ChannelId),
    Dm(Uid),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypingChanged(pub TypingTarget);

impl EventEmitter<TypingChanged> for TypingStore {}

struct TyperEntry {
    username: SharedString,
    expires_at: Instant,
}

#[derive(Default)]
pub struct TypingStore {
    active: HashMap<TypingTarget, HashMap<Uid, TyperEntry>>,
    /// Outbound throttle per target (prevents spamming typing packets on every keystroke).
    last_sent: HashMap<TypingTarget, Instant>,
    /// Single shared expiry timer across all targets; `None` when `active` is empty.
    expiry_timer: Option<Task<()>>,
}

impl TypingStore {
    /// Active typers for `target`, ordered stably by uid.
    pub fn typers(&self, target: &TypingTarget, now: Instant) -> Vec<(Uid, SharedString)> {
        let Some(map) = self.active.get(target) else {
            return Vec::new();
        };
        let mut out: Vec<(Uid, SharedString)> = map
            .iter()
            .filter(|(_, e)| e.expires_at > now)
            .map(|(&uid, e)| (uid, e.username.clone()))
            .collect();
        out.sort_by_key(|(uid, _)| *uid);
        out
    }

    /// Returns true if we should send an outbound typing event for `target` right now,
    /// recording the timestamp if so.
    pub fn should_send(&mut self, target: TypingTarget, now: Instant) -> bool {
        if let Some(&prev) = self.last_sent.get(&target)
            && now.saturating_duration_since(prev) < TYPING_SEND_THROTTLE
        {
            return false;
        }
        self.last_sent.insert(target, now);
        true
    }

    /// Clears outbound throttle for `target` (e.g. immediately after sending a message).
    pub fn reset_outbound_throttle(&mut self, target: &TypingTarget) {
        self.last_sent.remove(target);
    }

    pub fn note_typing(
        &mut self,
        target: TypingTarget,
        uid: Uid,
        username: SharedString,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        if uid <= 0 {
            return;
        }
        let expires_at = now + TYPING_TTL;
        let map = self.active.entry(target.clone()).or_default();
        let was_present = map.contains_key(&uid);
        map.insert(uid, TyperEntry { username, expires_at });
        self.schedule_expiry(now, cx);
        if !was_present {
            cx.emit(TypingChanged(target));
        }
    }

    /// Immediately clears `uid` from `target` (called when their message arrives).
    pub fn clear_user(&mut self, target: &TypingTarget, uid: Uid, cx: &mut Context<Self>) {
        let removed = if let Some(map) = self.active.get_mut(target) {
            let r = map.remove(&uid).is_some();
            if map.is_empty() {
                self.active.remove(target);
            }
            r
        } else {
            false
        };
        if removed {
            if self.active.is_empty() {
                self.expiry_timer = None;
            }
            cx.emit(TypingChanged(target.clone()));
        }
    }

    pub fn clear_server(&mut self, server: ServerId, cx: &mut Context<Self>) {
        let targets: Vec<TypingTarget> = self
            .active
            .keys()
            .filter(|t| matches!(t, TypingTarget::Channel(s, _) if *s == server))
            .cloned()
            .collect();
        for t in targets {
            self.active.remove(&t);
            cx.emit(TypingChanged(t));
        }
        if self.active.is_empty() {
            self.expiry_timer = None;
        }
    }

    pub fn reset_for_logout(&mut self, cx: &mut Context<Self>) {
        let targets: Vec<TypingTarget> = self.active.keys().cloned().collect();
        self.active.clear();
        self.last_sent.clear();
        self.expiry_timer = None;
        for t in targets {
            cx.emit(TypingChanged(t));
        }
    }

    fn schedule_expiry(&mut self, now: Instant, cx: &mut Context<Self>) {
        let earliest = self
            .active
            .values()
            .flat_map(|m| m.values())
            .map(|e| e.expires_at)
            .min();
        let Some(deadline) = earliest else {
            self.expiry_timer = None;
            return;
        };
        let wait = deadline.saturating_duration_since(now).max(Duration::from_millis(50));
        self.expiry_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let now = cx.background_executor().now();
            let _ = this.update(cx, |this, cx| this.sweep_expired(now, cx));
        }));
    }

    fn sweep_expired(&mut self, now: Instant, cx: &mut Context<Self>) {
        let mut changed = Vec::new();
        self.active.retain(|target, map| {
            let before = map.len();
            map.retain(|_, e| e.expires_at > now);
            if map.len() != before {
                changed.push(target.clone());
            }
            !map.is_empty()
        });
        for t in changed {
            cx.emit(TypingChanged(t));
        }
        self.schedule_expiry(now, cx);
    }
}

/// Formats active typer display names cleanly:
/// - 1: `"Alice is typing..."`
/// - 2: `"Alice and Bob are typing..."`
/// - 3: `"Alice, Bob, and Carol are typing..."`
/// - 4+: `"Several people are typing..."`
pub fn format_typing_label(names: &[SharedString]) -> Option<SharedString> {
    match names.len() {
        0 => None,
        1 => Some(format!("{} is typing...", names[0]).into()),
        2 => Some(format!("{} and {} are typing...", names[0], names[1]).into()),
        3 => Some(format!("{}, {}, and {} are typing...", names[0], names[1], names[2]).into()),
        _ => Some(SharedString::new_static("Several people are typing...")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_label_formatting() {
        assert_eq!(format_typing_label(&[]), None);
        assert_eq!(format_typing_label(&["Alice".into()]).as_deref(), Some("Alice is typing..."));
        assert_eq!(
            format_typing_label(&["Alice".into(), "Bob".into()]).as_deref(),
            Some("Alice and Bob are typing...")
        );
        assert_eq!(
            format_typing_label(&["Alice".into(), "Bob".into(), "Carol".into()]).as_deref(),
            Some("Alice, Bob, and Carol are typing...")
        );
        assert_eq!(
            format_typing_label(&["A".into(), "B".into(), "C".into(), "D".into()]).as_deref(),
            Some("Several people are typing...")
        );
    }
}
