//! Downloads with live progress, cancel and resume (.part files).
//! Embedded ureq HTTP client — no curl.exe subprocess.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use beacon_ui::fmt_bytes;

use crate::core::{long_path, USER_AGENT};

#[derive(Clone, Debug, PartialEq)]
pub enum DlState {
    Running,
    Done,
    Cancelled,
    Failed(String),
}

#[derive(Clone)]
pub struct Download {
    pub dest: PathBuf,
    pub total: Option<u64>,
    pub state: Arc<Mutex<DlState>>,
    pub done: Arc<Mutex<u64>>,
    pub speed: Arc<Mutex<f64>>,
    pub cancel: Arc<AtomicBool>,
}

impl Download {
    pub fn state(&self) -> DlState {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or(DlState::Failed("gone".into()))
    }
    pub fn progress(&self) -> (u64, Option<u64>, f64) {
        (
            self.done.lock().map(|d| *d).unwrap_or(0),
            self.total,
            self.speed.lock().map(|s| *s).unwrap_or(0.0),
        )
    }
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    /// Wait until finished (blocks the calling thread).
    pub fn wait(&self) -> DlState {
        loop {
            {
                let st = self.state();
                if st != DlState::Running {
                    return st;
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Start a resumable download of `url` into `dest` (a .part path; the caller
/// renames to the final name on success). Returns immediately; poll state().
pub fn start(url: &str, dest: PathBuf, total_hint: Option<u64>) -> Result<Download, String> {
    let _ = fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")));
    let have0 = if dest.is_file() {
        fs::metadata(&dest).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(DlState::Running));
    let done = Arc::new(Mutex::new(have0));
    let speed = Arc::new(Mutex::new(0.0f64));

    let url = url.to_string();
    let dest2 = dest.clone();
    let cancel2 = cancel.clone();
    let state2 = state.clone();
    let done2 = done.clone();
    let speed2 = speed.clone();

    std::thread::spawn(move || {
        let agent = ureq::AgentBuilder::new()
            .tls_connector(Arc::new(
                ureq::native_tls::TlsConnector::new().expect("initialise system TLS"),
            ))
            .user_agent(USER_AGENT)
            .redirects(5)
            .timeout_connect(Duration::from_secs(20))
            .timeout_read(Duration::from_secs(30))
            .timeout_write(Duration::from_secs(30))
            .build();
        let t0 = Instant::now();
        let mut attempts = 0u32;
        loop {
            if cancel2.load(Ordering::Relaxed) {
                *state2.lock().unwrap() = DlState::Cancelled;
                return;
            }
            attempts += 1;
            let have = if dest2.is_file() {
                fs::metadata(&dest2).map(|m| m.len()).unwrap_or(0)
            } else {
                0
            };
            let mut req = agent.get(&url);
            if have > 0 {
                req = req.set("Range", &format!("bytes={}-", have));
            }
            let resp = match req.call() {
                Ok(r) => r,
                Err(ureq::Error::Status(416, _)) if have > 0 => {
                    let _ = fs::remove_file(&dest2);
                    *done2.lock().unwrap() = 0;
                    continue;
                }
                Err(e) => {
                    if attempts < 3 && !cancel2.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(400 * attempts as u64));
                        continue;
                    }
                    let msg = match e {
                        ureq::Error::Status(code, _) => format!("Download failed (HTTP {code}). Check the network and retry; the partial file is kept and the next attempt resumes it."),
                        ureq::Error::Transport(t) => format!("Download failed ({t}). Check the network and retry; the partial file is kept and the next attempt resumes it."),
                    };
                    *state2.lock().unwrap() = DlState::Failed(msg);
                    return;
                }
            };
            let status = resp.status();
            let append = have > 0 && status == 206;
            if have > 0 && status == 200 {
                // Server ignored Range: restart from scratch.
                let _ = fs::remove_file(&dest2);
                *done2.lock().unwrap() = 0;
            }
            let base = if append { have } else { 0 };
            let clen = resp
                .header("Content-Length")
                .and_then(|v| v.trim().parse::<u64>().ok())
                .map(|n| n + base);
            let mut opts = OpenOptions::new();
            opts.create(true).write(true);
            if append {
                opts.append(true);
            } else {
                opts.truncate(true);
            }
            let dest_s = long_path(&dest2);
            let mut fh = match opts.open(&dest_s) {
                Ok(f) => f,
                Err(e) => {
                    *state2.lock().unwrap() = DlState::Failed(format!("Cannot create {}: {e}", dest2.display()));
                    return;
                }
            };
            let mut reader = resp.into_reader();
            let mut buf = [0u8; 64 * 1024];
            let mut read_failed = false;
            loop {
                if cancel2.load(Ordering::Relaxed) {
                    drop(fh);
                    *state2.lock().unwrap() = DlState::Cancelled;
                    return;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Err(e) = fh.write_all(&buf[..n]) {
                            *state2.lock().unwrap() = DlState::Failed(format!("Write failed: {e}"));
                            return;
                        }
                        let sz = fs::metadata(&dest2).map(|m| m.len()).unwrap_or(0);
                        let elapsed = t0.elapsed().as_secs_f64().max(0.001);
                        *done2.lock().unwrap() = sz;
                        *speed2.lock().unwrap() = (sz.saturating_sub(have0)) as f64 / elapsed;
                    }
                    Err(e) => {
                        read_failed = true;
                        if attempts < 3 && !cancel2.load(Ordering::Relaxed) {
                            drop(fh);
                            std::thread::sleep(Duration::from_millis(400 * attempts as u64));
                            break;
                        }
                        let closed = e.to_string();
                        *state2.lock().unwrap() = DlState::Failed(format!(
                            "Download failed ({closed}). Check the network and retry; the partial file is kept and the next attempt resumes it."
                        ));
                        return;
                    }
                }
            }
            if cancel2.load(Ordering::Relaxed) {
                *state2.lock().unwrap() = DlState::Cancelled;
                return;
            }
            if read_failed {
                if attempts < 3 {
                    continue;
                }
                *state2.lock().unwrap() = DlState::Failed(
                    "Download was interrupted. Check the network and retry; the partial file is kept and the next attempt resumes it.".into(),
                );
                return;
            }
            let got = fs::metadata(&dest2).map(|m| m.len()).unwrap_or(0);
            if let Some(expect) = clen {
                if got < expect {
                    if attempts < 3 {
                        continue;
                    }
                    *state2.lock().unwrap() = DlState::Failed(format!(
                        "Download was incomplete ({} of {} bytes). Retry to resume.",
                        got, expect
                    ));
                    return;
                }
            }
            *done2.lock().unwrap() = got;
            *state2.lock().unwrap() = DlState::Done;
            return;
        }
    });

    Ok(Download {
        dest,
        total: total_hint,
        state,
        done,
        speed,
        cancel: cancel,
    })
}

pub fn progress_label(dl: &Download) -> String {
    let (done, total, speed) = dl.progress();
    match (total, speed) {
        (Some(t), s) if t > 0 => {
            let eta = ((t.saturating_sub(done)) as f64 / s.max(1.0)) as f64;
            format!(
                "{} / {}  ·  {}  ·  ETA {}",
                fmt_bytes(done),
                fmt_bytes(t),
                beacon_ui::fmt_speed(s),
                beacon_ui::fmt_eta(eta)
            )
        }
        _ => format!(
            "{} downloaded  ·  {}",
            fmt_bytes(done),
            beacon_ui::fmt_speed(speed)
        ),
    }
}
