//! Controller feedback formatting: analog/motion *state* packets and
//! button/touch *history* events.
//!
//! The console takes button and touch input from small history events, each
//! carrying the next sequence number; analog sticks and motion sensors are
//! carried by periodic feedback-state packets instead.
//!
//! Ported from chiaki-ng's `lib/src/feedback.c` (AGPL-3.0-only-OpenSSL).

use kairo_core::{Button, ControllerState};

/// Size of the v9 (PS4) feedback state payload.
pub const FEEDBACK_STATE_BUF_SIZE_V9: usize = 0x19;
/// Size of the v12 (PS5) feedback state payload.
pub const FEEDBACK_STATE_BUF_SIZE_V12: usize = 0x1c;
/// Maximum size of one formatted history event.
pub const HISTORY_EVENT_SIZE_MAX: usize = 0x5;

const GYRO_MIN: f32 = -30.0;
const GYRO_MAX: f32 = 30.0;
const ACCEL_MIN: f32 = -5.0;
const ACCEL_MAX: f32 = 5.0;

fn compress_quat(q: [f32; 4]) -> u32 {
    let mut largest_i = 0usize;
    for (i, v) in q.iter().enumerate().skip(1) {
        if v.abs() > q[largest_i].abs() {
            largest_i = i;
        }
    }
    let mut r: u32 = (if q[largest_i] < 0.0 { 1 } else { 0 }) | ((largest_i as u32) << 1);
    let sqrt1_2 = std::f32::consts::FRAC_1_SQRT_2;
    for i in 0..3usize {
        let qi = if i < largest_i { i } else { i + 1 };
        let mut v = q[qi];
        v = v.clamp(-sqrt1_2, sqrt1_2);
        v += sqrt1_2;
        v *= 0x1ff as f32 / (2.0 * sqrt1_2);
        r |= (v as u32) << (3 + i * 9);
    }
    r
}

/// Format the v9 (PS4) feedback state payload from a controller state.
pub fn format_state_v9(state: &ControllerState) -> [u8; FEEDBACK_STATE_BUF_SIZE_V9] {
    let mut buf = [0u8; FEEDBACK_STATE_BUF_SIZE_V9];
    buf[0] = 0xa0;
    let scale = |v: f32, min: f32, max: f32| -> u16 {
        let n = 0xffff as f32 * (v - min) / (max - min);
        // C casts float to uint16_t; clamp to avoid UB on out-of-range input.
        n.clamp(0.0, 65535.0) as u16
    };
    let gyro = [
        scale(state.gyro_x, GYRO_MIN, GYRO_MAX),
        scale(state.gyro_y, GYRO_MIN, GYRO_MAX),
        scale(state.gyro_z, GYRO_MIN, GYRO_MAX),
    ];
    let accel = [
        scale(state.accel_x, ACCEL_MIN, ACCEL_MAX),
        scale(state.accel_y, ACCEL_MIN, ACCEL_MAX),
        scale(state.accel_z, ACCEL_MIN, ACCEL_MAX),
    ];
    for (i, v) in gyro.iter().chain(accel.iter()).enumerate() {
        buf[1 + i * 2] = *v as u8;
        buf[1 + i * 2 + 1] = (*v >> 8) as u8;
    }
    let qc = compress_quat([
        state.orient_x,
        state.orient_y,
        state.orient_z,
        state.orient_w,
    ]);
    buf[0xd..0x11].copy_from_slice(&qc.to_le_bytes());
    buf[0x11..0x13].copy_from_slice(&(state.left_x as u16).to_be_bytes());
    buf[0x13..0x15].copy_from_slice(&(state.left_y as u16).to_be_bytes());
    buf[0x15..0x17].copy_from_slice(&(state.right_x as u16).to_be_bytes());
    buf[0x17..0x19].copy_from_slice(&(state.right_y as u16).to_be_bytes());
    buf
}

/// Format the v12 (PS5) feedback state payload from a controller state.
pub fn format_state_v12(state: &ControllerState) -> [u8; FEEDBACK_STATE_BUF_SIZE_V12] {
    let v9 = format_state_v9(state);
    let mut buf = [0u8; FEEDBACK_STATE_BUF_SIZE_V12];
    buf[..FEEDBACK_STATE_BUF_SIZE_V9].copy_from_slice(&v9);
    buf[0x19] = 0x0;
    buf[0x1a] = 0x0;
    buf[0x1b] = 0x1;
    buf
}

/// One controller history event (button press/release, trigger value, touch).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HistoryEvent {
    pub buf: [u8; HISTORY_EVENT_SIZE_MAX],
    pub len: usize,
}

impl HistoryEvent {
    pub fn bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }

    /// Button state change. `state` is `0xff` for pressed, `0` for released,
    /// or an intermediate value for the analog triggers L2/R2.
    ///
    /// Returns `None` for buttons that have no history encoding.
    pub fn button(button: u32, state: u8) -> Option<Self> {
        let mut buf = [0u8; HISTORY_EVENT_SIZE_MAX];
        buf[0] = 0x80;
        let (code, has_state) = match button {
            0x1 => (0x88, true),                                     // cross
            0x2 => (0x89, true),                                     // moon / circle
            0x4 => (0x8a, true),                                     // box / square
            0x8 => (0x8b, true),                                     // pyramid / triangle
            0x10 => (0x82, true),                                    // dpad left
            0x20 => (0x83, true),                                    // dpad right
            0x40 => (0x80, true),                                    // dpad up
            0x80 => (0x81, true),                                    // dpad down
            0x100 => (0x84, true),                                   // L1
            0x200 => (0x85, true),                                   // R1
            0x400 => (if state != 0 { 0xaf } else { 0x8f }, false),  // L3
            0x800 => (if state != 0 { 0xb0 } else { 0x90 }, false),  // R3
            0x1000 => (if state != 0 { 0xac } else { 0x8c }, false), // options
            0x2000 => (if state != 0 { 0xad } else { 0x8d }, false), // share
            0x4000 => (if state != 0 { 0xb1 } else { 0x91 }, false), // touchpad
            0x8000 => (if state != 0 { 0xae } else { 0x8e }, false), // PS
            0x1_0000 => (0x86, true),                                // L2 (analog)
            0x2_0000 => (0x87, true),                                // R2 (analog)
            _ => return None,
        };
        buf[1] = code;
        if has_state {
            buf[2] = state;
            Some(Self { buf, len: 3 })
        } else {
            Some(Self { buf, len: 2 })
        }
    }

    /// Touchpad down/up/move event. `x` is 0..1920, `y` is 0..942.
    pub fn touchpad(down: bool, pointer_id: u8, x: u16, y: u16) -> Self {
        let mut buf = [0u8; HISTORY_EVENT_SIZE_MAX];
        buf[0] = if down { 0xd0 } else { 0xc0 };
        buf[1] = pointer_id & 0x7f;
        buf[2] = (x >> 4) as u8;
        buf[3] = (((x & 0xf) << 4) as u8) | ((y >> 8) as u8);
        buf[4] = y as u8;
        Self { buf, len: 5 }
    }
}

/// Bit values of the 16 digital buttons, in history order.
pub const DIGITAL_BUTTONS: [(Button, u32); 16] = [
    (Button::Cross, 1 << 0),
    (Button::Moon, 1 << 1),
    (Button::Box, 1 << 2),
    (Button::Pyramid, 1 << 3),
    (Button::DpadLeft, 1 << 4),
    (Button::DpadRight, 1 << 5),
    (Button::DpadUp, 1 << 6),
    (Button::DpadDown, 1 << 7),
    (Button::L1, 1 << 8),
    (Button::R1, 1 << 9),
    (Button::L3, 1 << 10),
    (Button::R3, 1 << 11),
    (Button::Options, 1 << 12),
    (Button::Share, 1 << 13),
    (Button::Touchpad, 1 << 14),
    (Button::Ps, 1 << 15),
];

/// Produce the history events for the change from `prev` to `now`, in the
/// order a real controller generates them: button releases, touch changes,
/// button presses, then analog trigger changes.
pub fn record_state(prev: &ControllerState, now: &ControllerState) -> Vec<HistoryEvent> {
    let mut events = Vec::new();
    // Releases first.
    for (_, bit) in DIGITAL_BUTTONS {
        let was = prev.buttons & bit != 0;
        let is = now.buttons & bit != 0;
        if was && !is {
            if let Some(e) = HistoryEvent::button(bit, 0) {
                events.push(e);
            }
        }
    }
    // Touch changes.
    for i in 0..kairo_core::TOUCHES_MAX {
        let p = prev.touches[i];
        let n = now.touches[i];
        if p.id != n.id && p.id >= 0 {
            events.push(HistoryEvent::touchpad(false, p.id as u8, p.x, p.y));
        } else if n.id >= 0 && (p.id != n.id || p.x != n.x || p.y != n.y) {
            events.push(HistoryEvent::touchpad(true, n.id as u8, n.x, n.y));
        }
    }
    // Presses.
    for (_, bit) in DIGITAL_BUTTONS {
        let was = prev.buttons & bit != 0;
        let is = now.buttons & bit != 0;
        if !was && is {
            if let Some(e) = HistoryEvent::button(bit, 0xff) {
                events.push(e);
            }
        }
    }
    // Analog triggers.
    if prev.l2_state != now.l2_state {
        if let Some(e) = HistoryEvent::button(Button::L2 as u32, now.l2_state) {
            events.push(e);
        }
    }
    if prev.r2_state != now.r2_state {
        if let Some(e) = HistoryEvent::button(Button::R2 as u32, now.r2_state) {
            events.push(e);
        }
    }
    events
}

/// Ring buffer of the most recent history events (newest first).
#[derive(Debug, Clone)]
pub struct HistoryBuffer {
    events: Vec<HistoryEvent>,
    capacity: usize,
}

impl HistoryBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            events: Vec::with_capacity(capacity),
            capacity,
        }
    }

    /// Push an event to the front; the oldest event is dropped when full.
    pub fn push(&mut self, event: HistoryEvent) {
        self.events.insert(0, event);
        if self.events.len() > self.capacity {
            self.events.truncate(self.capacity);
        }
    }

    /// Number of buffered events.
    pub fn len(&self) -> usize {
        self.events.len()
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }

    /// Serialize the buffered events, newest first (wire order).
    pub fn format(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for e in &self.events {
            out.extend_from_slice(e.bytes());
        }
        out
    }

    /// Keep only the `n` newest events.
    pub fn truncate(&mut self, n: usize) {
        self.events.truncate(n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn button_event_encodings() {
        let cross_down = HistoryEvent::button(Button::Cross as u32, 0xff).unwrap();
        assert_eq!(cross_down.bytes(), &[0x80, 0x88, 0xff]);
        let cross_up = HistoryEvent::button(Button::Cross as u32, 0).unwrap();
        assert_eq!(cross_up.bytes(), &[0x80, 0x88, 0x00]);
        let options_down = HistoryEvent::button(Button::Options as u32, 0xff).unwrap();
        assert_eq!(options_down.bytes(), &[0x80, 0xac]);
        let options_up = HistoryEvent::button(Button::Options as u32, 0).unwrap();
        assert_eq!(options_up.bytes(), &[0x80, 0x8c]);
        let l2_half = HistoryEvent::button(Button::L2 as u32, 0x80).unwrap();
        assert_eq!(l2_half.bytes(), &[0x80, 0x86, 0x80]);
        assert!(HistoryEvent::button(1 << 20, 0xff).is_none());
    }

    #[test]
    fn touchpad_event_encoding() {
        // x = 0x123 = 291, y = 0x2ab = 683
        let e = HistoryEvent::touchpad(true, 3, 0x123, 0x2ab);
        assert_eq!(e.bytes(), &[0xd0, 0x03, 0x12, 0x32, 0xab]);
        let up = HistoryEvent::touchpad(false, 3, 0x123, 0x2ab);
        assert_eq!(up.bytes()[0], 0xc0);
    }

    #[test]
    fn record_state_order() {
        let mut prev = ControllerState::idle();
        let mut now = ControllerState::idle();
        prev.set_pressed(Button::Cross, true);
        prev.set_pressed(Button::Share, true);
        now.set_pressed(Button::Share, true);
        now.set_pressed(Button::Moon, true);
        now.l2_state = 200;
        let events = record_state(&prev, &now);
        // Release cross, press moon, analog L2.
        let bytes: Vec<Vec<u8>> = events.iter().map(|e| e.bytes().to_vec()).collect();
        assert_eq!(
            bytes,
            vec![
                vec![0x80, 0x88, 0x00],
                vec![0x80, 0x89, 0xff],
                vec![0x80, 0x86, 200],
            ]
        );
    }

    #[test]
    fn history_buffer_newest_first() {
        let mut buf = HistoryBuffer::new(2);
        buf.push(HistoryEvent::button(Button::Cross as u32, 0xff).unwrap());
        buf.push(HistoryEvent::button(Button::Moon as u32, 0xff).unwrap());
        buf.push(HistoryEvent::button(Button::Box as u32, 0xff).unwrap());
        assert_eq!(buf.len(), 2);
        let out = buf.format();
        assert_eq!(out, vec![0x80, 0x8a, 0xff, 0x80, 0x89, 0xff]);
    }

    #[test]
    fn state_format_sizes_and_fields() {
        let state = ControllerState::idle();
        let v9 = format_state_v9(&state);
        assert_eq!(v9.len(), 0x19);
        assert_eq!(v9[0], 0xa0);
        // gyro 0 maps to 0xffff * (0 - -30) / 60 = 0x7fff
        assert_eq!(u16::from_le_bytes([v9[1], v9[2]]), 0x7fff);
        // accel_y = 1 maps to 0xffff * (1 + 5) / 10 = 0x9999
        assert_eq!(u16::from_le_bytes([v9[9], v9[10]]), 0x9999);
        // Sticks are zero, identity quaternion compressed.
        assert_eq!(&v9[0x11..0x19], &[0u8; 8]);
        let v12 = format_state_v12(&state);
        assert_eq!(&v12[..0x19], &v9[..]);
        assert_eq!(&v12[0x19..], &[0x00, 0x00, 0x01]);
    }
}
