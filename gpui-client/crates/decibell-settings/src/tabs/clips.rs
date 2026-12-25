//! Settings → Clips: instant-replay clipping for your own stream and the currently focused
//! watched stream, duration, voice audio & privacy opt-out, 1/2/3-track local export layout,
//! clips folder picker, and hotkey link.

use decibell_common::Watch;
use decibell_core::config::{ClipExportTracks, ClipSettings};
use decibell_core::hotkeys::Action;
use decibell_model::actions::clips as clip_actions;
use decibell_model::live::hotkeys::bindings as hotkey_bindings;
use decibell_model::Model;
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, CloseRequest, FontRole, Icon, IconName,
    Label, LinkButton, Modal, ScrollHandle, Segment, SegmentedControl,
};
use gpui::{
    AnyElement, App, Context, IntoElement, Render, SharedString, Window, div, prelude::*, px,
};

use super::TabId;
use super::keybinds::key_chips;
use crate::rows::{ToggleRow, card, section_label};
use crate::window::CloseLink;

pub struct ClipsTab {
    scroll: ScrollHandle,
    close: CloseLink,
    shown: ClipSettings,
    default_dir: String,
    show_ram_info: bool,
    _watch: Watch,
}

impl ClipsTab {
    pub fn new(close: CloseLink, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store(&model.settings, cx);
        let shown = model.settings.read(cx).get().clips.clone();
        let default_dir = clip_actions::default_clips_dir();
        Self {
            scroll: ScrollHandle::new(),
            close,
            shown,
            default_dir,
            show_ram_info: false,
            _watch: watch,
        }
    }

    fn pick_folder(&mut self, cx: &mut Context<Self>) {
        let default_dir = self.default_dir.clone();
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            ..Default::default()
        });
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(path) = paths.into_iter().next() else { return };
            let chosen = path.display().to_string();
            let value = if chosen == default_dir { String::new() } else { chosen };
            let _ = cx.update(|cx| clip_actions::set_clips_folder(value, cx));
        })
        .detach();
    }

    fn open_folder(&self) {
        let dir = if self.shown.clips_folder.trim().is_empty() {
            std::path::PathBuf::from(&self.default_dir)
        } else {
            std::path::PathBuf::from(self.shown.clips_folder.trim())
        };
        let _ = std::fs::create_dir_all(&dir);
        open_directory_in_os(&dir);
    }
}

fn open_directory_in_os(dir: &std::path::Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(dir).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

fn track_layout_hint(layout: ClipExportTracks) -> &'static str {
    match layout {
        ClipExportTracks::Single => {
            "1 audio track: stream audio and voice chat mixed together. Plays everywhere out of the box."
        }
        ClipExportTracks::Dual => {
            "2 audio tracks: Track 1 = Stream audio, Track 2 = Voice chat. Great for video editors; some media players only play Track 1."
        }
        ClipExportTracks::Triple => {
            "3 audio tracks: Track 1 = Mixed audio, Track 2 = Stream audio only, Track 3 = Voice chat only. Plays mixed everywhere and stays separable in editors."
        }
    }
}

struct RamEstimateRow {
    quality: &'static str,
    bitrate_label: &'static str,
    total_kbps: u32,
}

const RAM_ESTIMATE_DURATIONS: [u32; 4] = [15, 30, 45, 60];

const RAM_ESTIMATE_ROWS: [RamEstimateRow; 5] = [
    RamEstimateRow {
        quality: "720p 30 fps",
        bitrate_label: "Data saver · ~4 Mbps",
        total_kbps: 4_000,
    },
    RamEstimateRow {
        quality: "1080p 60 fps",
        bitrate_label: "Smooth · ~10 Mbps",
        total_kbps: 10_000,
    },
    RamEstimateRow {
        quality: "1440p 60 fps",
        bitrate_label: "Sharp · ~15 Mbps",
        total_kbps: 15_000,
    },
    RamEstimateRow {
        quality: "1440p 120 / 4K 60",
        bitrate_label: "High · ~20 Mbps",
        total_kbps: 20_000,
    },
    RamEstimateRow {
        quality: "4K 120 fps (Max)",
        bitrate_label: "30 Mbps ceiling",
        total_kbps: 30_000,
    },
];

/// Estimated MiB per buffered stream for a given Go Live total bitrate and clip length.
/// Mirrors `decibell-core`'s 5/6 video bitrate budget, 10 s GOP keyframe headroom,
/// 192 kbps stream audio, and ~2–6 MiB of compressed voice Opus packets (capped at 256 MiB).
fn estimate_stream_ram_mib(total_kbps: u32, duration_secs: u32) -> u32 {
    let buffered_secs = (duration_secs as u64) + 10;
    let video_bps = (total_kbps as u64) * 1_000 * 5 / 6;
    // Stream audio (192 kbps) + ~3 active voice speakers (~256 kbps combined average).
    let audio_bps = 448_000u64;
    let total_bytes = (video_bps + audio_bps) / 8 * buffered_secs;
    let mib = (total_bytes as f64 / (1024.0 * 1024.0)).round() as u32;
    mib.clamp(1, 256)
}

fn build_ram_modal_card(selected_duration: u32, on_close: impl Fn(&mut Window, &mut App) + 'static, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let on_close = std::rc::Rc::new(on_close);

    // Table header
    let mut header_row = div()
        .flex()
        .items_center()
        .border_b_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_tertiary)
        .px_3p5()
        .py_2()
        .child(
            div().flex_1().min_w(px(170.)).child(
                Label::new("STREAM QUALITY")
                    .size(10.5)
                    .weight(600.)
                    .tracking(0.07)
                    .color(theme.color_text_muted),
            ),
        );

    for dur in RAM_ESTIMATE_DURATIONS {
        let is_selected = dur == selected_duration;
        header_row = header_row.child(
            div()
                .w(px(80.))
                .flex_none()
                .flex()
                .justify_end()
                .child(
                    div()
                        .rounded(theme.radius_sm)
                        .when(is_selected, |d| d.bg(theme.color_accent.opacity(0.18)).px_1p5().py_0p5())
                        .child(
                            Label::new(SharedString::from(format!("{dur} s")))
                                .font(FontRole::Meta)
                                .size(11.)
                                .weight(if is_selected { 700. } else { 600. })
                                .color(if is_selected {
                                    theme.color_accent
                                } else {
                                    theme.color_text_muted
                                }),
                        ),
                ),
        );
    }

    // Table body rows
    let mut table = div()
        .rounded(theme.radius_md)
        .border_1()
        .border_color(theme.color_border_divider)
        .bg(theme.color_bg_light)
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(header_row);

    for (idx, row) in RAM_ESTIMATE_ROWS.iter().enumerate() {
        let mut line = div()
            .flex()
            .items_center()
            .px_3p5()
            .py_2p5()
            .when(idx > 0, |d| d.border_t_1().border_color(theme.color_border_divider))
            .when(idx % 2 == 1, |d| d.bg(theme.color_bg_mid.opacity(0.45)))
            .child(
                div()
                    .flex_1()
                    .min_w(px(170.))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new(row.quality)
                            .size(13.)
                            .weight(500.)
                            .color(theme.color_text_primary),
                    )
                    .child(
                        Label::new(row.bitrate_label)
                            .size(11.)
                            .color(theme.color_text_muted),
                    ),
            );

        for dur in RAM_ESTIMATE_DURATIONS {
            let mib = estimate_stream_ram_mib(row.total_kbps, dur);
            let is_selected = dur == selected_duration;
            line = line.child(
                div()
                    .w(px(80.))
                    .flex_none()
                    .flex()
                    .justify_end()
                    .child(
                        div()
                            .rounded(theme.radius_sm)
                            .when(is_selected, |d| {
                                d.bg(theme.color_accent.opacity(0.12))
                                    .border_1()
                                    .border_color(theme.color_accent.opacity(0.32))
                                    .px_1p5()
                                    .py_0p5()
                            })
                            .child(
                                Label::new(SharedString::from(format!("~{mib} MiB")))
                                    .font(FontRole::Mono)
                                    .size(12.)
                                    .weight(if is_selected { 600. } else { 400. })
                                    .color(if is_selected {
                                        theme.color_text_bright
                                    } else {
                                        theme.color_text_secondary
                                    }),
                            ),
                    ),
            );
        }
        table = table.child(line);
    }

    let note_pill = |title: &'static str, body: &'static str| {
        div()
            .flex_1()
            .min_w_0()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_light)
            .p_2p5()
            .flex()
            .flex_col()
            .gap_0p5()
            .child(
                Label::new(title)
                    .size(12.)
                    .weight(600.)
                    .color(theme.color_text_primary),
            )
            .child(
                Label::new(body)
                    .size(11.)
                    .line_height(11. * 1.45)
                    .color(theme.color_text_muted),
            )
    };

    div()
        .occlude()
        .w(px(580.))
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
                .gap_3()
                .px_5()
                .py_4()
                .border_b_1()
                .border_color(theme.color_border_divider)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2p5()
                        .child(
                            div()
                                .flex()
                                .size_8()
                                .flex_none()
                                .items_center()
                                .justify_center()
                                .rounded(theme.radius_md)
                                .bg(theme.color_accent.opacity(0.15))
                                .child(
                                    Icon::new(IconName::TransfersKindVideo)
                                        .size(px(16.))
                                        .color(theme.color_accent),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    Label::new("Estimated RAM Usage")
                                        .font(FontRole::Display)
                                        .size(15.)
                                        .weight(600.)
                                        .color(theme.color_text_bright),
                                )
                                .child(
                                    Label::new(
                                        "Memory per buffered stream, including keyframe headroom and audio.",
                                    )
                                    .size(12.)
                                    .color(theme.color_text_muted),
                                ),
                        ),
                )
                .child(
                    div()
                        .id("clips-ram-modal-close-x")
                        .flex()
                        .size_7()
                        .items_center()
                        .justify_center()
                        .rounded(theme.radius_md)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.color_surface_hover))
                        .on_click({
                            let on_close = on_close.clone();
                            move |_, window, cx| on_close(window, cx)
                        })
                        .child(
                            Icon::new(IconName::Close)
                                .size(px(15.))
                                .color(theme.color_text_secondary),
                        ),
                ),
        )
        .child(
            div()
                .p_5()
                .flex()
                .flex_col()
                .gap_3p5()
                .child(table)
                .child(
                    div()
                        .flex()
                        .gap_2p5()
                        .child(note_pill(
                            "Zero idle cost",
                            "Uses 0 MiB when off or when no stream is active; freed immediately on stop.",
                        ))
                        .child(note_pill(
                            "Up to 2 streams",
                            "Own stream + focused watched stream can buffer together (256 MiB cap each).",
                        ))
                        .child(note_pill(
                            "No GPU/CPU hit",
                            "Stores compressed packets directly — no background re-encoding.",
                        )),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px_5()
                .py_3()
                .border_t_1()
                .border_color(theme.color_border_divider)
                .bg(theme.color_bg_light)
                .child(
                    Label::new(SharedString::from(format!(
                        "Highlighted column matches your current {} s clip length.",
                        selected_duration
                    )))
                    .size(11.5)
                    .color(theme.color_text_muted),
                )
                .child(
                    Button::new("clips-ram-modal-done", "Got it")
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Sm)
                        .on_click(move |_, window, cx| on_close(window, cx)),
                ),
        )
        .into_any_element()
}

impl Render for ClipsTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let settings = model.settings.read(cx).get().clone();
        self.shown = settings.clips.clone();
        let cfg = &self.shown;
        let theme = cx.theme();

        let save_clip_keys: Vec<String> = hotkey_bindings(&settings)
            .into_iter()
            .find(|b| b.action == Action::SaveClip)
            .map(|b| b.keys)
            .unwrap_or_default();

        let active_dir: SharedString = if cfg.clips_folder.trim().is_empty() {
            SharedString::from(self.default_dir.clone())
        } else {
            SharedString::from(cfg.clips_folder.clone())
        };
        let has_custom_dir = !cfg.clips_folder.trim().is_empty();

        // ── Section 1: Instant Replay Buffer ─────────────────────────────────────────────────
        let duration_ctrl: AnyElement = SegmentedControl::new(
            "clips-duration",
            vec![
                Segment::new(15u32, "15 s"),
                Segment::new(30u32, "30 s"),
                Segment::new(45u32, "45 s"),
                Segment::new(60u32, "60 s"),
            ],
            cfg.duration_secs,
        )
        .on_change(|&secs, _, cx| clip_actions::set_clip_duration(secs, cx))
        .into_any_element();

        let duration_card = card(cx)
            .px_4()
            .py_3p5()
            .flex()
            .items_center()
            .justify_between()
            .gap_4()
            .when(!cfg.enabled, |d| d.opacity(0.55))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new("Clip length")
                            .size(14.)
                            .weight(500.)
                            .color(theme.color_text_primary),
                    )
                    .child(
                        Label::new(
                            "How far back each replay saves. No re-encoding is done — streams are copied directly from the compressed buffer.",
                        )
                        .size(12.)
                        .color(theme.color_text_muted),
                    ),
            )
            .child(duration_ctrl);

        // ── Section 2: Audio & Privacy ───────────────────────────────────────────────────────
        let tracks_ctrl: AnyElement = SegmentedControl::new(
            "clips-export-tracks",
            vec![
                Segment::new(ClipExportTracks::Single, "Single"),
                Segment::new(ClipExportTracks::Dual, "Dual"),
                Segment::new(ClipExportTracks::Triple, "3-Track"),
            ],
            cfg.export_tracks,
        )
        .on_change(|&layout, _, cx| clip_actions::set_clip_export_tracks(layout, cx))
        .into_any_element();

        let tracks_card = card(cx)
            .px_4()
            .py_3p5()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                Label::new("Saved clip audio tracks")
                                    .size(14.)
                                    .weight(500.)
                                    .color(theme.color_text_primary),
                            )
                            .child(
                                Label::new(
                                    "Controls disk saves only. Sharing a clip to chat always exports a single mixed audio track.",
                                )
                                .size(12.)
                                .color(theme.color_text_muted),
                            ),
                    )
                    .child(tracks_ctrl),
            )
            .child(
                Label::new(track_layout_hint(cfg.export_tracks))
                    .size(12.)
                    .color(theme.color_text_secondary),
            );

        // ── Section 3: Storage & Hotkey ──────────────────────────────────────────────────────
        let folder_card = card(cx)
            .px_4()
            .py_3p5()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                Label::new("Clips folder")
                                    .size(14.)
                                    .weight(500.)
                                    .color(theme.color_text_primary),
                            )
                            .child(
                                Label::new(active_dir)
                                    .font(FontRole::Mono)
                                    .size(12.)
                                    .color(theme.color_text_secondary),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("clips-open-folder", "Open")
                                    .variant(ButtonVariant::Secondary)
                                    .size(ButtonSize::Sm)
                                    .on_click(cx.listener(|this, _, _, _| this.open_folder())),
                            )
                            .child(
                                Button::new("clips-choose-folder", "Change")
                                    .variant(ButtonVariant::Secondary)
                                    .size(ButtonSize::Sm)
                                    .on_click(cx.listener(|this, _, _, cx| this.pick_folder(cx))),
                            )
                            .when(has_custom_dir, |d| {
                                d.child(
                                    Button::new("clips-reset-folder", "Reset")
                                        .variant(ButtonVariant::Ghost)
                                        .size(ButtonSize::Sm)
                                        .on_click(|_, _, cx| clip_actions::set_clips_folder(String::new(), cx)),
                                )
                            }),
                    ),
            )
            .child(div().h(px(1.)).bg(theme.color_border))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                Label::new("Save clip hotkey")
                                    .size(14.)
                                    .weight(500.)
                                    .color(theme.color_text_primary),
                            )
                            .child(
                                Label::new(
                                    "Clips the watched focused stream when you aren't streaming or Decibell is focused; clips your own stream while gaming or minimized. Always saves to disk and shows an Edit / Share toast.",
                                )
                                .size(12.)
                                .color(theme.color_text_muted),
                            )
                            .child(if save_clip_keys.is_empty() {
                                Label::new("Not assigned")
                                    .size(12.)
                                    .color(theme.color_text_faint)
                                    .into_any_element()
                            } else {
                                key_chips(&save_clip_keys, cx)
                            }),
                    )
                    .child(
                        Button::new("clips-go-keybinds", "Configure in Keybinds")
                            .variant(ButtonVariant::Secondary)
                            .size(ButtonSize::Sm)
                            .on_click(|_, _, cx| {
                                let nav = Model::global(cx).nav.clone();
                                nav.update(cx, |n, cx| n.set_settings_tab(TabId::Keybinds.id(), cx));
                            }),
                    ),
            );

        // ── Optional Section 4: Recent Session Clips ─────────────────────────────────────────
        let recent = clip_actions::list_recent_clips();
        let recent_section = (!recent.is_empty()).then(|| {
            let mut list = card(cx).px_4().py_3().flex().flex_col().gap_3();
            for (idx, clip) in recent.iter().enumerate() {
                if idx > 0 {
                    list = list.child(div().h(px(1.)).bg(theme.color_border));
                }
                let clip_id = clip.clip_id;
                let meta = format!(
                    "{} · {}×{} · {} · {}",
                    clip.source_label,
                    clip.width,
                    clip.height,
                    clip_actions::format_clip_duration(clip.duration_ms),
                    clip_actions::format_clip_size(clip.file_size_bytes)
                );
                let close_link = self.close.clone();
                list = list.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .items_center()
                                .gap_2p5()
                                .child(
                                    Icon::new(IconName::TransfersKindVideo)
                                        .size(px(16.))
                                        .color(theme.color_accent),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            Label::new(SharedString::from(clip.filename.clone()))
                                                .size(13.)
                                                .weight(500.)
                                                .color(theme.color_text_primary),
                                        )
                                        .child(
                                            Label::new(SharedString::from(meta))
                                                .size(12.)
                                                .color(theme.color_text_muted),
                                        ),
                                ),
                        )
                        .child(
                            Button::new(("clips-recent-edit", idx), "Edit / Share")
                                .variant(ButtonVariant::Primary)
                                .size(ButtonSize::Sm)
                                .on_click(move |_, _, cx| {
                                    close_link.request(cx);
                                    clip_actions::open_clip_trimmer(clip_id, cx);
                                }),
                        ),
                );
            }
            div()
                .flex()
                .flex_col()
                .child(section_label("Recent session clips", true, cx))
                .child(list)
        });

        let low_mib = estimate_stream_ram_mib(10_000, cfg.duration_secs);
        let high_mib = estimate_stream_ram_mib(30_000, cfg.duration_secs);
        let ram_notice = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_tertiary.opacity(0.65))
            .px_3p5()
            .py_2p5()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2p5()
                    .child(
                        Icon::new(IconName::Info)
                            .size(px(15.))
                            .color(theme.color_accent),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x_1p5()
                            .child(
                                Label::new(SharedString::from(format!(
                                    "This feature buffers footage in RAM (~{low_mib}–{high_mib} MiB/stream at {} s) and will increase memory usage while a stream is active.",
                                    cfg.duration_secs
                                )))
                                .size(12.)
                                .color(theme.color_text_secondary),
                            )
                            .child(
                                LinkButton::new("clips-ram-learn-more", "Learn more")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_ram_info = true;
                                        cx.notify();
                                    })),
                            ),
                    ),
            );

        let entity = cx.entity().downgrade();
        let ram_modal_card = build_ram_modal_card(
            cfg.duration_secs,
            move |_, cx| {
                let _ = entity.update(cx, |this, cx| {
                    this.show_ram_info = false;
                    cx.notify();
                });
            },
            cx,
        );
        let ram_modal = Modal::new("clips-ram-modal", self.show_ram_info)
            .padding(24., 24.)
            .on_close(cx.listener(|this, _: &CloseRequest, _, cx| {
                this.show_ram_info = false;
                cx.notify();
            }))
            .child(ram_modal_card);

        super::pane(TabId::Clips, &self.scroll, &self.close)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_5()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(section_label("Local replay buffer", true, cx))
                            .child(
                                ToggleRow::new(
                                    "clips-enabled",
                                    "Enable local clipping",
                                    "Optional PC-side replay buffer (off by default). Community servers with server-side clipping work automatically with zero local RAM usage — enable this only if you also want local clipping in DM calls or on servers without server DVR.",
                                    cfg.enabled,
                                )
                                .on_toggle(|&on, _, cx| clip_actions::set_clips_enabled(on, cx)),
                            )
                            .child(duration_card)
                            .child(ram_notice),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(section_label("Audio & privacy", true, cx))
                            .child(
                                ToggleRow::new(
                                    "clips-include-voice",
                                    "Include voice chat audio",
                                    "Include voice channel and call participants alongside stream audio by default. You can still mute individual people in the clip trimmer.",
                                    cfg.include_voice,
                                )
                                .on_toggle(|&on, _, cx| clip_actions::set_clip_include_voice(on, cx)),
                            )
                            .child(
                                ToggleRow::new(
                                    "clips-allow-my-voice",
                                    "Allow my voice in other people's clips",
                                    "Privacy setting (applies to both server-side and local clips): when off, community servers never store your voice in DVR buffers and other clients immediately purge your audio.",
                                    cfg.allow_my_voice,
                                )
                                .on_toggle(|&on, _, cx| clip_actions::set_clip_allow_my_voice(on, cx)),
                            )
                            .child(tracks_card),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2p5()
                            .child(section_label("Storage & hotkey", true, cx))
                            .child(folder_card),
                    )
                    .children(recent_section),
            )
            .child(ram_modal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ram_estimates_scale_monotonically_and_stay_within_256_mib_cap() {
        for row in &RAM_ESTIMATE_ROWS {
            let mut prev = 0;
            for dur in RAM_ESTIMATE_DURATIONS {
                let est = estimate_stream_ram_mib(row.total_kbps, dur);
                assert!(est >= prev, "RAM estimate should grow with duration");
                assert!(est <= 256, "RAM estimate should stay within 256 MiB per-stream cap");
                prev = est;
            }
        }
        // Sanity check maxed-out 4K120 @ 30 Mbps for 60 s (~212–215 MiB).
        let max_4k120_60s = estimate_stream_ram_mib(30_000, 60);
        assert!((200..=225).contains(&max_4k120_60s), "got {max_4k120_60s} MiB");
    }
}
