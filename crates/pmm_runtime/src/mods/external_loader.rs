//! Loads external plugin DLLs declared in `mods/<id>/mod.json` (`"type": "external"`).
//! Passes a stable C ABI `PmmHostApi` (v1) to each plugin's `pmm_mod_init` entrypoint.

use pmm_core::aob::scan_region;
use pmm_core::detour::{alloc_trampoline_page, install_inline_detour};
use pmm_core::manifest::{discover_mods, PmmHostApi, PMM_HOST_API_VERSION};
use pmm_core::win32::{wide, GetProcAddress, LoadLibraryW};
use pmm_core::{log_line, ModContext};
use std::ffi::c_void;
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::OnceLock;

type FnPmmModInit = unsafe extern "C" fn(*const PmmHostApi) -> i32;

static HOST_TEXT_BASE: AtomicPtr<u8> = AtomicPtr::new(null_mut());
static HOST_TEXT_LEN: AtomicUsize = AtomicUsize::new(0);
static HOST_MODS_DIR: OnceLock<std::path::PathBuf> = OnceLock::new();
static TRAMP_PAGE: AtomicPtr<u8> = AtomicPtr::new(null_mut());
static TRAMP_OFFSET: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn api_log(
    tag_utf8: *const u8,
    tag_len: usize,
    msg_utf8: *const u8,
    msg_len: usize,
) {
    if tag_utf8.is_null() || msg_utf8.is_null() {
        return;
    }
    let tag = std::str::from_utf8(std::slice::from_raw_parts(tag_utf8, tag_len)).unwrap_or("ext");
    let msg = std::str::from_utf8(std::slice::from_raw_parts(msg_utf8, msg_len)).unwrap_or("");
    log_line(tag, msg);
}

unsafe extern "C" fn api_scan_aob(pattern_utf8: *const u8, pattern_len: usize) -> *mut u8 {
    if pattern_utf8.is_null() || pattern_len == 0 {
        return null_mut();
    }
    let base = HOST_TEXT_BASE.load(Ordering::Acquire);
    let len = HOST_TEXT_LEN.load(Ordering::Acquire);
    if base.is_null() || len == 0 {
        return null_mut();
    }
    let Ok(pat) = std::str::from_utf8(std::slice::from_raw_parts(pattern_utf8, pattern_len)) else {
        return null_mut();
    };
    scan_region(base, len, pat).unwrap_or(null_mut())
}

unsafe extern "C" fn api_get_setting_bool(
    mod_id_utf8: *const u8,
    mod_id_len: usize,
    key_utf8: *const u8,
    key_len: usize,
    default_val: i32,
) -> i32 {
    let Some(mods_dir) = HOST_MODS_DIR.get() else {
        return default_val;
    };
    if mod_id_utf8.is_null() || key_utf8.is_null() {
        return default_val;
    }
    let Ok(mod_id) = std::str::from_utf8(std::slice::from_raw_parts(mod_id_utf8, mod_id_len)) else {
        return default_val;
    };
    let Ok(key) = std::str::from_utf8(std::slice::from_raw_parts(key_utf8, key_len)) else {
        return default_val;
    };
    let manifest_path = mods_dir.join(mod_id).join("mod.json");
    if let Ok(m) = pmm_core::manifest::ModManifest::load(&manifest_path) {
        if let Some(v) = m.settings.get(key) {
            return match v.to_ascii_lowercase().as_str() {
                "true" | "1" | "yes" | "on" => 1,
                "false" | "0" | "no" | "off" => 0,
                _ => default_val,
            };
        }
    }
    default_val
}

unsafe extern "C" fn api_install_detour(
    target: *mut c_void,
    prologue_len: usize,
    detour: *const c_void,
    out_trampoline: *mut *mut c_void,
) -> i32 {
    if target.is_null() || detour.is_null() || out_trampoline.is_null() || prologue_len < 14 {
        return -1;
    }
    let mut page = TRAMP_PAGE.load(Ordering::Acquire);
    if page.is_null() {
        let p = alloc_trampoline_page();
        if p.is_null() {
            return -2;
        }
        TRAMP_PAGE.store(p, Ordering::Release);
        page = p;
    }
    let off = TRAMP_OFFSET.fetch_add(128, Ordering::AcqRel);
    if off + 128 > 4096 {
        return -3;
    }
    let slot = AtomicPtr::new(null_mut());
    if install_inline_detour(target as *mut u8, prologue_len, detour, page.add(off), &slot) {
        *out_trampoline = slot.load(Ordering::Acquire);
        0
    } else {
        -4
    }
}

/// Scans `base_dir/mods/*/mod.json` and initializes all enabled external `.dll` mods.
pub unsafe fn load_external_mods(base_dir: &Path, ctx: &ModContext) {
    let mods_dir = base_dir.join("mods");
    if !mods_dir.is_dir() {
        return;
    }
    let _ = HOST_MODS_DIR.set(mods_dir.clone());
    let (text_base, text_len) = ctx.text_section.unwrap_or((null(), 0));
    HOST_TEXT_BASE.store(text_base as *mut u8, Ordering::Release);
    HOST_TEXT_LEN.store(text_len, Ordering::Release);

    for m in discover_mods(&mods_dir) {
        if !m.is_external() {
            continue;
        }
        if !m.enabled {
            log_line(&m.id, &format!("SKIPPED (external mod disabled) — {}", m.name));
            continue;
        }
        if m.entry.is_empty() {
            log_line(&m.id, "FAILED (missing 'entry' DLL in mod.json)");
            continue;
        }
        let dll_path = m.dir.join(&m.entry);
        if !dll_path.is_file() {
            log_line(&m.id, &format!("FAILED (DLL not found: {})", dll_path.display()));
            continue;
        }
        let wpath = wide(&dll_path.to_string_lossy());
        let hmod = LoadLibraryW(wpath.as_ptr());
        if hmod.is_null() {
            log_line(&m.id, &format!("FAILED (LoadLibraryW failed for {})", dll_path.display()));
            continue;
        }
        let init_sym = GetProcAddress(hmod, b"pmm_mod_init\0".as_ptr());
        if init_sym.is_null() {
            log_line(&m.id, "FAILED (missing exported symbol 'pmm_mod_init')");
            continue;
        }
        let mod_dir_s = m.dir.to_string_lossy().to_string();
        let api = PmmHostApi {
            api_version: PMM_HOST_API_VERSION,
            struct_size: std::mem::size_of::<PmmHostApi>() as u32,
            main_module: ctx.main_module,
            text_base,
            text_len,
            mod_dir_utf8: mod_dir_s.as_ptr(),
            mod_dir_len: mod_dir_s.len(),
            log: Some(api_log),
            scan_aob: Some(api_scan_aob),
            get_setting_bool: Some(api_get_setting_bool),
            install_detour: Some(api_install_detour),
        };
        let init_fn: FnPmmModInit = std::mem::transmute(init_sym);
        let rc = init_fn(&api);
        if rc == 0 {
            log_line(&m.id, &format!("LOADED (external v{}) — {}", m.version, m.name));
        } else {
            log_line(&m.id, &format!("FAILED (pmm_mod_init returned {rc}) — {}", m.name));
        }
    }
}
