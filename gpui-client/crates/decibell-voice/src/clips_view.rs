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
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use decibell_common::Watch;
use decibell_core::events::CommunityClipInfoPayload;
use decibell_media::{Open, Phase, Player};
use decibell_model::actions::clips as clip_actions;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, ServerId};
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, CloseRequest, ConfirmModal, ConfirmTone,
    FontRole, Icon, IconName, Label, Modal, ScrollArea, ScrollHandle, Segment, SegmentedControl,
};
use decibell_video::{Fit, VideoHub, VideoView};
use futures::StreamExt as _;
use gpui::{
    AnyElement, App, ClickEvent, Context, Image, ImageFormat, IntoElement, ObjectFit,
    Render, SharedString, Task, Window, div, img, prelude::*, px,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClipsSubTab {
    Gallery,
    MyClips,
    Moderation,
}

struct GalleryPlayerState {
    clip: CommunityClipInfoPayload,
    server: ServerId,
    local_path: Option<PathBuf>,
    loading: bool,
    error: Option<SharedString>,
    player: Option<Player>,
    _wake: Option<Task<()>>,
}

impl Drop for GalleryPlayerState {
    fn drop(&mut self) {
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
    /// Inline player modal for a published gallery clip.
    gallery_player: Option<GalleryPlayerState>,
    _watch: Watch,
    _server_watch: Watch,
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

    fn open_gallery_player(
        &mut self,
        server: ServerId,
        clip: CommunityClipInfoPayload,
        cx: &mut Context<Self>,
    ) {
        let clip_id = clip.id;
        let cache_dir = std::env::temp_dir().join("decibell-gallery-clips");
        let dest = cache_dir.join(format!("gallery_{}_{}.mp4", server.wire(), clip_id));
        self.gallery_player = Some(GalleryPlayerState {
            clip,
            server,
            local_path: None,
            loading: true,
            error: None,
            player: None,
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
                                    let out_dev = Model::global(cx)
                                        .settings
                                        .read(cx)
                                        .get()
                                        .output_device
                                        .clone()
                                        .filter(|d| !d.is_empty() && d != "default");
                                    let output = decibell_media::device_output(out_dev);
                                    let player = Player::open(Open {
                                        source: Box::new(file),
                                        video: Some(VideoHub::global(cx)),
                                        key: format!("gallery-clip:{}:{}", server.wire(), clip_id),
                                        output,
                                        start_at: 0,
                                        play: true,
                                        volume: 1.0,
                                        muted: false,
                                        on_change: Box::new(move || {
                                            let _ = tx.unbounded_send(());
                                        }),
                                    });
                                    let w2 = cx.entity().downgrade();
                                    let wake = cx.spawn(async move |_, cx| {
                                        while rx.next().await.is_some() {
                                            if w2.update(cx, |this, cx| {
                                                if let Some(gp) = this.gallery_player.as_ref()
                                                    && let Some(p) = gp.player.as_ref()
                                                    && matches!(p.status().phase, Phase::Ended)
                                                {
                                                    p.seek(0);
                                                    p.play();
                                                }
                                                cx.notify();
                                            }).is_err() {
                                                break;
                                            }
                                        }
                                    });
                                    gp.player = Some(player);
                                    gp._wake = Some(wake);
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

    fn render_gallery_player_modal(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let gp = self.gallery_player.as_ref()?;
        let theme = cx.theme();
        let clipped_by = Self::resolve_name(gp.clip.clipped_by_uid, &gp.clip.clipped_by_name, cx);
        let streamer = Self::resolve_name(gp.clip.streamer_uid, &gp.clip.streamer_name, cx);
        let title: SharedString = if gp.clip.title.trim().is_empty() {
            format!("{streamer}'s stream").into()
        } else {
            gp.clip.title.clone().into()
        };
        let server = gp.server;
        let clip_clone = gp.clip.clone();

        let video_area: AnyElement = if gp.loading {
            div()
                .h(px(420.))
                .w_full()
                .bg(gpui::black())
                .flex()
                .items_center()
                .justify_center()
                .child(Label::new("Loading clip…").size(13.).color(theme.color_text_muted))
                .into_any_element()
        } else if let Some(err) = &gp.error {
            div()
                .h(px(420.))
                .w_full()
                .bg(gpui::black())
                .flex()
                .items_center()
                .justify_center()
                .child(Label::new(err.clone()).size(13.).color(theme.color_error))
                .into_any_element()
        } else if let Some(player) = &gp.player {
            let status = player.status();
            let playing = matches!(status.phase, Phase::Playing);
            let pos_ms = player.position().max(0) as u64 / 1000;
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(420.))
                        .w_full()
                        .bg(gpui::black())
                        .children(player.viewer().map(|viewer| {
                            VideoView::new(viewer)
                                .fit(Fit::Contain)
                                .backdrop(gpui::black())
                        })),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .px_4()
                        .py_2p5()
                        .bg(theme.color_bg_light)
                        .border_t_1()
                        .border_color(theme.color_border_divider)
                        .child(
                            Button::new("gallery-player-toggle", if playing { "Pause" } else { "Play" })
                                .variant(ButtonVariant::Secondary)
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(gp) = this.gallery_player.as_ref()
                                        && let Some(p) = gp.player.as_ref()
                                    {
                                        if playing {
                                            p.pause();
                                        } else {
                                            p.play();
                                        }
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Label::new(SharedString::from(format!(
                                "{} / {}",
                                clip_actions::format_clip_duration(pos_ms),
                                clip_actions::format_clip_duration(gp.clip.duration_ms.max(0) as u64),
                            )))
                            .font(FontRole::Mono)
                            .size(12.)
                            .color(theme.color_text_secondary),
                        )
                        .child(
                            Button::new("gallery-player-dl", "Download to PC")
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.download_gallery_clip_to_pc(server, &clip_clone, cx);
                                })),
                        ),
                )
                .into_any_element()
        } else {
            div().into_any_element()
        };

        let card = div()
            .occlude()
            .w(px(780.))
            .max_w_full()
            .rounded(theme.radius_xl)
            .border_1()
            .border_color(theme.color_border)
            .bg(theme.color_bg_secondary)
            .shadow(theme.shadow_modal.clone())
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.color_border_divider)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(Label::new(title).size(14.5).weight(600.).color(theme.color_text_primary))
                            .child(
                                Label::new(SharedString::from(format!(
                                    "Clipped by {clipped_by} · Stream: {streamer}"
                                )))
                                .size(12.)
                                .color(theme.color_text_muted),
                            ),
                    )
                    .child(
                        Button::new("gallery-player-close", "Close")
                            .variant(ButtonVariant::Ghost)
                            .size(ButtonSize::Sm)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.gallery_player = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(video_area);

        Some(
            Modal::new("gallery-clip-player-modal", true)
                .padding(24., 24.)
                .on_close(cx.listener(|this, _: &CloseRequest, _, cx| {
                    this.gallery_player = None;
                    cx.notify();
                }))
                .child(card)
                .into_any_element(),
        )
    }
}

impl Render for ServerClipsPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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

        let player_modal = self.render_gallery_player_modal(cx);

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
