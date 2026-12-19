// BEACON — lightweight local-model launcher for Windows (native Win32).
// Entry point: no console window, ever.
#![windows_subsystem = "windows"]
#![recursion_limit = "256"]

mod app;
mod core;
mod downloads;
mod edge;
mod embed_gateway;
mod gateway;
mod github;
mod http;
mod searxng;
mod tunnel;
mod usage_stats;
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
        if cmd == "--relay-tunnel" {
            // Debug helper: run only the outbound tunnel and print status.
            let layout = core::Layout::new();
            let dir = gateway::state_dir(&layout);
            let path = args
                .get(2)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| crate::tunnel::ensure_config(&dir));
            let cfg = crate::tunnel::load_config(&path);
            match crate::tunnel::start(&cfg) {
                Ok(m) => eprintln!("{m}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));
                let st = crate::tunnel::status();
                eprintln!("connected={} {}", st.connected, st.detail);
            }
        }
        if cmd == "--relay-serve" {
            // Foreground edge + tunnel (debugging on the PC).
            let layout = core::Layout::new();
            let dir = gateway::state_dir(&layout);
            let path = args
                .get(2)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| crate::tunnel::ensure_config(&dir));
            let cfg = crate::tunnel::load_config(&path);
            let cache = dir.join("certs");
            if let Err(e) = crate::edge::start(
                &cfg.domain,
                &cfg.email,
                cfg.acme_production,
                &cache,
                "127.0.0.1:8787",
            ) {
                eprintln!("{e}");
                std::process::exit(1);
            }
            if let Err(e) = crate::tunnel::start(&cfg) {
                crate::edge::stop();
                eprintln!("{e}");
                std::process::exit(1);
            }
            eprintln!("relay edge+tunnel running; Ctrl+C to stop");
            loop {
                std::thread::sleep(std::time::Duration::from_secs(3600));
            }
        }
        if cmd == "--gateway-serve" {
            let cfg_path = args
                .get(2)
                .cloned()
                .or_else(|| std::env::var("GATEWAY_CONFIG").ok())
                .filter(|s| !s.trim().is_empty())
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    let layout = core::Layout::new();
                    gateway::ensure_config(&layout)
                        .unwrap_or_else(|_| gateway::config_path(&gateway::state_dir(&layout)))
                });
            if let Err(e) = embed_gateway::serve_forever(&cfg_path) {
                eprintln!("{e}");
                std::process::exit(1);
            }
            return;
        }
        if cmd == "--gateway-check" {
            let layout = core::Layout::new();
            let cfg_path = args
                .get(2)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    gateway::ensure_config(&layout)
                        .unwrap_or_else(|_| gateway::config_path(&gateway::state_dir(&layout)))
                });
            match embed_gateway::check_config(&cfg_path) {
                Ok(msg) => println!("{msg}"),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        if cmd == "--gateway-usage" {
            // Usage rollup: beacon.exe --gateway-usage [usage.jsonl]
            let layout = core::Layout::new();
            let usage = args
                .get(2)
                .map(std::path::PathBuf::from)
                .unwrap_or_else(|| {
                    let dir = gateway::state_dir(&layout);
                    embed_gateway::usage_path_for(&gateway::config_path(&dir))
                });
            let sum = usage_stats::summary(&usage, &embed_gateway::today_day_str());
            println!(
                "today {}: {} tokens, {} requests, {} errors | 30 days: {} tokens, {} requests",
                sum.today, sum.today_tokens, sum.today_requests, sum.today_errors, sum.month_tokens, sum.month_requests
            );
            for k in &sum.keys {
                println!(
                    "  {:<16} today={:<10} 7d={:<10}/{}req 30d={:<10}/{}req err={} avg={}ms in={} out={}",
                    k.key, k.today_tokens, k.week_tokens, k.week_requests, k.month_tokens, k.month_requests,
                    k.month_errors, k.month_avg_ms, k.month_prompt, k.month_completion
                );
            }
            for d in &sum.days {
                println!("  {} tokens={} requests={} errors={}", d.day, d.tokens, d.requests, d.errors);
            }
            return;
        }
        if cmd == "gateway" {
            let layout = core::Layout::new();
            let cfg_path = gateway::ensure_config(&layout)
                .unwrap_or_else(|_| gateway::config_path(&gateway::state_dir(&layout)));
            if let Err(e) = gateway::cli(&cfg_path, &args[2..]) {
                eprintln!("{e}");
                std::process::exit(1);
            }
            return;
        }
        if cmd == "--sync-pi" {
            // Headless Pi sync: read what the engine is serving right now and
            // write `contextWindow` / `maxTokens` into Pi's models.json.
            let layout = core::Layout::new();
            let cfg_ctx = core::config_context_hint(&layout.generated_config()).unwrap_or(0);
            let wait = args
                .get(2)
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(20);
            let msg = match core::wait_for_served_model(std::time::Duration::from_secs(wait)) {
                Some((id, ctx)) if ctx > 0 => core::sync_pi_config(&id, &id, ctx, None, true),
                Some((id, _)) if cfg_ctx > 0 => {
                    let m = core::sync_pi_config(&id, &id, cfg_ctx, None, true);
                    format!("{m} (context from the launch config — the engine did not report one)")
                }
                _ => "Pi sync: could not query /v1/models on the engine port.".to_string(),
            };
            println!("{msg}");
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
                log_line(&format!("latest SearXNG version {}", v.version()));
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
