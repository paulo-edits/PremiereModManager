//! Zero-dependency manifest format (`mods/<id>/mod.json`) and stable C ABI (`PmmHostApi`)
//! for built-in and external PremiereModManager mods.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};

/// Current C ABI version for external `.dll` mods.
pub const PMM_HOST_API_VERSION: u32 = 1;

/// C ABI struct passed to every external mod's `pmm_mod_init(api: *const PmmHostApi) -> i32`.
/// Fields are strictly append-only across minor versions to preserve backwards compatibility.
#[repr(C)]
pub struct PmmHostApi {
    pub api_version: u32,
    pub struct_size: u32,
    pub main_module: *const u8,
    pub text_base: *const u8,
    pub text_len: usize,
    pub mod_dir_utf8: *const u8,
    pub mod_dir_len: usize,
    pub log: Option<
        unsafe extern "C" fn(tag_utf8: *const u8, tag_len: usize, msg_utf8: *const u8, msg_len: usize),
    >,
    pub scan_aob: Option<unsafe extern "C" fn(pattern_utf8: *const u8, pattern_len: usize) -> *mut u8>,
    pub get_setting_bool: Option<
        unsafe extern "C" fn(
            mod_id_utf8: *const u8,
            mod_id_len: usize,
            key_utf8: *const u8,
            key_len: usize,
            default_val: i32,
        ) -> i32,
    >,
    pub install_detour: Option<
        unsafe extern "C" fn(
            target: *mut c_void,
            prologue_len: usize,
            detour: *const c_void,
            out_trampoline: *mut *mut c_void,
        ) -> i32,
    >,
}

/// Metadata stored in `mods/<id>/mod.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    pub author: String,
    pub category: String,
    pub description: String,
    /// `"builtin"` or `"external"`
    pub mod_type: String,
    /// For external mods: relative path to `.dll` inside the mod folder.
    pub entry: String,
    pub enabled: bool,
    /// Optional built-in module IDs grouped under this mod (e.g. `TimelineTweaks`).
    pub components: Vec<String>,
    /// Optional key -> string settings saved in `mod.json`.
    pub settings: BTreeMap<String, String>,
    /// Folder path on disk (not serialized).
    pub dir: PathBuf,
}

impl ModManifest {
    pub fn manifest_path(&self) -> PathBuf {
        self.dir.join("mod.json")
    }

    pub fn is_external(&self) -> bool {
        self.mod_type.eq_ignore_ascii_case("external")
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        let mut m = Self::parse_json(&text)?;
        if let Some(parent) = path.parent() {
            m.dir = parent.to_path_buf();
        }
        if m.id.is_empty() {
            if let Some(dir_name) = m.dir.file_name().and_then(|s| s.to_str()) {
                m.id = dir_name.to_string();
            }
        }
        if m.name.is_empty() {
            m.name = m.id.clone();
        }
        if m.version.is_empty() {
            m.version = "1.0.0".to_string();
        }
        if m.mod_type.is_empty() {
            m.mod_type = if m.entry.is_empty() {
                "builtin".to_string()
            } else {
                "external".to_string()
            };
        }
        Ok(m)
    }

    pub fn save(&self) -> Result<(), String> {
        let path = self.manifest_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let json = self.to_json();
        fs::write(&path, json).map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub fn parse_json(src: &str) -> Result<Self, String> {
        let mut p = JsonParser::new(src);
        let root = p.parse_value()?;
        let JsonVal::Obj(map) = root else {
            return Err("mod.json root must be an object".to_string());
        };
        let get_str = |k: &str| -> String {
            match map.get(k) {
                Some(JsonVal::Str(s)) => s.clone(),
                _ => String::new(),
            }
        };
        let enabled = match map.get("enabled") {
            Some(JsonVal::Bool(b)) => *b,
            _ => true,
        };
        let components = match map.get("components") {
            Some(JsonVal::Arr(arr)) => arr
                .iter()
                .filter_map(|v| match v {
                    JsonVal::Str(s) => Some(s.clone()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        };
        let mut settings = BTreeMap::new();
        if let Some(JsonVal::Obj(smap)) = map.get("settings") {
            for (k, v) in smap {
                let s = match v {
                    JsonVal::Str(s) => s.clone(),
                    JsonVal::Bool(b) => b.to_string(),
                    JsonVal::Num(n) => n.clone(),
                    _ => continue,
                };
                settings.insert(k.clone(), s);
            }
        }
        Ok(Self {
            id: get_str("id"),
            name: get_str("name"),
            version: get_str("version"),
            author: get_str("author"),
            category: get_str("category"),
            description: get_str("description"),
            mod_type: get_str("type"),
            entry: get_str("entry"),
            enabled,
            components,
            settings,
            dir: PathBuf::new(),
        })
    }

    pub fn to_json(&self) -> String {
        let mut out = String::from("{\n");
        let push_kv = |out: &mut String, k: &str, v: &str| {
            out.push_str(&format!("  \"{}\": \"{}\",\n", json_escape(k), json_escape(v)));
        };
        push_kv(&mut out, "id", &self.id);
        push_kv(&mut out, "name", &self.name);
        push_kv(&mut out, "version", &self.version);
        push_kv(&mut out, "author", &self.author);
        push_kv(&mut out, "category", &self.category);
        push_kv(&mut out, "description", &self.description);
        push_kv(&mut out, "type", &self.mod_type);
        if !self.entry.is_empty() {
            push_kv(&mut out, "entry", &self.entry);
        }
        out.push_str(&format!("  \"enabled\": {},\n", self.enabled));
        if !self.components.is_empty() {
            let items: Vec<String> = self
                .components
                .iter()
                .map(|c| format!("\"{}\"", json_escape(c)))
                .collect();
            out.push_str(&format!("  \"components\": [{}],\n", items.join(", ")));
        }
        out.push_str("  \"settings\": {");
        if !self.settings.is_empty() {
            out.push('\n');
            let len = self.settings.len();
            for (i, (k, v)) in self.settings.iter().enumerate() {
                let comma = if i + 1 < len { "," } else { "" };
                if v == "true" || v == "false" {
                    out.push_str(&format!("    \"{}\": {v}{comma}\n", json_escape(k)));
                } else {
                    out.push_str(&format!(
                        "    \"{}\": \"{}\"{comma}\n",
                        json_escape(k),
                        json_escape(v)
                    ));
                }
            }
            out.push_str("  }");
        } else {
            out.push('}');
        }
        out.push_str("\n}\n");
        out
    }
}

/// Discovers all `mods/*/mod.json` manifests inside `mods_dir`, sorted by mod name.
pub fn discover_mods(mods_dir: &Path) -> Vec<ModManifest> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(mods_dir) else {
        return out;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if !p.is_dir() {
            continue;
        }
        let manifest = p.join("mod.json");
        if manifest.is_file() {
            if let Ok(m) = ModManifest::load(&manifest) {
                out.push(m);
            }
        }
    }
    out.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    out
}

pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

enum JsonVal {
    Obj(BTreeMap<String, JsonVal>),
    Arr(Vec<JsonVal>),
    Str(String),
    Bool(bool),
    Num(String),
    Null,
}

struct JsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonParser<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len() && self.bytes[self.pos].is_ascii_whitespace() {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self) -> Result<JsonVal, String> {
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_obj(),
            Some(b'[') => self.parse_arr(),
            Some(b'"') => self.parse_str().map(JsonVal::Str),
            Some(b't') => {
                self.expect_lit(b"true")?;
                Ok(JsonVal::Bool(true))
            }
            Some(b'f') => {
                self.expect_lit(b"false")?;
                Ok(JsonVal::Bool(false))
            }
            Some(b'n') => {
                self.expect_lit(b"null")?;
                Ok(JsonVal::Null)
            }
            Some(c) if c == b'-' || c.is_ascii_digit() => self.parse_num(),
            other => Err(format!("unexpected token at {}: {:?}", self.pos, other)),
        }
    }

    fn expect_lit(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err(format!("invalid literal at {}", self.pos))
        }
    }

    fn parse_str(&mut self) -> Result<String, String> {
        self.skip_ws();
        if self.peek() != Some(b'"') {
            return Err(format!("expected '\"' at {}", self.pos));
        }
        self.pos += 1;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            self.pos += 1;
            if b == b'"' {
                return Ok(out);
            }
            if b == b'\\' {
                if self.pos >= self.bytes.len() {
                    return Err("unterminated escape".to_string());
                }
                let esc = self.bytes[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    _ => out.push(esc as char),
                }
            } else {
                // Handle UTF-8 sequences cleanly
                let start = self.pos - 1;
                let char_len = if b < 0x80 {
                    1
                } else if b & 0xE0 == 0xC0 {
                    2
                } else if b & 0xF0 == 0xE0 {
                    3
                } else {
                    4
                };
                let end = (start + char_len).min(self.bytes.len());
                if let Ok(s) = std::str::from_utf8(&self.bytes[start..end]) {
                    out.push_str(s);
                }
                self.pos = end;
            }
        }
        Err("unterminated string".to_string())
    }

    fn parse_num(&mut self) -> Result<JsonVal, String> {
        let start = self.pos;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() || matches!(b, b'-' | b'+' | b'.' | b'e' | b'E') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos])
            .unwrap_or("0")
            .to_string();
        Ok(JsonVal::Num(s))
    }

    fn parse_arr(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '['
        let mut arr = Vec::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b']') {
                self.pos += 1;
                return Ok(JsonVal::Arr(arr));
            }
            arr.push(self.parse_value()?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsonVal::Arr(arr));
                }
                _ => return Err(format!("expected ',' or ']' at {}", self.pos)),
            }
        }
    }

    fn parse_obj(&mut self) -> Result<JsonVal, String> {
        self.pos += 1; // '{'
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws();
            if self.peek() == Some(b'}') {
                self.pos += 1;
                return Ok(JsonVal::Obj(map));
            }
            let key = self.parse_str()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err(format!("expected ':' at {}", self.pos));
            }
            self.pos += 1;
            let val = self.parse_value()?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsonVal::Obj(map));
                }
                _ => return Err(format!("expected ',' or '}}' at {}", self.pos)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manifest_roundtrip() {
        let mut m = ModManifest {
            id: "timeline_tweaks".to_string(),
            name: "TimelineTweaks".to_string(),
            version: "1.0.0".to_string(),
            author: "Paulo".to_string(),
            category: "Performance".to_string(),
            description: "Timeline 144 FPS nativa (zoom, scroll, Playhead e barra H).".to_string(),
            mod_type: "builtin".to_string(),
            entry: String::new(),
            enabled: true,
            components: vec!["smooth_timeline".to_string(), "drawbot_display_list".to_string()],
            settings: BTreeMap::from([
                ("smooth_timeline".to_string(), "true".to_string()),
                ("stack_profiler".to_string(), "false".to_string()),
            ]),
            dir: PathBuf::new(),
        };
        let json = m.to_json();
        let parsed = ModManifest::parse_json(&json).expect("parse roundtrip");
        m.dir = parsed.dir.clone();
        assert_eq!(parsed, m);
    }
}
