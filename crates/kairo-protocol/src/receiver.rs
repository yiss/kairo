//! Video and audio stream receivers.
//!
//! The receivers sit on top of the Takion AV packets: they reassemble video
//! frames (with FEC), keep track of reference frames and IDR requests, and
//! reorder audio frames through a small jitter buffer with packet-loss
//! concealment.
//!
//! Ported from chiaki-ng's `lib/src/videoreceiver.c` and
//! `lib/src/audioreceiver.c` (AGPL-3.0-only-OpenSSL).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use kairo_core::{Codec, seq};

use crate::bitstream::{Bitstream, SliceType};
use crate::frame::{FlushResult, FrameProcessor, PacketStats};
use crate::takion::AvPacket;

/// How often a still-pending IDR request is retried.
const VIDEO_IDR_RETRY_INTERVAL: Duration = Duration::from_millis(1000);
/// Number of audio frames buffered before playback starts (~80 ms at 10 ms/frame).
/// PSN RTT is commonly ~40-50 ms, so a 30 ms prefill caused frequent
/// underruns/cutoffs on real PS5 streams; 80 ms absorbs typical jitter.
const AUDIO_JITTER_PREFILL: usize = 8;
/// Number of slots in the audio jitter buffer.
const AUDIO_JITTER_BUFFER_SIZE: usize = 64;

/// One video profile announced by the console in `StreamInfo`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoProfileHeader {
    pub width: u32,
    pub height: u32,
    /// SPS/PPS header (Annex-B) for this profile.
    pub header: Vec<u8>,
}

/// Events produced by the video receiver. The caller is responsible for
/// forwarding `CorruptFrames`/`RequestIdr` to the console and for decoding
/// `Frame` data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoEvent {
    /// The adaptive stream switched to another profile; decode `header`
    /// before the next frame.
    ProfileSwitched { profile_index: u8, header: Vec<u8> },
    /// A complete access unit (Annex-B H.264/H.265).
    Frame {
        frame_index: u16,
        data: Vec<u8>,
        fec_recovered: bool,
        frames_lost: i32,
    },
    /// Frames `start..=end` are missing/corrupt and should be reported.
    CorruptFrames { start: u16, end: u16 },
    /// An IDR frame should be requested (`retry` = a previous request is
    /// still outstanding).
    RequestIdr { retry: bool },
    /// FEC failed for a frame (emitted when IDR-on-FEC-failure is enabled).
    FecFailure {
        frame_index: i32,
        idr_request_sent: bool,
    },
}

/// Reassembles video frames and tracks decoder state.
pub struct VideoReceiver {
    profiles: Vec<VideoProfileHeader>,
    profile_cur: i32,
    frame_index_cur: i32,
    frame_index_prev: i32,
    frame_index_prev_complete: u16,
    frame_processor: FrameProcessor,
    frames_lost: i32,
    frames_lost_total: i32,
    /// Most recent reference frames (newest at the back).
    reference_frames: VecDeque<i32>,
    bitstream: Bitstream,
    waiting_for_idr: bool,
    idr_request_last: Option<Instant>,
    enable_idr_on_fec_failure: bool,
    /// Packet statistics for the current interval.
    pub packets: PacketStats,
}

impl VideoReceiver {
    pub fn new(codec: Codec) -> Self {
        Self {
            profiles: Vec::new(),
            profile_cur: -1,
            frame_index_cur: -1,
            frame_index_prev: -1,
            frame_index_prev_complete: 0,
            frame_processor: FrameProcessor::new(),
            frames_lost: 0,
            frames_lost_total: 0,
            reference_frames: VecDeque::with_capacity(16),
            bitstream: Bitstream::new(codec),
            waiting_for_idr: false,
            idr_request_last: None,
            enable_idr_on_fec_failure: false,
            packets: PacketStats::default(),
        }
    }

    pub fn enable_idr_on_fec_failure(&mut self, enable: bool) {
        self.enable_idr_on_fec_failure = enable;
    }

    /// Set the profiles received in `StreamInfo` (only accepted once).
    pub fn set_profiles(&mut self, profiles: Vec<VideoProfileHeader>) {
        if !self.profiles.is_empty() {
            return;
        }
        self.profiles = profiles;
    }

    pub fn profiles(&self) -> &[VideoProfileHeader] {
        &self.profiles
    }

    pub fn frames_lost_total(&self) -> i32 {
        self.frames_lost_total
    }

    pub fn waiting_for_idr(&self) -> bool {
        self.waiting_for_idr
    }

    pub fn frame_processor(&self) -> &FrameProcessor {
        &self.frame_processor
    }

    pub fn frame_processor_mut(&mut self) -> &mut FrameProcessor {
        &mut self.frame_processor
    }

    fn set_waiting_for_idr(&mut self, waiting: bool) {
        self.waiting_for_idr = waiting;
        if waiting {
            self.idr_request_last = Some(Instant::now());
        }
    }

    fn retry_idr_request(&mut self, events: &mut Vec<VideoEvent>) {
        if !self.waiting_for_idr {
            return;
        }
        let due = self
            .idr_request_last
            .map(|t| t.elapsed() >= VIDEO_IDR_RETRY_INTERVAL)
            .unwrap_or(true);
        if due {
            self.idr_request_last = Some(Instant::now());
            events.push(VideoEvent::RequestIdr { retry: true });
        }
    }

    fn add_ref_frame(&mut self, frame: i32) {
        if self.reference_frames.len() == 16 {
            self.reference_frames.pop_front();
        }
        self.reference_frames.push_back(frame);
    }

    fn have_ref_frame(&self, frame: i32) -> bool {
        self.reference_frames.contains(&frame)
    }

    /// Feed one AV packet. `data` is the decrypted unit payload.
    pub fn av_packet(&mut self, packet: &AvPacket, data: &[u8]) -> Vec<VideoEvent> {
        let mut events = Vec::new();
        let frame_index = packet.frame_index;

        // Old frame?
        if self.frame_index_cur >= 0 && seq::seq16_lt(frame_index, self.frame_index_cur as u16) {
            return events;
        }

        // Adaptive stream profile switch?
        if self.profile_cur < 0 || self.profile_cur != packet.adaptive_stream_index as i32 {
            if packet.adaptive_stream_index as usize >= self.profiles.len() {
                return events;
            }
            self.profile_cur = packet.adaptive_stream_index as i32;
            let profile = self.profiles[self.profile_cur as usize].clone();
            events.push(VideoEvent::ProfileSwitched {
                profile_index: packet.adaptive_stream_index,
                header: profile.header.clone(),
            });
            let _ = self.bitstream.parse_header(&profile.header);
        }

        // Next frame?
        if self.frame_index_cur < 0 || seq::seq16_gt(frame_index, self.frame_index_cur as u16) {
            self.frame_processor.report_packet_stats(&mut self.packets);

            // Flush the previous frame if it has not been flushed yet.
            if self.frame_index_cur >= 0 && self.frame_index_prev != self.frame_index_cur {
                self.flush_frame(&mut events);
            }

            let next_expected = self.frame_index_prev_complete.wrapping_add(1);
            if seq::seq16_gt(frame_index, next_expected)
                && !(frame_index == 1 && self.frame_index_cur < 0)
            {
                events.push(VideoEvent::CorruptFrames {
                    start: next_expected,
                    end: frame_index.wrapping_sub(1),
                });
            }

            self.frame_index_cur = frame_index as i32;
            if self.frame_processor.alloc_frame(packet, data).is_err() {
                // Still remember the frame index so late units are ignored
                // gracefully, but nothing can be assembled.
                return events;
            }
        }

        let _ = self.frame_processor.put_unit(packet, data);

        // If we are currently building a frame and already have enough for
        // the whole frame (or this was the last unit), flush it.
        if self.frame_index_cur != self.frame_index_prev
            && (self.frame_processor.flush_possible()
                || packet.unit_index == packet.units_in_frame_total.wrapping_sub(1))
        {
            self.flush_frame(&mut events);
        }
        events
    }

    fn flush_frame(&mut self, events: &mut Vec<VideoEvent>) {
        let (flush_result, mut frame) = self.frame_processor.flush();
        match flush_result {
            FlushResult::Failed => return,
            FlushResult::FecFailed => {
                let next_expected = self.frame_index_prev_complete.wrapping_add(1);
                events.push(VideoEvent::CorruptFrames {
                    start: next_expected,
                    end: self.frame_index_cur as u16,
                });
                if self.enable_idr_on_fec_failure {
                    if !self.waiting_for_idr {
                        events.push(VideoEvent::RequestIdr { retry: false });
                        self.set_waiting_for_idr(true);
                    } else {
                        self.retry_idr_request(events);
                    }
                    events.push(VideoEvent::FecFailure {
                        frame_index: self.frame_index_cur,
                        idr_request_sent: true,
                    });
                }
                let lost = self.frame_index_cur - next_expected as i32 + 1;
                self.frames_lost += lost;
                self.frames_lost_total += lost;
                self.frame_index_prev = self.frame_index_cur;
                return;
            }
            FlushResult::Success | FlushResult::FecSuccess => {}
        }

        let mut succ = true;
        let mut recovered = false;
        if let Ok(slice) = self.bitstream.parse_slice(&frame) {
            if self.waiting_for_idr {
                if slice.slice_type == SliceType::I {
                    self.set_waiting_for_idr(false);
                } else {
                    // Skip P-frames while waiting for an IDR.
                    self.retry_idr_request(events);
                    self.frame_index_prev = self.frame_index_cur;
                    return;
                }
            }

            if slice.slice_type == SliceType::P {
                let ref_frame_index = self.frame_index_cur - slice.reference_frame as i32 - 1;
                if slice.reference_frame != 0xff && !self.have_ref_frame(ref_frame_index) {
                    let mut i = slice.reference_frame + 1;
                    while i < 16 {
                        let new_ref = self.frame_index_cur - i as i32 - 1;
                        if self.have_ref_frame(new_ref) {
                            if self.bitstream.set_reference_frame(&mut frame, i) {
                                recovered = true;
                            }
                            break;
                        }
                        i += 1;
                    }
                    if !recovered {
                        succ = false;
                        self.frames_lost += 1;
                        self.frames_lost_total += 1;
                    }
                }
            }
        }

        if succ {
            events.push(VideoEvent::Frame {
                frame_index: self.frame_index_cur as u16,
                data: frame,
                fec_recovered: flush_result == FlushResult::FecSuccess,
                frames_lost: self.frames_lost,
            });
            self.frames_lost = 0;
            self.add_ref_frame(self.frame_index_cur);
        }

        self.frame_index_prev = self.frame_index_cur;
        if succ {
            self.frame_index_prev_complete = self.frame_index_cur as u16;
        }
    }
}

/// Events produced by the audio receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioEvent {
    /// A decoded-ready audio frame (Opus packet payload).
    Frame { frame_index: u16, data: Vec<u8> },
    /// A frame was lost; the sink should conceal it (PLC or silence).
    Conceal { frame_index: u16 },
}

#[derive(Debug, Clone)]
struct JitterSlot {
    frame_index: u16,
    data: Vec<u8>,
}

/// Reorders audio frames and conceals losses.
pub struct AudioReceiver {
    frame_index_prev: u16,
    next_frame_index: u16,
    next_frame_index_valid: bool,
    playback_started: bool,
    frame_index_startup: bool,
    slots: [Option<JitterSlot>; AUDIO_JITTER_BUFFER_SIZE],
    jitter_buffer_count: usize,
    /// Packet statistics for the current interval (audio uses seq numbers).
    pub packets: PacketStats,
}

impl Default for AudioReceiver {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioReceiver {
    pub fn new() -> Self {
        Self {
            frame_index_prev: 0,
            next_frame_index: 0,
            next_frame_index_valid: false,
            playback_started: false,
            frame_index_startup: true,
            slots: std::array::from_fn(|_| None),
            jitter_buffer_count: 0,
            packets: PacketStats::default(),
        }
    }

    /// Reset jitter-buffer state (called when a new audio header arrives).
    pub fn reset(&mut self) {
        self.frame_index_prev = 0;
        self.next_frame_index = 0;
        self.next_frame_index_valid = false;
        self.playback_started = false;
        self.frame_index_startup = true;
        self.slots = std::array::from_fn(|_| None);
        self.jitter_buffer_count = 0;
    }

    fn find_slot(&self, frame_index: u16) -> Option<usize> {
        self.slots.iter().position(|s| {
            s.as_ref()
                .is_some_and(|slot| slot.frame_index == frame_index)
        })
    }

    fn oldest_slot(&self) -> Option<usize> {
        let mut oldest: Option<usize> = None;
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(s) = slot else { continue };
            match oldest {
                None => oldest = Some(i),
                Some(o) => {
                    if seq::seq16_lt(s.frame_index, self.slots[o].as_ref().unwrap().frame_index) {
                        oldest = Some(i);
                    }
                }
            }
        }
        oldest
    }

    fn newest_slot(&self) -> Option<usize> {
        let mut newest: Option<usize> = None;
        for (i, slot) in self.slots.iter().enumerate() {
            let Some(s) = slot else { continue };
            match newest {
                None => newest = Some(i),
                Some(n) => {
                    if seq::seq16_gt(s.frame_index, self.slots[n].as_ref().unwrap().frame_index) {
                        newest = Some(i);
                    }
                }
            }
        }
        newest
    }

    fn store(&mut self, frame_index: u16, data: Vec<u8>) -> bool {
        if self.find_slot(frame_index).is_some() {
            return false;
        }
        let free_slot = self.slots.iter().position(|s| s.is_none());
        let slot = match free_slot {
            Some(i) => i,
            None => {
                // Buffer full: evict the newest slot only if this frame is
                // older than it (late arrival).
                let Some(newest) = self.newest_slot() else {
                    return false;
                };
                let newest_index = self.slots[newest].as_ref().unwrap().frame_index;
                if !seq::seq16_lt(frame_index, newest_index) {
                    return false;
                }
                self.jitter_buffer_count -= 1;
                newest
            }
        };
        self.slots[slot] = Some(JitterSlot { frame_index, data });
        self.jitter_buffer_count += 1;
        true
    }

    fn process_frame(
        &mut self,
        frame_index: u16,
        buf: Option<Vec<u8>>,
        events: &mut Vec<AudioEvent>,
    ) {
        let mut pending = buf;
        loop {
            let mut deliver: Option<AudioEvent> = None;
            if let Some(data) = pending.take() {
                if self.next_frame_index_valid && seq::seq16_lt(frame_index, self.next_frame_index)
                {
                    break;
                }
                if !self.store(frame_index, data) {
                    break;
                }
            }

            if !self.playback_started && self.jitter_buffer_count >= AUDIO_JITTER_PREFILL {
                if let Some(oldest) = self.oldest_slot() {
                    self.next_frame_index = self.slots[oldest].as_ref().unwrap().frame_index;
                    self.next_frame_index_valid = true;
                    self.playback_started = true;
                }
            }

            if self.playback_started && self.next_frame_index_valid {
                if let Some(slot) = self.find_slot(self.next_frame_index) {
                    let s = self.slots[slot].take().unwrap();
                    self.jitter_buffer_count -= 1;
                    self.frame_index_prev = self.next_frame_index;
                    self.next_frame_index = self.next_frame_index.wrapping_add(1);
                    deliver = Some(AudioEvent::Frame {
                        frame_index: s.frame_index,
                        data: s.data,
                    });
                } else if self.jitter_buffer_count > 0 {
                    let oldest = self.oldest_slot();
                    let newest = self.newest_slot();
                    let newer_audio_buffered = oldest.is_some_and(|o| {
                        seq::seq16_gt(
                            self.slots[o].as_ref().unwrap().frame_index,
                            self.next_frame_index,
                        )
                    });
                    let can_conceal = if newer_audio_buffered {
                        if let Some(n) = newest {
                            if self.jitter_buffer_count >= AUDIO_JITTER_PREFILL {
                                let required_lookahead = self
                                    .next_frame_index
                                    .wrapping_add(AUDIO_JITTER_PREFILL as u16);
                                seq::seq16_gt(
                                    self.slots[n].as_ref().unwrap().frame_index,
                                    required_lookahead.wrapping_sub(1),
                                )
                            } else {
                                true
                            }
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if can_conceal {
                        let fi = self.next_frame_index;
                        self.frame_index_prev = fi;
                        self.next_frame_index = fi.wrapping_add(1);
                        deliver = Some(AudioEvent::Conceal { frame_index: fi });
                    }
                }
            }

            match deliver {
                Some(e) => events.push(e),
                None => break,
            }
        }
    }

    /// Feed one audio AV packet. `data` is the decrypted payload of the
    /// packet (all units concatenated).
    pub fn av_packet(&mut self, packet: &AvPacket, data: &[u8]) -> Vec<AudioEvent> {
        let mut events = Vec::new();
        if packet.is_video || packet.is_haptics || packet.codec != 5 {
            return events;
        }
        let source_units = packet.audio_source_units_count() as usize;
        let fec_units = packet.audio_fec_units_count() as usize;
        let unit_size = packet.audio_unit_size() as usize;
        if data.is_empty() {
            return events;
        }
        if source_units + fec_units != packet.units_in_frame_total as usize {
            return events;
        }
        if data.len() != unit_size * packet.units_in_frame_total as usize {
            return events;
        }
        if packet.frame_index > (1 << 15) {
            self.frame_index_startup = false;
        }
        for i in 0..source_units + fec_units {
            let frame_index = if i < source_units {
                packet.frame_index.wrapping_add(i as u16)
            } else {
                let fec_index = i - source_units;
                if self.frame_index_startup
                    && packet.frame_index.wrapping_add(fec_index as u16) < (fec_units + 1) as u16
                {
                    continue;
                }
                packet
                    .frame_index
                    .wrapping_sub(fec_units as u16)
                    .wrapping_add(fec_index as u16)
            };
            let unit = &data[unit_size * i..unit_size * (i + 1)];
            self.process_frame(frame_index, Some(unit.to_vec()), &mut events);
        }
        self.packets.push_seq(packet.frame_index);
        events
    }
}

/// Minimal receiver for haptic feedback frames carried in PS5 audio packets
/// flagged as haptics.
#[derive(Debug, Default)]
pub struct HapticsReceiver {
    frame_index_prev: u16,
}

impl HapticsReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one haptics AV packet; returns the newest haptics units.
    pub fn av_packet(&mut self, packet: &AvPacket, data: &[u8]) -> Vec<(u16, Vec<u8>)> {
        let mut out = Vec::new();
        if !packet.is_haptics || packet.codec != 5 {
            return out;
        }
        let source_units = packet.audio_source_units_count() as usize;
        let fec_units = packet.audio_fec_units_count() as usize;
        let unit_size = packet.audio_unit_size() as usize;
        if data.len() != unit_size * (source_units + fec_units) {
            return out;
        }
        for i in 0..source_units + fec_units {
            let frame_index = if i < source_units {
                packet.frame_index.wrapping_add(i as u16)
            } else {
                continue;
            };
            if seq::seq16_gt(frame_index, self.frame_index_prev) {
                self.frame_index_prev = frame_index;
                out.push((
                    frame_index,
                    data[unit_size * i..unit_size * (i + 1)].to_vec(),
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::takion::parse_av_packet_v9;
    use kairo_crypto::gkcrypt::{GKCRYPT_BLOCK_SIZE, GkCrypt, KeyState};

    #[test]
    fn audio_jitter_buffer_reorders_and_conceals() {
        let mut rx = AudioReceiver::new();
        let mut pkt = AvPacket {
            codec: 5,
            is_video: false,
            units_in_frame_total: 1,
            units_in_frame_fec: (4 << 8) | 1, // unit_size = 4, source = 1, fec = 0
            ..Default::default()
        };
        let mut mk = |fi: u16| -> (AvPacket, Vec<u8>) {
            pkt.frame_index = fi;
            let data = vec![fi as u8; 4];
            (pkt.clone(), data)
        };
        // Feed frames 10..=17 -> prefill of 8 starts playback at 10.
        let mut events = Vec::new();
        for fi in 10u16..=17 {
            let (p, d) = mk(fi);
            events.extend(rx.av_packet(&p, &d));
        }
        assert_eq!(
            events,
            (10u16..=17)
                .map(|fi| AudioEvent::Frame {
                    frame_index: fi,
                    data: vec![fi as u8; 4]
                })
                .collect::<Vec<_>>()
        );
        // Skip frame 18 and feed 19..=26: once 8 newer frames are buffered,
        // frame 18 is concealed and the buffered frames are delivered.
        events.clear();
        for fi in 19u16..=26 {
            let (p, d) = mk(fi);
            events.extend(rx.av_packet(&p, &d));
        }
        let mut expected = vec![AudioEvent::Conceal { frame_index: 18 }];
        expected.extend((19u16..=26).map(|fi| AudioEvent::Frame {
            frame_index: fi,
            data: vec![fi as u8; 4],
        }));
        assert_eq!(events, expected);
        // Feeding the missing frame 18 now is too late -> dropped.
        let (p, d) = mk(18);
        assert!(rx.av_packet(&p, &d).is_empty());
    }

    #[test]
    fn audio_rejects_bad_packets() {
        let mut rx = AudioReceiver::new();
        let mut pkt = AvPacket {
            codec: 4, // wrong codec
            units_in_frame_total: 1,
            units_in_frame_fec: (4 << 8) | 1,
            ..Default::default()
        };
        assert!(rx.av_packet(&pkt, &[0u8; 4]).is_empty());
        pkt.codec = 5;
        pkt.units_in_frame_total = 2; // mismatch with source+fec counts
        assert!(rx.av_packet(&pkt, &[0u8; 8]).is_empty());
        pkt.units_in_frame_total = 1;
        assert!(rx.av_packet(&pkt, &[0u8; 3]).is_empty()); // wrong data size
    }

    // -----------------------------------------------------------------
    // Video receiver tests using real console packets from chiaki's suite
    // -----------------------------------------------------------------

    const HANDSHAKE_KEY: [u8; 16] = [
        0xb3, 0x14, 0x88, 0x57, 0xb0, 0x46, 0x05, 0x96, 0x62, 0x37, 0xe0, 0x55, 0xb5, 0x60, 0xc4,
        0x06,
    ];
    const ECDH_SECRET: [u8; 32] = [
        0xaa, 0xbc, 0x10, 0x46, 0x0d, 0x6d, 0xed, 0x4b, 0x58, 0x33, 0x88, 0xdb, 0xdb, 0x02, 0x86,
        0xdb, 0x2d, 0xd8, 0x91, 0x52, 0x37, 0xeb, 0x59, 0x37, 0x42, 0xac, 0xb7, 0x5d, 0x5d, 0x5e,
        0x82, 0xb4,
    ];
    const PKT0_B64: &str = "AgAAAAEAAAQBAwlCI7oAAACAA5gAhJT79yG83L9WhXCDP/h48VDjBL03cGscKH6DLQ3ZOzh007JcllEEIpTP3DbJwYAF5MGH2BwWJJTcbZATOGrzCznFMInIL7pWssSgxQBcf2q+u+vECFWQ5zvEQsq4RxQs3bre0DchyEMz";
    const NALU0_B64: &str = "AAMAAAABZYiAhn8AL8gD/wh+/miASsv/rw5fm2PYQAAAAwAAAwAFIc42jXIHLchAAAe8A/i2oRmALiO8cB3sEzDosBxyZyFg4KK5rAXoBy0/2EfQAAADAAADAAADAAADAAADAAADAAJq";
    const PKT1_B64: &str = "AgABAAEAIAQBA1qLB8QAAAEAAAAAI6yViW2Gd1ERoIOVS+8J6N4D36erxNa+1CiLmTVZfD+pMvNgT+OSMhXk+tFWDoRga6Nlbn59gIsrQqOeyj7TrFyHsIQdIWc5AAgGBfhi9AX/jVkAcXFy5+4z5Ob/FO4/C5LTEaPXLkvFWdbZ";
    const NALU1_B64: &str = "AAMAAAABZYiAhn8AL8gD/wh+/miASsv/rw5fm2PYQAAAAwAAAwAFIc42jXIHLchAAAe8A/i2oRmALiO8cB3sEzDosBxyZyFg4KK5rAXoBy0/2EfQAAADAAADAAADAAADAAADAAADAAJqAAAA";

    #[test]
    fn video_receiver_real_packets() {
        use base64::Engine;
        let dec = base64::engine::general_purpose::STANDARD;
        let gk = GkCrypt::new(3, &HANDSHAKE_KEY, &ECDH_SECRET);
        let mut ks = KeyState::new();
        let mut rx = VideoReceiver::new(Codec::H264);
        // Profile 0 with a synthetic SPS header (the test packets are IDR
        // slices whose bitstream parser only needs valid slice headers).
        rx.set_profiles(vec![VideoProfileHeader {
            width: 1920,
            height: 1080,
            header: vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1e, 0xe0],
        }]);

        let mut all_events = Vec::new();
        for (pkt_b64, nalu_b64) in [(PKT0_B64, NALU0_B64), (PKT1_B64, NALU1_B64)] {
            let mut pkt_buf = dec.decode(pkt_b64).unwrap();
            let expected = dec.decode(nalu_b64).unwrap();
            let p = parse_av_packet_v9(&mut ks, &pkt_buf).unwrap();
            let range = p.data_offset..p.data_offset + p.data_size;
            gk.decrypt(
                p.key_pos + GKCRYPT_BLOCK_SIZE as u64,
                &mut pkt_buf[range.clone()],
            )
            .unwrap();
            assert_eq!(&pkt_buf[range.clone()], &expected[..]);
            all_events.extend(rx.av_packet(&p, &pkt_buf[range]));
        }
        // First packet switches profile, then frames arrive once complete.
        assert!(matches!(
            all_events[0],
            VideoEvent::ProfileSwitched {
                profile_index: 0,
                ..
            }
        ));
        let frames: Vec<&VideoEvent> = all_events
            .iter()
            .filter(|e| matches!(e, VideoEvent::Frame { .. }))
            .collect();
        assert!(!frames.is_empty(), "events: {all_events:?}");
    }
}
