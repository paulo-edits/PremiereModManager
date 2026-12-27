use pmm_core::win32::*;
use std::env;
use std::ffi::c_void;
use std::fs;
use std::path::PathBuf;
use std::ptr::null_mut;

fn list_processes(filter: &str) -> Vec<(u32, String)> {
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

fn inject_dll(pid: u32, dll_path: &PathBuf) -> Result<(), String> {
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
    Ok(())
}

fn exe_dir() -> PathBuf {
    env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("PremiereModManager (PMM) v0.1");
        println!("Uso:");
        println!("  pmm.exe              # anexa mods ativos em pmm_config.ini no Premiere Pro");
        println!("  pmm.exe --list       # lista processos do Premiere abertos");
        println!("  pmm.exe --status     # mostra o pmm_config.ini e ultimas linhas do pmm.log");
        println!("  pmm.exe --profile    # liga stack_profiler no pmm_config.ini e anexa");
        println!("  pmm.exe --target <x> # anexa em outro processo");
        return;
    }

    let dir = exe_dir();
    let cfg_path = dir.join("pmm_config.ini");
    let log_path = dir.join("pmm.log");
    let dll_path = dir.join("pmm_runtime.dll");

    if args.iter().any(|a| a == "--list") {
        let procs = list_processes("premiere");
        if procs.is_empty() {
            println!("Nenhum processo Adobe Premiere Pro rodando.");
        } else {
            for (pid, name) in procs {
                println!("PID {pid}: {name}");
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

    let mut target_name = "Adobe Premiere Pro.exe".to_string();
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--target" && i + 1 < args.len() {
            target_name = args[i + 1].clone();
            i += 1;
        }
        i += 1;
    }

    let procs = list_processes(&target_name);
    let Some((pid, name)) = procs.first() else {
        eprintln!("Processo '{target_name}' nao encontrado. Abra o Premiere Pro primeiro!");
        std::process::exit(1);
    };

    println!("PremiereModManager: anexando em {name} (PID {pid})...");
    match inject_dll(*pid, &dll_path) {
        Ok(()) => {
            println!("Mods carregados! Log em: {}", log_path.display());
        }
        Err(e) => {
            eprintln!("Falha ao anexar: {e}");
            std::process::exit(1);
        }
    }
}
