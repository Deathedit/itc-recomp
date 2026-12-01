//! D3DX shader containers (`.xvu` / `.xpu`), parsed only to extract the
//! microcode for tests and `xenos-dis`. The translator itself takes raw
//! microcode.
//!
//! Layout (XenosRecomp `shader.h`): a big-endian header `flags, virtualSize,
//! physicalSize, ...`; the virtual part (constant table, shader description)
//! comes first, then the physical part. Newer containers (flags
//! 0x102A11xx) point at the microcode with `shaderOffset` →
//! `physicalOffset/size`; the XDK 2.0 ones in Import Tuner Challenge
//! (0x102A0Exx) hold just the microcode in the physical part.

use crate::Stage;
use crate::ucode::{self, Instr};
use anyhow::{Result, bail};

pub struct Container {
    pub stage: Stage,
    /// Host-order microcode dwords.
    pub ucode: Vec<u32>,
}

fn be32(d: &[u8], o: usize) -> Result<u32> {
    match d.get(o..o + 4) {
        Some(b) => Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]])),
        None => bail!("container truncated at {o:#x}"),
    }
}

pub fn is_container(data: &[u8]) -> bool {
    data.len() >= 0x24 && (be32(data, 0).unwrap_or(0) & 0xFFFF_0000) == 0x102A_0000
}

pub fn parse(data: &[u8]) -> Result<Container> {
    if !is_container(data) {
        bail!("not a D3DX shader container");
    }
    let flags = be32(data, 0)?;
    let stage = if flags & 1 != 0 {
        Stage::Vertex
    } else {
        Stage::Pixel
    };
    let virt = be32(data, 4)? as usize;
    let phys = be32(data, 8)? as usize;
    let (start, size) = if flags & 0xFFFF_FF00 == 0x102A_1100 {
        let so = be32(data, 0x18)? as usize;
        let po = be32(data, so)? as usize;
        let sz = be32(data, so + 4)? as usize;
        (virt + po, sz)
    } else {
        (virt, phys)
    };
    let Some(bytes) = data.get(start..start + size) else {
        bail!(
            "microcode {start:#x}+{size:#x} past the end ({:#x})",
            data.len()
        );
    };
    let ucode = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_be_bytes(*b))
        .collect();
    Ok(Container { stage, ucode })
}

/// Raw dumps (`ITC_DUMP_SHADERS`): little-endian host dwords.
pub fn raw_dwords(data: &[u8]) -> Vec<u32> {
    data.as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b))
        .collect()
}

/// Pixel shaders: the interpolator count a draw would have, guessed from
/// the microcode (the highest temporary read before any write, plus one).
/// For tests; the runtime takes it from SQ_PROGRAM_CNTL.
pub fn guess_ps_inputs(ucode: &[u32]) -> u8 {
    let mut written = [false; 64];
    let mut inputs = 0u8;
    let mut read = |r: u32, written: &[bool; 64]| {
        let r = (r & 63) as usize;
        if !written[r] && r < 16 {
            inputs = inputs.max(r as u8 + 1);
        }
    };
    for cf in ucode::decode_cf(ucode) {
        if !cf.op().is_exec() {
            continue;
        }
        for (_, ins, _) in ucode::clause(ucode, &cf) {
            match ins {
                Instr::Fetch(f) => {
                    if !matches!(
                        f.op(),
                        ucode::FetchOp::SetLod
                            | ucode::FetchOp::SetGradientsHorz
                            | ucode::FetchOp::SetGradientsVert
                    ) {
                        read(f.src_reg(), &written);
                        if f.op() != ucode::FetchOp::VertexFetch || !f.dst_relative() {
                            written[f.dst_reg() as usize & 63] = true;
                        }
                    } else {
                        read(f.src_reg(), &written);
                    }
                }
                Instr::Alu(a) => {
                    for i in 1..=3 {
                        if a.src_is_temp(i) {
                            read(a.src_reg(i), &written);
                        }
                    }
                    if !a.export_data() {
                        if a.vector_write_mask() != 0 {
                            written[a.vector_dest() as usize] = true;
                        }
                        if a.scalar_write_mask() != 0 {
                            written[a.scalar_dest() as usize] = true;
                        }
                    }
                }
            }
        }
    }
    inputs
}
