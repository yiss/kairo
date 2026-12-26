//! Wrapping sequence-number arithmetic used by the Remote Play protocol.
//!
//! Sequence numbers are 16- or 32-bit counters that wrap around. Comparison
//! is therefore done on the signed difference (RFC 1982 style), exactly like
//! the console and chiaki do.

#[inline]
pub const fn seq16_gt(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) > 0
}

#[inline]
pub const fn seq16_lt(a: u16, b: u16) -> bool {
    (a.wrapping_sub(b) as i16) < 0
}

#[inline]
pub const fn seq16_ge(a: u16, b: u16) -> bool {
    a == b || seq16_gt(a, b)
}

#[inline]
pub const fn seq16_le(a: u16, b: u16) -> bool {
    a == b || seq16_lt(a, b)
}

#[inline]
pub const fn seq32_gt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

#[inline]
pub const fn seq32_lt(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

#[inline]
pub const fn seq32_ge(a: u32, b: u32) -> bool {
    a == b || seq32_gt(a, b)
}

#[inline]
pub const fn seq32_le(a: u32, b: u32) -> bool {
    a == b || seq32_lt(a, b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrapping_16() {
        assert!(seq16_gt(1, 0));
        assert!(seq16_lt(0, 1));
        assert!(seq16_gt(0, 0xffff));
        assert!(seq16_lt(0xffff, 0));
        assert!(!seq16_gt(0, 0));
    }

    #[test]
    fn wrapping_32() {
        assert!(seq32_gt(0x8000_0000, 0x7fff_ffff));
        assert!(seq32_gt(0, 0xffff_ffff));
        assert!(seq32_lt(0xffff_ffff, 0));
        assert!(seq32_gt(0x1000, 0xffff_f000));
    }
}
