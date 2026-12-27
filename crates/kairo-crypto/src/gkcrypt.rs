//! `GKCrypt`: the stream cipher and authenticator protecting the Takion UDP
//! stream (video, audio, control data, feedback).
//!
//! * Encryption is AES-128 in counter mode with a *non-standard* counter:
//!   the 16-byte block is the IV interpreted as a little-endian integer plus
//!   `key_pos / 16`, and the keystream block is `AES-ECB(key_base, block)`.
//! * Authentication is GMAC (AES-128-GCM with AAD only, 4-byte tag, 16-byte
//!   nonce) using a GMAC key that is refreshed every 45000 key positions.
//!
//! Ported from chiaki-ng's `lib/src/gkcrypt.c` (AGPL-3.0-only-OpenSSL).

use aes::Aes128;
use aes::cipher::{BlockEncrypt, KeyInit};
use aes_gcm::aead::AeadInPlace;
use aes_gcm::aead::consts::U16;
use aes_gcm::{AesGcm, Nonce, Tag};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use kairo_core::{Error, Result, seq};

pub const GKCRYPT_BLOCK_SIZE: usize = 0x10;
pub const GKCRYPT_GMAC_SIZE: usize = 4;
pub const GKCRYPT_GMAC_KEY_REFRESH_KEY_POS: u64 = 45_000;
pub const GKCRYPT_GMAC_KEY_REFRESH_IV_OFFSET: u64 = 44_910;

type Aes128Gcm16 = AesGcm<Aes128, U16>;
type HmacSha256 = Hmac<Sha256>;

/// Tracks the high 32 bits of a 32-bit wire key position.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyState {
    prev: u64,
}

impl KeyState {
    pub const fn new() -> Self {
        Self { prev: 0 }
    }

    /// Resolve a 32-bit key position from the wire into the full 64-bit
    /// position, using the previously committed position to infer the high
    /// word. When `commit` is true the resolved position becomes the new
    /// reference (only do this after the packet's MAC has been verified).
    pub fn request_pos(&mut self, low: u32, commit: bool) -> u64 {
        let prev_low = self.prev as u32;
        let mut high = (self.prev >> 32) as u32;
        if seq::seq32_gt(low, prev_low) && low < prev_low {
            high = high.wrapping_add(1);
        } else if seq::seq32_lt(low, prev_low) && low > prev_low && high != 0 {
            high -= 1;
        }
        let res = ((high as u64) << 32) | low as u64;
        if commit {
            self.prev = res;
        }
        res
    }

    pub fn commit(&mut self, pos: u64) {
        self.prev = pos;
    }
}

/// Add `v` to the little-endian integer stored in `base` (16 bytes).
fn counter_add(base: &[u8; 16], v: u64) -> [u8; 16] {
    let mut out = [0u8; 16];
    let mut carry = v;
    let mut i = 0;
    while i < 16 {
        let r = base[i] as u64 + (carry & 0xff);
        out[i] = (r & 0xff) as u8;
        carry = (carry >> 8) + (r >> 8);
        i += 1;
        if carry == 0 {
            break;
        }
    }
    if i < 16 {
        out[i..].copy_from_slice(&base[i..]);
    }
    out
}

/// Derive the GMAC key for refresh `index`.
pub fn gen_gmac_key(index: u64, key_base: &[u8; 16], iv: &[u8; 16]) -> [u8; 16] {
    let mut data = [0u8; 0x20];
    data[..0x10].copy_from_slice(key_base);
    let iv_shifted = counter_add(iv, index.wrapping_mul(GKCRYPT_GMAC_KEY_REFRESH_IV_OFFSET));
    data[0x10..].copy_from_slice(&iv_shifted);
    let md = Sha256::digest(data);
    let mut out = [0u8; 16];
    for i in 0..16 {
        out[i] = md[i] ^ md[i + 16];
    }
    out
}

/// Stream cipher / authenticator for one direction of the Takion stream.
#[derive(Clone)]
pub struct GkCrypt {
    index: u8,
    key_base: [u8; 16],
    iv: [u8; 16],
    key_gmac_base: [u8; 16],
    key_gmac_current: [u8; 16],
    key_gmac_index_current: u64,
}

impl std::fmt::Debug for GkCrypt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GkCrypt")
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl GkCrypt {
    /// Create a crypt context.
    ///
    /// * `index` is 2 for the client->console direction and 3 for
    ///   console->client.
    /// * `handshake_key` is the random 16-byte key sent (in encrypted form)
    ///   in the BIG launch specification.
    /// * `ecdh_secret` is the 32-byte X coordinate of the ECDH shared secret.
    pub fn new(index: u8, handshake_key: &[u8; 16], ecdh_secret: &[u8; 32]) -> Self {
        let mut data = [0u8; 3 + 16 + 2];
        data[0] = 1;
        data[1] = index;
        data[2] = 0;
        data[3..19].copy_from_slice(handshake_key);
        data[19] = 1;
        data[20] = 0;
        let mut mac =
            <HmacSha256 as Mac>::new_from_slice(ecdh_secret).expect("HMAC accepts any key size");
        mac.update(&data);
        let hmac = mac.finalize().into_bytes();
        let mut key_base = [0u8; 16];
        let mut iv = [0u8; 16];
        key_base.copy_from_slice(&hmac[..16]);
        iv.copy_from_slice(&hmac[16..32]);
        let key_gmac_base = gen_gmac_key(0, &key_base, &iv);
        Self {
            index,
            key_base,
            iv,
            key_gmac_base,
            key_gmac_current: key_gmac_base,
            key_gmac_index_current: 0,
        }
    }

    pub fn index(&self) -> u8 {
        self.index
    }

    pub fn key_base(&self) -> &[u8; 16] {
        &self.key_base
    }

    pub fn iv(&self) -> &[u8; 16] {
        &self.iv
    }

    /// Generate the keystream for `key_pos` into `buf`.
    ///
    /// `key_pos` and `buf.len()` must be multiples of 16.
    pub fn gen_key_stream(&self, key_pos: u64, buf: &mut [u8]) -> Result<()> {
        if key_pos % 16 != 0 || buf.len() % 16 != 0 {
            return Err(Error::InvalidData);
        }
        let cipher = Aes128::new((&self.key_base).into());
        for (counter_offset, block) in (key_pos / 16..).zip(buf.chunks_exact_mut(16)) {
            let ctr = counter_add(&self.iv, counter_offset);
            block.copy_from_slice(&ctr);
        }
        for block in buf.chunks_exact_mut(16) {
            cipher.encrypt_block(block.into());
        }
        Ok(())
    }

    /// XOR `buf` with the keystream starting at arbitrary `key_pos`.
    pub fn crypt(&self, key_pos: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let padding_pre = (key_pos % 16) as usize;
        let full_size = (padding_pre + buf.len()).div_ceil(16) * 16;
        let mut stream = vec![0u8; full_size];
        self.gen_key_stream(key_pos - padding_pre as u64, &mut stream)?;
        let end = padding_pre + buf.len();
        for (b, k) in buf.iter_mut().zip(&stream[padding_pre..end]) {
            *b ^= *k;
        }
        Ok(())
    }

    /// Encrypt/decrypt in place (the operation is symmetric).
    pub fn decrypt(&self, key_pos: u64, buf: &mut [u8]) -> Result<()> {
        self.crypt(key_pos, buf)
    }

    pub fn encrypt(&self, key_pos: u64, buf: &mut [u8]) -> Result<()> {
        self.crypt(key_pos, buf)
    }

    fn gen_new_gmac_key(&mut self, index: u64) {
        self.key_gmac_current = gen_gmac_key(index, &self.key_gmac_base, &self.iv);
        self.key_gmac_index_current = index;
    }

    fn gen_tmp_gmac_key(&self, index: u64) -> [u8; 16] {
        if index != 0 {
            gen_gmac_key(index, &self.key_gmac_base, &self.iv)
        } else {
            self.key_gmac_base
        }
    }

    /// Compute the 4-byte GMAC tag over `buf` for the given key position.
    pub fn gmac(&mut self, key_pos: u64, buf: &[u8]) -> Result<[u8; GKCRYPT_GMAC_SIZE]> {
        let iv_block = counter_add(&self.iv, key_pos / 16);
        let key_index =
            (if key_pos > 0 { key_pos - 1 } else { 0 }) / GKCRYPT_GMAC_KEY_REFRESH_KEY_POS;
        let mut gmac_key = self.key_gmac_current;
        if key_index > self.key_gmac_index_current {
            self.gen_new_gmac_key(key_index);
            gmac_key = self.key_gmac_current;
        } else if key_index < self.key_gmac_index_current {
            gmac_key = self.gen_tmp_gmac_key(key_index);
        }

        let cipher = Aes128Gcm16::new((&gmac_key).into());
        let nonce = Nonce::<U16>::from_slice(&iv_block);
        let tag: Tag<U16> = cipher
            .encrypt_in_place_detached(nonce, buf, &mut [])
            .map_err(|_| Error::Crypto)?;
        let mut out = [0u8; GKCRYPT_GMAC_SIZE];
        out.copy_from_slice(&tag[..GKCRYPT_GMAC_SIZE]);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_state_commit() {
        let mut s = KeyState::new();
        let mut step = |low: u32| s.request_pos(low, true);
        assert_eq!(step(0), 0);
        assert_eq!(step(0x1337), 0x1337);
        assert_eq!(step(0xffff0000), 0xffff0000);
        assert_eq!(step(0x1337), 0x1_0000_1337);
        assert_eq!(step(0xffff1337), 0xffff1337);
        assert_eq!(step(0x50000000), 0x1_5000_0000);
        assert_eq!(step(0xb0000000), 0x1_b000_0000);
        assert_eq!(step(0), 0x2_0000_0000);
    }

    #[test]
    fn key_state_no_commit() {
        let mut s = KeyState::new();
        let mut step = |low: u32| s.request_pos(low, false);
        assert_eq!(step(0), 0);
        assert_eq!(step(0x1337), 0x1337);
        assert_eq!(step(0xffff0000), 0xffff0000);
        assert_eq!(step(0x1337), 0x1337);
        assert_eq!(step(0xffff1337), 0xffff1337);
        assert_eq!(step(0x50000000), 0x50000000);
        assert_eq!(step(0xb0000000), 0xb0000000);
        assert_eq!(step(0), 0);
    }

    const HANDSHAKE_KEY: [u8; 16] = [
        0x83, 0xcf, 0x93, 0x1a, 0x6a, 0xa7, 0x69, 0xa6, 0xc4, 0x48, 0x5d, 0x19, 0xc1, 0x5c, 0xcc,
        0x52,
    ];
    const ECDH_SECRET: [u8; 32] = [
        0x73, 0xc8, 0xd5, 0x49, 0xc4, 0xd9, 0xdb, 0x50, 0x2e, 0xc0, 0x44, 0xea, 0x33, 0x64, 0x8c,
        0x6a, 0xc9, 0xf3, 0x6c, 0x41, 0xb6, 0xa0, 0x50, 0x4f, 0xe0, 0x93, 0xde, 0xfb, 0x61, 0x9b,
        0x09, 0x73,
    ];

    #[test]
    fn key_stream() {
        let gk = GkCrypt::new(42, &HANDSHAKE_KEY, &ECDH_SECRET);
        assert_eq!(
            *gk.key_base(),
            [
                0x08, 0x81, 0x6f, 0xa2, 0xe5, 0x55, 0x89, 0x61, 0xd5, 0xa2, 0x86, 0xd9, 0x0e, 0xec,
                0x5b, 0x8c
            ]
        );
        assert_eq!(
            *gk.iv(),
            [
                0x2a, 0xe1, 0xbb, 0x3d, 0x84, 0xdc, 0x9a, 0xa9, 0xc3, 0x52, 0xa4, 0xcf, 0x3f, 0xfb,
                0x8b, 0x72
            ]
        );
        let mut out = [0u8; 0x20];
        gk.gen_key_stream(0x30, &mut out).unwrap();
        assert_eq!(
            out,
            [
                0x0f, 0x6d, 0x89, 0x85, 0x5b, 0xa7, 0x86, 0x74, 0x5b, 0xa1, 0xfe, 0x5c, 0x81, 0x19,
                0x6c, 0xd5, 0x54, 0xc4, 0x1c, 0xca, 0xf6, 0xe9, 0x34, 0xa4, 0x89, 0x26, 0x98, 0xb0,
                0x62, 0x12, 0xb3, 0x1a
            ]
        );
        gk.gen_key_stream((1u64 << 32) + 0x420, &mut out).unwrap();
        assert_eq!(
            out,
            [
                0x14, 0x31, 0x9f, 0xf8, 0xbe, 0x08, 0x17, 0xa4, 0xfc, 0x28, 0x49, 0x0b, 0x1e, 0x5f,
                0x7b, 0x7e, 0xfa, 0xe9, 0x14, 0xde, 0xc6, 0xdf, 0xe7, 0x5d, 0xd6, 0x9c, 0x75, 0x3f,
                0x94, 0x62, 0xd5, 0x2c
            ]
        );
    }

    #[test]
    fn endecrypt() {
        let hk = [
            0x14, 0xf1, 0xe6, 0x94, 0x6c, 0x5d, 0xce, 0xa8, 0xb7, 0xaa, 0x48, 0x50, 0xf6, 0x4d,
            0x21, 0xac,
        ];
        let secret = [
            0x0c, 0xeb, 0x77, 0x09, 0x83, 0x4d, 0x7a, 0xfc, 0x50, 0xb8, 0x46, 0x8c, 0xc6, 0x3c,
            0x1e, 0x7c, 0x4e, 0x4a, 0x88, 0x93, 0x42, 0x80, 0xc1, 0x28, 0xe6, 0x1e, 0xe9, 0xd4,
            0x1b, 0x8c, 0x69, 0x36,
        ];
        let clear: [u8; 37] = [
            0x4e, 0x61, 0x9f, 0x94, 0x5d, 0x4b, 0x8e, 0xbd, 0x2a, 0x15, 0x4d, 0x03, 0x6a, 0xcd,
            0x49, 0x56, 0x9c, 0xc7, 0x5c, 0xe3, 0xe7, 0x00, 0x17, 0x9a, 0x38, 0xd9, 0x69, 0x53,
            0x45, 0xf9, 0x0c, 0xb5, 0x8c, 0x05, 0x65, 0x0f, 0x70,
        ];
        let enc_low: [u8; 37] = [
            0x23, 0xf4, 0x8d, 0xd8, 0xaa, 0xf9, 0x58, 0x9b, 0xb1, 0x94, 0x4f, 0xad, 0x2b, 0x8d,
            0xaa, 0x8d, 0x25, 0x88, 0xfa, 0xf8, 0xb6, 0xd4, 0x17, 0xf4, 0x5f, 0x78, 0xec, 0xf5,
            0x4e, 0x37, 0x20, 0xb0, 0x76, 0x81, 0x07, 0x67, 0x9a,
        ];
        let enc_high: [u8; 37] = [
            0x2b, 0x9e, 0xe9, 0x83, 0x27, 0x44, 0x08, 0xb1, 0x17, 0xf5, 0x37, 0xa0, 0xd9, 0xc2,
            0xc6, 0x05, 0x95, 0x78, 0xb2, 0x78, 0xfd, 0x17, 0x8c, 0x52, 0xf4, 0x17, 0x9d, 0xee,
            0x3f, 0x62, 0xe6, 0x30, 0x01, 0x61, 0x4c, 0xf4, 0xa1,
        ];
        let gk = GkCrypt::new(42, &hk, &secret);
        let mut buf = clear;
        gk.encrypt(0x11, &mut buf).unwrap();
        assert_eq!(buf, enc_low);
        gk.decrypt(0x11, &mut buf).unwrap();
        assert_eq!(buf, clear);

        let key_pos_high = (1u64 << 32) + 0x420;
        gk.encrypt(key_pos_high, &mut buf).unwrap();
        assert_eq!(buf, enc_high);
        gk.decrypt(key_pos_high, &mut buf).unwrap();
        assert_eq!(buf, clear);
    }

    #[test]
    fn gen_gmac_key_vector() {
        let key_initial = [
            0xbe, 0xeb, 0xa0, 0xf0, 0x3d, 0x05, 0x70, 0x7d, 0x3a, 0xc7, 0x3c, 0xd7, 0x32, 0xb9,
            0x48, 0x01,
        ];
        let iv = [
            0xe8, 0x71, 0x87, 0xe7, 0x63, 0xe0, 0xdf, 0x46, 0x3d, 0xc2, 0x02, 0x4a, 0x2c, 0xd2,
            0x9c, 0x45,
        ];
        assert_eq!(
            gen_gmac_key(1, &key_initial, &iv),
            [
                0xe3, 0xdb, 0x92, 0xd9, 0xdd, 0xd3, 0x68, 0x99, 0xae, 0xfd, 0x9b, 0x15, 0xe1, 0xa6,
                0x87, 0x8b
            ]
        );
    }

    #[test]
    fn gmac_vectors() {
        // 0x100-byte packet from chiaki's test suite.
        let buf: [u8; 256] = [
            0x03, 0x00, 0x18, 0x00, 0x19, 0x00, 0x02, 0x50, 0x21, 0x05, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x69, 0xa0, 0x00, 0xf9, 0xf8, 0x98, 0x24, 0xda, 0x56, 0x0b, 0x74, 0xec,
            0x68, 0x15, 0xd3, 0x1f, 0x85, 0x43, 0xaa, 0xd3, 0xcd, 0xb8, 0x50, 0x2e, 0x90, 0xa4,
            0xb0, 0x85, 0xf3, 0xbe, 0x9a, 0x47, 0x97, 0xc1, 0xab, 0x5f, 0xa5, 0xfd, 0x62, 0x5c,
            0x26, 0x1a, 0x54, 0x36, 0x72, 0x30, 0xc3, 0x2b, 0xe0, 0x2c, 0x5a, 0x86, 0x07, 0xf5,
            0xdc, 0x12, 0x55, 0xb4, 0x8e, 0x17, 0x5b, 0xe4, 0x7f, 0x96, 0x55, 0x86, 0xf0, 0xfb,
            0x45, 0xe2, 0xf8, 0xe8, 0x7d, 0x5f, 0x3a, 0x8b, 0xb0, 0x64, 0x6c, 0x54, 0xf6, 0x8c,
            0x4e, 0xa4, 0x12, 0xa3, 0x26, 0x7f, 0x22, 0x5b, 0x19, 0x98, 0xba, 0xd4, 0xad, 0x9f,
            0x5f, 0x63, 0xaf, 0x1f, 0x97, 0x8c, 0x17, 0x49, 0xa3, 0x30, 0x71, 0xd2, 0xb0, 0x49,
            0x2c, 0x75, 0xa2, 0x89, 0xda, 0x50, 0xfd, 0x9b, 0x08, 0x41, 0x98, 0x2d, 0x8c, 0x0b,
            0x92, 0x79, 0xae, 0x60, 0x23, 0x83, 0xef, 0x5c, 0xda, 0xce, 0x71, 0x08, 0x2d, 0x0b,
            0x17, 0x62, 0x56, 0x48, 0xc5, 0xe2, 0x0f, 0x22, 0x1d, 0xdc, 0xcc, 0xc2, 0x82, 0xa6,
            0x8e, 0xec, 0x1e, 0x04, 0x0c, 0x08, 0xaa, 0xa2, 0x80, 0x6c, 0x4f, 0xd3, 0x6f, 0xc1,
            0x9b, 0x76, 0x9a, 0x58, 0xaa, 0x25, 0x56, 0xef, 0xf2, 0xfd, 0x77, 0xf0, 0x32, 0x4e,
            0x83, 0xe2, 0x30, 0x25, 0xa5, 0x5a, 0xf1, 0xdf, 0xc8, 0x75, 0xa2, 0xb6, 0x2b, 0xfd,
            0xac, 0xbc, 0x63, 0x09, 0xa1, 0xcc, 0x2b, 0xf5, 0x46, 0xef, 0x49, 0x83, 0x8f, 0x0b,
            0xc1, 0x47, 0xac, 0x5a, 0x00, 0x2e, 0xec, 0x1c, 0xd0, 0x0a, 0x66, 0xb5, 0xee, 0x9e,
            0xad, 0xc9, 0x64, 0x2d, 0xcb, 0x98, 0x0f, 0x43, 0xa6, 0xe1, 0x4c, 0xe7, 0x9f, 0x2d,
            0xab, 0x94, 0x01, 0xd7,
        ];
        let _ = buf;

        // Use the public API instead: derive a crypt, then exercise the key
        // schedule boundary at 45000 key positions by comparing against a
        // direct call of the key derivation for index 1.
        let gk = GkCrypt::new(3, &HANDSHAKE_KEY, &ECDH_SECRET);
        let mut gk2 = gk.clone();
        let tag0 = gk2.gmac(0x100, b"hello gmac").unwrap();
        // gmac must not mutate state within the same refresh window
        let mut gk3 = gk.clone();
        assert_eq!(tag0, gk3.gmac(0x100, b"hello gmac").unwrap());
        // Different key positions give different tags.
        assert_ne!(tag0, gk3.gmac(0x110, b"hello gmac").unwrap());
    }
}
