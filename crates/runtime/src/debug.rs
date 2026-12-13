//! Debugging: guest symbols, back-chain walks, thread dumps, the unmapped-
//! call handler and the fault reporter.

use crate::kernel::thread;
use crate::memory;
use abi::PpcContext;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

/// Guest function names: from generated/symbols.tsv when present (address,
/// optional size, name; tab-separated, hex addresses), else the guest
/// crate's FUNCTIONS as sub_XXXXXXXX.
pub struct Symbols {
    map: BTreeMap<u32, (u32, String)>,
}

static SYMBOLS: OnceLock<Symbols> = OnceLock::new();

fn parse_hex(s: &str) -> Option<u32> {
    let s = s.trim();
    let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")).unwrap_or(s);
    u32::from_str_radix(s, 16).ok()
}

impl Symbols {
    pub fn load(tsv: Option<&Path>) -> Symbols {
        let mut map = BTreeMap::new();
        for f in guest::FUNCTIONS {
            map.insert(f.addr, (f.size, format!("sub_{:08X}", f.addr)));
        }
        if let Some(text) = tsv.and_then(|p| std::fs::read_to_string(p).ok()) {
            for line in text.lines() {
                if line.starts_with('#') || line.trim().is_empty() {
                    continue;
                }
                let cols: Vec<&str> = line.split('\t').collect();
                let Some(addr) = cols.first().and_then(|c| parse_hex(c)) else { continue };
                let (size, name) = match cols.len() {
                    0 | 1 => continue,
                    2 => (map.get(&addr).map_or(0, |e| e.0), cols[1].to_string()),
                    _ => (parse_hex(cols[1]).unwrap_or(0), cols[cols.len() - 1].to_string()),
                };
                map.insert(addr, (size, name));
            }
        }
        Symbols { map }
    }

    /// "name+0xoff" for an address inside a known function.
    pub fn name(&self, a: u32) -> Option<String> {
        let (&start, (size, name)) = self.map.range(..=a).next_back()?;
        let off = a - start;
        if *size != 0 && off >= *size {
            return None;
        }
        if *size == 0 && off > 0x10000 {
            return None;
        }
        Some(if off == 0 { name.clone() } else { format!("{name}+{off:#x}") })
    }
}

pub fn init_symbols(tsv: Option<&Path>) {
    let _ = SYMBOLS.set(Symbols::load(tsv));
}

pub fn symbols() -> &'static Symbols {
    SYMBOLS.get_or_init(|| Symbols::load(None))
}

pub fn describe(a: u32) -> String {
    match symbols().name(a) {
        Some(n) => format!("{a:08X} {n}"),
        None => format!("{a:08X}"),
    }
}

fn read_word(a: u32) -> Option<u32> {
    (a & 3 == 0 && memory::readable(a)).then(|| unsafe { memory::ld32(a) })
}

/// The return addresses up the guest stack from (lr, r1): each frame's back
/// chain at 0(r1), the saved LR at back-chain - 8.
pub fn back_chain(lr: u32, r1: u32, max: usize) -> Vec<u32> {
    let mut out = vec![lr];
    let mut sp = r1;
    for _ in 0..max {
        let Some(caller) = read_word(sp) else { break };
        if caller == 0 || caller <= sp || caller - sp > 0x10_0000 {
            break;
        }
        let Some(ra) = read_word(caller - 8) else { break };
        if ra != 0 {
            out.push(ra);
        }
        sp = caller;
    }
    out
}

pub fn backtrace(ctx: &PpcContext) -> String {
    back_chain(ctx.lr as u32, ctx.r[1] as u32, 32)
        .iter()
        .map(|&a| describe(a))
        .collect::<Vec<_>>()
        .join(" < ")
}

/// Every guest thread's state and back chain, to the log.
pub fn dump_threads(why: &str) {
    tracing::warn!("[threads] dump ({why}):");
    for t in thread::all_threads() {
        let ctx = t.ctx.load(Ordering::Acquire);
        let state = if t.finished() {
            format!("finished ({:#x})", t.exit_code.load(Ordering::Relaxed))
        } else if ctx.is_null() {
            "not on a guest context".to_string()
        } else {
            // Racy by nature: the thread keeps running.
            let (lr, r1) = unsafe { (std::ptr::read_volatile(&(*ctx).lr), std::ptr::read_volatile(&(*ctx).r[1])) };
            back_chain(lr as u32, r1 as u32, 32).iter().map(|&a| describe(a)).collect::<Vec<_>>().join(" < ")
        };
        if t.is_guest || !ctx.is_null() {
            tracing::warn!("[threads]   {} {}: {state}", t.id, t.display_name());
        }
    }
    crate::log::flush();
}

/// Tests set this: an unmapped call panics (catchable) instead of ending
/// the process.
pub static UNMAPPED_PANICS: AtomicBool = AtomicBool::new(false);

pub unsafe extern "C-unwind" fn unmapped_handler(ctx: &mut PpcContext, target: u32) {
    let lr = ctx.lr as u32;
    tracing::error!(
        "[unmapped] call to {target:08X} from lr {} (thread {}); back chain: {}",
        describe(lr),
        thread::current_id(),
        backtrace(ctx)
    );
    if UNMAPPED_PANICS.load(Ordering::Relaxed) {
        panic!("[unmapped] call to {target:08X} (lr {lr:08X})");
    }
    dump_threads("unmapped call");
    crate::log::flush();
    crate::platform::exit_now(3);
}

/// The fault handler's report (runs in the signal handler: raw writes only,
/// then the thread's back chain from its context, best effort).
pub fn report_fault(f: &crate::platform::Fault) {
    use std::fmt::Write;
    let mut s = String::with_capacity(256);
    let tid = thread::current_id_if_any().unwrap_or(0);
    let _ = write!(
        s,
        "\n[fault] signal {} at guest address {:08X} (host {:#x}, pc {:#x}) on guest thread {tid}\n",
        f.signal,
        f.guest.unwrap_or(0),
        f.host,
        f.pc
    );
    // The pc as an offset in its module, for `llvm-symbolizer --obj=target/release/itc`
    // (generated code keeps guest registers in locals, so the context, and
    // the back chain below, are only as fresh as the last call or return).
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    if f.pc != 0 && unsafe { libc::dladdr(f.pc as *const libc::c_void, &mut info) } != 0 && !info.dli_fbase.is_null() {
        let _ = writeln!(s, "[fault] host pc is module offset {:#x}", f.pc - info.dli_fbase as usize);
    }
    crate::platform::raw_stderr(&s);
    tracing::error!("{}", s.trim());
    if tid != 0 {
        let t = thread::current();
        let ctx = t.ctx.load(Ordering::Acquire);
        if !ctx.is_null() {
            let bt = unsafe { backtrace(&*ctx) };
            crate::platform::raw_stderr(&format!("[fault] back chain: {bt}\n"));
            tracing::error!("[fault] back chain: {bt}");
        }
    }
    crate::log::flush();
}

// ---- ITC_WATCH: indirect calls to chosen guest functions ----
// ITC_WATCH=820A5BE8,820A5E68: each listed function's table slot gets a
// trampoline that logs the call (r3-r8, lr, thread) and its result r3,
// once per change of (r4, r5, result), with a running count. Only calls
// through the table (vtables, function pointers) are seen, not direct `bl`.

const MAX_WATCH: usize = 16;

struct Watch {
    addr: u32,
    f: abi::GuestFn,
    last: std::sync::Mutex<Option<(u64, u64, u64)>>,
    count: std::sync::atomic::AtomicU64,
}

static WATCHES: [OnceLock<Watch>; MAX_WATCH] = [const { OnceLock::new() }; MAX_WATCH];

/// ITC_WATCH_PEEK=rN*off*off...,...: words to show with each watch line,
/// starting from an argument register at entry (r4*350 is the word at
/// r4 + 0x350; r4*350*10 follows that pointer and reads at +0x10). Read
/// after the call; part of what counts as a change.
fn watch_peeks() -> &'static [(String, usize, Vec<u32>)] {
    static P: OnceLock<Vec<(String, usize, Vec<u32>)>> = OnceLock::new();
    P.get_or_init(|| {
        let Ok(spec) = std::env::var("ITC_WATCH_PEEK") else { return Vec::new() };
        spec.split(',')
            .filter_map(|s| {
                let s = s.trim();
                let mut it = s.split('*');
                let reg: usize = it.next()?.trim().strip_prefix('r')?.parse().ok().filter(|r| (3..=10).contains(r))?;
                let offs: Option<Vec<u32>> = it.map(parse_hex).collect();
                Some((s.to_string(), reg, offs?))
            })
            .collect()
    })
}

unsafe extern "C-unwind" fn watch_trampoline<const N: usize>(ctx: &mut PpcContext) {
    let w = WATCHES[N].get().expect("watch trampoline without a watch");
    let args = [ctx.r[3], ctx.r[4], ctx.r[5], ctx.r[6], ctx.r[7], ctx.r[8]];
    let regs: Vec<u32> = (0..=10).map(|i| ctx.r[i] as u32).collect();
    let lr = ctx.lr as u32;
    unsafe { (w.f)(ctx) };
    let n = w.count.fetch_add(1, Ordering::Relaxed) + 1;
    let mut extra = String::new();
    let mut hash: u64 = 0;
    for (name, reg, offs) in watch_peeks() {
        let mut a = Some(regs[*reg]);
        for (i, off) in offs.iter().enumerate() {
            a = a.map(|p| p.wrapping_add(*off));
            if i + 1 < offs.len() {
                a = a.and_then(read_word);
            }
        }
        let v = if offs.is_empty() { a } else { a.and_then(read_word) };
        hash = hash.wrapping_mul(31).wrapping_add(v.map_or(1, |v| v as u64 + 2));
        extra += &format!(" {name}={}", v.map_or("?".to_string(), |v| format!("{v:08X}")));
    }
    let key = (args[1], args[2] ^ hash.rotate_left(32), ctx.r[3]);
    let mut last = w.last.lock().unwrap();
    if *last != Some(key) {
        *last = Some(key);
        tracing::info!(
            "[watch] {} #{n} (thread {}, lr {}): r3={:08X} r4={:08X} r5={:08X} r6={:08X} r7={:08X} r8={:08X} -> {:08X}{extra}",
            describe(w.addr),
            thread::current_id(),
            describe(lr),
            args[0] as u32,
            args[1] as u32,
            args[2] as u32,
            args[3] as u32,
            args[4] as u32,
            args[5] as u32,
            ctx.r[3] as u32
        );
    }
}

macro_rules! watch_tramps {
    ($($n:literal)*) => { [$(watch_trampoline::<$n> as abi::GuestFn),*] };
}

/// Installs ITC_WATCH's trampolines (after the function table is filled).
pub fn install_watches() {
    let Ok(list) = std::env::var("ITC_WATCH") else { return };
    let tramps: [abi::GuestFn; MAX_WATCH] = watch_tramps!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15);
    let mut n = 0;
    for a in list.split(',').filter_map(parse_hex) {
        let Some(slot) = abi::table_slot(a) else { continue };
        let Some(f) = (unsafe { *slot }) else {
            tracing::warn!("[watch] {a:08X}: no guest function there");
            continue;
        };
        if n == MAX_WATCH {
            tracing::warn!("[watch] more than {MAX_WATCH} functions; {a:08X} left out");
            break;
        }
        let _ = WATCHES[n].set(Watch { addr: a, f, last: std::sync::Mutex::new(None), count: Default::default() });
        unsafe { *slot = Some(tramps[n]) };
        tracing::info!("[watch] {}", describe(a));
        n += 1;
    }
}

// ---- ITC_PEEK: guest words over time ----
// ITC_PEEK=addr[*off...][#n],...: every 5 ms a host thread reads each 32-bit
// word and logs it (with the presented frame) when it changes. `*off`
// follows a pointer: 826D844C*0 is the word the pointer at 826D844C points
// at; `#n` watches n words from there. Racy reads, for game state that changes a few times a second.

pub fn start_peeks() {
    let Ok(spec) = std::env::var("ITC_PEEK") else { return };
    let hex = |p: &str| u32::from_str_radix(p.trim().trim_start_matches("0x"), 16).ok();
    let mut peeks: Vec<(String, Vec<u32>)> = Vec::new();
    for s in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // `path#N`: N consecutive words.
        let (path, n) = match s.split_once('#') {
            Some((p, n)) => (p, n.parse::<u32>().unwrap_or(1)),
            None => (s, 1),
        };
        let Some(parts) = path.split('*').map(hex).collect::<Option<Vec<u32>>>() else { continue };
        for i in 0..n {
            let mut p = parts.clone();
            *p.last_mut().unwrap() += i * 4;
            let name = if n == 1 { path.to_string() } else { format!("{path}+{:X}", i * 4) };
            peeks.push((name, p));
        }
    }
    let _ = std::thread::Builder::new().name("peek".into()).spawn(move || {
        let mut last: Vec<Option<u32>> = vec![None; peeks.len()];
        loop {
            for (i, (name, path)) in peeks.iter().enumerate() {
                let mut a = Some(path[0]);
                for off in &path[1..] {
                    a = a.and_then(read_word).map(|p| p.wrapping_add(*off));
                }
                let v = a.and_then(read_word);
                if v != last[i] {
                    last[i] = v;
                    let shown = v.map_or("unreadable".to_string(), |v| format!("{v:08X}"));
                    tracing::info!("[peek] frame {}: {name} = {shown}", crate::gpu::frames());
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
}

// ---- ITC_SAMPLE: where threads spend their time ----
// ITC_SAMPLE=thread:from_frame[:samples]: from that presented frame, a host
// thread reads the guest thread's (lr, r1) every 3 ms and walks its back
// chain (racy, best effort), then logs how many samples each function
// appeared in. Thread 0: every guest thread, leaving out samples parked in
// a wait (a chain through the game's wait wrapper 82297D58), per thread.
// Shows a game's per-frame call tree without hooks.

pub fn start_sampler() {
    let Ok(spec) = std::env::var("ITC_SAMPLE") else { return };
    let v: Vec<u64> = spec.split(':').filter_map(|s| s.trim().parse().ok()).collect();
    let (Some(&tid), Some(&from)) = (v.first(), v.get(1)) else { return };
    let samples = v.get(2).copied().unwrap_or(2000) as usize;
    let _ = std::thread::Builder::new().name("sampler".into()).spawn(move || {
        while crate::gpu::frames() < from {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let threads: Vec<_> = thread::all_threads().into_iter().filter(|t| tid == 0 || t.id as u64 == tid).collect();
        if threads.is_empty() {
            tracing::warn!("[sample] no thread {tid}");
            return;
        }
        type Counts = std::collections::HashMap<u32, usize>;
        let mut counts: std::collections::BTreeMap<u32, (Counts, Counts, usize)> = Default::default();
        for _ in 0..samples {
            std::thread::sleep(std::time::Duration::from_millis(3));
            for t in &threads {
                let ctx = t.ctx.load(Ordering::Acquire);
                if ctx.is_null() || t.finished() {
                    continue;
                }
                let (lr, r1) = unsafe { (std::ptr::read_volatile(&(*ctx).lr), std::ptr::read_volatile(&(*ctx).r[1])) };
                let chain = back_chain(lr as u32, r1 as u32, 40);
                let funcs: Vec<u32> =
                    chain.iter().map(|a| symbols().map.range(..=*a).next_back().map_or(*a, |(s, _)| *s)).collect();
                if tid == 0 && funcs.contains(&0x8229_7D58) {
                    continue;
                }
                let e = counts.entry(t.id).or_default();
                let mut seen = std::collections::HashSet::new();
                for f in funcs {
                    if seen.insert(f) {
                        *e.0.entry(f).or_default() += 1;
                    }
                }
                if let Some(a) = chain.first() {
                    *e.1.entry(*a).or_default() += 1;
                }
                e.2 += 1;
            }
        }
        tracing::info!("[sample] from frame {from}, {samples} rounds; functions by samples (inclusive):");
        for (id, (funcs, leaves, taken)) in counts {
            tracing::info!("[sample] thread {id}: {taken} samples");
            let mut v: Vec<_> = funcs.into_iter().collect();
            v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
            for (f, n) in v.iter().take(if tid == 0 { 40 } else { 80 }) {
                tracing::info!("[sample]   {n:5} {}", describe(*f));
            }
            let mut l: Vec<_> = leaves.into_iter().collect();
            l.sort_by(|a, b| b.1.cmp(&a.1));
            for (a, n) in l.iter().take(10) {
                tracing::info!("[sample]   leaf lr {n:5} {}", describe(*a));
            }
        }
        tracing::info!("[sample] done");
        crate::log::flush();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbol_names() {
        let s = Symbols::load(None);
        assert_eq!(s.name(guest::ENTRY_POINT).unwrap(), format!("sub_{:08X}", guest::ENTRY_POINT));
        assert_eq!(s.name(guest::ENTRY_POINT + 4).unwrap(), format!("sub_{:08X}+0x4", guest::ENTRY_POINT));
        assert!(s.name(0x8000_0000).is_none());
    }

    #[test]
    fn walks_back_chain() {
        memory::init().unwrap();
        let base = crate::heap::alloc(0x400);
        // Three frames: base+0x100 -> base+0x200 -> base+0x300 -> 0.
        unsafe {
            memory::st32(base + 0x100, base + 0x200);
            memory::st32(base + 0x200 - 8, 0x8222_0000);
            memory::st32(base + 0x200, base + 0x300);
            memory::st32(base + 0x300 - 8, 0x8233_0000);
            memory::st32(base + 0x300, 0);
        }
        assert_eq!(back_chain(0x8211_0000, base + 0x100, 10), vec![0x8211_0000, 0x8222_0000, 0x8233_0000]);
        crate::heap::user().free(base);
    }
}
