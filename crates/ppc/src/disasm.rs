//! Disassembly printer (objdump-like, a few simplified mnemonics).
use crate::{Insn, Op};
use Op::*;

fn sfx(i: &Insn) -> String {
    let mut s = String::new();
    if i.oe {
        s.push('o');
    }
    if i.rc && !i.op.name().ends_with('.') {
        s.push('.');
    }
    s
}

fn hex(v: i32) -> String {
    if v < 0 { format!("-0x{:X}", -(v as i64)) } else { format!("0x{:X}", v) }
}

fn cond_name(bo: u32, bi: u32) -> Option<String> {
    let names = ["lt", "gt", "eq", "so"];
    let neg = ["ge", "le", "ne", "ns"];
    let cr = bi / 4;
    let b = (bi % 4) as usize;
    let ctr = if bo & 4 == 0 { if bo & 2 != 0 { "dz" } else { "dnz" } } else { "" };
    let c = if bo & 0x10 != 0 {
        if ctr.is_empty() {
            return Some(String::new());
        }
        String::new()
    } else if bo & 8 != 0 {
        names[b].to_string()
    } else {
        neg[b].to_string()
    };
    let mut s = format!("{ctr}{c}");
    if !ctr.is_empty() && !c.is_empty() {
        // bdnzf/bdzt style
        s = format!("{ctr}{}", if bo & 8 != 0 { "t" } else { "f" });
        return Some(format!("{s} {}", if cr != 0 { format!("4*cr{}+{}", cr, names[b]) } else { names[b].to_string() }));
    }
    if cr != 0 && bo & 0x10 == 0 {
        s = format!("{s} cr{cr},");
    } else {
        s.push(' ');
    }
    Some(s)
}

pub fn disasm(i: &Insn, addr: u32) -> String {
    let n = i.op.name();
    let s = sfx(i);
    let (rd, ra, rb) = (i.rd(), i.ra(), i.rb());
    let ea = |d: i32| format!("{}(r{})", hex(d), ra);
    match i.op {
        Addi if ra == 0 => format!("li r{rd},{}", hex(i.simm())),
        Addis if ra == 0 => format!("lis r{rd},{}", hex(i.simm())),
        Ori if rd == 0 && ra == 0 && i.uimm() == 0 => "nop".into(),
        Or if rd == rb => format!("mr{s} r{ra},r{rd}"),
        Addi | Addis | Addic | AddicRc | Subfic | Mulli => format!("{n} r{rd},r{ra},{}", hex(i.simm())),
        Ori | Oris | Xori | Xoris | Andi | Andis => format!("{n} r{ra},r{rd},0x{:X}", i.uimm()),
        Add | Addc | Adde | Subf | Subfc | Subfe | Mullw | Mulhw | Mulhwu | Mulld | Mulhd | Mulhdu | Divw | Divwu
        | Divd | Divdu => format!("{n}{s} r{rd},r{ra},r{rb}"),
        Addme | Addze | Subfme | Subfze | Neg => format!("{n}{s} r{rd},r{ra}"),
        Cmp | Cmpl => format!("{}{} cr{},r{ra},r{rb}", if i.op == Cmp { "cmp" } else { "cmpl" }, if i.l64() { "d" } else { "w" }, i.crfd()),
        Cmpi => format!("cmp{}i cr{},r{ra},{}", if i.l64() { "d" } else { "w" }, i.crfd(), hex(i.simm())),
        Cmpli => format!("cmpl{}i cr{},r{ra},0x{:X}", if i.l64() { "d" } else { "w" }, i.crfd(), i.uimm()),
        And | Andc | Or | Orc | Xor | Nand | Nor | Eqv | Slw | Srw | Sraw | Sld | Srd | Srad => {
            format!("{n}{s} r{ra},r{rd},r{rb}")
        }
        Extsb | Extsh | Extsw | Cntlzw | Cntlzd => format!("{n}{s} r{ra},r{rd}"),
        Rlwinm | Rlwimi => format!("{n}{s} r{ra},r{rd},{},{},{}", i.sh(), i.mb(), i.me()),
        Rlwnm => format!("{n}{s} r{ra},r{rd},r{rb},{},{}", i.mb(), i.me()),
        Rldicl | Rldicr | Rldic | Rldimi => format!("{n}{s} r{ra},r{rd},{},{}", i.sh64(), i.mb64()),
        Rldcl | Rldcr => format!("{n}{s} r{ra},r{rd},r{rb},{}", i.mb64()),
        Srawi => format!("{n}{s} r{ra},r{rd},{}", i.sh()),
        Sradi => format!("{n}{s} r{ra},r{rd},{}", i.sh64()),
        Lbz | Lbzu | Lhz | Lhzu | Lha | Lhau | Lwz | Lwzu | Stb | Stbu | Sth | Sthu | Stw | Stwu | Lmw | Stmw => {
            format!("{n} r{rd},{}", ea(i.simm()))
        }
        Ld | Ldu | Lwa | Std | Stdu => format!("{n} r{rd},{}", ea(i.ds())),
        Lfs | Lfsu | Lfd | Lfdu | Stfs | Stfsu | Stfd | Stfdu => format!("{n} f{rd},{}", ea(i.simm())),
        Lbzx | Lbzux | Lhzx | Lhzux | Lhax | Lhaux | Lwzx | Lwzux | Lwax | Lwaux | Ldx | Ldux | Stbx | Stbux | Sthx
        | Sthux | Stwx | Stwux | Stdx | Stdux | Lhbrx | Lwbrx | Ldbrx | Sthbrx | Stwbrx | Stdbrx | Lswx | Stswx
        | Lwarx | Ldarx | Stwcx | Stdcx => format!("{n} r{rd},r{ra},r{rb}"),
        Lswi | Stswi => format!("{n} r{rd},r{ra},{}", i.nb()),
        Lfsx | Lfsux | Lfdx | Lfdux | Stfsx | Stfsux | Stfdx | Stfdux | Stfiwx => format!("{n} f{rd},r{ra},r{rb}"),
        Lvsl | Lvsr | Lvebx | Lvehx | Lvewx | Lvx | Lvxl | Stvebx | Stvehx | Stvewx | Stvx | Stvxl | Lvlx | Lvlxl
        | Lvrx | Lvrxl | Stvlx | Stvlxl | Stvrx | Stvrxl => format!("{n} v{rd},r{ra},r{rb}"),
        Lvsl128 | Lvsr128 | Lvewx128 | Lvx128 | Lvxl128 | Stvewx128 | Stvx128 | Stvxl128 | Lvlx128 | Lvrx128
        | Lvlxl128 | Lvrxl128 | Stvlx128 | Stvrx128 | Stvlxl128 | Stvrxl128 => format!("{n} v{},r{ra},r{rb}", i.vd128()),
        B => format!("b{}{} 0x{:08X}", if i.lk() { "l" } else { "" }, if i.aa() { "a" } else { "" }, i.target(addr)),
        Bc | Bclr | Bcctr => {
            let tail = match i.op {
                Bc => format!("{}{}", if i.lk() { "l" } else { "" }, if i.aa() { "a" } else { "" }),
                Bclr => format!("lr{}", if i.lk() { "l" } else { "" }),
                _ => format!("ctr{}", if i.lk() { "l" } else { "" }),
            };
            let tgt = if i.op == Bc { format!("0x{:08X}", i.target(addr)) } else { String::new() };
            match cond_name(i.bo(), i.bi()) {
                Some(c) if c.is_empty() => format!("b{tail} {tgt}").trim_end().to_string(),
                Some(c) => {
                    let (m, rest) = c.split_once(' ').unwrap_or((&c, ""));
                    let rest = rest.trim_end_matches(',');
                    let sep = if !rest.is_empty() && !tgt.is_empty() { "," } else { "" };
                    format!("b{m}{tail} {rest}{sep}{tgt}").trim_end().to_string()
                }
                None => format!("{n} {},{},{tgt}", i.bo(), i.bi()),
            }
        }
        Sc => "sc".into(),
        Mcrf => format!("mcrf cr{},cr{}", i.crfd(), i.crfs()),
        Crand | Crandc | Creqv | Crnand | Crnor | Cror | Crorc | Crxor => {
            format!("{n} {},{},{}", i.crbd(), i.crba(), i.crbb())
        }
        Mfcr | Mfmsr => format!("{n} r{rd}"),
        Mfocrf => format!("{n} r{rd},0x{:X}", i.crm()),
        Mtcrf | Mtocrf => format!("{n} 0x{:X},r{rd}", i.crm()),
        Mtmsr | Mtmsrd => format!("{n} r{rd},{}", (i.word >> 16) & 1),
        Mfspr => match i.spr() {
            8 => format!("mflr r{rd}"),
            9 => format!("mfctr r{rd}"),
            1 => format!("mfxer r{rd}"),
            256 => format!("mfvrsave r{rd}"),
            s => format!("mfspr r{rd},{s}"),
        },
        Mtspr => match i.spr() {
            8 => format!("mtlr r{rd}"),
            9 => format!("mtctr r{rd}"),
            1 => format!("mtxer r{rd}"),
            256 => format!("mtvrsave r{rd}"),
            s => format!("mtspr {s},r{rd}"),
        },
        Mftb => format!("mftb r{rd},{}", i.spr()),
        Mcrxr => format!("mcrxr cr{}", i.crfd()),
        Tw | Td => format!("{n} {},r{ra},r{rb}", i.to()),
        Twi | Tdi => format!("{n} {},r{ra},{}", i.to(), hex(i.simm())),
        Sync => if (i.word >> 21) & 3 == 1 { "lwsync".into() } else { "sync".into() },
        Isync | Eieio => n.into(),
        Dcbf | Dcbst | Dcbt | Dcbtst | Dcbz | Dcbz128 | Dcbi | Icbi => format!("{n} r{ra},r{rb}"),
        Fadd | Fadds | Fsub | Fsubs | Fdiv | Fdivs => format!("{n}{s} f{rd},f{ra},f{rb}"),
        Fmul | Fmuls => format!("{n}{s} f{rd},f{ra},f{}", i.frc()),
        Fmadd | Fmadds | Fmsub | Fmsubs | Fnmadd | Fnmadds | Fnmsub | Fnmsubs | Fsel => {
            format!("{n}{s} f{rd},f{ra},f{},f{rb}", i.frc())
        }
        Fsqrt | Fsqrts | Fres | Frsqrte | Frsp | Fctiw | Fctiwz | Fctid | Fctidz | Fcfid | Fmr | Fneg | Fabs | Fnabs => {
            format!("{n}{s} f{rd},f{rb}")
        }
        Fcmpu | Fcmpo => format!("{n} cr{},f{ra},f{rb}", i.crfd()),
        Mffs => format!("{n}{s} f{rd}"),
        Mtfsf => format!("{n}{s} 0x{:X},f{rb}", i.fm()),
        Mtfsfi => format!("{n}{s} cr{},{}", i.crfd(), (i.word >> 12) & 15),
        Mtfsb0 | Mtfsb1 => format!("{n}{s} {}", i.crbd()),
        Mcrfs => format!("{n} cr{},cr{}", i.crfd(), i.crfs()),
        Vspltb | Vsplth | Vspltw | Vcfux | Vcfsx | Vctuxs | Vctsxs => format!("{n} v{rd},v{rb},{}", i.vuimm()),
        Vspltisb | Vspltish | Vspltisw => format!("{n} v{rd},{}", i.vsimm()),
        Vrefp | Vrsqrtefp | Vexptefp | Vlogefp | Vrfin | Vrfiz | Vrfip | Vrfim | Vupkhsb | Vupkhsh | Vupklsb | Vupklsh
        | Vupkhpx | Vupklpx => format!("{n} v{rd},v{rb}"),
        Mfvscr => format!("{n} v{rd}"),
        Mtvscr => format!("{n} v{rb}"),
        Vmhaddshs | Vmhraddshs | Vmladduhm | Vmsumubm | Vmsummbm | Vmsumuhm | Vmsumuhs | Vmsumshm | Vmsumshs | Vsel
        | Vperm => format!("{n} v{rd},v{ra},v{rb},v{}", i.vc()),
        Vmaddfp | Vnmsubfp => format!("{n} v{rd},v{ra},v{},v{rb}", i.vc()),
        Vsldoi => format!("{n} v{rd},v{ra},v{rb},{}", i.vsh()),
        Vsldoi128 => format!("{n} v{},v{},v{},{}", i.vd128(), i.va128(), i.vb128(), i.shb128()),
        Vperm128 => format!("{n} v{},v{},v{},v{}", i.vd128(), i.va128(), i.vb128(), i.vc128()),
        Vpermwi128 => format!("{n} v{},v{},0x{:X}", i.vd128(), i.vb128(), i.vperm128()),
        Vcfpsxws128 | Vcfpuxws128 | Vcsxwfp128 | Vcuxwfp128 | Vspltw128 => {
            format!("{n} v{},v{},{}", i.vd128(), i.vb128(), i.uimm128())
        }
        Vupkd3d128 => format!("{n} v{},v{},{}", i.vd128(), i.vb128(), i.uimm128()),
        Vspltisw128 => format!("{n} v{},{}", i.vd128(), i.simm128()),
        Vrfim128 | Vrfin128 | Vrfip128 | Vrfiz128 | Vrefp128 | Vrsqrtefp128 | Vexptefp128 | Vlogefp128 | Vupkhsb128
        | Vupklsb128 | Vupkhsh128 | Vupklsh128 => format!("{n} v{},v{}", i.vd128(), i.vb128()),
        Vpkd3d128 => format!("{n} v{},v{},{},{},{}", i.vd128(), i.vb128(), i.d3d0(), i.d3d1(), i.d3d2()),
        Vrlimi128 => format!("{n} v{},v{},{},{}", i.vd128(), i.vb128(), i.uimm128(), i.d3d2()),
        op if op.name().ends_with("128") => {
            format!("{n}{s} v{},v{},v{}", i.vd128(), i.va128(), i.vb128())
        }
        _ => format!("{n}{s} v{rd},v{ra},v{rb}"),
    }
}
