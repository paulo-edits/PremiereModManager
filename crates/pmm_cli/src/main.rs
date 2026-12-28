#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use pmm_core::manifest::{discover_mods, json_escape, ModManifest};
use pmm_core::win32::*;
use std::env;
use std::ffi::c_void;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const HUB_UI_HTML: &str = include_str!("hub_ui.html");
const DEFAULT_PORT: u16 = 47821;
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "PremiereModManager";

extern "system" {
    fn Module32FirstW(hSnapshot: HANDLE, lpme: *mut MODULEENTRY32W) -> BOOL;
    fn Module32NextW(hSnapshot: HANDLE, lpme: *mut MODULEENTRY32W) -> BOOL;
}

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

/// Checks if `module_name` (case-insensitive, e.g. `"pmm_runtime.dll"`) is already loaded in `pid`.
/// Prevents double-injection across manual runs and `--watch` restarts.
fn is_module_loaded(pid: u32, module_name: &str) -> bool {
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

fn is_startup_enabled() -> bool {
    Command::new("reg")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["query", RUN_KEY, "/v", RUN_VALUE])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn set_startup_enabled(enable: bool) -> Result<(), String> {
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

fn extract_json_str(body: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let idx = body.find(&needle)?;
    let rest = &body[idx + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if let Some(s) = after.strip_prefix('"') {
        let end = s.find('"')?;
        Some(s[..end].to_string())
    } else {
        let end = after
            .find(|c: char| c == ',' || c == '}' || c.is_whitespace())
            .unwrap_or(after.len());
        Some(after[..end].to_string())
    }
}

fn mods_to_json(mods: &[ModManifest]) -> String {
    let items: Vec<String> = mods.iter().map(|m| m.to_json()).collect();
    format!("[{}]", items.join(","))
}

fn send_http(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let header = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body);
}

fn handle_request(
    mut stream: TcpStream,
    dir: &Path,
    target: &str,
    auto_attach: &Arc<AtomicBool>,
) {
    let mut buf = [0u8; 8192];
    let Ok(n) = stream.read(&mut buf) else { return };
    if n == 0 {
        return;
    }
    let req = String::from_utf8_lossy(&buf[..n]);
    let mut lines = req.lines();
    let Some(first) = lines.next() else { return };
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");
    let body = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

    let mods_dir = dir.join("mods");
    let dll_path = dir.join("pmm_runtime.dll");
    let log_path = dir.join("pmm.log");

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            send_http(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                HUB_UI_HTML.as_bytes(),
            );
        }
        ("GET", "/api/status") => {
            let procs = list_processes(target);
            let pid = procs.first().map(|(p, _)| *p).unwrap_or(0);
            let injected = pid != 0 && is_module_loaded(pid, "pmm_runtime.dll");
            let json = format!(
                "{{\"premiere_pid\":{},\"injected\":{},\"auto_attach\":{},\"startup\":{}}}",
                if pid == 0 { "null".to_string() } else { pid.to_string() },
                injected,
                auto_attach.load(Ordering::Relaxed),
                is_startup_enabled(),
            );
            send_http(&mut stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
        }
        ("GET", "/api/mods") => {
            let mods = discover_mods(&mods_dir);
            let json = mods_to_json(&mods);
            send_http(&mut stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
        }
        ("GET", "/api/logs") => {
            let text = fs::read_to_string(&log_path).unwrap_or_default();
            let lines: Vec<&str> = text.lines().collect();
            let tail = lines[lines.len().saturating_sub(140)..].join("\n");
            send_http(&mut stream, "200 OK", "text/plain; charset=utf-8", tail.as_bytes());
        }
        ("POST", "/api/attach") => {
            let procs = list_processes(target);
            let resp = if let Some((pid, name)) = procs.first() {
                match inject_dll(*pid, &dll_path) {
                    Ok(true) => format!(
                        "{{\"ok\":true,\"message\":\"Mods carregados em {name} (PID {pid})\"}}"
                    ),
                    Ok(false) => format!(
                        "{{\"ok\":true,\"message\":\"Ja estava anexado em {name} (PID {pid})\"}}"
                    ),
                    Err(e) => format!(
                        "{{\"ok\":false,\"message\":\"{}\"}}",
                        json_escape(&e)
                    ),
                }
            } else {
                "{\"ok\":false,\"message\":\"Premiere Pro nao esta aberto\"}".to_string()
            };
            send_http(&mut stream, "200 OK", "application/json", resp.as_bytes());
        }
        ("POST", "/api/mod/toggle") => {
            let id = extract_json_str(body, "id").unwrap_or_default();
            let enabled = extract_json_str(body, "enabled")
                .map(|v| v == "true")
                .unwrap_or(true);
            let mpath = mods_dir.join(&id).join("mod.json");
            let ok = if let Ok(mut m) = ModManifest::load(&mpath) {
                m.enabled = enabled;
                m.save().is_ok()
            } else {
                false
            };
            let json = format!("{{\"ok\":{ok}}}");
            send_http(&mut stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
        }
        ("POST", "/api/mod/setting") => {
            let id = extract_json_str(body, "id").unwrap_or_default();
            let key = extract_json_str(body, "key").unwrap_or_default();
            let val = extract_json_str(body, "value").unwrap_or_default();
            let mpath = mods_dir.join(&id).join("mod.json");
            let ok = if let Ok(mut m) = ModManifest::load(&mpath) {
                m.settings.insert(key, val);
                m.save().is_ok()
            } else {
                false
            };
            let json = format!("{{\"ok\":{ok}}}");
            send_http(&mut stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
        }
        ("POST", "/api/prefs") => {
            if let Some(aa) = extract_json_str(body, "auto_attach") {
                auto_attach.store(aa == "true", Ordering::Relaxed);
            }
            let mut ok = true;
            let mut msg = String::new();
            if let Some(st) = extract_json_str(body, "startup") {
                if let Err(e) = set_startup_enabled(st == "true") {
                    ok = false;
                    msg = e;
                }
            }
            let json = format!("{{\"ok\":{ok},\"message\":\"{}\"}}", json_escape(&msg));
            send_http(&mut stream, "200 OK", "application/json; charset=utf-8", json.as_bytes());
        }
        ("POST", "/api/open") => {
            let tgt = extract_json_str(body, "target").unwrap_or_default();
            let folder = if tgt == "sdk" {
                dir.join("sdk")
            } else {
                let _ = fs::create_dir_all(&mods_dir);
                mods_dir
            };
            let _ = Command::new("explorer.exe").arg(folder).spawn();
            send_http(&mut stream, "200 OK", "application/json", b"{\"ok\":true}");
        }
        _ => send_http(&mut stream, "404 Not Found", "text/plain", b"not found"),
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

fn open_app_window(url: &str) {
    let candidates = [
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        "msedge.exe",
    ];
    for bin in candidates {
        if Command::new(bin)
            .args([&format!("--app={url}"), "--window-size=1040,680"])
            .spawn()
            .is_ok()
        {
            return;
        }
    }
    let _ = Command::new("cmd")
        .creation_flags(CREATE_NO_WINDOW)
        .args(["/C", "start", "", url])
        .spawn();
}

fn run_hub(dir: PathBuf, target: String, open_window: bool) {
    let addr = format!("127.0.0.1:{DEFAULT_PORT}");
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(_) => {
            if open_window {
                open_app_window(&format!("http://{addr}"));
            }
            return;
        }
    };
    let auto_attach = Arc::new(AtomicBool::new(true));
    spawn_auto_attach(
        target.clone(),
        dir.join("pmm_runtime.dll"),
        auto_attach.clone(),
    );
    let url = format!("http://{addr}");
    println!("PremiereModManager Hub ativo em {url}");
    if open_window {
        open_app_window(&url);
    }
    for stream in listener.incoming().flatten() {
        let d = dir.clone();
        let t = target.clone();
        let aa = auto_attach.clone();
        thread::spawn(move || handle_request(stream, &d, &t, &aa));
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("PremiereModManager (PMM) Hub v0.1");
        println!("Uso:");
        println!("  pmm.exe              # anexa mods ativos agora (ou usa --hub para abrir a UI)");
        println!("  pmm.exe --hub        # abre o Hub desktop + auto-attach em segundo plano");
        println!("  pmm.exe --watch      # monitora o Premiere e anexa automaticamente");
        println!("  pmm.exe --list       # lista processos do Premiere abertos");
        println!("  pmm.exe --status     # mostra o pmm_config.ini e ultimas linhas do pmm.log");
        println!("  pmm.exe --profile    # liga stack_profiler no pmm_config.ini e anexa");
        println!("  pmm.exe --target <x> # alvo customizado");
        return;
    }

    let dir = exe_dir();
    let cfg_path = dir.join("pmm_config.ini");
    let log_path = dir.join("pmm.log");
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
        run_hub(dir, target_name, true);
        return;
    }

    if args.iter().any(|a| a == "--watch") {
        println!("PremiereModManager --watch ativo (Ctrl+C para sair)...");
        run_hub(dir, target_name, false);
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
            println!("  [{}] {} v{} ({})", if m.enabled { "ON " } else { "OFF" }, m.name, m.version, m.id);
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
