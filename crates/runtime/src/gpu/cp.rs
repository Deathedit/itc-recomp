//! The PM4 command processor: the ring buffer and the indirect buffers it
//! points at, as Xenia's CommandProcessor executes them (register indices
//! and packet semantics from Xenia, src/xenia/gpu). Draws are counted and
//! skipped; resolves clear or fill their destination on the CPU; XE_SWAP
//! hands the front buffer to the host.

use super::tiling;
use crate::memory::{physical, physical_to_guest};
use std::time::{Duration, Instant};

pub const REGISTER_COUNT: usize = 0x5003;

pub mod reg {
    pub const CP_RB_RPTR: u32 = 0x01C4;
    pub const CP_RB_WPTR: u32 = 0x01C5;
    pub const SCRATCH_UMSK: u32 = 0x01DC;
    pub const SCRATCH_ADDR: u32 = 0x01DD;
    pub const SCRATCH_REG0: u32 = 0x0578;
    pub const SCRATCH_REG7: u32 = 0x057F;
    pub const COHER_STATUS_HOST: u32 = 0x0A31;
    pub const RB_MODECONTROL: u32 = 0x2208;
    pub const VGT_EVENT_INITIATOR: u32 = 0x21F9;
    pub const RB_COPY_CONTROL: u32 = 0x2318;
    pub const RB_COPY_DEST_BASE: u32 = 0x2319;
    pub const RB_COPY_DEST_PITCH: u32 = 0x231A;
    pub const RB_COPY_DEST_INFO: u32 = 0x231B;
    pub const RB_DEPTH_CLEAR: u32 = 0x231E;
    pub const RB_COLOR_CLEAR: u32 = 0x231F;
    pub const RB_SAMPLE_COUNT_ADDR: u32 = 0x2325;
    pub const TEXTURE_FETCH0: u32 = 0x4800;
}

pub mod op {
    pub const ME_INIT: u32 = 0x48;
    pub const NOP: u32 = 0x10;
    pub const INDIRECT_BUFFER: u32 = 0x3F;
    pub const INDIRECT_BUFFER_PFD: u32 = 0x37;
    pub const WAIT_FOR_IDLE: u32 = 0x26;
    pub const WAIT_REG_MEM: u32 = 0x3C;
    pub const WAIT_REG_EQ: u32 = 0x52;
    pub const WAIT_REG_GTE: u32 = 0x53;
    pub const WAIT_UNTIL_READ: u32 = 0x5C;
    pub const WAIT_IB_PFD_COMPLETE: u32 = 0x5D;
    pub const REG_RMW: u32 = 0x21;
    pub const REG_TO_MEM: u32 = 0x3E;
    pub const MEM_WRITE: u32 = 0x3D;
    pub const MEM_WRITE_CNTR: u32 = 0x4F;
    pub const COND_EXEC: u32 = 0x44;
    pub const COND_WRITE: u32 = 0x45;
    pub const EVENT_WRITE: u32 = 0x46;
    pub const EVENT_WRITE_SHD: u32 = 0x58;
    pub const EVENT_WRITE_CFL: u32 = 0x59;
    pub const EVENT_WRITE_EXT: u32 = 0x5A;
    pub const EVENT_WRITE_ZPD: u32 = 0x5B;
    pub const DRAW_INDX: u32 = 0x22;
    pub const DRAW_INDX_2: u32 = 0x36;
    pub const VIZ_QUERY: u32 = 0x23;
    pub const SET_STATE: u32 = 0x25;
    pub const SET_CONSTANT: u32 = 0x2D;
    pub const SET_CONSTANT2: u32 = 0x55;
    pub const SET_SHADER_CONSTANTS: u32 = 0x56;
    pub const LOAD_ALU_CONSTANT: u32 = 0x2F;
    pub const IM_LOAD: u32 = 0x27;
    pub const IM_LOAD_IMMEDIATE: u32 = 0x2B;
    pub const IM_STORE: u32 = 0x2C;
    pub const LOAD_CONSTANT_CONTEXT: u32 = 0x2E;
    pub const INVALIDATE_STATE: u32 = 0x3B;
    pub const SET_SHADER_BASES: u32 = 0x4A;
    pub const SET_BIN_BASE_OFFSET: u32 = 0x4B;
    pub const SET_BIN_MASK: u32 = 0x50;
    pub const SET_BIN_SELECT: u32 = 0x51;
    pub const CONTEXT_UPDATE: u32 = 0x5E;
    pub const INTERRUPT: u32 = 0x54;
    pub const SET_BIN_MASK_LO: u32 = 0x60;
    pub const SET_BIN_MASK_HI: u32 = 0x61;
    pub const SET_BIN_SELECT_LO: u32 = 0x62;
    pub const SET_BIN_SELECT_HI: u32 = 0x63;
    /// VdSwap's packet (Xenia's convention).
    pub const XE_SWAP: u32 = 0x64;
}

/// A front buffer to present: linear ARGB.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub argb: Vec<u32>,
}

/// What the command processor needs from its surroundings.
pub trait Host {
    /// The graphics interrupt (source 1 for command buffers) on `cpu`.
    fn interrupt(&mut self, source: u32, cpu: u32);
    /// An XE_SWAP: the front buffer, untiled.
    fn swap(&mut self, frame: Frame);
    /// Registers are mirrored to the CPU's MMIO view.
    fn mmio_write(&mut self, _index: u32, _value: u32) {}
    /// Vblanks so far (the frame counter EVENT_WRITE_SHD can write).
    fn vblanks(&self) -> u64 {
        0
    }
}

pub struct Cp {
    pub regs: Vec<u32>,
    bin_mask: u64,
    bin_select: u64,
    pub packets: u64,
    pub draws: u64,
    pub draws_this_frame: u64,
    pub frames: u64,
    pub resolves: u64,
    /// The colour EDRAM holds (no draws run: the last clear).
    edram_color: Option<u32>,
    unknown_logged: [bool; 128],
    /// WAIT_REG_MEM gives up after this long (tests); None waits forever.
    pub wait_limit: Option<Duration>,
}

impl Default for Cp {
    fn default() -> Self {
        Cp::new()
    }
}

/// Big-endian dwords from a ring (wrapping) or a linear buffer.
struct Reader {
    base: u32, // guest address
    size: u32, // dwords
    pos: u32,
    end: u32,
}

impl Reader {
    fn read(&mut self) -> u32 {
        let v = unsafe { crate::memory::ld32(self.base.wrapping_add(self.pos * 4)) };
        self.pos = (self.pos + 1) % self.size;
        v
    }
    fn skip(&mut self, n: u32) {
        self.pos = (self.pos + n) % self.size;
    }
}

fn compare(func: u32, v: u32, r: u32) -> bool {
    match func & 7 {
        0 => false,
        1 => v < r,
        2 => v <= r,
        3 => v == r,
        4 => v != r,
        5 => v >= r,
        6 => v > r,
        _ => true,
    }
}

/// A GPU (physical) address with its endian bits (0-1), as a guest address.
fn mem_addr(a: u32) -> (u32, u32) {
    (physical_to_guest(physical(a & !3)), a & 3)
}

impl Cp {
    pub fn new() -> Cp {
        Cp {
            regs: vec![0; REGISTER_COUNT],
            bin_mask: !0,
            bin_select: !0,
            packets: 0,
            draws: 0,
            draws_this_frame: 0,
            frames: 0,
            resolves: 0,
            edram_color: None,
            unknown_logged: [false; 128],
            wait_limit: None,
        }
    }

    fn load_mem(a: u32) -> u32 {
        let (g, e) = mem_addr(a);
        tiling::gpu_load(g, e)
    }

    fn store_mem(a: u32, v: u32) {
        let (g, e) = mem_addr(a);
        tiling::gpu_store(g, e, v);
    }

    pub fn write_register(&mut self, host: &mut dyn Host, index: u32, mut value: u32) {
        let i = index as usize;
        if i >= REGISTER_COUNT {
            return;
        }
        if index == reg::COHER_STATUS_HOST {
            value = 0; // coherent at once: no caches to flush
        }
        self.regs[i] = value;
        if (reg::SCRATCH_REG0..=reg::SCRATCH_REG7).contains(&index) {
            // Scratch registers are D3D's fences: enabled ones go to memory.
            let n = index - reg::SCRATCH_REG0;
            if self.regs[reg::SCRATCH_UMSK as usize] & (1 << n) != 0 {
                let a = physical_to_guest(physical(self.regs[reg::SCRATCH_ADDR as usize] + n * 4));
                unsafe { crate::memory::st32(a, value) };
            }
        }
        if index != reg::CP_RB_WPTR {
            host.mmio_write(index, value);
        }
    }

    /// Executes the ring from `read` to `write` (dwords); returns `write`.
    pub fn execute_ring(&mut self, host: &mut dyn Host, ring: u32, dwords: u32, read: u32, write: u32) -> u32 {
        let mut r = Reader { base: physical_to_guest(physical(ring)), size: dwords, pos: read, end: write };
        self.execute_buffer(host, &mut r);
        write
    }

    /// Executes a linear buffer of `dwords` at a physical address.
    pub fn execute_indirect(&mut self, host: &mut dyn Host, addr: u32, dwords: u32) {
        if dwords == 0 {
            return;
        }
        let mut r = Reader { base: physical_to_guest(physical(addr)), size: dwords + 1, pos: 0, end: dwords };
        self.execute_buffer(host, &mut r);
    }

    fn execute_buffer(&mut self, host: &mut dyn Host, r: &mut Reader) {
        while r.pos != r.end {
            let start = r.pos;
            let left = (r.end + r.size - start) % r.size;
            self.execute_packet(host, r);
            let used = (r.pos + r.size - start) % r.size;
            if used > left || (used == 0 && r.pos != r.end) {
                tracing::warn!("[gpu] a packet at dword {start} runs past its buffer's end ({left} dwords left): the rest skipped");
                r.pos = r.end;
                return;
            }
        }
    }

    fn execute_packet(&mut self, host: &mut dyn Host, r: &mut Reader) {
        let packet = r.read();
        self.packets += 1;
        match packet >> 30 {
            0 => {
                let count = ((packet >> 16) & 0x3FFF) + 1;
                let base = packet & 0x7FFF;
                let one = (packet >> 15) & 1 != 0;
                for i in 0..count {
                    let v = r.read();
                    self.write_register(host, if one { base } else { base + i }, v);
                }
            }
            1 => {
                let (a, b) = (packet & 0x7FF, (packet >> 11) & 0x7FF);
                let v = r.read();
                self.write_register(host, a, v);
                let v = r.read();
                self.write_register(host, b, v);
            }
            2 => {}
            _ => {
                let opcode = (packet >> 8) & 0x7F;
                let count = ((packet >> 16) & 0x3FFF) + 1;
                if packet & 1 != 0 && self.bin_mask & self.bin_select == 0 {
                    r.skip(count);
                    return;
                }
                self.execute_type3(host, r, opcode, count);
            }
        }
    }

    fn execute_type3(&mut self, host: &mut dyn Host, r: &mut Reader, opcode: u32, count: u32) {
        match opcode {
            op::INDIRECT_BUFFER | op::INDIRECT_BUFFER_PFD => {
                let addr = r.read();
                let len = r.read() & 0xF_FFFF;
                r.skip(count - 2);
                self.execute_indirect(host, addr, len);
            }
            op::WAIT_REG_MEM => {
                let (info, poll, reference, mask) = (r.read(), r.read(), r.read(), r.read());
                r.read(); // interval
                r.skip(count - 5);
                let start = Instant::now();
                let mut reported = false;
                loop {
                    let v = if info & 0x10 != 0 { Self::load_mem(poll) } else { self.regs[poll as usize % REGISTER_COUNT] };
                    if compare(info, v & mask, reference) {
                        break;
                    }
                    let waited = start.elapsed();
                    if !reported && waited > Duration::from_secs(2) {
                        reported = true;
                        tracing::warn!(
                            "[gpu] WAIT_REG_MEM on {} {poll:08X} still waiting: {v:08X} & {mask:08X}, function {}, reference {reference:08X}",
                            if info & 0x10 != 0 { "memory" } else { "register" },
                            info & 7
                        );
                    }
                    if self.wait_limit.is_some_and(|l| waited > l) {
                        break;
                    }
                    if waited < Duration::from_millis(2) {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_micros(100));
                    }
                }
            }
            op::REG_RMW => {
                let (info, and, or) = (r.read(), r.read(), r.read());
                r.skip(count - 3);
                let mut v = self.regs[(info & 0x1FFF) as usize];
                v &= if info >> 31 & 1 != 0 { self.regs[(and & 0x1FFF) as usize] } else { and };
                v |= if info >> 30 & 1 != 0 { self.regs[(or & 0x1FFF) as usize] } else { or };
                self.write_register(host, info & 0x1FFF, v);
            }
            op::REG_TO_MEM => {
                let (index, addr) = (r.read(), r.read());
                r.skip(count - 2);
                Self::store_mem(addr, self.regs[index as usize % REGISTER_COUNT]);
            }
            op::MEM_WRITE => {
                let addr = r.read();
                for i in 1..count {
                    let v = r.read();
                    Self::store_mem(addr + (i - 1) * 4, v);
                }
            }
            op::COND_WRITE => {
                let (info, poll, reference, mask, waddr, data) = (r.read(), r.read(), r.read(), r.read(), r.read(), r.read());
                r.skip(count - 6);
                let v = if info & 0x10 != 0 { Self::load_mem(poll) } else { self.regs[poll as usize % REGISTER_COUNT] };
                if compare(info, v & mask, reference) {
                    if info & 0x100 != 0 {
                        Self::store_mem(waddr, data);
                    } else {
                        self.write_register(host, waddr, data);
                    }
                }
            }
            op::EVENT_WRITE => {
                let v = r.read();
                self.write_register(host, reg::VGT_EVENT_INITIATOR, v & 0x3F);
                r.skip(count - 1);
            }
            op::EVENT_WRITE_SHD => {
                // A fence: the value (or the frame counter) once the work before is done.
                let (initiator, addr, value) = (r.read(), r.read(), r.read());
                r.skip(count - 3);
                self.write_register(host, reg::VGT_EVENT_INITIATOR, initiator & 0x3F);
                let v = if initiator >> 31 & 1 != 0 { (self.frames + host.vblanks()) as u32 } else { value };
                Self::store_mem(addr, v);
            }
            op::EVENT_WRITE_EXT => {
                // Screen extents (8 in 16): the whole 8192x8192 range, z 0..1.
                let (initiator, addr) = (r.read(), r.read());
                r.skip(count - 2);
                self.write_register(host, reg::VGT_EVENT_INITIATOR, initiator & 0x3F);
                let g = physical_to_guest(physical(addr & !3));
                for (i, v) in [0u16, 8192 >> 3, 0, 8192 >> 3, 0, 1].iter().enumerate() {
                    unsafe { crate::memory::st16(g + i as u32 * 2, *v) };
                }
            }
            op::EVENT_WRITE_ZPD => {
                let v = r.read();
                self.write_register(host, reg::VGT_EVENT_INITIATOR, v & 0x3F);
                r.skip(count - 1);
                // Occlusion queries: every sample passes.
                let a = self.regs[reg::RB_SAMPLE_COUNT_ADDR as usize];
                if a != 0 {
                    let g = physical_to_guest(physical(a));
                    let w = |i: u32| unsafe { crate::memory::ld32(g + i * 4) };
                    let end = (w(4) == 0xFFFF_FEED && w(5) == 0xFFFF_FEED) || (w(2) == 0xFFFF_FEED && w(3) == 0xFFFF_FEED);
                    crate::memory::zero(g, 32);
                    if end {
                        // Little-endian counts: Total_A, ZPass_A.
                        unsafe {
                            std::ptr::write_unaligned(crate::memory::host(g) as *mut u32, 1000);
                            std::ptr::write_unaligned(crate::memory::host(g + 16) as *mut u32, 1000);
                        }
                    }
                }
            }
            op::INTERRUPT => {
                let mask = r.read();
                r.skip(count - 1);
                for cpu in 0..6 {
                    if mask & (1 << cpu) != 0 {
                        host.interrupt(1, cpu);
                    }
                }
            }
            op::XE_SWAP => {
                r.read(); // 'SWAP'
                let (front, width, height) = (r.read(), r.read(), r.read());
                r.skip(count - 4);
                self.swap(host, front, width, height);
            }
            op::DRAW_INDX | op::DRAW_INDX_2 => {
                r.skip(count);
                if self.regs[reg::RB_MODECONTROL as usize] & 7 == 4 {
                    self.resolve();
                } else {
                    self.draws += 1;
                    self.draws_this_frame += 1;
                }
            }
            op::SET_CONSTANT => {
                let offset_type = r.read();
                let base = constant_base(offset_type);
                for i in 1..count {
                    let v = r.read();
                    self.write_register(host, base + i - 1, v);
                }
            }
            op::SET_CONSTANT2 | op::SET_SHADER_CONSTANTS => {
                let index = r.read() & 0xFFFF;
                for i in 1..count {
                    let v = r.read();
                    self.write_register(host, index + i - 1, v);
                }
            }
            op::LOAD_ALU_CONSTANT => {
                let (addr, offset_type, dwords) = (r.read() & 0x3FFF_FFFF, r.read(), r.read());
                r.skip(count - 3);
                let base = constant_base(offset_type);
                let src = physical_to_guest(physical(addr));
                for i in 0..dwords {
                    let v = unsafe { crate::memory::ld32(src + i * 4) };
                    self.write_register(host, base + i, v);
                }
            }
            op::SET_BIN_MASK_LO => {
                self.bin_mask = (self.bin_mask & !0xFFFF_FFFF) | r.read() as u64;
                r.skip(count - 1);
            }
            op::SET_BIN_MASK_HI => {
                self.bin_mask = (self.bin_mask & 0xFFFF_FFFF) | (r.read() as u64) << 32;
                r.skip(count - 1);
            }
            op::SET_BIN_SELECT_LO => {
                self.bin_select = (self.bin_select & !0xFFFF_FFFF) | r.read() as u64;
                r.skip(count - 1);
            }
            op::SET_BIN_SELECT_HI => {
                self.bin_select = (self.bin_select & 0xFFFF_FFFF) | (r.read() as u64) << 32;
                r.skip(count - 1);
            }
            op::SET_BIN_MASK => {
                let hi = r.read() as u64;
                self.bin_mask = hi << 32 | r.read() as u64;
                r.skip(count - 2);
            }
            op::SET_BIN_SELECT => {
                let hi = r.read() as u64;
                self.bin_select = hi << 32 | r.read() as u64;
                r.skip(count - 2);
            }
            op::IM_LOAD | op::IM_LOAD_IMMEDIATE | op::ME_INIT | op::NOP | op::INVALIDATE_STATE | op::CONTEXT_UPDATE
            | op::WAIT_FOR_IDLE | op::WAIT_UNTIL_READ | op::WAIT_IB_PFD_COMPLETE | op::SET_SHADER_BASES
            | op::SET_BIN_BASE_OFFSET | op::SET_STATE | op::VIZ_QUERY | op::EVENT_WRITE_CFL
            | op::LOAD_CONSTANT_CONTEXT | op::IM_STORE | op::COND_EXEC | op::MEM_WRITE_CNTR | op::WAIT_REG_EQ
            | op::WAIT_REG_GTE => r.skip(count),
            _ => {
                if !std::mem::replace(&mut self.unknown_logged[(opcode & 0x7F) as usize], true) {
                    tracing::warn!("[gpu] unknown PM4 type-3 opcode {opcode:#x} ({count} dwords)");
                }
                r.skip(count);
            }
        }
    }

    /// A resolve (a draw in copy mode): EDRAM (whose only content is the
    /// last clear) to the destination, then the clear if enabled.
    fn resolve(&mut self) {
        self.resolves += 1;
        let control = self.regs[reg::RB_COPY_CONTROL as usize];
        let color_clear = control & (1 << 8) != 0;
        let command = (control >> 20) & 3;
        let clear = self.regs[reg::RB_COLOR_CLEAR as usize];
        let content = self.edram_color.or(color_clear.then_some(clear));
        if self.resolves <= 60 {
            tracing::info!(
                "[gpu] resolve {} frame {}: copy_control {control:08X} dest {:08X} pitch {:08X} info {:08X} clear {clear:08X} depth_clear {:08X} mode_control {:08X}",
                self.resolves,
                self.frames,
                self.regs[reg::RB_COPY_DEST_BASE as usize],
                self.regs[reg::RB_COPY_DEST_PITCH as usize],
                self.regs[reg::RB_COPY_DEST_INFO as usize],
                self.regs[0x2320],
                self.regs[0x2208],
            );
        }
        if command != 3 {
            if let Some(color) = content {
                let base = self.regs[reg::RB_COPY_DEST_BASE as usize];
                let pitch_reg = self.regs[reg::RB_COPY_DEST_PITCH as usize];
                let info = self.regs[reg::RB_COPY_DEST_INFO as usize];
                let pitch = pitch_reg & 0x3FFF;
                let height = (pitch_reg >> 16) & 0x3FFF;
                let endian = info & 7;
                let array = info & (1 << 3) != 0; // linear when set
                if base != 0 && pitch != 0 && height != 0 {
                    tiling::fill_32bpp(
                        physical_to_guest(physical(base)),
                        pitch,
                        height,
                        pitch,
                        !array,
                        endian & 3,
                        color,
                    );
                }
            }
        }
        if color_clear {
            if self.edram_color != Some(clear) && self.resolves < 100_000 {
                tracing::info!("[gpu] EDRAM colour clear {clear:08X} (resolve {})", self.resolves);
            }
            self.edram_color = Some(clear);
        }
    }

    fn swap(&mut self, host: &mut dyn Host, front: u32, width: u32, height: u32) {
        self.frames += 1;
        let f = &self.regs[reg::TEXTURE_FETCH0 as usize..reg::TEXTURE_FETCH0 as usize + 6];
        let base = (f[1] >> 12) << 12;
        let base = if base != 0 { base } else { front };
        let tiled = f[0] >> 31 != 0;
        let pitch = ((f[0] >> 22) & 0x1FF) << 5;
        let endian = (f[1] >> 6) & 3;
        let format = f[1] & 0x3F;
        let (fw, fh) = ((f[2] & 0x1FFF) + 1, ((f[2] >> 13) & 0x1FFF) + 1);
        let (w, h) = if f[2] != 0 { (fw, fh) } else { (width, height) };
        let (w, h) = (w.clamp(1, 4096), h.clamp(1, 4096));
        let pitch = if pitch != 0 { pitch } else { (w + 31) & !31 };
        if format != 6 && self.frames <= 3 {
            tracing::warn!("[gpu] front buffer format {format} (expected k_8_8_8_8): shown as 32 bpp");
        }
        let argb = tiling::untile_32bpp(physical_to_guest(physical(base)), w, h, pitch, tiled, endian);
        tracing::debug!("[gpu] frame {}: {w}x{h} at {base:08X}, draws skipped: {}", self.frames, self.draws_this_frame);
        self.draws_this_frame = 0;
        host.swap(Frame { width: w, height: h, argb });
    }
}

fn constant_base(offset_type: u32) -> u32 {
    const BASES: [u32; 5] = [0x4000, 0x4800, 0x4900, 0x4908, 0x2000];
    let ty = ((offset_type >> 16) & 0xFF) as usize;
    BASES.get(ty).copied().unwrap_or(0x2000) + (offset_type & 0x7FF)
}

/// Packet builders (tests, VdSwap).
pub fn type0(reg: u32, count: u32) -> u32 {
    ((count - 1) << 16) | (reg & 0x7FFF)
}
pub fn type3(opcode: u32, count: u32) -> u32 {
    (3 << 30) | ((count - 1) << 16) | (opcode << 8)
}
pub const TYPE2: u32 = 2 << 30;
