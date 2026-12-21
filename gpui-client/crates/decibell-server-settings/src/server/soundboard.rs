//! Server Settings → Soundboard tab:
//! - Upload new soundboard clips via the interactive audio cropper & preview modal.
//! - Manage existing clips (local preview, edit name/emoji/default volume, delete).
//! - Adjust server-wide limits (count, file size, length, max simultaneous plays) for
//!   `MANAGE_SERVER` holders using the standard `EchoSave` + sticky `SaveBar` + `leaveGuard`.

use std::cell::Cell;
use std::rc::Rc;

use decibell_common::{Watch, display_name, user_name};
use decibell_core::events::{CoreEvent, SoundboardConfigPayload, SoundboardSoundPayload};
use decibell_model::live::transfers::format_size;
use decibell_model::save_echo::EchoSave;
use decibell_model::stores::permissions::perm;
use decibell_model::{Model, actions};
use decibell_text::input::{InputEvent, InputState};
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, FontRole, Icon, IconName, Label, Modal,
    SaveBar, Slider, TextField, title_tooltip,
};
use gpui::{
    AnyElement, AnyView, App, AppContext as _, Bounds, ClickEvent, Context, Entity, IntoElement,
    PathPromptOptions, Pixels, Render, SharedString, Subscription, Window, anchored, canvas, div,
    point, prelude::*, px,
};

use super::overview::toast_error;
use super::soundboard_editor::SoundboardEditorModal;
use super::storage::parse_float;
use super::{SettingsTab, TabContext};
use crate::{EMOJI_PICKER_SIZE, EmojiPickerRequest, build_emoji_picker};
use crate::ui::InputBox;

const KIB: f64 = 1024.0;

struct EditingSound {
    sound_id: i64,
    name: Entity<InputState>,
    emoji: SharedString,
    emoji_picker: Option<AnyView>,
    emoji_anchor: Rc<Cell<Bounds<Pixels>>>,
    volume_percent: i32,
}

pub struct SoundboardTab {
    ctx: TabContext,
    // Server limits draft inputs (MANAGE_SERVER).
    max_sounds: Entity<InputState>,
    max_file_kb: Entity<InputState>,
    max_duration_s: Entity<InputState>,
    max_concurrent: Entity<InputState>,
    save: EchoSave<()>,
    syncing: bool,
    // Search & management UI state.
    search: Entity<InputState>,
    editor: Option<Entity<SoundboardEditorModal>>,
    editing: Option<EditingSound>,
    delete_confirm: Option<SoundboardSoundPayload>,
    _watch: Watch,
    _subs: Vec<Subscription>,
}

impl SettingsTab for SoundboardTab {
    fn dirty(&self, cx: &App) -> bool {
        self.dirty_limits(cx)
    }
}

impl SoundboardTab {
    pub fn new(ctx: TabContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let server = ctx.server;
        let mut watch = Watch::new();
        let mut need_list = false;
        let initial_cfg = model
            .community(server, cx)
            .map(|c| {
                watch.store(&c.soundboard, cx).store(&c.roster, cx).store(&c.roles, cx);
                let sb = c.soundboard.read(cx);
                need_list = !sb.loaded;
                sb.config.clone()
            })
            .unwrap_or_default();
        if need_list {
            actions::soundboard::list_soundboard(server, cx);
        }

        let make_num = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| InputState::single_line(window, cx).accept(decibell_text::input::numeric))
        };
        let max_sounds = make_num(window, cx);
        let max_file_kb = make_num(window, cx);
        let max_duration_s = make_num(window, cx);
        let max_concurrent = make_num(window, cx);
        let search = cx.new(|cx| InputState::single_line(window, cx).placeholder("Search soundboards…"));

        let mut subs = Vec::new();
        for inp in [&max_sounds, &max_file_kb, &max_duration_s, &max_concurrent] {
            subs.push(cx.subscribe(inp, |this: &mut Self, _, e: &InputEvent, cx| {
                if *e == InputEvent::Change && !this.syncing {
                    cx.notify();
                }
            }));
        }
        subs.push(cx.subscribe(&search, |_, _, e: &InputEvent, cx| {
            if *e == InputEvent::Change {
                cx.notify();
            }
        }));
        subs.push(cx.subscribe(&model.answers, move |this: &mut Self, _, event: &CoreEvent, cx| {
            match event {
                CoreEvent::SoundboardConfigUpdateResponded(p)
                    if decibell_model::ServerId::from_wire(&p.server_id) == server =>
                {
                    this.save.stop();
                    if p.success {
                        this.sync_limit_fields(&p.config, cx);
                    } else if !p.message.is_empty() {
                        toast_error("Couldn't save soundboard limits", p.message.clone(), cx);
                    }
                    cx.notify();
                }
                CoreEvent::SoundboardListReceived(p)
                    if decibell_model::ServerId::from_wire(&p.server_id) == server && p.success =>
                {
                    if !this.dirty_limits(cx) {
                        this.sync_limit_fields(&p.config, cx);
                    }
                    cx.notify();
                }
                CoreEvent::SoundboardActionResponded(p)
                    if decibell_model::ServerId::from_wire(&p.server_id) == server =>
                {
                    if !p.success && !p.message.is_empty() {
                        toast_error("Soundboard action failed", p.message.clone(), cx);
                    }
                }
                _ => {}
            }
        }));
        subs.push(cx.on_release(|_, _| {
            actions::soundboard::stop_preview();
        }));

        let mut tab = Self {
            ctx,
            max_sounds,
            max_file_kb,
            max_duration_s,
            max_concurrent,
            save: EchoSave::default(),
            syncing: false,
            search,
            editor: None,
            editing: None,
            delete_confirm: None,
            _watch: watch,
            _subs: subs,
        };
        tab.sync_limit_fields(&initial_cfg, cx);
        tab
    }

    fn stored_config(&self, cx: &App) -> SoundboardConfigPayload {
        Model::global(cx)
            .community(self.ctx.server, cx)
            .map(|c| c.soundboard.read(cx).config.clone())
            .unwrap_or_default()
    }

    fn sync_limit_fields(&mut self, cfg: &SoundboardConfigPayload, cx: &mut Context<Self>) {
        self.syncing = true;
        let sounds_str = cfg.max_sounds.to_string();
        let kb_str = format!("{}", (cfg.max_file_bytes as f64 / KIB).round() as i64);
        let secs_str = format!("{:.0}", cfg.max_duration_ms as f64 / 1000.0);
        let conc_str = cfg.max_concurrent_plays.to_string();
        self.max_sounds.update(cx, |s, cx| s.set_value(&sounds_str, cx));
        self.max_file_kb.update(cx, |s, cx| s.set_value(&kb_str, cx));
        self.max_duration_s.update(cx, |s, cx| s.set_value(&secs_str, cx));
        self.max_concurrent.update(cx, |s, cx| s.set_value(&conc_str, cx));
        self.syncing = false;
    }

    fn parsed_limits(&self, cx: &App) -> Option<SoundboardConfigPayload> {
        let max_sounds = parse_float(self.max_sounds.read(cx).value())?.round() as i32;
        let max_kb = parse_float(self.max_file_kb.read(cx).value())?;
        let max_secs = parse_float(self.max_duration_s.read(cx).value())?;
        let max_conc = parse_float(self.max_concurrent.read(cx).value())?.round() as i32;
        if !(0..=200).contains(&max_sounds)
            || !max_kb.is_finite()
            || !(32.0..=5120.0).contains(&max_kb)
            || !max_secs.is_finite()
            || !(1.0..=30.0).contains(&max_secs)
            || !(1..=32).contains(&max_conc)
        {
            return None;
        }
        Some(SoundboardConfigPayload {
            max_sounds,
            max_file_bytes: (max_kb * KIB).round() as i64,
            max_duration_ms: (max_secs * 1000.0).round() as i32,
            max_concurrent_plays: max_conc,
        })
    }

    fn dirty_limits(&self, cx: &App) -> bool {
        if !Model::global(cx).has_permission(self.ctx.server, perm::MANAGE_SERVER, cx) {
            return false;
        }
        let stored = self.stored_config(cx);
        match self.parsed_limits(cx) {
            Some(draft) => draft != stored,
            None => true,
        }
    }

    fn save_limits(&mut self, cx: &mut Context<Self>) {
        let Some(cfg) = self.parsed_limits(cx) else {
            toast_error(
                "Invalid soundboard limits",
                "Use: count 0–200, size 32–5120 KB, length 1–30 s, simultaneous 1–32.",
                cx,
            );
            return;
        };
        self.save.start((), cx, |this| &mut this.save);
        actions::soundboard::update_soundboard_config(self.ctx.server, cfg, cx);
    }

    fn reset_limits(&mut self, cx: &mut Context<Self>) {
        let stored = self.stored_config(cx);
        self.sync_limit_fields(&stored, cx);
        cx.notify();
    }

    fn pick_upload_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Choose audio file for soundboard".into()),
            filters: vec![gpui::PathFilter {
                name: "Audio files".into(),
                mime_types: vec![
                    "audio/wav".into(),
                    "audio/mpeg".into(),
                    "audio/ogg".into(),
                    "audio/opus".into(),
                    "audio/flac".into(),
                    "audio/mp4".into(),
                    "audio/aac".into(),
                    "audio/webm".into(),
                ],
                patterns: vec![
                    "*.wav".into(),
                    "*.mp3".into(),
                    "*.ogg".into(),
                    "*.opus".into(),
                    "*.flac".into(),
                    "*.m4a".into(),
                    "*.aac".into(),
                    "*.webm".into(),
                ],
            }],
        });
        let weak = cx.weak_entity();
        let window_handle = window.window_handle();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(paths))) = picked.await
                && let Some(path) = paths.into_iter().next()
            {
                let _ = window_handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |this, cx| {
                        let cfg = this.stored_config(cx);
                        let server = this.ctx.server;
                        let close_weak = cx.weak_entity();
                        let modal = cx.new(|cx| {
                            SoundboardEditorModal::new(
                                server,
                                cfg,
                                path,
                                move |_, cx| {
                                    let _ = close_weak.update(cx, |this, cx| {
                                        this.editor = None;
                                        cx.notify();
                                    });
                                },
                                window,
                                cx,
                            )
                        });
                        this.editor = Some(modal);
                        cx.notify();
                    });
                });
            }
        })
        .detach();
    }

    fn open_edit(&mut self, sound: &SoundboardSoundPayload, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| {
            let mut s = InputState::single_line(window, cx).placeholder("Sound name");
            s.set_value(&sound.name, cx);
            s.focus(window, cx);
            s
        });
        self.editing = Some(EditingSound {
            sound_id: sound.id,
            name,
            emoji: sound.emoji.clone().into(),
            emoji_picker: None,
            emoji_anchor: Rc::new(Cell::new(Bounds::default())),
            volume_percent: sound.volume_percent.clamp(10, 200),
        });
        cx.notify();
    }

    fn toggle_edit_emoji_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ref mut ed) = self.editing else { return };
        if ed.emoji_picker.is_some() {
            ed.emoji_picker = None;
            cx.notify();
            return;
        }
        let anchor = ed.emoji_anchor.clone();
        let pick_weak = cx.weak_entity();
        let close_weak = cx.weak_entity();
        let request = EmojiPickerRequest {
            anchor,
            on_pick: Rc::new(move |emoji, window, cx| {
                let _ = pick_weak.update(cx, |this, cx| {
                    if let Some(ref mut ed) = this.editing {
                        ed.emoji = emoji.trim().to_string().into();
                        ed.emoji_picker = None;
                        ed.name.update(cx, |s, cx| s.focus(window, cx));
                        cx.notify();
                    }
                });
            }),
            on_close: Rc::new(move |_, cx| {
                let _ = close_weak.update(cx, |this, cx| {
                    if let Some(ref mut ed) = this.editing {
                        ed.emoji_picker = None;
                        cx.notify();
                    }
                });
            }),
        };
        ed.emoji_picker = build_emoji_picker(request, window, cx);
        cx.notify();
    }

    fn commit_edit(&mut self, cx: &mut Context<Self>) {
        let Some(ed) = self.editing.take() else { return };
        let name = ed.name.read(cx).value().trim().to_string();
        if name.is_empty() {
            toast_error("Invalid name", "Sound name cannot be empty.", cx);
            self.editing = Some(ed);
            return;
        }
        let emoji = ed.emoji.trim().to_string();
        actions::soundboard::update_soundboard(
            self.ctx.server,
            ed.sound_id,
            name,
            emoji,
            ed.volume_percent,
            cx,
        );
        cx.notify();
    }
}

fn limit_field(
    id: &'static str,
    label: &'static str,
    unit: &'static str,
    hint: &'static str,
    input: &Entity<InputState>,
    cx: &App,
) -> gpui::Div {
    let theme = cx.theme();
    div()
        .flex_1()
        .min_w(px(140.))
        .flex()
        .flex_col()
        .gap_1()
        .child(Label::new(label).size(11.5).weight(500.).color(theme.color_text_secondary))
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div().flex_1().child(
                        InputBox::new(id, input)
                            .text(13., 400)
                            .pad(10., 6.)
                            .bg(theme.color_bg_light)
                            .no_ring(),
                    ),
                )
                .when(!unit.is_empty(), |this| {
                    this.child(Label::new(unit).size(12.).color(theme.color_text_muted))
                }),
        )
        .child(Label::new(hint).size(10.5).color(theme.color_text_muted))
}

impl Render for SoundboardTab {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = Model::global(cx).clone();
        let server = self.ctx.server;
        let can_manage_sb = model.has_permission(server, perm::MANAGE_SOUNDBOARD, cx);
        let can_manage_server = model.has_permission(server, perm::MANAGE_SERVER, cx);

        let (sounds, cfg, total_bytes) = model
            .community(server, cx)
            .map(|c| {
                let sb = c.soundboard.read(cx);
                (sb.sounds.clone(), sb.config.clone(), sb.total_bytes())
            })
            .unwrap_or_else(|| (Vec::new(), SoundboardConfigPayload::default(), 0));

        let at_cap = cfg.max_sounds <= 0 || sounds.len() as i32 >= cfg.max_sounds;
        let query = self.search.read(cx).value().trim().to_ascii_lowercase();
        let filtered: Vec<SoundboardSoundPayload> = if query.is_empty() {
            sounds.clone()
        } else {
            sounds
                .iter()
                .filter(|s| s.name.to_ascii_lowercase().contains(&query))
                .cloned()
                .collect()
        };

        let theme = cx.theme();
        let sb_blue = theme.color_soundboard;
        let border = theme.color_border;
        let divider = theme.color_border_divider;
        let bg_card = theme.color_bg_light;
        let text_bright = theme.color_text_bright;
        let text_primary = theme.color_text_primary;
        let text_secondary = theme.color_text_secondary;
        let text_muted = theme.color_text_muted;
        let error = theme.color_error;
        let radius_md = theme.radius_md;
        let radius_sm = theme.radius_sm;

        // 1. Header + Upload button
        let header = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        Label::new("Soundboard")
                            .font(FontRole::Display)
                            .size(16.)
                            .weight(600.)
                            .color(text_bright),
                    )
                    .child(
                        Label::new(SharedString::from(format!(
                            "{} / {} sounds · {} used",
                            sounds.len(),
                            cfg.max_sounds,
                            format_size(total_bytes.max(0) as u64)
                        )))
                        .size(12.)
                        .color(text_muted),
                    ),
            )
            .when(can_manage_sb, |this| {
                this.child(
                    div()
                        .id("sb-upload-btn-tip")
                        .tooltip(title_tooltip(if at_cap {
                            "Server soundboard count limit reached"
                        } else {
                            "Upload and crop a custom audio file"
                        }))
                        .child(
                            Button::new("sb-upload-btn", "Upload Sound")
                                .variant(ButtonVariant::Primary)
                                .icon(IconName::ComposerUpload)
                                .disabled(at_cap)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.pick_upload_file(window, cx);
                                })),
                        ),
                )
            });

        // 2. Server Limits section (editable for MANAGE_SERVER, summary for others)
        let limits_section = if can_manage_server {
            div()
                .flex()
                .flex_col()
                .gap_2p5()
                .rounded(radius_md)
                .border_1()
                .border_color(border)
                .p_3p5()
                .child(
                    Label::new("SERVER LIMITS")
                        .font(FontRole::Section)
                        .size(11.)
                        .weight(600.)
                        .tracking(0.06)
                        .color(text_muted),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_3()
                        .child(limit_field("sb-limit-count", "Max sounds", "", "0–200 clips", &self.max_sounds, cx))
                        .child(limit_field("sb-limit-size", "Max file size", "KB", "32–5120 KB", &self.max_file_kb, cx))
                        .child(limit_field("sb-limit-dur", "Max length", "s", "1–30 seconds", &self.max_duration_s, cx))
                        .child(limit_field("sb-limit-conc", "Max simultaneous", "", "1–32 per channel", &self.max_concurrent, cx)),
                )
        } else {
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .rounded(radius_md)
                .border_1()
                .border_color(border)
                .px_3()
                .py_2()
                .child(
                    Label::new(SharedString::from(format!(
                        "Limits: {} sounds · {} max · {:.0}s max length · {} simultaneous",
                        cfg.max_sounds,
                        format_size(cfg.max_file_bytes.max(0) as u64),
                        cfg.max_duration_ms as f64 / 1000.0,
                        cfg.max_concurrent_plays
                    )))
                    .size(12.)
                    .color(text_muted),
                )
        };

        // 3. Sounds list
        let search_row = (!sounds.is_empty()).then(|| {
            TextField::new("sb-settings-search")
                .editor(&self.search)
                .leading_icon(IconName::SettingsSearch)
        });

        let rows: Vec<AnyElement> = filtered
            .into_iter()
            .map(|s| {
                let s_play = s.clone();
                let s_edit = s.clone();
                let s_del = s.clone();
                let sid = s.id;
                let uname = user_name(s.uploader_uid, &SharedString::from(s.uploader_name.clone()), cx);
                let uploader = display_name(Some(server), s.uploader_uid, &uname, cx);
                let meta = format!(
                    "{:.1}s · {} · {}% · by {}",
                    s.duration_ms as f32 / 1000.0,
                    format_size(s.size_bytes.max(0) as u64),
                    s.volume_percent,
                    uploader
                );
                div()
                    .id(("sb-row", sid as u64))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .px_3()
                    .py_2p5()
                    .hover(|st| st.bg(theme.color_row_hover))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .id(("sb-row-play", sid as u64))
                                    .flex()
                                    .flex_none()
                                    .size(px(30.))
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius_md)
                                    .bg(bg_card)
                                    .border_1()
                                    .border_color(border)
                                    .cursor_pointer()
                                    .hover(move |st| st.border_color(sb_blue))
                                    .tooltip(title_tooltip("Preview sound"))
                                    .on_click(move |_: &ClickEvent, _, cx| {
                                        actions::soundboard::preview_sound(server, s_play.clone(), cx);
                                    })
                                    .child(Icon::new(IconName::ContentPlay).size(px(13.)).color(sb_blue)),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .flex_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .when(!s.emoji.is_empty(), |el| {
                                                el.child(Label::new(SharedString::from(s.emoji.clone())).size(14.).emoji(14.))
                                            })
                                            .child(
                                                Label::new(SharedString::from(s.name.clone()))
                                                    .font(FontRole::Sans)
                                                    .size(13.)
                                                    .weight(400.)
                                                    .color(text_primary)
                                                    .truncate(),
                                            ),
                                    )
                                    .child(Label::new(meta).size(11.5).color(text_muted).truncate()),
                            ),
                    )
                    .when(can_manage_sb, |this| {
                        this.child(
                            div()
                                .flex()
                                .flex_none()
                                .items_center()
                                .gap_1()
                                .child(
                                    div()
                                        .id(("sb-row-edit", sid as u64))
                                        .flex()
                                        .size(px(28.))
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius_sm)
                                        .cursor_pointer()
                                        .hover(|st| st.bg(theme.color_surface_hover))
                                        .tooltip(title_tooltip("Edit sound"))
                                        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                            this.open_edit(&s_edit, window, cx);
                                        }))
                                        .child(Icon::new(IconName::SettingsPencil).size(px(14.)).color(text_secondary)),
                                )
                                .child(
                                    div()
                                        .id(("sb-row-del", sid as u64))
                                        .flex()
                                        .size(px(28.))
                                        .items_center()
                                        .justify_center()
                                        .rounded(radius_sm)
                                        .cursor_pointer()
                                        .hover(move |st| st.bg(error.opacity(0.14)))
                                        .tooltip(title_tooltip("Delete sound"))
                                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                            this.delete_confirm = Some(s_del.clone());
                                            cx.notify();
                                        }))
                                        .child(Icon::new(IconName::SettingsTrash).size(px(14.)).color(error)),
                                ),
                        )
                    })
                    .into_any_element()
            })
            .collect();

        let list_box = if sounds.is_empty() {
            div()
                .rounded(radius_md)
                .border_1()
                .border_color(border)
                .py_8()
                .px_4()
                .flex()
                .flex_col()
                .items_center()
                .gap_1p5()
                .child(Icon::new(IconName::SettingsMusic).size(px(24.)).color(text_muted))
                .child(Label::new("No soundboard clips yet").size(13.5).weight(500.).color(text_secondary))
                .child(
                    Label::new(if can_manage_sb {
                        "Click \"Upload Sound\" above to add and crop custom audio clips."
                    } else {
                        "Members with Manage Soundboard permission can upload clips here."
                    })
                    .size(12.)
                    .color(text_muted),
                )
        } else if rows.is_empty() {
            div()
                .rounded(radius_md)
                .border_1()
                .border_color(border)
                .py_6()
                .flex()
                .justify_center()
                .child(Label::new("No sounds match your search.").size(13.).color(text_muted))
        } else {
            let mut out = div().flex().flex_col().rounded(radius_md).border_1().border_color(border);
            let n = rows.len();
            for (i, row) in rows.into_iter().enumerate() {
                out = out.child(row);
                if i + 1 < n {
                    out = out.child(div().h(px(1.)).bg(divider));
                }
            }
            out
        };

        // 4. Edit modal (if open)
        let edit_picker_layer = self.editing.as_ref().and_then(|ed| {
            let view = ed.emoji_picker.clone()?;
            let anchor = ed.emoji_anchor.get();
            let area = decibell_ui::popover::visible_window_bounds(window, cx);
            let (width, height, gap) = (px(EMOJI_PICKER_SIZE.0), px(EMOJI_PICKER_SIZE.1), px(8.));
            let top = if area.bottom() - anchor.bottom() >= height + gap * 2. {
                anchor.bottom() + gap
            } else if anchor.top() - area.top() >= height + gap * 2. {
                anchor.top() - gap - height
            } else {
                (area.bottom() - height - gap).max(area.top() + gap)
            };
            let left = (anchor.right() - width)
                .max(area.left() + gap)
                .min(area.right() - width - gap);
            Some(decibell_ui::layer(2, anchored().position(point(left, top)).child(view)).into_any_element())
        });
        let edit_modal = self.editing.as_ref().map(|ed| {
            let vol = ed.volume_percent;
            let has_emoji = !ed.emoji.is_empty();
            let chosen_emoji = ed.emoji.clone();
            let emoji_anchor = ed.emoji_anchor.clone();
            let picker_open = ed.emoji_picker.is_some();
            let enter_weak = cx.weak_entity();
            let hover_bg = theme.color_surface_hover;
            Modal::new("sb-edit-modal", true)
                .when(!picker_open, |m| {
                    m.on_enter(move |_, cx| {
                        let _ = enter_weak.update(cx, |this, cx| this.commit_edit(cx));
                    })
                })
                .on_close(cx.listener(|this, _, _, cx| {
                    if let Some(ref mut ed) = this.editing
                        && ed.emoji_picker.is_some()
                    {
                        ed.emoji_picker = None;
                        cx.notify();
                        return;
                    }
                    this.editing = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .occlude()
                        .w(px(400.))
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(border)
                        .bg(theme.color_bg_secondary)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .p_5()
                        .child(Label::new("Edit Sound").font(FontRole::Display).size(15.).weight(600.).color(text_bright))
                        .child(
                            div()
                                .flex()
                                .items_end()
                                .gap_3()
                                .child(
                                    div()
                                        .flex_1()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(Label::new("NAME").size(11.).weight(600.).color(text_muted))
                                        .child(InputBox::new("sb-edit-name", &ed.name).text(13., 400).pad(10., 7.).bg(bg_card)),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(Label::new("EMOJI").size(11.).weight(600.).color(text_muted))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap_1()
                                                .child(
                                                    div()
                                                        .id("sb-edit-emoji-btn")
                                                        .relative()
                                                        .flex()
                                                        .h(px(34.))
                                                        .min_w(px(44.))
                                                        .px_2p5()
                                                        .items_center()
                                                        .justify_center()
                                                        .rounded(radius_sm)
                                                        .border_1()
                                                        .border_color(if picker_open { sb_blue } else { border })
                                                        .bg(bg_card)
                                                        .cursor_pointer()
                                                        .hover(move |s| s.bg(hover_bg))
                                                        .tooltip(title_tooltip(if has_emoji { "Change emoji" } else { "Pick an emoji (optional)" }))
                                                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                                            this.toggle_edit_emoji_picker(window, cx);
                                                        }))
                                                        .child(
                                                            canvas(move |b, _, _| emoji_anchor.set(b), |_, _, _, _| {})
                                                                .absolute()
                                                                .size_full(),
                                                        )
                                                        .child(if has_emoji {
                                                            Label::new(chosen_emoji.clone()).size(18.).line_height(18.).into_any_element()
                                                        } else {
                                                            Icon::new(IconName::ShellSmile).size(px(17.)).color(text_muted).into_any_element()
                                                        }),
                                                )
                                                .when(has_emoji, |el| {
                                                    el.child(
                                                        div()
                                                            .id("sb-edit-emoji-clear")
                                                            .flex()
                                                            .size(px(34.))
                                                            .items_center()
                                                            .justify_center()
                                                            .rounded(radius_sm)
                                                            .border_1()
                                                            .border_color(border)
                                                            .bg(bg_card)
                                                            .cursor_pointer()
                                                            .hover(move |s| s.bg(hover_bg))
                                                            .tooltip(title_tooltip("Remove emoji"))
                                                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                                                if let Some(ref mut ed) = this.editing {
                                                                    ed.emoji = SharedString::default();
                                                                    cx.notify();
                                                                }
                                                            }))
                                                            .child(Icon::new(IconName::Close).size(px(13.)).color(text_muted)),
                                                    )
                                                }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1p5()
                                .child(
                                    div()
                                        .flex()
                                        .justify_between()
                                        .child(Label::new("DEFAULT VOLUME").size(11.).weight(600.).color(text_muted))
                                        .child(Label::new(SharedString::from(format!("{vol}%"))).size(11.5).color(text_primary)),
                                )
                                .child(
                                    Slider::new("sb-edit-volume", vol as f32, 10.0, 200.0)
                                        .ticks([100.0])
                                        .on_change(cx.listener(|this, v: &f32, _, cx| {
                                            if let Some(ref mut ed) = this.editing {
                                                let pct = if (*v - 100.0).abs() <= 4.0 { 100 } else { v.round() as i32 };
                                                ed.volume_percent = pct.clamp(10, 200);
                                                cx.notify();
                                            }
                                        })),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("sb-edit-cancel", "Cancel")
                                        .variant(ButtonVariant::Ghost)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.editing = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("sb-edit-save", "Save")
                                        .variant(ButtonVariant::Primary)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.commit_edit(cx);
                                        })),
                                ),
                        ),
                )
        });

        // 5. Delete confirmation modal (if open)
        let delete_modal = self.delete_confirm.clone().map(|sound| {
            let sid = sound.id;
            let sname = sound.name.clone();
            Modal::new("sb-delete-confirm", true)
                .on_close(cx.listener(|this, _, _, cx| {
                    this.delete_confirm = None;
                    cx.notify();
                }))
                .child(
                    div()
                        .occlude()
                        .w(px(380.))
                        .rounded(theme.radius_lg)
                        .border_1()
                        .border_color(border)
                        .bg(theme.color_bg_secondary)
                        .shadow_lg()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .p_5()
                        .child(Label::new("Delete Sound").font(FontRole::Display).size(15.).weight(600.).color(text_bright))
                        .child(
                            Label::new(SharedString::from(format!(
                                "Delete \"{sname}\"? Members will no longer be able to play it."
                            )))
                            .size(13.)
                            .color(text_secondary),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .child(
                                    Button::new("sb-del-cancel", "Cancel")
                                        .variant(ButtonVariant::Ghost)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                            this.delete_confirm = None;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("sb-del-ok", "Delete")
                                        .variant(ButtonVariant::Danger)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                            this.delete_confirm = None;
                                            actions::soundboard::delete_soundboard(server, sid, cx);
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
        });

        let dirty = self.dirty_limits(cx);
        let save_bar = (dirty || self.save.saving()).then(|| {
            SaveBar::new("sb-limits-save-bar", &self.ctx.scroll, true, self.ctx.nudge.get())
                .saving(self.save.saving())
                .on_reset(cx.listener(|this, _: &ClickEvent, _, cx| this.reset_limits(cx)))
                .on_save(cx.listener(|this, _: &ClickEvent, _, cx| this.save_limits(cx)))
        });

        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(header)
            .child(limits_section)
            .children(search_row)
            .child(list_box)
            .children(save_bar)
            .children(self.editor.clone())
            .children(edit_modal)
            .children(edit_picker_layer)
            .children(delete_modal)
    }
}
