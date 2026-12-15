//! HELM application: native Win32 dark UI. All logic lives in core.rs;
//! this module is purely UI + orchestration.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use beacon_ui::theme;
use beacon_ui::*;

use crate::core::*;
use crate::downloads::{self, Download, DlState};
use crate::github::*;
use crate::searxng::{self, SearxVersion};
use crate::win32::*;

// ---------------------------------------------------------------- message ids

const WM_RESULT: u32 = WM_APP + 50;
const WM_TRAY_CMD: u32 = WM_APP + 51;
const TIMER_STATUS: usize = 1;
const TIMER_LOG: usize = 2;
const TIMER_DL: usize = 3;

const TAB_OVERVIEW: usize = 0;
const TAB_LAUNCH: usize = 1;
const TAB_MODELS: usize = 2;
const TAB_VERSIONS: usize = 3;
const TAB_SEARCH: usize = 4;
const TAB_LOGS: usize = 5;
const TAB_COUNT: usize = 6;

const TAB_NAMES: [&str; 6] = ["Overview", "Launch", "Models", "Engine", "Search", "Logs"];

const LOG_SOURCES: [(&str, fn(&Layout) -> PathBuf); 4] = [
    ("Basalt engine", |l| l.basalt_log()),
    ("SearXNG", |l| l.searxng_log()),
    ("SearXNG errors", |l| l.searxng_err_log()),
    ("Beacon launcher", |l| l.launcher_log()),
];

// control ids
const IDC_OV_AUTOSTART: u32 = 601;
const IDC_OV_MINIMIZE: u32 = 602;
const IDC_OV_DATA: u32 = 603;
const IDC_OV_PRESET_COMBO: u32 = 610;
const IDC_OV_LAUNCH: u32 = 611;

const IDC_LAUNCH_PRESET_LIST: u32 = 201;
const IDC_LAUNCH_SAVE: u32 = 202;
const IDC_LAUNCH_SAVEAS: u32 = 203;
const IDC_LAUNCH_DELETE: u32 = 204;
const IDC_LAUNCH_FROM_CFG: u32 = 205;
const IDC_LAUNCH_PI_SYNC: u32 = 206;
const IDC_LAUNCH_MODEL_COMBO: u32 = 210;
const IDC_LAUNCH_CONTEXT: u32 = 211;
const IDC_LAUNCH_KV_COMBO: u32 = 212;
const IDC_LAUNCH_TEMP: u32 = 213;
const IDC_LAUNCH_TOPP: u32 = 214;
const IDC_LAUNCH_TOPK: u32 = 215;
const IDC_LAUNCH_REASON: u32 = 216;
const IDC_LAUNCH_MAXRUN: u32 = 217;
const IDC_LAUNCH_RAMRES: u32 = 218;
const IDC_LAUNCH_VRAMRES: u32 = 219;
const IDC_LAUNCH_RESBUDGET: u32 = 220;
const IDC_LAUNCH_FITMAX: u32 = 221;
const IDC_LAUNCH_WARNINGS: u32 = 222;
const IDC_LAUNCH_GO: u32 = 223;
const IDC_LAUNCH_PRESET_LABEL: u32 = 251;

const IDC_LIB_ONLYFIT: u32 = 301;
const IDC_LIB_REFRESH: u32 = 302;
const IDC_LIB_DOWNLOAD: u32 = 303;
const IDC_LIB_INSTALL: u32 = 304;
const IDC_LIB_LIST: u32 = 305;
const IDC_LIB_STATUS: u32 = 306;
const IDC_LIB_DETAIL: u32 = 307;
const IDC_LIB_DELETE: u32 = 308;
const IDC_LIB_IMPORT: u32 = 309;
const IDC_LIB_OPEN: u32 = 310;
const IDC_LIB_OPEN_DL: u32 = 311;

// Search (SearXNG) tab
const IDC_SRX_INFO: u32 = 700;
const IDC_SRX_INSTALL: u32 = 701;
const IDC_SRX_CHECK: u32 = 702;
const IDC_SRX_REPAIR: u32 = 703;
const IDC_SRX_OPEN_UI: u32 = 704;
const IDC_SRX_SETTINGS: u32 = 705;
const IDC_SRX_FOLDER: u32 = 706;
const IDC_SRX_DETAIL: u32 = 707;
const IDC_SRX_START: u32 = 708;
const IDC_SRX_STOP: u32 = 709;

const IDC_VER_LIST: u32 = 401;
const IDC_VER_ACTIVATE: u32 = 402;
const IDC_VER_CHECK: u32 = 403;
const IDC_VER_OPEN: u32 = 404;
const IDC_VER_INFO: u32 = 405;
const IDC_VER_CLEAN: u32 = 406;

const IDC_LOG_SOURCE: u32 = 501;
const IDC_LOG_OPEN: u32 = 502;
const IDC_LOG_EDIT: u32 = 503;
const IDC_LOG_LABEL: u32 = 950;

// overview hit-test ids (custom-drawn card buttons)
const OV_BASALT_START: i32 = 1001;
const OV_BASALT_STOP: i32 = 1002;
const OV_BASALT_UI: i32 = 1003;
const OV_BASALT_LOGS: i32 = 1004;
const OV_SEARX_START: i32 = 1005;
const OV_SEARX_STOP: i32 = 1006;
const OV_SEARX_UI: i32 = 1007;
const OV_SEARX_LOGS: i32 = 1008;

// tray menu commands live in win32.rs (TRAY_SHOW .. TRAY_EXIT)

// The main window handle, needed by detached worker threads.
static MAIN_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

fn main_hwnd() -> HWND {
    MAIN_HWND.load(std::sync::atomic::Ordering::Relaxed) as HWND
}

// ---------------------------------------------------------------- worker results

pub enum WorkerResult {
    ServiceStarted { name: String },
    ServiceStopped { name: String },
    ServiceError { name: String, msg: String },
    Library { lib: Vec<LibraryRow>, hw: Hardware },
    Releases { rels: Vec<Release> },
    CleanupReport { report: CleanupReport },
    UpdateFound { rel: UpstreamRelease, up_to_date: bool },
    UpdateError { msg: String },
    PiSync { msg: String },
    Info { msg: String },
    Hw { hw: Hardware },
    Setup { msg: String, err: bool },
    SearxCheck { latest: SearxVersion, up_to_date: bool },
}

static INPUT_RESULT: Mutex<Option<String>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq)]
pub enum DlKind {
    Model,
    Update,
}

// ---------------------------------------------------------------- App

pub struct App {
    pub layout: Layout,
    pub hwnd: HWND,
    pub tray: Option<TrayIcon>,
    pub tabs: HWND,
    pub pages: [HWND; TAB_COUNT],
    pub statusbar: HWND,
    pub scale: f64,

    pub settings: AppSettings,
    pub presets: Vec<Preset>,
    pub hw: Hardware,
    pub lib: Vec<LibraryRow>,
    pub lib_only_fit: bool,
    pub lib_sel: Option<usize>,
    pub lib_filtering: bool,
    pub releases: Vec<Release>,
    pub rel_sel: Option<usize>,
    pub pending_update: Option<UpstreamRelease>,

    pub busy: bool,
    pub last_msg: String,
    pub warnings: String,
    pub log_source: usize,
    pub log_cache: String,
    pub dl: Option<Download>,
    pub dl_dest: Option<PathBuf>,
    pub dl_kind: DlKind,
    pub progress_hwnd: HWND,
    pub setup_mode: bool,
    pub sel_preset: Option<usize>,
    pub mouse: (i32, i32),
    pub hov_btn: Option<i32>,
    pub btn_rects: Vec<(i32, i32, i32, i32, i32)>, // id, x, y, w, h
    pub status_tick: u32,
}

fn s(app: &App, v: i32) -> i32 {
    (v as f64 * app.scale) as i32
}

// ---------------------------------------------------------------- entry

pub fn run() {
    if !single_instance_guard() {
        unsafe {
            let class = ws("BeaconMainClass");
            let hwnd = FindWindowW(class.as_ptr(), std::ptr::null());
            if !hwnd.is_null() {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
        }
        std::process::exit(0);
    }

    set_dpi_awareness();
    let layout = Layout::new();
    let settings = load_app_settings(&layout);

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        register_common_controls();
        register_page_class();

        let class = ws("BeaconMainClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpszClassName: class.as_ptr(),
            lpfnWndProc: Some(wndproc),
            hInstance: hinstance,
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW as *const u16) as _,
            hbrBackground: CreateSolidBrush(theme::BG) as _,
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);

        let dpi = GetDpiForSystem();
        let scale = dpi as f64 / 96.0;

        let title = ws("Beacon — local model launcher");
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT, CW_USEDEFAULT,
            (1020.0 * scale) as i32,
            (700.0 * scale) as i32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );
        if hwnd.is_null() {
            msg_error(std::ptr::null_mut(), "Failed to create the main window.");
            std::process::exit(1);
        }
        MAIN_HWND.store(hwnd as isize, std::sync::atomic::Ordering::Relaxed);
        enable_dark_mode(hwnd);

        let app = Box::new(App {
            layout: layout.clone(),
            hwnd,
            tray: None,
            tabs: std::ptr::null_mut(),
            pages: [std::ptr::null_mut(); TAB_COUNT],
            statusbar: std::ptr::null_mut(),
            scale,
            settings: settings.clone(),
            presets: Vec::new(),
            hw: Hardware::default(),
            lib: Vec::new(),
            lib_only_fit: false,
            lib_sel: None,
            lib_filtering: false,
            releases: Vec::new(),
            rel_sel: None,
            pending_update: None,
            busy: false,
            last_msg: String::new(),
            warnings: String::new(),
            log_source: 0,
            log_cache: String::new(),
            dl: None,
            dl_dest: None,
            dl_kind: DlKind::Model,
            progress_hwnd: std::ptr::null_mut(),
            setup_mode: false,
            sel_preset: None,
            mouse: (-1, -1),
            hov_btn: None,
            btn_rects: Vec::new(),
            status_tick: 0,
        });
        let app_ptr = Box::into_raw(app);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, app_ptr as isize);
        build_ui(&mut *app_ptr);

        // tray icon
        let tray = TrayIcon::new(hwnd, &format!("{} {} — local model launcher", APP_NAME, APP_VERSION));
        (*app_ptr).tray = tray;

        ShowWindow(hwnd, if settings.start_minimized { SW_MINIMIZE } else { SW_SHOW });
        SetForegroundWindow(hwnd);
        if !settings.start_minimized {
            if let Some(hint) = setup_hint(&(*app_ptr).layout) {
                msg_info(hwnd, &hint, "Welcome to Beacon");
            }
        }

        SetTimer(hwnd, TIMER_STATUS, 1500, None);
        SetTimer(hwnd, TIMER_LOG, 2500, None);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            // Keyboard tab switching: Ctrl+Tab / Ctrl+Shift+Tab cycle tabs,
            // Ctrl+1 .. Ctrl+6 jump straight to a tab.
            if msg.message == WM_KEYDOWN
                && windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(
                    windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_CONTROL as i32,
                ) < 0
            {
                let vk = msg.wParam as i32;
                let app = &mut *app_ptr;
                if vk == windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_TAB as i32 {
                    let shift = windows_sys::Win32::UI::Input::KeyboardAndMouse::GetKeyState(
                        windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT as i32,
                    ) < 0;
                    let cur = SendMessageW(app.tabs, TCM_GETCURSEL, 0, 0) as usize;
                    let next = if shift { (cur + TAB_COUNT - 1) % TAB_COUNT } else { (cur + 1) % TAB_COUNT };
                    SendMessageW(app.tabs, TCM_SETCURSEL, next, 0);
                    select_tab(app, next);
                    continue;
                }
                if vk >= '1' as i32 && vk <= '6' as i32 {
                    let idx = (vk - '1' as i32) as usize;
                    SendMessageW(app.tabs, TCM_SETCURSEL, idx, 0);
                    select_tab(app, idx);
                    continue;
                }
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn register_common_controls() {
    let mut icc: INITCOMMONCONTROLSEX = std::mem::zeroed();
    icc.dwSize = std::mem::size_of::<INITCOMMONCONTROLSEX>() as u32;
    icc.dwICC = ICC_LISTVIEW_CLASSES | ICC_TAB_CLASSES | ICC_STANDARD_CLASSES
        | ICC_BAR_CLASSES | ICC_PROGRESS_CLASS;
    InitCommonControlsEx(&icc);
}

unsafe fn register_page_class() {
    let class = ws("BeaconPageClass");
    let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpszClassName: class.as_ptr(),
        lpfnWndProc: Some(page_proc),
        hInstance: GetModuleHandleW(std::ptr::null()),
        ..std::mem::zeroed()
    };
    RegisterClassExW(&wc);
}

// ---------------------------------------------------------------- window proc

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let app_ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut App;
    if app_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let app = &mut *app_ptr;

    match msg {
        WM_SIZE => {
            layout_pages(app);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u32;
            let code = ((wparam >> 16) & 0xFFFF) as u32;
            handle_command(app, hwnd, id, code);
            0
        }
        WM_NOTIFY => {
            handle_notify(app, lparam);
            0
        }
        WM_TIMER => {
            match wparam as usize {
                TIMER_STATUS => tick_status(app),
                TIMER_LOG => tick_log(app),
                TIMER_DL => tick_download(app),
                _ => {}
            }
            0
        }
        WM_RESULT => {
            let r = *Box::from_raw(lparam as *mut WorkerResult);
            handle_worker_result(app, r);
            0
        }
        WM_TRAY_CMD => {
            handle_tray_cmd(app, wparam as u32);
            0
        }
        WM_CLOSE => {
            if app.settings.start_minimized {
                ShowWindow(hwnd, SW_HIDE);
            } else {
                shutdown(app);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            if let Some(t) = app.tray.take() {
                t.remove();
            }
            KillTimer(hwnd, TIMER_STATUS);
            KillTimer(hwnd, TIMER_LOG);
            KillTimer(hwnd, TIMER_DL);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn shutdown(_app: &mut App) {
    // Stop anything we spawned so no orphans remain (best effort).
    let pids: Vec<u32> = spawned_pids().into_iter().collect();
    for pid in pids {
        let _ = stop_process_tree(pid, &[]);
    }
}

// ---------------------------------------------------------------- UI construction

unsafe fn build_ui(app: &mut App) {
    let hwnd = app.hwnd;
    let hinst = GetModuleHandleW(std::ptr::null());
    let font = ui_font((12.0 * app.scale) as i32);

    // Tab control
    app.tabs = CreateWindowExW(
        0,
        ws("SysTabControl32").as_ptr(),
        std::ptr::null(),
        WS_CHILD | WS_TABSTOP | WS_VISIBLE | TCS_FOCUSNEVER,
        s(app, 10), s(app, 8), s(app, 600), s(app, 30),
        hwnd, 100 as HMENU, hinst, std::ptr::null(),
    );
    for (i, name) in TAB_NAMES.iter().enumerate() {
        let t = ws(name);
        let mut item = TCITEMW {
            mask: TCIF_TEXT,
            pszText: t.as_ptr() as *mut u16,
            ..std::mem::zeroed()
        };
        SendMessageW(app.tabs, TCM_INSERTITEMW, i, &mut item as *mut _ as LPARAM);
    }
    SendMessageW(app.tabs, TCM_SETCURSEL, TAB_OVERVIEW, 0);

    // Pages
    for i in 0..TAB_COUNT {
        let p = CreateWindowExW(
            0,
            ws("BeaconPageClass").as_ptr(),
            std::ptr::null(),
            WS_CHILD | WS_CLIPCHILDREN | WS_VISIBLE,
            0, 0, 10, 10,
            hwnd, (200 + i) as HMENU, hinst, std::ptr::null(),
        );
        app.pages[i] = p;
        if i != TAB_OVERVIEW {
            ShowWindow(p, SW_HIDE);
        }
    }

    // Status bar
    app.statusbar = CreateWindowExW(
        0,
        ws("msctls_statusbar32").as_ptr(),
        std::ptr::null(),
        WS_CHILD | WS_VISIBLE | SBARS_SIZEGRIP,
        0, 0, 10, 24,
        hwnd, 300 as HMENU, hinst, std::ptr::null(),
    );
    set_font(app.statusbar, (11.0 * app.scale) as i32);

    build_overview_controls(app);
    build_launch_tab(app);
    build_models_tab(app);
    build_versions_tab(app);
    build_search_tab(app);
    build_logs_tab(app);

    SendMessageW(hwnd, WM_SETFONT, font as usize, 1);
    layout_pages(app);

    // initial async loads
    if let Some(tag) = repair_current_link(&app.layout) {
        log_line(&app.layout, &format!("Repaired the 'current' link (folder moved/copied) -> {tag}"));
    }
    // Hardware probe (nvidia-smi) runs off the UI thread so startup is instant.
    let hw_layout = app.layout.clone();
    spawn_worker(app.hwnd, move || WorkerResult::Hw { hw: detect_hardware(&hw_layout) });
    refresh_library(app);
    refresh_releases(app);
    app.presets = load_presets(&app.layout);
    fill_preset_list(app);
    select_preset(app, 0);
    update_status_texts(app);
    refresh_search_info(app);
}

unsafe fn build_overview_controls(app: &mut App) {
    let page = app.pages[TAB_OVERVIEW];
    let hinst = GetModuleHandleW(std::ptr::null());
    let mk = |class: &str, text: &str, id: u32, style: u32| -> HWND {
        let c = ws(class);
        let t = ws(text);
        CreateWindowExW(0, c.as_ptr(), t.as_ptr(), style, 0, 0, 10, 10, page, id as HMENU, hinst, std::ptr::null())
    };

    let cb = mk("BUTTON", "Launch Beacon at Windows startup", IDC_OV_AUTOSTART,
        WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX as u32);
    set_font(cb, (12.0 * app.scale) as i32);
    if autostart_enabled() {
        SendMessageW(cb, BM_SETCHECK, BST_CHECKED as usize, 0);
    }

    let cb2 = mk("BUTTON", "Start minimized to tray", IDC_OV_MINIMIZE,
        WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX as u32);
    set_font(cb2, (12.0 * app.scale) as i32);
    if app.settings.start_minimized {
        SendMessageW(cb2, BM_SETCHECK, BST_CHECKED as usize, 0);
    }

    let btn = mk("BUTTON", "Open data folder", IDC_OV_DATA,
        WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    set_font(btn, (12.0 * app.scale) as i32);

    let combo = mk("COMBOBOX", "", IDC_OV_PRESET_COMBO,
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST as u32 | WS_VSCROLL);
    set_font(combo, (12.0 * app.scale) as i32);

    let go = mk("BUTTON", "Launch Basalt", IDC_OV_LAUNCH,
        WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    set_font(go, (12.0 * app.scale) as i32);
}

unsafe fn build_launch_tab(app: &mut App) {
    let page = app.pages[TAB_LAUNCH];
    let hinst = GetModuleHandleW(std::ptr::null());
    let mk = |class: &str, text: &str, id: u32, style: u32| -> HWND {
        let c = ws(class);
        let t = ws(text);
        CreateWindowExW(0, c.as_ptr(), t.as_ptr(), style, 0, 0, 10, 10, page, id as HMENU, hinst, std::ptr::null())
    };

    let lbl = mk("STATIC", "Presets", IDC_LAUNCH_PRESET_LABEL, WS_CHILD | WS_VISIBLE);
    set_font(lbl, (12.0 * app.scale) as i32);

    let list = mk("LISTBOX", "", IDC_LAUNCH_PRESET_LIST,
        WS_CHILD | WS_VISIBLE | WS_VSCROLL | LBS_NOTIFY as u32 | LBS_USETABSTOPS as u32);
    set_font(list, (12.0 * app.scale) as i32);

    let save = mk("BUTTON", "Save preset", IDC_LAUNCH_SAVE, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let saveas = mk("BUTTON", "Save as…", IDC_LAUNCH_SAVEAS, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let del = mk("BUTTON", "Delete preset", IDC_LAUNCH_DELETE, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let fromcfg = mk("BUTTON", "Launch from config file…", IDC_LAUNCH_FROM_CFG, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    for b in [&save, &saveas, &del, &fromcfg] {
        set_font(*b, (12.0 * app.scale) as i32);
    }

    let pi = mk("BUTTON", "Update Pi config on launch", IDC_LAUNCH_PI_SYNC,
        WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX as u32);
    set_font(pi, (12.0 * app.scale) as i32);
    if app.settings.pi_sync {
        SendMessageW(pi, BM_SETCHECK, BST_CHECKED as usize, 0);
    }

    // right side fields
    mk("STATIC", "Model", 900, WS_CHILD | WS_VISIBLE);
    let model = mk("COMBOBOX", "", IDC_LAUNCH_MODEL_COMBO,
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST as u32 | WS_VSCROLL);
    set_font(model, (12.0 * app.scale) as i32);

    mk("STATIC", "Max context (tokens)", 901, WS_CHILD | WS_VISIBLE);
    let ctx = mk("EDIT", "", IDC_LAUNCH_CONTEXT, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    set_font(ctx, (12.0 * app.scale) as i32);

    mk("STATIC", "KV cache format", 902, WS_CHILD | WS_VISIBLE);
    let kv = mk("COMBOBOX", "", IDC_LAUNCH_KV_COMBO,
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST as u32 | WS_VSCROLL);
    set_font(kv, (12.0 * app.scale) as i32);

    mk("STATIC", "Temperature", 903, WS_CHILD | WS_VISIBLE);
    let temp = mk("EDIT", "", IDC_LAUNCH_TEMP, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    mk("STATIC", "Top-p", 904, WS_CHILD | WS_VISIBLE);
    let topp = mk("EDIT", "", IDC_LAUNCH_TOPP, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    mk("STATIC", "Top-k", 905, WS_CHILD | WS_VISIBLE);
    let topk = mk("EDIT", "", IDC_LAUNCH_TOPK, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    for e in [&temp, &topp, &topk] {
        set_font(*e, (12.0 * app.scale) as i32);
    }

    mk("STATIC", "Reasoning effort", 906, WS_CHILD | WS_VISIBLE);
    let reason = mk("COMBOBOX", "", IDC_LAUNCH_REASON,
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST as u32);
    set_font(reason, (12.0 * app.scale) as i32);
    for r in ["(default)", "none", "minimal", "low", "medium", "high"] {
        let t = ws(r);
        SendMessageW(reason, CB_ADDSTRING, 0, t.as_ptr() as LPARAM);
    }

    mk("STATIC", "Max running (images)", 907, WS_CHILD | WS_VISIBLE);
    let maxrun = mk("EDIT", "", IDC_LAUNCH_MAXRUN, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    set_font(maxrun, (12.0 * app.scale) as i32);

    mk("STATIC", "RAM reserve (MiB)", 908, WS_CHILD | WS_VISIBLE);
    let ramres = mk("EDIT", "", IDC_LAUNCH_RAMRES, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    mk("STATIC", "VRAM reserve (MiB)", 909, WS_CHILD | WS_VISIBLE);
    let vramres = mk("EDIT", "", IDC_LAUNCH_VRAMRES, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    mk("STATIC", "Resident budget (GiB)", 910, WS_CHILD | WS_VISIBLE);
    let resbud = mk("EDIT", "", IDC_LAUNCH_RESBUDGET, WS_CHILD | WS_VISIBLE | WS_BORDER | ES_AUTOHSCROLL as u32);
    for e in [&ramres, &vramres, &resbud] {
        set_font(*e, (12.0 * app.scale) as i32);
    }

    let fitmax = mk("BUTTON", "Fit max tokens to hardware", IDC_LAUNCH_FITMAX,
        WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX as u32);
    set_font(fitmax, (12.0 * app.scale) as i32);

    mk("STATIC", "Warnings / notes", 911, WS_CHILD | WS_VISIBLE);
    let warn = mk("EDIT", "", IDC_LAUNCH_WARNINGS,
        WS_CHILD | WS_VISIBLE | WS_BORDER | ES_MULTILINE as u32 | ES_READONLY as u32 | WS_VSCROLL);
    set_font(warn, (11.0 * app.scale) as i32);

    let go = mk("BUTTON", "Launch Basalt", IDC_LAUNCH_GO,
        WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32 | BS_DEFPUSHBUTTON as u32);
    set_font(go, (13.0 * app.scale) as i32);

    // populate model combo
    for m in installed_models(&app.layout) {
        let t = ws(&m.file_name().unwrap_or_default().to_string_lossy());
        SendMessageW(model, CB_ADDSTRING, 0, t.as_ptr() as LPARAM);
    }
    for k in all_kv_formats() {
        let t = ws(&k);
        SendMessageW(kv, CB_ADDSTRING, 0, t.as_ptr() as LPARAM);
    }
    if SendMessageW(kv, CB_GETCOUNT, 0, 0) > 0 {
        SendMessageW(kv, CB_SETCURSEL, 0, 0);
    }
    SendMessageW(reason, CB_SETCURSEL, 0, 0);
}

unsafe fn build_models_tab(app: &mut App) {
    let page = app.pages[TAB_MODELS];
    let hinst = GetModuleHandleW(std::ptr::null());
    let mk = |class: &str, text: &str, id: u32, style: u32| -> HWND {
        let c = ws(class);
        let t = ws(text);
        CreateWindowExW(0, c.as_ptr(), t.as_ptr(), style, 0, 0, 10, 10, page, id as HMENU, hinst, std::ptr::null())
    };

    let onlyfit = mk("BUTTON", "Only likely fits", IDC_LIB_ONLYFIT, WS_CHILD | WS_VISIBLE | BS_AUTOCHECKBOX as u32);
    set_font(onlyfit, (12.0 * app.scale) as i32);
    let refresh = mk("BUTTON", "Refresh", IDC_LIB_REFRESH, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let dl = mk("BUTTON", "Download selected", IDC_LIB_DOWNLOAD, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let inst = mk("BUTTON", "Install selected download", IDC_LIB_INSTALL, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let status = mk("STATIC", "", IDC_LIB_STATUS, WS_CHILD | WS_VISIBLE);
    let detail = mk("EDIT", "Select a pack for details.", IDC_LIB_DETAIL,
        WS_CHILD | WS_VISIBLE | WS_BORDER | ES_MULTILINE as u32 | ES_READONLY as u32 | ES_AUTOVSCROLL as u32);
    for w in [&refresh, &dl, &inst, &status, &detail] {
        set_font(*w, (12.0 * app.scale) as i32);
    }

    let list = mk("LISTVIEW", "", IDC_LIB_LIST,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL);
    set_font(list, (12.0 * app.scale) as i32);

    let del = mk("BUTTON", "Delete selected model", IDC_LIB_DELETE, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let imp = mk("BUTTON", "Import from folder…", IDC_LIB_IMPORT, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let open = mk("BUTTON", "Open models folder", IDC_LIB_OPEN, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let opendl = mk("BUTTON", "Open downloads folder", IDC_LIB_OPEN_DL, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    for b in [&del, &imp, &open, &opendl] {
        set_font(*b, (12.0 * app.scale) as i32);
    }

    let cols: [(&str, i32); 6] = [
        ("Model", 300),
        ("Family", 150),
        ("Installed", 80),
        ("Size", 80),
        ("KV options", 220),
        ("Fit estimate", 250),
    ];
    for (i, (name, w)) in cols.iter().enumerate() {
        let mut col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH,
            cx: s(app, *w),
            fmt: LVCFMT_LEFT,
            ..std::mem::zeroed()
        };
        let t = ws(name);
        col.pszText = t.as_ptr() as *mut u16;
        SendMessageW(list, LVM_SETCOLUMN, i as usize, &mut col as *mut _ as LPARAM);
    }
}

unsafe fn build_versions_tab(app: &mut App) {
    let page = app.pages[TAB_VERSIONS];
    let hinst = GetModuleHandleW(std::ptr::null());
    let mk = |class: &str, text: &str, id: u32, style: u32| -> HWND {
        let c = ws(class);
        let t = ws(text);
        CreateWindowExW(0, c.as_ptr(), t.as_ptr(), style, 0, 0, 10, 10, page, id as HMENU, hinst, std::ptr::null())
    };

    let info = mk("STATIC", "", IDC_VER_INFO, WS_CHILD | WS_VISIBLE);
    set_font(info, (12.0 * app.scale) as i32);

    let list = mk("LISTVIEW", "", IDC_VER_LIST,
        WS_CHILD | WS_VISIBLE | WS_TABSTOP | LVS_REPORT | LVS_SINGLESEL);
    set_font(list, (12.0 * app.scale) as i32);
    let cols: [(&str, i32); 4] = [
        ("Version", 140),
        ("Status", 130),
        ("Active", 60),
        ("Location", 540),
    ];
    for (i, (name, w)) in cols.iter().enumerate() {
        let mut col = LVCOLUMNW {
            mask: LVCF_TEXT | LVCF_WIDTH,
            cx: s(app, *w),
            fmt: LVCFMT_LEFT,
            ..std::mem::zeroed()
        };
        let t = ws(name);
        col.pszText = t.as_ptr() as *mut u16;
        SendMessageW(list, LVM_SETCOLUMN, i as usize, &mut col as *mut _ as LPARAM);
    }

    let act = mk("BUTTON", "Activate selected", IDC_VER_ACTIVATE, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let check = mk("BUTTON", "Check for updates", IDC_VER_CHECK, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let open = mk("BUTTON", "Open releases folder", IDC_VER_OPEN, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let clean = mk("BUTTON", "Clean up old releases", IDC_VER_CLEAN, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    for b in [&act, &check, &open, &clean] {
        set_font(*b, (12.0 * app.scale) as i32);
    }
}

unsafe fn build_search_tab(app: &mut App) {
    let page = app.pages[TAB_SEARCH];
    let hinst = GetModuleHandleW(std::ptr::null());
    let mk = |class: &str, text: &str, id: u32, style: u32| -> HWND {
        let c = ws(class);
        let t = ws(text);
        CreateWindowExW(0, c.as_ptr(), t.as_ptr(), style, 0, 0, 10, 10, page, id as HMENU, hinst, std::ptr::null())
    };

    let info = mk("STATIC", "", IDC_SRX_INFO, WS_CHILD | WS_VISIBLE);
    set_font(info, (12.0 * app.scale) as i32);

    let startb = mk("BUTTON", "Start SearXNG", IDC_SRX_START, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let stopb = mk("BUTTON", "Stop SearXNG", IDC_SRX_STOP, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    for b in [&startb, &stopb] {
        set_font(*b, (12.0 * app.scale) as i32);
    }

    let install = mk("BUTTON", "Install SearXNG", IDC_SRX_INSTALL, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let check = mk("BUTTON", "Check for updates", IDC_SRX_CHECK, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let repair = mk("BUTTON", "Repair dependencies", IDC_SRX_REPAIR, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let openui = mk("BUTTON", "Open web UI", IDC_SRX_OPEN_UI, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let settings = mk("BUTTON", "Edit settings.yml", IDC_SRX_SETTINGS, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    let folder = mk("BUTTON", "Open folder", IDC_SRX_FOLDER, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    for b in [&install, &check, &repair, &openui, &settings, &folder] {
        set_font(*b, (12.0 * app.scale) as i32);
    }

    let detail = mk("EDIT", "", IDC_SRX_DETAIL,
        WS_CHILD | WS_VISIBLE | WS_BORDER | WS_VSCROLL | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | ES_READONLY as u32);
    set_font(detail, (11.0 * app.scale) as i32);
}

unsafe fn build_logs_tab(app: &mut App) {
    let page = app.pages[TAB_LOGS];
    let hinst = GetModuleHandleW(std::ptr::null());
    let mk = |class: &str, text: &str, id: u32, style: u32| -> HWND {
        let c = ws(class);
        let t = ws(text);
        CreateWindowExW(0, c.as_ptr(), t.as_ptr(), style, 0, 0, 10, 10, page, id as HMENU, hinst, std::ptr::null())
    };

    mk("STATIC", "Log file:", IDC_LOG_LABEL, WS_CHILD | WS_VISIBLE);
    let src = mk("COMBOBOX", "", IDC_LOG_SOURCE,
        WS_CHILD | WS_VISIBLE | CBS_DROPDOWNLIST as u32);
    set_font(src, (12.0 * app.scale) as i32);
    for (name, _) in LOG_SOURCES.iter() {
        let t = ws(name);
        SendMessageW(src, CB_ADDSTRING, 0, t.as_ptr() as LPARAM);
    }
    SendMessageW(src, CB_SETCURSEL, 0, 0);

    let open = mk("BUTTON", "Open folder", IDC_LOG_OPEN, WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32);
    set_font(open, (12.0 * app.scale) as i32);

    let edit = mk("EDIT", "", IDC_LOG_EDIT,
        WS_CHILD | WS_VISIBLE | WS_BORDER | WS_VSCROLL | ES_MULTILINE as u32 | ES_AUTOVSCROLL as u32 | ES_READONLY as u32);
    set_font(edit, (11.0 * app.scale) as i32);
}

// ---------------------------------------------------------------- page proc (overview painting)

unsafe extern "system" fn page_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let parent = GetParent(hwnd);
    let app_ptr = GetWindowLongPtrW(parent, GWLP_USERDATA) as *mut App;
    if app_ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let idx = (GetWindowLongPtrW(hwnd, GWLP_ID) - 200) as usize;
    let app = &mut *app_ptr;

    match msg {
        // Controls live inside the page windows, so their WM_COMMAND /
        // WM_NOTIFY notifications arrive here first — forward them to the
        // main window, which owns all command handling.
        WM_COMMAND => SendMessageW(parent, WM_COMMAND, wparam, lparam),
        WM_NOTIFY => SendMessageW(parent, WM_NOTIFY, wparam, lparam),
        WM_SIZE => {
            if idx == TAB_OVERVIEW {
                layout_overview(app, hwnd);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_PAINT => {
            if idx == TAB_OVERVIEW {
                paint_overview(app, hwnd);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            if idx == TAB_OVERVIEW {
                let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                app.mouse = (x, y);
                let hit = hit_test(app, x, y);
                if hit != app.hov_btn {
                    app.hov_btn = hit;
                    InvalidateRect(hwnd, std::ptr::null(), 1);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_LBUTTONUP => {
            if idx == TAB_OVERVIEW {
                let x = (lparam & 0xFFFF) as u16 as i16 as i32;
                let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
                if let Some(id) = hit_test(app, x, y) {
                    overview_click(app, id);
                }
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe fn hit_test(app: &App, x: i32, y: i32) -> Option<i32> {
    for &(id, bx, by, bw, bh) in &app.btn_rects {
        if x >= bx && x < bx + bw && y >= by && y < by + bh {
            return Some(id);
        }
    }
    None
}

unsafe fn overview_click(app: &mut App, id: i32) {
    match id {
        OV_BASALT_START => {
            let idx = SendMessageW(get_ctrl(app.pages[TAB_OVERVIEW], IDC_OV_PRESET_COMBO), CB_GETCURSEL, 0, 0) as usize;
            let p = app.presets.get(idx).cloned().or_else(|| app.presets.first().cloned());
            if let Some(p) = p {
                do_launch(app, p);
            } else {
                msg_warn(app.hwnd, "No presets defined. Create one on the Launch tab.");
            }
        }
        OV_BASALT_STOP => stop_service(app, "Basalt", BASALT_PORT, &["basalt.exe", "python.exe"]),
        OV_BASALT_UI => open_url(&format!("http://127.0.0.1:{BASALT_PORT}")),
        OV_BASALT_LOGS => {
            let p = app.layout.basalt_log();
            if let Some(dir) = p.parent() {
                open_folder(dir);
            }
        }
        OV_SEARX_START => start_searxng_worker(app),
        OV_SEARX_STOP => stop_service(app, "SearXNG", SEARXNG_PORT, &["python.exe", "pythonw.exe"]),
        OV_SEARX_UI => open_url(&format!("http://127.0.0.1:{SEARXNG_PORT}")),
        OV_SEARX_LOGS => {
            let p = app.layout.searxng_log();
            if let Some(dir) = p.parent() {
                open_folder(dir);
            }
        }
        _ => {}
    }
}

unsafe fn layout_overview(app: &mut App, page: HWND) {
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(page, &mut rc);
    let pw = rc.right - rc.left;
    let m = s(app, 16);

    let card_h = s(app, 168);
    let hw_y = m + card_h + s(app, 12);
    let quick_y = hw_y + s(app, 56) + s(app, 12);
    let quick_h = s(app, 84);
    let bottom_y = quick_y + quick_h + s(app, 12);

    let _ = MoveWindow(get_ctrl(page, IDC_OV_AUTOSTART), m, bottom_y, s(app, 230), s(app, 22), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_OV_MINIMIZE), m + s(app, 240), bottom_y, s(app, 200), s(app, 22), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_OV_DATA), pw - m - s(app, 160), bottom_y - s(app, 5), s(app, 160), s(app, 32), 1);

    // quick launch row
    let _ = MoveWindow(get_ctrl(page, IDC_OV_PRESET_COMBO), m + s(app, 110), quick_y + s(app, 26), s(app, 280), s(app, 300), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_OV_LAUNCH), m + s(app, 410), quick_y + s(app, 22), s(app, 170), s(app, 36), 1);
}

unsafe fn paint_overview(app: &mut App, page: HWND) {
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(page, &mut rc);
    let pw = rc.right - rc.left;
    let ph = rc.bottom - rc.top;

    // double buffer
    let hdc = GetDC(page);
    let mem_dc = CreateCompatibleDC(hdc);
    let bmp = CreateCompatibleBitmap(hdc, pw, ph);
    let old_bmp = SelectObject(mem_dc, bmp as *mut _);

    // background
    fill_rect(mem_dc, 0, 0, pw, ph, theme::BG);

    let m = s(app, 16);
    let gap = s(app, 12);
    let card_w = (pw - 2 * m - gap) / 2;
    let card_h = s(app, 168);

    app.btn_rects.clear();

    let bs = basalt_status();
    let ss = searxng_status();

    // ---- service cards
    draw_service_card(
        app, mem_dc, m, m, card_w, card_h,
        "Basalt — inference engine",
        &bs,
        &format!(
            "Active release: {}  ·  {}  ·  API http://127.0.0.1:{}",
            active_release(&app.layout).map(|r| r.tag).unwrap_or_else(|| "—".into()),
            fmt_num(installed_models(&app.layout).len() as i64),
            BASALT_PORT
        ),
        &[OV_BASALT_START, OV_BASALT_STOP, OV_BASALT_UI, OV_BASALT_LOGS],
        ["Start", "Stop", "Open UI", "Logs"],
    );
    draw_service_card(
        app, mem_dc, m + card_w + gap, m, card_w, card_h,
        "SearXNG — metasearch",
        &ss,
        &if searxng::is_installed(&app.layout) {
            format!("Web UI http://127.0.0.1:{}  ·  used by Pi web_search", SEARXNG_PORT)
        } else {
            "Not installed yet — open the Search tab to install it".to_string()
        },
        &[OV_SEARX_START, OV_SEARX_STOP, OV_SEARX_UI, OV_SEARX_LOGS],
        ["Start", "Stop", "Open UI", "Logs"],
    );

    // ---- hardware strip
    let hw_y = m + card_h + gap;
    round_rect(mem_dc, m, hw_y, pw - 2 * m, s(app, 56), s(app, 8), theme::CARD, theme::CARD_BORDER);
    let hw_text = if app.hw.probed {
        format!(
            "GPU: {}   ·   VRAM {} free of {}   ·   RAM {} free of {}   ·   Disk {} free",
            if app.hw.gpu_name.is_empty() { "no NVIDIA GPU detected".to_string() } else { app.hw.gpu_name.clone() },
            fmt_gib(app.hw.vram_free_gib),
            fmt_gib(app.hw.vram_total_gib),
            fmt_gib(app.hw.ram_free_gib),
            fmt_gib(app.hw.ram_total_gib),
            fmt_gib(app.hw.disk_free_gib),
        )
    } else {
        "Probing hardware…".to_string()
    };
    draw_text_c(mem_dc, m, hw_y, pw - 2 * m, s(app, 56), &hw_text, theme::TEXT_DIM, false, s(app, 12));

    // ---- quick launch card
    let quick_y = hw_y + s(app, 56) + gap;
    let quick_h = s(app, 84);
    round_rect(mem_dc, m, quick_y, pw - 2 * m, quick_h, s(app, 8), theme::CARD, theme::CARD_BORDER);
    draw_text(mem_dc, m + s(app, 16), quick_y + s(app, 10), s(app, 400), s(app, 20), "Quick launch", theme::TEXT, true, s(app, 13));
    draw_text(mem_dc, m + s(app, 16), quick_y + s(app, 34), s(app, 400), s(app, 18), "Preset:", theme::TEXT_DIM, false, s(app, 11));

    // ---- bottom hint
    let bottom_y = quick_y + quick_h + gap;
    let hint = format!("Data folder: {}", app.layout.app_root.display());
    draw_text(mem_dc, m, bottom_y + s(app, 28), pw - 2 * m - s(app, 180), s(app, 18), &hint, theme::TEXT_DIM, false, s(app, 10));

    // blit
    let _ = BitBlt(hdc, 0, 0, pw, ph, mem_dc, 0, 0, SRCCOPY);
    SelectObject(mem_dc, old_bmp);
    let _ = DeleteObject(bmp as *mut _);
    let _ = DeleteDC(mem_dc);
    ReleaseDC(page, hdc);
}

unsafe fn draw_service_card(
    app: &mut App,
    hdc: HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    title: &str,
    st: &ServiceStatus,
    sub: &str,
    btn_ids: &[i32],
    btn_labels: [&str; 4],
) {
    round_rect(hdc, x, y, w, h, s(app, 8), theme::CARD, theme::CARD_BORDER);

    // title
    draw_text(hdc, x + s(app, 16), y + s(app, 12), w - s(app, 32), s(app, 22), title, theme::TEXT, true, s(app, 14));

    // status dot + text
    let dot_cy = y + s(app, 52);
    let (dot_color, status_text) = if st.running && st.internal {
        (theme::GREEN, format!("Running — PID {}", st.pid.map(|p| p.to_string()).unwrap_or_default()))
    } else if st.running {
        (theme::YELLOW, format!("Running outside Beacon — PID {} (Beacon will not stop it)", st.pid.map(|p| p.to_string()).unwrap_or_default()))
    } else {
        (theme::TEXT_DIM, "Stopped".to_string())
    };
    fill_circle(hdc, x + s(app, 22), dot_cy, s(app, 6), dot_color);
    draw_text(hdc, x + s(app, 36), dot_cy - s(app, 10), w - s(app, 52), s(app, 20), &status_text, theme::TEXT, false, s(app, 12));

    // sub info
    draw_text(hdc, x + s(app, 16), y + s(app, 72), w - s(app, 32), s(app, 18), sub, theme::TEXT_DIM, false, s(app, 11));

    // buttons
    let bw = s(app, 104);
    let bh = s(app, 34);
    let by = y + h - bh - s(app, 16);
    let mut bx = x + s(app, 16);
    let spacing = s(app, 10);
    for (i, &id) in btn_ids.iter().enumerate() {
        let enabled = match i {
            0 => !st.running,          // Start
            1 => st.running && st.internal, // Stop
            _ => true,
        };
        let hovered = app.hov_btn == Some(id) && enabled;
        let fill = if !enabled {
            theme::PANEL
        } else if hovered {
            theme::HOVER
        } else {
            match i {
                0 => theme::CARD,
                _ => theme::CARD,
            }
        };
        round_rect(hdc, bx, by, bw, bh, s(app, 6), fill, if enabled { theme::CARD_BORDER } else { theme::PANEL });
        let text_color = if !enabled {
            theme::TEXT_DIM
        } else {
            match i {
                0 => theme::GREEN,
                1 => theme::RED,
                2 => theme::BLUE,
                _ => theme::TEXT,
            }
        };
        draw_text_c(hdc, bx, by, bw, bh, btn_labels[i], text_color, false, s(app, 11));
        app.btn_rects.push((id, bx, by, bw, bh));
        bx += bw + spacing;
    }
}

// ---------------------------------------------------------------- layout

unsafe fn layout_pages(app: &mut App) {
    let mut rc: RECT = std::mem::zeroed();
    GetClientRect(app.hwnd, &mut rc);
    let cw = rc.right - rc.left;
    let ch = rc.bottom - rc.top;

    let tab_h = s(app, 34);
    let sb_h = 26;
    let px = s(app, 8);
    let py = s(app, 8) + tab_h;
    let pw = cw - 2 * s(app, 8);
    let ph = ch - py - sb_h - s(app, 8);

    let _ = MoveWindow(app.tabs, s(app, 8), s(app, 8), cw - 2 * s(app, 8), tab_h - s(app, 6), 1);
    let _ = MoveWindow(app.statusbar, 0, ch - sb_h, cw, sb_h, 1);
    // status bar parts: text | message
    let parts = [cw - s(app, 340), cw];
    let _ = SendMessageW(app.statusbar, SB_SETPARTS, 2, parts.as_ptr() as LPARAM);

    for i in 0..TAB_COUNT {
        let _ = MoveWindow(app.pages[i], px, py, pw, ph, 1);
    }

    // ---- launch tab layout
    let page = app.pages[TAB_LAUNCH];
    let m = s(app, 16);
    let left_w = s(app, 250);
    let top = m;
    let list_h = (ph - top - s(app, 210)).max(s(app, 100));
    let _ = MoveWindow(get_ctrl(page, IDC_LAUNCH_PRESET_LABEL), m, top, left_w, s(app, 20), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_LAUNCH_PRESET_LIST), m, top + s(app, 24), left_w, list_h, 1);
    let mut by = top + s(app, 24) + list_h + s(app, 12);
    for id in [IDC_LAUNCH_SAVE, IDC_LAUNCH_SAVEAS, IDC_LAUNCH_DELETE, IDC_LAUNCH_FROM_CFG] {
        let _ = MoveWindow(get_ctrl(page, id), m, by, left_w, s(app, 30), 1);
        by += s(app, 36);
    }
    let _ = MoveWindow(get_ctrl(page, IDC_LAUNCH_PI_SYNC), m, by + s(app, 6), left_w, s(app, 22), 1);

    // right column
    let rx = m + left_w + s(app, 24);
    let rw = pw - (rx - m) - m;
    let col2 = s(app, 240);
    let mut ry = top;
    let field_h = s(app, 26);
    let label_h = s(app, 18);

    let put = |app: &App, page: HWND, label_id: i32, edit_id: u32, x: i32, y: i32, w: i32| {
        let _ = MoveWindow(get_ctrl(page, label_id as u32), x, y, w, label_h, 1);
        let _ = MoveWindow(get_ctrl(page, edit_id), x, y + label_h + s(app, 2), w, field_h, 1);
    };
    put(app, page, 900, IDC_LAUNCH_MODEL_COMBO, rx, ry, rw);
    ry += label_h + field_h + s(app, 10);
    put(app, page, 901, IDC_LAUNCH_CONTEXT, rx, ry, col2);
    put(app, page, 902, IDC_LAUNCH_KV_COMBO, rx + col2 + s(app, 16), ry, col2);
    ry += label_h + field_h + s(app, 10);
    let third = (rw - 2 * s(app, 16)) / 3;
    put(app, page, 903, IDC_LAUNCH_TEMP, rx, ry, third);
    put(app, page, 904, IDC_LAUNCH_TOPP, rx + third + s(app, 16), ry, third);
    put(app, page, 905, IDC_LAUNCH_TOPK, rx + 2 * (third + s(app, 16)), ry, third);
    ry += label_h + field_h + s(app, 10);
    put(app, page, 906, IDC_LAUNCH_REASON, rx, ry, col2);
    put(app, page, 907, IDC_LAUNCH_MAXRUN, rx + col2 + s(app, 16), ry, col2);
    ry += label_h + field_h + s(app, 10);
    put(app, page, 908, IDC_LAUNCH_RAMRES, rx, ry, third);
    put(app, page, 909, IDC_LAUNCH_VRAMRES, rx + third + s(app, 16), ry, third);
    put(app, page, 910, IDC_LAUNCH_RESBUDGET, rx + 2 * (third + s(app, 16)), ry, third);
    ry += label_h + field_h + s(app, 10);
    let _ = MoveWindow(get_ctrl(page, IDC_LAUNCH_FITMAX), rx, ry, rw, s(app, 22), 1);
    ry += s(app, 28);
    let _ = MoveWindow(get_ctrl(page, 911), rx, ry, rw, label_h, 1);
    ry += label_h + s(app, 4);
    let warn_h = (ph - ry - s(app, 64)).max(s(app, 60));
    let _ = MoveWindow(get_ctrl(page, IDC_LAUNCH_WARNINGS), rx, ry, rw, warn_h, 1);
    ry += warn_h + s(app, 12);
    let _ = MoveWindow(get_ctrl(page, IDC_LAUNCH_GO), rx + rw - s(app, 180), ry, s(app, 180), s(app, 38), 1);

    // ---- models tab layout
    let page = app.pages[TAB_MODELS];
    let mut x = m;
    let ty = m;
    let _ = MoveWindow(get_ctrl(page, IDC_LIB_ONLYFIT), x, ty, s(app, 140), s(app, 22), 1);
    x += s(app, 152);
    for (id, w) in [(IDC_LIB_REFRESH, 90u32), (IDC_LIB_DOWNLOAD, 160), (IDC_LIB_INSTALL, 200)] {
        let _ = MoveWindow(get_ctrl(page, id), x, ty - s(app, 3), s(app, w as i32), s(app, 30), 1);
        x += s(app, w as i32) + s(app, 10);
    }
    let _ = MoveWindow(get_ctrl(page, IDC_LIB_STATUS), x, ty + s(app, 2), (pw - x - m).max(s(app, 100)), s(app, 24), 1);
    let mut x2 = m;
    for (id, w) in [(IDC_LIB_DELETE, 170u32), (IDC_LIB_IMPORT, 180), (IDC_LIB_OPEN, 165), (IDC_LIB_OPEN_DL, 175)] {
        let _ = MoveWindow(get_ctrl(page, id), x2, ty + s(app, 40), s(app, w as i32), s(app, 30), 1);
        x2 += s(app, w as i32) + s(app, 10);
    }
    let detail_h = s(app, 64);
    let list_y = ty + s(app, 80);
    let _ = MoveWindow(get_ctrl(page, IDC_LIB_LIST), m, list_y, pw - 2 * m, ph - list_y - m - detail_h, 1);
    let _ = MoveWindow(get_ctrl(page, IDC_LIB_DETAIL), m, ph - m - detail_h, pw - 2 * m, detail_h, 1);

    // ---- search (SearXNG) tab layout
    let page = app.pages[TAB_SEARCH];
    let _ = MoveWindow(get_ctrl(page, IDC_SRX_INFO), m, m, pw - 2 * m, s(app, 46), 1);
    let sy = m + s(app, 54);
    let mut sx = m;
    for (id, w) in [
        (IDC_SRX_START, 130u32),
        (IDC_SRX_STOP, 110),
        (IDC_SRX_OPEN_UI, 120),
        (IDC_SRX_SETTINGS, 150),
        (IDC_SRX_FOLDER, 120),
    ] {
        let _ = MoveWindow(get_ctrl(page, id), sx, sy, s(app, w as i32), s(app, 32), 1);
        sx += s(app, w as i32) + s(app, 10);
    }
    let sy2 = sy + s(app, 42);
    let mut sx2 = m;
    for (id, w) in [
        (IDC_SRX_INSTALL, 175u32),
        (IDC_SRX_CHECK, 160),
        (IDC_SRX_REPAIR, 175),
    ] {
        let _ = MoveWindow(get_ctrl(page, id), sx2, sy2, s(app, w as i32), s(app, 32), 1);
        sx2 += s(app, w as i32) + s(app, 10);
    }
    let dy = sy2 + s(app, 44);
    let _ = MoveWindow(get_ctrl(page, IDC_SRX_DETAIL), m, dy, pw - 2 * m, ph - (dy - m) - m, 1);

    // ---- versions tab layout
    let page = app.pages[TAB_VERSIONS];
    let _ = MoveWindow(get_ctrl(page, IDC_VER_INFO), m, m, pw - 2 * m, s(app, 22), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_VER_LIST), m, m + s(app, 32), pw - 2 * m, ph - m - s(app, 32) - s(app, 52), 1);
    let mut x = m;
    let by = ph - m - s(app, 34);
    for (id, w) in [(IDC_VER_ACTIVATE, 160u32), (IDC_VER_CHECK, 170), (IDC_VER_OPEN, 190), (IDC_VER_CLEAN, 190)] {
        let _ = MoveWindow(get_ctrl(page, id), x, by, s(app, w as i32), s(app, 32), 1);
        x += s(app, w as i32) + s(app, 10);
    }

    // ---- logs tab layout
    let page = app.pages[TAB_LOGS];
    let _ = MoveWindow(get_ctrl(page, IDC_LOG_LABEL), m, m + s(app, 4), s(app, 70), s(app, 20), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_LOG_SOURCE), m + s(app, 78), m, s(app, 200), s(app, 400), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_LOG_OPEN), m + s(app, 292), m - s(app, 3), s(app, 120), s(app, 30), 1);
    let _ = MoveWindow(get_ctrl(page, IDC_LOG_EDIT), m, m + s(app, 40), pw - 2 * m, ph - 2 * m - s(app, 40), 1);
}

unsafe fn get_ctrl(page: HWND, id: u32) -> HWND {
    GetDlgItem(page, id as i32)
}

// ---------------------------------------------------------------- status / timers

unsafe fn update_status_texts(app: &mut App) {
    let bs = basalt_status();
    let ss = searxng_status();
    let fmt_status = |st: &ServiceStatus, name: &str| -> String {
        let pid = st.pid.unwrap_or_default();
        if !st.running {
            format!("{name}: stopped")
        } else if st.internal {
            format!("{name}: running (PID {pid})")
        } else if st.image.is_empty() {
            format!("{name}: running outside Beacon (PID {pid}) — not managed")
        } else {
            format!("{name}: running outside Beacon — port owned by '{}' (PID {pid})", st.image)
        }
    };
    let left = format!("{}   |   {}", fmt_status(&bs, "Basalt"), fmt_status(&ss, "SearXNG"));
    let busy = if app.busy { "  ·  working…" } else { "" };
    let right = format!("{}{}", app.last_msg, busy);
    let lt = ws(&left);
    let rt = ws(&right);
    SendMessageW(app.statusbar, SB_SETTEXTW, 0, lt.as_ptr() as LPARAM);
    SendMessageW(app.statusbar, SB_SETTEXTW, 1, rt.as_ptr() as LPARAM);
}

unsafe fn tick_status(app: &mut App) {
    app.status_tick += 1;
    if app.status_tick % 10 == 1 && !app.busy {
        // probe hardware off the UI thread
        let layout = app.layout.clone();
        spawn_worker(app.hwnd, move || WorkerResult::Hw { hw: detect_hardware(&layout) });
    }
    update_status_texts(app);
    if IsWindowVisible(app.pages[TAB_OVERVIEW]) != 0 {
        InvalidateRect(app.pages[TAB_OVERVIEW], std::ptr::null(), 1);
    }
}

unsafe fn tick_log(app: &mut App) {
    let path = LOG_SOURCES[app.log_source].1(&app.layout);
    let text = tail_file(&path, 400);
    if text != app.log_cache {
        app.log_cache = text.clone();
        let edit = get_ctrl(app.pages[TAB_LOGS], IDC_LOG_EDIT);
        if !edit.is_null() && IsWindowVisible(app.pages[TAB_LOGS]) != 0 {
            let t = ws(&text);
            SendMessageW(edit, WM_SETTEXT, 0, t.as_ptr() as LPARAM);
            SendMessageW(edit, EM_SETSEL, -1isize as usize, -1isize);
            SendMessageW(edit, EM_SCROLLCARET, 0, 0);
        }
    }
}

// ---------------------------------------------------------------- commands

unsafe fn handle_command(app: &mut App, hwnd: HWND, id: u32, code: u32) {
    match id {
        IDC_OV_AUTOSTART => {
            let checked = SendMessageW(get_ctrl(app.pages[TAB_OVERVIEW], IDC_OV_AUTOSTART), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
            match set_autostart(checked) {
                Ok(()) => app.last_msg = if checked { "Autostart enabled".into() } else { "Autostart disabled".into() },
                Err(e) => app.last_msg = format!("Autostart change failed: {e}"),
            }
            update_status_texts(app);
        }
        IDC_OV_MINIMIZE => {
            let checked = SendMessageW(get_ctrl(app.pages[TAB_OVERVIEW], IDC_OV_MINIMIZE), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
            app.settings.start_minimized = checked;
            let _ = save_app_settings(&app.layout, &app.settings);
            app.last_msg = if checked { "Start minimized enabled".into() } else { "Start minimized disabled".into() };
            update_status_texts(app);
        }
        IDC_OV_DATA => {
            open_folder(&app.layout.app_root);
        }
        IDC_OV_LAUNCH => {
            let idx = SendMessageW(get_ctrl(app.pages[TAB_OVERVIEW], IDC_OV_PRESET_COMBO), CB_GETCURSEL, 0, 0) as usize;
            let p = app.presets.get(idx).cloned().or_else(|| app.presets.first().cloned());
            match p {
                Some(p) => do_launch(app, p),
                None => msg_warn(hwnd, "No presets defined. Create one on the Launch tab."),
            }
        }
        IDC_LAUNCH_PRESET_LIST => {
            if code == LBN_SELCHANGE as u32 {
                let idx = SendMessageW(get_ctrl(app.pages[TAB_LAUNCH], IDC_LAUNCH_PRESET_LIST), LB_GETCURSEL, 0, 0) as usize;
                select_preset(app, idx);
            }
        }
        IDC_LAUNCH_SAVE => save_current_preset(app),
        IDC_LAUNCH_SAVEAS => {
            if let Some(name) = input_box(hwnd, "Save preset as", "Preset name:", "") {
                let name = name.trim().to_string();
                if !name.is_empty() {
                    let mut p = preset_from_editor(app);
                    p.name = name.clone();
                    if !app.presets.iter().any(|x| x.name == name) {
                        app.presets.push(p);
                    }
                    match save_presets(&app.layout, &app.presets) {
                        Ok(()) => {
                            fill_preset_list(app);
                            select_preset_name(app, &name);
                            app.last_msg = format!("Preset '{name}' saved");
                        }
                        Err(e) => app.last_msg = format!("Save failed: {e}"),
                    }
                    update_status_texts(app);
                }
            }
        }
        IDC_LAUNCH_DELETE => {
            let idx = match app.sel_preset {
                Some(i) => i,
                None => return,
            };
            if idx < app.presets.len() {
                let name = app.presets[idx].name.clone();
                if msg_confirm(hwnd, &format!("Delete preset '{name}'?"), "Beacon") {
                    app.presets.remove(idx);
                    let _ = save_presets(&app.layout, &app.presets);
                    fill_preset_list(app);
                    select_preset(app, 0);
                    app.last_msg = format!("Preset '{name}' deleted");
                    update_status_texts(app);
                }
            }
        }
        IDC_LAUNCH_FROM_CFG => {
            let filter = "Basalt configs\0*.json\0All files\0*.*\0";
            if let Some(path) = open_file_dialog(hwnd, "Choose a Basalt config file", filter) {
                let p = PathBuf::from(&path);
                match launch_existing_config(&app.layout, &p) {
                    Ok(cfg) => start_basalt_worker(app, cfg),
                    Err(e) => {
                        app.last_msg = e.clone();
                        update_status_texts(app);
                        msg_error(hwnd, &e);
                    }
                }
            }
        }
        IDC_LAUNCH_PI_SYNC => {
            let checked = SendMessageW(get_ctrl(app.pages[TAB_LAUNCH], IDC_LAUNCH_PI_SYNC), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
            app.settings.pi_sync = checked;
            let _ = save_app_settings(&app.layout, &app.settings);
        }
        IDC_LAUNCH_GO => {
            let p = preset_from_editor(app);
            do_launch(app, p);
        }
        IDC_LIB_REFRESH => refresh_library(app),
        IDC_LIB_ONLYFIT => {
            app.lib_only_fit = SendMessageW(get_ctrl(app.pages[TAB_MODELS], IDC_LIB_ONLYFIT), BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
            app.lib_sel = None;
            fill_library_list(app);
        }
        IDC_LIB_DOWNLOAD => download_selected(app),
        IDC_LIB_INSTALL => install_selected_download(app),
        IDC_LIB_DELETE => delete_selected_model(app),
        IDC_LIB_IMPORT => import_models_from_folder(app),
        IDC_LIB_OPEN => {
            let _ = std::fs::create_dir_all(app.layout.models_dir());
            open_folder(&app.layout.models_dir());
        }
        IDC_LIB_OPEN_DL => {
            let _ = std::fs::create_dir_all(app.layout.downloads_dir());
            open_folder(&app.layout.downloads_dir());
        }
        IDC_SRX_START => start_searxng_worker(app),
        IDC_SRX_STOP => stop_service(app, "SearXNG", SEARXNG_PORT, &["python.exe", "pythonw.exe"]),
        IDC_SRX_INSTALL => start_searxng_install(app, None),
        IDC_SRX_CHECK => check_searxng_updates(app),
        IDC_SRX_REPAIR => repair_searxng_deps(app),
        IDC_SRX_OPEN_UI => open_url(&format!("http://127.0.0.1:{SEARXNG_PORT}")),
        IDC_SRX_SETTINGS => {
            if app.layout.searxng_settings().is_file() {
                open_folder(&app.layout.searxng_settings());
            } else {
                msg_info(app.hwnd, "SearXNG settings.yml does not exist yet. Install SearXNG first.", "Beacon");
            }
        }
        IDC_SRX_FOLDER => {
            let _ = std::fs::create_dir_all(&app.layout.searxng_root);
            open_folder(&app.layout.searxng_root);
        }
        IDC_VER_ACTIVATE => activate_selected_release(app),
        IDC_VER_CHECK => check_for_updates(app),
        IDC_VER_OPEN => open_folder(&app.layout.releases_dir()),
        IDC_VER_CLEAN => clean_up_releases(app),
        IDC_LOG_SOURCE => {
            if code == CBN_SELCHANGE as u32 {
                app.log_source = SendMessageW(get_ctrl(app.pages[TAB_LOGS], IDC_LOG_SOURCE), CB_GETCURSEL, 0, 0) as usize;
                app.log_cache.clear();
                tick_log(app);
            }
        }
        IDC_LOG_OPEN => {
            let path = LOG_SOURCES[app.log_source].1(&app.layout);
            if let Some(dir) = path.parent() {
                open_folder(dir);
            }
        }
        _ => {}
    }
}

unsafe fn handle_notify(app: &mut App, lparam: LPARAM) {
    let nmhdr = *(lparam as *const NMHDR);
    if nmhdr.code == TCN_SELCHANGE && nmhdr.hwndFrom == app.tabs {
        let idx = SendMessageW(app.tabs, TCM_GETCURSEL, 0, 0) as usize;
        select_tab(app, idx);
        return;
    }
    if nmhdr.code == LVN_ITEMCHANGED && nmhdr.hwndFrom == get_ctrl(app.pages[TAB_MODELS], IDC_LIB_LIST) && !app.lib_filtering {
        let nlv = *(lparam as *const NMLISTVIEW);
        app.lib_sel = if nlv.iItem >= 0 { Some(nlv.iItem as usize) } else { None };
        update_lib_detail(app);
    }
    if nmhdr.code == NM_DBLCLK && nmhdr.hwndFrom == get_ctrl(app.pages[TAB_MODELS], IDC_LIB_LIST) {
        let nlv = *(lparam as *const NMLISTVIEW);
        if nlv.iItem >= 0 {
            app.lib_sel = Some(nlv.iItem as usize);
            download_selected(app);
        }
    }
}

unsafe fn select_tab(app: &mut App, idx: usize) {
    if idx >= TAB_COUNT {
        return;
    }
    for i in 0..TAB_COUNT {
        ShowWindow(app.pages[i], if i == idx { SW_SHOW } else { SW_HIDE });
    }
    match idx {
        TAB_MODELS => fill_library_list(app),
        TAB_VERSIONS => fill_versions_list(app),
        TAB_SEARCH => refresh_search_info(app),
        TAB_LOGS => {
            app.log_cache.clear();
            tick_log(app);
        }
        TAB_OVERVIEW => { InvalidateRect(app.pages[TAB_OVERVIEW], std::ptr::null(), 1); }
        _ => {}
    }
}

unsafe fn handle_tray_cmd(app: &mut App, cmd: u32) {
    match cmd {
        TRAY_SHOW => {
            ShowWindow(app.hwnd, SW_RESTORE);
            SetForegroundWindow(app.hwnd);
        }
        TRAY_BASALT_UI => open_url(&format!("http://127.0.0.1:{BASALT_PORT}")),
        TRAY_SEARX_UI => open_url(&format!("http://127.0.0.1:{SEARXNG_PORT}")),
        TRAY_AUTOSTART => {
            let on = !autostart_enabled();
            match set_autostart(on) {
                Ok(()) => {
                    app.last_msg = if on { "Autostart enabled".into() } else { "Autostart disabled".into() };
                }
                Err(e) => app.last_msg = format!("Autostart change failed: {e}"),
            }
            update_status_texts(app);
        }
        TRAY_MINIMIZE => {
            app.settings.start_minimized = !app.settings.start_minimized;
            let _ = save_app_settings(&app.layout, &app.settings);
            let cb = get_ctrl(app.pages[TAB_OVERVIEW], IDC_OV_MINIMIZE);
            if !cb.is_null() {
                SendMessageW(
                    cb,
                    BM_SETCHECK,
                    if app.settings.start_minimized { BST_CHECKED as usize } else { BST_UNCHECKED as usize },
                    0,
                );
            }
        }
        TRAY_EXIT => {
            shutdown(app);
            DestroyWindow(app.hwnd);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------- worker plumbing

unsafe fn post_result(hwnd: HWND, r: WorkerResult) {
    PostMessageW(hwnd, WM_RESULT, 0, Box::into_raw(Box::new(r)) as isize);
}

unsafe fn spawn_worker<F>(hwnd: HWND, f: F)
where
    F: FnOnce() -> WorkerResult + Send + 'static,
{
    let h = hwnd as isize;
    std::thread::spawn(move || {
        let r = f();
        unsafe { post_result(h as HWND, r) };
    });
}

unsafe fn handle_worker_result(app: &mut App, r: WorkerResult) {
    match r {
        WorkerResult::ServiceStarted { name } => {
            app.busy = false;
            app.last_msg = format!("{name} started");
            update_status_texts(app);
            if IsWindowVisible(app.pages[TAB_OVERVIEW]) != 0 {
                InvalidateRect(app.pages[TAB_OVERVIEW], std::ptr::null(), 1);
            }
        }
        WorkerResult::ServiceStopped { name } => {
            app.busy = false;
            app.last_msg = format!("{name} stopped");
            update_status_texts(app);
            if IsWindowVisible(app.pages[TAB_OVERVIEW]) != 0 {
                InvalidateRect(app.pages[TAB_OVERVIEW], std::ptr::null(), 1);
            }
        }
        WorkerResult::ServiceError { name, msg } => {
            app.busy = false;
            app.last_msg = msg.clone();
            update_status_texts(app);
            msg_error(app.hwnd, &format!("{name}: {msg}"));
        }
        WorkerResult::Library { lib, hw } => {
            app.lib_filtering = false;
            app.lib = lib;
            app.hw = hw;
            app.lib_sel = None;
            fill_library_list(app);
        }
        WorkerResult::Releases { rels } => {
            app.releases = rels;
            fill_versions_list(app);
        }
        WorkerResult::CleanupReport { report } => {
            app.busy = false;
            let mut lines = vec![format!(
                "Removed: {}",
                if report.removed.is_empty() { "nothing".to_string() } else { report.removed.join(", ") }
            )];
            for (tag, reason) in &report.retained {
                lines.push(format!("Kept {tag} — {reason}"));
            }
            if !report.copied_configs.is_empty() {
                lines.push(format!(
                    "Copied release-only config(s) to the stable root: {}",
                    report.copied_configs.join(", ")
                ));
            }
            app.last_msg = "Cleanup finished".into();
            update_status_texts(app);
            msg_info(app.hwnd, &lines.join("\n"), "Cleanup report");
            refresh_releases(app);
        }
        WorkerResult::UpdateFound { rel, up_to_date } => {
            app.busy = false;
            if up_to_date {
                app.last_msg = "You are on the latest version".into();
                update_status_texts(app);
                msg_info(app.hwnd, "Beacon is up to date with the latest GitHub release.", "Beacon");
            } else {
                app.pending_update = Some(rel);
                prompt_install_update(app);
            }
        }
        WorkerResult::UpdateError { msg } => {
            app.busy = false;
            app.last_msg = msg.clone();
            update_status_texts(app);
            msg_error(app.hwnd, &msg);
        }
        WorkerResult::PiSync { msg } => {
            app.busy = false;
            app.last_msg = msg.clone();
            update_status_texts(app);
            msg_info(app.hwnd, &msg, "Beacon");
        }
        WorkerResult::Info { msg } => {
            app.busy = false;
            if !msg.is_empty() {
                app.last_msg = msg.clone();
                update_status_texts(app);
                msg_info(app.hwnd, &msg, "Beacon");
            }
        }
        WorkerResult::Hw { hw } => {
            app.hw = hw;
            if IsWindowVisible(app.pages[TAB_OVERVIEW]) != 0 {
                InvalidateRect(app.pages[TAB_OVERVIEW], std::ptr::null(), 1);
            }
        }
        WorkerResult::Setup { msg, err } => {
            app.busy = false;
            app.setup_mode = false;
            close_progress_dialog(app);
            app.last_msg = if err { format!("Setup failed: {}", msg.lines().next().unwrap_or("")) } else { msg.clone() };
            update_status_texts(app);
            refresh_library(app);
            refresh_releases(app);
            refresh_search_info(app);
            if IsWindowVisible(app.pages[TAB_OVERVIEW]) != 0 {
                InvalidateRect(app.pages[TAB_OVERVIEW], std::ptr::null(), 1);
            }
            if err {
                msg_error(app.hwnd, &msg);
            } else if !msg.is_empty() {
                msg_info(app.hwnd, &msg, "Beacon");
            }
        }
        WorkerResult::SearxCheck { latest, up_to_date } => {
            app.busy = false;
            update_status_texts(app);
            if up_to_date {
                let cur = searxng::installed_version(&app.layout).map(|v| v.short()).unwrap_or_default();
                app.last_msg = format!("SearXNG is up to date ({cur})");
                update_status_texts(app);
                msg_info(app.hwnd, &format!("SearXNG is up to date (commit {cur})."), "Beacon");
            } else {
                let cur = searxng::installed_version(&app.layout)
                    .map(|v| format!("installed {} ", v.short()))
                    .unwrap_or_else(|| "not installed".to_string());
                if msg_confirm(
                    app.hwnd,
                    &format!(
                        "A newer SearXNG commit is available: {} ({}) [{}].\n\nDownload and install it now? Your settings.yml and models are kept.",
                        latest.short(),
                        latest.date.get(..10).unwrap_or(&latest.date),
                        cur
                    ),
                    "SearXNG update",
                ) {
                    start_searxng_install(app, Some(latest));
                }
            }
        }
    }
}

// ---------------------------------------------------------------- service actions

unsafe fn stop_service(app: &mut App, name: &str, port: u16, expect: &[&str]) {
    if app.busy {
        return;
    }
    let st = if port == BASALT_PORT { basalt_status() } else { searxng_status() };
    if !st.running {
        app.last_msg = format!("{name} is not running");
        update_status_texts(app);
        return;
    }
    if !st.internal {
        let pid = st.pid.unwrap_or_default();
        let who = if st.image.is_empty() { String::new() } else { format!(" ({})", st.image) };
        msg_error(
            app.hwnd,
            &format!(
                "{name} (PID {pid}{who}) was started outside Beacon.\nBeacon only stops processes it started itself — stop it from wherever you launched it."
            ),
        );
        return;
    }
    if let Some(pid) = st.pid {
        app.busy = true;
        let name = name.to_string();
        // Kill the tree from the process Beacon actually spawned (basalt.exe),
        // not just the python.exe child that owns the port.
        let kill_pid = spawned_ancestor(pid).unwrap_or(pid);
        let expect: Vec<String> = expect.iter().map(|s| s.to_string()).collect();
        let mut expect_owned: Vec<String> = Vec::new();
        if kill_pid != pid {
            let img = process_image(kill_pid);
            if !img.is_empty() {
                expect_owned.push(img);
            }
        }
        spawn_worker(app.hwnd, move || {
            let expect_list: Vec<String> = if expect_owned.is_empty() { expect.clone() } else { expect_owned.clone() };
            let expect_slice: Vec<&str> = expect_list.iter().map(|s| s.as_str()).collect();
            match stop_process_tree(kill_pid, &expect_slice) {
                Ok(()) => WorkerResult::ServiceStopped { name },
                Err(e) => WorkerResult::ServiceError { name, msg: e },
            }
        });
        update_status_texts(app);
    }
}

unsafe fn start_searxng_worker(app: &mut App) {
    if app.busy {
        return;
    }
    app.busy = true;
    let layout = app.layout.clone();
    spawn_worker(app.hwnd, move || {
        match start_searxng(&layout) {
            Ok(pid) => {
                if wait_for_port(SEARXNG_PORT, Duration::from_secs(30), None) {
                    WorkerResult::ServiceStarted { name: "SearXNG".into() }
                } else {
                    WorkerResult::ServiceError {
                        name: "SearXNG".into(),
                        msg: format!("SearXNG (PID {pid}) did not open port {SEARXNG_PORT} within 30 s. Check the SearXNG log on the Logs tab."),
                    }
                }
            }
            Err(e) => WorkerResult::ServiceError { name: "SearXNG".into(), msg: e },
        }
    });
    update_status_texts(app);
}

unsafe fn start_basalt_worker(app: &mut App, config_path: PathBuf) {
    if app.busy {
        return;
    }
    app.busy = true;
    let layout = app.layout.clone();
    spawn_worker(app.hwnd, move || {
        match start_basalt(&layout, &config_path) {
            Ok(pid) => {
                if wait_for_port(BASALT_PORT, Duration::from_secs(60), None) {
                    WorkerResult::ServiceStarted { name: "Basalt".into() }
                } else {
                    WorkerResult::ServiceError {
                        name: "Basalt".into(),
                        msg: format!("Basalt (PID {pid}) did not open port {BASALT_PORT} within 60 s. Check the Basalt log on the Logs tab."),
                    }
                }
            }
            Err(e) => WorkerResult::ServiceError { name: "Basalt".into(), msg: e },
        }
    });
    update_status_texts(app);
}

// ---------------------------------------------------------------- launch

fn resolve_preset_model(layout: &Layout, preset: &Preset) -> Option<PathBuf> {
    let installed = installed_models(layout);
    if let Some(pin) = &preset.model {
        let p = PathBuf::from(pin);
        if p.is_file() {
            return Some(p);
        }
        let pin_l = pin.to_lowercase();
        for m in &installed {
            let name = m.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            if name.contains(&pin_l) || pin_l.contains(&name) {
                return Some(m.clone());
            }
        }
        return None;
    }
    installed.first().cloned()
}

unsafe fn do_launch(app: &mut App, preset: Preset) {
    if app.busy {
        return;
    }
    let model = match resolve_preset_model(&app.layout, &preset) {
        Some(m) => m,
        None => {
            msg_error(
                app.hwnd,
                &format!(
                    "No installed Basalt model matches preset '{}' (model: {:?}).\nDownload one on the Models tab or install a release.",
                    preset.name, preset.model
                ),
            );
            return;
        }
    };
    let engine_dir = active_release(&app.layout).map(|r| r.dir);
    let families = load_families(engine_dir.as_deref());
    let kv_map = parse_kv_map(engine_dir.as_deref(), &families);
    let (config, warnings) = build_launch_config(&app.layout, &preset, &model, &families, &kv_map, false);
    app.warnings = warnings.join("\n");

    // show warnings in the launch tab
    let warn_edit = get_ctrl(app.pages[TAB_LAUNCH], IDC_LAUNCH_WARNINGS);
    if !warn_edit.is_null() {
        let t = ws(&app.warnings);
        SendMessageW(warn_edit, WM_SETTEXT, 0, t.as_ptr() as LPARAM);
    }

    let config_path = match write_launch_config(&app.layout, &config) {
        Ok(p) => p,
        Err(e) => {
            msg_error(app.hwnd, &format!("Failed to write launch config: {e}"));
            return;
        }
    };
    log_line(&app.layout, &format!("Launch preset '{}' with model {}", preset.name, model.display()));
    if !app.warnings.is_empty() {
        msg_warn(app.hwnd, &app.warnings);
    }
    start_basalt_with_pi(app, config_path);
}

unsafe fn start_basalt_with_pi(app: &mut App, config_path: PathBuf) {
    if app.busy {
        return;
    }
    let pi_sync = app.settings.pi_sync;
    let layout = app.layout.clone();
    app.busy = true;
    spawn_worker(app.hwnd, move || {
        match start_basalt(&layout, &config_path) {
            Ok(pid) => {
                if !wait_for_port(BASALT_PORT, Duration::from_secs(90), None) {
                    return WorkerResult::ServiceError {
                        name: "Basalt".into(),
                        msg: format!("Basalt (PID {pid}) did not open port {BASALT_PORT} within 90 s. Check the Basalt log on the Logs tab."),
                    };
                }
                if pi_sync {
                    if let Some((model_id, ctx)) = pi_served_model(Duration::from_secs(10)) {
                        let msg = sync_pi_config(&model_id, &model_id, ctx, None, true);
                        return WorkerResult::PiSync { msg: format!("Basalt started. {msg}") };
                    }
                    return WorkerResult::PiSync { msg: "Basalt started. Pi sync: could not query /v1/models.".into() };
                }
                WorkerResult::ServiceStarted { name: "Basalt".into() }
            }
            Err(e) => WorkerResult::ServiceError { name: "Basalt".into(), msg: e },
        }
    });
    update_status_texts(app);
}

// ---------------------------------------------------------------- presets UI

unsafe fn fill_preset_list(app: &mut App) {
    let list = get_ctrl(app.pages[TAB_LAUNCH], IDC_LAUNCH_PRESET_LIST);
    SendMessageW(list, LB_RESETCONTENT, 0, 0);
    for p in &app.presets {
        let t = ws(&p.name);
        SendMessageW(list, LB_ADDSTRING, 0, t.as_ptr() as LPARAM);
    }
    let combo = get_ctrl(app.pages[TAB_OVERVIEW], IDC_OV_PRESET_COMBO);
    if !combo.is_null() {
        SendMessageW(combo, CB_RESETCONTENT, 0, 0);
        for p in &app.presets {
            let t = ws(&p.name);
            SendMessageW(combo, CB_ADDSTRING, 0, t.as_ptr() as LPARAM);
        }
        if !app.presets.is_empty() {
            SendMessageW(combo, CB_SETCURSEL, 0, 0);
        }
    }
}

unsafe fn select_preset(app: &mut App, idx: usize) {
    if idx >= app.presets.len() {
        return;
    }
    app.sel_preset = Some(idx);
    let list = get_ctrl(app.pages[TAB_LAUNCH], IDC_LAUNCH_PRESET_LIST);
    SendMessageW(list, LB_SETCURSEL, idx as usize, 0);
    let p = app.presets[idx].clone();
    fill_editor_from_preset(app, &p);
}

unsafe fn select_preset_name(app: &mut App, name: &str) {
    if let Some(i) = app.presets.iter().position(|p| p.name == name) {
        select_preset(app, i);
    }
}

unsafe fn fill_editor_from_preset(app: &mut App, p: &Preset) {
    let page = app.pages[TAB_LAUNCH];
    let set_edit = |id: u32, text: &str| {
        let t = ws(text);
        SendMessageW(get_ctrl(page, id), WM_SETTEXT, 0, t.as_ptr() as LPARAM);
    };
    set_edit(IDC_LAUNCH_CONTEXT, &p.max_context.map(|v| v.to_string()).unwrap_or_default());
    set_edit(IDC_LAUNCH_TEMP, &p.temperature.map(|v| fmt_f(v)).unwrap_or_default());
    set_edit(IDC_LAUNCH_TOPP, &p.top_p.map(|v| fmt_f(v)).unwrap_or_default());
    set_edit(IDC_LAUNCH_TOPK, &p.top_k.map(|v| v.to_string()).unwrap_or_default());
    set_edit(IDC_LAUNCH_MAXRUN, &p.max_running.map(|v| v.to_string()).unwrap_or_default());
    set_edit(IDC_LAUNCH_RAMRES, &p.ram_reserve_mib.map(|v| v.to_string()).unwrap_or_default());
    set_edit(IDC_LAUNCH_VRAMRES, &p.vram_reserve_mib.map(|v| v.to_string()).unwrap_or_default());
    set_edit(IDC_LAUNCH_RESBUDGET, &p.resident_budget_gib.map(|v| fmt_f(v)).unwrap_or_default());

    // model combo
    let model_combo = get_ctrl(page, IDC_LAUNCH_MODEL_COMBO);
    SendMessageW(model_combo, CB_RESETCONTENT, 0, 0);
    for m in installed_models(&app.layout) {
        let t = ws(&m.file_name().unwrap_or_default().to_string_lossy());
        SendMessageW(model_combo, CB_ADDSTRING, 0, t.as_ptr() as LPARAM);
    }
    if let Some(pin) = &p.model {
        let t = ws(pin);
        let idx = SendMessageW(model_combo, CB_FINDSTRINGEXACT, -1isize as usize, t.as_ptr() as LPARAM) as i32;
        if idx >= 0 {
            SendMessageW(model_combo, CB_SETCURSEL, idx as usize, 0);
        }
    } else if SendMessageW(model_combo, CB_GETCOUNT, 0, 0) > 0 {
        SendMessageW(model_combo, CB_SETCURSEL, 0, 0);
    }

    // kv combo
    let kv_combo = get_ctrl(page, IDC_LAUNCH_KV_COMBO);
    let kv_formats = all_kv_formats();
    SendMessageW(kv_combo, CB_RESETCONTENT, 0, 0);
    for k in &kv_formats {
        let t = ws(k);
        SendMessageW(kv_combo, CB_ADDSTRING, 0, t.as_ptr() as LPARAM);
    }
    match &p.kv {
        Some(k) => {
            let t = ws(k);
            let idx = SendMessageW(kv_combo, CB_FINDSTRINGEXACT, -1isize as usize, t.as_ptr() as LPARAM) as i32;
            SendMessageW(kv_combo, CB_SETCURSEL, if idx >= 0 { idx as usize } else { 0 }, 0);
        }
        None => {
            if SendMessageW(kv_combo, CB_GETCOUNT, 0, 0) > 0 {
                SendMessageW(kv_combo, CB_SETCURSEL, 0, 0);
            }
        }
    }

    // reasoning combo
    let reason = get_ctrl(page, IDC_LAUNCH_REASON);
    match &p.reasoning_effort {
        Some(e) => {
            let t = ws(e);
            let idx = SendMessageW(reason, CB_FINDSTRINGEXACT, -1isize as usize, t.as_ptr() as LPARAM) as i32;
            SendMessageW(reason, CB_SETCURSEL, if idx >= 0 { idx as usize } else { 0 }, 0);
        }
        None => { SendMessageW(reason, CB_SETCURSEL, 0, 0); }
    }

    // fit max tokens
    let fit = get_ctrl(page, IDC_LAUNCH_FITMAX);
    SendMessageW(
        fit,
        BM_SETCHECK,
        if p.fit_max_tokens.unwrap_or(false) { BST_CHECKED as usize } else { BST_UNCHECKED as usize },
        0,
    );
}

fn fmt_f(v: f64) -> String {
    if v == v.trunc() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

unsafe fn preset_from_editor(app: &App) -> Preset {
    let page = app.pages[TAB_LAUNCH];
    let get_text = |id: u32| -> String {
        let mut buf = vec![0u16; 256];
        let n = SendMessageW(get_ctrl(page, id), WM_GETTEXT, buf.len() as usize, buf.as_mut_ptr() as LPARAM) as usize;
        String::from_utf16_lossy(&buf[..n]).trim().to_string()
    };
    let parse_i = |s: String| -> Option<i64> { s.parse().ok() };
    let parse_f = |s: String| -> Option<f64> { s.parse().ok() };

    let mut p = Preset {
        name: String::new(),
        model: None,
        max_context: parse_i(get_text(IDC_LAUNCH_CONTEXT)),
        kv: None,
        fit_max_tokens: None,
        max_running: parse_i(get_text(IDC_LAUNCH_MAXRUN)),
        temperature: parse_f(get_text(IDC_LAUNCH_TEMP)),
        top_p: parse_f(get_text(IDC_LAUNCH_TOPP)),
        top_k: parse_i(get_text(IDC_LAUNCH_TOPK)),
        reasoning_effort: None,
        ram_reserve_mib: parse_i(get_text(IDC_LAUNCH_RAMRES)),
        vram_reserve_mib: parse_i(get_text(IDC_LAUNCH_VRAMRES)),
        resident_budget_gib: parse_f(get_text(IDC_LAUNCH_RESBUDGET)),
    };

    let combo_text = |hwnd: HWND, sel: isize| -> String {
        let mut buf = vec![0u16; 512];
        SendMessageW(hwnd, CB_GETLBTEXT, sel as usize, buf.as_mut_ptr() as LPARAM);
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    };

    let model_combo = get_ctrl(page, IDC_LAUNCH_MODEL_COMBO);
    let sel = SendMessageW(model_combo, CB_GETCURSEL, 0, 0);
    if sel >= 0 {
        let text = combo_text(model_combo, sel as isize);
        if !text.is_empty() {
            p.model = Some(text);
        }
    }

    let kv_combo = get_ctrl(page, IDC_LAUNCH_KV_COMBO);
    let sel = SendMessageW(kv_combo, CB_GETCURSEL, 0, 0);
    if sel >= 0 {
        let text = combo_text(kv_combo, sel as isize);
        if !text.is_empty() {
            p.kv = Some(text);
        }
    }

    let reason = get_ctrl(page, IDC_LAUNCH_REASON);
    let sel = SendMessageW(reason, CB_GETCURSEL, 0, 0);
    if sel > 0 {
        let text = combo_text(reason, sel as isize);
        if !text.is_empty() && text != "(default)" {
            p.reasoning_effort = Some(text);
        }
    }

    let fit = get_ctrl(page, IDC_LAUNCH_FITMAX);
    let checked = SendMessageW(fit, BM_GETCHECK, 0, 0) == BST_CHECKED as isize;
    p.fit_max_tokens = Some(checked);

    if let Some(i) = app.sel_preset {
        if let Some(cur) = app.presets.get(i) {
            p.name = cur.name.clone();
        }
    }
    p
}

unsafe fn save_current_preset(app: &mut App) {
    let idx = match app.sel_preset {
        Some(i) => i,
        None => {
            msg_warn(app.hwnd, "Select a preset first (or use 'Save as…').");
            return;
        }
    };
    if idx >= app.presets.len() {
        return;
    }
    let mut p = preset_from_editor(app);
    p.name = app.presets[idx].name.clone();
    app.presets[idx] = p;
    match save_presets(&app.layout, &app.presets) {
        Ok(()) => {
            app.last_msg = format!("Preset '{}' saved", app.presets[idx].name);
        }
        Err(e) => app.last_msg = format!("Save failed: {e}"),
    }
    update_status_texts(app);
}

// ---------------------------------------------------------------- library UI

unsafe fn refresh_library(app: &mut App) {
    if app.lib_filtering {
        return;
    }
    app.lib_filtering = true;
    let layout = app.layout.clone();
    let hw = app.hw.clone();
    spawn_worker(app.hwnd, move || {
        let lib = build_library(&layout, &hw);
        WorkerResult::Library { lib, hw }
    });
}

unsafe fn fill_library_list(app: &mut App) {
    let list = get_ctrl(app.pages[TAB_MODELS], IDC_LIB_LIST);
    if list.is_null() {
        return;
    }
    SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
    let mut count = 0i32;
    for row in &app.lib {
        if app.lib_only_fit && row.fit.starts_with("No") {
            continue;
        }
        let cells = [
            row.name.clone(),
            row.family_name.clone(),
            if row.installed { "yes".to_string() } else { "—".to_string() },
            row.size_gib.map(|v| format!("{v:.1} GiB")).unwrap_or_else(|| "—".to_string()),
            row.kv.join(", "),
            format!("{} — {}", row.fit, row.fit_detail),
        ];
        let mut item = LVITEMW {
            mask: LVIF_TEXT,
            iItem: count,
            iSubItem: 0,
            ..std::mem::zeroed()
        };
        let t0 = ws(&cells[0]);
        item.pszText = t0.as_ptr() as *mut u16;
        SendMessageW(list, LVM_INSERTITEMW, count as usize, &mut item as *mut _ as LPARAM);
        for (sub, text) in cells.iter().enumerate().skip(1) {
            let mut item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: count,
                iSubItem: sub as i32,
                ..std::mem::zeroed()
            };
            let t = ws(text);
            item.pszText = t.as_ptr() as *mut u16;
            SendMessageW(list, LVM_SETITEMW, 0, &mut item as *mut _ as LPARAM);
        }
        count += 1;
    }
    let status = get_ctrl(app.pages[TAB_MODELS], IDC_LIB_STATUS);
    let installed = app.lib.iter().filter(|r| r.installed).count();
    let txt = ws(&format!("{} packs · {} installed", app.lib.len(), installed));
    SendMessageW(status, WM_SETTEXT, 0, txt.as_ptr() as LPARAM);
    update_lib_detail(app);
}

unsafe fn update_lib_detail(app: &mut App) {
    let detail = get_ctrl(app.pages[TAB_MODELS], IDC_LIB_DETAIL);
    if detail.is_null() {
        return;
    }
    let rows: Vec<LibraryRow> = app
        .lib
        .iter()
        .filter(|r| !app.lib_only_fit || !r.fit.starts_with("No"))
        .cloned()
        .collect();
    let row = app.lib_sel.and_then(|i| rows.get(i).cloned());
    let text = match &row {
        None => "Select a pack for details.".to_string(),
        Some(r) => {
            let mut t = format!("{} — {}", r.fit, r.fit_detail);
            let mut extra: Vec<String> = Vec::new();
            if let Some(p) = &r.installed_path {
                extra.push(format!("Installed at: {}", p.display()));
            }
            if !r.suggested_kv.is_empty() {
                extra.push(format!(
                    "Suggested KV: {} @ {} context.",
                    r.suggested_kv,
                    fmt_num(r.suggested_context as i64)
                ));
            }
            if !extra.is_empty() {
                t.push(' ');
                t.push_str(&extra.join(" "));
            }
            if !r.notes.is_empty() {
                t.push('\n');
                t.push_str(&r.notes);
            }
            if r.downloadable {
                t.push_str(&format!("\nDownload source: huggingface.co/{}", r.repo));
            }
            t
        }
    };
    let tw = ws(&text);
    SendMessageW(detail, WM_SETTEXT, 0, tw.as_ptr() as LPARAM);
    let can_dl = row.as_ref().map(|r| r.downloadable).unwrap_or(false);
    EnableWindow(get_ctrl(app.pages[TAB_MODELS], IDC_LIB_DOWNLOAD), if can_dl { 1 } else { 0 });
}

unsafe fn download_selected(app: &mut App) {
    if app.busy || app.dl.is_some() {
        return;
    }
    let idx = match app.lib_sel {
        Some(i) => i,
        None => {
            msg_warn(app.hwnd, "Select a model pack first.");
            return;
        }
    };
    let rows: Vec<LibraryRow> = app
        .lib
        .iter()
        .filter(|r| !app.lib_only_fit || !r.fit.starts_with("No"))
        .cloned()
        .collect();
    let row = match rows.get(idx) {
        Some(r) => r.clone(),
        None => return,
    };
    if !row.downloadable || row.repo.is_empty() || row.file.is_empty() {
        msg_warn(app.hwnd, "This pack cannot be downloaded (no Hugging Face repository listed).");
        return;
    }
    if row.installed {
        msg_info(app.hwnd, "This model is already installed.", "Beacon");
        return;
    }
    let downloads = app.layout.downloads_dir();
    let _ = std::fs::create_dir_all(&downloads);
    let final_path = downloads.join(&row.file);
    let part = downloads.join(format!("{}.part", row.file));
    if final_path.is_file() {
        msg_info(app.hwnd, &format!("Already downloaded:\n{}", final_path.display()), "Beacon");
        return;
    }
    let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    let total = row.size_gib.map(|g| (g * 1024.0 * 1024.0 * 1024.0) as u64);
    if have > 0 {
        let total_s = total.map(fmt_bytes).unwrap_or_else(|| "?".to_string());
        if !msg_confirm(app.hwnd, &format!("A partial download exists ({} of {}). Resume?", fmt_bytes(have), total_s), "Beacon") {
            return;
        }
    }
    let url = hf_resolve_url(&row.repo, &row.file);
    match downloads::start(&url, part.clone(), total) {
        Ok(dl) => {
            app.dl = Some(dl.clone());
            app.dl_dest = Some(final_path);
            app.dl_kind = DlKind::Model;
            app.busy = true;
            open_progress_dialog(app, &format!("Downloading {}", row.file));
            update_status_texts(app);
        }
        Err(e) => {
            app.last_msg = e.clone();
            update_status_texts(app);
            msg_error(app.hwnd, &e);
        }
    }
}

unsafe fn install_selected_download(app: &mut App) {
    let downloads = app.layout.downloads_dir();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&downloads) {
        candidates = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().map(|x| x == "basalt").unwrap_or(false))
            .collect();
    }
    candidates.sort();
    if candidates.is_empty() {
        msg_info(app.hwnd, "No completed .basalt downloads in the downloads folder.", "Beacon");
        return;
    }
    let src = candidates[0].clone();
    let dest_dir = app.layout.models_dir();
    let _ = std::fs::create_dir_all(&dest_dir);
    let dest = dest_dir.join(src.file_name().unwrap());
    if dest.exists() {
        msg_error(app.hwnd, &format!("A model with that name already exists:\n{}", dest.display()));
        return;
    }
    if !msg_confirm(app.hwnd, &format!("Move {} into the models folder?", src.display()), "Beacon") {
        return;
    }
    let result: std::io::Result<()> = std::fs::rename(&src, &dest).or_else(|_| {
        std::fs::copy(&src, &dest)?;
        std::fs::remove_file(&src)?;
        Ok(())
    });
    match result {
        Ok(()) => {
            log_line(&app.layout, &format!("Installed download to models: {}", dest.display()));
            app.last_msg = format!("Installed {}", dest.file_name().unwrap_or_default().to_string_lossy());
            update_status_texts(app);
            refresh_library(app);
        }
        Err(e) => {
            app.last_msg = format!("Install failed: {e}");
            update_status_texts(app);
            msg_error(app.hwnd, &format!("Failed to move the download: {e}"));
        }
    }
}

// ---------------------------------------------------------------- versions UI

unsafe fn clean_up_releases(app: &mut App) {
    if app.busy {
        return;
    }
    let keep = active_release(&app.layout).map(|r| r.dir);
    let prompt = match &keep {
        Some(d) => format!(
            "Remove older release folders now?\n\nKeeping the active release:\n{}\n\nOnly provably safe folders are removed; anything doubtful is kept and reported with a reason.",
            d.display()
        ),
        None => "No release is currently active.\n\nRemove older release folders now?\n\nOnly provably safe folders are removed; anything doubtful is kept and reported with a reason.".to_string(),
    };
    if !msg_confirm(app.hwnd, &prompt, "Clean up old releases?") {
        return;
    }
    let keep_dir = keep.unwrap_or_else(|| app.layout.releases_dir());
    let layout = app.layout.clone();
    app.busy = true;
    app.last_msg = "Cleaning up old releases…".into();
    update_status_texts(app);
    spawn_worker(app.hwnd, move || {
        WorkerResult::CleanupReport {
            report: cleanup_old_releases(&layout, &keep_dir),
        }
    });
}

unsafe fn refresh_releases(app: &mut App) {
    let layout = app.layout.clone();
    spawn_worker(app.hwnd, move || {
        let rels = list_releases(&layout);
        WorkerResult::Releases { rels }
    });
}

unsafe fn fill_versions_list(app: &mut App) {
    let list = get_ctrl(app.pages[TAB_VERSIONS], IDC_VER_LIST);
    if list.is_null() {
        return;
    }
    SendMessageW(list, LVM_DELETEALLITEMS, 0, 0);
    let current = active_release(&app.layout);
    for (i, rel) in app.releases.iter().enumerate() {
        let is_active = current.as_ref().map(|c| c.dir == rel.dir).unwrap_or(false);
        let cells = [
            rel.tag.clone(),
            if rel.complete() { "complete".to_string() } else { "incomplete".to_string() },
            if is_active { "●".to_string() } else { String::new() },
            rel.dir.to_string_lossy().into_owned(),
        ];
        let mut item = LVITEMW {
            mask: LVIF_TEXT,
            iItem: i as i32,
            iSubItem: 0,
            ..std::mem::zeroed()
        };
        let t0 = ws(&cells[0]);
        item.pszText = t0.as_ptr() as *mut u16;
        SendMessageW(list, LVM_INSERTITEMW, i as usize, &mut item as *mut _ as LPARAM);
        for (sub, text) in cells.iter().enumerate().skip(1) {
            let mut item = LVITEMW {
                mask: LVIF_TEXT,
                iItem: i as i32,
                iSubItem: sub as i32,
                ..std::mem::zeroed()
            };
            let t = ws(text);
            item.pszText = t.as_ptr() as *mut u16;
            SendMessageW(list, LVM_SETITEMW, 0, &mut item as *mut _ as LPARAM);
        }
    }
    let info = get_ctrl(app.pages[TAB_VERSIONS], IDC_VER_INFO);
    let txt = match &current {
        Some(c) => format!("Active release: {}  ·  {} installed", c.tag, app.releases.len()),
        None => format!("No active release (flat root install or none). {} folders found.", app.releases.len()),
    };
    let t = ws(&txt);
    SendMessageW(info, WM_SETTEXT, 0, t.as_ptr() as LPARAM);
}

unsafe fn activate_selected_release(app: &mut App) {
    let idx = match app.rel_sel {
        Some(i) => i,
        None => {
            msg_warn(app.hwnd, "Select a release first.");
            return;
        }
    };
    let rel = match app.releases.get(idx) {
        Some(r) => r.clone(),
        None => return,
    };
    if !rel.complete() {
        msg_error(app.hwnd, &format!("{} is incomplete; refusing to activate.", rel.tag));
        return;
    }
    let st = basalt_status();
    if st.running {
        msg_error(app.hwnd, "Basalt is running. Stop it before switching versions.");
        return;
    }
    if !msg_confirm(app.hwnd, &format!("Switch the active release to {}?", rel.tag), "Beacon") {
        return;
    }
    match switch_current(&app.layout, &rel.dir) {
        Ok(()) => {
            log_line(&app.layout, &format!("Switched active release to {}", rel.tag));
            app.last_msg = format!("Active release: {}", rel.tag);
            update_status_texts(app);
            refresh_releases(app);
        }
        Err(e) => {
            app.last_msg = e.clone();
            update_status_texts(app);
            msg_error(app.hwnd, &e);
        }
    }
}

unsafe fn check_for_updates(app: &mut App) {
    if app.busy {
        return;
    }
    app.busy = true;
    app.last_msg = "Checking GitHub for updates…".into();
    update_status_texts(app);
    let current_tag = active_release(&app.layout).map(|r| r.tag).unwrap_or_default();
    spawn_worker(app.hwnd, move || {
        match fetch_latest_release() {
            Ok(rel) => {
                let up_to_date = parse_version(&rel.tag)
                    .zip(parse_version(&current_tag))
                    .map(|(l, c)| l <= c)
                    .unwrap_or(false);
                WorkerResult::UpdateFound { rel, up_to_date }
            }
            Err(e) => WorkerResult::UpdateError { msg: e },
        }
    });
}

unsafe fn prompt_install_update(app: &mut App) {
    let rel = match app.pending_update.clone() {
        Some(r) => r,
        None => return,
    };
    let asset = match rel.windows_asset() {
        Some(a) => a.clone(),
        None => {
            msg_warn(app.hwnd, "The latest GitHub release has no Windows zip asset.");
            return;
        }
    };
    let sha = asset.sha256();
    if sha.is_empty() {
        if !msg_confirm(
            app.hwnd,
            &format!(
                "{} is available, but GitHub publishes no SHA-256 digest for it.\nInstall without integrity verification?",
                rel.tag
            ),
            "Beacon",
        ) {
            return;
        }
    } else if !msg_confirm(
        app.hwnd,
        &format!("{} is available. Download and install it now?", rel.tag),
        "Beacon",
    ) {
        return;
    }
    start_update_download(app, rel, asset, sha);
}

unsafe fn start_update_download(app: &mut App, rel: UpstreamRelease, asset: ReleaseAsset, sha: String) {
    let downloads = app.layout.downloads_dir();
    let _ = std::fs::create_dir_all(&downloads);
    let zip_path = downloads.join(format!("beacon-{}-windows.zip", rel.tag));
    let part = downloads.join(format!("beacon-{}-windows.zip.part", rel.tag));
    app.busy = true;
    match downloads::start(&asset.url, part.clone(), Some(asset.size)) {
        Ok(dl) => {
            app.dl = Some(dl.clone());
            app.dl_dest = Some(zip_path.clone());
            app.dl_kind = DlKind::Update;
            open_progress_dialog(app, &format!("Downloading {} …", rel.tag));
            let layout = app.layout.clone();
            let rel_tag = rel.tag.clone();
            let zip_final = zip_path.clone();
            let part_final = part.clone();
            std::thread::spawn(move || {
                let state = dl.wait();
                match state {
                    DlState::Done => {
                        let _ = std::fs::rename(&part_final, &zip_final);
                        match install_release_zip(&layout, &zip_final, &rel_tag, &sha, !sha.is_empty()) {
                            Ok(release) => {
                                let _ = std::fs::remove_file(&zip_final);
                                unsafe {
                                    post_result(
                                        main_hwnd(),
                                        WorkerResult::Info {
                                            msg: format!(
                                                "Installed {}. Old releases can be cleaned up on the Versions tab.",
                                                release.tag
                                            ),
                                        },
                                    );
                                }
                            }
                            Err(e) => {
                                unsafe {
                                    post_result(main_hwnd(), WorkerResult::UpdateError { msg: e });
                                }
                            }
                        }
                    }
                    _ => {
                        // Cancelled/Failed: tick_download already reported it.
                    }
                }
            });
            update_status_texts(app);
        }
        Err(e) => {
            app.busy = false;
            app.last_msg = e.clone();
            update_status_texts(app);
            msg_error(app.hwnd, &e);
        }
    }
}

unsafe fn tick_download(app: &mut App) {
    let dl = match app.dl.as_ref() {
        Some(d) => d,
        None => {
            if app.setup_mode && !app.progress_hwnd.is_null() {
                let stage = SETUP_STAGE.lock().map(|g| g.clone()).unwrap_or_default();
                if !stage.is_empty() {
                    let t = ws(&stage);
                    SendMessageW(GetDlgItem(app.progress_hwnd, 701), WM_SETTEXT, 0, t.as_ptr() as LPARAM);
                }
            }
            return;
        }
    };
    let state = dl.state();
    if !app.progress_hwnd.is_null() {
        let label = downloads::progress_label(dl);
        let t = ws(&label);
        SendMessageW(GetDlgItem(app.progress_hwnd, 701), WM_SETTEXT, 0, t.as_ptr() as LPARAM);
        let (done, total, _) = dl.progress();
        if let Some(t) = total {
            if t > 0 {
                let pct = ((done as f64 / t as f64) * 100.0) as i32;
                SendMessageW(GetDlgItem(app.progress_hwnd, 700), PBM_SETPOS, pct as usize, 0);
            }
        }
    }
    match state {
        DlState::Done => {
            if app.dl_kind == DlKind::Model {
                if let Some(dest) = app.dl_dest.clone() {
                    let part = app.dl.as_ref().unwrap().dest.clone();
                    let _ = std::fs::rename(&part, &dest);
                    app.dl = None;
                    app.dl_dest = None;
                    KillTimer(app.hwnd, TIMER_DL);
                    close_progress_dialog(app);
                    app.busy = false;
                    let name = dest.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
                    let msg = if msg_confirm(
                        app.hwnd,
                        &format!(
                            "Download complete: {name} ({})\n\nInstall it into the models folder now?",
                            fmt_bytes(size)
                        ),
                        "Install model",
                    ) {
                        install_download_file(app, &dest)
                    } else {
                        format!("Saved {name} in the downloads folder. Use 'Install selected download' to move it into models later.")
                    };
                    handle_worker_result(app, WorkerResult::Info { msg });
                    refresh_library(app);
                }
            }
            // Update kind: the update worker thread handles rename/install.
        }
        DlState::Cancelled => {
            app.dl = None;
            app.dl_dest = None;
            KillTimer(app.hwnd, TIMER_DL);
            close_progress_dialog(app);
            handle_worker_result(app, WorkerResult::Info {
                msg: "Download cancelled — the partial file is kept and the next attempt resumes.".into(),
            });
        }
        DlState::Failed(e) => {
            app.dl = None;
            app.dl_dest = None;
            KillTimer(app.hwnd, TIMER_DL);
            close_progress_dialog(app);
            handle_worker_result(app, WorkerResult::UpdateError { msg: e });
        }
        DlState::Running => {}
    }
}

// ---------------------------------------------------------------- models: delete / import

/// Move a completed `.basalt` download into the models folder.
fn install_download_file(app: &mut App, src: &Path) -> String {
    let dest_dir = app.layout.models_dir();
    let _ = std::fs::create_dir_all(&dest_dir);
    let dest = dest_dir.join(src.file_name().unwrap_or_default());
    if dest.exists() {
        return format!("A model with that name already exists: {}", dest.display());
    }
    let result: std::io::Result<()> = std::fs::rename(src, &dest).or_else(|_| {
        std::fs::copy(src, &dest)?;
        std::fs::remove_file(src)?;
        Ok(())
    });
    match result {
        Ok(()) => {
            log_line(&app.layout, &format!("Installed download to models: {}", dest.display()));
            format!("Installed {}", dest.file_name().unwrap_or_default().to_string_lossy())
        }
        Err(e) => format!("Install failed: {e}"),
    }
}

unsafe fn delete_selected_model(app: &mut App) {
    let rows: Vec<LibraryRow> = app
        .lib
        .iter()
        .filter(|r| !app.lib_only_fit || !r.fit.starts_with("No"))
        .cloned()
        .collect();
    let row = match app.lib_sel.and_then(|i| rows.get(i).cloned()) {
        Some(r) => r,
        None => {
            msg_warn(app.hwnd, "Select an installed model in the list first.");
            return;
        }
    };
    let path = match &row.installed_path {
        Some(p) if row.installed => p.clone(),
        _ => {
            msg_warn(app.hwnd, "The selected row is not an installed model file. Installed models show 'yes' in the Installed column.");
            return;
        }
    };
    if basalt_status().running {
        msg_error(app.hwnd, "Basalt is running. Stop it before deleting a model file.");
        return;
    }
    let size = std::fs::metadata(&path).map(|m| fmt_bytes(m.len())).unwrap_or_default();
    if !msg_confirm(
        app.hwnd,
        &format!(
            "Delete {} ({size})?\n\nThis permanently removes the model file from the models folder.\n{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            path.display()
        ),
        "Delete model",
    ) {
        return;
    }
    match std::fs::remove_file(long_path(&path)) {
        Ok(()) => {
            log_line(&app.layout, &format!("Deleted model {}", path.display()));
            app.last_msg = format!("Deleted {}", path.file_name().unwrap_or_default().to_string_lossy());
            update_status_texts(app);
            app.lib_sel = None;
            refresh_library(app);
        }
        Err(e) => {
            app.last_msg = format!("Delete failed: {e}");
            update_status_texts(app);
            msg_error(app.hwnd, &format!("Could not delete {}: {e}", path.display()));
        }
    }
}

unsafe fn import_models_from_folder(app: &mut App) {
    if app.busy {
        return;
    }
    let folder = match pick_folder(app.hwnd, "Choose a folder containing .basalt model files") {
        Some(f) => PathBuf::from(f),
        None => return,
    };
    let mut files: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&folder) {
        files = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_file() && p.extension().map(|e| e == "basalt").unwrap_or(false))
            .collect();
    }
    files.sort();
    let dest_dir = app.layout.models_dir();
    let _ = std::fs::create_dir_all(&dest_dir);
    let to_copy: Vec<PathBuf> = files
        .into_iter()
        .filter(|p| !dest_dir.join(p.file_name().unwrap_or_default()).exists())
        .collect();
    if to_copy.is_empty() {
        msg_info(app.hwnd, "No new .basalt files to import from that folder (they are already installed or the folder has none).", "Import models");
        return;
    }
    let total: u64 = to_copy.iter().filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len())).sum();
    if !msg_confirm(
        app.hwnd,
        &format!(
            "Copy {} model file(s) ({}) into the models folder?\n\nFrom: {}\nTo:   {}",
            to_copy.len(),
            fmt_bytes(total),
            folder.display(),
            dest_dir.display()
        ),
        "Import models",
    ) {
        return;
    }
    app.busy = true;
    app.last_msg = "Importing models…".into();
    update_status_texts(app);
    open_setup_dialog(app, "Importing models");
    let layout = app.layout.clone();
    spawn_worker(app.hwnd, move || {
        let stage = |s: &str| {
            if let Ok(mut g) = SETUP_STAGE.lock() {
                *g = s.to_string();
            }
        };
        let dest_dir = layout.models_dir();
        let _ = std::fs::create_dir_all(&dest_dir);
        let mut copied = 0usize;
        let mut copied_bytes = 0u64;
        let n = to_copy.len();
        for (i, src) in to_copy.iter().enumerate() {
            let name = src.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let dest = dest_dir.join(&name);
            match copy_file_with_progress(src, &dest, &|frac, done, total| {
                stage(&format!(
                    "Copying {} ({}/{}) — {} / {} ({:.0}%)",
                    name, i + 1, n, fmt_bytes(done), fmt_bytes(total), frac * 100.0
                ));
            }) {
                Ok(sz) => {
                    copied += 1;
                    copied_bytes += sz;
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&dest);
                    return WorkerResult::Setup {
                        msg: format!("Import failed while copying {}: {e}", src.display()),
                        err: true,
                    };
                }
            }
        }
        WorkerResult::Setup {
            msg: format!("Imported {copied} model(s) ({}) into the models folder.", fmt_bytes(copied_bytes)),
            err: false,
        }
    });
}

/// Copy one file in chunks, reporting progress.
pub fn copy_file_with_progress(
    src: &Path,
    dest: &Path,
    stage: &dyn Fn(f64, u64, u64),
) -> Result<u64, String> {
    use std::io::{Read, Write};
    let mut fin = std::fs::File::open(src).map_err(|e| e.to_string())?;
    let total = fin.metadata().map(|m| m.len()).unwrap_or(0);
    let mut fout = std::fs::File::create(dest).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 8 * 1024 * 1024];
    let mut done = 0u64;
    let mut last_report = 0u64;
    loop {
        let n = fin.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        fout.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        done += n as u64;
        if done - last_report >= 64 * 1024 * 1024 || done == total {
            last_report = done;
            stage(if total > 0 { done as f64 / total as f64 } else { 0.0 }, done, total);
        }
    }
    let _ = fout.sync_all();
    Ok(done)
}

// ---------------------------------------------------------------- SearXNG management

static SETUP_STAGE: Mutex<String> = Mutex::new(String::new());

unsafe fn open_setup_dialog(app: &mut App, title: &str) {
    app.setup_mode = true;
    if let Ok(mut g) = SETUP_STAGE.lock() {
        g.clear();
    }
    open_progress_dialog_ex(app, title, false);
}

/// What is still missing for a complete setup (None when complete).
fn setup_hint(layout: &Layout) -> Option<String> {
    let mut missing: Vec<String> = Vec::new();
    if active_release(layout).map(|r| !r.complete()).unwrap_or(true) {
        missing.push("• Basalt engine — open the Engine tab and click 'Check for updates' to download the latest release.".into());
    }
    if installed_models(layout).is_empty() {
        missing.push("• Models — open the Models tab, then 'Import from folder…' or download a pack from the catalog.".into());
    }
    if !searxng::is_installed(layout) {
        missing.push("• SearXNG search — open the Search tab and click 'Install SearXNG'.".into());
    }
    if missing.is_empty() {
        None
    } else {
        Some(format!(
            "Welcome to Beacon!\n\nEverything lives in this folder, so you can copy the whole folder to another PC at any time.\n\nStill to set up:\n{}",
            missing.join("\n")
        ))
    }
}

unsafe fn refresh_search_info(app: &mut App) {
    let info = get_ctrl(app.pages[TAB_SEARCH], IDC_SRX_INFO);
    let detail = get_ctrl(app.pages[TAB_SEARCH], IDC_SRX_DETAIL);
    let installed = searxng::is_installed(&app.layout);
    let ver = searxng::installed_version(&app.layout);
    let st = searxng_status();
    let head = if installed {
        let v = match &ver {
            Some(v) => format!(
                "commit {} ({})",
                v.short(),
                v.date.get(..10).unwrap_or(&v.date)
            ),
            None => "source + runtime installed".to_string(),
        };
        format!(
            "SearXNG: installed — {v}\nStatus: {}  ·  Web UI http://127.0.0.1:{SEARXNG_PORT}",
            if st.running {
                format!("running (PID {})", st.pid.unwrap_or_default())
            } else {
                "stopped".to_string()
            }
        )
    } else {
        "SearXNG: not installed yet.\nClick 'Install SearXNG' to download it (source + a self-contained Python runtime, ~150 MB, no system Python needed).".to_string()
    };
    if !info.is_null() {
        let t = ws(&head);
        SendMessageW(info, WM_SETTEXT, 0, t.as_ptr() as LPARAM);
    }
    let install = get_ctrl(app.pages[TAB_SEARCH], IDC_SRX_INSTALL);
    if !install.is_null() {
        let label = if installed { "Update SearXNG" } else { "Install SearXNG" };
        let t = ws(label);
        SendMessageW(install, WM_SETTEXT, 0, t.as_ptr() as LPARAM);
    }
    let body = format!(
        "SearXNG is the local metasearch server used as the web-search tool by Pi and other agents.\n\n\
SearXNG lives entirely inside this folder:\n  source:   {app}\n  runtime:  {rt}  (Python {py} embedded, pip deps inside)\n  settings: {st}\n\n\
Search endpoint (JSON): http://127.0.0.1:{port}/search?format=json\n\
Web UI:                 http://127.0.0.1:{port}\n\n\
How it works:\n  • 'Install SearXNG' downloads the latest source from GitHub (searxng/searxng) and the Windows embeddable Python runtime, then installs the Python dependencies into the runtime. No system Python is required, so the folder stays portable.\n  • 'Update SearXNG' replaces the source with the newest GitHub commit and refreshes the dependencies. settings.yml is never overwritten.\n  • 'Repair dependencies' re-runs 'pip install -r requirements.txt'.\n  • 'Edit settings.yml' opens the config (port, engines, limiter, secret_key). Restart SearXNG after editing.\n  • 'Check for updates' compares the installed commit with the latest commit on GitHub.",
        app = app.layout.searxng_app().display(),
        rt = app.layout.searxng_runtime().display(),
        st = app.layout.searxng_settings().display(),
        py = searxng::PYTHON_EMBED_VERSION,
        port = SEARXNG_PORT,
    );
    if !detail.is_null() {
        let t = ws(&body);
        SendMessageW(detail, WM_SETTEXT, 0, t.as_ptr() as LPARAM);
    }
}

unsafe fn start_searxng_install(app: &mut App, ver: Option<SearxVersion>) {
    if app.busy {
        return;
    }
    if searxng_status().running {
        msg_error(app.hwnd, "SearXNG is running. Stop it before installing or updating.");
        return;
    }
    app.busy = true;
    app.last_msg = "Setting up SearXNG…".into();
    update_status_texts(app);
    open_setup_dialog(app, "SearXNG setup");
    let layout = app.layout.clone();
    spawn_worker(app.hwnd, move || {
        let stage = |s: &str| {
            if let Ok(mut g) = SETUP_STAGE.lock() {
                *g = s.to_string();
            }
        };
        let res = (|| -> Result<String, String> {
            let v = match ver {
                Some(v) => v,
                None => {
                    stage("Checking the latest SearXNG version on GitHub …");
                    searxng::fetch_latest_commit()?
                }
            };
            searxng::install_or_update(&layout, &v, &stage)
        })();
        match res {
            Ok(msg) => WorkerResult::Setup { msg, err: false },
            Err(e) => WorkerResult::Setup { msg: e, err: true },
        }
    });
}

unsafe fn check_searxng_updates(app: &mut App) {
    if app.busy {
        return;
    }
    app.busy = true;
    app.last_msg = "Checking GitHub for the latest SearXNG commit…".into();
    update_status_texts(app);
    let layout = app.layout.clone();
    spawn_worker(app.hwnd, move || match searxng::fetch_latest_commit() {
        Ok(latest) => {
            let up_to_date = searxng::installed_version(&layout)
                .map(|v| v.commit == latest.commit)
                .unwrap_or(false);
            WorkerResult::SearxCheck { latest, up_to_date }
        }
        Err(e) => WorkerResult::UpdateError { msg: e },
    });
}

unsafe fn repair_searxng_deps(app: &mut App) {
    if app.busy {
        return;
    }
    if !app.layout.searxng_app().join("requirements.txt").is_file() {
        msg_info(app.hwnd, "SearXNG source is not installed yet. Click 'Install SearXNG' first.", "Beacon");
        return;
    }
    if searxng_status().running {
        msg_error(app.hwnd, "SearXNG is running. Stop it before changing its dependencies.");
        return;
    }
    app.busy = true;
    app.last_msg = "Repairing SearXNG dependencies…".into();
    update_status_texts(app);
    open_setup_dialog(app, "SearXNG dependencies");
    let layout = app.layout.clone();
    spawn_worker(app.hwnd, move || {
        let stage = |s: &str| {
            if let Ok(mut g) = SETUP_STAGE.lock() {
                *g = s.to_string();
            }
        };
        match searxng::repair_dependencies(&layout, &stage) {
            Ok(msg) => WorkerResult::Setup { msg, err: false },
            Err(e) => WorkerResult::Setup { msg: e, err: true },
        }
    });
}

// ---------------------------------------------------------------- dialogs

struct ProgressDialogData {
    title: String,
    cancel: bool,
}
static PROGRESS_DATA: Mutex<Option<ProgressDialogData>> = Mutex::new(None);

unsafe fn open_progress_dialog(app: &mut App, title: &str) {
    open_progress_dialog_ex(app, title, true);
}

unsafe fn open_progress_dialog_ex(app: &mut App, title: &str, cancel: bool) {
    let hinst = GetModuleHandleW(std::ptr::null());
    let class = ws("BeaconProgressClass");
    let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpszClassName: class.as_ptr(),
        lpfnWndProc: Some(progress_proc),
        hInstance: hinst,
        ..std::mem::zeroed()
    };
    RegisterClassExW(&wc);
    *PROGRESS_DATA.lock().unwrap() = Some(ProgressDialogData { title: title.to_string(), cancel });
    let t = ws(title);
    let hwnd = CreateWindowExW(
        WS_EX_DLGMODALFRAME,
        class.as_ptr(),
        t.as_ptr(),
        WS_POPUP | WS_VISIBLE,
        CW_USEDEFAULT, CW_USEDEFAULT, 440, 150,
        app.hwnd, 88 as HMENU, hinst, std::ptr::null(),
    );
    app.progress_hwnd = hwnd;
    EnableWindow(app.hwnd, 0);
    SetTimer(app.hwnd, TIMER_DL, 250, None);
}

unsafe fn close_progress_dialog(app: &mut App) {
    app.setup_mode = false;
    KillTimer(app.hwnd, TIMER_DL);
    if !app.progress_hwnd.is_null() {
        DestroyWindow(app.progress_hwnd);
        app.progress_hwnd = std::ptr::null_mut();
    }
    EnableWindow(app.hwnd, 1);
    SetForegroundWindow(app.hwnd);
}

unsafe extern "system" fn progress_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let hinst = GetModuleHandleW(std::ptr::null());
            let (title, has_cancel) = PROGRESS_DATA
                .lock()
                .unwrap()
                .as_ref()
                .map(|d| (d.title.clone(), d.cancel))
                .unwrap_or_default();
            let lbl = CreateWindowExW(
                0, ws("STATIC").as_ptr(), ws(&title).as_ptr(),
                WS_CHILD | WS_VISIBLE,
                12, 12, 416, 20, hwnd, 701 as HMENU, hinst, std::ptr::null(),
            );
            set_font(lbl, 12);
            let _bar = CreateWindowExW(
                0, ws("msctls_progress32").as_ptr(), std::ptr::null(),
                WS_CHILD | WS_VISIBLE,
                12, 40, 416, 22, hwnd, 700 as HMENU, hinst, std::ptr::null(),
            );
            let cancel = CreateWindowExW(
                0, ws("BUTTON").as_ptr(), ws("Cancel").as_ptr(),
                WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32,
                320, 84, 108, 32, hwnd, 702 as HMENU, hinst, std::ptr::null(),
            );
            set_font(cancel, 12);
            if !has_cancel {
                ShowWindow(cancel, SW_HIDE);
            }
            0
        }
        WM_COMMAND => {
            if (wparam & 0xFFFF) as u32 == 702 {
                let app_ptr = GetWindowLongPtrW(GetParent(hwnd), GWLP_USERDATA) as *mut App;
                if !app_ptr.is_null() {
                    if let Some(dl) = (&*app_ptr).dl.as_ref() {
                        dl.cancel();
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            let app_ptr = GetWindowLongPtrW(GetParent(hwnd), GWLP_USERDATA) as *mut App;
            if !app_ptr.is_null() {
                if let Some(dl) = (&*app_ptr).dl.as_ref() {
                    dl.cancel();
                }
            }
            DestroyWindow(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[derive(Clone)]
struct InputData {
    prompt: String,
    default: String,
}
static INPUT_DATA: Mutex<Option<InputData>> = Mutex::new(None);

unsafe extern "system" fn input_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let hinst = GetModuleHandleW(std::ptr::null());
            let data = INPUT_DATA.lock().unwrap().clone();
            let (prompt, default) = data.map(|d| (d.prompt, d.default)).unwrap_or_default();
            let lbl = CreateWindowExW(
                0, ws("STATIC").as_ptr(), ws(&prompt).as_ptr(),
                WS_CHILD | WS_VISIBLE,
                12, 12, 376, 20, hwnd, 801 as HMENU, hinst, std::ptr::null(),
            );
            set_font(lbl, 12);
            let edit = CreateWindowExW(
                0, ws("EDIT").as_ptr(), ws(&default).as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                12, 38, 376, 26, hwnd, 802 as HMENU, hinst, std::ptr::null(),
            );
            set_font(edit, 12);
            let ok = CreateWindowExW(
                0, ws("BUTTON").as_ptr(), ws("OK").as_ptr(),
                WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32 | BS_DEFPUSHBUTTON as u32,
                180, 76, 90, 30, hwnd, 803 as HMENU, hinst, std::ptr::null(),
            );
            let cancel = CreateWindowExW(
                0, ws("BUTTON").as_ptr(), ws("Cancel").as_ptr(),
                WS_CHILD | WS_VISIBLE | BS_PUSHBUTTON as u32,
                280, 76, 90, 30, hwnd, 804 as HMENU, hinst, std::ptr::null(),
            );
            set_font(ok, 12);
            set_font(cancel, 12);
            let _ = SetFocus(edit);
            0
        }
        WM_COMMAND => {
            let id = (wparam & 0xFFFF) as u32;
            if id == 803 {
                let edit = GetDlgItem(hwnd, 802);
                let mut buf = vec![0u16; 512];
                let n = SendMessageW(edit, WM_GETTEXT, buf.len() as usize, buf.as_mut_ptr() as LPARAM) as usize;
                let text = String::from_utf16_lossy(&buf[..n]);
                *INPUT_RESULT.lock().unwrap() = Some(text);
                DestroyWindow(hwnd);
            } else if id == 804 {
                *INPUT_RESULT.lock().unwrap() = None;
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            *INPUT_RESULT.lock().unwrap() = None;
            DestroyWindow(hwnd);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn input_box(parent: HWND, title: &str, prompt: &str, default: &str) -> Option<String> {
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class = ws("BeaconInputClass");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpszClassName: class.as_ptr(),
            lpfnWndProc: Some(input_proc),
            hInstance: hinst,
            ..std::mem::zeroed()
        };
        RegisterClassExW(&wc);
        *INPUT_DATA.lock().unwrap() = Some(InputData {
            prompt: prompt.to_string(),
            default: default.to_string(),
        });
        let t = ws(title);
        let hwnd = CreateWindowExW(
            WS_EX_DLGMODALFRAME,
            class.as_ptr(),
            t.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            CW_USEDEFAULT, CW_USEDEFAULT, 400, 120,
            parent, 87 as HMENU, hinst, std::ptr::null(),
        );
        EnableWindow(parent, 0);
        let mut pr: RECT = std::mem::zeroed();
        GetWindowRect(parent, &mut pr);
        let x = pr.left + ((pr.right - pr.left) - 400) / 2;
        let y = pr.top + ((pr.bottom - pr.top) - 120) / 2;
        MoveWindow(hwnd, x.max(0), y.max(0), 400, 120, 1);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            if IsWindow(hwnd) == 0 {
                break;
            }
        }
        EnableWindow(parent, 1);
        SetForegroundWindow(parent);
        INPUT_RESULT.lock().unwrap().take()
    }
}

