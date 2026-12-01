//! Static analysis of the guest image for the recompiler:
//! - function boundaries: .pdata, plus `bl`/tail-`b` targets (extents by
//!   following the control flow), plus `functions` overrides in itc.toml;
//! - MSVC's save/restore helpers (`__savegprlr_14` ...) by byte pattern;
//! - setjmp/longjmp by pattern;
//! - jump tables by dataflow back from every `bctr` (`jumptable`);
//! - labels (branch targets) per function, and the label checker: every
//!   branch stays inside its function, or tail-calls a function start.

pub mod config;
pub mod jumptable;

use anyhow::Result;
use ppc::{Insn, Op};
use std::collections::{BTreeMap, BTreeSet};

pub use config::Config;

/// What the analysis needs from the executable.
pub struct RawImage {
    /// Load address of `bytes`.
    pub base: u32,
    pub bytes: Vec<u8>,
    /// Executable ranges `[start, end)`.
    pub code: Vec<(u32, u32)>,
    pub entry: u32,
    /// .pdata: (begin, size in bytes).
    pub pdata: Vec<(u32, u32)>,
    /// Import thunks: address -> "lib::name".
    pub thunks: BTreeMap<u32, String>,
}

/// The guest image: base address and bytes.
pub struct Image {
    pub base: u32,
    pub bytes: Vec<u8>,
    /// Executable ranges `[start, end)`.
    pub code: Vec<(u32, u32)>,
}

impl Image {
    pub fn word(&self, a: u32) -> Option<u32> {
        let o = a.checked_sub(self.base)? as usize;
        let b = self.bytes.get(o..o + 4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub fn is_code(&self, a: u32) -> bool {
        a & 3 == 0 && self.code.iter().any(|&(s, e)| a >= s && a < e)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Pdata,
    Config,
    /// Found as the target of a `bl`, a tail `b`, or the entry point.
    Call,
    /// A call or branch target inside another function (MSVC funclets for
    /// `__finally` / `catch`, entered with `bl` and r12 = the parent's
    /// frame): a separate function from there to the parent's end,
    /// overlapping it.
    Entry,
}

#[derive(Clone, Debug)]
pub struct Function {
    pub addr: u32,
    /// Exclusive.
    pub end: u32,
    pub source: Source,
    /// Addresses that need a `match` arm: the entry, every branch or jump
    /// table target inside the function, every setjmp resume point.
    pub labels: BTreeSet<u32>,
}

impl Function {
    pub fn contains(&self, a: u32) -> bool {
        a >= self.addr && a < self.end
    }
    pub fn insns(&self) -> usize {
        ((self.end - self.addr) / 4) as usize
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelperKind {
    SaveGprLr,
    RestGprLr,
    SaveFpr,
    RestFpr,
    SaveVmx,
    RestVmx,
}

/// A save/restore helper: entries anywhere in `[start, end)`, the last
/// instruction is the `blr`. Calls to it are inlined.
#[derive(Clone, Copy, Debug)]
pub struct Helper {
    pub start: u32,
    pub end: u32,
    pub kind: HelperKind,
    /// First register saved/restored at `start` (14 or 64).
    pub first_reg: u32,
}

#[derive(Clone, Debug)]
pub struct JumpTable {
    pub bctr: u32,
    /// "lwzx" (absolute words), "lbzx"/"lhzx" (offsets from a base), or "config".
    pub kind: &'static str,
    pub table: u32,
    pub base: u32,
    /// Entry count, and how it was found ("cmplwi", "mask", "config").
    pub bound: &'static str,
    pub targets: Vec<u32>,
}

pub struct Analysis {
    pub image: Image,
    pub entry: u32,
    pub pdata_count: usize,
    pub functions: Vec<Function>,
    pub helpers: Vec<Helper>,
    /// Import thunk address -> name.
    pub thunks: BTreeMap<u32, String>,
    pub jump_tables: BTreeMap<u32, JumpTable>,
    pub setjmp: Option<u32>,
    pub longjmp: Option<u32>,
    /// `bl setjmp` call sites.
    pub setjmp_sites: Vec<u32>,
    /// bctr that look like a table but whose table wasn't resolved.
    pub unresolved_bctr: Vec<(u32, String)>,
    /// Indirect tail calls (`bctr` through a function pointer), for the report.
    pub indirect_bctr: usize,
    pub label_failures: Vec<String>,
    /// Words in functions that don't decode (and aren't in invalid_instructions).
    pub invalid_in_functions: Vec<(u32, u32)>,
    /// Non-zero runs of words outside every function, thunk and helper.
    pub uncovered: Vec<(u32, u32)>,
    pub invalid_ranges: Vec<(u32, u32)>,
}

pub fn branch_unconditional(bo: u32) -> bool {
    bo & 0x14 == 0x14
}

impl Analysis {
    pub fn insn(&self, a: u32) -> Option<Insn> {
        if self.is_invalid(a) {
            return None;
        }
        ppc::decode(self.image.word(a)?)
    }
    pub fn is_invalid(&self, a: u32) -> bool {
        self.invalid_ranges.iter().any(|&(s, e)| a >= s && a < e)
    }
    pub fn helper_at(&self, a: u32) -> Option<&Helper> {
        self.helpers.iter().find(|h| a >= h.start && a < h.end)
    }
    /// The function starting exactly at `a`.
    pub fn function_at(&self, a: u32) -> Option<&Function> {
        self.functions.binary_search_by_key(&a, |f| f.addr).ok().map(|i| &self.functions[i])
    }
    /// The function containing `a`.
    pub fn function_containing(&self, a: u32) -> Option<&Function> {
        let i = self.functions.partition_point(|f| f.addr <= a);
        if i == 0 {
            return None;
        }
        let f = &self.functions[i - 1];
        f.contains(a).then_some(f)
    }

    pub fn run(xex: &xex::Xex, cfg: &Config) -> Result<Analysis> {
        let raw = RawImage {
            base: xex.base,
            bytes: xex.image.clone(),
            code: xex.code_ranges().into_iter().map(|(s, n)| (s, s + n)).collect(),
            entry: xex.entry,
            pdata: xex.pdata.iter().map(|p| (p.begin, p.size)).collect(),
            thunks: xex
                .thunks()
                .map(|(t, l, i)| {
                    (t, format!("{}::{}", l.name.trim_end_matches(".xex").trim_end_matches(".exe"), i.display_name()))
                })
                .collect(),
        };
        Analysis::run_raw(raw, cfg)
    }

    /// The analysis of a bare image (the XEX's, or a synthetic one in tests).
    pub fn run_raw(raw: RawImage, cfg: &Config) -> Result<Analysis> {
        let image = Image { base: raw.base, bytes: raw.bytes, code: raw.code };
        let mut a = Analysis {
            image,
            entry: raw.entry,
            pdata_count: raw.pdata.len(),
            functions: Vec::new(),
            helpers: Vec::new(),
            thunks: raw.thunks,
            jump_tables: BTreeMap::new(),
            setjmp: None,
            longjmp: None,
            setjmp_sites: Vec::new(),
            unresolved_bctr: Vec::new(),
            indirect_bctr: 0,
            label_failures: Vec::new(),
            invalid_in_functions: Vec::new(),
            uncovered: Vec::new(),
            invalid_ranges: cfg.invalid_instructions.iter().map(|r| (r.start, r.end)).collect(),
        };
        a.find_helpers();
        a.find_functions(&raw.pdata, raw.entry, cfg);
        a.find_setjmp();
        a.find_tables_and_labels(cfg);
        a.check_labels();
        a.find_uncovered();
        a.check_config(cfg)?;
        Ok(a)
    }

    /// The helper and setjmp addresses recorded in itc.toml must match what
    /// was detected (they document the binary; a mismatch means the pattern
    /// search or the config is wrong).
    fn check_config(&self, cfg: &Config) -> Result<()> {
        let mut bad = Vec::new();
        if let Some(h) = &cfg.helpers {
            let want = [
                (h.savegprlr_14, HelperKind::SaveGprLr, 14),
                (h.restgprlr_14, HelperKind::RestGprLr, 14),
                (h.savefpr_14, HelperKind::SaveFpr, 14),
                (h.restfpr_14, HelperKind::RestFpr, 14),
                (h.savevmx_14, HelperKind::SaveVmx, 14),
                (h.restvmx_14, HelperKind::RestVmx, 14),
                (h.savevmx_64, HelperKind::SaveVmx, 64),
                (h.restvmx_64, HelperKind::RestVmx, 64),
            ];
            for (addr, kind, first) in want {
                let Some(addr) = addr else { continue };
                let found = self.helpers.iter().find(|x| x.kind == kind && x.first_reg == first).map(|x| x.start);
                if found != Some(addr) {
                    bad.push(format!("helper {kind:?} {first}: config {addr:08X}, detected {found:08X?}"));
                }
            }
        }
        if let Some(sj) = &cfg.setjmp {
            if sj.setjmp.is_some() && sj.setjmp != self.setjmp {
                bad.push(format!("setjmp: config {:08X?}, detected {:08X?}", sj.setjmp, self.setjmp));
            }
            if sj.longjmp.is_some() && sj.longjmp != self.longjmp {
                bad.push(format!("longjmp: config {:08X?}, detected {:08X?}", sj.longjmp, self.longjmp));
            }
        }
        if !bad.is_empty() {
            anyhow::bail!("itc.toml does not match the binary:\n  {}", bad.join("\n  "));
        }
        Ok(())
    }

    fn find_helpers(&mut self) {
        // (first word, second word or 0, kind, first register)
        const PATTERNS: &[(u32, u32, HelperKind, u32)] = &[
            (0xF9C1_FF68, 0, HelperKind::SaveGprLr, 14), // std r14,-0x98(r1)
            (0xE9C1_FF68, 0, HelperKind::RestGprLr, 14), // ld r14,-0x98(r1)
            (0xD9C1_FF70, 0, HelperKind::SaveFpr, 14),   // stfd f14,-0x90(r1)
            (0xD9CC_FF70, 0, HelperKind::SaveFpr, 14),   // stfd f14,-0x90(r12)
            (0xC9C1_FF70, 0, HelperKind::RestFpr, 14),   // lfd f14,-0x90(r1)
            (0xC9CC_FF70, 0, HelperKind::RestFpr, 14),   // lfd f14,-0x90(r12)
            (0x3960_FEE0, 0x7DCB_61CE, HelperKind::SaveVmx, 14), // li r11,-0x120; stvx v14,r11,r12
            (0x3960_FEE0, 0x7DCB_60CE, HelperKind::RestVmx, 14), // li r11,-0x120; lvx v14,r11,r12
            (0x3960_FC00, 0x100B_61CB, HelperKind::SaveVmx, 64), // li r11,-0x400; stvx128 v64,r11,r12
            (0x3960_FC00, 0x100B_60CB, HelperKind::RestVmx, 64), // li r11,-0x400; lvx128 v64,r11,r12
        ];
        let code = self.image.code.clone();
        for (s, e) in code {
            let mut p = s;
            while p < e {
                let w = self.image.word(p).unwrap_or(0);
                if let Some(&(_, _, kind, first)) =
                    PATTERNS.iter().find(|&&(w0, w1, _, _)| w0 == w && (w1 == 0 || self.image.word(p + 4) == Some(w1)))
                {
                    // Extend to the blr.
                    let mut q = p;
                    while q < e && self.image.word(q) != Some(0x4E80_0020) {
                        q += 4;
                    }
                    self.helpers.push(Helper { start: p, end: q + 4, kind, first_reg: first });
                    p = q + 4;
                    continue;
                }
                p += 4;
            }
        }
    }

    fn in_helper_or_thunk(&self, a: u32) -> bool {
        self.helper_at(a).is_some() || self.thunks.range(..=a).next_back().is_some_and(|(&t, _)| a < t + 16)
    }

    fn find_functions(&mut self, pdata: &[(u32, u32)], entry: u32, cfg: &Config) {
        let mut funcs: BTreeMap<u32, (u32, Source)> = BTreeMap::new();
        for &(begin, size) in pdata {
            if self.helper_at(begin).is_some() || size == 0 {
                continue;
            }
            funcs.insert(begin, (begin + size, Source::Pdata));
        }
        for o in &cfg.functions {
            // An override replaces whatever it overlaps.
            let end = o.address + o.size;
            let overlapped: Vec<u32> = funcs
                .range(..end)
                .filter(|&(&s, &(e, _))| s < end && e > o.address)
                .map(|(&s, _)| s)
                .collect();
            for s in overlapped {
                funcs.remove(&s);
            }
            funcs.insert(o.address, (end, Source::Config));
        }
        let fixed: BTreeSet<u32> = cfg.functions.iter().map(|o| o.address).collect();
        let mut pending: Vec<u32> = vec![entry];
        let mut scanned: BTreeSet<u32> = BTreeSet::new();
        loop {
            // Scan every not-yet-scanned function for call / tail targets.
            let todo: Vec<(u32, u32)> =
                funcs.iter().filter(|(s, _)| !scanned.contains(*s)).map(|(&s, &(e, _))| (s, e)).collect();
            for (s, e) in todo {
                scanned.insert(s);
                let mut p = s;
                while p < e {
                    if let Some(i) = self.insn(p) {
                        match i.op {
                            Op::B => {
                                let t = i.target(p);
                                if i.lk() || t < s || t >= e {
                                    pending.push(t);
                                }
                            }
                            Op::Bc => {
                                let t = i.target(p);
                                if i.lk() || t < s || t >= e {
                                    pending.push(t);
                                }
                            }
                            _ => {}
                        }
                    }
                    p += 4;
                }
            }
            let targets = std::mem::take(&mut pending);
            if !self.add_functions(&mut funcs, targets) {
                // Code nothing calls directly (vtables, callbacks, leaf
                // functions without .pdata): every non-zero run between
                // functions starts one.
                let gaps = self.gaps(&funcs);
                if !self.add_functions(&mut funcs, gaps) {
                    break;
                }
            }
        }
        let _ = fixed;
        // Calls and branches into the middle of a function.
        let mut entries: BTreeMap<u32, u32> = BTreeMap::new();
        for (&s, &(e, _)) in &funcs {
            for p in (s..e).step_by(4) {
                let Some(i) = self.insn(p) else { continue };
                if !matches!(i.op, Op::B | Op::Bc) {
                    continue;
                }
                let t = i.target(p);
                if !(i.lk() || t < s || t >= e) || t == p + 4 || funcs.contains_key(&t) {
                    continue;
                }
                if !self.image.is_code(t) || self.in_helper_or_thunk(t) || self.is_invalid(t) {
                    continue;
                }
                if let Some((_, &(pe, _))) = funcs.range(..t).next_back().filter(|(_, (pe, _))| t < *pe) {
                    entries.insert(t, pe);
                }
            }
        }
        for (t, pe) in entries {
            funcs.insert(t, (pe, Source::Entry));
        }
        self.functions = funcs
            .into_iter()
            .map(|(addr, (end, source))| Function { addr, end, source, labels: BTreeSet::new() })
            .collect();
    }

    /// Add functions at `targets` (not already inside one); true if any was added.
    fn add_functions(&self, funcs: &mut BTreeMap<u32, (u32, Source)>, targets: Vec<u32>) -> bool {
        let mut added = false;
        for t in targets {
            if !self.image.is_code(t) || self.in_helper_or_thunk(t) || self.is_invalid(t) {
                continue;
            }
            // Inside an existing function: a label (checked later).
            if funcs.range(..=t).next_back().is_some_and(|(_, &(fe, _))| t < fe) {
                continue;
            }
            // `bl $+4` (reads the PC): not a function.
            if self.image.word(t.wrapping_sub(4)).and_then(ppc::decode).is_some_and(|i| {
                i.op == Op::B && i.lk() && i.target(t - 4) == t
            }) {
                continue;
            }
            let limit = funcs.range(t + 1..).next().map(|(&s, _)| s).unwrap_or(u32::MAX);
            let limit = self.image.code.iter().find(|&&(s, e)| t >= s && t < e).map(|&(_, e)| e.min(limit)).unwrap();
            let end = self.flow_extent(t, limit, funcs);
            funcs.insert(t, (end, Source::Call));
            added = true;
        }
        added
    }

    /// The first word of every run of non-zero words outside functions,
    /// helpers, thunks and invalid ranges.
    fn gaps(&self, funcs: &BTreeMap<u32, (u32, Source)>) -> Vec<u32> {
        let mut out = Vec::new();
        for &(s, e) in &self.image.code {
            let mut p = s;
            let mut prev_covered = true;
            while p < e {
                if let Some((_, &(fe, _))) = funcs.range(..=p).next_back().filter(|(_, (fe, _))| p < *fe) {
                    p = fe;
                    prev_covered = true;
                    continue;
                }
                let w = self.image.word(p).unwrap_or(0);
                let skip = w == 0 || self.in_helper_or_thunk(p) || self.is_invalid(p);
                if !skip && prev_covered {
                    out.push(p);
                }
                prev_covered = skip;
                p += 4;
            }
        }
        out
    }

    /// The extent of a function without .pdata: every instruction reachable
    /// from `start` without leaving `[start, limit)` (tail branches to other
    /// functions end a path).
    fn flow_extent(&self, start: u32, limit: u32, funcs: &BTreeMap<u32, (u32, Source)>) -> u32 {
        let mut seen: BTreeSet<u32> = BTreeSet::new();
        let mut work = vec![start];
        let mut end = start + 4;
        while let Some(p) = work.pop() {
            if p < start || p >= limit || !seen.insert(p) {
                continue;
            }
            let Some(i) = self.insn(p) else { continue };
            end = end.max(p + 4);
            let other = |t: u32| t != start && (funcs.contains_key(&t) || self.in_helper_or_thunk(t));
            match i.op {
                Op::B if !i.lk() => {
                    let t = i.target(p);
                    if !other(t) {
                        work.push(t);
                    }
                }
                Op::Bc if !i.lk() => {
                    let t = i.target(p);
                    if !other(t) {
                        work.push(t);
                    }
                    if !branch_unconditional(i.bo()) {
                        work.push(p + 4);
                    }
                }
                Op::Bclr if !i.lk() => {
                    if !branch_unconditional(i.bo()) {
                        work.push(p + 4);
                    }
                }
                Op::Bcctr if !i.lk() => {
                    if branch_unconditional(i.bo()) {
                        if let Some(jt) = jumptable::find(self, start, p) {
                            work.extend(jt.targets.iter().copied().filter(|&t| !other(t)));
                        }
                    } else {
                        work.push(p + 4);
                    }
                }
                Op::Tw | Op::Td if i.to() == 31 => {} // unconditional trap
                _ => work.push(p + 4),
            }
        }
        end
    }

    fn find_setjmp(&mut self) {
        // setjmp: `mfcr r4` then `stfd f14,0(r3)`; longjmp: `ld r1,0x90(r7)` and `mtcrf 0xFF,r4`.
        for f in &self.functions {
            let words: Vec<u32> = (f.addr..f.end).step_by(4).map(|a| self.image.word(a).unwrap_or(0)).collect();
            if words.windows(2).any(|w| w == [0x7C80_0026, 0xD9C3_0000]) {
                self.setjmp = Some(f.addr);
            }
            if words.contains(&0xE827_0090) && words.contains(&0x7C8F_F120) {
                self.longjmp = Some(f.addr);
            }
        }
    }

    fn find_tables_and_labels(&mut self, cfg: &Config) {
        let overrides: BTreeMap<u32, &config::SwitchOverride> = cfg.switch_overrides.iter().map(|s| (s.bctr, s)).collect();
        let mut tables: BTreeMap<u32, JumpTable> = BTreeMap::new();
        let mut unresolved = Vec::new();
        let mut indirect = 0;
        let mut sites = Vec::new();
        let mut invalid = Vec::new();
        let mut labels_all = Vec::new();
        for f in &self.functions {
            // An entry overlaps its parent (earlier in the list): only its labels are new.
            let dup = f.source == Source::Entry;
            let mut labels = BTreeSet::from([f.addr]);
            for p in (f.addr..f.end).step_by(4) {
                let Some(i) = self.insn(p) else {
                    if !dup && !self.is_invalid(p) {
                        invalid.push((p, self.image.word(p).unwrap_or(0)));
                    }
                    continue;
                };
                match i.op {
                    Op::B | Op::Bc => {
                        let t = i.target(p);
                        if i.lk() {
                            if Some(t) == self.setjmp {
                                if !dup {
                                    sites.push(p);
                                }
                                labels.insert(p + 4);
                            }
                        } else if f.contains(t) {
                            labels.insert(t);
                        }
                    }
                    Op::Bcctr if !i.lk() && dup => {
                        if let Some(jt) = tables.get(&p) {
                            labels.extend(jt.targets.iter().copied().filter(|&t| f.contains(t)));
                        }
                    }
                    Op::Bcctr if !i.lk() => {
                        if let Some(o) = overrides.get(&p) {
                            labels.extend(o.targets.iter().copied().filter(|&t| f.contains(t)));
                            tables.insert(p, JumpTable {
                                bctr: p,
                                kind: "config",
                                table: 0,
                                base: 0,
                                bound: "config",
                                targets: o.targets.clone(),
                            });
                        } else if let Some(jt) =
                            jumptable::find(self, f.addr, p).or_else(|| jumptable::byte_range(self, f.addr, f.end, p))
                        {
                            labels.extend(jt.targets.iter().copied().filter(|&t| f.contains(t)));
                            tables.insert(p, jt);
                        } else if let Some(why) = jumptable::looks_like_table(self, f.addr, p) {
                            unresolved.push((p, why));
                        } else {
                            indirect += 1;
                        }
                    }
                    _ => {}
                }
            }
            labels_all.push(labels);
        }
        for (f, l) in self.functions.iter_mut().zip(labels_all) {
            f.labels = l;
        }
        self.jump_tables = tables;
        self.unresolved_bctr = unresolved;
        self.indirect_bctr = indirect;
        self.setjmp_sites = sites;
        self.invalid_in_functions = invalid;
    }

    /// Every branch must stay in its function, or go to a function start
    /// (tail call), a helper, or a thunk.
    fn check_labels(&mut self) {
        let mut fails = Vec::new();
        for f in &self.functions {
            for p in (f.addr..f.end).step_by(4) {
                let Some(i) = self.insn(p) else { continue };
                let targets: Vec<u32> = match i.op {
                    Op::B | Op::Bc if !i.lk() => vec![i.target(p)],
                    Op::Bcctr if !i.lk() => self.jump_tables.get(&p).map(|j| j.targets.clone()).unwrap_or_default(),
                    _ => continue,
                };
                for t in targets {
                    if f.contains(t) {
                        if self.insn(t).is_none() {
                            fails.push(format!("{:08X} in sub_{:08X}: branch to undecodable {t:08X}", p, f.addr));
                        }
                        continue;
                    }
                    if self.function_at(t).is_some() || self.helper_at(t).is_some() || self.thunks.contains_key(&t) {
                        continue;
                    }
                    let into = self.function_containing(t).map(|g| format!("sub_{:08X}", g.addr)).unwrap_or("nothing".into());
                    fails.push(format!("{:08X} in sub_{:08X}: branch to {t:08X} inside {into}", p, f.addr));
                }
            }
        }
        self.label_failures = fails;
    }

    fn find_uncovered(&mut self) {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        let code = self.image.code.clone();
        for (s, e) in code {
            let mut fi = self.functions.partition_point(|f| f.end <= s);
            let mut p = s;
            while p < e {
                while fi < self.functions.len() && self.functions[fi].end <= p {
                    fi += 1;
                }
                if fi < self.functions.len() && self.functions[fi].contains(p) {
                    p = self.functions[fi].end;
                    continue;
                }
                let w = self.image.word(p).unwrap_or(0);
                if w != 0 && !self.in_helper_or_thunk(p) && !self.is_invalid(p) {
                    match runs.last_mut() {
                        Some(r) if r.1 == p => r.1 = p + 4,
                        _ => runs.push((p, p + 4)),
                    }
                }
                p += 4;
            }
        }
        self.uncovered = runs;
    }
}

/// GPRs an instruction writes: (main destination, update-form base).
pub fn gpr_writes(i: &Insn) -> [Option<usize>; 2] {
    use Op::*;
    let rd = Some(i.rd());
    let ra = Some(i.ra());
    match i.op {
        Addi | Addis | Addic | AddicRc | Subfic | Mulli | Add | Addc | Adde | Addme | Addze | Subf | Subfc | Subfe
        | Subfme | Subfze | Neg | Mullw | Mulhw | Mulhwu | Mulld | Mulhd | Mulhdu | Divw | Divwu | Divd | Divdu
        | Lbz | Lbzx | Lhz | Lhzx | Lha | Lhax | Lwz | Lwzx | Lwa | Lwax | Ld | Ldx | Lhbrx | Lwbrx | Ldbrx | Lwarx
        | Ldarx | Mfcr | Mfocrf | Mfspr | Mftb | Mfmsr => [rd, None],
        Lbzu | Lbzux | Lhzu | Lhzux | Lhau | Lhaux | Lwzu | Lwzux | Lwaux | Ldu | Ldux => [rd, ra],
        Stbu | Stbux | Sthu | Sthux | Stwu | Stwux | Stdu | Stdux | Lfsu | Lfsux | Lfdu | Lfdux | Stfsu | Stfsux
        | Stfdu | Stfdux => [ra, None],
        Andi | Andis | Ori | Oris | Xori | Xoris | And | Andc | Or | Orc | Xor | Nand | Nor | Eqv | Extsb | Extsh
        | Extsw | Cntlzw | Cntlzd | Rlwinm | Rlwimi | Rlwnm | Rldicl | Rldicr | Rldic | Rldimi | Rldcl | Rldcr | Slw
        | Srw | Sraw | Srawi | Sld | Srd | Srad | Sradi => [ra, None],
        Lmw | Lswi | Lswx => [Some(32), None], // many: treat as "unknown"
        _ => [None, None],
    }
}
