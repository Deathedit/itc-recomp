//! `ITC_D3D_HAZARDS=1` (diagnostic): does the game write memory that draws
//! still in flight read? The game calls D3DDevice_BlockUntilIdle once a
//! frame; whatever it writes after that call would reach the previous frame's
//! draws if the call didn't wait. At each call the vertex and index pages of
//! the recent draws are write-protected; a page written before the frame's
//! GPU work is done is reported, with its range.

use super::*;
use std::collections::BTreeSet;
use std::sync::Mutex;

/// D3D's ring buffers sit at the start of physical memory, below the front
/// buffers.
const RING_END: u32 = 0x11_A000;

struct Shared {
    /// (guest frame, write generation) at its BlockUntilIdle.
    idles: VecDeque<(u64, u32)>,
    /// Ranges drawn from lately.
    recent: BTreeSet<(u32, u32)>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { idles: VecDeque::new(), recent: BTreeSet::new() });

pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_D3D_HAZARDS").is_ok_and(|v| v != "0"))
}

/// Guest thread: BlockUntilIdle of guest frame `frame`.
pub fn idle(frame: u64) {
    let mut s = SHARED.lock().unwrap();
    for &(a, b) in &s.recent {
        watch::protect(a, b);
    }
    s.idles.push_back((frame, watch::snapshot()));
    if s.idles.len() > 64 {
        s.idles.pop_front();
    }
}

#[derive(Default)]
pub(super) struct Hazards {
    now: BTreeSet<(u32, u32)>,
    /// Frames whose GPU work isn't known to be done: (frame, last batch, ranges).
    in_flight: VecDeque<(u64, u64, BTreeSet<(u32, u32)>)>,
    counts: HashMap<(u32, u32), u64>,
    frames: u64,
    bad_frames: u64,
}

impl Renderer {
    pub(super) fn hazard_range(&mut self, start: u32, size: u32) {
        let a = start & 0x1FFF_FFFF;
        // D3D's ring (vertices built per draw) is fenced by D3D itself; its
        // next allocation shares the page.
        if size != 0 && a >= RING_END {
            self.hazards.now.insert((a, a.saturating_add(size).min(0x2000_0000)));
        }
    }

    /// The swap that ends `frame` (swaps before it) was recorded.
    pub(super) fn hazard_frame(&mut self, frame: u64) {
        let set = std::mem::take(&mut self.hazards.now);
        {
            let mut s = SHARED.lock().unwrap();
            if s.recent.len() > 20_000 {
                s.recent.clear();
            }
            s.recent.extend(set.iter().copied());
        }
        self.hazards.in_flight.push_back((frame, self.submitted + self.recording as u64, set));
    }

    pub(super) fn hazard_check(&mut self, done: u64) {
        while self.hazards.in_flight.front().is_some_and(|f| f.1 <= done) {
            let (frame, _, set) = self.hazards.in_flight.pop_front().unwrap();
            let g = SHARED.lock().unwrap().idles.iter().find(|i| i.0 == frame).map(|i| i.1);
            let Some(g) = g else { continue };
            self.hazards.frames += 1;
            let mut bad = 0;
            for (a, b) in set {
                if watch::cpu_written_since(a, b, g) {
                    bad += 1;
                    let n = self.hazards.counts.entry((a, b)).or_default();
                    *n += 1;
                    if *n == 1 {
                        tracing::info!("[hazard] frame {frame}: {a:08X}-{b:08X} written while its draws were in flight");
                    }
                }
            }
            self.hazards.bad_frames += (bad != 0) as u64;
            if self.hazards.frames % 300 == 0 {
                tracing::info!("[hazard] {} of {} frames, {} ranges", self.hazards.bad_frames, self.hazards.frames, self.hazards.counts.len());
            }
        }
    }
}
