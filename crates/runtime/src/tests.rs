//! Tests across modules: the loader on the real XEX, guest code calling an
//! import through the function table, unmapped calls.

use crate::kernel::thread;
use crate::memory::{self, ld32, st32};
use crate::{heap, loader, runtime};
use abi::guest_import;
use std::sync::atomic::{AtomicU32, Ordering};

/// The game's default.xex: in env ITC_GAME, default the repository's `game`.
pub fn game_xex() -> std::path::PathBuf {
    let dir = std::env::var_os("ITC_GAME").map_or_else(|| std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../game"), Into::into);
    dir.join("default.xex")
}

static HITS: AtomicU32 = AtomicU32::new(0);
static ARG: AtomicU32 = AtomicU32::new(0);

guest_import! {
    fn TestImport(ctx; a: u32) -> u32 {
        HITS.fetch_add(1, Ordering::SeqCst);
        ARG.store(ctx.r[3] as u32, Ordering::SeqCst);
        0x77
    }
}

const FAKE_THUNK: u32 = 0x82FF_FFF0;
const EMPTY_SLOT: u32 = 0x82FF_FFE0;
/// Where the test's own "guest" function goes in the function table. The
/// runtime links the real game (guest-index), so tests don't rely on the
/// guest crate's entry point behaving any particular way.
const TEST_ENTRY: u32 = 0x82FF_FE00;

/// Like guest-stub's entry: `*r3 = 0x1234` (if r3), then `bctrl` to r4 (if
/// r4), and return 0.
unsafe extern "C-unwind" fn test_entry(ctx: &mut abi::PpcContext) {
    let p = ctx.r[3] as u32;
    if p != 0 {
        unsafe { abi::mem::st32(p, 0x1234) };
    }
    let f = ctx.r[4] as u32;
    if f != 0 {
        ctx.ctr = f as u64;
        ctx.lr = TEST_ENTRY as u64 + 0x10;
        unsafe { abi::call_indirect(ctx, f) };
    }
    ctx.r[3] = 0;
}

fn install_test_entry() {
    unsafe { *abi::table_slot(TEST_ENTRY).unwrap() = Some(test_entry) };
}

#[test]
fn import_through_function_table() {
    runtime::test_init();
    unsafe { *abi::table_slot(FAKE_THUNK).unwrap() = Some(TestImport) };
    install_test_entry();
    let out = heap::alloc(4);
    let code = std::thread::Builder::new()
        .stack_size(thread::HOST_STACK_SIZE)
        .spawn(move || {
            thread::run_on_guest_context(0, |ctx| {
                thread::call_guest(ctx, TEST_ENTRY, &[out as u64, FAKE_THUNK as u64]) as u32
            })
        })
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(code, 0, "the entry returns 0");
    assert_eq!(unsafe { ld32(out) }, 0x1234);
    assert_eq!(HITS.load(Ordering::SeqCst), 1, "the import ran once");
    assert_eq!(ARG.load(Ordering::SeqCst), out, "with the guest's r3");
}

#[test]
fn unmapped_call_is_reported() {
    runtime::test_init();
    install_test_entry();
    let r = std::thread::spawn(|| {
        thread::run_on_guest_context(0, |ctx| {
            thread::call_guest(ctx, TEST_ENTRY, &[0, EMPTY_SLOT as u64]);
            0
        })
    })
    .join();
    let err = r.expect_err("an unmapped call panics in tests");
    let msg = thread::panic_message(&*err);
    assert!(msg.contains("[unmapped]") && msg.contains("82FFFFE0"), "{msg}");
}

#[test]
fn loads_the_real_xex() {
    let xex = game_xex();
    if !xex.exists() {
        eprintln!("skipped: no {}", xex.display());
        return;
    }
    runtime::test_init();
    let l = loader::load(&xex).unwrap();
    assert_eq!(l.base, 0x8200_0000);
    assert_eq!(l.entry, 0x8229_6C80);
    assert_eq!(l.stack_size, 0x40000);
    assert_eq!(l.tls_slots, 64);
    assert_eq!(l.bindings.len(), 198);
    assert_eq!(l.bindings.iter().filter(|b| b.variable).count(), 10);
    unsafe {
        // The image: "MZ" at the base; the module struct.
        assert_eq!(memory::ld16(0x8200_0000), 0x4D5A);
        assert_eq!(ld32(l.module + 0x18), 0x8200_0000);
        assert_eq!(ld32(l.module + 0x1C), 0x8229_6C80);
        assert_eq!(ld32(l.module + 0x58), l.header);
        assert_eq!(&memory::read_bytes(l.header, 4), b"XEX2");
    }
    for b in &l.bindings {
        if b.variable {
            let d = b.data.unwrap();
            assert_eq!(unsafe { ld32(b.slot.unwrap()) }, d, "{} slot", b.name);
        } else {
            let t = b.thunk.unwrap();
            assert_eq!(unsafe { ld32(b.slot.unwrap()) }, t, "{} slot holds its thunk", b.name);
            assert!(abi::lookup(t).is_some(), "{} bound", b.name);
        }
    }
    let var = |n: &str| l.bindings.iter().find(|b| b.name == n).unwrap().data.unwrap();
    unsafe {
        assert_eq!(ld32(var("XexExecutableModuleHandle")), l.module);
        assert_eq!(ld32(var("VdGpuClockInMHz")), 500);
        assert_eq!(memory::read_cstr(var("ExLoadedCommandLine"), 64), "\"default.xex\"");
        let tsb = var("KeTimeStampBundle");
        let t0 = ld32(tsb + 0x10);
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(ld32(tsb + 0x10) > t0, "KeTimeStampBundle ticks");
    }
    // RtlImageXexHeaderField: the entry point (an inline value) and the
    // import libraries (data).
    assert_eq!(loader::xex_header_field(xex::HDR_ENTRY_POINT), 0x8229_6C80);
    assert_eq!(loader::xex_header_field(xex::HDR_DEFAULT_STACK_SIZE), 0x40000);
    // Calling a real import binding through the table: KeTlsAlloc.
    let t = l.bindings.iter().find(|b| b.name == "KeTlsAlloc").unwrap().thunk.unwrap();
    let mut ctx = abi::PpcContext::default();
    unsafe { abi::call_indirect(&mut ctx, t) };
    assert!(ctx.r[3] < 64);
    let _ = st32;
}
