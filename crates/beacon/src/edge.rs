//! Embedded TLS edge: Let's Encrypt (ACME TLS-ALPN-01) + TLS termination in
//! Beacon. Listens on 127.0.0.1:443 (reached via the outbound relay tunnel),
//! terminates TLS and pipes the plain HTTP stream to the embedded gateway on
//! 127.0.0.1:8787. No Caddy / external TLS binary.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::StreamExt;
use rustls_acme::caches::DirCache;
use rustls_acme::{is_tls_alpn_challenge, AcmeConfig};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::LazyConfigAcceptor;

/// Cap on concurrent edge connections (each one may hold a gateway request).
const MAX_EDGE_CONNS: usize = 128;
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const GATEWAY_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Idle connections (no bytes in either direction) are dropped after this.
const CONN_IDLE_TIMEOUT: Duration = Duration::from_secs(900);

static EDGE_RUNNING: AtomicBool = AtomicBool::new(false);
static EDGE_STATUS: OnceLock<Mutex<String>> = OnceLock::new();
type EdgeHandle = (tokio::sync::watch::Sender<bool>, std::thread::JoinHandle<()>);
static EDGE_STOP: OnceLock<Mutex<Option<EdgeHandle>>> = OnceLock::new();

// ---------------------------------------------------------------- peer attribution

/// Ephemeral loopback source port -> public client IP. The tunnel client binds
/// a socket to an ephemeral port, registers it here, then dials the edge on
/// 127.0.0.1:443; the edge looks the port up when it accepts the connection.
static PEERS: OnceLock<Mutex<HashMap<u16, String>>> = OnceLock::new();

fn peers() -> &'static Mutex<HashMap<u16, String>> {
    PEERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn valid_peer(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 45
        && s.bytes()
            .all(|b| b.is_ascii_digit() || b == b'.' || b == b':' || b.is_ascii_hexdigit())
}

/// Register the public client IP for the next loopback connection from
/// `local_port`. Called by the tunnel client before it connects.
pub fn register_peer(local_port: u16, ip: &str) {
    if local_port == 0 || !valid_peer(ip) {
        return;
    }
    if let Ok(mut m) = peers().lock() {
        // Bounded: stale entries would only exist for connections that never
        // reached the edge, and those are unregistered on drop.
        if m.len() > 512 {
            m.clear();
        }
        m.insert(local_port, ip.to_string());
    }
}

/// Forget a tag that was never consumed by the edge.
pub fn unregister_peer(local_port: u16) {
    if let Ok(mut m) = peers().lock() {
        m.remove(&local_port);
    }
}

fn take_peer(local_port: u16) -> Option<String> {
    peers().lock().ok().and_then(|mut m| m.remove(&local_port))
}

// ---------------------------------------------------------------- peer header

/// Header the edge stamps on every HTTP request forwarded to the gateway. The
/// gateway stores it as the `ip` field of the usage record; any value sent by
/// a client is stripped first.
const PEER_HEADER: &str = "X-Beacon-Peer";
/// Header blocks larger than this are treated as "not HTTP" and piped as-is.
const MAX_HEADER_BLOCK: usize = 32 * 1024;

enum InjectMode {
    /// Collecting the next request's header block.
    Headers(Vec<u8>),
    /// Skipping the remaining body bytes of the current request.
    Skip(u64),
}

/// Rewrites the client → gateway byte stream so every HTTP request carries
/// `X-Beacon-Peer: <ip>`. Request framing is followed via `Content-Length`, so
/// keep-alive connections get the header on every request; anything that does
/// not look like plain HTTP/1.x (e.g. chunked bodies) is passed through
/// unchanged from that point on.
struct PeerInjector {
    peer: String,
    mode: InjectMode,
    passthrough: bool,
}

impl PeerInjector {
    fn new(peer: &str) -> Self {
        PeerInjector {
            peer: peer.to_string(),
            mode: InjectMode::Headers(Vec::new()),
            passthrough: false,
        }
    }

    fn push(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len() + 96);
        let mut pending: Vec<u8> = input.to_vec();
        while !pending.is_empty() && !self.passthrough {
            match &mut self.mode {
                InjectMode::Skip(0) => {
                    self.mode = InjectMode::Headers(Vec::new());
                }
                InjectMode::Skip(n) => {
                    let take = (*n).min(pending.len() as u64) as usize;
                    out.extend_from_slice(&pending[..take]);
                    *n -= take as u64;
                    pending.drain(..take);
                    if *n == 0 {
                        self.mode = InjectMode::Headers(Vec::new());
                    }
                }
                InjectMode::Headers(buf) => {
                    buf.extend_from_slice(&pending);
                    pending.clear();
                    let Some(end) = find_head_end(buf) else {
                        if buf.len() > MAX_HEADER_BLOCK {
                            out.extend_from_slice(buf);
                            buf.clear();
                            self.passthrough = true;
                        }
                        break;
                    };
                    let head = buf[..end].to_vec();
                    let body = buf[end + 4..].to_vec();
                    buf.clear();
                    let Some((rewritten, cl)) = rewrite_head(&head, &self.peer) else {
                        // Unrecognised framing: give up on injection for the
                        // rest of the connection and forward what we held back.
                        out.extend_from_slice(&head);
                        out.extend_from_slice(b"\r\n\r\n");
                        out.extend_from_slice(&body);
                        self.passthrough = true;
                        break;
                    };
                    out.extend_from_slice(&rewritten);
                    let body_len = body.len() as u64;
                    if body_len >= cl {
                        out.extend_from_slice(&body[..cl as usize]);
                        pending = body[cl as usize..].to_vec();
                        self.mode = InjectMode::Headers(Vec::new());
                    } else {
                        out.extend_from_slice(&body);
                        self.mode = InjectMode::Skip(cl - body_len);
                    }
                }
            }
        }
        if !pending.is_empty() {
            out.extend_from_slice(&pending);
        }
        out
    }
}

/// Index of the `\r\n\r\n` that terminates a header block.
fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Validate a request header block and return the rewritten bytes (with
/// `X-Beacon-Peer` injected, any client-supplied copy removed) plus the body
/// length from `Content-Length`. `None` when the block is not a plain HTTP/1.x
/// request or uses chunked transfer encoding.
fn rewrite_head(head: &[u8], peer: &str) -> Option<(Vec<u8>, u64)> {
    let mut lines = head.split(|&b| b == b'\n').map(|l| {
        l.strip_suffix(b"\r").unwrap_or(l)
    });
    let req_line = lines.next()?;
    // "METHOD /path HTTP/1.x"
    let mut parts = req_line.split(|&b| b == b' ');
    let method = parts.next()?;
    let target = parts.next()?;
    let version = parts.next()?;
    if method.is_empty()
        || target.is_empty()
        || !version.starts_with(b"HTTP/1.")
        || !method.iter().all(|b| b.is_ascii_uppercase())
    {
        return None;
    }
    let mut kept: Vec<&[u8]> = Vec::new();
    let mut content_length: Option<u64> = None;
    for line in lines {
        let lower = String::from_utf8_lossy(line).to_ascii_lowercase();
        if lower.starts_with("transfer-encoding:") {
            return None;
        }
        if lower.starts_with("x-beacon-peer:") {
            continue; // never trust a client-supplied value
        }
        if let Some(v) = lower.strip_prefix("content-length:") {
            let n = v.trim().parse::<u64>().ok()?;
            content_length = Some(content_length.unwrap_or(0).max(n));
        }
        kept.push(line);
    }
    let cl = match content_length {
        Some(n) => n,
        None => match method {
            b"GET" | b"HEAD" | b"OPTIONS" | b"DELETE" => 0,
            _ => return None,
        },
    };
    let mut out = Vec::with_capacity(head.len() + 48);
    out.extend_from_slice(req_line);
    out.extend_from_slice(b"\r\n");
    for l in kept {
        out.extend_from_slice(l);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(PEER_HEADER.as_bytes());
    out.extend_from_slice(b": ");
    out.extend_from_slice(peer.as_bytes());
    out.extend_from_slice(b"\r\n\r\n");
    Some((out, cl))
}

fn status_slot() -> &'static Mutex<String> {
    EDGE_STATUS.get_or_init(|| Mutex::new("stopped".into()))
}

fn stop_slot() -> &'static Mutex<Option<EdgeHandle>> {
    EDGE_STOP.get_or_init(|| Mutex::new(None))
}

fn set_status(msg: impl Into<String>) {
    if let Ok(mut s) = status_slot().lock() {
        *s = msg.into();
    }
}

pub fn status_text() -> String {
    status_slot()
        .lock()
        .map(|s| s.clone())
        .unwrap_or_else(|_| "unknown".into())
}

pub fn is_running() -> bool {
    EDGE_RUNNING.load(Ordering::Relaxed)
}

/// Start the TLS edge on 127.0.0.1:443 for `domain`, forwarding decrypted TCP
/// to `gateway_addr` (normally 127.0.0.1:8787). ACME certificates are cached
/// in `cache_dir`.
pub fn start(
    domain: &str,
    email: &str,
    production: bool,
    cache_dir: &Path,
    gateway_addr: &str,
) -> Result<String, String> {
    stop();
    let domain = domain.trim().to_ascii_lowercase();
    if domain.is_empty() {
        return Err("public domain is empty".into());
    }
    if domain.contains("://") || domain.contains('/') {
        return Err("public domain must be a bare hostname (e.g. llm.example.com)".into());
    }
    let gw_loopback = gateway_addr
        .strip_prefix("127.0.0.1:")
        .or_else(|| gateway_addr.strip_prefix("localhost:"))
        .is_some();
    if !gw_loopback {
        return Err(format!(
            "edge gateway address must be on loopback (127.0.0.1:PORT), got {gateway_addr}"
        ));
    }
    std::fs::create_dir_all(cache_dir)
        .map_err(|e| format!("Cannot create ACME cache {}: {e}", cache_dir.display()))?;
    let std_listener = std::net::TcpListener::bind(("127.0.0.1", 443))
        .map_err(|e| format!("cannot bind 127.0.0.1:443 for TLS edge: {e}"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("cannot configure TLS edge listener: {e}"))?;

    let (tx, mut rx) = tokio::sync::watch::channel(false);
    EDGE_RUNNING.store(true, Ordering::Relaxed);
    set_status(format!("starting ACME/TLS for {domain} …"));

    let domain2 = domain.clone();
    let email2 = email.trim().to_string();
    let cache = cache_dir.to_path_buf();
    let gw = gateway_addr.to_string();
    let handle = std::thread::Builder::new()
        .name("beacon-edge".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    set_status(format!("runtime error: {e}"));
                    EDGE_RUNNING.store(false, Ordering::Relaxed);
                    return;
                }
            };
            rt.block_on(async move {
                let mut acme = AcmeConfig::new([domain2.as_str()])
                    .cache(DirCache::new(cache))
                    .directory_lets_encrypt(production);
                if !email2.is_empty() {
                    acme = acme.contact([format!("mailto:{email2}")]);
                }
                let mut state = acme.state();
                let challenge_cfg = state.challenge_rustls_config();
                let default_cfg = state.default_rustls_config();

                // Drive certificate acquisition / renewal events.
                tokio::spawn(async move {
                    loop {
                        match state.next().await {
                            Some(Ok(ev)) => {
                                // Keep a compact status line for the UI/log.
                                let txt = format!("ACME: {ev:?}");
                                set_status(txt);
                            }
                            Some(Err(e)) => {
                                set_status(format!("ACME error: {e}"));
                            }
                            None => break,
                        }
                    }
                });

                let listener = match tokio::net::TcpListener::from_std(std_listener) {
                    Ok(l) => l,
                    Err(e) => {
                        set_status(format!("listener error: {e}"));
                        EDGE_RUNNING.store(false, Ordering::Relaxed);
                        return;
                    }
                };
                set_status(format!(
                    "TLS edge listening on 127.0.0.1:443 for {domain2} (ACME {}, gateway {gw})",
                    if production { "production" } else { "staging" }
                ));
                let conns = Arc::new(tokio::sync::Semaphore::new(MAX_EDGE_CONNS));
                loop {
                    tokio::select! {
                        _ = rx.changed() => break,
                        res = listener.accept() => {
                            match res {
                                Ok((tcp, _peer)) => {
                                    // Drop immediately when the edge is saturated.
                                    let permit = match conns.clone().try_acquire_owned() {
                                        Ok(p) => p,
                                        Err(_) => {
                                            drop(tcp);
                                            continue;
                                        }
                                    };
                                    // Public client IP, if the tunnel client tagged
                                    // this loopback connection.
                                    let peer_ip = tcp
                                        .peer_addr()
                                        .ok()
                                        .and_then(|a| take_peer(a.port()));
                                    let challenge_cfg = challenge_cfg.clone();
                                    let default_cfg = default_cfg.clone();
                                    let gw = gw.clone();
                                    tokio::spawn(async move {
                                        let _permit = permit;
                                        let _ = tcp.set_nodelay(true);
                                        let accepted = match tokio::time::timeout(
                                            TLS_HANDSHAKE_TIMEOUT,
                                            LazyConfigAcceptor::new(Default::default(), tcp),
                                        )
                                        .await
                                        {
                                            Ok(Ok(a)) => a,
                                            _ => return,
                                        };
                                        if is_tls_alpn_challenge(&accepted.client_hello()) {
                                            if let Ok(Ok(mut tls)) = tokio::time::timeout(
                                                TLS_HANDSHAKE_TIMEOUT,
                                                accepted.into_stream(challenge_cfg),
                                            )
                                            .await
                                            {
                                                let _ = tls.shutdown().await;
                                            }
                                            return;
                                        }
                                        let mut tls = match tokio::time::timeout(
                                            TLS_HANDSHAKE_TIMEOUT,
                                            accepted.into_stream(default_cfg),
                                        )
                                        .await
                                        {
                                            Ok(Ok(t)) => t,
                                            _ => return,
                                        };
                                        let local = match tokio::time::timeout(
                                            GATEWAY_CONNECT_TIMEOUT,
                                            TcpStream::connect(&gw),
                                        )
                                        .await
                                        {
                                            Ok(Ok(l)) => l,
                                            _ => {
                                                let _ = tls
                                                    .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                                    .await;
                                                let _ = tls.shutdown().await;
                                                return;
                                            }
                                        };
                                        let _ = local.set_nodelay(true);
                                        pipe_with_idle(tls, local, CONN_IDLE_TIMEOUT, peer_ip)
                                            .await;
                                    });
                                }
                                Err(_) => {
                                    tokio::time::sleep(Duration::from_millis(50)).await;
                                }
                            }
                        }
                    }
                }
                EDGE_RUNNING.store(false, Ordering::Relaxed);
                set_status("stopped");
            });
        })
        .map_err(|e| {
            EDGE_RUNNING.store(false, Ordering::Relaxed);
            format!("cannot start TLS edge thread: {e}")
        })?;
    *stop_slot().lock().unwrap() = Some((tx, handle));
    Ok(format!(
        "TLS edge starting on 127.0.0.1:443 for {domain} → {gateway_addr}"
    ))
}

/// Copy bytes in both directions until either side closes, the peer errors,
/// or nothing moves for `idle`. When `peer` is known, every HTTP request
/// forwarded to the gateway gets an `X-Beacon-Peer: <peer>` header.
async fn pipe_with_idle(
    tls: tokio_rustls::server::TlsStream<TcpStream>,
    local: TcpStream,
    idle: Duration,
    peer: Option<String>,
) {
    let (mut tr, mut tw) = tokio::io::split(tls);
    let (mut lr, mut lw) = local.into_split();
    let mut cbuf = [0u8; 16 * 1024];
    let mut lbuf = [0u8; 16 * 1024];
    let mut c_open = true; // client -> gateway
    let mut l_open = true; // gateway -> client
    let mut injector = peer.as_deref().map(PeerInjector::new);
    while c_open || l_open {
        tokio::select! {
            r = tokio::time::timeout(idle, tr.read(&mut cbuf)), if c_open => {
                match r {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                        c_open = false;
                        let _ = lw.shutdown().await;
                    }
                    Ok(Ok(n)) => {
                        let data = &cbuf[..n];
                        match injector.as_mut() {
                            Some(inj) => {
                                let out = inj.push(data);
                                if lw.write_all(&out).await.is_err() {
                                    break;
                                }
                            }
                            None => {
                                if lw.write_all(data).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            r = tokio::time::timeout(idle, lr.read(&mut lbuf)), if l_open => {
                match r {
                    Ok(Ok(0)) | Ok(Err(_)) | Err(_) => {
                        l_open = false;
                        let _ = tw.shutdown().await;
                    }
                    Ok(Ok(n)) => {
                        if tw.write_all(&lbuf[..n]).await.is_err() {
                            break;
                        }
                        if tw.flush().await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
    }
}

pub fn stop() {
    let taken = stop_slot().lock().unwrap().take();
    if let Some((tx, handle)) = taken {
        let _ = tx.send(true);
        // Join so the listener on 127.0.0.1:443 is closed before a restart binds it.
        let _ = handle.join();
    }
    EDGE_RUNNING.store(false, Ordering::Relaxed);
    set_status("stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inject(peer: &str, chunks: &[&[u8]]) -> Vec<u8> {
        let mut inj = PeerInjector::new(peer);
        let mut out = Vec::new();
        for c in chunks {
            out.extend_from_slice(&inj.push(c));
        }
        out
    }

    #[test]
    fn injects_header_on_every_keepalive_request() {
        let req = b"POST /v1/chat/completions HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\n{}";
        // Feed it twice on one connection plus a GET at the end.
        let mut stream = Vec::new();
        stream.extend_from_slice(req);
        stream.extend_from_slice(req);
        stream.extend_from_slice(b"GET /v1/models HTTP/1.1\r\nHost: x\r\n\r\n");
        let out = inject("203.0.113.7", &[&stream]);
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.matches("X-Beacon-Peer: 203.0.113.7\r\n").count(), 3, "{text}");
        assert!(text.contains("Content-Length: 2\r\nX-Beacon-Peer: 203.0.113.7\r\n\r\n{}"));
        // Bodies are untouched: the "{}" is not scanned as a header.
        assert_eq!(text.matches("{}").count(), 2);
    }

    #[test]
    fn handles_split_chunks_and_strips_client_supplied_header() {
        let a = b"POST /v1/messages HTTP/1.1\r\nX-Beacon-Peer: 1.2.3.4\r\nContent-Len";
        let b = b"gth: 5\r\n\r\nhelloGET /v1/mo";
        let c = b"dels HTTP/1.1\r\nHost: x\r\n\r\n";
        let out = inject("198.51.100.9", &[a, b, c]);
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains("1.2.3.4"), "{text}");
        assert_eq!(text.matches("X-Beacon-Peer: 198.51.100.9\r\n").count(), 2, "{text}");
        assert!(text.ends_with("\r\n\r\nhelloGET /v1/models HTTP/1.1\r\nHost: x\r\nX-Beacon-Peer: 198.51.100.9\r\n\r\n"), "{text}");
    }

    #[test]
    fn body_that_looks_like_headers_is_not_rewritten() {
        let body = b"POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 66\r\n\r\n{\"a\":\"GET /x HTTP/1.1\\r\\n\\r\\n\"}";
        let out = inject("203.0.113.7", &[body]);
        let text = String::from_utf8_lossy(&out).to_string();
        assert_eq!(text.matches("X-Beacon-Peer").count(), 1, "{text}");
    }

    #[test]
    fn non_http_and_chunked_fall_back_to_passthrough() {
        // Bytes that never form a header block are held back until the 32 KiB
        // bound trips, then piped through unchanged.
        let mut raw = b"\x16\x03\x01\x00\xa5garbage-not-http".to_vec();
        raw.resize(MAX_HEADER_BLOCK + 10, b'.');
        assert_eq!(inject("203.0.113.7", &[&raw]), raw);
        let chunked = b"POST /v1/chat HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\r\n";
        assert_eq!(inject("203.0.113.7", &[chunked]), chunked.to_vec());
    }

    #[test]
    fn peer_registry_round_trip() {
        register_peer(4, "203.0.113.5");
        register_peer(4, "not-an-ip");
        assert_eq!(take_peer(4).as_deref(), Some("203.0.113.5"));
        assert!(take_peer(4).is_none());
        register_peer(5, "203.0.113.6");
        unregister_peer(5);
        assert!(take_peer(5).is_none());
    }
}
