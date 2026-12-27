#![allow(non_snake_case, dead_code)]

use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::win32::*;
use pmm_core::{log_line, Mod, ModContext};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub const TICKS_PER_SEC: f64 = 254_016_000_000.0;

// Unique AOB signatures verified against Adobe Premiere Pro 2027 `.text` (1 hit each in 647 MB).
const SIG_TRACK_CONTENT_DRAW: &str =
    "48 89 5C 24 08 48 89 74 24 10 55 57 41 54 41 56 41 57 48 8D 6C 24 C9 48 81 EC A0 00 00 00 4C 8B E2 4C 8B F1 45 33 FF 44 89 7D 77 E8 20 74 61 F6";
const PROLOGUE_TRACK_CONTENT_DRAW: usize = 18;

const SIG_CLIP_DRAW: &str =
    "48 8B C4 48 89 58 08 48 89 70 18 55 57 41 54 41 56 41 57 48 8D 68 A1 48 81 EC F0 00 00 00 C5 F8 29 70 C8 C5 F8 29 78 B8 C5 78 29 40 A8 C5 78 29";
const PROLOGUE_CLIP_DRAW: usize = 19;

const SIG_AUDIO_CLIP_DRAW: &str =
    "48 89 5C 24 08 48 89 6C 24 10 56 57 41 56 48 83 EC 50 48 8B EA 4C 8B F1 C7 84 24 80 00 00 00 00 00 00 00 E8 C8 9F 45 F6 48 8B C8 E8 10 A6 45 F6";
const PROLOGUE_AUDIO_CLIP_DRAW: usize = 18;

// dvaui::ui::UI_Node::DrawChild(node, drawbot) — 19B position-independent prologue (1 hit: +0x192BCBE0)
const SIG_UI_NODE_DRAW_CHILD: &str =
    "48 8B C4 48 89 58 18 48 89 70 20 55 57 41 54 41 56 41 57 48 8D 68 A1 48 81 EC C0 00 00 00 C5 F8 29 70 C8 48 8B 05 ?? ?? ?? ?? 48 33 C4 48 89 45 1F 48 8B F2 48 8B F9 48 8B 01 FF 90 08 02 00 00 84 C0 0F 85 15 02 00 00";
const PROLOGUE_UI_NODE_DRAW_CHILD: usize = 19;

type FnTrackContentDraw = unsafe extern "system" fn(*mut c_void, *mut c_void);
type FnClipDraw = unsafe extern "system" fn(*mut c_void, *mut c_void);
type FnAudioClipDraw = unsafe extern "system" fn(*mut c_void, *mut c_void);
type FnUiNodeDrawChild = unsafe extern "system" fn(*mut c_void, *mut c_void);
type FnUiGetBounds = unsafe extern "system" fn(*mut c_void, *mut [f32; 4]) -> *mut [f32; 4];

static ENABLED: AtomicBool = AtomicBool::new(false);
static TRAMP_TRACK_CONTENT_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_CLIP_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_AUDIO_CLIP_DRAW: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_UI_NODE_DRAW_CHILD: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

// Live TimelineView state updated from SetViewRange / SetZoomAroundPoint
static REF_START_TICK: AtomicI64 = AtomicI64::new(0);
static REF_ZOOM_SCALE_BITS: AtomicU64 = AtomicU64::new(0);
static REF_HEADER_W: AtomicU32 = AtomicU32::new(260);
static TIMELINE_PARENT_HWND: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static LOGGED_FIRST_CAPTURE: AtomicBool = AtomicBool::new(false);
static GPU_FRAMES_RENDERED: AtomicU64 = AtomicU64::new(0);

pub fn set_timeline_parent_hwnd(hwnd: HWND) {
    if !hwnd.is_null() {
        TIMELINE_PARENT_HWND.store(hwnd, Ordering::Release);
    }
}

const MAX_CLIP_NAME: usize = 48;

#[derive(Clone, Copy)]
pub struct ClipSnapshot {
    pub clip_ptr: usize,
    pub track_ptr: usize,
    pub start_tick: f64,
    pub end_tick: f64,
    pub local_y: f32,
    pub h: f32,
    pub rgba: [f32; 4],
    pub selected: bool,
    pub is_audio: bool,
    pub name_len: u8,
    pub name: [u8; MAX_CLIP_NAME], // Latin-1 encoded for fast GPU glyph atlas lookup
    pub wf_peaks: [u32; 8],        // 64 x 4-bit real audio waveform peak bins (0..15)
}

pub fn is_capturing_audio_clip() -> bool {
    ENABLED.load(Ordering::Relaxed)
        && IN_AUDIO.with(|a| *a.borrow())
        && ACTIVE_CLIP_IDX.with(|c| c.borrow().is_some())
}

/// Extracts 64 x 4-bit real waveform peak bins from Premiere's WaveformDraw OSImageBuffer
/// while AudioClipDraw::Draw is active!
pub unsafe fn capture_audio_waveform(w: u32, h: u32, stride: u32, pixel_data: *const u8) {
    if w < 8 || h < 8 || pixel_data.is_null() || (stride as usize) < (w as usize) * 4 {
        return;
    }
    let Some(idx) = ACTIVE_CLIP_IDX.with(|c| *c.borrow()) else {
        return;
    };
    if !IN_AUDIO.with(|a| *a.borrow()) {
        return;
    }

    // Background reference pixel at top-left (0, 0)
    let bg0 = *pixel_data as i32;
    let bg1 = *pixel_data.add(1) as i32;
    let bg2 = *pixel_data.add(2) as i32;
    let bg3 = *pixel_data.add(3) as i32;

    let mid_y = (h as f32) * 0.5;
    let inv_half = 1.0 / (mid_y.max(1.0));
    let mut packed = [0u32; 8];
    let mut any_signal = false;

    for bin in 0..64usize {
        let x = ((bin * (w as usize)) / 64).min((w as usize) - 1);
        let mut max_dist: f32 = 0.0;
        // Sample every row (or step 2 for very tall tracks)
        let step = if h > 96 { 2 } else { 1 };
        let mut y = 0usize;
        while y < h as usize {
            let p = pixel_data.add(y * stride as usize + x * 4);
            let d0 = (*p as i32 - bg0).abs();
            let d1 = (*p.add(1) as i32 - bg1).abs();
            let d2 = (*p.add(2) as i32 - bg2).abs();
            let d3 = (*p.add(3) as i32 - bg3).abs();
            if d0 + d1 + d2 + d3 > 36 {
                let dist = ((y as f32 + 0.5) - mid_y).abs() * inv_half;
                if dist > max_dist {
                    max_dist = dist;
                }
            }
            y += step;
        }
        let level = (max_dist.clamp(0.0, 1.0) * 15.0).round() as u32;
        if level > 0 {
            any_signal = true;
            packed[bin >> 3] |= (level & 0xF) << ((bin & 7) * 4);
        }
    }

    if any_signal {
        STAGING_CLIPS.with(|s| {
            let mut clips = s.borrow_mut();
            if let Some(cl) = clips.get_mut(idx) {
                cl.wf_peaks = packed;
            }
        });
    }
}

#[derive(Clone)]
struct TrackState {
    y: f32,
    h: f32,
    is_audio: bool,
    clips: HashMap<usize, ClipSnapshot>, // keyed by ClipDraw*!
}

#[derive(Clone, Default)]
struct SceneSnapshot {
    tracks: HashMap<usize, TrackState>, // keyed by TrackContentView*!
    va_divider_y: Option<f32>,
    ref_start_tick: i64,
    ref_zoom_scale: f64,
}

impl SceneSnapshot {
    fn total_clips(&self) -> usize {
        self.tracks.values().map(|t| t.clips.len()).sum()
    }
}

static SCENE: OnceLock<Mutex<SceneSnapshot>> = OnceLock::new();

struct StagedTrackUpdate {
    track_ptr: usize,
    track_y: f32,
    min_x: f32,
    max_x: f32,
    min_tick: f64,
    max_tick: f64,
    clip_ptrs: Vec<usize>,
}

thread_local! {
    static IN_PAINT_CAPTURE: RefCell<bool> = const { RefCell::new(false) };
    static ACTIVE_TRACK_PTR: RefCell<usize> = const { RefCell::new(0) };
    static IN_AUDIO: RefCell<bool> = const { RefCell::new(false) };
    static ACTIVE_CLIP_IDX: RefCell<Option<usize>> = const { RefCell::new(None) };
    static TRACK_ORIGIN: RefCell<(f32, f32)> = const { RefCell::new((0.0, 0.0)) };
    static STAGING_CLIPS: RefCell<Vec<ClipSnapshot>> = const { RefCell::new(Vec::new()) };
    static STAGING_TRACKS: RefCell<Vec<StagedTrackUpdate>> = const { RefCell::new(Vec::new()) };
}

/// Called from `text_layout_cache::hook_CreateTextLayout` when Premiere draws text.
/// If we are inside `ClipDraw::Draw`, captures the clip's real display name!
pub fn capture_clip_name(utf16: &[u16]) {
    if utf16.is_empty() || !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Some(idx) = ACTIVE_CLIP_IDX.with(|c| *c.borrow()) else {
        return;
    };
    // Skip tiny 1-2 char icon badges ("fx", "V", "A") if we already have or expect a real clip name
    if utf16.len() <= 2 && (utf16 == [b'f' as u16, b'x' as u16] || utf16 == [b'V' as u16] || utf16 == [b'A' as u16]) {
        return;
    }
    STAGING_CLIPS.with(|s| {
        let mut clips = s.borrow_mut();
        if let Some(cl) = clips.get_mut(idx) {
            // Keep the longest text drawn inside this ClipDraw (the actual clip title)
            if utf16.len() > cl.name_len as usize {
                let n = utf16.len().min(MAX_CLIP_NAME);
                for (i, &ch) in utf16[..n].iter().enumerate() {
                    cl.name[i] = if ch <= 255 { ch as u8 } else { b'?' };
                }
                cl.name_len = n as u8;
            }
        }
    });
}

pub fn on_begin_paint() {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    IN_PAINT_CAPTURE.with(|c| *c.borrow_mut() = true);
    TRACK_ORIGIN.with(|o| *o.borrow_mut() = (0.0, 0.0));
    STAGING_CLIPS.with(|s| s.borrow_mut().clear());
    STAGING_TRACKS.with(|t| t.borrow_mut().clear());
}

pub fn on_end_paint(hwnd: HWND) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let was = IN_PAINT_CAPTURE.with(|c| {
        let prev = *c.borrow();
        *c.borrow_mut() = false;
        prev
    });
    if !was {
        return;
    }

    let st = REF_START_TICK.load(Ordering::Relaxed);
    let sc = f64::from_bits(REF_ZOOM_SCALE_BITS.load(Ordering::Relaxed));
    if !(sc > 0.0 && sc.is_finite()) {
        return;
    }

    let mut updated_any = false;
    STAGING_CLIPS.with(|s| {
        STAGING_TRACKS.with(|t| {
            let staged_clips = s.borrow();
            let staged_tracks = t.borrow();
            if staged_clips.is_empty() && staged_tracks.is_empty() {
                return;
            }
            if !hwnd.is_null() && !staged_clips.is_empty() {
                TIMELINE_PARENT_HWND.store(hwnd, Ordering::Release);
            }

            let lock = SCENE.get_or_init(|| Mutex::new(SceneSnapshot::default()));
            if let Ok(mut g) = lock.try_lock() {
                let ticks_per_px = sc * TICKS_PER_SEC;
                let match_tol = (ticks_per_px * 1.5).max(500.0);

                // 1. Update exact Y positions of every TrackContentView* that painted with a valid root transform
                //    (Vertical scroll updates track.y in-place — ZERO vertical ghosts, and guard > 10.0 prevents partial-paint y=0 teleport!)
                for tr in staged_tracks.iter() {
                    if tr.track_y > 10.0 {
                        let entry = g.tracks.entry(tr.track_ptr).or_insert_with(|| TrackState {
                            y: tr.track_y,
                            h: 24.0,
                            is_audio: false,
                            clips: HashMap::new(),
                        });
                        entry.y = tr.track_y;
                    }
                }

                // 2. Upsert every painted ClipDraw* in-place, preserving its captured name & waveform!
                //    Never blindly prune clips on partial repaints (which previously wiped clips between dirty rects).
                for cl in staged_clips.iter() {
                    if let Some(track) = g.tracks.get_mut(&cl.track_ptr) {
                        track.h = cl.h;
                        track.is_audio = cl.is_audio;
                        let has_new_wf = cl.wf_peaks.iter().any(|&v| v != 0);

                        // First try exact ClipDraw* pointer match; if Premiere reallocated ClipDraw*, match by exact tick span
                        let matched_key = if track.clips.contains_key(&cl.clip_ptr) {
                            Some(cl.clip_ptr)
                        } else {
                            track
                                .clips
                                .iter()
                                .find(|(_, ex)| {
                                    (ex.start_tick - cl.start_tick).abs() <= match_tol
                                        && (ex.end_tick - cl.end_tick).abs() <= match_tol
                                })
                                .map(|(&k, _)| k)
                        };

                        if let Some(key) = matched_key {
                            if let Some(existing) = track.clips.get_mut(&key) {
                                existing.start_tick = cl.start_tick;
                                existing.end_tick = cl.end_tick;
                                existing.local_y = cl.local_y;
                                existing.h = cl.h;
                                existing.rgba = cl.rgba;
                                existing.selected = cl.selected;
                                existing.is_audio = cl.is_audio;
                                if cl.name_len > 0 {
                                    existing.name_len = cl.name_len;
                                    existing.name = cl.name;
                                }
                                if has_new_wf {
                                    existing.wf_peaks = cl.wf_peaks;
                                }
                            }
                        } else if track.clips.len() < 2048 {
                            track.clips.insert(cl.clip_ptr, *cl);
                        }
                    }
                }

                // Recompute Video/Audio center divider
                let mut max_video_bottom: Option<f32> = None;
                let mut min_audio_top: Option<f32> = None;
                for track in g.tracks.values() {
                    if track.clips.is_empty() {
                        continue;
                    }
                    if track.is_audio {
                        min_audio_top = Some(min_audio_top.map_or(track.y, |m| m.min(track.y)));
                    } else {
                        let bot = track.y + track.h;
                        max_video_bottom = Some(max_video_bottom.map_or(bot, |m| m.max(bot)));
                    }
                }
                g.va_divider_y = match (max_video_bottom, min_audio_top) {
                    (Some(vb), Some(at)) if at >= vb - 4.0 => Some((vb + at) * 0.5),
                    (_, Some(at)) => Some(at - 2.0),
                    _ => None,
                };
                g.ref_start_tick = st;
                g.ref_zoom_scale = sc;
                updated_any = g.total_clips() > 0;

                if updated_any && !LOGGED_FIRST_CAPTURE.swap(true, Ordering::AcqRel) {
                    let tot = g.total_clips();
                    let named = g.tracks.values().flat_map(|t| t.clips.values()).filter(|c| c.name_len > 0).count();
                    let wfs = g.tracks.values().flat_map(|t| t.clips.values()).filter(|c| c.wf_peaks.iter().any(|&v| v != 0)).count();
                    log_line(
                        "gpu_timeline",
                        &format!(
                            "pointer-keyed sequence_reader captured {tot} clips ({named} named, {wfs} waveforms) across {} tracks",
                            g.tracks.len()
                        ),
                    );
                }
            }
        });
    });

    // Always-On Mode: re-present GPU timeline immediately on updates (clicks, drags, selection, edits)!
    if updated_any {
        let parent = TIMELINE_PARENT_HWND.load(Ordering::Acquire);
        if !parent.is_null() {
            unsafe {
                render_gpu_frame(parent, st as f64, sc);
            }
        }
    }
}

/// Tracks exact cumulative (dx, dy) of every UI_Node in the dvaui draw tree using UI_GetBounds (+0x48).
unsafe extern "system" fn hook_UiNodeDrawChild(node: *mut c_void, drawbot: *mut c_void) {
    let tramp: FnUiNodeDrawChild =
        std::mem::transmute(TRAMP_UI_NODE_DRAW_CHILD.load(Ordering::Acquire));

    if !node.is_null() && IN_PAINT_CAPTURE.with(|c| *c.borrow()) {
        let vtbl = *(node as *const *const *const c_void);
        let get_bounds: FnUiGetBounds = std::mem::transmute(*vtbl.add(9)); // +0x48
        let mut rect = [0.0f32; 4];
        get_bounds(node, &mut rect);
        let dx = if rect[0].is_finite() { rect[0] } else { 0.0 };
        let dy = if rect[1].is_finite() { rect[1] } else { 0.0 };

        let prev = TRACK_ORIGIN.with(|o| {
            let p = *o.borrow();
            *o.borrow_mut() = (p.0 + dx, p.1 + dy);
            p
        });
        tramp(node, drawbot);
        TRACK_ORIGIN.with(|o| *o.borrow_mut() = prev);
        return;
    }

    tramp(node, drawbot);
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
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

unsafe extern "system" fn hook_TrackContentDraw(this: *mut c_void, drawbot: *mut c_void) {
    let tramp: FnTrackContentDraw =
        std::mem::transmute(TRAMP_TRACK_CONTENT_DRAW.load(Ordering::Acquire));

    let tptr = this as usize;
    let (_dx, track_y) = TRACK_ORIGIN.with(|o| *o.borrow());

    let prev_track = ACTIVE_TRACK_PTR.with(|c| {
        let p = *c.borrow();
        *c.borrow_mut() = tptr;
        p
    });

    if tptr != 0 && IN_PAINT_CAPTURE.with(|c| *c.borrow()) {
        STAGING_TRACKS.with(|t| {
            let mut v = t.borrow_mut();
            if !v.iter().any(|e| e.track_ptr == tptr) {
                v.push(StagedTrackUpdate {
                    track_ptr: tptr,
                    track_y,
                    min_x: f32::MAX,
                    max_x: f32::MIN,
                    min_tick: f64::MAX,
                    max_tick: f64::MIN,
                    clip_ptrs: Vec::new(),
                });
            }
        });
    }

    tramp(this, drawbot);

    ACTIVE_TRACK_PTR.with(|c| *c.borrow_mut() = prev_track);
}

unsafe extern "system" fn hook_AudioClipDraw(this: *mut c_void, drawbot: *mut c_void) {
    let tramp: FnAudioClipDraw = std::mem::transmute(TRAMP_AUDIO_CLIP_DRAW.load(Ordering::Acquire));
    let prev = IN_AUDIO.with(|a| {
        let p = *a.borrow();
        *a.borrow_mut() = true;
        p
    });
    tramp(this, drawbot);
    IN_AUDIO.with(|a| *a.borrow_mut() = prev);
}

unsafe extern "system" fn hook_ClipDraw(this: *mut c_void, drawbot: *mut c_void) {
    let tramp: FnClipDraw = std::mem::transmute(TRAMP_CLIP_DRAW.load(Ordering::Acquire));

    let mut pushed_idx: Option<usize> = None;
    let tptr = ACTIVE_TRACK_PTR.with(|c| *c.borrow());

    if !this.is_null() && tptr != 0 {
        let scale = f64::from_bits(REF_ZOOM_SCALE_BITS.load(Ordering::Relaxed));
        if scale > 0.0 && scale.is_finite() {
            let base = this as *const u8;
            let x = *(base.add(0x08) as *const f32);
            let local_y = *(base.add(0x0C) as *const f32);
            let w = *(base.add(0x10) as *const f32);
            let h = *(base.add(0x14) as *const f32);
            let selected = *(base.add(0x31)) != 0;
            let r = *(base.add(0x29C) as *const f32);
            let g = *(base.add(0x2A0) as *const f32);
            let b = *(base.add(0x2A4) as *const f32);
            let a = *(base.add(0x2A8) as *const f32);

            if w.is_finite() && h.is_finite() && w > 0.2 && h > 4.0 && h < 800.0 {
                let ticks_per_px = scale * TICKS_PER_SEC;
                let ref_start = REF_START_TICK.load(Ordering::Relaxed) as f64;
                let start_tick = ref_start + (x as f64) * ticks_per_px;
                let end_tick = start_tick + (w as f64) * ticks_per_px;
                let is_audio = IN_AUDIO.with(|a| *a.borrow());
                let cptr = this as usize;

                let rgba = if a > 0.01 && r.is_finite() && g.is_finite() && b.is_finite() {
                    [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0), a.clamp(0.0, 1.0)]
                } else if is_audio {
                    [0.24, 0.56, 0.45, 1.0]
                } else {
                    [0.44, 0.50, 0.78, 1.0]
                };

                STAGING_TRACKS.with(|t| {
                    if let Some(tr) = t.borrow_mut().iter_mut().find(|e| e.track_ptr == tptr) {
                        tr.min_x = tr.min_x.min(x);
                        tr.max_x = tr.max_x.max(x + w);
                        tr.min_tick = tr.min_tick.min(start_tick);
                        tr.max_tick = tr.max_tick.max(end_tick);
                        tr.clip_ptrs.push(cptr);
                    }
                });

                STAGING_CLIPS.with(|s| {
                    let mut v = s.borrow_mut();
                    if v.len() < 4096 {
                        let idx = v.len();
                        v.push(ClipSnapshot {
                            clip_ptr: cptr,
                            track_ptr: tptr,
                            start_tick,
                            end_tick,
                            local_y,
                            h,
                            rgba,
                            selected,
                            is_audio,
                            name_len: 0,
                            name: [0u8; MAX_CLIP_NAME],
                            wf_peaks: [0u32; 8],
                        });
                        pushed_idx = Some(idx);
                    }
                });
            }
        }
    }

    let prev_clip = ACTIVE_CLIP_IDX.with(|c| {
        let p = *c.borrow();
        if pushed_idx.is_some() {
            *c.borrow_mut() = pushed_idx;
        }
        p
    });

    tramp(this, drawbot);

    ACTIVE_CLIP_IDX.with(|c| *c.borrow_mut() = prev_clip);
}

// ==================== Direct3D 11 + DXGI Flip-Model + GPU Font Atlas ====================

const MAX_INSTANCES: usize = 8192;
const MAX_GLYPHS: usize = 16384;
const ATLAS_SIZE: u32 = 256;

#[repr(C)]
#[derive(Copy, Clone)]
struct GpuRect {
    rect: [f32; 4],         // x, y, w, h (pixels)
    color: [f32; 4],        // r, g, b, a
    border_color: [f32; 4], // r, g, b, a
    params: [f32; 4],       // corner_radius, header_h, kind (0=flat, 1=video, 2=audio), selected
    wf_lo: [u32; 4],        // 32 x 4-bit waveform peaks (bins 0..31)
    wf_hi: [u32; 4],        // 32 x 4-bit waveform peaks (bins 32..63)
}

#[repr(C)]
#[derive(Copy, Clone)]
struct GpuGlyph {
    rect: [f32; 4],  // x, y, w, h (pixels)
    uv: [f32; 4],    // u0, v0, u1, v1
    color: [f32; 4], // r, g, b, clip_max_x (packed in .w!)
}

#[repr(C)]
#[derive(Copy, Clone)]
struct FrameCB {
    viewport_size: [f32; 2],
    _pad: [f32; 2],
}

#[derive(Copy, Clone, Default)]
struct GlyphMetrics {
    u0: f32,
    v0: f32,
    u1: f32,
    v1: f32,
    w: f32,
    h: f32,
    advance: f32,
}

const HLSL_SHADER: &str = r#"
cbuffer FrameCB : register(b0) {
    float2 viewportSize;
    float2 _pad;
};

struct GpuRect {
    float4 rect;
    float4 color;
    float4 borderColor;
    float4 params; // x=radius, y=headerH, z=kind, w=selected
    uint4 wfLo;
    uint4 wfHi;
};

StructuredBuffer<GpuRect> rects : register(t0);

struct VSOut {
    float4 pos : SV_Position;
    float2 localPos : TEXCOORD0;
    float2 size : TEXCOORD1;
    float4 color : COLOR0;
    float4 borderColor : COLOR1;
    float4 params : TEXCOORD2;
    nointerpolation uint4 wfLo : TEXCOORD3;
    nointerpolation uint4 wfHi : TEXCOORD4;
};

VSOut VSMain(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    static const float2 corners[6] = {
        float2(0, 0), float2(1, 0), float2(0, 1),
        float2(1, 0), float2(1, 1), float2(0, 1)
    };
    GpuRect r = rects[iid];
    float2 c = corners[vid];
    float2 px = r.rect.xy + c * r.rect.zw;
    float2 ndc = float2((px.x / viewportSize.x) * 2.0 - 1.0, 1.0 - (px.y / viewportSize.y) * 2.0);
    VSOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    o.localPos = c * r.rect.zw;
    o.size = r.rect.zw;
    o.color = r.color;
    o.borderColor = r.borderColor;
    o.params = r.params;
    o.wfLo = r.wfLo;
    o.wfHi = r.wfHi;
    return o;
}

float sampleWaveform(uint4 lo, uint4 hi, float u) {
    uint bin = min((uint)(saturate(u) * 64.0), 63u);
    uint wordIdx = bin >> 3;
    uint nibShift = (bin & 7u) * 4u;
    uint word = 0u;
    if (wordIdx == 0u) word = lo.x;
    else if (wordIdx == 1u) word = lo.y;
    else if (wordIdx == 2u) word = lo.z;
    else if (wordIdx == 3u) word = lo.w;
    else if (wordIdx == 4u) word = hi.x;
    else if (wordIdx == 5u) word = hi.y;
    else if (wordIdx == 6u) word = hi.z;
    else word = hi.w;
    return (float)((word >> nibShift) & 15u) / 15.0;
}

float sdRoundedBox(float2 p, float2 b, float r) {
    float2 q = abs(p) - b + r;
    return min(max(q.x, q.y), 0.0) + length(max(q, 0.0)) - r;
}

float4 PSMain(VSOut i) : SV_Target {
    float kind = i.params.z;
    if (kind < 0.5) {
        return i.color;
    }

    float radius = min(i.params.x, min(i.size.x, i.size.y) * 0.45);
    float2 halfSize = i.size * 0.5;
    float d = sdRoundedBox(i.localPos - halfSize, halfSize, radius);
    float alpha = saturate(0.5 - d);
    if (alpha <= 0.001) discard;

    float4 col = i.color;

    // Premiere Pro 2027 clip header strip at top of clip
    float headerH = i.params.y;
    if (i.size.y > headerH + 6.0 && i.localPos.y < headerH) {
        col.rgb = lerp(col.rgb, col.rgb * 1.16 + 0.03, 0.50);
    } else if (i.size.y > headerH + 6.0 && abs(i.localPos.y - headerH) < 0.6) {
        col.rgb *= 0.80;
    }

    // Real GPU Audio Waveform (kind == 2)
    if (kind > 1.5 && i.size.y > 16.0) {
        float bodyTop = (i.size.y > headerH + 6.0) ? headerH : 0.0;
        float bodyH = max(i.size.y - bodyTop, 4.0);
        float bodyMid = bodyTop + bodyH * 0.5;
        uint hasWf = (i.wfLo.x | i.wfLo.y | i.wfLo.z | i.wfLo.w | i.wfHi.x | i.wfHi.y | i.wfHi.z | i.wfHi.w);
        if (hasWf != 0u && i.localPos.y >= bodyTop) {
            float amp = sampleWaveform(i.wfLo, i.wfHi, i.localPos.x / max(i.size.x, 1.0));
            float dist = abs(i.localPos.y - bodyMid) / (bodyH * 0.48);
            if (dist <= amp) {
                float luma = dot(col.rgb, float3(0.299, 0.587, 0.114));
                float3 wfInk = (luma > 0.45) ? float3(0.05, 0.12, 0.10) : float3(0.75, 0.90, 0.86);
                col.rgb = lerp(col.rgb, wfInk, 0.68);
            }
        }
        if (abs(i.localPos.y - bodyMid) < 0.55) {
            col.rgb = lerp(col.rgb, float3(0.08, 0.16, 0.14), 0.35);
        }
    }

    // Crisp border (bright white when selected)
    float borderW = i.params.w > 0.5 ? 1.5 : 1.0;
    float borderMask = saturate(1.0 - (0.5 - (d + borderW)));
    col.rgb = lerp(col.rgb, i.borderColor.rgb, borderMask * i.borderColor.a);

    return float4(col.rgb, col.a * alpha);
}

// -------- Text Pass (GPU Font Glyph Atlas) --------
struct GpuGlyph {
    float4 rect;  // x, y, w, h
    float4 uv;    // u0, v0, u1, v1
    float4 color; // rgb, w = clipMaxX
};

StructuredBuffer<GpuGlyph> glyphs : register(t1);
Texture2D<float> fontAtlas : register(t2);
SamplerState fontSamp : register(s0);

struct TextVSOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
    float2 screenPx : TEXCOORD1;
    float4 color : COLOR0;
};

TextVSOut VSMainText(uint vid : SV_VertexID, uint iid : SV_InstanceID) {
    static const float2 corners[6] = {
        float2(0, 0), float2(1, 0), float2(0, 1),
        float2(1, 0), float2(1, 1), float2(0, 1)
    };
    GpuGlyph g = glyphs[iid];
    float2 c = corners[vid];
    float2 px = g.rect.xy + c * g.rect.zw;
    float2 ndc = float2((px.x / viewportSize.x) * 2.0 - 1.0, 1.0 - (px.y / viewportSize.y) * 2.0);
    TextVSOut o;
    o.pos = float4(ndc, 0.0, 1.0);
    o.uv = lerp(g.uv.xy, g.uv.zw, c);
    o.screenPx = px;
    o.color = g.color;
    return o;
}

float4 PSMainText(TextVSOut i) : SV_Target {
    if (i.screenPx.x > i.color.w) discard;
    float a = fontAtlas.Sample(fontSamp, i.uv);
    if (a < 0.02) discard;
    return float4(i.color.rgb, a);
}
"#;

#[repr(C)]
struct Guid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

const IID_ID3D11_TEXTURE2D: Guid = Guid {
    d1: 0x6f15_aaf2,
    d2: 0xd208,
    d3: 0x4e89,
    d4: [0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c],
};

#[repr(C)]
struct DxgiRational {
    num: u32,
    den: u32,
}

#[repr(C)]
struct DxgiModeDesc {
    width: u32,
    height: u32,
    refresh_rate: DxgiRational,
    format: u32,
    scanline_ordering: u32,
    scaling: u32,
}

#[repr(C)]
struct DxgiSampleDesc {
    count: u32,
    quality: u32,
}

#[repr(C)]
struct DxgiSwapChainDesc {
    buffer_desc: DxgiModeDesc,
    sample_desc: DxgiSampleDesc,
    buffer_usage: u32,
    buffer_count: u32,
    output_window: HWND,
    windowed: BOOL,
    swap_effect: u32,
    flags: u32,
}

#[repr(C)]
struct D3D11BufferDesc {
    byte_width: u32,
    usage: u32,
    bind_flags: u32,
    cpu_access_flags: u32,
    misc_flags: u32,
    structure_byte_stride: u32,
}

#[repr(C)]
struct D3D11Texture2DDesc {
    width: u32,
    height: u32,
    mip_levels: u32,
    array_size: u32,
    format: u32,
    sample_desc: DxgiSampleDesc,
    usage: u32,
    bind_flags: u32,
    cpu_access_flags: u32,
    misc_flags: u32,
}

#[repr(C)]
struct D3D11SubresourceData {
    p_sys_mem: *const c_void,
    sys_mem_pitch: u32,
    sys_mem_slice_pitch: u32,
}

#[repr(C)]
struct D3D11MappedSubresource {
    p_data: *mut c_void,
    row_pitch: u32,
    depth_pitch: u32,
}

#[repr(C)]
struct D3D11Viewport {
    top_left_x: f32,
    top_left_y: f32,
    width: f32,
    height: f32,
    min_depth: f32,
    max_depth: f32,
}

#[repr(C)]
struct D3D11RenderTargetBlendDesc {
    blend_enable: BOOL,
    src_blend: u32,
    dest_blend: u32,
    blend_op: u32,
    src_blend_alpha: u32,
    dest_blend_alpha: u32,
    blend_op_alpha: u32,
    render_target_write_mask: u8,
}

#[repr(C)]
struct D3D11BlendDesc {
    alpha_to_coverage_enable: BOOL,
    independent_blend_enable: BOOL,
    render_target: [D3D11RenderTargetBlendDesc; 8],
}

#[repr(C)]
struct D3D11SrvBuffer {
    first_element: u32,
    num_elements: u32,
}

#[repr(C)]
struct D3D11ShaderResourceViewDesc {
    format: u32,
    view_dimension: u32,
    buffer: D3D11SrvBuffer,
    _pad: [u32; 2],
}

#[repr(C)]
struct D3D11SamplerDesc {
    filter: u32,
    address_u: u32,
    address_v: u32,
    address_w: u32,
    mip_lod_bias: f32,
    max_anisotropy: u32,
    comparison_func: u32,
    border_color: [f32; 4],
    min_lod: f32,
    max_lod: f32,
}

type FnD3D11CreateDeviceAndSwapChain = unsafe extern "system" fn(
    *mut c_void,
    u32,
    HMODULE,
    u32,
    *const u32,
    u32,
    u32,
    *const DxgiSwapChainDesc,
    *mut *mut c_void,
    *mut *mut c_void,
    *mut u32,
    *mut *mut c_void,
) -> i32;

type FnD3DCompile = unsafe extern "system" fn(
    *const u8,
    usize,
    *const u8,
    *const c_void,
    *const c_void,
    *const u8,
    *const u8,
    u32,
    u32,
    *mut *mut c_void,
    *mut *mut c_void,
) -> i32;

#[inline]
unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        let vtbl = *(obj as *const *const *const c_void);
        let f: unsafe extern "system" fn(*mut c_void) -> u32 = std::mem::transmute(*vtbl.add(2));
        f(obj);
    }
}

#[inline]
unsafe fn blob_slice<'a>(blob: *mut c_void) -> &'a [u8] {
    let vtbl = *(blob as *const *const *const c_void);
    let get_ptr: unsafe extern "system" fn(*mut c_void) -> *const u8 =
        std::mem::transmute(*vtbl.add(3));
    let get_sz: unsafe extern "system" fn(*mut c_void) -> usize =
        std::mem::transmute(*vtbl.add(4));
    std::slice::from_raw_parts(get_ptr(blob), get_sz(blob))
}

/// Rasterizes a crisp 256x256 R8_UNORM glyph atlas for ASCII + Latin-1 using Windows GDI Segoe UI.
unsafe fn build_gdi_font_atlas() -> (Vec<u8>, [GlyphMetrics; 256]) {
    let mut metrics = [GlyphMetrics::default(); 256];
    let mut alpha = vec![0u8; (ATLAS_SIZE * ATLAS_SIZE) as usize];

    let hdc = CreateCompatibleDC(null_mut());
    if hdc.is_null() {
        return (alpha, metrics);
    }

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as DWORD,
            biWidth: ATLAS_SIZE as LONG,
            biHeight: -(ATLAS_SIZE as LONG), // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: 0, // BI_RGB
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [0],
    };

    let mut bits: *mut c_void = null_mut();
    let hbmp = CreateDIBSection(hdc, &bmi, 0, &mut bits, null_mut(), 0);
    if hbmp.is_null() || bits.is_null() {
        DeleteDC(hdc);
        return (alpha, metrics);
    }

    let old_bmp = SelectObject(hdc, hbmp);
    let font_name = wide("Segoe UI");
    // -13px (~10pt) ANTIALIASED_QUALITY (4), FW_NORMAL (400)
    let hfont = CreateFontW(
        -13,
        0,
        0,
        0,
        400,
        0,
        0,
        0,
        1, // DEFAULT_CHARSET
        0,
        0,
        4, // ANTIALIASED_QUALITY
        0,
        font_name.as_ptr(),
    );
    let old_font = if !hfont.is_null() {
        SelectObject(hdc, hfont)
    } else {
        null_mut()
    };

    std::ptr::write_bytes(bits as *mut u8, 0, (ATLAS_SIZE * ATLAS_SIZE * 4) as usize);
    SetBkMode(hdc, 1); // TRANSPARENT
    SetTextColor(hdc, 0x00FF_FFFF); // white text on black background

    let mut cx: i32 = 2;
    let mut cy: i32 = 2;
    let cell_h: i32 = 16;

    for code in 32u16..=255u16 {
        if code > 126 && code < 192 {
            continue;
        }
        let ch = [code];
        let mut sz = SIZE::default();
        GetTextExtentPoint32W(hdc, ch.as_ptr(), 1, &mut sz);
        let cw = sz.cx.clamp(2, 20);
        let ch_px = sz.cy.clamp(8, cell_h);

        if cx + cw + 2 >= ATLAS_SIZE as i32 {
            cx = 2;
            cy += cell_h + 2;
            if cy + cell_h >= ATLAS_SIZE as i32 {
                break;
            }
        }

        TextOutW(hdc, cx, cy, ch.as_ptr(), 1);
        let inv = 1.0 / (ATLAS_SIZE as f32);
        metrics[code as usize] = GlyphMetrics {
            u0: cx as f32 * inv,
            v0: cy as f32 * inv,
            u1: (cx + cw) as f32 * inv,
            v1: (cy + ch_px) as f32 * inv,
            w: cw as f32,
            h: ch_px as f32,
            advance: cw as f32,
        };
        cx += cw + 2;
    }

    GdiFlush();
    let src = std::slice::from_raw_parts(bits as *const u8, (ATLAS_SIZE * ATLAS_SIZE * 4) as usize);
    for i in 0..(ATLAS_SIZE * ATLAS_SIZE) as usize {
        // Use green channel (grayscale antialiased alpha)
        alpha[i] = src[i * 4 + 1];
    }

    if !old_font.is_null() {
        SelectObject(hdc, old_font);
    }
    if !hfont.is_null() {
        DeleteObject(hfont);
    }
    SelectObject(hdc, old_bmp);
    DeleteObject(hbmp);
    DeleteDC(hdc);

    (alpha, metrics)
}

unsafe extern "system" fn overlay_wndproc(
    hwnd: HWND,
    msg: UINT,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    if msg == 0x0084 {
        return -1; // HTTRANSPARENT
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

struct GpuRenderer {
    parent_hwnd: HWND,
    overlay_hwnd: HWND,
    width: i32,
    height: i32,
    visible: bool,
    device: *mut c_void,
    ctx: *mut c_void,
    swapchain: *mut c_void,
    rtv: *mut c_void,
    vs: *mut c_void,
    ps: *mut c_void,
    vs_text: *mut c_void,
    ps_text: *mut c_void,
    cb_frame: *mut c_void,
    inst_buf: *mut c_void,
    inst_srv: *mut c_void,
    glyph_buf: *mut c_void,
    glyph_srv: *mut c_void,
    font_tex: *mut c_void,
    font_srv: *mut c_void,
    font_sampler: *mut c_void,
    blend_state: *mut c_void,
    glyph_metrics: [GlyphMetrics; 256],
    instances: Vec<GpuRect>,
    glyphs: Vec<GpuGlyph>,
}

impl GpuRenderer {
    unsafe fn create(parent: HWND, x: i32, y: i32, w: i32, h: i32) -> Option<Self> {
        static CLASS_REG: AtomicBool = AtomicBool::new(false);
        let cls_name = wide("PMM_GpuTimelineOverlay");
        let hinst = GetModuleHandleW(null());
        if !CLASS_REG.swap(true, Ordering::AcqRel) {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
                style: 0,
                lpfnWndProc: overlay_wndproc as *const c_void,
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: cls_name.as_ptr(),
                hIconSm: null_mut(),
            };
            RegisterClassExW(&wc);
        }

        let hwnd = CreateWindowExW(
            WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
            cls_name.as_ptr(),
            wide("").as_ptr(),
            WS_CHILD | WS_CLIPSIBLINGS,
            x,
            y,
            w.max(64),
            h.max(64),
            parent,
            null_mut(),
            hinst,
            null_mut(),
        );
        if hwnd.is_null() {
            return None;
        }

        let h_d3d = LoadLibraryW(wide("d3d11.dll").as_ptr());
        let h_comp = LoadLibraryW(wide("d3dcompiler_47.dll").as_ptr());
        if h_d3d.is_null() || h_comp.is_null() {
            DestroyWindow(hwnd);
            return None;
        }
        let create_fn: FnD3D11CreateDeviceAndSwapChain = std::mem::transmute(GetProcAddress(
            h_d3d,
            b"D3D11CreateDeviceAndSwapChain\0".as_ptr(),
        ));
        let compile_fn: FnD3DCompile =
            std::mem::transmute(GetProcAddress(h_comp, b"D3DCompile\0".as_ptr()));

        let sc_desc = DxgiSwapChainDesc {
            buffer_desc: DxgiModeDesc {
                width: w.max(64) as u32,
                height: h.max(64) as u32,
                refresh_rate: DxgiRational { num: 0, den: 1 },
                format: 87, // DXGI_FORMAT_B8G8R8A8_UNORM
                scanline_ordering: 0,
                scaling: 0,
            },
            sample_desc: DxgiSampleDesc { count: 1, quality: 0 },
            buffer_usage: 0x20,
            buffer_count: 2,
            output_window: hwnd,
            windowed: 1,
            swap_effect: 4, // FLIP_DISCARD
            flags: 0,
        };

        let fl = 0xB000u32;
        let mut swapchain: *mut c_void = null_mut();
        let mut device: *mut c_void = null_mut();
        let mut ctx: *mut c_void = null_mut();
        let mut out_fl: u32 = 0;

        let hr = create_fn(
            null_mut(),
            1,
            null_mut(),
            0,
            &fl,
            1,
            7,
            &sc_desc,
            &mut swapchain,
            &mut device,
            &mut out_fl,
            &mut ctx,
        );
        if hr < 0 || device.is_null() || swapchain.is_null() {
            DestroyWindow(hwnd);
            return None;
        }

        let compile = |entry: &[u8], target: &[u8]| -> *mut c_void {
            let mut blob: *mut c_void = null_mut();
            let mut err: *mut c_void = null_mut();
            let hr = compile_fn(
                HLSL_SHADER.as_ptr(),
                HLSL_SHADER.len(),
                null(),
                null(),
                null(),
                entry.as_ptr(),
                target.as_ptr(),
                0,
                0,
                &mut blob,
                &mut err,
            );
            if !err.is_null() {
                com_release(err);
            }
            if hr < 0 {
                com_release(blob);
                null_mut()
            } else {
                blob
            }
        };

        let vs_blob = compile(b"VSMain\0", b"vs_5_0\0");
        let ps_blob = compile(b"PSMain\0", b"ps_5_0\0");
        let vst_blob = compile(b"VSMainText\0", b"vs_5_0\0");
        let pst_blob = compile(b"PSMainText\0", b"ps_5_0\0");
        if vs_blob.is_null() || ps_blob.is_null() || vst_blob.is_null() || pst_blob.is_null() {
            com_release(vs_blob);
            com_release(ps_blob);
            com_release(vst_blob);
            com_release(pst_blob);
            com_release(ctx);
            com_release(device);
            com_release(swapchain);
            DestroyWindow(hwnd);
            log_line("gpu_timeline", "HLSL compilation failed (rect/text shaders)");
            return None;
        }

        let dev_vtbl = *(device as *const *const *const c_void);
        let create_buf: unsafe extern "system" fn(*mut c_void, *const D3D11BufferDesc, *const c_void, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(3));
        let create_tex2d: unsafe extern "system" fn(*mut c_void, *const D3D11Texture2DDesc, *const D3D11SubresourceData, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(5));
        let create_srv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const D3D11ShaderResourceViewDesc, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(7));
        let create_srv_null: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(7));
        let create_vs: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(12));
        let create_ps: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(15));
        let create_blend: unsafe extern "system" fn(*mut c_void, *const D3D11BlendDesc, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(20));
        let create_sampler: unsafe extern "system" fn(*mut c_void, *const D3D11SamplerDesc, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(23));

        let mut vs: *mut c_void = null_mut();
        let mut ps: *mut c_void = null_mut();
        let mut vs_text: *mut c_void = null_mut();
        let mut ps_text: *mut c_void = null_mut();
        let b1 = blob_slice(vs_blob);
        let b2 = blob_slice(ps_blob);
        let b3 = blob_slice(vst_blob);
        let b4 = blob_slice(pst_blob);
        create_vs(device, b1.as_ptr(), b1.len(), null_mut(), &mut vs);
        create_ps(device, b2.as_ptr(), b2.len(), null_mut(), &mut ps);
        create_vs(device, b3.as_ptr(), b3.len(), null_mut(), &mut vs_text);
        create_ps(device, b4.as_ptr(), b4.len(), null_mut(), &mut ps_text);
        com_release(vs_blob);
        com_release(ps_blob);
        com_release(vst_blob);
        com_release(pst_blob);

        // Constant buffer
        let cb_desc = D3D11BufferDesc {
            byte_width: std::mem::size_of::<FrameCB>() as u32,
            usage: 2,
            bind_flags: 4,
            cpu_access_flags: 0x10000,
            misc_flags: 0,
            structure_byte_stride: 0,
        };
        let mut cb_frame: *mut c_void = null_mut();
        create_buf(device, &cb_desc, null(), &mut cb_frame);

        // Rect instance StructuredBuffer
        let ib_desc = D3D11BufferDesc {
            byte_width: (MAX_INSTANCES * std::mem::size_of::<GpuRect>()) as u32,
            usage: 2,
            bind_flags: 8,
            cpu_access_flags: 0x10000,
            misc_flags: 0x40,
            structure_byte_stride: std::mem::size_of::<GpuRect>() as u32,
        };
        let mut inst_buf: *mut c_void = null_mut();
        create_buf(device, &ib_desc, null(), &mut inst_buf);
        let srv_desc = D3D11ShaderResourceViewDesc {
            format: 0,
            view_dimension: 1,
            buffer: D3D11SrvBuffer {
                first_element: 0,
                num_elements: MAX_INSTANCES as u32,
            },
            _pad: [0, 0],
        };
        let mut inst_srv: *mut c_void = null_mut();
        create_srv(device, inst_buf, &srv_desc, &mut inst_srv);

        // Glyph instance StructuredBuffer
        let gb_desc = D3D11BufferDesc {
            byte_width: (MAX_GLYPHS * std::mem::size_of::<GpuGlyph>()) as u32,
            usage: 2,
            bind_flags: 8,
            cpu_access_flags: 0x10000,
            misc_flags: 0x40,
            structure_byte_stride: std::mem::size_of::<GpuGlyph>() as u32,
        };
        let mut glyph_buf: *mut c_void = null_mut();
        create_buf(device, &gb_desc, null(), &mut glyph_buf);
        let gsrv_desc = D3D11ShaderResourceViewDesc {
            format: 0,
            view_dimension: 1,
            buffer: D3D11SrvBuffer {
                first_element: 0,
                num_elements: MAX_GLYPHS as u32,
            },
            _pad: [0, 0],
        };
        let mut glyph_srv: *mut c_void = null_mut();
        create_srv(device, glyph_buf, &gsrv_desc, &mut glyph_srv);

        // Build 256x256 R8_UNORM GPU Font Atlas
        let (atlas_pixels, glyph_metrics) = build_gdi_font_atlas();
        let tex_desc = D3D11Texture2DDesc {
            width: ATLAS_SIZE,
            height: ATLAS_SIZE,
            mip_levels: 1,
            array_size: 1,
            format: 61, // DXGI_FORMAT_R8_UNORM
            sample_desc: DxgiSampleDesc { count: 1, quality: 0 },
            usage: 1, // IMMUTABLE
            bind_flags: 8, // SHADER_RESOURCE
            cpu_access_flags: 0,
            misc_flags: 0,
        };
        let init_data = D3D11SubresourceData {
            p_sys_mem: atlas_pixels.as_ptr() as *const c_void,
            sys_mem_pitch: ATLAS_SIZE,
            sys_mem_slice_pitch: 0,
        };
        let mut font_tex: *mut c_void = null_mut();
        let mut font_srv: *mut c_void = null_mut();
        create_tex2d(device, &tex_desc, &init_data, &mut font_tex);
        if !font_tex.is_null() {
            create_srv_null(device, font_tex, null(), &mut font_srv);
        }

        let samp_desc = D3D11SamplerDesc {
            filter: 0x15, // D3D11_FILTER_MIN_MAG_MIP_LINEAR
            address_u: 3, // CLAMP
            address_v: 3,
            address_w: 3,
            mip_lod_bias: 0.0,
            max_anisotropy: 1,
            comparison_func: 1,
            border_color: [0.0; 4],
            min_lod: 0.0,
            max_lod: f32::MAX,
        };
        let mut font_sampler: *mut c_void = null_mut();
        create_sampler(device, &samp_desc, &mut font_sampler);

        // Alpha blending state
        let mut bdesc: D3D11BlendDesc = std::mem::zeroed();
        bdesc.render_target[0] = D3D11RenderTargetBlendDesc {
            blend_enable: 1,
            src_blend: 5,
            dest_blend: 6,
            blend_op: 1,
            src_blend_alpha: 2,
            dest_blend_alpha: 6,
            blend_op_alpha: 1,
            render_target_write_mask: 0x0F,
        };
        let mut blend_state: *mut c_void = null_mut();
        create_blend(device, &bdesc, &mut blend_state);

        let mut r = Self {
            parent_hwnd: parent,
            overlay_hwnd: hwnd,
            width: w.max(64),
            height: h.max(64),
            visible: false,
            device,
            ctx,
            swapchain,
            rtv: null_mut(),
            vs,
            ps,
            vs_text,
            ps_text,
            cb_frame,
            inst_buf,
            inst_srv,
            glyph_buf,
            glyph_srv,
            font_tex,
            font_srv,
            font_sampler,
            blend_state,
            glyph_metrics,
            instances: Vec::with_capacity(2048),
            glyphs: Vec::with_capacity(4096),
        };
        if !r.rebuild_rtv() {
            return None;
        }
        log_line(
            "gpu_timeline",
            &format!("D3D11 120 FPS GPU renderer + Segoe UI glyph atlas ready ({w}x{h})"),
        );
        Some(r)
    }

    unsafe fn rebuild_rtv(&mut self) -> bool {
        if !self.rtv.is_null() {
            com_release(self.rtv);
            self.rtv = null_mut();
        }
        let sc_vtbl = *(self.swapchain as *const *const *const c_void);
        let get_buf: unsafe extern "system" fn(*mut c_void, u32, *const Guid, *mut *mut c_void) -> i32 =
            std::mem::transmute(*sc_vtbl.add(9));
        let mut backbuf: *mut c_void = null_mut();
        if get_buf(self.swapchain, 0, &IID_ID3D11_TEXTURE2D, &mut backbuf) < 0 || backbuf.is_null() {
            return false;
        }
        let dev_vtbl = *(self.device as *const *const *const c_void);
        let create_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 =
            std::mem::transmute(*dev_vtbl.add(9));
        let hr = create_rtv(self.device, backbuf, null(), &mut self.rtv);
        com_release(backbuf);
        hr >= 0 && !self.rtv.is_null()
    }

    unsafe fn resize_if_needed(&mut self, x: i32, y: i32, w: i32, h: i32) {
        let w = w.max(64);
        let h = h.max(64);
        if w != self.width || h != self.height {
            self.width = w;
            self.height = h;
            SetWindowPos(
                self.overlay_hwnd,
                HWND_TOP,
                x,
                y,
                w,
                h,
                SWP_NOACTIVATE | if self.visible { SWP_SHOWWINDOW } else { 0 },
            );
            if !self.rtv.is_null() {
                com_release(self.rtv);
                self.rtv = null_mut();
            }
            let sc_vtbl = *(self.swapchain as *const *const *const c_void);
            let resize: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> i32 =
                std::mem::transmute(*sc_vtbl.add(13));
            let _ = resize(self.swapchain, 2, w as u32, h as u32, 87, 0);
            self.rebuild_rtv();
        }
    }

    unsafe fn show(&mut self, x: i32, y: i32, w: i32, h: i32) {
        self.resize_if_needed(x, y, w, h);
        if !self.visible {
            // Note: Do NOT set WS_CLIPCHILDREN on parent_hwnd (DroverLord)!
            // DWM composites our DXGI FLIP_DISCARD child SwapChain on top of DroverLord automatically,
            // while omitting WS_CLIPCHILDREN keeps Premiere's BeginPaint rcPaint unclipped so
            // sequence_reader continues capturing 100% of newly scrolled/zoomed/edited clips.
            SetWindowPos(
                self.overlay_hwnd,
                HWND_TOP,
                x,
                y,
                self.width,
                self.height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            ShowWindow(self.overlay_hwnd, SW_SHOWNA);
            self.visible = true;
        }
    }

    unsafe fn hide(&mut self) {
        if self.visible {
            ShowWindow(self.overlay_hwnd, SW_HIDE);
            self.visible = false;
        }
    }

    unsafe fn render(&mut self, start_tick: f64, zoom_scale: f64, overlay_y: f32, snap: &SceneSnapshot) {
        if self.rtv.is_null() || zoom_scale <= 0.0 || !zoom_scale.is_finite() {
            return;
        }
        let t0 = qpc_now();
        let w = self.width as f32;
        let h = self.height as f32;
        let ticks_per_px = zoom_scale * TICKS_PER_SEC;

        self.instances.clear();
        self.glyphs.clear();

        // 1. Track lane backgrounds & horizontal dividers (directly from pointer-keyed TrackState!)
        for track in snap.tracks.values() {
            if track.clips.is_empty() {
                continue;
            }
            let ry = track.y - overlay_y;
            let lh = track.h;
            if ry + lh < 0.0 || ry > h {
                continue;
            }
            if self.instances.len() + 2 >= MAX_INSTANCES {
                break;
            }
            let lane_bg = if track.is_audio {
                [0.122, 0.122, 0.122, 1.0]
            } else {
                [0.135, 0.135, 0.135, 1.0]
            };
            self.instances.push(GpuRect {
                rect: [0.0, ry, w, lh],
                color: lane_bg,
                border_color: [0.0; 4],
                params: [0.0; 4],
                wf_lo: [0; 4],
                wf_hi: [0; 4],
            });
            self.instances.push(GpuRect {
                rect: [0.0, ry + lh, w, 1.0],
                color: [0.185, 0.185, 0.185, 1.0],
                border_color: [0.0; 4],
                params: [0.0; 4],
                wf_lo: [0; 4],
                wf_hi: [0; 4],
            });
        }

        // Video/Audio center separator bar (matching Premiere Pro's V1/A1 divider)
        if let Some(div_y) = snap.va_divider_y {
            let ry = div_y - overlay_y;
            if ry >= 0.0 && ry < h && self.instances.len() < MAX_INSTANCES {
                self.instances.push(GpuRect {
                    rect: [0.0, ry - 1.0, w, 2.0],
                    color: [0.24, 0.24, 0.24, 1.0],
                    border_color: [0.0; 4],
                    params: [0.0; 4],
                    wf_lo: [0; 4],
                    wf_hi: [0; 4],
                });
            }
        }

        // 2. Adaptive vertical timecode grid lines
        let sec_candidates = [0.25, 0.5, 1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0];
        let mut grid_sec = 600.0;
        for &s in &sec_candidates {
            if s / zoom_scale >= 70.0 {
                grid_sec = s;
                break;
            }
        }
        let grid_ticks = grid_sec * TICKS_PER_SEC;
        let first_grid = (start_tick / grid_ticks).floor() * grid_ticks;
        let mut gt = first_grid;
        while self.instances.len() < MAX_INSTANCES - 16 {
            let gx = ((gt - start_tick) / ticks_per_px) as f32;
            if gx > w {
                break;
            }
            if gx >= 0.0 {
                self.instances.push(GpuRect {
                    rect: [gx.round(), 0.0, 1.0, h],
                    color: [0.165, 0.165, 0.165, 0.70],
                    border_color: [0.0; 4],
                    params: [0.0; 4],
                    wf_lo: [0; 4],
                    wf_hi: [0; 4],
                });
            }
            gt += grid_ticks;
        }

        // 3. Real vector clips + crisp GPU clip names + real 64-bin audio waveforms
        for track in snap.tracks.values() {
            for cl in track.clips.values() {
                if self.instances.len() >= MAX_INSTANCES {
                    break;
                }
                let ry = (track.y + cl.local_y) - overlay_y;
                if ry + cl.h < 0.0 || ry > h {
                    continue;
                }
                let x0 = ((cl.start_tick - start_tick) / ticks_per_px) as f32;
                let x1 = ((cl.end_tick - start_tick) / ticks_per_px) as f32;
                if x1 < -2.0 || x0 > w + 2.0 {
                    continue;
                }
                let cw = (x1 - x0).max(1.5);
                let border = if cl.selected {
                    [0.96, 0.96, 0.96, 1.0]
                } else {
                    [0.08, 0.08, 0.08, 0.95]
                };
                self.instances.push(GpuRect {
                    rect: [x0, ry, cw, cl.h],
                    color: cl.rgba,
                    border_color: border,
                    params: [
                        2.5,
                        16.0,
                        if cl.is_audio { 2.0 } else { 1.0 },
                        if cl.selected { 1.0 } else { 0.0 },
                    ],
                    wf_lo: [cl.wf_peaks[0], cl.wf_peaks[1], cl.wf_peaks[2], cl.wf_peaks[3]],
                    wf_hi: [cl.wf_peaks[4], cl.wf_peaks[5], cl.wf_peaks[6], cl.wf_peaks[7]],
                });

                // Emit GPU clip name glyphs if clip is wide enough and tall enough
                if cl.name_len > 0 && cw >= 22.0 && cl.h >= 14.0 && self.glyphs.len() < MAX_GLYPHS - 48 {
                    let text_x_start = x0.max(0.0) + 5.0;
                    let clip_max_x = (x1 - 4.0).min(w);
                    if text_x_start + 8.0 < clip_max_x {
                        let luma = 0.299 * cl.rgba[0] + 0.587 * cl.rgba[1] + 0.114 * cl.rgba[2];
                        let ink = if luma > 0.48 {
                            [0.08f32, 0.08, 0.08, clip_max_x]
                        } else {
                            [0.94f32, 0.94, 0.94, clip_max_x]
                        };
                        let mut pen_x = text_x_start.round();
                        let pen_y = (ry + 2.0).round();
                        for &b in &cl.name[..cl.name_len as usize] {
                            if pen_x >= clip_max_x || self.glyphs.len() >= MAX_GLYPHS {
                                break;
                            }
                            let gm = self.glyph_metrics[b as usize];
                            if gm.advance > 0.0 {
                                if b != b' ' {
                                    self.glyphs.push(GpuGlyph {
                                        rect: [pen_x, pen_y, gm.w, gm.h],
                                        uv: [gm.u0, gm.v0, gm.u1, gm.v1],
                                        color: ink,
                                    });
                                }
                                pen_x += gm.advance;
                            }
                        }
                    }
                }
            }
        }

        let ctx_vtbl = *(self.ctx as *const *const *const c_void);
        let map_fn: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11MappedSubresource) -> i32 =
            std::mem::transmute(*ctx_vtbl.add(14));
        let unmap_fn: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) =
            std::mem::transmute(*ctx_vtbl.add(15));
        let clear_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4]) =
            std::mem::transmute(*ctx_vtbl.add(50));
        let om_set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) =
            std::mem::transmute(*ctx_vtbl.add(33));
        let om_set_blend: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4], u32) =
            std::mem::transmute(*ctx_vtbl.add(35));
        let rs_set_vp: unsafe extern "system" fn(*mut c_void, u32, *const D3D11Viewport) =
            std::mem::transmute(*ctx_vtbl.add(44));
        let ia_set_topo: unsafe extern "system" fn(*mut c_void, u32) =
            std::mem::transmute(*ctx_vtbl.add(24));
        let vs_set_shader: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) =
            std::mem::transmute(*ctx_vtbl.add(11));
        let ps_set_shader: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) =
            std::mem::transmute(*ctx_vtbl.add(9));
        let ps_set_srv: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) =
            std::mem::transmute(*ctx_vtbl.add(8));
        let ps_set_samp: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) =
            std::mem::transmute(*ctx_vtbl.add(10));
        let vs_set_cb: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) =
            std::mem::transmute(*ctx_vtbl.add(7));
        let vs_set_srv: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) =
            std::mem::transmute(*ctx_vtbl.add(25));
        let draw_inst: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32) =
            std::mem::transmute(*ctx_vtbl.add(21));

        let mut mapped: D3D11MappedSubresource = std::mem::zeroed();
        if map_fn(self.ctx, self.cb_frame, 0, 4, 0, &mut mapped) >= 0 {
            *(mapped.p_data as *mut FrameCB) = FrameCB {
                viewport_size: [w, h],
                _pad: [0.0, 0.0],
            };
            unmap_fn(self.ctx, self.cb_frame, 0);
        }

        if !self.instances.is_empty()
            && map_fn(self.ctx, self.inst_buf, 0, 4, 0, &mut mapped) >= 0
        {
            std::ptr::copy_nonoverlapping(
                self.instances.as_ptr(),
                mapped.p_data as *mut GpuRect,
                self.instances.len(),
            );
            unmap_fn(self.ctx, self.inst_buf, 0);
        }

        if !self.glyphs.is_empty()
            && map_fn(self.ctx, self.glyph_buf, 0, 4, 0, &mut mapped) >= 0
        {
            std::ptr::copy_nonoverlapping(
                self.glyphs.as_ptr(),
                mapped.p_data as *mut GpuGlyph,
                self.glyphs.len(),
            );
            unmap_fn(self.ctx, self.glyph_buf, 0);
        }

        let bg = [0.114f32, 0.114, 0.114, 1.0];
        om_set_rt(self.ctx, 1, &self.rtv, null_mut());
        clear_rtv(self.ctx, self.rtv, &bg);

        let vp = D3D11Viewport {
            top_left_x: 0.0,
            top_left_y: 0.0,
            width: w,
            height: h,
            min_depth: 0.0,
            max_depth: 1.0,
        };
        rs_set_vp(self.ctx, 1, &vp);
        let bf = [0.0f32; 4];
        om_set_blend(self.ctx, self.blend_state, &bf, 0xFFFF_FFFF);
        ia_set_topo(self.ctx, 4);

        // Pass 1: Tracks, Grid & Vector Clips
        vs_set_shader(self.ctx, self.vs, null(), 0);
        ps_set_shader(self.ctx, self.ps, null(), 0);
        vs_set_cb(self.ctx, 0, 1, &self.cb_frame);
        vs_set_srv(self.ctx, 0, 1, &self.inst_srv);
        if !self.instances.is_empty() {
            draw_inst(self.ctx, 6, self.instances.len() as u32, 0, 0);
        }

        // Pass 2: Crisp GPU Clip Names (Font Atlas)
        if !self.glyphs.is_empty() && !self.font_srv.is_null() {
            vs_set_shader(self.ctx, self.vs_text, null(), 0);
            ps_set_shader(self.ctx, self.ps_text, null(), 0);
            vs_set_srv(self.ctx, 1, 1, &self.glyph_srv);
            ps_set_srv(self.ctx, 2, 1, &self.font_srv);
            ps_set_samp(self.ctx, 0, 1, &self.font_sampler);
            draw_inst(self.ctx, 6, self.glyphs.len() as u32, 0, 0);
        }

        let sc_vtbl = *(self.swapchain as *const *const *const c_void);
        let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 =
            std::mem::transmute(*sc_vtbl.add(8));
        let _ = present(self.swapchain, 0, 0);

        let fnum = GPU_FRAMES_RENDERED.fetch_add(1, Ordering::Relaxed) + 1;
        if fnum == 1 || fnum % 240 == 0 {
            let mut freq: i64 = 1;
            QueryPerformanceFrequency(&mut freq);
            let us = (qpc_now().saturating_sub(t0) as u128 * 1_000_000) / (freq.max(1) as u128);
            log_line(
                "gpu_timeline",
                &format!(
                    "GPU frame #{fnum}: {} rects + {} glyphs rendered in {:.2} ms ({w:.0}x{h:.0}, scene={} clips/{} tracks)",
                    self.instances.len(),
                    self.glyphs.len(),
                    us as f64 / 1000.0,
                    snap.total_clips(),
                    snap.tracks.len()
                ),
            );
        }
    }
}

thread_local! {
    static TLS_GPU: RefCell<Option<GpuRenderer>> = const { RefCell::new(None) };
}

pub unsafe fn render_gpu_frame(parent_hwnd: HWND, start_tick: f64, zoom_scale: f64) -> bool {
    if !ENABLED.load(Ordering::Relaxed) || parent_hwnd.is_null() || IsWindow(parent_hwnd) == 0 {
        return false;
    }
    let Some(lock) = SCENE.get() else {
        return false;
    };
    let snap = match lock.try_lock() {
        Ok(g) if g.total_clips() > 0 => g.clone(),
        _ => return false,
    };

    let mut rc = RECT::default();
    if GetClientRect(parent_hwnd, &mut rc) == 0 {
        return false;
    }
    let hw = REF_HEADER_W.load(Ordering::Relaxed) as i32;
    let x = hw.min((rc.right - rc.left) / 2);
    let y = 58;
    let w = (rc.right - rc.left) - x - 16;
    let h = (rc.bottom - rc.top) - y - 16;
    if w < 120 || h < 80 {
        return false;
    }

    TLS_GPU.with(|cell| {
        let mut opt = cell.borrow_mut();
        let need_new = match opt.as_ref() {
            Some(r) => r.parent_hwnd != parent_hwnd || IsWindow(r.overlay_hwnd) == 0,
            None => true,
        };
        if need_new {
            *opt = GpuRenderer::create(parent_hwnd, x, y, w, h);
        }
        if let Some(r) = opt.as_mut() {
            r.show(x, y, w, h);
            r.render(start_tick, zoom_scale, y as f32, &snap);
            true
        } else {
            false
        }
    })
}

pub unsafe fn hide_gpu_overlay() {
    TLS_GPU.with(|cell| {
        if let Some(r) = cell.borrow_mut().as_mut() {
            r.hide();
        }
    });
}

pub struct GpuTimelineMod;

impl Mod for GpuTimelineMod {
    fn id(&self) -> &'static str {
        "gpu_timeline"
    }

    fn name(&self) -> &'static str {
        "D3D11 120 FPS GPU Timeline Renderer + Font Atlas & Sequence Cache (AOB)"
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

            let mut hooked = Vec::new();
            if let Some(addr) = scan_region(text_base, text_len, SIG_UI_NODE_DRAW_CHILD) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_UI_NODE_DRAW_CHILD,
                    hook_UiNodeDrawChild as *const c_void,
                    page.add(384),
                    &TRAMP_UI_NODE_DRAW_CHILD,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("UI_Node::DrawChild(+0x{rva:X})"));
                }
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_TRACK_CONTENT_DRAW) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_TRACK_CONTENT_DRAW,
                    hook_TrackContentDraw as *const c_void,
                    page,
                    &TRAMP_TRACK_CONTENT_DRAW,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("TrackContentView::UI_Draw(+0x{rva:X})"));
                }
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_CLIP_DRAW) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_CLIP_DRAW,
                    hook_ClipDraw as *const c_void,
                    page.add(128),
                    &TRAMP_CLIP_DRAW,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("ClipDraw::Draw(+0x{rva:X})"));
                }
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_AUDIO_CLIP_DRAW) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_AUDIO_CLIP_DRAW,
                    hook_AudioClipDraw as *const c_void,
                    page.add(256),
                    &TRAMP_AUDIO_CLIP_DRAW,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("AudioClipDraw::Draw(+0x{rva:X})"));
                }
            }

            if hooked.len() < 3 {
                Err(format!("incomplete AOB hooks ({})", hooked.join(", ")))
            } else {
                ENABLED.store(true, Ordering::Release);
                // Force one immediate repaint of Premiere's visible windows so GPU timeline activates instantly on attach
                unsafe extern "system" fn enum_cb(hwnd: HWND, pid: LPARAM) -> BOOL {
                    let mut wpid: DWORD = 0;
                    GetWindowThreadProcessId(hwnd, &mut wpid);
                    if wpid == pid as DWORD && IsWindowVisible(hwnd) != 0 {
                        InvalidateRect(hwnd, null(), 0);
                    }
                    1
                }
                EnumWindows(enum_cb as *const c_void, GetCurrentProcessId() as LPARAM);
                Ok(hooked.join(", "))
            }
        }
    }
}
