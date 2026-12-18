//! Platform independent switching logic: decides which local events are swallowed
//! and what is sent to the client.

use proto::{BUTTON_FORWARD, BUTTON_LEFT, Msg};

use crate::Side;
use crate::edge::{self, Rect, Size, Step};
use crate::keymap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaveReason {
    Edge,
    ScrollLock,
    /// The capture is stopping (quit, or the session ended).
    Stopped,
}

/// What the capture layer has to do after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// Send on the control channel.
    Send(Msg),
    /// Send on the motion channel (client pixels).
    Motion(i32, i32),
    /// Send `Msg::Enter` with `client`; the local cursor stays pinned at `server`.
    Entered {
        client: (i32, i32),
        server: (i32, i32),
    },
    /// Send `Msg::Leave` and put the local cursor at `warp`.
    Left {
        reason: LeaveReason,
        warp: (i32, i32),
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Local,
    Remote { v: (i32, i32), pin: (i32, i32) },
}

/// A key swallowed while remote; `code` is `None` for keys without an evdev code.
#[derive(Debug, Clone, Copy)]
struct Held {
    vk: u32,
    code: Option<u32>,
}

pub struct Engine {
    side: Side,
    client: Size,
    mode: Mode,
    held_keys: Vec<Held>,
    /// Bit `n` set: button `n` was pressed while remote.
    held_buttons: u32,
    /// Bit `n` set: button `n` was pressed while local and is still down.
    local_buttons: u32,
}

fn bit(button: u8) -> u32 {
    1 << u32::from(button)
}

impl Engine {
    pub fn new(side: Side, client: Size) -> Self {
        Self {
            side,
            client,
            mode: Mode::Local,
            held_keys: Vec::new(),
            held_buttons: 0,
            local_buttons: 0,
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self.mode, Mode::Remote { .. })
    }

    /// Virtual cursor position on the client while remote.
    pub fn virtual_cursor(&self) -> Option<(i32, i32)> {
        match self.mode {
            Mode::Remote { v, .. } => Some(v),
            Mode::Local => None,
        }
    }

    /// The local cursor is at (x, y). `edge` is the monitor it is on when (x, y) is on
    /// the client side edge of the desktop. Returns true to swallow the event.
    pub fn on_local_move(
        &mut self,
        x: i32,
        y: i32,
        edge: Option<Rect>,
        out: &mut Vec<Out>,
    ) -> bool {
        if self.is_remote() {
            return true;
        }
        let Some(monitor) = edge else {
            return false;
        };
        if self.local_buttons != 0 {
            return false;
        }
        let pin = monitor.clamp(x, y);
        let v = edge::enter_point(self.side, pin.0, pin.1, monitor, self.client);
        self.mode = Mode::Remote { v, pin };
        out.push(Out::Entered {
            client: v,
            server: pin,
        });
        true
    }

    /// Relative motion from Raw Input.
    pub fn on_raw_motion(&mut self, dx: i32, dy: i32, out: &mut Vec<Out>) {
        let Mode::Remote { v, pin } = self.mode else {
            return;
        };
        match edge::step(self.side, self.client, v, dx, dy) {
            Step::Move(x, y) => {
                self.mode = Mode::Remote { v: (x, y), pin };
                out.push(Out::Motion(x, y));
            }
            Step::Same => {}
            Step::Leave => self.leave(LeaveReason::Edge, out),
        }
    }

    /// Key event from the low-level hook. Returns true to swallow it.
    pub fn on_key(
        &mut self,
        vk: u32,
        scan: u32,
        extended: bool,
        down: bool,
        out: &mut Vec<Out>,
    ) -> bool {
        if !self.is_remote() {
            return false;
        }
        if vk == keymap::VK_SCROLL {
            if down {
                self.leave(LeaveReason::ScrollLock, out);
            }
            return true;
        }
        if keymap::is_fake_shift(scan, extended) {
            return true;
        }
        let pos = self.held_keys.iter().position(|h| h.vk == vk);
        if down {
            if pos.is_none() {
                let code = keymap::to_evdev(vk, scan, extended);
                self.held_keys.push(Held { vk, code });
                if let Some(code) = code {
                    out.push(Out::Send(Msg::Key { code, down: true }));
                }
            }
            return true;
        }
        match pos {
            Some(i) => {
                let held = self.held_keys.remove(i);
                if let Some(code) = held.code {
                    out.push(Out::Send(Msg::Key { code, down: false }));
                }
                true
            }
            // Pressed before entering: let the local system see the release.
            None => false,
        }
    }

    /// Mouse button from the low-level hook (`BUTTON_*`). Returns true to swallow it.
    pub fn on_button(&mut self, button: u8, down: bool, out: &mut Vec<Out>) -> bool {
        if !(BUTTON_LEFT..=BUTTON_FORWARD).contains(&button) {
            return self.is_remote();
        }
        let b = bit(button);
        if !self.is_remote() {
            if down {
                self.local_buttons |= b;
            } else {
                self.local_buttons &= !b;
            }
            return false;
        }
        if down {
            self.held_buttons |= b;
            out.push(Out::Send(Msg::Button { button, down }));
            return true;
        }
        if self.held_buttons & b != 0 {
            self.held_buttons &= !b;
            out.push(Out::Send(Msg::Button { button, down }));
            return true;
        }
        self.local_buttons &= !b;
        false
    }

    /// Wheel in `WHEEL_DELTA` units, positive dy = up, positive dx = right.
    pub fn on_wheel(&mut self, dx: i32, dy: i32, out: &mut Vec<Out>) -> bool {
        if !self.is_remote() {
            return false;
        }
        if dx != 0 || dy != 0 {
            out.push(Out::Send(Msg::Wheel { dx, dy }));
        }
        true
    }

    /// Leaves remote mode, if in it, before the capture stops.
    pub fn release(&mut self, out: &mut Vec<Out>) {
        self.leave(LeaveReason::Stopped, out);
    }

    fn leave(&mut self, reason: LeaveReason, out: &mut Vec<Out>) {
        let Mode::Remote { pin, .. } = self.mode else {
            return;
        };
        for held in self.held_keys.drain(..).rev() {
            if let Some(code) = held.code {
                out.push(Out::Send(Msg::Key { code, down: false }));
            }
        }
        for button in BUTTON_LEFT..=BUTTON_FORWARD {
            if self.held_buttons & bit(button) != 0 {
                out.push(Out::Send(Msg::Button {
                    button,
                    down: false,
                }));
            }
        }
        self.held_buttons = 0;
        self.mode = Mode::Local;
        out.push(Out::Left {
            reason,
            warp: edge::return_point(self.side, pin),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{BUTTON_RIGHT, WHEEL_DELTA};

    const MON: Rect = Rect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    const CLIENT: Size = Size { w: 2560, h: 1440 };
    const VK_A: u32 = 0x41;
    const VK_LCONTROL: u32 = 0xA2;

    fn entered() -> (Engine, Vec<Out>) {
        let mut e = Engine::new(Side::Right, CLIENT);
        let mut out = Vec::new();
        assert!(e.on_local_move(1919, 540, Some(MON), &mut out));
        (e, out)
    }

    #[test]
    fn local_moves_pass_until_the_edge() {
        let mut e = Engine::new(Side::Right, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_local_move(1000, 540, None, &mut out));
        assert!(!e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(!e.on_wheel(0, WHEEL_DELTA, &mut out));
        e.on_raw_motion(5, 5, &mut out);
        assert!(out.is_empty());
        assert!(!e.is_remote());
    }

    #[test]
    fn enter_then_move_then_leave_at_the_server_side() {
        let (mut e, mut out) = entered();
        assert_eq!(
            out,
            [Out::Entered {
                client: (0, 720),
                server: (1919, 540)
            }]
        );
        out.clear();
        assert!(e.on_local_move(1919, 540, None, &mut out));
        e.on_raw_motion(10, -20, &mut out);
        e.on_raw_motion(0, 0, &mut out);
        e.on_raw_motion(-10, 0, &mut out);
        assert_eq!(out, [Out::Motion(10, 700), Out::Motion(0, 700)]);
        out.clear();
        e.on_raw_motion(-1, 0, &mut out);
        assert_eq!(
            out,
            [Out::Left {
                reason: LeaveReason::Edge,
                warp: (1917, 540)
            }]
        );
        assert!(!e.is_remote());
    }

    #[test]
    fn leave_releases_held_keys_and_buttons() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(e.on_button(BUTTON_RIGHT, true, &mut out));
        out.clear();
        e.on_raw_motion(-5, 0, &mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Send(Msg::Key {
                    code: 29,
                    down: false
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_RIGHT,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::Edge,
                    warp: (1917, 540)
                },
            ]
        );
    }

    #[test]
    fn scroll_lock_leaves_and_is_never_sent() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        assert!(e.on_key(keymap::VK_SCROLL, 0x46, false, true, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::ScrollLock,
                    warp: (1917, 540)
                },
            ]
        );
        out.clear();
        assert!(!e.on_key(keymap::VK_SCROLL, 0x46, false, false, &mut out));
        assert!(!e.on_key(VK_A, 0x1E, false, false, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn release_leaves_only_when_remote() {
        let mut e = Engine::new(Side::Right, CLIENT);
        let mut out = Vec::new();
        e.release(&mut out);
        assert!(out.is_empty());
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        out.clear();
        e.release(&mut out);
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
                Out::Left {
                    reason: LeaveReason::Stopped,
                    warp: (1917, 540)
                },
            ]
        );
        assert!(!e.is_remote());
    }

    #[test]
    fn auto_repeat_and_keys_pressed_before_entering() {
        let mut e = Engine::new(Side::Right, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_key(VK_LCONTROL, 0x1D, false, true, &mut out));
        assert!(e.on_local_move(1919, 0, Some(MON), &mut out));
        out.clear();
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, true, &mut out));
        assert!(e.on_key(VK_A, 0x1E, false, false, &mut out));
        // Control went down locally, so its release goes to the local system.
        assert!(!e.on_key(VK_LCONTROL, 0x1D, false, false, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Key {
                    code: 30,
                    down: true
                }),
                Out::Send(Msg::Key {
                    code: 30,
                    down: false
                }),
            ]
        );
    }

    #[test]
    fn unmapped_and_fake_shift_keys_are_swallowed_silently() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(0xFF, 0x7E, true, true, &mut out));
        assert!(e.on_key(0xFF, 0x7E, true, false, &mut out));
        assert!(e.on_key(0xA0, 0x2A, true, true, &mut out));
        assert!(e.on_key(0xA0, 0x2A, true, false, &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn the_right_shift_key_reaches_the_client() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_key(0xA1, 0x36, true, true, &mut out));
        assert!(e.on_key(0xA1, 0x36, true, false, &mut out));
        assert_eq!(
            out,
            vec![
                Out::Send(Msg::Key {
                    code: 54,
                    down: true
                }),
                Out::Send(Msg::Key {
                    code: 54,
                    down: false
                }),
            ]
        );
    }

    #[test]
    fn a_held_local_button_blocks_entering() {
        let mut e = Engine::new(Side::Right, CLIENT);
        let mut out = Vec::new();
        assert!(!e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(!e.on_local_move(1919, 10, Some(MON), &mut out));
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(e.on_local_move(1919, 10, Some(MON), &mut out));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn local_button_released_while_remote_goes_to_the_local_system() {
        let mut e = Engine::new(Side::Right, CLIENT);
        let mut out = Vec::new();
        e.local_buttons = bit(BUTTON_LEFT);
        e.mode = Mode::Remote {
            v: (0, 0),
            pin: (1919, 0),
        };
        assert!(!e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(out.is_empty());
        assert_eq!(e.local_buttons, 0);
    }

    #[test]
    fn buttons_and_wheel_are_forwarded_while_remote() {
        let (mut e, mut out) = entered();
        out.clear();
        assert!(e.on_button(BUTTON_LEFT, true, &mut out));
        assert!(e.on_button(BUTTON_LEFT, false, &mut out));
        assert!(e.on_wheel(0, -WHEEL_DELTA, &mut out));
        assert!(e.on_wheel(0, 0, &mut out));
        assert_eq!(
            out,
            [
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: true
                }),
                Out::Send(Msg::Button {
                    button: BUTTON_LEFT,
                    down: false
                }),
                Out::Send(Msg::Wheel {
                    dx: 0,
                    dy: -WHEEL_DELTA
                }),
            ]
        );
    }
}
