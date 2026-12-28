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

const MAX_PYRAMID_TILES: usize = 16;
const TOP_BAR_H: f32 = 28.0;
// Premiere's right vertical scrollbar + border is ~28-30px wide; bottom horizontal scrollbar + border is ~24px tall.
// Cropping tiles strictly inside these margins prevents the vertical scrollbar from EVER being baked into scaled tiles!
const RIGHT_SB_W: f32 = 30.0;
const BOT_SB_H: f32 = 26.0;
const THEME_BG: [f32; 4] = [0.059, 0.067, 0.094, 1.0];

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

#[repr(C)]
#[derive(Copy, Clone)]
struct D2D1PixelFormat {
    format: u32,
    alpha_mode: u32,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct D2D1BitmapProperties1 {
    pixel_format: D2D1PixelFormat,
    dpi_x: f32,
    dpi_y: f32,
    bitmap_options: u32,
    color_context: *mut c_void,
}

type FnFillPath = unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, u32);
type FnDcBeginDraw = unsafe extern "system" fn(*mut c_void);
type FnDcEndDraw = unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32;

type FnQi = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
type FnCreateBitmap1 = unsafe extern "system" fn(
    *mut c_void,
    u64, // D2D1_SIZE_U { width: u32, height: u32 } packed
    *const c_void,
    u32,
    *const D2D1BitmapProperties1,
    *mut *mut c_void,
) -> i32;
type FnGetDpi = unsafe extern "system" fn(*mut c_void, *mut f32, *mut f32);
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
static TIMELINE_VIEW_PTR: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TIMELINE_DC: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static REF_START_TICK: AtomicI64 = AtomicI64::new(0);
static REF_ZOOM_SCALE_BITS: AtomicU64 = AtomicU64::new(0);
static REF_HEADER_W: AtomicU32 = AtomicU32::new(260);
static REPLAY_FRAMES: AtomicU64 = AtomicU64::new(0);
static PYRAMID_GEN: AtomicU64 = AtomicU64::new(1);
static LAST_PRECAP_QPC: AtomicU64 = AtomicU64::new(0);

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
    view_w: f32,
    view_h: f32,
    draw_calls: u32,
}

struct CachedTile {
    cmd_list: *mut c_void,
    start_tick: f64,
    end_tick: f64,
    zoom_scale: f64,
    header_w: f32,
    track_r: f32,
    track_b: f32,
    view_w: f32,
    view_h: f32,
    last_used: u64,
}

struct PyramidState {
    gen: u64,
    hwnd: HWND,
    dc: *mut c_void,
    rt_kind: RtKind,
    swapchain: *mut c_void,
    tiles: Vec<CachedTile>,
    latest_idx: usize,
    use_counter: u64,
}

impl PyramidState {
    unsafe fn clear_tiles(&mut self) {
        for t in self.tiles.drain(..) {
            com_release(t.cmd_list);
        }
        self.latest_idx = 0;
    }

    unsafe fn check_gen(&mut self) {
        let g = PYRAMID_GEN.load(Ordering::Acquire);
        if g != self.gen {
            self.clear_tiles();
            self.gen = g;
        }
    }

    unsafe fn insert_tile(&mut self, tile: CachedTile) {
        self.check_gen();

        // If viewport size changed, clear old tiles so geometry/scrollbars stay exact
        if let Some(first) = self.tiles.first() {
            if (first.view_w - tile.view_w).abs() > 2.0 || (first.view_h - tile.view_h).abs() > 2.0 {
                self.clear_tiles();
            }
        }

        // Replace an existing tile ONLY if it covers nearly the same zoom octave & horizontal span
        let new_span = (tile.end_tick - tile.start_tick).max(1.0);
        for (i, ex) in self.tiles.iter_mut().enumerate() {
            let ratio = ex.zoom_scale / tile.zoom_scale;
            if ratio >= 0.85 && ratio <= 1.18 {
                let ov_start = ex.start_tick.max(tile.start_tick);
                let ov_end = ex.end_tick.min(tile.end_tick);
                let ov = (ov_end - ov_start).max(0.0);
                if ov / new_span >= 0.78 {
                    com_release(ex.cmd_list);
                    *ex = tile;
                    self.latest_idx = i;
                    return;
                }
            }
        }

        // Evict LRU if full, NEVER evicting the single widest-zoom overview tile!
        if self.tiles.len() >= MAX_PYRAMID_TILES {
            let widest_idx = self
                .tiles
                .iter()
                .enumerate()
                .max_by(|a, b| a.1.zoom_scale.partial_cmp(&b.1.zoom_scale).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(i, _)| i)
                .unwrap_or(0);

            let victim = self
                .tiles
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != widest_idx)
                .min_by_key(|(_, t)| t.last_used)
                .map(|(i, _)| i)
                .unwrap_or(0);

            com_release(self.tiles[victim].cmd_list);
            self.tiles[victim] = tile;
            self.latest_idx = victim;
            return;
        }

        self.tiles.push(tile);
        self.latest_idx = self.tiles.len() - 1;
    }

    /// Computes how many pixels on the left and right edges of `[start_tick .. end_tick]` are
    /// uncovered by any cached tile in the pyramid, and whether the best covering tile is too blurry.
    fn coverage_gap(&self, start_tick: f64, zoom_scale: f64, view_w: f32) -> (f32, f32, f64) {
        if self.tiles.is_empty() {
            return (view_w, view_w, 999.0);
        }
        let hw = self.tiles[self.latest_idx].header_w;
        let track_w = (view_w - RIGHT_SB_W - hw).max(64.0) as f64;
        let ticks_per_px = zoom_scale * TICKS_PER_SEC;
        let end_tick = start_tick + track_w * ticks_per_px;

        // Collect intervals [a, b] of tiles with reasonable scale relative to zoom_scale
        let mut intervals: Vec<(f64, f64)> = Vec::with_capacity(self.tiles.len());
        let mut best_zoom_in_ratio = 999.0f64;

        for t in &self.tiles {
            let ratio = t.zoom_scale / zoom_scale; // >1 means tile is coarser (zoomed in relative to tile)
            if ratio >= 0.08 && ratio <= 8.0 && t.end_tick > start_tick && t.start_tick < end_tick {
                let a = t.start_tick.max(start_tick);
                let b = t.end_tick.min(end_tick);
                intervals.push((a, b));
                // Check if this tile covers the middle 60% of the viewport
                let mid_l = start_tick + (end_tick - start_tick) * 0.2;
                let mid_r = start_tick + (end_tick - start_tick) * 0.8;
                if t.start_tick <= mid_l && t.end_tick >= mid_r {
                    best_zoom_in_ratio = best_zoom_in_ratio.min(ratio);
                }
            }
        }

        if intervals.is_empty() {
            return (track_w as f32, track_w as f32, 999.0);
        }

        intervals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let mut merged_end = intervals[0].1;
        let mut max_gap_ticks = (intervals[0].0 - start_tick).max(0.0);

        for &(a, b) in &intervals[1..] {
            if a <= merged_end + ticks_per_px * 2.0 {
                if b > merged_end {
                    merged_end = b;
                }
            } else {
                max_gap_ticks = max_gap_ticks.max(a - merged_end);
                merged_end = b;
            }
        }
        let right_gap_ticks = (end_tick - merged_end).max(0.0);
        let left_gap_px = ((intervals[0].0 - start_tick).max(0.0) / ticks_per_px) as f32;
        let right_gap_px = (right_gap_ticks / ticks_per_px) as f32;
        let max_gap_px = (max_gap_ticks / ticks_per_px) as f32;
        (left_gap_px.max(max_gap_px), right_gap_px, best_zoom_in_ratio)
    }
}

thread_local! {
    static CURRENT_PAINT_HWND: RefCell<HWND> = const { RefCell::new(null_mut()) };
    static CURRENT_PAINT_IS_FULL: RefCell<bool> = const { RefCell::new(false) };
    static IN_REPLAY: RefCell<bool> = const { RefCell::new(false) };
    static ACTIVE_RECORD: RefCell<Option<ActiveRecord>> = const { RefCell::new(None) };
    static PYRAMID: RefCell<Option<PyramidState>> = const { RefCell::new(None) };
    /// When set during a synchronous silent pre-capture, hook_DcEndDraw composites our GPU pyramid
    /// at this exact (start_tick, zoom_scale) instead of flashing the pre-captured target frame!
    static SILENT_REPLAY_POSE: RefCell<Option<(f64, f64)>> = const { RefCell::new(None) };
    static SILENT_PRESENTED: RefCell<bool> = const { RefCell::new(false) };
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

/// Invalidates cached tiles when the user edits the timeline (click, key edit, vertical scroll, resize/DPI).
pub fn invalidate_pyramid() {
    PYRAMID_GEN.fetch_add(1, Ordering::AcqRel);
}

pub fn timeline_hwnd() -> HWND {
    TIMELINE_HWND.load(Ordering::Acquire)
}

/// Synchronously releases all held GPU ID2D1Bitmap1 tiles & swapchain on the UI thread before D2D teardown.
pub unsafe fn release_all_now() {
    PYRAMID_GEN.fetch_add(1, Ordering::AcqRel);
    TIMELINE_VIEW_PTR.store(null_mut(), Ordering::Release);
    TIMELINE_HWND.store(null_mut(), Ordering::Release);
    TIMELINE_DC.store(null_mut(), Ordering::Release);
    let _ = SILENT_REPLAY_POSE.try_with(|p| {
        if let Ok(mut g) = p.try_borrow_mut() {
            *g = None;
        }
    });
    let _ = ACTIVE_RECORD.try_with(|r| {
        if let Ok(mut g) = r.try_borrow_mut() {
            if let Some(old) = g.take() {
                com_release(old.cmd_list);
                com_release(old.orig_target);
            }
        }
    });
    let _ = PYRAMID.try_with(|cell| {
        if let Ok(mut opt) = cell.try_borrow_mut() {
            if let Some(mut pyr) = opt.take() {
                pyr.clear_tiles();
                com_release(pyr.swapchain);
                pyr.swapchain = null_mut();
            }
        }
    });
}

pub fn set_silent_replay_pose(pose: Option<(f64, f64)>) {
    SILENT_REPLAY_POSE.with(|p| *p.borrow_mut() = pose);
    if pose.is_some() {
        SILENT_PRESENTED.with(|f| *f.borrow_mut() = false);
    }
}

pub fn take_silent_presented() -> bool {
    SILENT_PRESENTED.with(|f| {
        let v = *f.borrow();
        *f.borrow_mut() = false;
        v
    })
}

/// Checks if the pyramid has uncovered edges or excessive zoom-in blur for `(target_start, target_scale)`.
/// Returns `Some((capture_start, capture_scale))` when a silent zero-flash pre-capture should run!
pub fn compute_silent_precapture(
    hwnd: HWND,
    target_start: f64,
    target_scale: f64,
    anchor_px: f64,
) -> Option<(i64, f64)> {
    if !ENABLED.load(Ordering::Relaxed) || hwnd.is_null() || !(target_scale > 0.0 && target_scale.is_finite()) {
        return None;
    }
    // Rate-limit silent pre-captures (min 45ms apart) so empty timeline regions can never loop UpdateWindow
    let mut freq: i64 = 1;
    unsafe { QueryPerformanceFrequency(&mut freq) };
    let now_qpc = qpc_now();
    let elapsed_ms = (now_qpc.saturating_sub(LAST_PRECAP_QPC.load(Ordering::Relaxed)) as u128
        * 1000)
        / (freq.max(1) as u128);
    if elapsed_ms < 45 {
        return None;
    }

    let mut rc = RECT::default();
    unsafe {
        if GetClientRect(hwnd, &mut rc) == 0 {
            return None;
        }
    }
    let w = (rc.right - rc.left) as f32;
    if w < 120.0 {
        return None;
    }

    let res = PYRAMID.with(|cell| {
        let mut guard = cell.borrow_mut();
        let pyr = guard.as_mut()?;
        unsafe { pyr.check_gen() };
        if pyr.hwnd != hwnd || pyr.tiles.is_empty() {
            return None;
        }

        let hw = pyr.tiles[pyr.latest_idx].header_w;
        let track_w = (w - RIGHT_SB_W - hw).max(64.0) as f64;
        let ticks_per_px = target_scale * TICKS_PER_SEC;
        let (left_gap, right_gap, best_zoom_in_ratio) = pyr.coverage_gap(target_start, target_scale, w);

        // 1. Look-ahead overscan pre-capture BEFORE any uncovered edge hits the screen (> 4px)!
        if left_gap > 4.0 || right_gap > 4.0 {
            if left_gap > 4.0 && right_gap > 4.0 {
                // Zooming out: capture 1.60x wider overview in ONE tile -> zero empty edges & zero seams!
                let cap_scale = target_scale * 1.60;
                let delta_ticks = anchor_px * (target_scale - cap_scale) * TICKS_PER_SEC;
                let cap_start = (target_start + delta_ticks).max(0.0).round() as i64;
                return Some((cap_start, cap_scale));
            } else if right_gap > 4.0 {
                // Scrolling right: shift capture +55% viewport ahead so next 4-6 notches are seamless!
                let lead_ticks = track_w * 0.55 * ticks_per_px;
                let cap_start = (target_start + lead_ticks).max(0.0).round() as i64;
                return Some((cap_start, target_scale));
            } else {
                // Scrolling left: shift capture -55% viewport ahead so next 4-6 notches are seamless!
                let lead_ticks = track_w * 0.55 * ticks_per_px;
                let cap_start = (target_start - lead_ticks).max(0.0).round() as i64;
                return Some((cap_start, target_scale));
            }
        }

        // 2. Crispness refresh on zoom-in (> 1.28x stretched -> prevents noticeable text stretching!)
        if best_zoom_in_ratio > 1.28 {
            return Some((target_start.max(0.0).round() as i64, target_scale));
        }

        None
    });
    if res.is_some() {
        LAST_PRECAP_QPC.store(now_qpc, Ordering::Relaxed);
    }
    res
}

pub fn notify_view_state(timeline_view: *mut c_void, start_tick: i64, zoom_scale: f64) {
    if zoom_scale > 0.0 && zoom_scale.is_finite() {
        REF_START_TICK.store(start_tick, Ordering::Relaxed);
        REF_ZOOM_SCALE_BITS.store(zoom_scale.to_bits(), Ordering::Relaxed);
    }
    if !timeline_view.is_null() {
        TIMELINE_VIEW_PTR.store(timeline_view, Ordering::Release);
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

pub fn on_begin_paint(hwnd: HWND, r: RECT, is_simple_rgn: bool) {
    if ENABLED.load(Ordering::Relaxed) {
        let mut is_full = false;
        if is_simple_rgn && !hwnd.is_null() && r.right > r.left && r.bottom > r.top {
            let mut rc = RECT::default();
            unsafe {
                if GetClientRect(hwnd, &mut rc) != 0 {
                    let cw = rc.right - rc.left;
                    let ch = rc.bottom - rc.top;
                    // MUST be a SIMPLEREGION covering the ENTIRE client area from (0,0) to (cw,ch)
                    // so COMPLEXREGION bounding boxes (Alt+Tab, hover) or partial track-only repaints
                    // NEVER clear a tile bitmap and wipe out clips, Track Headers, or the Timecode Ruler!
                    is_full = cw >= 200
                        && ch >= 120
                        && r.left <= 2
                        && r.top <= 2
                        && r.right >= cw - 2
                        && r.bottom >= ch - 2;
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
    if crate::is_shutting_down() {
        tramp(surface, brush, path, fill_type);
        return;
    }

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

    if crate::is_shutting_down() || IN_REPLAY.with(|r| *r.borrow()) {
        return;
    }

    let paint_hwnd = CURRENT_PAINT_HWND.with(|h| *h.borrow());
    let is_full = CURRENT_PAINT_IS_FULL.with(|f| *f.borrow());
    let tl_hwnd = TIMELINE_HWND.load(Ordering::Acquire);
    let tl_dc = TIMELINE_DC.load(Ordering::Acquire);
    if !is_full || paint_hwnd.is_null() || paint_hwnd != tl_hwnd || dc != tl_dc {
        return;
    }

    // Read LIVE ground-truth (start_tick, zoom_scale, header_w) directly from Premiere's TimelineView
    // at BeginDraw time so silent pre-captures, scrollbar drags, and clamped bounds NEVER desync tile coords!
    let view_ptr = TIMELINE_VIEW_PTR.load(Ordering::Acquire);
    let (live_start, sc, live_hw) = if !view_ptr.is_null() {
        let s = *((view_ptr as *const u8).add(0x1C8) as *const i64);
        let z = *((view_ptr as *const u8).add(0x1D0) as *const f64);
        let hw = *((view_ptr as *const u8).add(0x1A8) as *const i32);
        if z > 0.0 && z.is_finite() {
            REF_START_TICK.store(s, Ordering::Relaxed);
            REF_ZOOM_SCALE_BITS.store(z.to_bits(), Ordering::Relaxed);
        }
        let eff_hw = if (80..=1200).contains(&hw) {
            REF_HEADER_W.store(hw as u32, Ordering::Relaxed);
            hw as f32
        } else {
            REF_HEADER_W.load(Ordering::Relaxed) as f32
        };
        (s as f64, z, eff_hw)
    } else {
        (
            REF_START_TICK.load(Ordering::Relaxed) as f64,
            f64::from_bits(REF_ZOOM_SCALE_BITS.load(Ordering::Relaxed)),
            REF_HEADER_W.load(Ordering::Relaxed) as f32,
        )
    };
    if !(sc > 0.0 && sc.is_finite()) {
        return;
    }

    let mut rc = RECT::default();
    if GetClientRect(paint_hwnd, &mut rc) == 0 {
        return;
    }
    let vw = (rc.right - rc.left) as f32;
    let vh = (rc.bottom - rc.top) as f32;
    if vw < 120.0 || vh < 80.0 {
        return;
    }

    let dc11 = com_qi(dc, &IID_ID2D1_DEVICE_CONTEXT);
    if dc11.is_null() {
        return;
    }

    let vtbl = *(dc11 as *const *const *const c_void);
    let get_dpi: FnGetDpi = std::mem::transmute(*vtbl.add(52));
    let create_bmp1: FnCreateBitmap1 = std::mem::transmute(*vtbl.add(57));
    let get_target: FnGetTarget = std::mem::transmute(*vtbl.add(75));
    let set_target: FnSetTarget = std::mem::transmute(*vtbl.add(74));
    let clear_fn: FnClear = std::mem::transmute(*vtbl.add(47));

    let mut orig_target: *mut c_void = null_mut();
    get_target(dc11, &mut orig_target);
    if !orig_target.is_null() {
        let mut dpi_x: f32 = 96.0;
        let mut dpi_y: f32 = 96.0;
        get_dpi(dc11, &mut dpi_x, &mut dpi_y);
        if !(dpi_x > 10.0 && dpi_x.is_finite()) {
            dpi_x = 96.0;
        }
        if !(dpi_y > 10.0 && dpi_y.is_finite()) {
            dpi_y = 96.0;
        }
        let px_w = ((vw * dpi_x / 96.0).round() as u32).clamp(64, 8192);
        let px_h = ((vh * dpi_y / 96.0).round() as u32).clamp(64, 4096);
        let packed_size = (px_w as u64) | ((px_h as u64) << 32);
        let props = D2D1BitmapProperties1 {
            pixel_format: D2D1PixelFormat {
                format: 87,    // DXGI_FORMAT_B8G8R8A8_UNORM
                alpha_mode: 1, // D2D1_ALPHA_MODE_PREMULTIPLIED
            },
            dpi_x,
            dpi_y,
            bitmap_options: 1, // D2D1_BITMAP_OPTIONS_TARGET (GPU render-target texture!)
            color_context: null_mut(),
        };

        let mut tile_bmp: *mut c_void = null_mut();
        if create_bmp1(dc11, packed_size, null(), 0, &props, &mut tile_bmp) >= 0
            && !tile_bmp.is_null()
        {
            set_target(dc11, tile_bmp);
            clear_fn(dc11, &THEME_BG);
            ACTIVE_RECORD.with(|r| {
                if let Some(old) = r.borrow_mut().take() {
                    com_release(old.cmd_list);
                    com_release(old.orig_target);
                }
                *r.borrow_mut() = Some(ActiveRecord {
                    dc,
                    orig_target,
                    cmd_list: tile_bmp, // GPU ID2D1Bitmap1 texture (0.05 ms blit vs 8 ms vector CommandList!)
                    ref_start_tick: live_start,
                    ref_zoom_scale: sc,
                    header_w: live_hw,
                    view_w: vw,
                    view_h: vh,
                    draw_calls: 0,
                });
            });
        } else {
            com_release(orig_target);
        }
    }
    com_release(dc11);
}

/// Composites the multi-tile GPU Display-List Pyramid onto `dc11` (assumes BeginDraw is already active!).
unsafe fn draw_pyramid_layers(
    dc11: *mut c_void,
    pyr: &mut PyramidState,
    w: f32,
    h: f32,
    start_tick: f64,
    zoom_scale: f64,
) {
    if pyr.tiles.is_empty() {
        return;
    }
    let vtbl = *(dc11 as *const *const *const c_void);
    let set_xform: FnSetTransform = std::mem::transmute(*vtbl.add(30));
    let push_clip: FnPushClip = std::mem::transmute(*vtbl.add(45));
    let pop_clip: FnPopClip = std::mem::transmute(*vtbl.add(46));
    let clear_fn: FnClear = std::mem::transmute(*vtbl.add(47));
    let draw_img: FnDrawImage = std::mem::transmute(*vtbl.add(83));

    let identity = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    let latest_cl = pyr.tiles[pyr.latest_idx].cmd_list;
    let hw = pyr.tiles[pyr.latest_idx].header_w.clamp(80.0, w * 0.5);
    let track_r = (w - RIGHT_SB_W).max(hw + 32.0);
    let track_b = (h - BOT_SB_H).max(TOP_BAR_H + 32.0);

    set_xform(dc11, &identity);

    // Pass 1: Static left track headers (0..hw) — 100% locked
    let left_rc = [0.0f32, 0.0, hw, h];
    push_clip(dc11, &left_rc, 1);
    draw_img(dc11, latest_cl, null(), &left_rc, 1, 0);
    pop_clip(dc11);

    // Pass 2: Static top sequence tab bar (hw..w, 0..TOP_BAR_H)
    let top_rc = [hw, 0.0, w, TOP_BAR_H];
    let top_off = [hw, 0.0f32];
    push_clip(dc11, &top_rc, 1);
    draw_img(dc11, latest_cl, &top_off, &top_rc, 1, 0);
    pop_clip(dc11);

    // Pass 3: Static right vertical scrollbar & bottom horizontal scrollbar (100% locked)
    let right_sb = [track_r, TOP_BAR_H, w, h];
    let right_off = [track_r, TOP_BAR_H];
    push_clip(dc11, &right_sb, 1);
    draw_img(dc11, latest_cl, &right_off, &right_sb, 1, 0);
    pop_clip(dc11);

    let bot_sb = [hw, track_b, track_r, h];
    let bot_off = [hw, track_b];
    push_clip(dc11, &bot_sb, 1);
    draw_img(dc11, latest_cl, &bot_off, &bot_sb, 1, 0);
    pop_clip(dc11);

    // Pass 4: Fast Non-Overlapping GPU Texture Tile Compositor (AT MOST 3 blits = ~0.15 ms constant time!)
    let outer_rc = [hw, TOP_BAR_H, track_r, track_b];
    push_clip(dc11, &outer_rc, 1);
    clear_fn(dc11, &THEME_BG);

    let ticks_per_px = zoom_scale * TICKS_PER_SEC;
    let end_tick = start_tick + ((track_r - hw) as f64) * ticks_per_px;
    let mid_tick = (start_tick + end_tick) * 0.5;

    // 1. Pick SINGLE sharpest foreground tile overlapping the viewport (closest zoom_scale, preferring center coverage)
    let mut best_fg: Option<(usize, f64)> = None;
    for (idx, t) in pyr.tiles.iter().enumerate() {
        if t.end_tick <= start_tick || t.start_tick >= end_tick {
            continue;
        }
        let scale_x = t.zoom_scale / zoom_scale;
        if scale_x < 0.01 || scale_x > 100.0 {
            continue;
        }
        let log_err = scale_x.ln().abs();
        let covers_mid = t.start_tick <= mid_tick && t.end_tick >= mid_tick;
        let score = log_err + if covers_mid { 0.0 } else { 1.5 };
        if best_fg.map_or(true, |(_, bs)| score < bs) {
            best_fg = Some((idx, score));
        }
    }

    pyr.use_counter = pyr.use_counter.wrapping_add(1);
    let stamp = pyr.use_counter;

    let draw_tile_in_strip = |t: &mut CachedTile, clip_l: f32, clip_r: f32| {
        if clip_r - clip_l < 1.0 {
            return;
        }
        t.last_used = stamp;
        let scale_x = (t.zoom_scale / zoom_scale) as f32;
        let dx = ((t.start_tick - start_tick) / ticks_per_px) as f32;
        let span_px = (t.track_r - t.header_w) * scale_x;
        let scr_x0 = (hw + dx).max(clip_l);
        let scr_x1 = (hw + dx + span_px).min(clip_r);
        if scr_x1 - scr_x0 < 1.0 {
            return;
        }
        let sub_rc = [scr_x0, TOP_BAR_H, scr_x1, track_b];
        push_clip(dc11, &sub_rc, 1);
        let tx = hw - t.header_w * scale_x + dx;
        let mat = [scale_x, 0.0, 0.0, 1.0, tx, 0.0];
        set_xform(dc11, &mat);
        let src_rc = [t.header_w, TOP_BAR_H, t.track_r, t.track_b];
        let src_off = [t.header_w, TOP_BAR_H];
        // Use hardware anisotropic filtering when downscaling (< 1.0x) for crisp text & waveforms
        let interp = if scale_x < 0.99 { 4u32 } else { 1u32 };
        draw_img(dc11, t.cmd_list, &src_off, &src_rc, interp, 0);
        set_xform(dc11, &identity);
        pop_clip(dc11);
    };

    if let Some((fg_idx, _)) = best_fg {
        let (fg_x0, fg_x1) = {
            let t = &pyr.tiles[fg_idx];
            let scale_x = (t.zoom_scale / zoom_scale) as f32;
            let dx = ((t.start_tick - start_tick) / ticks_per_px) as f32;
            let span_px = (t.track_r - t.header_w) * scale_x;
            ((hw + dx).max(hw), (hw + dx + span_px).min(track_r))
        };

        // Draw foreground tile ONCE in [fg_x0 .. fg_x1]
        draw_tile_in_strip(&mut pyr.tiles[fg_idx], fg_x0, fg_x1);

        // If left strip [hw .. fg_x0] is uncovered, pick SINGLE best filler tile for left strip ONLY!
        if fg_x0 > hw + 1.0 {
            let gap_end_tick = start_tick + ((fg_x0 - hw) as f64) * ticks_per_px;
            let mut best_l: Option<(usize, f64)> = None;
            for (idx, t) in pyr.tiles.iter().enumerate() {
                if idx == fg_idx || t.end_tick <= start_tick || t.start_tick >= gap_end_tick {
                    continue;
                }
                let scale_x = t.zoom_scale / zoom_scale;
                if scale_x < 0.06 || scale_x > 16.0 {
                    continue;
                }
                let cov = (t.end_tick.min(gap_end_tick) - t.start_tick.max(start_tick))
                    / (gap_end_tick - start_tick).max(1.0);
                let score = cov * 4.0 - scale_x.ln().abs() * 3.0;
                if best_l.map_or(true, |(_, bs)| score > bs) {
                    best_l = Some((idx, score));
                }
            }
            if let Some((l_idx, _)) = best_l {
                draw_tile_in_strip(&mut pyr.tiles[l_idx], hw, fg_x0);
            }
        }

        // If right strip [fg_x1 .. track_r] is uncovered, pick SINGLE best filler tile for right strip ONLY!
        if fg_x1 < track_r - 1.0 {
            let gap_start_tick = start_tick + ((fg_x1 - hw) as f64) * ticks_per_px;
            let mut best_r: Option<(usize, f64)> = None;
            for (idx, t) in pyr.tiles.iter().enumerate() {
                if idx == fg_idx || t.end_tick <= gap_start_tick || t.start_tick >= end_tick {
                    continue;
                }
                let scale_x = t.zoom_scale / zoom_scale;
                if scale_x < 0.06 || scale_x > 16.0 {
                    continue;
                }
                let cov = (t.end_tick.min(end_tick) - t.start_tick.max(gap_start_tick))
                    / (end_tick - gap_start_tick).max(1.0);
                let score = cov * 4.0 - scale_x.ln().abs() * 3.0;
                if best_r.map_or(true, |(_, bs)| score > bs) {
                    best_r = Some((idx, score));
                }
            }
            if let Some((r_idx, _)) = best_r {
                draw_tile_in_strip(&mut pyr.tiles[r_idx], fg_x1, track_r);
            }
        }
    }

    pop_clip(dc11);
}

unsafe extern "system" fn hook_DcEndDraw(
    dc: *mut c_void,
    tag1: *mut u64,
    tag2: *mut u64,
) -> i32 {
    let orig_begin: FnDcBeginDraw =
        std::mem::transmute(ORIG_DC_BEGIN_DRAW.load(Ordering::Acquire));
    let orig_end: FnDcEndDraw = std::mem::transmute(ORIG_DC_END_DRAW.load(Ordering::Acquire));

    if crate::is_shutting_down() || IN_REPLAY.with(|r| *r.borrow()) {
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

    // 1. Finish rendering directly into our GPU ID2D1Bitmap1 texture (no Close() needed, frees all Premiere temp bitmaps immediately!)
    let hr_rec = orig_end(dc, tag1, tag2);
    let hr_close = hr_rec;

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

        // Detect RT flavor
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

        // Insert into GPU Tile Pyramid BEFORE presenting so silent pre-capture can immediately
        // composite the full pyramid (including this brand-new wide tile!) at the smooth animation pose!
        // Note: CURRENT_PAINT_IS_FULL already verified rcPaint >= 75% of client area, so even sparse/empty
        // timeline sections (draws >= 4) capture cleanly without rejecting and looping pre-capture!
        let accepted = hr_close >= 0 && rec.draw_calls >= 4;
        if accepted {
            let hw = rec.header_w.clamp(80.0, rec.view_w * 0.5);
            let track_r = (rec.view_w - RIGHT_SB_W).max(hw + 32.0);
            let track_b = (rec.view_h - BOT_SB_H).max(TOP_BAR_H + 32.0);
            let end_tick =
                rec.ref_start_tick + ((track_r - hw) as f64) * rec.ref_zoom_scale * TICKS_PER_SEC;
            let hwnd = TIMELINE_HWND.load(Ordering::Acquire);

            PYRAMID.with(|cell| {
                let mut opt = cell.borrow_mut();
                let first = opt.is_none();
                let pyr = opt.get_or_insert_with(|| PyramidState {
                    gen: PYRAMID_GEN.load(Ordering::Acquire),
                    hwnd,
                    dc,
                    rt_kind,
                    swapchain,
                    tiles: Vec::with_capacity(MAX_PYRAMID_TILES),
                    latest_idx: 0,
                    use_counter: 1,
                });
                pyr.hwnd = hwnd;
                pyr.dc = dc;
                pyr.rt_kind = rt_kind;
                if !swapchain.is_null() {
                    if !pyr.swapchain.is_null() {
                        com_release(pyr.swapchain);
                    }
                    pyr.swapchain = swapchain;
                    swapchain = null_mut();
                }
                pyr.use_counter = pyr.use_counter.wrapping_add(1);
                let tile = CachedTile {
                    cmd_list: rec.cmd_list,
                    start_tick: rec.ref_start_tick,
                    end_tick,
                    zoom_scale: rec.ref_zoom_scale,
                    header_w: hw,
                    track_r,
                    track_b,
                    view_w: rec.view_w,
                    view_h: rec.view_h,
                    last_used: pyr.use_counter,
                };
                pyr.insert_tile(tile);
                if first {
                    log_line(
                        "drawbot_display_list",
                        &format!(
                            "Captured FIRST GPU ID2D1Bitmap1 tile! (draws={}, ref_scale={:.6}, header_w={:.0})",
                            rec.draw_calls, rec.ref_zoom_scale, hw
                        ),
                    );
                }
            });
        }

        // Present onto orig_target:
        // If SILENT_REPLAY_POSE is active, composite our multi-tile pyramid at the smooth animation pose
        // so there is ZERO 1-frame flash of the pre-captured target frame!
        let silent_pose = SILENT_REPLAY_POSE.with(|p| *p.borrow());
        let identity = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        orig_begin(dc);
        if let Some((pose_tick, pose_scale)) = silent_pose {
            let mut drew_pyr = false;
            PYRAMID.with(|cell| {
                if let Some(pyr) = cell.borrow_mut().as_mut() {
                    if !pyr.tiles.is_empty() {
                        draw_pyramid_layers(dc11, pyr, rec.view_w, rec.view_h, pose_tick, pose_scale);
                        drew_pyr = true;
                        SILENT_PRESENTED.with(|f| *f.borrow_mut() = true);
                    }
                }
            });
            if !drew_pyr && hr_close >= 0 {
                set_xform(dc11, &identity);
                draw_img(dc11, rec.cmd_list, null(), null(), 1, 0);
            }
        } else {
            set_xform(dc11, &identity);
            if hr_close >= 0 {
                draw_img(dc11, rec.cmd_list, null(), null(), 1, 0);
            }
        }
        hr_final = orig_end(dc, tag1, tag2);

        if !accepted {
            com_release(rec.cmd_list);
        }
        com_release(swapchain);
        com_release(dc11);
    } else {
        com_release(rec.cmd_list);
    }

    com_release(rec.orig_target);
    hr_final
}

/// Replays our Multi-Tile GPU Display-List Pyramid at 120–144 FPS with ZERO empty margins!
pub unsafe fn replay_gpu_frame(hwnd: HWND, start_tick: f64, zoom_scale: f64) -> bool {
    if crate::is_shutting_down()
        || !ENABLED.load(Ordering::Relaxed)
        || hwnd.is_null()
        || !(zoom_scale > 0.0 && zoom_scale.is_finite())
    {
        return false;
    }

    let orig_begin_ptr = ORIG_DC_BEGIN_DRAW.load(Ordering::Acquire);
    let orig_end_ptr = ORIG_DC_END_DRAW.load(Ordering::Acquire);
    if orig_begin_ptr.is_null() || orig_end_ptr.is_null() {
        return false;
    }
    let orig_begin: FnDcBeginDraw = std::mem::transmute(orig_begin_ptr);
    let orig_end: FnDcEndDraw = std::mem::transmute(orig_end_ptr);

    PYRAMID.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(pyr) = guard.as_mut() else {
            return false;
        };
        pyr.check_gen();
        if pyr.hwnd != hwnd || pyr.dc.is_null() || pyr.tiles.is_empty() {
            return false;
        }

        let mut rc = RECT::default();
        if GetClientRect(hwnd, &mut rc) == 0 {
            return false;
        }
        let w = (rc.right - rc.left) as f32;
        let h = (rc.bottom - rc.top) as f32;
        if w < 120.0 || h < 80.0 {
            return false;
        }

        let t0 = qpc_now();
        let dc11 = com_qi(pyr.dc, &IID_ID2D1_DEVICE_CONTEXT);
        if dc11.is_null() {
            return false;
        }

        let mut bound_hdc: HDC = null_mut();
        if pyr.rt_kind == RtKind::DcRt {
            let dcrt = com_qi(pyr.dc, &IID_ID2D1_DC_RT);
            if !dcrt.is_null() {
                bound_hdc = GetDC(hwnd);
                if !bound_hdc.is_null() {
                    let vtbl = *(dcrt as *const *const *const c_void);
                    let bind_dc: FnBindDc = std::mem::transmute(*vtbl.add(57));
                    let _ = bind_dc(dcrt, bound_hdc, &rc);
                }
                com_release(dcrt);
            }
        }

        IN_REPLAY.with(|r| *r.borrow_mut() = true);
        orig_begin(pyr.dc);
        draw_pyramid_layers(dc11, pyr, w, h, start_tick, zoom_scale);
        let hr = orig_end(pyr.dc, null_mut(), null_mut());

        if !pyr.swapchain.is_null() {
            let sc_vtbl = *(pyr.swapchain as *const *const *const c_void);
            let present: FnSwapChainPresent = std::mem::transmute(*sc_vtbl.add(8));
            let _ = present(pyr.swapchain, 0, 0);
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
                    "Pyramid GPU replay #{fnum}: {:.2} ms (hr=0x{hr:08X}, tiles={})",
                    us as f64 / 1000.0,
                    pyr.tiles.len()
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
        "Multi-Tile Direct2D ID2D1CommandList Pyramid & Zero-Flash 144 FPS GPU Replay"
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
                    return Ok(format!(
                        "FillPath(+0x{rva:X}) -> 16-Tile ID2D1CommandList Pyramid + Zero-Flash Pre-Capture"
                    ));
                }
            }
            Err("FillPath AOB not found".to_string())
        }
    }
}
