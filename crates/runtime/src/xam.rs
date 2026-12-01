//! XAM, minimally: one signed-in local profile, content packages as folders
//! under user/content, notification listeners that never have anything,
//! an idle controller on port 0, system UI that closes at once, and the
//! console's settings (English, 720p).

use crate::imports::ImportList;
use crate::kernel::dispatch::{self, DObj, DState};
use crate::kernel::objects::{self, KObject};
use crate::memory::{self, ld32, st8, st16, st32, st64};
use abi::guest_import;
use std::any::Any;
use std::sync::{Arc, Mutex};

pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_NO_MORE_FILES: u32 = 18;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const ERROR_ALREADY_EXISTS: u32 = 183;
pub const ERROR_IO_PENDING: u32 = 997;
pub const ERROR_FUNCTION_FAILED: u32 = 1627;
pub const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;
pub const ERROR_NO_SUCH_USER: u32 = 1525;
pub const ERROR_NOT_FOUND: u32 = 1168;

const PLAYER_NAME: &str = "Player";
const XUID: u64 = 0xE000_0000_1234_5678; // an offline XUID
const HDD_DEVICE: u32 = 1;

/// XOVERLAPPED: Error +0, Length +4, hEvent +0xC, ExtendedError +0x18. The
/// result goes last, so a thread polling it reads the rest as written.
pub fn complete_overlapped(ov: u32, result: u32, length: u32) -> u32 {
    if ov == 0 {
        return result;
    }
    unsafe {
        st32(ov + 4, length);
        st32(ov + 0x18, if result == 0 { 0 } else { 0x8007_0000 | (result & 0xFFFF) });
        std::sync::atomic::fence(std::sync::atomic::Ordering::Release);
        st32(ov, result);
    }
    let ev = unsafe { ld32(ov + 0xC) };
    if ev != 0 {
        if let Some(o) = objects::get(ev) {
            if let Some(d) = o.dobj() {
                let mut g = dispatch::lock();
                d.update(&mut g, |s| {
                    if let DState::Event { signaled, .. } = s {
                        *signaled = true
                    }
                });
            }
        }
    }
    ERROR_IO_PENDING
}

// ---- users ----

guest_import! {
    /// 1: signed in locally (user 0 only).
    pub fn XamUserGetSigninState(user: u32) -> u32 { if user == 0 { 1 } else { 0 } }
}

guest_import! {
    /// XamUserGetXUID(user, [type,] xuid*): the early XDK's may have no type.
    pub fn XamUserGetXUID(user: u32, a: u32, b: u32) -> u32 {
        let ptr = if a < 0x10000 && b != 0 { b } else { a };
        if user != 0 {
            return ERROR_NO_SUCH_USER;
        }
        if ptr != 0 {
            unsafe { st64(ptr, XUID) };
        }
        ERROR_SUCCESS
    }
}

guest_import! {
    pub fn XamUserGetName(user: u32, buf: u32, size: u32) -> u32 {
        if user != 0 {
            return ERROR_NO_SUCH_USER;
        }
        if size == 0 {
            return ERROR_INSUFFICIENT_BUFFER;
        }
        let n = PLAYER_NAME.len().min(size as usize - 1);
        memory::write_bytes(buf, &PLAYER_NAME.as_bytes()[..n]);
        unsafe { st8(buf + n as u32, 0) };
        ERROR_SUCCESS
    }
}

guest_import! {
    pub fn XamUserCheckPrivilege(user: u32, privilege: u32, result: u32) -> u32 {
        if result != 0 {
            unsafe { st32(result, 1) };
        }
        if user == 0 { ERROR_SUCCESS } else { ERROR_NO_SUCH_USER }
    }
}

guest_import! {
    pub fn XamUserAreUsersFriends(user: u32, xuids: u32, count: u32, result: u32, ov: u32) -> u32 {
        if result != 0 {
            unsafe { st32(result, 0) };
        }
        complete_overlapped(ov, ERROR_SUCCESS, 0)
    }
}

guest_import! {
    /// No stored settings: each requested one comes back with source 0
    /// (default), and the game uses its defaults.
    pub fn XamUserReadProfileSettings(ctx; title: u32, user: u32, xuid_count: u32, xuids: u32, count: u32, ids: u32, size_ptr: u32, buffer: u32, ov: u32) -> u32 {
        let need = 8 + count * 0x28;
        let have = if size_ptr != 0 { unsafe { ld32(size_ptr) } } else { 0 };
        if buffer == 0 || have < need {
            if size_ptr != 0 {
                unsafe { st32(size_ptr, need) };
            }
            return ERROR_INSUFFICIENT_BUFFER;
        }
        memory::zero(buffer, need as usize);
        unsafe {
            st32(buffer, count);
            st32(buffer + 4, buffer + 8);
            for i in 0..count {
                let e = buffer + 8 + i * 0x28;
                st32(e, 0); // source: default
                st32(e + 4, user);
                st32(e + 0x10, ld32(ids + i * 4));
            }
        }
        tracing::info!("[xam] XamUserReadProfileSettings(title {title:08X}, {count} settings): defaults");
        complete_overlapped(ov, ERROR_SUCCESS, need)
    }
}

// ---- enumerators ----

pub struct Enumerator {
    item_size: u32,
    items: Mutex<(Vec<u8>, usize)>,
}

impl KObject for Enumerator {
    fn type_name(&self) -> &'static str {
        "enumerator"
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

fn new_enumerator(item_size: u32, items: Vec<u8>) -> u32 {
    objects::create_handle(Arc::new(Enumerator { item_size, items: Mutex::new((items, 0)) }))
}

guest_import! {
    pub fn XamEnumerate(handle: u32, flags: u32, buffer: u32, size: u32, returned: u32, ov: u32) -> u32 {
        let Some(e) = objects::get_as::<Enumerator>(handle) else { return ERROR_INVALID_PARAMETER };
        let mut st = e.items.lock().unwrap();
        let total = if e.item_size != 0 { st.0.len() / e.item_size as usize } else { 0 };
        let n = if e.item_size != 0 { (total - st.1).min((size / e.item_size) as usize) } else { 0 };
        if n != 0 {
            let at = st.1 * e.item_size as usize;
            memory::write_bytes(buffer, &st.0[at..at + n * e.item_size as usize]);
            st.1 += n;
        }
        if returned != 0 {
            unsafe { st32(returned, n as u32) };
        }
        let r = if n != 0 { ERROR_SUCCESS } else { ERROR_NO_MORE_FILES };
        if e.item_size == XCONTENT_DATA_SIZE {
            tracing::info!("[xam] XamEnumerate(content): {n} returned");
        }
        if ov != 0 { complete_overlapped(ov, r, n as u32) } else { r }
    }
}

guest_import! {
    pub fn XamUserCreateStatsEnumerator(title: u32, user: u32, xuid: u32, a: u32, b: u32, c: u32, size_ptr: u32, handle_ptr: u32) -> u32 {
        if size_ptr != 0 {
            unsafe { st32(size_ptr, 0) };
        }
        if handle_ptr != 0 {
            unsafe { st32(handle_ptr, new_enumerator(0, Vec::new())) };
        }
        ERROR_SUCCESS
    }
}

// ---- content (XCONTENT_DATA: DeviceID, ContentType, DisplayName[128] wchar, FileName[42]) ----

const XCONTENT_DATA_SIZE: u32 = 0x134;
static MOUNTED: Mutex<Vec<String>> = Mutex::new(Vec::new());

fn content_dir() -> std::path::PathBuf {
    crate::vfs::user_dir().join("content")
}

/// `<package folder>.name`: the package's display name.
fn name_file(dir: &std::path::Path) -> std::path::PathBuf {
    let mut s = dir.as_os_str().to_owned();
    s.push(".name");
    s.into()
}

fn content_file_name(data: u32) -> String {
    memory::read_cstr(data + 0x108, 42)
}

guest_import! {
    pub fn XamContentCreate(user: u32, root: u32, data: u32, flags: u32, disp_ptr: u32, license_ptr: u32, ov: u32) -> u32 {
        let root_name = memory::read_cstr(root, 64);
        let name = content_file_name(data);
        let ty = unsafe { ld32(data + 4) };
        let dir = content_dir().join(format!("{ty:08X}")).join(&name);
        let exists = dir.is_dir();
        // 1 CREATE_NEW, 2 CREATE_ALWAYS, 3 OPEN_EXISTING, 4 OPEN_ALWAYS, 5 TRUNCATE_EXISTING.
        let mode = flags & 0xF;
        let r = match mode {
            1 if exists => ERROR_ALREADY_EXISTS,
            3 | 5 if !exists => ERROR_PATH_NOT_FOUND,
            _ => {
                if mode == 2 || mode == 5 {
                    let _ = std::fs::remove_dir_all(&dir);
                }
                if std::fs::create_dir_all(&dir).is_ok() { ERROR_SUCCESS } else { ERROR_ACCESS_DENIED }
            }
        };
        if disp_ptr != 0 {
            unsafe { st32(disp_ptr, if exists && mode != 2 { 2 } else { 1 }) }; // 1 created, 2 opened
        }
        if license_ptr != 0 {
            unsafe { st32(license_ptr, 0) };
        }
        if r == ERROR_SUCCESS {
            // The display name lives beside the folder (`<name>.name`, UTF-8)
            // for the enumerator to hand back.
            let display = memory::read_utf16(data + 8, 128).trim_end_matches('\0').to_string();
            if !display.is_empty() && (!exists || mode == 2) {
                let _ = std::fs::write(name_file(&dir), &display);
            }
            crate::vfs::mount(&format!("{root_name}:"), &dir, false);
            MOUNTED.lock().unwrap().push(root_name.to_lowercase());
        }
        tracing::info!("[xam] XamContentCreate({root_name}:, \"{name}\" type {ty:#x}, flags {flags:#x}) = {r}");
        complete_overlapped(ov, r, 0)
    }
}

guest_import! {
    pub fn XamContentClose(root: u32, ov: u32) -> u32 {
        let root_name = memory::read_cstr(root, 64);
        tracing::info!("[xam] XamContentClose({root_name}:)");
        crate::vfs::unmount(&format!("{root_name}:"));
        MOUNTED.lock().unwrap().retain(|r| *r != root_name.to_lowercase());
        complete_overlapped(ov, ERROR_SUCCESS, 0)
    }
}

guest_import! {
    pub fn XamContentDelete(user: u32, data: u32, ov: u32) -> u32 {
        let ty = unsafe { ld32(data + 4) };
        let dir = content_dir().join(format!("{ty:08X}")).join(content_file_name(data));
        let _ = std::fs::remove_file(name_file(&dir));
        let r = if std::fs::remove_dir_all(dir).is_ok() { ERROR_SUCCESS } else { ERROR_FILE_NOT_FOUND };
        complete_overlapped(ov, r, 0)
    }
}

guest_import! {
    pub fn XamContentCreateEnumerator(user: u32, device: u32, ty: u32, flags: u32, count: u32, size_ptr: u32, handle_ptr: u32) -> u32 {
        if size_ptr != 0 {
            unsafe { st32(size_ptr, count.max(1) * XCONTENT_DATA_SIZE) };
        }
        let mut items = Vec::new();
        if let Ok(rd) = std::fs::read_dir(content_dir().join(format!("{ty:08X}"))) {
            for e in rd.flatten().filter(|e| e.path().is_dir()) {
                let name = e.file_name().to_string_lossy().into_owned();
                let display = std::fs::read_to_string(name_file(&e.path())).unwrap_or_else(|_| name.clone());
                let mut d = vec![0u8; XCONTENT_DATA_SIZE as usize];
                d[0..4].copy_from_slice(&HDD_DEVICE.to_be_bytes());
                d[4..8].copy_from_slice(&ty.to_be_bytes());
                for (i, c) in display.encode_utf16().take(127).enumerate() {
                    d[8 + i * 2..10 + i * 2].copy_from_slice(&c.to_be_bytes());
                }
                for (i, b) in name.bytes().take(41).enumerate() {
                    d[0x108 + i] = b;
                }
                items.extend(d);
            }
        }
        tracing::info!("[xam] XamContentCreateEnumerator(user {user}, device {device}, type {ty:#x}, flags {flags:#x}, {count} at a time): {} packages", items.len() / XCONTENT_DATA_SIZE as usize);
        if handle_ptr != 0 {
            unsafe { st32(handle_ptr, new_enumerator(XCONTENT_DATA_SIZE, items)) };
        }
        ERROR_SUCCESS
    }
}

guest_import! {
    /// XDEVICE_DATA: DeviceID, DeviceType, total bytes, free bytes, name.
    pub fn XamContentGetDeviceData(device: u32, data: u32) -> u32 {
        tracing::debug!("[xam] XamContentGetDeviceData({device})");
        if device != HDD_DEVICE {
            return ERROR_DEVICE_NOT_CONNECTED;
        }
        memory::zero(data, 0x50);
        unsafe {
            st32(data, HDD_DEVICE);
            st32(data + 4, 1); // hard disk
            st64(data + 8, 16 << 30);
            st64(data + 0x10, 8 << 30);
            for (i, c) in "Hard Drive".encode_utf16().enumerate() {
                st16(data + 0x18 + i as u32 * 2, c);
            }
        }
        ERROR_SUCCESS
    }
}

guest_import! { pub fn XamContentSetThumbnail(root: u32, data: u32, size: u32, ov: u32) -> u32 { complete_overlapped(ov, ERROR_SUCCESS, 0) } }

guest_import! {
    pub fn XamContentGetCreator(user: u32, data: u32, is_creator: u32, xuid: u32, ov: u32) -> u32 {
        tracing::info!("[xam] XamContentGetCreator(\"{}\"): this user", content_file_name(data));
        unsafe {
            if is_creator != 0 {
                st32(is_creator, 1);
            }
            if xuid != 0 {
                st64(xuid, XUID);
            }
        }
        complete_overlapped(ov, ERROR_SUCCESS, 0)
    }
}

// ---- system UI: closes at once ----

guest_import! {
    /// (user, content type, content flags, bytes requested (u64, one
    /// register), device id*, overlapped): the hard drive, chosen at once,
    /// with XN_SYS_UI around it as the system UI does. (Checked against the
    /// game's call: r7 and r8 are stack addresses, r9 is left over.)
    pub fn XamShowDeviceSelectorUI(user: u32, ty: u32, flags: u32, bytes: u64, device_ptr: u32, ov: u32) -> u32 {
        tracing::info!("[xam] XamShowDeviceSelectorUI(user {user}, type {ty}, flags {flags:#x}, {bytes} bytes, device* {device_ptr:#x}, ov {ov:#x}): the hard drive");
        broadcast(XN_SYS_UI, 1);
        if device_ptr != 0 {
            unsafe { st32(device_ptr, HDD_DEVICE) };
        }
        broadcast(XN_SYS_UI, 0);
        complete_overlapped(ov, ERROR_SUCCESS, 0)
    }
}

guest_import! {
    pub fn XamShowMessageBoxUI(user: u32, title: u32, text: u32, buttons: u32, labels: u32, focus: u32, flags: u32, result: u32, ov: u32) -> u32 {
        tracing::info!("[xam] message box \"{}\": \"{}\" (answering button 0)", memory::read_utf16(title, 64).trim_end_matches('\0'), memory::read_utf16(text, 128).trim_end_matches('\0'));
        if result != 0 {
            unsafe { st32(result, 0) };
        }
        complete_overlapped(ov, ERROR_SUCCESS, 0)
    }
}

guest_import! {
    pub fn XamShowMessageBoxUIEx(user: u32, title: u32, text: u32, buttons: u32, labels: u32, focus: u32, flags: u32, result: u32, ov: u32) -> u32 {
        if result >= 0x10000 {
            unsafe { st32(result, 0) };
        }
        complete_overlapped(if ov >= 0x10000 { ov } else { 0 }, ERROR_SUCCESS, 0)
    }
}

guest_import! {
    /// The sign-in UI opens and closes at once with user 0 signed in, as
    /// the notifications say (XN_SYS_UI around XN_SYS_SIGNINCHANGED).
    pub fn XamShowSigninUI(panes: u32, flags: u32) -> u32 {
        tracing::info!("[xam] XamShowSigninUI({panes}, {flags:#x}): user 0 is signed in");
        broadcast(XN_SYS_UI, 1);
        broadcast(XN_SYS_SIGNINCHANGED, 1);
        broadcast(XN_SYS_UI, 0);
        ERROR_SUCCESS
    }
}
guest_import! { pub fn XamShowFriendsUI(user: u32) -> u32 { ERROR_SUCCESS } }
guest_import! { pub fn XamShowPlayerReviewUI(user: u32, xuid: u64) -> u32 { ERROR_SUCCESS } }
guest_import! { pub fn XamShowGamerCardUIForXUID(user: u32, xuid: u64) -> u32 { ERROR_SUCCESS } }
guest_import! {
    pub fn XamShowDirtyDiscErrorUI(user: u32) -> u32 {
        tracing::error!("[xam] XamShowDirtyDiscErrorUI: the game failed to read its data");
        crate::kernel::misc::quit("dirty disc")
    }
}

// ---- notifications ----
// A listener is signaled while it has notifications queued. Its mask has a
// bit per area (the id's top 7 bits: 0 system, 1 live, 2 friends, ...).

pub const XN_SYS_UI: u32 = 0x0000_0009;
pub const XN_SYS_SIGNINCHANGED: u32 = 0x0000_000A;
pub const XN_SYS_STORAGEDEVICESCHANGED: u32 = 0x0000_000B;

pub struct Listener {
    d: DObj,
    pub mask: u64,
    /// (id, parameter), under the dispatcher lock's guard.
    queue: Mutex<std::collections::VecDeque<(u32, u32)>>,
}

static LISTENERS: Mutex<Vec<std::sync::Weak<Listener>>> = Mutex::new(Vec::new());

impl Listener {
    fn wants(&self, id: u32) -> bool {
        self.mask & (1u64 << (id >> 25)) != 0
    }

    fn push(&self, id: u32, param: u32) {
        let mut g = dispatch::lock();
        self.queue.lock().unwrap().push_back((id, param));
        self.d.update(&mut g, |s| {
            if let DState::Event { signaled, .. } = s {
                *signaled = true
            }
        });
    }
}

/// Queues a notification for every listener that wants it.
pub fn broadcast(id: u32, param: u32) {
    let mut n = 0;
    let mut ls = LISTENERS.lock().unwrap();
    ls.retain(|w| w.strong_count() > 0);
    for l in ls.iter().filter_map(|w| w.upgrade()) {
        if l.wants(id) {
            l.push(id, param);
            n += 1;
        }
    }
    tracing::info!("[xam] notification {id:#x} ({param}) -> {n} listeners");
}

impl KObject for Listener {
    fn dobj(&self) -> Option<&DObj> {
        Some(&self.d)
    }
    fn type_name(&self) -> &'static str {
        "notification listener"
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

guest_import! {
    /// A system listener starts with what XAM sends a title at boot: a UI
    /// that opened and closed, and the sign-in state (user 0's bit).
    pub fn XamNotifyCreateListener(mask: u64, version: u32) -> u32 {
        let l = Arc::new(Listener { d: DObj::event(true, false), mask, queue: Mutex::new(Default::default()) });
        if mask & 1 != 0 {
            l.push(XN_SYS_UI, 1);
            l.push(XN_SYS_UI, 0);
            l.push(XN_SYS_SIGNINCHANGED, 1);
        }
        LISTENERS.lock().unwrap().push(Arc::downgrade(&l));
        let h = objects::create_handle(l);
        tracing::info!("[xam] notification listener {h:08X}, mask {mask:#x}");
        h
    }
}

guest_import! {
    /// 1 with the next notification (only `match_id`'s when not 0).
    pub fn XNotifyGetNext(handle: u32, match_id: u32, id_ptr: u32, param_ptr: u32) -> u32 {
        let Some(l) = objects::get_as::<Listener>(handle) else { return 0 };
        let mut g = dispatch::lock();
        let mut q = l.queue.lock().unwrap();
        let Some(i) = q.iter().position(|(id, _)| match_id == 0 || *id == match_id) else { return 0 };
        let (id, param) = q.remove(i).unwrap();
        let empty = q.is_empty();
        drop(q);
        if empty {
            l.d.update(&mut g, |s| {
                if let DState::Event { signaled, .. } = s {
                    *signaled = false
                }
            });
        }
        drop(g);
        unsafe {
            if id_ptr != 0 {
                st32(id_ptr, id);
            }
            if param_ptr != 0 {
                st32(param_ptr, param);
            }
        }
        tracing::debug!("[xam] XNotifyGetNext({handle:08X}) = {id:#x} ({param})");
        1
    }
}

// ---- input (crate::input): port 0 always connected, SDL gamepads on 0-3 ----

guest_import! {
    /// XINPUT_CAPABILITIES: Type, SubType, Flags (be16), the gamepad's
    /// controls present (12 bytes), the motors (2 x be16).
    pub fn XamInputGetCapabilities(user: u32, flags: u32, caps: u32) -> u32 {
        if !crate::input::connected(user) {
            return ERROR_DEVICE_NOT_CONNECTED;
        }
        memory::zero(caps, 0x14);
        unsafe {
            st8(caps, 1); // XINPUT_DEVTYPE_GAMEPAD
            st8(caps + 1, 1); // XINPUT_DEVSUBTYPE_GAMEPAD
            st16(caps + 4, 0xF3FF); // every button
            st8(caps + 6, 0xFF);
            st8(caps + 7, 0xFF);
            for i in 0..4 {
                st16(caps + 8 + i * 2, 0xFFC0);
            }
            st16(caps + 0x10, 0xFFFF);
            st16(caps + 0x12, 0xFFFF);
        }
        ERROR_SUCCESS
    }
}

guest_import! {
    /// XINPUT_STATE: packet number, then the gamepad (buttons, triggers, sticks).
    pub fn XamInputGetState(user: u32, flags: u32, state: u32) -> u32 {
        let Some(pad) = crate::input::port_state(user) else { return ERROR_DEVICE_NOT_CONNECTED };
        unsafe {
            st32(state, pad.packet);
            st16(state + 4, pad.buttons);
            st8(state + 6, pad.left_trigger);
            st8(state + 7, pad.right_trigger);
            st16(state + 8, pad.thumbs[0] as u16);
            st16(state + 10, pad.thumbs[1] as u16);
            st16(state + 12, pad.thumbs[2] as u16);
            st16(state + 14, pad.thumbs[3] as u16);
        }
        ERROR_SUCCESS
    }
}

guest_import! {
    /// XINPUT_VIBRATION: left (low frequency) and right (high) motor speeds,
    /// be16 each: SDL rumble on the port's gamepad.
    pub fn XamInputSetState(user: u32, flags: u32, vibration: u32) -> u32 {
        if !crate::input::connected(user) {
            return ERROR_DEVICE_NOT_CONNECTED;
        }
        if vibration != 0 {
            let (l, r) = unsafe { (memory::ld16(vibration), memory::ld16(vibration + 2)) };
            crate::input::set_vibration(user, l, r);
        }
        ERROR_SUCCESS
    }
}

// ---- loader, execution, system ----

guest_import! {
    pub fn XamLoaderLaunchTitle(name: u32, flags: u32) -> () {
        let n = memory::read_cstr(name, 260);
        crate::kernel::misc::quit(&format!("XamLoaderLaunchTitle(\"{n}\", {flags:#x})"))
    }
}

guest_import! { pub fn XamLoaderTerminateTitle() -> () { crate::kernel::misc::quit("XamLoaderTerminateTitle") } }

guest_import! {
    /// The XEX's execution info (its header field), as the title's ID.
    pub fn XamGetExecutionId(out: u32) -> u32 {
        let info = crate::loader::xex_header_field(xex::HDR_EXECUTION_INFO);
        if out != 0 {
            unsafe { st32(out, info) };
        }
        if info != 0 { 0 } else { 0xC000_0001 }
    }
}

guest_import! { pub fn XamGetSystemVersion() -> u32 { 0x2000_0C8F } }

guest_import! {
    pub fn XGetAVPack() -> u32 { 6 } // HDMI
}
guest_import! { pub fn XGetLanguage() -> u32 { 1 } } // English

/// XVIDEO_MODE: 1280x720, progressive, widescreen, HD, 60 Hz, NTSC.
pub fn write_video_mode(mode: u32) {
    memory::zero(mode, 0x30);
    unsafe {
        st32(mode, 1280);
        st32(mode + 4, 720);
        st32(mode + 8, 0); // interlaced
        st32(mode + 0xC, 1); // widescreen
        st32(mode + 0x10, 1); // high definition
        abi::mem::stf32(mode + 0x14, 60.0);
        st32(mode + 0x18, 1); // NTSC
        st32(mode + 0x1C, 0x4A);
        st32(mode + 0x20, 0x01);
    }
}

guest_import! { pub fn XGetVideoMode(mode: u32) { write_video_mode(mode) } }

// ---- messages, voice, sessions ----

guest_import! {
    pub fn XMsgInProcessCall(app: u32, msg: u32, p1: u32, p2: u32) -> u32 {
        tracing::info!("[xam] XMsgInProcessCall(app {app:#x}, message {msg:#x}, {p1:#x}, {p2:#x}): not implemented");
        0
    }
}

guest_import! {
    pub fn XMsgStartIORequest(app: u32, msg: u32, ov: u32, buffer: u32, size: u32) -> u32 {
        tracing::info!("[xam] XMsgStartIORequest(app {app:#x}, message {msg:#x}, {size} bytes): success, nothing done");
        complete_overlapped(ov, ERROR_SUCCESS, 0);
        ERROR_SUCCESS
    }
}

guest_import! {
    pub fn XMsgStartIORequestEx(app: u32, msg: u32, ov: u32, buffer: u32, size: u32, extra: u32) -> u32 {
        tracing::info!("[xam] XMsgStartIORequestEx(app {app:#x}, message {msg:#x}, {size} bytes): success, nothing done");
        complete_overlapped(ov, ERROR_SUCCESS, 0);
        ERROR_SUCCESS
    }
}

guest_import! { pub fn XMsgCancelIORequest(ov: u32, wait: u32) -> u32 { 0 } }

guest_import! { pub fn XamVoiceCreate(user: u32, a: u32, out: u32) -> u32 { if out >= 0x10000 { unsafe { st32(out, 0) } }; ERROR_DEVICE_NOT_CONNECTED } }
guest_import! { pub fn XamVoiceHeadsetPresent(voice: u32) -> u32 { 0 } }
guest_import! { pub fn XamVoiceSubmitPacket(voice: u32, a: u32, b: u32) -> u32 { 0 } }
guest_import! { pub fn XamVoiceClose(voice: u32) -> u32 { 0 } }

guest_import! {
    pub fn XamSessionCreateHandle(out: u32) -> u32 {
        let h = objects::create_handle(Arc::new(DObj::event(true, false)));
        unsafe { st32(out, h) };
        0
    }
}

guest_import! {
    pub fn XamSessionRefObjByHandle(handle: u32, out: u32) -> u32 {
        let Some(o) = objects::get(handle) else { return 0xC000_0008 };
        unsafe { st32(out, objects::guest_address_of(&o)) };
        0
    }
}

guest_import! {
    /// No network: Winsock starts (so the game knows) but nothing connects.
    pub fn NetDll_WSAStartup(caller: u32, version: u16, data: u32) -> u32 {
        if data != 0 {
            memory::zero(data, 0x190);
            unsafe {
                st16(data, version);
                st16(data + 2, version);
            }
        }
        0
    }
}

pub const IMPORTS: ImportList = crate::exports![
    XamUserGetSigninState,
    XamUserGetXUID,
    XamUserGetName,
    XamUserCheckPrivilege,
    XamUserAreUsersFriends,
    XamUserReadProfileSettings,
    XamEnumerate,
    XamUserCreateStatsEnumerator,
    XamContentCreate,
    XamContentClose,
    XamContentDelete,
    XamContentCreateEnumerator,
    XamContentGetDeviceData,
    XamContentSetThumbnail,
    XamContentGetCreator,
    XamShowDeviceSelectorUI,
    XamShowMessageBoxUI,
    XamShowMessageBoxUIEx,
    XamShowSigninUI,
    XamShowFriendsUI,
    XamShowPlayerReviewUI,
    XamShowGamerCardUIForXUID,
    XamShowDirtyDiscErrorUI,
    XamNotifyCreateListener,
    XNotifyGetNext,
    XamInputGetCapabilities,
    XamInputGetState,
    XamInputSetState,
    XamLoaderLaunchTitle,
    XamLoaderTerminateTitle,
    XamGetExecutionId,
    XamGetSystemVersion,
    XGetAVPack,
    XGetLanguage,
    XGetVideoMode,
    XMsgInProcessCall,
    XMsgStartIORequest,
    XMsgStartIORequestEx,
    XMsgCancelIORequest,
    XamVoiceCreate,
    XamVoiceHeadsetPresent,
    XamVoiceSubmitPacket,
    XamVoiceClose,
    XamSessionCreateHandle,
    XamSessionRefObjByHandle,
    NetDll_WSAStartup,
];

#[cfg(test)]
mod tests {
    use super::*;
    use abi::{GuestFn, PpcContext};

    fn call(f: GuestFn, args: &[u64]) -> u64 {
        let mut ctx = PpcContext::default();
        let sp = crate::heap::alloc(0x100);
        ctx.r[1] = sp as u64;
        for (i, a) in args.iter().enumerate() {
            if i < 8 {
                ctx.r[3 + i] = *a;
            } else {
                unsafe { abi::mem::st64(sp + 0x50 + 8 * (i as u32 - 8), *a) };
            }
        }
        unsafe { f(&mut ctx) };
        ctx.r[3]
    }

    #[test]
    fn profile_and_input() {
        crate::runtime::test_init();
        assert_eq!(call(XamUserGetSigninState, &[0]), 1);
        assert_eq!(call(XamUserGetSigninState, &[1]), 0);
        let b = crate::heap::alloc(32);
        assert_eq!(call(XamUserGetName, &[0, b as u64, 32]), 0);
        assert_eq!(memory::read_cstr(b, 32), PLAYER_NAME);
        assert_eq!(call(XamUserGetXUID, &[0, 1, b as u64]), 0);
        assert_eq!(unsafe { abi::mem::ld64(b) }, XUID);
        assert_eq!(call(XamInputGetState, &[0, 0, b as u64]), 0);
        assert_eq!(call(XamInputGetState, &[1, 0, b as u64]), ERROR_DEVICE_NOT_CONNECTED as u64);
        let l = call(XamNotifyCreateListener, &[1, 0]);
        assert_eq!(call(XNotifyGetNext, &[l, XN_SYS_SIGNINCHANGED as u64, b as u64, b as u64 + 4]), 1);
        assert_eq!(unsafe { (ld32(b), ld32(b + 4)) }, (XN_SYS_SIGNINCHANGED, 1));
        assert_eq!(call(XNotifyGetNext, &[l, 0, b as u64, b as u64 + 4]), 1);
        assert_eq!(unsafe { (ld32(b), ld32(b + 4)) }, (XN_SYS_UI, 1));
        assert_eq!(call(XNotifyGetNext, &[l, 0, b as u64, b as u64 + 4]), 1);
        assert_eq!(call(XNotifyGetNext, &[l, 0, b as u64, b as u64 + 4]), 0);
        let live = call(XamNotifyCreateListener, &[2, 0]);
        assert_eq!(call(XNotifyGetNext, &[live, 0, b as u64, b as u64 + 4]), 0);
        assert_eq!(call(XGetLanguage, &[]), 1);
        call(XGetVideoMode, &[b as u64]);
        assert_eq!(unsafe { ld32(b + 4) }, 720);
    }

    #[test]
    fn content_round_trip() {
        crate::runtime::test_init();
        crate::vfs::fixture();
        let data = crate::heap::alloc(XCONTENT_DATA_SIZE);
        unsafe {
            st32(data, HDD_DEVICE);
            st32(data + 4, 1);
        }
        memory::write_cstr(data + 0x108, "SaveGame01");
        for (i, c) in "Quest 1".encode_utf16().enumerate() {
            unsafe { st16(data + 8 + i as u32 * 2, c) };
        }
        let root = crate::heap::alloc(16);
        memory::write_cstr(root, "save");
        let disp = crate::heap::alloc(4);
        assert_eq!(call(XamContentCreate, &[0, root as u64, data as u64, 3, disp as u64, 0, 0]), ERROR_PATH_NOT_FOUND as u64);
        assert_eq!(call(XamContentCreate, &[0, root as u64, data as u64, 1, disp as u64, 0, 0]), 0);
        assert!(crate::vfs::resolve("save:\\file.bin").unwrap().host.ends_with("content/00000001/SaveGame01/file.bin"));
        assert_eq!(call(XamContentClose, &[root as u64, 0]), 0);
        assert!(crate::vfs::resolve("save:\\file.bin").is_none());
        let sz = crate::heap::alloc(8);
        assert_eq!(call(XamContentCreateEnumerator, &[0, 1, 1, 0, 4, sz as u64, sz as u64 + 4]), 0);
        let buf = crate::heap::alloc(4 * XCONTENT_DATA_SIZE);
        let n = crate::heap::alloc(4);
        let h = unsafe { ld32(sz + 4) };
        assert_eq!(call(XamEnumerate, &[h as u64, 0, buf as u64, 4 * XCONTENT_DATA_SIZE as u64, n as u64, 0]), 0);
        assert_eq!(unsafe { ld32(n) }, 1);
        assert_eq!(content_file_name(buf), "SaveGame01");
        assert_eq!(memory::read_utf16(buf + 8, 128).trim_end_matches('\0'), "Quest 1");
        assert_eq!(call(XamEnumerate, &[h as u64, 0, buf as u64, 4 * XCONTENT_DATA_SIZE as u64, n as u64, 0]), ERROR_NO_MORE_FILES as u64);
        // With an overlapped and an event.
        let ov = crate::heap::alloc(0x1C);
        assert_eq!(call(XamContentDelete, &[0, data as u64, ov as u64]), ERROR_IO_PENDING as u64);
        assert_eq!(unsafe { ld32(ov) }, 0);
    }
}
