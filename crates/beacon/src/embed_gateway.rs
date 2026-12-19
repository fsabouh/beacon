//! Embedded LLM gateway — in-process Rust port of `gateway.py`.
//!
//! Same contract as the Python gateway:
//!   • exact allowlist: GET /v1/models, POST /v1/chat/completions, POST /v1/completions,
//!     POST /v1/messages and POST /v1/messages/count_tokens (Anthropic-style clients
//!     such as Claude Code; query strings allowed on the /v1/messages routes)
//!   • bearer keys stored as SHA-256 hashes in gateway.json
//!   • per-key daily token quota (atomically reserved at admission) + RPM limit,
//!     global and per-key concurrency semaphores
//!   • prompt/body/output clamping (0 = unlimited, except body which always has
//!     a hard absolute ceiling)
//!   • SSE pass-through with usage parsing; token-only usage.jsonl
//!   • identical JSON error shape and status codes (400/401/404/411/413/429/502)
//!
//! Config is loaded at start; keys are reloaded from gateway.json on every
//! request so adding/revoking a key takes effect without a restart.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{ACCEPT, AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_stream::wrappers::ReceiverStream;

use crate::usage_stats::{self, DailyMap};

// Defaults mirror gateway.py GatewayState fields.
fn d_max_body() -> u64 { 2 * 1024 * 1024 }
fn d_max_prompt() -> u64 { 48_000 }
fn d_max_out() -> u64 { 2048 }
fn d_conc() -> u32 { 1 }
fn d_queue() -> f64 { 90.0 }
fn d_timeout() -> f64 { 900.0 }
fn d_rpm() -> u64 { 40 }
fn d_daily() -> u64 { 200_000 }
fn d_per_key() -> u32 { 1 }

/// Absolute ceilings that apply even when a limit is configured as 0 (unlimited).
const HARD_MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;
const MAX_SSE_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_SSE_LINE_BYTES: usize = 256 * 1024;
/// Abort an upstream SSE stream that sends nothing for this long.
const STREAM_IDLE_TIMEOUT_S: f64 = 120.0;
/// Maximum number of requests waiting for the global concurrency slot.
const MAX_QUEUED_REQUESTS: usize = 32;
/// usage.jsonl is rotated to usage.jsonl.1 once it grows past this size.
const USAGE_LOG_MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_NONSTREAM_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize)]
struct Limits {
    #[serde(default = "d_max_body")] max_body_bytes: u64,
    #[serde(default = "d_max_prompt")] max_prompt_chars: u64,
    #[serde(default = "d_max_out")] max_output_tokens: u64,
    #[serde(default = "d_conc")] max_concurrent_global: u32,
    #[serde(default = "d_queue")] queue_wait_s: f64,
    #[serde(default = "d_timeout")] request_timeout_s: f64,
    #[serde(default = "d_rpm")] rpm_per_key: u64,
    #[serde(default = "d_daily")] daily_tokens_default: u64,
    #[serde(default = "d_per_key")] max_concurrent_per_key: u32,
}

impl Limits {
    /// Clamp configured values into safe ranges. `max_body_bytes` always ends
    /// up as a finite number (0 means "use the hard ceiling").
    fn sanitized(mut self) -> Limits {
        self.max_body_bytes = if self.max_body_bytes == 0 {
            HARD_MAX_BODY_BYTES
        } else {
            self.max_body_bytes.min(HARD_MAX_BODY_BYTES)
        };
        if self.max_prompt_chars > 4_000_000 {
            self.max_prompt_chars = 4_000_000;
        }
        if self.max_output_tokens > 100_000 {
            self.max_output_tokens = 100_000;
        }
        if self.max_concurrent_global > 256 {
            self.max_concurrent_global = 256;
        }
        if self.max_concurrent_per_key > 64 {
            self.max_concurrent_per_key = 64;
        }
        if !self.queue_wait_s.is_finite() || self.queue_wait_s < 0.0 {
            self.queue_wait_s = 0.0;
        }
        if self.queue_wait_s > 300.0 {
            self.queue_wait_s = 300.0;
        }
        if !self.request_timeout_s.is_finite() || self.request_timeout_s <= 0.0 {
            self.request_timeout_s = d_timeout();
        }
        if self.request_timeout_s > 7200.0 {
            self.request_timeout_s = 7200.0;
        }
        if self.rpm_per_key > 10_000 {
            self.rpm_per_key = 10_000;
        }
        if self.daily_tokens_default > 100_000_000 {
            self.daily_tokens_default = 100_000_000;
        }
        self
    }

    /// Limit fields that are still unlimited (0) — refused in public mode.
    fn unlimited_fields(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.max_body_bytes == 0 {
            out.push("max_body_bytes");
        }
        if self.max_prompt_chars == 0 {
            out.push("max_prompt_chars");
        }
        if self.max_output_tokens == 0 {
            out.push("max_output_tokens");
        }
        if self.rpm_per_key == 0 {
            out.push("rpm_per_key");
        }
        if self.daily_tokens_default == 0 {
            out.push("daily_tokens_default");
        }
        if self.max_concurrent_global == 0 {
            out.push("max_concurrent_global");
        }
        out
    }
}

#[derive(Clone, Debug, Deserialize)]
struct KeyCfg {
    #[serde(default)] name: String,
    #[serde(default)] sha256: String,
    #[serde(default)] daily_tokens: Option<u64>,
    #[serde(default)] rpm: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
struct GatewayConfig {
    listen_host: String,
    listen_port: u16,
    upstream: String,
    #[serde(default)] upstream_api_key: String,
    #[serde(default)] limits: Limits,
    #[serde(default)] keys: Vec<KeyCfg>,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_body_bytes: d_max_body(),
            max_prompt_chars: d_max_prompt(),
            max_output_tokens: d_max_out(),
            max_concurrent_global: d_conc(),
            queue_wait_s: d_queue(),
            request_timeout_s: d_timeout(),
            rpm_per_key: d_rpm(),
            daily_tokens_default: d_daily(),
            max_concurrent_per_key: d_per_key(),
        }
    }
}

/// Resolve the usage log path for `gateway.json` (`GATEWAY_USAGE` overrides).
pub fn usage_path_for(config_path: &Path) -> PathBuf {
    if let Ok(p) = std::env::var("GATEWAY_USAGE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    config_path.with_file_name("usage.jsonl")
}

/// Today's local day as `YYYY-MM-DD` (same clock the usage records use).
pub fn today_day_str() -> String {
    now_local().0
}

fn load_config(path: &Path) -> Result<GatewayConfig, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    serde_json::from_str::<GatewayConfig>(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("{} is not a valid gateway config: {e}", path.display()))
}

fn validate_for_start(cfg: &GatewayConfig, config_path: &Path) -> Result<(), String> {
    let host = cfg.listen_host.trim();
    if !(host == "127.0.0.1" || host == "localhost" || host == "::1" || host == "[::1]") {
        return Err(format!(
            "listen_host must be a loopback address (127.0.0.1, ::1 or localhost), got '{}'; the gateway is reached through Beacon's TLS edge",
            cfg.listen_host
        ));
    }
    if relay_is_enabled(config_path) {
        let unlimited = cfg.limits.unlimited_fields();
        if !unlimited.is_empty() {
            return Err(format!(
                "refusing to run public access with unlimited gateway limits ({}); set safe values in gateway.json",
                unlimited.join(", ")
            ));
        }
    }
    Ok(())
}

/// True when `<state>/gateway/relay.json` has `"enabled": true`.
fn relay_is_enabled(config_path: &Path) -> bool {
    let relay = config_path.with_file_name("relay.json");
    std::fs::read_to_string(&relay)
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(t.trim_start_matches('\u{feff}')).ok())
        .and_then(|v| v.get("enabled").and_then(|e| e.as_bool()))
        .unwrap_or(false)
}

#[derive(Clone, Copy)]
struct DayTokens {
    day: i32,
    tokens: u64,
}

struct AppState {
    cfg: GatewayConfig,
    config_path: PathBuf,
    usage_path: PathBuf,
    client: reqwest::Client,
    sem: Option<Arc<tokio::sync::Semaphore>>,
    usage: Mutex<HashMap<String, DayTokens>>,
    rate: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// Serialises appends/rotations of usage.jsonl.
    usage_io: Mutex<()>,
    /// Per-key concurrency semaphores (created lazily).
    per_key_sem: Mutex<HashMap<String, Arc<tokio::sync::Semaphore>>>,
    /// Requests currently waiting for the global concurrency slot.
    queued: AtomicUsize,
    /// Requests admitted and not finished yet (including open SSE streams).
    in_flight: AtomicUsize,
    requests_total: AtomicU64,
    errors_total: AtomicU64,
    /// Ring buffer of the most recent requests (oldest first) for the live view.
    recent: Mutex<VecDeque<LiveRequest>>,
    /// day -> key -> aggregates; mirrors usage-daily.jsonl so a day rollover
    /// can persist the finished day without re-parsing the log.
    daily: Mutex<DailyMap>,
    /// Last day whose rollup was written to usage-daily.jsonl.
    rolled_day: Mutex<String>,
}

fn now_local() -> (String, String, i32) {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut st = unsafe { std::mem::zeroed::<windows_sys::Win32::Foundation::SYSTEMTIME>() };
    unsafe { GetLocalTime(&mut st) };
    let day_key = (st.wYear as i32) * 10000 + (st.wMonth as i32) * 100 + st.wDay as i32;
    let day = format!("{:04}-{:02}-{:02}", st.wYear, st.wMonth, st.wDay);
    let ts = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );
    (day, ts, day_key)
}

impl AppState {
    fn new(cfg: GatewayConfig, config_path: PathBuf, usage_path: PathBuf) -> Self {
        let mut map = HashMap::new();
        let (_, _, today) = now_local();
        // Read both the live log and the rotated backup: a rotation during the
        // day must not reset today's counted usage after a restart.
        let rotated = usage_path.with_extension("jsonl.1");
        for path in [&usage_path, &rotated] {
            if let Ok(text) = std::fs::read_to_string(path) {
                for line in text.lines() {
                    if let Ok(rec) = serde_json::from_str::<Value>(line) {
                        if rec.get("day").and_then(|d| d.as_str()) != Some(&today_day_str())
                            || rec.get("key").and_then(|k| k.as_str()).is_none()
                        {
                            continue;
                        }
                        let key = rec["key"].as_str().unwrap_or("").to_string();
                        let pt = rec.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                        let ct = rec.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                        let e = map.entry(key).or_insert(DayTokens { day: today, tokens: 0 });
                        e.tokens = e.tokens.saturating_add(pt).saturating_add(ct);
                    }
                }
            }
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let sem = if cfg.limits.max_concurrent_global > 0 {
            Some(Arc::new(tokio::sync::Semaphore::new(
                cfg.limits.max_concurrent_global as usize,
            )))
        } else {
            None
        };
        // Rollup state: past days from usage-daily.jsonl, today + uncovered
        // days from the live logs (see usage_stats::load).
        let today = today_day_str();
        let daily = usage_stats::load(&usage_path, &today);
        // Persist past days that only exist in the logs (no midnight rollover
        // happened while Beacon was closed).
        usage_stats::ensure_rollup(&usage_path, &today, &daily);
        let _ = &config_path;
        AppState {
            cfg,
            config_path,
            usage_path,
            client,
            sem,
            usage: Mutex::new(map),
            rate: Mutex::new(HashMap::new()),
            usage_io: Mutex::new(()),
            per_key_sem: Mutex::new(HashMap::new()),
            queued: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            requests_total: AtomicU64::new(0),
            errors_total: AtomicU64::new(0),
            recent: Mutex::new(VecDeque::new()),
            daily: Mutex::new(daily),
            rolled_day: Mutex::new(today),
        }
    }

    /// Parsed keys, reloaded from gateway.json on every request so adding or
    /// revoking a key takes effect immediately (even on coarse-mtime disks).
    fn keys(&self) -> Vec<KeyCfg> {
        load_config(&self.config_path).map(|c| c.keys).unwrap_or_default()
    }

    fn check_rpm(&self, key: &KeyCfg) -> bool {
        let rpm = key.rpm.unwrap_or(self.cfg.limits.rpm_per_key);
        if rpm == 0 {
            return true;
        }
        let now = Instant::now();
        let mut guard = self.rate.lock().unwrap();
        let dq = guard.entry(key.name.clone()).or_default();
        while let Some(t) = dq.front() {
            if now.duration_since(*t) > Duration::from_secs(60) {
                dq.pop_front();
            } else {
                break;
            }
        }
        if dq.len() as u64 >= rpm {
            return false;
        }
        dq.push_back(now);
        true
    }

    fn quota_limit(&self, key: &KeyCfg) -> u64 {
        key.daily_tokens.unwrap_or(self.cfg.limits.daily_tokens_default)
    }

    /// Atomically reserve `estimate` tokens from the key's daily budget.
    /// Returns `None` if the reservation would exceed the daily limit. The
    /// reservation is reconciled with the real token counts in
    /// [`QuotaHold::settle`], or refunded if the request never completes.
    fn reserve_quota(self: &Arc<Self>, key: &str, limit: u64, estimate: u64) -> Option<QuotaHold> {
        if limit == 0 {
            return Some(QuotaHold {
                st: self.clone(),
                name: key.to_string(),
                reserved: 0,
                settled: true,
            });
        }
        let (_, _, today) = now_local();
        let mut guard = self.usage.lock().unwrap();
        let st = guard
            .entry(key.to_string())
            .or_insert(DayTokens { day: today, tokens: 0 });
        if st.day != today {
            st.day = today;
            st.tokens = 0;
        }
        let est = estimate.max(1);
        if st.tokens >= limit {
            return None;
        }
        // Never reject just because the estimate is larger than what is left:
        // reserve whatever remains (the next request is refused once the
        // budget is used up).
        let reserved = est.min(limit - st.tokens);
        st.tokens = st.tokens.saturating_add(reserved);
        Some(QuotaHold {
            st: self.clone(),
            name: key.to_string(),
            reserved,
            settled: false,
        })
    }

    fn refund_quota(&self, name: &str, reserved: u64) {
        if reserved == 0 {
            return;
        }
        let (_, _, today) = now_local();
        let mut guard = self.usage.lock().unwrap();
        if let Some(st) = guard.get_mut(name) {
            if st.day == today {
                st.tokens = st.tokens.saturating_sub(reserved);
            }
        }
    }

    /// Replace a reservation with the actual token usage and append one
    /// usage.jsonl record (single writer, rotated at USAGE_LOG_MAX_BYTES).
    #[allow(clippy::too_many_arguments)]
    fn record_usage(
        &self,
        name: &str,
        reserved: u64,
        path: &str,
        status: u16,
        prompt_tokens: u64,
        completion_tokens: u64,
        duration_ms: u64,
        ip: &str,
    ) {
        let (day, ts, day_key) = now_local();
        {
            let mut guard = self.usage.lock().unwrap();
            let st = guard
                .entry(name.to_string())
                .or_insert(DayTokens { day: day_key, tokens: 0 });
            if st.day != day_key {
                st.day = day_key;
                st.tokens = 0;
            }
            st.tokens = st
                .tokens
                .saturating_sub(reserved)
                .saturating_add(prompt_tokens)
                .saturating_add(completion_tokens);
        }
        self.requests_total.fetch_add(1, AtomicOrdering::Relaxed);
        if status >= 400 {
            self.errors_total.fetch_add(1, AtomicOrdering::Relaxed);
        }
        {
            let mut daily = self.daily.lock().unwrap();
            daily
                .entry(day.clone())
                .or_default()
                .entry(name.to_string())
                .or_default()
                .add(status, prompt_tokens, completion_tokens, duration_ms);
        }
        // Day rollover: persist every finished day so 30-day figures survive
        // log rotation and restarts (usage-daily.jsonl is authoritative there).
        {
            let mut rolled = self.rolled_day.lock().unwrap();
            if *rolled != day {
                let map = self.daily.lock().unwrap().clone();
                let _ = usage_stats::write_daily(&usage_stats::daily_path(&self.usage_path), &map);
                *rolled = day.clone();
            }
        }
        {
            let mut recent = self.recent.lock().unwrap();
            if recent.len() >= RECENT_MAX {
                recent.pop_front();
            }
            recent.push_back(LiveRequest {
                ts: ts.clone(),
                key: name.to_string(),
                path: path.to_string(),
                status,
                ip: ip.to_string(),
                ms: duration_ms,
                prompt_tokens,
                completion_tokens,
            });
        }
        let rec = json!({
            "ts": ts,
            "day": day,
            "key": name,
            "path": path,
            "status": status,
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "duration_ms": duration_ms,
            "ip": ip,
        });
        let line = format!("{}\n", rec);
        let _io = self.usage_io.lock().unwrap();
        if let Ok(md) = std::fs::metadata(&self.usage_path) {
            if md.len() >= USAGE_LOG_MAX_BYTES {
                let rotated = self.usage_path.with_extension("jsonl.1");
                let _ = std::fs::rename(&self.usage_path, rotated);
            }
        }
        use std::io::Write;
        if let Ok(mut fh) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.usage_path)
        {
            let _ = fh.write_all(line.as_bytes());
        }
    }
}

/// Entries kept in the live "recent requests" ring buffer.
const RECENT_MAX: usize = 40;

/// The remote peer address the TLS edge stamped onto the request
/// (`X-Beacon-Peer`, injected after TLS termination). Empty when the call came
/// straight to the local gateway or the name is not an address.
fn peer_ip(headers: &HeaderMap) -> String {
    let raw = headers
        .get("x-beacon-peer")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim())
        .unwrap_or("");
    if raw.is_empty() || raw.len() > 45 {
        return String::new();
    }
    if !raw
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.' || b == b':' || b.is_ascii_hexdigit())
    {
        return String::new();
    }
    raw.to_string()
}

/// One recent request as shown in the live view.
#[derive(Clone, Debug, Default)]
pub struct LiveRequest {
    pub ts: String,
    pub key: String,
    pub path: String,
    pub status: u16,
    pub ip: String,
    pub ms: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// Per-key live counters.
#[derive(Clone, Debug, Default)]
pub struct LiveKey {
    pub name: String,
    pub in_flight: usize,
    pub rpm_used: usize,
    pub rpm_limit: u64,
    pub today_tokens: u64,
    pub daily_limit: u64,
}

/// Snapshot of the running gateway (cheap: in-memory reads only).
pub struct LiveStatus {
    pub in_flight: usize,
    pub queued: usize,
    pub conc_used: usize,
    pub conc_limit: u32,
    pub requests_total: u64,
    pub errors_total: u64,
    pub keys: Vec<LiveKey>,
    /// Oldest first.
    pub recent: Vec<LiveRequest>,
}

/// Snapshot of the embedded gateway, or `None` when it is not running.
pub fn live_snapshot() -> Option<LiveStatus> {
    let st = {
        let guard = server_slot().lock().ok()?;
        guard.as_ref().map(|h| h.state.clone())?
    };
    let (_, _, today) = now_local();
    let cfg_keys = st.keys();
    let rate = st.rate.lock().unwrap();
    let usage = st.usage.lock().unwrap();
    let per_key = st.per_key_sem.lock().unwrap();
    let mut keys: Vec<LiveKey> = Vec::new();
    for k in &cfg_keys {
        let rpm_limit = k.rpm.unwrap_or(st.cfg.limits.rpm_per_key);
        let rpm_used = rate.get(&k.name).map(|d| d.len()).unwrap_or(0);
        let in_flight = if st.cfg.limits.max_concurrent_per_key > 0 {
            per_key
                .get(&k.name)
                .map(|s| {
                    st.cfg.limits.max_concurrent_per_key as usize - s.available_permits()
                })
                .unwrap_or(0)
        } else {
            0
        };
        let today_tokens = usage
            .get(&k.name)
            .filter(|d| d.day == today)
            .map(|d| d.tokens)
            .unwrap_or(0);
        keys.push(LiveKey {
            name: k.name.clone(),
            in_flight,
            rpm_used,
            rpm_limit,
            today_tokens,
            daily_limit: st.quota_limit(k),
        });
    }
    drop(per_key);
    drop(usage);
    drop(rate);
    let conc_limit = st.cfg.limits.max_concurrent_global;
    let conc_used = match &st.sem {
        Some(sem) if conc_limit > 0 => conc_limit as usize - sem.available_permits(),
        _ => 0,
    };
    let recent: Vec<LiveRequest> = st.recent.lock().unwrap().iter().cloned().collect();
    Some(LiveStatus {
        in_flight: st.in_flight.load(AtomicOrdering::Relaxed),
        queued: st.queued.load(AtomicOrdering::Relaxed),
        conc_used,
        conc_limit,
        requests_total: st.requests_total.load(AtomicOrdering::Relaxed),
        errors_total: st.errors_total.load(AtomicOrdering::Relaxed),
        keys,
        recent,
    })
}

/// RAII guard for the in-flight request counter.
struct InFlightGuard(Arc<AppState>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

/// RAII quota reservation: settles with real usage, or refunds on drop.
struct QuotaHold {
    st: Arc<AppState>,
    name: String,
    reserved: u64,
    settled: bool,
}

impl QuotaHold {
    #[allow(clippy::too_many_arguments)]
    fn settle(
        mut self,
        path: &str,
        status: u16,
        prompt_tokens: u64,
        completion_tokens: u64,
        duration_ms: u64,
        ip: &str,
    ) {
        self.st.record_usage(
            &self.name,
            self.reserved,
            path,
            status,
            prompt_tokens,
            completion_tokens,
            duration_ms,
            ip,
        );
        self.settled = true;
    }
}

impl Drop for QuotaHold {
    fn drop(&mut self) {
        if !self.settled {
            self.st.refund_quota(&self.name, self.reserved);
        }
    }
}

/// Decrements the queued-request counter on drop (cancellation-safe).
struct QueuedGuard(Arc<AppState>);

impl Drop for QueuedGuard {
    fn drop(&mut self) {
        self.0.queued.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

fn sha256_hex(s: &str) -> String {
    let mut h = Sha256::new();
    h.update(s.as_bytes());
    format!("{:x}", h.finalize())
}

fn ct_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn reject(status: StatusCode, msg: &str) -> Response {
    let body = json!({"error": {"message": msg, "type": "gateway_error", "code": status.as_u16()}});
    (
        status,
        [
            (CONTENT_TYPE, "application/json"),
            (CACHE_CONTROL, "no-store"),
        ],
        body.to_string(),
    )
        .into_response()
}

fn status_from_u16(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY)
}

/// Python-compatible `len(json.dumps(value, ensure_ascii=False))` for the
/// default separators (", " and ": "). Used for prompt-size accounting.
fn py_json_len(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => serde_json::to_string(s).map(|x| x.chars().count()).unwrap_or(2),
        Value::Array(a) => {
            if a.is_empty() {
                2
            } else {
                2 + a.iter().map(py_json_len).sum::<usize>() + 2 * (a.len() - 1)
            }
        }
        Value::Object(o) => {
            if o.is_empty() {
                2
            } else {
                let inner: usize = o
                    .iter()
                    .map(|(k, val)| {
                        serde_json::to_string(k)
                            .map(|x| x.chars().count())
                            .unwrap_or(2)
                            + 2
                            + py_json_len(val)
                    })
                    .sum();
                2 + inner + 2 * (o.len() - 1)
            }
        }
    }
}

fn authenticate(headers: &HeaderMap, keys: &[KeyCfg]) -> Option<KeyCfg> {
    // OpenAI-style clients send `Authorization: Bearer <key>`; Anthropic-style
    // clients (Claude Code) send either that (ANTHROPIC_AUTH_TOKEN) or `x-api-key`.
    let token = {
        let bearer = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|h| {
                if h.to_ascii_lowercase().starts_with("bearer ") {
                    Some(h[7..].trim())
                } else {
                    None
                }
            });
        match bearer {
            Some(t) => Some(t),
            None => headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .map(|t| t.trim()),
        }
    }?;
    if token.is_empty() || token.len() > 200 {
        return None;
    }
    let digest = sha256_hex(token);
    let mut found = None;
    for k in keys {
        if ct_eq(&digest, &k.sha256) {
            found = Some(k.clone());
        }
    }
    found
}

fn clamp_payload(p: &mut Value, path: &str, lim: &Limits) -> Option<(StatusCode, String)> {
    let prompt_size: usize;
    if path == "/v1/messages" || path == "/v1/messages/count_tokens" {
        // Anthropic Messages: `system` (string or blocks) + `messages` (+ `tools`).
        let msgs = match p.get("messages") {
            Some(Value::Array(a)) if !a.is_empty() => Value::Array(a.clone()),
            _ => {
                return Some((
                    StatusCode::BAD_REQUEST,
                    "'messages' must be a non-empty array".into(),
                ))
            }
        };
        let mut size = py_json_len(&msgs);
        if let Some(sys) = p.get("system") {
            if !sys.is_null() {
                size += py_json_len(sys);
            }
        }
        if let Some(tools) = p.get("tools") {
            if !tools.is_null() {
                size += py_json_len(tools);
            }
        }
        prompt_size = size;
    } else if path == "/v1/chat/completions" {
        let msgs = p.get("messages");
        match msgs {
            Some(Value::Array(a)) if !a.is_empty() => {
                let mut size = py_json_len(&Value::Array(a.clone()));
                if let Some(tools) = p.get("tools") {
                    if !tools.is_null() {
                        size += py_json_len(tools);
                    }
                }
                prompt_size = size;
            }
            _ => return Some((StatusCode::BAD_REQUEST, "'messages' must be a non-empty array".into())),
        }
    } else {
        match p.get("prompt") {
            Some(Value::String(s)) => prompt_size = s.chars().count(),
            Some(Value::Array(a)) => {
                prompt_size = a
                    .iter()
                    .map(|x| match x {
                        Value::String(s) => s.chars().count(),
                        other => other.to_string().chars().count(),
                    })
                    .sum()
            }
            _ => return Some((StatusCode::BAD_REQUEST, "'prompt' is required".into())),
        }
    }
    if lim.max_prompt_chars > 0 && prompt_size as u64 > lim.max_prompt_chars {
        return Some((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!(
                "prompt too large (limit is {} characters of content)",
                lim.max_prompt_chars
            ),
        ));
    }
    if path == "/v1/messages/count_tokens" {
        // Token counting is free and does not need output clamping.
        return None;
    }
    if lim.max_output_tokens > 0 {
        let req = p
            .get("max_tokens")
            .or_else(|| p.get("max_completion_tokens"))
            .and_then(|v| v.as_u64());
        let eff = match req {
            Some(r) if r > 0 => r.min(lim.max_output_tokens),
            _ => lim.max_output_tokens,
        };
        if let Some(obj) = p.as_object_mut() {
            obj.insert("max_tokens".into(), json!(eff));
            obj.remove("max_completion_tokens");
        }
    }
    if path == "/v1/messages" {
        // Anthropic Messages: no n / stream_options fields.
        return None;
    }
    if let Some(obj) = p.as_object_mut() {
        if obj.contains_key("n") {
            obj.insert("n".into(), json!(1));
        }
        let is_stream = obj.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
        if is_stream {
            let mut so = match obj.get("stream_options") {
                Some(Value::Object(o)) => o.clone(),
                _ => serde_json::Map::new(),
            };
            so.insert("include_usage".into(), json!(true));
            obj.insert("stream_options".into(), Value::Object(so));
        }
    }
    None
}

/// Extract `(prompt_tokens, completion_tokens)` from an OpenAI-style usage
/// object (`prompt_tokens`/`completion_tokens`) or an Anthropic-style one
/// (`input_tokens`/`output_tokens`, plus cache read/creation input tokens).
fn usage_pair(u: &Value) -> Option<(u64, u64)> {
    if !u.is_object() {
        return None;
    }
    if u.get("prompt_tokens").is_some() || u.get("completion_tokens").is_some() {
        return Some((
            u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
            u.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
        ));
    }
    if u.get("input_tokens").is_some() || u.get("output_tokens").is_some() {
        let input = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
            + u.get("cache_read_input_tokens").and_then(|v| v.as_u64()).unwrap_or(0)
            + u.get("cache_creation_input_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
        let output = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
        return Some((input, output));
    }
    None
}

fn sse_usage_from_line(line: &[u8]) -> Option<(u64, u64)> {
    let line = trim_bytes(line);
    if !line.starts_with(b"data:") {
        return None;
    }
    let payload = trim_bytes(&line[5..]);
    if payload.is_empty() || payload == b"[DONE]" {
        return None;
    }
    let obj: Value = serde_json::from_slice(payload).ok()?;
    // OpenAI chunks carry usage at the top level; Anthropic's message_start
    // nests it under "message" (message_delta has a top-level "usage").
    let u = obj
        .get("usage")
        .filter(|u| u.is_object())
        .or_else(|| obj.get("message").and_then(|m| m.get("usage")))?;
    let (p, c) = usage_pair(u)?;
    if p == 0 && c == 0 {
        return None;
    }
    Some((p, c))
}

fn trim_bytes(b: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = b.len();
    while s < e && (b[s] as char).is_whitespace() {
        s += 1;
    }
    while e > s && (b[e - 1] as char).is_whitespace() {
        e -= 1;
    }
    &b[s..e]
}

async fn read_limited(mut resp: reqwest::Response, limit: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        let remain = limit.saturating_sub(out.len());
        if remain == 0 {
            break;
        }
        let take = remain.min(chunk.len());
        out.extend_from_slice(&chunk[..take]);
        if out.len() >= limit {
            break;
        }
    }
    Ok(out)
}

async fn handle(State(st): State<Arc<AppState>>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let has_query = req.uri().to_string().contains('?');

    let is_allowed = (method == Method::GET && !has_query && path == "/v1/models")
        || (method == Method::POST
            && ((!has_query && (path == "/v1/chat/completions" || path == "/v1/completions"))
                // Anthropic clients append ?beta=true to /v1/messages.
                || path == "/v1/messages"
                || path == "/v1/messages/count_tokens"));
    if !is_allowed {
        return reject(StatusCode::NOT_FOUND, "not found");
    }

    // Keys are cached and reloaded when gateway.json changes on disk; other
    // limits are fixed at startup.
    let keys = st.keys();
    let key = match authenticate(req.headers(), &keys) {
        Some(k) => k,
        None => return reject(StatusCode::UNAUTHORIZED, "invalid or missing API key"),
    };
    if !st.check_rpm(&key) {
        return reject(
            StatusCode::TOO_MANY_REQUESTS,
            "rate limit exceeded (requests per minute)",
        );
    }
    // "in flight" covers the whole request, including an open SSE stream.
    let ip = peer_ip(req.headers());
    st.in_flight.fetch_add(1, AtomicOrdering::SeqCst);
    let flight = InFlightGuard(st.clone());
    if method == Method::GET {
        proxy_models(st, key, ip, flight).await
    } else {
        proxy_post(st, key, req, &path, ip, flight).await
    }
}

async fn proxy_models(
    st: Arc<AppState>,
    key: KeyCfg,
    ip: String,
    _flight: InFlightGuard,
) -> Response {
    let started = Instant::now();
    let url = format!("{}/v1/models", st.cfg.upstream.trim_end_matches('/'));
    let resp = match st
        .client
        .get(&url)
        .header(ACCEPT.as_str(), "application/json")
        .timeout(Duration::from_secs_f64(st.cfg.limits.request_timeout_s.max(1.0)))
        .send()
        .await
    {
        Ok(r) => r,
        Err(_) => return reject(StatusCode::BAD_GATEWAY, "upstream unavailable"),
    };
    let status = resp.status().as_u16();
    let raw = read_limited(resp, 1 << 20).await.unwrap_or_default();
    st.record_usage(
        &key.name,
        0,
        "/v1/models",
        status,
        0,
        0,
        started.elapsed().as_millis() as u64,
        &ip,
    );
    (
        status_from_u16(status),
        [
            (CONTENT_TYPE, "application/json".to_string()),
            (CACHE_CONTROL, "no-store".to_string()),
        ],
        raw,
    )
        .into_response()
}

async fn proxy_post(
    st: Arc<AppState>,
    key: KeyCfg,
    req: Request,
    path: &str,
    ip: String,
    flight: InFlightGuard,
) -> Response {
    let headers = req.headers().clone();
    let cl = match headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()) {
        Some(v) => v,
        None => return reject(StatusCode::LENGTH_REQUIRED, "Content-Length required"),
    };
    let n: u64 = match cl.trim().parse() {
        Ok(n) => n,
        Err(_) => return reject(StatusCode::BAD_REQUEST, "bad Content-Length"),
    };
    if n == 0 {
        return reject(StatusCode::BAD_REQUEST, "empty body");
    }
    // max_body_bytes is always finite after sanitising (hard ceiling if 0).
    if n > st.cfg.limits.max_body_bytes {
        return reject(StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
    }
    let body = match axum::body::to_bytes(req.into_body(), (n as usize).saturating_add(1)).await {
        Ok(b) => b,
        Err(_) => return reject(StatusCode::BAD_REQUEST, "truncated body"),
    };
    if (body.len() as u64) < n {
        return reject(StatusCode::BAD_REQUEST, "truncated body");
    }
    let mut payload: Value = match serde_json::from_slice(&body[..n as usize]) {
        Ok(v) => v,
        Err(_) => return reject(StatusCode::BAD_REQUEST, "body must be valid JSON"),
    };
    if !payload.is_object() {
        return reject(StatusCode::BAD_REQUEST, "body must be a JSON object");
    }
    if let Some((code, msg)) = clamp_payload(&mut payload, path, &st.cfg.limits) {
        return reject(code, &msg);
    }

    // Per-key concurrency (0 = unlimited): cheap non-blocking admission.
    let key_permit = if st.cfg.limits.max_concurrent_per_key > 0 {
        let sem = {
            let mut m = st.per_key_sem.lock().unwrap();
            m.entry(key.name.clone())
                .or_insert_with(|| {
                    Arc::new(tokio::sync::Semaphore::new(
                        st.cfg.limits.max_concurrent_per_key as usize,
                    ))
                })
                .clone()
        };
        match sem.try_acquire_owned() {
            Ok(p) => Some(p),
            Err(_) => {
                return reject(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too many concurrent requests for this key",
                )
            }
        }
    } else {
        None
    };

    // Reserve the daily quota *before* queueing so concurrent or queued
    // requests can never bypass the limit; reconciled on completion.
    let est_prompt = (serde_json::to_vec(&payload).map(|v| v.len()).unwrap_or(0) / 4).max(1) as u64;
    let default_out = if st.cfg.limits.max_output_tokens > 0 {
        st.cfg.limits.max_output_tokens
    } else {
        d_max_out()
    };
    let max_out = payload
        .get("max_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(default_out);
    let limit = st.quota_limit(&key);
    let hold = match st.reserve_quota(
        &key.name,
        limit,
        est_prompt.saturating_add(max_out),
    ) {
        Some(h) => h,
        None => {
            return reject(
                StatusCode::TOO_MANY_REQUESTS,
                "daily token quota exhausted for this key",
            )
        }
    };

    // Acquire the global concurrency slot (0 = unlimited).
    let permit = if let Some(sem) = &st.sem {
        st.queued.fetch_add(1, AtomicOrdering::SeqCst);
        let _queued = QueuedGuard(st.clone());
        if st.queued.load(AtomicOrdering::SeqCst) > MAX_QUEUED_REQUESTS {
            return reject(StatusCode::TOO_MANY_REQUESTS, "server busy, try again shortly");
        }
        let wait = Duration::from_secs_f64(st.cfg.limits.queue_wait_s.max(0.0));
        match tokio::time::timeout(wait, sem.clone().acquire_owned()).await {
            Ok(Ok(p)) => Some(p),
            _ => {
                return reject(
                    StatusCode::TOO_MANY_REQUESTS,
                    "server busy, try again shortly",
                )
            }
        }
    } else {
        None
    };
    let started = Instant::now();
    forward_post(
        st,
        key,
        path,
        payload,
        headers,
        started,
        hold,
        permit,
        key_permit,
        ip,
        flight,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn forward_post(
    st: Arc<AppState>,
    _key: KeyCfg,
    path: &str,
    payload: Value,
    client_headers: HeaderMap,
    started: Instant,
    hold: QuotaHold,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    key_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    ip: String,
    flight: InFlightGuard,
) -> Response {
    let data = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    let est_prompt = (data.len() / 4).max(1) as u64;
    let accept = client_headers
        .get(ACCEPT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("*/*")
        .to_string();
    let url = format!("{}{}", st.cfg.upstream.trim_end_matches('/'), path);
    let timeout = Duration::from_secs_f64(st.cfg.limits.request_timeout_s.max(1.0));
    let mut rb = st
        .client
        .post(&url)
        .header(CONTENT_TYPE.as_str(), "application/json")
        .header(ACCEPT.as_str(), accept)
        .timeout(timeout)
        .body(data);
    if !st.cfg.upstream_api_key.is_empty() {
        rb = rb.header(
            AUTHORIZATION.as_str(),
            format!("Bearer {}", st.cfg.upstream_api_key),
        );
    }
    let resp = match rb.send().await {
        Ok(r) => r,
        Err(_) => return reject(StatusCode::BAD_GATEWAY, "upstream unavailable"),
    };
    let status = resp.status().as_u16();
    let ctype = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    if status != 200 {
        let raw = read_limited(resp, 65536).await.unwrap_or_default();
        let raw = if raw.is_empty() { b"{}".to_vec() } else { raw };
        let completion = ((raw.len() / 4) as u64).max(1);
        let dur = started.elapsed().as_millis() as u64;
        hold.settle(path, status, est_prompt, completion, dur, &ip);
        return (
            status_from_u16(status),
            [(CONTENT_TYPE, "application/json"), (CACHE_CONTROL, "no-store")],
            raw,
        )
            .into_response();
    }

    if ctype.contains("text/event-stream") {
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(8);
        let path_owned = path.to_string();
        tokio::spawn(async move {
            // Hold concurrency slots + quota reservation until the stream ends.
            let _permit = permit;
            let _key_permit = key_permit;
            let _flight = flight;
            let ip = ip;
            let idle = Duration::from_secs_f64(STREAM_IDLE_TIMEOUT_S);
            let mut stream = resp.bytes_stream();
            let mut buf: Vec<u8> = Vec::new();
            let mut out_bytes: u64 = 0;
            let mut usage: Option<(u64, u64)> = None;
            let mut client_gone = false;
            let mut upstream_err = false;
            loop {
                let next = match tokio::time::timeout(idle, stream.next()).await {
                    Ok(n) => n,
                    Err(_) => {
                        // Upstream stalled: abort the stream.
                        upstream_err = true;
                        let _ = tx
                            .send(Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "upstream stream idle timeout",
                            )))
                            .await;
                        break;
                    }
                };
                let Some(item) = next else { break };
                match item {
                    Ok(chunk) => {
                        out_bytes = out_bytes.saturating_add(chunk.len() as u64);
                        if out_bytes > MAX_SSE_TOTAL_BYTES {
                            upstream_err = true;
                            let _ = tx
                                .send(Err(std::io::Error::new(
                                    std::io::ErrorKind::Other,
                                    "response stream too large",
                                )))
                                .await;
                            break;
                        }
                        let mut parse = chunk.to_vec();
                        buf.append(&mut parse);
                        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
                            let line: Vec<u8> = buf.drain(..=pos).collect();
                            if let Some(u) = sse_usage_from_line(&line) {
                                // Merge: OpenAI reports both at the end; Anthropic
                                // reports input in message_start and output in message_delta.
                                let e = usage.get_or_insert((0, 0));
                                e.0 = e.0.max(u.0);
                                e.1 = e.1.max(u.1);
                            }
                        }
                        if buf.len() > MAX_SSE_LINE_BYTES {
                            // Unterminated garbage line: drop it, keep the stream bounded.
                            buf.clear();
                        }
                        if tx.send(Ok(chunk)).await.is_err() {
                            client_gone = true;
                            break;
                        }
                    }
                    Err(_) => {
                        upstream_err = true;
                        let _ = tx
                            .send(Err(std::io::Error::new(
                                std::io::ErrorKind::Other,
                                "upstream stream error",
                            )))
                            .await;
                        break;
                    }
                }
            }
            let (pt, ct) = match usage {
                Some((p, c)) => (p, c),
                None => (est_prompt, ((out_bytes / 4) as u64).max(1)),
            };
            let status = if client_gone || upstream_err { 499 } else { 200 };
            let dur = started.elapsed().as_millis() as u64;
            hold.settle(&path_owned, status, pt, ct, dur, &ip);
        });
        let body = Body::from_stream(ReceiverStream::new(rx));
        return Response::builder()
            .status(StatusCode::OK)
            .header(CONTENT_TYPE, "text/event-stream; charset=utf-8")
            .header(CACHE_CONTROL, "no-store")
            .header("X-Accel-Buffering", "no")
            .body(body)
            .unwrap_or_else(|_| reject(StatusCode::BAD_GATEWAY, "upstream unavailable"));
    }

    // Non-streaming 200 response (buffered up to 16 MiB).
    let raw = read_limited(resp, MAX_NONSTREAM_BYTES).await.unwrap_or_default();
    let usage = serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|j| j.get("usage").filter(|u| u.is_object()).cloned());
    let (pt, ct) = match usage.as_ref().and_then(usage_pair) {
        Some((p, c)) => (p, c),
        None => (est_prompt, ((raw.len() / 4) as u64).max(1)),
    };
    let ctype_out = if ctype.is_empty() {
        "application/json".to_string()
    } else {
        ctype
    };
    let dur = started.elapsed().as_millis() as u64;
    hold.settle(path, 200, pt, ct, dur, &ip);
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, ctype_out)
        .header(CACHE_CONTROL, "no-store")
        .body(Body::from(raw))
        .unwrap_or_else(|_| reject(StatusCode::BAD_GATEWAY, "upstream unavailable"))
}

// ---------------------------------------------------------------- lifecycle

struct ServerHandle {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    addr: std::net::SocketAddr,
    config: PathBuf,
    state: Arc<AppState>,
}

static SERVER: OnceLock<Mutex<Option<ServerHandle>>> = OnceLock::new();

fn server_slot() -> &'static Mutex<Option<ServerHandle>> {
    SERVER.get_or_init(|| Mutex::new(None))
}

/// Start the embedded gateway from `gateway.json`. Returns a human-readable
/// summary on success. Replaces any previously running embedded instance.
pub fn start(config_path: &Path) -> Result<String, String> {
    stop();
    let mut cfg = load_config(config_path)?;
    validate_for_start(&cfg, config_path)?;
    cfg.limits = cfg.limits.clone().sanitized();
    let addr: std::net::SocketAddr = format!("{}:{}", cfg.listen_host, cfg.listen_port)
        .parse()
        .map_err(|e| format!("invalid listen address {}:{}: {e}", cfg.listen_host, cfg.listen_port))?;
    let std_listener = std::net::TcpListener::bind(addr)
        .map_err(|e| format!("cannot bind {addr}: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("cannot configure listener: {e}"))?;
    let usage_path = usage_path_for(config_path);
    let summary = format!(
        "Embedded gateway listening on {}:{} -> {} ({} key(s))",
        cfg.listen_host,
        cfg.listen_port,
        cfg.upstream,
        cfg.keys.len()
    );
    let state = Arc::new(AppState::new(cfg, config_path.to_path_buf(), usage_path));
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let cfg2 = config_path.to_path_buf();
    let state2 = state.clone();
    std::thread::Builder::new()
        .name("beacon-gateway".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
            {
                Ok(rt) => rt,
                Err(_) => return,
            };
            rt.block_on(async move {
                let listener = match tokio::net::TcpListener::from_std(std_listener) {
                    Ok(l) => l,
                    Err(_) => return,
                };
                let app = Router::new()
                    .fallback(handle)
                    .layer(DefaultBodyLimit::disable())
                    .with_state(state);
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            });
        })
        .map_err(|e| format!("cannot start gateway thread: {e}"))?;

    // Wait until the socket accepts connections (listener is already bound).
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_ok() {
            break;
        }
        if Instant::now() >= deadline {
            let _ = tx;
            return Err(format!("embedded gateway did not start on {addr}"));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    *server_slot().lock().unwrap() = Some(ServerHandle {
        shutdown: Some(tx),
        addr,
        config: cfg2,
        state: state2,
    });
    Ok(summary)
}

/// Stop the embedded gateway if running.
pub fn stop() -> bool {
    let taken = server_slot().lock().unwrap().take();
    match taken {
        Some(mut h) => {
            if let Some(tx) = h.shutdown.take() {
                let _ = tx.send(());
            }
            // Wait briefly for the port to free; the worker thread exits on its own.
            let deadline = Instant::now() + Duration::from_secs(3);
            while std::net::TcpStream::connect_timeout(&h.addr, Duration::from_millis(100)).is_ok() {
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            true
        }
        None => false,
    }
}

pub fn is_running() -> bool {
    server_slot()
        .lock()
        .unwrap()
        .as_ref()
        .map(|h| std::net::TcpStream::connect_timeout(&h.addr, Duration::from_millis(150)).is_ok())
        .unwrap_or(false)
}

pub fn running_addr() -> Option<std::net::SocketAddr> {
    server_slot().lock().unwrap().as_ref().map(|h| h.addr)
}

pub fn running_config() -> Option<PathBuf> {
    server_slot()
        .lock()
        .unwrap()
        .as_ref()
        .map(|h| h.config.clone())
}

/// Validate a config without starting the server (CLI --check parity).
pub fn check_config(config_path: &Path) -> Result<String, String> {
    let cfg = load_config(config_path)?;
    validate_for_start(&cfg, config_path)?;
    let unlimited = cfg.limits.unlimited_fields();
    Ok(format!(
        "ok: config={} listen={}:{} upstream={} keys={} unlimited=[{}]",
        config_path.display(),
        cfg.listen_host,
        cfg.listen_port,
        cfg.upstream,
        cfg.keys.len(),
        unlimited.join(", ")
    ))
}

/// Re-check the public-mode rules (no unlimited limits, loopback listener)
/// against the current gateway.json and relay.json. Used before enabling
/// public access on an already running gateway.
pub fn validate_public(config_path: &Path) -> Result<(), String> {
    let cfg = load_config(config_path)?;
    validate_for_start(&cfg, config_path)
}

/// Foreground server for `--gateway-serve` (blocks until Ctrl+C / killed).
pub fn serve_forever(config_path: &Path) -> Result<(), String> {
    let mut cfg = load_config(config_path)?;
    validate_for_start(&cfg, config_path)?;
    cfg.limits = cfg.limits.clone().sanitized();
    let addr: std::net::SocketAddr = format!("{}:{}", cfg.listen_host, cfg.listen_port)
        .parse()
        .map_err(|e| format!("invalid listen address: {e}"))?;
    let std_listener = std::net::TcpListener::bind(addr)
        .map_err(|e| format!("cannot bind {addr}: {e}"))?;
    std_listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let usage_path = usage_path_for(config_path);
    let state = Arc::new(AppState::new(cfg, config_path.to_path_buf(), usage_path));
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(std_listener).map_err(|e| e.to_string())?;
        let app = Router::new()
            .fallback(handle)
            .layer(DefaultBodyLimit::disable())
            .with_state(state);
        axum::serve(listener, app).await.map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn py_json_len_matches_python_default_spacing() {
        let v = json!([{"role": "user", "content": "hi"}]);
        // Python: len(json.dumps(v, ensure_ascii=False)) == 35
        let s = serde_json::to_string(&v).unwrap();
        assert_eq!(py_json_len(&v), 35);
        assert!(s.len() < py_json_len(&v));
    }

    #[test]
    fn limits_sanitized_and_unlimited() {
        let lim = Limits {
            max_body_bytes: 0,
            max_prompt_chars: 0,
            max_output_tokens: 0,
            max_concurrent_global: 0,
            queue_wait_s: 9e9,
            request_timeout_s: -5.0,
            rpm_per_key: 0,
            daily_tokens_default: 0,
            max_concurrent_per_key: 0,
        };
        let un = lim.clone().unlimited_fields();
        assert!(un.contains(&"max_body_bytes") && un.contains(&"daily_tokens_default"));
        let s = lim.sanitized();
        assert_eq!(s.max_body_bytes, HARD_MAX_BODY_BYTES);
        assert_eq!(s.queue_wait_s, 300.0);
        assert_eq!(s.request_timeout_s, d_timeout());
    }

    #[test]
    fn quota_reservation_is_atomic_and_refunds() {
        let dir = std::env::temp_dir().join(format!("beacon-gw-quota-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let cfg_path = dir.join("gateway.json");
        let usage_path = dir.join("usage.jsonl");
        let _ = std::fs::remove_file(&usage_path);
        std::fs::write(
            &cfg_path,
            r#"{"listen_host":"127.0.0.1","listen_port":8787,"upstream":"http://127.0.0.1:8080"}"#,
        )
        .unwrap();
        let cfg = load_config(&cfg_path).unwrap();
        let st = Arc::new(AppState::new(cfg, cfg_path, usage_path));
        // limit 1000: 700 reserved, then the remaining 300, then refused.
        let h1 = st.reserve_quota("k", 1000, 700).unwrap();
        let h2 = st.reserve_quota("k", 1000, 700).unwrap();
        assert!(st.reserve_quota("k", 1000, 700).is_none());
        drop(h2); // refunds 300
        // Unlimited keys always get a no-op hold.
        assert!(st.reserve_quota("u", 0, 100_000).is_some());
        let h3 = st.reserve_quota("k", 1000, 50).unwrap();
        drop(h3); // refunds 50
        drop(h1); // refunds 700 -> budget is empty again
        assert!(st.reserve_quota("k", 1000, 1000).is_some());
    }

    #[test]
    fn anthropic_messages_clamp_and_usage() {
        let lim = Limits::default();
        let mut p = json!({
            "model": "claude-sonnet-4-5",
            "max_tokens": 32000,
            "system": [{"type": "text", "text": "you are helpful"}],
            "messages": [{"role": "user", "content": [{"type": "text", "text": "hi"}]}],
            "stream": true
        });
        assert!(clamp_payload(&mut p, "/v1/messages", &lim).is_none());
        assert_eq!(p["max_tokens"], 2048);
        assert!(p.get("stream_options").is_none());
        assert!(p.get("n").is_none());

        // Anthropic stream events: input in message_start, output in message_delta.
        let start = br#"data: {"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":24,"output_tokens":0,"cache_read_input_tokens":100}}}"#;
        assert_eq!(sse_usage_from_line(start), Some((124, 0)));
        let delta = br#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":31}}"#;
        assert_eq!(sse_usage_from_line(delta), Some((0, 31)));
        let openai = br#"data: {"id":"x","usage":{"prompt_tokens":10,"completion_tokens":5}}"#;
        assert_eq!(sse_usage_from_line(openai), Some((10, 5)));

        // count_tokens: no max_tokens injection.
        let mut c = json!({"model": "m", "messages": [{"role": "user", "content": "hi"}]});
        assert!(clamp_payload(&mut c, "/v1/messages/count_tokens", &lim).is_none());
        assert!(c.get("max_tokens").is_none());
    }

    #[test]
    fn authenticate_accepts_bearer_and_x_api_key() {
        let keys = vec![KeyCfg {
            name: "k".into(),
            sha256: sha256_hex("fk_k_secret"),
            daily_tokens: None,
            rpm: None,
        }];
        let mut bearer = HeaderMap::new();
        bearer.insert(AUTHORIZATION, "Bearer fk_k_secret".parse().unwrap());
        assert!(authenticate(&bearer, &keys).is_some());
        let mut xkey = HeaderMap::new();
        xkey.insert(
            axum::http::HeaderName::from_static("x-api-key"),
            "fk_k_secret".parse().unwrap(),
        );
        assert!(authenticate(&xkey, &keys).is_some());
        assert!(authenticate(&HeaderMap::new(), &keys).is_none());
        let mut wrong = HeaderMap::new();
        wrong.insert(AUTHORIZATION, "Basic abc".parse().unwrap());
        assert!(authenticate(&wrong, &keys).is_none());
    }

    #[test]
    fn clamp_enforces_limits() {
        let lim = Limits::default();
        let mut p = json!({"messages": [{"role": "user", "content": "hi"}], "max_tokens": 9999, "n": 3, "stream": true});
        assert!(clamp_payload(&mut p, "/v1/chat/completions", &lim).is_none());
        assert_eq!(p["max_tokens"], 2048);
        assert_eq!(p["n"], 1);
        assert_eq!(p["stream_options"]["include_usage"], true);
    }
}
