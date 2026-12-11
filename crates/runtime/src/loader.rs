//! Loads default.xex into guest memory: the image at its base, the XEX
//! header (for RtlImageXexHeaderField), the module struct, and the imports
//! bound (function thunks in the function table, data imports filled in).

use crate::memory::{self, st16, st32};
use crate::{heap, imports};
use anyhow::{Context, Result, ensure};
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use xex::{ExportKind, Xex};

#[derive(Debug, Clone)]
pub struct Binding {
    pub library: String,
    pub ordinal: u16,
    pub name: String,
    pub variable: bool,
    pub slot: Option<u32>,
    pub thunk: Option<u32>,
    pub implemented: bool,
    /// For a data import: the guest address of its contents.
    pub data: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct Loaded {
    pub base: u32,
    pub size: u32,
    pub entry: u32,
    pub stack_size: u32,
    pub header: u32,
    pub header_size: u32,
    pub module: u32,
    pub tls_slots: u32,
    pub bindings: Vec<Binding>,
}

static LOADED: OnceLock<Loaded> = OnceLock::new();
static TIMESTAMP_BUNDLE: AtomicU32 = AtomicU32::new(0);

pub fn loaded() -> Option<&'static Loaded> {
    LOADED.get()
}

pub fn module_handle() -> u32 {
    loaded().map_or(0, |l| l.module)
}

/// RtlImageXexHeaderField: a key whose low byte is 0 stores its value in
/// the directory entry; else the entry is the offset of its data.
pub fn xex_header_field(key: u32) -> u32 {
    let Some(l) = loaded() else { return 0 };
    let count = unsafe { memory::ld32(l.header + 20) };
    for i in 0..count {
        let e = l.header + 24 + i * 8;
        if unsafe { memory::ld32(e) } == key {
            let v = unsafe { memory::ld32(e + 4) };
            return if key & 0xFF == 0 { v } else { l.header + v };
        }
    }
    0
}

/// Starts the host thread that keeps KeTimeStampBundle current (every
/// 1 ms): +0 interrupt time, +8 system time (100 ns units), +0x10 tick count (ms).
fn start_timestamp_bundle(addr: u32) {
    if TIMESTAMP_BUNDLE.swap(addr, Ordering::AcqRel) != 0 {
        return;
    }
    if frame_clock() {
        tracing::warn!("[loader] ITC_FRAME_CLOCK: guest time advances 1/60 s per D3D Swap (test runs only)");
        tick_frame_clock(0);
        return;
    }
    let update = move |start: std::time::Instant| {
        let e = start.elapsed();
        unsafe {
            memory::st64(addr, (e.as_nanos() / 100) as u64);
            memory::st64(addr + 8, crate::platform::system_time());
            memory::st32(addr + 0x10, e.as_millis() as u32);
        }
    };
    let start = std::time::Instant::now();
    update(start);
    std::thread::Builder::new()
        .name("timestamps".into())
        .spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(1));
                update(start);
            }
        })
        .expect("timestamp thread");
}

/// `ITC_FRAME_CLOCK=1` (tests): the guest's tick count and system time advance
/// with the frames it swaps, so random seeds and timeouts don't depend on the
/// host's speed and two runs can be compared image by image. `N` > 1 starts the
/// clock N - 1 frames behind (runs whose frame counts differ by that much).
pub fn frame_clock() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_FRAME_CLOCK").is_ok_and(|v| v != "0"))
}

/// The frame clock's system time: from 2026-01-01, one frame per 1/60 s.
pub fn frame_clock_time(frame: u64) -> u64 {
    134_116_992_000_000_000 + frame * 10_000_000 / 60
}

/// The guest swapped its `frame`th frame (frame clock only).
pub fn tick_frame_clock(frame: u64) {
    let addr = TIMESTAMP_BUNDLE.load(Ordering::Acquire);
    if addr == 0 {
        return;
    }
    static BEHIND: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let behind = *BEHIND.get_or_init(|| std::env::var("ITC_FRAME_CLOCK").ok().and_then(|v| v.parse().ok()).unwrap_or(1u64).clamp(1, 60) - 1);
    let frame = frame + 60 - behind;
    let ms = frame * 1000 / 60;
    unsafe {
        memory::st64(addr, ms * 10_000);
        memory::st64(addr + 8, frame_clock_time(frame));
        memory::st32(addr + 0x10, ms as u32);
    }
}

/// The contents of a kernel variable the game imports.
fn init_data_import(name: &str, addr: u32, module: u32) {
    unsafe {
        match name {
            "XexExecutableModuleHandle" => st32(addr, module),
            "KeTimeStampBundle" => start_timestamp_bundle(addr),
            "XboxHardwareInfo" => {
                st32(addr, 0x0000_0000);
                memory::st8(addr + 4, 6); // processors
            }
            "VdGpuClockInMHz" => st32(addr, 500),
            "ExLoadedCommandLine" => memory::write_cstr(addr, "\"default.xex\""),
            "ExLoadedImageName" => memory::write_cstr(addr, "\\Device\\Cdrom0\\default.xex"),
            "XboxKrnlVersion" | "XboxKrnlBaseVersion" => {
                st16(addr, 2);
                st16(addr + 2, 0);
                st16(addr + 4, 17559);
                st16(addr + 6, 0);
            }
            "VdHSIOCalibrationLock" => crate::kernel::rtl::init_critical_section(addr),
            "ExThreadObjectType" => st32(addr, 0x6874_6854), // a type tag; the address is what matters
            // VdGlobalDevice (a pointer D3D fills), KeDebugMonitorData,
            // KeCertMonitorData: zero.
            _ => {}
        }
    }
}

/// Loads the XEX at `path` into guest memory (which must be initialised).
pub fn load(path: &Path) -> Result<&'static Loaded> {
    if let Some(l) = LOADED.get() {
        return Ok(l);
    }
    let file = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let x = Xex::parse(&file).with_context(|| format!("parsing {}", path.display()))?;
    load_parsed(&x)
}

pub fn load_parsed(x: &Xex) -> Result<&'static Loaded> {
    ensure!(x.base == abi::TABLE_GUEST_BASE, "image base {:08X}, expected {:08X}", x.base, abi::TABLE_GUEST_BASE);
    ensure!(x.image.len() as u32 <= abi::TABLE_SPAN, "image too big for the function table");
    memory::write_bytes(x.base, &x.image);
    // The overlay's achievement list (the XDBF resource).
    crate::overlay::set_achievements(crate::overlay::achievements::Achievements::from_xex(x));

    let header_size = x.header.len() as u32;
    let header = heap::user().alloc(header_size, 0x1000);
    memory::write_bytes(header, &x.header);

    // LDR_DATA_TABLE_ENTRY (the fields Xenia fills).
    let module = heap::alloc(0x100);
    unsafe {
        st32(module + 0x18, x.base);
        st32(module + 0x1C, x.entry);
        st32(module + 0x20, x.image.len() as u32);
        st32(module + 0x58, header);
    }

    let tls = x.tls.unwrap_or(xex::TlsInfo { slot_count: 0, raw_data_address: 0, data_size: 0, raw_data_size: 0 });
    crate::kernel::thread::set_default_stack_size(x.stack_size);
    crate::kernel::thread::set_tls_raw(tls.raw_data_address, tls.raw_data_size);

    let mut bindings = Vec::new();
    for lib in &x.libraries {
        for imp in &lib.imports {
            let name = imp.display_name();
            let variable = imp.kind == Some(ExportKind::Variable);
            let mut b = Binding {
                library: lib.name.clone(),
                ordinal: imp.ordinal,
                name: name.clone(),
                variable,
                slot: imp.slot,
                thunk: imp.thunk,
                implemented: false,
                data: None,
            };
            if variable {
                let addr = heap::alloc(0x1000);
                init_data_import(&name, addr, module);
                if let Some(s) = imp.slot {
                    unsafe { st32(s, addr) };
                }
                b.data = Some(addr);
                b.implemented = true;
            } else if let Some(t) = imp.thunk {
                let (f, implemented) = imports::bind(&name);
                let slot = abi::table_slot(t).context("import thunk outside the function table")?;
                unsafe { *slot = Some(f) };
                if let Some(s) = imp.slot {
                    unsafe { st32(s, t) };
                }
                b.implemented = implemented;
            }
            bindings.push(b);
        }
    }

    let loaded = Loaded {
        base: x.base,
        size: x.image.len() as u32,
        entry: x.entry,
        stack_size: x.stack_size,
        header,
        header_size,
        module,
        tls_slots: tls.slot_count,
        bindings,
    };
    let functions = loaded.bindings.iter().filter(|b| !b.variable).count();
    let implemented = loaded.bindings.iter().filter(|b| !b.variable && b.implemented).count();
    tracing::info!(
        "[loader] image {:08X}-{:08X}, entry {:08X}, stack {:#x}; {} imports: {functions} functions ({implemented} implemented, {} stubs), {} variables",
        loaded.base,
        loaded.base + loaded.size,
        loaded.entry,
        loaded.stack_size,
        loaded.bindings.len(),
        functions - implemented,
        loaded.bindings.len() - functions
    );
    Ok(LOADED.get_or_init(|| loaded))
}

/// The --dump-imports listing.
pub fn format_bindings(l: &Loaded) -> String {
    let mut s = String::new();
    for b in &l.bindings {
        let what = if b.variable {
            format!("data at {:08X}", b.data.unwrap_or(0))
        } else if b.implemented {
            "implemented".to_string()
        } else {
            "STUB".to_string()
        };
        s += &format!(
            "{:<13} {:04X} {:<45} slot {:08X} thunk {}  {what}\n",
            b.library,
            b.ordinal,
            b.name,
            b.slot.unwrap_or(0),
            b.thunk.map_or("        ".to_string(), |t| format!("{t:08X}"))
        );
    }
    s
}
