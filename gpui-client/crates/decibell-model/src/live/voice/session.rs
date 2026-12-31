//! Our voice session (`voiceStore`'s connection half): which channel (or DM call) the one
//! voice engine serves, our own mute / deafen, the channel's MLS state, the engine's last
//! error. And the session's participant list (`participants`), its own entity because it
//! changes with every roster change of the connected channel while the session changes
//! only on our own actions.
//!
//! **Rhythm**: [`VoiceSession`] on join / leave / switch / mute / deafen / MLS state
//! (user actions and rare pushes): the user panel, the dock, the call bar observe it.
//! [`Participants`] on every roster change in the connected channel and every
//! participant mute flip: the voice stage observes it.

use std::collections::{HashMap, HashSet};

use decibell_core::events::VoiceE2eeStatePayload;
use gpui::{Context, SharedString};

use super::rosters::{VoiceKey, VoiceUserState};
use crate::ids::{ChannelId, ServerId, Uid};

/// The MLS group behind the connected channel (`voice_e2ee_state`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceE2eePhase {
    Joining,
    Ready,
    Resyncing,
    /// A member's leaf didn't verify against central: nothing is sent until they leave.
    Quarantine,
    Failed,
    /// A state this build doesn't know.
    Other,
}

impl VoiceE2eePhase {
    pub fn parse(s: &str) -> Self {
        match s {
            "joining" => Self::Joining,
            "ready" => Self::Ready,
            "resyncing" => Self::Resyncing,
            "quarantine" => Self::Quarantine,
            "failed" => Self::Failed,
            _ => Self::Other,
        }
    }
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct VoiceE2ee {
    pub phase: VoiceE2eePhase,
    pub epoch: u64,
    pub members: u32,
    /// Members whose leaf identity did not verify (uids).
    pub unverified: Vec<Uid>,
    /// Spoken 20-digit MLS group verification code (`epoch_authenticator`),
    /// identical on every member's screen while `phase == Ready`.
    pub privacy_code: SharedString,
}

impl From<&VoiceE2eeStatePayload> for VoiceE2ee {
    fn from(p: &VoiceE2eeStatePayload) -> Self {
        VoiceE2ee {
            phase: VoiceE2eePhase::parse(&p.state),
            epoch: p.epoch,
            members: p.members,
            unverified: p.unverified.iter().filter_map(|u| u.parse().ok()).collect(),
            privacy_code: p.privacy_code.clone().into(),
        }
    }
}

static SELF_STATE_CHANGES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Default)]
pub struct VoiceSession {
    pub server: Option<ServerId>,
    pub channel: Option<ChannelId>,
    /// A P2P DM call is the session (the same engine, no channel).
    pub call_peer: Option<Uid>,
    /// The connected channel's MLS state (none in a call or out of voice).
    pub e2ee: Option<VoiceE2ee>,
    pub muted: bool,
    pub deafened: bool,
    /// Our active voice channel frequency (`0..=9`, default `0`).
    pub frequency: u8,
    /// Pending optimistic frequency switch `(target, expiry)` so an in-flight older
    /// presence broadcast doesn't briefly bounce the UI back before the server echoes.
    pending_frequency: Option<(u8, std::time::Instant)>,
    /// Local speech detected while muted (drives the "You're muted" speech bubble).
    pub muted_speaking: bool,
    /// The engine runs Music / Studio Mode (`voice_studio_mode`): what the user panel's STUDIO
    /// badge shows, whatever the setting says.
    pub studio_active: bool,
    /// Remote peers the running engine reports as sending in Music / Studio Mode
    /// (`voice_user_studio_mode`, a6), kept per engine (`voice_engine_state`; F1).
    pub(crate) studio: StudioSenders,
    pub error: Option<SharedString>,
    /// Who the join / leave sounds compare against (`prevParticipants`), re-seeded
    /// whenever the connected channel changes.
    pub(crate) prev_participants: Option<HashSet<Uid>>,
    /// Same for the stream start / stop sounds (`prevStreamOwners`).
    pub(crate) prev_stream_owners: Option<HashSet<Uid>>,
    /// The spatial positions the running engine was given (nothing notifies on it).
    pub(crate) spatial: SpatialSent,
    /// The gain other people's stream audio plays at, as the voice view last set it (the stream
    /// volume and its mute; 0 while the focused stream is our own preview); none: never moved
    /// from full. Kept across sessions (a disconnect and a sign-out keep it, as the view keeps its
    /// slider): every new engine starts at full and is handed it (`apply_voice_prefs`; audit 2, L-4).
    pub(crate) stream_gain: Option<f64>,
}

/// What the voice engine was told of each person's spatial position, so a roster change sends
/// only what changed, and nothing while Spatial Audio is off (audit 2, C-31); and the position of a
/// drag in progress, which the settings get only at its end (C-30).
#[derive(Debug, Default)]
pub struct SpatialSent {
    sent: HashMap<Uid, [f32; 2]>,
    /// A node being dragged on the stage: where it is now (not saved yet).
    dragging: Option<(Uid, [f32; 2])>,
    /// Positions handed to the core since the app started (the self-tests count them).
    pushes: u64,
}

impl SpatialSent {
    /// Of `positions` (every person in the session, with the position their voice should have),
    /// the ones the engine doesn't have yet; remembered as sent. `fresh`: the engine knows none
    /// (it just started, or Spatial Audio just came on). People no longer listed are forgotten.
    pub(crate) fn changes(&mut self, positions: &[(Uid, [f32; 2])], fresh: bool) -> Vec<(Uid, [f32; 2])> {
        if fresh {
            self.sent.clear();
        }
        self.sent.retain(|uid, _| positions.iter().any(|(u, _)| u == uid));
        let dragging = self.dragging;
        let mut out = Vec::new();
        for &(uid, pos) in positions {
            let pos = match dragging {
                Some((u, at)) if u == uid => at,
                _ => pos,
            };
            if self.sent.get(&uid) != Some(&pos) {
                self.sent.insert(uid, pos);
                out.push((uid, pos));
            }
        }
        self.pushes += out.len() as u64;
        out
    }

    /// One person's position: whether the engine has to be told.
    pub(crate) fn one(&mut self, uid: Uid, pos: [f32; 2]) -> bool {
        if self.sent.get(&uid) == Some(&pos) {
            return false;
        }
        self.sent.insert(uid, pos);
        self.pushes += 1;
        true
    }

    pub(crate) fn set_dragging(&mut self, dragging: Option<(Uid, [f32; 2])>) {
        self.dragging = dragging;
    }

    /// The engine has none of them (it stopped, or Spatial Audio went off).
    pub(crate) fn forget(&mut self) {
        self.sent.clear();
        self.dragging = None;
    }

    /// Positions handed to the core so far.
    pub fn pushes(&self) -> u64 {
        self.pushes
    }

    /// What the engine was last given for `uid`.
    pub fn sent(&self, uid: Uid) -> Option<[f32; 2]> {
        self.sent.get(&uid).copied()
    }
}

/// Who sends in Music / Studio Mode, as the voice engine running now reports it (a6), for the
/// spatial stage. The engine reports a sender only when their format changes, so what it reported
/// stays true for as long as that engine runs, a moderator's move included (it keeps the engine:
/// review of a6, F1); and it is only that engine's. Each report names its engine, and the engines'
/// start and end (`voice_engine_state`) come in order with their own reports, while two engines'
/// events can interleave (one stopping in the background, the next starting): so a newer engine's
/// start replaces the set, an older engine's late report or end changes nothing, and an engine's
/// end, or our leaving voice, empties it.
#[derive(Debug, Default)]
pub(crate) struct StudioSenders {
    peers: HashSet<Uid>,
    /// The engine whose reports `peers` holds (0: none seen yet).
    engine: u64,
    /// That engine's reports count: it started, and neither ended nor was left.
    open: bool,
}

impl StudioSenders {
    pub(crate) fn contains(&self, uid: Uid) -> bool {
        self.peers.contains(&uid)
    }

    /// Engine `engine` started (`running`) or ended. Whether the set changed.
    pub(crate) fn engine_state(&mut self, engine: u64, running: bool) -> bool {
        if running {
            if engine <= self.engine {
                return false;
            }
            self.engine = engine;
            self.open = true;
        } else {
            if engine != self.engine {
                return false;
            }
            self.open = false;
        }
        let had = !self.peers.is_empty();
        self.peers.clear();
        had
    }

    /// Engine `engine` reports `uid` sending in Studio Mode (`active`) or not. Whether the set
    /// changed. A report of a newer engine than the one held starts that engine (its start is
    /// always ahead of it on the same thread; this only makes the order of arrival irrelevant).
    pub(crate) fn report(&mut self, engine: u64, uid: Uid, active: bool) -> bool {
        if uid <= 0 {
            return false;
        }
        let mut changed = false;
        if engine > self.engine {
            changed = self.engine_state(engine, true);
        } else if engine < self.engine || !self.open {
            return false;
        }
        let applied = if active { self.peers.insert(uid) } else { self.peers.remove(&uid) };
        changed || applied
    }

    /// We left voice (a disconnect, a hang-up, a sign-out): nobody is placed any more, and what the
    /// stopping engine still reports doesn't count. Whether the set changed.
    pub(crate) fn leave(&mut self) -> bool {
        self.open = false;
        let had = !self.peers.is_empty();
        self.peers.clear();
        had
    }

    /// What a signed-out session keeps: the engines seen, nothing of their reports.
    pub(crate) fn left(&self) -> StudioSenders {
        StudioSenders { peers: HashSet::new(), engine: self.engine, open: false }
    }
}

impl VoiceSession {
    /// The spatial positions the engine was given.
    pub fn spatial(&self) -> &SpatialSent {
        &self.spatial
    }

    /// The connected community channel.
    pub fn connected(&self) -> Option<VoiceKey> {
        Some((self.server?, self.channel.clone()?))
    }

    pub fn is_connected_to(&self, server: ServerId, channel: &str) -> bool {
        self.server == Some(server) && self.channel.as_deref() == Some(channel)
    }

    /// A voice engine exists: a community channel or a DM call (`mediaSessionActive`).
    pub fn media_session_active(&self) -> bool {
        self.channel.is_some() || self.call_peer.is_some()
    }

    /// Our engine's mute / deafen (`voice_state_changed`). Deafening mutes too.
    pub fn set_self_state(&mut self, muted: bool, deafened: bool, cx: &mut Context<Self>) {
        let muted = muted || deafened;
        let muted_speaking = if muted && !deafened { self.muted_speaking } else { false };
        if (self.muted, self.deafened) != (muted, deafened) {
            SELF_STATE_CHANGES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        if (self.muted, self.deafened, self.muted_speaking) != (muted, deafened, muted_speaking) {
            self.muted = muted;
            self.deafened = deafened;
            self.muted_speaking = muted_speaking;
            cx.notify();
        }
    }

    /// How many times our mute / deafen as shown changed since the app started (the self-tests: one
    /// press of a button is one change, never a state in between that a frame could draw).
    pub fn self_state_changes() -> u64 {
        SELF_STATE_CHANGES.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_muted_speaking(&mut self, speaking: bool, cx: &mut Context<Self>) {
        let speaking = speaking && self.muted && !self.deafened && self.media_session_active();
        if self.muted_speaking != speaking {
            self.muted_speaking = speaking;
            cx.notify();
        }
    }

    pub fn set_studio_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.studio_active != active {
            self.studio_active = active;
            cx.notify();
        }
    }

    pub fn is_studio_peer(&self, uid: Uid) -> bool {
        self.studio.contains(uid)
    }

    /// `voice_user_studio_mode`: engine `engine` reports `uid` sending in Studio Mode or not.
    pub(crate) fn report_studio_peer(&mut self, engine: u64, uid: Uid, active: bool, cx: &mut Context<Self>) {
        if self.studio.report(engine, uid, active) {
            cx.notify();
        }
    }

    /// `voice_engine_state`: a voice engine started or ended.
    pub(crate) fn voice_engine_state(&mut self, engine: u64, running: bool, cx: &mut Context<Self>) {
        if self.studio.engine_state(engine, running) {
            cx.notify();
        }
    }

    pub fn set_error(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        if self.error != error {
            self.error = error;
            cx.notify();
        }
    }

    pub fn set_e2ee(&mut self, e2ee: Option<VoiceE2ee>, cx: &mut Context<Self>) {
        if self.e2ee != e2ee {
            self.e2ee = e2ee;
            cx.notify();
        }
    }

    /// Optimistically switch our local frequency (`0..=9`) while the server echo is in flight.
    pub(crate) fn set_frequency_optimistic(&mut self, freq: u8, now: std::time::Instant, cx: &mut Context<Self>) -> bool {
        let freq = freq.min(9);
        if self.frequency == freq && self.pending_frequency.is_none() {
            return false;
        }
        self.frequency = freq;
        self.pending_frequency = Some((freq, now + std::time::Duration::from_secs(3)));
        cx.notify();
        true
    }

    /// Reconcile our local frequency with the server's authoritative `VoiceUserState`.
    /// Returns `true` when an external/server change updated our active frequency (not our own
    /// in-flight optimistic switch).
    pub(crate) fn sync_server_frequency(&mut self, server_freq: u8, now: std::time::Instant, cx: &mut Context<Self>) -> bool {
        let server_freq = server_freq.min(9);
        if let Some((want, until)) = self.pending_frequency {
            if server_freq == want || now >= until {
                self.pending_frequency = None;
                if self.frequency != server_freq {
                    self.frequency = server_freq;
                    cx.notify();
                    return true;
                }
            }
            return false;
        }
        if self.frequency != server_freq {
            self.frequency = server_freq;
            cx.notify();
            return true;
        }
        false
    }

    /// Make `key` the connected channel (a join, a switch, a moderator's move). A real
    /// change drops the old channel's MLS state. Who sends in Studio Mode stays: it is the
    /// engine's, and a moderator's move keeps the engine (a join's new engine replaces it when
    /// it starts: `voice_engine_state`; F1).
    pub(crate) fn enter(&mut self, key: &VoiceKey, join_frequency: u8, cx: &mut Context<Self>) -> bool {
        let changed = self.connected().as_ref() != Some(key);
        self.server = Some(key.0);
        self.channel = Some(key.1.clone());
        if changed {
            self.e2ee = None;
            self.frequency = join_frequency.min(9);
            self.pending_frequency = None;
            self.spatial.forget();
        }
        cx.notify();
        changed
    }

    /// A DM call's media came up: the session runs with no channel. (The call's engine started
    /// before this, and may already have reported the peer's Studio Mode: kept.)
    pub(crate) fn enter_call(&mut self, peer: Uid, cx: &mut Context<Self>) {
        self.server = None;
        self.channel = None;
        self.call_peer = Some(peer);
        self.e2ee = None;
        self.frequency = 0;
        self.pending_frequency = None;
        self.spatial.forget();
        self.prev_participants = None;
        self.prev_stream_owners = None;
        cx.notify();
    }

    /// Leaving (`disconnect`): the session state goes; mute / deafen stay (the core keeps
    /// them for the next session).
    pub(crate) fn disconnect(&mut self, cx: &mut Context<Self>) {
        self.server = None;
        self.channel = None;
        self.call_peer = None;
        self.e2ee = None;
        self.frequency = 0;
        self.pending_frequency = None;
        self.muted_speaking = false;
        self.studio_active = false;
        self.studio.leave();
        self.error = None;
        self.prev_participants = None;
        self.prev_stream_owners = None;
        self.spatial.forget();
        cx.notify();
    }

    pub(crate) fn reset(&mut self, cx: &mut Context<Self>) {
        let stream_gain = self.stream_gain;
        // Which engines have been seen stays: a late report of the signed-out session's engine
        // must not count (F1).
        let studio = self.studio.left();
        *self = VoiceSession { stream_gain, studio, ..VoiceSession::default() };
        cx.notify();
    }

    /// The stream gain a new engine is handed (none: it starts at full, which is right).
    pub fn stream_gain(&self) -> Option<f64> {
        self.stream_gain
    }
}

/// One row of the voice stage.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Participant {
    pub uid: Uid,
    /// The name the payload carried (the fallback; views draw `Model::name_of`).
    pub name: SharedString,
    pub state: VoiceUserState,
}

#[derive(Default)]
pub struct Participants {
    list: Vec<Participant>,
}

impl Participants {
    pub fn list(&self) -> &[Participant] {
        &self.list
    }

    pub fn uids(&self) -> impl Iterator<Item = Uid> + '_ {
        self.list.iter().map(|p| p.uid)
    }

    pub fn set(&mut self, list: Vec<Participant>, cx: &mut Context<Self>) {
        if self.list != list {
            self.list = list;
            cx.notify();
        }
    }

    /// A participant's own mute / deafen (`voice_user_state_changed`), until the next
    /// roster replaces it.
    pub fn patch(&mut self, uid: Uid, muted: bool, deafened: bool, cx: &mut Context<Self>) {
        if let Some(p) = self.list.iter_mut().find(|p| p.uid == uid)
            && (p.state.muted, p.state.deafened) != (muted, deafened)
        {
            p.state.muted = muted;
            p.state.deafened = deafened;
            cx.notify();
        }
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if !self.list.is_empty() {
            self.list.clear();
            cx.notify();
        }
    }
}

#[cfg(test)]
mod studio_senders_tests {
    use super::StudioSenders;
    use crate::ids::Uid;

    #[derive(Clone, Copy, Debug)]
    enum Ev {
        Start(u64),
        End(u64),
        Report(u64, Uid, bool),
        Leave,
    }

    fn apply(s: &mut StudioSenders, ev: Ev) {
        match ev {
            Ev::Start(e) => {
                s.engine_state(e, true);
            }
            Ev::End(e) => {
                s.engine_state(e, false);
            }
            Ev::Report(e, uid, active) => {
                s.report(e, uid, active);
            }
            Ev::Leave => {
                s.leave();
            }
        }
    }

    /// Every interleaving of `a` and `b` that keeps each one's own order.
    fn interleavings(a: &[Ev], b: &[Ev]) -> Vec<Vec<Ev>> {
        if a.is_empty() {
            return vec![b.to_vec()];
        }
        if b.is_empty() {
            return vec![a.to_vec()];
        }
        let mut out = Vec::new();
        for mut rest in interleavings(&a[1..], b) {
            rest.insert(0, a[0]);
            out.push(rest);
        }
        for mut rest in interleavings(a, &b[1..]) {
            rest.insert(0, b[0]);
            out.push(rest);
        }
        out
    }

    fn senders(s: &StudioSenders, among: &[Uid]) -> Vec<Uid> {
        among.iter().copied().filter(|&u| s.contains(u)).collect()
    }

    /// Review of a6, F1 (and its minor, a late report of the old engine): one engine stopping
    /// while the next starts, their events arriving in any order that keeps each engine's own
    /// (one bridge thread per engine): what is held is always the new engine's, never a person
    /// only the old engine reported.
    #[test]
    fn the_set_is_the_running_engines_in_every_order() {
        // The old engine: X and Y in Studio Mode, Y's report arriving late, then it ends.
        let old = [Ev::Start(1), Ev::Report(1, 2, true), Ev::Report(1, 6, true), Ev::End(1)];
        // The new one: Z in Studio Mode, and X too (also in the new channel).
        let new = [Ev::Start(2), Ev::Report(2, 3, true), Ev::Report(2, 2, true)];
        let orders = interleavings(&old, &new);
        assert_eq!(orders.len(), 35);
        for order in &orders {
            let mut s = StudioSenders::default();
            for ev in order {
                apply(&mut s, *ev);
            }
            assert_eq!(senders(&s, &[2, 3, 6]), vec![2, 3], "{order:?}");
        }
        // The new engine ends too (a hang-up, a leave): nobody, in every order.
        let new_ended = [Ev::Start(2), Ev::Report(2, 3, true), Ev::End(2)];
        for order in interleavings(&old, &new_ended) {
            let mut s = StudioSenders::default();
            for ev in &order {
                apply(&mut s, *ev);
            }
            assert_eq!(senders(&s, &[2, 3, 6]), Vec::<Uid>::new(), "{order:?}");
        }
    }

    /// We leave voice while the engine's last reports are still on their way (its end comes after
    /// them): nothing of them counts; the next engine starts afresh.
    #[test]
    fn leaving_voice_drops_the_stopping_engines_late_reports() {
        let mut s = StudioSenders::default();
        for ev in [Ev::Start(4), Ev::Report(4, 2, true), Ev::Leave, Ev::Report(4, 3, true)] {
            apply(&mut s, ev);
        }
        assert_eq!(senders(&s, &[2, 3]), Vec::<Uid>::new());
        // A signed-out session keeps which engines it saw.
        let mut s = s.left();
        apply(&mut s, Ev::Report(4, 5, true));
        assert!(!s.contains(5), "a report of the signed-out session's engine counted");
        apply(&mut s, Ev::End(4));
        for ev in [Ev::Start(5), Ev::Report(5, 2, true)] {
            apply(&mut s, ev);
        }
        assert_eq!(senders(&s, &[2, 3, 5]), vec![2]);
    }

    /// The engine runs on (a moderator's move, the same channel entered again): its reports stand,
    /// only its own later reports change them; a uid of 0 or below names nobody.
    #[test]
    fn reports_of_the_running_engine_stand_until_it_changes_them() {
        let mut s = StudioSenders::default();
        assert!(!s.engine_state(9, true), "a start with nothing held changes nothing");
        assert!(s.report(9, 2, true));
        assert!(!s.report(9, 2, true), "the same report twice is no change");
        assert!(!s.report(9, 0, true));
        assert!(!s.report(9, -3, true));
        assert!(s.report(9, 3, true));
        assert!(s.report(9, 2, false));
        assert_eq!(senders(&s, &[0, 2, 3, -3]), vec![3]);
        // An older engine's start or end changes nothing.
        assert!(!s.engine_state(8, true));
        assert!(!s.engine_state(8, false));
        assert!(s.contains(3));
        // Its own end empties it.
        assert!(s.engine_state(9, false));
        assert!(!s.contains(3));
        assert!(!s.report(9, 3, true), "a report after its engine ended counted");
    }
}
