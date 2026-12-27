//! Ephemeral ECDH (secp256k1) used by the stream handshake.
//!
//! The client sends its uncompressed public key together with
//! `HMAC-SHA256(handshake_key, public_key)` in the BIG message; the console
//! answers with its own key and HMAC in BANG. The shared secret is the
//! 32-byte X coordinate of the ECDH point and seeds both GKCrypt contexts.
//!
//! Ported from chiaki-ng's `lib/src/ecdh.c` (AGPL-3.0-only-OpenSSL).

use hmac::{Hmac, Mac};
use k256::ecdh::diffie_hellman;
use k256::elliptic_curve::sec1::ToEncodedPoint;
use k256::{PublicKey, SecretKey};
use rand::rngs::OsRng;
use sha2::Sha256;

use kairo_core::{Error, Result};

pub const ECDH_SECRET_SIZE: usize = 32;
pub const ECDH_PUBLIC_KEY_SIZE: usize = 65;
pub const ECDH_SIG_SIZE: usize = 32;

type HmacSha256 = Hmac<Sha256>;

fn sign_pubkey(handshake_key: &[u8; 16], pubkey: &[u8]) -> [u8; ECDH_SIG_SIZE] {
    let mut mac = HmacSha256::new_from_slice(handshake_key).expect("HMAC accepts any key size");
    mac.update(pubkey);
    let out = mac.finalize().into_bytes();
    let mut sig = [0u8; ECDH_SIG_SIZE];
    sig.copy_from_slice(&out);
    sig
}

fn verify_pubkey(handshake_key: &[u8; 16], pubkey: &[u8], sig: &[u8]) -> Result<()> {
    if sig.len() != ECDH_SIG_SIZE {
        return Err(Error::InvalidData);
    }
    let mut mac = HmacSha256::new_from_slice(handshake_key).expect("HMAC accepts any key size");
    mac.update(pubkey);
    mac.verify_slice(sig).map_err(|_| Error::Crypto)
}

/// Client-side ephemeral ECDH key pair.
#[derive(Clone)]
pub struct Ecdh {
    secret: SecretKey,
}

impl Ecdh {
    /// Generate a fresh random key pair from the OS CSPRNG.
    pub fn generate() -> Self {
        Self {
            secret: SecretKey::random(&mut OsRng),
        }
    }

    /// Deterministically construct from a 32-byte private scalar (tests).
    pub fn from_secret_bytes(bytes: &[u8]) -> Result<Self> {
        let secret = SecretKey::from_slice(bytes).map_err(|_| Error::InvalidData)?;
        Ok(Self { secret })
    }

    /// Uncompressed SEC1 public key (0x04 || X || Y, 65 bytes).
    pub fn public_key(&self) -> [u8; ECDH_PUBLIC_KEY_SIZE] {
        let point = self.secret.public_key().to_encoded_point(false);
        let mut out = [0u8; ECDH_PUBLIC_KEY_SIZE];
        out.copy_from_slice(point.as_bytes());
        out
    }

    /// Public key and its handshake signature, as sent in BIG.
    pub fn local_pub_key(
        &self,
        handshake_key: &[u8; 16],
    ) -> ([u8; ECDH_PUBLIC_KEY_SIZE], [u8; ECDH_SIG_SIZE]) {
        let pubkey = self.public_key();
        let sig = sign_pubkey(handshake_key, &pubkey);
        (pubkey, sig)
    }

    /// Verify the console's BANG signature and derive the 32-byte shared secret.
    pub fn derive_secret(
        &self,
        remote_key: &[u8],
        handshake_key: &[u8; 16],
        remote_sig: &[u8],
    ) -> Result<[u8; ECDH_SECRET_SIZE]> {
        verify_pubkey(handshake_key, remote_key, remote_sig)?;
        let remote = PublicKey::from_sec1_bytes(remote_key).map_err(|_| Error::InvalidData)?;
        let shared = diffie_hellman(self.secret.to_nonzero_scalar(), remote.as_affine());
        let mut secret = [0u8; ECDH_SECRET_SIZE];
        secret.copy_from_slice(shared.raw_secret_bytes());
        Ok(secret)
    }
}

impl std::fmt::Debug for Ecdh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Ecdh(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Test vectors from chiaki's test/gkcrypt.c (test_ecdh).
    const HANDSHAKE_KEY: [u8; 16] = [
        0xfc, 0x5d, 0x4b, 0xa0, 0x3a, 0x35, 0x3a, 0xbb, 0x6a, 0x7f, 0xac, 0x79, 0x1b, 0x17, 0xbb,
        0x34,
    ];
    const LOCAL_PRIVATE_KEY: [u8; 32] = [
        0x16, 0xe7, 0x5d, 0xcb, 0xda, 0x98, 0x55, 0xfb, 0x6b, 0xef, 0xdd, 0x8a, 0xa5, 0xf1, 0x6e,
        0x7f, 0x46, 0xfd, 0xe1, 0xd2, 0x27, 0x97, 0x03, 0x60, 0x18, 0x72, 0xd8, 0x4b, 0x15, 0x38,
        0xd9, 0x00,
    ];
    const LOCAL_PUBLIC_KEY: [u8; 65] = [
        0x04, 0xf4, 0x0a, 0xf1, 0x35, 0xa4, 0x88, 0x94, 0x36, 0xce, 0xe5, 0x2b, 0x5c, 0x73, 0xa3,
        0x3e, 0xc5, 0xad, 0x0b, 0xe0, 0x95, 0x2f, 0x57, 0xf4, 0xf0, 0xed, 0x0c, 0x80, 0xb0, 0xbe,
        0xda, 0x7c, 0xa6, 0x43, 0x78, 0x93, 0x93, 0xa5, 0x94, 0x7e, 0x9f, 0xaa, 0x3f, 0x67, 0x95,
        0xc9, 0xaa, 0x09, 0xa9, 0x63, 0x25, 0xdf, 0xe8, 0x50, 0xbf, 0xc3, 0xf1, 0xdb, 0x62, 0xa5,
        0x0a, 0xbf, 0xb0, 0xff, 0xf7,
    ];
    const LOCAL_PUBLIC_KEY_SIG: [u8; 32] = [
        0x99, 0xb5, 0xcb, 0xb5, 0x37, 0x18, 0x0b, 0xfc, 0x55, 0xda, 0x43, 0x7f, 0x44, 0x76, 0xa8,
        0x17, 0xc9, 0x37, 0xfe, 0x56, 0x1b, 0x8a, 0xbe, 0x0c, 0x41, 0x12, 0xab, 0x71, 0xf5, 0xa6,
        0x8d, 0x29,
    ];
    const REMOTE_PUBLIC_KEY: [u8; 65] = [
        0x04, 0xdf, 0xef, 0x08, 0xbb, 0xa8, 0x56, 0xf2, 0xb4, 0x4b, 0x8a, 0x0e, 0x4f, 0x44, 0x20,
        0x3f, 0x8e, 0x49, 0x3f, 0xee, 0xd4, 0x3c, 0xe9, 0x3a, 0xfe, 0x5c, 0x64, 0x67, 0x77, 0x20,
        0x15, 0x7c, 0x59, 0x10, 0x15, 0x67, 0x94, 0xae, 0x5f, 0x02, 0x4a, 0xad, 0x0c, 0xce, 0xfa,
        0x14, 0x15, 0x0a, 0xab, 0xee, 0x08, 0x0b, 0x14, 0x12, 0x76, 0xea, 0x3e, 0xc0, 0xd5, 0x65,
        0xf4, 0x68, 0x77, 0xa3, 0xca,
    ];
    const REMOTE_PUBLIC_KEY_SIG: [u8; 32] = [
        0x13, 0xc5, 0x89, 0xe2, 0x3b, 0x72, 0x85, 0x24, 0xa9, 0x9f, 0x96, 0x80, 0x03, 0xa1, 0x81,
        0x30, 0x59, 0x68, 0xf1, 0xbb, 0xb6, 0x4d, 0xc4, 0xa7, 0x6c, 0xce, 0xf6, 0x79, 0x4c, 0xeb,
        0x2d, 0x98,
    ];
    const SECRET: [u8; 32] = [
        0xb8, 0x1c, 0x61, 0x46, 0xe7, 0x49, 0x73, 0x8c, 0x96, 0x30, 0xca, 0x13, 0xff, 0x71, 0xe5,
        0x9b, 0x3b, 0xf9, 0x41, 0x98, 0xd4, 0x67, 0xa5, 0xa2, 0xbc, 0x78, 0x04, 0x92, 0x81, 0x43,
        0xec, 0x1d,
    ];

    #[test]
    fn ecdh_vectors() {
        let ecdh = Ecdh::from_secret_bytes(&LOCAL_PRIVATE_KEY).unwrap();
        let (pubkey, sig) = ecdh.local_pub_key(&HANDSHAKE_KEY);
        assert_eq!(pubkey, LOCAL_PUBLIC_KEY);
        assert_eq!(sig, LOCAL_PUBLIC_KEY_SIG);

        let secret = ecdh
            .derive_secret(&REMOTE_PUBLIC_KEY, &HANDSHAKE_KEY, &REMOTE_PUBLIC_KEY_SIG)
            .unwrap();
        assert_eq!(secret, SECRET);
    }

    #[test]
    fn rejects_bad_signature() {
        let ecdh = Ecdh::generate();
        let mut bad = REMOTE_PUBLIC_KEY_SIG;
        bad[0] ^= 1;
        assert!(
            ecdh.derive_secret(&REMOTE_PUBLIC_KEY, &HANDSHAKE_KEY, &bad)
                .is_err()
        );
    }

    #[test]
    fn fresh_keypairs_agree() {
        let a = Ecdh::generate();
        let b = Ecdh::generate();
        let hk = [7u8; 16];
        let (pa, sa) = a.local_pub_key(&hk);
        let (pb, sb) = b.local_pub_key(&hk);
        assert_eq!(pa.len(), 65);
        assert_eq!(
            a.derive_secret(&pb, &hk, &sb).unwrap(),
            b.derive_secret(&pa, &hk, &sa).unwrap()
        );
    }
}
