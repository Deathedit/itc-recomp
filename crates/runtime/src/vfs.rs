//! Guest paths to host paths. game:, d: and \Device\Cdrom0 are the game
//! folder (read-only), looked up through a case-insensitive index made at
//! start; cache: and \Device\Harddisk0\Partition1 are the user folder
//! (writable, matched case-insensitively component by component). Symbolic
//! links (ObCreateSymbolicLink) are applied first; content packages mount
//! their own roots.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

#[derive(Clone, Debug)]
struct Device {
    prefix: String, // lower case, no trailing separator
    root: PathBuf,
    read_only: bool,
    /// Lower-case relative path ("a\\b.txt") -> host path, for read-only roots.
    indexed: bool,
}

#[derive(Default)]
struct Vfs {
    devices: Vec<Device>,
    links: Vec<(String, String)>,
    index: HashMap<String, PathBuf>,
    game: PathBuf,
    user: PathBuf,
}

static VFS: RwLock<Option<Vfs>> = RwLock::new(None);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub host: PathBuf,
    pub read_only: bool,
}

fn normalize(path: &str) -> String {
    let mut p = path.replace('/', "\\");
    if let Some(rest) = p.strip_prefix("\\??\\") {
        p = rest.to_string();
    }
    p
}

fn has_prefix(lower: &str, prefix: &str) -> bool {
    lower.starts_with(prefix)
        && (lower.len() == prefix.len() || lower.as_bytes()[prefix.len()] == b'\\' || prefix.ends_with(':'))
}

fn index_dir(root: &Path, dir: &Path, rel: &str, index: &mut HashMap<String, PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let r = if rel.is_empty() { name.to_lowercase() } else { format!("{rel}\\{}", name.to_lowercase()) };
        let p = e.path();
        if p.is_dir() {
            index_dir(root, &p, &r, index);
        }
        index.insert(r, p);
    }
}

/// Sets up the devices. `game` is indexed now.
pub fn init(game: &Path, user: &Path) {
    let _ = std::fs::create_dir_all(user);
    let mut index = HashMap::new();
    index_dir(game, game, "", &mut index);
    let dev = |p: &str, root: &Path, ro: bool, indexed: bool| Device {
        prefix: p.to_string(),
        root: root.to_path_buf(),
        read_only: ro,
        indexed,
    };
    let mut devices = vec![
        dev("game:", game, true, true),
        dev("d:", game, true, true),
        dev("\\device\\cdrom0", game, true, true),
        dev("cache:", user, false, false),
        dev("\\device\\harddisk0\\partition1", user, false, false),
    ];
    devices.sort_by_key(|d| std::cmp::Reverse(d.prefix.len()));
    tracing::info!("[vfs] game: {} ({} entries indexed), user: {}", game.display(), index.len(), user.display());
    *VFS.write().unwrap() = Some(Vfs { devices, links: Vec::new(), index, game: game.into(), user: user.into() });
}

pub fn user_dir() -> PathBuf {
    VFS.read().unwrap().as_ref().map(|v| v.user.clone()).unwrap_or_default()
}

pub fn game_dir() -> PathBuf {
    VFS.read().unwrap().as_ref().map(|v| v.game.clone()).unwrap_or_default()
}

/// Mounts `name` (e.g. "save:") at `root` (a content package).
pub fn mount(name: &str, root: &Path, read_only: bool) {
    let mut g = VFS.write().unwrap();
    let Some(v) = g.as_mut() else { return };
    let prefix = normalize(name).to_lowercase();
    v.devices.retain(|d| d.prefix != prefix);
    v.devices.push(Device { prefix, root: root.into(), read_only, indexed: false });
    v.devices.sort_by_key(|d| std::cmp::Reverse(d.prefix.len()));
}

pub fn unmount(name: &str) -> bool {
    let mut g = VFS.write().unwrap();
    let Some(v) = g.as_mut() else { return false };
    let prefix = normalize(name).to_lowercase();
    let n = v.devices.len();
    v.devices.retain(|d| d.prefix != prefix);
    v.devices.len() != n
}

pub fn create_link(name: &str, target: &str) {
    let mut g = VFS.write().unwrap();
    let Some(v) = g.as_mut() else { return };
    let key = normalize(name).trim_end_matches('\\').to_lowercase();
    v.links.retain(|l| l.0 != key);
    tracing::info!("[vfs] link {key} -> {target}");
    v.links.push((key, target.to_string()));
}

pub fn delete_link(name: &str) {
    let mut g = VFS.write().unwrap();
    if let Some(v) = g.as_mut() {
        let key = normalize(name).trim_end_matches('\\').to_lowercase();
        v.links.retain(|l| l.0 != key);
    }
}

/// `rel` components under `root`, each matched ignoring case when it
/// doesn't exist as written. A component that matches nothing stays as
/// written, with the rest (a file to be created).
fn match_case(root: &Path, parts: &[&str]) -> PathBuf {
    let mut p = root.to_path_buf();
    let mut missing = false;
    for part in parts {
        if !missing && !p.join(part).exists() {
            let found = std::fs::read_dir(&p).ok().and_then(|rd| {
                rd.flatten().map(|e| e.path()).find(|e| {
                    e.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(part))
                })
            });
            match found {
                Some(f) => {
                    p = f;
                    continue;
                }
                None => missing = true,
            }
        }
        p.push(part);
    }
    p
}

pub fn resolve(guest: &str) -> Option<Resolved> {
    let g = VFS.read().unwrap();
    let v = g.as_ref()?;
    let mut path = normalize(guest);
    for _ in 0..4 {
        let lower = path.to_lowercase();
        let Some((name, target)) = v.links.iter().find(|(n, _)| has_prefix(&lower, n)) else { break };
        path = normalize(target) + &path[name.len()..];
    }
    let lower = path.to_lowercase();
    let dev = v.devices.iter().find(|d| has_prefix(&lower, &d.prefix))?;
    // Components, with "." and ".." applied; escaping the device fails.
    let mut parts: Vec<&str> = Vec::new();
    for c in path[dev.prefix.len()..].split('\\') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    let host = if dev.indexed {
        let key = parts.iter().map(|p| p.to_lowercase()).collect::<Vec<_>>().join("\\");
        if key.is_empty() {
            dev.root.clone()
        } else {
            match v.index.get(&key) {
                Some(p) => p.clone(),
                None => parts.iter().fold(dev.root.clone(), |acc, p| acc.join(p)),
            }
        }
    } else {
        match_case(&dev.root, &parts)
    };
    Some(Resolved { host, read_only: dev.read_only })
}

/// Tests: a game folder (DATA/Cars/Car1.BIN = "x", DATA/Hello.txt) and a
/// user folder (Saves/) in a temporary directory, mounted once.
#[cfg(test)]
pub(crate) fn fixture() -> &'static (PathBuf, PathBuf) {
    static F: std::sync::OnceLock<(PathBuf, PathBuf)> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let base = std::env::temp_dir().join(format!("itc-vfs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let game = base.join("game");
        let user = base.join("user");
        std::fs::create_dir_all(game.join("DATA/Cars")).unwrap();
        std::fs::write(game.join("DATA/Cars/Car1.BIN"), b"x").unwrap();
        std::fs::write(game.join("DATA/Hello.txt"), b"Hello, guest!").unwrap();
        std::fs::create_dir_all(user.join("Saves")).unwrap();
        init(&game, &user);
        (game, user)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where the host ignores case (Windows) a writable path may keep the
    /// guest's spelling: it opens the same file.
    fn assert_same_file(a: &Path, b: &Path) {
        if cfg!(windows) {
            let lower = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
            assert_eq!(lower(a), lower(b));
        } else {
            assert_eq!(a, b);
        }
    }

    #[test]
    fn devices_links_and_case() {
        let (game, user) = fixture().clone();
        let r = resolve("game:\\data\\cars\\car1.bin").unwrap();
        assert_eq!(r.host, game.join("DATA/Cars/Car1.BIN"));
        assert!(r.read_only);
        assert_eq!(resolve("D:/DATA/CARS/CAR1.BIN").unwrap().host, r.host);
        assert_eq!(resolve("\\Device\\Cdrom0\\Data\\Cars\\car1.bin").unwrap().host, r.host);
        assert_eq!(resolve("\\??\\game:\\data\\..\\data\\cars\\car1.bin").unwrap().host, r.host);
        assert!(resolve("game:\\..\\etc").is_none());
        let w = resolve("cache:\\saves\\new.dat").unwrap();
        assert_same_file(&w.host, &user.join("Saves/new.dat"));
        assert!(!w.read_only);
        assert_same_file(&resolve("\\Device\\Harddisk0\\Partition1\\SAVES").unwrap().host, &user.join("Saves"));
        create_link("\\??\\z:", "\\Device\\Cdrom0");
        assert_eq!(resolve("z:\\data\\cars\\CAR1.bin").unwrap().host, r.host);
        delete_link("\\??\\z:");
        assert!(resolve("z:\\data").is_none());
        mount("vfstest:", &user.join("Saves"), false);
        assert_eq!(resolve("vfstest:\\a").unwrap().host, user.join("Saves/a"));
        assert!(unmount("vfstest:"));
        assert!(resolve("nope:\\x").is_none());
    }
}
