//! Community Server Clips view (`Slot::Clips`, `ActiveView::Clips`):
//! - **Server Clips** (shared gallery, `PERM_VIEW_CLIPS_GALLERY`): responsive 16:9 grid of
//!   published MP4 clips with search, streamer filter, sort, `UserAvatar` + nickname attribution,
//!   streamed window/game name (when captured directly), and Cinema Dock player with Prev/Next.
//! - **My Clips**: caller's private frozen E2EE `.dcdvr` drafts with thumbnail snapshots,
//!   urgency-colored expiry pills, hotkey banner, lazy download + local decryption into Clip Studio.
//! - **Private Clips** (`PERM_MANAGE_CLIPS` only): zero-knowledge storage summary + aligned
//!   metadata-only table of other members' unshared private clips with audited Delete.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use decibell_common::{UserAvatar, Watch, display_name, want_member};
use decibell_core::events::CommunityClipInfoPayload;
use decibell_core::hotkeys::Action as HotkeyAction;
use decibell_media::{Open, Phase, Player};
use decibell_model::actions::clips as clip_actions;
use decibell_model::live::hotkeys::bindings as hotkey_bindings;
use decibell_model::regional::Regional;
use decibell_model::stores::navigation::ClipsTab;
use decibell_model::stores::overlays::modal;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, ServerId, Uid};
use decibell_text::input::{InputEvent, InputState, TextInput};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{
    ActiveTheme as _, CloseRequest, ConfirmModal, ConfirmTone, FontRole, Icon, IconName, Label,
    Modal, ScrollArea, ScrollHandle, Select, SelectOption, SelectSize, Spinner, TextField,
    title_tooltip,
};
use decibell_video::{Fit, VideoHub, VideoView};
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, DispatchPhase, Entity, FocusHandle, Focusable as _,
    HitboxBehavior, Image, ImageFormat, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ObjectFit, Pixels, Render, ScrollEvent, SharedString,
    Subscription, Task, Window, canvas, div, img, linear_color_stop, linear_gradient, prelude::*,
    px,
};

use crate::scrim;

/// Time-display refresh cadence while controls are visible and playing.
const GALLERY_TICK: Duration = Duration::from_millis(250);
/// Idle pointer hide delay while playing.
const GALLERY_IDLE: Duration = Duration::from_millis(3000);
/// Single-click vs double-click disambiguation window.
const GALLERY_CLICK: Duration = Duration::from_millis(220);
/// Fast controls fade-in / fade-out transition (matches chat video player).
const GALLERY_FADE: Transition = Transition::new(140, motion::EASE_OUT);
/// Vertical slide distance (px) while controls fade.
const GALLERY_SLIDE: f32 = 8.;

const CARD_MIN_W: f32 = 276.;
const CARD_GAP: f32 = 16.;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipSort {
    Newest,
    Longest,
    Largest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GalleryDrag {
    Seek,
    Volume,
}

struct GalleryPlayerState {
    clip: CommunityClipInfoPayload,
    server: ServerId,
    /// Ordered snapshot of visible gallery clips for Prev / Next stepping.
    playlist: Vec<CommunityClipInfoPayload>,
    local_path: Option<PathBuf>,
    loading: bool,
    error: Option<SharedString>,
    player: Option<Player>,
    hover: bool,
    idle: bool,
    drag: Option<GalleryDrag>,
    fullscreen: bool,
    focus: FocusHandle,
    ticker: Option<Task<()>>,
    idle_timer: Option<Task<()>>,
    click_timer: Option<Task<()>>,
    _wake: Option<Task<()>>,
}

impl Drop for GalleryPlayerState {
    fn drop(&mut self) {
        self.ticker = None;
        self.idle_timer = None;
        self.click_timer = None;
        self._wake = None;
        self.player = None;
    }
}

pub struct ServerClipsPane {
    active_server: Option<ServerId>,
    tab: ClipsTab,
    sort: ClipSort,
    streamer_filter: Option<Uid>,
    search_input: Option<Entity<InputState>>,
    _search_sub: Option<Subscription>,
    grid_width: Rc<Cell<f32>>,
    scroll: ScrollHandle,
    /// In-memory cache of fetched JPEG thumbnails keyed by `(server, clip_id)`.
    thumbs: HashMap<(ServerId, i64), Arc<Image>>,
    thumbs_inflight: HashSet<(ServerId, i64)>,
    thumbs_failed: HashSet<(ServerId, i64)>,
    /// Private clip ID currently being downloaded + decrypted for Clip Studio.
    opening_clip_id: Option<i64>,
    /// Clip pending delete confirmation.
    confirm_delete: Option<(ServerId, CommunityClipInfoPayload)>,
    /// Floating Cinema Dock video player modal for a published gallery clip.
    gallery_player: Option<GalleryPlayerState>,
    _watch: Watch,
    _server_watch: Watch,
    _settings_sub: Subscription,
}

impl ServerClipsPane {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch
            .store(&model.nav, cx)
            .store(&model.auth, cx)
            .store(&model.users, cx)
            .store(&model.servers, cx);
        let settings_sub = cx.observe(&model.settings, |this, _, cx| {
            this.sync_gallery_volume(cx);
        });
        let (active_server, initial_tab) = {
            let nav = model.nav.read(cx);
            (nav.active_server, nav.clips_tab)
        };
        let mut this = Self {
            active_server,
            tab: initial_tab,
            sort: ClipSort::Newest,
            streamer_filter: None,
            search_input: None,
            _search_sub: None,
            grid_width: Rc::new(Cell::new(0.)),
            scroll: ScrollHandle::new(),
            thumbs: HashMap::new(),
            thumbs_inflight: HashSet::new(),
            thumbs_failed: HashSet::new(),
            opening_clip_id: None,
            confirm_delete: None,
            gallery_player: None,
            _watch: watch,
            _server_watch: Watch::new(),
            _settings_sub: settings_sub,
        };
        this.bind_server(active_server, cx);
        this
    }

    fn bind_server(&mut self, server: Option<ServerId>, cx: &mut Context<Self>) {
        self.active_server = server;
        self.streamer_filter = None;
        self._server_watch = Watch::new();
        let Some(server) = server else { return };
        let model = Model::global(cx).clone();
        if let Some(comm) = model.community(server, cx) {
            self._server_watch
                .store(&comm.clips, cx)
                .store(&comm.roles, cx)
                .store(&comm.channels, cx)
                .store(&comm.roster, cx)
                .store(&comm.meta, cx);
        }
        clip_actions::fetch_server_clips(server, cx);
    }

    fn set_tab(&mut self, next: ClipsTab, cx: &mut Context<Self>) {
        if self.tab != next {
            self.tab = next;
            self.streamer_filter = None;
            let nav = Model::global(cx).nav.clone();
            nav.update(cx, |n, cx| n.set_clips_tab(next, cx));
            cx.notify();
        }
    }

    /// Handles clicking a clip's delete (trash) button: deletes immediately when Shift is held,
    /// otherwise opens the delete confirmation modal.
    fn request_delete_clip(
        &mut self,
        server: ServerId,
        clip: CommunityClipInfoPayload,
        event: &ClickEvent,
        cx: &mut Context<Self>,
    ) {
        if click_has_shift(event) {
            self.confirm_delete = None;
            clip_actions::delete_server_clip(server, clip.id, cx);
        } else {
            self.confirm_delete = Some((server, clip));
        }
        cx.notify();
    }

    fn ensure_thumbnail(&mut self, server: ServerId, clip: &CommunityClipInfoPayload, cx: &mut Context<Self>) {
        if !clip.has_thumbnail {
            return;
        }
        let key = (server, clip.id);
        if self.thumbs.contains_key(&key)
            || self.thumbs_inflight.contains(&key)
            || self.thumbs_failed.contains(&key)
        {
            return;
        }
        self.thumbs_inflight.insert(key);
        let weak = cx.entity().downgrade();
        clip_actions::fetch_server_clip_thumbnail(
            server,
            clip.id,
            move |res, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.thumbs_inflight.remove(&key);
                    match res {
                        Ok(bytes) if !bytes.is_empty() => {
                            let image = Arc::new(Image::from_bytes(ImageFormat::Jpeg, bytes));
                            this.thumbs.insert(key, image);
                        }
                        _ => {
                            this.thumbs_failed.insert(key);
                        }
                    }
                    cx.notify();
                });
            },
            cx,
        );
    }

    fn open_private_clip(
        &mut self,
        server: ServerId,
        clip: CommunityClipInfoPayload,
        cx: &mut Context<Self>,
    ) {
        if self.opening_clip_id.is_some() {
            return;
        }
        self.opening_clip_id = Some(clip.id);
        cx.notify();
        let weak = cx.entity().downgrade();
        clip_actions::download_and_open_server_private_clip(
            server,
            clip,
            move |_res, cx| {
                let _ = weak.update(cx, |this, cx| {
                    this.opening_clip_id = None;
                    cx.notify();
                });
            },
            cx,
        );
    }

    fn gallery_output_device(cx: &App) -> Option<String> {
        let s = Model::global(cx).settings.read(cx).get();
        let raw = if s.separate_stream_output {
            s.stream_output_device.clone()
        } else {
            s.output_device.clone()
        };
        raw.filter(|d| !d.is_empty() && d != "default")
    }

    fn gallery_video_volume(cx: &App) -> (f64, bool) {
        let s = Model::global(cx).settings.read(cx).get();
        (s.media_video_volume.unwrap_or(1.0), s.media_video_muted)
    }

    fn set_gallery_video_volume(volume: f64, cx: &mut App) {
        let volume = volume.clamp(0.0, 1.0);
        let settings = Model::global(cx).settings.clone();
        settings.update(cx, |settings, cx| {
            settings.change(
                |values| {
                    values.media_video_volume = Some(volume);
                    values.media_video_muted = volume == 0.0;
                },
                cx,
            );
        });
    }

    fn toggle_gallery_video_mute(cx: &mut App) {
        let settings = Model::global(cx).settings.clone();
        settings.update(cx, |settings, cx| {
            settings.change(|values| values.media_video_muted = !values.media_video_muted, cx);
        });
    }

    fn sync_gallery_volume(&mut self, cx: &mut Context<Self>) {
        let (vol, muted) = Self::gallery_video_volume(cx);
        if let Some(gp) = self.gallery_player.as_ref()
            && let Some(p) = gp.player.as_ref()
        {
            p.set_volume(vol as f32, muted);
            cx.notify();
        }
    }

    fn gallery_playing(gp: &GalleryPlayerState) -> bool {
        gp.player.as_ref().is_some_and(|p| {
            let phase = p.status().phase;
            phase == Phase::Playing || (phase == Phase::Loading && p.is_playing())
        })
    }

    fn gallery_controls_visible(gp: &GalleryPlayerState) -> bool {
        if gp.loading || gp.error.is_some() {
            return true;
        }
        !Self::gallery_playing(gp) || (gp.hover && !gp.idle) || gp.drag.is_some()
    }

    fn sync_gallery_timers(&mut self, cx: &mut Context<Self>) {
        let Some(gp) = self.gallery_player.as_mut() else { return };
        let playing = Self::gallery_playing(gp);
        let controls = Self::gallery_controls_visible(gp);

        if playing && controls {
            if gp.ticker.is_none() {
                let weak = cx.entity().downgrade();
                gp.ticker = Some(cx.spawn(async move |_, cx| {
                    loop {
                        cx.background_executor().timer(GALLERY_TICK).await;
                        if weak.update(cx, |_, cx| cx.notify()).is_err() {
                            break;
                        }
                    }
                }));
            }
        } else {
            gp.ticker = None;
        }

        if playing && gp.hover && gp.drag.is_none() && !gp.idle {
            if gp.idle_timer.is_none() {
                let weak = cx.entity().downgrade();
                gp.idle_timer = Some(cx.spawn(async move |_, cx| {
                    cx.background_executor().timer(GALLERY_IDLE).await;
                    let _ = weak.update(cx, |this, cx| {
                        if let Some(gp) = this.gallery_player.as_mut() {
                            gp.idle_timer = None;
                            gp.idle = true;
                        }
                        this.sync_gallery_timers(cx);
                        cx.notify();
                    });
                }));
            }
        } else {
            gp.idle_timer = None;
        }
    }

    fn gallery_poke(&mut self, cx: &mut Context<Self>) {
        if let Some(gp) = self.gallery_player.as_mut() {
            let was_hidden = !Self::gallery_controls_visible(gp);
            gp.hover = true;
            gp.idle = false;
            gp.idle_timer = None;
            self.sync_gallery_timers(cx);
            if was_hidden {
                cx.notify();
            }
        }
    }

    fn gallery_set_hover(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if let Some(gp) = self.gallery_player.as_mut() {
            if gp.hover == hovered && !gp.idle {
                return;
            }
            gp.hover = hovered;
            gp.idle = false;
            gp.idle_timer = None;
            self.sync_gallery_timers(cx);
            cx.notify();
        }
    }

    fn gallery_toggle_play(&mut self, cx: &mut Context<Self>) {
        if let Some(gp) = self.gallery_player.as_ref()
            && let Some(p) = gp.player.as_ref()
        {
            p.toggle();
        }
        self.sync_gallery_timers(cx);
        cx.notify();
    }

    fn gallery_seek(&mut self, micros: i64, cx: &mut Context<Self>) {
        if let Some(gp) = self.gallery_player.as_ref()
            && let Some(p) = gp.player.as_ref()
        {
            p.seek(micros.max(0));
            cx.notify();
        }
    }

    fn gallery_set_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(gp) = self.gallery_player.as_mut() {
            gp.fullscreen = on;
            if window.is_fullscreen() != on {
                window.toggle_fullscreen();
            }
            gp.focus.focus(window, cx);
            gp.idle = false;
            gp.idle_timer = None;
            self.sync_gallery_timers(cx);
            cx.notify();
        }
    }

    fn close_gallery_player(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(gp) = self.gallery_player.take() {
            if gp.fullscreen && window.is_fullscreen() {
                window.toggle_fullscreen();
            }
        }
        cx.notify();
    }

    fn gallery_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some((server, next_clip, playlist, keep_fullscreen)) = self.gallery_player.as_ref().and_then(|gp| {
            if gp.playlist.len() <= 1 {
                return None;
            }
            let cur = gp.playlist.iter().position(|c| c.id == gp.clip.id)?;
            let len = gp.playlist.len() as isize;
            let next_idx = ((cur as isize + delta).rem_euclid(len)) as usize;
            Some((gp.server, gp.playlist[next_idx].clone(), gp.playlist.clone(), gp.fullscreen))
        }) else {
            return;
        };
        self.open_gallery_player_inner(server, next_clip, playlist, keep_fullscreen, cx);
    }

    fn gallery_stage_click(&mut self, event: &ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(gp) = self.gallery_player.as_mut() else { return };
        if event.click_count() >= 2 {
            gp.click_timer = None;
            let on = !gp.fullscreen;
            self.gallery_set_fullscreen(on, window, cx);
        } else if gp.click_timer.is_none() {
            let weak = cx.entity().downgrade();
            gp.click_timer = Some(cx.spawn(async move |_, cx| {
                cx.background_executor().timer(GALLERY_CLICK).await;
                let _ = weak.update(cx, |this, cx| {
                    if let Some(gp) = this.gallery_player.as_mut() {
                        gp.click_timer = None;
                    }
                    this.gallery_toggle_play(cx);
                });
            }));
        }
    }

    fn gallery_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(gp) = self.gallery_player.as_ref() else { return false };
        let shift = event.keystroke.modifiers.shift;
        match event.keystroke.key.as_str() {
            "space" => self.gallery_toggle_play(cx),
            "left" if shift => self.gallery_step(-1, cx),
            "right" if shift => self.gallery_step(1, cx),
            "[" => self.gallery_step(-1, cx),
            "]" => self.gallery_step(1, cx),
            key @ ("left" | "right") => {
                if let Some(p) = gp.player.as_ref() {
                    let delta = if key == "right" { 5_000_000 } else { -5_000_000 };
                    let dur = p.status().duration.max((gp.clip.duration_ms.max(0) as i64) * 1000);
                    let target = (p.position() + delta).clamp(0, dur.max(0));
                    self.gallery_seek(target, cx);
                }
            }
            "f" => {
                let on = !gp.fullscreen;
                self.gallery_set_fullscreen(on, window, cx);
            }
            "m" => Self::toggle_gallery_video_mute(cx),
            "escape" => {
                if gp.fullscreen {
                    self.gallery_set_fullscreen(false, window, cx);
                } else {
                    self.close_gallery_player(window, cx);
                }
            }
            _ => return false,
        }
        true
    }

    fn open_gallery_player(
        &mut self,
        server: ServerId,
        clip: CommunityClipInfoPayload,
        playlist: Vec<CommunityClipInfoPayload>,
        cx: &mut Context<Self>,
    ) {
        self.open_gallery_player_inner(server, clip, playlist, false, cx);
    }

    fn open_gallery_player_inner(
        &mut self,
        server: ServerId,
        clip: CommunityClipInfoPayload,
        playlist: Vec<CommunityClipInfoPayload>,
        fullscreen: bool,
        cx: &mut Context<Self>,
    ) {
        let clip_id = clip.id;
        let cache_dir = std::env::temp_dir().join("decibell-gallery-clips");
        let dest = cache_dir.join(format!("gallery_{}_{}.mp4", server.wire(), clip_id));
        let focus = cx.focus_handle();
        self.gallery_player = Some(GalleryPlayerState {
            clip,
            server,
            playlist,
            local_path: None,
            loading: true,
            error: None,
            player: None,
            hover: true,
            idle: false,
            drag: None,
            fullscreen,
            focus,
            ticker: None,
            idle_timer: None,
            click_timer: None,
            _wake: None,
        });
        cx.notify();

        let weak = cx.entity().downgrade();
        clip_actions::download_server_gallery_clip(
            server,
            clip_id,
            dest,
            move |res, cx| {
                let _ = weak.update(cx, |this, cx| {
                    let Some(gp) = this.gallery_player.as_mut() else { return };
                    if gp.clip.id != clip_id {
                        return;
                    }
                    gp.loading = false;
                    match res {
                        Ok(path) => {
                            gp.local_path = Some(path.clone());
                            match std::fs::File::open(&path) {
                                Ok(file) => {
                                    let (tx, mut rx) = futures::channel::mpsc::unbounded::<()>();
                                    let output = decibell_media::device_output(Self::gallery_output_device(cx));
                                    let (vol, muted) = Self::gallery_video_volume(cx);
                                    let player = Player::open(Open {
                                        source: Box::new(file),
                                        video: Some(VideoHub::global(cx)),
                                        key: format!("gallery-clip:{}:{}", server.wire(), clip_id),
                                        output,
                                        start_at: 0,
                                        play: true,
                                        volume: vol as f32,
                                        muted,
                                        on_change: Box::new(move || {
                                            let _ = tx.unbounded_send(());
                                        }),
                                    });
                                    let w2 = cx.entity().downgrade();
                                    let wake = cx.spawn(async move |_, cx| {
                                        while rx.next().await.is_some() {
                                            if w2
                                                .update(cx, |this, cx| {
                                                    if let Some(gp) = this.gallery_player.as_mut()
                                                        && let Some(p) = gp.player.as_ref()
                                                        && let Phase::Failed(reason) = p.status().phase
                                                    {
                                                        gp.error = Some(SharedString::from(reason));
                                                    }
                                                    this.sync_gallery_timers(cx);
                                                    cx.notify();
                                                })
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    });
                                    gp.player = Some(player);
                                    gp._wake = Some(wake);
                                    this.sync_gallery_timers(cx);
                                }
                                Err(e) => {
                                    gp.error = Some(SharedString::from(format!("Could not open clip: {e}")));
                                }
                            }
                        }
                        Err(err) => {
                            gp.error = Some(SharedString::from(err));
                        }
                    }
                    cx.notify();
                });
            },
            cx,
        );
    }

    fn download_gallery_clip_to_pc(
        &self,
        server: ServerId,
        clip: &CommunityClipInfoPayload,
        cx: &mut Context<Self>,
    ) {
        let model = Model::global(cx).clone();
        let configured_folder = model.settings.read(cx).get().clips.clips_folder.clone();
        let dir = if configured_folder.trim().is_empty() {
            PathBuf::from(clip_actions::default_clips_dir())
        } else {
            PathBuf::from(configured_folder.trim())
        };
        let safe_title: String = clip
            .title
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
            .take(48)
            .collect();
        let stem = if safe_title.trim_matches('_').is_empty() {
            format!("clip_{}", clip.id)
        } else {
            format!("{}_{}", safe_title.trim_matches('_'), clip.id)
        };
        let dest = dir.join(format!("{stem}.mp4"));
        let toasts = model.toasts.clone();
        clip_actions::download_server_gallery_clip(
            server,
            clip.id,
            dest,
            move |res, cx| match res {
                Ok(saved_path) => {
                    toasts.update(cx, |t, cx| {
                        t.success(
                            "Clip downloaded",
                            Some(SharedString::from(saved_path.display().to_string())),
                            cx,
                        );
                    });
                }
                Err(err) => {
                    toasts.update(cx, |t, cx| {
                        t.error("Download failed", Some(SharedString::from(err)), cx);
                    });
                }
            },
            cx,
        );
    }

    fn resolve_member_name(server: ServerId, uid: Uid, fallback: &str, cx: &mut App) -> SharedString {
        want_member(server, uid, cx);
        let fb: SharedString = if fallback.is_empty() {
            SharedString::new_static("Unknown user")
        } else {
            fallback.to_string().into()
        };
        display_name(Some(server), uid, &fb, cx)
    }

    fn resolve_channel_name(server: ServerId, channel_id: &str, cx: &App) -> Option<SharedString> {
        if channel_id.is_empty() {
            return None;
        }
        Model::global(cx)
            .community(server, cx)?
            .channels
            .read(cx)
            .get(channel_id)
            .map(|ch| ch.name.clone())
    }

    fn format_date_relative(ts: i64) -> String {
        if ts <= 0 {
            return String::new();
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(ts);
        Regional::get().relative(ts, now)
    }

    fn format_date_tooltip(ts: i64, cx: &App) -> Option<String> {
        if ts <= 0 {
            return None;
        }
        let pref = Model::global(cx).settings.read(cx).time_format();
        let full = Regional::get().full_date_time(ts, pref);
        (!full.is_empty()).then_some(full)
    }

    /// Returns `(label, is_urgent)` where `is_urgent` is true when under 24 hours remain.
    fn format_expiry(expires_at: i64) -> Option<(String, bool)> {
        if expires_at <= 0 {
            return None;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let rem = expires_at - now;
        if rem <= 0 {
            Some(("Expiring soon".into(), true))
        } else if rem < 3600 {
            Some((format!("Expires in {}m", (rem / 60).max(1)), true))
        } else if rem < 86400 {
            Some((format!("Expires in {}h", (rem / 3600).max(1)), true))
        } else {
            Some((format!("Expires in {}d", (rem / 86400).max(1)), false))
        }
    }

    fn format_duration_clock(ms: i32) -> String {
        let secs = (ms.max(0) / 1000) as u64;
        format!("{}:{:02}", secs / 60, secs % 60)
    }

    fn filter_and_sort(
        &self,
        server: ServerId,
        list: &[CommunityClipInfoPayload],
        cx: &mut App,
    ) -> Vec<CommunityClipInfoPayload> {
        let needle = self
            .search_input
            .as_ref()
            .map(|e| e.read(cx).value().trim().to_lowercase())
            .unwrap_or_default();

        let mut out: Vec<CommunityClipInfoPayload> = list
            .iter()
            .filter(|c| {
                if let Some(sf) = self.streamer_filter
                    && c.streamer_uid != sf
                {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                let streamer = Self::resolve_member_name(server, c.streamer_uid, &c.streamer_name, cx);
                let clipper = Self::resolve_member_name(server, c.clipped_by_uid, &c.clipped_by_name, cx);
                let channel = Self::resolve_channel_name(server, &c.channel_id, cx).unwrap_or_default();
                c.title.to_lowercase().contains(&needle)
                    || c.source_app.to_lowercase().contains(&needle)
                    || streamer.to_lowercase().contains(&needle)
                    || clipper.to_lowercase().contains(&needle)
                    || channel.to_lowercase().contains(&needle)
            })
            .cloned()
            .collect();

        match self.sort {
            ClipSort::Newest => out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id))),
            ClipSort::Longest => out.sort_by(|a, b| b.duration_ms.cmp(&a.duration_ms).then(b.created_at.cmp(&a.created_at))),
            ClipSort::Largest => out.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes).then(b.created_at.cmp(&a.created_at))),
        }
        out
    }

    fn render_gallery_card(
        &mut self,
        server: ServerId,
        clip: &CommunityClipInfoPayload,
        playlist: &[CommunityClipInfoPayload],
        can_delete: bool,
        card_w: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_thumbnail(server, clip, cx);
        let thumb = self.thumbs.get(&(server, clip.id)).cloned();
        let clipped_by = Self::resolve_member_name(server, clip.clipped_by_uid, &clip.clipped_by_name, cx);
        let streamer = Self::resolve_member_name(server, clip.streamer_uid, &clip.streamer_name, cx);
        let title: SharedString = if clip.title.trim().is_empty() {
            format!("{streamer}'s stream").into()
        } else {
            clip.title.clone().into()
        };
        let dur = Self::format_duration_clock(clip.duration_ms);
        let size = clip_actions::format_clip_size(clip.size_bytes.max(0) as u64);
        let age = Self::format_date_relative(clip.created_at);
        let date_tip = Self::format_date_tooltip(clip.created_at, cx);
        let app_name = clip.source_app.trim().to_string();
        let self_clipped = clip.clipped_by_uid == clip.streamer_uid;
        let attribution: SharedString = if self_clipped {
            format!("{streamer}'s stream").into()
        } else {
            format!("{streamer}'s stream · clipped by {clipped_by}").into()
        };

        let theme = cx.theme();
        let inner_r = (theme.radius_lg - px(1.)).max(px(0.));
        let poster_h = (card_w * 9.0 / 16.0).round();
        let group: SharedString = format!("gallery-clip-card-{}", clip.id).into();
        let dl_group: SharedString = format!("gallery-clip-dl-{}", clip.id).into();
        let del_group: SharedString = format!("gallery-clip-del-{}", clip.id).into();

        let clip_for_open = clip.clone();
        let playlist_for_open = playlist.to_vec();
        let clip_for_dl = clip.clone();
        let clip_for_del = clip.clone();

        let poster = div()
            .relative()
            .w_full()
            .h(px(poster_h))
            .rounded_t(inner_r)
            .bg(theme.color_bg_darkest)
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .map(|d| {
                if let Some(image) = thumb {
                    d.child(img(image).size_full().object_fit(ObjectFit::Cover).rounded_t(inner_r))
                } else {
                    d.child(
                        Icon::new(IconName::SettingsFilm)
                            .size(px(30.))
                            .color(theme.color_text_muted.opacity(0.45)),
                    )
                }
            })
            // Subtle bottom vignette for crisp duration legibility.
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded_t(inner_r)
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(scrim::black(0.0), 0.55),
                        linear_color_stop(scrim::black(0.62), 1.0),
                    )),
            )
            // Rounded-rectangle play button revealed on card hover.
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded_t(inner_r)
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(scrim::black(0.22))
                    .opacity(0.)
                    .group_hover(group.clone(), |s| s.opacity(1.))
                    .child(
                        div()
                            .w(px(54.))
                            .h(px(36.))
                            .pl(px(2.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(theme.color_accent.opacity(0.55))
                            .bg(scrim::hud_bg())
                            .shadow(theme.shadow_float.clone())
                            .child(
                                Icon::new(IconName::ContentPlay)
                                    .size(px(16.))
                                    .color(scrim::white(0.98)),
                            ),
                    ),
            )
            // Bottom-right duration badge (clean UI sans, no monospace).
            .child(
                div()
                    .absolute()
                    .bottom_2()
                    .right_2()
                    .rounded(theme.radius_sm)
                    .bg(scrim::hud_bg())
                    .border_1()
                    .border_color(scrim::hud_border())
                    .px_1p5()
                    .py(px(1.5))
                    .child(
                        Label::new(SharedString::from(dur))
                            .font(FontRole::Meta)
                            .size(11.)
                            .weight(600.)
                            .line_height(13.)
                            .color(scrim::white(0.96)),
                    ),
            );

        let meta_line = div()
            .id(("clip-card-meta", clip.id as usize))
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_1()
            .when_some(date_tip, |d, tip| d.tooltip(title_tooltip(tip)))
            .when(!app_name.is_empty(), |d| {
                d.child(
                    Label::new(SharedString::from(app_name))
                        .font(FontRole::Meta)
                        .size(11.5)
                        .weight(500.)
                        .color(theme.color_text_secondary)
                        .truncate(),
                )
                .child(
                    Label::new("·")
                        .font(FontRole::Meta)
                        .size(11.5)
                        .color(theme.color_text_faint),
                )
            })
            .child(
                Label::new(SharedString::from(if age.is_empty() {
                    size
                } else {
                    format!("{size} · {age}")
                }))
                .font(FontRole::Meta)
                .size(11.5)
                .color(theme.color_text_faint)
                .nowrap(),
            );

        let hover_border = theme.color_accent.opacity(0.38);
        let hover_bg = theme.color_bg_light;
        let icon_hover_bg = theme.color_surface_hover;
        let err_col = theme.color_error;

        div()
            .id(("server-clip-card", clip.id as usize))
            .group(group.clone())
            .w(px(card_w))
            .flex_none()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_secondary)
            .hover(move |s| s.border_color(hover_border).bg(hover_bg))
            .cursor_pointer()
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.open_gallery_player(server, clip_for_open.clone(), playlist_for_open.clone(), cx);
            }))
            .child(poster)
            .child(
                div()
                    .p_3()
                    .flex()
                    .items_start()
                    .gap_2p5()
                    .child(
                        div()
                            .pt(px(1.))
                            .flex_none()
                            .child(UserAvatar::new(clip.streamer_uid, streamer, 28.)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .child(
                                Label::new(title)
                                    .size(13.5)
                                    .weight(600.)
                                    .line_height(18.)
                                    .color(theme.color_text_bright)
                                    .truncate(),
                            )
                            .child(
                                Label::new(attribution)
                                    .font(FontRole::Meta)
                                    .size(11.5)
                                    .line_height(15.5)
                                    .color(theme.color_text_muted)
                                    .truncate(),
                            )
                            .child(
                                div()
                                    .mt(px(3.))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(meta_line)
                                    .child(
                                        div()
                                            .flex()
                                            .flex_none()
                                            .items_center()
                                            .gap_1()
                                            .child(
                                                div()
                                                    .id(("clip-card-dl", clip.id as usize))
                                                    .group(dl_group.clone())
                                                    .size_6()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .rounded(theme.radius_sm)
                                                    .cursor_pointer()
                                                    .hover(move |s| s.bg(icon_hover_bg))
                                                    .tooltip(title_tooltip("Download MP4"))
                                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.download_gallery_clip_to_pc(server, &clip_for_dl, cx);
                                                    }))
                                                    .child(
                                                        Icon::new(IconName::ViewerDownload)
                                                            .size(px(13.))
                                                            .color(theme.color_text_muted)
                                                            .group_hover(dl_group, theme.color_text_bright),
                                                    ),
                                            )
                                            .when(can_delete, |d| {
                                                d.child(
                                                    div()
                                                        .id(("clip-card-del", clip.id as usize))
                                                        .group(del_group.clone())
                                                        .size_6()
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .rounded(theme.radius_sm)
                                                        .cursor_pointer()
                                                        .hover(move |s| s.bg(err_col.opacity(0.14)))
                                                        .tooltip(title_tooltip("Delete clip (Shift+click to skip confirmation)"))
                                                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                                        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                                            cx.stop_propagation();
                                                            this.request_delete_clip(server, clip_for_del.clone(), event, cx);
                                                        }))
                                                        .child(
                                                            Icon::new(IconName::ChatTrash)
                                                                .size(px(13.))
                                                                .color(theme.color_text_muted)
                                                                .group_hover(del_group, err_col),
                                                        ),
                                                )
                                            }),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_private_card(
        &mut self,
        server: ServerId,
        clip: &CommunityClipInfoPayload,
        card_w: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_thumbnail(server, clip, cx);
        let thumb = self.thumbs.get(&(server, clip.id)).cloned();
        let streamer = Self::resolve_member_name(server, clip.streamer_uid, &clip.streamer_name, cx);
        let title: SharedString = if clip.title.trim().is_empty() {
            format!("{streamer}'s stream").into()
        } else {
            clip.title.clone().into()
        };
        let dur = Self::format_duration_clock(clip.duration_ms);
        let size = clip_actions::format_clip_size(clip.size_bytes.max(0) as u64);
        let age = Self::format_date_relative(clip.created_at);
        let date_tip = Self::format_date_tooltip(clip.created_at, cx);
        let expiry = Self::format_expiry(clip.expires_at);
        let app_name = clip.source_app.trim().to_string();
        let is_opening = self.opening_clip_id == Some(clip.id);

        let theme = cx.theme();
        let inner_r = (theme.radius_lg - px(1.)).max(px(0.));
        let poster_h = (card_w * 9.0 / 16.0).round();
        let group: SharedString = format!("private-clip-card-{}", clip.id).into();
        let del_group: SharedString = format!("private-clip-del-{}", clip.id).into();

        let clip_for_open = clip.clone();
        let clip_for_btn = clip.clone();
        let clip_for_del = clip.clone();

        let poster = div()
            .relative()
            .w_full()
            .h(px(poster_h))
            .rounded_t(inner_r)
            .bg(theme.color_bg_darkest)
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .map(|d| {
                if let Some(image) = thumb {
                    d.child(img(image).size_full().object_fit(ObjectFit::Cover).rounded_t(inner_r))
                } else {
                    d.child(
                        Icon::new(IconName::SettingsFilm)
                            .size(px(30.))
                            .color(theme.color_text_muted.opacity(0.45)),
                    )
                }
            })
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded_t(inner_r)
                    .bg(linear_gradient(
                        180.,
                        linear_color_stop(scrim::black(0.36), 0.0),
                        linear_color_stop(scrim::black(0.62), 1.0),
                    )),
            )
            // Top-left E2EE Draft badge
            .child(
                div()
                    .absolute()
                    .top_2()
                    .left_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(theme.radius_sm)
                    .border_1()
                    .border_color(theme.color_accent.opacity(0.35))
                    .bg(scrim::hud_bg())
                    .px_2()
                    .py(px(1.5))
                    .child(Icon::new(IconName::ChatLock).size(px(10.)).color(theme.color_accent_bright))
                    .child(
                        Label::new("E2EE Draft")
                            .font(FontRole::Meta)
                            .size(10.5)
                            .weight(600.)
                            .line_height(13.)
                            .color(theme.color_accent_bright),
                    ),
            )
            // Top-right expiry pill (amber when < 24h)
            .when_some(expiry, |d, (exp, urgent)| {
                d.child(
                    div()
                        .absolute()
                        .top_2()
                        .right_2()
                        .rounded(theme.radius_sm)
                        .border_1()
                        .border_color(if urgent {
                            theme.color_warning.opacity(0.5)
                        } else {
                            scrim::hud_border()
                        })
                        .bg(if urgent {
                            theme.color_warning.opacity(0.18)
                        } else {
                            scrim::hud_bg()
                        })
                        .px_1p5()
                        .py(px(1.5))
                        .child(
                            Label::new(SharedString::from(exp))
                                .font(FontRole::Meta)
                                .size(10.5)
                                .weight(600.)
                                .line_height(13.)
                                .color(if urgent {
                                    theme.color_warning
                                } else {
                                    scrim::white(0.84)
                                }),
                        ),
                )
            })
            // Hover "Open in Clip Studio" rounded-rectangle button (or Decrypting spinner scrim)
            .map(|d| {
                if is_opening {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded_t(inner_r)
                            .bg(scrim::black(0.58))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .rounded(theme.radius_md)
                                    .border_1()
                                    .border_color(scrim::hud_border())
                                    .bg(scrim::hud_bg())
                                    .px_3()
                                    .py_1p5()
                                    .child(Spinner::new().size(px(14.)).color(theme.color_accent))
                                    .child(
                                        Label::new("Decrypting…")
                                            .font(FontRole::Meta)
                                            .size(12.)
                                            .weight(600.)
                                            .color(theme.color_text_bright),
                                    ),
                            ),
                    )
                } else {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded_t(inner_r)
                            .flex()
                            .items_center()
                            .justify_center()
                            .bg(scrim::black(0.28))
                            .opacity(0.)
                            .group_hover(group.clone(), |s| s.opacity(1.))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .rounded(theme.radius_lg)
                                    .bg(theme.color_accent)
                                    .px_3()
                                    .py_1p5()
                                    .shadow(theme.shadow_float.clone())
                                    .child(
                                        Icon::new(IconName::SettingsSliders)
                                            .size(px(13.))
                                            .color(theme.color_on_accent),
                                    )
                                    .child(
                                        Label::new("Open in Clip Studio")
                                            .size(12.)
                                            .weight(600.)
                                            .color(theme.color_on_accent),
                                    ),
                            ),
                    )
                }
            })
            // Bottom-right duration badge
            .child(
                div()
                    .absolute()
                    .bottom_2()
                    .right_2()
                    .rounded(theme.radius_sm)
                    .bg(scrim::hud_bg())
                    .border_1()
                    .border_color(scrim::hud_border())
                    .px_1p5()
                    .py(px(1.5))
                    .child(
                        Label::new(SharedString::from(dur))
                            .font(FontRole::Meta)
                            .size(11.)
                            .weight(600.)
                            .line_height(13.)
                            .color(scrim::white(0.96)),
                    ),
            );

        let hover_border = theme.color_accent.opacity(0.38);
        let hover_bg = theme.color_bg_light;
        let accent_soft = theme.color_accent_soft;
        let accent_mid = theme.color_accent_mid;
        let err_col = theme.color_error;

        div()
            .id(("private-clip-card", clip.id as usize))
            .group(group.clone())
            .w(px(card_w))
            .flex_none()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_secondary)
            .when(!is_opening, |d| {
                d.hover(move |s| s.border_color(hover_border).bg(hover_bg)).cursor_pointer()
            })
            .overflow_hidden()
            .flex()
            .flex_col()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.open_private_clip(server, clip_for_open.clone(), cx);
            }))
            .child(poster)
            .child(
                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap_2p5()
                            .child(
                                div()
                                    .pt(px(1.))
                                    .flex_none()
                                    .child(UserAvatar::new(clip.streamer_uid, streamer, 28.)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        Label::new(title)
                                            .size(13.5)
                                            .weight(600.)
                                            .line_height(18.)
                                            .color(theme.color_text_bright)
                                            .truncate(),
                                    )
                                    .child(
                                        div()
                                            .id(("private-clip-meta", clip.id as usize))
                                            .flex()
                                            .items_center()
                                            .gap_1()
                                            .min_w_0()
                                            .when_some(date_tip, |d, tip| d.tooltip(title_tooltip(tip)))
                                            .when(!app_name.is_empty(), |d| {
                                                d.child(
                                                    Label::new(SharedString::from(app_name))
                                                        .font(FontRole::Meta)
                                                        .size(11.5)
                                                        .weight(500.)
                                                        .color(theme.color_text_secondary)
                                                        .truncate(),
                                                )
                                                .child(
                                                    Label::new("·")
                                                        .font(FontRole::Meta)
                                                        .size(11.5)
                                                        .color(theme.color_text_faint),
                                                )
                                            })
                                            .child(
                                                Label::new(SharedString::from(if age.is_empty() {
                                                    size
                                                } else {
                                                    format!("{size} · {age}")
                                                }))
                                                .font(FontRole::Meta)
                                                .size(11.5)
                                                .color(theme.color_text_muted)
                                                .nowrap(),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .pt_2()
                            .border_t_1()
                            .border_color(theme.color_border_divider)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .id(("private-clip-open-btn", clip.id as usize))
                                    .rounded(theme.radius_sm)
                                    .border_1()
                                    .border_color(theme.color_accent.opacity(0.32))
                                    .bg(accent_soft)
                                    .px_2p5()
                                    .py_1()
                                    .when(!is_opening, |d| {
                                        d.cursor_pointer().hover(move |s| s.bg(accent_mid))
                                    })
                                    .when(is_opening, |d| d.opacity(0.55))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.open_private_clip(server, clip_for_btn.clone(), cx);
                                    }))
                                    .child(
                                        Label::new(if is_opening { "Decrypting…" } else { "Trim & Publish" })
                                            .size(12.)
                                            .weight(600.)
                                            .color(theme.color_accent_bright),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("private-clip-del-btn", clip.id as usize))
                                    .group(del_group.clone())
                                    .size_6()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(theme.radius_sm)
                                    .cursor_pointer()
                                    .hover(move |s| s.bg(err_col.opacity(0.14)))
                                    .tooltip(title_tooltip("Delete private draft (Shift+click to skip confirmation)"))
                                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                                    .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.request_delete_clip(server, clip_for_del.clone(), event, cx);
                                    }))
                                    .child(
                                        Icon::new(IconName::ChatTrash)
                                            .size(px(13.))
                                            .color(theme.color_text_muted)
                                            .group_hover(del_group, err_col),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_mod_row(
        &self,
        server: ServerId,
        clip: &CommunityClipInfoPayload,
        index: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let clipped_by = Self::resolve_member_name(server, clip.clipped_by_uid, &clip.clipped_by_name, cx);
        let streamer = Self::resolve_member_name(server, clip.streamer_uid, &clip.streamer_name, cx);
        let channel = Self::resolve_channel_name(server, &clip.channel_id, cx);
        let dur = Self::format_duration_clock(clip.duration_ms);
        let size = clip_actions::format_clip_size(clip.size_bytes.max(0) as u64);
        let age = Self::format_date_relative(clip.created_at);
        let (expiry_label, expiry_urgent) =
            Self::format_expiry(clip.expires_at).unwrap_or_else(|| ("No expiry".into(), false));
        let clip_for_del = clip.clone();

        let theme = cx.theme();
        let row_hover = theme.color_row_hover;
        let err_col = theme.color_error;
        let del_group: SharedString = format!("mod-clip-del-{}", clip.id).into();

        div()
            .id(("mod-clip-row", clip.id as usize))
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .py_2p5()
            .when(index > 0, |d| d.border_t_1().border_color(theme.color_border_divider))
            .hover(move |s| s.bg(row_hover))
            // Col 1: Clipped By (flex 4)
            .child(
                div()
                    .flex_1()
                    .min_w(px(160.))
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(UserAvatar::new(clip.clipped_by_uid, clipped_by.clone(), 24.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(
                                Label::new(clipped_by)
                                    .size(12.5)
                                    .weight(500.)
                                    .color(theme.color_text_primary)
                                    .truncate(),
                            )
                            .child(
                                Label::new(SharedString::from(if age.is_empty() {
                                    "Encrypted".to_string()
                                } else {
                                    format!("Encrypted · {age}")
                                }))
                                .font(FontRole::Meta)
                                .size(11.)
                                .color(theme.color_text_faint)
                                .truncate(),
                            ),
                    ),
            )
            // Col 2: Stream & Channel (flex 3)
            .child(
                div()
                    .w(px(200.))
                    .flex_none()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        Label::new(SharedString::from(format!("{streamer}'s stream")))
                            .size(12.5)
                            .color(theme.color_text_secondary)
                            .truncate(),
                    )
                    .when_some(channel, |d, ch| {
                        d.child(
                            Label::new(ch)
                                .font(FontRole::Meta)
                                .size(11.)
                                .color(theme.color_text_muted)
                                .truncate(),
                        )
                    }),
            )
            // Col 3: Size · Length
            .child(
                div()
                    .w(px(130.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(
                        Label::new(SharedString::from(format!("{size} · {dur}")))
                            .font(FontRole::Meta)
                            .size(12.)
                            .color(theme.color_text_primary)
                            .nowrap(),
                    ),
            )
            // Col 4: Expiry
            .child(
                div()
                    .w(px(110.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(
                        Label::new(SharedString::from(expiry_label))
                            .font(FontRole::Meta)
                            .size(11.5)
                            .color(if expiry_urgent {
                                theme.color_warning
                            } else {
                                theme.color_text_muted
                            })
                            .nowrap(),
                    ),
            )
            // Col 5: Delete icon button
            .child(
                div()
                    .w(px(40.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .id(("mod-clip-del", clip.id as usize))
                            .group(del_group.clone())
                            .size_7()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_sm)
                            .cursor_pointer()
                            .hover(move |s| s.bg(err_col.opacity(0.14)))
                            .tooltip(title_tooltip("Delete private clip (audited · Shift+click to skip confirmation)"))
                            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                this.request_delete_clip(server, clip_for_del.clone(), event, cx);
                            }))
                            .child(
                                Icon::new(IconName::ChatTrash)
                                    .size(px(14.))
                                    .color(theme.color_text_muted)
                                    .group_hover(del_group, err_col),
                            ),
                    ),
            )
            .into_any_element()
    }

    fn render_gallery_player_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let gp = self.gallery_player.as_ref()?;
        let server = gp.server;
        let clipped_by = Self::resolve_member_name(server, gp.clip.clipped_by_uid, &gp.clip.clipped_by_name, cx);
        let streamer = Self::resolve_member_name(server, gp.clip.streamer_uid, &gp.clip.streamer_name, cx);
        let channel_name = Self::resolve_channel_name(server, &gp.clip.channel_id, cx);
        let title: SharedString = if gp.clip.title.trim().is_empty() {
            format!("{streamer}'s stream").into()
        } else {
            gp.clip.title.clone().into()
        };

        let mut sub_parts: Vec<String> = vec![format!("{streamer}'s stream")];
        if !gp.clip.source_app.trim().is_empty() {
            sub_parts.push(gp.clip.source_app.trim().to_string());
        }
        if gp.clip.clipped_by_uid != gp.clip.streamer_uid {
            sub_parts.push(format!("Clipped by {clipped_by}"));
        }
        if let Some(ch) = channel_name {
            sub_parts.push(ch.to_string());
        }
        let age = Self::format_date_relative(gp.clip.created_at);
        if !age.is_empty() {
            sub_parts.push(age);
        }
        let subtitle: SharedString = sub_parts.join(" · ").into();

        let me = Model::global(cx).auth.read(cx).uid;
        let can_manage = Model::global(cx).has_permission(server, perm::MANAGE_CLIPS, cx);
        let can_delete = gp.clip.clipped_by_uid == me || can_manage;

        let clip_clone = gp.clip.clone();
        let playlist_len = gp.playlist.len();
        let playlist_pos = gp
            .playlist
            .iter()
            .position(|c| c.id == gp.clip.id)
            .map(|i| i + 1)
            .unwrap_or(1);
        let has_nav = playlist_len > 1;
        let cached_thumb = self.thumbs.get(&(server, gp.clip.id)).cloned();

        let fullscreen = gp.fullscreen;
        let playing = Self::gallery_playing(gp);
        let wanted = Self::gallery_controls_visible(gp);
        let shown = motion::transition_flag(
            window,
            cx,
            (
                if fullscreen { "gallery-controls-full" } else { "gallery-controls" },
                gp.clip.id as u64,
            ),
            wanted,
            GALLERY_FADE,
        );

        let theme = cx.theme();
        let (volume, muted) = Self::gallery_video_volume(cx);
        let shown_volume = if muted { 0.0f32 } else { volume as f32 };
        let (position_us, duration_us) = match &gp.player {
            Some(p) => {
                let dur = p.status().duration.max((gp.clip.duration_ms.max(0) as i64) * 1000);
                (p.position().max(0), dur)
            }
            None => (0, (gp.clip.duration_ms.max(0) as i64) * 1000),
        };
        let progress = if duration_us > 0 {
            (position_us as f32 / duration_us as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let elapsed_str = format_clock_us(position_us);
        let total_str = format!("/ {}", format_clock_us(duration_us));

        // Technical readout (resolution + file size) lives on the player's bottom bar.
        let mut tech_parts: Vec<String> = Vec::new();
        if gp.clip.width > 0 && gp.clip.height > 0 {
            tech_parts.push(scrim::format_resolution(gp.clip.width, gp.clip.height));
        }
        if gp.clip.size_bytes > 0 {
            tech_parts.push(clip_actions::format_clip_size(gp.clip.size_bytes as u64));
        }
        let tech_readout: Option<SharedString> =
            (!tech_parts.is_empty()).then(|| tech_parts.join(" · ").into());

        let pill_bg = scrim::hud_bg();
        let pill_border = scrim::hud_border();
        let hover_pill_bg = theme.color_surface_active.opacity(0.92);
        let hover_pill_border = theme.color_accent.opacity(0.45);
        let inset = if fullscreen { 16.0 } else { 14.0 };
        let slide = px(GALLERY_SLIDE * (1.0 - shown));
        let focus = gp.focus.clone();
        let entity = cx.entity().clone();

        let picture = gp.player.as_ref().and_then(|p| {
            p.viewer().map(|viewer| {
                div()
                    .absolute()
                    .inset_0()
                    .child(VideoView::new(viewer).fit(Fit::Contain).backdrop(gpui::black()))
            })
        });

        // Adaptive modal size capped cleanly inside the viewport.
        let vp = window.viewport_size();
        let stage_w = (f32::from(vp.width) - 80.).clamp(560., 1040.);
        let stage_h = ((stage_w * 9.0 / 16.0).min(f32::from(vp.height) - 96.)).max(320.);

        let mut stage = div()
            .id(("gallery-media-stage", gp.clip.id as u64))
            .track_focus(&focus)
            .relative()
            .occlude()
            .overflow_hidden()
            .bg(gpui::black())
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(fullscreen, |d| d.size_full())
            .when(!fullscreen, |d| {
                d.w(px(stage_w))
                    .h(px(stage_h))
                    .max_w_full()
                    .rounded(theme.radius_xl)
                    .border_1()
                    .border_color(theme.color_border)
                    .shadow(theme.shadow_modal.clone())
            })
            .children(picture)
            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                window.focus(&focus, cx);
                cx.stop_propagation();
            })
            .on_mouse_move(cx.listener(|this, _, _, cx| this.gallery_poke(cx)))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| this.gallery_set_hover(*hovered, cx)))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if this.gallery_key_down(event, window, cx) {
                    cx.stop_propagation();
                }
            }));

        if gp.loading {
            stage = stage
                .when_some(cached_thumb, |d, thumb| {
                    d.child(
                        div()
                            .absolute()
                            .inset_0()
                            .child(img(thumb).size_full().object_fit(ObjectFit::Contain))
                            .child(div().absolute().inset_0().bg(scrim::black(0.55))),
                    )
                })
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded(theme.radius_md)
                        .border_1()
                        .border_color(pill_border)
                        .bg(pill_bg)
                        .px_3p5()
                        .py_2()
                        .child(Spinner::new().size(px(16.)).color(theme.color_accent))
                        .child(
                            Label::new("Loading clip…")
                                .size(13.)
                                .weight(500.)
                                .color(theme.color_text_bright),
                        ),
                );
        } else if let Some(err) = &gp.error {
            let retry_clip = clip_clone.clone();
            let retry_playlist = gp.playlist.clone();
            stage = stage
                .child(
                    div()
                        .relative()
                        .max_w(gpui::relative(0.85))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .child(Label::new(err.clone()).size(13.).color(theme.color_text_secondary))
                        .child(Label::new("Click to try again").size(12.).color(theme.color_text_muted)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_gallery_player(server, retry_clip.clone(), retry_playlist.clone(), cx);
                }));
        } else {
            stage = stage.on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                this.gallery_stage_click(event, window, cx);
            }));
        }

        if shown > 0.0 {
            // Top-left floating clip title + avatar + attribution capsule.
            stage = stage.child(
                div()
                    .id("gallery-player-title")
                    .absolute()
                    .left(px(inset))
                    .top(px(inset) - slide)
                    .max_w(gpui::relative(0.68))
                    .px(px(11.))
                    .py(px(7.))
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(pill_border)
                    .bg(pill_bg)
                    .opacity(shown)
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(UserAvatar::new(gp.clip.streamer_uid, streamer, 26.))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(1.))
                            .child(
                                Label::new(title)
                                    .size(13.)
                                    .weight(600.)
                                    .line_height(16.)
                                    .color(theme.color_text_bright)
                                    .truncate(),
                            )
                            .child(
                                Label::new(subtitle)
                                    .font(FontRole::Meta)
                                    .size(11.)
                                    .line_height(14.)
                                    .color(theme.color_text_secondary)
                                    .truncate(),
                            ),
                    ),
            );

            // Top-right floating Download, Delete (if permitted), & Close pills.
            let pill_size = if fullscreen { 36.0 } else { 32.0 };
            let pill_icon = if fullscreen { 15.0 } else { 14.0 };
            let dl_clip = clip_clone.clone();
            let del_clip = clip_clone.clone();
            let err_col = theme.color_error;
            stage = stage.child(
                div()
                    .id("gallery-player-top-actions")
                    .absolute()
                    .right(px(inset))
                    .top(px(inset) - slide)
                    .opacity(shown)
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .id("gallery-player-dl")
                            .size(px(pill_size))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_md)
                            .border_1()
                            .border_color(pill_border)
                            .bg(pill_bg)
                            .hover(move |s| s.bg(hover_pill_bg).border_color(hover_pill_border))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Download MP4"))
                            .child(
                                Icon::new(IconName::ViewerDownload)
                                    .size(px(pill_icon))
                                    .color(theme.color_text_primary),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                cx.stop_propagation();
                                this.download_gallery_clip_to_pc(server, &dl_clip, cx);
                            })),
                    )
                    .when(can_delete, |d| {
                        d.child(
                            div()
                                .id("gallery-player-del")
                                .size(px(pill_size))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .border_1()
                                .border_color(pill_border)
                                .bg(pill_bg)
                                .hover(move |s| s.bg(err_col.opacity(0.22)).border_color(err_col.opacity(0.5)))
                                .cursor_pointer()
                                .tooltip(title_tooltip("Delete clip (Shift+click to skip confirmation)"))
                                .child(
                                    Icon::new(IconName::ChatTrash)
                                        .size(px(pill_icon))
                                        .color(theme.color_text_primary),
                                )
                                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.close_gallery_player(window, cx);
                                    this.request_delete_clip(server, del_clip.clone(), event, cx);
                                })),
                        )
                    })
                    .child(
                        div()
                            .id("gallery-player-close")
                            .size(px(pill_size))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_md)
                            .border_1()
                            .border_color(pill_border)
                            .bg(pill_bg)
                            .hover(move |s| s.bg(hover_pill_bg).border_color(hover_pill_border))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Close (Esc)"))
                            .child(
                                Icon::new(IconName::Close)
                                    .size(px(pill_icon))
                                    .color(theme.color_text_primary),
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_gallery_player(window, cx);
                            })),
                    ),
            );

            // Prev / Next rounded-rectangle clip navigation buttons.
            if has_nav {
                stage = stage
                    .child(
                        div()
                            .id("gallery-player-prev")
                            .absolute()
                            .left(px(inset))
                            .top(gpui::relative(0.5))
                            .mt(px(-24.))
                            .w(px(36.))
                            .h(px(48.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(pill_border)
                            .bg(pill_bg)
                            .opacity(shown)
                            .hover(move |s| s.bg(hover_pill_bg).border_color(hover_pill_border))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Previous clip (Shift+←)"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.gallery_step(-1, cx);
                            }))
                            .child(
                                Icon::new(IconName::ViewerChevronLeft)
                                    .size(px(18.))
                                    .color(theme.color_text_bright),
                            ),
                    )
                    .child(
                        div()
                            .id("gallery-player-next")
                            .absolute()
                            .right(px(inset))
                            .top(gpui::relative(0.5))
                            .mt(px(-24.))
                            .w(px(36.))
                            .h(px(48.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(theme.radius_lg)
                            .border_1()
                            .border_color(pill_border)
                            .bg(pill_bg)
                            .opacity(shown)
                            .hover(move |s| s.bg(hover_pill_bg).border_color(hover_pill_border))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Next clip (Shift+→)"))
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|this, _, _, cx| {
                                cx.stop_propagation();
                                this.gallery_step(1, cx);
                            }))
                            .child(
                                Icon::new(IconName::ViewerChevronRight)
                                    .size(px(18.))
                                    .color(theme.color_text_bright),
                            ),
                    );
            }

            // Centered rounded-rectangle translucent play badge when paused.
            if !gp.loading && gp.error.is_none() && !playing {
                stage = stage.child(
                    div()
                        .relative()
                        .w(px(56.))
                        .h(px(40.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .pl(px(2.))
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(scrim::white(0.18))
                        .bg(pill_bg)
                        .opacity(shown)
                        .child(
                            Icon::new(IconName::ContentPlay)
                                .size(px(18.))
                                .color(theme.color_text_bright),
                        ),
                );
            }

            // Bottom Floating Cinema Dock (scrub bar + play/pause + clock + index + res/size + volume + fullscreen).
            if !gp.loading && gp.error.is_none() {
                let seek_entity = entity.clone();
                let seek_track = gallery_track(
                    GalleryDrag::Seek,
                    entity.clone(),
                    Rc::new(move |ratio, _, cx| {
                        seek_entity.update(cx, |this, cx| {
                            if let Some(gp) = this.gallery_player.as_ref()
                                && let Some(p) = gp.player.as_ref()
                            {
                                let dur = p
                                    .status()
                                    .duration
                                    .max((gp.clip.duration_ms.max(0) as i64) * 1000);
                                this.gallery_seek((ratio as f64 * dur as f64) as i64, cx);
                            }
                        });
                    }),
                    None,
                );
                let vol_track = gallery_track(
                    GalleryDrag::Volume,
                    entity.clone(),
                    Rc::new(|ratio, _, cx| Self::set_gallery_video_volume(ratio as f64, cx)),
                    Some(Rc::new(|up, _, cx| {
                        let (vol, muted) = Self::gallery_video_volume(cx);
                        let cur = if muted { 0.0 } else { vol };
                        Self::set_gallery_video_volume(cur + if up { 0.05 } else { -0.05 }, cx);
                    })),
                );

                let btn_size = if fullscreen { 32.0 } else { 28.0 };
                let btn_icon = if fullscreen { 15.0 } else { 14.0 };
                let dock_btn = |id: &'static str,
                                icon: IconName,
                                tip: &'static str,
                                color: gpui::Hsla,
                                on_click: Box<dyn Fn(&mut Window, &mut App)>| {
                    div()
                        .id(id)
                        .size(px(btn_size))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_md)
                        .cursor_pointer()
                        .hover(|s| s.bg(scrim::white(0.11)))
                        .tooltip(title_tooltip(tip))
                        .child(Icon::new(icon).size(px(btn_icon)).color(color))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(move |_, window, cx| {
                            cx.stop_propagation();
                            on_click(window, cx);
                        })
                };

                let toggle_ent = entity.clone();
                let full_ent = entity.clone();
                let dock = div()
                    .id("gallery-controls-dock")
                    .absolute()
                    .left(px(inset))
                    .right(px(inset))
                    .bottom(px(inset) - slide)
                    .opacity(shown)
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .px(px(12.))
                    .pt(px(8.))
                    .pb(px(6.))
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(pill_border)
                    .bg(pill_bg)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        gallery_bar(progress, theme.color_accent, "gallery-seek-bar", theme.color_text_bright)
                            .child(seek_track),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(dock_btn(
                                "gallery-play",
                                if playing { IconName::ContentPause } else { IconName::ContentPlay },
                                if playing { "Pause (Space)" } else { "Play (Space)" },
                                theme.color_text_bright,
                                Box::new(move |_, cx| {
                                    toggle_ent.update(cx, |this, cx| this.gallery_toggle_play(cx));
                                }),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .pl(px(2.))
                                    .child(
                                        Label::new(SharedString::from(elapsed_str))
                                            .font(FontRole::Meta)
                                            .size(12.)
                                            .weight(500.)
                                            .color(theme.color_text_primary),
                                    )
                                    .child(
                                        Label::new(SharedString::from(total_str))
                                            .font(FontRole::Meta)
                                            .size(12.)
                                            .color(theme.color_text_muted),
                                    ),
                            )
                            .when(has_nav, |d| {
                                d.child(
                                    div()
                                        .ml_1p5()
                                        .rounded(theme.radius_sm)
                                        .bg(scrim::white(0.08))
                                        .px_1p5()
                                        .py(px(1.))
                                        .child(
                                            Label::new(SharedString::from(format!(
                                                "{playlist_pos} / {playlist_len}"
                                            )))
                                            .font(FontRole::Meta)
                                            .size(11.)
                                            .color(theme.color_text_secondary),
                                        ),
                                )
                            })
                            .child(
                                div()
                                    .ml_auto()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.))
                                    .when_some(tech_readout, |d, tech| {
                                        d.child(
                                            Label::new(tech)
                                                .font(FontRole::Meta)
                                                .size(11.5)
                                                .color(theme.color_text_muted)
                                                .nowrap(),
                                        )
                                        .child(scrim::hud_divider())
                                    })
                                    .child(dock_btn(
                                        "gallery-mute",
                                        if muted { IconName::ContentVolumeMuted } else { IconName::ContentVolume },
                                        if muted { "Unmute (M)" } else { "Mute (M)" },
                                        if muted { theme.color_text_muted } else { theme.color_text_primary },
                                        Box::new(|_, cx| Self::toggle_gallery_video_mute(cx)),
                                    ))
                                    .child(
                                        gallery_bar(
                                            shown_volume,
                                            theme.color_text_primary,
                                            "gallery-volume-bar",
                                            theme.color_text_bright,
                                        )
                                        .w(px(68.))
                                        .mr(px(2.))
                                        .child(vol_track),
                                    ),
                            )
                            .child(dock_btn(
                                "gallery-fullscreen",
                                IconName::StageExpand,
                                if fullscreen { "Exit fullscreen (Esc)" } else { "Fullscreen (F)" },
                                theme.color_text_primary,
                                Box::new(move |window, cx| {
                                    full_ent.update(cx, |this, cx| {
                                        let on = this.gallery_player.as_ref().is_some_and(|g| !g.fullscreen);
                                        this.gallery_set_fullscreen(on, window, cx);
                                    });
                                }),
                            )),
                    );
                stage = stage.child(dock);
            }
        }

        if fullscreen {
            let full = div()
                .id("gallery-clip-fullscreen-layer")
                .occlude()
                .w(vp.width)
                .h(vp.height)
                .bg(gpui::black())
                .child(stage);
            return Some(
                decibell_ui::layer(
                    decibell_ui::popover::MODAL_PRIORITY,
                    decibell_ui::Placed::new(decibell_ui::Placement::At(gpui::point(px(0.), px(0.))))
                        .child(full),
                )
                .into_any_element(),
            );
        }

        Some(
            Modal::new("gallery-clip-player-modal", true)
                .padding(24., 24.)
                .on_close(cx.listener(|this, _: &CloseRequest, window, cx| {
                    this.close_gallery_player(window, cx);
                }))
                .child(stage)
                .into_any_element(),
        )
    }

    fn compute_card_width(&self, window: &Window) -> f32 {
        let avail = match self.grid_width.get() {
            w if w > 120. => w,
            _ => (f32::from(window.viewport_size().width) - 280. - 48.).max(CARD_MIN_W),
        };
        let cols = (((avail + CARD_GAP) / (CARD_MIN_W + CARD_GAP)).floor() as usize).max(1);
        ((avail - CARD_GAP * (cols - 1) as f32) / cols as f32).floor().max(240.)
    }

    fn render_skeleton_grid(&self, card_w: f32, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let poster_h = (card_w * 9.0 / 16.0).round();
        let inner_r = (theme.radius_lg - px(1.)).max(px(0.));
        div()
            .flex()
            .flex_wrap()
            .gap(px(CARD_GAP))
            .children((0usize..6).map(|i| {
                div()
                    .id(("clip-skeleton", i))
                    .w(px(card_w))
                    .flex_none()
                    .rounded(theme.radius_lg)
                    .border_1()
                    .border_color(theme.color_border_divider)
                    .bg(theme.color_bg_secondary)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(div().w_full().h(px(poster_h)).rounded_t(inner_r).bg(theme.color_bg_light))
                    .child(
                        div()
                            .p_3()
                            .flex()
                            .items_start()
                            .gap_2p5()
                            .child(div().size_7().rounded(theme.radius_md).bg(theme.color_bg_lighter))
                            .child(
                                div()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(div().h_3p5().w(gpui::relative(0.75)).rounded(theme.radius_sm).bg(theme.color_bg_lighter))
                                    .child(div().h_2p5().w(gpui::relative(0.5)).rounded(theme.radius_sm).bg(theme.color_bg_light)),
                            ),
                    )
            }))
            .into_any_element()
    }
}

fn format_clock_us(micros: i64) -> String {
    let seconds = (micros.max(0) / 1_000_000) as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn gallery_bar(
    ratio: f32,
    fill_color: gpui::Hsla,
    group: &'static str,
    thumb_color: gpui::Hsla,
) -> gpui::Div {
    let r = ratio.clamp(0.0, 1.0);
    div()
        .group(group)
        .relative()
        .h(px(14.))
        .flex()
        .items_center()
        .child(
            div()
                .absolute()
                .left_0()
                .right_0()
                .h(px(3.))
                .rounded_full()
                .bg(scrim::white(0.14)),
        )
        .child(
            div()
                .absolute()
                .left_0()
                .h(px(3.))
                .w(gpui::relative(r))
                .rounded_full()
                .bg(fill_color),
        )
        .child(
            div()
                .absolute()
                .left(gpui::relative(r))
                .ml(px(-5.))
                .size(px(10.))
                .rounded_full()
                .bg(thumb_color)
                .border_1()
                .border_color(scrim::hud_bg())
                .opacity(0.)
                .group_hover(group, |s| s.opacity(1.)),
        )
}

fn gallery_track(
    kind: GalleryDrag,
    entity: Entity<ServerClipsPane>,
    on_ratio: Rc<dyn Fn(f32, &mut Window, &mut App)>,
    on_wheel: Option<Rc<dyn Fn(bool, &mut Window, &mut App)>>,
) -> impl IntoElement {
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            window.set_cursor_style(gpui::CursorStyle::PointingHand, &hitbox);
            let ratio = move |x: Pixels| ((x - bounds.left()) / bounds.size.width).clamp(0.0, 1.0);
            {
                let (entity, hitbox, on_ratio) = (entity.clone(), hitbox.clone(), on_ratio.clone());
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble
                        || event.button != MouseButton::Left
                        || !hitbox.is_hovered(window)
                    {
                        return;
                    }
                    entity.update(cx, |this, cx| {
                        if let Some(gp) = this.gallery_player.as_mut() {
                            gp.drag = Some(kind);
                            gp.idle = false;
                            this.sync_gallery_timers(cx);
                        }
                    });
                    window.capture_pointer(hitbox.id);
                    on_ratio(ratio(event.position.x), window, cx);
                    cx.stop_propagation();
                });
            }
            {
                let (entity, on_ratio) = (entity.clone(), on_ratio.clone());
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                    let dragging = entity
                        .read(cx)
                        .gallery_player
                        .as_ref()
                        .is_some_and(|gp| gp.drag == Some(kind));
                    if phase == DispatchPhase::Bubble && dragging {
                        on_ratio(ratio(event.position.x), window, cx);
                    }
                });
            }
            {
                let entity = entity.clone();
                window.on_mouse_event(move |_: &MouseUpEvent, phase, window, cx| {
                    let dragging = entity
                        .read(cx)
                        .gallery_player
                        .as_ref()
                        .is_some_and(|gp| gp.drag == Some(kind));
                    if phase != DispatchPhase::Bubble || !dragging {
                        return;
                    }
                    window.release_pointer();
                    entity.update(cx, |this, cx| {
                        if let Some(gp) = this.gallery_player.as_mut() {
                            gp.drag = None;
                            this.sync_gallery_timers(cx);
                        }
                        cx.notify();
                    });
                });
            }
            if let Some(on_wheel) = on_wheel.clone() {
                let hitbox = hitbox.clone();
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || !hitbox.should_handle_scroll(window) {
                        return;
                    }
                    let delta = event.delta.pixel_delta(px(20.)).y;
                    if delta == px(0.) {
                        return;
                    }
                    cx.stop_propagation();
                    on_wheel(delta > px(0.), window, cx);
                });
            }
        },
    )
    .absolute()
    .inset_0()
}

/// FriendsPage-style flat header filter tab with compact count badge.
fn header_tab_pill(
    id: &'static str,
    label: &'static str,
    icon: Option<IconName>,
    count: usize,
    active: bool,
    cx: &App,
) -> gpui::Stateful<gpui::Div> {
    let t = cx.theme();
    let fg = if active { t.color_accent_bright } else { t.color_text_muted };
    let hover_bg = t.color_surface_hover;
    let hover_fg = t.color_text_primary;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap_1p5()
        .rounded(t.radius_sm)
        .px_2p5()
        .py(px(5.))
        .cursor_pointer()
        .when(active, |d| d.bg(t.color_accent_soft))
        .when(!active, |d| d.hover(move |s| s.bg(hover_bg).text_color(hover_fg)))
        .text_color(fg)
        .when_some(icon, |d, ic| d.child(Icon::new(ic).size(px(12.5)).color(fg)))
        .child(
            Label::new(label)
                .font(FontRole::Channel)
                .size(13.)
                .weight(if active { 600. } else { 500. }),
        )
        .child(
            div()
                .rounded(t.radius_sm)
                .bg(if active { t.color_accent_mid } else { t.color_bg_lighter })
                .px_1p5()
                .child(
                    Label::new(SharedString::from(Regional::get().group(count as u64)))
                        .font(FontRole::Meta)
                        .size(11.)
                        .weight(500.)
                        .color(if active { t.color_accent_bright } else { t.color_text_muted }),
                ),
        )
}

impl Render for ServerClipsPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let (nav_server, nav_tab) = {
            let nav = model.nav.read(cx);
            (nav.active_server, nav.clips_tab)
        };
        if nav_server != self.active_server {
            self.bind_server(nav_server, cx);
        }
        if nav_tab != self.tab {
            self.tab = nav_tab;
            self.streamer_filter = None;
        }

        if self.search_input.is_none() {
            let input = cx.new(|cx| {
                InputState::single_line(window, cx)
                    .placeholder("Search clips by title, game/app, streamer, or clipper…")
            });
            let sub = cx.subscribe(&input, |_, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::Change | InputEvent::Focus | InputEvent::Blur) {
                    cx.notify();
                }
            });
            self.search_input = Some(input);
            self._search_sub = Some(sub);
        }

        let (
            bg_primary,
            bg_secondary,
            bg_light,
            bg_lighter,
            border,
            border_divider,
            surface_hover,
            accent,
            accent_bright,
            accent_soft,
            success,
            text_bright,
            text_primary,
            text_secondary,
            text_muted,
            radius_sm,
            radius_md,
            radius_lg,
            shadow_ring,
        ) = {
            let t = cx.theme();
            (
                t.color_bg_primary,
                t.color_bg_secondary,
                t.color_bg_light,
                t.color_bg_lighter,
                t.color_border,
                t.color_border_divider,
                t.color_surface_hover,
                t.color_accent,
                t.color_accent_bright,
                t.color_accent_soft,
                t.color_success,
                t.color_text_bright,
                t.color_text_primary,
                t.color_text_secondary,
                t.color_text_muted,
                t.radius_sm,
                t.radius_md,
                t.radius_lg,
                t.shadow_ring.clone(),
            )
        };

        let Some(server) = self.active_server else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .bg(bg_primary)
                .child(Label::new("Select a server to view clips.").size(13.).color(text_muted));
        };

        let me = model.auth.read(cx).uid;
        let can_view_gallery = model.has_permission(server, perm::VIEW_CLIPS_GALLERY, cx);
        let can_manage_clips = model.has_permission(server, perm::MANAGE_CLIPS, cx);
        let can_manage_server = model.has_permission(server, perm::MANAGE_SERVER, cx);

        if self.tab == ClipsTab::Gallery && !can_view_gallery {
            self.tab = ClipsTab::MyClips;
        }
        if self.tab == ClipsTab::Moderation && !can_manage_clips {
            self.tab = if can_view_gallery { ClipsTab::Gallery } else { ClipsTab::MyClips };
        }

        let (my_clips, gallery_clips, unshared_clips, clip_cfg, loaded) = model
            .community(server, cx)
            .map(|c| {
                let cl = c.clips.read(cx);
                (
                    cl.my_clips.clone(),
                    cl.gallery_clips.clone(),
                    cl.unshared_clips.clone(),
                    cl.config.clone(),
                    cl.loaded,
                )
            })
            .unwrap_or_default();

        // ── Header (48 px, FriendsPage-style flat tabs + quiet DVR pill + icon refresh) ───────
        let (dvr_label, dvr_color) = match clip_cfg.dvr_mode {
            0 => ("DVR Off".to_string(), text_muted),
            2 => (format!("DVR · Disk · {}s", clip_cfg.max_duration_secs), accent),
            _ => (format!("DVR · RAM · {}s", clip_cfg.max_duration_secs), success),
        };

        let mut tabs_row = div().flex().items_center().gap_1();
        if can_view_gallery {
            tabs_row = tabs_row.child(
                header_tab_pill(
                    "clips-tab-gallery",
                    "Server Clips",
                    None,
                    gallery_clips.len(),
                    self.tab == ClipsTab::Gallery,
                    cx,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_tab(ClipsTab::Gallery, cx);
                })),
            );
        }
        tabs_row = tabs_row.child(
            header_tab_pill(
                "clips-tab-my",
                "My Clips",
                Some(IconName::ChatLock),
                my_clips.len(),
                self.tab == ClipsTab::MyClips,
                cx,
            )
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.set_tab(ClipsTab::MyClips, cx);
            })),
        );
        if can_manage_clips {
            tabs_row = tabs_row.child(
                header_tab_pill(
                    "clips-tab-mod",
                    "Private Clips",
                    Some(IconName::SettingsShield),
                    unshared_clips.len(),
                    self.tab == ClipsTab::Moderation,
                    cx,
                )
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.set_tab(ClipsTab::Moderation, cx);
                })),
            );
        }

        let header = div()
            .flex()
            .flex_none()
            .h(px(decibell_shell::HEADER_HEIGHT))
            .items_center()
            .justify_between()
            .gap_3()
            .border_b_1()
            .border_color(border_divider)
            .bg(bg_secondary)
            .px_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::SettingsFilm).size(px(17.)).color(accent))
                            .child(Label::new("Clips").size(15.).weight(600.).color(text_bright)),
                    )
                    .child(div().w(px(1.)).h(px(18.)).flex_none().bg(border))
                    .child(tabs_row),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("clips-dvr-pill")
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .rounded(radius_sm)
                            .border_1()
                            .border_color(dvr_color.opacity(0.24))
                            .bg(dvr_color.opacity(0.09))
                            .px_2()
                            .py(px(3.))
                            .when(can_manage_server, |d| {
                                d.cursor_pointer()
                                    .hover(move |s| s.bg(dvr_color.opacity(0.16)))
                                    .tooltip(title_tooltip("Configure Server-Side Clipping in Server Settings"))
                                    .on_click(|_, _, cx| {
                                        let overlays = Model::global(cx).overlays.clone();
                                        overlays.update(cx, |o, cx| o.open_modal(modal::SERVER_SETTINGS, cx));
                                    })
                            })
                            .when(!can_manage_server, |d| {
                                d.tooltip(title_tooltip("Server DVR buffering mode"))
                            })
                            .child(div().size_1p5().rounded_full().bg(dvr_color))
                            .child(
                                Label::new(SharedString::from(dvr_label))
                                    .font(FontRole::Meta)
                                    .size(11.5)
                                    .weight(500.)
                                    .color(dvr_color)
                                    .nowrap(),
                            ),
                    )
                    .child(
                        div()
                            .id("server-clips-refresh")
                            .group("server-clips-refresh")
                            .size_7()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(radius_md)
                            .cursor_pointer()
                            .hover(move |s| s.bg(surface_hover))
                            .tooltip(title_tooltip("Refresh clips"))
                            .on_click(move |_, _, cx| clip_actions::fetch_server_clips(server, cx))
                            .child(
                                Icon::new(IconName::SettingsRefresh)
                                    .size(px(14.))
                                    .color(text_secondary)
                                    .group_hover("server-clips-refresh", text_bright),
                            ),
                    ),
            );

        // ── Contextual Sub-Toolbar (Search + Streamer Filter + Sort) ──────────────────────────
        let sub_toolbar: Option<AnyElement> = (self.tab != ClipsTab::Moderation).then(|| {
            let source_list = if self.tab == ClipsTab::Gallery {
                &gallery_clips
            } else {
                &my_clips
            };
            let mut seen_uids: HashSet<Uid> = HashSet::new();
            let mut streamers: Vec<(Uid, SharedString)> = Vec::new();
            for c in source_list {
                if seen_uids.insert(c.streamer_uid) {
                    let name = Self::resolve_member_name(server, c.streamer_uid, &c.streamer_name, cx);
                    streamers.push((c.streamer_uid, name));
                    if streamers.len() >= 5 {
                        break;
                    }
                }
            }

            let search_style = TextField::input_style(FontRole::Sans, 12.5, 1.35, cx);
            let search_el = self.search_input.clone().map(|input| {
                let focused = input.read(cx).focus_handle(cx).is_focused(window);
                let has_text = !input.read(cx).value().is_empty();
                let clear_input = input.clone();
                div()
                    .id("clips-search-box")
                    .flex()
                    .flex_1()
                    .min_w(px(200.))
                    .max_w(px(420.))
                    .h_8()
                    .items_center()
                    .gap_2()
                    .rounded(radius_md)
                    .border_1()
                    .border_color(if focused { accent } else { border })
                    .bg(bg_secondary)
                    .px_2p5()
                    .when(focused, |d| d.shadow(shadow_ring.clone()))
                    .child(Icon::new(IconName::SettingsSearch).size(px(13.)).color(text_muted))
                    .child(div().flex_1().min_w_0().child(TextInput::new(&input, search_style)))
                    .when(has_text, |d| {
                        d.child(
                            div()
                                .id("clips-search-clear")
                                .size_4()
                                .flex()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded(radius_sm)
                                .cursor_pointer()
                                .hover(move |s| s.bg(surface_hover))
                                .tooltip(title_tooltip("Clear search"))
                                .on_click(move |_, _, cx| {
                                    clear_input.update(cx, |s, cx| s.clear(cx));
                                })
                                .child(
                                    Icon::new(IconName::ComposerX)
                                        .size(px(11.))
                                        .stroke_width(2.2)
                                        .color(text_muted),
                                ),
                        )
                    })
            });

            let mut filter_pills = div().flex().items_center().gap_1();
            if streamers.len() > 1 {
                let all_active = self.streamer_filter.is_none();
                filter_pills = filter_pills.child(
                    div()
                        .id("clips-filter-all")
                        .rounded(radius_sm)
                        .border_1()
                        .border_color(if all_active { accent.opacity(0.32) } else { gpui::transparent_black() })
                        .bg(if all_active { accent_soft } else { gpui::transparent_black() })
                        .px_2()
                        .py_1()
                        .cursor_pointer()
                        .when(!all_active, |d| d.hover(move |s| s.bg(surface_hover)))
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.streamer_filter = None;
                            cx.notify();
                        }))
                        .child(
                            Label::new("All")
                                .font(FontRole::Meta)
                                .size(11.5)
                                .weight(500.)
                                .color(if all_active { accent_bright } else { text_muted }),
                        ),
                );
                for (uid, name) in streamers {
                    let on = self.streamer_filter == Some(uid);
                    filter_pills = filter_pills.child(
                        div()
                            .id(("clips-filter-streamer", uid as usize))
                            .rounded(radius_sm)
                            .border_1()
                            .border_color(if on { accent.opacity(0.32) } else { gpui::transparent_black() })
                            .bg(if on { accent_soft } else { gpui::transparent_black() })
                            .px_2()
                            .py_1()
                            .cursor_pointer()
                            .when(!on, |d| d.hover(move |s| s.bg(surface_hover)))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.streamer_filter = if this.streamer_filter == Some(uid) { None } else { Some(uid) };
                                cx.notify();
                            }))
                            .child(
                                Label::new(name)
                                    .font(FontRole::Meta)
                                    .size(11.5)
                                    .weight(500.)
                                    .color(if on { accent_bright } else { text_muted }),
                            ),
                    );
                }
            }

            let sort_select = div().w(px(138.)).flex_none().child(
                Select::options(
                    "clips-sort-select",
                    Some(self.sort),
                    vec![
                        SelectOption::new(ClipSort::Newest, "Newest first"),
                        SelectOption::new(ClipSort::Longest, "Longest"),
                        SelectOption::new(ClipSort::Largest, "Largest file"),
                    ],
                )
                .size(SelectSize::Sm)
                .on_change(cx.listener(|this, &val: &ClipSort, _, cx| {
                    this.sort = val;
                    cx.notify();
                })),
            );

            div()
                .flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap_2p5()
                .border_b_1()
                .border_color(border_divider)
                .bg(bg_primary)
                .px_5()
                .py_2p5()
                .children(search_el)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(filter_pills)
                        .child(sort_select),
                )
                .into_any_element()
        });

        // ── Body ──────────────────────────────────────────────────────────────────────────────
        let card_w = self.compute_card_width(window);
        let save_clip_keys: Vec<String> = {
            let s = model.settings.read(cx).get();
            hotkey_bindings(&s)
                .into_iter()
                .find(|b| b.action == HotkeyAction::SaveClip)
                .map(|b| b.keys)
                .unwrap_or_default()
        };

        let body: AnyElement = match self.tab {
            ClipsTab::Gallery => {
                if !loaded && gallery_clips.is_empty() {
                    self.render_skeleton_grid(card_w, cx)
                } else if gallery_clips.is_empty() {
                    div()
                        .py_16()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .size_11()
                                .rounded(radius_lg)
                                .border_1()
                                .border_color(border)
                                .bg(bg_secondary)
                                .flex()
                                .items_center()
                                .justify_center()
                                .mb_1()
                                .child(Icon::new(IconName::SettingsFilm).size(px(20.)).color(text_muted)),
                        )
                        .child(Label::new("No published Server Clips yet").size(14.5).weight(600.).color(text_bright))
                        .child(
                            Label::new("Clip any live stream, trim it in My Clips, and publish it to share with everyone in this server.")
                                .size(12.5)
                                .color(text_muted),
                        )
                        .into_any_element()
                } else {
                    let filtered = self.filter_and_sort(server, &gallery_clips, cx);
                    if filtered.is_empty() {
                        div()
                            .py_16()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_1p5()
                            .child(Label::new("No matching clips").size(14.).weight(600.).color(text_primary))
                            .child(
                                Label::new("Try clearing your search or streamer filter.")
                                    .size(12.5)
                                    .color(text_muted),
                            )
                            .into_any_element()
                    } else {
                        let cards: Vec<AnyElement> = filtered
                            .iter()
                            .map(|c| {
                                let can_del = c.clipped_by_uid == me || can_manage_clips;
                                self.render_gallery_card(server, c, &filtered, can_del, card_w, cx)
                            })
                            .collect();
                        div().flex().flex_wrap().gap(px(CARD_GAP)).children(cards).into_any_element()
                    }
                }
            }
            ClipsTab::MyClips => {
                let privacy_strip = div()
                    .rounded(radius_lg)
                    .border_1()
                    .border_color(border_divider)
                    .bg(bg_secondary)
                    .px_3p5()
                    .py_2p5()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_1()
                            .min_w(px(200.))
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::ChatLock).size(px(14.)).color(accent))
                            .child(
                                Label::new(
                                    "Only visible to you. Private drafts stay end-to-end encrypted until you trim and publish or share them.",
                                )
                                .size(12.)
                                .color(text_secondary),
                            ),
                    )
                    .when(!save_clip_keys.is_empty(), |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_1p5()
                                .rounded(radius_sm)
                                .bg(bg_lighter)
                                .px_2()
                                .py_0p5()
                                .child(
                                    Label::new("Save Clip:")
                                        .font(FontRole::Meta)
                                        .size(11.)
                                        .color(text_muted),
                                )
                                .children(save_clip_keys.iter().map(|k| {
                                    div()
                                        .rounded(radius_sm)
                                        .border_1()
                                        .border_color(border)
                                        .bg(bg_secondary)
                                        .px_1p5()
                                        .child(
                                            Label::new(SharedString::from(k.clone()))
                                                .font(FontRole::Meta)
                                                .size(11.)
                                                .weight(500.)
                                                .color(text_primary),
                                        )
                                })),
                        )
                    });

                if my_clips.is_empty() {
                    div()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(privacy_strip)
                        .child(
                            div()
                                .py_12()
                                .flex()
                                .flex_col()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .size_11()
                                        .rounded(radius_lg)
                                        .border_1()
                                        .border_color(border)
                                        .bg(bg_secondary)
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .mb_1()
                                        .child(Icon::new(IconName::ChatLock).size(px(20.)).color(text_muted)),
                                )
                                .child(Label::new("No private clips yet").size(14.5).weight(600.).color(text_bright))
                                .child(
                                    Label::new("Press your Save Clip hotkey or click Clip while watching or streaming in voice.")
                                        .size(12.5)
                                        .color(text_muted),
                                ),
                        )
                        .into_any_element()
                } else {
                    let filtered = self.filter_and_sort(server, &my_clips, cx);
                    let content: AnyElement = if filtered.is_empty() {
                        div()
                            .py_12()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_1p5()
                            .child(Label::new("No matching private clips").size(14.).weight(600.).color(text_primary))
                            .child(Label::new("Try clearing your search or streamer filter.").size(12.5).color(text_muted))
                            .into_any_element()
                    } else {
                        let cards: Vec<AnyElement> = filtered
                            .iter()
                            .map(|c| self.render_private_card(server, c, card_w, cx))
                            .collect();
                        div().flex().flex_wrap().gap(px(CARD_GAP)).children(cards).into_any_element()
                    };
                    div().flex().flex_col().gap_4().child(privacy_strip).child(content).into_any_element()
                }
            }
            ClipsTab::Moderation => {
                let unshared_bytes: u64 = unshared_clips.iter().map(|c| c.size_bytes.max(0) as u64).sum();
                let all_visible_bytes: u64 = unshared_bytes
                    + my_clips.iter().map(|c| c.size_bytes.max(0) as u64).sum::<u64>()
                    + gallery_clips.iter().map(|c| c.size_bytes.max(0) as u64).sum::<u64>();
                let cap_bytes = (clip_cfg.clip_storage_cap_mb.max(1) as u64) * 1024 * 1024;
                let fill_ratio = (all_visible_bytes as f32 / cap_bytes as f32).clamp(0.0, 1.0);

                let summary = div()
                    .rounded(radius_lg)
                    .border_1()
                    .border_color(border)
                    .bg(bg_secondary)
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2p5()
                                    .child(
                                        div()
                                            .size_8()
                                            .flex_none()
                                            .rounded(radius_md)
                                            .bg(accent_soft)
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(Icon::new(IconName::SettingsShield).size(px(15.)).color(accent)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                Label::new("Zero-Knowledge Private Drafts")
                                                    .size(13.5)
                                                    .weight(600.)
                                                    .color(text_bright),
                                            )
                                            .child(
                                                Label::new("Thumbnails, video, and audio stay end-to-end encrypted and hidden. Delete drafts only to reclaim storage.")
                                                    .size(12.)
                                                    .color(text_muted),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_end()
                                    .child(
                                        Label::new(SharedString::from(format!(
                                            "{} unshared",
                                            clip_actions::format_clip_size(unshared_bytes)
                                        )))
                                        .font(FontRole::Meta)
                                        .size(13.)
                                        .weight(600.)
                                        .color(text_bright),
                                    )
                                    .child(
                                        Label::new(SharedString::from(format!(
                                            "{} / {} MiB clip cap",
                                            clip_actions::format_clip_size(all_visible_bytes),
                                            Regional::get().group(clip_cfg.clip_storage_cap_mb.max(0) as u64),
                                        )))
                                        .font(FontRole::Meta)
                                        .size(11.)
                                        .color(text_muted),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h_1p5()
                            .rounded_full()
                            .bg(bg_lighter)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(fill_ratio))
                                    .rounded_full()
                                    .bg(if fill_ratio > 0.85 { cx.theme().color_warning } else { accent }),
                            ),
                    );

                if unshared_clips.is_empty() {
                    div()
                        .max_w(px(980.))
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(summary)
                        .child(
                            div().py_10().flex().justify_center().child(
                                Label::new("No unshared private clips from other members.")
                                    .size(13.)
                                    .color(text_muted),
                            ),
                        )
                        .into_any_element()
                } else {
                    let table_header = div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .border_b_1()
                        .border_color(border_divider)
                        .bg(bg_light)
                        .px_4()
                        .py_2()
                        .child(
                            div().flex_1().min_w(px(160.)).child(
                                Label::new("CLIPPED BY")
                                    .font(FontRole::Meta)
                                    .size(10.5)
                                    .weight(600.)
                                    .tracking(0.06)
                                    .color(text_muted),
                            ),
                        )
                        .child(
                            div().w(px(200.)).flex_none().child(
                                Label::new("STREAM & CHANNEL")
                                    .font(FontRole::Meta)
                                    .size(10.5)
                                    .weight(600.)
                                    .tracking(0.06)
                                    .color(text_muted),
                            ),
                        )
                        .child(
                            div().w(px(130.)).flex_none().flex().justify_end().child(
                                Label::new("SIZE · LENGTH")
                                    .font(FontRole::Meta)
                                    .size(10.5)
                                    .weight(600.)
                                    .tracking(0.06)
                                    .color(text_muted),
                            ),
                        )
                        .child(
                            div().w(px(110.)).flex_none().flex().justify_end().child(
                                Label::new("EXPIRES")
                                    .font(FontRole::Meta)
                                    .size(10.5)
                                    .weight(600.)
                                    .tracking(0.06)
                                    .color(text_muted),
                            ),
                        )
                        .child(div().w(px(40.)).flex_none());

                    let rows: Vec<AnyElement> = unshared_clips
                        .iter()
                        .enumerate()
                        .map(|(i, c)| self.render_mod_row(server, c, i, cx))
                        .collect();

                    div()
                        .max_w(px(980.))
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(summary)
                        .child(
                            div()
                                .rounded(radius_lg)
                                .border_1()
                                .border_color(border)
                                .bg(bg_secondary)
                                .overflow_hidden()
                                .flex()
                                .flex_col()
                                .child(table_header)
                                .children(rows),
                        )
                        .into_any_element()
                }
            }
        };

        let delete_modal = self.confirm_delete.as_ref().map(|(del_server, clip)| {
            let del_server = *del_server;
            let clip_id = clip.id;
            let kind_str = if clip.is_published { "published gallery clip" } else { "private clip" };
            ConfirmModal::new("delete-server-clip", true, format!("Delete {kind_str}?"), "Delete")
                .message("This permanently removes the clip from server storage and cannot be undone.")
                .child(decibell_ui::delete_message_tip(cx))
                .tone(ConfirmTone::Danger)
                .on_confirm(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    clip_actions::delete_server_clip(del_server, clip_id, cx);
                    this.confirm_delete = None;
                    cx.notify();
                }))
                .on_cancel(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.confirm_delete = None;
                    cx.notify();
                }))
        });

        let player_modal = self.render_gallery_player_modal(window, cx);

        let measured = self.grid_width.clone();
        let weak_self = cx.entity().downgrade();
        let width_probe = canvas(
            move |bounds, _, cx| {
                let w = f32::from(bounds.size.width);
                if (w - measured.get()).abs() > 1.0 && w > 120. {
                    measured.set(w);
                    if let Some(view) = weak_self.upgrade() {
                        cx.notify(view.entity_id());
                    }
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .left_0()
        .right_0()
        .h_0();

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg_primary)
            .child(header)
            .children(sub_toolbar)
            .child(
                ScrollArea::new("server-clips-scroll")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .child(div().relative().p_5().child(width_probe).child(body)),
            )
            .children(delete_modal)
            .children(player_modal)
    }
}

/// Returns whether Shift was held during a pointer click (either on mouse-down or mouse-up).
fn click_has_shift(event: &ClickEvent) -> bool {
    matches!(
        event,
        ClickEvent::Mouse(m) if m.down.modifiers.shift || m.up.modifiers.shift
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{KeyboardButton, KeyboardClickEvent, Modifiers, MouseClickEvent, MouseDownEvent, MouseUpEvent};

    fn mouse_click(down_shift: bool, up_shift: bool) -> ClickEvent {
        ClickEvent::Mouse(MouseClickEvent {
            down: MouseDownEvent {
                modifiers: Modifiers { shift: down_shift, ..Modifiers::default() },
                ..MouseDownEvent::default()
            },
            up: MouseUpEvent {
                modifiers: Modifiers { shift: up_shift, ..Modifiers::default() },
                ..MouseUpEvent::default()
            },
        })
    }

    #[test]
    fn shift_click_detection_handles_down_up_and_non_mouse_events() {
        assert!(!click_has_shift(&mouse_click(false, false)));
        assert!(click_has_shift(&mouse_click(true, true)));
        assert!(click_has_shift(&mouse_click(true, false)));
        assert!(click_has_shift(&mouse_click(false, true)));
        assert!(!click_has_shift(&ClickEvent::Keyboard(KeyboardClickEvent {
            button: KeyboardButton::Enter,
            bounds: gpui::Bounds::default(),
        })));
    }
}
