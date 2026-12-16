# Beacon

A single-exe, fully portable manager for the local **Basalt** inference server
and **SearXNG** metasearch server on Windows — with one dark-themed control
panel.

![Beacon — Overview tab](assets/screenshot-overview.png)

## Screenshots

| Models | Search |
|:---:|:---:|
| ![Models tab](assets/screenshot-models.png) | ![Search tab](assets/screenshot-search.png) |

## Features

### Truly portable
- Everything — engine releases, models, SearXNG source + embedded Python
  runtime, settings, presets, logs — lives next to `beacon.exe`. The whole
  folder can be copied or moved to another PC (or a USB stick).
- No hardcoded absolute paths anywhere in the app.

### Basalt inference server
- Installs, updates and launches releases from the Basalt GitHub repository.
- Stable data is treated as read-only; `current` is a junction and the source
  of truth.
- Launch presets (save / save as / delete), "Launch from config file…",
  optional Pi config sync on launch, startup and tray options.
- Detects port ownership by walking the process tree (`basalt.exe → python.exe`)
  so it can stop servers it started and attach to servers started outside
  Beacon.

### Models
- Lists installed `.basalt` models with family, install date, size, KV options
  and a fit estimate.
- Delete models, import `.basalt` files from a folder (chunked copy with
  progress), auto-install a download once it finishes.

### SearXNG metasearch, managed end-to-end
- Installs from the `searxng/searxng` GitHub commit stream and extracts safely
  (skipping members whose names are invalid on NTFS, e.g.
  `utils/templates/.../x.conf:socket`).
- Applies the Windows `pwd` compatibility patch to `searx/valkeydb.py`,
  generates `settings.yml` with a random secret key and `json` response format.
- Downloads the Python 3.12 embeddable runtime + pip + `requirements.txt`,
  records the version, and can update or repair dependencies.
- All inside the portable `searxng/` folder.

### Reliability
- Resumable, cancellable downloads via `curl.exe`.
- `\\?\` long paths normalise `/` to `\`; the `current` junction is repaired
  when the folder moves.
- Every fallible action returns a human-readable error.

### UI / UX
- Dark egui/eframe (glow OpenGL) sidebar UI with 6 tabs: **Overview**,
  **Launch**, **Models**, **Engine**, **Search**, **Logs**.
- `Ctrl+1`…`Ctrl+6` and `Ctrl+Tab` shortcuts, in-window modals and progress
  dialogs, a first-run "still to set up" checklist, friendly setup errors.
- Tray icon with a start-minimised option.

## Quick start

1. Put `beacon.exe` in an empty folder (or copy your existing portable folder).
2. Launch it — the **Overview** tab shows what is still missing and offers
   one-click setup for Basalt and SearXNG.
3. Everything is downloaded into that folder; delete the folder to uninstall.

## Portable folder layout

```
Beacon/
├── beacon.exe
├── releases/<tag>/…       Basalt engine releases
├── current                junction → active release
├── launcher-config.json   generated launch config
├── models/*.basalt
├── searxng/
│   ├── app/               SearXNG source
│   ├── runtime/           embeddable Python 3.12
│   ├── settings.yml
│   └── version.json
├── state/
│   ├── presets.json
│   ├── settings.json
│   └── downloads/
└── logs/
```

## CLI helpers

Headless commands for scripting or troubleshooting (they append their result to
`logs/cli-setup.log`):

```bash
beacon.exe --searxng-setup               # install or update SearXNG
beacon.exe --install-basalt <zip> <tag>  # install a Basalt release from a local zip
```

## Build from source

```bash
cargo +stable-x86_64-pc-windows-gnu build --release
# then copy target/release/beacon.exe into your portable Beacon folder
```

The GNU toolchain is used because Git Bash's `/usr/bin/link.exe` shadows the
MSVC linker. Release profile: `opt-level = "s"`, LTO, `panic = "abort"`,
stripped → ~5 MB exe; working set ~75 MB (egui/eframe glow renderer).

## Project layout

- `crates/beacon/src/core.rs` — layout, releases/junction, models, hardware
  probe, presets, launch config, Pi sync, process/port ownership, logs.
- `crates/beacon/src/searxng.rs` — SearXNG install/update/runtime management.
- `crates/beacon/src/github.rs` — Basalt GitHub release check/install/cleanup.
- `crates/beacon/src/downloads.rs` — resumable curl.exe downloads.
- `crates/beacon/src/app.rs` — egui/eframe (glow OpenGL) UI + orchestration.
- `crates/beacon/src/win32.rs` — shell helpers, folder/file pickers, tray icon
  thread, app icon.
- `crates/ui` — small shared helpers/theme.

## License

MIT — see [LICENSE](LICENSE).
