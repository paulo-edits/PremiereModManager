#![allow(non_snake_case, dead_code)]

use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::win32::*;
use pmm_core::{log_line, Mod, ModContext};
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};

pub const TICKS_PER_SEC: f64 = 254_016_000_000.0;

// Unique 32B AOB for dvaui::drawbot::d2d::OSSurfaceInterface::FillPath (+0x1945FC30, 15B prologue)
const SIG_FILL_PATH: &str =
    "48 89 5C 24 08 48 89 74 24 10 57 48 83 EC 50 41 8B D9 49 8B C0 48 8B F2 48 8B F9 C7 44 24 20 01";
const PROLOGUE_FILL_PATH: usize = 15;

#[repr(C)]
#[derive(Copy, Clone)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const IID_ID2D1_DEVICE_CONTEXT: Guid = Guid {
    d1: 0xe8f7fe7a,
    d2: 0x191c,
    d3: 0x466d,
    d4: [0xad, 0x95, 0x97, 0x56, 0x78, 0xbd, 0xa9, 0x98],
};
const IID_ID2D1_HWND_RT: Guid = Guid {
    d1: 0x2cd90698,
    d2: 0x12e2,
    d3: 0x11dc,
    d4: [0x9f, 0xed, 0x00, 0x11, 0x43, 0xa0, 0x55, 0xf9],
};
const IID_ID2D1_DC_RT: Guid = Guid {
    d1: 0x1c51bc64,
    d2: 0xde61,
    d3: 0x46fd,
    d4: [0x98, 0x99, 0x63, 0xa5, 0xd8, 0xf0, 0x39, 0x50],
};
const IID_ID2D1_BITMAP1: Guid = Guid {
    d1: 0xa898a84c,
    d2: 0x3873,
    d3: 0x4588,
    d4: [0xb0, 0x8b, 0xeb, 0xbf, 0x97, 0x8d, 0xf0, 0x41],
};
const IID_IDXGI_SWAPCHAIN: Guid = Guid {
    d1: 0x310d36a0,
    d2: 0xd2e7,
    d3: 0x4c0a,
    d4: [0xaa, 0x04, 0x6a, 0x9d, 0x23, 0xb8, 0x88, 0x6a],
};

type FnFillPath = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, u32);
type FnDcBeginDraw = unsafe extern "system" fn(*mut c_void);
type FnDcEndDraw = unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32;

type FnQi = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
type FnCreateCommandList = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type FnSetTarget = unsafe extern "system" fn(*mut c_void, *mut c_void);
type FnGetTarget = unsafe extern "system" fn(*mut c_void, *mut *mut c_void);
type FnDrawImage = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const [f32; 2],
    *const [f32; 4],
    u32,
    u32,
);
type FnSetTransform = unsafe extern "system" fn(*mut c_void, *const [f32; 6]);
type FnPushClip = unsafe extern "system" fn(*mut c_void, *const [f32; 4], u32);
type FnPopClip = unsafe extern "system" fn(*mut c_void);
type FnClear = unsafe extern "system" fn(*mut c_void, *const [f32; 4]);
type FnCmdListClose = unsafe extern "system" fn(*mut c_void) -> i32;
type FnBindDc = unsafe extern "system" fn(*mut c_void, HDC, *const RECT) -> i32;
type FnBitmap1GetSurface = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type FnDxgiGetParent = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
type FnSwapChainPresent = unsafe extern "system" fn(*mut c_void, u32, u32) -> i32;

static ENABLED: AtomicBool = AtomicBool::new(false);
static TRAMP_FILL_PATH: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_DC_BEGIN_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_DC_END_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static HOOKED_VTBL: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

static TIMELINE_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TIMELINE_DC: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static REF_START_TICK: AtomicI64 = AtomicI64::new(0);
static REF_ZOOM_SCALE_BITS: AtomicU64 = AtomicU64::new(0);
static REF_HEADER_W: AtomicU32 = AtomicU32::new(260);
static REPLAY_FRAMES: AtomicU64 = AtomicU64::new(0);
static REFRESH_PENDING: AtomicBool = AtomicBool::new(false);
static LAST_REFRESH_QPC: AtomicU64 = AtomicU64::new(0);

#[derive(Copy, Clone, PartialEq, Eq)]
enum RtKind {
    Unknown,
    HwndRt,
    DcRt,
    DeviceContext,
}

struct ActiveRecord {
    dc: *mut c_void,
    orig_target: *mut c_void,
    cmd_list: *mut c_void,
    ref_start_tick: f64,
    ref_zoom_scale: f64,
    header_w: f32,
    draw_calls: u32,
}

struct CachedDisplayList {
    hwnd: HWND,
    dc: *mut c_void,
    rt_kind: RtKind,
    swapchain: *mut c_void, // optional, if DeviceContext is SwapChain-backed
    cmd_list: *mut c_void,
    ref_start_tick: f64,
    ref_zoom_scale: f64,
    header_w: f32,
}

thread_local! {
    static CURRENT_PAINT_HWND: RefCell<HWND> = const { RefCell::new(null_mut()) };
    static CURRENT_PAINT_IS_FULL: RefCell<bool> = const { RefCell::new(false) };
    static IN_REPLAY: RefCell<bool> = const { RefCell::new(false) };
    static ACTIVE_RECORD: RefCell<Option<ActiveRecord>> = const { RefCell::new(None) };
    static CACHED_DL: RefCell<Option<CachedDisplayList>> = const { RefCell::new(None) };
}

#[inline]
unsafe fn com_release(p: *mut c_void) {
    if !p.is_null() {
        let vtbl = *(p as *const *const *const c_void);
        let f: FnRelease = std::mem::transmute(*vtbl.add(2));
        f(p);
    }
}

#[inline]
unsafe fn com_qi(p: *mut c_void, iid: &Guid) -> *mut c_void {
    if p.is_null() {
        return null_mut();
    }
    let vtbl = *(p as *const *const *const c_void);
    let qi: FnQi = std::mem::transmute(*vtbl.add(0));
    let mut out: *mut c_void = null_mut();
    if qi(p, iid, &mut out) >= 0 {
        out
    } else {
        null_mut()
    }
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Returns true if the current pan/zoom has drifted far enough from the captured Display List
/// that Premiere should refresh it mid-gesture (prevents huge empty margins on deep zoom-out or long pan),
/// while guarding with REFRESH_PENDING so we NEVER spam SetViewRange every 8ms before WM_PAINT finishes!
pub fn needs_refresh(start_tick: f64, zoom_scale: f64) -> bool {
    if !ENABLED.load(Ordering::Relaxed) || !(zoom_scale > 0.0 && zoom_scale.is_finite()) {
        return false;
    }
    if REFRESH_PENDING.load(Ordering::Acquire) {
        // Safety timeout: if Premiere didn't paint within 200ms, allow retry
        let mut freq: i64 = 1;
        unsafe { QueryPerformanceFrequency(&mut freq) };
        let elapsed_ms = (qpc_now().saturating_sub(LAST_REFRESH_QPC.load(Ordering::Relaxed)) as u128
            * 1000)
            / (freq.max(1) as u128);
        if elapsed_ms < 200 {
            return false;
        }
        REFRESH_PENDING.store(false, Ordering::Release);
    }
    CACHED_DL.with(|cell| {
        let guard = cell.borrow();
        let Some(dl) = guard.as_ref() else {
            return false;
        };
        let scale_x = dl.ref_zoom_scale / zoom_scale;
        let dx = (dl.ref_start_tick - start_tick) / (zoom_scale * TICKS_PER_SEC);
        scale_x < 0.62 || scale_x > 1.95 || dx.abs() > 550.0
    })
}

pub fn mark_refresh_dispatched() {
    LAST_REFRESH_QPC.store(qpc_now(), Ordering::Relaxed);
    REFRESH_PENDING.store(true, Ordering::Release);
}

pub fn notify_view_state(timeline_view: *mut c_void, start_tick: i64, zoom_scale: f64) {
    if zoom_scale > 0.0 && zoom_scale.is_finite() {
        REF_START_TICK.store(start_tick, Ordering::Relaxed);
        REF_ZOOM_SCALE_BITS.store(zoom_scale.to_bits(), Ordering::Relaxed);
    }
    if !timeline_view.is_null() {
        unsafe {
            let hw = *((timeline_view as *const u8).add(0x1A8) as *const i32);
            if hw >= 80 && hw <= 1200 {
                REF_HEADER_W.store(hw as u32, Ordering::Relaxed);
            }
        }
    }
}

pub fn set_timeline_hwnd(hwnd: HWND) {
    if !hwnd.is_null() {
        TIMELINE_HWND.store(hwnd, Ordering::Release);
    }
}

pub fn on_begin_paint(hwnd: HWND, paint_w: i32, paint_h: i32) {
    if ENABLED.load(Ordering::Relaxed) {
        let mut is_full = false;
        if !hwnd.is_null() && paint_w > 0 && paint_h > 0 {
            let mut rc = RECT::default();
            unsafe {
                if GetClientRect(hwnd, &mut rc) != 0 {
                    let cw = rc.right - rc.left;
                    let ch = rc.bottom - rc.top;
                    // Only capture/replace the Display List on full-viewport paints (>= 75% of timeline area),
                    // NEVER on tiny partial dirty-rect repaints (hover, playhead tick, single-clip click)!
                    is_full = cw >= 200
                        && ch >= 120
                        && paint_w * 4 >= cw * 3
                        && paint_h * 4 >= ch * 3;
                }
            }
        }
        CURRENT_PAINT_HWND.with(|h| *h.borrow_mut() = hwnd);
        CURRENT_PAINT_IS_FULL.with(|f| *f.borrow_mut() = is_full);
    }
}

pub fn on_end_paint() {
    if ENABLED.load(Ordering::Relaxed) {
        CURRENT_PAINT_HWND.with(|h| *h.borrow_mut() = null_mut());
        CURRENT_PAINT_IS_FULL.with(|f| *f.borrow_mut() = false);
    }
}

unsafe fn install_dc_vtable_hooks(dc: *mut c_void) {
    let vtbl = *(dc as *const *mut *mut c_void);
    if vtbl.is_null() {
        return;
    }
    if HOOKED_VTBL
        .compare_exchange(null_mut(), vtbl as *mut c_void, Ordering::AcqRel, Ordering::Relaxed)
        .is_err()
    {
        return;
    }

    let slot_begin = vtbl.add(48); // ID2D1RenderTarget::BeginDraw (+0x180)
    let slot_end = vtbl.add(49); // ID2D1RenderTarget::EndDraw (+0x188)

    let mut old_prot: DWORD = 0;
    if VirtualProtect(
        slot_begin as *mut c_void,
        16,
        PAGE_READWRITE,
        &mut old_prot,
    ) != 0
    {
        ORIG_DC_BEGIN_DRAW.store(*slot_begin as *mut c_void, Ordering::Release);
        ORIG_DC_END_DRAW.store(*slot_end as *mut c_void, Ordering::Release);
        *slot_begin = hook_DcBeginDraw as *mut c_void;
        *slot_end = hook_DcEndDraw as *mut c_void;
        let mut dummy: DWORD = 0;
        VirtualProtect(slot_begin as *mut c_void, 16, old_prot, &mut dummy);

        // Identify exact RenderTarget flavor for logging
        let is_hwnd = com_qi(dc, &IID_ID2D1_HWND_RT);
        let is_dcrt = com_qi(dc, &IID_ID2D1_DC_RT);
        let kind_str = if !is_hwnd.is_null() {
            com_release(is_hwnd);
            "ID2D1HwndRenderTarget"
        } else if !is_dcrt.is_null() {
            com_release(is_dcrt);
            "ID2D1DCRenderTarget"
        } else {
            "ID2D1DeviceContext (DXGI)"
        };
        log_line(
            "drawbot_display_list",
            &format!("Hooked D2D BeginDraw/EndDraw vtable on {kind_str} (dc={:p})", dc),
        );
    }
}

unsafe extern "system" fn hook_FillPath(
    surface: *mut c_void,
    brush: *mut c_void,
    path: *mut c_void,
    fill_type: u32,
) {
    let tramp: FnFillPath = std::mem::transmute(TRAMP_FILL_PATH.load(Ordering::Acquire));

    if !surface.is_null() {
        let paint_hwnd = CURRENT_PAINT_HWND.with(|h| *h.borrow());
        let tl_hwnd = TIMELINE_HWND.load(Ordering::Acquire);
        if !paint_hwnd.is_null() && paint_hwnd == tl_hwnd {
            ACTIVE_RECORD.with(|r| {
                if let Some(rec) = r.borrow_mut().as_mut() {
                    rec.draw_calls = rec.draw_calls.saturating_add(1);
                }
            });
            let rt = *((surface as *const u8).add(0x60) as *const *mut c_void);
            if !rt.is_null() {
                if TIMELINE_DC.load(Ordering::Relaxed) != rt {
                    let dc11 = com_qi(rt, &IID_ID2D1_DEVICE_CONTEXT);
                    if !dc11.is_null() {
                        install_dc_vtable_hooks(dc11);
                        TIMELINE_DC.store(rt, Ordering::Release);
                        com_release(dc11);
                    }
                }
            }
        }
    }

    tramp(surface, brush, path, fill_type);
}

unsafe extern "system" fn hook_DcBeginDraw(dc: *mut c_void) {
    let orig: FnDcBeginDraw = std::mem::transmute(ORIG_DC_BEGIN_DRAW.load(Ordering::Acquire));
    orig(dc);

    if IN_REPLAY.with(|r| *r.borrow()) {
        return;
    }

    let paint_hwnd = CURRENT_PAINT_HWND.with(|h| *h.borrow());
    let is_full = CURRENT_PAINT_IS_FULL.with(|f| *f.borrow());
    let tl_hwnd = TIMELINE_HWND.load(Ordering::Acquire);
    let tl_dc = TIMELINE_DC.load(Ordering::Acquire);
    if !is_full || paint_hwnd.is_null() || paint_hwnd != tl_hwnd || dc != tl_dc {
        return;
    }

    let sc = f64::from_bits(REF_ZOOM_SCALE_BITS.load(Ordering::Relaxed));
    if !(sc > 0.0 && sc.is_finite()) {
        return;
    }

    let dc11 = com_qi(dc, &IID_ID2D1_DEVICE_CONTEXT);
    if dc11.is_null() {
        return;
    }

    let vtbl = *(dc11 as *const *const *const c_void);
    let get_target: FnGetTarget = std::mem::transmute(*vtbl.add(75));
    let create_cl: FnCreateCommandList = std::mem::transmute(*vtbl.add(67));
    let set_target: FnSetTarget = std::mem::transmute(*vtbl.add(74));

    let mut orig_target: *mut c_void = null_mut();
    get_target(dc11, &mut orig_target);
    if !orig_target.is_null() {
        let mut cmd_list: *mut c_void = null_mut();
        if create_cl(dc11, &mut cmd_list) >= 0 && !cmd_list.is_null() {
            set_target(dc11, cmd_list);
            let st = REF_START_TICK.load(Ordering::Relaxed) as f64;
            let hw = REF_HEADER_W.load(Ordering::Relaxed) as f32;
            ACTIVE_RECORD.with(|r| {
                if let Some(old) = r.borrow_mut().take() {
                    com_release(old.cmd_list);
                    com_release(old.orig_target);
                }
                *r.borrow_mut() = Some(ActiveRecord {
                    dc,
                    orig_target,
                    cmd_list,
                    ref_start_tick: st,
                    ref_zoom_scale: sc,
                    header_w: hw,
                    draw_calls: 0,
                });
            });
        } else {
            com_release(orig_target);
        }
    }
    com_release(dc11);
}

unsafe extern "system" fn hook_DcEndDraw(
    dc: *mut c_void,
    tag1: *mut u64,
    tag2: *mut u64,
) -> i32 {
    let orig_begin: FnDcBeginDraw =
        std::mem::transmute(ORIG_DC_BEGIN_DRAW.load(Ordering::Acquire));
    let orig_end: FnDcEndDraw = std::mem::transmute(ORIG_DC_END_DRAW.load(Ordering::Acquire));

    if IN_REPLAY.with(|r| *r.borrow()) {
        return orig_end(dc, tag1, tag2);
    }

    let rec = ACTIVE_RECORD.with(|r| {
        let matches = r.borrow().as_ref().map_or(false, |a| a.dc == dc);
        if matches {
            r.borrow_mut().take()
        } else {
            None
        }
    });

    let Some(rec) = rec else {
        return orig_end(dc, tag1, tag2);
    };

    // 1. Finish recording pass on CommandList
    let hr_rec = orig_end(dc, tag1, tag2);
    let cl_vtbl = *(rec.cmd_list as *const *const *const c_void);
    let cl_close: FnCmdListClose = std::mem::transmute(*cl_vtbl.add(5));
    let hr_close = cl_close(rec.cmd_list);

    // 2. Restore original target and replay the recorded CommandList onto it for this WM_PAINT!
    let dc11 = com_qi(dc, &IID_ID2D1_DEVICE_CONTEXT);
    let mut hr_final = hr_rec;
    let mut swapchain: *mut c_void = null_mut();
    let mut rt_kind = RtKind::DeviceContext;

    if !dc11.is_null() {
        let vtbl = *(dc11 as *const *const *const c_void);
        let set_target: FnSetTarget = std::mem::transmute(*vtbl.add(74));
        let set_xform: FnSetTransform = std::mem::transmute(*vtbl.add(30));
        let draw_img: FnDrawImage = std::mem::transmute(*vtbl.add(83));

        set_target(dc11, rec.orig_target);

        let identity = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        orig_begin(dc);
        set_xform(dc11, &identity);
        if hr_close >= 0 {
            draw_img(dc11, rec.cmd_list, null(), null(), 1, 0);
        }
        hr_final = orig_end(dc, tag1, tag2);

        // Detect RT type & optional SwapChain for direct 144 FPS replay
        let is_hwnd = com_qi(dc, &IID_ID2D1_HWND_RT);
        if !is_hwnd.is_null() {
            rt_kind = RtKind::HwndRt;
            com_release(is_hwnd);
        } else {
            let is_dcrt = com_qi(dc, &IID_ID2D1_DC_RT);
            if !is_dcrt.is_null() {
                rt_kind = RtKind::DcRt;
                com_release(is_dcrt);
            } else {
                // Check if orig_target is ID2D1Bitmap1 -> IDXGISurface -> IDXGISwapChain
                let bmp1 = com_qi(rec.orig_target, &IID_ID2D1_BITMAP1);
                if !bmp1.is_null() {
                    let bvtbl = *(bmp1 as *const *const *const c_void);
                    let get_surf: FnBitmap1GetSurface = std::mem::transmute(*bvtbl.add(14));
                    let mut surf: *mut c_void = null_mut();
                    if get_surf(bmp1, &mut surf) >= 0 && !surf.is_null() {
                        let svtbl = *(surf as *const *const *const c_void);
                        let get_parent: FnDxgiGetParent = std::mem::transmute(*svtbl.add(6));
                        let mut sc_ptr: *mut c_void = null_mut();
                        if get_parent(surf, &IID_IDXGI_SWAPCHAIN, &mut sc_ptr) >= 0 && !sc_ptr.is_null() {
                            swapchain = sc_ptr;
                        }
                        com_release(surf);
                    }
                    com_release(bmp1);
                }
            }
        }
        com_release(dc11);
    }

    com_release(rec.orig_target);

    // Only accept/replace CACHED_DL if this BeginDraw..EndDraw pass actually drew the full timeline
    // (>= 40 FillPath calls). Prevents ruler-only or tiny partial passes from blanking out the tracks!
    if hr_close >= 0 && rec.draw_calls >= 40 {
        REFRESH_PENDING.store(false, Ordering::Release);
        let hwnd = TIMELINE_HWND.load(Ordering::Acquire);
        CACHED_DL.with(|cell| {
            let first = cell.borrow().is_none();
            if let Some(old) = cell.borrow_mut().take() {
                com_release(old.cmd_list);
                com_release(old.swapchain);
            }
            *cell.borrow_mut() = Some(CachedDisplayList {
                hwnd,
                dc,
                rt_kind,
                swapchain,
                cmd_list: rec.cmd_list,
                ref_start_tick: rec.ref_start_tick,
                ref_zoom_scale: rec.ref_zoom_scale,
                header_w: rec.header_w,
            });
            if first {
                log_line(
                    "drawbot_display_list",
                    &format!(
                        "Captured FIRST native ID2D1CommandList! (draws={}, swapchain={:p}, ref_scale={:.6}, header_w={:.0})",
                        rec.draw_calls, swapchain, rec.ref_zoom_scale, rec.header_w
                    ),
                );
            }
        });
    } else {
        com_release(rec.cmd_list);
        com_release(swapchain);
    }

    hr_final
}

/// Replays Premiere's recorded native vector `ID2D1CommandList` at 120–144 FPS with pan/zoom GPU transform!
pub unsafe fn replay_gpu_frame(hwnd: HWND, start_tick: f64, zoom_scale: f64) -> bool {
    if !ENABLED.load(Ordering::Relaxed) || hwnd.is_null() || zoom_scale <= 0.0 || !zoom_scale.is_finite() {
        return false;
    }

    let orig_begin_ptr = ORIG_DC_BEGIN_DRAW.load(Ordering::Acquire);
    let orig_end_ptr = ORIG_DC_END_DRAW.load(Ordering::Acquire);
    if orig_begin_ptr.is_null() || orig_end_ptr.is_null() {
        return false;
    }
    let orig_begin: FnDcBeginDraw = std::mem::transmute(orig_begin_ptr);
    let orig_end: FnDcEndDraw = std::mem::transmute(orig_end_ptr);

    CACHED_DL.with(|cell| {
        let guard = cell.borrow();
        let Some(dl) = guard.as_ref() else {
            return false;
        };
        if dl.hwnd != hwnd || dl.dc.is_null() || dl.cmd_list.is_null() {
            return false;
        }

        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc) == 0 {
            return false;
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        if w < 100.0 || h < 80.0 {
            return false;
        }

        let t0 = qpc_now();
        let dc11 = com_qi(dl.dc, &IID_ID2D1_DEVICE_CONTEXT);
        if dc11.is_null() {
            return false;
        }

        let mut bound_hdc: HDC = null_mut();
        if dl.rt_kind == RtKind::DcRt {
            let dcrt = com_qi(dl.dc, &IID_ID2D1_DC_RT);
            if !dcrt.is_null() {
                bound_hdc = GetDC(hwnd);
                if !bound_hdc.is_null() {
                    let vtbl = *(dcrt as *const *const *const c_void);
                    let bind_dc: FnBindDc = std::mem::transmute(*vtbl.add(57)); // ID2D1DCRenderTarget::BindDC
                    let _ = bind_dc(dcrt, bound_hdc, &rc);
                }
                com_release(dcrt);
            }
        }

        IN_REPLAY.with(|r| *r.borrow_mut() = true);

        let vtbl = *(dc11 as *const *const *const c_void);
        let set_xform: FnSetTransform = std::mem::transmute(*vtbl.add(30));
        let push_clip: FnPushClip = std::mem::transmute(*vtbl.add(45));
        let pop_clip: FnPopClip = std::mem::transmute(*vtbl.add(46));
        let clear_fn: FnClear = std::mem::transmute(*vtbl.add(47));
        let draw_img: FnDrawImage = std::mem::transmute(*vtbl.add(83));

        let identity = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        let hw = dl.header_w.clamp(80.0, w * 0.5);
        let top_bar_h = 28.0f32;
        let sb = 26.0f32; // Exclude full right vertical scrollbar + bottom horizontal scrollbar + circular zoom handles
        let track_r = (w - sb).max(hw + 32.0);
        let track_b = (h - sb).max(top_bar_h + 32.0);
        let scale_x = (dl.ref_zoom_scale / zoom_scale).clamp(0.05, 20.0) as f32;
        let ticks_per_px = zoom_scale * TICKS_PER_SEC;
        let dx = ((dl.ref_start_tick - start_tick) / ticks_per_px) as f32;

        orig_begin(dl.dc);
        set_xform(dc11, &identity);

        // Pass 1: Static left track headers (0..hw) — stays 100% locked & razor-sharp
        let left_rc = [0.0f32, 0.0, hw, h];
        push_clip(dc11, &left_rc, 1);
        draw_img(dc11, dl.cmd_list, null(), &left_rc, 1, 0);
        pop_clip(dc11);

        // Pass 2: Static top sequence tab bar (hw..w, 0..32)
        let top_rc = [hw, 0.0, w, top_bar_h];
        let top_off = [hw, 0.0f32];
        push_clip(dc11, &top_rc, 1);
        draw_img(dc11, dl.cmd_list, &top_off, &top_rc, 1, 0);
        pop_clip(dc11);

        // Pass 3: Static right vertical scrollbar & bottom horizontal scrollbar (never shrink/drift on zoom!)
        let right_sb = [track_r, top_bar_h, w, h];
        let right_off = [track_r, top_bar_h];
        push_clip(dc11, &right_sb, 1);
        draw_img(dc11, dl.cmd_list, &right_off, &right_sb, 1, 0);
        pop_clip(dc11);

        let bot_sb = [hw, track_b, track_r, h];
        let bot_off = [hw, track_b];
        push_clip(dc11, &bot_sb, 1);
        draw_img(dc11, dl.cmd_list, &bot_off, &bot_sb, 1, 0);
        pop_clip(dc11);

        // Pass 4: 120 FPS GPU Pan/Zoom of Premiere's native vector Timeline + Ruler!
        // Strictly cropped to [hw, top_bar_h, track_r, track_b] so headers & scrollbars NEVER drift or duplicate!
        let track_rc = [hw, top_bar_h, track_r, track_b];
        let track_off = [hw, top_bar_h];
        push_clip(dc11, &track_rc, 1);
        let bg = [0.059f32, 0.067, 0.094, 1.0];
        clear_fn(dc11, &bg);
        let mat = [scale_x, 0.0, 0.0, 1.0, hw * (1.0 - scale_x) + dx, 0.0];
        set_xform(dc11, &mat);
        draw_img(dc11, dl.cmd_list, &track_off, &track_rc, 1, 0);
        set_xform(dc11, &identity);
        pop_clip(dc11);

        let hr = orig_end(dl.dc, null_mut(), null_mut());

        if !dl.swapchain.is_null() {
            let sc_vtbl = *(dl.swapchain as *const *const *const c_void);
            let present: FnSwapChainPresent = std::mem::transmute(*sc_vtbl.add(8));
            let _ = present(dl.swapchain, 0, 0);
        }

        IN_REPLAY.with(|r| *r.borrow_mut() = false);

        if !bound_hdc.is_null() {
            ReleaseDC(hwnd, bound_hdc);
        }
        com_release(dc11);

        let fnum = REPLAY_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
        if fnum == 1 || fnum % 120 == 0 {
            let mut freq: i64 = 1;
            QueryPerformanceFrequency(&mut freq);
            let us = (qpc_now().saturating_sub(t0) as u128 * 1_000_000) / (freq.max(1) as u128);
            log_line(
                "drawbot_display_list",
                &format!(
                    "GPU DisplayList replay #{fnum}: {:.2} ms (hr=0x{hr:08X}, scale_x={scale_x:.2}, dx={dx:.1})",
                    us as f64 / 1000.0
                ),
            );
        }

        hr >= 0
    })
}

pub struct DrawbotDisplayListMod;

impl Mod for DrawbotDisplayListMod {
    fn id(&self) -> &'static str {
        "drawbot_display_list"
    }

    fn name(&self) -> &'static str {
        "Native Direct2D ID2D1CommandList Recorder & 144 FPS GPU Replay"
    }

    fn init(&self, ctx: &ModContext) -> Result<String, String> {
        let Some((text_base, text_len)) = ctx.text_section else {
            return Err("main module .text section not found".to_string());
        };
        unsafe {
            let page = alloc_trampoline_page();
            if page.is_null() {
                return Err("VirtualAlloc trampoline page failed".to_string());
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_FILL_PATH) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_FILL_PATH,
                    hook_FillPath as *const c_void,
                    page,
                    &TRAMP_FILL_PATH,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    ENABLED.store(true, Ordering::Release);
                    return Ok(format!("FillPath(+0x{rva:X}) -> ID2D1CommandList GPU Replay"));
                }
            }
            Err("FillPath AOB not found".to_string())
        }
    }
}
