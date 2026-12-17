//! The three components of the design (Main / StatsPanel / RightPanel /
//! Toast in the approved artifact), laid out in base units and drawn at
//! the scale: the stats panel (compact and expanded), the right panel
//! (Settings and Achievements tabs) with its scrim, and the achievement
//! toast. Mouse hit-testing uses the same rounded rectangles.

use super::achievements::{self, Achievements, Phase, Toast};
use super::draw::{Color, Key, Rect};
use super::icons::Icon;
use super::layout::Layout;
use super::paint::Painter;
use super::settings::{Corner, Settings, StatsMode};
use super::stats::{self, View};
use super::text::Font;

// Colour tokens.
pub const PANEL: Color = Color::hex(0x090C10, 0.80);
pub const MENU: Color = Color::hex(0x090C10, 0.88);
pub const TOAST_BG: Color = Color::hex(0x090C10, 0.90);
pub const RAISED: Color = Color::white(0.05);
pub const LINE: Color = Color::white(0.10);
pub const TEXT: Color = Color::hex(0xF1F4F6, 1.0);
pub const TEXT_CONTROL: Color = Color::hex(0xC9D1D9, 1.0);
pub const TEXT2: Color = Color::hex(0xA3ADB8, 1.0);
pub const TEXT3: Color = Color::hex(0x7D8793, 1.0);
pub const ACCENT: Color = Color::hex(0x52D6E8, 1.0);
pub const ON_ACCENT: Color = Color::hex(0x062A30, 1.0);
pub const GOLD: Color = Color::hex(0xF2C14E, 1.0);
pub const WARN: Color = Color::hex(0xFFB547, 1.0);
pub const BAD: Color = Color::hex(0xFF6166, 1.0);
const BLACK: Color = Color::hex(0, 1.0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Settings,
    Achievements,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Filter {
    All,
    Unlocked,
    Locked,
}

/// What a click on a rectangle does.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Hit {
    Close,
    Tab(Tab),
    /// A settings row (focus).
    Row(usize),
    Seg(usize, usize),
    Toggle(usize),
    /// A slider's track (x maps to the value).
    Slider(usize, f32, f32),
    Chip(Filter),
    /// An achievement row (focus).
    AchRow(usize),
    /// The scrolling content area (wheel).
    Content,
}

// ---- settings rows ----

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Slider,
    Toggle,
    Seg(&'static [&'static str]),
    Corner,
    Action,
}

pub struct RowDef {
    pub section: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    /// Not wired to the runtime yet.
    pub soon: bool,
}

pub const ROWS: [RowDef; 17] = [
    RowDef { section: "DISPLAY", label: "Window", kind: Kind::Seg(&["Windowed", "Borderless"]), soon: false },
    RowDef { section: "DISPLAY", label: "Resolution", kind: Kind::Seg(&["1x", "2x", "3x", "4x"]), soon: false },
    RowDef { section: "DISPLAY", label: "VSync", kind: Kind::Toggle, soon: false },
    RowDef { section: "DISPLAY", label: "Frame limit", kind: Kind::Seg(&["30", "60", "120", "240"]), soon: false },
    RowDef { section: "DISPLAY", label: "Menu limit", kind: Kind::Seg(&["30", "60"]), soon: false },
    RowDef { section: "DISPLAY", label: "MSAA", kind: Kind::Seg(&["Off (1x)", "Game (2X/4X)"]), soon: false },
    RowDef { section: "DISPLAY", label: "Aspect ratio", kind: Kind::Seg(&["16:9", "21:9"]), soon: false },
    RowDef { section: "DISPLAY", label: "Shadows", kind: Kind::Seg(&["Low", "Medium", "High"]), soon: false },
    RowDef { section: "DISPLAY", label: "Reflections", kind: Kind::Seg(&["Low", "Medium", "High"]), soon: false },
    RowDef { section: "OVERLAY", label: "UI scale", kind: Kind::Seg(&["Auto", "75%", "100%", "125%", "150%"]), soon: false },
    RowDef { section: "OVERLAY", label: "Show stats", kind: Kind::Seg(&["Off", "Compact", "Full"]), soon: false },
    RowDef { section: "OVERLAY", label: "Stats corner", kind: Kind::Corner, soon: false },
    RowDef { section: "AUDIO", label: "Master volume", kind: Kind::Slider, soon: false },
    RowDef { section: "AUDIO", label: "Music", kind: Kind::Slider, soon: false },
    RowDef { section: "AUDIO", label: "Effects", kind: Kind::Slider, soon: false },
    RowDef { section: "INPUT", label: "Controller mapping", kind: Kind::Action, soon: true },
    RowDef { section: "INPUT", label: "Keyboard bindings", kind: Kind::Action, soon: true },
];

/// The selected option of a segmented row.
pub fn seg_index(s: &Settings, row: usize) -> usize {
    use super::settings::*;
    match row {
        0 => [WindowMode::Windowed, WindowMode::Borderless].iter().position(|v| *v == s.window).unwrap_or(0),
        1 => [Resolution::X1, Resolution::X2, Resolution::X3, Resolution::X4].iter().position(|v| *v == s.resolution).unwrap_or(0),
        3 => [FrameLimit::F30, FrameLimit::F60, FrameLimit::F120, FrameLimit::F240].iter().position(|v| *v == s.frame_limit).unwrap_or(0),
        4 => [MenuLimit::F30, MenuLimit::F60].iter().position(|v| *v == s.menu_limit).unwrap_or(0),
        5 => [Msaa::Off, Msaa::Game].iter().position(|v| *v == s.msaa).unwrap_or(1),
        6 => [Aspect::Standard, Aspect::Wide].iter().position(|v| *v == s.aspect).unwrap_or(0),
        7 => [Detail::Low, Detail::Medium, Detail::High].iter().position(|v| *v == s.shadows).unwrap_or(2),
        8 => [Detail::Low, Detail::Medium, Detail::High].iter().position(|v| *v == s.reflections).unwrap_or(2),
        9 => [UiScale::Auto, UiScale::P75, UiScale::P100, UiScale::P125, UiScale::P150].iter().position(|v| *v == s.ui_scale).unwrap_or(0),
        10 => [StatsMode::Off, StatsMode::Compact, StatsMode::Full].iter().position(|v| *v == s.show_stats).unwrap_or(0),
        11 => [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight].iter().position(|v| *v == s.stats_corner).unwrap_or(0),
        _ => 0,
    }
}

pub fn seg_count(row: usize) -> usize {
    match ROWS[row].kind {
        Kind::Seg(o) => o.len(),
        Kind::Corner => 4,
        _ => 0,
    }
}

pub fn set_seg(s: &mut Settings, row: usize, i: usize) {
    use super::settings::*;
    match row {
        0 => s.window = [WindowMode::Windowed, WindowMode::Borderless][i.min(1)],
        1 => s.resolution = [Resolution::X1, Resolution::X2, Resolution::X3, Resolution::X4][i.min(3)],
        3 => s.frame_limit = [FrameLimit::F30, FrameLimit::F60, FrameLimit::F120, FrameLimit::F240][i.min(3)],
        4 => s.menu_limit = [MenuLimit::F30, MenuLimit::F60][i.min(1)],
        5 => s.msaa = [Msaa::Off, Msaa::Game][i.min(1)],
        6 => s.aspect = [Aspect::Standard, Aspect::Wide][i.min(1)],
        7 => s.shadows = [Detail::Low, Detail::Medium, Detail::High][i.min(2)],
        8 => s.reflections = [Detail::Low, Detail::Medium, Detail::High][i.min(2)],
        9 => s.ui_scale = [UiScale::Auto, UiScale::P75, UiScale::P100, UiScale::P125, UiScale::P150][i.min(4)],
        10 => s.show_stats = [StatsMode::Off, StatsMode::Compact, StatsMode::Full][i.min(2)],
        11 => s.stats_corner = [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight][i.min(3)],
        _ => {}
    }
}

/// A slider row's value: (fraction of the track, label, value, min, max, step).
pub fn slider(s: &Settings, row: usize) -> (f32, u32, u32, u32, u32) {
    match row {
        12 => (s.master_volume as f32 / 100.0, s.master_volume, 0, 100, 5),
        13 => (s.music_volume as f32 / 100.0, s.music_volume, 0, 100, 5),
        _ => (s.effects_volume as f32 / 100.0, s.effects_volume, 0, 100, 5),
    }
}

pub fn set_slider(s: &mut Settings, row: usize, v: u32) {
    match row {
        12 => s.master_volume = v.min(100),
        13 => s.music_volume = v.min(100),
        14 => s.effects_volume = v.min(100),
        _ => {}
    }
}

// ---- the stats panel ----

fn level(p: f32) -> Color {
    if p >= 90.0 {
        BAD
    } else if p >= 70.0 {
        WARN
    } else {
        ACCENT
    }
}

fn fps_color(fps: f32) -> Color {
    let target = stats::target_fps();
    if fps >= target * 0.95 {
        TEXT
    } else if fps >= target * 0.5 {
        WARN
    } else {
        BAD
    }
}

fn label_spacing(l: &Layout, size: f32, em: f32) -> f32 {
    l.f(size) * em
}

pub fn draw_stats(p: &mut Painter, l: &Layout, mode: StatsMode, corner: Corner, v: &View) {
    let r = l.stats(mode, corner);
    p.fill_round(r, l.px(4.0), PANEL);
    p.stroke_round(r, l.px(4.0), 1.0, LINE);
    let fps = format!("{:.0}", v.fps);
    let ms = format!("{:.1}", v.ms);
    if mode == StatsMode::Compact {
        let mut x = r.x + l.px(10.0);
        let b = super::text::baseline(Font::Mono600, l.f(16.0), r.y, r.h);
        x += p.text(x, b, Font::Mono600, l.f(16.0), 0.0, fps_color(v.fps), &fps) + l.px(4.0);
        x += p.text(x, b, Font::Sans600, l.f(11.0), label_spacing(l, 11.0, 0.08), TEXT2, "FPS");
        let b12 = super::text::baseline(Font::Mono400, l.f(12.0), r.y, r.h);
        let divider = |p: &mut Painter, x: &mut f32| {
            *x += l.px(10.0);
            p.fill(Rect::new(*x, (r.y + (r.h - l.px(14.0)) / 2.0).round(), 1.0, l.px(14.0)), Color::white(0.12));
            *x += 1.0 + l.px(10.0);
        };
        divider(p, &mut x);
        x += p.text(x, b12, Font::Mono400, l.f(12.0), 0.0, TEXT, &ms);
        x += p.text(x, b12, Font::Mono400, l.f(12.0), 0.0, TEXT2, " ms");
        divider(p, &mut x);
        x += p.text(x, b12, Font::Mono400, l.f(12.0), 0.0, TEXT2, "CPU ");
        x += p.text(x, b12, Font::Mono400, l.f(12.0), 0.0, TEXT, &format!("{:.0}%", v.cpu));
        divider(p, &mut x);
        x += p.text(x, b12, Font::Mono400, l.f(12.0), 0.0, TEXT2, "GPU ");
        p.text(x, b12, Font::Mono400, l.f(12.0), 0.0, TEXT, &format!("{:.0}%", v.gpu));
        return;
    }
    let x0 = r.x + l.px(12.0);
    let x1 = r.right() - l.px(12.0);
    let inner = x1 - x0;
    let y = |by: f32| r.y + l.px(10.0 + by);
    // Row 1: fps (bottom-aligned 30 px row), frame time and 1% low.
    let fb = super::text::baseline(Font::Mono600, l.f(26.0), y(4.0), l.px(26.0));
    let w = p.text(x0, fb, Font::Mono600, l.f(26.0), 0.0, fps_color(v.fps), &fps);
    p.text(x0 + w + l.px(6.0), fb, Font::Sans600, l.f(11.0), label_spacing(l, 11.0, 0.08), TEXT2, "FPS");
    let target_ms = 1000.0 / stats::target_fps();
    let b = super::text::baseline(Font::Mono500, l.f(13.0), y(0.0), l.px(15.0));
    p.text_right(x1, b, Font::Mono500, l.f(13.0), 0.0, TEXT, &format!("{ms} ms"));
    let b = super::text::baseline(Font::Sans400, l.f(11.0), y(17.0), l.px(13.0));
    // The game's speed in place of the target while it runs slow (below 30
    // frames/s): the limiter keeps it at 1.00x above.
    let second = if v.speed < 0.98 { format!("speed {:.2}x", v.speed) } else { format!("target {target_ms:.1}") };
    p.text_right(x1, b, Font::Sans400, l.f(11.0), 0.0, TEXT2, &format!("1% low {:.0} · {second}", v.low1));
    // The frame graph: 55 bars, 0 to twice the target, a target line.
    let g = Rect::new(x0, y(40.0), inner, l.px(36.0));
    p.fill(g, Color::white(0.03));
    // The bars span the graph's whole width at any scale: bar i covers
    // [edge(i), edge(i + 1)) less a 1 px gap.
    let n = stats::GRAPH_BARS;
    let edge = |i: usize| (g.x + (g.w + 1.0) * i as f32 / n as f32).round();
    let times = stats::graph(n);
    let offset = n - times.len();
    for (i, &t) in times.iter().enumerate() {
        let h = (t / (2.0 * target_ms) * g.h).clamp(2.0, g.h).round();
        let c = if t > target_ms * 1.2 { WARN } else { ACCENT.alpha(0.75) };
        let (a, b) = (edge(offset + i), edge(offset + i + 1));
        p.fill(Rect::new(a, g.bottom() - h, (b - a - 1.0).max(1.0), h), c);
    }
    let line_y = g.bottom() - l.px(18.0) - 1.0;
    p.fill(Rect::new(g.x, line_y, g.w, 1.0), ACCENT.alpha(0.5));
    // The target label on a backing, readable over full-height bars.
    let label = format!("{target_ms:.1}");
    let (lt, lh) = (g.bottom() - l.px(19.0) - l.px(10.0), l.px(10.0));
    let lw = p.measure(Font::Mono400, l.f(9.0), 0.0, &label);
    let lx = g.right() - l.px(2.0);
    p.fill(Rect::new(lx - lw - l.px(2.0), lt, lw + l.px(4.0), lh), PANEL);
    let lb = super::text::baseline(Font::Mono400, l.f(9.0), lt, lh);
    p.text_right(lx, lb, Font::Mono400, l.f(9.0), 0.0, ACCENT.alpha(0.8), &label);
    // Meters.
    p.fill(Rect::new(x0, y(86.0), inner, 1.0), Color::white(0.08));
    let pct = |a: u64, b: u64| if b > 0 { a as f32 / b as f32 * 100.0 } else { 0.0 };
    let meters = [
        ("CPU", v.cpu, format!("{:.0}%", v.cpu)),
        ("GPU", v.gpu, format!("{:.0}%", v.gpu)),
        ("RAM", pct(v.ram.0, v.ram.1), stats::gb_pair(v.ram.0, v.ram.1)),
        ("VRAM", pct(v.vram.0, v.vram.1), if v.vram.1 > 0 { stats::gb_pair(v.vram.0, v.vram.1) } else { "–".into() }),
    ];
    for (i, (label, value, text)) in meters.iter().enumerate() {
        let top = y(97.0 + i as f32 * 22.0);
        let rh = l.px(16.0);
        p.text_box(x0, top, rh, Font::Sans600, l.f(11.0), label_spacing(l, 11.0, 0.08), TEXT2, label);
        let tx = x0 + l.px(44.0);
        let track = Rect::new(tx, top + ((rh - l.px(4.0)) / 2.0).round(), x1 - l.px(92.0) - tx, l.px(4.0));
        p.fill_round(track, l.px(2.0), Color::white(0.10));
        let fw = (track.w * value.clamp(0.0, 100.0) / 100.0).round();
        if fw >= 1.0 {
            p.fill_round(Rect::new(track.x, track.y, fw, track.h), l.px(2.0), level(*value));
        }
        let b = super::text::baseline(Font::Mono400, l.f(12.0), top, rh);
        p.text_right(x1, b, Font::Mono400, l.f(12.0), 0.0, TEXT, text);
    }
    // Draw stats.
    p.fill(Rect::new(x0, y(189.0), inner, 1.0), Color::white(0.08));
    let cells = [
        (stats::thousands(v.draws), "draws / frame"),
        (stats::thousands(v.resolves), "resolves / frame"),
        (stats::thousands(v.pipelines), "pipelines cached"),
        (stats::thousands(v.textures), "textures cached"),
    ];
    let cw = ((inner - l.px(8.0)) / 2.0).floor();
    for (i, (val, key)) in cells.iter().enumerate() {
        let cx = x0 + (i % 2) as f32 * (cw + l.px(8.0));
        let top = y(200.0 + (i / 2) as f32 * 40.0);
        p.text_box(cx, top, l.px(18.0), Font::Mono600, l.f(15.0), 0.0, TEXT, val);
        p.text_box(cx, top + l.px(20.0), l.px(14.0), Font::Sans400, l.f(11.0), 0.0, TEXT2, key);
    }
    let vk = v.vulkan.map_or("Vulkan 1.3".to_string(), |(a, b)| format!("Vulkan {a}.{b}"));
    // The internal resolution > the window's.
    let foot = match v.render_size {
        Some((w, h)) => format!("{vk} · {w}×{h} > {}×{}", l.width, l.height),
        None => format!("{vk} · {}×{}", l.width, l.height),
    };
    p.text_box(x0, y(284.0), l.px(13.0), Font::Sans400, l.f(11.0), 0.0, TEXT3, &foot);
}

// ---- the right panel ----

pub struct PanelState<'a> {
    pub tab: Tab,
    pub focus: usize,
    pub scroll: f32,
    pub filter: Filter,
    pub settings: &'a Settings,
    pub achievements: &'a Achievements,
    pub pad_hints: bool,
    pub hover: Option<Hit>,
}

/// What drawing the panel reports back: hit rectangles, the content's
/// height and view (for scrolling), and the focused row's span.
#[derive(Default)]
pub struct PanelOut {
    pub hits: Vec<(Rect, Hit)>,
    pub content_h: f32,
    pub view_h: f32,
    pub focus_span: Option<(f32, f32)>,
    pub rows: usize,
}

fn keycap(p: &mut Painter, l: &Layout, x: f32, cy: f32, label: &str, min_w: f32) -> f32 {
    let tw = p.measure(Font::Mono400, l.f(10.0), 0.0, label);
    let w = l.px(min_w).max(tw + 2.0 * l.px(4.0)).round();
    let r = Rect::new(x, (cy - l.px(18.0) / 2.0).round(), w, l.px(18.0));
    p.stroke_round(r, l.px(3.0), 1.0, Color::white(0.22));
    p.text_center(r, Font::Mono400, l.f(10.0), 0.0, TEXT_CONTROL, label);
    w
}

pub fn draw_scrim(p: &mut Painter, l: &Layout) {
    let x = (l.width as f32 * 0.35).round();
    p.hgradient(Rect::new(x, 0.0, l.width as f32 - x, l.height as f32), Color::hex(0, 0.0), BLACK.alpha(0.55));
}

pub fn draw_panel(p: &mut Painter, l: &Layout, st: &PanelState) -> PanelOut {
    let mut out = PanelOut::default();
    let r = l.panel();
    p.fill_round(r, l.px(4.0), MENU);
    p.stroke_round(r, l.px(4.0), 1.0, LINE);
    let hover = |h: Hit| st.hover == Some(h);

    // Header.
    let hy = r.y + l.px(24.0);
    p.icon(Icon::Gauge, r.x + l.px(26.0), hy, l.px(20.0), ACCENT);
    let tx = r.x + l.px(46.0);
    let w = p.text_box(tx, r.y, l.px(48.0), Font::Sans700, l.f(15.0), l.f(15.0) * 0.04, TEXT, "RUNTIME");
    p.text_box(tx + w + l.px(10.0), r.y, l.px(48.0), Font::Mono400, l.f(11.0), 0.0, TEXT3, "0.1-dev");
    let close = Rect::new(r.right() - l.px(40.0), r.y + l.px(8.0), l.px(32.0), l.px(32.0));
    if hover(Hit::Close) {
        p.fill_round(close, l.px(4.0), Color::white(0.08));
    }
    p.icon(Icon::Close, close.x + close.w / 2.0, close.y + close.h / 2.0, l.px(16.0), TEXT_CONTROL);
    out.hits.push((close, Hit::Close));
    let kw = p.measure(Font::Mono400, l.f(10.0), 0.0, "F1") + 2.0 * l.px(4.0);
    let kw = kw.max(l.px(20.0)).round();
    keycap(p, l, close.x - l.px(10.0) - kw, hy, "F1", 20.0);

    // Tabs.
    let ty = r.y + l.px(48.0);
    let th = l.px(40.0);
    let border_y = ty + th - 1.0;
    p.fill(Rect::new(r.x + 1.0, border_y, r.w - 2.0, 1.0), Color::white(0.08));
    let (got, total) = (st.achievements.unlocked.len(), st.achievements.list.len());
    let half = (r.w / 2.0).round();
    for (i, (tab, icon, label)) in [(Tab::Settings, Icon::Sliders, "Settings"), (Tab::Achievements, Icon::Trophy, "Achievements")].into_iter().enumerate() {
        let tr = Rect::new(r.x + i as f32 * half, ty, if i == 0 { half } else { r.w - half }, th - 1.0);
        let on = st.tab == tab;
        let c = if on || hover(Hit::Tab(tab)) { TEXT } else { TEXT2 };
        let badge = if tab == Tab::Achievements { format!("{got}/{total}") } else { String::new() };
        let lw = p.measure(Font::Sans600, l.f(14.0), 0.0, label);
        let bw = if badge.is_empty() { 0.0 } else { l.px(8.0) + p.measure(Font::Mono400, l.f(11.0), 0.0, &badge) };
        let total_w = l.px(16.0) + l.px(8.0) + lw + bw;
        let mut x = (tr.x + (tr.w - total_w) / 2.0).round();
        p.icon(icon, x + l.px(8.0), tr.y + tr.h / 2.0, l.px(16.0), c);
        x += l.px(24.0);
        x += p.text_box(x, tr.y, tr.h, Font::Sans600, l.f(14.0), 0.0, c, label);
        if !badge.is_empty() {
            let b = super::text::baseline(Font::Sans600, l.f(14.0), tr.y, tr.h);
            p.text(x + l.px(8.0), b, Font::Mono400, l.f(11.0), 0.0, c.alpha(0.75), &badge);
        }
        if on {
            p.fill(Rect::new(tr.x + l.px(16.0), border_y - 1.0, tr.w - 2.0 * l.px(16.0), 2.0f32.max(l.px(2.0))), ACCENT);
        }
        out.hits.push((tr, Hit::Tab(tab)));
    }

    // Footer hints.
    let fy = r.bottom() - l.px(36.0);
    p.fill(Rect::new(r.x + 1.0, fy, r.w - 2.0, 1.0), Color::white(0.08));
    let hints: &[(&[&str], &str)] = if st.pad_hints {
        &[(&["B"], "Close"), (&["LB", "RB"], "Tabs"), (&["↑", "↓"], "Move"), (&["A"], "Change")]
    } else {
        &[(&["Esc"], "Close"), (&["Q", "E"], "Tabs"), (&["↑", "↓"], "Move"), (&["Enter"], "Change")]
    };
    let mut x = r.x + l.px(16.0);
    let fcy = fy + 1.0 + (l.px(36.0) - 1.0) / 2.0;
    for (keys, label) in hints {
        for k in keys.iter() {
            x += keycap(p, l, x, fcy, k, 18.0) + l.px(5.0);
        }
        let b = super::text::baseline(Font::Sans400, l.f(12.0), fy, l.px(36.0));
        x += p.text(x, b, Font::Sans400, l.f(12.0), 0.0, TEXT2, label) + l.px(14.0);
    }

    // Content.
    let content = Rect::new(r.x + 1.0, ty + th, r.w - 2.0, fy - (ty + th));
    out.view_h = content.h;
    out.hits.push((content, Hit::Content));
    p.list.push_clip(content);
    let top = content.y - st.scroll;
    let cx0 = r.x + l.px(16.0);
    let cx1 = r.right() - l.px(16.0);
    match st.tab {
        Tab::Settings => draw_settings(p, l, st, &mut out, top, cx0, cx1, content),
        Tab::Achievements => draw_achievements(p, l, st, &mut out, top, cx0, cx1, content),
    }
    p.list.pop_clip();
    // Scrollbar.
    if out.content_h > out.view_h + 0.5 {
        let th = (out.view_h * out.view_h / out.content_h).max(l.px(24.0)).round();
        let ty = content.y + ((out.view_h - th) * (st.scroll / (out.content_h - out.view_h))).round();
        p.fill_round(Rect::new(r.right() - 1.0 - l.px(6.0), ty, l.px(4.0), th), l.px(2.0), Color::white(0.18));
    }
    out
}

fn row_frame(p: &mut Painter, l: &Layout, row: Rect, focused: bool) {
    if focused {
        p.fill_round(row, l.px(3.0), ACCENT.alpha(0.08));
        p.stroke_round(row, l.px(3.0), 1.0, ACCENT.alpha(0.55));
    } else {
        p.fill(Rect::new(row.x, row.bottom() - 1.0, row.w, 1.0), Color::white(0.05));
    }
}

fn seg_button(p: &mut Painter, l: &Layout, r: Rect, on: bool, hovered: bool, label: &str) {
    let bg = if on { ACCENT } else if hovered { Color::white(0.10) } else { Color::white(0.06) };
    p.fill_round(r, l.px(3.0), bg);
    let (f, c) = if on { (Font::Sans700, ON_ACCENT) } else { (Font::Sans500, TEXT_CONTROL) };
    p.text_center(r, f, l.f(12.0), 0.0, c, label);
}

#[allow(clippy::too_many_arguments)]
fn draw_settings(p: &mut Painter, l: &Layout, st: &PanelState, out: &mut PanelOut, top: f32, cx0: f32, cx1: f32, view: Rect) {
    let s = st.settings;
    let mut by = 4.0;
    let mut section = "";
    out.rows = ROWS.len();
    for (i, def) in ROWS.iter().enumerate() {
        if def.section != section {
            section = def.section;
            let base = top + l.px(by + 28.0 - 4.0) - l.px(13.0);
            p.text_box(cx0, base, l.px(13.0), Font::Sans600, l.f(11.0), l.f(11.0) * 0.1, TEXT2, section);
            by += 28.0;
        }
        let row = Rect::new(cx0 - l.px(8.0), top + l.px(by), cx1 - cx0 + 2.0 * l.px(8.0), l.px(40.0));
        by += 40.0;
        let focused = st.focus == i;
        if focused {
            out.focus_span = Some((row.y - top, row.bottom() - top));
        }
        if row.bottom() < view.y || row.y > view.bottom() {
            continue;
        }
        row_frame(p, l, row, focused);
        if row.intersect(&view).h > 0.0 {
            out.hits.push((row.intersect(&view), Hit::Row(i)));
        }
        let lx = row.x + l.px(8.0);
        let w = p.text_box(lx, row.y, row.h, Font::Sans500, l.f(14.0), 0.0, TEXT, def.label);
        let chip_label = if def.soon { Some("SOON") } else { None };
        if let Some(label) = chip_label {
            let tw = p.measure(Font::Sans600, l.f(10.0), l.f(10.0) * 0.08, label);
            let chip = Rect::new(lx + w + l.px(6.0), (row.y + (row.h - l.px(14.0)) / 2.0).round(), tw + 2.0 * l.px(5.0), l.px(14.0));
            p.fill_round(chip, l.px(2.0), GOLD.alpha(0.14));
            let b = super::text::baseline(Font::Sans600, l.f(10.0), chip.y, chip.h);
            p.text(chip.x + l.px(5.0), b, Font::Sans600, l.f(10.0), l.f(10.0) * 0.08, GOLD, label);
        }
        let right = row.right() - l.px(8.0);
        let cy = row.y + row.h / 2.0;
        match def.kind {
            Kind::Slider => {
                let (frac, value, ..) = slider(s, i);
                let b = super::text::baseline(Font::Mono400, l.f(12.0), row.y, row.h);
                p.text_right(right, b, Font::Mono400, l.f(12.0), 0.0, TEXT, &format!("{value}%"));
                let track = Rect::new(right - l.px(40.0 + 10.0 + 132.0), (cy - l.px(4.0) / 2.0).round(), l.px(132.0), l.px(4.0));
                p.fill_round(track, l.px(2.0), Color::white(0.12));
                let fw = (track.w * frac.clamp(0.0, 1.0)).round();
                if fw >= 1.0 {
                    p.fill_round(Rect::new(track.x, track.y, fw, track.h), l.px(2.0), ACCENT);
                }
                let kx = track.x + fw;
                p.disc(kx, cy, l.f(10.0), Color::hex(0x090C10, 0.9));
                p.disc(kx, cy, l.f(7.0), TEXT);
                let hit = Rect::new(track.x - l.px(8.0), row.y, track.w + l.px(16.0), row.h);
                out.hits.push((hit, Hit::Slider(i, track.x, track.w)));
            }
            Kind::Toggle => {
                let on = s.vsync;
                let t = Rect::new(right - l.px(40.0), (cy - l.px(22.0) / 2.0).round(), l.px(40.0), l.px(22.0));
                p.fill_round(t, l.px(11.0), if on { ACCENT } else { Color::white(0.16) });
                let kx = t.x + l.px(if on { 21.0 + 8.0 } else { 3.0 + 8.0 });
                p.disc(kx, t.y + l.px(11.0), l.f(8.0), if on { ON_ACCENT } else { TEXT_CONTROL });
                out.hits.push((t, Hit::Toggle(i)));
            }
            Kind::Seg(opts) => {
                let sel = seg_index(s, i);
                let widths: Vec<f32> = opts.iter().map(|o| (p.measure(Font::Sans700, l.f(12.0), 0.0, o) + 2.0 * l.px(8.0)).max(l.px(30.0)).round()).collect();
                let total: f32 = widths.iter().sum::<f32>() + l.px(2.0) * (opts.len() - 1) as f32;
                let mut x = right - total;
                for (k, o) in opts.iter().enumerate() {
                    let b = Rect::new(x, (cy - l.px(13.0)).round(), widths[k], l.px(26.0));
                    seg_button(p, l, b, k == sel, st.hover == Some(Hit::Seg(i, k)), o);
                    out.hits.push((b, Hit::Seg(i, k)));
                    x += widths[k] + l.px(2.0);
                }
            }
            Kind::Corner => {
                let sel = seg_index(s, i);
                let bw = l.px(30.0);
                let mut x = right - 4.0 * bw - 3.0 * l.px(2.0);
                for k in 0..4 {
                    let b = Rect::new(x, (cy - l.px(13.0)).round(), bw, l.px(26.0));
                    let on = k == sel;
                    let bg = if on { ACCENT } else if st.hover == Some(Hit::Seg(i, k)) { Color::white(0.10) } else { Color::white(0.06) };
                    p.fill_round(b, l.px(3.0), bg);
                    let c = if on { ON_ACCENT } else { TEXT_CONTROL };
                    let ir = Rect::new((b.x + (b.w - l.px(14.0)) / 2.0).round(), (b.y + (b.h - l.px(12.0)) / 2.0).round(), l.px(14.0), l.px(12.0));
                    p.stroke_round(ir, l.px(2.0), 1.0, c);
                    let (rx, ry) = [(2.0, 2.0), (8.0, 2.0), (2.0, 7.0), (8.0, 7.0)][k];
                    p.fill(Rect::new(ir.x + l.px(rx), ir.y + l.px(ry), l.px(4.0), l.px(3.0)), c);
                    out.hits.push((b, Hit::Seg(i, k)));
                    x += bw + l.px(2.0);
                }
            }
            Kind::Action => {
                let tw = p.measure(Font::Sans600, l.f(12.0), 0.0, "Configure");
                let w = (l.px(10.0) + tw + l.px(6.0) + l.px(12.0) + l.px(10.0)).round();
                let b = Rect::new(right - w, (cy - l.px(13.0)).round(), w, l.px(26.0));
                p.stroke_round(b, l.px(3.0), 1.0, Color::white(0.18));
                let bl = super::text::baseline(Font::Sans600, l.f(12.0), b.y, b.h);
                p.text(b.x + l.px(10.0), bl, Font::Sans600, l.f(12.0), 0.0, TEXT_CONTROL, "Configure");
                p.icon(Icon::Chevron, b.right() - l.px(10.0) - l.px(6.0), cy, l.px(12.0), TEXT_CONTROL);
            }
        }
    }
    out.content_h = l.px(by + 16.0);
}

/// The achievements the filter shows, in table order.
pub fn filtered(a: &Achievements, f: Filter) -> Vec<usize> {
    (0..a.list.len())
        .filter(|&i| {
            let u = a.is_unlocked(a.list[i].id);
            match f {
                Filter::All => true,
                Filter::Unlocked => u,
                Filter::Locked => !u,
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn draw_achievements(p: &mut Painter, l: &Layout, st: &PanelState, out: &mut PanelOut, top: f32, cx0: f32, cx1: f32, view: Rect) {
    let a = st.achievements;
    let (got_pts, all_pts) = a.points();
    let (got, total) = (a.unlocked.len(), a.list.len());
    // Summary card.
    let card = Rect::new(cx0, top + l.px(16.0), cx1 - cx0, l.px(95.0));
    p.fill_round(card, l.px(4.0), Color::white(0.04));
    p.stroke_round(card, l.px(4.0), 1.0, Color::white(0.08));
    let ix0 = card.x + l.px(12.0);
    let ix1 = card.right() - l.px(12.0);
    let b = super::text::baseline(Font::Sans600, l.f(16.0), card.y + l.px(12.0), l.px(21.0));
    p.text(ix0, b, Font::Sans600, l.f(16.0), 0.0, TEXT, &format!("{got} of {total} unlocked"));
    p.text_right(ix1, b, Font::Mono600, l.f(13.0), 0.0, GOLD, &format!("{got_pts} / {all_pts} pts"));
    let bar = Rect::new(ix0, card.y + l.px(41.0), ix1 - ix0, l.px(6.0));
    p.fill_round(bar, l.px(3.0), Color::white(0.10));
    let fw = if total > 0 { (bar.w * got as f32 / total as f32).round() } else { 0.0 };
    if fw >= 1.0 {
        p.fill_round(Rect::new(bar.x, bar.y, fw, bar.h), l.px(3.0), GOLD);
    }
    let unlocked = got;
    let chips = [(Filter::All, "All", total), (Filter::Unlocked, "Unlocked", unlocked), (Filter::Locked, "Locked", total - unlocked)];
    let mut x = ix0;
    let chip_y = card.y + l.px(57.0);
    if st.focus == 0 {
        out.focus_span = Some((card.y - top, card.bottom() - top));
    }
    for (f, label, n) in chips {
        let count = n.to_string();
        let lw = p.measure(Font::Sans700, l.f(12.0), 0.0, label);
        let nw = p.measure(Font::Mono400, l.f(12.0), 0.0, &count);
        let space = p.measure(Font::Sans500, l.f(12.0), 0.0, " ");
        let w = (lw + space + nw + 2.0 * l.px(8.0)).max(l.px(30.0)).round();
        let r = Rect::new(x, chip_y, w, l.px(26.0));
        let on = st.filter == f;
        let bg = if on { ACCENT } else if st.hover == Some(Hit::Chip(f)) { Color::white(0.10) } else { Color::white(0.06) };
        p.fill_round(r, l.px(3.0), bg);
        let (font, c) = if on { (Font::Sans700, ON_ACCENT) } else { (Font::Sans500, TEXT_CONTROL) };
        let bl = super::text::baseline(font, l.f(12.0), r.y, r.h);
        let tx = r.x + l.px(8.0);
        let w1 = p.text(tx, bl, font, l.f(12.0), 0.0, c, label);
        p.text(tx + w1 + space, bl, Font::Mono400, l.f(12.0), 0.0, c.alpha(0.75), &count);
        if r.intersect(&view).h > 0.0 {
            out.hits.push((r.intersect(&view), Hit::Chip(f)));
        }
        x += w + l.px(4.0);
    }
    if st.focus == 0 {
        p.stroke_round(card.inset(-l.px(2.0)).intersect(&Rect::new(card.x - 2.0, card.y - 4.0, card.w + 4.0, card.h + 8.0)), l.px(5.0), 1.0, ACCENT.alpha(0.55));
    }
    // The list.
    let shown = filtered(a, st.filter);
    out.rows = shown.len() + 1;
    let mut y = card.bottom() + l.px(4.0);
    let name_x = cx0 + l.px(40.0 + 12.0);
    let right_w = l.px(80.0);
    let name_w = cx1 - right_w - l.px(12.0) - name_x;
    for (k, &i) in shown.iter().enumerate() {
        let ach = &a.list[i];
        let u = a.is_unlocked(ach.id);
        let hidden = !u && ach.secret;
        let (name, desc) = if hidden {
            ("Hidden achievement".to_string(), "Keep racing to reveal this one.".to_string())
        } else {
            let d = if u { &ach.description } else { &ach.unachieved };
            let d = if d.is_empty() { if u { &ach.unachieved } else { &ach.description } } else { d };
            (ach.name.clone(), d.clone())
        };
        let lines = super::text::wrap(p.atlas, Font::Sans400, l.f(12.0), &desc, name_w, 2);
        let text_h = l.px(17.0) + l.px(2.0) + lines.len() as f32 * l.px(15.0);
        let inner_h = text_h.max(l.px(40.0));
        let row = Rect::new(cx0, y, cx1 - cx0, l.px(10.0) * 2.0 + inner_h + 1.0);
        y = row.bottom();
        let focused = st.focus == k + 1;
        if focused {
            out.focus_span = Some((row.y - top, row.bottom() - top));
        }
        if row.bottom() < view.y || row.y > view.bottom() {
            continue;
        }
        let frame = Rect::new(row.x - l.px(8.0), row.y, row.w + 2.0 * l.px(8.0), row.h);
        if focused {
            p.fill_round(frame, l.px(3.0), ACCENT.alpha(0.08));
            p.stroke_round(frame, l.px(3.0), 1.0, ACCENT.alpha(0.55));
        } else {
            p.fill(Rect::new(row.x, row.bottom() - 1.0, row.w, 1.0), Color::white(0.06));
        }
        out.hits.push((frame.intersect(&view), Hit::AchRow(k + 1)));
        let inner_top = row.y + l.px(10.0);
        let ib = Rect::new(cx0, inner_top + ((inner_h - l.px(40.0)) / 2.0).round(), l.px(40.0), l.px(40.0));
        if u {
            p.fill_round(ib, l.px(4.0), GOLD.alpha(0.14));
            match &ach.icon {
                Some((w, h, rgba)) => {
                    let n = (ib.w - 2.0) as u32;
                    let key = Key::Image(ach.image_id, n as u16);
                    let g = match p.atlas.get(&key) {
                        Some(g) => g,
                        None => {
                            let px = achievements::resample_premul(*w, *h, rgba, n);
                            p.atlas.insert(key, n, n, 0, 0, 0.0, &px)
                        }
                    };
                    p.region(g, ib.inset(1.0), Color::white(1.0));
                }
                None => p.icon(Icon::Trophy, ib.x + ib.w / 2.0, ib.y + ib.h / 2.0, l.px(20.0), GOLD),
            }
            p.stroke_round(ib, l.px(4.0), 1.0, GOLD.alpha(0.45));
        } else {
            p.fill_round(ib, l.px(4.0), Color::white(0.04));
            p.stroke_round(ib, l.px(4.0), 1.0, Color::white(0.10));
            if hidden {
                p.text_center(ib, Font::Mono600, l.f(16.0), 0.0, TEXT3, "?");
            } else {
                p.icon(Icon::Lock, ib.x + ib.w / 2.0, ib.y + ib.h / 2.0, l.px(18.0), TEXT3);
            }
        }
        let ty = inner_top + ((inner_h - text_h) / 2.0).round();
        let nm = super::text::ellipsize(p.atlas, Font::Sans600, l.f(14.0), 0.0, &name, name_w);
        p.text_box(name_x, ty, l.px(17.0), Font::Sans600, l.f(14.0), 0.0, if u { TEXT } else { TEXT_CONTROL }, &nm);
        for (j, line) in lines.iter().enumerate() {
            p.text_box(name_x, ty + l.px(19.0) + j as f32 * l.px(15.0), l.px(15.0), Font::Sans400, l.f(12.0), 0.0, TEXT2, line);
        }
        let pts_top = inner_top + ((inner_h - l.px(17.0 + 4.0 + 14.0)) / 2.0).round();
        let b = super::text::baseline(Font::Mono600, l.f(13.0), pts_top, l.px(17.0));
        p.text_right(cx1, b, Font::Mono600, l.f(13.0), 0.0, if u { GOLD } else { TEXT3 }, &format!("{} pts", ach.gamerscore));
        if u {
            let d = achievements::date(a.unlocked[&ach.id]);
            let b = super::text::baseline(Font::Mono400, l.f(11.0), pts_top + l.px(21.0), l.px(14.0));
            p.text_right(cx1, b, Font::Mono400, l.f(11.0), 0.0, TEXT2, &d);
        } else {
            let b = super::text::baseline(Font::Sans400, l.f(11.0), pts_top + l.px(21.0), l.px(14.0));
            p.text_right(cx1, b, Font::Sans400, l.f(11.0), 0.0, TEXT3, "Locked");
        }
    }
    if shown.is_empty() {
        p.text_box(cx0, y + l.px(16.0), l.px(17.0), Font::Sans500, l.f(14.0), 0.0, TEXT2, "Nothing here yet.");
        y += l.px(40.0);
    }
    out.content_h = y - top + l.px(16.0);
}

// ---- the toast ----

/// The toast at its phase. `static_bar` draws the design's static state.
pub fn draw_toast(p: &mut Painter, l: &Layout, a: &Achievements, t: &Toast, phase: Phase, elapsed_ms: u64) {
    let r = l.toast();
    let start = p.list.quads.len();
    // Shadow: 0 8 24 rgba(0,0,0,.45), as three soft layers.
    for (grow, alpha) in [(l.px(4.0), 0.14), (l.px(10.0), 0.09), (l.px(16.0), 0.05)] {
        let s = Rect::new(r.x - grow, r.y + l.px(8.0) - grow, r.w + 2.0 * grow, r.h + 2.0 * grow);
        p.fill_round(s, l.px(4.0) + grow, BLACK.alpha(alpha));
    }
    p.fill_round(r, l.px(4.0), TOAST_BG);
    p.stroke_round(r, l.px(4.0), 1.0, GOLD.alpha(0.35));
    let ib = Rect::new(r.x + l.px(12.0), r.y + ((r.h - l.px(44.0)) / 2.0).round(), l.px(44.0), l.px(44.0));
    p.fill_round(ib, l.px(4.0), GOLD.alpha(0.16));
    match a.get(t.id).and_then(|x| x.icon.as_ref().map(|i| (x.image_id, i))) {
        Some((image_id, (w, h, rgba))) => {
            let n = (ib.w - 2.0) as u32;
            let key = Key::Image(image_id, n as u16);
            let g = match p.atlas.get(&key) {
                Some(g) => g,
                None => {
                    let px = achievements::resample_premul(*w, *h, rgba, n);
                    p.atlas.insert(key, n, n, 0, 0, 0.0, &px)
                }
            };
            p.region(g, ib.inset(1.0), Color::white(1.0));
        }
        None => p.icon(Icon::Trophy, ib.x + ib.w / 2.0, ib.y + ib.h / 2.0, l.px(22.0), GOLD),
    }
    p.stroke_round(ib, l.px(4.0), 1.0, GOLD.alpha(0.55));
    // The ring pulses once (700 ms, scale 0.7 → 1.6, fading).
    if !matches!(phase, Phase::Out(_)) && elapsed_ms < 700 {
        let k = achievements::bezier(0.0, 0.0, 0.58, 1.0, elapsed_ms as f32 / 700.0);
        let sc = 0.7 + 0.9 * k;
        let base = ib.inset(-1.0);
        let (cx, cy) = (base.x + base.w / 2.0, base.y + base.h / 2.0);
        let rr = Rect::new((cx - base.w * sc / 2.0).round(), (cy - base.h * sc / 2.0).round(), (base.w * sc).round(), (base.h * sc).round());
        p.stroke_round(rr, l.px(4.0) * sc, l.px(2.0).max(1.0), GOLD.alpha(0.9 * (1.0 - k)));
    }
    // Points on the right, text in between.
    let pw = p.measure(Font::Mono600, l.f(16.0), 0.0, &format!("+{}", t.points));
    let sw = p.measure(Font::Mono400, l.f(11.0), 0.0, "pts");
    let right = r.right() - l.px(14.0);
    let pb = super::text::baseline(Font::Mono600, l.f(16.0), r.y, r.h);
    p.text(right - sw - l.px(3.0) - pw, pb, Font::Mono600, l.f(16.0), 0.0, GOLD, &format!("+{}", t.points));
    p.text(right - sw, pb, Font::Mono400, l.f(11.0), 0.0, GOLD, "pts");
    let tx = ib.right() + l.px(12.0);
    let tw = right - sw - l.px(3.0) - pw - l.px(12.0) - tx;
    let top = r.y + ((r.h - l.px(13.0 + 2.0 + 19.0)) / 2.0).round();
    p.text_box(tx, top, l.px(13.0), Font::Sans700, l.f(11.0), l.f(11.0) * 0.1, GOLD, "ACHIEVEMENT UNLOCKED");
    let name = super::text::ellipsize(p.atlas, Font::Sans600, l.f(16.0), 0.0, &t.name, tw);
    p.text_box(tx, top + l.px(15.0), l.px(19.0), Font::Sans600, l.f(16.0), 0.0, TEXT, &name);
    // The 2 px bar along the bottom drains during the hold.
    let fill = match phase {
        Phase::In(_) => 1.0,
        Phase::Hold(f) => f,
        Phase::Out(_) => 0.0,
    };
    let track = Rect::new(r.x + 1.0, r.bottom() - 1.0 - l.px(2.0), r.w - 2.0, l.px(2.0));
    p.fill(track, Color::white(0.06));
    let fw = (track.w * fill).round();
    if fw > 0.0 {
        p.fill(Rect::new(track.x, track.y, fw, track.h), GOLD);
    }
    // Motion: in = rise 20 and grow from 0.96 (ease 0.2,0.8,0.2,1) with a
    // 200 ms fade; out = fade and sink 8 (ease-in, 400 ms).
    let (cx, cy) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    match phase {
        Phase::In(t) => {
            let e = achievements::ease_out_back(t);
            let fade = achievements::bezier(0.0, 0.0, 0.58, 1.0, (elapsed_ms as f32 / 200.0).min(1.0));
            p.list.transform_from(start, cx, cy, 0.96 + 0.04 * e, 0.0, (l.f(20.0) * (1.0 - e)).round(), fade);
        }
        Phase::Out(t) => {
            let e = achievements::bezier(0.42, 0.0, 1.0, 1.0, t);
            p.list.transform_from(start, cx, cy, 1.0, 0.0, (l.f(8.0) * e).round(), 1.0 - e);
        }
        Phase::Hold(_) => {}
    }
}
