use anyhow::Result;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use foreign_types::ForeignType;
use std::time::{Duration, Instant};

use crate::keyboard::CONTROL_COMMAND_FLAGS;
use crate::KeyboardInjector;

extern "C" {
    fn CGEventCreateScrollWheelEvent2(
        source: *mut core_graphics::sys::CGEventSource,
        units: u32,
        wheel_count: u32,
        wheel1: i32,
        wheel2: i32,
        wheel3: i32,
    ) -> *mut core_graphics::sys::CGEvent;
}

/// ScrollEventUnit::Line
const SCROLL_UNIT_LINE: u32 = 1;

/// RDP sends ±120 wheel units per physical notch (MS-RDPBCGR 2.2.8.1.1.3.1.1.3).
pub const WHEEL_UNITS_PER_NOTCH: i32 = 120;
/// Lines scrolled per notch; matches the Windows default.
pub const LINES_PER_NOTCH: i32 = 3;

/// Max interval between clicks to count as a multi-click.
const MULTI_CLICK_INTERVAL: Duration = Duration::from_millis(500);
/// Max cursor movement (px, per axis) between clicks to count as a multi-click.
const MULTI_CLICK_SLOP: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left = 0,
    Right = 1,
    Middle = 2,
    Button4 = 3,
    Button5 = 4,
}

impl MouseButton {
    const ALL: [Self; 5] = [Self::Left, Self::Right, Self::Middle, Self::Button4, Self::Button5];

    fn bit(self) -> u8 {
        1 << (self as u8)
    }

    fn cg(self) -> CGMouseButton {
        match self {
            MouseButton::Left => CGMouseButton::Left,
            MouseButton::Right => CGMouseButton::Right,
            // The binding has only three constructor values. OtherMouse events
            // carry the actual zero-based button number in their event field.
            Self::Middle | Self::Button4 | Self::Button5 => CGMouseButton::Center,
        }
    }

    fn dragged_type(self) -> CGEventType {
        match self {
            MouseButton::Left => CGEventType::LeftMouseDragged,
            MouseButton::Right => CGEventType::RightMouseDragged,
            Self::Middle | Self::Button4 | Self::Button5 => CGEventType::OtherMouseDragged,
        }
    }

    fn down_up_type(self, pressed: bool) -> CGEventType {
        match (self, pressed) {
            (MouseButton::Left, true) => CGEventType::LeftMouseDown,
            (MouseButton::Left, false) => CGEventType::LeftMouseUp,
            (MouseButton::Right, true) => CGEventType::RightMouseDown,
            (MouseButton::Right, false) => CGEventType::RightMouseUp,
            (_, true) => CGEventType::OtherMouseDown,
            (_, false) => CGEventType::OtherMouseUp,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LastClick {
    button: MouseButton,
    at: Instant,
    x: i32,
    y: i32,
    count: i64,
}

/// Per-connection mouse state needed to synthesize correct CGEvents.
#[derive(Debug, Default)]
struct MouseState {
    /// Mapped keys at the time of this pointer event, if a keyboard is available.
    keyboard_modifiers: Option<CGEventFlags>,
    /// Bitset of currently held buttons (see `MouseButton::bit`).
    pressed: u8,
    last_click: Option<LastClick>,
    /// Sub-notch wheel remainders, in RDP units.
    wheel_acc_v: i32,
    wheel_acc_h: i32,
}

/// Compute the `kCGMouseEventClickState` for a new press.
fn next_click_count(prev: Option<&LastClick>, button: MouseButton, now: Instant, x: i32, y: i32) -> i64 {
    match prev {
        Some(p)
            if p.button == button
                && now.duration_since(p.at) <= MULTI_CLICK_INTERVAL
                && p.x.abs_diff(x) <= MULTI_CLICK_SLOP
                && p.y.abs_diff(y) <= MULTI_CLICK_SLOP =>
        {
            p.count + 1
        }
        _ => 1,
    }
}

/// Convert RDP wheel units into whole scroll lines, carrying the sub-notch
/// remainder in `acc` so high-resolution wheels still add up correctly.
fn wheel_units_to_lines(acc: &mut i32, units: i32) -> i32 {
    *acc += units;
    let notches = *acc / WHEEL_UNITS_PER_NOTCH;
    *acc -= notches * WHEEL_UNITS_PER_NOTCH;
    notches * LINES_PER_NOTCH
}

pub struct MouseInjector {
    state: MouseState,
}

impl MouseInjector {
    pub fn new() -> Result<Self> {
        let _ = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| anyhow::anyhow!("Failed to create CGEventSource — check Accessibility permission"))?;
        Ok(Self { state: MouseState::default() })
    }

    fn source() -> Result<CGEventSource> {
        CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| anyhow::anyhow!("Failed to create CGEventSource"))
    }

    pub fn location() -> Result<(f64, f64)> {
        let point = CGEvent::new(Self::source()?)
            .map_err(|_| anyhow::anyhow!("Failed to read pointer location"))?.location();
        Ok((point.x, point.y))
    }

    pub fn set_keyboard_modifiers(&mut self, keyboard: Option<&KeyboardInjector>) {
        self.state.keyboard_modifiers = keyboard.map(KeyboardInjector::modifier_flags);
    }

    pub(crate) fn apply_modifiers(&self, event: &CGEvent) {
        // HID can still report the previous chord after the remote key-up.
        // Replace both aggregate and side flags before posting pointer events.
        if let Some(held) = self.state.keyboard_modifiers {
            let mut flags = event.get_flags();
            flags.remove(CONTROL_COMMAND_FLAGS);
            event.set_flags(flags | (held & CONTROL_COMMAND_FLAGS));
        }
    }

    /// Prefer the primary buttons when multiple buttons are held.
    fn held_button(&self) -> Option<MouseButton> {
        MouseButton::ALL
            .into_iter()
            .find(|b| self.state.pressed & b.bit() != 0)
    }

    pub fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        self.motion_event(x, y, None)?.post(CGEventTapLocation::HID);
        Ok(())
    }

    pub fn move_relative(&mut self, x: i32, y: i32, dx: i32, dy: i32) -> Result<()> {
        self.motion_event(x, y, Some((dx, dy)))?.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn motion_event(&self, x: i32, y: i32, delta: Option<(i32, i32)>) -> Result<CGEvent> {
        let point = CGPoint::new(x as f64, y as f64);
        let source = Self::source()?;
        let (event_type, cg_button) = match self.held_button() {
            Some(b) => (b.dragged_type(), b.cg()),
            None => (CGEventType::MouseMoved, CGMouseButton::Left),
        };
        let event = CGEvent::new_mouse_event(source, event_type, point, cg_button)
            .map_err(|_| anyhow::anyhow!("Failed to create mouse move event"))?;

        if let Some(b) = self.held_button() {
            event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, b as i64);
            if let Some(lc) = self.state.last_click.filter(|lc| lc.button == b) {
                event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, lc.count);
            }
        }

        if let Some((dx, dy)) = delta {
            event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_X, i64::from(dx));
            event.set_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y, i64::from(dy));
        }
        self.apply_modifiers(&event);
        Ok(event)
    }

    pub fn button_event(&mut self, button: MouseButton, pressed: bool, x: i32, y: i32) -> Result<()> {
        self.make_button_event(button, pressed, x, y)?.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn make_button_event(&mut self, button: MouseButton, pressed: bool, x: i32, y: i32) -> Result<CGEvent> {
        let point = CGPoint::new(x as f64, y as f64);

        let click_count = if pressed {
            let now = Instant::now();
            let count = next_click_count(self.state.last_click.as_ref(), button, now, x, y);
            self.state.last_click = Some(LastClick { button, at: now, x, y, count });
            self.state.pressed |= button.bit();
            count
        } else {
            self.state.pressed &= !button.bit();
            self.state
                .last_click
                .filter(|lc| lc.button == button)
                .map_or(1, |lc| lc.count)
        };

        let source = Self::source()?;
        let event = CGEvent::new_mouse_event(source, button.down_up_type(pressed), point, button.cg())
            .map_err(|_| anyhow::anyhow!("Failed to create mouse button event"))?;
        event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_count);
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, button as i64);

        self.apply_modifiers(&event);
        Ok(event)
    }

    pub fn release_all(&mut self, x: i32, y: i32) {
        for button in MouseButton::ALL {
            if self.state.pressed & button.bit() != 0 {
                if let Err(error) = self.button_event(button, false, x, y) {
                    tracing::warn!(%error, ?button, "Failed to release mouse button");
                }
            }
        }
        self.state = MouseState::default();
    }

    /// Scroll by RDP wheel units (±120 per notch). Positive vertical = away from user (scroll up).
    pub fn scroll(&mut self, vertical_units: i16, horizontal_units: i16) -> Result<()> {
        let lines_v = wheel_units_to_lines(&mut self.state.wheel_acc_v, vertical_units as i32);
        let lines_h = wheel_units_to_lines(&mut self.state.wheel_acc_h, horizontal_units as i32);
        if lines_v == 0 && lines_h == 0 {
            return Ok(());
        }
        unsafe {
            let event_ref = CGEventCreateScrollWheelEvent2(
                std::ptr::null_mut(),
                SCROLL_UNIT_LINE,
                2,
                lines_v,
                lines_h,
                0,
            );
            if event_ref.is_null() {
                return Err(anyhow::anyhow!("Failed to create scroll event"));
            }
            let event = CGEvent::from_ptr(event_ref);
            self.apply_modifiers(&event);
            event.post(CGEventTapLocation::HID);
        }
        tracing::trace!(vertical_units, horizontal_units, lines_v, lines_h, "Mouse scroll");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(button: MouseButton, at: Instant, x: i32, y: i32, count: i64) -> LastClick {
        LastClick { button, at, x, y, count }
    }

    #[test]
    fn click_count_single_then_double_then_triple() {
        let t0 = Instant::now();
        assert_eq!(next_click_count(None, MouseButton::Left, t0, 10, 10), 1);
        let first = click(MouseButton::Left, t0, 10, 10, 1);
        let t1 = t0 + Duration::from_millis(200);
        assert_eq!(next_click_count(Some(&first), MouseButton::Left, t1, 12, 9), 2);
        let second = click(MouseButton::Left, t1, 12, 9, 2);
        let t2 = t1 + Duration::from_millis(300);
        assert_eq!(next_click_count(Some(&second), MouseButton::Left, t2, 12, 9), 3);
    }

    #[test]
    fn click_count_resets_on_timeout_distance_or_other_button() {
        let t0 = Instant::now();
        let first = click(MouseButton::Left, t0, 10, 10, 1);
        let late = t0 + Duration::from_millis(501);
        assert_eq!(next_click_count(Some(&first), MouseButton::Left, late, 10, 10), 1);
        let t1 = t0 + Duration::from_millis(100);
        assert_eq!(next_click_count(Some(&first), MouseButton::Left, t1, 10, 15), 1);
        assert_eq!(next_click_count(Some(&first), MouseButton::Right, t1, 10, 10), 1);
        let left_display = click(MouseButton::Left, t0, -1920, -100, 1);
        assert_eq!(next_click_count(Some(&left_display), MouseButton::Left, t1, -1918, -99), 2);
        assert_eq!(next_click_count(Some(&left_display), MouseButton::Left, t1, 10, -100), 1);
    }

    #[test]
    fn wheel_one_notch_is_three_lines_and_keeps_sign() {
        let mut acc = 0;
        assert_eq!(wheel_units_to_lines(&mut acc, 120), LINES_PER_NOTCH);
        assert_eq!(wheel_units_to_lines(&mut acc, -120), -LINES_PER_NOTCH);
        assert_eq!(wheel_units_to_lines(&mut acc, 240), 2 * LINES_PER_NOTCH);
        assert_eq!(acc, 0);
    }

    #[test]
    fn wheel_sub_notch_deltas_accumulate() {
        let mut acc = 0;
        assert_eq!(wheel_units_to_lines(&mut acc, 40), 0);
        assert_eq!(wheel_units_to_lines(&mut acc, 40), 0);
        assert_eq!(wheel_units_to_lines(&mut acc, 40), LINES_PER_NOTCH);
        assert_eq!(acc, 0);
        assert_eq!(wheel_units_to_lines(&mut acc, -130), -LINES_PER_NOTCH);
        assert_eq!(acc, -10);
        assert_eq!(wheel_units_to_lines(&mut acc, 10), 0);
        assert_eq!(acc, 0);
    }

    #[test]
    fn side_buttons_preserve_number_and_relative_drag_without_posting() {
        let mut mouse = MouseInjector::new().unwrap();
        for (button, number) in [(MouseButton::Button4, 3), (MouseButton::Button5, 4)] {
            let down = mouse.make_button_event(button, true, 20, 30).unwrap();
            let drag = mouse.motion_event(16, 32, Some((-4, 2))).unwrap();
            let up = mouse.make_button_event(button, false, 16, 32).unwrap();
            assert!(matches!(down.get_type(), CGEventType::OtherMouseDown));
            assert!(matches!(drag.get_type(), CGEventType::OtherMouseDragged));
            assert!(matches!(up.get_type(), CGEventType::OtherMouseUp));
            assert_eq!(drag.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X), -4);
            assert_eq!(drag.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y), 2);
            for event in [down, drag, up] {
                assert_eq!(event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER), number);
            }
        }
    }

    #[test]
    fn button_bits_are_distinct() {
        assert_eq!(MouseButton::ALL.map(MouseButton::bit), [1, 2, 4, 8, 16]);
    }
}
