//! Files: NtCreateFile and friends over the host file system (crate::vfs).
//! I/O completes before the call returns: the IO_STATUS_BLOCK is filled,
//! the event (if any) signaled and the completion APC (if any) queued to
//! the calling thread, as an asynchronous request that finished at once.
//! Every open is logged to files.log.

use super::dispatch::{self, DObj, DState};
use super::objects::{self, KObject};
use super::status;
use super::thread::{self, Apc};
use crate::imports::ImportList;
use crate::memory::{self, ld32, st8, st32, st64};
use crate::vfs;
use abi::guest_import;
use std::any::Any;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct FileObj {
    pub d: DObj,
    pub guest_path: String,
    pub host: PathBuf,
    pub directory: bool,
    pub read_only: bool,
    state: Mutex<FileState>,
}

struct FileState {
    file: Option<std::fs::File>,
    position: u64,
    delete_on_close: bool,
    entries: Option<(Vec<PathBuf>, usize)>,
}

impl KObject for FileObj {
    fn dobj(&self) -> Option<&DObj> {
        Some(&self.d)
    }
    fn type_name(&self) -> &'static str {
        "file"
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl Drop for FileObj {
    fn drop(&mut self) {
        let st = self.state.get_mut().unwrap();
        st.file.take();
        if st.delete_on_close {
            let _ = if self.directory { std::fs::remove_dir(&self.host) } else { std::fs::remove_file(&self.host) };
        }
    }
}

const FILE_SUPERSEDE: u32 = 0;
const FILE_OPEN: u32 = 1;
const FILE_CREATE: u32 = 2;
const FILE_OPEN_IF: u32 = 3;
const FILE_OVERWRITE: u32 = 4;
const FILE_DIRECTORY_FILE: u32 = 0x1;
const FILE_NON_DIRECTORY_FILE: u32 = 0x40;
const FILE_DELETE_ON_CLOSE: u32 = 0x1000;
const ATTR_READONLY: u32 = 0x01;
const ATTR_DIRECTORY: u32 = 0x10;
const ATTR_NORMAL: u32 = 0x80;
const WRITE_ACCESS: u32 = 0x4000_0000 | 0x1000_0000 | 0x2 | 0x4 | 0x0001_0000;

#[derive(Default, Clone, Copy)]
struct Stat {
    exists: bool,
    directory: bool,
    size: u64,
    attributes: u32,
    write_time: u64,
}

fn filetime(t: std::io::Result<std::time::SystemTime>) -> u64 {
    t.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| 116_444_736_000_000_000 + d.as_nanos() as u64 / 100)
}

fn stat(p: &Path) -> Stat {
    match std::fs::metadata(p) {
        Ok(m) => Stat {
            exists: true,
            directory: m.is_dir(),
            size: if m.is_dir() { 0 } else { m.len() },
            attributes: if m.is_dir() { ATTR_DIRECTORY } else { ATTR_NORMAL }
                | if m.permissions().readonly() { ATTR_READONLY } else { 0 },
            write_time: filetime(m.modified()),
        },
        Err(_) => Stat::default(),
    }
}

/// OBJECT_ATTRIBUTES { RootDirectory, ObjectName (ANSI_STRING*), Attributes }.
fn guest_path(attrs: u32) -> String {
    let root = unsafe { ld32(attrs) };
    let name = memory::read_ansi_string(unsafe { ld32(attrs + 4) });
    if root != 0 && root != 0xFFFF_FFFD {
        if let Some(dir) = objects::get_as::<FileObj>(root) {
            return format!("{}\\{name}", dir.guest_path.trim_end_matches('\\'));
        }
    }
    name
}

fn complete(iosb: u32, s: u32, info: u32) {
    if iosb != 0 {
        unsafe {
            st32(iosb, s);
            st32(iosb + 4, info);
        }
    }
}

fn signal_event(handle: u32) {
    if handle == 0 {
        return;
    }
    if let Some(d) = objects::get(handle) {
        if let Some(d) = d.dobj() {
            let mut g = dispatch::lock();
            d.update(&mut g, |s| {
                if let DState::Event { signaled, .. } = s {
                    *signaled = true
                }
            });
        }
    }
}

/// ApcRoutine(ApcContext, IoStatusBlock, 0) at the thread's next alertable wait.
fn queue_completion(routine: u32, context: u32, iosb: u32) {
    if routine != 0 {
        thread::current().queue_apc(Apc { routine: routine & !1, context, arg1: iosb, arg2: 0 });
    }
}

fn open(handle_ptr: u32, access: u32, attrs: u32, iosb: u32, disposition: u32, options: u32) -> u32 {
    let path = guest_path(attrs);
    let Some(r) = vfs::resolve(&path) else {
        tracing::info!(target: "files", "[file] open {path}: no such device");
        complete(iosb, status::OBJECT_PATH_NOT_FOUND, 0);
        return status::OBJECT_PATH_NOT_FOUND;
    };
    let st = stat(&r.host);
    let want_dir = options & FILE_DIRECTORY_FILE != 0;
    let parent_exists = r.host.parent().is_some_and(|p| p.is_dir());
    let mut s = status::SUCCESS;
    let mut info = 1; // FILE_OPENED
    let (mut create, mut truncate) = (false, false);
    match disposition {
        FILE_OPEN => {
            if !st.exists {
                s = if parent_exists { status::OBJECT_NAME_NOT_FOUND } else { status::OBJECT_PATH_NOT_FOUND };
            }
        }
        FILE_CREATE => {
            if st.exists {
                s = status::OBJECT_NAME_COLLISION;
            }
            create = true;
            info = 2;
        }
        FILE_OPEN_IF => {
            create = !st.exists;
            info = if st.exists { 1 } else { 2 };
        }
        FILE_OVERWRITE => {
            if !st.exists {
                s = status::OBJECT_NAME_NOT_FOUND;
            }
            truncate = true;
            info = 3;
        }
        _ => {
            // FILE_SUPERSEDE, FILE_OVERWRITE_IF
            create = !st.exists;
            truncate = st.exists;
            info = if !st.exists { 2 } else if disposition == FILE_SUPERSEDE { 0 } else { 3 };
        }
    }
    if s == 0 && st.exists && st.directory && options & FILE_NON_DIRECTORY_FILE != 0 {
        s = status::FILE_IS_A_DIRECTORY;
    }
    if s == 0 && st.exists && !st.directory && want_dir {
        s = status::NOT_A_DIRECTORY;
    }
    if s == 0 && (create || (truncate && !st.directory)) && r.read_only {
        s = status::ACCESS_DENIED;
    }
    if s == 0 && create && !parent_exists {
        s = status::OBJECT_PATH_NOT_FOUND;
    }
    let directory = if st.exists { st.directory } else { want_dir };
    let read_only = r.read_only || access & WRITE_ACCESS == 0;
    let mut file = None;
    if s == 0 {
        if directory {
            if create {
                let _ = std::fs::create_dir(&r.host);
            }
        } else {
            let mut o = std::fs::OpenOptions::new();
            o.read(true);
            if !read_only || create || truncate {
                o.write(true);
            }
            if create {
                o.create(true);
            }
            if truncate {
                o.truncate(true);
            }
            match o.open(&r.host) {
                Ok(f) => file = Some(f),
                Err(e) => {
                    tracing::warn!("[file] open {path} ({}): {e}", r.host.display());
                    s = status::ACCESS_DENIED;
                }
            }
        }
    }
    if s != 0 {
        tracing::info!(target: "files", "[file] open {path} (disposition {disposition}, options {options:#x}): {s:#x}");
        complete(iosb, s, 0);
        return s;
    }
    let obj = Arc::new(FileObj {
        d: DObj::new(DState::Signaled),
        guest_path: path.clone(),
        host: r.host.clone(),
        directory,
        read_only: read_only && !create && !truncate,
        state: Mutex::new(FileState {
            file,
            position: 0,
            delete_on_close: options & FILE_DELETE_ON_CLOSE != 0 && !r.read_only,
            entries: None,
        }),
    });
    let h = objects::create_handle(obj);
    unsafe { st32(handle_ptr, h) };
    tracing::info!(target: "files", "[file] open {path} -> {h:08X}{}{}", if directory { " (directory)" } else { "" }, if info == 2 { " (created)" } else { "" });
    complete(iosb, 0, info);
    0
}

guest_import! {
    pub fn NtCreateFile(handle_ptr: u32, access: u32, attrs: u32, iosb: u32, alloc_size: u32, file_attrs: u32, share: u32, disposition: u32, options: u32) -> u32 {
        open(handle_ptr, access, attrs, iosb, disposition, options)
    }
}

guest_import! {
    pub fn NtOpenFile(handle_ptr: u32, access: u32, attrs: u32, iosb: u32, options: u32) -> u32 {
        open(handle_ptr, access, attrs, iosb, FILE_OPEN, options)
    }
}

/// A read or write at `offset` (or the file position for null / -1 / -2).
/// Optional disc read speed, bytes per second: `ITC_DISC_MBPS=12` (MB/s,
/// about the 360's 12x DVD drive) makes reads from the disc (read-only
/// devices) take that long in the reading thread. Off by default: loads at
/// host speed are a feature, but they expose timing races the console's
/// drive hides (the post-race hub, see game/mod.rs); this finds others.
fn disc_rate() -> f64 {
    static RATE: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    *RATE.get_or_init(|| {
        let mbps = std::env::var("ITC_DISC_MBPS").ok().and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
        mbps.max(0.0) * 1_000_000.0
    })
}

fn disc_time(bytes: u32) {
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    thread_local! { static DEBT: Cell<f64> = const { Cell::new(0.0) }; }
    let rate = disc_rate();
    if rate == 0.0 || bytes == 0 {
        return;
    }
    DEBT.with(|d| {
        let owed = d.get() + bytes as f64 / rate;
        if owed < 0.002 {
            d.set(owed);
            return;
        }
        let t = Instant::now();
        std::thread::sleep(Duration::from_secs_f64(owed));
        d.set(owed - t.elapsed().as_secs_f64());
    });
}

/// ITC_LOG_READS: log every read and write (size, offset, file).
fn log_reads() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("ITC_LOG_READS").is_some())
}

fn transfer(f: &FileObj, write: bool, buf: u32, len: u32, offset_ptr: u32) -> (u32, u32) {
    if f.directory {
        return (status::INVALID_PARAMETER, 0);
    }
    if write && f.read_only {
        return (status::ACCESS_DENIED, 0);
    }
    let mut st = f.state.lock().unwrap();
    let req = if offset_ptr != 0 { (unsafe { abi::mem::ld64(offset_ptr) }) as i64 } else { -2 };
    let off = if req < 0 { st.position } else { req as u64 };
    let Some(file) = st.file.as_mut() else { return (status::INVALID_HANDLE, 0) };
    if file.seek(SeekFrom::Start(off)).is_err() {
        return (status::INVALID_PARAMETER, 0);
    }
    let r = if write {
        file.write_all(unsafe { memory::slice(buf, len as usize) }).map(|_| len as usize)
    } else {
        // Through a host buffer: the destination may be a page the texture
        // write tracking closed (`gpu::watch`), which a read() syscall can't
        // write (EFAULT); the copy faults and opens it like any store.
        let mut data = vec![0u8; len as usize];
        let mut done = 0;
        let r = loop {
            match file.read(&mut data[done..]) {
                Ok(0) => break Ok(done),
                Ok(n) => {
                    done += n;
                    if done == data.len() {
                        break Ok(done);
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => break Err(e),
            }
        };
        memory::write_bytes(buf, &data[..done]);
        r
    };
    match r {
        Ok(n) => {
            if log_reads() {
                tracing::info!("[file] {} {n:#x} at {off:#x}: {}", if write { "write" } else { "read" }, f.guest_path);
            }
            st.position = off + n as u64;
            let s = if !write && n == 0 && len != 0 { status::END_OF_FILE } else { 0 };
            (s, n as u32)
        }
        Err(e) => {
            tracing::warn!("[file] {} {} at {off:#x}: {e}", if write { "write" } else { "read" }, f.guest_path);
            (status::ACCESS_DENIED, 0)
        }
    }
}

fn io(handle: u32, event: u32, apc: u32, apc_ctx: u32, iosb: u32, buf: u32, len: u32, off: u32, write: bool) -> u32 {
    let Some(f) = objects::get_as::<FileObj>(handle) else { return status::INVALID_HANDLE };
    let (s, n) = transfer(&f, write, buf, len, off);
    if !write && f.read_only {
        disc_time(n);
    }
    // The game's save: the overlay's rival achievements.
    if s == 0 && n as usize == crate::game::save_achievements::SAVE_LEN {
        crate::game::save_achievements::on_file_io(&f.guest_path, unsafe { memory::slice(buf, n as usize) }, write);
    }
    complete(iosb, s, n);
    signal_event(event);
    queue_completion(apc, apc_ctx, iosb);
    s
}

guest_import! {
    pub fn NtReadFile(handle: u32, event: u32, apc: u32, apc_ctx: u32, iosb: u32, buf: u32, len: u32, off: u32) -> u32 {
        io(handle, event, apc, apc_ctx, iosb, buf, len, off, false)
    }
}

guest_import! {
    pub fn NtWriteFile(handle: u32, event: u32, apc: u32, apc_ctx: u32, iosb: u32, buf: u32, len: u32, off: u32) -> u32 {
        io(handle, event, apc, apc_ctx, iosb, buf, len, off, true)
    }
}

guest_import! {
    pub fn NtFlushBuffersFile(handle: u32, iosb: u32) -> u32 {
        let Some(f) = objects::get_as::<FileObj>(handle) else { return status::INVALID_HANDLE };
        if let Some(file) = f.state.lock().unwrap().file.as_mut() {
            let _ = file.flush();
        }
        complete(iosb, 0, 0);
        0
    }
}

fn put_times(at: u32, s: &Stat) {
    for i in 0..4 {
        unsafe { st64(at + i * 8, s.write_time) };
    }
}

/// FILE_NETWORK_OPEN_INFORMATION (0x38).
fn put_network_open(at: u32, s: &Stat) {
    put_times(at, s);
    unsafe {
        st64(at + 0x20, (s.size + 0xFFF) & !0xFFF);
        st64(at + 0x28, s.size);
        st32(at + 0x30, s.attributes);
        st32(at + 0x34, 0);
    }
}

guest_import! {
    pub fn NtQueryInformationFile(handle: u32, iosb: u32, info: u32, len: u32, class: u32) -> u32 {
        let Some(f) = objects::get_as::<FileObj>(handle) else { return status::INVALID_HANDLE };
        let s = stat(&f.host);
        let need = match class {
            4 => 0x28,
            5 => 0x18,
            6 | 14 | 20 => 8,
            16 | 17 => 4,
            34 => 0x38,
            _ => {
                tracing::warn!("[file] NtQueryInformationFile({}, class {class}): unsupported", f.guest_path);
                complete(iosb, status::INVALID_INFO_CLASS, 0);
                return status::INVALID_INFO_CLASS;
            }
        };
        if len < need {
            complete(iosb, status::INFO_LENGTH_MISMATCH, 0);
            return status::INFO_LENGTH_MISMATCH;
        }
        unsafe {
            match class {
                4 => {
                    put_times(info, &s);
                    st32(info + 0x20, s.attributes);
                    st32(info + 0x24, 0);
                }
                5 => {
                    st64(info, (s.size + 0xFFF) & !0xFFF);
                    st64(info + 8, s.size);
                    st32(info + 0x10, 1);
                    st8(info + 0x14, f.state.lock().unwrap().delete_on_close as u8);
                    st8(info + 0x15, f.directory as u8);
                    st8(info + 0x16, 0);
                    st8(info + 0x17, 0);
                }
                6 => st64(info, f.guest_path.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))),
                14 => st64(info, f.state.lock().unwrap().position),
                16 | 17 => st32(info, 0),
                20 => st64(info, s.size),
                _ => put_network_open(info, &s),
            }
        }
        complete(iosb, 0, need);
        0
    }
}

guest_import! {
    pub fn NtSetInformationFile(handle: u32, iosb: u32, info: u32, len: u32, class: u32) -> u32 {
        let Some(f) = objects::get_as::<FileObj>(handle) else { return status::INVALID_HANDLE };
        let mut st = f.state.lock().unwrap();
        let s = match class {
            4 | 19 => 0, // basic (times, attributes), allocation: nothing to keep
            13 => {
                if f.read_only && vfs::resolve(&f.guest_path).is_none_or(|r| r.read_only) {
                    status::ACCESS_DENIED
                } else {
                    st.delete_on_close = unsafe { memory::ld8(info) } != 0;
                    0
                }
            }
            14 => {
                st.position = unsafe { abi::mem::ld64(info) };
                0
            }
            20 => match st.file.as_mut() {
                Some(file) if !f.read_only => {
                    if file.set_len(unsafe { abi::mem::ld64(info) }).is_ok() { 0 } else { status::ACCESS_DENIED }
                }
                _ => status::ACCESS_DENIED,
            },
            _ => {
                tracing::warn!("[file] NtSetInformationFile({}, class {class}): unsupported", f.guest_path);
                status::INVALID_INFO_CLASS
            }
        };
        complete(iosb, s, 0);
        s
    }
}

guest_import! {
    pub fn NtQueryFullAttributesFile(attrs: u32, info: u32) -> u32 {
        let path = guest_path(attrs);
        let s = vfs::resolve(&path).map(|r| stat(&r.host)).unwrap_or_default();
        if !s.exists {
            tracing::info!(target: "files", "[file] attributes of {path}: not found");
            return status::OBJECT_NAME_NOT_FOUND;
        }
        tracing::info!(target: "files", "[file] attributes of {path}: {} bytes", s.size);
        put_network_open(info, &s);
        0
    }
}

guest_import! {
    pub fn NtQueryVolumeInformationFile(handle: u32, iosb: u32, info: u32, len: u32, class: u32) -> u32 {
        if objects::get_as::<FileObj>(handle).is_none() {
            return status::INVALID_HANDLE;
        }
        let (need, write): (u32, Box<dyn Fn()>) = match class {
            1 => (0x12 + 4, Box::new(move || unsafe {
                // FILE_FS_VOLUME_INFORMATION: creation time, serial, label.
                st64(info, 0);
                st32(info + 8, 0x1234_5678);
                st32(info + 0xC, 4);
                st8(info + 0x10, 0);
                st8(info + 0x11, 0);
                memory::write_bytes(info + 0x12, b"ITC\0");
            })),
            3 => (0x18, Box::new(move || unsafe {
                // FILE_FS_SIZE_INFORMATION: 16 GiB, half free, 16 KiB units.
                st64(info, 0x10_0000);
                st64(info + 8, 0x8_0000);
                st32(info + 0x10, 32);
                st32(info + 0x14, 512);
            })),
            5 => (0x10, Box::new(move || unsafe {
                // FILE_FS_ATTRIBUTE_INFORMATION: "FATX".
                st32(info, 0);
                st32(info + 4, 255);
                st32(info + 8, 4);
                memory::write_bytes(info + 0xC, b"FATX");
            })),
            _ => {
                tracing::warn!("[file] NtQueryVolumeInformationFile(class {class}): unsupported");
                complete(iosb, status::INVALID_INFO_CLASS, 0);
                return status::INVALID_INFO_CLASS;
            }
        };
        if len < need {
            complete(iosb, status::BUFFER_TOO_SMALL, 0);
            return status::BUFFER_TOO_SMALL;
        }
        write();
        complete(iosb, 0, need);
        0
    }
}

/// '*' and '?', ignoring case.
fn wildcard(pattern: &[u8], name: &[u8]) -> bool {
    match (pattern.first(), name.first()) {
        (None, None) => true,
        (Some(b'*'), _) => wildcard(&pattern[1..], name) || (!name.is_empty() && wildcard(pattern, &name[1..])),
        (Some(b'?'), Some(_)) => wildcard(&pattern[1..], &name[1..]),
        (Some(p), Some(n)) if p.eq_ignore_ascii_case(n) => wildcard(&pattern[1..], &name[1..]),
        _ => false,
    }
}

guest_import! {
    /// One FILE_DIRECTORY_INFORMATION entry per call.
    pub fn NtQueryDirectoryFile(handle: u32, event: u32, apc: u32, apc_ctx: u32, iosb: u32, info: u32, len: u32, name: u32, restart: bool) -> u32 {
        let Some(f) = objects::get_as::<FileObj>(handle) else { return status::INVALID_HANDLE };
        if !f.directory {
            return status::INVALID_PARAMETER;
        }
        let mut st = f.state.lock().unwrap();
        let first = st.entries.is_none() || restart;
        if first {
            let mut pattern = memory::read_ansi_string(name);
            if pattern.is_empty() {
                pattern = "*".into();
            }
            let mut v: Vec<PathBuf> = std::fs::read_dir(&f.host)
                .map(|rd| rd.flatten().map(|e| e.path()).collect())
                .unwrap_or_default();
            v.retain(|p| p.file_name().is_some_and(|n| wildcard(pattern.as_bytes(), n.to_string_lossy().as_bytes())));
            v.sort();
            st.entries = Some((v, 0));
        }
        let (list, next) = st.entries.as_mut().unwrap();
        let Some(p) = list.get(*next).cloned() else {
            let s = if first { status::NO_SUCH_FILE } else { status::NO_MORE_FILES };
            complete(iosb, s, 0);
            signal_event(event);
            return s;
        };
        let fname = p.file_name().unwrap().to_string_lossy().into_owned();
        let need = 0x40 + fname.len() as u32;
        if len < need {
            complete(iosb, status::BUFFER_TOO_SMALL, 0);
            return status::BUFFER_TOO_SMALL;
        }
        *next += 1;
        let idx = *next as u32;
        drop(st);
        let s = stat(&p);
        unsafe {
            st32(info, 0);
            st32(info + 4, idx);
            put_times(info + 8, &s);
            st64(info + 0x28, s.size);
            st64(info + 0x30, (s.size + 0xFFF) & !0xFFF);
            st32(info + 0x38, s.attributes);
            st32(info + 0x3C, fname.len() as u32);
        }
        memory::write_bytes(info + 0x40, fname.as_bytes());
        complete(iosb, 0, need);
        signal_event(event);
        queue_completion(apc, apc_ctx, iosb);
        0
    }
}

guest_import! {
    pub fn ObCreateSymbolicLink(name: u32, target: u32) -> u32 {
        vfs::create_link(&memory::read_ansi_string(name), &memory::read_ansi_string(target));
        0
    }
}

guest_import! {
    pub fn ObDeleteSymbolicLink(name: u32) -> u32 {
        vfs::delete_link(&memory::read_ansi_string(name));
        0
    }
}

pub const IMPORTS: ImportList = crate::exports![
    NtCreateFile,
    NtOpenFile,
    NtReadFile,
    NtWriteFile,
    NtFlushBuffersFile,
    NtQueryInformationFile,
    NtSetInformationFile,
    NtQueryFullAttributesFile,
    NtQueryVolumeInformationFile,
    NtQueryDirectoryFile,
    ObCreateSymbolicLink,
    ObDeleteSymbolicLink,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::heap;
    use abi::{GuestFn, PpcContext};

    fn call(f: GuestFn, args: &[u64]) -> u64 {
        let mut ctx = PpcContext::default();
        for (i, a) in args.iter().enumerate().take(8) {
            ctx.r[3 + i] = *a;
        }
        if args.len() > 8 {
            // Stack arguments: r1 + 0x50 + 8*(i-8).
            let sp = heap::alloc(0x100);
            ctx.r[1] = sp as u64;
            for (i, a) in args.iter().enumerate().skip(8) {
                unsafe { abi::mem::st64(sp + 0x50 + 8 * (i as u32 - 8), *a) };
            }
        }
        unsafe { f(&mut ctx) };
        ctx.r[3]
    }

    /// OBJECT_ATTRIBUTES for `path`.
    fn attrs(path: &str) -> u64 {
        let a = heap::alloc(0x20 + path.len() as u32 + 1);
        unsafe {
            st32(a, 0);
            st32(a + 4, a + 0xC);
            crate::memory::st16(a + 0xC, path.len() as u16);
            crate::memory::st16(a + 0xE, path.len() as u16 + 1);
            st32(a + 0x10, a + 0x18);
        }
        memory::write_cstr(a + 0x18, path);
        a as u64
    }

    #[test]
    fn open_read_query_close() {
        crate::runtime::test_init();
        crate::vfs::fixture();
        let hp = heap::alloc(4);
        let iosb = heap::alloc(8);
        let r = call(NtOpenFile, &[hp as u64, 0x8000_0000, attrs("game:\\data\\HELLO.TXT"), iosb as u64, 0x40]);
        assert_eq!(r, 0);
        let h = unsafe { ld32(hp) };
        let buf = heap::alloc(64);
        let ev = heap::alloc(4);
        call(super::super::sync::NtCreateEvent, &[ev as u64, 0, 0, 0]);
        let ev = unsafe { ld32(ev) };
        // Read 5 at offset 7 with an event.
        let off = heap::alloc(8);
        unsafe { abi::mem::st64(off, 7) };
        assert_eq!(call(NtReadFile, &[h as u64, ev as u64, 0, 0, iosb as u64, buf as u64, 5, off as u64]), 0);
        assert_eq!(unsafe { ld32(iosb + 4) }, 5);
        assert_eq!(crate::memory::read_bytes(buf, 5), b"guest");
        assert!(matches!(objects::get(ev).unwrap().dobj().unwrap().snapshot(), DState::Event { signaled: true, .. }));
        // From the current position (12): one byte, then end of file.
        assert_eq!(call(NtReadFile, &[h as u64, 0, 0, 0, iosb as u64, buf as u64, 10, 0]), 0);
        assert_eq!(unsafe { ld32(iosb + 4) }, 1);
        assert_eq!(call(NtReadFile, &[h as u64, 0, 0, 0, iosb as u64, buf as u64, 10, 0]), status::END_OF_FILE as u64);
        // Standard information: 13 bytes.
        let info = heap::alloc(0x40);
        assert_eq!(call(NtQueryInformationFile, &[h as u64, iosb as u64, info as u64, 0x18, 5]), 0);
        assert_eq!(unsafe { abi::mem::ld64(info + 8) }, 13);
        assert_eq!(call(NtQueryInformationFile, &[h as u64, iosb as u64, info as u64, 0x38, 34]), 0);
        assert_eq!(unsafe { abi::mem::ld64(info + 0x28) }, 13);
        assert_eq!(call(NtQueryFullAttributesFile, &[attrs("d:\\DATA\\cars\\car1.bin"), info as u64]), 0);
        assert_eq!(unsafe { abi::mem::ld64(info + 0x28) }, 1);
        assert_eq!(call(NtQueryFullAttributesFile, &[attrs("game:\\nope"), info as u64]), status::OBJECT_NAME_NOT_FOUND as u64);
        assert_eq!(call(super::super::sync::NtClose, &[h as u64]), 0);
        // Missing files; a write to the read-only device.
        assert_eq!(call(NtOpenFile, &[hp as u64, 0x8000_0000, attrs("game:\\missing.bin"), iosb as u64, 0]), status::OBJECT_NAME_NOT_FOUND as u64);
        assert_eq!(call(NtOpenFile, &[hp as u64, 0x8000_0000, attrs("game:\\nodir\\x"), iosb as u64, 0]), status::OBJECT_PATH_NOT_FOUND as u64);
        let r = call(NtCreateFile, &[hp as u64, 0x4000_0000, attrs("game:\\new.bin"), iosb as u64, 0, 0x80, 0, 2, 0]);
        assert_eq!(r, status::ACCESS_DENIED as u64);
    }

    #[test]
    fn create_write_on_user_device_and_list() {
        crate::runtime::test_init();
        let (_, user) = crate::vfs::fixture();
        let hp = heap::alloc(4);
        let iosb = heap::alloc(8);
        // FILE_OVERWRITE_IF with write access.
        let r = call(NtCreateFile, &[hp as u64, 0xC000_0000, attrs("cache:\\saves\\slot0.sav"), iosb as u64, 0, 0x80, 0, 5, 0x40]);
        assert_eq!(r, 0);
        assert_eq!(unsafe { ld32(iosb + 4) }, 2, "FILE_CREATED");
        let h = unsafe { ld32(hp) };
        let data = heap::alloc(16);
        memory::write_bytes(data, b"0123456789");
        assert_eq!(call(NtWriteFile, &[h as u64, 0, 0, 0, iosb as u64, data as u64, 10, 0]), 0);
        call(NtFlushBuffersFile, &[h as u64, iosb as u64]);
        call(super::super::sync::NtClose, &[h as u64]);
        assert_eq!(std::fs::read(user.join("Saves/slot0.sav")).unwrap(), b"0123456789");
        // List the directory.
        let r = call(NtOpenFile, &[hp as u64, 0x8000_0000, attrs("\\Device\\Harddisk0\\Partition1\\Saves"), iosb as u64, 1]);
        assert_eq!(r, 0);
        let d = unsafe { ld32(hp) };
        let info = heap::alloc(0x100);
        let pat = heap::alloc(16);
        unsafe {
            crate::memory::st16(pat, 5);
            crate::memory::st16(pat + 2, 6);
            st32(pat + 4, pat + 8);
        }
        memory::write_cstr(pat + 8, "*.SAV");
        assert_eq!(call(NtQueryDirectoryFile, &[d as u64, 0, 0, 0, iosb as u64, info as u64, 0x100, pat as u64, 0]), 0);
        assert_eq!(memory::read_bytes(info + 0x40, unsafe { ld32(info + 0x3C) } as usize), b"slot0.sav");
        assert_eq!(unsafe { abi::mem::ld64(info + 0x28) }, 10);
        assert_eq!(call(NtQueryDirectoryFile, &[d as u64, 0, 0, 0, iosb as u64, info as u64, 0x100, pat as u64, 0]), status::NO_MORE_FILES as u64);
        call(super::super::sync::NtClose, &[d as u64]);
    }

    static APC_IOSB: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    abi::guest_import! {
        fn TestReadCompletion(context: u32, iosb: u32, reserved: u32) {
            assert_eq!(context, 0x5151);
            APC_IOSB.store(iosb, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn async_read_completion_apc() {
        crate::runtime::test_init();
        crate::vfs::fixture();
        const ROUTINE: u32 = 0x82FF_FF20;
        unsafe { *abi::table_slot(ROUTINE).unwrap() = Some(TestReadCompletion) };
        let r = std::thread::spawn(|| {
            super::super::thread::run_on_guest_context(0, |ctx| {
                let hp = heap::alloc(4);
                let iosb = heap::alloc(8);
                assert_eq!(call(NtOpenFile, &[hp as u64, 0x8000_0000, attrs("game:\\data\\hello.txt"), iosb as u64, 0]), 0);
                let buf = heap::alloc(16);
                let h = unsafe { ld32(hp) };
                assert_eq!(call(NtReadFile, &[h as u64, 0, ROUTINE as u64 | 1, 0x5151, iosb as u64, buf as u64, 5, 0]), 0);
                assert_eq!(APC_IOSB.load(std::sync::atomic::Ordering::SeqCst), 0, "not before an alertable wait");
                let t = heap::alloc(8);
                unsafe { abi::mem::st64(t, (-1_000_000_000i64) as u64) };
                ctx.r[3] = 0;
                ctx.r[4] = 1;
                ctx.r[5] = t as u64;
                unsafe { super::super::sync::KeDelayExecutionThread(ctx) };
                assert_eq!(ctx.r[3] as u32, status::USER_APC);
                iosb
            })
        })
        .join()
        .unwrap();
        assert_eq!(APC_IOSB.load(std::sync::atomic::Ordering::SeqCst), r);
    }
}
