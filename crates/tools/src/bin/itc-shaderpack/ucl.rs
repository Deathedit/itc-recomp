//! uclpack streams (the game's `BUILD*.DAT` archives).
//!
//! A stream is the 8-byte magic, flags (big-endian u32, 0 here), method
//! (0x2B: NRV2B with a 32-bit little-endian bit buffer), level and block
//! size (big-endian u32), then blocks of uncompressed length and
//! compressed length (big-endian u32 each) and data, ended by an
//! uncompressed length of 0. A block whose lengths are equal is stored.

use anyhow::{Result, bail, ensure};

pub const MAGIC: [u8; 8] = [0x00, 0xE9, b'U', b'C', b'L', 0xFF, 0x01, 0x1A];

fn be32(d: &[u8], o: usize) -> Result<u32> {
    match d.get(o..o + 4) {
        Some(b) => Ok(u32::from_be_bytes(b.try_into().unwrap())),
        None => bail!("stream truncated at {o:#x}"),
    }
}

/// Decompresses the stream at the start of `data`: its bytes, and how many
/// bytes of `data` it took.
pub fn stream(data: &[u8]) -> Result<(Vec<u8>, usize)> {
    ensure!(data.starts_with(&MAGIC), "no UCL magic");
    let flags = be32(data, 8)?;
    ensure!(flags == 0, "stream flags {flags:#x} (checksums?) not handled");
    let method = *data.get(12).unwrap_or(&0);
    ensure!(method == 0x2B, "method {method:#x} isn't NRV2B/le32");
    let mut at = 18;
    let mut out = Vec::new();
    loop {
        let ulen = be32(data, at)? as usize;
        if ulen == 0 {
            return Ok((out, at + 4));
        }
        let clen = be32(data, at + 4)? as usize;
        let Some(block) = data.get(at + 8..at + 8 + clen) else { bail!("block at {at:#x} truncated") };
        let start = out.len();
        if clen == ulen {
            out.extend_from_slice(block);
        } else {
            nrv2b_le32(block, &mut out, ulen)?;
        }
        ensure!(out.len() - start == ulen, "block at {at:#x}: {} bytes, header says {ulen}", out.len() - start);
        at += 8 + clen;
    }
}

struct Bits<'a> {
    src: &'a [u8],
    at: usize,
    buf: u32,
    left: u32,
}

impl Bits<'_> {
    fn byte(&mut self) -> Result<u8> {
        let Some(&b) = self.src.get(self.at) else { bail!("compressed data ends early") };
        self.at += 1;
        Ok(b)
    }

    /// The next bit: a little-endian u32 refilled when empty, read from its
    /// top bit down.
    fn bit(&mut self) -> Result<u32> {
        if self.left == 0 {
            let Some(b) = self.src.get(self.at..self.at + 4) else { bail!("compressed data ends early") };
            self.buf = u32::from_le_bytes(b.try_into().unwrap());
            self.at += 4;
            self.left = 32;
        }
        self.left -= 1;
        Ok((self.buf >> self.left) & 1)
    }

    /// An Elias-gamma-like number: bits appended to `v` until a set stop bit.
    fn gamma(&mut self, mut v: u32) -> Result<u32> {
        loop {
            v = v.wrapping_mul(2).wrapping_add(self.bit()?);
            if self.bit()? == 1 {
                return Ok(v);
            }
        }
    }
}

/// NRV2B: literals behind set flag bits; matches with an offset (2 = the
/// last one again) and a length, both gamma-coded.
fn nrv2b_le32(src: &[u8], out: &mut Vec<u8>, ulen: usize) -> Result<()> {
    let start = out.len();
    let mut b = Bits { src, at: 0, buf: 0, left: 0 };
    let mut last_off = 1u32;
    loop {
        while b.bit()? == 1 {
            let v = b.byte()?;
            out.push(v);
        }
        let mut off = b.gamma(1)?;
        if off == 2 {
            off = last_off;
        } else {
            off = (off - 3).wrapping_mul(256).wrapping_add(b.byte()? as u32);
            if off == u32::MAX {
                break;
            }
            off += 1;
            last_off = off;
        }
        let mut len = b.bit()? * 2 + b.bit()?;
        if len == 0 {
            len = b.gamma(1)? + 2;
        }
        len += (off > 0xD00) as u32;
        let off = off as usize;
        ensure!(off <= out.len() - start, "match offset {off} before the block start");
        for _ in 0..=len {
            let v = out[out.len() - off];
            out.push(v);
        }
        ensure!(out.len() - start <= ulen, "block decodes past its length {ulen}");
    }
    ensure!(b.at == src.len(), "block has {} bytes after its end marker", src.len() - b.at);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bits written the way the decoder reads them (a test encoder for
    /// literals and plain matches only).
    #[derive(Default)]
    struct Writer {
        out: Vec<u8>,
        word_at: Option<usize>,
        word: u32,
        used: u32,
    }

    impl Writer {
        fn bit(&mut self, v: u32) {
            if self.word_at.is_none() || self.used == 32 {
                self.flush();
                self.word_at = Some(self.out.len());
                self.out.extend_from_slice(&[0; 4]);
                self.used = 0;
            }
            self.used += 1;
            self.word |= v << (32 - self.used);
        }
        fn flush(&mut self) {
            if let Some(w) = self.word_at {
                self.out[w..w + 4].copy_from_slice(&self.word.to_le_bytes());
            }
            self.word = 0;
        }
        /// `v` >= 2 as the decoder's gamma(1): its bits below the top one,
        /// each followed by a stop bit (1 on the last).
        fn gamma(&mut self, v: u32) {
            let n = 31 - v.leading_zeros();
            for i in (0..n).rev() {
                self.bit((v >> i) & 1);
                self.bit((i == 0) as u32);
            }
        }
        fn literal(&mut self, b: u8) {
            self.bit(1);
            self.out.push(b);
        }
        /// A match of `len` (2..=4 bytes, short form) at `off` (< 0xD00).
        fn copy(&mut self, off: u32, len: u32) {
            self.bit(0);
            let o = off - 1;
            self.gamma((o >> 8) + 3);
            self.out.push(o as u8);
            let l = len - 1;
            self.bit(l >> 1);
            self.bit(l & 1);
        }
        fn end(mut self) -> Vec<u8> {
            self.bit(0);
            // Offset 0xFFFFFFFF: gamma value 0x1000002 (wraps), then 0xFF.
            self.gamma(0x0100_0002);
            self.out.push(0xFF);
            self.flush();
            self.out
        }
    }

    fn wrap(ulen: usize, block: &[u8]) -> Vec<u8> {
        let mut s = MAGIC.to_vec();
        s.extend_from_slice(&0u32.to_be_bytes());
        s.extend_from_slice(&[0x2B, 7]);
        s.extend_from_slice(&(ulen as u32).to_be_bytes());
        s.extend_from_slice(&(ulen as u32).to_be_bytes());
        s.extend_from_slice(&(block.len() as u32).to_be_bytes());
        s.extend_from_slice(block);
        s.extend_from_slice(&0u32.to_be_bytes());
        s
    }

    #[test]
    fn stored_block() {
        let data = b"stored, not compressed".to_vec();
        let s = wrap(data.len(), &data);
        let (out, used) = stream(&s).unwrap();
        assert_eq!(out, data);
        assert_eq!(used, s.len());
    }

    #[test]
    fn compressed_block() {
        // "abcabcabcX": 3 literals, an overlapping 6-byte copy as matches
        // of 4 and 2 bytes, then a literal.
        let mut w = Writer::default();
        for b in *b"abc" {
            w.literal(b);
        }
        w.copy(3, 4);
        w.copy(3, 2);
        w.literal(b'X');
        let block = w.end();
        let s = wrap(10, &block);
        let (out, _) = stream(&s).unwrap();
        assert_eq!(out, b"abcabcabcX");
    }

    #[test]
    fn rejects_bad_lengths() {
        let mut w = Writer::default();
        w.literal(b'a');
        let block = w.end();
        assert!(stream(&wrap(5, &block)).is_err());
    }
}
