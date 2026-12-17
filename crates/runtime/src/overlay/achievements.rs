//! The title's achievements (from the XEX's XDBF resource), the unlocks
//! (from XUserWriteAchievements, XAM message 0xB0025), persisted per
//! profile in `<user>/achievements/<XUID>.toml`, and the toast queue.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};

pub struct Achievement {
    pub id: u16,
    pub name: String,
    pub description: String,
    pub unachieved: String,
    pub gamerscore: u16,
    pub image_id: u32,
    pub secret: bool,
    /// The 64x64 icon, straight RGBA.
    pub icon: Option<(u32, u32, Vec<u8>)>,
}

#[derive(Default)]
pub struct Achievements {
    pub list: Vec<Achievement>,
    /// id -> unix time of the unlock.
    pub unlocked: BTreeMap<u16, u64>,
    path: Option<PathBuf>,
    pub toasts: ToastQueue,
}

#[derive(Serialize, Deserialize, Default)]
struct File {
    #[serde(default)]
    unlocked: Vec<Unlock>,
}

#[derive(Serialize, Deserialize)]
struct Unlock {
    id: u16,
    name: String,
    time: u64,
}

/// A PNG as straight RGBA.
pub fn decode_png(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut d = png::Decoder::new(std::io::Cursor::new(data));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info().ok()?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let n = (w * h) as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..n * 4].to_vec(),
        png::ColorType::Rgb => buf[..n * 3].chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..n * 2].chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => buf[..n].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return None, // EXPAND turns these into RGB(A)
    };
    Some((w, h, rgba))
}

/// An image resampled (area average) to n x n, premultiplied.
pub fn resample_premul(w: u32, h: u32, rgba: &[u8], n: u32) -> Vec<u8> {
    let mut out = vec![0u8; (n * n * 4) as usize];
    let (sx, sy) = (w as f32 / n as f32, h as f32 / n as f32);
    for y in 0..n {
        for x in 0..n {
            let (x0, x1) = ((x as f32 * sx) as u32, (((x + 1) as f32 * sx).ceil() as u32).min(w).max((x as f32 * sx) as u32 + 1));
            let (y0, y1) = ((y as f32 * sy) as u32, (((y + 1) as f32 * sy).ceil() as u32).min(h).max((y as f32 * sy) as u32 + 1));
            let mut acc = [0f32; 4];
            let mut cnt = 0.0f32;
            for yy in y0..y1 {
                for xx in x0..x1 {
                    let i = ((yy * w + xx) * 4) as usize;
                    let a = rgba[i + 3] as f32 / 255.0;
                    acc[0] += rgba[i] as f32 * a;
                    acc[1] += rgba[i + 1] as f32 * a;
                    acc[2] += rgba[i + 2] as f32 * a;
                    acc[3] += rgba[i + 3] as f32;
                    cnt += 1.0;
                }
            }
            let o = ((y * n + x) * 4) as usize;
            for k in 0..4 {
                out[o + k] = (acc[k] / cnt.max(1.0) + 0.5) as u8;
            }
        }
    }
    out
}

impl Achievements {
    /// The list from the XEX (empty if it has no XDBF).
    pub fn from_xex(x: &xex::Xex) -> Vec<Achievement> {
        let Some(blob) = x.xdbf() else { return Vec::new() };
        let db = match xex::xdbf::Xdbf::parse(blob) {
            Ok(db) => db,
            Err(e) => {
                tracing::warn!("[overlay] XDBF: {e:#}");
                return Vec::new();
            }
        };
        let infos = match db.achievement_infos() {
            Ok(v) => v,
            Err(e) => {
                tracing::warn!("[overlay] XDBF achievements: {e:#}");
                return Vec::new();
            }
        };
        infos
            .into_iter()
            .map(|a| Achievement {
                icon: db.image(a.image_id as u64).and_then(decode_png),
                id: a.id,
                name: a.name,
                description: a.description,
                unachieved: a.unachieved,
                gamerscore: a.gamerscore,
                image_id: a.image_id,
                secret: a.secret,
            })
            .collect()
    }

    pub fn set_list(&mut self, list: Vec<Achievement>) {
        let total: u32 = list.iter().map(|a| a.gamerscore as u32).sum();
        tracing::info!("[overlay] {} achievements ({} gamerscore) from the XDBF", list.len(), total);
        self.list = list;
    }

    /// Where this profile's unlocks live; loads them.
    pub fn set_profile(&mut self, user: &Path, xuid: u64) {
        let path = user.join("achievements").join(format!("{xuid:016X}.toml"));
        if let Ok(text) = std::fs::read_to_string(&path) {
            match toml::from_str::<File>(&text) {
                Ok(f) => self.unlocked = f.unlocked.into_iter().map(|u| (u.id, u.time)).collect(),
                Err(e) => tracing::warn!("[overlay] {}: {e}", path.display()),
            }
        }
        self.path = Some(path);
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        let f = File {
            unlocked: self
                .unlocked
                .iter()
                .map(|(&id, &time)| Unlock { id, time, name: self.get(id).map(|a| a.name.clone()).unwrap_or_default() })
                .collect(),
        };
        let text = toml::to_string(&f).unwrap_or_default();
        if let Err(e) = path.parent().map_or(Ok(()), std::fs::create_dir_all).and_then(|_| std::fs::write(path, text)) {
            tracing::warn!("[overlay] writing {}: {e}", path.display());
        }
    }

    pub fn get(&self, id: u16) -> Option<&Achievement> {
        self.list.iter().find(|a| a.id == id)
    }

    pub fn is_unlocked(&self, id: u16) -> bool {
        self.unlocked.contains_key(&id)
    }

    /// Unlocks an achievement: records it and queues a toast. False when
    /// unknown or already unlocked.
    /// Unlocks `id` (once), with a toast if `toast`.
    pub fn unlock(&mut self, id: u16, now_ms: u64, toast: bool) -> bool {
        let Some(a) = self.get(id) else {
            tracing::warn!("[overlay] unlock of unknown achievement {id}");
            return false;
        };
        if self.unlocked.contains_key(&id) {
            return false;
        }
        let (name, points) = (a.name.clone(), a.gamerscore);
        tracing::info!("[overlay] achievement unlocked: {id} \"{name}\" ({points} G){}", if toast { "" } else { ", from the save, no toast" });
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        self.unlocked.insert(id, time);
        self.save();
        if toast {
            self.toasts.push(Toast { id, name, points }, now_ms);
        }
        true
    }

    pub fn points(&self) -> (u32, u32) {
        let got = self.list.iter().filter(|a| self.is_unlocked(a.id)).map(|a| a.gamerscore as u32).sum();
        (got, self.list.iter().map(|a| a.gamerscore as u32).sum())
    }
}

/// yyyy-mm-dd (UTC) of a unix time.
pub fn date(unix: u64) -> String {
    let days = (unix / 86400) as i64;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + (m <= 2) as i64;
    format!("{y:04}-{m:02}-{d:02}")
}

// ---- the toast queue ----

pub const IN_MS: u64 = 280;
pub const HOLD_MS: u64 = 4500;
pub const HOLD_SHORT_MS: u64 = 2500;
pub const OUT_MS: u64 = 400;
pub const GAP_MS: u64 = 250;

#[derive(Clone, Debug, PartialEq)]
pub struct Toast {
    pub id: u16,
    pub name: String,
    pub points: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Phase {
    /// 280 ms in: t 0..1.
    In(f32),
    /// The hold: the bar's fill, 1..0.
    Hold(f32),
    /// 400 ms out: t 0..1.
    Out(f32),
}

#[derive(Default)]
pub struct ToastQueue {
    waiting: VecDeque<(Toast, u64)>,
    current: Option<(Toast, u64, u64)>,
    /// When the next toast may start (the last one's end + the gap).
    free_at: u64,
}

impl ToastQueue {
    pub fn push(&mut self, t: Toast, now: u64) {
        self.waiting.push_back((t, now));
    }

    pub fn is_idle(&self) -> bool {
        self.current.is_none() && self.waiting.is_empty()
    }

    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// The toast showing at `now`, its phase and ms since it started.
    pub fn state(&mut self, now: u64) -> Option<(Toast, Phase, u64)> {
        loop {
            if let Some((t, start, hold)) = &self.current {
                let el = now.saturating_sub(*start);
                if el < IN_MS + hold + OUT_MS {
                    let phase = if el < IN_MS {
                        Phase::In(el as f32 / IN_MS as f32)
                    } else if el < IN_MS + hold {
                        Phase::Hold(1.0 - (el - IN_MS) as f32 / *hold as f32)
                    } else {
                        Phase::Out((el - IN_MS - hold) as f32 / OUT_MS as f32)
                    };
                    return Some((t.clone(), phase, el));
                }
                self.free_at = start + IN_MS + hold + OUT_MS + GAP_MS;
                self.current = None;
            }
            let (t, queued) = self.waiting.front().cloned()?;
            let start = self.free_at.max(queued);
            if now < start {
                return None;
            }
            self.waiting.pop_front();
            // More than three waiting (this one included): a shorter hold.
            let hold = if self.waiting.len() >= 3 { HOLD_SHORT_MS } else { HOLD_MS };
            self.current = Some((t, start, hold));
        }
    }
}

/// cubic-bezier(0.2, 0.8, 0.2, 1) at time t (the toast's entrance).
pub fn ease_out_back(t: f32) -> f32 {
    bezier(0.2, 0.8, 0.2, 1.0, t)
}

/// CSS cubic-bezier(x1, y1, x2, y2) evaluated at x = t.
pub fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let c = |a: f32, b: f32, s: f32| 3.0 * a * s * (1.0 - s) * (1.0 - s) + 3.0 * b * s * s * (1.0 - s) + s * s * s;
    // Solve x(s) = t by bisection.
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if c(x1, x2, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    c(y1, y2, (lo + hi) / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toast(id: u16) -> Toast {
        Toast { id, name: format!("A{id}"), points: 10 }
    }

    #[test]
    fn one_toast_timing() {
        let mut q = ToastQueue::default();
        q.push(toast(1), 1000);
        assert!(q.state(999).is_none());
        assert_eq!(q.state(1000).unwrap().1, Phase::In(0.0));
        assert_eq!(q.state(1140).unwrap().1, Phase::In(0.5));
        assert_eq!(q.state(1280).unwrap().1, Phase::Hold(1.0));
        assert_eq!(q.state(1280 + 2250).unwrap().1, Phase::Hold(0.5));
        assert_eq!(q.state(1280 + 4500).unwrap().1, Phase::Out(0.0));
        assert_eq!(q.state(1280 + 4500 + 200).unwrap().1, Phase::Out(0.5));
        // Gone at 0 + 280 + 4500 + 400 = 5180 ms after it started.
        assert!(q.state(1000 + 5180).is_none());
        assert!(q.is_idle());
    }

    #[test]
    fn fifo_with_gap_and_short_holds() {
        let mut q = ToastQueue::default();
        for i in 1..=5 {
            q.push(toast(i), 0);
        }
        // Five waiting: the first two get the 2500 ms hold.
        let (t, p, _) = q.state(0).unwrap();
        assert_eq!((t.id, p), (1, Phase::In(0.0)));
        let end1 = IN_MS + HOLD_SHORT_MS + OUT_MS;
        assert_eq!(q.state(end1 - 1).unwrap().0.id, 1);
        // The 250 ms gap.
        assert!(q.state(end1).is_none());
        assert!(q.state(end1 + GAP_MS - 1).is_none());
        let start2 = end1 + GAP_MS;
        assert_eq!(q.state(start2).unwrap().0.id, 2);
        let start3 = start2 + IN_MS + HOLD_SHORT_MS + OUT_MS + GAP_MS;
        // Toast 3 starts with two behind it: the full hold again.
        let (t, p, _) = q.state(start3 + IN_MS).unwrap();
        assert_eq!((t.id, p), (3, Phase::Hold(1.0)));
        let start4 = start3 + IN_MS + HOLD_MS + OUT_MS + GAP_MS;
        assert_eq!(q.state(start4).unwrap().0.id, 4);
        // Sparse polling (headless dumps) keeps the same timeline.
        let start5 = start4 + IN_MS + HOLD_MS + OUT_MS + GAP_MS;
        let (t, p, _) = q.state(start5 + IN_MS + HOLD_MS / 2).unwrap();
        assert_eq!((t.id, p), (5, Phase::Hold(0.5)));
        assert!(q.state(start5 + 10_000).is_none());
    }

    #[test]
    fn easing_and_dates() {
        assert!((ease_out_back(0.0)).abs() < 1e-4);
        assert!((ease_out_back(1.0) - 1.0).abs() < 1e-4);
        assert!(ease_out_back(0.5) > 0.8); // fast start, long settle
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(1_796_083_200), "2026-12-01");
    }

    #[test]
    fn resample_averages() {
        // 2x2 → 1x1: two opaque white, two transparent.
        let img = [255, 255, 255, 255, 0, 0, 0, 0, 255, 255, 255, 255, 0, 0, 0, 0];
        assert_eq!(resample_premul(2, 2, &img, 1), vec![128, 128, 128, 128]);
    }
}
