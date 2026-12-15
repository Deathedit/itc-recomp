//! Decoder and translator unit tests: known words from the game's shaders,
//! and synthetic microcode for the semantics (checked as WGSL text and by
//! compiling through naga and the SPIR-V post-pass).

use crate::ucode::{self, Alu, CfOp, ExecCond, Fetch, FetchOp, sop, vop};
use crate::{Options, Stage, TextureDim, translate, translate_wgsl};

// ---------------------------------------------------------------- builders

fn cf_exec(op: u64, addr: u32, count: u32, seq: u32) -> u64 {
    addr as u64 | (count as u64) << 12 | (seq as u64) << 16 | op << 44
}
fn cf_cond_exec_bool(op: u64, addr: u32, count: u32, seq: u32, b: u32, cond: bool) -> u64 {
    cf_exec(op, addr, count, seq) | (b as u64) << 34 | (cond as u64) << 42
}
fn cf_jmp(target: u32, pred: bool, cond: bool, b: u32) -> u64 {
    target as u64 | (pred as u64) << 14 | (b as u64) << 34 | (cond as u64) << 42 | 11 << 44
}
fn cf_call(target: u32, cond: bool, b: u32) -> u64 {
    target as u64 | (b as u64) << 34 | (cond as u64) << 42 | 9 << 44
}
fn cf_loop_start(skip: u32, id: u32) -> u64 {
    skip as u64 | (id as u64) << 16 | 7 << 44
}
fn cf_loop_end(body: u32, id: u32) -> u64 {
    body as u64 | (id as u64) << 16 | 8 << 44
}
const EXEC: u64 = 1;
const EXEC_END: u64 = 2;
const COND_EXEC: u64 = 3;

/// Pack CF instructions and clause instructions (which start right after
/// the CF pairs: slot `(cfs.len() + 1) / 2`).
fn program(cfs: &[u64], instrs: &[[u32; 3]]) -> Vec<u32> {
    let mut w = Vec::new();
    for pair in cfs.chunks(2) {
        let a = pair[0];
        let b = pair.get(1).copied().unwrap_or(0);
        w.push(a as u32);
        w.push(((a >> 32) as u32 & 0xFFFF) | ((b as u32 & 0xFFFF) << 16));
        w.push((b >> 16) as u32);
    }
    for i in instrs {
        w.extend_from_slice(i);
    }
    w
}
fn first_slot(ncf: usize) -> u32 {
    ncf.div_ceil(2) as u32
}

#[derive(Default, Clone, Copy)]
struct A {
    vop: u32,
    sop: u32,
    vdst: u32,
    sdst: u32,
    vmask: u32,
    smask: u32,
    export: bool,
    /// (register, is temp, swizzle, negate)
    src: [(u32, bool, u32, bool); 3],
    pred: Option<bool>,
    c0rel: bool,
    a0rel: bool,
    vsat: bool,
}
impl A {
    fn new(vop: u32, sop: u32) -> A {
        A {
            vop,
            sop,
            src: [(0, true, 0, false); 3],
            ..Default::default()
        }
    }
    fn words(&self) -> [u32; 3] {
        let d0 = self.vdst
            | self.sdst << 8
            | (self.export as u32) << 15
            | self.vmask << 16
            | self.smask << 20
            | (self.vsat as u32) << 24
            | self.sop << 26;
        let s = &self.src;
        let d1 = s[2].2
            | s[1].2 << 8
            | s[0].2 << 16
            | (s[2].3 as u32) << 24
            | (s[1].3 as u32) << 25
            | (s[0].3 as u32) << 26
            | (self.pred.unwrap_or(false) as u32) << 27
            | (self.pred.is_some() as u32) << 28
            | (self.a0rel as u32) << 29
            | (self.c0rel as u32) << 31;
        let d2 = s[2].0
            | s[1].0 << 8
            | s[0].0 << 16
            | self.vop << 24
            | (s[2].1 as u32) << 29
            | (s[1].1 as u32) << 30
            | (s[0].1 as u32) << 31;
        [d0, d1, d2]
    }
}

/// One exec_end clause of ALU instructions.
fn alu_prog(instrs: &[A]) -> Vec<u32> {
    let words: Vec<[u32; 3]> = instrs.iter().map(A::words).collect();
    program(
        &[cf_exec(EXEC_END, first_slot(1), instrs.len() as u32, 0)],
        &words,
    )
}

fn ps_opts() -> Options {
    Options {
        interpolator_count: 4,
        ps_param_gen: None,
        ..Default::default()
    }
}

fn wgsl(ucode: &[u32], stage: Stage) -> String {
    translate_wgsl(ucode, stage, &ps_opts()).unwrap().wgsl
}

/// Translate and compile; also run spirv-val when it is on PATH.
fn compiles(ucode: &[u32], stage: Stage) -> crate::Translated {
    let t = match translate(ucode, stage, &ps_opts()) {
        Ok(t) => t,
        Err(e) => {
            let w = wgsl(ucode, stage);
            panic!("translation failed: {e:#}\n{w}");
        }
    };
    spirv_val(&t.spirv, &t.wgsl);
    t
}

pub(crate) fn spirv_val(spirv: &[u32], context: &str) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let Ok(out) = std::process::Command::new("spirv-val")
        .arg("--version")
        .output()
    else {
        return;
    };
    if !out.status.success() {
        return;
    }
    let path = std::env::temp_dir().join(format!(
        "xenos-unit-{}-{}.spv",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    let bytes: Vec<u8> = spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::write(&path, bytes).unwrap();
    let r = std::process::Command::new("spirv-val")
        .args(["--target-env", "vulkan1.1"])
        .arg(&path)
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&path);
    assert!(
        r.status.success(),
        "spirv-val: {}\n{context}",
        String::from_utf8_lossy(&r.stderr)
    );
}

// ---------------------------------------------------------------- decoder

#[test]
fn cf_pair_known_words() {
    // DrawScreenVS.xvu: exec addr=3 count=2 (two fetches) + alloc.
    let cfs = ucode::decode_cf(&[0x3005_2003, 0x0000_1200, 0xC200_0000]);
    assert_eq!(cfs.len(), 2);
    assert_eq!(cfs[0].op(), CfOp::Exec);
    assert_eq!(cfs[0].exec_address(), 3);
    assert_eq!(cfs[0].exec_count(), 2);
    assert_eq!(cfs[0].exec_sequence(), 0b0101);
    assert_eq!(cfs[0].exec_cond(), ExecCond::Always);
    assert_eq!(cfs[1].op(), CfOp::Alloc);
    assert_eq!(cfs[1].alloc_type(), 1);
    // DrawScreenPS.xpu, second pair: exece addr=3 count=1 + nop.
    let cfs = ucode::decode_cf(&[
        0x0001_1002,
        0x0000_1200,
        0xC400_0000,
        0x0000_1003,
        0x0000_2200,
        0,
    ]);
    assert_eq!(cfs.len(), 4);
    assert_eq!(cfs[2].op(), CfOp::ExecEnd);
    assert_eq!((cfs[2].exec_address(), cfs[2].exec_count()), (3, 1));
    assert_eq!(cfs[3].op(), CfOp::Nop);
    assert_eq!(cfs[1].alloc_type(), 2);
}

#[test]
fn cf_conditions_and_loops() {
    let w = program(
        &[
            cf_cond_exec_bool(13, 9, 1, 0, 208, true),
            cf_jmp(5, true, false, 0),
            cf_loop_start(4, 16),
            cf_loop_end(3, 16),
        ],
        &[],
    );
    let cfs = ucode::decode_cf(&w);
    assert_eq!(cfs[0].op(), CfOp::CondExecPredClean);
    assert_eq!(
        cfs[0].exec_cond(),
        ExecCond::Bool {
            index: 208,
            value: true
        }
    );
    assert_eq!(cfs[1].op(), CfOp::CondJmp);
    assert!(cfs[1].jmp_predicated() && !cfs[1].condition() && !cfs[1].jmp_unconditional());
    assert_eq!(cfs[1].address13(), 5);
    assert_eq!(
        (cfs[2].op(), cfs[2].address13(), cfs[2].loop_id()),
        (CfOp::LoopStart, 4, 16)
    );
    assert_eq!(
        (cfs[3].op(), cfs[3].address13(), cfs[3].loop_id()),
        (CfOp::LoopEnd, 3, 16)
    );
}

#[test]
fn vertex_fetch_known_word() {
    // DrawScreenVS.xvu address 3 (container microcode: D3D patches the
    // format/stride when it binds the declaration, so they're 0 here).
    let f = Fetch([0x05F8_0000, 0x0000_023F, 0]);
    assert_eq!(f.op(), FetchOp::VertexFetch);
    assert_eq!((f.src_reg(), f.dst_reg()), (0, 0));
    assert_eq!(f.vf_constant(), 95);
    assert_eq!(f.dst_swizzle(), 0x23F);
    assert_eq!(f.vf_src_swizzle(), 0);
    assert!(!f.vf_mini());
    // A synthetic one with every field set.
    let w1 = 0x688 | 1 << 12 | 1 << 13 | 1 << 15 | 26 << 16 | ((-3i32 as u32) & 63) << 24 | 1 << 30;
    let w2 = 12 | ((-5i32 as u32) & 0x7F_FFFF) << 8;
    let f = Fetch([
        3 << 5 | 7 << 12 | 1 << 19 | 4 << 20 | 2 << 25 | 1 << 30,
        w1,
        w2,
    ]);
    assert_eq!(
        (
            f.src_reg(),
            f.dst_reg(),
            f.vf_constant(),
            f.vf_src_swizzle()
        ),
        (3, 7, 14, 1)
    );
    assert!(f.vf_signed() && f.vf_integer() && f.vf_index_rounded() && f.vf_mini());
    assert_eq!(
        (
            f.vf_format(),
            f.vf_exp_adjust(),
            f.vf_stride(),
            f.vf_offset()
        ),
        (26, -3, 12, -5)
    );
}

#[test]
fn texture_fetch_known_word() {
    // DrawScreenPS.xpu address 2: tfetch2D r1, r0.xyx, tf0.
    let f = Fetch([0x1008_1001, 0x1F1F_F688, 0x0000_4000]);
    assert_eq!(f.op(), FetchOp::TextureFetch);
    assert_eq!((f.src_reg(), f.dst_reg(), f.tf_slot()), (0, 1, 0));
    assert_eq!(f.tf_src_swizzle(), 0b00_01_00);
    assert_eq!(f.dst_swizzle(), 0x688);
    assert_eq!(
        (f.tf_mag_filter(), f.tf_min_filter(), f.tf_mip_filter()),
        (3, 3, 3)
    );
    assert!(f.tf_use_computed_lod() && !f.tf_use_register_lod());
    assert_eq!(f.tf_dimension(), 1);
    assert_eq!(f.tf_offset(), [0, 0, 0]);
    let f = Fetch([
        1,
        0,
        3 << 14 | ((-2i32 as u32) & 31) << 16 | 3 << 21 | ((-16i32 as u32) & 31) << 26 | (8 << 2),
    ]);
    assert_eq!(f.tf_dimension(), 3);
    assert_eq!(f.tf_offset(), [-2, 3, -16]);
    assert_eq!(f.tf_lod_bias(), 8);
}

#[test]
fn alu_known_word() {
    // DrawScreenPS.xpu address 3: max oC0, r1, r1 (+ retain_prev).
    let a = Alu([0xC80F_8000, 0, 0xC201_0100]);
    assert!(a.export_data());
    assert_eq!(
        (
            a.vector_dest(),
            a.vector_write_mask(),
            a.scalar_write_mask()
        ),
        (0, 0xF, 0)
    );
    assert_eq!((a.vector_op(), a.scalar_op()), (vop::MAX, sop::RETAIN_PREV));
    assert_eq!((a.src_reg(1), a.src_reg(2)), (1, 1));
    assert!(a.src_is_temp(1) && a.src_is_temp(2) && !a.src_is_temp(3));
    // Builder round trip.
    let mut b = A::new(vop::MAD, sop::MULSC1);
    b.vdst = 5;
    b.sdst = 9;
    b.vmask = 0b1010;
    b.smask = 0b0001;
    b.src = [
        (3, true, 0x1B, true),
        (200, false, 0, false),
        (17, false, 0xE4, false),
    ];
    b.pred = Some(true);
    b.c0rel = true;
    b.a0rel = true;
    let a = Alu(b.words());
    assert_eq!(
        (
            a.vector_dest(),
            a.scalar_dest(),
            a.vector_write_mask(),
            a.scalar_write_mask()
        ),
        (5, 9, 0b1010, 1)
    );
    assert_eq!((a.vector_op(), a.scalar_op()), (vop::MAD, sop::MULSC1));
    assert_eq!(
        (a.src_reg(1), a.src_swizzle(1), a.src_negate(1)),
        (3, 0x1B, true)
    );
    assert_eq!(
        (
            a.src_reg(2),
            a.src_is_temp(2),
            a.src_reg(3),
            a.src_swizzle(3)
        ),
        (200, false, 17, 0xE4)
    );
    assert!(
        a.is_predicated()
            && a.pred_condition()
            && a.const0_relative()
            && a.const_address_register_relative()
    );
    // src2 is the first constant: slot 0; src3 the second: slot 1.
    assert_eq!((a.const_slot(2), a.const_slot(3)), (0, 1));
}

#[test]
fn disassembly_mentions_everything() {
    let mut a = A::new(vop::DP3, sop::RSQ);
    a.vmask = 0x8;
    a.smask = 0x1;
    a.vdst = 2;
    a.sdst = 2;
    a.src = [
        (1, true, 0, false),
        (1, true, 0, false),
        (2 | 0x80, true, 0, false),
    ];
    let text = ucode::disassemble(&alu_prog(&[a]), true);
    assert!(text.contains("exece addr=1 count=1"), "{text}");
    assert!(
        text.contains("dp3 r2.___w, r1, r1  +  rsq r2.x___, |r2|.w"),
        "{text}"
    );
}

// ---------------------------------------------------------------- semantics

#[test]
fn alu_operands_are_read_before_writes() {
    // add r0, r1, r2 + adds r1.x, r0.wx: the scalar reads the old r0.
    let mut a = A::new(vop::ADD, sop::ADDS);
    a.vmask = 0xF;
    a.smask = 1;
    a.vdst = 0;
    a.sdst = 1;
    a.src = [
        (1, true, 0, false),
        (2, true, 0, false),
        (0, true, 0, false),
    ];
    let w = wgsl(&alu_prog(&[a]), Stage::Pixel);
    let read = w.find("let sa = r0.w;").expect(&w);
    let write = w.find("r0 = vr;").expect(&w);
    assert!(read < write, "{w}");
    assert!(w.contains("let sb = r0.x;"), "{w}");
    assert!(
        w.contains("r1 = select(r1, vec4<f32>(sr), vec4<bool>(true, false, false, false));"),
        "{w}"
    );
    compiles(&alu_prog(&[a]), Stage::Pixel);
}

#[test]
fn xenos_multiplies_and_compares() {
    let mk = |v: u32, s: u32| {
        let mut a = A::new(v, s);
        a.vmask = 0xF;
        a.smask = 0x1;
        a.vdst = 1;
        a.sdst = 2;
        a.src = [
            (0, true, 0, false),
            (1, true, 0, false),
            (2, true, 0, false),
        ];
        a
    };
    let cases: &[(u32, u32, &str, &str)] = &[
        (vop::MUL, sop::MULS, "xmul4(v1, v2)", "xmul1(sa, sb)"),
        (
            vop::MAD,
            sop::MULS_PREV,
            "xmul4(v1, v2) + v3",
            "xmul1(sa, ps)",
        ),
        (
            vop::DP4,
            sop::MULS_PREV2,
            "vec4<f32>(xdp4(v1, v2))",
            "xmuls_prev2(sa, sb, ps)",
        ),
        (
            vop::DP2ADD,
            sop::ADDS_PREV,
            "vec4<f32>(xdp2(v1, v2) + v3.x)",
            "sa + ps",
        ),
        (vop::MAX, sop::MAXS, "xmax4(v1, v2)", "xmax1(sa, sb)"),
        (vop::MIN, sop::MINS, "xmin4(v1, v2)", "xmin1(sa, sb)"),
        (vop::SGE, sop::SGES, "b2f4(v1 >= v2)", "b2f1(sa >= 0.0)"),
        (
            vop::CNDGT,
            sop::RCPC,
            "select(v3, v2, v1 > vec4<f32>(0.0))",
            "xclampmax(1.0 / sa)",
        ),
        (
            vop::MAX4,
            sop::RSQF,
            "vec4<f32>(xmax4c(v1))",
            "xflushinf(inverseSqrt(sa))",
        ),
        (
            vop::DST,
            sop::LOGC,
            "vec4<f32>(1.0, xmul1(v1.y, v2.y), v1.z, v2.w)",
            "xclampmax(log2(sa))",
        ),
        (vop::FRC, sop::SUBS_PREV, "fract(v1)", "sa - ps"),
        (vop::CUBE, sop::EXP, "xcube(v1, v2)", "exp2(sa)"),
    ];
    for &(v, s, ve, se) in cases {
        let p = alu_prog(&[mk(v, s)]);
        let w = wgsl(&p, Stage::Pixel);
        assert!(w.contains(&format!("let vr = {ve};")), "{ve}\n{w}");
        assert!(w.contains(&format!("let sr = {se};")), "{se}\n{w}");
        compiles(&p, Stage::Vertex);
        compiles(&p, Stage::Pixel);
    }
    // The helpers themselves: 0 times anything is 0.
    let w = wgsl(&alu_prog(&[mk(vop::MUL, sop::MULS)]), Stage::Pixel);
    assert!(
        w.contains("select(a * b, vec4<f32>(0.0), (a == vec4<f32>(0.0)) | (b == vec4<f32>(0.0)))"),
        "{w}"
    );
}

#[test]
fn saturate_sends_nan_to_zero() {
    let mut a = A::new(vop::ADD, sop::RETAIN_PREV);
    a.vmask = 0xF;
    a.vsat = true;
    let w = wgsl(&alu_prog(&[a]), Stage::Pixel);
    assert!(w.contains("let vr = sat4(v1 + v2);"), "{w}");
    assert!(w.contains("!(v > vec4<f32>(0.0))"), "{w}");
}

#[test]
fn predicate_ops() {
    // setp_eq_push: p0 from the .w components, result from .x.
    let mut a = A::new(vop::SETP_EQ_PUSH, sop::RETAIN_PREV);
    a.vmask = 0x1;
    let mut b = A::new(vop::ADD, sop::SETP_INV);
    b.vmask = 0xF;
    b.vdst = 3;
    b.pred = Some(true);
    let mut c = A::new(vop::ADD, sop::SETP_POP);
    c.pred = Some(false);
    c.smask = 1;
    let p = alu_prog(&[a, b, c]);
    let w = wgsl(&p, Stage::Pixel);
    assert!(w.contains("let vp = v1.w == 0.0 && v2.w == 0.0;"), "{w}");
    assert!(
        w.contains("vec4<f32>(select(v1.x + 1.0, 0.0, v1.x == 0.0 && v2.x == 0.0))"),
        "{w}"
    );
    assert!(w.contains("if (p0) {"), "{w}");
    assert!(w.contains("if (!p0) {"), "{w}");
    assert!(
        w.contains("select(select(sa, 1.0, sa == 0.0), 0.0, sp)"),
        "{w}"
    );
    assert!(w.contains("let sp = sa - 1.0 <= 0.0;"), "{w}");
    assert!(w.contains("p0 = sp;") && w.contains("p0 = vp;"), "{w}");
    compiles(&p, Stage::Pixel);
}

#[test]
fn kills_discard_at_the_end() {
    let mut a = A::new(vop::KILL_GT, sop::KILLS_ONE);
    a.vmask = 0;
    let mut e = A::new(vop::MAX, sop::RETAIN_PREV);
    e.export = true;
    e.vmask = 0xF;
    let p = alu_prog(&[a, e]);
    let t = compiles(&p, Stage::Pixel);
    assert!(t.info.uses_kill);
    assert_eq!(t.info.color_targets, 1);
    assert!(t.wgsl.contains("let vk = any(v1 > v2);"), "{}", t.wgsl);
    assert!(t.wgsl.contains("let sk = sa == 1.0;"), "{}", t.wgsl);
    let kill = t.wgsl.find("if (killed) { discard; }").unwrap();
    let alpha = t.wgsl.find("if (sys.alpha_func != 7u)").unwrap();
    assert!(alpha < kill);
    // A vertex shader ignores kills.
    let t = compiles(&p, Stage::Vertex);
    assert!(!t.info.uses_kill);
}

#[test]
fn colour_outputs_get_exp_bias_clamp_and_can_be_dropped() {
    let mut e = A::new(vop::MAX, sop::RETAIN_PREV);
    e.export = true;
    e.vmask = 0xF;
    let p = alu_prog(&[e]);
    let t = compiles(&p, Stage::Pixel);
    assert!(
        t.wgsl.contains("out.c0 = clamp(oc0 * sys.color_exp_scale[0], sys.color_clamp[0].xxxz, sys.color_clamp[0].yyyw);"),
        "{}",
        t.wgsl
    );
    // Dropped (no attachment): no output, alpha test kept, info unchanged.
    let opts = Options { ps_dropped_outputs: 1, ..ps_opts() };
    let d = translate(&p, Stage::Pixel, &opts).unwrap();
    assert_eq!(d.info.color_targets, 1);
    assert!(!d.wgsl.contains("@location(0) c0"), "{}", d.wgsl);
    assert!(d.wgsl.contains("if (sys.alpha_func != 7u)"), "{}", d.wgsl);
}

#[test]
fn exports_fill_overlap_with_one_and_zero() {
    // z_test_ps.xpu: max oC0._yzw, r0, r0 + maxs oC0.xyzw, c255.x, c255.x
    let a = Alu([0x14FE_C000, 0x0000_006C, 0xC200_00FF]);
    assert!(a.export_data());
    let p = program(&[cf_exec(EXEC_END, 1, 1, 0)], &[a.0]);
    let w = wgsl(&p, Stage::Pixel);
    assert!(w.contains("oc0 = vec4<f32>(sr, 1.0, 1.0, 1.0);"), "{w}");
    assert!(w.contains("let sa = fc[511].x;"), "{w}");
    // scalar_dest_relative on an export: unwritten components become 0.
    let mut b = A::new(vop::ADD, sop::RETAIN_PREV);
    b.export = true;
    b.vdst = 62;
    b.vmask = 0b0011;
    let mut wds = b.words();
    wds[0] |= 1 << 14;
    let p = program(&[cf_exec(EXEC_END, 1, 1, 0)], &[wds]);
    let w = wgsl(&p, Stage::Vertex);
    assert!(
        w.contains("o_pos = vec4<f32>(vr.x, vr.y, 0.0, 0.0);"),
        "{w}"
    );
    // VS exports: interpolators, point size.
    let mut c = A::new(vop::ADD, sop::RETAIN_PREV);
    c.export = true;
    c.vdst = 5;
    c.vmask = 0xF;
    let mut d = c;
    d.vdst = 63;
    d.vmask = 1;
    let t = compiles(&alu_prog(&[c, d]), Stage::Vertex);
    assert_eq!(t.info.interpolators, 6);
    assert!(t.info.writes_point_size);
    assert!(
        t.wgsl
            .contains("out.point_size = select(sys.point_size, o_pts.x, o_pts.x > 0.0);")
    );
    assert!(
        t.wgsl
            .contains("sys.ndc_scale.xyz + sys.ndc_offset.xyz * p.w")
    );
}

#[test]
fn point_size_becomes_a_builtin() {
    let mut c = A::new(vop::ADD, sop::RETAIN_PREV);
    c.export = true;
    c.vdst = 62;
    c.vmask = 0xF;
    let t = compiles(&alu_prog(&[c]), Stage::Vertex);
    // OpDecorate %x BuiltIn PointSize, and no Location 16.
    let s = &t.spirv;
    let mut i = 5;
    let (mut point_size, mut loc16) = (false, false);
    while i < s.len() {
        let n = (s[i] >> 16) as usize;
        if s[i] & 0xFFFF == 71 && n >= 4 {
            point_size |= s[i + 2] == 11 && s[i + 3] == 1;
            loc16 |= s[i + 2] == 30 && s[i + 3] == 16;
        }
        i += n;
    }
    assert!(point_size && !loc16);
}

#[test]
fn relative_constants_and_registers() {
    // mul r1, c7[a0], r2[aL]  (PS: constants at 256+)
    let mut a = A::new(vop::MUL, sop::RETAIN_PREV);
    a.vmask = 0xF;
    a.vdst = 1;
    a.src = [
        (7, false, 0, false),
        (2 | 0x40, true, 0, false),
        (0, true, 0, false),
    ];
    a.c0rel = true;
    a.a0rel = true;
    let p = alu_prog(&[a]);
    let w = wgsl(&p, Stage::Pixel);
    assert!(
        w.contains("let v1 = fc[256u + (u32(7 + a0) & 255u)];"),
        "{w}"
    );
    assert!(w.contains("let v2 = r[u32(2 + aL) & 127u];"), "{w}");
    assert!(w.contains("var r: array<vec4<f32>, 128>;"), "{w}");
    compiles(&p, Stage::Pixel);
    // Second constant operand uses const1_relative; vertex shader constants at 0.
    let mut b = A::new(vop::ADD, sop::RETAIN_PREV);
    b.vmask = 0xF;
    b.src = [
        (3, false, 0, false),
        (9, false, 0, false),
        (0, true, 0, false),
    ];
    let mut wd = b.words();
    wd[1] |= 1 << 30;
    let w = wgsl(
        &program(&[cf_exec(EXEC_END, 1, 1, 0)], &[wd]),
        Stage::Vertex,
    );
    assert!(
        w.contains("let v1 = fc[3];") && w.contains("let v2 = fc[0u + (u32(9 + aL) & 255u)];"),
        "{w}"
    );
}

#[test]
fn maxa_sets_a0_after_reading() {
    let mut a = A::new(vop::MAXA, sop::MAXAS);
    a.vmask = 0xF;
    a.smask = 0;
    let w = wgsl(&alu_prog(&[a]), Stage::Vertex);
    assert!(
        w.contains("let va0 = i32(clamp(floor(v1.w + 0.5), -256.0, 255.0));"),
        "{w}"
    );
    assert!(
        w.contains("let sa0 = i32(clamp(floor(sa + 0.5), -256.0, 255.0));"),
        "{w}"
    );
    assert!(w.find("a0 = sa0;").unwrap() > w.find("let sr").unwrap());
}

#[test]
fn structured_control_flow() {
    // exec; cjmp 4 if !b3; exec; cexec b5 (end) ... ; exec_end
    let s = first_slot(5);
    let alu = {
        let mut a = A::new(vop::ADD, sop::RETAIN_PREV);
        a.vmask = 0xF;
        a.words()
    };
    let p = program(
        &[
            cf_exec(EXEC, s, 1, 0),
            cf_jmp(4, false, false, 3),
            cf_exec(EXEC, s, 1, 0),
            cf_cond_exec_bool(COND_EXEC + 1, s, 1, 0, 5, true),
            cf_exec(EXEC_END, s, 1, 0),
        ],
        &[alu],
    );
    let t = compiles(&p, Stage::Vertex);
    assert!(!t.wgsl.contains("switch pc"), "{}", t.wgsl);
    assert!(
        t.wgsl
            .contains("if (!(!(((bl.bools[0][0] >> 3u) & 1u) != 0u))) {"),
        "{}",
        t.wgsl
    );
    assert!(
        t.wgsl
            .contains("if ((((bl.bools[0][0] >> 5u) & 1u) != 0u)) {"),
        "{}",
        t.wgsl
    );
}

#[test]
fn structured_if_else() {
    // 0 exec; 1 cjmp 7 if !p0; 2 cjmp 5 if !b3; 3 exec; 4 jmp 6 (else);
    // 5 exec; 6 exec; 7 exece. The lit materials' shape: a then-block
    // that ends in an unconditional jump past the else block.
    let s = first_slot(8);
    let alu = {
        let mut a = A::new(vop::ADD, sop::RETAIN_PREV);
        a.vmask = 0xF;
        a.words()
    };
    let prog = |else_to: u32| {
        program(
            &[
                cf_exec(EXEC, s, 1, 0),
                cf_jmp(7, true, false, 0),
                cf_jmp(5, false, false, 3),
                cf_exec(EXEC, s, 1, 0),
                cf_jmp(else_to, true, true, 0) | 1 << 13, // unconditional
                cf_exec(EXEC, s, 1, 0),
                cf_exec(EXEC, s, 1, 0),
                cf_exec(EXEC_END, s, 1, 0),
            ],
            &[alu],
        )
    };
    let t = compiles(&prog(6), Stage::Pixel);
    let w = &t.wgsl;
    assert!(!w.contains("switch pc"), "{w}");
    assert_eq!(w.matches("} else {").count(), 1, "{w}");
    let (outer, inner, els) = (
        w.find("if (!(!p0)) {").unwrap(),
        w.find("if (!(!(((bl.bools[0][0] >> 3u) & 1u) != 0u))) {").unwrap(),
        w.find("} else {").unwrap(),
    );
    assert!(outer < inner && inner < els, "{w}");
    // An else jump past the enclosing if doesn't nest: the dispatch loop.
    let t = compiles(&prog(8), Stage::Pixel);
    assert!(t.wgsl.contains("switch pc"), "{}", t.wgsl);
}

#[test]
fn loops_and_backward_jumps() {
    // 0 exec; 1 loop i2 skip=4; 2 exec (r[aL]); 3 endloop body=2; 4 cjmp 6 if p0; 5 exec; 6 exece
    let s = first_slot(7);
    let mut a = A::new(vop::ADD, sop::RETAIN_PREV);
    a.vmask = 0xF;
    a.vdst = 4;
    a.src = [
        (1 | 0x40, true, 0, false),
        (2, true, 0, false),
        (0, true, 0, false),
    ];
    let p = program(
        &[
            cf_exec(EXEC, s, 1, 0),
            cf_loop_start(4, 2),
            cf_exec(EXEC, s, 1, 0),
            cf_loop_end(2, 2),
            cf_jmp(6, true, true, 0) | 1 << 13, // unconditional
            cf_exec(EXEC, s, 1, 0),
            cf_exec(EXEC_END, s, 1, 0),
        ],
        &[a.words()],
    );
    let t = compiles(&p, Stage::Pixel);
    let w = &t.wgsl;
    assert!(w.contains("switch pc"), "{w}");
    assert!(w.contains("let lk = bl.loops[0][2];"), "{w}");
    assert!(
        w.contains("if (lc0 == 0u) { aL = al0; pc = 4u; } else { pc = 2u; }"),
        "{w}"
    );
    assert!(
        w.contains("aL = aL + (bitcast<i32>(lk << 8u) >> 24u);"),
        "{w}"
    );
    assert!(
        w.contains("if (lc0 == 0u) { aL = al0; pc = 4u; } else { pc = 2u; }"),
        "{w}"
    );
    assert!(w.contains("pc = 6u;"), "{w}");
}

#[test]
fn calls_and_nested_loops_compile() {
    let s = first_slot(8);
    let mut a = A::new(vop::ADD, sop::RETAIN_PREV);
    a.vmask = 0xF;
    let p = program(
        &[
            cf_loop_start(5, 0),
            cf_loop_start(4, 1) | 1 << 13, // repeat
            cf_exec(EXEC, s, 1, 0),
            cf_loop_end(2, 1),
            cf_loop_end(1, 0),
            cf_call(7, true, 9),
            cf_exec(EXEC_END, s, 1, 0),
            10 << 44, // ret
        ],
        &[a.words()],
    );
    let cfs = ucode::decode_cf(&p);
    assert_eq!(cfs[5].op(), CfOp::CondCall);
    assert_eq!(cfs[7].op(), CfOp::Return);
    let t = compiles(&p, Stage::Vertex);
    assert!(t.wgsl.contains("var lc1: u32"), "{}", t.wgsl);
    assert!(t.wgsl.contains("cs[csp & 3u] = 6u;"), "{}", t.wgsl);
}

#[test]
fn vertex_fetch_formats() {
    let formats = [
        2u32, 6, 7, 16, 17, 24, 25, 26, 30, 31, 32, 33, 34, 35, 36, 37, 38, 57,
    ];
    for &fmt in &formats {
        for &(signed, int) in &[(false, false), (true, false), (true, true), (false, true)] {
            // vfetch r1.xyzw, r0.x, vf95, stride 4, offset 1, exp_adjust 2 (fixed formats)
            let w0 = 1 << 12 | 1 << 19 | 31 << 20 | 2 << 25;
            let w1 = 0x688 | (signed as u32) << 12 | (int as u32) << 13 | fmt << 16 | 2 << 24;
            let f = [w0, w1, 4 | 1 << 8];
            let p = program(&[cf_exec(EXEC_END, 1, 1, 1)], &[f]);
            let t = compiles(&p, Stage::Vertex);
            assert_eq!(t.info.vertex_fetch_constants, vec![95]);
            assert!(t.info.notes.is_empty(), "format {fmt}: {:?}", t.info.notes);
            let w = &t.wgsl;
            assert!(
                w.contains("let vc = fk[47];") && w.contains("u32(vi * 4 + 1)"),
                "{w}"
            );
            assert!(w.contains("let w0 = gswap(mem[vb + 0u], ve);"), "{w}");
            match fmt {
                6 if signed && !int => assert!(w.contains("max(f32((bitcast<i32>(((w0 >> 8u) & 0xffu) << 24u) >> 24u)) / 127.0, -1.0) * 4.0"), "{w}"),
                6 if !signed && !int => assert!(w.contains("(f32((w0 >> 24u)) / 255.0) * 4.0"), "{w}"),
                31 => assert!(w.contains("unpack2x16float(w0).y"), "{w}"),
                57 => assert!(w.contains("bitcast<f32>(w2), 1.0)"), "{w}"),
                _ => {}
            }
        }
    }
    // Mini fetches reuse the full fetch's index and constant.
    let full = [1 << 12 | 1 << 19 | 4 << 20, 0x688 | 38 << 16, 8];
    let mini = [2 << 12 | 1 << 19, 0x688 | 6 << 16 | 1 << 30, 7 << 8];
    let t = compiles(
        &program(&[cf_exec(EXEC_END, 1, 2, 0b0101)], &[full, mini]),
        Stage::Vertex,
    );
    assert!(t.wgsl.contains("u32(vi * 8 + 7)"), "{}", t.wgsl);
    assert_eq!(t.info.vertex_fetch_constants, vec![12]);
}

#[test]
fn generic_fetch_layout() {
    use crate::generic::{PATCHED, fetch_layout};
    // As in the game's data: vfetch r1, r0.x, vf95, format 0; and r2.
    let data = [
        [1 << 12 | 1 << 19 | 31 << 20 | 2 << 25, 0x688, 0],
        [2 << 12 | 1 << 19 | 31 << 20 | 2 << 25, 0x688, 0],
    ];
    // Patched: r2.zyxw from vf94 8888 stride 4; r1 a mini 16_16 float at 1.
    let patched = [
        [2 << 12 | 1 << 19 | 31 << 20 | 1 << 25, 0xC2 | 6 << 16, 4],
        [1 << 12 | 1 << 19 | 31 << 20 | 2 << 25, 0x688 | 31 << 16 | 1 << 30, 4 | 1 << 8],
    ];
    let cfs = [cf_exec(EXEC_END, 1, 2, 0b0101)];
    let a = fetch_layout(&program(&cfs, &data)).unwrap();
    let b = fetch_layout(&program(&cfs, &patched)).unwrap();
    assert_eq!(a.key, b.key);
    assert_eq!(b.fetches, patched.to_vec());
    assert_eq!(b.push_constants()[1], [patched[1][0], patched[1][1], patched[1][2], 0]);
    // Anything else (here the index register) is a different shader.
    let mut other = patched;
    other[0][0] |= 3 << 5;
    assert_ne!(fetch_layout(&program(&cfs, &other)).unwrap().key, a.key);
    // The patched bits are what the patch changed.
    for i in 0..3 {
        assert_eq!((data[0][i] ^ patched[0][i]) & !PATCHED[i], 0);
    }
    // No vertex fetches: nothing to stand in for.
    assert!(fetch_layout(&program(&[cf_exec(EXEC_END, 1, 1, 0)], &[[0, 0, 0]])).is_none());

    let t = crate::translate_generic_fetch(&program(&cfs, &data), &ps_opts()).unwrap();
    spirv_val(&t.spirv, &t.wgsl);
    let w = &t.wgsl;
    assert!(w.contains("var<immediate> gf: GenericFetch;"), "{w}");
    assert!(w.contains("let fw = gf.f[1];"), "{w}");
    assert!(w.contains("case 2u: { fr = r2; }") && w.contains("case 2u: { r2 = fr; }"), "{w}");
    assert!(!w.contains("/*generic"), "{w}");
}

fn tfetch(dim: u32, slot: u32, extra1: u32, extra2: u32) -> [u32; 3] {
    // tfetch r1.xyzw, r0.xyz, tf<slot>
    [
        1 | 1 << 12 | slot << 20 | 0b10_01_00 << 26,
        0x688 | 3 << 12 | 3 << 14 | 1 << 28 | extra1,
        dim << 14 | extra2,
    ]
}

#[test]
fn texture_fetches() {
    let cases: Vec<([u32; 3], &str, TextureDim)> = vec![
        (
            tfetch(1, 0, 0, 0),
            "textureSample(t2d_0, s2d_0, tc)",
            TextureDim::D2,
        ),
        (
            tfetch(0, 1, 0, 0),
            "var tc = vec2<f32>(r0.x, 0.5);",
            TextureDim::D1,
        ),
        (
            tfetch(2, 2, 0, 0),
            "textureSample(t3d_2, s3d_2, tc)",
            TextureDim::D3,
        ),
        (
            tfetch(3, 3, 0, 0),
            "var tc = cube_dir(r0.xyz);",
            TextureDim::Cube,
        ),
        // unnormalised, offset (-1, 2)/2 texels
        (
            tfetch(1, 4, 0, ((-1i32 as u32) & 31) << 16 | 2 << 21),
            "tc = tc + vec2<f32>(-0.5, 1.0) / tdl;",
            TextureDim::D2,
        ),
        // no computed LOD, register LOD, bias 8/16
        (
            tfetch(1, 5, 1 << 29, 8 << 2),
            "textureSampleLevel(t2d_5, s2d_5, tc, tex_lod + 0.5)",
            TextureDim::D2,
        ),
        // computed + register LOD: bias
        (
            tfetch(1, 6, 1 << 29, 0),
            "textureSampleBias(t2d_6, s2d_6, tc, tex_lod)",
            TextureDim::D2,
        ),
        // register gradients
        (
            tfetch(1, 7, 0, 1),
            "textureSampleGrad(t2d_7, s2d_7, tc, grad_h.xy, grad_v.xy)",
            TextureDim::D2,
        ),
    ];
    for (i, (f, expect, dim)) in cases.iter().enumerate() {
        let mut f = *f;
        if i == 4 {
            f[0] |= 1 << 25; // denorm
        }
        if i == 5 {
            f[1] &= !(1 << 28); // no computed LOD
        }
        let p = program(&[cf_exec(EXEC_END, 1, 1, 1)], &[f]);
        let t = compiles(&p, Stage::Pixel);
        assert!(t.wgsl.contains(expect), "{expect}\n{}", t.wgsl);
        assert_eq!(t.info.textures.len(), 1);
        assert_eq!(t.info.textures[0].dim, *dim);
        if i == 4 {
            assert!(t.wgsl.contains("tc = tc / tdl;"), "{}", t.wgsl);
        }
        // Vertex shaders sample at an explicit level.
        let t = compiles(&p, Stage::Vertex);
        assert!(
            !t.wgsl.contains("textureSample(") && !t.wgsl.contains("textureSampleBias("),
            "{}",
            t.wgsl
        );
    }
    // Point filtering forced by the instruction; getWeights, getGradients,
    // setTexLOD, setGradients, getCompTexLOD.
    let mut point = tfetch(1, 0, 0, 0);
    point[1] &= !(0xF << 12);
    let mut weights = tfetch(1, 1, 0, 0);
    weights[0] = (weights[0] & !31) | 19;
    let mut grads = tfetch(1, 0, 0, 0);
    grads[0] = (grads[0] & !31) | 18;
    let mut setlod = tfetch(1, 0, 0, 0);
    setlod[0] = (setlod[0] & !31) | 24;
    let mut seth = tfetch(1, 0, 0, 0);
    seth[0] = (seth[0] & !31) | 25;
    let mut lod = tfetch(1, 2, 0, 0);
    lod[0] = (lod[0] & !31) | 17;
    let p = program(
        &[cf_exec(EXEC_END, 1, 6, 0b0101_0101_0101)],
        &[point, weights, grads, setlod, seth, lod],
    );
    let t = compiles(&p, Stage::Pixel);
    for e in [
        "tc = (floor(tc * td) + 0.5) / td;",
        "let tw = fract(tc * tdl - 0.5);",
        "let tv = vec4<f32>(dpdx(tc), dpdy(tc));",
        "tex_lod = r0.x;",
        "grad_h = vec4<f32>(r0.xyz, 0.0);",
        "0.5 * log2(max(dot(tlx, tlx), dot(tly, tly)))",
    ] {
        assert!(t.wgsl.contains(e), "{e}\n{}", t.wgsl);
    }
    compiles(&p, Stage::Vertex);
}

#[test]
fn combined_image_samplers_in_spirv() {
    let p = program(
        &[cf_exec(EXEC_END, 1, 2, 0b0101)],
        &[tfetch(1, 3, 0, 0), tfetch(3, 3, 0, 0)],
    );
    let t = compiles(&p, Stage::Pixel);
    // Decorations: set 1, both at binding 3 (one binding per fetch slot;
    // cube is 67 in the WGSL); nothing in set 2.
    let s = &t.spirv;
    let mut set_of = std::collections::HashMap::new();
    let mut binding_of = std::collections::HashMap::new();
    let mut sampled_image_types = 0;
    let mut i = 5;
    while i < s.len() {
        let n = (s[i] >> 16) as usize;
        match s[i] & 0xFFFF {
            71 if s[i + 2] == 34 => {
                set_of.insert(s[i + 1], s[i + 3]);
            }
            71 if s[i + 2] == 33 => {
                binding_of.insert(s[i + 1], s[i + 3]);
            }
            27 => sampled_image_types += 1,
            _ => {}
        }
        i += n;
    }
    assert!(!set_of.values().any(|&v| v == 2), "{set_of:?}");
    let textures: Vec<u32> = set_of.iter().filter(|(_, v)| **v == 1).map(|(id, _)| binding_of[id]).collect();
    assert_eq!(textures, [3, 3], "{set_of:?} {binding_of:?}");
    assert_eq!(sampled_image_types, 2);
}

#[test]
fn param_gen_and_inputs() {
    let mut e = A::new(vop::MAX, sop::RETAIN_PREV);
    e.export = true;
    e.vmask = 0xF;
    e.src = [
        (5, true, 0, false),
        (5, true, 0, false),
        (0, true, 0, false),
    ];
    let p = alu_prog(&[e]);
    let opts = Options {
        interpolator_count: 3,
        ps_param_gen: Some(5),
        ..Default::default()
    };
    let t = translate(&p, Stage::Pixel, &opts).unwrap();
    assert!(t.wgsl.contains("@location(2) i2: vec4<f32>"), "{}", t.wgsl);
    assert!(t.wgsl.contains(
        "r5 = vec4<f32>(vpos_x(frag_pos.x) * select(-1.0, 1.0, front_facing), frag_pos.y / sys.res_scale.y, vec2<f32>(0.0));"
    ));
    assert_eq!(t.info.interpolators, 3);
    spirv_val(&t.spirv, &t.wgsl);
    // Point sprites: the point coordinate in z/w, from location 17.
    let opts = Options {
        ps_point_coord: true,
        ..opts
    };
    let t = translate(&p, Stage::Pixel, &opts).unwrap();
    assert!(t.wgsl.contains("@location(17) point_coord: vec2<f32>"), "{}", t.wgsl);
    assert!(t.wgsl.contains("frag_pos.y / sys.res_scale.y, point_coord);"), "{}", t.wgsl);
    spirv_val(&t.spirv, &t.wgsl);
}

/// Point sprite VS variant: runs on the guest index (vertex index >> 2),
/// moves the position to the corner of a point_size_xy square (or oPts.x
/// clamped to point_minmax) and exports the corner at location 17.
#[test]
fn point_sprite_vertex_shader() {
    let mut c = A::new(vop::ADD, sop::RETAIN_PREV);
    c.export = true;
    c.vdst = 62;
    c.vmask = 0xF;
    let mut d = c;
    d.vdst = 63;
    d.vmask = 1;
    let opts = Options {
        vs_point_sprite: true,
        ..Default::default()
    };
    for (prog, writes_size) in [(alu_prog(&[c]), false), (alu_prog(&[c, d]), true)] {
        let t = translate(&prog, Stage::Vertex, &opts).unwrap();
        let w = &t.wgsl;
        assert!(w.contains("= vec4<f32>(f32((vertex_index >> 2u)), 0.0, 0.0, 0.0);"), "{w}");
        assert!(w.contains("@location(17) point_coord: vec2<f32>,"), "{w}");
        assert!(w.contains("let corner = vec2<f32>(f32(vertex_index & 1u), f32((vertex_index >> 1u) & 1u));"), "{w}");
        assert!(w.contains("(corner * 2.0 - 1.0) * psize / sys.target_size * out.pos.w"), "{w}");
        assert_eq!(w.contains("clamp(o_pts.x, sys.point_minmax.x, sys.point_minmax.y)"), writes_size, "{w}");
        spirv_val(&t.spirv, w);
        // SPIR-V: Location 17 decorated (OpDecorate x Location 17).
        let s = &t.spirv;
        let mut i = 5;
        let mut loc17 = false;
        while i < s.len() {
            let n = (s[i] >> 16) as usize;
            loc17 |= s[i] & 0xFFFF == 71 && n >= 4 && s[i + 2] == 30 && s[i + 3] == 17;
            i += n.max(1);
        }
        assert!(loc17);
    }
    // Without the option: the plain vertex index, no point coordinate.
    let t = translate(&alu_prog(&[c]), Stage::Vertex, &Options::default()).unwrap();
    assert!(t.wgsl.contains("= vec4<f32>(f32(vertex_index), 0.0, 0.0, 0.0);"));
    assert!(!t.wgsl.contains("point_coord"));
}

#[test]
fn empty_and_garbage_microcode_does_not_panic() {
    let mut failures = Vec::new();
    for stage in [Stage::Vertex, Stage::Pixel] {
        compiles(&[], stage);
        // Pseudo-random words: must translate or fail cleanly, never panic.
        let mut x = 0x1234_5678u32;
        for _ in 0..64 {
            let words: Vec<u32> = (0..60)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x
                })
                .collect();
            if let Err(e) = translate(&words, stage, &ps_opts()) {
                failures.push(format!("{e:#}"));
            }
        }
    }
    // Whatever the words, the WGSL is valid.
    assert!(
        failures.is_empty(),
        "{} failures, first: {}",
        failures.len(),
        failures.first().map(String::as_str).unwrap_or("")
    );
}

#[test]
fn structured_fuzz_always_valid() {
    // Random CF programs (valid shapes, random targets) over random
    // instruction words: every opcode and field combination the decoder
    // can produce must give WGSL that naga accepts.
    let mut x = 0x9E37_79B9u32;
    let mut rnd = move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    let mut failures = Vec::new();
    let mut ops_seen = std::collections::BTreeSet::new();
    for iter in 0..300 {
        let ncf = 8;
        let slot = first_slot(ncf);
        let ninstr = 24u32;
        let mut cfs = Vec::new();
        for i in 0..ncf {
            let addr = slot + rnd() % (ninstr - 6);
            let count = 1 + rnd() % 6;
            let seq = rnd() & 0xFFF;
            let cf = match rnd() % 10 {
                0 => cf_cond_exec_bool(COND_EXEC, addr, count, seq, rnd() & 255, rnd() & 1 != 0),
                1 => cf_exec(5, addr, count, seq) | ((rnd() & 1) as u64) << 42,
                2 => {
                    cf_jmp(
                        rnd() % (ncf as u32 + 1),
                        rnd() & 1 != 0,
                        rnd() & 1 != 0,
                        rnd() & 255,
                    ) | ((rnd() & 1) as u64) << 13
                }
                3 => cf_loop_start(rnd() % (ncf as u32 + 1), rnd() & 31),
                4 => cf_loop_end(rnd() % (ncf as u32), rnd() & 31) | ((rnd() & 1) as u64) << 21,
                5 if i > 4 => cf_exec(EXEC_END, addr, count, seq),
                _ => cf_exec(EXEC, addr, count, seq),
            };
            cfs.push(cf);
        }
        let instrs: Vec<[u32; 3]> = (0..ninstr)
            .map(|_| {
                let mut w = [rnd(), rnd(), rnd()];
                // Bias fetches towards real opcodes and formats.
                if rnd() & 1 == 0 {
                    let op = [0u32, 1, 16, 17, 18, 19, 24, 25, 26][(rnd() % 9) as usize];
                    w[0] = (w[0] & !31) | op;
                    if op == 0 {
                        let fmt = [6u32, 7, 16, 17, 25, 26, 31, 32, 33, 34, 35, 36, 37, 38, 57]
                            [(rnd() % 15) as usize];
                        w[1] = (w[1] & !(63 << 16)) | fmt << 16;
                    }
                }
                w
            })
            .collect();
        let p = program(&cfs, &instrs);
        let stage = if iter % 2 == 0 {
            Stage::Vertex
        } else {
            Stage::Pixel
        };
        let opts = Options {
            interpolator_count: (rnd() % 17) as u8,
            ps_param_gen: if rnd() & 1 == 0 {
                Some((rnd() % 64) as u8)
            } else {
                None
            },
            // Random dropped colour outputs.
            ps_dropped_outputs: (rnd() & 0xF) as u8,
            vs_point_sprite: rnd() & 1 == 0,
            ps_point_coord: rnd() & 1 == 0,
        };
        match translate(&p, stage, &opts) {
            Ok(t) => {
                if iter % 10 == 0 {
                    spirv_val(&t.spirv, &t.wgsl);
                }
                ops_seen.extend(translate_wgsl(&p, stage, &opts).unwrap().opcodes);
            }
            Err(e) => failures.push(format!("iter {iter}: {e:#}")),
        }
    }
    assert!(
        failures.is_empty(),
        "{} failures, first: {}",
        failures.len(),
        failures[0]
    );
    assert!(ops_seen.len() > 100, "{}", ops_seen.len());
}

/// The shaders' `SystemConstants` and the Rust struct agree: 192 bytes,
/// the scale fields and the 21:9 UI squeeze last.
#[test]
fn system_constants_layout() {
    assert_eq!(std::mem::size_of::<crate::SystemConstants>(), 192);
    assert_eq!(std::mem::offset_of!(crate::SystemConstants, ui_squeeze), 176);
    assert_eq!(std::mem::offset_of!(crate::SystemConstants, res_scale), 160);
    assert_eq!(std::mem::offset_of!(crate::SystemConstants, scaled_textures), 168);
    let d = crate::SystemConstants::default();
    assert_eq!((d.res_scale, d.scaled_textures), ([1.0, 1.0], 0));
}
