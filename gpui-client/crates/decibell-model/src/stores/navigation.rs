//! Where the user is: the active view, community and channel (`uiStore.activeView`,
//! `chatStore.activeServerId` / `activeChannelId`), and the Settings tab.

use gpui::{Context, EventEmitter, SharedString};

use crate::ids::{ChannelId, ServerId};

/// The main area's view (`uiStore.activeView`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ActiveView {
    #[default]
    Home,
    Server,
    Browse,
    Voice,
    Dm,
    Clips,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipsTab {
    #[default]
    Gallery,
    MyClips,
    Moderation,
}

pub struct Navigation {
    pub active_view: ActiveView,
    pub active_server: Option<ServerId>,
    pub active_channel: Option<ChannelId>,
    /// Active thread or forum post inside `active_channel`.
    /// For text channels, this takes over the main chat canvas (with `#parent > thread` breadcrumb)
    /// and switches the right sidebar to thread members; for forum channels, it opens the right-hand
    /// post pane in split view.
    pub active_thread: Option<ChannelId>,
    /// Settings → the open tab (`uiStore.settingsTab`).
    pub settings_tab: SharedString,
    /// Active sub-tab in the Server Clips view (`ActiveView::Clips`).
    pub clips_tab: ClipsTab,
    /// Whether the user was last viewing a DM conversation (`ActiveView::Dm`) vs the Friends
    /// page (`ActiveView::Home`) before navigating away to a server or Browse.
    pub last_home_was_dm: bool,
}

impl Default for Navigation {
    fn default() -> Self {
        Navigation {
            active_view: ActiveView::Home,
            active_server: None,
            active_channel: None,
            active_thread: None,
            settings_tab: SharedString::new_static("account"),
            clips_tab: ClipsTab::Gallery,
            last_home_was_dm: false,
        }
    }
}

/// What the message model follows (its per-channel cache is ordered by visits).
pub enum NavEvent {
    /// A channel became the active one **while a community was active**: the renderer's
    /// `setActiveChannel` moves it to the front of the channel cache's LRU here.
    ChannelActivated { server: ServerId, channel: ChannelId },
}

impl EventEmitter<NavEvent> for Navigation {}

impl Navigation {
    pub fn set_active_view(&mut self, view: ActiveView, cx: &mut Context<Self>) {
        match view {
            ActiveView::Dm => self.last_home_was_dm = true,
            ActiveView::Home => self.last_home_was_dm = false,
            _ => {}
        }
        if self.active_view != view {
            self.active_view = view;
            cx.notify();
        }
    }

    pub fn set_active_server(&mut self, server: Option<ServerId>, cx: &mut Context<Self>) {
        if self.active_server != server {
            self.active_server = server;
            self.active_thread = None;
            cx.notify();
        }
    }

    /// Callers set the active community before activating one of its channels (the
    /// server bar does, and every event handler checks `active_server` first).
    pub fn set_active_channel(&mut self, channel: Option<ChannelId>, cx: &mut Context<Self>) {
        if let (Some(server), Some(channel)) = (self.active_server, &channel) {
            // Emitted even when the channel is already active: a revisit still counts.
            cx.emit(NavEvent::ChannelActivated {
                server,
                channel: channel.clone(),
            });
        }
        if self.active_channel != channel || self.active_thread.is_some() {
            self.active_channel = channel;
            self.active_thread = None;
            cx.notify();
        }
    }

    /// Open a thread (or forum post) inside `parent_channel`.
    pub fn open_thread(&mut self, parent_channel: ChannelId, thread_id: ChannelId, cx: &mut Context<Self>) {
        if let Some(server) = self.active_server {
            cx.emit(NavEvent::ChannelActivated {
                server,
                channel: thread_id.clone(),
            });
        }
        let changed = self.active_channel.as_ref() != Some(&parent_channel)
            || self.active_thread.as_ref() != Some(&thread_id);
        self.active_channel = Some(parent_channel);
        self.active_thread = Some(thread_id);
        if changed {
            cx.notify();
        }
    }

    /// Close the currently open thread / forum post, returning to its parent channel
    /// (preserving the parent text channel's saved scroll position).
    pub fn close_thread(&mut self, cx: &mut Context<Self>) {
        if self.active_thread.take().is_some() {
            if let (Some(server), Some(channel)) = (self.active_server, &self.active_channel) {
                cx.emit(NavEvent::ChannelActivated {
                    server,
                    channel: channel.clone(),
                });
            }
            cx.notify();
        }
    }

    pub fn set_settings_tab(&mut self, tab: impl Into<SharedString>, cx: &mut Context<Self>) {
        let tab = tab.into();
        if self.settings_tab != tab {
            self.settings_tab = tab;
            cx.notify();
        }
    }

    pub fn set_clips_tab(&mut self, tab: ClipsTab, cx: &mut Context<Self>) {
        if self.clips_tab != tab {
            self.clips_tab = tab;
            cx.notify();
        }
    }

    /// The channel on screen, when the server view shows one.
    pub fn active_channel_key(&self) -> Option<(ServerId, &ChannelId)> {
        Some((self.active_server?, self.active_channel.as_ref()?))
    }

    /// The active message stream on screen (the open thread if any, else the active channel).
    pub fn active_stream_key(&self) -> Option<(ServerId, &ChannelId)> {
        let server = self.active_server?;
        let target = self.active_thread.as_ref().or(self.active_channel.as_ref())?;
        Some((server, target))
    }
}
