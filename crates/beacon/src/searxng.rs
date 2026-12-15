//! SearXNG management: portable, self-contained install / update.
//!
//! Everything lives inside <Beacon>/searxng/:
//!   app/          SearXNG source (downloaded from GitHub, replaced on update)
//!   runtime/      Windows embeddable Python + pip-installed dependencies
//!   settings.yml  user configuration (generated once, never overwritten)
//!   version.json  installed commit + date
//!
//! Because the runtime is the embeddable CPython distribution (not a venv)
//! and all paths are resolved relative to the executable folder, the whole
//! Beacon folder can be copied to another PC and SearXNG keeps working —
//! no system Python required.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::core::*;

pub const SEARXNG_REPO: &str = "searxng/searxng";
pub const PYTHON_EMBED_VERSION: &str = "3.12.10";
pub const PYTHON_EMBED_URL: &str =
    "https://www.python.org/ftp/python/3.12.10/python-3.12.10-embed-amd64.zip";
pub const GET_PIP_URL: &str = "https://bootstrap.pypa.io/get-pip.py";

#[derive(Clone, Debug, Default)]
pub struct SearxVersion {
    pub commit: String,
    pub date: String,
}

impl SearxVersion {
    pub fn short(&self) -> String {
        self.commit.chars().take(7).collect()
    }
}

/// Installed SearXNG version, if any (from searxng/version.json).
pub fn installed_version(layout: &Layout) -> Option<SearxVersion> {
    let text = fs::read_to_string(layout.searxng_version_file()).ok()?;
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    Some(SearxVersion {
        commit: v.get("commit").and_then(|c| c.as_str()).unwrap_or("").to_string(),
        date: v.get("date").and_then(|c| c.as_str()).unwrap_or("").to_string(),
    })
}

/// True when SearXNG source, Python runtime and settings are all in place.
pub fn is_installed(layout: &Layout) -> bool {
    layout.searxng_python().is_file()
        && layout.searxng_app().join("searx").join("webapp.py").is_file()
        && layout.searxng_settings().is_file()
}

/// Latest commit on the SearXNG default branch (GitHub API).
pub fn fetch_latest_commit() -> Result<SearxVersion, String> {
    let url = format!("https://api.github.com/repos/{SEARXNG_REPO}/commits?per_page=1");
    let out = run_cmd(
        "curl.exe",
        &[
            "-sS", "--fail", "--max-time", "20", "-A", USER_AGENT,
            "-H", "Accept: application/vnd.github+json", &url,
        ],
        None,
    )
    .map_err(|e| format!("Could not reach GitHub ({e}). Check the network and retry."))?;
    if !out.status.success() {
        let code = out.status.code().unwrap_or(0);
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(match code {
            22 if err.contains("403") => {
                "GitHub rejected the request (403) — most likely an API rate limit. Wait a few minutes and check again.".to_string()
            }
            _ => format!("Could not reach GitHub ({err}). Check the network and retry."),
        });
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: Value = serde_json::from_str(&text).map_err(|_| "GitHub returned a malformed response.".to_string())?;
    let first = v.get(0).ok_or_else(|| "GitHub returned an empty commit list.".to_string())?;
    let commit = first.get("sha").and_then(|s| s.as_str()).unwrap_or("").to_string();
    let date = first
        .get("commit")
        .and_then(|c| c.get("committer"))
        .and_then(|c| c.get("date"))
        .and_then(|d| d.as_str())
        .unwrap_or("")
        .to_string();
    if commit.is_empty() {
        return Err("GitHub returned no commit information.".into());
    }
    Ok(SearxVersion { commit, date })
}

fn now_iso() -> String {
    // Seconds since the epoch is enough for the version record; no chrono needed.
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    format!("{secs}")
}

fn random_hex_64() -> String {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let mut hasher = Sha256::new();
    hasher.update(format!("beacon-{nanos}-{}", std::process::id()).as_bytes());
    let mut out = String::new();
    for _ in 0..2 {
        hasher.update(out.as_bytes());
        let d = hasher.finalize_reset();
        out = format!("{d:x}{out}");
        out.truncate(64);
    }
    out
}

/// Download `url` to `dest` (blocking). Resumes an existing `.part` file.
pub fn download_blocking(url: &str, dest: &Path, stage: &dyn Fn(&str)) -> Result<(), String> {
    let _ = fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")));
    let part = PathBuf::from(format!("{}.part", dest.to_string_lossy()));
    let _ = fs::remove_file(&part);
    stage(&format!("Downloading {} …", dest.file_name().unwrap_or_default().to_string_lossy()));
    let part_s = long_path(&part);
    let out = run_cmd(
        "curl.exe",
        &["-L", "-sS", "--fail", "--retry", "2", "--max-time", "600", "-A", USER_AGENT, "-o", part_s.as_str(), url],
        None,
    )
    .map_err(|e| format!("Download failed ({e}). Check the network and retry."))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let _ = fs::remove_file(&part);
        return Err(format!("Download failed for {url}: {err}"));
    }
    fs::rename(&part, dest).map_err(|e| format!("Could not finish download: {e}"))?;
    Ok(())
}

/// Map an archive member name to a safe path under `dest`. Returns None for
/// directories entries, traversal attempts and names that are not valid on
/// Windows (e.g. SearXNG's utils/templates files containing ':').
fn safe_member_target(dest: &Path, name: &str) -> Option<PathBuf> {
    let mut p = dest.to_path_buf();
    let mut any = false;
    for comp in name.split(|c| c == '/' || c == '\\') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." {
            return None;
        }
        if comp
            .chars()
            .any(|c| matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*') || (c as u32) < 32)
            || comp.ends_with('.')
            || comp.ends_with(' ')
        {
            return None;
        }
        p.push(comp);
        any = true;
    }
    if any {
        Some(p)
    } else {
        None
    }
}

/// Zip-slip-safe extraction. Returns the single top-level folder when the
/// archive wraps everything in one, otherwise `dest` itself. Members whose
/// names cannot exist on Windows are skipped.
pub fn extract_zip(zip_path: &Path, dest: &Path) -> Result<PathBuf, String> {
    let file = fs::File::open(zip_path).map_err(|e| format!("Cannot open archive: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Archive is not a valid zip: {e}"))?;
    let _ = rmtree_long(dest);
    fs::create_dir_all(dest).map_err(|e| format!("Cannot create {}: {e}", dest.display()))?;
    let dest_resolved = fs::canonicalize(dest).map_err(|e| e.to_string())?;
    for i in 0..archive.len() {
        let f = archive.by_index(i).map_err(|e| e.to_string())?;
        if f.is_dir() || f.name().ends_with('/') {
            continue;
        }
        let target = match safe_member_target(dest, f.name()) {
            Some(t) => t,
            None => continue,
        };
        let parent = target.parent().unwrap_or(dest);
        let resolved = fs::canonicalize(parent).unwrap_or_else(|_| dest_resolved.clone());
        if !resolved.starts_with(&dest_resolved) && resolved != dest_resolved {
            return Err(format!("Unsafe path in archive: {:?}", f.name()));
        }
    }
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).map_err(|e| e.to_string())?;
        if f.is_dir() || f.name().ends_with('/') {
            continue;
        }
        let target = match safe_member_target(dest, f.name()) {
            Some(t) => t,
            None => continue,
        };
        if let Some(p) = target.parent() {
            fs::create_dir_all(long_path(p)).map_err(|e| format!("Cannot create {}: {e}", p.display()))?;
        }
        let mut out = fs::File::create(long_path(&target)).map_err(|e| format!("Cannot write {}: {e}", target.display()))?;
        std::io::copy(&mut f, &mut out).map_err(|e| e.to_string())?;
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files = 0usize;
    if let Ok(rd) = fs::read_dir(dest) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                dirs.push(e.path());
            } else {
                files += 1;
            }
        }
    }
    if files == 0 && dirs.len() == 1 {
        Ok(dirs.remove(0))
    } else {
        Ok(dest.to_path_buf())
    }
}

/// SearXNG is developed on Linux; one module imports the Unix-only `pwd`
/// module unconditionally. Patch it so the app starts on Windows (same
/// minimal fix the upstream Windows install guide applies).
fn apply_windows_patches(layout: &Layout, stage: &dyn Fn(&str)) {
    let p = layout.searxng_app().join("searx").join("valkeydb.py");
    let Ok(text) = fs::read_to_string(&p) else { return };
    if text.contains("except ImportError:") && text.contains("pwd is not None") {
        return;
    }
    stage("Applying Windows compatibility patch …");
    let mut out = text.replace(
        "\nimport pwd\n",
        "\ntry:\n    import pwd  # Unix-only; not available on Windows\nexcept ImportError:\n    pwd = None\n",
    );
    out = out.replace(
        "        _pw = pwd.getpwuid(os.getuid())\n        logger.exception(\"[%s (%s)] can't connect valkey DB ...\", _pw.pw_name, _pw.pw_uid)",
        "        if pwd is not None:\n            _pw = pwd.getpwuid(os.getuid())\n            logger.exception(\"[%s (%s)] can't connect valkey DB ...\", _pw.pw_name, _pw.pw_uid)\n        else:\n            logger.exception(\"can't connect valkey DB ...\")",
    );
    if out != text {
        let _ = fs::write(&p, out);
    }
}

/// Create <searxng>/settings.yml from the shipped default, with a fresh
/// random secret key. Never overwrites an existing settings file.
fn ensure_settings(layout: &Layout, stage: &dyn Fn(&str)) -> Result<(), String> {
    let path = layout.searxng_settings();
    if path.is_file() {
        return Ok(());
    }
    stage("Creating SearXNG settings.yml …");
    let default_path = layout.searxng_app().join("searx").join("settings.yml");
    let text = fs::read_to_string(&default_path)
        .map_err(|e| format!("SearXNG default settings not found at {}: {e}", default_path.display()))?;
    let secret = random_hex_64();
    let mut out = String::with_capacity(text.len());
    let mut replaced = false;
    let mut json_added = false;
    for line in text.lines() {
        if !replaced && line.trim_start().starts_with("secret_key:") {
            out.push_str(&format!("  secret_key: \"{secret}\"\n"));
            replaced = true;
        } else {
            out.push_str(line);
            out.push('\n');
            // The JSON response format is what agents / web_search use; the
            // shipped default only enables HTML.
            if !json_added && line.trim() == "formats:" {
                out.push_str("    - json\n");
                json_added = true;
            }
        }
    }
    if !replaced {
        out.push_str(&format!("\nserver:\n  secret_key: \"{secret}\"\n"));
    }
    fs::write(&path, out).map_err(|e| format!("Cannot write {}: {e}", path.display()))?;
    Ok(())
}

/// Patch the embeddable-Python `._pth` file so `site` and `Lib/site-packages`
/// are active (required for pip-installed packages).
fn fix_pth(runtime: &Path) -> Result<(), String> {
    let mut pth: Option<PathBuf> = None;
    if let Ok(rd) = fs::read_dir(runtime) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name.starts_with("python") && name.ends_with("._pth") {
                pth = Some(e.path());
                break;
            }
        }
    }
    let pth = pth.ok_or_else(|| "Python embeddable distribution has no ._pth file.".to_string())?;
    let text = fs::read_to_string(&pth).map_err(|e| e.to_string())?;
    let mut out = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t == "#import site" {
            out.push_str("import site\n");
        } else if t == "import site" || t == "Lib/site-packages" || t == "Lib\\site-packages" || t == "..\\app" {
            // handled below
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    // `..\app` puts the portable SearXNG source on sys.path; a `._pth` file
    // makes Python ignore PYTHONPATH, so this is the only way with the
    // embeddable distribution.
    out.push_str("Lib\\site-packages\n..\\app\nimport site\n");
    fs::write(&pth, out).map_err(|e| e.to_string())
}

fn stage_noop(_: &str) {}

/// Download the Python embeddable runtime + bootstrap pip (first install only).
fn ensure_runtime(layout: &Layout, stage: &dyn Fn(&str)) -> Result<(), String> {
    let runtime = layout.searxng_runtime();
    let python = layout.searxng_python();
    let downloads = layout.downloads_dir();
    if !python.is_file() {
        let zip_path = downloads.join(format!("python-{PYTHON_EMBED_VERSION}-embed-amd64.zip"));
        if !zip_path.is_file() {
            download_blocking(PYTHON_EMBED_URL, &zip_path, stage)?;
        }
        stage("Extracting Python runtime …");
        let tmp = runtime.with_file_name("runtime.staging");
        extract_zip(&zip_path, &tmp)?;
        let _ = rmtree_long(&runtime);
        fs::rename(&tmp, &runtime).map_err(|e| format!("Cannot install Python runtime: {e}"))?;
        let _ = fs::remove_file(&zip_path);
    }
    fix_pth(&runtime)?;

    let py_s = python.to_string_lossy().into_owned();
    let pip_ok = run_cmd(&py_s, &["-m", "pip", "--version"], Some(&runtime))
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !pip_ok {
        let getpip = downloads.join("get-pip.py");
        if !getpip.is_file() {
            download_blocking(GET_PIP_URL, &getpip, stage)?;
        }
        stage("Bootstrapping pip …");
        let gp_s = getpip.to_string_lossy().into_owned();
        let out = run_cmd(
            &py_s,
            &[gp_s.as_str(), "--no-warn-script-location", "--disable-pip-version-check"],
            Some(&runtime),
        )?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let tail: Vec<&str> = err.lines().rev().take(6).collect();
            return Err(format!("pip bootstrap failed:\n{}", tail.into_iter().rev().collect::<Vec<_>>().join("\n")));
        }
        let _ = fs::remove_file(&getpip);
    }
    Ok(())
}

/// Install pip dependencies from searxng/app/requirements.txt into the
/// bundled runtime.
pub fn install_dependencies(layout: &Layout, stage: &dyn Fn(&str)) -> Result<(), String> {
    let python = layout.searxng_python();
    let app = layout.searxng_app();
    let req = app.join("requirements.txt");
    if !req.is_file() {
        return Err(format!("SearXNG requirements file not found at {}.", req.display()));
    }
    ensure_runtime(layout, stage)?;
    stage("Installing Python dependencies (first time can take a few minutes) …");
    let py_s = python.to_string_lossy().into_owned();
    let req_s = req.to_string_lossy().into_owned();
    let out = run_cmd(
        &py_s,
        &[
            "-m", "pip", "install", "--upgrade", "--no-warn-script-location",
            "--disable-pip-version-check", "--no-input", "-r", req_s.as_str(),
        ],
        Some(&app),
    )?;
    if !out.status.success() {
        let text = format!(
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).rev().take(8).collect();
        return Err(format!(
            "Installing SearXNG dependencies failed:\n{}",
            lines.into_iter().rev().collect::<Vec<_>>().join("\n")
        ));
    }
    Ok(())
}

/// Install or update SearXNG to the given commit. Keeps settings.yml, state
/// and the Python runtime; replaces app/ and refreshes the dependencies.
/// Blocking — call from a worker thread.
pub fn install_or_update(
    layout: &Layout,
    version: &SearxVersion,
    stage: &dyn Fn(&str),
) -> Result<String, String> {
    if version.commit.is_empty() {
        return Err("No SearXNG version specified.".into());
    }
    let download = layout.downloads_dir();
    let _ = fs::create_dir_all(&download);
    let zip_name = format!("searxng-{}.zip", version.short());
    let zip_path = download.join(&zip_name);
    if !zip_path.is_file() {
        let url = format!(
            "https://codeload.github.com/{SEARXNG_REPO}/zip/{}",
            version.commit
        );
        download_blocking(&url, &zip_path, stage)?;
    }
    stage("Extracting SearXNG source …");
    let staging = layout.searxng_root.join(".app.staging");
    let root = extract_zip(&zip_path, &staging)?;
    if !root.join("searx").join("webapp.py").is_file() {
        let _ = rmtree_long(&staging);
        return Err("The downloaded archive does not look like a SearXNG source tree (searx/webapp.py missing).".into());
    }
    let app = layout.searxng_app();
    let old = layout.searxng_root.join(".app.old");
    let _ = rmtree_long(&old);
    if app.exists() {
        fs::rename(&app, &old).map_err(|e| format!("Cannot replace the old SearXNG source (is SearXNG running? Stop it first): {e}"))?;
    }
    if let Err(e) = fs::rename(&root, &app) {
        if old.exists() {
            let _ = fs::rename(&old, &app);
        }
        let _ = rmtree_long(&staging);
        return Err(format!("Cannot move the new SearXNG source into place: {e}"));
    }
    let _ = rmtree_long(&staging);
    let _ = rmtree_long(&old);
    let _ = fs::remove_file(&zip_path);

    apply_windows_patches(layout, stage);
    ensure_settings(layout, stage)?;
    install_dependencies(layout, stage)?;

    let record = json!({
        "commit": version.commit,
        "date": version.date,
        "installed_at": now_iso(),
    });
    let tmp = layout.searxng_version_file().with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string_pretty(&record).unwrap_or_default())
        .map_err(|e| format!("Cannot write version record: {e}"))?;
    fs::rename(&tmp, layout.searxng_version_file()).map_err(|e| e.to_string())?;
    log_line(layout, &format!("SearXNG installed at commit {}", version.short()));
    Ok(format!("SearXNG {} installed", version.short()))
}

/// Reinstall / update pip dependencies without touching the source tree.
pub fn repair_dependencies(layout: &Layout, stage: &dyn Fn(&str)) -> Result<String, String> {
    if !layout.searxng_app().join("requirements.txt").is_file() {
        return Err("SearXNG source is not installed yet. Install SearXNG first.".into());
    }
    install_dependencies(layout, stage)?;
    Ok("SearXNG dependencies are up to date.".into())
}

pub fn stage_silent(s: &str) {
    stage_noop(s)
}
