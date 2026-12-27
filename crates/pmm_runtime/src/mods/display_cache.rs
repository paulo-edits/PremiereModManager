#![allow(non_snake_case)]

use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::pe::hook_iat_all_modules;
use pmm_core::win32::*;
use pmm_core::{log_line, Mod, ModContext};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

#[derive(Clone)]
struct CacheEntry {
    dev_key: String,
    dev_num: DWORD,
    flags: DWORD,
    tick_ms: u64,
    ret: BOOL,
    bytes: Vec<u8>,
}

static ORIG_EDD_W: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static ORIG_EDD_A: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static CACHE_W: OnceLock<Mutex<Vec<CacheEntry>>> = OnceLock::new();
static CACHE_A: OnceLock<Mutex<Vec<CacheEntry>>> = OnceLock::new();
static TOTAL_CALLS: AtomicU64 = AtomicU64::new(0);
static CACHE_HITS: AtomicU64 = AtomicU64::new(0);

type FnEddW = unsafe extern "system" fn(*const u16, DWORD, *mut u8, DWORD) -> BOOL;
type FnEddA = unsafe extern "system" fn(*const u8, DWORD, *mut u8, DWORD) -> BOOL;

/// Invalidates cached display descriptors cleanly on `WM_DISPLAYCHANGE` / `WM_DPICHANGED`.
pub fn invalidate_display_cache() {
    if let Some(m) = CACHE_W.get() {
        if let Ok(mut g) = m.try_lock() {
            g.clear();
        }
    }
    if let Some(m) = CACHE_A.get() {
        if let Ok(mut g) = m.try_lock() {
            g.clear();
        }
    }
}

unsafe fn read_wstr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while len < 256 && *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
}

unsafe fn read_astr(p: *const u8) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut len = 0;
    while len < 256 && *p.add(len) != 0 {
        len += 1;
    }
    String::from_utf8_lossy(std::slice::from_raw_parts(p, len)).into_owned()
}

unsafe extern "system" fn hook_EnumDisplayDevicesW(
    lp_device: *const u16,
    dev_num: DWORD,
    lp_dd: *mut u8,
    flags: DWORD,
) -> BOOL {
    let orig: FnEddW = std::mem::transmute(ORIG_EDD_W.load(Ordering::Acquire));
    if lp_dd.is_null() {
        return orig(lp_device, dev_num, lp_dd, flags);
    }
    let cb = *(lp_dd as *const DWORD) as usize;
    if cb == 0 || cb > 2048 {
        return orig(lp_device, dev_num, lp_dd, flags);
    }

    let n = TOTAL_CALLS.fetch_add(1, Ordering::Relaxed) + 1;
    let key = read_wstr(lp_device);
    let now = tick_now();
    let cache = CACHE_W.get_or_init(|| Mutex::new(Vec::new()));

    if let Ok(g) = cache.try_lock() {
        if let Some(e) = g.iter().find(|e| {
            e.dev_num == dev_num
                && e.flags == flags
                && e.dev_key == key
                && e.bytes.len() == cb
                && now.saturating_sub(e.tick_ms) < 60_000
        }) {
            std::ptr::copy_nonoverlapping(e.bytes.as_ptr(), lp_dd, cb);
            let hits = CACHE_HITS.fetch_add(1, Ordering::Relaxed) + 1;
            if hits % 500 == 0 {
                log_line("display_cache", &format!("served {hits}/{n} calls from cache"));
            }
            return e.ret;
        }
    }

    let ret = orig(lp_device, dev_num, lp_dd, flags);
    if let Ok(mut g) = cache.try_lock() {
        let data = std::slice::from_raw_parts(lp_dd, cb).to_vec();
        if let Some(e) = g
            .iter_mut()
            .find(|e| e.dev_num == dev_num && e.flags == flags && e.dev_key == key)
        {
            e.tick_ms = now;
            e.ret = ret;
            e.bytes = data;
        } else if g.len() < 32 {
            g.push(CacheEntry {
                dev_key: key,
                dev_num,
                flags,
                tick_ms: now,
                ret,
                bytes: data,
            });
        }
    }
    ret
}

unsafe extern "system" fn hook_EnumDisplayDevicesA(
    lp_device: *const u8,
    dev_num: DWORD,
    lp_dd: *mut u8,
    flags: DWORD,
) -> BOOL {
    let orig: FnEddA = std::mem::transmute(ORIG_EDD_A.load(Ordering::Acquire));
    if lp_dd.is_null() {
        return orig(lp_device, dev_num, lp_dd, flags);
    }
    let cb = *(lp_dd as *const DWORD) as usize;
    if cb == 0 || cb > 2048 {
        return orig(lp_device, dev_num, lp_dd, flags);
    }

    TOTAL_CALLS.fetch_add(1, Ordering::Relaxed);
    let key = read_astr(lp_device);
    let now = tick_now();
    let cache = CACHE_A.get_or_init(|| Mutex::new(Vec::new()));

    if let Ok(g) = cache.try_lock() {
        if let Some(e) = g.iter().find(|e| {
            e.dev_num == dev_num
                && e.flags == flags
                && e.dev_key == key
                && e.bytes.len() == cb
                && now.saturating_sub(e.tick_ms) < 60_000
        }) {
            std::ptr::copy_nonoverlapping(e.bytes.as_ptr(), lp_dd, cb);
            CACHE_HITS.fetch_add(1, Ordering::Relaxed);
            return e.ret;
        }
    }

    let ret = orig(lp_device, dev_num, lp_dd, flags);
    if let Ok(mut g) = cache.try_lock() {
        let data = std::slice::from_raw_parts(lp_dd, cb).to_vec();
        if let Some(e) = g
            .iter_mut()
            .find(|e| e.dev_num == dev_num && e.flags == flags && e.dev_key == key)
        {
            e.tick_ms = now;
            e.ret = ret;
            e.bytes = data;
        } else if g.len() < 32 {
            g.push(CacheEntry {
                dev_key: key,
                dev_num,
                flags,
                tick_ms: now,
                ret,
                bytes: data,
            });
        }
    }
    ret
}

pub struct DisplayCacheMod;

impl Mod for DisplayCacheMod {
    fn id(&self) -> &'static str {
        "display_cache"
    }

    fn name(&self) -> &'static str {
        "Process-Wide EnumDisplayDevices Cache"
    }

    fn init(&self, ctx: &ModContext) -> Result<String, String> {
        unsafe {
            // 1. Prefer an inline detour on USER32.dll!EnumDisplayDevicesW so we also intercept
            //    calls from DWrite.dll / API-set / delay-load / GetProcAddress.
            let mut inline_w = false;
            let u32_name = wide("USER32.dll");
            let h_u32 = GetModuleHandleW(u32_name.as_ptr());
            if !h_u32.is_null() {
                let proc = GetProcAddress(h_u32, b"EnumDisplayDevicesW\0".as_ptr()) as *mut u8;
                if !proc.is_null() {
                    // Verify expected 16-byte position-independent prologue:
                    // push rbx; push rbp; push rsi; push rdi; push r14; push r15; sub rsp, imm32
                    let head = std::slice::from_raw_parts(proc, 12);
                    if head == [0x40, 0x53, 0x55, 0x56, 0x57, 0x41, 0x56, 0x41, 0x57, 0x48, 0x81, 0xEC] {
                        let page = alloc_trampoline_page();
                        if !page.is_null() {
                            inline_w = install_inline_detour(
                                proc,
                                16,
                                hook_EnumDisplayDevicesW as *const c_void,
                                page,
                                &ORIG_EDD_W,
                            );
                        }
                    }
                }
            }

            let w_mods = if inline_w {
                0
            } else {
                hook_iat_all_modules(
                    "USER32.dll",
                    "EnumDisplayDevicesW",
                    hook_EnumDisplayDevicesW as *mut c_void,
                    &ORIG_EDD_W,
                    ctx.dll_module,
                )
            };
            let a_mods = hook_iat_all_modules(
                "USER32.dll",
                "EnumDisplayDevicesA",
                hook_EnumDisplayDevicesA as *mut c_void,
                &ORIG_EDD_A,
                ctx.dll_module,
            );
            let w_desc = if inline_w {
                "inline-detoured USER32!EnumDisplayDevicesW (100% process-wide incl. DWrite)".to_string()
            } else {
                format!("IAT-patched EnumDisplayDevicesW in {w_mods} modules")
            };
            Ok(format!("{w_desc}, EnumDisplayDevicesA in {a_mods} modules"))
        }
    }
}
