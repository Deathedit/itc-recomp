//! Shader microcode captured from IM_LOAD / IM_LOAD_IMMEDIATE, keyed by a
//! hash; `ITC_DUMP_SHADERS=dir` writes each unique one; the translation
//! cache in front of `xenos::translate`.

use super::fx::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

#[derive(Debug)]
pub struct Microcode {
    pub hash: u64,
    pub stage: xenos::Stage,
    /// Host-order dwords.
    pub words: Vec<u32>,
}

/// FNV-1a 64 over the dwords (stable across runs: dump file names).
pub fn hash_words(words: &[u32]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for w in words {
        for b in w.to_le_bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    h
}

/// The bound vertex and pixel shaders and every unique microcode seen.
///
/// Microcode lives for the whole run (every unique one is kept), so it's
/// leaked and bound by plain reference: binding is a pointer store, not a
/// reference count (a locked add and sub per IM_LOAD, which waited for the
/// CP's earlier writes to write-combined memory: ~5% of the CP).
#[derive(Default)]
pub struct ShaderState {
    pub vs: Option<&'static Microcode>,
    pub ps: Option<&'static Microcode>,
    known: HashMap<(u64, bool), &'static Microcode>,
    /// IM_LOAD sources by (guest address, dwords, pixel): the bytes last
    /// loaded from there and their microcode. A load whose bytes match
    /// skips the copy and the hash.
    by_source: HashMap<(u32, u32, bool), Source>,
    /// Inline loads by a quick hash of the words (`load_words`): a match
    /// whose words are equal skips the copy and the FNV hash.
    by_quick: HashMap<(u64, bool), &'static Microcode>,
    pub loads: u64,
}

/// An IM_LOAD source's last bytes and microcode. With the page watch, its
/// pages are closed once its bytes are read (`watch`, as for textures): a
/// load with nothing written there since needs no byte compare.
struct Source {
    bytes: Vec<u8>,
    microcode: &'static Microcode,
    /// The watch generation the bytes were read at; 0 unwatched.
    watched: u32,
    /// Writes found that left the bytes as they were, in a row: after a
    /// few, the source is compared every time instead (no protect calls).
    same_writes: u8,
}

/// A fast hash of the dwords, for `ShaderState::by_quick` (checked against
/// the words, so collisions only cost the slow path).
fn quick_hash(words: &[u32]) -> u64 {
    let mut h = words.len() as u64;
    for c in words.chunks(2) {
        let v = c[0] as u64 | (c.get(1).copied().unwrap_or(0) as u64) << 32;
        h = (h.rotate_left(5) ^ v).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    h
}

fn dump_dir() -> Option<&'static PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = PathBuf::from(std::env::var_os("ITC_DUMP_SHADERS")?);
        std::fs::create_dir_all(&d).ok()?;
        Some(d)
    })
    .as_ref()
}

impl ShaderState {
    /// A load for shader type `ty` (0 vertex, 1 pixel).
    pub fn load(&mut self, ty: u32, words: Vec<u32>) {
        self.loads += 1;
        let pixel = ty & 3 == 1;
        let hash = hash_words(&words);
        let m = self
            .known
            .entry((hash, pixel))
            .or_insert_with(|| {
                let stage = if pixel { xenos::Stage::Pixel } else { xenos::Stage::Vertex };
                if let Some(dir) = dump_dir() {
                    let path = dir.join(format!("{}_{hash:016x}.bin", if pixel { "ps" } else { "vs" }));
                    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
                    if let Err(e) = std::fs::write(&path, bytes) {
                        tracing::warn!("[gpu] {}: {e}", path.display());
                    }
                }
                tracing::debug!("[gpu] new {} shader {hash:016x}, {} dwords", if pixel { "pixel" } else { "vertex" }, words.len());
                &*Box::leak(Box::new(Microcode { hash, stage, words }))
            });
        let m = *m;
        if pixel {
            self.ps = Some(m);
        } else {
            self.vs = Some(m);
        }
    }

    /// An IM_LOAD_IMMEDIATE's dwords (host order).
    pub fn load_words(&mut self, ty: u32, words: &[u32]) {
        let pixel = ty & 3 == 1;
        let q = quick_hash(words);
        if let Some(m) = self.by_quick.get(&(q, pixel))
            && m.words == words
        {
            self.loads += 1;
            let m = *m;
            if pixel {
                self.ps = Some(m);
            } else {
                self.vs = Some(m);
            }
            return;
        }
        self.load(ty, words.to_vec());
        let m = if pixel { self.ps } else { self.vs }.unwrap();
        self.by_quick.insert((q, pixel), m);
    }

    /// An IM_LOAD of `size` dwords at guest address `src`, physical
    /// `physical` (big-endian).
    pub fn load_from_memory(&mut self, ty: u32, src: u32, physical: u32, size: u32) {
        let pixel = ty & 3 == 1;
        let (start, end) = (physical & 0x1FFF_FFFF, (physical & 0x1FFF_FFFF) + size * 4);
        let bytes = unsafe { crate::memory::slice(src, size as usize * 4) };
        if let Some(s) = self.by_source.get_mut(&(src, size, pixel)) {
            let same = if s.watched != 0 && !super::watch::written_since(start, end, s.watched) {
                true
            } else if s.watched != 0 && s.same_writes < 3 {
                // Written since: close the pages again before comparing.
                let g = super::watch::snapshot();
                super::watch::protect(start, end);
                let same = s.bytes.as_slice() == bytes;
                s.watched = g;
                s.same_writes = if same { s.same_writes + 1 } else { 0 };
                same
            } else {
                s.watched = 0;
                s.bytes.as_slice() == bytes
            };
            if same {
                self.loads += 1;
                let m = s.microcode;
                if pixel {
                    self.ps = Some(m);
                } else {
                    self.vs = Some(m);
                }
                return;
            }
        }
        let watched = if super::watch::enabled() && size > 0 {
            let g = super::watch::snapshot();
            super::watch::protect(start, end);
            g
        } else {
            0
        };
        let words = bytes.chunks_exact(4).map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect();
        self.load(ty, words);
        let m = if pixel { self.ps } else { self.vs }.unwrap();
        self.by_source.insert((src, size, pixel), Source { bytes: bytes.to_vec(), microcode: m, watched, same_writes: 0 });
    }

    pub fn unique(&self) -> usize {
        self.known.len()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct ShaderKey {
    pub hash: u64,
    pub stage: xenos::Stage,
    pub opts: xenos::Options,
}

pub struct Compiled {
    pub spirv: Vec<u32>,
    pub info: xenos::ShaderInfo,
}

/// `xenos::translate` results; failures are logged once and remembered.
/// With a `user/cache` (`gpu::cache`), translations from earlier runs are
/// loaded at startup and new ones appended.
#[derive(Default)]
pub struct TranslationCache {
    done: HashMap<ShaderKey, Option<Arc<Compiled>>>,
    failed_logged: HashSet<u64>,
    disk: Option<super::cache::ShaderFile>,
    pub translated: u64,
    pub failed: u64,
    /// Translations loaded from the disk cache.
    pub loaded: u64,
    /// `ITC_SHADER_CACHE=verify`: loaded translations not yet checked
    /// against a fresh one.
    unverified: Option<HashSet<ShaderKey>>,
}

impl TranslationCache {
    /// With the disk cache in `dir` (`gpu::cache::dir`), if any.
    pub fn new(dir: Option<&std::path::Path>) -> TranslationCache {
        let mut c = TranslationCache::default();
        if let Some((file, shaders)) = dir.and_then(super::cache::ShaderFile::open) {
            c.loaded = shaders.len() as u64;
            if std::env::var("ITC_SHADER_CACHE").is_ok_and(|v| v == "verify") {
                c.unverified = Some(shaders.iter().map(|(k, _)| *k).collect());
            }
            c.done.extend(shaders.into_iter().map(|(k, v)| (k, Some(v))));
            c.disk = Some(file);
        }
        c
    }

    /// A translation already made (this run or loaded), without translating.
    pub fn cached(&self, key: &ShaderKey) -> Option<Arc<Compiled>> {
        self.done.get(key).cloned().flatten()
    }

    /// A translation made elsewhere (the shader pack's workers), kept and
    /// written to the disk cache unless one is already here.
    pub fn insert(&mut self, key: ShaderKey, c: Arc<Compiled>) {
        if let std::collections::hash_map::Entry::Vacant(e) = self.done.entry(key) {
            if let Some(f) = self.disk.as_mut() {
                f.append(&key, &c);
            }
            self.translated += 1;
            e.insert(Some(c));
        }
    }

    pub fn get(&mut self, m: &Microcode, opts: xenos::Options) -> Option<Arc<Compiled>> {
        let key = ShaderKey { hash: m.hash, stage: m.stage, opts };
        if let Some(r) = self.done.get(&key) {
            if let Some(u) = self.unverified.as_mut()
                && u.remove(&key)
            {
                let fresh = xenos::translate(&m.words, m.stage, &opts).ok();
                let same = fresh.as_ref().zip(r.as_ref()).is_some_and(|(f, c)| f.spirv == c.spirv && format!("{:?}", f.info) == format!("{:?}", c.info));
                if same {
                    tracing::info!("[cache] verified {:?} shader {:016x}", m.stage, m.hash);
                } else {
                    tracing::warn!("[cache] {:?} shader {:016x}: cached translation differs from a fresh one", m.stage, m.hash);
                }
            }
            return r.clone();
        }
        let t0 = std::time::Instant::now();
        let r = match xenos::translate(&m.words, m.stage, &opts) {
            Ok(t) => {
                self.translated += 1;
                tracing::debug!("[gpu] {:?} shader {:016x} translated: {:.2} ms", m.stage, m.hash, t0.elapsed().as_secs_f64() * 1000.0);
                if !t.info.notes.is_empty() {
                    tracing::info!("[gpu] {:?} shader {:016x}: {}", m.stage, m.hash, t.info.notes.join("; "));
                }
                if let Some(dir) = dump_dir() {
                    let tag = if m.stage == xenos::Stage::Pixel { "ps" } else { "vs" };
                    let _ = std::fs::write(dir.join(format!("{tag}_{:016x}.wgsl", m.hash)), &t.wgsl);
                }
                let c = Compiled { spirv: t.spirv, info: t.info };
                if let Some(f) = self.disk.as_mut() {
                    f.append(&key, &c);
                }
                Some(Arc::new(c))
            }
            Err(e) => {
                self.failed += 1;
                if self.failed_logged.insert(m.hash) {
                    tracing::warn!("[gpu] {:?} shader {:016x}: translation failed: {e:#}", m.stage, m.hash);
                }
                None
            }
        };
        self.done.insert(key, r.clone());
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_dedups_by_hash() {
        let mut s = ShaderState::default();
        s.load(0, vec![1, 2, 3]);
        s.load(1, vec![1, 2, 3]);
        s.load(0, vec![1, 2, 3]);
        assert_eq!(s.unique(), 2);
        assert_eq!(s.vs.as_ref().unwrap().stage, xenos::Stage::Vertex);
        assert_eq!(s.ps.as_ref().unwrap().stage, xenos::Stage::Pixel);
        assert_eq!(s.vs.as_ref().unwrap().hash, hash_words(&[1, 2, 3]));
        assert_ne!(hash_words(&[1, 2, 3]), hash_words(&[1, 2, 4]));
    }
}
