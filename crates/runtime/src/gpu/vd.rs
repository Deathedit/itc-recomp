//! Vd*: the video driver D3D calls into. A 1280x720 60 Hz display with a
//! real ring (VdIsHSIOTrainingSucceeded = 1). This game's XDK (2.0.3215)
//! is early, so each import logs its arguments the first time.

use super::cp::{self, op};
use crate::imports::ImportList;
use crate::memory::{self, ld32, st16, st32};
use abi::{PpcContext, guest_import};
use std::collections::HashSet;
use std::sync::Mutex;

static LOGGED: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);

/// The first call of each Vd import: r3..r10 and the caller.
fn log_once(name: &'static str, ctx: &PpcContext) {
    let mut l = LOGGED.lock().unwrap();
    if l.get_or_insert_with(HashSet::new).insert(name) {
        let args: Vec<String> = (3..11).map(|i| format!("{:08X}", ctx.r[i] as u32)).collect();
        tracing::info!("[vd] {name}({}) from {}", args.join(" "), crate::debug::describe(ctx.lr as u32));
    }
}

guest_import! {
    pub fn VdQueryVideoMode(ctx; mode: u32) {
        log_once("VdQueryVideoMode", ctx);
        crate::xam::write_video_mode(mode);
    }
}

guest_import! { pub fn VdQueryVideoFlags(ctx;) -> u32 { log_once("VdQueryVideoFlags", ctx); 1 | 2 } }

guest_import! {
    pub fn VdGetCurrentDisplayGamma(ctx; ty: u32, power: u32) {
        log_once("VdGetCurrentDisplayGamma", ctx);
        unsafe {
            st32(ty, 2);
            abi::mem::stf32(power, 2.222_222_3);
        }
    }
}

guest_import! {
    /// X_DISPLAY_INFO (0x58 bytes) for 1280x720, as Xenia fills it.
    pub fn VdGetCurrentDisplayInformation(ctx; info: u32) {
        log_once("VdGetCurrentDisplayInformation", ctx);
        memory::zero(info, 0x58);
        unsafe {
            st16(info, 1280);
            st16(info + 2, 720);
            st32(info + 0x10, 1280);
            st32(info + 0x14, 720);
            st32(info + 0x18, 1280);
            st32(info + 0x1C, 720);
            st32(info + 0x20, 1);
            st32(info + 0x30, 1);
            st16(info + 0x40, 320);
            st16(info + 0x42, 180);
            st16(info + 0x44, 320);
            st16(info + 0x46, 180);
            st16(info + 0x48, 1280);
            st16(info + 0x4A, 720);
            abi::mem::stf32(info + 0x4C, 60.0);
            st16(info + 0x56, 1280);
        }
    }
}

guest_import! { pub fn VdSetDisplayMode(ctx; flags: u32) -> u32 { log_once("VdSetDisplayMode", ctx); 0 } }
guest_import! { pub fn VdInitializeEngines(ctx;) -> u32 { log_once("VdInitializeEngines", ctx); 1 } }
guest_import! { pub fn VdShutdownEngines(ctx;) { log_once("VdShutdownEngines", ctx); } }
guest_import! { pub fn VdEnableDisableClockGating(ctx; on: u32) -> u32 { log_once("VdEnableDisableClockGating", ctx); 0 } }
guest_import! { pub fn VdIsHSIOTrainingSucceeded(ctx;) -> u32 { log_once("VdIsHSIOTrainingSucceeded", ctx); 1 } }
guest_import! { pub fn VdRetrainEDRAMWorker(ctx; a: u32) -> u32 { log_once("VdRetrainEDRAMWorker", ctx); 0 } }
guest_import! { pub fn VdRetrainEDRAM(ctx;) -> u32 { log_once("VdRetrainEDRAM", ctx); 0 } }
guest_import! {
    pub fn VdSetSystemCommandBufferGpuIdentifierAddress(ctx; a: u32) { log_once("VdSetSystemCommandBufferGpuIdentifierAddress", ctx); }
}
guest_import! { pub fn VdCallGraphicsNotificationRoutines(ctx;) -> u32 { log_once("VdCallGraphicsNotificationRoutines", ctx); 0 } }

guest_import! {
    pub fn VdSetGraphicsInterruptCallback(ctx; callback: u32, data: u32) {
        log_once("VdSetGraphicsInterruptCallback", ctx);
        super::set_interrupt_callback(callback, data);
    }
}

guest_import! {
    pub fn VdInitializeRingBuffer(ctx; physical: u32, size_log2: u32) {
        log_once("VdInitializeRingBuffer", ctx);
        super::initialize_ring(physical, size_log2);
    }
}

guest_import! {
    pub fn VdEnableRingBufferRPtrWriteBack(ctx; physical: u32, block_log2: u32) {
        log_once("VdEnableRingBufferRPtrWriteBack", ctx);
        super::enable_rptr_writeback(physical, block_log2);
    }
}

guest_import! {
    pub fn VdGetSystemCommandBuffer(ctx; p0: u32, p1: u32) {
        log_once("VdGetSystemCommandBuffer", ctx);
        if p0 >= 0x10000 {
            memory::zero(p0, 0x94);
            unsafe { st32(p0, 0xBEEF_0000) };
        }
        if p1 >= 0x10000 {
            unsafe { st32(p1, 0xBEEF_0001) };
        }
    }
}

guest_import! {
    /// The scaler's commands: filler packets (the scaler isn't emulated).
    pub fn VdInitializeScalerCommandBuffer(ctx; a: u32, b: u32, c: u32, d: u32, e: u32, f: u32, g: u32, h: u32, i: u32, j: u32, dest: u32, count: u32) -> u32 {
        log_once("VdInitializeScalerCommandBuffer", ctx);
        tracing::debug!("[vd] VdInitializeScalerCommandBuffer stack args: {i:08X} {j:08X} dest {dest:08X} count {count:#x}");
        if dest >= 0x10000 && count < 0x1000 {
            for k in 0..count {
                unsafe { st32(dest + k * 4, cp::TYPE2) };
            }
            count
        } else {
            0
        }
    }
}

guest_import! {
    pub fn VdPersistDisplay(ctx; a: u32, out: u32) -> u32 {
        log_once("VdPersistDisplay", ctx);
        if out >= 0x10000 {
            unsafe { st32(out, crate::heap::physical().alloc(64, 32)) };
        }
        1
    }
}

/// A word argument that may be a pointer to the value (MX's VdSwap) or
/// the value itself (an older signature).
fn value_or_pointer(v: u32, default: u32) -> u32 {
    if v >= 0x10000 && memory::readable(v) {
        unsafe { ld32(v) }
    } else if v != 0 && v <= 8192 {
        v
    } else {
        default
    }
}

/// Writes VdSwap's 64 dwords: the front buffer's texture fetch constant
/// (type 0 at fetch constant 0), the XE_SWAP packet, filler.
pub fn write_swap_packet(buffer: u32, fetch: [u32; 6], width: u32, height: u32) -> u32 {
    let mut words = fetch;
    // Dword 1's base address (bits 12-31) made physical.
    let front = memory::physical((words[1] >> 12) << 12);
    words[1] = (words[1] & 0xFFF) | front;
    let mut packet = vec![cp::type0(super::cp::reg::TEXTURE_FETCH0, 6)];
    packet.extend(words);
    packet.extend([cp::type3(op::XE_SWAP, 4), 0x5357_4150 /* 'SWAP' */, front, width, height]);
    packet.resize(64, cp::TYPE2);
    if crate::d3d::submit::swap(buffer, words, front, width, height) {
        // The record's marker is there; filler after it.
        for o in 2..64 {
            unsafe { st32(buffer + o * 4, cp::TYPE2) };
        }
        return front;
    }
    for (o, v) in packet.into_iter().enumerate() {
        unsafe { st32(buffer + o as u32 * 4, v) };
    }
    front
}

guest_import! {
    pub fn VdSwap(ctx; buffer: u32, fetch: u32, u2: u32, u3: u32, u4: u32, front_ptr: u32, format_ptr: u32, color_space_ptr: u32, width: u32, height: u32) {
        log_once("VdSwap", ctx);
        if buffer < 0x10000 || fetch < 0x10000 {
            tracing::warn!("[vd] VdSwap({buffer:08X}, {fetch:08X}): unexpected arguments");
            return;
        }
        let mut words = [0u32; 6];
        for (i, w) in words.iter_mut().enumerate() {
            *w = unsafe { ld32(fetch + i as u32 * 4) };
        }
        let w = value_or_pointer(width, 1280);
        let h = value_or_pointer(height, 720);
        write_swap_packet(buffer, words, w, h);
    }
}

pub const IMPORTS: ImportList = crate::exports![
    VdQueryVideoMode,
    VdQueryVideoFlags,
    VdGetCurrentDisplayGamma,
    VdGetCurrentDisplayInformation,
    VdSetDisplayMode,
    VdInitializeEngines,
    VdShutdownEngines,
    VdEnableDisableClockGating,
    VdIsHSIOTrainingSucceeded,
    VdRetrainEDRAMWorker,
    VdRetrainEDRAM,
    VdSetSystemCommandBufferGpuIdentifierAddress,
    VdCallGraphicsNotificationRoutines,
    VdSetGraphicsInterruptCallback,
    VdInitializeRingBuffer,
    VdEnableRingBufferRPtrWriteBack,
    VdGetSystemCommandBuffer,
    VdInitializeScalerCommandBuffer,
    VdPersistDisplay,
    VdSwap,
];
