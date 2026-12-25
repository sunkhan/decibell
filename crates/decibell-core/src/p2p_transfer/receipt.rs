//! Versioned, compact, dual-authenticated E2EE DM receipt payload for Direct P2P transfers.
//!
//! Security model (Dual Self-HMAC, 100% deniable & unforgeable):
//! - Each user derives a domain-separated 32-byte `HMAC-SHA256` key from their own
//!   E2EE `IdentityKeys.sign_priv` via `HKDF-SHA256(salt = "decibell-p2p-receipt-mac-v1")`.
//! - When the receiver acts on a transfer:
//!   - **Accept**: attaches `cancel_tag|fail_tag` in `Kind::Accept.reason` (authorizing
//!     only `Cancelled`/`Failed` logs if an accepted transfer later cancels or fails).
//!   - **Complete (`Done`)**: sends `done_tag` in `CTRL_BATCH_COMPLETE.extra` *after*
//!     all files pass SHA-256 verification and atomic rename on disk.
//!   - **Decline**: sends `declined_tag` in `Kind::Decline.pub_key_sig`.
//!   - **Cancel**: sends `cancelled_tag` in `Kind::Cancel.pub_key_sig`.
//! - The sender computes their own `sender_tag` and persists an E2EE DM receipt containing
//!   both `sender_tag` and `receiver_tag`.
//! - When rendering DM history, each client verifies **only its own tag** in constant time
//!   (`ring::hmac::verify`) against its local unlocked keyring (covering all own key
//!   generations). Any crafted, unsigned, or tampered message fails closed and renders
//!   as ordinary plain text instead of a transfer card.

use std::sync::{LazyLock, RwLock};

use base64::Engine as _;
use ring::{hkdf, hmac};
use serde::{Deserialize, Serialize};
use zeroize::Zeroize;

use super::{TransferItemSummary, TransferSnapshot, TransferState};
use crate::e2ee::identity::IdentityKeys;

pub const P2P_RECEIPT_PREFIX: &str = "__decibell_p2p_receipt_v1__:";

const RECEIPT_MAC_SALT: &[u8] = b"decibell-p2p-receipt-mac-v1";
const RECEIPT_MAC_INFO: &[u8] = b"hmac-sha256-key";
const RECEIPT_CANONICAL_DOMAIN: &[u8] = b"decibell-p2p-receipt-v1";

const MAX_RECEIPT_ITEMS: usize = 6;
const MAX_NAME_CHARS: usize = 200;
const MAX_ITEM_NAME_CHARS: usize = 120;
const MAX_REASON_CHARS: usize = 160;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceiptRole {
    Sender = 0,
    Receiver = 1,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct P2pReceiptItem {
    pub name: String,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum P2pReceiptOutcome {
    Done,
    Declined,
    Cancelled,
    Failed,
}

impl P2pReceiptOutcome {
    fn tag_byte(self) -> u8 {
        match self {
            Self::Done => 0,
            Self::Declined => 1,
            Self::Cancelled => 2,
            Self::Failed => 3,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct P2pTransferReceipt {
    pub id: String,
    pub outcome: P2pReceiptOutcome,
    pub name: String,
    pub is_folder: bool,
    pub file_count: u32,
    pub total_bytes: u64,
    pub transferred_bytes: u64,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unix milliseconds when the transfer was initiated.
    pub started_at: i64,
    /// Unix milliseconds when the transfer ended.
    pub finished_at: i64,
    /// Up to 6 file names + sizes for multi-file / folder transfers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<P2pReceiptItem>,
    /// Base64 32-byte HMAC-SHA256 authenticated by the sender's own E2EE identity.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub sender_tag: String,
    /// Base64 32-byte HMAC-SHA256 authenticated by the receiver's own E2EE identity.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub receiver_tag: String,
}

// ── Process-wide zeroizing MAC keyring (synced with E2EE unlock/lock/logout) ──

struct MacKeyEntry {
    key_id: u32,
    raw: [u8; 32],
}

impl Drop for MacKeyEntry {
    fn drop(&mut self) {
        self.raw.zeroize();
    }
}

struct ReceiptKeyring {
    own_uid: i64,
    current_key_id: u32,
    keys: Vec<MacKeyEntry>,
}

static KEYRING: LazyLock<RwLock<Option<ReceiptKeyring>>> = LazyLock::new(|| RwLock::new(None));

struct KeyLen32;
impl hkdf::KeyType for KeyLen32 {
    fn len(&self) -> usize {
        32
    }
}

fn derive_mac_key(sign_priv: &[u8]) -> Option<[u8; 32]> {
    if sign_priv.len() != 32 {
        return None;
    }
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, RECEIPT_MAC_SALT).extract(sign_priv);
    let mut out = [0u8; 32];
    prk.expand(&[RECEIPT_MAC_INFO], KeyLen32)
        .ok()?
        .fill(&mut out)
        .ok()?;
    Some(out)
}

/// Sync the process-wide receipt MAC keyring from the unlocked E2EE `KeyStore`.
/// Calling with `None` (locked / not set up / signed out) zeroizes and clears all keys.
pub fn sync_keyring(own_uid: i64, current_key_id: u32, identities: Option<&[IdentityKeys]>) {
    let next = identities.filter(|_| own_uid > 0).map(|list| {
        let keys = list
            .iter()
            .filter_map(|id| derive_mac_key(&id.sign_priv).map(|raw| MacKeyEntry { key_id: id.key_id, raw }))
            .collect::<Vec<_>>();
        ReceiptKeyring { own_uid, current_key_id, keys }
    });
    if let Ok(mut guard) = KEYRING.write() {
        *guard = next.filter(|kr| !kr.keys.is_empty());
    }
}

/// Zeroize and clear the receipt MAC keyring (called on E2EE lock, reset, or logout).
pub fn clear_keyring() {
    if let Ok(mut guard) = KEYRING.write() {
        *guard = None;
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

fn format_bytes_short(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}

fn normalized_items(is_folder: bool, file_count: u32, preview_items: &[TransferItemSummary]) -> Vec<P2pReceiptItem> {
    if is_folder || file_count > 1 {
        preview_items
            .iter()
            .filter(|i| !i.is_dir)
            .take(MAX_RECEIPT_ITEMS)
            .map(|i| P2pReceiptItem {
                name: truncate_chars(&i.rel_path, MAX_ITEM_NAME_CHARS),
                size: i.size_bytes,
            })
            .collect()
    } else {
        Vec::new()
    }
}

fn normalized_name(name: &str) -> String {
    truncate_chars(&super::manifest::sanitize_segment(name), MAX_NAME_CHARS)
}

fn put_len_prefixed(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    out.extend_from_slice(bytes);
}

/// Length-prefixed canonical input authenticated by `sender_tag` / `receiver_tag`.
/// Includes every shared transfer fact both sides agree on identically; excludes
/// local-only / clock-skew fields (`started_at`, `finished_at`, `path`, `reason`,
/// mid-stream `transferred_bytes`).
fn canonical_mac_input(
    role: ReceiptRole,
    sender_uid: i64,
    recipient_uid: i64,
    id: &str,
    outcome: P2pReceiptOutcome,
    name: &str,
    is_folder: bool,
    file_count: u32,
    total_bytes: u64,
    items: &[P2pReceiptItem],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128 + name.len() + items.len() * 32);
    put_len_prefixed(&mut out, RECEIPT_CANONICAL_DOMAIN);
    out.push(role as u8);
    out.extend_from_slice(&sender_uid.to_be_bytes());
    out.extend_from_slice(&recipient_uid.to_be_bytes());
    put_len_prefixed(&mut out, id.as_bytes());
    out.push(outcome.tag_byte());
    put_len_prefixed(&mut out, name.as_bytes());
    out.push(u8::from(is_folder));
    out.extend_from_slice(&file_count.to_be_bytes());
    out.extend_from_slice(&total_bytes.to_be_bytes());
    out.extend_from_slice(&(items.len() as u32).to_be_bytes());
    for item in items {
        put_len_prefixed(&mut out, item.name.as_bytes());
        out.extend_from_slice(&item.size.to_be_bytes());
    }
    out
}

fn compute_tag_with_key(raw_key: &[u8; 32], input: &[u8]) -> [u8; 32] {
    let key = hmac::Key::new(hmac::HMAC_SHA256, raw_key);
    let tag = hmac::sign(&key, input);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}

/// Compute our own 32-byte HMAC tag for a transfer snapshot and specific outcome,
/// using our currently unlocked E2EE identity key. Returns `None` if E2EE is locked/unset.
pub fn compute_own_tag_for_snapshot(
    role: ReceiptRole,
    sender_uid: i64,
    recipient_uid: i64,
    snap: &TransferSnapshot,
    outcome: P2pReceiptOutcome,
) -> Option<[u8; 32]> {
    let name = normalized_name(&snap.display_name);
    let file_count = snap.file_count.max(1);
    let items = normalized_items(snap.is_folder, file_count, &snap.preview_items);
    let input = canonical_mac_input(
        role,
        sender_uid,
        recipient_uid,
        &snap.transfer_id,
        outcome,
        &name,
        snap.is_folder,
        file_count,
        snap.total_bytes,
        &items,
    );
    let guard = KEYRING.read().ok()?;
    let kr = guard.as_ref()?;
    let expected_self = match role {
        ReceiptRole::Sender => sender_uid,
        ReceiptRole::Receiver => recipient_uid,
    };
    if kr.own_uid != expected_self {
        return None;
    }
    let key = kr
        .keys
        .iter()
        .find(|k| k.key_id == kr.current_key_id)
        .or_else(|| kr.keys.last())?;
    Some(compute_tag_with_key(&key.raw, &input))
}

/// Pack `(cancel_tag, fail_tag)` into `Kind::Accept.reason` (`44 + 1 + 44 = 89 B <= 128 B`).
pub fn encode_accept_tags(cancel_tag: &[u8; 32], fail_tag: &[u8; 32]) -> String {
    let a = base64::engine::general_purpose::STANDARD.encode(cancel_tag);
    let b = base64::engine::general_purpose::STANDARD.encode(fail_tag);
    format!("{a}|{b}")
}

/// Unpack `(cancel_tag, fail_tag)` from `Kind::Accept.reason`.
pub fn decode_accept_tags(reason: &str) -> Option<([u8; 32], [u8; 32])> {
    let (a, b) = reason.split_once('|')?;
    let a_bytes = base64::engine::general_purpose::STANDARD.decode(a.trim()).ok()?;
    let b_bytes = base64::engine::general_purpose::STANDARD.decode(b.trim()).ok()?;
    if a_bytes.len() != 32 || b_bytes.len() != 32 {
        return None;
    }
    let mut ta = [0u8; 32];
    let mut tb = [0u8; 32];
    ta.copy_from_slice(&a_bytes);
    tb.copy_from_slice(&b_bytes);
    Some((ta, tb))
}

pub fn encode_tag(tag: &[u8; 32]) -> String {
    base64::engine::general_purpose::STANDARD.encode(tag)
}

/// Constant-time verification of a parsed DM receipt against our local unlocked keyring.
///
/// `msg_sender_uid` is the DM message's authoritative `sender_uid` (stamped by central);
/// `dm_peer_uid` is the other user in this DM conversation.
/// Fails closed (`false`) if E2EE is locked/unset, if our role's tag is missing/malformed,
/// or if any authenticated field was tampered with or replayed from another chat.
pub fn verify_own_receipt(receipt: &P2pTransferReceipt, msg_sender_uid: i64, dm_peer_uid: i64) -> bool {
    if msg_sender_uid <= 0 || dm_peer_uid <= 0 {
        return false;
    }
    let Ok(guard) = KEYRING.read() else { return false };
    let Some(kr) = guard.as_ref() else { return false };
    if kr.own_uid <= 0 || kr.keys.is_empty() {
        return false;
    }
    let (role, sender_uid, recipient_uid, tag_b64) = if msg_sender_uid == kr.own_uid {
        (ReceiptRole::Sender, kr.own_uid, dm_peer_uid, receipt.sender_tag.as_str())
    } else if msg_sender_uid == dm_peer_uid {
        (ReceiptRole::Receiver, dm_peer_uid, kr.own_uid, receipt.receiver_tag.as_str())
    } else {
        return false;
    };
    if tag_b64.is_empty() {
        return false;
    }
    let Ok(tag_bytes) = base64::engine::general_purpose::STANDARD.decode(tag_b64) else {
        return false;
    };
    if tag_bytes.len() != 32 {
        return false;
    }
    let input = canonical_mac_input(
        role,
        sender_uid,
        recipient_uid,
        &receipt.id,
        receipt.outcome,
        &receipt.name,
        receipt.is_folder,
        receipt.file_count,
        receipt.total_bytes,
        &receipt.items,
    );
    kr.keys.iter().any(|entry| {
        let key = hmac::Key::new(hmac::HMAC_SHA256, &entry.raw);
        hmac::verify(&key, &input, &tag_bytes).is_ok()
    })
}

impl P2pTransferReceipt {
    /// Build a dual-authenticated receipt from a terminal [`TransferSnapshot`].
    /// Both `sender_tag` and `receiver_tag` are embedded so each party verifies their
    /// own tag independently.
    pub fn from_snapshot(
        snap: &TransferSnapshot,
        sender_tag: [u8; 32],
        receiver_tag: [u8; 32],
    ) -> Option<Self> {
        let outcome = match snap.state {
            TransferState::Done => P2pReceiptOutcome::Done,
            TransferState::Declined => P2pReceiptOutcome::Declined,
            TransferState::Cancelled => P2pReceiptOutcome::Cancelled,
            TransferState::Failed => P2pReceiptOutcome::Failed,
            _ => return None,
        };
        let file_count = snap.file_count.max(1);
        let items = normalized_items(snap.is_folder, file_count, &snap.preview_items);
        let reason = snap
            .error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| truncate_chars(s, MAX_REASON_CHARS));
        let finished_at = snap.finished_at.unwrap_or(snap.started_at);
        Some(Self {
            id: snap.transfer_id.clone(),
            outcome,
            name: normalized_name(&snap.display_name),
            is_folder: snap.is_folder,
            file_count,
            total_bytes: snap.total_bytes,
            transferred_bytes: if outcome == P2pReceiptOutcome::Done {
                snap.total_bytes
            } else {
                snap.transferred_bytes.min(snap.total_bytes)
            },
            verified: snap.verified,
            path: snap.path_kind.clone(),
            reason,
            started_at: snap.started_at,
            finished_at,
            items,
            sender_tag: encode_tag(&sender_tag),
            receiver_tag: encode_tag(&receiver_tag),
        })
    }

    pub fn encode(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_default();
        format!("{P2P_RECEIPT_PREFIX}{json}")
    }

    pub fn parse(content: &str) -> Option<Self> {
        let rest = content.strip_prefix(P2P_RECEIPT_PREFIX)?;
        let receipt: Self = serde_json::from_str(rest).ok()?;
        if receipt.id.is_empty() || receipt.name.is_empty() {
            return None;
        }
        Some(receipt)
    }

    /// Compact human-readable summary for reply previews, notifications, and fallbacks.
    pub fn summary_line(&self) -> String {
        let size = format_bytes_short(self.total_bytes);
        let detail = if self.is_folder && self.file_count > 1 {
            format!("{} files, {size}", self.file_count)
        } else {
            size
        };
        match self.outcome {
            P2pReceiptOutcome::Done => format!("Sent {} ({detail})", self.name),
            P2pReceiptOutcome::Declined => format!("Declined transfer: {} ({detail})", self.name),
            P2pReceiptOutcome::Cancelled => format!("Cancelled transfer: {} ({detail})", self.name),
            P2pReceiptOutcome::Failed => format!("Failed transfer: {} ({detail})", self.name),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::p2p_transfer::{TransferDirection, TransferItemSummary};

    // Serialize tests that touch the process-global KEYRING.
    static TEST_LOCK: LazyLock<std::sync::Mutex<()>> = LazyLock::new(|| std::sync::Mutex::new(()));

    fn sample(state: TransferState) -> TransferSnapshot {
        TransferSnapshot {
            transfer_id: "tid-42".into(),
            direction: TransferDirection::Send,
            state,
            peer_uid: 99,
            peer_name: "burak".into(),
            display_name: "Session_2026_Stems".into(),
            is_folder: true,
            file_count: 14,
            total_bytes: 5_175_435_264,
            transferred_bytes: 2_500_000_000,
            speed_bps: 0.0,
            eta_s: 0,
            verified: true,
            path_kind: Some("Direct".into()),
            dest_path: None,
            preview_items: vec![
                TransferItemSummary { item_index: 0, rel_path: "mix.wav".into(), size_bytes: 1_500_000_000, is_dir: false },
                TransferItemSummary { item_index: 1, rel_path: "drums.wav".into(), size_bytes: 900_000_000, is_dir: false },
            ],
            error: None,
            started_at: 1_766_660_000_000,
            finished_at: Some(1_766_660_120_000),
            paused_by_peer: false,
            retry_attempt: 0,
            max_retries: 3,
            resumable: false,
        }
    }

    #[test]
    fn dual_hmac_verifies_for_both_parties_and_blocks_forgery_and_tampering() {
        let _g = TEST_LOCK.lock().unwrap();
        let alice_id = IdentityKeys::generate(1).unwrap();
        let bob_id = IdentityKeys::generate(1).unwrap();
        let bob_rotated = IdentityKeys::generate(2).unwrap();
        let snap = sample(TransferState::Done);

        // Bob (uid 99) computes receiver_tag on his side.
        sync_keyring(99, 1, Some(std::slice::from_ref(&bob_id)));
        let rx_tag = compute_own_tag_for_snapshot(ReceiptRole::Receiver, 10, 99, &snap, P2pReceiptOutcome::Done).unwrap();

        // Alice (uid 10) computes sender_tag on her side and builds the persisted receipt.
        sync_keyring(10, 1, Some(std::slice::from_ref(&alice_id)));
        let tx_tag = compute_own_tag_for_snapshot(ReceiptRole::Sender, 10, 99, &snap, P2pReceiptOutcome::Done).unwrap();
        let r = P2pTransferReceipt::from_snapshot(&snap, tx_tag, rx_tag).unwrap();
        let wire = r.encode();
        let parsed = P2pTransferReceipt::parse(&wire).unwrap();

        // Alice verifies her own sender_tag (msg_sender_uid = 10, dm_peer_uid = 99).
        assert!(verify_own_receipt(&parsed, 10, 99));
        // Replay to a different peer fails!
        assert!(!verify_own_receipt(&parsed, 10, 100));

        // Bob verifies his own receiver_tag (even after rotating his E2EE key, since old key stays in KeyStore!).
        sync_keyring(99, 2, Some(&[bob_id.clone(), bob_rotated]));
        assert!(verify_own_receipt(&parsed, 10, 10));

        // Forgery: Alice tries to craft a receipt with a fake receiver_tag or swap sender_tag into receiver_tag.
        let mut forged = parsed.clone();
        forged.receiver_tag = forged.sender_tag.clone();
        assert!(!verify_own_receipt(&forged, 10, 10));

        // Tampering: Alice changes filename, size, outcome, or items after Bob signed.
        let mut tampered_name = parsed.clone();
        tampered_name.name = "fake_invoice.pdf".into();
        assert!(!verify_own_receipt(&tampered_name, 10, 10));

        let mut tampered_outcome = parsed.clone();
        tampered_outcome.outcome = P2pReceiptOutcome::Declined;
        assert!(!verify_own_receipt(&tampered_outcome, 10, 10));

        let mut tampered_items = parsed.clone();
        tampered_items.items[0].name = "evil.exe".into();
        assert!(!verify_own_receipt(&tampered_items, 10, 10));

        // Fail-closed when locked/cleared!
        clear_keyring();
        assert!(!verify_own_receipt(&parsed, 10, 10));
    }

    #[test]
    fn accept_tags_roundtrip_and_fit_within_central_limit() {
        let a = [0x11u8; 32];
        let b = [0x22u8; 32];
        let encoded = encode_accept_tags(&a, &b);
        assert!(encoded.len() <= 128, "accept tags len {} exceeds central 128 B cap", encoded.len());
        assert_eq!(decode_accept_tags(&encoded), Some((a, b)));
        assert_eq!(decode_accept_tags("not|valid"), None);
    }

    #[test]
    fn ignores_non_terminal_and_invalid_strings() {
        assert!(P2pTransferReceipt::from_snapshot(&sample(TransferState::Active), [0; 32], [0; 32]).is_none());
        assert!(P2pTransferReceipt::parse("hello world").is_none());
        assert!(P2pTransferReceipt::parse("__decibell_p2p_receipt_v1__:{bad").is_none());
    }
}
