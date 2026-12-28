#![allow(non_snake_case)]

use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::{log_line, Mod, ModContext};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

// Unique 32-byte AOB signature verified against Adobe Premiere Pro 2027 `.text` (1 hit in 647 MB).
// Function: dvaui::drawbot::d2d::OSImageBufferInterface::CreateD2DBitmap(this, out_bitmap, rt_ptr)
// Prologue: 17 bytes, 100% position-independent.
const SIG_CREATE_D2D_BITMAP: &str =
    "4C 89 44 24 18 48 89 54 24 10 53 56 57 48 83 EC 30 49 8B F8 48 8B DA 33 C0 89 44 24 20 48 89 02";
const PROLOGUE_LEN: usize = 17;

const MAX_POOL_ENTRIES: usize = 512;
const MAX_POOL_VRAM_BYTES: usize = 256 * 1024 * 1024; // 256 MB VRAM cap
const MAX_CONTENT_HASH_BYTES: usize = 65_536; // full pixel hash for <= 64 KB bitmaps

#[repr(C)]
struct D2D1RectU {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

#[repr(C)]
struct D2D1PixelFormat {
    format: u32,
    alpha_mode: u32,
}

#[repr(C)]
struct D2D1BitmapProperties {
    pixel_format: D2D1PixelFormat,
    dpi_x: f32,
    dpi_y: f32,
}

type FnCreateD2DBitmap =
    unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut *mut c_void) -> *mut *mut c_void;
type FnComAddRef = unsafe extern "system" fn(*mut c_void) -> u32;
type FnComRelease = unsafe extern "system" fn(*mut c_void) -> u32;
// ID2D1Bitmap::CopyFromMemory (vtable[10] = +0x50)
type FnCopyFromMemory =
    unsafe extern "system" fn(*mut c_void, *const D2D1RectU, *const u8, u32) -> i32;
// ID2D1RenderTarget::CreateBitmap (vtable[4] = +0x20)
type FnRtCreateBitmap = unsafe extern "system" fn(
    *mut c_void,
    u64, // D2D1_SIZE_U packed (w | (h << 32))
    *const c_void,
    u32,
    *const D2D1BitmapProperties,
    *mut *mut c_void,
) -> i32;

static TRAMP_CREATE_D2D_BITMAP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static POOL_GEN: AtomicU64 = AtomicU64::new(1);
static TOTAL_CALLS: AtomicU64 = AtomicU64::new(0);
static CONTENT_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_REUSES: AtomicU64 = AtomicU64::new(0);
static BUCKET_REUSES: AtomicU64 = AtomicU64::new(0);

thread_local! {
    static IN_DRAW_IMAGE: Cell<bool> = const { Cell::new(false) };
    static BUCKETED_BMPS: RefCell<HashMap<usize, (f32, f32)>> = RefCell::new(HashMap::with_capacity(512));
    static TLS_POOL: RefCell<ThreadBitmapPool> = RefCell::new(ThreadBitmapPool::new());
}

pub fn set_in_draw_image(v: bool) -> bool {
    IN_DRAW_IMAGE.with(|c| {
        let prev = c.get();
        c.set(v);
        prev
    })
}

pub fn bucketed_bitmap_logical_size(bmp: *mut c_void) -> Option<(f32, f32)> {
    if bmp.is_null() {
        return None;
    }
    BUCKETED_BMPS.with(|m| m.borrow().get(&(bmp as usize)).copied())
}

pub fn invalidate_bitmap_pool() {
    POOL_GEN.fetch_add(1, Ordering::AcqRel);
}

/// Synchronously releases all held ID2D1Bitmap COM references on the UI thread before D2D teardown.
pub unsafe fn release_all_now() {
    POOL_GEN.fetch_add(1, Ordering::AcqRel);
    let _ = TLS_POOL.try_with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            pool.clear();
        }
    });
}

#[inline]
unsafe fn com_add_ref(obj: *mut c_void) -> u32 {
    if obj.is_null() {
        return 0;
    }
    let vtbl = *(obj as *const *const *const c_void);
    let f: FnComAddRef = std::mem::transmute(*vtbl.add(1));
    f(obj)
}

#[inline]
unsafe fn com_release(obj: *mut c_void) -> u32 {
    if obj.is_null() {
        return 0;
    }
    let vtbl = *(obj as *const *const *const c_void);
    let f: FnComRelease = std::mem::transmute(*vtbl.add(2));
    f(obj)
}

#[inline]
unsafe fn com_is_exclusively_owned(obj: *mut c_void) -> bool {
    if obj.is_null() {
        return false;
    }
    com_add_ref(obj);
    com_release(obj) == 1
}

#[inline]
unsafe fn d2d_copy_from_memory_rect(
    bitmap: *mut c_void,
    w: u32,
    h: u32,
    data: *const u8,
    pitch: u32,
) -> i32 {
    let vtbl = *(bitmap as *const *const *const c_void);
    let f: FnCopyFromMemory = std::mem::transmute(*vtbl.add(10)); // +0x50
    let dst = D2D1RectU {
        left: 0,
        top: 0,
        right: w,
        bottom: h,
    };
    f(bitmap, &dst, data, pitch)
}

#[inline]
fn hash_pixels(w: u32, h: u32, fmt: u32, stride: u32, data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x100000001b3);
    };
    mix(&mut hash, ((w as u64) << 32) | (h as u64));
    mix(&mut hash, ((fmt as u64) << 32) | (stride as u64));
    let mut chunks = data.chunks_exact(8);
    for c in &mut chunks {
        let v = u64::from_ne_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
        mix(&mut hash, v);
    }
    for &b in chunks.remainder() {
        mix(&mut hash, b as u64);
    }
    hash
}

/// Converts supported Drawbot pixel formats to 32bppPBGRA into `scratch`.
unsafe fn prepare_pbgra<'a>(
    w: u32,
    h: u32,
    fmt: u32,
    stride: u32,
    src: *const u8,
    scratch: &'a mut Vec<u8>,
) -> Option<(*const u8, u32)> {
    let row_bytes = (w as usize).checked_mul(4)?;
    if (stride as usize) < row_bytes {
        return None;
    }
    match fmt {
        7 => Some((src, stride)),
        3 => {
            let total = row_bytes.checked_mul(h as usize)?;
            scratch.resize(total, 0);
            for y in 0..h as usize {
                let srow = std::slice::from_raw_parts(src.add(y * stride as usize), row_bytes);
                let drow = &mut scratch[y * row_bytes..(y + 1) * row_bytes];
                for x in (0..row_bytes).step_by(4) {
                    drow[x] = srow[x];
                    drow[x + 1] = srow[x + 1];
                    drow[x + 2] = srow[x + 2];
                    drow[x + 3] = 0xFF;
                }
            }
            Some((scratch.as_ptr(), row_bytes as u32))
        }
        6 => {
            let total = row_bytes.checked_mul(h as usize)?;
            scratch.resize(total, 0);
            for y in 0..h as usize {
                let srow = std::slice::from_raw_parts(src.add(y * stride as usize), row_bytes);
                let drow = &mut scratch[y * row_bytes..(y + 1) * row_bytes];
                for x in (0..row_bytes).step_by(4) {
                    let a = srow[x + 3] as u32;
                    drow[x] = ((srow[x] as u32 * a + 127) / 255) as u8;
                    drow[x + 1] = ((srow[x + 1] as u32 * a + 127) / 255) as u8;
                    drow[x + 2] = ((srow[x + 2] as u32 * a + 127) / 255) as u8;
                    drow[x + 3] = a as u8;
                }
            }
            Some((scratch.as_ptr(), row_bytes as u32))
        }
        5 => {
            let total = row_bytes.checked_mul(h as usize)?;
            scratch.resize(total, 0);
            for y in 0..h as usize {
                let srow = std::slice::from_raw_parts(src.add(y * stride as usize), row_bytes);
                let drow = &mut scratch[y * row_bytes..(y + 1) * row_bytes];
                for x in (0..row_bytes).step_by(4) {
                    drow[x] = srow[x + 2];
                    drow[x + 1] = srow[x + 1];
                    drow[x + 2] = srow[x];
                    drow[x + 3] = srow[x + 3];
                }
            }
            Some((scratch.as_ptr(), row_bytes as u32))
        }
        4 => {
            let total = row_bytes.checked_mul(h as usize)?;
            scratch.resize(total, 0);
            for y in 0..h as usize {
                let srow = std::slice::from_raw_parts(src.add(y * stride as usize), row_bytes);
                let drow = &mut scratch[y * row_bytes..(y + 1) * row_bytes];
                for x in (0..row_bytes).step_by(4) {
                    let a = srow[x + 3] as u32;
                    drow[x] = ((srow[x + 2] as u32 * a + 127) / 255) as u8;
                    drow[x + 1] = ((srow[x + 1] as u32 * a + 127) / 255) as u8;
                    drow[x + 2] = ((srow[x] as u32 * a + 127) / 255) as u8;
                    drow[x + 3] = a as u8;
                }
            }
            Some((scratch.as_ptr(), row_bytes as u32))
        }
        _ => None,
    }
}

#[inline]
fn bucket_dim_w(w: u32) -> u32 {
    ((w + 63) & !63).max(64)
}

#[inline]
fn bucket_dim_h(h: u32) -> u32 {
    ((h + 15) & !15).max(16)
}

struct PoolEntry {
    rt: usize,
    alloc_w: u32,
    alloc_h: u32,
    logical_w: u32,
    logical_h: u32,
    bucketed: bool,
    fmt: u32,
    content_hash: Option<u64>,
    vram_bytes: usize,
    bitmap: *mut c_void,
    stamp: u64,
}

struct ThreadBitmapPool {
    gen: u64,
    clock: u64,
    total_vram: usize,
    entries: Vec<PoolEntry>,
    scratch: Vec<u8>,
}

impl ThreadBitmapPool {
    fn new() -> Self {
        Self {
            gen: POOL_GEN.load(Ordering::Acquire),
            clock: 0,
            total_vram: 0,
            entries: Vec::with_capacity(MAX_POOL_ENTRIES),
            scratch: Vec::new(),
        }
    }

    unsafe fn clear(&mut self) {
        BUCKETED_BMPS.with(|s| s.borrow_mut().clear());
        for e in self.entries.drain(..) {
            com_release(e.bitmap);
        }
        self.total_vram = 0;
    }

    unsafe fn check_gen(&mut self) {
        let cur = POOL_GEN.load(Ordering::Acquire);
        if cur != self.gen {
            self.clear();
            self.gen = cur;
        }
    }

    unsafe fn evict_if_needed(&mut self, incoming_bytes: usize) {
        while (self.entries.len() >= MAX_POOL_ENTRIES
            || self.total_vram.saturating_add(incoming_bytes) > MAX_POOL_VRAM_BYTES)
            && !self.entries.is_empty()
        {
            let mut victim = 0usize;
            let mut best_stamp = u64::MAX;
            for (i, e) in self.entries.iter().enumerate() {
                if e.stamp < best_stamp {
                    best_stamp = e.stamp;
                    victim = i;
                }
            }
            let removed = self.entries.swap_remove(victim);
            self.total_vram = self.total_vram.saturating_sub(removed.vram_bytes);
            if removed.bucketed {
                BUCKETED_BMPS.with(|s| {
                    s.borrow_mut().remove(&(removed.bitmap as usize));
                });
            }
            com_release(removed.bitmap);
        }
    }

    unsafe fn try_acquire(
        &mut self,
        rt: *mut c_void,
        w: u32,
        h: u32,
        fmt: u32,
        stride: u32,
        pixel_data: *const u8,
        content_hash: Option<u64>,
        allow_bucket: bool,
    ) -> Option<(*mut c_void, u8)> {
        self.check_gen();
        let rt_key = rt as usize;

        if let Some(ch) = content_hash {
            for e in self.entries.iter_mut() {
                if e.rt == rt_key
                    && e.logical_w == w
                    && e.logical_h == h
                    && e.fmt == fmt
                    && e.content_hash == Some(ch)
                    && (!e.bucketed || allow_bucket)
                {
                    self.clock += 1;
                    e.stamp = self.clock;
                    com_add_ref(e.bitmap);
                    return Some((e.bitmap, 0));
                }
            }
        }

        if pixel_data.is_null() {
            return None;
        }

        let mut candidate: Option<(usize, bool)> = None;
        for (i, e) in self.entries.iter().enumerate() {
            if e.rt == rt_key
                && e.alloc_w == w
                && e.alloc_h == h
                && (!e.bucketed || allow_bucket)
                && com_is_exclusively_owned(e.bitmap)
            {
                candidate = Some((i, false));
                break;
            }
        }

        if candidate.is_none() && allow_bucket && (w > 64 || h > 32) && w <= 4096 && h <= 1024 {
            let bw = bucket_dim_w(w);
            let bh = bucket_dim_h(h);
            for (i, e) in self.entries.iter().enumerate() {
                if e.rt == rt_key
                    && e.bucketed
                    && e.alloc_w == bw
                    && e.alloc_h == bh
                    && com_is_exclusively_owned(e.bitmap)
                {
                    candidate = Some((i, true));
                    break;
                }
            }
        }

        if let Some((idx, is_bucket_reuse)) = candidate {
            if let Some((pbgra_ptr, pbgra_pitch)) =
                prepare_pbgra(w, h, fmt, stride, pixel_data, &mut self.scratch)
            {
                let bmp = self.entries[idx].bitmap;
                let hr = d2d_copy_from_memory_rect(bmp, w, h, pbgra_ptr, pbgra_pitch);
                if hr >= 0 {
                    self.clock += 1;
                    self.entries[idx].logical_w = w;
                    self.entries[idx].logical_h = h;
                    self.entries[idx].fmt = fmt;
                    self.entries[idx].content_hash = content_hash;
                    self.entries[idx].stamp = self.clock;
                    if self.entries[idx].bucketed {
                        BUCKETED_BMPS.with(|m| {
                            m.borrow_mut().insert(bmp as usize, (w as f32, h as f32));
                        });
                    }
                    com_add_ref(bmp);
                    return Some((bmp, if is_bucket_reuse { 2 } else { 1 }));
                } else {
                    let removed = self.entries.swap_remove(idx);
                    self.total_vram = self.total_vram.saturating_sub(removed.vram_bytes);
                    if removed.bucketed {
                        BUCKETED_BMPS.with(|s| {
                            s.borrow_mut().remove(&(removed.bitmap as usize));
                        });
                    }
                    com_release(removed.bitmap);
                }
            }
        }

        if allow_bucket && (w > 64 || h > 32) && w <= 4096 && h <= 1024 {
            let bw = bucket_dim_w(w);
            let bh = bucket_dim_h(h);
            if bw != w || bh != h {
                if let Some((pbgra_ptr, pbgra_pitch)) =
                    prepare_pbgra(w, h, fmt, stride, pixel_data, &mut self.scratch)
                {
                    let vtbl = *(rt as *const *const *const c_void);
                    let create_bmp: FnRtCreateBitmap = std::mem::transmute(*vtbl.add(4));
                    let props = D2D1BitmapProperties {
                        pixel_format: D2D1PixelFormat {
                            format: 87,    // DXGI_FORMAT_B8G8R8A8_UNORM
                            alpha_mode: 1, // D2D1_ALPHA_MODE_PREMULTIPLIED
                        },
                        dpi_x: 96.0,
                        dpi_y: 96.0,
                    };
                    let packed = (bw as u64) | ((bh as u64) << 32);
                    let mut bmp: *mut c_void = null_mut();
                    if create_bmp(rt, packed, null(), 0, &props, &mut bmp) >= 0 && !bmp.is_null() {
                        if d2d_copy_from_memory_rect(bmp, w, h, pbgra_ptr, pbgra_pitch) >= 0 {
                            BUCKETED_BMPS.with(|m| {
                                m.borrow_mut().insert(bmp as usize, (w as f32, h as f32));
                            });
                            self.store(rt_key, bw, bh, w, h, true, fmt, content_hash, bmp);
                            return Some((bmp, 3));
                        } else {
                            com_release(bmp);
                        }
                    }
                }
            }
        }

        None
    }

    unsafe fn store(
        &mut self,
        rt: usize,
        alloc_w: u32,
        alloc_h: u32,
        logical_w: u32,
        logical_h: u32,
        bucketed: bool,
        fmt: u32,
        content_hash: Option<u64>,
        bitmap: *mut c_void,
    ) {
        let vram_bytes = (alloc_w as usize)
            .saturating_mul(alloc_h as usize)
            .saturating_mul(4);
        if vram_bytes == 0 || vram_bytes > MAX_POOL_VRAM_BYTES / 4 {
            return;
        }
        self.evict_if_needed(vram_bytes);
        com_add_ref(bitmap);
        self.clock += 1;
        self.total_vram = self.total_vram.saturating_add(vram_bytes);
        self.entries.push(PoolEntry {
            rt,
            alloc_w,
            alloc_h,
            logical_w,
            logical_h,
            bucketed,
            fmt,
            content_hash,
            vram_bytes,
            bitmap,
            stamp: self.clock,
        });
    }
}

unsafe extern "system" fn hook_CreateD2DBitmap(
    this: *mut c_void,
    out_bitmap: *mut *mut c_void,
    rt_ptr: *mut *mut c_void,
) -> *mut *mut c_void {
    let tramp: FnCreateD2DBitmap =
        std::mem::transmute(TRAMP_CREATE_D2D_BITMAP.load(Ordering::Acquire));

    if crate::is_shutting_down() || this.is_null() || out_bitmap.is_null() || rt_ptr.is_null() || (*rt_ptr).is_null() {
        return tramp(this, out_bitmap, rt_ptr);
    }

    let base = this as *const u8;
    let w = *(base.add(0x48) as *const u32);
    let h = *(base.add(0x4C) as *const u32);
    let stride = *(base.add(0x50) as *const u32);
    let fmt = *(base.add(0x54) as *const u32);
    let pixel_data = *(base.add(0x58) as *const *const u8);
    let rt = *rt_ptr;

    if !crate::mods::drawbot_display_list::is_timeline_dc(rt) {
        return tramp(this, out_bitmap, rt_ptr);
    }

    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return tramp(this, out_bitmap, rt_ptr);
    }

    if crate::mods::gpu_timeline::is_capturing_audio_clip() {
        crate::mods::gpu_timeline::capture_audio_waveform(w, h, stride, pixel_data);
    }

    let buf_bytes = (stride as usize).saturating_mul(h as usize);
    let content_hash =
        if !pixel_data.is_null() && buf_bytes > 0 && buf_bytes <= MAX_CONTENT_HASH_BYTES {
            Some(hash_pixels(
                w,
                h,
                fmt,
                stride,
                std::slice::from_raw_parts(pixel_data, buf_bytes),
            ))
        } else {
            None
        };

    let allow_bucket = IN_DRAW_IMAGE.with(|c| c.get());
    let total = TOTAL_CALLS.fetch_add(1, Ordering::Relaxed) + 1;

    let acquired = TLS_POOL.with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            pool.try_acquire(rt, w, h, fmt, stride, pixel_data, content_hash, allow_bucket)
        } else {
            None
        }
    });

    if let Some((bmp, kind)) = acquired {
        *out_bitmap = bmp;
        com_release(rt);

        if kind != 3 {
            let ch = if kind == 0 {
                CONTENT_HITS.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                CONTENT_HITS.load(Ordering::Relaxed)
            };
            let pr = if kind == 1 || kind == 2 {
                POOL_REUSES.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                POOL_REUSES.load(Ordering::Relaxed)
            };
            let br = if kind == 2 {
                BUCKET_REUSES.fetch_add(1, Ordering::Relaxed) + 1
            } else {
                BUCKET_REUSES.load(Ordering::Relaxed)
            };
            let saved = ch + pr;
            if saved % 500 == 0 {
                let pct = (saved as f64 / total as f64) * 100.0;
                log_line(
                    "d2d_bitmap_pool",
                    &format!("avoided {saved}/{total} GPU allocs ({pct:.1}%: {ch} content, {pr} reuse [{br} bucketed])"),
                );
            }
        }
        return out_bitmap;
    }

    let ret = tramp(this, out_bitmap, rt_ptr);
    let created = *out_bitmap;
    if !created.is_null() {
        TLS_POOL.with(|cell| {
            if let Ok(mut pool) = cell.try_borrow_mut() {
                pool.store(rt as usize, w, h, w, h, false, fmt, content_hash, created);
            }
        });
    }
    ret
}

pub struct D2DBitmapPoolMod;

impl Mod for D2DBitmapPoolMod {
    fn id(&self) -> &'static str {
        "d2d_bitmap_pool"
    }

    fn name(&self) -> &'static str {
        "Direct2D Bucketed 64x16 VRAM Texture Pool & Content Cache (AOB)"
    }

    fn init(&self, ctx: &ModContext) -> Result<String, String> {
        let Some((text_base, text_len)) = ctx.text_section else {
            return Err("main module .text section not found".to_string());
        };
        unsafe {
            let Some(addr) = scan_region(text_base, text_len, SIG_CREATE_D2D_BITMAP) else {
                return Err("OSImageBufferInterface::CreateD2DBitmap AOB not found".to_string());
            };
            let page = alloc_trampoline_page();
            if page.is_null() {
                return Err("VirtualAlloc trampoline page failed".to_string());
            }
            if !install_inline_detour(
                addr,
                PROLOGUE_LEN,
                hook_CreateD2DBitmap as *const c_void,
                page,
                &TRAMP_CREATE_D2D_BITMAP,
            ) {
                return Err("inline detour installation failed".to_string());
            }
            let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
            Ok(format!(
                "CreateD2DBitmap(+0x{rva:X}), 512-slot / 256MB 64x16 bucketed VRAM pool"
            ))
        }
    }
}
