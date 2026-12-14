//! itc-shaderpack: harvests the game's shader microcode for first-run
//! prebuilding (`xenos::pack`).
//!
//! Usage: `itc-shaderpack <game dir> [user dir = user] [--explore]`.
//! Packs into `generated/shaders.pack`, then moves it to the user dir's
//! `shaders.pack`, where the game loads it from. Reads the D3DX containers in `DATA/SHADERS` and those
//! inside the UCL streams of `DATA/BUILD/TXR/BUILD*.DAT`, keeps each unique
//! microcode once, and gives each pixel shader the interpolator counts of
//! the vertex shaders it is paired with (see `pairs`): SQ_PROGRAM_CNTL's
//! count is the vertex shader's exports, at least 1.

mod ucl;

use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use xenos::Stage;
use xenos::pack::PackShader;

/// One container found in the data, in file/stream order.
struct Found {
    /// Where: the file, and the stream offset in it (0 for a loose file).
    source: usize,
    stream: usize,
    offset: usize,
    stage: Stage,
    words: Vec<u32>,
}

/// D3DX containers in `data`, at 4-byte steps: the XDK 2.0 header
/// (0x102A0E00 pixel, 0x102A0E01 vertex), then sizes that fit.
fn containers(data: &[u8], source: usize, stream: usize, out: &mut Vec<Found>) {
    let mut at = 0;
    while at + 0x24 <= data.len() {
        let flags = u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
        if flags & !1 == 0x102A_0E00 {
            let virt = u32::from_be_bytes(data[at + 4..at + 8].try_into().unwrap()) as usize;
            let phys = u32::from_be_bytes(data[at + 8..at + 12].try_into().unwrap()) as usize;
            if (0x24..0x10000).contains(&virt) && (1..0x10000).contains(&phys) && phys.is_multiple_of(4) && at + virt + phys <= data.len()
                && let Ok(c) = xenos::container::parse(&data[at..at + virt + phys])
            {
                out.push(Found { source, stream, offset: at, stage: c.stage, words: c.ucode });
                at += virt + phys;
                at = (at + 3) & !3;
                continue;
            }
        }
        at += 4;
    }
}

/// The UCL streams of an archive (at 2 KiB boundaries), decompressed on
/// every core, with the containers in each.
fn archive(path: &Path, source: usize) -> Result<(usize, Vec<Found>)> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let starts: Vec<usize> = (0..data.len()).step_by(0x800).filter(|&o| data[o..].starts_with(&ucl::MAGIC)).collect();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let chunk = starts.len().div_ceil(threads).max(1);
    let results: Vec<Result<Vec<Found>>> = std::thread::scope(|s| {
        let handles: Vec<_> = starts
            .chunks(chunk)
            .map(|offs| {
                let data = &data;
                s.spawn(move || -> Result<Vec<Found>> {
                    let mut found = Vec::new();
                    for &o in offs {
                        let (bytes, _) = ucl::stream(&data[o..]).with_context(|| format!("{} stream at {o:#x}", path.display()))?;
                        containers(&bytes, source, o, &mut found);
                    }
                    Ok(found)
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut all = Vec::new();
    for r in results {
        all.extend(r?);
    }
    Ok((starts.len(), all))
}

fn stage_name(s: Stage) -> &'static str {
    match s {
        Stage::Vertex => "VS",
        Stage::Pixel => "PS",
    }
}

/// The interpolators a vertex shader exports (`ShaderInfo::interpolators`).
fn exports(words: &[u32]) -> Option<u8> {
    xenos::translate_wgsl(words, Stage::Vertex, &xenos::Options::default()).ok().map(|w| w.info.interpolators)
}

fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let explore = args.iter().any(|a| a == "--explore");
    args.retain(|a| a != "--explore");
    let Some(game) = args.first().map(PathBuf::from) else { bail!("usage: itc-shaderpack <game dir> [user dir = user] [--explore]") };
    let user = args.get(1).map_or_else(|| PathBuf::from("user"), PathBuf::from);
    let out = PathBuf::from("generated/shaders.pack");
    let t = std::time::Instant::now();

    let mut sources = vec!["DATA/SHADERS".to_string()];
    let mut found = Vec::new();
    let dir = game.join("DATA/SHADERS");
    let mut loose: Vec<_> = std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?.filter_map(|e| e.ok().map(|e| e.path())).collect();
    loose.sort();
    for (i, p) in loose.iter().enumerate() {
        let data = std::fs::read(p)?;
        if let Ok(c) = xenos::container::parse(&data) {
            found.push(Found { source: 0, stream: i, offset: 0, stage: c.stage, words: c.ucode });
        }
    }
    let mut streams = 0;
    for name in ["BUILD.DAT", "BUILD_CRS.DAT"] {
        let path = game.join("DATA/BUILD/TXR").join(name);
        sources.push(name.to_string());
        let (n, f) = archive(&path, sources.len() - 1)?;
        eprintln!("{name}: {n} streams, {} shader containers ({:.1} s)", f.len(), t.elapsed().as_secs_f64());
        streams += n;
        found.extend(f);
    }
    found.sort_by_key(|f| (f.source, f.stream, f.offset));

    if explore {
        let mut shown = 0;
        let mut last = None;
        for f in &found {
            if f.source == 0 {
                continue;
            }
            if last != Some((f.source, f.stream)) {
                shown += 1;
                if shown > 6 {
                    break;
                }
                println!("{} stream {:#x}:", sources[f.source], f.stream);
                last = Some((f.source, f.stream));
            }
            println!("  {:#8x} {} {:4} dwords", f.offset, stage_name(f.stage), f.words.len());
        }
        // Gaps between consecutive containers (layout of pairs).
        let mut gaps: BTreeMap<(&str, &str, usize), usize> = BTreeMap::new();
        for w in found.windows(2) {
            if w[0].source == w[1].source && w[0].stream == w[1].stream {
                *gaps.entry((stage_name(w[0].stage), stage_name(w[1].stage), w[1].offset.min(w[0].offset + 0x100000) - w[0].offset)).or_default() += 1;
            }
        }
        let mut g: Vec<_> = gaps.into_iter().collect();
        g.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
        println!("most common neighbours (first, second, offset step): {:?}", &g[..g.len().min(12)]);
    }

    // Unique microcode, and the vertex shaders each pixel shader follows
    // (`pairs`).
    let mut unique: HashMap<(bool, Vec<u32>), usize> = HashMap::new();
    let mut list: Vec<(Stage, Vec<u32>)> = Vec::new();
    let mut ids = Vec::with_capacity(found.len());
    for f in &found {
        let k = (f.stage == Stage::Pixel, f.words.clone());
        let id = *unique.entry(k).or_insert_with(|| {
            list.push((f.stage, f.words.clone()));
            list.len() - 1
        });
        ids.push(id);
    }
    let pairs = pairs(&found, &ids);
    let exported: HashMap<usize, Option<u8>> = list.iter().enumerate().filter(|(_, (s, _))| *s == Stage::Vertex).map(|(i, (_, w))| (i, exports(w))).collect();
    let mut pack = Vec::new();
    // Unpaired pixel shaders (mostly the loose post-processing ones, drawn
    // with a shared screen vertex shader, few of them in a playthrough):
    // the smallest loose vertex shader count that covers what the pixel
    // shader reads.
    let loose_counts: BTreeSet<u8> =
        found.iter().zip(&ids).filter(|(f, _)| f.source == 0 && f.stage == Stage::Vertex).filter_map(|(_, i)| exported[i]).map(|n| n.max(1)).collect();
    let mut unpaired = 0;
    for (i, (stage, words)) in list.iter().enumerate() {
        match stage {
            Stage::Vertex => {
                let n = exported[&i].unwrap_or(0).max(1);
                pack.push(PackShader { stage: *stage, opts: xenos::Options { interpolator_count: n, ..Default::default() }, words: words.clone() });
            }
            Stage::Pixel => {
                let mut counts: BTreeSet<u8> = pairs.get(&i).into_iter().flatten().filter_map(|v| exported[v]).map(|n| n.max(1)).collect();
                if counts.is_empty() {
                    unpaired += 1;
                    let reads = xenos::container::guess_ps_inputs(words);
                    counts.extend(loose_counts.iter().copied().find(|&n| n >= reads.max(1)));
                }
                for n in counts {
                    pack.push(PackShader { stage: *stage, opts: xenos::Options { interpolator_count: n, ..Default::default() }, words: words.clone() });
                }
            }
        }
    }
    let count = |s: Stage| list.iter().filter(|(t, _)| *t == s).count();
    let entries = |s: Stage| pack.iter().filter(|p| p.stage == s).count();
    println!(
        "{} containers in {} loose files and {streams} streams: {} unique vertex and {} unique pixel shaders; pack: {} vertex, {} pixel entries ({unpaired} pixel shaders without a vertex shader to pair with, given the smallest of the loose vertex shaders' counts {loose_counts:?} covering their reads)",
        found.len(),
        loose.len(),
        count(Stage::Vertex),
        count(Stage::Pixel),
        entries(Stage::Vertex),
        entries(Stage::Pixel)
    );
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d)?;
    }
    let bytes = xenos::pack::encode(&pack);
    std::fs::write(&out, &bytes).with_context(|| format!("writing {}", out.display()))?;
    std::fs::create_dir_all(&user).with_context(|| format!("creating {}", user.display()))?;
    let dest = user.join("shaders.pack");
    move_file(&out, &dest)?;
    println!("wrote {} ({} KiB) in {:.1} s", dest.display(), bytes.len() / 1024, t.elapsed().as_secs_f64());
    Ok(())
}

/// Moves `from` to `to` (a copy and a removal across file systems).
fn move_file(from: &Path, to: &Path) -> Result<()> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    std::fs::copy(from, to).with_context(|| format!("copying {} to {}", from.display(), to.display()))?;
    std::fs::remove_file(from).with_context(|| format!("removing {}", from.display()))?;
    Ok(())
}

/// Unique pixel shader id -> the unique vertex shader ids it is paired
/// with: in the archives a material's vertex shader comes just before its
/// pixel shader, in the same stream or the one before (`--explore`). Loose
/// files aren't paired this way (their names sort pixel shaders first, and
/// most go with a shared screen vertex shader).
fn pairs(found: &[Found], ids: &[usize]) -> HashMap<usize, BTreeSet<usize>> {
    let mut p: HashMap<usize, BTreeSet<usize>> = HashMap::new();
    let mut last_vs = None;
    for (i, f) in found.iter().enumerate() {
        if f.source == 0 {
            continue;
        }
        if i > 0 && found[i - 1].source != f.source {
            last_vs = None;
        }
        match f.stage {
            Stage::Vertex => last_vs = Some(ids[i]),
            Stage::Pixel => {
                if let Some(v) = last_vs.take() {
                    p.entry(ids[i]).or_default().insert(v);
                }
            }
        }
    }
    p
}
