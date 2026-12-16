//! D3D's commands straight to the renderer (docs/plans/d3d-mirror.md "Draws
//! without PM4").
//!
//! The hooks on the four draw calls do D3D's flush themselves: the changed
//! registers of the device's shadow, the shaders to load and the draw go into
//! a record in host memory (`RECORDS`). Clears and resolves (`clear`), fences,
//! callbacks, waits and swaps (`submit`) are records too. A kick-off hands
//! the records so far to the command processor, which runs them
//! (`Cp::execute_records`).
//!
//! D3D still keeps its ring: it hands out vertex memory there, and kicks off
//! and waits by how full it is. Nothing reads the commands in it. Each record
//! moves D3D's pointer on a little (`advance`), so that a kick-off always has
//! something to hand over.
//!
//! Not covered, so not drawn (`lost`): draws while D3D records a command
//! buffer and in passes of more than one tile (`tiling` makes them one).

use crate::memory::{host, ld8, ld32, ld64, st8, st32, st64};
use abi::PpcContext;
use std::cell::UnsafeCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

/// The guest's own function behind a hook.
pub type Orig = unsafe extern "C-unwind" fn(&mut PpcContext);

/// Records, one after another, positions counting up and wrapping, in host
/// order: the length, then the parts in order: `[count << 16 | register,
/// values...]`, with "registers" for shaders, draws and the rest.
const WORDS: usize = 1 << 20;
pub const HEADER: usize = 1;
pub const DRAW: usize = 4;
/// A shader in guest memory: `[type, physical address, dwords]`.
pub const LOAD: u32 = 0xFFF0;
/// A vertex or pixel shader's words.
pub const LOAD_WORDS: u32 = 0xFFF1;
pub const LOAD_WORDS_PS: u32 = 0xFFF2;
/// A draw (`DRAW` dwords): VGT_INDX_OFFSET, initiator, index base and size.
pub const DRAW_PART: u32 = 0xFFF3;
/// What the CPU reads once the work before is done: [address, value]s.
pub const FENCE_PART: u32 = 0xFFF4;
/// A swap: the front buffer, its width and height.
pub const SWAP_PART: u32 = 0xFFF5;
/// Memory the CPU reads, written with the GPU idle: [address, value]s.
pub const STORE_PART: u32 = 0xFFF6;
/// Wait until memory has a value: address, value.
pub const WAIT_PART: u32 = 0xFFF7;
/// Interrupt the processors of a mask (D3D's callbacks).
pub const INTERRUPT_PART: u32 = 0xFFF8;
/// The longest record: every register D3D keeps a shadow of, a vertex
/// shader, and the most pieces a draw is split into.
const MAX_RECORD: usize = 0x3000;
const MAX_SHADER: u32 = 0x1800;
const MAX_DRAWS: usize = 256;

struct Records {
    words: Box<[UnsafeCell<u32>]>,
    write: AtomicU32,
    read: AtomicU32,
}
// One producer at a time (`Producer`), one consumer (the CP thread).
unsafe impl Sync for Records {}

fn records() -> &'static Records {
    static R: OnceLock<Records> = OnceLock::new();
    R.get_or_init(|| Records {
        words: (0..WORDS).map(|_| UnsafeCell::new(0)).collect(),
        write: AtomicU32::new(0),
        read: AtomicU32::new(0),
    })
}

/// D3D's device belongs to one thread at a time, so this never waits in
/// practice; it makes a second drawing thread safe, not just unlikely.
///
/// The same thread may take it again: a kick-off before a draw sets a fence.
struct Producer {
    again: bool,
}
/// The thread that has it (an address of its own), or 0.
static PRODUCER: AtomicUsize = AtomicUsize::new(0);
impl Producer {
    fn lock() -> Producer {
        thread_local!(static ME: u8 = const { 0 });
        let me = ME.with(|m| std::ptr::from_ref(m) as usize);
        if PRODUCER.load(Relaxed) == me {
            return Producer { again: true };
        }
        while PRODUCER.compare_exchange_weak(0, me, Acquire, Relaxed).is_err() {
            std::thread::yield_now();
        }
        Producer { again: false }
    }
}
impl Drop for Producer {
    fn drop(&mut self) {
        if !self.again {
            PRODUCER.store(0, Release);
        }
    }
}

/// A record is being written: another can't start (its space isn't known).
static WRITING: AtomicBool = AtomicBool::new(false);

/// A record apart from the draws, a few dwords. Never while another is being
/// written: what can kick off comes before a record is started.
pub(super) fn small_record(f: impl FnOnce(&mut Writer)) {
    let _one = Producer::lock();
    assert!(!WRITING.load(Relaxed), "a record inside another");
    let pos = fit(records().write.load(Relaxed));
    let mut w = Writer::new(pos);
    f(&mut w);
    w.publish(pos);
}

/// Where a record of up to `MAX_RECORD` at `pos` starts: records don't wrap.
fn fit(pos: u32) -> u32 {
    let at = pos as usize % WORDS;
    if at + MAX_RECORD > WORDS { pos.wrapping_add((WORDS - at) as u32) } else { pos }
}

/// Whether there might be no room for the next records.
fn full(write: u32, read: u32) -> bool {
    write.wrapping_sub(read) as usize + 2 * MAX_RECORD > WORDS
}

/// A swap to the front buffer of a texture fetch constant.
pub fn swap_record(mut fetch: [u32; 6], width: u32, height: u32) -> Vec<u32> {
    // Dword 1's base address (bits 12-31) made physical.
    let front = crate::memory::physical(fetch[1] & 0xFFFF_F000);
    fetch[1] = fetch[1] & 0xFFF | front;
    let mut r = vec![0, 6 << 16 | 0x4800];
    r.extend(fetch);
    r.extend([3 << 16 | SWAP_PART, front, width, height]);
    r[0] = r.len() as u32;
    r
}

/// The record at `pos`; `done` gives its space back.
fn record(pos: u32) -> &'static [u32] {
    let r = records();
    let p = r.words[pos as usize % WORDS].get();
    unsafe { std::slice::from_raw_parts(p, *p as usize) }
}

pub fn done(pos: u32, len: usize) {
    records().read.store(pos.wrapping_add(len as u32), Release);
}

/// Records up to here are the command processor's: D3D kicked them off.
static HANDED: AtomicU32 = AtomicU32::new(0);

pub(super) fn hand_over() {
    let _one = Producer::lock();
    HANDED.store(records().write.load(Relaxed), Release);
}

/// How far records were handed over.
pub fn handed() -> u32 {
    HANDED.load(Acquire)
}

/// How far records were executed.
pub fn read_to() -> u32 {
    records().read.load(Relaxed)
}

/// The next record handed over: its position and words.
pub fn next() -> Option<(u32, &'static [u32])> {
    let pos = records().read.load(Relaxed);
    if pos == handed() {
        return None;
    }
    let pos = fit(pos);
    Some((pos, record(pos)))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Call {
    /// D3DDevice_DrawVertices(device, primitive, start, count)
    Vertices,
    /// D3DDevice_DrawIndexedVertices(device, primitive, base vertex, start, count)
    Indexed,
    /// D3DDevice_BeginVertices(device, primitive, count, stride) -> vertices
    Begin,
    /// D3DDevice_BeginIndexedVertices(device, primitive, base vertex, vertices,
    ///   indices, index format, stride, indices*; vertices*) -> HRESULT
    BeginIndexed,
}

static DIRECT: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Draws, clears, resolves and clips not covered.
static LOST: AtomicU64 = AtomicU64::new(0);
static STATE_WORDS: AtomicU64 = AtomicU64::new(0);
static LOADS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static KICKS: AtomicU64 = AtomicU64::new(0);
static WRAPS: AtomicU64 = AtomicU64::new(0);
/// Clears, resolves and clips.
pub(super) static RECTANGLES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Every swap.
pub fn end_frame(frame: u64) {
    if frame % 1024 != 0 {
        return;
    }
    let per = |a: &AtomicU64| a.swap(0, Relaxed) as f64 / 1024.0;
    tracing::debug!(
        "[d3d] per frame to {frame}: DrawVertices {:.1}, DrawIndexedVertices {:.1}, BeginVertices {:.1}, BeginIndexedVertices {:.1}, clears {:.1}, resolves {:.1}, clips {:.1}; {:.0} dwords, shaders {:.0} loaded {:.0} inline, {:.1} kicks, ring started over early {:.2}, lost {:.1}",
        per(&DIRECT[0]),
        per(&DIRECT[1]),
        per(&DIRECT[2]),
        per(&DIRECT[3]),
        per(&RECTANGLES[0]),
        per(&RECTANGLES[1]),
        per(&RECTANGLES[2]),
        per(&STATE_WORDS),
        per(&LOADS[0]),
        per(&LOADS[1]),
        per(&KICKS),
        per(&WRAPS),
        per(&LOST),
    );
}

/// Device fields (from 825BE708, 825BD8F0, 822AED18).
pub(super) mod dev {
    /// Dirty masks: vertex and pixel constants, then three of registers.
    pub const DIRTY: [u32; 5] = [0, 8, 0x10, 0x18, 0x20];
    pub const RING_PTR: u32 = 0x28;
    pub const RING_KICK: u32 = 0x30;
    pub const FETCH: u32 = 0x400;
    pub const VS_CONSTANTS: u32 = 0x700;
    pub const PS_CONSTANTS: u32 = 0x1700;
    pub const BOOLS: u32 = 0x2700;
    pub const CLIP_PLANES: u32 = 0x27A0;
    pub const REGS_2000: u32 = 0x2800;
    pub const REG_2007: u32 = 0x281C;
    pub const REGS_2100: u32 = 0x284C;
    pub const REGS_2180: u32 = 0x28A0;
    pub const SQ_CONTEXT_MISC: u32 = 0x28A4;
    pub const REG_2182: u32 = 0x28A8;
    pub const REGS_2200: u32 = 0x28B4;
    pub const HI_CONTROL: u32 = 0x28C0;
    pub const REG_2208: u32 = 0x28D4;
    pub const REGS_2280: u32 = 0x28E4;
    pub const REGS_2300: u32 = 0x2938;
    pub const REGS_2380: u32 = 0x29D0;
    /// Points at the last fence the GPU has passed.
    pub const FENCE_DONE: u32 = 0x2A10;
    /// The current segment's fence; 0 while recording.
    pub const FENCE: u32 = 0x2A1C;
    pub const FLAGS: u32 = 0x2A38;
    pub const FLAGS_1: u32 = 0x2A39;
    pub const FLAGS_2: u32 = 0x2A3A;
    pub const FLAGS_3: u32 = 0x2A3B;
    pub const DECLARATION: u32 = 0x2D20;
    /// The stream strides (16 bytes) the loaded vertex shader is for, and
    /// those set now.
    pub const STRIDES_LOADED: u32 = 0x2D30;
    pub const BOOLS_SEEN: u32 = 0x2D40;
    pub const INDICES: u32 = 0x2F94;
    pub const STRIDES: u32 = 0x2FF0;
    /// The ring's memory, and how far allocations (vertices) got from its
    /// start while the commands are still near its end.
    pub const RING_START: u32 = 0x34C0;
    pub const RING_END: u32 = 0x34C4;
    pub const RING_WRAPPED: u32 = 0x34D4;
    pub const PIXEL_SHADER: u32 = 0x3090;
    pub const VERTEX_SHADER: u32 = 0x3094;
    /// The surfaces set, and those of the tiled pass.
    pub const SURFACES: u32 = 0x2F98;
    pub const TILED_SURFACES: u32 = 0x30B4;
    pub const TILES: u32 = 0x30C8;
    /// Each tile's part of RB_HICONTROL.
    pub const TILE_HI_CONTROL: u32 = 0x3234;
    /// The worker queue's commands; 0 when segments go straight to the GPU.
    pub const QUEUE: u32 = 0x32A0;
    /// EndVertices puts the ring there; the memory handed out.
    pub const END_PTR: u32 = 0x3324;
    pub const END_VERTICES: u32 = 0x3328;
    pub const END_INDICES: u32 = 0x332C;
    pub const END_SIZES: u32 = 0x3330;
}

/// CDevice::KickOff(device) -> ring pointer.
const KICK_OFF: u32 = 0x8229_EF48;
/// CDevice::StartNewSegment(device, dwords), after a kick-off.
const NEW_SEGMENT: u32 = 0x8229_EC00;
/// CDevice::BeginRingAlloc(device, dwords, alignment) -> memory or 0.
pub(super) const RING_ALLOC: u32 = 0x8229_E308;
/// PatchVertexShaderToMatchVertexDeclaration(shader, microcode, declaration, strides).
const PATCH_SHADER: u32 = 0x822A_E340;
/// Matches a vertex shader's outputs to the pixel shader's inputs
/// (-, vertex program, microcode, program control*, pixel program).
const PATCH_OUTPUTS: u32 = 0x822A_EAA0;
/// Two looks at the depth state for RB_HICONTROL.
const HI_CONTROL_BIT: u32 = 0x822A_DA98;
const HI_FLUSH_NEEDED: u32 = 0x822A_DA28;
/// The last vertex declaration id given out.
const DECLARATION_ID: u32 = 0x8295_37F0;
/// Where D3D splits a draw of more than 65,535: per primitive type, the
/// vertices a piece must be a multiple of and those two pieces share.
const SPLITS: u32 = 0x8200_0950;

/// Bits of the third dirty mask that the shader flush handles.
const SHADER_BITS: u64 = 0xF << 49;
/// Dwords recorded since a kick after which the GPU gets the work: records
/// fill D3D's ring far slower than its own packets did, and it kicks by that.
const KICK_DWORDS: u32 = 2048;
/// Bytes allocated past the ring's end after which the commands follow. They
/// get there so slowly now that allocations could catch up with
/// the last position the GPU reported, and D3D would wait for it forever.
const WRAPPED: u32 = 0x2_0000;

/// Runs of set bits, MSB first: (first bit, length).
pub fn runs(mut mask: u64) -> impl Iterator<Item = (u32, u32)> {
    let mut pos = 0;
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let lead = mask.leading_zeros();
        mask <<= lead;
        let n = (!mask).leading_zeros();
        let first = pos + lead;
        mask = mask.checked_shl(n).unwrap_or(0);
        pos = first + n;
        Some((first, n))
    })
}

/// The top `n` bits of `m << shift`.
fn top(m: u64, shift: u32, n: u32) -> u64 {
    (m << shift) & !(u64::MAX >> n)
}

/// The guest address's GPU address, as D3D works it out.
pub(super) fn gpu_address(a: u32) -> u32 {
    (((a >> 20) + 0x200) & 0x1000).wrapping_add(a & 0x1FFF_FFFF)
}

/// The pieces (start, count) of a draw, `split` the primitive's entry in `SPLITS`.
fn pieces(mut start: u32, mut count: u32, (multiple, shared): (u32, u32)) -> Vec<(u32, u32)> {
    let mut out = Vec::with_capacity(1);
    while count > 0xFFFF && multiple != 0 && out.len() + 1 < MAX_DRAWS {
        let n = (0xFFFF / multiple & !1) * multiple;
        out.push((start, n));
        if count == n {
            return out;
        }
        count = shared + (count - n);
        start = start.wrapping_add(n.wrapping_sub(shared));
    }
    out.push((start, count));
    out
}

pub(super) struct Writer {
    p: *mut u32,
    n: usize,
}
impl Drop for Writer {
    fn drop(&mut self) {
        WRITING.store(false, Relaxed);
    }
}
impl Writer {
    fn new(pos: u32) -> Writer {
        WRITING.store(true, Relaxed);
        Writer { p: records().words[pos as usize % WORDS].get(), n: HEADER }
    }
    /// Registers from `reg`.
    pub fn reg(&mut self, reg: u32, values: &[u32]) {
        self.push((values.len() as u32) << 16 | reg);
        for &v in values {
            self.push(v);
        }
    }
    /// Parts as they are.
    pub fn parts(&mut self, words: &[u32]) {
        for &v in words {
            self.push(v);
        }
    }
    /// A shader of D3D's own: `(address, dwords)`.
    pub fn shader(&mut self, part: u32, (a, words): (u32, u32)) {
        self.push(words << 16 | part);
        self.guest(a, words);
    }
    pub fn draw(&mut self, d: [u32; DRAW]) {
        self.reg(DRAW_PART, &d);
    }
    /// The header; then the record is the CP's.
    fn publish(self, pos: u32) {
        let len = self.n;
        unsafe { *self.p = len as u32 };
        STATE_WORDS.fetch_add(len as u64, Relaxed);
        records().write.store(pos.wrapping_add(len as u32), Release);
    }
    fn push(&mut self, v: u32) {
        debug_assert!(self.n < MAX_RECORD);
        unsafe { *self.p.add(self.n) = v };
        self.n += 1;
    }
    /// `words` dwords of guest memory.
    fn guest(&mut self, src: u32, words: u32) {
        let from = host(src) as *const u32;
        for i in 0..words as usize {
            unsafe { *self.p.add(self.n + i) = u32::from_be(from.add(i).read_unaligned()) };
        }
        self.n += words as usize;
    }
    /// The runs of `mask`, `per` registers a bit, from `src`.
    pub fn runs(&mut self, mask: u64, reg: u32, src: u32, per: u32) {
        for (b, n) in runs(mask) {
            self.push((n * per) << 16 | (reg + b * per));
            self.guest(src + b * per * 4, n * per);
        }
    }
}

/// Calls a guest function from a hook.
pub(super) unsafe fn call(ctx: &mut PpcContext, f: u32, args: &[u32]) -> u32 {
    let lr = ctx.lr;
    for (i, a) in args.iter().enumerate() {
        ctx.r[3 + i] = *a as u64;
    }
    unsafe { abi::call_indirect(ctx, f) };
    ctx.lr = lr;
    ctx.r[3] as u32
}

/// Guest memory for the shader patching: the program control word, and the
/// microcode from 0x10 on.
fn scratch() -> u32 {
    static S: OnceLock<u32> = OnceLock::new();
    *S.get_or_init(|| crate::heap::alloc(0x10 + MAX_SHADER * 4))
}

/// D3D's SetPending_Shaders (822AED18): which shaders to load, the vertex
/// shader matched to the vertex declaration and the pixel shader, and the
/// registers that depend on both. Returns the dirty mask with those added.
unsafe fn shaders(ctx: &mut PpcContext, d: u32, pending: u64, w: &mut Writer) -> u64 {
    unsafe {
        let mut pending = pending;
        let (vs, ps, decl) = (ld32(d + dev::VERTEX_SHADER), ld32(d + dev::PIXEL_SHADER), ld32(d + dev::DECLARATION));
        let vp = vs + ld32(vs + 0x264) + 0x250;
        let pp = if ps != 0 { ps + ld32(ps + 0x4C) + 0x38 } else { 0 };
        let (mut control, mut misc) = (ld32(vp), ld32(vp + 4));
        let outputs_differ = if pp != 0 { (ld32(pp + 0x10) ^ ld32(vp + 0x10)) & 0x7_FFFF != 0 } else { ld32(vp + 0x10) & 0x1F != 0 };
        let strides = [ld64(d + dev::STRIDES), ld64(d + dev::STRIDES + 8)];
        let fence = ld32(d + dev::FENCE);

        // Either the shader in memory, patched there when nothing uses it,
        // or a patched copy of its own for this load.
        let mut copy = ld8(d + dev::FLAGS_2) & 0x80 != 0 || outputs_differ;
        let mut load = false;
        if !copy && pending & 1 << 51 != 0 {
            load = true;
            if decl != 0 && ld32(vs + 0x250) & 0x40 == 0 {
                let same = ld32(vs + 0x18) == ld32(decl + 0x30)
                    && (strides[1] ^ ld64(vs + 0x28)) & ld64(decl + 0x28) == 0
                    && (strides[0] ^ ld64(vs + 0x20)) & ld64(decl + 0x20) == 0;
                if !same {
                    let used = ld32(vs + 8);
                    if used != 0 && fence.wrapping_sub(used) < fence.wrapping_sub(ld32(ld32(d + dev::FENCE_DONE))) {
                        copy = true;
                        load = false;
                    } else {
                        call(ctx, PATCH_SHADER, &[vs, ld32(vs + 0x30), decl, d + dev::STRIDES]);
                        if ld32(decl + 0x30) == 0 {
                            let id = &*(host(DECLARATION_ID) as *const AtomicU32);
                            let next = loop {
                                let v = id.fetch_update(Relaxed, Relaxed, |v| Some(u32::from_be(v).wrapping_add(1).to_be())).unwrap();
                                let v = u32::from_be(v).wrapping_add(1);
                                if v.wrapping_add(1) >= 2 {
                                    break v;
                                }
                            };
                            st32(decl + 0x30, next);
                        }
                        st32(vs + 0x18, ld32(decl + 0x30));
                        st64(vs + 0x20, strides[0]);
                        st64(vs + 0x28, strides[1]);
                    }
                }
            }
        }
        if copy {
            let words = ld32(vs + 0x258) >> 2;
            let (s, code) = (scratch(), scratch() + 0x10);
            assert!(words <= MAX_SHADER, "a vertex shader of {words} dwords");
            std::ptr::copy_nonoverlapping(host(ld32(vs + 0x30)), host(code), words as usize * 4);
            if outputs_differ {
                st32(s, control);
                call(ctx, PATCH_OUTPUTS, &[0, vp, code, s, pp]);
                control = ld32(s);
            }
            st8(d + dev::FLAGS_2, ld8(d + dev::FLAGS_2) & 0x7F | (outputs_differ as u8) << 7);
            call(ctx, PATCH_SHADER, &[vs, code, decl, d + dev::STRIDES]);
            w.push(words << 16 | LOAD_WORDS);
            w.guest(code, words);
            LOADS[1].fetch_add(1, Relaxed);
        }
        if load {
            w.push(3 << 16 | LOAD);
            w.push(0);
            w.push(gpu_address(ld32(vs + 0x30)));
            w.push(ld32(vs + 0x258) >> 2);
            st32(vs + 8, fence);
            LOADS[0].fetch_add(1, Relaxed);
        }
        if copy || load {
            st64(d + dev::STRIDES_LOADED, strides[0]);
            st64(d + dev::STRIDES_LOADED + 8, strides[1]);
        }

        let low3 = if pp == 0 {
            pending |= 8;
            5
        } else {
            control |= ld32(pp);
            misc |= ld32(pp + 4);
            if control & 0x7000_0000 > 0x1000_0000 {
                st8(d + dev::FLAGS_2, ld8(d + dev::FLAGS_2) | 0x10);
            }
            if pending & 1 << 52 != 0 {
                w.push(3 << 16 | LOAD);
                w.push(1);
                w.push(gpu_address(ld32(ps + 0x18)));
                w.push(ld32(ps + 0x40) >> 2);
                st32(ps + 8, fence);
                LOADS[0].fetch_add(1, Relaxed);
            }
            st32(d + dev::REG_2182, ld32(pp + 0x18));
            pending |= 7 << 46 | 8;
            4
        };
        st32(d + dev::REG_2208, ld32(d + dev::REG_2208) & !7 | low3);
        st32(d + dev::REGS_2180, control);
        st32(d + dev::SQ_CONTEXT_MISC, misc);
        pending |= 3 << 47;

        if pending & 1 << 49 != 0 {
            let kills = if pp != 0 { ld32(pp) >> 27 & 1 } else { 0 };
            let hi = ld32(d + dev::HI_CONTROL) & !1 | (ld8(d + dev::FLAGS_2) as u32 >> 6 & ld32(d + dev::REGS_2200) >> 1 & 1);
            st32(d + dev::HI_CONTROL, hi);
            let bit = call(ctx, HI_CONTROL_BIT, &[d, kills]) & 1;
            let hi = hi & !2 | bit << 1;
            st32(d + dev::HI_CONTROL, hi);
            let flags = ld8(d + dev::FLAGS_1);
            if hi & 2 != 0 {
                // D3D also has the GPU flush its hierarchical Z here, which
                // the renderer doesn't have.
                st8(d + dev::FLAGS_1, flags & !4);
            } else if call(ctx, HI_FLUSH_NEEDED, &[d]) != 0 {
                st8(d + dev::FLAGS_1, flags | 4);
            }
            pending |= 0x100;
        }
        pending
    }
}

/// Whether the surfaces set are those of the tiled pass, as D3D tells.
pub(super) unsafe fn in_tile(d: u32) -> bool {
    unsafe {
        let flags = ld8(d + dev::FLAGS);
        let same = |i: u32| {
            let s = ld32(d + dev::SURFACES + 4 * i);
            s == 0 || s == ld32(d + dev::TILED_SURFACES + 4 * i)
        };
        flags & 0x10 != 0 || (flags & 0x20 != 0 && (0..5).all(same))
    }
}

/// The changed state into the record, and the dirty masks cleared.
unsafe fn flush(ctx: &mut PpcContext, d: u32, w: &mut Writer) {
    unsafe {
        let mut m = dev::DIRTY.map(|o| ld64(d + o));
        if m[2] & SHADER_BITS != 0 {
            m[2] = shaders(ctx, d, m[2], w);
        }
        w.runs(m[0], 0x4000, d + dev::VS_CONSTANTS, 16);
        w.runs(m[1], 0x4400, d + dev::PS_CONSTANTS, 16);
        if m[2] & 0x100 != 0 && ld8(d + dev::FLAGS_3) & 0x40 != 0 && in_tile(d) {
            // SetPending_HiControl (822ADC08), for the one tile.
            m[2] &= !0x100;
            w.push(1 << 16 | 0x2203);
            w.push((ld32(d + dev::TILE_HI_CONTROL) << 17 | ld32(d + dev::HI_CONTROL) & 0x1_FFFF) & !1);
        }
        if m[2] != 0 {
            w.runs(top(m[2], 52, 12), 0x2200, d + dev::REGS_2200, 1);
            let fetch = top(m[2], 20, 32);
            super::trace::fetch(ctx, d, fetch);
            w.runs(fetch, 0x4800, d + dev::FETCH, 6);
            w.runs(top(m[2], 15, 5), 0x2180, d + dev::REGS_2180, 1);
        }
        if m[3] != 0 {
            if m[3] & 2 != 0 {
                const ALL: u64 = !0 << 24;
                st64(d + dev::BOOLS_SEEN, ALL);
                w.runs(ALL, 0x4900, d + dev::BOOLS, 1);
            }
            w.runs(top(m[3], 41, 21), 0x2100, d + dev::REGS_2100, 1);
            w.runs(top(m[3], 25, 16), 0x2000, d + dev::REGS_2000, 1);
            w.runs(top(m[3], 4, 21), 0x2280, d + dev::REGS_2280, 1);
        }
        if m[4] != 0 {
            w.runs(top(m[4], 26, 38), 0x2300, d + dev::REGS_2300, 1);
            w.runs(top(m[4], 18, 8), 0x2380, d + dev::REGS_2380, 1);
            let planes = top(m[4], 9, 6);
            if planes != 0 {
                w.push(1 << 16 | 0x2007);
                w.push(ld32(d + dev::REG_2007));
                w.runs(planes, 0x2388, d + dev::CLIP_PLANES, 4);
            }
        }
        for (o, m) in dev::DIRTY.into_iter().zip(m) {
            if m != 0 {
                st64(d + o, 0);
            }
        }
    }
}

/// Whether a draw, clear, resolve or clip can be a record now: D3D isn't
/// recording a command buffer, nor in a pass of several tiles (registers per
/// tile). Logs the first that can't.
pub(super) unsafe fn covered(d: u32, what: &str) -> bool {
    let yes = unsafe {
        let flags = ld8(d + dev::FLAGS);
        let tiled = flags & 2 != 0 || ld8(d + dev::FLAGS_3) & 0x40 != 0;
        ld32(d + dev::FENCE) != 0 && flags & 0xC0 == 0 && (!tiled || ld32(d + dev::TILES) == 1)
    };
    if !yes {
        static ONCE: std::sync::Once = std::sync::Once::new();
        LOST.fetch_add(1, Relaxed);
        ONCE.call_once(|| tracing::error!("[d3d] {what} while recording, or in a pass of several tiles, isn't drawn"));
    }
    yes
}

/// The call's arguments.
struct Args {
    call: Call,
    d: u32,
    /// The primitive, then as `Call` says.
    a: [u32; 7],
    /// BeginIndexedVertices' vertices* (on the caller's stack).
    vertices: u32,
}

impl Args {
    unsafe fn read(ctx: &PpcContext, call: Call) -> Args {
        let vertices = if call == Call::BeginIndexed { unsafe { ld32(ctx.r[1] as u32 + 0x54) } } else { 0 };
        Args { call, d: ctx.r[3] as u32, a: std::array::from_fn(|i| ctx.r[4 + i] as u32), vertices }
    }

    /// Memory the call hands out (dwords): vertices, indices.
    fn sizes(&self) -> [u32; 2] {
        let a = &self.a;
        match self.call {
            Call::Begin => [(a[1].wrapping_mul(a[2])) >> 2, 0],
            Call::BeginIndexed => [a[2].wrapping_mul(a[5]) >> 2, if a[4] & 4 != 0 { a[3] } else { (a[3] + 1) >> 1 }],
            _ => [0, 0],
        }
    }

    /// The draws: VGT_INDX_OFFSET, initiator, index base and size.
    unsafe fn draws(&self, memory: [u32; 2]) -> Vec<[u32; DRAW]> {
        const AUTO: u32 = 2 << 6;
        const WIDE: u32 = 1 << 11;
        let a = &self.a;
        let prim = a[0] & 0x3F;
        let split = || unsafe { (ld32(SPLITS + a[0] * 8), ld32(SPLITS + a[0] * 8 + 4)) };
        match self.call {
            Call::Vertices => pieces(a[1], a[2], split()).into_iter().map(|(s, n)| [s, n << 16 | prim | AUTO, 0, 0]).collect(),
            Call::Indexed => {
                let ib = unsafe { ld32(self.d + dev::INDICES) };
                let (flags, address) = unsafe { (ld32(ib), ld32(ib + 0x18)) };
                let wide = flags >> 31;
                let endian = flags << 1 & 0xC000_0000;
                pieces(a[2], a[3], split())
                    .into_iter()
                    .map(|(s, n)| {
                        let base = gpu_address(address.wrapping_add(s << (1 + wide)));
                        [a[1], n << 16 | prim | wide * WIDE, base, (n << wide) & 0xFF_FFFF | endian]
                    })
                    .collect()
            }
            Call::Begin => vec![[0, a[1] << 16 | prim | AUTO, 0, 0]],
            Call::BeginIndexed => {
                let wide = a[4] >> 2 & 1;
                vec![[a[1], a[3] << 16 | prim | wide * WIDE, gpu_address(memory[1]), (a[3] << wide) & 0xFF_FFFF | a[4] << 30]]
            }
        }
    }

    /// Begin*: the stride of stream 0 for the shader flush; returns the one
    /// set before.
    unsafe fn stride(&self) -> Option<u8> {
        let stride = match self.call {
            Call::Begin => self.a[2],
            Call::BeginIndexed => self.a[5],
            _ => return None,
        };
        unsafe {
            let d = self.d;
            let old = ld8(d + dev::STRIDES);
            let new = (stride >> 2) as u8;
            if new != ld8(d + dev::STRIDES_LOADED) {
                st64(d + 0x10, ld64(d + 0x10) | 1 << 51);
            }
            st8(d + dev::STRIDES, new);
            Some(old)
        }
    }
}

/// The record under construction at `pos`: the state, without the draws.
unsafe fn state(ctx: &mut PpcContext, args: &Args, pos: u32) -> Writer {
    let mut w = Writer::new(pos);
    unsafe {
        let old = args.stride();
        flush(ctx, args.d, &mut w);
        if let Some(old) = old {
            st8(args.d + dev::STRIDES, old);
        }
    }
    w
}

/// The vertices handed out (fetch constant 31's last two dwords are the
/// vertex buffer) and the draws; then the record is the CP's.
unsafe fn publish(args: &Args, pos: u32, mut w: Writer, memory: [u32; 2], draws: &[[u32; DRAW]]) {
    if memory[0] != 0 {
        let one = (args.call == Call::Begin) as u32;
        w.reg(0x48BA, &[one, 0, one, 0, gpu_address(memory[0]) | 3, 0x1000_0002 | args.sizes()[0] << 2 & 0x03FF_FFFC]);
    }
    for &d in draws {
        w.draw(d);
    }
    w.publish(pos);
}

/// Where D3D's ring pointer goes for a record: an empty segment isn't handed
/// over.
pub(super) fn advance(p: u32) -> u32 {
    p + 8
}

/// CDevice::KickOff.
pub(super) unsafe fn kick_off(ctx: &mut PpcContext, d: u32) {
    unsafe { call(ctx, KICK_OFF, &[d]) };
}

/// Hands the commands to the GPU when D3D's ring says so, after enough
/// recorded state, or while the records are full.
unsafe fn kick(ctx: &mut PpcContext, d: u32) {
    static AT: AtomicU32 = AtomicU32::new(0);
    let r = records();
    let write = r.write.load(Relaxed);
    unsafe {
        if ld32(d + dev::RING_PTR) > ld32(d + dev::RING_KICK) || write.wrapping_sub(AT.load(Relaxed)) > KICK_DWORDS {
            AT.store(write, Relaxed);
            KICKS.fetch_add(1, Relaxed);
            call(ctx, KICK_OFF, &[d]);
        }
        let wrapped = || ld32(d + dev::RING_WRAPPED) - ld32(d + dev::RING_START) > WRAPPED;
        let rest = || ld32(d + dev::RING_END).saturating_sub(ld32(d + dev::RING_PTR));
        if wrapped() && rest() < 2 * WRAPPED {
            call(ctx, KICK_OFF, &[d]);
            // The kick-off may have started the ring over itself.
            if wrapped() && rest() < 2 * WRAPPED {
                // More than is left, so from the start of the ring.
                call(ctx, NEW_SEGMENT, &[d, rest() >> 2]);
                WRAPS.fetch_add(1, Relaxed);
            }
        }
        // The write position as it is now: the kick-offs above added fences.
        let full = || full(r.write.load(Relaxed), r.read.load(Acquire));
        if full() {
            call(ctx, KICK_OFF, &[d]);
            let t0 = std::time::Instant::now();
            let mut told = false;
            while full() {
                std::thread::yield_now();
                if !told && t0.elapsed().as_secs() >= 2 {
                    told = true;
                    tracing::error!("[d3d] no room for a record in 2 s: written to {:#x}, handed over to {:#x}, read to {:#x}", r.write.load(Relaxed), handed(), r.read.load(Acquire));
                }
            }
        }
    }
}

/// One of the four draw calls.
pub unsafe fn draw(ctx: &mut PpcContext, which: Call, orig: Orig) {
    let args = unsafe { Args::read(ctx, which) };
    if unsafe { !covered(args.d, "a draw") } {
        // For the memory it hands out, and its own state.
        return unsafe { orig(ctx) };
    }
    DIRECT[which as usize].fetch_add(1, Relaxed);
    unsafe { direct(ctx, &args) };
}

unsafe fn direct(ctx: &mut PpcContext, args: &Args) {
    let _one = Producer::lock();
    let d = args.d;
    unsafe {
        kick(ctx, d);
        let sizes = args.sizes();
        let mut memory = [0; 2];
        if matches!(args.call, Call::Begin | Call::BeginIndexed) {
            let want = if args.call == Call::Begin { 1 } else { 2 };
            for i in 0..want {
                memory[i] = call(ctx, RING_ALLOC, &[d, sizes[i], 0x10]);
            }
            if memory[..want].contains(&0) {
                // Nothing is drawn; the state stays dirty for the next draw.
                if args.call == Call::BeginIndexed {
                    st32(args.vertices, 0);
                    st32(args.a[6], 0);
                }
                ctx.r[3] = if args.call == Call::Begin { 0 } else { 0xFFFF_FFFF_8007_000E };
                return;
            }
        }
        let draws = args.draws(memory);
        let pos = fit(records().write.load(Relaxed));
        let w = state(ctx, args, pos);
        publish(args, pos, w, memory, &draws);
        let end = advance(ld32(d + dev::RING_PTR));
        if memory[0] == 0 {
            st32(d + dev::RING_PTR, end);
            return;
        }
        // The game fills the memory, then EndVertices moves the ring on.
        st64(d + 0x10, ld64(d + 0x10) | 0x1000);
        st32(d + dev::END_PTR, end);
        st32(d + dev::END_VERTICES, memory[0]);
        st32(d + dev::END_SIZES, sizes[0]);
        ctx.r[3] = memory[0] as u64;
        if args.call == Call::BeginIndexed {
            st32(d + dev::END_INDICES, memory[1]);
            st32(d + dev::END_SIZES + 4, sizes[1]);
            st32(args.vertices, memory[0]);
            st32(args.a[6], memory[1]);
            ctx.r[3] = 0;
        }
    }
}

/// A clear, a resolve or a clip (`clear`): `record` gets `dwords` of memory
/// for vertices, and writes the record and D3D's state, or finds there is
/// nothing to do.
pub(super) unsafe fn rectangle(ctx: &mut PpcContext, d: u32, dwords: u32, record: impl FnOnce(&mut PpcContext, &mut Writer, u32) -> bool) {
    let _one = Producer::lock();
    unsafe {
        kick(ctx, d);
        // Before the record is started: this may kick off, which records a fence.
        let memory = if dwords != 0 { call(ctx, RING_ALLOC, &[d, dwords, 4]) } else { 0 };
        if dwords != 0 && memory == 0 {
            return;
        }
        let pos = fit(records().write.load(Relaxed));
        let mut w = Writer::new(pos);
        if record(ctx, &mut w, memory) {
            w.publish(pos);
            st32(d + dev::RING_PTR, advance(ld32(d + dev::RING_PTR)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_only_when_the_reader_is_far_behind() {
        let room = (WORDS - 2 * MAX_RECORD) as u32;
        assert!(!full(100, 100));
        assert!(!full(room, 0));
        assert!(full(room + 1, 0));
        // Across the positions' wrap.
        assert!(!full(50, 50u32.wrapping_sub(room)));
        assert!(full(51, 50u32.wrapping_sub(room)));
    }

    #[test]
    fn runs_are_msb_first() {
        assert_eq!(runs(0).count(), 0);
        assert_eq!(runs(1 << 63).collect::<Vec<_>>(), [(0, 1)]);
        assert_eq!(runs(u64::MAX).collect::<Vec<_>>(), [(0, 64)]);
        assert_eq!(runs(1).collect::<Vec<_>>(), [(63, 1)]);
        let m = 0b1110_0110u64 << 56 | 0b11;
        assert_eq!(runs(m).collect::<Vec<_>>(), [(0, 3), (5, 2), (62, 2)]);
    }

    #[test]
    fn masks_and_addresses() {
        // The third mask: 12 registers at 0x2200 in its low bits.
        assert_eq!(top(0x800, 52, 12), 1 << 63);
        assert_eq!(top(0x1000, 52, 12), 0);
        // Fetch constant 0 is bit 43.
        assert_eq!(top(1 << 43, 20, 32), 1 << 63);
        assert_eq!(gpu_address(0xA012_3456), 0x0012_3456);
        // The E0000000 window starts 4 KiB in.
        assert_eq!(gpu_address(0xE012_3456), 0x0012_4456);
        assert_eq!(fit((WORDS - 1) as u32), WORDS as u32);
        assert_eq!(fit(WORDS as u32), WORDS as u32);
    }

    #[test]
    fn long_draws_split() {
        // Triangle lists: multiples of 3, nothing shared.
        assert_eq!(pieces(5, 300, (3, 0)), [(5, 300)]);
        let p = pieces(0, 100_000, (3, 0));
        assert_eq!(p, [(0, 65_532), (65_532, 34_468)]);
        // Strips share two vertices.
        let p = pieces(10, 70_000, (1, 2));
        assert_eq!(p, [(10, 65_534), (10 + 65_532, 4_468)]);
    }
}
