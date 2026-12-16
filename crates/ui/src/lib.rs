//! beacon_ui — small shared helpers for native Win32 apps (no heavy deps).

/// UTF-16 null-terminated string helper: `ws("abc").as_ptr() as PCWSTR`.
pub fn ws(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Theme (dark).
pub mod theme {
    pub const BG: u32 = 0x00121212; // window background (BGR: 0x121212)
    pub const PANEL: u32 = 0x001A1A1A;
    pub const CARD: u32 = 0x0022252A;
    pub const CARD_BORDER: u32 = 0x003A3F47;
    pub const TEXT: u32 = 0x00E8E8E8;
    pub const TEXT_DIM: u32 = 0x009AA0A6;
    pub const ACCENT: u32 = 0x00D98C2B; // amber (BGR of #2B8CD9)
    pub const GREEN: u32 = 0x0041C95E;
    pub const RED: u32 = 0x004D5EDB;
    pub const YELLOW: u32 = 0x003BD3F0;
    pub const BLUE: u32 = 0x00E08A2B;
    pub const HOVER: u32 = 0x002E3238;

    // input fields, buttons, selection tints
    pub const INPUT_BG: u32 = 0x001C1D20;
    pub const FIELD_BORDER: u32 = 0x003A3F47;
    pub const ACCENT_SOFT: u32 = 0x001F2B3A;
    pub const ACCENT_HOVER: u32 = 0x00E39A3C;
    pub const ACCENT_PRESSED: u32 = 0x00B87A2A;
    // Text drawn on top of ACCENT (blue) fills: near-white reads cleanly and
    // avoids the dark-on-blue antialias halo that looked like a shadow.
    pub const ACCENT_TEXT: u32 = 0x00F2F6FA;
    pub const BTN_BG: u32 = 0x002A2D33;
    pub const BTN_HOVER: u32 = 0x00323840;
    pub const BTN_PRESSED: u32 = 0x00212529;
    pub const BTN_BORDER: u32 = 0x00444B55;
    pub const ROW_ALT: u32 = 0x0025282D;
    pub const SCROLL_THUMB: u32 = 0x00525A64;
}

/// Format bytes as a human string ("1.4 GiB").
pub fn fmt_bytes(n: u64) -> String {
    let f = n as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.1} GiB", f / (1024.0 * 1024.0 * 1024.0))
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.0} MiB", f / (1024.0 * 1024.0))
    } else if f >= 1024.0 {
        format!("{:.0} KiB", f / 1024.0)
    } else {
        format!("{n} B")
    }
}

pub fn fmt_gib(v: f64) -> String {
    format!("{v:.1} GiB")
}

pub fn fmt_speed(bytes_per_sec: f64) -> String {
    format!("{}/s", fmt_bytes(bytes_per_sec.max(0.0) as u64))
}

pub fn fmt_eta(secs: f64) -> String {
    if secs < 0.0 || secs.is_infinite() {
        return "--:--".into();
    }
    let s = secs as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// "12,345" style number formatting.
pub fn fmt_num(n: i64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(*b as char);
    }
    out
}