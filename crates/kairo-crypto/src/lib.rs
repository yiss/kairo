//! Cryptography and erasure coding for the PlayStation Remote Play protocol.
//!
//! | Module | Purpose |
//! |---|---|
//! | [`rpcrypt`] | AES-128-CFB session/CTRL/registration cipher |
//! | [`gkcrypt`] | AES-128-CTR + GMAC for the Takion UDP stream |
//! | [`ecdh`] | secp256k1 ECDH for the stream handshake |
//! | [`fec`] | Cauchy Reed-Solomon erasure coding for video frames |
//!
//! The protocol key tables in [`rpcrypt_tables`] and the algorithms here are
//! derived from chiaki-ng (AGPL-3.0-only-OpenSSL). See the repository README
//! for licensing and attribution.

pub mod ecdh;
pub mod fec;
pub mod gkcrypt;
pub mod rpcrypt;
mod rpcrypt_tables;

pub use ecdh::{ECDH_PUBLIC_KEY_SIZE, ECDH_SECRET_SIZE, ECDH_SIG_SIZE, Ecdh};
pub use fec as fec_codec;
pub use gkcrypt::{GKCRYPT_BLOCK_SIZE, GKCRYPT_GMAC_SIZE, GkCrypt, KeyState};
pub use rpcrypt::{RPCRYPT_KEY_SIZE, Rpcrypt};

/// Fill `buf` with cryptographically secure random bytes.
pub fn random_bytes(buf: &mut [u8]) -> kairo_core::Result<()> {
    use rand::RngCore;
    rand::rngs::OsRng
        .try_fill_bytes(buf)
        .map_err(|_| kairo_core::Error::Crypto)
}

/// Lower-case hex encoding (no separators).
pub fn hex_encode(data: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(data.len() * 2);
    for &b in data {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0xf) as usize] as char);
    }
    s
}

/// Decode hex (accepts upper and lower case, requires an even length).
pub fn hex_decode(s: &str) -> kairo_core::Result<Vec<u8>> {
    let bytes = s.as_bytes();
    if bytes.len() % 2 != 0 {
        return Err(kairo_core::Error::InvalidData);
    }
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = nibble(pair[0]).ok_or(kairo_core::Error::InvalidData)?;
        let lo = nibble(pair[1]).ok_or(kairo_core::Error::InvalidData)?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip() {
        let data = [0x00, 0x0f, 0xa5, 0xff, 0x10];
        let s = hex_encode(&data);
        assert_eq!(s, "000fa5ff10");
        assert_eq!(hex_decode(&s).unwrap(), data);
        assert_eq!(hex_decode("000FA5FF10").unwrap(), data);
        assert!(hex_decode("abc").is_err());
        assert!(hex_decode("zz").is_err());
    }
}
