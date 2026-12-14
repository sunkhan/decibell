//! The updater's state (`stores/updateStore.ts`), fed by the app's updater (`decibell-app`
//! `updater.rs`); the About tab and the user panel read it.

use gpui::{Context, SharedString};

#[derive(Debug, Clone, PartialEq, Default)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Checking,
    NotAvailable { checked_at: i64 },
    Available { version: SharedString },
    Downloading { pct: f32, version: SharedString },
    Downloaded { version: SharedString },
    Error { message: SharedString },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateMode {
    SelfUpdate,
    NotifyOnly,
    #[default]
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim() {
            "stable" => Some(Self::Stable),
            "beta" => Some(Self::Beta),
            _ => None,
        }
    }

    pub fn as_setting(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }
}

#[derive(Default)]
pub struct UpdateStore {
    pub status: UpdateStatus,
    pub mode: UpdateMode,
    pub channel: UpdateChannel,
    pub current_version: SharedString,
    /// Optional short release notes from the update feed.
    pub notes: Option<SharedString>,
    /// Version whose top-bar callout banner was manually dismissed.
    pub callout_dismissed_version: Option<SharedString>,
    /// A downloaded version didn't start and the previous one was kept (the trial start,
    /// `decibell_release::apply`): About says so beside the status, whatever the checks report,
    /// until it has been shown once. Electron has no trial start, so no such line.
    pub failed_notice: Option<SharedString>,
}

impl UpdateStore {
    pub fn set(&mut self, status: UpdateStatus, mode: UpdateMode, current_version: SharedString, cx: &mut Context<Self>) {
        self.status = status;
        self.mode = mode;
        self.current_version = current_version;
        cx.notify();
    }

    pub fn set_channel(&mut self, channel: UpdateChannel, cx: &mut Context<Self>) {
        if self.channel != channel {
            self.channel = channel;
            self.notes = None;
            cx.notify();
        }
    }

    pub fn set_notes(&mut self, notes: Option<SharedString>, cx: &mut Context<Self>) {
        if self.notes != notes {
            self.notes = notes;
            cx.notify();
        }
    }

    pub fn dismiss_callout(&mut self, version: SharedString, cx: &mut Context<Self>) {
        if self.callout_dismissed_version.as_ref() != Some(&version) {
            self.callout_dismissed_version = Some(version);
            cx.notify();
        }
    }

    pub fn set_failed_notice(&mut self, notice: Option<SharedString>, cx: &mut Context<Self>) {
        if self.failed_notice != notice {
            self.failed_notice = notice;
            cx.notify();
        }
    }
}
