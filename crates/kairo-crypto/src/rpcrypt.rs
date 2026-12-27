//! `RPCrypt`: the session/control-channel cipher used by the Remote Play
//! handshake, the CTRL TCP channel and the registration payload.
//!
//! It is AES-128 in CFB-128 mode. The AES key ("bright") and the HMAC input
//! ("ambassador") are derived from a 16-byte nonce sent by the console and a
//! 16-byte long-term key ("morning" / `RP-Key`) obtained during registration.
//! Per-packet IVs are `HMAC-SHA256(hmac_key, ambassador || counter_be)[..16]`.
//!
//! Ported from chiaki-ng's `lib/src/rpcrypt.c` (AGPL-3.0-only-OpenSSL).

use aes::Aes128;
use cfb_mode::cipher::{AsyncStreamCipher, KeyIvInit};
use cfb_mode::{Decryptor, Encryptor};
use hmac::{Hmac, Mac};
use sha2::Sha256;

use kairo_core::{Error, Result, Target};

use crate::rpcrypt_tables::*;

pub const RPCRYPT_KEY_SIZE: usize = 0x10;

type HmacSha256 = Hmac<Sha256>;

/// State of the RP crypt for one session or registration attempt.
#[derive(Clone)]
pub struct Rpcrypt {
    target: Target,
    bright: [u8; RPCRYPT_KEY_SIZE],
    ambassador: [u8; RPCRYPT_KEY_SIZE],
}

impl std::fmt::Debug for Rpcrypt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print key material.
        f.debug_struct("Rpcrypt")
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

/// Derive `bright` and `ambassador` for the pre-10 PS4 targets.
fn bright_ambassador_ps4_pre10(nonce: &[u8; 16], morning: &[u8; 16]) -> ([u8; 16], [u8; 16]) {
    let mut ambassador = [0u8; 16];
    let mut bright = [0u8; 16];
    for i in 0..16usize {
        let mut v = nonce[i];
        v = v.wrapping_sub(i as u8);
        v = v.wrapping_sub(0x27);
        v ^= ECHO_A[i];
        ambassador[i] = v;
    }
    for i in 0..16usize {
        let mut v = morning[i];
        v = v.wrapping_sub(i as u8);
        v = v.wrapping_add(0x34);
        v ^= ECHO_B[i];
        v ^= nonce[i];
        bright[i] = v;
    }
    (bright, ambassador)
}

fn bright_ambassador(
    target: Target,
    nonce: &[u8; 16],
    morning: &[u8; 16],
) -> Result<([u8; 16], [u8; 16])> {
    if target < Target::Ps4_10 {
        return Err(Error::InvalidData);
    }
    let ps5 = target.is_ps5();
    let keys_a: &[u8; 0x70 * 0x20] = if ps5 { &KEYS_A_PS5 } else { &KEYS_A_PS4 };
    let keys_b: &[u8; 0x70 * 0x20] = if ps5 { &KEYS_B_PS5 } else { &KEYS_B_PS4 };

    let mut ambassador = [0u8; 16];
    let mut bright = [0u8; 16];

    let key = &keys_a[(nonce[0] >> 3) as usize * 0x70..];
    for i in 0..16usize {
        let mut v = nonce[i];
        if ps5 {
            v = v.wrapping_sub(0x2d);
            v = v.wrapping_sub(i as u8);
        } else {
            v = v.wrapping_add(0x36);
            v = v.wrapping_add(i as u8);
        }
        v ^= key[i];
        ambassador[i] = v;
    }

    let key = &keys_b[(nonce[7] >> 3) as usize * 0x70..];
    if ps5 {
        for i in 0..16usize {
            let mut v = morning[i];
            v = v.wrapping_add(0x18);
            v = v.wrapping_add(i as u8);
            v ^= nonce[i];
            v ^= key[i];
            bright[i] = v;
        }
    } else {
        for i in 0..16usize {
            let mut v = key[i] ^ morning[i];
            v = v.wrapping_add(0x21);
            v = v.wrapping_add(i as u8);
            v ^= nonce[i];
            bright[i] = v;
        }
    }
    Ok((bright, ambassador))
}

/// `bright`/`ambassador` for a given target (public for tests/registration).
pub fn bright_ambassador_keys(
    target: Target,
    nonce: &[u8; 16],
    morning: &[u8; 16],
) -> Result<([u8; 16], [u8; 16])> {
    match target {
        Target::Ps4_8 | Target::Ps4_9 => Ok(bright_ambassador_ps4_pre10(nonce, morning)),
        _ => bright_ambassador(target, nonce, morning),
    }
}

fn aeropause_keys_1(target: Target) -> Result<(&'static [u8; 512], u8)> {
    if target < Target::Ps4_10 {
        return Err(Error::InvalidData);
    }
    if target.is_ps5() {
        Ok((&PS5_KEYS_1, 0xd3)) // -0x2d as u8
    } else {
        Ok((&PS4_KEYS_1, 0x29))
    }
}

/// Compute the "aeropause" registration secret for local (PIN) registration.
pub fn aeropause(target: Target, key_1_off: usize, ambassador: &[u8; 16]) -> Result<[u8; 16]> {
    let (keys_1, wurzelbert) = aeropause_keys_1(target)?;
    let mut out = [0u8; 16];
    for i in 0..16usize {
        let k = keys_1[i * 0x20 + (key_1_off & 0x1f)];
        out[i] = (ambassador[i] ^ k)
            .wrapping_add(wurzelbert)
            .wrapping_add(i as u8);
    }
    Ok(out)
}

/// Compute the "aeropause" registration secret for PSN (remote) registration.
pub fn aeropause_psn(target: Target, key_1_off: usize, ambassador: &[u8; 16]) -> Result<[u8; 16]> {
    if target < Target::Ps4_10 {
        return Err(Error::InvalidData);
    }
    let ps5 = target.is_ps5();
    let keys_1: &[u8; 512] = if ps5 { &PS5_KEYS_1 } else { &PS4_KEYS_1 };
    let wurzelbert: u8 = if ps5 { 0x2b } else { (-0x29i8) as u8 };
    let mut out = [0u8; 16];
    for i in 0..16usize {
        let k = keys_1[i * 0x20 + (key_1_off & 0x1f)];
        out[i] = (ambassador[i].wrapping_sub(i as u8).wrapping_add(wurzelbert)) ^ k;
    }
    Ok(out)
}

/// Inverse of [`aeropause_psn`]: recover the ambassador from an aeropause.
pub fn ambassador_from_aeropause(
    target: Target,
    key_1_off: usize,
    aeropause: &[u8; 16],
) -> Result<[u8; 16]> {
    if target < Target::Ps4_10 {
        return Err(Error::InvalidData);
    }
    let ps5 = target.is_ps5();
    let keys_1: &[u8; 512] = if ps5 { &PS5_KEYS_1 } else { &PS4_KEYS_1 };
    let wurzelbert: u8 = if ps5 { 0x2b } else { (-0x29i8) as u8 };
    let mut out = [0u8; 16];
    for i in 0..16usize {
        let k = keys_1[i * 0x20 + (key_1_off & 0x1f)];
        out[i] = (aeropause[i] ^ k)
            .wrapping_add(i as u8)
            .wrapping_sub(wurzelbert);
    }
    Ok(out)
}

fn hmac_key(target: Target) -> &'static [u8; 16] {
    match target {
        Target::Ps5_1 => &HMAC_KEY_PS5,
        Target::Ps4_8 | Target::Ps4_9 => &HMAC_KEY_PS4_PRE10,
        _ => &HMAC_KEY_PS4,
    }
}

impl Rpcrypt {
    /// Initialize for the post-registration auth handshake (session + CTRL).
    pub fn init_auth(target: Target, nonce: &[u8; 16], morning: &[u8; 16]) -> Result<Self> {
        let (bright, ambassador) = bright_ambassador_keys(target, nonce, morning)?;
        Ok(Self {
            target,
            bright,
            ambassador,
        })
    }

    /// Initialize for pre-10 PS4 registration (uses a fixed key XORed with the PIN).
    pub fn init_regist_ps4_pre10(ambassador: &[u8; 16], pin: u32) -> Self {
        let mut bright = REGIST_AES_KEY;
        bright[0] ^= (pin >> 24) as u8;
        bright[1] ^= (pin >> 16) as u8;
        bright[2] ^= (pin >> 8) as u8;
        bright[3] ^= pin as u8;
        Self {
            target: Target::Ps4_9,
            bright,
            ambassador: *ambassador,
        }
    }

    /// Initialize for PS4 >= 10 / PS5 local (PIN) registration.
    pub fn init_regist(
        target: Target,
        ambassador: &[u8; 16],
        key_0_off: usize,
        pin: u32,
    ) -> Result<Self> {
        if target < Target::Ps4_10 || key_0_off >= 0x20 {
            return Err(Error::InvalidData);
        }
        let keys_0: &[u8; 512] = if target.is_ps5() {
            &PS5_KEYS_0
        } else {
            &PS4_KEYS_0
        };
        let mut bright = [0u8; 16];
        for i in 0..16usize {
            bright[i] = keys_0[i * 0x20 + key_0_off];
        }
        bright[0xc] ^= (pin >> 24) as u8;
        bright[0xd] ^= (pin >> 16) as u8;
        bright[0xe] ^= (pin >> 8) as u8;
        bright[0xf] ^= pin as u8;
        Ok(Self {
            target,
            bright,
            ambassador: *ambassador,
        })
    }

    /// Initialize for PSN (remote) registration.
    pub fn init_regist_psn(
        target: Target,
        ambassador: &[u8; 16],
        key_0_off: usize,
        custom_data1: &[u8; 16],
        data1: &[u8; 16],
        data2: &[u8; 16],
    ) -> Result<Self> {
        // Encrypt customData1 using data1 as the key and data2 as the IV.
        let custom_crypt = Self {
            target,
            bright: *data1,
            ambassador: *data2,
        };
        let encrypted_custom_data1 = custom_crypt.encrypt(0, custom_data1)?;
        if target < Target::Ps4_10 || key_0_off >= 0x20 {
            return Err(Error::InvalidData);
        }
        let keys_0: &[u8; 512] = if target.is_ps5() {
            &PS5_KEYS_0
        } else {
            &PS4_KEYS_0
        };
        let mut bright = [0u8; 16];
        for i in 0..16usize {
            bright[i] = keys_0[i * 0x20 + key_0_off] ^ encrypted_custom_data1[i];
        }
        Ok(Self {
            target,
            bright,
            ambassador: *ambassador,
        })
    }

    pub fn target(&self) -> Target {
        self.target
    }

    /// Generate the 16-byte IV for packet `counter`.
    pub fn generate_iv(&self, counter: u64) -> [u8; 16] {
        let mut mac =
            HmacSha256::new_from_slice(hmac_key(self.target)).expect("HMAC accepts any key size");
        mac.update(&self.ambassador);
        mac.update(&counter.to_be_bytes());
        let out = mac.finalize().into_bytes();
        let mut iv = [0u8; 16];
        iv.copy_from_slice(&out[..16]);
        iv
    }

    fn crypt(&self, counter: u64, data: &[u8], encrypt: bool) -> Vec<u8> {
        let iv = self.generate_iv(counter);
        let mut buf = data.to_vec();
        if encrypt {
            Encryptor::<Aes128>::new((&self.bright).into(), (&iv).into()).encrypt(&mut buf);
        } else {
            Decryptor::<Aes128>::new((&self.bright).into(), (&iv).into()).decrypt(&mut buf);
        }
        buf
    }

    /// Encrypt `data` in place using packet counter `counter`.
    pub fn encrypt_in_place(&self, counter: u64, data: &mut [u8]) {
        let iv = self.generate_iv(counter);
        Encryptor::<Aes128>::new((&self.bright).into(), (&iv).into()).encrypt(data);
    }

    /// Decrypt `data` in place using packet counter `counter`.
    pub fn decrypt_in_place(&self, counter: u64, data: &mut [u8]) {
        let iv = self.generate_iv(counter);
        Decryptor::<Aes128>::new((&self.bright).into(), (&iv).into()).decrypt(data);
    }

    pub fn encrypt(&self, counter: u64, data: &[u8]) -> Result<Vec<u8>> {
        Ok(self.crypt(counter, data, true))
    }

    pub fn decrypt(&self, counter: u64, data: &[u8]) -> Result<Vec<u8>> {
        Ok(self.crypt(counter, data, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONCE_PRE10: [u8; 16] = [
        0x43, 0x09, 0x67, 0xae, 0x36, 0x4b, 0x1c, 0x45, 0x26, 0x62, 0x37, 0x7a, 0xbf, 0x3f, 0xe9,
        0x39,
    ];
    const MORNING_PRE10: [u8; 16] = [
        0xd2, 0x78, 0x9f, 0x51, 0x85, 0xa7, 0x99, 0xa2, 0x44, 0x52, 0x77, 0x9c, 0x2b, 0x83, 0xcf,
        0x07,
    ];

    #[test]
    fn bright_ambassador_ps4_pre10() {
        let (bright, ambassador) =
            bright_ambassador_keys(Target::Ps4_9, &NONCE_PRE10, &MORNING_PRE10).unwrap();
        assert_eq!(
            bright,
            [
                0xa4, 0x4e, 0x2a, 0x16, 0x5e, 0x20, 0xd3, 0x0f, 0xaa, 0x11, 0x8b, 0xc7, 0x7c, 0xa7,
                0xdc, 0x11
            ]
        );
        assert_eq!(
            ambassador,
            [
                0x1d, 0xa8, 0xb9, 0x1f, 0x6e, 0x26, 0x64, 0x2e, 0xbc, 0x08, 0x8b, 0x00, 0x4f, 0x01,
                0x5b, 0x52
            ]
        );
    }

    #[test]
    fn bright_ambassador_ps4_10() {
        let nonce = [
            0xAE, 0x92, 0xE7, 0x64, 0x88, 0x26, 0x51, 0xEF, 0x89, 0x01, 0x8C, 0xFA, 0x69, 0x6C,
            0x69, 0x38,
        ];
        let morning = [
            0x74, 0xA5, 0x9C, 0x96, 0x93, 0xC2, 0x08, 0x3B, 0xA6, 0xA8, 0x4B, 0xA0, 0x50, 0xFA,
            0x8E, 0x5A,
        ];
        let (bright, ambassador) =
            bright_ambassador_keys(Target::Ps4_10, &nonce, &morning).unwrap();
        assert_eq!(
            ambassador,
            [
                0x92, 0xBE, 0xE2, 0x19, 0xB9, 0xD5, 0xB1, 0xAB, 0xC6, 0x49, 0x45, 0x77, 0xA4, 0x21,
                0xE9, 0xBD
            ]
        );
        assert_eq!(
            bright,
            [
                0x67, 0x40, 0x8C, 0x5E, 0x65, 0x66, 0x5A, 0xD2, 0x91, 0xA8, 0x32, 0xEB, 0xE2, 0xD9,
                0x0A, 0xBB
            ]
        );
    }

    #[test]
    fn iv_ps4_pre10() {
        let rp = Rpcrypt::init_auth(Target::Ps4_9, &NONCE_PRE10, &MORNING_PRE10).unwrap();
        assert_eq!(
            rp.generate_iv(0),
            [
                0x06, 0x29, 0xbe, 0x04, 0xe9, 0x91, 0x1c, 0x48, 0xb4, 0x5c, 0x02, 0x6d, 0xb7, 0xb7,
                0x88, 0x46
            ]
        );
        assert_eq!(
            rp.generate_iv(0x0102030405060708),
            [
                0x3f, 0xd0, 0x83, 0x0a, 0xc7, 0x30, 0xfc, 0x56, 0x75, 0x2d, 0xbe, 0xb8, 0x2c, 0x68,
                0xa7, 0x04
            ]
        );
    }

    #[test]
    fn iv_regist_ps4_and_ps5() {
        let ambassador = [
            0x3e, 0x7e, 0x7a, 0x82, 0x59, 0x73, 0xad, 0xab, 0x2f, 0x69, 0x43, 0x46, 0xbd, 0x44,
            0xda, 0xb5,
        ];
        let rp4 = Rpcrypt::init_regist(Target::Ps4_10, &ambassador, 0, 0).unwrap();
        assert_eq!(
            rp4.generate_iv(0),
            [
                0xac, 0x48, 0x99, 0x77, 0xf9, 0x2a, 0xc5, 0x5b, 0xb9, 0x09, 0x3c, 0x33, 0xb6, 0x11,
                0x3c, 0x46
            ]
        );
        let rp5 = Rpcrypt::init_regist(Target::Ps5_1, &ambassador, 0, 0).unwrap();
        assert_eq!(
            rp5.generate_iv(0),
            [
                0x90, 0x44, 0x40, 0x82, 0x73, 0xf8, 0x04, 0x4d, 0xca, 0x76, 0x7b, 0x5a, 0x16, 0x39,
                0x4d, 0x64
            ]
        );
    }

    #[test]
    fn cfb_roundtrip() {
        let rp = Rpcrypt::init_auth(Target::Ps4_10, &NONCE_PRE10, &MORNING_PRE10).unwrap();
        let plain = b"the quick brown fox jumps over the lazy dog, twice!";
        let enc = rp.encrypt(7, plain).unwrap();
        assert_ne!(&enc[..], &plain[..]);
        assert_eq!(rp.decrypt(7, &enc).unwrap(), plain);
        // Different counters produce different ciphertext.
        assert_ne!(rp.encrypt(8, plain).unwrap(), enc);
    }

    #[test]
    fn aeropause_roundtrip() {
        let ambassador = [7u8; 16];
        for target in [Target::Ps4_10, Target::Ps5_1] {
            let a = aeropause_psn(target, 5, &ambassador).unwrap();
            let b = ambassador_from_aeropause(target, 5, &a).unwrap();
            assert_eq!(b, ambassador);
            let c = aeropause(target, 5, &ambassador).unwrap();
            assert_ne!(a, c);
        }
    }
}
