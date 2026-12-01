//! Jump tables, by dataflow back from a `bctr`.
//!
//! The CTR value is rebuilt as an expression by walking back through the
//! straight-line code before the `bctr` (MSVC schedules the table code
//! freely, with `nop`s, and splits `lis`/`addi` pairs):
//! - absolute tables: `ctr = lwz(T + (i << 2))`
//! - offset tables:   `ctr = B + (lbz(T + i) << s)` / `B + (lhz(T + (i << 1)) << s)`
//!
//! The entry count comes from the bounds check on the index (`cmplwi i, N`
//! with a branch on `gt`) or from a mask on the index (`clrlwi`, `andi.`).

use crate::{Analysis, JumpTable, branch_unconditional, gpr_writes};
use ppc::Op;

const MAX_BACK: u32 = 64;

#[derive(Clone, Debug, PartialEq)]
enum V {
    Const(u32),
    /// The value of register `r` as it was just before address `at`
    /// (an unknown: the switch index when it's the leaf).
    Reg(usize, u32),
    Add(Vec<V>),
    Shl(Box<V>, u32),
    /// Low-bits mask (clrlwi/andi.): `v & m`, written to register `.2`,
    /// which is read at `.3` (where a bounds check on it may be found).
    Mask(Box<V>, u32, usize, u32),
    /// Zero-extending load of 1, 2 or 4 bytes.
    Load(u8, Box<V>),
}

/// The value of `r` before `at` (searching back no further than `start`).
/// An unknown value is the leaf `Reg(r, at)`: register `r` as read at `at`.
fn eval(a: &Analysis, start: u32, r: usize, at: u32, depth: u32) -> V {
    let leaf = V::Reg(r, at);
    if depth > 12 {
        return leaf;
    }
    let mut p = at;
    while p > start && at - p < MAX_BACK * 4 {
        p -= 4;
        let Some(i) = a.insn(p) else { return leaf };
        // Code above an unconditional branch doesn't fall into us.
        match i.op {
            Op::B if !i.lk() => return leaf,
            Op::Bclr | Op::Bcctr if !i.lk() && branch_unconditional(i.bo()) => return leaf,
            Op::B | Op::Bc | Op::Bclr | Op::Bcctr if i.lk() => {
                if (3..=12).contains(&r) {
                    return leaf;
                }
                continue;
            }
            _ => {}
        }
        let w = gpr_writes(&i);
        if w[0] != Some(r) && w[1] != Some(r) {
            continue;
        }
        if w[1] == Some(r) {
            return leaf; // update-form base
        }
        let ev = |reg: usize| eval(a, start, reg, p, depth + 1);
        // A copy: follow it only to a known value, else the leaf stays `r`
        // (the bounds check may be on either register).
        let copy = |reg: usize| match ev(reg) {
            V::Reg(..) => leaf.clone(),
            v => v,
        };
        return match i.op {
            Op::Addis if i.ra() == 0 => V::Const((i.simm() as u32) << 16),
            Op::Addi if i.ra() == 0 => V::Const(i.simm() as u32),
            // Arithmetic on an unknown (`addi r11,r4,-1` before a switch)
            // makes a new unknown: the bounds check is on the result.
            Op::Addi | Op::Addis => {
                let k = if i.op == Op::Addi { i.simm() as u32 } else { (i.simm() as u32) << 16 };
                match ev(i.ra()) {
                    V::Const(c) => V::Const(c.wrapping_add(k)),
                    _ => leaf,
                }
            }
            Op::Ori if i.uimm() == 0 => copy(i.rs()),
            Op::Ori => match ev(i.rs()) {
                V::Const(c) => V::Const(c | i.uimm()),
                _ => leaf,
            },
            Op::Or if i.rs() == i.rb() => copy(i.rs()),
            Op::Add => {
                let (x, y) = (ev(i.ra()), ev(i.rb()));
                let known = |v: &V| !matches!(v, V::Reg(..) | V::Mask(..) | V::Shl(..));
                if known(&x) || known(&y) { V::Add(vec![x, y]) } else { leaf }
            }
            Op::Extsw => copy(i.rs()),
            Op::Rlwinm => {
                let (sh, mb, me) = (i.sh(), i.mb(), i.me());
                if mb == 0 && me == 31 - sh {
                    V::Shl(Box::new(ev(i.rs())), sh)
                } else if sh == 0 && me == 31 {
                    V::Mask(Box::new(ev(i.rs())), u32::MAX >> mb, r, at)
                } else {
                    leaf
                }
            }
            Op::Rldicl if i.sh64() == 0 && i.mb64() >= 32 => {
                V::Mask(Box::new(ev(i.rs())), (u64::MAX >> i.mb64()) as u32, r, at)
            }
            Op::Rldicl if i.sh64() == 0 => copy(i.rs()),
            Op::Andi if (i.uimm() + 1).is_power_of_two() => V::Mask(Box::new(ev(i.rs())), i.uimm(), r, at),
            Op::Lwzx | Op::Lhzx | Op::Lbzx => {
                let n = match i.op {
                    Op::Lwzx => 4,
                    Op::Lhzx => 2,
                    _ => 1,
                };
                let ea = if i.ra() == 0 { ev(i.rb()) } else { V::Add(vec![ev(i.ra()), ev(i.rb())]) };
                if terms(&ea).0 == 0 {
                    // Not from a table: an unknown (a byte is at most 255).
                    if n == 1 { V::Mask(Box::new(leaf.clone()), 0xFF, r, at) } else { leaf }
                } else {
                    V::Load(n, Box::new(ea))
                }
            }
            Op::Lwz | Op::Lhz | Op::Lbz => {
                // Only loads from constant addresses are interesting.
                let n = match i.op {
                    Op::Lwz => 4,
                    Op::Lhz => 2,
                    _ => 1,
                };
                let base = if i.ra() == 0 { V::Const(0) } else { ev(i.ra()) };
                match terms(&base) {
                    (c, t) if t.is_empty() => V::Load(n, Box::new(V::Const(c.wrapping_add(i.simm() as u32)))),
                    _ if n == 1 => V::Mask(Box::new(leaf.clone()), 0xFF, r, at),
                    _ => leaf,
                }
            }
            _ => leaf,
        };
    }
    V::Reg(r, at)
}

/// Flatten an Add into (constant, non-constant terms).
fn terms(v: &V) -> (u32, Vec<V>) {
    match v {
        V::Const(c) => (*c, vec![]),
        V::Add(xs) => {
            let mut c = 0u32;
            let mut t = Vec::new();
            for x in xs {
                let (c2, t2) = terms(x);
                c = c.wrapping_add(c2);
                t.extend(t2);
            }
            (c, t)
        }
        _ => (0, vec![v.clone()]),
    }
}

/// `i << s` (s may be 0) with `i` a register leaf, possibly masked: (reg, at, shift, mask).
fn index_of(v: &V) -> Option<(usize, u32, u32, Option<u32>)> {
    match v {
        V::Reg(r, at) => Some((*r, *at, 0, None)),
        V::Mask(x, m, r, at) => {
            let (_, _, s, m2) = index_of(x)?;
            if s != 0 {
                return None;
            }
            Some((*r, *at, 0, Some(m2.map_or(*m, |m2| m2 & *m))))
        }
        V::Shl(x, s) => {
            let (r, at, s2, m) = index_of(x)?;
            if s2 != 0 {
                return None;
            }
            Some((r, at, *s, m))
        }
        _ => None,
    }
}

/// Find `mtctr rX` before the bctr and rebuild rX.
fn ctr_value(a: &Analysis, start: u32, bctr: u32) -> Option<V> {
    let mut p = bctr;
    while p > start && bctr - p < 16 * 4 {
        p -= 4;
        let i = a.insn(p)?;
        if i.op == Op::Mtspr && i.spr() == 9 {
            return Some(eval(a, start, i.rs(), p, 0));
        }
        if i.op.is_branch() {
            return None;
        }
    }
    None
}

/// The bound on the index register `r` as read at `at`: `cmplwi crN, x, K`
/// followed by a branch on crN's gt, where x holds the same value as `r`
/// (copies are followed both ways).
fn bound(a: &Analysis, start: u32, r: usize, at: u32) -> Option<u32> {
    let mut regs: Vec<usize> = vec![r];
    let mut slot: Option<(Op, i32)> = None;
    let mut p = at;
    let mut cr_branch: Vec<usize> = Vec::new(); // cr fields tested by gt/le branches seen so far
    while p > start && at - p < MAX_BACK * 4 {
        p -= 4;
        let i = a.insn(p)?;
        match i.op {
            Op::B if !i.lk() => return None,
            Op::Bc | Op::Bclr if !i.lk() => {
                // bgt crN (BO=12, bit gt) / ble crN (BO=4, bit gt), or bgtlr
                if i.bi() % 4 == 1 && matches!(i.bo() & 0x1C, 0x0C | 0x04) {
                    cr_branch.push((i.bi() / 4) as usize);
                }
                continue;
            }
            Op::Cmpli if regs.contains(&i.ra()) && cr_branch.contains(&i.crfd()) => return Some(i.uimm() + 1),
            // Unoptimised code reloads the switch variable from its stack slot.
            Op::Cmpli if slot.is_some() && cr_branch.contains(&i.crfd()) && stack_load(a, start, i.ra(), p) == slot => {
                return Some(i.uimm() + 1);
            }
            Op::Cmpl if regs.contains(&i.ra()) && cr_branch.contains(&i.crfd()) => {
                if let V::Const(k) = eval(a, start, i.rb(), p, 0) {
                    return Some(k + 1);
                }
                return None;
            }
            _ => {}
        }
        let w = gpr_writes(&i);
        for d in w.into_iter().flatten() {
            if let Some(pos) = regs.iter().position(|&x| x == d) {
                regs.remove(pos);
                if slot.is_none() {
                    slot = stack_slot(&i);
                }
                // A copy into a tracked register: track the source instead.
                let src = match i.op {
                    Op::Or if i.rs() == i.rb() => Some(i.rs()),
                    Op::Extsw => Some(i.rs()),
                    Op::Rldicl if i.sh64() == 0 => Some(i.rs()),
                    Op::Rlwinm if i.sh() == 0 && i.mb() == 0 && i.me() == 31 => Some(i.rs()),
                    _ => None,
                };
                if let Some(s) = src {
                    if !regs.contains(&s) {
                        regs.push(s);
                    }
                }
            }
        }
        if regs.is_empty() && slot.is_none() {
            return None;
        }
    }
    None
}

/// `lwz/lhz/lbz rT, d(r1)`: (opcode, d).
fn stack_slot(i: &ppc::Insn) -> Option<(Op, i32)> {
    (matches!(i.op, Op::Lwz | Op::Lhz | Op::Lbz) && i.ra() == 1).then(|| (i.op, i.simm()))
}

/// The stack slot `r` was loaded from, looking back a few instructions from `at`.
fn stack_load(a: &Analysis, start: u32, r: usize, at: u32) -> Option<(Op, i32)> {
    let mut p = at;
    while p > start && at - p < 8 * 4 {
        p -= 4;
        let i = a.insn(p)?;
        if gpr_writes(&i).contains(&Some(r)) {
            return stack_slot(&i);
        }
    }
    None
}

fn read(a: &Analysis, addr: u32, n: u8) -> Option<u32> {
    let o = addr.checked_sub(a.image.base)? as usize;
    let b = a.image.bytes.get(o..o + n as usize)?;
    Some(match n {
        1 => b[0] as u32,
        2 => u16::from_be_bytes([b[0], b[1]]) as u32,
        _ => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
    })
}

/// The jump table of the `bctr` at `bctr` in the function starting at `start`.
pub fn find(a: &Analysis, start: u32, bctr: u32) -> Option<JumpTable> {
    let v = ctr_value(a, start, bctr)?;
    if std::env::var("ITC_DEBUG_BCTR").is_ok_and(|d| u32::from_str_radix(&d, 16) == Ok(bctr)) {
        eprintln!("bctr {bctr:08X} (function {start:08X}): ctr = {v:?}");
    }
    let (kind, table, base, n, idx) = match &v {
        // Absolute: lwz(T + (i << 2))
        V::Load(4, ea) => {
            let (t, rest) = terms(ea);
            if rest.len() != 1 {
                return None;
            }
            let idx = index_of(&rest[0])?;
            if idx.2 != 2 {
                return None;
            }
            ("lwzx", t, 0, 4u8, idx)
        }
        // Offset: B + (lbz/lhz(T + (i << k)) << s)
        _ => {
            let (b, rest) = terms(&v);
            if rest.len() != 1 {
                return None;
            }
            let (load, shift) = match &rest[0] {
                V::Shl(x, s) => (&**x, *s),
                x => (x, 0),
            };
            let V::Load(n @ (1 | 2), ea) = load else { return None };
            let (t, rest2) = terms(ea);
            if rest2.len() != 1 {
                return None;
            }
            let idx = index_of(&rest2[0])?;
            if idx.2 != (*n as u32 / 2) {
                return None;
            }
            let _ = shift;
            (if *n == 1 { "lbzx" } else { "lhzx" }, t, b, *n, idx)
        }
    };
    let shift = match &v {
        V::Load(..) => 0,
        _ => {
            let (_, rest) = terms(&v);
            match &rest[0] {
                V::Shl(_, s) => *s,
                _ => 0,
            }
        }
    };
    let (r, at, _, mask) = idx;
    let (count, how) = match (mask, bound(a, start, r, at)) {
        (_, Some(b)) => (mask.map_or(b, |m| b.min(m + 1)), "cmplwi"),
        (Some(m), None) if m < 0x1000 => (m + 1, "mask"),
        // An absolute table right after the bctr: as long as entries are code.
        _ if n == 4 && table > bctr && table <= bctr + 64 => {
            let mut k = 0;
            while k < 1024 {
                match read(a, table.wrapping_add(4 * k), 4) {
                    Some(e) if e >= start && e < table + 0x10000 && a.image.is_code(e) && a.insn(e).is_some() => k += 1,
                    _ => break,
                }
            }
            if k < 2 {
                return None;
            }
            (k, "inline")
        }
        _ => return None,
    };
    if count == 0 || count > 4096 {
        return None;
    }
    let mut targets = Vec::with_capacity(count as usize);
    for k in 0..count {
        let e = read(a, table.wrapping_add(k * n as u32), n)?;
        let t = if n == 4 { e } else { base.wrapping_add(e << shift) };
        if !a.image.is_code(t) || a.insn(t).is_none() {
            // A mask only bounds the index: the table may be shorter.
            if how == "mask" && k >= 2 {
                break;
            }
            return None;
        }
        targets.push(t);
    }
    Some(JumpTable { bctr, kind, table, base, bound: how, targets })
}

/// A byte-offset switch whose table or index can't be bounded (a 2-D table,
/// an index from a call): `B + (byte << s)` can only reach 256 places, so
/// every one inside the function is a target. Extra targets are harmless
/// (just more match arms).
pub fn byte_range(a: &Analysis, start: u32, end: u32, bctr: u32) -> Option<JumpTable> {
    let v = ctr_value(a, start, bctr)?;
    let (b, rest) = terms(&v);
    if b == 0 || rest.len() != 1 {
        return None;
    }
    let (load, shift) = match &rest[0] {
        V::Shl(x, s) => (&**x, *s),
        x => (x, 0),
    };
    let V::Load(1, _) = load else { return None };
    if shift > 2 {
        return None;
    }
    let targets: Vec<u32> = (0..256u32)
        .map(|e| b.wrapping_add(e << shift))
        .filter(|&t| t & 3 == 0 && t >= start && t < end && a.insn(t).is_some())
        .collect();
    if targets.len() < 2 {
        return None;
    }
    Some(JumpTable { bctr, kind: "lbzx", table: 0, base: b, bound: "byte range", targets })
}

/// Why a `bctr` with no table found still looks like a table (a load
/// indexed by a register from a constant base), or None (an indirect call).
pub fn looks_like_table(a: &Analysis, start: u32, bctr: u32) -> Option<String> {
    let v = ctr_value(a, start, bctr)?;
    // A word loaded from an array of function pointers in data: an
    // indirect call, not a switch.
    // Entries (at the index stride) are null or function starts.
    if let V::Load(4, ea) = &v {
        let (c, rest) = terms(ea);
        let stride = match rest.as_slice() {
            [V::Shl(_, s)] if *s >= 2 && *s <= 5 => 1u32 << s,
            _ => 4,
        };
        let lead: Vec<u32> = (0..16)
            .map_while(|k| a.image.word(c.wrapping_add(k * stride)).filter(|&w| w == 0 || a.function_at(w).is_some()))
            .collect();
        let fns = lead.iter().filter(|&&w| w != 0).count();
        if c != 0 && !a.image.is_code(c) && (fns >= 2 || lead.first().is_some_and(|&w| w != 0)) {
            return None;
        }
    }
    fn has_const_indexed_load(v: &V) -> bool {
        match v {
            V::Load(_, ea) => {
                let (c, rest) = terms(ea);
                (c != 0 && !rest.is_empty() && rest.iter().all(|t| index_of(t).is_some())) || has_const_indexed_load(ea)
            }
            V::Add(xs) => xs.iter().any(has_const_indexed_load),
            V::Shl(x, _) | V::Mask(x, ..) => has_const_indexed_load(x),
            _ => false,
        }
    }
    has_const_indexed_load(&v).then(|| format!("{v:?}"))
}
