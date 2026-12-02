//! The spec's scaling and anchoring: sizes are authored in base units
//! (the 1920x1080 values), multiplied by `s = clamp(H/1080, 1.0, 1.2) x
//! uiScale` and rounded; hairlines stay 1 px. Only the height sets `s`, and
//! elements anchor to the swapchain edges, never taking a width from W.

use super::draw::Rect;
use super::settings::{Corner, StatsMode, UiScale};

pub const MARGIN: f32 = 16.0;
pub const STATS_COMPACT: (f32, f32) = (288.0, 30.0);
pub const STATS_EXPANDED: (f32, f32) = (248.0, 320.0);
pub const PANEL_W: f32 = 400.0;
pub const PANEL_H: f32 = 720.0;
pub const TOAST: (f32, f32) = (360.0, 68.0);
pub const TOAST_BOTTOM: f32 = 56.0;

/// The scale factor for a swapchain height.
pub fn scale(height: u32, ui: UiScale) -> f32 {
    let base = (height as f32 / 1080.0).clamp(1.0, 1.2);
    let k = match ui {
        // Above 1800 lines (4K) Auto means 1.5, so the cap doesn't leave text tiny.
        UiScale::Auto if height > 1800 => 1.5,
        UiScale::Auto => 1.0,
        UiScale::P75 => 0.75,
        UiScale::P100 => 1.0,
        UiScale::P125 => 1.25,
        UiScale::P150 => 1.5,
    };
    base * k
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    pub s: f32,
}

impl Layout {
    pub fn new(width: u32, height: u32, ui: UiScale) -> Layout {
        Layout { width, height, s: scale(height, ui) }
    }

    /// A base size in pixels.
    pub fn px(&self, base: f32) -> f32 {
        (base * self.s).round()
    }

    /// Unrounded (font sizes).
    pub fn f(&self, base: f32) -> f32 {
        base * self.s
    }

    pub fn margin(&self) -> f32 {
        self.px(MARGIN)
    }

    /// The stats variant "default" picks: compact under 900 lines.
    pub fn default_stats(&self) -> StatsMode {
        if self.height < 900 { StatsMode::Compact } else { StatsMode::Full }
    }

    /// The stats panel's rectangle in its corner.
    pub fn stats(&self, mode: StatsMode, corner: Corner) -> Rect {
        let (bw, bh) = if mode == StatsMode::Compact { STATS_COMPACT } else { STATS_EXPANDED };
        let (w, h, m) = (self.px(bw), self.px(bh), self.margin());
        let (sw, sh) = (self.width as f32, self.height as f32);
        let x = if matches!(corner, Corner::TopLeft | Corner::BottomLeft) { m } else { sw - m - w };
        let y = if matches!(corner, Corner::TopLeft | Corner::TopRight) { m } else { sh - m - h };
        Rect::new(x, y, w, h)
    }

    /// The right panel: right edge minus the margin, centred vertically,
    /// height min(720, H/s - 2 x 16) base units.
    pub fn panel(&self) -> Rect {
        let base_h = PANEL_H.min(self.height as f32 / self.s - 2.0 * MARGIN);
        let (w, h) = (self.px(PANEL_W), self.px(base_h));
        let x = self.width as f32 - self.margin() - w;
        let y = ((self.height as f32 - h) / 2.0).round();
        Rect::new(x, y, w, h)
    }

    /// The toast: centred, its bottom 56 base units above the screen's.
    pub fn toast(&self) -> Rect {
        let (w, h) = (self.px(TOAST.0), self.px(TOAST.1));
        let x = ((self.width as f32 - w) / 2.0).round();
        let y = self.height as f32 - self.px(TOAST_BOTTOM) - h;
        Rect::new(x, y, w, h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(w: u32, h: u32) -> Layout {
        Layout::new(w, h, UiScale::Auto)
    }

    #[test]
    fn scale_at_the_three_targets() {
        assert_eq!(l(1280, 800).s, 1.0); // Steam Deck: the floor
        assert_eq!(l(1920, 1080).s, 1.0);
        assert_eq!(l(3440, 1440).s, 1.2); // 21:9 1440p: the cap
        assert_eq!(l(2560, 1440).s, 1.2);
        assert!((l(3840, 2160).s - 1.8).abs() < 1e-5); // 4K: Auto = 1.5 x the cap
        assert_eq!(Layout::new(1920, 1080, UiScale::P125).s, 1.25);
    }

    #[test]
    fn sizes_match_the_spec_table() {
        // Spec "Sizes per resolution": base, 1280x800, 1920x1080, 3440x1440.
        let deck = l(1280, 800);
        let fhd = l(1920, 1080);
        let uw = l(3440, 1440);
        assert_eq!(deck.margin(), 16.0);
        assert_eq!(uw.margin(), 19.0);
        let s = uw.stats(StatsMode::Full, Corner::TopLeft);
        assert_eq!((s.x, s.y, s.w, s.h), (19.0, 19.0, 298.0, 384.0));
        let s = uw.stats(StatsMode::Compact, Corner::TopLeft);
        assert_eq!((s.w, s.h), (346.0, 36.0));
        let s = fhd.stats(StatsMode::Full, Corner::TopLeft);
        assert_eq!((s.x, s.y, s.w, s.h), (16.0, 16.0, 248.0, 320.0));
        // Panel: 400x720 base, 480x864 at 1440 lines, right-anchored, centred.
        let p = uw.panel();
        assert_eq!((p.w, p.h), (480.0, 864.0));
        assert_eq!(p.right(), 3440.0 - 19.0);
        assert_eq!(p.y, ((1440.0 - 864.0) / 2.0f32).round());
        let p = fhd.panel();
        assert_eq!((p.x, p.y, p.w, p.h), (1920.0 - 16.0 - 400.0, 180.0, 400.0, 720.0));
        // On the Deck the panel still fits (min(720, 800 - 32) = 720).
        let p = deck.panel();
        assert_eq!((p.w, p.h, p.y), (400.0, 720.0, 40.0));
        // Toast: centred, bottom 56 base units up.
        let t = uw.toast();
        assert_eq!((t.w, t.h), (432.0, 82.0));
        assert_eq!(t.bottom(), 1440.0 - 67.0);
        assert_eq!(t.x, ((3440.0 - 432.0) / 2.0f32).round());
        let t = deck.toast();
        assert_eq!((t.x, t.y, t.w, t.h), (460.0, 800.0 - 56.0 - 68.0, 360.0, 68.0));
    }

    #[test]
    fn short_screens_shrink_the_panel_not_the_text() {
        // 1280x720: s stays 1.0, the panel is 720 - 32 = 688 high.
        let p = l(1280, 720).panel();
        assert_eq!((p.h, p.y), (688.0, 16.0));
        // 150% UI on the Deck: height in base units = 800/1.5 - 32.
        let k = Layout::new(1280, 800, UiScale::P150);
        assert_eq!(k.panel().h, ((800.0 / 1.5 - 32.0) * 1.5f32).round());
        assert!(k.panel().bottom() <= 800.0);
    }

    #[test]
    fn corners_and_default_variant() {
        let d = l(1280, 800);
        assert_eq!(d.default_stats(), StatsMode::Compact);
        assert_eq!(l(3440, 1440).default_stats(), StatsMode::Full);
        let r = d.stats(StatsMode::Compact, Corner::BottomRight);
        assert_eq!((r.right(), r.bottom()), (1264.0, 784.0));
        // Nothing takes its width from W: 21:9 and 16:9 at 1440 lines match.
        assert_eq!(l(3440, 1440).panel().w, l(2560, 1440).panel().w);
        assert_eq!(l(3440, 1440).toast().h, l(2560, 1440).toast().h);
    }
}
