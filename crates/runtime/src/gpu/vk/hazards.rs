//! `ITC_D3D_HAZARDS=1` (diagnostic): does the game write memory that draws
//! still in flight read? D3DDevice_BlockUntilIdle returns before the GPU has
//! drawn the frame (`d3d::short_idle`), so whatever the game writes after it
//! could reach those draws. Two checks per frame, from BlockUntilIdle until
//! the frame's GPU work is known to be done:
//! - pages: ranges the draws read are write-protected; a written page is a
//!   suspect (a neighbour on the same page also counts).
//! - contents: suspects that are vertex data, the only thing the GPU reads
//!   straight from guest memory, are copied at BlockUntilIdle and compared.
//!   A difference is a real hazard (or a write just after the GPU finished:
//!   completion is only noticed at the next batch).

use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

/// The end of D3D's own 1 MB ring (allocated at 0x1A000 by CreateDevice). Its
/// vertices and commands are recycled behind fences the GPU writes.
const RING_END: u32 = 0x11_A000;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub(super) enum Kind {
    Vertex,
    Index,
    Texture,
}

type Range = (u32, u32, Kind);

/// Guest frame and write generation at its BlockUntilIdle, with copies of the
/// suspect vertex ranges.
struct Idle {
    frame: u64,
    generation: u32,
    copies: BTreeMap<Range, Vec<u8>>,
}

struct Shared {
    idles: VecDeque<Idle>,
    /// Ranges drawn from lately.
    recent: BTreeSet<Range>,
    /// Vertex ranges with a written page so far.
    suspects: BTreeSet<Range>,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { idles: VecDeque::new(), recent: BTreeSet::new(), suspects: BTreeSet::new() });

pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_D3D_HAZARDS").is_ok_and(|v| v != "0"))
}

fn contents(r: &Range) -> Vec<u8> {
    let g = crate::memory::physical_to_guest(r.0);
    unsafe { std::slice::from_raw_parts(crate::memory::host(g) as *const u8, (r.1 - r.0) as usize) }.to_vec()
}

/// Guest thread: BlockUntilIdle of guest frame `frame` is about to return.
pub fn idle(frame: u64) {
    let mut s = SHARED.lock().unwrap();
    for &(a, b, _) in &s.recent {
        watch::protect(a, b);
    }
    let copies = s.suspects.iter().map(|r| (*r, contents(r))).collect();
    s.idles.push_back(Idle { frame, generation: watch::snapshot(), copies });
    if s.idles.len() > 64 {
        s.idles.pop_front();
    }
}

#[derive(Default)]
struct Count {
    pages: u64,
    compared: u64,
    changed: u64,
    last: u64,
}

#[derive(Default)]
pub(super) struct Hazards {
    now: BTreeSet<Range>,
    /// Frames whose GPU work isn't known to be done: (frame, last batch, ranges).
    in_flight: VecDeque<(u64, u64, BTreeSet<Range>)>,
    counts: BTreeMap<Range, Count>,
    frames: u64,
    page_frames: u64,
    changed_frames: u64,
}

impl Renderer {
    pub(super) fn hazard_range(&mut self, start: u32, size: u32, kind: Kind) {
        let a = start & 0x1FFF_FFFF;
        if size != 0 && a >= RING_END {
            self.hazards.now.insert((a, a.saturating_add(size).min(0x2000_0000), kind));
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
            let mut s = SHARED.lock().unwrap();
            let Some(i) = s.idles.iter().position(|i| i.frame == frame) else { continue };
            let (generation, copies) = (s.idles[i].generation, std::mem::take(&mut s.idles[i].copies));
            let h = &mut self.hazards;
            h.frames += 1;
            let (mut pages, mut changed) = (false, false);
            for r in set {
                if !watch::cpu_written_since(r.0, r.1, generation) {
                    continue;
                }
                pages = true;
                let c = h.counts.entry(r).or_default();
                c.pages += 1;
                c.last = frame;
                if c.pages == 1 {
                    tracing::info!("[hazard] frame {frame}: {:?} {:08X}-{:08X}: page written in flight", r.2, r.0, r.1);
                }
                if r.2 != Kind::Vertex {
                    continue;
                }
                s.suspects.insert(r);
                if let Some(old) = copies.get(&r) {
                    c.compared += 1;
                    if *old != contents(&r) {
                        changed = true;
                        c.changed += 1;
                        if c.changed == 1 {
                            tracing::warn!("[hazard] frame {frame}: vertices {:08X}-{:08X} CHANGED in flight", r.0, r.1);
                        }
                    }
                }
            }
            h.page_frames += pages as u64;
            h.changed_frames += changed as u64;
            if h.frames % 600 == 0 {
                tracing::info!("[hazard] {} frames: {} with written pages, {} with changed vertices", h.frames, h.page_frames, h.changed_frames);
                for (r, c) in &h.counts {
                    tracing::info!(
                        "[hazard]   {:?} {:08X}-{:08X}: pages {}, compared {}, changed {}, last frame {}",
                        r.2, r.0, r.1, c.pages, c.compared, c.changed, c.last
                    );
                }
            }
        }
    }
}
