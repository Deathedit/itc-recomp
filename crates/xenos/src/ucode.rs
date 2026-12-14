//! Xenos shader microcode decoding: control flow, fetch and ALU
//! instructions. Bit layouts follow XenosRecomp's `shader_code.h` (itself
//! from Xenia's `ucode.h`).
//!
//! The microcode is a sequence of host-order dwords. It starts with the
//! control flow program: pairs of 48-bit CF instructions packed in three
//! dwords. Exec instructions name a clause of `count` fetch/ALU
//! instructions (three dwords each) at `address` (in three-dword units from
//! the start of the microcode); the exec's `sequence` bits say, two per
//! instruction, whether it is a fetch (bit 0) and whether it serialises
//! (bit 1).

use std::fmt::Write as _;

#[inline]
fn bits32(v: u32, lo: u32, n: u32) -> u32 {
    (v >> lo) & ((1u32 << n) - 1)
}

#[inline]
fn sbits32(v: u32, lo: u32, n: u32) -> i32 {
    ((v << (32 - lo - n)) as i32) >> (32 - n)
}

// ---------------------------------------------------------------- control flow

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CfOp {
    Nop,
    Exec,
    ExecEnd,
    CondExec,
    CondExecEnd,
    CondExecPred,
    CondExecPredEnd,
    LoopStart,
    LoopEnd,
    CondCall,
    Return,
    CondJmp,
    Alloc,
    CondExecPredClean,
    CondExecPredCleanEnd,
    MarkVsFetchDone,
}

impl CfOp {
    pub fn from_bits(v: u32) -> CfOp {
        use CfOp::*;
        [
            Nop,
            Exec,
            ExecEnd,
            CondExec,
            CondExecEnd,
            CondExecPred,
            CondExecPredEnd,
            LoopStart,
            LoopEnd,
            CondCall,
            Return,
            CondJmp,
            Alloc,
            CondExecPredClean,
            CondExecPredCleanEnd,
            MarkVsFetchDone,
        ][(v & 15) as usize]
    }

    /// Exec-type: runs a clause.
    pub fn is_exec(self) -> bool {
        use CfOp::*;
        matches!(
            self,
            Exec | ExecEnd
                | CondExec
                | CondExecEnd
                | CondExecPred
                | CondExecPredEnd
                | CondExecPredClean
                | CondExecPredCleanEnd
        )
    }

    /// Ends the program after its clause (whether or not the condition held).
    pub fn is_end(self) -> bool {
        use CfOp::*;
        matches!(
            self,
            ExecEnd | CondExecEnd | CondExecPredEnd | CondExecPredCleanEnd
        )
    }

    pub fn name(self) -> &'static str {
        use CfOp::*;
        match self {
            Nop => "nop",
            Exec => "exec",
            ExecEnd => "exece",
            CondExec => "cexec",
            CondExecEnd => "cexece",
            CondExecPred => "cexec_p",
            CondExecPredEnd => "cexece_p",
            LoopStart => "loop",
            LoopEnd => "endloop",
            CondCall => "ccall",
            Return => "ret",
            CondJmp => "cjmp",
            Alloc => "alloc",
            CondExecPredClean => "cexec_pc",
            CondExecPredCleanEnd => "cexece_pc",
            MarkVsFetchDone => "vsfetchdone",
        }
    }
}

/// How an exec's clause is conditioned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecCond {
    Always,
    /// Bool constant `index` == `value`.
    Bool {
        index: u32,
        value: bool,
    },
    /// Predicate p0 == `value`.
    Pred {
        value: bool,
    },
}

/// One 48-bit control flow instruction (bits 0..31 in the low dword).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cf(pub u64);

impl Cf {
    #[inline]
    fn b(&self, lo: u32, n: u32) -> u32 {
        ((self.0 >> lo) & ((1u64 << n) - 1)) as u32
    }
    pub fn op(&self) -> CfOp {
        CfOp::from_bits(self.b(44, 4))
    }
    // exec family
    pub fn exec_address(&self) -> u32 {
        self.b(0, 12)
    }
    pub fn exec_count(&self) -> u32 {
        self.b(12, 3)
    }
    pub fn exec_yield(&self) -> bool {
        self.b(15, 1) != 0
    }
    pub fn exec_sequence(&self) -> u32 {
        self.b(16, 12)
    }
    pub fn exec_predicate_clean(&self) -> bool {
        self.b(41, 1) != 0
    }
    pub fn bool_address(&self) -> u32 {
        self.b(34, 8)
    }
    pub fn condition(&self) -> bool {
        self.b(42, 1) != 0
    }
    pub fn exec_cond(&self) -> ExecCond {
        use CfOp::*;
        match self.op() {
            CondExec | CondExecEnd | CondExecPredClean | CondExecPredCleanEnd => ExecCond::Bool {
                index: self.bool_address(),
                value: self.condition(),
            },
            CondExecPred | CondExecPredEnd => ExecCond::Pred {
                value: self.condition(),
            },
            _ => ExecCond::Always,
        }
    }
    // loops, jumps, calls
    pub fn address13(&self) -> u32 {
        self.b(0, 13)
    }
    pub fn loop_repeat(&self) -> bool {
        self.b(13, 1) != 0
    }
    pub fn loop_id(&self) -> u32 {
        self.b(16, 5)
    }
    pub fn loop_predicated_break(&self) -> bool {
        self.b(21, 1) != 0
    }
    pub fn jmp_unconditional(&self) -> bool {
        self.b(13, 1) != 0
    }
    pub fn jmp_predicated(&self) -> bool {
        self.b(14, 1) != 0
    }
    pub fn jmp_direction(&self) -> bool {
        self.b(33, 1) != 0
    }
    pub fn alloc_size(&self) -> u32 {
        self.b(0, 3)
    }
    pub fn alloc_type(&self) -> u32 {
        self.b(41, 2)
    }
}

/// Split the CF program at the start of `ucode`. It ends where the first
/// clause starts (or at the end of the microcode).
pub fn decode_cf(ucode: &[u32]) -> Vec<Cf> {
    let mut out = Vec::new();
    let mut limit = ucode.len() / 3; // in pairs
    let mut pair = 0usize;
    while pair < limit && pair * 3 + 2 < ucode.len() {
        let w0 = ucode[pair * 3] as u64;
        let w1 = ucode[pair * 3 + 1] as u64;
        let w2 = ucode[pair * 3 + 2] as u64;
        let a = Cf(w0 | ((w1 & 0xFFFF) << 32));
        let b = Cf((w1 >> 16) | (w2 << 16));
        for cf in [a, b] {
            if cf.op().is_exec() && cf.exec_address() != 0 {
                // An instruction slot is 3 dwords, a CF pair is 3 dwords.
                limit = limit.min(cf.exec_address() as usize);
            }
            out.push(cf);
        }
        pair += 1;
    }
    out
}

// ---------------------------------------------------------------- fetch

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchOp {
    VertexFetch,
    TextureFetch,
    GetBorderColorFrac,
    GetComputedLod,
    GetGradients,
    GetWeights,
    SetLod,
    SetGradientsHorz,
    SetGradientsVert,
    Unknown(u32),
}

impl FetchOp {
    pub fn from_bits(v: u32) -> FetchOp {
        use FetchOp::*;
        match v {
            0 => VertexFetch,
            1 => TextureFetch,
            16 => GetBorderColorFrac,
            17 => GetComputedLod,
            18 => GetGradients,
            19 => GetWeights,
            24 => SetLod,
            25 => SetGradientsHorz,
            26 => SetGradientsVert,
            x => Unknown(x),
        }
    }
    pub fn name(self) -> String {
        use FetchOp::*;
        match self {
            VertexFetch => "vfetch".into(),
            TextureFetch => "tfetch".into(),
            GetBorderColorFrac => "getBCF".into(),
            GetComputedLod => "getCompTexLOD".into(),
            GetGradients => "getGradients".into(),
            GetWeights => "getWeights".into(),
            SetLod => "setTexLOD".into(),
            SetGradientsHorz => "setGradientH".into(),
            SetGradientsVert => "setGradientV".into(),
            Unknown(x) => format!("fetch_op{x}"),
        }
    }
}

/// A fetch instruction (vertex or texture: the same three dwords read
/// through either set of accessors).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fetch(pub [u32; 3]);

impl Fetch {
    pub fn op(&self) -> FetchOp {
        FetchOp::from_bits(bits32(self.0[0], 0, 5))
    }
    pub fn src_reg(&self) -> u32 {
        bits32(self.0[0], 5, 6)
    }
    pub fn src_relative(&self) -> bool {
        bits32(self.0[0], 11, 1) != 0
    }
    pub fn dst_reg(&self) -> u32 {
        bits32(self.0[0], 12, 6)
    }
    pub fn dst_relative(&self) -> bool {
        bits32(self.0[0], 18, 1) != 0
    }
    /// 3 bits per component: 0-3 xyzw, 4 zero, 5 one, 7 keep.
    pub fn dst_swizzle(&self) -> u32 {
        bits32(self.0[1], 0, 12)
    }
    pub fn is_predicated(&self) -> bool {
        bits32(self.0[1], 31, 1) != 0
    }
    pub fn pred_condition(&self) -> bool {
        bits32(self.0[2], 31, 1) != 0
    }

    // vertex fetch
    pub fn vf_const_index(&self) -> u32 {
        bits32(self.0[0], 20, 5)
    }
    pub fn vf_const_select(&self) -> u32 {
        bits32(self.0[0], 25, 2)
    }
    /// Vertex fetch constant number 0..95 (select 3 isn't valid; index 31
    /// with it is clamped to 95).
    pub fn vf_constant(&self) -> u32 {
        (self.vf_const_index() * 3 + self.vf_const_select()).min(95)
    }
    pub fn vf_src_swizzle(&self) -> u32 {
        bits32(self.0[0], 30, 2)
    }
    pub fn vf_signed(&self) -> bool {
        bits32(self.0[1], 12, 1) != 0
    }
    /// Integer (not normalised).
    pub fn vf_integer(&self) -> bool {
        bits32(self.0[1], 13, 1) != 0
    }
    /// Signed repeating fraction mode: false = -1 clamped (D3D), true = no zero.
    pub fn vf_signed_rf_no_zero(&self) -> bool {
        bits32(self.0[1], 14, 1) != 0
    }
    pub fn vf_index_rounded(&self) -> bool {
        bits32(self.0[1], 15, 1) != 0
    }
    pub fn vf_format(&self) -> u32 {
        bits32(self.0[1], 16, 6)
    }
    pub fn vf_exp_adjust(&self) -> i32 {
        sbits32(self.0[1], 24, 6)
    }
    pub fn vf_mini(&self) -> bool {
        bits32(self.0[1], 30, 1) != 0
    }
    /// In dwords.
    pub fn vf_stride(&self) -> u32 {
        bits32(self.0[2], 0, 8)
    }
    /// In dwords.
    pub fn vf_offset(&self) -> i32 {
        sbits32(self.0[2], 8, 23)
    }

    // texture fetch
    pub fn tf_slot(&self) -> u32 {
        bits32(self.0[0], 20, 5)
    }
    pub fn tf_fetch_valid_only(&self) -> bool {
        bits32(self.0[0], 19, 1) != 0
    }
    pub fn tf_denorm(&self) -> bool {
        bits32(self.0[0], 25, 1) != 0
    }
    /// 2 bits per component, absolute (x, y, z).
    pub fn tf_src_swizzle(&self) -> u32 {
        bits32(self.0[0], 26, 6)
    }
    /// 0 point, 1 linear, 2 basemap, 3 use the fetch constant's.
    pub fn tf_mag_filter(&self) -> u32 {
        bits32(self.0[1], 12, 2)
    }
    pub fn tf_min_filter(&self) -> u32 {
        bits32(self.0[1], 14, 2)
    }
    pub fn tf_mip_filter(&self) -> u32 {
        bits32(self.0[1], 16, 2)
    }
    pub fn tf_aniso_filter(&self) -> u32 {
        bits32(self.0[1], 18, 3)
    }
    pub fn tf_use_computed_lod(&self) -> bool {
        bits32(self.0[1], 28, 1) != 0
    }
    pub fn tf_use_register_lod(&self) -> bool {
        bits32(self.0[1], 29, 1) != 0
    }
    pub fn tf_use_register_gradients(&self) -> bool {
        bits32(self.0[2], 0, 1) != 0
    }
    /// In 1/16ths... of a mip level (signed 7 bits).
    pub fn tf_lod_bias(&self) -> i32 {
        sbits32(self.0[2], 2, 7)
    }
    /// 0 1D, 1 2D, 2 3D, 3 cube.
    pub fn tf_dimension(&self) -> u32 {
        bits32(self.0[2], 14, 2)
    }
    /// In half texels.
    pub fn tf_offset(&self) -> [i32; 3] {
        [
            sbits32(self.0[2], 16, 5),
            sbits32(self.0[2], 21, 5),
            sbits32(self.0[2], 26, 5),
        ]
    }
}

// ---------------------------------------------------------------- ALU

pub const SCALAR_NAMES: [&str; 51] = [
    "adds",
    "adds_prev",
    "muls",
    "muls_prev",
    "muls_prev2",
    "maxs",
    "mins",
    "seqs",
    "sgts",
    "sges",
    "snes",
    "frcs",
    "truncs",
    "floors",
    "exp",
    "logc",
    "log",
    "rcpc",
    "rcpf",
    "rcp",
    "rsqc",
    "rsqf",
    "rsq",
    "maxas",
    "maxasf",
    "subs",
    "subs_prev",
    "setp_eq",
    "setp_ne",
    "setp_gt",
    "setp_ge",
    "setp_inv",
    "setp_pop",
    "setp_clr",
    "setp_rstr",
    "kills_eq",
    "kills_gt",
    "kills_ge",
    "kills_ne",
    "kills_one",
    "sqrt",
    "op41",
    "mulsc0",
    "mulsc1",
    "addsc0",
    "addsc1",
    "subsc0",
    "subsc1",
    "sin",
    "cos",
    "retain_prev",
];

pub const VECTOR_NAMES: [&str; 30] = [
    "add",
    "mul",
    "max",
    "min",
    "seq",
    "sgt",
    "sge",
    "sne",
    "frc",
    "trunc",
    "floor",
    "mad",
    "cndeq",
    "cndge",
    "cndgt",
    "dp4",
    "dp3",
    "dp2add",
    "cube",
    "max4",
    "setp_eq_push",
    "setp_ne_push",
    "setp_gt_push",
    "setp_ge_push",
    "kill_eq",
    "kill_gt",
    "kill_ge",
    "kill_ne",
    "dst",
    "maxa",
];

pub mod sop {
    pub const ADDS: u32 = 0;
    pub const ADDS_PREV: u32 = 1;
    pub const MULS: u32 = 2;
    pub const MULS_PREV: u32 = 3;
    pub const MULS_PREV2: u32 = 4;
    pub const MAXS: u32 = 5;
    pub const MINS: u32 = 6;
    pub const SEQS: u32 = 7;
    pub const SGTS: u32 = 8;
    pub const SGES: u32 = 9;
    pub const SNES: u32 = 10;
    pub const FRCS: u32 = 11;
    pub const TRUNCS: u32 = 12;
    pub const FLOORS: u32 = 13;
    pub const EXP: u32 = 14;
    pub const LOGC: u32 = 15;
    pub const LOG: u32 = 16;
    pub const RCPC: u32 = 17;
    pub const RCPF: u32 = 18;
    pub const RCP: u32 = 19;
    pub const RSQC: u32 = 20;
    pub const RSQF: u32 = 21;
    pub const RSQ: u32 = 22;
    pub const MAXAS: u32 = 23;
    pub const MAXASF: u32 = 24;
    pub const SUBS: u32 = 25;
    pub const SUBS_PREV: u32 = 26;
    pub const SETP_EQ: u32 = 27;
    pub const SETP_NE: u32 = 28;
    pub const SETP_GT: u32 = 29;
    pub const SETP_GE: u32 = 30;
    pub const SETP_INV: u32 = 31;
    pub const SETP_POP: u32 = 32;
    pub const SETP_CLR: u32 = 33;
    pub const SETP_RSTR: u32 = 34;
    pub const KILLS_EQ: u32 = 35;
    pub const KILLS_GT: u32 = 36;
    pub const KILLS_GE: u32 = 37;
    pub const KILLS_NE: u32 = 38;
    pub const KILLS_ONE: u32 = 39;
    pub const SQRT: u32 = 40;
    pub const MULSC0: u32 = 42;
    pub const MULSC1: u32 = 43;
    pub const ADDSC0: u32 = 44;
    pub const ADDSC1: u32 = 45;
    pub const SUBSC0: u32 = 46;
    pub const SUBSC1: u32 = 47;
    pub const SIN: u32 = 48;
    pub const COS: u32 = 49;
    pub const RETAIN_PREV: u32 = 50;
}

pub mod vop {
    pub const ADD: u32 = 0;
    pub const MUL: u32 = 1;
    pub const MAX: u32 = 2;
    pub const MIN: u32 = 3;
    pub const SEQ: u32 = 4;
    pub const SGT: u32 = 5;
    pub const SGE: u32 = 6;
    pub const SNE: u32 = 7;
    pub const FRC: u32 = 8;
    pub const TRUNC: u32 = 9;
    pub const FLOOR: u32 = 10;
    pub const MAD: u32 = 11;
    pub const CNDEQ: u32 = 12;
    pub const CNDGE: u32 = 13;
    pub const CNDGT: u32 = 14;
    pub const DP4: u32 = 15;
    pub const DP3: u32 = 16;
    pub const DP2ADD: u32 = 17;
    pub const CUBE: u32 = 18;
    pub const MAX4: u32 = 19;
    pub const SETP_EQ_PUSH: u32 = 20;
    pub const SETP_NE_PUSH: u32 = 21;
    pub const SETP_GT_PUSH: u32 = 22;
    pub const SETP_GE_PUSH: u32 = 23;
    pub const KILL_EQ: u32 = 24;
    pub const KILL_GT: u32 = 25;
    pub const KILL_GE: u32 = 26;
    pub const KILL_NE: u32 = 27;
    pub const DST: u32 = 28;
    pub const MAXA: u32 = 29;
}

/// Number of vector source operands an opcode reads.
pub fn vector_operand_count(op: u32) -> usize {
    use vop::*;
    match op {
        FRC | TRUNC | FLOOR | MAX4 => 1,
        MAD | CNDEQ | CNDGE | CNDGT | DP2ADD => 3,
        _ => 2,
    }
}

/// Scalar operand shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalarForm {
    None,
    /// src3.a
    A,
    /// src3.a, src3.b
    AB,
    /// constant src3.a and temporary .b (mulsc/addsc/subsc)
    ConstTemp,
}

pub fn scalar_form(op: u32) -> ScalarForm {
    use sop::*;
    match op {
        ADDS | MULS | MAXS | MINS | SUBS | MAXAS | MAXASF => ScalarForm::AB,
        MULS_PREV2 => ScalarForm::AB,
        SETP_CLR | RETAIN_PREV => ScalarForm::None,
        MULSC0 | MULSC1 | ADDSC0 | ADDSC1 | SUBSC0 | SUBSC1 => ScalarForm::ConstTemp,
        _ => ScalarForm::A,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alu(pub [u32; 3]);

impl Alu {
    pub fn vector_dest(&self) -> u32 {
        bits32(self.0[0], 0, 6)
    }
    pub fn vector_dest_relative(&self) -> bool {
        bits32(self.0[0], 6, 1) != 0
    }
    pub fn abs_constants(&self) -> bool {
        bits32(self.0[0], 7, 1) != 0
    }
    pub fn scalar_dest(&self) -> u32 {
        bits32(self.0[0], 8, 6)
    }
    pub fn scalar_dest_relative(&self) -> bool {
        bits32(self.0[0], 14, 1) != 0
    }
    pub fn export_data(&self) -> bool {
        bits32(self.0[0], 15, 1) != 0
    }
    pub fn vector_write_mask(&self) -> u32 {
        bits32(self.0[0], 16, 4)
    }
    pub fn scalar_write_mask(&self) -> u32 {
        bits32(self.0[0], 20, 4)
    }
    pub fn vector_saturate(&self) -> bool {
        bits32(self.0[0], 24, 1) != 0
    }
    pub fn scalar_saturate(&self) -> bool {
        bits32(self.0[0], 25, 1) != 0
    }
    pub fn scalar_op(&self) -> u32 {
        bits32(self.0[0], 26, 6)
    }
    /// Operand i in 1..=3.
    pub fn src_swizzle(&self, i: u32) -> u32 {
        bits32(self.0[1], 8 * (3 - i), 8)
    }
    pub fn src_negate(&self, i: u32) -> bool {
        bits32(self.0[1], 24 + (3 - i), 1) != 0
    }
    pub fn pred_condition(&self) -> bool {
        bits32(self.0[1], 27, 1) != 0
    }
    pub fn is_predicated(&self) -> bool {
        bits32(self.0[1], 28, 1) != 0
    }
    /// Relative constants use a0 (else aL).
    pub fn const_address_register_relative(&self) -> bool {
        bits32(self.0[1], 29, 1) != 0
    }
    pub fn const1_relative(&self) -> bool {
        bits32(self.0[1], 30, 1) != 0
    }
    pub fn const0_relative(&self) -> bool {
        bits32(self.0[1], 31, 1) != 0
    }
    pub fn src_reg(&self, i: u32) -> u32 {
        bits32(self.0[2], 8 * (3 - i), 8)
    }
    pub fn vector_op(&self) -> u32 {
        bits32(self.0[2], 24, 5)
    }
    /// Operand i is a temporary register (else a float constant).
    pub fn src_is_temp(&self, i: u32) -> bool {
        bits32(self.0[2], 29 + (3 - i), 1) != 0
    }
    /// Constant slot (0 or 1) of constant operand i: the second constant
    /// operand of an instruction uses the `const1_relative` flag.
    pub fn const_slot(&self, i: u32) -> u32 {
        match i {
            1 => 0,
            2 => u32::from(!self.src_is_temp(1)),
            _ => u32::from(!(self.src_is_temp(1) && self.src_is_temp(2))),
        }
    }
    pub fn const_relative(&self, slot: u32) -> bool {
        if slot == 0 {
            self.const0_relative()
        } else {
            self.const1_relative()
        }
    }
    /// Is the vector op a no-op except for its side effects?
    pub fn vector_has_side_effects(&self) -> bool {
        let v = self.vector_op();
        (vop::SETP_EQ_PUSH..=vop::KILL_NE).contains(&v) || v == vop::MAXA
    }
}

/// Export register numbers.
pub mod export {
    pub const VS_POSITION: u32 = 62;
    pub const VS_POINT_SIZE: u32 = 63;
    pub const PS_DEPTH: u32 = 61;
    pub const ADDRESS: u32 = 32;
    pub const DATA_FIRST: u32 = 33;
    pub const DATA_LAST: u32 = 37;
}

// ---------------------------------------------------------------- program

/// A decoded instruction of a clause.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Instr {
    Fetch(Fetch),
    Alu(Alu),
}

/// Instruction slot `address` of the microcode (None past its end).
pub fn instr_words(ucode: &[u32], address: u32) -> Option<[u32; 3]> {
    let i = address as usize * 3;
    if i + 3 <= ucode.len() {
        Some([ucode[i], ucode[i + 1], ucode[i + 2]])
    } else {
        None
    }
}

/// The clause of exec instruction `cf`: (address, instruction, serialize).
pub fn clause(ucode: &[u32], cf: &Cf) -> Vec<(u32, Instr, bool)> {
    let mut out = Vec::new();
    let mut seq = cf.exec_sequence();
    for i in 0..cf.exec_count() {
        let addr = cf.exec_address() + i;
        let Some(w) = instr_words(ucode, addr) else {
            break;
        };
        let ins = if seq & 1 != 0 {
            Instr::Fetch(Fetch(w))
        } else {
            Instr::Alu(Alu(w))
        };
        out.push((addr, ins, seq & 2 != 0));
        seq >>= 2;
    }
    out
}

// ---------------------------------------------------------------- disassembly

const XYZW: [char; 4] = ['x', 'y', 'z', 'w'];

fn fetch_dst_swz(s: u32) -> String {
    (0..4)
        .map(|i| match (s >> (3 * i)) & 7 {
            c @ 0..=3 => XYZW[c as usize],
            4 => '0',
            5 => '1',
            7 => '_',
            _ => '?',
        })
        .collect()
}

fn alu_swz(sw: u32) -> String {
    let s: String = (0..4)
        .map(|i| XYZW[(((sw >> (2 * i)) + i) & 3) as usize])
        .collect();
    if s == "xyzw" {
        String::new()
    } else {
        format!(".{s}")
    }
}

fn mask_str(m: u32) -> String {
    (0..4)
        .map(|i| if m & (1 << i) != 0 { XYZW[i] } else { '_' })
        .collect()
}

pub fn disasm_fetch(f: &Fetch) -> String {
    let mut s = String::new();
    if f.is_predicated() {
        let _ = write!(s, "({}p0) ", if f.pred_condition() { "" } else { "!" });
    }
    let rel = |r: bool| if r { "[aL]" } else { "" };
    match f.op() {
        FetchOp::VertexFetch => {
            let _ = write!(
                s,
                "vfetch{} r{}{}.{}, r{}{}.{}, vf{} format={} {} {}{} stride={} offset={}",
                if f.vf_mini() { "_mini" } else { "_full" },
                f.dst_reg(),
                rel(f.dst_relative()),
                fetch_dst_swz(f.dst_swizzle()),
                f.src_reg(),
                rel(f.src_relative()),
                XYZW[f.vf_src_swizzle() as usize],
                f.vf_constant(),
                f.vf_format(),
                if f.vf_signed() { "signed" } else { "unsigned" },
                if f.vf_integer() { "int" } else { "norm" },
                if f.vf_exp_adjust() != 0 {
                    format!(" exp_adjust={}", f.vf_exp_adjust())
                } else {
                    String::new()
                },
                f.vf_stride(),
                f.vf_offset(),
            );
            if f.vf_index_rounded() {
                s += " rounded";
            }
        }
        op => {
            let sw: String = (0..3)
                .map(|i| XYZW[((f.tf_src_swizzle() >> (2 * i)) & 3) as usize])
                .collect();
            let dim = ["1D", "2D", "3D", "Cube"][f.tf_dimension() as usize];
            let _ = write!(
                s,
                "{}{} r{}{}.{}, r{}{}.{}, tf{}",
                op.name(),
                if op == FetchOp::TextureFetch { dim } else { "" },
                f.dst_reg(),
                rel(f.dst_relative()),
                fetch_dst_swz(f.dst_swizzle()),
                f.src_reg(),
                rel(f.src_relative()),
                sw,
                f.tf_slot()
            );
            if op == FetchOp::TextureFetch || op == FetchOp::GetWeights {
                if f.tf_denorm() {
                    s += " denorm";
                }
                let o = f.tf_offset();
                if o != [0, 0, 0] {
                    let _ = write!(s, " offset=({},{},{})/2", o[0], o[1], o[2]);
                }
                let _ = write!(
                    s,
                    " filter={}/{}/{} aniso={}",
                    f.tf_mag_filter(),
                    f.tf_min_filter(),
                    f.tf_mip_filter(),
                    f.tf_aniso_filter()
                );
                if !f.tf_use_computed_lod() {
                    s += " no_comp_lod";
                }
                if f.tf_use_register_lod() {
                    s += " reg_lod";
                }
                if f.tf_use_register_gradients() {
                    s += " reg_grad";
                }
                if f.tf_lod_bias() != 0 {
                    let _ = write!(s, " lod_bias={}/16", f.tf_lod_bias());
                }
            }
        }
    }
    s
}

fn alu_operand(a: &Alu, i: u32, scalar: Option<u32>) -> String {
    let reg = a.src_reg(i);
    let neg = if a.src_negate(i) { "-" } else { "" };
    let (name, abs) = if a.src_is_temp(i) {
        let rel = if reg & 0x40 != 0 { "[aL]" } else { "" };
        (format!("r{}{}", reg & 0x3F, rel), reg & 0x80 != 0)
    } else {
        let slot = a.const_slot(i);
        let rel = if a.const_relative(slot) {
            if a.const_address_register_relative() {
                "[a0]"
            } else {
                "[aL]"
            }
        } else {
            ""
        };
        (format!("c{reg}{rel}"), a.abs_constants())
    };
    let swz = match scalar {
        Some(pos) => {
            let sw = a.src_swizzle(i);
            format!(".{}", XYZW[(((sw >> (2 * pos)) + pos) & 3) as usize])
        }
        None => alu_swz(a.src_swizzle(i)),
    };
    if abs {
        format!("{neg}|{name}|{swz}")
    } else {
        format!("{neg}{name}{swz}")
    }
}

pub fn disasm_alu(a: &Alu, pixel: bool) -> String {
    let mut s = String::new();
    if a.is_predicated() {
        let _ = write!(s, "({}p0) ", if a.pred_condition() { "" } else { "!" });
    }
    let dest = |r: u32, rel: bool| -> String {
        if a.export_data() {
            match (pixel, r) {
                (true, 0..=3) => format!("oC{r}"),
                (true, 61) => "oDepth".into(),
                (false, 0..=15) => format!("o{r}"),
                (false, 62) => "oPos".into(),
                (false, 63) => "oPts".into(),
                (_, 32) => "eA".into(),
                (_, 33..=37) => format!("eM{}", r - 33),
                _ => format!("export{r}"),
            }
        } else {
            format!("r{}{}", r, if rel { "[aL]" } else { "" })
        }
    };
    let vop = a.vector_op();
    let vmask = a.vector_write_mask();
    let mut parts = Vec::new();
    if vmask != 0 || a.vector_has_side_effects() {
        let n = vector_operand_count(vop);
        let ops: Vec<String> = (1..=n as u32).map(|i| alu_operand(a, i, None)).collect();
        parts.push(format!(
            "{}{} {}.{}, {}",
            VECTOR_NAMES.get(vop as usize).copied().unwrap_or("vop?"),
            if a.vector_saturate() { "_sat" } else { "" },
            dest(a.vector_dest(), a.vector_dest_relative()),
            mask_str(vmask),
            ops.join(", ")
        ));
    }
    let sop = a.scalar_op();
    let smask = a.scalar_write_mask();
    if sop != sop::RETAIN_PREV || smask != 0 {
        let ops = match scalar_form(sop) {
            ScalarForm::None => String::new(),
            ScalarForm::A => alu_operand(a, 3, Some(3)),
            ScalarForm::AB => format!(
                "{}, {}",
                alu_operand(a, 3, Some(3)),
                alu_operand(a, 3, Some(0))
            ),
            ScalarForm::ConstTemp => {
                let sw = a.src_swizzle(3);
                let treg = (sop & 1) | (u32::from(a.src_is_temp(3)) << 1) | (sw & 0x3C);
                format!(
                    "c{}.{}, r{}.{}",
                    a.src_reg(3),
                    XYZW[(((sw >> 6) + 3) & 3) as usize],
                    treg,
                    XYZW[(sw & 3) as usize]
                )
            }
        };
        let sdest = if a.export_data() {
            dest(a.vector_dest(), false)
        } else {
            dest(a.scalar_dest(), a.scalar_dest_relative())
        };
        parts.push(format!(
            "{}{} {}.{}, {}",
            SCALAR_NAMES.get(sop as usize).copied().unwrap_or("sop?"),
            if a.scalar_saturate() { "_sat" } else { "" },
            sdest,
            mask_str(smask),
            ops
        ));
    }
    if parts.is_empty() {
        parts.push("nop".into());
    }
    s += &parts.join("  +  ");
    s
}

/// Full disassembly: CF program and clauses.
pub fn disassemble(ucode: &[u32], pixel: bool) -> String {
    let mut s = String::new();
    let cfs = decode_cf(ucode);
    for (i, cf) in cfs.iter().enumerate() {
        let op = cf.op();
        let _ = write!(s, "{i:3}: {}", op.name());
        match op {
            _ if op.is_exec() => {
                let _ = write!(s, " addr={} count={}", cf.exec_address(), cf.exec_count());
                match cf.exec_cond() {
                    ExecCond::Bool { index, value } => {
                        let _ = write!(s, " if b{index} == {value}");
                    }
                    ExecCond::Pred { value } => {
                        let _ = write!(s, " if p0 == {value}");
                    }
                    ExecCond::Always => {}
                }
                s += "\n";
                for (addr, ins, ser) in clause(ucode, cf) {
                    let text = match ins {
                        Instr::Fetch(f) => disasm_fetch(&f),
                        Instr::Alu(a) => disasm_alu(&a, pixel),
                    };
                    let _ = writeln!(s, "       {addr:4}{} {text}", if ser { "s" } else { " " });
                }
                continue;
            }
            CfOp::LoopStart => {
                let _ = write!(
                    s,
                    " i{} skip={}{}",
                    cf.loop_id(),
                    cf.address13(),
                    if cf.loop_repeat() { " repeat" } else { "" }
                );
            }
            CfOp::LoopEnd => {
                let _ = write!(s, " i{} body={}", cf.loop_id(), cf.address13());
                if cf.loop_predicated_break() {
                    let _ = write!(s, " break if p0 == {}", cf.condition());
                }
            }
            CfOp::CondJmp | CfOp::CondCall => {
                let _ = write!(s, " {}", cf.address13());
                if cf.jmp_unconditional() {
                } else if cf.jmp_predicated() {
                    let _ = write!(s, " if p0 == {}", cf.condition());
                } else {
                    let _ = write!(s, " if b{} == {}", cf.bool_address(), cf.condition());
                }
            }
            CfOp::Alloc => {
                let t = ["none", "position/interp", "interp/colour", "memory"]
                    [cf.alloc_type() as usize];
                let _ = write!(s, " {} size={}", t, cf.alloc_size());
            }
            _ => {}
        }
        s += "\n";
    }
    s
}
