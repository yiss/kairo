//! Forward error correction for video frames.
//!
//! Each frame consists of `k` source units and `m` FEC units. The FEC units
//! are a Cauchy Reed-Solomon code over GF(2^8) with the matrix used by
//! jerasure's `cauchy_original_coding_matrix(k, m, 8)`:
//!
//! ```text
//! C[i][j] = 1 / (i XOR (m + j))    (i in 0..m, j in 0..k)
//! ```
//!
//! The field uses the primitive polynomial 0x11d. Decoding solves the linear
//! system formed by the surviving rows, which recovers any `m` erasures.
//!
//! Ported from chiaki-ng's `lib/src/fec.c` (which delegates the math to
//! jerasure), AGPL-3.0-only-OpenSSL.

use kairo_core::{Error, Result};

/// Multiply two elements of GF(2^8) modulo x^8 + x^4 + x^3 + x^2 + 1 (0x11d).
#[inline]
pub fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            p ^= a;
        }
        let hi = a & 0x80;
        a <<= 1;
        if hi != 0 {
            a ^= 0x1d;
        }
        b >>= 1;
    }
    p
}

/// Multiplicative inverse in GF(2^8) (`a^254`), 0 maps to 0.
#[inline]
pub fn gf_inv(a: u8) -> u8 {
    if a == 0 {
        return 0;
    }
    // a^254 = a^-1. Square-and-multiply.
    let mut result = 1u8;
    let mut base = a;
    let mut exp = 254u32;
    while exp != 0 {
        if exp & 1 != 0 {
            result = gf_mul(result, base);
        }
        base = gf_mul(base, base);
        exp >>= 1;
    }
    result
}

/// `a / b` in GF(2^8).
#[inline]
pub fn gf_div(a: u8, b: u8) -> u8 {
    gf_mul(a, gf_inv(b))
}

/// Build the `m x k` Cauchy coding matrix used by the console.
pub fn cauchy_matrix(k: usize, m: usize) -> Vec<Vec<u8>> {
    let mut matrix = vec![vec![0u8; k]; m];
    for (i, row) in matrix.iter_mut().enumerate() {
        for (j, cell) in row.iter_mut().enumerate() {
            *cell = gf_inv((i ^ (m + j)) as u8);
        }
    }
    matrix
}

fn invert_matrix(a: &[Vec<u8>]) -> Result<Vec<Vec<u8>>> {
    let n = a.len();
    if n == 0 || a.iter().any(|r| r.len() != n) {
        return Err(Error::InvalidData);
    }
    let mut aug: Vec<Vec<u8>> = (0..n)
        .map(|i| {
            let mut row = Vec::with_capacity(2 * n);
            row.extend_from_slice(&a[i]);
            row.extend((0..n).map(|j| if i == j { 1 } else { 0 }));
            row
        })
        .collect();

    for col in 0..n {
        // Find a pivot row.
        let pivot = (col..n)
            .find(|&r| aug[r][col] != 0)
            .ok_or(Error::FecFailed)?;
        aug.swap(col, pivot);
        let inv_pivot = gf_inv(aug[col][col]);
        if inv_pivot != 1 {
            for v in aug[col].iter_mut() {
                *v = gf_mul(*v, inv_pivot);
            }
        }
        // Eliminate this column from every other row.
        let pivot_row = aug[col].clone();
        for (r, row) in aug.iter_mut().enumerate() {
            if r == col {
                continue;
            }
            let factor = row[col];
            if factor != 0 {
                for (v, p) in row.iter_mut().zip(&pivot_row) {
                    *v ^= gf_mul(*p, factor);
                }
            }
        }
    }
    Ok(aug.into_iter().map(|row| row[n..].to_vec()).collect())
}

/// Encode: fill the `m` coding rows (indices `k..k+m`) in `frame_buf` from
/// the `k` source rows. Rows are `stride` bytes apart, only the first
/// `unit_size` bytes of each row are meaningful.
pub fn encode(
    frame_buf: &mut [u8],
    unit_size: usize,
    stride: usize,
    k: usize,
    m: usize,
) -> Result<()> {
    if stride < unit_size || k == 0 || m == 0 || k + m > 256 {
        return Err(Error::InvalidData);
    }
    if frame_buf.len() < stride * (k + m) {
        return Err(Error::BufferTooSmall);
    }
    let matrix = cauchy_matrix(k, m);
    for (i, coeff_row) in matrix.iter().enumerate() {
        let dst_region = k + i;
        // Zero the destination row first.
        for b in 0..unit_size {
            frame_buf[stride * dst_region + b] = 0;
        }
        for (j, &coeff) in coeff_row.iter().enumerate() {
            if coeff == 0 {
                continue;
            }
            for b in 0..unit_size {
                let src = frame_buf[stride * j + b];
                let dst = &mut frame_buf[stride * dst_region + b];
                *dst ^= gf_mul(coeff, src);
            }
        }
    }
    Ok(())
}

/// Decode: recover erased rows (source or FEC) in place.
///
/// * `frame_buf` holds `k + m` rows of `stride` bytes (row `i` at `i*stride`).
/// * `erasures` lists the indices of rows whose content is invalid/garbage.
///
/// On success every source row `0..k` (and every erased FEC row) holds the
/// original data. Returns [`Error::FecFailed`] if the erasures cannot be
/// repaired (more than `m`, out of range, or a singular system).
pub fn decode(
    frame_buf: &mut [u8],
    unit_size: usize,
    stride: usize,
    k: usize,
    m: usize,
    erasures: &[usize],
) -> Result<()> {
    if stride < unit_size || k == 0 || m == 0 || k + m > 256 {
        return Err(Error::InvalidData);
    }
    if frame_buf.len() < stride * (k + m) {
        return Err(Error::BufferTooSmall);
    }
    let mut erased = vec![false; k + m];
    for &e in erasures {
        if e >= k + m || erased[e] {
            return Err(Error::FecFailed);
        }
        erased[e] = true;
    }
    if erasures.is_empty() {
        return Ok(());
    }
    if erasures.len() > m {
        return Err(Error::FecFailed);
    }

    let matrix = cauchy_matrix(k, m);
    // Row i of the full generator matrix.
    let full_row = |idx: usize| -> Vec<u8> {
        if idx < k {
            let mut row = vec![0u8; k];
            row[idx] = 1;
            row
        } else {
            matrix[idx - k].clone()
        }
    };

    // Choose k surviving rows.
    let survivors: Vec<usize> = (0..k + m).filter(|&i| !erased[i]).take(k).collect();
    if survivors.len() < k {
        return Err(Error::FecFailed);
    }
    let sub: Vec<Vec<u8>> = survivors.iter().map(|&i| full_row(i)).collect();
    let inv = invert_matrix(&sub).map_err(|_| Error::FecFailed)?;

    // Recover source rows. Work on a snapshot of the survivors so we never
    // read partially overwritten data.
    let survivor_data: Vec<Vec<u8>> = survivors
        .iter()
        .map(|&i| frame_buf[stride * i..stride * i + unit_size].to_vec())
        .collect();

    for i in 0..k {
        if !erased[i] {
            continue;
        }
        let row_off = stride * i;
        for b in 0..unit_size {
            frame_buf[row_off + b] = 0;
        }
        for (s, coeff_row) in inv[i].iter().enumerate() {
            let coeff = *coeff_row;
            if coeff == 0 {
                continue;
            }
            let src = &survivor_data[s];
            for b in 0..unit_size {
                let dst = &mut frame_buf[row_off + b];
                *dst ^= gf_mul(coeff, src[b]);
            }
        }
    }

    // Recompute erased coding rows from the now-complete source rows.
    for (i, coeff_row) in matrix.iter().enumerate() {
        let idx = k + i;
        if !erased[idx] {
            continue;
        }
        let row_off = stride * idx;
        for b in 0..unit_size {
            frame_buf[row_off + b] = 0;
        }
        for (j, &coeff) in coeff_row.iter().enumerate() {
            if coeff == 0 {
                continue;
            }
            for b in 0..unit_size {
                let src = frame_buf[stride * j + b];
                let dst = &mut frame_buf[row_off + b];
                *dst ^= gf_mul(coeff, src);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_axioms() {
        for a in 0..=255u8 {
            assert_eq!(gf_mul(a, 0), 0);
            assert_eq!(gf_mul(a, 1), a);
            if a != 0 {
                assert_eq!(gf_mul(a, gf_inv(a)), 1);
            }
        }
        for a in 1..=255u8 {
            for b in 1..=255u8 {
                assert_eq!(gf_div(gf_mul(a, b), b), a);
            }
        }
    }

    #[test]
    fn encode_decode_roundtrip() {
        let (k, m, unit) = (6usize, 3usize, 32usize);
        let stride = unit.div_ceil(16) * 16;
        let mut buf = vec![0u8; stride * (k + m)];
        for i in 0..k {
            for b in 0..unit {
                buf[stride * i + b] = ((i * 37 + b * 11 + 3) & 0xff) as u8;
            }
        }
        let mut reference = buf.clone();
        encode(&mut reference, unit, stride, k, m).unwrap();
        encode(&mut buf, unit, stride, k, m).unwrap();
        assert_eq!(buf, reference);

        for erasures in [
            vec![0usize],
            vec![5],
            vec![0, 3],
            vec![1, 4, 5],
            vec![0, 6],
            vec![2, 6, 7],
            vec![7, 8, 0],
        ] {
            let mut damaged = reference.clone();
            for &e in &erasures {
                for b in 0..unit {
                    damaged[stride * e + b] = 0x42;
                }
            }
            decode(&mut damaged, unit, stride, k, m, &erasures).unwrap();
            for i in 0..k {
                assert_eq!(
                    &damaged[stride * i..stride * i + unit],
                    &reference[stride * i..stride * i + unit],
                    "row {i} erasures {erasures:?}"
                );
            }
        }

        // Too many erasures must fail cleanly.
        let mut damaged = reference.clone();
        let erasures = [0usize, 1, 2, 3];
        assert_eq!(
            decode(&mut damaged, unit, stride, k, m, &erasures),
            Err(Error::FecFailed)
        );
    }
}
