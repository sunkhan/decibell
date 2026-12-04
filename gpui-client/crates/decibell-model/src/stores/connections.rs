//! Connection state, apart from content: central's link (the "Reconnecting…" banner,
//! `uiStore.connectionStatus`) and which communities are connected or still connecting
//! (`chatStore.connectedServers`, `pendingMembershipServerIds`).

use std::collections::{HashMap, HashSet};

use gpui::{Context, SharedString};

use crate::error::{CertMismatch, parse_cert_mismatch};
use crate::ids::ServerId;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CentralStatus {
    #[default]
    Connected,
    Reconnecting,
    /// In the renderer's type; nothing sets it there either.
    Disconnected,
}

/// Why a connect the core makes on its own keeps failing (`connect_failed`): a community's
/// tile and central's banner say it (audit 2, A-13 / A-5).
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectTrouble {
    /// The core's error, as it came.
    pub message: SharedString,
    /// The server presented a certificate that no longer matches its pin: the core stopped
    /// trying, the re-trust prompt decides (a retry starts it again).
    pub cert: Option<CertMismatch>,
    /// When the core tries again on its own (none: it waits for the user, or for central).
    pub next_try: Option<std::time::Instant>,
    /// The community refused this sign-in's token (it had expired, say, after a long sleep),
    /// or this device knows it has expired: the core tries again with central's next one
    /// (a resume, a renewal). The membership stays (audit 2, V-1).
    pub waiting_for_sign_in: bool,
}

impl ConnectTrouble {
    pub fn new(message: &str) -> ConnectTrouble {
        ConnectTrouble {
            message: message.to_string().into(),
            cert: parse_cert_mismatch(message),
            next_try: None,
            waiting_for_sign_in: message.starts_with(decibell_core::net::community::WAITING_FOR_TOKEN),
        }
    }

    /// The community refused the core's own connection for its token (`auth`): the core
    /// waits for central's next one.
    pub fn refused_sign_in(message: &str) -> ConnectTrouble {
        ConnectTrouble { waiting_for_sign_in: true, ..ConnectTrouble::new(message) }
    }

    /// As `connect_failed` reports it: the next try `retry_in_ms` from now.
    pub fn reported(message: &str, retry_in_ms: Option<f64>) -> ConnectTrouble {
        let next_try = retry_in_ms
            .filter(|ms| ms.is_finite() && *ms >= 0.)
            .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms as u64));
        ConnectTrouble { next_try, ..ConnectTrouble::new(message) }
    }
}

#[derive(Default)]
pub struct Connections {
    pub central: CentralStatus,
    /// Central's reconnect stopped on a changed certificate (`Some` with `cert`), or its
    /// last attempt failed: the banner says which.
    pub central_trouble: Option<ConnectTrouble>,
    connected: HashSet<ServerId>,
    /// Communities the core is connecting to on its own because the sign-in reply listed
    /// them (auto-rejoin) and that aren't connected yet. Each is cleared by its
    /// `community_auth_responded`.
    pending: HashSet<ServerId>,
    /// Communities whose own connection dropped while connected: the core's reconnect loop is
    /// getting back in. Pending too (the tile stays and says so, A-13), until the community
    /// answers; the sign-in reply's memberships don't replace them.
    reconnecting: HashSet<ServerId>,
    /// Pending communities whose connect keeps failing, and why (the tile shows it, a click
    /// retries).
    failing: HashMap<ServerId, ConnectTrouble>,
    /// Communities we asked to leave that haven't answered yet: the tile and the view stay until
    /// the community says yes (audit 2, A-16).
    leaving: HashSet<ServerId>,
}

impl Connections {
    pub fn set_central(&mut self, status: CentralStatus, cx: &mut Context<Self>) {
        if self.central != status {
            self.central = status;
            cx.notify();
        }
    }

    pub fn is_connected(&self, server: ServerId) -> bool {
        self.connected.contains(&server)
    }

    pub fn is_pending(&self, server: ServerId) -> bool {
        self.pending.contains(&server) || self.reconnecting.contains(&server)
    }

    pub fn connected(&self) -> impl Iterator<Item = ServerId> + '_ {
        self.connected.iter().copied()
    }

    pub fn pending(&self) -> impl Iterator<Item = ServerId> + '_ {
        self.pending.iter().chain(self.reconnecting.iter().filter(|s| !self.pending.contains(s))).copied()
    }

    pub fn add_connected(&mut self, server: ServerId, cx: &mut Context<Self>) {
        let cleared = self.failing.remove(&server).is_some();
        if self.connected.insert(server) || cleared {
            cx.notify();
        }
    }

    /// Whether Browse offers `server` from the directory: not while connected, nor while the
    /// sign-in's auto-rejoin is getting in; but one whose connect keeps failing is (A-13: it
    /// was hidden for good as "joining"), and its click retries.
    pub fn offered_in_browse(&self, server: ServerId) -> bool {
        !self.connected.contains(&server) && (!self.is_pending(server) || self.failing.contains_key(&server))
    }

    /// A connected community's own link dropped (not a kick, a ban or a leave: those took it
    /// out of `connected` first): the core reconnects on its own. Its tile stays and says it
    /// can't reach the community, and a click tries now, as for one unreachable at sign-in.
    pub fn link_dropped(&mut self, server: ServerId, cx: &mut Context<Self>) {
        if self.connected.remove(&server) {
            self.reconnecting.insert(server);
            self.failing.insert(server, ConnectTrouble::new("Connection lost"));
            cx.notify();
        }
    }

    /// Why the core's connect to this community keeps failing, while it does.
    pub fn trouble(&self, server: ServerId) -> Option<&ConnectTrouble> {
        self.failing.get(&server)
    }

    /// A connect attempt the core made on its own failed (`connect_failed`).
    pub fn set_trouble(&mut self, server: ServerId, trouble: ConnectTrouble, cx: &mut Context<Self>) {
        if self.failing.get(&server) != Some(&trouble) {
            self.failing.insert(server, trouble);
            cx.notify();
        }
    }

    /// A retry is on its way: the tile says "Connecting…" again.
    pub fn clear_trouble(&mut self, server: ServerId, cx: &mut Context<Self>) {
        if self.failing.remove(&server).is_some() {
            cx.notify();
        }
    }

    /// Central's banner: its reconnect failed (`connect_failed`), or is fine again (None).
    pub fn set_central_trouble(&mut self, trouble: Option<ConnectTrouble>, cx: &mut Context<Self>) {
        if self.central_trouble != trouble {
            self.central_trouble = trouble;
            cx.notify();
        }
    }

    pub fn remove_connected(&mut self, server: ServerId, cx: &mut Context<Self>) {
        if self.connected.remove(&server) {
            cx.notify();
        }
    }

    /// The sign-in reply's memberships (`memberships_received`): the ones not connected are
    /// pending now. A connected community isn't: a central sign-in, the silent resume after
    /// a dropped link included, leaves its session alone (A-20), so no answer would come to
    /// clear it. A community no longer listed stops being pending.
    pub fn set_pending(&mut self, servers: impl IntoIterator<Item = ServerId>, cx: &mut Context<Self>) {
        self.pending = servers.into_iter().filter(|s| !self.connected.contains(s)).collect();
        let (pending, reconnecting) = (&self.pending, &self.reconnecting);
        self.failing.retain(|s, _| pending.contains(s) || reconnecting.contains(s));
        cx.notify();
    }

    /// One more community the core connects to on its own (another device's join,
    /// `MEMBERSHIP_ADDED`), unless it is connected already.
    pub fn add_pending(&mut self, server: ServerId, cx: &mut Context<Self>) {
        if !self.connected.contains(&server) && self.pending.insert(server) {
            cx.notify();
        }
    }

    pub fn remove_pending(&mut self, server: ServerId, cx: &mut Context<Self>) {
        let cleared = self.failing.remove(&server).is_some() | self.reconnecting.remove(&server);
        if self.pending.remove(&server) || cleared {
            cx.notify();
        }
    }

    /// A leave of `server` is waiting for the community's answer.
    pub fn is_leaving(&self, server: ServerId) -> bool {
        self.leaving.contains(&server)
    }

    /// A leave was sent (false: one is out already).
    pub fn start_leaving(&mut self, server: ServerId, cx: &mut Context<Self>) -> bool {
        let started = self.leaving.insert(server);
        if started {
            cx.notify();
        }
        started
    }

    /// The leave got its answer, failed to go out, or timed out (false: none was waiting).
    pub fn end_leaving(&mut self, server: ServerId, cx: &mut Context<Self>) -> bool {
        let ended = self.leaving.remove(&server);
        if ended {
            cx.notify();
        }
        ended
    }

    /// Sign-out: the community sets go, and central's banner with them (A-1: a sign-out
    /// while the link was down left "Reconnecting..." up through the next sign-in; the
    /// renderer's `resetForLogout` has the same hole). The next sign-in starts connected.
    pub fn reset_for_logout(&mut self, cx: &mut Context<Self>) {
        self.connected.clear();
        self.pending.clear();
        self.reconnecting.clear();
        self.failing.clear();
        self.leaving.clear();
        self.central = CentralStatus::Connected;
        self.central_trouble = None;
        cx.notify();
    }
}
