//! Pipelines from earlier runs, rebuilt at startup (`gpu::cache`).
//!
//! Every new pipeline's key is appended to `user/cache/pipelines.bin`. At
//! startup a worker thread creates the recorded pipelines whose shaders
//! the translation cache holds, through the Vulkan pipeline cache
//! (`vk_pipeline.cache`, saved as pipelines appear), while the game shows
//! its logos. A draw takes a prebuilt pipeline if there is one and
//! otherwise creates it itself, as before.

use super::{PipelineKey, ShaderId, create_graphics_pipeline};
use crate::gpu::cache::{Dec, Enc, RecordFile, dec_options, enc_options};
use crate::gpu::draw::Topology;
use crate::gpu::fx::{HashMap, HashSet};
use crate::gpu::shader::Compiled;
use ash::vk;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MAGIC: [u8; 8] = *b"ITCPIP01";
/// The record layout below; bump when `PipelineKey` changes.
const FORMAT: u64 = 1;

fn enc_key(k: &PipelineKey) -> Option<Vec<u8>> {
    let mut e = Enc::default();
    for id in [k.vs, k.ps] {
        let ShaderId::Xenos(hash, opts) = id else { return None };
        e.u64(hash);
        enc_options(&mut e, &opts);
    }
    e.u8(match k.topology {
        Topology::PointList => 0,
        Topology::LineList => 1,
        Topology::LineStrip => 2,
        Topology::TriangleList => 3,
        Topology::TriangleStrip => 4,
        Topology::RectList => 5,
    });
    for f in k.colors {
        e.u32(f.as_raw() as u32);
    }
    for m in k.masks {
        e.u32(m);
    }
    for b in k.blend {
        e.u32(b);
    }
    e.u32(k.depth.as_raw() as u32).u32(k.samples);
    Some(e.0)
}

fn dec_key(b: &[u8]) -> Option<PipelineKey> {
    let mut d = Dec(b);
    let mut id = || -> Option<ShaderId> { Some(ShaderId::Xenos(d.u64()?, dec_options(&mut d)?)) };
    let (vs, ps) = (id()?, id()?);
    let topology = match d.u8()? {
        0 => Topology::PointList,
        1 => Topology::LineList,
        2 => Topology::LineStrip,
        3 => Topology::TriangleList,
        4 => Topology::TriangleStrip,
        5 => Topology::RectList,
        _ => return None,
    };
    let mut colors = [vk::Format::UNDEFINED; 4];
    for c in &mut colors {
        *c = vk::Format::from_raw(d.u32()? as i32);
    }
    let (mut masks, mut blend) = ([0; 4], [0; 4]);
    for m in &mut masks {
        *m = d.u32()?;
    }
    for b in &mut blend {
        *b = d.u32()?;
    }
    let (depth, samples) = (vk::Format::from_raw(d.u32()? as i32), d.u32()?);
    d.0.is_empty().then_some(PipelineKey { vs, ps, topology, colors, masks, blend, depth, samples })
}

/// `pipelines.bin`: the keys seen in this and earlier runs.
pub(super) struct PipelineFile {
    file: RecordFile,
    seen: HashSet<PipelineKey>,
}

impl PipelineFile {
    /// The file in `dir` and its keys (each once, in first-seen order).
    pub(super) fn open(dir: &Path) -> Option<(PipelineFile, Vec<PipelineKey>)> {
        let path = dir.join("pipelines.bin");
        let (file, records) = RecordFile::open(&path, MAGIC, FORMAT).map_err(|e| tracing::warn!("[cache] {}: {e}", path.display())).ok()?;
        let mut seen = HashSet::default();
        let keys = records.iter().filter_map(|r| dec_key(r)).filter(|k| seen.insert(*k)).collect();
        Some((PipelineFile { file, seen }, keys))
    }

    /// Records `key` if it's new and made of guest shaders.
    pub(super) fn record(&mut self, key: &PipelineKey) {
        if let Some(b) = enc_key(key)
            && self.seen.insert(*key)
        {
            self.file.append(&b);
        }
    }
}

fn cache_path(dir: &Path) -> PathBuf {
    dir.join("vk_pipeline.cache")
}

/// A Vulkan pipeline cache with the data saved in `dir` (the driver checks
/// it belongs to this device and driver; data it refuses starts empty).
pub(super) fn load_pipeline_cache(device: &ash::Device, dir: Option<&Path>) -> vk::PipelineCache {
    let data = dir.and_then(|d| std::fs::read(cache_path(d)).ok()).unwrap_or_default();
    let create = |data: &[u8]| unsafe { device.create_pipeline_cache(&vk::PipelineCacheCreateInfo::default().initial_data(data), None) };
    match create(&data) {
        Ok(c) => {
            if !data.is_empty() {
                tracing::info!("[cache] Vulkan pipeline cache: {} KiB loaded", data.len() / 1024);
            }
            c
        }
        Err(e) => {
            tracing::warn!("[cache] Vulkan pipeline cache refused ({e}), starting empty");
            create(&[]).unwrap_or(vk::PipelineCache::null())
        }
    }
}

/// Writes the cache's data to `dir` (a temporary file, then renamed: a run
/// killed mid-write leaves the old file).
pub(super) fn save_pipeline_cache(device: &ash::Device, cache: vk::PipelineCache, dir: &Path) {
    if cache == vk::PipelineCache::null() {
        return;
    }
    let data = match unsafe { device.get_pipeline_cache_data(cache) } {
        Ok(d) => d,
        Err(e) => return tracing::warn!("[cache] Vulkan pipeline cache data: {e}"),
    };
    let path = cache_path(dir);
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    if let Err(e) = std::fs::write(&tmp, &data).and_then(|_| std::fs::rename(&tmp, &path)) {
        tracing::warn!("[cache] {}: {e}", path.display());
    } else {
        tracing::debug!("[cache] Vulkan pipeline cache: {} KiB saved", data.len() / 1024);
    }
}

/// One recorded pipeline and its shaders' translations.
pub(super) struct Job {
    pub key: PipelineKey,
    pub vs: Arc<Compiled>,
    pub ps: Arc<Compiled>,
}

/// The startup worker and the pipelines it made that no draw took yet.
pub(super) struct Prebuild {
    built: Arc<Mutex<HashMap<PipelineKey, vk::Pipeline>>>,
    stop: Arc<AtomicBool>,
    /// Set when the worker finishes (the pipeline cache then has new data).
    pub finished: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Prebuild {
    pub(super) fn start(
        device: ash::Device,
        layout: vk::PipelineLayout,
        gs: vk::ShaderModule,
        cache: vk::PipelineCache,
        libraries: Option<Arc<super::library::Libraries>>,
        jobs: Vec<Job>,
    ) -> Prebuild {
        let built = Arc::new(Mutex::new(HashMap::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let (b, s, f) = (built.clone(), stop.clone(), finished.clone());
        let thread = std::thread::Builder::new()
            .name("itc-prebuild".into())
            .spawn(move || {
                let t = std::time::Instant::now();
                let (n, mut made) = (jobs.len(), 0);
                for j in jobs {
                    if s.load(Ordering::Relaxed) {
                        break;
                    }
                    let r = (|| unsafe {
                        let module = |c: &Compiled| device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&c.spirv), None);
                        let vs = module(&j.vs)?;
                        let ps = module(&j.ps).inspect_err(|_| device.destroy_shader_module(vs, None))?;
                        let p = match &libraries {
                            Some(l) => l.link(&j.key, vs, ps, super::library::optimise()),
                            None => create_graphics_pipeline(&device, layout, gs, cache, &j.key, vs, ps),
                        };
                        device.destroy_shader_module(vs, None);
                        device.destroy_shader_module(ps, None);
                        p.map_err(|e| anyhow::anyhow!("{e:#}"))
                    })();
                    match r {
                        Ok(p) => {
                            b.lock().unwrap().insert(j.key, p);
                            made += 1;
                        }
                        Err(e) => tracing::warn!("[cache] prebuilding {:?}: {e:#}", j.key),
                    }
                }
                tracing::info!("[cache] prebuilt {made} of {n} recorded pipelines in {:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
                f.store(true, Ordering::Release);
            })
            .ok();
        Prebuild { built, stop, finished, thread }
    }

    /// The prebuilt pipeline for `key`, handed over (None: not built, or
    /// not yet).
    pub(super) fn take(&self, key: &PipelineKey) -> Option<vk::Pipeline> {
        self.built.lock().unwrap().remove(key)
    }

    /// Stops the worker and destroys the pipelines nobody took.
    pub(super) fn finish(&mut self, device: &ash::Device) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        for (_, p) in self.built.lock().unwrap().drain() {
            unsafe { device.destroy_pipeline(p, None) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_and_dedup() {
        let opts = xenos::Options { interpolator_count: 4, ps_param_gen: None, ps_dropped_outputs: 1, vs_point_sprite: true, ps_point_coord: false };
        let key = PipelineKey {
            vs: ShaderId::Xenos(0x1234, opts),
            ps: ShaderId::Xenos(0xABCD, xenos::Options { ps_param_gen: Some(2), ..opts }),
            topology: Topology::RectList,
            colors: [vk::Format::B8G8R8A8_UNORM, vk::Format::R16G16_SFLOAT, vk::Format::UNDEFINED, vk::Format::UNDEFINED],
            masks: [0xF, 0x3, 0, 0],
            blend: [0x0001_0706, 0x0001_0001, 0, 0],
            depth: vk::Format::D24_UNORM_S8_UINT,
            samples: 4,
        };
        assert_eq!(dec_key(&enc_key(&key).unwrap()), Some(key));
        assert!(enc_key(&PipelineKey { vs: ShaderId::Test, ..key }).is_none());

        let d = std::env::temp_dir().join(format!("itc-pipelines-test-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        {
            let (mut f, keys) = PipelineFile::open(&d).unwrap();
            assert!(keys.is_empty());
            f.record(&key);
            f.record(&key);
            f.record(&PipelineKey { samples: 1, ..key });
        }
        let (_, keys) = PipelineFile::open(&d).unwrap();
        assert_eq!(keys, vec![key, PipelineKey { samples: 1, ..key }]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
