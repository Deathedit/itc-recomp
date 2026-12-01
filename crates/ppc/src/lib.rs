//! PowerPC decoder for the Xbox 360's Xenon: the 64-bit user ISA, the
//! supervisor bits games use (mfmsr/mtmsrd), VMX (AltiVec) and Microsoft's
//! VMX128 extension (128 vector registers, opcodes 4/5/6).
//!
//! `decode(word)` gives an [`Insn`]: the opcode plus record/overflow flags;
//! the operand fields are read from the word by accessor methods.
//! `Insn::disasm(addr)` prints it in objdump-like syntax.

mod disasm;

macro_rules! ops {
    ($($v:ident = $s:literal,)*) => {
        /// An opcode (without its `.`/`o` suffixes: see [`Insn::rc`], [`Insn::oe`]).
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
        pub enum Op { $($v,)* }
        impl Op {
            pub fn name(self) -> &'static str {
                match self { $(Op::$v => $s,)* }
            }
            pub const ALL: &'static [Op] = &[$(Op::$v,)*];
        }
    };
}

ops! {
    // Integer arithmetic
    Addi = "addi", Addis = "addis", Addic = "addic", AddicRc = "addic.", Subfic = "subfic", Mulli = "mulli",
    Add = "add", Addc = "addc", Adde = "adde", Addme = "addme", Addze = "addze",
    Subf = "subf", Subfc = "subfc", Subfe = "subfe", Subfme = "subfme", Subfze = "subfze", Neg = "neg",
    Mullw = "mullw", Mulhw = "mulhw", Mulhwu = "mulhwu", Mulld = "mulld", Mulhd = "mulhd", Mulhdu = "mulhdu",
    Divw = "divw", Divwu = "divwu", Divd = "divd", Divdu = "divdu",
    // Compare
    Cmp = "cmp", Cmpl = "cmpl", Cmpi = "cmpi", Cmpli = "cmpli",
    // Logical
    Andi = "andi.", Andis = "andis.", Ori = "ori", Oris = "oris", Xori = "xori", Xoris = "xoris",
    And = "and", Andc = "andc", Or = "or", Orc = "orc", Xor = "xor", Nand = "nand", Nor = "nor", Eqv = "eqv",
    Extsb = "extsb", Extsh = "extsh", Extsw = "extsw", Cntlzw = "cntlzw", Cntlzd = "cntlzd",
    // Rotate / shift
    Rlwinm = "rlwinm", Rlwimi = "rlwimi", Rlwnm = "rlwnm",
    Rldicl = "rldicl", Rldicr = "rldicr", Rldic = "rldic", Rldimi = "rldimi", Rldcl = "rldcl", Rldcr = "rldcr",
    Slw = "slw", Srw = "srw", Sraw = "sraw", Srawi = "srawi", Sld = "sld", Srd = "srd", Srad = "srad", Sradi = "sradi",
    // Loads / stores
    Lbz = "lbz", Lbzu = "lbzu", Lbzx = "lbzx", Lbzux = "lbzux",
    Lhz = "lhz", Lhzu = "lhzu", Lhzx = "lhzx", Lhzux = "lhzux",
    Lha = "lha", Lhau = "lhau", Lhax = "lhax", Lhaux = "lhaux",
    Lwz = "lwz", Lwzu = "lwzu", Lwzx = "lwzx", Lwzux = "lwzux",
    Lwa = "lwa", Lwax = "lwax", Lwaux = "lwaux",
    Ld = "ld", Ldu = "ldu", Ldx = "ldx", Ldux = "ldux",
    Stb = "stb", Stbu = "stbu", Stbx = "stbx", Stbux = "stbux",
    Sth = "sth", Sthu = "sthu", Sthx = "sthx", Sthux = "sthux",
    Stw = "stw", Stwu = "stwu", Stwx = "stwx", Stwux = "stwux",
    Std = "std", Stdu = "stdu", Stdx = "stdx", Stdux = "stdux",
    Lhbrx = "lhbrx", Lwbrx = "lwbrx", Ldbrx = "ldbrx", Sthbrx = "sthbrx", Stwbrx = "stwbrx", Stdbrx = "stdbrx",
    Lmw = "lmw", Stmw = "stmw", Lswi = "lswi", Lswx = "lswx", Stswi = "stswi", Stswx = "stswx",
    Lwarx = "lwarx", Ldarx = "ldarx", Stwcx = "stwcx.", Stdcx = "stdcx.",
    // Float loads / stores
    Lfs = "lfs", Lfsu = "lfsu", Lfsx = "lfsx", Lfsux = "lfsux",
    Lfd = "lfd", Lfdu = "lfdu", Lfdx = "lfdx", Lfdux = "lfdux",
    Stfs = "stfs", Stfsu = "stfsu", Stfsx = "stfsx", Stfsux = "stfsux",
    Stfd = "stfd", Stfdu = "stfdu", Stfdx = "stfdx", Stfdux = "stfdux", Stfiwx = "stfiwx",
    // Branches
    B = "b", Bc = "bc", Bclr = "bclr", Bcctr = "bcctr", Sc = "sc",
    // CR logic
    Mcrf = "mcrf", Crand = "crand", Crandc = "crandc", Creqv = "creqv", Crnand = "crnand",
    Crnor = "crnor", Cror = "cror", Crorc = "crorc", Crxor = "crxor",
    // Special registers
    Mfcr = "mfcr", Mfocrf = "mfocrf", Mtcrf = "mtcrf", Mtocrf = "mtocrf", Mfspr = "mfspr", Mtspr = "mtspr",
    Mftb = "mftb", Mfmsr = "mfmsr", Mtmsr = "mtmsr", Mtmsrd = "mtmsrd", Mcrxr = "mcrxr",
    // Traps / sync / cache
    Tw = "tw", Twi = "twi", Td = "td", Tdi = "tdi",
    Sync = "sync", Isync = "isync", Eieio = "eieio",
    Dcbf = "dcbf", Dcbst = "dcbst", Dcbt = "dcbt", Dcbtst = "dcbtst", Dcbz = "dcbz", Dcbz128 = "dcbz128",
    Dcbi = "dcbi", Icbi = "icbi",
    // Float arithmetic
    Fadd = "fadd", Fadds = "fadds", Fsub = "fsub", Fsubs = "fsubs", Fmul = "fmul", Fmuls = "fmuls",
    Fdiv = "fdiv", Fdivs = "fdivs", Fsqrt = "fsqrt", Fsqrts = "fsqrts", Fres = "fres", Frsqrte = "frsqrte",
    Fsel = "fsel", Fmadd = "fmadd", Fmadds = "fmadds", Fmsub = "fmsub", Fmsubs = "fmsubs",
    Fnmadd = "fnmadd", Fnmadds = "fnmadds", Fnmsub = "fnmsub", Fnmsubs = "fnmsubs",
    Fcmpu = "fcmpu", Fcmpo = "fcmpo", Frsp = "frsp", Fctiw = "fctiw", Fctiwz = "fctiwz",
    Fctid = "fctid", Fctidz = "fctidz", Fcfid = "fcfid",
    Fmr = "fmr", Fneg = "fneg", Fabs = "fabs", Fnabs = "fnabs",
    Mffs = "mffs", Mtfsf = "mtfsf", Mtfsfi = "mtfsfi", Mtfsb0 = "mtfsb0", Mtfsb1 = "mtfsb1", Mcrfs = "mcrfs",
    // VMX loads / stores (opcode 31)
    Lvsl = "lvsl", Lvsr = "lvsr", Lvebx = "lvebx", Lvehx = "lvehx", Lvewx = "lvewx", Lvx = "lvx", Lvxl = "lvxl",
    Stvebx = "stvebx", Stvehx = "stvehx", Stvewx = "stvewx", Stvx = "stvx", Stvxl = "stvxl",
    Lvlx = "lvlx", Lvlxl = "lvlxl", Lvrx = "lvrx", Lvrxl = "lvrxl",
    Stvlx = "stvlx", Stvlxl = "stvlxl", Stvrx = "stvrx", Stvrxl = "stvrxl",
    // VMX (opcode 4)
    Vaddubm = "vaddubm", Vadduhm = "vadduhm", Vadduwm = "vadduwm", Vaddcuw = "vaddcuw",
    Vaddubs = "vaddubs", Vadduhs = "vadduhs", Vadduws = "vadduws", Vaddsbs = "vaddsbs", Vaddshs = "vaddshs", Vaddsws = "vaddsws",
    Vsububm = "vsububm", Vsubuhm = "vsubuhm", Vsubuwm = "vsubuwm", Vsubcuw = "vsubcuw",
    Vsububs = "vsububs", Vsubuhs = "vsubuhs", Vsubuws = "vsubuws", Vsubsbs = "vsubsbs", Vsubshs = "vsubshs", Vsubsws = "vsubsws",
    Vmaxub = "vmaxub", Vmaxuh = "vmaxuh", Vmaxuw = "vmaxuw", Vmaxsb = "vmaxsb", Vmaxsh = "vmaxsh", Vmaxsw = "vmaxsw",
    Vminub = "vminub", Vminuh = "vminuh", Vminuw = "vminuw", Vminsb = "vminsb", Vminsh = "vminsh", Vminsw = "vminsw",
    Vavgub = "vavgub", Vavguh = "vavguh", Vavguw = "vavguw", Vavgsb = "vavgsb", Vavgsh = "vavgsh", Vavgsw = "vavgsw",
    Vrlb = "vrlb", Vrlh = "vrlh", Vrlw = "vrlw", Vslb = "vslb", Vslh = "vslh", Vslw = "vslw", Vsl = "vsl", Vslo = "vslo",
    Vsrb = "vsrb", Vsrh = "vsrh", Vsrw = "vsrw", Vsr = "vsr", Vsro = "vsro", Vsrab = "vsrab", Vsrah = "vsrah", Vsraw = "vsraw",
    Vand = "vand", Vandc = "vandc", Vor = "vor", Vxor = "vxor", Vnor = "vnor",
    Vmuloub = "vmuloub", Vmulouh = "vmulouh", Vmulosb = "vmulosb", Vmulosh = "vmulosh",
    Vmuleub = "vmuleub", Vmuleuh = "vmuleuh", Vmulesb = "vmulesb", Vmulesh = "vmulesh",
    Vmrghb = "vmrghb", Vmrghh = "vmrghh", Vmrghw = "vmrghw", Vmrglb = "vmrglb", Vmrglh = "vmrglh", Vmrglw = "vmrglw",
    Vpkuhum = "vpkuhum", Vpkuwum = "vpkuwum", Vpkuhus = "vpkuhus", Vpkuwus = "vpkuwus",
    Vpkshus = "vpkshus", Vpkswus = "vpkswus", Vpkshss = "vpkshss", Vpkswss = "vpkswss", Vpkpx = "vpkpx",
    Vupkhsb = "vupkhsb", Vupkhsh = "vupkhsh", Vupklsb = "vupklsb", Vupklsh = "vupklsh", Vupkhpx = "vupkhpx", Vupklpx = "vupklpx",
    Vspltb = "vspltb", Vsplth = "vsplth", Vspltw = "vspltw", Vspltisb = "vspltisb", Vspltish = "vspltish", Vspltisw = "vspltisw",
    Vaddfp = "vaddfp", Vsubfp = "vsubfp", Vmaxfp = "vmaxfp", Vminfp = "vminfp", Vrefp = "vrefp", Vrsqrtefp = "vrsqrtefp",
    Vexptefp = "vexptefp", Vlogefp = "vlogefp", Vrfin = "vrfin", Vrfiz = "vrfiz", Vrfip = "vrfip", Vrfim = "vrfim",
    Vcfux = "vcfux", Vcfsx = "vcfsx", Vctuxs = "vctuxs", Vctsxs = "vctsxs",
    Vcmpequb = "vcmpequb", Vcmpequh = "vcmpequh", Vcmpequw = "vcmpequw", Vcmpeqfp = "vcmpeqfp", Vcmpgefp = "vcmpgefp",
    Vcmpgtub = "vcmpgtub", Vcmpgtuh = "vcmpgtuh", Vcmpgtuw = "vcmpgtuw", Vcmpgtsb = "vcmpgtsb", Vcmpgtsh = "vcmpgtsh",
    Vcmpgtsw = "vcmpgtsw", Vcmpgtfp = "vcmpgtfp", Vcmpbfp = "vcmpbfp",
    Vsum4ubs = "vsum4ubs", Vsum4sbs = "vsum4sbs", Vsum4shs = "vsum4shs", Vsum2sws = "vsum2sws", Vsumsws = "vsumsws",
    Mfvscr = "mfvscr", Mtvscr = "mtvscr",
    Vmhaddshs = "vmhaddshs", Vmhraddshs = "vmhraddshs", Vmladduhm = "vmladduhm", Vmsumubm = "vmsumubm", Vmsummbm = "vmsummbm",
    Vmsumuhm = "vmsumuhm", Vmsumuhs = "vmsumuhs", Vmsumshm = "vmsumshm", Vmsumshs = "vmsumshs",
    Vsel = "vsel", Vperm = "vperm", Vsldoi = "vsldoi", Vmaddfp = "vmaddfp", Vnmsubfp = "vnmsubfp",
    // VMX128 (opcodes 4, 5, 6)
    Lvsl128 = "lvsl128", Lvsr128 = "lvsr128", Lvewx128 = "lvewx128", Lvx128 = "lvx128", Lvxl128 = "lvxl128",
    Stvewx128 = "stvewx128", Stvx128 = "stvx128", Stvxl128 = "stvxl128",
    Lvlx128 = "lvlx128", Lvrx128 = "lvrx128", Lvlxl128 = "lvlxl128", Lvrxl128 = "lvrxl128",
    Stvlx128 = "stvlx128", Stvrx128 = "stvrx128", Stvlxl128 = "stvlxl128", Stvrxl128 = "stvrxl128",
    Vsldoi128 = "vsldoi128", Vperm128 = "vperm128",
    Vaddfp128 = "vaddfp128", Vsubfp128 = "vsubfp128", Vmulfp128 = "vmulfp128", Vmaddfp128 = "vmaddfp128",
    Vmaddcfp128 = "vmaddcfp128", Vnmsubfp128 = "vnmsubfp128", Vmsum3fp128 = "vmsum3fp128", Vmsum4fp128 = "vmsum4fp128",
    Vpkshss128 = "vpkshss128", Vpkshus128 = "vpkshus128", Vpkswss128 = "vpkswss128", Vpkswus128 = "vpkswus128",
    Vpkuhum128 = "vpkuhum128", Vpkuhus128 = "vpkuhus128", Vpkuwum128 = "vpkuwum128", Vpkuwus128 = "vpkuwus128",
    Vand128 = "vand128", Vandc128 = "vandc128", Vnor128 = "vnor128", Vor128 = "vor128", Vxor128 = "vxor128",
    Vsel128 = "vsel128", Vslo128 = "vslo128", Vsro128 = "vsro128",
    Vpermwi128 = "vpermwi128", Vcfpsxws128 = "vcfpsxws128", Vcfpuxws128 = "vcfpuxws128",
    Vcsxwfp128 = "vcsxwfp128", Vcuxwfp128 = "vcuxwfp128",
    Vrfim128 = "vrfim128", Vrfin128 = "vrfin128", Vrfip128 = "vrfip128", Vrfiz128 = "vrfiz128",
    Vpkd3d128 = "vpkd3d128", Vrefp128 = "vrefp128", Vrsqrtefp128 = "vrsqrtefp128", Vexptefp128 = "vexptefp128",
    Vlogefp128 = "vlogefp128", Vrlimi128 = "vrlimi128", Vspltw128 = "vspltw128", Vspltisw128 = "vspltisw128",
    Vupkd3d128 = "vupkd3d128",
    Vcmpeqfp128 = "vcmpeqfp128", Vcmpgefp128 = "vcmpgefp128", Vcmpgtfp128 = "vcmpgtfp128", Vcmpbfp128 = "vcmpbfp128",
    Vcmpequw128 = "vcmpequw128",
    Vrlw128 = "vrlw128", Vslw128 = "vslw128", Vsraw128 = "vsraw128", Vsrw128 = "vsrw128",
    Vmaxfp128 = "vmaxfp128", Vminfp128 = "vminfp128", Vmrghw128 = "vmrghw128", Vmrglw128 = "vmrglw128",
    Vupkhsb128 = "vupkhsb128", Vupklsb128 = "vupklsb128", Vupkhsh128 = "vupkhsh128", Vupklsh128 = "vupklsh128",
}

/// A decoded instruction: the opcode, its word, and the `.` / `o` flags.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Insn {
    pub op: Op,
    pub word: u32,
    /// Record form: sets CR0 (CR6 for vector compares, CR1 for floats).
    pub rc: bool,
    /// Overflow-enable form (XO instructions): sets XER[OV,SO].
    pub oe: bool,
}

#[inline]
fn sext(v: u32, bits: u32) -> i32 {
    ((v << (32 - bits)) as i32) >> (32 - bits)
}

impl Insn {
    // ---- integer / general fields ----
    pub fn rd(&self) -> usize { ((self.word >> 21) & 31) as usize }
    pub fn rs(&self) -> usize { self.rd() }
    pub fn ra(&self) -> usize { ((self.word >> 16) & 31) as usize }
    pub fn rb(&self) -> usize { ((self.word >> 11) & 31) as usize }
    pub fn frc(&self) -> usize { ((self.word >> 6) & 31) as usize }
    pub fn simm(&self) -> i32 { self.word as u16 as i16 as i32 }
    pub fn uimm(&self) -> u32 { self.word & 0xFFFF }
    /// DS-form displacement (ld/std/lwa).
    pub fn ds(&self) -> i32 { (self.word & 0xFFFC) as u16 as i16 as i32 }
    pub fn bo(&self) -> u32 { (self.word >> 21) & 31 }
    pub fn bi(&self) -> u32 { (self.word >> 16) & 31 }
    pub fn bd(&self) -> i32 { (self.word & 0xFFFC) as u16 as i16 as i32 }
    pub fn li(&self) -> i32 { sext(self.word & 0x03FF_FFFC, 26) }
    pub fn aa(&self) -> bool { self.word & 2 != 0 }
    pub fn lk(&self) -> bool { self.word & 1 != 0 }
    pub fn sh(&self) -> u32 { (self.word >> 11) & 31 }
    pub fn mb(&self) -> u32 { (self.word >> 6) & 31 }
    pub fn me(&self) -> u32 { (self.word >> 1) & 31 }
    /// MD/MDS-form 6-bit shift.
    pub fn sh64(&self) -> u32 { ((self.word >> 11) & 31) | ((self.word & 2) << 4) }
    /// MD/MDS-form 6-bit mask begin/end.
    pub fn mb64(&self) -> u32 { ((self.word >> 6) & 31) | (self.word & 0x20) }
    pub fn crfd(&self) -> usize { ((self.word >> 23) & 7) as usize }
    pub fn crfs(&self) -> usize { ((self.word >> 18) & 7) as usize }
    /// cmp/cmpl/cmpi/cmpli: 64-bit compare.
    pub fn l64(&self) -> bool { (self.word >> 21) & 1 != 0 }
    pub fn crbd(&self) -> u32 { (self.word >> 21) & 31 }
    pub fn crba(&self) -> u32 { (self.word >> 16) & 31 }
    pub fn crbb(&self) -> u32 { (self.word >> 11) & 31 }
    pub fn spr(&self) -> u32 { ((self.word >> 16) & 31) | ((self.word >> 6) & 0x3E0) }
    pub fn crm(&self) -> u32 { (self.word >> 12) & 0xFF }
    pub fn fm(&self) -> u32 { (self.word >> 17) & 0xFF }
    pub fn to(&self) -> u32 { self.rd() as u32 }
    /// Number of bytes for lswi/stswi (0 = 32).
    pub fn nb(&self) -> u32 { let n = self.rb() as u32; if n == 0 { 32 } else { n } }
    // ---- VMX ----
    pub fn vd(&self) -> usize { self.rd() }
    pub fn va(&self) -> usize { self.ra() }
    pub fn vb(&self) -> usize { self.rb() }
    pub fn vc(&self) -> usize { self.frc() }
    pub fn vsh(&self) -> u32 { (self.word >> 6) & 15 }
    pub fn vuimm(&self) -> u32 { (self.word >> 16) & 31 }
    pub fn vsimm(&self) -> i32 { sext((self.word >> 16) & 31, 5) }
    // ---- VMX128 ----
    pub fn vd128(&self) -> usize { (((self.word << 3) & 0x60) | ((self.word >> 21) & 0x1F)) as usize }
    pub fn va128(&self) -> usize { (((self.word >> 4) & 0x40) | (self.word & 0x20) | ((self.word >> 16) & 0x1F)) as usize }
    pub fn vb128(&self) -> usize { (((self.word << 5) & 0x60) | ((self.word >> 11) & 0x1F)) as usize }
    /// vperm128's 3-bit VC.
    pub fn vc128(&self) -> usize { ((self.word >> 6) & 7) as usize }
    /// vsldoi128's shift.
    pub fn shb128(&self) -> u32 { (self.word >> 6) & 15 }
    /// vpermwi128's 8-bit permute control.
    pub fn vperm128(&self) -> u32 { ((self.word >> 1) & 0xE0) | ((self.word >> 16) & 0x1F) }
    /// UIMM of opcode-6 forms (vspltw128, vcfpsxws128, vrlimi128, vupkd3d128, ...).
    pub fn uimm128(&self) -> u32 { (self.word >> 16) & 31 }
    pub fn simm128(&self) -> i32 { sext((self.word >> 16) & 31, 5) }
    /// vpkd3d128 type (VD3D0), mask/pack (VD3D1), and vpkd3d128/vrlimi128 shift (VD3D2).
    pub fn d3d0(&self) -> u32 { (self.word >> 18) & 7 }
    pub fn d3d1(&self) -> u32 { (self.word >> 16) & 3 }
    pub fn d3d2(&self) -> u32 { (self.word >> 6) & 3 }

    /// Branch target of `b`/`bc` at `addr`.
    pub fn target(&self, addr: u32) -> u32 {
        match self.op {
            Op::B => if self.aa() { self.li() as u32 } else { addr.wrapping_add(self.li() as u32) },
            Op::Bc => if self.aa() { self.bd() as u32 } else { addr.wrapping_add(self.bd() as u32) },
            _ => 0,
        }
    }

    pub fn disasm(&self, addr: u32) -> String {
        disasm::disasm(self, addr)
    }
}

/// Decode one instruction word. `None`: not a (known) Xenon instruction.
pub fn decode(w: u32) -> Option<Insn> {
    let mut rc = false;
    let mut oe = false;
    let op = match w >> 26 {
        2 => Op::Tdi,
        3 => Op::Twi,
        4 => return decode4(w),
        5 => return decode5(w),
        6 => return decode6(w),
        7 => Op::Mulli,
        8 => Op::Subfic,
        10 => Op::Cmpli,
        11 => Op::Cmpi,
        12 => Op::Addic,
        13 => Op::AddicRc,
        14 => Op::Addi,
        15 => Op::Addis,
        16 => Op::Bc,
        17 => if w & 2 != 0 { Op::Sc } else { return None },
        18 => Op::B,
        19 => match (w >> 1) & 0x3FF {
            0 => Op::Mcrf,
            16 => Op::Bclr,
            33 => Op::Crnor,
            129 => Op::Crandc,
            150 => Op::Isync,
            193 => Op::Crxor,
            225 => Op::Crnand,
            257 => Op::Crand,
            289 => Op::Creqv,
            417 => Op::Crorc,
            449 => Op::Cror,
            528 => Op::Bcctr,
            _ => return None,
        },
        20 => { rc = w & 1 != 0; Op::Rlwimi }
        21 => { rc = w & 1 != 0; Op::Rlwinm }
        23 => { rc = w & 1 != 0; Op::Rlwnm }
        24 => Op::Ori,
        25 => Op::Oris,
        26 => Op::Xori,
        27 => Op::Xoris,
        28 => Op::Andi,
        29 => Op::Andis,
        30 => {
            rc = w & 1 != 0;
            match (w >> 2) & 7 {
                0 => Op::Rldicl,
                1 => Op::Rldicr,
                2 => Op::Rldic,
                3 => Op::Rldimi,
                4 => match (w >> 1) & 15 {
                    8 => Op::Rldcl,
                    9 => Op::Rldcr,
                    _ => return None,
                },
                _ => return None,
            }
        }
        31 => return decode31(w),
        32 => Op::Lwz,
        33 => Op::Lwzu,
        34 => Op::Lbz,
        35 => Op::Lbzu,
        36 => Op::Stw,
        37 => Op::Stwu,
        38 => Op::Stb,
        39 => Op::Stbu,
        40 => Op::Lhz,
        41 => Op::Lhzu,
        42 => Op::Lha,
        43 => Op::Lhau,
        44 => Op::Sth,
        45 => Op::Sthu,
        46 => Op::Lmw,
        47 => Op::Stmw,
        48 => Op::Lfs,
        49 => Op::Lfsu,
        50 => Op::Lfd,
        51 => Op::Lfdu,
        52 => Op::Stfs,
        53 => Op::Stfsu,
        54 => Op::Stfd,
        55 => Op::Stfdu,
        58 => match w & 3 {
            0 => Op::Ld,
            1 => Op::Ldu,
            2 => Op::Lwa,
            _ => return None,
        },
        59 => {
            rc = w & 1 != 0;
            match (w >> 1) & 31 {
                18 => Op::Fdivs,
                20 => Op::Fsubs,
                21 => Op::Fadds,
                22 => Op::Fsqrts,
                24 => Op::Fres,
                25 => Op::Fmuls,
                28 => Op::Fmsubs,
                29 => Op::Fmadds,
                30 => Op::Fnmsubs,
                31 => Op::Fnmadds,
                _ => return None,
            }
        }
        62 => match w & 3 {
            0 => Op::Std,
            1 => Op::Stdu,
            _ => return None,
        },
        63 => {
            rc = w & 1 != 0;
            match (w >> 1) & 31 {
                18 => Op::Fdiv,
                20 => Op::Fsub,
                21 => Op::Fadd,
                22 => Op::Fsqrt,
                23 => Op::Fsel,
                25 => Op::Fmul,
                26 => Op::Frsqrte,
                28 => Op::Fmsub,
                29 => Op::Fmadd,
                30 => Op::Fnmsub,
                31 => Op::Fnmadd,
                _ => match (w >> 1) & 0x3FF {
                    0 => Op::Fcmpu,
                    12 => Op::Frsp,
                    14 => Op::Fctiw,
                    15 => Op::Fctiwz,
                    32 => Op::Fcmpo,
                    38 => Op::Mtfsb1,
                    40 => Op::Fneg,
                    64 => Op::Mcrfs,
                    70 => Op::Mtfsb0,
                    72 => Op::Fmr,
                    134 => Op::Mtfsfi,
                    136 => Op::Fnabs,
                    264 => Op::Fabs,
                    583 => Op::Mffs,
                    711 => Op::Mtfsf,
                    814 => Op::Fctid,
                    815 => Op::Fctidz,
                    846 => Op::Fcfid,
                    _ => return None,
                },
            }
        }
        _ => return None,
    };
    let _ = &mut oe;
    Some(Insn { op, word: w, rc, oe })
}

fn decode31(w: u32) -> Option<Insn> {
    let x10 = (w >> 1) & 0x3FF;
    let rc = w & 1 != 0;
    let oe = w & 0x400 != 0;
    // XO-form arithmetic: 9-bit xop plus OE.
    let xo = match x10 & 0x1FF {
        8 => Some(Op::Subfc),
        9 => Some(Op::Mulhdu),
        10 => Some(Op::Addc),
        11 => Some(Op::Mulhwu),
        40 => Some(Op::Subf),
        73 => Some(Op::Mulhd),
        75 => Some(Op::Mulhw),
        104 => Some(Op::Neg),
        136 => Some(Op::Subfe),
        138 => Some(Op::Adde),
        200 => Some(Op::Subfze),
        202 => Some(Op::Addze),
        232 => Some(Op::Subfme),
        233 => Some(Op::Mulld),
        234 => Some(Op::Addme),
        235 => Some(Op::Mullw),
        266 => Some(Op::Add),
        457 => Some(Op::Divdu),
        459 => Some(Op::Divwu),
        489 => Some(Op::Divd),
        491 => Some(Op::Divw),
        _ => None,
    };
    if let Some(op) = xo {
        // The high multiplies have no OE form.
        if oe && matches!(op, Op::Mulhdu | Op::Mulhwu | Op::Mulhd | Op::Mulhw) {
            return None;
        }
        return Some(Insn { op, word: w, rc, oe });
    }
    let (op, rc) = match x10 {
        0 => (Op::Cmp, false),
        4 => (Op::Tw, false),
        6 => (Op::Lvsl, false),
        7 => (Op::Lvebx, false),
        19 => (if w & 0x0010_0000 != 0 { Op::Mfocrf } else { Op::Mfcr }, false),
        20 => (Op::Lwarx, false),
        21 => (Op::Ldx, false),
        23 => (Op::Lwzx, false),
        24 => (Op::Slw, rc),
        26 => (Op::Cntlzw, rc),
        27 => (Op::Sld, rc),
        28 => (Op::And, rc),
        32 => (Op::Cmpl, false),
        38 => (Op::Lvsr, false),
        39 => (Op::Lvehx, false),
        53 => (Op::Ldux, false),
        54 => (Op::Dcbst, false),
        55 => (Op::Lwzux, false),
        58 => (Op::Cntlzd, rc),
        60 => (Op::Andc, rc),
        68 => (Op::Td, false),
        71 => (Op::Lvewx, false),
        83 => (Op::Mfmsr, false),
        84 => (Op::Ldarx, false),
        86 => (Op::Dcbf, false),
        87 => (Op::Lbzx, false),
        103 => (Op::Lvx, false),
        119 => (Op::Lbzux, false),
        124 => (Op::Nor, rc),
        135 => (Op::Stvebx, false),
        144 => (if w & 0x0010_0000 != 0 { Op::Mtocrf } else { Op::Mtcrf }, false),
        146 => (Op::Mtmsr, false),
        149 => (Op::Stdx, false),
        150 => if rc { (Op::Stwcx, true) } else { return None },
        151 => (Op::Stwx, false),
        167 => (Op::Stvehx, false),
        178 => (Op::Mtmsrd, false),
        181 => (Op::Stdux, false),
        183 => (Op::Stwux, false),
        199 => (Op::Stvewx, false),
        214 => if rc { (Op::Stdcx, true) } else { return None },
        215 => (Op::Stbx, false),
        231 => (Op::Stvx, false),
        246 => (Op::Dcbtst, false),
        247 => (Op::Stbux, false),
        278 => (Op::Dcbt, false),
        279 => (Op::Lhzx, false),
        284 => (Op::Eqv, rc),
        311 => (Op::Lhzux, false),
        316 => (Op::Xor, rc),
        339 => (Op::Mfspr, false),
        341 => (Op::Lwax, false),
        343 => (Op::Lhax, false),
        359 => (Op::Lvxl, false),
        371 => (Op::Mftb, false),
        373 => (Op::Lwaux, false),
        375 => (Op::Lhaux, false),
        407 => (Op::Sthx, false),
        412 => (Op::Orc, rc),
        439 => (Op::Sthux, false),
        444 => (Op::Or, rc),
        467 => (Op::Mtspr, false),
        470 => (Op::Dcbi, false),
        476 => (Op::Nand, rc),
        487 => (Op::Stvxl, false),
        512 => (Op::Mcrxr, false),
        519 => (Op::Lvlx, false),
        532 => (Op::Ldbrx, false),
        533 => (Op::Lswx, false),
        534 => (Op::Lwbrx, false),
        535 => (Op::Lfsx, false),
        536 => (Op::Srw, rc),
        539 => (Op::Srd, rc),
        551 => (Op::Lvrx, false),
        567 => (Op::Lfsux, false),
        597 => (Op::Lswi, false),
        598 => (Op::Sync, false),
        599 => (Op::Lfdx, false),
        631 => (Op::Lfdux, false),
        647 => (Op::Stvlx, false),
        660 => (Op::Stdbrx, false),
        661 => (Op::Stswx, false),
        662 => (Op::Stwbrx, false),
        663 => (Op::Stfsx, false),
        679 => (Op::Stvrx, false),
        695 => (Op::Stfsux, false),
        725 => (Op::Stswi, false),
        727 => (Op::Stfdx, false),
        759 => (Op::Stfdux, false),
        775 => (Op::Lvlxl, false),
        790 => (Op::Lhbrx, false),
        792 => (Op::Sraw, rc),
        794 => (Op::Srad, rc),
        807 => (Op::Lvrxl, false),
        824 => (Op::Srawi, rc),
        826 | 827 => (Op::Sradi, rc),
        854 => (Op::Eieio, false),
        903 => (Op::Stvlxl, false),
        918 => (Op::Sthbrx, false),
        922 => (Op::Extsh, rc),
        935 => (Op::Stvrxl, false),
        954 => (Op::Extsb, rc),
        982 => (Op::Icbi, false),
        983 => (Op::Stfiwx, false),
        986 => (Op::Extsw, rc),
        1014 => (if w & 0x0020_0000 != 0 { Op::Dcbz128 } else { Op::Dcbz }, false),
        _ => return None,
    };
    Some(Insn { op, word: w, rc, oe: false })
}

fn decode4(w: u32) -> Option<Insn> {
    let mk = |op, rc| Some(Insn { op, word: w, rc, oe: false });
    if w & 0x10 != 0 {
        return mk(Op::Vsldoi128, false);
    }
    if w & 0x20 != 0 {
        let op = match w & 0x3F {
            32 => Op::Vmhaddshs,
            33 => Op::Vmhraddshs,
            34 => Op::Vmladduhm,
            36 => Op::Vmsumubm,
            37 => Op::Vmsummbm,
            38 => Op::Vmsumuhm,
            39 => Op::Vmsumuhs,
            40 => Op::Vmsumshm,
            41 => Op::Vmsumshs,
            42 => Op::Vsel,
            43 => Op::Vperm,
            44 => Op::Vsldoi,
            46 => Op::Vmaddfp,
            47 => Op::Vnmsubfp,
            _ => return None,
        };
        return mk(op, false);
    }
    if w & 3 == 3 {
        let op = match w & 0x7F3 {
            3 => Op::Lvsl128,
            67 => Op::Lvsr128,
            131 => Op::Lvewx128,
            195 => Op::Lvx128,
            387 => Op::Stvewx128,
            451 => Op::Stvx128,
            707 => Op::Lvxl128,
            963 => Op::Stvxl128,
            1027 => Op::Lvlx128,
            1091 => Op::Lvrx128,
            1283 => Op::Stvlx128,
            1347 => Op::Stvrx128,
            1539 => Op::Lvlxl128,
            1603 => Op::Lvrxl128,
            1795 => Op::Stvlxl128,
            1859 => Op::Stvrxl128,
            _ => return None,
        };
        return mk(op, false);
    }
    let x = w & 0x7FF;
    let vcmp = match x & 0x3FF {
        6 => Some(Op::Vcmpequb),
        70 => Some(Op::Vcmpequh),
        134 => Some(Op::Vcmpequw),
        198 => Some(Op::Vcmpeqfp),
        454 => Some(Op::Vcmpgefp),
        518 => Some(Op::Vcmpgtub),
        582 => Some(Op::Vcmpgtuh),
        646 => Some(Op::Vcmpgtuw),
        710 => Some(Op::Vcmpgtfp),
        774 => Some(Op::Vcmpgtsb),
        838 => Some(Op::Vcmpgtsh),
        902 => Some(Op::Vcmpgtsw),
        966 => Some(Op::Vcmpbfp),
        _ => None,
    };
    if let Some(op) = vcmp {
        return mk(op, w & 0x400 != 0);
    }
    let op = match x {
        0 => Op::Vaddubm,
        2 => Op::Vmaxub,
        4 => Op::Vrlb,
        8 => Op::Vmuloub,
        10 => Op::Vaddfp,
        12 => Op::Vmrghb,
        14 => Op::Vpkuhum,
        64 => Op::Vadduhm,
        66 => Op::Vmaxuh,
        68 => Op::Vrlh,
        72 => Op::Vmulouh,
        74 => Op::Vsubfp,
        76 => Op::Vmrghh,
        78 => Op::Vpkuwum,
        128 => Op::Vadduwm,
        130 => Op::Vmaxuw,
        132 => Op::Vrlw,
        140 => Op::Vmrghw,
        142 => Op::Vpkuhus,
        206 => Op::Vpkuwus,
        258 => Op::Vmaxsb,
        260 => Op::Vslb,
        264 => Op::Vmulosb,
        266 => Op::Vrefp,
        268 => Op::Vmrglb,
        270 => Op::Vpkshus,
        322 => Op::Vmaxsh,
        324 => Op::Vslh,
        328 => Op::Vmulosh,
        330 => Op::Vrsqrtefp,
        332 => Op::Vmrglh,
        334 => Op::Vpkswus,
        384 => Op::Vaddcuw,
        386 => Op::Vmaxsw,
        388 => Op::Vslw,
        394 => Op::Vexptefp,
        396 => Op::Vmrglw,
        398 => Op::Vpkshss,
        452 => Op::Vsl,
        458 => Op::Vlogefp,
        462 => Op::Vpkswss,
        512 => Op::Vaddubs,
        514 => Op::Vminub,
        516 => Op::Vsrb,
        520 => Op::Vmuleub,
        522 => Op::Vrfin,
        524 => Op::Vspltb,
        526 => Op::Vupkhsb,
        576 => Op::Vadduhs,
        578 => Op::Vminuh,
        580 => Op::Vsrh,
        584 => Op::Vmuleuh,
        586 => Op::Vrfiz,
        588 => Op::Vsplth,
        590 => Op::Vupkhsh,
        640 => Op::Vadduws,
        642 => Op::Vminuw,
        644 => Op::Vsrw,
        650 => Op::Vrfip,
        652 => Op::Vspltw,
        654 => Op::Vupklsb,
        708 => Op::Vsr,
        714 => Op::Vrfim,
        718 => Op::Vupklsh,
        768 => Op::Vaddsbs,
        770 => Op::Vminsb,
        772 => Op::Vsrab,
        776 => Op::Vmulesb,
        778 => Op::Vcfux,
        780 => Op::Vspltisb,
        782 => Op::Vpkpx,
        832 => Op::Vaddshs,
        834 => Op::Vminsh,
        836 => Op::Vsrah,
        840 => Op::Vmulesh,
        842 => Op::Vcfsx,
        844 => Op::Vspltish,
        846 => Op::Vupkhpx,
        896 => Op::Vaddsws,
        898 => Op::Vminsw,
        900 => Op::Vsraw,
        906 => Op::Vctuxs,
        908 => Op::Vspltisw,
        970 => Op::Vctsxs,
        974 => Op::Vupklpx,
        1024 => Op::Vsububm,
        1026 => Op::Vavgub,
        1028 => Op::Vand,
        1034 => Op::Vmaxfp,
        1036 => Op::Vslo,
        1088 => Op::Vsubuhm,
        1090 => Op::Vavguh,
        1092 => Op::Vandc,
        1098 => Op::Vminfp,
        1100 => Op::Vsro,
        1152 => Op::Vsubuwm,
        1154 => Op::Vavguw,
        1156 => Op::Vor,
        1220 => Op::Vxor,
        1282 => Op::Vavgsb,
        1284 => Op::Vnor,
        1346 => Op::Vavgsh,
        1408 => Op::Vsubcuw,
        1410 => Op::Vavgsw,
        1536 => Op::Vsububs,
        1540 => Op::Mfvscr,
        1544 => Op::Vsum4ubs,
        1600 => Op::Vsubuhs,
        1604 => Op::Mtvscr,
        1608 => Op::Vsum4shs,
        1664 => Op::Vsubuws,
        1672 => Op::Vsum2sws,
        1792 => Op::Vsubsbs,
        1800 => Op::Vsum4sbs,
        1856 => Op::Vsubshs,
        1920 => Op::Vsubsws,
        1928 => Op::Vsumsws,
        _ => return None,
    };
    mk(op, false)
}

fn decode5(w: u32) -> Option<Insn> {
    let mk = |op| Some(Insn { op, word: w, rc: false, oe: false });
    if w & 0x210 == 0 {
        return mk(Op::Vperm128);
    }
    let op = match w & 0x3D0 {
        16 => Op::Vaddfp128,
        80 => Op::Vsubfp128,
        144 => Op::Vmulfp128,
        208 => Op::Vmaddfp128,
        272 => Op::Vmaddcfp128,
        336 => Op::Vnmsubfp128,
        400 => Op::Vmsum3fp128,
        464 => Op::Vmsum4fp128,
        512 => Op::Vpkshss128,
        528 => Op::Vand128,
        576 => Op::Vpkshus128,
        592 => Op::Vandc128,
        640 => Op::Vpkswss128,
        656 => Op::Vnor128,
        704 => Op::Vpkswus128,
        720 => Op::Vor128,
        768 => Op::Vpkuhum128,
        784 => Op::Vxor128,
        832 => Op::Vpkuhus128,
        848 => Op::Vsel128,
        896 => Op::Vpkuwum128,
        912 => Op::Vslo128,
        960 => Op::Vpkuwus128,
        976 => Op::Vsro128,
        _ => return None,
    };
    mk(op)
}

fn decode6(w: u32) -> Option<Insn> {
    let mk = |op, rc| Some(Insn { op, word: w, rc, oe: false });
    if w & 0x210 == 0x210 {
        // VX128_3 / VX128_4 / VX128_P.
        if w & 0x20 != 0 {
            let op = match w & 0x7F0 {
                560 => Op::Vcfpsxws128,
                624 => Op::Vcfpuxws128,
                688 => Op::Vcsxwfp128,
                752 => Op::Vcuxwfp128,
                816 => Op::Vrfim128,
                880 => Op::Vrfin128,
                944 => Op::Vrfip128,
                1008 => Op::Vrfiz128,
                1584 => Op::Vrefp128,
                1648 => Op::Vrsqrtefp128,
                1712 => Op::Vexptefp128,
                1776 => Op::Vlogefp128,
                1840 => Op::Vspltw128,
                1904 => Op::Vspltisw128,
                2032 => Op::Vupkd3d128,
                _ => return None,
            };
            return mk(op, false);
        }
        if w & 0x400 == 0 {
            return mk(Op::Vpermwi128, false);
        }
        return match w & 0x730 {
            1552 => mk(Op::Vpkd3d128, false),
            1808 => mk(Op::Vrlimi128, false),
            _ => None,
        };
    }
    // VX128: compares carry their record bit at 0x40.
    let rc = w & 0x40 != 0;
    let op = match w & 0x3D0 {
        0 | 64 => return mk(Op::Vcmpeqfp128, rc),
        128 | 192 => return mk(Op::Vcmpgefp128, rc),
        256 | 320 => return mk(Op::Vcmpgtfp128, rc),
        384 | 448 => return mk(Op::Vcmpbfp128, rc),
        512 | 576 => return mk(Op::Vcmpequw128, rc),
        80 => Op::Vrlw128,
        208 => Op::Vslw128,
        336 => Op::Vsraw128,
        464 => Op::Vsrw128,
        640 => Op::Vmaxfp128,
        704 => Op::Vminfp128,
        768 => Op::Vmrghw128,
        832 => Op::Vmrglw128,
        // The sign-extending unpacks: VA128 = 0 (bytes) or 0x60 (halfwords).
        896 => match w & 0x420 {
            0 => Op::Vupkhsb128,
            0x420 => Op::Vupkhsh128,
            _ => return None,
        },
        960 => match w & 0x420 {
            0 => Op::Vupklsb128,
            0x420 => Op::Vupklsh128,
            _ => return None,
        },
        _ => return None,
    };
    mk(op, false)
}

impl Op {
    /// Unconditional end of straight-line flow? (Conditional forms are
    /// decided by the instruction's BO, see `analyse`.)
    pub fn is_branch(self) -> bool {
        matches!(self, Op::B | Op::Bc | Op::Bclr | Op::Bcctr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basics() {
        // addi r3,r1,16
        let i = decode(0x3861_0010).unwrap();
        assert_eq!(i.op, Op::Addi);
        assert_eq!((i.rd(), i.ra(), i.simm()), (3, 1, 16));
        // std r14,-0x98(r1)
        let i = decode(0xF9C1_FF68).unwrap();
        assert_eq!(i.op, Op::Std);
        assert_eq!((i.rs(), i.ra(), i.ds()), (14, 1, -0x98));
        // blr
        assert_eq!(decode(0x4E80_0020).unwrap().op, Op::Bclr);
        // mflr r12
        let i = decode(0x7D88_02A6).unwrap();
        assert_eq!((i.op, i.spr()), (Op::Mfspr, 8));
        // add. r3,r4,r5
        let i = decode(0x7C64_2A15).unwrap();
        assert_eq!((i.op, i.rc, i.oe), (Op::Add, true, false));
        // addo r3,r4,r5
        let i = decode(0x7C64_2E14).unwrap();
        assert_eq!((i.op, i.rc, i.oe), (Op::Add, false, true));
    }
    #[test]
    fn names_unique() {
        let mut v: Vec<&str> = Op::ALL.iter().map(|o| o.name()).collect();
        v.sort();
        let n = v.len();
        v.dedup();
        assert_eq!(n, v.len());
    }
}
