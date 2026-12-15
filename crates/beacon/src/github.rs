//! GitHub releases: check, download, verify (SHA-256), install via staged
//! folder + junction switch, and conservative cleanup. Safety rules:
//! - no digest published => refuse unless the user explicitly confirms,
//! - zip-slip-safe extraction, staged as `.beacon-staging-<tag>`,
//! - rollback of the junction on any failure,
//! - cleanup never deletes anything doubtful (junctions, real models).

use std::fs;
use std::os::windows::fs::MetadataExt;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::core::*;

#[derive(Clone, Debug, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    #[serde(rename = "browser_download_url", default)]
    pub url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub digest: String,
}

impl ReleaseAsset {
    pub fn sha256(&self) -> String {
        self.digest
            .strip_prefix("sha256:")
            .map(|s| s.trim().to_lowercase())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug)]
pub struct UpstreamRelease {
    pub tag: String,
    pub name: String,
    pub url: String,
    pub assets: Vec<ReleaseAsset>,
}

impl UpstreamRelease {
    pub fn windows_asset(&self) -> Option<&ReleaseAsset> {
        self.assets.iter().find(|a| {
            a.name.to_lowercase().ends_with(".zip") && a.name.to_lowercase().contains("window")
        })
    }
}

pub fn fetch_latest_release() -> Result<UpstreamRelease, String> {
    let url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let out = run_cmd(
        "curl.exe",
        &[
            "-sS",
            "--fail",
            "--max-time",
            "20",
            "-A",
            USER_AGENT,
            "-H",
            "Accept: application/vnd.github+json",
            &url,
        ],
        None,
    )
    .map_err(|e| format!("Could not reach GitHub ({e}). Check the network and retry."))?;
    if !out.status.success() {
        let code = out.status.code().unwrap_or(0);
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        // curl exit 22 = HTTP error; parse the code from stderr if present.
        return Err(match code {
            22 => {
                if err.contains("403") {
                    "GitHub rejected the request (403) — most likely an API rate limit. Wait a few minutes and check again.".to_string()
                } else if err.contains("404") {
                    "No 'latest' release found on GitHub yet (404). The upstream repo may not have published any releases.".to_string()
                } else {
                    format!("GitHub API returned an HTTP error ({err}).")
                }
            }
            _ => format!("Could not reach GitHub ({err}). Check the network and retry."),
        });
    }
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: Value = serde_json::from_str(&text).map_err(|_| "GitHub returned a malformed response.".to_string())?;
    let assets: Vec<ReleaseAsset> = v
        .get("assets")
        .and_then(|a| a.as_array())
        .map(|arr| arr.iter().filter_map(|a| serde_json::from_value::<ReleaseAsset>(a.clone()).ok()).collect())
        .unwrap_or_default();
    Ok(UpstreamRelease {
        tag: v.get("tag_name").and_then(|t| t.as_str()).unwrap_or("").to_string(),
        name: v.get("name").and_then(|t| t.as_str()).unwrap_or("").to_string(),
        url: v.get("html_url").and_then(|t| t.as_str()).unwrap_or("").to_string(),
        assets,
    })
}

pub fn sha256_file(path: &Path) -> Result<String, String> {
    let mut fh = fs::File::open(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = fh.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Extract, refusing path-traversal members. Returns the engine root
/// (dest itself, or its single child containing bin/basalt.exe).
fn safe_extract(zip_path: &Path, dest: &Path) -> Result<PathBuf, String> {
    let file = fs::File::open(zip_path).map_err(|e| format!("Cannot open archive: {e}"))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Archive is not a valid zip: {e}"))?;
    fs::create_dir_all(dest).map_err(|e| format!("Cannot create {}: {e}", dest.display()))?;
    let dest_resolved = fs::canonicalize(dest).map_err(|e| format!("Cannot resolve {}: {e}", dest.display()))?;

    // First pass: validate every member path (zip-slip).
    for i in 0..archive.len() {
        let f = archive.by_index(i).map_err(|e| e.to_string())?;
        let target = dest.join(f.name().replace('/', "\\"));
        let parent = target.parent().unwrap_or(dest);
        let resolved = fs::canonicalize(parent).unwrap_or_else(|_| dest_resolved.clone());
        if !resolved.starts_with(&dest_resolved) && resolved != dest_resolved {
            return Err(format!("Unsafe path in release archive: {:?}", f.name()));
        }
    }
    // Second pass: extract member-by-member through the long-path prefix.
    for i in 0..archive.len() {
        let mut f = archive.by_index(i).map_err(|e| e.to_string())?;
        let target = dest.join(f.name().replace('/', "\\"));
        if f.is_dir() {
            fs::create_dir_all(long_path(Path::new(&target))).map_err(|e| format!("Cannot create dir {}: {e}", target.display()))?;
            continue;
        }
        if let Some(p) = target.parent() {
            fs::create_dir_all(long_path(p)).map_err(|e| format!("Cannot create dir {}: {e}", p.display()))?;
        }
        let mut out = fs::File::create(long_path(&target)).map_err(|e| format!("Cannot write {}: {e}", target.display()))?;
        std::io::copy(&mut f, &mut out).map_err(|e| format!("Cannot extract {}: {e}", target.display()))?;
    }

    let mut candidates = vec![dest.to_path_buf()];
    if let Ok(rd) = fs::read_dir(dest) {
        candidates.extend(rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()));
    }
    for cand in candidates {
        if cand.join("bin").join("basalt.exe").is_file() && cand.join("serve").join("server.py").is_file() {
            return Ok(cand);
        }
    }
    Err("Archive does not contain bin/basalt.exe + serve/server.py — refusing to install an unexpected layout.".into())
}

pub fn install_release_zip(
    layout: &Layout,
    zip_path: &Path,
    tag: &str,
    expected_sha256: &str,
    allow_unverified: bool,
) -> Result<Release, String> {
    if !expected_sha256.is_empty() {
        let actual = sha256_file(zip_path)?;
        if !actual.eq_ignore_ascii_case(expected_sha256) {
            return Err(format!(
                "SHA-256 mismatch for {}:\nexpected {}\nactual   {}",
                zip_path.display(),
                expected_sha256.to_lowercase(),
                actual
            ));
        }
    } else if !allow_unverified {
        return Err(format!(
            "No SHA-256 digest is published for {}; refusing to install without integrity verification. \
             If you trust the source, confirm and retry to install without verification.",
            zip_path.display()
        ));
    } else {
        log_line(
            layout,
            &format!("Installing {} WITHOUT SHA-256 verification (no digest published; user confirmed).", zip_path.display()),
        );
    }

    let tag = normalize_tag(tag);
    let releases_dir = layout.releases_dir();
    let _ = fs::create_dir_all(&releases_dir);
    let target_dir = releases_dir.join(&tag);
    if target_dir.exists() {
        return Err(format!("{} already exists; refusing to overwrite an installed version.", target_dir.display()));
    }
    let staging = layout.basalt_root.join(format!(".beacon-staging-{tag}"));
    if staging.exists() {
        let _ = rmtree_long(&staging);
    }

    let result = (|| -> Result<Release, String> {
        let engine_root = safe_extract(zip_path, &staging)?;
        // A fresh release may ship example configs / model junctions: never
        // let those replace stable data. Drop any *.basalt payloads.
        if fs::read_dir(&engine_root).is_ok() {
            let mut stack = vec![engine_root.clone()];
            while let Some(d) = stack.pop() {
                if let Ok(entries) = fs::read_dir(&d) {
                    for e in entries.flatten() {
                        let p = e.path();
                        if p.is_dir() && !is_reparse_point(&p) {
                            stack.push(p);
                        } else if p.extension().map(|e| e == "basalt").unwrap_or(false) {
                            let _ = fs::remove_file(&p);
                        }
                    }
                }
            }
        }
        // Move into place (same volume: rename).
        if engine_root == staging {
            fs::rename(&staging, &target_dir).map_err(|e| e.to_string())?;
        } else {
            fs::rename(&engine_root, &target_dir).map_err(|e| e.to_string())?;
            let _ = rmtree_long(&staging);
        }
        let release = release_from_dir_pub(&target_dir);
        if !release.complete() {
            return Err(format!("Installed release at {} failed validation (missing engine files).", target_dir.display()));
        }
        let prev = active_release(layout);
        if let Err(e) = switch_current(layout, &target_dir) {
            if let Some(p) = prev {
                if p.dir != target_dir {
                    let _ = switch_current(layout, &p.dir);
                }
            }
            return Err(e);
        }
        Ok(release)
    })();

    if result.is_err() && staging.exists() {
        let _ = rmtree_long(&staging);
    }
    result
}

pub fn release_from_dir_pub(d: &Path) -> Release {
    release_from_dir(d)
}

#[derive(Default)]
pub struct CleanupReport {
    pub removed: Vec<String>,
    pub retained: Vec<(String, String)>,
    pub copied_configs: Vec<String>,
}

fn release_has_real_models(release_dir: &Path) -> bool {
    let models = release_dir.join("models");
    if models.exists() && !is_reparse_point(&models) {
        if let Ok(rd) = fs::read_dir(&models) {
            if rd.flatten().any(|e| e.path().extension().map(|x| x == "basalt").unwrap_or(false)) {
                return true;
            }
        }
    }
    // Any loose .basalt payload elsewhere in a real release tree also counts.
    let mut stack = vec![release_dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                let md = match fs::symlink_metadata(&p) {
                    Ok(m) => m,
                    Err(_) => continue,
                };
                if md.file_attributes() & 0x400 != 0 {
                    continue; // reparse point: never traverse
                }
                if md.is_dir() {
                    stack.push(p);
                } else if p.extension().map(|x| x == "basalt").unwrap_or(false) {
                    return true;
                }
            }
        }
    }
    false
}

pub fn cleanup_old_releases(layout: &Layout, keep_dir: &Path) -> CleanupReport {
    let mut report = CleanupReport::default();
    let keep = fs::canonicalize(keep_dir).unwrap_or_else(|_| keep_dir.to_path_buf());
    let current = active_release(layout);
    for rel in list_releases(layout) {
        if rel.tag == "(root install)" {
            report.retained.push((rel.tag, "flat root install — never auto-deleted".into()));
            continue;
        }
        let resolved = fs::canonicalize(&rel.dir).unwrap_or_else(|_| rel.dir.clone());
        if resolved == keep {
            continue;
        }
        if let Some(cur) = &current {
            let cur_resolved = fs::canonicalize(&cur.dir).unwrap_or_else(|_| cur.dir.clone());
            if cur_resolved == resolved {
                report.retained.push((rel.tag, "currently active via 'current'".into()));
                continue;
            }
        }
        if !find_reparse_points(&rel.dir, 1).is_empty() {
            report.retained.push((rel.tag, "contains junctions/symlinks — refusing to auto-delete".into()));
            continue;
        }
        if release_has_real_models(&rel.dir) {
            report.retained.push((rel.tag, "contains real .basalt model files not in the stable models folder".into()));
            continue;
        }
        // Preserve any configs that exist only inside this release.
        if let Ok(rd) = fs::read_dir(&rel.dir) {
            let mut cfgs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.is_file()
                        && p.file_name().map(|n| n.to_string_lossy().starts_with("config")).unwrap_or(false)
                        && !p.file_name().map(|n| n.to_string_lossy().ends_with(".totals.json")).unwrap_or(false)
                })
                .collect();
            cfgs.sort();
            for cfg in cfgs {
                let dest = layout.basalt_root.join(cfg.file_name().unwrap());
                if !dest.exists() {
                    if fs::copy(&cfg, &dest).is_ok() {
                        report.copied_configs.push(cfg.file_name().unwrap().to_string_lossy().into_owned());
                    }
                }
            }
        }
        match rmtree_long(&rel.dir) {
            Ok(_) => report.removed.push(rel.tag),
            Err(e) => report.retained.push((rel.tag, format!("delete failed: {e}"))),
        }
    }
    report
}