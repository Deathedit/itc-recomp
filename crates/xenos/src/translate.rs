//! Microcode → WGSL.
//!
//! Semantics follow XenosRecomp's `shader_recompiler.cpp` (with MX's
//! patches: Xenos multiplies, setp_inv, unnormalised coordinates, LOD,
//! 1D as 2D) and Xenia where XenosRecomp is API-level or incomplete
//! (vertex fetch from memory, cube, setp push, bool/pred conditioned
//! execs, loops, calls, relative addressing).
//!
//! Each ALU instruction evaluates its operands before writing anything:
//! the vector and scalar halves run in parallel on the hardware.

use crate::ucode::{self, Alu, Cf, CfOp, ExecCond, Fetch, FetchOp, Instr, ScalarForm, sop, vop};
use crate::{Options, ShaderInfo, Stage, TextureDim, TextureUse, binding};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

const XYZW: [char; 4] = ['x', 'y', 'z', 'w'];
/// `pc` value that ends the program (switch control flow).
const PC_END: u32 = 0xFFFF;

/// System constant flag (`SystemConstants::flags`): apply the texture
/// fetch constants' sign modes 2 (biased, 2x-1) and 3 (gamma, Xenos
/// piecewise-linear degamma) in the shader, per component after the fetch
/// constant's swizzle. See `crate::FLAG_TEXTURE_SIGNS`.
pub const FLAG_TEXTURE_SIGNS: u32 = 2;

pub(crate) struct Output {
    pub wgsl: String,
    pub info: ShaderInfo,
}

struct Gen<'a> {
    ucode: &'a [u32],
    pixel: bool,
    opts: &'a Options,
    cfs: Vec<Cf>,
    reg_array: bool,
    max_reg: u32,
    body: String,
    ind: usize,
    info: ShaderInfo,
    textures: BTreeSet<(u8, u8)>,
    notes: BTreeSet<String>,
    last_full_vfetch: Option<Fetch>,
    vfetch_consts: BTreeSet<u8>,
    exported_interps: u32,
    loop_depth_max: usize,
    uses_calls: bool,
    /// Float constants read: [lo, hi) of `fc` indices.
    consts: (u32, u32),
    /// Generic vertex fetches (`crate::generic`): each vertex fetch's slot
    /// in the push constants, by address.
    generic: Option<BTreeMap<u32, usize>>,
    /// Address of the instruction being emitted.
    cur_addr: u32,
    /// Opcodes seen (for notes / stats): "v:add", "s:muls", "f:tfetch", "cf:exec".
    pub opcodes: BTreeSet<String>,
}

pub(crate) fn generate(
    ucode: &[u32],
    stage: Stage,
    opts: &Options,
    generic: bool,
) -> Result<(Output, BTreeSet<String>)> {
    let pixel = stage == Stage::Pixel;
    let generic = (generic && !pixel).then(|| {
        crate::generic::fetch_addresses(ucode)
            .into_iter()
            .enumerate()
            .map(|(i, a)| (a, i))
            .collect()
    });
    let cfs = ucode::decode_cf(ucode);
    let mut g = Gen {
        ucode,
        pixel,
        opts,
        cfs,
        reg_array: false,
        max_reg: 0,
        body: String::new(),
        ind: 1,
        info: ShaderInfo::default(),
        textures: BTreeSet::new(),
        notes: BTreeSet::new(),
        last_full_vfetch: None,
        vfetch_consts: BTreeSet::new(),
        exported_interps: 0,
        loop_depth_max: 0,
        uses_calls: false,
        consts: (u32::MAX, 0),
        generic,
        cur_addr: 0,
        opcodes: BTreeSet::new(),
    };
    g.prescan();
    g.emit_program();
    let (lo, hi) = g.consts;
    g.info.float_constants = Some(if lo < hi { (lo as u16, hi as u16) } else { (0, 0) });
    let wgsl = g.assemble();
    let opcodes = std::mem::take(&mut g.opcodes);
    Ok((Output { wgsl, info: g.info }, opcodes))
}

fn mask_bools(m: u32) -> String {
    format!(
        "vec4<bool>({}, {}, {}, {})",
        m & 1 != 0,
        m & 2 != 0,
        m & 4 != 0,
        m & 8 != 0
    )
}

fn flt(v: f32) -> String {
    let s = format!("{v:?}");
    if s.contains('.') || s.contains('e') || s.contains("inf") || s.contains("NaN") {
        s
    } else {
        format!("{s}.0")
    }
}

fn bool_const(index: u32) -> String {
    format!(
        "((bl.bools[{}][{}] >> {}u) & 1u) != 0u",
        index / 128,
        (index / 32) % 4,
        index % 32
    )
}

fn loop_const(id: u32) -> String {
    format!("bl.loops[{}][{}]", id / 4, id % 4)
}

fn cond_str(c: ExecCond) -> Option<String> {
    match c {
        ExecCond::Always => None,
        ExecCond::Bool { index, value } => Some(if value {
            format!("({})", bool_const(index))
        } else {
            format!("!({})", bool_const(index))
        }),
        ExecCond::Pred { value } => Some(if value { "p0".into() } else { "!p0".into() }),
    }
}

/// Jump/call condition of a CondJmp/CondCall (None: unconditional).
fn branch_cond(cf: &Cf) -> Option<String> {
    if cf.jmp_unconditional() {
        None
    } else if cf.jmp_predicated() {
        Some(if cf.condition() {
            "p0".into()
        } else {
            "!p0".into()
        })
    } else if cf.condition() {
        Some(format!("({})", bool_const(cf.bool_address())))
    } else {
        Some(format!("!({})", bool_const(cf.bool_address())))
    }
}

impl<'a> Gen<'a> {
    fn line(&mut self, s: &str) {
        for _ in 0..self.ind {
            self.body.push_str("    ");
        }
        self.body.push_str(s);
        self.body.push('\n');
    }

    fn note(&mut self, s: impl Into<String>) {
        self.notes.insert(s.into());
    }

    fn touch_reg(&mut self, r: u32) {
        self.max_reg = self.max_reg.max(r);
    }

    // ------------------------------------------------------------ analysis

    fn for_each_instr(&self, mut f: impl FnMut(&Instr)) {
        for cf in &self.cfs {
            if cf.op().is_exec() {
                for (_, ins, _) in ucode::clause(self.ucode, cf) {
                    f(&ins);
                }
            }
        }
    }

    fn prescan(&mut self) {
        let mut rel = false;
        self.for_each_instr(|ins| match ins {
            Instr::Fetch(f) => {
                if f.src_relative() || f.dst_relative() {
                    rel = true;
                }
            }
            Instr::Alu(a) => {
                let nv = ucode::vector_operand_count(a.vector_op()) as u32;
                for i in 1..=3 {
                    let used = i <= nv
                        || (i == 3
                            && matches!(
                                ucode::scalar_form(a.scalar_op()),
                                ScalarForm::A | ScalarForm::AB
                            ));
                    if used && a.src_is_temp(i) && a.src_reg(i) & 0x40 != 0 {
                        rel = true;
                    }
                }
                if !a.export_data() && (a.vector_dest_relative() || a.scalar_dest_relative()) {
                    rel = true;
                }
            }
        });
        self.reg_array = rel;
    }

    // ------------------------------------------------------------ registers

    fn reg(&mut self, r: u32) -> String {
        self.touch_reg(r);
        if self.reg_array {
            format!("r[{r}]")
        } else {
            format!("r{r}")
        }
    }

    /// Temp register `r` (relative to aL if `rel`), as an lvalue/rvalue.
    fn reg_rel(&mut self, r: u32, rel: bool) -> String {
        if rel {
            self.note("relative temporary register addressing (aL)");
            format!("r[u32({r} + aL) & 127u]")
        } else {
            self.reg(r)
        }
    }

    fn const_read(&mut self, n: u32, rel: bool, a0: bool) -> String {
        let base = if self.pixel { 256 } else { 0 };
        let (lo, hi) = if rel { (base, base + 256) } else { (base + n, base + n + 1) };
        self.consts = (self.consts.0.min(lo), self.consts.1.max(hi));
        if rel {
            let addr = if a0 { "a0" } else { "aL" };
            format!("fc[{base}u + (u32({n} + {addr}) & 255u)]")
        } else {
            format!("fc[{}]", base + n)
        }
    }

    // ------------------------------------------------------------ ALU operands

    fn src_base(&mut self, a: &Alu, i: u32) -> (String, bool) {
        let reg = a.src_reg(i);
        if a.src_is_temp(i) {
            (self.reg_rel(reg & 0x3F, reg & 0x40 != 0), reg & 0x80 != 0)
        } else {
            let slot = a.const_slot(i);
            (
                self.const_read(
                    reg,
                    a.const_relative(slot),
                    a.const_address_register_relative(),
                ),
                a.abs_constants(),
            )
        }
    }

    fn wrap(base: String, swz: &str, abs: bool, neg: bool) -> String {
        let v = if swz.is_empty() {
            base
        } else {
            format!("{base}.{swz}")
        };
        let v = if abs { format!("abs({v})") } else { v };
        if neg { format!("-{v}") } else { v }
    }

    fn operand_vec(&mut self, a: &Alu, i: u32) -> String {
        let (base, abs) = self.src_base(a, i);
        let sw = a.src_swizzle(i);
        let swz: String = (0..4)
            .map(|c| XYZW[(((sw >> (2 * c)) + c) & 3) as usize])
            .collect();
        let swz = if swz == "xyzw" { String::new() } else { swz };
        Self::wrap(base, &swz, abs, a.src_negate(i))
    }

    /// Scalar operand from src3: component at swizzle position `pos`
    /// (3 = "a", 0 = "b").
    fn operand_scalar(&mut self, a: &Alu, pos: u32) -> String {
        let (base, abs) = self.src_base(a, 3);
        let sw = a.src_swizzle(3);
        let c = XYZW[(((sw >> (2 * pos)) + pos) & 3) as usize].to_string();
        Self::wrap(base, &c, abs, a.src_negate(3))
    }

    /// mulsc/addsc/subsc: (constant src3.a, temporary .b).
    fn operand_const_temp(&mut self, a: &Alu) -> (String, String) {
        let sw = a.src_swizzle(3);
        let slot = a.const_slot(3);
        let c = self.const_read(
            a.src_reg(3),
            a.const_relative(slot),
            a.const_address_register_relative(),
        );
        let ca = Self::wrap(
            c,
            &XYZW[(((sw >> 6) + 3) & 3) as usize].to_string(),
            a.abs_constants(),
            a.src_negate(3),
        );
        let treg = (a.scalar_op() & 1) | (u32::from(a.src_is_temp(3)) << 1) | (sw & 0x3C);
        let t = self.reg(treg);
        let tb = Self::wrap(
            t,
            &XYZW[(sw & 3) as usize].to_string(),
            a.abs_constants(),
            a.src_negate(3),
        );
        (ca, tb)
    }

    // ------------------------------------------------------------ ALU

    fn emit_alu(&mut self, a: &Alu) {
        let vopc = a.vector_op();
        let sopc = a.scalar_op();
        let vmask = a.vector_write_mask();
        let smask = a.scalar_write_mask();
        let do_vec = vmask != 0 || a.vector_has_side_effects();
        let do_scalar = sopc != sop::RETAIN_PREV;
        if !do_vec && !do_scalar && smask == 0 {
            return;
        }
        if do_vec {
            self.opcodes.insert(format!(
                "v:{}",
                ucode::VECTOR_NAMES.get(vopc as usize).unwrap_or(&"?")
            ));
        }
        if do_scalar || smask != 0 {
            self.opcodes.insert(format!(
                "s:{}",
                ucode::SCALAR_NAMES.get(sopc as usize).unwrap_or(&"?")
            ));
        }
        if a.is_predicated() {
            self.line(&format!(
                "if ({}p0) {{",
                if a.pred_condition() { "" } else { "!" }
            ));
        } else {
            self.line("{");
        }
        self.ind += 1;

        // Operands.
        if do_vec {
            for i in 1..=ucode::vector_operand_count(vopc) as u32 {
                let o = self.operand_vec(a, i);
                self.line(&format!("let v{i} = {o};"));
            }
        }
        if do_scalar {
            match ucode::scalar_form(sopc) {
                ScalarForm::None => {}
                ScalarForm::A => {
                    let o = self.operand_scalar(a, 3);
                    self.line(&format!("let sa = {o};"));
                }
                ScalarForm::AB => {
                    let o = self.operand_scalar(a, 3);
                    self.line(&format!("let sa = {o};"));
                    let o = self.operand_scalar(a, 0);
                    self.line(&format!("let sb = {o};"));
                }
                ScalarForm::ConstTemp => {
                    let (ca, tb) = self.operand_const_temp(a);
                    self.line(&format!("let sa = {ca};"));
                    self.line(&format!("let sb = {tb};"));
                }
            }
        }

        // Vector result.
        let mut new_p0: Option<&str> = None;
        let mut new_a0: Option<&str> = None;
        if do_vec {
            let cmp = |op: u32| match op {
                vop::SETP_EQ_PUSH | vop::KILL_EQ => "==",
                vop::SETP_NE_PUSH | vop::KILL_NE => "!=",
                vop::SETP_GT_PUSH | vop::KILL_GT => ">",
                _ => ">=",
            };
            let e: String = match vopc {
                vop::ADD => "v1 + v2".into(),
                vop::MUL => "xmul4(v1, v2)".into(),
                vop::MAX => "xmax4(v1, v2)".into(),
                vop::MIN => "xmin4(v1, v2)".into(),
                vop::SEQ => "b2f4(v1 == v2)".into(),
                vop::SGT => "b2f4(v1 > v2)".into(),
                vop::SGE => "b2f4(v1 >= v2)".into(),
                vop::SNE => "b2f4(v1 != v2)".into(),
                vop::FRC => "fract(v1)".into(),
                vop::TRUNC => "trunc(v1)".into(),
                vop::FLOOR => "floor(v1)".into(),
                vop::MAD => "xmul4(v1, v2) + v3".into(),
                vop::CNDEQ => "select(v3, v2, v1 == vec4<f32>(0.0))".into(),
                vop::CNDGE => "select(v3, v2, v1 >= vec4<f32>(0.0))".into(),
                vop::CNDGT => "select(v3, v2, v1 > vec4<f32>(0.0))".into(),
                vop::DP4 => "vec4<f32>(xdp4(v1, v2))".into(),
                vop::DP3 => "vec4<f32>(xdp3(v1, v2))".into(),
                vop::DP2ADD => "vec4<f32>(xdp2(v1, v2) + v3.x)".into(),
                vop::CUBE => "xcube(v1, v2)".into(),
                vop::MAX4 => "vec4<f32>(xmax4c(v1))".into(),
                vop::SETP_EQ_PUSH | vop::SETP_NE_PUSH | vop::SETP_GT_PUSH | vop::SETP_GE_PUSH => {
                    let c = cmp(vopc);
                    self.line(&format!("let vp = v1.w == 0.0 && v2.w {c} 0.0;"));
                    new_p0 = Some("vp");
                    format!("vec4<f32>(select(v1.x + 1.0, 0.0, v1.x == 0.0 && v2.x {c} 0.0))")
                }
                vop::KILL_EQ | vop::KILL_GT | vop::KILL_GE | vop::KILL_NE => {
                    let c = cmp(vopc);
                    self.line(&format!("let vk = any(v1 {c} v2);"));
                    if self.pixel {
                        self.line("if (vk) { killed = true; }");
                        self.info.uses_kill = true;
                    } else {
                        self.note("kill in a vertex shader ignored");
                    }
                    "vec4<f32>(b2f1(vk))".into()
                }
                vop::DST => "vec4<f32>(1.0, xmul1(v1.y, v2.y), v1.z, v2.w)".into(),
                vop::MAXA => {
                    self.line("let va0 = i32(clamp(floor(v1.w + 0.5), -256.0, 255.0));");
                    new_a0 = Some("va0");
                    "xmax4(v1, v2)".into()
                }
                x => {
                    self.note(format!("unknown vector opcode {x}"));
                    "vec4<f32>(0.0)".into()
                }
            };
            if vmask != 0 {
                if a.vector_saturate() {
                    self.line(&format!("let vr = sat4({e});"));
                } else {
                    self.line(&format!("let vr = {e};"));
                }
            }
        }

        // Scalar result.
        if do_scalar {
            let s_cmp = |op: u32| match op {
                sop::SETP_EQ | sop::KILLS_EQ | sop::SEQS => "sa == 0.0",
                sop::SETP_NE | sop::KILLS_NE | sop::SNES => "sa != 0.0",
                sop::SETP_GT | sop::KILLS_GT | sop::SGTS => "sa > 0.0",
                sop::KILLS_ONE => "sa == 1.0",
                _ => "sa >= 0.0",
            };
            let e: String = match sopc {
                sop::ADDS => "sa + sb".into(),
                sop::ADDS_PREV => "sa + ps".into(),
                sop::MULS => "xmul1(sa, sb)".into(),
                sop::MULS_PREV => "xmul1(sa, ps)".into(),
                sop::MULS_PREV2 => "xmuls_prev2(sa, sb, ps)".into(),
                sop::MAXS => "xmax1(sa, sb)".into(),
                sop::MINS => "xmin1(sa, sb)".into(),
                sop::SEQS | sop::SGTS | sop::SGES | sop::SNES => format!("b2f1({})", s_cmp(sopc)),
                sop::FRCS => "fract(sa)".into(),
                sop::TRUNCS => "trunc(sa)".into(),
                sop::FLOORS => "floor(sa)".into(),
                sop::EXP => "exp2(sa)".into(),
                sop::LOGC => "xclampmax(log2(sa))".into(),
                sop::LOG => "log2(sa)".into(),
                sop::RCPC => "xclampmax(1.0 / sa)".into(),
                sop::RCPF => "xflushinf(1.0 / sa)".into(),
                sop::RCP => "1.0 / sa".into(),
                sop::RSQC => "xclampmax(inverseSqrt(sa))".into(),
                sop::RSQF => "xflushinf(inverseSqrt(sa))".into(),
                sop::RSQ => "inverseSqrt(sa)".into(),
                sop::MAXAS | sop::MAXASF => {
                    let round = if sopc == sop::MAXAS { " + 0.5" } else { "" };
                    self.line(&format!(
                        "let sa0 = i32(clamp(floor(sa{round}), -256.0, 255.0));"
                    ));
                    new_a0 = Some("sa0");
                    "xmax1(sa, sb)".into()
                }
                sop::SUBS => "sa - sb".into(),
                sop::SUBS_PREV => "sa - ps".into(),
                sop::SETP_EQ | sop::SETP_NE | sop::SETP_GT | sop::SETP_GE => {
                    self.line(&format!("let sp = {};", s_cmp(sopc)));
                    new_p0 = Some("sp");
                    "select(1.0, 0.0, sp)".into()
                }
                sop::SETP_INV => {
                    self.line("let sp = sa == 1.0;");
                    new_p0 = Some("sp");
                    "select(select(sa, 1.0, sa == 0.0), 0.0, sp)".into()
                }
                sop::SETP_POP => {
                    self.line("let sp = sa - 1.0 <= 0.0;");
                    new_p0 = Some("sp");
                    "select(sa - 1.0, 0.0, sp)".into()
                }
                sop::SETP_CLR => {
                    self.line("let sp = false;");
                    new_p0 = Some("sp");
                    "FLT_MAX".into()
                }
                sop::SETP_RSTR => {
                    self.line("let sp = sa == 0.0;");
                    new_p0 = Some("sp");
                    "select(sa, 0.0, sp)".into()
                }
                sop::KILLS_EQ | sop::KILLS_GT | sop::KILLS_GE | sop::KILLS_NE | sop::KILLS_ONE => {
                    self.line(&format!("let sk = {};", s_cmp(sopc)));
                    if self.pixel {
                        self.line("if (sk) { killed = true; }");
                        self.info.uses_kill = true;
                    } else {
                        self.note("kill in a vertex shader ignored");
                    }
                    "b2f1(sk)".into()
                }
                sop::SQRT => "sqrt(sa)".into(),
                sop::MULSC0 | sop::MULSC1 => "xmul1(sa, sb)".into(),
                sop::ADDSC0 | sop::ADDSC1 => "sa + sb".into(),
                sop::SUBSC0 | sop::SUBSC1 => "sa - sb".into(),
                sop::SIN => "sin(sa)".into(),
                sop::COS => "cos(sa)".into(),
                x => {
                    self.note(format!("unknown scalar opcode {x}"));
                    "0.0".into()
                }
            };
            if a.scalar_saturate() {
                self.line(&format!("let sr = sat1({e});"));
            } else {
                self.line(&format!("let sr = {e};"));
            }
            self.line("ps = sr;");
        } else if smask != 0 {
            self.line("let sr = ps;");
        }
        if let Some(p) = new_p0 {
            self.line(&format!("p0 = {p};"));
        }
        if let Some(v) = new_a0 {
            self.line(&format!("a0 = {v};"));
        }

        // Writes.
        if a.export_data() {
            self.emit_export(a, vmask, smask);
        } else {
            if vmask != 0 {
                let d = self.dest_reg(a.vector_dest(), a.vector_dest_relative(), "vd");
                if vmask == 0xF {
                    self.line(&format!("{d} = vr;"));
                } else {
                    self.line(&format!("{d} = select({d}, vr, {});", mask_bools(vmask)));
                }
            }
            if smask != 0 {
                let d = self.dest_reg(a.scalar_dest(), a.scalar_dest_relative(), "sd");
                if smask == 0xF {
                    self.line(&format!("{d} = vec4<f32>(sr);"));
                } else {
                    self.line(&format!(
                        "{d} = select({d}, vec4<f32>(sr), {});",
                        mask_bools(smask)
                    ));
                }
            }
        }

        self.ind -= 1;
        self.line("}");
    }

    /// Destination register lvalue; relative ones bind their index first.
    fn dest_reg(&mut self, r: u32, rel: bool, name: &str) -> String {
        if rel {
            self.note("relative temporary register addressing (aL)");
            self.line(&format!("let {name} = u32({r} + aL) & 127u;"));
            format!("r[{name}]")
        } else {
            self.reg(r)
        }
    }

    fn emit_export(&mut self, a: &Alu, vmask: u32, smask: u32) {
        let r = a.vector_dest();
        let target: Option<String> = if self.pixel {
            match r {
                0..=3 => {
                    self.info.color_targets |= 1 << r;
                    Some(format!("oc{r}"))
                }
                ucode::export::PS_DEPTH => {
                    self.info.writes_depth = true;
                    Some("odepth".into())
                }
                _ => None,
            }
        } else {
            match r {
                0..=15 => {
                    self.exported_interps |= 1 << r;
                    Some(format!("o{r}"))
                }
                ucode::export::VS_POSITION => Some("o_pos".into()),
                ucode::export::VS_POINT_SIZE => {
                    self.info.writes_point_size = true;
                    Some("o_pts".into())
                }
                _ => None,
            }
        };
        let Some(t) = target else {
            if (ucode::export::ADDRESS..=ucode::export::DATA_LAST).contains(&r) {
                self.note("memexport (eA/eM) ignored");
            } else {
                self.note(format!("export to register {r} ignored"));
            }
            return;
        };
        let zero = a.scalar_dest_relative();
        let mut comps = Vec::new();
        let mut any = false;
        for (i, comp) in XYZW.iter().enumerate() {
            let b = 1 << i;
            let c = match (vmask & b != 0, smask & b != 0) {
                (true, true) => "1.0".to_string(),
                (true, false) => format!("vr.{comp}"),
                (false, true) => "sr".to_string(),
                (false, false) if zero => "0.0".to_string(),
                (false, false) => {
                    comps.push(format!("{t}.{comp}"));
                    continue;
                }
            };
            any = true;
            comps.push(c);
        }
        if any {
            self.line(&format!("{t} = vec4<f32>({});", comps.join(", ")));
        }
    }

    // ------------------------------------------------------------ fetch

    fn fetch_dest(&mut self, f: &Fetch, value: &str) {
        let sw = f.dst_swizzle();
        let mut mask = 0;
        let mut comps = Vec::new();
        for i in 0..4 {
            let c = (sw >> (3 * i)) & 7;
            comps.push(match c {
                0..=3 => {
                    mask |= 1 << i;
                    format!("{value}.{}", XYZW[c as usize])
                }
                4 => {
                    mask |= 1 << i;
                    "0.0".into()
                }
                5 => {
                    mask |= 1 << i;
                    "1.0".into()
                }
                _ => "0.0".into(),
            });
        }
        if mask == 0 {
            return;
        }
        let d = if f.dst_relative() {
            self.note("relative temporary register addressing (aL)");
            self.line(&format!("let fd = u32({} + aL) & 127u;", f.dst_reg()));
            "r[fd]".to_string()
        } else {
            self.reg(f.dst_reg())
        };
        let v = format!("vec4<f32>({})", comps.join(", "));
        if mask == 0xF {
            self.line(&format!("{d} = {v};"));
        } else {
            self.line(&format!("{d} = select({d}, {v}, {});", mask_bools(mask)));
        }
    }

    fn emit_fetch(&mut self, f: &Fetch) {
        let op = f.op();
        let opname = if op == FetchOp::TextureFetch {
            format!(
                "tfetch{}",
                ["1D", "2D", "3D", "Cube"][f.tf_dimension() as usize]
            )
        } else {
            op.name()
        };
        self.opcodes.insert(format!("f:{opname}"));
        if f.is_predicated() {
            self.line(&format!(
                "if ({}p0) {{",
                if f.pred_condition() { "" } else { "!" }
            ));
        } else {
            self.line("{");
        }
        self.ind += 1;
        match op {
            FetchOp::VertexFetch => self.emit_vfetch(f),
            FetchOp::Unknown(x) => self.note(format!("unknown fetch opcode {x}")),
            _ => self.emit_tfetch(f),
        }
        self.ind -= 1;
        self.line("}");
    }

    fn emit_vfetch(&mut self, f: &Fetch) {
        if let Some(slot) = self.generic.as_ref().map(|g| g.get(&self.cur_addr).copied()) {
            return self.emit_vfetch_generic(f, slot);
        }
        // A mini fetch reuses the last full fetch's index, constant and stride.
        let full = if f.vf_mini() {
            match self.last_full_vfetch {
                Some(p) => p,
                None => {
                    self.note("mini vfetch without a preceding full vfetch");
                    *f
                }
            }
        } else {
            self.last_full_vfetch = Some(*f);
            *f
        };
        let vc = full.vf_constant();
        self.vfetch_consts.insert(vc as u8);
        let src = self.reg_rel(full.src_reg(), full.src_relative());
        let comp = XYZW[full.vf_src_swizzle() as usize];
        if full.vf_index_rounded() {
            self.line(&format!("let vi = i32(floor({src}.{comp} + 0.5));"));
        } else {
            self.line(&format!("let vi = i32(floor({src}.{comp}));"));
        }
        let (c0, c1) = if vc % 2 == 0 { ('x', 'y') } else { ('z', 'w') };
        self.line(&format!("let vc = fk[{}];", vc / 2));
        let stride = full.vf_stride();
        let offset = f.vf_offset();
        self.line(&format!(
            "let vb = ((vc.{c0} & 0x1FFFFFFCu) >> 2u) + u32(vi * {stride} + {offset});"
        ));
        self.line(&format!("let ve = vc.{c1} & 3u;"));

        let fmt = f.vf_format();
        self.opcodes.insert(format!("vf:{fmt}"));
        let (words, comps): (u32, Vec<String>) = match self.vfetch_format(f, fmt) {
            Some(x) => x,
            None => {
                self.note(format!("vertex format {fmt} not supported"));
                (0, vec![])
            }
        };
        for w in 0..words {
            self.line(&format!("let w{w} = gswap(mem[vb + {w}u], ve);"));
        }
        let mut all = comps;
        let defaults = ["0.0", "0.0", "0.0", "1.0"];
        while all.len() < 4 {
            all.push(defaults[all.len()].into());
        }
        self.line(&format!("let vv = vec4<f32>({});", all.join(", ")));
        self.fetch_dest(f, "vv");
    }

    /// A vertex fetch with its patched fields read from the push constants
    /// (`crate::generic`): the index source, rounding and predicate stay
    /// the instruction's. A mini fetch reuses the vertex, constant and
    /// stride of the last full one run.
    fn emit_vfetch_generic(&mut self, f: &Fetch, slot: Option<usize>) {
        self.opcodes.insert("vf:generic".into());
        let Some(slot) = slot else {
            self.note("generic vertex fetch without a slot");
            return;
        };
        self.touch_reg(f.dst_reg());
        let src = self.reg_rel(f.src_reg(), f.src_relative());
        let comp = XYZW[f.vf_src_swizzle() as usize];
        let round = if f.vf_index_rounded() { " + 0.5" } else { "" };
        self.line(&format!("let fw = gf.f[{slot}];"));
        self.line("if (((fw.y >> 30u) & 1u) == 0u) {");
        self.line(&format!("    gvi = i32(floor({src}.{comp}{round}));"));
        self.line("    gcn = min(((fw.x >> 20u) & 31u) * 3u + ((fw.x >> 25u) & 3u), 95u);");
        self.line("    gst = fw.z & 255u;");
        self.line("}");
        self.line("let vv = gfetch(gvi, gcn, gst, fw.y, fw.z);");
        self.line("let fd = (fw.x >> 12u) & 63u;");
        self.line(GENERIC_DST);
    }

    /// (words read, component expressions) for a vertex format.
    fn vfetch_format(&self, f: &Fetch, fmt: u32) -> Option<(u32, Vec<String>)> {
        let signed = f.vf_signed();
        let int = f.vf_integer();
        let nozero = f.vf_signed_rf_no_zero();
        let exp = f.vf_exp_adjust();
        let scale = if exp != 0 {
            format!(" * {}", flt(2f32.powi(exp)))
        } else {
            String::new()
        };
        let fixed = |w: u32, lo: u32, n: u32| -> String {
            let x = if lo == 0 && n == 32 {
                format!("w{w}")
            } else if lo + n == 32 {
                format!("(w{w} >> {lo}u)")
            } else {
                format!("((w{w} >> {lo}u) & {:#x}u)", (1u64 << n) - 1)
            };
            let v = if signed {
                let s = if n == 32 {
                    format!("bitcast<i32>({x})")
                } else {
                    format!("(bitcast<i32>({x} << {}u) >> {}u)", 32 - n, 32 - n)
                };
                if int {
                    format!("f32({s})")
                } else if nozero {
                    format!(
                        "((f32({s}) * 2.0 + 1.0) / {})",
                        flt(((1u64 << n) - 1) as f32)
                    )
                } else {
                    format!(
                        "max(f32({s}) / {}, -1.0)",
                        flt(((1u64 << (n - 1)) - 1) as f32)
                    )
                }
            } else if int {
                format!("f32({x})")
            } else {
                format!("(f32({x}) / {})", flt(((1u64 << n) - 1) as f32))
            };
            format!("{v}{scale}")
        };
        let float = |w: u32| format!("bitcast<f32>(w{w})");
        let half =
            |w: u32, hi: bool| format!("unpack2x16float(w{w}).{}", if hi { 'y' } else { 'x' });
        Some(match fmt {
            2 => (1, vec![fixed(0, 0, 8)]),
            6 => (
                1,
                vec![
                    fixed(0, 0, 8),
                    fixed(0, 8, 8),
                    fixed(0, 16, 8),
                    fixed(0, 24, 8),
                ],
            ),
            7 => (
                1,
                vec![
                    fixed(0, 0, 10),
                    fixed(0, 10, 10),
                    fixed(0, 20, 10),
                    fixed(0, 30, 2),
                ],
            ),
            16 => (1, vec![fixed(0, 0, 11), fixed(0, 11, 11), fixed(0, 22, 10)]),
            17 => (1, vec![fixed(0, 0, 10), fixed(0, 10, 11), fixed(0, 21, 11)]),
            24 => (1, vec![fixed(0, 0, 16)]),
            25 => (1, vec![fixed(0, 0, 16), fixed(0, 16, 16)]),
            26 => (
                2,
                vec![
                    fixed(0, 0, 16),
                    fixed(0, 16, 16),
                    fixed(1, 0, 16),
                    fixed(1, 16, 16),
                ],
            ),
            30 => (1, vec![half(0, false)]),
            31 => (1, vec![half(0, false), half(0, true)]),
            32 => (
                2,
                vec![half(0, false), half(0, true), half(1, false), half(1, true)],
            ),
            33 => (1, vec![fixed(0, 0, 32)]),
            34 => (2, vec![fixed(0, 0, 32), fixed(1, 0, 32)]),
            35 => (
                4,
                vec![
                    fixed(0, 0, 32),
                    fixed(1, 0, 32),
                    fixed(2, 0, 32),
                    fixed(3, 0, 32),
                ],
            ),
            36 => (1, vec![float(0)]),
            37 => (2, vec![float(0), float(1)]),
            38 => (4, vec![float(0), float(1), float(2), float(3)]),
            57 => (3, vec![float(0), float(1), float(2)]),
            _ => return None,
        })
    }

    fn texture_var(&mut self, slot: u32, dim: u32) -> (String, String) {
        // 1D textures are 2D ones a texel high on the host.
        let d = if dim == 0 { 1 } else { dim };
        self.textures.insert((slot as u8, d as u8));
        let n = match d {
            2 => format!("t3d_{slot}"),
            3 => format!("tcube_{slot}"),
            _ => format!("t2d_{slot}"),
        };
        (n.clone(), format!("s{}", &n[1..]))
    }

    fn emit_tfetch(&mut self, f: &Fetch) {
        let op = f.op();
        let src = self.reg_rel(f.src_reg(), f.src_relative());
        let ssw = f.tf_src_swizzle();
        let sc = |i: u32| XYZW[((ssw >> (2 * i)) & 3) as usize];
        match op {
            FetchOp::SetLod => {
                self.line(&format!("tex_lod = {src}.{};", sc(0)));
                return;
            }
            FetchOp::SetGradientsHorz | FetchOp::SetGradientsVert => {
                let n = if op == FetchOp::SetGradientsHorz {
                    "grad_h"
                } else {
                    "grad_v"
                };
                self.line(&format!(
                    "{n} = vec4<f32>({src}.{}{}{}, 0.0);",
                    sc(0),
                    sc(1),
                    sc(2)
                ));
                return;
            }
            FetchOp::GetBorderColorFrac => {
                self.note("getBCF approximated as 0");
                self.fetch_dest(f, "vec4<f32>(0.0)");
                return;
            }
            FetchOp::GetGradients => {
                // The screen-space derivatives of the 2D coordinates:
                // horizontal in xy, vertical in zw.
                self.line(&format!("let tc = {src}.{}{};", sc(0), sc(1)));
                if self.pixel {
                    self.line("let tv = vec4<f32>(dpdx(tc), dpdy(tc));");
                } else {
                    self.line("let tv = vec4<f32>(0.0);");
                }
                self.fetch_dest(f, "tv");
                return;
            }
            _ => {}
        }

        let dim = f.tf_dimension();
        let slot = f.tf_slot();
        let (tex, smp) = self.texture_var(slot, dim);
        let use_dim = match dim {
            0 => TextureDim::D1,
            1 => TextureDim::D2,
            2 => TextureDim::D3,
            _ => TextureDim::Cube,
        };
        let tu = TextureUse {
            slot: slot as u8,
            dim: use_dim,
        };
        if !self.info.textures.contains(&tu) {
            self.info.textures.push(tu);
        }
        // Coordinates (normalised, with the instruction's offset).
        let off = f.tf_offset();
        let (cty, ncomp) = match dim {
            0 | 1 => ("vec2<f32>", 2),
            _ => ("vec3<f32>", 3),
        };
        match dim {
            0 => self.line(&format!("var tc = vec2<f32>({src}.{}, 0.5);", sc(0))),
            1 => self.line(&format!("var tc = {src}.{}{};", sc(0), sc(1))),
            2 => self.line(&format!("var tc = {src}.{}{}{};", sc(0), sc(1), sc(2))),
            _ => self.line(&format!(
                "var tc = cube_dir({src}.{}{}{});",
                sc(0),
                sc(1),
                sc(2)
            )),
        }
        let point = op == FetchOp::TextureFetch && f.tf_mag_filter() == 0 && f.tf_min_filter() == 0;
        let has_off = match dim {
            0 => off[0] != 0,
            3 => false,
            _ => off[..ncomp].iter().any(|&o| o != 0),
        };
        let needs_dims =
            dim != 3 && (f.tf_denorm() || has_off || point || op != FetchOp::TextureFetch);
        if needs_dims {
            self.line(&format!("let td = {cty}(textureDimensions({tex}));"));
            // In the game's texels (unnormalised coordinates, offsets,
            // weights): a texture at the resolution scale is that many times td.
            let ts = if cty == "vec3<f32>" { format!("vec3<f32>(tex_scale({slot}u), 1.0)") } else { format!("tex_scale({slot}u)") };
            self.line(&format!("let tdl = td / {ts};"));
            if f.tf_denorm() {
                if dim == 0 {
                    self.line("tc.x = tc.x / tdl.x;");
                } else {
                    self.line("tc = tc / tdl;");
                }
            }
            if has_off {
                let o = match dim {
                    0 => format!("vec2<f32>({}, 0.0)", flt(off[0] as f32 * 0.5)),
                    1 => format!(
                        "vec2<f32>({}, {})",
                        flt(off[0] as f32 * 0.5),
                        flt(off[1] as f32 * 0.5)
                    ),
                    _ => format!(
                        "vec3<f32>({}, {}, {})",
                        flt(off[0] as f32 * 0.5),
                        flt(off[1] as f32 * 0.5),
                        flt(off[2] as f32 * 0.5)
                    ),
                };
                if op == FetchOp::TextureFetch {
                    self.line(&format!("tc = tc + {o} / tdl;"));
                } else {
                    self.line(&format!("let toff = {o};"));
                }
            }
        }
        match op {
            FetchOp::GetWeights => {
                if dim == 3 {
                    self.note("getWeights on a cube texture approximated as 0");
                    self.line("let tv = vec4<f32>(0.0);");
                } else {
                    let o = if has_off { " + toff" } else { "" };
                    self.line(&format!("let tw = fract(tc * tdl{o} - 0.5);"));
                    let v = match dim {
                        0 => "vec4<f32>(tw.x, 0.0, 0.0, 0.0)",
                        1 => "vec4<f32>(tw, 0.0, 0.0)",
                        _ => "vec4<f32>(tw, 0.0)",
                    };
                    self.line(&format!("let tv = {v};"));
                }
                self.fetch_dest(f, "tv");
                return;
            }
            FetchOp::GetComputedLod => {
                if self.pixel && dim != 3 {
                    self.line("let tl = tc * td;");
                    self.line("let tlx = dpdx(tl); let tly = dpdy(tl);");
                    self.line("let tv = vec4<f32>(0.5 * log2(max(dot(tlx, tlx), dot(tly, tly))), 0.0, 0.0, 0.0);");
                } else {
                    self.note("getCompTexLOD approximated as 0 (vertex shader or cube)");
                    self.line("let tv = vec4<f32>(0.0);");
                }
                self.fetch_dest(f, "tv");
                return;
            }
            _ => {}
        }

        // Point filtering forced by the instruction: sample at the texel
        // centre (exact for level 0, approximate on smaller mips).
        if point && dim != 3 {
            self.note("tfetch point filter override emulated by snapping to level-0 texel centres");
            self.line("tc = (floor(tc * td) + 0.5) / td;");
        }

        let bias = f.tf_lod_bias() as f32 / 16.0;
        let mut lod = String::new();
        if f.tf_use_register_lod() {
            lod = "tex_lod".into();
        }
        if bias != 0.0 {
            if lod.is_empty() {
                lod = flt(bias);
            } else {
                lod = format!("{lod} + {}", flt(bias));
            }
        }
        let call = if f.tf_use_register_gradients() {
            let (gh, gv) = match dim {
                0 => (
                    "vec2<f32>(grad_h.x, 0.0)".to_string(),
                    "vec2<f32>(grad_v.x, 0.0)".to_string(),
                ),
                1 => ("grad_h.xy".into(), "grad_v.xy".into()),
                _ => ("grad_h.xyz".into(), "grad_v.xyz".into()),
            };
            format!("textureSampleGrad({tex}, {smp}, tc, {gh}, {gv})")
        } else if !f.tf_use_computed_lod() || !self.pixel {
            let l = if lod.is_empty() {
                "0.0".to_string()
            } else {
                lod
            };
            format!("textureSampleLevel({tex}, {smp}, tc, {l})")
        } else if !lod.is_empty() {
            format!("textureSampleBias({tex}, {smp}, tc, {lod})")
        } else {
            format!("textureSample({tex}, {smp}, tc)")
        };
        self.line(&format!("let tv = tex_signs({call}, {slot}u);"));
        self.fetch_dest(f, "tv");
    }

    // ------------------------------------------------------------ control flow

    fn emit_clause(&mut self, cf: &Cf) {
        for (addr, ins, _) in ucode::clause(self.ucode, cf) {
            self.cur_addr = addr;
            match ins {
                Instr::Fetch(f) => self.emit_fetch(&f),
                Instr::Alu(a) => self.emit_alu(&a),
            }
        }
    }

    /// An exec with its condition.
    fn emit_exec(&mut self, cf: &Cf) {
        if cf.exec_count() == 0 {
            return;
        }
        match cond_str(cf.exec_cond()) {
            Some(c) => {
                self.line(&format!("if ({c}) {{"));
                self.ind += 1;
                self.emit_clause(cf);
                self.ind -= 1;
                self.line("}");
            }
            None => self.emit_clause(cf),
        }
    }

    /// An unconditional forward jump at `i` that ends the then-block of the
    /// innermost open if (which closes at `i + 1`, alone) and skips an else
    /// block that fits in the enclosing if: its target, the else's end.
    fn else_jump(&self, i: u32, open: &[u32]) -> Option<u32> {
        let n = self.cfs.len() as u32;
        let cf = &self.cfs[i as usize];
        if cf.op() != CfOp::CondJmp || !cf.jmp_unconditional() {
            return None;
        }
        let u = cf.address13();
        let (&top, rest) = open.split_last()?;
        let outer = rest.last().copied().unwrap_or(n);
        (top == i + 1 && outer != i + 1 && u > i + 1 && u <= outer).then_some(u)
    }

    /// Structured: no loops, calls or backward jumps; conditional forward
    /// jumps that nest, and unconditional ones only as an if's else.
    fn is_simple(&self) -> bool {
        let n = self.cfs.len() as u32;
        let mut stack: Vec<u32> = Vec::new();
        // The else target of the innermost if, once its then-block has
        // ended in an unconditional jump.
        let mut elses: BTreeMap<usize, u32> = BTreeMap::new();
        for (i, cf) in self.cfs.iter().enumerate() {
            let i = i as u32;
            while stack.last() == Some(&i) {
                stack.pop();
                if let Some(u) = elses.remove(&stack.len()) {
                    stack.push(u);
                }
            }
            match cf.op() {
                CfOp::LoopStart | CfOp::LoopEnd | CfOp::CondCall | CfOp::Return => return false,
                CfOp::CondJmp => {
                    let t = cf.address13();
                    if cf.jmp_unconditional() {
                        match self.else_jump(i, &stack) {
                            Some(u) => {
                                elses.insert(stack.len() - 1, u);
                                continue;
                            }
                            None => return false,
                        }
                    }
                    if t <= i || t > n {
                        return false;
                    }
                    if let Some(&outer) = stack.last()
                        && t > outer
                    {
                        return false;
                    }
                    stack.push(t);
                }
                _ => {}
            }
        }
        true
    }

    fn emit_program(&mut self) {
        for cf in &self.cfs {
            self.opcodes.insert(format!("cf:{}", cf.op().name()));
        }
        if self.is_simple() {
            self.emit_simple();
        } else {
            self.emit_switch();
        }
    }

    fn emit_simple(&mut self) {
        self.line("loop {");
        self.ind += 1;
        // Open ifs: (target, emitted).
        let mut stack: Vec<(u32, bool)> = Vec::new();
        // Else targets by stack depth (see `is_simple`).
        let mut elses: BTreeMap<usize, u32> = BTreeMap::new();
        // Dead code after a `break` until the if it is in closes.
        let mut dead_at: Option<usize> = None;
        let mut ended = false;
        let cfs = self.cfs.clone();
        let emitted_depth = |s: &Vec<(u32, bool)>| s.iter().filter(|e| e.1).count();
        for (i, cf) in cfs.iter().enumerate() {
            let i = i as u32;
            while let Some(&(t, emitted)) = stack.last() {
                if t != i {
                    break;
                }
                stack.pop();
                let els = elses.remove(&stack.len());
                if emitted {
                    self.ind -= 1;
                    self.line(if els.is_some() { "} else {" } else { "}" });
                    if els.is_some() {
                        self.ind += 1;
                    }
                }
                if let Some(d) = dead_at
                    && emitted_depth(&stack) < d
                {
                    dead_at = None;
                }
                if let Some(u) = els {
                    stack.push((u, emitted));
                }
            }
            let dead = dead_at.is_some();
            let op = cf.op();
            if op == CfOp::CondJmp && cf.jmp_unconditional() {
                // An else (checked by `is_simple`).
                let open: Vec<u32> = stack.iter().map(|e| e.0).collect();
                let u = self.else_jump(i, &open).expect("else jump");
                elses.insert(stack.len() - 1, u);
                continue;
            }
            if op == CfOp::CondJmp {
                if dead {
                    stack.push((cf.address13(), false));
                } else {
                    let c = branch_cond(cf).unwrap_or_else(|| "true".into());
                    self.line(&format!("if (!({c})) {{"));
                    self.ind += 1;
                    stack.push((cf.address13(), true));
                }
                continue;
            }
            if dead {
                continue;
            }
            if op.is_exec() {
                self.emit_exec(cf);
                if op.is_end() {
                    self.line("break;");
                    let d = emitted_depth(&stack);
                    if d == 0 {
                        // Nothing after this is reachable.
                        stack.clear();
                        ended = true;
                        break;
                    }
                    dead_at = Some(d);
                }
            }
        }
        while let Some((_, emitted)) = stack.pop() {
            if emitted {
                self.ind -= 1;
                self.line("}");
            }
        }
        if !ended {
            self.line("break;");
        }
        self.ind -= 1;
        self.line("}");
    }

    fn emit_switch(&mut self) {
        let n = self.cfs.len() as u32;
        let cfs = self.cfs.clone();
        let tgt = |t: u32| if t >= n { PC_END } else { t };
        // Loop pairing: static nesting depth and repeat flag per LoopStart/End.
        let mut loop_info: BTreeMap<u32, (usize, bool)> = BTreeMap::new();
        let mut lstack: Vec<(u32, bool)> = Vec::new();
        for (i, cf) in cfs.iter().enumerate() {
            match cf.op() {
                CfOp::LoopStart => {
                    let d = lstack.len();
                    loop_info.insert(i as u32, (d, cf.loop_repeat()));
                    lstack.push((i as u32, cf.loop_repeat()));
                    self.loop_depth_max = self.loop_depth_max.max(d + 1);
                }
                CfOp::LoopEnd => {
                    if let Some((_, rep)) = lstack.pop() {
                        loop_info.insert(i as u32, (lstack.len(), rep));
                    } else {
                        self.note("loop end without loop start");
                        loop_info.insert(i as u32, (0, false));
                        self.loop_depth_max = self.loop_depth_max.max(1);
                    }
                }
                _ => {}
            }
        }
        // Block leaders.
        let mut leaders: BTreeSet<u32> = BTreeSet::new();
        leaders.insert(0);
        for (i, cf) in cfs.iter().enumerate() {
            let i = i as u32;
            let op = cf.op();
            let branch = match op {
                CfOp::CondJmp | CfOp::CondCall | CfOp::LoopStart | CfOp::LoopEnd => {
                    leaders.insert(tgt(cf.address13()));
                    true
                }
                CfOp::Return => true,
                _ => op.is_end(),
            };
            if branch {
                leaders.insert(tgt(i + 1));
            }
        }
        leaders.remove(&PC_END);

        self.line("var pc: u32 = 0u;");
        self.line("loop {");
        self.ind += 1;
        self.line("switch pc {");
        self.ind += 1;
        let leader_list: Vec<u32> = leaders.iter().copied().collect();
        for (bi, &start) in leader_list.iter().enumerate() {
            let end = leader_list.get(bi + 1).copied().unwrap_or(n);
            self.line(&format!("case {start}u: {{"));
            self.ind += 1;
            let mut terminated = false;
            for i in start..end {
                let cf = cfs[i as usize];
                let next = tgt(i + 1);
                let op = cf.op();
                match op {
                    _ if op.is_exec() => {
                        self.emit_exec(&cf);
                        if op.is_end() {
                            self.line(&format!("pc = {PC_END}u;"));
                            terminated = true;
                        }
                    }
                    CfOp::CondJmp => {
                        let t = tgt(cf.address13());
                        match branch_cond(&cf) {
                            Some(c) => self.line(&format!(
                                "if ({c}) {{ pc = {t}u; }} else {{ pc = {next}u; }}"
                            )),
                            None => self.line(&format!("pc = {t}u;")),
                        }
                        terminated = true;
                    }
                    CfOp::CondCall => {
                        self.uses_calls = true;
                        let t = tgt(cf.address13());
                        let call = format!("cs[csp & 3u] = {next}u; csp = csp + 1u; pc = {t}u;");
                        match branch_cond(&cf) {
                            Some(c) => self
                                .line(&format!("if ({c}) {{ {call} }} else {{ pc = {next}u; }}")),
                            None => self.line(&call),
                        }
                        terminated = true;
                    }
                    CfOp::Return => {
                        self.uses_calls = true;
                        self.line(&format!(
                            "if (csp == 0u) {{ pc = {PC_END}u; }} else {{ csp = csp - 1u; pc = cs[csp & 3u]; }}"
                        ));
                        terminated = true;
                    }
                    CfOp::LoopStart => {
                        let (d, rep) = loop_info[&i];
                        let skip = tgt(cf.address13());
                        self.line("{");
                        self.ind += 1;
                        self.line(&format!("let lk = {};", loop_const(cf.loop_id())));
                        self.line(&format!("lc{d} = lk & 0xFFu;"));
                        if !rep {
                            self.line(&format!("al{d} = aL;"));
                            self.line("aL = i32((lk >> 8u) & 0xFFu);");
                            self.line(&format!(
                                "if (lc{d} == 0u) {{ aL = al{d}; pc = {skip}u; }} else {{ pc = {next}u; }}"
                            ));
                        } else {
                            self.line(&format!(
                                "if (lc{d} == 0u) {{ pc = {skip}u; }} else {{ pc = {next}u; }}"
                            ));
                        }
                        self.ind -= 1;
                        self.line("}");
                        terminated = true;
                    }
                    CfOp::LoopEnd => {
                        let (d, rep) = loop_info[&i];
                        let body = tgt(cf.address13());
                        self.line("{");
                        self.ind += 1;
                        self.line(&format!("lc{d} = lc{d} - 1u;"));
                        if !rep {
                            self.line(&format!("let lk = {};", loop_const(cf.loop_id())));
                            self.line("aL = aL + (bitcast<i32>(lk << 8u) >> 24u);");
                        }
                        let mut brk = format!("lc{d} == 0u");
                        if cf.loop_predicated_break() {
                            brk = format!("{brk} || p0 == {}", cf.condition());
                        }
                        let restore = if rep {
                            String::new()
                        } else {
                            format!("aL = al{d}; ")
                        };
                        self.line(&format!(
                            "if ({brk}) {{ {restore}pc = {next}u; }} else {{ pc = {body}u; }}"
                        ));
                        self.ind -= 1;
                        self.line("}");
                        terminated = true;
                    }
                    _ => {}
                }
                if terminated {
                    break;
                }
            }
            if !terminated {
                self.line(&format!("pc = {}u;", tgt(end)));
            }
            self.ind -= 1;
            self.line("}");
        }
        self.line(&format!("default: {{ pc = {PC_END}u; }}"));
        self.ind -= 1;
        self.line("}");
        self.line(&format!("if (pc == {PC_END}u) {{ break; }}"));
        self.ind -= 1;
        self.line("}");
    }

    // ------------------------------------------------------------ assembly

    fn assemble(&mut self) -> String {
        let mut w = String::new();
        let pixel = self.pixel;
        // Inputs and param_gen count as registers.
        let ninterp = (self.opts.interpolator_count as u32).min(16);
        if pixel {
            if ninterp > 0 {
                self.touch_reg(ninterp - 1);
            }
            if let Some(p) = self.opts.ps_param_gen {
                self.touch_reg((p as u32).min(63));
            }
        }

        w += "diagnostic(off, derivative_uniformity);\n\n";
        w += HEADER;
        for &(slot, d) in &self.textures {
            let (ty, b) = match d {
                2 => ("texture_3d<f32>", binding::TEX3D + slot as u32),
                3 => ("texture_cube<f32>", binding::TEXCUBE + slot as u32),
                _ => ("texture_2d<f32>", slot as u32),
            };
            let n = match d {
                2 => format!("3d_{slot}"),
                3 => format!("cube_{slot}"),
                _ => format!("2d_{slot}"),
            };
            let _ = writeln!(
                w,
                "@group({}) @binding({b}) var t{n}: {ty};",
                binding::TEX_SET
            );
            let _ = writeln!(w, "@group({SAMPLER_SET}) @binding({b}) var s{n}: sampler;");
        }
        w += "\n";
        if self.generic.is_some() {
            let generic = crate::generic::wgsl();
            w += &generic;
            w += &helpers(&format!("{}{generic}", self.body));
            // Each fetch's register write, now the registers are known.
            let set = if self.reg_array {
                "r[fd & 127u] = gswz(r[fd & 127u], vv, fw.y);".to_string()
            } else {
                // Read, swizzle once, write back: one swizzle per fetch.
                let read: String = (0..=self.max_reg).map(|i| format!(" case {i}u: {{ fr = r{i}; }}")).collect();
                let write: String = (0..=self.max_reg).map(|i| format!(" case {i}u: {{ r{i} = fr; }}")).collect();
                format!("var fr = vec4<f32>(0.0);\n        switch (fd) {{{read} default: {{}} }}\n        fr = gswz(fr, vv, fw.y);\n        switch (fd) {{{write} default: {{}} }}")
            };
            self.body = self.body.replace(GENERIC_DST, &set);
        } else {
            w += &helpers(&self.body);
        }
        w += "\n";

        // Entry point.
        let mut locals = String::new();
        let l = &mut locals;
        if self.reg_array {
            *l += "    var r: array<vec4<f32>, 128>;\n";
        } else {
            for i in 0..=self.max_reg {
                let _ = writeln!(l, "    var r{i}: vec4<f32>;");
            }
        }
        if self.generic.is_some() {
            *l += "    var gvi: i32 = 0;\n    var gcn: u32 = 95u;\n    var gst: u32 = 0u;\n";
        }
        *l += "    var ps: f32 = 0.0;\n    var p0: bool = false;\n    var a0: i32 = 0;\n    var aL: i32 = 0;\n";
        *l +=
            "    var tex_lod: f32 = 0.0;\n    var grad_h: vec4<f32>;\n    var grad_v: vec4<f32>;\n";
        for d in 0..self.loop_depth_max {
            let _ = writeln!(l, "    var lc{d}: u32 = 0u;\n    var al{d}: i32 = 0;");
        }
        if self.uses_calls {
            *l += "    var cs: array<u32, 4>;\n    var csp: u32 = 0u;\n";
        }
        let r = |i: u32, arr: bool| {
            if arr {
                format!("r[{i}]")
            } else {
                format!("r{i}")
            }
        };
        if pixel {
            *l += "    var killed: bool = false;\n";
            for i in 0..4 {
                let _ = writeln!(l, "    var oc{i}: vec4<f32>;");
            }
            *l += "    var odepth: vec4<f32>;\n";
            for i in 0..ninterp {
                let _ = writeln!(l, "    {} = i{i};", r(i, self.reg_array));
            }
            if let Some(p) = self.opts.ps_param_gen {
                // The pixel position (centre, .5) with the facing in x's sign,
                // and the point sprite coordinate in z/w (0 off points).
                let zw = if self.opts.ps_point_coord {
                    "point_coord"
                } else {
                    "vec2<f32>(0.0)"
                };
                let _ = writeln!(
                    l,
                    "    {} = vec4<f32>(vpos_x(frag_pos.x) * select(-1.0, 1.0, front_facing), frag_pos.y / sys.res_scale.y, {zw});",
                    r((p as u32).min(63), self.reg_array)
                );
            }
        } else {
            *l += "    var o_pos: vec4<f32>;\n    var o_pts: vec4<f32>;\n";
            for i in 0..16 {
                let _ = writeln!(l, "    var o{i}: vec4<f32>;");
            }
            // A vertex shader starts with the vertex index in r0.x (point
            // sprites: the guest index above the corner bits).
            let index = if self.opts.vs_point_sprite {
                "(vertex_index >> 2u)"
            } else {
                "vertex_index"
            };
            let _ = writeln!(
                l,
                "    {} = vec4<f32>(f32({index}), 0.0, 0.0, 0.0);",
                r(0, self.reg_array)
            );
        }

        if pixel {
            let ct_written = self.info.color_targets;
            let ct = ct_written & !self.opts.ps_dropped_outputs;
            let has_out = ct != 0 || self.info.writes_depth;
            if has_out {
                w += "struct PsOut {\n";
                for i in 0..4 {
                    if ct & (1 << i) != 0 {
                        let _ = writeln!(w, "    @location({i}) c{i}: vec4<f32>,");
                    }
                }
                if self.info.writes_depth {
                    w += "    @builtin(frag_depth) depth: f32,\n";
                }
                w += "}\n\n";
            }
            w += "@fragment\nfn main(@builtin(position) frag_pos: vec4<f32>, @builtin(front_facing) front_facing: bool";
            for i in 0..ninterp {
                let _ = write!(w, ", @location({i}) i{i}: vec4<f32>");
            }
            if self.opts.ps_point_coord && self.opts.ps_param_gen.is_some() {
                let _ = write!(
                    w,
                    ", @location({}) point_coord: vec2<f32>",
                    crate::POINT_COORD_LOCATION
                );
            }
            w += ")";
            if has_out {
                w += " -> PsOut";
            }
            w += " {\n";
            w += &locals;
            w += &self.body;
            if ct_written & 1 != 0 {
                w += ALPHA_TEST;
            }
            if ct_written & 1 != 0 {
                let _ = writeln!(w, "    if ((sys.flags & {}u) != 0u) {{ killed = false; oc0 = vec4<f32>(0.0, 0.0, 0.0, 1.0); }}", crate::FLAG_UI_FILL);
            }
            w += "    if (killed) { discard; }\n";
            if has_out {
                w += "    var out: PsOut;\n";
                for i in 0..4 {
                    if ct & (1 << i) != 0 {
                        // The target's exponent bias and EDRAM format range.
                        let _ = writeln!(
                            w,
                            "    out.c{i} = clamp(oc{i} * sys.color_exp_scale[{i}], sys.color_clamp[{i}].xxxz, sys.color_clamp[{i}].yyyw);"
                        );
                    }
                }
                if self.info.writes_depth {
                    w += "    out.depth = odepth.x;\n";
                }
                w += "    return out;\n";
            }
            w += "}\n";
            self.info.interpolators = ninterp as u8;
        } else {
            w += "struct VsOut {\n    @invariant @builtin(position) pos: vec4<f32>,\n";
            for i in 0..16 {
                let _ = writeln!(w, "    @location({i}) o{i}: vec4<f32>,");
            }
            // Becomes the PointSize builtin in the SPIR-V (WGSL has none).
            let _ = writeln!(w, "    @location({POINT_SIZE_LOCATION}) point_size: f32,");
            if self.opts.vs_point_sprite {
                let _ = writeln!(
                    w,
                    "    @location({}) point_coord: vec2<f32>,",
                    crate::POINT_COORD_LOCATION
                );
            }
            w += "}\n\n";
            w += "@vertex\nfn main(@builtin(vertex_index) vertex_index: u32) -> VsOut {\n";
            w += &locals;
            w += &self.body;
            w += "    var out: VsOut;\n    var p = o_pos;\n";
            let _ = writeln!(
                w,
                "    if ((sys.flags & {}u) != 0u) {{ p.w = 1.0 / p.w; }}",
                crate::FLAG_W_IS_RCP
            );
            w += "    out.pos = vec4<f32>(p.xyz * sys.ndc_scale.xyz + sys.ndc_offset.xyz * p.w, p.w);\n";
            // 2D UI in a 21:9 frame: narrowed to 16:9 about the centre.
            let _ = writeln!(
                w,
                "    if (sys.ui_squeeze.x != 0.0) {{\n        let ux = out.pos.x / out.pos.w;\n        let edge = abs(ux - sys.ui_squeeze.z) <= sys.ui_squeeze.y || abs(ux - sys.ui_squeeze.w) <= sys.ui_squeeze.y;\n        if ((sys.flags & {}u) == 0u || !edge) {{\n            let uc = (sys.ui_squeeze.z + sys.ui_squeeze.w) * 0.5;\n            out.pos.x = (uc + (ux - uc) / sys.ui_squeeze.x) * out.pos.w;\n        }}\n    }}",
                crate::FLAG_UI_EDGES
            );
            for i in 0..16 {
                let _ = writeln!(w, "    out.o{i} = o{i};");
            }
            if self.info.writes_point_size {
                w += "    out.point_size = select(sys.point_size, o_pts.x, o_pts.x > 0.0);\n";
            } else {
                w += "    out.point_size = sys.point_size;\n";
            }
            if self.opts.vs_point_sprite {
                // The corner of a screen-aligned square around the point, in
                // clip space (pixels x 2 / target size x w).
                w += "    var psize = sys.point_size_xy;\n";
                if self.info.writes_point_size {
                    w += "    if (o_pts.x > 0.0) { psize = vec2<f32>(clamp(o_pts.x, sys.point_minmax.x, sys.point_minmax.y)); }\n";
                }
                w += "    let corner = vec2<f32>(f32(vertex_index & 1u), f32((vertex_index >> 1u) & 1u));\n";
                w += "    out.pos = vec4<f32>(out.pos.xy + (corner * 2.0 - 1.0) * psize / sys.target_size * out.pos.w, out.pos.zw);\n";
                w += "    out.point_coord = corner;\n";
            }
            w += "    return out;\n}\n";
            self.info.interpolators = (32 - self.exported_interps.leading_zeros()) as u8;
        }
        self.info.vertex_fetch_constants = self.vfetch_consts.iter().copied().collect();
        self.info.notes = self.notes.iter().cloned().collect();
        w
    }
}

/// Stands for a generic vertex fetch's register write until the registers
/// are known (`Gen::assemble`).
const GENERIC_DST: &str = "/*generic fetch destination*/";

/// Descriptor set the WGSL declares samplers in; the SPIR-V post-pass
/// merges each with the texture at the same binding of `binding::TEX_SET`
/// into one combined image sampler.
pub(crate) const SAMPLER_SET: u32 = 2;
/// VS output location that the SPIR-V post-pass turns into PointSize.
pub(crate) const POINT_SIZE_LOCATION: u32 = 16;

const HEADER: &str = r#"struct BoolLoopConstants {
    bools: array<vec4<u32>, 2>,
    loops: array<vec4<u32>, 8>,
}

struct SystemConstants {
    ndc_scale: vec4<f32>,
    ndc_offset: vec4<f32>,
    flags: u32,
    alpha_func: u32,
    alpha_ref: f32,
    point_size: f32,
    target_size: vec2<f32>,
    pad: vec2<f32>,
    color_exp_scale: vec4<f32>,
    color_clamp: array<vec4<f32>, 4>,
    point_size_xy: vec2<f32>,
    point_minmax: vec2<f32>,
    res_scale: vec2<f32>,
    scaled_textures: u32,
    ui_centre: f32,
    ui_squeeze: vec4<f32>,
}

@group(0) @binding(0) var<storage, read> mem: array<u32>;
@group(0) @binding(1) var<uniform> fc: array<vec4<f32>, 512>;
@group(0) @binding(2) var<uniform> bl: BoolLoopConstants;
@group(0) @binding(3) var<uniform> fk: array<vec4<u32>, 48>;
@group(0) @binding(4) var<uniform> sys: SystemConstants;

// Texture slots bound at the render scale: their sizes in the game's
// texels are the image's over this (per axis: x is wider in 21:9 frames).
fn tex_scale(slot: u32) -> vec2<f32> {
    return select(vec2<f32>(1.0), sys.res_scale, ((sys.scaled_textures >> slot) & 1u) != 0u);
}

// A pixel's x in the game's pixels (vPos); narrowed about the frame's centre
// like the geometry in 2D UI draws of a 21:9 frame.
fn vpos_x(x: f32) -> f32 {
    let gx = x / sys.res_scale.x;
    if (sys.ui_squeeze.x == 0.0) { return gx; }
    return sys.ui_centre + (gx - sys.ui_centre) * sys.ui_squeeze.x;
}
"#;

/// ALU and fetch helpers. Xenos multiplies (mul, mad, dp, muls*): 0 times
/// anything is 0, infinity and NaN included. max/min as the hardware
/// compares (`a >= b ? a : b`, `a < b ? a : b`); saturate sends NaN to 0.
const HELPERS: &[&str] = &[
    r#"const FLT_MAX: f32 = 3.40282346638528859812e+38f;
"#,
    r#"fn xmul4(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return select(a * b, vec4<f32>(0.0), (a == vec4<f32>(0.0)) | (b == vec4<f32>(0.0)));
}
"#,
    r#"fn xmul1(a: f32, b: f32) -> f32 {
    return select(a * b, 0.0, (a == 0.0) | (b == 0.0));
}
"#,
    r#"fn xmax4(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> { return select(b, a, a >= b); }
"#,
    r#"fn xmin4(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> { return select(b, a, a < b); }
"#,
    r#"fn xmax1(a: f32, b: f32) -> f32 { return select(b, a, a >= b); }
"#,
    r#"fn xmin1(a: f32, b: f32) -> f32 { return select(b, a, a < b); }
"#,
    r#"fn sat4(v: vec4<f32>) -> vec4<f32> {
    return select(select(v, vec4<f32>(1.0), v > vec4<f32>(1.0)), vec4<f32>(0.0), !(v > vec4<f32>(0.0)));
}
"#,
    r#"fn sat1(v: f32) -> f32 { return select(select(v, 1.0, v > 1.0), 0.0, !(v > 0.0)); }
"#,
    r#"fn b2f4(c: vec4<bool>) -> vec4<f32> { return select(vec4<f32>(0.0), vec4<f32>(1.0), c); }
"#,
    r#"fn b2f1(c: bool) -> f32 { return select(0.0, 1.0, c); }
"#,
    r#"fn xdp4(a: vec4<f32>, b: vec4<f32>) -> f32 { let p = xmul4(a, b); return p.x + p.y + p.z + p.w; }
"#,
    r#"fn xdp3(a: vec4<f32>, b: vec4<f32>) -> f32 { let p = xmul4(a, b); return p.x + p.y + p.z; }
"#,
    r#"fn xdp2(a: vec4<f32>, b: vec4<f32>) -> f32 { let p = xmul4(a, b); return p.x + p.y; }
"#,
    r#"fn xmax4c(v: vec4<f32>) -> f32 { return xmax1(xmax1(v.x, v.y), xmax1(v.z, v.w)); }
"#,
    r#"fn xfinite(x: f32) -> bool { return abs(x) <= FLT_MAX; }
"#,
    r#"fn xclampmax(x: f32) -> f32 { return select(x, select(FLT_MAX, -FLT_MAX, x < 0.0), abs(x) > FLT_MAX); }
"#,
    r#"fn xflushinf(x: f32) -> f32 { return select(x, 0.0, abs(x) > FLT_MAX); }
"#,
    r#"fn xmuls_prev2(a: f32, b: f32, prev: f32) -> f32 {
    let bad = prev == -FLT_MAX || !xfinite(prev) || !xfinite(b) || b <= 0.0;
    return select(xmul1(a, prev), -FLT_MAX, bad);
}
"#,
    r#"// cube: operands are r.zzxy and r.yxzz. Result (T, S, 2 * major axis, face).
fn xcube(s0: vec4<f32>, s1: vec4<f32>) -> vec4<f32> {
    let x = s0.z;
    let y = s0.w;
    let z = s0.x;
    let ax = abs(x);
    let ay = abs(y);
    let az = abs(z);
    if (az >= ax && az >= ay) {
        return vec4<f32>(-y, select(x, -x, z < 0.0), 2.0 * z, select(4.0, 5.0, z < 0.0));
    }
    if (ay >= ax) {
        return vec4<f32>(select(z, -z, y < 0.0), x, 2.0 * y, select(2.0, 3.0, y < 0.0));
    }
    return vec4<f32>(-y, select(-z, z, x < 0.0), 2.0 * x, select(0.0, 1.0, x < 0.0));
}
"#,
    r#"// tfetchCube coordinates (S, T in 1..2, face) to a direction.
fn cube_dir(c: vec3<f32>) -> vec3<f32> {
    let s = c.x * 2.0 - 3.0;
    let t = c.y * 2.0 - 3.0;
    let f = u32(clamp(floor(c.z), 0.0, 5.0));
    switch f {
        case 0u: { return vec3<f32>(1.0, -t, -s); }
        case 1u: { return vec3<f32>(-1.0, -t, s); }
        case 2u: { return vec3<f32>(s, 1.0, t); }
        case 3u: { return vec3<f32>(s, -1.0, -t); }
        case 4u: { return vec3<f32>(s, -t, 1.0); }
        default: { return vec3<f32>(-s, -t, -1.0); }
    }
}
"#,
    r#"// GPU endian swap of a memory word (fetch constant endian field).
fn gswap(v: u32, e: u32) -> u32 {
    var x = v;
    if (e == 1u || e == 2u) { x = ((x & 0x00FF00FFu) << 8u) | ((x >> 8u) & 0x00FF00FFu); }
    if (e == 2u || e == 3u) { x = (x << 16u) | (x >> 16u); }
    return x;
}
"#,
    r#"// Texture fetch constant sign modes 2 (2x - 1) and 3 (gamma: the Xenos
// piecewise-linear degamma), per component after the constant's swizzle,
// when the renderer sets FLAG_TEXTURE_SIGNS.
fn tex_signs(v: vec4<f32>, slot: u32) -> vec4<f32> {
    if ((sys.flags & 2u) == 0u) { return v; }
    let i0 = slot * 6u;
    let i3 = i0 + 3u;
    let d0 = fk[i0 / 4u][i0 % 4u];
    let d3 = fk[i3 / 4u][i3 % 4u];
    var o = v;
    for (var i = 0u; i < 4u; i = i + 1u) {
        let sw = (d3 >> (1u + 3u * i)) & 7u;
        if (sw < 4u) {
            let sign = (d0 >> (2u + 2u * sw)) & 3u;
            let c = v[i];
            if (sign == 2u) {
                o[i] = c * 2.0 - 1.0;
            } else if (sign == 3u) {
                let x = clamp(c, 0.0, 1.0);
                o[i] = select(select(select(x * 2.0 - 1.0, x - 0.25, x < 0.75), x * 0.5 - 0.0625, x < 0.375), x * 0.25, x < 0.25);
            }
        }
    }
    return o;
}
"#,
];

/// The helpers `code` calls, with what they call.
fn helpers(code: &str) -> String {
    fn name(h: &str) -> &str {
        let decl = h
            .lines()
            .find_map(|l| l.strip_prefix("fn ").or_else(|| l.strip_prefix("const ")))
            .unwrap_or("");
        decl.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .next()
            .unwrap_or("")
    }
    let uses = |text: &str, n: &str| {
        text.match_indices(n).any(|(i, _)| {
            let before = text[..i]
                .chars()
                .last()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            let after = text[i + n.len()..]
                .chars()
                .next()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
            before && after
        })
    };
    let mut used = vec![false; HELPERS.len()];
    let mut frontier = vec![code.to_string()];
    while let Some(text) = frontier.pop() {
        for (i, h) in HELPERS.iter().enumerate() {
            if !used[i] && uses(&text, name(h)) {
                used[i] = true;
                frontier.push(h.to_string());
            }
        }
    }
    HELPERS
        .iter()
        .zip(used)
        .filter(|(_, u)| *u)
        .map(|(h, _)| *h)
        .collect::<Vec<_>>()
        .join("")
}

const ALPHA_TEST: &str = r#"    if (sys.alpha_func != 7u) {
        let aa = oc0.w;
        let ar = sys.alpha_ref;
        var apass = true;
        switch sys.alpha_func {
            case 0u: { apass = false; }
            case 1u: { apass = aa < ar; }
            case 2u: { apass = aa == ar; }
            case 3u: { apass = aa <= ar; }
            case 4u: { apass = aa > ar; }
            case 5u: { apass = aa != ar; }
            case 6u: { apass = aa >= ar; }
            default: {}
        }
        if (!apass) { killed = true; }
    }
"#;
