//! Decodes one XMA entry of an XACT wave bank to a 16-bit PCM WAV file.
//!
//! Usage: xma-wav <bank.xwb> <entry index> <out.wav>

use std::io::Write;
use std::time::Instant;

use xma::{Decoder, FRAME_SAMPLES, frames, xwb};

fn main() {
    if let Err(e) = run() {
        eprintln!("xma-wav: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() != 4 {
        return Err("usage: xma-wav <bank.xwb> <entry index> <out.wav>".into());
    }
    let data = std::fs::read(&args[1])?;
    let bank = xwb::parse(&data)?;
    let index: usize = args[2].parse()?;
    let e = bank
        .entries
        .get(index)
        .ok_or_else(|| format!("bank '{}' has {} entries", bank.name, bank.entries.len()))?;
    if e.tag != xwb::Entry::XMA {
        return Err(format!("entry {index} isn't XMA (format tag {})", e.tag).into());
    }
    let buffer = data
        .get(e.offset..e.offset + e.length)
        .ok_or("entry data past the file's end")?;

    let start = Instant::now();
    let list = frames(buffer);
    let mut dec = Decoder::new(e.sample_rate, e.channels)?;
    let channels = e.channels as usize;
    let mut pcm: Vec<i16> = Vec::with_capacity(list.len() * FRAME_SAMPLES * channels);
    let mut out = [[0f32; FRAME_SAMPLES]; 2];
    let mut errors = 0;
    for (bytes, bits) in &list {
        let n = match dec.decode_frame(bytes, *bits, &mut out) {
            Ok(n) => n,
            Err(err) => {
                if errors < 5 {
                    eprintln!("frame {}: {err}", pcm.len() / channels / FRAME_SAMPLES);
                }
                errors += 1;
                out = [[0.0; FRAME_SAMPLES]; 2];
                FRAME_SAMPLES
            }
        };
        for i in 0..n {
            for ch in &out[..channels] {
                pcm.push((ch[i].clamp(-1.0, 1.0) * 32767.0).round() as i16);
            }
        }
    }
    let elapsed = start.elapsed().as_secs_f64();

    let mut w = std::io::BufWriter::new(std::fs::File::create(&args[3])?);
    let data_bytes = (pcm.len() * 2) as u32;
    let block_align = (channels * 2) as u16;
    w.write_all(b"RIFF")?;
    w.write_all(&(36 + data_bytes).to_le_bytes())?;
    w.write_all(b"WAVEfmt ")?;
    w.write_all(&16u32.to_le_bytes())?;
    w.write_all(&1u16.to_le_bytes())?; // PCM
    w.write_all(&(channels as u16).to_le_bytes())?;
    w.write_all(&e.sample_rate.to_le_bytes())?;
    w.write_all(&(e.sample_rate * u32::from(block_align)).to_le_bytes())?;
    w.write_all(&block_align.to_le_bytes())?;
    w.write_all(&16u16.to_le_bytes())?;
    w.write_all(b"data")?;
    w.write_all(&data_bytes.to_le_bytes())?;
    for s in &pcm {
        w.write_all(&s.to_le_bytes())?;
    }
    w.flush()?;

    let samples = pcm.len() / channels;
    println!(
        "{}: entry {index}: {} ch, {} Hz, {} frames ({errors} errors), {samples} samples ({:.2} s; duration {}), \
         decoded in {:.3} s ({:.0} frames/s, {:.0}x real time)",
        bank.name,
        channels,
        e.sample_rate,
        list.len(),
        samples as f64 / f64::from(e.sample_rate),
        e.duration,
        elapsed,
        list.len() as f64 / elapsed,
        samples as f64 / f64::from(e.sample_rate) / elapsed
    );
    Ok(())
}
