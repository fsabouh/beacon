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

### LLM gateway (embedded)
- **Gateway** tab for the in-process Rust gateway: exact allowlist
  (`/v1/models`, `/v1/chat/completions`, `/v1/completions`, `/v1/messages`,
  `/v1/messages/count_tokens`), bearer API keys
  stored as SHA-256 hashes, per-key RPM/daily token quotas, global concurrency
  queue, prompt/body/output clamps, SSE pass-through with usage parsing and
  token-only `usage.jsonl`.
- Runs entirely inside Beacon — no `gateway.py`, Python, companion folder,
  scheduled tasks, WireGuard app or Caddy needed. State lives in the portable
  folder under `state/gateway/` (`gateway.json`, `usage.jsonl`); a `gateway/`
  folder left next to the Beacon folder by the older external stack is migrated
  once on first start.
- Keys reload live (no gateway restart) and can be managed from the Gateway
  tab or headlessly: `beacon.exe gateway add|list|revoke|check`.
- `beacon.exe --gateway-serve` runs the embedded gateway headless in the
  foreground for debugging.
- **Live monitoring** (Gateway tab → *Live*): requests in flight, global
  concurrency slot and queue depth, per-key RPM window + tokens used today vs
  the daily quota, and the last 40 requests (time, key, path, HTTP status, ms,
  tokens, remote peer).
- **Usage rollup** (Gateway tab → *Usage*): today / 7-day / 30-day tokens and
  requests per key, error counts, average duration, in/out token split and a
  daily bar chart. Past days are persisted to `state/gateway/usage-daily.jsonl`
  by the gateway at day rollover (and at startup for days found only in the
  log), so the numbers survive log rotation and restarts.
  `beacon.exe --gateway-usage [usage.jsonl]` prints the same rollup headlessly.
- **Remote peer attribution**: the relay sends the public client's IP in the
  tunnel `OPEN` frame, the tunnel client tags its loopback dial to the TLS
  edge, and the edge stamps `X-Beacon-Peer` on every forwarded HTTP request
  (any client-supplied copy is stripped). The gateway stores it as `ip` on the
  `usage.jsonl` record and shows it in the Live table. Calls that arrive
  straight on `127.0.0.1:8787` have an empty `ip`.
  The relay VM must run the matching `deploy/relay/relayd.py` for IPs to show
  up; older relays still work, the `ip` field just stays empty.

### Public access (controlled by API key)
- Beacon embeds the **TLS edge** (Let's Encrypt ACME TLS-ALPN-01, `rustls-acme`,
  certs cached in `state/gateway/certs/`) and an **outbound TLS tunnel client**
  (`beacon-relay`). No WireGuard, Caddy, HAProxy or `gateway.py` on the PC.
- The tunnel is TLS with **certificate pinning**: Beacon checks the SHA-256 of
  the relay's TLS certificate (`pin_sha256` in `state/gateway/relay.json`)
  before it sends the shared token, then authenticates with
  HMAC-SHA256(token, server nonce). Tunnel streams are hard-wired to Beacon's
  local TLS edge (`127.0.0.1:443`); the relay cannot pick a local port.
- The Google VM only runs `deploy/relay/relayd.py` (Python stdlib, unprivileged
  `llm-relay` user with only `CAP_NET_BIND_SERVICE`): public `:443` is tunneled
  to Beacon's TLS edge; the shared `:80` port answers plain HTTP with a 301
  redirect to the configured `--redirect-host` and upgrades connections that
  start with a TLS ClientHello to the tunnel endpoint. No extra firewall port
  is needed. Every public request still goes through the embedded gateway's
  key auth, quotas and rate limits.
- One-time VM setup (as root, from `deploy/relay/`):
  ```bash
  sudo bash setup-relay.sh
  ```
  The script installs `relayd.py`, creates the `llm-relay` user, a self-signed
  relay certificate + shared token (if missing) and a hardened systemd unit,
  and prints the **certificate pin**. Read the token with
  `sudo cat /etc/llm-relay/token`. Paste host, tunnel port (`80`), token,
  certificate pin and domain into **Gateway → Public access**, then
  **Save & apply**. The old `haproxy` / `wg-quick@wg0` services are disabled.
- **Tunnel health** on the Public access card: connected-since uptime, open and
  total streams, payload bytes up/down, reconnect count and the last
  connection error with its age (live counters from the tunnel client, no
  relay round-trip).
- Debug helpers: `beacon.exe --relay-serve [relay.json]` (edge + tunnel in the
  foreground) and `beacon.exe --relay-tunnel [relay.json]` (tunnel status).

### Reliability
- Resumable, cancellable downloads via the embedded HTTP client (no `curl.exe` subprocess).
- `\\?\` long paths normalise `/` to `\`; the `current` junction is repaired
  when the folder moves.
- Every fallible action returns a human-readable error.

### UI / UX
- Dark egui/eframe (glow OpenGL) sidebar UI with 7 tabs: **Overview**,
  **Launch**, **Models**, **Engine**, **Search**, **Logs**, **Gateway**.
- `Ctrl+1`…`Ctrl+7` and `Ctrl+Tab` shortcuts, in-window modals and progress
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
beacon.exe gateway list                  # gateway key management (add/list/revoke/check)
beacon.exe --gateway-serve [dir]         # run the embedded gateway headless (foreground)
beacon.exe --gateway-check [dir]         # validate gateway.json
beacon.exe --gateway-usage [usage.jsonl] # today / 7-day / 30-day usage rollup
beacon.exe --sync-pi [wait_seconds]      # read /v1/models and rewrite Pi's models.json (contextWindow/maxTokens)
```

## What is loaded right now

The **Overview** tab has a **Served model** card that reads the live engine
(`/v1/models`, `/props`, `/health`) and shows the loaded preset, the model
file, its quant, the context window, the KV-cache format, slots/GPUs, the
default sampling parameters, reasoning efforts, the model id clients must use,
and whether Pi's `models.json` is in sync. The sidebar repeats the short form
(preset · context · quant · KV) from every tab.

Pi's `models.json` is re-synced automatically: after a launch Beacon waits for
the engine to report its real `n_ctx` (the port opens ~15 s before the weights
are loaded) and falls back to the preset's context if the engine never reports
one; while a server is running — including one Beacon attached to on startup —
any change of the served model or context rewrites the entry. In the **Launch**
tab the "Update Pi config on launch" checkbox is followed by the context Pi
currently has on disk.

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
- `crates/beacon/src/downloads.rs` — resumable downloads (embedded HTTP client,
  progress, cancel).
- `crates/beacon/src/gateway.rs` — LLM gateway stack: `gateway.json` key
  management, layered status checks, end-to-end probe, task/service actions.
- `crates/beacon/src/embed_gateway.rs` — the in-process axum gateway (auth,
  quotas, SSE pass-through, usage log, live counters).
- `crates/beacon/src/edge.rs` — embedded TLS edge (ACME TLS-ALPN-01) with peer
  header injection; `crates/beacon/src/tunnel.rs` — pinned-TLS tunnel client.
- `crates/beacon/src/usage_stats.rs` — usage aggregation (`usage.jsonl` +
  `usage-daily.jsonl`) for the Usage card and `--gateway-usage`.
- `crates/beacon/src/app.rs` — egui/eframe (glow OpenGL) UI + orchestration.
- `crates/beacon/src/win32.rs` — shell helpers, folder/file pickers, tray icon
  thread, app icon.
- `crates/ui` — small shared helpers/theme.

## License

MIT — see [LICENSE](LICENSE).
