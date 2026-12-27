//! Video frame assembly with Cauchy Reed-Solomon FEC recovery.
//!
//! A frame arrives as `units_in_frame_total` units: the first
//! `units_in_frame_total - units_in_frame_fec` are source units, the rest
//! are FEC units. Every source unit starts with a 16-bit big-endian padding
//! value; the actual NAL data is the unit minus that padding (and minus the
//! 2-byte length field itself). When source units are missing, the FEC units
//! are used to reconstruct them.
//!
//! Ported from chiaki-ng's `lib/src/frameprocessor.c` (AGPL-3.0-only-OpenSSL).

use kairo_core::{Error, Result};
use kairo_crypto::fec;

use crate::takion::AvPacket;

/// Maximum number of units in one frame (source + FEC).
pub const UNIT_SLOTS_MAX: usize = 512;

/// Running stream statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub frames: u64,
    pub bytes: u64,
}

impl StreamStats {
    pub fn reset(&mut self) {
        self.frames = 0;
        self.bytes = 0;
    }

    /// Account one complete frame of `size` bytes.
    pub fn frame(&mut self, size: usize) {
        self.frames += 1;
        self.bytes += size as u64;
    }

    /// Average bitrate in bits/s at the given frame rate.
    pub fn bitrate(&self, framerate: u64) -> u64 {
        if self.frames == 0 {
            return 0;
        }
        self.bytes.saturating_mul(8).saturating_mul(framerate) / self.frames
    }
}

/// Outcome of [`FrameProcessor::flush`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushResult {
    /// All source units were received.
    Success,
    /// Some source units were missing but FEC reconstructed them.
    FecSuccess,
    /// Source units were missing and FEC could not reconstruct them.
    FecFailed,
    /// Nothing to flush (no frame allocated, already flushed, ...).
    Failed,
}

/// Assembles the units of the current video frame.
#[derive(Debug, Default)]
pub struct FrameProcessor {
    frame_buf: Vec<u8>,
    buf_size_per_unit: usize,
    buf_stride_per_unit: usize,
    units_source_expected: usize,
    units_fec_expected: usize,
    units_source_received: usize,
    units_fec_received: usize,
    /// Size of each unit slot as received (0 = missing).
    unit_slots: Vec<usize>,
    flushed: bool,
    /// Frame statistics for the current measurement interval.
    pub stream_stats: StreamStats,
}

impl FrameProcessor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn units_source_expected(&self) -> usize {
        self.units_source_expected
    }

    pub fn units_source_received(&self) -> usize {
        self.units_source_received
    }

    pub fn units_fec_expected(&self) -> usize {
        self.units_fec_expected
    }

    pub fn units_fec_received(&self) -> usize {
        self.units_fec_received
    }

    /// True once enough units (source + FEC) are present to attempt a flush.
    pub fn flush_possible(&self) -> bool {
        self.units_source_received + self.units_fec_received >= self.units_source_expected
    }

    /// Start assembling a new frame from the first packet of that frame.
    ///
    /// `data` is the (decrypted) unit payload of `packet`.
    pub fn alloc_frame(&mut self, packet: &AvPacket, data: &[u8]) -> Result<()> {
        if packet.units_in_frame_total < packet.units_in_frame_fec {
            return Err(Error::InvalidData);
        }
        self.flushed = false;
        self.units_source_expected =
            (packet.units_in_frame_total - packet.units_in_frame_fec) as usize;
        self.units_fec_expected = packet.units_in_frame_fec.max(1) as usize;

        let mut buf_size_per_unit = data.len();
        if packet.is_video && (packet.unit_index as usize) < self.units_source_expected {
            if data.len() < 2 {
                return Err(Error::BufferTooSmall);
            }
            buf_size_per_unit += u16::from_be_bytes([data[0], data[1]]) as usize;
        }
        self.buf_size_per_unit = buf_size_per_unit;
        self.buf_stride_per_unit = buf_size_per_unit.div_ceil(0x10) * 0x10;
        if self.buf_size_per_unit == 0 {
            return Err(Error::BufferTooSmall);
        }

        self.units_source_received = 0;
        self.units_fec_received = 0;

        let slots = self.units_source_expected + self.units_fec_expected;
        if slots > UNIT_SLOTS_MAX {
            return Err(Error::InvalidData);
        }
        self.unit_slots.clear();
        self.unit_slots.resize(slots, 0);
        let frame_buf_size = slots * self.buf_stride_per_unit;
        self.frame_buf.clear();
        self.frame_buf.resize(frame_buf_size, 0);
        Ok(())
    }

    /// Store one received unit. `data` is the (decrypted) unit payload.
    pub fn put_unit(&mut self, packet: &AvPacket, data: &[u8]) -> Result<()> {
        let unit_index = packet.unit_index as usize;
        if packet.unit_index >= packet.units_in_frame_total || unit_index >= self.unit_slots.len() {
            return Err(Error::InvalidData);
        }
        if data.is_empty() || data.len() > self.buf_size_per_unit {
            return Err(Error::InvalidData);
        }
        if self.unit_slots[unit_index] != 0 {
            // Duplicate unit.
            return Err(Error::InvalidData);
        }
        self.unit_slots[unit_index] = data.len();
        if !self.flushed {
            let off = unit_index * self.buf_stride_per_unit;
            self.frame_buf[off..off + data.len()].copy_from_slice(data);
        }
        if unit_index < self.units_source_expected {
            self.units_source_received += 1;
        } else {
            self.units_fec_received += 1;
        }
        Ok(())
    }

    /// Push this frame's unit statistics into `stats` (generation-based).
    pub fn report_packet_stats(&self, stats: &mut PacketStats) {
        let received = (self.units_source_received + self.units_fec_received) as u64;
        let expected = (self.units_source_expected + self.units_fec_expected) as u64;
        stats.push_generation(received, expected.saturating_sub(received));
    }

    fn fec(&mut self) -> Result<()> {
        let total = self.units_source_expected + self.units_fec_expected;
        let erasures: Vec<usize> = (0..total).filter(|&i| self.unit_slots[i] == 0).collect();
        fec::decode(
            &mut self.frame_buf,
            self.buf_size_per_unit,
            self.buf_stride_per_unit,
            self.units_source_expected,
            self.units_fec_expected,
            &erasures,
        )?;
        // Restore unit sizes from the padding field at the start of each
        // reconstructed source unit.
        for i in 0..self.units_source_expected {
            let off = self.buf_stride_per_unit * i;
            if off + 2 > self.frame_buf.len() {
                break;
            }
            let padding =
                u16::from_be_bytes([self.frame_buf[off], self.frame_buf[off + 1]]) as usize;
            if padding >= self.buf_size_per_unit {
                continue;
            }
            self.unit_slots[i] = self.buf_size_per_unit - padding;
        }
        Ok(())
    }

    /// Finish the current frame, recovering missing units via FEC if needed.
    ///
    /// Returns the flush result and the concatenated Annex-B access unit
    /// (owned copy; empty on failure). The processor must be reset by
    /// [`Self::alloc_frame`] before assembling the next frame.
    pub fn flush(&mut self) -> (FlushResult, Vec<u8>) {
        if self.units_source_expected == 0 || self.flushed {
            return (FlushResult::Failed, Vec::new());
        }
        self.flushed = true;
        let mut result = FlushResult::Success;
        if self.units_source_received < self.units_source_expected {
            result = match self.fec() {
                Ok(()) => FlushResult::FecSuccess,
                Err(_) => FlushResult::FecFailed,
            };
        }

        if result == FlushResult::FecFailed {
            // Do not hand out a partially assembled frame.
            return (result, Vec::new());
        }

        let mut cur = 0usize;
        for i in 0..self.units_source_expected {
            let data_size = self.unit_slots.get(i).copied().unwrap_or(0);
            if data_size < 2 {
                continue;
            }
            let part_size = data_size - 2;
            let src = i * self.buf_stride_per_unit + 2;
            if src + part_size > self.frame_buf.len() {
                continue;
            }
            self.frame_buf.copy_within(src..src + part_size, cur);
            cur += part_size;
        }
        self.stream_stats.frame(cur);
        let frame = self.frame_buf[..cur].to_vec();
        (result, frame)
    }
}

/// Simple packet statistics (generation- and sequence-based).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PacketStats {
    gen_received: u64,
    gen_lost: u64,
    seq_min: u16,
    seq_max: u16,
    seq_received: u64,
}

impl PacketStats {
    pub fn push_generation(&mut self, received: u64, lost: u64) {
        self.gen_received += received;
        self.gen_lost += lost;
    }

    pub fn push_seq(&mut self, seq_num: u16) {
        self.seq_received += 1;
        if kairo_core::seq::seq16_gt(seq_num, self.seq_max) {
            self.seq_max = seq_num;
        }
    }

    /// Return `(received, lost)` totals, optionally resetting the window.
    pub fn get(&mut self, reset: bool) -> (u64, u64) {
        let seq_diff = self.seq_max.wrapping_sub(self.seq_min) as u64;
        let seq_lost = if self.seq_received > seq_diff {
            seq_diff
        } else {
            seq_diff - self.seq_received
        };
        let received = self.gen_received + self.seq_received;
        let lost = self.gen_lost + seq_lost;
        if reset {
            self.gen_received = 0;
            self.gen_lost = 0;
            self.seq_min = self.seq_max;
            self.seq_received = 0;
        }
        (received, lost)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_packet(unit_index: u16, total: u16, fec: u16) -> AvPacket {
        AvPacket {
            is_video: true,
            unit_index,
            units_in_frame_total: total,
            units_in_frame_fec: fec,
            ..Default::default()
        }
    }

    #[test]
    fn frame_assembly_without_fec() {
        let mut fp = FrameProcessor::new();
        // Three source units; each unit is [padding: u16][part].
        let parts: [&[u8]; 3] = [b"hello ", b"world", b"!"];
        let mut units: Vec<Vec<u8>> = parts
            .iter()
            .map(|p| {
                let mut u = Vec::new();
                u.extend_from_slice(&2u16.to_be_bytes()); // padding = 2 (the length field itself)
                u.extend_from_slice(p);
                u
            })
            .collect();
        // First packet allocates the frame.
        let p0 = video_packet(0, 3, 0);
        fp.alloc_frame(&p0, &units[0]).unwrap();
        fp.put_unit(&p0, &units[0]).unwrap();
        assert!(!fp.flush_possible());
        let p1 = video_packet(1, 3, 0);
        fp.put_unit(&p1, &units[1]).unwrap();
        let p2 = video_packet(2, 3, 0);
        fp.put_unit(&p2, &units[2]).unwrap();
        assert!(fp.flush_possible());
        let (res, frame) = fp.flush();
        assert_eq!(res, FlushResult::Success);
        assert_eq!(frame, b"hello world!");
        assert_eq!(fp.stream_stats.frames, 1);
        assert_eq!(fp.stream_stats.bytes, 12);
        // Second flush without allocating a new frame fails.
        assert_eq!(fp.flush().0, FlushResult::Failed);
        units.clear();
    }

    #[test]
    fn frame_assembly_with_fec_recovery() {
        // 4 source units + 2 FEC units, unit size 24 bytes; lose units 1 and 3.
        let (k, m, unit_size) = (4usize, 2usize, 24usize);
        let stride = unit_size.div_ceil(16) * 16;
        let mut buf = vec![0u8; stride * (k + m)];
        let mut reference_parts: Vec<Vec<u8>> = Vec::new();
        for i in 0..k {
            // unit = [padding = 2][part of 22 bytes]; total unit size = 24.
            let mut unit = Vec::with_capacity(unit_size);
            unit.extend_from_slice(&2u16.to_be_bytes());
            let part: Vec<u8> = (0..unit_size - 2)
                .map(|b| (i * 31 + b * 7 + 1) as u8)
                .collect();
            reference_parts.push(part.clone());
            unit.extend_from_slice(&part);
            buf[stride * i..stride * i + unit_size].copy_from_slice(&unit);
        }
        // Encode FEC over the padded rows.
        fec::encode(&mut buf, unit_size, stride, k, m).unwrap();

        let mut fp = FrameProcessor::new();
        let total = (k + m) as u16;
        let fec_count = m as u16;
        let mut lost = false;
        for i in 0..(k + m) {
            let p = video_packet(i as u16, total, fec_count);
            let data = &buf[stride * i..stride * i + unit_size];
            if i == 0 {
                fp.alloc_frame(&p, data).unwrap();
            }
            if i == 1 || i == 3 {
                lost = true;
                continue;
            }
            fp.put_unit(&p, data).unwrap();
        }
        assert!(lost);
        assert!(fp.flush_possible());
        let (res, frame) = fp.flush();
        assert_eq!(res, FlushResult::FecSuccess);
        let expected: Vec<u8> = reference_parts.concat();
        assert_eq!(frame, expected);
    }

    #[test]
    fn fec_failure_is_reported() {
        // 4 source units + 1 FEC unit, lose 2 source units -> unrecoverable.
        let (k, m, unit_size) = (4usize, 1usize, 16usize);
        let stride = 16;
        let mut fp = FrameProcessor::new();
        let total = (k + m) as u16;
        let unit = {
            let mut u = vec![0u8; unit_size];
            u[0..2].copy_from_slice(&2u16.to_be_bytes());
            u
        };
        let p = video_packet(0, total, m as u16);
        fp.alloc_frame(&p, &unit).unwrap();
        fp.put_unit(&p, &unit).unwrap();
        let p2 = video_packet(2, total, m as u16);
        fp.put_unit(&p2, &unit).unwrap();
        let p4 = video_packet(4, total, m as u16);
        fp.put_unit(&p4, &unit).unwrap();
        let (res, frame) = fp.flush();
        assert_eq!(res, FlushResult::FecFailed);
        assert!(frame.is_empty());
        let _ = stride;
    }

    #[test]
    fn packet_stats_accounting() {
        let mut stats = PacketStats::default();
        stats.push_generation(5, 1);
        stats.push_seq(1);
        stats.push_seq(2);
        stats.push_seq(4);
        let (received, lost) = stats.get(true);
        // gen: 5 received, 1 lost; seq: max 4, min 0 -> diff 4, received 3 -> lost 1.
        assert_eq!(received, 8);
        assert_eq!(lost, 2);
        // Reset starts a new window at seq_max.
        stats.push_seq(5);
        let (received, lost) = stats.get(false);
        assert_eq!((received, lost), (1, 0));
    }
}
