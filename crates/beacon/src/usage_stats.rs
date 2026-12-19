//! Usage aggregation over the gateway's token-only logs.
//!
//! Two files, both in `state/gateway/`:
//!   usage.jsonl        the live append-only log (rotated to usage.jsonl.1 at 8 MiB)
//!   usage-daily.jsonl  finalized per-day rollup, rewritten by the embedded
//!                      gateway whenever the local day changes. It is the
//!                      authoritative source for past days, so 30-day figures
//!                      survive log rotation and restarts.
//!
//! Records never contain prompts or completions — only key name, path, status,
//! token counts, duration and (since v1 monitoring) the remote peer address.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

/// Aggregates for one (day, key).
#[derive(Clone, Copy, Debug, Default)]
pub struct DayAgg {
    pub requests: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub duration_ms: u64,
}

impl DayAgg {
    pub fn add(&mut self, status: u16, prompt: u64, completion: u64, dur_ms: u64) {
        self.requests = self.requests.saturating_add(1);
        if status >= 400 {
            self.errors = self.errors.saturating_add(1);
        }
        self.prompt_tokens = self.prompt_tokens.saturating_add(prompt);
        self.completion_tokens = self.completion_tokens.saturating_add(completion);
        self.duration_ms = self.duration_ms.saturating_add(dur_ms);
    }

    pub fn tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

/// day ("YYYY-MM-DD") -> key name -> aggregates.
pub type DailyMap = BTreeMap<String, BTreeMap<String, DayAgg>>;

/// `<dir>/usage-daily.jsonl` for the given usage log path.
pub fn daily_path(usage_path: &Path) -> PathBuf {
    usage_path.with_file_name("usage-daily.jsonl")
}

fn rotated_path(usage_path: &Path) -> PathBuf {
    usage_path.with_extension("jsonl.1")
}

// ---------------------------------------------------------------- date math

/// Days since 1970-01-01 for a `YYYY-MM-DD` day string.
pub fn day_num(s: &str) -> Option<i64> {
    let mut it = s.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

/// Inverse of [`day_num`].
pub fn day_str(z: i64) -> String {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

// ---------------------------------------------------------------- rollup file

/// Read `usage-daily.jsonl`. Unknown/garbage lines are skipped.
pub fn read_daily(path: &Path) -> DailyMap {
    let mut map = DailyMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return map;
    };
    for line in text.lines() {
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (Some(day), Some(key)) = (
            rec.get("day").and_then(|v| v.as_str()),
            rec.get("key").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        if day.len() != 10 || key.is_empty() {
            continue;
        }
        let g = |name: &str| rec.get(name).and_then(|v| v.as_u64()).unwrap_or(0);
        let e = map
            .entry(day.to_string())
            .or_default()
            .entry(key.to_string())
            .or_default();
        e.requests = e.requests.saturating_add(g("requests"));
        e.errors = e.errors.saturating_add(g("errors"));
        e.prompt_tokens = e.prompt_tokens.saturating_add(g("prompt_tokens"));
        e.completion_tokens = e.completion_tokens.saturating_add(g("completion_tokens"));
        e.duration_ms = e.duration_ms.saturating_add(g("duration_ms_sum"));
    }
    map
}

/// Rewrite `usage-daily.jsonl` from `map`, keeping the newest 120 days.
pub fn write_daily(path: &Path, map: &DailyMap) -> std::io::Result<()> {
    let Some(last) = map.keys().filter_map(|d| day_num(d)).max() else {
        return Ok(());
    };
    let mut out = String::new();
    for (day, keys) in map {
        let Some(n) = day_num(day) else { continue };
        if last - n > 120 {
            continue;
        }
        for (key, a) in keys {
            let rec = json!({
                "day": day,
                "key": key,
                "requests": a.requests,
                "errors": a.errors,
                "prompt_tokens": a.prompt_tokens,
                "completion_tokens": a.completion_tokens,
                "duration_ms_sum": a.duration_ms,
            });
            out.push_str(&rec.to_string());
            out.push('\n');
        }
    }
    let tmp = path.with_extension("jsonl.tmp");
    std::fs::write(&tmp, out.as_bytes())?;
    std::fs::rename(&tmp, path)
}

// ---------------------------------------------------------------- log scan

fn scan_file(path: &Path, into: &mut DailyMap) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for line in text.lines() {
        let Ok(rec) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let (Some(day), Some(key)) = (
            rec.get("day").and_then(|v| v.as_str()),
            rec.get("key").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        if day.len() != 10 || key.is_empty() {
            continue;
        }
        let status = rec.get("status").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
        let pt = rec.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
        let ct = rec
            .get("completion_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let ms = rec.get("duration_ms").and_then(|v| v.as_u64()).unwrap_or(0);
        into.entry(day.to_string())
            .or_default()
            .entry(key.to_string())
            .or_default()
            .add(status, pt, ct, ms);
    }
}

/// Per-day aggregates computed from the live log + its rotated backup.
pub fn scan_logs(usage_path: &Path) -> DailyMap {
    let mut map = DailyMap::new();
    scan_file(&rotated_path(usage_path), &mut map);
    scan_file(usage_path, &mut map);
    map
}

/// Merge the rollup file and the logs. Past days present in the rollup file
/// win (the logs only cover the last rotation window); `today` always comes
/// from the logs, which are live.
pub fn load(usage_path: &Path, today: &str) -> DailyMap {
    let mut map = scan_logs(usage_path);
    for (day, keys) in read_daily(&daily_path(usage_path)) {
        if day.as_str() >= today {
            continue;
        }
        map.insert(day, keys);
    }
    map
}

/// Write the rollup file when the logs hold past days it does not cover yet
/// (e.g. Beacon was not running at midnight). Returns true when rewritten.
pub fn ensure_rollup(usage_path: &Path, today: &str, map: &DailyMap) -> bool {
    let existing = read_daily(&daily_path(usage_path));
    let missing = map
        .keys()
        .any(|d| d.as_str() < today && !existing.contains_key(d));
    missing && write_daily(&daily_path(usage_path), map).is_ok()
}

// ---------------------------------------------------------------- UI summary

#[derive(Clone, Debug, Default)]
pub struct UsageKey {
    pub key: String,
    pub today_tokens: u64,
    pub week_tokens: u64,
    pub week_requests: u64,
    pub month_tokens: u64,
    pub month_requests: u64,
    pub month_errors: u64,
    pub month_prompt: u64,
    pub month_completion: u64,
    pub month_avg_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct UsageDay {
    pub day: String,
    pub tokens: u64,
    pub requests: u64,
    pub errors: u64,
}

#[derive(Clone, Debug, Default)]
pub struct UsageSummary {
    pub today: String,
    /// Sorted by 30-day tokens, descending.
    pub keys: Vec<UsageKey>,
    /// Ascending, last 30 days that have traffic.
    pub days: Vec<UsageDay>,
    pub today_tokens: u64,
    pub today_requests: u64,
    pub today_errors: u64,
    pub month_tokens: u64,
    pub month_requests: u64,
    pub loaded: bool,
}

/// Build the UI summary for `usage_path`. Cheap enough for a background poll
/// (two capped log files + one small rollup file).
pub fn summary(usage_path: &Path, today: &str) -> UsageSummary {
    let mut out = UsageSummary {
        today: today.to_string(),
        ..Default::default()
    };
    let Some(today_n) = day_num(today) else {
        return out;
    };
    let map = load(usage_path, today);
    out.loaded = !map.is_empty();
    let mut keys: BTreeMap<String, UsageKey> = BTreeMap::new();
    for (day, per_key) in &map {
        let Some(n) = day_num(day) else { continue };
        let age = today_n - n;
        if age < 0 || age > 29 {
            continue;
        }
        let in_week = age <= 6;
        let mut day_tokens = 0u64;
        let mut day_requests = 0u64;
        let mut day_errors = 0u64;
        for (name, a) in per_key {
            let tok = a.tokens();
            day_tokens = day_tokens.saturating_add(tok);
            day_requests = day_requests.saturating_add(a.requests);
            day_errors = day_errors.saturating_add(a.errors);
            let k = keys.entry(name.clone()).or_insert_with(|| UsageKey {
                key: name.clone(),
                ..Default::default()
            });
            if age == 0 {
                k.today_tokens = tok;
                out.today_tokens = out.today_tokens.saturating_add(tok);
                out.today_requests = out.today_requests.saturating_add(a.requests);
                out.today_errors = out.today_errors.saturating_add(a.errors);
            }
            k.month_tokens = k.month_tokens.saturating_add(tok);
            k.month_requests = k.month_requests.saturating_add(a.requests);
            k.month_errors = k.month_errors.saturating_add(a.errors);
            k.month_prompt = k.month_prompt.saturating_add(a.prompt_tokens);
            k.month_completion = k.month_completion.saturating_add(a.completion_tokens);
            k.month_avg_ms = k.month_avg_ms.saturating_add(a.duration_ms);
            if in_week {
                k.week_tokens = k.week_tokens.saturating_add(tok);
                k.week_requests = k.week_requests.saturating_add(a.requests);
            }
        }
        if day_requests > 0 {
            out.days.push(UsageDay {
                day: day.clone(),
                tokens: day_tokens,
                requests: day_requests,
                errors: day_errors,
            });
            out.month_tokens = out.month_tokens.saturating_add(day_tokens);
            out.month_requests = out.month_requests.saturating_add(day_requests);
        }
    }
    for k in keys.values_mut() {
        if k.month_requests > 0 {
            k.month_avg_ms /= k.month_requests;
        }
    }
    let mut list: Vec<UsageKey> = keys.into_values().collect();
    list.sort_by(|a, b| {
        b.month_tokens
            .cmp(&a.month_tokens)
            .then_with(|| a.key.cmp(&b.key))
    });
    out.keys = list;
    out.days.sort_by(|a, b| a.day.cmp(&b.day));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_roundtrip() {
        for s in ["1970-01-01", "2026-12-31", "2024-02-29", "2026-01-01"] {
            assert_eq!(day_str(day_num(s).unwrap()), s);
        }
        assert_eq!(day_num("2026-12-31").unwrap() - day_num("2026-12-30").unwrap(), 1);
        assert!(day_num("nope").is_none());
    }

    #[test]
    fn merge_prefers_rollup_for_past_days() {
        let dir = std::env::temp_dir().join(format!("beacon-usage-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let usage = dir.join("usage.jsonl");
        let _ = std::fs::remove_file(&usage);
        let _ = std::fs::remove_file(daily_path(&usage));
        let rec = |day: &str, key: &str, st: u16, pt: u64, ct: u64| {
            json!({"ts": format!("{day}T10:00:00"), "day": day, "key": key, "path": "/v1/chat/completions",
                   "status": st, "prompt_tokens": pt, "completion_tokens": ct, "duration_ms": 100})
            .to_string()
        };
        std::fs::write(
            &usage,
            format!(
                "{}\n{}\n{}\n",
                rec("2026-12-16", "alice", 200, 10, 5),
                rec("2026-12-17", "alice", 200, 100, 50),
                rec("2026-12-17", "bob", 429, 0, 0),
            ),
        )
        .unwrap();
        // Rollup holds the complete 2026-12-16 (the log only kept one of its rows).
        let mut d = DailyMap::new();
        let mut a = DayAgg::default();
        a.add(200, 1000, 500, 10);
        a.add(500, 0, 0, 10);
        d.insert("2026-12-16".into(), BTreeMap::from([("alice".to_string(), a)]));
        write_daily(&daily_path(&usage), &d).unwrap();

        let today = "2026-12-17";
        let sum = summary(&usage, today);
        assert_eq!(sum.today_tokens, 150);
        assert_eq!(sum.today_requests, 2);
        assert_eq!(sum.today_errors, 1);
        assert_eq!(sum.keys.len(), 2);
        let alice = sum.keys.iter().find(|k| k.key == "alice").unwrap();
        assert_eq!(alice.today_tokens, 150);
        assert_eq!(alice.month_tokens, 1500 + 150);
        assert_eq!(alice.month_requests, 3);
        // 30-day rollup written by the gateway keeps past days; today comes from the log.
        let merged = load(&usage, today);
        assert_eq!(merged["2026-12-16"]["alice"].tokens(), 1500);
        assert_eq!(merged["2026-12-17"]["bob"].errors, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
