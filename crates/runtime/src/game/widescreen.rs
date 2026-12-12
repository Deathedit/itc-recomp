//! 21:9 gameplay: the race and free-roam camera's horizontal field of view.
//!
//! The renderer draws gameplay frames wider in x (`gpu::vk`, "Aspect
//! ratio"); on its own that stretches the picture. Every frame the camera
//! update (sub_820A3978) calls sub_82593500(camera, width, height), which
//! stores the aspect width / height at camera+0x188 and builds the
//! projection with sub_825932E8(camera, &fov, &aspect, ...). While gameplay
//! is widened by `a`, that build sees the main camera's aspect times `a`:
//! the frame squeezes `a` times the field of view into the game's width,
//! which the renderer spreads over the wider image. The stored aspect is put
//! back right after, so nothing else sees it.

use abi::PpcContext;

/// The main camera objects (the second is the alternative camera the
/// game's camera code picks with a flag).
const CAMERAS: [u32; 2] = [0x826B_AC00, 0x826B_AE50];

unsafe extern "C-unwind" {
    fn orig_sub_825932E8(ctx: &mut PpcContext);
}

/// sub_825932E8(camera, &fov, &aspect, ...): builds the camera's projection.
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_825932E8(ctx: &mut PpcContext) {
    let (camera, aspect_at) = (ctx.r[3] as u32, ctx.r[5] as u32);
    let a = crate::gpu::vk::gameplay_widening();
    if a == 1.0 || !CAMERAS.contains(&camera) {
        return unsafe { orig_sub_825932E8(ctx) };
    }
    let aspect = unsafe { crate::memory::ld32(aspect_at) };
    unsafe {
        crate::memory::st32(aspect_at, (f32::from_bits(aspect) * a).to_bits());
        orig_sub_825932E8(ctx);
        crate::memory::st32(aspect_at, aspect);
    }
}
