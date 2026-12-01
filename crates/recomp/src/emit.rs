//! Per-instruction semantics: one Xenon instruction to Rust statements.
//! Control flow (branches) is handled by `func.rs`; everything else is here.

use ppc::{Insn, Op};
use std::fmt::Write;

pub fn r(n: usize) -> String {
    format!("ctx.r[{n}]")
}


fn hex(v: u32) -> String {
    if v < 10 { format!("{v}") } else { format!("0x{v:X}") }
}

/// `x.wrapping_add(k)` with k a signed immediate, as readable Rust.
fn add_imm(x: &str, k: i64, ty: &str) -> String {
    if k == 0 {
        x.to_string()
    } else if k < 0 {
        format!("{x}.wrapping_sub({}{ty})", hex_u64(k.unsigned_abs()))
    } else {
        format!("{x}.wrapping_add({}{ty})", hex_u64(k as u64))
    }
}

fn hex_u64(v: u64) -> String {
    if v < 10 { format!("{v}") } else { format!("0x{v:X}") }
}

/// Effective address of a D-form access.
pub fn ea_d(ra: usize, d: i32) -> String {
    if ra == 0 { format!("0x{:X}u32", d as u32) } else { add_imm(&format!("(ctx.r[{ra}] as u32)"), d as i64, "") }
}

/// Effective address of an X-form access.
pub fn ea_x(ra: usize, rb: usize) -> String {
    if ra == 0 { format!("(ctx.r[{rb}] as u32)") } else { format!("(ctx.r[{ra}] as u32).wrapping_add(ctx.r[{rb}] as u32)") }
}

fn crbit(b: u32) -> String {
    format!("ctx.cr[{}].{}", b / 4, ["lt", "gt", "eq", "so"][(b % 4) as usize])
}

/// 64-bit mask of bits mb..=me (IBM numbering).
pub fn mask64(mb: u32, me: u32) -> u64 {
    let a = u64::MAX >> mb;
    let b = u64::MAX << (63 - me);
    if mb <= me { a & b } else { a | b }
}

pub struct Ctx<'a> {
    pub out: &'a mut String,
    /// Untranslated opcodes, for the report.
    pub untranslated: &'a mut std::collections::BTreeMap<String, usize>,
}

impl Ctx<'_> {
    fn line(&mut self, s: &str) {
        self.out.push_str(s);
        self.out.push('\n');
    }
    fn rc(&mut self, i: &Insn, reg: usize) {
        if i.rc {
            self.line(&format!("ctx.cr[0] = rc0(ctx.r[{reg}], ctx.xer.so);"));
        }
    }
    fn frc(&mut self, i: &Insn) {
        if i.rc {
            self.line("ctx.cr[1] = fpscr_cr1(ctx.fpscr);");
        }
    }

    /// Emit a non-branch instruction. Returns false if untranslated.
    pub fn insn(&mut self, addr: u32, i: &Insn) -> bool {
        use Op::*;
        let (d, a, b) = (i.rd(), i.ra(), i.rb());
        let s = d;
        let ok = match i.op {
            // ---------------- integer arithmetic ----------------
            Addi => {
                let v = if a == 0 { format!("0x{:X}u64", i.simm() as i64 as u64) } else { add_imm(&r(a), i.simm() as i64, "u64") };
                self.line(&format!("ctx.r[{d}] = {v};"));
                true
            }
            Addis => {
                let k = (i.simm() as i64) << 16;
                let v = if a == 0 { format!("0x{:X}u64", k as u64) } else { add_imm(&r(a), k, "u64") };
                self.line(&format!("ctx.r[{d}] = {v};"));
                true
            }
            Addic | AddicRc => {
                self.line(&format!("(ctx.r[{d}], ctx.xer.ca) = addc32(ctx.r[{a}], 0x{:X}u64, 0);", i.simm() as i64 as u64));
                if i.op == AddicRc {
                    self.line(&format!("ctx.cr[0] = rc0(ctx.r[{d}], ctx.xer.so);"));
                }
                true
            }
            Subfic => {
                self.line(&format!("(ctx.r[{d}], ctx.xer.ca) = addc32(!ctx.r[{a}], 0x{:X}u64, 1);", i.simm() as i64 as u64));
                true
            }
            Mulli => {
                self.line(&format!("ctx.r[{d}] = ctx.r[{a}].wrapping_mul(0x{:X}u64);", i.simm() as i64 as u64));
                true
            }
            Add | Subf | Neg | Addc | Adde | Addze | Addme | Subfc | Subfe | Subfze | Subfme => {
                // (x, y, carry-in) of x + y + c, and whether CA is written.
                let (x, y, c, ca) = match i.op {
                    Add => (r(a), r(b), "0".to_string(), false),
                    Subf => (format!("!{}", r(a)), r(b), "1".into(), false),
                    Neg => (format!("!{}", r(a)), "0u64".into(), "1".into(), false),
                    Addc => (r(a), r(b), "0".into(), true),
                    Adde => (r(a), r(b), "ctx.xer.ca".into(), true),
                    Addze => (r(a), "0u64".into(), "ctx.xer.ca".into(), true),
                    Addme => (r(a), "0xFFFF_FFFF_FFFF_FFFFu64".into(), "ctx.xer.ca".into(), true),
                    Subfc => (format!("!{}", r(a)), r(b), "1".into(), true),
                    Subfe => (format!("!{}", r(a)), r(b), "ctx.xer.ca".into(), true),
                    Subfze => (format!("!{}", r(a)), "0u64".into(), "ctx.xer.ca".into(), true),
                    _ => (format!("!{}", r(a)), "0xFFFF_FFFF_FFFF_FFFFu64".into(), "ctx.xer.ca".into(), true),
                };
                if i.oe {
                    self.line(&format!(
                        "{{ let ov = addo32({x}, {y}, {c}); ctx.xer.ov = ov; ctx.xer.so |= ov; }}"
                    ));
                }
                if ca {
                    self.line(&format!("(ctx.r[{d}], ctx.xer.ca) = addc32({x}, {y}, {c});"));
                } else {
                    match i.op {
                        Add => self.line(&format!("ctx.r[{d}] = ctx.r[{a}].wrapping_add(ctx.r[{b}]);")),
                        Subf => self.line(&format!("ctx.r[{d}] = ctx.r[{b}].wrapping_sub(ctx.r[{a}]);")),
                        _ => self.line(&format!("ctx.r[{d}] = ctx.r[{a}].wrapping_neg();")),
                    }
                }
                self.rc(i, d);
                true
            }
            Mullw => {
                if i.oe {
                    self.line(&format!("{{ let ov = mullwo(ctx.r[{a}], ctx.r[{b}]); ctx.xer.ov = ov; ctx.xer.so |= ov; }}"));
                }
                self.line(&format!("ctx.r[{d}] = ((ctx.r[{a}] as i32 as i64) * (ctx.r[{b}] as i32 as i64)) as u64;"));
                self.rc(i, d);
                true
            }
            Mulld => {
                self.line(&format!("ctx.r[{d}] = ctx.r[{a}].wrapping_mul(ctx.r[{b}]);"));
                self.rc(i, d);
                true
            }
            Mulhw | Mulhwu | Mulhd | Mulhdu | Divw | Divwu | Divd | Divdu => {
                let f = i.op.name();
                if i.oe {
                    let ovf = match i.op {
                        Divw => format!("divwo(ctx.r[{a}], ctx.r[{b}])"),
                        Divwu => format!("((ctx.r[{b}] as u32) == 0) as u8"),
                        Divd => format!("(ctx.r[{b}] == 0 || (ctx.r[{a}] == 1u64 << 63 && ctx.r[{b}] == u64::MAX)) as u8"),
                        _ => format!("(ctx.r[{b}] == 0) as u8"),
                    };
                    self.line(&format!("{{ let ov = {ovf}; ctx.xer.ov = ov; ctx.xer.so |= ov; }}"));
                }
                self.line(&format!("ctx.r[{d}] = {f}(ctx.r[{a}], ctx.r[{b}]);"));
                self.rc(i, d);
                true
            }
            // ---------------- compare ----------------
            Cmpi => {
                let x = if i.l64() { format!("ctx.r[{a}] as i64") } else { format!("ctx.r[{a}] as i32 as i64") };
                self.line(&format!("ctx.cr[{}] = cmps({x}, {}, ctx.xer.so);", i.crfd(), i.simm()));
                true
            }
            Cmp => {
                let (x, y) = if i.l64() {
                    (format!("ctx.r[{a}] as i64"), format!("ctx.r[{b}] as i64"))
                } else {
                    (format!("ctx.r[{a}] as i32 as i64"), format!("ctx.r[{b}] as i32 as i64"))
                };
                self.line(&format!("ctx.cr[{}] = cmps({x}, {y}, ctx.xer.so);", i.crfd()));
                true
            }
            Cmpli => {
                let x = if i.l64() { format!("ctx.r[{a}]") } else { format!("ctx.r[{a}] as u32 as u64") };
                self.line(&format!("ctx.cr[{}] = cmpu({x}, {}, ctx.xer.so);", i.crfd(), hex(i.uimm())));
                true
            }
            Cmpl => {
                let (x, y) = if i.l64() {
                    (format!("ctx.r[{a}]"), format!("ctx.r[{b}]"))
                } else {
                    (format!("ctx.r[{a}] as u32 as u64"), format!("ctx.r[{b}] as u32 as u64"))
                };
                self.line(&format!("ctx.cr[{}] = cmpu({x}, {y}, ctx.xer.so);", i.crfd()));
                true
            }
            // ---------------- logical ----------------
            Andi | Andis | Ori | Oris | Xori | Xoris => {
                let k = match i.op {
                    Andis | Oris | Xoris => i.uimm() << 16,
                    _ => i.uimm(),
                };
                let op = match i.op {
                    Andi | Andis => "&",
                    Ori | Oris => "|",
                    _ => "^",
                };
                if matches!(i.op, Ori) && k == 0 && a == s {
                    self.line("// nop");
                } else {
                    self.line(&format!("ctx.r[{a}] = ctx.r[{s}] {op} 0x{k:X}u64;"));
                }
                if matches!(i.op, Andi | Andis) {
                    self.line(&format!("ctx.cr[0] = rc0(ctx.r[{a}], ctx.xer.so);"));
                }
                true
            }
            And | Andc | Or | Orc | Xor | Nand | Nor | Eqv => {
                let e = match i.op {
                    And => format!("ctx.r[{s}] & ctx.r[{b}]"),
                    Andc => format!("ctx.r[{s}] & !ctx.r[{b}]"),
                    Or if s == b => format!("ctx.r[{s}]"),
                    Or => format!("ctx.r[{s}] | ctx.r[{b}]"),
                    Orc => format!("ctx.r[{s}] | !ctx.r[{b}]"),
                    Xor => format!("ctx.r[{s}] ^ ctx.r[{b}]"),
                    Nand => format!("!(ctx.r[{s}] & ctx.r[{b}])"),
                    Nor => format!("!(ctx.r[{s}] | ctx.r[{b}])"),
                    _ => format!("!(ctx.r[{s}] ^ ctx.r[{b}])"),
                };
                if !(i.op == Or && s == b && a == s) {
                    self.line(&format!("ctx.r[{a}] = {e};"));
                }
                self.rc(i, a);
                true
            }
            Extsb | Extsh | Extsw | Cntlzw | Cntlzd => {
                let e = match i.op {
                    Extsb => format!("ctx.r[{s}] as i8 as i64 as u64"),
                    Extsh => format!("ctx.r[{s}] as i16 as i64 as u64"),
                    Extsw => format!("ctx.r[{s}] as i32 as i64 as u64"),
                    Cntlzw => format!("(ctx.r[{s}] as u32).leading_zeros() as u64"),
                    _ => format!("ctx.r[{s}].leading_zeros() as u64"),
                };
                self.line(&format!("ctx.r[{a}] = {e};"));
                self.rc(i, a);
                true
            }
            // ---------------- rotate / shift ----------------
            Rlwinm | Rlwimi | Rlwnm => {
                let (mb, me) = (i.mb() + 32, i.me() + 32);
                let m = mask64(mb, me);
                let rot = match i.op {
                    Rlwnm => format!("rotl32x(ctx.r[{s}], (ctx.r[{b}] & 31) as u32)"),
                    _ if i.sh() == 0 && mb <= me => format!("ctx.r[{s}]"),
                    _ => format!("rotl32x(ctx.r[{s}], {})", i.sh()),
                };
                if i.op == Rlwimi {
                    self.line(&format!("ctx.r[{a}] = ({rot} & 0x{m:X}u64) | (ctx.r[{a}] & 0x{:X}u64);", !m));
                } else if i.op == Rlwinm && mb <= me && i.sh() != 0 && me == 63 - i.sh() && mb == 32 {
                    // slwi
                    self.line(&format!("ctx.r[{a}] = ((ctx.r[{s}] as u32) << {}) as u64;", i.sh()));
                } else if i.op == Rlwinm && mb <= me && i.sh() != 0 && me == 63 && mb == 64 - i.sh() {
                    // srwi
                    self.line(&format!("ctx.r[{a}] = ((ctx.r[{s}] as u32) >> {}) as u64;", 32 - i.sh()));
                } else {
                    self.line(&format!("ctx.r[{a}] = {rot} & 0x{m:X}u64;"));
                }
                self.rc(i, a);
                true
            }
            Rldicl | Rldicr | Rldic | Rldimi | Rldcl | Rldcr => {
                let sh = i.sh64();
                let mb = i.mb64();
                let rot = match i.op {
                    Rldcl | Rldcr => format!("ctx.r[{s}].rotate_left((ctx.r[{b}] & 63) as u32)"),
                    _ if sh == 0 => format!("ctx.r[{s}]"),
                    _ => format!("ctx.r[{s}].rotate_left({sh})"),
                };
                let m = match i.op {
                    Rldicl | Rldcl => mask64(mb, 63),
                    Rldicr | Rldcr => mask64(0, mb),
                    _ => mask64(mb, 63 - sh),
                };
                if i.op == Rldimi {
                    self.line(&format!("ctx.r[{a}] = ({rot} & 0x{m:X}u64) | (ctx.r[{a}] & 0x{:X}u64);", !m));
                } else if m == u64::MAX {
                    self.line(&format!("ctx.r[{a}] = {rot};"));
                } else {
                    self.line(&format!("ctx.r[{a}] = {rot} & 0x{m:X}u64;"));
                }
                self.rc(i, a);
                true
            }
            Slw | Srw | Sld | Srd => {
                self.line(&format!("ctx.r[{a}] = {}(ctx.r[{s}], ctx.r[{b}]);", i.op.name()));
                self.rc(i, a);
                true
            }
            Sraw | Srad => {
                self.line(&format!("(ctx.r[{a}], ctx.xer.ca) = {}(ctx.r[{s}], ctx.r[{b}]);", i.op.name()));
                self.rc(i, a);
                true
            }
            Srawi => {
                self.line(&format!("(ctx.r[{a}], ctx.xer.ca) = sraw(ctx.r[{s}], {});", i.sh()));
                self.rc(i, a);
                true
            }
            Sradi => {
                self.line(&format!("(ctx.r[{a}], ctx.xer.ca) = srad(ctx.r[{s}], {});", i.sh64()));
                self.rc(i, a);
                true
            }
            // ---------------- loads ----------------
            Lbz | Lhz | Lha | Lwz | Lbzu | Lhzu | Lhau | Lwzu | Ld | Ldu | Lwa => {
                let disp = if matches!(i.op, Ld | Ldu | Lwa) { i.ds() } else { i.simm() };
                let upd = matches!(i.op, Lbzu | Lhzu | Lhau | Lwzu | Ldu);
                let val = |ea: &str| match i.op {
                    Lbz | Lbzu => format!("ld8({ea}) as u64"),
                    Lhz | Lhzu => format!("ld16({ea}) as u64"),
                    Lha | Lhau => format!("ld16({ea}) as i16 as i64 as u64"),
                    Lwz | Lwzu => format!("ld32({ea}) as u64"),
                    Lwa => format!("ld32({ea}) as i32 as i64 as u64"),
                    _ => format!("ld64({ea})"),
                };
                if upd {
                    self.line(&format!("{{ let ea = {}; ctx.r[{d}] = {}; ctx.r[{a}] = ea as u64; }}", ea_d(a, disp), val("ea")));
                } else {
                    self.line(&format!("ctx.r[{d}] = {};", val(&ea_d(a, disp))));
                }
                true
            }
            Lbzx | Lhzx | Lhax | Lwzx | Lwax | Ldx | Lbzux | Lhzux | Lhaux | Lwzux | Lwaux | Ldux | Lhbrx | Lwbrx
            | Ldbrx => {
                let upd = matches!(i.op, Lbzux | Lhzux | Lhaux | Lwzux | Lwaux | Ldux);
                let val = |ea: &str| match i.op {
                    Lbzx | Lbzux => format!("ld8({ea}) as u64"),
                    Lhzx | Lhzux => format!("ld16({ea}) as u64"),
                    Lhax | Lhaux => format!("ld16({ea}) as i16 as i64 as u64"),
                    Lwzx | Lwzux => format!("ld32({ea}) as u64"),
                    Lwax | Lwaux => format!("ld32({ea}) as i32 as i64 as u64"),
                    Lhbrx => format!("ld16({ea}).swap_bytes() as u64"),
                    Lwbrx => format!("ld32({ea}).swap_bytes() as u64"),
                    Ldbrx => format!("ld64({ea}).swap_bytes()"),
                    _ => format!("ld64({ea})"),
                };
                if upd {
                    self.line(&format!("{{ let ea = {}; ctx.r[{d}] = {}; ctx.r[{a}] = ea as u64; }}", ea_x(a, b), val("ea")));
                } else {
                    self.line(&format!("ctx.r[{d}] = {};", val(&ea_x(a, b))));
                }
                true
            }
            // ---------------- stores ----------------
            Stb | Sth | Stw | Std | Stbu | Sthu | Stwu | Stdu => {
                let disp = if matches!(i.op, Std | Stdu) { i.ds() } else { i.simm() };
                let upd = matches!(i.op, Stbu | Sthu | Stwu | Stdu);
                let st = |ea: &str| match i.op {
                    Stb | Stbu => format!("st8({ea}, ctx.r[{s}] as u8)"),
                    Sth | Sthu => format!("st16({ea}, ctx.r[{s}] as u16)"),
                    Stw | Stwu => format!("st32({ea}, ctx.r[{s}] as u32)"),
                    _ => format!("st64({ea}, ctx.r[{s}])"),
                };
                if upd {
                    self.line(&format!("{{ let ea = {}; {}; ctx.r[{a}] = ea as u64; }}", ea_d(a, disp), st("ea")));
                } else {
                    self.line(&format!("{};", st(&ea_d(a, disp))));
                }
                true
            }
            Stbx | Sthx | Stwx | Stdx | Stbux | Sthux | Stwux | Stdux | Sthbrx | Stwbrx | Stdbrx => {
                let upd = matches!(i.op, Stbux | Sthux | Stwux | Stdux);
                let st = |ea: &str| match i.op {
                    Stbx | Stbux => format!("st8({ea}, ctx.r[{s}] as u8)"),
                    Sthx | Sthux => format!("st16({ea}, ctx.r[{s}] as u16)"),
                    Stwx | Stwux => format!("st32({ea}, ctx.r[{s}] as u32)"),
                    Sthbrx => format!("st16({ea}, (ctx.r[{s}] as u16).swap_bytes())"),
                    Stwbrx => format!("st32({ea}, (ctx.r[{s}] as u32).swap_bytes())"),
                    Stdbrx => format!("st64({ea}, ctx.r[{s}].swap_bytes())"),
                    _ => format!("st64({ea}, ctx.r[{s}])"),
                };
                if upd {
                    self.line(&format!("{{ let ea = {}; {}; ctx.r[{a}] = ea as u64; }}", ea_x(a, b), st("ea")));
                } else {
                    self.line(&format!("{};", st(&ea_x(a, b))));
                }
                true
            }
            Lmw => {
                let mut l = format!("{{ let ea = {};", ea_d(a, i.simm()));
                for (k, reg) in (d..32).enumerate() {
                    write!(l, " ctx.r[{reg}] = ld32(ea.wrapping_add({})) as u64;", 4 * k).unwrap();
                }
                l.push_str(" }");
                self.line(&l);
                true
            }
            Stmw => {
                let mut l = format!("{{ let ea = {};", ea_d(a, i.simm()));
                for (k, reg) in (s..32).enumerate() {
                    write!(l, " st32(ea.wrapping_add({}), ctx.r[{reg}] as u32);", 4 * k).unwrap();
                }
                l.push_str(" }");
                self.line(&l);
                true
            }
            Lswi => {
                self.line(&format!("lsw(ctx, {d}, {}, {});", ea_d(a, 0), i.nb()));
                true
            }
            Stswi => {
                self.line(&format!("stsw(ctx, {s}, {}, {});", ea_d(a, 0), i.nb()));
                true
            }
            Lwarx | Ldarx => {
                self.line(&format!("ctx.r[{d}] = {}(ctx, {});", i.op.name(), ea_x(a, b)));
                true
            }
            Stwcx | Stdcx => {
                let f = if i.op == Stwcx { "stwcx" } else { "stdcx" };
                self.line(&format!("{f}(ctx, {}, ctx.r[{s}]);", ea_x(a, b)));
                true
            }
            // ---------------- float loads / stores ----------------
            Lfs | Lfd | Lfsu | Lfdu | Lfsx | Lfdx | Lfsux | Lfdux => {
                let x = matches!(i.op, Lfsx | Lfdx | Lfsux | Lfdux);
                let upd = matches!(i.op, Lfsu | Lfdu | Lfsux | Lfdux);
                let single = matches!(i.op, Lfs | Lfsu | Lfsx | Lfsux);
                let ea = if x { ea_x(a, b) } else { ea_d(a, i.simm()) };
                let val = |ea: &str| if single { format!("ldf32({ea}) as f64") } else { format!("ldf64({ea})") };
                if upd {
                    self.line(&format!("{{ let ea = {ea}; ctx.f[{d}] = {}; ctx.r[{a}] = ea as u64; }}", val("ea")));
                } else {
                    self.line(&format!("ctx.f[{d}] = {};", val(&ea)));
                }
                true
            }
            Stfs | Stfd | Stfsu | Stfdu | Stfsx | Stfdx | Stfsux | Stfdux | Stfiwx => {
                let x = matches!(i.op, Stfsx | Stfdx | Stfsux | Stfdux | Stfiwx);
                let upd = matches!(i.op, Stfsu | Stfdu | Stfsux | Stfdux);
                let ea = if x { ea_x(a, b) } else { ea_d(a, i.simm()) };
                let st = |ea: &str| match i.op {
                    Stfs | Stfsu | Stfsx | Stfsux => format!("stf32({ea}, ctx.f[{s}] as f32)"),
                    Stfiwx => format!("st32({ea}, ctx.f[{s}].to_bits() as u32)"),
                    _ => format!("stf64({ea}, ctx.f[{s}])"),
                };
                if upd {
                    self.line(&format!("{{ let ea = {ea}; {}; ctx.r[{a}] = ea as u64; }}", st("ea")));
                } else {
                    self.line(&format!("{};", st(&ea)));
                }
                true
            }
            // ---------------- float arithmetic ----------------
            Fadd | Fsub | Fmul | Fdiv | Fadds | Fsubs | Fmuls | Fdivs => {
                let (op, single) = match i.op {
                    Fadd => ("+", false),
                    Fsub => ("-", false),
                    Fmul => ("*", false),
                    Fdiv => ("/", false),
                    Fadds => ("+", true),
                    Fsubs => ("-", true),
                    Fmuls => ("*", true),
                    _ => ("/", true),
                };
                // fmul's second operand is FRC.
                let y = if matches!(i.op, Fmul | Fmuls) { i.frc() } else { b };
                let e = format!("ctx.f[{a}] {op} ctx.f[{y}]");
                if single {
                    self.line(&format!("ctx.f[{d}] = ({e}) as f32 as f64;"));
                } else {
                    self.line(&format!("ctx.f[{d}] = {e};"));
                }
                self.frc(i);
                true
            }
            Fmadd | Fmsub | Fnmadd | Fnmsub | Fmadds | Fmsubs | Fnmadds | Fnmsubs => {
                let c = i.frc();
                let e = match i.op {
                    Fmadd | Fmadds => format!("ctx.f[{a}].mul_add(ctx.f[{c}], ctx.f[{b}])"),
                    Fmsub | Fmsubs => format!("ctx.f[{a}].mul_add(ctx.f[{c}], -ctx.f[{b}])"),
                    Fnmadd | Fnmadds => format!("-ctx.f[{a}].mul_add(ctx.f[{c}], ctx.f[{b}])"),
                    _ => format!("-ctx.f[{a}].mul_add(ctx.f[{c}], -ctx.f[{b}])"),
                };
                if matches!(i.op, Fmadds | Fmsubs | Fnmadds | Fnmsubs) {
                    self.line(&format!("ctx.f[{d}] = ({e}) as f32 as f64;"));
                } else {
                    self.line(&format!("ctx.f[{d}] = {e};"));
                }
                self.frc(i);
                true
            }
            Fsqrt | Fsqrts | Fres | Frsqrte | Frsp | Fctiwz | Fctidz | Fcfid | Fmr | Fneg | Fabs | Fnabs | Fctiw
            | Fctid => {
                let x = format!("ctx.f[{b}]");
                let e = match i.op {
                    Fsqrt => format!("{x}.sqrt()"),
                    Fsqrts => format!("{x}.sqrt() as f32 as f64"),
                    Fres => format!("fres({x})"),
                    Frsqrte => format!("frsqrte({x})"),
                    Frsp => format!("{x} as f32 as f64"),
                    Fctiw => format!("fctiw({x}, ctx.fpscr)"),
                    Fctid => format!("fctid({x}, ctx.fpscr)"),
                    Fctiwz => format!("fctiwz({x})"),
                    Fctidz => format!("fctidz({x})"),
                    Fcfid => format!("fcfid({x})"),
                    Fmr => x,
                    Fneg => format!("fneg({x})"),
                    Fabs => format!("fabs({x})"),
                    _ => format!("fnabs({x})"),
                };
                self.line(&format!("ctx.f[{d}] = {e};"));
                self.frc(i);
                true
            }
            Fsel => {
                self.line(&format!("ctx.f[{d}] = fsel(ctx.f[{a}], ctx.f[{}], ctx.f[{b}]);", i.frc()));
                self.frc(i);
                true
            }
            Fcmpu | Fcmpo => {
                self.line(&format!("ctx.cr[{}] = fcmp(ctx.f[{a}], ctx.f[{b}]);", i.crfd()));
                true
            }
            Mffs => {
                self.line(&format!("ctx.f[{d}] = f64::from_bits(ctx.fpscr as u64);"));
                self.frc(i);
                true
            }
            Mtfsf => {
                self.line(&format!("mtfsf(&mut ctx.fpscr, 0x{:X}, ctx.f[{b}]);", i.fm()));
                self.frc(i);
                true
            }
            Mtfsfi => {
                self.line(&format!("mtfsfi(&mut ctx.fpscr, {}, {});", i.crfd(), (i.word >> 12) & 15));
                self.frc(i);
                true
            }
            Mtfsb0 | Mtfsb1 => {
                self.line(&format!("mtfsb(&mut ctx.fpscr, {}, {});", i.crbd(), i.op == Mtfsb1));
                self.frc(i);
                true
            }
            Mcrfs => {
                self.line(&format!("ctx.cr[{}] = mcrfs(ctx.fpscr, {});", i.crfd(), i.crfs()));
                true
            }
            // ---------------- condition register ----------------
            Mcrf => {
                self.line(&format!("ctx.cr[{}] = ctx.cr[{}];", i.crfd(), i.crfs()));
                true
            }
            Crand | Crandc | Creqv | Crnand | Crnor | Cror | Crorc | Crxor => {
                let (x, y) = (crbit(i.crba()), crbit(i.crbb()));
                let e = match i.op {
                    Crand => format!("{x} & {y}"),
                    Crandc => format!("{x} & ({y} ^ 1)"),
                    Creqv => format!("({x} ^ {y}) ^ 1"),
                    Crnand => format!("({x} & {y}) ^ 1"),
                    Crnor => format!("({x} | {y}) ^ 1"),
                    Cror => format!("{x} | {y}"),
                    Crorc => format!("{x} | ({y} ^ 1)"),
                    _ => format!("{x} ^ {y}"),
                };
                self.line(&format!("{} = {e};", crbit(i.crbd())));
                true
            }
            Mfcr | Mfocrf => {
                self.line(&format!("ctx.r[{d}] = mfcr(ctx);"));
                true
            }
            Mtcrf | Mtocrf => {
                self.line(&format!("mtcrf(ctx, 0x{:X}, ctx.r[{s}]);", i.crm()));
                true
            }
            Mcrxr => {
                self.line(&format!("mcrxr(ctx, {});", i.crfd()));
                true
            }
            // ---------------- special registers ----------------
            Mfspr => match i.spr() {
                8 => {
                    self.line(&format!("ctx.r[{d}] = ctx.lr;"));
                    true
                }
                9 => {
                    self.line(&format!("ctx.r[{d}] = ctx.ctr;"));
                    true
                }
                1 => {
                    self.line(&format!("ctx.r[{d}] = xer_get(ctx);"));
                    true
                }
                268 | 269 => {
                    self.line(&format!("ctx.r[{d}] = mftb();"));
                    true
                }
                256 => {
                    self.line(&format!("ctx.r[{d}] = 0; // vrsave"));
                    true
                }
                _ => false,
            },
            Mtspr => match i.spr() {
                8 => {
                    self.line(&format!("ctx.lr = ctx.r[{s}];"));
                    true
                }
                9 => {
                    self.line(&format!("ctx.ctr = ctx.r[{s}];"));
                    true
                }
                1 => {
                    self.line(&format!("xer_set(ctx, ctx.r[{s}]);"));
                    true
                }
                256 => {
                    self.line("// mtvrsave");
                    true
                }
                _ => false,
            },
            Mftb => {
                if i.spr() == 269 {
                    self.line(&format!("ctx.r[{d}] = mftb() >> 32;"));
                } else {
                    self.line(&format!("ctx.r[{d}] = mftb();"));
                }
                true
            }
            Mfmsr => {
                self.line(&format!("ctx.r[{d}] = ctx.msr;"));
                true
            }
            Mtmsr | Mtmsrd => {
                self.line(&format!("mtmsrd(ctx, ctx.r[{s}], {});", (i.word >> 16) & 1 != 0));
                true
            }
            // ---------------- traps / sync / cache ----------------
            Tw | Twi | Td | Tdi => {
                let x = if matches!(i.op, Tw | Twi) { format!("ctx.r[{a}] as i32 as i64") } else { format!("ctx.r[{a}] as i64") };
                let y = match i.op {
                    Tw => format!("ctx.r[{b}] as i32 as i64"),
                    Td => format!("ctx.r[{b}] as i64"),
                    _ => format!("{}", i.simm()),
                };
                if i.to() == 31 {
                    self.line(&format!("trap(ctx, 0x{addr:08X});"));
                } else {
                    self.line(&format!("if trap_cond({}, {x}, {y}) {{ trap(ctx, 0x{addr:08X}); }}", i.to()));
                }
                true
            }
            Sync => {
                self.line("sync();");
                true
            }
            Eieio | Isync => {
                self.line("eieio();");
                true
            }
            Dcbz => {
                self.line(&format!("dcbz({});", ea_x(a, b)));
                true
            }
            Dcbz128 => {
                self.line(&format!("dcbz128({});", ea_x(a, b)));
                true
            }
            Dcbf | Dcbst | Dcbt | Dcbtst | Dcbi | Icbi => {
                self.line(&format!("// {}", i.op.name()));
                true
            }
            Sc => {
                self.line(&format!("trap(ctx, 0x{addr:08X}); // sc"));
                true
            }
            _ => crate::vmx::emit(self.out, i),
        };
        if !ok {
            *self.untranslated.entry(i.op.name().to_string()).or_default() += 1;
            self.line(&format!("invalid(ctx, 0x{addr:08X}, 0x{:08X}); // untranslated", i.word));
        }
        ok
    }
}
