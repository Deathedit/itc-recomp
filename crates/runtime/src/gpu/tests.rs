//! Records through the command processor.

use super::cp::{Cp, Frame, Host, Presented};
use super::{regs, tiling};
use crate::d3d::direct::{self, DRAW_PART, FENCE_PART, INTERRUPT_PART, STORE_PART, WAIT_PART};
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

/// A record of `parts`: (part or first register, values).
fn record(parts: &[(u32, &[u32])]) -> Vec<u32> {
    let mut r = vec![0; direct::HEADER];
    for (part, values) in parts {
        r.push((values.len() as u32) << 16 | part);
        r.extend(*values);
    }
    r[0] = r.len() as u32;
    r
}

fn memory_at(bytes: u32) -> u32 {
    memory::init().unwrap();
    heap::physical().alloc(bytes, 64)
}

#[test]
fn fences_and_stores_reach_memory() {
    let m = memory_at(64);
    // 8-in-32 (2): the CPU reads the values as written.
    let r = record(&[(FENCE_PART, &[physical(m) | 2, 0xCAFE_F00D, physical(m + 4) | 2, 5]), (STORE_PART, &[physical(m + 8) | 2, 0xBEEF])]);
    Cp::new().execute(&mut TestHost::default(), &r);
    assert_eq!([0, 4, 8].map(|o| unsafe { ld32(m + o) }), [0xCAFE_F00D, 5, 0xBEEF]);
}

#[test]
fn a_wait_ends_when_memory_changes() {
    let flag = memory_at(64);
    let setter = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        unsafe { st32(flag, 1) };
    });
    let mut cp = Cp::new();
    cp.wait_limit = Some(Duration::from_secs(5));
    let t = std::time::Instant::now();
    cp.execute(&mut TestHost::default(), &record(&[(WAIT_PART, &[physical(flag) | 2, 1]), (regs::RB_COLOR_MASK, &[0x77])]));
    let waited = t.elapsed();
    setter.join().unwrap();
    assert_eq!(unsafe { ld32(flag) }, 1);
    assert!(waited < Duration::from_secs(4), "it saw the write");
    assert_eq!(cp.state.color_mask, 0x77, "the record goes on after the wait");
}

#[test]
fn interrupt_reaches_each_cpu_in_the_mask() {
    let mut h = TestHost::default();
    Cp::new().execute(&mut h, &record(&[(INTERRUPT_PART, &[0b100101])]));
    assert_eq!(h.interrupts, vec![(1, 0), (1, 2), (1, 5)]);
}

#[test]
fn draws_and_resolves_are_counted() {
    let draw: (u32, &[u32]) = (DRAW_PART, &[7, 3 << 16 | 2 << 6 | 4, 0, 0]);
    let mut cp = Cp::new();
    let mode = regs::RB_MODECONTROL;
    cp.execute(&mut TestHost::default(), &record(&[(mode, &[4]), draw, draw, (mode, &[6]), draw, (mode, &[5]), draw]));
    assert_eq!((cp.draws, cp.resolves, cp.records), (3, 1, 1));
    assert_eq!(cp.state.index_offset, 7);
}

#[test]
fn a_swap_presents_the_untiled_front_buffer() {
    let (w, hgt) = (320u32, 180u32);
    let pitch = (w + 31) & !31;
    memory::init().unwrap();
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
    let mut cp = Cp::new();
    let mut h = TestHost::default();
    cp.execute(&mut h, &direct::swap_record(fetch, w, hgt));
    assert_eq!(cp.frames, 1);
    assert_eq!(cp.state.constants.texture(0)[1] & 0xFFFF_F000, physical(front));
    let f = &h.frames[0];
    assert_eq!((f.width, f.height), (w, hgt));
    for (x, y) in [(0, 0), (1, 0), (31, 7), (100, 99), (w - 1, hgt - 1)] {
        assert_eq!(f.argb[(y * w + x) as usize], 0xFF00_0000 | (x << 12) | y, "texel {x},{y}");
    }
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
