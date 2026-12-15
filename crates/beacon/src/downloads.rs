//! Downloads via curl.exe with live progress, cancel and resume (.part files).
//! Resumable, cancellable, friendly errors.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use beacon_ui::fmt_bytes;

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
    child: Arc<Mutex<Option<std::process::Child>>>,
}

impl Download {
    pub fn state(&self) -> DlState {
        self.state.lock().map(|s| s.clone()).unwrap_or(DlState::Failed("gone".into()))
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
        // Kill curl right away instead of waiting for the poll loop.
        if let Some(mut c) = self.child.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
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

fn find_curl() -> Option<PathBuf> {
    // curl.exe ships with Windows 10 1803+; also check PATH.
    let sys = format!(r"{}\System32\curl.exe", std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into()));
    if Path::new(&sys).is_file() {
        return Some(PathBuf::from(sys));
    }
    for dir in std::env::split_paths(&std::env::var("PATH").unwrap_or_default()) {
        let p = dir.join("curl.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Start a resumable download of `url` into `dest` (a .part path; the caller
/// renames to the final name on success). Returns immediately; poll state().
pub fn start(url: &str, dest: PathBuf, total_hint: Option<u64>) -> Result<Download, String> {
    let curl = find_curl().ok_or_else(|| {
        "curl.exe was not found. It ships with Windows 10 1803 and later; \
         reinstall or update Windows to enable downloads."
            .to_string()
    })?;
    let _ = fs::create_dir_all(dest.parent().unwrap_or(Path::new(".")));
    let have = if dest.is_file() { fs::metadata(&dest).map(|m| m.len()).unwrap_or(0) } else { 0 };
    let cancel = Arc::new(AtomicBool::new(false));
    let state = Arc::new(Mutex::new(DlState::Running));
    let done = Arc::new(Mutex::new(have));
    let speed = Arc::new(Mutex::new(0.0f64));
    let child: Arc<Mutex<Option<std::process::Child>>> = Arc::new(Mutex::new(None));

    let url = url.to_string();
    let dest2 = dest.clone();
    let cancel2 = cancel.clone();
    let state2 = state.clone();
    let done2 = done.clone();
    let speed2 = speed.clone();
    let child2 = child.clone();

    std::thread::spawn(move || {
        let t0 = Instant::now();
        let mut last_size = have;
        let mut resume = have > 0;
        loop {
            let mut args: Vec<String> = vec![
                "-L".into(), "-sS".into(), "--fail".into(), "-o".into(),
                dest2.to_string_lossy().into_owned(),
            ];
            if resume {
                args.insert(1, "-C".into());
                args.insert(2, "-".into());
            }
            args.push(url.clone());
            let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            let mut cmd = Command::new(&curl);
            cmd.args(&arg_refs)
                .creation_flags(0x0800_0000)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped());
            let child_proc = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    *state2.lock().unwrap() = DlState::Failed(format!("Failed to start curl: {e}"));
                    return;
                }
            };
            *child2.lock().unwrap() = Some(child_proc);

            // Poll progress + cancellation until the child exits.
            let rc = loop {
                if cancel2.load(Ordering::Relaxed) {
                    if let Some(mut c) = child2.lock().unwrap().take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    *state2.lock().unwrap() = DlState::Cancelled;
                    return;
                }
                match child2.lock().unwrap().as_mut() {
                    Some(c) => match c.try_wait() {
                        Ok(Some(status)) => break status.code().unwrap_or(-1),
                        Ok(None) => {}
                        Err(_) => break -1,
                    },
                    None => break -1,
                }
                let size = fs::metadata(&dest2).map(|m| m.len()).unwrap_or(0);
                let elapsed = t0.elapsed().as_secs_f64().max(0.001);
                *done2.lock().unwrap() = size;
                *speed2.lock().unwrap() = (size.saturating_sub(have)) as f64 / elapsed;
                last_size = size;
                std::thread::sleep(Duration::from_millis(250));
            };
            *child2.lock().unwrap() = None;

            if cancel2.load(Ordering::Relaxed) {
                *state2.lock().unwrap() = DlState::Cancelled;
                return;
            }
            if rc == 0 {
                *done2.lock().unwrap() = fs::metadata(&dest2).map(|m| m.len()).unwrap_or(0);
                *state2.lock().unwrap() = DlState::Done;
                return;
            }
            // exit 33 = server does not support ranges: restart from scratch.
            if rc == 33 && resume {
                resume = false;
                let _ = fs::remove_file(&dest2);
                *done2.lock().unwrap() = 0;
                last_size = 0;
                continue;
            }
            let _ = last_size;
            *state2.lock().unwrap() = DlState::Failed(format!(
                "Download failed (curl exit {rc}). Check the network and retry; \
                 the partial file is kept and the next attempt resumes it."
            ));
            return;
        }
    });

    Ok(Download {
        dest,
        total: total_hint,
        state,
        done,
        speed,
        cancel,
        child,
    })
}

pub fn progress_label(dl: &Download) -> String {
    let (done, total, speed) = dl.progress();
    match (total, speed) {
        (Some(t), s) if t > 0 => {
            let eta = ((t - done) as f64 / s.max(1.0)) as f64;
            format!(
                "{} / {}  ·  {}  ·  ETA {}",
                fmt_bytes(done),
                fmt_bytes(t),
                beacon_ui::fmt_speed(s),
                beacon_ui::fmt_eta(eta)
            )
        }
        _ => format!("{} downloaded  ·  {}", fmt_bytes(done), beacon_ui::fmt_speed(speed)),
    }
}