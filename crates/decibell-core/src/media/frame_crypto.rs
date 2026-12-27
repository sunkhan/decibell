//! Per-sender media sealing for MLS-encrypted voice channels.
//!
//! Every epoch of the channel's MLS group exports one secret; from it each
//! member derives every sender's keys locally:
//!
//!   K(member, kind) = HKDF-Expand(exporter, "decibell-media-key" ‖ 0 ‖ member ‖ 0 ‖ kind, 32)
//!   kinds: "voice" | "stream-audio" | "video"
//!   member = the media key: the account uid in decimal, which is also what
//!   the relay stamps as sender id (so a rename changes nothing here)
//!
//! Sealed packet types keep the plain twin's header (the relay reads it)
//! and seal only the payload:
//!
//!   AUDIO_SEALED / STREAM_AUDIO_SEALED payload:
//!       [epoch u32 LE][counter u64 LE][AES-256-GCM ct][tag]      (28 B overhead)
//!       nonce = counter (LE, zero-prefixed to 12 B); AAD = type ‖ member(32) ‖ sequence
//!   VIDEO_SEALED: one sealed *frame* [epoch u32][stream_salt u32][ct][tag] (24 B per frame),
//!       chunked into packets like a plain frame; nonce = stream_salt ‖ frame_id ‖ 0;
//!       AAD = type ‖ member(32) ‖ frame_id ‖ is_keyframe ‖ codec
//!
//! Nonce uniqueness can't lean on the epoch: K(member, kind) stays the same
//! for the whole epoch while pipelines come and go inside it (a screen share
//! stopped and started again, a rebuilt voice pipeline), and two sessions of
//! one account in a channel derive the *same* keys (MLS names a member's
//! media keys by uid). So the audio counter is one process-wide sequence
//! with a random 64-bit start (`next_audio_counter`), and `stream_salt` comes
//! from a process-wide sequence with a random 32-bit start
//! (`next_stream_salt`), so a frame counter that restarts at 0 never reuses
//! a nonce inside this process. The receiver only reads the transmitted
//! counter / salt, so neither choice is on the wire. The previous epoch's
//! keys are kept for a grace period so in-flight packets still open across a
//! rotation (two of them when commits come in quick succession), and after
//! merging a commit that removes nobody we keep sealing with the epoch before
//! it for `SEALING_GRACE`, so members who merge the commit after us still
//! open our packets.
//!
//! The `KeyRing` is shared with the audio pipeline, the stream-audio
//! pipeline, the video sender and the video receive thread through an
//! `ArcSwap`, so the hot paths never lock.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aes_gcm::aead::{Aead, AeadInPlace, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use arc_swap::ArcSwap;
use ring::hkdf;
use zeroize::Zeroizing;

use super::frame_pool::FrameBuf;
use super::packet::SENDER_ID_SIZE;

pub const PACKET_TYPE_AUDIO_SEALED: u8 = 7;
pub const PACKET_TYPE_STREAM_AUDIO_SEALED: u8 = 8;
pub const PACKET_TYPE_VIDEO_SEALED: u8 = 9;
pub const PACKET_TYPE_REMOTE_INPUT_SEALED: u8 = 13;
/// Sealed voice whisper audio (same header as AUDIO_SEALED; relayed strictly to whisper targets).
pub const PACKET_TYPE_WHISPER_AUDIO_SEALED: u8 = 17;
/// Community `.dcdvr` clip record type carrying an MLS-sealed `STREAM_ANNOTATION`.
pub const PACKET_TYPE_ANNOTATION_SEALED: u8 = 22;

pub const AUDIO_SEAL_OVERHEAD: usize = 4 + 8 + 16;
pub const VIDEO_SEAL_OVERHEAD: usize = 4 + 4 + 16;
/// How long an epoch's keys stay usable after it stopped being the current
/// one (the previous epoch's, and the one before it when two commits came
/// within this time).
pub const PREVIOUS_EPOCH_GRACE: Duration = Duration::from_secs(2);
/// After merging a commit that removes nobody (anyone's self-update, anyone's
/// join), how long a member keeps sealing with the epoch it had. Members merge
/// a commit at different moments (the committer first: the server answers it
/// before it broadcasts the commit), and a member opens only epochs it has
/// merged; sealing with the new epoch at once dropped every packet that
/// reached a member before that member merged (audit 2, C-40). Every member
/// opens the epoch before its current one for `PREVIOUS_EPOCH_GRACE` after
/// its own merge, so packets sealed with it during this grace open whether or
/// not the commit has reached them yet. A commit that removes someone switches
/// at once (the removed member must not read on). Covers the spread between
/// members' merges (on the local stack: the MLS spec's note of 2026-12-04),
/// with room for internet latency differences and a TCP retransmission
/// (Linux's minimum RTO is 200 ms).
pub const SEALING_GRACE: Duration = Duration::from_millis(500);
const _: () = assert!(SEALING_GRACE.as_millis() * 3 <= PREVIOUS_EPOCH_GRACE.as_millis());
const KEY_DOMAIN: &[u8] = b"decibell-media-key";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Voice,
    StreamAudio,
    Video,
    RemoteInput,
    PluginData,
    Annotation,
    Whisper,
}

impl Kind {
    fn label(self) -> &'static [u8] {
        match self {
            Kind::Voice => b"voice",
            Kind::StreamAudio => b"stream-audio",
            Kind::Video => b"video",
            Kind::RemoteInput => b"remote-input",
            Kind::PluginData => b"plugin-data",
            Kind::Annotation => b"annotation",
            Kind::Whisper => b"whisper",
        }
    }
    pub fn packet_type(self) -> u8 {
        match self {
            Kind::Voice => PACKET_TYPE_AUDIO_SEALED,
            Kind::StreamAudio => PACKET_TYPE_STREAM_AUDIO_SEALED,
            Kind::Video => PACKET_TYPE_VIDEO_SEALED,
            Kind::RemoteInput => PACKET_TYPE_REMOTE_INPUT_SEALED,
            Kind::Whisper => PACKET_TYPE_WHISPER_AUDIO_SEALED,
            // TCP-only (`STREAM_PLUGIN_DATA` / `STREAM_ANNOTATION`): no UDP packet type byte.
            Kind::PluginData | Kind::Annotation => 0,
        }
    }
    fn index(self) -> usize {
        match self {
            Kind::Voice => 0,
            Kind::StreamAudio => 1,
            Kind::Video => 2,
            Kind::RemoteInput => 3,
            Kind::PluginData => 4,
            Kind::Annotation => 5,
            Kind::Whisper => 6,
        }
    }
}

/// 2048-entry wrap-aware sliding anti-replay window (256 B, zero heap allocs).
///
/// Audio keys on the 64-bit packet counter (`next_audio_counter`); video keys
/// on `(stream_salt as u64) << 32 | (frame_id as u64)` so:
///   - out-of-order packets/frames within 2048 steps (~34 s at 60 fps, ~40 s
///     of Opus) still open once and reject duplicates;
///   - stopping and restarting a screen share inside the same MLS epoch
///     (`next_stream_salt()` increments `stream_salt` by +1 while `frame_id`
///     resets to 0) advances the 64-bit sequence forward cleanly and
///     permanently invalidates replays of the stopped stream's frames
///     (including keyframe 0);
///   - 64-bit / 32-bit counter wraparound works seamlessly via modular deltas.
const REPLAY_WINDOW: u64 = 2048;
const REPLAY_WORDS: usize = (REPLAY_WINDOW / 64) as usize;

pub(crate) struct ReplayWindow {
    seen_any: bool,
    highest: u64,
    /// bit `i` == counter `highest.wrapping_sub(i)` was already opened.
    bits: [u64; REPLAY_WORDS],
}

impl ReplayWindow {
    pub(crate) const fn new() -> Self {
        Self {
            seen_any: false,
            highest: 0,
            bits: [0; REPLAY_WORDS],
        }
    }

    #[inline]
    fn get(&self, i: u64) -> bool {
        let i = i as usize;
        (self.bits[i / 64] >> (i % 64)) & 1 == 1
    }

    #[inline]
    fn set(&mut self, i: u64) {
        let i = i as usize;
        self.bits[i / 64] |= 1u64 << (i % 64);
    }

    fn shift_up(&mut self, n: u64) {
        if n >= REPLAY_WINDOW {
            self.bits = [0; REPLAY_WORDS];
            return;
        }
        let n = n as usize;
        let ws = n / 64;
        let bs = n % 64;
        let mut out = [0u64; REPLAY_WORDS];
        for w in (ws..REPLAY_WORDS).rev() {
            let src = w - ws;
            let mut v = self.bits[src] << bs;
            if bs > 0 && src >= 1 {
                v |= self.bits[src - 1] >> (64 - bs);
            }
            out[w] = v;
        }
        self.bits = out;
    }

    /// Cheap read-only pre-check before running AES-256-GCM so duplicate or
    /// too-old replays are dropped in ~4 ns without spending cipher CPU or
    /// mutating the caller's in-place buffer.
    #[inline]
    pub(crate) fn would_accept(&self, ctr: u64) -> bool {
        if !self.seen_any {
            return true;
        }
        let ahead = ctr.wrapping_sub(self.highest);
        if ahead > 0 && ahead < (1u64 << 63) {
            return true;
        }
        let behind = self.highest.wrapping_sub(ctr);
        behind < REPLAY_WINDOW && !self.get(behind)
    }

    /// Record `ctr` after AES-256-GCM authentication succeeded. Never call
    /// before tag verification, or forged packets could advance `highest`.
    #[inline]
    pub(crate) fn accept(&mut self, ctr: u64) -> bool {
        if !self.seen_any {
            self.seen_any = true;
            self.highest = ctr;
            self.bits = [0; REPLAY_WORDS];
            self.set(0);
            return true;
        }
        let ahead = ctr.wrapping_sub(self.highest);
        if ahead > 0 && ahead < (1u64 << 63) {
            self.shift_up(ahead);
            self.highest = ctr;
            self.set(0);
            return true;
        }
        let behind = self.highest.wrapping_sub(ctr);
        if behind >= REPLAY_WINDOW || self.get(behind) {
            return false;
        }
        self.set(behind);
        true
    }
}

#[inline]
fn video_replay_seq(salt: u32, frame_id: u32) -> u64 {
    ((salt as u64) << 32) | (frame_id as u64)
}

struct Len32;
impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

/// One member's keys and per-kind replay filters for one epoch.
/// `replays` is `Arc`-shared across `KeyRing::rotated` so an epoch moving into
/// the 2 s `previous` grace slot retains its exact seen-counter bitmap.
#[derive(Clone)]
pub struct MemberKeys {
    #[cfg(test)]
    voice: [u8; 32],
    #[cfg(test)]
    stream_audio: [u8; 32],
    #[cfg(test)]
    video: [u8; 32],
    /// Pre-expanded AES-256-GCM ciphers indexed by `Kind::index()` so media
    /// hot paths (120 fps video, 50 Hz audio, remote input, annotations)
    /// never re-run AES-256 key schedule expansion per frame or packet.
    ciphers: Arc<[Aes256Gcm; 7]>,
    replays: Arc<[Mutex<ReplayWindow>; 7]>,
}

impl MemberKeys {
    fn derive(exporter: &[u8], username: &str) -> MemberKeys {
        let prk = hkdf::Prk::new_less_safe(hkdf::HKDF_SHA256, exporter);
        let one_raw = |kind: Kind| -> [u8; 32] {
            let mut info = Vec::with_capacity(KEY_DOMAIN.len() + username.len() + 16);
            info.extend_from_slice(KEY_DOMAIN);
            info.push(0);
            info.extend_from_slice(username.as_bytes());
            info.push(0);
            info.extend_from_slice(kind.label());
            let mut out = [0u8; 32];
            prk.expand(&[&info], Len32)
                .and_then(|o| o.fill(&mut out))
                .expect("HKDF expand of a 32-byte key cannot fail");
            out
        };
        let voice = one_raw(Kind::Voice);
        let stream_audio = one_raw(Kind::StreamAudio);
        let video = one_raw(Kind::Video);
        let remote_input = one_raw(Kind::RemoteInput);
        let plugin_data = one_raw(Kind::PluginData);
        let annotation = one_raw(Kind::Annotation);
        let whisper = one_raw(Kind::Whisper);
        let expand = |k: &[u8; 32]| Aes256Gcm::new_from_slice(k).expect("32-byte AES-256-GCM key");
        let ciphers = Arc::new([
            expand(&voice),
            expand(&stream_audio),
            expand(&video),
            expand(&remote_input),
            expand(&plugin_data),
            expand(&annotation),
            expand(&whisper),
        ]);
        MemberKeys {
            #[cfg(test)]
            voice,
            #[cfg(test)]
            stream_audio,
            #[cfg(test)]
            video,
            ciphers,
            replays: Arc::new([
                Mutex::new(ReplayWindow::new()),
                Mutex::new(ReplayWindow::new()),
                Mutex::new(ReplayWindow::new()),
                Mutex::new(ReplayWindow::new()),
                Mutex::new(ReplayWindow::new()),
                Mutex::new(ReplayWindow::new()),
                Mutex::new(ReplayWindow::new()),
            ]),
        }
    }
    #[inline]
    fn cipher(&self, kind: Kind) -> &Aes256Gcm {
        &self.ciphers[kind.index()]
    }
    #[inline]
    fn replay(&self, kind: Kind) -> &Mutex<ReplayWindow> {
        &self.replays[kind.index()]
    }
}

/// Every member's keys for one epoch.
#[derive(Clone)]
pub struct EpochKeys {
    pub epoch: u32,
    members: HashMap<String, MemberKeys>,
}

impl EpochKeys {
    /// Derive from the epoch's exporter secret for the given members.
    pub fn derive(epoch: u64, exporter: &[u8], members: &[String]) -> EpochKeys {
        EpochKeys {
            epoch: epoch as u32,
            members: members.iter().map(|m| (m.clone(), MemberKeys::derive(exporter, m))).collect(),
        }
    }
}

/// What the pipelines read: the current epoch, the previous one during its
/// grace period, and our own media key in `username` (the uid in decimal:
/// the relay rewrites sender ids to it, so AADs use it on both ends).
pub struct KeyRing {
    pub username: String,
    current: Option<EpochKeys>,
    /// The epoch before `current`, and when it stopped being current.
    previous: Option<(EpochKeys, Instant)>,
    /// The one before that, kept while it is younger than the grace too: a
    /// member still sealing with it during its sealing grace when a second
    /// commit came is still heard by members already past that commit.
    older: Option<(EpochKeys, Instant)>,
    /// True while an unverified leaf sits in the group: nothing is sealed.
    pub quarantined: bool,
    /// Until this instant we seal with `previous` (`rotated_sealing_previous`:
    /// a commit that removed nobody). A one-shot deadline read where we seal;
    /// any later rotation replaces it.
    seal_previous_until: Option<Instant>,
}

impl KeyRing {
    pub fn empty(username: &str) -> KeyRing {
        KeyRing {
            username: username.to_string(),
            current: None,
            previous: None,
            older: None,
            quarantined: false,
            seal_previous_until: None,
        }
    }

    /// Install a new epoch; the old current becomes the grace-period previous
    /// (and the old previous the older one, its age kept). We seal with the
    /// new epoch at once (after a commit that removed someone: the removed
    /// member must not read on; after our own join or create).
    pub fn rotated(&self, next: EpochKeys) -> KeyRing {
        KeyRing {
            username: self.username.clone(),
            older: self.previous.clone(),
            previous: self.current.clone().map(|c| (c, Instant::now())),
            current: Some(next),
            quarantined: false,
            seal_previous_until: None,
        }
    }

    /// [`rotated`](Self::rotated) for a commit that removed nobody: we go on
    /// sealing with the epoch we had until `until` (`SEALING_GRACE` on), while
    /// the other members merge the commit. Only when that epoch is the one
    /// right before `next` (never one the members of `next` can't open: a
    /// quarantined epoch skipped, a rejoined group). Receiving is as after
    /// `rotated`.
    pub fn rotated_sealing_previous(&self, next: EpochKeys, until: Instant) -> KeyRing {
        let mut ring = self.rotated(next);
        let follows = matches!((&ring.previous, &ring.current), (Some((p, _)), Some(c)) if p.epoch.wrapping_add(1) == c.epoch);
        if follows {
            ring.seal_previous_until = Some(until);
        }
        ring
    }

    pub fn quarantine(&self) -> KeyRing {
        KeyRing {
            username: self.username.clone(),
            current: self.current.clone(),
            previous: self.previous.clone(),
            older: self.older.clone(),
            quarantined: true,
            seal_previous_until: self.seal_previous_until,
        }
    }

    /// The epoch we seal with at `now` (None when we can't send).
    #[cfg(test)]
    pub(crate) fn sealing_epoch_at(&self, now: Instant) -> Option<u32> {
        self.own_cipher_at(Kind::Voice, || now).map(|(epoch, _)| epoch)
    }

    #[cfg(test)]
    pub(crate) fn seal_previous_until(&self) -> Option<Instant> {
        self.seal_previous_until
    }

    /// This ring as `rotated` left it before the sealing grace existed (the
    /// new epoch seals at once): what the tests compare the grace against.
    #[cfg(test)]
    pub(crate) fn without_seal_grace(&self) -> KeyRing {
        KeyRing {
            username: self.username.clone(),
            current: self.current.clone(),
            previous: self.previous.clone(),
            older: self.older.clone(),
            quarantined: self.quarantined,
            seal_previous_until: None,
        }
    }

    pub fn epoch(&self) -> Option<u32> {
        self.current.as_ref().map(|c| c.epoch)
    }

    /// Can we seal right now?
    pub fn can_send(&self) -> bool {
        self.current.is_some() && !self.quarantined
    }

    /// Our member keys and epoch. The clock is read only while a sealing grace is set.
    fn own_member_at(&self, now: impl FnOnce() -> Instant) -> Option<(u32, &MemberKeys)> {
        if self.quarantined {
            return None;
        }
        if let (Some(until), Some((prev, _))) = (self.seal_previous_until, &self.previous) {
            if now() < until {
                if let Some(own) = prev.members.get(&self.username) {
                    return Some((prev.epoch, own));
                }
            }
        }
        let cur = self.current.as_ref()?;
        Some((cur.epoch, cur.members.get(&self.username)?))
    }

    /// Our pre-expanded cipher for `kind` and its epoch. The clock is read
    /// only while a sealing grace is set.
    fn own_cipher_at(&self, kind: Kind, now: impl FnOnce() -> Instant) -> Option<(u32, &Aes256Gcm)> {
        let (epoch, own) = self.own_member_at(now)?;
        Some((epoch, own.cipher(kind)))
    }

    fn peer_member(&self, username: &str, epoch: u32) -> Option<&MemberKeys> {
        if let Some(cur) = &self.current {
            if cur.epoch == epoch {
                return cur.members.get(username);
            }
        }
        for (old, since) in [&self.previous, &self.older].into_iter().flatten() {
            if old.epoch == epoch && since.elapsed() <= PREVIOUS_EPOCH_GRACE {
                return old.members.get(username);
            }
        }
        None
    }

    /// Seal a TCP `STREAM_PLUGIN_DATA` inner frame under the current epoch's
    /// `Kind::PluginData` key. Output format:
    /// `[epoch u32 LE][counter u64 LE][AES-256-GCM ct][16 B tag]`.
    pub fn seal_plugin_data(&self, from_uid: i64, seq: u64, plaintext: &[u8]) -> Option<Vec<u8>> {
        let (epoch, own) = self.own_member_at(Instant::now)?;
        let counter = next_audio_counter();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let aad = plugin_data_aad(from_uid, seq);
        let ct = own
            .cipher(Kind::PluginData)
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext, aad: &aad })
            .ok()?;
        let mut out = Vec::with_capacity(12 + ct.len());
        out.extend_from_slice(&epoch.to_le_bytes());
        out.extend_from_slice(&counter.to_le_bytes());
        out.extend_from_slice(&ct);
        Some(out)
    }

    /// Open a sealed TCP `STREAM_PLUGIN_DATA` payload from `sender_id`.
    /// Rejects unknown epochs/members, tampered AAD/tag, and replays.
    pub fn open_plugin_data(
        &self,
        sender_id: &str,
        from_uid: i64,
        seq: u64,
        sealed: &[u8],
    ) -> Option<Vec<u8>> {
        if sealed.len() < AUDIO_SEAL_OVERHEAD {
            return None;
        }
        let epoch = u32::from_le_bytes(sealed[0..4].try_into().ok()?);
        let counter = u64::from_le_bytes(sealed[4..12].try_into().ok()?);
        let member = self.peer_member(sender_id, epoch)?;
        let replay = member.replay(Kind::PluginData);
        if !replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(counter) {
            return None;
        }
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let aad = plugin_data_aad(from_uid, seq);
        let plain = member
            .cipher(Kind::PluginData)
            .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[12..], aad: &aad })
            .ok()?;
        if !replay.lock().unwrap_or_else(|e| e.into_inner()).accept(counter) {
            return None;
        }
        Some(plain)
    }

    /// Seal a TCP `STREAM_ANNOTATION` payload under the current epoch's
    /// `Kind::Annotation` key.
    pub fn seal_annotation(
        &self,
        from_uid: i64,
        stream_owner_uid: i64,
        target_uid: i64,
        seq: u64,
        plaintext: &[u8],
    ) -> Option<Vec<u8>> {
        let (epoch, own) = self.own_member_at(Instant::now)?;
        let counter = next_audio_counter();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let aad = annotation_aad(from_uid, stream_owner_uid, target_uid, seq);
        let ct = own
            .cipher(Kind::Annotation)
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext, aad: &aad })
            .ok()?;
        let mut out = Vec::with_capacity(12 + ct.len());
        out.extend_from_slice(&epoch.to_le_bytes());
        out.extend_from_slice(&counter.to_le_bytes());
        out.extend_from_slice(&ct);
        Some(out)
    }

    /// Open a sealed TCP `STREAM_ANNOTATION` payload from `sender_id`.
    pub fn open_annotation(
        &self,
        sender_id: &str,
        from_uid: i64,
        stream_owner_uid: i64,
        target_uid: i64,
        seq: u64,
        sealed: &[u8],
    ) -> Option<Vec<u8>> {
        if sealed.len() < AUDIO_SEAL_OVERHEAD {
            return None;
        }
        let epoch = u32::from_le_bytes(sealed[0..4].try_into().ok()?);
        let counter = u64::from_le_bytes(sealed[4..12].try_into().ok()?);
        let member = self.peer_member(sender_id, epoch)?;
        let replay = member.replay(Kind::Annotation);
        if !replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(counter) {
            return None;
        }
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let aad = annotation_aad(from_uid, stream_owner_uid, target_uid, seq);
        let plain = member
            .cipher(Kind::Annotation)
            .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[12..], aad: &aad })
            .ok()?;
        if !replay.lock().unwrap_or_else(|e| e.into_inner()).accept(counter) {
            return None;
        }
        Some(plain)
    }
}

/// Shared handle: pipelines `load()` it per packet (an atomic pointer read).
pub type SharedKeyRing = Arc<ArcSwap<KeyRing>>;

pub fn new_shared(username: &str) -> SharedKeyRing {
    Arc::new(ArcSwap::from_pointee(KeyRing::empty(username)))
}

// ── Rolling MLS epoch archive for server-side clip self-escrow ──────────────
// Retains at most 64 recent `(epoch, 32-byte exporter)` pairs from the last
// 120 seconds (~3 KiB worst case) so when the user clips a server-buffered
// stream, we can escrow every epoch covering the 60 s DVR window to our own
// X25519 identity key. Zeroized on drop and cleared on voice leave / logout.

const CLIP_ARCHIVE_RETENTION: Duration = Duration::from_secs(120);
const CLIP_ARCHIVE_MAX_EPOCHS: usize = 64;

struct ClipEpochArchive {
    entries: VecDeque<(u32, Zeroizing<[u8; 32]>, Instant)>,
}

impl ClipEpochArchive {
    fn new() -> Self {
        Self { entries: VecDeque::new() }
    }

    fn prune(&mut self, now: Instant) {
        while let Some((_, _, ts)) = self.entries.front() {
            if self.entries.len() > 1 && now.saturating_duration_since(*ts) > CLIP_ARCHIVE_RETENTION {
                self.entries.pop_front();
            } else {
                break;
            }
        }
        while self.entries.len() > CLIP_ARCHIVE_MAX_EPOCHS {
            self.entries.pop_front();
        }
    }
}

fn clip_epoch_archive() -> &'static Mutex<ClipEpochArchive> {
    static ARCHIVE: OnceLock<Mutex<ClipEpochArchive>> = OnceLock::new();
    ARCHIVE.get_or_init(|| Mutex::new(ClipEpochArchive::new()))
}

/// Record the current MLS epoch's 32-byte exporter into the rolling clip archive.
pub fn record_clip_epoch(epoch: u64, exporter: &[u8]) {
    if exporter.len() != 32 {
        return;
    }
    let mut secret = Zeroizing::new([0u8; 32]);
    secret.copy_from_slice(exporter);
    let now = Instant::now();
    let mut arch = clip_epoch_archive().lock().unwrap_or_else(|e| e.into_inner());
    let ep = epoch as u32;
    if let Some(existing) = arch.entries.iter_mut().find(|(e, _, _)| *e == ep) {
        existing.1 = secret;
        existing.2 = now;
    } else {
        arch.entries.push_back((ep, secret, now));
    }
    arch.prune(now);
}

/// Clear and zeroize all archived MLS clip epochs (called on voice leave / logout).
pub fn clear_clip_epoch_archive() {
    let mut arch = clip_epoch_archive().lock().unwrap_or_else(|e| e.into_inner());
    arch.entries.clear();
}

/// Snapshot all archived `(epoch, exporter)` pairs from the current voice session.
pub fn snapshot_clip_epochs() -> Vec<(u32, [u8; 32])> {
    let now = Instant::now();
    let mut arch = clip_epoch_archive().lock().unwrap_or_else(|e| e.into_inner());
    arch.prune(now);
    arch.entries.iter().map(|(e, s, _)| (*e, **s)).collect()
}

/// Oldest `(epoch, recorded_at)` currently retained in the rolling MLS archive.
/// Used by Live Stream Rewind to pass `min_epoch` to `/dvr/meta` and bound the
/// scrub bar to the decryptable time range for late joiners.
pub fn earliest_clip_epoch() -> Option<(u32, Instant)> {
    let now = Instant::now();
    let mut arch = clip_epoch_archive().lock().unwrap_or_else(|e| e.into_inner());
    arch.prune(now);
    arch.entries.front().map(|(e, _, ts)| (*e, *ts))
}

/// Derive a single `(sender, kind)` 32-byte AES-256-GCM key from an MLS epoch exporter.
pub fn derive_sender_kind_key(exporter: &[u8; 32], sender: &str, kind: Kind) -> Zeroizing<[u8; 32]> {
    let prk = hkdf::Prk::new_less_safe(hkdf::HKDF_SHA256, exporter);
    let mut info = Vec::with_capacity(KEY_DOMAIN.len() + sender.len() + 16);
    info.extend_from_slice(KEY_DOMAIN);
    info.push(0);
    info.extend_from_slice(sender.as_bytes());
    info.push(0);
    info.extend_from_slice(kind.label());
    let mut out = Zeroizing::new([0u8; 32]);
    prk.expand(&[&info], Len32)
        .and_then(|o| o.fill(&mut *out))
        .expect("HKDF expand of a 32-byte key cannot fail");
    out
}

/// Offline stateless decryption of a sealed audio payload (`.dcdvr` replay) using
/// a historical epoch exporter secret. Returns `None` on wrong key/epoch/AAD/tag.
pub fn open_audio_with_exporter(
    exporter: &[u8; 32],
    kind: Kind,
    sender: &str,
    sequence: u16,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    if sealed.len() < AUDIO_SEAL_OVERHEAD {
        return None;
    }
    let counter = u64::from_le_bytes(sealed[4..12].try_into().ok()?);
    let key = derive_sender_kind_key(exporter, sender, kind);
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    let cipher = Aes256Gcm::new_from_slice(&*key).ok()?;
    let aad = audio_aad(kind, sender, sequence);
    cipher
        .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[12..], aad: &aad })
        .ok()
}

/// Offline stateless decryption of a reassembled sealed video frame (`.dcdvr` replay)
/// using a historical epoch exporter secret.
pub fn open_video_frame_with_exporter(
    exporter: &[u8; 32],
    sender: &str,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    if sealed.len() < VIDEO_SEAL_OVERHEAD {
        return None;
    }
    let salt = u32::from_le_bytes(sealed[4..8].try_into().ok()?);
    let key = derive_sender_kind_key(exporter, sender, Kind::Video);
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&salt.to_le_bytes());
    nonce[4..8].copy_from_slice(&frame_id.to_le_bytes());
    let cipher = Aes256Gcm::new_from_slice(&*key).ok()?;
    let aad = video_aad(sender, frame_id, is_keyframe, codec);
    cipher
        .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[8..], aad: &aad })
        .ok()
}

/// Offline stateless decryption of a sealed `STREAM_ANNOTATION` payload (`.dcdvr` replay)
/// using a historical epoch exporter secret.
pub fn open_annotation_with_exporter(
    exporter: &[u8; 32],
    sender: &str,
    from_uid: i64,
    stream_owner_uid: i64,
    target_uid: i64,
    seq: u64,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    if sealed.len() < AUDIO_SEAL_OVERHEAD {
        return None;
    }
    let counter = u64::from_le_bytes(sealed[4..12].try_into().ok()?);
    let key = derive_sender_kind_key(exporter, sender, Kind::Annotation);
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    let cipher = Aes256Gcm::new_from_slice(&*key).ok()?;
    let aad = annotation_aad(from_uid, stream_owner_uid, target_uid, seq);
    cipher
        .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[12..], aad: &aad })
        .ok()
}

fn name_bytes(username: &str) -> [u8; SENDER_ID_SIZE] {
    let mut out = [0u8; SENDER_ID_SIZE];
    let b = username.as_bytes();
    let n = b.len().min(SENDER_ID_SIZE);
    out[..n].copy_from_slice(&b[..n]);
    out
}

fn audio_aad(kind: Kind, username: &str, sequence: u16) -> [u8; 1 + SENDER_ID_SIZE + 2] {
    let mut aad = [0u8; 1 + SENDER_ID_SIZE + 2];
    aad[0] = kind.packet_type();
    aad[1..1 + SENDER_ID_SIZE].copy_from_slice(&name_bytes(username));
    aad[1 + SENDER_ID_SIZE..].copy_from_slice(&sequence.to_le_bytes());
    aad
}

fn video_aad(username: &str, frame_id: u32, is_keyframe: bool, codec: u8) -> [u8; 1 + SENDER_ID_SIZE + 6] {
    let mut aad = [0u8; 1 + SENDER_ID_SIZE + 6];
    aad[0] = PACKET_TYPE_VIDEO_SEALED;
    aad[1..1 + SENDER_ID_SIZE].copy_from_slice(&name_bytes(username));
    aad[1 + SENDER_ID_SIZE..1 + SENDER_ID_SIZE + 4].copy_from_slice(&frame_id.to_le_bytes());
    aad[1 + SENDER_ID_SIZE + 4] = is_keyframe as u8;
    aad[1 + SENDER_ID_SIZE + 5] = codec;
    aad
}

pub(crate) fn plugin_data_aad(from_uid: i64, seq: u64) -> [u8; 27] {
    let mut aad = [0u8; 27];
    aad[..11].copy_from_slice(b"plugin-data");
    aad[11..19].copy_from_slice(&from_uid.to_le_bytes());
    aad[19..27].copy_from_slice(&seq.to_le_bytes());
    aad
}

pub(crate) fn annotation_aad(
    from_uid: i64,
    stream_owner_uid: i64,
    target_uid: i64,
    seq: u64,
) -> [u8; 42] {
    let mut aad = [0u8; 42];
    aad[..10].copy_from_slice(b"annotation");
    aad[10..18].copy_from_slice(&from_uid.to_le_bytes());
    aad[18..26].copy_from_slice(&stream_owner_uid.to_le_bytes());
    aad[26..34].copy_from_slice(&target_uid.to_le_bytes());
    aad[34..42].copy_from_slice(&seq.to_le_bytes());
    aad
}

fn remote_input_aad(sender: &str, target: &str, sequence: u16) -> [u8; 1 + SENDER_ID_SIZE * 2 + 2] {
    let mut aad = [0u8; 1 + SENDER_ID_SIZE * 2 + 2];
    aad[0] = PACKET_TYPE_REMOTE_INPUT_SEALED;
    aad[1..1 + SENDER_ID_SIZE].copy_from_slice(&name_bytes(sender));
    aad[1 + SENDER_ID_SIZE..1 + SENDER_ID_SIZE * 2].copy_from_slice(&name_bytes(target));
    aad[1 + SENDER_ID_SIZE * 2..].copy_from_slice(&sequence.to_le_bytes());
    aad
}

fn next_remote_input_counter() -> u64 {
    static NEXT: OnceLock<AtomicU64> = OnceLock::new();
    NEXT.get_or_init(|| AtomicU64::new(random_u64())).fetch_add(1, Ordering::Relaxed)
}

/// Seal a remote-input payload into `out` without heap allocation.
/// Output format: `[epoch u32 LE][counter u64 LE][ciphertext][16 B GCM tag]`.
pub fn seal_remote_input_into(
    ring: &KeyRing,
    target: &str,
    sequence: u16,
    plain: &[u8],
    out: &mut [u8],
) -> Option<usize> {
    let total = AUDIO_SEAL_OVERHEAD + plain.len();
    if out.len() < total {
        return None;
    }
    let (epoch, cipher) = ring.own_cipher_at(Kind::RemoteInput, Instant::now)?;
    let counter = next_remote_input_counter();
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    let aad = remote_input_aad(&ring.username, target, sequence);

    out[0..4].copy_from_slice(&epoch.to_le_bytes());
    out[4..12].copy_from_slice(&counter.to_le_bytes());
    out[12..12 + plain.len()].copy_from_slice(plain);
    let tag = cipher
        .encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut out[12..12 + plain.len()])
        .ok()?;
    out[12 + plain.len()..total].copy_from_slice(tag.as_slice());
    Some(total)
}

/// Open a sealed remote-input payload from `sender` into `out` without heap
/// allocation. Rejects unknown epochs/members, tampered AAD/tag, and replays.
pub fn open_remote_input_into(
    ring: &KeyRing,
    sender: &str,
    target: &str,
    sequence: u16,
    sealed: &[u8],
    out: &mut [u8],
) -> Option<usize> {
    if sealed.len() < AUDIO_SEAL_OVERHEAD {
        return None;
    }
    let plain_len = sealed.len() - AUDIO_SEAL_OVERHEAD;
    if out.len() < plain_len {
        return None;
    }
    let epoch = u32::from_le_bytes(sealed[0..4].try_into().ok()?);
    let counter = u64::from_le_bytes(sealed[4..12].try_into().ok()?);
    let member = ring.peer_member(sender, epoch)?;
    let replay = member.replay(Kind::RemoteInput);
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(counter) {
        return None;
    }
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    let cipher = member.cipher(Kind::RemoteInput);
    let aad = remote_input_aad(sender, target, sequence);

    out[..plain_len].copy_from_slice(&sealed[12..12 + plain_len]);
    let tag = Tag::from_slice(&sealed[12 + plain_len..]);
    cipher
        .decrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut out[..plain_len], tag)
        .ok()?;
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).accept(counter) {
        return None;
    }
    Some(plain_len)
}

/// The next audio nonce counter: one sequence for every `AudioSealer` in the
/// process (every kind, every pipeline), started at a random 64-bit value.
///
/// It used to be a per-sealer counter from 1, on the theory that the key
/// changes with the epoch. It doesn't change on a pipeline restart: stopping
/// and restarting a screen share built a new stream-audio sealer under the
/// same K(epoch, uid, kind) and replayed nonces 1, 2, 3… — and two sessions
/// of one account in a channel share that key from the first packet. A
/// repeated (key, nonce) pair lets anyone holding both ciphertexts recover
/// the GCM authentication key and forge packets (review S9). One shared
/// sequence never repeats inside the process however sealers come and go;
/// the random start puts another process holding the same key on an
/// independent stretch of the 2^64 space (two runs of n packets overlap
/// with probability about 2n / 2^64). Wrapping is harmless: the space is
/// 2^64 wide whatever the start.
pub(crate) fn next_audio_counter() -> u64 {
    static NEXT: OnceLock<AtomicU64> = OnceLock::new();
    NEXT.get_or_init(|| AtomicU64::new(random_u64())).fetch_add(1, Ordering::Relaxed)
}

/// Seals one audio kind (voice or stream audio) for our member. Cheap to
/// build per pipeline: the nonce sequence is process-wide
/// (`next_audio_counter`), never per sealer.
pub struct AudioSealer {
    kind: Kind,
}

impl AudioSealer {
    pub fn new(kind: Kind) -> AudioSealer {
        AudioSealer { kind }
    }

    /// Seal one Opus payload. `None` when the ring can't send (no epoch yet,
    /// or quarantined) — the caller skips the packet.
    pub fn seal(&self, ring: &KeyRing, sequence: u16, plain: &[u8]) -> Option<Vec<u8>> {
        self.seal_with_clock(ring, sequence, plain, Instant::now)
    }

    /// [`seal`](Self::seal) as at `now`: which epoch seals depends on the time
    /// only during a sealing grace (`KeyRing::rotated_sealing_previous`).
    #[cfg(test)]
    pub(crate) fn seal_at(&self, ring: &KeyRing, sequence: u16, plain: &[u8], now: Instant) -> Option<Vec<u8>> {
        self.seal_with_clock(ring, sequence, plain, || now)
    }

    fn seal_with_clock(
        &self,
        ring: &KeyRing,
        sequence: u16,
        plain: &[u8],
        now: impl FnOnce() -> Instant,
    ) -> Option<Vec<u8>> {
        let (epoch, cipher) = ring.own_cipher_at(self.kind, now)?;
        let counter = next_audio_counter();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let aad = audio_aad(self.kind, &ring.username, sequence);
        let ct = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: plain, aad: &aad }).ok()?;
        let mut out = Vec::with_capacity(12 + ct.len());
        out.extend_from_slice(&epoch.to_le_bytes());
        out.extend_from_slice(&counter.to_le_bytes());
        out.extend_from_slice(&ct);
        Some(out)
    }
}

/// Open a sealed audio payload from `sender`. `None` = wrong/unknown epoch or
/// member, replayed, or tampered.
pub fn open_audio(ring: &KeyRing, kind: Kind, sender: &str, sequence: u16, sealed: &[u8]) -> Option<Vec<u8>> {
    if sealed.len() < AUDIO_SEAL_OVERHEAD {
        return None;
    }
    let epoch = u32::from_le_bytes(sealed[0..4].try_into().ok()?);
    let counter = u64::from_le_bytes(sealed[4..12].try_into().ok()?);
    let member = ring.peer_member(sender, epoch)?;
    let replay = member.replay(kind);
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(counter) {
        return None;
    }
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    let cipher = member.cipher(kind);
    let aad = audio_aad(kind, sender, sequence);
    let plain = cipher.decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[12..], aad: &aad }).ok()?;
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).accept(counter) {
        return None;
    }
    Some(plain)
}

/// [`open_audio`] where the payload lies: on success the plaintext is
/// `sealed[range]` (the seal header and tag are left around it), decrypted in
/// place, nothing allocated. `None` exactly when `open_audio` gives `None`.
pub fn open_audio_in_place(
    ring: &KeyRing,
    kind: Kind,
    sender: &str,
    sequence: u16,
    sealed: &mut [u8],
) -> Option<std::ops::Range<usize>> {
    let n = sealed.len();
    if n < AUDIO_SEAL_OVERHEAD {
        return None;
    }
    let epoch = u32::from_le_bytes(sealed[0..4].try_into().ok()?);
    let counter = u64::from_le_bytes(sealed[4..12].try_into().ok()?);
    let member = ring.peer_member(sender, epoch)?;
    let replay = member.replay(kind);
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(counter) {
        return None;
    }
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    let cipher = member.cipher(kind);
    let aad = audio_aad(kind, sender, sequence);
    let tag = *Tag::<aes_gcm::aead::consts::U16>::from_slice(&sealed[n - 16..]);
    cipher
        .decrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut sealed[12..n - 16], &tag)
        .ok()?;
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).accept(counter) {
        return None;
    }
    Some(12..n - 16)
}

/// Seal one encoded video frame (before chunking). `stream_salt` is fixed
/// for the life of one stream. `None` when the ring can't send. A sender
/// seals into a buffer it keeps instead (`seal_video_frame_into`).
pub fn seal_video_frame(
    ring: &KeyRing,
    stream_salt: u32,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    frame: &[u8],
) -> Option<Vec<u8>> {
    seal_video_frame_with_clock(ring, stream_salt, frame_id, is_keyframe, codec, frame, Instant::now)
}

/// [`seal_video_frame`] as at `now` (which epoch seals depends on the time
/// only during a sealing grace).
#[cfg(test)]
pub(crate) fn seal_video_frame_at(
    ring: &KeyRing,
    stream_salt: u32,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    frame: &[u8],
    now: Instant,
) -> Option<Vec<u8>> {
    seal_video_frame_with_clock(ring, stream_salt, frame_id, is_keyframe, codec, frame, || now)
}

fn seal_video_frame_with_clock(
    ring: &KeyRing,
    stream_salt: u32,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    frame: &[u8],
    now: impl FnOnce() -> Instant,
) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    seal_video_frame_into_with_clock(ring, stream_salt, frame_id, is_keyframe, codec, frame, &mut out, now)
        .then_some(out)
}

/// [`seal_video_frame`] into `out`, whose allocation is reused (it is
/// cleared first): the frame is copied in once, after the 8-byte header, and
/// encrypted where it lies, then the tag appended. The bytes are exactly
/// `seal_video_frame`'s. It used to encrypt into a new `Vec` and copy that
/// into a second one with the header: two allocations and two copies of
/// every frame sent (audit 2, D-9). False (and `out` empty) when the ring
/// can't send.
pub fn seal_video_frame_into(
    ring: &KeyRing,
    stream_salt: u32,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    frame: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    seal_video_frame_into_with_clock(ring, stream_salt, frame_id, is_keyframe, codec, frame, out, Instant::now)
}

#[allow(clippy::too_many_arguments)]
fn seal_video_frame_into_with_clock(
    ring: &KeyRing,
    stream_salt: u32,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    frame: &[u8],
    out: &mut Vec<u8>,
    now: impl FnOnce() -> Instant,
) -> bool {
    out.clear();
    let Some((epoch, cipher)) = ring.own_cipher_at(Kind::Video, now) else {
        return false;
    };
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&stream_salt.to_le_bytes());
    nonce[4..8].copy_from_slice(&frame_id.to_le_bytes());
    let aad = video_aad(&ring.username, frame_id, is_keyframe, codec);
    out.reserve(VIDEO_SEAL_OVERHEAD + frame.len());
    out.extend_from_slice(&epoch.to_le_bytes());
    out.extend_from_slice(&stream_salt.to_le_bytes());
    out.extend_from_slice(frame);
    match cipher.encrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut out[8..]) {
        Ok(tag) => {
            out.extend_from_slice(&tag);
            true
        }
        Err(_) => {
            out.clear();
            false
        }
    }
}

/// Open a reassembled sealed frame from `sender`.
pub fn open_video_frame(
    ring: &KeyRing,
    sender: &str,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    if sealed.len() < VIDEO_SEAL_OVERHEAD {
        return None;
    }
    let epoch = u32::from_le_bytes(sealed[0..4].try_into().ok()?);
    let salt = u32::from_le_bytes(sealed[4..8].try_into().ok()?);
    let seq = video_replay_seq(salt, frame_id);
    let member = ring.peer_member(sender, epoch)?;
    let replay = member.replay(Kind::Video);
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(seq) {
        return None;
    }
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&salt.to_le_bytes());
    nonce[4..8].copy_from_slice(&frame_id.to_le_bytes());
    let cipher = member.cipher(Kind::Video);
    let aad = video_aad(sender, frame_id, is_keyframe, codec);
    let plain = cipher.decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[8..], aad: &aad }).ok()?;
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).accept(seq) {
        return None;
    }
    Some(plain)
}

/// Open a reassembled sealed frame from `sender` where it lies: on success
/// `frame` holds the plaintext, decrypted in place, and the seal header and
/// tag dropped (a pooled buffer moves nothing; an unpooled one, as in the
/// Electron addon, moves the plaintext down eight bytes, so it still starts
/// its allocation and `into_vec` stays free). A padded buffer keeps its
/// zeroed padding after the plaintext. The plaintext is exactly
/// [`open_video_frame`]'s. False = wrong/unknown epoch or member, replayed,
/// or tampered (drop the frame).
pub fn open_video_frame_buf(
    ring: &KeyRing,
    sender: &str,
    frame_id: u32,
    is_keyframe: bool,
    codec: u8,
    frame: &mut FrameBuf,
) -> bool {
    let n = frame.len();
    if n < VIDEO_SEAL_OVERHEAD {
        return false;
    }
    let (Ok(epoch), Ok(salt)) = (frame[0..4].try_into(), frame[4..8].try_into()) else {
        return false;
    };
    let (epoch, salt) = (u32::from_le_bytes(epoch), u32::from_le_bytes(salt));
    let seq = video_replay_seq(salt, frame_id);
    let Some(member) = ring.peer_member(sender, epoch) else {
        return false;
    };
    let replay = member.replay(Kind::Video);
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(seq) {
        return false;
    }
    let mut nonce = [0u8; 12];
    nonce[..4].copy_from_slice(&salt.to_le_bytes());
    nonce[4..8].copy_from_slice(&frame_id.to_le_bytes());
    let cipher = member.cipher(Kind::Video);
    let aad = video_aad(sender, frame_id, is_keyframe, codec);
    let tag = *Tag::<aes_gcm::aead::consts::U16>::from_slice(&frame[n - 16..]);
    if cipher
        .decrypt_in_place_detached(Nonce::from_slice(&nonce), &aad, &mut frame[8..n - 16], &tag)
        .is_err()
    {
        return false;
    }
    if !replay.lock().unwrap_or_else(|e| e.into_inner()).accept(seq) {
        return false;
    }
    frame.truncate(n - 16);
    frame.advance(8);
    true
}

/// The `stream_salt` for a new video stream: a process-wide sequence with a
/// random 32-bit start. Each `VideoSender` restarts its frame ids at 0 under
/// the same epoch key, so the salt is what keeps nonces apart; drawing it at
/// random each time left two streams in one epoch a 2^-32 chance of sharing
/// one. The sequence makes salts distinct within the process (for 2^32
/// streams); the random start keeps another process holding the same key
/// independent.
pub fn next_stream_salt() -> u32 {
    static NEXT: OnceLock<AtomicU32> = OnceLock::new();
    NEXT.get_or_init(|| AtomicU32::new(random_u64() as u32)).fetch_add(1, Ordering::Relaxed)
}

/// 64 random bits from the system RNG. Should the RNG ever fail, fall back to
/// the clock (logged): still a fresh start per process, never a fixed one.
fn random_u64() -> u64 {
    use ring::rand::SecureRandom;
    let mut b = [0u8; 8];
    if ring::rand::SystemRandom::new().fill(&mut b).is_ok() {
        return u64::from_le_bytes(b);
    }
    log::warn!("[frame-crypto] system RNG failed; seeding media nonces from the clock");
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ ((std::process::id() as u64) << 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ring_for(username: &str, epoch: u64, exporter: &[u8]) -> KeyRing {
        let members = vec!["alice".to_string(), "bob".to_string()];
        KeyRing::empty(username).rotated(EpochKeys::derive(epoch, exporter, &members))
    }

    #[test]
    fn audio_round_trip_and_tamper() {
        let ex = [9u8; 32];
        let alice = ring_for("alice", 3, &ex);
        let bob = ring_for("bob", 3, &ex);
        let sealer = AudioSealer::new(Kind::Voice);
        let sealed = sealer.seal(&alice, 17, b"opus-frame").unwrap();
        assert_eq!(sealed.len(), b"opus-frame".len() + AUDIO_SEAL_OVERHEAD);
        assert_eq!(open_audio(&bob, Kind::Voice, "alice", 17, &sealed).unwrap(), b"opus-frame");
        // wrong kind, sequence, sender, or a flipped byte all fail
        assert!(open_audio(&bob, Kind::StreamAudio, "alice", 17, &sealed).is_none());
        assert!(open_audio(&bob, Kind::Voice, "alice", 18, &sealed).is_none());
        assert!(open_audio(&bob, Kind::Voice, "bob", 17, &sealed).is_none());
        let mut t = sealed.clone();
        *t.last_mut().unwrap() ^= 1;
        assert!(open_audio(&bob, Kind::Voice, "alice", 17, &t).is_none());
        // two seals never share a counter
        let s2 = sealer.seal(&alice, 18, b"x").unwrap();
        assert_ne!(&sealed[4..12], &s2[4..12]);
    }

    /// In place and allocating open agree: the same plaintext, the same
    /// refusals (wrong kind, sequence, sender, tampering, too short).
    #[test]
    fn audio_opens_in_place_like_open_audio() {
        let ex = [9u8; 32];
        let (alice, bob_inplace, bob_alloc) = (
            ring_for("alice", 3, &ex),
            ring_for("bob", 3, &ex),
            ring_for("bob", 3, &ex),
        );
        let sealed = AudioSealer::new(Kind::Voice).seal(&alice, 17, b"\x00opus-frame").unwrap();
        let mut buf = sealed.clone();
        let r = open_audio_in_place(&bob_inplace, Kind::Voice, "alice", 17, &mut buf).unwrap();
        assert_eq!(&buf[r], &open_audio(&bob_alloc, Kind::Voice, "alice", 17, &sealed).unwrap()[..]);
        // Replaying the same packet on either ring is rejected.
        assert!(open_audio_in_place(&bob_inplace, Kind::Voice, "alice", 17, &mut sealed.clone()).is_none());
        assert!(open_audio(&bob_alloc, Kind::Voice, "alice", 17, &sealed).is_none());

        let bob_fresh = ring_for("bob", 3, &ex);
        let mut tampered = sealed.clone();
        tampered[14] ^= 1;
        for (kind, sender, seq, bytes) in [
            (Kind::StreamAudio, "alice", 17, &sealed),
            (Kind::Voice, "alice", 18, &sealed),
            (Kind::Voice, "bob", 17, &sealed),
            (Kind::Voice, "alice", 17, &tampered),
        ] {
            assert!(open_audio(&bob_fresh, kind, sender, seq, bytes).is_none());
            assert!(open_audio_in_place(&bob_fresh, kind, sender, seq, &mut bytes.clone()).is_none());
        }
        assert!(open_audio_in_place(&bob_fresh, Kind::Voice, "alice", 17, &mut sealed[..AUDIO_SEAL_OVERHEAD - 1].to_vec()).is_none());
        // None of the failed attempts above consumed or advanced bob_fresh's window.
        assert!(open_audio(&bob_fresh, Kind::Voice, "alice", 17, &sealed).is_some());
    }

    #[test]
    fn epoch_mismatch_and_grace() {
        let alice3 = ring_for("alice", 3, &[1u8; 32]);
        let bob4 = ring_for("bob", 4, &[2u8; 32]);
        let sealed = AudioSealer::new(Kind::Voice).seal(&alice3, 1, b"a").unwrap();
        assert!(open_audio(&bob4, Kind::Voice, "alice", 1, &sealed).is_none());
        // bob rotates 3 → 4: epoch 3 still opens during the grace period
        let bob3 = ring_for("bob", 3, &[1u8; 32]);
        let bob34 = bob3.rotated(EpochKeys::derive(4, &[2u8; 32], &["alice".into(), "bob".into()]));
        assert_eq!(bob34.epoch(), Some(4));
        assert!(open_audio(&bob34, Kind::Voice, "alice", 1, &sealed).is_some());
    }

    #[test]
    fn video_frame_round_trip() {
        let ex = [5u8; 32];
        let alice = ring_for("alice", 1, &ex);
        let bob = ring_for("bob", 1, &ex);
        let frame = vec![7u8; 5000];
        let salt = next_stream_salt();
        let sealed = seal_video_frame(&alice, salt, 42, true, 3, &frame).unwrap();
        assert_eq!(sealed.len(), frame.len() + VIDEO_SEAL_OVERHEAD);
        assert_eq!(open_video_frame(&bob, "alice", 42, true, 3, &sealed).unwrap(), frame);
        assert!(open_video_frame(&bob, "alice", 43, true, 3, &sealed).is_none());
        assert!(open_video_frame(&bob, "alice", 42, false, 3, &sealed).is_none());
        assert!(open_video_frame(&bob, "alice", 42, true, 4, &sealed).is_none());
    }

    /// In place (pooled buffer) and allocating (unpooled) open the same frame
    /// to the same plaintext, and refuse the same tampering.
    #[test]
    fn video_frame_opens_in_place_or_not_alike() {
        use super::super::frame_pool::FramePool;
        let pool: &'static FramePool = Box::leak(Box::new(FramePool::new(4, 1 << 20)));
        let ex = [6u8; 32];
        let (alice, bob) = (ring_for("alice", 1, &ex), ring_for("bob", 1, &ex));
        let frame: Vec<u8> = (0..5000u32).map(|i| (i * 7) as u8).collect();
        let sealed = seal_video_frame(&alice, next_stream_salt(), 9, false, 1, &frame).unwrap();

        let mut pooled = pool.take_copy(&sealed);
        let base = pooled.as_ptr();
        assert!(open_video_frame_buf(&bob, "alice", 9, false, 1, &mut pooled));
        assert_eq!(pooled, frame);
        assert_eq!(pooled.as_ptr(), unsafe { base.add(8) }, "decrypted where it lay");
        // Replaying the same frame onto `bob` is rejected.
        assert!(!open_video_frame_buf(&bob, "alice", 9, false, 1, &mut pool.take_copy(&sealed)));

        let bob_plain = ring_for("bob", 1, &ex);
        let mut plain = FrameBuf::from(sealed.clone());
        assert!(open_video_frame_buf(&bob_plain, "alice", 9, false, 1, &mut plain));
        assert_eq!(plain, frame);
        assert!(!plain.is_pooled());

        let bob_bad = ring_for("bob", 1, &ex);
        for mut bad in [pool.take_copy(&sealed), FrameBuf::from(sealed.clone())] {
            let last = bad.len() - 1;
            bad[last] ^= 1;
            assert!(!open_video_frame_buf(&bob_bad, "alice", 9, false, 1, &mut bad));
        }
        for mut wrong in [pool.take_copy(&sealed), FrameBuf::from(sealed.clone())] {
            assert!(!open_video_frame_buf(&bob_bad, "alice", 10, false, 1, &mut wrong));
        }
        let mut short = pool.take_copy(&sealed[..VIDEO_SEAL_OVERHEAD - 1]);
        assert!(!open_video_frame_buf(&bob_bad, "alice", 9, false, 1, &mut short));

        // Taken buffers (pooled or not) keep their zeroed padding after the
        // plaintext; an unpooled one still starts its allocation.
        static OFF: super::super::frame_pool::FramePool = super::super::frame_pool::FramePool::disabled();
        for src in [pool, &OFF] {
            let bob_src = ring_for("bob", 1, &ex);
            let mut b = src.take_copy(&sealed);
            let base = b.as_ptr();
            assert!(open_video_frame_buf(&bob_src, "alice", 9, false, 1, &mut b));
            assert_eq!(b, frame);
            assert!(b.has_padding());
            assert!(b.with_padding().unwrap()[frame.len()..].iter().all(|&x| x == 0));
            if !src.is_enabled() {
                assert_eq!(b.as_ptr(), base);
                assert_eq!(b.into_vec().as_ptr(), base);
            }
        }
    }

    #[test]
    fn quarantine_and_missing_epoch_block_sending() {
        let ex = [3u8; 32];
        assert!(AudioSealer::new(Kind::Voice).seal(&KeyRing::empty("alice"), 1, b"a").is_none());
        let q = ring_for("alice", 1, &ex).quarantine();
        assert!(!q.can_send());
        assert!(AudioSealer::new(Kind::Voice).seal(&q, 1, b"a").is_none());
        assert!(seal_video_frame(&q, 1, 1, false, 1, b"f").is_none());
        // receiving still works while quarantined
        let alice = ring_for("alice", 1, &ex);
        let sealed = AudioSealer::new(Kind::Voice).seal(&alice, 1, b"a").unwrap();
        let bobq = ring_for("bob", 1, &ex).quarantine();
        assert!(open_audio(&bobq, Kind::Voice, "alice", 1, &sealed).is_some());
    }

    /// Review S9: a sealer rebuilt under the same epoch key (a screen share
    /// stopped and restarted, a second pipeline of the same account) must
    /// never repeat a nonce. Before the fix both sealers started at 1.
    #[test]
    fn restarted_sealers_never_repeat_a_nonce_under_one_key() {
        let ex = [4u8; 32];
        let alice = ring_for("alice", 7, &ex);
        let bob = ring_for("bob", 7, &ex);
        let mut seen = std::collections::HashSet::new();
        for _restart in 0..3 {
            // Built per stream start, as audio_stream_pipeline does; the voice
            // pipeline's sealer runs alongside on the same sequence.
            let stream = AudioSealer::new(Kind::StreamAudio);
            let voice = AudioSealer::new(Kind::Voice);
            for seq in 0..50u16 {
                for (kind, sealer) in [(Kind::StreamAudio, &stream), (Kind::Voice, &voice)] {
                    let sealed = sealer.seal(&alice, seq, b"pcm").unwrap();
                    let counter = u64::from_le_bytes(sealed[4..12].try_into().unwrap());
                    assert!(seen.insert(counter), "nonce {counter} reused");
                    // The transmitted counter is all the receiver needs.
                    assert_eq!(open_audio(&bob, kind, "alice", seq, &sealed).unwrap(), b"pcm");
                }
            }
        }
    }

    #[test]
    fn stream_salts_are_distinct_per_stream() {
        let salts: std::collections::HashSet<u32> = (0..1000).map(|_| next_stream_salt()).collect();
        assert_eq!(salts.len(), 1000);
    }

    #[test]
    fn keys_differ_per_member_kind_and_epoch() {
        let a = MemberKeys::derive(&[1u8; 32], "alice");
        let b = MemberKeys::derive(&[1u8; 32], "bob");
        let a2 = MemberKeys::derive(&[2u8; 32], "alice");
        assert_ne!(a.voice, b.voice);
        assert_ne!(a.voice, a.video);
        assert_ne!(a.voice, a.stream_audio);
        assert_ne!(a.voice, a2.voice);
    }

    #[test]
    fn intra_epoch_replays_are_rejected_including_across_epoch_grace_and_stream_restarts() {
        let ex3 = [0x33; 32];
        let ex4 = [0x44; 32];
        let alice = ring_for("alice", 3, &ex3);
        let bob = ring_for("bob", 3, &ex3);

        // Out-of-order audio packets within REPLAY_WINDOW open once, never twice.
        let sealer = AudioSealer::new(Kind::Voice);
        let p0 = sealer.seal(&alice, 10, b"pkt0").unwrap();
        let p1 = sealer.seal(&alice, 11, b"pkt1").unwrap();
        let p2 = sealer.seal(&alice, 12, b"pkt2").unwrap();
        assert_eq!(open_audio(&bob, Kind::Voice, "alice", 12, &p2).unwrap(), b"pkt2");
        assert_eq!(open_audio(&bob, Kind::Voice, "alice", 10, &p0).unwrap(), b"pkt0");
        assert!(open_audio(&bob, Kind::Voice, "alice", 10, &p0).is_none(), "exact replay rejected");
        assert!(open_audio(&bob, Kind::Voice, "alice", 12, &p2).is_none(), "highest replay rejected");

        // Epoch rotates 3 → 4: epoch 3's replay bitmap carries into `previous`,
        // so p0/p2 stay rejected during the 2 s grace window while unseen p1 opens once.
        let bob34 = bob.rotated(EpochKeys::derive(4, &ex4, &["alice".into(), "bob".into()]));
        assert!(open_audio(&bob34, Kind::Voice, "alice", 10, &p0).is_none(), "replay across rotation rejected");
        assert_eq!(open_audio(&bob34, Kind::Voice, "alice", 11, &p1).unwrap(), b"pkt1");
        assert!(open_audio(&bob34, Kind::Voice, "alice", 11, &p1).is_none());

        // Video stream restart in the same epoch (salt = u32::MAX → 0 wraparound!):
        // stream 1 sends frames 0..=5 under salt = u32::MAX; stream 2 restarts at
        // frame_id = 0 under salt = 0. Stream 2 opens cleanly, and replaying
        // stream 1's keyframe 0 afterwards is rejected.
        let s1_salt = u32::MAX;
        let s2_salt = s1_salt.wrapping_add(1);
        let s1_kf0 = seal_video_frame(&alice, s1_salt, 0, true, 4, b"idr-old").unwrap();
        let s1_f5 = seal_video_frame(&alice, s1_salt, 5, false, 4, b"delta-old").unwrap();
        assert_eq!(open_video_frame(&bob, "alice", 0, true, 4, &s1_kf0).unwrap(), b"idr-old");
        assert_eq!(open_video_frame(&bob, "alice", 5, false, 4, &s1_f5).unwrap(), b"delta-old");
        assert!(open_video_frame(&bob, "alice", 0, true, 4, &s1_kf0).is_none(), "keyframe 0 replay rejected");

        let s2_kf0 = seal_video_frame(&alice, s2_salt, 0, true, 4, b"idr-new").unwrap();
        assert_eq!(open_video_frame(&bob, "alice", 0, true, 4, &s2_kf0).unwrap(), b"idr-new");
        // Stopped stream's unseen frame 3 (from salt = u32::MAX) is now far behind stream 2 and rejected.
        let s1_f3 = seal_video_frame(&alice, s1_salt, 3, false, 4, b"stale-stream").unwrap();
        assert!(open_video_frame(&bob, "alice", 3, false, 4, &s1_f3).is_none());

        // ReplayWindow wrap-around at u64::MAX → 0.
        let mut w = ReplayWindow::new();
        assert!(w.accept(u64::MAX - 1));
        assert!(w.accept(u64::MAX));
        assert!(w.accept(0));
        assert!(w.accept(1));
        assert!(!w.accept(u64::MAX));
        assert!(!w.accept(0));
    }

    #[test]
    fn plugin_data_round_trip_aad_replay_and_grace() {
        let ex1 = [11u8; 32];
        let ex2 = [22u8; 32];
        let members = vec!["101".to_string(), "202".to_string()];
        let alice = KeyRing::empty("101").rotated(EpochKeys::derive(4, &ex1, &members));
        let mut bob = KeyRing::empty("202").rotated(EpochKeys::derive(4, &ex1, &members));

        let sealed = alice.seal_plugin_data(101, 7, b"dota-gsi-snap").unwrap();
        assert_eq!(sealed.len(), b"dota-gsi-snap".len() + AUDIO_SEAL_OVERHEAD);

        // Happy path round-trip.
        assert_eq!(
            bob.open_plugin_data("101", 101, 7, &sealed).unwrap(),
            b"dota-gsi-snap"
        );
        // Replay rejected.
        assert!(bob.open_plugin_data("101", 101, 7, &sealed).is_none());

        // AAD tamper (wrong from_uid or seq) and ciphertext tamper rejected.
        let s2 = alice.seal_plugin_data(101, 8, b"delta").unwrap();
        assert!(bob.open_plugin_data("101", 999, 8, &s2).is_none());
        assert!(bob.open_plugin_data("101", 101, 9, &s2).is_none());
        let mut flipped = s2.clone();
        *flipped.last_mut().unwrap() ^= 0x80;
        assert!(bob.open_plugin_data("101", 101, 8, &flipped).is_none());

        // Previous-epoch grace window accepts an in-flight epoch-4 payload after rotating to epoch 5.
        let in_flight = alice.seal_plugin_data(101, 10, b"in-flight").unwrap();
        bob = bob.rotated(EpochKeys::derive(5, &ex2, &members));
        assert_eq!(
            bob.open_plugin_data("101", 101, 10, &in_flight).unwrap(),
            b"in-flight"
        );

        // Wrong member cannot open even in the same epoch.
        assert!(bob.open_plugin_data("202", 101, 10, &in_flight).is_none());
    }
}

/// The replay window's edges against a reference model (audit 2, C-18).
#[cfg(test)]
#[path = "frame_crypto_replay_tests.rs"]
mod replay_edge_tests;
