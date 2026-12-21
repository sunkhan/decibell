//! Zero-idle reactive state, speaking hold-decay tracker, participant selector, and toast queue.
//!
//! No polling timers exist here: `OverlayRuntimeState` schedules at most one single-shot GPUI
//! timer for the earliest pending speaking-decay expiry and one for the earliest pending toast
//! expiry, dropping each task as soon as the queue empties.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use decibell_core::config::{NotificationOverlaySettings, OverlaySettings, VoiceOverlayDisplayMode};
use decibell_model::ids::Uid;
use decibell_model::live::voice::VoiceUserState;
use decibell_model::live::voice::session::Participant;
use decibell_model::live::{DesktopNotification, NotificationNavTarget};
use gpui::{App, Context, SharedString, Task};

/// Exit animation duration kept alive before a dismissed/expired toast is removed.
pub const TOAST_EXIT_DURATION: Duration = Duration::from_millis(180);

/// Inputs determining which overlay surfaces should exist right now.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfaceInputs {
    pub supported: bool,
    pub unlocked: bool,
    pub manually_hidden: bool,
    pub main_window_focused: bool,
    pub in_voice_or_call: bool,
    pub has_voice_content: bool,
    pub has_active_toasts: bool,
    pub incoming_call_active: bool,
    pub has_active_stream: bool,
    pub game_active: bool,
}

/// Which native overlay windows should be open.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SurfacePlan {
    pub show_edit_canvas: bool,
    pub show_voice_hud: bool,
    pub show_notifications: bool,
    pub show_quick_actions: bool,
    pub show_stream_hud: bool,
}

/// Pure lifecycle policy enforcing zero idle overlay windows.
pub fn compute_surface_plan(settings: &OverlaySettings, input: SurfaceInputs) -> SurfacePlan {
    if !input.supported || !settings.enabled || input.manually_hidden {
        return SurfacePlan::default();
    }
    if input.unlocked {
        return SurfacePlan {
            show_edit_canvas: true,
            show_voice_hud: false,
            show_notifications: false,
            show_quick_actions: false,
            show_stream_hud: false,
        };
    }
    if settings.only_over_games && !input.game_active {
        return SurfacePlan::default();
    }
    if settings.hide_when_focused && input.main_window_focused {
        return SurfacePlan::default();
    }

    let show_voice_hud =
        settings.voice.enabled && input.in_voice_or_call && input.has_voice_content;
    let show_notifications = settings.notifications.enabled
        && (input.has_active_toasts
            || (settings.notifications.show_incoming_calls && input.incoming_call_active));
    let show_quick_actions =
        settings.quick_actions.enabled && settings.quick_actions.pinned && input.in_voice_or_call;
    let show_stream_hud =
        settings.stream.enabled && settings.stream.pinned && input.in_voice_or_call && input.has_active_stream;

    SurfacePlan {
        show_edit_canvas: false,
        show_voice_hud,
        show_notifications,
        show_quick_actions,
        show_stream_hud,
    }
}

/// Whether the interactive edit canvas should stay pre-warmed (hidden) so Toggle-Interact and
/// Hold-to-Interact reveal it instantaneously without cold DirectX window/pipeline creation.
pub fn should_prewarm_edit_canvas(
    settings: &OverlaySettings,
    input: SurfaceInputs,
    has_interact_binding: bool,
) -> bool {
    has_interact_binding
        && input.supported
        && settings.enabled
        && !input.manually_hidden
        && (!settings.only_over_games || input.game_active)
        && !(settings.hide_when_focused && input.main_window_focused)
}

/// Whether `decibell-platform` should suppress native OS toast banners because the overlay
/// notification surface is handling them.
pub fn should_suppress_os_notifications(
    settings: &OverlaySettings,
    main_focused: bool,
    manually_hidden: bool,
    supported: bool,
    game_active: bool,
) -> bool {
    supported
        && settings.enabled
        && settings.notifications.enabled
        && settings.suppress_os_notifications
        && !manually_hidden
        && !main_focused
        && (!settings.only_over_games || game_active)
}

/// Tracks active speakers plus short hold-decay expiries so rows don't flicker between syllables.
#[derive(Debug, Default)]
pub struct SpeakingHoldTracker {
    active: HashSet<Uid>,
    hold_until: HashMap<Uid, Instant>,
}

impl SpeakingHoldTracker {
    /// Records a speaking transition and returns the earliest pending decay deadline, if any.
    pub fn set_speaking(
        &mut self,
        uid: Uid,
        speaking: bool,
        now: Instant,
        hold_ms: u32,
    ) -> Option<Instant> {
        if speaking {
            self.active.insert(uid);
            self.hold_until.remove(&uid);
        } else {
            self.active.remove(&uid);
            if hold_ms > 0 {
                self.hold_until
                    .insert(uid, now + Duration::from_millis(hold_ms as u64));
            } else {
                self.hold_until.remove(&uid);
            }
        }
        self.next_expiry()
    }

    /// Removes expired hold entries. Returns `(changed, next_expiry)`.
    pub fn prune_expired(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let before = self.hold_until.len();
        self.hold_until.retain(|_, deadline| *deadline > now);
        (self.hold_until.len() != before, self.next_expiry())
    }

    pub fn is_actively_speaking(&self, uid: Uid) -> bool {
        self.active.contains(&uid)
    }

    pub fn is_visible_as_speaker(&self, uid: Uid, now: Instant) -> bool {
        self.active.contains(&uid)
            || self.hold_until.get(&uid).is_some_and(|&deadline| deadline > now)
    }

    pub fn has_any_visible(&self, now: Instant) -> bool {
        !self.active.is_empty() || self.hold_until.values().any(|&deadline| deadline > now)
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty() && self.hold_until.is_empty()
    }

    pub fn next_expiry(&self) -> Option<Instant> {
        self.hold_until.values().copied().min()
    }

    pub fn reset(&mut self) {
        self.active.clear();
        self.hold_until.clear();
    }
}

/// Resolved participant snapshot rendered in the Voice HUD.
#[derive(Debug, Clone, PartialEq)]
pub struct OverlayParticipant {
    pub uid: Uid,
    pub name: SharedString,
    pub state: VoiceUserState,
    pub speaking: bool,
    pub held_visible: bool,
    pub streaming: bool,
    pub studio: bool,
}

/// Selects and orders Voice HUD rows according to display mode and cap.
/// Returns `(rows, overflow_count)`.
pub fn select_voice_participants(
    participants: &[Participant],
    my_uid: Uid,
    muted_speaking: bool,
    show_self_muted_cue: bool,
    display_mode: VoiceOverlayDisplayMode,
    max_users: usize,
    tracker: &SpeakingHoldTracker,
    now: Instant,
    resolve_name: impl Fn(Uid, &SharedString) -> SharedString,
    is_streaming: impl Fn(Uid) -> bool,
    is_studio: impl Fn(Uid) -> bool,
) -> (Vec<OverlayParticipant>, usize) {
    let cap = max_users.max(1);
    let mut rows: Vec<OverlayParticipant> = participants
        .iter()
        .filter_map(|p| {
            let speaking = tracker.is_actively_speaking(p.uid);
            let held_visible = tracker.is_visible_as_speaker(p.uid, now);
            let force_self = muted_speaking && show_self_muted_cue && p.uid == my_uid;
            if display_mode == VoiceOverlayDisplayMode::OnlySpeaking
                && !held_visible
                && !force_self
            {
                return None;
            }
            Some(OverlayParticipant {
                uid: p.uid,
                name: resolve_name(p.uid, &p.name),
                state: p.state,
                speaking,
                held_visible,
                streaming: is_streaming(p.uid),
                studio: is_studio(p.uid),
            })
        })
        .collect();

    if display_mode == VoiceOverlayDisplayMode::SpeakingFirst {
        rows.sort_by(|a, b| {
            b.speaking
                .cmp(&a.speaking)
                .then_with(|| b.held_visible.cmp(&a.held_visible))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
    }

    let overflow = rows.len().saturating_sub(cap);
    rows.truncate(cap);
    (rows, overflow)
}

/// One active notification toast inside the overlay notification surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayToast {
    pub id: u64,
    pub tag: SharedString,
    pub sender_uid: Uid,
    pub sender_name: SharedString,
    pub context_label: SharedString,
    pub body: SharedString,
    pub is_mention: bool,
    pub target: NotificationNavTarget,
    pub created_at: Instant,
    pub expires_at: Instant,
    pub dismissing: bool,
    remove_at: Option<Instant>,
}

/// Bounded, coalescing toast queue with exit-animation grace windows.
#[derive(Debug, Default)]
pub struct OverlayToastQueue {
    items: Vec<OverlayToast>,
    next_id: u64,
}

impl OverlayToastQueue {
    pub fn items(&self) -> &[OverlayToast] {
        &self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Pushes a notification respecting type filters, coalescing matching `tag` in place, and
    /// enforcing `settings.max_visible`. Returns whether the queue changed.
    pub fn push(
        &mut self,
        notif: DesktopNotification,
        settings: &NotificationOverlaySettings,
        now: Instant,
    ) -> bool {
        if !settings.enabled {
            return false;
        }
        let allowed = match notif.target {
            NotificationNavTarget::Dm { .. } => settings.show_dm_messages,
            NotificationNavTarget::Channel { .. } => {
                if notif.is_mention {
                    settings.show_mentions
                } else {
                    true
                }
            }
        };
        if !allowed {
            return false;
        }

        let duration = Duration::from_secs(settings.duration_secs.clamp(2, 15) as u64);
        let body: SharedString = if settings.hide_message_content {
            "New message".into()
        } else {
            notif.body
        };
        let sender_name = if notif.sender_name.is_empty() {
            notif.title
        } else {
            notif.sender_name
        };

        if let Some(existing) = self.items.iter_mut().find(|t| t.tag == notif.tag) {
            existing.sender_uid = notif.sender_uid;
            existing.sender_name = sender_name;
            existing.context_label = notif.context_label;
            existing.body = body;
            existing.is_mention = notif.is_mention;
            existing.target = notif.target;
            existing.created_at = now;
            existing.expires_at = now + duration;
            existing.dismissing = false;
            existing.remove_at = None;
            return true;
        }

        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.items.push(OverlayToast {
            id,
            tag: notif.tag,
            sender_uid: notif.sender_uid,
            sender_name,
            context_label: notif.context_label,
            body,
            is_mention: notif.is_mention,
            target: notif.target,
            created_at: now,
            expires_at: now + duration,
            dismissing: false,
            remove_at: None,
        });

        let cap = settings.max_visible.clamp(1, 5) as usize;
        while self.items.len() > cap {
            self.items.remove(0);
        }
        true
    }

    /// Starts exit animation for toast `id`.
    pub fn dismiss(&mut self, id: u64, now: Instant) -> bool {
        if let Some(toast) = self.items.iter_mut().find(|t| t.id == id && !t.dismissing) {
            toast.dismissing = true;
            toast.remove_at = Some(now + TOAST_EXIT_DURATION);
            return true;
        }
        false
    }

    /// Advances expiration & exit-removal state. Returns `(changed, next_deadline)`.
    pub fn advance(&mut self, now: Instant) -> (bool, Option<Instant>) {
        let mut changed = false;
        let before = self.items.len();
        self.items.retain(|t| match t.remove_at {
            Some(at) => at > now,
            None => true,
        });
        if self.items.len() != before {
            changed = true;
        }
        for toast in &mut self.items {
            if !toast.dismissing && toast.expires_at <= now {
                toast.dismissing = true;
                toast.remove_at = Some(now + TOAST_EXIT_DURATION);
                changed = true;
            }
        }
        (changed, self.next_deadline())
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.items
            .iter()
            .map(|t| t.remove_at.unwrap_or(t.expires_at))
            .min()
    }

    pub fn clear(&mut self) -> bool {
        let had = !self.items.is_empty();
        self.items.clear();
        had
    }
}

/// Shared runtime entity observed by overlay views and [`crate::OverlayManager`].
pub struct OverlayRuntimeState {
    pub unlocked: bool,
    pub manually_hidden: bool,
    pub main_window_focused: bool,
    pub game_active: bool,
    pub watched_stream_uid: Option<Uid>,
    pub speaking: SpeakingHoldTracker,
    pub toasts: OverlayToastQueue,
    speaking_timer: Option<Task<()>>,
    toast_timer: Option<Task<()>>,
}

impl Default for OverlayRuntimeState {
    fn default() -> Self {
        Self {
            unlocked: false,
            manually_hidden: false,
            main_window_focused: true,
            game_active: false,
            watched_stream_uid: None,
            speaking: SpeakingHoldTracker::default(),
            toasts: OverlayToastQueue::default(),
            speaking_timer: None,
            toast_timer: None,
        }
    }
}

impl OverlayRuntimeState {
    pub fn toggle_lock(&mut self, cx: &mut Context<Self>) {
        self.unlocked = !self.unlocked;
        if self.unlocked {
            self.manually_hidden = false;
        }
        cx.notify();
    }

    pub fn set_unlocked(&mut self, unlocked: bool, cx: &mut Context<Self>) {
        if self.unlocked != unlocked {
            self.unlocked = unlocked;
            if unlocked {
                self.manually_hidden = false;
            }
            cx.notify();
        }
    }

    pub fn toggle_visible(&mut self, cx: &mut Context<Self>) {
        self.manually_hidden = !self.manually_hidden;
        if self.manually_hidden {
            self.unlocked = false;
        }
        cx.notify();
    }

    pub fn set_main_focused(&mut self, focused: bool, cx: &mut Context<Self>) {
        if self.main_window_focused != focused {
            self.main_window_focused = focused;
            cx.notify();
        }
    }

    pub fn set_game_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.game_active != active {
            self.game_active = active;
            cx.notify();
        }
    }

    pub fn set_watched_stream(&mut self, uid: Option<Uid>, cx: &mut Context<Self>) {
        if self.watched_stream_uid != uid {
            self.watched_stream_uid = uid;
            cx.notify();
        }
    }

    pub fn on_speaking_changed(
        &mut self,
        uid: Uid,
        speaking: bool,
        hold_ms: u32,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        let next = self.speaking.set_speaking(uid, speaking, now, hold_ms);
        self.schedule_speaking_prune(next, now, cx);
        cx.notify();
    }

    pub fn reset_speaking(&mut self, cx: &mut Context<Self>) {
        self.speaking.reset();
        self.speaking_timer = None;
        cx.notify();
    }

    pub fn on_notification(
        &mut self,
        notif: DesktopNotification,
        settings: &NotificationOverlaySettings,
        cx: &mut Context<Self>,
    ) {
        let now = cx.background_executor().now();
        if self.toasts.push(notif, settings, now) {
            let next = self.toasts.next_deadline();
            self.schedule_toast_advance(next, now, cx);
            cx.notify();
        }
    }

    pub fn dismiss_toast(&mut self, id: u64, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        if self.toasts.dismiss(id, now) {
            let next = self.toasts.next_deadline();
            self.schedule_toast_advance(next, now, cx);
            cx.notify();
        }
    }

    fn schedule_speaking_prune(
        &mut self,
        deadline: Option<Instant>,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let Some(deadline) = deadline else {
            self.speaking_timer = None;
            return;
        };
        let wait = deadline.saturating_duration_since(now);
        self.speaking_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                let now = cx.background_executor().now();
                let (changed, next) = this.speaking.prune_expired(now);
                this.schedule_speaking_prune(next, now, cx);
                if changed {
                    cx.notify();
                }
            });
        }));
    }

    fn schedule_toast_advance(
        &mut self,
        deadline: Option<Instant>,
        now: Instant,
        cx: &mut Context<Self>,
    ) {
        let Some(deadline) = deadline else {
            self.toast_timer = None;
            return;
        };
        let wait = deadline.saturating_duration_since(now);
        self.toast_timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(wait).await;
            let _ = this.update(cx, |this, cx| {
                let now = cx.background_executor().now();
                let (changed, next) = this.toasts.advance(now);
                this.schedule_toast_advance(next, now, cx);
                if changed {
                    cx.notify();
                }
            });
        }));
    }

    pub fn now(cx: &App) -> Instant {
        cx.background_executor().now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use decibell_core::config::OverlaySettings;
    use decibell_model::ids::{ChannelId, ServerId};

    fn base_settings() -> OverlaySettings {
        let mut s = OverlaySettings::default();
        s.enabled = true;
        s
    }

    #[test]
    fn surface_plan_enforces_zero_idle_and_modes() {
        let mut s = OverlaySettings::default();
        let active = SurfaceInputs {
            supported: true,
            in_voice_or_call: true,
            has_voice_content: true,
            has_active_toasts: true,
            game_active: true,
            ..Default::default()
        };
        // Disabled -> nothing.
        assert_eq!(compute_surface_plan(&s, active), SurfacePlan::default());

        s.enabled = true;
        // Unsupported -> nothing.
        assert_eq!(
            compute_surface_plan(&s, SurfaceInputs { supported: false, ..active }),
            SurfacePlan::default()
        );
        // Desktop / non-game window with only_over_games (default true) -> no passive HUDs.
        let on_desktop = SurfaceInputs {
            game_active: false,
            ..active
        };
        assert_eq!(compute_surface_plan(&s, on_desktop), SurfacePlan::default());
        // Explicit unlock still works on the desktop.
        assert!(
            compute_surface_plan(
                &s,
                SurfaceInputs {
                    unlocked: true,
                    ..on_desktop
                }
            )
            .show_edit_canvas
        );
        // Turning off only_over_games allows passive HUDs on the desktop.
        let mut desktop_allowed = s.clone();
        desktop_allowed.only_over_games = false;
        assert!(compute_surface_plan(&desktop_allowed, on_desktop).show_voice_hud);
        // Focused with hide_when_focused -> nothing.
        assert_eq!(
            compute_surface_plan(
                &s,
                SurfaceInputs {
                    main_window_focused: true,
                    ..active
                }
            ),
            SurfacePlan::default()
        );
        // Manually hidden -> nothing.
        assert_eq!(
            compute_surface_plan(
                &s,
                SurfaceInputs {
                    manually_hidden: true,
                    ..active
                }
            ),
            SurfacePlan::default()
        );
        // Unfocused and active -> both compact surfaces (quick actions & stream off when unpinned).
        assert_eq!(
            compute_surface_plan(&s, active),
            SurfacePlan {
                show_edit_canvas: false,
                show_voice_hud: true,
                show_notifications: true,
                show_quick_actions: false,
                show_stream_hud: false,
            }
        );
        // Pinned quick actions opens while in voice/call.
        let mut pinned = s.clone();
        pinned.quick_actions.pinned = true;
        pinned.stream.pinned = true;
        assert!(compute_surface_plan(&pinned, active).show_quick_actions);
        // Pinned stream stays off when no active stream is selected.
        assert!(!compute_surface_plan(&pinned, active).show_stream_hud);
        // Pinned stream opens while in voice/call with an active stream.
        let with_stream = SurfaceInputs {
            has_active_stream: true,
            ..active
        };
        assert!(compute_surface_plan(&pinned, with_stream).show_stream_hud);
        // Pinned stream stays off when disabled or outside voice/call.
        let mut stream_disabled = pinned.clone();
        stream_disabled.stream.enabled = false;
        assert!(!compute_surface_plan(&stream_disabled, with_stream).show_stream_hud);
        assert!(
            !compute_surface_plan(
                &pinned,
                SurfaceInputs {
                    in_voice_or_call: false,
                    ..with_stream
                }
            )
            .show_stream_hud
        );
        // Unlocked -> edit canvas only.
        assert_eq!(
            compute_surface_plan(&pinned, SurfaceInputs { unlocked: true, ..with_stream }),
            SurfacePlan {
                show_edit_canvas: true,
                show_voice_hud: false,
                show_notifications: false,
                show_quick_actions: false,
                show_stream_hud: false,
            }
        );
        // Focused or manually hidden -> nothing even with pinned stream.
        assert_eq!(
            compute_surface_plan(
                &pinned,
                SurfaceInputs {
                    main_window_focused: true,
                    ..with_stream
                }
            ),
            SurfacePlan::default()
        );
        assert_eq!(
            compute_surface_plan(
                &pinned,
                SurfaceInputs {
                    manually_hidden: true,
                    ..with_stream
                }
            ),
            SurfacePlan::default()
        );
        // Idle -> nothing.
        assert_eq!(
            compute_surface_plan(
                &s,
                SurfaceInputs {
                    supported: true,
                    ..Default::default()
                }
            ),
            SurfacePlan::default()
        );
    }

    #[test]
    fn suppress_os_notifications_matches_active_overlay_state() {
        let s = base_settings();
        // With only_over_games = true (default), suppress only while a game is active.
        assert!(should_suppress_os_notifications(&s, false, false, true, true));
        assert!(!should_suppress_os_notifications(&s, false, false, true, false));
        assert!(!should_suppress_os_notifications(&s, true, false, true, true));
        assert!(!should_suppress_os_notifications(&s, false, true, true, true));
        assert!(!should_suppress_os_notifications(&s, false, false, false, true));

        let mut desktop_ok = s.clone();
        desktop_ok.only_over_games = false;
        assert!(should_suppress_os_notifications(&desktop_ok, false, false, true, false));

        let mut no_suppress = s;
        no_suppress.suppress_os_notifications = false;
        assert!(!should_suppress_os_notifications(&no_suppress, false, false, true, true));
    }

    #[test]
    fn speaking_hold_tracker_decays_and_prunes_cleanly() {
        let mut tracker = SpeakingHoldTracker::default();
        let t0 = Instant::now();
        assert_eq!(tracker.set_speaking(1, true, t0, 600), None);
        assert!(tracker.is_visible_as_speaker(1, t0));

        let deadline = tracker.set_speaking(1, false, t0, 600).unwrap();
        assert!(!tracker.is_actively_speaking(1));
        assert!(tracker.is_visible_as_speaker(1, t0 + Duration::from_millis(300)));
        assert!(!tracker.is_visible_as_speaker(1, deadline));

        let (changed, next) = tracker.prune_expired(t0 + Duration::from_millis(500));
        assert!(!changed);
        assert_eq!(next, Some(deadline));

        let (changed, next) = tracker.prune_expired(deadline);
        assert!(changed);
        assert_eq!(next, None);
        assert!(!tracker.has_any_visible(deadline));
    }

    #[test]
    fn select_voice_participants_handles_modes_self_cue_and_overflow() {
        let p = |uid, name: &str| Participant {
            uid,
            name: name.into(),
            state: VoiceUserState::default(),
        };
        let list = vec![p(1, "Me"), p(2, "Bravo"), p(3, "Alpha"), p(4, "Charlie")];
        let now = Instant::now();
        let mut tracker = SpeakingHoldTracker::default();
        tracker.set_speaking(3, true, now, 600);

        let (only, ov) = select_voice_participants(
            &list,
            1,
            true,
            true,
            VoiceOverlayDisplayMode::OnlySpeaking,
            8,
            &tracker,
            now,
            |_, n| n.clone(),
            |_| false,
            |_| false,
        );
        assert_eq!(only.iter().map(|r| r.uid).collect::<Vec<_>>(), vec![1, 3]);
        assert_eq!(ov, 0);

        let (first, ov) = select_voice_participants(
            &list,
            1,
            false,
            false,
            VoiceOverlayDisplayMode::SpeakingFirst,
            2,
            &tracker,
            now,
            |_, n| n.clone(),
            |_| false,
            |_| false,
        );
        assert_eq!(first.iter().map(|r| r.uid).collect::<Vec<_>>(), vec![3, 2]);
        assert_eq!(ov, 2);

        let (all, ov) = select_voice_participants(
            &list,
            1,
            false,
            false,
            VoiceOverlayDisplayMode::All,
            3,
            &tracker,
            now,
            |_, n| n.clone(),
            |_| false,
            |_| false,
        );
        assert_eq!(all.len(), 3);
        assert_eq!(ov, 1);
    }

    #[test]
    fn toast_queue_filters_coalesces_caps_and_exits() {
        let mut q = OverlayToastQueue::default();
        let mut settings = NotificationOverlaySettings::default();
        settings.duration_secs = 4;
        settings.max_visible = 2;
        let t0 = Instant::now();

        let dm = |tag: &str, body: &str| DesktopNotification {
            tag: tag.into(),
            title: "Alice".into(),
            body: body.into(),
            sender_uid: 10,
            sender_name: "Alice".into(),
            context_label: "Direct Message".into(),
            is_mention: false,
            target: NotificationNavTarget::Dm { peer: 10 },
        };
        let mention = |tag: &str| DesktopNotification {
            tag: tag.into(),
            title: "Bob".into(),
            body: "@me hi".into(),
            sender_uid: 11,
            sender_name: "Bob".into(),
            context_label: "#general".into(),
            is_mention: true,
            target: NotificationNavTarget::Channel {
                server: ServerId::from_central(1),
                channel: ChannelId::from("general"),
            },
        };

        assert!(q.push(dm("dm:10", "first"), &settings, t0));
        assert!(q.push(dm("dm:10", "second"), &settings, t0 + Duration::from_secs(1)));
        assert_eq!(q.items().len(), 1);
        assert_eq!(q.items()[0].body.as_ref(), "second");

        assert!(q.push(mention("ch:1:general"), &settings, t0 + Duration::from_secs(1)));
        assert!(q.push(dm("dm:12", "third"), &settings, t0 + Duration::from_secs(2)));
        assert_eq!(q.items().len(), 2, "capped at max_visible=2");
        assert_eq!(q.items()[0].tag.as_ref(), "ch:1:general");

        // Advance past mention expiry -> dismissing grace window.
        let (changed, next) = q.advance(t0 + Duration::from_secs(5));
        assert!(changed);
        assert!(q.items()[0].dismissing);
        assert!(next.is_some());

        // Advance past grace window -> removed.
        let (changed, _) = q.advance(t0 + Duration::from_secs(5) + TOAST_EXIT_DURATION);
        assert!(changed);
        assert_eq!(q.items().len(), 1);

        // Privacy mode masks body.
        settings.hide_message_content = true;
        assert!(q.push(dm("dm:20", "secret"), &settings, t0 + Duration::from_secs(6)));
        assert_eq!(q.items().last().unwrap().body.as_ref(), "New message");

        // Filtering disables mentions.
        settings.show_mentions = false;
        assert!(!q.push(mention("ch:1:random"), &settings, t0 + Duration::from_secs(6)));
    }

    #[test]
    fn prewarm_edit_canvas_requires_interact_binding_and_active_overlay() {
        let mut settings = OverlaySettings::default();
        settings.enabled = true;
        settings.hide_when_focused = true;
        let base = SurfaceInputs {
            supported: true,
            unlocked: false,
            manually_hidden: false,
            main_window_focused: false,
            game_active: true,
            ..Default::default()
        };

        assert!(should_prewarm_edit_canvas(&settings, base, true));
        assert!(!should_prewarm_edit_canvas(&settings, base, false));

        // On desktop with only_over_games = true, never pre-warm.
        let desktop = SurfaceInputs {
            game_active: false,
            ..base
        };
        assert!(!should_prewarm_edit_canvas(&settings, desktop, true));
        settings.only_over_games = false;
        assert!(should_prewarm_edit_canvas(&settings, desktop, true));
        settings.only_over_games = true;

        let mut focused = base;
        focused.main_window_focused = true;
        assert!(!should_prewarm_edit_canvas(&settings, focused, true));
        settings.hide_when_focused = false;
        assert!(should_prewarm_edit_canvas(&settings, focused, true));

        settings.hide_when_focused = true;
        let mut hidden = base;
        hidden.manually_hidden = true;
        assert!(!should_prewarm_edit_canvas(&settings, hidden, true));

        let mut unsupported = base;
        unsupported.supported = false;
        assert!(!should_prewarm_edit_canvas(&settings, unsupported, true));

        settings.enabled = false;
        assert!(!should_prewarm_edit_canvas(&settings, base, true));
    }
}
