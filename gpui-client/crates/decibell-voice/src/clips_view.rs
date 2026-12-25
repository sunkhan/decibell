//! Community Server Clips view (`Slot::Clips`, `ActiveView::Clips`):
//! - **Server Clips** (shared gallery, `PERM_VIEW_CLIPS_GALLERY`): published MP4 clips with
//!   `Clipped by` + `Stream` tags, inline player modal, Download to PC, and Delete.
//! - **My Clips**: caller's private frozen E2EE `.dcdvr` clips with thumbnail snapshots,
//!   expiry countdown, lazy download + local decryption into the existing Clip Trimmer
//!   & Per-Speaker Audio Mixer, and Delete.
//! - **Manage Private Clips** (`PERM_MANAGE_CLIPS` only): zero-knowledge metadata-only
//!   table of other members' unshared private clips with audited Delete (no thumbnails,
//!   no downloads, no keys).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use decibell_common::Watch;
use decibell_core::events::CommunityClipInfoPayload;
use decibell_media::{Open, Phase, Player};
use decibell_model::actions::clips as clip_actions;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, ServerId};
use decibell_ui::motion::{self, Transition};
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, CloseRequest, ConfirmModal, ConfirmTone,
    FontRole, Icon, IconName, Label, Modal, ScrollArea, ScrollHandle, Segment, SegmentedControl,
    title_tooltip,
};
use decibell_video::{Fit, VideoHub, VideoView};
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, DispatchPhase, Entity, FocusHandle, HitboxBehavior,
    Image, ImageFormat, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, Pixels, Render, ScrollEvent, SharedString, Subscription, Task, Window,
    canvas, div, img, prelude::*, px,
};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipsSubTab {
    Gallery,
    MyClips,
    Moderation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GalleryDrag {
    Seek,
    Volume,
}

struct GalleryPlayerState {
    clip: CommunityClipInfoPayload,
    server: ServerId,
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
    tab: ClipsSubTab,
    scroll: ScrollHandle,
    /// In-memory cache of fetched JPEG thumbnails keyed by `(server, clip_id)`.
    thumbs: HashMap<(ServerId, i64), Arc<Image>>,
    thumbs_inflight: HashSet<(ServerId, i64)>,
    thumbs_failed: HashSet<(ServerId, i64)>,
    /// Private clip ID currently being downloaded + decrypted for the Trimmer.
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
        let active_server = model.nav.read(cx).active_server;
        let mut this = Self {
            active_server,
            tab: ClipsSubTab::Gallery,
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
        self._server_watch = Watch::new();
        let Some(server) = server else { return };
        let model = Model::global(cx).clone();
        if let Some(comm) = model.community(server, cx) {
            self._server_watch
                .store(&comm.clips, cx)
                .store(&comm.roles, cx)
                .store(&comm.channels, cx)
                .store(&comm.meta, cx);
        }
        clip_actions::fetch_server_clips(server, cx);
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
        match event.keystroke.key.as_str() {
            "space" => self.gallery_toggle_play(cx),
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
        cx: &mut Context<Self>,
    ) {
        let clip_id = clip.id;
        let cache_dir = std::env::temp_dir().join("decibell-gallery-clips");
        let dest = cache_dir.join(format!("gallery_{}_{}.mp4", server.wire(), clip_id));
        let focus = cx.focus_handle();
        self.gallery_player = Some(GalleryPlayerState {
            clip,
            server,
            local_path: None,
            loading: true,
            error: None,
            player: None,
            hover: true,
            idle: false,
            drag: None,
            fullscreen: false,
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
                                            if w2.update(cx, |this, cx| {
                                                if let Some(gp) = this.gallery_player.as_mut()
                                                    && let Some(p) = gp.player.as_ref()
                                                    && let Phase::Failed(reason) = p.status().phase
                                                {
                                                    gp.error = Some(SharedString::from(reason));
                                                }
                                                this.sync_gallery_timers(cx);
                                                cx.notify();
                                            }).is_err() {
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

    fn resolve_name(uid: i64, fallback: &str, cx: &App) -> SharedString {
        let model = Model::global(cx);
        let fb: SharedString = if fallback.is_empty() {
            format!("user_{uid}").into()
        } else {
            fallback.to_string().into()
        };
        model.users.read(cx).name_of(uid, &fb)
    }

    fn format_date(ts: i64) -> String {
        if ts <= 0 {
            return String::new();
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(ts);
        let diff = (now - ts).max(0);
        if diff < 60 {
            "just now".into()
        } else if diff < 3600 {
            format!("{}m ago", diff / 60)
        } else if diff < 86400 {
            format!("{}h ago", diff / 3600)
        } else {
            format!("{}d ago", diff / 86400)
        }
    }

    fn format_expiry(expires_at: i64) -> Option<String> {
        if expires_at <= 0 {
            return None;
        }
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let rem = expires_at - now;
        if rem <= 0 {
            Some("Expiring soon".into())
        } else if rem < 3600 {
            Some(format!("Expires in {}m", (rem / 60).max(1)))
        } else if rem < 86400 {
            Some(format!("Expires in {}h", (rem / 3600).max(1)))
        } else {
            Some(format!("Expires in {}d", (rem / 86400).max(1)))
        }
    }

    fn render_clip_card(
        &mut self,
        server: ServerId,
        clip: &CommunityClipInfoPayload,
        is_private: bool,
        can_delete: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_thumbnail(server, clip, cx);
        let theme = cx.theme();
        let thumb = self.thumbs.get(&(server, clip.id)).cloned();
        let clipped_by = Self::resolve_name(clip.clipped_by_uid, &clip.clipped_by_name, cx);
        let streamer = Self::resolve_name(clip.streamer_uid, &clip.streamer_name, cx);
        let title: SharedString = if clip.title.trim().is_empty() {
            format!("{streamer}'s stream").into()
        } else {
            clip.title.clone().into()
        };
        let dur = clip_actions::format_clip_duration(clip.duration_ms.max(0) as u64);
        let size = clip_actions::format_clip_size(clip.size_bytes.max(0) as u64);
        let age = Self::format_date(clip.created_at);
        let expiry = Self::format_expiry(clip.expires_at);
        let is_opening = self.opening_clip_id == Some(clip.id);

        let clip_for_open = clip.clone();
        let clip_for_dl = clip.clone();
        let clip_for_del = clip.clone();

        let poster = div()
            .relative()
            .w_full()
            .h(px(164.))
            .bg(theme.color_bg_dark)
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .map(|d| {
                if let Some(image) = thumb {
                    d.child(img(image).size_full().object_fit(ObjectFit::Cover))
                } else {
                    d.child(
                        Icon::new(IconName::TransfersKindVideo)
                            .size(px(34.))
                            .color(theme.color_text_muted.opacity(0.6)),
                    )
                }
            })
            .when(is_private, |d| {
                d.child(
                    div()
                        .absolute()
                        .top_2()
                        .left_2()
                        .flex()
                        .items_center()
                        .gap_1()
                        .rounded(theme.radius_sm)
                        .bg(gpui::black().opacity(0.72))
                        .px_2()
                        .py_0p5()
                        .child(Icon::new(IconName::ChatLock).size(px(10.)).color(theme.color_accent))
                        .child(
                            Label::new("Private · E2EE")
                                .size(10.5)
                                .weight(600.)
                                .color(gpui::white()),
                        ),
                )
            })
            .child(
                div()
                    .absolute()
                    .bottom_2()
                    .right_2()
                    .rounded(theme.radius_sm)
                    .bg(gpui::black().opacity(0.76))
                    .px_1p5()
                    .py_0p5()
                    .child(
                        Label::new(SharedString::from(dur))
                            .font(FontRole::Mono)
                            .size(11.)
                            .weight(600.)
                            .color(gpui::white()),
                    ),
            );

        let tag_pill = |prefix: &'static str, name: SharedString, accent: bool| {
            div()
                .flex()
                .items_center()
                .gap_1()
                .rounded(theme.radius_sm)
                .bg(if accent {
                    theme.color_accent.opacity(0.14)
                } else {
                    theme.color_bg_light
                })
                .px_1p5()
                .py_0p5()
                .child(Label::new(prefix).size(10.5).color(theme.color_text_muted))
                .child(
                    Label::new(name)
                        .size(11.)
                        .weight(600.)
                        .color(if accent { theme.color_accent } else { theme.color_text_primary }),
                )
        };

        div()
            .id(("server-clip-card", clip.id as usize))
            .w(px(300.))
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_tertiary)
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(("clip-card-poster-click", clip.id as usize))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        if is_private {
                            this.open_private_clip(server, clip_for_open.clone(), cx);
                        } else {
                            this.open_gallery_player(server, clip_for_open.clone(), cx);
                        }
                    }))
                    .child(poster),
            )
            .child(
                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        Label::new(title)
                            .size(13.5)
                            .weight(600.)
                            .color(theme.color_text_primary)
                            .truncate(),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(tag_pill("Clipped by:", clipped_by, true))
                            .child(tag_pill("Stream:", streamer, false)),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                Label::new(SharedString::from(format!("{size} · {age}")))
                                    .size(11.5)
                                    .color(theme.color_text_muted),
                            )
                            .when_some(expiry, |d, exp| {
                                d.child(Label::new(SharedString::from(exp)).size(11.).color(theme.color_warning))
                            }),
                    )
                    .child(
                        div()
                            .pt_1()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .child(
                                Button::new(
                                    ("clip-card-primary", clip.id as usize),
                                    if is_private {
                                        if is_opening { "Decrypting…" } else { "Edit / Trim / Publish" }
                                    } else {
                                        "Watch"
                                    },
                                )
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Sm)
                                .disabled(is_opening)
                                .on_click(cx.listener({
                                    let c = clip.clone();
                                    move |this, _, _, cx| {
                                        if is_private {
                                            this.open_private_clip(server, c.clone(), cx);
                                        } else {
                                            this.open_gallery_player(server, c.clone(), cx);
                                        }
                                    }
                                })),
                            )
                            .when(!is_private, |d| {
                                d.child(
                                    Button::new(("clip-card-dl", clip.id as usize), "Download")
                                        .variant(ButtonVariant::Secondary)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.download_gallery_clip_to_pc(server, &clip_for_dl, cx);
                                        })),
                                )
                            })
                            .when(can_delete, |d| {
                                d.child(
                                    div().ml_auto().child(
                                        Button::new(("clip-card-del", clip.id as usize), "Delete")
                                            .variant(ButtonVariant::Ghost)
                                            .size(ButtonSize::Sm)
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.confirm_delete = Some((server, clip_for_del.clone()));
                                                cx.notify();
                                            })),
                                    ),
                                )
                            }),
                    ),
            )
            .into_any_element()
    }

    fn render_mod_row(
        &self,
        server: ServerId,
        clip: &CommunityClipInfoPayload,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let clipped_by = Self::resolve_name(clip.clipped_by_uid, &clip.clipped_by_name, cx);
        let streamer = Self::resolve_name(clip.streamer_uid, &clip.streamer_name, cx);
        let dur = clip_actions::format_clip_duration(clip.duration_ms.max(0) as u64);
        let size = clip_actions::format_clip_size(clip.size_bytes.max(0) as u64);
        let age = Self::format_date(clip.created_at);
        let expiry = Self::format_expiry(clip.expires_at).unwrap_or_else(|| "No expiry".into());
        let clip_for_del = clip.clone();

        div()
            .id(("mod-clip-row", clip.id as usize))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_tertiary)
            .px_3p5()
            .py_2p5()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(Icon::new(IconName::ChatLock).size(px(15.)).color(theme.color_text_muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                Label::new(SharedString::from(format!(
                                    "Clipped by {clipped_by} · Stream: {streamer}"
                                )))
                                .size(13.)
                                .weight(500.)
                                .color(theme.color_text_primary),
                            )
                            .child(
                                Label::new(SharedString::from(format!(
                                    "#{id} · {dur} · {size} · {age} · {expiry} · Encrypted (content hidden)",
                                    id = clip.id
                                )))
                                .size(11.5)
                                .color(theme.color_text_muted),
                            ),
                    ),
            )
            .child(
                Button::new(("mod-clip-del", clip.id as usize), "Delete")
                    .variant(ButtonVariant::Danger)
                    .size(ButtonSize::Sm)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.confirm_delete = Some((server, clip_for_del.clone()));
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_gallery_player_modal(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let gp = self.gallery_player.as_ref()?;
        let clipped_by = Self::resolve_name(gp.clip.clipped_by_uid, &gp.clip.clipped_by_name, cx);
        let streamer = Self::resolve_name(gp.clip.streamer_uid, &gp.clip.streamer_name, cx);
        let title: SharedString = if gp.clip.title.trim().is_empty() {
            format!("{streamer}'s stream").into()
        } else {
            gp.clip.title.clone().into()
        };
        let subtitle: SharedString = format!("Clipped by {clipped_by} · Stream: {streamer}").into();
        let server = gp.server;
        let clip_clone = gp.clip.clone();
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

        let pill_bg = gpui::hsla(225. / 360., 0.28, 0.04, 0.84);
        let pill_border = gpui::white().opacity(0.13);
        let dock_bg = gpui::hsla(225. / 360., 0.28, 0.04, 0.88);
        let dock_border = gpui::white().opacity(0.11);
        let inset = if fullscreen { 16.0 } else { 12.0 };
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
                d.w(px(900.))
                    .h(px(506.))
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
            stage = stage.child(
                Label::new("Loading clip…")
                    .size(13.)
                    .color(theme.color_text_secondary),
            );
        } else if let Some(err) = &gp.error {
            let retry_clip = clip_clone.clone();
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
                    this.open_gallery_player(server, retry_clip.clone(), cx);
                }));
        } else {
            stage = stage.on_click(cx.listener(|this, event: &ClickEvent, window, cx| {
                this.gallery_stage_click(event, window, cx);
            }));
        }

        if shown > 0.0 {
            // Top-left floating clip title + attribution pill.
            stage = stage.child(
                div()
                    .id("gallery-player-title")
                    .absolute()
                    .left(px(inset))
                    .top(px(inset) - slide)
                    .max_w(gpui::relative(0.68))
                    .px(px(11.))
                    .py(px(6.))
                    .rounded(px(7.))
                    .border_1()
                    .border_color(pill_border)
                    .bg(pill_bg)
                    .opacity(shown)
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        Label::new(title)
                            .size(13.)
                            .weight(600.)
                            .color(theme.color_text_bright)
                            .truncate(),
                    )
                    .child(
                        Label::new(subtitle)
                            .size(11.)
                            .color(theme.color_text_secondary)
                            .truncate(),
                    ),
            );

            // Top-right floating Download & Close pills.
            let pill_size = if fullscreen { 36.0 } else { 32.0 };
            let pill_icon = if fullscreen { 15.0 } else { 14.0 };
            let dl_clip = clip_clone.clone();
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
                            .rounded(px(7.))
                            .border_1()
                            .border_color(pill_border)
                            .bg(pill_bg)
                            .hover(|s| s.bg(gpui::hsla(225. / 360., 0.24, 0.12, 0.94)))
                            .cursor_pointer()
                            .tooltip(title_tooltip("Download to PC"))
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
                    .child(
                        div()
                            .id("gallery-player-close")
                            .size(px(pill_size))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(7.))
                            .border_1()
                            .border_color(pill_border)
                            .bg(pill_bg)
                            .hover(|s| s.bg(gpui::hsla(225. / 360., 0.24, 0.12, 0.94)))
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

            // Centered translucent play badge when paused (non-interactive; stage click resumes).
            if !gp.loading && gp.error.is_none() && !playing {
                stage = stage.child(
                    div()
                        .relative()
                        .size(px(44.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .pl(px(2.))
                        .rounded_full()
                        .border_1()
                        .border_color(gpui::white().opacity(0.18))
                        .bg(pill_bg)
                        .opacity(shown)
                        .child(
                            Icon::new(IconName::ContentPlay)
                                .size(px(18.))
                                .color(theme.color_text_bright),
                        ),
                );
            }

            // Bottom Floating Cinema Dock (scrub bar + play/pause + clock + volume + fullscreen).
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
                        .rounded(px(6.))
                        .cursor_pointer()
                        .hover(|s| s.bg(gpui::white().opacity(0.11)))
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
                    .rounded(px(9.))
                    .border_1()
                    .border_color(dock_border)
                    .bg(dock_bg)
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(gallery_bar(progress, theme.color_accent, "gallery-seek-bar", theme.color_text_bright).child(seek_track))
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
                                            .font(FontRole::Mono)
                                            .size(12.)
                                            .color(theme.color_text_primary),
                                    )
                                    .child(
                                        Label::new(SharedString::from(total_str))
                                            .font(FontRole::Mono)
                                            .size(12.)
                                            .color(theme.color_text_muted),
                                    ),
                            )
                            .child(
                                div()
                                    .ml_auto()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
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
                                        .mr(px(4.))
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
            let vp = window.viewport_size();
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
                .bg(gpui::white().opacity(0.14)),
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
                .border_color(gpui::hsla(225. / 360., 0.28, 0.04, 0.9))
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

impl Render for ServerClipsPane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let nav_server = model.nav.read(cx).active_server;
        if nav_server != self.active_server {
            self.bind_server(nav_server, cx);
        }

        let (
            bg_primary,
            bg_secondary,
            bg_light,
            border,
            accent,
            success,
            text_bright,
            text_primary,
            text_secondary,
            text_muted,
            radius_sm,
            radius_md,
        ) = {
            let theme = cx.theme();
            (
                theme.color_bg_primary,
                theme.color_bg_secondary,
                theme.color_bg_light,
                theme.color_border,
                theme.color_accent,
                theme.color_success,
                theme.color_text_bright,
                theme.color_text_primary,
                theme.color_text_secondary,
                theme.color_text_muted,
                theme.radius_sm,
                theme.radius_md,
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

        if self.tab == ClipsSubTab::Gallery && !can_view_gallery {
            self.tab = ClipsSubTab::MyClips;
        }
        if self.tab == ClipsSubTab::Moderation && !can_manage_clips {
            self.tab = if can_view_gallery { ClipsSubTab::Gallery } else { ClipsSubTab::MyClips };
        }

        let (my_clips, gallery_clips, unshared_clips, dvr_mode, loaded) = model
            .community(server, cx)
            .map(|c| {
                let cl = c.clips.read(cx);
                (
                    cl.my_clips.clone(),
                    cl.gallery_clips.clone(),
                    cl.unshared_clips.clone(),
                    cl.config.dvr_mode,
                    cl.loaded,
                )
            })
            .unwrap_or_default();

        let mut segments = Vec::new();
        if can_view_gallery {
            segments.push(Segment::new(
                ClipsSubTab::Gallery,
                SharedString::from(format!("Server Clips ({})", gallery_clips.len())),
            ));
        }
        segments.push(Segment::new(
            ClipsSubTab::MyClips,
            SharedString::from(format!("My Clips ({})", my_clips.len())),
        ));
        if can_manage_clips {
            segments.push(Segment::new(
                ClipsSubTab::Moderation,
                SharedString::from(format!("Private Clips ({})", unshared_clips.len())),
            ));
        }

        let tab_bar = SegmentedControl::new("server-clips-tabs", segments, self.tab).on_change(
            cx.listener(|this, &next: &ClipsSubTab, _, cx| {
                this.tab = next;
                cx.notify();
            }),
        );

        let dvr_badge = match dvr_mode {
            0 => ("Server DVR Off", text_muted),
            2 => ("Server DVR · Disk", accent),
            _ => ("Server DVR · RAM", success),
        };

        let header = div()
            .flex()
            .flex_none()
            .h(px(decibell_shell::HEADER_HEIGHT))
            .items_center()
            .justify_between()
            .gap_3()
            .border_b_1()
            .border_color(border)
            .bg(bg_secondary)
            .px_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(Icon::new(IconName::TransfersKindVideo).size(px(18.)).color(accent))
                    .child(Label::new("Clips").size(15.).weight(600.).color(text_bright))
                    .child(
                        div()
                            .rounded(radius_sm)
                            .bg(dvr_badge.1.opacity(0.15))
                            .px_2()
                            .py_0p5()
                            .child(Label::new(dvr_badge.0).size(11.).weight(600.).color(dvr_badge.1)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(tab_bar)
                    .child(
                        Button::new("server-clips-refresh", "Refresh")
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Sm)
                            .on_click(move |_, _, cx| clip_actions::fetch_server_clips(server, cx)),
                    ),
            );

        let body: AnyElement = match self.tab {
            ClipsSubTab::Gallery => {
                if !loaded && gallery_clips.is_empty() {
                    div()
                        .py_12()
                        .flex()
                        .justify_center()
                        .child(Label::new("Loading Server Clips…").size(13.).color(text_muted))
                        .into_any_element()
                } else if gallery_clips.is_empty() {
                    div()
                        .py_12()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::TransfersKindVideo).size(px(32.)).color(text_muted))
                        .child(Label::new("No published Server Clips yet").size(14.5).weight(600.).color(text_primary))
                        .child(
                            Label::new("Clip any live stream, edit it in My Clips, and click \"Publish to Server Clips\" to share it here.")
                                .size(12.5)
                                .color(text_muted),
                        )
                        .into_any_element()
                } else {
                    let cards: Vec<AnyElement> = gallery_clips
                        .iter()
                        .map(|c| {
                            let can_del = c.clipped_by_uid == me || can_manage_clips;
                            self.render_clip_card(server, c, false, can_del, cx)
                        })
                        .collect();
                    div().flex().flex_wrap().gap_4().children(cards).into_any_element()
                }
            }
            ClipsSubTab::MyClips => {
                if my_clips.is_empty() {
                    div()
                        .py_12()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .child(Icon::new(IconName::ChatLock).size(px(30.)).color(text_muted))
                        .child(Label::new("No private server clips yet").size(14.5).weight(600.).color(text_primary))
                        .child(
                            Label::new("Press your Save Clip hotkey or click Clip while in a voice channel. Your private clips stay end-to-end encrypted until you publish or share them.")
                                .size(12.5)
                                .color(text_muted),
                        )
                        .into_any_element()
                } else {
                    let cards: Vec<AnyElement> = my_clips
                        .iter()
                        .map(|c| self.render_clip_card(server, c, true, true, cx))
                        .collect();
                    div().flex().flex_wrap().gap_4().children(cards).into_any_element()
                }
            }
            ClipsSubTab::Moderation => {
                let banner = div()
                    .rounded(radius_md)
                    .border_1()
                    .border_color(border)
                    .bg(bg_light)
                    .px_3p5()
                    .py_2p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::ChatLock).size(px(15.)).color(accent))
                    .child(
                        Label::new(
                            "Zero-knowledge moderation: unshared private clips remain end-to-end encrypted. You can inspect metadata and delete clips to reclaim server storage, but thumbnails and video/audio contents are never visible.",
                        )
                        .size(12.)
                        .color(text_secondary),
                    );
                if unshared_clips.is_empty() {
                    div()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(banner)
                        .child(
                            div().py_10().flex().justify_center().child(
                                Label::new("No unshared private clips from other members.")
                                    .size(13.)
                                    .color(text_muted),
                            ),
                        )
                        .into_any_element()
                } else {
                    let rows: Vec<AnyElement> = unshared_clips
                        .iter()
                        .map(|c| self.render_mod_row(server, c, cx))
                        .collect();
                    div().flex().flex_col().gap_3().child(banner).children(rows).into_any_element()
                }
            }
        };

        let delete_modal = self.confirm_delete.as_ref().map(|(del_server, clip)| {
            let del_server = *del_server;
            let clip_id = clip.id;
            let kind_str = if clip.is_published { "published gallery clip" } else { "private clip" };
            ConfirmModal::new("delete-server-clip", true, format!("Delete {kind_str}?"), "Delete")
                .message("This permanently removes the clip from server storage and cannot be undone.")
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

        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(bg_primary)
            .child(header)
            .child(
                ScrollArea::new("server-clips-scroll")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .child(div().p_5().child(body)),
            )
            .children(delete_modal)
            .children(player_modal)
    }
}
