//! Account-scoped notification settings, mutes, and pure notification decision engine.
//!
//! Settings live on Central (`user_notification_settings`) and sync across devices via
//! `NOTIFICATION_SETTINGS_RES` / `NOTIFICATION_SETTINGS_SYNC`.
//!
//! Zero-idle-work guarantee: when no temporary mute (`muted_until > now`) exists, no timer
//! is running. When one or more temporary mutes exist, a single shared GPUI task sleeps
//! until the earliest expiry, cleans up expired entries, and reschedules if another remains.

use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use decibell_core::events::NotificationSettingPayload;
use gpui::{Context, EventEmitter, SharedString, Task};

use crate::ids::{ChannelId, ServerId, Uid};
use crate::live::Sound;
use crate::live::presence::DisplayStatus;

/// Mirrors `proto::NotificationSetting::Scope`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotificationScope {
    Global = 0,
    Server = 1,
    Channel = 2,
    Dm = 3,
}

impl NotificationScope {
    pub fn from_wire(v: i32) -> Self {
        match v {
            1 => Self::Server,
            2 => Self::Channel,
            3 => Self::Dm,
            _ => Self::Global,
        }
    }
}

/// Mirrors `proto::NotificationSetting::Level`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum NotificationLevel {
    /// Inherit from parent scope (Channel -> Server -> Global -> All).
    #[default]
    Inherit = 0,
    /// Sounds + desktop banners + markers for all messages.
    All = 1,
    /// Sounds + desktop banners + red badge on mentions/replies; white dot on other messages.
    Mentions = 2,
    /// Visual markers (dots & badges) only; no sounds, desktop banners, or taskbar flash.
    Markers = 3,
    /// Completely silent: no sounds, no desktop banners, no unread dots or badges.
    Nothing = 4,
}

impl NotificationLevel {
    pub fn from_wire(v: i32) -> Self {
        match v {
            1 => Self::All,
            2 => Self::Mentions,
            3 => Self::Markers,
            4 => Self::Nothing,
            _ => Self::Inherit,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Inherit => "Use Default",
            Self::All => "All Messages",
            Self::Mentions => "Only @mentions",
            Self::Markers => "Markers Only (No Sounds)",
            Self::Nothing => "Nothing",
        }
    }
}

/// Key identifying a notification setting row.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NotificationKey {
    Global,
    Server(ServerId),
    Channel(ServerId, ChannelId),
    Dm(Uid),
}

impl NotificationKey {
    pub fn from_payload(p: &NotificationSettingPayload) -> Option<Self> {
        match NotificationScope::from_wire(p.scope) {
            NotificationScope::Global => Some(Self::Global),
            NotificationScope::Server => {
                if p.server_id > 0 {
                    Some(Self::Server(ServerId::from_central(p.server_id as i32)))
                } else {
                    None
                }
            }
            NotificationScope::Channel => {
                if p.server_id > 0 && !p.target_id.is_empty() {
                    Some(Self::Channel(
                        ServerId::from_central(p.server_id as i32),
                        p.target_id.clone().into(),
                    ))
                } else {
                    None
                }
            }
            NotificationScope::Dm => p.target_id.parse::<Uid>().ok().filter(|&u| u > 0).map(Self::Dm),
        }
    }

    pub fn to_wire_parts(&self) -> (i32, i64, String) {
        match self {
            Self::Global => (NotificationScope::Global as i32, 0, String::new()),
            Self::Server(server) => (NotificationScope::Server as i32, server.central().unwrap_or(0) as i64, String::new()),
            Self::Channel(server, channel) => (
                NotificationScope::Channel as i32,
                server.central().unwrap_or(0) as i64,
                channel.to_string(),
            ),
            Self::Dm(peer) => (NotificationScope::Dm as i32, 0, peer.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct NotificationSetting {
    pub level: NotificationLevel,
    /// `0` = unmuted, `-1` = muted indefinitely, `>0` = unix seconds until expiry.
    pub muted_until: i64,
    pub suppress_everyone: bool,
    pub suppress_roles: bool,
}

impl NotificationSetting {
    pub fn is_default(&self) -> bool {
        self.level == NotificationLevel::Inherit
            && self.muted_until == 0
            && !self.suppress_everyone
            && !self.suppress_roles
    }

    pub fn is_muted_at(&self, now_secs: i64) -> bool {
        self.muted_until == -1 || (self.muted_until > 0 && self.muted_until > now_secs)
    }

    pub fn from_payload(p: &NotificationSettingPayload) -> Self {
        Self {
            level: NotificationLevel::from_wire(p.level),
            muted_until: p.muted_until,
            suppress_everyone: p.suppress_everyone,
            suppress_roles: p.suppress_roles,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationSettingsEvent {
    Loaded,
    Changed(NotificationKey),
}

impl EventEmitter<NotificationSettingsEvent> for NotificationSettingsStore {}

pub fn unix_now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

#[derive(Default)]
pub struct NotificationSettingsStore {
    entries: HashMap<NotificationKey, NotificationSetting>,
    loaded: bool,
    /// Single shared timer firing at the earliest finite `muted_until` across all entries.
    expiry_timer: Option<Task<()>>,
}

impl NotificationSettingsStore {
    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    pub fn raw(&self, key: &NotificationKey) -> NotificationSetting {
        self.entries.get(key).cloned().unwrap_or_default()
    }

    /// Resolves effective level for a server (Server -> Global -> All).
    pub fn effective_server_level(&self, server: ServerId) -> NotificationLevel {
        if let Some(s) = self.entries.get(&NotificationKey::Server(server))
            && s.level != NotificationLevel::Inherit
        {
            return s.level;
        }
        if let Some(g) = self.entries.get(&NotificationKey::Global)
            && g.level != NotificationLevel::Inherit
        {
            return g.level;
        }
        NotificationLevel::All
    }

    /// Resolves effective level for a channel/thread (Channel -> Server -> Global -> All).
    pub fn effective_channel_level(&self, server: ServerId, channel: &ChannelId) -> NotificationLevel {
        if let Some(c) = self.entries.get(&NotificationKey::Channel(server, channel.clone()))
            && c.level != NotificationLevel::Inherit
        {
            return c.level;
        }
        self.effective_server_level(server)
    }

    pub fn is_server_muted(&self, server: ServerId, now_secs: i64) -> bool {
        self.entries
            .get(&NotificationKey::Server(server))
            .is_some_and(|s| s.is_muted_at(now_secs))
    }

    pub fn is_channel_directly_muted(&self, server: ServerId, channel: &ChannelId, now_secs: i64) -> bool {
        self.entries
            .get(&NotificationKey::Channel(server, channel.clone()))
            .is_some_and(|s| s.is_muted_at(now_secs))
    }

    pub fn is_channel_muted(&self, server: ServerId, channel: &ChannelId, now_secs: i64) -> bool {
        self.is_server_muted(server, now_secs) || self.is_channel_directly_muted(server, channel, now_secs)
    }

    /// Muting a user = DM conversation mute only.
    pub fn is_dm_muted(&self, peer: Uid, now_secs: i64) -> bool {
        self.entries
            .get(&NotificationKey::Dm(peer))
            .is_some_and(|s| s.is_muted_at(now_secs))
    }

    pub fn suppress_everyone(&self, server: ServerId, channel: &ChannelId) -> bool {
        let ch = self
            .entries
            .get(&NotificationKey::Channel(server, channel.clone()))
            .is_some_and(|s| s.suppress_everyone);
        let sv = self
            .entries
            .get(&NotificationKey::Server(server))
            .is_some_and(|s| s.suppress_everyone);
        ch || sv
    }

    pub fn suppress_roles(&self, server: ServerId, channel: &ChannelId) -> bool {
        let ch = self
            .entries
            .get(&NotificationKey::Channel(server, channel.clone()))
            .is_some_and(|s| s.suppress_roles);
        let sv = self
            .entries
            .get(&NotificationKey::Server(server))
            .is_some_and(|s| s.suppress_roles);
        ch || sv
    }

    pub fn apply_snapshot(&mut self, payloads: &[NotificationSettingPayload], cx: &mut Context<Self>) {
        self.entries.clear();
        for p in payloads {
            if let Some(key) = NotificationKey::from_payload(p) {
                let setting = NotificationSetting::from_payload(p);
                if !setting.is_default() {
                    self.entries.insert(key, setting);
                }
            }
        }
        self.loaded = true;
        self.schedule_expiry(cx);
        cx.emit(NotificationSettingsEvent::Loaded);
        cx.notify();
    }

    pub fn apply_update(&mut self, key: NotificationKey, setting: NotificationSetting, cx: &mut Context<Self>) {
        let prev = self.entries.get(&key).cloned().unwrap_or_default();
        if prev == setting {
            return;
        }
        if setting.is_default() {
            self.entries.remove(&key);
        } else {
            self.entries.insert(key.clone(), setting);
        }
        self.schedule_expiry(cx);
        cx.emit(NotificationSettingsEvent::Changed(key));
        cx.notify();
    }

    pub fn apply_payload(&mut self, p: &NotificationSettingPayload, cx: &mut Context<Self>) {
        if let Some(key) = NotificationKey::from_payload(p) {
            self.apply_update(key, NotificationSetting::from_payload(p), cx);
        }
    }

    pub fn reset_for_logout(&mut self, cx: &mut Context<Self>) {
        self.entries.clear();
        self.loaded = false;
        self.expiry_timer = None;
        cx.emit(NotificationSettingsEvent::Loaded);
        cx.notify();
    }

    fn schedule_expiry(&mut self, cx: &mut Context<Self>) {
        let now = unix_now_secs();
        let next = self
            .entries
            .values()
            .filter(|s| s.muted_until > now)
            .map(|s| s.muted_until)
            .min();
        let Some(earliest) = next else {
            self.expiry_timer = None;
            return;
        };
        let wait_secs = (earliest - now).max(1) as u64;
        self.expiry_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(wait_secs)).await;
            let _ = this.update(cx, |this, cx| this.sweep_expired(cx));
        }));
    }

    fn sweep_expired(&mut self, cx: &mut Context<Self>) {
        let now = unix_now_secs();
        let mut expired = Vec::new();
        for (k, v) in &mut self.entries {
            if v.muted_until > 0 && v.muted_until <= now {
                v.muted_until = 0;
                expired.push(k.clone());
            }
        }
        self.entries.retain(|_, v| !v.is_default());
        for k in &expired {
            cx.emit(NotificationSettingsEvent::Changed(k.clone()));
        }
        if !expired.is_empty() {
            cx.notify();
        }
        self.schedule_expiry(cx);
    }
}

// ── Mention detection & notification decision engine ────────────────────────

/// Outcome of evaluating a message for local mention match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MentionMatch {
    /// Directly mentioned by `<@my_uid>` or replied to our message.
    pub direct_or_reply: bool,
    /// Mentioned via one of our roles `<@&role_id>`.
    pub role: bool,
    /// Mentioned via `@everyone` or `@here`.
    pub everyone: bool,
}

impl MentionMatch {
    pub fn any(self) -> bool {
        self.direct_or_reply || self.role || self.everyone
    }

    /// True when at least one unsuppressed mention applies to us.
    pub fn effective(self, suppress_everyone: bool, suppress_roles: bool) -> bool {
        self.direct_or_reply || (self.role && !suppress_roles) || (self.everyone && !suppress_everyone)
    }
}

/// Evaluates whether a message mentions the local user.
///
/// - Plaintext channels use server-validated `mentions_everyone`, `mentioned_uids`, and
///   `mentioned_role_ids` (plus `reply_to_sender_uid`).
/// - Encrypted channels stay strictly zero-metadata on the server, so mentions are
///   detected client-side from decrypted `content` (skipping code spans).
pub fn match_message_mentions(
    encrypted: bool,
    content: &str,
    my_uid: Uid,
    my_role_ids: &[i64],
    reply_to_sender_uid: Uid,
    server_mentions_everyone: bool,
    server_mentioned_uids: &[Uid],
    server_mentioned_role_ids: &[i64],
) -> MentionMatch {
    if my_uid <= 0 {
        return MentionMatch::default();
    }
    let reply_to_me = reply_to_sender_uid == my_uid;
    if !encrypted {
        return MentionMatch {
            direct_or_reply: reply_to_me || server_mentioned_uids.contains(&my_uid),
            role: server_mentioned_role_ids.iter().any(|r| my_role_ids.contains(r)),
            everyone: server_mentions_everyone,
        };
    }
    // Encrypted channel: parse decrypted content locally (skip fenced & inline code).
    let mut out = parse_client_mentions(content, my_uid, my_role_ids);
    if reply_to_me {
        out.direct_or_reply = true;
    }
    out
}

/// Parses `<@uid>`, `<@&role_id>`, `@everyone`, and `@here` out of decrypted text,
/// skipping fenced (```...```) and inline (`...`) code spans.
pub fn parse_client_mentions(content: &str, my_uid: Uid, my_role_ids: &[i64]) -> MentionMatch {
    let mut out = MentionMatch::default();
    let bytes = content.as_bytes();
    let n = bytes.len();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut i = 0;
    while i < n {
        // Fenced code ```...```
        if i + 2 < n && bytes[i] == b'`' && bytes[i + 1] == b'`' && bytes[i + 2] == b'`' {
            if let Some(pos) = content[i + 3..].find("```") {
                i += 3 + pos + 3;
                continue;
            }
            break;
        }
        // Inline code `...`
        if bytes[i] == b'`' {
            if let Some(pos) = content[i + 1..].find('`') {
                i += 1 + pos + 1;
                continue;
            }
            i += 1;
            continue;
        }
        // Canonical tokens: <@uid> or <@&role_id>
        if bytes[i] == b'<' && i + 2 < n && bytes[i + 1] == b'@' {
            let is_role = i + 3 < n && bytes[i + 2] == b'&';
            let start = i + if is_role { 3 } else { 2 };
            let mut j = start;
            while j < n && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start && j < n && bytes[j] == b'>' {
                if let Ok(id) = content[start..j].parse::<i64>() {
                    if is_role {
                        if my_role_ids.contains(&id) {
                            out.role = true;
                        }
                    } else if id == my_uid {
                        out.direct_or_reply = true;
                    }
                }
                i = j + 1;
                continue;
            }
        }
        // @everyone and @here (word-bounded)
        if bytes[i] == b'@' && (i == 0 || !is_word(bytes[i - 1])) {
            let rest = &content[i + 1..];
            let matches_kw = |kw: &str| {
                rest.len() >= kw.len()
                    && rest.is_char_boundary(kw.len())
                    && &rest[..kw.len()] == kw
                    && rest.as_bytes().get(kw.len()).is_none_or(|&b| !is_word(b))
            };
            if matches_kw("everyone") {
                out.everyone = true;
                i += 9;
                continue;
            }
            if matches_kw("here") {
                out.everyone = true;
                i += 5;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Inputs to the pure notification decision function.
#[derive(Debug, Clone, Copy)]
pub struct NotifyInput {
    pub is_dm: bool,
    pub from_self: bool,
    /// True when the target channel/DM is actively displayed AND the window is focused
    /// (and for DMs/channels, resting at the bottom).
    pub actively_reading: bool,
    pub window_focused: bool,
    pub dnd: bool,
    pub muted: bool,
    pub level: NotificationLevel,
    pub is_mention: bool,
    /// True when the non-mention message sound is still inside its cooldown window.
    pub sound_on_cooldown: bool,
    pub desktop_notifications_enabled: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NotificationDecision {
    pub play_sound: Option<Sound>,
    pub desktop_banner: bool,
    pub flash_window: bool,
}

/// Pure notification decision engine shared by community channels/threads and DMs.
pub fn evaluate_notification(input: NotifyInput) -> NotificationDecision {
    if input.from_self || input.actively_reading || input.dnd || input.muted {
        return NotificationDecision::default();
    }

    if input.is_dm {
        return NotificationDecision {
            play_sound: Some(Sound::Dm),
            desktop_banner: input.desktop_notifications_enabled && !input.window_focused,
            flash_window: !input.window_focused,
        };
    }

    let should_alert = match input.level {
        NotificationLevel::All | NotificationLevel::Inherit => true,
        NotificationLevel::Mentions => input.is_mention,
        NotificationLevel::Markers | NotificationLevel::Nothing => false,
    };

    if !should_alert {
        return NotificationDecision::default();
    }

    let play_sound = if input.is_mention {
        Some(Sound::Mention)
    } else if !input.sound_on_cooldown {
        Some(Sound::Message)
    } else {
        None
    };

    NotificationDecision {
        play_sound,
        desktop_banner: input.desktop_notifications_enabled && !input.window_focused,
        flash_window: !input.window_focused && input.is_mention,
    }
}

/// Convenience helper for converting `DisplayStatus` to `dnd: bool`.
pub fn is_dnd(status: DisplayStatus) -> bool {
    status == DisplayStatus::Dnd
}

/// Strips canonical `<@uid>` / `<@&role_id>` tokens into human-readable `@name` text
/// for OS desktop notification previews (never leaks raw numeric IDs).
pub fn format_notification_body(
    content: &str,
    encrypted: bool,
    hide_preview: bool,
    resolve_user: impl Fn(Uid) -> Option<SharedString>,
    resolve_role: impl Fn(i64) -> Option<SharedString>,
) -> SharedString {
    if hide_preview {
        return SharedString::new_static("New message");
    }
    if content.trim().is_empty() {
        return if encrypted {
            SharedString::new_static("Encrypted message")
        } else {
            SharedString::new_static("Sent an attachment")
        };
    }
    let bytes = content.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(content.len().min(200));
    let mut i = 0;
    while i < n && out.len() < 180 {
        if bytes[i] == b'<' && i + 2 < n && bytes[i + 1] == b'@' {
            let is_role = i + 3 < n && bytes[i + 2] == b'&';
            let start = i + if is_role { 3 } else { 2 };
            let mut j = start;
            while j < n && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start && j < n && bytes[j] == b'>' {
                if let Ok(id) = content[start..j].parse::<i64>() {
                    out.push('@');
                    if is_role {
                        match resolve_role(id) {
                            Some(name) => out.push_str(&name),
                            None => out.push_str("role"),
                        }
                    } else {
                        match resolve_user(id) {
                            Some(name) => out.push_str(&name),
                            None => out.push_str("user"),
                        }
                    }
                    i = j + 1;
                    continue;
                }
            }
        }
        let ch = content[i..].chars().next().unwrap();
        if ch == '\n' || ch == '\r' {
            out.push(' ');
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    if i < n {
        out.push('…');
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_input() -> NotifyInput {
        NotifyInput {
            is_dm: false,
            from_self: false,
            actively_reading: false,
            window_focused: false,
            dnd: false,
            muted: false,
            level: NotificationLevel::All,
            is_mention: false,
            sound_on_cooldown: false,
            desktop_notifications_enabled: true,
        }
    }

    #[test]
    fn muted_dm_produces_zero_notifications() {
        let mut inp = base_input();
        inp.is_dm = true;
        inp.muted = true;
        assert_eq!(evaluate_notification(inp), NotificationDecision::default());
    }

    #[test]
    fn unmuted_dm_unfocused_plays_sound_banner_and_flash() {
        let mut inp = base_input();
        inp.is_dm = true;
        assert_eq!(
            evaluate_notification(inp),
            NotificationDecision { play_sound: Some(Sound::Dm), desktop_banner: true, flash_window: true }
        );
    }

    #[test]
    fn level_mentions_only_alerts_on_mentions() {
        let mut inp = base_input();
        inp.level = NotificationLevel::Mentions;
        assert_eq!(evaluate_notification(inp), NotificationDecision::default());
        inp.is_mention = true;
        assert_eq!(
            evaluate_notification(inp),
            NotificationDecision { play_sound: Some(Sound::Mention), desktop_banner: true, flash_window: true }
        );
    }

    #[test]
    fn level_markers_and_nothing_are_silent() {
        for level in [NotificationLevel::Markers, NotificationLevel::Nothing] {
            let mut inp = base_input();
            inp.level = level;
            inp.is_mention = true;
            assert_eq!(evaluate_notification(inp), NotificationDecision::default());
        }
    }

    #[test]
    fn sound_cooldown_suppresses_regular_message_but_not_mention() {
        let mut inp = base_input();
        inp.sound_on_cooldown = true;
        let d = evaluate_notification(inp);
        assert_eq!(d.play_sound, None);
        assert!(d.desktop_banner);

        inp.is_mention = true;
        let dm = evaluate_notification(inp);
        assert_eq!(dm.play_sound, Some(Sound::Mention));
    }

    #[test]
    fn client_mention_parser_skips_code_and_matches_tokens() {
        let m = parse_client_mentions("hi `<@42>` ```@everyone``` <@&7>", 42, &[7, 9]);
        assert!(!m.direct_or_reply);
        assert!(!m.everyone);
        assert!(m.role);

        let m2 = parse_client_mentions("ping <@42> and @here!", 42, &[]);
        assert!(m2.direct_or_reply);
        assert!(m2.everyone);
        assert!(!m2.role);

        // Word boundary check: foo@everyone shouldn't trigger
        let m3 = parse_client_mentions("email foo@everyone.com", 42, &[]);
        assert!(!m3.any());
    }

    #[test]
    fn suppress_everyone_and_roles_logic() {
        let m = MentionMatch { direct_or_reply: false, role: true, everyone: true };
        assert!(m.effective(true, false));
        assert!(m.effective(false, true));
        assert!(!m.effective(true, true));
        let direct = MentionMatch { direct_or_reply: true, role: false, everyone: false };
        assert!(direct.effective(true, true));
    }

    #[test]
    fn format_body_resolves_mentions_and_respects_privacy() {
        assert_eq!(
            format_notification_body("secret", false, true, |_| None, |_| None).as_ref(),
            "New message"
        );
        let s = format_notification_body(
            "Hey <@10> and <@&5>!",
            false,
            false,
            |u| (u == 10).then(|| SharedString::new_static("Alice")),
            |r| (r == 5).then(|| SharedString::new_static("Mods")),
        );
        assert_eq!(s.as_ref(), "Hey @Alice and @Mods!");
    }
}
