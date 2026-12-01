//! XMA audio decoder: a Rust port of FFmpeg's WMA Pro decoder as used for
//! raw XMA frames (`AV_CODEC_ID_XMAFRAMES`, Xenia's FFmpeg fork).
//!
//! Ported from FFmpeg's libavcodec: wmaprodec.c (decoder), wma.c
//! (`ff_wma_run_level_decode`, `ff_wma_get_large_val`), wmaprodata.h (tables),
//! mdct_template.c (IMDCT), sinewin_tablegen.h (sine windows), get_bits.h /
//! bitstream.c (bit reader, VLC). The FFT is a plain radix-2 one.
//!
//! Copyright (c) 2007 Baptiste Coudurier, Benjamin Larsson, Ulion
//! Copyright (c) 2008 - 2011 Sascha Sommer, Benjamin Larsson
//! Copyright (c) the FFmpeg developers (mdct, fft, wma, get_bits)
//!
//! This library is free software; you can redistribute it and/or modify it
//! under the terms of the GNU Lesser General Public License as published by
//! the Free Software Foundation; either version 2.1 of the License, or (at
//! your option) any later version. See the crate's NOTICE file.
//!
//! Only the XMA path is ported: one stream of 1 or 2 channels, decode flags
//! 0x10d6 (length-prefixed frames, dynamic range compression field, up to 4
//! subframes), 16-bit scaling, 512 samples per frame. WMA Pro packets, the
//! multi-stream XMA wrapper and > 2 coupled channels are left out.

// Index loops mirror the C code they port.
#![allow(clippy::needless_range_loop)]

mod bits;
mod mdct;
mod packets;
mod tables;
mod vlc;
/// XACT wave bank reading for tests and dev tools.
pub mod xwb;

use std::sync::{LazyLock, OnceLock};

use bits::BitReader;
use mdct::Imdct;
pub use packets::{PACKET_BYTES, frames};
use tables::*;
use vlc::Vlc;

/// Samples per channel of one XMA frame.
pub const FRAME_SAMPLES: usize = 512;

// The fixed XMA configuration (decode_init with decode_flags 0x10d6,
// bits_per_sample 16, block_align 2048).
const SAMPLES_PER_FRAME: usize = FRAME_SAMPLES;
const LOG2_FRAME_SIZE: u32 = 15; // av_log2(2048) + 4
const BITS_PER_SAMPLE: i32 = 16;
const MAX_NUM_SUBFRAMES: usize = 4; // 1 << ((0x10d6 & 0x38) >> 3)
const SUBFRAME_LEN_BITS: u32 = 2; // av_log2(2) + 1 (max_subframe_len_bit = 1)
const MIN_SAMPLES_PER_SUBFRAME: usize = SAMPLES_PER_FRAME / MAX_NUM_SUBFRAMES;
const NUM_BLOCK_SIZES: usize = 3; // 512, 256, 128

const MAX_SUBFRAMES: usize = 32;
const MAX_BANDS: usize = 29;
const MAX_CHANNELS: usize = 2;
const BLOCK_MIN_BITS: u32 = 6; // WMAPRO_BLOCK_MIN_BITS

const VLCBITS: u32 = 9;
const SCALEVLCBITS: u32 = 8;

/// Per-channel output buffer: previous overlap + the frame's IMDCT halves
/// (`out[WMAPRO_BLOCK_MAX_SIZE + WMAPRO_BLOCK_MAX_SIZE / 2]`, sized for XMA's
/// 512-sample frames: 256 + 512).
const OUT_SIZE: usize = SAMPLES_PER_FRAME + SAMPLES_PER_FRAME / 2;

/// Decoding errors. After one the decoder is still usable.
#[derive(Debug)]
pub enum Error {
    /// `channels` wasn't 1 or 2.
    Channels(u32),
    /// A zero sample rate.
    SampleRate(u32),
    /// The frame's 15-bit length field disagrees with the given bit length,
    /// or the buffer is shorter than it.
    FrameSize { field: u32, bits: u32, bytes: usize },
    /// Bad bitstream data (the reason).
    InvalidData(&'static str),
    /// A bitstream feature FFmpeg doesn't support either.
    Unsupported(&'static str),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Channels(c) => write!(f, "invalid channel count {c} (XMA streams have 1 or 2)"),
            Error::SampleRate(r) => write!(f, "invalid sample rate {r}"),
            Error::FrameSize { field, bits, bytes } => {
                write!(
                    f,
                    "XMA frame sizing incorrect: length field {field}, {bits} bits given in {bytes} bytes"
                )
            }
            Error::InvalidData(why) => write!(f, "invalid XMA frame: {why}"),
            Error::Unsupported(what) => write!(f, "unsupported XMA feature: {what}"),
        }
    }
}

impl std::error::Error for Error {}

type Result<T> = std::result::Result<T, Error>;

/// Tables shared by all decoders (FFmpeg's static VLCs, sine windows and
/// MDCT contexts), built once.
struct Shared {
    sf_vlc: Vlc,
    sf_rl_vlc: Vlc,
    coef_vlc: [Vlc; 2],
    vec4_vlc: Vlc,
    vec2_vlc: Vlc,
    vec1_vlc: Vlc,
    /// Sine windows of 128, 256, 512 points (`ff_sine_windows[7..=9]`).
    windows: [Vec<f32>; NUM_BLOCK_SIZES],
    /// IMDCTs for subframes of 128, 256, 512 samples.
    mdct: [Imdct; NUM_BLOCK_SIZES],
}

fn widen(v: &[u16]) -> Vec<u32> {
    v.iter().map(|&x| u32::from(x)).collect()
}

static SHARED: LazyLock<Shared> = LazyLock::new(|| {
    // ff_sine_window_init
    let window = |n: usize| -> Vec<f32> {
        (0..n)
            .map(|i| ((i as f64 + 0.5) * (std::f64::consts::PI / (2.0 * n as f64))).sin() as f32)
            .collect()
    };
    // ff_mdct_init(WMAPRO_BLOCK_MIN_BITS + 1 + i, 1,
    //     1.0 / (1 << (WMAPRO_BLOCK_MIN_BITS + i - 1)) / (1ll << (bits_per_sample - 1)))
    // for the block size index i (subframe_len = 1 << (WMAPRO_BLOCK_MIN_BITS + i)).
    let mdct = |subframe_bits: u32| -> Imdct {
        let i = subframe_bits - BLOCK_MIN_BITS;
        let scale = 1.0
            / f64::from(1u32 << (BLOCK_MIN_BITS + i - 1))
            / f64::from(1u32 << (BITS_PER_SAMPLE - 1));
        Imdct::new(BLOCK_MIN_BITS + 1 + i, scale)
    };
    Shared {
        sf_vlc: Vlc::new(SCALEVLCBITS, &widen(&SCALE_HUFFCODES), &SCALE_HUFFBITS),
        sf_rl_vlc: Vlc::new(VLCBITS, &SCALE_RL_HUFFCODES, &SCALE_RL_HUFFBITS),
        coef_vlc: [
            Vlc::new(VLCBITS, &COEF0_HUFFCODES, &COEF0_HUFFBITS),
            Vlc::new(VLCBITS, &COEF1_HUFFCODES, &COEF1_HUFFBITS),
        ],
        vec4_vlc: Vlc::new(VLCBITS, &widen(&VEC4_HUFFCODES), &VEC4_HUFFBITS),
        vec2_vlc: Vlc::new(VLCBITS, &widen(&VEC2_HUFFCODES), &VEC2_HUFFBITS),
        vec1_vlc: Vlc::new(VLCBITS, &widen(&VEC1_HUFFCODES), &VEC1_HUFFBITS),
        windows: [window(128), window(256), window(512)],
        mdct: [mdct(7), mdct(8), mdct(9)],
    }
});

/// Scale factor band layout for one sample rate (decode_init's
/// sfb_offsets / num_sfb / sf_offsets), indexed by block size index
/// (0: 512 samples, 1: 256, 2: 128).
struct BandTables {
    num_sfb: [usize; NUM_BLOCK_SIZES],
    sfb_offsets: [[i16; MAX_BANDS]; NUM_BLOCK_SIZES],
    sf_offsets: [[[u8; MAX_BANDS]; NUM_BLOCK_SIZES]; NUM_BLOCK_SIZES],
}

/// `get_rate` (non-WMA Pro path): the rate the band layout is computed for.
fn band_rate(sample_rate: u32) -> u32 {
    if sample_rate > 44100 {
        48000
    } else if sample_rate > 32000 {
        44100
    } else if sample_rate > 24000 {
        32000
    } else {
        24000
    }
}

impl BandTables {
    /// The scale factor band part of `decode_init`.
    fn new(rate: u32) -> BandTables {
        let mut t = BandTables {
            num_sfb: [0; NUM_BLOCK_SIZES],
            sfb_offsets: [[0; MAX_BANDS]; NUM_BLOCK_SIZES],
            sf_offsets: [[[0; MAX_BANDS]; NUM_BLOCK_SIZES]; NUM_BLOCK_SIZES],
        };
        let rate = rate as i32;
        for i in 0..NUM_BLOCK_SIZES {
            let subframe_len = (SAMPLES_PER_FRAME >> i) as i32;
            let sfb = &mut t.sfb_offsets[i];
            let mut band = 1usize;
            sfb[0] = 0;
            let mut x = 0;
            while x < MAX_BANDS - 1 && i32::from(sfb[band - 1]) < subframe_len {
                let mut offset = (subframe_len * 2 * i32::from(CRITICAL_FREQ[x])) / rate + 2;
                offset &= !3;
                if offset > i32::from(sfb[band - 1]) {
                    sfb[band] = offset as i16;
                    band += 1;
                }
                if offset >= subframe_len {
                    break;
                }
                x += 1;
            }
            sfb[band - 1] = subframe_len as i16;
            t.num_sfb[i] = band - 1;
            assert!(t.num_sfb[i] > 0);
        }
        // Scale factors can be shared between blocks of different sizes:
        // sf_offsets maps a band of one block size to the other's.
        for i in 0..NUM_BLOCK_SIZES {
            for b in 0..t.num_sfb[i] {
                let offset =
                    ((i32::from(t.sfb_offsets[i][b]) + i32::from(t.sfb_offsets[i][b + 1]) - 1)
                        << i)
                        >> 1;
                for x in 0..NUM_BLOCK_SIZES {
                    let mut v = 0;
                    while (i32::from(t.sfb_offsets[x][v + 1]) << x) < offset {
                        v += 1;
                        assert!(v < MAX_BANDS);
                    }
                    t.sf_offsets[i][x][b] = v as u8;
                }
            }
        }
        t
    }

    fn get(sample_rate: u32) -> &'static BandTables {
        static TABLES: [OnceLock<BandTables>; 4] = [const { OnceLock::new() }; 4];
        let rate = band_rate(sample_rate);
        let slot = match rate {
            24000 => 0,
            32000 => 1,
            44100 => 2,
            _ => 3,
        };
        TABLES[slot].get_or_init(|| BandTables::new(rate))
    }
}

/// `WMAProChannelCtx`: per-channel decode state.
#[derive(Clone)]
struct Channel {
    prev_block_len: usize,
    transmit_coefs: bool,
    num_subframes: usize,
    subframe_len: [u16; MAX_SUBFRAMES],
    subframe_offset: [u16; MAX_SUBFRAMES],
    cur_subframe: usize,
    decoded_samples: usize,
    grouped: bool,
    quant_step: i32,
    reuse_sf: bool,
    scale_factor_step: i32,
    max_scale_factor: i32,
    saved_scale_factors: [[i32; MAX_BANDS]; 2],
    scale_factor_idx: usize,
    /// Which `saved_scale_factors` buffer `scale_factors` points at.
    scale_factors: usize,
    table_idx: usize,
    /// Start of the current subframe's coefficients in `out` (`coeffs`).
    coeffs: usize,
    num_vec_coeffs: usize,
    out: [f32; OUT_SIZE],
}

impl Channel {
    fn new() -> Channel {
        Channel {
            prev_block_len: SAMPLES_PER_FRAME,
            transmit_coefs: false,
            num_subframes: 0,
            subframe_len: [0; MAX_SUBFRAMES],
            subframe_offset: [0; MAX_SUBFRAMES],
            cur_subframe: 0,
            decoded_samples: 0,
            grouped: false,
            quant_step: 0,
            reuse_sf: false,
            scale_factor_step: 0,
            max_scale_factor: 0,
            saved_scale_factors: [[0; MAX_BANDS]; 2],
            scale_factor_idx: 0,
            scale_factors: 0,
            table_idx: 0,
            coeffs: 0,
            num_vec_coeffs: 0,
            out: [0.0; OUT_SIZE],
        }
    }
}

/// `WMAProChannelGrp`: channels coded jointly (M/S stereo).
#[derive(Clone, Copy, Default)]
struct ChannelGroup {
    num_channels: usize,
    transform: bool,
    transform_band: [bool; MAX_BANDS],
    decorrelation_matrix: [f32; MAX_CHANNELS * MAX_CHANNELS],
    /// Indexes of the channels (`channel_data`).
    channel_data: [usize; MAX_CHANNELS],
}

/// An XMA decoder for one stream of 1 or 2 channels (FFmpeg's
/// `WMAProDecodeCtx` set up for `AV_CODEC_ID_XMAFRAMES`).
pub struct Decoder {
    sample_rate: u32,
    nb_channels: usize,
    bands: &'static BandTables,
    channel: [Channel; MAX_CHANNELS],
    chgroup: [ChannelGroup; MAX_CHANNELS],
    num_chgroups: usize,
    /// IMDCT input buffer.
    tmp: [f32; SAMPLES_PER_FRAME],

    // Frame decode state.
    num_saved_bits: usize,
    parsed_all_subframes: bool,
    drc_gain: u8,
    /// Frames whose length field disagreed with the bits decoded (FFmpeg
    /// logs "would have to skip" and still outputs the frame).
    length_mismatches: u64,
    start_skip: Option<u32>,
    end_skip: Option<u32>,

    // Subframe decode state.
    subframe_len: usize,
    channels_for_cur_subframe: usize,
    channel_indexes_for_cur_subframe: [usize; MAX_CHANNELS],
    num_bands: usize,
    transmit_num_vec_coeffs: bool,
    table_idx: usize,
    esc_len: u32,
}

/// `av_log2`: floor(log2(v)), 0 for 0.
fn av_log2(v: u32) -> u32 {
    if v == 0 { 0 } else { 31 - v.leading_zeros() }
}

/// `ff_wma_get_large_val` (wma.c).
fn get_large_val(gb: &mut BitReader) -> u32 {
    let mut n_bits = 8;
    if gb.bit() != 0 {
        n_bits += 8;
        if gb.bit() != 0 {
            n_bits += 8;
            if gb.bit() != 0 {
                n_bits += 7;
            }
        }
    }
    gb.read(n_bits)
}

/// `ff_wma_run_level_decode` (wma.c) with version 1 (WMA Pro): run level
/// coded coefficients into `ptr[offset..num_coefs]`.
#[allow(clippy::too_many_arguments)]
fn run_level_decode(
    gb: &mut BitReader,
    vlc: &Vlc,
    level_table: &[f32],
    run_table: &[u16],
    ptr: &mut [f32],
    mut offset: usize,
    num_coefs: usize,
    block_len: usize,
    frame_len_bits: u32,
) -> Result<()> {
    let coef_mask = block_len - 1;
    while offset < num_coefs {
        let code = vlc.read(gb);
        if code > 1 {
            // Normal code.
            let code = code as usize;
            offset += run_table[code] as usize;
            let positive = gb.bit() != 0;
            let level = level_table[code];
            ptr[offset & coef_mask] = if positive { level } else { -level };
        } else if code == 1 {
            // EOB.
            break;
        } else {
            // Escape.
            let level = get_large_val(gb);
            if gb.bit() != 0 {
                if gb.bit() != 0 {
                    if gb.bit() != 0 {
                        return Err(Error::InvalidData("broken escape sequence"));
                    }
                    offset += gb.read(frame_len_bits) as usize + 4;
                } else {
                    offset += gb.read(2) as usize + 1;
                }
            }
            let positive = gb.bit() != 0;
            let level = level as i32;
            ptr[offset & coef_mask] = (if positive {
                level
            } else {
                level.wrapping_neg()
            }) as f32;
        }
        offset += 1;
    }
    // NOTE: EOB can be omitted.
    if offset > num_coefs {
        return Err(Error::InvalidData("overflow in spectral RLE"));
    }
    Ok(())
}

impl Decoder {
    /// `channels`: 1 or 2 (one XMA stream). `sample_rate`: 24000, 32000, 44100 or 48000.
    pub fn new(sample_rate: u32, channels: u32) -> std::result::Result<Decoder, Error> {
        if !(1..=2).contains(&channels) {
            return Err(Error::Channels(channels));
        }
        if sample_rate == 0 {
            return Err(Error::SampleRate(sample_rate));
        }
        LazyLock::force(&SHARED);
        Ok(Decoder {
            sample_rate,
            nb_channels: channels as usize,
            bands: BandTables::get(sample_rate),
            channel: [Channel::new(), Channel::new()],
            chgroup: [ChannelGroup::default(); MAX_CHANNELS],
            num_chgroups: 0,
            tmp: [0.0; SAMPLES_PER_FRAME],
            num_saved_bits: 0,
            parsed_all_subframes: false,
            drc_gain: 0,
            length_mismatches: 0,
            start_skip: None,
            end_skip: None,
            subframe_len: 0,
            channels_for_cur_subframe: 0,
            channel_indexes_for_cur_subframe: [0; MAX_CHANNELS],
            num_bands: 0,
            transmit_num_vec_coeffs: false,
            table_idx: 0,
            esc_len: 0,
        })
    }

    pub fn channels(&self) -> u32 {
        self.nb_channels as u32
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    /// Frames so far whose length field disagreed with the bits the decoder
    /// used (FFmpeg logs "would have to skip N bits" and still outputs them).
    pub fn length_mismatches(&self) -> u64 {
        self.length_mismatches
    }

    /// The last decoded frame's "start skip" / "end skip" header fields
    /// (samples, if present). FFmpeg reads and ignores them; so does
    /// `decode_frame` (it always outputs 512 samples).
    pub fn frame_skips(&self) -> (Option<u32>, Option<u32>) {
        (self.start_skip, self.end_skip)
    }

    /// Forget overlap state (a discontinuity: new sound / seek).
    ///
    /// FFmpeg's `flush` (zeroes the overlap), plus the previous block length
    /// back to `decode_init`'s, so the next frame decodes as by a new decoder.
    pub fn reset(&mut self) {
        for c in &mut self.channel {
            c.out[..SAMPLES_PER_FRAME].fill(0.0);
            c.prev_block_len = SAMPLES_PER_FRAME;
        }
    }

    /// Decodes one XMA frame. `frame` holds the frame's bits MSB-first starting with its
    /// 15-bit length field (the length counts the whole frame in bits, the length field
    /// included); `bits` is that length. On success fills out[c][0..512] for each channel
    /// (floats, nominally -1..1) and returns the number of samples written per channel
    /// (512, or 0 when the decoder has nothing to output yet, e.g. FFmpeg's first-frame
    /// behaviour if any). On error the output is unspecified and the caller plays silence;
    /// the decoder must stay usable for the next frame (like FFmpeg's packet_loss handling).
    ///
    /// (`xmaframes_decode_packet`: XMA frames never skip output, so this is
    /// always 512 on success.)
    pub fn decode_frame(
        &mut self,
        frame: &[u8],
        bits: u32,
        out: &mut [[f32; FRAME_SAMPLES]; 2],
    ) -> std::result::Result<usize, Error> {
        // Validate the buffer size: the length field must be the frame's size.
        let bytes = frame.len();
        let field = BitReader::new(frame, bytes * 8).peek(LOG2_FRAME_SIZE);
        if bytes * 8 < bits as usize || field != bits || bits < 16 {
            return Err(Error::FrameSize { field, bits, bytes });
        }
        // save_bits(s, gb, xma_frame_len, 0): the frame alone, at offset 0.
        self.num_saved_bits = bits as usize;
        let mut gb = BitReader::new(frame, bits as usize);
        let mut result = self.decode_frame_bits(&mut gb, out);
        // Corrupt data can make huge quantizer steps (inf); FFmpeg would
        // output those. Not passed on: an error, and the overlap is dropped.
        if result.is_ok() && !self.output_is_finite(out) {
            result = Err(Error::InvalidData(
                "non-finite output (corrupt quantization)",
            ));
        }
        if result.is_err() {
            // FFmpeg leaves the half-updated overlap buffers alone (a
            // packet_loss); since this frame plays as silence, the next one
            // starts from silence instead of from a half-decoded frame.
            for c in &mut self.channel {
                c.out[..SAMPLES_PER_FRAME].fill(0.0);
            }
        }
        result
    }

    fn output_is_finite(&self, out: &[[f32; FRAME_SAMPLES]; 2]) -> bool {
        let finite = |v: &[f32]| v.iter().all(|x| x.is_finite());
        out[..self.nb_channels].iter().all(|c| finite(c))
            && self.channel[..self.nb_channels]
                .iter()
                .all(|c| finite(&c.out[..SAMPLES_PER_FRAME / 2]))
    }

    /// `decode_frame`: one WMA frame from `gb`.
    fn decode_frame_bits(
        &mut self,
        gb: &mut BitReader,
        out: &mut [[f32; FRAME_SAMPLES]; 2],
    ) -> Result<usize> {
        // Frame length (len_prefix).
        let len = gb.read(LOG2_FRAME_SIZE) as usize;

        // Tile information.
        self.decode_tilehdr(gb)?;

        // Post-processing transform.
        if self.nb_channels > 1 && gb.bit() != 0 && gb.bit() != 0 {
            gb.skip(4 * self.nb_channels * self.nb_channels);
        }

        // DRC info (dynamic_range_compression).
        self.drc_gain = gb.read(8) as u8;

        // Possibly the number of samples to skip at the start (usually set
        // in the first frame) and the end (sometimes in the last frame).
        self.start_skip = None;
        self.end_skip = None;
        if gb.bit() != 0 {
            let skip_bits = av_log2(SAMPLES_PER_FRAME as u32 * 2);
            if gb.bit() != 0 {
                self.start_skip = Some(gb.read(skip_bits));
            }
            if gb.bit() != 0 {
                self.end_skip = Some(gb.read(skip_bits));
            }
        }

        // Reset subframe states.
        self.parsed_all_subframes = false;
        for c in &mut self.channel[..self.nb_channels] {
            c.decoded_samples = 0;
            c.cur_subframe = 0;
            c.reuse_sf = false;
        }

        // Decode all subframes.
        let mut subframes = 0;
        while !self.parsed_all_subframes {
            subframes += 1;
            if subframes > MAX_CHANNELS * MAX_NUM_SUBFRAMES {
                return Err(Error::InvalidData("too many subframes"));
            }
            self.decode_subframe(gb)?;
        }

        // Copy samples to the output; keep the second half of the IMDCT
        // output for the next frame.
        for (c, ch) in self.channel[..self.nb_channels].iter_mut().enumerate() {
            out[c].copy_from_slice(&ch.out[..SAMPLES_PER_FRAME]);
            ch.out.copy_within(
                SAMPLES_PER_FRAME..SAMPLES_PER_FRAME + SAMPLES_PER_FRAME / 2,
                0,
            );
        }

        // The length field should match what was decoded (+ 2: a bit, then
        // the trailer "more frames" bit). FFmpeg calls a mismatch a
        // packet_loss, which the XMA frames path ignores: the frame is output.
        if len != gb.position() + 2 {
            self.length_mismatches += 1;
        } else {
            gb.skip(len - gb.position() - 1);
            let _more_frames = gb.bit();
        }
        Ok(SAMPLES_PER_FRAME)
    }

    /// `decode_subframe_length`.
    fn decode_subframe_length(&self, gb: &mut BitReader, offset: usize) -> Result<usize> {
        // No need to read when only one length is possible.
        if offset == SAMPLES_PER_FRAME - MIN_SAMPLES_PER_SUBFRAME {
            return Ok(MIN_SAMPLES_PER_SUBFRAME);
        }
        if gb.bits_left() < 1 {
            return Err(Error::InvalidData("frame ended in the tile header"));
        }
        // max_subframe_len_bit: a 1 bit means a shorter subframe.
        let mut frame_len_shift = 0;
        if gb.bit() != 0 {
            frame_len_shift = 1 + gb.read(SUBFRAME_LEN_BITS - 1);
        }
        let subframe_len = SAMPLES_PER_FRAME >> frame_len_shift;
        if !(MIN_SAMPLES_PER_SUBFRAME..=SAMPLES_PER_FRAME).contains(&subframe_len) {
            return Err(Error::InvalidData("broken frame: subframe_len"));
        }
        Ok(subframe_len)
    }

    /// `decode_tilehdr`: how the frame is split into subframes per channel.
    fn decode_tilehdr(&mut self, gb: &mut BitReader) -> Result<()> {
        let mut num_samples = [0usize; MAX_CHANNELS];
        let mut contains_subframe = [false; MAX_CHANNELS];
        let mut channels_for_cur_subframe = self.nb_channels;
        let mut min_channel_len = 0usize;

        for c in &mut self.channel[..self.nb_channels] {
            c.num_subframes = 0;
        }

        // max_num_subframes is 4, so the fixed layout flag is always read.
        let fixed_channel_layout = gb.bit() != 0;

        loop {
            // Which channels contain the subframe.
            for c in 0..self.nb_channels {
                contains_subframe[c] = if num_samples[c] == min_channel_len {
                    if fixed_channel_layout
                        || channels_for_cur_subframe == 1
                        || min_channel_len == SAMPLES_PER_FRAME - MIN_SAMPLES_PER_SUBFRAME
                    {
                        true
                    } else {
                        gb.bit() != 0
                    }
                } else {
                    false
                };
            }

            // Subframe length (never 0).
            let subframe_len = self.decode_subframe_length(gb, min_channel_len)?;

            // Add subframes to the channels and find the new min_channel_len.
            min_channel_len += subframe_len;
            for c in 0..self.nb_channels {
                let chan = &mut self.channel[c];
                if contains_subframe[c] {
                    if chan.num_subframes >= MAX_SUBFRAMES {
                        return Err(Error::InvalidData("broken frame: num subframes > 31"));
                    }
                    chan.subframe_len[chan.num_subframes] = subframe_len as u16;
                    num_samples[c] += subframe_len;
                    chan.num_subframes += 1;
                    if num_samples[c] > SAMPLES_PER_FRAME {
                        return Err(Error::InvalidData(
                            "broken frame: channel len > samples_per_frame",
                        ));
                    }
                } else if num_samples[c] <= min_channel_len {
                    if num_samples[c] < min_channel_len {
                        channels_for_cur_subframe = 0;
                        min_channel_len = num_samples[c];
                    }
                    channels_for_cur_subframe += 1;
                }
            }
            if min_channel_len >= SAMPLES_PER_FRAME {
                break;
            }
        }

        for chan in &mut self.channel[..self.nb_channels] {
            let mut offset = 0u16;
            for i in 0..chan.num_subframes {
                chan.subframe_offset[i] = offset;
                offset += chan.subframe_len[i];
            }
        }
        Ok(())
    }

    /// `decode_channel_transform` (for 1 or 2 channels).
    fn decode_channel_transform(&mut self, gb: &mut BitReader) -> Result<()> {
        // In the one channel case channel transforms are pointless.
        self.num_chgroups = 0;
        if self.nb_channels > 1 {
            let mut remaining_channels = self.channels_for_cur_subframe;

            if gb.bit() != 0 {
                return Err(Error::Unsupported("channel transform bit"));
            }

            while remaining_channels > 0 && self.num_chgroups < self.channels_for_cur_subframe {
                let mut group = ChannelGroup::default();
                let mut n = 0;

                // Channel mask (remaining_channels <= 2 with 2 channels).
                group.num_channels = remaining_channels;
                for i in 0..self.channels_for_cur_subframe {
                    let channel_idx = self.channel_indexes_for_cur_subframe[i];
                    if !self.channel[channel_idx].grouped {
                        group.channel_data[n] = channel_idx;
                        n += 1;
                    }
                    self.channel[channel_idx].grouped = true;
                }

                // Transform type.
                if group.num_channels == 2 {
                    if gb.bit() != 0 {
                        if gb.bit() != 0 {
                            return Err(Error::Unsupported("unknown channel transform type"));
                        }
                    } else {
                        group.transform = true;
                        // nb_channels == 2: M/S.
                        group.decorrelation_matrix = [1.0, -1.0, 1.0, 1.0];
                    }
                }

                // Transform on / off per band.
                if group.transform {
                    if gb.bit() == 0 {
                        for i in 0..self.num_bands {
                            group.transform_band[i] = gb.bit() != 0;
                        }
                    } else {
                        group.transform_band[..self.num_bands].fill(true);
                    }
                }
                remaining_channels -= group.num_channels;
                self.chgroup[self.num_chgroups] = group;
                self.num_chgroups += 1;
            }
        }
        Ok(())
    }

    /// `decode_coeffs`: channel `c`'s coefficients.
    fn decode_coeffs(&mut self, gb: &mut BitReader, c: usize) -> Result<()> {
        let shared = &*SHARED;
        let vlctable = gb.bit() as usize;
        let vlc = &shared.coef_vlc[vlctable];
        let (run, level): (&[u16], &[f32]) = if vlctable != 0 {
            (&COEF1_RUN, &COEF1_LEVEL)
        } else {
            (&COEF0_RUN, &COEF0_LEVEL)
        };

        let subframe_len = self.subframe_len;
        let transmit_num_vec_coeffs = self.transmit_num_vec_coeffs;
        let ci = &mut self.channel[c];
        let num_vec_coeffs = ci.num_vec_coeffs;
        let coeffs = &mut ci.out[ci.coeffs..ci.coeffs + subframe_len];
        let mut rl_mode = false;
        let mut cur_coeff = 0usize;
        let mut num_zeros = 0usize;

        // Vector coded coefficients.
        while (transmit_num_vec_coeffs || !rl_mode) && cur_coeff + 3 < num_vec_coeffs {
            let mut vals = [0f32; 4];
            let idx = shared.vec4_vlc.read(gb);
            if idx < 0 {
                return Err(Error::InvalidData("invalid vec4 code"));
            }
            if idx as usize == HUFF_VEC4_SIZE - 1 {
                for i in (0..4).step_by(2) {
                    let idx = shared.vec2_vlc.read(gb);
                    if idx < 0 {
                        return Err(Error::InvalidData("invalid vec2 code"));
                    }
                    if idx as usize == HUFF_VEC2_SIZE - 1 {
                        for v in &mut vals[i..i + 2] {
                            let v0 = shared.vec1_vlc.read(gb);
                            if v0 < 0 {
                                return Err(Error::InvalidData("invalid vec1 code"));
                            }
                            let mut v0 = v0 as u32;
                            if v0 as usize == HUFF_VEC1_SIZE - 1 {
                                v0 = v0.wrapping_add(get_large_val(gb));
                            }
                            *v = v0 as f32;
                        }
                    } else {
                        let s = SYMBOL_TO_VEC2[idx as usize];
                        vals[i] = f32::from(s >> 4);
                        vals[i + 1] = f32::from(s & 0xF);
                    }
                }
            } else {
                let s = SYMBOL_TO_VEC4[idx as usize];
                vals = [
                    f32::from(s >> 12),
                    f32::from((s >> 8) & 0xF),
                    f32::from((s >> 4) & 0xF),
                    f32::from(s & 0xF),
                ];
            }

            // Signs.
            for v in vals {
                if v != 0.0 {
                    coeffs[cur_coeff] = if gb.bit() != 0 { v } else { -v };
                    num_zeros = 0;
                } else {
                    coeffs[cur_coeff] = 0.0;
                    // Switch to run level mode after subframe_len / 256 zeros
                    // in a row.
                    num_zeros += 1;
                    rl_mode |= num_zeros > subframe_len >> 8;
                }
                cur_coeff += 1;
            }
        }

        // Run level coded coefficients. (FFmpeg ignores errors here.)
        if cur_coeff < subframe_len {
            coeffs[cur_coeff..].fill(0.0);
            let _ = run_level_decode(
                gb,
                vlc,
                level,
                run,
                coeffs,
                cur_coeff,
                subframe_len,
                subframe_len,
                self.esc_len,
            );
        }
        Ok(())
    }

    /// `decode_scale_factors`.
    fn decode_scale_factors(&mut self, gb: &mut BitReader) -> Result<()> {
        let shared = &*SHARED;
        let num_bands = self.num_bands;
        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes_for_cur_subframe[i];
            let table_idx = self.table_idx;
            let sf_offsets = &self.bands.sf_offsets[table_idx];
            let ch = &mut self.channel[c];
            ch.scale_factors = 1 - ch.scale_factor_idx;
            let (cur, saved) = (ch.scale_factors, ch.scale_factor_idx);

            // Resample the scale factors for the new block size (a backup of
            // the last transmitted ones is kept: they may be resampled several
            // times before new ones come).
            if ch.reuse_sf {
                let offsets = &sf_offsets[ch.table_idx];
                for b in 0..num_bands {
                    ch.saved_scale_factors[cur][b] =
                        ch.saved_scale_factors[saved][offsets[b] as usize];
                }
            }

            if ch.cur_subframe == 0 || gb.bit() != 0 {
                if !ch.reuse_sf {
                    // DPCM coded scale factors.
                    ch.scale_factor_step = gb.read(2) as i32 + 1;
                    let mut val = 45 / ch.scale_factor_step;
                    for b in 0..num_bands {
                        val += shared.sf_vlc.read(gb) - 60;
                        ch.saved_scale_factors[cur][b] = val;
                    }
                } else {
                    // Run level coded differences to the resampled factors.
                    let mut i = 0usize;
                    while i < num_bands {
                        let idx = shared.sf_rl_vlc.read(gb);
                        let (skip, val, negative);
                        if idx == 0 {
                            let code = gb.read(14);
                            val = (code >> 6) as i32;
                            negative = code & 1 == 0;
                            skip = ((code & 0x3F) >> 1) as usize;
                        } else if idx == 1 {
                            break;
                        } else if idx < 0 {
                            return Err(Error::InvalidData("invalid scale factor run level code"));
                        } else {
                            skip = SCALE_RL_RUN[idx as usize] as usize;
                            val = i32::from(SCALE_RL_LEVEL[idx as usize]);
                            negative = gb.bit() == 0;
                        }
                        i += skip;
                        if i >= num_bands {
                            return Err(Error::InvalidData("invalid scale factor coding"));
                        }
                        ch.saved_scale_factors[cur][i] += if negative { -val } else { val };
                        i += 1;
                    }
                }
                // Swap buffers.
                ch.scale_factor_idx = 1 - ch.scale_factor_idx;
                ch.table_idx = table_idx;
                ch.reuse_sf = true;
            }

            // New scale factor maximum.
            let sf = &ch.saved_scale_factors[ch.scale_factors][..num_bands];
            ch.max_scale_factor = sf.iter().copied().max().unwrap_or(0);
        }
        Ok(())
    }

    /// `inverse_channel_transform`: undo M/S stereo.
    fn inverse_channel_transform(&mut self) {
        let sfb_offsets = &self.bands.sfb_offsets[self.table_idx];
        for g in 0..self.num_chgroups {
            let group = self.chgroup[g];
            if !group.transform {
                continue;
            }
            let n = group.num_channels;
            for b in 0..self.num_bands {
                let start = sfb_offsets[b] as usize;
                let end = (sfb_offsets[b + 1] as usize).min(self.subframe_len);
                if group.transform_band[b] {
                    // Multiply by the decorrelation matrix.
                    for y in start..end {
                        let mut data = [0f32; MAX_CHANNELS];
                        for k in 0..n {
                            let ch = &self.channel[group.channel_data[k]];
                            data[k] = ch.out[ch.coeffs + y];
                        }
                        for k in 0..n {
                            let mut sum = 0f32;
                            for j in 0..n {
                                sum += data[j] * group.decorrelation_matrix[k * n + j];
                            }
                            let ch = &mut self.channel[group.channel_data[k]];
                            let at = ch.coeffs + y;
                            ch.out[at] = sum;
                        }
                    }
                } else if self.nb_channels == 2 {
                    for k in 0..2 {
                        let ch = &mut self.channel[group.channel_data[k]];
                        let base = ch.coeffs;
                        for v in &mut ch.out[base + start..base + end] {
                            *v *= 181.0 / 128.0;
                        }
                    }
                }
            }
        }
    }

    /// `wmapro_window`: sine window and overlap-add with the previous subframe.
    fn wmapro_window(&mut self) {
        let shared = &*SHARED;
        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes_for_cur_subframe[i];
            let ch = &mut self.channel[c];
            let mut winlen = ch.prev_block_len;
            let mut start = ch.coeffs - (winlen >> 1);
            if self.subframe_len < winlen {
                start += (winlen - self.subframe_len) >> 1;
                winlen = self.subframe_len;
            }
            let window = &shared.windows[(av_log2(winlen as u32) - BLOCK_MIN_BITS - 1) as usize];
            let len = winlen >> 1;
            // vector_fmul_window(start, start, start + len, window, len)
            let buf = &mut ch.out[start..start + winlen];
            for k in 0..len {
                let (lo, hi) = (len - 1 - k, len + k);
                let s0 = buf[lo];
                let s1 = buf[hi];
                let wi = window[lo];
                let wj = window[hi];
                buf[lo] = s0 * wj - s1 * wi;
                buf[hi] = s0 * wi + s1 * wj;
            }
            ch.prev_block_len = self.subframe_len;
        }
    }

    /// `decode_subframe`: one subframe (block) of the channels that share it.
    fn decode_subframe(&mut self, gb: &mut BitReader) -> Result<()> {
        let shared = &*SHARED;
        let mut offset = SAMPLES_PER_FRAME;
        let mut subframe_len = SAMPLES_PER_FRAME;
        let mut total_samples = SAMPLES_PER_FRAME * self.nb_channels;
        let mut transmit_coeffs = false;

        // The next block: that of the channel with the fewest decoded samples.
        for ch in &mut self.channel[..self.nb_channels] {
            ch.grouped = false;
            if offset > ch.decoded_samples {
                offset = ch.decoded_samples;
                if ch.cur_subframe >= ch.num_subframes {
                    return Err(Error::InvalidData("broken subframe"));
                }
                subframe_len = ch.subframe_len[ch.cur_subframe] as usize;
            }
        }

        // The channels that contain the block.
        self.channels_for_cur_subframe = 0;
        for i in 0..self.nb_channels {
            let ch = &mut self.channel[i];
            total_samples -= ch.decoded_samples;
            if offset == ch.decoded_samples
                && ch.cur_subframe < ch.num_subframes
                && subframe_len == ch.subframe_len[ch.cur_subframe] as usize
            {
                total_samples -= subframe_len;
                ch.decoded_samples += subframe_len;
                self.channel_indexes_for_cur_subframe[self.channels_for_cur_subframe] = i;
                self.channels_for_cur_subframe += 1;
            }
        }

        // The frame is complete after this block?
        if total_samples == 0 {
            self.parsed_all_subframes = true;
        }

        // Scale factor bands of the block size.
        self.table_idx = av_log2((SAMPLES_PER_FRAME / subframe_len) as u32) as usize;
        self.num_bands = self.bands.num_sfb[self.table_idx];

        // The block's coefficients go to out[offset + samples_per_frame / 2..].
        let coeffs = offset + SAMPLES_PER_FRAME / 2;
        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes_for_cur_subframe[i];
            self.channel[c].coeffs = coeffs;
        }

        self.subframe_len = subframe_len;
        self.esc_len = av_log2(subframe_len as u32 - 1) + 1;

        // Skip the extended header if any.
        if gb.bit() != 0 {
            let mut num_fill_bits = gb.read(2) as usize;
            if num_fill_bits == 0 {
                let len = gb.read(4);
                num_fill_bits = gb.read(len) as usize + 1;
            }
            if gb.position() + num_fill_bits > self.num_saved_bits {
                return Err(Error::InvalidData("invalid number of fill bits"));
            }
            gb.skip(num_fill_bits);
        }

        // Reserved bit.
        if gb.bit() != 0 {
            return Err(Error::Unsupported("reserved bit"));
        }

        self.decode_channel_transform(gb)?;

        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes_for_cur_subframe[i];
            let t = gb.bit() != 0;
            self.channel[c].transmit_coefs = t;
            transmit_coeffs |= t;
        }

        if transmit_coeffs {
            let mut quant_step = (90 * BITS_PER_SAMPLE) >> 4;

            // Number of vector coded coefficients.
            self.transmit_num_vec_coeffs = gb.bit() != 0;
            if self.transmit_num_vec_coeffs {
                let num_bits = av_log2(subframe_len.div_ceil(4) as u32) + 1;
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.channel_indexes_for_cur_subframe[i];
                    let num_vec_coeffs = (gb.read(num_bits) as usize) << 2;
                    if num_vec_coeffs > subframe_len {
                        return Err(Error::InvalidData("num_vec_coeffs too large"));
                    }
                    self.channel[c].num_vec_coeffs = num_vec_coeffs;
                }
            } else {
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.channel_indexes_for_cur_subframe[i];
                    self.channel[c].num_vec_coeffs = subframe_len;
                }
            }

            // Quantization step.
            let mut step = gb.read_signed(6);
            quant_step += step;
            if step == -32 || step == 31 {
                let negative = step != 31;
                let mut quant = 0;
                loop {
                    if gb.position() + 5 >= self.num_saved_bits {
                        break;
                    }
                    step = gb.read(5) as i32;
                    if step != 31 {
                        break;
                    }
                    quant += 31;
                }
                quant_step += if negative {
                    -(quant + step)
                } else {
                    quant + step
                };
            }

            // Quantization step modifiers per channel.
            if self.channels_for_cur_subframe == 1 {
                let c = self.channel_indexes_for_cur_subframe[0];
                self.channel[c].quant_step = quant_step;
            } else {
                let modifier_len = gb.read(3);
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.channel_indexes_for_cur_subframe[i];
                    self.channel[c].quant_step = quant_step;
                    if gb.bit() != 0 {
                        if modifier_len != 0 {
                            self.channel[c].quant_step += gb.read(modifier_len) as i32 + 1;
                        } else {
                            self.channel[c].quant_step += 1;
                        }
                    }
                }
            }

            self.decode_scale_factors(gb)?;
        }

        // Coefficients.
        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes_for_cur_subframe[i];
            if self.channel[c].transmit_coefs && gb.position() < self.num_saved_bits {
                self.decode_coeffs(gb, c)?;
            } else {
                let ch = &mut self.channel[c];
                ch.out[ch.coeffs..ch.coeffs + subframe_len].fill(0.0);
            }
        }

        if transmit_coeffs {
            let mdct = &shared.mdct[(av_log2(subframe_len as u32) - BLOCK_MIN_BITS - 1) as usize];
            // Reconstruct the per-channel data.
            self.inverse_channel_transform();
            let sfb_offsets = &self.bands.sfb_offsets[self.table_idx];
            for i in 0..self.channels_for_cur_subframe {
                let c = self.channel_indexes_for_cur_subframe[i];
                let ch = &mut self.channel[c];
                let sf = &ch.saved_scale_factors[ch.scale_factors];
                // Inverse quantization and rescaling.
                for b in 0..self.num_bands {
                    let start = sfb_offsets[b] as usize;
                    let end = (sfb_offsets[b + 1] as usize).min(subframe_len);
                    let exp = ch.quant_step - (ch.max_scale_factor - sf[b]) * ch.scale_factor_step;
                    // ff_exp10(exp / 20.0)
                    let quant = (std::f64::consts::LOG2_10 * (f64::from(exp) / 20.0)).exp2() as f32;
                    for k in start..end {
                        self.tmp[k] = ch.out[ch.coeffs + k] * quant;
                    }
                }
                // IMDCT (imdct_half: a DCT-IV with reversal).
                let base = ch.coeffs;
                mdct.half(
                    &mut ch.out[base..base + subframe_len],
                    &self.tmp[..subframe_len],
                );
            }
        }

        // Window and overlap-add.
        self.wmapro_window();

        // One subframe handled.
        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes_for_cur_subframe[i];
            let ch = &mut self.channel[c];
            if ch.cur_subframe >= ch.num_subframes {
                return Err(Error::InvalidData("broken subframe"));
            }
            ch.cur_subframe += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_send<T: Send + Sync>() {}

    #[test]
    fn decoder_is_send() {
        assert_send::<Decoder>();
    }

    #[test]
    fn rejects_bad_config() {
        assert!(matches!(Decoder::new(44100, 0), Err(Error::Channels(0))));
        assert!(matches!(Decoder::new(44100, 3), Err(Error::Channels(3))));
        assert!(matches!(Decoder::new(0, 2), Err(Error::SampleRate(0))));
        let d = Decoder::new(44100, 2).unwrap();
        assert_eq!((d.sample_rate(), d.channels()), (44100, 2));
    }

    #[test]
    fn band_tables_are_sane() {
        for rate in [24000, 32000, 44100, 48000] {
            let t = BandTables::get(rate);
            for i in 0..NUM_BLOCK_SIZES {
                let n = t.num_sfb[i];
                assert!(n > 0 && n < MAX_BANDS);
                assert_eq!(t.sfb_offsets[i][n] as usize, SAMPLES_PER_FRAME >> i);
                for b in 0..n {
                    assert!(t.sfb_offsets[i][b] < t.sfb_offsets[i][b + 1]);
                }
            }
        }
    }

    #[test]
    fn bad_frames_are_errors_not_panics() {
        let mut d = Decoder::new(44100, 2).unwrap();
        let mut out = [[0f32; FRAME_SAMPLES]; 2];
        // Size mismatch.
        assert!(matches!(
            d.decode_frame(&[0x10, 0x00, 0, 0], 32, &mut out),
            Err(Error::FrameSize { .. })
        ));
        // Pseudo-random payloads with a correct length field: whatever they
        // decode to, no panic, and the output stays finite.
        let mut seed = 1u32;
        for len in (16..2000).step_by(7) {
            let mut frame: Vec<u8> = (0..(len as usize).div_ceil(8))
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed >> 24) as u8
                })
                .collect();
            frame[0] = (len >> 7) as u8;
            frame[1] = (frame[1] & 1) | ((len << 1) & 0xFE) as u8;
            if let Ok(n) = d.decode_frame(&frame, len, &mut out) {
                assert_eq!(n, FRAME_SAMPLES);
                assert!(out.iter().flatten().all(|v| v.is_finite()));
            }
        }
    }
}
