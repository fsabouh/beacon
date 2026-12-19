//! Win32 helpers used by the egui UI: shell open, native pickers, dark title
//! bar, app icon and the tray icon (which runs its own message loop on a
//! dedicated thread and forwards commands through an mpsc channel).

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub type Hwnd = HWND;

/// Enable immersive dark mode for a window (Win10 20H1+; falls back to the
/// older attribute number on pre-20H1 builds).
pub fn enable_dark_mode(hwnd: Hwnd) {
    unsafe {
        let mut yes: i32 = 1;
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
        let ctx = (-4isize) as *mut c_void;
        if SetProcessDpiAwarenessContext(ctx) == 0 {
            SetProcessDPIAware();
        }
    }
}

// ---------------------------------------------------------------- tray

#[derive(Clone, Copy, Debug)]
pub enum TrayCmd {
    Show,
    BasaltUi,
    SearxUi,
    ToggleAutostart,
    ToggleMinimize,
    Exit,
}

const TRAY_ID: u32 = 1001;
const TRAY_CALLBACK: u32 = WM_APP + 1;

struct TrayCtx {
    tx: Sender<TrayCmd>,
    ctx: eframe::egui::Context,
}

impl TrayCtx {
    fn send(&self, cmd: TrayCmd) {
        let _ = self.tx.send(cmd);
        self.ctx.request_repaint();
    }
}

fn tray_ctx(hwnd: Hwnd) -> Option<&'static TrayCtx> {
    unsafe {
        let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayCtx;
        if p.is_null() {
            None
        } else {
            Some(&*p)
        }
    }
}

unsafe fn show_tray_menu(hwnd: Hwnd, tc: &TrayCtx) {
    use crate::core::{autostart_enabled, load_app_settings, Layout};
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let minimize = load_app_settings(&Layout::new()).start_minimized;
    let items: [(u32, &str, bool); 6] = [
        (1, "Show Beacon", false),
        (2, "Open Basalt UI", false),
        (3, "Open SearXNG UI", false),
        (4, "Launch Beacon at Windows startup", autostart_enabled()),
        (5, "Start minimized to tray", minimize),
        (6, "Exit Beacon (stops services)", false),
    ];
    for (i, (id, label, checked)) in items.iter().enumerate() {
        if i == 3 || i == 5 {
            AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
        }
        let t = beacon_ui::ws(label);
        let mut flags = MF_STRING;
        if *checked {
            flags |= MF_CHECKED;
        }
        AppendMenuW(menu, flags, *id as usize, t.as_ptr());
    }
    let mut pt: POINT = std::mem::zeroed();
    let _ = GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    DestroyMenu(menu);
    PostMessageW(hwnd, WM_NULL, 0, 0);
    let mapped = match cmd {
        1 => Some(TrayCmd::Show),
        2 => Some(TrayCmd::BasaltUi),
        3 => Some(TrayCmd::SearxUi),
        4 => Some(TrayCmd::ToggleAutostart),
        5 => Some(TrayCmd::ToggleMinimize),
        6 => Some(TrayCmd::Exit),
        _ => None,
    };
    if let Some(c) = mapped {
        tc.send(c);
    }
}

unsafe fn remove_tray_icon(hwnd: Hwnd) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = TRAY_ID;
    Shell_NotifyIconW(NIM_DELETE, &mut nid);
}

unsafe extern "system" fn tray_proc(hwnd: Hwnd, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        TRAY_CALLBACK => {
            if let Some(tc) = tray_ctx(hwnd) {
                match lparam as u32 {
                    WM_LBUTTONUP | WM_LBUTTONDBLCLK => tc.send(TrayCmd::Show),
                    WM_RBUTTONUP => show_tray_menu(hwnd, tc),
                    _ => {}
                }
            }
            0
        }
        WM_CLOSE => {
            remove_tray_icon(hwnd);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

pub struct TrayHandle {
    hwnd: isize,
}

impl TrayHandle {
    /// Ask the tray thread to remove the icon and exit its message loop.
    pub fn shutdown(&self) {
        unsafe {
            PostMessageW(self.hwnd as Hwnd, WM_CLOSE, 0, 0);
        }
    }
}

/// Spawn the tray icon thread. Returns the command receiver and (on success)
/// a handle used to shut the tray down on exit.
pub fn spawn_tray(tooltip: &str, ctx: eframe::egui::Context) -> (Receiver<TrayCmd>, Option<TrayHandle>) {
    let (tx, rx) = mpsc::channel();
    let (ready_tx, ready_rx) = mpsc::channel::<isize>();
    let tip = tooltip.to_string();
    std::thread::spawn(move || unsafe {
        let class_name = beacon_ui::ws("BeaconTrayMsg");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpszClassName: class_name.as_ptr(),
            lpfnWndProc: Some(tray_proc),
            hInstance: GetModuleHandleW(std::ptr::null()),
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            beacon_ui::ws("BeaconTray").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            std::ptr::null_mut(),
            GetModuleHandleW(std::ptr::null()),
            std::ptr::null(),
        );
        if hwnd.is_null() {
            let _ = ready_tx.send(0);
            return;
        }
        let tc = Box::into_raw(Box::new(TrayCtx { tx, ctx }));
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, tc as isize);

        let icon = app_icon();
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_ID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = TRAY_CALLBACK;
        nid.hIcon = icon;
        let wtip = beacon_ui::ws(&tip);
        let n = wtip.len().min(nid.szTip.len() - 1);
        nid.szTip[..n].copy_from_slice(&wtip[..n]);

        if Shell_NotifyIconW(NIM_ADD, &mut nid) == 0 {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            drop(Box::from_raw(tc));
            DestroyWindow(hwnd);
            let _ = ready_tx.send(0);
            return;
        }
        let _ = ready_tx.send(hwnd as isize);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        remove_tray_icon(hwnd);
        drop(Box::from_raw(tc));
    });
    let hwnd_i = ready_rx.recv().unwrap_or(0);
    if hwnd_i == 0 {
        (rx, None)
    } else {
        (rx, Some(TrayHandle { hwnd: hwnd_i }))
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

pub fn open_folder(path: &Path) {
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
        let mut buf: Vec<u16> = vec![0u16; 1024];
        let t = beacon_ui::ws(title);
        let f = beacon_ui::ws(filter);
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = hwnd;
        ofn.hInstance = GetModuleHandleW(std::ptr::null());
        ofn.lpstrTitle = t.as_ptr();
        ofn.lpstrFilter = f.as_ptr();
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

// ---------------------------------------------------------------- app icon

static APP_ICON: AtomicUsize = AtomicUsize::new(0);

/// Decode the largest image in `assets/beacon.ico` into egui `IconData` so
/// eframe sets the same icon for the window/taskbar that the tray uses
/// (without this eframe overwrites the window icon with its bundled egui logo).
pub fn app_icon_data() -> eframe::egui::IconData {
    static ICO_BYTES: &[u8] = include_bytes!("../../../assets/beacon.ico");
    const FALLBACK: [u8; 16] = [0; 16];
    let mut best: Option<(usize, usize, usize)> = None; // (width, off, size)
    if ICO_BYTES.len() > 6 {
        let count = u16::from_le_bytes([ICO_BYTES[4], ICO_BYTES[5]]) as usize;
        for i in 0..count {
            let e = 6 + i * 16;
            if e + 16 > ICO_BYTES.len() {
                break;
            }
            let w = if ICO_BYTES[e] == 0 { 256 } else { ICO_BYTES[e] as usize };
            let size = u32::from_le_bytes([
                ICO_BYTES[e + 8],
                ICO_BYTES[e + 9],
                ICO_BYTES[e + 10],
                ICO_BYTES[e + 11],
            ]) as usize;
            let off = u32::from_le_bytes([
                ICO_BYTES[e + 12],
                ICO_BYTES[e + 13],
                ICO_BYTES[e + 14],
                ICO_BYTES[e + 15],
            ]) as usize;
            if off + size > ICO_BYTES.len() || size < 40 {
                continue;
            }
            // Only uncompressed 32bpp BMP entries (skip PNG-in-ICO).
            if ICO_BYTES[off..off + 4] == *b"\x89PNG" {
                continue;
            }
            let bpp = u16::from_le_bytes([ICO_BYTES[off + 14], ICO_BYTES[off + 15]]);
            if bpp != 32 {
                continue;
            }
            if best.map_or(true, |(bw, _, _)| w > bw) {
                best = Some((w, off, size));
            }
        }
    }
    if let Some((w, off, _size)) = best {
        let d = &ICO_BYTES[off..];
        let hdr = u32::from_le_bytes([d[0], d[1], d[2], d[3]]) as usize;
        let wi = i32::from_le_bytes([d[4], d[5], d[6], d[7]]).unsigned_abs() as usize;
        let hi_total = i32::from_le_bytes([d[8], d[9], d[10], d[11]]).unsigned_abs() as usize;
        let hi = hi_total / 2;
        if wi > 0 && hi > 0 && hdr + wi * hi * 4 <= d.len() {
            let mut rgba = vec![0u8; wi * hi * 4];
            for y in 0..hi {
                // BMP rows are stored bottom-up.
                let src = hdr + (hi - 1 - y) * wi * 4;
                for x in 0..wi {
                    let p = src + x * 4;
                    let q = (y * wi + x) * 4;
                    rgba[q] = d[p + 2];
                    rgba[q + 1] = d[p + 1];
                    rgba[q + 2] = d[p];
                    rgba[q + 3] = d[p + 3];
                }
            }
            return eframe::egui::IconData {
                rgba,
                width: wi as u32,
                height: hi as u32,
            };
        }
    }
    eframe::egui::IconData {
        rgba: FALLBACK.to_vec(),
        width: 2,
        height: 2,
    }
}

pub fn app_icon() -> HICON {
    let cached = APP_ICON.load(Ordering::Relaxed);
    if cached != 0 {
        return cached as HICON;
    }
    unsafe {
        let mut h = LoadIconW(GetModuleHandleW(std::ptr::null()), 1 as *const u16);
        if h.is_null() {
            static ICO_BYTES: &[u8] = include_bytes!("../../../assets/beacon.ico");
            if ICO_BYTES.len() > 22 {
                let count = u16::from_le_bytes([ICO_BYTES[4], ICO_BYTES[5]]) as usize;
                let mut best: Option<(usize, usize)> = None;
                for i in 0..count {
                    let e = 6 + i * 16;
                    if e + 16 > ICO_BYTES.len() {
                        break;
                    }
                    let w = ICO_BYTES[e];
                    let size = u32::from_le_bytes([
                        ICO_BYTES[e + 8],
                        ICO_BYTES[e + 9],
                        ICO_BYTES[e + 10],
                        ICO_BYTES[e + 11],
                    ]) as usize;
                    let off = u32::from_le_bytes([
                        ICO_BYTES[e + 12],
                        ICO_BYTES[e + 13],
                        ICO_BYTES[e + 14],
                        ICO_BYTES[e + 15],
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
                            ICO_BYTES[off..].as_ptr(),
                            size as u32,
                            1,
                            0x0003_0000,
                            0,
                            0,
                            0,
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
