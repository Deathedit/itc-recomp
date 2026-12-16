//! The PM4 command processor: the ring buffer and the indirect buffers it
//! points at, as Xenia's CommandProcessor executes them (register indices
//! and packet semantics from Xenia, src/xenia/gpu). Shaders are captured
//! from IM_LOAD; draws and resolves go to a `Backend` (the Vulkan renderer)
//! when there is one, otherwise draws are counted and skipped and resolves
//! fill their destination on the CPU; XE_SWAP hands the front buffer to the
//! host.

use crate::d3d::direct;
use super::draw::{self, DrawPacket};
use super::regs;
use super::shader::ShaderState;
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

/// Where a swap's front buffer is (32 bpp) in guest physical memory.
#[derive(Clone, Copy, Debug)]
pub struct FrontBuffer {
    pub base: u32,
    pub width: u32,
    pub height: u32,
    /// In texels.
    pub pitch: u32,
    pub tiled: bool,
    pub endian: u32,
}

/// A presented frame: read already, or still being written by the GPU.
pub enum Presented {
    Ready(Frame),
    Gpu(super::vk::present::GpuFrame),
}

impl Presented {
    pub fn into_frame(self) -> Frame {
        match self {
            Presented::Ready(f) => f,
            Presented::Gpu(g) => g.read(),
        }
    }
}

/// Shader constant blocks, by register: ALU floats, fetch constants, bools and loops.
pub const CONST_BLOCKS: [std::ops::Range<u32>; 3] = [0x4000..0x4800, 0x4800..0x48C0, 0x4900..0x4928];

/// A counter per `CONST_BLOCKS` entry, bumped when a register in it is
/// written: a block whose counter is unchanged since a draw holds the same
/// values. 0 = unknown (registers set without the CP: compare them).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ConstGens(pub [u64; 3]);

/// Where draws and resolves go (the renderer). All calls come from the
/// command processor's thread, in command order.
pub trait Backend {
    /// A draw in colour/depth mode; whether it was drawn.
    fn draw(&mut self, regs: &[u32], gens: ConstGens, shaders: &ShaderState, packet: &DrawPacket) -> bool;
    /// A resolve (copy mode); false lets the CPU fallback do it.
    fn resolve(&mut self, regs: &[u32]) -> bool;
    /// Waits until the GPU work so far is done and its memory writes are
    /// visible (swaps, and fences when `write_memory` can't order them).
    fn flush(&mut self);
    /// Submits the work recorded so far without waiting for it.
    fn kick(&mut self) {
        self.flush();
    }
    /// Writes host-order bytes (the GPU endian swap already applied) to guest
    /// physical memory once the GPU work before is done, without making the
    /// CPU wait (a D3D fence). False: not supported, the caller must `flush`
    /// and store on the CPU.
    fn write_memory(&mut self, _physical: u32, _bytes: &[u8]) -> bool {
        false
    }
    /// Submits a front buffer's copy without waiting for the GPU. None: the
    /// caller reads it from guest memory.
    fn present(&mut self, _front: &FrontBuffer) -> Option<super::vk::present::GpuFrame> {
        None
    }
    /// Brings guest memory over [start, end) (physical) up to date with GPU
    /// work the backend kept to itself; readable after the next `flush`.
    fn make_visible(&mut self, _start: u32, _end: u32) {}
    /// Serves guest threads waiting for such memory (called often).
    fn serve_requests(&mut self) {}
    /// Called at each XE_SWAP after `flush` (per-frame summaries).
    fn end_frame(&mut self, _frame: u64) {}
    /// Batches submitted that the GPU hasn't finished (timelines and logs).
    fn gpu_pending(&self) -> u64 {
        0
    }
    /// Totals for the logs.
    fn summary(&self) -> String {
        String::new()
    }
}

/// What the command processor needs from its surroundings.
pub trait Host {
    /// The graphics interrupt (source 1 for command buffers) on `cpu`.
    fn interrupt(&mut self, source: u32, cpu: u32);
    /// An XE_SWAP: the front buffer, untiled.
    fn swap(&mut self, frame: Presented);
    /// Registers are mirrored to the CPU's MMIO view.
    fn mmio_write(&mut self, _index: u32, _value: u32) {}
    /// Vblanks so far (the frame counter EVENT_WRITE_SHD can write).
    fn vblanks(&self) -> u64 {
        0
    }
}

/// Check mode (`d3d::direct`): the state at the marker before D3D's own
/// flush, and the draws since.
struct Check {
    regs: Vec<u32>,
    vs: Option<&'static super::shader::Microcode>,
    ps: Option<&'static super::shader::Microcode>,
    draws: Vec<Seen>,
    /// Whether to compare the registers at each draw too (clears and
    /// resolves, which reset some after it).
    every: bool,
}

/// A draw seen in check mode.
struct Seen {
    /// VGT_INDX_OFFSET.
    offset: u32,
    packet: DrawPacket,
    regs: Option<Vec<u32>>,
}

pub struct Cp {
    pub regs: Vec<u32>,
    bin_mask: u64,
    bin_select: u64,
    pub packets: u64,
    pub draws: u64,
    pub draws_this_frame: u64,
    /// Type-3 packets skipped this frame by bin predication (predicated tiling).
    predicated_skips: u64,
    pub frames: u64,
    pub resolves: u64,
    pub draws_drawn: u64,
    pub shaders: ShaderState,
    /// Writes to the shader constant blocks (`ConstGens`).
    pub const_gens: ConstGens,
    /// IM_LOAD_IMMEDIATE's words (reused).
    im_words: Vec<u32>,
    pub backend: Option<Box<dyn Backend>>,
    draws_logged: u32,
    /// The colour EDRAM holds (no draws run: the last clear).
    edram_color: Option<u32>,
    unknown_logged: [bool; 128],
    /// WAIT_REG_MEM gives up after this long (tests); None waits forever.
    pub wait_limit: Option<Duration>,
    /// Fence writes recorded into the GPU's command stream.
    pub gpu_fences: u64,
    /// Per-frame CP timing: the running ring segment's start, busy time
    /// (executing packets) and time spent in WAIT_REG_MEM this frame.
    seg_start: Option<Instant>,
    /// When the last ring segment ended (`ITC_CP_TIMELINE`: the wait before the next).
    seg_end: Option<Instant>,
    busy: Duration,
    waited: Duration,
    /// The last frame's busy time (ms).
    pub last_busy_ms: f64,
    /// `ITC_D3D_NATIVE_DRAW=check`: the state before D3D's own draw.
    check: Option<Box<Check>>,
    /// Draws compared, and those that differed.
    checked: (u64, u64),
    /// Draws whose registers were compared at the draw itself.
    checked_at: u64,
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
    // Positions stay below `size`, so wrapping is a compare, not a division
    // (a division per dword was ~8% of the CP thread).
    fn read(&mut self) -> u32 {
        let v = unsafe { crate::memory::ld32(self.base.wrapping_add(self.pos * 4)) };
        self.pos += 1;
        if self.pos == self.size {
            self.pos = 0;
        }
        v
    }
    /// Dwords from `a` forward to `b`.
    fn dist(&self, a: u32, b: u32) -> u32 {
        if b >= a { b - a } else { b + self.size - a }
    }
    /// `out.len()` dwords at once (wrapping at the buffer's end).
    fn read_into(&mut self, out: &mut [u32]) {
        let mut done = 0;
        while done < out.len() {
            let run = (out.len() - done).min((self.size - self.pos) as usize);
            let src = crate::memory::host(self.base.wrapping_add(self.pos * 4)) as *const u32;
            for (k, d) in out[done..done + run].iter_mut().enumerate() {
                *d = u32::from_be(unsafe { src.add(k).read_unaligned() });
            }
            done += run;
            self.pos += run as u32;
            if self.pos == self.size {
                self.pos = 0;
            }
        }
    }
    fn skip(&mut self, n: u32) {
        self.pos += n;
        if self.pos >= self.size {
            self.pos = if self.pos - self.size < self.size { self.pos - self.size } else { self.pos % self.size };
        }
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
            predicated_skips: 0,
            frames: 0,
            resolves: 0,
            draws_drawn: 0,
            shaders: ShaderState::default(),
            const_gens: ConstGens::default(),
            im_words: Vec::new(),
            backend: None,
            draws_logged: 0,
            edram_color: None,
            unknown_logged: [false; 128],
            wait_limit: None,
            gpu_fences: 0,
            seg_start: None,
            seg_end: None,
            busy: Duration::ZERO,
            waited: Duration::ZERO,
            last_busy_ms: 0.0,
            check: None,
            checked: (0, 0),
            checked_at: 0,
        }
    }

    fn load_mem(a: u32) -> u32 {
        let (g, e) = mem_addr(a);
        tiling::gpu_load(g, e)
    }

    /// Stores dwords (one endian mode, from `a`'s low bits) once the GPU
    /// work before them is done: recorded into the GPU's command stream when
    /// the renderer can, otherwise after a flush, on the CPU.
    fn fence_store(&mut self, a: u32, values: &[u32]) {
        let e = a & 3;
        let p = physical(a & !3);
        if let Some(b) = self.backend.as_mut() {
            let bytes: Vec<u8> = values.iter().flat_map(|&v| tiling::gpu_swap(v, e).to_le_bytes()).collect();
            if b.write_memory(p, &bytes) {
                self.gpu_fences += 1;
                return;
            }
            b.flush();
        }
        for (i, &v) in values.iter().enumerate() {
            tiling::gpu_store(physical_to_guest(p + i as u32 * 4), e, v);
        }
    }

    /// The ring read pointer's write-back (physical address, 0 = none):
    /// ordered after the GPU work like a fence.
    pub fn write_rptr_writeback(&mut self, wb: u32, read: u32) {
        if wb != 0 {
            self.fence_store((wb & !3) | 2, &[read]);
        }
    }

    /// Submits recorded GPU work without waiting (the CP is idle or about
    /// to wait for memory the GPU may write).
    pub fn kick(&mut self) {
        if let Some(b) = self.backend.as_mut() {
            b.kick();
        }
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
        if (CONST_BLOCKS[0].start..CONST_BLOCKS[2].end).contains(&index) {
            // Shader constants: not fences, and the CPU doesn't read them
            // back (D3D keeps its own copy), so no MMIO mirror.
            self.bump_consts(index, index + 1);
            return;
        }
        if (reg::SCRATCH_REG0..=reg::SCRATCH_REG7).contains(&index) {
            // Scratch registers are D3D's fences: enabled ones go to memory.
            let n = index - reg::SCRATCH_REG0;
            if self.regs[reg::SCRATCH_UMSK as usize] & (1 << n) != 0 {
                self.sync();
                let a = physical_to_guest(physical(self.regs[reg::SCRATCH_ADDR as usize] + n * 4));
                unsafe { crate::memory::st32(a, value) };
            }
        }
        if index != reg::CP_RB_WPTR {
            host.mmio_write(index, value);
        }
    }

    /// Constant registers `a..b` were written.
    fn bump_consts(&mut self, a: u32, b: u32) {
        for (i, r) in CONST_BLOCKS.iter().enumerate() {
            if a < r.end && r.start < b {
                self.const_gens.0[i] += 1;
            }
        }
    }

    /// Whether `base..base + n` is all shader constants (written straight
    /// into the register file).
    fn constant_range(base: u32, n: u32) -> bool {
        base >= CONST_BLOCKS[0].start && base + n <= CONST_BLOCKS[2].end
    }

    /// GPU work before this point done (a fence the CPU can see is next).
    pub fn sync(&mut self) {
        if let Some(b) = self.backend.as_mut() {
            b.flush();
        }
    }

    /// Executes the ring from `read` to `write` (dwords); returns `write`.
    pub fn execute_ring(&mut self, host: &mut dyn Host, ring: u32, dwords: u32, read: u32, write: u32) -> u32 {
        // Reader positions must be below the size (a ring resized since `read`).
        let mut r = Reader { base: physical_to_guest(physical(ring)), size: dwords, pos: read % dwords, end: write % dwords };
        self.batch((write + dwords - read) % dwords, |cp| cp.execute_buffer(host, &mut r));
        write
    }

    /// Executes the records D3D handed over (`direct::hand_over`).
    pub fn execute_records(&mut self, host: &mut dyn Host) {
        self.batch(0, |cp| {
            while let Some((pos, rec)) = direct::next() {
                cp.packets += 1;
                cp.apply(host, rec, None);
                direct::done(pos, rec.len());
            }
        });
    }

    /// Times a batch of `dwords`.
    fn batch(&mut self, dwords: u32, run: impl FnOnce(&mut Cp)) {
        let t0 = Instant::now();
        self.seg_start = Some(t0);
        let waited = self.seg_end.map_or(0.0, |e| (t0 - e).as_secs_f64() * 1000.0);
        let pending0 = self.backend.as_ref().map_or(0, |b| b.gpu_pending());
        let (draws0, frame0) = (self.draws, self.frames);
        run(self);
        if let Some(s) = self.seg_start.take() {
            self.busy += s.elapsed();
        }
        if timeline_frames().is_some_and(|r| r.contains(&self.frames)) {
            tracing::info!(
                "[gpu] timeline: waited {:.2} ms (GPU {} batches behind), segment {} dwords, {} draws, {:.2} ms{}",
                waited,
                pending0,
                dwords,
                self.draws - draws0,
                t0.elapsed().as_secs_f64() * 1000.0,
                if self.frames != frame0 { " (swap)" } else { "" }
            );
        }
        self.seg_end = Some(Instant::now());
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
            let left = r.dist(start, r.end);
            self.execute_packet(host, r);
            let used = r.dist(start, r.pos);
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
                if (packet >> 15) & 1 != 0 {
                    for _ in 0..count {
                        let v = r.read();
                        self.write_register(host, base, v);
                    }
                } else {
                    self.set_registers(host, r, base, count);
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
                if packet & 1 != 0 {
                    // ITC_TRACE_PREDICATION=frame: every predicated packet of that frame.
                    static TRACE: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
                    if *TRACE.get_or_init(|| std::env::var("ITC_TRACE_PREDICATION").ok().and_then(|v| v.parse().ok())) == Some(self.frames + 1) {
                        tracing::info!(
                            "[gpu] predicated opcode {opcode:#x} ({count} dwords) mask {:016x} select {:016x}: {}",
                            self.bin_mask,
                            self.bin_select,
                            if self.bin_mask & self.bin_select == 0 { "skipped" } else { "run" }
                        );
                    }
                }
                if packet & 1 != 0 && self.bin_mask & self.bin_select == 0 {
                    self.predicated_skips += 1;
                    r.skip(count);
                    return;
                }
                match slow_packet_ms() {
                    Some(ms) => {
                        let t0 = Instant::now();
                        self.execute_type3(host, r, opcode, count);
                        let e = t0.elapsed();
                        if e.as_secs_f64() * 1000.0 >= ms {
                            tracing::info!("[gpu] slow packet: opcode {opcode:#x} ({count} dwords) took {:.2} ms in frame {}", e.as_secs_f64() * 1000.0, self.frames + 1);
                        }
                    }
                    None => self.execute_type3(host, r, opcode, count),
                }
            }
        }
    }

    fn interrupt(&mut self, host: &mut dyn Host, processors: u32) {
        self.sync();
        for cpu in 0..6 {
            if processors & (1 << cpu) != 0 {
                host.interrupt(1, cpu);
            }
        }
    }

    /// Waits until a register or memory (`info`) compares with `reference`.
    fn wait(&mut self, info: u32, poll: u32, reference: u32, mask: u32) {
        let start = Instant::now();
        let mut reported = false;
        let mut kicked = false;
        loop {
            let v = if info & 0x10 != 0 { Self::load_mem(poll) } else { self.regs[poll as usize % REGISTER_COUNT] };
            if compare(info, v & mask, reference) {
                break;
            }
            if !kicked {
                // The value may be a fence in work not yet submitted.
                kicked = true;
                self.kick();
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
            if let Some(b) = self.backend.as_mut() {
                b.serve_requests();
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
        self.waited += start.elapsed();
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
                self.wait(info, poll, reference, mask);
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
                let v = self.regs[index as usize % REGISTER_COUNT];
                self.fence_store(addr, &[v]);
            }
            op::MEM_WRITE => {
                let addr = r.read();
                let values: Vec<u32> = (1..count).map(|_| r.read()).collect();
                self.fence_store(addr, &values);
            }
            op::COND_WRITE => {
                let (info, poll, reference, mask, waddr, data) = (r.read(), r.read(), r.read(), r.read(), r.read(), r.read());
                r.skip(count - 6);
                if info & 0x10 != 0 {
                    self.sync(); // the polled memory may be a GPU fence
                }
                let v = if info & 0x10 != 0 { Self::load_mem(poll) } else { self.regs[poll as usize % REGISTER_COUNT] };
                if compare(info, v & mask, reference) {
                    if info & 0x100 != 0 {
                        self.fence_store(waddr, &[data]);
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
                self.fence_store(addr, &[v]);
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
                self.interrupt(host, mask);
            }
            op::XE_SWAP => {
                r.read(); // 'SWAP'
                let (front, width, height) = (r.read(), r.read(), r.read());
                r.skip(count - 4);
                self.swap(host, front, width, height);
            }
            op::DRAW_INDX | op::DRAW_INDX_2 => {
                // Short packets (the usual) without an allocation.
                let mut small = [0u32; 16];
                let long: Vec<u32>;
                let all: &[u32] = if count as usize <= small.len() {
                    for w in &mut small[..count as usize] {
                        *w = r.read();
                    }
                    &small[..count as usize]
                } else {
                    long = (0..count).map(|_| r.read()).collect();
                    &long
                };
                // DRAW_INDX starts with the viz query.
                let words = if opcode == op::DRAW_INDX { all.get(1..).unwrap_or(&[]) } else { all };
                let Some((&initiator, words)) = words.split_first() else {
                    return;
                };
                self.write_register(host, regs::VGT_DRAW_INITIATOR, initiator);
                let packet = draw::decode_packet(initiator, words);
                if let Some(c) = &mut self.check {
                    c.draws.push(Seen { offset: self.regs[regs::VGT_INDX_OFFSET as usize], packet: packet.clone(), regs: c.every.then(|| self.regs.clone()) });
                }
                self.draw(packet);
            }
            // Not the Xenos's: draws recorded by the D3D hooks (unknown
            // opcodes when that is off).
            direct::OPCODE if direct::mode() != direct::Mode::Off => {
                let pos = r.read();
                r.skip(count - 1);
                self.host_draw(host, pos);
            }
            direct::OPCODE_BEGIN if direct::mode() != direct::Mode::Off => {
                let every = r.read() != 0;
                r.skip(count - 1);
                self.check = Some(Box::new(Check { regs: self.regs.clone(), vs: self.shaders.vs, ps: self.shaders.ps, draws: Vec::new(), every }));
            }
            op::IM_LOAD => {
                let (addr_type, start_size) = (r.read(), r.read());
                r.skip(count - 2);
                let p = physical(addr_type & !3);
                let src = physical_to_guest(p);
                let size = start_size & 0xFFFF;
                self.shaders.load_from_memory(addr_type & 3, src, p, size);
            }
            op::IM_LOAD_IMMEDIATE => {
                let (ty, start_size) = (r.read(), r.read());
                let size = (start_size & 0xFFFF).min(count.saturating_sub(2));
                let mut words = std::mem::take(&mut self.im_words);
                words.clear();
                words.extend((0..size).map(|_| r.read()));
                r.skip(count.saturating_sub(2 + size));
                self.shaders.load_words(ty & 3, &words);
                self.im_words = words;
            }
            op::SET_CONSTANT => {
                let offset_type = r.read();
                let base = constant_base(offset_type);
                self.set_registers(host, r, base, count - 1);
            }
            op::SET_CONSTANT2 | op::SET_SHADER_CONSTANTS => {
                let index = r.read() & 0xFFFF;
                self.set_registers(host, r, index, count - 1);
            }
            op::LOAD_ALU_CONSTANT => {
                let (addr, offset_type, dwords) = (r.read() & 0x3FFF_FFFF, r.read(), r.read());
                r.skip(count - 3);
                let base = constant_base(offset_type);
                let src = physical_to_guest(physical(addr));
                if Self::constant_range(base, dwords) {
                    let words = unsafe { crate::memory::slice(src, dwords as usize * 4) };
                    for (d, w) in self.regs[base as usize..][..dwords as usize].iter_mut().zip(words.chunks_exact(4)) {
                        *d = u32::from_be_bytes([w[0], w[1], w[2], w[3]]);
                    }
                    self.bump_consts(base, base + dwords);
                } else {
                    for i in 0..dwords {
                        let v = unsafe { crate::memory::ld32(src + i * 4) };
                        self.write_register(host, base + i, v);
                    }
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
            op::ME_INIT | op::NOP | op::INVALIDATE_STATE | op::CONTEXT_UPDATE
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

    /// `n` dwords from the packet into registers from `base`.
    fn set_registers(&mut self, host: &mut dyn Host, r: &mut Reader, base: u32, n: u32) {
        if Self::constant_range(base, n) {
            r.read_into(&mut self.regs[base as usize..][..n as usize]);
            self.bump_consts(base, base + n);
            return;
        }
        for i in 0..n {
            let v = r.read();
            self.write_register(host, base + i, v);
        }
    }

    /// A record (`d3d::direct`): registers, shaders and draws, without PM4.
    fn host_draw(&mut self, host: &mut dyn Host, pos: u32) {
        let rec = direct::record(pos);
        if let Some(c) = self.check.take() {
            let c = *c;
            // Applied to the state before D3D's own flush instead.
            let after = std::mem::replace(&mut self.regs, c.regs);
            let bound = (self.shaders.vs, self.shaders.ps);
            (self.shaders.vs, self.shaders.ps) = (c.vs, c.ps);
            let mut draws = Vec::new();
            self.apply(host, rec, Some((&mut draws, c.every)));
            let ours = std::mem::replace(&mut self.regs, after);
            let ours_bound = (std::mem::replace(&mut self.shaders.vs, bound.0).map(|m| m.hash), std::mem::replace(&mut self.shaders.ps, bound.1).map(|m| m.hash));
            self.compare(rec[1], &ours, ours_bound, &draws, &c.draws);
        } else {
            self.apply(host, rec, None);
        }
        direct::done(pos, rec.len());
    }

    /// A record's parts; `seen` (check mode): the draws go there, with the
    /// registers at each if asked for, and nowhere else.
    fn apply(&mut self, host: &mut dyn Host, rec: &[u32], mut seen: Option<(&mut Vec<Seen>, bool)>) {
        let mut at = direct::HEADER;
        while at < rec.len() {
            let (n, base) = (rec[at] >> 16, rec[at] & 0xFFFF);
            let words = &rec[at + 1..][..n as usize];
            match base {
                direct::LOAD => {
                    let p = physical(words[1]);
                    self.shaders.load_from_memory(words[0], physical_to_guest(p), p, words[2]);
                }
                direct::LOAD_WORDS => self.shaders.load_words(0, words),
                direct::LOAD_WORDS_PS => self.shaders.load_words(1, words),
                direct::DRAW_PART => {
                    self.regs[regs::VGT_INDX_OFFSET as usize] = words[0];
                    self.regs[regs::VGT_DRAW_INITIATOR as usize] = words[1];
                    let packet = draw::decode_packet(words[1], &words[2..]);
                    if let Some((draws, every)) = &mut seen {
                        draws.push(Seen { offset: words[0], packet, regs: every.then(|| self.regs.clone()) });
                    } else if self.bin_mask & self.bin_select != 0 {
                        // The draw packet is predicated (tiled passes); the state isn't.
                        self.draw(packet);
                    }
                }
                direct::FENCE_PART => {
                    for f in words.chunks_exact(2) {
                        self.fence_store(f[0], &[f[1]]);
                    }
                }
                direct::SWAP_PART => self.swap(host, words[0], words[1], words[2]),
                direct::STORE_PART => {
                    self.sync();
                    for f in words.chunks_exact(2) {
                        tiling::gpu_store(physical_to_guest(physical(f[0] & !3)), f[0] & 3, f[1]);
                    }
                }
                // Memory (0x10) equal (3).
                direct::WAIT_PART => self.wait(0x13, words[0], words[1], !0),
                direct::INTERRUPT_PART => self.interrupt(host, words[0]),
                _ => {
                    self.regs[base as usize..][..n as usize].copy_from_slice(words);
                    self.bump_consts(base, base + n);
                }
            }
            at += 1 + n as usize;
        }
    }

    /// Check mode: what the record gives against what D3D's commands did.
    /// `vertices`: dwords at fetch constant 0 that each has its own of.
    fn compare(&mut self, vertices: u32, ours: &[u32], bound: (Option<u64>, Option<u64>), draws: &[Seen], theirs: &[Seen]) {
        self.checked.0 += 1;
        // Not draw state: what D3D's segment kick-off and flush packets write
        // (COHER_*, the event and draw initiators, 01C4), and the index
        // offset, compared per draw below.
        const OTHER: [usize; 7] = [0x1C4, 0xA2F, 0xA30, 0xA31, 0x2102, 0x21F9, 0x21FC];
        const VERTICES: usize = 0x4800;
        let same_vertices = |a: u32, b: u32| {
            let words = |v: u32| unsafe { crate::memory::slice(physical_to_guest(physical(v & !3)), vertices as usize * 4) };
            vertices != 0 && a & 3 == b & 3 && words(a) == words(b)
        };
        let registers = |a: &[u32], b: &[u32], what: &str| -> Vec<String> {
            (0..0x5000)
                .filter(|&i| a[i] != b[i] && !OTHER.contains(&i) && !(i == VERTICES && same_vertices(a[i], b[i])))
                .take(8)
                .map(|i| format!("{what}{i:04X}: {:08X} vs {:08X}", a[i], b[i]))
                .collect()
        };
        let mut diff = registers(ours, &self.regs, "");
        let bound_now = (self.shaders.vs.map(|m| m.hash), self.shaders.ps.map(|m| m.hash));
        if bound != bound_now {
            diff.push(format!("shaders {bound:016X?} vs {bound_now:016X?}"));
        }
        let same = |(a, b): (&Seen, &Seen)| a.offset == b.offset && a.packet.initiator == b.packet.initiator && a.packet.indices == b.packet.indices;
        if draws.len() != theirs.len() || !draws.iter().zip(theirs).all(same) {
            let list = |d: &[Seen]| d.iter().map(|s| format!("{}+{:?}", s.offset, s.packet)).collect::<Vec<_>>();
            diff.push(format!("draws {:?} vs {:?}", list(draws), list(theirs)));
        }
        for (a, b) in draws.iter().zip(theirs) {
            if let (Some(a), Some(b)) = (&a.regs, &b.regs) {
                self.checked_at += 1;
                diff.extend(registers(a, b, "at the draw "));
            }
        }
        if !diff.is_empty() {
            self.checked.1 += 1;
            if self.checked.1 <= 20 {
                tracing::warn!("[gpu] direct draw differs (frame {}): {}", self.frames + 1, diff.join(", "));
            }
        }
        if self.checked.0.is_power_of_two() && self.checked.0 >= 1024 {
            tracing::info!("[gpu] direct draws checked: {} (clears' and resolves' rectangles: {}), {} differ", self.checked.0, self.checked_at, self.checked.1);
        }
    }

    fn draw(&mut self, packet: DrawPacket) {
        let mode = self.regs[reg::RB_MODECONTROL as usize] & 7;
        self.log_draw(mode, &packet);
        if mode == regs::edram_mode::COPY {
            self.resolves += 1;
            let handled = match self.backend.as_mut() {
                Some(b) => b.resolve(&self.regs),
                None => false,
            };
            if !handled {
                self.resolve_cpu();
            }
            return;
        }
        self.draws += 1;
        self.draws_this_frame += 1;
        if mode != regs::edram_mode::COLOR_DEPTH && mode != regs::edram_mode::DEPTH {
            return;
        }
        if let Some(b) = self.backend.as_mut() {
            if b.draw(&self.regs, self.const_gens, &self.shaders, &packet) {
                self.draws_drawn += 1;
            }
        }
    }

    /// `ITC_LOG_DRAWS=[frame:]N`: the state of the first N draws and
    /// resolves (from presented frame `frame` on).
    fn log_draw(&mut self, mode: u32, packet: &DrawPacket) {
        static LIMIT: std::sync::OnceLock<(u64, u32)> = std::sync::OnceLock::new();
        let (from, limit) = *LIMIT.get_or_init(|| {
            let v = std::env::var("ITC_LOG_DRAWS").unwrap_or_default();
            match v.split_once(':') {
                Some((f, n)) => (f.trim().parse().unwrap_or(0), n.trim().parse().unwrap_or(0)),
                None => (0, v.trim().parse().unwrap_or(0)),
            }
        });
        if self.draws_logged >= limit || self.frames < from {
            return;
        }
        self.draws_logged += 1;
        let g = |r: u32| self.regs[r as usize];
        let fv = |r: u32| f32::from_bits(self.regs[r as usize]);
        let (a, e, sz) = regs::vertex_fetch(&self.regs, 0);
        let vf0: Vec<String> = if a != 0 {
            let gaddr = physical_to_guest(physical(a));
            (0..(sz / 4).min(16)).map(|i| format!("{:.3}", f32::from_bits(tiling::gpu_load(gaddr + i * 4, e)))).collect()
        } else {
            Vec::new()
        };
        tracing::info!(
            "[gpu] draw-log {} frame {}: mode {mode} {:?} vs {:016x} ps {:016x} surface {:08X} color {:08X} {:08X} {:08X} {:08X} depth {:08X} \
             win_off {:08X} win_sc {:08X}-{:08X} scr_sc {:08X}-{:08X} vport x {}*{} y {}*{} z {}*{} vte {:08X} sc_mode {:08X} vtx_cntl {:08X} \
             blend {:08X} colorctl {:08X} mask {:08X} depthctl {:08X} stencil {:08X} prog {:08X} misc {:08X} \
             copy {:08X} dest {:08X} pitch {:08X} info {:08X} clear {:08X}/{:08X} dclear {:08X} vf0 {a:08X} e{e} {sz}B [{}] c0 {:?} psc0 {:?} fetch0 {:08X?}",
            self.draws_logged,
            self.frames,
            packet,
            self.shaders.vs.as_ref().map_or(0, |m| m.hash),
            self.shaders.ps.as_ref().map_or(0, |m| m.hash),
            g(regs::RB_SURFACE_INFO),
            g(regs::RB_COLOR_INFO),
            g(regs::RB_COLOR1_INFO),
            g(regs::RB_COLOR2_INFO),
            g(regs::RB_COLOR3_INFO),
            g(regs::RB_DEPTH_INFO),
            g(regs::PA_SC_WINDOW_OFFSET),
            g(regs::PA_SC_WINDOW_SCISSOR_TL),
            g(regs::PA_SC_WINDOW_SCISSOR_BR),
            g(regs::PA_SC_SCREEN_SCISSOR_TL),
            g(regs::PA_SC_SCREEN_SCISSOR_BR),
            fv(regs::PA_CL_VPORT_XSCALE),
            fv(regs::PA_CL_VPORT_XOFFSET),
            fv(regs::PA_CL_VPORT_YSCALE),
            fv(regs::PA_CL_VPORT_YOFFSET),
            fv(regs::PA_CL_VPORT_ZSCALE),
            fv(regs::PA_CL_VPORT_ZOFFSET),
            g(regs::PA_CL_VTE_CNTL),
            g(regs::PA_SU_SC_MODE_CNTL),
            g(regs::PA_SU_VTX_CNTL),
            g(regs::RB_BLENDCONTROL0),
            g(regs::RB_COLORCONTROL),
            g(regs::RB_COLOR_MASK),
            g(regs::RB_DEPTHCONTROL),
            g(regs::RB_STENCILREFMASK),
            g(regs::SQ_PROGRAM_CNTL),
            g(regs::SQ_CONTEXT_MISC),
            g(regs::RB_COPY_CONTROL),
            g(regs::RB_COPY_DEST_BASE),
            g(regs::RB_COPY_DEST_PITCH),
            g(regs::RB_COPY_DEST_INFO),
            g(regs::RB_COLOR_CLEAR),
            g(regs::RB_COLOR_CLEAR_LO),
            g(regs::RB_DEPTH_CLEAR),
            vf0.join(" "),
            [fv(0x4000), fv(0x4001), fv(0x4002), fv(0x4003)],
            [fv(0x4400), fv(0x4401), fv(0x4402), fv(0x4403)],
            &self.regs[0x4800..0x4806],
        );
    }

    /// A resolve without a renderer: EDRAM (whose only content is the
    /// last clear) to the destination, then the clear if enabled.
    fn resolve_cpu(&mut self) {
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
        let t0 = Instant::now();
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
        let mut shown = None;
        if let Some(b) = self.backend.as_mut() {
            let p = physical(base);
            shown = b.present(&FrontBuffer { base: p, width: w, height: h, pitch, tiled, endian }).map(Presented::Gpu);
            if shown.is_none() {
                b.make_visible(p, p + pitch * ((h + 31) & !31) * 4);
                b.flush();
            }
            let t1 = Instant::now();
            b.end_frame(self.frames);
            if slow_packet_ms().is_some_and(|ms| t0.elapsed().as_secs_f64() * 1000.0 >= ms) {
                tracing::info!("[gpu] slow swap: flush {:.2} ms, end_frame {:.2} ms", (t1 - t0).as_secs_f64() * 1000.0, t1.elapsed().as_secs_f64() * 1000.0);
            }
        }
        if format != 6 && self.frames <= 3 {
            tracing::warn!("[gpu] front buffer format {format} (expected k_8_8_8_8): shown as 32 bpp");
        }
        let shown = shown.unwrap_or_else(|| {
            let argb = tiling::untile_32bpp(physical_to_guest(physical(base)), w, h, pitch, tiled, endian);
            Presented::Ready(Frame { width: w, height: h, argb })
        });
        let now = Instant::now();
        if let Some(s) = self.seg_start.replace(now) {
            self.busy += now - s;
        }
        let busy = self.busy.saturating_sub(self.waited);
        self.last_busy_ms = busy.as_secs_f64() * 1000.0;
        tracing::debug!(
            "[gpu] frame {}: {w}x{h} at {base:08X}, draws: {}, packets for other tiles: {}; cp ms: busy {:.1} wait_reg_mem {:.1}",
            self.frames,
            self.draws_this_frame,
            self.predicated_skips,
            busy.as_secs_f64() * 1000.0,
            self.waited.as_secs_f64() * 1000.0
        );
        self.busy = Duration::ZERO;
        self.waited = Duration::ZERO;
        self.draws_this_frame = 0;
        self.predicated_skips = 0;
        let t2 = Instant::now();
        host.swap(shown);
        if slow_packet_ms().is_some_and(|ms| t2.elapsed().as_secs_f64() * 1000.0 >= ms) {
            tracing::info!("[gpu] slow swap: present {:.2} ms", t2.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

/// ITC_CP_SLOW=ms: logs type-3 packets that take at least that long.
fn slow_packet_ms() -> Option<f64> {
    static F: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var("ITC_CP_SLOW").ok().and_then(|v| v.parse().ok()))
}

/// ITC_CP_TIMELINE=first[-last]: every ring segment of those frames (three
/// from `first` without a last), with its draws and time.
fn timeline_frames() -> Option<std::ops::RangeInclusive<u64>> {
    static F: std::sync::OnceLock<Option<std::ops::RangeInclusive<u64>>> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let v = std::env::var("ITC_CP_TIMELINE").ok()?;
        let (a, b) = v.split_once('-').unwrap_or((&v, ""));
        let a: u64 = a.parse().ok()?;
        Some(a..=b.parse().unwrap_or(a + 2))
    })
    .clone()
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
