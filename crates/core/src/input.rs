//! The platform-neutral input model: what capture backends produce and injection backends
//! consume.
//!
//! Keys travel by physical position ([`HidUsage`]), pointer motion as relative deltas in logical
//! pixels, and wheels in 120ths of a detent, the unit that Windows' `WHEEL_DELTA` and Linux's
//! high-resolution wheel events share.

use mkc_proto::HidUsage;
use mkc_proto::message::{Message, Scroll};

pub use mkc_proto::PointerButton;

/// One input event, as captured on the sending machine and injected on the receiving one.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    /// Relative pointer motion in logical pixels.
    PointerMotion { dx: f64, dy: f64 },
    /// A pointer button changed state.
    Button {
        button: PointerButton,
        pressed: bool,
    },
    /// Wheel motion in 120ths of a detent; positive `y` scrolls down and positive `x` right.
    ScrollDiscrete { x120: i32, y120: i32 },
    /// Smooth scrolling in logical pixels, as touchpads produce.
    ScrollSmooth { dx: f64, dy: f64 },
    /// Smooth scrolling stopped on the flagged axes, which may start kinetic scrolling.
    ScrollStop { x: bool, y: bool },
    /// A key changed state.
    Key { key: HidUsage, pressed: bool },
}

impl InputEvent {
    /// The wire message carrying this event in crossing `epoch`.
    pub fn to_message(self, epoch: u32) -> Message {
        match self {
            InputEvent::PointerMotion { dx, dy } => Message::Motion {
                epoch,
                dx: dx as f32,
                dy: dy as f32,
            },
            InputEvent::Button { button, pressed } => Message::Button {
                epoch,
                button,
                pressed,
            },
            InputEvent::ScrollDiscrete { x120, y120 } => Message::Scroll {
                epoch,
                scroll: Scroll::Discrete { x120, y120 },
            },
            InputEvent::ScrollSmooth { dx, dy } => Message::Scroll {
                epoch,
                scroll: Scroll::Smooth {
                    dx: dx as f32,
                    dy: dy as f32,
                },
            },
            InputEvent::ScrollStop { x, y } => Message::Scroll {
                epoch,
                scroll: Scroll::Stop { x, y },
            },
            InputEvent::Key { key, pressed } => Message::Key {
                epoch,
                key,
                pressed,
            },
        }
    }

    /// The event an input message carries, or `None` for any other message.
    pub fn from_message(message: &Message) -> Option<Self> {
        Some(match *message {
            Message::Motion { dx, dy, .. } => InputEvent::PointerMotion {
                dx: dx.into(),
                dy: dy.into(),
            },
            Message::Button {
                button, pressed, ..
            } => InputEvent::Button { button, pressed },
            Message::Scroll { scroll, .. } => match scroll {
                Scroll::Discrete { x120, y120 } => InputEvent::ScrollDiscrete { x120, y120 },
                Scroll::Smooth { dx, dy } => InputEvent::ScrollSmooth {
                    dx: dx.into(),
                    dy: dy.into(),
                },
                Scroll::Stop { x, y } => InputEvent::ScrollStop { x, y },
            },
            Message::Key { key, pressed, .. } => InputEvent::Key { key, pressed },
            _ => return None,
        })
    }
}

/// The keys and buttons an injector holds down, so that it can release them all and can drop
/// releases of anything it never pressed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Held {
    keys: Vec<HidUsage>,
    buttons: Vec<PointerButton>,
}

impl Held {
    /// Records `event` before it is injected. False for the release of a key or button that is
    /// not held, which the injector should drop.
    pub fn record(&mut self, event: &InputEvent) -> bool {
        match *event {
            InputEvent::Key { key, pressed } => track(&mut self.keys, key, pressed),
            InputEvent::Button { button, pressed } => track(&mut self.buttons, button, pressed),
            _ => true,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty() && self.buttons.is_empty()
    }

    /// Release events for everything held, buttons first and then keys in reverse order of
    /// pressing, leaving nothing held.
    pub fn releases(&mut self) -> Vec<InputEvent> {
        let buttons = self.buttons.drain(..).map(|button| InputEvent::Button {
            button,
            pressed: false,
        });
        let keys = self.keys.drain(..).rev().map(|key| InputEvent::Key {
            key,
            pressed: false,
        });
        buttons.chain(keys).collect()
    }
}

fn track<T: PartialEq>(held: &mut Vec<T>, item: T, pressed: bool) -> bool {
    let index = held.iter().position(|down| *down == item);
    match (pressed, index) {
        (true, None) => {
            held.push(item);
            true
        }
        (true, Some(_)) => true,
        (false, Some(index)) => {
            held.remove(index);
            true
        }
        (false, None) => false,
    }
}

#[cfg(test)]
mod tests {
    use mkc_proto::HidUsage;
    use mkc_proto::message::Message;

    use super::{Held, InputEvent, PointerButton};

    #[test]
    fn events_round_trip_through_messages() {
        let events = [
            InputEvent::PointerMotion { dx: 1.5, dy: -2.0 },
            InputEvent::Button {
                button: PointerButton::Middle,
                pressed: true,
            },
            InputEvent::ScrollDiscrete { x120: 0, y120: 120 },
            InputEvent::ScrollSmooth { dx: 0.5, dy: 0.0 },
            InputEvent::ScrollStop { x: true, y: false },
            InputEvent::Key {
                key: HidUsage::KEY_A,
                pressed: false,
            },
        ];
        for event in events {
            let message = event.to_message(3);
            assert_eq!(message.epoch(), Some(3));
            assert_eq!(InputEvent::from_message(&message), Some(event));
        }
        assert_eq!(InputEvent::from_message(&Message::Leave { epoch: 3 }), None);
    }

    #[test]
    fn held_inputs_release_in_reverse_and_drop_strays() {
        let mut held = Held::default();
        let press = |key| InputEvent::Key { key, pressed: true };
        assert!(held.record(&press(HidUsage::SHIFT_LEFT)));
        assert!(held.record(&press(HidUsage::KEY_A)));
        assert!(held.record(&InputEvent::Button {
            button: PointerButton::Left,
            pressed: true
        }));
        // A release of a key mkc never pressed is dropped.
        assert!(!held.record(&InputEvent::Key {
            key: HidUsage::KEY_B,
            pressed: false
        }));
        assert_eq!(
            held.releases(),
            [
                InputEvent::Button {
                    button: PointerButton::Left,
                    pressed: false
                },
                InputEvent::Key {
                    key: HidUsage::KEY_A,
                    pressed: false
                },
                InputEvent::Key {
                    key: HidUsage::SHIFT_LEFT,
                    pressed: false
                },
            ]
        );
        assert!(held.is_empty());
    }
}
