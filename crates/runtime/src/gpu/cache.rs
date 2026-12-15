//! On-disk caches under `user/cache/`: translated shaders (`shaders.bin`),
//! the pipelines seen (`pipelines.bin`, `vk/prebuild.rs`) and the Vulkan
//! pipeline cache (`vk_pipeline.cache`). `ITC_SHADER_CACHE=0` turns them all
//! off.
//!
//! The two `.bin` files are append-only records after a header (magic and a
//! version): `[len u32][fnv64 of payload u64][payload]`, little-endian. A
//! record that doesn't check out ends the file there (a run killed while
//! appending), and a header of another version starts the file again.

use super::shader::{Compiled, ShaderKey};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `user/cache`, created; None when the caches are off or there's no user
/// directory.
pub fn dir() -> Option<PathBuf> {
    if std::env::var("ITC_SHADER_CACHE").is_ok_and(|v| v == "0") {
        return None;
    }
    let user = crate::vfs::user_dir();
    if user.as_os_str().is_empty() {
        return None;
    }
    let d = user.join("cache");
    std::fs::create_dir_all(&d).map_err(|e| tracing::warn!("[cache] {}: {e}", d.display())).ok()?;
    Some(d)
}

pub fn fnv(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

/// An append-only file of records.
pub struct RecordFile {
    path: PathBuf,
    file: File,
}

impl RecordFile {
    /// Opens `path` for appending and returns its valid records; a missing
    /// file or another `magic`/`version` starts a new one.
    pub fn open(path: &Path, magic: [u8; 8], version: u64) -> std::io::Result<(RecordFile, Vec<Vec<u8>>)> {
        let mut header = magic.to_vec();
        header.extend_from_slice(&version.to_le_bytes());
        let data = std::fs::read(path).unwrap_or_default();
        let mut records = Vec::new();
        let mut end = 0;
        if data.starts_with(&header) {
            let mut at = header.len();
            end = at;
            while at + 12 <= data.len() {
                let len = u32::from_le_bytes(data[at..at + 4].try_into().unwrap()) as usize;
                let sum = u64::from_le_bytes(data[at + 4..at + 12].try_into().unwrap());
                let Some(payload) = data.get(at + 12..at + 12 + len) else { break };
                if fnv(payload) != sum {
                    break;
                }
                records.push(payload.to_vec());
                at += 12 + len;
                end = at;
            }
        }
        let file = if end == 0 {
            let mut f = File::create(path)?;
            f.write_all(&header)?;
            f
        } else {
            let f = std::fs::OpenOptions::new().write(true).open(path)?;
            // Drop a torn tail so the next record starts on a boundary.
            if end < data.len() {
                f.set_len(end as u64)?;
            }
            f
        };
        drop(file);
        let file = std::fs::OpenOptions::new().append(true).open(path)?;
        Ok((RecordFile { path: path.to_path_buf(), file }, records))
    }

    /// Appends one record (a single write, so runs sharing the file don't
    /// interleave records).
    pub fn append(&mut self, payload: &[u8]) {
        let mut rec = Vec::with_capacity(payload.len() + 12);
        rec.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        rec.extend_from_slice(&fnv(payload).to_le_bytes());
        rec.extend_from_slice(payload);
        if let Err(e) = self.file.write_all(&rec) {
            tracing::warn!("[cache] {}: {e}", self.path.display());
        }
    }
}

/// Little-endian encoding helpers.
#[derive(Default)]
pub struct Enc(pub Vec<u8>);

impl Enc {
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u32(v.len() as u32);
        self.0.extend_from_slice(v);
        self
    }
}

pub struct Dec<'a>(pub &'a [u8]);

impl Dec<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    pub fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }
    pub fn u32(&mut self) -> Option<u32> {
        self.take(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    pub fn u64(&mut self) -> Option<u64> {
        self.take(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    pub fn bytes(&mut self) -> Option<Vec<u8>> {
        let n = self.u32()? as usize;
        self.take(n).map(|b| b.to_vec())
    }
}

pub fn enc_options(e: &mut Enc, o: &xenos::Options) {
    e.u8(o.interpolator_count)
        .u8(o.ps_param_gen.unwrap_or(0xFF))
        .u8(o.ps_dropped_outputs)
        .u8(o.vs_point_sprite as u8)
        .u8(o.ps_point_coord as u8);
}

pub fn dec_options(d: &mut Dec) -> Option<xenos::Options> {
    Some(xenos::Options {
        interpolator_count: d.u8()?,
        ps_param_gen: Some(d.u8()?).filter(|&v| v != 0xFF),
        ps_dropped_outputs: d.u8()?,
        vs_point_sprite: d.u8()? != 0,
        ps_point_coord: d.u8()? != 0,
    })
}

fn enc_stage(s: xenos::Stage) -> u8 {
    match s {
        xenos::Stage::Vertex => 0,
        xenos::Stage::Pixel => 1,
    }
}

fn enc_shader(key: &ShaderKey, c: &Compiled) -> Vec<u8> {
    let mut e = Enc::default();
    e.u64(key.hash).u8(enc_stage(key.stage));
    enc_options(&mut e, &key.opts);
    let i = &c.info;
    e.bytes(&i.vertex_fetch_constants);
    e.u32(i.textures.len() as u32);
    for t in &i.textures {
        let dim = match t.dim {
            xenos::TextureDim::D1 => 0,
            xenos::TextureDim::D2 => 1,
            xenos::TextureDim::D3 => 2,
            xenos::TextureDim::Cube => 3,
        };
        e.u8(t.slot).u8(dim);
    }
    e.u8(i.color_targets).u8(i.writes_depth as u8).u8(i.uses_kill as u8).u8(i.writes_point_size as u8).u8(i.interpolators);
    e.u32(i.float_constants.map_or(u32::MAX, |(lo, hi)| (lo as u32) << 16 | hi as u32));
    e.u32(i.notes.len() as u32);
    for n in &i.notes {
        e.bytes(n.as_bytes());
    }
    let spirv: Vec<u8> = c.spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
    e.bytes(&spirv);
    e.0
}

fn dec_shader(b: &[u8]) -> Option<(ShaderKey, Compiled)> {
    let mut d = Dec(b);
    let hash = d.u64()?;
    let stage = match d.u8()? {
        0 => xenos::Stage::Vertex,
        1 => xenos::Stage::Pixel,
        _ => return None,
    };
    let opts = dec_options(&mut d)?;
    let vertex_fetch_constants = d.bytes()?;
    let n = d.u32()?;
    let mut textures = Vec::new();
    for _ in 0..n {
        let slot = d.u8()?;
        let dim = match d.u8()? {
            0 => xenos::TextureDim::D1,
            1 => xenos::TextureDim::D2,
            2 => xenos::TextureDim::D3,
            3 => xenos::TextureDim::Cube,
            _ => return None,
        };
        textures.push(xenos::TextureUse { slot, dim });
    }
    let (color_targets, writes_depth, uses_kill, writes_point_size, interpolators) = (d.u8()?, d.u8()? != 0, d.u8()? != 0, d.u8()? != 0, d.u8()?);
    let float_constants = match d.u32()? {
        u32::MAX => None,
        v => Some(((v >> 16) as u16, v as u16)),
    };
    let n = d.u32()?;
    let mut notes = Vec::new();
    for _ in 0..n {
        notes.push(String::from_utf8(d.bytes()?).ok()?);
    }
    let spirv = d.bytes()?;
    if spirv.len() % 4 != 0 || !d.0.is_empty() {
        return None;
    }
    let spirv = spirv.as_chunks::<4>().0.iter().map(|c| u32::from_le_bytes(*c)).collect();
    let info = xenos::ShaderInfo { vertex_fetch_constants, textures, color_targets, writes_depth, uses_kill, writes_point_size, interpolators, float_constants, notes };
    Some((ShaderKey { hash, stage, opts }, Compiled { spirv, info }))
}

const SHADERS_MAGIC: [u8; 8] = *b"ITCSHD02";

/// Translations read from `shaders.bin`.
pub type Loaded = Vec<(ShaderKey, Arc<Compiled>)>;

/// `shaders.bin`: translations by `ShaderKey`, for this `xenos::VERSION`.
pub struct ShaderFile {
    file: RecordFile,
}

impl ShaderFile {
    /// The file in `dir` and the translations it holds.
    pub fn open(dir: &Path) -> Option<(ShaderFile, Loaded)> {
        Self::open_version(dir, xenos::VERSION)
    }

    fn open_version(dir: &Path, version: u64) -> Option<(ShaderFile, Loaded)> {
        let path = dir.join("shaders.bin");
        let (file, records) = RecordFile::open(&path, SHADERS_MAGIC, version).map_err(|e| tracing::warn!("[cache] {}: {e}", path.display())).ok()?;
        let shaders = records.iter().filter_map(|r| dec_shader(r)).map(|(k, c)| (k, Arc::new(c))).collect();
        Some((ShaderFile { file }, shaders))
    }

    pub fn append(&mut self, key: &ShaderKey, c: &Compiled) {
        self.file.append(&enc_shader(key, c));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("itc-cache-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample(hash: u64) -> (ShaderKey, Compiled) {
        let key = ShaderKey {
            hash,
            stage: xenos::Stage::Pixel,
            opts: xenos::Options { interpolator_count: 5, ps_param_gen: Some(3), ps_dropped_outputs: 2, vs_point_sprite: false, ps_point_coord: true },
        };
        let info = xenos::ShaderInfo {
            vertex_fetch_constants: vec![1, 95],
            textures: vec![xenos::TextureUse { slot: 7, dim: xenos::TextureDim::Cube }],
            color_targets: 3,
            writes_depth: true,
            uses_kill: false,
            writes_point_size: true,
            interpolators: 4,
            float_constants: Some((256, 300)),
            notes: vec!["memexport".into()],
        };
        (key, Compiled { spirv: vec![0x0723_0203, 1, 2, hash as u32], info })
    }

    #[test]
    fn shaders_round_trip_and_torn_tail() {
        let d = tmp("rt");
        {
            let (mut f, got) = ShaderFile::open_version(&d, 1).unwrap();
            assert!(got.is_empty());
            for h in 1..=3 {
                let (k, c) = sample(h);
                f.append(&k, &c);
            }
        }
        let (_, got) = ShaderFile::open_version(&d, 1).unwrap();
        assert_eq!(got.len(), 3);
        let (k, c) = sample(2);
        let (gk, gc) = &got[1];
        assert_eq!(*gk, k);
        assert_eq!(gc.spirv, c.spirv);
        assert_eq!(format!("{:?}", gc.info), format!("{:?}", c.info));

        // A run killed mid-record: the good records load, the tail goes.
        let path = d.join("shaders.bin");
        let len = std::fs::metadata(&path).unwrap().len();
        std::fs::OpenOptions::new().write(true).open(&path).unwrap().set_len(len - 5).unwrap();
        {
            let (mut f, got) = ShaderFile::open_version(&d, 1).unwrap();
            assert_eq!(got.len(), 2);
            let (k, c) = sample(9);
            f.append(&k, &c);
        }
        let (_, got) = ShaderFile::open_version(&d, 1).unwrap();
        assert_eq!(got.iter().map(|(k, _)| k.hash).collect::<Vec<_>>(), vec![1, 2, 9]);

        // Another translator version starts over.
        let (_, got) = ShaderFile::open_version(&d, 2).unwrap();
        assert!(got.is_empty());
        let (_, got) = ShaderFile::open_version(&d, 1).unwrap();
        assert!(got.is_empty());
        let _ = std::fs::remove_dir_all(&d);
    }
}
