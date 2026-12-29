#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod gui;

use pmm_core::manifest::discover_mods;
use pmm_core::win32::*;
use std::env;
use std::ffi::c_void;
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "PremiereModManager";

extern "system" {
    fn Module32FirstW(hSnapshot: HANDLE, lpme: *mut MODULEENTRY32W) -> BOOL;
    fn Module32NextW(hSnapshot: HANDLE, lpme: *mut MODULEENTRY32W) -> BOOL;
}

pub(crate) fn list_processes(filter: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let f_low = filter.to_ascii_lowercase();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as DWORD;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if f_low.is_empty() || name.to_ascii_lowercase().contains(&f_low) {
                    out.push((entry.th32ProcessID, name));
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

/// Checks if `module_name` (case-insensitive, e.g. `"pmm_runtime.dll"`) is already loaded in `pid`.
/// Prevents double-injection across manual runs and `--watch` restarts.
pub(crate) fn is_module_loaded(pid: u32, module_name: &str) -> bool {
    let target = module_name.to_ascii_lowercase();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, pid);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut me: MODULEENTRY32W = std::mem::zeroed();
        me.dwSize = std::mem::size_of::<MODULEENTRY32W>() as DWORD;
        let mut found = false;
        if Module32FirstW(snap, &mut me) != 0 {
            loop {
                let end = me
                    .szModule
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(me.szModule.len());
                let name = String::from_utf16_lossy(&me.szModule[..end]);
                if name.to_ascii_lowercase() == target {
                    found = true;
                    break;
                }
                if Module32NextW(snap, &mut me) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
        found
    }
}

fn inject_dll(pid: u32, dll_path: &Path) -> Result<bool, String> {
    if is_module_loaded(pid, "pmm_runtime.dll") {
        return Ok(false); // Already injected — safe no-op!
    }
    let full = fs::canonicalize(dll_path)
        .map_err(|e| format!("DLL nao encontrada ({}): {e}", dll_path.display()))?;
    let path_str = full.to_string_lossy();
    let clean = path_str.strip_prefix(r"\\?\").unwrap_or(&path_str);
    let dll_w = wide(clean);
    let byte_len = dll_w.len() * 2;

    unsafe {
        let h_proc = OpenProcess(PROCESS_ALL_ACCESS, 0, pid);
        if h_proc.is_null() {
            return Err(format!("OpenProcess(pid={pid}) falhou (err={})", GetLastError()));
        }

        let remote_mem = VirtualAllocEx(
            h_proc,
            null_mut(),
            byte_len,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote_mem.is_null() {
            let err = GetLastError();
            CloseHandle(h_proc);
            return Err(format!("VirtualAllocEx falhou (err={err})"));
        }

        let mut written: usize = 0;
        let ok = WriteProcessMemory(
            h_proc,
            remote_mem,
            dll_w.as_ptr() as *const c_void,
            byte_len,
            &mut written,
        );
        if ok == 0 || written != byte_len {
            let err = GetLastError();
            VirtualFreeEx(h_proc, remote_mem, 0, MEM_RELEASE);
            CloseHandle(h_proc);
            return Err(format!("WriteProcessMemory falhou (err={err})"));
        }

        let k32 = wide("kernel32.dll");
        let h_k32 = GetModuleHandleW(k32.as_ptr());
        let load_lib = GetProcAddress(h_k32, b"LoadLibraryW\0".as_ptr());
        if load_lib.is_null() {
            VirtualFreeEx(h_proc, remote_mem, 0, MEM_RELEASE);
            CloseHandle(h_proc);
            return Err("GetProcAddress(LoadLibraryW) falhou".to_string());
        }

        let mut tid: DWORD = 0;
        let h_thread = CreateRemoteThread(
            h_proc,
            null_mut(),
            0,
            load_lib,
            remote_mem,
            0,
            &mut tid,
        );
        if h_thread.is_null() {
            let err = GetLastError();
            VirtualFreeEx(h_proc, remote_mem, 0, MEM_RELEASE);
            CloseHandle(h_proc);
            return Err(format!("CreateRemoteThread falhou (err={err})"));
        }

        WaitForSingleObject(h_thread, INFINITE);
        CloseHandle(h_thread);
        VirtualFreeEx(h_proc, remote_mem, 0, MEM_RELEASE);
        CloseHandle(h_proc);
    }
    Ok(true)
}

fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub(crate) fn is_startup_enabled() -> bool {
    Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub(crate) fn set_startup_enabled(enable: bool) -> Result<(), String> {
    if enable {
        let exe = env::current_exe().map_err(|e| e.to_string())?;
        let val = format!("\"{}\" --watch", exe.display());
        let status = Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args([
                "add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &val, "/f",
            ])
            .status()
            .map_err(|e| e.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err("reg add falhou".to_string())
        }
    } else {
        let _ = Command::new("reg")
            .creation_flags(CREATE_NO_WINDOW)
            .args(["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
            .status();
        Ok(())
    }
}

fn spawn_auto_attach(target: String, dll_path: PathBuf, auto_attach: Arc<AtomicBool>) {
    thread::spawn(move || {
        let mut last_pid: u32 = 0;
        loop {
            if auto_attach.load(Ordering::Relaxed) {
                let procs = list_processes(&target);
                if let Some((pid, name)) = procs.first() {
                    if *pid != last_pid && !is_module_loaded(*pid, "pmm_runtime.dll") {
                        // Grace period so Premiere finishes closing its splash screen & initializing D2D/UI
                        thread::sleep(Duration::from_millis(5000));
                        match inject_dll(*pid, &dll_path) {
                            Ok(true) => {
                                println!("[auto-attach] Mods carregados em {name} (PID {pid})!");
                                last_pid = *pid;
                            }
                            Ok(false) => {
                                last_pid = *pid;
                            }
                            Err(e) => {
                                eprintln!("[auto-attach] Erro em PID {pid}: {e}");
                            }
                        }
                    } else if is_module_loaded(*pid, "pmm_runtime.dll") {
                        last_pid = *pid;
                    }
                } else {
                    last_pid = 0;
                }
            }
            thread::sleep(Duration::from_millis(900));
        }
    });
}

fn run_watch_loop(dir: PathBuf, target: String) {
    let auto_attach = Arc::new(AtomicBool::new(true));
    let dll_path = dir.join("pmm_runtime.dll");
    let mut last_pid: u32 = 0;
    loop {
        if auto_attach.load(Ordering::Relaxed) {
            let procs = list_processes(&target);
            if let Some((pid, _)) = procs.first() {
                if *pid != last_pid && !is_module_loaded(*pid, "pmm_runtime.dll") {
                    thread::sleep(Duration::from_millis(5000));
                    match inject_dll(*pid, &dll_path) {
                        Ok(_) => last_pid = *pid,
                        Err(e) => eprintln!("[watch] Erro em PID {pid}: {e}"),
                    }
                } else if is_module_loaded(*pid, "pmm_runtime.dll") {
                    last_pid = *pid;
                }
            } else {
                last_pid = 0;
            }
        }
        thread::sleep(Duration::from_millis(900));
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("PremiereModManager (PMM) Hub v1.0");
        println!("Uso:");
        println!("  pmm.exe              # abre o app desktop nativo + auto-attach");
        println!("  pmm.exe --hub        # abre o app desktop nativo + auto-attach");
        println!("  pmm.exe --watch      # monitora o Premiere em segundo plano e anexa automaticamente");
        println!("  pmm.exe --list       # lista processos do Premiere abertos");
        println!("  pmm.exe --status     # mostra o pmm_config.ini e ultimas linhas do pmm.log");
        println!("  pmm.exe --profile    # liga stack_profiler no pmm_config.ini e anexa");
        println!("  pmm.exe --target <x> # alvo customizado");
        return;
    }

    let dir = exe_dir();
    let cfg_path = dir.join("pmm_config.ini");
    let log_path = pmm_core::log_file_path(&dir);
    let dll_path = dir.join("pmm_runtime.dll");

    let mut target_name = "Adobe Premiere Pro.exe".to_string();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--target" && i + 1 < args.len() {
            target_name = args[i + 1].clone();
            i += 1;
        }
        i += 1;
    }

    if args.iter().any(|a| a == "--hub") || args.len() == 1 {
        let auto_attach = Arc::new(AtomicBool::new(true));
        spawn_auto_attach(
            target_name.clone(),
            dir.join("pmm_runtime.dll"),
            auto_attach.clone(),
        );
        gui::run_native_hub(dir, target_name, auto_attach);
        return;
    }

    if args.iter().any(|a| a == "--watch") {
        run_watch_loop(dir, target_name);
        return;
    }

    if args.iter().any(|a| a == "--list") {
        let procs = list_processes("premiere");
        if procs.is_empty() {
            println!("Nenhum processo Adobe Premiere Pro rodando.");
        } else {
            for (pid, name) in procs {
                let loaded = is_module_loaded(pid, "pmm_runtime.dll");
                println!(
                    "PID {pid}: {name}{}",
                    if loaded { " [mods ativos]" } else { "" }
                );
            }
        }
        return;
    }

    if args.iter().any(|a| a == "--status") {
        println!("=== pmm_config.ini ===");
        println!(
            "{}",
            fs::read_to_string(&cfg_path).unwrap_or_else(|_| "(nao encontrado)".to_string())
        );
        println!("=== mods/ ===");
        for m in discover_mods(&dir.join("mods")) {
            println!(
                "  [{}] {} v{} ({})",
                if m.enabled { "ON " } else { "OFF" },
                m.name,
                m.version,
                m.id
            );
        }
        println!("=== pmm.log (ultimas linhas) ===");
        if let Ok(log) = fs::read_to_string(&log_path) {
            let lines: Vec<&str> = log.lines().collect();
            let start = lines.len().saturating_sub(15);
            for l in &lines[start..] {
                println!("{l}");
            }
        } else {
            println!("(sem log ainda)");
        }
        return;
    }

    if args.iter().any(|a| a == "--profile") {
        if let Ok(text) = fs::read_to_string(&cfg_path) {
            let updated = text.replace("stack_profiler = false", "stack_profiler = true");
            let _ = fs::write(&cfg_path, updated);
            println!("stack_profiler ativado em {}", cfg_path.display());
        }
    }

    let procs = list_processes(&target_name);
    let Some((pid, name)) = procs.first() else {
        eprintln!("Processo '{target_name}' nao encontrado. Abra o Premiere Pro primeiro!");
        std::process::exit(1);
    };

    println!("PremiereModManager: anexando em {name} (PID {pid})...");
    match inject_dll(*pid, &dll_path) {
        Ok(true) => {
            println!("Mods carregados! Log em: {}", log_path.display());
        }
        Ok(false) => {
            println!("Mods ja estavam ativos neste processo (PID {pid}).");
        }
        Err(e) => {
            eprintln!("Falha ao anexar: {e}");
            std::process::exit(1);
        }
    }
}
