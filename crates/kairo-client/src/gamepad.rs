//! Gamepad input via `gilrs` (evdev on Linux, XInput on Windows, IOKit on
//! macOS). A background thread watches for hotplug and button/axis events and
//! publishes the mapped [`ControllerState`]; the UI/CLI merges it with
//! keyboard and overlay input and forwards changes to the stream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gilrs::{Axis, Button as GilrsButton, EventType, Gilrs};
use kairo_core::{Button, ControllerState};

/// Latest state reported by the physical controller.
#[derive(Debug, Clone, Default)]
pub struct GamepadSnapshot {
    pub connected: bool,
    pub name: String,
    pub state: ControllerState,
}

/// Handle to the gamepad polling thread.
pub struct GamepadMonitor {
    shared: Arc<Mutex<GamepadSnapshot>>,
    stop: Arc<AtomicBool>,
    rumble: Arc<Mutex<(u8, u8)>>,
}

impl GamepadMonitor {
    /// Start the background gamepad monitor. If `gilrs` cannot initialise
    /// (e.g. no udev permissions in a container) the monitor simply reports
    /// no controller and keyboard input keeps working.
    pub fn start() -> Self {
        let shared = Arc::new(Mutex::new(GamepadSnapshot::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let rumble = Arc::new(Mutex::new((0u8, 0u8)));
        let shared_thread = shared.clone();
        let stop_thread = stop.clone();
        let rumble_thread = rumble.clone();
        let _ = std::thread::Builder::new()
            .name("kairo-gamepad".into())
            .spawn(move || {
                let mut gilrs = match Gilrs::new() {
                    Ok(g) => g,
                    Err(e) => {
                        log::warn!(target: "kairo::gamepad", "gilrs unavailable: {e}");
                        return;
                    }
                };
                let mut active: Option<gilrs::GamepadId> = None;
                let mut active_effect: Option<gilrs::ff::Effect> = None;
                let mut last_rumble = (0u8, 0u8);
                while !stop_thread.load(Ordering::SeqCst) {
                    while let Some(ev) = gilrs.next_event() {
                        match ev.event {
                            EventType::Connected => active = Some(ev.id),
                            EventType::Disconnected => {
                                if active == Some(ev.id) {
                                    active = None;
                                }
                            }
                            _ => {
                                if active.is_none() {
                                    active = Some(ev.id);
                                }
                            }
                        }
                    }
                    if active.is_none() {
                        if let Some((id, _)) = gilrs.gamepads().next() {
                            active = Some(id);
                        }
                    }
                    let snapshot = match active {
                        Some(id) => {
                            let gp = gilrs.gamepad(id);
                            GamepadSnapshot {
                                connected: true,
                                name: gp.name().to_string(),
                                state: read_state(&gp),
                            }
                        }
                        None => GamepadSnapshot::default(),
                    };
                    let changed = {
                        let mut guard = shared_thread.lock().unwrap();
                        let changed = guard.connected != snapshot.connected
                            || guard.name != snapshot.name
                            || guard.state != snapshot.state;
                        *guard = snapshot;
                        changed
                    };
                    let _ = changed;
                    // Apply rumble requests from the console to the physical pad.
                    let wanted = *rumble_thread.lock().unwrap();
                    if wanted != last_rumble {
                        if let Some(effect) = active_effect.take() {
                            let _ = effect.stop();
                        }
                        if (wanted.0 != 0 || wanted.1 != 0)
                            && let Some(id) = active
                        {
                            let supports_ff = gilrs.gamepad(id).is_ff_supported();
                            if supports_ff {
                                use gilrs::ff::{
                                    BaseEffect, BaseEffectType, EffectBuilder, Replay, Ticks,
                                };
                                let duration = Ticks::from_ms(60_000);
                                let built = EffectBuilder::new()
                                    .add_effect(BaseEffect {
                                        kind: BaseEffectType::Strong {
                                            magnitude: wanted.0 as u16 * 257,
                                        },
                                        scheduling: Replay {
                                            play_for: duration,
                                            ..Default::default()
                                        },
                                        envelope: Default::default(),
                                    })
                                    .add_effect(BaseEffect {
                                        kind: BaseEffectType::Weak {
                                            magnitude: wanted.1 as u16 * 257,
                                        },
                                        scheduling: Replay {
                                            play_for: duration,
                                            ..Default::default()
                                        },
                                        envelope: Default::default(),
                                    })
                                    .gamepads(&[id])
                                    .finish(&mut gilrs);
                                if let Ok(effect) = built {
                                    let _ = effect.play();
                                    active_effect = Some(effect);
                                }
                            }
                        }
                        last_rumble = wanted;
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
            });
        Self {
            shared,
            stop,
            rumble,
        }
    }

    /// Current snapshot of the physical controller.
    pub fn snapshot(&self) -> GamepadSnapshot {
        self.shared.lock().unwrap().clone()
    }

    /// Request rumble on the physical controller (0..=255 per motor).
    pub fn set_rumble(&self, left: u8, right: u8) {
        if let Ok(mut r) = self.rumble.lock() {
            *r = (left, right);
        }
    }
}

impl Drop for GamepadMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Read the full controller state from a `gilrs` gamepad.
fn read_state(gp: &gilrs::Gamepad<'_>) -> ControllerState {
    let mut s = ControllerState::idle();
    let mut press = |button: Button, on: bool| {
        if on {
            s.set_pressed(button, true);
        }
    };
    press(Button::Cross, gp.is_pressed(GilrsButton::South));
    press(Button::Moon, gp.is_pressed(GilrsButton::East));
    press(Button::Box, gp.is_pressed(GilrsButton::West));
    press(Button::Pyramid, gp.is_pressed(GilrsButton::North));
    press(Button::L1, gp.is_pressed(GilrsButton::LeftTrigger));
    press(Button::R1, gp.is_pressed(GilrsButton::RightTrigger));
    press(Button::L3, gp.is_pressed(GilrsButton::LeftThumb));
    press(Button::R3, gp.is_pressed(GilrsButton::RightThumb));
    press(Button::Options, gp.is_pressed(GilrsButton::Start));
    press(Button::Share, gp.is_pressed(GilrsButton::Select));
    press(Button::Ps, gp.is_pressed(GilrsButton::Mode));
    press(Button::DpadUp, gp.is_pressed(GilrsButton::DPadUp));
    press(Button::DpadDown, gp.is_pressed(GilrsButton::DPadDown));
    press(Button::DpadLeft, gp.is_pressed(GilrsButton::DPadLeft));
    press(Button::DpadRight, gp.is_pressed(GilrsButton::DPadRight));

    // Analog triggers: LeftZ/RightZ carry 0..1 on DualShock/DualSense/XInput.
    let mut l2 = (gp.value(Axis::LeftZ).clamp(0.0, 1.0) * 255.0) as u8;
    let mut r2 = (gp.value(Axis::RightZ).clamp(0.0, 1.0) * 255.0) as u8;
    if gp.is_pressed(GilrsButton::LeftTrigger2) && l2 == 0 {
        l2 = 255;
    }
    if gp.is_pressed(GilrsButton::RightTrigger2) && r2 == 0 {
        r2 = 255;
    }
    if l2 > 0 {
        s.set_pressed(Button::L2, true);
        s.l2_state = l2;
    }
    if r2 > 0 {
        s.set_pressed(Button::R2, true);
        s.r2_state = r2;
    }

    // Sticks with a small deadzone. gilrs Y is positive down, while the
    // Remote Play feedback expects positive up.
    const DEADZONE: f32 = 0.12;
    let axis = |a: Axis| -> i16 {
        let v = gp.value(a);
        if v.abs() < DEADZONE {
            0
        } else {
            (v.clamp(-1.0, 1.0) * 32767.0) as i16
        }
    };
    s.left_x = axis(Axis::LeftStickX);
    s.left_y = -axis(Axis::LeftStickY);
    s.right_x = axis(Axis::RightStickX);
    s.right_y = -axis(Axis::RightStickY);
    s
}

/// Merge two controller states: buttons are ORed, triggers take the stronger
/// value, sticks prefer the first (keyboard/overlay) source when deflected,
/// and touch contacts from `pad` are copied into free slots.
pub fn merge(keyboard: &ControllerState, pad: &ControllerState) -> ControllerState {
    let mut out = keyboard.clone();
    out.buttons |= pad.buttons;
    out.l2_state = out.l2_state.max(pad.l2_state);
    out.r2_state = out.r2_state.max(pad.r2_state);
    if out.left_x == 0 {
        out.left_x = pad.left_x;
    }
    if out.left_y == 0 {
        out.left_y = pad.left_y;
    }
    if out.right_x == 0 {
        out.right_x = pad.right_x;
    }
    if out.right_y == 0 {
        out.right_y = pad.right_y;
    }
    for touch in pad.touches.iter().copied().filter(|t| t.id >= 0) {
        let Some(slot_idx) = out.touches.iter().position(|t| t.id < 0) else {
            break;
        };
        let mut merged = touch;
        if out.touches.iter().any(|t| t.id == touch.id) {
            let mut next = out.touch_id_next;
            while out.touches.iter().any(|t| t.id == next as i8) {
                next = (next + 1) & 0x7f;
            }
            merged.id = next as i8;
            out.touch_id_next = (next + 1) & 0x7f;
        }
        out.touches[slot_idx] = merged;
    }
    out.touch_id_next = out.touch_id_next.max(pad.touch_id_next);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use kairo_core::ControllerTouch;

    #[test]
    fn merge_preserves_touch_contacts() {
        let kb = ControllerState::idle();
        let mut overlay = ControllerState::idle();
        let id = overlay.start_touch(1200, 800);
        overlay.set_pressed(Button::Touchpad, true);
        let merged = merge(&kb, &overlay);
        assert!(merged.is_pressed(Button::Touchpad));
        assert_eq!(merged.touches[0].id, id);
        assert_eq!(merged.touches[0].x, 1200);
        assert_eq!(merged.touches[0].y, 800);
        // Merging a second source with a conflicting id assigns a fresh id.
        let mut second = ControllerState::idle();
        second.touches[0] = ControllerTouch { id, x: 10, y: 20 };
        let both = merge(&merged, &second);
        assert_eq!(both.touches[0].id, id);
        assert_eq!(both.touches[1].x, 10);
        assert_ne!(both.touches[1].id, id);
    }

    #[test]
    fn merge_combines_keyboard_and_gamepad() {
        let mut kb = ControllerState::idle();
        kb.set_pressed(Button::Cross, true);
        kb.left_x = 12000;
        let mut pad = ControllerState::idle();
        pad.set_pressed(Button::Moon, true);
        pad.set_pressed(Button::R2, true);
        pad.r2_state = 200;
        pad.left_x = -20000;
        pad.right_y = 15000;
        let merged = merge(&kb, &pad);
        assert!(merged.is_pressed(Button::Cross));
        assert!(merged.is_pressed(Button::Moon));
        assert!(merged.is_pressed(Button::R2));
        assert_eq!(merged.r2_state, 200);
        assert_eq!(merged.left_x, 12000);
        assert_eq!(merged.right_y, 15000);
    }
}
