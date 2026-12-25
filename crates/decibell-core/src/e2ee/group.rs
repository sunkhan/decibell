//! The MLS group behind one voice-channel session (OpenMLS, RFC 9420).
//! Design: docs/superpowers/specs/2026-09-03-mls-voice-channel-encryption-design.md.
//!
//! One `Driver` task per voice session owns the OpenMLS provider and group
//! and reacts to four inputs — the roster (VOICE_PRESENCE_UPDATE), the
//! server's GroupInfo / commit replies, other members' commit broadcasts,
//! and a 500 ms tick — through a command channel. Every epoch change
//! exports the media keys into the shared `KeyRing` the pipelines read.
//!
//!   join ─► GROUP_INFO_REQ ─► none ─► MlsGroup::new ─► GROUP_CREATE_REQ
//!                          └► some ─► external commit ─► COMMIT_REQ
//!   COMMIT_RES ok ─► merge pending ─► verify leaves ─► keys
//!   COMMIT_BROADCAST ─► process ─► merge ─► verify leaves ─► keys
//!   any failure that leaves us behind ─► resync: rejoin by external commit
//!   roster − members ─► the elected member (lowest verified uid) removes them
//!
//! Identity binding: a leaf's credential is the account uid in decimal —
//! also the media identity the relay stamps on every packet, so per-sender
//! media keys derive from it and a rename changes nothing. After every
//! merge each leaf's (uid, signature key) is checked against central's key
//! directory via the E2EE session. An unverified (or unreadable) leaf
//! quarantines the epoch (nothing is sealed) and the elected member commits
//! its removal — a server can put anyone on the roster, but not a fake
//! identity in the group.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use openmls::prelude::tls_codec::Deserialize as _;
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_rust_crypto::OpenMlsRustCrypto;
use tokio::sync::{mpsc, Mutex};

use super::identity::IdentityKeys;
use super::session as e2ee;
use crate::events;
use crate::media::frame_crypto::{EpochKeys, KeyRing, SharedKeyRing, SEALING_GRACE};
use crate::net::connection::build_packet;
use crate::net::proto::{packet, MlsCommitReq, MlsGroupCreateReq, MlsGroupInfoReq};
use crate::state::AppState;

const CIPHERSUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519;
const EXPORT_LABEL: &str = "decibell-media-v1";
const PRIVACY_CODE_DOMAIN: &[u8] = b"decibell-voice-privacy-v1";
/// A member missing from the roster is removed after this long (a quick
/// reconnect rejoins with a fresh leaf anyway).
const GHOST_GRACE: Duration = Duration::from_secs(3);
/// Base interval for intra-session forward secrecy: even when nobody joins or
/// leaves a long call, each member periodically commits an MLS `self_update`
/// to rotate their leaf HPKE keypair, path secrets, and the channel's media
/// exporter secret. Staggered per uid so members don't collide on one tick.
const SELF_UPDATE_INTERVAL: Duration = Duration::from_secs(15 * 60);
const TICK: Duration = Duration::from_millis(500);
const MAX_JOIN_ATTEMPTS: u32 = 6;
const REPLY_TIMEOUT: Duration = Duration::from_secs(6);

fn self_update_interval(uid: i64) -> Duration {
    SELF_UPDATE_INTERVAL + Duration::from_secs((uid.unsigned_abs() % 60) * 2)
}

/// Derive a 20-digit spoken Voice Privacy Code (`"04821 91034 55280 77319"`,
/// ~66.4 bits of entropy) from the MLS group's `epoch_authenticator` and
/// `channel_id`. Every member in the same verified MLS group state sees the
/// exact same digits; a split group (MITM) produces unrelated codes.
pub fn voice_privacy_code(channel_id: &str, epoch_authenticator: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    use std::fmt::Write as _;
    if epoch_authenticator.is_empty() {
        return String::new();
    }
    let mut h = Sha256::new();
    h.update(PRIVACY_CODE_DOMAIN);
    h.update([0u8]);
    h.update(channel_id.as_bytes());
    h.update([0u8]);
    h.update(epoch_authenticator);
    let digest = h.finalize();
    let mut out = String::with_capacity(23);
    for (i, chunk) in digest.chunks_exact(8).enumerate() {
        if i > 0 {
            out.push(' ');
        }
        let v = u64::from_le_bytes(chunk.try_into().unwrap()) % 100_000;
        let _ = write!(out, "{v:05}");
    }
    out
}

pub enum GroupCmd {
    /// The channel roster (uids) from VOICE_PRESENCE_UPDATE.
    Presence(Vec<i64>),
    GroupInfoRes { exists: bool, epoch: u64, group_info: Vec<u8> },
    CommitRes { success: bool, message: String, epoch: u64 },
    CommitBroadcast { epoch: u64, sender: String, commit: Vec<u8> },
    /// The handle was dropped: stop the driver. (A stream starting needs
    /// nothing from the group: `frame_crypto` keeps media nonces unique
    /// across pipelines on its own.)
    Shutdown,
}

/// What `join_voice_channel` holds; dropping it stops the driver.
pub struct GroupHandle {
    pub tx: mpsc::UnboundedSender<GroupCmd>,
    pub ring: SharedKeyRing,
    pub server_id: String,
    pub channel_id: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for GroupHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(GroupCmd::Shutdown);
        self.task.abort();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    FetchingInfo,
    Creating,
    Joining,
    Operational,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
    None,
    Create,
    Join,
    /// A commit we built while operational (remove / update).
    Own,
}

struct Driver {
    state: Arc<Mutex<AppState>>,
    server_id: String,
    channel_id: String,
    uid: i64,
    write_tx: mpsc::Sender<Vec<u8>>,
    ring: SharedKeyRing,
    provider: OpenMlsRustCrypto,
    signer: SignatureKeyPair,
    credential: CredentialWithKey,
    own_sign_pub: Vec<u8>,
    group: Option<MlsGroup>,
    phase: Phase,
    pending: Pending,
    /// True while our in-flight `Pending::Own` commit is a periodic `self_update`.
    pending_self_update: bool,
    /// Epoch our pending commit creates (for logging / sanity).
    pending_epoch: u64,
    sent_at: Instant,
    last_self_update: Instant,
    self_update_every: Duration,
    join_attempts: u32,
    roster: HashSet<i64>,
    /// uid → signature key verified against central this session.
    verified: HashMap<i64, Vec<u8>>,
    /// Leaves we could not verify in the current epoch (their labels).
    unverified: Vec<String>,
    ghost_since: HashMap<i64, Instant>,
    last_state: String,
    /// Key-directory lookups started from the roster (`prefetch_identities`).
    prefetches: HashMap<i64, tokio::task::JoinHandle<()>>,
    /// Tests: the instant a merge happens at (their packets' clock).
    #[cfg(test)]
    clock: Option<Instant>,
}

/// The GroupInfo request a driver opens with. A join sends it itself, right
/// behind its JOIN, and starts the driver with `info_requested`: on the wire
/// at once (the server answers only once it has the JOIN), instead of
/// whenever the spawned driver first runs.
pub fn group_info_request(channel_id: &str) -> Vec<u8> {
    build_packet(
        packet::Type::MlsGroupInfoReq,
        packet::Payload::MlsGroupInfoReq(MlsGroupInfoReq { channel_id: channel_id.to_string() }),
        None,
    )
}

pub fn start(
    state: Arc<Mutex<AppState>>,
    server_id: String,
    channel_id: String,
    uid: i64,
    identity: &IdentityKeys,
    write_tx: mpsc::Sender<Vec<u8>>,
    ring: SharedKeyRing,
    info_requested: bool,
) -> Result<GroupHandle, String> {
    let provider = OpenMlsRustCrypto::default();
    let sign_pub = identity.sign_public()?.to_vec();
    let signer = SignatureKeyPair::from_raw(SignatureScheme::ED25519, identity.sign_priv.clone(), sign_pub.clone());
    signer
        .store(provider.storage())
        .map_err(|e| format!("store signer: {e:?}"))?;
    if uid <= 0 {
        return Err("no account uid for the voice credential".into());
    }
    let credential: Credential = BasicCredential::new(credential_identity(uid)).into();
    let credential = CredentialWithKey { credential, signature_key: signer.to_public_vec().into() };
    let (tx, rx) = mpsc::unbounded_channel();
    let driver = Driver {
        state,
        server_id: server_id.clone(),
        channel_id: channel_id.clone(),
        uid,
        write_tx,
        ring: ring.clone(),
        provider,
        signer,
        credential,
        own_sign_pub: sign_pub,
        group: None,
        phase: Phase::FetchingInfo,
        pending: Pending::None,
        pending_self_update: false,
        pending_epoch: 0,
        sent_at: Instant::now(),
        last_self_update: Instant::now(),
        self_update_every: self_update_interval(uid),
        join_attempts: 0,
        roster: HashSet::new(),
        verified: HashMap::new(),
        unverified: Vec::new(),
        ghost_since: HashMap::new(),
        last_state: String::new(),
        prefetches: HashMap::new(),
        #[cfg(test)]
        clock: None,
    };
    let task = crate::rt::spawn(driver.run(rx, info_requested));
    Ok(GroupHandle { tx, ring, server_id, channel_id, task })
}

fn create_config() -> MlsGroupCreateConfig {
    MlsGroupCreateConfig::builder()
        .ciphersuite(CIPHERSUITE)
        .use_ratchet_tree_extension(true)
        .wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY)
        .build()
}

fn join_config() -> MlsGroupJoinConfig {
    MlsGroupJoinConfig::builder()
        .use_ratchet_tree_extension(true)
        .wire_format_policy(PURE_PLAINTEXT_WIRE_FORMAT_POLICY)
        .build()
}

/// A leaf's credential identity: the uid in decimal (the media key).
fn credential_identity(uid: i64) -> Vec<u8> {
    uid.to_string().into_bytes()
}

/// The uid a leaf's credential names; None when it isn't ours to read.
fn identity_of(credential: &Credential) -> Option<i64> {
    let basic = BasicCredential::try_from(credential.clone()).ok()?;
    let id = std::str::from_utf8(basic.identity()).ok()?;
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse::<i64>().ok().filter(|u| *u > 0)
}

/// One group member as its leaf names it. An unreadable credential gets
/// uid 0, which never verifies.
struct Leaf {
    uid: i64,
    key: Vec<u8>,
    index: LeafNodeIndex,
}

impl Leaf {
    /// The media key: what the relay stamps as this member's sender id.
    fn media_key(&self) -> String {
        self.uid.to_string()
    }
}

/// When a merged epoch's keys start sealing what we send.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Sealing {
    /// At once: a commit that removed someone (the removed member must not
    /// read on), our own join or create (we hold no earlier epoch of this
    /// group that the others still open).
    AtOnce,
    /// Any other commit (a self-update, ours or anyone's; someone's join):
    /// members merge it at different moments (the committer first: the
    /// server answers it before it broadcasts the commit), so each keeps
    /// sealing with the epoch it had for `SEALING_GRACE` while the others
    /// merge (audit 2, C-40).
    AfterGrace,
}

/// The key ring once `keys` (the merged epoch's) are in.
fn next_ring(ring: &KeyRing, keys: EpochKeys, sealing: Sealing, now: Instant) -> KeyRing {
    match sealing {
        Sealing::AtOnce => ring.rotated(keys),
        Sealing::AfterGrace => ring.rotated_sealing_previous(keys, now + SEALING_GRACE),
    }
}

/// Who is in the group: each leaf's place, uid and signature key.
fn membership(group: &MlsGroup) -> HashSet<(u32, i64, Vec<u8>)> {
    leaves(group).into_iter().map(|l| (l.index.u32(), l.uid, l.key)).collect()
}

/// How a merged commit seals: at once when it took anyone out of `before`.
fn sealing_after(before: &HashSet<(u32, i64, Vec<u8>)>, group: &MlsGroup) -> Sealing {
    let after = membership(group);
    if before.iter().all(|m| after.contains(m)) { Sealing::AfterGrace } else { Sealing::AtOnce }
}

fn leaves(group: &MlsGroup) -> Vec<Leaf> {
    group
        .members()
        .map(|m| Leaf {
            uid: identity_of(&m.credential).unwrap_or(0),
            key: m.signature_key.clone(),
            index: m.index,
        })
        .collect()
}

impl Driver {
    /// When a merge happens (the sealing grace runs from it).
    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(t) = self.clock {
            return t;
        }
        Instant::now()
    }

    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<GroupCmd>, info_requested: bool) {
        if info_requested {
            self.begin_fetch();
        } else {
            self.request_group_info().await;
        }
        let mut tick = tokio::time::interval(TICK);
        loop {
            tokio::select! {
                cmd = rx.recv() => {
                    match cmd {
                        None | Some(GroupCmd::Shutdown) => break,
                        Some(GroupCmd::Presence(roster)) => self.on_presence(roster).await,
                        Some(GroupCmd::GroupInfoRes { exists, epoch, group_info }) => {
                            self.on_group_info(exists, epoch, group_info).await
                        }
                        Some(GroupCmd::CommitRes { success, message, epoch }) => {
                            self.on_commit_res(success, message, epoch).await
                        }
                        Some(GroupCmd::CommitBroadcast { epoch, sender, commit }) => {
                            self.on_commit_broadcast(epoch, sender, commit).await
                        }
                    }
                }
                _ = tick.tick() => self.on_tick().await,
            }
        }
        log::info!("[mls] {} driver stopped", self.channel_id);
    }

    // ── Outbound ────────────────────────────────────────────────

    async fn send(&self, ty: packet::Type, payload: packet::Payload) {
        let data = build_packet(ty, payload, None);
        if tokio::time::timeout(Duration::from_secs(5), self.write_tx.send(data)).await.is_err() {
            log::warn!("[mls] {} send timed out", self.channel_id);
        }
    }

    async fn request_group_info(&mut self) {
        self.begin_fetch();
        self.send(
            packet::Type::MlsGroupInfoReq,
            packet::Payload::MlsGroupInfoReq(MlsGroupInfoReq { channel_id: self.channel_id.clone() }),
        )
        .await;
    }

    /// Waiting for GroupInfo: from a request just sent (ours or the join's).
    fn begin_fetch(&mut self) {
        self.phase = Phase::FetchingInfo;
        self.pending = Pending::None;
        self.pending_self_update = false;
        self.sent_at = Instant::now();
        self.emit("joining");
    }

    fn emit(&mut self, state: &str) {
        let epoch = self.group.as_ref().map(|g| g.epoch().as_u64()).unwrap_or(0);
        let members = self.group.as_ref().map(|g| g.members().count() as u32).unwrap_or(0);
        let privacy_code = if state == "ready" {
            self.group
                .as_ref()
                .map(|g| voice_privacy_code(&self.channel_id, g.epoch_authenticator().as_slice()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let key = format!("{state}:{epoch}:{members}:{}:{privacy_code}", self.unverified.join(","));
        if key == self.last_state {
            return;
        }
        self.last_state = key;
        events::emit_voice_e2ee_state(events::VoiceE2eeStatePayload {
            server_id: self.server_id.clone(),
            channel_id: self.channel_id.clone(),
            state: state.to_string(),
            epoch,
            members,
            unverified: self.unverified.clone(),
            privacy_code,
        });
    }

    // ── Group info / create / join ──────────────────────────────

    async fn on_group_info(&mut self, exists: bool, epoch: u64, group_info: Vec<u8>) {
        if self.phase != Phase::FetchingInfo {
            return;
        }
        if !exists {
            match MlsGroup::new(&self.provider, &self.signer, &create_config(), self.credential.clone()) {
                Ok(group) => {
                    let gi = match group
                        .export_group_info(self.provider.crypto(), &self.signer, true)
                        .map_err(|e| format!("{e:?}"))
                        .and_then(|m| m.to_bytes().map_err(|e| format!("{e:?}")))
                    {
                        Ok(b) => b,
                        Err(e) => {
                            log::error!("[mls] export group info: {e}");
                            return;
                        }
                    };
                    self.group = Some(group);
                    self.phase = Phase::Creating;
                    self.pending = Pending::Create;
                    self.pending_epoch = 0;
                    self.sent_at = Instant::now();
                    self.send(
                        packet::Type::MlsGroupCreateReq,
                        packet::Payload::MlsGroupCreateReq(MlsGroupCreateReq {
                            channel_id: self.channel_id.clone(),
                            group_info: gi,
                        }),
                    )
                    .await;
                }
                Err(e) => log::error!("[mls] create group: {e:?}"),
            }
            return;
        }
        // Join the existing group by external commit.
        let vgi = match MlsMessageIn::tls_deserialize_exact(&group_info)
            .ok()
            .and_then(|m| match m.extract() {
                MlsMessageBodyIn::GroupInfo(v) => Some(v),
                _ => None,
            })
        {
            Some(v) => v,
            None => {
                log::warn!("[mls] {} malformed GroupInfo from server", self.channel_id);
                self.retry_join_later();
                return;
            }
        };
        let built = MlsGroup::external_commit_builder()
            .with_config(join_config())
            .build_group(&self.provider, vgi, self.credential.clone())
            .map_err(|e| format!("{e:?}"))
            .and_then(|b| b.load_psks(self.provider.storage()).map_err(|e| format!("{e:?}")))
            .and_then(|b| {
                b.build(self.provider.rand(), self.provider.crypto(), &self.signer, |_| true)
                    .map_err(|e| format!("{e:?}"))
            })
            .and_then(|b| b.finalize(&self.provider).map_err(|e| format!("{e:?}")));
        let (group, bundle) = match built {
            Ok(x) => x,
            Err(e) => {
                log::warn!("[mls] {} external commit failed: {e}", self.channel_id);
                self.retry_join_later();
                return;
            }
        };
        let commit = match bundle.commit().to_bytes() {
            Ok(b) => b,
            Err(e) => {
                log::error!("[mls] serialize commit: {e:?}");
                return;
            }
        };
        let gi = bundle
            .group_info()
            .and_then(|g| MlsMessageOut::from(g.clone()).to_bytes().ok())
            .unwrap_or_default();
        self.group = Some(group);
        self.phase = Phase::Joining;
        self.pending = Pending::Join;
        self.pending_epoch = epoch + 1;
        self.sent_at = Instant::now();
        self.join_attempts += 1;
        self.send(
            packet::Type::MlsCommitReq,
            packet::Payload::MlsCommitReq(MlsCommitReq {
                channel_id: self.channel_id.clone(),
                epoch: epoch + 1,
                commit,
                group_info: gi,
            }),
        )
        .await;
    }

    fn retry_join_later(&mut self) {
        self.group = None;
        self.phase = Phase::FetchingInfo;
        self.pending = Pending::None;
        // The tick re-requests after a short backoff.
        self.sent_at = Instant::now() - REPLY_TIMEOUT + Duration::from_millis(300 * (self.join_attempts as u64 + 1));
        self.join_attempts += 1;
    }

    async fn on_commit_res(&mut self, success: bool, message: String, epoch: u64) {
        match self.pending {
            Pending::Create => {
                self.pending = Pending::None;
                self.pending_self_update = false;
                if success {
                    log::info!("[mls] {} created group (epoch 0)", self.channel_id);
                    self.phase = Phase::Operational;
                    self.join_attempts = 0;
                    self.last_self_update = Instant::now();
                    self.after_merge(Sealing::AtOnce).await;
                } else {
                    // Someone created it first — join theirs.
                    log::info!("[mls] {} create refused ({message}); joining instead", self.channel_id);
                    self.group = None;
                    self.request_group_info().await;
                }
            }
            Pending::Join => {
                self.pending = Pending::None;
                self.pending_self_update = false;
                if success {
                    let merged = self
                        .group
                        .as_mut()
                        .map(|g| g.merge_pending_commit(&self.provider).map_err(|e| format!("{e:?}")))
                        .unwrap_or(Err("no group".into()));
                    match merged {
                        Ok(()) => {
                            log::info!("[mls] {} joined at epoch {epoch}", self.channel_id);
                            self.phase = Phase::Operational;
                            self.join_attempts = 0;
                            self.last_self_update = Instant::now();
                            self.after_merge(Sealing::AtOnce).await;
                        }
                        Err(e) => {
                            log::warn!("[mls] {} merge after join failed: {e}", self.channel_id);
                            self.resync().await;
                        }
                    }
                } else {
                    log::info!("[mls] {} join refused ({message}, server epoch {epoch}); retrying", self.channel_id);
                    if self.join_attempts >= MAX_JOIN_ATTEMPTS {
                        log::error!("[mls] {} giving up joining the group", self.channel_id);
                        self.emit("failed");
                        return;
                    }
                    self.group = None;
                    self.request_group_info().await;
                }
            }
            Pending::Own => {
                let was_self_update = std::mem::take(&mut self.pending_self_update);
                self.pending = Pending::None;
                let Some(group) = self.group.as_mut() else { return };
                if success {
                    let before = membership(group);
                    if let Err(e) = group.merge_pending_commit(&self.provider) {
                        log::warn!("[mls] {} merge own commit failed: {e:?}", self.channel_id);
                        self.resync().await;
                        return;
                    }
                    // A self-update removes nobody: keep sealing with the
                    // epoch before it while the others merge. A removal
                    // switches at once.
                    let sealing = sealing_after(&before, group);
                    if was_self_update {
                        self.last_self_update = Instant::now();
                    }
                    self.after_merge(sealing).await;
                } else {
                    // Lost the race for this epoch: drop ours; the winner's
                    // broadcast follows (or already did — see on_commit_broadcast).
                    let _ = group.clear_pending_commit(self.provider.storage());
                    log::info!("[mls] {} own commit refused ({message}, server epoch {epoch})", self.channel_id);
                    if group.epoch().as_u64() + 1 < epoch {
                        // We're more than one epoch behind: rejoin.
                        self.resync().await;
                    }
                }
            }
            Pending::None => {}
        }
    }

    async fn on_commit_broadcast(&mut self, epoch: u64, sender: String, commit: Vec<u8>) {
        if self.phase != Phase::Operational {
            // Joining/creating: our own commit will be refused and we
            // re-fetch; nothing to apply yet.
            return;
        }
        let Some(group) = self.group.as_mut() else { return };
        if self.pending == Pending::Own {
            // Someone else's commit won this epoch; ours is dead.
            let _ = group.clear_pending_commit(self.provider.storage());
            self.pending = Pending::None;
            self.pending_self_update = false;
        }
        let our_epoch = group.epoch().as_u64();
        if epoch <= our_epoch {
            return; // stale / duplicate
        }
        if epoch != our_epoch + 1 {
            log::warn!("[mls] {} missed an epoch (have {our_epoch}, got {epoch}) — resync", self.channel_id);
            self.resync().await;
            return;
        }
        let processed = MlsMessageIn::tls_deserialize_exact(&commit)
            .map_err(|e| format!("{e:?}"))
            .and_then(|m| m.try_into_protocol_message().map_err(|e| format!("{e:?}")))
            .and_then(|pm| group.process_message(&self.provider, pm).map_err(|e| format!("{e:?}")));
        match processed {
            Ok(p) => match p.into_content() {
                ProcessedMessageContent::StagedCommitMessage(staged) => {
                    let before = membership(group);
                    if let Err(e) = group.merge_staged_commit(&self.provider, *staged) {
                        log::warn!("[mls] {} merge commit from {sender} failed: {e:?}", self.channel_id);
                        self.resync().await;
                        return;
                    }
                    if !group.is_active() {
                        log::info!("[mls] {} we were removed from the group — rejoining", self.channel_id);
                        self.resync().await;
                        return;
                    }
                    // Someone's self-update or join: keep sealing with the
                    // epoch we had while the others merge; a removal: at once.
                    let sealing = sealing_after(&before, group);
                    self.after_merge(sealing).await;
                }
                _ => log::debug!("[mls] {} ignoring non-commit message from {sender}", self.channel_id),
            },
            Err(e) => {
                log::warn!("[mls] {} can't process commit from {sender}: {e} — resync", self.channel_id);
                self.resync().await;
            }
        }
    }

    /// Discard the group and rejoin by external commit.
    async fn resync(&mut self) {
        self.group = None;
        self.unverified.clear();
        self.emit("resyncing");
        self.request_group_info().await;
    }

    // ── After every merge: verify leaves, export keys ───────────

    /// `sealing`: when the new epoch starts sealing what we send.
    async fn after_merge(&mut self, sealing: Sealing) {
        let Some(group) = self.group.as_ref() else { return };
        let members = leaves(group);
        // Verify identities against central (cached per session).
        let mut unverified: Vec<LeafNodeIndex> = Vec::new();
        let mut labels: Vec<String> = Vec::new();
        for leaf in &members {
            let ok = if leaf.uid == self.uid {
                leaf.key == self.own_sign_pub
            } else if leaf.uid <= 0 {
                false
            } else if self.verified.get(&leaf.uid) == Some(&leaf.key) {
                true
            } else {
                // A lookup the roster started may still be on its way: let
                // it land in the session cache rather than ask twice.
                if let Some(h) = self.prefetches.remove(&leaf.uid) {
                    let _ = h.await;
                }
                let ok = match e2ee::resolve_peer_current(&self.state, leaf.uid, "").await {
                    Ok(Some(b)) => b.sign_pub == leaf.key,
                    Ok(None) => false,
                    Err(e) => {
                        log::warn!("[mls] key lookup for uid {} failed: {e}", leaf.uid);
                        false
                    }
                };
                if ok {
                    self.verified.insert(leaf.uid, leaf.key.clone());
                }
                ok
            };
            if !ok {
                unverified.push(leaf.index);
                // The renderer shows these by name (uid → name there).
                labels.push(leaf.media_key());
            }
        }
        // Some names may have been dropped by a resync of the peer; also
        // count duplicates of the same identity as suspicious.
        let Some(group) = self.group.as_ref() else { return };
        self.unverified = labels.clone();
        if !unverified.is_empty() {
            log::warn!("[mls] {} unverified leaves: {:?} — quarantining epoch {}", self.channel_id, labels, group.epoch().as_u64());
            let q = self.ring.load().quarantine();
            self.ring.store(Arc::new(q));
            self.emit("quarantine");
            if self.is_elected(&members) {
                self.commit_remove(unverified).await;
            }
            return;
        }
        let exporter = match group.export_secret(self.provider.crypto(), EXPORT_LABEL, self.channel_id.as_bytes(), 32) {
            Ok(s) => s,
            Err(e) => {
                log::error!("[mls] {} export secret: {e:?}", self.channel_id);
                return;
            }
        };
        // Per-sender keys derive from media keys (uids), as the relay names senders.
        let names: Vec<String> = members.iter().map(|l| l.media_key()).collect();
        let epoch_u64 = group.epoch().as_u64();
        crate::media::frame_crypto::record_clip_epoch(epoch_u64, &exporter);
        let keys = EpochKeys::derive(epoch_u64, &exporter, &names);
        let next = next_ring(&self.ring.load(), keys, sealing, self.now());
        self.ring.store(Arc::new(next));
        log::info!(
            "[mls] {} epoch {} keys ready ({} members){}",
            self.channel_id,
            group.epoch().as_u64(),
            names.len(),
            if sealing == Sealing::AfterGrace { "; sealing with the previous epoch for the grace" } else { "" }
        );
        self.emit("ready");
        self.reconcile_roster().await;
    }

    /// The member who commits removals: the lowest verified uid that is
    /// both in the group and on the roster.
    fn is_elected(&self, members: &[Leaf]) -> bool {
        members
            .iter()
            .map(|l| l.uid)
            .filter(|u| *u == self.uid || (*u > 0 && self.verified.contains_key(u)))
            .filter(|u| self.roster.is_empty() || self.roster.contains(u))
            .min()
            .map(|u| u == self.uid)
            .unwrap_or(false)
    }

    async fn commit_remove(&mut self, leaves: Vec<LeafNodeIndex>) {
        if leaves.is_empty() || self.pending != Pending::None || self.phase != Phase::Operational {
            return;
        }
        let Some(group) = self.group.as_mut() else { return };
        let (commit, _welcome, gi) = match group.remove_members(&self.provider, &self.signer, &leaves) {
            Ok(x) => x,
            Err(e) => {
                log::warn!("[mls] {} remove_members: {e:?}", self.channel_id);
                return;
            }
        };
        let commit = match commit.to_bytes() {
            Ok(b) => b,
            Err(_) => return,
        };
        let gi = gi.and_then(|g| MlsMessageOut::from(g).to_bytes().ok()).unwrap_or_default();
        let new_epoch = group.epoch().as_u64() + 1;
        self.pending = Pending::Own;
        self.pending_self_update = false;
        self.pending_epoch = new_epoch;
        self.sent_at = Instant::now();
        log::info!("[mls] {} removing {} leaf/leaves → epoch {new_epoch}", self.channel_id, leaves.len());
        self.send(
            packet::Type::MlsCommitReq,
            packet::Payload::MlsCommitReq(MlsCommitReq {
                channel_id: self.channel_id.clone(),
                epoch: new_epoch,
                commit,
                group_info: gi,
            }),
        )
        .await;
    }

    /// Periodic leaf-key rotation (`self_update`) for intra-session forward
    /// secrecy on long static calls. Replaces our leaf HPKE keypair and path
    /// secrets and advances the epoch. In-flight packets open through the 2 s
    /// `PREVIOUS_EPOCH_GRACE` in every member's `KeyRing`; every member (we
    /// first, since we merge first) keeps sealing with the epoch before it for
    /// `SEALING_GRACE` after its merge (`Sealing::AfterGrace`).
    async fn commit_self_update(&mut self) {
        if self.pending != Pending::None || self.phase != Phase::Operational || !self.unverified.is_empty() {
            return;
        }
        let Some(group) = self.group.as_mut() else { return };
        let bundle = match group.self_update(&self.provider, &self.signer, LeafNodeParameters::default()) {
            Ok(b) => b,
            Err(e) => {
                log::warn!("[mls] {} self_update: {e:?}", self.channel_id);
                return;
            }
        };
        let Ok(commit) = bundle.commit().to_bytes() else {
            let _ = group.clear_pending_commit(self.provider.storage());
            return;
        };
        let gi = bundle
            .group_info()
            .and_then(|g| MlsMessageOut::from(g.clone()).to_bytes().ok())
            .unwrap_or_default();
        let new_epoch = group.epoch().as_u64() + 1;
        self.pending = Pending::Own;
        self.pending_self_update = true;
        self.pending_epoch = new_epoch;
        self.sent_at = Instant::now();
        log::info!("[mls] {} rotating leaf key (self_update) → epoch {new_epoch}", self.channel_id);
        self.send(
            packet::Type::MlsCommitReq,
            packet::Payload::MlsCommitReq(MlsCommitReq {
                channel_id: self.channel_id.clone(),
                epoch: new_epoch,
                commit,
                group_info: gi,
            }),
        )
        .await;
    }

    // ── Roster ──────────────────────────────────────────────────

    async fn on_presence(&mut self, roster: Vec<i64>) {
        self.roster = roster.into_iter().collect();
        self.prefetch_identities().await;
        if self.phase == Phase::Operational {
            self.reconcile_roster().await;
        }
    }

    /// Look up the roster's identities in the background as soon as the
    /// roster shows them. `after_merge` checks every leaf against central's
    /// key directory, one after another, before any media key is ready: a
    /// round trip to central per person not seen this session. Started here,
    /// a joiner's lookups overlap its GroupInfo and commit round trips, and
    /// the members already in the channel look a newcomer up when its JOIN
    /// shows on the roster, before its commit reaches them. Only warms the
    /// session cache; `after_merge` still decides.
    async fn prefetch_identities(&mut self) {
        self.prefetches.retain(|_, h| !h.is_finished());
        let wanted: Vec<i64> = self
            .roster
            .iter()
            .copied()
            .filter(|&u| {
                u > 0 && u != self.uid && !self.verified.contains_key(&u) && !self.prefetches.contains_key(&u)
            })
            .collect();
        for uid in wanted {
            if !e2ee::needs_lookup(&self.state, uid).await {
                continue;
            }
            let state = self.state.clone();
            let task = crate::rt::spawn(async move {
                if let Err(e) = e2ee::resolve_peer_current(&state, uid, "").await {
                    log::debug!("[mls] prefetch of uid {uid}'s keys failed: {e}");
                }
            });
            self.prefetches.insert(uid, task);
        }
    }

    /// Members of the group that the server no longer lists in the channel
    /// are ghosts (crashed / disconnected without a commit). After a grace
    /// period the elected member removes them.
    async fn reconcile_roster(&mut self) {
        if self.phase != Phase::Operational || self.roster.is_empty() {
            return;
        }
        let Some(group) = self.group.as_ref() else { return };
        let members = leaves(group);
        if !members.iter().any(|l| l.uid == self.uid) {
            self.resync().await;
            return;
        }
        let now = Instant::now();
        let mut due: Vec<LeafNodeIndex> = Vec::new();
        for leaf in &members {
            if self.roster.contains(&leaf.uid) {
                self.ghost_since.remove(&leaf.uid);
                continue;
            }
            let since = *self.ghost_since.entry(leaf.uid).or_insert(now);
            if now.duration_since(since) >= GHOST_GRACE {
                due.push(leaf.index);
            }
        }
        self.ghost_since.retain(|u, _| members.iter().any(|l| l.uid == *u));
        if !due.is_empty() && self.is_elected(&members) {
            self.commit_remove(due).await;
        }
    }

    async fn on_tick(&mut self) {
        match self.phase {
            Phase::FetchingInfo => {
                if self.sent_at.elapsed() >= REPLY_TIMEOUT {
                    if self.join_attempts >= MAX_JOIN_ATTEMPTS {
                        self.emit("failed");
                        return;
                    }
                    self.join_attempts += 1;
                    self.request_group_info().await;
                }
            }
            Phase::Creating | Phase::Joining => {
                if self.sent_at.elapsed() >= REPLY_TIMEOUT {
                    log::warn!("[mls] {} no reply to our commit — re-fetching", self.channel_id);
                    self.group = None;
                    self.request_group_info().await;
                }
            }
            Phase::Operational => {
                if self.pending == Pending::Own && self.sent_at.elapsed() >= REPLY_TIMEOUT {
                    if let Some(g) = self.group.as_mut() {
                        let _ = g.clear_pending_commit(self.provider.storage());
                    }
                    self.pending = Pending::None;
                    self.pending_self_update = false;
                }
                self.reconcile_roster().await;
                if self.pending == Pending::None
                    && self.unverified.is_empty()
                    && self.last_self_update.elapsed() >= self.self_update_every
                {
                    self.commit_self_update().await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    //! Two and three members through a simulated delivery service: create,
    //! external join, commit sequencing, removal, and that every member
    //! exports the same media secret per epoch. Exercises exactly the
    //! OpenMLS calls the driver makes, without the network.
    use super::*;

    struct Peer {
        provider: OpenMlsRustCrypto,
        signer: SignatureKeyPair,
        cred: CredentialWithKey,
        group: Option<MlsGroup>,
    }

    fn peer(name: &str) -> Peer {
        let id = IdentityKeys::generate(1).unwrap();
        let provider = OpenMlsRustCrypto::default();
        let pubk = id.sign_public().unwrap().to_vec();
        let signer = SignatureKeyPair::from_raw(SignatureScheme::ED25519, id.sign_priv.clone(), pubk);
        signer.store(provider.storage()).unwrap();
        let uid = match name {
            "alice" => 10,
            "bob" => 20,
            _ => 30,
        };
        let credential: Credential = BasicCredential::new(credential_identity(uid)).into();
        let cred = CredentialWithKey { credential, signature_key: signer.to_public_vec().into() };
        Peer { provider, signer, cred, group: None }
    }

    /// The delivery service: current epoch + GroupInfo bytes.
    struct Ds {
        epoch: u64,
        info: Vec<u8>,
    }

    fn export(p: &Peer) -> Vec<u8> {
        p.group.as_ref().unwrap().export_secret(p.provider.crypto(), EXPORT_LABEL, b"voice-lounge", 32).unwrap()
    }

    fn join(p: &mut Peer, ds: &mut Ds) -> Vec<u8> {
        let vgi = match MlsMessageIn::tls_deserialize_exact(&ds.info).unwrap().extract() {
            MlsMessageBodyIn::GroupInfo(v) => v,
            _ => panic!("not a GroupInfo"),
        };
        let (group, bundle) = MlsGroup::external_commit_builder()
            .with_config(join_config())
            .build_group(&p.provider, vgi, p.cred.clone())
            .unwrap()
            .load_psks(p.provider.storage())
            .unwrap()
            .build(p.provider.rand(), p.provider.crypto(), &p.signer, |_| true)
            .unwrap()
            .finalize(&p.provider)
            .unwrap();
        let commit = bundle.commit().to_bytes().unwrap();
        ds.epoch += 1;
        ds.info = MlsMessageOut::from(bundle.group_info().unwrap().clone()).to_bytes().unwrap();
        p.group = Some(group);
        p.group.as_mut().unwrap().merge_pending_commit(&p.provider).unwrap();
        commit
    }

    fn apply(p: &mut Peer, commit: &[u8]) {
        let g = p.group.as_mut().unwrap();
        let pm = MlsMessageIn::tls_deserialize_exact(commit).unwrap().try_into_protocol_message().unwrap();
        match g.process_message(&p.provider, pm).unwrap().into_content() {
            ProcessedMessageContent::StagedCommitMessage(sc) => g.merge_staged_commit(&p.provider, *sc).unwrap(),
            _ => panic!("expected a commit"),
        }
    }

    #[test]
    fn create_join_remove_agree_on_keys() {
        let mut alice = peer("alice");
        let g = MlsGroup::new(&alice.provider, &alice.signer, &create_config(), alice.cred.clone()).unwrap();
        let info = g.export_group_info(alice.provider.crypto(), &alice.signer, true).unwrap().to_bytes().unwrap();
        alice.group = Some(g);
        let mut ds = Ds { epoch: 0, info };

        // bob joins externally; alice applies the broadcast
        let mut bob = peer("bob");
        let c1 = join(&mut bob, &mut ds);
        apply(&mut alice, &c1);
        assert_eq!(ds.epoch, 1);
        assert_eq!(alice.group.as_ref().unwrap().epoch().as_u64(), 1);
        assert_eq!(export(&alice), export(&bob));

        // carol joins; both apply
        let mut carol = peer("carol");
        let c2 = join(&mut carol, &mut ds);
        apply(&mut alice, &c2);
        apply(&mut bob, &c2);
        assert_eq!(export(&alice), export(&carol));
        assert_eq!(export(&bob), export(&carol));
        let ids: Vec<i64> = alice
            .group
            .as_ref()
            .unwrap()
            .members()
            .filter_map(|m| identity_of(&m.credential))
            .collect();
        assert_eq!(ids.len(), 3);
        assert!(ids.contains(&30));
        // leaf signature keys are the identity keys
        for m in alice.group.as_ref().unwrap().members() {
            let expect = match identity_of(&m.credential).unwrap() {
                10 => alice.signer.to_public_vec(),
                20 => bob.signer.to_public_vec(),
                _ => carol.signer.to_public_vec(),
            };
            assert_eq!(m.signature_key, expect);
        }

        // alice removes bob (a ghost); carol applies; bob is out
        let bob_idx = alice
            .group
            .as_ref()
            .unwrap()
            .members()
            .find(|m| identity_of(&m.credential) == Some(20))
            .unwrap()
            .index;
        let (commit, _, gi) = alice
            .group
            .as_mut()
            .unwrap()
            .remove_members(&alice.provider, &alice.signer, &[bob_idx])
            .unwrap();
        assert!(gi.is_some(), "commit bundle carries a GroupInfo with the ratchet tree");
        ds.epoch += 1;
        ds.info = MlsMessageOut::from(gi.unwrap()).to_bytes().unwrap();
        alice.group.as_mut().unwrap().merge_pending_commit(&alice.provider).unwrap();
        let bytes = commit.to_bytes().unwrap();
        apply(&mut carol, &bytes);
        apply(&mut bob, &bytes);
        assert!(!bob.group.as_ref().unwrap().is_active());
        assert_eq!(export(&alice), export(&carol));
        assert_eq!(alice.group.as_ref().unwrap().members().count(), 2);

        // a rejoin after removal works against the new GroupInfo
        let mut bob2 = peer("bob");
        let c4 = join(&mut bob2, &mut ds);
        apply(&mut alice, &c4);
        apply(&mut carol, &c4);
        assert_eq!(export(&alice), export(&bob2));
        assert_eq!(alice.group.as_ref().unwrap().epoch().as_u64(), 4);
    }

    #[test]
    fn credentials_carry_the_uid() {
        let parse = |id: &[u8]| identity_of(&BasicCredential::new(id.to_vec()).into());
        assert_eq!(parse(&credential_identity(42)), Some(42));
        // A name, an older "<uid>:<name>" credential or a bad uid is
        // unreadable, so its leaf can't verify.
        assert_eq!(parse(b"alice"), None);
        assert_eq!(parse(b"42:alice"), None);
        assert_eq!(parse(b"0"), None);
        assert_eq!(parse(b"-3"), None);
        assert_eq!(parse(b""), None);
    }

    #[test]
    fn stale_group_info_is_rejected_by_the_group() {
        // A joiner working from an old GroupInfo produces a commit the
        // members can't apply — the DS's epoch rule is what stops it, but
        // even without it the merge fails rather than desyncing silently.
        let mut alice = peer("alice");
        let g = MlsGroup::new(&alice.provider, &alice.signer, &create_config(), alice.cred.clone()).unwrap();
        let old_info = g.export_group_info(alice.provider.crypto(), &alice.signer, true).unwrap().to_bytes().unwrap();
        alice.group = Some(g);
        let mut ds = Ds { epoch: 0, info: old_info.clone() };
        let mut bob = peer("bob");
        let c1 = join(&mut bob, &mut ds);
        apply(&mut alice, &c1);
        // carol uses the stale epoch-0 info
        let mut carol = peer("carol");
        let mut stale = Ds { epoch: 0, info: old_info };
        let c_stale = join(&mut carol, &mut stale);
        let g = alice.group.as_mut().unwrap();
        let pm = MlsMessageIn::tls_deserialize_exact(&c_stale).unwrap().try_into_protocol_message().unwrap();
        assert!(g.process_message(&alice.provider, pm).is_err());
    }

    #[test]
    fn self_update_rotates_epoch_keys_and_privacy_code_matches_across_members() {
        let mut alice = peer("alice");
        let g = MlsGroup::new(&alice.provider, &alice.signer, &create_config(), alice.cred.clone()).unwrap();
        let info = g.export_group_info(alice.provider.crypto(), &alice.signer, true).unwrap().to_bytes().unwrap();
        alice.group = Some(g);
        let mut ds = Ds { epoch: 0, info };

        let mut bob = peer("bob");
        let c1 = join(&mut bob, &mut ds);
        apply(&mut alice, &c1);

        let code_of = |p: &Peer, ch: &str| {
            voice_privacy_code(ch, p.group.as_ref().unwrap().epoch_authenticator().as_slice())
        };
        let code_e1 = code_of(&alice, "voice-lounge");
        assert_eq!(code_e1.len(), 23, "4 groups of 5 digits: {code_e1}");
        assert_eq!(code_e1, code_of(&bob, "voice-lounge"), "identical across members");
        assert_ne!(code_e1, code_of(&alice, "other-channel"), "channel-bound");
        let secret_e1 = export(&alice);

        // Split group (simulated MITM creating an independent MLS group) must
        // never match the real group's privacy code.
        let mut mallory = peer("carol");
        mallory.group = Some(
            MlsGroup::new(&mallory.provider, &mallory.signer, &create_config(), mallory.cred.clone()).unwrap(),
        );
        assert_ne!(code_e1, code_of(&mallory, "voice-lounge"));

        // Alice performs a periodic self_update: epoch advances 1 → 2, media
        // exporter secret and privacy code both rotate, Bob merges cleanly,
        // and Carol can still join externally against the updated GroupInfo.
        let bundle = alice
            .group
            .as_mut()
            .unwrap()
            .self_update(&alice.provider, &alice.signer, LeafNodeParameters::default())
            .unwrap();
        let c2 = bundle.commit().to_bytes().unwrap();
        let gi2 = MlsMessageOut::from(bundle.group_info().expect("ratchet-tree GroupInfo").clone())
            .to_bytes()
            .unwrap();
        ds.epoch += 1;
        ds.info = gi2;
        alice.group.as_mut().unwrap().merge_pending_commit(&alice.provider).unwrap();
        apply(&mut bob, &c2);

        assert_eq!(alice.group.as_ref().unwrap().epoch().as_u64(), 2);
        assert_eq!(export(&alice), export(&bob));
        assert_ne!(export(&alice), secret_e1, "self_update rotates media keys (forward secrecy)");
        let code_e2 = code_of(&alice, "voice-lounge");
        assert_eq!(code_e2, code_of(&bob, "voice-lounge"));
        assert_ne!(code_e2, code_e1, "privacy code rotates with epoch");

        let mut carol = peer("carol");
        let c3 = join(&mut carol, &mut ds);
        apply(&mut alice, &c3);
        apply(&mut bob, &c3);
        assert_eq!(export(&alice), export(&carol));
        assert_eq!(code_of(&alice, "voice-lounge"), code_of(&carol, "voice-lounge"));
    }
}

/// Media across an epoch change, through the driver (audit 2, C-40).
#[cfg(test)]
#[path = "group_epoch_tests.rs"]
mod epoch_media_tests;
