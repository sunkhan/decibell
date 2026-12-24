//! Cryptographic authentication & key derivation for Direct P2P file transfers.
//!
//! Each handshake (initial OFFER/ACCEPT and every RESUME/RESUME_ACCEPT epoch)
//! mints a fresh ephemeral X25519 keypair and signs the public key with the
//! account's Ed25519 E2EE identity:
//!
//!   sig = Ed25519(sign_priv,
//!     "decibell-p2p-xfer-v1" ‖ 0 ‖ transfer_id ‖ 0 ‖ resume_epoch_le32
//!     ‖ from_uid_le64 ‖ to_uid_le64 ‖ pub_key)
//!
//! Both ends then derive directional AES-256-GCM socket keys via HKDF-SHA256:
//!
//!   shared = X25519(local_secret, peer_public)
//!   prk    = HKDF-Extract(salt = transfer_id, ikm = shared)
//!   okm    = HKDF-Expand(prk, info = "decibell-p2p-xfer-v1|<lower>|<higher>|<epoch>", 72 B)
//!
//! Every resume epoch uses a fresh ephemeral keypair AND binds `resume_epoch`
//! into both the Ed25519 signature and the HKDF info string, guaranteeing fresh
//! keys and zero AEAD nonce reuse.

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use ring::{agreement, hkdf};

use crate::e2ee::identity::{IdentityKeys, KEY_LEN as ID_KEY_LEN, SIG_LEN};
use crate::media::call_crypto::{LocalKeyPair, PUBLIC_KEY_LEN};
use crate::media::media_socket::SocketKeys;

const AUTH_DOMAIN: &[u8] = b"decibell-p2p-xfer-v1";
const KEY_LEN: usize = 32;
const SALT_LEN: usize = 4;
const PAIR_LEN: usize = KEY_LEN + SALT_LEN;
const OKM_LEN: usize = PAIR_LEN * 2;

fn auth_message(
    transfer_id: &str,
    resume_epoch: u32,
    from_uid: i64,
    to_uid: i64,
    pub_key: &[u8],
) -> Vec<u8> {
    let mut m = Vec::with_capacity(AUTH_DOMAIN.len() + transfer_id.len() + 22 + pub_key.len());
    m.extend_from_slice(AUTH_DOMAIN);
    m.push(0);
    m.extend_from_slice(transfer_id.as_bytes());
    m.push(0);
    m.extend_from_slice(&resume_epoch.to_le_bytes());
    m.extend_from_slice(&from_uid.to_le_bytes());
    m.extend_from_slice(&to_uid.to_le_bytes());
    m.extend_from_slice(pub_key);
    m
}

/// Sign our ephemeral P2P transfer public key with our Ed25519 identity.
pub fn sign_ephemeral(
    identity: &IdentityKeys,
    transfer_id: &str,
    resume_epoch: u32,
    from_uid: i64,
    to_uid: i64,
    pub_key: &[u8],
) -> Result<[u8; SIG_LEN], String> {
    if identity.sign_priv.len() != ID_KEY_LEN {
        return Err("corrupt signing key".into());
    }
    if transfer_id.is_empty() || from_uid <= 0 || to_uid <= 0 || pub_key.len() != PUBLIC_KEY_LEN {
        return Err("invalid transfer key-signing parameters".into());
    }
    let mut seed = [0u8; ID_KEY_LEN];
    seed.copy_from_slice(&identity.sign_priv);
    let sk = SigningKey::from_bytes(&seed);
    let sig: Signature = sk.sign(&auth_message(transfer_id, resume_epoch, from_uid, to_uid, pub_key));
    Ok(sig.to_bytes())
}

/// Verify the peer's Ed25519 signature over their ephemeral transfer public key.
pub fn verify_ephemeral(
    sign_pub: &[u8],
    transfer_id: &str,
    resume_epoch: u32,
    from_uid: i64,
    to_uid: i64,
    pub_key: &[u8],
    sig: &[u8],
) -> bool {
    if sign_pub.len() != ID_KEY_LEN
        || sig.len() != SIG_LEN
        || pub_key.len() != PUBLIC_KEY_LEN
        || transfer_id.is_empty()
        || from_uid <= 0
        || to_uid <= 0
    {
        return false;
    }
    let mut pk = [0u8; ID_KEY_LEN];
    pk.copy_from_slice(sign_pub);
    let Ok(vk) = VerifyingKey::from_bytes(&pk) else {
        return false;
    };
    let mut s = [0u8; SIG_LEN];
    s.copy_from_slice(sig);
    vk.verify(
        &auth_message(transfer_id, resume_epoch, from_uid, to_uid, pub_key),
        &Signature::from_bytes(&s),
    )
    .is_ok()
}

struct OkmLen(usize);
impl hkdf::KeyType for OkmLen {
    fn len(&self) -> usize {
        self.0
    }
}

/// Derive mirrored per-direction `SocketKeys` for one P2P transfer socket.
pub fn derive_socket_keys(
    local: LocalKeyPair,
    peer_public: &[u8],
    transfer_id: &str,
    resume_epoch: u32,
    self_uid: i64,
    peer_uid: i64,
) -> Result<SocketKeys, String> {
    if peer_public.len() != PUBLIC_KEY_LEN {
        return Err(format!("peer public key must be {PUBLIC_KEY_LEN} bytes"));
    }
    if self_uid <= 0 || peer_uid <= 0 || self_uid == peer_uid {
        return Err("invalid peer uids for transfer key derivation".into());
    }
    let self_s = self_uid.to_string();
    let peer_s = peer_uid.to_string();
    let (lower, higher) = if self_s < peer_s {
        (self_s.as_str(), peer_s.as_str())
    } else {
        (peer_s.as_str(), self_s.as_str())
    };
    let we_are_a = self_s.as_str() == lower;
    let info = format!("decibell-p2p-xfer-v1|{lower}|{higher}|{resume_epoch}");

    let peer = agreement::UnparsedPublicKey::new(&agreement::X25519, peer_public);
    let okm: [u8; OKM_LEN] = local
        .agree_with(&peer, |shared| {
            let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, transfer_id.as_bytes()).extract(shared);
            let mut out = [0u8; OKM_LEN];
            prk.expand(&[info.as_bytes()], OkmLen(OKM_LEN))
                .and_then(|o| o.fill(&mut out))?;
            Ok::<_, ring::error::Unspecified>(out)
        })
        .map_err(|_| "X25519 agreement failed".to_string())?
        .map_err(|_| "HKDF expand failed".to_string())?;

    let mut ka = [0u8; KEY_LEN];
    let mut sa = [0u8; SALT_LEN];
    let mut kb = [0u8; KEY_LEN];
    let mut sb = [0u8; SALT_LEN];
    ka.copy_from_slice(&okm[0..KEY_LEN]);
    sa.copy_from_slice(&okm[KEY_LEN..PAIR_LEN]);
    kb.copy_from_slice(&okm[PAIR_LEN..PAIR_LEN + KEY_LEN]);
    sb.copy_from_slice(&okm[PAIR_LEN + KEY_LEN..OKM_LEN]);

    Ok(if we_are_a {
        SocketKeys { tx_key: ka, tx_salt: sa, rx_key: kb, rx_salt: sb }
    } else {
        SocketKeys { tx_key: kb, tx_salt: sb, rx_key: ka, rx_salt: sa }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::call_crypto;

    #[test]
    fn signature_binds_all_fields() {
        let id = IdentityKeys::generate(1).unwrap();
        let pk = id.sign_public().unwrap();
        let eph = [0x42u8; 32];
        let sig = sign_ephemeral(&id, "xfer-1", 0, 10, 20, &eph).unwrap();
        assert!(verify_ephemeral(&pk, "xfer-1", 0, 10, 20, &eph, &sig));
        assert!(!verify_ephemeral(&pk, "xfer-2", 0, 10, 20, &eph, &sig));
        assert!(!verify_ephemeral(&pk, "xfer-1", 1, 10, 20, &eph, &sig));
        assert!(!verify_ephemeral(&pk, "xfer-1", 0, 20, 10, &eph, &sig));
        assert!(!verify_ephemeral(&pk, "xfer-1", 0, 10, 20, &[0x43u8; 32], &sig));
    }

    #[test]
    fn mirrored_keys_differ_by_epoch() {
        let a0 = call_crypto::generate().unwrap();
        let b0 = call_crypto::generate().unwrap();
        let a0_pub = a0.public;
        let b0_pub = b0.public;
        let ka = derive_socket_keys(a0, &b0_pub, "xfer-9", 0, 100, 200).unwrap();
        let kb = derive_socket_keys(b0, &a0_pub, "xfer-9", 0, 200, 100).unwrap();
        assert_eq!(ka.tx_key, kb.rx_key);
        assert_eq!(ka.tx_salt, kb.rx_salt);
        assert_eq!(ka.rx_key, kb.tx_key);
        assert_eq!(ka.rx_salt, kb.tx_salt);

        let a1 = call_crypto::generate().unwrap();
        let b1 = call_crypto::generate().unwrap();
        let b1_pub = b1.public;
        let ka1 = derive_socket_keys(a1, &b1_pub, "xfer-9", 1, 100, 200).unwrap();
        assert_ne!(ka.tx_key, ka1.tx_key);
    }
}
