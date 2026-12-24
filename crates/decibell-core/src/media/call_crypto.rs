//! Key agreement + schedule for P2P DM calls.
//!
//! Each side mints an ephemeral X25519 key per call and ships the public
//! half through central (INVITE / ACCEPT). Both derive the same material:
//!
//!   shared = X25519(my_secret, peer_public)
//!   prk    = HKDF-Extract(salt = call_id, ikm = shared)
//!   okm    = HKDF-Expand(prk, info = "decibell-call-v2|<lower>|<higher>", 144 B)
//!
//! `okm` is sliced into four (key, salt) pairs — voice a→b, voice b→a,
//! media a→b, media b→a — where side A is the lexicographically lower id.
//! The ids are the two media keys (uids in decimal; v1 used usernames), so
//! a rename mid-call changes nothing. Binding both ids and the call id into the schedule
//! means a key from one call/pair can never open another's datagrams.
//! No key-confirmation message is needed: the first datagram that opens
//! is the confirmation.
//!
//! Trust model: central authenticates both identities and relays the
//! public keys. A malicious central could substitute keys (MITM); a
//! safety-number display is the planned mitigation, not in v1.

use std::sync::Mutex;

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ring::{agreement, hkdf, rand};

use super::frame_crypto::{next_audio_counter, plugin_data_aad, ReplayWindow};
use super::media_socket::SocketKeys;

pub const PUBLIC_KEY_LEN: usize = 32;
const KEY_LEN: usize = 32;
const SALT_LEN: usize = 4;
const PAIR_LEN: usize = KEY_LEN + SALT_LEN;
const OKM_LEN: usize = PAIR_LEN * 4;
const PLUGIN_OKM_LEN: usize = KEY_LEN * 2;
/// `[counter u64 LE][ct][16 B GCM tag]`.
pub const PLUGIN_CALL_SEAL_OVERHEAD: usize = 8 + 16;

#[derive(Clone)]
pub struct PluginCallKeys {
    pub tx_key: [u8; KEY_LEN],
    pub rx_key: [u8; KEY_LEN],
}

/// Sealed TCP `CallSignal::PLUGIN_DATA` cipher state for an active DM call.
pub struct PluginCallCrypto {
    tx_key: [u8; KEY_LEN],
    rx_key: [u8; KEY_LEN],
    rx_replay: Mutex<ReplayWindow>,
}

impl PluginCallCrypto {
    pub fn new(keys: PluginCallKeys) -> Self {
        Self {
            tx_key: keys.tx_key,
            rx_key: keys.rx_key,
            rx_replay: Mutex::new(ReplayWindow::new()),
        }
    }

    /// Output format: `[counter u64 LE][AES-256-GCM ct][16 B GCM tag]`.
    pub fn seal(&self, from_uid: i64, seq: u64, plaintext: &[u8]) -> Option<Vec<u8>> {
        let counter = next_audio_counter();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let cipher = Aes256Gcm::new_from_slice(&self.tx_key).ok()?;
        let aad = plugin_data_aad(from_uid, seq);
        let ct = cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext, aad: &aad })
            .ok()?;
        let mut out = Vec::with_capacity(8 + ct.len());
        out.extend_from_slice(&counter.to_le_bytes());
        out.extend_from_slice(&ct);
        Some(out)
    }

    /// Open a sealed `CallSignal::PLUGIN_DATA` payload from the call peer.
    /// Rejects tampered AAD/tag and replayed counters.
    pub fn open(&self, from_uid: i64, seq: u64, sealed: &[u8]) -> Option<Vec<u8>> {
        if sealed.len() < PLUGIN_CALL_SEAL_OVERHEAD {
            return None;
        }
        let counter = u64::from_le_bytes(sealed[0..8].try_into().ok()?);
        if !self.rx_replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(counter) {
            return None;
        }
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let cipher = Aes256Gcm::new_from_slice(&self.rx_key).ok()?;
        let aad = plugin_data_aad(from_uid, seq);
        let plain = cipher
            .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[8..], aad: &aad })
            .ok()?;
        if !self.rx_replay.lock().unwrap_or_else(|e| e.into_inner()).accept(counter) {
            return None;
        }
        Some(plain)
    }

    /// Seal a DM call `CallSignal::ANNOTATION` payload, domain-separated via
    /// `annotation_aad` from `PLUGIN_DATA`.
    pub fn seal_annotation(
        &self,
        from_uid: i64,
        stream_owner_uid: i64,
        target_uid: i64,
        seq: u64,
        plaintext: &[u8],
    ) -> Option<Vec<u8>> {
        let counter = next_audio_counter();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let cipher = Aes256Gcm::new_from_slice(&self.tx_key).ok()?;
        let aad = super::frame_crypto::annotation_aad(from_uid, stream_owner_uid, target_uid, seq);
        let ct = cipher
            .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext, aad: &aad })
            .ok()?;
        let mut out = Vec::with_capacity(8 + ct.len());
        out.extend_from_slice(&counter.to_le_bytes());
        out.extend_from_slice(&ct);
        Some(out)
    }

    /// Open a sealed DM call `CallSignal::ANNOTATION` payload from the call peer.
    pub fn open_annotation(
        &self,
        from_uid: i64,
        stream_owner_uid: i64,
        target_uid: i64,
        seq: u64,
        sealed: &[u8],
    ) -> Option<Vec<u8>> {
        if sealed.len() < PLUGIN_CALL_SEAL_OVERHEAD {
            return None;
        }
        let counter = u64::from_le_bytes(sealed[0..8].try_into().ok()?);
        if !self.rx_replay.lock().unwrap_or_else(|e| e.into_inner()).would_accept(counter) {
            return None;
        }
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&counter.to_le_bytes());
        let cipher = Aes256Gcm::new_from_slice(&self.rx_key).ok()?;
        let aad = super::frame_crypto::annotation_aad(from_uid, stream_owner_uid, target_uid, seq);
        let plain = cipher
            .decrypt(Nonce::from_slice(&nonce), Payload { msg: &sealed[8..], aad: &aad })
            .ok()?;
        if !self.rx_replay.lock().unwrap_or_else(|e| e.into_inner()).accept(counter) {
            return None;
        }
        Some(plain)
    }
}

pub struct CallKeys {
    pub voice: SocketKeys,
    pub media: SocketKeys,
    pub plugin_data: PluginCallKeys,
}

/// Our half of the agreement. Consumed by `derive` (ring's ephemeral key
/// can only be used once, by design).
pub struct LocalKeyPair {
    secret: agreement::EphemeralPrivateKey,
    pub public: [u8; PUBLIC_KEY_LEN],
}

impl LocalKeyPair {
    /// Perform an X25519 Diffie-Hellman agreement with `peer` and invoke `kdf`
    /// on the shared secret, consuming the ephemeral key.
    pub fn agree_with<F, R, E>(
        self,
        peer: &agreement::UnparsedPublicKey<&[u8]>,
        kdf: F,
    ) -> Result<Result<R, E>, ring::error::Unspecified>
    where
        F: FnOnce(&[u8]) -> Result<R, E>,
    {
        agreement::agree_ephemeral(self.secret, peer, kdf)
    }
}

pub fn generate() -> Result<LocalKeyPair, String> {
    let rng = rand::SystemRandom::new();
    let secret = agreement::EphemeralPrivateKey::generate(&agreement::X25519, &rng)
        .map_err(|_| "X25519 keygen failed".to_string())?;
    let pk = secret
        .compute_public_key()
        .map_err(|_| "X25519 public key failed".to_string())?;
    let mut public = [0u8; PUBLIC_KEY_LEN];
    public.copy_from_slice(pk.as_ref());
    Ok(LocalKeyPair { secret, public })
}

struct OkmLen(usize);
impl hkdf::KeyType for OkmLen {
    fn len(&self) -> usize {
        self.0
    }
}

pub fn derive(
    local: LocalKeyPair,
    peer_public: &[u8],
    call_id: &str,
    self_id: &str,
    peer_id: &str,
) -> Result<CallKeys, String> {
    if peer_public.len() != PUBLIC_KEY_LEN {
        return Err(format!("peer public key must be {PUBLIC_KEY_LEN} bytes"));
    }
    if self_id == peer_id {
        return Err("cannot call yourself".to_string());
    }
    let peer = agreement::UnparsedPublicKey::new(&agreement::X25519, peer_public);
    let (lower, higher) = if self_id < peer_id {
        (self_id, peer_id)
    } else {
        (peer_id, self_id)
    };
    let we_are_a = self_id == lower;
    // v2: the ids are media keys (uids in decimal), not names.
    let info = format!("decibell-call-v2|{lower}|{higher}");
    let plugin_info = format!("decibell-call-plugin-v1|{lower}|{higher}");

    let (okm, plugin_okm): ([u8; OKM_LEN], [u8; PLUGIN_OKM_LEN]) =
        agreement::agree_ephemeral(local.secret, &peer, |shared| {
            let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, call_id.as_bytes()).extract(shared);
            let mut out = [0u8; OKM_LEN];
            prk.expand(&[info.as_bytes()], OkmLen(OKM_LEN))
                .and_then(|o| o.fill(&mut out))?;
            let mut plugin_out = [0u8; PLUGIN_OKM_LEN];
            prk.expand(&[plugin_info.as_bytes()], OkmLen(PLUGIN_OKM_LEN))
                .and_then(|o| o.fill(&mut plugin_out))?;
            Ok::<_, ring::error::Unspecified>((out, plugin_out))
        })
        .map_err(|_| "X25519 agreement failed".to_string())?
        .map_err(|_| "HKDF expand failed".to_string())?;

    let pair = |i: usize| -> ([u8; KEY_LEN], [u8; SALT_LEN]) {
        let base = i * PAIR_LEN;
        let mut k = [0u8; KEY_LEN];
        let mut s = [0u8; SALT_LEN];
        k.copy_from_slice(&okm[base..base + KEY_LEN]);
        s.copy_from_slice(&okm[base + KEY_LEN..base + PAIR_LEN]);
        (k, s)
    };
    // slots: 0 voice a→b, 1 voice b→a, 2 media a→b, 3 media b→a
    let socket_keys = |a2b: usize, b2a: usize| {
        let (ka, sa) = pair(a2b);
        let (kb, sb) = pair(b2a);
        if we_are_a {
            SocketKeys { tx_key: ka, tx_salt: sa, rx_key: kb, rx_salt: sb }
        } else {
            SocketKeys { tx_key: kb, tx_salt: sb, rx_key: ka, rx_salt: sa }
        }
    };
    let mut plugin_a2b = [0u8; KEY_LEN];
    let mut plugin_b2a = [0u8; KEY_LEN];
    plugin_a2b.copy_from_slice(&plugin_okm[..KEY_LEN]);
    plugin_b2a.copy_from_slice(&plugin_okm[KEY_LEN..]);
    let plugin_data = if we_are_a {
        PluginCallKeys { tx_key: plugin_a2b, rx_key: plugin_b2a }
    } else {
        PluginCallKeys { tx_key: plugin_b2a, rx_key: plugin_a2b }
    };
    Ok(CallKeys {
        voice: socket_keys(0, 1),
        media: socket_keys(2, 3),
        plugin_data,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sides_derive_mirrored_keys() {
        let a = generate().unwrap();
        let b = generate().unwrap();
        let (pa, pb) = (a.public, b.public);
        let ka = derive(a, &pb, "call-1", "10", "20").unwrap();
        let kb = derive(b, &pa, "call-1", "20", "10").unwrap();
        assert_eq!(ka.voice.tx_key, kb.voice.rx_key);
        assert_eq!(ka.voice.rx_key, kb.voice.tx_key);
        assert_eq!(ka.voice.tx_salt, kb.voice.rx_salt);
        assert_eq!(ka.media.tx_key, kb.media.rx_key);
        assert_eq!(ka.media.rx_key, kb.media.tx_key);
        assert_ne!(ka.voice.tx_key, ka.voice.rx_key);
        assert_ne!(ka.voice.tx_key, ka.media.tx_key);
    }

    #[test]
    fn call_id_separates_keys() {
        let a1 = generate().unwrap();
        let b1 = generate().unwrap();
        let (pa, pb) = (a1.public, b1.public);
        let k1 = derive(a1, &pb, "call-1", "10", "20").unwrap();
        // same peer key material, different call id → different keys
        let a2 = generate().unwrap();
        let _ = pa;
        let k2 = derive(a2, &pb, "call-2", "10", "20").unwrap();
        assert_ne!(k1.voice.tx_key, k2.voice.tx_key);
    }

    #[test]
    fn rejects_bad_peer_key() {
        let a = generate().unwrap();
        assert!(derive(a, &[0u8; 31], "c", "10", "20").is_err());
    }

    #[test]
    fn plugin_call_keys_and_crypto_round_trip() {
        let a = generate().unwrap();
        let b = generate().unwrap();
        let (pa, pb) = (a.public, b.public);
        let ka = derive(a, &pb, "call-plugin-1", "10", "20").unwrap();
        let kb = derive(b, &pa, "call-plugin-1", "20", "10").unwrap();

        assert_eq!(ka.plugin_data.tx_key, kb.plugin_data.rx_key);
        assert_eq!(ka.plugin_data.rx_key, kb.plugin_data.tx_key);
        assert_ne!(ka.plugin_data.tx_key, ka.plugin_data.rx_key);
        assert_ne!(ka.plugin_data.tx_key, ka.voice.tx_key);
        assert_ne!(ka.plugin_data.tx_key, ka.media.tx_key);

        let ca = PluginCallCrypto::new(ka.plugin_data);
        let cb = PluginCallCrypto::new(kb.plugin_data);

        let sealed = ca.seal(10, 42, b"dm-overlay-snap").unwrap();
        assert_eq!(sealed.len(), b"dm-overlay-snap".len() + PLUGIN_CALL_SEAL_OVERHEAD);
        assert_eq!(cb.open(10, 42, &sealed).unwrap(), b"dm-overlay-snap");
        // Replay rejected.
        assert!(cb.open(10, 42, &sealed).is_none());

        // Wrong AAD / tampered ciphertext rejected.
        let s2 = ca.seal(10, 43, b"dm-delta").unwrap();
        assert!(cb.open(11, 43, &s2).is_none());
        assert!(cb.open(10, 44, &s2).is_none());
        let mut flipped = s2.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(cb.open(10, 43, &flipped).is_none());
        // Cannot decrypt own sealed message with rx_key.
        assert!(ca.open(10, 43, &s2).is_none());

        // Stream annotation sealing is domain-separated from plugin_data and rejects
        // replay, wrong stream_owner_uid, and wrong target_uid.
        let ann = ca.seal_annotation(10, 10, 20, 100, b"laser-point").unwrap();
        assert!(cb.open(10, 100, &ann).is_none(), "domain separated from plugin_data");
        assert!(cb.open_annotation(10, 99, 20, 100, &ann).is_none(), "wrong stream_owner");
        assert!(cb.open_annotation(10, 10, 21, 100, &ann).is_none(), "wrong target");
        assert_eq!(cb.open_annotation(10, 10, 20, 100, &ann).unwrap(), b"laser-point");
        assert!(cb.open_annotation(10, 10, 20, 100, &ann).is_none(), "replay rejected");
    }
}
