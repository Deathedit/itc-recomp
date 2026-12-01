//! The game's 78 D3DX shader containers (game/DATA/SHADERS, git-ignored):
//! extract each one's microcode, translate it, validate with naga (part of
//! `translate`) and spirv-val when it is on PATH (the nix shell has it).
//! Prints the pass count and the opcodes seen (`cargo test -p xenos --test
//! corpus -- --nocapture`). Skips when the game isn't there.
//! `XENOS_CORPUS=dir` points it at another directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use xenos::{Options, Stage, container};

fn corpus_dir() -> PathBuf {
    match std::env::var_os("XENOS_CORPUS") {
        Some(d) => PathBuf::from(d),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("../../game/DATA/SHADERS"),
    }
}

fn spirv_val_available() -> bool {
    std::process::Command::new("spirv-val")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn spirv_val(spirv: &[u32], name: &str) -> Result<(), String> {
    let path = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.spv"));
    let bytes: Vec<u8> = spirv.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    let out = std::process::Command::new("spirv-val")
        .args(["--target-env", "vulkan1.1"])
        .arg(&path)
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).into_owned())
    }
}

#[test]
fn corpus_translates_and_validates() {
    let dir = corpus_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("corpus: {} not found, skipped", dir.display());
        return;
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| matches!(p.extension().and_then(|e| e.to_str()), Some("xpu" | "xvu")))
        .collect();
    files.sort();
    let check_val = spirv_val_available();
    let mut pass = 0;
    let mut failures = Vec::new();
    let mut opcodes: BTreeMap<String, usize> = BTreeMap::new();
    let mut notes: BTreeMap<String, usize> = BTreeMap::new();
    let mut words = 0usize;
    let mut switch_cf = 0;
    for path in &files {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let data = std::fs::read(path).unwrap();
        let c = match container::parse(&data) {
            Ok(c) => c,
            Err(e) => {
                failures.push(format!("{name}: container: {e:#}"));
                continue;
            }
        };
        let ext_stage = if name.ends_with(".xvu") {
            Stage::Vertex
        } else {
            Stage::Pixel
        };
        assert_eq!(
            c.stage, ext_stage,
            "{name}: container flags disagree with the extension"
        );
        let opts = Options {
            interpolator_count: if c.stage == Stage::Pixel {
                container::guess_ps_inputs(&c.ucode)
            } else {
                16
            },
            ps_param_gen: None,
            ..Default::default()
        };
        match xenos::translate(&c.ucode, c.stage, &opts) {
            Ok(t) => {
                if check_val && let Err(e) = spirv_val(&t.spirv, &name) {
                    failures.push(format!("{name}: spirv-val: {e}"));
                    continue;
                }
                pass += 1;
                words += t.spirv.len();
                if t.wgsl.contains("switch pc") {
                    switch_cf += 1;
                }
                for n in t.info.notes {
                    *notes.entry(n).or_default() += 1;
                }
                let w = xenos::translate_wgsl(&c.ucode, c.stage, &opts).unwrap();
                for op in w.opcodes {
                    *opcodes.entry(op).or_default() += 1;
                }
            }
            Err(e) => failures.push(format!("{name}: {e:#}")),
        }
    }
    println!(
        "corpus: {pass}/{} translated and validated (naga{}), {switch_cf} with loop/switch control flow, {} SPIR-V words in all",
        files.len(),
        if check_val {
            " + spirv-val"
        } else {
            "; spirv-val not on PATH"
        },
        words
    );
    let mut by_kind: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for op in opcodes.keys() {
        let (k, n) = op.split_once(':').unwrap();
        by_kind.entry(k).or_default().insert(n.to_string());
    }
    for (k, ops) in &by_kind {
        println!(
            "  {k} ({}): {}",
            ops.len(),
            ops.iter().cloned().collect::<Vec<_>>().join(" ")
        );
    }
    for (n, c) in &notes {
        println!("  note x{c}: {n}");
    }
    for f in &failures {
        println!("FAIL {f}");
    }
    assert!(
        failures.is_empty(),
        "{} of {} failed",
        failures.len(),
        files.len()
    );
}
