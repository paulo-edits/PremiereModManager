pub mod aob;
pub mod detour;
pub mod manifest;
pub mod pe;
pub mod win32;

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static BASE_DIR: OnceLock<PathBuf> = OnceLock::new();

pub fn set_base_dir(dir: PathBuf) {
    let _ = BASE_DIR.set(dir);
}

pub fn base_dir() -> Option<&'static PathBuf> {
    BASE_DIR.get()
}

pub fn log_line(tag: &str, msg: &str) {
    let Some(dir) = BASE_DIR.get() else { return };
    let path = dir.join("pmm.log");
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "[{:>10}ms] [{tag}] {msg}", win32::tick_now());
    }
}

/// Simple zero-dependency INI config (`key = true/false`).
#[derive(Default, Clone)]
pub struct Config {
    values: HashMap<String, String>,
}

impl Config {
    pub fn load(path: &Path) -> Self {
        let mut cfg = Self::default();
        let Ok(text) = fs::read_to_string(path) else {
            return cfg;
        };
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                cfg.values
                    .insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        cfg
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        match self.values.get(&key.to_ascii_lowercase()).map(|s| s.as_str()) {
            Some("true" | "1" | "yes" | "on") => true,
            Some("false" | "0" | "no" | "off") => false,
            _ => default,
        }
    }
}

/// Runtime context passed to every PremiereModManager mod on initialization.
pub struct ModContext {
    pub dll_module: win32::HMODULE,
    pub main_module: *const u8,
    pub text_section: Option<(*const u8, usize)>,
    pub config: Config,
}

/// Core trait implemented by every mod in PremiereModManager.
/// Adding a new mod is simply implementing `Mod` and registering it in `mods/mod.rs`.
pub trait Mod: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn default_enabled(&self) -> bool {
        true
    }
    fn init(&self, ctx: &ModContext) -> Result<String, String>;
}
