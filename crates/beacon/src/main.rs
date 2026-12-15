// BEACON — lightweight local-model launcher for Windows (native Win32).
// Entry point: no console window, ever.
#![windows_subsystem = "windows"]
#![recursion_limit = "256"]

mod app;
mod core;
mod downloads;
mod github;
mod searxng;
mod win32;

fn main() {
    // Optional headless CLI (useful for scripting / testing):
    //   beacon.exe --searxng-setup     install or update SearXNG
    //   beacon.exe --version           print the version to a log next to it
    let args: Vec<String> = std::env::args().collect();
    if let Some(cmd) = args.get(1) {
        if cmd == "--install-basalt" {
            // beacon.exe --install-basalt <zip> <tag>
            let layout = core::Layout::new();
            let log = layout.logs_dir().join("cli-setup.log");
            let _ = std::fs::create_dir_all(layout.logs_dir());
            let write = |s: &str| {
                use std::io::Write;
                if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                    let _ = writeln!(fh, "{s}");
                }
            };
            let zip = args.get(2).cloned().unwrap_or_default();
            let tag = args.get(3).cloned().unwrap_or_default();
            match github::install_release_zip(&layout, std::path::Path::new(&zip), &tag, "", true) {
                Ok(r) => write(&format!("OK: installed {}", r.tag)),
                Err(e) => write(&format!("ERROR: {e}")),
            }
            return;
        }
        if cmd == "--searxng-setup" {
            let layout = core::Layout::new();
            let log = layout.logs_dir().join("cli-setup.log");
            let _ = std::fs::create_dir_all(layout.logs_dir());
            let log_line = |s: &str| {
                use std::io::Write;
                if let Ok(mut fh) = std::fs::OpenOptions::new().create(true).append(true).open(&log) {
                    let _ = writeln!(fh, "{s}");
                }
            };
            log_line("fetching latest SearXNG commit…");
            let res = (|| -> Result<String, String> {
                let v = searxng::fetch_latest_commit()?;
                log_line(&format!("latest commit {} ({})", v.short(), v.date));
                searxng::install_or_update(&layout, &v, &|s| log_line(s))
            })();
            match res {
                Ok(m) => log_line(&format!("OK: {m}")),
                Err(e) => log_line(&format!("ERROR: {e}")),
            }
            return;
        }
    }
    app::run();
}
