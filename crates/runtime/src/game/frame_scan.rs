//! ITC_FRAME_SCAN=frame:count[:file]: finds per-frame state (a debugging aid
//! for the frame-rate work, docs/framerate.md).
//!
//! From game frame `frame`, at each frame tick (game/framerate.rs, on the
//! main thread) for `count` frames, compares the guest's writable memory
//! (the image's .data/.bss and every allocation of the user and virtual
//! heaps) with the previous frame and keeps the words that move by the same
//! step every frame: integers by ±1..±4 (frame counters, countdowns) and
//! floats by a constant non-zero delta (time accumulators, per-frame
//! speeds), and millisecond clocks (+33/+34 a frame). The survivors go to `file` (default frame_scan.txt): address,
//! kind, step, value, and the allocation it's in. With count 2, every word
//! that moved by such a step in that one frame.

use std::io::Write;
use std::sync::Mutex;

struct Cand {
    addr: u32,
    int: bool,
    /// A millisecond clock at 30 frames/s: +33/+34 a frame (+57/+58 when a
    /// packed min:sec:ms time carries into the seconds); `step` unused.
    ms: bool,
    /// The step (integer delta, or float delta bits).
    step: u32,
    last: u32,
}

struct Scan {
    from: u64,
    count: u64,
    file: String,
    prev: Vec<(u32, Vec<u32>)>,
    cands: Option<Vec<Cand>>,
}

static SCAN: Mutex<Option<Scan>> = Mutex::new(None);

pub fn init() -> bool {
    let Ok(spec) = std::env::var("ITC_FRAME_SCAN") else { return false };
    let mut it = spec.split(':');
    let from = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let count = it.next().and_then(|v| v.parse().ok()).unwrap_or(8u64).max(2);
    let file = it.next().unwrap_or("frame_scan.txt").to_string();
    *SCAN.lock().unwrap() = Some(Scan { from, count, file, prev: Vec::new(), cands: None });
    true
}

fn ranges() -> Vec<(u32, u32)> {
    let mut v = vec![(0x8260_0000u32, 0x003B_0000u32)];
    for h in [crate::heap::user(), crate::heap::virt()] {
        v.extend(h.allocations().into_iter().filter(|&(_, s)| s >= 4));
    }
    v
}

fn snapshot() -> Vec<(u32, Vec<u32>)> {
    ranges()
        .into_iter()
        .filter(|&(b, _)| crate::memory::readable(b))
        .map(|(b, s)| (b, (0..s / 4).map(|i| unsafe { crate::memory::ld32(b + 4 * i) }).collect()))
        .collect()
}

fn float_ok(w: u32) -> bool {
    let e = (w >> 23) & 0xFF;
    // Normal floats of moderate size (or zero).
    w & 0x7FFF_FFFF == 0 || (e > 100 && e < 160)
}

fn ms_step(d: i32) -> bool {
    matches!(d, 33 | 34 | 57 | 58)
}

pub fn frame(n: u64) {
    let mut g = SCAN.lock().unwrap();
    let Some(s) = g.as_mut() else { return };
    if n < s.from {
        return;
    }
    let k = n - s.from;
    if k == 0 {
        s.prev = snapshot();
        tracing::info!("[scan] frame {n}: {} ranges", s.prev.len());
        return;
    }
    let read = |a: u32| unsafe { crate::memory::ld32(a) };
    if k == 1 {
        let mut c = Vec::new();
        for (b, words) in &s.prev {
            if !crate::memory::readable(*b) {
                continue;
            }
            for (i, &old) in words.iter().enumerate() {
                let a = b + 4 * i as u32;
                let new = read(a);
                if new == old {
                    continue;
                }
                let d = new.wrapping_sub(old) as i32;
                if (1..=4).contains(&d.abs()) && (old as i32).abs() < 1_000_000 {
                    c.push(Cand { addr: a, int: true, ms: false, step: d as u32, last: new });
                } else if ms_step(d) {
                    c.push(Cand { addr: a, int: true, ms: true, step: 0, last: new });
                } else if float_ok(old) && float_ok(new) {
                    let df = f32::from_bits(new) - f32::from_bits(old);
                    if df != 0.0 && df.is_finite() {
                        c.push(Cand { addr: a, int: false, ms: false, step: df.to_bits(), last: new });
                    }
                }
            }
        }
        tracing::info!("[scan] frame {n}: {} candidates", c.len());
        s.prev.clear();
        s.cands = Some(c);
        // count 2: every word that moved by a small step in one frame.
        if s.count > 2 {
            return;
        }
    }
    let Some(c) = s.cands.as_mut() else { return };
    if k >= 2 { c.retain_mut(|x| {
        if !crate::memory::readable(x.addr) {
            return false;
        }
        let new = read(x.addr);
        let ok = if x.ms {
            ms_step(new.wrapping_sub(x.last) as i32)
        } else if x.int {
            new.wrapping_sub(x.last) == x.step
        } else {
            let d0 = f32::from_bits(x.step);
            let d = f32::from_bits(new) - f32::from_bits(x.last);
            (d - d0).abs() <= d0.abs() * 1e-3 + 1e-7
        };
        x.last = new;
        ok
    }); }
    if k + 1 < s.count {
        return;
    }
    let file = s.file.clone();
    let mut out = match std::fs::File::create(&file) {
        Ok(f) => std::io::BufWriter::new(f),
        Err(e) => {
            tracing::warn!("[scan] {file}: {e}");
            *g = None;
            return;
        }
    };
    let allocs: Vec<(u32, u32)> = ranges();
    for x in c.iter() {
        let (base, size) = allocs.iter().copied().filter(|&(b, sz)| x.addr >= b && x.addr < b + sz).last().unwrap_or((0, 0));
        let (kind, step, val) = if x.ms {
            ("ms", "+33".to_string(), format!("{} ({:08X})", x.last as i32, x.last))
        } else if x.int {
            ("int", format!("{:+}", x.step as i32), format!("{}", x.last as i32))
        } else {
            ("float", format!("{:+e}", f32::from_bits(x.step)), format!("{}", f32::from_bits(x.last)))
        };
        let _ = writeln!(out, "{:08X} {kind} {step} {val} in {base:08X}+{:X} (size {size:X})", x.addr, x.addr - base);
    }
    tracing::info!("[scan] frames {}..{n}: {} words move by a constant step; list in {file}", s.from, c.len());
    *g = None;
}
