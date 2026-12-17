//! The XMA decoder hardware: 320 contexts of 64 bytes in physical memory,
//! the APU registers at 0x7FEA0000, and a host thread that runs the
//! enabled contexts through `crates/xma`.
//!
//! The game's XMA HAL (XAudio's, 0x8245C538-0x8245D610; the same library
//! FMOD uses on later XDKs) drives the hardware through:
//! - register 0x600: the context array's physical address (read once with
//!   lwbrx, so host order);
//! - XMACreateContext, then `1 << (i & 31)` to 0x6A0 + i / 32 (clear);
//! - lock: the same bit to 0x690 + i / 32, then it polls register 0x606
//!   until it doesn't hold `0x200 | i` for any of its contexts (the context
//!   the hardware is on), copies the contexts into its records, changes
//!   them, and on kick copies them back and writes 0x650 + i / 32;
//! - after a second of the hardware "on" one of its contexts: a reset
//!   (0 then 0x03000000 to 0x601).
//!
//! The registers are plain memory to the guest and the HAL writes one bit
//! per context, several in a row to the same register, so polling them
//! would lose commands. On Linux and Windows the register page (0x7FEA1000)
//! is closed: each guest access faults, the page opens for that one
//! instruction (single-stepped with the trap flag) and the register writes
//! are taken as commands; reads see the hardware's state. Elsewhere (or with
//! ITC_XMA_POLL=1) the decoder thread polls the registers each millisecond.
//!
//! A context's layout and the frame walk follow MX vs ATV Alive's runtime
//! (apu/xma.cpp): two input buffers of 2 KB packets with valid bits and a
//! bit read offset, an output ring of 256-byte blocks (16-bit big-endian
//! PCM, interleaved when stereo), loop fields, and 512-sample frames.

use crate::memory;
use abi::guest_import;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const CONTEXT_COUNT: u32 = 320;
pub const CONTEXT_SIZE: u32 = 64;
pub const REGISTERS: u32 = 0x7FEA_0000;
pub const REG_CONTEXT_ARRAY: u32 = 0x600;
pub const REG_RESET: u32 = 0x601;
pub const REG_CURRENT_CONTEXT: u32 = 0x606;
pub const REG_KICK: u32 = 0x650;
pub const REG_LOCK: u32 = 0x690;
pub const REG_CLEAR: u32 = 0x6A0;
const GROUPS: u32 = CONTEXT_COUNT / 32;
/// The register page the HAL uses (registers 0x400-0x7FF).
const PAGE: u32 = REGISTERS + 0x1000;

const PACKET_BYTES: u32 = 2048;
const PACKET_BITS: u32 = PACKET_BYTES * 8;
const HEADER_BITS: u32 = 32;
const BLOCK_BYTES: u32 = 256;
const FRAME_SAMPLES: u32 = 512;
const MAX_FRAME_BITS: u32 = 0x7FFF;
const RATES: [u32; 4] = [24000, 32000, 44100, 48000];

/// Guest address of context 0 (in the physical heap).
static ARRAY: AtomicU32 = AtomicU32::new(0);

// The hardware's state, also touched from the fault handler (atomics only).
static ENABLED: [AtomicBool; CONTEXT_COUNT as usize] = [const { AtomicBool::new(false) }; CONTEXT_COUNT as usize];
static CLEAR: [AtomicBool; CONTEXT_COUNT as usize] = [const { AtomicBool::new(false) }; CONTEXT_COUNT as usize];
static KICKS: AtomicU64 = AtomicU64::new(0);
static LOCKS: AtomicU64 = AtomicU64::new(0);
static CLEARS: AtomicU64 = AtomicU64::new(0);
/// Register 0x606: `0x200 | i` while the decoder runs context i, else 0.
static CURRENT: AtomicU32 = AtomicU32::new(0);
/// Wakes the decoder thread (a futex word: bumped on each kick).
static WAKE: AtomicU32 = AtomicU32::new(0);
/// The last value written to registers other than the command ones.
static OTHER_WRITES: AtomicU64 = AtomicU64::new(0);

/// The first register writes, for the log: (register << 32 | value), drained
/// by the decoder thread.
const WRITE_LOG: usize = 256;
static WRITES: [AtomicU64; WRITE_LOG] = [const { AtomicU64::new(0) }; WRITE_LOG];
static WRITES_N: AtomicU32 = AtomicU32::new(0);


/// A register write from the guest (fault handler or poller): commands
/// act at once.
fn on_write(reg: u32, value: u32) {
    let n = WRITES_N.fetch_add(1, Ordering::Relaxed) as usize;
    if n < WRITE_LOG {
        WRITES[n].store((reg as u64) << 32 | value as u64, Ordering::Relaxed);
    }
    let group = |base: u32| (base..base + GROUPS).contains(&reg).then(|| reg - base);
    if let Some(g) = group(REG_KICK) {
        for b in 0..32 {
            if value & (1 << b) != 0 {
                let i = (g * 32 + b) as usize;
                ENABLED[i].store(true, Ordering::SeqCst);
                KICKS.fetch_add(1, Ordering::Relaxed);
            }
        }
        WAKE.fetch_add(1, Ordering::SeqCst);
        crate::platform::wake_all(&WAKE);
    } else if let Some(g) = group(REG_LOCK) {
        for b in 0..32 {
            if value & (1 << b) != 0 {
                ENABLED[(g * 32 + b) as usize].store(false, Ordering::SeqCst);
                LOCKS.fetch_add(1, Ordering::Relaxed);
            }
        }
    } else if let Some(g) = group(REG_CLEAR) {
        for b in 0..32 {
            if value & (1 << b) != 0 {
                let i = (g * 32 + b) as usize;
                ENABLED[i].store(false, Ordering::SeqCst);
                CLEAR[i].store(true, Ordering::SeqCst);
                CLEARS.fetch_add(1, Ordering::Relaxed);
            }
        }
    } else {
        OTHER_WRITES.fetch_add(1, Ordering::Relaxed);
    }
}

fn is_command(reg: u32) -> bool {
    (REG_KICK..REG_KICK + GROUPS).contains(&reg) || (REG_LOCK..REG_LOCK + GROUPS).contains(&reg) || (REG_CLEAR..REG_CLEAR + GROUPS).contains(&reg)
}

/// What the guest reads in the register page (host order: it uses lwbrx).
fn fill_page(page: *mut u32) {
    unsafe {
        let r = |reg: u32| page.add((reg - 0x400) as usize);
        r(REG_CONTEXT_ARRAY).write_volatile(memory::physical(ARRAY.load(Ordering::Relaxed)).to_le());
        r(REG_CURRENT_CONTEXT).write_volatile(CURRENT.load(Ordering::SeqCst).to_le());
        for g in 0..GROUPS {
            for base in [REG_KICK, REG_LOCK, REG_CLEAR] {
                r(base + g).write_volatile(0);
            }
        }
    }
}

#[cfg(all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64"))]
mod trap {
    //! The register page closed; a fault on it runs the instruction once with
    //! the page open (trap flag), then takes what it wrote.
    //!
    //! The page is open to every thread meanwhile: two at the same register
    //! at the same moment can lose a command. The HAL only locks per voice
    //! (a spinlock at voice + 0x10C), and its two worker threads do overlap:
    //! 75 stores in 18,569 faults landed while the page was open (story race).
    //! No lost command was seen (docs/plans/windows-linux-check.md).
    use super::*;
    use crate::platform::{Access, protect};
    use std::cell::Cell;

    static INSTALLED: AtomicBool = AtomicBool::new(false);
    /// One instruction at a time has the page open.
    static BUSY: AtomicBool = AtomicBool::new(false);
    /// The page as it was handed to the stepped instruction.
    static mut BEFORE: [u32; 1024] = [0; 1024];
    pub static FAULTS: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        static STEPPING: Cell<bool> = const { Cell::new(false) };
    }

    fn page_host() -> *mut u32 {
        memory::host(PAGE) as *mut u32
    }

    /// A fault at host address `addr`. True: the page is open, run the
    /// instruction again with the trap flag set. False: not our page.
    fn on_fault(addr: usize) -> bool {
        let page = page_host() as usize;
        if addr < page || addr >= page + 4096 {
            return false;
        }
        while BUSY.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        protect(PAGE, 4096, Access::ReadWrite);
        unsafe {
            // Writes that slipped in while another instruction had it open.
            take_writes();
            fill_page(page as *mut u32);
            core::ptr::copy_nonoverlapping(page as *const u32, core::ptr::addr_of_mut!(BEFORE) as *mut u32, 1024);
        }
        STEPPING.with(|s| s.set(true));
        FAULTS.fetch_add(1, Ordering::Relaxed);
        true
    }

    /// The instruction ran (a trap): takes what it wrote, closes the page.
    /// True: clear the trap flag and go on. False: not our trap.
    fn on_step() -> bool {
        if !STEPPING.with(|s| s.replace(false)) {
            return false;
        }
        unsafe { take_writes() };
        protect(PAGE, 4096, Access::None);
        BUSY.store(false, Ordering::Release);
        true
    }

    /// Register writes: dwords that changed from BEFORE.
    unsafe fn take_writes() {
        unsafe {
            let page = page_host();
            let before = core::ptr::addr_of!(BEFORE) as *const u32;
            for i in 0..1024usize {
                let now = page.add(i).read_volatile();
                if now != *before.add(i) {
                    let reg = 0x400 + i as u32;
                    on_write(reg, u32::from_le(now));
                    if is_command(reg) {
                        page.add(i).write_volatile(0);
                    }
                }
            }
            core::ptr::copy_nonoverlapping(page as *const u32, core::ptr::addr_of_mut!(BEFORE) as *mut u32, 1024);
        }
    }

    pub fn install() -> bool {
        unsafe {
            fill_page(page_host());
            core::ptr::copy_nonoverlapping(page_host() as *const u32, core::ptr::addr_of_mut!(BEFORE) as *mut u32, 1024);
        }
        if !sys::install() || !protect(PAGE, 4096, Access::None) {
            return false;
        }
        INSTALLED.store(true, Ordering::Release);
        true
    }

    pub fn installed() -> bool {
        INSTALLED.load(Ordering::Acquire)
    }

    #[cfg(target_os = "linux")]
    mod sys {
        use super::{on_fault, on_step};

        static mut OLD: [core::mem::MaybeUninit<libc::sigaction>; 2] = [core::mem::MaybeUninit::uninit(), core::mem::MaybeUninit::uninit()];

        unsafe fn chain(idx: usize, sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
            unsafe {
                let old = (*core::ptr::addr_of!(OLD))[idx].assume_init_ref();
                if old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > 1 {
                    let h: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = core::mem::transmute(old.sa_sigaction);
                    h(sig, info, uctx);
                } else if old.sa_sigaction > 1 {
                    let h: extern "C" fn(libc::c_int) = core::mem::transmute(old.sa_sigaction);
                    h(sig);
                } else {
                    let mut dfl: libc::sigaction = core::mem::zeroed();
                    dfl.sa_sigaction = libc::SIG_DFL;
                    libc::sigaction(sig, &dfl, core::ptr::null_mut());
                    if sig == libc::SIGTRAP {
                        libc::raise(sig);
                    }
                }
            }
        }

        extern "C" fn on_segv(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
            unsafe {
                if uctx.is_null() || !on_fault((*info).si_addr() as usize) {
                    chain(0, sig, info, uctx);
                    return;
                }
                let uc = uctx as *mut libc::ucontext_t;
                (*uc).uc_mcontext.gregs[libc::REG_EFL as usize] |= 0x100;
            }
        }

        extern "C" fn on_trap(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
            unsafe {
                if uctx.is_null() || !on_step() {
                    chain(1, sig, info, uctx);
                    return;
                }
                let uc = uctx as *mut libc::ucontext_t;
                (*uc).uc_mcontext.gregs[libc::REG_EFL as usize] &= !0x100;
            }
        }

        pub fn install() -> bool {
            for (idx, (sig, h)) in [(libc::SIGSEGV, on_segv as *const () as usize), (libc::SIGTRAP, on_trap as *const () as usize)].into_iter().enumerate() {
                unsafe {
                    let mut sa: libc::sigaction = core::mem::zeroed();
                    sa.sa_sigaction = h;
                    sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                    libc::sigemptyset(&mut sa.sa_mask);
                    let old = (*core::ptr::addr_of_mut!(OLD))[idx].as_mut_ptr();
                    if libc::sigaction(sig, &sa, old) != 0 {
                        return false;
                    }
                }
            }
            true
        }
    }

    #[cfg(target_os = "windows")]
    mod sys {
        use super::{on_fault, on_step};
        use windows_sys::Win32::Foundation::{EXCEPTION_ACCESS_VIOLATION, EXCEPTION_SINGLE_STEP};
        use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};

        const CONTINUE_EXECUTION: i32 = -1;
        const CONTINUE_SEARCH: i32 = 0;

        /// Every exception of the process passes here: only faults on our
        /// page and the steps after them are taken.
        unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
            let (rec, context) = unsafe { (&*(*info).ExceptionRecord, &mut *(*info).ContextRecord) };
            match rec.ExceptionCode {
                EXCEPTION_ACCESS_VIOLATION if rec.NumberParameters >= 2 && on_fault(rec.ExceptionInformation[1]) => {
                    context.EFlags |= 0x100;
                    CONTINUE_EXECUTION
                }
                EXCEPTION_SINGLE_STEP if on_step() => {
                    context.EFlags &= !0x100;
                    CONTINUE_EXECUTION
                }
                _ => CONTINUE_SEARCH,
            }
        }

        /// In front of the handlers there are (the platform's fault reporter).
        pub fn install() -> bool {
            unsafe { !AddVectoredExceptionHandler(1, Some(on_exception)).is_null() }
        }
    }
}

/// ITC_XMA_POLL / no trap: the registers polled (commands can be lost).
fn poll_registers() {
    let page = memory::host(PAGE) as *mut u32;
    for g in 0..GROUPS {
        for base in [REG_KICK, REG_LOCK, REG_CLEAR] {
            let p = unsafe { page.add((base + g - 0x400) as usize) };
            let v = unsafe { p.read_volatile() };
            if v != 0 {
                unsafe { p.write_volatile(0) };
                on_write(base + g, u32::from_le(v));
            }
        }
    }
    unsafe { page.add((REG_CURRENT_CONTEXT - 0x400) as usize).write_volatile(CURRENT.load(Ordering::SeqCst).to_le()) };
}

fn trapped() -> bool {
    #[cfg(all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64"))]
    return trap::installed();
    #[allow(unreachable_code)]
    false
}

pub fn init() {
    let heap = crate::heap::physical();
    let mut a = heap.alloc(CONTEXT_COUNT * CONTEXT_SIZE, 256);
    if memory::physical(a) == 0 {
        // Not at physical 0 (a null address to the HAL).
        let b = heap.alloc(CONTEXT_COUNT * CONTEXT_SIZE, 256);
        heap.free(a);
        a = b;
    }
    ARRAY.store(a, Ordering::Release);
    fill_page(memory::host(PAGE) as *mut u32);
    let poll = std::env::var("ITC_XMA_POLL").is_ok_and(|v| v != "0");
    #[cfg(all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64"))]
    if !poll && !trap::install() {
        tracing::warn!("[xma] can't trap the register page; polling it (commands may be lost)");
    }
    tracing::info!(
        "[xma] {CONTEXT_COUNT} contexts at {a:08X} (physical {:08X}); registers {}",
        memory::physical(a),
        if trapped() { "trapped" } else { "polled" }
    );
    std::thread::Builder::new().name("xma".into()).spawn(decoder_thread).expect("can't start the XMA thread");
}

// ---- contexts ----

/// A context field: word, shift, bits.
#[derive(Clone, Copy)]
struct Field(usize, u32, u32);

const IN0_PACKETS: Field = Field(0, 0, 12);
const LOOP_COUNT: Field = Field(0, 12, 8);
const IN0_VALID: Field = Field(0, 20, 1);
const IN1_VALID: Field = Field(0, 21, 1);
const OUT_BLOCKS: Field = Field(0, 22, 5);
const OUT_WRITE: Field = Field(0, 27, 5);
const IN1_PACKETS: Field = Field(1, 0, 12);
const LOOP_SUBFRAME_START: Field = Field(1, 12, 2);
const LOOP_SUBFRAME_END: Field = Field(1, 14, 3);
const LOOP_SUBFRAME_SKIP: Field = Field(1, 17, 3);
const SAMPLE_RATE: Field = Field(1, 27, 2);
const STEREO: Field = Field(1, 29, 1);
const OUT_VALID: Field = Field(1, 31, 1);
const READ_OFFSET: Field = Field(2, 0, 26);
const LOOP_START: Field = Field(3, 0, 26);
const LOOP_END: Field = Field(4, 0, 26);
const CURRENT_BUFFER: Field = Field(4, 31, 1);
const W_IN0: usize = 5;
const W_IN1: usize = 6;
const W_OUT: usize = 7;
const OUT_READ: Field = Field(9, 0, 5);

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct Words([u32; 16]);

impl Words {
    fn get(&self, f: Field) -> u32 {
        (self.0[f.0] >> f.1) & ((1u32 << f.2) - 1)
    }
    fn set(&mut self, f: Field, v: u32) {
        let mask = ((1u32 << f.2) - 1) << f.1;
        self.0[f.0] = (self.0[f.0] & !mask) | ((v << f.1) & mask);
    }
}

/// Host state of a context.
#[derive(Default)]
struct Context {
    allocated: bool,
    decoder: Option<xma::Decoder>,
    /// A frame that continues in the next input buffer.
    partial: Vec<u8>,
    partial_bits: u32,
    stalled: bool,
    /// This stream's next packet, counted from the next buffer's first.
    carry: u32,
    /// The packet frames are being started in (its guest address and
    /// header), and how many have started there.
    packet: u32,
    packet_header: u32,
    packet_expected: u32,
    packet_frames: u32,
    frames: u64,
    failures: u32,
}

static CONTEXTS: Mutex<Vec<Context>> = Mutex::new(Vec::new());

#[derive(Default)]
struct Stats {
    frames: u64,
    errors: u64,
    swaps: u64,
    loops: u64,
    splits: u64,
    empty_rings: u64,
    starved: u64,
}

static STATS: Mutex<Stats> = Mutex::new(Stats { frames: 0, errors: 0, swaps: 0, loops: 0, splits: 0, empty_rings: 0, starved: 0 });

fn context_addr(i: u32) -> u32 {
    ARRAY.load(Ordering::Relaxed) + i * CONTEXT_SIZE
}

fn load_words(i: u32) -> Words {
    let a = context_addr(i);
    let mut w = Words::default();
    for (k, v) in w.0.iter_mut().enumerate() {
        *v = unsafe { memory::ld32(a + k as u32 * 4) };
    }
    w
}

/// Writes back only the bits the decoder changed: the game updates other
/// fields of a running context itself (the output read offset as it takes
/// samples, a buffer's valid bit as it refills one).
fn store_words(i: u32, before: &Words, after: &Words) {
    let a = context_addr(i);
    for k in 0..16 {
        let changed = before.0[k] ^ after.0[k];
        if changed == 0 {
            continue;
        }
        let word = unsafe { &*(memory::host(a + k as u32 * 4) as *const AtomicU32) };
        let mut raw = word.load(Ordering::Acquire);
        loop {
            let merged = (u32::from_be(raw) & !changed) | (after.0[k] & changed);
            match word.compare_exchange(raw, merged.to_be(), Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => break,
                Err(r) => raw = r,
            }
        }
    }
}

fn read_bits(data: &[u8], mut offset: u32, count: u32) -> u32 {
    let mut v = 0u32;
    for _ in 0..count {
        v = (v << 1) | ((data[(offset >> 3) as usize] >> (7 - (offset & 7))) & 1) as u32;
        offset += 1;
    }
    v
}

fn append_bits(out: &mut Vec<u8>, out_bits: &mut u32, data: &[u8], mut offset: u32, count: u32) {
    for _ in 0..count {
        if (*out_bits >> 3) as usize >= out.len() {
            out.push(0);
        }
        if (data[(offset >> 3) as usize] >> (7 - (offset & 7))) & 1 != 0 {
            out[(*out_bits >> 3) as usize] |= 0x80 >> (*out_bits & 7);
        }
        offset += 1;
        *out_bits += 1;
    }
}

/// The input buffer being read: its packets.
struct Input<'a> {
    data: &'a [u8],
    packets: u32,
}

impl Input<'_> {
    fn bits(&self) -> u32 {
        self.packets * PACKET_BITS
    }
    fn packet(&self, i: u32) -> &[u8] {
        &self.data[(i * PACKET_BYTES) as usize..((i + 1) * PACKET_BYTES) as usize]
    }
}

fn packet_first_frame(p: &[u8]) -> u32 {
    ((((p[0] & 3) as u32) << 13) | ((p[1] as u32) << 5) | ((p[2] >> 3) as u32)) + HEADER_BITS
}

fn packet_skip(p: &[u8]) -> u32 {
    p[3] as u32
}

/// The frame walk of one context while it runs (`carry` is the context's).
struct Walk<'a> {
    input: Input<'a>,
    carry: &'a mut u32,
}

impl Walk<'_> {
    /// Past the buffer's end: where the stream goes on in the next buffers.
    fn set_carry(&mut self, index: u32) {
        *self.carry = index - self.input.packets;
    }

    /// The bit after `position` in the stream: past a packet's end, the next
    /// packet of this stream (after its header). None past the buffer's end.
    fn normalize(&mut self, mut position: u32) -> Option<u32> {
        while position % PACKET_BITS == 0 && position != 0 {
            let ended = position / PACKET_BITS - 1;
            let next = ended + 1 + packet_skip(self.input.packet(ended));
            if next >= self.input.packets {
                self.set_carry(next);
                return None;
            }
            position = next * PACKET_BITS + HEADER_BITS;
        }
        Some(position)
    }

    /// Copies `count` stream bits from `position` into the frame; the
    /// position after them, or None when the buffer ended first (`count`
    /// then holds what's left).
    fn collect(&mut self, mut position: u32, count: &mut u32, frame: &mut Vec<u8>, frame_bits: &mut u32) -> Option<u32> {
        while *count > 0 {
            position = self.normalize(position)?;
            let packet_end = (position / PACKET_BITS + 1) * PACKET_BITS;
            let take = (*count).min(packet_end - position);
            append_bits(frame, frame_bits, self.input.data, position, take);
            position += take;
            *count -= take;
        }
        Some(position)
    }

    /// The first frame that starts in packet `index` or a later packet of
    /// the stream; None if none in the buffer.
    fn first_frame_from(&mut self, mut index: u32) -> Option<u32> {
        while index < self.input.packets {
            let p = self.input.packet(index);
            let first = packet_first_frame(p);
            if first < PACKET_BITS {
                return Some(index * PACKET_BITS + first);
            }
            index += 1 + packet_skip(p);
        }
        self.set_carry(index);
        None
    }
}

fn swap_input(d: &mut Words, stats: &mut Stats) {
    stats.swaps += 1;
    let f = if d.get(CURRENT_BUFFER) == 0 { IN0_VALID } else { IN1_VALID };
    d.set(f, 0);
    d.set(CURRENT_BUFFER, d.get(CURRENT_BUFFER) ^ 1);
    d.set(READ_OFFSET, 0);
}

/// At the loop end (or `at_buffer_end`, anywhere): back to the loop start.
fn do_loop(d: &mut Words, at_buffer_end: bool, stats: &mut Stats) -> bool {
    let (count, start, end) = (d.get(LOOP_COUNT), d.get(LOOP_START), d.get(LOOP_END));
    if count == 0 || start >= end || (!at_buffer_end && d.get(READ_OFFSET) < end) {
        return false;
    }
    d.set(READ_OFFSET, start);
    stats.loops += 1;
    if count < 255 {
        d.set(LOOP_COUNT, count - 1);
    }
    true
}

fn end_of_buffer(d: &mut Words, stats: &mut Stats) {
    if !do_loop(d, true, stats) {
        swap_input(d, stats);
    }
}

/// The next frame's bits into `frame`; false when the input ran out first
/// (the buffers changed: call again while one is valid).
fn next_frame(c: &mut Context, d: &mut Words, frame: &mut Vec<u8>, frame_bits: &mut u32, stats: &mut Stats) -> bool {
    // The hardware reads its buffers in turn: when the one to read next
    // isn't valid yet, it waits for the game to fill it.
    let second = d.get(CURRENT_BUFFER) != 0;
    if d.get(if second { IN1_VALID } else { IN0_VALID }) == 0 {
        c.stalled = true;
        return false;
    }
    let address = d.0[if second { W_IN1 } else { W_IN0 }];
    let packets = d.get(if second { IN1_PACKETS } else { IN0_PACKETS });
    if packets == 0 || address == 0 {
        swap_input(d, stats);
        return false;
    }
    let data = unsafe { memory::slice(memory::physical_to_guest(address), (packets * PACKET_BYTES) as usize) };
    let mut carry = c.carry;
    let mut first = 0;
    // A buffer just begun: the stream's next packet may be further on.
    if d.get(READ_OFFSET) == 0 && carry != 0 {
        if carry >= packets {
            c.carry = carry - packets; // none of this buffer is ours
            swap_input(d, stats);
            return false;
        }
        first = std::mem::replace(&mut carry, 0);
    } else if d.get(READ_OFFSET) != 0 {
        carry = 0;
    }
    let mut w = Walk { input: Input { data, packets }, carry: &mut carry };
    let r = next_frame_in(c, d, &mut w, first, frame, frame_bits, stats);
    c.carry = carry;
    r
}

fn next_frame_in(c: &mut Context, d: &mut Words, w: &mut Walk, first: u32, frame: &mut Vec<u8>, frame_bits: &mut u32, stats: &mut Stats) -> bool {
    let mut position;
    let remaining;
    let mut start = None; // where the frame began, in this buffer
    if c.partial_bits != 0 {
        // The rest of a frame begun in the other buffer.
        *frame = std::mem::take(&mut c.partial);
        *frame_bits = c.partial_bits;
        c.partial_bits = 0;
        position = first * PACKET_BITS + HEADER_BITS;
        if *frame_bits < 15 {
            let mut length_bits = 15 - *frame_bits;
            match w.collect(position, &mut length_bits, frame, frame_bits) {
                Some(p) => position = p,
                None => return false,
            }
        }
        let length = read_bits(frame, 0, 15);
        if length <= 16 || length >= MAX_FRAME_BITS || length <= *frame_bits {
            // Not a frame's length (a wrong carry, bad data): dropped.
            match w.first_frame_from(first) {
                None => end_of_buffer(d, stats),
                Some(n) => d.set(READ_OFFSET, n),
            }
            return false;
        }
        remaining = length - *frame_bits;
    } else {
        let mut p = Some(d.get(READ_OFFSET));
        if p.is_some_and(|p| p % PACKET_BITS == 0) {
            p = w.first_frame_from(p.unwrap() / PACKET_BITS + first);
        }
        let Some(p) = p.filter(|&p| p < w.input.bits()) else {
            end_of_buffer(d, stats);
            return false;
        };
        position = p;
        {
            let pi = position / PACKET_BITS;
            let pk = w.input.packet(pi);
            let header = u32::from_be_bytes([pk[0], pk[1], pk[2], pk[3]]);
            let addr = pk.as_ptr() as usize as u32;
            if addr != c.packet || header != c.packet_header {
                c.packet = addr;
                c.packet_header = header;
                c.packet_expected = (pk[0] >> 2) as u32;
                c.packet_frames = 0;
            }
            c.packet_frames += 1;
        }
        start = Some(position);
        frame.clear();
        *frame_bits = 0;
        let mut length_bits = 15;
        let Some(after_length) = w.collect(position, &mut length_bits, frame, frame_bits) else {
            c.partial = std::mem::take(frame);
            c.partial_bits = *frame_bits;
            stats.splits += 1;
            end_of_buffer(d, stats);
            return false;
        };
        let length = read_bits(frame, 0, 15);
        if length <= 16 || length >= MAX_FRAME_BITS {
            // Not a frame: on to the next packet.
            let pi = position / PACKET_BITS;
            match w.first_frame_from(pi + 1 + packet_skip(w.input.packet(pi))) {
                None => end_of_buffer(d, stats),
                Some(n) => d.set(READ_OFFSET, n),
            }
            return false;
        }
        position = after_length;
        remaining = length - 15;
    }
    let mut remaining = remaining;
    let Some(end) = w.collect(position, &mut remaining, frame, frame_bits) else {
        c.partial = std::mem::take(frame);
        c.partial_bits = *frame_bits;
        stats.splits += 1;
        end_of_buffer(d, stats);
        return false;
    };
    // Where the next frame starts: while fewer than the packet header's
    // count have started in the packet, right after this one; else the next
    // packet's first. A frame that ended in a later packet is followed by
    // that packet's first frame.
    let end_packet = (end - 1) / PACKET_BITS;
    let following = end_packet + 1 + packet_skip(w.input.packet(end_packet));
    let next = if start.is_some_and(|s| s / PACKET_BITS == end_packet) {
        let n = if c.packet_frames < c.packet_expected { w.normalize(end) } else { None };
        match n {
            Some(n) => Some(n),
            _ => w.first_frame_from(following),
        }
    } else {
        let f = packet_first_frame(w.input.packet(end_packet));
        if f < PACKET_BITS { Some(end_packet * PACKET_BITS + f) } else { w.first_frame_from(following) }
    };
    match next {
        None => end_of_buffer(d, stats),
        Some(n) => d.set(READ_OFFSET, n),
    }
    true
}

/// Decodes one frame into 16-bit samples (interleaved when stereo); silence
/// when it can't.
fn decode(c: &mut Context, frame: &[u8], bits: u32, stereo: bool, rate_index: u32, out: &mut [i16; 1024], stats: &mut Stats) {
    let channels = if stereo { 2 } else { 1 };
    out.fill(0);
    let rate = RATES[(rate_index & 3) as usize];
    if c.decoder.as_ref().is_none_or(|d| d.sample_rate() != rate || d.channels() != channels) {
        c.decoder = xma::Decoder::new(rate, channels).ok();
    }
    let Some(dec) = c.decoder.as_mut() else { return };
    let mut pcm = [[0f32; xma::FRAME_SAMPLES]; 2];
    match dec.decode_frame(frame, bits, &mut pcm) {
        Ok(n) => {
            for i in 0..n.min(FRAME_SAMPLES as usize) {
                for ch in 0..channels as usize {
                    out[i * channels as usize + ch] = (pcm[ch][i].clamp(-1.0, 1.0) * 32767.0) as i16;
                }
            }
        }
        Err(e) => {
            stats.errors += 1;
            if c.failures < 4 {
                c.failures += 1;
                tracing::warn!("[xma] a frame of {bits} bits didn't decode ({rate} Hz, {channels} channels): {e}");
            }
        }
    }
}

/// Fills the output ring with whole frames while it has room and the input
/// lasts (as one kick of the hardware would).
fn run(i: u32, c: &mut Context, stats: &mut Stats, seen: &mut std::collections::HashSet<u32>) {
    let before = load_words(i);
    let mut d = before;
    // The output's valid bit clears only when the ring fills up: a HAL takes
    // a ring that isn't valid as full.
    if d.get(OUT_VALID) == 0 || (d.get(IN0_VALID) == 0 && d.get(IN1_VALID) == 0) {
        return;
    }
    let stereo = d.get(STEREO) != 0;
    let frame_bytes = FRAME_SAMPLES * 2 * if stereo { 2 } else { 1 };
    let capacity = d.get(OUT_BLOCKS) * BLOCK_BYTES;
    let read_offset = d.get(OUT_READ) * BLOCK_BYTES;
    let mut write_offset = d.get(OUT_WRITE) * BLOCK_BYTES;
    let setup = d.get(OUT_BLOCKS) | if stereo { 0x100 } else { 0 } | d.get(SAMPLE_RATE) << 12;
    if seen.insert(setup) {
        tracing::info!(
            "[xma] context setup: {} output blocks ({capacity} bytes), {}, rate {}, input {}+{} packets",
            d.get(OUT_BLOCKS),
            if stereo { "stereo" } else { "mono" },
            RATES[d.get(SAMPLE_RATE) as usize],
            d.get(IN0_PACKETS),
            d.get(IN1_PACKETS)
        );
    }
    if (d.get(LOOP_COUNT) != 0 || d.get(LOOP_END) != 0) && seen.insert(0x8000_0000 | i) {
        tracing::info!(
            "[xma] context {i} loops: count {}, bits {} to {}, subframes {}/{}/{}",
            d.get(LOOP_COUNT),
            d.get(LOOP_START),
            d.get(LOOP_END),
            d.get(LOOP_SUBFRAME_START),
            d.get(LOOP_SUBFRAME_END),
            d.get(LOOP_SUBFRAME_SKIP)
        );
    }
    if capacity < frame_bytes || d.0[W_OUT] == 0 {
        return;
    }
    let output = unsafe { memory::slice_mut(memory::physical_to_guest(d.0[W_OUT]), capacity as usize) };
    // Read == write is an empty ring: it fills up to the read offset.
    let mut room = if read_offset == write_offset { capacity } else { (read_offset + capacity - write_offset) % capacity };
    if read_offset == write_offset {
        stats.empty_rings += 1;
    }
    let mut frame = Vec::with_capacity(1024);
    let mut frame_bits = 0;
    let mut samples = [0i16; 1024];
    let frames_before = c.frames;
    let mut guard = 0;
    while room >= frame_bytes && guard < 64 {
        guard += 1;
        if d.get(IN0_VALID) == 0 && d.get(IN1_VALID) == 0 {
            break;
        }
        do_loop(&mut d, false, stats);
        c.stalled = false;
        if !next_frame(c, &mut d, &mut frame, &mut frame_bits, stats) {
            if c.stalled {
                break;
            }
            continue;
        }
        decode(c, &frame, frame_bits, stereo, d.get(SAMPLE_RATE), &mut samples, stats);
        let n = (frame_bytes / 2) as usize;
        for (k, s) in samples[..n].iter().enumerate() {
            let b = s.to_be_bytes();
            let o = write_offset as usize + k * 2;
            output[o % capacity as usize] = b[0];
            output[(o + 1) % capacity as usize] = b[1];
        }
        write_offset = (write_offset + frame_bytes) % capacity;
        room -= frame_bytes;
        c.frames += 1;
        stats.frames += 1;
    }
    if room >= frame_bytes && d.get(IN0_VALID) == 0 && d.get(IN1_VALID) == 0 {
        stats.starved += 1;
    }
    d.set(OUT_WRITE, write_offset / BLOCK_BYTES);
    if write_offset == read_offset && c.frames != frames_before {
        d.set(OUT_VALID, 0); // full: the game takes samples, then kicks again
    }
    store_words(i, &before, &d);
}

fn decoder_thread() {
    let mut last_line = Instant::now();
    let mut logged_writes = 0usize;
    let mut seen = std::collections::HashSet::new();
    let polled = !trapped();
    loop {
        let wake = WAKE.load(Ordering::SeqCst);
        if polled {
            poll_registers();
        }
        {
            let mut cs = CONTEXTS.lock().unwrap();
            if cs.is_empty() {
                cs.resize_with(CONTEXT_COUNT as usize, Context::default);
            }
            let mut stats = STATS.lock().unwrap();
            for i in 0..CONTEXT_COUNT {
                let c = &mut cs[i as usize];
                if CLEAR[i as usize].swap(false, Ordering::SeqCst) {
                    let allocated = c.allocated;
                    let decoder = c.decoder.take().map(|mut d| {
                        d.reset();
                        d
                    });
                    *c = Context { allocated, decoder, ..Default::default() };
                }
                if !c.allocated || !ENABLED[i as usize].load(Ordering::SeqCst) {
                    continue;
                }
                // The hardware is on this context: a lock waits until it's done.
                CURRENT.store(0x200 | i, Ordering::SeqCst);
                if ENABLED[i as usize].load(Ordering::SeqCst) {
                    run(i, c, &mut stats, &mut seen);
                }
                CURRENT.store(0, Ordering::SeqCst);
            }
        }
        // The first register writes, as the game made them.
        let n = (WRITES_N.load(Ordering::Relaxed) as usize).min(WRITE_LOG);
        while logged_writes < n {
            let v = WRITES[logged_writes].load(Ordering::Relaxed);
            if v != 0 || logged_writes < 4 {
                tracing::debug!("[xma] register {:03X} <- {:08X}", v >> 32, v as u32);
            }
            logged_writes += 1;
        }
        if last_line.elapsed() >= Duration::from_secs(10) {
            let s = std::mem::take(&mut *STATS.lock().unwrap());
            let allocated = CONTEXTS.lock().unwrap().iter().filter(|c| c.allocated).count();
            let enabled = ENABLED.iter().filter(|e| e.load(Ordering::Relaxed)).count();
            #[cfg(all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64"))]
            let faults = trap::FAULTS.swap(0, Ordering::Relaxed);
            #[cfg(not(all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64")))]
            let faults = 0;
            if allocated != 0 || faults != 0 {
                tracing::info!(
                    "[xma] 10 s: {allocated} contexts ({enabled} enabled), {} kicks, {} locks, {} clears, {faults} register faults; {} frames ({} errors), {} buffers used, {} loops, {} split frames, {} empty rings, {} out of input",
                    KICKS.swap(0, Ordering::Relaxed),
                    LOCKS.swap(0, Ordering::Relaxed),
                    CLEARS.swap(0, Ordering::Relaxed),
                    s.frames,
                    s.errors,
                    s.swaps,
                    s.loops,
                    s.splits,
                    s.empty_rings,
                    s.starved
                );
            }
            last_line = Instant::now();
        }
        crate::platform::wait_while_equal(&WAKE, wake, 1);
    }
}

pub fn create_context() -> u32 {
    let mut cs = CONTEXTS.lock().unwrap();
    if cs.is_empty() {
        cs.resize_with(CONTEXT_COUNT as usize, Context::default);
    }
    let Some(i) = cs.iter().position(|c| !c.allocated) else { return 0 };
    let decoder = cs[i].decoder.take();
    cs[i] = Context { allocated: true, decoder, ..Default::default() };
    ENABLED[i].store(false, Ordering::SeqCst);
    let addr = context_addr(i as u32);
    memory::zero(addr, CONTEXT_SIZE as usize);
    addr
}

pub fn release_context(addr: u32) {
    let array = ARRAY.load(Ordering::Acquire);
    if addr < array || addr >= array + CONTEXT_COUNT * CONTEXT_SIZE {
        return;
    }
    let i = (addr - array) / CONTEXT_SIZE;
    let mut cs = CONTEXTS.lock().unwrap();
    if cs.is_empty() {
        return;
    }
    ENABLED[i as usize].store(false, Ordering::SeqCst);
    let decoder = cs[i as usize].decoder.take();
    cs[i as usize] = Context { decoder, ..Default::default() };
    memory::zero(addr, CONTEXT_SIZE as usize);
}

guest_import! {
    pub fn XMACreateContext(out: u32) -> u32 {
        let c = create_context();
        if out != 0 {
            unsafe { memory::st32(out, c) };
        }
        if c != 0 { 0 } else { 0xC000_0017 }
    }
}

guest_import! { pub fn XMAReleaseContext(c: u32) -> u32 { release_context(c); 0 } }

#[cfg(all(test, any(target_os = "linux", target_os = "windows"), target_arch = "x86_64"))]
mod trap_tests {
    use super::*;

    /// Commands in a row to one register, which polling would lose, then
    /// from several threads taking turns. Contexts 256-319: no other test's.
    #[test]
    fn every_register_write_is_taken() {
        memory::init().unwrap();
        static ONCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        assert!(*ONCE.get_or_init(trap::install));
        let reg = |r: u32| REGISTERS + r * 4;
        // The HAL's stores are byte-reversed (stwbrx): host order in memory.
        let write = |r: u32, v: u32| unsafe { (memory::host(reg(r)) as *mut u32).write_volatile(v.to_le()) };
        let enabled = |g: u32| (0..32).map(|b| (ENABLED[(g * 32 + b) as usize].load(Ordering::SeqCst) as u32) << b).sum::<u32>();
        for b in 0..32 {
            write(REG_KICK + 8, 1 << b);
        }
        assert_eq!(enabled(8), u32::MAX);
        for b in (0..32).step_by(2) {
            write(REG_LOCK + 8, 1 << b);
        }
        assert_eq!(enabled(8), 0xAAAA_AAAA);
        // A command register reads as 0, the context array as set up.
        let read = |r: u32| u32::from_le(unsafe { (memory::host(reg(r)) as *const u32).read_volatile() });
        assert_eq!(read(REG_KICK + 8), 0);
        assert_eq!(read(REG_CONTEXT_ARRAY), memory::physical(ARRAY.load(Ordering::Relaxed)));
        let turn = Mutex::new(());
        std::thread::scope(|s| {
            for t in 0..8u32 {
                let turn = &turn;
                s.spawn(move || {
                    for b in 0..4 {
                        for r in [REG_KICK, REG_LOCK, REG_KICK] {
                            let _t = turn.lock().unwrap();
                            write(r + 9, 1 << (t * 4 + b));
                        }
                    }
                });
            }
        });
        assert_eq!(enabled(9), u32::MAX);
        for g in [8, 9] {
            write(REG_LOCK + g, u32::MAX);
            assert_eq!(enabled(g), 0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fields_and_bits() {
        let mut w = Words::default();
        w.set(OUT_WRITE, 31);
        w.set(IN0_PACKETS, 0xABC);
        w.set(STEREO, 1);
        w.set(READ_OFFSET, 0x3FF_FFFF);
        assert_eq!(w.0[0], 0xF800_0ABC);
        assert_eq!(w.get(OUT_WRITE), 31);
        assert_eq!(w.get(STEREO), 1);
        assert_eq!(w.0[2], 0x03FF_FFFF);
        let data = [0b1010_1100u8, 0b0101_0000];
        assert_eq!(read_bits(&data, 0, 4), 0b1010);
        assert_eq!(read_bits(&data, 6, 4), 0b0001);
        let (mut out, mut n) = (Vec::new(), 0);
        append_bits(&mut out, &mut n, &data, 2, 9);
        assert_eq!(n, 9);
        assert_eq!(read_bits(&out, 0, 9), read_bits(&data, 2, 9));
        let p = [0x20u8, 0x00, 0x01, 0x00];
        assert_eq!(packet_first_frame(&p), 32);
        let p = [0x18u8, 0x44, 0xA9, 0x00];
        assert_eq!(packet_first_frame(&p), 2197 + 32);
    }

    #[test]
    fn commands() {
        on_write(REG_KICK + 1, 1 << 3);
        assert!(ENABLED[35].load(Ordering::SeqCst));
        on_write(REG_LOCK + 1, 1 << 3);
        assert!(!ENABLED[35].load(Ordering::SeqCst));
        on_write(REG_CLEAR, 1);
        assert!(CLEAR[0].swap(false, Ordering::SeqCst));
    }
}
