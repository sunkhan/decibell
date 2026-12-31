//! Screen streams (`voiceStore`'s streaming half): who is live where across every
//! connected community, the posters, what we watch and show large, the streams on screen
//! (frame sinks), and our own stream.
//!
//! | Entity | Holds | Changes | Observed by |
//! |---|---|---|---|
//! | [`StreamPresence`] | every live stream by owner (`streamsByUser`), a DM call's streams | stream start / stop / codec / viewer count anywhere | the sidebar's LIVE badges (keyed event), the stage, the profile popup |
//! | [`Thumbnails`] | the posters, as encoded JPEG behind a GPUI `Image` handle + a version | every ~15 s per stream while the voice view wants them | stream tiles (keyed event) |
//! | [`Watching`] | watched streams, the focused one, the mini player's, fullscreen | user actions | the stage, the mini player, the app's window (fullscreen) |
//! | [`StreamViews`] | how many views show each stream (frame sinks) | a player mounting / unmounting | nobody: never notifies |
//! | [`OwnStream`] | our stream: idle / starting / live, the Go Live error, session options | Go Live, stop, failures | the user panel, the Go Live dialog |
//!
//! Stream thumbnails stay plaintext by decision (CLAUDE.md "voice channels are
//! MLS-encrypted").

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use decibell_core::events::StreamInfoPayload;
use gpui::{Context, EventEmitter, SharedString};

use super::codecs::VideoCodec;
use super::rosters::VoiceKey;
use crate::ids::{ChannelId, ServerId, Uid};

/// One live stream (`StreamInfo`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamInfo {
    pub stream_id: SharedString,
    pub owner_uid: Uid,
    /// The payload's name (fallback; views draw the users store's).
    pub owner_name: SharedString,
    pub has_audio: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub current_codec: VideoCodec,
    /// Unknown = not enforced.
    pub enforced_codec: VideoCodec,
    pub watcher_count: u32,
    pub takeover_enabled: bool,
    pub takeover_friends_only: bool,
    pub annotations_enabled: bool,
    pub annotations_friends_only: bool,
    pub clippable: bool,
    /// Non-empty when streaming a specific window/game directly; empty for full-screen shares.
    pub source_app: SharedString,
}

impl From<&StreamInfoPayload> for StreamInfo {
    fn from(s: &StreamInfoPayload) -> Self {
        StreamInfo {
            stream_id: s.stream_id.clone().into(),
            owner_uid: s.owner_uid,
            owner_name: s.owner_username.clone().into(),
            has_audio: s.has_audio,
            width: s.resolution_width,
            height: s.resolution_height,
            fps: s.fps,
            current_codec: VideoCodec::from_wire(s.current_codec),
            enforced_codec: VideoCodec::from_wire(s.enforced_codec),
            watcher_count: s.watcher_count,
            takeover_enabled: s.takeover_enabled,
            takeover_friends_only: s.takeover_friends_only,
            annotations_enabled: s.annotations_enabled,
            annotations_friends_only: s.annotations_friends_only,
            clippable: s.clippable,
            source_app: SharedString::from(s.source_app.clone()),
        }
    }
}

/// Where a user's stream is live (`StreamLocation`).
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StreamLocation {
    pub server: ServerId,
    pub channel: ChannelId,
    pub info: StreamInfo,
}

/// The streams of a channel changed (or of the DM call: `key` none).
#[derive(Debug, Clone, PartialEq)]
pub struct StreamsChanged {
    pub key: Option<VoiceKey>,
    pub uids: Vec<Uid>,
}

#[derive(Default)]
pub struct StreamPresence {
    by_user: HashMap<Uid, StreamLocation>,
    /// Earliest monotonic instant each currently live stream was observed with its current
    /// `stream_id` and `clippable` window (survives focusing/unfocusing a stream so Live Rewind
    /// knows the true buffered depth immediately when a viewer starts watching).
    seen_since: HashMap<Uid, Instant>,
    /// Each channel's streams in the server's order (`activeStreams` keeps the list as it came).
    order: HashMap<VoiceKey, Vec<Uid>>,
    /// A DM call's streams (announced over central: STREAM_START / STREAM_STOP).
    call: Vec<StreamInfo>,
}

impl EventEmitter<StreamsChanged> for StreamPresence {}

impl StreamPresence {
    /// Is `uid` live anywhere, and where (the profile popup's O(1) lookup).
    pub fn of_user(&self, uid: Uid) -> Option<&StreamLocation> {
        self.by_user.get(&uid)
    }

    /// Earliest monotonic instant `uid`'s current stream (and clippable DVR window) was observed.
    pub fn seen_since(&self, uid: Uid) -> Option<Instant> {
        self.seen_since.get(&uid).copied()
    }

    /// Whether `uid` is currently streaming in any voice channel or DM call.
    pub fn is_live(&self, uid: Uid) -> bool {
        self.by_user.contains_key(&uid) || self.is_live_in_call(uid)
    }

    /// Whether `uid` is currently streaming in the active DM call.
    pub fn is_live_in_call(&self, uid: Uid) -> bool {
        self.call.iter().any(|s| s.owner_uid == uid)
    }

    /// The streams live in one channel.
    pub fn in_channel<'a>(&'a self, key: &'a VoiceKey) -> impl Iterator<Item = &'a StreamInfo> + 'a {
        self.by_user.values().filter(move |l| l.server == key.0 && l.channel == key.1).map(|l| &l.info)
    }

    /// The session's streams (`activeStreams`): the connected channel's, or the call's.
    pub fn session(&self, connected: Option<&VoiceKey>, in_call: bool) -> Vec<StreamInfo> {
        if in_call {
            return self.call.clone();
        }
        let Some(key) = connected else { return Vec::new() };
        let mut list: Vec<StreamInfo> = self.in_channel(key).cloned().collect();
        // The server's order (`activeStreams`), the stream id where it is unknown.
        let order = self.order.get(key);
        let rank = |s: &StreamInfo| order.and_then(|o| o.iter().position(|u| *u == s.owner_uid)).unwrap_or(usize::MAX);
        list.sort_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.stream_id.cmp(&b.stream_id)));
        list
    }

    pub fn all(&self) -> impl Iterator<Item = (&Uid, &StreamLocation)> {
        self.by_user.iter()
    }

    /// A `stream_presence_updated`: the channel's full stream list. Owners no longer
    /// listed there go; the listed ones are (re)placed. Returns the owners listed.
    pub fn apply(&mut self, key: VoiceKey, streams: Vec<StreamInfo>, cx: &mut Context<Self>) -> HashSet<Uid> {
        let owners: HashSet<Uid> = streams.iter().map(|s| s.owner_uid).collect();
        let order: Vec<Uid> = streams.iter().map(|s| s.owner_uid).collect();
        let now = Instant::now();
        let mut changed = self.order.get(&key) != Some(&order);
        let mut changed_uids: Vec<Uid> = Vec::new();
        self.order.insert(key.clone(), order);
        self.by_user.retain(|uid, l| {
            let remove = l.server == key.0 && l.channel == key.1 && !owners.contains(uid);
            if remove {
                self.seen_since.remove(uid);
                changed_uids.push(*uid);
                changed = true;
            }
            !remove
        });
        for info in streams {
            let uid = info.owner_uid;
            let location = StreamLocation { server: key.0, channel: key.1.clone(), info };
            let reset_seen = match self.by_user.get(&uid) {
                None => true,
                Some(prev) => {
                    prev.server != location.server
                        || prev.channel != location.channel
                        || prev.info.stream_id != location.info.stream_id
                        || (!prev.info.clippable && location.info.clippable)
                }
            };
            if reset_seen {
                self.seen_since.insert(uid, now);
            } else {
                self.seen_since.entry(uid).or_insert(now);
            }
            if self.by_user.get(&uid) != Some(&location) {
                changed_uids.push(uid);
                self.by_user.insert(uid, location);
                changed = true;
            }
        }
        if changed {
            changed_uids.sort_unstable();
            changed_uids.dedup();
            cx.emit(StreamsChanged { key: Some(key), uids: changed_uids });
            cx.notify();
        }
        owners
    }

    /// A DM call's stream started (ours or the peer's).
    pub fn call_started(&mut self, info: StreamInfo, cx: &mut Context<Self>) {
        let owner = info.owner_uid;
        self.call.retain(|s| s.owner_uid != owner);
        self.call.push(info);
        cx.emit(StreamsChanged { key: None, uids: vec![owner] });
        cx.notify();
    }

    /// A DM call's stream stopped. Returns whether it was listed.
    pub fn call_stopped(&mut self, owner: Uid, cx: &mut Context<Self>) -> bool {
        let before = self.call.len();
        self.call.retain(|s| s.owner_uid != owner);
        let had = self.call.len() != before;
        if had {
            cx.emit(StreamsChanged { key: None, uids: vec![owner] });
            cx.notify();
        }
        had
    }

    /// Update live annotation flags on a DM call stream entry (when peer or self toggles mid-call).
    pub fn update_call_annotation_policy(
        &mut self,
        owner: Uid,
        enabled: bool,
        friends_only: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(info) = self.call.iter_mut().find(|s| s.owner_uid == owner)
            && (info.annotations_enabled != enabled || info.annotations_friends_only != friends_only)
        {
            info.annotations_enabled = enabled;
            info.annotations_friends_only = friends_only;
            cx.emit(StreamsChanged { key: None, uids: vec![owner] });
            cx.notify();
        }
    }

    pub fn clear_call(&mut self, cx: &mut Context<Self>) {
        if !self.call.is_empty() {
            let uids: Vec<Uid> = self.call.iter().map(|s| s.owner_uid).collect();
            self.call.clear();
            cx.emit(StreamsChanged { key: None, uids });
            cx.notify();
        }
    }

    /// Drop one community's streams (all, or only those of channels not in `keep`).
    pub fn clear_server(&mut self, server: ServerId, keep: Option<&HashSet<ChannelId>>, cx: &mut Context<Self>) {
        let mut keys: Vec<VoiceKey> = Vec::new();
        let mut uids: Vec<Uid> = Vec::new();
        self.by_user.retain(|uid, l| {
            let drop = l.server == server && !keep.is_some_and(|k| k.contains(&l.channel));
            if drop {
                self.seen_since.remove(uid);
                keys.push((l.server, l.channel.clone()));
                uids.push(*uid);
            }
            !drop
        });
        keys.sort();
        keys.dedup();
        uids.sort_unstable();
        uids.dedup();
        self.order.retain(|k, _| !(k.0 == server && !keep.is_some_and(|keep| keep.contains(&k.1))));
        for key in &keys {
            cx.emit(StreamsChanged { key: Some(key.clone()), uids: uids.clone() });
        }
        if !keys.is_empty() {
            cx.notify();
        }
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        let mut uids: Vec<Uid> = self.by_user.keys().copied().chain(self.call.iter().map(|s| s.owner_uid)).collect();
        uids.sort_unstable();
        uids.dedup();
        self.by_user.clear();
        self.seen_since.clear();
        self.order.clear();
        self.call.clear();
        cx.emit(StreamsChanged { key: None, uids });
        cx.notify();
    }
}

// ── Posters ─────────────────────────────────────────────────────────────────

/// A stream's poster: the JPEG as the streamer sent it, behind GPUI's `Image` handle
/// (bytes + format + a content id; GPUI decodes it when a view draws it with `img()`),
/// and a version that moves with every new poster.
#[derive(Clone)]
pub struct Thumbnail {
    pub image: Arc<gpui::Image>,
    pub version: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailChanged(pub Uid);

/// Callback registered by the UI's shared bounded image cache (`decibell-common`) so replaced
/// or cleared stream posters immediately release both their decoded `RenderImage` and their
/// GPU sprite atlas tile without `decibell-model` depending on `decibell-common`.
#[derive(Clone, Copy)]
pub struct ImageEvictor(pub fn(&Arc<gpui::Image>, &mut gpui::App));

impl gpui::Global for ImageEvictor {}

fn drop_thumbnail_image(image: Arc<gpui::Image>, cx: &mut gpui::App) {
    if let Some(ImageEvictor(evict)) = cx.try_global::<ImageEvictor>().copied() {
        evict(&image, cx);
    } else {
        image.remove_asset(cx);
    }
}

#[derive(Default)]
pub struct Thumbnails {
    by_uid: HashMap<Uid, Thumbnail>,
    next_version: u64,
    /// Views that want posters (the voice view): they are kept only while one does
    /// (`useStreamThumbnails` mounted).
    wanted: usize,
    /// Streams already fetched on demand this channel visit.
    pub(crate) requested: HashSet<SharedString>,
}

impl EventEmitter<ThumbnailChanged> for Thumbnails {}

impl Thumbnails {
    pub fn get(&self, uid: Uid) -> Option<&Thumbnail> {
        self.by_uid.get(&uid)
    }

    pub fn wanted(&self) -> bool {
        self.wanted > 0
    }

    pub fn len(&self) -> usize {
        self.by_uid.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_uid.is_empty()
    }

    pub(crate) fn retain(&mut self) -> bool {
        self.wanted += 1;
        self.wanted == 1
    }

    /// The last view that wanted posters went: what it fetched on demand is forgotten, so the
    /// next visit fetches again a stream whose fetch came back empty (`useStreamThumbnails`'
    /// `requested` set lives as long as its mount).
    pub(crate) fn release(&mut self) {
        self.wanted = self.wanted.saturating_sub(1);
        if self.wanted == 0 {
            self.requested.clear();
        }
    }

    pub fn set(&mut self, uid: Uid, jpeg: Vec<u8>, cx: &mut Context<Self>) {
        // Another member's picture: over the caps (audit 2, B-16), the placeholder stays.
        let Some(image) = crate::network_picture::image(gpui::ImageFormat::Jpeg, jpeg) else { return };
        self.next_version += 1;
        if let Some(old) = self.by_uid.insert(uid, Thumbnail { image, version: self.next_version }) {
            drop_thumbnail_image(old.image, cx);
        }
        cx.emit(ThumbnailChanged(uid));
        cx.notify();
    }

    /// Leaving voice (or a new channel visit): every poster and fetch mark goes.
    pub fn clear(&mut self, cx: &mut Context<Self>) {
        self.requested.clear();
        if self.by_uid.is_empty() {
            return;
        }
        for (uid, old) in std::mem::take(&mut self.by_uid) {
            drop_thumbnail_image(old.image, cx);
            cx.emit(ThumbnailChanged(uid));
        }
        cx.notify();
    }
}

// ── Watching ────────────────────────────────────────────────────────────────

#[derive(Default, Debug, Clone, PartialEq)]
pub struct Watching {
    /// Streams we subscribed to (each its own decoder), oldest first.
    watching: Vec<Uid>,
    /// The one the stage shows large (`fullscreenStream`).
    pub focused: Option<Uid>,
    /// The one loaded in the persistent player (`pipStream`), kept warm on the grid.
    pub pip: Option<Uid>,
    /// The window is fullscreen for a stream (`isStreamFullscreen`): the app applies it.
    pub fullscreen: bool,
}

impl Watching {
    pub fn list(&self) -> &[Uid] {
        &self.watching
    }

    pub fn is_watching(&self, uid: Uid) -> bool {
        self.watching.contains(&uid)
    }

    pub fn add(&mut self, uid: Uid, cx: &mut Context<Self>) {
        if !self.watching.contains(&uid) {
            self.watching.push(uid);
            cx.notify();
        }
    }

    /// Stop showing `uid`: not watched, not focused, not in the mini player. Does not leave
    /// fullscreen — community voice view fullscreen is independent of whether a stream is focused
    /// (DM call paths clear `fullscreen` explicitly).
    pub fn remove(&mut self, uid: Uid, cx: &mut Context<Self>) {
        let before = self.clone();
        self.watching.retain(|u| *u != uid);
        if self.focused == Some(uid) {
            self.focused = None;
        }
        if self.pip == Some(uid) {
            self.pip = None;
        }
        if *self != before {
            cx.notify();
        }
    }

    pub fn set_focused(&mut self, uid: Option<Uid>, cx: &mut Context<Self>) {
        if self.focused != uid {
            self.focused = uid;
            cx.notify();
        }
    }

    pub fn set_pip(&mut self, uid: Option<Uid>, cx: &mut Context<Self>) {
        if self.pip != uid {
            self.pip = uid;
            cx.notify();
        }
    }

    pub fn set_fullscreen(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.fullscreen != on {
            self.fullscreen = on;
            cx.notify();
        }
    }

    /// A channel switch or a move: watches, focus and the mini player go (the server
    /// dropped our watches when we left the old channel).
    pub fn clear_watches(&mut self, cx: &mut Context<Self>) {
        if !self.watching.is_empty() || self.focused.is_some() || self.pip.is_some() {
            self.watching.clear();
            self.focused = None;
            self.pip = None;
            cx.notify();
        }
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        if *self != Watching::default() {
            *self = Watching::default();
            cx.notify();
        }
    }
}

// ── Streams on screen ───────────────────────────────────────────────────────

/// How many views draw each stream: the core forwards frames only for streams some view
/// shows (`set_stream_frame_sink`, keyed by the streamer's uid in decimal), so the video
/// hub receives what is displayed and nothing else. A view retains on mount and releases
/// on unmount (`actions::voice::show_stream` / `hide_stream`). Never notifies.
#[derive(Default)]
pub struct StreamViews {
    counts: HashMap<Uid, usize>,
}

impl StreamViews {
    /// Returns true for the first view of `uid` (the sink must be switched on).
    pub fn retain(&mut self, uid: Uid) -> bool {
        let n = self.counts.entry(uid).or_insert(0);
        *n += 1;
        *n == 1
    }

    /// Returns true when the last view of `uid` went (the sink must be switched off).
    pub fn release(&mut self, uid: Uid) -> bool {
        match self.counts.get_mut(&uid) {
            Some(n) if *n > 1 => {
                *n -= 1;
                false
            }
            Some(_) => {
                self.counts.remove(&uid);
                true
            }
            None => false,
        }
    }

    pub fn shown(&self, uid: Uid) -> usize {
        self.counts.get(&uid).copied().unwrap_or(0)
    }

    pub fn keys(&self) -> impl Iterator<Item = Uid> + '_ {
        self.counts.keys().copied()
    }
}

// ── Our own stream ──────────────────────────────────────────────────────────

/// What our live stream encodes and where it is announced.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct LiveStream {
    pub codec: VideoCodec,
    /// The codec the stream was announced locked to (`StartStreamReq.enforced_codec`):
    /// Advanced's pinned codec, or `Unknown` for Auto. A carry to another channel
    /// re-announces the same.
    pub enforced: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub has_audio: bool,
    /// The native encoder in use, as the core names it (`StartScreenShareResult.encoder`:
    /// "NVENC (NVIDIA)", … "Software (SVT-AV1)"); empty when it didn't say.
    pub encoder: SharedString,
    /// The community channel it is announced in (none in a DM call). A stream taken
    /// along on a switch moves with us.
    pub server: Option<ServerId>,
    pub channel: Option<ChannelId>,
}

#[derive(Debug, Clone, PartialEq, Default, serde::Serialize)]
#[serde(tag = "phase", rename_all = "lowercase")]
pub enum OwnStreamPhase {
    #[default]
    Idle,
    /// Go Live pressed; the core is opening capture and the encoder.
    Starting,
    Live(LiveStream),
}

pub struct OwnStream {
    pub phase: OwnStreamPhase,
    /// The Go Live dialog's error (what `start_screen_share` refused with).
    pub error: Option<SharedString>,
    /// Windows: the source the picker chose (the portal picks on Linux).
    pub source_id: Option<String>,
    /// Non-empty when streaming a specific window/game directly; `None` for screenshares.
    pub source_app: Option<String>,
    /// Human-readable name of what we are sharing (e.g. "Screen 1", "Entire screen", or a window title).
    pub source_label: Option<SharedString>,
    /// True when the active source is a single application window rather than a full display.
    pub source_is_window: bool,
    /// Independent 32×32 application icon for the user panel's active-stream banner (Windows window shares).
    pub source_icon: Option<Arc<gpui::RenderImage>>,
    /// True while an in-place quality reconfigure or source swap is in flight.
    pub reconfiguring: bool,
    /// Windows: when streaming a window in "Only these" audio mode, the owning app's
    /// normalized identity automatically included for this stream without mutating saved settings.
    pub auto_audio_app: Option<String>,
    /// Bumped by every start: a start that finds a newer one when its answer lands
    /// is stale ("Stream ended while starting").
    pub(crate) attempt: u64,
    /// Bumped by every in-place reconfigure / source switch so stale replies are ignored.
    pub(crate) reconfig_seq: u64,
}

impl Default for OwnStream {
    fn default() -> Self {
        OwnStream {
            phase: OwnStreamPhase::Idle,
            error: None,
            source_id: None,
            source_app: None,
            source_label: None,
            source_is_window: false,
            source_icon: None,
            reconfiguring: false,
            auto_audio_app: None,
            attempt: 0,
            reconfig_seq: 0,
        }
    }
}

impl OwnStream {
    /// `isStreaming`.
    pub fn is_live(&self) -> bool {
        matches!(self.phase, OwnStreamPhase::Live(_))
    }

    pub fn live(&self) -> Option<&LiveStream> {
        match &self.phase {
            OwnStreamPhase::Live(l) => Some(l),
            _ => None,
        }
    }

    /// Display label for the user panel's top streaming strip.
    pub fn display_source_name(&self) -> SharedString {
        if let Some(label) = &self.source_label
            && !label.is_empty()
        {
            return label.clone();
        }
        if let Some(app) = &self.source_app
            && !app.is_empty()
        {
            return SharedString::from(app.clone());
        }
        SharedString::new_static("Screen")
    }

    pub fn set_phase(&mut self, phase: OwnStreamPhase, cx: &mut Context<Self>) {
        let going_idle = phase == OwnStreamPhase::Idle;
        let reset_meta = going_idle
            && (self.auto_audio_app.is_some()
                || self.source_app.is_some()
                || self.source_label.is_some()
                || self.source_is_window
                || self.source_icon.is_some()
                || self.reconfiguring);
        if self.phase != phase || reset_meta {
            self.phase = phase;
            if going_idle {
                self.auto_audio_app = None;
                self.source_app = None;
                self.source_label = None;
                self.source_is_window = false;
                if let Some(icon) = self.source_icon.take() {
                    cx.drop_image(icon, None);
                }
                self.reconfiguring = false;
                self.reconfig_seq = self.reconfig_seq.wrapping_add(1);
            }
            cx.notify();
        }
    }

    pub fn set_source_display(
        &mut self,
        label: Option<SharedString>,
        is_window: bool,
        icon: Option<Arc<gpui::RenderImage>>,
        cx: &mut Context<Self>,
    ) {
        let clean = label.filter(|s| !s.trim().is_empty());
        let old_icon = self.source_icon.take();
        self.source_label = clean;
        self.source_is_window = is_window;
        self.source_icon = icon;
        if let Some(old) = old_icon {
            cx.drop_image(old, None);
        }
        cx.notify();
    }

    pub fn set_reconfiguring(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.reconfiguring != on {
            self.reconfiguring = on;
            cx.notify();
        }
    }

    pub fn set_error(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        if self.error != error {
            self.error = error;
            cx.notify();
        }
    }

    pub fn set_auto_audio_app(&mut self, app: Option<String>, cx: &mut Context<Self>) {
        if self.auto_audio_app != app {
            self.auto_audio_app = app;
            cx.notify();
        }
    }

    /// Saved audio apps plus the auto-included window owner (if any) for the active stream.
    pub fn effective_audio_apps(&self, saved: &[String]) -> Vec<String> {
        let mut apps = saved.to_vec();
        if let Some(auto) = &self.auto_audio_app
            && !auto.is_empty()
            && !apps.contains(auto)
        {
            apps.push(auto.clone());
        }
        apps
    }

    pub fn set_source(&mut self, source: Option<String>, cx: &mut Context<Self>) {
        if self.source_id != source {
            self.source_id = source;
            cx.notify();
        }
    }

    pub fn set_source_app(&mut self, app: Option<String>, cx: &mut Context<Self>) {
        let clean = app.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        if self.source_app != clean {
            self.source_app = clean;
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::{AppContext as _, TestAppContext};

    use super::*;

    #[gpui::test]
    fn auto_audio_app_extends_saved_list_and_clears_on_idle(cx: &mut TestAppContext) {
        let own = cx.new(|_| OwnStream::default());
        let saved = vec!["spotify".to_string()];
        own.update(cx, |o, cx| {
            o.set_phase(OwnStreamPhase::Starting, cx);
            o.set_auto_audio_app(Some("cyberpunk2077".into()), cx);
        });
        own.read_with(cx, |o, _| {
            assert_eq!(o.effective_audio_apps(&saved), vec!["spotify", "cyberpunk2077"]);
            // No duplicate if already saved.
            assert_eq!(o.effective_audio_apps(&["cyberpunk2077".into()]), vec!["cyberpunk2077"]);
        });
        own.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx));
        own.read_with(cx, |o, _| {
            assert_eq!(o.auto_audio_app, None);
            assert_eq!(o.effective_audio_apps(&saved), vec!["spotify"]);
        });
    }

    #[gpui::test]
    fn source_display_metadata_falls_back_and_clears_on_idle(cx: &mut TestAppContext) {
        let own = cx.new(|_| OwnStream::default());
        own.read_with(cx, |o, _| {
            assert_eq!(o.display_source_name().as_ref(), "Screen");
            assert!(!o.source_is_window);
            assert!(!o.reconfiguring);
        });
        own.update(cx, |o, cx| {
            o.set_phase(OwnStreamPhase::Starting, cx);
            o.set_source_display(Some("Screen 1".into()), false, None, cx);
            o.set_reconfiguring(true, cx);
        });
        own.read_with(cx, |o, _| {
            assert_eq!(o.display_source_name().as_ref(), "Screen 1");
            assert!(!o.source_is_window);
            assert!(o.reconfiguring);
        });
        own.update(cx, |o, cx| {
            o.set_source_display(Some("Cyberpunk 2077".into()), true, None, cx);
        });
        own.read_with(cx, |o, _| {
            assert_eq!(o.display_source_name().as_ref(), "Cyberpunk 2077");
            assert!(o.source_is_window);
        });
        own.update(cx, |o, cx| o.set_phase(OwnStreamPhase::Idle, cx));
        own.read_with(cx, |o, _| {
            assert_eq!(o.display_source_name().as_ref(), "Screen");
            assert!(!o.source_is_window);
            assert!(!o.reconfiguring);
            assert!(o.source_label.is_none());
        });
    }

    #[test]
    fn a_new_visit_of_the_voice_view_fetches_again_what_came_back_empty() {
        let mut t = Thumbnails::default();
        assert!(t.retain());
        t.requested.insert("s1".into());
        // A second view (the call stage) holds it: the mark stays.
        assert!(!t.retain());
        t.release();
        assert!(t.requested.contains("s1"));
        // The last view goes: the next mount asks again.
        t.release();
        assert!(t.requested.is_empty());
        assert!(!t.wanted());
    }

    /// A real JPEG (posters pass the network check, which reads the header), made distinct by a
    /// byte past its end.
    fn poster(n: u8) -> Vec<u8> {
        let mut jpeg = include_bytes!("../../../../decibell-shell/assets/selftest-avatar-a.jpg").to_vec();
        jpeg.push(n);
        jpeg
    }

    #[gpui::test]
    fn setting_and_clearing_posters_evicts_previous_images(cx: &mut TestAppContext) {
        #[derive(Default)]
        struct Evicted(Vec<u64>);
        impl gpui::Global for Evicted {}

        fn record(image: &Arc<gpui::Image>, cx: &mut gpui::App) {
            image.clone().remove_asset(cx);
            cx.global_mut::<Evicted>().0.push(image.id());
        }

        cx.update(|cx| {
            cx.set_global(Evicted::default());
            cx.set_global(ImageEvictor(record));
        });
        let thumbs = cx.new(|_| Thumbnails::default());
        let id1 = thumbs.update(cx, |t, cx| {
            t.set(10, poster(1), cx);
            t.get(10).unwrap().image.id()
        });
        let id2 = thumbs.update(cx, |t, cx| {
            t.set(10, poster(2), cx);
            t.set(11, poster(3), cx);
            (t.get(10).unwrap().image.id(), t.get(11).unwrap().image.id())
        });
        cx.read(|app| assert_eq!(app.global::<Evicted>().0, vec![id1], "replacing uid 10 must evict id1 immediately"));

        thumbs.update(cx, |t, cx| t.clear(cx));
        cx.read(|app| {
            let mut evicted = app.global::<Evicted>().0.clone();
            assert_eq!(evicted[0], id1);
            evicted[1..].sort_unstable();
            let mut expected = [id2.0, id2.1];
            expected.sort_unstable();
            assert_eq!(&evicted[1..], &expected, "clearing must evict all remaining posters immediately");
        });
    }

    fn info(owner: Uid) -> StreamInfo {
        StreamInfo {
            stream_id: format!("{owner}_screen").into(),
            owner_uid: owner,
            owner_name: "x".into(),
            has_audio: false,
            width: 1920,
            height: 1080,
            fps: 60,
            current_codec: VideoCodec::H264Hw,
            enforced_codec: VideoCodec::Unknown,
            watcher_count: 0,
            takeover_enabled: false,
            takeover_friends_only: false,
            annotations_enabled: true,
            annotations_friends_only: false,
            clippable: false,
            source_app: SharedString::default(),
        }
    }

    #[gpui::test]
    fn a_channels_list_replaces_only_that_channel(cx: &mut TestAppContext) {
        let p = cx.new(|_| StreamPresence::default());
        let lounge: VoiceKey = (ServerId::from_central(1), "lounge".into());
        let squad: VoiceKey = (ServerId::from_central(1), "squad".into());
        p.update(cx, |p, cx| {
            p.apply(lounge.clone(), vec![info(2), info(3)], cx);
            p.apply(squad.clone(), vec![info(4)], cx);
            p.apply(lounge.clone(), vec![info(3)], cx);
        });
        p.read_with(cx, |p, _| {
            assert!(p.of_user(2).is_none());
            assert_eq!(p.of_user(3).unwrap().channel.as_ref(), "lounge");
            assert_eq!(p.of_user(4).unwrap().channel.as_ref(), "squad");
            assert_eq!(p.session(Some(&lounge), false).len(), 1);
            assert_eq!(p.session(Some(&squad), false)[0].owner_uid, 4);
            assert!(p.session(None, false).is_empty());
        });
        let keep: HashSet<ChannelId> = ["squad".into()].into();
        p.update(cx, |p, cx| p.clear_server(ServerId::from_central(1), Some(&keep), cx));
        p.read_with(cx, |p, _| assert!(p.of_user(3).is_none() && p.of_user(4).is_some()));
    }

    #[gpui::test]
    fn the_session_keeps_the_servers_order(cx: &mut TestAppContext) {
        let p = cx.new(|_| StreamPresence::default());
        let lounge: VoiceKey = (ServerId::from_central(1), "lounge".into());
        p.update(cx, |p, cx| p.apply(lounge.clone(), vec![info(3), info(2)], cx));
        p.read_with(cx, |p, _| {
            let order: Vec<Uid> = p.session(Some(&lounge), false).iter().map(|s| s.owner_uid).collect();
            assert_eq!(order, [3, 2], "carol's (listed first) before bob's, not by stream id");
        });
    }

    #[gpui::test]
    fn seen_since_persists_across_metadata_updates_and_resets_on_new_stream(cx: &mut TestAppContext) {
        let p = cx.new(|_| StreamPresence::default());
        let lounge: VoiceKey = (ServerId::from_central(1), "lounge".into());

        // Stream starts clippable.
        let mut s = info(7);
        s.clippable = true;
        p.update(cx, |p, cx| p.apply(lounge.clone(), vec![s.clone()], cx));
        let first = p.read_with(cx, |p, _| p.seen_since(7)).expect("recorded on first sight");

        // Watcher count updates for the same stream keep the original timestamp.
        let mut s_watchers = s.clone();
        s_watchers.watcher_count = 3;
        p.update(cx, |p, cx| p.apply(lounge.clone(), vec![s_watchers], cx));
        assert_eq!(p.read_with(cx, |p, _| p.seen_since(7)), Some(first));

        // Stream stops -> cleared.
        p.update(cx, |p, cx| p.apply(lounge.clone(), vec![], cx));
        assert_eq!(p.read_with(cx, |p, _| p.seen_since(7)), None);

        // Stream restarts non-clippable, then later turns clippable -> recorded cleanly.
        let mut s2 = info(7);
        s2.clippable = false;
        p.update(cx, |p, cx| p.apply(lounge.clone(), vec![s2.clone()], cx));
        let non_clip = p.read_with(cx, |p, _| p.seen_since(7)).expect("recorded");
        s2.clippable = true;
        p.update(cx, |p, cx| p.apply(lounge.clone(), vec![s2], cx));
        let clip_on = p.read_with(cx, |p, _| p.seen_since(7)).expect("re-recorded when clippable turns on");
        assert!(clip_on >= non_clip);
    }

    #[gpui::test]
    fn removing_a_watch_drops_its_focus(cx: &mut TestAppContext) {
        let w = cx.new(|_| Watching::default());
        w.update(cx, |w, cx| {
            w.add(2, cx);
            w.add(3, cx);
            w.add(2, cx);
            w.set_focused(Some(2), cx);
            w.set_pip(Some(2), cx);
            w.remove(2, cx);
        });
        w.read_with(cx, |w, _| {
            assert_eq!(w.list(), &[3]);
            assert_eq!((w.focused, w.pip), (None, None));
        });
    }

    #[test]
    fn frame_sinks_count_views() {
        let mut v = StreamViews::default();
        assert!(v.retain(2));
        assert!(!v.retain(2));
        assert!(!v.release(2));
        assert!(v.release(2));
        assert!(!v.release(2), "an unbalanced release is ignored");
    }
}
