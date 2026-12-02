//! The design's line icons (24-unit SVG view boxes, round caps), as
//! polylines rasterised by distance to the stroke into the atlas at the
//! final pixel size, tinted by the vertex colour.

use super::draw::{Atlas, Key, Region};
use std::f32::consts::PI;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Icon {
    Gauge,
    Close,
    Sliders,
    Trophy,
    Lock,
    Chevron,
}

enum Shape {
    /// Points and stroke width (view-box units).
    Line(Vec<(f32, f32)>, f32),
    /// Filled dot: centre and radius.
    Dot(f32, f32, f32),
    /// Stroked circle: centre, radius, width.
    Circle(f32, f32, f32, f32),
}

/// Points along an arc (angles in radians, y down).
fn arc(cx: f32, cy: f32, r: f32, from: f32, to: f32) -> Vec<(f32, f32)> {
    let n = 20;
    (0..=n)
        .map(|i| {
            let t = from + (to - from) * i as f32 / n as f32;
            (cx + r * t.cos(), cy + r * t.sin())
        })
        .collect()
}

fn chain(parts: &[Vec<(f32, f32)>]) -> Vec<(f32, f32)> {
    parts.iter().flatten().copied().collect()
}

fn shapes(icon: Icon) -> Vec<Shape> {
    use Shape::*;
    match icon {
        // M4.5 17 a9 9 0 1 1 15 0 (centre (12, 12.03), over the top);
        // M12 13 l4.5 -4.5; dot at (12, 13).
        Icon::Gauge => {
            let cy = 17.0 - (81.0f32 - 56.25).sqrt();
            let a0 = (17.0 - cy).atan2(4.5 - 12.0);
            let a1 = (17.0 - cy).atan2(19.5 - 12.0) + 2.0 * PI;
            vec![Line(arc(12.0, cy, 9.0, a0, a1), 2.0), Line(vec![(12.0, 13.0), (16.5, 8.5)], 2.0), Dot(12.0, 13.0, 1.4)]
        }
        Icon::Close => vec![Line(vec![(6.0, 6.0), (18.0, 18.0)], 2.0), Line(vec![(18.0, 6.0), (6.0, 18.0)], 2.0)],
        Icon::Sliders => vec![
            Line(vec![(4.0, 7.0), (14.0, 7.0)], 2.0),
            Line(vec![(18.0, 7.0), (20.0, 7.0)], 2.0),
            Circle(16.0, 7.0, 2.0, 2.0),
            Line(vec![(4.0, 17.0), (6.0, 17.0)], 2.0),
            Line(vec![(10.0, 17.0), (20.0, 17.0)], 2.0),
            Circle(8.0, 17.0, 2.0, 2.0),
        ],
        // M7 4h10v5a5 5 0 0 1-10 0V4z; the handles; stem; base.
        Icon::Trophy => vec![
            Line(chain(&[vec![(7.0, 4.0), (17.0, 4.0), (17.0, 9.0)], arc(12.0, 9.0, 5.0, 0.0, PI), vec![(7.0, 4.0)]]), 2.0),
            Line(chain(&[vec![(7.0, 6.0), (4.0, 6.0), (4.0, 7.0)], arc(7.0, 7.0, 3.0, PI, PI / 2.0)]), 2.0),
            Line(chain(&[vec![(17.0, 6.0), (20.0, 6.0), (20.0, 7.0)], arc(17.0, 7.0, 3.0, 0.0, PI / 2.0)]), 2.0),
            Line(vec![(12.0, 14.0), (12.0, 18.0)], 2.0),
            Line(vec![(8.0, 20.0), (16.0, 20.0)], 2.0),
        ],
        // rect 5,11 14x9 rx1.5; M8 11V8a4 4 0 0 1 8 0v3.
        Icon::Lock => vec![
            Line(
                chain(&[
                    arc(6.5, 12.5, 1.5, PI, 1.5 * PI),
                    arc(17.5, 12.5, 1.5, 1.5 * PI, 2.0 * PI),
                    arc(17.5, 18.5, 1.5, 0.0, 0.5 * PI),
                    arc(6.5, 18.5, 1.5, 0.5 * PI, PI),
                    vec![(5.0, 12.5)],
                ]),
                2.0,
            ),
            Line(chain(&[vec![(8.0, 11.0), (8.0, 8.0)], arc(12.0, 8.0, 4.0, PI, 2.0 * PI), vec![(16.0, 11.0)]]), 2.0),
        ],
        Icon::Chevron => vec![Line(vec![(9.0, 6.0), (15.0, 12.0), (9.0, 18.0)], 2.4)],
    }
}

fn seg_dist(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let l2 = dx * dx + dy * dy;
    let t = if l2 > 0.0 { (((p.0 - a.0) * dx + (p.1 - a.1) * dy) / l2).clamp(0.0, 1.0) } else { 0.0 };
    (p.0 - a.0 - t * dx).hypot(p.1 - a.1 - t * dy)
}

/// An icon's atlas region at `size` pixels (square).
pub fn icon(atlas: &mut Atlas, icon: Icon, size: f32) -> Region {
    let px = size.round().max(1.0) as u16;
    let key = Key::Icon(icon as u8, px);
    if let Some(r) = atlas.get(&key) {
        return r;
    }
    let n = px as u32;
    let k = n as f32 / 24.0;
    let list = shapes(icon);
    let cov: Vec<f32> = (0..n * n)
        .map(|i| {
            let p = (((i % n) as f32 + 0.5) / k, ((i / n) as f32 + 0.5) / k);
            let mut c: f32 = 0.0;
            for s in &list {
                // Coverage of a pixel-wide filter across the edge, in pixels.
                let v = match s {
                    Shape::Line(pts, w) => {
                        let d = pts.windows(2).map(|ab| seg_dist(p, ab[0], ab[1])).fold(f32::MAX, f32::min);
                        (w / 2.0 - d) * k + 0.5
                    }
                    Shape::Dot(x, y, r) => (r - (p.0 - x).hypot(p.1 - y)) * k + 0.5,
                    Shape::Circle(x, y, r, w) => (w / 2.0 - ((p.0 - x).hypot(p.1 - y) - r).abs()) * k + 0.5,
                };
                c = c.max(v.clamp(0.0, 1.0));
            }
            c
        })
        .collect();
    atlas.insert(key, n, n, 0, 0, 0.0, &Atlas::coverage_to_rgba(&cov))
}
