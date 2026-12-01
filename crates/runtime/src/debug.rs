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
