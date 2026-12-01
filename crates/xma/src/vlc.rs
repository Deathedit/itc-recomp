//! Variable length code tables: FFmpeg's `VLC` (`init_vlc` / `build_table` in
//! bitstream.c) and `get_vlc2` (get_bits.h).
//!
//! Like FFmpeg, a code is looked up with a multi-level table: the first level
//! is indexed by the next `bits` bits; an entry is either a symbol with its
//! code length, or a link to a sub-table indexed by the bits after those.
//! The symbol of a code is its index in the (codes, lengths) tables.

use crate::bits::BitReader;

#[derive(Clone, Copy, Debug, Default)]
struct Entry {
    /// Symbol (len > 0), or the sub-table's start index (len < 0).
    value: u16,
    /// Code length (> 0), minus the sub-table's index width (< 0), or 0: no
    /// code (an invalid bit pattern).
    len: i8,
}

pub struct Vlc {
    bits: u32,
    table: Vec<Entry>,
}

impl Vlc {
    /// `init_vlc(bits, nb_codes, lengths, codes)`: `codes[i]` is the code of
    /// symbol `i`, right aligned in `lengths[i]` bits.
    pub fn new(bits: u32, codes: &[u32], lengths: &[u8]) -> Vlc {
        assert_eq!(codes.len(), lengths.len());
        let list: Vec<(u32, u8, u16)> = codes
            .iter()
            .zip(lengths)
            .enumerate()
            .filter(|(_, (_, l))| **l > 0)
            .map(|(sym, (&c, &l))| (c, l, sym as u16))
            .collect();
        let mut vlc = Vlc {
            bits,
            table: Vec::new(),
        };
        vlc.build(&list, bits);
        vlc
    }

    /// `build_table`: fills a table of `1 << nb_bits` entries for `codes`
    /// (code, length, symbol); returns its start index.
    fn build(&mut self, codes: &[(u32, u8, u16)], nb_bits: u32) -> usize {
        let start = self.table.len();
        let size = 1usize << nb_bits;
        self.table.resize(start + size, Entry::default());
        // Codes that fit this level.
        for &(code, len, sym) in codes {
            let len = len as u32;
            if len <= nb_bits {
                let first = (code << (nb_bits - len)) as usize;
                for e in &mut self.table[start + first..start + first + (1 << (nb_bits - len))] {
                    debug_assert_eq!(e.len, 0, "overlapping codes");
                    *e = Entry {
                        value: sym,
                        len: len as i8,
                    };
                }
            }
        }
        // Longer codes: grouped by their first `nb_bits` bits into sub-tables.
        let mut prefixes: Vec<u32> = codes
            .iter()
            .filter(|c| c.1 as u32 > nb_bits)
            .map(|&(code, len, _)| code >> (len as u32 - nb_bits))
            .collect();
        prefixes.sort_unstable();
        prefixes.dedup();
        for prefix in prefixes {
            let sub: Vec<(u32, u8, u16)> = codes
                .iter()
                .filter(|c| c.1 as u32 > nb_bits && c.0 >> (c.1 as u32 - nb_bits) == prefix)
                .map(|&(code, len, sym)| {
                    let rest = len as u32 - nb_bits;
                    (code & ((1u32 << rest) - 1), rest as u8, sym)
                })
                .collect();
            let max = sub.iter().map(|c| c.1 as u32).max().unwrap();
            let sub_bits = max.min(self.bits);
            let index = self.build(&sub, sub_bits);
            assert!(index <= u16::MAX as usize);
            self.table[start + prefix as usize] = Entry {
                value: index as u16,
                len: -(sub_bits as i8),
            };
        }
        start
    }

    /// `get_vlc2`: the next code's symbol, or -1 for a bit pattern that is no
    /// code (FFmpeg returns -1 and consumes the first level's bits there).
    #[inline]
    pub fn read(&self, gb: &mut BitReader) -> i32 {
        let mut nb_bits = self.bits;
        let mut base = 0usize;
        loop {
            let e = self.table[base + gb.peek(nb_bits) as usize];
            if e.len > 0 {
                gb.skip(e.len as usize);
                return e.value as i32;
            }
            if e.len == 0 {
                gb.skip(nb_bits as usize);
                return -1;
            }
            gb.skip(nb_bits as usize);
            base = e.value as usize;
            nb_bits = (-e.len) as u32;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::*;

    /// Writes `(code, len)` pairs MSB first.
    fn pack(codes: &[(u32, u8)]) -> (Vec<u8>, usize) {
        let mut out = Vec::new();
        let mut bits = 0usize;
        for &(code, len) in codes {
            for k in (0..len).rev() {
                if bits.is_multiple_of(8) {
                    out.push(0);
                }
                if (code >> k) & 1 != 0 {
                    *out.last_mut().unwrap() |= 0x80 >> (bits % 8);
                }
                bits += 1;
            }
        }
        (out, bits)
    }

    fn check(name: &str, bits: u32, codes: &[u32], lens: &[u8]) {
        let vlc = Vlc::new(bits, codes, lens);
        // Every symbol, in a pseudo-random order, back to back.
        let n = codes.len();
        let order: Vec<usize> = (0..n * 3).map(|i| (i * 7919 + 13) % n).collect();
        let seq: Vec<(u32, u8)> = order.iter().map(|&s| (codes[s], lens[s])).collect();
        let (data, total) = pack(&seq);
        let mut gb = BitReader::new(&data, total);
        for &s in &order {
            let got = vlc.read(&mut gb);
            assert_eq!(got, s as i32, "{name}: symbol {s}");
        }
        assert_eq!(gb.bits_left(), 0, "{name}");
    }

    fn widen(v: &[u16]) -> Vec<u32> {
        v.iter().map(|&x| x as u32).collect()
    }

    #[test]
    fn table_codes_round_trip() {
        check("scale", 8, &widen(&SCALE_HUFFCODES), &SCALE_HUFFBITS);
        check("scale_rl", 9, &SCALE_RL_HUFFCODES, &SCALE_RL_HUFFBITS);
        check("coef0", 9, &COEF0_HUFFCODES, &COEF0_HUFFBITS);
        check("coef1", 9, &COEF1_HUFFCODES, &COEF1_HUFFBITS);
        check("vec4", 9, &widen(&VEC4_HUFFCODES), &VEC4_HUFFBITS);
        check("vec2", 9, &widen(&VEC2_HUFFCODES), &VEC2_HUFFBITS);
        check("vec1", 9, &widen(&VEC1_HUFFCODES), &VEC1_HUFFBITS);
    }

    #[test]
    fn small_code() {
        // 0 -> "0", 1 -> "10", 2 -> "110", 3 -> "111"
        let vlc = Vlc::new(2, &[0, 2, 6, 7], &[1, 2, 3, 3]);
        let (data, total) = pack(&[(7, 3), (0, 1), (6, 3), (2, 2), (0, 1)]);
        let mut gb = BitReader::new(&data, total);
        let got: Vec<i32> = (0..5).map(|_| vlc.read(&mut gb)).collect();
        assert_eq!(got, [3, 0, 2, 1, 0]);
    }
}
