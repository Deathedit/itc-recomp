//! System information, XConfig, the executable module and title exit
//! (the audio driver is in crate::apu).

use super::status;
use crate::imports::ImportList;
use crate::memory::{self, st8, st16, st32};
use abi::guest_import;

guest_import! {
    pub fn ExGetXConfigSetting(category: u16, setting: u16, buffer: u32, size: u16, required: u32) -> u32 {
        let (value, len): (u32, u16) = match ((category as u32) << 16) | setting as u32 {
            0x0002_0002 => (0x0000_1000, 4), // secured: AV region (NTSC-M)
            0x0003_0009 => (1, 4),           // user: language (English)
            0x0003_000A => (0x0004_0000, 4), // user: video flags (widescreen)
            0x0003_000E => (103, 1),         // user: country (US)
            0x0003_0001..=0x0003_0007 => (0, 4), // user: time zone (UTC: no bias, no names, no DST)
            0x0003_000C => (0x40, 4),        // user: retail flags (dashboard set up; Xenia)
            k => {
                tracing::warn!("[kernel] ExGetXConfigSetting({category:#x}, {setting:#x}): unknown ({k:#x}), answering 0");
                (0, 4)
            }
        };
        if required != 0 {
            unsafe { st16(required, len) };
        }
        if buffer != 0 {
            if size < len {
                return status::BUFFER_TOO_SMALL;
            }
            memory::zero(buffer, size as usize);
            unsafe {
                if len == 1 { st8(buffer, value as u8) } else { st32(buffer, value) }
            }
        }
        status::SUCCESS
    }
}

guest_import! { pub fn ExRegisterTitleTerminateNotification(reg: u32, create: u32) {} }
guest_import! { pub fn KeGetCurrentProcessType() -> u32 { 1 } }
guest_import! { pub fn KeEnableFpuExceptions(enabled: u32) {} }
guest_import! { pub fn XexCheckExecutablePrivilege(privilege: u32) -> u32 { 0 } }

guest_import! {
    pub fn XexGetModuleHandle(name: u32, out: u32) -> u32 {
        let n = memory::read_cstr(name, 260);
        if name == 0 || n.eq_ignore_ascii_case("default.xex") {
            unsafe { st32(out, crate::loader::module_handle()) };
            return status::SUCCESS;
        }
        tracing::info!("[kernel] XexGetModuleHandle(\"{n}\"): not loaded");
        unsafe { st32(out, 0) };
        status::OBJECT_NAME_NOT_FOUND
    }
}

guest_import! {
    pub fn XexGetProcedureAddress(module: u32, ordinal: u32, out: u32) -> u32 {
        tracing::warn!("[kernel] XexGetProcedureAddress({module:08X}, {ordinal:#x}): not available");
        if out != 0 {
            unsafe { st32(out, 0) };
        }
        status::OBJECT_NAME_NOT_FOUND
    }
}

guest_import! {
    pub fn RtlImageXexHeaderField(header: u32, key: u32) -> u32 { crate::loader::xex_header_field(key) }
}

/// The game quit: the process ends.
pub fn quit(why: &str) -> ! {
    tracing::info!("[guest] {why}: the game quit");
    crate::debug::dump_threads(why);
    crate::log::flush();
    crate::platform::exit_now(0)
}

guest_import! { pub fn HalReturnToFirmware(routine: u32) -> () { quit(&format!("HalReturnToFirmware({routine})")) } }

pub const IMPORTS: ImportList = crate::exports![
    ExGetXConfigSetting,
    ExRegisterTitleTerminateNotification,
    KeGetCurrentProcessType,
    KeEnableFpuExceptions,
    XexCheckExecutablePrivilege,
    XexGetModuleHandle,
    XexGetProcedureAddress,
    RtlImageXexHeaderField,
    HalReturnToFirmware,
];
