//! Generic E2EE stream plugin sideband framing and late-joiner snapshot cache.
//!
//! Inner plaintext layout inside `StreamPluginData.sealed_payload`:
//! `[version: u8 = 1][plugin_id_len: u16 LE][plugin_id: UTF-8][body: bytes]`.
//! Keeping `plugin_id` inside the ciphertext prevents community and central
//! servers from observing which game or add-on a streamer is running.
//!
//! Resource invariant: zero background threads and zero timers exist while no
//! snapshot is cached and no viewer has recently joined.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Hard wire cap on `StreamPluginData.sealed_payload` (matches both servers).
pub const MAX_SEALED_PAYLOAD: usize = 16_384;
/// Maximum UTF-8 byte length of a reverse-DNS `plugin_id`.
pub const MAX_PLUGIN_ID_LEN: usize = 64;
/// Maximum opaque plugin payload body size (leaves room for header + E2EE tag).
pub const MAX_BODY_LEN: usize = 16_000;
/// Inner frame format version byte.
pub const FRAME_VERSION: u8 = 1;
/// Coalescing window when one or more watchers join a stream.
pub const LATE_JOINER_DEBOUNCE: Duration = Duration::from_millis(500);
/// Upper bound on distinct plugins with cached late-joiner snapshots.
const MAX_CACHED_PLUGINS: usize = 16;

/// Validates a plugin identifier: 3..=64 ASCII bytes, starting with `[a-z0-9]`,
/// remaining bytes `[a-z0-9._-]`.
pub fn is_valid_plugin_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.len() < 3 || bytes.len() > MAX_PLUGIN_ID_LEN {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..].iter().all(|&b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'_' || b == b'-'
    })
}

/// Encodes `(plugin_id, body)` into the inner plaintext frame placed inside
/// `StreamPluginData.sealed_payload`.
pub fn encode_inner(plugin_id: &str, body: &[u8]) -> Result<Vec<u8>, &'static str> {
    if !is_valid_plugin_id(plugin_id) {
        return Err("invalid plugin_id");
    }
    if body.len() > MAX_BODY_LEN {
        return Err("plugin payload body exceeds 16000 bytes");
    }
    let id_bytes = plugin_id.as_bytes();
    let mut out = Vec::with_capacity(3 + id_bytes.len() + body.len());
    out.push(FRAME_VERSION);
    out.extend_from_slice(&(id_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(id_bytes);
    out.extend_from_slice(body);
    Ok(out)
}

/// Decodes an inner plaintext frame, returning `(plugin_id, body)`.
pub fn decode_inner(plaintext: &[u8]) -> Option<(String, Vec<u8>)> {
    if plaintext.len() < 3 || plaintext[0] != FRAME_VERSION {
        return None;
    }
    let id_len = u16::from_le_bytes([plaintext[1], plaintext[2]]) as usize;
    if id_len == 0 || id_len > MAX_PLUGIN_ID_LEN || plaintext.len() < 3 + id_len {
        return None;
    }
    let id_str = std::str::from_utf8(&plaintext[3..3 + id_len]).ok()?;
    if !is_valid_plugin_id(id_str) {
        return None;
    }
    let body = &plaintext[3 + id_len..];
    if body.len() > MAX_BODY_LEN {
        return None;
    }
    Some((id_str.to_string(), body.to_vec()))
}

struct PluginSidebandState {
    next_seq: AtomicU64,
    snapshots: Mutex<HashMap<String, Vec<u8>>>,
    late_joiner_pending: AtomicBool,
}

impl PluginSidebandState {
    fn new() -> Self {
        Self {
            next_seq: AtomicU64::new(1),
            snapshots: Mutex::new(HashMap::new()),
            late_joiner_pending: AtomicBool::new(false),
        }
    }
}

fn global() -> &'static PluginSidebandState {
    static STATE: OnceLock<PluginSidebandState> = OnceLock::new();
    STATE.get_or_init(PluginSidebandState::new)
}

/// Monotonic per-streamer sequence number (starts at 1).
pub fn next_seq() -> u64 {
    global().next_seq.fetch_add(1, Ordering::Relaxed)
}

/// Cache the latest `is_snapshot = true` payload body for a plugin (bounded to
/// `MAX_CACHED_PLUGINS` entries).
pub fn record_snapshot(plugin_id: String, body: Vec<u8>) {
    if !is_valid_plugin_id(&plugin_id) || body.len() > MAX_BODY_LEN {
        return;
    }
    let mut map = global().snapshots.lock().unwrap_or_else(|e| e.into_inner());
    if !map.contains_key(&plugin_id) && map.len() >= MAX_CACHED_PLUGINS {
        return;
    }
    map.insert(plugin_id, body);
}

/// Drop all cached snapshots (called when stopping a stream, leaving voice, or
/// ending a DM call).
pub fn clear_snapshots() {
    let st = global();
    st.snapshots.lock().unwrap_or_else(|e| e.into_inner()).clear();
    st.late_joiner_pending.store(false, Ordering::Release);
}

/// Snapshot a clone of all currently cached late-joiner payloads.
pub fn take_snapshots() -> Vec<(String, Vec<u8>)> {
    global()
        .snapshots
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Called when a watcher joins our active stream (`STREAM_WATCHER_NOTIFY`).
/// Debounces bursts of simultaneous joins into a single re-broadcast after
/// `LATE_JOINER_DEBOUNCE`.
pub fn on_watcher_joined() {
    let st = global();
    if st
        .snapshots
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_empty()
    {
        return;
    }
    if st
        .late_joiner_pending
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    crate::rt::spawn(async move {
        tokio::time::sleep(LATE_JOINER_DEBOUNCE).await;
        global().late_joiner_pending.store(false, Ordering::Release);
        for (plugin_id, body) in take_snapshots() {
            let _ = crate::api::plugin_sideband::send_stream_plugin_data(plugin_id, body, true).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_id_validation() {
        assert!(is_valid_plugin_id("org.decibell.dota2-tooltips"));
        assert!(is_valid_plugin_id("abc"));
        assert!(is_valid_plugin_id("0_a-b.c"));
        assert!(!is_valid_plugin_id(""));
        assert!(!is_valid_plugin_id("ab"));
        assert!(!is_valid_plugin_id("Org.Upper"));
        assert!(!is_valid_plugin_id("-badstart"));
        assert!(!is_valid_plugin_id(".badstart"));
        assert!(!is_valid_plugin_id("bad/slash"));
        assert!(!is_valid_plugin_id(&"a".repeat(MAX_PLUGIN_ID_LEN + 1)));
    }

    #[test]
    fn inner_frame_round_trip_and_rejects() {
        let id = "org.decibell.dota2-tooltips";
        let body = br#"{"hero":"juggernaut"}"#;
        let encoded = encode_inner(id, body).expect("encode");
        let (dec_id, dec_body) = decode_inner(&encoded).expect("decode");
        assert_eq!(dec_id, id);
        assert_eq!(dec_body, body);

        // Bad version.
        let mut bad_ver = encoded.clone();
        bad_ver[0] = 2;
        assert!(decode_inner(&bad_ver).is_none());

        // Truncated.
        assert!(decode_inner(&[]).is_none());
        assert!(decode_inner(&[FRAME_VERSION, 10, 0, b'a']).is_none());

        // Zero-length id.
        assert!(decode_inner(&[FRAME_VERSION, 0, 0]).is_none());

        // Invalid id bytes.
        let mut bad_id = vec![FRAME_VERSION, 3, 0];
        bad_id.extend_from_slice(b"BAD");
        assert!(decode_inner(&bad_id).is_none());

        // Oversize body.
        assert!(encode_inner(id, &vec![0u8; MAX_BODY_LEN + 1]).is_err());
        let mut oversized = encode_inner(id, &[]).unwrap();
        oversized.resize(oversized.len() + MAX_BODY_LEN + 1, 0);
        assert!(decode_inner(&oversized).is_none());
    }

    #[test]
    fn snapshot_cache_record_and_clear() {
        clear_snapshots();
        assert!(take_snapshots().is_empty());
        record_snapshot("org.decibell.test-a".into(), b"snap-1".to_vec());
        record_snapshot("org.decibell.test-a".into(), b"snap-2".to_vec());
        let snaps = take_snapshots();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].0, "org.decibell.test-a");
        assert_eq!(snaps[0].1, b"snap-2");
        clear_snapshots();
        assert!(take_snapshots().is_empty());
    }
}
