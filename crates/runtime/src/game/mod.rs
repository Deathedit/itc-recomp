//! Game-specific fixes, installed in the function table at startup (only
//! calls through the table, i.e. indirect calls, see them; the generated
//! code is untouched). `ITC_NO_GAME_FIXES=1` leaves them out.

pub mod frame_scan;
pub mod framerate;
pub mod save_achievements;
pub mod spin;
pub mod watch_write;
pub mod widescreen;

use abi::PpcContext;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

pub fn install() {
    if std::env::var_os("ITC_NO_GAME_FIXES").is_some() {
        tracing::info!("[game] ITC_NO_GAME_FIXES: no game fixes");
        return;
    }
    override_slot(HUB_START, &HUB_START_ORIG, hub_start);
}

/// Points the function table's slot for `addr` at `f`, keeping the old
/// function in `orig`.
fn override_slot(addr: u32, orig: &'static OnceLock<abi::GuestFn>, f: abi::GuestFn) {
    let Some(slot) = abi::table_slot(addr) else { return };
    let Some(old) = (unsafe { *slot }) else {
        tracing::warn!("[game] {addr:08X}: no guest function to override");
        return;
    };
    if orig.set(old).is_ok() {
        unsafe { *slot = Some(f) };
    }
}

// ---- the Quest Mode hub after a race ----
//
// The hub (scene 2, class ctor 82106DB8, vtable 82006B9C) preloads twelve
// screens. Its start callback, vtable slot 9 = sub_82197B00, runs every
// frame: it posts command 1 (the screens' per-frame tick) and, once
// sub_82197130 says all twelve have loaded (each screen's +0x2588), the
// command that opens the screen it chose (+0x27B68): 6 for the results
// screen after a race, 0xA for the car shop, 0x13 for the map. Then it
// moves on and never posts it again.
//
// A screen loads in state 2, which also counts a 60-frame fade-in
// (8218E420, counter 826D841C) before moving to 9 (parked) or 4 (open), and
// its command table has no entry for (2, 6): the results screen only opens
// on (9, 6) -> 8218D9B8. On the console the ~32 MB load from the DVD
// outlasts the fade-in; at host speed it takes ~0.4 s, command 6 is
// dropped, nothing ever opens and the screen stays black after every race.
//
// The fix: while a loaded screen is still fading in, hide its loaded word
// from the check during the call (the rest of the callback, the tick that
// runs the fade, still happens), so the command goes out on the first frame
// after the fade, the order the console sees.

const HUB_START: u32 = 0x8219_7B00;
static HUB_START_ORIG: OnceLock<abi::GuestFn> = OnceLock::new();

/// Offsets of the twelve screens' loaded words from the screens block
/// (hub + 0x350), as sub_82197130 checks them. The state word is the one
/// before.
const HUB_SCREEN_LOADED: [u32; 12] =
    [0x2588, 0x4B30, 0x72D8, 0x1_9958, 0x1_BF00, 0x2_55A0, 0x1_E4A8, 0x1_4E08, 0x1_02B8, 0x1_2860, 0x2_2FF8, 0x2_7B48];
const SCREEN_LOADING: u32 = 2;
static HELD: AtomicU32 = AtomicU32::new(0);

/// sub_82197B00(result*, hub).
unsafe extern "C-unwind" fn hub_start(ctx: &mut PpcContext) {
    let orig = *HUB_START_ORIG.get().expect("hub_start without the original");
    let hub = ctx.r[4] as u32;
    let screens = if crate::memory::readable(hub.wrapping_add(0x350)) {
        unsafe { crate::memory::ld32(hub + 0x350) }
    } else {
        0
    };
    // The first loaded screen still fading in, if any.
    let fading = (screens != 0)
        .then(|| {
            HUB_SCREEN_LOADED.iter().map(|&o| screens.wrapping_add(o)).find(|&loaded| unsafe {
                crate::memory::ld32(loaded) != 0 && crate::memory::ld32(loaded - 4) == SCREEN_LOADING
            })
        })
        .flatten();
    let Some(loaded) = fading else {
        if HELD.swap(0, Ordering::Relaxed) != 0 {
            tracing::info!("[game] hub {hub:08X}: fade-in over, the hub goes on");
        }
        return unsafe { orig(ctx) };
    };
    if HELD.fetch_add(1, Ordering::Relaxed) == 0 {
        tracing::info!("[game] hub {hub:08X}: holding its start until the screens' fade-in is over");
    }
    let saved = unsafe { crate::memory::ld32(loaded) };
    unsafe {
        crate::memory::st32(loaded, 0);
        orig(ctx);
        // The screen's own state-2 handler may have set it again in the
        // tick; either way it ends as it was.
        crate::memory::st32(loaded, saved);
    }
}
