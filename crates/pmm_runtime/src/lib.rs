#![allow(non_snake_case, clippy::missing_safety_doc)]

mod mods;

use pmm_core::pe::{get_text_section, hook_iat_all_modules, hook_iat_main};
use pmm_core::win32::*;
use pmm_core::{log_line, set_base_dir, Config, ModContext};
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
use std::thread;

static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static CUR_MSG_KIND: AtomicU32 = AtomicU32::new(0);
static CUR_MSG_WPARAM: AtomicUsize = AtomicUsize::new(0);
static CUR_MSG_LPARAM: AtomicIsize = AtomicIsize::new(0);
static CUR_MSG_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static LBUTTON_DOWN_X: AtomicI32 = AtomicI32::new(-1);
static LBUTTON_DOWN_Y: AtomicI32 = AtomicI32::new(-1);
static ORIG_DISPATCH_MESSAGE_W: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_BEGIN_PAINT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_END_PAINT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_DESTROY_WINDOW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_POST_QUIT_MESSAGE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

type FnDispatchMessageW = unsafe extern "system" fn(*const MSG) -> LRESULT;
type FnBeginPaint = unsafe extern "system" fn(HWND, *mut PAINTSTRUCT) -> HDC;
type FnEndPaint = unsafe extern "system" fn(HWND, *const PAINTSTRUCT) -> BOOL;
type FnDestroyWindow = unsafe extern "system" fn(HWND) -> BOOL;
type FnPostQuitMessage = unsafe extern "system" fn(i32);

#[inline]
pub fn is_shutting_down() -> bool {
    SHUTTING_DOWN.load(Ordering::Relaxed)
}

#[inline]
pub fn current_dispatch_info() -> (u32, usize, isize, HWND) {
    (
        CUR_MSG_KIND.load(Ordering::Relaxed),
        CUR_MSG_WPARAM.load(Ordering::Relaxed),
        CUR_MSG_LPARAM.load(Ordering::Relaxed),
        CUR_MSG_HWND.load(Ordering::Relaxed),
    )
}

#[inline]
pub fn lbutton_down_x() -> i32 {
    LBUTTON_DOWN_X.load(Ordering::Relaxed)
}

#[inline]
pub fn lbutton_down_y() -> i32 {
    LBUTTON_DOWN_Y.load(Ordering::Relaxed)
}

unsafe fn release_timeline_resources() {
    mods::smooth_timeline::on_destroy();
    mods::drawbot_display_list::release_all_now();
    mods::d2d_bitmap_pool::release_all_now();
    mods::drawbot_accel::release_all_now();
    mods::text_layout_cache::release_all_now();
}

unsafe extern "system" fn hook_DestroyWindow(hwnd: HWND) -> BOOL {
    if !hwnd.is_null() {
        let tl = mods::drawbot_display_list::timeline_hwnd();
        if !tl.is_null() && (hwnd == tl || IsChild(hwnd, tl) != 0) {
            log_line(
                "core",
                &format!(
                    "DestroyWindow({:p}) tearing down timeline_hwnd={:p} — releasing COM caches synchronously",
                    hwnd, tl
                ),
            );
            release_timeline_resources();
        }
    }
    let orig: FnDestroyWindow = std::mem::transmute(ORIG_DESTROY_WINDOW.load(Ordering::Acquire));
    orig(hwnd)
}

unsafe extern "system" fn hook_PostQuitMessage(exit_code: i32) {
    if !SHUTTING_DOWN.swap(true, Ordering::AcqRel) {
        log_line(
            "core",
            &format!("PostQuitMessage({exit_code}) — full synchronous teardown on UI thread"),
        );
        mods::redraw_coalescer::stop_flusher();
        release_timeline_resources();
    }
    let orig: FnPostQuitMessage =
        std::mem::transmute(ORIG_POST_QUIT_MESSAGE.load(Ordering::Acquire));
    orig(exit_code);
}

static PAINT_START_QPC: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

thread_local! {
    static SCRATCH_RGN: std::cell::Cell<HRGN> = const { std::cell::Cell::new(null_mut()) };
}

unsafe extern "system" fn hook_BeginPaint(hwnd: HWND, ps: *mut PAINTSTRUCT) -> HDC {
    let orig: FnBeginPaint = std::mem::transmute(ORIG_BEGIN_PAINT.load(Ordering::Acquire));
    if is_shutting_down() {
        return orig(hwnd, ps);
    }
    mods::stack_profiler::record_ui_thread();
    mods::gpu_timeline::on_begin_paint();
    if mods::stack_profiler::is_enabled() {
        let now = qpc_now();
        PAINT_START_QPC.store(now, Ordering::Relaxed);
        mods::stack_profiler::CURRENT_PAINT_START_QPC.store(now, Ordering::Relaxed);
    }
    mods::stack_profiler::IN_PAINT.store(true, Ordering::Relaxed);

    // Must query GetUpdateRgn BEFORE BeginPaint clears it!
    // SIMPLEREGION (2) guarantees the update region is ONE solid rectangle with zero holes.
    // COMPLEXREGION (3) (e.g. Alt+Tab / multi-rect partial paint) has a full-size bounding box
    // rcPaint with unpainted holes inside — NEVER treat COMPLEXREGION as a full tile capture!
    let is_simple_rgn = if mods::drawbot_display_list::is_enabled()
        && !hwnd.is_null()
        && hwnd == mods::drawbot_display_list::timeline_hwnd()
    {
        let rgn = SCRATCH_RGN
            .try_with(|c| {
                let mut h = c.get();
                if h.is_null() {
                    h = CreateRectRgn(0, 0, 0, 0);
                    c.set(h);
                }
                h
            })
            .unwrap_or(null_mut());
        !rgn.is_null() && GetUpdateRgn(hwnd, rgn, 0) == 2 // SIMPLEREGION
    } else {
        false
    };

    let hdc = orig(hwnd, ps);
    if !ps.is_null() {
        mods::drawbot_display_list::on_begin_paint(hwnd, (*ps).rcPaint, is_simple_rgn);
    } else {
        mods::drawbot_display_list::on_begin_paint(hwnd, RECT::default(), false);
    }
    hdc
}

unsafe extern "system" fn hook_EndPaint(hwnd: HWND, ps: *const PAINTSTRUCT) -> BOOL {
    let orig: FnEndPaint = std::mem::transmute(ORIG_END_PAINT.load(Ordering::Acquire));
    let ret = orig(hwnd, ps);
    if is_shutting_down() {
        return ret;
    }
    mods::drawbot_display_list::on_end_paint();
    mods::drawbot_accel::clear_region_cache();
    mods::gpu_timeline::on_end_paint(hwnd);
    mods::stack_profiler::IN_PAINT.store(false, Ordering::Relaxed);
    mods::stack_profiler::CURRENT_PAINT_START_QPC.store(0, Ordering::Relaxed);
    if mods::stack_profiler::is_enabled() {
        let start = PAINT_START_QPC.swap(0, Ordering::Relaxed);
        mods::stack_profiler::record_paint_duration_qpc(start);
    }
    ret
}

unsafe extern "system" fn hook_DispatchMessageW(msg: *const MSG) -> LRESULT {
    let orig: FnDispatchMessageW =
        std::mem::transmute(ORIG_DISPATCH_MESSAGE_W.load(Ordering::Acquire));
    if msg.is_null() || is_shutting_down() {
        return orig(msg);
    }
    let kind = (*msg).message;
    CUR_MSG_KIND.store(kind, Ordering::Relaxed);
    CUR_MSG_WPARAM.store((*msg).wParam, Ordering::Relaxed);
    CUR_MSG_LPARAM.store((*msg).lParam, Ordering::Relaxed);
    CUR_MSG_HWND.store((*msg).hwnd, Ordering::Relaxed);

    // 1. UI-thread smooth timeline animation tick
    if kind == WM_TIMER && (*msg).wParam == mods::smooth_timeline::EASE_TIMER_ID {
        mods::redraw_coalescer::mark_input_burst();
        mods::smooth_timeline::on_ui_timer_tick();
        return 0;
    }

    // 1b. DaVinci Resolve-style middle-mouse-button horizontal timeline pan
    match kind {
        WM_MBUTTONDOWN => {
            let x = ((*msg).lParam & 0xFFFF) as i16 as i32;
            let y = (((*msg).lParam >> 16) & 0xFFFF) as i16 as i32;
            if mods::smooth_timeline::begin_middle_pan((*msg).hwnd, x, y) {
                return 0;
            }
        }
        WM_MOUSEMOVE if mods::smooth_timeline::is_middle_pan_active() => {
            let x = ((*msg).lParam & 0xFFFF) as i16 as i32;
            if mods::smooth_timeline::update_middle_pan((*msg).hwnd, x) {
                return 0;
            }
        }
        WM_MBUTTONUP if mods::smooth_timeline::is_middle_pan_active() => {
            mods::smooth_timeline::finish_middle_pan();
            return 0;
        }
        WM_CAPTURECHANGED if mods::smooth_timeline::is_middle_pan_active() => {
            mods::smooth_timeline::finish_middle_pan();
        }
        _ => {}
    }

    // 2. Clean invalidation / safety cancellation events
    match kind {
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            mods::display_cache::invalidate_display_cache();
            mods::text_layout_cache::invalidate_text_layout_cache();
            mods::d2d_bitmap_pool::invalidate_bitmap_pool();
            mods::drawbot_accel::invalidate_drawbot_caches();
            mods::drawbot_display_list::invalidate_pyramid();
        }
        WM_LBUTTONDOWN => {
            let down_x = ((*msg).lParam & 0xFFFF) as i16 as i32;
            let down_y = (((*msg).lParam >> 16) & 0xFFFF) as i16 as i32;
            LBUTTON_DOWN_X.store(down_x, Ordering::Relaxed);
            LBUTTON_DOWN_Y.store(down_y, Ordering::Relaxed);
            mods::smooth_timeline::cancel_animations();
            let tl = mods::drawbot_display_list::timeline_hwnd();
            // Keep GPU tile pyramid intact when clicking inside the timeline so Hand Tool (H)
            // and horizontal scrollbar drags start immediately at 144 FPS; non-pan clicks invalidate on WM_LBUTTONUP.
            if tl.is_null() || (*msg).hwnd != tl {
                mods::drawbot_display_list::invalidate_pyramid();
            }
        }
        WM_LBUTTONUP => {
            let down_y = LBUTTON_DOWN_Y.swap(-1, Ordering::Relaxed);
            LBUTTON_DOWN_X.store(-1, Ordering::Relaxed);
            if !mods::smooth_timeline::finish_drag() {
                // Clicking/scrubbing strictly inside the Timecode Ruler (y in 28..56) only moves
                // the Playhead; because tiles are Playhead-free, keep the GPU pyramid intact!
                let ruler_only = down_y >= 28 && down_y < 56;
                if !ruler_only {
                    mods::drawbot_display_list::invalidate_pyramid();
                }
            }
        }
        WM_RBUTTONDOWN => {
            mods::smooth_timeline::cancel_animations();
            mods::drawbot_display_list::invalidate_pyramid();
        }
        WM_KEYDOWN => {
            // Defer pyramid invalidation until AFTER orig(msg) so ANY keyboard shortcut
            // (including ABNT2 layouts, custom bindings, =, -, \, Home, End) that triggers
            // SetZoomAroundPoint / SetViewRange animates smoothly on the intact GPU pyramid!
            mods::smooth_timeline::KEY_HANDLED_NAV.store(false, Ordering::Relaxed);
        }
        WM_DESTROY => {
            let tl = mods::drawbot_display_list::timeline_hwnd();
            if !tl.is_null() && (*msg).hwnd == tl {
                mods::smooth_timeline::on_destroy();
                mods::drawbot_display_list::release_all_now();
                mods::d2d_bitmap_pool::release_all_now();
                mods::drawbot_accel::release_all_now();
                mods::text_layout_cache::release_all_now();
            }
        }
        WM_QUIT => {
            mods::redraw_coalescer::stop_flusher();
            mods::smooth_timeline::on_destroy();
            mods::drawbot_display_list::release_all_now();
            mods::d2d_bitmap_pool::release_all_now();
            mods::drawbot_accel::release_all_now();
            mods::text_layout_cache::release_all_now();
        }
        _ => {}
    }

    // 3. Wheel & keyboard dispatch tracking for smooth_timeline + redraw_coalescer + stack_profiler
    let is_wheel = kind == WM_MOUSEWHEEL || kind == WM_MOUSEHWHEEL;
    let is_keydown = kind == WM_KEYDOWN;
    let wheel_qpc = if is_wheel {
        mods::stack_profiler::record_ui_thread();
        mods::redraw_coalescer::mark_input_burst();
        mods::smooth_timeline::set_active_wheel_hwnd((*msg).hwnd);
        mods::smooth_timeline::WHEEL_HANDLED_H_OR_Z.store(false, Ordering::Relaxed);
        mods::smooth_timeline::IN_WHEEL_DISPATCH.store(true, Ordering::Release);
        mods::stack_profiler::IN_WHEEL.store(true, Ordering::Relaxed);
        if mods::stack_profiler::is_enabled() {
            qpc_now()
        } else {
            0
        }
    } else {
        0
    };

    let ret = orig(msg);
    CUR_MSG_KIND.store(0, Ordering::Relaxed);

    if is_keydown {
        let vk = (*msg).wParam;
        // Modifiers, tool switches (H/V/Z), and Play/Pause (Space=0x20) never alter clips/waveforms
        // and tiles are Playhead-free — preserve the GPU pyramid for instant 144 FPS response!
        let is_mod_or_tool = (vk >= 0x10 && vk <= 0x12)
            || (vk >= 0xA0 && vk <= 0xA5)
            || vk == 0x20
            || vk == 0x48
            || vk == 0x56
            || vk == 0x5A;
        if !is_mod_or_tool && !mods::smooth_timeline::KEY_HANDLED_NAV.load(Ordering::Relaxed) {
            mods::smooth_timeline::cancel_animations();
            mods::drawbot_display_list::invalidate_pyramid();
        }
    }

    if is_wheel {
        mods::smooth_timeline::IN_WHEEL_DISPATCH.store(false, Ordering::Release);
        mods::stack_profiler::IN_WHEEL.store(false, Ordering::Relaxed);
        // If WM_MOUSEWHEEL didn't trigger horizontal scroll or zoom, it was a vertical track scroll -> invalidate pyramid!
        if !mods::smooth_timeline::WHEEL_HANDLED_H_OR_Z.load(Ordering::Relaxed) {
            mods::drawbot_display_list::invalidate_pyramid();
        }
        if wheel_qpc != 0 {
            mods::stack_profiler::record_wheel_duration_qpc(wheel_qpc);
        }
    }
    ret
}

unsafe fn bootstrap(dll_mod: HMODULE) {
    let mut buf = [0u16; 1024];
    let len = GetModuleFileNameW(dll_mod, buf.as_mut_ptr(), buf.len() as DWORD);
    let base_dir = if len > 0 {
        let p = PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]));
        p.parent().map(|d| d.to_path_buf()).unwrap_or_default()
    } else {
        PathBuf::new()
    };
    set_base_dir(base_dir.clone());
    log_line("core", "=== PremiereModManager Runtime v0.1 attached ===");

    // Core message-loop, paint & teardown hooks shared across all mods
    let h_dm = hook_iat_main(
        "USER32.dll",
        "DispatchMessageW",
        hook_DispatchMessageW as *mut c_void,
        &ORIG_DISPATCH_MESSAGE_W,
    );
    let h_bp = hook_iat_main(
        "USER32.dll",
        "BeginPaint",
        hook_BeginPaint as *mut c_void,
        &ORIG_BEGIN_PAINT,
    );
    let h_ep = hook_iat_main(
        "USER32.dll",
        "EndPaint",
        hook_EndPaint as *mut c_void,
        &ORIG_END_PAINT,
    );
    let mut h_dw = hook_iat_main(
        "USER32.dll",
        "DestroyWindow",
        hook_DestroyWindow as *mut c_void,
        &ORIG_DESTROY_WINDOW,
    );
    if !h_dw {
        h_dw = hook_iat_all_modules(
            "USER32.dll",
            "DestroyWindow",
            hook_DestroyWindow as *mut c_void,
            &ORIG_DESTROY_WINDOW,
            dll_mod,
        ) > 0;
    }
    let mut h_pq = hook_iat_main(
        "USER32.dll",
        "PostQuitMessage",
        hook_PostQuitMessage as *mut c_void,
        &ORIG_POST_QUIT_MESSAGE,
    );
    if !h_pq {
        h_pq = hook_iat_all_modules(
            "USER32.dll",
            "PostQuitMessage",
            hook_PostQuitMessage as *mut c_void,
            &ORIG_POST_QUIT_MESSAGE,
            dll_mod,
        ) > 0;
    }
    log_line(
        "core",
        &format!(
            "Core USER32 IAT hooks: DispatchMessageW={h_dm} BeginPaint={h_bp} EndPaint={h_ep} DestroyWindow={h_dw} PostQuitMessage={h_pq}"
        ),
    );

    let cfg = Config::load(&base_dir.join("pmm_config.ini"));
    // If mods/timeline_tweaks/mod.json exists (or user override in data_dir), let its enabled flag & settings drive built-in TimelineTweaks!
    let data_dir = pmm_core::data_dir().cloned().unwrap_or_else(|| base_dir.clone());
    let tt_override = data_dir.join("mods").join("timeline_tweaks").join("mod.json");
    let tt_base = base_dir.join("mods").join("timeline_tweaks").join("mod.json");
    let tt_manifest = pmm_core::manifest::ModManifest::load(&tt_override)
        .or_else(|_| pmm_core::manifest::ModManifest::load(&tt_base))
        .ok();
    let main_mod = GetModuleHandleW(null()) as *const u8;
    let ctx = ModContext {
        dll_module: dll_mod,
        main_module: main_mod,
        text_section: get_text_section(main_mod),
        config: cfg,
    };

    let mut smooth_on = true;
    let mut middle_pan_on = true;
    if let Some(ref tt) = tt_manifest {
        smooth_on = tt.enabled
            && tt
                .settings
                .get("smooth_144fps")
                .map(|val| {
                    matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
                })
                .unwrap_or(true);
        middle_pan_on = tt.enabled
            && tt
                .settings
                .get("middle_mouse_pan")
                .map(|val| {
                    matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes" | "on")
                })
                .unwrap_or(true);
    }
    mods::smooth_timeline::set_middle_pan_enabled(middle_pan_on);

    for m in mods::all_mods() {
        let enabled = if let Some(ref tt) = tt_manifest {
            let is_tt_component = tt.components.iter().any(|c| c == m.id());
            if is_tt_component {
                smooth_on
            } else {
                ctx.config.get_bool(m.id(), m.default_enabled())
            }
        } else {
            ctx.config.get_bool(m.id(), m.default_enabled())
        };
        if !enabled {
            log_line(m.id(), &format!("SKIPPED (disabled) — {}", m.name()));
            continue;
        }
        match m.init(&ctx) {
            Ok(info) => log_line(m.id(), &format!("LOADED — {} ({info})", m.name())),
            Err(err) => log_line(m.id(), &format!("FAILED — {} ({err})", m.name())),
        }
    }

    if middle_pan_on && !smooth_on {
        match mods::smooth_timeline::init_middle_pan_only(&ctx) {
            Ok(info) => log_line("middle_mouse_pan", &format!("LOADED — ({info})")),
            Err(err) => log_line("middle_mouse_pan", &format!("FAILED — ({err})")),
        }
    } else if middle_pan_on {
        log_line(
            "middle_mouse_pan",
            "ENABLED — DaVinci Resolve middle-mouse horizontal pan",
        );
    }

    // Load any enabled external plugin DLLs from mods/*/mod.json
    mods::external_loader::load_external_mods(&base_dir, &ctx);
}

#[no_mangle]
pub unsafe extern "system" fn DllMain(
    hinst: HINSTANCE,
    reason: DWORD,
    _reserved: *mut c_void,
) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        DisableThreadLibraryCalls(hinst);
        let h_usize = hinst as usize;
        thread::spawn(move || bootstrap(h_usize as HMODULE));
    } else if reason == DLL_PROCESS_DETACH {
        SHUTTING_DOWN.store(true, Ordering::Release);
        mods::redraw_coalescer::stop_flusher();
    }
    1
}
