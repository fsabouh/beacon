//! LLM gateway state and key management.
//!
//! Everything is managed inside Beacon's portable state folder:
//!   <Beacon>/state/gateway/gateway.json  listeners/limits/keys
//!   <Beacon>/state/gateway/usage.jsonl   token-only usage log
//!
//! The gateway server itself is embedded (`embed_gateway.rs`) and started by
//! Beacon — no external gateway.py, scheduled tasks, or companion folder.

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::core;

pub const GATEWAY_LOCAL: &str = "http://127.0.0.1:8787";
pub const GATEWAY_PORT: u16 = 8787;

// ---------------------------------------------------------------- paths / config

/// Gateway state folder inside the portable Beacon root.
pub fn state_dir(layout: &core::Layout) -> PathBuf {
    layout.state_dir().join("gateway")
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join("gateway.json")
}

pub fn usage_path(dir: &Path) -> PathBuf {
    dir.join("usage.jsonl")
}

/// Restrict `dir` (recursively) to SYSTEM, Administrators and the current
/// user, removing inherited ACEs. Protects relay.json / gateway.json /
/// usage.jsonl and the ACME certificate cache from other local accounts.
pub fn harden_state_acl(dir: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::ffi::OsString;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let user = std::env::var("USERNAME").map_err(|_| "USERNAME is not set".to_string())?;
    let user = user.trim().to_string();
    if user.is_empty() {
        return Err("USERNAME is empty".into());
    }
    let run = |args: &[OsString]| -> Result<(), String> {
        let out = std::process::Command::new("icacls")
            .args(args)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|e| format!("cannot run icacls: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "icacls exited with {:?}: {}{}",
                out.status.code(),
                String::from_utf8_lossy(&out.stdout).trim(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(())
    };
    // 1) The directory itself: drop inherited ACEs, grant only SYSTEM,
    //    Administrators and the current user (inheritable by new children).
    run(&[
        dir.as_os_str().to_os_string(),
        "/inheritance:r".into(),
        "/grant:r".into(),
        "*S-1-5-18:(OI)(CI)F".into(),
        "*S-1-5-32-544:(OI)(CI)F".into(),
        format!("{user}:(OI)(CI)F").into(),
        "/Q".into(),
    ])?;
    // 2) Existing children: re-enable inheritance so they pick up the
    //    directory's ACEs. Never pass /inheritance:r together with /T: that
    //    strips inheritance from files without granting anything (empty DACL).
    run(&[
        format!("{}\\*", dir.display()).into(),
        "/inheritance:e".into(),
        "/T".into(),
        "/C".into(),
        "/Q".into(),
    ])?;
    Ok(())
}

pub fn default_config() -> Value {
    json!({
        "listen_host": "127.0.0.1",
        "listen_port": GATEWAY_PORT,
        "upstream": "http://127.0.0.1:8080",
        "upstream_api_key": "",
        "limits": {
            "max_body_bytes": 2097152,
            "max_prompt_chars": 48000,
            "max_output_tokens": 2048,
            "max_concurrent_global": 1,
            "max_concurrent_per_key": 1,
            "queue_wait_s": 90,
            "request_timeout_s": 900,
            "rpm_per_key": 40,
            "daily_tokens_default": 200000
        },
        "keys": []
    })
}

/// Ensure `<state>/gateway/gateway.json` exists. On first run after upgrading
/// from the older external stack, migrates its `gateway.json` + `usage.jsonl`
/// (keys + limits) once from the sibling `gateway/` folder next to the portable
/// Beacon folder; otherwise writes a sane default config.
pub fn ensure_config(layout: &core::Layout) -> Result<PathBuf, String> {
    let dir = state_dir(layout);
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    // Lock down the whole gateway state folder (relay token, gateway config,
    // usage log, ACME cert private keys) to this user + SYSTEM/Administrators.
    if let Err(e) = harden_state_acl(&dir) {
        core::log_line(layout, &format!("Gateway: could not harden ACLs on {}: {e}", dir.display()));
    }
    let path = config_path(&dir);
    if !path.is_file() {
        let legacy_dir = layout.app_root.parent().map(|p| p.join("gateway"));
        let legacy_cfg = legacy_dir
            .as_ref()
            .map(|d| d.join("gateway.json"))
            .filter(|p| p.is_file());
        if let (Some(legacy), Some(legacy_dir)) = (legacy_cfg.as_ref(), legacy_dir.as_ref()) {
            std::fs::copy(legacy, &path)
                .map_err(|e| format!("Cannot migrate legacy gateway config: {e}"))?;
            let legacy_usage = legacy_dir.join("usage.jsonl");
            let new_usage = usage_path(&dir);
            if legacy_usage.is_file() && !new_usage.is_file() {
                let _ = std::fs::copy(&legacy_usage, &new_usage);
            }
            core::log_line(
                layout,
                &format!(
                    "Gateway: migrated legacy config {} -> {}",
                    legacy.display(),
                    path.display()
                ),
            );
        } else {
            save_config_value(&path, &default_config())?;
        }
    }
    Ok(path)
}

pub fn load_config_value(path: &Path) -> Result<Value, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{} is not valid JSON: {e}", path.display()))
}

/// Write the config as 2-space indented JSON + trailing newline, via a temp
/// file and rename, so the gateway never reads a half file.
pub fn save_config_value(path: &Path, v: &Value) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(v).map_err(|e| format!("JSON error: {e}"))?;
    text.push('\n');
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes())
        .map_err(|e| format!("Cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Cannot replace {}: {e}", path.display())
    })
}

// ---------------------------------------------------------------- keys

#[derive(Clone, Debug)]
pub struct KeyEntry {
    pub name: String,
    pub daily_tokens: u64,
    pub rpm: u64,
    pub hash_prefix: String,
}

pub fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    let digest = h.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest.iter() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn prefix_of(hex: &str) -> String {
    let p: String = hex.chars().take(12).collect();
    format!("{p}…")
}

pub fn load_keys(path: &Path) -> Result<Vec<KeyEntry>, String> {
    let cfg = load_config_value(path)?;
    let lim = cfg.get("limits");
    // Keys without explicit overrides follow the gateway default limits.
    let daily_default = lim
        .and_then(|l| l.get("daily_tokens_default"))
        .and_then(|v| v.as_u64())
        .unwrap_or(200_000);
    let rpm_default = lim
        .and_then(|l| l.get("rpm_per_key"))
        .and_then(|v| v.as_u64())
        .unwrap_or(40);
    let arr = match cfg.get("keys").and_then(|v| v.as_array()) {
        Some(a) => a,
        None => return Ok(Vec::new()),
    };
    let mut out = Vec::with_capacity(arr.len());
    for k in arr {
        let name = k
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let hex = k.get("sha256").and_then(|v| v.as_str()).unwrap_or("");
        out.push(KeyEntry {
            name,
            daily_tokens: k
                .get("daily_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(daily_default),
            rpm: k.get("rpm").and_then(|v| v.as_u64()).unwrap_or(rpm_default),
            hash_prefix: prefix_of(hex),
        });
    }
    Ok(out)
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// 32 characters from A-Za-z0-9 via the OS CSPRNG (BCryptGenRandom) with
/// rejection sampling so every character is uniformly distributed.
fn random_suffix() -> Result<String, String> {
    use windows_sys::Win32::Security::Cryptography::{
        BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG,
    };
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    // Largest multiple of the alphabet size that fits in a byte (62 * 4 = 248).
    const LIMIT: u8 = 248;
    let mut out = String::with_capacity(32);
    while out.len() < 32 {
        let mut buf = [0u8; 64];
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status < 0 {
            return Err(format!("BCryptGenRandom failed (NTSTATUS 0x{:08X})", status as u32));
        }
        for b in buf {
            if b < LIMIT {
                out.push(ALPHABET[(b % ALPHABET.len() as u8) as usize] as char);
                if out.len() == 32 {
                    break;
                }
            }
        }
    }
    Ok(out)
}

/// Create a key. The token is returned exactly once and only its SHA-256 hash
/// is stored in gateway.json.
pub fn add_key(
    path: &Path,
    name: &str,
    daily: Option<u64>,
    rpm: Option<u64>,
) -> Result<(KeyEntry, String), String> {
    if !valid_name(name) {
        return Err("name must be non-empty and use only letters, digits, '-' or '_'".into());
    }
    let mut cfg = load_config_value(path)?;
    if !cfg.is_object() {
        return Err(format!("{}: top-level JSON value must be an object", path.display()));
    }
    let lim = cfg.get("limits").cloned().unwrap_or(Value::Null);
    let daily_default = lim.get("daily_tokens_default").and_then(|v| v.as_u64()).unwrap_or(200_000);
    let rpm_default = lim.get("rpm_per_key").and_then(|v| v.as_u64()).unwrap_or(40);

    let keys = cfg
        .as_object_mut()
        .unwrap()
        .entry("keys".to_string())
        .or_insert_with(|| Value::Array(Vec::new()));
    let arr = keys
        .as_array_mut()
        .ok_or_else(|| "gateway.json: 'keys' is not an array".to_string())?;
    if arr
        .iter()
        .any(|k| k.get("name").and_then(|v| v.as_str()) == Some(name))
    {
        return Err(format!("key '{name}' already exists (revoke it first)"));
    }

    let token = format!("fk_{name}_{}", random_suffix()?);
    let hex = sha256_hex(&token);
    let daily_tokens = daily.unwrap_or(daily_default);
    let rpm_v = rpm.unwrap_or(rpm_default);
    let entry = json!({
        "name": name,
        "sha256": hex,
        "daily_tokens": daily_tokens,
        "rpm": rpm_v,
    });
    arr.push(entry);
    save_config_value(path, &cfg)?;
    Ok((
        KeyEntry {
            name: name.to_string(),
            daily_tokens,
            rpm: rpm_v,
            hash_prefix: prefix_of(&hex),
        },
        token,
    ))
}

pub fn revoke_key(path: &Path, name: &str) -> Result<(), String> {
    let mut cfg = load_config_value(path)?;
    let arr = cfg
        .get_mut("keys")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| "gateway.json has no 'keys' array".to_string())?;
    let before = arr.len();
    arr.retain(|k| k.get("name").and_then(|v| v.as_str()) != Some(name));
    if arr.len() == before {
        return Err(format!("no such key '{name}'"));
    }
    save_config_value(path, &cfg)?;
    Ok(())
}

// ---------------------------------------------------------------- checks

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CheckState {
    Ok,
    Warn,
    Fail,
}

#[derive(Clone, Debug)]
pub struct Check {
    pub label: &'static str,
    pub state: CheckState,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct GatewayStatus {
    pub checks: Vec<Check>,
    pub keys_count: usize,
    /// Usage rollup (today / 7 days / 30 days) for the Usage card.
    pub usage: crate::usage_stats::UsageSummary,
}

fn valid_token(token: &str) -> bool {
    token.starts_with("fk_")
        && token.len() > 3
        && token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// HTTP request via the embedded client, returning `(status, body)`.
pub fn curl_status(
    url: &str,
    bearer: Option<&str>,
    timeout_s: u64,
) -> Result<(u16, String), String> {
    if let Some(t) = bearer {
        if !valid_token(t) {
            return Err("invalid API key format (expected fk_<name>_<32 chars>)".into());
        }
    }
    crate::http::get_status(url, bearer, timeout_s)
}

fn owner_text(port: u16) -> Option<String> {
    let pid = core::port_owner(port)?;
    let img = core::process_image(pid);
    Some(if img.is_empty() {
        format!("PID {pid}")
    } else {
        format!("PID {pid} {img}")
    })
}

pub fn check_gateway() -> Check {
    let label = "Gateway local";
    let url = format!("{GATEWAY_LOCAL}/v1/models");
    let owner = owner_text(GATEWAY_PORT);
    match curl_status(&url, None, 3) {
        Ok((401, _)) => Check {
            label,
            state: CheckState::Ok,
            detail: match owner {
                Some(o) => format!("127.0.0.1:{GATEWAY_PORT} up — 401 without key ({o})"),
                None => format!("127.0.0.1:{GATEWAY_PORT} up — 401 without key"),
            },
        },
        Ok((200, _)) => Check {
            label,
            state: CheckState::Warn,
            detail: "HTTP 200 without a key — authentication may be disabled".into(),
        },
        Ok((502, _)) | Ok((503, _)) | Ok((504, _)) => Check {
            label,
            state: CheckState::Warn,
            detail: "gateway answering but upstream (Basalt) is unavailable".into(),
        },
        Ok((code, _)) => Check {
            label,
            state: CheckState::Warn,
            detail: format!("unexpected HTTP {code} without a key (expected 401)"),
        },
        Err(e) => {
            let detail = match owner {
                Some(o) => format!("127.0.0.1:{GATEWAY_PORT} owned by {o} but not answering: {e}"),
                None => format!("not listening on 127.0.0.1:{GATEWAY_PORT}"),
            };
            Check {
                label,
                state: CheckState::Fail,
                detail,
            }
        }
    }
}

/// Full status snapshot for the Gateway tab.
pub fn status(dir: &Path) -> GatewayStatus {
    let mut checks = Vec::new();
    let embedded = crate::embed_gateway::is_running();
    checks.push(Check {
        label: "Embedded gateway",
        state: if embedded { CheckState::Ok } else { CheckState::Fail },
        detail: match crate::embed_gateway::running_addr() {
            Some(a) if embedded => format!("in-process Rust gateway listening on {a}"),
            _ => "not running".to_string(),
        },
    });
    checks.push(check_gateway());
    {
        let ts = crate::tunnel::status();
        checks.push(Check {
            label: "Public tunnel",
            state: if ts.connected {
                CheckState::Ok
            } else {
                CheckState::Warn
            },
            detail: if ts.connected {
                ts.detail
            } else if crate::tunnel::is_running() {
                ts.detail
            } else {
                "stopped (enable public access below)".into()
            },
        });
        let edge_up = crate::edge::is_running();
        checks.push(Check {
            label: "TLS edge",
            state: if edge_up { CheckState::Ok } else { CheckState::Warn },
            detail: crate::edge::status_text(),
        });
    }
    let mut keys_count = 0usize;
    match load_keys(&config_path(dir)) {
        Ok(keys) => {
            keys_count = keys.len();
            checks.push(if keys_count == 0 {
                Check {
                    label: "API keys",
                    state: CheckState::Warn,
                    detail: "no keys configured — create one below".into(),
                }
            } else {
                Check {
                    label: "API keys",
                    state: CheckState::Ok,
                    detail: format!(
                        "{keys_count} key{} configured",
                        if keys_count == 1 { "" } else { "s" }
                    ),
                }
            });
        }
        Err(e) => checks.push(Check {
            label: "API keys",
            state: CheckState::Fail,
            detail: e,
        }),
    }
    // Usage rollup from state/gateway/usage.jsonl (+ rotated backup) and
    // usage-daily.jsonl. Computed on the status-poll worker thread.
    let usage_log = crate::embed_gateway::usage_path_for(&config_path(dir));
    let usage = crate::usage_stats::summary(&usage_log, &crate::embed_gateway::today_day_str());
    GatewayStatus {
        checks,
        keys_count,
        usage,
    }
}

// ---------------------------------------------------------------- probe

#[derive(Clone, Debug)]
pub struct ProbeStep {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct ProbeReport {
    pub steps: Vec<ProbeStep>,
    pub summary: String,
}

fn expect_step(
    name: &str,
    res: Result<(u16, String), String>,
    want: u16,
    ok_detail: &str,
    on_401: Option<&str>,
) -> ProbeStep {
    match res {
        Ok((code, _)) if code == want => ProbeStep {
            name: name.to_string(),
            ok: true,
            detail: ok_detail.to_string(),
        },
        Ok((401, _)) => ProbeStep {
            name: name.to_string(),
            ok: false,
            detail: on_401
                .unwrap_or("401 — invalid or missing API key")
                .to_string(),
        },
        Ok((code, _)) if matches!(code, 502 | 503 | 504) => ProbeStep {
            name: name.to_string(),
            ok: false,
            detail: format!("{code} — gateway is up but Basalt (upstream) is unavailable"),
        },
        Ok((code, body)) => {
            let snip: String = body.trim().chars().take(120).collect();
            ProbeStep {
                name: name.to_string(),
                ok: false,
                detail: if snip.is_empty() {
                    format!("unexpected HTTP {code} (expected {want})")
                } else {
                    format!("unexpected HTTP {code} (expected {want}): {snip}")
                },
            }
        }
        Err(e) => ProbeStep {
            name: name.to_string(),
            ok: false,
            detail: e,
        },
    }
}

/// Local end-to-end probe through the embedded gateway.
pub fn probe(_dir: &Path, test_key: Option<&str>) -> ProbeReport {
    let mut steps: Vec<ProbeStep> = Vec::new();
    let local = format!("{GATEWAY_LOCAL}/v1/models");
    let key = test_key.map(|k| k.trim()).filter(|k| !k.is_empty());

    let r = curl_status(&local, None, 4);
    steps.push(expect_step(
        "Gateway local (no key)",
        r,
        401,
        "401 as expected — gateway is listening and enforcing auth",
        None,
    ));

    if let Some(k) = key {
        let res = curl_status(&local, Some(k), 6);
        steps.push(expect_step(
            "Gateway local (with key)",
            res,
            200,
            "200 — key accepted by the embedded gateway",
            Some("401 — wrong or revoked key"),
        ));
    } else {
        steps.push(ProbeStep {
            name: "Gateway local (with key)".into(),
            ok: true,
            detail: "skipped — no test key provided".into(),
        });
    }

    let summary = match steps.iter().find(|s| !s.ok) {
        Some(f) => format!("Failed at: {} — {}", f.name, f.detail),
        None => "All checks passed".to_string(),
    };
    ProbeReport { steps, summary }
}

// ---------------------------------------------------------------- CLI

/// Headless key management: `beacon.exe gateway add|list|revoke|check …`.
pub fn cli(config_path: &Path, args: &[String]) -> Result<(), String> {
    let sub = args.first().map(|s| s.as_str()).unwrap_or("");
    match sub {
        "" | "help" | "--help" | "-h" => {
            println!(
                "Usage:\n  beacon.exe gateway list\n  beacon.exe gateway add <name> [--daily N] [--rpm M]\n  beacon.exe gateway revoke <name>\n  beacon.exe gateway check\n\nConfig: {}",
                config_path.display()
            );
            Ok(())
        }
        "list" => {
            let keys = load_keys(config_path)?;
            if keys.is_empty() {
                println!("no keys configured in {}", config_path.display());
            }
            for k in keys {
                println!(
                    "{:20}  daily={:<10}  rpm={:<6}  hash={}",
                    k.name, k.daily_tokens, k.rpm, k.hash_prefix
                );
            }
            Ok(())
        }
        "add" => {
            let name = args
                .get(1)
                .ok_or_else(|| "usage: beacon.exe gateway add <name> [--daily N] [--rpm M]".to_string())?;
            let mut daily: Option<u64> = None;
            let mut rpm: Option<u64> = None;
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--daily" => {
                        i += 1;
                        daily = Some(
                            args.get(i)
                                .ok_or_else(|| "--daily needs a number".to_string())?
                                .parse()
                                .map_err(|_| "--daily must be a non-negative integer".to_string())?,
                        );
                    }
                    "--rpm" => {
                        i += 1;
                        rpm = Some(
                            args.get(i)
                                .ok_or_else(|| "--rpm needs a number".to_string())?
                                .parse()
                                .map_err(|_| "--rpm must be a non-negative integer".to_string())?,
                        );
                    }
                    other => return Err(format!("unknown option '{other}'")),
                }
                i += 1;
            }
            let (entry, token) = add_key(config_path, name, daily, rpm)?;
            println!(
                "created key '{}' (daily_tokens={} rpm={})",
                entry.name, entry.daily_tokens, entry.rpm
            );
            println!("TOKEN (shown once, store it now): {token}");
            Ok(())
        }
        "revoke" | "remove" | "rm" => {
            let name = args
                .get(1)
                .ok_or_else(|| "usage: beacon.exe gateway revoke <name>".to_string())?;
            revoke_key(config_path, name)?;
            println!("revoked key '{name}'");
            Ok(())
        }
        "check" => crate::embed_gateway::check_config(config_path).map(|m| println!("{m}")),
        other => Err(format!(
            "unknown gateway subcommand '{other}' (try: list, add, revoke, check)"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let d = std::env::temp_dir().join(format!(
            "beacon-gw-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn sha256_known_vector() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn key_roundtrip() {
        let d = temp_dir("roundtrip");
        let path = config_path(&d);
        let cfg = json!({
            "listen_host": "127.0.0.1",
            "listen_port": 8787,
            "limits": { "daily_tokens_default": 200000, "rpm_per_key": 40 },
            "keys": []
        });
        save_config_value(&path, &cfg).unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(raw.contains("\n  \"listen_port\": 8787"));

        let (entry, token) = add_key(&path, "alice", None, None).unwrap();
        assert!(token.starts_with("fk_alice_"));
        assert_eq!(token.len(), "fk_alice_".len() + 32);
        assert!(valid_token(&token));
        assert_eq!(entry.daily_tokens, 200000);
        assert_eq!(entry.rpm, 40);
        assert_eq!(entry.hash_prefix.chars().count(), 13);
        assert!(entry.hash_prefix.ends_with('…'));

        let stored = load_config_value(&path).unwrap();
        let keys = stored["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0]["sha256"].as_str().unwrap(), sha256_hex(&token));
        assert!(!std::fs::read_to_string(&path).unwrap().contains(&token));

        let (_e2, t2) = add_key(&path, "bob-1", Some(0), Some(10)).unwrap();
        assert!(t2.starts_with("fk_bob-1_"));
        let keys_list = load_keys(&path).unwrap();
        assert_eq!(keys_list.len(), 2);
        assert_eq!(keys_list[0].name, "alice");
        assert_eq!(keys_list[1].name, "bob-1");
        assert_eq!(keys_list[1].daily_tokens, 0);
        assert_eq!(keys_list[1].rpm, 10);

        assert!(add_key(&path, "alice", None, None).is_err());
        assert!(add_key(&path, "bad name", None, None).is_err());
        assert!(add_key(&path, "", None, None).is_err());

        assert_eq!(revoke_key(&path, "nope").unwrap_err(), "no such key 'nope'");
        revoke_key(&path, "alice").unwrap();
        let after = load_keys(&path).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].name, "bob-1");

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn default_config_is_valid_gateway_config() {
        let v = default_config();
        assert_eq!(v["listen_port"], GATEWAY_PORT);
        assert_eq!(v["listen_host"], "127.0.0.1");
        assert!(v["keys"].as_array().unwrap().is_empty());
    }
}
