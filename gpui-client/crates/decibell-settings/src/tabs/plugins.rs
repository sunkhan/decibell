//! Settings → Plugins: install `.dcplugin` bundles or unpacked development
//! folders, review capability permissions before enabling, trigger per-plugin
//! actions, and approve explicit Steam game config writes.

use std::path::PathBuf;

use decibell_model::Model;
use decibell_plugins::{InstalledPlugin, PluginStatus, SteamConfigOp};
use decibell_text::input::{InputEvent, InputState};
use decibell_ui::{
    ActiveTheme as _, Button, ButtonSize, ButtonVariant, Label, ScrollHandle, TextField,
};
use gpui::{
    Context, Entity, IntoElement, Render, SharedString, Subscription, Window, div, prelude::*, px,
};

use super::{TabId, pane};
use crate::rows::{card, section_label};
use crate::window::CloseLink;

pub struct PluginsTab {
    scroll: ScrollHandle,
    close: CloseLink,
    path_input: Entity<InputState>,
    install_status: Option<(bool, String)>,
    consenting_id: Option<String>,
    _subs: Vec<Subscription>,
}

impl PluginsTab {
    pub fn new(close: CloseLink, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let model = Model::global(cx).clone();
        let path_input = cx.new(|cx| {
            InputState::single_line(window, cx)
                .placeholder("Path to .dcplugin archive or plugin folder")
        });
        let subs = vec![
            cx.observe(&model.plugins, |_, _, cx| cx.notify()),
            cx.subscribe(&path_input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Submit) {
                    this.install_from_input(cx);
                }
            }),
        ];
        Self {
            scroll: ScrollHandle::new(),
            close,
            path_input,
            install_status: None,
            consenting_id: None,
            _subs: subs,
        }
    }

    fn install_from_input(&mut self, cx: &mut Context<Self>) {
        let raw = self.path_input.read(cx).value().to_string();
        let trimmed = raw.trim().trim_matches('"');
        if trimmed.is_empty() {
            self.install_status = Some((false, "Enter a path to a .dcplugin file or folder.".into()));
            cx.notify();
            return;
        }
        let path = PathBuf::from(trimmed);
        let plugins = Model::global(cx).plugins.clone();
        let res = plugins.update(cx, |store, cx| store.install_path(&path, cx));
        match res {
            Ok(inst) => {
                let id = inst.manifest.plugin.id.clone();
                let name = inst.manifest.plugin.name.clone();
                self.install_status = Some((true, format!("Installed {name} ({id}). Review permissions to enable.")));
                self.consenting_id = Some(id);
            }
            Err(e) => {
                self.install_status = Some((false, e.to_string()));
            }
        }
        cx.notify();
    }

    fn render_status_pill(&self, status: &PluginStatus, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (label, color) = match status {
            PluginStatus::Active => ("Active".to_string(), theme.color_success),
            PluginStatus::Idle => ("Idle".to_string(), theme.color_accent),
            PluginStatus::Disabled => ("Disabled".to_string(), theme.color_text_muted),
            PluginStatus::NeedsConsent => ("Needs consent".to_string(), theme.color_warning),
            PluginStatus::Faulted(_) => ("Faulted".to_string(), theme.color_danger),
        };
        div()
            .flex()
            .flex_none()
            .h(px(22.))
            .items_center()
            .gap_1p5()
            .px_2()
            .rounded(theme.radius_md)
            .border_1()
            .border_color(color.opacity(0.28))
            .bg(color.opacity(0.09))
            .child(div().size(px(5.5)).flex_none().rounded_full().bg(color))
            .child(Label::new(SharedString::from(label)).size(11.).weight(500.).color(color).nowrap())
    }

    fn render_plugin_card(
        &self,
        idx: usize,
        plugin: InstalledPlugin,
        status: PluginStatus,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let id = plugin.manifest.plugin.id.clone();
        let name = plugin.manifest.plugin.name.clone();
        let version = plugin.manifest.plugin.version.clone();
        let author = plugin.manifest.plugin.author.clone();
        let desc = plugin.manifest.plugin.description.clone();
        let fp = plugin.manifest.capability_fingerprint();
        let summaries = plugin.manifest.permission_summaries();
        let actions = plugin.manifest.ui.actions.clone();
        let can_enable = !plugin.enabled || plugin.needs_reconsent;
        let show_consent = self.consenting_id.as_deref() == Some(id.as_str());
        let fault_msg = match &status {
            PluginStatus::Faulted(m) => Some(m.clone()),
            _ => None,
        };

        let id_toggle = id.clone();
        let id_uninstall = id.clone();
        let id_approve = id.clone();
        let fp_approve = fp.clone();

        card(cx)
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .min_w_0()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(Label::new(SharedString::from(name)).size(14.).weight(600.).color(theme.color_text_primary))
                                    .child(Label::new(SharedString::from(format!("v{version}"))).size(11.5).color(theme.color_text_muted))
                                    .child(self.render_status_pill(&status, cx)),
                            )
                            .when(!author.is_empty(), |d| {
                                d.child(Label::new(SharedString::from(format!("{id} · by {author}"))).size(11.).color(theme.color_text_faint))
                            })
                            .when(!desc.is_empty(), |d| {
                                d.child(Label::new(SharedString::from(desc)).size(12.).color(theme.color_text_secondary))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new(
                                    ("plugin-toggle", idx),
                                    if can_enable {
                                        if plugin.needs_reconsent { "Review & Enable" } else { "Enable" }
                                    } else {
                                        "Disable"
                                    },
                                )
                                    .variant(if can_enable { ButtonVariant::Primary } else { ButtonVariant::Secondary })
                                    .size(ButtonSize::Sm)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if can_enable {
                                            this.consenting_id = Some(id_toggle.clone());
                                            cx.notify();
                                        } else {
                                            let plugins = Model::global(cx).plugins.clone();
                                            let _ = plugins.update(cx, |s, cx| s.set_enabled(&id_toggle, false, None, cx));
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new(("plugin-uninstall", idx), "Remove")
                                    .variant(ButtonVariant::Ghost)
                                    .size(ButtonSize::Sm)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let plugins = Model::global(cx).plugins.clone();
                                        let _ = plugins.update(cx, |s, cx| s.uninstall(&id_uninstall, false, cx));
                                        if this.consenting_id.as_deref() == Some(id_uninstall.as_str()) {
                                            this.consenting_id = None;
                                        }
                                        cx.notify();
                                    })),
                            ),
                    ),
            )
            .when_some(fault_msg, |d, msg| {
                d.child(
                    div()
                        .p_2()
                        .rounded(theme.radius_sm)
                        .bg(theme.color_danger.opacity(0.1))
                        .border_1()
                        .border_color(theme.color_danger.opacity(0.35))
                        .child(Label::new(SharedString::from(format!("Stopped after repeated faults: {msg}"))).size(11.5).color(theme.color_danger)),
                )
            })
            .when(show_consent, |d| {
                d.child(
                    div()
                        .p_3()
                        .rounded(theme.radius_sm)
                        .bg(theme.color_bg_secondary)
                        .border_1()
                        .border_color(theme.color_border)
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(Label::new("Requested Permissions").size(12.).weight(600.).color(theme.color_text_primary))
                        .children(if summaries.is_empty() {
                            vec![Label::new("No elevated capabilities requested.").size(11.5).color(theme.color_text_muted).into_any_element()]
                        } else {
                            summaries
                                .iter()
                                .map(|s| {
                                    Label::new(SharedString::from(format!("• {s}")))
                                        .size(11.5)
                                        .color(theme.color_text_secondary)
                                        .into_any_element()
                                })
                                .collect()
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .pt_1()
                                .child(
                                    Button::new(("plugin-approve", idx), "Approve & Enable")
                                        .variant(ButtonVariant::Primary)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let plugins = Model::global(cx).plugins.clone();
                                            if let Err(e) = plugins.update(cx, |s, cx| {
                                                s.set_enabled(&id_approve, true, Some(&fp_approve), cx)
                                            }) {
                                                this.install_status = Some((false, e.to_string()));
                                            } else {
                                                this.consenting_id = None;
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(("plugin-cancel-consent", idx), "Cancel")
                                        .variant(ButtonVariant::Secondary)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.consenting_id = None;
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
            })
            .when(!actions.is_empty(), |d| {
                d.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .children(actions.into_iter().enumerate().map(|(aidx, act)| {
                            let id_act = id.clone();
                            let action_id = act.id.clone();
                            Button::new(("plugin-action", idx * 100 + aidx), act.label)
                                .variant(ButtonVariant::Secondary)
                                .size(ButtonSize::Sm)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    let plugins = Model::global(cx).plugins.clone();
                                    plugins.update(cx, |s, cx| s.trigger_action(&id_act, &action_id, cx));
                                }))
                        })),
                )
            })
    }
}

impl Render for PluginsTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let plugins_entity = Model::global(cx).plugins.clone();
        let list = plugins_entity.update(cx, |store, cx| store.list(cx));
        let pending_steam = plugins_entity.read(cx).pending_steam_config().cloned();
        let theme = cx.theme();

        let mut body = pane(TabId::Plugins, &self.scroll, &self.close)
            .child(section_label("Install Plugin", true, cx))
            .child(
                card(cx)
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        Label::new(
                            "Plugins run inside a sandboxed WebAssembly (wasmi) runtime with strict memory, CPU fuel, and capability limits. Zero threads run while plugins are inactive.",
                        )
                        .size(12.)
                        .color(theme.color_text_muted),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(TextField::new("plugin-install-path").editor(&self.path_input)),
                            )
                            .child(
                                Button::new("plugin-install-btn", "Install")
                                    .variant(ButtonVariant::Primary)
                                    .size(ButtonSize::Sm)
                                    .on_click(cx.listener(|this, _, _, cx| this.install_from_input(cx))),
                            ),
                    )
                    .when_some(self.install_status.clone(), |d, (ok, msg)| {
                        d.child(
                            Label::new(SharedString::from(msg))
                                .size(11.5)
                                .color(if ok { theme.color_success } else { theme.color_danger }),
                        )
                    }),
            );

        if let Some(req) = pending_steam {
            let preview = match &req.op {
                SteamConfigOp::Write { content } => format!("Write file:\n{content}"),
                SteamConfigOp::Remove => "Remove this file from disk.".into(),
            };
            body = body
                .child(section_label("Pending Game Config Request", true, cx))
                .child(
                    card(cx)
                        .p_4()
                        .border_1()
                        .border_color(theme.color_warning.opacity(0.5))
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            Label::new(SharedString::from(format!(
                                "{} requests permission to modify Steam app {}",
                                req.plugin_id, req.app_id
                            )))
                            .size(13.)
                            .weight(600.)
                            .color(theme.color_text_primary),
                        )
                        .child(
                            Label::new(SharedString::from(req.destination_path.display().to_string()))
                                .size(11.5)
                                .color(theme.color_text_secondary),
                        )
                        .child(
                            div()
                                .p_2()
                                .rounded(theme.radius_sm)
                                .bg(theme.color_bg_secondary)
                                .child(Label::new(SharedString::from(preview)).size(11.).color(theme.color_text_muted)),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(
                                    Button::new("steam-cfg-approve", "Approve & Apply")
                                        .variant(ButtonVariant::Primary)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let plugins = Model::global(cx).plugins.clone();
                                            if let Err(e) = plugins.update(cx, |s, cx| s.resolve_steam_config(true, cx)) {
                                                this.install_status = Some((false, e.to_string()));
                                            } else {
                                                this.install_status = Some((true, "Game config updated.".into()));
                                            }
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("steam-cfg-deny", "Deny")
                                        .variant(ButtonVariant::Secondary)
                                        .size(ButtonSize::Sm)
                                        .on_click(cx.listener(|_, _, _, cx| {
                                            let plugins = Model::global(cx).plugins.clone();
                                            let _ = plugins.update(cx, |s, cx| s.resolve_steam_config(false, cx));
                                            cx.notify();
                                        })),
                                ),
                        ),
                );
        }

        body = body.child(section_label("Installed Plugins", true, cx));
        if list.is_empty() {
            body = body.child(
                card(cx).p_4().child(
                    Label::new("No plugins installed yet. Provide a path to a .dcplugin archive or unpacked plugin directory above.")
                        .size(12.)
                        .color(theme.color_text_muted),
                ),
            );
        } else {
            for (idx, (plugin, status)) in list.into_iter().enumerate() {
                body = body.child(self.render_plugin_card(idx, plugin, status, cx));
            }
        }

        body.into_any_element()
    }
}
