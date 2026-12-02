//! The F1 panel's settings, persisted to `<user>/settings.toml`.
//!
//! Wired: VSync (the window's present mode), UI scale, show stats, stats
//! corner, master / music / effects volume (the audio mixer's master gain
//! and XAudio's two voice categories). Shown as "SOON" and only stored:
//! resolution scale, frame limit, MSAA (no runtime switch yet), controller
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum FrameLimit {
    #[serde(rename = "30")]
    F30,
    #[default]
    #[serde(rename = "60")]
    F60,
    #[serde(rename = "120")]
    F120,
    Off,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Msaa {
    Off,
    #[default]
    #[serde(rename = "2x")]
    X2,
    #[serde(rename = "4x")]
    X4,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Percent, 50-200 (not wired yet).
    pub resolution_scale: u32,
    pub vsync: bool,
    pub frame_limit: FrameLimit,
    pub msaa: Msaa,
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
            resolution_scale: 100,
            vsync: true,
            frame_limit: FrameLimit::default(),
            msaa: Msaa::default(),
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
        self.resolution_scale = self.resolution_scale.clamp(50, 200);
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
        let _ = std::fs::remove_dir_all(&dir);
    }
}
