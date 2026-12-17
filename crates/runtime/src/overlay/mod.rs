//! The runtime's in-game overlay (design: docs/plans/overlay.md): a stats
//! panel, the F1 panel (Settings, Achievements) and achievement toasts,
//! drawn over the presented frame.
//!
//! - F1 in the window, or Back+Start held 0.5 s on a pad, opens and
//!   closes the panel; while it's open the game sees no pad or keyboard.
//! - Nothing is built or drawn when nothing is visible.
//! - `ITC_OVERLAY=stats[:compact|:full],panel[=settings|achievements],toast`
//!   forces elements on (headless checks); `ITC_DUMP_FRAMES` dumps then
//!   carry the overlay (CPU raster), at `ITC_OVERLAY_SIZE=WxH` if set (the
//!   frame letterboxed into that size, as the window does).
//! - `ITC_UNLOCK_ACHIEVEMENT=id[,id...][@frame]` unlocks achievements at a
//!   presented frame (default 300), for testing the toast.

pub mod achievements;
pub mod draw;
pub mod icons;
pub mod layout;
pub mod paint;
pub mod raster;
pub mod settings;
pub mod stats;
pub mod text;
pub mod ui;
pub mod vk;

use crate::gpu::cp::Frame;
use crate::input::{Pad, buttons};
use achievements::{Achievement, Achievements, Phase, Toast};
use draw::{Atlas, DrawList, Rect};
use layout::Layout;
use paint::Painter;
use settings::{Settings, StatsMode};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use ui::{Filter, Hit, Tab};

static STATE: Mutex<Option<Overlay>> = Mutex::new(None);
/// The panel is open: pads and keyboard don't reach the game.
static CAPTURE: AtomicBool = AtomicBool::new(false);
/// Buttons held when the panel closed: kept from the game until released.
static SUPPRESS: AtomicU32 = AtomicU32::new(0);
/// VSync changed: the window recreates its swapchain.
static VSYNC_DIRTY: AtomicBool = AtomicBool::new(false);
static VSYNC: AtomicBool = AtomicBool::new(true);
/// Settings › Window: borderless full screen, and whether the window has
/// to follow a change.
static BORDERLESS: AtomicBool = AtomicBool::new(false);
static WINDOW_DIRTY: AtomicBool = AtomicBool::new(false);

fn now_ms() -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    ORIGIN.get_or_init(Instant::now).elapsed().as_millis() as u64
}

#[derive(Default, Clone, Copy)]
struct Forced {
    /// Some(None): the resolution's default variant.
    stats: Option<Option<StatsMode>>,
    panel: Option<Tab>,
    toast: bool,
}

fn parse_forced(v: &str) -> Forced {
    let mut f = Forced::default();
    for part in v.split(',').map(str::trim) {
        let (name, arg) = part.split_once(['=', ':']).unwrap_or((part, ""));
        match name {
            "stats" => {
                f.stats = Some(match arg {
                    "compact" => Some(StatsMode::Compact),
                    "full" | "expanded" => Some(StatsMode::Full),
                    _ => None,
                })
            }
            "panel" => f.panel = Some(if arg.starts_with("ach") { Tab::Achievements } else { Tab::Settings }),
            "toast" => f.toast = true,
            "" => {}
            other => tracing::warn!("[overlay] ITC_OVERLAY: unknown element {other:?}"),
        }
    }
    f
}

struct Gamepad {
    prev: u16,
    combo_since: Option<Instant>,
    combo_fired: bool,
    repeat_at: Option<Instant>,
}

pub struct Overlay {
    user: Option<PathBuf>,
    settings: Settings,
    /// The Frame limit last applied (or loaded).
    frame_limit_applied: settings::FrameLimit,
    menu_limit_applied: settings::MenuLimit,
    panel_open: bool,
    tab: Tab,
    focus: [usize; 2],
    scroll: [f32; 2],
    follow_focus: bool,
    filter: Filter,
    forced: Forced,
    atlas: Atlas,
    list: DrawList,
    hits: Vec<(Rect, Hit)>,
    rows: usize,
    sampler: stats::Sampler,
    achievements: Achievements,
    pad_hints: bool,
    scale: f32,
    mouse: Option<(f32, f32)>,
    gamepad: Gamepad,
    unlock_at: Option<(u64, Vec<u16>)>,
}

impl Default for Overlay {
    fn default() -> Overlay {
        let forced = std::env::var("ITC_OVERLAY").map(|v| parse_forced(&v)).unwrap_or_default();
        let unlock_at = std::env::var("ITC_UNLOCK_ACHIEVEMENT").ok().map(|v| {
            let (ids, at) = v.split_once('@').map_or((v.as_str(), 300), |(a, b)| (a, b.parse().unwrap_or(300)));
            (at, ids.split(',').filter_map(|s| s.trim().parse().ok()).collect())
        });
        Overlay {
            user: None,
            settings: Settings::default(),
            frame_limit_applied: Default::default(),
            menu_limit_applied: Default::default(),
            panel_open: false,
            tab: forced.panel.unwrap_or(Tab::Settings),
            focus: [1, 0],
            scroll: [0.0; 2],
            follow_focus: true,
            filter: Filter::All,
            forced,
            atlas: Atlas::default(),
            list: DrawList::default(),
            hits: Vec::new(),
            rows: ui::ROWS.len(),
            sampler: stats::Sampler::default(),
            achievements: Achievements::default(),
            pad_hints: false,
            scale: 0.0,
            mouse: None,
            gamepad: Gamepad { prev: 0, combo_since: None, combo_fired: false, repeat_at: None },
            unlock_at,
        }
    }
}

fn with<R>(f: impl FnOnce(&mut Overlay) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Overlay::default))
}

/// At startup: settings from `<user>/settings.toml`, this profile's unlocks.
pub fn init(user: &Path) {
    with(|o| {
        o.settings = Settings::load(user);
        o.frame_limit_applied = o.settings.frame_limit;
        o.menu_limit_applied = o.settings.menu_limit;
        o.settings.apply_audio(true);
        o.settings.apply_msaa();
        o.settings.apply_resolution();
        VSYNC.store(o.settings.vsync, Ordering::Relaxed);
        BORDERLESS.store(o.settings.window == settings::WindowMode::Borderless, Ordering::Relaxed);
        o.achievements.set_profile(user, crate::xam::XUID);
        o.user = Some(user.to_path_buf());
        if o.forced.stats.is_some() || o.forced.panel.is_some() || o.forced.toast {
            tracing::info!("[overlay] ITC_OVERLAY forces elements on");
        }
    });
}

/// The stored Frame limit (read at startup by game::framerate).
pub fn frame_limit_setting() -> u32 {
    with(|o| o.settings.frame_limit.rate())
}

/// The stored Menu limit in frames/s, 0 for none (read at startup).
pub fn menu_limit_setting() -> u32 {
    with(|o| o.settings.menu_limit.cap())
}

/// The title's achievements (loader, from the XEX's XDBF).
pub fn set_achievements(list: Vec<Achievement>) {
    with(|o| o.achievements.set_list(list));
}

/// XUserWriteAchievements (XAM message 0xB0025) and the debug env.
pub fn unlock_achievement(id: u16) {
    unlock_achievement_from(id, true);
}

/// An unlock with a toast or without (one earned before, found in a save).
pub fn unlock_achievement_from(id: u16, toast: bool) {
    let now = now_ms();
    with(|o| o.achievements.unlock(id, now, toast));
}

/// A game swap (command processor thread).
pub fn on_present(frame: u64) {
    stats::frame_presented();
    let due = with(|o| match &o.unlock_at {
        Some((at, _)) if frame >= *at => o.unlock_at.take().map(|(_, ids)| ids),
        _ => None,
    });
    for id in due.unwrap_or_default() {
        unlock_achievement(id);
    }
}

/// The window's swapchain should use FIFO (VSync) — Some when it changed.
pub fn take_vsync_change() -> Option<bool> {
    VSYNC_DIRTY.swap(false, Ordering::AcqRel).then(|| VSYNC.load(Ordering::Relaxed))
}

pub fn vsync() -> bool {
    VSYNC.load(Ordering::Relaxed)
}

/// The window should go borderless full screen (true) or back to a window:
/// Some when Settings › Window changed.
pub fn take_window_change() -> Option<bool> {
    WINDOW_DIRTY.swap(false, Ordering::AcqRel).then(|| BORDERLESS.load(Ordering::Relaxed))
}

/// Whether the window is to be borderless full screen (at startup).
pub fn borderless() -> bool {
    BORDERLESS.load(Ordering::Relaxed)
}

/// Alt+Enter or F11: switches Settings › Window (and saves it).
pub fn toggle_window() {
    with(|o| o.toggle_window());
}

pub fn is_open() -> bool {
    CAPTURE.load(Ordering::Relaxed)
}

/// What the game sees of a pad: nothing while the panel is open, and not
/// the buttons that were down when it closed until they're released.
pub fn filter_pad(port: u32, mut pad: Pad) -> Pad {
    if CAPTURE.load(Ordering::Relaxed) {
        return Pad::default();
    }
    if port == 0 {
        let s = SUPPRESS.load(Ordering::Relaxed) as u16;
        if s != 0 {
            let still = s & pad.buttons;
            SUPPRESS.store(still as u32, Ordering::Relaxed);
            pad.buttons &= !still;
        }
    }
    pad
}

impl Overlay {
    #[cfg(test)]
    fn set_open(&mut self, open: bool) {
        self.set_open_by(open, "");
    }

    /// Opens or closes the panel; `by` (the key, button or click) goes in
    /// the log line.
    fn set_open_by(&mut self, open: bool, by: &str) {
        if self.panel_open == open {
            return;
        }
        self.panel_open = open;
        CAPTURE.store(open, Ordering::Relaxed);
        if !open {
            SUPPRESS.store(0xFFFF, Ordering::Relaxed);
        }
        self.follow_focus = true;
        let by = if by.is_empty() { String::new() } else { format!(" ({by})") };
        tracing::info!("[overlay] panel {}{by}", if open { "opened" } else { "closed" });
    }

    fn tab_index(&self) -> usize {
        (self.tab == Tab::Achievements) as usize
    }

    fn switch_tab(&mut self, dir: i32) {
        let _ = dir; // two tabs: either direction flips
        self.tab = if self.tab == Tab::Settings { Tab::Achievements } else { Tab::Settings };
        self.follow_focus = true;
    }

    fn move_focus(&mut self, d: i32) {
        let t = self.tab_index();
        let max = self.rows.max(1) as i32 - 1;
        self.focus[t] = (self.focus[t] as i32 + d).clamp(0, max) as usize;
        self.follow_focus = true;
    }

    fn settings_changed(&mut self) {
        // The Frame limit applies at the game's next frame tick; only when it
        // changed, so another setting doesn't undo an ITC_FRAMERATE override.
        if self.frame_limit_applied != self.settings.frame_limit {
            self.frame_limit_applied = self.settings.frame_limit;
            crate::game::framerate::set_rate(self.settings.frame_limit.rate());
        }
        if self.menu_limit_applied != self.settings.menu_limit {
            self.menu_limit_applied = self.settings.menu_limit;
            crate::game::framerate::set_menu_cap(self.settings.menu_limit.cap());
        }
        self.settings.apply_audio(false);
        self.settings.apply_msaa();
        self.settings.apply_resolution();
        if VSYNC.swap(self.settings.vsync, Ordering::Relaxed) != self.settings.vsync {
            VSYNC_DIRTY.store(true, Ordering::Release);
        }
        let borderless = self.settings.window == settings::WindowMode::Borderless;
        if BORDERLESS.swap(borderless, Ordering::Relaxed) != borderless {
            WINDOW_DIRTY.store(true, Ordering::Release);
        }
        if let Some(u) = &self.user {
            self.settings.save(u);
        }
    }

    fn toggle_window(&mut self) {
        use settings::WindowMode;
        self.settings.window = if self.settings.window == WindowMode::Borderless { WindowMode::Windowed } else { WindowMode::Borderless };
        tracing::info!("[overlay] window: {:?}", self.settings.window);
        self.settings_changed();
    }

    /// Left/right (dx) or activate (dx = 0) on the focused row.
    fn change(&mut self, dx: i32) {
        let t = self.tab_index();
        let row = self.focus[t];
        if self.tab == Tab::Achievements {
            if row == 0 {
                let order = [Filter::All, Filter::Unlocked, Filter::Locked];
                let i = order.iter().position(|f| *f == self.filter).unwrap_or(0) as i32;
                let n = if dx == 0 { (i + 1) % 3 } else { (i + dx).clamp(0, 2) };
                self.filter = order[n as usize];
            }
            return;
        }
        let Some(def) = ui::ROWS.get(row) else { return };
        match def.kind {
            ui::Kind::Slider => {
                let (_, v, min, max, step) = ui::slider(&self.settings, row);
                let nv = (v as i32 + dx * step as i32).clamp(min as i32, max as i32) as u32;
                ui::set_slider(&mut self.settings, row, nv);
            }
            ui::Kind::Toggle => self.settings.vsync = !self.settings.vsync,
            ui::Kind::Seg(_) | ui::Kind::Corner => {
                let n = ui::seg_count(row) as i32;
                let i = ui::seg_index(&self.settings, row) as i32;
                let ni = if dx == 0 { (i + 1) % n } else { (i + dx).clamp(0, n - 1) };
                ui::set_seg(&mut self.settings, row, ni as usize);
            }
            ui::Kind::Action => return,
        }
        self.settings_changed();
    }

    fn click(&mut self, x: f32, y: f32) {
        let Some((_, hit)) = self.hits.iter().rev().find(|(r, h)| *h != Hit::Content && r.contains(x, y)).copied() else { return };
        let t = self.tab_index();
        match hit {
            Hit::Close => self.set_open_by(false, "click"),
            Hit::Tab(tab) => {
                if self.tab != tab {
                    self.switch_tab(1);
                }
            }
            Hit::Row(i) | Hit::AchRow(i) => self.focus[t] = i,
            Hit::Seg(i, k) => {
                self.focus[t] = i;
                ui::set_seg(&mut self.settings, i, k);
                self.settings_changed();
            }
            Hit::Toggle(i) => {
                self.focus[t] = i;
                self.settings.vsync = !self.settings.vsync;
                self.settings_changed();
            }
            Hit::Slider(i, tx, tw) => {
                self.focus[t] = i;
                let (_, _, min, max, step) = ui::slider(&self.settings, i);
                let frac = ((x - tx) / tw).clamp(0.0, 1.0);
                let v = min as f32 + frac * (max - min) as f32;
                ui::set_slider(&mut self.settings, i, ((v / step as f32).round() * step as f32) as u32);
                self.settings_changed();
            }
            Hit::Chip(f) => {
                self.focus[t] = 0;
                self.filter = f;
            }
            Hit::Content => {}
        }
    }

    fn hover(&self) -> Option<Hit> {
        let (x, y) = self.mouse?;
        self.hits.iter().rev().find(|(r, h)| *h != Hit::Content && r.contains(x, y)).map(|(_, h)| *h)
    }

    fn panel_visible(&self) -> bool {
        self.panel_open || self.forced.panel.is_some()
    }

    /// Fills the draw list for a w x h target; false when nothing shows.
    fn build(&mut self, width: u32, height: u32) -> bool {
        for _ in 0..2 {
            let generation = self.atlas.generation;
            let shown = self.build_once(width, height);
            if !shown || self.atlas.generation == generation {
                return shown;
            }
            // The atlas filled up and was emptied mid-build: once more.
        }
        true
    }

    fn build_once(&mut self, width: u32, height: u32) -> bool {
        self.list.clear();
        let l = Layout::new(width, height, self.settings.ui_scale);
        if l.s != self.scale {
            // New pixel sizes: drop the old glyphs and icons.
            if self.scale != 0.0 {
                self.atlas.reset();
            }
            self.scale = l.s;
        }
        let now = now_ms();
        let toast = self.achievements.toasts.state(now).or_else(|| {
            if !self.forced.toast {
                return None;
            }
            // The design's static state, with the newest unlock or the first achievement.
            let a = self.achievements.unlocked.iter().max_by_key(|(_, t)| **t).and_then(|(id, _)| self.achievements.get(*id)).or(self.achievements.list.first());
            let t = a.map_or(Toast { id: 0, name: "Inner Loop Regular".into(), points: 20 }, |a| Toast { id: a.id, name: a.name.clone(), points: a.gamerscore });
            Some((t, Phase::Hold(0.62), 1000))
        });
        let stats_mode = match self.forced.stats {
            Some(m) => Some(m.unwrap_or(l.default_stats())),
            None => (self.settings.show_stats != StatsMode::Off).then_some(self.settings.show_stats),
        };
        let panel = self.panel_visible();
        if !panel && stats_mode.is_none() && toast.is_none() {
            return false;
        }
        if let Some(t) = self.forced.panel {
            if !self.panel_open {
                self.tab = t;
            }
        }
        let view = if stats_mode.is_some() { Some(self.sampler.tick().clone()) } else { None };
        let hover = self.hover();
        let mut p = Painter { list: &mut self.list, atlas: &mut self.atlas };
        if panel {
            ui::draw_scrim(&mut p, &l);
        }
        if let (Some(m), Some(v)) = (stats_mode, view.as_ref()) {
            ui::draw_stats(&mut p, &l, m, self.settings.stats_corner, v);
        }
        if panel {
            let t = (self.tab == Tab::Achievements) as usize;
            let st = ui::PanelState {
                tab: self.tab,
                focus: self.focus[t],
                scroll: self.scroll[t],
                filter: self.filter,
                settings: &self.settings,
                achievements: &self.achievements,
                pad_hints: self.pad_hints,
                hover,
            };
            let out = ui::draw_panel(&mut p, &l, &st);
            self.hits = out.hits;
            self.rows = out.rows;
            // Keep the focused row in view (applied next frame).
            let max_scroll = (out.content_h - out.view_h).max(0.0);
            let mut s = self.scroll[t];
            if self.follow_focus {
                if let Some((a, b)) = out.focus_span {
                    let pad = l.px(8.0);
                    if a - pad < s {
                        s = a - pad;
                    }
                    if b + pad > s + out.view_h {
                        s = b + pad - out.view_h;
                    }
                }
            }
            self.scroll[t] = s.clamp(0.0, max_scroll);
            if self.focus[t] >= self.rows {
                self.focus[t] = self.rows.saturating_sub(1);
            }
        } else {
            self.hits.clear();
        }
        if let Some((t, phase, el)) = toast {
            let mut p = Painter { list: &mut self.list, atlas: &mut self.atlas };
            ui::draw_toast(&mut p, &l, &self.achievements, &t, phase, el);
        }
        true
    }
}

/// Builds the overlay for a w x h target and hands the draw list and atlas
/// to `f` (the GPU path); None when nothing is visible.
pub fn with_draw<R>(width: u32, height: u32, f: impl FnOnce(&DrawList, &mut Atlas) -> R) -> Option<R> {
    with(|o| {
        if !o.build(width, height) {
            return None;
        }
        let list = std::mem::take(&mut o.list);
        let r = f(&list, &mut o.atlas);
        o.list = list;
        Some(r)
    })
}

/// CPU time per overlay frame, logged every 10 s: `[overlay] build +
/// record: N frames, avg/max us, quads`.
pub(crate) fn cost(what: &str, us: f64, quads: usize) {
    struct Acc {
        since: Option<Instant>,
        n: u64,
        sum: f64,
        max: f64,
        quads: usize,
    }
    static ACC: Mutex<Acc> = Mutex::new(Acc { since: None, n: 0, sum: 0.0, max: 0.0, quads: 0 });
    let mut a = ACC.lock().unwrap();
    let since = *a.since.get_or_insert_with(Instant::now);
    a.n += 1;
    a.sum += us;
    a.max = a.max.max(us);
    a.quads = a.quads.max(quads);
    if since.elapsed().as_secs() >= 10 {
        tracing::info!("[overlay] {what}: {} frames, {:.0} us average, {:.0} us max, up to {} quads", a.n, a.sum / a.n as f64, a.max, a.quads);
        *a = Acc { since: Some(Instant::now()), n: 0, sum: 0.0, max: 0.0, quads: 0 };
    }
}

/// The overlay over a copy of `frame` for `ITC_DUMP_FRAMES` (CPU raster);
/// None when nothing is visible.
pub fn composite_for_dump(frame: &Frame) -> Option<Frame> {
    static SIZE: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    let size = *SIZE.get_or_init(|| {
        let v = std::env::var("ITC_OVERLAY_SIZE").ok()?;
        let (w, h) = v.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    });
    let mut out = match size {
        Some((w, h)) => letterbox(frame, w, h),
        None => Frame { width: frame.width, height: frame.height, argb: frame.argb.clone() },
    };
    with(|o| {
        let t0 = Instant::now();
        if !o.build(out.width, out.height) {
            return None;
        }
        cost("build (frame dumps)", t0.elapsed().as_secs_f64() * 1e6, o.list.quads.len());
        raster::draw(&o.list, &o.atlas, &mut out.argb, out.width, out.height);
        Some(())
    })?;
    Some(out)
}

/// The frame scaled (nearest) into w x h with black bars, as the window
/// letterboxes it.
fn letterbox(f: &Frame, w: u32, h: u32) -> Frame {
    let scale = (w as f64 / f.width as f64).min(h as f64 / f.height as f64);
    let (dw, dh) = ((f.width as f64 * scale) as u32, (f.height as f64 * scale) as u32);
    let (ox, oy) = ((w - dw) / 2, (h - dh) / 2);
    let mut argb = vec![0xFF00_0000; (w * h) as usize];
    for y in 0..dh {
        let sy = ((y as f64 + 0.5) / scale) as u32;
        let row = &f.argb[(sy.min(f.height - 1) * f.width) as usize..];
        let dst = &mut argb[((y + oy) * w + ox) as usize..];
        for x in 0..dw {
            dst[x as usize] = row[(((x as f64 + 0.5) / scale) as u32).min(f.width - 1) as usize];
        }
    }
    Frame { width: w, height: h, argb }
}

// ---- input ----

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    F1,
    Up,
    Down,
    Left,
    Right,
    Enter,
    Escape,
    Q,
    E,
}

/// A key press from the window (`repeat`: the OS's auto-repeat of a held
/// key); true when the overlay took it. Only the arrows auto-repeat: a
/// held F1 toggled the panel open, then closed it at the first repeat.
pub fn key(k: Key, repeat: bool) -> bool {
    with(|o| {
        if k == Key::F1 {
            if !repeat {
                let open = !o.panel_open;
                o.set_open_by(open, "F1");
                o.pad_hints = false;
            }
            return true;
        }
        if !o.panel_open {
            return false;
        }
        if repeat && !matches!(k, Key::Up | Key::Down | Key::Left | Key::Right) {
            return true;
        }
        o.pad_hints = false;
        match k {
            Key::Up => o.move_focus(-1),
            Key::Down => o.move_focus(1),
            Key::Left => o.change(-1),
            Key::Right => o.change(1),
            Key::Enter => o.change(0),
            Key::Escape => o.set_open_by(false, "Escape"),
            Key::Q => o.switch_tab(-1),
            Key::E => o.switch_tab(1),
            Key::F1 => {}
        }
        true
    })
}

/// Mouse position in swapchain pixels.
pub fn mouse_move(x: f32, y: f32) {
    with(|o| o.mouse = Some((x, y)));
}

/// A left click; true when the overlay took it.
pub fn mouse_click(x: f32, y: f32) -> bool {
    with(|o| {
        o.mouse = Some((x, y));
        if !o.panel_open {
            return false;
        }
        o.click(x, y);
        true
    })
}

/// The wheel over the panel (lines, + = up).
pub fn mouse_wheel(dy: f32) -> bool {
    with(|o| {
        if !o.panel_open {
            return false;
        }
        let t = o.tab_index();
        o.scroll[t] = (o.scroll[t] - dy * 40.0 * o.scale.max(1.0)).max(0.0);
        o.follow_focus = false;
        true
    })
}

/// ITC_LOG_PAD=1: log the pad's button changes (input thread) and the
/// Back+Start combo.
pub fn log_pad() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_LOG_PAD").is_ok_and(|v| !v.is_empty() && v != "0"))
}

/// Back+Start held this long toggles the panel.
pub const COMBO_HOLD: std::time::Duration = std::time::Duration::from_millis(500);

/// The first gamepad's buttons (input thread, every few ms): Back+Start
/// held 0.5 s toggles the panel; while open it navigates.
pub fn gamepad(b: u16) {
    let now = Instant::now();
    with(|o| pad_at(o, b, now));
}

/// `gamepad` at time `now` (the tests drive the clock).
fn pad_at(o: &mut Overlay, b: u16, now: Instant) {
    {
        let combo = b & (buttons::BACK | buttons::START) == buttons::BACK | buttons::START;
        if combo {
            if o.gamepad.combo_since.is_none() && log_pad() {
                tracing::info!("[overlay] Back+Start down: the panel {} after {} ms", if o.panel_open { "closes" } else { "opens" }, COMBO_HOLD.as_millis());
            }
            let since = *o.gamepad.combo_since.get_or_insert(now);
            if !o.gamepad.combo_fired && now.saturating_duration_since(since) >= COMBO_HOLD {
                o.gamepad.combo_fired = true;
                let open = !o.panel_open;
                o.set_open_by(open, "Back+Start");
                o.pad_hints = true;
            }
        } else {
            if log_pad() && o.gamepad.combo_since.is_some() && !o.gamepad.combo_fired {
                tracing::info!("[overlay] Back+Start released before {} ms", COMBO_HOLD.as_millis());
            }
            o.gamepad.combo_since = None;
            o.gamepad.combo_fired = false;
        }
        let pressed = b & !o.gamepad.prev;
        o.gamepad.prev = b;
        if !o.panel_open || combo {
            o.gamepad.repeat_at = None;
            return;
        }
        if pressed != 0 {
            o.pad_hints = true;
        }
        let dirs = buttons::DPAD_UP | buttons::DPAD_DOWN | buttons::DPAD_LEFT | buttons::DPAD_RIGHT;
        let mut act = pressed;
        if pressed & dirs != 0 {
            o.gamepad.repeat_at = Some(now + std::time::Duration::from_millis(400));
        } else if b & dirs != 0 {
            if o.gamepad.repeat_at.is_some_and(|t| now >= t) {
                act |= b & dirs;
                o.gamepad.repeat_at = Some(now + std::time::Duration::from_millis(110));
            }
        } else {
            o.gamepad.repeat_at = None;
        }
        if act & buttons::DPAD_UP != 0 {
            o.move_focus(-1);
        }
        if act & buttons::DPAD_DOWN != 0 {
            o.move_focus(1);
        }
        if act & buttons::DPAD_LEFT != 0 {
            o.change(-1);
        }
        if act & buttons::DPAD_RIGHT != 0 {
            o.change(1);
        }
        if act & buttons::A != 0 {
            o.change(0);
        }
        if act & (buttons::LEFT_SHOULDER | buttons::RIGHT_SHOULDER) != 0 {
            o.switch_tab(1);
        }
        if act & buttons::B != 0 {
            o.set_open_by(false, "B");
        }
    }
}

#[cfg(test)]
mod tests;

/// Tests that open/close the panel (CAPTURE, SUPPRESS) or read port 0
/// through `filter_pad` take this, so they don't see each other's panel.
#[cfg(test)]
pub(crate) fn panel_test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    let g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    CAPTURE.store(false, Ordering::Relaxed);
    SUPPRESS.store(0, Ordering::Relaxed);
    g
}
