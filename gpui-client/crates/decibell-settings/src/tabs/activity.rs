//! Settings → Activity: live activity preview, source toggles (games, music/media,
//! Rich Presence IPC, Discord IPC compatibility), and registered game overrides
//! (add from running apps, inline rename, hide from detection, remove).

use std::time::Duration;

use decibell_common::{ActivityCard, Watch, now_unix_secs};
use decibell_core::activity::RunningApp;
use decibell_core::config::RegisteredGame;
use decibell_model::live::presence::OwnStatus;
use decibell_model::{Model, actions};
use decibell_text::input::{InputEvent, InputState, TextInput};
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, FontRole, Icon, IconName, Label, ScrollHandle, Select,
    SelectOption, SelectSize, TextField, title_tooltip,
};
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, IntoElement, Render, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};

use super::TabId;
use crate::rows::{ToggleRow, card, section_label};
use crate::window::CloseLink;

#[derive(Clone, PartialEq, Eq)]
struct Shown {
    enabled: bool,
    games_enabled: bool,
    media_enabled: bool,
    ipc_enabled: bool,
    discord_ipc_compat: bool,
    registered_games: Vec<RegisteredGame>,
}

fn shown(s: &decibell_core::config::AppSettings) -> Shown {
    Shown {
        enabled: s.activity_enabled,
        games_enabled: s.activity_games_enabled,
        media_enabled: s.activity_media_enabled,
        ipc_enabled: s.activity_ipc_enabled,
        discord_ipc_compat: s.activity_discord_ipc_compat,
        registered_games: s.registered_games.clone(),
    }
}

pub struct ActivityTab {
    scroll: ScrollHandle,
    close: CloseLink,
    shown: Shown,
    running_apps: Vec<RunningApp>,
    selected_exe: Option<String>,
    loading_apps: bool,
    editing_exe: Option<String>,
    edit_input: Entity<InputState>,
    activity_timer: Option<Task<()>>,
    _watch: Watch,
    _subscriptions: Vec<Subscription>,
}

impl ActivityTab {
    pub fn new(close: CloseLink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let edit_input = cx.new(|cx| InputState::single_line(window, cx).placeholder("Game display name"));
        let mut watch = Watch::new();
        watch
            .store_if(&model.settings, cx, |this: &mut ActivityTab, s, _| {
                let next = shown(s.get());
                std::mem::replace(&mut this.shown, next.clone()) != next
            })
            .store(&model.live.presence.own, cx);
        let subscriptions = vec![
            cx.observe(&model.live.presence.own, |this, _, cx| this.follow_activity_timer(cx)),
            cx.subscribe(&edit_input, |this, _, event: &InputEvent, cx| match event {
                InputEvent::Submit => this.commit_edit(cx),
                InputEvent::Escape => this.cancel_edit(cx),
                _ => {}
            }),
        ];
        let mut this = Self {
            scroll: ScrollHandle::new(),
            close,
            shown: shown(model.settings.read(cx).get()),
            running_apps: Vec::new(),
            selected_exe: None,
            loading_apps: false,
            editing_exe: None,
            edit_input,
            activity_timer: None,
            _watch: watch,
            _subscriptions: subscriptions,
        };
        this.follow_activity_timer(cx);
        this.refresh_running_apps(cx);
        this
    }

    fn follow_activity_timer(&mut self, cx: &mut Context<Self>) {
        let own = Model::global(cx).live.presence.own.read(cx);
        let needs_tick = own.status != OwnStatus::Invisible
            && own.activities.iter().any(|a| a.started_at > 0);
        if !needs_tick {
            self.activity_timer = None;
            return;
        }
        if self.activity_timer.is_some() {
            return;
        }
        self.activity_timer = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |_, cx| cx.notify()).is_err() {
                    return;
                }
            }
        }));
    }

    fn refresh_running_apps(&mut self, cx: &mut Context<Self>) {
        if self.loading_apps {
            return;
        }
        self.loading_apps = true;
        cx.notify();
        let req = actions::presence::list_running_apps();
        cx.spawn(async move |this, cx| {
            let apps = req.await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.loading_apps = false;
                if let Some(sel) = &this.selected_exe {
                    if !apps.iter().any(|a| &a.exe_key == sel) {
                        this.selected_exe = None;
                    }
                }
                this.running_apps = apps;
                cx.notify();
            });
        })
        .detach();
    }

    fn add_selected_app(&mut self, cx: &mut Context<Self>) {
        let Some(exe_key) = self.selected_exe.clone() else {
            return;
        };
        let Some(app) = self.running_apps.iter().find(|a| a.exe_key == exe_key).cloned() else {
            return;
        };
        change(cx, move |v| {
            if let Some(existing) = v.registered_games.iter_mut().find(|g| g.exe_key == app.exe_key) {
                existing.hidden = false;
            } else {
                v.registered_games.push(RegisteredGame {
                    exe_key: app.exe_key,
                    display_name: app.display_name,
                    hidden: false,
                    icon: if app.already_detected { "game" } else { "app" }.to_string(),
                });
            }
        });
        self.selected_exe = None;
        cx.notify();
    }

    fn start_edit(&mut self, exe_key: String, current_name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.editing_exe = Some(exe_key);
        self.edit_input.update(cx, |state, cx| {
            state.set_value(&current_name, cx);
            state.focus(window, cx);
        });
        cx.notify();
    }

    fn commit_edit(&mut self, cx: &mut Context<Self>) {
        let Some(exe_key) = self.editing_exe.take() else {
            return;
        };
        let next_name = self.edit_input.read(cx).value().trim().to_string();
        if !next_name.is_empty() {
            change(cx, move |v| {
                if let Some(g) = v.registered_games.iter_mut().find(|g| g.exe_key == exe_key) {
                    g.display_name = next_name;
                }
            });
        }
        cx.notify();
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.editing_exe.take().is_some() {
            cx.notify();
        }
    }
}

fn change(cx: &mut App, f: impl FnOnce(&mut decibell_core::config::AppSettings)) {
    let settings = Model::global(cx).settings.clone();
    settings.update(cx, |s, cx| s.change(f, cx));
}

fn toggle_hidden(exe_key: String, cx: &mut App) {
    change(cx, move |v| {
        if let Some(g) = v.registered_games.iter_mut().find(|g| g.exe_key == exe_key) {
            g.hidden = !g.hidden;
        }
    });
}

fn remove_game(exe_key: String, cx: &mut App) {
    change(cx, move |v| {
        v.registered_games.retain(|g| g.exe_key != exe_key);
    });
}

fn set_game_icon(exe_key: String, icon: &'static str, cx: &mut App) {
    change(cx, move |v| {
        if let Some(g) = v.registered_games.iter_mut().find(|g| g.exe_key == exe_key) {
            g.icon = icon.to_string();
        }
    });
}

const ICON_CHOICES: &[(&str, &str, IconName)] = &[
    ("game", "Game", IconName::SettingsGamepad),
    ("app", "Application", IconName::ActivityApp),
    ("code", "Code / IDE", IconName::ActivityCode),
    ("creative", "Creative", IconName::ActivityCreative),
    ("music", "Audio / Music", IconName::SettingsMusic),
];

fn normalize_icon_choice(icon: &str) -> &'static str {
    match icon.trim().to_ascii_lowercase().as_str() {
        "app" => "app",
        "code" => "code",
        "creative" => "creative",
        "music" => "music",
        _ => "game",
    }
}

impl Render for ActivityTab {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.shown.clone();
        let own = Model::global(cx).live.presence.own.read(cx);
        let invisible = own.status == OwnStatus::Invisible;
        let own_activities = own.activities.clone();
        let theme = cx.theme();
        let (primary, secondary, muted, divider, bg_dark, radius_md, radius_sm, accent, accent_soft, hover_bg, err) = (
            theme.color_text_primary,
            theme.color_text_secondary,
            theme.color_text_muted,
            theme.color_border_divider,
            theme.color_bg_dark,
            theme.radius_md,
            theme.radius_sm,
            theme.color_accent,
            theme.color_accent_soft,
            theme.color_surface_hover,
            theme.color_error,
        );

        // 1. Currently detected section
        let preview_section = div()
            .flex()
            .flex_col()
            .child(section_label("Currently detected", true, cx))
            .child(if !s.enabled {
                card(cx)
                    .px_4()
                    .py_3p5()
                    .child(
                        Label::new("Activity sharing is turned off. Nothing is being detected or sent.")
                            .size(12.5)
                            .line_height(12.5 * 1.5)
                            .color(muted),
                    )
                    .into_any_element()
            } else if invisible {
                card(cx)
                    .px_4()
                    .py_3p5()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::SettingsUiEyeOff).size(px(15.)).color(muted))
                    .child(
                        Label::new("Your activity is hidden while your status is set to Invisible.")
                            .size(12.5)
                            .line_height(12.5 * 1.5)
                            .color(muted),
                    )
                    .into_any_element()
            } else if !own_activities.is_empty() {
                let now = now_unix_secs();
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .children(own_activities.into_iter().map(|act| ActivityCard::new(act, now)))
                    .into_any_element()
            } else {
                card(cx)
                    .px_4()
                    .py_3p5()
                    .child(
                        Label::new(
                            "No activity detected right now. Launch a game, play music, or connect a Rich Presence app.",
                        )
                        .size(12.5)
                        .line_height(12.5 * 1.5)
                        .color(muted),
                    )
                    .into_any_element()
            });

        // 2. Registered Games section
        let options: Vec<SelectOption<String>> = self
            .running_apps
            .iter()
            .filter(|app| !s.registered_games.iter().any(|g| g.exe_key == app.exe_key))
            .map(|app| {
                let label = if app.already_detected {
                    format!("{} · Auto-detected", app.display_name)
                } else if app.display_name.eq_ignore_ascii_case(&app.exe_key) {
                    app.display_name.clone()
                } else {
                    format!("{} ({})", app.display_name, app.exe_key)
                };
                SelectOption::new(app.exe_key.clone(), label)
            })
            .collect();

        let picker_row = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div().flex_1().min_w_0().child(
                    Select::options("activity-add-select", self.selected_exe.clone(), options)
                        .placeholder(if self.loading_apps {
                            "Scanning running apps…"
                        } else {
                            "Select a running application…"
                        })
                        .size(SelectSize::Sm)
                        .on_change(cx.listener(|this, key: &String, _, cx| {
                            this.selected_exe = Some(key.clone());
                            cx.notify();
                        })),
                ),
            )
            .child(
                Button::new("activity-add-btn", "Add")
                    .size(ButtonSize::Sm)
                    .disabled(self.selected_exe.is_none())
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.add_selected_app(cx))),
            )
            .child(
                Button::new("activity-refresh-btn", "Refresh")
                    .variant(ButtonVariant::QuietOutline)
                    .size(ButtonSize::Sm)
                    .disabled(self.loading_apps)
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.refresh_running_apps(cx))),
            );

        let game_rows: Vec<AnyElement> = s
            .registered_games
            .iter()
            .enumerate()
            .map(|(idx, g)| {
                let is_editing = self.editing_exe.as_deref() == Some(g.exe_key.as_str());
                let exe_key = g.exe_key.clone();
                let display_name = g.display_name.clone();
                let hidden = g.hidden;

                let name_el: AnyElement = if is_editing {
                    let style = TextField::input_style(FontRole::Sans, 13., 1.4, cx);
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .rounded(radius_sm)
                                .border_1()
                                .border_color(accent)
                                .bg(bg_dark)
                                .px_2()
                                .py_1()
                                .child(TextInput::new(&self.edit_input, style)),
                        )
                        .child(
                            Button::new(("activity-save", idx), "Save")
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.commit_edit(cx))),
                        )
                        .into_any_element()
                } else {
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(
                            Label::new(SharedString::from(display_name.clone()))
                                .size(13.)
                                .weight(500.)
                                .color(if hidden { muted } else { primary })
                                .truncate(),
                        )
                        .child(
                            Label::new(SharedString::from(if hidden {
                                format!("{} · Hidden from activity", exe_key)
                            } else {
                                exe_key.clone()
                            }))
                            .font(FontRole::Meta)
                            .size(11.)
                            .color(muted)
                            .truncate(),
                        )
                        .into_any_element()
                };

                let exe_for_edit = exe_key.clone();
                let name_for_edit = display_name.clone();
                let exe_for_hide = exe_key.clone();
                let exe_for_del = exe_key.clone();
                let active_icon = normalize_icon_choice(&g.icon);

                let icon_picker = div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_0p5()
                    .rounded(radius_sm)
                    .border_1()
                    .border_color(divider)
                    .p_0p5()
                    .children(ICON_CHOICES.iter().enumerate().map(|(cidx, &(key, label, icon_name))| {
                        let selected = active_icon == key;
                        let exe_for_icon = exe_key.clone();
                        div()
                            .id(("activity-icon-choice", (idx << 4) | cidx))
                            .flex()
                            .size_7()
                            .items_center()
                            .justify_center()
                            .rounded(px(4.))
                            .cursor_pointer()
                            .when(selected, |d| d.bg(accent_soft))
                            .when(!selected, |d| d.hover(move |st| st.bg(hover_bg)))
                            .tooltip(title_tooltip(format!("Icon: {label}")))
                            .on_click(move |_: &ClickEvent, _, cx| set_game_icon(exe_for_icon.clone(), key, cx))
                            .child(
                                Icon::new(icon_name)
                                    .size(px(16.))
                                    .color(if selected { accent } else { muted }),
                            )
                    }));

                div()
                    .id(("activity-game-row", idx))
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(radius_md)
                    .border_1()
                    .border_color(divider)
                    .bg(bg_dark)
                    .px_3p5()
                    .py_2p5()
                    .child(name_el)
                    .when(!is_editing, |this| this.child(icon_picker))
                    .when(!is_editing, |this| {
                        this.child(
                            div()
                                .id(("activity-edit", idx))
                                .flex()
                                .size_7()
                                .items_center()
                                .justify_center()
                                .rounded(radius_sm)
                                .cursor_pointer()
                                .hover(move |st| st.bg(hover_bg))
                                .tooltip(title_tooltip("Rename"))
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    this.start_edit(exe_for_edit.clone(), name_for_edit.clone(), window, cx);
                                }))
                                .child(Icon::new(IconName::SettingsPencil).size(px(14.)).color(secondary)),
                        )
                    })
                    .child(
                        div()
                            .id(("activity-hide", idx))
                            .flex()
                            .size_7()
                            .items_center()
                            .justify_center()
                            .rounded(radius_sm)
                            .cursor_pointer()
                            .hover(move |st| st.bg(hover_bg))
                            .tooltip(title_tooltip(if hidden { "Show in activity" } else { "Hide from activity" }))
                            .on_click(move |_: &ClickEvent, _, cx| toggle_hidden(exe_for_hide.clone(), cx))
                            .child(
                                Icon::new(if hidden { IconName::SettingsUiEyeOff } else { IconName::StageEye })
                                    .size(px(14.))
                                    .color(if hidden { muted } else { secondary }),
                            ),
                    )
                    .child(
                        div()
                            .id(("activity-del", idx))
                            .flex()
                            .size_7()
                            .items_center()
                            .justify_center()
                            .rounded(radius_sm)
                            .cursor_pointer()
                            .hover(move |st| st.bg(hover_bg))
                            .tooltip(title_tooltip("Remove"))
                            .on_click(move |_: &ClickEvent, _, cx| remove_game(exe_for_del.clone(), cx))
                            .child(Icon::new(IconName::SettingsTrash).size(px(14.)).color(err)),
                    )
                    .into_any_element()
            })
            .collect();

        let registered_section = div()
            .mt_2()
            .flex()
            .flex_col()
            .child(section_label("Registered Games & Apps", true, cx))
            .child(
                card(cx)
                    .px_4()
                    .py_3p5()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(Label::new("Add or customize games & apps").size(14.).weight(500.).color(primary))
                            .child(
                                Label::new(
                                    "Steam games and popular launchers are detected automatically. Add custom apps, pick their icon, rename titles, or hide entries you don't want shown.",
                                )
                                .size(12.)
                                .line_height(12. * 1.55)
                                .color(muted),
                            ),
                    )
                    .child(picker_row)
                    .when(!game_rows.is_empty(), |this| {
                        this.child(div().flex().flex_col().gap_2().pt_1().children(game_rows))
                    }),
            );

        let sources_section = div()
            .mt_2()
            .flex()
            .flex_col()
            .child(section_label("Activity Sources", true, cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        ToggleRow::new(
                            "activity-enabled",
                            "Display current activity as a status",
                            "Share what game you're playing, music you're listening to, or Rich Presence from supported apps. Always hidden while Invisible.",
                            s.enabled,
                        )
                        .on_toggle(move |_, _, cx| change(cx, |v| v.activity_enabled = !s.enabled)),
                    )
                    .child(
                        ToggleRow::new(
                            "activity-games",
                            "Auto-detect running games",
                            "Automatically detects Steam games, popular launchers, and your registered games below.",
                            s.games_enabled,
                        )
                        .on_toggle(move |_, _, cx| change(cx, |v| v.activity_games_enabled = !s.games_enabled)),
                    )
                    .child(
                        ToggleRow::new(
                            "activity-media",
                            "Share currently playing music",
                            "Shows \"Listening to\" with track title, artist, and progress from Spotify and Apple Music.",
                            s.media_enabled,
                        )
                        .on_toggle(move |_, _, cx| change(cx, |v| v.activity_media_enabled = !s.media_enabled)),
                    )
                    .child(
                        ToggleRow::new(
                            "activity-ipc",
                            "Allow external Rich Presence apps",
                            "Listen on the local Decibell IPC endpoint so supported games, IDEs, and tools can send rich activity details.",
                            s.ipc_enabled,
                        )
                        .on_toggle(move |_, _, cx| change(cx, |v| v.activity_ipc_enabled = !s.ipc_enabled)),
                    )
                    .when(s.ipc_enabled, |this| {
                        this.child(
                            ToggleRow::new(
                                "activity-discord-ipc",
                                "Discord-compatible Rich Presence IPC",
                                "Also bind an available local discord-ipc socket/pipe so existing Discord Rich Presence plugins and games work with Decibell automatically.",
                                s.discord_ipc_compat,
                            )
                            .on_toggle(move |_, _, cx| {
                                change(cx, |v| v.activity_discord_ipc_compat = !s.discord_ipc_compat)
                            }),
                        )
                    }),
            );

        let body = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(preview_section)
            .child(sources_section)
            .child(registered_section);

        super::pane(TabId::Activity, &self.scroll, &self.close).child(body)
    }
}
