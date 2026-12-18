//! Settings → Sounds: master notification volume, per-sound on/off toggles, preview
//! buttons, and custom audio file overrides (WAV, MP3, OGG, Opus, FLAC, M4A, AAC).

use std::collections::HashMap;
use std::path::Path;

use decibell_common::Watch;
use decibell_core::config::AppSettings;
use decibell_model::actions::sounds::{self, custom_sound_path, is_sound_enabled};
use decibell_model::live::{Sound, SoundCategory};
use decibell_model::Model;
use decibell_ui::{
    ActiveTheme as _, Badge, BadgeTone, Button, ButtonSize, ButtonVariant, IconButton, IconName, Label, LinkButton,
    ScrollHandle, Slider, Switch, title_tooltip,
};
use gpui::{AnyElement, App, Context, IntoElement, PathPromptOptions, Render, SharedString, Window, div, prelude::*, px};

use super::TabId;
use crate::hooks::SettingsHooks;
use crate::rows::section_label;
use crate::window::CloseLink;

/// What the Sounds tab renders from `AppSettings`, compared on every change to avoid
/// unnecessary redraws.
#[derive(Clone, PartialEq)]
struct Shown {
    volume_pct: u32,
    desktop_notifications_enabled: bool,
    hide_notification_preview: bool,
    enabled: [bool; Sound::COUNT],
    custom: HashMap<Sound, String>,
    /// True when at least one setting differs from the out-of-the-box defaults.
    modified: bool,
}

fn shown(s: &AppSettings) -> Shown {
    let volume_pct = (s.notification_volume.clamp(0.0, 2.0) * 100.0).round() as u32;
    let enabled = std::array::from_fn(|i| is_sound_enabled(s, Sound::ALL[i]));
    let mut custom = HashMap::new();
    for sound in Sound::ALL {
        if let Some(path) = custom_sound_path(s, sound) {
            custom.insert(sound, path.to_string());
        }
    }
    let modified = volume_pct != 100 || enabled.iter().any(|&on| !on) || !custom.is_empty();
    Shown {
        volume_pct,
        desktop_notifications_enabled: s.desktop_notifications_enabled,
        hide_notification_preview: s.hide_notification_preview,
        enabled,
        custom,
        modified,
    }
}

fn filename_of(path: &str) -> SharedString {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
        .to_string()
        .into()
}

pub struct SoundsTab {
    scroll: ScrollHandle,
    close: CloseLink,
    shown: Shown,
    _watch: Watch,
}

impl SoundsTab {
    pub fn new(close: CloseLink, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let mut watch = Watch::new();
        watch.store_if(&model.settings, cx, |this: &mut SoundsTab, s, _| {
            let next = shown(s.get());
            std::mem::replace(&mut this.shown, next.clone()) != next
        });
        let initial = shown(model.settings.read(cx).get());
        Self { scroll: ScrollHandle::new(), close, shown: initial, _watch: watch }
    }

    fn pick_custom_file(&mut self, sound: Sound, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(format!("Choose sound file for {}", sound.label()).into()),
            filters: vec![
                gpui::PathFilter {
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
                },
                gpui::PathFilter { name: "All files".into(), mime_types: Vec::new(), patterns: vec!["*".into()] },
            ],
        });
        let validator = SettingsHooks::get(cx).sound_validator.clone();
        cx.spawn(async move |_, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(path) = paths.into_iter().next() else { return };

            // Validate off the UI thread so corrupt/unsupported files show a toast instead of
            // breaking the user's sound config.
            let validation = if let Some(validate) = validator {
                let p = path.clone();
                cx.background_executor().spawn(async move { validate(&p) }).await
            } else if path.is_file() {
                Ok(())
            } else {
                Err("File does not exist".into())
            };

            cx.update(|cx| match validation {
                Ok(()) => {
                    sounds::set_custom_sound(sound, Some(path.display().to_string()), cx);
                    sounds::preview_sound(sound, cx);
                }
                Err(err) => {
                    if let Some(model) = cx.try_global::<Model>().cloned() {
                        model.toasts.update(cx, |t, cx| {
                            t.error("Couldn't use sound file", Some(SharedString::from(err)), cx);
                        });
                    }
                }
            });
        })
        .detach();
    }

    fn volume_card(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let pct = self.shown.volume_pct;
        let show_reset = pct != 100;
        let slider = Slider::new("sounds-notification-volume", pct as f32, 0., 200.)
            .step(1.)
            .fill()
            .ticks([100.])
            .on_change(|v: &f32, _, cx| {
                let next = v.round().clamp(0., 200.) as f64 / 100.0;
                sounds::set_notification_volume(next, cx);
            });
        decibell_shell::probes::text("sounds-notification-volume-value", &SharedString::from(format!("{pct}%")));

        div()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_light)
            .p_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(Label::new("Notification Volume").size(14.).weight(500.).color(theme.color_text_primary))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2p5()
                            .when(show_reset, |this| {
                                this.child(
                                    LinkButton::new("sounds-notification-volume-reset", "Reset")
                                        .size(11.)
                                        .weight(500.)
                                        .recolor()
                                        .probe("sounds-notification-volume-reset")
                                        .on_click(|_, _, cx| sounds::set_notification_volume(1.0, cx)),
                                )
                            })
                            .child(Badge::new(format!("{pct}%")).tone(BadgeTone::Value)),
                    ),
            )
            .child(
                div().mt_1().child(
                    Label::new("Master volume for chat notifications, voice cues, stream alerts, and call ringtones.")
                        .size(12.)
                        .line_height(12. * 1.5)
                        .color(theme.color_text_muted),
                ),
            )
            .child(
                div()
                    .mt_2p5()
                    .py(px(5.))
                    .relative()
                    .children(decibell_shell::probes::probe("sounds-notification-volume"))
                    .child(slider),
            )
            .into_any_element()
    }

    fn desktop_notifications_card(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let enabled = self.shown.desktop_notifications_enabled;
        let hide_preview = self.shown.hide_notification_preview;

        let row = |id: &'static str, title: &'static str, desc: &'static str, checked: bool, disabled: bool, on_toggle: Box<dyn Fn(&mut App)>| {
            let title_color = if disabled { theme.color_text_muted } else { theme.color_text_primary };
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_4()
                .py_3()
                .when(disabled, |d| d.opacity(0.55))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(Label::new(title).size(14.).weight(500.).color(title_color))
                        .child(
                            div().mt_0p5().child(
                                Label::new(desc)
                                    .size(12.)
                                    .line_height(12. * 1.45)
                                    .color(theme.color_text_muted),
                            ),
                        ),
                )
                .child(
                    Switch::new(id, checked)
                        .disabled(disabled)
                        .on_toggle(move |_, _, cx| on_toggle(cx)),
                )
        };

        div()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(theme.color_bg_light)
            .child(row(
                "desktop-notifications-enabled",
                "Desktop notifications",
                "Show native OS notification banners for messages and mentions when Decibell isn't focused.",
                enabled,
                false,
                Box::new(move |cx| {
                    if let Some(model) = cx.try_global::<Model>().cloned() {
                        model.settings.update(cx, |s, cx| s.change(|c| c.desktop_notifications_enabled = !enabled, cx));
                    }
                }),
            ))
            .child(div().h(px(1.)).bg(theme.color_border_divider))
            .child(row(
                "desktop-notifications-hide-preview",
                "Hide message content in desktop notifications",
                "Show only the sender and channel in desktop banners without displaying message text.",
                hide_preview,
                !enabled,
                Box::new(move |cx| {
                    if let Some(model) = cx.try_global::<Model>().cloned() {
                        model.settings.update(cx, |s, cx| s.change(|c| c.hide_notification_preview = !hide_preview, cx));
                    }
                }),
            ))
            .into_any_element()
    }

    fn sound_row(&self, sound: Sound, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let enabled = self.shown.enabled[sound as usize];
        let custom = self.shown.custom.get(&sound);
        let custom_missing = custom.is_some_and(|p| !Path::new(p).is_file());
        let bg = theme.color_bg_light;
        let bg_hover = theme.color_bg_lighter;
        let title_color = if enabled { theme.color_text_primary } else { theme.color_text_muted };
        let id = sound.id();

        let source_badge: Option<AnyElement> = custom.map(|path| {
            let name = filename_of(path);
            if custom_missing {
                div()
                    .id(("sound-missing", sound as usize))
                    .rounded(theme.radius_sm)
                    .bg(theme.color_danger.opacity(0.14))
                    .px_1p5()
                    .py_0p5()
                    .tooltip(title_tooltip(format!("Missing file (falling back to default): {path}")))
                    .child(Label::new("Missing file").size(11.).weight(500.).color(theme.color_danger).nowrap())
                    .into_any_element()
            } else {
                div()
                    .id(("sound-custom", sound as usize))
                    .max_w(px(160.))
                    .overflow_hidden()
                    .rounded(theme.radius_sm)
                    .bg(theme.color_accent.opacity(0.14))
                    .px_1p5()
                    .py_0p5()
                    .tooltip(title_tooltip(format!("Custom sound: {path}")))
                    .child(Label::new(name).size(11.).weight(500.).color(theme.color_accent).truncate())
                    .into_any_element()
            }
        });

        let preview = div()
            .id(("sound-preview-wrap", sound as usize))
            .tooltip(title_tooltip("Preview sound"))
            .child(
                IconButton::new(("sound-preview", sound as usize), IconName::ContentPlay)
                    .color(theme.color_text_secondary, theme.color_text_primary)
                    .on_click(move |_, _, cx| sounds::preview_sound(sound, cx)),
            );

        let choose_label = if custom.is_some() { "Change" } else { "Replace" };
        let choose = div()
            .id(("sound-choose-wrap", sound as usize))
            .tooltip(title_tooltip("Choose a custom audio file (WAV, MP3, OGG, Opus, FLAC, M4A)"))
            .child(
                Button::new(("sound-choose", sound as usize), choose_label)
                    .variant(ButtonVariant::QuietOutline)
                    .size(ButtonSize::Sm)
                    .probe(format!("sound-choose:{id}"))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_custom_file(sound, cx))),
            );

        let reset = custom.is_some().then(|| {
            LinkButton::new(("sound-reset", sound as usize), "Reset")
                .size(12.)
                .weight(500.)
                .recolor()
                .probe(format!("sound-reset:{id}"))
                .on_click(move |_, _, cx| {
                    sounds::set_custom_sound(sound, None, cx);
                    sounds::preview_sound(sound, cx);
                })
        });

        let toggle = Switch::new(("sound-toggle", sound as usize), enabled)
            .probe(format!("sound-toggle:{id}"))
            .on_toggle(move |_, _, cx| sounds::set_sound_enabled(sound, !enabled, cx));

        div()
            .id(("sound-row", sound as usize))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(theme.color_border_divider)
            .bg(bg)
            .hover(move |style| style.bg(bg_hover))
            .px_4()
            .py_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(Label::new(sound.label()).size(14.).weight(500.).color(title_color).nowrap())
                            .children(source_badge),
                    )
                    .child(
                        div().mt_0p5().child(
                            Label::new(sound.description())
                                .size(12.)
                                .line_height(12. * 1.45)
                                .color(theme.color_text_muted),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .child(preview)
                    .children(reset)
                    .child(choose)
                    .child(div().ml_1().child(toggle)),
            )
            .into_any_element()
    }
}

impl Render for SoundsTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut body = div().flex().flex_col().gap_6().child(
            div()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .mb_2p5()
                        .child(
                            div().pl_0p5().child(
                                Label::new("VOLUME")
                                    .size(11.)
                                    .weight(600.)
                                    .tracking(0.07)
                                    .color(cx.theme().color_text_muted),
                            ),
                        )
                        .when(self.shown.modified, |this| {
                            this.child(
                                LinkButton::new("sounds-reset-all", "Reset all to defaults")
                                    .size(12.)
                                    .weight(500.)
                                    .recolor()
                                    .probe("sounds-reset-all")
                                    .on_click(|_, _, cx| sounds::reset_all_sounds(cx)),
                            )
                        }),
                )
                .child(self.volume_card(cx)),
        )
        .child(
            div()
                .child(section_label("Desktop Notifications", true, cx))
                .child(self.desktop_notifications_card(cx)),
        );

        for cat in SoundCategory::ALL {
            let rows: Vec<AnyElement> = Sound::ALL
                .into_iter()
                .filter(|s| s.category() == cat)
                .map(|s| self.sound_row(s, cx))
                .collect();
            body = body.child(
                div()
                    .child(section_label(cat.label(), true, cx))
                    .child(div().flex().flex_col().gap_2().children(rows)),
            );
        }

        super::pane(TabId::Sounds, &self.scroll, &self.close).child(body)
    }
}
