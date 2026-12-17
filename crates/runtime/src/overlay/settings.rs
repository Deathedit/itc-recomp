//! The F1 panel's settings, persisted to `<user>/settings.toml`.
//!
//! Wired: VSync (the window's present mode), MSAA (the renderer, live), UI
//! scale, show stats, stats corner, master / music / effects volume (the
//! audio mixer's master gain and XAudio's two voice categories), Frame limit
//! and Menu limit (game::framerate, live), Resolution (the renderer's scale,
//! live), Aspect ratio (21:9 gameplay, the renderer, live), Shadows and
//! Reflections (their render targets' resolution, the renderer, live),
//! Window (windowed or borderless full screen, the window, live; Alt+Enter
//! and F11 switch it too). Shown as "SOON" and only stored: controller
//! mapping, keyboard bindings.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UiScale {
    #[default]
    Auto,
    #[serde(rename = "75")]
    P75,
    #[serde(rename = "100")]
    P100,
    #[serde(rename = "125")]
    P125,
    #[serde(rename = "150")]
    P150,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StatsMode {
    #[default]
    Off,
    Compact,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Corner {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// The game's simulation rate. The game steps a fixed amount per frame, so
/// rates above 30 rescale its per-frame constants (game/framerate.rs,
/// docs/framerate.md). A change applies at the game's next frame;
/// `ITC_FRAMERATE` overrides the saved one at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FrameLimit {
    #[default]
    #[serde(rename = "30", alias = "off")]
    F30,
    #[serde(rename = "60")]
    F60,
    #[serde(rename = "120")]
    F120,
    #[serde(rename = "240")]
    F240,
}

impl FrameLimit {
    pub fn rate(self) -> u32 {
        match self {
            FrameLimit::F30 => 30,
            FrameLimit::F60 => 60,
            FrameLimit::F120 => 120,
            FrameLimit::F240 => 240,
        }
    }
}

/// The Menu limit: every scene but a race (title, menus, the Quest Mode
/// hub, the shops, movies) runs at most at this rate, since menu input and
/// timers aren't all rescaled for higher rates; races run at the Frame
/// limit. `ITC_MENU_RATE` overrides it at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum MenuLimit {
    #[default]
    #[serde(rename = "30", alias = "same")]
    F30,
    #[serde(rename = "60")]
    F60,
}

impl MenuLimit {
    /// The cap in frames/s; 0: none.
    pub fn cap(self) -> u32 {
        match self {
            MenuLimit::F30 => 30,
            MenuLimit::F60 => 60,
        }
    }
}

/// The renderer's internal resolution: every render target (and resolved
/// texture, and the presented frame) at this multiple of the game's size.
/// Applied live by the renderer at the next frame boundary; `ITC_RES_SCALE`
/// in the environment overrides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Resolution {
    #[default]
    #[serde(rename = "1x")]
    X1,
    #[serde(rename = "2x")]
    X2,
    #[serde(rename = "3x")]
    X3,
    #[serde(rename = "4x")]
    X4,
}

impl Resolution {
    pub fn scale(self) -> u32 {
        match self {
            Resolution::X1 => 1,
            Resolution::X2 => 2,
            Resolution::X3 => 3,
            Resolution::X4 => 4,
        }
    }
}

/// Gameplay (races and free roam) at 16:9, or widened to the window's
/// ultrawide shape (21:9 to 2.4:1); menus, movies and the 2D UI stay 16:9.
/// Applied live by the renderer at the next frame boundary; `ITC_ASPECT` in
/// the environment overrides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Aspect {
    #[default]
    #[serde(rename = "16:9")]
    Standard,
    #[serde(rename = "21:9")]
    Wide,
}

/// MSAA of the game's EDRAM render targets: 1x everywhere, or the sample
/// counts the game asks for (2X/4X). Applied live by the renderer at the next
/// frame boundary; `ITC_MSAA` in the environment overrides it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Msaa {
    Off,
    #[default]
    #[serde(alias = "2x", alias = "4x")]
    Game,
}

/// The resolution of an offscreen effect's render targets: High at the
/// frame's resolution, Medium at most 2x, Low at the game's own (1x).
/// Applied live by the renderer at the next frame boundary; `ITC_SHADOWS` /
/// `ITC_REFLECTIONS` in the environment override them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Detail {
    Low,
    Medium,
    #[default]
    High,
}

impl Detail {
    /// The most resolution scale the targets get.
    pub fn cap(self) -> u32 {
        match self {
            Detail::Low => 1,
            Detail::Medium => 2,
            Detail::High => u32::MAX,
        }
    }
}

/// The game window: a window, or borderless full screen (the whole display
/// at the desktop's resolution, no mode change). Applied live by the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum WindowMode {
    #[default]
    Windowed,
    #[serde(alias = "fullscreen")]
    Borderless,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub resolution: Resolution,
    pub vsync: bool,
    pub frame_limit: FrameLimit,
    pub menu_limit: MenuLimit,
    pub msaa: Msaa,
    pub aspect: Aspect,
    pub shadows: Detail,
    pub reflections: Detail,
    pub window: WindowMode,
    pub ui_scale: UiScale,
    pub show_stats: StatsMode,
    pub stats_corner: Corner,
    /// Percent, 0-100.
    pub master_volume: u32,
    pub music_volume: u32,
    pub effects_volume: u32,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            resolution: Resolution::default(),
            vsync: true,
            frame_limit: FrameLimit::default(),
            menu_limit: MenuLimit::default(),
            msaa: Msaa::default(),
            aspect: Aspect::default(),
            shadows: Detail::default(),
            reflections: Detail::default(),
            window: WindowMode::default(),
            ui_scale: UiScale::Auto,
            show_stats: StatsMode::Off,
            stats_corner: Corner::TopLeft,
            master_volume: 100,
            music_volume: 100,
            effects_volume: 100,
        }
    }
}

pub fn path(user: &Path) -> PathBuf {
    user.join("settings.toml")
}

impl Settings {
    pub fn load(user: &Path) -> Settings {
        let p = path(user);
        match std::fs::read_to_string(&p) {
            Ok(text) => match toml::from_str::<Settings>(&text) {
                Ok(s) => s.clamped(),
                Err(e) => {
                    tracing::warn!("[overlay] {}: {e}; using defaults", p.display());
                    Settings::default()
                }
            },
            Err(_) => Settings::default(),
        }
    }

    pub fn save(&self, user: &Path) {
        let p = path(user);
        let text = format!("# Runtime overlay settings (F1 / hold Back+Start).\n{}", toml::to_string(self).unwrap_or_default());
        if let Err(e) = std::fs::create_dir_all(user).and_then(|_| std::fs::write(&p, text)) {
            tracing::warn!("[overlay] writing {}: {e}", p.display());
        }
    }

    fn clamped(mut self) -> Settings {
        self.master_volume = self.master_volume.min(100);
        self.music_volume = self.music_volume.min(100);
        self.effects_volume = self.effects_volume.min(100);
        self
    }

    /// Pushes the wired settings to the mixer (env overrides win at start).
    pub fn apply_audio(&self, at_start: bool) {
        let env = |n: &str| at_start && std::env::var(n).is_ok();
        if !env("ITC_VOLUME") {
            crate::apu::set_master_volume(self.master_volume as f32 / 100.0);
        }
        if !env("ITC_VOLUME_EFFECTS") {
            crate::apu::set_category_volume(0, self.effects_volume as f32 / 100.0);
        }
        if !env("ITC_VOLUME_MUSIC") {
            crate::apu::set_category_volume(1, self.music_volume as f32 / 100.0);
        }
    }

    /// Hands the MSAA choice to the renderer (it applies it at a frame
    /// boundary; `ITC_MSAA` set in the environment wins).
    pub fn apply_msaa(&self) {
        crate::gpu::vk::set_msaa_setting(self.msaa == Msaa::Game);
    }

    /// Hands the resolution to the renderer (applied at a frame boundary;
    /// `ITC_RES_SCALE` set in the environment wins).
    pub fn apply_resolution(&self) {
        crate::gpu::vk::set_resolution_setting(self.resolution.scale());
        crate::gpu::vk::set_aspect_setting(self.aspect == Aspect::Wide);
        crate::gpu::vk::set_detail_settings(self.shadows.cap(), self.reflections.cap());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_defaults() {
        let dir = std::env::temp_dir().join(format!("itc-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(Settings::load(&dir), Settings::default());
        let s = Settings { show_stats: StatsMode::Full, ui_scale: UiScale::P125, stats_corner: Corner::BottomRight, music_volume: 40, ..Default::default() };
        s.save(&dir);
        let text = std::fs::read_to_string(path(&dir)).unwrap();
        assert!(text.contains("show_stats = \"full\""), "{text}");
        assert!(text.contains("ui_scale = \"125\""), "{text}");
        assert_eq!(Settings::load(&dir), s);
        // Unknown or missing keys fall back to defaults.
        std::fs::write(path(&dir), "vsync = false\nfoo = 1\n").unwrap();
        let l = Settings::load(&dir);
        assert!(!l.vsync);
        assert_eq!(l.master_volume, 100);
        // Values from before MSAA was wired; the frame limits.
        std::fs::write(path(&dir), "msaa = \"4x\"\nframe_limit = \"60\"\n").unwrap();
        let l = Settings::load(&dir);
        assert_eq!((l.msaa, l.frame_limit), (Msaa::Game, FrameLimit::F60));
        assert_eq!(l.menu_limit, MenuLimit::F30);
        // The old percent slider's key is ignored; the resolution steps.
        std::fs::write(path(&dir), "resolution_scale = 150\nresolution = \"3x\"\n").unwrap();
        assert_eq!(Settings::load(&dir).resolution, Resolution::X3);
        std::fs::write(path(&dir), "menu_limit = \"60\"\n").unwrap();
        assert_eq!(Settings::load(&dir).menu_limit, MenuLimit::F60);
        std::fs::write(path(&dir), "frame_limit = \"off\"\n").unwrap();
        assert_eq!(Settings::load(&dir).frame_limit, FrameLimit::F30);
        std::fs::write(path(&dir), "msaa = \"off\"\n").unwrap();
        assert_eq!(Settings::load(&dir).msaa, Msaa::Off);
        let s = Settings { msaa: Msaa::Off, ..Default::default() };
        s.save(&dir);
        assert!(std::fs::read_to_string(path(&dir)).unwrap().contains("msaa = \"off\""));
        std::fs::write(path(&dir), "window = \"borderless\"\n").unwrap();
        assert_eq!(Settings::load(&dir).window, WindowMode::Borderless);
        assert_eq!(Settings::default().window, WindowMode::Windowed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
