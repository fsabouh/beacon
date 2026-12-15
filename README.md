# Beacon — source

A single-exe, fully portable manager
for the local **Basalt** inference server and **SearXNG** metasearch server.

## Features

- **Truly portable layout**: everything (engine releases, models, SearXNG
  source + embedded Python runtime, settings, presets, logs) lives next to
  `beacon.exe`. No hardcoded absolute paths anywhere in the app.
- **SearXNG is managed end-to-end** (new `searxng.rs`): install from the
  `searxng/searxng` GitHub commit stream, extract (skipping members whose
  names are invalid on NTFS, e.g. `utils/templates/.../x.conf:socket`), apply
  the Windows `pwd` compatibility patch to `searx/valkeydb.py`, generate
  `settings.yml` with a random secret key and `json` response format, download
  the Python 3.12 embeddable runtime + pip + `requirements.txt`, record
  version, update / repair dependencies. All inside `searxng/`.
- **Models**: delete installed model, import `.basalt` files from a folder
  (chunked copy with progress), auto-install after a download finishes.
- **Bug fixes**: page child controls' `WM_COMMAND`/`WM_NOTIFY` are
  forwarded to the main window (buttons did nothing before), `port_owner()`
  accepted only the first `GetExtendedTcpTable` call (always returned `None`),
  ownership detection walks the process tree (basalt.exe → python.exe),
  `\\?\` long paths normalise `/` to `\`, `current` junction is repaired when
  the folder moves.
- **UX**: dark egui/eframe (glow OpenGL) sidebar UI with 6 tabs (Overview,
  Launch, Models, Engine, Search, Logs), Ctrl+1..6 and Ctrl+Tab shortcuts,
  in-window modals/progress dialogs, first-run "still to set up" checklist,
  friendly setup errors, CLI helpers (`--searxng-setup`, `--install-basalt <zip> <tag>`).

## Build

```bash
cargo +stable-x86_64-pc-windows-gnu build --release
# then copy target/release/beacon.exe into your portable Beacon folder
```

The GNU toolchain is used because Git Bash's `/usr/bin/link.exe` shadows the
MSVC linker. Release profile: `opt-level = "s"`, LTO, panic=abort, stripped →
~5 MB; working set ~75 MB (egui/eframe glow renderer).

## Layout

- `crates/beacon/src/core.rs` — layout, releases/junction, models, hardware
  probe, presets, launch config, Pi sync, process/port ownership, logs.
- `crates/beacon/src/searxng.rs` — SearXNG install/update/runtime management.
- `crates/beacon/src/github.rs` — Basalt GitHub release check/install/cleanup.
- `crates/beacon/src/downloads.rs` — resumable curl.exe downloads.
- `crates/beacon/src/app.rs` — egui/eframe (glow OpenGL) UI + orchestration.
- `crates/beacon/src/win32.rs` — shell helpers, folder/file pickers, tray icon thread, app icon.
- `crates/ui` — small shared helpers/theme.
