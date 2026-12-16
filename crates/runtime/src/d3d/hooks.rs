//! The hooked Direct3D functions (`config/hooks.toml`). The generated code
//! calls `sub_X` here; `orig_sub_X` is the guest's own function.

use super::direct::Call;
use super::guest::{Surface, bound_targets, texture_fetch, word};
use super::trace;
use crate::memory::ld32;
use abi::PpcContext;

/// Defines `sub_X` and declares `orig_sub_X` for each hook.
macro_rules! hooks {
    ($($orig:ident => $(#[$m:meta])* fn $name:ident($ctx:ident) $body:block)*) => {
        unsafe extern "C-unwind" { $( fn $orig(ctx: &mut PpcContext); )* }
        $(
            $(#[$m])*
            #[allow(non_snake_case)]
            #[unsafe(no_mangle)]
            pub unsafe extern "C-unwind" fn $name($ctx: &mut PpcContext) { unsafe { $body } }
        )*
    };
}

/// CDevice::KickOff(this): hands the commands so far to the GPU.
const KICK_OFF: u32 = 0x8229_EF48;

fn arg(ctx: &PpcContext, i: usize) -> u32 {
    ctx.r[3 + i] as u32
}

/// Argument slot `i` (from 8) on the caller's stack.
unsafe fn stack_arg(ctx: &PpcContext, i: u32) -> u32 {
    unsafe { ld32((ctx.r[1] as u32).wrapping_add(0x54 + (i - 8) * 8)) }
}

fn caller(ctx: &PpcContext) -> String {
    format!("from {:08X}", ctx.lr as u32)
}

fn rect(p: u32) -> String {
    if p == 0 {
        return "all".into();
    }
    let w = |i: u32| word(p + 4 * i).unwrap_or(0) as i32;
    format!("[{},{} {},{}]", w(0), w(1), w(2), w(3))
}

fn surface(p: u32) -> String {
    Surface::read(p).map_or("none".into(), |s| s.to_string())
}

fn texture(p: u32) -> String {
    texture_fetch(p).map_or("none".into(), |f| {
        let t = format!("{:08X} {:08X} {:08X} {:08X} {:08X} {:08X}", f[0], f[1], f[2], f[3], f[4], f[5]);
        format!("texture {p:08X} ({}x{}, format {}, base {:08X}; {t})", (f[2] & 0x1FFF) + 1, (f[2] >> 13 & 0x1FFF) + 1, f[1] & 0x3F, f[1] & 0xFFFF_F000)
    })
}

/// Frames in flight. StartNewSegment (8229EC00) blocks on the last
/// Present's fence (dev+0x34E4) before the first new segment after a
/// Present, so the GPU finishes frame N before the game records most of
/// frame N+1 and idles while the game starts it (~0.9 ms a race frame at
/// 2x). Waiting on the Present before it instead lets the game record frame
/// N+1 while the GPU draws frame N: 2 by default (notes.md "Two frames in
/// flight"), `ITC_FRAMES_AHEAD=1` the game's own limit, up to 4.
fn frames_ahead(ctx: &mut PpcContext) {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    static PREV: std::sync::Mutex<std::collections::VecDeque<u32>> = std::sync::Mutex::new(std::collections::VecDeque::new());
    let n = *N.get_or_init(|| std::env::var("ITC_FRAMES_AHEAD").ok().and_then(|v| v.parse().ok()).unwrap_or(2).clamp(1, 4));
    if n == 1 || ctx.lr as u32 != 0x8229_ED40 {
        return;
    }
    let fence = arg(ctx, 1);
    if fence != 0 {
        let mut q = PREV.lock().unwrap();
        q.push_back(fence);
        ctx.r[4] = if q.len() >= n { q.pop_front().unwrap() as u64 } else { 0 };
    }
}

hooks! {
    orig_sub_8229E3F0 => fn sub_8229E3F0(ctx) {
        super::submit::submit(ctx, orig_sub_8229E3F0);
    }
    orig_sub_8229E5D0 => fn sub_8229E5D0(ctx) {
        super::submit::cache_flush(ctx, orig_sub_8229E5D0);
    }
    orig_sub_8229E768 => fn sub_8229E768(ctx) {
        super::submit::set_fence(ctx, orig_sub_8229E768);
    }
    orig_sub_8229E908 => fn sub_8229E908(ctx) {
        // CDevice::BlockOnFence(this, fence, type, resource)
        frames_ahead(ctx);
        if trace::on() {
            let t0 = std::time::Instant::now();
            let (fence, kind, res, from) = (arg(ctx, 1), arg(ctx, 2), arg(ctx, 3), caller(ctx));
            orig_sub_8229E908(ctx);
            trace::line(format_args!("BlockOnFence {fence:08X} type {kind} resource {res:08X}: {:.2} ms, {from}", t0.elapsed().as_secs_f64() * 1e3));
            return;
        }
        orig_sub_8229E908(ctx);
    }
    orig_sub_8229E9D0 => fn sub_8229E9D0(ctx) {
        super::submit::callback(ctx, orig_sub_8229E9D0);
    }
    orig_sub_8229F1B0 => fn sub_8229F1B0(ctx) {
        // D3DDevice_BlockUntilIdle(device)
        if crate::gpu::vk::hazards::on() {
            crate::gpu::vk::hazards::idle(trace::frame());
        }
        if super::short_idle() {
            // Everything the CPU side reads has been read once the command
            // processor caught up; the GPU only still reads vertex buffers
            // (ITC_D3D_HAZARDS checks whether the game changes those). So
            // D3D's own buffer is kicked off and the wait ends there.
            let t0 = std::time::Instant::now();
            let saved = (ctx.r[3], ctx.lr);
            abi::call_indirect(ctx, KICK_OFF);
            (ctx.r[3], ctx.lr) = saved;
            if crate::gpu::wait_consumed(std::time::Duration::from_secs(1)) {
                if trace::on() {
                    trace::line(format_args!("BlockUntilIdle (commands read): {:.2} ms, {}", t0.elapsed().as_secs_f64() * 1e3, caller(ctx)));
                }
                return;
            }
            tracing::warn!("[d3d] the command processor didn't catch up in 1 s: waiting for the GPU");
        }
        if trace::on() {
            let (t0, from) = (std::time::Instant::now(), caller(ctx));
            orig_sub_8229F1B0(ctx);
            trace::line(format_args!("BlockUntilIdle: {:.2} ms, {from}", t0.elapsed().as_secs_f64() * 1e3));
            return;
        }
        orig_sub_8229F1B0(ctx);
    }
    orig_sub_8229FC40 => fn sub_8229FC40(ctx) {
        // D3DDevice_ClearF(device, flags, rect, color, z, stencil)
        if trace::on() {
            trace::line(format_args!("ClearF flags {:X} rect {} z {} stencil {}", arg(ctx, 1), rect(arg(ctx, 2)), ctx.f[1], arg(ctx, 5)));
        }
        super::clear::clear(ctx, orig_sub_8229FC40);
    }
    orig_sub_822A04F8 => fn sub_822A04F8(ctx) {
        // D3DDevice_Clear(device, count, rects, flags, color, z, stencil, edram)
        if trace::on() {
            trace::line(format_args!("Clear {} rects {} flags {:X} color {:08X} z {} stencil {}", arg(ctx, 1), rect(arg(ctx, 2)), arg(ctx, 3), arg(ctx, 4), ctx.f[1], arg(ctx, 6)));
        }
        orig_sub_822A04F8(ctx);
    }
    orig_sub_822A0718 => fn sub_822A0718(ctx) {
        // D3DDevice_SynchronizeToPresentationInterval(device)
        if trace::on() {
            trace::line(format_args!("SynchronizeToPresentationInterval, {}", caller(ctx)));
        }
        super::submit::synchronize(ctx, orig_sub_822A0718);
    }
    orig_sub_822A08A0 => fn sub_822A08A0(ctx) {
        // D3DDevice_Swap(device, front buffer, scaler)
        if trace::on() {
            trace::line(format_args!("Swap {}, {}", texture(arg(ctx, 1)), caller(ctx)));
        }
        orig_sub_822A08A0(ctx);
        trace::next_frame();
        super::direct::end_frame(trace::frame());
        if crate::loader::frame_clock() {
            crate::loader::tick_frame_clock(trace::frame());
        }
    }
    orig_sub_822A0F80 => fn sub_822A0F80(ctx) {
        // SetSurfaceClip(device, left, top, right, bottom)
        super::clear::clip(ctx, orig_sub_822A0F80);
    }
    orig_sub_822A3D30 => fn sub_822A3D30(ctx) {
        // D3DDevice_SetRenderTarget(device, index, surface)
        if trace::on() {
            trace::line(format_args!("SetRenderTarget {} {}", arg(ctx, 1), surface(arg(ctx, 2))));
        }
        orig_sub_822A3D30(ctx);
    }
    orig_sub_822A4060 => fn sub_822A4060(ctx) {
        // D3DDevice_SetDepthStencilSurface(device, surface)
        if trace::on() {
            trace::line(format_args!("SetDepthStencil {}", surface(arg(ctx, 1))));
        }
        orig_sub_822A4060(ctx);
    }
    orig_sub_822A54B0 => fn sub_822A54B0(ctx) {
        // LockSurface(texture, array index, level, flags, bits*, row pitch*, slice pitch*)
        if trace::on() {
            trace::line(format_args!("LockSurface {} level {} flags {:X}", texture(arg(ctx, 0)), arg(ctx, 2), arg(ctx, 3)));
        }
        let tex = arg(ctx, 0);
        orig_sub_822A54B0(ctx);
        // A texture resolved on the GPU: D3D has waited for the GPU, now
        // guest memory gets the bytes.
        if let Some(f) = texture_fetch(tex) {
            for addr in [f[1] & 0xFFFF_F000, f[5] & 0xFFFF_F000] {
                if addr != 0 {
                    crate::gpu::vk::lazy::request(addr);
                }
            }
        }
    }
    orig_sub_822A5D08 => fn sub_822A5D08(ctx) {
        // D3DDevice_CreateTexture(width, height, depth, levels, usage, format, pool, type)
        orig_sub_822A5D08(ctx);
    }
    orig_sub_822A5E28 => fn sub_822A5E28(ctx) {
        // D3DDevice_CreateSurface(width, height, format, msaa, parameters)
        let (w, h, f, m, from) = (arg(ctx, 0), arg(ctx, 1), arg(ctx, 2), arg(ctx, 3), caller(ctx));
        orig_sub_822A5E28(ctx);
        if let Some(s) = Surface::read(arg(ctx, 0)) {
            super::surface_created(s.pitch(), s.msaa(), s.target & 0xFFF, h);
        }
        tracing::debug!("[d3d] CreateSurface {w}x{h} format {f:08X} msaa {m}: {}, {from}", surface(arg(ctx, 0)));
    }
    orig_sub_822A6210 => fn sub_822A6210(ctx) {
        // DestroyResource(resource)
        orig_sub_822A6210(ctx);
    }
    orig_sub_822A8A60 => fn sub_822A8A60(ctx) {
        // D3DDevice_SetShaderGPRAllocation(device, flags, vertex, pixel)
        super::clear::gpr_allocation(ctx, orig_sub_822A8A60);
    }
    orig_sub_822ADE30 => fn sub_822ADE30(ctx) {
        // SetPending_RenderStates(device, mask, register, shadow)
        super::state::render_state(ctx, orig_sub_822ADE30);
    }
    orig_sub_822AE070 => fn sub_822AE070(ctx) {
        // SetPending_FetchConstants(device, mask)
        super::state::fetch_constants(ctx, orig_sub_822AE070);
    }
    orig_sub_822AE1D0 => fn sub_822AE1D0(ctx) {
        // SetPending_AluConstants(device, mask, register, shadow)
        super::state::alu_constants(ctx, orig_sub_822AE1D0);
    }
    orig_sub_822AED18 => fn sub_822AED18(ctx) {
        // SetPending_Shaders(device, pending) -> pending
        orig_sub_822AED18(ctx);
    }
    orig_sub_822AFA58 => fn sub_822AFA58(ctx) {
        // D3DDevice_Resolve(device, flags, rect, texture, point, level, slice,
        //   clear color, clear z (f1; slot 8), clear stencil, parameters)
        if trace::on() {
            let (rts, ds) = bound_targets(arg(ctx, 0));
            let flags = arg(ctx, 1);
            let src = if flags & 4 != 0 { ds } else { rts[flags as usize & 3] };
            let p = arg(ctx, 4);
            let point = if p == 0 { (0, 0) } else { (word(p).unwrap_or(0) as i32, word(p + 4).unwrap_or(0) as i32) };
            trace::line(format_args!(
                "Resolve flags {flags:X} {} of {} to {} at {point:?} level {} slice {}, clear z {} stencil {} parameters {:08X}",
                rect(arg(ctx, 2)),
                src.map_or("none".into(), |s| s.to_string()),
                texture(arg(ctx, 3)),
                arg(ctx, 5),
                arg(ctx, 6),
                ctx.f[1],
                stack_arg(ctx, 9),
                stack_arg(ctx, 10),
            ));
        }
        super::clear::resolve(ctx, orig_sub_822AFA58);
    }
    orig_sub_822B6AD8 => fn sub_822B6AD8(ctx) {
        // StartWorkerQueue(device)
        super::tiling::start_queue(ctx, orig_sub_822B6AD8);
    }
    orig_sub_822B6BF8 => fn sub_822B6BF8(ctx) {
        // StopWorkerQueue(device, tiles, flags) -> out of memory
        super::tiling::stop_queue(ctx, orig_sub_822B6BF8);
    }
    orig_sub_825BD8F0 => fn sub_825BD8F0(ctx) {
        // D3DDevice_BeginVertices(device, primitive, count, stride)
        if trace::on() {
            trace::draw(arg(ctx, 2));
        }
        super::direct::draw(ctx, Call::Begin, orig_sub_825BD8F0);
    }
    orig_sub_825BDDC0 => fn sub_825BDDC0(ctx) {
        // D3DDevice_BeginIndexedVertices(device, primitive, base, vertices, indices, ...)
        if trace::on() {
            trace::draw(arg(ctx, 4));
        }
        super::direct::draw(ctx, Call::BeginIndexed, orig_sub_825BDDC0);
    }
    orig_sub_825BE300 => fn sub_825BE300(ctx) {
        // D3DDevice_DrawVertices(device, primitive, start, count)
        if trace::on() {
            trace::draw(arg(ctx, 3));
        }
        super::direct::draw(ctx, Call::Vertices, orig_sub_825BE300);
    }
    orig_sub_825BE708 => fn sub_825BE708(ctx) {
        // D3DDevice_DrawIndexedVertices(device, primitive, base, start, count)
        if trace::on() {
            trace::draw(arg(ctx, 4));
        }
        super::direct::draw(ctx, Call::Indexed, orig_sub_825BE708);
    }
    orig_sub_825BEB80 => fn sub_825BEB80(ctx) {
        // D3DDevice_SetPredication(device, mask)
        if trace::on() {
            trace::line(format_args!("SetPredication {:X}", arg(ctx, 1)));
        }
        orig_sub_825BEB80(ctx);
    }
    orig_sub_825BED08 => fn sub_825BED08(ctx) {
        // D3DDevice_BeginTiling(device, flags, count, rects, clear color, z, stencil)
        tracing::debug!("[d3d] BeginTiling in frame {}: {} tiles, {}", trace::frame(), arg(ctx, 2), caller(ctx));
        if trace::on() {
            let (n, r) = (arg(ctx, 2), arg(ctx, 3));
            let rects: Vec<String> = (0..n.min(16)).map(|i| rect(r + 16 * i)).collect();
            trace::line(format_args!("BeginTiling flags {:X} tiles {} z {}", arg(ctx, 1), rects.join(" "), ctx.f[1]));
        }
        super::tiling::begin(ctx);
        orig_sub_825BED08(ctx);
    }
    orig_sub_825BF200 => fn sub_825BF200(ctx) {
        // D3DDevice_EndTiling(device, resolve flags, rects, texture, clear color, z, stencil, parameters)
        if trace::on() {
            trace::line(format_args!("EndTiling flags {:X} to {}", arg(ctx, 1), texture(arg(ctx, 3))));
        }
        orig_sub_825BF200(ctx);
    }
}
