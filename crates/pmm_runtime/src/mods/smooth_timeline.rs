#![allow(non_snake_case)]

use crate::mods::{drawbot_display_list, gpu_timeline, redraw_coalescer};
use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::win32::*;
use pmm_core::{log_line, Mod, ModContext};
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::time::Instant;

pub const EASE_TIMER_ID: usize = 0x504D_4D31; // "PMM1"

// Unique 32-byte AOB signatures verified against Adobe Premiere Pro 2027 `.text`
// (zero hardcoded RVAs — survives Premiere Pro updates!).
const SIG_SET_ZOOM: &str =
    "48 89 5C 24 10 56 57 41 56 48 83 EC 40 48 8B 81 B8 00 00 00 48 8B F1 48 81 C1 B8 00 00 00 49 8B";
const SIG_SET_VIEW_RANGE: &str =
    "48 89 5C 24 10 C5 FB 11 54 24 18 55 56 57 48 83 EC 50 41 0F B6 E9 48 8B DA 48 8B F9 80 B9 E8 01";
// TrackSectionScrollModel::VerticalScroll (+0x2209A990, 14-byte RIP-free prologue, 1 unique hit in .text)
const SIG_VERTICAL_SCROLL: &str =
    "40 57 41 57 48 83 EC 38 48 8B F9 44 8B FA 48 8B 89 80 00 00 00 48 85 C9 0F 84 CC 00 00 00 E8 ?? ?? ?? ?? 84 C0 0F 84 BF 00 00 00";

type FnSetZoom = unsafe extern "system" fn(*mut c_void, *const f64, *const i64);
type FnSetViewRange = unsafe extern "system" fn(*mut c_void, i64, f64, u8, u8);
type FnVerticalScroll = unsafe extern "system" fn(*mut c_void, i32) -> u8;

static TRAMP_SET_ZOOM: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_SET_VIEW_RANGE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_VERTICAL_SCROLL: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static VSCROLL_DIAG_LOGGED: AtomicBool = AtomicBool::new(false);

pub static IN_WHEEL_DISPATCH: AtomicBool = AtomicBool::new(false);
pub static KEY_HANDLED_NAV: AtomicBool = AtomicBool::new(false);
pub static WHEEL_HANDLED_H_OR_Z: AtomicBool = AtomicBool::new(false);
static MIDDLE_PAN_ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_VIEW_PTR: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ACTIVE_WHEEL_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

#[inline]
pub fn set_middle_pan_enabled(enabled: bool) {
    MIDDLE_PAN_ENABLED.store(enabled, Ordering::Release);
}

#[inline]
pub fn is_middle_pan_enabled() -> bool {
    MIDDLE_PAN_ENABLED.load(Ordering::Acquire)
}

#[inline]
pub fn is_middle_pan_active() -> bool {
    ANIM.try_with(|cell| {
        cell.try_borrow()
            .map(|st| st.middle_pan_active)
            .unwrap_or(false)
    })
    .unwrap_or(false)
}

#[inline]
fn sc_min() -> f64 {
    1e-7
}

#[inline]
fn sc_max() -> f64 {
    100.0
}

#[inline]
fn resolve_timeline_hwnd() -> HWND {
    let h = drawbot_display_list::timeline_hwnd();
    if !h.is_null() {
        return h;
    }
    ACTIVE_WHEEL_HWND.load(Ordering::Acquire)
}

pub fn set_active_wheel_hwnd(hwnd: HWND) {
    ACTIVE_WHEEL_HWND.store(hwnd, Ordering::Release);
    gpu_timeline::set_timeline_parent_hwnd(hwnd);
}

/// Returns the current on-screen GPU camera `(start_tick, zoom_scale)` whenever any 144 FPS
/// animation or Hand Tool drag is actively driving the GPU pyramid (used to prevent partial
/// playback Playhead repaints from flashing at shifted pre-capture coordinates).
pub fn current_gpu_pose() -> Option<(f64, f64)> {
    ANIM.try_with(|cell| {
        let Ok(st) = cell.try_borrow() else {
            return None;
        };
        if st.sb_drag_active && st.sb_drag_scale > 0.0 {
            let lbtn = unsafe { (GetKeyState(VK_LBUTTON) as u16 & 0x8000) != 0 };
            if lbtn {
                return Some((st.sb_drag_cur_start, st.sb_drag_scale));
            }
        }
        if st.drag_active && st.drag_scale > 0.0 {
            let vk = if st.middle_pan_active {
                VK_MBUTTON
            } else {
                VK_LBUTTON
            };
            let btn_held = unsafe { (GetKeyState(vk) as u16 & 0x8000) != 0 };
            if btn_held {
                return Some((st.drag_cur_tick, st.drag_scale));
            }
        }
        if !st.gpu_active || st.last_input.elapsed().as_millis() > 600 {
            return None;
        }
        if st.vscroll_active && st.vscroll_zoom_scale > 0.0 {
            Some((st.vscroll_start_tick, st.vscroll_zoom_scale))
        } else if st.kzoom_active {
            Some((st.kzoom_cur_start, st.kzoom_cur_log.exp()))
        } else if st.glide_active {
            Some((st.glide_cur_start, st.glide_cur_scale))
        } else if st.zoom_active {
            Some((st.zoom_cur_start_tick, st.zoom_cur_log.exp()))
        } else if st.scroll_active {
            Some((st.scroll_cur_tick, st.scroll_scale))
        } else {
            None
        }
    })
    .unwrap_or(None)
}

/// Returns the active 144 FPS vertical track scroll pose `(band_top, band_bot, cur_offset_px, start_tick, zoom_scale)`.
pub fn current_vscroll_pose() -> Option<(f32, f32, f32, f64, f64)> {
    ANIM.try_with(|cell| {
        let Ok(st) = cell.try_borrow() else {
            return None;
        };
        if !st.vscroll_active || !st.gpu_active || st.last_input.elapsed().as_millis() > 600 {
            return None;
        }
        Some((
            st.vscroll_band_top,
            st.vscroll_band_bot,
            st.vscroll_cur_offset,
            st.vscroll_start_tick,
            st.vscroll_zoom_scale,
        ))
    })
    .unwrap_or(None)
}

struct AnimState {
    timer_hwnd: usize,
    last_tick: Instant,
    last_input: Instant,
    gpu_active: bool,
    zoom_active: bool,
    zoom_view: usize,
    zoom_cur_log: f64,
    zoom_target_log: f64,
    zoom_anchor_tick: i64,
    zoom_anchor_px: f64,
    zoom_cur_start_tick: f64,
    scroll_active: bool,
    scroll_view: usize,
    scroll_cur_tick: f64,
    scroll_target_tick: f64,
    scroll_scale: f64,
    kzoom_active: bool,
    kzoom_view: usize,
    kzoom_cur_start: f64,
    kzoom_cur_log: f64,
    kzoom_target_log: f64,
    kzoom_focus_tick: f64,
    kzoom_center_px: f64,
    kzoom_clamped_zero: bool,
    calibrated_center_px: f64,
    glide_active: bool,
    glide_view: usize,
    glide_u: f64,
    glide_start_0: f64,
    glide_start_1: f64,
    glide_scale_0: f64,
    glide_scale_1: f64,
    glide_cur_start: f64,
    glide_cur_scale: f64,
    drag_active: bool,
    middle_pan_active: bool,
    drag_view: usize,
    drag_hwnd: usize,
    drag_anchor_x: i32,
    drag_anchor_tick: f64,
    drag_cur_tick: f64,
    drag_scale: f64,
    drag_vel_tps: f64,
    drag_last_move: Instant,
    drag_last_present: Instant,
    sb_drag_active: bool,
    sb_drag_view: usize,
    sb_drag_hwnd: usize,
    sb_drag_down_x: i32,
    sb_drag_start_0: f64,
    sb_drag_end_0: f64,
    sb_drag_cur_start: f64,
    sb_drag_scale: f64,
    sb_drag_last_present: Instant,
    vscroll_active: bool,
    vscroll_section: usize,
    vscroll_view: usize,
    vscroll_hwnd: usize,
    vscroll_band_top: f32,
    vscroll_band_bot: f32,
    vscroll_cur_offset: f32,
    vscroll_target_offset: f32,
    vscroll_premiere_offset: f32,
    vscroll_min_offset: f32,
    vscroll_max_offset: f32,
    vscroll_start_tick: f64,
    vscroll_zoom_scale: f64,
    in_callback: bool,
}

impl Default for AnimState {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            timer_hwnd: 0,
            last_tick: now,
            last_input: now,
            gpu_active: false,
            zoom_active: false,
            zoom_view: 0,
            zoom_cur_log: 0.0,
            zoom_target_log: 0.0,
            zoom_anchor_tick: 0,
            zoom_anchor_px: 0.0,
            zoom_cur_start_tick: 0.0,
            scroll_active: false,
            scroll_view: 0,
            scroll_cur_tick: 0.0,
            scroll_target_tick: 0.0,
            scroll_scale: 0.0,
            kzoom_active: false,
            kzoom_view: 0,
            kzoom_cur_start: 0.0,
            kzoom_cur_log: 0.0,
            kzoom_target_log: 0.0,
            kzoom_focus_tick: 0.0,
            kzoom_center_px: 0.0,
            kzoom_clamped_zero: false,
            calibrated_center_px: 0.0,
            glide_active: false,
            glide_view: 0,
            glide_u: 0.0,
            glide_start_0: 0.0,
            glide_start_1: 0.0,
            glide_scale_0: 0.0,
            glide_scale_1: 0.0,
            glide_cur_start: 0.0,
            glide_cur_scale: 0.0,
            drag_active: false,
            middle_pan_active: false,
            drag_view: 0,
            drag_hwnd: 0,
            drag_anchor_x: 0,
            drag_anchor_tick: 0.0,
            drag_cur_tick: 0.0,
            drag_scale: 0.0,
            drag_vel_tps: 0.0,
            drag_last_move: now,
            drag_last_present: now,
            sb_drag_active: false,
            sb_drag_view: 0,
            sb_drag_hwnd: 0,
            sb_drag_down_x: 0,
            sb_drag_start_0: 0.0,
            sb_drag_end_0: 0.0,
            sb_drag_cur_start: 0.0,
            sb_drag_scale: 0.0,
            sb_drag_last_present: now,
            vscroll_active: false,
            vscroll_section: 0,
            vscroll_view: 0,
            vscroll_hwnd: 0,
            vscroll_band_top: 0.0,
            vscroll_band_bot: 0.0,
            vscroll_cur_offset: 0.0,
            vscroll_target_offset: 0.0,
            vscroll_premiere_offset: 0.0,
            vscroll_min_offset: f32::NEG_INFINITY,
            vscroll_max_offset: f32::INFINITY,
            vscroll_start_tick: 0.0,
            vscroll_zoom_scale: 0.0,
            in_callback: false,
        }
    }
}

impl AnimState {
    /// Returns the exact on-screen GPU camera `(start_tick, zoom_scale)` if any smooth animation
    /// is active for `view`, so switching modes or reversing direction never teleports to Premiere's
    /// stale/pre-captured `TimelineView` state.
    #[inline]
    fn current_visual_pose(&self, view: usize) -> Option<(f64, f64)> {
        if !self.gpu_active {
            return None;
        }
        if self.kzoom_active && self.kzoom_view == view {
            Some((self.kzoom_cur_start, self.kzoom_cur_log.exp()))
        } else if self.glide_active && self.glide_view == view {
            Some((self.glide_cur_start, self.glide_cur_scale))
        } else if self.zoom_active && self.zoom_view == view {
            Some((self.zoom_cur_start_tick, self.zoom_cur_log.exp()))
        } else if self.scroll_active && self.scroll_view == view {
            Some((self.scroll_cur_tick, self.scroll_scale))
        } else {
            None
        }
    }

    #[inline]
    fn apply_bounds(&mut self, res: &DriveResult) {
        if let Some(max_sc) = res.clamped_max_scale {
            let max_log = max_sc.ln();
            if self.zoom_active && self.zoom_target_log > max_log {
                self.zoom_target_log = max_log;
            }
            if self.kzoom_active && self.kzoom_target_log > max_log {
                self.kzoom_target_log = max_log;
            }
        }
        if let Some(min_sc) = res.clamped_min_scale {
            let min_log = min_sc.ln();
            if self.zoom_active && self.zoom_target_log < min_log {
                self.zoom_target_log = min_log;
            }
            if self.kzoom_active && self.kzoom_target_log < min_log {
                self.kzoom_target_log = min_log;
            }
        }
        if let Some(max_st) = res.clamped_max_start {
            if self.scroll_active && self.scroll_target_tick > max_st {
                self.scroll_target_tick = max_st;
            }
        }
    }
}

thread_local! {
    static ANIM: RefCell<AnimState> = RefCell::new(AnimState::default());
}

fn ensure_timer(st: &mut AnimState) {
    let hwnd = resolve_timeline_hwnd();
    if hwnd.is_null() {
        return;
    }
    ACTIVE_WHEEL_HWND.store(hwnd, Ordering::Release);
    unsafe {
        if IsWindow(hwnd) != 0 {
            st.timer_hwnd = hwnd as usize;
            st.last_tick = Instant::now();
            st.last_input = Instant::now();
            // 7 ms (~144 Hz) when GPU timeline is driving, 8 ms fallback
            SetTimer(hwnd, EASE_TIMER_ID, 7, null());
        }
    }
}

pub fn on_destroy() {
    ACTIVE_WHEEL_HWND.store(null_mut(), Ordering::Release);
    let _ = ANIM.try_with(|cell| {
        if let Ok(mut st) = cell.try_borrow_mut() {
            if st.timer_hwnd != 0 {
                let h = st.timer_hwnd as HWND;
                st.timer_hwnd = 0;
                unsafe {
                    if IsWindow(h) != 0 {
                        KillTimer(h, EASE_TIMER_ID);
                    }
                }
            }
            st.gpu_active = false;
            st.zoom_active = false;
            st.scroll_active = false;
            st.kzoom_active = false;
            st.glide_active = false;
            if st.middle_pan_active {
                st.middle_pan_active = false;
                unsafe {
                    ReleaseCapture();
                }
            }
            st.drag_active = false;
            st.sb_drag_active = false;
            st.vscroll_active = false;
            st.zoom_view = 0;
            st.scroll_view = 0;
            st.kzoom_view = 0;
            st.glide_view = 0;
            st.drag_view = 0;
            st.drag_hwnd = 0;
            st.sb_drag_view = 0;
            st.sb_drag_hwnd = 0;
            st.vscroll_section = 0;
            st.vscroll_view = 0;
            st.vscroll_hwnd = 0;
        }
    });
}

/// Finishes an active GPU-accelerated Hand Tool pan on WM_LBUTTONUP.
/// If released while moving (flick), smoothly glides to rest with inertia at 144 FPS;
/// otherwise commits immediately at the exact drop point.
/// Returns `true` if a GPU drag was active.
pub unsafe fn finish_drag() -> bool {
    enum DragFinish {
        None,
        Coasting,
        CommitNow(*mut c_void, HWND, i64, f64),
    }

    let action = ANIM
        .try_with(|cell| {
            let mut st = cell.borrow_mut();
            if st.sb_drag_active {
                st.sb_drag_active = false;
                drawbot_display_list::clear_sb_drag_visual();
                let view = st.sb_drag_view as *mut c_void;
                let hwnd = st.sb_drag_hwnd as HWND;
                let cur_tick = st.sb_drag_cur_start.max(0.0);
                let scale = st.sb_drag_scale;
                st.sb_drag_view = 0;
                st.sb_drag_hwnd = 0;
                if view.is_null() || !(scale > 0.0 && scale.is_finite()) {
                    return DragFinish::None;
                }
                // Exact 1:1 drop on scrollbar / zoom-handle release (no flick inertia)
                return DragFinish::CommitNow(view, hwnd, cur_tick.round() as i64, scale);
            }
            if !st.drag_active {
                return DragFinish::None;
            }
            st.drag_active = false;
            let view = st.drag_view as *mut c_void;
            let hwnd = st.drag_hwnd as HWND;
            let cur_tick = st.drag_cur_tick.max(0.0);
            let scale = st.drag_scale;
            let vel = st.drag_vel_tps;
            let since_move_ms = Instant::now().duration_since(st.drag_last_move).as_millis();
            st.drag_view = 0;
            st.drag_hwnd = 0;
            st.drag_vel_tps = 0.0;

            if view.is_null() || !(scale > 0.0 && scale.is_finite()) {
                return DragFinish::None;
            }

            let ticks_per_px = scale * gpu_timeline::TICKS_PER_SEC;
            let vel_px_s = if ticks_per_px > 0.0 {
                vel / ticks_per_px
            } else {
                0.0
            };

            // Flick inertia: only glide when released mid-motion (> 180 px/s within 65 ms of last move)
            if since_move_ms < 65 && vel_px_s.abs() > 180.0 && !hwnd.is_null() {
                let mut rc = RECT::default();
                let vw = if GetClientRect(hwnd, &mut rc) != 0 {
                    (rc.right - rc.left).max(400) as f64
                } else {
                    1400.0
                };
                let max_coast = vw * 2.2 * ticks_per_px;
                let coast = (vel * 0.14).clamp(-max_coast, max_coast);
                let target = (cur_tick + coast).max(0.0);
                if (target - cur_tick).abs() > ticks_per_px * 4.0 {
                    st.zoom_active = false;
                    st.kzoom_active = false;
                    st.glide_active = false;
                    st.scroll_active = true;
                    st.scroll_view = view as usize;
                    st.scroll_cur_tick = cur_tick;
                    st.scroll_target_tick = target;
                    st.scroll_scale = scale;
                    st.gpu_active = true;
                    ACTIVE_WHEEL_HWND.store(hwnd, Ordering::Release);
                    ensure_timer(&mut st);
                    return DragFinish::Coasting;
                }
            }

            DragFinish::CommitNow(view, hwnd, cur_tick.round() as i64, scale)
        })
        .unwrap_or(DragFinish::None);

    match action {
        DragFinish::None => false,
        DragFinish::Coasting => true,
        DragFinish::CommitNow(view, hwnd, tick, scale) => {
            redraw_coalescer::clear_burst();
            let p = TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire);
            if !p.is_null() {
                let tramp: FnSetViewRange = std::mem::transmute(p);
                let _ = ANIM.try_with(|c| c.borrow_mut().in_callback = true);
                tramp(view, tick, scale, 1, 0);
                if drawbot_display_list::is_enabled() && !hwnd.is_null() && IsWindow(hwnd) != 0 {
                    InvalidateRect(hwnd, null(), 0);
                }
                drawbot_display_list::flush_deferred_playhead(view);
                let _ = ANIM.try_with(|c| c.borrow_mut().in_callback = false);
            } else if drawbot_display_list::is_enabled() && !hwnd.is_null() && IsWindow(hwnd) != 0 {
                InvalidateRect(hwnd, null(), 0);
            }
            true
        }
    }
}

unsafe fn commit_vscroll_if_active(sync_paint: bool) {
    let pending = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        if !st.vscroll_active {
            return None;
        }
        st.vscroll_active = false;
        let sec = st.vscroll_section as *mut c_void;
        let view = st.vscroll_view as *mut c_void;
        let hwnd = st.vscroll_hwnd as HWND;
        let delta = (st.vscroll_cur_offset - st.vscroll_premiere_offset).round() as i32;
        st.vscroll_section = 0;
        st.vscroll_view = 0;
        st.vscroll_hwnd = 0;
        st.vscroll_cur_offset = 0.0;
        st.vscroll_target_offset = 0.0;
        st.vscroll_premiere_offset = 0.0;
        st.vscroll_min_offset = f32::NEG_INFINITY;
        st.vscroll_max_offset = f32::INFINITY;
        if !st.zoom_active && !st.scroll_active && !st.kzoom_active && !st.glide_active {
            st.gpu_active = false;
            if st.timer_hwnd != 0 {
                let h = st.timer_hwnd as HWND;
                st.timer_hwnd = 0;
                if IsWindow(h) != 0 {
                    KillTimer(h, EASE_TIMER_ID);
                }
            }
        }
        Some((sec, view, hwnd, delta))
    });

    if let Some((sec, view, hwnd, delta)) = pending {
        redraw_coalescer::clear_burst();
        drawbot_display_list::clear_vscroll_tiles();
        drawbot_display_list::invalidate_pyramid();
        let p = TRAMP_VERTICAL_SCROLL.load(Ordering::Acquire);
        ANIM.with(|c| c.borrow_mut().in_callback = true);
        if delta != 0 && !sec.is_null() && !p.is_null() {
            let tramp: FnVerticalScroll = std::mem::transmute(p);
            let _ = tramp(sec, delta);
        }
        if !hwnd.is_null() && IsWindow(hwnd) != 0 {
            InvalidateRect(hwnd, null(), 0);
            if sync_paint {
                UpdateWindow(hwnd);
            }
        }
        if !view.is_null() {
            drawbot_display_list::flush_deferred_playhead(view);
        }
        ANIM.with(|c| c.borrow_mut().in_callback = false);
    }
}

pub fn cancel_animations() {
    unsafe { commit_vscroll_if_active(false) };
    let commit: Option<(*mut c_void, i64, f64)> = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        let out = if st.gpu_active {
            if st.kzoom_active && st.kzoom_view != 0 {
                Some((
                    st.kzoom_view as *mut c_void,
                    st.kzoom_cur_start.round().max(0.0) as i64,
                    st.kzoom_cur_log.exp(),
                ))
            } else if st.glide_active && st.glide_view != 0 {
                Some((
                    st.glide_view as *mut c_void,
                    st.glide_cur_start.round().max(0.0) as i64,
                    st.glide_cur_scale,
                ))
            } else if st.zoom_active && st.zoom_view != 0 {
                Some((
                    st.zoom_view as *mut c_void,
                    st.zoom_cur_start_tick.round().max(0.0) as i64,
                    st.zoom_cur_log.exp(),
                ))
            } else if st.scroll_active && st.scroll_view != 0 {
                Some((
                    st.scroll_view as *mut c_void,
                    st.scroll_cur_tick.round().max(0.0) as i64,
                    st.scroll_scale,
                ))
            } else {
                None
            }
        } else {
            None
        };
        st.gpu_active = false;
        st.zoom_active = false;
        st.scroll_active = false;
        st.kzoom_active = false;
        st.glide_active = false;
        let release_cap = if st.middle_pan_active {
            st.middle_pan_active = false;
            true
        } else {
            false
        };
        st.drag_active = false;
        st.sb_drag_active = false;
        drawbot_display_list::clear_sb_drag_visual();
        if release_cap {
            unsafe {
                ReleaseCapture();
            }
        }
        if st.timer_hwnd != 0 {
            let h = st.timer_hwnd as HWND;
            st.timer_hwnd = 0;
            unsafe {
                if IsWindow(h) != 0 {
                    KillTimer(h, EASE_TIMER_ID);
                }
            }
        }
        out
    });

    unsafe {
        if let Some((view, tick, scale)) = commit {
            redraw_coalescer::clear_burst();
            let p = TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire);
            if !p.is_null() {
                let tramp: FnSetViewRange = std::mem::transmute(p);
                ANIM.with(|c| c.borrow_mut().in_callback = true);
                tramp(view, tick, scale, 1, 1);
                drawbot_display_list::flush_deferred_playhead(view);
                ANIM.with(|c| c.borrow_mut().in_callback = false);
            }
        }
        // Always-On Mode: keep GPU timeline visible and flicker-free via WS_CLIPCHILDREN!
    }
}

#[derive(Default)]
struct DriveResult {
    rendered: bool,
    precaptured: bool,
    clamped_max_scale: Option<f64>,
    clamped_min_scale: Option<f64>,
    clamped_max_start: Option<f64>,
}

unsafe fn drive_display_list_frame(
    hwnd: HWND,
    view: *mut c_void,
    cur_start: f64,
    cur_scale: f64,
    target_start: f64,
    target_scale: f64,
    anchor_px: f64,
) -> DriveResult {
    let mut res = DriveResult::default();
    if !drawbot_display_list::is_enabled() {
        return res;
    }
    if !view.is_null() && !hwnd.is_null() {
        if let Some((cap_start, cap_scale)) = drawbot_display_list::compute_silent_precapture(
            hwnd,
            target_start,
            target_scale,
            anchor_px,
        ) {
            let tramp_p = TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire);
            if !tramp_p.is_null() {
                let tramp: FnSetViewRange = std::mem::transmute(tramp_p);
                drawbot_display_list::set_silent_replay_pose(Some((cur_start, cur_scale)));
                // Pass redraw=0 so Premiere updates its view model without triggering a stale
                // partial UI_DrawNow() before our full-client silent tile capture below!
                tramp(view, cap_start, cap_scale, 1, 0);
                // Sync ground-truth Premiere view state (already clamped by SetViewRange) before UpdateWindow!
                let actual_start = *((view as *const u8).add(0x1C8) as *const i64);
                let actual_scale = *((view as *const u8).add(0x1D0) as *const f64);
                if cap_scale > 0.0 && actual_scale > 0.0 && actual_scale.is_finite() {
                    if actual_scale < cap_scale * 0.99 {
                        res.clamped_max_scale = Some(actual_scale);
                    } else if actual_scale > cap_scale * 1.01 {
                        res.clamped_min_scale = Some(actual_scale);
                    }
                    if cap_start > 10_000
                        && actual_start < cap_start - 10_000
                        && (actual_scale - cap_scale).abs() <= cap_scale * 0.01
                    {
                        res.clamped_max_start = Some(actual_start as f64);
                    }
                }
                drawbot_display_list::notify_view_state(view, actual_start, actual_scale);
                InvalidateRect(hwnd, null(), 0);
                UpdateWindow(hwnd);
                drawbot_display_list::set_silent_replay_pose(None);
                res.precaptured = true;
                if drawbot_display_list::take_silent_presented() {
                    res.rendered = true;
                    return res;
                }
                res.rendered = drawbot_display_list::replay_gpu_frame(hwnd, cur_start, cur_scale);
                return res;
            }
        }
    }
    res.rendered = drawbot_display_list::replay_gpu_frame(hwnd, cur_start, cur_scale);
    res
}

/// Resolves the exact client-coordinate vertical band `[band_top, band_bot]` for a `TrackTypeViewArea`
/// section (Video, Audio, Captions) by calling `UI_Node::GetParentRect` (vtable slot `[7]`) on
/// `TimelineView + 0x170` (`TrackViewArea`) and on `section`.
unsafe fn resolve_section_band(section: *mut c_void) -> Option<(f32, f32, *mut c_void)> {
    let (vh, track_b, view) = drawbot_display_list::current_timeline_layout_info()?;
    if section.is_null() || view.is_null() || vh < 120.0 {
        return None;
    }
    let track_view_area = *((view as *const u8).add(0x170) as *const *mut c_void);
    if (track_view_area as usize) < 0x10000 {
        return None;
    }
    let tv_vtbl = *(track_view_area as *const *const *const c_void);
    let sec_vtbl = *(section as *const *const *const c_void);
    if (tv_vtbl as usize) < 0x10000 || (sec_vtbl as usize) < 0x10000 {
        return None;
    }

    type FnGetParentRect = unsafe extern "system" fn(*mut c_void, *mut [i32; 4]) -> *mut [i32; 4];
    let tv_get_rect: FnGetParentRect = std::mem::transmute(*tv_vtbl.add(7));
    let sec_get_rect: FnGetParentRect = std::mem::transmute(*sec_vtbl.add(7));
    let mut tv_rc = [0i32; 4];
    let mut sec_rc = [0i32; 4];
    tv_get_rect(track_view_area, &mut tv_rc);
    sec_get_rect(section, &mut sec_rc);

    let vp_h = *((section as *const u8).add(0xF0) as *const i32);
    let tv_h = if (tv_rc[3] - track_b as i32).abs() <= 12 && tv_rc[1] > 20 {
        (tv_rc[3] - tv_rc[1]).max(64)
    } else {
        tv_rc[3].max(64)
    };
    let tv_top = if tv_rc[1] >= 28 && tv_rc[1] < 220 {
        tv_rc[1] as f32
    } else {
        (track_b - tv_h as f32).max(52.0)
    };

    let sec_y = sec_rc[1] as f32;
    let sec_h = if sec_rc[1] > 0 && ((sec_rc[3] - sec_rc[1]) - vp_h).abs() <= 24 {
        (sec_rc[3] - sec_rc[1]) as f32
    } else if (sec_rc[3] - vp_h).abs() <= 24 {
        sec_rc[3] as f32
    } else if vp_h >= 24 && vp_h <= 3000 {
        vp_h as f32
    } else {
        let d = sec_rc[3] - sec_rc[1];
        if d >= 24 {
            d as f32
        } else {
            sec_rc[3] as f32
        }
    };

    let band_top = (tv_top + sec_y).clamp(52.0, track_b - 24.0);
    let band_bot = (band_top + sec_h).clamp(band_top + 24.0, track_b);

    if !VSCROLL_DIAG_LOGGED.swap(true, Ordering::Relaxed) {
        log_line(
            "vscroll_diag",
            &format!(
                "Resolved section band: tv_rc={:?} sec_rc={:?} vp_h={} track_b={:.1} => band=({:.1}..{:.1})",
                tv_rc, sec_rc, vp_h, track_b, band_top, band_bot
            ),
        );
    }

    if band_bot - band_top < 24.0 {
        return None;
    }
    Some((band_top, band_bot, view))
}

#[derive(Default)]
struct VDriveResult {
    rendered: bool,
    new_premiere_offset: f32,
    clamped_min_offset: Option<f32>,
    clamped_max_offset: Option<f32>,
}

unsafe fn drive_vscroll_frame(
    hwnd: HWND,
    section: *mut c_void,
    band_top: f32,
    band_bot: f32,
    cur_offset: f32,
    target_offset: f32,
    premiere_offset: f32,
    start_tick: f64,
    zoom_scale: f64,
    bypass_cooldown: bool,
) -> VDriveResult {
    let mut res = VDriveResult {
        rendered: false,
        new_premiere_offset: premiere_offset,
        clamped_min_offset: None,
        clamped_max_offset: None,
    };
    if !drawbot_display_list::is_enabled() || hwnd.is_null() || section.is_null() {
        return res;
    }
    if let Some(desired_cap_offset) = drawbot_display_list::compute_vscroll_precapture(
        hwnd,
        band_top,
        band_bot,
        target_offset,
        bypass_cooldown,
    ) {
        let req_delta = (desired_cap_offset - premiere_offset).round() as i32;
        if req_delta != 0 {
            let tramp_p = TRAMP_VERTICAL_SCROLL.load(Ordering::Acquire);
            if !tramp_p.is_null() {
                let tramp: FnVerticalScroll = std::mem::transmute(tramp_p);
                let pose = (band_top, band_bot, cur_offset, start_tick, zoom_scale);
                drawbot_display_list::set_silent_vscroll_pose(Some(pose), None);
                let raw_before = *((section as *const u8).add(0x104) as *const i32);
                let _ = tramp(section, req_delta);
                let raw_after = *((section as *const u8).add(0x104) as *const i32);
                let actual_mag = (raw_after - raw_before).abs();
                let actual_delta = actual_mag * req_delta.signum();
                let new_off = premiere_offset + actual_delta as f32;
                res.new_premiere_offset = new_off;

                if actual_mag < req_delta.abs() {
                    if req_delta < 0 {
                        res.clamped_min_offset = Some(new_off);
                    } else {
                        res.clamped_max_offset = Some(new_off);
                    }
                }

                if actual_delta != 0 {
                    let eff_cur = cur_offset.clamp(
                        res.clamped_min_offset.unwrap_or(f32::NEG_INFINITY),
                        res.clamped_max_offset.unwrap_or(f32::INFINITY),
                    );
                    let eff_pose = (band_top, band_bot, eff_cur, start_tick, zoom_scale);
                    drawbot_display_list::set_silent_vscroll_pose(Some(eff_pose), Some(new_off));
                    InvalidateRect(hwnd, null(), 0);
                    UpdateWindow(hwnd);
                    drawbot_display_list::set_silent_vscroll_pose(None, None);
                    if drawbot_display_list::take_silent_presented() {
                        res.rendered = true;
                        return res;
                    }
                } else {
                    drawbot_display_list::set_silent_vscroll_pose(None, None);
                    if bypass_cooldown && new_off.abs() < 0.5 {
                        // Already at top/bottom boundary on first notch — don't draw a shifted frame!
                        res.rendered = true;
                        return res;
                    }
                }
            }
        }
    }
    let eff_cur = cur_offset.clamp(
        res.clamped_min_offset.unwrap_or(f32::NEG_INFINITY),
        res.clamped_max_offset.unwrap_or(f32::INFINITY),
    );
    res.rendered = drawbot_display_list::replay_gpu_vscroll_frame(
        hwnd,
        band_top,
        band_bot,
        eff_cur,
        start_tick,
        zoom_scale,
    );
    res
}

unsafe extern "system" fn hook_VerticalScroll(this: *mut c_void, delta_px: i32) -> u8 {
    let tramp: FnVerticalScroll =
        std::mem::transmute(TRAMP_VERTICAL_SCROLL.load(Ordering::Acquire));
    if crate::is_shutting_down()
        || this.is_null()
        || delta_px == 0
        || !IN_WHEEL_DISPATCH.load(Ordering::Relaxed)
        || !drawbot_display_list::is_enabled()
    {
        return tramp(this, delta_px);
    }

    let in_cb = ANIM.with(|c| c.borrow().in_callback);
    if in_cb {
        return tramp(this, delta_px);
    }

    let hwnd = resolve_timeline_hwnd();
    if hwnd.is_null() || IsWindow(hwnd) == 0 {
        return tramp(this, delta_px);
    }

    // If switching sections (e.g. Video -> Audio mid-flight) or transitioning from a horizontal
    // animation, commit cleanly first so vtiles[0] reflects the exact up-to-date frame.
    let (need_commit_h, need_commit_other_v) = ANIM.with(|cell| {
        let st = cell.borrow();
        let other_v = st.vscroll_active && st.vscroll_section != this as usize;
        let other_h = st.gpu_active && !st.vscroll_active;
        (other_h, other_v)
    });
    if need_commit_other_v {
        commit_vscroll_if_active(true);
    } else if need_commit_h {
        cancel_animations();
        InvalidateRect(hwnd, null(), 0);
        UpdateWindow(hwnd);
    }

    let Some((band_top, band_bot, view)) = resolve_section_band(this) else {
        return tramp(this, delta_px);
    };

    let start_tick = *((view as *const u8).add(0x1C8) as *const i64) as f64;
    let zoom_scale = *((view as *const u8).add(0x1D0) as *const f64);
    if !(zoom_scale > 0.0 && zoom_scale.is_finite()) {
        return tramp(this, delta_px);
    }

    let already_active = ANIM.with(|c| {
        let st = c.borrow();
        st.vscroll_active && st.vscroll_section == this as usize
    });

    if !already_active {
        if !drawbot_display_list::seed_vscroll_base_tile(hwnd, start_tick, zoom_scale) {
            InvalidateRect(hwnd, null(), 0);
            UpdateWindow(hwnd);
            if !drawbot_display_list::seed_vscroll_base_tile(hwnd, start_tick, zoom_scale) {
                return tramp(this, delta_px);
            }
        }
    }

    let step = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.in_callback {
            return None;
        }
        let was_active = st.vscroll_active && st.vscroll_section == this as usize;
        let delta_f = delta_px as f32;
        if was_active {
            let cur_dir = st.vscroll_target_offset - st.vscroll_cur_offset;
            if cur_dir != 0.0 && cur_dir.signum() != delta_f.signum() {
                st.vscroll_target_offset = (st.vscroll_cur_offset + delta_f)
                    .clamp(st.vscroll_min_offset, st.vscroll_max_offset);
            } else {
                st.vscroll_target_offset = (st.vscroll_target_offset + delta_f)
                    .clamp(st.vscroll_min_offset, st.vscroll_max_offset);
            }
        } else {
            st.vscroll_active = true;
            st.vscroll_section = this as usize;
            st.vscroll_view = view as usize;
            st.vscroll_hwnd = hwnd as usize;
            st.vscroll_band_top = band_top;
            st.vscroll_band_bot = band_bot;
            st.vscroll_cur_offset = 0.0;
            st.vscroll_target_offset = delta_f;
            st.vscroll_premiere_offset = 0.0;
            st.vscroll_min_offset = f32::NEG_INFINITY;
            st.vscroll_max_offset = f32::INFINITY;
            st.vscroll_start_tick = start_tick;
            st.vscroll_zoom_scale = zoom_scale;
        }

        let next_off = if was_active {
            st.vscroll_cur_offset
        } else {
            st.vscroll_cur_offset + (st.vscroll_target_offset - st.vscroll_cur_offset) * 0.22
        };
        st.vscroll_cur_offset = next_off;
        st.gpu_active = true;
        ensure_timer(&mut st);
        st.in_callback = true;

        Some((
            next_off,
            st.vscroll_target_offset,
            st.vscroll_premiere_offset,
            !was_active,
        ))
    });

    if let Some((cur_off, tgt_off, prem_off, is_first)) = step {
        let vres = drive_vscroll_frame(
            hwnd,
            this,
            band_top,
            band_bot,
            cur_off,
            tgt_off,
            prem_off,
            start_tick,
            zoom_scale,
            is_first,
        );
        let moved = ANIM.with(|cell| {
            let mut st = cell.borrow_mut();
            st.vscroll_premiere_offset = vres.new_premiere_offset;
            if let Some(mn) = vres.clamped_min_offset {
                st.vscroll_min_offset = st.vscroll_min_offset.max(mn);
                st.vscroll_target_offset = st.vscroll_target_offset.max(st.vscroll_min_offset);
                st.vscroll_cur_offset = st.vscroll_cur_offset.max(st.vscroll_min_offset);
            }
            if let Some(mx) = vres.clamped_max_offset {
                st.vscroll_max_offset = st.vscroll_max_offset.min(mx);
                st.vscroll_target_offset = st.vscroll_target_offset.min(st.vscroll_max_offset);
                st.vscroll_cur_offset = st.vscroll_cur_offset.min(st.vscroll_max_offset);
            }
            st.in_callback = false;
            let hit_wall_at_zero = is_first
                && (st.vscroll_target_offset - 0.0).abs() < 0.5
                && (st.vscroll_premiere_offset - 0.0).abs() < 0.5;
            if hit_wall_at_zero {
                st.vscroll_active = false;
                st.gpu_active = false;
                if st.timer_hwnd != 0 {
                    let h = st.timer_hwnd as HWND;
                    st.timer_hwnd = 0;
                    if IsWindow(h) != 0 {
                        KillTimer(h, EASE_TIMER_ID);
                    }
                }
                false
            } else {
                true
            }
        });

        if !moved {
            drawbot_display_list::clear_vscroll_tiles();
            WHEEL_HANDLED_H_OR_Z.store(true, Ordering::Relaxed);
            return 0;
        }
        if vres.rendered {
            WHEEL_HANDLED_H_OR_Z.store(true, Ordering::Relaxed);
            return 1;
        }
        // Fallback if GPU replay failed
        commit_vscroll_if_active(false);
    }
    tramp(this, delta_px)
}

unsafe extern "system" fn hook_SetZoomAroundPoint(
    this: *mut c_void,
    new_scale_ptr: *const f64,
    anchor_ptr: *const i64,
) {
    let tramp: FnSetZoom = std::mem::transmute(TRAMP_SET_ZOOM.load(Ordering::Acquire));
    let from_wheel = IN_WHEEL_DISPATCH.load(Ordering::Relaxed);
    if crate::is_shutting_down()
        || this.is_null()
        || new_scale_ptr.is_null()
        || anchor_ptr.is_null()
    {
        tramp(this, new_scale_ptr, anchor_ptr);
        return;
    }

    if from_wheel {
        WHEEL_HANDLED_H_OR_Z.store(true, Ordering::Relaxed);
    } else {
        KEY_HANDLED_NAV.store(true, Ordering::Relaxed);
        redraw_coalescer::mark_input_burst();
    }
    commit_vscroll_if_active(true);
    let target_scale = *new_scale_ptr;
    let anchor_raw = *anchor_ptr;
    let anchor_x = *(anchor_ptr as *const i32);
    let cur_start_tick = *((this as *const u8).add(0x1C8) as *const i64);
    let cur_scale = *((this as *const u8).add(0x1D0) as *const f64);
    let header_w = *((this as *const u8).add(0x1A8) as *const i32);

    LAST_VIEW_PTR.store(this, Ordering::Release);
    gpu_timeline::notify_view_state(this, cur_start_tick, cur_scale);
    drawbot_display_list::notify_view_state(this, cur_start_tick, cur_scale);

    if !(target_scale > 0.0
        && target_scale.is_finite()
        && cur_scale > 0.0
        && cur_scale.is_finite())
    {
        tramp(this, new_scale_ptr, anchor_ptr);
        return;
    }

    let hwnd = resolve_timeline_hwnd();
    drawbot_display_list::set_timeline_hwnd(hwnd);
    let anchor_px = (anchor_x - header_w).max(0) as f64;

    let step: Option<(f64, f64, f64, f64, bool)> = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.in_callback {
            return None;
        }
        let log_delta = (target_scale / cur_scale).ln();
        if log_delta.abs() < 0.005 {
            return None;
        }
        let visual_pose = st.current_visual_pose(this as usize);
        let was_active = st.zoom_active && st.zoom_view == this as usize;
        if was_active {
            let cur_dir = st.zoom_target_log - st.zoom_cur_log;
            if cur_dir != 0.0 && cur_dir.signum() != log_delta.signum() {
                st.zoom_target_log = (st.zoom_cur_log + log_delta)
                    .clamp(sc_min().ln(), sc_max().ln());
            } else {
                st.zoom_target_log = (st.zoom_target_log + log_delta)
                    .clamp(sc_min().ln(), sc_max().ln())
                    .clamp(st.zoom_cur_log - 4.0, st.zoom_cur_log + 4.0);
            }
        } else {
            let (vis_start, vis_scale) = visual_pose.unwrap_or((cur_start_tick as f64, cur_scale));
            st.zoom_active = true;
            st.zoom_view = this as usize;
            st.zoom_cur_log = vis_scale.ln();
            st.zoom_target_log = (vis_scale.ln() + log_delta).clamp(sc_min().ln(), sc_max().ln());
            st.zoom_cur_start_tick = vis_start;
        }
        st.zoom_anchor_tick = anchor_raw;
        st.zoom_anchor_px = anchor_px;
        st.scroll_active = false;
        st.kzoom_active = false;
        st.glide_active = false;

        let prev_scale = st.zoom_cur_log.exp();
        // When already animating (rapid wheel / continuing from scroll/glide), let the 144 Hz timer
        // glide continuously without injecting extra discrete jumps on each input event!
        let next_log = if was_active || visual_pose.is_some() {
            st.zoom_cur_log
        } else {
            st.zoom_cur_log + (st.zoom_target_log - st.zoom_cur_log) * 0.18
        };
        let next_scale = next_log.exp();
        let delta_ticks = anchor_px * (prev_scale - next_scale) * gpu_timeline::TICKS_PER_SEC;
        st.zoom_cur_start_tick = (st.zoom_cur_start_tick + delta_ticks).max(0.0);
        st.zoom_cur_log = next_log;

        let dest_scale = st.zoom_target_log.exp();
        let dest_delta = anchor_px * (next_scale - dest_scale) * gpu_timeline::TICKS_PER_SEC;
        let dest_start = (st.zoom_cur_start_tick + dest_delta).max(0.0);

        ensure_timer(&mut st);
        let try_gpu = drawbot_display_list::is_enabled() || gpu_timeline::is_enabled();
        if try_gpu {
            st.gpu_active = true;
        }
        st.in_callback = true;
        Some((
            st.zoom_cur_start_tick,
            next_scale,
            dest_start,
            dest_scale,
            try_gpu,
        ))
    });

    if let Some((next_tick, next_scale, dest_start, dest_scale, try_gpu)) = step {
        let mut drive_res = DriveResult::default();
        let rendered = if try_gpu {
            if drawbot_display_list::is_enabled() {
                drive_res = drive_display_list_frame(
                    hwnd,
                    this,
                    next_tick,
                    next_scale,
                    dest_start,
                    dest_scale,
                    anchor_px,
                );
                drive_res.rendered
            } else {
                gpu_timeline::render_gpu_frame(hwnd, next_tick, next_scale)
            }
        } else {
            false
        };
        if rendered {
            ANIM.with(|c| {
                let mut st = c.borrow_mut();
                st.apply_bounds(&drive_res);
                st.gpu_active = true;
                st.in_callback = false;
            });
            return;
        }
        ANIM.with(|c| c.borrow_mut().gpu_active = false);
        tramp(this, &next_scale, &anchor_raw);
        // If pyramid has no tiles yet, force a full-client (0,0)-(W,H) paint so Tile #1 captures with intact Ruler & Headers!
        if drawbot_display_list::is_enabled() && !hwnd.is_null() {
            InvalidateRect(hwnd, null(), 0);
        }
        ANIM.with(|c| c.borrow_mut().in_callback = false);
    } else {
        tramp(this, new_scale_ptr, anchor_ptr);
    }
}

unsafe extern "system" fn hook_SetViewRange(
    this: *mut c_void,
    start_tick: i64,
    zoom_scale: f64,
    notify: u8,
    redraw: u8,
) {
    let tramp: FnSetViewRange = std::mem::transmute(TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire));
    if crate::is_shutting_down() || this.is_null() {
        tramp(this, start_tick, zoom_scale, notify, redraw);
        return;
    }

    LAST_VIEW_PTR.store(this, Ordering::Release);
    gpu_timeline::notify_view_state(this, start_tick, zoom_scale);
    drawbot_display_list::notify_view_state(this, start_tick, zoom_scale);

    if !IN_WHEEL_DISPATCH.load(Ordering::Relaxed) {
        let cur_tick = *((this as *const u8).add(0x1C8) as *const i64);
        let cur_scale = *((this as *const u8).add(0x1D0) as *const f64);
        let (msg_kind, wparam, lparam, msg_hwnd) = crate::current_dispatch_info();
        let scale_changed = (zoom_scale - cur_scale).abs() > cur_scale.abs() * 1e-6 + 1e-12;
        let moved = start_tick != cur_tick || scale_changed;

        // Keyboard zoom & page-navigation shortcuts (=, -, \, PgUp, PgDn, custom zoom bindings):
        // ONLY intercept WM_KEYDOWN when zoom_scale changed (any zoom shortcut / \) or PgUp/PgDn —
        // NEVER hijack playback auto-scroll (WM_TIMER), arrow-key playhead stepping, or edits/undo!
        let lbutton_held = (GetKeyState(VK_LBUTTON) as u16 & 0x8000) != 0;
        let is_key_camera_nav =
            msg_kind == WM_KEYDOWN && (scale_changed || wparam == 0x21 || wparam == 0x22);
        if moved
            && !lbutton_held
            && is_key_camera_nav
            && zoom_scale > 0.0
            && zoom_scale.is_finite()
            && cur_scale > 0.0
            && cur_scale.is_finite()
            && drawbot_display_list::is_enabled()
        {
            commit_vscroll_if_active(true);
            let hwnd = resolve_timeline_hwnd();
            if !hwnd.is_null() {
                KEY_HANDLED_NAV.store(true, Ordering::Relaxed);
                redraw_coalescer::mark_input_burst();
                let log_ratio = (zoom_scale / cur_scale).ln();

                // Incremental keyboard zoom (= / - / custom 2x or 0.5x bindings):
                // Premiere's Zoom Out keeps viewport center fixed; Zoom In snaps the Playhead to viewport center.
                // Using `focus_tick` + auto-calibrated `center_px`, we track Premiere's exact focal tick
                // across rapid taps, reversals (out -> in), and 00:00:00:00 clamping with zero drift!
                let is_incremental_kzoom =
                    scale_changed && log_ratio.abs() > 0.02 && log_ratio.abs() < 0.85;

                if is_incremental_kzoom {
                    let mut rc = RECT::default();
                    let est_center = if GetClientRect(hwnd, &mut rc) != 0 {
                        let hw = (*((this as *const u8).add(0x1A8) as *const i32)).clamp(80, 1200);
                        (((rc.right - rc.left) - hw - 21).max(120) as f64) * 0.5
                    } else {
                        600.0
                    };

                    let step = ANIM.with(|cell| {
                        let mut st = cell.borrow_mut();
                        if st.in_callback {
                            return None;
                        }
                        let visual_pose = st.current_visual_pose(this as usize);
                        let was_kzoom = st.kzoom_active && st.kzoom_view == this as usize;

                        // Auto-calibrate exact viewport center_px from any clean Zoom Out call
                        if visual_pose.is_none()
                            && log_ratio > 0.1
                            && start_tick > 0
                            && cur_tick > 0
                        {
                            let denom = (cur_scale - zoom_scale) * gpu_timeline::TICKS_PER_SEC;
                            if denom.abs() > 1.0 {
                                let raw_anc = (start_tick as f64 - cur_tick as f64) / denom;
                                if (raw_anc - est_center).abs() < 30.0 {
                                    st.calibrated_center_px = raw_anc;
                                }
                            }
                        }
                        let center_px = if st.calibrated_center_px > 40.0
                            && (st.calibrated_center_px - est_center).abs() < 30.0
                        {
                            st.calibrated_center_px
                        } else {
                            est_center
                        };

                        let (vis_start, vis_scale) =
                            visual_pose.unwrap_or((cur_tick as f64, cur_scale));

                        // Detect when Premiere explicitly re-centered the Playhead on Zoom In
                        let tps = gpu_timeline::TICKS_PER_SEC;
                        let premiere_old_center = cur_tick as f64 + center_px * cur_scale * tps;
                        let implied_focus = start_tick as f64 + center_px * zoom_scale * tps;
                        let snapped_playhead = start_tick > 0
                            && (implied_focus - premiere_old_center).abs()
                                > cur_scale * tps * 1.5;

                        if snapped_playhead {
                            st.kzoom_focus_tick = implied_focus;
                            st.kzoom_clamped_zero = false;
                        } else if !was_kzoom {
                            if start_tick > 0 {
                                // Only trust implied_focus when Premiere was NOT moved by a previous pre-capture
                                if visual_pose.is_none() {
                                    st.kzoom_focus_tick = implied_focus;
                                } else {
                                    st.kzoom_focus_tick =
                                        vis_start + center_px * vis_scale * tps;
                                }
                                st.kzoom_clamped_zero = false;
                            } else if log_ratio > 0.0 {
                                st.kzoom_focus_tick = vis_start + center_px * vis_scale * tps;
                                st.kzoom_clamped_zero = false;
                            } else if let Some(pt) = drawbot_display_list::live_playhead_tick() {
                                st.kzoom_focus_tick = pt as f64;
                                st.kzoom_clamped_zero = false;
                            } else {
                                st.kzoom_focus_tick = 0.0;
                                st.kzoom_clamped_zero = true;
                            }
                        } else if st.kzoom_clamped_zero && start_tick > 0 {
                            st.kzoom_focus_tick = implied_focus;
                            st.kzoom_clamped_zero = false;
                        }

                        if was_kzoom {
                            let step_log = log_ratio.clamp(-0.75, 0.75);
                            let cur_dir = st.kzoom_target_log - st.kzoom_cur_log;
                            if cur_dir != 0.0 && cur_dir.signum() != step_log.signum() {
                                st.kzoom_target_log = (st.kzoom_cur_log + step_log)
                                    .clamp(sc_min().ln(), sc_max().ln());
                            } else {
                                st.kzoom_target_log = (st.kzoom_target_log + step_log)
                                    .clamp(sc_min().ln(), sc_max().ln())
                                    .clamp(st.kzoom_cur_log - 4.0, st.kzoom_cur_log + 4.0);
                            }
                        } else {
                            st.kzoom_active = true;
                            st.kzoom_view = this as usize;
                            st.kzoom_cur_start = vis_start;
                            st.kzoom_cur_log = vis_scale.ln();
                            st.kzoom_target_log =
                                (vis_scale.ln() + log_ratio).clamp(sc_min().ln(), sc_max().ln());
                        }
                        st.kzoom_center_px = center_px;
                        st.zoom_active = false;
                        st.scroll_active = false;
                        st.glide_active = false;
                        st.drag_active = false;

                        let prev_scale = st.kzoom_cur_log.exp();
                        let (next_start, next_log) = if was_kzoom || visual_pose.is_some() {
                            (st.kzoom_cur_start, st.kzoom_cur_log)
                        } else {
                            let a = 0.18;
                            let nl = st.kzoom_cur_log + (st.kzoom_target_log - st.kzoom_cur_log) * a;
                            let nsc = nl.exp();
                            let ns = if st.kzoom_clamped_zero {
                                0.0
                            } else {
                                let cur_fpx = (st.kzoom_focus_tick - st.kzoom_cur_start)
                                    / (prev_scale * tps);
                                let next_fpx = cur_fpx + (center_px - cur_fpx) * a;
                                (st.kzoom_focus_tick - next_fpx * nsc * tps).max(0.0)
                            };
                            (ns, nl)
                        };
                        st.kzoom_cur_start = next_start;
                        st.kzoom_cur_log = next_log;
                        let next_scale = next_log.exp();

                        let dest_scale = st.kzoom_target_log.exp();
                        let dest_start = if st.kzoom_clamped_zero {
                            0.0
                        } else {
                            (st.kzoom_focus_tick - center_px * dest_scale * tps).max(0.0)
                        };

                        ensure_timer(&mut st);
                        st.gpu_active = true;
                        st.in_callback = true;
                        Some((next_start, next_scale, dest_start, dest_scale, center_px))
                    });

                    if let Some((ns, nsc, ds, dsc, cpx)) = step {
                        let drive_res =
                            drive_display_list_frame(hwnd, this, ns, nsc, ds, dsc, cpx);
                        if drive_res.rendered {
                            ANIM.with(|c| {
                                let mut st = c.borrow_mut();
                                st.apply_bounds(&drive_res);
                                st.gpu_active = true;
                                st.in_callback = false;
                            });
                            return;
                        }
                        ANIM.with(|c| {
                            let mut st = c.borrow_mut();
                            st.gpu_active = false;
                            st.kzoom_active = false;
                            st.in_callback = false;
                        });
                        tramp(this, start_tick, zoom_scale, notify, redraw);
                        InvalidateRect(hwnd, null(), 0);
                        return;
                    }
                } else {
                    // Big camera jump (\ Zoom to Sequence, PgUp, PgDn)
                    let step = ANIM.with(|cell| {
                        let mut st = cell.borrow_mut();
                        if st.in_callback {
                            return None;
                        }
                        let target_s = (start_tick as f64).max(0.0);
                        let target_sc = zoom_scale;
                        let (s0, sc0) = st
                            .current_visual_pose(this as usize)
                            .unwrap_or((cur_tick as f64, cur_scale));
                        st.zoom_active = false;
                        st.kzoom_active = false;
                        st.scroll_active = false;
                        st.drag_active = false;
                        st.glide_active = true;
                        st.glide_view = this as usize;
                        st.glide_u = 0.14;
                        st.glide_start_0 = s0;
                        st.glide_start_1 = target_s;
                        st.glide_scale_0 = sc0;
                        st.glide_scale_1 = target_sc;

                        let log0 = sc0.ln();
                        let log1 = target_sc.ln();
                        let next_scale = (log0 + (log1 - log0) * st.glide_u).exp();
                        let t_lin = if (target_sc - sc0).abs() > sc0 * 1e-4 {
                            ((next_scale - sc0) / (target_sc - sc0)).clamp(0.0, 1.0)
                        } else {
                            st.glide_u
                        };
                        let next_start = (s0 + (target_s - s0) * t_lin).max(0.0);
                        st.glide_cur_start = next_start;
                        st.glide_cur_scale = next_scale;

                        ensure_timer(&mut st);
                        st.gpu_active = true;
                        st.in_callback = true;
                        Some((next_start, next_scale, target_s, target_sc))
                    });

                    if let Some((ns, nsc, ts, tsc)) = step {
                        let drive_res =
                            drive_display_list_frame(hwnd, this, ns, nsc, ts, tsc, 0.0);
                        if drive_res.rendered {
                            ANIM.with(|c| {
                                let mut st = c.borrow_mut();
                                st.gpu_active = true;
                                st.in_callback = false;
                            });
                            return;
                        }
                        ANIM.with(|c| {
                            let mut st = c.borrow_mut();
                            st.gpu_active = false;
                            st.glide_active = false;
                            st.in_callback = false;
                        });
                        tramp(this, start_tick, zoom_scale, notify, redraw);
                        InvalidateRect(hwnd, null(), 0);
                        return;
                    }
                }
            }
        }

        if moved
            && msg_kind == WM_MOUSEMOVE
            && (wparam & MK_LBUTTON) != 0
            && !msg_hwnd.is_null()
            && zoom_scale > 0.0
            && zoom_scale.is_finite()
            && drawbot_display_list::is_enabled()
        {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut rc = RECT::default();
            let client_h = if GetClientRect(msg_hwnd, &mut rc) != 0 {
                rc.bottom - rc.top
            } else {
                0
            };
            let client_w = (rc.right - rc.left).max(200) as f64;
            let hw = (*((this as *const u8).add(0x1A8) as *const i32)).clamp(80, 1200) as f64;
            let track_w = (client_w - hw - 30.0).max(64.0);
            let down_x = crate::lbutton_down_x();
            let down_y = crate::lbutton_down_y();
            let started_on_sb = client_h > 80
                && ((down_y >= 0 && down_y >= client_h - 32)
                    || (down_y < 0 && y >= client_h - 32));
            let started_on_ruler = down_y >= 0 && down_y < 56;
            let is_edge_autoscroll = down_x >= 0
                && (x - down_x).abs() >= 3
                && start_tick != cur_tick
                && ((start_tick > cur_tick) == (x > down_x));

            // 1. Horizontal Zoom/ScrollBar drag (panning the bar OR dragging left/right O zoom handles) at 144 FPS!
            if started_on_sb {
                drawbot_display_list::set_timeline_hwnd(msg_hwnd);
                redraw_coalescer::mark_input_burst();

                let tps = gpu_timeline::TICKS_PER_SEC;
                let view_ticks = track_w * zoom_scale * tps;

                enum SbStep {
                    Skip,
                    Throttle,
                    Render(f64, f64, f64, f64, f64), // (cur_s, cur_sc, look_s, look_sc, anchor_px)
                }

                let step = ANIM.with(|cell| {
                    let mut st = cell.borrow_mut();
                    if st.in_callback {
                        return SbStep::Skip;
                    }
                    let now = Instant::now();
                    let is_first = !st.sb_drag_active || st.sb_drag_view != this as usize;
                    let prev_start = if is_first {
                        drawbot_display_list::begin_sb_drag_visual();
                        st.sb_drag_active = true;
                        st.sb_drag_view = this as usize;
                        st.sb_drag_hwnd = msg_hwnd as usize;
                        st.sb_drag_down_x = if down_x >= 0 { down_x } else { x };
                        st.sb_drag_start_0 = cur_tick as f64;
                        st.sb_drag_end_0 = cur_tick as f64 + track_w * cur_scale * tps;
                        cur_tick as f64
                    } else {
                        st.sb_drag_cur_start
                    };

                    st.sb_drag_cur_start = (start_tick as f64).max(0.0);
                    st.sb_drag_scale = zoom_scale;

                    // Pure bar pan uses 1:1 mouse dx when min-width clamped; O-handle zoom uses
                    // Premiere's exact symmetric (start_tick, zoom_scale) via the captured snapshot!
                    let dx = (x - st.sb_drag_down_x) as f32;
                    if !scale_changed {
                        drawbot_display_list::update_sb_drag_pan(dx);
                    } else {
                        drawbot_display_list::update_sb_drag_zoom();
                    }

                    if !is_first && now.duration_since(st.sb_drag_last_present).as_micros() < 6000 {
                        return SbStep::Throttle;
                    }
                    st.sb_drag_last_present = now;
                    st.in_callback = true;

                    let (look_s, look_sc, anchor_px) = if !scale_changed {
                        let dir = (st.sb_drag_cur_start - prev_start).signum();
                        let la = (st.sb_drag_cur_start + dir * view_ticks * 0.20).max(0.0);
                        (la, zoom_scale, 0.0)
                    } else {
                        (st.sb_drag_cur_start, zoom_scale, track_w * 0.5)
                    };

                    SbStep::Render(st.sb_drag_cur_start, zoom_scale, look_s, look_sc, anchor_px)
                });

                match step {
                    SbStep::Throttle => return,
                    SbStep::Render(cs, csc, ls, lsc, anc) => {
                        let drive_res =
                            drive_display_list_frame(msg_hwnd, this, cs, csc, ls, lsc, anc);
                        // If silent pre-capture overscanned Premiere's view state, immediately restore
                        // the exact mouse-tracked (start_tick, zoom_scale) with notify=0, redraw=0 so
                        // Premiere's active UI_ScrollBar drag tracker never drifts!
                        if drive_res.precaptured {
                            tramp(this, start_tick, zoom_scale, 0, 0);
                            drawbot_display_list::notify_view_state(this, start_tick, zoom_scale);
                        }
                        ANIM.with(|c| c.borrow_mut().in_callback = false);
                        if drive_res.rendered {
                            return;
                        }
                        ANIM.with(|c| c.borrow_mut().sb_drag_active = false);
                        tramp(this, start_tick, zoom_scale, notify, redraw);
                        InvalidateRect(msg_hwnd, null(), 0);
                        return;
                    }
                    SbStep::Skip => {}
                }
            }

            // 2. Accelerate Hand Tool (H) pans with smooth release inertia; let ruler playhead scrubs
            // and clip/playhead edge auto-scroll run natively.
            if !scale_changed && !started_on_sb && !started_on_ruler && !is_edge_autoscroll {
                drawbot_display_list::set_timeline_hwnd(msg_hwnd);
                redraw_coalescer::mark_input_burst();

                let ticks_per_px = zoom_scale * gpu_timeline::TICKS_PER_SEC;
                enum DragStep {
                    Skip,
                    Throttle,
                    Render(f64, f64), // (cur_start, lookahead_start)
                }

                let step = ANIM.with(|cell| {
                    let mut st = cell.borrow_mut();
                    if st.in_callback {
                        return DragStep::Skip;
                    }
                    let now = Instant::now();
                    let is_first = !st.drag_active || st.drag_view != this as usize;
                    let prev_tick = if is_first {
                        st.drag_active = true;
                        st.drag_view = this as usize;
                        st.drag_hwnd = msg_hwnd as usize;
                        st.drag_anchor_x = x;
                        st.drag_anchor_tick = start_tick as f64;
                        st.drag_cur_tick = start_tick as f64;
                        st.drag_scale = zoom_scale;
                        st.drag_vel_tps = 0.0;
                        st.drag_last_move = now;
                        cur_tick as f64
                    } else {
                        st.drag_cur_tick
                    };

                    // Hand Tool (H) pan: exact 1:1 mouse pixels immune to silent pre-capture shifts
                    let raw_tick =
                        st.drag_anchor_tick - (x - st.drag_anchor_x) as f64 * ticks_per_px;
                    let next_tick = if raw_tick < 0.0 {
                        st.drag_anchor_tick = 0.0;
                        st.drag_anchor_x = x;
                        0.0
                    } else {
                        raw_tick
                    };
                    if !is_first {
                        let dt_s = now.duration_since(st.drag_last_move).as_secs_f64();
                        if dt_s > 0.08 {
                            st.drag_vel_tps = 0.0;
                        } else if dt_s > 0.0005 {
                            let inst_vel = (next_tick - prev_tick) / dt_s;
                            st.drag_vel_tps = st.drag_vel_tps * 0.65 + inst_vel * 0.35;
                        }
                        st.drag_last_move = now;
                    }
                    let dir = (next_tick - prev_tick).signum();
                    let lookahead = (next_tick + dir * client_w * 0.15 * ticks_per_px).max(0.0);

                    st.drag_cur_tick = next_tick;
                    st.drag_scale = zoom_scale;

                    // Cap GPU present rate during 1000 Hz mouse drag to ~165 Hz (6 ms)
                    if !is_first && now.duration_since(st.drag_last_present).as_micros() < 6000 {
                        return DragStep::Throttle;
                    }
                    st.drag_last_present = now;
                    st.in_callback = true;
                    DragStep::Render(next_tick, lookahead)
                });

                match step {
                    DragStep::Throttle => return,
                    DragStep::Render(nt, lookahead) => {
                        let drive_res = drive_display_list_frame(
                            msg_hwnd, this, nt, zoom_scale, lookahead, zoom_scale, 0.0,
                        );
                        ANIM.with(|c| c.borrow_mut().in_callback = false);
                        if drive_res.rendered {
                            return;
                        }
                        // Pyramid has no tile yet: let Premiere paint once & capture Tile #1!
                        ANIM.with(|c| c.borrow_mut().drag_active = false);
                        tramp(this, start_tick, zoom_scale, notify, redraw);
                        InvalidateRect(msg_hwnd, null(), 0);
                        return;
                    }
                    DragStep::Skip => {}
                }
            }
        }

        // While our GPU pyramid is actively animating a user gesture (wheel / kzoom / Hand Tool),
        // ignore background playback page-turn SetViewRange calls so playback never fights the user!
        if moved && !lbutton_held && !is_key_camera_nav && current_gpu_pose().is_some() {
            return;
        }

        tramp(this, start_tick, zoom_scale, notify, redraw);
        return;
    }

    WHEEL_HANDLED_H_OR_Z.store(true, Ordering::Relaxed);
    commit_vscroll_if_active(true);
    let cur_tick = *((this as *const u8).add(0x1C8) as *const i64);
    let cur_scale = *((this as *const u8).add(0x1D0) as *const f64);

    if (zoom_scale - cur_scale).abs() > cur_scale.abs() * 1e-6 + 1e-12 {
        tramp(this, start_tick, zoom_scale, notify, redraw);
        return;
    }

    let delta_tick = start_tick.saturating_sub(cur_tick);
    if delta_tick == 0 {
        tramp(this, start_tick, zoom_scale, notify, redraw);
        return;
    }

    let hwnd = ACTIVE_WHEEL_HWND.load(Ordering::Acquire);
    drawbot_display_list::set_timeline_hwnd(hwnd);

    let step: Option<(f64, f64, f64, bool)> = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.in_callback {
            return None;
        }
        let visual_pose = st.current_visual_pose(this as usize);
        let was_scroll = st.scroll_active && st.scroll_view == this as usize;
        if was_scroll {
            let cur_dir = st.scroll_target_tick - st.scroll_cur_tick;
            if cur_dir != 0.0 && cur_dir.signum() != (delta_tick as f64).signum() {
                // Reverse smoothly from our CURRENT on-screen position (NEVER Premiere's +55% pre-captured cur_tick!)
                st.scroll_target_tick = (st.scroll_cur_tick + delta_tick as f64).max(0.0);
            } else {
                st.scroll_target_tick = (st.scroll_target_tick + delta_tick as f64).max(0.0);
            }
        } else {
            let (vis_start, vis_scale) = visual_pose.unwrap_or((cur_tick as f64, zoom_scale));
            // Scale delta_tick proportionally if transitioning seamlessly from a mid-flight zoom!
            let adj_delta = if vis_scale > 0.0 && zoom_scale > 0.0 {
                (delta_tick as f64) * (vis_scale / zoom_scale)
            } else {
                delta_tick as f64
            };
            st.scroll_active = true;
            st.scroll_view = this as usize;
            st.scroll_cur_tick = vis_start;
            st.scroll_target_tick = (vis_start + adj_delta).max(0.0);
            st.scroll_scale = vis_scale;
        }
        st.zoom_active = false;
        st.kzoom_active = false;
        st.glide_active = false;

        // When already scrolling or transitioning from another animation, let the 144 Hz timer
        // glide continuously without injecting extra 25% micro-jumps on every rapid wheel notch!
        let next = if was_scroll || visual_pose.is_some() {
            st.scroll_cur_tick
        } else {
            st.scroll_cur_tick + (st.scroll_target_tick - st.scroll_cur_tick) * 0.25
        };
        st.scroll_cur_tick = next;
        ensure_timer(&mut st);
        let try_gpu = drawbot_display_list::is_enabled() || gpu_timeline::is_enabled();
        if try_gpu {
            st.gpu_active = true;
        }
        st.in_callback = true;
        Some((
            next.max(0.0),
            st.scroll_target_tick.max(0.0),
            st.scroll_scale,
            try_gpu,
        ))
    });

    if let Some((next_tick, dest_tick, sc, try_gpu)) = step {
        let mut drive_res = DriveResult::default();
        let rendered = if try_gpu {
            if drawbot_display_list::is_enabled() {
                drive_res = drive_display_list_frame(
                    hwnd,
                    this,
                    next_tick,
                    sc,
                    dest_tick,
                    sc,
                    0.0,
                );
                drive_res.rendered
            } else {
                gpu_timeline::render_gpu_frame(hwnd, next_tick, sc)
            }
        } else {
            false
        };
        if rendered {
            ANIM.with(|c| {
                let mut st = c.borrow_mut();
                st.apply_bounds(&drive_res);
                st.gpu_active = true;
                st.in_callback = false;
            });
            return;
        }
        ANIM.with(|c| c.borrow_mut().gpu_active = false);
        tramp(this, next_tick.round() as i64, sc, notify, redraw);
        if drawbot_display_list::is_enabled() && !hwnd.is_null() {
            InvalidateRect(hwnd, null(), 0);
        }
        ANIM.with(|c| c.borrow_mut().in_callback = false);
    } else {
        tramp(this, start_tick, zoom_scale, notify, redraw);
    }
}

pub unsafe fn on_ui_timer_tick() {
    if crate::is_shutting_down() {
        return;
    }
    enum Step {
        None,
        VScrollRender(HWND, *mut c_void, f32, f32, f32, f32, f32, f64, f64),
        VScrollCommit,
        GpuRender(HWND, *mut c_void, f64, f64, f64, f64, f64),
        GpuCommit(*mut c_void, i64, f64),
        NativeZoom(*mut c_void, f64, i64),
        NativeScroll(*mut c_void, i64, f64),
    }

    let step = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.in_callback {
            return Step::None;
        }
        let now = Instant::now();
        let dt = now
            .duration_since(st.last_tick)
            .as_secs_f64()
            .clamp(0.004, 0.050);
        st.last_tick = now;
        let alpha = 1.0 - (-28.0 * dt).exp();

        let idle_timeout = now.duration_since(st.last_input).as_millis() > 450;

        if st.vscroll_active {
            let valpha = (1.0 - (-26.0 * dt).exp()) as f32;
            let diff = st.vscroll_target_offset - st.vscroll_cur_offset;
            let converged = diff.abs() < 0.6;
            let done = converged || idle_timeout;
            let next_off = if converged {
                st.vscroll_target_offset
            } else if idle_timeout {
                st.vscroll_cur_offset
            } else {
                st.vscroll_cur_offset + diff * valpha
            };
            st.vscroll_cur_offset =
                next_off.clamp(st.vscroll_min_offset, st.vscroll_max_offset);

            if done {
                return Step::VScrollCommit;
            }
            let hwnd = st.vscroll_hwnd as HWND;
            let sec = st.vscroll_section as *mut c_void;
            st.in_callback = true;
            return Step::VScrollRender(
                hwnd,
                sec,
                st.vscroll_band_top,
                st.vscroll_band_bot,
                st.vscroll_cur_offset,
                st.vscroll_target_offset,
                st.vscroll_premiere_offset,
                st.vscroll_start_tick,
                st.vscroll_zoom_scale,
            );
        }

        if st.kzoom_active {
            let tps = gpu_timeline::TICKS_PER_SEC;
            let kalpha = 1.0 - (-24.0 * dt).exp();
            let prev_scale = st.kzoom_cur_log.exp();
            let dest_scale = st.kzoom_target_log.exp();
            let dest_start = if st.kzoom_clamped_zero {
                0.0
            } else {
                (st.kzoom_focus_tick - st.kzoom_center_px * dest_scale * tps).max(0.0)
            };

            let log_diff = st.kzoom_target_log - st.kzoom_cur_log;
            let next_log_step = st.kzoom_cur_log + log_diff * kalpha;
            let next_scale_step = next_log_step.exp();
            let next_start_step = if st.kzoom_clamped_zero {
                0.0
            } else {
                let cur_fpx = (st.kzoom_focus_tick - st.kzoom_cur_start) / (prev_scale * tps);
                let next_fpx = cur_fpx + (st.kzoom_center_px - cur_fpx) * kalpha;
                (st.kzoom_focus_tick - next_fpx * next_scale_step * tps).max(0.0)
            };

            let start_err_px = (next_start_step - dest_start).abs() / (next_scale_step * tps).max(1.0);
            let converged = log_diff.abs() < 0.006 && start_err_px < 0.75;
            let done = converged || idle_timeout;
            let (next_start, next_log) = if converged {
                st.kzoom_active = false;
                (dest_start, st.kzoom_target_log)
            } else if idle_timeout {
                st.kzoom_active = false;
                (st.kzoom_cur_start, st.kzoom_cur_log)
            } else {
                (next_start_step, next_log_step)
            };
            st.kzoom_cur_start = next_start;
            st.kzoom_cur_log = next_log;
            let next_scale = next_log.exp();

            let v = st.kzoom_view as *mut c_void;
            let hwnd = st.timer_hwnd as HWND;
            if done && st.timer_hwnd != 0 {
                st.timer_hwnd = 0;
                if IsWindow(hwnd) != 0 {
                    KillTimer(hwnd, EASE_TIMER_ID);
                }
            }
            st.in_callback = true;

            if st.gpu_active {
                if done {
                    st.gpu_active = false;
                    return Step::GpuCommit(v, next_start.round().max(0.0) as i64, next_scale);
                }
                return Step::GpuRender(
                    hwnd,
                    v,
                    next_start,
                    next_scale,
                    dest_start,
                    dest_scale,
                    st.kzoom_center_px,
                );
            }
            return Step::NativeScroll(v, next_start.round().max(0.0) as i64, next_scale);
        }

        if st.glide_active {
            let glide_alpha = 1.0 - (-22.0 * dt).exp();
            st.glide_u += (1.0 - st.glide_u) * glide_alpha;
            let converged = (1.0 - st.glide_u) < 0.008;
            let done = converged || idle_timeout;
            let u = if converged {
                st.glide_active = false;
                1.0
            } else if idle_timeout {
                st.glide_active = false;
                st.glide_u
            } else {
                st.glide_u
            };
            let log0 = st.glide_scale_0.ln();
            let log1 = st.glide_scale_1.ln();
            let next_scale = (log0 + (log1 - log0) * u).exp();
            let t_lin = if (st.glide_scale_1 - st.glide_scale_0).abs() > st.glide_scale_0 * 1e-4 {
                ((next_scale - st.glide_scale_0) / (st.glide_scale_1 - st.glide_scale_0))
                    .clamp(0.0, 1.0)
            } else {
                u
            };
            let next_start = (st.glide_start_0 + (st.glide_start_1 - st.glide_start_0) * t_lin)
                .max(0.0);
            st.glide_cur_start = next_start;
            st.glide_cur_scale = next_scale;

            let v = st.glide_view as *mut c_void;
            let hwnd = st.timer_hwnd as HWND;
            if done && st.timer_hwnd != 0 {
                st.timer_hwnd = 0;
                if IsWindow(hwnd) != 0 {
                    KillTimer(hwnd, EASE_TIMER_ID);
                }
            }
            st.in_callback = true;

            if st.gpu_active {
                if done {
                    st.gpu_active = false;
                    return Step::GpuCommit(v, next_start.round() as i64, next_scale);
                }
                return Step::GpuRender(
                    hwnd,
                    v,
                    next_start,
                    next_scale,
                    st.glide_start_1,
                    st.glide_scale_1,
                    0.0,
                );
            }
            return Step::NativeScroll(v, next_start.round() as i64, next_scale);
        }

        if st.zoom_active {
            let diff = st.zoom_target_log - st.zoom_cur_log;
            let prev_scale = st.zoom_cur_log.exp();
            let converged = diff.abs() < 0.007;
            let done = converged || idle_timeout;
            let next_log = if converged {
                st.zoom_active = false;
                st.zoom_target_log
            } else if idle_timeout {
                st.zoom_active = false;
                st.zoom_cur_log
            } else {
                st.zoom_cur_log + diff * alpha
            };
            let next_scale = next_log.exp();
            let delta_ticks =
                st.zoom_anchor_px * (prev_scale - next_scale) * gpu_timeline::TICKS_PER_SEC;
            st.zoom_cur_start_tick = (st.zoom_cur_start_tick + delta_ticks).max(0.0);
            st.zoom_cur_log = next_log;

            let v = st.zoom_view as *mut c_void;
            let anchor = st.zoom_anchor_tick;
            let hwnd = st.timer_hwnd as HWND;

            if done && !st.scroll_active && st.timer_hwnd != 0 {
                st.timer_hwnd = 0;
                if IsWindow(hwnd) != 0 {
                    KillTimer(hwnd, EASE_TIMER_ID);
                }
            }
            st.in_callback = true;

            if st.gpu_active {
                if done {
                    st.gpu_active = false;
                    return Step::GpuCommit(v, st.zoom_cur_start_tick.round() as i64, next_scale);
                }
                let dest_scale = st.zoom_target_log.exp();
                let dest_delta =
                    st.zoom_anchor_px * (next_scale - dest_scale) * gpu_timeline::TICKS_PER_SEC;
                let dest_start = (st.zoom_cur_start_tick + dest_delta).max(0.0);
                return Step::GpuRender(
                    hwnd,
                    v,
                    st.zoom_cur_start_tick,
                    next_scale,
                    dest_start,
                    dest_scale,
                    st.zoom_anchor_px,
                );
            }
            return Step::NativeZoom(v, next_scale, anchor);
        }

        if st.scroll_active {
            let diff = st.scroll_target_tick - st.scroll_cur_tick;
            let min_diff = (st.scroll_scale * gpu_timeline::TICKS_PER_SEC * 0.5).max(1000.0);
            let converged = diff.abs() < min_diff;
            let done = converged || idle_timeout;
            let next = if converged {
                st.scroll_active = false;
                st.scroll_target_tick
            } else if idle_timeout {
                st.scroll_active = false;
                st.scroll_cur_tick
            } else {
                st.scroll_cur_tick + diff * alpha
            };
            st.scroll_cur_tick = next;

            let v = st.scroll_view as *mut c_void;
            let sc = st.scroll_scale;
            let hwnd = st.timer_hwnd as HWND;

            if done && st.timer_hwnd != 0 {
                st.timer_hwnd = 0;
                if IsWindow(hwnd) != 0 {
                    KillTimer(hwnd, EASE_TIMER_ID);
                }
            }
            st.in_callback = true;

            if st.gpu_active {
                if done {
                    st.gpu_active = false;
                    return Step::GpuCommit(v, next.round().max(0.0) as i64, sc);
                }
                return Step::GpuRender(
                    hwnd,
                    v,
                    next.max(0.0),
                    sc,
                    st.scroll_target_tick.max(0.0),
                    sc,
                    0.0,
                );
            }
            return Step::NativeScroll(v, next.round().max(0.0) as i64, sc);
        }

        if st.timer_hwnd != 0 {
            let h = st.timer_hwnd as HWND;
            st.timer_hwnd = 0;
            if IsWindow(h) != 0 {
                KillTimer(h, EASE_TIMER_ID);
            }
        }
        Step::None
    });

    match step {
        Step::None => {}
        Step::VScrollRender(
            hwnd,
            sec,
            band_top,
            band_bot,
            cur_off,
            tgt_off,
            prem_off,
            start_tick,
            zoom_scale,
        ) => {
            let vres = drive_vscroll_frame(
                hwnd,
                sec,
                band_top,
                band_bot,
                cur_off,
                tgt_off,
                prem_off,
                start_tick,
                zoom_scale,
                false,
            );
            ANIM.with(|c| {
                let mut st = c.borrow_mut();
                st.vscroll_premiere_offset = vres.new_premiere_offset;
                if let Some(mn) = vres.clamped_min_offset {
                    st.vscroll_min_offset = st.vscroll_min_offset.max(mn);
                    st.vscroll_target_offset =
                        st.vscroll_target_offset.max(st.vscroll_min_offset);
                    st.vscroll_cur_offset = st.vscroll_cur_offset.max(st.vscroll_min_offset);
                }
                if let Some(mx) = vres.clamped_max_offset {
                    st.vscroll_max_offset = st.vscroll_max_offset.min(mx);
                    st.vscroll_target_offset =
                        st.vscroll_target_offset.min(st.vscroll_max_offset);
                    st.vscroll_cur_offset = st.vscroll_cur_offset.min(st.vscroll_max_offset);
                }
                st.in_callback = false;
            });
        }
        Step::VScrollCommit => {
            commit_vscroll_if_active(false);
        }
        Step::GpuRender(hwnd, view, start_tick, scale, dest_start, dest_scale, anchor_px) => {
            let mut drive_res = DriveResult::default();
            if drawbot_display_list::is_enabled() {
                drive_res = drive_display_list_frame(
                    hwnd,
                    view,
                    start_tick,
                    scale,
                    dest_start,
                    dest_scale,
                    anchor_px,
                );
            } else {
                gpu_timeline::render_gpu_frame(hwnd, start_tick, scale);
            }
            ANIM.with(|c| {
                let mut st = c.borrow_mut();
                st.apply_bounds(&drive_res);
                st.in_callback = false;
            });
        }
        Step::GpuCommit(view, start_tick, scale) => {
            redraw_coalescer::clear_burst();
            let tramp: FnSetViewRange =
                std::mem::transmute(TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire));
            // Pass redraw=0 and invalidate full client BEFORE flushing deferred playhead so
            // flush_deferred_playhead's UI_DrawNow() paints atomically without a stale pre-flush Playhead!
            tramp(view, start_tick, scale, 1, 0);
            let hwnd = ACTIVE_WHEEL_HWND.load(Ordering::Acquire);
            if drawbot_display_list::is_enabled() && !hwnd.is_null() {
                InvalidateRect(hwnd, null(), 0);
            }
            drawbot_display_list::flush_deferred_playhead(view);
            ANIM.with(|c| c.borrow_mut().in_callback = false);
        }
        Step::NativeZoom(view, scale, anchor) => {
            let tramp: FnSetZoom = std::mem::transmute(TRAMP_SET_ZOOM.load(Ordering::Acquire));
            tramp(view, &scale, &anchor);
            ANIM.with(|c| c.borrow_mut().in_callback = false);
        }
        Step::NativeScroll(view, tick, scale) => {
            let tramp: FnSetViewRange =
                std::mem::transmute(TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire));
            tramp(view, tick, scale, 1, 1);
            ANIM.with(|c| c.borrow_mut().in_callback = false);
        }
    }
}

/// Starts a DaVinci Resolve-style middle-mouse-button horizontal timeline pan.
/// Returns `true` if the click was captured inside the timeline area.
pub unsafe fn begin_middle_pan(hwnd: HWND, x: i32, y: i32) -> bool {
    if !is_middle_pan_enabled() || crate::is_shutting_down() || hwnd.is_null() {
        return false;
    }
    if TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire).is_null() {
        return false;
    }
    let tl = resolve_timeline_hwnd();
    if tl.is_null() || hwnd != tl || IsWindow(hwnd) == 0 {
        return false;
    }
    let mut rc = RECT::default();
    if GetClientRect(hwnd, &mut rc) == 0 {
        return false;
    }
    let client_h = rc.bottom - rc.top;
    // Only capture inside the timeline body (avoid tab header & bottom scrollbar)
    if client_h <= 80 || y < 28 || y >= client_h - 26 {
        return false;
    }

    let mut view = LAST_VIEW_PTR.load(Ordering::Acquire);
    if view.is_null() {
        if let Some((_, _, v)) = drawbot_display_list::current_timeline_layout_info() {
            view = v;
        }
    }
    if view.is_null() {
        return false;
    }

    // Commit any active scroll/zoom animation cleanly so we start from exact visual pose
    cancel_animations();

    let cur_tick = *((view as *const u8).add(0x1C8) as *const i64);
    let cur_scale = *((view as *const u8).add(0x1D0) as *const f64);
    if !(cur_scale > 0.0 && cur_scale.is_finite()) {
        return false;
    }

    let ok = ANIM
        .try_with(|cell| {
            let mut st = cell.borrow_mut();
            if st.in_callback {
                return false;
            }
            let now = Instant::now();
            st.drag_active = true;
            st.middle_pan_active = true;
            st.drag_view = view as usize;
            st.drag_hwnd = hwnd as usize;
            st.drag_anchor_x = x;
            st.drag_anchor_tick = cur_tick.max(0) as f64;
            st.drag_cur_tick = cur_tick.max(0) as f64;
            st.drag_scale = cur_scale;
            st.drag_vel_tps = 0.0;
            st.drag_last_move = now;
            st.drag_last_present = now;
            st.gpu_active = drawbot_display_list::is_enabled();
            true
        })
        .unwrap_or(false);

    if !ok {
        return false;
    }

    ACTIVE_WHEEL_HWND.store(hwnd, Ordering::Release);
    drawbot_display_list::set_timeline_hwnd(hwnd);
    redraw_coalescer::mark_input_burst();
    SetCapture(hwnd);
    let cur = LoadCursorW(null_mut(), IDC_SIZEALL as *const u16);
    if !cur.is_null() {
        SetCursor(cur);
    }
    true
}

/// Updates an active middle-mouse-button horizontal timeline pan at up to ~165 Hz.
/// Returns `true` if a middle-mouse pan was active and consumed the mouse move.
pub unsafe fn update_middle_pan(hwnd: HWND, x: i32) -> bool {
    if !is_middle_pan_active() {
        return false;
    }
    let btn_held = (GetKeyState(VK_MBUTTON) as u16 & 0x8000) != 0;
    if !btn_held {
        finish_middle_pan();
        return true;
    }

    let cur = LoadCursorW(null_mut(), IDC_SIZEALL as *const u16);
    if !cur.is_null() {
        SetCursor(cur);
    }

    let mut rc = RECT::default();
    let client_w = if !hwnd.is_null() && GetClientRect(hwnd, &mut rc) != 0 {
        (rc.right - rc.left).max(200) as f64
    } else {
        1400.0
    };

    enum PanStep {
        Skip,
        Throttle,
        Render(*mut c_void, HWND, f64, f64, f64), // (view, hwnd, cur_start, lookahead, scale)
    }

    let step = ANIM
        .try_with(|cell| {
            let mut st = cell.borrow_mut();
            if !st.middle_pan_active || st.in_callback {
                return PanStep::Skip;
            }
            let view = st.drag_view as *mut c_void;
            let pan_hwnd = st.drag_hwnd as HWND;
            let scale = st.drag_scale;
            if view.is_null() || pan_hwnd.is_null() || !(scale > 0.0 && scale.is_finite()) {
                return PanStep::Skip;
            }
            let now = Instant::now();
            let ticks_per_px = scale * gpu_timeline::TICKS_PER_SEC;
            let prev_tick = st.drag_cur_tick;
            let raw_tick = st.drag_anchor_tick - (x - st.drag_anchor_x) as f64 * ticks_per_px;
            let next_tick = if raw_tick < 0.0 {
                st.drag_anchor_tick = 0.0;
                st.drag_anchor_x = x;
                0.0
            } else {
                raw_tick
            };
            let dt_s = now.duration_since(st.drag_last_move).as_secs_f64();
            if dt_s > 0.08 {
                st.drag_vel_tps = 0.0;
            } else if dt_s > 0.0005 {
                let inst_vel = (next_tick - prev_tick) / dt_s;
                st.drag_vel_tps = st.drag_vel_tps * 0.65 + inst_vel * 0.35;
            }
            st.drag_last_move = now;
            st.drag_cur_tick = next_tick;

            let dir = (next_tick - prev_tick).signum();
            let lookahead = (next_tick + dir * client_w * 0.15 * ticks_per_px).max(0.0);

            if now.duration_since(st.drag_last_present).as_micros() < 6000 {
                return PanStep::Throttle;
            }
            st.drag_last_present = now;
            st.in_callback = true;
            PanStep::Render(view, pan_hwnd, next_tick, lookahead, scale)
        })
        .unwrap_or(PanStep::Skip);

    match step {
        PanStep::Skip | PanStep::Throttle => return true,
        PanStep::Render(view, pan_hwnd, next_tick, lookahead, scale) => {
            redraw_coalescer::mark_input_burst();
            if drawbot_display_list::is_enabled() {
                let drive_res = drive_display_list_frame(
                    pan_hwnd, view, next_tick, scale, lookahead, scale, 0.0,
                );
                if drive_res.rendered {
                    ANIM.with(|c| c.borrow_mut().in_callback = false);
                    return true;
                }
            }
            // Fallback: native SetViewRange update (also seeds Tile #1 on next paint)
            let tramp_p = TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire);
            if !tramp_p.is_null() {
                let tramp: FnSetViewRange = std::mem::transmute(tramp_p);
                tramp(view, next_tick.round().max(0.0) as i64, scale, 1, 1);
                if drawbot_display_list::is_enabled() && IsWindow(pan_hwnd) != 0 {
                    InvalidateRect(pan_hwnd, null(), 0);
                }
            }
            ANIM.with(|c| c.borrow_mut().in_callback = false);
            true
        }
    }
}

/// Finishes an active middle-mouse-button pan, releasing mouse capture and applying smooth flick inertia.
/// Returns `true` if a middle-mouse pan was active.
pub unsafe fn finish_middle_pan() -> bool {
    let was_middle = ANIM
        .try_with(|cell| {
            let mut st = cell.borrow_mut();
            if st.middle_pan_active {
                st.middle_pan_active = false;
                true
            } else {
                false
            }
        })
        .unwrap_or(false);
    if !was_middle {
        return false;
    }
    ReleaseCapture();
    finish_drag()
}

/// Installs only the `SetViewRange` hook when `Timeline Suave` is disabled but
/// `middle_mouse_pan` is enabled, so middle-mouse drag still works natively.
pub fn init_middle_pan_only(ctx: &ModContext) -> Result<String, String> {
    if !TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire).is_null() {
        return Ok("SetViewRange already hooked".to_string());
    }
    let Some((text_base, text_len)) = ctx.text_section else {
        return Err("main module .text section not found".to_string());
    };
    unsafe {
        timeBeginPeriod(1);
        let page = alloc_trampoline_page();
        if page.is_null() {
            return Err("VirtualAlloc trampoline page failed".to_string());
        }
        if let Some(addr) = scan_region(text_base, text_len, SIG_SET_VIEW_RANGE) {
            if install_inline_detour(
                addr,
                14,
                hook_SetViewRange as *const c_void,
                page,
                &TRAMP_SET_VIEW_RANGE,
            ) {
                let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                return Ok(format!("SetViewRange(+0x{rva:X}) [middle-pan only]"));
            }
        }
        Err("SetViewRange AOB signature did not match".to_string())
    }
}

pub struct SmoothTimelineMod;

impl Mod for SmoothTimelineMod {
    fn id(&self) -> &'static str {
        "smooth_timeline"
    }

    fn name(&self) -> &'static str {
        "Native Continuous Timeline Easing (AOB + GPU Accelerated)"
    }

    fn init(&self, ctx: &ModContext) -> Result<String, String> {
        let Some((text_base, text_len)) = ctx.text_section else {
            return Err("main module .text section not found".to_string());
        };
        unsafe {
            timeBeginPeriod(1);
            let page = alloc_trampoline_page();
            if page.is_null() {
                return Err("VirtualAlloc trampoline page failed".to_string());
            }

            let mut hooked = Vec::new();
            if let Some(addr) = scan_region(text_base, text_len, SIG_SET_ZOOM) {
                if install_inline_detour(
                    addr,
                    20,
                    hook_SetZoomAroundPoint as *const c_void,
                    page,
                    &TRAMP_SET_ZOOM,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("SetZoomAroundPoint(+0x{rva:X})"));
                }
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_SET_VIEW_RANGE) {
                if install_inline_detour(
                    addr,
                    14,
                    hook_SetViewRange as *const c_void,
                    page.add(128),
                    &TRAMP_SET_VIEW_RANGE,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("SetViewRange(+0x{rva:X})"));
                }
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_VERTICAL_SCROLL) {
                if install_inline_detour(
                    addr,
                    14,
                    hook_VerticalScroll as *const c_void,
                    page.add(256),
                    &TRAMP_VERTICAL_SCROLL,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("VerticalScroll(+0x{rva:X})"));
                }
            }

            if hooked.is_empty() {
                Err("AOB signatures did not match this Premiere build".to_string())
            } else {
                Ok(hooked.join(", "))
            }
        }
    }
}
