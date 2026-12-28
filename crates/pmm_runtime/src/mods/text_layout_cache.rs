#![allow(non_snake_case)]

use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::win32::*;
use pmm_core::{log_line, Mod, ModContext};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

// Unique 32-byte AOB signatures verified against Adobe Premiere Pro 2027 `.text` (1 hit each in 647 MB).
// 1. CreateTextLayoutWithTnum(out_layout, text, len, text_format, max_w, max_h) — 15B prologue
const SIG_CREATE_TEXT_LAYOUT: &str =
    "48 89 5C 24 10 48 89 6C 24 18 48 89 4C 24 08 56 57 41 56 48 83 EC 60 49 8B E9 41 8B F8 48 8B F2";
const PROLOGUE_CREATE_LAYOUT: usize = 15;

// 2. MeasureString(drawbot_font, text, len) -> f32 — 15B prologue
const SIG_MEASURE_STRING: &str =
    "40 53 55 56 57 48 83 EC 78 C5 F8 29 74 24 60 C5 F8 29 7C 24 50 41 8B F0 48 8B EA 48 8B D9 44 8B";
const PROLOGUE_MEASURE_STRING: usize = 15;

const LAYOUT_SETS: usize = 1024; // 1024 x 4-way = 4,096 cached IDWriteTextLayout*
const MEASURE_SETS: usize = 4096; // 4096 x 4-way = 16,384 cached f32 widths
const WAYS: usize = 4;
const MAX_CACHED_CHARS: usize = 256;

type FnCreateTextLayout = unsafe extern "system" fn(
    *mut *mut c_void, // out_layout
    *const u16,       // text
    i32,              // len (< 0 => null-terminated)
    *mut c_void,      // IDWriteTextFormat*
    f32,              // max_width
    f32,              // max_height
) -> *mut *mut c_void;

type FnMeasureString = unsafe extern "system" fn(*mut c_void, *const u16, i32) -> f32;
type FnCreateRenderingParams = unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32;
type FnCreateMonitorRenderingParams =
    unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32;
type FnDWriteCreateFactory =
    unsafe extern "system" fn(u32, *const Guid, *mut *mut c_void) -> i32;

type FnComAddRef = unsafe extern "system" fn(*mut c_void) -> u32;
type FnComRelease = unsafe extern "system" fn(*mut c_void) -> u32;
type FnGetU32 = unsafe extern "system" fn(*mut c_void) -> u32;
type FnGetF32 = unsafe extern "system" fn(*mut c_void) -> f32;

#[repr(C)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

// IID_IDWriteFactory: b859ee5a-d838-4b5b-a2e8-1adc7d93db48
const IID_IDWRITE_FACTORY: Guid = Guid {
    data1: 0xb859_ee5a,
    data2: 0xd838,
    data3: 0x4b5b,
    data4: [0xa2, 0xe8, 0x1a, 0xdc, 0x7d, 0x93, 0xdb, 0x48],
};

static TRAMP_CREATE_TEXT_LAYOUT: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static TRAMP_MEASURE_STRING: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_CREATE_RENDERING_PARAMS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_CREATE_MONITOR_RENDERING_PARAMS: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

static CACHE_GEN: AtomicU64 = AtomicU64::new(1);
static LAYOUT_CALLS: AtomicU64 = AtomicU64::new(0);
static LAYOUT_HITS: AtomicU64 = AtomicU64::new(0);
static MEASURE_CALLS: AtomicU64 = AtomicU64::new(0);
static MEASURE_HITS: AtomicU64 = AtomicU64::new(0);
static RPARAMS_CALLS: AtomicU64 = AtomicU64::new(0);
static RPARAMS_HITS: AtomicU64 = AtomicU64::new(0);

struct RParamsEntry {
    monitor: usize, // 0 for default CreateRenderingParams
    params: usize,  // *mut c_void (IDWriteRenderingParams*)
}

static RPARAMS_CACHE: OnceLock<Mutex<Vec<RParamsEntry>>> = OnceLock::new();

pub fn invalidate_text_layout_cache() {
    CACHE_GEN.fetch_add(1, Ordering::AcqRel);
    if let Some(m) = RPARAMS_CACHE.get() {
        if let Ok(mut g) = m.try_lock() {
            unsafe {
                for e in g.drain(..) {
                    com_release(e.params as *mut c_void);
                }
            }
        }
    }
}

/// Synchronously releases all cached IDWriteTextLayout & IDWriteRenderingParams refs on the UI thread.
pub unsafe fn release_all_now() {
    invalidate_text_layout_cache();
    let _ = TLS_LAYOUT.try_with(|cell| {
        if let Ok(mut c) = cell.try_borrow_mut() {
            c.clear();
        }
    });
}

#[inline]
unsafe fn com_add_ref(obj: *mut c_void) {
    if !obj.is_null() {
        let vtbl = *(obj as *const *const *const c_void);
        let f: FnComAddRef = std::mem::transmute(*vtbl.add(1)); // IUnknown::AddRef (+0x08)
        f(obj);
    }
}

#[inline]
unsafe fn com_release(obj: *mut c_void) {
    if !obj.is_null() {
        let vtbl = *(obj as *const *const *const c_void);
        let f: FnComRelease = std::mem::transmute(*vtbl.add(2)); // IUnknown::Release (+0x10)
        f(obj);
    }
}

#[inline]
unsafe fn format_fingerprint(fmt: *mut c_void) -> (u32, u32, u32) {
    let vtbl = *(fmt as *const *const *const c_void);
    let get_align: FnGetU32 = std::mem::transmute(*vtbl.add(11)); // +0x58
    let get_wrap: FnGetU32 = std::mem::transmute(*vtbl.add(13)); // +0x68
    let get_size: FnGetF32 = std::mem::transmute(*vtbl.add(25)); // +0xC8
    (get_size(fmt).to_bits(), get_align(fmt), get_wrap(fmt))
}

#[inline]
fn fnv1a_hash(
    a: usize,
    b: u32,
    c: u32,
    d: u32,
    e: u32,
    f: u32,
    text: &[u16],
) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    let mix = |h: &mut u64, v: u64| {
        *h ^= v;
        *h = h.wrapping_mul(0x100000001b3);
    };
    mix(&mut h, a as u64);
    mix(&mut h, ((b as u64) << 32) | (c as u64));
    mix(&mut h, ((d as u64) << 32) | (e as u64));
    mix(&mut h, ((f as u64) << 32) | (text.len() as u64));
    for &ch in text {
        mix(&mut h, ch as u64);
    }
    h
}

// ---------- 1. IDWriteFactory::Create[Monitor]RenderingParams Cache ----------

unsafe extern "system" fn hook_CreateRenderingParams(
    this: *mut c_void,
    out_params: *mut *mut c_void,
) -> i32 {
    let orig: FnCreateRenderingParams =
        std::mem::transmute(ORIG_CREATE_RENDERING_PARAMS.load(Ordering::Acquire));
    if crate::is_shutting_down() || out_params.is_null() {
        return orig(this, out_params);
    }
    let total = RPARAMS_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let cache = RPARAMS_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(g) = cache.try_lock() {
        if let Some(e) = g.iter().find(|e| e.monitor == 0) {
            let p = e.params as *mut c_void;
            com_add_ref(p);
            *out_params = p;
            let hits = RPARAMS_HITS.fetch_add(1, Ordering::Relaxed) + 1;
            if hits % 1_000 == 0 {
                log_line(
                    "text_layout_cache",
                    &format!("RenderingParams cache served {hits}/{total} calls"),
                );
            }
            return 0; // S_OK
        }
    }
    let hr = orig(this, out_params);
    if hr >= 0 && !(*out_params).is_null() {
        if let Ok(mut g) = cache.try_lock() {
            if !g.iter().any(|e| e.monitor == 0) && g.len() < 16 {
                let p = *out_params;
                com_add_ref(p);
                g.push(RParamsEntry {
                    monitor: 0,
                    params: p as usize,
                });
            }
        }
    }
    hr
}

unsafe extern "system" fn hook_CreateMonitorRenderingParams(
    this: *mut c_void,
    monitor: *mut c_void,
    out_params: *mut *mut c_void,
) -> i32 {
    let orig: FnCreateMonitorRenderingParams =
        std::mem::transmute(ORIG_CREATE_MONITOR_RENDERING_PARAMS.load(Ordering::Acquire));
    if crate::is_shutting_down() || out_params.is_null() {
        return orig(this, monitor, out_params);
    }
    let key = (monitor as usize).max(1);
    let total = RPARAMS_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let cache = RPARAMS_CACHE.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(g) = cache.try_lock() {
        if let Some(e) = g.iter().find(|e| e.monitor == key) {
            let p = e.params as *mut c_void;
            com_add_ref(p);
            *out_params = p;
            let hits = RPARAMS_HITS.fetch_add(1, Ordering::Relaxed) + 1;
            if hits % 1_000 == 0 {
                log_line(
                    "text_layout_cache",
                    &format!("RenderingParams cache served {hits}/{total} calls"),
                );
            }
            return 0; // S_OK
        }
    }
    let hr = orig(this, monitor, out_params);
    if hr >= 0 && !(*out_params).is_null() {
        if let Ok(mut g) = cache.try_lock() {
            if !g.iter().any(|e| e.monitor == key) && g.len() < 16 {
                let p = *out_params;
                com_add_ref(p);
                g.push(RParamsEntry {
                    monitor: key,
                    params: p as usize,
                });
            }
        }
    }
    hr
}

unsafe fn patch_dwrite_factory_vtable() -> bool {
    let dll_w = wide("DWrite.dll");
    let h_dw = GetModuleHandleW(dll_w.as_ptr());
    if h_dw.is_null() {
        return false;
    }
    let proc = GetProcAddress(h_dw, b"DWriteCreateFactory\0".as_ptr());
    if proc.is_null() {
        return false;
    }
    let create_factory: FnDWriteCreateFactory = std::mem::transmute(proc);
    let mut factory: *mut c_void = null_mut();
    // 0 = DWRITE_FACTORY_TYPE_SHARED
    let hr = create_factory(0, &IID_IDWRITE_FACTORY, &mut factory);
    if hr < 0 || factory.is_null() {
        return false;
    }
    let vtbl = *(factory as *const *mut *mut c_void);
    let slot10 = vtbl.add(10); // CreateRenderingParams (+0x50)
    let slot11 = vtbl.add(11); // CreateMonitorRenderingParams (+0x58)

    let mut old_prot: DWORD = 0;
    let ok = VirtualProtect(slot10 as *mut c_void, 16, PAGE_READWRITE, &mut old_prot) != 0;
    if ok {
        let orig10 = *slot10;
        let orig11 = *slot11;
        ORIG_CREATE_RENDERING_PARAMS.store(orig10, Ordering::Release);
        ORIG_CREATE_MONITOR_RENDERING_PARAMS.store(orig11, Ordering::Release);
        *slot10 = hook_CreateRenderingParams as *mut c_void;
        *slot11 = hook_CreateMonitorRenderingParams as *mut c_void;
        let mut tmp: DWORD = 0;
        VirtualProtect(slot10 as *mut c_void, 16, old_prot, &mut tmp);
    }
    com_release(factory);
    ok
}

// ---------- 2. MeasureString 16,384-entry TLS Float Cache ----------

#[derive(Default)]
struct MeasureEntry {
    hash: u64,
    font: usize,
    size_bits: u32,
    align: u32,
    wrap: u32,
    text: Vec<u16>,
    width: f32,
    stamp: u64,
}

struct ThreadMeasureCache {
    gen: u64,
    clock: u64,
    sets: Vec<[MeasureEntry; WAYS]>,
}

impl ThreadMeasureCache {
    fn new() -> Self {
        let mut sets = Vec::with_capacity(MEASURE_SETS);
        for _ in 0..MEASURE_SETS {
            sets.push([
                MeasureEntry::default(),
                MeasureEntry::default(),
                MeasureEntry::default(),
                MeasureEntry::default(),
            ]);
        }
        Self {
            gen: CACHE_GEN.load(Ordering::Acquire),
            clock: 0,
            sets,
        }
    }

    fn check_gen(&mut self) {
        let cur = CACHE_GEN.load(Ordering::Acquire);
        if cur != self.gen {
            for set in &mut self.sets {
                for e in set.iter_mut() {
                    e.stamp = 0;
                    e.font = 0;
                }
            }
            self.gen = cur;
        }
    }

    #[inline]
    fn lookup(
        &mut self,
        hash: u64,
        font: usize,
        size_bits: u32,
        align: u32,
        wrap: u32,
        text: &[u16],
    ) -> Option<f32> {
        self.check_gen();
        let set = &mut self.sets[(hash as usize) & (MEASURE_SETS - 1)];
        for e in set.iter_mut() {
            if e.stamp != 0
                && e.hash == hash
                && e.font == font
                && e.size_bits == size_bits
                && e.align == align
                && e.wrap == wrap
                && e.text.as_slice() == text
            {
                self.clock += 1;
                e.stamp = self.clock;
                return Some(e.width);
            }
        }
        None
    }

    fn insert(
        &mut self,
        hash: u64,
        font: usize,
        size_bits: u32,
        align: u32,
        wrap: u32,
        text: &[u16],
        width: f32,
    ) {
        let set = &mut self.sets[(hash as usize) & (MEASURE_SETS - 1)];
        let mut victim = 0usize;
        let mut min_stamp = u64::MAX;
        for (i, e) in set.iter().enumerate() {
            if e.stamp == 0 {
                victim = i;
                break;
            }
            if e.stamp < min_stamp {
                min_stamp = e.stamp;
                victim = i;
            }
        }
        let e = &mut set[victim];
        self.clock += 1;
        e.hash = hash;
        e.font = font;
        e.size_bits = size_bits;
        e.align = align;
        e.wrap = wrap;
        e.text.clear();
        e.text.extend_from_slice(text);
        e.width = width;
        e.stamp = self.clock;
    }
}

struct CharAdvanceCache {
    gen: u64,
    tables: HashMap<(usize, u32), [f32; 128]>,
}

impl CharAdvanceCache {
    fn new() -> Self {
        Self {
            gen: CACHE_GEN.load(Ordering::Acquire),
            tables: HashMap::with_capacity(32),
        }
    }

    fn check_gen(&mut self) {
        let cur = CACHE_GEN.load(Ordering::Acquire);
        if cur != self.gen {
            self.tables.clear();
            self.gen = cur;
        }
    }
}

thread_local! {
    static TLS_MEASURE: RefCell<ThreadMeasureCache> = RefCell::new(ThreadMeasureCache::new());
    static TLS_CHAR_ADV: RefCell<CharAdvanceCache> = RefCell::new(CharAdvanceCache::new());
    static TLS_KNOWN_FMTS: RefCell<(u64, HashSet<usize>)> = RefCell::new((0, HashSet::with_capacity(64)));
}

#[inline]
fn register_known_text_format(fmt: usize) {
    if fmt < 0x10000 || (fmt & 7) != 0 || fmt >= 0x0000_7FFF_FFFF_0000 {
        return;
    }
    let cur = CACHE_GEN.load(Ordering::Acquire);
    let _ = TLS_KNOWN_FMTS.try_with(|cell| {
        if let Ok(mut g) = cell.try_borrow_mut() {
            if g.0 != cur {
                g.1.clear();
                g.0 = cur;
            }
            if g.1.len() < 512 {
                g.1.insert(fmt);
            }
        }
    });
}

#[inline]
fn is_known_text_format(fmt: usize) -> bool {
    if fmt < 0x10000 || (fmt & 7) != 0 || fmt >= 0x0000_7FFF_FFFF_0000 {
        return false;
    }
    let cur = CACHE_GEN.load(Ordering::Acquire);
    TLS_KNOWN_FMTS
        .try_with(|cell| {
            if let Ok(mut g) = cell.try_borrow_mut() {
                if g.0 != cur {
                    g.1.clear();
                    g.0 = cur;
                    return false;
                }
                g.1.contains(&fmt)
            } else {
                false
            }
        })
        .unwrap_or(false)
}

#[inline]
fn is_tabular_timecode(slice: &[u16]) -> bool {
    !slice.is_empty()
        && slice
            .iter()
            .all(|&c| matches!(c, 0x30..=0x39 | 0x3A | 0x3B | 0x2E | 0x2D | 0x20))
}

unsafe fn fast_tabular_measure(
    tramp: FnMeasureString,
    font: *mut c_void,
    fmt: *mut c_void,
    size_bits: u32,
    slice: &[u16],
) -> f32 {
    let key = (fmt as usize, size_bits);
    let mut sum = 0.0f32;
    let mut missing = [0u16; 16];
    let mut n_missing = 0usize;

    let fast = TLS_CHAR_ADV.with(|cell| {
        if let Ok(mut adv) = cell.try_borrow_mut() {
            adv.check_gen();
            if let Some(tbl) = adv.tables.get(&key) {
                for &ch in slice {
                    let w = tbl[ch as usize];
                    if w < 0.0 {
                        if n_missing < missing.len() && !missing[..n_missing].contains(&ch) {
                            missing[n_missing] = ch;
                            n_missing += 1;
                        }
                    } else {
                        sum += w;
                    }
                }
                return n_missing == 0;
            }
            for &ch in slice {
                if n_missing < missing.len() && !missing[..n_missing].contains(&ch) {
                    missing[n_missing] = ch;
                    n_missing += 1;
                }
            }
        }
        false
    });

    if fast {
        return sum;
    }

    let mut measured = [(0u16, 0.0f32); 16];
    for i in 0..n_missing {
        let ch = missing[i];
        let buf = [ch, 0u16];
        let w = tramp(font, buf.as_ptr(), 1);
        measured[i] = (ch, if w.is_finite() && w >= 0.0 { w } else { 0.0 });
    }

    TLS_CHAR_ADV.with(|cell| {
        if let Ok(mut adv) = cell.try_borrow_mut() {
            if adv.tables.len() >= 64 {
                adv.tables.clear();
            }
            let tbl = adv.tables.entry(key).or_insert([-1.0f32; 128]);
            for &(ch, w) in &measured[..n_missing] {
                tbl[ch as usize] = w;
            }
            let mut total = 0.0f32;
            for &ch in slice {
                let w = tbl[ch as usize];
                if w < 0.0 {
                    return None;
                }
                total += w;
            }
            Some(total)
        } else {
            None
        }
    })
    .unwrap_or_else(|| tramp(font, slice.as_ptr(), slice.len() as i32))
}

unsafe extern "system" fn hook_MeasureString(
    font: *mut c_void,
    text: *const u16,
    len: i32,
) -> f32 {
    let tramp: FnMeasureString = std::mem::transmute(TRAMP_MEASURE_STRING.load(Ordering::Acquire));
    if crate::is_shutting_down() || font.is_null() || text.is_null() {
        return tramp(font, text, len);
    }
    let fmt = *((font as *const u8).add(0x58) as *const *mut c_void);
    // Validate fmt was genuinely seen as an IDWriteTextFormat* in CreateTextLayout:
    // some non-DWrite/teardown font objects store non-pointer values (e.g. 0x7) at +0x58!
    if !is_known_text_format(fmt as usize) {
        return tramp(font, text, len);
    }

    let actual_len = if len < 0 {
        let mut n = 0usize;
        while n <= MAX_CACHED_CHARS && *text.add(n) != 0 {
            n += 1;
        }
        n
    } else {
        len as usize
    };
    if actual_len > MAX_CACHED_CHARS {
        return tramp(font, text, len);
    }

    let slice = std::slice::from_raw_parts(text, actual_len);
    let (size_bits, align, wrap) = format_fingerprint(fmt);
    let total = MEASURE_CALLS.fetch_add(1, Ordering::Relaxed) + 1;

    // Tabular timecodes (0-9:;. -) are 100% pixel-exact via cached char advances (zero kerning)
    if is_tabular_timecode(slice) {
        let w = fast_tabular_measure(tramp, font, fmt, size_bits, slice);
        let hits = MEASURE_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if hits % 10_000 == 0 {
            let pct = (hits as f64 / total as f64) * 100.0;
            log_line(
                "text_layout_cache",
                &format!("MeasureString cache served {hits}/{total} ({pct:.1}% hit rate)"),
            );
        }
        return w;
    }

    // Key by IDWriteTextFormat* (stable COM object), NOT the temporary DrawbotFont* wrapper!
    let hash = fnv1a_hash(fmt as usize, size_bits, align, wrap, 0, 0, slice);

    let hit = TLS_MEASURE.with(|cell| {
        if let Ok(mut c) = cell.try_borrow_mut() {
            c.lookup(hash, fmt as usize, size_bits, align, wrap, slice)
        } else {
            None
        }
    });

    if let Some(w) = hit {
        let hits = MEASURE_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if hits % 10_000 == 0 {
            let pct = (hits as f64 / total as f64) * 100.0;
            log_line(
                "text_layout_cache",
                &format!("MeasureString cache served {hits}/{total} ({pct:.1}% hit rate)"),
            );
        }
        return w;
    }

    let w = tramp(font, text, len);
    TLS_MEASURE.with(|cell| {
        if let Ok(mut c) = cell.try_borrow_mut() {
            c.insert(hash, fmt as usize, size_bits, align, wrap, slice, w);
        }
    });
    w
}

// ---------- 3. CreateTextLayoutWithTnum 4,096-entry TLS COM Cache ----------

struct LayoutEntry {
    hash: u64,
    fmt: *mut c_void,
    size_bits: u32,
    align: u32,
    wrap: u32,
    mw_bits: u32,
    mh_bits: u32,
    text: Vec<u16>,
    layout: *mut c_void,
    stamp: u64,
}

impl Default for LayoutEntry {
    fn default() -> Self {
        Self {
            hash: 0,
            fmt: null_mut(),
            size_bits: 0,
            align: 0,
            wrap: 0,
            mw_bits: 0,
            mh_bits: 0,
            text: Vec::new(),
            layout: null_mut(),
            stamp: 0,
        }
    }
}

struct ThreadLayoutCache {
    gen: u64,
    clock: u64,
    sets: Vec<[LayoutEntry; WAYS]>,
}

impl ThreadLayoutCache {
    fn new() -> Self {
        let mut sets = Vec::with_capacity(LAYOUT_SETS);
        for _ in 0..LAYOUT_SETS {
            sets.push([
                LayoutEntry::default(),
                LayoutEntry::default(),
                LayoutEntry::default(),
                LayoutEntry::default(),
            ]);
        }
        Self {
            gen: CACHE_GEN.load(Ordering::Acquire),
            clock: 0,
            sets,
        }
    }

    unsafe fn clear(&mut self) {
        for set in &mut self.sets {
            for e in set.iter_mut() {
                if !e.layout.is_null() {
                    com_release(e.layout);
                    e.layout = null_mut();
                }
                if !e.fmt.is_null() {
                    com_release(e.fmt);
                    e.fmt = null_mut();
                }
                e.text.clear();
                e.stamp = 0;
            }
        }
    }

    unsafe fn check_gen(&mut self) {
        let cur = CACHE_GEN.load(Ordering::Acquire);
        if cur != self.gen {
            self.clear();
            self.gen = cur;
        }
    }

    #[inline]
    unsafe fn lookup(
        &mut self,
        hash: u64,
        fmt: *mut c_void,
        size_bits: u32,
        align: u32,
        wrap: u32,
        mw_bits: u32,
        mh_bits: u32,
        text: &[u16],
    ) -> Option<*mut c_void> {
        self.check_gen();
        let set = &mut self.sets[(hash as usize) & (LAYOUT_SETS - 1)];
        for e in set.iter_mut() {
            if !e.layout.is_null()
                && e.hash == hash
                && e.fmt == fmt
                && e.size_bits == size_bits
                && e.align == align
                && e.wrap == wrap
                && e.mw_bits == mw_bits
                && e.mh_bits == mh_bits
                && e.text.as_slice() == text
            {
                self.clock += 1;
                e.stamp = self.clock;
                com_add_ref(e.layout);
                return Some(e.layout);
            }
        }
        None
    }

    unsafe fn insert(
        &mut self,
        hash: u64,
        fmt: *mut c_void,
        size_bits: u32,
        align: u32,
        wrap: u32,
        mw_bits: u32,
        mh_bits: u32,
        text: &[u16],
        layout: *mut c_void,
    ) {
        let set = &mut self.sets[(hash as usize) & (LAYOUT_SETS - 1)];
        let mut victim = 0usize;
        let mut min_stamp = u64::MAX;
        for (i, e) in set.iter().enumerate() {
            if e.layout.is_null() {
                victim = i;
                break;
            }
            if e.stamp < min_stamp {
                min_stamp = e.stamp;
                victim = i;
            }
        }
        let e = &mut set[victim];
        if !e.layout.is_null() {
            com_release(e.layout);
        }
        if !e.fmt.is_null() {
            com_release(e.fmt);
        }
        com_add_ref(layout);
        com_add_ref(fmt);
        self.clock += 1;
        e.hash = hash;
        e.fmt = fmt;
        e.size_bits = size_bits;
        e.align = align;
        e.wrap = wrap;
        e.mw_bits = mw_bits;
        e.mh_bits = mh_bits;
        e.text.clear();
        e.text.extend_from_slice(text);
        e.layout = layout;
        e.stamp = self.clock;
    }
}

// Note: Do NOT call COM Release() inside TLS Drop — during ExitProcess, DWrite/COM
// may already be uninitialized or unloaded, which triggers Adobe Crash Reporter on exit.
// Runtime LRU eviction and WM_DISPLAYCHANGE/WM_DPICHANGED still release COM refs cleanly.

thread_local! {
    static TLS_LAYOUT: RefCell<ThreadLayoutCache> = RefCell::new(ThreadLayoutCache::new());
}

unsafe extern "system" fn hook_CreateTextLayout(
    out_layout: *mut *mut c_void,
    text: *const u16,
    len: i32,
    text_format: *mut c_void,
    max_width: f32,
    max_height: f32,
) -> *mut *mut c_void {
    let tramp: FnCreateTextLayout =
        std::mem::transmute(TRAMP_CREATE_TEXT_LAYOUT.load(Ordering::Acquire));

    if crate::is_shutting_down() || out_layout.is_null() || text.is_null() || text_format.is_null() {
        return tramp(out_layout, text, len, text_format, max_width, max_height);
    }

    let actual_len = if len < 0 {
        let mut n = 0usize;
        while n <= MAX_CACHED_CHARS && *text.add(n) != 0 {
            n += 1;
        }
        n
    } else {
        len as usize
    };

    if actual_len > MAX_CACHED_CHARS {
        return tramp(out_layout, text, len, text_format, max_width, max_height);
    }

    let slice = std::slice::from_raw_parts(text, actual_len);
    crate::mods::gpu_timeline::capture_clip_name(slice);
    register_known_text_format(text_format as usize);
    let (size_bits, align, wrap) = format_fingerprint(text_format);
    let (mw_bits, mh_bits) = if wrap == 1 || max_width >= 10_000.0 {
        (0u32, 0u32)
    } else {
        (max_width.to_bits(), max_height.to_bits())
    };
    let hash = fnv1a_hash(
        text_format as usize,
        size_bits,
        align,
        wrap,
        mw_bits,
        mh_bits,
        slice,
    );

    let total = LAYOUT_CALLS.fetch_add(1, Ordering::Relaxed) + 1;

    let hit = TLS_LAYOUT.with(|cell| {
        if let Ok(mut cache) = cell.try_borrow_mut() {
            cache.lookup(
                hash,
                text_format,
                size_bits,
                align,
                wrap,
                mw_bits,
                mh_bits,
                slice,
            )
        } else {
            None
        }
    });

    if let Some(cached) = hit {
        *out_layout = cached;
        let hits = LAYOUT_HITS.fetch_add(1, Ordering::Relaxed) + 1;
        if hits % 5_000 == 0 {
            let pct = (hits as f64 / total as f64) * 100.0;
            log_line(
                "text_layout_cache",
                &format!("CreateTextLayout cache served {hits}/{total} ({pct:.1}% hit rate)"),
            );
        }
        return out_layout;
    }

    let ret = tramp(out_layout, text, len, text_format, max_width, max_height);
    let created = *out_layout;
    if !created.is_null() {
        TLS_LAYOUT.with(|cell| {
            if let Ok(mut cache) = cell.try_borrow_mut() {
                cache.insert(
                    hash,
                    text_format,
                    size_bits,
                    align,
                    wrap,
                    mw_bits,
                    mh_bits,
                    slice,
                    created,
                );
            }
        });
    }
    ret
}

pub struct TextLayoutCacheMod;

impl Mod for TextLayoutCacheMod {
    fn id(&self) -> &'static str {
        "text_layout_cache"
    }

    fn name(&self) -> &'static str {
        "DirectWrite TextLayout, MeasureString & RenderingParams Cache"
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

            let mut parts = Vec::new();

            if patch_dwrite_factory_vtable() {
                parts.push("IDWriteFactory::Create[Monitor]RenderingParams (COM vtable)".to_string());
            }

            if let Some(addr) = scan_region(text_base, text_len, SIG_MEASURE_STRING) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_MEASURE_STRING,
                    hook_MeasureString as *const c_void,
                    page,
                    &TRAMP_MEASURE_STRING,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    parts.push(format!("MeasureString(+0x{rva:X}, 16K LRU)"));
                }
            }

            if let Some(addr) = scan_region(text_base, text_len, SIG_CREATE_TEXT_LAYOUT) {
                if install_inline_detour(
                    addr,
                    PROLOGUE_CREATE_LAYOUT,
                    hook_CreateTextLayout as *const c_void,
                    page.add(128),
                    &TRAMP_CREATE_TEXT_LAYOUT,
                ) {
                    let rva = (addr as usize).saturating_sub(ctx.main_module as usize);
                    parts.push(format!("CreateTextLayout(+0x{rva:X}, 4K LRU)"));
                }
            }

            if parts.is_empty() {
                Err("no DirectWrite hooks could be installed".to_string())
            } else {
                Ok(parts.join(", "))
            }
        }
    }
}
