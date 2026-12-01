//! The controller on port 0 as XamInputGetState reports it. Idle unless the
//! window feeds it (keyboard or an SDL gamepad).

use std::sync::Mutex;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Pad {
    pub packet: u32,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    /// lx, ly, rx, ry.
    pub thumbs: [i16; 4],
}

static PAD: Mutex<Pad> = Mutex::new(Pad { packet: 0, buttons: 0, left_trigger: 0, right_trigger: 0, thumbs: [0; 4] });

pub fn state() -> Pad {
    *PAD.lock().unwrap()
}

/// A new state from the window; the packet number moves when it changes.
pub fn set(mut p: Pad) {
    let mut cur = PAD.lock().unwrap();
    p.packet = cur.packet;
    if p != *cur {
        p.packet = cur.packet.wrapping_add(1);
        *cur = p;
    }
}

pub mod buttons {
    pub const DPAD_UP: u16 = 0x0001;
    pub const DPAD_DOWN: u16 = 0x0002;
    pub const DPAD_LEFT: u16 = 0x0004;
    pub const DPAD_RIGHT: u16 = 0x0008;
    pub const START: u16 = 0x0010;
    pub const BACK: u16 = 0x0020;
    pub const LEFT_THUMB: u16 = 0x0040;
    pub const RIGHT_THUMB: u16 = 0x0080;
    pub const LEFT_SHOULDER: u16 = 0x0100;
    pub const RIGHT_SHOULDER: u16 = 0x0200;
    pub const A: u16 = 0x1000;
    pub const B: u16 = 0x2000;
    pub const X: u16 = 0x4000;
    pub const Y: u16 = 0x8000;
}
