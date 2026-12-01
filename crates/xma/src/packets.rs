//! Walking a single-stream XMA buffer (2048-byte packets) frame by frame.
//!
//! The walk follows the rules of MX vs ATV Alive's runtime (runtime/apu/xma.cpp:
//! `NextFrame`, `Collect`, `Normalize`, `FirstFrameFrom`), restricted to one
//! contiguous buffer.

pub const PACKET_BYTES: usize = 2048;
const PACKET_BITS: usize = PACKET_BYTES * 8;
const HEADER_BITS: usize = 32;
/// A 15-bit frame length of all ones: no frame (padding).
const NO_FRAME: u32 = 0x7FFF;

struct Input<'a> {
    data: &'a [u8],
    packets: usize,
}

impl Input<'_> {
    fn header(&self, packet: usize) -> u32 {
        let p = &self.data[packet * PACKET_BYTES..];
        u32::from_be_bytes([p[0], p[1], p[2], p[3]])
    }

    /// Frames that start in the packet (header bits 31..26).
    fn frame_count(&self, packet: usize) -> u32 {
        self.header(packet) >> 26
    }

    /// Bit offset in the packet (header included) of the first frame that
    /// starts in it; >= PACKET_BITS - 15 when none does.
    fn first_frame(&self, packet: usize) -> usize {
        ((self.header(packet) >> 11) & 0x7FFF) as usize + HEADER_BITS
    }

    /// Packets of other streams that follow this one.
    fn skip(&self, packet: usize) -> usize {
        (self.header(packet) & 0xFF) as usize
    }

    fn bit(&self, pos: usize) -> u32 {
        ((self.data[pos / 8] >> (7 - pos % 8)) & 1) as u32
    }

    /// `Normalize`: a position at a packet's end moves past the next packet
    /// of this stream's header. None past the buffer's end.
    fn normalize(&self, mut pos: usize) -> Option<usize> {
        while pos.is_multiple_of(PACKET_BITS) && pos != 0 {
            let ended = pos / PACKET_BITS - 1;
            let next = ended + 1 + self.skip(ended);
            if next >= self.packets {
                return None;
            }
            pos = next * PACKET_BITS + HEADER_BITS;
        }
        Some(pos)
    }

    /// `Collect`: appends `count` stream bits from `pos` to `frame`
    /// (`frame_bits` long); the position after them, None if the buffer
    /// ended first.
    fn collect(
        &self,
        mut pos: usize,
        mut count: usize,
        frame: &mut Vec<u8>,
        frame_bits: &mut usize,
    ) -> Option<usize> {
        while count > 0 {
            pos = self.normalize(pos)?;
            let packet_end = (pos / PACKET_BITS + 1) * PACKET_BITS;
            let take = count.min(packet_end - pos);
            for k in 0..take {
                if frame_bits.is_multiple_of(8) {
                    frame.push(0);
                }
                if self.bit(pos + k) != 0 {
                    *frame.last_mut().unwrap() |= 0x80 >> (*frame_bits % 8);
                }
                *frame_bits += 1;
            }
            pos += take;
            count -= take;
        }
        Some(pos)
    }

    /// `FirstFrameFrom`: the first frame that starts in packet `index` or a
    /// later packet of the stream.
    fn first_frame_from(&self, mut index: usize) -> Option<usize> {
        while index < self.packets {
            let first = self.first_frame(index);
            if first < PACKET_BITS - 15 {
                return Some(index * PACKET_BITS + first);
            }
            index += 1 + self.skip(index);
        }
        None
    }
}

/// Frames of a single-stream XMA buffer made of 2048-byte packets. Each packet starts
/// with a 32-bit big-endian header: bits 31..26 = number of frames that START in this
/// packet, bits 25..11 = bit offset of the first frame that starts in this packet
/// (counted from the end of the 32-bit header; 0x7FFF = none), bits 10..8 metadata,
/// bits 7..0 = packets of OTHER streams following this one (skip count; 0 for single
/// stream). After the header comes a bit stream: frames back to back, each starting
/// with a 15-bit length (in bits, including the length field); frames continue across
/// packet boundaries (skip the next packet's 32-bit header when crossing). A frame
/// length of 0x7FFF or <= 15 means no more frames in the packet (padding).
///
/// Returns (frame bytes MSB-first from its length field, bit length). A trailing
/// partial packet is ignored; a frame cut off by the buffer's end is dropped.
pub fn frames(buffer: &[u8]) -> Vec<(Vec<u8>, u32)> {
    let input = Input {
        data: buffer,
        packets: buffer.len() / PACKET_BYTES,
    };
    let mut out = Vec::new();
    let mut pos = input.first_frame_from(0);
    let mut cur_packet = usize::MAX;
    let mut started = 0u32; // frames started so far in `cur_packet`
    while let Some(start) = pos {
        let packet = start / PACKET_BITS;
        if packet != cur_packet {
            cur_packet = packet;
            started = 0;
        }
        started += 1;

        let mut frame = Vec::new();
        let mut frame_bits = 0usize;
        let Some(after_length) = input.collect(start, 15, &mut frame, &mut frame_bits) else {
            break;
        };
        let length = (u32::from(frame[0]) << 7) | (u32::from(frame[1]) >> 1);
        if length <= 15 || length == NO_FRAME {
            // Padding: on to the next packet's first frame.
            pos = input.first_frame_from(packet + 1 + input.skip(packet));
            continue;
        }
        let Some(end) = input.collect(
            after_length,
            length as usize - 15,
            &mut frame,
            &mut frame_bits,
        ) else {
            break;
        };
        out.push((frame, length));

        // Where the next frame starts. While fewer frames than the header's
        // count have started in this packet, right after this one; else the
        // next packet's first. A frame that ended in a later packet is
        // followed by that packet's first frame. (A frame's trailing "more
        // frames" bit isn't relied on.)
        let end_packet = (end - 1) / PACKET_BITS;
        let following = end_packet + 1 + input.skip(end_packet);
        // (MX vs ATV Alive's walker also refused a next frame starting in a
        // packet's last 15 bits; but encoders do start frames there, the
        // length field crossing into the next packet, and the header's count
        // includes them.)
        pos = if packet == end_packet {
            let next = if started < input.frame_count(packet) {
                input.normalize(end)
            } else {
                None
            };
            next.or_else(|| input.first_frame_from(following))
        } else {
            let first = input.first_frame(end_packet);
            if first < PACKET_BITS - 15 {
                Some(end_packet * PACKET_BITS + first)
            } else {
                input.first_frame_from(following)
            }
        };
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bit writer for building packets.
    struct Writer {
        data: Vec<u8>,
        pos: usize,
    }

    impl Writer {
        fn put(&mut self, value: u32, n: usize) {
            for k in (0..n).rev() {
                if (value >> k) & 1 != 0 {
                    self.data[self.pos / 8] |= 0x80 >> (self.pos % 8);
                }
                self.pos += 1;
                if self.pos.is_multiple_of(PACKET_BITS) {
                    self.pos += HEADER_BITS; // skip the next header
                }
            }
        }
    }

    #[test]
    fn walks_frames_across_packets() {
        // Packet 0: frames A (1000 bits), B (16000 bits, ends in packet 1).
        // Packet 1: frame C starts after B, then padding.
        let mut w = Writer {
            data: vec![0; PACKET_BYTES * 2],
            pos: HEADER_BITS,
        };
        let frame = |w: &mut Writer, len: u32, fill: u32| {
            w.put(len, 15);
            let mut left = len as usize - 15;
            while left > 0 {
                let n = left.min(8);
                w.put(fill & ((1 << n) - 1), n);
                left -= n;
            }
        };
        frame(&mut w, 1000, 0xA5);
        frame(&mut w, 16000, 0x3C);
        let c_start = w.pos % PACKET_BITS - HEADER_BITS;
        frame(&mut w, 500, 0xFF);
        w.put(0x7FFF, 15);
        // Headers: packet 0 has 2 frames starting at offset 0; packet 1 has 1 frame.
        w.data[0..4].copy_from_slice(&(2u32 << 26).to_be_bytes());
        w.data[PACKET_BYTES..PACKET_BYTES + 4]
            .copy_from_slice(&((1u32 << 26) | ((c_start as u32) << 11)).to_be_bytes());
        let f = frames(&w.data);
        let lens: Vec<u32> = f.iter().map(|x| x.1).collect();
        assert_eq!(lens, [1000, 16000, 500]);
        for (bytes, bits) in &f {
            assert_eq!(bytes.len(), (*bits as usize).div_ceil(8));
            assert_eq!(
                (u32::from(bytes[0]) << 7) | (u32::from(bytes[1]) >> 1),
                *bits
            );
        }
        // B's payload (0x3C repeated from bit 15) carries on over packet 1's
        // header unbroken: every whole byte is 0x3C rotated by one bit.
        let b = &f[1].0;
        assert!(
            b[2..b.len() - 1].iter().all(|&x| x == 0x78),
            "payload bits are contiguous"
        );
    }
}
