//! Decodes the game's XMA wave banks (when the game data is present) and
//! checks the output looks like audio.
//!
//! Game directory: env ITC_GAME, default /home/deathedit/Desktop/itc-recomp/game.

use std::path::PathBuf;
use std::time::Instant;

use xma::{Decoder, FRAME_SAMPLES, frames, xwb};

fn game_dir() -> Option<PathBuf> {
    let dir = PathBuf::from(
        std::env::var("ITC_GAME")
            .unwrap_or_else(|_| "/home/deathedit/Desktop/itc-recomp/game".into()),
    );
    if dir.join("DATA/AUDIO").is_dir() {
        Some(dir)
    } else {
        eprintln!("skipping: no game data at {} (set ITC_GAME)", dir.display());
        None
    }
}

struct Stats {
    frames: usize,
    errors: usize,
    mismatches: u64,
    samples: usize,
    peak: f32,
    rms: f64,
    clipped: usize,
    non_finite: usize,
    start_skip: Option<u32>,
    end_skip: Option<u32>,
    seconds: f64,
}

fn decode_entry(data: &[u8], e: &xwb::Entry) -> Stats {
    let buffer = &data[e.offset..e.offset + e.length];
    let list = frames(buffer);
    let mut dec = Decoder::new(e.sample_rate, e.channels).unwrap();
    let mut out = [[0f32; FRAME_SAMPLES]; 2];
    let mut s = Stats {
        frames: list.len(),
        errors: 0,
        mismatches: 0,
        samples: 0,
        peak: 0.0,
        rms: 0.0,
        clipped: 0,
        non_finite: 0,
        start_skip: None,
        end_skip: None,
        seconds: 0.0,
    };
    let mut sum_sq = 0f64;
    let mut count = 0usize;
    let start = Instant::now();
    for (i, (bytes, bits)) in list.iter().enumerate() {
        match dec.decode_frame(bytes, *bits, &mut out) {
            Ok(n) => {
                s.samples += n;
                let (a, b) = dec.frame_skips();
                if i == 0 {
                    s.start_skip = a;
                }
                if i + 1 == list.len() {
                    s.end_skip = b;
                }
                for ch in &out[..e.channels as usize] {
                    for &v in &ch[..n] {
                        if !v.is_finite() {
                            s.non_finite += 1;
                            continue;
                        }
                        s.peak = s.peak.max(v.abs());
                        if v.abs() >= 1.0 {
                            s.clipped += 1;
                        }
                        sum_sq += f64::from(v) * f64::from(v);
                        count += 1;
                    }
                }
            }
            Err(err) => {
                if s.errors < 3 {
                    eprintln!("  entry {} frame {i}: {err}", e.index);
                }
                s.errors += 1;
                // The caller plays silence for the frame.
                s.samples += FRAME_SAMPLES;
            }
        }
    }
    s.seconds = start.elapsed().as_secs_f64();
    s.mismatches = dec.length_mismatches();
    s.rms = (sum_sq / count.max(1) as f64).sqrt();
    s
}

/// Decodes every XMA entry of a bank; checks each with `check`.
fn run_bank(file: &str, check: impl Fn(&xwb::Entry, &Stats)) {
    let Some(dir) = game_dir() else { return };
    let path = dir.join("DATA/AUDIO").join(file);
    let data = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let bank = xwb::parse(&data).unwrap();
    println!("{file}: '{}', {} entries", bank.name, bank.entries.len());
    let mut total_frames = 0;
    let mut total_seconds = 0.0;
    for e in bank.entries.iter().filter(|e| e.tag == xwb::Entry::XMA) {
        let s = decode_entry(&data, e);
        total_frames += s.frames;
        total_seconds += s.seconds;
        println!(
            "  entry {:2}: {}ch {} Hz, {:5} frames, {} errors, {} length mismatches, {:8} samples vs duration {:8} \
             (diff {:+5}), skips {:?}/{:?}, peak {:.3}, rms {:.4}, clipped {}",
            e.index,
            e.channels,
            e.sample_rate,
            s.frames,
            s.errors,
            s.mismatches,
            s.samples,
            e.duration,
            s.samples as i64 - e.duration as i64,
            s.start_skip,
            s.end_skip,
            s.peak,
            s.rms,
            s.clipped
        );
        assert_eq!(s.non_finite, 0, "entry {}: NaN/inf samples", e.index);
        check(e, &s);
    }
    println!(
        "  {total_frames} frames in {total_seconds:.3} s: {:.0} frames/s",
        total_frames as f64 / total_seconds.max(1e-9)
    );
}

/// The decoded length against the entry's duration: one frame per 512
/// samples of the duration (rounded up), no extra frame for encoder delay
/// (on these banks the duration is exactly frames * 512: the encoder's delay
/// and tail are inside the frames, as the first frame's start skip (512) and
/// the last frame's end skip fields say; FFmpeg ignores those and outputs
/// all 512 samples of every frame, and so does this decoder).
fn check_common(e: &xwb::Entry, s: &Stats) {
    let diff = s.samples as i64 - e.duration as i64;
    assert!(
        (0..512).contains(&diff),
        "entry {}: {} samples vs duration {}",
        e.index,
        s.samples,
        e.duration
    );
    assert!(
        s.errors * 1000 <= s.frames,
        "entry {}: {} of {} frames failed",
        e.index,
        s.errors,
        s.frames
    );
    let channel_samples = s.samples * e.channels as usize;
    assert!(
        s.clipped * 1000 < channel_samples,
        "entry {}: {} samples clipped",
        e.index,
        s.clipped
    );
}

#[test]
fn bgm_system() {
    run_bank("BGM_SYSTEM.xwb", |e, s| {
        check_common(e, s);
        assert!(s.rms > 0.005, "entry {}: rms {} (silence?)", e.index, s.rms);
    });
}

/// Every XMA entry of every wave bank in DATA/AUDIO: no decode errors, the
/// duration matches, no NaN/inf, little clipping. One line per bank.
#[test]
fn all_banks() {
    let Some(dir) = game_dir() else { return };
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir.join("DATA/AUDIO"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("xwb")))
        .collect();
    paths.sort();
    let (mut all_frames, mut all_errors, mut all_seconds) = (0usize, 0usize, 0f64);
    for path in paths {
        let data = std::fs::read(&path).unwrap();
        let bank = match xwb::parse(&data) {
            Ok(b) => b,
            Err(err) => {
                println!("{}: {err}", path.display());
                continue;
            }
        };
        let (mut n, mut frames, mut errors, mut clipped, mut samples) = (0, 0, 0, 0, 0usize);
        let mut formats = std::collections::BTreeSet::new();
        for e in bank.entries.iter().filter(|e| e.tag == xwb::Entry::XMA) {
            let s = decode_entry(&data, e);
            formats.insert((e.channels, e.sample_rate));
            n += 1;
            frames += s.frames;
            errors += s.errors;
            clipped += s.clipped;
            samples += s.samples * e.channels as usize;
            all_seconds += s.seconds;
            assert_eq!(
                s.non_finite,
                0,
                "{} entry {}: NaN/inf samples",
                path.display(),
                e.index
            );
            check_common(e, &s);
        }
        let others = bank.entries.len() - n;
        if n == 0 {
            continue; // PCM/ADPCM banks (the cars' engine sounds)
        }
        println!(
            "{:24} {:3} XMA entries ({} other), formats {:?}: {:6} frames, {} errors, {} clipped of {} samples",
            path.file_name().unwrap().to_string_lossy(),
            n,
            others,
            formats,
            frames,
            errors,
            clipped,
            samples
        );
        all_frames += frames;
        all_errors += errors;
    }
    println!(
        "all banks: {all_frames} frames, {all_errors} errors, {:.0} frames/s",
        all_frames as f64 / all_seconds.max(1e-9)
    );
}

/// Real frames with random bits flipped: errors are fine, panics and
/// NaN/inf output aren't, and the decoder recovers on intact frames.
#[test]
fn corrupted_frames() {
    let Some(dir) = game_dir() else { return };
    let data = std::fs::read(dir.join("DATA/AUDIO/BGM_SYSTEM.xwb")).unwrap();
    let bank = xwb::parse(&data).unwrap();
    let e = &bank.entries[0];
    let list = frames(&data[e.offset..e.offset + e.length]);
    let mut dec = Decoder::new(e.sample_rate, e.channels).unwrap();
    let mut out = [[0f32; FRAME_SAMPLES]; 2];
    let mut seed = 0x1234_5678u32;
    let mut rand = move || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    let (mut errors, mut decoded) = (0, 0);
    for (bytes, bits) in list.iter().take(3000) {
        let mut f = bytes.clone();
        let flips = rand() % 8;
        for _ in 0..flips {
            let bit = 15 + rand() as usize % (*bits as usize - 15); // keep the length field
            f[bit / 8] ^= 0x80 >> (bit % 8);
        }
        match dec.decode_frame(&f, *bits, &mut out) {
            Ok(_) => {
                decoded += 1;
                assert!(out[..2].iter().flatten().all(|v| v.is_finite()));
            }
            Err(_) => errors += 1,
        }
    }
    println!("corrupted frames: {decoded} decoded, {errors} errors");
    // Intact frames decode again afterwards.
    dec.reset();
    for (bytes, bits) in list.iter().skip(3000).take(100) {
        dec.decode_frame(bytes, *bits, &mut out).unwrap();
    }
}

#[test]
fn sb_system_se() {
    run_bank("SB_SYSTEM_SE.xwb", |e, s| {
        check_common(e, s);
        assert!(
            s.rms > 0.0005,
            "entry {}: rms {} (silence?)",
            e.index,
            s.rms
        );
    });
}
