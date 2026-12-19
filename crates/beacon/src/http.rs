//! Embedded HTTP client (ureq + OS TLS via native-tls/schannel).
//!
//! Replaces every `curl.exe` subprocess in Beacon: GitHub API calls, file
//! downloads (resumable via Range), gateway probes and SearXNG downloads.
//! All network errors are mapped to human-readable strings.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::core::{long_path, USER_AGENT};

fn agent_for(timeout_s: u64) -> ureq::Agent {
    let timeout = Duration::from_secs(timeout_s.max(1));
    ureq::AgentBuilder::new()
        .tls_connector(Arc::new(
            ureq::native_tls::TlsConnector::new().expect("initialise system TLS"),
        ))
        .user_agent(USER_AGENT)
        .redirects(5)
        .timeout_connect(Duration::from_secs(15))
        .timeout(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .build()
}

fn response_body(resp: ureq::Response, limit: usize) -> Result<String, String> {
    let mut buf = Vec::new();
    resp.into_reader()
        .take(limit as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("HTTP read failed: {e}"))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// GET returning `(status, body)` even for non-2xx responses. `bearer` is sent
/// as an `Authorization: Bearer …` header (never logged). `accept` may be
/// empty. `max_body` caps how many bytes are read into memory.
pub fn get_status_body(
    url: &str,
    bearer: Option<&str>,
    accept: Option<&str>,
    timeout_s: u64,
    max_body: usize,
) -> Result<(u16, String), String> {
    let agent = agent_for(timeout_s);
    let mut req = agent.get(url);
    if let Some(t) = bearer {
        req = req.set("Authorization", &format!("Bearer {t}"));
    }
    if let Some(a) = accept {
        req = req.set("Accept", a);
    }
    match req.call() {
        Ok(resp) => {
            let code = resp.status();
            let body = response_body(resp, max_body)?;
            Ok((code, body))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let body = response_body(resp, max_body).unwrap_or_default();
            Ok((code, body))
        }
        Err(ureq::Error::Transport(t)) => {
            Err(format!("{}", t.kind()).to_string())
        }
    }
}

/// Convenience wrapper for `curl_status(url, bearer, timeout_s)` parity: 1 MiB
/// response ceiling, no specific Accept header.
pub fn get_status(url: &str, bearer: Option<&str>, timeout_s: u64) -> Result<(u16, String), String> {
    get_status_body(url, bearer, None, timeout_s, 1 << 20)
}

/// GET a JSON API (GitHub) with the conventional Accept/User-Agent headers.
pub fn get_json(url: &str, timeout_s: u64) -> Result<(u16, String), String> {
    get_status_body(
        url,
        None,
        Some("application/vnd.github+json"),
        timeout_s,
        4 << 20,
    )
}

/// Blocking download with resume support. Writes to `<dest>.part` then renames.
pub fn download_blocking(
    url: &str,
    dest: &Path,
    stage: &dyn Fn(&str),
) -> Result<(), String> {
    let _ = fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")));
    // Simpler and unambiguous: append `.part` to the full file name.
    let part = std::path::PathBuf::from(format!("{}.part", dest.to_string_lossy()));
    stage(&format!(
        "Downloading {} …",
        dest.file_name().unwrap_or_default().to_string_lossy()
    ));
    let agent = ureq::AgentBuilder::new()
        .tls_connector(Arc::new(
            ureq::native_tls::TlsConnector::new().expect("initialise system TLS"),
        ))
        .user_agent(USER_AGENT)
        .redirects(5)
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(120))
        .timeout_write(Duration::from_secs(120))
        .build();
    let mut attempt = 0;
    loop {
        attempt += 1;
        let have = if part.is_file() {
            fs::metadata(&part).map(|m| m.len()).unwrap_or(0)
        } else {
            0
        };
        let mut req = agent.get(url);
        if have > 0 {
            req = req.set("Range", &format!("bytes={}-", have));
        }
        match req.call() {
            Ok(resp) => {
                let append = have > 0 && resp.status() == 206;
                let mut opts = OpenOptions::new();
                opts.create(true).write(true);
                if append {
                    opts.append(true);
                } else {
                    opts.truncate(true);
                }
                let part_s = long_path(&part);
                let mut fh = opts
                    .open(&part_s)
                    .map_err(|e| format!("Cannot create {}: {e}", part.display()))?;
                let mut reader = resp.into_reader();
                let mut buf = [0u8; 128 * 1024];
                loop {
                    let n = reader
                        .read(&mut buf)
                        .map_err(|e| format!("Download failed for {url}: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    fh.write_all(&buf[..n])
                        .map_err(|e| format!("Cannot write {}: {e}", part.display()))?;
                }
                drop(fh);
                fs::rename(&part, dest)
                    .map_err(|e| format!("Could not finish download: {e}"))?;
                return Ok(());
            }
            Err(ureq::Error::Status(416, _)) if have > 0 => {
                // Range not satisfiable: server has no partial data — retry fresh.
                let _ = fs::remove_file(&part);
                if attempt < 3 {
                    continue;
                }
                return Err(format!("Download failed for {url}: HTTP 416"));
            }
            Err(e) => {
                if attempt < 3 {
                    std::thread::sleep(Duration::from_millis(500 * attempt));
                    continue;
                }
                return Err(match e {
                    ureq::Error::Status(code, _) => {
                        format!("Download failed for {url}: HTTP {code}")
                    }
                    ureq::Error::Transport(t) => {
                        format!("Download failed ({t}). Check the network and retry.")
                    }
                });
            }
        }
    }
}

/// Synchronous GET used by background worker threads. Returns status + body.
pub fn get_text(url: &str, timeout_s: u64) -> Result<(u16, String), String> {
    get_status_body(url, None, None, timeout_s, 1 << 20)
}

