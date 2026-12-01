//! The controllers as XamInputGetState reports them.
//!
//! Sources, merged per port:
//! - SDL3 gamepads, polled by the `input` host thread (works headless: only
//!   SDL's gamepad subsystem, no window). Pads take ports 0-3 in the order
//!   they connect; hot-plug is checked twice a second.
//! - The window's keyboard pad (`set`, from `gpu/window.rs`), on port 0.
//! - `--autopress`: START and A in turn on port 0, to get test runs past the
//!   title screen.
//! - `--replay FILE` replaces port 0 with a recording (`--record FILE`).
//!
//! Port 0 is always connected (an idle virtual pad without a controller),
//! so the game never waits for one. The packet number moves whenever a
//! port's state changes.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Pad {
    pub packet: u32,
    pub buttons: u16,
    pub left_trigger: u8,
    pub right_trigger: u8,
    /// lx, ly, rx, ry (XInput: up is positive).
    pub thumbs: [i16; 4],
}

impl Pad {
    const IDLE: Pad = Pad { packet: 0, buttons: 0, left_trigger: 0, right_trigger: 0, thumbs: [0; 4] };

    /// `self` with `other` on top: buttons or'd, the larger trigger, a stick
    /// that's moved.
    fn merge(mut self, o: &Pad) -> Pad {
        self.buttons |= o.buttons;
        self.left_trigger = self.left_trigger.max(o.left_trigger);
        self.right_trigger = self.right_trigger.max(o.right_trigger);
        for i in 0..4 {
            if o.thumbs[i] != 0 {
                self.thumbs[i] = o.thumbs[i];
            }
        }
        self
    }
}

pub const PORTS: usize = 4;

/// XInput's recommended dead zones (XINPUT_GAMEPAD_*_DEADZONE,
/// XINPUT_GAMEPAD_TRIGGER_THRESHOLD): a stick inside its circle reads 0, a
/// trigger under the threshold reads 0; outside, the raw value (games apply
/// the same zones, so nothing changes for them; it hides drift).
pub const LEFT_THUMB_DEADZONE: i32 = 7849;
pub const RIGHT_THUMB_DEADZONE: i32 = 8689;
pub const TRIGGER_THRESHOLD: u8 = 30;

static KEYBOARD: Mutex<Pad> = Mutex::new(Pad::IDLE);
static GAMEPADS: Mutex<[Option<Pad>; PORTS]> = Mutex::new([None; PORTS]);
/// Per port: the last state reported (packet included).
static LAST: Mutex<[Pad; PORTS]> = Mutex::new([Pad::IDLE; PORTS]);
/// Per port: the motors the game asked for (left/low, right/high).
static VIBRATION: Mutex<[(u16, u16); PORTS]> = Mutex::new([(0, 0); PORTS]);

static AUTOPRESS: AtomicBool = AtomicBool::new(false);
/// Presented frames after which --autopress stops (ITC_AUTOPRESS_UNTIL).
static AUTOPRESS_UNTIL: AtomicU64 = AtomicU64::new(u64::MAX);

/// The window's keyboard pad (port 0).
pub fn set(p: Pad) {
    *KEYBOARD.lock().unwrap() = Pad { packet: 0, ..p };
}

/// Port 0's state now.
pub fn state() -> Pad {
    port_state(0).unwrap_or_default()
}

pub fn connected(port: u32) -> bool {
    port == 0 || (port < PORTS as u32 && GAMEPADS.lock().unwrap()[port as usize].is_some())
}

/// A port's state with its packet number; None when nothing is connected.
pub fn port_state(port: u32) -> Option<Pad> {
    if !connected(port) {
        return None;
    }
    let p = port as usize;
    let mut pad = GAMEPADS.lock().unwrap()[p].unwrap_or_default();
    if p == 0 {
        pad = pad.merge(&KEYBOARD.lock().unwrap());
        pad = pad.merge(&autopress_pad(crate::gpu::frames()));
        let mut guard = RECORDING.lock().unwrap();
        let rec = &mut *guard;
        if let Some(r) = rec.replay.as_ref() {
            pad = r.at(crate::gpu::frames());
        } else if let Some(out) = rec.record.as_mut() {
            if rec.last != Some(pad) {
                let f = crate::gpu::frames();
                let _ = writeln!(
                    out,
                    "{f} {:04X} {} {} {} {} {} {}",
                    pad.buttons, pad.left_trigger, pad.right_trigger, pad.thumbs[0], pad.thumbs[1], pad.thumbs[2], pad.thumbs[3]
                );
                let _ = out.flush();
                rec.last = Some(pad);
            }
        }
    }
    let mut last = LAST.lock().unwrap();
    let prev = last[p];
    pad.packet = prev.packet;
    if pad != prev {
        pad.packet = prev.packet.wrapping_add(1);
        last[p] = pad;
    }
    Some(pad)
}

pub fn set_vibration(port: u32, left: u16, right: u16) {
    if (port as usize) < PORTS {
        VIBRATION.lock().unwrap()[port as usize] = (left, right);
    }
}

// ---- --autopress ----

pub fn set_autopress(on: bool) {
    AUTOPRESS.store(on, Ordering::Relaxed);
    if let Some(n) = std::env::var("ITC_AUTOPRESS_UNTIL").ok().and_then(|v| v.parse().ok()) {
        AUTOPRESS_UNTIL.store(n, Ordering::Relaxed);
    }
    if let Some(n) = std::env::var("ITC_AUTOPRESS_PERIOD").ok().and_then(|v| v.parse().ok()) {
        PERIOD.store(n, Ordering::Relaxed);
    }
    if on {
        tracing::info!(
            "[input] --autopress: {} for 8 frames every {} frames from frame {AUTOPRESS_FROM}{}",
            if autopress_sequence().is_empty() { "START then A in turn".to_string() } else { format!("{} buttons from ITC_AUTOPRESS_SEQ", autopress_sequence().len()) },
            PERIOD.load(Ordering::Relaxed),
            match AUTOPRESS_UNTIL.load(Ordering::Relaxed) {
                u64::MAX => String::new(),
                n => format!(" to frame {n}"),
            }
        );
    }
}

const AUTOPRESS_FROM: u64 = 150;
const AUTOPRESS_PERIOD: u64 = 90;
static PERIOD: AtomicU64 = AtomicU64::new(AUTOPRESS_PERIOD);
const AUTOPRESS_HOLD: u64 = 8;

/// What --autopress holds at presented frame `frame`: START, then A, ... for
/// AUTOPRESS_HOLD frames every AUTOPRESS_PERIOD frames (3 s at 30 fps).
pub fn autopress_pad(frame: u64) -> Pad {
    if !AUTOPRESS.load(Ordering::Relaxed) || frame < AUTOPRESS_FROM || frame >= AUTOPRESS_UNTIL.load(Ordering::Relaxed) {
        return Pad::IDLE;
    }
    let period = PERIOD.load(Ordering::Relaxed).max(AUTOPRESS_HOLD + 1);
    let n = (frame - AUTOPRESS_FROM) / period;
    if (frame - AUTOPRESS_FROM) % period >= AUTOPRESS_HOLD {
        return Pad::IDLE;
    }
    let seq = autopress_sequence();
    let b = if seq.is_empty() {
        if n % 2 == 0 { buttons::START } else { buttons::A }
    } else {
        seq[(n as usize).min(seq.len() - 1)]
    };
    Pad { buttons: b, ..Pad::IDLE }
}

/// ITC_AUTOPRESS_SEQ=START,A,DOWN,...: the buttons --autopress presses in
/// turn (the last one repeats); START and A alternate without it.
fn autopress_sequence() -> &'static [u16] {
    static SEQ: std::sync::OnceLock<Vec<u16>> = std::sync::OnceLock::new();
    SEQ.get_or_init(|| std::env::var("ITC_AUTOPRESS_SEQ").map(|s| parse_buttons(&s)).unwrap_or_default())
}

pub fn parse_buttons(s: &str) -> Vec<u16> {
    s.split(',')
        .filter_map(|b| {
            Some(match b.trim().to_ascii_uppercase().as_str() {
                "START" | "S" => buttons::START,
                "BACK" => buttons::BACK,
                "A" => buttons::A,
                "B" => buttons::B,
                "X" => buttons::X,
                "Y" => buttons::Y,
                "UP" | "U" => buttons::DPAD_UP,
                "DOWN" | "D" => buttons::DPAD_DOWN,
                "LEFT" | "L" => buttons::DPAD_LEFT,
                "RIGHT" | "R" => buttons::DPAD_RIGHT,
                "LB" => buttons::LEFT_SHOULDER,
                "RB" => buttons::RIGHT_SHOULDER,
                "-" | "NONE" => 0,
                _ => return None,
            })
        })
        .collect()
}

// ---- --record / --replay (port 0; the clock is presented frames) ----

struct Replay {
    /// (frame, state) sorted by frame.
    states: Vec<(u64, Pad)>,
}

impl Replay {
    fn at(&self, frame: u64) -> Pad {
        let i = self.states.partition_point(|(f, _)| *f <= frame);
        if i == 0 { Pad::IDLE } else { self.states[i - 1].1 }
    }

    fn parse(text: &str) -> Replay {
        let mut states = Vec::new();
        for line in text.lines() {
            let v: Vec<&str> = line.split_whitespace().collect();
            if v.len() != 8 {
                continue;
            }
            let num = |i: usize| v[i].parse::<i64>().ok();
            let (Some(f), Ok(b)) = (v[0].parse::<u64>().ok(), u16::from_str_radix(v[1], 16)) else { continue };
            let (Some(lt), Some(rt), Some(lx), Some(ly), Some(rx), Some(ry)) = (num(2), num(3), num(4), num(5), num(6), num(7)) else { continue };
            states.push((
                f,
                Pad { packet: 0, buttons: b, left_trigger: lt as u8, right_trigger: rt as u8, thumbs: [lx as i16, ly as i16, rx as i16, ry as i16] },
            ));
        }
        states.sort_by_key(|s| s.0);
        Replay { states }
    }
}

struct Recording {
    record: Option<std::fs::File>,
    last: Option<Pad>,
    replay: Option<Replay>,
}

static RECORDING: Mutex<Recording> = Mutex::new(Recording { record: None, last: None, replay: None });

pub fn set_record_file(path: &Path) {
    match std::fs::File::create(path) {
        Ok(f) => {
            tracing::info!("[input] recording port 0 to {} (frame buttons lt rt lx ly rx ry)", path.display());
            RECORDING.lock().unwrap().record = Some(f);
        }
        Err(e) => tracing::warn!("[input] can't record to {}: {e}", path.display()),
    }
}

pub fn set_replay_file(path: &Path) {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let r = Replay::parse(&text);
            tracing::info!("[input] replaying {} states on port 0 from {}", r.states.len(), path.display());
            RECORDING.lock().unwrap().replay = Some(r);
        }
        Err(e) => tracing::warn!("[input] can't read the replay {}: {e}", path.display()),
    }
}

// ---- SDL3 gamepads ----

/// SDL's axes to XInput's: y flipped (SDL's down is positive), a stick
/// inside its dead zone at 0.
pub fn stick(x: i16, y: i16, deadzone: i32) -> (i16, i16) {
    let y = (-(y as i32)).clamp(-32768, 32767);
    let x = x as i32;
    if x * x + y * y < deadzone * deadzone { (0, 0) } else { (x as i16, y as i16) }
}

/// SDL's trigger (0..32767) to XInput's (0..255), under the threshold at 0.
pub fn trigger(v: i16) -> u8 {
    let t = ((v.max(0) as i32 * 255 + 16383) / 32767) as u8;
    if t < TRIGGER_THRESHOLD { 0 } else { t }
}

/// Initialises SDL's gamepad subsystem (on the calling thread: the main
/// thread, before the window) and starts the polling thread. Without SDL
/// gamepads, port 0 stays the virtual pad.
pub fn init() {
    use sdl3::sys::{gamepad, hints, init as sdl_init, joystick};
    unsafe {
        hints::SDL_SetHint(hints::SDL_HINT_JOYSTICK_ALLOW_BACKGROUND_EVENTS, c"1".as_ptr());
        if !sdl_init::SDL_InitSubSystem(sdl_init::SDL_INIT_GAMEPAD) {
            let err = std::ffi::CStr::from_ptr(sdl3::sys::error::SDL_GetError()).to_string_lossy().into_owned();
            tracing::warn!("[input] no SDL gamepads ({err}): port 0 is the keyboard / virtual pad");
            return;
        }
        // The input thread updates the pads itself; no events for them
        // pile up in a queue nobody reads (headless).
        gamepad::SDL_SetGamepadEventsEnabled(false);
        joystick::SDL_SetJoystickEventsEnabled(false);
    }
    std::thread::Builder::new().name("input".into()).spawn(poll_thread).expect("can't start the input thread");
}

struct Opened {
    id: sdl3::sys::joystick::SDL_JoystickID,
    pad: *mut sdl3::sys::gamepad::SDL_Gamepad,
    port: usize,
    rumble: (u16, u16),
    rumble_at: std::time::Instant,
}

fn poll_thread() {
    use sdl3::sys::gamepad::*;
    let mut opened: Vec<Opened> = Vec::new();
    let mut last_scan = std::time::Instant::now() - Duration::from_secs(1);
    loop {
        unsafe { SDL_UpdateGamepads() };
        if last_scan.elapsed() >= Duration::from_millis(500) {
            last_scan = std::time::Instant::now();
            // Unplugged pads.
            opened.retain(|o| {
                let alive = unsafe { SDL_GamepadConnected(o.pad) };
                if !alive {
                    tracing::info!("[input] gamepad on port {} disconnected", o.port);
                    GAMEPADS.lock().unwrap()[o.port] = None;
                    unsafe { SDL_CloseGamepad(o.pad) };
                }
                alive
            });
            // New ones.
            let mut count = 0;
            let ids = unsafe { SDL_GetGamepads(&mut count) };
            if !ids.is_null() {
                for i in 0..count.max(0) as usize {
                    let id = unsafe { *ids.add(i) };
                    if opened.iter().any(|o| o.id == id) {
                        continue;
                    }
                    let Some(port) = (0..PORTS).find(|p| !opened.iter().any(|o| o.port == *p)) else { break };
                    let pad = unsafe { SDL_OpenGamepad(id) };
                    if pad.is_null() {
                        continue;
                    }
                    let name = unsafe { SDL_GetGamepadName(pad) };
                    let name = if name.is_null() { "?".into() } else { unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy().into_owned() };
                    tracing::info!("[input] gamepad \"{name}\" connected on port {port}");
                    opened.push(Opened { id, pad, port, rumble: (0, 0), rumble_at: std::time::Instant::now() });
                }
                unsafe { sdl3::sys::stdinc::SDL_free(ids as *mut _) };
            }
        }
        for o in opened.iter_mut() {
            let pad = read_gamepad(o.pad);
            GAMEPADS.lock().unwrap()[o.port] = Some(pad);
            // Rumble: on a change, and refreshed while it lasts.
            let want = VIBRATION.lock().unwrap()[o.port];
            if want != o.rumble || (want != (0, 0) && o.rumble_at.elapsed() >= Duration::from_millis(500)) {
                unsafe { SDL_RumbleGamepad(o.pad, want.0, want.1, if want == (0, 0) { 0 } else { 1000 }) };
                o.rumble = want;
                o.rumble_at = std::time::Instant::now();
            }
        }
        std::thread::sleep(Duration::from_millis(4));
    }
}

fn read_gamepad(g: *mut sdl3::sys::gamepad::SDL_Gamepad) -> Pad {
    use sdl3::sys::gamepad::*;
    const MAP: [(SDL_GamepadButton, u16); 14] = [
        (SDL_GAMEPAD_BUTTON_DPAD_UP, buttons::DPAD_UP),
        (SDL_GAMEPAD_BUTTON_DPAD_DOWN, buttons::DPAD_DOWN),
        (SDL_GAMEPAD_BUTTON_DPAD_LEFT, buttons::DPAD_LEFT),
        (SDL_GAMEPAD_BUTTON_DPAD_RIGHT, buttons::DPAD_RIGHT),
        (SDL_GAMEPAD_BUTTON_START, buttons::START),
        (SDL_GAMEPAD_BUTTON_BACK, buttons::BACK),
        (SDL_GAMEPAD_BUTTON_LEFT_STICK, buttons::LEFT_THUMB),
        (SDL_GAMEPAD_BUTTON_RIGHT_STICK, buttons::RIGHT_THUMB),
        (SDL_GAMEPAD_BUTTON_LEFT_SHOULDER, buttons::LEFT_SHOULDER),
        (SDL_GAMEPAD_BUTTON_RIGHT_SHOULDER, buttons::RIGHT_SHOULDER),
        (SDL_GAMEPAD_BUTTON_SOUTH, buttons::A),
        (SDL_GAMEPAD_BUTTON_EAST, buttons::B),
        (SDL_GAMEPAD_BUTTON_WEST, buttons::X),
        (SDL_GAMEPAD_BUTTON_NORTH, buttons::Y),
    ];
    let mut p = Pad::IDLE;
    unsafe {
        for (b, bit) in MAP {
            if SDL_GetGamepadButton(g, b) {
                p.buttons |= bit;
            }
        }
        let axis = |a| SDL_GetGamepadAxis(g, a);
        let (lx, ly) = stick(axis(SDL_GAMEPAD_AXIS_LEFTX), axis(SDL_GAMEPAD_AXIS_LEFTY), LEFT_THUMB_DEADZONE);
        let (rx, ry) = stick(axis(SDL_GAMEPAD_AXIS_RIGHTX), axis(SDL_GAMEPAD_AXIS_RIGHTY), RIGHT_THUMB_DEADZONE);
        p.thumbs = [lx, ly, rx, ry];
        p.left_trigger = trigger(axis(SDL_GAMEPAD_AXIS_LEFT_TRIGGER));
        p.right_trigger = trigger(axis(SDL_GAMEPAD_AXIS_RIGHT_TRIGGER));
    }
    p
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sticks_and_triggers() {
        assert_eq!(stick(0, 0, LEFT_THUMB_DEADZONE), (0, 0));
        assert_eq!(stick(5000, -5000, LEFT_THUMB_DEADZONE), (0, 0), "inside the circle");
        assert_eq!(stick(20000, -20000, LEFT_THUMB_DEADZONE), (20000, 20000), "SDL's up is negative");
        assert_eq!(stick(-32768, -32768, LEFT_THUMB_DEADZONE), (-32768, 32767));
        assert_eq!(trigger(0), 0);
        assert_eq!(trigger(2000), 0, "under the threshold");
        assert_eq!(trigger(32767), 255);
        assert_eq!(trigger(16384), 128);
    }

    #[test]
    fn replay_and_autopress() {
        let r = Replay::parse("10 1000 0 0 0 0 0 0\n20 0000 0 255 0 32767 0 0\njunk\n");
        assert_eq!(r.at(5), Pad::IDLE);
        assert_eq!(r.at(10).buttons, buttons::A);
        assert_eq!(r.at(25).right_trigger, 255);
        assert_eq!(r.at(25).thumbs[1], 32767);
        AUTOPRESS.store(true, Ordering::Relaxed);
        assert_eq!(autopress_pad(AUTOPRESS_FROM).buttons, buttons::START);
        assert_eq!(autopress_pad(AUTOPRESS_FROM + AUTOPRESS_HOLD).buttons, 0);
        assert_eq!(autopress_pad(AUTOPRESS_FROM + AUTOPRESS_PERIOD + 1).buttons, buttons::A);
        AUTOPRESS.store(false, Ordering::Relaxed);
        assert_eq!(autopress_pad(AUTOPRESS_FROM).buttons, 0);
    }

    #[test]
    fn packet_moves_on_change() {
        let a = port_state(0).unwrap();
        let b = port_state(0).unwrap();
        assert_eq!(a.packet, b.packet, "no change, same packet");
        set(Pad { buttons: buttons::B, ..Pad::IDLE });
        let c = port_state(0).unwrap();
        assert_ne!(c.packet, b.packet);
        assert_eq!(c.buttons & buttons::B, buttons::B);
        set(Pad::IDLE);
        assert!(!connected(3));
    }
}
