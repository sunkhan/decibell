//! Our microphone's mute and deafen: one record of them (audit 2, the
//! microphone live while the client showed it muted).
//!
//! The user's rules (FEATURES.md 7.2): the mute the user chose is kept
//! whatever happens; deafened, the microphone is off too; undeafening brings
//! back the mute the user last chose, before or during the deafen.
//!
//! Until this record the rules were kept three times over: in the core's
//! state (`voice_muted`, `voice_deafened`, `voice_muted_before_deafen`, also
//! when there is no engine), in the `VoiceEngine` object (whose answer the
//! client shows), and in the pipeline thread (which decides what is sent),
//! each changed by `SetMute` / `SetDeafen` on its own. The engine object took a
//! mute made while deafened as the current mute (shown unmuted while deafened)
//! and didn't keep it for the undeafen; a second deafen overwrote the mute kept
//! for the undeafen; the no-engine path did the same. The pipeline kept the
//! rules, so after some orders (deafen, unmute, undeafen with a mute from
//! before; deafen twice, undeafen) the client showed muted while the
//! microphone was sent. Measured (`mic_state_tests`, every ordering of up to
//! four changes, 1,252 steps): told muted while voice went out on 106 steps,
//! told something the rules don't say on 199. The app's mute button while
//! deafened sends the undeafen and the unmute as two calls in no fixed order,
//! so the orders happen.
//!
//! Now this record is the only one: it lives in the core's state, with or
//! without an engine; every change is made on it under the state's lock, and
//! the engine is handed the result whole (`ControlMessage::SetMic`), which the
//! pipeline only adopts. Whatever the order of the calls, what the client is
//! told and what the pipeline does are the same record. What is sent for a
//! given order of changes is what the pipeline did before: only which state
//! the client was told changed.
//!
//! Not here: a server mute and a missing SPEAK permission are the community's
//! (it stops relaying; the roster shows them); push to talk / to mute is the
//! process's gate (`voice_gate`), which a mute overrides (the transmit gate is
//! shut while muted).

/// The microphone's switches as the user set them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MicState {
    /// The mute the user last chose, also while deafened.
    chosen_mute: bool,
    deafened: bool,
}

impl MicState {
    /// From the three fields a client or a saved state has: muted (as shown),
    /// deafened, and the mute kept for the undeafen.
    pub fn from_parts(muted: bool, deafened: bool, muted_before_deafen: bool) -> Self {
        MicState { chosen_mute: if deafened { muted_before_deafen } else { muted }, deafened }
    }

    pub fn set_mute(&mut self, muted: bool) {
        self.chosen_mute = muted;
    }

    pub fn set_deafen(&mut self, deafened: bool) {
        self.deafened = deafened;
    }

    /// The microphone is off: muted, or deafened (deafening mutes).
    pub fn muted(&self) -> bool {
        self.chosen_mute || self.deafened
    }

    pub fn deafened(&self) -> bool {
        self.deafened
    }

    /// The mute undeafening brings back.
    pub fn muted_before_deafen(&self) -> bool {
        self.chosen_mute
    }
}
