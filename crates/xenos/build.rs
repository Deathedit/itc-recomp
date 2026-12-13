//! `VERSION`: a hash of the translator's sources and the lockfile (naga's
//! version), so caches of translated shaders go stale on any change.

use std::path::Path;

fn add(h: &mut u64, bytes: &[u8]) {
    for b in bytes {
        *h ^= *b as u64;
        *h = h.wrapping_mul(0x100_0000_01b3);
    }
}

fn walk(dir: &Path, files: &mut Vec<std::path::PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            walk(&p, files);
        } else if p.extension().is_some_and(|x| x == "rs") {
            files.push(p);
        }
    }
}

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    walk(&root.join("src"), &mut files);
    files.sort();
    let lock = root.join("../../Cargo.lock");
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for f in files.iter().chain([&lock]) {
        add(&mut h, f.strip_prefix(root).unwrap_or(f).to_string_lossy().as_bytes());
        add(&mut h, &std::fs::read(f).unwrap_or_default());
        println!("cargo:rerun-if-changed={}", f.display());
    }
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rustc-env=XENOS_VERSION={h:016x}");
}
