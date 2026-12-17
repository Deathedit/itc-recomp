// The run header's git hash: `git rev-parse --short HEAD` (+ "-dirty"), and
// on Windows the game's icon on itc.exe (build_icon.rs).
use std::process::Command;

#[path = "build_icon.rs"]
mod icon;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn main() {
    let hash = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let dirty = git(&["status", "--porcelain", "--untracked-files=no"]).is_some_and(|s| !s.is_empty());
    println!("cargo:rustc-env=ITC_GIT_HASH={hash}{}", if dirty { "-dirty" } else { "" });
    if let Some(dir) = git(&["rev-parse", "--git-dir"]) {
        println!("cargo:rerun-if-changed={dir}/HEAD");
        println!("cargo:rerun-if-changed={dir}/logs/HEAD");
        println!("cargo:rerun-if-changed={dir}/index");
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=build_icon.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        icon::embed();
        // Guest memory has to be at 0x1_0000_0000 (abi::GUEST_BASE). With
        // high-entropy ASLR, Windows puts the stacks of the threads it starts
        // before main above 4 GiB, and about 1 start in 100 one was in that
        // range (platform::reserve_address_space failed, error 487).
        // Without it those stay below 4 GiB; DLLs are still randomised.
        println!("cargo:rustc-link-arg-bin=itc=/HIGHENTROPYVA:NO");
    }
}
