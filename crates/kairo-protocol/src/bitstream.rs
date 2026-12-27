//! Tiny H.264 / H.265 bitstream inspector.
//!
//! The video receiver only needs two facts from the compressed stream:
//! * the SPS field `log2_max_frame_num_minus4` (H.264) or
//!   `log2_max_pic_order_cnt_lsb_minus4` (H.265), used to locate the
//!   reference-picture index inside P slices;
//! * whether a frame is an I/IDR frame or a P frame, and which reference
//!   frame a P frame uses.
//!
//! Ported from chiaki-ng's `lib/src/bitstream.c` (AGPL-3.0-only-OpenSSL).
//! The reference-frame rewriting helper for H.265 is not implemented yet
//! (chiaki returns `false` for H.264 as well).

use kairo_core::{Codec, Error, Result};

/// Classification of a coded slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceType {
    Unknown,
    I,
    P,
}

/// Parsed slice header information.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SliceInfo {
    pub slice_type: SliceType,
    /// For P slices: `0xff` if no reference could be determined.
    pub reference_frame: u32,
}

/// Locate the first Annex-B start code (`00 00 01` or `00 00 00 01`) in
/// `data` and return the offset of the NAL unit header after it.
fn find_nal_start(data: &[u8]) -> Option<usize> {
    // Only look at the beginning, like chiaki's skip_startcode.
    let limit = data.len().min(64 + 4);
    let mut i = 0;
    while i + 3 <= limit {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some(i + 3);
        }
        i += 1;
    }
    None
}

/// Locate the next start code after `from` (used to skip H.265 VPS NALs).
fn find_next_nal_start(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some(i + 3);
        }
        i += 1;
    }
    None
}

/// Convert a NAL unit payload (starting at the NAL header) to RBSP by
/// removing emulation prevention bytes (`00 00 03` -> `00 00`).
fn nal_to_rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0u32;
    for &b in nal {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

/// MSB-first bit reader over an RBSP byte buffer.
struct BitReader {
    data: Vec<u8>,
    bitpos: usize,
}

impl BitReader {
    fn new(rbsp: Vec<u8>) -> Self {
        Self {
            data: rbsp,
            bitpos: 0,
        }
    }

    fn bits_left(&self) -> usize {
        self.data.len() * 8 - self.bitpos.min(self.data.len() * 8)
    }

    /// Read `n` bits (0..=32) as an unsigned integer.
    fn u(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if n > 32 || self.bits_left() < n as usize {
            return None;
        }
        let mut v: u32 = 0;
        for _ in 0..n {
            let byte = self.data[self.bitpos >> 3];
            let bit = (byte >> (7 - (self.bitpos & 7))) & 1;
            v = (v << 1) | bit as u32;
            self.bitpos += 1;
        }
        Some(v)
    }

    fn skip(&mut self, n: u32) -> Option<()> {
        self.u(n).map(|_| ())
    }

    /// Read an unsigned Exp-Golomb coded value.
    fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0u32;
        loop {
            let b = self.u(1)?;
            if b == 1 {
                break;
            }
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        let rest = self.u(zeros)?;
        Some(((1u32 << zeros) - 1).wrapping_add(rest))
    }
}

/// Parser state for one video stream (stores SPS-derived bit widths).
#[derive(Debug, Clone)]
pub struct Bitstream {
    codec: Codec,
    log2_max_frame_num_minus4: u32,
    log2_max_pic_order_cnt_lsb_minus4: u32,
}

impl Bitstream {
    pub fn new(codec: Codec) -> Self {
        Self {
            codec,
            log2_max_frame_num_minus4: 0,
            log2_max_pic_order_cnt_lsb_minus4: 0,
        }
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// Parse the codec header (SPS) contained in a video profile header.
    pub fn parse_header(&mut self, data: &[u8]) -> Result<()> {
        if self.codec.is_h265() {
            self.header_h265(data)
        } else {
            self.header_h264(data)
        }
    }

    /// Parse the first coded slice of a complete access unit.
    pub fn parse_slice(&self, data: &[u8]) -> Result<SliceInfo> {
        if self.codec.is_h265() {
            self.slice_h265(data)
        } else {
            self.slice_h264(data)
        }
    }

    fn header_h264(&mut self, data: &[u8]) -> Result<()> {
        let nal_off = find_nal_start(data).ok_or(Error::InvalidData)?;
        let nal = &data[nal_off..];
        if nal.is_empty() {
            return Err(Error::BufferTooSmall);
        }
        let nal_unit_type = nal[0] & 0x1f;
        if nal_unit_type != 7 {
            return Err(Error::InvalidData);
        }
        let mut r = BitReader::new(nal_to_rbsp(&nal[1..]));
        let profile_idc = r.u(8).ok_or(Error::BufferTooSmall)?;
        r.skip(8).ok_or(Error::BufferTooSmall)?; // constraint flags + reserved
        r.skip(8).ok_or(Error::BufferTooSmall)?; // level_idc
        r.ue().ok_or(Error::BufferTooSmall)?; // seq_parameter_set_id
        if matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            if r.ue().ok_or(Error::BufferTooSmall)? == 3 {
                r.skip(1).ok_or(Error::BufferTooSmall)?; // separate_colour_plane_flag
            }
            r.ue().ok_or(Error::BufferTooSmall)?; // bit_depth_luma_minus8
            r.ue().ok_or(Error::BufferTooSmall)?; // bit_depth_chroma_minus8
            r.skip(1).ok_or(Error::BufferTooSmall)?; // qpprime_y_zero_transform_bypass_flag
            if r.u(1).ok_or(Error::BufferTooSmall)? == 1 {
                return Err(Error::NotSupported("SPS scaling matrices".into()));
            }
        }
        let log2 = r.ue().ok_or(Error::BufferTooSmall)?;
        if log2 > 12 {
            return Err(Error::InvalidData);
        }
        self.log2_max_frame_num_minus4 = log2;
        Ok(())
    }

    fn header_h265(&mut self, data: &[u8]) -> Result<()> {
        let mut pos = 0usize;
        loop {
            let nal_off = find_nal_start(&data[pos..])
                .map(|o| pos + o)
                .ok_or(Error::InvalidData)?;
            let nal = &data[nal_off..];
            if nal.len() < 2 {
                return Err(Error::BufferTooSmall);
            }
            let nal_unit_type = (nal[0] >> 1) & 0x3f;
            if nal_unit_type == 32 {
                // VPS: skip to the next NAL unit.
                pos = find_next_nal_start(data, nal_off + 2).ok_or(Error::InvalidData)?;
                continue;
            }
            if nal_unit_type != 33 {
                return Err(Error::InvalidData);
            }
            let mut r = BitReader::new(nal_to_rbsp(&nal[2..]));
            // sps_video_parameter_set_id(4), max_sub_layers_minus1(3),
            // temporal_id_nesting_flag(1)
            r.skip(8).ok_or(Error::BufferTooSmall)?;
            // general profile/tier/idc (8), compatibility flags (32),
            // constraint flags (4), reserved (32+11+1), level_idc (8)
            r.skip(8 + 32 + 4 + 32 + 11 + 1 + 8)
                .ok_or(Error::BufferTooSmall)?;
            r.ue().ok_or(Error::BufferTooSmall)?; // sps_seq_parameter_set_id
            if r.ue().ok_or(Error::BufferTooSmall)? == 3 {
                r.skip(1).ok_or(Error::BufferTooSmall)?; // separate_colour_plane_flag
            }
            r.ue().ok_or(Error::BufferTooSmall)?; // pic_width_in_luma_samples
            r.ue().ok_or(Error::BufferTooSmall)?; // pic_height_in_luma_samples
            if r.u(1).ok_or(Error::BufferTooSmall)? == 1 {
                for _ in 0..4 {
                    r.ue().ok_or(Error::BufferTooSmall)?;
                }
            }
            r.ue().ok_or(Error::BufferTooSmall)?; // bit_depth_luma_minus8
            r.ue().ok_or(Error::BufferTooSmall)?; // bit_depth_chroma_minus8
            let log2 = r.ue().ok_or(Error::BufferTooSmall)?;
            if log2 > 12 {
                return Err(Error::InvalidData);
            }
            self.log2_max_pic_order_cnt_lsb_minus4 = log2;
            return Ok(());
        }
    }

    fn slice_h264(&self, data: &[u8]) -> Result<SliceInfo> {
        let nal_off = find_nal_start(data).ok_or(Error::InvalidData)?;
        let nal = &data[nal_off..];
        if nal.is_empty() {
            return Err(Error::BufferTooSmall);
        }
        let nal_unit_type = nal[0] & 0x1f;
        if nal_unit_type != 1 && nal_unit_type != 5 {
            return Err(Error::InvalidData);
        }
        let mut r = BitReader::new(nal_to_rbsp(&nal[1..]));
        r.ue().ok_or(Error::BufferTooSmall)?; // first_mb_in_slice
        let slice_type = match r.ue().ok_or(Error::BufferTooSmall)? {
            0 | 5 => SliceType::P,
            2 | 7 => SliceType::I,
            _ => SliceType::Unknown,
        };
        let mut info = SliceInfo {
            slice_type,
            reference_frame: 0xff,
        };
        if nal_unit_type == 1 {
            info.reference_frame = 0;
            r.ue().ok_or(Error::BufferTooSmall)?; // pic_parameter_set_id
            r.skip(self.log2_max_frame_num_minus4 + 4)
                .ok_or(Error::BufferTooSmall)?; // frame_num
            if r.u(1).ok_or(Error::BufferTooSmall)? == 1 {
                // num_ref_idx_active_override_flag
                if r.u(1).ok_or(Error::BufferTooSmall)? == 1 {
                    r.ue().ok_or(Error::BufferTooSmall)?; // num_ref_idx_l0_active_minus1
                }
            }
            if r.u(1).ok_or(Error::BufferTooSmall)? == 1 {
                // ref_pic_list_modification_flag_l0
                let mut i = 0;
                let mut idc = r.ue().ok_or(Error::BufferTooSmall)?;
                while i < 3 {
                    i += 1;
                    if idc == 0 {
                        info.reference_frame = r.ue().ok_or(Error::BufferTooSmall)?;
                    } else if idc < 3 {
                        r.ue().ok_or(Error::BufferTooSmall)?;
                    } else if idc == 3 {
                        return Ok(info);
                    } else {
                        break;
                    }
                    idc = r.ue().ok_or(Error::BufferTooSmall)?;
                }
                // Ran out of modification entries without idc == 3.
                return Err(Error::InvalidData);
            }
        }
        Ok(info)
    }

    fn slice_h265(&self, data: &[u8]) -> Result<SliceInfo> {
        let nal_off = find_nal_start(data).ok_or(Error::InvalidData)?;
        let nal = &data[nal_off..];
        if nal.len() < 2 {
            return Err(Error::BufferTooSmall);
        }
        let nal_unit_type = (nal[0] >> 1) & 0x3f;
        if nal_unit_type != 1 && nal_unit_type != 20 {
            return Err(Error::InvalidData);
        }
        let mut r = BitReader::new(nal_to_rbsp(&nal[2..]));
        let first_slice = r.u(1).ok_or(Error::BufferTooSmall)?;
        if nal_unit_type == 20 {
            r.skip(1).ok_or(Error::BufferTooSmall)?; // no_output_of_prior_pics_flag
        }
        r.ue().ok_or(Error::BufferTooSmall)?; // slice_pic_parameter_set_id
        if first_slice == 0 {
            r.ue().ok_or(Error::BufferTooSmall)?; // slice_segment_address
        }
        let slice_type = match r.ue().ok_or(Error::BufferTooSmall)? {
            1 => SliceType::P,
            2 => SliceType::I,
            _ => SliceType::Unknown,
        };
        let mut info = SliceInfo {
            slice_type,
            reference_frame: 0xff,
        };
        if nal_unit_type == 1 {
            r.skip(self.log2_max_pic_order_cnt_lsb_minus4 + 4)
                .ok_or(Error::BufferTooSmall)?; // slice_pic_order_cnt_lsb
            if r.u(1).ok_or(Error::BufferTooSmall)? == 0 {
                // short_term_ref_pic_set_sps_flag == 0
                let num_negative_pics = r.ue().ok_or(Error::BufferTooSmall)?;
                if num_negative_pics > 16 {
                    return Err(Error::InvalidData);
                }
                r.ue().ok_or(Error::BufferTooSmall)?; // num_positive_pics
                for i in 0..num_negative_pics {
                    r.ue().ok_or(Error::BufferTooSmall)?; // delta_poc_s0_minus1[i]
                    if r.u(1).ok_or(Error::BufferTooSmall)? == 1 {
                        info.reference_frame = i;
                        break;
                    }
                }
            }
        }
        Ok(info)
    }

    /// Rewrite the reference frame index of a P slice (H.265 only; not
    /// implemented yet, returns `false` like chiaki does for H.264).
    pub fn set_reference_frame(&self, _data: &mut [u8], _reference_frame: u32) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    // Real NAL units from chiaki's video test vectors (after the per-unit
    // 2-byte padding prefix used by the frame processor).
    fn nalu_0() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(
            "AAMAAAABZYiAhn8AL8gD/wh+/miASsv/rw5fm2PYQAAAAwAAAwAFIc42jXIHLchAAAe8A/i2oRmALiO8cB3sEzDosBxyZyFg4KK5rAXoBy0/2EfQAAADAAADAAADAAADAAADAAADAAJq",
        ).unwrap()
    }
    fn nalu_2() -> Vec<u8> {
        base64::engine::general_purpose::STANDARD.decode(
            "AAAAAAABQZoEQi+f4ASkBP/8QW9nJreZ4mlZxu8ZpWqn5dJ7r5pgZIDO0Xv/92AQqshFvRlthKWIEKvbIzWJBTYXkJnzMA+cUNmFVzuBy/0S3aXhO4JsKeQ9q+RAFEm7BECnIqes7Jega69fgZxDsrkfaPNBnbOoX09JcVBFhqBMphwqvpRp/nX8qKy/AN62KakIV7x/qeHcffPA3GfCmX3u2GkyzZnZ79/ALMjifQmc4vPl6B9BdPWZ0U398+tOpqfo0CVWTezXWRC4eFwt0szP3khlpTUiAtHd9vKsL0oaUUMkOn09IlL6Ew7j26PQYyBP+IJ3BIpkpKuwWRqwf2bghibYwmxuzNHQ4MB3RJQURYJwoA8nWUxkicMmMRWhYZ5aK15AxePoq54R39Cz36S3unOYPuHFmSAcywix/J56q4CncP1vzYI9s3vaGVKCaIPbEXA13bXqcyVmf4w8jNi64WsprCjLtbaolk1GUu+f09w04Da7L4RVuUaWQgwaI6RBMbm95APiJDQ4Sd7PJsO+5sSRcgvTES9NVFZI49YjuyLkybuBK9i5FHGnwWHIoaXWviOQbH3gkT5otSbINDjFEr7nwekD0o8DOFRHZw+CLMflTSxvYzdjlsaKu2gOQYTFeai74nuksGgIw8MMMnTh/CN6K79I9V+S1nXIsOikvO9+dbIMPb+3ldyotYPsKdVtwnGlVKDYIdB4LGvTFSAzPgvoS2LfU2qj1P3TRv+zOLPRTw9SgQ/8h1si8iL4jXIdzSB7HQyFtl4k7wEqOTATVt48VRuoH4bEEzH8OnQx9SOxeP4KPLpOx7mU/5dUvCxOKhJPoEwPwQQs2u4GEZKESbbWo4pTo0NeEpGcK9pMJn/sR8Ylq2vcuP+gDF+cHAsbK6C9H6KdxDgt5Q+9y4C3V0MzakhYz5dlYs7zUplr7fcn+Qo/S232G4UJHnAndmCAHyuM9RPrlBRr6Nk4pw7GLRkeB4cQ0D8zLZvDKJD0Lwf4eTBmmaAyKLKmwPdGF5jr1qaYRxL2vEa6CySczQf2guYd9SGNejSo8HNbR+dzlVuk6zBpEseMJFVKkVADb3v27HGjYRWaOCZoQkR+rqGCnQBlK8y0KceVA0AoUXxP+lSEc/OEbRLQv8JOgWGbTLJMu3ep4awMf2c2av7AR2IEIIg/aJKA03k+L2kpNG6HrcDEu42rP/CFNoAtehW07g1fNXr+DVcTuAeyT77eSG9U6ZyQjBAChCSQaEjUevWV3f/w9ZDwbNCxWr0SMVqbSctBnpgmwtXuBRasXRT60JSXFV43pwhkXK19xq0Gj4uAzjDZPqi7vWsZz5dI/J0uBN4MgLxyITTn9T1a8b2Wecd2pIH7/lGHhPuDoeZy6DTHAbatXWIil1kuBFoM0Kr5aJMfloWaX7jyRO7n1KaDBNe1+wcYnco4/UEcyMj7QRBM1QlTupyMdOXMLluozoBLedM6SYDiBurcr5azqBC7RBOFSSKyHEn4h/VpK7eJnfSAAUkU8ktGpdAyfMbWrVjhxCz5uFc+ii2WNXfIW6h9bDvuvork1bT6qnNQi5/g7IwY3kWaEsrvFkwdh7LgWYFcMn32OIxnsRpHl2tUlNeWl3TegKndWViJ5llJ3tI/n/cm8J8g/EMpjssofaqFhYK+vJhTaBif5YvGQWIfBO+2FifcgKuLtMqJhf4Woro72Dklm92PWviukYH++WzOxC5DAIvN4JStGV4pDal1oXPS0za88Jm5+XyJzVAMjNC2CnDA1MQkof7mvRl5JAxNOQgeWnZ2SQ9Y1/Xh2MDCctvTmgcqIsqOEAlKls1piFc0RBykzwuseAy6qorZvxQ910O2cjdhxX/8Ktk=",
        ).unwrap()
    }

    #[test]
    fn h264_sps_and_idr_slice_from_real_stream() {
        let mut bs = Bitstream::new(Codec::H264);
        // The profile header (not part of the AV packets) carries the SPS;
        // use a baseline SPS with log2_max_frame_num_minus4 = 0.
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0xe0];
        bs.parse_header(&sps).unwrap();
        assert_eq!(bs.log2_max_frame_num_minus4, 0);

        // nalu_0 is an IDR slice (type 5) -> I slice.
        let slice = bs.parse_slice(&nalu_0()).unwrap();
        assert_eq!(slice.slice_type, SliceType::I);
        assert_eq!(slice.reference_frame, 0xff);

        // nalu_2 is a non-IDR P slice (type 1) from the real console stream.
        let slice = bs.parse_slice(&nalu_2()).unwrap();
        assert_eq!(slice.slice_type, SliceType::P);
    }

    #[test]
    fn h264_p_slice_synthetic() {
        // Build a synthetic SPS + P slice to exercise the P-slice parser.
        // SPS: profile 66 (baseline), constraints 0, level 30, sps_id 0,
        // log2_max_frame_num_minus4 = 0 -> bits:
        // 0x42 0x00 0x1e (profile/constraint/level)
        // then ue(0)=1 (sps_id), ue(0)=1 (log2_max_frame_num_minus4)
        // followed by rbsp_stop_one_bit -> 0b1_1_1_00000 = 0xE0
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0xe0];
        let mut bs = Bitstream::new(Codec::H264);
        bs.parse_header(&sps).unwrap();
        assert_eq!(bs.log2_max_frame_num_minus4, 0);

        // P slice (nal type 1): first_mb ue(0)=1, slice_type ue(0)=1,
        // pps_id ue(0)=1, frame_num 4 bits = 0b0010, override flag 0,
        // ref_pic_list_modification_flag_l0 = 0.
        // Bits: 1 1 1 0010 0 0 -> 1110_0100 = 0xE4
        let slice = [0, 0, 1, 0x41, 0xe4, 0x00];
        let info = bs.parse_slice(&slice).unwrap();
        assert_eq!(info.slice_type, SliceType::P);
        assert_eq!(info.reference_frame, 0);

        // Same slice but with ref_pic_list_modification selecting abs_diff 2:
        // first_mb 1, slice_type 1, pps 1, frame_num 0010, override 0,
        // flag 1, idc ue(0)=1, abs_diff ue(2)=011, then idc ue(3)=00100
        // bits: 1 1 1 0010 0 1 1 011 00100 = 1110_0101 1011_0010 0
        let slice = [0, 0, 1, 0x41, 0xe4, 0xd9, 0x00];
        let info = bs.parse_slice(&slice).unwrap();
        assert_eq!(info.slice_type, SliceType::P);
        assert_eq!(info.reference_frame, 2);
    }

    #[test]
    fn rejects_non_sps_header() {
        let mut bs = Bitstream::new(Codec::H264);
        assert!(bs.parse_header(&nalu_0()).is_err()); // IDR slice, not SPS
        let sps = [0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0xe0];
        assert!(Bitstream::new(Codec::H264).parse_slice(&sps).is_err()); // SPS, not slice
    }
}
