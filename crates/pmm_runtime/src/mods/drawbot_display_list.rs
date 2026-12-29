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

// Unique AOBs for Live 144 FPS Playhead & Playhead-Free Tile Capture (verified against PPro 2027 .text):
// 1. TimelineView::OnCurrentTimeChanged (+0x21F79E40, 15B RIP-free prologue): fn(TimelineView*, i64 tick)
const SIG_ON_CURRENT_TIME_CHANGED: &str =
    "4C 8B DC 49 89 5B 10 49 89 6B 18 56 57 41 56 48 83 EC 60 48 8B FA 48 8B F1 33 DB 41 89 5B 08 48";
const PROLOGUE_ON_CURRENT_TIME_CHANGED: usize = 15;

// 2. EditLineTimeIndicator::Draw (+0x220C8610, 18B RIP-free prologue): unique tail at +0x18F
const SIG_EDITLINE_DRAW_TAIL: &str =
    "49 8B 06 48 8D 55 E0 49 8B CE FF 50 48 48 8D 45 40 48 89 45 C0 4C 89 65 40 E8 ?? ?? ?? ?? 90 48 8D 55 40 48 8B C8 E8 ?? ?? ?? ?? C5 F8 10 00 C5 F8 11 45 D0 4C 8D 45 D0 48 8D 55 E0 49 8B CF E8 ?? ?? ?? ??";
const EDITLINE_DRAW_TAIL_OFF: usize = 0x18F;
const PROLOGUE_EDITLINE_DRAW: usize = 18;

// 3. TimeBarControlAppearance::DrawPlayheadThumb (+0x2364EFF0, 15B RIP-free prologue):
//    Draws ONLY the 5-point Playhead pentagon handle — preserves 100% of Timecode Ruler numbers!
const SIG_DRAW_PLAYHEAD_THUMB: &str =
    "48 8B C4 55 53 56 57 41 54 41 55 41 56 41 57 48 8D 68 B9 48 81 EC D8 00 00 00 C5 F8 29 70 A8 C5 F8 29 78 98 C5 78 29 40 88 C5 78 29 88 78 FF FF FF";
const PROLOGUE_DRAW_PLAYHEAD_THUMB: usize = 15;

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
type FnOnCurrentTimeChanged = unsafe extern "system" fn(*mut c_void, i64);
type FnEditLineDraw = unsafe extern "system" fn(*mut c_void, *mut c_void);
type FnDrawPlayheadThumb = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    i32,
    i32,
    usize,
    usize,
    usize,
    usize,
    usize,
    usize,
);
type FnDcBeginDraw = unsafe extern "system" fn(*mut c_void);
type FnDcEndDraw = unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32;

type FnQi = unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32;
type FnRelease = unsafe extern "system" fn(*mut c_void) -> u32;
type FnCreateSolidColorBrush = unsafe extern "system" fn(
    *mut c_void,
    *const [f32; 4],
    *const c_void,
    *mut *mut c_void,
) -> i32;
type FnFillRect = unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut c_void);
type FnDrawEllipse =
    unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut c_void, f32, *mut c_void);
type FnFillEllipse = unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut c_void);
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
static TRAMP_ON_CURRENT_TIME_CHANGED: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_EDITLINE_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_TIMEBAR_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static PLAYHEAD_HOOKS_READY: AtomicBool = AtomicBool::new(false);
static ORIG_DC_BEGIN_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_DC_END_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static HOOKED_VTBL: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

// Live Playhead tracking (calibrated from EditLineTimeIndicator + OnCurrentTimeChanged)
static PLAYHEAD_HAS_TICK: AtomicBool = AtomicBool::new(false);
static PLAYHEAD_LIVE_TICK: AtomicI64 = AtomicI64::new(0);
static PLAYHEAD_LAST_QPC: AtomicU64 = AtomicU64::new(0);
static PLAYHEAD_VEL_TPS_BITS: AtomicU64 = AtomicU64::new(0);
static PLAYHEAD_LAST_DT_BITS: AtomicU64 = AtomicU64::new(0);
static PLAYHEAD_STREAK: AtomicU32 = AtomicU32::new(0);
static PLAYHEAD_LOGGED_FIRST: AtomicBool = AtomicBool::new(false);
static PLAYHEAD_LOGGED_SEED: AtomicBool = AtomicBool::new(false);
static PLAYHEAD_LOGGED_EDITLINE_SKIP: AtomicBool = AtomicBool::new(false);
static PLAYHEAD_LOGGED_TIMEBAR_SKIP: AtomicBool = AtomicBool::new(false);
static PLAYHEAD_LAST_OVERLAY_X: std::sync::atomic::AtomicI32 =
    std::sync::atomic::AtomicI32::new(-1);
static PLAYHEAD_DEFERRED_SYNC: AtomicBool = AtomicBool::new(false);
static PLAYHEAD_TICK_COUNT: AtomicU64 = AtomicU64::new(0);
static PLAYHEAD_DT_SUM_US: AtomicU64 = AtomicU64::new(0);
static TIMELINE_TIMEBAR_APP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
// Exact native Playhead vertical line color verified from Premiere's FillRect: rgb(97, 146, 239)
static PLAYHEAD_COLOR_R: AtomicU32 = AtomicU32::new(0.3804f32.to_bits());
static PLAYHEAD_COLOR_G: AtomicU32 = AtomicU32::new(0.5725f32.to_bits());
static PLAYHEAD_COLOR_B: AtomicU32 = AtomicU32::new(0.9373f32.to_bits());
static PLAYHEAD_COLOR_A: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
static PLAYHEAD_LINE_TOP_Y: AtomicU32 = AtomicU32::new(54.0f32.to_bits());

static TIMELINE_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TIMELINE_VIEW_PTR: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TIMELINE_DC: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static REF_START_TICK: AtomicI64 = AtomicI64::new(0);
static REF_ZOOM_SCALE_BITS: AtomicU64 = AtomicU64::new(0);
static REF_HEADER_W: AtomicU32 = AtomicU32::new(260);
static REPLAY_FRAMES: AtomicU64 = AtomicU64::new(0);
static PYRAMID_GEN: AtomicU64 = AtomicU64::new(1);
static LAST_PRECAP_QPC: AtomicU64 = AtomicU64::new(0);
static SB_DIAG_LOGGED: AtomicBool = AtomicBool::new(false);

#[derive(Copy, Clone, Default)]
pub struct SbSnap {
    pub valid: bool,
    pub ref_start_tick: f64,
    pub ref_view_ticks: f64,
    pub track_l: f32,
    pub track_r: f32,
    pub thumb_l: f32,
    pub thumb_r: f32,
    pub y_top: f32,
    pub y_bot: f32,
}

#[derive(Copy, Clone)]
pub enum SbDragVisual {
    None,
    /// Pure horizontal bar pan (`dx_px` relative to WM_LBUTTONDOWN) — used when thumb is clamped at min width
    Pan(f32),
}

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
    sb_track_l: f32,
    sb_track_r: f32,
    sb_thumb_l: f32,
    sb_thumb_r: f32,
    sb_y_top: f32,
    sb_y_bot: f32,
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

const MAX_VTILES: usize = 6;

struct VTile {
    bmp: *mut c_void,
    offset_px: f32,
    last_used: u64,
}

#[derive(Copy, Clone)]
struct VScrollPose {
    band_top: f32,
    band_bot: f32,
    cur_offset_px: f32,
    start_tick: f64,
    zoom_scale: f64,
}

struct PyramidState {
    gen: u64,
    hwnd: HWND,
    dc: *mut c_void,
    rt_kind: RtKind,
    swapchain: *mut c_void,
    playhead_brush: *mut c_void,
    playhead_brush_rgba: [u32; 4],
    playhead_cap_brush: *mut c_void,
    sb_track_brush: *mut c_void,
    sb_thumb_brush: *mut c_void,
    sb_ring_brush: *mut c_void,
    sb_hole_brush: *mut c_void,
    sb_snap: SbSnap,
    tiles: Vec<CachedTile>,
    vtiles: Vec<VTile>,
    latest_idx: usize,
    use_counter: u64,
}

impl PyramidState {
    unsafe fn clear_vtiles(&mut self) {
        for vt in self.vtiles.drain(..) {
            com_release(vt.bmp);
        }
    }

    unsafe fn clear_tiles(&mut self) {
        self.clear_vtiles();
        for t in self.tiles.drain(..) {
            com_release(t.cmd_list);
        }
        self.latest_idx = 0;
    }

    unsafe fn insert_vtile(&mut self, bmp: *mut c_void, offset_px: f32) {
        if bmp.is_null() {
            return;
        }
        self.use_counter = self.use_counter.wrapping_add(1);
        let stamp = self.use_counter;
        for vt in &mut self.vtiles {
            if (vt.offset_px - offset_px).abs() < 4.0 {
                com_release(vt.bmp);
                vt.bmp = bmp;
                vt.offset_px = offset_px;
                vt.last_used = stamp;
                return;
            }
        }
        if self.vtiles.len() >= MAX_VTILES {
            // Never evict slot 0 (the base static frame holding non-scrolling chrome/section)
            let victim = self
                .vtiles
                .iter()
                .enumerate()
                .skip(1)
                .min_by_key(|(_, t)| t.last_used)
                .map(|(i, _)| i)
                .unwrap_or(1);
            com_release(self.vtiles[victim].bmp);
            self.vtiles[victim] = VTile {
                bmp,
                offset_px,
                last_used: stamp,
            };
            return;
        }
        self.vtiles.push(VTile {
            bmp,
            offset_px,
            last_used: stamp,
        });
    }

    unsafe fn release_playhead_brush(&mut self) {
        if !self.playhead_brush.is_null() {
            com_release(self.playhead_brush);
            self.playhead_brush = null_mut();
            self.playhead_brush_rgba = [0; 4];
        }
        if !self.playhead_cap_brush.is_null() {
            com_release(self.playhead_cap_brush);
            self.playhead_cap_brush = null_mut();
        }
        if !self.sb_track_brush.is_null() {
            com_release(self.sb_track_brush);
            self.sb_track_brush = null_mut();
        }
        if !self.sb_thumb_brush.is_null() {
            com_release(self.sb_thumb_brush);
            self.sb_thumb_brush = null_mut();
        }
        if !self.sb_ring_brush.is_null() {
            com_release(self.sb_ring_brush);
            self.sb_ring_brush = null_mut();
        }
        if !self.sb_hole_brush.is_null() {
            com_release(self.sb_hole_brush);
            self.sb_hole_brush = null_mut();
        }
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
    static SILENT_VSCROLL_POSE: RefCell<Option<VScrollPose>> = const { RefCell::new(None) };
    static VSCROLL_CAP_OFFSET: std::cell::Cell<Option<f32>> = const { std::cell::Cell::new(None) };
    static SILENT_PRESENTED: RefCell<bool> = const { RefCell::new(false) };
    static SB_DRAG_VISUAL: std::cell::Cell<SbDragVisual> = const { std::cell::Cell::new(SbDragVisual::None) };
    static SB_DRAG_BASE: std::cell::Cell<(f32, f32, f32, f32)> = const { std::cell::Cell::new((0.0, 0.0, 0.0, 0.0)) };
}

pub fn set_silent_vscroll_pose(
    pose: Option<(f32, f32, f32, f64, f64)>,
    capture_offset_px: Option<f32>,
) {
    SILENT_VSCROLL_POSE.with(|p| {
        *p.borrow_mut() = pose.map(|(bt, bb, cur, st, sc)| VScrollPose {
            band_top: bt,
            band_bot: bb,
            cur_offset_px: cur,
            start_tick: st,
            zoom_scale: sc,
        });
    });
    VSCROLL_CAP_OFFSET.set(capture_offset_px);
    if pose.is_some() {
        SILENT_PRESENTED.with(|f| *f.borrow_mut() = false);
    }
}

pub unsafe fn clear_vscroll_tiles() {
    let _ = PYRAMID.try_with(|cell| {
        if let Ok(mut guard) = cell.try_borrow_mut() {
            if let Some(pyr) = guard.as_mut() {
                pyr.clear_vtiles();
            }
        }
    });
}

/// Seeds `vtiles[0]` from the current on-screen GPU tile at `offset_px = 0.0`.
/// Returns `true` only if `pyr.tiles[latest_idx]` matches the live `(start_tick, zoom_scale)`.
pub unsafe fn seed_vscroll_base_tile(hwnd: HWND, live_start_tick: f64, live_zoom_scale: f64) -> bool {
    PYRAMID.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(pyr) = guard.as_mut() else {
            return false;
        };
        pyr.check_gen();
        if pyr.hwnd != hwnd || pyr.tiles.is_empty() {
            return false;
        }
        let latest = &pyr.tiles[pyr.latest_idx];
        let tpp = (live_zoom_scale * TICKS_PER_SEC).max(1.0);
        let scale_ok = (latest.zoom_scale - live_zoom_scale).abs() <= live_zoom_scale * 0.002;
        let start_ok = (latest.start_tick - live_start_tick).abs() <= tpp * 1.5;
        if !scale_ok || !start_ok {
            return false;
        }
        pyr.clear_vtiles();
        let base_bmp = pyr.tiles[pyr.latest_idx].cmd_list;
        if base_bmp.is_null() {
            return false;
        }
        // AddRef so vtiles[0] owns its own reference independently of pyr.tiles
        let vtbl = *(base_bmp as *const *const *const c_void);
        type FnAddRef = unsafe extern "system" fn(*mut c_void) -> u32;
        let addref: FnAddRef = std::mem::transmute(*vtbl.add(1));
        addref(base_bmp);
        pyr.insert_vtile(base_bmp, 0.0);
        true
    })
}

/// Checks if the vertical band `[band_top .. band_bot]` at `target_offset_px` has an uncovered
/// edge > 2 px across `pyr.vtiles`. Returns `Some(desired_capture_offset_px)` if a silent
/// vertical pre-capture should run!
pub fn compute_vscroll_precapture(
    hwnd: HWND,
    band_top: f32,
    band_bot: f32,
    target_offset_px: f32,
    bypass_cooldown: bool,
) -> Option<f32> {
    if !ENABLED.load(Ordering::Relaxed) || hwnd.is_null() {
        return None;
    }
    let band_h = (band_bot - band_top).max(40.0);
    let mut freq: i64 = 1;
    unsafe { QueryPerformanceFrequency(&mut freq) };
    let now_qpc = qpc_now();
    if !bypass_cooldown {
        let elapsed_ms = (now_qpc.saturating_sub(LAST_PRECAP_QPC.load(Ordering::Relaxed)) as u128
            * 1000)
            / (freq.max(1) as u128);
        if elapsed_ms < 45 {
            return None;
        }
    }

    let res = PYRAMID.with(|cell| {
        let guard = cell.borrow();
        let pyr = guard.as_ref()?;
        if pyr.hwnd != hwnd || pyr.vtiles.is_empty() {
            return None;
        }
        // Each VTile captured at `vt.offset_px` covers screen Y range:
        //   y0 = band_top + (target_offset_px - vt.offset_px)
        //   y1 = band_bot + (target_offset_px - vt.offset_px)
        // Equivalent in "scroll content" coordinate `c = -offset_px`:
        //   viewport shows [v0 .. v1] where v0 = -target_offset_px, v1 = v0 + band_h
        //   tile at `vt.offset_px` covers [t0 .. t1] where t0 = -vt.offset_px, t1 = t0 + band_h
        let v0 = -target_offset_px;
        let v1 = v0 + band_h;
        let mut ivals: Vec<(f32, f32)> = Vec::with_capacity(pyr.vtiles.len());
        for vt in &pyr.vtiles {
            let t0 = -vt.offset_px;
            let t1 = t0 + band_h;
            if t1 > v0 && t0 < v1 {
                ivals.push((t0.max(v0), t1.min(v1)));
            }
        }
        if ivals.is_empty() {
            return Some(target_offset_px);
        }
        ivals.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        let top_gap = (ivals[0].0 - v0).max(0.0);
        let mut merged_end = ivals[0].1;
        for &(a, b) in &ivals[1..] {
            if a <= merged_end + 2.0 {
                merged_end = merged_end.max(b);
            }
        }
        let bot_gap = (v1 - merged_end).max(0.0);
        let lead = (band_h * 0.65).clamp(120.0, 520.0);
        if bot_gap > 2.0 {
            // Need content further DOWN (more negative offset_px)
            return Some(target_offset_px - lead);
        }
        if top_gap > 2.0 {
            // Need content further UP (more positive offset_px)
            return Some(target_offset_px + lead);
        }
        None
    });
    if res.is_some() {
        LAST_PRECAP_QPC.store(now_qpc, Ordering::Relaxed);
    }
    res
}

/// Returns `(view_h, track_b, timeline_view_ptr)` for vertical band computation.
pub fn current_timeline_layout_info() -> Option<(f32, f32, *mut c_void)> {
    let view = TIMELINE_VIEW_PTR.load(Ordering::Acquire);
    let hwnd = TIMELINE_HWND.load(Ordering::Acquire);
    if view.is_null() || hwnd.is_null() {
        return None;
    }
    let mut rc = RECT::default();
    unsafe {
        if GetClientRect(hwnd, &mut rc) == 0 {
            return None;
        }
    }
    let vh = (rc.bottom - rc.top) as f32;
    let tb = PYRAMID.with(|cell| {
        cell.borrow()
            .as_ref()
            .and_then(|p| {
                if p.sb_snap.valid && p.sb_snap.y_top > 100.0 {
                    Some(p.sb_snap.y_top)
                } else {
                    None
                }
            })
            .unwrap_or((vh - BOT_SB_H).max(TOP_BAR_H + 64.0))
    });
    Some((vh, tb, view))
}

pub fn begin_sb_drag_visual() {
    PYRAMID.with(|cell| {
        if let Some(pyr) = cell.borrow().as_ref() {
            if pyr.sb_snap.valid {
                SB_DRAG_BASE.set((
                    pyr.sb_snap.thumb_l,
                    pyr.sb_snap.thumb_r,
                    pyr.sb_snap.track_l,
                    pyr.sb_snap.track_r,
                ));
            } else {
                SB_DRAG_BASE.set((0.0, 0.0, 0.0, 0.0));
            }
        }
    });
    SB_DRAG_VISUAL.set(SbDragVisual::None);
}

pub fn update_sb_drag_pan(dx_px: f32) {
    SB_DRAG_VISUAL.set(SbDragVisual::Pan(dx_px));
}

pub fn update_sb_drag_zoom() {
    SB_DRAG_VISUAL.set(SbDragVisual::None);
}

pub fn clear_sb_drag_visual() {
    SB_DRAG_VISUAL.set(SbDragVisual::None);
    SB_DRAG_BASE.set((0.0, 0.0, 0.0, 0.0));
}

/// Captures Premiere's exact native horizontal scrollbar track & thumb geometry directly from
/// D2D draw calls during full-client tile capture — zero hardcoded offsets, pixel-exact at any DPI/zoom!
pub fn observe_tile_bottom_rect(sx0: f32, sy0: f32, sx1: f32, sy1: f32, col: [f32; 4]) {
    ACTIVE_RECORD.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(rec) = guard.as_mut() else {
            return;
        };
        let vh = rec.view_h;
        let vw = rec.view_w;
        let hw = rec.header_w;
        let w = sx1 - sx0;
        let h = sy1 - sy0;
        if sy0 < vh - 34.0
            || sy1 > vh - 3.0
            || h < 8.0
            || h > 18.0
            || sx0 < hw - 6.0
            || sx1 > vw - 16.0
        {
            return;
        }
        let max_track = (vw - hw).max(100.0);
        let lum = 0.2126 * col[0] + 0.7152 * col[1] + 0.0722 * col[2];
        // Track trough: wide dark bar spanning >= 70% of track width (works for any theme hue)
        if w >= max_track * 0.70 && lum < 0.38 {
            if w > (rec.sb_track_r - rec.sb_track_l) {
                rec.sb_track_l = sx0;
                rec.sb_track_r = sx1;
                rec.sb_y_top = sy0;
                rec.sb_y_bot = sy1;
            }
            return;
        }
        // Thumb pill: visible bar spanning less than the full track (works for neutral grey or tinted themes)
        if lum >= 0.18 && lum <= 0.85 && w >= 12.0 && w < max_track * 0.995 {
            if w > (rec.sb_thumb_r - rec.sb_thumb_l) {
                rec.sb_thumb_l = sx0;
                rec.sb_thumb_r = sx1;
                if rec.sb_y_bot <= rec.sb_y_top {
                    rec.sb_y_top = sy0;
                    rec.sb_y_bot = sy1;
                }
            }
        }
    });
}

/// Updates the live Playhead overlay color & top Y coordinate dynamically to match the user's theme.
#[inline]
pub fn set_playhead_theme_color(rgba: [f32; 4], top_y: f32) {
    PLAYHEAD_COLOR_R.store(rgba[0].to_bits(), Ordering::Relaxed);
    PLAYHEAD_COLOR_G.store(rgba[1].to_bits(), Ordering::Relaxed);
    PLAYHEAD_COLOR_B.store(rgba[2].to_bits(), Ordering::Relaxed);
    PLAYHEAD_COLOR_A.store(rgba[3].to_bits(), Ordering::Relaxed);
    if top_y >= TOP_BAR_H && top_y < 140.0 {
        PLAYHEAD_LINE_TOP_Y.store(top_y.to_bits(), Ordering::Relaxed);
    }
}

/// Returns the latest exact Playhead tick (`CTI`) if known.
#[inline]
pub fn live_playhead_tick() -> Option<i64> {
    if PLAYHEAD_HAS_TICK.load(Ordering::Acquire) {
        Some(PLAYHEAD_LIVE_TICK.load(Ordering::Relaxed))
    } else {
        None
    }
}

/// Returns the smooth 144 FPS Playhead tick (extrapolated smoothly between 24/30/60 Hz playback ticks,
/// clamped to at most 1.15 frame periods so it never overshoots when playback stops).
fn live_playhead_tick_smooth() -> Option<f64> {
    if !PLAYHEAD_HAS_TICK.load(Ordering::Acquire) {
        return None;
    }
    let base_tick = PLAYHEAD_LIVE_TICK.load(Ordering::Relaxed) as f64;
    let streak = PLAYHEAD_STREAK.load(Ordering::Relaxed);
    if streak >= 2 {
        let last_qpc = PLAYHEAD_LAST_QPC.load(Ordering::Relaxed);
        let vel = f64::from_bits(PLAYHEAD_VEL_TPS_BITS.load(Ordering::Relaxed));
        let last_dt = f64::from_bits(PLAYHEAD_LAST_DT_BITS.load(Ordering::Relaxed));
        if last_qpc != 0 && vel.is_finite() && vel.abs() > 1e6 && last_dt > 0.004 && last_dt < 0.090
        {
            let mut freq: i64 = 1;
            unsafe { QueryPerformanceFrequency(&mut freq) };
            let elapsed_s =
                qpc_now().saturating_sub(last_qpc) as f64 / (freq.max(1) as f64);
            if elapsed_s > 0.0 && elapsed_s < 0.11 {
                let clamped_dt = elapsed_s.min(last_dt * 1.15);
                return Some((base_tick + vel * clamped_dt).max(0.0));
            }
        }
    }
    Some(base_tick)
}

#[inline]
pub fn is_capturing_tile() -> bool {
    ACTIVE_RECORD.with(|r| r.borrow().is_some())
}

unsafe fn seed_playhead_from_view(view_ptr: *mut c_void) {
    if PLAYHEAD_HAS_TICK.load(Ordering::Relaxed) || view_ptr.is_null() {
        return;
    }
    // TimelineView + 0x118 -> PreviewBarArea*, PreviewBarArea + 0xA8 -> i64 current_playhead_tick
    let preview_bar = *((view_ptr as *const u8).add(0x118) as *const usize);
    if preview_bar > 0x10000 && (preview_bar & 0x7) == 0 {
        let tick = *((preview_bar as *const u8).add(0xA8) as *const i64);
        if tick >= 0 && tick < (TICKS_PER_SEC as i64) * 86_400 {
            PLAYHEAD_LIVE_TICK.store(tick, Ordering::Relaxed);
            PLAYHEAD_HAS_TICK.store(true, Ordering::Release);
            if !PLAYHEAD_LOGGED_SEED.swap(true, Ordering::Relaxed) {
                log_line(
                    "playhead",
                    &format!(
                        "Seeded Playhead from PreviewBarArea(+0x118/+0xA8): tick={tick} ({:.3}s)",
                        tick as f64 / TICKS_PER_SEC
                    ),
                );
            }
        }
    }
}

unsafe extern "system" fn hook_OnCurrentTimeChanged(this: *mut c_void, tick: i64) {
    let tramp: FnOnCurrentTimeChanged =
        std::mem::transmute(TRAMP_ON_CURRENT_TIME_CHANGED.load(Ordering::Acquire));
    if !crate::is_shutting_down() && !this.is_null() {
        let now = qpc_now();
        let prev_has = PLAYHEAD_HAS_TICK.load(Ordering::Relaxed);
        let prev_tick = PLAYHEAD_LIVE_TICK.load(Ordering::Relaxed);
        let prev_qpc = PLAYHEAD_LAST_QPC.load(Ordering::Relaxed);

        if prev_has && prev_qpc != 0 && tick != prev_tick {
            let mut freq: i64 = 1;
            QueryPerformanceFrequency(&mut freq);
            let dt_s = now.saturating_sub(prev_qpc) as f64 / (freq.max(1) as f64);
            let dtick = (tick - prev_tick) as f64;
            let inst_vel = if dt_s > 0.004 && dt_s < 0.090 {
                dtick / dt_s
            } else {
                0.0
            };
            // Consistent playback rate (0.1x..16x realtime, same sign as previous velocity)
            let rt = TICKS_PER_SEC;
            if inst_vel.abs() >= rt * 0.1 && inst_vel.abs() <= rt * 16.0 {
                let prev_vel = f64::from_bits(PLAYHEAD_VEL_TPS_BITS.load(Ordering::Relaxed));
                let streak = if prev_vel != 0.0 && prev_vel.signum() == inst_vel.signum() {
                    PLAYHEAD_STREAK.load(Ordering::Relaxed).saturating_add(1)
                } else {
                    1
                };
                let smooth_vel = if streak >= 2 {
                    prev_vel * 0.6 + inst_vel * 0.4
                } else {
                    inst_vel
                };
                PLAYHEAD_VEL_TPS_BITS.store(smooth_vel.to_bits(), Ordering::Relaxed);
                PLAYHEAD_LAST_DT_BITS.store(dt_s.to_bits(), Ordering::Relaxed);
                PLAYHEAD_STREAK.store(streak, Ordering::Relaxed);
            } else {
                PLAYHEAD_STREAK.store(0, Ordering::Relaxed);
                PLAYHEAD_VEL_TPS_BITS.store(0, Ordering::Relaxed);
            }
        } else if tick != prev_tick {
            PLAYHEAD_STREAK.store(0, Ordering::Relaxed);
            PLAYHEAD_VEL_TPS_BITS.store(0, Ordering::Relaxed);
        }

        PLAYHEAD_LIVE_TICK.store(tick, Ordering::Relaxed);
        PLAYHEAD_LAST_QPC.store(now, Ordering::Relaxed);
        PLAYHEAD_HAS_TICK.store(true, Ordering::Release);

        if !PLAYHEAD_LOGGED_FIRST.swap(true, Ordering::Relaxed) {
            log_line(
                "playhead",
                &format!(
                    "OnCurrentTimeChanged #1: tick={tick} ({:.3}s)",
                    tick as f64 / TICKS_PER_SEC
                ),
            );
        } else if prev_qpc != 0 && tick != prev_tick {
            let mut freq: i64 = 1;
            QueryPerformanceFrequency(&mut freq);
            let dt_us =
                (now.saturating_sub(prev_qpc) as u128 * 1_000_000) / (freq.max(1) as u128);
            if dt_us > 1000 && dt_us < 500_000 {
                let sum = PLAYHEAD_DT_SUM_US.fetch_add(dt_us as u64, Ordering::Relaxed) + dt_us as u64;
                let cnt = PLAYHEAD_TICK_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                if cnt % 120 == 0 {
                    let avg_ms = (sum as f64 / cnt as f64) / 1000.0;
                    let hz = if avg_ms > 0.0 { 1000.0 / avg_ms } else { 0.0 };
                    let gpu_on = crate::mods::smooth_timeline::current_gpu_pose().is_some();
                    log_line(
                        "playhead",
                        &format!(
                            "OnCurrentTimeChanged #{cnt}: avg_dt={avg_ms:.1} ms ({hz:.1} Hz), gpu_pose={gpu_on}"
                        ),
                    );
                }
            }
        }

        // While our 144 FPS GPU animation owns the timeline, defer Premiere's native
        // OnCurrentTimeChanged (which updates EditLineTimeIndicator/PreviewBarArea at shifted
        // pre-capture coordinates and calls synchronous UI_DrawNow()!). Our 144 Hz replay_gpu_frame
        // already renders the live Playhead at the exact on-screen pose, and flush_deferred_playhead()
        // syncs Premiere cleanly the instant the animation commits!
        if PLAYHEAD_HOOKS_READY.load(Ordering::Relaxed)
            && crate::mods::smooth_timeline::current_gpu_pose().is_some()
        {
            PLAYHEAD_DEFERRED_SYNC.store(true, Ordering::Release);
            return;
        }

        // Back in native mode: if our GPU overlay previously painted on the live swapchain,
        // invalidate that exact 16px strip so Premiere's narrow 1px invalidation never leaves a ghost!
        let last_x = PLAYHEAD_LAST_OVERLAY_X.swap(-1, Ordering::AcqRel);
        if last_x >= 0 {
            let tl = TIMELINE_HWND.load(Ordering::Acquire);
            if !tl.is_null() && IsWindow(tl) != 0 {
                let strip = RECT {
                    left: (last_x - 8).max(0),
                    top: 28,
                    right: last_x + 9,
                    bottom: 4096,
                };
                InvalidateRect(tl, &strip, 0);
            }
        }
    }
    tramp(this, tick);
}

/// Syncs Premiere's native Playhead widgets (`EditLineTimeIndicator`, `TimeBarArea`, `PreviewBarArea`)
/// after a GPU animation commits/cancels if playback ticks arrived while animating.
pub unsafe fn flush_deferred_playhead(view: *mut c_void) {
    if crate::is_shutting_down() || view.is_null() {
        PLAYHEAD_DEFERRED_SYNC.store(false, Ordering::Release);
        return;
    }
    if PLAYHEAD_DEFERRED_SYNC.swap(false, Ordering::AcqRel)
        && PLAYHEAD_HAS_TICK.load(Ordering::Acquire)
    {
        let p = TRAMP_ON_CURRENT_TIME_CHANGED.load(Ordering::Acquire);
        if !p.is_null() {
            let tramp: FnOnCurrentTimeChanged = std::mem::transmute(p);
            let tick = PLAYHEAD_LIVE_TICK.load(Ordering::Relaxed);
            tramp(view, tick);
        }
    }
}

unsafe extern "system" fn hook_EditLineTimeIndicator_Draw(
    this: *mut c_void,
    drawbot: *mut c_void,
) {
    let tramp: FnEditLineDraw = std::mem::transmute(TRAMP_EDITLINE_DRAW.load(Ordering::Acquire));
    if crate::is_shutting_down() {
        tramp(this, drawbot);
        return;
    }
    // Never bake the vertical Playhead line into static GPU pyramid tiles, and never let Premiere
    // paint a stale wrong-X Playhead line while our 144 FPS GPU animation owns the viewport!
    if PLAYHEAD_HOOKS_READY.load(Ordering::Relaxed)
        && (is_capturing_tile() || crate::mods::smooth_timeline::current_gpu_pose().is_some())
    {
        if !PLAYHEAD_LOGGED_EDITLINE_SKIP.swap(true, Ordering::Relaxed) {
            log_line("playhead", "EditLineTimeIndicator::Draw skipped during tile capture!");
        }
        return;
    }
    tramp(this, drawbot);
}

unsafe extern "system" fn hook_DrawPlayheadThumb(
    this: *mut c_void,
    ctx: *mut c_void,
    x: i32,
    y: i32,
    a5: usize,
    a6: usize,
    a7: usize,
    a8: usize,
    a9: usize,
    a10: usize,
) {
    let tramp: FnDrawPlayheadThumb =
        std::mem::transmute(TRAMP_TIMEBAR_DRAW.load(Ordering::Acquire));
    if crate::is_shutting_down() || this.is_null() {
        tramp(this, ctx, x, y, a5, a6, a7, a8, a9, a10);
        return;
    }
    // Skip ONLY the 5-point Playhead pentagon handle during GPU tile capture or while our
    // 144 FPS GPU animation owns this Timeline TimeBar — preserves 100% of Timecode Ruler numbers
    // (00:09:00:00, 00:09:05:00...) and leaves Source/Program Monitor scrubbers untouched!
    let capturing = is_capturing_tile();
    if capturing {
        TIMELINE_TIMEBAR_APP.store(this, Ordering::Release);
    }
    let is_tl_animating = crate::mods::smooth_timeline::current_gpu_pose().is_some()
        && TIMELINE_TIMEBAR_APP.load(Ordering::Acquire) == this;
    if PLAYHEAD_HOOKS_READY.load(Ordering::Relaxed) && (capturing || is_tl_animating) {
        if capturing && !PLAYHEAD_LOGGED_TIMEBAR_SKIP.swap(true, Ordering::Relaxed) {
            log_line(
                "playhead",
                "DrawPlayheadThumb skipped during tile capture (Timecode Ruler numbers preserved)!",
            );
        }
        return;
    }
    tramp(this, ctx, x, y, a5, a6, a7, a8, a9, a10);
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

/// Returns `true` if `rt` is the persistent Timeline Direct2D render target.
/// Scoping D2D brush/bitmap caches to this persistent RT prevents `D2DERR_WRONG_RESOURCE_DOMAIN`
/// (`0x88990015`) when Premiere destroys transient popup/dialog RTs and Windows recycles their address.
#[inline]
pub fn is_timeline_dc(rt: *mut c_void) -> bool {
    let tl_dc = TIMELINE_DC.load(Ordering::Acquire);
    !tl_dc.is_null() && rt == tl_dc
}

/// Synchronously releases all held GPU ID2D1Bitmap1 tiles & swapchain on the UI thread before D2D teardown.
pub unsafe fn release_all_now() {
    PYRAMID_GEN.fetch_add(1, Ordering::AcqRel);
    TIMELINE_VIEW_PTR.store(null_mut(), Ordering::Release);
    TIMELINE_HWND.store(null_mut(), Ordering::Release);
    TIMELINE_DC.store(null_mut(), Ordering::Release);
    TIMELINE_TIMEBAR_APP.store(null_mut(), Ordering::Release);
    PLAYHEAD_DEFERRED_SYNC.store(false, Ordering::Release);
    clear_sb_drag_visual();
    let _ = SILENT_REPLAY_POSE.try_with(|p| {
        if let Ok(mut g) = p.try_borrow_mut() {
            *g = None;
        }
    });
    let _ = SILENT_VSCROLL_POSE.try_with(|p| {
        if let Ok(mut g) = p.try_borrow_mut() {
            *g = None;
        }
    });
    VSCROLL_CAP_OFFSET.set(None);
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
                pyr.release_playhead_brush();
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
    if elapsed_ms < 30 {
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
    seed_playhead_from_view(view_ptr);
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
                    sb_track_l: 0.0,
                    sb_track_r: 0.0,
                    sb_thumb_l: 0.0,
                    sb_thumb_r: 0.0,
                    sb_y_top: 0.0,
                    sb_y_bot: 0.0,
                });
            });
        } else {
            com_release(orig_target);
        }
    }
    com_release(dc11);
}

/// Composites a 144 FPS vertical band slide (`[0 .. track_r, band_top .. band_bot]`) onto `dc11`
/// while locking Top Bar, Ruler, other Track Section, Divider, and Scrollbars 100% intact.
unsafe fn draw_vscroll_layers(
    dc11: *mut c_void,
    pyr: &mut PyramidState,
    w: f32,
    h: f32,
    pose: VScrollPose,
) {
    if pyr.vtiles.is_empty() {
        return;
    }
    let vtbl = *(dc11 as *const *const *const c_void);
    let set_xform: FnSetTransform = std::mem::transmute(*vtbl.add(30));
    let push_clip: FnPushClip = std::mem::transmute(*vtbl.add(45));
    let pop_clip: FnPopClip = std::mem::transmute(*vtbl.add(46));
    let clear_fn: FnClear = std::mem::transmute(*vtbl.add(47));
    let draw_img: FnDrawImage = std::mem::transmute(*vtbl.add(83));

    let identity = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    let hw = if !pyr.tiles.is_empty() {
        pyr.tiles[pyr.latest_idx].header_w.clamp(80.0, w * 0.5)
    } else {
        REF_HEADER_W.load(Ordering::Relaxed) as f32
    };
    let track_r = (w - RIGHT_SB_W).max(hw + 32.0);
    let track_b = if pyr.sb_snap.valid && pyr.sb_snap.y_top > 100.0 {
        pyr.sb_snap.y_top
    } else {
        (h - BOT_SB_H).max(TOP_BAR_H + 32.0)
    };
    let band_top = pose.band_top.clamp(TOP_BAR_H + 24.0, track_b - 24.0);
    let band_bot = pose.band_bot.clamp(band_top + 24.0, track_b);

    // 1. Static full-window chrome + non-scrolling track section from vtiles[0]
    set_xform(dc11, &identity);
    draw_img(dc11, pyr.vtiles[0].bmp, null(), null(), 1, 0);

    // 2. Sliding vertical track band (includes BOTH Track Headers 0..hw AND clips hw..track_r!)
    let band_rc = [0.0f32, band_top, track_r, band_bot];
    push_clip(dc11, &band_rc, 1);
    clear_fn(dc11, &THEME_BG);

    // Pick single closest foreground VTile + at most 1 filler VTile above or below (max 2 GPU blits!)
    let mut best_fg: Option<(usize, f32)> = None;
    for (i, vt) in pyr.vtiles.iter().enumerate() {
        let dy = pose.cur_offset_px - vt.offset_px;
        let y0 = (band_top + dy).max(band_top);
        let y1 = (band_bot + dy).min(band_bot);
        let vis = y1 - y0;
        if vis > 1.0 {
            if best_fg.map_or(true, |(_, bv)| vis > bv) {
                best_fg = Some((i, vis));
            }
        }
    }

    pyr.use_counter = pyr.use_counter.wrapping_add(1);
    let stamp = pyr.use_counter;
    let draw_vtile_in_strip = |vt: &mut VTile, clip_t: f32, clip_b: f32| {
        if clip_b - clip_t < 1.0 {
            return;
        }
        vt.last_used = stamp;
        let dy = pose.cur_offset_px - vt.offset_px;
        let y0 = (band_top + dy).max(clip_t);
        let y1 = (band_bot + dy).min(clip_b);
        if y1 - y0 < 1.0 {
            return;
        }
        let sub_rc = [0.0f32, y0, track_r, y1];
        push_clip(dc11, &sub_rc, 1);
        let mat = [1.0f32, 0.0, 0.0, 1.0, 0.0, dy];
        set_xform(dc11, &mat);
        let src_rc = [0.0f32, band_top, track_r, band_bot];
        let src_off = [0.0f32, band_top];
        draw_img(dc11, vt.bmp, &src_off, &src_rc, 1, 0);
        set_xform(dc11, &identity);
        pop_clip(dc11);
    };

    if let Some((fg_idx, _)) = best_fg {
        let (fg_y0, fg_y1) = {
            let dy = pose.cur_offset_px - pyr.vtiles[fg_idx].offset_px;
            ((band_top + dy).max(band_top), (band_bot + dy).min(band_bot))
        };
        draw_vtile_in_strip(&mut pyr.vtiles[fg_idx], fg_y0, fg_y1);

        if fg_y0 > band_top + 1.0 {
            let mut best_t: Option<(usize, f32)> = None;
            for (i, vt) in pyr.vtiles.iter().enumerate() {
                if i == fg_idx {
                    continue;
                }
                let dy = pose.cur_offset_px - vt.offset_px;
                let ov = (band_bot + dy).min(fg_y0) - (band_top + dy).max(band_top);
                if ov > 1.0 && best_t.map_or(true, |(_, bv)| ov > bv) {
                    best_t = Some((i, ov));
                }
            }
            if let Some((ti, _)) = best_t {
                draw_vtile_in_strip(&mut pyr.vtiles[ti], band_top, fg_y0);
            }
        }
        if fg_y1 < band_bot - 1.0 {
            let mut best_b: Option<(usize, f32)> = None;
            for (i, vt) in pyr.vtiles.iter().enumerate() {
                if i == fg_idx {
                    continue;
                }
                let dy = pose.cur_offset_px - vt.offset_px;
                let ov = (band_bot + dy).min(band_bot) - (band_top + dy).max(fg_y1);
                if ov > 1.0 && best_b.map_or(true, |(_, bv)| ov > bv) {
                    best_b = Some((i, ov));
                }
            }
            if let Some((bi, _)) = best_b {
                draw_vtile_in_strip(&mut pyr.vtiles[bi], fg_y1, band_bot);
            }
        }
    }

    pop_clip(dc11);

    // 3. Crisp Live 144 FPS Playhead Overlay on top!
    if PLAYHEAD_HOOKS_READY.load(Ordering::Relaxed) {
        draw_live_playhead(
            dc11,
            pyr,
            hw,
            track_r,
            track_b,
            pose.start_tick,
            pose.zoom_scale,
            true,
        );
    }
}

/// Replays our 144 FPS Vertical Band-Slide GPU frame!
pub unsafe fn replay_gpu_vscroll_frame(
    hwnd: HWND,
    band_top: f32,
    band_bot: f32,
    cur_offset_px: f32,
    start_tick: f64,
    zoom_scale: f64,
) -> bool {
    if crate::is_shutting_down() || !ENABLED.load(Ordering::Relaxed) || hwnd.is_null() {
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
        if pyr.hwnd != hwnd || pyr.dc.is_null() || pyr.vtiles.is_empty() {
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

        let pose = VScrollPose {
            band_top,
            band_bot,
            cur_offset_px,
            start_tick,
            zoom_scale,
        };
        IN_REPLAY.with(|r| *r.borrow_mut() = true);
        orig_begin(pyr.dc);
        draw_vscroll_layers(dc11, pyr, w, h, pose);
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
        hr >= 0
    })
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
    // Live 144 FPS horizontal Zoom/ScrollBar thumb (O━━━━━━━O) anchored to Premiere's exact captured snapshot
    if pyr.sb_snap.valid {
        draw_live_hscrollbar(
            dc11,
            pyr,
            start_tick,
            zoom_scale,
            (track_r - hw).max(64.0) as f64,
        );
    }
    pop_clip(dc11);

    // Pass 4: Fast Non-Overlapping GPU Texture Tile Compositor (AT MOST 3 blits = ~0.15 ms constant time!)
    let outer_rc = [hw, TOP_BAR_H, track_r, track_b];
    push_clip(dc11, &outer_rc, 1);
    clear_fn(dc11, &THEME_BG);

    let ticks_per_px = zoom_scale * TICKS_PER_SEC;
    let end_tick = start_tick + ((track_r - hw) as f64) * ticks_per_px;
    let mid_tick = (start_tick + end_tick) * 0.5;

    // 1. Pick SINGLE best tile overlapping the viewport.
    // Strongly prefer a tile that covers the ENTIRE viewport [start_tick .. end_tick] seamlessly
    // so we NEVER stitch two tiles with mismatched zoom scales or duplicated pinned clip labels!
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
        let covers_full = t.start_tick <= start_tick + ticks_per_px * 2.0
            && t.end_tick >= end_tick - ticks_per_px * 2.0;
        let covers_mid = t.start_tick <= mid_tick && t.end_tick >= mid_tick;
        let cov_penalty = if covers_full && scale_x >= 0.25 && scale_x <= 4.0 {
            0.0
        } else if covers_mid {
            1.2
        } else {
            2.5
        };
        let score = log_err + cov_penalty;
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

        let fg_scale = pyr.tiles[fg_idx].zoom_scale;

        // If left strip [hw .. fg_x0] is uncovered, only stitch a filler tile whose zoom_scale
        // matches closely (prevents harsh vertical seams & duplicated pinned clip labels!).
        if fg_x0 > hw + 1.0 {
            let gap_end_tick = start_tick + ((fg_x0 - hw) as f64) * ticks_per_px;
            let mut best_l: Option<(usize, f64)> = None;
            for (idx, t) in pyr.tiles.iter().enumerate() {
                if idx == fg_idx || t.end_tick <= start_tick || t.start_tick >= gap_end_tick {
                    continue;
                }
                let rel_scale = t.zoom_scale / fg_scale;
                if rel_scale < 0.85 || rel_scale > 1.18 {
                    continue;
                }
                let scale_x = t.zoom_scale / zoom_scale;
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

        // If right strip [fg_x1 .. track_r] is uncovered, only stitch a same-zoom filler tile!
        if fg_x1 < track_r - 1.0 {
            let gap_start_tick = start_tick + ((fg_x1 - hw) as f64) * ticks_per_px;
            let mut best_r: Option<(usize, f64)> = None;
            for (idx, t) in pyr.tiles.iter().enumerate() {
                if idx == fg_idx || t.end_tick <= gap_start_tick || t.start_tick >= end_tick {
                    continue;
                }
                let rel_scale = t.zoom_scale / fg_scale;
                if rel_scale < 0.85 || rel_scale > 1.18 {
                    continue;
                }
                let scale_x = t.zoom_scale / zoom_scale;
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

    // Pass 5: Crisp Live 144 FPS Playhead Overlay (exact theme color, zero ghosting, zero flicker!)
    if PLAYHEAD_HOOKS_READY.load(Ordering::Relaxed) {
        draw_live_playhead(dc11, pyr, hw, track_r, track_b, start_tick, zoom_scale, true);
    }
}

/// Draws the live Playhead handle + vertical line on top of `dc11` (assumes BeginDraw is active).
/// `extrapolate`: true during 144 FPS GPU animation replay, false on static/commit full-client paint
/// so static commits land on Premiere's exact un-extrapolated Playhead tick.
unsafe fn draw_live_playhead(
    dc11: *mut c_void,
    pyr: &mut PyramidState,
    hw: f32,
    track_r: f32,
    track_b: f32,
    start_tick: f64,
    zoom_scale: f64,
    extrapolate: bool,
) {
    let live_tick = if extrapolate {
        match live_playhead_tick_smooth() {
            Some(t) => t,
            None => return,
        }
    } else {
        match live_playhead_tick() {
            Some(t) => t as f64,
            None => return,
        }
    };
    let ticks_per_px = zoom_scale * TICKS_PER_SEC;
    if !(ticks_per_px > 0.0 && ticks_per_px.is_finite()) {
        return;
    }
    let px = hw + ((live_tick - start_tick) / ticks_per_px) as f32;
    if px < hw - 8.0 || px > track_r + 8.0 {
        return;
    }

    let rgba_bits = [
        PLAYHEAD_COLOR_R.load(Ordering::Relaxed),
        PLAYHEAD_COLOR_G.load(Ordering::Relaxed),
        PLAYHEAD_COLOR_B.load(Ordering::Relaxed),
        PLAYHEAD_COLOR_A.load(Ordering::Relaxed),
    ];
    let vtbl = *(dc11 as *const *const *const c_void);
    let create_brush: FnCreateSolidColorBrush = std::mem::transmute(*vtbl.add(8));
    if pyr.playhead_brush.is_null() || pyr.playhead_brush_rgba != rgba_bits {
        pyr.release_playhead_brush();
        let col = [
            f32::from_bits(rgba_bits[0]),
            f32::from_bits(rgba_bits[1]),
            f32::from_bits(rgba_bits[2]),
            f32::from_bits(rgba_bits[3]),
        ];
        let mut b: *mut c_void = null_mut();
        if create_brush(dc11, &col, null(), &mut b) >= 0 && !b.is_null() {
            pyr.playhead_brush = b;
            pyr.playhead_brush_rgba = rgba_bits;
        } else {
            return;
        }
    }
    if pyr.playhead_cap_brush.is_null() {
        // Match the detected theme Playhead color (blue, pink, etc.) so custom themes never clash
        let cap_col = [
            f32::from_bits(rgba_bits[0]),
            f32::from_bits(rgba_bits[1]),
            f32::from_bits(rgba_bits[2]),
            f32::from_bits(rgba_bits[3]),
        ];
        let mut cb: *mut c_void = null_mut();
        if create_brush(dc11, &cap_col, null(), &mut cb) >= 0 && !cb.is_null() {
            pyr.playhead_cap_brush = cb;
        }
    }
    let cap_brush = if !pyr.playhead_cap_brush.is_null() {
        pyr.playhead_cap_brush
    } else {
        pyr.playhead_brush
    };

    let set_xform: FnSetTransform = std::mem::transmute(*vtbl.add(30));
    let push_clip: FnPushClip = std::mem::transmute(*vtbl.add(45));
    let pop_clip: FnPopClip = std::mem::transmute(*vtbl.add(46));
    let fill_rect: FnFillRect = std::mem::transmute(*vtbl.add(17));

    let identity = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
    set_xform(dc11, &identity);

    let clip_rc = [hw, TOP_BAR_H, track_r, track_b];
    push_clip(dc11, &clip_rc, 1);

    let line_top = f32::from_bits(PLAYHEAD_LINE_TOP_Y.load(Ordering::Relaxed))
        .clamp(TOP_BAR_H + 14.0, track_b - 8.0);
    // Match Premiere's +1px truncation alignment (PreviewBarArea::GetPlayheadRect: lea eax, [rbx+1])
    let x_l = px.floor() + 1.0;
    PLAYHEAD_LAST_OVERLAY_X.store(x_l as i32, Ordering::Release);

    // 1. Crisp 1 px vertical Playhead line down the entire track area (exact steel-blue theme line)
    let line_rc = [x_l, line_top, x_l + 1.0, track_b];
    fill_rect(dc11, &line_rc, pyr.playhead_brush);

    // 2. Native-proportioned 9x12 px Playhead pentagon handle inside the Timecode Ruler
    let h_bot = line_top - 1.0;
    let r0 = [x_l - 4.0, (h_bot - 12.0).max(TOP_BAR_H), x_l + 5.0, h_bot - 5.0]; // 9x7
    let r1 = [x_l - 3.0, h_bot - 5.0, x_l + 4.0, h_bot - 4.0]; // 7x1
    let r2 = [x_l - 2.0, h_bot - 4.0, x_l + 3.0, h_bot - 2.0]; // 5x2
    let r3 = [x_l - 1.0, h_bot - 2.0, x_l + 2.0, h_bot - 1.0]; // 3x1
    let r4 = [x_l, h_bot - 1.0, x_l + 1.0, h_bot]; // 1x1 tip
    fill_rect(dc11, &r0, cap_brush);
    fill_rect(dc11, &r1, cap_brush);
    fill_rect(dc11, &r2, cap_brush);
    fill_rect(dc11, &r3, cap_brush);
    fill_rect(dc11, &r4, cap_brush);

    pop_clip(dc11);
}

/// Renders Premiere's live 144 FPS horizontal Zoom/ScrollBar thumb (`O━━━━━━━O`) inside the
/// already-clipped `bot_sb` region, anchored to Premiere's exact native thumb snapshot.
unsafe fn draw_live_hscrollbar(
    dc11: *mut c_void,
    pyr: &mut PyramidState,
    start_tick: f64,
    zoom_scale: f64,
    track_w: f64,
) {
    let snap = pyr.sb_snap;
    let sb_l = snap.track_l;
    let sb_r = snap.track_r;
    if !snap.valid || sb_r - sb_l < 60.0 || snap.y_bot <= snap.y_top {
        return;
    }

    let orig_w = snap.thumb_r - snap.thumb_l;
    let (thumb_l, thumb_r) = match SB_DRAG_VISUAL.get() {
        SbDragVisual::Pan(dx) if orig_w < 30.0 => {
            let (bl, br, tl, tr) = SB_DRAG_BASE.get();
            if br <= bl || tr <= tl {
                return;
            }
            let bw = (br - bl).max(24.0);
            let nl = (bl + dx).clamp(tl, tr - bw);
            (nl, nl + bw)
        }
        _ => {
            // Exact camera-derived thumb from Premiere's captured native snapshot:
            // Works symmetrically for O-handle zooms, Alt+Wheel, 3/4 kzoom, and bar pans with zero flipping!
            if orig_w < 30.0 || snap.ref_view_ticks <= 0.0 {
                return;
            }
            let tps_px = snap.ref_view_ticks / (orig_w as f64);
            let cur_view_ticks = track_w * zoom_scale * TICKS_PER_SEC;
            let d_l = ((start_tick - snap.ref_start_tick) / tps_px) as f32;
            let new_w = ((cur_view_ticks / tps_px) as f32).clamp(24.0, sb_r - sb_l);
            let nl = (snap.thumb_l + d_l).clamp(sb_l, sb_r - 24.0);
            let nr = (nl + new_w).clamp(nl + 24.0, sb_r);
            (nl, nr)
        }
    };

    let vtbl = *(dc11 as *const *const *const c_void);
    let create_brush: FnCreateSolidColorBrush = std::mem::transmute(*vtbl.add(8));
    let ensure_brush = |slot: &mut *mut c_void, rgba: [f32; 4]| -> bool {
        if slot.is_null() {
            let mut b: *mut c_void = null_mut();
            if create_brush(dc11, &rgba, null(), &mut b) >= 0 && !b.is_null() {
                *slot = b;
            }
        }
        !slot.is_null()
    };
    if !ensure_brush(&mut pyr.sb_track_brush, [0.094, 0.110, 0.173, 1.0])
        || !ensure_brush(&mut pyr.sb_thumb_brush, [0.294, 0.294, 0.294, 1.0])
        || !ensure_brush(&mut pyr.sb_ring_brush, [0.690, 0.690, 0.690, 1.0])
        || !ensure_brush(&mut pyr.sb_hole_brush, [0.047, 0.055, 0.086, 1.0])
    {
        return;
    }

    let fill_rect: FnFillRect = std::mem::transmute(*vtbl.add(17));
    let draw_ellipse: FnDrawEllipse = std::mem::transmute(*vtbl.add(20));
    let fill_ellipse: FnFillEllipse = std::mem::transmute(*vtbl.add(21));

    let y_top = snap.y_top;
    let y_bot = snap.y_bot;
    let cy = (y_top + y_bot) * 0.5;
    let rad = ((y_bot - y_top) * 0.5 - 1.0).clamp(4.5, 6.5);

    // 1. Track trough
    let track_rc = [sb_l, y_top, sb_r, y_bot];
    fill_rect(dc11, &track_rc, pyr.sb_track_brush);

    // 2. Thumb bar between circular handles
    let bar_rc = [thumb_l + rad, y_top, (thumb_r - rad).max(thumb_l + rad), y_bot];
    fill_rect(dc11, &bar_rc, pyr.sb_thumb_brush);

    // 3. Left & right circular zoom handles (O)
    let left_ell = [thumb_l + rad, cy, rad, rad];
    let right_ell = [thumb_r - rad, cy, rad, rad];
    fill_ellipse(dc11, &left_ell, pyr.sb_hole_brush);
    draw_ellipse(dc11, &left_ell, pyr.sb_ring_brush, 1.6, null_mut());
    fill_ellipse(dc11, &right_ell, pyr.sb_hole_brush);
    draw_ellipse(dc11, &right_ell, pyr.sb_ring_brush, 1.6, null_mut());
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
        // Partial or direct UI_DrawNow() repaint on TIMELINE_DC while smooth_timeline is animating
        // at 144 FPS: re-composite our GPU tiles + LIVE Playhead at the exact on-screen pose
        // before EndDraw so Premiere never flashes stale shifted content or a wrong-X Playhead!
        if PLAYHEAD_HOOKS_READY.load(Ordering::Relaxed) {
            let tl_hwnd = TIMELINE_HWND.load(Ordering::Acquire);
            let tl_dc = TIMELINE_DC.load(Ordering::Acquire);
            if !tl_hwnd.is_null() && dc == tl_dc {
                let vpose = SILENT_VSCROLL_POSE.with(|p| *p.borrow()).or_else(|| {
                    crate::mods::smooth_timeline::current_vscroll_pose().map(
                        |(bt, bb, cur, st, sc)| VScrollPose {
                            band_top: bt,
                            band_bot: bb,
                            cur_offset_px: cur,
                            start_tick: st,
                            zoom_scale: sc,
                        },
                    )
                });
                if let Some(vp) = vpose {
                    let mut rc = RECT::default();
                    if GetClientRect(tl_hwnd, &mut rc) != 0 {
                        let vw = (rc.right - rc.left) as f32;
                        let vh = (rc.bottom - rc.top) as f32;
                        if vw >= 120.0 && vh >= 80.0 {
                            let dc11 = com_qi(dc, &IID_ID2D1_DEVICE_CONTEXT);
                            if !dc11.is_null() {
                                IN_REPLAY.with(|r| *r.borrow_mut() = true);
                                PYRAMID.with(|cell| {
                                    if let Some(pyr) = cell.borrow_mut().as_mut() {
                                        if !pyr.vtiles.is_empty() {
                                            draw_vscroll_layers(dc11, pyr, vw, vh, vp);
                                        }
                                    }
                                });
                                IN_REPLAY.with(|r| *r.borrow_mut() = false);
                                com_release(dc11);
                            }
                        }
                    }
                } else if let Some((vis_start, vis_scale)) =
                    crate::mods::smooth_timeline::current_gpu_pose()
                {
                    let mut rc = RECT::default();
                    if GetClientRect(tl_hwnd, &mut rc) != 0 {
                        let vw = (rc.right - rc.left) as f32;
                        let vh = (rc.bottom - rc.top) as f32;
                        if vw >= 120.0 && vh >= 80.0 {
                            let dc11 = com_qi(dc, &IID_ID2D1_DEVICE_CONTEXT);
                            if !dc11.is_null() {
                                IN_REPLAY.with(|r| *r.borrow_mut() = true);
                                PYRAMID.with(|cell| {
                                    if let Some(pyr) = cell.borrow_mut().as_mut() {
                                        if !pyr.tiles.is_empty() {
                                            draw_pyramid_layers(
                                                dc11, pyr, vw, vh, vis_start, vis_scale,
                                            );
                                        }
                                    }
                                });
                                IN_REPLAY.with(|r| *r.borrow_mut() = false);
                                com_release(dc11);
                            }
                        }
                    }
                }
            }
        }
        let hr_p = orig_end(dc, tag1, tag2);
        if hr_p == -2003238891 {
            // D2DERR_WRONG_RESOURCE_DOMAIN (0x88990015): recycled RT address — self-heal all D2D caches immediately!
            crate::mods::drawbot_accel::invalidate_drawbot_caches();
            crate::mods::d2d_bitmap_pool::invalidate_bitmap_pool();
            invalidate_pyramid();
            log_line("drawbot_display_list", "Recovered from D2DERR_WRONG_RESOURCE_DOMAIN (0x88990015) — invalidated D2D caches");
        }
        return hr_p;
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
                    playhead_brush: null_mut(),
                    playhead_brush_rgba: [0; 4],
                    playhead_cap_brush: null_mut(),
                    sb_track_brush: null_mut(),
                    sb_thumb_brush: null_mut(),
                    sb_ring_brush: null_mut(),
                    sb_hole_brush: null_mut(),
                    sb_snap: SbSnap::default(),
                    tiles: Vec::with_capacity(MAX_PYRAMID_TILES),
                    vtiles: Vec::with_capacity(MAX_VTILES),
                    latest_idx: 0,
                    use_counter: 1,
                });
                if pyr.dc != dc {
                    pyr.release_playhead_brush();
                }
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
                if let Some(v_off) = VSCROLL_CAP_OFFSET.get() {
                    // Silent vertical pre-capture: store directly in vtiles instead of horizontal pyramid!
                    pyr.insert_vtile(rec.cmd_list, v_off);
                } else {
                    pyr.use_counter = pyr.use_counter.wrapping_add(1);
                    let is_silent = SILENT_REPLAY_POSE.with(|p| p.borrow().is_some());
                    if !is_silent
                        && rec.sb_thumb_r > rec.sb_thumb_l + 8.0
                        && rec.sb_y_bot > rec.sb_y_top + 4.0
                    {
                        let tl = if rec.sb_track_r > rec.sb_track_l + 60.0 {
                            rec.sb_track_l
                        } else {
                            hw + 2.0
                        };
                        let tr = if rec.sb_track_r > rec.sb_track_l + 60.0 {
                            rec.sb_track_r
                        } else {
                            track_r - 2.0
                        };
                        let view_ticks = ((track_r - hw) as f64) * rec.ref_zoom_scale * TICKS_PER_SEC;
                        pyr.sb_snap = SbSnap {
                            valid: true,
                            ref_start_tick: rec.ref_start_tick,
                            ref_view_ticks: view_ticks,
                            track_l: tl,
                            track_r: tr,
                            thumb_l: rec.sb_thumb_l,
                            thumb_r: rec.sb_thumb_r,
                            y_top: rec.sb_y_top,
                            y_bot: rec.sb_y_bot,
                        };
                        if !SB_DIAG_LOGGED.swap(true, Ordering::Relaxed) {
                            log_line(
                                "sb_diag",
                                &format!(
                                    "Captured native hscrollbar: track=({tl:.1}..{tr:.1}) thumb=({:.1}..{:.1}) y=({:.1}..{:.1})",
                                    rec.sb_thumb_l, rec.sb_thumb_r, rec.sb_y_top, rec.sb_y_bot
                                ),
                            );
                        }
                    }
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
                }
            });
        }

        // Present onto orig_target:
        // If SILENT_VSCROLL_POSE or SILENT_REPLAY_POSE is active, composite our GPU tiles at the smooth
        // animation pose so there is ZERO 1-frame flash of the pre-captured target frame!
        let silent_vpose = SILENT_VSCROLL_POSE.with(|p| *p.borrow());
        let silent_pose = SILENT_REPLAY_POSE.with(|p| *p.borrow());
        let identity = [1.0f32, 0.0, 0.0, 1.0, 0.0, 0.0];
        orig_begin(dc);
        if let Some(vpose) = silent_vpose {
            let mut drew_v = false;
            PYRAMID.with(|cell| {
                if let Some(pyr) = cell.borrow_mut().as_mut() {
                    if !pyr.vtiles.is_empty() {
                        draw_vscroll_layers(dc11, pyr, rec.view_w, rec.view_h, vpose);
                        drew_v = true;
                        SILENT_PRESENTED.with(|f| *f.borrow_mut() = true);
                    }
                }
            });
            if !drew_v && hr_close >= 0 {
                set_xform(dc11, &identity);
                draw_img(dc11, rec.cmd_list, null(), null(), 1, 0);
            }
        } else if let Some((pose_tick, pose_scale)) = silent_pose {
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
                // Because the tile was captured Playhead-free, draw the crisp live Playhead on top!
                if PLAYHEAD_HOOKS_READY.load(Ordering::Relaxed) {
                    let hw = rec.header_w.clamp(80.0, rec.view_w * 0.5);
                    let track_r = (rec.view_w - RIGHT_SB_W).max(hw + 32.0);
                    let track_b = (rec.view_h - BOT_SB_H).max(TOP_BAR_H + 32.0);
                    PYRAMID.with(|cell| {
                        if let Some(pyr) = cell.borrow_mut().as_mut() {
                            draw_live_playhead(
                                dc11,
                                pyr,
                                hw,
                                track_r,
                                track_b,
                                rec.ref_start_tick,
                                rec.ref_zoom_scale,
                                false,
                            );
                        }
                    });
                }
            }
        }
        hr_final = orig_end(dc, tag1, tag2);
        if hr_rec == -2003238891 || hr_final == -2003238891 {
            crate::mods::drawbot_accel::invalidate_drawbot_caches();
            crate::mods::d2d_bitmap_pool::invalidate_bitmap_pool();
            invalidate_pyramid();
            log_line("drawbot_display_list", "Recovered from D2DERR_WRONG_RESOURCE_DOMAIN (0x88990015) — invalidated D2D caches");
        }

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

                    // Install Live 144 FPS Playhead hooks (all 3 must match to enable Playhead-free tiles)
                    let mut ph_info = String::new();
                    let h1 = scan_region(text_base, text_len, SIG_ON_CURRENT_TIME_CHANGED).map(|a| {
                        install_inline_detour(
                            a,
                            PROLOGUE_ON_CURRENT_TIME_CHANGED,
                            hook_OnCurrentTimeChanged as *const c_void,
                            page.add(128),
                            &TRAMP_ON_CURRENT_TIME_CHANGED,
                        )
                    }).unwrap_or(false);
                    let h2 = scan_region(text_base, text_len, SIG_EDITLINE_DRAW_TAIL).map(|tail| {
                        let fn_addr = tail.sub(EDITLINE_DRAW_TAIL_OFF);
                        install_inline_detour(
                            fn_addr,
                            PROLOGUE_EDITLINE_DRAW,
                            hook_EditLineTimeIndicator_Draw as *const c_void,
                            page.add(256),
                            &TRAMP_EDITLINE_DRAW,
                        )
                    }).unwrap_or(false);
                    let h3 = scan_region(text_base, text_len, SIG_DRAW_PLAYHEAD_THUMB)
                        .map(|fn_addr| {
                            install_inline_detour(
                                fn_addr,
                                PROLOGUE_DRAW_PLAYHEAD_THUMB,
                                hook_DrawPlayheadThumb as *const c_void,
                                page.add(384),
                                &TRAMP_TIMEBAR_DRAW,
                            )
                        })
                        .unwrap_or(false);
                    if h1 && h2 && h3 {
                        PLAYHEAD_HOOKS_READY.store(true, Ordering::Release);
                        ph_info = " + Live 144 FPS Playhead Overlay (Playhead-Free Tiles)".to_string();
                    }

                    return Ok(format!(
                        "FillPath(+0x{rva:X}) -> 16-Tile ID2D1CommandList Pyramid + Zero-Flash Pre-Capture{ph_info}"
                    ));
                }
            }
            Err("FillPath AOB not found".to_string())
        }
    }
}
