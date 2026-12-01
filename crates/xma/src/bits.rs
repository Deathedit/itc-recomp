//! MSB-first bit reader: the subset of FFmpeg's `get_bits.h` (`GetBitContext`)
//! that the WMA Pro decoder uses.
//!
//! Reads past the end of the buffer return zero bits (FFmpeg reads into its
//! zeroed input padding there) and the position keeps counting, so
//! `bits_left` can go negative exactly as `get_bits_left` does.

#[derive(Clone)]
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Size in bits (`size_in_bits`); bits at or past it read as zero.
    size: usize,
    /// Current position in bits (`index`).
    pos: usize,
}

impl<'a> BitReader<'a> {
    /// `init_get_bits(data, size_bits)`.
    pub fn new(data: &'a [u8], size_bits: usize) -> BitReader<'a> {
        let size = size_bits.min(data.len() * 8);
        BitReader { data, size, pos: 0 }
    }

    /// 64 bits starting at bit `pos` (zero past the end), left aligned.
    #[inline]
    fn window(&self, pos: usize) -> u64 {
        let byte = pos >> 3;
        let mut v: u64 = 0;
        if byte + 8 <= self.data.len() {
            v = u64::from_be_bytes(self.data[byte..byte + 8].try_into().unwrap());
        } else {
            for i in 0..8 {
                v <<= 8;
                if let Some(&b) = self.data.get(byte + i) {
                    v |= b as u64;
                }
            }
        }
        let v = v << (pos & 7);
        // Mask out bits at or past `size`. (Only the top 57 bits are
        // meaningful; callers peek at most 32.)
        if pos + 64 > self.size {
            let valid = self.size.saturating_sub(pos);
            if valid == 0 {
                return 0;
            }
            if valid < 64 {
                return v & !(u64::MAX >> valid);
            }
        }
        v
    }

    /// `show_bits(n)`, n <= 32.
    #[inline]
    pub fn peek(&self, n: u32) -> u32 {
        debug_assert!(n <= 32);
        if n == 0 {
            return 0;
        }
        (self.window(self.pos) >> (64 - n)) as u32
    }

    /// `get_bits(n)` / `get_bits_long(n)` / `get_bitsz(n)`, n <= 32 (0 reads nothing).
    #[inline]
    pub fn read(&mut self, n: u32) -> u32 {
        let v = self.peek(n);
        self.pos += n as usize;
        v
    }

    /// `get_bits1`.
    #[inline]
    pub fn bit(&mut self) -> u32 {
        self.read(1)
    }

    /// `get_sbits(n)`: n bits, sign extended.
    #[inline]
    pub fn read_signed(&mut self, n: u32) -> i32 {
        let v = self.read(n);
        ((v << (32 - n)) as i32) >> (32 - n)
    }

    /// `skip_bits_long(n)`.
    #[inline]
    pub fn skip(&mut self, n: usize) {
        self.pos += n;
    }

    /// `get_bits_count`.
    #[inline]
    pub fn position(&self) -> usize {
        self.pos
    }

    /// `get_bits_left`.
    #[inline]
    pub fn bits_left(&self) -> isize {
        self.size as isize - self.pos as isize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_msb_first() {
        let data = [0b1011_0010, 0b0111_1111, 0x80, 0x01];
        let mut r = BitReader::new(&data, 32);
        assert_eq!(r.bit(), 1);
        assert_eq!(r.read(3), 0b011);
        assert_eq!(r.read(4), 0b0010);
        assert_eq!(r.peek(9), 0b0_1111_1111);
        assert_eq!(r.read(1), 0);
        assert_eq!(r.read(7), 0x7F);
        assert_eq!(r.read(16), 0x8001);
        assert_eq!(r.bits_left(), 0);
        // Past the end: zeros, and the count goes on.
        assert_eq!(r.read(5), 0);
        assert_eq!(r.bits_left(), -5);
    }

    #[test]
    fn size_limits_bits() {
        let data = [0xFF, 0xFF, 0xFF];
        let mut r = BitReader::new(&data, 12);
        assert_eq!(r.read(8), 0xFF);
        assert_eq!(r.read(8), 0xF0); // only 4 valid bits
    }

    #[test]
    fn long_reads_and_signs() {
        let data = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC, 0xDE, 0xF0, 0x11];
        let mut r = BitReader::new(&data, 72);
        r.skip(4);
        assert_eq!(r.read(32), 0x2345_6789);
        assert_eq!(r.read(32), 0xABCD_EF01);
        let data = [0b1110_0000];
        let mut r = BitReader::new(&data, 8);
        assert_eq!(r.read_signed(3), -1);
        let data = [0b1000_0001];
        let mut r = BitReader::new(&data, 8);
        assert_eq!(r.read_signed(6), -32);
        let data = [0b0111_1100];
        let mut r = BitReader::new(&data, 8);
        assert_eq!(r.read_signed(6), 31);
    }

    #[test]
    fn unaligned_everywhere() {
        // Every offset and width against a slow reference.
        let data: Vec<u8> = (0..40u32)
            .map(|i| (i.wrapping_mul(97) ^ 0x5A) as u8)
            .collect();
        let bit = |p: usize| (data[p / 8] >> (7 - p % 8)) & 1;
        for start in 0..64 {
            for n in 1..=32u32 {
                let mut r = BitReader::new(&data, data.len() * 8);
                r.skip(start);
                let mut want = 0u32;
                for k in 0..n as usize {
                    want = (want << 1) | bit(start + k) as u32;
                }
                assert_eq!(r.read(n), want, "start {start} n {n}");
            }
        }
    }
}
