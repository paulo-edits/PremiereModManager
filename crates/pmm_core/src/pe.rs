#![allow(non_snake_case, non_camel_case_types)]

use crate::win32::*;
use std::ffi::c_void;
use std::ptr::null;
use std::sync::atomic::{AtomicPtr, Ordering};

#[repr(C)]
struct IMAGE_DOS_HEADER {
    e_magic: u16,
    _pad: [u8; 58],
    e_lfanew: i32,
}

#[repr(C)]
struct IMAGE_FILE_HEADER {
    Machine: u16,
    NumberOfSections: u16,
    TimeDateStamp: DWORD,
    PointerToSymbolTable: DWORD,
    NumberOfSymbols: DWORD,
    SizeOfOptionalHeader: u16,
    Characteristics: u16,
}

#[repr(C)]
struct IMAGE_DATA_DIRECTORY {
    VirtualAddress: DWORD,
    Size: DWORD,
}

#[repr(C)]
struct IMAGE_SECTION_HEADER {
    Name: [u8; 8],
    VirtualSize: DWORD,
    VirtualAddress: DWORD,
    SizeOfRawData: DWORD,
    PointerToRawData: DWORD,
    _pad: [u8; 16],
}

#[repr(C)]
struct IMAGE_IMPORT_DESCRIPTOR {
    OriginalFirstThunk: DWORD,
    TimeDateStamp: DWORD,
    ForwarderChain: DWORD,
    Name: DWORD,
    FirstThunk: DWORD,
}

unsafe fn cstr_eq_ascii_icase(ptr: *const u8, target: &str) -> bool {
    let tb = target.as_bytes();
    for (i, &b) in tb.iter().enumerate() {
        let c = *ptr.add(i);
        if c == 0 || !c.eq_ignore_ascii_case(&b) {
            return false;
        }
    }
    *ptr.add(tb.len()) == 0
}

/// Returns `(start_ptr, len)` of the `.text` section of `module_base` (x64 PE32+).
pub unsafe fn get_text_section(module_base: *const u8) -> Option<(*const u8, usize)> {
    if module_base.is_null() {
        return None;
    }
    let dos = &*(module_base as *const IMAGE_DOS_HEADER);
    if dos.e_magic != 0x5A4D {
        return None;
    }
    let nt = module_base.add(dos.e_lfanew as usize);
    if *(nt as *const u32) != 0x0000_4550 {
        return None;
    }
    let fh = &*(nt.add(4) as *const IMAGE_FILE_HEADER);
    let sec_base = nt.add(4 + std::mem::size_of::<IMAGE_FILE_HEADER>() + fh.SizeOfOptionalHeader as usize)
        as *const IMAGE_SECTION_HEADER;
    for i in 0..fh.NumberOfSections as usize {
        let s = &*sec_base.add(i);
        if &s.Name[..5] == b".text" {
            return Some((
                module_base.add(s.VirtualAddress as usize),
                s.VirtualSize as usize,
            ));
        }
    }
    None
}

/// Patches an IAT entry in a single loaded x64 module (`base`).
/// If `orig_store` is still null, stores the original function pointer into it.
pub unsafe fn hook_iat_in_module(
    base: *const u8,
    dll_target: &str,
    fn_target: &str,
    hook_fn: *mut c_void,
    orig_store: &AtomicPtr<c_void>,
) -> bool {
    if base.is_null() {
        return false;
    }
    let dos = &*(base as *const IMAGE_DOS_HEADER);
    if dos.e_magic != 0x5A4D {
        return false;
    }
    let nt = base.add(dos.e_lfanew as usize);
    if *(nt as *const u32) != 0x0000_4550 {
        return false;
    }
    let opt = nt.add(4 + std::mem::size_of::<IMAGE_FILE_HEADER>());
    if *(opt as *const u16) != 0x020B {
        return false;
    }
    let imp_dir = &*(opt.add(112 + 8) as *const IMAGE_DATA_DIRECTORY);
    if imp_dir.VirtualAddress == 0 {
        return false;
    }

    let mut desc = base.add(imp_dir.VirtualAddress as usize) as *const IMAGE_IMPORT_DESCRIPTOR;
    while (*desc).Name != 0 {
        let dll_name_ptr = base.add((*desc).Name as usize);
        if cstr_eq_ascii_icase(dll_name_ptr, dll_target) {
            let ilt_rva = if (*desc).OriginalFirstThunk != 0 {
                (*desc).OriginalFirstThunk
            } else {
                (*desc).FirstThunk
            };
            let mut ilt = base.add(ilt_rva as usize) as *const u64;
            let mut iat = base.add((*desc).FirstThunk as usize) as *mut *mut c_void;

            while *ilt != 0 {
                let entry = *ilt;
                if (entry & (1u64 << 63)) == 0 {
                    let name_ptr = base.add(entry as usize + 2);
                    if cstr_eq_ascii_icase(name_ptr, fn_target) {
                        let old_fn = *iat;
                        if old_fn == hook_fn {
                            return true;
                        }
                        let mut old_prot: DWORD = 0;
                        if VirtualProtect(
                            iat as *mut c_void,
                            std::mem::size_of::<*mut c_void>(),
                            PAGE_READWRITE,
                            &mut old_prot,
                        ) != 0
                        {
                            let _ = orig_store.compare_exchange(
                                std::ptr::null_mut(),
                                old_fn,
                                Ordering::AcqRel,
                                Ordering::Relaxed,
                            );
                            *iat = hook_fn;
                            let mut dummy: DWORD = 0;
                            VirtualProtect(
                                iat as *mut c_void,
                                std::mem::size_of::<*mut c_void>(),
                                old_prot,
                                &mut dummy,
                            );
                            return true;
                        }
                        return false;
                    }
                }
                ilt = ilt.add(1);
                iat = iat.add(1);
            }
        }
        desc = desc.add(1);
    }
    false
}

/// Patches an IAT entry in the main executable module (`GetModuleHandleW(NULL)`).
pub unsafe fn hook_iat_main(
    dll_target: &str,
    fn_target: &str,
    hook_fn: *mut c_void,
    orig_store: &AtomicPtr<c_void>,
) -> bool {
    let base = GetModuleHandleW(null()) as *const u8;
    hook_iat_in_module(base, dll_target, fn_target, hook_fn, orig_store)
}

/// Patches an IAT entry across ALL currently loaded modules in the process
/// (skipping `skip_module`, typically our own DLL, to avoid recursion).
/// Returns the number of modules patched.
pub unsafe fn hook_iat_all_modules(
    dll_target: &str,
    fn_target: &str,
    hook_fn: *mut c_void,
    orig_store: &AtomicPtr<c_void>,
    skip_module: HMODULE,
) -> usize {
    let pid = GetCurrentProcessId();
    let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid);
    if snap == INVALID_HANDLE_VALUE {
        return 0;
    }
    let mut patched = 0usize;
    let mut me: MODULEENTRY32W = std::mem::zeroed();
    me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as DWORD;
    if Module32FirstW(snap, &mut me) != 0 {
        loop {
            if me.hModule != skip_module && !me.modBaseAddr.is_null() {
                if hook_iat_in_module(me.modBaseAddr, dll_target, fn_target, hook_fn, orig_store) {
                    patched += 1;
                }
            }
            if Module32NextW(snap, &mut me) == 0 {
                break;
            }
        }
    }
    CloseHandle(snap);
    patched
}
