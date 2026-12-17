//! Windows: the game's own icon on itc.exe. The title image (a 64x64 PNG in
//! the XDBF of `game/default.xex`, or `$ITC_GAME/default.xex`) becomes an
//! icon at 16, 24, 32, 48 and 64 pixels, linked in as a resource file. SDL
//! gives the window the exe's first icon, so the taskbar shows it too.
//! Without the XEX the build goes on, without an icon.

use std::path::{Path, PathBuf};

/// Sizes in the icon (Windows scales the nearest for the rest).
const SIZES: [u32; 5] = [16, 24, 32, 48, 64];

pub fn embed() {
    let dir = std::env::var_os("ITC_GAME").map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../game"), PathBuf::from);
    let xex = dir.join("default.xex");
    println!("cargo:rerun-if-env-changed=ITC_GAME");
    println!("cargo:rerun-if-changed={}", xex.display());
    let image = match title_image(&xex) {
        Ok(i) => i,
        Err(e) => {
            println!("cargo:warning=itc.exe gets no icon: {e}");
            return;
        }
    };
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("icon.res");
    std::fs::write(&out, res(&image)).expect("writing icon.res");
    println!("cargo:rustc-link-arg-bin=itc={}", out.display());
}

/// The title image as (width, height, RGBA).
fn title_image(xex: &Path) -> Result<(u32, u32, Vec<u8>), String> {
    let file = std::fs::read(xex).map_err(|e| format!("{}: {e}", xex.display()))?;
    let x = xex::Xex::parse(&file).map_err(|e| format!("{}: {e}", xex.display()))?;
    let blob = x.xdbf().ok_or("the XEX has no XDBF resource")?;
    let db = xex::xdbf::Xdbf::parse(blob).map_err(|e| format!("XDBF: {e}"))?;
    let png = db.image(xex::xdbf::IMAGE_TITLE).ok_or("no title image in the XDBF")?;
    let mut d = png::Decoder::new(std::io::Cursor::new(png));
    d.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut r = d.read_info().map_err(|e| format!("title image: {e}"))?;
    let mut buf = vec![0; r.output_buffer_size()];
    let info = r.next_frame(&mut buf).map_err(|e| format!("title image: {e}"))?;
    let n = (info.width * info.height) as usize;
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf[..n * 4].to_vec(),
        png::ColorType::Rgb => buf[..n * 3].chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        png::ColorType::GrayscaleAlpha => buf[..n * 2].chunks(2).flat_map(|p| [p[0], p[0], p[0], p[1]]).collect(),
        png::ColorType::Grayscale => buf[..n].iter().flat_map(|&g| [g, g, g, 255]).collect(),
        png::ColorType::Indexed => return Err("title image: indexed after EXPAND".into()),
    };
    Ok((info.width, info.height, rgba))
}

/// `src` (w x h RGBA) at n x n: each pixel the area average of what it
/// covers, alpha-weighted (no dark fringes at transparent edges).
fn resize(w: u32, h: u32, src: &[u8], n: u32) -> Vec<u8> {
    let mut out = vec![0u8; (n * n * 4) as usize];
    let (sx, sy) = (w as f64 / n as f64, h as f64 / n as f64);
    for y in 0..n {
        for x in 0..n {
            let (x0, x1, y0, y1) = (x as f64 * sx, (x + 1) as f64 * sx, y as f64 * sy, (y + 1) as f64 * sy);
            let mut acc = [0f64; 4];
            let mut area = 0f64;
            for v in y0.floor() as u32..(y1.ceil() as u32).min(h) {
                let wy = (y1.min(v as f64 + 1.0) - y0.max(v as f64)).max(0.0);
                for u in x0.floor() as u32..(x1.ceil() as u32).min(w) {
                    let wx = (x1.min(u as f64 + 1.0) - x0.max(u as f64)).max(0.0);
                    let p = &src[((v * w + u) * 4) as usize..][..4];
                    let a = p[3] as f64 / 255.0 * wx * wy;
                    for c in 0..3 {
                        acc[c] += p[c] as f64 * a;
                    }
                    acc[3] += a;
                    area += wx * wy;
                }
            }
            let o = &mut out[((y * n + x) * 4) as usize..][..4];
            if acc[3] > 0.0 {
                for c in 0..3 {
                    o[c] = (acc[c] / acc[3]).round().clamp(0.0, 255.0) as u8;
                }
            }
            o[3] = (acc[3] / area.max(1e-9) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    out
}

/// An icon image as Windows stores it: a 32-bit DIB, bottom-up, height
/// doubled for the AND mask that follows (set where fully transparent).
fn dib(n: u32, rgba: &[u8]) -> Vec<u8> {
    let mask_row = n.div_ceil(32) * 4;
    let mut d = Vec::new();
    for v in [40u32, n, n * 2] {
        d.extend(v.to_le_bytes());
    }
    d.extend(1u16.to_le_bytes());
    d.extend(32u16.to_le_bytes());
    for v in [0u32, n * n * 4 + mask_row * n, 0, 0, 0, 0] {
        d.extend(v.to_le_bytes());
    }
    for y in (0..n).rev() {
        for x in 0..n {
            let p = &rgba[((y * n + x) * 4) as usize..][..4];
            d.extend([p[2], p[1], p[0], p[3]]);
        }
    }
    for y in (0..n).rev() {
        let mut row = vec![0u8; mask_row as usize];
        for x in 0..n {
            if rgba[((y * n + x) * 4 + 3) as usize] == 0 {
                row[(x / 8) as usize] |= 0x80 >> (x % 8);
            }
        }
        d.extend(row);
    }
    d
}

/// One resource of a .res file (numeric type and name, US English).
fn entry(out: &mut Vec<u8>, ty: u16, name: u16, flags: u16, data: &[u8]) {
    out.extend((data.len() as u32).to_le_bytes());
    out.extend(32u32.to_le_bytes());
    for v in [0xFFFF, ty, 0xFFFF, name] {
        out.extend((v as u16).to_le_bytes());
    }
    out.extend(0u32.to_le_bytes()); // data version
    out.extend(flags.to_le_bytes());
    out.extend(0x0409u16.to_le_bytes());
    out.extend([0u8; 8]); // version, characteristics
    out.extend(data);
    out.resize(out.len().next_multiple_of(4), 0);
}

/// A .res file with the icon group 1 (RT_GROUP_ICON) and its images (RT_ICON
/// 1..), the format rc.exe writes; the linker takes it as an input.
fn res(&(w, h, ref rgba): &(u32, u32, Vec<u8>)) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    let mut out = Vec::new();
    entry(&mut out, 0, 0, 0, &[]); // the empty first entry that marks a 32-bit .res
    let mut group = Vec::new();
    for v in [0u16, 1, SIZES.len() as u16] {
        group.extend(v.to_le_bytes());
    }
    for (i, &n) in SIZES.iter().enumerate() {
        let image = dib(n, &resize(w, h, rgba, n));
        let id = i as u16 + 1;
        entry(&mut out, RT_ICON, id, 0x1010, &image);
        group.extend([n as u8, n as u8, 0, 0]);
        group.extend(1u16.to_le_bytes());
        group.extend(32u16.to_le_bytes());
        group.extend((image.len() as u32).to_le_bytes());
        group.extend(id.to_le_bytes());
    }
    entry(&mut out, RT_GROUP_ICON, 1, 0x1030, &group);
    out
}
