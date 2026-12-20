//! Native TOUCH / PEN frames decoded on the control channel and mapped onto
//! the headless Wayland virtual pointer (`zwlr_virtual_pointer_v1`).
//!
//! wlroots' virtual input protocols cover pointer and keyboard only, so Linux
//! hosts translate touch and pen contacts into pointer motion, buttons and
//! two-finger scrolling. This keeps touch screens and pens usable from native
//! Windows controllers and touch browsers.

use crate::wayland::InputCommand;
use anyhow::{Result, ensure};
use prost::Message as _;
use std::collections::BTreeMap;

/// Whether a TOUCH frame is malformed in a way that must release every contact.
fn invalid_pointer_frame() -> anyhow::Error {
    anyhow::anyhow!("invalid pointer frame")
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Touch {
    #[prost(int32, optional, tag = "1")]
    pub screen_id: Option<i32>,
    #[prost(message, repeated, tag = "2")]
    pub contacts: Vec<Contact>,
    #[prost(uint32, tag = "3")]
    pub time_us: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Contact {
    #[prost(uint32, tag = "1")]
    pub id: u32,
    #[prost(enumeration = "TouchPhase", tag = "2")]
    pub phase: i32,
    #[prost(float, tag = "3")]
    pub x: f32,
    #[prost(float, tag = "4")]
    pub y: f32,
    #[prost(float, tag = "5")]
    pub pressure: f32,
    #[prost(float, tag = "6")]
    pub width: f32,
    #[prost(float, tag = "7")]
    pub height: f32,
    #[prost(uint32, tag = "8")]
    pub orientation: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum TouchPhase {
    Unspecified = 0,
    Down = 1,
    Move = 2,
    Up = 3,
    Cancel = 4,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct Pen {
    #[prost(int32, optional, tag = "1")]
    pub screen_id: Option<i32>,
    #[prost(message, repeated, tag = "2")]
    pub samples: Vec<PenSample>,
    #[prost(uint32, tag = "3")]
    pub time_us: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct PenSample {
    #[prost(enumeration = "PenPhase", tag = "1")]
    pub phase: i32,
    #[prost(float, tag = "2")]
    pub x: f32,
    #[prost(float, tag = "3")]
    pub y: f32,
    #[prost(float, tag = "4")]
    pub pressure: f32,
    #[prost(sint32, tag = "5")]
    pub tilt_x: i32,
    #[prost(sint32, tag = "6")]
    pub tilt_y: i32,
    #[prost(uint32, tag = "7")]
    pub twist: u32,
    #[prost(uint32, tag = "8")]
    pub buttons: u32,
    #[prost(uint32, tag = "9")]
    pub age_us: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, prost::Enumeration)]
#[repr(i32)]
pub enum PenPhase {
    Unspecified = 0,
    Hover = 1,
    Down = 2,
    Move = 3,
    Up = 4,
    Leave = 5,
    Cancel = 6,
}

const MAX_TOUCH_CONTACTS: usize = 10;
const MAX_PEN_SAMPLES: usize = 16;
/// Approximate output used to turn normalized two-finger motion into wheel
/// deltas (the Wayland pointer axis uses scroll distance, not normalized units).
const WHEEL_SCREEN_W: f32 = 1920.0;
const WHEEL_SCREEN_H: f32 = 1080.0;

#[derive(Default)]
pub struct PointerEmulator {
    contacts: BTreeMap<u32, (f32, f32)>,
    primary: Option<u32>,
    left_down: bool,
    last_multi: Option<(f32, f32)>,
    pen_button: Option<u32>,
}

impl PointerEmulator {
    pub fn touch_bytes(&mut self, body: &[u8]) -> Result<Vec<InputCommand>> {
        let msg = Touch::decode(body).map_err(|_| invalid_pointer_frame())?;
        self.touch(&msg)
    }

    pub fn pen_bytes(&mut self, body: &[u8]) -> Result<Vec<InputCommand>> {
        let msg = Pen::decode(body).map_err(|_| invalid_pointer_frame())?;
        self.pen(&msg)
    }

    pub fn touch(&mut self, msg: &Touch) -> Result<Vec<InputCommand>> {
        ensure!(
            msg.contacts.len() <= MAX_TOUCH_CONTACTS,
            "too many touch contacts"
        );
        for c in &msg.contacts {
            ensure!((1..=255).contains(&c.id), "invalid touch contact id");
            ensure!(
                matches!(
                    c.phase,
                    p if p == TouchPhase::Down as i32
                        || p == TouchPhase::Move as i32
                        || p == TouchPhase::Up as i32
                        || p == TouchPhase::Cancel as i32
                ),
                "invalid touch phase"
            );
            ensure!(unit(c.x) && unit(c.y), "touch contact out of range");
            ensure!(
                c.pressure.is_finite() && (0.0..=1.0).contains(&c.pressure),
                "touch pressure out of range"
            );
        }

        let mut out = Vec::new();
        let mut next = self.contacts.clone();
        for c in &msg.contacts {
            if c.phase == TouchPhase::Up as i32 || c.phase == TouchPhase::Cancel as i32 {
                next.remove(&c.id);
            } else {
                next.insert(c.id, (c.x.clamp(0.0, 1.0), c.y.clamp(0.0, 1.0)));
            }
        }

        if next.len() >= 2 {
            // Two or more fingers drive scrolling; drop any single-finger drag.
            if self.left_down {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: false,
                });
                self.left_down = false;
            }
            self.primary = None;
            let count = next.len() as f32;
            let cx = next.values().map(|p| p.0).sum::<f32>() / count;
            let cy = next.values().map(|p| p.1).sum::<f32>() / count;
            if let Some((lx, ly)) = self.last_multi {
                let dx = ((cx - lx) * WHEEL_SCREEN_W).round() as i32;
                let dy = ((cy - ly) * WHEEL_SCREEN_H).round() as i32;
                if dx != 0 || dy != 0 {
                    out.push(InputCommand::MouseWheel { dx, dy });
                }
            }
            self.last_multi = Some((cx, cy));
            self.contacts = next;
            return Ok(out);
        }
        self.last_multi = None;

        if next.is_empty() {
            if let Some(c) = msg
                .contacts
                .iter()
                .find(|c| c.phase == TouchPhase::Up as i32 || c.phase == TouchPhase::Cancel as i32)
            {
                out.push(InputCommand::MouseAbsolute {
                    x: f64::from(c.x.clamp(0.0, 1.0)),
                    y: f64::from(c.y.clamp(0.0, 1.0)),
                });
            }
            if self.left_down {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: false,
                });
                self.left_down = false;
            }
            self.primary = None;
            self.contacts = next;
            return Ok(out);
        }

        let (&id, &(x, y)) = next.iter().next().expect("one contact");
        let phase = msg
            .contacts
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.phase)
            .unwrap_or(TouchPhase::Move as i32);
        let switched = self.primary != Some(id);
        if switched {
            // Coming from multi-touch or replacing a lifted primary: only move.
            self.primary = Some(id);
            out.push(InputCommand::MouseAbsolute {
                x: f64::from(x),
                y: f64::from(y),
            });
            if self.contacts.is_empty()
                && !self.left_down
                && phase == TouchPhase::Down as i32
            {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: true,
                });
                self.left_down = true;
            }
        } else {
            out.push(InputCommand::MouseAbsolute {
                x: f64::from(x),
                y: f64::from(y),
            });
            if phase == TouchPhase::Down as i32 && !self.left_down {
                out.push(InputCommand::MouseButton {
                    button: 1,
                    down: true,
                });
                self.left_down = true;
            }
        }
        self.contacts = next;
        Ok(out)
    }

    pub fn pen(&mut self, msg: &Pen) -> Result<Vec<InputCommand>> {
        ensure!(
            (1..=MAX_PEN_SAMPLES).contains(&msg.samples.len()),
            "invalid pen sample count"
        );
        for s in &msg.samples {
            ensure!(
                matches!(
                    s.phase,
                    p if p == PenPhase::Hover as i32
                        || p == PenPhase::Down as i32
                        || p == PenPhase::Move as i32
                        || p == PenPhase::Up as i32
                        || p == PenPhase::Leave as i32
                        || p == PenPhase::Cancel as i32
                ),
                "invalid pen phase"
            );
            ensure!(unit(s.x) && unit(s.y), "pen sample out of range");
            ensure!(
                s.pressure.is_finite() && (0.0..=1.0).contains(&s.pressure),
                "pen pressure out of range"
            );
            ensure!(s.buttons & !3 == 0, "invalid pen buttons");
        }

        let mut out = Vec::new();
        for s in &msg.samples {
            let x = f64::from(s.x.clamp(0.0, 1.0));
            let y = f64::from(s.y.clamp(0.0, 1.0));
            match s.phase {
                p if p == PenPhase::Hover as i32 => {
                    if self.pen_button.is_none() {
                        out.push(InputCommand::MouseAbsolute { x, y });
                    }
                }
                p if p == PenPhase::Down as i32 => {
                    out.push(InputCommand::MouseAbsolute { x, y });
                    if self.pen_button.is_none() {
                        // Barrel button is a secondary click; eraser/tip use left.
                        let button = if s.buttons & 1 != 0 && s.buttons & 2 == 0 {
                            2
                        } else {
                            1
                        };
                        out.push(InputCommand::MouseButton {
                            button,
                            down: true,
                        });
                        self.pen_button = Some(button);
                    }
                }
                p if p == PenPhase::Move as i32 => {
                    out.push(InputCommand::MouseAbsolute { x, y });
                }
                p if p == PenPhase::Up as i32 => {
                    out.push(InputCommand::MouseAbsolute { x, y });
                    self.release_pen(&mut out);
                }
                p if p == PenPhase::Leave as i32 || p == PenPhase::Cancel as i32 => {
                    self.release_pen(&mut out);
                }
                _ => {}
            }
        }
        Ok(out)
    }

    fn release_pen(&mut self, out: &mut Vec<InputCommand>) {
        if let Some(button) = self.pen_button.take() {
            out.push(InputCommand::MouseButton {
                button,
                down: false,
            });
        }
    }

    /// Release every emulated button and forget active contacts.
    pub fn release_commands(&mut self) -> Vec<InputCommand> {
        let mut out = Vec::new();
        if self.left_down {
            out.push(InputCommand::MouseButton {
                button: 1,
                down: false,
            });
            self.left_down = false;
        }
        self.release_pen(&mut out);
        self.contacts.clear();
        self.primary = None;
        self.last_multi = None;
        out
    }
}

fn unit(value: f32) -> bool {
    value.is_finite() && (0.0..=1.0).contains(&value)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: u32, phase: TouchPhase, x: f32, y: f32) -> Contact {
        Contact {
            id,
            phase: phase as i32,
            x,
            y,
            pressure: 0.5,
            width: 0.0,
            height: 0.0,
            orientation: 0,
        }
    }

    fn touch(contacts: Vec<Contact>) -> Touch {
        Touch {
            screen_id: Some(0),
            contacts,
            time_us: 0,
        }
    }

    #[test]
    fn single_finger_tap_and_drag() {
        let mut p = PointerEmulator::default();
        let down = p
            .touch(&touch(vec![contact(7, TouchPhase::Down, 0.25, 0.5)]))
            .unwrap();
        assert!(matches!(
            down.as_slice(),
            [
                InputCommand::MouseAbsolute { x: 0.25, y: 0.5 },
                InputCommand::MouseButton { button: 1, down: true }
            ]
        ));
        let moved = p
            .touch(&touch(vec![contact(7, TouchPhase::Move, 0.75, 0.5)]))
            .unwrap();
        assert!(matches!(
            moved.as_slice(),
            [InputCommand::MouseAbsolute { x: 0.75, y: 0.5 }]
        ));
        let up = p
            .touch(&touch(vec![contact(7, TouchPhase::Up, 0.75, 0.75)]))
            .unwrap();
        assert!(matches!(
            up.as_slice(),
            [
                InputCommand::MouseAbsolute { x: 0.75, y: 0.75 },
                InputCommand::MouseButton { button: 1, down: false }
            ]
        ));
        assert!(p.release_commands().is_empty());
    }

    #[test]
    fn two_fingers_scroll_and_release_drag() {
        let mut p = PointerEmulator::default();
        p.touch(&touch(vec![contact(1, TouchPhase::Down, 0.5, 0.5)]))
            .unwrap();
        let multi = p
            .touch(&touch(vec![
                contact(1, TouchPhase::Move, 0.5, 0.5),
                contact(2, TouchPhase::Down, 0.6, 0.5),
            ]))
            .unwrap();
        assert!(matches!(
            multi.as_slice(),
            [InputCommand::MouseButton { button: 1, down: false }]
        ));
        let scroll = p
            .touch(&touch(vec![
                contact(1, TouchPhase::Move, 0.5, 0.4),
                contact(2, TouchPhase::Move, 0.6, 0.4),
            ]))
            .unwrap();
        assert!(matches!(
            scroll.as_slice(),
            [InputCommand::MouseWheel { dx: _, dy }] if *dy < 0
        ));
        let lifted = p
            .touch(&touch(vec![contact(2, TouchPhase::Up, 0.6, 0.4)]))
            .unwrap();
        assert!(matches!(
            lifted.as_slice(),
            [InputCommand::MouseAbsolute { .. }]
        ));
    }

    #[test]
    fn malformed_touch_releases_held_button() {
        let mut p = PointerEmulator::default();
        p.touch(&touch(vec![contact(1, TouchPhase::Down, 0.5, 0.5)]))
            .unwrap();
        let mut bad = touch(vec![contact(1, TouchPhase::Move, 1.5, 0.5)]);
        assert!(p.touch(&bad).is_err());
        assert!(matches!(
            p.release_commands().as_slice(),
            [InputCommand::MouseButton { button: 1, down: false }]
        ));
        assert!(p.release_commands().is_empty());
        bad.contacts[0].x = 0.5;
        bad.contacts[0].phase = TouchPhase::Up as i32;
        assert!(p.touch(&bad).is_ok());
    }

    #[test]
    fn pen_down_move_up_and_barrel() {
        let mut p = PointerEmulator::default();
        let sample = |phase: PenPhase, x: f32, y: f32, buttons: u32| PenSample {
            phase: phase as i32,
            x,
            y,
            pressure: 0.5,
            tilt_x: 0,
            tilt_y: 0,
            twist: 0,
            buttons,
            age_us: 0,
        };
        let msg = Pen {
            screen_id: Some(0),
            samples: vec![
                sample(PenPhase::Hover, 0.1, 0.2, 0),
                sample(PenPhase::Down, 0.1, 0.2, 0),
                sample(PenPhase::Move, 0.3, 0.4, 1),
                sample(PenPhase::Up, 0.3, 0.4, 0),
            ],
            time_us: 0,
        };
        let out = p.pen(&msg).unwrap();
        assert_eq!(out.len(), 6);
        assert!(matches!(out[0], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(out[1], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(
            out[2],
            InputCommand::MouseButton { button: 1, down: true }
        ));
        assert!(matches!(out[3], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(out[4], InputCommand::MouseAbsolute { .. }));
        assert!(matches!(
            out[5],
            InputCommand::MouseButton { button: 1, down: false }
        ));
        let barrel = Pen {
            screen_id: Some(0),
            samples: vec![sample(PenPhase::Down, 0.5, 0.5, 1)],
            time_us: 0,
        };
        let out = p.pen(&barrel).unwrap();
        assert!(matches!(
            out.as_slice(),
            [InputCommand::MouseAbsolute { .. }, InputCommand::MouseButton { button: 2, down: true }]
        ));
        assert!(matches!(
            p.release_commands().as_slice(),
            [InputCommand::MouseButton { button: 2, down: false }]
        ));
    }
}
