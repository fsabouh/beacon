//! Win32 helpers: dark mode, DPI, message boxes, tray icon, misc.

use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub type Hwnd = windows_sys::Win32::Foundation::HWND;

/// Enable immersive dark mode for a window (Win10 20H1+; falls back to the
/// older attribute number on pre-20H1 builds).
pub fn enable_dark_mode(hwnd: Hwnd) {
    unsafe {
        let mut yes: i32 = 1;
        // DWMWA_USE_IMMERSIVE_DARK_MODE = 20 (19 on 1809/19H1)
        if DwmSetWindowAttribute(hwnd, 20, &mut yes as *mut _ as *mut c_void, 4) != 0 {
            DwmSetWindowAttribute(hwnd, 19, &mut yes as *mut _ as *mut c_void, 4);
        }
    }
}

/// Per-monitor v2 DPI awareness.
pub fn set_dpi_awareness() {
    unsafe {
        #[link(name = "user32")]
        extern "system" {
            fn SetProcessDpiAwarenessContext(value: *mut c_void) -> i32;
        }
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4
        let ctx = (-4isize) as *mut c_void;
        if SetProcessDpiAwarenessContext(ctx) == 0 {
            SetProcessDPIAware();
        }
    }
}

pub fn msg_box(hwnd: Hwnd, text: &str, title: &str, flags: u32) -> i32 {
    unsafe {
        let t = beacon_ui::ws(text);
        let c = beacon_ui::ws(title);
        MessageBoxW(hwnd, t.as_ptr(), c.as_ptr(), flags)
    }
}

pub fn msg_info(hwnd: Hwnd, text: &str, title: &str) {
    msg_box(hwnd, text, title, MB_OK | MB_ICONINFORMATION);
}

pub fn msg_error(hwnd: Hwnd, text: &str) {
    msg_box(hwnd, text, "Beacon", MB_OK | MB_ICONERROR);
}

pub fn msg_warn(hwnd: Hwnd, text: &str) {
    msg_box(hwnd, text, "Beacon", MB_OK | MB_ICONWARNING);
}

/// Yes/No question; true = yes.
pub fn msg_confirm(hwnd: Hwnd, text: &str, title: &str) -> bool {
    msg_box(hwnd, text, title, MB_YESNO | MB_ICONQUESTION | MB_DEFBUTTON2) == IDYES
}

// ---------------------------------------------------------------- tray

pub const TRAY_CALLBACK: u32 = WM_APP + 1;

/// Posted to the main window when a tray menu item is chosen.
pub const TRAY_CMD: u32 = WM_APP + 51;
pub const TRAY_SHOW: u32 = 1;
pub const TRAY_BASALT_UI: u32 = 2;
pub const TRAY_SEARX_UI: u32 = 3;
pub const TRAY_AUTOSTART: u32 = 4;
pub const TRAY_MINIMIZE: u32 = 5;
pub const TRAY_EXIT: u32 = 6;

pub struct TrayIcon {
    pub hwnd: Hwnd,
    pub id: u32,
}

unsafe extern "system" fn tray_proc(hwnd: Hwnd, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if msg == TRAY_CALLBACK {
        let main = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as Hwnd;
        match lparam as u32 {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => {
                if !main.is_null() {
                    ShowWindow(main, SW_RESTORE);
                    SetForegroundWindow(main);
                }
            }
            WM_RBUTTONUP => {
                show_tray_menu(hwnd, main);
            }
            _ => {}
        }
    }
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

unsafe fn show_tray_menu(tray_hwnd: Hwnd, main: Hwnd) {
    use crate::core::{autostart_enabled, load_app_settings, Layout};
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let minimize = load_app_settings(&Layout::new()).start_minimized;
    let items: [(u32, &str, bool); 6] = [
        (TRAY_SHOW, "Show Beacon", false),
        (TRAY_BASALT_UI, "Open Basalt UI", false),
        (TRAY_SEARX_UI, "Open SearXNG", false),
        (TRAY_AUTOSTART, "Start at login", autostart_enabled()),
        (TRAY_MINIMIZE, "Start minimized", minimize),
        (TRAY_EXIT, "Exit", false),
    ];
    for (i, (id, label, checked)) in items.iter().enumerate() {
        if i == 3 || i == 5 {
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        }
        let t = beacon_ui::ws(label);
        let mut flags = MF_STRING;
        if *checked {
            flags |= MF_CHECKED;
        }
        let _ = AppendMenuW(menu, flags, *id as usize, t.as_ptr());
    }
    let mut pt: POINT = std::mem::zeroed();
    let _ = GetCursorPos(&mut pt);
    if !main.is_null() {
        SetForegroundWindow(main);
    }
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x, pt.y, 0,
        if !main.is_null() { main } else { tray_hwnd },
        std::ptr::null(),
    );
    DestroyMenu(menu);
    if cmd != 0 && !main.is_null() {
        PostMessageW(main, TRAY_CMD, cmd as usize, 0);
    }
}

impl TrayIcon {
    /// Create a message-only window + tray icon. Returns None on failure.
    pub fn new(main_hwnd: Hwnd, tooltip: &str) -> Option<TrayIcon> {
        unsafe {
            use windows_sys::Win32::UI::Shell::*;

            let class_name = beacon_ui::ws("BeaconTrayMsg");
            let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpszClassName: class_name.as_ptr(),
                lpfnWndProc: Some(tray_proc),
                hInstance: GetModuleHandleW(std::ptr::null()),
                ..std::mem::zeroed()
            };
            let class_atom = RegisterClassExW(&wc);
            if class_atom == 0 {
                return None;
            }
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                beacon_ui::ws("BeaconTray").as_ptr(),
                0,
                0, 0, 0, 0,
                HWND_MESSAGE,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            );
            if hwnd.is_null() {
                return None;
            }
            // remember the main window so tray_proc can react to clicks
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, main_hwnd as isize);

            let icon = app_icon();
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1001;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = TRAY_CALLBACK;
            nid.hIcon = icon;
            let tip = beacon_ui::ws(tooltip);
            let n = tip.len().min(nid.szTip.len() - 1);
            nid.szTip[..n].copy_from_slice(&tip[..n]);

            if Shell_NotifyIconW(NIM_ADD, &mut nid) == 0 {
                DestroyWindow(hwnd);
                return None;
            }
            Some(TrayIcon { hwnd, id: 1001 })
        }
    }

    pub fn remove(&self) {
        unsafe {
            use windows_sys::Win32::UI::Shell::*;
            let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
            nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = self.hwnd;
            nid.uID = self.id;
            Shell_NotifyIconW(NIM_DELETE, &mut nid);
            DestroyWindow(self.hwnd);
        }
    }
}

// ---------------------------------------------------------------- app icon / font caches

static APP_ICON: AtomicUsize = AtomicUsize::new(0);
static FONT_CACHE: AtomicUsize = AtomicUsize::new(0);

/// Load the embedded application icon (resource ID 1), cached.
pub fn app_icon() -> HICON {
    let cached = APP_ICON.load(Ordering::Relaxed);
    if cached != 0 {
        return cached as HICON;
    }
    unsafe {
        // MAKEINTRESOURCE(1)
        let mut h = LoadIconW(GetModuleHandleW(std::ptr::null()), 1 as *const u16);
        if h.is_null() {
            // No embedded resource (e.g. windres unavailable): build one from
            // the shipped .ico file at runtime.
            static ICO_BYTES: &[u8] = include_bytes!("../../../assets/beacon.ico");
            if ICO_BYTES.len() > 22 {
                let count = u16::from_le_bytes([ICO_BYTES[4], ICO_BYTES[5]]) as usize;
                // pick the 32x32 (or first) entry
                let mut best: Option<(usize, usize)> = None;
                for i in 0..count {
                    let e = 6 + i * 16;
                    if e + 16 > ICO_BYTES.len() {
                        break;
                    }
                    let w = ICO_BYTES[e];
                    let size = u32::from_le_bytes([
                        ICO_BYTES[e + 8], ICO_BYTES[e + 9], ICO_BYTES[e + 10], ICO_BYTES[e + 11],
                    ]) as usize;
                    let off = u32::from_le_bytes([
                        ICO_BYTES[e + 12], ICO_BYTES[e + 13], ICO_BYTES[e + 14], ICO_BYTES[e + 15],
                    ]) as usize;
                    let eff_w = if w == 0 { 256 } else { w as usize };
                    if eff_w == 32 || best.is_none() {
                        best = Some((off, size));
                    }
                    if eff_w == 32 {
                        break;
                    }
                }
                if let Some((off, size)) = best {
                    if off + size <= ICO_BYTES.len() {
                        h = CreateIconFromResourceEx(
                            &ICO_BYTES[off],
                            size as u32,
                            1,
                            0x0003_0000,
                            0, 0, 0,
                        );
                    }
                }
            }
        }
        if !h.is_null() {
            APP_ICON.store(h as usize, Ordering::Relaxed);
        }
        h
    }
}

pub fn ui_font(size: i32) -> HFONT {
    let cached = FONT_CACHE.load(Ordering::Relaxed);
    if cached != 0 {
        return cached as HFONT;
    }
    unsafe {
        let name = beacon_ui::ws("Segoe UI Variable Text");
        let mut h = CreateFontW(
            -size, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, DEFAULT_CHARSET as u32,
            OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32,
            VARIABLE_PITCH as u32, name.as_ptr(),
        );
        if h.is_null() {
            let name2 = beacon_ui::ws("Segoe UI");
            h = CreateFontW(
                -size, 0, 0, 0, FW_NORMAL as i32, 0, 0, 0, DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32, CLEARTYPE_QUALITY as u32,
                VARIABLE_PITCH as u32, name2.as_ptr(),
            );
        }
        if !h.is_null() {
            FONT_CACHE.store(h as usize, Ordering::Relaxed);
        }
        h
    }
}

pub fn set_font(hwnd: Hwnd, size: i32) {
    unsafe {
        let f = ui_font(size);
        if !f.is_null() {
            SendMessageW(hwnd, WM_SETFONT, f as usize, 1);
        }
    }
}

// ---------------------------------------------------------------- shell helpers

pub fn open_url(url: &str) {
    unsafe {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let u = beacon_ui::ws(url);
        ShellExecuteW(
            std::ptr::null_mut(),
            beacon_ui::ws("open").as_ptr(),
            u.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

pub fn open_folder(path: &std::path::Path) {
    let s = path.to_string_lossy().into_owned();
    unsafe {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        let arg = beacon_ui::ws(&s);
        ShellExecuteW(
            std::ptr::null_mut(),
            beacon_ui::ws("open").as_ptr(),
            arg.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

/// Folder picker dialog; returns the chosen folder path or None.
pub fn pick_folder(hwnd: Hwnd, title: &str) -> Option<String> {
    unsafe {
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::Shell::*;
        let t = beacon_ui::ws(title);
        let mut bi: BROWSEINFOW = std::mem::zeroed();
        bi.hwndOwner = hwnd;
        bi.lpszTitle = t.as_ptr();
        bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE | BIF_EDITBOX;
        let pidl = SHBrowseForFolderW(&mut bi);
        if pidl.is_null() {
            return None;
        }
        let mut buf = [0u16; 520];
        let ok = SHGetPathFromIDListW(pidl, buf.as_mut_ptr()) != 0;
        CoTaskMemFree(pidl as *mut _);
        if ok {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        } else {
            None
        }
    }
}

/// File open dialog; returns the chosen path or None.
pub fn open_file_dialog(hwnd: Hwnd, title: &str, filter: &str) -> Option<String> {
    unsafe {
        use windows_sys::Win32::UI::Controls::Dialogs::*;
        let mut buf: Vec<u16> = vec![0u16; 1024];
        let t = beacon_ui::ws(title);
        let f = beacon_ui::ws(filter);
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = hwnd;
        ofn.hInstance = GetModuleHandleW(std::ptr::null());
        ofn.lpstrTitle = t.as_ptr() as *mut u16;
        ofn.lpstrFilter = f.as_ptr() as *mut u16;
        ofn.lpstrFile = buf.as_mut_ptr();
        ofn.nMaxFile = buf.len() as u32;
        ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_EXPLORER;
        if GetOpenFileNameW(&mut ofn) != 0 {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..end]))
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------- GDI helpers

pub fn fill_rect(hdc: HDC, x: i32, y: i32, w: i32, h: i32, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let rect = RECT { left: x, top: y, right: x + w, bottom: y + h };
        FillRect(hdc, &rect, brush);
        DeleteObject(brush as *mut c_void);
    }
}

pub fn round_rect(hdc: HDC, x: i32, y: i32, w: i32, h: i32, radius: i32, fill: u32, border: u32) {
    unsafe {
        let fb = CreateSolidBrush(fill);
        let pb = CreatePen(PS_SOLID, 1, border);
        let old_brush = SelectObject(hdc, fb as *mut c_void);
        let old_pen = SelectObject(hdc, pb as *mut c_void);
        let old_bg = SetBkMode(hdc, TRANSPARENT as i32);
        RoundRect(hdc, x, y, x + w, y + h, radius, radius);
        SetBkMode(hdc, old_bg);
        SelectObject(hdc, old_brush);
        SelectObject(hdc, old_pen);
        DeleteObject(fb as *mut c_void);
        DeleteObject(pb as *mut c_void);
    }
}

pub fn draw_text(hdc: HDC, x: i32, y: i32, w: i32, h: i32, text: &str, color: u32, bold: bool, size: i32) {
    unsafe {
        let t = beacon_ui::ws(text);
        let font = create_temp_font(size, bold);
        let old_font = SelectObject(hdc, font as *mut c_void);
        let old_color = SetTextColor(hdc, color);
        let old_bg = SetBkMode(hdc, TRANSPARENT as i32);
        let mut rect = RECT { left: x, top: y, right: x + w, bottom: y + h };
        DrawTextW(
            hdc,
            t.as_ptr(),
            -1,
            &mut rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        SetBkMode(hdc, old_bg);
        SetTextColor(hdc, old_color);
        SelectObject(hdc, old_font);
        DeleteObject(font as *mut c_void);
    }
}

/// Like draw_text but horizontally centered inside the rect.
pub fn draw_text_c(hdc: HDC, x: i32, y: i32, w: i32, h: i32, text: &str, color: u32, bold: bool, size: i32) {
    unsafe {
        let t = beacon_ui::ws(text);
        let font = create_temp_font(size, bold);
        let old_font = SelectObject(hdc, font as *mut c_void);
        let old_color = SetTextColor(hdc, color);
        let old_bg = SetBkMode(hdc, TRANSPARENT as i32);
        let mut rect = RECT { left: x, top: y, right: x + w, bottom: y + h };
        DrawTextW(
            hdc,
            t.as_ptr(),
            -1,
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        SetBkMode(hdc, old_bg);
        SetTextColor(hdc, old_color);
        SelectObject(hdc, old_font);
        DeleteObject(font as *mut c_void);
    }
}

fn create_temp_font(size: i32, bold: bool) -> HFONT {
    unsafe {
        let name = beacon_ui::ws("Segoe UI");
        CreateFontW(
            -size, 0, 0, 0,
            if bold { FW_BOLD as i32 } else { FW_NORMAL as i32 },
            0, 0, 0, DEFAULT_CHARSET as u32, OUT_DEFAULT_PRECIS as u32, CLIP_DEFAULT_PRECIS as u32,
            CLEARTYPE_QUALITY as u32, VARIABLE_PITCH as u32, name.as_ptr(),
        )
    }
}

pub fn fill_circle(hdc: HDC, cx: i32, cy: i32, r: i32, color: u32) {
    unsafe {
        let brush = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, 1, color);
        let ob = SelectObject(hdc, brush as *mut c_void);
        let op = SelectObject(hdc, pen as *mut c_void);
        Ellipse(hdc, cx - r, cy - r, cx + r, cy + r);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(brush as *mut c_void);
        DeleteObject(pen as *mut c_void);
    }
}