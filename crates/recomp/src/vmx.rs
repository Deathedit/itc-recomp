//! VMX / VMX128 semantics (see abi::vmx for the lane conventions).
//!
//! Every vector instruction becomes one statement assigning `ctx.v[d]`
//! from an `abi::vmx` helper (or a load/store helper), plus CR6 for the
//! record forms of the compares.
use crate::emit::ea_x;
use ppc::{Insn, Op};

fn v(n: usize) -> String {
    format!("ctx.v[{n}]")
}

pub fn emit(out: &mut String, i: &Insn) -> bool {
    use Op::*;
    let (d, a, b, c) = (i.vd(), i.va(), i.vb(), i.vc());
    let (d8, a8, b8) = (i.vd128(), i.va128(), i.vb128());
    let ea = ea_x(i.ra(), i.rb());
    let mut l = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    let bin = |f: &str, d: usize, a: usize, b: usize| format!("{} = {f}({}, {});", v(d), v(a), v(b));
    let un = |f: &str, d: usize, b: usize| format!("{} = {f}({});", v(d), v(b));

    match i.op {
        // ---------------- loads / stores ----------------
        Lvx | Lvxl | Lvebx | Lvehx | Lvewx => l(format!("{} = ldv({ea});", v(d))),
        Lvx128 | Lvxl128 | Lvewx128 => l(format!("{} = ldv({ea});", v(d8))),
        Stvx | Stvxl => l(format!("stv({ea}, {});", v(d))),
        Stvx128 | Stvxl128 => l(format!("stv({ea}, {});", v(d8))),
        Stvewx => l(format!("stvewx({ea}, {});", v(d))),
        Stvewx128 => l(format!("stvewx({ea}, {});", v(d8))),
        Stvehx => l(format!("stvehx({ea}, {});", v(d))),
        Stvebx => l(format!("stvebx({ea}, {});", v(d))),
        Lvlx | Lvlxl => l(format!("{} = lvlx({ea});", v(d))),
        Lvlx128 | Lvlxl128 => l(format!("{} = lvlx({ea});", v(d8))),
        Lvrx | Lvrxl => l(format!("{} = lvrx({ea});", v(d))),
        Lvrx128 | Lvrxl128 => l(format!("{} = lvrx({ea});", v(d8))),
        Stvlx | Stvlxl => l(format!("stvlx({ea}, {});", v(d))),
        Stvlx128 | Stvlxl128 => l(format!("stvlx({ea}, {});", v(d8))),
        Stvrx | Stvrxl => l(format!("stvrx({ea}, {});", v(d))),
        Stvrx128 | Stvrxl128 => l(format!("stvrx({ea}, {});", v(d8))),
        Lvsl => l(format!("{} = lvsl({ea});", v(d))),
        Lvsr => l(format!("{} = lvsr({ea});", v(d))),
        Lvsl128 => l(format!("{} = lvsl({ea});", v(d8))),
        Lvsr128 => l(format!("{} = lvsr({ea});", v(d8))),
        Mfvscr => l(format!("{} = mfvscr();", v(d))),
        Mtvscr => l(format!("// mtvscr: VSCR is not modelled (NJ=1, SAT ignored)")),

        // ---------------- three-operand and special VMX ----------------
        Vmaddfp => l(format!("{} = vmaddfp({}, {}, {});", v(d), v(a), v(c), v(b))),
        Vnmsubfp => l(format!("{} = vnmsubfp({}, {}, {});", v(d), v(a), v(c), v(b))),
        Vsel => l(format!("{} = vsel({}, {}, {});", v(d), v(a), v(b), v(c))),
        Vperm => l(format!("{} = vperm({}, {}, {});", v(d), v(a), v(b), v(c))),
        Vsldoi => l(format!("{} = vsldoi({}, {}, {});", v(d), v(a), v(b), i.vsh())),
        Vmhaddshs | Vmhraddshs | Vmladduhm | Vmsumubm | Vmsummbm | Vmsumuhm | Vmsumuhs | Vmsumshm | Vmsumshs => {
            l(format!("{} = {}({}, {}, {});", v(d), i.op.name(), v(a), v(b), v(c)))
        }
        Vspltb | Vsplth | Vspltw => l(format!("{} = {}({}, {});", v(d), i.op.name(), v(b), i.vuimm())),
        Vspltisb | Vspltish | Vspltisw => l(format!("{} = {}({});", v(d), i.op.name(), i.vsimm())),
        Vcfux | Vcfsx | Vctuxs | Vctsxs => l(format!("{} = {}({}, {});", v(d), i.op.name(), v(b), i.vuimm())),
        Vrefp | Vrsqrtefp | Vexptefp | Vlogefp | Vrfin | Vrfiz | Vrfip | Vrfim | Vupkhsb | Vupkhsh | Vupklsb | Vupklsh
        | Vupkhpx | Vupklpx => l(un(i.op.name(), d, b)),

        Vcmpequb | Vcmpequh | Vcmpequw | Vcmpeqfp | Vcmpgefp | Vcmpgtub | Vcmpgtuh | Vcmpgtuw | Vcmpgtsb | Vcmpgtsh
        | Vcmpgtsw | Vcmpgtfp | Vcmpbfp => {
            l(bin(i.op.name(), d, a, b));
            if i.rc {
                let f = if i.op == Vcmpbfp { "vcr6b" } else { "vcr6" };
                l(format!("ctx.cr[6] = {f}({});", v(d)));
            }
        }

        Vaddubm | Vadduhm | Vadduwm | Vaddcuw | Vaddubs | Vadduhs | Vadduws | Vaddsbs | Vaddshs | Vaddsws | Vsububm
        | Vsubuhm | Vsubuwm | Vsubcuw | Vsububs | Vsubuhs | Vsubuws | Vsubsbs | Vsubshs | Vsubsws | Vmaxub | Vmaxuh
        | Vmaxuw | Vmaxsb | Vmaxsh | Vmaxsw | Vminub | Vminuh | Vminuw | Vminsb | Vminsh | Vminsw | Vavgub | Vavguh
        | Vavguw | Vavgsb | Vavgsh | Vavgsw | Vrlb | Vrlh | Vrlw | Vslb | Vslh | Vslw | Vsl | Vslo | Vsrb | Vsrh
        | Vsrw | Vsr | Vsro | Vsrab | Vsrah | Vsraw | Vand | Vandc | Vor | Vxor | Vnor | Vmuloub | Vmulouh | Vmulosb
        | Vmulosh | Vmuleub | Vmuleuh | Vmulesb | Vmulesh | Vmrghb | Vmrghh | Vmrghw | Vmrglb | Vmrglh | Vmrglw
        | Vpkuhum | Vpkuwum | Vpkuhus | Vpkuwus | Vpkshus | Vpkswus | Vpkshss | Vpkswss | Vpkpx | Vsum4ubs
        | Vsum4sbs | Vsum4shs | Vsum2sws | Vsumsws | Vaddfp | Vsubfp | Vmaxfp | Vminfp => l(bin(i.op.name(), d, a, b)),

        // ---------------- VMX128 ----------------
        Vsldoi128 => l(format!("{} = vsldoi({}, {}, {});", v(d8), v(a8), v(b8), i.shb128())),
        Vperm128 => l(format!("{} = vperm({}, {}, {});", v(d8), v(a8), v(b8), v(i.vc128()))),
        Vaddfp128 => l(bin("vaddfp", d8, a8, b8)),
        Vsubfp128 => l(bin("vsubfp", d8, a8, b8)),
        Vmulfp128 => l(bin("vmulfp", d8, a8, b8)),
        Vmaxfp128 => l(bin("vmaxfp", d8, a8, b8)),
        Vminfp128 => l(bin("vminfp", d8, a8, b8)),
        // vmaddfp128: vA*vB + vD; vmaddcfp128: vA*vD + vB; vnmsubfp128: -(vA*vB - vD).
        Vmaddfp128 => l(format!("{} = vmaddfp({}, {}, {});", v(d8), v(a8), v(b8), v(d8))),
        Vmaddcfp128 => l(format!("{} = vmaddfp({}, {}, {});", v(d8), v(a8), v(d8), v(b8))),
        Vnmsubfp128 => l(format!("{} = vnmsubfp({}, {}, {});", v(d8), v(a8), v(b8), v(d8))),
        Vmsum3fp128 => l(bin("vmsum3fp", d8, a8, b8)),
        Vmsum4fp128 => l(bin("vmsum4fp", d8, a8, b8)),
        Vpkshss128 | Vpkshus128 | Vpkswss128 | Vpkswus128 | Vpkuhum128 | Vpkuhus128 | Vpkuwum128 | Vpkuwus128
        | Vand128 | Vandc128 | Vnor128 | Vor128 | Vxor128 | Vslo128 | Vsro128 | Vrlw128 | Vslw128 | Vsraw128
        | Vsrw128 | Vmrghw128 | Vmrglw128 => l(bin(i.op.name().trim_end_matches("128"), d8, a8, b8)),
        // vsel128 vD, vA, vB: the mask is vD.
        Vsel128 => l(format!("{} = vsel({}, {}, {});", v(d8), v(a8), v(b8), v(d8))),
        Vpermwi128 => l(format!("{} = vpermwi({}, 0x{:02X});", v(d8), v(b8), i.vperm128())),
        Vcfpsxws128 => l(format!("{} = vctsxs({}, {});", v(d8), v(b8), i.uimm128())),
        Vcfpuxws128 => l(format!("{} = vctuxs({}, {});", v(d8), v(b8), i.uimm128())),
        Vcsxwfp128 => l(format!("{} = vcfsx({}, {});", v(d8), v(b8), i.uimm128())),
        Vcuxwfp128 => l(format!("{} = vcfux({}, {});", v(d8), v(b8), i.uimm128())),
        Vrfim128 | Vrfin128 | Vrfip128 | Vrfiz128 | Vrefp128 | Vrsqrtefp128 | Vexptefp128 | Vlogefp128 | Vupkhsb128
        | Vupklsb128 | Vupkhsh128 | Vupklsh128 => l(un(i.op.name().trim_end_matches("128"), d8, b8)),
        Vspltw128 => l(format!("{} = vspltw({}, {});", v(d8), v(b8), i.uimm128())),
        Vspltisw128 => l(format!("{} = vspltisw({});", v(d8), i.simm128())),
        Vrlimi128 => l(format!("{} = vrlimi({}, {}, {}, {});", v(d8), v(d8), v(b8), i.uimm128(), i.d3d2())),
        Vpkd3d128 => l(format!("{} = vpkd3d({}, {}, {}, {}, {});", v(d8), v(d8), v(b8), i.d3d0(), i.d3d1(), i.d3d2())),
        Vupkd3d128 => l(format!("{} = vupkd3d({}, {});", v(d8), v(b8), i.uimm128() >> 2)),
        Vcmpeqfp128 | Vcmpgefp128 | Vcmpgtfp128 | Vcmpbfp128 | Vcmpequw128 => {
            l(bin(i.op.name().trim_end_matches("128"), d8, a8, b8));
            if i.rc {
                let f = if i.op == Vcmpbfp128 { "vcr6b" } else { "vcr6" };
                l(format!("ctx.cr[6] = {f}({});", v(d8)));
            }
        }
        _ => return false,
    }
    true
}
