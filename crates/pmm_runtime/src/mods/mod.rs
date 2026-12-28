pub mod d2d_bitmap_pool;
pub mod display_cache;
pub mod drawbot_accel;
pub mod drawbot_display_list;
pub mod external_loader;
pub mod gpu_timeline;
pub mod redraw_coalescer;
pub mod smooth_timeline;
pub mod stack_profiler;
pub mod text_layout_cache;

use pmm_core::Mod;

/// Returns all built-in mods managed by PremiereModManager.
/// To add a new mod: create `mods/my_mod.rs` implementing `Mod` and push it here!
pub fn all_mods() -> Vec<Box<dyn Mod>> {
    vec![
        Box::new(redraw_coalescer::RedrawCoalescerMod),
        Box::new(display_cache::DisplayCacheMod),
        Box::new(text_layout_cache::TextLayoutCacheMod),
        Box::new(d2d_bitmap_pool::D2DBitmapPoolMod),
        Box::new(drawbot_accel::DrawbotAccelMod),
        Box::new(drawbot_display_list::DrawbotDisplayListMod),
        Box::new(gpu_timeline::GpuTimelineMod),
        Box::new(smooth_timeline::SmoothTimelineMod),
        Box::new(stack_profiler::StackProfilerMod),
    ]
}
