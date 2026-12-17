//! Semantic tests of the generated code (milestone M5).
//!
//! Small guest functions are assembled from hand-encoded instruction words
//! into a synthetic image, analysed and emitted by the real pipeline
//! (`analyse::Analysis::run_raw` + `itc_recomp::func::Emitter`), and written
//! with a `main` that runs them against guest memory and checks the results
//! against values worked out from the PowerPC / VMX128 definitions. The
//! program is built and run by a nested cargo (it needs guest memory at
//! `abi::GUEST_BASE`, which it maps itself).
//!
//! Run with `cargo test -p itc-recomp --test semantics`.

use analyse::{Analysis, Config, RawImage};
use itc_recomp::func::{Emitter, sym};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::path::PathBuf;
use std::process::Command;

// ------------------------------------------------------------------ encoders

fn d_form(op: u32, rt: u32, ra: u32, d: i32) -> u32 {
    op << 26 | rt << 21 | ra << 16 | (d as u32 & 0xFFFF)
}
fn x_form(op: u32, rt: u32, ra: u32, rb: u32, xo: u32, rc: bool) -> u32 {
    op << 26 | rt << 21 | ra << 16 | rb << 11 | xo << 1 | rc as u32
}
fn xo_form(rt: u32, ra: u32, rb: u32, oe: bool, xo: u32, rc: bool) -> u32 {
    31 << 26 | rt << 21 | ra << 16 | rb << 11 | (oe as u32) << 10 | xo << 1 | rc as u32
}
fn li(rt: u32, v: i32) -> u32 {
    d_form(14, rt, 0, v)
}
fn addi(rt: u32, ra: u32, v: i32) -> u32 {
    d_form(14, rt, ra, v)
}
fn lis(rt: u32, v: i32) -> u32 {
    d_form(15, rt, 0, v)
}
fn stw(rs: u32, ra: u32, d: i32) -> u32 {
    d_form(36, rs, ra, d)
}
fn stwu(rs: u32, ra: u32, d: i32) -> u32 {
    d_form(37, rs, ra, d)
}
fn lwz(rt: u32, ra: u32, d: i32) -> u32 {
    d_form(32, rt, ra, d)
}
fn mr(ra: u32, rs: u32) -> u32 {
    x_form(31, rs, ra, rs, 444, false)
}
fn rlwinm(ra: u32, rs: u32, sh: u32, mb: u32, me: u32) -> u32 {
    21 << 26 | rs << 21 | ra << 16 | sh << 11 | mb << 6 | me << 1
}
fn rlwimi(ra: u32, rs: u32, sh: u32, mb: u32, me: u32) -> u32 {
    20 << 26 | rs << 21 | ra << 16 | sh << 11 | mb << 6 | me << 1
}
fn rldicl(ra: u32, rs: u32, sh: u32, mb: u32) -> u32 {
    30 << 26 | rs << 21 | ra << 16 | (sh & 31) << 11 | ((mb & 31) << 1 | mb >> 5) << 5 | (sh >> 5) << 1
}
fn srawi(ra: u32, rs: u32, sh: u32) -> u32 {
    x_form(31, rs, ra, sh, 824, false)
}
fn cmp(crf: u32, l: u32, ra: u32, rb: u32, logical: bool) -> u32 {
    31 << 26 | crf << 23 | l << 21 | ra << 16 | rb << 11 | (if logical { 32 } else { 0 }) << 1
}
fn cmpwi(crf: u32, ra: u32, v: i32) -> u32 {
    11 << 26 | crf << 23 | ra << 16 | (v as u32 & 0xFFFF)
}
fn cmplwi(crf: u32, ra: u32, v: u32) -> u32 {
    10 << 26 | crf << 23 | ra << 16 | v
}
fn crop(xo: u32, bt: u32, ba: u32, bb: u32) -> u32 {
    x_form(19, bt, ba, bb, xo, false)
}
fn mfcr(rt: u32) -> u32 {
    x_form(31, rt, 0, 0, 19, false)
}
fn mtcrf(crm: u32, rs: u32) -> u32 {
    31 << 26 | rs << 21 | crm << 12 | 144 << 1
}
fn fp(op: u32, d: u32, a: u32, b: u32, c: u32, xo: u32) -> u32 {
    op << 26 | d << 21 | a << 16 | b << 11 | c << 6 | xo << 1
}
fn mtfsfi(crf: u32, imm: u32) -> u32 {
    63 << 26 | crf << 23 | imm << 12 | 134 << 1
}
const BLR: u32 = 0x4E80_0020;
const MFLR_R12: u32 = 0x7D88_02A6;
const MTLR_R12: u32 = 0x7D88_03A6;
fn bl(from: u32, to: u32) -> u32 {
    18 << 26 | (to.wrapping_sub(from) & 0x03FF_FFFC) | 1
}
fn bne(disp: i32) -> u32 {
    16 << 26 | 4 << 21 | 2 << 16 | (disp as u32 & 0xFFFC)
}
// VMX
fn lvx(vd: u32, ra: u32, rb: u32) -> u32 {
    x_form(31, vd, ra, rb, 103, false)
}
fn stvx(vs: u32, ra: u32, rb: u32) -> u32 {
    x_form(31, vs, ra, rb, 231, false)
}
fn lvsl(vd: u32, ra: u32, rb: u32) -> u32 {
    x_form(31, vd, ra, rb, 6, false)
}
fn lvlx(vd: u32, ra: u32, rb: u32) -> u32 {
    x_form(31, vd, ra, rb, 519, false)
}
fn lvrx(vd: u32, ra: u32, rb: u32) -> u32 {
    x_form(31, vd, ra, rb, 551, false)
}
fn vx(vd: u32, va: u32, vb: u32, xo: u32) -> u32 {
    4 << 26 | vd << 21 | va << 16 | vb << 11 | xo
}
fn va_form(vd: u32, va: u32, vb: u32, vc: u32, xo: u32) -> u32 {
    4 << 26 | vd << 21 | va << 16 | vb << 11 | vc << 6 | xo
}
// VMX128 (registers < 32, so the extension bits are 0)
fn vpermwi128(vd: u32, vb: u32, imm: u32) -> u32 {
    6 << 26 | vd << 21 | (imm & 31) << 16 | vb << 11 | (imm >> 5) << 6 | 0x210
}
fn vrlimi128(vd: u32, vb: u32, mask: u32, rot: u32) -> u32 {
    6 << 26 | vd << 21 | mask << 16 | vb << 11 | rot << 6 | 0x710
}
fn vpkd3d128(vd: u32, vb: u32, ty: u32, pack: u32, shift: u32) -> u32 {
    6 << 26 | vd << 21 | (ty << 2 | pack) << 16 | vb << 11 | shift << 6 | 0x610
}
fn vupkd3d128(vd: u32, vb: u32, imm: u32) -> u32 {
    6 << 26 | vd << 21 | imm << 16 | vb << 11 | 0x7F0
}

// ------------------------------------------------------------------ program

const BASE: u32 = 0x8200_0000;
/// Guest data area (mapped by the test program), the stack top and a jmp_buf.
const D: u32 = 0x4001_0000;
const STACK: u32 = 0x4008_0000;
const JMPBUF_HI: i32 = 0x4002;

struct Prog {
    words: Vec<u32>,
    funcs: Vec<(String, u32, u32)>,
}

impl Prog {
    fn next(&self) -> u32 {
        BASE + 4 * self.words.len() as u32
    }
    fn func(&mut self, name: &str, words: &[u32]) -> u32 {
        let a = self.next();
        self.words.extend_from_slice(words);
        self.funcs.push((name.into(), a, 4 * words.len() as u32));
        a
    }
}

struct Case {
    name: &'static str,
    /// Rust statements run before the call (`ctx`, `wr`, `w32` in scope).
    setup: String,
    /// Rust statements with `check(name, bool)` after the call.
    checks: String,
}

fn hex_bytes(b: &[u8]) -> String {
    let v: Vec<String> = b.iter().map(|x| format!("0x{x:02X}")).collect();
    format!("&[{}]", v.join(", "))
}
fn be_words(w: &[u32]) -> Vec<u8> {
    w.iter().flat_map(|x| x.to_be_bytes()).collect()
}

fn build() -> (Prog, Vec<(u32, Case)>) {
    let mut p = Prog { words: Vec::new(), funcs: Vec::new() };
    let mut cases = Vec::new();

    // ---- setjmp / longjmp: the analysis finds them by their patterns.
    let setjmp = p.func("setjmp", &[0x7C80_0026, 0xD9C3_0000, li(3, 0), BLR]); // mfcr r4; stfd f14,0(r3)
    let longjmp = p.func("longjmp", &[0xE827_0090, 0x7C8F_F120, BLR]); // ld r1,0x90(r7); mtcrf 0xFF,r4
    let thrower = {
        let a = p.next();
        p.func(
            "thrower",
            &[MFLR_R12, stw(12, 1, -8), stwu(1, 1, -0x60), li(4, 5), bl(a + 16, longjmp), addi(1, 1, 0x60), lwz(12, 1, -8), MTLR_R12, BLR],
        )
    };
    {
        let a = p.next();
        let f = p.func(
            "sj",
            &[
                MFLR_R12,
                stw(12, 1, -8),
                stwu(1, 1, -0x60),
                li(31, 0),
                lis(3, JMPBUF_HI),
                bl(a + 20, setjmp),
                cmpwi(0, 3, 0),
                bne(0x14),
                li(31, 7),
                lis(3, JMPBUF_HI),
                bl(a + 40, thrower),
                li(31, 99),
                mr(5, 3),
                mr(6, 31),
                addi(1, 1, 0x60),
                lwz(12, 1, -8),
                MTLR_R12,
                BLR,
            ],
        );
        cases.push((
            f,
            Case {
                name: "setjmp/longjmp",
                setup: "ctx.r[31] = 0x1234;".into(),
                checks: format!(
                    "check(\"longjmp value\", ctx.r[5] == 5);\n\
                     check(\"r31 restored to its setjmp-time value\", ctx.r[6] == 0);\n\
                     check(\"r1 restored\", ctx.r[1] == 0x{STACK:X});\n"
                ),
            },
        ));
    }

    // ---- rotates and shifts
    let f = p.func(
        "rotate",
        &[rlwinm(3, 4, 8, 24, 31), rlwinm(5, 4, 0, 28, 3), rlwimi(6, 7, 4, 24, 27), rldicl(8, 9, 8, 56), srawi(10, 11, 4), BLR],
    );
    cases.push((
        f,
        Case {
            name: "rotate",
            setup: "ctx.r[4] = 0x12345678; ctx.r[6] = 0xAAAAAAAA; ctx.r[7] = 0xF; ctx.r[9] = 0x1122334455667788; ctx.r[11] = 0xFFFFFFF5;".into(),
            checks: "check(\"rlwinm r3,r4,8,24,31\", ctx.r[3] == 0x12);\n\
                     check(\"rlwinm wrapped mask copies the rotated word high\", ctx.r[5] == 0x12345678_10000008);\n\
                     check(\"rlwimi\", ctx.r[6] == 0xAAAAAAFA);\n\
                     check(\"rldicl\", ctx.r[8] == 0x11);\n\
                     check(\"srawi sign-extends\", ctx.r[10] == u64::MAX);\n\
                     check(\"srawi CA\", ctx.xer.ca == 1);\n"
                .into(),
        },
    ));

    // ---- carry / overflow
    let f = p.func(
        "carry",
        &[
            xo_form(3, 4, 5, false, 10, false),   // addc r3,r4,r5
            xo_form(12, 12, 0, false, 202, false), // addze r12,r12
            xo_form(9, 10, 11, false, 8, false),  // subfc r9,r10,r11
            xo_form(6, 7, 8, false, 138, false),  // adde r6,r7,r8
            xo_form(14, 15, 16, false, 136, false), // subfe r14,r15,r16
            xo_form(17, 18, 19, true, 266, true), // addo. r17,r18,r19
            xo_form(20, 21, 22, true, 266, false), // addo r20,r21,r22
            BLR,
        ],
    );
    cases.push((
        f,
        Case {
            name: "carry",
            setup: "ctx.r[4] = 0xFFFFFFFF; ctx.r[5] = 1; ctx.r[12] = 10; ctx.r[10] = 3; ctx.r[11] = 5; \
                    ctx.r[7] = 1; ctx.r[8] = 2; ctx.r[15] = 1; ctx.r[16] = 10; \
                    ctx.r[18] = 0x7FFFFFFF; ctx.r[19] = 1; ctx.r[21] = 1; ctx.r[22] = 1;"
                .into(),
            checks: "check(\"addc 64-bit sum\", ctx.r[3] == 0x1_0000_0000);\n\
                     check(\"addze adds the 32-bit carry of addc\", ctx.r[12] == 11);\n\
                     check(\"subfc\", ctx.r[9] == 2);\n\
                     check(\"adde uses subfc's CA (no borrow = 1)\", ctx.r[6] == 4);\n\
                     check(\"subfe\", ctx.r[14] == 8);\n\
                     check(\"subfe CA\", ctx.xer.ca == 1);\n\
                     check(\"addo. sum\", ctx.r[17] == 0x8000_0000);\n\
                     check(\"addo. cr0 (low word signed, SO)\", ctx.cr[0].lt == 1 && ctx.cr[0].gt == 0 && ctx.cr[0].eq == 0 && ctx.cr[0].so == 1);\n\
                     check(\"addo clears OV, SO sticks\", ctx.xer.ov == 0 && ctx.xer.so == 1);\n"
                .into(),
        },
    ));

    // ---- compares, CR logic, mfcr / mtcrf
    let f = p.func(
        "cr",
        &[
            cmp(2, 0, 4, 5, false), // cmpw cr2,r4,r5
            cmp(3, 0, 4, 5, true),  // cmplw cr3
            cmp(4, 1, 6, 7, false), // cmpd cr4,r6,r7
            cmp(5, 0, 6, 7, false), // cmpw cr5,r6,r7
            cmplwi(6, 7, 1),
            crop(257, 0, 8, 13), // crand 0,8,13
            crop(33, 1, 8, 13),  // crnor 1,8,13
            crop(289, 2, 8, 9),  // creqv 2,8,9
            crop(193, 3, 8, 9),  // crxor 3,8,9
            mfcr(3),
            mtcrf(0x81, 8),
            mfcr(9),
            BLR,
        ],
    );
    cases.push((
        f,
        Case {
            name: "cr",
            setup: "ctx.r[4] = u64::MAX; ctx.r[5] = 1; ctx.r[6] = 0x1_0000_0000; ctx.r[7] = 1; ctx.r[8] = 0x5000_0003;".into(),
            checks: "check(\"cmpw -1 < 1\", ctx.cr[2].lt == 1);\n\
                     check(\"cmplw 0xFFFFFFFF > 1\", ctx.cr[3].gt == 1);\n\
                     check(\"cmpd 2^32 > 1\", ctx.cr[4].gt == 1);\n\
                     check(\"cmpw compares the low words\", ctx.cr[5].lt == 1);\n\
                     check(\"cmplwi eq\", ctx.cr[6].eq == 1);\n\
                     check(\"mfcr after CR logic\", ctx.r[3] == 0x90844820);\n\
                     check(\"mtcrf 0x81 + mfcr\", ctx.r[9] == 0x50844823);\n\
                     check(\"mtcrf fields\", ctx.cr[0].gt == 1 && ctx.cr[0].so == 1 && ctx.cr[7].eq == 1 && ctx.cr[7].so == 1 && ctx.cr[2].lt == 1);\n"
                .into(),
        },
    ));

    // ---- float conversions and rounding
    let f = p.func(
        "fpu",
        &[
            fp(63, 3, 0, 1, 0, 14),   // fctiw f3,f1
            fp(63, 4, 0, 2, 0, 15),   // fctiwz f4,f2
            fp(63, 5, 0, 6, 0, 14),   // fctiw f5,f6
            fp(63, 7, 0, 8, 0, 14),   // fctiw f7,f8
            mtfsfi(7, 2),             // RN = +inf
            fp(63, 9, 0, 1, 0, 14),   // fctiw f9,f1
            mtfsfi(7, 3),             // RN = -inf
            fp(63, 10, 0, 1, 0, 14),  // fctiw f10,f1
            fp(63, 11, 0, 2, 0, 14),  // fctiw f11,f2
            mtfsfi(7, 1),             // RN = toward zero
            fp(63, 22, 0, 8, 0, 14),  // fctiw f22,f8
            mtfsfi(7, 0),
            fp(63, 12, 0, 13, 0, 12), // frsp f12,f13
            fp(59, 15, 16, 17, 0, 21), // fadds f15,f16,f17
            fp(63, 18, 19, 21, 20, 29), // fmadd f18,f19,f20,f21
            BLR,
        ],
    );
    cases.push((
        f,
        Case {
            name: "fpu",
            setup: "ctx.f[1] = 2.5; ctx.f[2] = -2.7; ctx.f[6] = 3e10; ctx.f[8] = -3.5; \
                    ctx.f[13] = 1.0 + 2f64.powi(-24) + 2f64.powi(-30); ctx.f[16] = 1.0; ctx.f[17] = 2f64.powi(-30); \
                    ctx.f[19] = 1.0 + 2f64.powi(-30); ctx.f[20] = 1.0 - 2f64.powi(-30); ctx.f[21] = -1.0;"
                .into(),
            checks: "let lo = |x: f64| x.to_bits() as u32;\n\
                     check(\"fctiw 2.5 (nearest even)\", lo(ctx.f[3]) == 2);\n\
                     check(\"fctiwz -2.7\", lo(ctx.f[4]) == (-2i32) as u32);\n\
                     check(\"fctiw saturates\", lo(ctx.f[5]) == 0x7FFF_FFFF);\n\
                     check(\"fctiw -3.5 (nearest even)\", lo(ctx.f[7]) == (-4i32) as u32);\n\
                     check(\"fctiw RN=+inf\", lo(ctx.f[9]) == 3);\n\
                     check(\"fctiw RN=-inf\", lo(ctx.f[10]) == 2 && lo(ctx.f[11]) == (-3i32) as u32);\n\
                     check(\"fctiw RN=zero\", lo(ctx.f[22]) == (-3i32) as u32);\n\
                     check(\"fpscr RN restored\", ctx.fpscr & 3 == 0);\n\
                     check(\"frsp rounds to single\", ctx.f[12] == 1.0 + 2f64.powi(-23));\n\
                     check(\"fadds rounds to single\", ctx.f[15] == 1.0);\n\
                     check(\"fmadd is fused\", ctx.f[18] == -2f64.powi(-60));\n"
                .into(),
        },
    ));

    // ---- lwarx / stwcx.
    let f = p.func(
        "atomic",
        &[
            x_form(31, 3, 0, 4, 20, false),  // lwarx r3,0,r4
            addi(3, 3, 1),
            x_form(31, 3, 0, 4, 150, true),  // stwcx. r3,0,r4
            mfcr(10),
            x_form(31, 3, 0, 4, 150, true),  // stwcx. again: no reservation
            mfcr(11),
            x_form(31, 5, 0, 4, 20, false),  // lwarx r5,0,r4
            li(6, 42),
            stw(6, 4, 0),                    // the word changes under the reservation
            addi(5, 5, 1),
            x_form(31, 5, 0, 4, 150, true),  // stwcx. r5,0,r4: fails
            mfcr(12),
            BLR,
        ],
    );
    cases.push((
        f,
        Case {
            name: "atomic",
            setup: format!("w32(0x{D:X}, 5); ctx.r[4] = 0x{D:X};"),
            checks: format!(
                "check(\"lwarx value\", ctx.r[3] == 6);\n\
                 check(\"stwcx. succeeds\", ctx.r[10] >> 28 == 2);\n\
                 check(\"stwcx. without reservation fails\", ctx.r[11] >> 28 == 0);\n\
                 check(\"stwcx. after a store fails\", ctx.r[12] >> 28 == 0);\n\
                 check(\"memory\", r32(0x{D:X}) == 42);\n"
            ),
        },
    ));

    // ---- vector permutes and splats (through memory, so the lane convention is internal)
    let a: Vec<u8> = (0..16).collect();
    let b: Vec<u8> = (16..32).collect();
    let c: Vec<u8> = vec![0x1F, 0x00, 0x11, 0x05, 0x10, 0x0F, 0x03, 0x1A, 0x08, 0x09, 0x0A, 0x0B, 0x14, 0x15, 0x16, 0x17];
    let f = p.func(
        "vperm",
        &[
            lvx(1, 0, 4),
            lvx(2, 4, 5),
            lvx(3, 4, 6),
            va_form(4, 1, 2, 3, 43), // vperm v4,v1,v2,v3
            stvx(4, 4, 8),
            va_form(5, 1, 2, 4, 44), // vsldoi v5,v1,v2,4
            stvx(5, 4, 9),
            vx(6, 1, 1, 652), // vspltw v6,v1,1
            stvx(6, 4, 10),
            vx(7, 3, 1, 588), // vsplth v7,v1,3
            stvx(7, 4, 11),
            vx(8, 13, 1, 524), // vspltb v8,v1,13
            stvx(8, 4, 12),
            vx(9, 0x1E, 0, 908), // vspltisw v9,-2
            stvx(9, 4, 13),
            vpermwi128(10, 1, 0x9C),
            stvx(10, 4, 14),
            vx(11, 2, 2, 1156), // vor v11,v2,v2
            vrlimi128(11, 1, 0b0101, 1),
            stvx(11, 4, 15),
            vx(12, 1, 2, 140), // vmrghw v12,v1,v2
            stvx(12, 4, 16),
            lvsl(13, 0, 21),
            stvx(13, 4, 17),
            lvlx(14, 0, 22),
            stvx(14, 4, 18),
            lvrx(15, 0, 23),
            stvx(15, 4, 19),
            BLR,
        ],
    );
    let cat = |x: &[u8], y: &[u8]| -> Vec<u8> { x.iter().chain(y).copied().collect() };
    let ab = cat(&a, &b);
    let perm: Vec<u8> = c.iter().map(|&i| ab[i as usize]).collect();
    let sld: Vec<u8> = ab[4..20].to_vec();
    let w = |i: usize| a[4 * i..4 * i + 4].to_vec();
    let wb = |i: usize| b[4 * i..4 * i + 4].to_vec();
    let spltw: Vec<u8> = w(1).repeat(4);
    let splth: Vec<u8> = a[6..8].repeat(8);
    let spltb: Vec<u8> = vec![13; 16];
    let spltisw: Vec<u8> = be_words(&[0xFFFF_FFFE; 4]);
    // vpermwi128 imm 0x9C = 10 01 11 00: word i = b[(imm >> (6 - 2i)) & 3].
    let permwi: Vec<u8> = [w(2), w(1), w(3), w(0)].concat();
    // vrlimi128 mask 0101 rot 1: words 1 and 3 from b rotated left by 1 word ([a1 a2 a3 a0]).
    let rlimi: Vec<u8> = [wb(0), w(2), wb(2), w(0)].concat();
    let mrghw: Vec<u8> = [w(0), wb(0), w(1), wb(1)].concat();
    let lvsl_r: Vec<u8> = (3..19).collect();
    let mut lvlx_r = a[5..16].to_vec();
    lvlx_r.resize(16, 0);
    let mut lvrx_r = vec![0u8; 11];
    lvrx_r.extend_from_slice(&b[0..5]);
    let outs: Vec<(&str, Vec<u8>)> = vec![
        ("vperm", perm),
        ("vsldoi", sld),
        ("vspltw", spltw),
        ("vsplth", splth),
        ("vspltb", spltb),
        ("vspltisw", spltisw),
        ("vpermwi128", permwi),
        ("vrlimi128", rlimi),
        ("vmrghw", mrghw),
        ("lvsl", lvsl_r),
        ("lvlx", lvlx_r),
        ("lvrx", lvrx_r),
    ];
    let mut setup = format!(
        "wr(0x{D:X}, {}); wr(0x{:X}, {}); wr(0x{:X}, {}); ctx.r[4] = 0x{D:X}; ctx.r[5] = 0x10; ctx.r[6] = 0x20;\n",
        hex_bytes(&a),
        D + 0x10,
        hex_bytes(&b),
        D + 0x20,
        hex_bytes(&c)
    );
    let mut checks = String::new();
    for (k, (name, want)) in outs.iter().enumerate() {
        let off = 0x40 + 0x10 * k as u32;
        writeln!(setup, "ctx.r[{}] = 0x{off:X};", 8 + k).unwrap();
        writeln!(checks, "check(\"{name}\", rd(0x{:X}, 16) == {});", D + off, hex_bytes(want)).unwrap();
    }
    writeln!(setup, "ctx.r[21] = 0x{:X}; ctx.r[22] = 0x{:X}; ctx.r[23] = 0x{:X};", D + 3, D + 5, D + 0x15).unwrap();
    cases.push((f, Case { name: "vperm", setup, checks }));

    // ---- D3D pack / unpack
    let f = p.func(
        "d3d",
        &[
            lvx(1, 4, 5),
            vupkd3d128(2, 1, 0), // D3DCOLOR
            stvx(2, 4, 6),
            lvx(3, 4, 7),
            lvx(4, 4, 8),
            vpkd3d128(4, 3, 0, 1, 0),
            stvx(4, 4, 9),
            lvx(5, 4, 10),
            vupkd3d128(6, 5, 20), // FLOAT16_4 (type 5)
            stvx(6, 4, 11),
            lvx(7, 4, 8),
            vpkd3d128(7, 6, 5, 2, 0),
            stvx(7, 4, 12),
            BLR,
        ],
    );
    let old = [0x1111_1111, 0x2222_2222, 0x3333_3333, 0x4444_4444];
    let base = D + 0x100;
    let setup = format!(
        "ctx.r[4] = 0x{base:X}; ctx.r[5] = 0; ctx.r[6] = 0x10; ctx.r[7] = 0x20; ctx.r[8] = 0x30; ctx.r[9] = 0x40; ctx.r[10] = 0x50; ctx.r[11] = 0x60; ctx.r[12] = 0x70;\n\
         wr(0x{:X}, {});\nwr(0x{:X}, {});\nwr(0x{:X}, {});\nwr(0x{:X}, {});\n",
        base,
        hex_bytes(&be_words(&[0, 0, 0, 0x80FF_4020])),
        base + 0x20,
        hex_bytes(&be_words(&[0x4040_00FF, 0x4040_0040, 0x4040_0020, 0x4040_0080])),
        base + 0x30,
        hex_bytes(&be_words(&old)),
        base + 0x50,
        hex_bytes(&be_words(&[0, 0, 0x3C00_C000, 0x3800_7C00])),
    );
    let checks = format!(
        "check(\"vupkd3d128 D3DCOLOR\", rd(0x{:X}, 16) == {});\n\
         check(\"vpkd3d128 D3DCOLOR pack 1\", rd(0x{:X}, 16) == {});\n\
         check(\"vupkd3d128 FLOAT16_4\", rd(0x{:X}, 16) == {});\n\
         check(\"vpkd3d128 FLOAT16_4 pack 2\", rd(0x{:X}, 16) == {});\n",
        base + 0x10,
        hex_bytes(&be_words(&[0x3F80_00FF, 0x3F80_0040, 0x3F80_0020, 0x3F80_0080])),
        base + 0x40,
        hex_bytes(&be_words(&[old[0], old[1], old[2], 0x80FF_4020])),
        base + 0x60,
        hex_bytes(&be_words(&[0x3F80_0000, 0xC000_0000, 0x3F00_0000, 0x7F80_0000])),
        base + 0x70,
        hex_bytes(&be_words(&[old[0], old[1], 0x3C00_C000, 0x3800_7C00])),
    );
    cases.push((f, Case { name: "d3d", setup, checks }));

    (p, cases)
}

const MAIN: &str = r#"
// ---- test driver
const GUEST_MEM: u32 = 0x4000_0000;
const GUEST_MEM_SIZE: usize = 0x10_0000;

#[cfg(windows)]
fn map_guest_memory() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn VirtualAlloc(at: usize, size: usize, kind: u32, protect: u32) -> usize;
    }
    // MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE
    let addr = abi::GUEST_BASE + GUEST_MEM as usize;
    let ret = unsafe { VirtualAlloc(addr, GUEST_MEM_SIZE, 0x3000, 4) };
    assert_eq!(ret, addr, "VirtualAlloc of guest memory failed");
}
#[cfg(not(windows))]
fn map_guest_memory() {
    // mmap(GUEST_BASE + GUEST_MEM, size, RW, PRIVATE | ANONYMOUS | FIXED_NOREPLACE)
    let addr = abi::GUEST_BASE + GUEST_MEM as usize;
    let ret: isize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") 9isize => ret,
            in("rdi") addr,
            in("rsi") GUEST_MEM_SIZE,
            in("rdx") 3usize,
            in("r10") 0x22usize | 0x10_0000,
            in("r8") -1isize,
            in("r9") 0usize,
            lateout("rcx") _,
            lateout("r11") _,
        );
    }
    assert_eq!(ret as usize, addr, "mmap of guest memory failed: {ret}");
}
fn wr(ea: u32, b: &[u8]) {
    for (i, &x) in b.iter().enumerate() {
        unsafe { abi::mem::st8(ea + i as u32, x) }
    }
}
fn rd(ea: u32, n: u32) -> Vec<u8> {
    (0..n).map(|i| unsafe { abi::mem::ld8(ea + i) }).collect()
}
fn w32(ea: u32, v: u32) {
    unsafe { abi::mem::st32(ea, v) }
}
fn r32(ea: u32) -> u32 {
    unsafe { abi::mem::ld32(ea) }
}
static mut FAILED: u32 = 0;
fn check(name: &str, ok: bool) {
    if ok {
        println!("ok   {name}");
    } else {
        println!("FAIL {name}");
        unsafe { FAILED += 1 };
    }
}
"#;

#[test]
fn semantics() {
    let (prog, cases) = build();
    let bytes: Vec<u8> = prog.words.iter().flat_map(|w| w.to_be_bytes()).collect();
    let end = prog.next();
    let raw = RawImage {
        base: BASE,
        bytes,
        code: vec![(BASE, end)],
        entry: BASE,
        pdata: prog.funcs.iter().map(|&(_, a, n)| (a, n)).collect(),
        thunks: BTreeMap::new(),
    };
    let an = Analysis::run_raw(raw, &Config::default()).expect("analysis");
    assert!(an.setjmp.is_some() && an.longjmp.is_some(), "setjmp/longjmp not detected");
    assert_eq!(an.setjmp_sites.len(), 1);
    assert!(an.label_failures.is_empty(), "{:?}", an.label_failures);
    let hooks = BTreeSet::new();
    let mut e = Emitter::new(&an, &hooks);
    // Registers in locals in every function the pass handles (the game's
    // default, `leaf`, is a subset; `off` is the emitter output unchanged).
    e.register_locals = analyse::config::RegisterLocals::All;
    let mut src = String::from(itc_recomp::PRELUDE);
    for f in &an.functions {
        src.push_str(&e.function(f).code);
    }
    assert!(e.untranslated.is_empty(), "untranslated: {:?}", e.untranslated);
    assert!(e.unresolved.is_empty(), "unresolved: {:?}", e.unresolved);
    src.push_str(MAIN);
    src.push_str("\nfn main() {\nmap_guest_memory();\n");
    for (f, c) in &cases {
        writeln!(
            src,
            "{{\nprintln!(\"-- {}\");\nlet mut ctx = PpcContext::default();\nctx.r[1] = 0x{STACK:X};\n{}\nunsafe {{ {}(&mut ctx) }};\n{}\n}}",
            c.name,
            c.setup,
            sym(*f),
            c.checks
        )
        .unwrap();
    }
    src.push_str("let n = unsafe { FAILED };\nif n != 0 { eprintln!(\"{n} checks failed\"); std::process::exit(1); }\n}\n");

    // A standalone package next to the target dir; its own target dir.
    let tmp = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("semtest");
    std::fs::create_dir_all(tmp.join("src")).unwrap();
    let abi = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../abi").canonicalize().unwrap();
    let manifest = format!(
        "[package]\nname = \"semtest\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\nabi = {{ path = {:?} }}\n\n[profile.dev]\nopt-level = 1\ndebug = false\npanic = \"unwind\"\n\n[workspace]\n",
        abi.display().to_string() // quoted: a Windows path has backslashes
    );
    itc_recomp::write_if_changed(&tmp.join("Cargo.toml"), manifest.as_bytes()).unwrap();
    itc_recomp::write_if_changed(&tmp.join("src/main.rs"), src.as_bytes()).unwrap();
    let cargo = std::env::var("CARGO").unwrap_or("cargo".into());
    let out = Command::new(cargo)
        .args(["run", "--quiet", "--manifest-path"])
        .arg(tmp.join("Cargo.toml"))
        .env("CARGO_TARGET_DIR", tmp.join("target"))
        .output()
        .expect("running cargo");
    let stdout = String::from_utf8_lossy(&out.stdout);
    print!("{stdout}");
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "semantic checks failed (program in {})", tmp.display());
    assert!(!stdout.contains("FAIL"));
}
