//! beacon core — all application logic, UI-free, headless-testable.
//! Safety invariants: stable data is read-only, junctions are the source of
//! truth, every fallible action returns a human-readable error.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};


pub const BASALT_PORT: u16 = 8080;
pub const SEARXNG_PORT: u16 = 8888;
pub const GITHUB_REPO: &str = "FahadAlAlawi/Basalt-RTX40";
pub const USER_AGENT: &str = "Beacon/1.0 (Windows; local launcher)";
pub const APP_NAME: &str = "Beacon";
pub const APP_VERSION: &str = "1.1.0";

// ---------------------------------------------------------------- paths

fn dir_writable(d: &Path) -> bool {
    let probe = d.join(".beacon-write-test");
    match fs::write(&probe, b"x") {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Portable data root: the executable's folder when it is writable (zip
/// install / USB stick), otherwise %LOCALAPPDATA%\\Beacon (Program Files).
/// BEACON_DATA_DIR overrides everything.
pub fn data_root() -> PathBuf {
    if let Ok(d) = std::env::var("BEACON_DATA_DIR") {
        if !d.is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            if dir_writable(dir) {
                return dir.to_path_buf();
            }
        }
    }
    let local = std::env::var("LOCALAPPDATA").unwrap_or_else(|_| ".".into());
    PathBuf::from(local).join("Beacon")
}

/// Fully portable layout: EVERYTHING lives next to beacon.exe, so the whole
/// folder can be copied (or moved on a USB stick) from PC to PC.
///   <root>/releases/<tag>/…  + <root>/current (junction)
///   <root>/models/*.basalt
///   <root>/searxng/{app,runtime,settings.yml,version.json}
///   <root>/state/{presets.json,settings.json,downloads/}
///   <root>/logs/
#[derive(Clone)]
pub struct Layout {
    pub basalt_root: PathBuf,
    pub searxng_root: PathBuf,
    pub app_root: PathBuf,
}

impl Layout {
    pub fn new() -> Self {
        let root = data_root();
        Layout {
            basalt_root: root.clone(),
            searxng_root: root.join("searxng"),
            app_root: root,
        }
    }
    pub fn searxng_app(&self) -> PathBuf {
        self.searxng_root.join("app")
    }
    pub fn searxng_runtime(&self) -> PathBuf {
        self.searxng_root.join("runtime")
    }
    pub fn searxng_python(&self) -> PathBuf {
        self.searxng_runtime().join("python.exe")
    }
    pub fn searxng_settings(&self) -> PathBuf {
        self.searxng_root.join("settings.yml")
    }
    pub fn searxng_version_file(&self) -> PathBuf {
        self.searxng_root.join("version.json")
    }

    pub fn models_dir(&self) -> PathBuf {
        self.basalt_root.join("models")
    }
    pub fn releases_dir(&self) -> PathBuf {
        self.basalt_root.join("releases")
    }
    pub fn current_link(&self) -> PathBuf {
        self.basalt_root.join("current")
    }
    pub fn state_dir(&self) -> PathBuf {
        self.app_root.join("state")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.app_root.join("logs")
    }
    pub fn presets_path(&self) -> PathBuf {
        self.state_dir().join("presets.json")
    }
    pub fn app_settings_path(&self) -> PathBuf {
        self.state_dir().join("settings.json")
    }
    pub fn generated_config(&self) -> PathBuf {
        self.basalt_root.join("launcher-config.json")
    }
    pub fn downloads_dir(&self) -> PathBuf {
        self.state_dir().join("downloads")
    }
    pub fn basalt_log(&self) -> PathBuf {
        self.logs_dir().join("basalt.log")
    }
    pub fn searxng_log(&self) -> PathBuf {
        self.logs_dir().join("searxng.log")
    }
    pub fn searxng_err_log(&self) -> PathBuf {
        self.logs_dir().join("searxng.err.log")
    }
    pub fn launcher_log(&self) -> PathBuf {
        self.logs_dir().join("launcher.log")
    }
}

pub fn log_line(layout: &Layout, msg: &str) {
    let dir = layout.logs_dir();
    let _ = fs::create_dir_all(&dir);
    let path = layout.launcher_log();
    rotate_launcher_log(&path);
    if let Ok(mut fh) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(fh, "{msg}");
    }
}

const LAUNCHER_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

fn rotate_launcher_log(p: &Path) {
    if let Ok(md) = fs::metadata(p) {
        if md.len() >= LAUNCHER_LOG_MAX_BYTES {
            let backup = p.with_extension("log.1");
            let _ = fs::remove_file(&backup);
            let _ = fs::rename(p, &backup);
        }
    }
}

// ---------------------------------------------------------------- versions

fn parse_u32(s: &str) -> Option<u32> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse a release tag into (major, minor, patch). Accepts the owner's
/// `Basalt-RTX40-v1.2.3[-pre]`, legacy `v1.2.3[-pre]`, and plain `1.2.3`.
/// Anything else is rejected instead of guessing numbers out of the name.
pub fn parse_version(tag: &str) -> Option<(u32, u32, u32)> {
    let normalized = normalize_tag(tag);
    let rest = normalized
        .strip_prefix('v')
        .or_else(|| normalized.strip_prefix('V'))?;
    // Drop an optional pre-release/build suffix ("-beta.1", "+build").
    let core = rest.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parse_u32(parts.next()?)?;
    let minor = parse_u32(parts.next()?)?;
    let patch = parse_u32(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Canonical install/folder tag: `Basalt-RTX40-v0.3.12` -> `v0.3.12`;
/// `0.3.12` -> `v0.3.12`.
pub fn normalize_tag(tag: &str) -> String {
    let t = tag.trim();
    if t.len() >= "Basalt-RTX40-".len()
        && t[.."Basalt-RTX40-".len()].eq_ignore_ascii_case("Basalt-RTX40-")
    {
        let tail = &t["Basalt-RTX40-".len()..];
        return if tail.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            format!("v{tail}")
        } else {
            tail.to_string()
        };
    }
    if t.starts_with('v') || t.starts_with('V') {
        t.to_string()
    } else if t.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false) {
        format!("v{t}")
    } else {
        t.to_string()
    }
}

pub fn strip_extended_prefix(s: &str) -> &str {
    s.strip_prefix(r"\\?\").unwrap_or(s)
}

pub fn is_reparse_point(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    fs::symlink_metadata(path)
        .map(|m| m.file_attributes() & 0x400 != 0) // FILE_ATTRIBUTE_REPARSE_POINT
        .unwrap_or(false)
}

pub fn long_path(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        s.into_owned()
    } else {
        // The \\?\ prefix disables path normalisation: forward slashes are
        // rejected by the OS, so normalise them here.
        format!(r"\\?\{}", s.replace('/', "\\"))
    }
}

// ---------------------------------------------------------------- releases

#[derive(Clone)]
pub struct Release {
    pub tag: String,
    pub dir: PathBuf,
    pub exe: Option<PathBuf>,
}

impl Release {
    pub fn version(&self) -> Option<(u32, u32, u32)> {
        parse_version(&self.tag)
    }
    pub fn complete(&self) -> bool {
        self.exe.as_ref().map(|e| e.is_file()).unwrap_or(false)
            && self.dir.join("serve").join("server.py").is_file()
    }
}

pub fn release_from_dir(d: &Path) -> Release {
    let exe = d.join("bin").join("basalt.exe");
    Release {
        tag: d.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default(),
        dir: d.to_path_buf(),
        exe: if exe.is_file() { Some(exe) } else { None },
    }
}

pub fn list_releases(layout: &Layout) -> Vec<Release> {
    let mut out: Vec<Release> = Vec::new();
    let rd = layout.releases_dir();
    if let Ok(entries) = fs::read_dir(&rd) {
        let mut dirs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.is_dir() && parse_version(&p.file_name().unwrap_or_default().to_string_lossy()).is_some())
            .collect();
        dirs.sort();
        for d in dirs {
            out.push(release_from_dir(&d));
        }
    }
    // Legacy flat layout: engine files directly at the stable root.
    if layout.basalt_root.join("bin").join("basalt.exe").is_file()
        && layout.basalt_root.join("serve").join("server.py").is_file()
    {
        out.push(Release {
            tag: "(root install)".into(),
            dir: layout.basalt_root.clone(),
            exe: Some(layout.basalt_root.join("bin").join("basalt.exe")),
        });
    }
    out.sort_by(|a, b| {
        b.version()
            .unwrap_or((0, 0, 0))
            .cmp(&a.version().unwrap_or((0, 0, 0)))
            .then(b.tag.cmp(&a.tag))
    });
    out
}

/// Junction target of `path` (works for mklink /J junctions).
fn junction_target(path: &Path) -> Option<PathBuf> {
    if !is_reparse_point(path) {
        return None;
    }
    fs::read_link(path).ok().map(|t| PathBuf::from(strip_extended_prefix(&t.to_string_lossy())))
}

pub fn active_release(layout: &Layout) -> Option<Release> {
    let link = layout.current_link();
    if link.symlink_metadata().is_ok() {
        if let Some(target) = junction_target(&link) {
            if target.is_dir() {
                let mut rel = release_from_dir(&target);
                if rel.exe.is_none() {
                    rel.exe = Some(target.join("bin").join("basalt.exe"));
                }
                return Some(rel);
            }
        }
        // Junction exists but is dangling or unreadable: fall through.
    }
    let releases: Vec<Release> = list_releases(layout)
        .into_iter()
        .filter(|r| r.tag != "(root install)")
        .collect();
    if let Some(r) = releases.first() {
        return Some(r.clone());
    }
    list_releases(layout).into_iter().find(|r| r.tag == "(root install)")
}

/// Repair the `current` junction when it is missing or dangling — e.g. after
/// the whole Beacon folder was copied to another PC or moved to a new path.
/// Points it at the newest complete release. Returns the tag it switched to.
pub fn repair_current_link(layout: &Layout) -> Option<String> {
    let link = layout.current_link();
    let dangling = match link.symlink_metadata() {
        Ok(_) => match junction_target(&link) {
            Some(t) => !t.is_dir(),
            None => true,
        },
        Err(_) => true,
    };
    if !dangling {
        return None;
    }
    let latest = list_releases(layout)
        .into_iter()
        .find(|r| r.tag != "(root install)" && r.complete())?;
    match switch_current(layout, &latest.dir) {
        Ok(()) => Some(latest.tag),
        Err(_) => None,
    }
}

pub fn switch_current(layout: &Layout, release_dir: &Path) -> Result<(), String> {
    if !release_dir.is_dir() {
        return Err(format!(
            "Cannot switch 'current' to {}: the release folder does not exist.",
            release_dir.display()
        ));
    }
    if !release_dir.join("bin").join("basalt.exe").is_file() {
        return Err(format!(
            "Cannot switch 'current' to {}: bin\\basalt.exe is missing — it is not a complete release.",
            release_dir.display()
        ));
    }
    let link = layout.current_link();
    let mut prev_target: Option<PathBuf> = None;
    if link.symlink_metadata().is_ok() {
        if !is_reparse_point(&link) && link.is_dir() {
            return Err(format!(
                "'current' at {} is a real directory, not a junction; refusing to replace it. Move it aside manually first.",
                link.display()
            ));
        }
        prev_target = junction_target(&link);
        // Removing a junction removes the link only, never the target.
        if fs::remove_dir(&link).is_err() && fs::remove_file(&link).is_err() {
            return Err(format!("Could not remove old 'current' link {}: check permissions.", link.display()));
        }
    }
    let ok = run_cmd(
        "cmd",
        &[ "/C", "mklink", "/J", &link.to_string_lossy(), &release_dir.to_string_lossy() ],
        None,
    )
    .map(|o| o.status.success())
    .unwrap_or(false);
    if !ok {
        // Roll back: restore the previous link so 'current' is never left dangling.
        if let Some(prev) = &prev_target {
            let _ = run_cmd("cmd", &[ "/C", "mklink", "/J", &link.to_string_lossy(), &prev.to_string_lossy() ], None);
        }
        return Err(format!(
            "mklink /J failed — 'current' was not switched. Point it at a complete release manually if it is now missing."
        ));
    }
    Ok(())
}

/// Run a console program with no window, capturing output.
pub fn run_cmd(prog: &str, args: &[&str], cwd: Option<&Path>) -> Result<std::process::Output, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(std::process::Stdio::null());
    if let Some(c) = cwd {
        cmd.current_dir(c);
    }
    cmd.output().map_err(|e| format!("Failed to run {prog}: {e}"))
}

pub fn find_reparse_points(root: &Path, limit: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        if out.len() >= limit {
            break;
        }
        let rd = match fs::read_dir(&d) {
            Ok(rd) => rd,
            Err(_) => continue,
        };
        for e in rd.flatten() {
            let p = e.path();
            let md = match fs::symlink_metadata(&p) {
                Ok(m) => m,
                Err(_) => continue,
            };
            if md.file_attributes() & 0x400 != 0 {
                out.push(p);
            } else if md.is_dir() {
                stack.push(p);
            }
        }
    }
    out
}

pub fn rmtree_long(path: &Path) -> std::io::Result<()> {
    let md = fs::symlink_metadata(path)?;
    if md.file_attributes() & 0x400 != 0 {
        // Reparse point: remove the link itself.
        if md.is_dir() {
            fs::remove_dir(path)
        } else {
            fs::remove_file(path)
        }
    } else if md.is_dir() {
        for e in fs::read_dir(path)? {
            rmtree_long(&e?.path())?;
        }
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    }
}

// ---------------------------------------------------------------- model families / KV

#[derive(Clone, Debug, Deserialize)]
pub struct Family {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub max_context: Option<u64>,
    #[serde(default)]
    pub input: Vec<String>,
    #[serde(default)]
    pub experts_in_ram: bool,
    #[serde(default)]
    pub pack: Option<String>,
    #[serde(default)]
    pub guide: Option<String>,
}

pub fn load_families(engine_dir: Option<&Path>) -> Vec<Family> {
    let dir = match engine_dir {
        Some(d) => d,
        None => return Vec::new(),
    };
    let p = dir.join("docs").join("models").join("models.json");
    let text = match fs::read_to_string(&p) {
        Ok(t) => t.trim_start_matches('\u{feff}').to_string(),
        Err(_) => return Vec::new(),
    };
    let v: Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    v.get("models")
        .and_then(|m| m.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| serde_json::from_value::<Family>(m.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn vec_str(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

pub fn kv_fallback() -> HashMap<String, Vec<String>> {
    let mut m: HashMap<String, Vec<String>> = HashMap::new();
    m.insert("Qwen3.8-Flash-Next".into(), vec_str(&["fp16", "int8", "nvfp4", "q4_0", "k8v4", "k8v5"]));
    m.insert("Qwen4-35B-A3B".into(), vec_str(&["fp16", "int8", "nvfp4", "q4_0", "k8v4", "k8v5"]));
    m.insert("DeepSeek-V4.1-Flash".into(), vec_str(&["fp8", "fp16"]));
    m.insert("Qwen3.8-27B".into(), vec_str(&["fp16", "int8", "nvfp4", "k8v5"]));
    m.insert("Qwen3.6-35B-A3B".into(), vec_str(&["fp16", "int8", "nvfp4", "k8v5"]));
    m.insert("Hy4-flash".into(), vec_str(&["fp16", "fp8"]));
    m.insert("Inkling-2-Mini".into(), vec_str(&["fp16", "fp8", "int8", "nvfp4"]));
    m.insert("ERNIE-5.5-Flash".into(), vec_str(&["fp8", "fp16"]));
    m.insert("Gemma-4-26B-A4B".into(), vec_str(&["fp16", "fp8"]));
    m.insert("Gemma-4-31B".into(), vec_str(&["fp16", "fp8"]));
    m.insert("Gemma-4-12B".into(), vec_str(&["fp16", "fp8"]));
    m.insert("GLM-5.3-Flash".into(), vec_str(&["fp16"]));
    m
}

pub fn kv_info() -> Vec<(&'static str, &'static str)> {
    vec![
        ("fp16", "fp16 — model default for most families. Highest fidelity, ~2x int8 memory per token. Use when VRAM/RAM is plentiful."),
        ("int8", "int8 — about half fp16's KV memory; recommended for Qwen4-35B-A3B. Tiny quality cost, frees room for longer context."),
        ("fp8", "fp8 — 8-bit floating point, about half fp16 memory. The default for DeepSeek/ERNIE families."),
        ("nvfp4", "nvfp4 — 4-bit after rotation, about a quarter of fp16 memory (half of int8). More room for context/experts, slightly lower precision."),
        ("q4_0", "q4_0 — 4-bit after rotation, similar savings to nvfp4. Good experiment when VRAM is tight."),
        ("k8v4", "k8v4 — K int8 + V 4-bit (~77% of int8 bytes). Small savings; works with --kv-resident streaming."),
        ("k8v5", "k8v5 — rotated K8/V5 (~45% of fp16). Experimental; stays on one card, refuses --kv-resident."),
    ]
}

pub fn all_kv_formats() -> Vec<String> {
    let mut v: Vec<String> = kv_info().into_iter().map(|(k, _)| k.to_string()).collect();
    v.sort();
    v
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_lowercase()
}

fn family_for_header(header: &str, families: &[Family]) -> Vec<String> {
    let h = norm(header);
    let mut hits = Vec::new();
    for f in families {
        if norm(&f.id) == h || norm(&f.name) == h {
            hits.push(f.id.clone());
        }
    }
    if !hits.is_empty() {
        return hits;
    }
    if h.contains("gemma4") {
        return families
            .iter()
            .filter(|f| norm(&f.id).contains("gemma"))
            .map(|f| f.id.clone())
            .collect();
    }
    if h.is_empty() {
        return hits;
    }
    for f in families {
        if !f.name.is_empty() && (norm(&f.name).contains(&h) || h.contains(&norm(&f.name))) {
            hits.push(f.id.clone());
        }
    }
    hits
}

fn kv_formats_in_cell(cell: &str) -> Vec<String> {
    let mut fmts: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let canonical: HashMap<String, String> = kv_info().into_iter().map(|(k, _)| (k.to_string(), k.to_string())).collect();
    let chars: Vec<char> = cell.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '`' {
            // backtick span: keep as-is (unknown new formats must not be dropped)
            let mut j = i + 1;
            let mut tok = String::new();
            while j < chars.len() && chars[j] != '`' {
                tok.push(chars[j]);
                j += 1;
            }
            let t = tok.trim().to_string();
            if !t.is_empty() && !seen.contains(&t) {
                seen.insert(t.clone());
                fmts.push(t);
            }
            i = j + 1;
        } else if chars[i].is_ascii_alphanumeric() || chars[i] == '_' {
            let mut j = i;
            let mut word = String::new();
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                word.push(chars[j]);
                j += 1;
            }
            if let Some(c) = canonical.get(&word.to_lowercase()) {
                if !seen.contains(c) {
                    seen.insert(c.clone());
                    fmts.push(c.clone());
                }
            }
            i = j;
        } else {
            i += 1;
        }
    }
    fmts
}

pub fn parse_kv_map(engine_dir: Option<&Path>, families: &[Family]) -> HashMap<String, Vec<String>> {
    let mut result: HashMap<String, Vec<String>> = HashMap::new();
    if let Some(dir) = engine_dir {
        if !families.is_empty() {
            let p = dir.join("docs").join("models").join("index.md");
            if let Ok(text) = fs::read_to_string(&p) {
                let mut header: Option<Vec<String>> = None;
                'outer: for line in text.lines() {
                    let trimmed = line.trim().trim_matches('|');
                    let cells: Vec<String> = trimmed.split('|').map(|c| c.trim().to_string()).collect();
                    if header.is_none() {
                        if cells.len() >= 4 {
                            let hits = cells[1..].iter().filter(|c| !family_for_header(c, families).is_empty()).count();
                            if hits >= 2 {
                                header = Some(cells);
                                continue;
                            }
                        }
                    } else if let Some(h) = &header {
                        let first = cells.first().map(|s| s.replace('`', "").trim().to_string()).unwrap_or_default();
                        if first == "--kv" {
                            for (idx, cell) in cells.iter().enumerate().skip(1) {
                                if idx >= h.len() {
                                    break;
                                }
                                let fmts = kv_formats_in_cell(cell);
                                if fmts.is_empty() {
                                    continue;
                                }
                                for fid in family_for_header(&h[idx], families) {
                                    result.entry(fid).or_insert_with(|| fmts.clone());
                                }
                            }
                            break 'outer;
                        }
                    }
                }
            }
        }
    }
    let fallback = kv_fallback();
    for f in families {
        if !result.contains_key(&f.id) {
            if let Some(v) = fallback.get(&f.id) {
                result.insert(f.id.clone(), v.clone());
            }
        }
    }
    result
}

const FAMILY_HINTS: &[(&str, &str)] = &[
    ("qwen3.8-flash-next", "Qwen3.8-Flash-Next"),
    ("qwen38-flash", "Qwen3.8-Flash-Next"),
    ("qwen3.8-fn", "Qwen3.8-Flash-Next"),
    ("deepseek-v4.1", "DeepSeek-V4.1-Flash"),
    ("deepseek41", "DeepSeek-V4.1-Flash"),
    ("qwen3.8-27b", "Qwen3.8-27B"),
    ("qwen38-27b", "Qwen3.8-27B"),
    ("qwen4-35b", "Qwen4-35B-A3B"),
    ("qwen4exp", "Qwen4-35B-A3B"),
    ("qwen3.6-35b", "Qwen3.6-35B-A3B"),
    ("qwen36-35b", "Qwen3.6-35B-A3B"),
    ("hy4-flash", "Hy4-flash"),
    ("hy4flash", "Hy4-flash"),
    ("inkling-2", "Inkling-2-Mini"),
    ("inkling2", "Inkling-2-Mini"),
    ("ernie-5.5", "ERNIE-5.5-Flash"),
    ("ernie55", "ERNIE-5.5-Flash"),
    ("gemma-4-26b", "Gemma-4-26B-A4B"),
    ("gemma4-26b", "Gemma-4-26B-A4B"),
    ("gemma-4-31b", "Gemma-4-31B"),
    ("gemma4-31b", "Gemma-4-31B"),
    ("gemma-4-12b", "Gemma-4-12B"),
    ("gemma4-12b", "Gemma-4-12B"),
    ("glm-5.3", "GLM-5.3-Flash"),
    ("glm5", "GLM-5.3-Flash"),
];

pub fn family_for_filename(filename: &str, families: &[Family]) -> Option<Family> {
    let low = filename.to_lowercase();
    let known: HashMap<String, Family> = families.iter().map(|f| (f.id.clone(), f.clone())).collect();
    for (hint, fid) in FAMILY_HINTS {
        if low.contains(hint) {
            if let Some(f) = known.get(*fid) {
                return Some(f.clone());
            }
        }
    }
    None
}

pub fn installed_models(layout: &Layout) -> Vec<PathBuf> {
    let d = layout.models_dir();
    let mut out: Vec<PathBuf> = fs::read_dir(&d)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file() && p.extension().map(|e| e == "basalt").unwrap_or(false))
                .collect()
        })
        .unwrap_or_default();
    out.sort_by_key(|p| p.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default());
    out
}

// ---------------------------------------------------------------- hardware + fit

#[derive(Clone, Debug, Default)]
pub struct Hardware {
    pub gpu_name: String,
    pub vram_total_gib: f64,
    pub vram_free_gib: f64,
    pub ram_total_gib: f64,
    pub ram_free_gib: f64,
    pub disk_free_gib: f64,
    pub probed: bool,
}

#[repr(C)]
#[derive(Default)]
struct MemoryStatusEx {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

pub fn detect_hardware(layout: &Layout) -> Hardware {
    let mut hw = Hardware::default();
    // GPU via nvidia-smi
    if let Ok(out) = run_cmd(
        "nvidia-smi",
        &[
            "--query-gpu=name,memory.total,memory.free",
            "--format=csv,noheader,nounits",
        ],
        None,
    ) {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(line) = text.lines().next() {
                let parts: Vec<&str> = line.split(',').map(|p| p.trim()).collect();
                if parts.len() >= 3 && !parts[0].is_empty() {
                    hw.gpu_name = parts[0].to_string();
                    hw.vram_total_gib = parts[1].parse().unwrap_or(0.0) / 1024.0;
                    hw.vram_free_gib = parts[2].parse().unwrap_or(0.0) / 1024.0;
                }
            }
        }
    }
    // RAM via GlobalMemoryStatusEx
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalMemoryStatusEx(lpBuffer: *mut MemoryStatusEx) -> i32;
        }
        let mut m = MemoryStatusEx {
            dw_length: std::mem::size_of::<MemoryStatusEx>() as u32,
            ..Default::default()
        };
        if GlobalMemoryStatusEx(&mut m) != 0 {
            hw.ram_total_gib = m.ull_total_phys as f64 / (1i64 << 30) as f64;
            hw.ram_free_gib = m.ull_avail_phys as f64 / (1i64 << 30) as f64;
        }
    }
    // Disk
    let target = if layout.app_root.exists() {
        layout.app_root.clone()
    } else {
        layout.basalt_root.clone()
    };
    unsafe {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                lpDirectoryName: *const u16,
                lpFreeBytesAvailable: *mut u64,
                lpTotalNumberOfBytes: *mut u64,
                lpTotalNumberOfFreeBytes: *mut u64,
            ) -> i32;
        }
        let name = beacon_ui::ws(&target.to_string_lossy());
        let mut free: u64 = 0;
        if GetDiskFreeSpaceExW(name.as_ptr(), &mut free, std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
            hw.disk_free_gib = free as f64 / (1i64 << 30) as f64;
        }
    }
    hw.probed = hw.vram_total_gib > 0.0 || hw.ram_total_gib > 0.0;
    hw
}

pub fn fit_estimate(pack: &Value, hw: &Hardware, installed: bool) -> (String, String) {
    let get_f = |key: &str| pack.get(key).and_then(|v| v.as_f64());
    let size = get_f("sizeGiB");
    let vram = get_f("vramGiB");
    let ram = get_f("ramGiB");
    if size.is_none() && vram.is_none() && ram.is_none() {
        return (
            "Unknown (estimate)".into(),
            "No published size/placement data for this pack.".into(),
        );
    }
    let mut notes: Vec<String> = Vec::new();
    if !installed {
        if let (Some(s), true) = (size, hw.disk_free_gib > 0.0) {
            if hw.disk_free_gib < s * 1.05 {
                return (
                    "Not enough disk (estimate)".into(),
                    format!("Pack is ~{s:.1} GiB; only {:.0} GiB free on the model drive.", hw.disk_free_gib),
                );
            }
        }
    }
    let need_v = vram;
    let need_r = ram;
    if let Some(v) = need_v {
        notes.push(format!(
            "typical VRAM ~{v:.1} GiB (you have {:.1} GiB free of {:.0})",
            hw.vram_free_gib, hw.vram_total_gib
        ));
    }
    if let Some(r) = need_r {
        notes.push(format!(
            "typical RAM ~{r:.1} GiB (you have {:.1} GiB free of {:.0})",
            hw.ram_free_gib, hw.ram_total_gib
        ));
    }
    let experts_in_ram = pack.get("expertsInRam").and_then(|v| v.as_bool()).unwrap_or(false);
    if experts_in_ram || need_r.map(|r| r >= 8.0).unwrap_or(false) {
        if let Some(r) = need_r {
            if hw.ram_free_gib > 0.0 && r > hw.ram_free_gib * 1.15 {
                return (
                    "Likely too large for RAM (estimate)".into(),
                    format!("{}. Experts would spill to SSD and run very slowly.", notes.join("; ")),
                );
            }
        }
        if let (Some(v), Some(r)) = (need_v, need_r) {
            if hw.vram_free_gib > 0.0 && v > hw.vram_free_gib * 1.5 && r > hw.ram_free_gib * 0.75 {
                return (
                    "Tight / SSD spill likely (estimate)".into(),
                    format!("{}.", notes.join("; ")),
                );
            }
        }
        return (
            "Likely fits (estimate)".into(),
            format!("{}. Basalt splits MoE experts between VRAM and RAM.", notes.join("; ")),
        );
    }
    if let Some(v) = need_v {
        if hw.vram_free_gib > 0.0 && v > hw.vram_free_gib {
            return (
                "Likely too large for VRAM (estimate)".into(),
                format!(
                    "{}. Dense weights need GPU room; Basalt will not shrink them onto RAM the same way.",
                    notes.join("; ")
                ),
            );
        }
    }
    (
        "Likely fits (estimate)".into(),
        format!("{}.", notes.join("; ")),
    )
}

// ---------------------------------------------------------------- packs / library

pub fn load_packs() -> Vec<Value> {
    let text = include_str!("model_packs.json");
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("packs").and_then(|p| p.as_array()).cloned())
        .unwrap_or_default()
}

pub fn hf_resolve_url(repo: &str, filename: &str) -> String {
    format!("https://huggingface.co/{repo}/resolve/main/{filename}")
}

#[derive(Clone, Debug)]
pub struct LibraryRow {
    pub name: String,
    pub family_id: String,
    pub family_name: String,
    pub file: String,
    pub repo: String,
    pub size_gib: Option<f64>,
    pub installed: bool,
    pub installed_path: Option<PathBuf>,
    pub kv: Vec<String>,
    pub suggested_kv: String,
    pub suggested_context: u64,
    pub downloadable: bool,
    pub fit: String,
    pub fit_detail: String,
    pub notes: String,
}

pub fn build_library(layout: &Layout, hw: &Hardware) -> Vec<LibraryRow> {
    let active = active_release(layout);
    let engine_dir = active.as_ref().map(|r| r.dir.as_path());
    let families = load_families(engine_dir);
    let fam_by_id: HashMap<String, Family> = families.iter().map(|f| (f.id.clone(), f.clone())).collect();
    let kv_map = parse_kv_map(engine_dir, &families);
    let installed: HashMap<String, PathBuf> = installed_models(layout)
        .into_iter()
        .map(|p| (p.file_name().unwrap_or_default().to_string_lossy().to_lowercase(), p))
        .collect();
    let mut rows: Vec<LibraryRow> = Vec::new();
    let mut seen_files: HashSet<String> = HashSet::new();
    for pack in load_packs() {
        let fname = pack.get("file").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let fam = fam_by_id.get(pack.get("family").and_then(|v| v.as_str()).unwrap_or(""));
        let is_inst = !fname.is_empty() && installed.contains_key(&fname.to_lowercase());
        seen_files.insert(fname.to_lowercase());
        let (fit, fit_detail) = fit_estimate(&pack, hw, is_inst);
        rows.push(LibraryRow {
            name: pack
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(if fname.is_empty() { "?" } else { &fname })
                .to_string(),
            family_id: fam.map(|f| f.id.clone()).unwrap_or_default(),
            family_name: fam.map(|f| f.name.clone()).unwrap_or_default(),
            file: fname.clone(),
            repo: pack.get("repo").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            size_gib: pack.get("sizeGiB").and_then(|v| v.as_f64()),
            installed: is_inst,
            installed_path: installed.get(&fname.to_lowercase()).cloned(),
            kv: fam.map(|f| kv_map.get(&f.id).cloned().unwrap_or_default()).unwrap_or_default(),
            suggested_kv: pack.get("suggestedKv").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            suggested_context: pack.get("suggestedContext").and_then(|v| v.as_u64()).unwrap_or(32768),
            downloadable: pack.get("repo").and_then(|v| v.as_str()).is_some() && !fname.is_empty(),
            fit,
            fit_detail,
            notes: pack.get("notes").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        });
    }
    // Every supported family with no catalogue pack still appears (reference row).
    let covered: HashSet<String> = rows.iter().map(|r| r.family_id.clone()).collect();
    for fam in &families {
        if !covered.contains(&fam.id) {
            rows.push(LibraryRow {
                name: fam.name.clone(),
                family_id: fam.id.clone(),
                family_name: fam.name.clone(),
                file: String::new(),
                repo: String::new(),
                size_gib: None,
                installed: false,
                installed_path: None,
                kv: kv_map.get(&fam.id).cloned().unwrap_or_default(),
                suggested_kv: String::new(),
                suggested_context: 8192,
                downloadable: false,
                fit: "Unknown (estimate)".into(),
                fit_detail: "No published pack metadata yet — see the family guide.".into(),
                notes: "Supported by this Basalt version, but no downloadable pack is catalogued.".into(),
            });
        }
    }
    // Installed packs the catalogue doesn't know about.
    for (low, path) in installed {
        if !seen_files.contains(&low) {
            let fam = family_for_filename(&low, &families);
            rows.push(LibraryRow {
                name: path.file_name().unwrap_or_default().to_string_lossy().into_owned(),
                family_id: fam.as_ref().map(|f| f.id.clone()).unwrap_or_else(|| "?".into()),
                family_name: fam.as_ref().map(|f| f.name.clone()).unwrap_or_default(),
                file: low,
                repo: String::new(),
                size_gib: fs::metadata(&path).ok().map(|m| m.len() as f64 / (1i64 << 30) as f64),
                installed: true,
                installed_path: Some(path.clone()),
                kv: fam.as_ref().and_then(|f| kv_map.get(&f.id)).cloned().unwrap_or_default(),
                suggested_kv: String::new(),
                suggested_context: 8192,
                downloadable: false,
                fit: "Installed".into(),
                fit_detail: "Present in the models folder.".into(),
                notes: String::new(),
            });
        }
    }
    rows
}

// ---------------------------------------------------------------- presets

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Preset {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, rename = "max-context", skip_serializing_if = "Option::is_none")]
    pub max_context: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv: Option<String>,
    #[serde(default, rename = "fit-max-tokens", skip_serializing_if = "Option::is_none")]
    pub fit_max_tokens: Option<bool>,
    #[serde(default, rename = "max-running", skip_serializing_if = "Option::is_none")]
    pub max_running: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, rename = "top-p", skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, rename = "top-k", skip_serializing_if = "Option::is_none")]
    pub top_k: Option<i64>,
    #[serde(default, rename = "reasoning-effort", skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default, rename = "ram-reserve-mib", skip_serializing_if = "Option::is_none")]
    pub ram_reserve_mib: Option<i64>,
    #[serde(default, rename = "vram-reserve-mib", skip_serializing_if = "Option::is_none")]
    pub vram_reserve_mib: Option<i64>,
    #[serde(default, rename = "resident-budget-gib", skip_serializing_if = "Option::is_none")]
    pub resident_budget_gib: Option<f64>,
}

pub fn builtin_presets() -> Vec<Preset> {
    vec![
        Preset { name: "Daily".into(), max_context: Some(131072), kv: Some("int8".into()), fit_max_tokens: Some(true), max_running: Some(1), ram_reserve_mib: Some(2048), ..Default::default() },
        Preset { name: "Lean".into(), max_context: Some(65536), kv: Some("int8".into()), fit_max_tokens: Some(true), max_running: Some(1), ram_reserve_mib: Some(4096), vram_reserve_mib: Some(1024), ..Default::default() },
        Preset { name: "Wide".into(), max_context: Some(196608), kv: Some("int8".into()), fit_max_tokens: Some(true), max_running: Some(1), ram_reserve_mib: Some(4096), ..Default::default() },
        Preset { name: "Q4 KV (experiment)".into(), max_context: Some(131072), kv: Some("q4_0".into()), fit_max_tokens: Some(true), max_running: Some(1), ram_reserve_mib: Some(4096), ..Default::default() },
    ]
}

fn preset_from_config_file(path: &Path) -> Option<Preset> {
    let text = fs::read_to_string(path).ok()?;
    let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    let entry = data.get("models").and_then(|m| m.as_array()).and_then(|a| a.first()).cloned().unwrap_or(Value::Null);
    let engine = data.get("engine").cloned().unwrap_or(Value::Null);
    let nice = |stem: &str| -> String {
        match stem.to_lowercase().as_str() {
            "kvq4" => "KVQ4".into(),
            "daily" => "Daily".into(),
            "lean" => "Lean".into(),
            "wide" => "Wide".into(),
            other => other.replace('-', " ").to_string(),
        }
    };
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let stem = stem.strip_prefix("config-").unwrap_or(&stem);
    let mut p = Preset {
        name: nice(stem),
        max_context: entry.get("max-context").and_then(|v| v.as_i64()).or(Some(131072)),
        kv: entry.get("kv").and_then(|v| v.as_str()).map(|s| s.to_string()).or(Some("auto".into())),
        fit_max_tokens: Some(entry.get("fit-max-tokens").and_then(|v| v.as_bool()).unwrap_or(true)),
        max_running: entry.get("max-running").and_then(|v| v.as_i64()).or(Some(1)),
        ..Default::default()
    };
    if let Some(m) = entry.get("model").and_then(|v| v.as_str()) {
        if !m.trim().is_empty() {
            p.model = Some(Path::new(m.trim()).file_name().unwrap_or_default().to_string_lossy().into_owned());
        }
    }
    if let Some(v) = entry.get("temperature").and_then(|v| v.as_f64()) {
        p.temperature = Some(v);
    }
    if let Some(v) = entry.get("top-p").and_then(|v| v.as_f64()) {
        p.top_p = Some(v);
    }
    if let Some(v) = entry.get("top-k").and_then(|v| v.as_i64()) {
        p.top_k = Some(v);
    }
    if let Some(v) = entry.get("reasoning-effort").and_then(|v| v.as_str()) {
        p.reasoning_effort = Some(v.to_string());
    }
    if let Some(v) = entry.get("vram-reserve-mib").and_then(|v| v.as_i64()) {
        p.vram_reserve_mib = Some(v);
    }
    if let Some(v) = engine.get("ram-reserve-mib").and_then(|v| v.as_i64()) {
        p.ram_reserve_mib = Some(v);
    }
    if let Some(v) = engine.get("resident-budget-gib").and_then(|v| v.as_f64()) {
        p.resident_budget_gib = Some(v);
    }
    Some(p)
}

pub fn load_presets(layout: &Layout) -> Vec<Preset> {
    let p = layout.presets_path();
    if p.is_file() {
        if let Ok(text) = fs::read_to_string(&p) {
            if let Ok(data) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
                if let Some(arr) = data.get("presets").and_then(|v| v.as_array()) {
                    let presets: Vec<Preset> = arr
                        .iter()
                        .filter_map(|v| serde_json::from_value::<Preset>(v.clone()).ok())
                        .filter(|p| !p.name.is_empty())
                        .collect();
                    if !presets.is_empty() {
                        return presets;
                    }
                }
            }
        }
    }
    // Seed from the stable root's existing config-*.json files.
    let mut seeded: Vec<Preset> = Vec::new();
    if layout.basalt_root.is_dir() {
        if let Ok(rd) = fs::read_dir(&layout.basalt_root) {
            let mut cfgs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name().map(|n| n.to_string_lossy().starts_with("config-")).unwrap_or(false)
                        && !p.file_name().map(|n| n.to_string_lossy().ends_with(".totals.json")).unwrap_or(false)
                })
                .collect();
            cfgs.sort();
            for cfg in cfgs {
                if let Some(p) = preset_from_config_file(&cfg) {
                    seeded.push(p);
                }
            }
        }
    }
    if seeded.is_empty() {
        seeded = builtin_presets();
    }
    let _ = save_presets(layout, &seeded);
    seeded
}

pub fn save_presets(layout: &Layout, presets: &[Preset]) -> Result<(), String> {
    let _ = fs::create_dir_all(layout.state_dir());
    let clean: Vec<Value> = presets
        .iter()
        .filter(|p| !p.name.trim().is_empty())
        .map(|p| serde_json::to_value(p).unwrap_or(Value::Null))
        .filter(|v| !v.is_null())
        .collect();
    let tmp = layout.presets_path().with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&json!({ "presets": clean })).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    fs::rename(&tmp, layout.presets_path()).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- app settings

fn default_pi_sync() -> bool {
    true
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub start_minimized: bool,
    #[serde(default = "default_pi_sync")]
    pub pi_sync: bool,
}

pub fn load_app_settings(layout: &Layout) -> AppSettings {
    fs::read_to_string(layout.app_settings_path())
        .ok()
        .and_then(|t| serde_json::from_str::<AppSettings>(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

pub fn save_app_settings(layout: &Layout, s: &AppSettings) -> Result<(), String> {
    let _ = fs::create_dir_all(layout.state_dir());
    let tmp = layout.app_settings_path().with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(s).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    fs::rename(&tmp, layout.app_settings_path()).map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- autostart (registry)

const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "Beacon";

pub fn autostart_command() -> String {
    let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("beacon.exe"));
    let s = exe.to_string_lossy().into_owned();
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s
    }
}

pub fn autostart_enabled() -> bool {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let rk = beacon_ui::ws(RUN_KEY);
        let rv = beacon_ui::ws(RUN_VALUE);
        if RegOpenKeyExW(HKEY_CURRENT_USER, rk.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return false;
        }
        let mut buf = [0u16; 520];
        let mut len = (buf.len() * 2) as u32;
        let r = RegQueryValueExW(key, rv.as_ptr(), std::ptr::null_mut(), std::ptr::null_mut(),
                                 std::mem::transmute::<*mut u16, *mut u8>(buf.as_mut_ptr()), &mut len);
        RegCloseKey(key);
        r == 0
    }
}

pub fn set_autostart(enable: bool) -> Result<(), String> {
    use windows_sys::Win32::System::Registry::*;
    unsafe {
        let mut key: HKEY = std::ptr::null_mut();
        let rk = beacon_ui::ws(RUN_KEY);
        let rv = beacon_ui::ws(RUN_VALUE);
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            rk.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_SET_VALUE,
            std::ptr::null_mut(),
            &mut key,
            std::ptr::null_mut(),
        ) != 0
        {
            return Err("Registry refused the write (HKCU Run key).".into());
        }
        let r = if enable {
            let val = beacon_ui::ws(&autostart_command());
            RegSetValueExW(
                key,
                rv.as_ptr(),
                0,
                REG_SZ,
                std::mem::transmute::<*const u16, *const u8>(val.as_ptr()),
                (val.len() as u32 - 1) * 2,
            )
        } else {
            RegDeleteValueW(key, rv.as_ptr())
        };
        RegCloseKey(key);
        if r != 0 && !(enable && r == windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND) {
            return Err(format!("Registry write failed (code {r})."));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------- launch config

pub fn build_launch_config(
    layout: &Layout,
    preset: &Preset,
    model_path: &Path,
    families: &[Family],
    kv_map: &HashMap<String, Vec<String>>,
    force_kv: bool,
) -> (Value, Vec<String>) {
    let mut warnings: Vec<String> = Vec::new();
    let fam = family_for_filename(
        &model_path.file_name().unwrap_or_default().to_string_lossy(),
        families,
    );
    let supported_kv: Vec<String> = fam.as_ref().and_then(|f| kv_map.get(&f.id)).cloned().unwrap_or_default();
    let mut entry = Map::new();

    // Model path: relative to the config file (stable root) when possible.
    let rel = model_path.strip_prefix(&layout.basalt_root).ok();
    entry.insert(
        "model".into(),
        json!(rel.map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_else(|| model_path.to_string_lossy().into_owned())),
    );

    let mut ctx = preset.max_context.unwrap_or(8192);
    if let Some(f) = &fam {
        if let Some(maxc) = f.max_context {
            if (ctx as u64) > maxc {
                warnings.push(format!(
                    "Preset context {} exceeds {}'s maximum {}; clamped.",
                    ctx, f.name, maxc
                ));
                ctx = maxc as i64;
            }
        }
    }
    if ctx < 1024 {
        warnings.push("Context below 1,024 is unusual; raised to 8,192.".into());
        ctx = ctx.max(8192);
    }
    entry.insert("max-context".into(), json!(ctx));

    let kv = preset.kv.as_deref().unwrap_or("auto").trim();
    if !kv.is_empty() && kv != "auto" {
        if !supported_kv.is_empty() && !supported_kv.iter().any(|k| k == kv) {
            if !force_kv {
                warnings.push(format!(
                    "Preset KV '{kv}' is not supported by {} (supported: {}); using the model default.",
                    fam.as_ref().map(|f| f.name.as_str()).unwrap_or("this model"),
                    supported_kv.join(", ")
                ));
            } else {
                warnings.push(format!(
                    "KV '{kv}' forced for {} but it is NOT in the supported list ({}); the server may refuse to start.",
                    fam.as_ref().map(|f| f.name.as_str()).unwrap_or("this model"),
                    supported_kv.join(", ")
                ));
            }
        } else {
            entry.insert("kv".into(), json!(kv));
        }
    }
    if preset.fit_max_tokens.unwrap_or(true) {
        entry.insert("fit-max-tokens".into(), json!(true));
    }
    if let Some(v) = preset.max_running {
        entry.insert("max-running".into(), json!(v));
    }
    if let Some(v) = preset.temperature {
        entry.insert("temperature".into(), json!(v));
    }
    if let Some(v) = preset.top_p {
        entry.insert("top-p".into(), json!(v));
    }
    if let Some(v) = preset.top_k {
        entry.insert("top-k".into(), json!(v));
    }
    if let Some(v) = preset.reasoning_effort.as_deref().filter(|s| !s.is_empty()) {
        entry.insert("reasoning-effort".into(), json!(v));
    }
    if let Some(v) = preset.vram_reserve_mib {
        entry.insert("vram-reserve-mib".into(), json!(v));
    }

    let mut engine = Map::new();
    if let Some(v) = preset.ram_reserve_mib {
        engine.insert("ram-reserve-mib".into(), json!(v));
    }
    if let Some(v) = preset.resident_budget_gib {
        engine.insert("resident-budget-gib".into(), json!(v));
    }
    let mut config = Map::new();
    config.insert("version".into(), json!(2));
    config.insert("models".into(), json!([Value::Object(entry)]));
    if !engine.is_empty() {
        config.insert("engine".into(), Value::Object(engine));
    }
    let mut server = Map::new();
    server.insert("host".into(), json!("127.0.0.1"));
    server.insert("port".into(), json!(BASALT_PORT));
    config.insert("server".into(), Value::Object(server));
    (Value::Object(config), warnings)
}

pub fn write_launch_config(layout: &Layout, config: &Value) -> Result<PathBuf, String> {
    let _ = fs::create_dir_all(&layout.basalt_root);
    let tmp = layout.generated_config().with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(config).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    fs::rename(&tmp, layout.generated_config()).map_err(|e| e.to_string())?;
    Ok(layout.generated_config())
}

pub fn launch_existing_config(_layout: &Layout, config_path: &Path) -> Result<PathBuf, String> {
    let text = fs::read_to_string(config_path).map_err(|e| format!("Cannot read {}: {e}", config_path.display()))?;
    let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{}: {e}", config_path.display()))?;
    let has_models = data.get("models").and_then(|m| m.as_array()).map(|a| !a.is_empty()).unwrap_or(false);
    if !has_models {
        return Err(format!("{} has no 'models' list; not a Basalt v2 config.", config_path.display()));
    }
    Ok(config_path.to_path_buf())
}

// ---------------------------------------------------------------- Pi integration

pub fn pi_agent_dir() -> Option<PathBuf> {
    let d = match std::env::var("PI_CODING_AGENT_DIR") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir()?.join(".pi").join("agent"),
    };
    if d.is_dir() {
        Some(d)
    } else {
        None
    }
}

fn home_dir() -> Option<PathBuf> {
    std::env::var("USERPROFILE").ok().map(PathBuf::from)
}

pub fn pi_served_model(timeout: Duration) -> Option<(String, u64)> {
    let body = http_get_text(&format!("http://127.0.0.1:{BASALT_PORT}/v1/models"), timeout)?;
    let data: Value = serde_json::from_str(&body).ok()?;
    let arr = data
        .get("data")
        .or_else(|| data.get("models"))
        .and_then(|d| d.as_array())?;
    let mut fallback: Option<(String, u64)> = None;
    for m in arr {
        if let Some(id) = m.get("id").and_then(|i| i.as_str()) {
            let ctx = m
                .get("context_length")
                .and_then(|v| v.as_u64())
                .or_else(|| m.get("meta").and_then(|meta| meta.get("n_ctx")).and_then(|v| v.as_u64()))
                .unwrap_or(0);
            // While the engine is still loading, the entry can be listed
            // without a context window. Keep looking; a later entry (or a
            // later poll) may carry the real value.
            if ctx > 0 {
                return Some((id.to_string(), ctx));
            }
            if fallback.is_none() {
                fallback = Some((id.to_string(), 0));
            }
        }
    }
    fallback
}

/// Poll `/v1/models` until the engine reports a context window for the model
/// it is serving. Basalt binds its port seconds before the weights are loaded,
/// so a single immediate query returns no context — that is exactly how Pi
/// ended up keeping a stale `contextWindow`.
///
/// Returns the served `(id, context)`; `context` may still be `0` when the
/// timeout expires with the model listed but never reporting a size.
/// `None` means the endpoint never answered.
pub fn wait_for_served_model(timeout: Duration) -> Option<(String, u64)> {
    let start = std::time::Instant::now();
    let mut last: Option<(String, u64)> = None;
    loop {
        if let Some((id, ctx)) = pi_served_model(Duration::from_secs(5)) {
            if ctx > 0 {
                return Some((id, ctx));
            }
            last = Some((id, ctx));
        }
        if start.elapsed() >= timeout {
            return last;
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

// ---------------------------------------------------------------- served model info

/// Live snapshot of what Basalt is serving right now, merged from
/// `/v1/models`, `/props` and `/health`. Drives the "Served model" card and
/// the Pi context sync.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ServedModel {
    /// Model id exposed to clients (`/v1/models` → `id`).
    pub id: String,
    /// Model alias reported by `/props`.
    pub alias: String,
    /// Model file basename (``Qwen4-35B-A3B-NVFP4.basalt``).
    pub file: String,
    /// Full model path, when the engine reports one.
    pub path: String,
    /// Quantisation label parsed from the file name (``NVFP4``, ``STQ`` …).
    pub quant: String,
    /// Context window the engine actually serves (``n_ctx``).
    pub context: u64,
    /// Largest context this build/model allows (`/health` → `max_context`).
    pub max_context: u64,
    /// KV-cache format in use.
    pub kv: String,
    /// Concurrent slots.
    pub slots: u64,
    /// GPU count.
    pub gpus: u64,
    /// Weights loaded and ready.
    pub loaded: bool,
    /// Still loading weights.
    pub loading: bool,
    /// Model is asleep (unloaded from VRAM, instant wake).
    pub asleep: bool,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<i64>,
    /// Default reasoning effort and the efforts the model supports.
    pub reasoning_default: String,
    pub reasoning_efforts: Vec<String>,
    /// Engine build string from `/props`.
    pub engine: String,
}

/// Best-effort quantisation label from a Basalt model file name:
/// `Qwen4-35B-A3B-NVFP4.basalt` → `NVFP4`, `…-STQ-2.750bpw-12GB.basalt` → `STQ 2.750bpw`.
pub fn quant_from_model_file(name: &str) -> String {
    const KNOWN: [&str; 18] = [
        "nvfp4", "mxfp4", "fp16", "fp8", "bf16", "int8", "int4", "iq4_xs", "iq4_nl",
        "iq3_xs", "q8_0", "q6_k", "q5_k", "q4_k", "q4_0", "awq", "gptq", "stq",
    ];
    let stem = Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let parts: Vec<&str> = stem
        .split(|c| c == '-' || c == '_' || c == ' ')
        .filter(|p| !p.is_empty())
        .collect();
    for (i, part) in parts.iter().enumerate() {
        let low = part.to_lowercase();
        if KNOWN.contains(&low.as_str()) {
            // STQ files carry their bits-per-weight in the next token.
            if let Some(next) = parts.get(i + 1) {
                if next.to_lowercase().ends_with("bpw") {
                    return format!("{} {}", part.to_uppercase(), next);
                }
            }
            return part.to_uppercase();
        }
    }
    String::new()
}

/// Merge `/v1/models`, `/props` and `/health` into one snapshot.
/// `None` when the engine does not answer `/v1/models` at all.
pub fn served_model(timeout: Duration) -> Option<ServedModel> {
    let base = format!("http://127.0.0.1:{BASALT_PORT}");
    let body = http_get_text(&format!("{base}/v1/models"), timeout)?;
    let data: Value = serde_json::from_str(&body).ok()?;
    let arr = data
        .get("data")
        .or_else(|| data.get("models"))
        .and_then(|d| d.as_array())?;
    let entry = arr.first()?;

    let mut m = ServedModel {
        id: entry.get("id").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
        loaded: entry
            .get("status")
            .and_then(|s| s.get("value"))
            .and_then(|v| v.as_str())
            .map(|s| s.eq_ignore_ascii_case("loaded"))
            .unwrap_or(false),
        asleep: entry.get("asleep").and_then(|v| v.as_bool()).unwrap_or(false),
        ..Default::default()
    };
    m.context = entry
        .get("context_length")
        .and_then(|v| v.as_u64())
        .or_else(|| entry.get("meta").and_then(|meta| meta.get("n_ctx")).and_then(|v| v.as_u64()))
        .unwrap_or(0);
    if let Some(b) = entry.get("basalt") {
        m.kv = b.get("kv").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        m.slots = b.get("slots").and_then(|v| v.as_u64()).unwrap_or(0);
        m.gpus = b.get("gpus").and_then(|v| v.as_u64()).unwrap_or(0);
    }
    if m.kv.is_empty() {
        m.kv = entry
            .get("kv")
            .and_then(|k| k.get("default"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
    }
    if let Some(r) = entry.get("reasoning") {
        m.reasoning_default = r.get("default_effort").and_then(|v| v.as_str()).unwrap_or_default().to_string();
        m.reasoning_efforts = r
            .get("supported_efforts")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_default();
    }

    // /props — model path, alias, sampling defaults, engine build.
    let props = http_get_text(&format!("{base}/props"), timeout)
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    if let Some(p) = props.as_ref().and_then(|p| p.as_object()) {
        if let Some(path) = p.get("model_path").and_then(|v| v.as_str()) {
            m.path = path.to_string();
            m.file = Path::new(path)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
        }
        if let Some(a) = p.get("model_alias").and_then(|v| v.as_str()) {
            m.alias = a.to_string();
        }
        if m.context == 0 {
            m.context = p
                .get("default_generation_settings")
                .and_then(|g| g.get("n_ctx"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        }
        if m.slots == 0 {
            m.slots = p.get("total_slots").and_then(|v| v.as_u64()).unwrap_or(0);
        }
        if p.get("is_sleeping").and_then(|v| v.as_bool()).unwrap_or(false) {
            m.asleep = true;
        }
        if let Some(params) = p
            .get("default_generation_settings")
            .and_then(|g| g.get("params"))
        {
            m.temperature = params.get("temperature").and_then(|v| v.as_f64());
            m.top_p = params.get("top_p").and_then(|v| v.as_f64());
            m.top_k = params.get("top_k").and_then(|v| v.as_i64());
        }
        if let Some(b) = p.get("build_info").and_then(|v| v.as_str()) {
            m.engine = b.to_string();
        }
    }

    // /health — max context, loading flag.
    if let Some(h) = http_get_text(&format!("{base}/health"), timeout).and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
        m.max_context = h.get("max_context").and_then(|v| v.as_u64()).unwrap_or(0);
        if m.context == 0 {
            m.context = m.max_context;
        }
        if h.get("loading").and_then(|v| v.as_bool()).unwrap_or(false) {
            m.loading = true;
        }
        if h.get("loaded").and_then(|v| v.as_bool()).unwrap_or(false) {
            m.loaded = true;
        }
        if let Some(model) = h.get("model").and_then(|v| v.as_str()) {
            if m.id.is_empty() {
                m.id = model.to_string();
            }
        }
    }
    if m.alias.is_empty() {
        m.alias = m.id.clone();
    }
    if m.quant.is_empty() {
        m.quant = quant_from_model_file(&m.file);
    }
    Some(m)
}

// ---------------------------------------------------------------- active launch

/// The preset the user last launched from Beacon. Lets the UI name the running
/// preset even when Beacon was restarted (or attached to the server) between
/// the launch and now.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct ActiveLaunch {
    #[serde(default)]
    pub preset: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub context: u64,
    #[serde(default)]
    pub kv: String,
}

pub fn active_launch_path(layout: &Layout) -> PathBuf {
    layout.state_dir().join("active-launch.json")
}

pub fn save_active_launch(layout: &Layout, rec: &ActiveLaunch) {
    let _ = fs::create_dir_all(layout.state_dir());
    if let Ok(text) = serde_json::to_string_pretty(rec) {
        let _ = fs::write(active_launch_path(layout), text);
    }
}

pub fn load_active_launch(layout: &Layout) -> Option<ActiveLaunch> {
    let text = fs::read_to_string(active_launch_path(layout)).ok()?;
    serde_json::from_str::<ActiveLaunch>(text.trim_start_matches('\u{feff}')).ok()
}

/// Name of the preset that produced the running model, or `None` when the
/// server was started from something Beacon does not know about.
pub fn match_active_preset(layout: &Layout, presets: &[Preset], served: &ServedModel) -> Option<String> {
    let file_matches = |a: &str, b: &str| {
        !a.is_empty() && !b.is_empty() && a.eq_ignore_ascii_case(b)
    };
    let rec = load_active_launch(layout).filter(|r| !r.preset.is_empty());
    let rec_file_ok = rec
        .as_ref()
        .map(|r| r.model.is_empty() || file_matches(&r.model, &served.file))
        .unwrap_or(false);
    // 1) The launch record Beacon wrote when the user hit Launch, when the
    //    context matches what the engine serves.
    if let Some(r) = rec.as_ref() {
        if rec_file_ok && (r.context == 0 || served.context == 0 || r.context == served.context) {
            return Some(r.preset.clone());
        }
    }
    // 2) Match the served model file and context against the presets.
    if !served.file.is_empty() && served.context > 0 {
        for p in presets {
            let Some(pm) = p.model.as_deref() else { continue };
            let pfile = Path::new(pm)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| pm.to_string());
            if file_matches(&pfile, &served.file)
                && p.max_context.map(|c| c as u64) == Some(served.context)
            {
                return Some(p.name.clone());
            }
        }
    }
    // 3) Same model file as the last launch but a different context: the
    //    engine clamped it (fit-max-tokens, KV budget) — it is still that
    //    preset.
    if rec_file_ok {
        if let Some(r) = rec {
            return Some(r.preset);
        }
    }
    None
}

/// Context the model would get from a generated launch config, used as a
/// fallback when the engine never reports a context window.
pub fn config_context_hint(config_path: &Path) -> Option<u64> {
    let text = fs::read_to_string(config_path).ok()?;
    let data: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    data.get("models")
        .and_then(|m| m.as_array())
        .and_then(|a| a.first())
        .and_then(|m| m.get("max-context"))
        .and_then(|v| v.as_u64())
        .filter(|v| *v > 0)
}

fn backup_once(path: &Path) {
    if path.exists() {
        let bak = path.with_extension(format!("{}bak", path.extension().map(|e| format!("{}.", e.to_string_lossy())).unwrap_or_default()));
        // Overwrite each time so the backup is the version just before this write.
        let _ = fs::copy(path, &bak);
    }
}

/// Returns `None` when the file does not exist. Any read, parse or shape error
/// is returned instead of being treated as an empty file, so callers never
/// overwrite a file they failed to understand.
fn read_json_object(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?;
    match value {
        Value::Object(m) => Ok(Some(m)),
        _ => Err(format!("{} is not a JSON object", path.display())),
    }
}

fn write_json_atomic(path: &Path, obj: &Value) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(obj).unwrap_or_else(|_| "{}".into()))?;
    fs::rename(&tmp, path)
}

pub fn sync_pi_config(
    model_id: &str,
    display_name: &str,
    context_window: u64,
    agent_dir: Option<&Path>,
    set_default: bool,
) -> String {
    let agent = match agent_dir {
        Some(d) => d.to_path_buf(),
        None => match pi_agent_dir() {
            Some(d) => d,
            None => return "Pi sync skipped: no Pi agent directory found (~/.pi/agent).".into(),
        },
    };
    let reported_context = if context_window == 0 { None } else { Some(context_window) };
    let max_tokens_for = |ctx: u64| (ctx / 4).clamp(1, 32768).min(ctx);

    let models_path = agent.join("models.json");
    let mut models_obj = match read_json_object(&models_path) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => return format!("Pi sync failed: {e}"),
    };
    let mut providers = models_obj
        .get("providers")
        .and_then(|p| p.as_object())
        .cloned()
        .unwrap_or_default();
    let mut prov = providers
        .get("basalt")
        .and_then(|p| p.as_object())
        .cloned()
        .unwrap_or_default();
    let mut models: Vec<Value> = prov
        .get("models")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default();

    let mut replaced = false;
    for m in models.iter_mut() {
        if m.get("id").and_then(|i| i.as_str()) == Some(model_id) {
            let mut merged = m.clone();
            if let Some(obj) = merged.as_object_mut() {
                obj.insert("id".into(), json!(model_id));
                // Respect a user-renamed entry: keep its name.
                if !obj.get("name").and_then(|n| n.as_str()).map(|s| !s.is_empty()).unwrap_or(false) {
                    obj.insert("name".into(), json!(display_name));
                }
                obj.insert("reasoning".into(), json!(true));
                // Unknown context from the server must not overwrite a known value.
                if let Some(ctx) = reported_context {
                    obj.insert("contextWindow".into(), json!(ctx));
                    obj.insert("maxTokens".into(), json!(max_tokens_for(ctx)));
                }
            }
            *m = merged;
            replaced = true;
            break;
        }
    }
    let effective_ctx = reported_context.unwrap_or(8192);
    if !replaced {
        let ctx = effective_ctx;
        models.push(json!({
            "id": model_id,
            "name": display_name,
            "contextWindow": ctx,
            "maxTokens": max_tokens_for(ctx),
            "reasoning": true,
        }));
    }
    prov.insert("models".into(), Value::Array(models));
    providers.insert("basalt".into(), Value::Object(prov));
    models_obj.insert("providers".into(), Value::Object(providers));
    let data = Value::Object(models_obj);
    backup_once(&models_path);
    if let Err(e) = write_json_atomic(&models_path, &data) {
        return format!("Pi sync failed writing models.json: {e}");
    }

    let mut note = String::new();
    if set_default {
        let settings_path = agent.join("settings.json");
        let mut settings_obj = match read_json_object(&settings_path) {
            Ok(m) => m.unwrap_or_default(),
            Err(e) => return format!("Pi models.json synced, but {e}"),
        };
        // Only fill in a default when the user has none; never overwrite it.
        let has_provider = settings_obj.get("defaultProvider").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false);
        let has_model = settings_obj.get("defaultModel").and_then(|v| v.as_str()).map(|s| !s.is_empty()).unwrap_or(false);
        if !has_provider && !has_model {
            settings_obj.insert("defaultProvider".into(), json!("basalt"));
            settings_obj.insert("defaultModel".into(), json!(model_id));
            backup_once(&settings_path);
            if let Err(e) = write_json_atomic(&settings_path, &Value::Object(settings_obj)) {
                return format!("Pi models.json synced, but settings.json write failed: {e}");
            }
            note = ", default model set".into();
        }
    }
    let action = if replaced { "updated" } else { "added" };
    format!(
        "Pi config synced: {model_id} {action} (context {effective_ctx}{note}). Open /model in Pi — or start a new session — to pick it up."
    )
}

/// Context window currently written for `model_id` in Pi's `models.json`
/// (the `basalt` provider). Used by the UI to show whether Pi is in sync with
/// what the engine actually serves.
pub fn pi_model_context(agent_dir: Option<&Path>, model_id: &str) -> Option<u64> {
    let agent = match agent_dir {
        Some(d) => d.to_path_buf(),
        None => pi_agent_dir()?,
    };
    let obj = read_json_object(&agent.join("models.json")).ok()??;
    let models = obj
        .get("providers")?
        .get("basalt")?
        .get("models")?
        .as_array()?;
    for m in models {
        if m.get("id").and_then(|i| i.as_str()) == Some(model_id) {
            return m.get("contextWindow").and_then(|v| v.as_u64());
        }
    }
    None
}

// ---------------------------------------------------------------- HTTP (plain)

pub fn http_get_text(url: &str, timeout: Duration) -> Option<String> {
    let (code, body) = crate::http::get_text(url, timeout.as_secs().max(1)).ok()?;
    if (200..300).contains(&code) {
        Some(body)
    } else {
        None
    }
}

// ---------------------------------------------------------------- processes

/// True when a process is listening for IPv4 TCP connections on `port`.
///
/// This reads the TCP listener table (`GetExtendedTcpTable`, ~0.1 ms) instead
/// of opening a connection: on Windows, a connect() to a closed loopback port
/// takes ~2 seconds to be refused, which stalled the UI thread whenever a
/// service was stopped. `_timeout` is kept for API compatibility.
pub fn tcp_open(port: u16, _timeout: Duration) -> bool {
    port_owner(port).is_some()
}

/// Port -> owning PID via GetExtendedTcpTable (no subprocess).
pub fn port_owner(port: u16) -> Option<u32> {
    use windows_sys::Win32::NetworkManagement::IpHelper::*;
    use windows_sys::Win32::Networking::WinSock::AF_INET;
    const MIB_TCP_STATE_LISTENING: u32 = 2;
    unsafe {
        let mut size: u32 = 0;
        let r = GetExtendedTcpTable(
            std::ptr::null_mut(),
            &mut size,
            0,
            AF_INET as u32,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        );
        // First call only sizes the buffer: 122 = ERROR_INSUFFICIENT_BUFFER.
        if (r != 0 && r != 122) || size == 0 {
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let r = GetExtendedTcpTable(
            buf.as_mut_ptr() as *mut core::ffi::c_void,
            &mut size,
            0,
            AF_INET as u32,
            TCP_TABLE_OWNER_PID_ALL,
            0,
        );
        if r != 0 {
            return None;
        }
        let num_entries = *(buf.as_ptr() as *const u32);
        let rows = buf.as_ptr().add(4) as *const MIB_TCPROW_OWNER_PID;
        for i in 0..num_entries {
            let row = &*rows.add(i as usize);
            if row.dwState != MIB_TCP_STATE_LISTENING {
                continue;
            }
            // dwLocalPort is stored in network byte order.
            let host_port = u16::from_be(row.dwLocalPort as u16);
            if host_port == port {
                return Some(row.dwOwningPid);
            }
        }
        None
    }
}

/// One Toolhelp snapshot: (pid, parent pid, image name).
fn proc_table() -> Vec<(u32, u32, String)> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
    let mut out = Vec::new();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE {
            return out;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                out.push((
                    entry.th32ProcessID,
                    entry.th32ParentProcessID,
                    String::from_utf16_lossy(&entry.szExeFile[..end]),
                ));
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    out
}

pub fn process_image(pid: u32) -> String {
    proc_table()
        .into_iter()
        .find(|(p, _, _)| *p == pid)
        .map(|(_, _, name)| name)
        .unwrap_or_default()
}

static SPAWN_REGISTRY: OnceLock<Mutex<HashMap<u32, String>>> = OnceLock::new();

fn spawn_registry() -> &'static Mutex<HashMap<u32, String>> {
    SPAWN_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn register_spawn(pid: u32, image: &str) {
    if let Ok(mut g) = spawn_registry().lock() {
        g.insert(pid, image.to_string());
    }
}

pub fn spawned_pids() -> HashSet<u32> {
    spawn_registry()
        .lock()
        .map(|g| g.keys().copied().collect())
        .unwrap_or_default()
}

/// Image name recorded when Beacon spawned `pid` (None if not a Beacon spawn).
pub fn spawned_image(pid: u32) -> Option<String> {
    spawn_registry().lock().ok().and_then(|g| g.get(&pid).cloned())
}

/// Highest ancestor of `pid` (including itself) that Beacon spawned.
/// basalt.exe spawns a python.exe that owns port 8080, so the port owner is
/// a *descendant* of the PID we registered.
pub fn spawned_ancestor(pid: u32) -> Option<u32> {
    let spawned = spawned_pids();
    let table = proc_table();
    let mut cur = pid;
    let mut found = None;
    for _ in 0..8 {
        if spawned.contains(&cur) {
            found = Some(cur);
        }
        match table.iter().find(|(p, _, _)| *p == cur) {
            Some((_, ppid, _)) if *ppid != 0 && *ppid != cur => cur = *ppid,
            _ => break,
        }
    }
    found
}

#[derive(Clone, Debug)]
pub struct ServiceStatus {
    pub running: bool,
    pub pid: Option<u32>,
    pub image: String,
    pub internal: bool,
}

/// Owner PID, image name and "did Beacon spawn it" — from a single process
/// snapshot plus one TCP table lookup (no blocking calls).
fn owner_info(port: u16) -> (Option<u32>, String, bool) {
    let pid = match port_owner(port) {
        Some(p) => p,
        None => return (None, String::new(), false),
    };
    let table = proc_table();
    let image = table
        .iter()
        .find(|(p, _, _)| *p == pid)
        .map(|(_, _, n)| n.clone())
        .unwrap_or_default();
    let spawned = spawned_pids();
    let mut cur = pid;
    let mut internal = false;
    for _ in 0..8 {
        if spawned.contains(&cur) {
            internal = true;
            break;
        }
        match table.iter().find(|(p, _, _)| *p == cur) {
            Some((_, ppid, _)) if *ppid != 0 && *ppid != cur => cur = *ppid,
            _ => break,
        }
    }
    (Some(pid), image, internal)
}

pub fn basalt_status() -> ServiceStatus {
    let (pid, image, internal) = owner_info(BASALT_PORT);
    ServiceStatus { running: pid.is_some(), pid, image, internal }
}

pub fn searxng_status() -> ServiceStatus {
    let (pid, image, internal) = owner_info(SEARXNG_PORT);
    ServiceStatus { running: pid.is_some(), pid, image, internal }
}

pub fn stop_process_tree(pid: u32, expect_images: &[&str]) -> Result<(), String> {
    let image = process_image(pid);
    if !expect_images.is_empty() {
        if image.is_empty() {
            return Err(format!(
                "Refusing to kill PID {pid}: could not confirm the image of the process — the PID may have been reused; no kill performed."
            ));
        }
        if !expect_images.iter().any(|e| e.eq_ignore_ascii_case(&image)) {
            return Err(format!(
                "Refusing to kill PID {pid}: its image '{image}' is not one of {}.",
                expect_images.join(", ")
            ));
        }
    }
    let out = run_cmd("taskkill", &[ "/PID", &pid.to_string(), "/T", "/F" ], None)
        .map_err(|e| e)?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "taskkill failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn spawn_no_window(
    prog: &str,
    args: &[&str],
    cwd: &Path,
    stdout_path: &Path,
    stderr_path: Option<&Path>,
    env_extra: &[(&str, &str)],
) -> Result<u32, String> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    let _ = fs::create_dir_all(cwd);
    if let Some(p) = stdout_path.parent() {
        let _ = fs::create_dir_all(p);
    }
    let out = fs::OpenOptions::new().create(true).append(true).open(stdout_path)
        .map_err(|e| format!("Cannot open log {}: {e}", stdout_path.display()))?;
    let err = match stderr_path {
        Some(p) => Some(
            fs::OpenOptions::new().create(true).append(true).open(p)
                .map_err(|e| format!("Cannot open log {}: {e}", p.display()))?,
        ),
        None => None,
    };
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .current_dir(cwd)
        .creation_flags(0x0800_0000)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(out))
        .stderr(match err {
            Some(f) => std::process::Stdio::from(f),
            None => std::process::Stdio::null(),
        });
    for (k, v) in env_extra {
        cmd.env(k, v);
    }
    let child = cmd.spawn().map_err(|e| format!("Failed to start {prog}: {e}"))?;
    let pid = child.id();
    // The child is detached: our exit must never kill the services.
    std::mem::forget(child);
    Ok(pid)
}

pub fn basalt_command(layout: &Layout, config_path: &Path) -> Result<(String, Vec<String>, PathBuf), String> {
    let active = active_release(layout).ok_or_else(|| {
        format!(
            "No usable Basalt engine found under {} (expected current\\bin\\basalt.exe).",
            layout.basalt_root.display()
        )
    })?;
    let exe = active.exe.ok_or_else(|| "Active release has no bin\\basalt.exe.".to_string())?;
    Ok((
        exe.to_string_lossy().into_owned(),
        vec!["serve".into(), "--config".into(), config_path.to_string_lossy().into_owned()],
        layout.basalt_root.clone(),
    ))
}

pub fn searxng_command(layout: &Layout) -> Result<(String, Vec<String>, PathBuf, Vec<(String, String)>), String> {
    let py = layout.searxng_python();
    let app = layout.searxng_app();
    if !py.is_file() || !app.join("searx").join("webapp.py").is_file() {
        return Err("SearXNG is not installed yet. Open the Search tab and click 'Install SearXNG'.".to_string());
    }
    if !layout.searxng_settings().is_file() {
        return Err(format!("SearXNG settings file missing: {}", layout.searxng_settings().display()));
    }
    Ok((
        py.to_string_lossy().into_owned(),
        vec!["-m".into(), "searx.webapp".into()],
        app.clone(),
        vec![
            ("PYTHONPATH".into(), app.to_string_lossy().into_owned()),
            ("SEARXNG_SETTINGS_PATH".into(), layout.searxng_settings().to_string_lossy().into_owned()),
            ("SEARXNG_SECRET".into(), searxng_secret(layout)),
        ],
    ))
}

/// The instance secret from settings.yml (empty when the key is missing;
/// `ensure_settings` always writes one).
pub fn searxng_secret(layout: &Layout) -> String {
    if let Ok(text) = fs::read_to_string(layout.searxng_settings()) {
        for line in text.lines() {
            if let Some(rest) = line.trim_start().strip_prefix("secret_key:") {
                let v = rest.trim().trim_matches('"').trim_matches('\'').trim();
                if !v.is_empty() {
                    return v.to_string();
                }
            }
        }
    }
    String::new()
}

pub fn start_basalt(layout: &Layout, config_path: &Path) -> Result<u32, String> {
    let st = basalt_status();
    if st.running {
        return Err(format!(
            "Basalt is already running on port {BASALT_PORT} (PID {}). Beacon will not start a second copy.",
            st.pid.unwrap_or_default()
        ));
    }
    let (prog, args, cwd) = basalt_command(layout, config_path)?;
    let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let pid = spawn_no_window(&prog, &args_ref, &cwd, &layout.basalt_log(), None, &[])?;
    register_spawn(pid, "basalt.exe");
    Ok(pid)
}

pub fn start_searxng(layout: &Layout) -> Result<u32, String> {
    let st = searxng_status();
    if st.running {
        return Err(format!(
            "SearXNG is already running on port {SEARXNG_PORT} (PID {}). Beacon will not start a second copy.",
            st.pid.unwrap_or_default()
        ));
    }
    let (prog, args, cwd, env) = searxng_command(layout)?;
    let args_ref: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let env_ref: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    let pid = spawn_no_window(
        &prog,
        &args_ref,
        &cwd,
        &layout.searxng_log(),
        Some(&layout.searxng_err_log()),
        &env_ref,
    )?;
    register_spawn(pid, "python.exe");
    Ok(pid)
}

pub fn wait_for_port(port: u16, timeout: Duration, cancel: Option<&AtomicBool>) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false) {
            return false;
        }
        if tcp_open(port, Duration::from_millis(400)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    false
}

// ---------------------------------------------------------------- log tailing

struct TailEntry {
    offset: u64,
    pending: String,
    lines: Vec<String>,
    max_lines: usize,
}

static TAIL_CACHE: OnceLock<Mutex<HashMap<String, TailEntry>>> = OnceLock::new();

fn tail_cache() -> &'static Mutex<HashMap<String, TailEntry>> {
    TAIL_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn tail_file(path: &Path, max_lines: usize) -> String {
    let key = path.to_string_lossy().into_owned();
    let size = match fs::metadata(path) {
        Ok(m) => m.len(),
        Err(_) => return "(no log file yet)".into(),
    };
    let mut cache = match tail_cache().lock() {
        Ok(c) => c,
        Err(_) => return String::new(),
    };
    let ent = cache.entry(key).or_insert_with(|| TailEntry {
        offset: 0,
        pending: String::new(),
        lines: Vec::with_capacity(max_lines),
        max_lines,
    });
    if ent.max_lines != max_lines {
        ent.offset = 0;
        ent.pending.clear();
        ent.lines.clear();
        ent.max_lines = max_lines;
    }
    if size < ent.offset {
        ent.offset = 0;
        ent.pending.clear();
        ent.lines.clear();
    }
    if size > ent.offset {
        if let Ok(mut fh) = fs::File::open(path) {
            if ent.offset == 0 && size > 512_000 {
                let _ = fh.seek(SeekFrom::End(-(512_000i64)));
            } else {
                let _ = fh.seek(SeekFrom::Start(ent.offset));
            }
            let mut data = Vec::new();
            let _ = fh.read_to_end(&mut data);
            ent.offset = fh.stream_position().unwrap_or(ent.offset);
            let mut chunk = std::mem::take(&mut ent.pending);
            chunk.push_str(&String::from_utf8_lossy(&data));
            let mut parts: Vec<&str> = chunk.split('\n').collect();
            ent.pending = parts.pop().unwrap_or("").to_string();
            for ln in parts {
                ent.lines.push(ln.trim_end_matches('\r').to_string());
            }
            while ent.lines.len() > ent.max_lines {
                ent.lines.remove(0);
            }
        }
    }
    ent.lines.join("\n")
}

// ---------------------------------------------------------------- single instance

/// Handle of the process-wide single-instance mutex, kept alive for the
/// lifetime of the process (the value is the raw Win32 HANDLE).
static SINGLE_INSTANCE_HANDLE: OnceLock<usize> = OnceLock::new();

pub fn single_instance_guard() -> bool {
    use windows_sys::Win32::Foundation::*;
    use windows_sys::Win32::System::Threading::*;
    unsafe {
        // One fixed name for every copy of Beacon, so no build, data folder
        // or environment variable can start a second instance.
        let name = beacon_ui::ws("Beacon_Launcher_SingleInstance");
        let h = CreateMutexW(std::ptr::null(), 0, name.as_ptr());
        let err = get_last_error();
        if h.is_null() {
            // Fail closed: if we cannot create/open the mutex (for example
            // ERROR_ACCESS_DENIED because the running copy has different
            // privileges), refuse to start rather than risk a second instance.
            return false;
        }
        if err == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            return false;
        }
        let _ = SINGLE_INSTANCE_HANDLE.set(h as usize);
        true
    }
}

fn get_last_error() -> u32 {
    unsafe { windows_sys::Win32::Foundation::GetLastError() }
}
#[cfg(test)]
mod pi_sync_tests {
    use super::*;

    fn temp_agent_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "beacon-pi-test-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn model_entry_written_and_existing_data_kept() {
        let dir = temp_agent_dir("merge");
        fs::write(
            dir.join("models.json"),
            r#"{"providers":{"other":{"models":[{"id":"o1"}]},"basalt":{"models":[{"id":"m1","name":"Mine","contextWindow":128000,"maxTokens":8000}]}}}"#,
        )
        .unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{"defaultProvider":"deepseek","defaultModel":"chat","theme":"dark"}"#,
        )
        .unwrap();

        // Unknown context must not shrink the existing entry; default must stay.
        let msg = sync_pi_config("m1", "m1", 0, Some(&dir), true);
        assert!(msg.contains("updated"), "{msg}");
        let models: Value = serde_json::from_str(&fs::read_to_string(dir.join("models.json")).unwrap()).unwrap();
        assert_eq!(models["providers"]["other"]["models"][0]["id"], "o1");
        let m1 = &models["providers"]["basalt"]["models"][0];
        assert_eq!(m1["name"], "Mine");
        assert_eq!(m1["contextWindow"], 128000);
        assert_eq!(m1["maxTokens"], 8000);
        let settings: Value = serde_json::from_str(&fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings["defaultProvider"], "deepseek");
        assert_eq!(settings["defaultModel"], "chat");
        assert_eq!(settings["theme"], "dark");

        // A new model is added with a valid maxTokens and first-run default.
        let msg = sync_pi_config("m2", "m2", 100000, Some(&dir), true);
        assert!(msg.contains("added"), "{msg}");
        let models: Value = serde_json::from_str(&fs::read_to_string(dir.join("models.json")).unwrap()).unwrap();
        let m2 = &models["providers"]["basalt"]["models"][1];
        assert_eq!(m2["id"], "m2");
        assert_eq!(m2["contextWindow"], 100000);
        assert_eq!(m2["maxTokens"], 25000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_default_is_filled_only_when_unset() {
        let dir = temp_agent_dir("default");
        let msg = sync_pi_config("m1", "m1", 32768, Some(&dir), true);
        assert!(msg.contains("default model set"), "{msg}");
        let settings: Value = serde_json::from_str(&fs::read_to_string(dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings["defaultProvider"], "basalt");
        assert_eq!(settings["defaultModel"], "m1");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn malformed_files_are_not_overwritten() {
        let dir = temp_agent_dir("bad");
        let bad_models = "{ not json";
        fs::write(dir.join("models.json"), bad_models).unwrap();
        fs::write(dir.join("settings.json"), r#"{"defaultProvider":"deepseek","defaultModel":"chat"}"#).unwrap();
        let msg = sync_pi_config("m1", "m1", 32768, Some(&dir), true);
        assert!(msg.contains("Pi sync failed"), "{msg}");
        assert_eq!(fs::read_to_string(dir.join("models.json")).unwrap(), bad_models);

        fs::write(dir.join("models.json"), r#"{"providers":{}}"#).unwrap();
        let bad_settings = "{ broken";
        fs::write(dir.join("settings.json"), bad_settings).unwrap();
        let msg = sync_pi_config("m1", "m1", 32768, Some(&dir), true);
        assert!(msg.contains("invalid JSON"), "{msg}");
        assert_eq!(fs::read_to_string(dir.join("settings.json")).unwrap(), bad_settings);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_tag_adds_v_after_prefix() {
        assert_eq!(normalize_tag("Basalt-RTX40-0.3.12"), "v0.3.12");
        assert_eq!(parse_version("Basalt-RTX40-0.3.12"), Some((0, 3, 12)));
    }

    #[test]
    fn quant_is_read_from_the_model_file_name() {
        assert_eq!(quant_from_model_file("Qwen4-35B-A3B-NVFP4.basalt"), "NVFP4");
        assert_eq!(quant_from_model_file("Qwen4-35B-A3B-STQ-2.750bpw-12GB.basalt"), "STQ 2.750bpw");
        assert_eq!(quant_from_model_file("Gemma-4-26B-A4B-it-NVFP4-F8.basalt"), "NVFP4");
        assert_eq!(quant_from_model_file("Inkling-2-Mini-NVFP4-MX8.basalt"), "NVFP4");
        assert_eq!(quant_from_model_file("mystery-model.basalt"), "");
    }

    #[test]
    fn pi_model_context_reads_the_written_entry() {
        let dir = temp_agent_dir("pi-ctx");
        sync_pi_config("Qwen4-35B-A3B", "Qwen4-35B-A3B", 262144, Some(&dir), false);
        assert_eq!(pi_model_context(Some(&dir), "Qwen4-35B-A3B"), Some(262144));
        assert_eq!(pi_model_context(Some(&dir), "not-there"), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn active_preset_matches_served_model_and_context() {
        let dir = temp_agent_dir("preset-match");
        let layout = Layout {
            basalt_root: dir.clone(),
            searxng_root: dir.join("searxng"),
            app_root: dir.clone(),
        };
        let presets = vec![
            Preset { name: "Eco 128K".into(), model: Some("Qwen4-35B-A3B-NVFP4.basalt".into()), max_context: Some(131072), ..Default::default() },
            Preset { name: "Eco 256K".into(), model: Some("Qwen4-35B-A3B-NVFP4.basalt".into()), max_context: Some(262144), ..Default::default() },
        ];
        let served = ServedModel {
            id: "Qwen4-35B-A3B".into(),
            file: "Qwen4-35B-A3B-NVFP4.basalt".into(),
            context: 262144,
            ..Default::default()
        };
        // No launch record: match by model file + context.
        assert_eq!(match_active_preset(&layout, &presets, &served).as_deref(), Some("Eco 256K"));
        // A launch record for the 256K preset wins and names the preset even
        // when the engine clamps the context.
        save_active_launch(
            &layout,
            &ActiveLaunch {
                preset: "Eco 256K".into(),
                model: "Qwen4-35B-A3B-NVFP4.basalt".into(),
                context: 262144,
                kv: "int8".into(),
            },
        );
        let clamped = ServedModel { context: 196608, ..served.clone() };
        assert_eq!(match_active_preset(&layout, &presets, &clamped).as_deref(), Some("Eco 256K"));
        // A stale record (other model) falls back to preset matching; an
        // unknown model yields no preset at all.
        let other = ServedModel {
            id: "Other".into(),
            file: "Other-model.basalt".into(),
            context: 32768,
            ..Default::default()
        };
        assert_eq!(match_active_preset(&layout, &presets, &other), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
