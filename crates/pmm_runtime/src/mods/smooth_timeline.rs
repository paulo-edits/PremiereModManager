#![allow(non_snake_case)]

use crate::mods::{drawbot_display_list, gpu_timeline, redraw_coalescer};
use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::win32::*;
use pmm_core::{Mod, ModContext};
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

type FnSetZoom = unsafe extern "system" fn(*mut c_void, *const f64, *const i64);
type FnSetViewRange = unsafe extern "system" fn(*mut c_void, i64, f64, u8, u8);

static TRAMP_SET_ZOOM: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_SET_VIEW_RANGE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

pub static IN_WHEEL_DISPATCH: AtomicBool = AtomicBool::new(false);
pub static WHEEL_HANDLED_H_OR_Z: AtomicBool = AtomicBool::new(false);
static ACTIVE_WHEEL_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

pub fn set_active_wheel_hwnd(hwnd: HWND) {
    ACTIVE_WHEEL_HWND.store(hwnd, Ordering::Release);
    gpu_timeline::set_timeline_parent_hwnd(hwnd);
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
    drag_active: bool,
    drag_view: usize,
    drag_hwnd: usize,
    drag_anchor_x: i32,
    drag_anchor_tick: f64,
    drag_cur_tick: f64,
    drag_scale: f64,
    drag_last_present: Instant,
    in_callback: bool,
}

impl Default for AnimState {
    fn default() -> Self {
        Self {
            timer_hwnd: 0,
            last_tick: Instant::now(),
            last_input: Instant::now(),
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
            drag_active: false,
            drag_view: 0,
            drag_hwnd: 0,
            drag_anchor_x: 0,
            drag_anchor_tick: 0.0,
            drag_cur_tick: 0.0,
            drag_scale: 0.0,
            drag_last_present: Instant::now(),
            in_callback: false,
        }
    }
}

thread_local! {
    static ANIM: RefCell<AnimState> = RefCell::new(AnimState::default());
}

fn ensure_timer(st: &mut AnimState) {
    let hwnd = ACTIVE_WHEEL_HWND.load(Ordering::Acquire);
    if hwnd.is_null() {
        return;
    }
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
            st.drag_active = false;
            st.zoom_view = 0;
            st.scroll_view = 0;
            st.drag_view = 0;
            st.drag_hwnd = 0;
        }
    });
}

/// Commits an active GPU-accelerated Hand Tool pan cleanly on WM_LBUTTONUP.
/// Returns `true` if a GPU drag was active and committed.
pub unsafe fn finish_drag() -> bool {
    let commit: Option<(*mut c_void, HWND, i64, f64)> = ANIM
        .try_with(|cell| {
            let mut st = cell.borrow_mut();
            if !st.drag_active {
                return None;
            }
            st.drag_active = false;
            let view = st.drag_view as *mut c_void;
            let hwnd = st.drag_hwnd as HWND;
            let tick = st.drag_cur_tick.round().max(0.0) as i64;
            let scale = st.drag_scale;
            st.drag_view = 0;
            st.drag_hwnd = 0;
            if !view.is_null() && scale > 0.0 && scale.is_finite() {
                Some((view, hwnd, tick, scale))
            } else {
                None
            }
        })
        .unwrap_or(None);

    if let Some((view, hwnd, tick, scale)) = commit {
        redraw_coalescer::clear_burst();
        let p = TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire);
        if !p.is_null() {
            let tramp: FnSetViewRange = std::mem::transmute(p);
            let _ = ANIM.try_with(|c| c.borrow_mut().in_callback = true);
            tramp(view, tick, scale, 1, 1);
            let _ = ANIM.try_with(|c| c.borrow_mut().in_callback = false);
        }
        if drawbot_display_list::is_enabled() && !hwnd.is_null() && IsWindow(hwnd) != 0 {
            InvalidateRect(hwnd, null(), 0);
        }
        return true;
    }
    false
}

pub fn cancel_animations() {
    let commit: Option<(*mut c_void, i64, f64)> = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        let out = if st.gpu_active {
            if st.zoom_active && st.zoom_view != 0 {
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
        st.drag_active = false;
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
                ANIM.with(|c| c.borrow_mut().in_callback = false);
            }
        }
        // Always-On Mode: keep GPU timeline visible and flicker-free via WS_CLIPCHILDREN!
    }
}

unsafe fn drive_display_list_frame(
    hwnd: HWND,
    view: *mut c_void,
    cur_start: f64,
    cur_scale: f64,
    target_start: f64,
    target_scale: f64,
    anchor_px: f64,
) -> bool {
    if !drawbot_display_list::is_enabled() {
        return false;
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
                tramp(view, cap_start, cap_scale, 1, 1);
                // Sync ground-truth Premiere view state (already clamped by SetViewRange) before UpdateWindow!
                let actual_start = *((view as *const u8).add(0x1C8) as *const i64);
                let actual_scale = *((view as *const u8).add(0x1D0) as *const f64);
                drawbot_display_list::notify_view_state(view, actual_start, actual_scale);
                InvalidateRect(hwnd, null(), 0);
                UpdateWindow(hwnd);
                drawbot_display_list::set_silent_replay_pose(None);
                if drawbot_display_list::take_silent_presented() {
                    return true;
                }
                return drawbot_display_list::replay_gpu_frame(hwnd, cur_start, cur_scale);
            }
        }
    }
    drawbot_display_list::replay_gpu_frame(hwnd, cur_start, cur_scale)
}

unsafe extern "system" fn hook_SetZoomAroundPoint(
    this: *mut c_void,
    new_scale_ptr: *const f64,
    anchor_ptr: *const i64,
) {
    let tramp: FnSetZoom = std::mem::transmute(TRAMP_SET_ZOOM.load(Ordering::Acquire));
    if crate::is_shutting_down()
        || this.is_null()
        || new_scale_ptr.is_null()
        || anchor_ptr.is_null()
        || !IN_WHEEL_DISPATCH.load(Ordering::Relaxed)
    {
        tramp(this, new_scale_ptr, anchor_ptr);
        return;
    }

    WHEEL_HANDLED_H_OR_Z.store(true, Ordering::Relaxed);
    let target_scale = *new_scale_ptr;
    let anchor_raw = *anchor_ptr;
    let anchor_x = *(anchor_ptr as *const i32);
    let cur_start_tick = *((this as *const u8).add(0x1C8) as *const i64);
    let cur_scale = *((this as *const u8).add(0x1D0) as *const f64);
    let header_w = *((this as *const u8).add(0x1A8) as *const i32);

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

    let hwnd = ACTIVE_WHEEL_HWND.load(Ordering::Acquire);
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
        if st.zoom_active && st.zoom_view == this as usize {
            st.zoom_target_log = (st.zoom_target_log + log_delta)
                .clamp(st.zoom_cur_log - 4.0, st.zoom_cur_log + 4.0);
        } else {
            st.zoom_active = true;
            st.zoom_view = this as usize;
            st.zoom_cur_log = cur_scale.ln();
            st.zoom_target_log = target_scale.ln();
            st.zoom_cur_start_tick = cur_start_tick as f64;
        }
        st.zoom_anchor_tick = anchor_raw;
        st.zoom_anchor_px = anchor_px;
        st.scroll_active = false;

        let prev_scale = st.zoom_cur_log.exp();
        let next_log = st.zoom_cur_log + (st.zoom_target_log - st.zoom_cur_log) * 0.25;
        let next_scale = next_log.exp();
        let delta_ticks = anchor_px * (prev_scale - next_scale) * gpu_timeline::TICKS_PER_SEC;
        st.zoom_cur_start_tick = (st.zoom_cur_start_tick + delta_ticks).max(0.0);
        st.zoom_cur_log = next_log;

        let dest_scale = st.zoom_target_log.exp();
        let dest_delta = anchor_px * (next_scale - dest_scale) * gpu_timeline::TICKS_PER_SEC;
        let dest_start = (st.zoom_cur_start_tick + dest_delta).max(0.0);

        ensure_timer(&mut st);
        st.in_callback = true;
        Some((
            st.zoom_cur_start_tick,
            next_scale,
            dest_start,
            dest_scale,
            drawbot_display_list::is_enabled() || gpu_timeline::is_enabled(),
        ))
    });

    if let Some((next_tick, next_scale, dest_start, dest_scale, try_gpu)) = step {
        let rendered = if try_gpu {
            if drawbot_display_list::is_enabled() {
                drive_display_list_frame(
                    hwnd,
                    this,
                    next_tick,
                    next_scale,
                    dest_start,
                    dest_scale,
                    anchor_px,
                )
            } else {
                gpu_timeline::render_gpu_frame(hwnd, next_tick, next_scale)
            }
        } else {
            false
        };
        if rendered {
            ANIM.with(|c| {
                let mut st = c.borrow_mut();
                st.gpu_active = true;
                st.in_callback = false;
            });
            return;
        }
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

    gpu_timeline::notify_view_state(this, start_tick, zoom_scale);
    drawbot_display_list::notify_view_state(this, start_tick, zoom_scale);

    if !IN_WHEEL_DISPATCH.load(Ordering::Relaxed) {
        let cur_tick = *((this as *const u8).add(0x1C8) as *const i64);
        let cur_scale = *((this as *const u8).add(0x1D0) as *const f64);
        let (msg_kind, wparam, lparam, msg_hwnd) = crate::current_dispatch_info();
        let scale_changed = (zoom_scale - cur_scale).abs() > cur_scale.abs() * 1e-6 + 1e-12;
        let moved = start_tick != cur_tick || scale_changed;

        if moved
            && !scale_changed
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
            let down_y = crate::lbutton_down_y();
            let started_on_sb = client_h > 80
                && ((down_y >= 0 && down_y >= client_h - 32)
                    || (down_y < 0 && y >= client_h - 32));

            // Accelerate Hand Tool (H) pans only; let horizontal scrollbar drags run natively
            // so the scrollbar thumb & long-range jumps never lose tile coverage.
            if !started_on_sb {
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
                        let rendered = drive_display_list_frame(
                            msg_hwnd, this, nt, zoom_scale, lookahead, zoom_scale, 0.0,
                        );
                        ANIM.with(|c| c.borrow_mut().in_callback = false);
                        if rendered {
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

        tramp(this, start_tick, zoom_scale, notify, redraw);
        return;
    }

    WHEEL_HANDLED_H_OR_Z.store(true, Ordering::Relaxed);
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

    let step: Option<(f64, f64, bool)> = ANIM.with(|cell| {
        let mut st = cell.borrow_mut();
        if st.in_callback || st.zoom_active {
            return None;
        }
        if st.scroll_active && st.scroll_view == this as usize {
            let cur_dir = st.scroll_target_tick - st.scroll_cur_tick;
            if cur_dir != 0.0 && cur_dir.signum() != (delta_tick as f64).signum() {
                st.scroll_cur_tick = cur_tick as f64;
                st.scroll_target_tick = start_tick as f64;
            } else {
                st.scroll_target_tick = (st.scroll_target_tick + delta_tick as f64).max(0.0);
            }
        } else {
            st.scroll_active = true;
            st.scroll_view = this as usize;
            st.scroll_cur_tick = cur_tick as f64;
            st.scroll_target_tick = start_tick as f64;
        }
        st.scroll_scale = zoom_scale;

        let next = st.scroll_cur_tick + (st.scroll_target_tick - st.scroll_cur_tick) * 0.25;
        st.scroll_cur_tick = next;
        ensure_timer(&mut st);
        st.in_callback = true;
        Some((
            next.max(0.0),
            st.scroll_target_tick.max(0.0),
            drawbot_display_list::is_enabled() || gpu_timeline::is_enabled(),
        ))
    });

    if let Some((next_tick, dest_tick, try_gpu)) = step {
        let rendered = if try_gpu {
            if drawbot_display_list::is_enabled() {
                drive_display_list_frame(
                    hwnd,
                    this,
                    next_tick,
                    zoom_scale,
                    dest_tick,
                    zoom_scale,
                    0.0,
                )
            } else {
                gpu_timeline::render_gpu_frame(hwnd, next_tick, zoom_scale)
            }
        } else {
            false
        };
        if rendered {
            ANIM.with(|c| {
                let mut st = c.borrow_mut();
                st.gpu_active = true;
                st.in_callback = false;
            });
            return;
        }
        tramp(this, next_tick.round() as i64, zoom_scale, notify, redraw);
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
        Step::GpuRender(hwnd, view, start_tick, scale, dest_start, dest_scale, anchor_px) => {
            if drawbot_display_list::is_enabled() {
                drive_display_list_frame(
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
            ANIM.with(|c| c.borrow_mut().in_callback = false);
        }
        Step::GpuCommit(view, start_tick, scale) => {
            redraw_coalescer::clear_burst();
            let tramp: FnSetViewRange =
                std::mem::transmute(TRAMP_SET_VIEW_RANGE.load(Ordering::Acquire));
            tramp(view, start_tick, scale, 1, 1);
            // Force a full-client repaint after commit so drawbot_display_list captures a fresh full-viewport GPU tile!
            let hwnd = ACTIVE_WHEEL_HWND.load(Ordering::Acquire);
            if drawbot_display_list::is_enabled() && !hwnd.is_null() {
                InvalidateRect(hwnd, null(), 0);
            }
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

            if hooked.is_empty() {
                Err("AOB signatures did not match this Premiere build".to_string())
            } else {
                Ok(hooked.join(", "))
            }
        }
    }
}
