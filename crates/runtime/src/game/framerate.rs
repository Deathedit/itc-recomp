//! Frame rates above 30: the game steps a fixed amount per frame (notes,
//! "Frame rate"; docs/framerate.md), so running it at `rate` frames/s at
//! normal speed means scaling every per-frame quantity by k = rate / 30.
//!
//! The sites are listed in `config/framerate.toml` (embedded here):
//! - `[[insn]]`: an instruction whose result is rescaled right after it runs.
//!   The recompiler emits `abi::insn_hook(ctx, addr)` after each one, and
//!   `insn_hook` below applies the rule to the register that instruction set
//!   (the immediate of `li`/`addi`/`mulli`, a compare's immediate, the value
//!   an `lfs`/`lfd`/`lwz` loaded).
//! - `[[data]]`: guest memory rescaled once at load, before the entry runs
//!   (constants in .data, per-TU `static float dt = 1/30`, tables).
//!
//! Rules (x = original value, k = rate / 30):
//! - `div`: x / k (per-frame increments: dt, speeds in units per frame);
//! - `div2`: x / k² (per-frame² accelerations);
//! - `mul`: x * k (frame counts, frames per second);
//! - `pow`: x^(1/k) (per-frame multipliers: decay, friction);
//! - `lerp`: 1 - (1 - x)^(1/k) (per-frame blend factors);
//! - `interval`: the presentation interval, 1 above 30;
//! - `step` / `step_mul`: the car physics step (1/60 s) and its rate, x / (k/2)
//!   and x * (k/2) above 60 (at 60 one step per frame already fits);
//! - integers round to nearest (and a non-zero count stays at least 1).
//!
//! The rate starts as `ITC_FRAMERATE` or the overlay's Frame limit
//! (`<user>/settings.toml`) and can change while the game runs (`set_rate`):
//! the change waits for the game's frame tick, then the data words are
//! rewritten from their original values and the pacing interval is set again.
//! At 30 the hook returns at once for every site but the tick.

use abi::PpcContext;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

const TABLE: &str = include_str!("../../../../config/framerate.toml");

/// The game's own rate.
pub const BASE: u32 = 30;
pub const RATES: [u32; 4] = [30, 60, 120, 240];

static RATE: AtomicU32 = AtomicU32::new(BASE);
/// Game frames seen by the frame tick (only counted while a debug tool needs it).
static GAME_FRAMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The scripts' clock, in 1/240 s: a game frame at the rate it ran at, but
/// during a movie (scene 3, which plays at its own 30 frames/s on wall time)
/// the vblanks that went by. See `script_frame`.
static SCRIPT_CLOCK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The game has run above 30 at some point (then scripts use SCRIPT_CLOCK).
static EVER_ABOVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
const CLOCK_HZ: u64 = 240;
static SCRIPT_VBLANK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// The scene the game is in (826032DC): 1 = a race, 2 = the Quest Mode hub,
/// 3 = a movie, 4 = the title and main menu.
const SCENE: u32 = 0x8260_32DC;
const SCENE_RACE: u32 = 1;
/// Whether the game was in a race or free roam (scene 1) at its last frame
/// tick: gameplay, the frames the 21:9 setting widens.
pub fn in_gameplay() -> bool {
    LAST_SCENE.load(Ordering::Relaxed) == SCENE_RACE
}

/// The rate the player chose (Frame limit); races run at it.
static CHOSEN: AtomicU32 = AtomicU32::new(BASE);
/// Every scene but a race runs at most at this rate (Menu limit); 0: no cap.
static MENU_CAP: AtomicU32 = AtomicU32::new(0);
static LAST_SCENE: AtomicU32 = AtomicU32::new(u32::MAX);
/// The pad object's constructor site (r31 = the object): its button repeat
/// delay (+0x114, 20 frames at 30) and period (+0x118, 4) are set once there,
/// so a rate change rewrites them in every pad seen.
const PAD_CTOR_SITE: u32 = 0x8259_20E8;
/// The pad class's vtable and its subclass's (the game's 9 pads, at startup).
const PAD_VTABLES: [u32; 2] = [0x8206_CC00, 0x8206_C0C4];
static PADS: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

/// The frame `--autopress` and `--record`/`--replay` see, counted at 30
/// frames/s whatever the rate so one script fits every rate: while the game
/// has only run at 30, the presented frames; once it has run faster (another
/// Frame limit, or menus and races at different rates), game time in 1/30 s,
/// with movies counted in wall time (they run at 30 frames/s at any rate).
pub fn script_frame() -> u64 {
    if !EVER_ABOVE.load(Ordering::Relaxed) {
        return crate::gpu::frames();
    }
    SCRIPT_CLOCK.load(Ordering::Relaxed) * BASE as u64 / CLOCK_HZ
}

fn tick_script_clock() {
    let vb = crate::gpu::VBLANKS.load(Ordering::Relaxed);
    let last = SCRIPT_VBLANK.swap(vb, Ordering::Relaxed);
    let movie = unsafe { crate::memory::ld32(SCENE) } == 3;
    let step = if movie && last != 0 {
        vb.saturating_sub(last).clamp(1, 8) * CLOCK_HZ / vblank_hz()
    } else {
        CLOCK_HZ / rate() as u64
    };
    SCRIPT_CLOCK.fetch_add(step, Ordering::Relaxed);
    // The chosen rate too: menus capped at 30 still use this clock, so it
    // doesn't jump when the first race starts.
    if rate() != BASE || CHOSEN.load(Ordering::Relaxed) != BASE {
        EVER_ABOVE.store(true, Ordering::Relaxed);
    }
}
static SITES: OnceLock<HashMap<u32, Site>> = OnceLock::new();
/// The data sites with their original contents, for rewriting at another rate.
static DATA: std::sync::Mutex<Vec<(u32, String, Rule, u64)>> = std::sync::Mutex::new(Vec::new());
/// A rate asked for (`set_rate`), applied at the next frame tick; 0: none.
static PENDING: AtomicU32 = AtomicU32::new(0);
/// The game's graphics wrapper (r27 at the interval site); +0x130 is its
/// vblank wait (2 or 1).
static GFX: AtomicU32 = AtomicU32::new(0);

#[derive(Deserialize, Default)]
struct Table {
    #[serde(default)]
    insn: Vec<InsnEntry>,
    #[serde(default)]
    data: Vec<DataEntry>,
}

#[derive(Deserialize)]
struct InsnEntry {
    addr: u32,
    rule: String,
    /// Rates at which the site is left alone (e.g. a fix only needed at 60).
    #[serde(default)]
    min_rate: Option<u32>,
    /// Rescale this integer register instead of what the instruction set
    /// (a function argument, with the hook on the function's first plain
    /// instruction).
    #[serde(default)]
    reg: Option<u8>,
    /// The same for a floating-point register (single precision).
    #[serde(default)]
    freg: Option<u8>,
}

#[derive(Deserialize)]
struct DataEntry {
    addr: u32,
    rule: String,
    #[serde(default = "f32_type")]
    r#type: String,
    #[serde(default = "one")]
    count: u32,
    #[serde(default = "four")]
    stride: u32,
}

fn f32_type() -> String {
    "f32".into()
}
fn one() -> u32 {
    1
}
fn four() -> u32 {
    4
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Rule {
    Div,
    Div2,
    Mul,
    Pow,
    Lerp,
    Interval,
    /// The car physics step (1/60 s, two per frame at 30): x / (k / 2) once
    /// one step per frame isn't enough (above 60), else x.
    Step,
    /// x * (k / 2) above 60 (the step rate, 1 / step).
    StepMul,
    /// No rescale: the game's frame tick (scene manager, main thread), used
    /// by the frame probe.
    Frame,
}

impl Rule {
    fn parse(s: &str) -> Option<Rule> {
        Some(match s {
            "div" => Rule::Div,
            "div2" => Rule::Div2,
            "mul" => Rule::Mul,
            "pow" => Rule::Pow,
            "lerp" => Rule::Lerp,
            "interval" => Rule::Interval,
            "step" => Rule::Step,
            "step_mul" => Rule::StepMul,
            "frame" => Rule::Frame,
            _ => return None,
        })
    }

    pub fn apply_f(self, x: f64, k: f64) -> f64 {
        match self {
            Rule::Div => x / k,
            Rule::Div2 => x / (k * k),
            Rule::Mul => x * k,
            Rule::Pow => x.powf(1.0 / k),
            Rule::Lerp => 1.0 - (1.0 - x).powf(1.0 / k),
            Rule::Interval => {
                if k > 1.0 {
                    1.0
                } else {
                    x
                }
            }
            Rule::Step => x / (k / 2.0).max(1.0),
            Rule::StepMul => x * (k / 2.0).max(1.0),
            Rule::Frame => x,
        }
    }

    pub fn apply_i(self, x: i64, k: f64) -> i64 {
        let y = self.apply_f(x as f64, k).round() as i64;
        if x != 0 && y == 0 { x.signum() } else { y }
    }
}

#[derive(Clone, Copy, Debug)]
struct Site {
    rule: Rule,
    word: u32,
    /// Below this rate the site is left alone.
    min_rate: u32,
    /// `Some(r)`: rescale gpr r (r < 32) or fpr r - 32 instead.
    reg: Option<u8>,
}

/// The rate the game runs at now (the chosen one, or the menu cap).
pub fn rate() -> u32 {
    RATE.load(Ordering::Relaxed)
}

/// The rate for `scene`: the chosen one in a race, else at most the menu cap.
fn target(scene: u32) -> u32 {
    let chosen = CHOSEN.load(Ordering::Relaxed);
    let cap = MENU_CAP.load(Ordering::Relaxed);
    if cap == 0 || scene == SCENE_RACE { chosen } else { chosen.min(cap) }
}

/// The Menu limit: every scene but a race runs at most at `cap` frames/s
/// (0: no cap). Takes effect at the next frame tick.
pub fn set_menu_cap(cap: u32) {
    MENU_CAP.store(if RATES.contains(&cap) { cap } else { 0 }, Ordering::Relaxed);
}

/// `ITC_MENU_RATE` (30, 60, 120, 240, or off) over the saved Menu limit.
pub fn menu_cap_from_env(setting: u32) -> u32 {
    match std::env::var("ITC_MENU_RATE").ok().as_deref().map(str::trim) {
        Some("off" | "0") => 0,
        Some(v) => parse_rate(v).unwrap_or(setting),
        None => setting,
    }
}

pub fn k() -> f64 {
    rate() as f64 / BASE as f64
}

/// Frames per second → the vblank rate our vblank thread runs at: 60 at the
/// game's own rate (presentation interval 2), else one vblank per frame.
pub fn vblank_hz() -> u64 {
    if rate() == BASE { 60 } else { rate() as u64 }
}

pub fn parse_rate(s: &str) -> Option<u32> {
    let r: u32 = s.trim().parse().ok()?;
    RATES.contains(&r).then_some(r)
}

/// At startup, after the image is loaded and before the entry runs.
pub fn init(setting: u32, menu_cap: u32) {
    set_menu_cap(menu_cap_from_env(menu_cap));
    let env = std::env::var("ITC_FRAMERATE").ok();
    let rate = match env.as_deref().map(|v| (v, parse_rate(v))) {
        Some((_, Some(r))) => r,
        Some((v, None)) => {
            tracing::warn!("[framerate] ITC_FRAMERATE={v}: not one of {RATES:?}; using {setting}");
            setting
        }
        None => setting,
    };
    RATE.store(rate, Ordering::Relaxed);
    CHOSEN.store(rate, Ordering::Relaxed);
    let probing = probe::init() | super::watch_write::init() | super::frame_scan::init();
    let table: Table = match toml::from_str(TABLE) {
        Ok(t) => t,
        Err(e) => {
            tracing::error!("[framerate] config/framerate.toml: {e}; staying at {BASE}");
            RATE.store(BASE, Ordering::Relaxed);
            return;
        }
    };
    if rate != BASE && std::env::var_os("ITC_NO_GAME_FIXES").is_some() {
        tracing::warn!("[framerate] ITC_NO_GAME_FIXES also leaves out the frame-rate patches");
        RATE.store(BASE, Ordering::Relaxed);
    }
    if std::env::var_os("ITC_NO_GAME_FIXES").is_some() {
        if probing {
            let sites = table
                .insn
                .iter()
                .filter(|i| i.rule == "frame")
                .map(|i| (i.addr, Site { rule: Rule::Frame, word: unsafe { crate::memory::ld32(i.addr) }, min_rate: 0, reg: None }))
                .collect();
            let _ = SITES.set(sites);
            abi::set_insn_hook(insn_hook);
        }
        return;
    }
    {
        let mut data = DATA.lock().unwrap();
        for d in &table.data {
            let Some(rule) = Rule::parse(&d.rule) else {
                tracing::warn!("[framerate] data {:08X}: unknown rule {}", d.addr, d.rule);
                continue;
            };
            for n in 0..d.count {
                let a = d.addr + n * d.stride;
                if !crate::memory::readable(a) {
                    tracing::warn!("[framerate] data {a:08X}: not mapped");
                    continue;
                }
                let orig = unsafe { if d.r#type == "f64" { crate::memory::ld64(a) } else { read_data(a, &d.r#type) } };
                data.push((a, d.r#type.clone(), rule, orig));
            }
        }
    }
    // ITC_FRAMERATE_SKIP=addr,...: leave these sites alone (bisecting).
    let skip: Vec<u32> = std::env::var("ITC_FRAMERATE_SKIP")
        .unwrap_or_default()
        .split(',')
        .filter_map(|v| u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok())
        .collect();
    let mut sites = HashMap::new();
    for i in &table.insn {
        if skip.contains(&i.addr) {
            tracing::info!("[framerate] insn {:08X}: skipped (ITC_FRAMERATE_SKIP)", i.addr);
            continue;
        }
        let Some(rule) = Rule::parse(&i.rule) else {
            tracing::warn!("[framerate] insn {:08X}: unknown rule {}", i.addr, i.rule);
            continue;
        };
        let word = unsafe { crate::memory::ld32(i.addr) };
        let min_rate = i.min_rate.unwrap_or(0);
        let reg = match (i.reg, i.freg) {
            (Some(r), _) if r < 32 => Some(r),
            (None, Some(f)) if f < 32 => Some(32 + f),
            (None, None) => None,
            _ => {
                tracing::warn!("[framerate] insn {:08X}: bad reg/freg", i.addr);
                continue;
            }
        };
        if reg.is_none() && kind(word).is_none() {
            tracing::warn!("[framerate] insn {:08X}: {word:08X} isn't an instruction the hook can rescale", i.addr);
            continue;
        }
        sites.insert(i.addr, Site { rule, word, min_rate, reg });
    }
    let n = sites.len();
    let _ = SITES.set(sites);
    abi::set_insn_hook(insn_hook);
    let rate = self::rate();
    let patched = apply_data(rate);
    if rate == BASE {
        tracing::info!("[framerate] {BASE} frames/s (the game's own rate); {n} sites ready for another");
    } else {
        tracing::info!("[framerate] {rate} frames/s (k = {}): {patched} data words rescaled, {n} instruction sites", k());
    }
}

/// Asks for another rate (the overlay's Frame limit); it takes effect at the
/// game's next frame tick. False if the rate can't change (ITC_NO_GAME_FIXES,
/// or not one of RATES).
pub fn set_rate(rate: u32) -> bool {
    if !RATES.contains(&rate) || SITES.get().is_none_or(|s| !s.values().any(|s| s.rule == Rule::Interval)) {
        return false;
    }
    PENDING.store(rate, Ordering::Release);
    true
}

/// Pads seen by the constructor, given the repeat timing for `k`.
fn rescale_pads(k: f64) -> usize {
    let pads = PADS.lock().unwrap();
    let mut n = 0;
    for &p in pads.iter() {
        // Still a pad (not freed and reused)?
        if crate::memory::readable(p) && PAD_VTABLES.contains(&unsafe { crate::memory::ld32(p) }) {
            unsafe {
                crate::memory::st32(p + 0x114, Rule::Mul.apply_i(20, k) as u32);
                crate::memory::st32(p + 0x118, Rule::Mul.apply_i(4, k) as u32);
            }
            n += 1;
        }
    }
    n
}

/// `ITC_FRAMERATE_SWITCH=rate@frame,...` (tests): `set_rate(rate)` once
/// `frame` frames have been presented, as the overlay would.
fn scheduled_switches() {
    static PLAN: std::sync::Mutex<Option<Vec<(u64, u32)>>> = std::sync::Mutex::new(None);
    let mut plan = PLAN.lock().unwrap();
    let plan = plan.get_or_insert_with(|| {
        let mut v: Vec<(u64, u32)> = std::env::var("ITC_FRAMERATE_SWITCH")
            .unwrap_or_default()
            .split(',')
            .filter_map(|e| {
                let (r, f) = e.split_once('@')?;
                Some((f.trim().parse().ok()?, parse_rate(r)?))
            })
            .collect();
        v.sort();
        v.reverse();
        v
    });
    while plan.last().is_some_and(|&(f, _)| crate::gpu::frames() >= f) {
        let (_, r) = plan.pop().unwrap();
        set_rate(r);
    }
}

/// Main thread, at the frame tick: a pending rate takes effect.
fn apply_pending() {
    scheduled_switches();
    let chosen = PENDING.swap(0, Ordering::AcqRel);
    if chosen != 0 {
        CHOSEN.store(chosen, Ordering::Relaxed);
    }
    let scene = unsafe { crate::memory::ld32(SCENE) };
    if LAST_SCENE.swap(scene, Ordering::Relaxed) != scene {
        tracing::info!("[framerate] scene {scene} at game frame {}", GAME_FRAMES.load(Ordering::Relaxed));
    }
    let rate = target(scene);
    if rate == self::rate() {
        return;
    }
    let old = self::rate();
    RATE.store(rate, Ordering::Release);
    apply_data(rate);
    let gfx = GFX.load(Ordering::Acquire);
    if gfx != 0 {
        // The game's vblank wait: 2 at 30, 1 above (what its init stores for
        // the interval the site sets). D3D's own PresentationInterval is
        // immediate (0x80000000) at every rate, so it stays.
        unsafe { crate::memory::st32(gfx + 0x130, Rule::Interval.apply_i(2, k()) as u32) };
    }
    let pads = rescale_pads(k());
    tracing::info!("[framerate] {old} -> {rate} frames/s (k = {}; {pads} pads)", k());
}

/// Writes every data site for `rate` from its original value; how many.
fn apply_data(rate: u32) -> usize {
    let k = rate as f64 / BASE as f64;
    let data = DATA.lock().unwrap();
    for (a, ty, rule, orig) in data.iter() {
        unsafe {
            if ty == "f64" {
                crate::memory::st64(*a, *orig);
            } else {
                write_data(*a, ty, *orig as u32);
            }
            if rate != BASE {
                patch_data(*a, ty, *rule, k);
            }
        }
    }
    data.len()
}

unsafe fn read_data(a: u32, ty: &str) -> u64 {
    unsafe { if ty.ends_with("16") { crate::memory::ld16(a) as u64 } else { crate::memory::ld32(a) as u64 } }
}

unsafe fn write_data(a: u32, ty: &str, v: u32) {
    unsafe {
        if ty.ends_with("16") {
            crate::memory::st16(a, v as u16)
        } else {
            crate::memory::st32(a, v)
        }
    }
}

unsafe fn patch_data(a: u32, ty: &str, rule: Rule, k: f64) {
    use crate::memory::{ld16, ld32, ld64, st16, st32, st64};
    unsafe {
        match ty {
            "f32" => {
                let x = f32::from_bits(ld32(a)) as f64;
                st32(a, (rule.apply_f(x, k) as f32).to_bits());
            }
            "f64" => {
                let x = f64::from_bits(ld64(a));
                st64(a, rule.apply_f(x, k).to_bits());
            }
            "u32" | "i32" => {
                let x = ld32(a) as i32 as i64;
                st32(a, rule.apply_i(x, k) as u32);
            }
            "u16" | "i16" => {
                let x = if ty == "u16" { ld16(a) as i64 } else { ld16(a) as i16 as i64 };
                st16(a, rule.apply_i(x, k) as u16);
            }
            _ => tracing::warn!("[framerate] data {a:08X}: unknown type {ty}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// addi/li rD,rA,simm.
    Addi,
    /// mulli rD,rA,simm.
    Mulli,
    /// cmpwi crD,rA,simm.
    Cmpi,
    /// cmplwi crD,rA,uimm.
    Cmpli,
    /// lfs/lfsu/lfsx (single) into frD.
    LoadF32,
    /// lfd/lfdu into frD.
    LoadF64,
    /// lwz/lwzx into rD (an integer).
    LoadI32,
}

fn kind(w: u32) -> Option<Kind> {
    Some(match w >> 26 {
        14 => Kind::Addi,
        7 => Kind::Mulli,
        11 => Kind::Cmpi,
        10 => Kind::Cmpli,
        48 | 49 => Kind::LoadF32,
        50 | 51 => Kind::LoadF64,
        32 | 33 => Kind::LoadI32,
        31 => match (w >> 1) & 0x3FF {
            535 | 567 => Kind::LoadF32,
            599 | 631 => Kind::LoadF64,
            23 | 55 => Kind::LoadI32,
            _ => return None,
        },
        _ => return None,
    })
}

unsafe extern "C-unwind" fn insn_hook(ctx: &mut PpcContext, addr: u32) {
    let Some(site) = SITES.get().and_then(|s| s.get(&addr)) else { return };
    if site.rule == Rule::Frame {
        apply_pending();
        let n = GAME_FRAMES.fetch_add(1, Ordering::Relaxed);
        tick_script_clock();
        super::watch_write::frame(n);
        super::frame_scan::frame(n);
        return probe::frame();
    }
    if site.rule == Rule::Interval {
        GFX.store(ctx.r[27] as u32, Ordering::Release);
    }
    if addr == PAD_CTOR_SITE {
        let p = ctx.r[31] as u32;
        let mut pads = PADS.lock().unwrap();
        if !pads.contains(&p) {
            pads.push(p);
        }
    }
    let rate = rate();
    if rate == BASE || rate < site.min_rate {
        return;
    }
    let k = k();
    if let Some(r) = site.reg {
        let r = r as usize;
        if r < 32 {
            ctx.r[r] = site.rule.apply_i(ctx.r[r] as u32 as i32 as i64, k) as u32 as u64;
        } else {
            ctx.f[r - 32] = site.rule.apply_f(ctx.f[r - 32], k) as f32 as f64;
        }
        return;
    }
    let w = site.word;
    let d = ((w >> 21) & 31) as usize;
    let a = ((w >> 16) & 31) as usize;
    let simm = w as u16 as i16 as i64;
    match kind(w).unwrap() {
        Kind::Addi => {
            let s = site.rule.apply_i(simm, k);
            ctx.r[d] = ctx.r[d].wrapping_sub(simm as u64).wrapping_add(s as u64);
        }
        Kind::Mulli => {
            if simm != 0 {
                let s = site.rule.apply_i(simm, k);
                let src = (ctx.r[d] as i64).wrapping_div(simm);
                ctx.r[d] = src.wrapping_mul(s) as u64;
            }
        }
        Kind::Cmpi => {
            let crf = (w >> 23) & 7;
            let l64 = (w >> 21) & 1 != 0;
            let x = if l64 { ctx.r[a] as i64 } else { ctx.r[a] as i32 as i64 };
            ctx.cr[crf as usize] = abi::cr::cmps(x, site.rule.apply_i(simm, k), ctx.xer.so);
        }
        Kind::Cmpli => {
            let crf = (w >> 23) & 7;
            let l64 = (w >> 21) & 1 != 0;
            let x = if l64 { ctx.r[a] } else { ctx.r[a] as u32 as u64 };
            let imm = site.rule.apply_i((w & 0xFFFF) as i64, k) as u64;
            ctx.cr[crf as usize] = abi::cr::cmpu(x, imm, ctx.xer.so);
        }
        Kind::LoadF32 => ctx.f[d] = site.rule.apply_f(ctx.f[d], k) as f32 as f64,
        Kind::LoadF64 => ctx.f[d] = site.rule.apply_f(ctx.f[d], k),
        Kind::LoadI32 => ctx.r[d] = site.rule.apply_i(ctx.r[d] as u32 as i32 as i64, k) as u32 as u64,
    }
}

/// ITC_FRAME_PROBE=path,...: at every game frame (the scene manager's tick,
/// on the main thread, so a consistent point in the frame), one CSV line in
/// `ITC_FRAME_PROBE_FILE` (default `probe.csv` in the working directory): the frame number, game time in seconds
/// (frame / rate), wall time since the first frame, then each value. Paths
/// as ITC_PEEK: `826C2E34*40#3` follows the pointer at 826C2E34 and reads
/// three words from +0x40; a `:x` suffix logs hex instead of a float, `:i`
/// a signed integer.
mod probe {
    use std::io::Write;
    use std::sync::Mutex;
    use std::time::Instant;

    struct Probe {
        paths: Vec<(Vec<u32>, char)>,
        out: std::io::BufWriter<std::fs::File>,
        frame: u64,
        start: Option<Instant>,
    }

    static PROBE: Mutex<Option<Probe>> = Mutex::new(None);

    pub fn init() -> bool {
        let Ok(spec) = std::env::var("ITC_FRAME_PROBE") else { return false };
        let file = std::env::var("ITC_FRAME_PROBE_FILE").unwrap_or_else(|_| "probe.csv".into());
        let hex = |p: &str| u32::from_str_radix(p.trim().trim_start_matches("0x"), 16).ok();
        let mut paths = Vec::new();
        let mut header = String::from("frame,t,wall,presented,script");
        for s in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            let (s, fmt) = match s.rsplit_once(':') {
                Some((p, f)) if f.len() == 1 => (p, f.chars().next().unwrap()),
                _ => (s, 'f'),
            };
            let (path, n) = match s.split_once('#') {
                Some((p, n)) => (p, n.parse::<u32>().unwrap_or(1)),
                None => (s, 1),
            };
            let Some(parts) = path.split('*').map(hex).collect::<Option<Vec<u32>>>() else {
                tracing::warn!("[probe] bad path {s}");
                continue;
            };
            for i in 0..n {
                let mut p = parts.clone();
                *p.last_mut().unwrap() += i * 4;
                header.push_str(&format!(",{path}+{:X}", i * 4));
                paths.push((p, fmt));
            }
        }
        let f = match std::fs::File::create(&file) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("[probe] {file}: {e}");
                return false;
            }
        };
        let mut out = std::io::BufWriter::new(f);
        let _ = writeln!(out, "{header}");
        tracing::info!("[probe] {} values per game frame to {file}", paths.len());
        *PROBE.lock().unwrap() = Some(Probe { paths, out, frame: 0, start: None });
        true
    }

    fn read(a: u32) -> Option<u32> {
        (a & 3 == 0 && crate::memory::readable(a)).then(|| unsafe { crate::memory::ld32(a) })
    }

    pub fn frame() {
        let mut g = PROBE.lock().unwrap();
        let Some(p) = g.as_mut() else { return };
        let now = Instant::now();
        let start = *p.start.get_or_insert(now);
        let mut line = format!(
            "{},{:.4},{:.4},{},{}",
            p.frame,
            p.frame as f64 / super::rate() as f64,
            (now - start).as_secs_f64(),
            crate::gpu::frames(),
            super::script_frame()
        );
        for (path, fmt) in &p.paths {
            let mut a = Some(path[0]);
            for off in &path[1..] {
                a = a.and_then(read).map(|v| v.wrapping_add(*off));
            }
            match (a.and_then(read), fmt) {
                (None, _) => line.push_str(","),
                (Some(v), 'x') => line.push_str(&format!(",{v:08X}")),
                (Some(v), 'i') => line.push_str(&format!(",{}", v as i32)),
                (Some(v), _) => line.push_str(&format!(",{}", f32::from_bits(v))),
            }
        }
        let _ = writeln!(p.out, "{line}");
        if p.frame % 30 == 0 {
            let _ = p.out.flush();
        }
        p.frame += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        assert_eq!(Rule::Div.apply_f(1.0 / 30.0, 2.0), 1.0 / 60.0);
        assert_eq!(Rule::Mul.apply_i(60, 2.0), 120);
        assert_eq!(Rule::Div.apply_i(1, 4.0), 1, "a non-zero count stays non-zero");
        assert_eq!(Rule::Interval.apply_i(2, 2.0), 1);
        assert_eq!(Rule::Interval.apply_i(2, 1.0), 2);
        let p = Rule::Pow.apply_f(0.81, 2.0);
        assert!((p - 0.9).abs() < 1e-12);
        let l = Rule::Lerp.apply_f(0.19, 2.0);
        assert!((l - 0.1).abs() < 1e-12);
        // Two steps of the scaled blend equal one of the original.
        let (mut x, target) = (0.0f64, 1.0);
        for _ in 0..2 {
            x += (target - x) * l;
        }
        assert!((x - 0.19).abs() < 1e-12);
        // The physics step: unchanged up to 60, halved at 120.
        assert_eq!(Rule::Step.apply_f(1.0 / 60.0, 2.0), 1.0 / 60.0);
        assert_eq!(Rule::Step.apply_f(1.0 / 60.0, 4.0), 1.0 / 120.0);
        assert_eq!(Rule::StepMul.apply_f(60.0, 8.0), 240.0);
        // Two steps per frame at 30, one above.
        assert_eq!(Rule::Div.apply_i(2, 2.0), 1);
        assert_eq!(Rule::Div.apply_i(2, 4.0), 1);
    }

    #[test]
    fn table_parses_and_kinds_decode() {
        let t: Table = toml::from_str(TABLE).expect("config/framerate.toml");
        for i in &t.insn {
            assert!(Rule::parse(&i.rule).is_some(), "{:08X}: rule {}", i.addr, i.rule);
        }
        for d in &t.data {
            assert!(Rule::parse(&d.rule).is_some(), "{:08X}: rule {}", d.addr, d.rule);
        }
        assert_eq!(kind(0x38C00002), Some(Kind::Addi)); // li r6,2
        assert_eq!(kind(0x2C0B001E), Some(Kind::Cmpi)); // cmpwi r11,0x1E
        assert_eq!(kind(0xC1AB29EC), Some(Kind::LoadF32)); // lfs f13,0x29EC(r11)
    }
}
