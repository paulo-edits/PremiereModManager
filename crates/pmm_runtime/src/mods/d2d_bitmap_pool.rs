#![allow(non_snake_case)]

use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::{log_line, Mod, ModContext};
use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

// Unique 32-byte AOB signature verified against Adobe Premiere Pro 2027 `.text` (1 hit in 647 MB).
// Function: dvaui::drawbot::d2d::OSImageBufferInterface::CreateD2DBitmap(this, out_bitmap, rt_ptr)
// Prologue: 17 bytes, 100% position-independent.
const SIG_CREATE_D2D_BITMAP: &str =
    "4C 89 44 24 18 48 89 54 24 10 53 56 57 48 83 EC 30 49 8B F8 48 8B DA 33 C0 89 44 24 20 48 89 02";
const PROLOGUE_LEN: usize = 17;

const MAX_POOL_ENTRIES: usize = 192;
const MAX_POOL_VRAM_BYTES: usize = 64 * 1024 * 1024; // 64 MB hard VRAM cap
const MAX_CONTENT_HASH_BYTES: usize = 65_536; // full pixel hash for <= 64 KB bitmaps

type FnCreateD2DBitmap =
    unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut *mut c_void) -> *mut *mut c_void;
type FnComAddRef = unsafe extern "system" fn(*mut c_void) -> u32;
type FnComRelease = unsafe extern "system" fn(*mut c_void) -> u32;
// ID2D1Bitmap::CopyFromMemory (vtable[10] = +0x50)
type FnCopyFromMemory =
    unsafe extern "system" fn(*mut c_void, *const c_void, *const u8, u32) -> i32;

static TRAMP_CREATE_D2D_BITMAP: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static POOL_GEN: AtomicU64 = AtomicU64::new(1);
static TOTAL_CALLS: AtomicU64 = AtomicU64::new(0);
static CONTENT_HITS: AtomicU64 = AtomicU64::new(0);
static POOL_REUSES: AtomicU64 = AtomicU64::new(0);

pub fn invalidate_bitmap_pool() {
    POOL_GEN.fetch_add(1, Ordering::AcqRel);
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
unsafe fn d2d_copy_from_memory(bitmap: *mut c_void, data: *const u8, pitch: u32) -> i32 {
    let vtbl = *(bitmap as *const *const *const c_void);
    let f: FnCopyFromMemory = std::mem::transmute(*vtbl.add(10)); // +0x50
    f(bitmap, null(), data, pitch)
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
/// Returns `Some((ptr, pitch))` if supported, or `None` to fall back to WIC.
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
        // enum 7 = 32bppPBGRA — native Direct2D format, zero copy!
        7 => Some((src, stride)),
        // enum 3 = 32bppBGR (alpha = 0xFF)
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
        // enum 6 = 32bppBGRA (premultiply RGB by A)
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
        // enum 5 = 32bppPRGBA (swap R <-> B)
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
        // enum 4 = 32bppRGBA (swap R <-> B + premultiply)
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

struct PoolEntry {
    rt: usize,
    w: u32,
    h: u32,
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
            // Prefer evicting oldest exclusively-owned entry, else oldest entry overall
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
            com_release(removed.bitmap);
        }
    }

    /// Try Path A (exact content match) then Path B (reuse exclusively-owned VRAM texture via CopyFromMemory).
    unsafe fn try_acquire(
        &mut self,
        rt: usize,
        w: u32,
        h: u32,
        fmt: u32,
        stride: u32,
        pixel_data: *const u8,
        content_hash: Option<u64>,
    ) -> Option<(*mut c_void, bool)> {
        self.check_gen();

        // Path A: Content-addressable hit (identical pixels — zero alloc AND zero upload!)
        if let Some(ch) = content_hash {
            for e in self.entries.iter_mut() {
                if e.rt == rt && e.w == w && e.h == h && e.fmt == fmt && e.content_hash == Some(ch) {
                    self.clock += 1;
                    e.stamp = self.clock;
                    com_add_ref(e.bitmap);
                    return Some((e.bitmap, true));
                }
            }
        }

        // Path B: Size-matched VRAM texture pool (reuse any exclusively-owned bitmap via CopyFromMemory!)
        if !pixel_data.is_null() {
            let mut candidate: Option<usize> = None;
            for (i, e) in self.entries.iter().enumerate() {
                if e.rt == rt && e.w == w && e.h == h && com_is_exclusively_owned(e.bitmap) {
                    candidate = Some(i);
                    break;
                }
            }
            if let Some(idx) = candidate {
                if let Some((pbgra_ptr, pbgra_pitch)) =
                    prepare_pbgra(w, h, fmt, stride, pixel_data, &mut self.scratch)
                {
                    let bmp = self.entries[idx].bitmap;
                    let hr = d2d_copy_from_memory(bmp, pbgra_ptr, pbgra_pitch);
                    if hr >= 0 {
                        self.clock += 1;
                        self.entries[idx].fmt = fmt;
                        self.entries[idx].content_hash = content_hash;
                        self.entries[idx].stamp = self.clock;
                        com_add_ref(bmp);
                        return Some((bmp, false));
                    } else {
                        // Target likely lost/recreated; drop stale entry and fall back to trampoline
                        let removed = self.entries.swap_remove(idx);
                        self.total_vram = self.total_vram.saturating_sub(removed.vram_bytes);
                        com_release(removed.bitmap);
                    }
                }
            }
        }

        None
    }

    unsafe fn store(
        &mut self,
        rt: usize,
        w: u32,
        h: u32,
        fmt: u32,
        content_hash: Option<u64>,
        bitmap: *mut c_void,
    ) {
        let vram_bytes = (w as usize).saturating_mul(h as usize).saturating_mul(4);
        if vram_bytes == 0 || vram_bytes > MAX_POOL_VRAM_BYTES / 4 {
            return;
        }
        self.evict_if_needed(vram_bytes);
        com_add_ref(bitmap);
        self.clock += 1;
        self.total_vram = self.total_vram.saturating_add(vram_bytes);
        self.entries.push(PoolEntry {
            rt,
            w,
            h,
            fmt,
            content_hash,
            vram_bytes,
            bitmap,
            stamp: self.clock,
        });
    }
}

// Note: Do NOT call COM Release() inside TLS Drop — during ExitProcess, D2D1/D3D11
// may already be torn down, which triggers Adobe Crash Reporter on exit.
// Runtime LRU eviction and WM_DISPLAYCHANGE/WM_DPICHANGED still release COM refs cleanly.

thread_local! {
    static TLS_POOL: RefCell<ThreadBitmapPool> = RefCell::new(ThreadBitmapPool::new());
}

unsafe extern "system" fn hook_CreateD2DBitmap(
    this: *mut c_void,
    out_bitmap: *mut *mut c_void,
    rt_ptr: *mut *mut c_void,
) -> *mut *mut c_void {
    let tramp: FnCreateD2DBitmap =
        std::mem::transmute(TRAMP_CREATE_D2D_BITMAP.load(Ordering::Acquire));

    if this.is_null() || out_bitmap.is_null() || rt_ptr.is_null() || (*rt_ptr).is_null() {
        return tramp(this, out_bitmap, rt_ptr);
    }

    let base = this as *const u8;
    let w = *(base.add(0x48) as *const u32);
    let h = *(base.add(0x4C) as *const u32);
    let stride = *(base.add(0x50) as *const u32);
    let fmt = *(base.add(0x54) as *const u32);
    let pixel_data = *(base.add(0x58) as *const *const u8);
    let rt = *rt_ptr;

    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return tramp(this, out_bitmap, rt_ptr);
    }

    if crate::mods::gpu_timeline::is_capturing_audio_clip() {
        crate::mods::gpu_timeline::capture_audio_waveform(w, h, stride, pixel_data);
    }

    let buf_bytes = (stride as usize).saturating_mul(h as usize);
    let content_hash = if !pixel_data.is_null() && buf_bytes > 0 && buf_bytes <= MAX_CONTENT_HASH_BYTES {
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

    let total = TOTAL_CALLS.fetch_add(1, Ordering::Relaxed) + 1;

    let acquired = TLS_POOL.with(|cell| {
        if let Ok(mut pool) = cell.try_borrow_mut() {
            pool.try_acquire(rt as usize, w, h, fmt, stride, pixel_data, content_hash)
        } else {
            None
        }
    });

    if let Some((bmp, is_content_hit)) = acquired {
        *out_bitmap = bmp;
        // Original function consumes the caller's com_ptr<ID2D1RenderTarget> in *rt_ptr
        com_release(rt);

        let ch = if is_content_hit {
            CONTENT_HITS.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            CONTENT_HITS.load(Ordering::Relaxed)
        };
        let pr = if !is_content_hit {
            POOL_REUSES.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            POOL_REUSES.load(Ordering::Relaxed)
        };
        let saved = ch + pr;
        if saved % 250 == 0 {
            let pct = (saved as f64 / total as f64) * 100.0;
            log_line(
                "d2d_bitmap_pool",
                &format!("avoided {saved}/{total} GPU allocs ({pct:.1}%: {ch} content-hits, {pr} VRAM-reuses)"),
            );
        }
        return out_bitmap;
    }

    // Cache/pool miss: let Premiere create the ID2D1Bitmap, then retain a ref in our pool
    let ret = tramp(this, out_bitmap, rt_ptr);
    let created = *out_bitmap;
    if !created.is_null() {
        TLS_POOL.with(|cell| {
            if let Ok(mut pool) = cell.try_borrow_mut() {
                pool.store(rt as usize, w, h, fmt, content_hash, created);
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
        "Direct2D ID2D1Bitmap Content Cache & VRAM Texture Pool (AOB)"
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
                "CreateD2DBitmap(+0x{rva:X}), 192-slot / 64MB VRAM pool + content cache"
            ))
        }
    }
}
