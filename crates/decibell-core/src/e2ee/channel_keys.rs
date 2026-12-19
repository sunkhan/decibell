//! Epoch keys for encrypted text channels (spec 2026-09-04).
//!
//! Per `(server, channel)` the client holds every epoch key it is entitled
//! to. Keys never travel in the clear: a member who holds them seals each
//! one to each member's identity (the DM envelope around
//! `channel_envelope::key_blob_content`) and the community server escrows
//! those blobs per recipient. This module:
//!
//!   - `ensure`: fetch our blobs (paged), unseal them, drop the ones we
//!     can't use (the server then has a holder seal them again), create
//!     epoch 1 when the channel has none yet — or the next one when nobody
//!     holds the current one — and fill gaps the server reports for others;
//!   - `rotate`: mint the next epoch for the current viewers (after a
//!     removal, when the server names us as filler);
//!   - `seal` / `open` for message bodies;
//!   - the ordered workers, one per community, that open incoming channel
//!     packets (a missing epoch key means a fetch, whose reply arrives on
//!     the router loop — same reason the DM worker exists).
//!
//! Fills are paced to central's key-lookup bucket: sealing to N members
//! needs N identity bundles. A channel of any size is covered: a new epoch
//! goes out with one publish's worth of blobs, and the filler the server
//! names walks every page of viewers who lack it (review B12).
//!
//! Who goes first (audit 2, B-4): whoever posted in the channel lately or was
//! replied to (they are reading it now), then viewers known to have keys,
//! then the rest; viewers this session found without keys go last. A fill
//! publishes as soon as those first ones are sealed, and every couple of
//! seconds after, so a page of viewers without keys (each a lookup at 4 a
//! second) no longer holds their blobs back for most of a minute.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot, Mutex};

use prost::Message as _;

use super::channel_envelope;
use super::envelope;
use super::identity::{random_bytes, KEY_LEN};
use super::session::{self as e2ee, Status};
use crate::events;
use crate::net::connection::build_packet;
use crate::net::proto::*;
use crate::state::AppState;

/// What pre-E2EE clients see in `content` for a sealed channel message.
pub const PLACEHOLDER: &str = "🔒 This message is end-to-end encrypted. Update Decibell to read it.";
pub const UNREADABLE: &str = "🔒 Encrypted message";
/// The community answers every key request, but over a rate bucket it makes
/// a request wait (review B13), behind whatever else this session sent: the
/// wait covers that, like the renderer's history requests.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// The most blobs one publish carries (the community takes 500).
const MAX_PUBLISH_BLOBS: usize = 400;
/// Identity lookups a new epoch waits for before it goes out: within the
/// lookup burst, so even a cold cache publishes it at once. Viewers left out
/// get it from the filler's walk of the needs pages.
const CREATE_LOOKUPS: usize = 16;
/// A fill publishes after this many members, so they needn't wait for a
/// whole page of lookups (200 viewers, ~50 s).
const FILL_FLUSH_MEMBERS: usize = 32;
/// Needs pages a fill walks at most (200 viewers each).
const MAX_NEEDS_PAGES: usize = 1000;
/// A fill publishes what it has sealed at least this often (B-4): sealing to
/// viewers without keys costs a lookup each and seals nothing, which used to
/// hold the blobs of those sealed before for the rest of the page.
const FILL_FLUSH_AFTER: Duration = Duration::from_secs(2);
/// Members remembered per channel as having posted or been replied to lately.
const RECENT_MEMBERS: usize = 64;
/// How long such a member counts as recent.
const RECENT_FOR: Duration = Duration::from_secs(15 * 60);
/// Recent members a fill seals the current epoch to before it walks, when the
/// first needs page doesn't list them (they may be pages away).
const AHEAD_MAX: usize = 16;

/// Everything we know about one encrypted channel.
#[derive(Clone, Default)]
pub struct ChannelKeyring {
    pub encrypted: bool,
    pub current_epoch: u32,
    pub keys: HashMap<u32, [u8; KEY_LEN]>,
    /// Everyone who can view the channel: (name, uid).
    pub members: Vec<(String, i64)>,
    /// Viewers the server said lack blobs: (name, uid, epochs). The first
    /// page; `more_needs` says the filler has more to walk.
    pub needs: Vec<(String, i64, Vec<u32>)>,
    pub more_needs: bool,
    /// Nobody holds the current epoch any more: the next send mints one.
    pub orphaned: bool,
}

/// One channel's loads (review A4): one at a time, reused by whoever waited
/// for it, and remembered briefly so a page of messages under an epoch we
/// don't hold costs one round trip rather than one per message.
#[derive(Default)]
pub struct LoadSlot {
    lock: Mutex<()>,
    /// Loads that succeeded so far.
    done: AtomicU64,
    /// When the last load from the open path finished, successful or not.
    /// CHANNEL_KEYS_CHANGED clears it: a new epoch is worth a fresh look.
    tried: std::sync::Mutex<Option<Instant>>,
    /// A fill is walking this channel's needs; another one asked meanwhile
    /// (`fill_again`) makes it walk once more rather than run alongside.
    filling: AtomicBool,
    fill_again: AtomicBool,
    /// One publish in flight per channel: the reply slot is per channel, so
    /// two at once could swap replies (a creation taking a fill's success).
    publishing: Mutex<()>,
    /// Who posted here lately (a message received live: they are here now) or
    /// was replied to, most recent first: (uid, name, the epoch they posted
    /// under; None for someone replied to), when. Sealed to first (B-4).
    recent: std::sync::Mutex<Vec<(i64, String, Option<u32>, Instant)>>,
}

impl LoadSlot {
    /// `uid` posted (`epoch`: under which epoch) or was replied to just now.
    fn note_recent(&self, uid: i64, name: &str, epoch: Option<u32>) {
        if uid <= 0 {
            return;
        }
        let mut recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        let kept = recent.iter().position(|r| r.0 == uid).map(|i| recent.remove(i));
        // A reply names no epoch: what we knew of their own post stands.
        let epoch = epoch.or(kept.and_then(|r| r.2));
        recent.insert(0, (uid, name.to_string(), epoch, Instant::now()));
        recent.truncate(RECENT_MEMBERS);
    }

    /// The recent members but `me`, most recent first.
    fn recent(&self, me: i64) -> Vec<Recent> {
        let recent = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        recent
            .iter()
            .filter(|r| r.0 != me && r.3.elapsed() < RECENT_FOR)
            .map(|(uid, name, epoch, _)| Recent { uid: *uid, name: name.clone(), posted_under: *epoch })
            .collect()
    }
}

/// A member who posted in a channel lately or was replied to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Recent {
    uid: i64,
    name: String,
    /// The epoch their last post was sealed under (they hold it).
    posted_under: Option<u32>,
}

/// What this session knows of a viewer's encryption keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Known {
    /// Pinned, or their current bundle is cached.
    Keys,
    Unknown,
    /// Looked up this session: they have none (sealing to them seals nothing).
    NoKeys,
}

/// Where a viewer goes in the sealing order: recent members first (most
/// recent first), then by what is known of their keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Rank {
    Recent(usize),
    Known(Known),
}

impl Rank {
    /// Sealed to before the first publish of a fill.
    fn first(self) -> bool {
        matches!(self, Rank::Recent(_) | Rank::Known(Known::Keys))
    }
}

fn rank(recent: &[Recent], known: Known, uid: i64) -> Rank {
    match recent.iter().position(|r| r.uid == uid) {
        Some(i) => Rank::Recent(i),
        None => Rank::Known(known),
    }
}

async fn known(state: &Arc<Mutex<AppState>>, uid: i64) -> Known {
    let s = state.lock().await;
    let e = &s.e2ee;
    let cached = e.current_ids.get(&uid).is_some_and(|kid| e.cache.contains_key(&(uid, *kid)));
    if cached || e.store.as_ref().is_some_and(|st| st.is_pinned(uid)) {
        Known::Keys
    } else if e.fresh.contains(&uid) {
        Known::NoKeys
    } else {
        Known::Unknown
    }
}

async fn recent_of(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Vec<Recent> {
    let mut s = state.lock().await;
    let me = s.uid;
    load_slot(&mut s, server_id, channel_id).recent(me)
}

/// Within this long of the last load, a message under an epoch we don't hold
/// opens as `no_key` without another one.
const RECENT_LOAD: Duration = Duration::from_secs(10);

fn needs_of(res: &ChannelKeysRes) -> Vec<(String, i64, Vec<u32>)> {
    res.needs.iter().map(|n| (n.username.clone(), n.uid, n.epochs.clone())).collect()
}

/// The server's viewer list with its parallel uids.
/// The viewers keys are sealed to: accounts only. A community placeholder
/// (a legacy name, negative uid) has no identity of its own, and its name
/// may belong to someone else at central by now; whoever claims it shows
/// up in `needs` under their uid.
fn members_of(res: &ChannelKeysRes) -> Vec<(String, i64)> {
    res.members
        .iter()
        .enumerate()
        .map(|(i, name)| (name.clone(), res.member_uids.get(i).copied().unwrap_or(0)))
        .filter(|(_, uid)| *uid > 0)
        .collect()
}

pub type KeyId = (String, String);
/// A pending CHANNEL_KEYS_REQ: server, channel and the page's cursors
/// (`after_epoch`, `needs_after_uid`), which the reply echoes.
pub type FetchId = (String, String, u32, i64);

/// Blob page walks stop here (64 × 256 blobs).
const MAX_PAGES: usize = 64;

/// Spaces out the key requests of one long operation (a load's pages, a
/// fill's publishes). The community takes CHANNEL_KEYS_* (and MLS) requests
/// at 20 burst / 5 per s per session and makes the rest wait, holding up
/// everything else this session sends meanwhile: staying under the rate
/// keeps a big fill from delaying the user's own messages.
struct Pacer(usize);

impl Pacer {
    const BURST: usize = 8;
    const GAP: Duration = Duration::from_millis(250);

    async fn tick(&mut self) {
        if self.0 >= Self::BURST {
            tokio::time::sleep(Self::GAP).await;
        }
        self.0 += 1;
    }
}

/// Identity lookups made while sealing epoch keys, for every channel and
/// community at once: they all go to central, whose key bucket is 20 burst /
/// 5 per s per connection (over it a lookup waits there). Kept a little
/// under that, so sealing to a big channel never queues ahead of the lookups
/// someone is waiting on (a DM, an MLS member check). Tokens may go below
/// zero: callers reserve their turn and sleep until it.
struct LookupRate {
    tokens: f64,
    last: Option<tokio::time::Instant>,
}

impl LookupRate {
    const BURST: f64 = 16.0;
    const PER_SEC: f64 = 4.0;

    const fn new() -> Self {
        LookupRate { tokens: Self::BURST, last: None }
    }

    /// Take a lookup at `now`: how long to wait before making it.
    fn reserve(&mut self, now: tokio::time::Instant) -> Duration {
        if let Some(last) = self.last {
            let refill = now.saturating_duration_since(last).as_secs_f64() * Self::PER_SEC;
            self.tokens = (self.tokens + refill).min(Self::BURST);
        }
        self.last = Some(now);
        self.tokens -= 1.0;
        if self.tokens >= 0.0 {
            Duration::ZERO
        } else {
            Duration::from_secs_f64(-self.tokens / Self::PER_SEC)
        }
    }
}

static LOOKUPS: std::sync::Mutex<LookupRate> = std::sync::Mutex::new(LookupRate::new());

/// Wait for a turn to ask central for an identity bundle.
async fn lookup_turn() {
    let wait = LOOKUPS.lock().unwrap_or_else(|e| e.into_inner()).reserve(tokio::time::Instant::now());
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
}

/// The server takes at most this many epochs per CHANNEL_KEYS_REJECT.
const MAX_REJECT: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecryptError {
    Locked,
    NoKey,
    Bad,
}

impl DecryptError {
    pub fn as_str(self) -> &'static str {
        match self {
            DecryptError::Locked => "locked",
            DecryptError::NoKey => "no_key",
            DecryptError::Bad => "bad",
        }
    }
}

fn key_id(server_id: &str, channel_id: &str) -> KeyId {
    (server_id.to_string(), channel_id.to_string())
}

async fn send_community(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    ty: packet::Type,
    payload: packet::Payload,
) -> Result<(), String> {
    let (tx, data) = {
        let s = state.lock().await;
        let client = s.communities.get(server_id).ok_or("Not connected to that community")?;
        let tx = client.connection_write_tx().ok_or("Community connection lost")?;
        (tx, build_packet(ty, payload, None))
    };
    match tokio::time::timeout(FETCH_TIMEOUT, tx.send(data)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("Connection closed".into()),
        Err(_) => Err("Send timed out".into()),
    }
}

// ── Server round-trips ──────────────────────────────────────────────

/// One page of CHANNEL_KEYS_RES: the first (both cursors 0: viewers, needs
/// and our first blobs), our blobs past `after_epoch`, or the needs of
/// viewers past `needs_after_uid`.
async fn fetch(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    channel_id: &str,
    after_epoch: u32,
    needs_after_uid: i64,
) -> Result<ChannelKeysRes, String> {
    let id: FetchId = (server_id.to_string(), channel_id.to_string(), after_epoch, needs_after_uid);
    let rx = {
        let mut s = state.lock().await;
        let (tx, rx) = oneshot::channel();
        s.pending_channel_keys.entry(id.clone()).or_default().push(tx);
        rx
    };
    send_community(
        state,
        server_id,
        packet::Type::ChannelKeysReq,
        packet::Payload::ChannelKeysReq(ChannelKeysReq {
            channel_id: channel_id.to_string(),
            after_epoch,
            needs_after_uid,
        }),
    )
    .await?;
    match tokio::time::timeout(FETCH_TIMEOUT, rx).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(_)) => Err("Connection closed before the key reply".into()),
        Err(_) => {
            state.lock().await.pending_channel_keys.remove(&id);
            Err("Channel key lookup timed out".into())
        }
    }
}

/// `key_check`: the new key's check when `epoch` is a creation, else empty.
async fn publish(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    channel_id: &str,
    epoch: u32,
    blobs: Vec<ChannelKeyBlob>,
    key_check: Vec<u8>,
) -> Result<ChannelKeysPublishRes, String> {
    let slot = load_slot(&mut *state.lock().await, server_id, channel_id);
    let _one_at_a_time = slot.publishing.lock().await;
    let rx = {
        let mut s = state.lock().await;
        let (tx, rx) = oneshot::channel();
        s.pending_channel_keys_publish.insert(key_id(server_id, channel_id), tx);
        rx
    };
    send_community(
        state,
        server_id,
        packet::Type::ChannelKeysPublishReq,
        packet::Payload::ChannelKeysPublishReq(ChannelKeysPublishReq {
            channel_id: channel_id.to_string(),
            epoch,
            blobs,
            key_check,
        }),
    )
    .await?;
    match tokio::time::timeout(FETCH_TIMEOUT, rx).await {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(_)) => Err("Connection closed before the publish reply".into()),
        Err(_) => {
            state.lock().await.pending_channel_keys_publish.remove(&key_id(server_id, channel_id));
            Err("Publishing channel keys timed out".into())
        }
    }
}

// ── Blob seal / unseal (identity envelopes) ─────────────────────────

/// Why one of our blobs didn't open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlobFault {
    /// Nothing known to be wrong with it (locked, the sender's key couldn't
    /// be fetched, another device of ours is a key generation ahead): try
    /// again on the next fetch.
    Retry,
    /// Sealed to a generation of our key older than our current one (we
    /// reset): useless to us and nobody's fault. Dropped, to be sealed again.
    Stale,
    /// Doesn't authenticate, binds another channel or epoch, or its key
    /// fails the epoch's key check. Dropped, and its sender refused.
    Bad,
}

/// Open one escrowed blob addressed to us. A v1 blob binds the names it
/// was sealed under, which the server returns with it.
async fn unseal_blob(state: &Arc<Mutex<AppState>>, channel_id: &str, b: &ChannelKeyBlob) -> Result<[u8; KEY_LEN], BlobFault> {
    let (my_uid, my_name, my_kid) = {
        let s = state.lock().await;
        let kid = s.e2ee.store.as_ref().and_then(|st| st.current()).map(|k| k.key_id).unwrap_or(0);
        (s.uid, s.username.clone().ok_or(BlobFault::Retry)?, kid)
    };
    let parties = envelope::Parties {
        sender_uid: b.sender_uid,
        recipient_uid: my_uid,
        sender_name: &b.sender,
        recipient_name: if b.recipient.is_empty() { &my_name } else { &b.recipient },
    };
    let content = match e2ee::open_inbound_raw(state, &parties, &b.blob).await {
        Ok(c) => c,
        Err(e2ee::DecryptError::Bad) => return Err(BlobFault::Bad),
        Err(e2ee::DecryptError::NoKey) => {
            // The generation of ours it names: the recipient's slot, or the
            // sender's in one we sealed to ourselves.
            let ours = envelope::parse_header(&b.blob)
                .ok()
                .map(|h| if b.sender_uid == my_uid { h.sender_key_id } else { h.recipient_key_id });
            return Err(match ours {
                Some(kid) if kid < my_kid => BlobFault::Stale,
                _ => BlobFault::Retry,
            });
        }
        Err(_) => return Err(BlobFault::Retry),
    };
    let (epoch, key) = channel_envelope::parse_key_blob_content(&content, channel_id).ok_or(BlobFault::Bad)?;
    if epoch != b.epoch {
        return Err(BlobFault::Bad);
    }
    if !b.key_check.is_empty() && b.key_check[..] != channel_envelope::key_check(channel_id, epoch, &key)[..] {
        return Err(BlobFault::Bad);
    }
    Ok(key)
}

/// Tell the server our blobs for `epochs` can't be used: it drops them and
/// asks a holder to seal again (`bad`: never their senders).
async fn reject(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str, epochs: &[u32], bad: bool) {
    for chunk in epochs.chunks(MAX_REJECT) {
        let sent = send_community(
            state,
            server_id,
            packet::Type::ChannelKeysReject,
            packet::Payload::ChannelKeysReject(ChannelKeysReject {
                channel_id: channel_id.to_string(),
                epochs: chunk.to_vec(),
                bad,
            }),
        )
        .await;
        let what = if bad { "bad" } else { "stale" };
        match sent {
            Ok(()) => log::info!("[chkeys] #{channel_id}: dropped {} {what} blob(s)", chunk.len()),
            Err(e) => log::warn!("[chkeys] #{channel_id}: dropping {what} blobs failed: {e}"),
        }
    }
}

/// Seal `keys` (epoch → key) to a viewer; None when they have no identity.
async fn seal_blobs_for(
    state: &Arc<Mutex<AppState>>,
    channel_id: &str,
    (recipient, recipient_uid): (&str, i64),
    keys: &[(u32, [u8; KEY_LEN])],
) -> Result<Option<Vec<ChannelKeyBlob>>, String> {
    if recipient_uid <= 0 {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(keys.len());
    for (epoch, key) in keys {
        let content = channel_envelope::key_blob_content(channel_id, *epoch, key);
        let Some(wire) = e2ee::seal_outbound_raw(state, recipient_uid, recipient, &content).await? else {
            return Ok(None);
        };
        out.push(ChannelKeyBlob {
            epoch: *epoch,
            sender: String::new(),
            recipient: recipient.to_string(),
            blob: wire,
            sender_uid: 0,
            recipient_uid,
            key_check: Vec::new(),
        });
    }
    Ok(Some(out))
}

// ── Public API ──────────────────────────────────────────────────────

/// Load (and if needed bootstrap) the keyring for a channel. Returns the
/// keyring even for a plaintext channel (`encrypted: false`).
pub async fn ensure(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Result<ChannelKeyring, String> {
    {
        let s = state.lock().await;
        if s.e2ee.status != Status::Ready {
            return Err("Unlock encryption (Settings → Privacy) to use encrypted channels.".into());
        }
        if let Some(r) = s.channel_keys.get(&key_id(server_id, channel_id)) {
            if !r.encrypted || (r.current_epoch > 0 && r.keys.contains_key(&r.current_epoch)) {
                return Ok(r.clone());
            }
        }
    }
    refresh(state, server_id, channel_id).await
}

/// Every page of our blobs plus the first of viewers and needs: opens the
/// blobs we lack keys for and drops the ones we can't use. Also returns
/// whether nobody holds the current epoch any more.
async fn load(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Result<ChannelKeyring, String> {
    let first = fetch(state, server_id, channel_id, 0, 0).await?;
    let mut ring = {
        let s = state.lock().await;
        s.channel_keys.get(&key_id(server_id, channel_id)).cloned().unwrap_or_default()
    };
    ring.encrypted = first.encrypted;
    ring.current_epoch = first.current_epoch;
    ring.members = members_of(&first);
    ring.needs = needs_of(&first);
    ring.more_needs = first.more_needs;
    ring.orphaned = first.current_orphaned;
    let (mut stale, mut bad) = (Vec::new(), Vec::new());
    let mut page = first;
    let mut failed = None;
    let mut pace = Pacer(1);
    for n in 1.. {
        for b in &page.blobs {
            if ring.keys.contains_key(&b.epoch) {
                continue;
            }
            match unseal_blob(state, channel_id, b).await {
                Ok(key) => {
                    ring.keys.insert(b.epoch, key);
                }
                Err(fault) => {
                    log::warn!("[chkeys] #{channel_id}: blob for epoch {} from {} did not open ({fault:?})", b.epoch, b.sender);
                    match fault {
                        BlobFault::Stale => stale.push(b.epoch),
                        BlobFault::Bad => bad.push(b.epoch),
                        BlobFault::Retry => {}
                    }
                }
            }
        }
        let after = match page.blobs.last() {
            Some(b) if page.more_blobs && n < MAX_PAGES => b.epoch,
            _ => break,
        };
        pace.tick().await;
        match fetch(state, server_id, channel_id, after, 0).await {
            Ok(next) => page = next,
            Err(e) => {
                failed = Some(e);
                break;
            }
        }
    }
    state.lock().await.channel_keys.insert(key_id(server_id, channel_id), ring.clone());
    reject(state, server_id, channel_id, &stale, false).await;
    reject(state, server_id, channel_id, &bad, true).await;
    match failed {
        Some(e) => Err(e),
        None => Ok(ring),
    }
}

fn load_slot(s: &mut AppState, server_id: &str, channel_id: &str) -> Arc<LoadSlot> {
    s.channel_key_loads.entry(key_id(server_id, channel_id)).or_default().clone()
}

/// `load`, one at a time per channel: a caller that waited out someone
/// else's load takes its result instead of fetching again.
async fn load_shared(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Result<ChannelKeyring, String> {
    let slot = load_slot(&mut *state.lock().await, server_id, channel_id);
    let seen = slot.done.load(Ordering::Acquire);
    let _running = slot.lock.lock().await;
    if slot.done.load(Ordering::Acquire) != seen {
        if let Some(ring) = state.lock().await.channel_keys.get(&key_id(server_id, channel_id)) {
            return Ok(ring.clone());
        }
    }
    let ring = load(state, server_id, channel_id).await?;
    slot.done.fetch_add(1, Ordering::Release);
    Ok(ring)
}

/// When we hold the current key and the server lists viewers without
/// blobs, seal for them in the background. One fill per channel at a time:
/// one asked for while another runs (a member joined, a blob was dropped)
/// makes it walk once more when done, from a fresh look, rather than run
/// alongside it and double the lookups.
fn spawn_fill(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str, ring: &ChannelKeyring) {
    if !ring.encrypted || ring.needs.is_empty() || !ring.keys.contains_key(&ring.current_epoch) {
        return;
    }
    let st = state.clone();
    let (sid, cid) = (server_id.to_string(), channel_id.to_string());
    crate::rt::spawn(async move {
        let slot = load_slot(&mut *st.lock().await, &sid, &cid);
        if slot.filling.swap(true, Ordering::AcqRel) {
            slot.fill_again.store(true, Ordering::Release);
            return;
        }
        let mut again = false;
        loop {
            slot.fill_again.store(false, Ordering::Release);
            let walk = if again { load_shared(&st, &sid, &cid).await.map(|_| ()) } else { Ok(()) };
            if let Err(e) = match walk {
                Ok(()) => fill_gaps(&st, &sid, &cid).await,
                Err(e) => Err(e),
            } {
                log::warn!("[chkeys] #{cid}: fill failed: {e}");
            }
            again = true;
            if slot.fill_again.load(Ordering::Acquire) {
                continue;
            }
            slot.filling.store(false, Ordering::Release);
            // Asked for between that check and now (it still saw `filling`):
            // ours to walk, unless another fill took it up already.
            if !slot.fill_again.load(Ordering::Acquire) || slot.filling.swap(true, Ordering::AcqRel) {
                break;
            }
        }
    });
}

/// The open path's load (review A4): never mints an epoch, and runs at most
/// once per channel within `RECENT_LOAD`, so a history page under an epoch
/// we don't hold, or a server naming epochs that don't exist, costs one
/// round trip and holds up only that community's worker.
async fn load_for_open(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) {
    let slot = load_slot(&mut *state.lock().await, server_id, channel_id);
    if slot.tried.lock().unwrap().is_some_and(|at| at.elapsed() < RECENT_LOAD) {
        return;
    }
    match load_shared(state, server_id, channel_id).await {
        Ok(ring) => spawn_fill(state, server_id, channel_id, &ring),
        Err(e) => log::debug!("[chkeys] #{channel_id}: load for a missing epoch failed: {e}"),
    }
    *slot.tried.lock().unwrap() = Some(Instant::now());
}

/// Always talk to the server: our blobs, the current epoch, who lacks keys.
pub async fn refresh(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Result<ChannelKeyring, String> {
    let ring = load_shared(state, server_id, channel_id).await?;
    if ring.encrypted && (ring.current_epoch == 0 || ring.orphaned) {
        // Nobody has minted a key for this channel yet, or nobody holds the
        // current one any more (so nobody can share it) — we mint the next,
        // for every viewer (ourselves included so our other devices can read).
        return create_epoch(state, server_id, channel_id, ring.current_epoch + 1, &ring.members).await;
    }
    spawn_fill(state, server_id, channel_id, &ring);
    Ok(ring)
}

/// Who a new epoch's own publish is sealed to: ourselves first (a holder can
/// fill the rest, and our other devices read with it), then the viewers who
/// posted here lately or were replied to (B-4: they are reading now), then
/// viewers known to have keys, then the rest — those whose keys this session
/// has (no lookup) always, the others while `lookups` last, never one this
/// session found without keys — at most `max` in all, one publish's worth.
/// Everyone else gets the key from the filler the server names once the
/// epoch exists, which walks every page of viewers who lack it (review B12:
/// the epoch used to be sealed to the whole first page of viewers in one
/// publish, which the server refuses past 500, and nobody past the page's
/// 1000 was ever sealed to). The viewer list comes in the order members
/// joined, so before B-4 a channel whose oldest members have no keys spent
/// every lookup on them and reached nobody who could read.
fn creation_recipients(
    me: (&str, i64),
    members: &[(String, i64)],
    cached: &HashSet<i64>,
    known: &HashMap<i64, Known>,
    recent: &[Recent],
    lookups: usize,
    max: usize,
) -> Vec<(String, i64)> {
    let mut others: Vec<(Rank, &(String, i64))> = members
        .iter()
        .filter(|(_, uid)| *uid > 0 && *uid != me.1)
        // A bundle this session holds is someone with keys, whatever else is known.
        .map(|m| {
            let k = known.get(&m.1).copied().unwrap_or(if cached.contains(&m.1) { Known::Keys } else { Known::Unknown });
            (rank(recent, k, m.1), m)
        })
        .filter(|(r, _)| *r != Rank::Known(Known::NoKeys))
        .collect();
    // Stable: within a rank, the server's order.
    others.sort_by_key(|(r, _)| *r);
    let mut out = vec![(me.0.to_string(), me.1)];
    let mut lookups_left = lookups;
    for (_, m) in others {
        if cached.contains(&m.1) {
            out.push(m.clone());
        } else if lookups_left > 0 {
            lookups_left -= 1;
            out.push(m.clone());
        }
    }
    out.truncate(max);
    out
}

/// Mint `epoch` and escrow it to `members` (see `creation_recipients`).
/// Loses the race gracefully: a stale-epoch reply re-fetches and returns
/// whatever the winner published.
async fn create_epoch(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    channel_id: &str,
    epoch: u32,
    members: &[(String, i64)],
) -> Result<ChannelKeyring, String> {
    let key: [u8; KEY_LEN] = random_bytes()?;
    let me = {
        let s = state.lock().await;
        (s.username.clone().unwrap_or_default(), s.uid)
    };
    let mut cached = HashSet::new();
    let mut knowledge = HashMap::new();
    for (_, uid) in members {
        if !e2ee::needs_lookup(state, *uid).await {
            cached.insert(*uid);
        }
        knowledge.insert(*uid, known(state, *uid).await);
    }
    let recent = recent_of(state, server_id, channel_id).await;
    let recipients = creation_recipients((&me.0, me.1), members, &cached, &knowledge, &recent, CREATE_LOOKUPS, MAX_PUBLISH_BLOBS);
    let mut blobs = Vec::new();
    let mut skipped = Vec::new();
    for (name, uid) in &recipients {
        if e2ee::needs_lookup(state, *uid).await {
            lookup_turn().await;
        }
        // One member's failure doesn't stop the epoch (after a removal that
        // would let the removed member read on): the filler seals to them.
        match seal_blobs_for(state, channel_id, (name, *uid), &[(epoch, key)]).await {
            Ok(Some(b)) => blobs.extend(b),
            Ok(None) => skipped.push(name.clone()),
            Err(e) => log::warn!("[chkeys] #{channel_id}: sealing epoch {epoch} for {name} failed: {e}"),
        }
    }
    if !skipped.is_empty() {
        log::info!("[chkeys] #{channel_id}: {} member(s) without encryption keys skipped: {:?}", skipped.len(), skipped);
    }
    if blobs.is_empty() {
        return Err("Nobody in this channel has encryption keys yet.".into());
    }
    let sealed = blobs.len();
    let check = channel_envelope::key_check(channel_id, epoch, &key).to_vec();
    match publish(state, server_id, channel_id, epoch, blobs, check).await {
        Ok(r) if r.success => {
            let mut s = state.lock().await;
            let ring = s.channel_keys.entry(key_id(server_id, channel_id)).or_default();
            ring.encrypted = true;
            ring.current_epoch = epoch;
            ring.keys.insert(epoch, key);
            let rest = members.iter().filter(|(_, uid)| *uid > 0 && *uid != me.1).count() + 1;
            log::info!(
                "[chkeys] #{channel_id}: created epoch {epoch} for {sealed} member(s); {} more get it from the filler",
                rest.saturating_sub(recipients.len())
            );
            Ok(ring.clone())
        }
        Ok(_) => {
            log::info!("[chkeys] #{channel_id}: lost the race for epoch {epoch}; re-fetching");
            refresh_no_create(state, server_id, channel_id).await
        }
        Err(e) => Err(e),
    }
}

/// `refresh` without the bootstrap branch (used after losing a race).
async fn refresh_no_create(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Result<ChannelKeyring, String> {
    load_shared(state, server_id, channel_id).await
}

/// Seal every epoch key we hold for each viewer the server says lacks it,
/// walking every needs page.
pub async fn fill_gaps(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Result<(), String> {
    let ring = {
        let s = state.lock().await;
        s.channel_keys.get(&key_id(server_id, channel_id)).cloned().unwrap_or_default()
    };
    let slot = load_slot(&mut *state.lock().await, server_id, channel_id);
    let mut io = NetFill { state, server_id, channel_id, pace: Pacer(0), slot };
    let recent = recent_of(state, server_id, channel_id).await;
    // The viewer list that came with these needs; none before a load listed any.
    let viewers = (!ring.members.is_empty()).then(|| ring.members.iter().map(|(_, uid)| *uid).collect());
    let first = FirstTo { recent, current: ring.current_epoch, viewers };
    let report = walk_fill(&mut io, channel_id, ring.keys, ring.needs, ring.more_needs, &first).await?;
    if report.sealed > 0 || report.unsealed > 0 || report.failed_publishes > 0 {
        log::info!(
            "[chkeys] #{channel_id}: filled {} member(s) ({} blob(s)) over {} page(s); {} couldn't be sealed to, {} publish(es) failed",
            report.sealed, report.blobs, report.pages, report.unsealed, report.failed_publishes
        );
    }
    let mut s = state.lock().await;
    if let Some(r) = s.channel_keys.get_mut(&key_id(server_id, channel_id)) {
        r.needs.clear();
    }
    Ok(())
}

/// One viewer who lacks epochs: (name, uid, epochs).
type Need = (String, i64, Vec<u32>);

/// What a fill asks of the network (a seam for the tests).
trait FillIo {
    /// The needs page after `after_uid`, and whether more follow.
    async fn needs_after(&mut self, after_uid: i64) -> Result<(Vec<Need>, bool), String>;
    /// `keys` sealed to one viewer; None when they have no identity.
    async fn seal(&mut self, user: &str, uid: i64, keys: &[(u32, [u8; KEY_LEN])]) -> Result<Option<Vec<ChannelKeyBlob>>, String>;
    async fn publish(&mut self, epoch: u32, blobs: Vec<ChannelKeyBlob>) -> Result<ChannelKeysPublishRes, String>;
    /// What this session knows of `uid`'s keys.
    async fn known(&mut self, uid: i64) -> Known;
    /// Another fill was asked for while this one walks (someone came online needing the key):
    /// this walk stops at its next viewer, publishes what it sealed, and the next walk starts
    /// over from the first page, where the one who asked is near the front (whoever this
    /// session already found without keys goes last there, and costs no lookup).
    fn superseded(&mut self) -> bool {
        false
    }
}

/// Who a fill seals to first (B-4): the channel's recent members, and the
/// epoch they all need.
struct FirstTo {
    recent: Vec<Recent>,
    current: u32,
    /// Who may view the channel now, as the community listed it with the
    /// needs the fill walks (`ChannelKeyring::members`); None when no list
    /// is known. A recent member is sealed to ahead only if listed here: a
    /// rotation is due exactly when someone was removed, and the removed
    /// member may well have posted lately (audit 2's check of B-4). Not
    /// listed (or no list), they get the key, if they may, from the walk,
    /// which only names viewers.
    viewers: Option<HashSet<i64>>,
}

impl FirstTo {
    /// May be sealed to ahead of the walk: listed as a viewer now.
    fn may_view(&self, uid: i64) -> bool {
        self.viewers.as_ref().is_some_and(|v| v.contains(&uid))
    }
}

struct NetFill<'a> {
    state: &'a Arc<Mutex<AppState>>,
    server_id: &'a str,
    channel_id: &'a str,
    pace: Pacer,
    slot: Arc<LoadSlot>,
}

impl FillIo for NetFill<'_> {
    async fn needs_after(&mut self, after_uid: i64) -> Result<(Vec<Need>, bool), String> {
        self.pace.tick().await;
        let page = fetch(self.state, self.server_id, self.channel_id, 0, after_uid).await?;
        Ok((needs_of(&page), page.more_needs))
    }

    async fn seal(&mut self, user: &str, uid: i64, keys: &[(u32, [u8; KEY_LEN])]) -> Result<Option<Vec<ChannelKeyBlob>>, String> {
        // They may have dropped a blob sealed to keys they've replaced
        // since: seal to the ones central has now.
        if e2ee::recheck_current(self.state, uid).await {
            lookup_turn().await;
        }
        seal_blobs_for(self.state, self.channel_id, (user, uid), keys).await
    }

    async fn publish(&mut self, epoch: u32, blobs: Vec<ChannelKeyBlob>) -> Result<ChannelKeysPublishRes, String> {
        self.pace.tick().await;
        publish(self.state, self.server_id, self.channel_id, epoch, blobs, Vec::new()).await
    }

    async fn known(&mut self, uid: i64) -> Known {
        known(self.state, uid).await
    }

    fn superseded(&mut self) -> bool {
        self.slot.fill_again.load(Ordering::Acquire)
    }
}

#[derive(Debug, Default, PartialEq)]
struct FillReport {
    /// Viewers sealed to, and the blobs of theirs that landed.
    sealed: usize,
    blobs: usize,
    /// Viewers with no keys, or whose sealing failed.
    unsealed: usize,
    failed_publishes: usize,
    pages: usize,
    /// It stopped for another walk (see [`FillIo::superseded`]).
    superseded: bool,
}

/// Publishes that fail in a row before a fill gives up (the community
/// connection is gone, most likely).
const MAX_FAILED_PUBLISHES_IN_A_ROW: usize = 3;

/// Seal what we hold of `keys` for every viewer who lacks it, walking the
/// needs pages from `first` (`more`: pages follow), publishing as it goes. A
/// failure costs only what it touched — a viewer who couldn't be sealed to, a
/// publish that didn't land — and the walk goes on: one failure used to end
/// it, so a big rotation never reached everyone. Err only when a page can't
/// be had (after one retry) or publishes keep failing; the rest wait for the
/// next fill.
///
/// The order (B-4, no change on the wire: the pages still come by uid): the
/// recent members the first page doesn't list get the current epoch before
/// the walk (a blob someone already holds is ignored by the community); on
/// each page the recent members, then viewers known to have keys, then the
/// rest, those known to have none last; a publish as soon as the first of
/// those are sealed, then at least every [`FILL_FLUSH_AFTER`].
async fn walk_fill(
    io: &mut impl FillIo,
    channel_id: &str,
    mut keys: HashMap<u32, [u8; KEY_LEN]>,
    first: Vec<Need>,
    more: bool,
    first_to: &FirstTo,
) -> Result<FillReport, String> {
    let mut report = FillReport::default();
    let mut pending: BTreeMap<u32, Vec<ChannelKeyBlob>> = BTreeMap::new();
    let mut since_flush = 0;
    let mut failed_in_a_row = 0;
    let mut after = 0i64;
    // (uid, epoch) sealed already: a member sealed ahead isn't sealed again on their page.
    let mut done: HashSet<(i64, u32)> = HashSet::new();
    let ahead: Vec<&Recent> = first_to
        .recent
        .iter()
        .filter(|r| r.posted_under != Some(first_to.current) && !first.iter().any(|n| n.1 == r.uid))
        .filter(|r| first_to.may_view(r.uid))
        .take(AHEAD_MAX)
        .collect();
    if let Some(key) = keys.get(&first_to.current).copied() {
        for r in ahead {
            match io.seal(&r.name, r.uid, &[(first_to.current, key)]).await {
                Ok(Some(blobs)) => {
                    report.sealed += 1;
                    done.insert((r.uid, first_to.current));
                    for b in blobs {
                        pending.entry(b.epoch).or_default().push(b);
                    }
                }
                Ok(None) => report.unsealed += 1,
                Err(e) => {
                    report.unsealed += 1;
                    log::warn!("[chkeys] #{channel_id}: sealing for {} failed: {e}", r.name);
                }
            }
        }
        publish_pending(io, channel_id, &mut pending, &mut keys, &mut report, &mut failed_in_a_row).await?;
    }
    let mut last_flush = tokio::time::Instant::now();
    let (mut needs, mut more) = (first, more);
    loop {
        report.pages += 1;
        let mut ranked: Vec<(Rank, &Need)> = Vec::with_capacity(needs.len());
        for need in &needs {
            let known = io.known(need.1).await;
            ranked.push((rank(&first_to.recent, known, need.1), need));
        }
        // Stable: within a rank, the page's order (by uid).
        ranked.sort_by_key(|(r, _)| *r);
        let firsts = ranked.iter().filter(|(r, _)| r.first()).count();
        for (i, (_, (user, uid, epochs))) in ranked.iter().enumerate() {
            if io.superseded() {
                publish_pending(io, channel_id, &mut pending, &mut keys, &mut report, &mut failed_in_a_row).await?;
                report.superseded = true;
                return Ok(report);
            }
            let have: Vec<(u32, [u8; KEY_LEN])> =
                epochs.iter().filter(|e| !done.contains(&(*uid, **e))).filter_map(|e| keys.get(e).map(|k| (*e, *k))).collect();
            if !have.is_empty() {
                match io.seal(user, *uid, &have).await {
                    Ok(Some(blobs)) => {
                        report.sealed += 1;
                        for b in blobs {
                            pending.entry(b.epoch).or_default().push(b);
                        }
                        since_flush += 1;
                    }
                    Ok(None) => {
                        report.unsealed += 1;
                        log::info!("[chkeys] #{channel_id}: {user} has no encryption keys; can't fill");
                    }
                    Err(e) => {
                        report.unsealed += 1;
                        log::warn!("[chkeys] #{channel_id}: sealing for {user} failed: {e}");
                    }
                }
            }
            let first_done = i + 1 == firsts;
            if !pending.is_empty()
                && (first_done
                    || since_flush >= FILL_FLUSH_MEMBERS
                    || pending.values().map(Vec::len).sum::<usize>() >= MAX_PUBLISH_BLOBS
                    || last_flush.elapsed() >= FILL_FLUSH_AFTER)
            {
                publish_pending(io, channel_id, &mut pending, &mut keys, &mut report, &mut failed_in_a_row).await?;
                since_flush = 0;
                last_flush = tokio::time::Instant::now();
            }
        }
        publish_pending(io, channel_id, &mut pending, &mut keys, &mut report, &mut failed_in_a_row).await?;
        since_flush = 0;
        last_flush = tokio::time::Instant::now();
        let next = match needs.last() {
            Some((_, uid, _)) if more && report.pages < MAX_NEEDS_PAGES => *uid,
            _ => break,
        };
        // A page that doesn't get past the last one would walk forever.
        if next <= after {
            break;
        }
        after = next;
        (needs, more) = match io.needs_after(after).await {
            Ok(page) => page,
            Err(e) => {
                log::debug!("[chkeys] #{channel_id}: needs page after {after} failed ({e}); once more");
                tokio::time::sleep(Duration::from_secs(1)).await;
                io.needs_after(after).await?
            }
        };
    }
    Ok(report)
}

/// Publish what a fill has sealed, per epoch, at most a publish's worth at a
/// time. A refusal for an epoch we no longer hold drops it from the walk.
/// Err once `MAX_FAILED_PUBLISHES_IN_A_ROW` publishes in a row didn't get
/// through.
async fn publish_pending(
    io: &mut impl FillIo,
    channel_id: &str,
    pending: &mut BTreeMap<u32, Vec<ChannelKeyBlob>>,
    keys: &mut HashMap<u32, [u8; KEY_LEN]>,
    report: &mut FillReport,
    failed_in_a_row: &mut usize,
) -> Result<(), String> {
    for (epoch, blobs) in std::mem::take(pending) {
        for chunk in blobs.chunks(MAX_PUBLISH_BLOBS) {
            match io.publish(epoch, chunk.to_vec()).await {
                Ok(r) if r.success => {
                    report.blobs += chunk.len();
                    *failed_in_a_row = 0;
                }
                Ok(r) => {
                    report.failed_publishes += 1;
                    *failed_in_a_row = 0;
                    log::warn!("[chkeys] #{channel_id}: fill for epoch {epoch} refused: {}", r.message);
                    if r.message == "not_a_holder" {
                        keys.remove(&epoch);
                        break;
                    }
                }
                Err(e) => {
                    report.failed_publishes += 1;
                    *failed_in_a_row += 1;
                    log::warn!("[chkeys] #{channel_id}: fill for epoch {epoch} failed: {e}");
                    if *failed_in_a_row >= MAX_FAILED_PUBLISHES_IN_A_ROW {
                        return Err(format!("{failed_in_a_row} publishes in a row failed, last: {e}"));
                    }
                }
            }
        }
    }
    Ok(())
}

/// After a removal: the next epoch for the current viewers (the creation
/// carries one publish's worth; the filler brings it to the rest).
pub async fn rotate(state: &Arc<Mutex<AppState>>, server_id: &str, channel_id: &str) -> Result<(), String> {
    let ring = refresh_no_create(state, server_id, channel_id).await?;
    if !ring.encrypted {
        return Ok(());
    }
    create_epoch(state, server_id, channel_id, ring.current_epoch + 1, &ring.members).await.map(|_| ())
}

/// Forget everything cached for a community (disconnect / logout).
pub fn forget_server(s: &mut AppState, server_id: &str) {
    s.channel_keys.retain(|(sid, _), _| sid != server_id);
    s.channel_key_loads.retain(|(sid, _), _| sid != server_id);
    s.thread_parents.retain(|(sid, _), _| sid != server_id);
    // Its worker finishes what's queued and ends.
    s.channel_crypto_tx.remove(server_id);
    s.pending_channel_keys.retain(|(sid, ..), _| sid != server_id);
    s.pending_channel_keys_publish.retain(|(sid, _), _| sid != server_id);
}

/// Resolves the channel whose epoch keyring governs `channel_id`: for a thread
/// inside an encrypted text channel, that's the parent text channel; otherwise
/// `channel_id` itself.
fn resolve_key_channel(s: &AppState, server_id: &str, channel_id: &str) -> String {
    s.thread_parents
        .get(&(server_id.to_string(), channel_id.to_string()))
        .cloned()
        .unwrap_or_else(|| channel_id.to_string())
}

/// Encrypted attachment metadata as the renderer hands it over / gets it
/// back — mirrors proto `EncryptedAttachmentMeta` with a base64 key.
#[derive(Clone, Debug, Default)]
pub struct AttachmentMeta {
    pub id: i64,
    pub key_b64: String,
    pub filename: String,
    pub mime: String,
    pub size_bytes: i64,
    pub width: u32,
    pub height: u32,
    pub duration_ms: u32,
    pub placeholder: String,
    pub chunk_bytes: u32,
    pub thumbnail_sizes_mask: u32,
}

impl AttachmentMeta {
    fn to_payload(&self) -> events::EncryptedAttachmentMetaPayload {
        events::EncryptedAttachmentMetaPayload {
            id: self.id,
            key_b64: self.key_b64.clone(),
            filename: self.filename.clone(),
            mime: self.mime.clone(),
            size_bytes: self.size_bytes,
            width: self.width,
            height: self.height,
            duration_ms: self.duration_ms,
            placeholder: self.placeholder.clone(),
            chunk_bytes: self.chunk_bytes,
            thumbnail_sizes_mask: self.thumbnail_sizes_mask,
        }
    }
}

/// Seal a message body under the channel's current epoch. Plain text
/// goes under content tag 0x01; text with encrypted attachments as a
/// prost `EncryptedMessageBody` under 0x03.
pub async fn seal_message(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    channel_id: &str,
    text: &str,
    attachments: &[AttachmentMeta],
) -> Result<Vec<u8>, String> {
    use base64::Engine as _;
    let key_channel = {
        let s = state.lock().await;
        resolve_key_channel(&s, server_id, channel_id)
    };
    let ring = ensure(state, server_id, &key_channel).await?;
    if !ring.encrypted {
        return Err("This channel isn't encrypted.".into());
    }
    let key = ring
        .keys
        .get(&ring.current_epoch)
        .ok_or("You don't have this channel's current key yet — another member has to share it. Try again in a moment.")?;
    let me = state.lock().await.uid;
    if attachments.is_empty() {
        return channel_envelope::seal(ring.current_epoch, key, &key_channel, me, text);
    }
    let mut body = EncryptedMessageBody { text: text.to_string(), attachments: Vec::new() };
    for a in attachments {
        let key_bytes = base64::engine::general_purpose::STANDARD
            .decode(&a.key_b64)
            .map_err(|e| format!("bad attachment key: {e}"))?;
        if key_bytes.len() != 32 {
            return Err("bad attachment key length".into());
        }
        body.attachments.push(EncryptedAttachmentMeta {
            id: a.id,
            key: key_bytes,
            filename: a.filename.clone(),
            mime: a.mime.clone(),
            size_bytes: a.size_bytes,
            width: a.width,
            height: a.height,
            duration_ms: a.duration_ms,
            placeholder: a.placeholder.clone(),
            chunk_bytes: a.chunk_bytes,
            thumbnail_sizes_mask: a.thumbnail_sizes_mask,
        });
    }
    channel_envelope::seal_tagged(
        ring.current_epoch,
        key,
        &key_channel,
        me,
        channel_envelope::CONTENT_BODY,
        &body.encode_to_vec(),
    )
}

/// Open a message body: `(text, encrypted attachment metadata)`.
pub async fn open_message(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    channel_id: &str,
    sender: &channel_envelope::Sender<'_>,
    wire: &[u8],
) -> Result<(String, Vec<AttachmentMeta>), DecryptError> {
    let epoch = channel_envelope::parse_epoch(wire).map_err(|_| DecryptError::Bad)?;
    let (ready, key_channel, key) = {
        let s = state.lock().await;
        let kc = resolve_key_channel(&s, server_id, channel_id);
        let k = s.channel_keys.get(&key_id(server_id, &kc)).and_then(|r| r.keys.get(&epoch).copied());
        (s.e2ee.status == Status::Ready, kc, k)
    };
    if !ready {
        return Err(DecryptError::Locked);
    }
    let key = match key {
        Some(k) => k,
        None => {
            load_for_open(state, server_id, &key_channel).await;
            let s = state.lock().await;
            s.channel_keys
                .get(&key_id(server_id, &key_channel))
                .and_then(|r| r.keys.get(&epoch).copied())
                .ok_or(DecryptError::NoKey)?
        }
    };
    use base64::Engine as _;
    let (tag, plain) = channel_envelope::open_tagged(&key, &key_channel, sender, wire).map_err(|_| DecryptError::Bad)?;
    match tag {
        channel_envelope::CONTENT_TEXT => Ok((String::from_utf8(plain).map_err(|_| DecryptError::Bad)?, Vec::new())),
        channel_envelope::CONTENT_BODY => {
            let body = EncryptedMessageBody::decode(plain.as_slice()).map_err(|_| DecryptError::Bad)?;
            let metas = body
                .attachments
                .into_iter()
                .map(|a| AttachmentMeta {
                    id: a.id,
                    key_b64: base64::engine::general_purpose::STANDARD.encode(&a.key),
                    filename: a.filename,
                    mime: a.mime,
                    size_bytes: a.size_bytes,
                    width: a.width,
                    height: a.height,
                    duration_ms: a.duration_ms,
                    placeholder: a.placeholder,
                    chunk_bytes: a.chunk_bytes,
                    thumbnail_sizes_mask: a.thumbnail_sizes_mask,
                })
                .collect();
            Ok((body.text, metas))
        }
        _ => Err(DecryptError::Bad),
    }
}

// ── Router hooks ────────────────────────────────────────────────────

pub async fn on_keys_res(state: &Arc<Mutex<AppState>>, server_id: &str, res: ChannelKeysRes) {
    let id: FetchId = (server_id.to_string(), res.channel_id.clone(), res.after_epoch, res.needs_after_uid);
    let waiters = state.lock().await.pending_channel_keys.remove(&id);
    if let Some(ws) = waiters {
        for w in ws {
            let _ = w.send(res.clone());
        }
    }
}

pub async fn on_publish_res(state: &Arc<Mutex<AppState>>, server_id: &str, res: ChannelKeysPublishRes) {
    if let Some(w) = state.lock().await.pending_channel_keys_publish.remove(&key_id(server_id, &res.channel_id)) {
        let _ = w.send(res);
    }
}

/// The server says a channel's keys changed or someone lacks them. Only the
/// named filler acts; everyone drops any stale `current` so the next send
/// re-fetches.
pub async fn on_keys_changed(state: &Arc<Mutex<AppState>>, server_id: &str, b: ChannelKeysChanged) {
    let me = {
        let mut s = state.lock().await;
        if let Some(r) = s.channel_keys.get_mut(&key_id(server_id, &b.channel_id)) {
            if r.current_epoch != b.current_epoch {
                r.current_epoch = b.current_epoch;
            }
        }
        // A new epoch (or a fill on its way): the next message under an
        // epoch we don't hold loads again, however recent the last load.
        if let Some(slot) = s.channel_key_loads.get(&key_id(server_id, &b.channel_id)) {
            *slot.tried.lock().unwrap() = None;
        }
        (s.uid, s.username.clone().unwrap_or_default())
    };
    let is_me = if b.filler_uid > 0 { b.filler_uid == me.0 } else { b.filler == me.1 };
    if !is_me {
        return;
    }
    let st = state.clone();
    let sid = server_id.to_string();
    crate::rt::spawn(async move {
        let r = if b.rotate {
            // The rotation keeps a removed member out of what's said next:
            // worth two more tries (the server keeps it owed, but asks again
            // only when a holder comes online).
            let mut r = rotate(&st, &sid, &b.channel_id).await;
            for wait in [5, 20] {
                let Err(e) = &r else { break };
                log::warn!("[chkeys] #{}: rotation failed ({e}); again in {wait} s", b.channel_id);
                tokio::time::sleep(Duration::from_secs(wait)).await;
                r = rotate(&st, &sid, &b.channel_id).await;
            }
            r
        } else {
            refresh(&st, &sid, &b.channel_id).await.map(|_| ())
        };
        if let Err(e) = r {
            log::warn!("[chkeys] #{}: filler action failed: {e}", b.channel_id);
        }
    });
}

// ── The channel crypto worker ───────────────────────────────────────

/// Each job carries the community it came from.
pub enum ChannelJob {
    Msg(String, ChannelMessage),
    History(String, ChannelHistoryResponse),
    Edited(String, ChannelMessageEdited),
    /// Message-search results: each row opens with its own channel.
    Search(String, MessageSearchResponse),
}

impl ChannelJob {
    fn server_id(&self) -> &str {
        match self {
            ChannelJob::Msg(sid, _) | ChannelJob::History(sid, _) | ChannelJob::Edited(sid, _) | ChannelJob::Search(sid, _) => sid,
        }
    }
}

/// Queue a packet on its community's worker, starting one on first use.
///
/// One worker per community (review A4): a single global one let a key
/// fetch for one community — or a server naming epochs that don't exist —
/// hold up chat on all of them. The queue is unbounded so the router never
/// waits on it: the router also carries the key replies the worker may be
/// waiting for, and a full queue deadlocked the two until the fetch timed
/// out. It drains at the rate packets arrive: a job waits for at most one
/// load per channel per `RECENT_LOAD`.
pub async fn enqueue(state: &Arc<Mutex<AppState>>, job: ChannelJob) {
    let mut s = state.lock().await;
    let sid = job.server_id().to_string();
    let job = match s.channel_crypto_tx.get(&sid) {
        Some(tx) => match tx.send(job) {
            Ok(()) => return,
            Err(mpsc::error::SendError(job)) => job, // the worker died; start another
        },
        None => job,
    };
    let (tx, rx) = mpsc::unbounded_channel();
    crate::rt::spawn(run_worker(rx, state.clone()));
    let _ = tx.send(job);
    s.channel_crypto_tx.insert(sid, tx);
}

async fn run_worker(mut rx: mpsc::UnboundedReceiver<ChannelJob>, state: Arc<Mutex<AppState>>) {
    while let Some(job) = rx.recv().await {
        match job {
            ChannelJob::Msg(sid, m) => handle_msg(&state, &sid, m).await,
            ChannelJob::History(sid, r) => handle_history(&state, &sid, r).await,
            ChannelJob::Edited(sid, b) => handle_edited(&state, &sid, b).await,
            ChannelJob::Search(sid, r) => handle_search(&state, &sid, r).await,
        }
    }
}

/// Who sealed a body: the uid (v2) and the name it was sent under (v1;
/// the server's `sealed_*` field, else the name on a live packet).
fn sender<'a>(uid: i64, sealed: &'a str, name: &'a str) -> channel_envelope::Sender<'a> {
    channel_envelope::Sender { uid, sealed_name: if sealed.is_empty() { name } else { sealed } }
}

async fn render(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    channel_id: &str,
    sender: &channel_envelope::Sender<'_>,
    content: String,
    wire: &[u8],
) -> (String, bool, String, Vec<events::EncryptedAttachmentMetaPayload>) {
    if wire.is_empty() {
        return (content, false, String::new(), Vec::new());
    }
    match open_message(state, server_id, channel_id, sender, wire).await {
        Ok((t, metas)) => (t, true, String::new(), metas.iter().map(|m| m.to_payload()).collect()),
        Err(e) => (UNREADABLE.to_string(), true, e.as_str().to_string(), Vec::new()),
    }
}

async fn handle_msg(state: &Arc<Mutex<AppState>>, server_id: &str, msg: ChannelMessage) {
    if !msg.envelope.is_empty() {
        // Someone posting here now, and whom they answer: the first to be
        // sealed to when this client mints or fills an epoch (B-4).
        let mut s = state.lock().await;
        let slot = load_slot(&mut s, server_id, &msg.channel_id);
        drop(s);
        slot.note_recent(msg.reply_to_sender_uid, &msg.reply_to_sender, None);
        slot.note_recent(msg.sender_uid, &msg.sender, channel_envelope::parse_epoch(&msg.envelope).ok());
    }
    let by = sender(msg.sender_uid, &msg.sealed_sender, &msg.sender);
    let (content, encrypted, err, metas) =
        render(state, server_id, &msg.channel_id, &by, msg.content, &msg.envelope).await;
    let reply_to_content = if msg.reply_to_envelope.is_empty() {
        msg.reply_to_content
    } else {
        let parent_by = sender(msg.reply_to_sender_uid, &msg.reply_to_sealed_sender, &msg.reply_to_sender);
        render(state, server_id, &msg.channel_id, &parent_by, String::new(), &msg.reply_to_envelope).await.0
    };
    events::emit_message_received(events::MessageReceivedPayload {
        context: msg.channel_id,
        server_id: server_id.to_string(),
        sender: msg.sender,
        sender_uid: msg.sender_uid,
        recipient: String::new(),
        recipient_uid: 0,
        content,
        timestamp: msg.timestamp.to_string(),
        id: msg.id,
        attachments: msg.attachments.into_iter().map(crate::net::community::map_attachment).collect(),
        nonce: msg.nonce,
        edited_at: msg.edited_at,
        reply_to: msg.reply_to,
        reply_to_sender: msg.reply_to_sender,
        reply_to_sender_uid: msg.reply_to_sender_uid,
        reply_to_content,
        reply_to_attachment_kinds: msg.reply_to_attachment_kinds,
        encrypted,
        decrypt_error: err,
        encrypted_attachments: metas,
        suppress_embeds: msg.suppress_embeds,
        thread_id: msg.thread_id,
        thread_name: msg.thread_name,
        thread_message_count: msg.thread_message_count,
        thread_last_activity_at: msg.thread_last_activity_at,
        thread_archived: msg.thread_archived,
        thread_locked: msg.thread_locked,
        mentions_everyone: msg.mentions_everyone,
        mentioned_uids: msg.mentioned_uids,
        mentioned_role_ids: msg.mentioned_role_ids,
        reactions: msg
            .reactions
            .into_iter()
            .map(|r| events::ReactionSummaryPayload {
                emoji: r.emoji,
                count: r.count,
                me: r.me,
                sample_uids: r.sample_uids,
            })
            .collect(),
    });
}

/// A stored message (history page, search result) for the renderer, with
/// its body and reply preview already opened.
fn message_payload(
    m: ChannelMessage,
    content: String,
    encrypted: bool,
    decrypt_error: String,
    metas: Vec<events::EncryptedAttachmentMetaPayload>,
    reply_to_content: String,
) -> events::ChannelMessagePayload {
    events::ChannelMessagePayload {
        id: m.id,
        sender: m.sender,
        sender_uid: m.sender_uid,
        channel_id: m.channel_id,
        content,
        timestamp: m.timestamp,
        attachments: m.attachments.into_iter().map(crate::net::community::map_attachment).collect(),
        nonce: m.nonce,
        edited_at: m.edited_at,
        reply_to: m.reply_to,
        reply_to_sender: m.reply_to_sender,
        reply_to_sender_uid: m.reply_to_sender_uid,
        reply_to_content,
        reply_to_attachment_kinds: m.reply_to_attachment_kinds,
        encrypted,
        decrypt_error,
        encrypted_attachments: metas,
        suppress_embeds: m.suppress_embeds,
        thread_id: m.thread_id,
        thread_name: m.thread_name,
        thread_message_count: m.thread_message_count,
        thread_last_activity_at: m.thread_last_activity_at,
        thread_archived: m.thread_archived,
        thread_locked: m.thread_locked,
        mentions_everyone: m.mentions_everyone,
        mentioned_uids: m.mentioned_uids,
        mentioned_role_ids: m.mentioned_role_ids,
        reactions: m
            .reactions
            .into_iter()
            .map(|r| events::ReactionSummaryPayload {
                emoji: r.emoji,
                count: r.count,
                me: r.me,
                sample_uids: r.sample_uids,
            })
            .collect(),
    }
}

/// Opens one stored message of `channel_id` (body + reply preview).
async fn open_stored(
    state: &Arc<Mutex<AppState>>,
    server_id: &str,
    channel_id: &str,
    mut m: ChannelMessage,
) -> events::ChannelMessagePayload {
    let content = std::mem::take(&mut m.content);
    let by = sender(m.sender_uid, &m.sealed_sender, &m.sender);
    let (content, encrypted, err, metas) = render(state, server_id, channel_id, &by, content, &m.envelope).await;
    let reply_to_content = if m.reply_to_envelope.is_empty() {
        std::mem::take(&mut m.reply_to_content)
    } else {
        let parent_by = sender(m.reply_to_sender_uid, &m.reply_to_sealed_sender, &m.reply_to_sender);
        render(state, server_id, channel_id, &parent_by, String::new(), &m.reply_to_envelope).await.0
    };
    message_payload(m, content, encrypted, err, metas, reply_to_content)
}

async fn handle_history(state: &Arc<Mutex<AppState>>, server_id: &str, resp: ChannelHistoryResponse) {
    let channel_id = resp.channel_id.clone();
    let mut messages = Vec::with_capacity(resp.messages.len());
    for m in resp.messages {
        messages.push(open_stored(state, server_id, &channel_id, m).await);
    }
    events::emit_channel_history_received(events::ChannelHistoryReceivedPayload {
        server_id: server_id.to_string(),
        channel_id,
        messages,
        has_more: resp.has_more,
        has_more_after: resp.has_more_after,
        around_id: resp.around_id,
        after_id: resp.after_id,
        before_id: resp.before_id,
    });
}

fn search_payload(
    server_id: &str,
    resp: MessageSearchResponse,
    messages: Vec<events::ChannelMessagePayload>,
) -> events::MessageSearchReceivedPayload {
    events::MessageSearchReceivedPayload {
        server_id: server_id.to_string(),
        seq: resp.seq,
        success: resp.success,
        message: resp.message,
        messages,
        has_more: resp.has_more,
        next_cursor: resp.next_cursor,
        next_offset: resp.next_offset,
        total: resp.total,
        total_capped: resp.total_capped,
        text_skipped_channel_ids: resp.text_skipped_channel_ids,
        partial: resp.partial,
        retry_after_ms: resp.retry_after_ms,
        first_page: resp.first_page,
    }
}

async fn handle_search(state: &Arc<Mutex<AppState>>, server_id: &str, mut resp: MessageSearchResponse) {
    let rows = std::mem::take(&mut resp.messages);
    let mut messages = Vec::with_capacity(rows.len());
    for m in rows {
        let channel_id = m.channel_id.clone();
        messages.push(open_stored(state, server_id, &channel_id, m).await);
    }
    events::emit_message_search_received(search_payload(server_id, resp, messages));
}

/// A search page with no sealed row: nothing to open, no queue to wait in.
pub fn emit_search_plain(server_id: &str, mut resp: MessageSearchResponse) {
    let messages = std::mem::take(&mut resp.messages)
        .into_iter()
        .map(|mut m| {
            let content = std::mem::take(&mut m.content);
            let reply = std::mem::take(&mut m.reply_to_content);
            message_payload(m, content, false, String::new(), Vec::new(), reply)
        })
        .collect();
    events::emit_message_search_received(search_payload(server_id, resp, messages));
}

async fn handle_edited(state: &Arc<Mutex<AppState>>, server_id: &str, b: ChannelMessageEdited) {
    // A live edit: the editor's current name is what a v1 body binds.
    let by = sender(b.editor_uid, "", &b.editor);
    let (content, encrypted, err, metas) = render(state, server_id, &b.channel_id, &by, b.content, &b.envelope).await;
    events::emit_channel_message_edited(events::ChannelMessageEditedPayload {
        server_id: server_id.to_string(),
        channel_id: b.channel_id,
        message_id: b.message_id,
        content,
        edited_at: b.edited_at,
        editor: b.editor,
        editor_uid: b.editor_uid,
        encrypted,
        decrypt_error: err,
        encrypted_attachments: metas,
        suppress_embeds: b.suppress_embeds,
    });
}

/// Nothing to persist: keyrings are re-fetched per session (blobs live on
/// the server). Kept as a hook for a local cache later.
#[allow(dead_code)]
pub fn known_channels(s: &AppState) -> HashSet<KeyId> {
    s.channel_keys.keys().cloned().collect()
}

#[cfg(test)]
mod tests {
    //! Review S14: which blobs a member drops, and which of those refuse
    //! their sender. Peer keys come from the pin, so nothing touches the
    //! network.
    use super::*;
    use crate::e2ee::identity::IdentityKeys;
    use crate::e2ee::keystore::{KeyStore, PeerRecord};

    const ME: i64 = 10;
    const ALICE: i64 = 20;
    const CH: &str = "sealed-room";

    fn identity(key_id: u32) -> IdentityKeys {
        let mut k = IdentityKeys::generate(1).unwrap();
        k.key_id = key_id;
        k
    }

    fn priv32(k: &IdentityKeys) -> [u8; KEY_LEN] {
        k.dh_priv.as_slice().try_into().unwrap()
    }

    /// Me at key generation 5, Alice (generation 4) pinned.
    fn session(me: &IdentityKeys, alice: &IdentityKeys) -> Arc<Mutex<AppState>> {
        let mut s = AppState::default();
        s.uid = ME;
        s.username = Some("me".into());
        s.e2ee.status = Status::Ready;
        let mut store = KeyStore::new(me.key_id, vec![me.clone()]);
        store.peers.insert(
            ALICE,
            PeerRecord {
                sign_pub: alice.sign_public().unwrap().to_vec(),
                key_id: alice.key_id,
                dh_pub: alice.dh_public().unwrap().to_vec(),
                ..Default::default()
            },
        );
        s.e2ee.store = Some(store);
        Arc::new(Mutex::new(s))
    }

    /// Alice's blob for `epoch`, sealed to my generation `my_kid`.
    fn blob(alice: &IdentityKeys, me: &IdentityKeys, my_kid: u32, epoch: u32, content: &[u8], key_check: Vec<u8>) -> ChannelKeyBlob {
        let wire = envelope::seal_bytes(&priv32(alice), ALICE, alice.key_id, &me.dh_public().unwrap(), ME, my_kid, content).unwrap();
        ChannelKeyBlob {
            epoch,
            sender: "alice".into(),
            recipient: String::new(),
            blob: wire,
            sender_uid: ALICE,
            recipient_uid: ME,
            key_check,
        }
    }

    #[tokio::test]
    async fn blobs_open_or_say_why_not() {
        let (me, alice) = (identity(5), identity(4));
        let state = session(&me, &alice);
        let key = [7u8; KEY_LEN];
        let check = |epoch, key: &[u8; KEY_LEN]| channel_envelope::key_check(CH, epoch, key).to_vec();
        let content = |epoch, key: &[u8; KEY_LEN], ch: &str| channel_envelope::key_blob_content(ch, epoch, key);

        let good = blob(&alice, &me, 5, 2, &content(2, &key, CH), check(2, &key));
        assert_eq!(unseal_blob(&state, CH, &good).await, Ok(key));
        // An epoch from before key checks existed opens on the envelope alone.
        let legacy = blob(&alice, &me, 5, 2, &content(2, &key, CH), Vec::new());
        assert_eq!(unseal_blob(&state, CH, &legacy).await, Ok(key));

        // Wrong: a key that isn't the epoch's, another epoch or channel
        // inside, or an envelope that doesn't authenticate.
        let wrong_key = blob(&alice, &me, 5, 2, &content(2, &[8u8; KEY_LEN], CH), check(2, &key));
        assert_eq!(unseal_blob(&state, CH, &wrong_key).await, Err(BlobFault::Bad));
        let wrong_epoch = blob(&alice, &me, 5, 2, &content(3, &key, CH), check(2, &key));
        assert_eq!(unseal_blob(&state, CH, &wrong_epoch).await, Err(BlobFault::Bad));
        let wrong_channel = blob(&alice, &me, 5, 2, &content(2, &key, "other"), check(2, &key));
        assert_eq!(unseal_blob(&state, CH, &wrong_channel).await, Err(BlobFault::Bad));
        let mut tampered = good.clone();
        let last = tampered.blob.len() - 1;
        tampered.blob[last] ^= 1;
        assert_eq!(unseal_blob(&state, CH, &tampered).await, Err(BlobFault::Bad));
        let garbage = ChannelKeyBlob { blob: b"GARBAGE".to_vec(), ..good.clone() };
        assert_eq!(unseal_blob(&state, CH, &garbage).await, Err(BlobFault::Bad));

        // Sealed to a generation of mine I replaced: stale, nobody's fault.
        let old = blob(&alice, &me, 3, 2, &content(2, &key, CH), check(2, &key));
        assert_eq!(unseal_blob(&state, CH, &old).await, Err(BlobFault::Stale));
        // To one newer than this device holds (another device reset): retry.
        let newer = blob(&alice, &me, 9, 2, &content(2, &key, CH), check(2, &key));
        assert_eq!(unseal_blob(&state, CH, &newer).await, Err(BlobFault::Retry));
        // Locked: nothing to say about the blob.
        state.lock().await.e2ee.status = Status::Locked;
        assert_eq!(unseal_blob(&state, CH, &good).await, Err(BlobFault::Retry));
    }

    /// Review A4: a message under an epoch we don't hold loads at most once
    /// per `RECENT_LOAD` (here the load fails at once: no community is
    /// connected), until CHANNEL_KEYS_CHANGED says there's something new.
    #[tokio::test]
    async fn the_open_path_remembers_its_last_load() {
        let state = session(&identity(5), &identity(4));
        let tried = |state: &Arc<Mutex<AppState>>| {
            let state = state.clone();
            async move {
                let s = state.lock().await;
                s.channel_key_loads.get(&key_id("srv", CH)).and_then(|slot| *slot.tried.lock().unwrap())
            }
        };
        load_for_open(&state, "srv", CH).await;
        let first = tried(&state).await.expect("the attempt is remembered");
        load_for_open(&state, "srv", CH).await;
        assert_eq!(tried(&state).await, Some(first), "no second load within the window");
        // Another community's channel of the same name is its own.
        load_for_open(&state, "other", CH).await;
        assert_eq!(tried(&state).await, Some(first));
        let changed = ChannelKeysChanged {
            channel_id: CH.into(),
            current_epoch: 3,
            filler: "someone".into(),
            rotate: false,
            filler_uid: ALICE,
        };
        on_keys_changed(&state, "srv", changed).await;
        assert_eq!(tried(&state).await, None, "a new epoch clears it");
        load_for_open(&state, "srv", CH).await;
        assert!(tried(&state).await.is_some_and(|t| t > first));
        // Forgetting the community drops its bookkeeping.
        forget_server(&mut *state.lock().await, "srv");
        assert!(tried(&state).await.is_none());
    }

    // ── Big channels (review B12) ────────────────────────────────────

    fn members(uids: impl IntoIterator<Item = i64>) -> Vec<(String, i64)> {
        uids.into_iter().map(|u| (format!("m{u}"), u)).collect()
    }

    /// A new epoch's own publish: us first, then who we have keys for, then
    /// a few lookups; one publish's worth at most.
    #[test]
    fn a_creation_carries_one_publish_worth() {
        let list = members([-3, ME, 1, 2, 3, 4, 5, 6]);
        let cached: HashSet<i64> = [4, 6].into();
        let none = HashMap::new();
        let got: Vec<i64> = creation_recipients(("me", ME), &list, &cached, &none, &[], 2, 400).iter().map(|m| m.1).collect();
        assert_eq!(got, vec![ME, 4, 6, 1, 2], "self, cached, then lookups; no placeholder, no second self");

        let crowd = members(1..=1100);
        let cached: HashSet<i64> = (1..=600).collect();
        let got = creation_recipients(("me", ME), &crowd, &cached, &none, &[], CREATE_LOOKUPS, MAX_PUBLISH_BLOBS);
        assert_eq!(got.len(), MAX_PUBLISH_BLOBS);
        assert_eq!(got[0].1, ME);
        assert!(got[1..].iter().all(|m| cached.contains(&m.1)));

        let cold = creation_recipients(("me", ME), &crowd, &HashSet::new(), &none, &[], CREATE_LOOKUPS, MAX_PUBLISH_BLOBS);
        assert_eq!(cold.len(), 1 + CREATE_LOOKUPS, "a cold cache waits for one burst of lookups, no more");
    }

    fn recent(entries: &[(i64, Option<u32>)]) -> Vec<Recent> {
        entries.iter().map(|(uid, epoch)| Recent { uid: *uid, name: format!("m{uid}"), posted_under: *epoch }).collect()
    }

    /// Audit 2, B-4, as on the stack's Daily Gaming: the viewer list comes in
    /// the order members joined, three hundred old members without keys
    /// first. A rotation minted on a fresh session used to spend its sixteen
    /// lookups on them and seal to nobody but itself; now the one who just
    /// posted, the one they answered and those known to have keys come first,
    /// and nobody this session found without keys is looked up again.
    #[test]
    fn a_creation_seals_first_to_who_is_reading() {
        let mut list = members(100_001..=100_300);
        list.extend(members([1, 2, 3, 4, 5, 6, 7, 9, 38, 976]));
        list.push(("me".into(), ME));
        let before: Vec<i64> =
            creation_recipients(("me", ME), &list, &HashSet::new(), &HashMap::new(), &[], CREATE_LOOKUPS, MAX_PUBLISH_BLOBS).iter().map(|m| m.1).collect();
        assert_eq!(before[1..], (100_001..=100_016).collect::<Vec<_>>()[..], "nobody known: the server's order, as before");

        // perf4 (9) just posted, answering perf5 (38); alice (1) is pinned; the first old member was looked up: no keys.
        let known: HashMap<i64, Known> = [(1, Known::Keys), (100_001, Known::NoKeys)].into();
        let reading = recent(&[(9, Some(23)), (38, None)]);
        let got: Vec<i64> = creation_recipients(("me", ME), &list, &HashSet::new(), &known, &reading, CREATE_LOOKUPS, MAX_PUBLISH_BLOBS)
            .iter()
            .map(|m| m.1)
            .collect();
        assert_eq!(got[..4], [ME, 9, 38, 1], "us, who posted, whom they answered, who has keys");
        assert_eq!(got.len(), 1 + CREATE_LOOKUPS, "still one burst of lookups");
        assert!(!got.contains(&100_001), "never looked up again");
        assert_eq!(got[4..], (100_002..=100_014).collect::<Vec<_>>()[..], "then the server's order");
        // Cached ones cost no lookup, whoever they are; the recent ones stay ahead of them.
        let cached: HashSet<i64> = [976].into();
        let got: Vec<i64> =
            creation_recipients(("me", ME), &list, &cached, &known, &reading, 2, MAX_PUBLISH_BLOBS).iter().map(|m| m.1).collect();
        assert_eq!(got, [ME, 9, 38, 976]);
    }

    /// Lookups for sealing run a little under central's key bucket: a
    /// burst, then 4 a second, refilled while idle.
    #[test]
    fn lookups_stay_under_centrals_key_bucket() {
        let t0 = tokio::time::Instant::now();
        let mut rate = LookupRate::new();
        for _ in 0..16 {
            assert_eq!(rate.reserve(t0), Duration::ZERO);
        }
        assert_eq!(rate.reserve(t0), Duration::from_millis(250));
        assert_eq!(rate.reserve(t0), Duration::from_millis(500), "callers queue for their turns");
        // Two seconds later the queue has drained and six are back.
        let t2 = t0 + Duration::from_secs(2);
        for _ in 0..6 {
            assert_eq!(rate.reserve(t2), Duration::ZERO);
        }
        assert!(rate.reserve(t2) > Duration::ZERO);
        // A long rest refills the burst, never more.
        let later = t2 + Duration::from_secs(60);
        for _ in 0..16 {
            assert_eq!(rate.reserve(later), Duration::ZERO);
        }
        assert!(rate.reserve(later) > Duration::ZERO);
    }

    /// A scripted community for `walk_fill`.
    #[derive(Default)]
    struct FakeFill {
        /// The needs page after each cursor.
        pages: HashMap<i64, (Vec<Need>, bool)>,
        /// Cursors whose first fetch fails.
        flaky: HashSet<i64>,
        no_keys: HashSet<i64>,
        seal_fails: HashSet<i64>,
        /// Publish calls (0-based) that fail outright.
        publish_fails: HashSet<usize>,
        /// Epochs the server says we don't hold.
        not_held: HashSet<u32>,
        fetched: Vec<i64>,
        sealed: Vec<i64>,
        /// Per publish call: epoch, recipients, landed.
        published: Vec<(u32, Vec<i64>, bool)>,
        /// When each publish call was made.
        published_at: Vec<tokio::time::Instant>,
        /// What the session knows of each viewer's keys (else unknown).
        known: HashMap<i64, Known>,
        /// How long one seal takes (a lookup: 250 ms at central's rate).
        seal_takes: Duration,
        /// When each viewer was sealed to.
        sealed_at: Vec<(i64, tokio::time::Instant)>,
        /// Viewers asked for who had no keys, in order.
        no_keys_asked: Vec<i64>,
    }

    impl FillIo for FakeFill {
        async fn needs_after(&mut self, after_uid: i64) -> Result<(Vec<Need>, bool), String> {
            self.fetched.push(after_uid);
            if self.flaky.remove(&after_uid) {
                return Err("timed out".into());
            }
            self.pages.get(&after_uid).cloned().ok_or_else(|| "no such page".into())
        }

        async fn seal(&mut self, _user: &str, uid: i64, keys: &[(u32, [u8; KEY_LEN])]) -> Result<Option<Vec<ChannelKeyBlob>>, String> {
            if !self.seal_takes.is_zero() {
                tokio::time::sleep(self.seal_takes).await;
            }
            if self.seal_fails.contains(&uid) {
                return Err("key lookup timed out".into());
            }
            if self.no_keys.contains(&uid) {
                self.no_keys_asked.push(uid);
                return Ok(None);
            }
            self.sealed.push(uid);
            self.sealed_at.push((uid, tokio::time::Instant::now()));
            Ok(Some(keys.iter().map(|(epoch, _)| ChannelKeyBlob { epoch: *epoch, recipient_uid: uid, ..Default::default() }).collect()))
        }

        async fn known(&mut self, uid: i64) -> Known {
            self.known.get(&uid).copied().unwrap_or(Known::Unknown)
        }

        async fn publish(&mut self, epoch: u32, blobs: Vec<ChannelKeyBlob>) -> Result<ChannelKeysPublishRes, String> {
            self.published_at.push(tokio::time::Instant::now());
            let call = self.published.len();
            let uids: Vec<i64> = blobs.iter().map(|b| b.recipient_uid).collect();
            assert!(uids.len() <= MAX_PUBLISH_BLOBS, "one publish carries at most {MAX_PUBLISH_BLOBS} blobs");
            assert!(blobs.iter().all(|b| b.epoch == epoch));
            let (landed, message) = if self.publish_fails.contains(&call) {
                self.published.push((epoch, uids, false));
                return Err("Publishing channel keys timed out".into());
            } else if self.not_held.contains(&epoch) {
                (false, "not_a_holder")
            } else {
                (true, "")
            };
            self.published.push((epoch, uids, landed));
            Ok(ChannelKeysPublishRes { channel_id: CH.into(), success: landed, message: message.into(), current_epoch: 2 })
        }
    }

    fn need_page(uids: impl IntoIterator<Item = i64>, epochs: &[u32]) -> Vec<Need> {
        uids.into_iter().map(|u| (format!("m{u}"), u, epochs.to_vec())).collect()
    }

    fn keys_for(epochs: &[u32]) -> HashMap<u32, [u8; KEY_LEN]> {
        epochs.iter().map(|e| (*e, [*e as u8; KEY_LEN])).collect()
    }

    fn nobody_first() -> FirstTo {
        FirstTo { recent: Vec::new(), current: 2, viewers: None }
    }

    /// Audit 2, B-4, as composer-vault met it: epoch 24 of #vault, filled by
    /// perf3 for a page of two hundred viewers sorted by uid, of whom only
    /// perf4 (9) and perf5 (38) have keys, each seal a lookup (250 ms). perf4
    /// had to wait for the page's end (the publish came after 32 members
    /// sealed or the last of the page: ~50 s); now the one who posted and the
    /// one known to have keys are sealed first and published at once, and a
    /// recent member pages away gets the current epoch before the walk.
    #[tokio::test(start_paused = true)]
    async fn a_fill_reaches_who_is_reading_first() {
        let mut io = FakeFill { seal_takes: Duration::from_millis(250), ..Default::default() };
        let mut first = need_page(1..=8, &[24]);
        first.extend(need_page([9, 38], &[24]));
        first.extend(need_page(976..=1165, &[24]));
        io.no_keys = (1..=8).chain(976..=1165).collect();
        io.known.insert(38, Known::Keys);
        io.known.insert(1000, Known::NoKeys);
        // A second page holds someone who posted lately (20,000) and the rest.
        io.pages.insert(1165, (need_page([20_000, 20_001], &[24]), false));
        // perf4 posted under 23; 20,000 too, two pages away; 30,000 under 24 (they hold it).
        let viewers = (1..=8).chain([9, 38]).chain(976..=1165).chain([20_000, 20_001, 30_000]).collect();
        let first_to =
            FirstTo { recent: recent(&[(9, Some(23)), (20_000, Some(23)), (30_000, Some(24))]), current: 24, viewers: Some(viewers) };
        let t0 = tokio::time::Instant::now();
        let report = walk_fill(&mut io, CH, keys_for(&[24]), first, true, &first_to).await.unwrap();

        // Before the walk: 20,000 (not on the first page; posted under an older
        // epoch). Nothing ahead for 30,000.
        assert_eq!(io.published[0].1, [20_000]);
        assert!(!io.sealed.contains(&30_000));
        // Then perf4 (posted) and perf5 (known keys), in one publish, before anyone without keys.
        assert_eq!(io.published[1].1, [9, 38]);
        let took = io.published_at[1] - t0;
        assert!(took <= Duration::from_millis(800), "perf4 and perf5 waited {took:?}");
        assert_eq!(io.sealed[..3], [20_000, 9, 38]);
        // 1000, known without keys, comes last on its page.
        assert_eq!(io.fetched, vec![1165]);
        // 20,000 isn't sealed again on its page; 20,001 is.
        assert_eq!(io.sealed.iter().filter(|u| **u == 20_000).count(), 1);
        assert!(io.sealed.contains(&20_001));
        assert_eq!(report.sealed, 4);
        assert_eq!(*io.no_keys_asked.last().unwrap(), 1000, "known without keys: last on its page");
    }

    /// Audit 2's check of B-4: a rotation is due when someone was removed, and the removed member
    /// may be among those who posted in the last minutes. Sealed ahead are only the recent members
    /// the community lists as viewers now; with no list known yet, nobody: the walk, which names
    /// only viewers, does the rest. The removed member is never sealed to.
    #[tokio::test(start_paused = true)]
    async fn a_just_removed_recent_poster_is_never_sealed_to() {
        // 500 was removed a moment ago (posted under 23); 9 still views; the first page names neither.
        let reading = recent(&[(500, Some(23)), (9, Some(23))]);
        let mut io = FakeFill::default();
        io.pages.insert(41, (need_page([9], &[24]), false));
        let first_to = FirstTo { recent: reading.clone(), current: 24, viewers: Some([9, 41].into()) };
        let report = walk_fill(&mut io, CH, keys_for(&[24]), need_page([41], &[24]), true, &first_to).await.unwrap();
        assert!(!io.sealed.contains(&500), "sealed to the removed member: {:?}", io.sealed);
        assert_eq!(io.published[0].1, [9], "the one still viewing, ahead of the walk");
        assert_eq!(report.sealed, 2);
        // No viewer list known: nobody ahead; the walk names who may read.
        let mut io = FakeFill::default();
        io.pages.insert(41, (need_page([9], &[24]), false));
        let first_to = FirstTo { recent: reading, current: 24, viewers: None };
        walk_fill(&mut io, CH, keys_for(&[24]), need_page([41], &[24]), true, &first_to).await.unwrap();
        assert!(!io.sealed.contains(&500));
        assert_eq!(io.sealed, [41, 9], "the walk's order only: {:?}", io.sealed);
    }

    /// The composer-vault-newcomer case: a walk over three hundred viewers without keys (a lookup
    /// each, 75 s) is under way when a newcomer joins; the community names us filler again. The
    /// walk used to finish first, so the newcomer waited 76 s; now it stops at its next viewer,
    /// publishing what it has.
    #[tokio::test(start_paused = true)]
    async fn a_walk_stops_for_the_next_one() {
        struct Superseding {
            fake: FakeFill,
            after: usize,
        }
        impl FillIo for Superseding {
            async fn needs_after(&mut self, after_uid: i64) -> Result<(Vec<Need>, bool), String> {
                self.fake.needs_after(after_uid).await
            }
            async fn seal(&mut self, user: &str, uid: i64, keys: &[(u32, [u8; KEY_LEN])]) -> Result<Option<Vec<ChannelKeyBlob>>, String> {
                self.fake.seal(user, uid, keys).await
            }
            async fn publish(&mut self, epoch: u32, blobs: Vec<ChannelKeyBlob>) -> Result<ChannelKeysPublishRes, String> {
                self.fake.publish(epoch, blobs).await
            }
            async fn known(&mut self, uid: i64) -> Known {
                self.fake.known(uid).await
            }
            fn superseded(&mut self) -> bool {
                self.fake.sealed.len() + self.fake.no_keys_asked.len() >= self.after
            }
        }
        let mut io = Superseding { fake: FakeFill { seal_takes: Duration::from_millis(250), ..Default::default() }, after: 10 };
        io.fake.no_keys = (1..=300).filter(|u| *u != 5).collect();
        let report = walk_fill(&mut io, CH, keys_for(&[2]), need_page(1..=300, &[2]), false, &nobody_first()).await.unwrap();
        assert!(report.superseded);
        assert_eq!(io.fake.sealed, [5], "the one with keys sealed so far");
        assert_eq!(io.fake.published.iter().flat_map(|p| p.1.clone()).collect::<Vec<_>>(), [5], "published before it stopped");
        assert_eq!(io.fake.no_keys_asked.len(), 9, "it stopped at its next viewer");
    }

    /// Viewers with keys spread over a page of those without: a publish at
    /// least every [`FILL_FLUSH_AFTER`] while anything is sealed.
    #[tokio::test(start_paused = true)]
    async fn a_fill_publishes_at_least_every_two_seconds() {
        let mut io = FakeFill { seal_takes: Duration::from_millis(250), ..Default::default() };
        // Every tenth viewer has keys.
        io.no_keys = (1..=200).filter(|u| u % 10 != 0).collect();
        let t0 = tokio::time::Instant::now();
        walk_fill(&mut io, CH, keys_for(&[2]), need_page(1..=200, &[2]), false, &nobody_first()).await.unwrap();
        let recipients: usize = io.published.iter().map(|p| p.1.len()).sum();
        assert_eq!(recipients, 20);
        // Each viewer sealed is published within the interval plus one seal
        // (before B-4 all twenty waited for the page's end, 50 s in).
        for (at, (_, uids, _)) in io.published_at.iter().zip(&io.published) {
            for uid in uids {
                let sealed = io.sealed_at.iter().find(|(u, _)| u == uid).unwrap().1;
                assert!(*at - sealed <= FILL_FLUSH_AFTER + Duration::from_millis(250), "{uid} waited {:?}", *at - sealed);
            }
        }
        assert!(io.published_at[0] - t0 <= Duration::from_secs(3), "the first publish came {:?} in", io.published_at[0] - t0);
    }

    /// Review B12 / §3: a fill reaches every page of a 1,100-viewer channel,
    /// and a viewer it can't seal to, a publish that fails, or a page that
    /// times out once costs only itself.
    #[tokio::test(start_paused = true)]
    async fn a_fill_walks_every_page_past_failures() {
        let mut io = FakeFill::default();
        let first = need_page(1..=200, &[1, 2, 3]);
        io.pages.insert(200, (need_page(201..=400, &[2]), true));
        io.pages.insert(400, (need_page(401..=1100, &[1, 2]), false));
        io.flaky.insert(400);
        io.seal_fails.insert(7);
        io.no_keys.insert(300);
        io.publish_fails.insert(1);
        // We hold epochs 1 and 2 only: epoch 3 is sealed to nobody.
        let report = walk_fill(&mut io, CH, keys_for(&[1, 2]), first, true, &nobody_first()).await.unwrap();

        assert_eq!(io.fetched, vec![200, 400, 400], "every page, the flaky one asked twice");
        assert_eq!(report.pages, 3);
        assert_eq!(report.unsealed, 2);
        assert_eq!(report.failed_publishes, 1);
        let sealed: HashSet<i64> = io.sealed.iter().copied().collect();
        let expect: HashSet<i64> = (1..=1100).filter(|u| *u != 7 && *u != 300).collect();
        assert_eq!(sealed, expect, "everyone but the two who couldn't be sealed to");
        assert!(io.published.iter().all(|(e, _, _)| *e != 3), "nothing for an epoch we don't hold");
        // Only the failed publish's recipients miss out, and the walk went on past it.
        let lost: HashSet<(u32, i64)> = io.published.iter().filter(|p| !p.2).flat_map(|(e, u, _)| u.iter().map(|u| (*e, *u))).collect();
        let landed: HashSet<(u32, i64)> = io.published.iter().filter(|p| p.2).flat_map(|(e, u, _)| u.iter().map(|u| (*e, *u))).collect();
        assert!(!lost.is_empty() && lost.iter().all(|(_, u)| *u <= 200), "the failed call was on the first page");
        assert!(landed.contains(&(2, 1100)) && landed.contains(&(1, 401)), "the last page landed");
        assert_eq!(report.blobs, landed.len());
        // Recipients don't wait a whole page for their key.
        assert!(io.published.iter().all(|(_, u, _)| u.len() <= FILL_FLUSH_MEMBERS));
    }

    /// A refusal because we no longer hold an epoch drops it from the rest of
    /// the walk; a page that doesn't move past its cursor ends it.
    #[tokio::test(start_paused = true)]
    async fn a_fill_stops_what_cannot_go_on() {
        let mut io = FakeFill::default();
        io.not_held.insert(2);
        io.pages.insert(40, (need_page([10, 20, 40], &[1, 2]), true));
        let report = walk_fill(&mut io, CH, keys_for(&[1, 2]), need_page(1..=40, &[1, 2]), true, &nobody_first()).await.unwrap();
        assert_eq!(io.fetched, vec![40], "a page that doesn't get past 40 ends the walk");
        let epoch2_calls = io.published.iter().filter(|(e, _, _)| *e == 2).count();
        assert_eq!(epoch2_calls, 1, "after not_a_holder, epoch 2 is sealed to nobody else");
        assert_eq!(report.failed_publishes, 1);
        // A page that can't be had twice is an error; what came before stays done.
        let mut io = FakeFill::default();
        io.flaky.insert(5);
        let r = walk_fill(&mut io, CH, keys_for(&[1]), need_page(1..=5, &[1]), true, &nobody_first()).await;
        assert!(r.is_err());
        assert_eq!(io.sealed, vec![1, 2, 3, 4, 5]);
        assert!(io.published.iter().all(|p| p.2));
        // Publishes that keep failing (the connection went) end the walk
        // instead of sealing on into the void.
        let mut io = FakeFill::default();
        io.publish_fails = (0..100).collect();
        io.pages.insert(400, (need_page(401..=600, &[1]), false));
        let r = walk_fill(&mut io, CH, keys_for(&[1]), need_page(1..=400, &[1]), true, &nobody_first()).await;
        assert!(r.is_err());
        assert_eq!(io.published.len(), MAX_FAILED_PUBLISHES_IN_A_ROW);
        assert_eq!(io.sealed.len(), MAX_FAILED_PUBLISHES_IN_A_ROW * FILL_FLUSH_MEMBERS);
        assert!(io.fetched.is_empty());
    }
}
