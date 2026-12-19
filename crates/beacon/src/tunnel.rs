//! Outbound encrypted reverse tunnel client (Beacon → public relay VM).
//!
//! The relay VM accepts public TCP :443 (plus an HTTP→HTTPS redirect on :80)
//! and multiplexes each public connection over one outbound TLS connection to
//! Beacon. Beacon reconnects automatically and pipes each incoming stream to
//! its local TLS edge (127.0.0.1:443 → embedded gateway 127.0.0.1:8787).
//!
//! Transport is TLS with server certificate pinning: Beacon compares the
//! SHA-256 of the relay's TLS certificate (from `relay.json: pin_sha256`)
//! against the certificate the relay presents *before* sending any secret.
//! After the TLS handshake a shared token proves Beacon's identity via
//! HMAC-SHA256 over a server nonce.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader,
};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{DigitallySignedStruct, Error as TlsError, SignatureScheme};
use tokio_rustls::TlsConnector;

const AUTH: u8 = 1;
const AUTH_OK: u8 = 2;
const OPEN: u8 = 3;
const DATA: u8 = 4;
const EOF: u8 = 5;
const RESET: u8 = 6;

/// Hard limits on what the relay side may make us allocate.
const MAX_FRAME_PAYLOAD: usize = 64 * 1024;
const MAX_STREAMS: usize = 64;
const STREAM_QUEUE_FRAMES: usize = 8;
const MAX_HANDSHAKE_LINE: usize = 128;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Drop and reconnect if the relay sends nothing for this long (no traffic
/// at all on any stream). The relay sends a keepalive frame every 20 s, so
/// 120 s means "5 missed keepalives" and a dead path is noticed in ~2 min
/// instead of 30 min.
const TUNNEL_IDLE_TIMEOUT: Duration = Duration::from_secs(120);
/// The only local service a tunnel stream may ever reach.
const LOCAL_TARGET_PORT: u16 = 443;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct RelayConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub token: String,
    /// SHA-256 of the relay's TLS certificate (hex, colons/whitespace allowed).
    #[serde(default)]
    pub pin_sha256: String,
    pub domain: String,
    pub email: String,
    pub acme_production: bool,
}

impl Default for RelayConfig {
    fn default() -> Self {
        // Host, domain and token are deployment-specific: fill them in on the
        // Gateway tab (Public access) or in relay.json — never ship a default.
        RelayConfig {
            enabled: false,
            host: String::new(),
            port: 80,
            token: String::new(),
            pin_sha256: String::new(),
            domain: String::new(),
            email: String::new(),
            acme_production: true,
        }
    }
}

pub fn config_path(dir: &Path) -> PathBuf {
    dir.join("relay.json")
}

pub fn load_config(path: &Path) -> RelayConfig {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str::<RelayConfig>(t.trim_start_matches('\u{feff}')).ok())
        .unwrap_or_default()
}

pub fn save_config(path: &Path, cfg: &RelayConfig) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Cannot create {}: {e}", parent.display()))?;
    }
    let mut text = serde_json::to_string_pretty(cfg).map_err(|e| e.to_string())?;
    text.push('\n');
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, text.as_bytes()).map_err(|e| format!("Cannot write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("Cannot replace {}: {e}", path.display()))
}

pub fn ensure_config(dir: &Path) -> PathBuf {
    let p = config_path(dir);
    if !p.is_file() {
        let _ = save_config(&p, &RelayConfig::default());
    }
    p
}

#[derive(Clone, Debug, Default)]
pub struct TunnelStatus {
    pub connected: bool,
    pub detail: String,
    /// Unix seconds when the current tunnel connection was established
    /// (0 while disconnected).
    pub connected_since: u64,
    /// Successful connections after the first one since the tunnel started.
    pub reconnects: u64,
    pub streams_active: usize,
    pub streams_total: u64,
    /// Public → local (request) and local → public (response) payload bytes.
    pub bytes_up: u64,
    pub bytes_down: u64,
    /// Last connection error and how long ago it happened (seconds, 0 = never).
    pub last_error: String,
    pub last_error_age_s: u64,
}

static STATUS: OnceLock<Mutex<TunnelStatus>> = OnceLock::new();
static RUNNING: OnceLock<Mutex<bool>> = OnceLock::new();
static CONNECTED_SINCE: AtomicU64 = AtomicU64::new(0);
static EVER_CONNECTED: AtomicBool = AtomicBool::new(false);
static RECONNECTS: AtomicU64 = AtomicU64::new(0);
static STREAMS_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static STREAMS_TOTAL: AtomicU64 = AtomicU64::new(0);
static BYTES_UP: AtomicU64 = AtomicU64::new(0);
static BYTES_DOWN: AtomicU64 = AtomicU64::new(0);
static LAST_ERROR_AT: AtomicU64 = AtomicU64::new(0);
static LAST_ERROR: OnceLock<Mutex<String>> = OnceLock::new();

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn status_slot() -> &'static Mutex<TunnelStatus> {
    STATUS.get_or_init(|| Mutex::new(TunnelStatus::default()))
}

fn running_slot() -> &'static Mutex<bool> {
    RUNNING.get_or_init(|| Mutex::new(false))
}

fn last_error_slot() -> &'static Mutex<String> {
    LAST_ERROR.get_or_init(|| Mutex::new(String::new()))
}

fn set_status(connected: bool, detail: impl Into<String>) {
    if let Ok(mut s) = status_slot().lock() {
        s.connected = connected;
        s.detail = detail.into();
    }
    if connected {
        if EVER_CONNECTED.swap(true, AtomicOrdering::SeqCst) {
            RECONNECTS.fetch_add(1, AtomicOrdering::SeqCst);
        }
        CONNECTED_SINCE.store(unix_now(), AtomicOrdering::SeqCst);
    } else {
        CONNECTED_SINCE.store(0, AtomicOrdering::SeqCst);
    }
}

fn note_error(err: &str) {
    if let Ok(mut s) = last_error_slot().lock() {
        *s = err.to_string();
    }
    LAST_ERROR_AT.store(unix_now(), AtomicOrdering::SeqCst);
}

fn reset_counters() {
    CONNECTED_SINCE.store(0, AtomicOrdering::SeqCst);
    EVER_CONNECTED.store(false, AtomicOrdering::SeqCst);
    RECONNECTS.store(0, AtomicOrdering::SeqCst);
    STREAMS_TOTAL.store(0, AtomicOrdering::SeqCst);
    BYTES_UP.store(0, AtomicOrdering::SeqCst);
    BYTES_DOWN.store(0, AtomicOrdering::SeqCst);
    LAST_ERROR_AT.store(0, AtomicOrdering::SeqCst);
    if let Ok(mut s) = last_error_slot().lock() {
        s.clear();
    }
}

pub fn status() -> TunnelStatus {
    let mut st = status_slot().lock().map(|s| s.clone()).unwrap_or_default();
    st.connected_since = CONNECTED_SINCE.load(AtomicOrdering::Relaxed);
    st.reconnects = RECONNECTS.load(AtomicOrdering::Relaxed);
    st.streams_active = STREAMS_ACTIVE.load(AtomicOrdering::Relaxed);
    st.streams_total = STREAMS_TOTAL.load(AtomicOrdering::Relaxed);
    st.bytes_up = BYTES_UP.load(AtomicOrdering::Relaxed);
    st.bytes_down = BYTES_DOWN.load(AtomicOrdering::Relaxed);
    st.last_error = last_error_slot().lock().map(|s| s.clone()).unwrap_or_default();
    let at = LAST_ERROR_AT.load(AtomicOrdering::Relaxed);
    st.last_error_age_s = if at == 0 {
        0
    } else {
        unix_now().saturating_sub(at)
    };
    st
}

pub fn is_running() -> bool {
    *running_slot().lock().unwrap_or_else(|e| e.into_inner())
}

pub fn is_connected() -> bool {
    status().connected
}

// ---------------------------------------------------------------- frame io

fn build_frame(kind: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(9 + payload.len());
    v.push(kind);
    v.extend_from_slice(&id.to_be_bytes());
    v.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    v.extend_from_slice(payload);
    v
}

async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<(u8, u32, Vec<u8>), String> {
    let mut hdr = [0u8; 9];
    r.read_exact(&mut hdr)
        .await
        .map_err(|e| format!("tunnel connection closed: {e}"))?;
    let kind = hdr[0];
    let id = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    let len = u32::from_be_bytes([hdr[5], hdr[6], hdr[7], hdr[8]]) as usize;
    if len > MAX_FRAME_PAYLOAD {
        return Err(format!("tunnel frame too large ({len} bytes)"));
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        r.read_exact(&mut payload)
            .await
            .map_err(|e| format!("tunnel frame truncated: {e}"))?;
    }
    Ok((kind, id, payload))
}

/// Read one `\n`-terminated line, refusing anything longer than `max` bytes.
async fn read_line_limited<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> Result<String, String> {
    let mut out: Vec<u8> = Vec::new();
    loop {
        let (chunk, done) = {
            let buf = r
                .fill_buf()
                .await
                .map_err(|e| format!("tunnel handshake read failed: {e}"))?;
            if buf.is_empty() {
                return Err("tunnel connection closed during handshake".into());
            }
            match buf.iter().position(|&b| b == b'\n') {
                Some(pos) => (buf[..=pos].to_vec(), true),
                None => (buf.to_vec(), false),
            }
        };
        let n = chunk.len();
        if out.len() + n > max {
            return Err("tunnel handshake line too long".into());
        }
        out.extend_from_slice(&chunk);
        r.consume(n);
        if done {
            break;
        }
    }
    String::from_utf8(out).map_err(|_| "tunnel handshake line is not valid UTF-8".into())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse a SHA-256 pin from hex (ignores ':', '-', spaces, and case).
pub fn parse_pin_sha256(input: &str) -> Result<[u8; 32], String> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b':' | b'-' | b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if clean.len() != 64 {
        return Err(format!(
            "certificate pin must be 64 hex characters (got {}), e.g. the output of setup-relay.sh",
            clean.len()
        ));
    }
    let mut out = [0u8; 32];
    for (i, pair) in clean.chunks_exact(2).enumerate() {
        let hi = hex_val(pair[0]).ok_or_else(|| "certificate pin contains non-hex characters".to_string())?;
        let lo = hex_val(pair[1]).ok_or_else(|| "certificate pin contains non-hex characters".to_string())?;
        out[i] = (hi << 4) | lo;
    }
    Ok(out)
}

fn ct_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------- pinned TLS

#[derive(Debug)]
struct PinVerifier {
    pin: [u8; 32],
    algs: tokio_rustls::rustls::crypto::WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let digest = Sha256::digest(end_entity.as_ref());
        if ct_eq_bytes(&digest, &self.pin) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::General(
                "relay TLS certificate does not match the pinned SHA-256".into(),
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        tokio_rustls::rustls::crypto::verify_tls12_signature(message, cert, dss, &self.algs)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        tokio_rustls::rustls::crypto::verify_tls13_signature(message, cert, dss, &self.algs)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

#[allow(deprecated)]
fn build_tls_connector(pin: [u8; 32]) -> Result<TlsConnector, String> {
    let provider = Arc::new(tokio_rustls::rustls::crypto::ring::default_provider());
    let verifier = Arc::new(PinVerifier {
        pin,
        algs: provider.signature_verification_algorithms,
    });
    let cfg = tokio_rustls::rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS configuration error: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

// ---------------------------------------------------------------- HMAC-SHA256

fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k = [0u8; BLOCK];
    if key.len() > BLOCK {
        let d = Sha256::digest(key);
        k[..32].copy_from_slice(&d);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(&ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(&opad);
    outer.update(&inner_digest);
    let out = outer.finalize();
    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

// ---------------------------------------------------------------- connection loop

struct StreamEntry {
    tx: mpsc::Sender<Vec<u8>>,
    handle: tokio::task::JoinHandle<()>,
}

/// Decrements the active-stream counter when the stream task ends (also when
/// the task is aborted or dropped).
struct StreamGuard(Arc<AtomicUsize>);

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, AtomicOrdering::SeqCst);
        STREAMS_ACTIVE.fetch_sub(1, AtomicOrdering::SeqCst);
    }
}

/// Releases the edge peer tag if the stream ends without the edge accepting
/// the connection (e.g. it failed to dial).
struct PeerTagGuard(Option<u16>);

impl Drop for PeerTagGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            crate::edge::unregister_peer(p);
        }
    }
}

/// Parse the OPEN payload: 2-byte big-endian port (ignored — the destination is
/// always loopback:443) followed by the public client's IP as ASCII text.
fn open_peer_ip(payload: &[u8]) -> String {
    if payload.len() <= 2 {
        return String::new();
    }
    let s = String::from_utf8_lossy(&payload[2..]);
    let s = s.trim();
    if s.is_empty() || s.len() > 45 {
        return String::new();
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.' || b == b':' || b.is_ascii_hexdigit())
    {
        return String::new();
    }
    s.to_string()
}

/// Connect to the local TLS edge. When the relay told us the public client's
/// IP, bind the outgoing loopback socket to an ephemeral port and hand that
/// port to the edge, which maps it back to the IP after accepting (and stamps
/// `X-Beacon-Peer` on the HTTP requests it forwards to the gateway).
async fn dial_local_edge(client_ip: &str) -> Option<(TcpStream, Option<u16>)> {
    let addr: std::net::SocketAddr = format!("127.0.0.1:{LOCAL_TARGET_PORT}").parse().ok()?;
    if client_ip.is_empty() {
        return match tokio::time::timeout(Duration::from_secs(10), TcpStream::connect(addr)).await {
            Ok(Ok(t)) => Some((t, None)),
            _ => None,
        };
    }
    let sock = tokio::net::TcpSocket::new_v4().ok()?;
    if sock.bind("127.0.0.1:0".parse().ok()?).is_err() {
        return None;
    }
    let tag = sock.local_addr().ok()?.port();
    crate::edge::register_peer(tag, client_ip);
    match tokio::time::timeout(Duration::from_secs(10), sock.connect(addr)).await {
        Ok(Ok(t)) => Some((t, Some(tag))),
        _ => {
            crate::edge::unregister_peer(tag);
            None
        }
    }
}

fn reset_frame(id: u32) -> Vec<u8> {
    build_frame(RESET, id, &[])
}

async fn stream_task(
    id: u32,
    mut inbound: mpsc::Receiver<Vec<u8>>,
    frames: mpsc::Sender<Vec<u8>>,
    _guard: StreamGuard,
    client_ip: String,
) {
    STREAMS_TOTAL.fetch_add(1, AtomicOrdering::Relaxed);
    // The relay does not get to pick the local destination: every stream is
    // pinned to the embedded TLS edge on loopback, whatever the OPEN frame says.
    let (tcp, tag) = match dial_local_edge(&client_ip).await {
        Some(v) => v,
        None => {
            let _ = frames.send(reset_frame(id)).await;
            return;
        }
    };
    let _tag = PeerTagGuard(tag);
    let (mut r, mut w) = tcp.into_split();
    let mut buf = vec![0u8; 16 * 1024];
    let mut inbound_closed = false;
    loop {
        tokio::select! {
            inp = inbound.recv(), if !inbound_closed => {
                match inp {
                    Some(data) => {
                        BYTES_UP.fetch_add(data.len() as u64, AtomicOrdering::Relaxed);
                        if w.write_all(&data).await.is_err() {
                            let _ = frames.send(reset_frame(id)).await;
                            break;
                        }
                    }
                    None => {
                        inbound_closed = true;
                        let _ = w.shutdown().await;
                    }
                }
            }
            res = r.read(&mut buf) => {
                match res {
                    Ok(0) => {
                        let _ = frames.send(build_frame(EOF, id, &[])).await;
                        break;
                    }
                    Ok(n) => {
                        BYTES_DOWN.fetch_add(n as u64, AtomicOrdering::Relaxed);
                        if frames.send(build_frame(DATA, id, &buf[..n])).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = frames.send(reset_frame(id)).await;
                        break;
                    }
                }
            }
        }
    }
}

/// Read the next handshake line with a bounded length and a timeout.
async fn handshake_line<R: AsyncBufRead + Unpin>(
    rd: &mut R,
    max: usize,
    what: &str,
) -> Result<String, String> {
    match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_line_limited(rd, max)).await {
        Ok(Ok(line)) => Ok(line),
        Ok(Err(e)) => Err(e),
        Err(_) => Err(format!("{what} timed out")),
    }
}

async fn connect_and_serve(
    cfg: &RelayConfig,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> (bool, Result<(), String>) {
    let pin = match parse_pin_sha256(&cfg.pin_sha256) {
        Ok(p) => p,
        Err(e) => return (false, Err(e)),
    };
    let connector = match build_tls_connector(pin) {
        Ok(c) => c,
        Err(e) => return (false, Err(e)),
    };
    set_status(false, format!("connecting to {}:{} …", cfg.host, cfg.port));
    let tcp = match tokio::time::timeout(
        CONNECT_TIMEOUT,
        TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => return (false, Err(format!("connect failed: {e}"))),
        Err(_) => return (false, Err("connection timed out".into())),
    };
    let _ = tcp.set_nodelay(true);
    let server_name = match ServerName::try_from("beacon-relay") {
        Ok(n) => n,
        Err(_) => return (false, Err("invalid TLS server name".into())),
    };
    // The pinned-certificate check happens inside the TLS handshake, before
    // a single byte of our token or traffic is sent.
    let tls = match tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return (false, Err(format!("relay TLS handshake failed: {e}"))),
        Err(_) => return (false, Err("relay TLS handshake timed out".into())),
    };
    let (rh, mut wr) = tokio::io::split(tls);
    let mut br = BufReader::with_capacity(16 * 1024, rh);

    let line = match handshake_line(&mut br, MAX_HANDSHAKE_LINE, "relay challenge").await {
        Ok(l) => l,
        Err(e) => return (false, Err(e)),
    };
    let nonce = match line.trim_end().strip_prefix("NONCE ") {
        Some(n) => n.to_string(),
        None => {
            return (
                false,
                Err(format!("unexpected relay challenge: {}", line.trim())),
            )
        }
    };
    if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
        return (false, Err("relay sent a malformed challenge nonce".into()));
    }
    let mac = hex_encode(&hmac_sha256(cfg.token.as_bytes(), nonce.as_bytes()));
    if let Err(e) = wr.write_all(format!("AUTH {mac}\n").as_bytes()).await {
        return (false, Err(format!("auth send failed: {e}")));
    }
    let line = match handshake_line(&mut br, MAX_HANDSHAKE_LINE, "relay auth response").await {
        Ok(l) => l,
        Err(e) => return (false, Err(e)),
    };
    if line.trim_end() != "OK" {
        return (
            false,
            Err(format!(
                "relay rejected the tunnel (server said: {})",
                line.trim()
            )),
        );
    }
    let mut rd = br;
    let frame = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame(&mut rd)).await {
        Ok(Ok(f)) => f,
        Ok(Err(e)) => return (false, Err(e)),
        Err(_) => return (false, Err("relay handshake timed out".into())),
    };
    let (kind, _, payload) = frame;
    if kind != AUTH_OK {
        return (
            false,
            Err(format!(
                "relay rejected the tunnel (server said: {})",
                String::from_utf8_lossy(&payload).trim()
            )),
        );
    }
    set_status(true, format!("connected to {}:{} (TLS pinned)", cfg.host, cfg.port));

    let (frame_tx, mut frame_rx) = mpsc::channel::<Vec<u8>>(256);
    let writer = tokio::spawn(async move {
        while let Some(f) = frame_rx.recv().await {
            if wr.write_all(&f).await.is_err() || wr.flush().await.is_err() {
                break;
            }
        }
    });

    let active = Arc::new(AtomicUsize::new(0));
    let mut streams: HashMap<u32, StreamEntry> = HashMap::new();
    let result: Result<(), String> = loop {
        tokio::select! {
            _ = stop.changed() => {
                break Ok(());
            }
            fr = tokio::time::timeout(TUNNEL_IDLE_TIMEOUT, read_frame(&mut rd)) => {
                let fr = match fr {
                    Ok(inner) => inner,
                    Err(_) => break Err("tunnel idle timeout".to_string()),
                };
                match fr {
                    Ok((kind, id, payload)) => match kind {
                        OPEN => {
                            let at_cap = streams.len() >= MAX_STREAMS
                                || active.load(AtomicOrdering::SeqCst) >= MAX_STREAMS;
                            if at_cap || streams.contains_key(&id) {
                                // Refuse politely; never replace an existing stream.
                                if frame_tx.try_send(reset_frame(id)).is_err() {
                                    break Err("tunnel writer congested".to_string());
                                }
                            } else {
                                let (tx, rx) = mpsc::channel::<Vec<u8>>(STREAM_QUEUE_FRAMES);
                                active.fetch_add(1, AtomicOrdering::SeqCst);
                                STREAMS_ACTIVE.fetch_add(1, AtomicOrdering::SeqCst);
                                let guard = StreamGuard(active.clone());
                                let frames = frame_tx.clone();
                                let client_ip = open_peer_ip(&payload);
                                let handle = tokio::spawn(stream_task(id, rx, frames, guard, client_ip));
                                streams.insert(id, StreamEntry { tx, handle });
                            }
                        }
                        DATA => {
                            if let Some(e) = streams.get(&id) {
                                match e.tx.try_send(payload) {
                                    Ok(()) => {}
                                    Err(mpsc::error::TrySendError::Full(_))
                                    | Err(mpsc::error::TrySendError::Closed(_)) => {
                                        // Slow local backend or flood: drop the stream.
                                        if let Some(e) = streams.remove(&id) {
                                            e.handle.abort();
                                        }
                                        if frame_tx.try_send(reset_frame(id)).is_err() {
                                            break Err("tunnel writer congested".to_string());
                                        }
                                    }
                                }
                            }
                        }
                        EOF => {
                            if let Some(e) = streams.remove(&id) {
                                // Half-close: let the response side drain; the task
                                // ends by itself (the StreamGuard keeps counting it).
                                drop(e.tx);
                            }
                        }
                        RESET => {
                            if let Some(e) = streams.remove(&id) {
                                drop(e.tx);
                                e.handle.abort();
                            }
                        }
                        AUTH_OK => {}
                        other => {
                            break Err(format!("unexpected tunnel frame type {other}"));
                        }
                    },
                    Err(e) => break Err(e),
                }
            }
        }
    };
    writer.abort();
    for (_, e) in streams {
        e.handle.abort();
    }
    set_status(false, "disconnected");
    (true, result)
}

#[derive(Clone)]
struct Handle {
    stop: Arc<tokio::sync::watch::Sender<bool>>,
}

static HANDLE: OnceLock<Mutex<Option<Handle>>> = OnceLock::new();

fn handle_slot() -> &'static Mutex<Option<Handle>> {
    HANDLE.get_or_init(|| Mutex::new(None))
}

/// Start the outbound relay tunnel (reconnects automatically).
pub fn start(cfg: &RelayConfig) -> Result<String, String> {
    stop();
    reset_counters();
    if cfg.host.trim().is_empty() {
        return Err("relay host is empty".into());
    }
    if cfg.token.trim().is_empty() {
        return Err("relay token is empty".into());
    }
    if cfg.token.trim().len() < 24 {
        return Err(
            "relay token is too short (use at least 24 characters, e.g. openssl rand -hex 24)"
                .into(),
        );
    }
    let pin = parse_pin_sha256(&cfg.pin_sha256)
        .map_err(|e| format!("relay certificate pin is not configured correctly: {e}"))?;
    let cfg = cfg.clone();
    let summary = format!(
        "Relay tunnel starting → {}:{} (TLS pinned {}, auto-reconnect)",
        cfg.host,
        cfg.port,
        hex_encode(&pin[..4])
    );
    let (tx, rx) = tokio::sync::watch::channel(false);
    let stop_rx = rx.clone();
    std::thread::Builder::new()
        .name("beacon-relay".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    set_status(false, format!("runtime error: {e}"));
                    return;
                }
            };
            rt.block_on(async move {
                let mut stop = stop_rx;
                let mut backoff = 2u64;
                loop {
                    if *stop.borrow() {
                        break;
                    }
                    let (handshake_ok, attempt) = connect_and_serve(&cfg, stop.clone()).await;
                    if let Err(e) = attempt {
                        note_error(&e);
                        set_status(false, e);
                    }
                    if *stop.borrow() {
                        break;
                    }
                    if handshake_ok {
                        // A completed handshake means the path works: reset backoff.
                        backoff = 2;
                    }
                    tokio::select! {
                        _ = stop.changed() => break,
                        _ = tokio::time::sleep(Duration::from_secs(backoff)) => {}
                    }
                    backoff = (backoff * 2).min(30);
                }
            });
        })
        .map_err(|e| format!("cannot start relay thread: {e}"))?;
    *handle_slot().lock().unwrap() = Some(Handle { stop: Arc::new(tx) });
    *running_slot().lock().unwrap() = true;
    Ok(summary)
}

/// Stop the relay tunnel if running.
pub fn stop() {
    let taken = handle_slot().lock().unwrap().take();
    if let Some(h) = taken {
        let _ = h.stop.send(true);
    }
    *running_slot().lock().unwrap() = false;
    set_status(false, "stopped");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_payload_peer_ip_parsing() {
        let mk = |ip: &str| {
            let mut v = vec![0x01, 0xbb]; // port 443, ignored
            v.extend_from_slice(ip.as_bytes());
            v
        };
        assert_eq!(open_peer_ip(&mk("203.0.113.7")), "203.0.113.7");
        assert_eq!(open_peer_ip(&mk("2001:db8::1")), "2001:db8::1");
        // Old relay (port only) and junk names yield no peer.
        assert_eq!(open_peer_ip(&[0x01, 0xbb]), "");
        assert_eq!(open_peer_ip(&mk("unknown")), "");
        assert_eq!(open_peer_ip(&mk("1.2.3.4; rm -rf /")), "");
    }

    #[test]
    fn pin_parsing_accepts_formats_and_rejects_garbage() {
        let hex = "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";
        let p = parse_pin_sha256(hex).unwrap();
        assert_eq!(p[0], 0x00);
        let colon = "00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF";
        assert_eq!(parse_pin_sha256(colon).unwrap(), p);
        assert!(parse_pin_sha256("").is_err());
        assert!(parse_pin_sha256("zz").is_err());
        assert!(parse_pin_sha256("00112233").is_err());
    }

    #[tokio::test]
    async fn read_line_limited_enforces_bound() {
        let mut ok = BufReader::new(std::io::Cursor::new(b"hello\n".to_vec()));
        assert_eq!(read_line_limited(&mut ok, 16).await.unwrap(), "hello\n");
        let mut long = BufReader::new(std::io::Cursor::new(vec![b'a'; 100]));
        assert!(read_line_limited(&mut long, 16).await.is_err());
        let mut eof = BufReader::new(std::io::Cursor::new(Vec::new()));
        assert!(read_line_limited(&mut eof, 16).await.is_err());
    }

    #[test]
    fn hmac_known_vector() {
        // RFC 4231 test case 2
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }
}
