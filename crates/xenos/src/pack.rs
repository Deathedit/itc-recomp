//! Shader packs: the game's own shader microcode, harvested from its data
//! by `itc-shaderpack` (the user dir's `shaders.pack`), with the options the
//! runtime would translate each with. Microcode rather than translations,
//! so a pack outlives translator changes: the runtime translates it in the
//! background at startup.
//!
//! Layout: the magic, a u32 count, then per shader the stage (u8: 0
//! vertex, 1 pixel), the options (interpolator count, param gen or 0xFF,
//! dropped outputs, point sprite, point coord: u8 each), a u32 dword count
//! and the dwords (host order). Integers little-endian.

use crate::{Options, Stage};
use anyhow::{Result, bail, ensure};

pub const MAGIC: [u8; 8] = *b"ITCPAK01";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackShader {
    pub stage: Stage,
    pub opts: Options,
    pub words: Vec<u32>,
}

pub fn encode(shaders: &[PackShader]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.extend_from_slice(&(shaders.len() as u32).to_le_bytes());
    for s in shaders {
        let o = &s.opts;
        out.push(match s.stage {
            Stage::Vertex => 0,
            Stage::Pixel => 1,
        });
        out.extend_from_slice(&[o.interpolator_count, o.ps_param_gen.unwrap_or(0xFF), o.ps_dropped_outputs, o.vs_point_sprite as u8, o.ps_point_coord as u8]);
        out.extend_from_slice(&(s.words.len() as u32).to_le_bytes());
        for w in &s.words {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }
    out
}

pub fn decode(data: &[u8]) -> Result<Vec<PackShader>> {
    ensure!(data.starts_with(&MAGIC), "not a shader pack (magic)");
    let mut at = MAGIC.len();
    let mut take = |n: usize| -> Result<&[u8]> {
        let Some(b) = data.get(at..at + n) else { bail!("shader pack truncated at {at:#x}") };
        at += n;
        Ok(b)
    };
    let u32le = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap());
    let count = u32le(take(4)?) as usize;
    let mut shaders = Vec::with_capacity(count.min(1 << 16));
    for _ in 0..count {
        let h = take(10)?;
        let stage = match h[0] {
            0 => Stage::Vertex,
            1 => Stage::Pixel,
            s => bail!("shader pack: stage {s}"),
        };
        let opts = Options {
            interpolator_count: h[1],
            ps_param_gen: Some(h[2]).filter(|&v| v != 0xFF),
            ps_dropped_outputs: h[3],
            vs_point_sprite: h[4] != 0,
            ps_point_coord: h[5] != 0,
        };
        let n = u32le(&h[6..10]) as usize;
        let words = take(n * 4)?.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
        shaders.push(PackShader { stage, opts, words });
    }
    ensure!(at == data.len(), "shader pack has {} bytes after its last shader", data.len() - at);
    Ok(shaders)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let shaders = vec![
            PackShader { stage: Stage::Vertex, opts: Options { interpolator_count: 4, ..Default::default() }, words: vec![1, 2, 3] },
            PackShader {
                stage: Stage::Pixel,
                opts: Options { interpolator_count: 2, ps_param_gen: Some(1), ps_dropped_outputs: 1, vs_point_sprite: false, ps_point_coord: true },
                words: vec![0xDEAD_BEEF],
            },
        ];
        let bytes = encode(&shaders);
        assert_eq!(decode(&bytes).unwrap(), shaders);
        assert!(decode(&bytes[..bytes.len() - 1]).is_err());
        assert!(decode(b"ITCPAK00\0\0\0\0").is_err());
    }
}
