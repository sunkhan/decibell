//! Self-escrow sealing for server-side clip MLS epoch keys.
//!
//! When a user clicks "Clip" on a community server, the server freezes raw
//! MLS-encrypted UDP datagrams into a `.dcdvr` file. To let the clipper (and
//! any of their own synced devices) decrypt that `.dcdvr` days later without
//! ever revealing any MLS key to the community server, the client seals its
//! rolling `ClipEpochArchive` (`[(epoch_u32, exporter_32B)]`) to its own
//! long-term X25519 E2EE identity key:
//!
//!   Format `DCCK1`:
//!     [magic: 5B "DCCK1"][key_id: u32 LE][ephem_pub: 32B][nonce: 12B][AES-256-GCM ct + 16B tag]
//!   Plaintext:
//!     [count: u16 LE] followed by `count` records of [epoch: u32 LE][exporter: 32B]
//!   AAD:
//!     magic || key_id || ephem_pub
//!   Key derivation:
//!     HKDF-SHA256(ikm = X25519(ephem, static_dh), info = "decibell-clip-keys-v1")

use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use ring::hkdf;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use super::identity::{random_bytes, IdentityKeys, KEY_LEN};
use super::keystore::KeyStore;

const MAGIC: &[u8; 5] = b"DCCK1";
const HKDF_INFO: &[u8] = b"decibell-clip-keys-v1";
const HEADER_LEN: usize = 5 + 4 + KEY_LEN + 12; // 53 bytes
const MAX_EPOCHS: usize = 128;

struct Len32;
impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

fn derive_key(shared: &[u8; 32]) -> Result<Zeroizing<[u8; 32]>, String> {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, MAGIC);
    let prk = salt.extract(shared);
    let mut out = Zeroizing::new([0u8; 32]);
    prk.expand(&[HKDF_INFO], Len32)
        .and_then(|o| o.fill(&mut *out))
        .map_err(|_| "HKDF expansion failed for clip keys".to_string())?;
    Ok(out)
}

fn build_aad(key_id: u32, ephem_pub: &[u8; KEY_LEN]) -> [u8; 5 + 4 + KEY_LEN] {
    let mut aad = [0u8; 5 + 4 + KEY_LEN];
    aad[0..5].copy_from_slice(MAGIC);
    aad[5..9].copy_from_slice(&key_id.to_le_bytes());
    aad[9..41].copy_from_slice(ephem_pub);
    aad
}

/// Seal a slice of `(epoch, 32-byte MLS exporter)` pairs to `own_identity`'s
/// X25519 public key so only this user's own E2EE devices can unseal them.
pub fn seal_clip_keys(
    own_identity: &IdentityKeys,
    epochs: &[(u32, [u8; 32])],
) -> Result<Vec<u8>, String> {
    if epochs.is_empty() {
        return Err("No MLS voice epoch keys available to escrow.".into());
    }
    if epochs.len() > MAX_EPOCHS {
        return Err("Too many MLS epochs in clip archive.".into());
    }

    let own_pub = PublicKey::from(own_identity.dh_public()?);
    let ephem_raw: [u8; KEY_LEN] = random_bytes()?;
    let ephem_secret = StaticSecret::from(ephem_raw);
    let ephem_pub = PublicKey::from(&ephem_secret).to_bytes();
    let shared = Zeroizing::new(ephem_secret.diffie_hellman(&own_pub).to_bytes());
    let aes_key = derive_key(&shared)?;

    let mut plain = Zeroizing::new(Vec::with_capacity(2 + epochs.len() * 36));
    plain.extend_from_slice(&(epochs.len() as u16).to_le_bytes());
    for (epoch, exporter) in epochs {
        plain.extend_from_slice(&epoch.to_le_bytes());
        plain.extend_from_slice(exporter);
    }

    let nonce_bytes: [u8; 12] = random_bytes()?;
    let aad = build_aad(own_identity.key_id, &ephem_pub);
    let cipher = Aes256Gcm::new_from_slice(&*aes_key)
        .map_err(|_| "Failed to initialize AES-256-GCM".to_string())?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload { msg: &plain, aad: &aad },
        )
        .map_err(|_| "Failed to seal clip keys".to_string())?;

    let mut out = Vec::with_capacity(HEADER_LEN + ct.len());
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&own_identity.key_id.to_le_bytes());
    out.extend_from_slice(&ephem_pub);
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Unseal a `DCCK1` clip key escrow blob using the matching `IdentityKeys`
/// generation from our local `KeyStore`.
pub fn open_clip_keys(
    store: &KeyStore,
    blob: &[u8],
) -> Result<Vec<(u32, Zeroizing<[u8; 32]>)>, String> {
    if blob.len() < HEADER_LEN + 16 {
        return Err("Clip key escrow blob is truncated.".into());
    }
    if &blob[0..5] != MAGIC {
        return Err("Unsupported clip key escrow format.".into());
    }
    let key_id = u32::from_le_bytes(blob[5..9].try_into().unwrap());
    let mut ephem_pub = [0u8; KEY_LEN];
    ephem_pub.copy_from_slice(&blob[9..41]);
    let nonce_bytes = &blob[41..53];
    let ct = &blob[53..];

    // Match by key_id first (supports historical keys after rotation); fall back
    // to current key if key_id == 0 (unassigned local-only test key).
    let identity = store
        .keys
        .iter()
        .find(|k| k.key_id == key_id)
        .or_else(|| if key_id == 0 { store.current() } else { None })
        .ok_or_else(|| {
            format!(
                "Cannot decrypt clip: E2EE identity key generation #{key_id} is not in your local key store."
            )
        })?;

    let own_secret = identity.dh_secret()?;
    let shared = Zeroizing::new(own_secret.diffie_hellman(&PublicKey::from(ephem_pub)).to_bytes());
    let aes_key = derive_key(&shared)?;
    let aad = build_aad(key_id, &ephem_pub);
    let cipher = Aes256Gcm::new_from_slice(&*aes_key)
        .map_err(|_| "Failed to initialize AES-256-GCM".to_string())?;
    let plain = Zeroizing::new(
        cipher
            .decrypt(Nonce::from_slice(nonce_bytes), Payload { msg: ct, aad: &aad })
            .map_err(|_| "Failed to decrypt clip keys (wrong identity or corrupted blob).".to_string())?,
    );

    if plain.len() < 2 {
        return Err("Clip key escrow payload is empty.".into());
    }
    let count = u16::from_le_bytes([plain[0], plain[1]]) as usize;
    if count == 0 || count > MAX_EPOCHS || plain.len() != 2 + count * 36 {
        return Err("Malformed clip key escrow payload.".into());
    }

    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let off = 2 + i * 36;
        let epoch = u32::from_le_bytes(plain[off..off + 4].try_into().unwrap());
        let mut exporter = Zeroizing::new([0u8; 32]);
        exporter.copy_from_slice(&plain[off + 4..off + 36]);
        out.push((epoch, exporter));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn seal_and_open_clip_keys_roundtrip_and_rejects_wrong_identity() {
        let mut id1 = IdentityKeys::generate(1_700_000_000).unwrap();
        id1.key_id = 7;
        let mut id2 = IdentityKeys::generate(1_700_000_100).unwrap();
        id2.key_id = 8;

        let epochs = vec![(12u32, [0xAAu8; 32]), (13u32, [0x55u8; 32])];
        let sealed = seal_clip_keys(&id1, &epochs).unwrap();

        // Store containing both rotated generations still opens generation #7.
        let store = KeyStore {
            version: 2,
            current_key_id: 8,
            keys: vec![id1.clone(), id2.clone()],
            peers: HashMap::new(),
            legacy_peers: HashMap::new(),
        };
        let opened = open_clip_keys(&store, &sealed).unwrap();
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[0].0, 12);
        assert_eq!(*opened[0].1, [0xAAu8; 32]);
        assert_eq!(opened[1].0, 13);
        assert_eq!(*opened[1].1, [0x55u8; 32]);

        // Another user's store cannot decrypt it.
        let mut other = IdentityKeys::generate(1_700_000_200).unwrap();
        other.key_id = 7;
        let other_store = KeyStore {
            version: 2,
            current_key_id: 7,
            keys: vec![other],
            peers: HashMap::new(),
            legacy_peers: HashMap::new(),
        };
        assert!(open_clip_keys(&other_store, &sealed).is_err());
    }
}
