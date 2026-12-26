/// Number of simultaneous touch points tracked by the controller state.
pub const TOUCHES_MAX: usize = 2;

/// Button bits used by both the feedback-history protocol and the public API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Button {
    Cross = 1 << 0,
    Moon = 1 << 1,
    Box = 1 << 2,
    Pyramid = 1 << 3,
    DpadLeft = 1 << 4,
    DpadRight = 1 << 5,
    DpadUp = 1 << 6,
    DpadDown = 1 << 7,
    L1 = 1 << 8,
    R1 = 1 << 9,
    L3 = 1 << 10,
    R3 = 1 << 11,
    Options = 1 << 12,
    Share = 1 << 13,
    Touchpad = 1 << 14,
    Ps = 1 << 15,
    /// Analog trigger, state is carried in [`ControllerState::l2_state`].
    L2 = 1 << 16,
    /// Analog trigger, state is carried in [`ControllerState::r2_state`].
    R2 = 1 << 17,
}

/// One touch point. `id < 0` means the slot is unused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ControllerTouch {
    pub id: i8,
    pub x: u16,
    pub y: u16,
}

impl Default for ControllerTouch {
    fn default() -> Self {
        Self { id: -1, x: 0, y: 0 }
    }
}

/// Complete controller state as sent to the console (via feedback packets).
#[derive(Debug, Clone, PartialEq)]
pub struct ControllerState {
    /// Bitmask of [`Button`] values.
    pub buttons: u32,
    pub l2_state: u8,
    pub r2_state: u8,
    pub left_x: i16,
    pub left_y: i16,
    pub right_x: i16,
    pub right_y: i16,
    pub touch_id_next: u8,
    pub touches: [ControllerTouch; TOUCHES_MAX],
    pub gyro_x: f32,
    pub gyro_y: f32,
    pub gyro_z: f32,
    pub accel_x: f32,
    pub accel_y: f32,
    pub accel_z: f32,
    pub orient_x: f32,
    pub orient_y: f32,
    pub orient_z: f32,
    pub orient_w: f32,
}

impl Default for ControllerState {
    fn default() -> Self {
        Self::idle()
    }
}

impl ControllerState {
    /// Neutral state (sticks centered, triggers released, identity orientation).
    pub const fn idle() -> Self {
        Self {
            buttons: 0,
            l2_state: 0,
            r2_state: 0,
            left_x: 0,
            left_y: 0,
            right_x: 0,
            right_y: 0,
            touch_id_next: 0,
            touches: [ControllerTouch { id: -1, x: 0, y: 0 }; TOUCHES_MAX],
            gyro_x: 0.0,
            gyro_y: 0.0,
            gyro_z: 0.0,
            accel_x: 0.0,
            accel_y: 1.0,
            accel_z: 0.0,
            orient_x: 0.0,
            orient_y: 0.0,
            orient_z: 0.0,
            orient_w: 1.0,
        }
    }

    #[inline]
    pub fn is_pressed(&self, button: Button) -> bool {
        self.buttons & (button as u32) != 0
    }

    #[inline]
    pub fn set_pressed(&mut self, button: Button, pressed: bool) {
        if pressed {
            self.buttons |= button as u32;
        } else {
            self.buttons &= !(button as u32);
        }
    }

    /// Start a touch and return its id, or `-1` if both slots are occupied.
    pub fn start_touch(&mut self, x: u16, y: u16) -> i8 {
        for touch in &mut self.touches {
            if touch.id < 0 {
                touch.id = self.touch_id_next as i8;
                self.touch_id_next = (self.touch_id_next + 1) & 0x7f;
                touch.x = x;
                touch.y = y;
                return touch.id;
            }
        }
        -1
    }

    pub fn stop_touch(&mut self, id: u8) {
        for touch in &mut self.touches {
            if touch.id == id as i8 {
                touch.id = -1;
            }
        }
    }

    pub fn set_touch_pos(&mut self, id: u8, x: u16, y: u16) {
        for touch in &mut self.touches {
            if touch.id == id as i8 {
                touch.x = x;
                touch.y = y;
            }
        }
    }

    /// Compare the fields that are carried by feedback *state* packets
    /// (buttons are carried by feedback *history* packets instead).
    pub fn equals_for_feedback_state(&self, other: &Self) -> bool {
        let close = |a: f32, b: f32| (a - b).abs() <= 1e-7;
        self.left_x == other.left_x
            && self.left_y == other.left_y
            && self.right_x == other.right_x
            && self.right_y == other.right_y
            && close(self.gyro_x, other.gyro_x)
            && close(self.gyro_y, other.gyro_y)
            && close(self.gyro_z, other.gyro_z)
            && close(self.accel_x, other.accel_x)
            && close(self.accel_y, other.accel_y)
            && close(self.accel_z, other.accel_z)
            && close(self.orient_x, other.orient_x)
            && close(self.orient_y, other.orient_y)
            && close(self.orient_z, other.orient_z)
            && close(self.orient_w, other.orient_w)
    }
}
