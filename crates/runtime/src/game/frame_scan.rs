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

/// `ITC_FIND=frame[-last/step]:value[/mask][-hi],...` (hex): at that game frame, logs
/// the writable guest words (as the scan's ranges) with `word & mask ==
/// value` (mask default FFFFFFFF; physical allocations searched too), or in [value, hi] with `-hi`; up to 64
/// matches each.
fn find_init() -> bool {
    std::env::var("ITC_FIND").is_ok()
}

/// Every writable guest word (the scan's ranges plus physical allocations)
/// equal to `v`, up to `max` (debug).
pub fn words_equal(v: u32, max: usize) -> Vec<u32> {
    words_in(v, v, max).into_iter().map(|(a, _)| a).collect()
}

/// Every writable guest word with a value in `[lo, hi]`, as (address,
/// value), up to `max` (debug).
pub fn words_in(lo: u32, hi: u32, max: usize) -> Vec<(u32, u32)> {
    let mut rs = ranges();
    rs.extend(crate::heap::physical().allocations().into_iter().filter(|&(_, s)| s >= 4));
    let mut out = Vec::new();
    for (b, s) in rs {
        if !crate::memory::readable(b) {
            continue;
        }
        for i in 0..s / 4 {
            let w = unsafe { crate::memory::ld32(b + 4 * i) };
            if w >= lo && w <= hi {
                out.push((b + 4 * i, w));
                if out.len() >= max {
                    return out;
                }
            }
        }
    }
    out
}

fn find(n: u64) {
    let Ok(spec) = std::env::var("ITC_FIND") else { return };
    let Some((f, list)) = spec.split_once(':') else { return };
    // `frame` or `first-last/step`.
    let (range, step) = f.split_once('/').map_or((f, 1), |(r, st)| (r, st.parse().unwrap_or(1u64).max(1)));
    let (a, b) = range.split_once('-').map_or((range, range), |p| p);
    let (Ok(a), Ok(b)) = (a.parse::<u64>(), b.parse::<u64>()) else { return };
    if n < a || n > b || (n - a) % step != 0 {
        return;
    }
    let hex = |v: &str| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok();
    let mut rs = ranges();
    rs.extend(crate::heap::physical().allocations().into_iter().filter(|&(_, s)| s >= 4));
    let mem: Vec<(u32, Vec<u32>)> = rs
        .into_iter()
        .filter(|&(b, _)| crate::memory::readable(b))
        .map(|(b, s)| (b, (0..s / 4).map(|i| unsafe { crate::memory::ld32(b + 4 * i) }).collect()))
        .collect();
    for e in list.split(',') {
        let (lo, hi, mask) = match (e.split_once('-'), e.split_once('/')) {
            (Some((a, b)), _) => (hex(a), hex(b), Some(u32::MAX)),
            (_, Some((a, m))) => (hex(a), hex(a), hex(m)),
            _ => (hex(e), hex(e), Some(u32::MAX)),
        };
        let (Some(lo), Some(hi), Some(mask)) = (lo, hi, mask) else { continue };
        let mut hits = Vec::new();
        for (b, words) in &mem {
            for (i, &w) in words.iter().enumerate() {
                let w = w & mask;
                if w >= lo && w <= hi && hits.len() < 64 {
                    hits.push(format!("{:08X} (alloc {b:08X}) = {w:08X}", b + 4 * i as u32));
                }
            }
        }
        tracing::info!("[find] frame {n}: {e}: {} matches: {}", hits.len(), hits.join("; "));
        // Then the words pointing into the 0x100 bytes before each hit (a
        // struct holding the matched field), and the words pointing at
        // those (who holds the struct).
        let addrs: Vec<u32> = hits.iter().filter_map(|h| u32::from_str_radix(&h[..8], 16).ok()).collect();
        let mut level = addrs;
        for depth in 1..=2 {
            let mut refs = Vec::new();
            for (b, words) in &mem {
                for (i, &w) in words.iter().enumerate() {
                    for &h in &level {
                        if w <= h && h - w < 0x100 && w > 0x1000 && refs.len() < 64 {
                            refs.push((b + 4 * i as u32, w, h));
                        }
                    }
                }
            }
            tracing::info!(
                "[find] frame {n}: {e}: pointers (level {depth}): {}",
                refs.iter().map(|(a, w, h)| format!("{a:08X}={w:08X} (+{:X})", h - w)).collect::<Vec<_>>().join("; ")
            );
            level = refs.iter().map(|r| r.0).collect();
            if level.is_empty() {
                break;
            }
        }
    }
}

pub fn init() -> bool {
    let found = find_init() | period_init();
    let Ok(spec) = std::env::var("ITC_FRAME_SCAN") else { return found };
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

/// `ITC_PERIOD_SCAN=from:count:period[:file]`: from game frame `from` for
/// `count` frames, records every writable guest word that changes, and
/// writes those whose values repeat with `period` frames (x[t + period] ==
/// x[t] over the window) without being constant: blink and toggle timers
/// that count in frames. Debug only.
struct Period {
    from: u64,
    count: u64,
    period: usize,
    file: String,
    prev: Vec<(u32, Vec<u32>)>,
    /// addr -> value at each frame since `from` (filled back from the
    /// first change).
    hist: std::collections::HashMap<u32, Vec<u32>>,
}

static PERIOD: Mutex<Option<Period>> = Mutex::new(None);

fn period_init() -> bool {
    let Ok(spec) = std::env::var("ITC_PERIOD_SCAN") else { return false };
    let mut it = spec.split(':');
    let from = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    let count = it.next().and_then(|v| v.parse().ok()).unwrap_or(64u64);
    let period = it.next().and_then(|v| v.parse().ok()).unwrap_or(30usize); // 0: every changing word
    let file = it.next().unwrap_or("period_scan.txt").to_string();
    *PERIOD.lock().unwrap() = Some(Period { from, count, period, file, prev: Vec::new(), hist: Default::default() });
    true
}

fn period_frame(n: u64) {
    let mut g = PERIOD.lock().unwrap();
    let Some(p) = g.as_mut() else { return };
    if n < p.from || n > p.from + p.count {
        return;
    }
    let k = (n - p.from) as usize;
    let cur = snapshot();
    if k > 0 {
        for (b, words) in &cur {
            let Some((_, old)) = p.prev.iter().find(|(pb, pw)| pb == b && pw.len() == words.len()) else { continue };
            for (i, (&w, &o)) in words.iter().zip(old).enumerate() {
                let a = b + 4 * i as u32;
                if w != o && !p.hist.contains_key(&a) {
                    p.hist.insert(a, vec![o; k]);
                }
            }
        }
        for (a, h) in p.hist.iter_mut() {
            let v = cur.iter().find(|(b, w)| *a >= *b && ((*a - *b) / 4) < w.len() as u32).map(|(b, w)| w[((*a - *b) / 4) as usize]);
            h.push(v.unwrap_or(*h.last().unwrap()));
        }
    }
    p.prev = cur;
    if k as u64 == p.count {
        let per = p.period;
        let mut out: Vec<(u32, &Vec<u32>)> = p
            .hist
            .iter()
            .filter(|(_, h)| per == 0 || h.len() > per + 1 && (0..h.len() - per).all(|t| h[t] == h[t + per]) && h.iter().any(|&x| x != h[0]))
            .map(|(a, h)| (*a, h))
            .collect();
        out.sort_by_key(|(a, _)| *a);
        let mut f = std::fs::File::create(&p.file).ok();
        for (a, h) in &out {
            if let Some(f) = f.as_mut() {
                let _ = writeln!(f, "{a:08X} {}", h.iter().map(|x| format!("{x:X}")).collect::<Vec<_>>().join(" "));
            }
        }
        tracing::info!("[period-scan] frames {}-{n}: {} changing words, {} with period {per} -> {}", p.from, p.hist.len(), out.len(), p.file);
    }
}

pub fn frame(n: u64) {
    find(n);
    period_frame(n);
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
