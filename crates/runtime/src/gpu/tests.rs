//! Synthetic rings through the command processor.

use super::cp::{self, Cp, Frame, Host, Presented, op, reg, type0, type3};
use super::tiling;
use crate::heap;
use crate::memory::{self, ld32, physical, st32};
use std::time::Duration;

#[derive(Default)]
struct TestHost {
    interrupts: Vec<(u32, u32)>,
    frames: Vec<Frame>,
}

impl Host for TestHost {
    fn interrupt(&mut self, source: u32, cpu: u32) {
        self.interrupts.push((source, cpu));
    }
    fn swap(&mut self, frame: Presented) {
        self.frames.push(frame.into_frame());
    }
}

/// A ring of `dwords` in physical memory: its guest address.
fn ring(dwords: u32) -> u32 {
    memory::init().unwrap();
    heap::physical().alloc(dwords * 4, 0x1000)
}

fn put(buf: u32, words: &[u32]) -> u32 {
    for (i, w) in words.iter().enumerate() {
        unsafe { st32(buf + i as u32 * 4, *w) };
    }
    words.len() as u32
}

#[test]
fn type0_type1_and_scratch_writeback() {
    let r = ring(64);
    let fence = heap::physical().alloc(32, 32);
    let n = put(
        r,
        &[
            type0(reg::SCRATCH_UMSK, 2),
            0b100,
            physical(fence),
            type0(reg::SCRATCH_REG0, 3),
            0x11,
            0x22,
            0x33,
            // one-register mode: every value lands in the same register
            type0(0x2000, 3) | 1 << 15,
            1,
            2,
            3,
            (1 << 30) | (0x101 << 11) | 0x100,
            0xAA,
            0xBB,
            cp::TYPE2,
        ],
    );
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    assert_eq!(cp.execute_ring(&mut h, physical(r), 64, 0, n), n);
    assert_eq!(cp.regs[reg::SCRATCH_REG0 as usize + 1], 0x22);
    assert_eq!(unsafe { ld32(fence + 8) }, 0x33, "only SCRATCH_REG2 is enabled");
    assert_eq!(unsafe { ld32(fence) }, 0);
    assert_eq!(cp.regs[0x2000], 3);
    assert_eq!(cp.regs[0x2001], 0);
    assert_eq!((cp.regs[0x100], cp.regs[0x101]), (0xAA, 0xBB));
}

#[test]
fn ring_wraps() {
    let r = ring(8);
    put(r, &[0, 0, 0, 0, 0, type0(0x2100, 3), 7, 8]);
    put(r, &[9]);
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    assert_eq!(cp.execute_ring(&mut h, physical(r), 8, 5, 1), 1);
    assert_eq!(&cp.regs[0x2100..0x2103], &[7, 8, 9]);
}

#[test]
fn constant_runs_wrap_and_bump_their_block_once() {
    // Float constants across the ring's end, then a fetch constant run.
    let r = ring(16);
    put(r, &[0; 11]);
    put(r + 11 * 4, &[type0(0x4010, 6), 1, 2, 3, 4]);
    put(r, &[5, 6, type0(0x4806, 2), 7, 8]);
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    assert_eq!(cp.execute_ring(&mut h, physical(r), 16, 11, 5), 5);
    assert_eq!(&cp.regs[0x4010..0x4016], &[1, 2, 3, 4, 5, 6]);
    assert_eq!(&cp.regs[0x4806..0x4808], &[7, 8]);
    assert_eq!(cp.const_gens.0, [1, 1, 0]);
}

#[test]
fn indirect_buffer_mem_write_and_event_write_shd() {
    let r = ring(64);
    let ib = heap::physical().alloc(64 * 4, 0x100);
    let target = heap::physical().alloc(64, 64);
    let ib_len = put(
        ib,
        &[
            type3(op::MEM_WRITE, 3),
            physical(target) | 2, // 8-in-32: the CPU reads the values as written
            0xCAFE_F00D,
            0x1234_5678,
            type3(op::EVENT_WRITE_SHD, 3),
            0x0000_0015,
            physical(target + 8) | 2,
            0x0000_BEEF,
        ],
    );
    let n = put(r, &[type3(op::INDIRECT_BUFFER, 2), physical(ib), ib_len, type0(0x2200, 1), 5]);
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    cp.execute_ring(&mut h, physical(r), 64, 0, n);
    unsafe {
        assert_eq!(ld32(target), 0xCAFE_F00D);
        assert_eq!(ld32(target + 4), 0x1234_5678);
        assert_eq!(ld32(target + 8), 0xBEEF);
    }
    assert_eq!(cp.regs[reg::VGT_EVENT_INITIATOR as usize], 0x15);
    assert_eq!(cp.regs[0x2200], 5, "the ring continues after the indirect buffer");
}

#[test]
fn wait_reg_mem_waits_for_memory() {
    let r = ring(64);
    let flag = heap::physical().alloc(16, 16);
    let n = put(
        r,
        &[
            type3(op::WAIT_REG_MEM, 5),
            0x10 | 3, // memory, equal
            physical(flag) | 2,
            1,
            0xFFFF_FFFF,
            10,
            type0(0x2300, 1),
            0x77,
        ],
    );
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        unsafe { st32(flag, 1) };
    });
    let mut cp = Cp::new();
    cp.wait_limit = Some(Duration::from_secs(5));
    let mut h = TestHost::default();
    let t = std::time::Instant::now();
    cp.execute_ring(&mut h, physical(r), 64, 0, n);
    setter.join().unwrap();
    assert!(t.elapsed() >= Duration::from_millis(40));
    assert!(t.elapsed() < Duration::from_secs(4), "it saw the write");
    assert_eq!(cp.regs[0x2300], 0x77);
    // A register comparison that already holds goes straight through.
    let n = put(r, &[type3(op::WAIT_REG_MEM, 5), 6, 0x2300, 0x10, 0xFF, 1]); // 0x77 > 0x10
    cp.execute_ring(&mut h, physical(r), 64, 0, n);
}

#[test]
fn interrupt_reaches_each_cpu_in_the_mask() {
    let r = ring(16);
    let n = put(r, &[type3(op::INTERRUPT, 1), 0b100101]);
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    cp.execute_ring(&mut h, physical(r), 16, 0, n);
    assert_eq!(h.interrupts, vec![(1, 0), (1, 2), (1, 5)]);
}

#[test]
fn draws_are_counted_and_resolves_fill_the_destination() {
    let r = ring(128);
    let (w, hgt) = (64u32, 32u32);
    let dest = heap::physical().alloc(w * hgt * 4, 0x1000);
    let n = put(
        r,
        &[
            type3(op::DRAW_INDX, 2),
            0,
            0,
            type3(op::DRAW_INDX_2, 1),
            0,
            // A resolve: copy mode, clear colour enabled, tiled 8-in-32 destination.
            type0(reg::RB_MODECONTROL, 1),
            6,
            type0(reg::RB_COPY_CONTROL, 4),
            1 << 8,
            physical(dest),
            (hgt << 16) | w,
            2,
            type0(reg::RB_COLOR_CLEAR, 1),
            0xFF20_4060,
            type3(op::DRAW_INDX, 2),
            0,
            0,
            type0(reg::RB_MODECONTROL, 1),
            0,
            type3(op::DRAW_INDX, 2),
            0,
            0,
        ],
    );
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    cp.execute_ring(&mut h, physical(r), 128, 0, n);
    assert_eq!(cp.draws, 3, "draws in any mode but copy");
    assert_eq!(cp.resolves, 1);
    let img = tiling::untile_32bpp(dest, w, hgt, w, true, 2);
    assert!(img.iter().all(|&p| p == 0xFF20_4060));
}

#[test]
fn vd_swap_packet_presents_the_untiled_front_buffer() {
    memory::init().unwrap();
    let (w, hgt) = (320u32, 180u32);
    let pitch = (w + 31) & !31;
    let front = heap::physical().alloc(pitch * ((hgt + 31) & !31) * 4, 0x1000);
    // A test pattern: each texel its coordinates, written through the tiling.
    for y in 0..hgt {
        for x in 0..w {
            let o = tiling::tiled_offset_2d(x, y, pitch, 2);
            tiling::gpu_store(front + o * 4, 2, 0xFF00_0000 | (x << 12) | y);
        }
    }
    // The fetch constant D3D gives VdSwap: tiled, pitch/32, k_8_8_8_8, 8-in-32, size.
    let fetch = [1 << 31 | (pitch / 32) << 22, front | 2 << 6 | 6, (hgt - 1) << 13 | (w - 1), 0, 0, 0];
    let r = ring(128);
    let phys = super::vd::write_swap_packet(r, fetch, w, hgt);
    assert_eq!(phys, physical(front));
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    cp.execute_ring(&mut h, physical(r), 128, 0, 64);
    assert_eq!(cp.frames, 1);
    let f = &h.frames[0];
    assert_eq!((f.width, f.height), (w, hgt));
    for (x, y) in [(0, 0), (1, 0), (31, 7), (100, 99), (w - 1, hgt - 1)] {
        assert_eq!(f.argb[(y * w + x) as usize], 0xFF00_0000 | (x << 12) | y, "texel {x},{y}");
    }
}

#[test]
fn unknown_and_overlong_packets_do_not_hang() {
    let r = ring(16);
    // An unknown opcode, then a packet claiming more dwords than the buffer has.
    let n = put(r, &[type3(0x7E, 1), 0, type3(op::NOP, 200), 0]);
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    assert_eq!(cp.execute_ring(&mut h, physical(r), 16, 0, n), n);
}

#[test]
fn test_pattern_goes_through_the_swap_path() {
    memory::init().unwrap();
    let f = super::test_pattern();
    assert_eq!((f.width, f.height), (1280, 720));
    assert_eq!(f.argb[1281], 0xFFC0C0C0);
    assert_eq!(f.argb[1280 * 361 + 1278], 0xFF101010);
    assert_eq!(f.argb[1280 * 719 + 1279], 0xFFFFFFFF);
}
