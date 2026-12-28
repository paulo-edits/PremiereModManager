#![allow(non_snake_case)]

use crate::mods::d2d_bitmap_pool;
use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::win32::*;
use pmm_core::{log_line, Mod, ModContext};
use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

// 100% visually-identical Drawbot hardware acceleration for fast tile captures:
// - Lock-free TLS BrushCache (2K LRU)
// - Lock-free TLS GeomCache (4K LRU) + Zero-Alloc Singleton Rect/Line Geometry
// - Direct HW FillRectangle / DrawRectangle / DrawLine + Bucketed DrawBitmap + Aliased HW Scissor
// Disjoint vtable slots [22, 23, 26, 45] — never conflicts with drawbot_display_list [48, 49]!

const SIG_BRUSH_GET_OR_CREATE: &str =
    "48 89 5C 24 08 4C 89 44 24 18 48 89 54 24 10 55 56 57 41 56 41 57 48 83 EC 40 4D 8B F0 48 8B DA 48 8B F9 C7 44 24 20 00 00 00 00 4C 8D 3D 8E D7";
const PROLOGUE_BRUSH_GET_OR_CREATE: usize = 15;

const SIG_BUILD_PATH_GEOMETRY: &str =
    "48 8B C4 55 53 56 57 41 54 41 55 41 56 41 57 48 8D 6C 24 A8 48 81 EC 58 01 00 00 C5 F8 29 70 A8 C5 F8 29 78 98 C5 78 29 40 88 C5 78 29 88 78 FF FF FF C5 78 29 90 68 FF FF FF C5 78 29 98 58 FF FF FF C5 78 29 A0 48 FF FF FF C5 78 29 A8 38 FF FF FF C5 78 29 B8 28 FF FF FF 48 8B 05 3F 6E 5E 12 48 33 C4 48 89 45 B8 45 0F B6 E1 44 89 44 24";
const PROLOGUE_BUILD_PATH_GEOMETRY: usize = 15;

const SIG_DRAW_IMAGE: &str =
    "40 53 56 57 48 81 EC 90 00 00 00 C5 F8 29 B4 24 80 00 00 00 C5 F8 29 7C 24 70 C5 78 29 44 24 60";
const PROLOGUE_DRAW_IMAGE: usize = 20;

type FnBrushGetOrCreate =
    unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut *mut c_void) -> *mut *mut c_void;
type FnBuildPathGeometry =
    unsafe extern "system" fn(*mut c_void, *mut *mut c_void, u32, u8) -> *mut *mut c_void;
type FnDrawImage = unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, f32);

type FnComAddRef = unsafe extern "system" fn(*mut c_void) -> u32;
type FnComRelease = unsafe extern "system" fn(*mut c_void) -> u32;
type FnCreateRectGeom =
    unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut *mut c_void) -> i32;
type FnRtDrawLine =
    unsafe extern "system" fn(*mut c_void, u64, u64, *mut c_void, f32, *mut c_void);
type FnRtDrawRect =
    unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut c_void, f32, *mut c_void);
type FnRtFillRect = unsafe extern "system" fn(*mut c_void, *const [f32; 4], *mut c_void);
type FnRtDrawGeom =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, f32, *mut c_void);
type FnRtFillGeom =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void);
type FnRtDrawBitmap = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const [f32; 4],
    f32,
    u32,
    *const [f32; 4],
);
type FnRtPushClip = unsafe extern "system" fn(*mut c_void, *const [f32; 4], u32);

static TRAMP_BRUSH_GET_OR_CREATE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_BUILD_PATH_GEOMETRY: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_DRAW_IMAGE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static CACHED_D2D_FACTORY: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

static HOOKED_RT_VTBL: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_RT_DRAW_GEOM: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_RT_FILL_GEOM: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_RT_DRAW_BITMAP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_RT_PUSH_CLIP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

static CACHE_GEN: AtomicU64 = AtomicU64::new(1);
static BRUSH_HITS: AtomicU64 = AtomicU64::new(0);
static BRUSH_TOTAL: AtomicU64 = AtomicU64::new(0);
static GEOM_HITS: AtomicU64 = AtomicU64::new(0);
static GEOM_TOTAL: AtomicU64 = AtomicU64::new(0);
static DUMMY_GEOM_HITS: AtomicU64 = AtomicU64::new(0);

#[inline]
unsafe fn com_addref(p: *mut c_void) {
    if !p.is_null() {
        let vtbl = *(p as *const *const *const c_void);
        let f: FnComAddRef = std::mem::transmute(*vtbl.add(1));
        f(p);
    }
}

#[inline]
unsafe fn com_release(p: *mut c_void) {
    if !p.is_null() {
        let vtbl = *(p as *const *const *const c_void);
        let f: FnComRelease = std::mem::transmute(*vtbl.add(2));
        f(p);
    }
}

#[inline]
fn fnv1a_bytes(bytes: &[u8], seed: u64) -> u64 {
    let mut h = seed;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

#[inline]
fn pack_pt(x: f32, y: f32) -> u64 {
    (x.to_bits() as u64) | ((y.to_bits() as u64) << 32)
}

pub fn invalidate_drawbot_caches() {
    CACHE_GEN.fetch_add(1, Ordering::AcqRel);
}

/// Synchronously releases all cached D2D brushes/geometries on the UI thread before D2D teardown.
pub unsafe fn release_all_now() {
    CACHE_GEN.fetch_add(1, Ordering::AcqRel);
    let _ = LAST_FAST_GEOM.try_with(|c| c.set(FastGeomKind::None));
    let _ = TLS_BRUSH_CACHE.try_with(|cell| {
        if let Ok(mut opt) = cell.try_borrow_mut() {
            if let Some(c) = opt.as_mut() {
                c.check_gen();
            }
        }
    });
    let _ = TLS_GEOM_CACHE.try_with(|cell| {
        if let Ok(mut opt) = cell.try_borrow_mut() {
            if let Some(c) = opt.as_mut() {
                c.check_gen();
            }
        }
    });
    let _ = DUMMY_RECT_GEOM.try_with(|c| {
        let (_, p) = c.get();
        if p != 0 {
            com_release(p as *mut c_void);
            c.set((0, 0));
        }
    });
    let fac = CACHED_D2D_FACTORY.swap(null_mut(), Ordering::AcqRel);
    if !fac.is_null() {
        com_release(fac);
    }
}

#[derive(Copy, Clone)]
enum FastGeomKind {
    None,
    Rect(usize, [f32; 4]),
    Line(usize, u64, u64),
}

thread_local! {
    static TLS_BRUSH_CACHE: RefCell<Option<BrushCache>> = const { RefCell::new(None) };
    static TLS_GEOM_CACHE: RefCell<Option<GeomCache>> = const { RefCell::new(None) };
    static LAST_FAST_GEOM: Cell<FastGeomKind> = const { Cell::new(FastGeomKind::None) };
    static DUMMY_RECT_GEOM: Cell<(u64, usize)> = const { Cell::new((0, 0)) };
}

unsafe fn install_rt_vtable_hooks(rt: *mut c_void) {
    if rt.is_null() {
        return;
    }
    let vtbl = *(rt as *const *mut *mut c_void);
    if vtbl.is_null() {
        return;
    }
    if HOOKED_RT_VTBL
        .compare_exchange(
            null_mut(),
            vtbl as *mut c_void,
            Ordering::AcqRel,
            Ordering::Relaxed,
        )
        .is_err()
    {
        return;
    }

    // Hook vtbl[22] DrawGeometry, vtbl[23] FillGeometry, vtbl[26] DrawBitmap, vtbl[45] PushAxisAlignedClip
    // Note: slots 48..=49 (BeginDraw/EndDraw) belong to drawbot_display_list — completely disjoint!
    let slot_22 = vtbl.add(22);
    let mut old_prot: DWORD = 0;
    if VirtualProtect(slot_22 as *mut c_void, 24 * 8, PAGE_READWRITE, &mut old_prot) != 0 {
        ORIG_RT_DRAW_GEOM.store(*vtbl.add(22), Ordering::Release);
        ORIG_RT_FILL_GEOM.store(*vtbl.add(23), Ordering::Release);
        ORIG_RT_DRAW_BITMAP.store(*vtbl.add(26), Ordering::Release);
        ORIG_RT_PUSH_CLIP.store(*vtbl.add(45), Ordering::Release);

        *vtbl.add(22) = hook_RtDrawGeometry as *mut c_void;
        *vtbl.add(23) = hook_RtFillGeometry as *mut c_void;
        *vtbl.add(26) = hook_RtDrawBitmap as *mut c_void;
        *vtbl.add(45) = hook_RtPushAxisAlignedClip as *mut c_void;

        let mut dummy: DWORD = 0;
        VirtualProtect(slot_22 as *mut c_void, 24 * 8, old_prot, &mut dummy);
        log_line(
            "drawbot_accel",
            "Hooked ID2D1RenderTarget vtable: HW FillRect/DrawLine + Bucketed DrawBitmap + Aliased HW Scissor",
        );
    }
}

unsafe extern "system" fn hook_RtPushAxisAlignedClip(
    rt: *mut c_void,
    clip_rect: *const [f32; 4],
    _antialias_mode: u32,
) {
    let orig: FnRtPushClip = std::mem::transmute(ORIG_RT_PUSH_CLIP.load(Ordering::Acquire));
    orig(rt, clip_rect, 1); // D2D1_ANTIALIAS_MODE_ALIASED -> HW scissor rect
}

unsafe extern "system" fn hook_RtFillGeometry(
    rt: *mut c_void,
    geom: *mut c_void,
    brush: *mut c_void,
    opacity_brush: *mut c_void,
) {
    if !crate::is_shutting_down() && opacity_brush.is_null() && !geom.is_null() && !brush.is_null() {
        if let FastGeomKind::Rect(gptr, rect) = LAST_FAST_GEOM.with(|c| c.get()) {
            if gptr == geom as usize {
                let vtbl = *(rt as *const *const *const c_void);
                let fill_rect: FnRtFillRect = std::mem::transmute(*vtbl.add(17));
                fill_rect(rt, &rect, brush);
                return;
            }
        }
    }
    let orig: FnRtFillGeom = std::mem::transmute(ORIG_RT_FILL_GEOM.load(Ordering::Acquire));
    orig(rt, geom, brush, opacity_brush);
}

unsafe extern "system" fn hook_RtDrawGeometry(
    rt: *mut c_void,
    geom: *mut c_void,
    brush: *mut c_void,
    stroke_w: f32,
    stroke_style: *mut c_void,
) {
    if !crate::is_shutting_down() && !geom.is_null() && !brush.is_null() {
        match LAST_FAST_GEOM.with(|c| c.get()) {
            FastGeomKind::Rect(gptr, rect) if gptr == geom as usize => {
                let vtbl = *(rt as *const *const *const c_void);
                let draw_rect: FnRtDrawRect = std::mem::transmute(*vtbl.add(16));
                draw_rect(rt, &rect, brush, stroke_w, stroke_style);
                return;
            }
            FastGeomKind::Line(gptr, p0, p1) if gptr == geom as usize => {
                let vtbl = *(rt as *const *const *const c_void);
                let draw_line: FnRtDrawLine = std::mem::transmute(*vtbl.add(15));
                draw_line(rt, p0, p1, brush, stroke_w, stroke_style);
                return;
            }
            _ => {}
        }
    }
    let orig: FnRtDrawGeom = std::mem::transmute(ORIG_RT_DRAW_GEOM.load(Ordering::Acquire));
    orig(rt, geom, brush, stroke_w, stroke_style);
}

unsafe extern "system" fn hook_RtDrawBitmap(
    rt: *mut c_void,
    bitmap: *mut c_void,
    dest_rect: *const [f32; 4],
    opacity: f32,
    interp_mode: u32,
    src_rect: *const [f32; 4],
) {
    let orig: FnRtDrawBitmap = std::mem::transmute(ORIG_RT_DRAW_BITMAP.load(Ordering::Acquire));
    if !crate::is_shutting_down()
        && src_rect.is_null()
        && !dest_rect.is_null()
        && d2d_bitmap_pool::is_bucketed_bitmap(bitmap)
    {
        let d = *dest_rect;
        let sub = [0.0f32, 0.0, (d[2] - d[0]).max(1.0), (d[3] - d[1]).max(1.0)];
        orig(rt, bitmap, dest_rect, opacity, interp_mode, &sub);
        return;
    }
    orig(rt, bitmap, dest_rect, opacity, interp_mode, src_rect);
}

unsafe extern "system" fn hook_DrawImage(
    surface: *mut c_void,
    image: *mut c_void,
    pos: *const c_void,
    opacity: f32,
) {
    let tramp: FnDrawImage = std::mem::transmute(TRAMP_DRAW_IMAGE.load(Ordering::Acquire));
    if crate::is_shutting_down() {
        tramp(surface, image, pos, opacity);
        return;
    }
    if !surface.is_null() {
        let rt = *((surface as *const u8).add(0x60) as *const *mut c_void);
        if !rt.is_null() {
            install_rt_vtable_hooks(rt);
        }
    }
    let prev = d2d_bitmap_pool::set_in_draw_image(true);
    tramp(surface, image, pos, opacity);
    d2d_bitmap_pool::set_in_draw_image(prev);
}

// ==================== 1. Lock-Free TLS Brush Cache ====================

const BRUSH_SETS: usize = 512;
const BRUSH_WAYS: usize = 4;

#[derive(Copy, Clone, Default)]
struct BrushEntry {
    rt_ptr: usize,
    brush_ptr: usize,
    content_hash: u64,
    d2d_brush: usize,
    stamp: u32,
}

struct BrushCache {
    gen: u64,
    tick: u32,
    slots: Vec<BrushEntry>,
}

impl BrushCache {
    fn new() -> Self {
        Self {
            gen: CACHE_GEN.load(Ordering::Acquire),
            tick: 1,
            slots: vec![BrushEntry::default(); BRUSH_SETS * BRUSH_WAYS],
        }
    }

    unsafe fn check_gen(&mut self) {
        let g = CACHE_GEN.load(Ordering::Acquire);
        if g != self.gen {
            for e in &mut self.slots {
                if e.d2d_brush != 0 {
                    com_release(e.d2d_brush as *mut c_void);
                    *e = BrushEntry::default();
                }
            }
            self.gen = g;
        }
    }

    unsafe fn lookup(
        &mut self,
        rt_ptr: usize,
        brush_ptr: usize,
        content_hash: u64,
    ) -> Option<*mut c_void> {
        self.check_gen();
        let h = ((rt_ptr as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (brush_ptr as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)) as usize;
        let base = (h & (BRUSH_SETS - 1)) * BRUSH_WAYS;
        self.tick = self.tick.wrapping_add(1);
        for i in 0..BRUSH_WAYS {
            let e = &mut self.slots[base + i];
            if e.d2d_brush != 0
                && e.rt_ptr == rt_ptr
                && e.brush_ptr == brush_ptr
                && e.content_hash == content_hash
            {
                e.stamp = self.tick;
                return Some(e.d2d_brush as *mut c_void);
            }
        }
        None
    }

    unsafe fn insert(
        &mut self,
        rt_ptr: usize,
        brush_ptr: usize,
        content_hash: u64,
        d2d_brush: *mut c_void,
    ) {
        if d2d_brush.is_null() {
            return;
        }
        let h = ((rt_ptr as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
            ^ (brush_ptr as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9)) as usize;
        let base = (h & (BRUSH_SETS - 1)) * BRUSH_WAYS;
        let mut victim = base;
        let mut min_stamp = u32::MAX;
        for i in 0..BRUSH_WAYS {
            let e = &self.slots[base + i];
            if e.d2d_brush == 0 || (e.rt_ptr == rt_ptr && e.brush_ptr == brush_ptr) {
                victim = base + i;
                break;
            }
            if e.stamp < min_stamp {
                min_stamp = e.stamp;
                victim = base + i;
            }
        }
        let old = self.slots[victim].d2d_brush;
        if old != 0 {
            com_release(old as *mut c_void);
        }
        com_addref(d2d_brush);
        self.tick = self.tick.wrapping_add(1);
        self.slots[victim] = BrushEntry {
            rt_ptr,
            brush_ptr,
            content_hash,
            d2d_brush: d2d_brush as usize,
            stamp: self.tick,
        };
    }
}

unsafe extern "system" fn hook_BrushGetOrCreate(
    os_brush: *mut c_void,
    out_brush: *mut *mut c_void,
    rt_comptr_ptr: *mut *mut c_void,
) -> *mut *mut c_void {
    let tramp: FnBrushGetOrCreate =
        std::mem::transmute(TRAMP_BRUSH_GET_OR_CREATE.load(Ordering::Acquire));

    if crate::is_shutting_down() || os_brush.is_null() || out_brush.is_null() || rt_comptr_ptr.is_null() {
        return tramp(os_brush, out_brush, rt_comptr_ptr);
    }
    let rt_ptr = *rt_comptr_ptr;
    if rt_ptr.is_null() {
        return tramp(os_brush, out_brush, rt_comptr_ptr);
    }

    install_rt_vtable_hooks(rt_ptr);

    let brush_bytes = std::slice::from_raw_parts(os_brush as *const u8, 48);
    let content_hash = fnv1a_bytes(brush_bytes, 0xCBF2_9CE4_8422_2325);
    let total = BRUSH_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;

    let hit = TLS_BRUSH_CACHE.with(|cell| {
        let mut opt = cell.borrow_mut();
        let cache = opt.get_or_insert_with(BrushCache::new);
        cache.lookup(rt_ptr as usize, os_brush as usize, content_hash)
    });

    if let Some(d2d_brush) = hit {
        com_addref(d2d_brush);
        *out_brush = d2d_brush;
        com_release(rt_ptr);
        let hits = BRUSH_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if hits % 50000 == 0 {
            log_line(
                "drawbot_accel",
                &format!(
                    "BrushCache: {hits}/{total} hits ({:.1}% mutex-free)",
                    hits as f64 * 100.0 / total as f64
                ),
            );
        }
        return out_brush;
    }

    let ret = tramp(os_brush, out_brush, rt_comptr_ptr);
    let created = *out_brush;
    if !created.is_null() {
        TLS_BRUSH_CACHE.with(|cell| {
            let mut opt = cell.borrow_mut();
            let cache = opt.get_or_insert_with(BrushCache::new);
            cache.insert(rt_ptr as usize, os_brush as usize, content_hash, created);
        });
    }
    ret
}

// ==================== 2. Lock-Free TLS Geometry Cache + Zero-Alloc Singleton Rect/Line ====================

const GEOM_SETS: usize = 1024;
const GEOM_WAYS: usize = 4;

#[derive(Copy, Clone, Default)]
struct GeomEntry {
    hash1: u64,
    hash2: u64,
    byte_len: u32,
    flags: u32,
    geom: usize,
    stamp: u32,
}

struct GeomCache {
    gen: u64,
    tick: u32,
    slots: Vec<GeomEntry>,
}

impl GeomCache {
    fn new() -> Self {
        Self {
            gen: CACHE_GEN.load(Ordering::Acquire),
            tick: 1,
            slots: vec![GeomEntry::default(); GEOM_SETS * GEOM_WAYS],
        }
    }

    unsafe fn check_gen(&mut self) {
        let g = CACHE_GEN.load(Ordering::Acquire);
        if g != self.gen {
            for e in &mut self.slots {
                if e.geom != 0 {
                    com_release(e.geom as *mut c_void);
                    *e = GeomEntry::default();
                }
            }
            self.gen = g;
        }
    }

    unsafe fn lookup(&mut self, h1: u64, h2: u64, byte_len: u32, flags: u32) -> Option<*mut c_void> {
        self.check_gen();
        let base = ((h1 as usize) & (GEOM_SETS - 1)) * GEOM_WAYS;
        self.tick = self.tick.wrapping_add(1);
        for i in 0..GEOM_WAYS {
            let e = &mut self.slots[base + i];
            if e.geom != 0
                && e.hash1 == h1
                && e.hash2 == h2
                && e.byte_len == byte_len
                && e.flags == flags
            {
                e.stamp = self.tick;
                return Some(e.geom as *mut c_void);
            }
        }
        None
    }

    unsafe fn insert(&mut self, h1: u64, h2: u64, byte_len: u32, flags: u32, geom: *mut c_void) {
        if geom.is_null() {
            return;
        }
        let base = ((h1 as usize) & (GEOM_SETS - 1)) * GEOM_WAYS;
        let mut victim = base;
        let mut min_stamp = u32::MAX;
        for i in 0..GEOM_WAYS {
            let e = &self.slots[base + i];
            if e.geom == 0 {
                victim = base + i;
                break;
            }
            if e.stamp < min_stamp {
                min_stamp = e.stamp;
                victim = base + i;
            }
        }
        let old = self.slots[victim].geom;
        if old != 0 {
            com_release(old as *mut c_void);
        }
        com_addref(geom);
        self.tick = self.tick.wrapping_add(1);
        self.slots[victim] = GeomEntry {
            hash1: h1,
            hash2: h2,
            byte_len,
            flags,
            geom: geom as usize,
            stamp: self.tick,
        };
    }
}

#[inline]
unsafe fn detect_simple_prim(begin: *const u8, byte_len: usize) -> FastGeomKind {
    if byte_len == 0x1C {
        if *(begin as *const u32) == 4 {
            let x = *(begin.add(4) as *const f32);
            let y = *(begin.add(8) as *const f32);
            let w = *(begin.add(12) as *const f32);
            let h = *(begin.add(16) as *const f32);
            if x.is_finite()
                && y.is_finite()
                && w.is_finite()
                && h.is_finite()
                && w >= 0.0
                && h >= 0.0
            {
                return FastGeomKind::Rect(0, [x, y, x + w, y + h]);
            }
        }
    } else if byte_len == 0x38 {
        if *(begin as *const u32) == 1 && *(begin.add(0x1C) as *const u32) == 2 {
            let x0 = *(begin.add(4) as *const f32);
            let y0 = *(begin.add(8) as *const f32);
            let x1 = *(begin.add(0x1C + 4) as *const f32);
            let y1 = *(begin.add(0x1C + 8) as *const f32);
            if x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite() {
                return FastGeomKind::Line(0, pack_pt(x0, y0), pack_pt(x1, y1));
            }
        }
    }
    FastGeomKind::None
}

unsafe fn tag_fast_geom(kind: FastGeomKind, geom: *mut c_void) {
    let tagged = match kind {
        FastGeomKind::Rect(_, r) if !geom.is_null() => FastGeomKind::Rect(geom as usize, r),
        FastGeomKind::Line(_, p0, p1) if !geom.is_null() => {
            FastGeomKind::Line(geom as usize, p0, p1)
        }
        _ => FastGeomKind::None,
    };
    LAST_FAST_GEOM.with(|c| c.set(tagged));
}

unsafe extern "system" fn hook_BuildPathGeometry(
    os_path: *mut c_void,
    out_geom: *mut *mut c_void,
    fill_mode: u32,
    closed: u8,
) -> *mut *mut c_void {
    let tramp: FnBuildPathGeometry =
        std::mem::transmute(TRAMP_BUILD_PATH_GEOMETRY.load(Ordering::Acquire));

    if crate::is_shutting_down() {
        return tramp(os_path, out_geom, fill_mode, closed);
    }
    LAST_FAST_GEOM.with(|c| c.set(FastGeomKind::None));

    if os_path.is_null() || out_geom.is_null() {
        return tramp(os_path, out_geom, fill_mode, closed);
    }

    let begin = *((os_path as *const u8).add(0x20) as *const *const u8);
    let end = *((os_path as *const u8).add(0x28) as *const *const u8);
    if begin.is_null() || end <= begin {
        return tramp(os_path, out_geom, fill_mode, closed);
    }
    let byte_len = (end as usize).saturating_sub(begin as usize);
    if byte_len == 0 || byte_len > 4096 || (byte_len % 0x1C) != 0 {
        return tramp(os_path, out_geom, fill_mode, closed);
    }

    let prim = detect_simple_prim(begin, byte_len);
    if !matches!(prim, FastGeomKind::None) {
        let cur_gen = CACHE_GEN.load(Ordering::Acquire);
        let mut dummy = DUMMY_RECT_GEOM.with(|c| {
            let (g, p) = c.get();
            if g == cur_gen && p != 0 {
                p as *mut c_void
            } else {
                null_mut()
            }
        });
        if dummy.is_null() {
            let mut factory = *((os_path as *const u8).add(0x38) as *const *mut c_void);
            if factory.is_null() {
                factory = CACHED_D2D_FACTORY.load(Ordering::Acquire);
            }
            if !factory.is_null() {
                let vtbl = *(factory as *const *const *const c_void);
                let create_rect: FnCreateRectGeom = std::mem::transmute(*vtbl.add(5));
                let unit = [0.0f32, 0.0, 1.0, 1.0];
                let mut gptr: *mut c_void = null_mut();
                if create_rect(factory, &unit, &mut gptr) >= 0 && !gptr.is_null() {
                    DUMMY_RECT_GEOM.with(|c| {
                        let (_, old) = c.get();
                        if old != 0 {
                            com_release(old as *mut c_void);
                        }
                        c.set((cur_gen, gptr as usize));
                    });
                    dummy = gptr;
                }
            }
        }
        if !dummy.is_null() {
            com_addref(dummy);
            *out_geom = dummy;
            tag_fast_geom(prim, dummy);
            let n = DUMMY_GEOM_HITS.fetch_add(1, Ordering::Relaxed) + 1;
            if n % 100000 == 0 {
                log_line(
                    "drawbot_accel",
                    &format!("Zero-alloc singleton geom bypassed {n} Rect/Line COM allocations"),
                );
            }
            return out_geom;
        }
    }

    let cmds = std::slice::from_raw_parts(begin, byte_len);
    let flags = (fill_mode & 0xFFFF) | ((closed as u32) << 16);
    let h1 = fnv1a_bytes(cmds, 0xCBF2_9CE4_8422_2325 ^ (flags as u64));
    let h2 = fnv1a_bytes(cmds, 0x9E37_79B9_7F4A_7C15 ^ ((byte_len as u64) << 32));
    let total = GEOM_TOTAL.fetch_add(1, Ordering::Relaxed) + 1;

    let hit = TLS_GEOM_CACHE.with(|cell| {
        let mut opt = cell.borrow_mut();
        let cache = opt.get_or_insert_with(GeomCache::new);
        cache.lookup(h1, h2, byte_len as u32, flags)
    });

    if let Some(geom) = hit {
        com_addref(geom);
        *out_geom = geom;
        tag_fast_geom(prim, geom);
        let hits = GEOM_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if hits % 50000 == 0 {
            log_line(
                "drawbot_accel",
                &format!(
                    "GeomCache: {hits}/{total} hits ({:.1}%)",
                    hits as f64 * 100.0 / total as f64
                ),
            );
        }
        return out_geom;
    }

    let ret = tramp(os_path, out_geom, fill_mode, closed);
    let created = *out_geom;
    if !created.is_null() {
        tag_fast_geom(prim, created);
        if CACHED_D2D_FACTORY.load(Ordering::Relaxed).is_null() {
            let vtbl = *(created as *const *const *const c_void);
            let get_factory: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) =
                std::mem::transmute(*vtbl.add(3));
            let mut fac: *mut c_void = null_mut();
            get_factory(created, &mut fac);
            if !fac.is_null() {
                if CACHED_D2D_FACTORY
                    .compare_exchange(null_mut(), fac, Ordering::AcqRel, Ordering::Relaxed)
                    .is_err()
                {
                    com_release(fac);
                }
            }
        }
        TLS_GEOM_CACHE.with(|cell| {
            let mut opt = cell.borrow_mut();
            let cache = opt.get_or_insert_with(GeomCache::new);
            cache.insert(h1, h2, byte_len as u32, flags, created);
        });
    }
    ret
}

pub struct DrawbotAccelMod;

impl Mod for DrawbotAccelMod {
    fn id(&self) -> &'static str {
        "drawbot_accel"
    }

    fn name(&self) -> &'static str {
        "Hardware Drawbot Accelerator (Lock-Free Brush/Geom + HW FillRect + Bucketed DrawImage + Aliased Scissor)"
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
            if let Some(addr) = scan_region(text_base, text_len, SIG_BRUSH_GET_OR_CREATE) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_BRUSH_GET_OR_CREATE,
                    hook_BrushGetOrCreate as *const c_void,
                    page,
                    &TRAMP_BRUSH_GET_OR_CREATE,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("Brush(+0x{rva:X})"));
                }
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_BUILD_PATH_GEOMETRY) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_BUILD_PATH_GEOMETRY,
                    hook_BuildPathGeometry as *const c_void,
                    page.add(128),
                    &TRAMP_BUILD_PATH_GEOMETRY,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("Geom(+0x{rva:X})"));
                }
            }
            if let Some(addr) = scan_region(text_base, text_len, SIG_DRAW_IMAGE) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_DRAW_IMAGE,
                    hook_DrawImage as *const c_void,
                    page.add(256),
                    &TRAMP_DRAW_IMAGE,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    hooked.push(format!("DrawImage(+0x{rva:X})"));
                }
            }

            if hooked.is_empty() {
                Err("Drawbot AOB signatures not found".to_string())
            } else {
                Ok(hooked.join(", "))
            }
        }
    }
}
