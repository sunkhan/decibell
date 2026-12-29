//! The live / people half of the state model ("M3", docs/model.md): voice, streams, DM
//! calls, presence and statuses, friends, E2EE, hotkeys, devices, transfers, and the
//! sound / attention cues they raise. One grouping struct on `Model` ([`LiveStores`],
//! `model.live`), the entities inside it split by how often they change and who shows
//! them (each module's doc has its table).
//!
//! The router code for these events is in `events/{voice,calls,presence,friends,e2ee,
//! misc}.rs` (called from `events/todo.rs`' `m3` functions), the actions in
//! `actions/{voice,calls,presence,friends,e2ee,devices}.rs`.

pub mod calls;
pub mod devices;
pub mod e2ee;
pub mod friends;
pub mod hotkeys;
pub mod presence;
#[cfg(test)]
mod tests;
pub mod transfers;
pub mod voice;

use std::rc::Rc;
use std::time::Duration;

use gpui::{App, AppContext as _, Context, Entity, EventEmitter, SharedString, Task};

use crate::Model;
use crate::stores::navigation::ActiveView;
use crate::stores::overlays::MembershipRevocationNotice;

/// Logical grouping for Settings → Sounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SoundCategory {
    Notifications,
    Voice,
    Toggles,
    Streams,
    Calls,
}

impl SoundCategory {
    pub const ALL: [SoundCategory; 5] = [
        SoundCategory::Notifications,
        SoundCategory::Voice,
        SoundCategory::Toggles,
        SoundCategory::Streams,
        SoundCategory::Calls,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            SoundCategory::Notifications => "Chat Notifications",
            SoundCategory::Voice => "Voice Channel",
            SoundCategory::Toggles => "Microphone & Audio",
            SoundCategory::Streams => "Streams",
            SoundCategory::Calls => "Calls",
        }
    }
}

/// A UI / notification sound; the built-in files live in `gpui-client/assets/sounds/<id>.wav`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sound {
    Message,
    Mention,
    Dm,
    Connect,
    Disconnect,
    UserJoin,
    UserLeave,
    VoiceMoved,
    Mute,
    Unmute,
    Deafen,
    Undeafen,
    PttActivate,
    PttDeactivate,
    WhisperActivate,
    WhisperDeactivate,
    FrequencySwitch,
    StreamStart,
    StreamStop,
    CallRing,
    CallEnd,
}

impl Sound {
    pub const COUNT: usize = 21;

    pub const ALL: [Sound; Self::COUNT] = [
        Sound::Message,
        Sound::Mention,
        Sound::Dm,
        Sound::Connect,
        Sound::Disconnect,
        Sound::UserJoin,
        Sound::UserLeave,
        Sound::VoiceMoved,
        Sound::Mute,
        Sound::Unmute,
        Sound::Deafen,
        Sound::Undeafen,
        Sound::PttActivate,
        Sound::PttDeactivate,
        Sound::WhisperActivate,
        Sound::WhisperDeactivate,
        Sound::FrequencySwitch,
        Sound::StreamStart,
        Sound::StreamStop,
        Sound::CallRing,
        Sound::CallEnd,
    ];

    /// Stable snake_case identifier used in `config.json` (`disabled_sounds`, `custom_sounds`).
    pub const fn id(self) -> &'static str {
        match self {
            Sound::Message => "message",
            Sound::Mention => "mention",
            Sound::Dm => "dm",
            Sound::Connect => "connect",
            Sound::Disconnect => "disconnect",
            Sound::UserJoin => "user_join",
            Sound::UserLeave => "user_leave",
            Sound::VoiceMoved => "voice_moved",
            Sound::Mute => "mute",
            Sound::Unmute => "unmute",
            Sound::Deafen => "deafen",
            Sound::Undeafen => "undeafen",
            Sound::PttActivate => "ptt_activate",
            Sound::PttDeactivate => "ptt_deactivate",
            Sound::WhisperActivate => "whisper_activate",
            Sound::WhisperDeactivate => "whisper_deactivate",
            Sound::FrequencySwitch => "frequency_switch",
            Sound::StreamStart => "stream_start",
            Sound::StreamStop => "stream_stop",
            Sound::CallRing => "call_ring",
            Sound::CallEnd => "call_end",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Sound::Message => "Message",
            Sound::Mention => "Mention / Reply",
            Sound::Dm => "Direct Message",
            Sound::Connect => "Voice Connect",
            Sound::Disconnect => "Voice Disconnect",
            Sound::UserJoin => "User Joined",
            Sound::UserLeave => "User Left",
            Sound::VoiceMoved => "Moved to Channel",
            Sound::Mute => "Mute",
            Sound::Unmute => "Unmute",
            Sound::Deafen => "Deafen",
            Sound::Undeafen => "Undeafen",
            Sound::PttActivate => "Push-to-Talk Press",
            Sound::PttDeactivate => "Push-to-Talk Release",
            Sound::WhisperActivate => "Push-to-Whisper Press",
            Sound::WhisperDeactivate => "Push-to-Whisper Release",
            Sound::FrequencySwitch => "Frequency Switch",
            Sound::StreamStart => "Stream Start",
            Sound::StreamStop => "Stream Stop",
            Sound::CallRing => "Call Ring",
            Sound::CallEnd => "Call End",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Sound::Message => "New message in a community channel",
            Sound::Mention => "Someone @mentions you or replies to your message",
            Sound::Dm => "Incoming direct message",
            Sound::Connect => "You joined a voice channel or connected a call",
            Sound::Disconnect => "You left a voice channel",
            Sound::UserJoin => "Someone joined your voice channel",
            Sound::UserLeave => "Someone left your voice channel",
            Sound::VoiceMoved => "Another user moved you to a different voice channel",
            Sound::Mute => "Microphone muted",
            Sound::Unmute => "Microphone unmuted",
            Sound::Deafen => "Audio deafened",
            Sound::Undeafen => "Audio undeafened",
            Sound::PttActivate => "Push-to-talk or push-to-mute key pressed",
            Sound::PttDeactivate => "Push-to-talk or push-to-mute key released",
            Sound::WhisperActivate => "Push-to-whisper key pressed",
            Sound::WhisperDeactivate => "Push-to-whisper key released",
            Sound::FrequencySwitch => "Switched voice channel frequency",
            Sound::StreamStart => "Started screen sharing",
            Sound::StreamStop => "Stopped screen sharing",
            Sound::CallRing => "Incoming or outgoing call ringtone",
            Sound::CallEnd => "Call ended or declined",
        }
    }

    pub const fn category(self) -> SoundCategory {
        match self {
            Sound::Message | Sound::Mention | Sound::Dm => SoundCategory::Notifications,
            Sound::Connect | Sound::Disconnect | Sound::UserJoin | Sound::UserLeave | Sound::VoiceMoved => {
                SoundCategory::Voice
            }
            Sound::Mute
            | Sound::Unmute
            | Sound::Deafen
            | Sound::Undeafen
            | Sound::PttActivate
            | Sound::PttDeactivate
            | Sound::WhisperActivate
            | Sound::WhisperDeactivate
            | Sound::FrequencySwitch => {
                SoundCategory::Toggles
            }
            Sound::StreamStart | Sound::StreamStop => SoundCategory::Streams,
            Sound::CallRing | Sound::CallEnd => SoundCategory::Calls,
        }
    }

    pub fn asset(self) -> &'static str {
        match self {
            Sound::Message => "sounds/message.wav",
            Sound::Mention => "sounds/mention.wav",
            Sound::Dm => "sounds/dm.wav",
            Sound::Connect => "sounds/connect.wav",
            Sound::Disconnect => "sounds/disconnect.wav",
            Sound::UserJoin => "sounds/user_join.wav",
            Sound::UserLeave => "sounds/user_leave.wav",
            Sound::VoiceMoved => "sounds/voice_moved.wav",
            Sound::Mute => "sounds/mute.wav",
            Sound::Unmute => "sounds/unmute.wav",
            Sound::Deafen => "sounds/deafen.wav",
            Sound::Undeafen => "sounds/undeafen.wav",
            Sound::PttActivate => "sounds/ptt_activate.wav",
            Sound::PttDeactivate => "sounds/ptt_deactivate.wav",
            Sound::WhisperActivate => "sounds/whisper_activate.wav",
            Sound::WhisperDeactivate => "sounds/whisper_deactivate.wav",
            Sound::FrequencySwitch => "sounds/frequency_switch.wav",
            Sound::StreamStart => "sounds/stream_start.wav",
            Sound::StreamStop => "sounds/stream_stop.wav",
            Sound::CallRing => "sounds/call_ring.wav",
            Sound::CallEnd => "sounds/call_end.wav",
        }
    }
}

/// What the app's audio layer and window do in answer to the model. The model plays
/// nothing itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cue {
    /// Play once (concurrent plays mix), honouring the sound's enabled toggle.
    Play(Sound),
    /// Play once from Settings → Sounds preview (plays even when that sound is toggled off).
    Preview(Sound),
    /// Loop the ringtone / ringback until [`Cue::StopRing`] (`loopSound("call_ring")`).
    StartRing,
    StopRing,
    /// Ask for attention without stealing focus (taskbar flash / dock bounce): an incoming
    /// call, unless Do Not Disturb.
    Flash,
}

/// Emits [`Cue`]s; never notifies (nothing draws it).
#[derive(Default)]
pub struct Cues {
    ringing: bool,
}

impl EventEmitter<Cue> for Cues {}

impl Cues {
    pub fn play(&mut self, sound: Sound, cx: &mut Context<Self>) {
        cx.emit(Cue::Play(sound));
    }

    pub fn preview(&mut self, sound: Sound, cx: &mut Context<Self>) {
        cx.emit(Cue::Preview(sound));
    }

    pub fn start_ring(&mut self, cx: &mut Context<Self>) {
        // `startRing` stops the old loop first.
        if self.ringing {
            cx.emit(Cue::StopRing);
        }
        self.ringing = true;
        cx.emit(Cue::StartRing);
    }

    pub fn stop_ring(&mut self, cx: &mut Context<Self>) {
        if self.ringing {
            self.ringing = false;
            cx.emit(Cue::StopRing);
        }
    }

    pub fn flash(&mut self, cx: &mut Context<Self>) {
        cx.emit(Cue::Flash);
    }

    pub fn ringing(&self) -> bool {
        self.ringing
    }
}

/// Destination opened when the user clicks an OS desktop notification banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationNavTarget {
    Channel { server: crate::ids::ServerId, channel: crate::ids::ChannelId },
    Dm { peer: crate::ids::Uid },
}

/// Payload emitted to `decibell-platform` and `decibell-overlay` to display a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotification {
    /// Stable coalescing tag (per channel or DM peer) so bursts replace instead of stacking.
    pub tag: SharedString,
    pub title: SharedString,
    pub body: SharedString,
    pub sender_uid: crate::ids::Uid,
    pub sender_name: SharedString,
    pub context_label: SharedString,
    pub is_mention: bool,
    pub target: NotificationNavTarget,
}

/// Emits [`DesktopNotification`]s for `decibell-platform` and `decibell-overlay`.
#[derive(Default)]
pub struct DesktopNotifications;

impl EventEmitter<DesktopNotification> for DesktopNotifications {}

impl DesktopNotifications {
    pub fn show(&mut self, notification: DesktopNotification, cx: &mut Context<Self>) {
        cx.emit(notification);
    }
}

/// Commands dispatched from global hotkeys or Settings UI to the native overlay manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayCommand {
    ToggleLock,
    ToggleVisible,
    SetUnlocked(bool),
}

/// Event bus for [`OverlayCommand`]s (never notifies; consumed by `decibell-overlay`).
#[derive(Default)]
pub struct OverlayCommands {
    suppressing_os_notifications: bool,
}

impl EventEmitter<OverlayCommand> for OverlayCommands {}

impl OverlayCommands {
    pub fn send(&mut self, command: OverlayCommand, cx: &mut Context<Self>) {
        cx.emit(command);
    }

    /// Updated silently by `OverlayManager` so `decibell-platform` suppresses duplicate OS
    /// banners while overlay notifications are active.
    pub fn set_suppressing_os_notifications(&mut self, suppressing: bool) {
        self.suppressing_os_notifications = suppressing;
    }

    pub fn is_suppressing_os_notifications(&self) -> bool {
        self.suppressing_os_notifications
    }
}

/// How long the "you were kicked / banned" notice stays (`MembershipRevokedToast`).
pub const REVOCATION_NOTICE_LIFETIME: Duration = Duration::from_millis(8000);

/// Small timers that belong to notices other stores hold: the membership revocation
/// notice's 8 s (the renderer's toast component cleared it).
#[derive(Default)]
pub struct Notices {
    revocation: Option<MembershipRevocationNotice>,
    revocation_timer: Option<Task<()>>,
}

impl Notices {
    fn follow_revocation(&mut self, notice: Option<MembershipRevocationNotice>, model: &Model, cx: &mut Context<Self>) {
        if self.revocation == notice {
            return;
        }
        self.revocation = notice.clone();
        self.revocation_timer = notice.map(|notice| {
            let overlays = model.overlays.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(REVOCATION_NOTICE_LIFETIME).await;
                let _ = this.update(cx, |this, _| this.revocation_timer = None);
                overlays.update(cx, |o, cx| {
                    if o.membership_revocation.as_ref() == Some(&notice) {
                        o.set_membership_revocation(None, cx);
                    }
                });
            })
        });
    }
}

/// The headline of the revocation notice.
pub fn revocation_headline(action: &str, server_name: &str) -> String {
    match action {
        "ban" => format!("You have been banned from {server_name}"),
        "kick" => format!("You have been kicked from {server_name}"),
        _ => format!("You have been removed from {server_name}"),
    }
}

/// The OS window title (`hooks/useWindowTitle.ts`): "<community> — Decibell" in a
/// community or voice view, "<their current name> — Decibell" in a DM with an open
/// thread (the open conversation of `dm.list`, its row's name as the fallback), else
/// "Decibell". The app recomputes it when `nav`, `servers`, `dm.list` or the users store's
/// `NamesChanged` fire, and sets it only when it differs.
pub fn window_title(model: &Model, cx: &App) -> SharedString {
    let nav = model.nav.read(cx);
    match nav.active_view {
        ActiveView::Dm => {
            let list = model.dm.list.read(cx);
            if let Some(peer) = list.active_peer {
                let fallback = list.get(peer).map(|c| c.username.clone()).unwrap_or_default();
                let name = model.name_of(peer, &fallback, cx);
                if !name.is_empty() {
                    return format!("{name} — Decibell").into();
                }
            }
        }
        ActiveView::Server | ActiveView::Voice => {
            if let Some(server) = nav.active_server.and_then(|id| model.servers.read(cx).get(id)) {
                return format!("{} — Decibell", server.name).into();
            }
        }
        _ => {}
    }
    SharedString::new_static("Decibell")
}

/// Every M3 entity (handles; cheap to clone).
#[derive(Clone)]
pub struct LiveStores {
    pub voice: voice::Voice,
    pub calls: Entity<calls::Calls>,
    pub presence: presence::PresenceStores,
    pub friends: Entity<friends::Friends>,
    pub e2ee: Entity<e2ee::E2ee>,
    pub hotkeys: Entity<hotkeys::Hotkeys>,
    pub devices: Entity<devices::Devices>,
    pub transfers: Entity<transfers::Transfers>,
    pub cues: Entity<Cues>,
    pub desktop_notifications: Entity<DesktopNotifications>,
    pub overlay_commands: Entity<OverlayCommands>,
    pub notices: Entity<Notices>,
}

impl LiveStores {
    /// The entities, each wired to the core through `crate::actions` (tests build the
    /// stores alone with fakes instead).
    pub fn new(cx: &mut App) -> LiveStores {
        LiveStores {
            voice: voice::Voice::new(cx),
            calls: cx.new(|_| calls::Calls::new(Rc::new(crate::actions::calls::CoreCalls))),
            presence: presence::PresenceStores::new(cx),
            friends: cx.new(|_| friends::Friends::new(Rc::new(crate::actions::friends::send_list_request))),
            e2ee: cx.new(|_| e2ee::E2ee::default()),
            hotkeys: cx.new(|_| hotkeys::Hotkeys::new(crate::actions::hotkeys::backend())),
            devices: cx.new(|_| devices::Devices::default()),
            transfers: cx.new(|_| transfers::Transfers::default()),
            cues: cx.new(|_| Cues::default()),
            desktop_notifications: cx.new(|_| DesktopNotifications),
            overlay_commands: cx.new(|_| OverlayCommands::default()),
            notices: cx.new(|_| Notices::default()),
        }
    }
}

/// What follows other stores (installed once by `Model::init`, after every store exists):
/// the hotkeys and auto-away follow `Settings`, auto-away follows our speaking flag and
/// central's support for statuses, the watch set follows who is signed in, the
/// revocation notice gets its lifetime.
pub fn install(model: &Model, cx: &mut App) {
    let live = model.live.clone();
    let mut subs = Vec::new();

    let sync_settings = {
        let model = model.clone();
        move |cx: &mut App| {
            let settings = model.settings.read(cx).get().clone();
            model.live.hotkeys.update(cx, |h, cx| h.sync(&settings, cx));
            let supported = model.live.presence.own.read(cx).supported;
            let minutes = settings.away_after_minutes;
            model.live.presence.auto_away.update(cx, |a, cx| a.configure(minutes, supported, cx));
            crate::actions::presence::sync_activity_config(&settings, cx);
        }
    };
    subs.push(cx.observe(&model.settings, {
        let sync = sync_settings.clone();
        move |_, cx| sync(cx)
    }));
    subs.push(cx.observe(&live.presence.own, {
        let sync = sync_settings.clone();
        move |_, cx| sync(cx)
    }));
    subs.push(cx.subscribe(&live.voice.speaking, {
        let model = model.clone();
        move |_, e: &voice::speaking::SpeakingChanged, cx| {
            if model.auth.read(cx).is_me(e.uid) {
                let now = cx.background_executor().now();
                model.live.presence.auto_away.update(cx, |a, cx| a.set_speaking(e.speaking, now, cx));
            }
        }
    }));
    subs.push(cx.observe(&model.auth, {
        let model = model.clone();
        move |auth, cx| {
            let me = auth.read(cx).uid;
            model.live.presence.interest.update(cx, |i, cx| i.set_me(me, cx));
        }
    }));
    // Central's connection dropped: the statuses we had are stale; lists fall back to the
    // communities' own flags until central answers again (`usePresenceEvents`).
    subs.push(cx.observe(&model.connections, {
        let model = model.clone();
        move |connections, cx| {
            if connections.read(cx).central == crate::stores::connections::CentralStatus::Reconnecting {
                model.live.presence.statuses.update(cx, |s, cx| s.mark_disconnected(cx));
                model.live.presence.messages.update(cx, |m, cx| m.clear(cx));
                model.live.presence.activities.update(cx, |a, cx| a.clear(cx));
            }
        }
    }));
    subs.push(cx.observe(&model.overlays, {
        let model = model.clone();
        move |overlays, cx| {
            let notice = overlays.read(cx).membership_revocation.clone();
            let m = model.clone();
            model.live.notices.update(cx, |n, cx| n.follow_revocation(notice, &m, cx));
        }
    }));
    // The subscriptions live as long as the model (the app's lifetime).
    for sub in subs {
        sub.detach();
    }
}
