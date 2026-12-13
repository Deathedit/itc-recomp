//! The shader pack (`xenos::pack`, made by `itc-shaderpack`): every shader
//! in the game's data, prepared at startup so a first visit to new content
//! doesn't wait for the driver.
//!
//! A few worker threads take the pack's pixel shaders in turn: each is
//! translated (or taken from the translation cache) and built as fragment
//! shader parts through the shared pipeline libraries (`library.rs`):
//! single-sampled, and 2x and 4x when MSAA is on (the game draws most of
//! its targets multisampled then).
//! A draw then finds it and only links. The pack's vertex shaders are
//! skipped: the game patches every vertex shader's fetches to its vertex
//! declaration at load, so none it draws matches the data. Translations
//! go back to the renderer through `inbox` (`PackBuild::take`, drained
//! before a draw translates), so draws don't
//! translate them again and the disk cache keeps them. Off without
//! pipeline libraries, and with `ITC_SHADER_PACK=0`; the pack is
//! `generated/shaders.pack` or `ITC_SHADER_PACK=path`.

use super::library::Libraries;
use super::ShaderId;
use crate::gpu::shader::{Compiled, ShaderKey, hash_words};
use ash::vk;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// The pack, if there is one and it's on.
pub(super) fn load() -> Option<Vec<xenos::pack::PackShader>> {
    let path = match std::env::var("ITC_SHADER_PACK") {
        Ok(v) if v == "0" => return None,
        Ok(v) => std::path::PathBuf::from(v),
        Err(_) => std::path::PathBuf::from("generated/shaders.pack"),
    };
    let data = std::fs::read(&path).map_err(|e| tracing::info!("[cache] no shader pack ({}: {e}); run itc-shaderpack to prepare every shader at startup", path.display())).ok()?;
    xenos::pack::decode(&data).map_err(|e| tracing::warn!("[cache] {}: {e:#}", path.display())).ok()
}

/// A pack shader's work: its key, and its translation if already cached.
pub(super) struct Item {
    pub key: ShaderKey,
    pub words: Vec<u32>,
    pub cached: Option<Arc<Compiled>>,
}

/// The pack's pixel shaders, keyed (by the runtime's microcode hash).
pub(super) fn items(pack: Vec<xenos::pack::PackShader>, cached: impl Fn(&ShaderKey) -> Option<Arc<Compiled>>) -> Vec<Item> {
    pack.into_iter()
        .filter(|s| s.stage == xenos::Stage::Pixel)
        .map(|s| {
            let key = ShaderKey { hash: hash_words(&s.words), stage: s.stage, opts: s.opts };
            Item { cached: cached(&key), key, words: s.words }
        })
        .collect()
}

/// Translations made by the workers, keyed.
type Inbox = Arc<Mutex<Vec<(ShaderKey, Arc<Compiled>)>>>;

pub(super) struct PackBuild {
    stop: Arc<AtomicBool>,
    /// Translations made by the workers, not yet handed to the renderer.
    inbox: Inbox,
    pub waiting: Arc<AtomicUsize>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl PackBuild {
    pub(super) fn start(device: ash::Device, libraries: Arc<Libraries>, items: Vec<Item>, samples: Vec<u32>) -> PackBuild {
        let stop = Arc::new(AtomicBool::new(false));
        let inbox: Inbox = Arc::default();
        let waiting = Arc::new(AtomicUsize::new(0));
        let items = Arc::new(items);
        let next = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicUsize::new(0));
        let threads_n = std::thread::available_parallelism().map_or(2, |n| (n.get() / 4).clamp(1, 4));
        let t0 = std::time::Instant::now();
        let parts = Arc::new(AtomicUsize::new(0));
        let threads = (0..threads_n)
            .filter_map(|n| {
                let (device, libraries, items, next, done, stop, inbox, waiting, parts, samples) =
                    (device.clone(), libraries.clone(), items.clone(), next.clone(), done.clone(), stop.clone(), inbox.clone(), waiting.clone(), parts.clone(), samples.clone());
                std::thread::Builder::new()
                    .name(format!("itc-pack-{n}"))
                    .spawn(move || {
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if stop.load(Ordering::Relaxed) || i >= items.len() {
                                break;
                            }
                            let it = &items[i];
                            let c = match &it.cached {
                                Some(c) => c.clone(),
                                None => match xenos::translate(&it.words, it.key.stage, &it.key.opts) {
                                    Ok(t) => {
                                        let c = Arc::new(Compiled { spirv: t.spirv, info: t.info });
                                        inbox.lock().unwrap().push((it.key, c.clone()));
                                        waiting.fetch_add(1, Ordering::Release);
                                        c
                                    }
                                    Err(e) => {
                                        tracing::debug!("[cache] pack {:?} shader {:016x}: {e:#}", it.key.stage, it.key.hash);
                                        continue;
                                    }
                                },
                            };
                            let id = ShaderId::Xenos(it.key.hash, it.key.opts);
                            let r = (|| unsafe {
                                let m = device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&c.spirv), None)?;
                                let r = samples.iter().try_for_each(|&s| libraries.fragment(id, s, m).map(|_| ()));
                                device.destroy_shader_module(m, None);
                                r.map_err(|e| anyhow::anyhow!("{e:#}"))
                            })();
                            match r {
                                Ok(()) => {
                                    parts.fetch_add(samples.len(), Ordering::Relaxed);
                                }
                                Err(e) => tracing::warn!("[cache] pack {:?} shader {:016x}: {e:#}", it.key.stage, it.key.hash),
                            }
                            if done.fetch_add(1, Ordering::AcqRel) + 1 == items.len() {
                                tracing::info!(
                                    "[cache] shader pack ready: {} shaders, {} parts built in {:.0} ms",
                                    items.len(),
                                    parts.load(Ordering::Relaxed),
                                    t0.elapsed().as_secs_f64() * 1000.0
                                );
                            }
                        }
                    })
                    .ok()
            })
            .collect();
        PackBuild { stop, inbox, waiting, threads }
    }

    /// Translations made since the last call.
    pub(super) fn take(&self) -> Vec<(ShaderKey, Arc<Compiled>)> {
        if self.waiting.swap(0, Ordering::Acquire) == 0 {
            return Vec::new();
        }
        std::mem::take(&mut *self.inbox.lock().unwrap())
    }

    /// Stops and joins the workers (before the libraries go).
    pub(super) fn finish(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}
