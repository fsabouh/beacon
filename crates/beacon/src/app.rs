//! Beacon application: egui/eframe (glow) UI + orchestration.
//! All non-UI logic lives in core.rs / searxng.rs / github.rs / downloads.rs.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Layout as UiLayout, Margin, RichText, Stroke, StrokeKind};
use egui_extras::{Column, TableBuilder};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use windows_sys::Win32::Foundation::{BOOL, CloseHandle, HANDLE, HWND, LPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use beacon_ui::theme;
use beacon_ui::*;

use crate::core::*;
use crate::downloads::{self, Download, DlState};
use crate::gateway::{
    self, Check, CheckState, GatewayStatus, KeyEntry, ProbeReport, GATEWAY_LOCAL,
};
use crate::github::*;
use crate::searxng::{self, SearxVersion};
use crate::win32::{self, TrayCmd, TrayHandle};

// ---------------------------------------------------------------- constants

const TAB_OVERVIEW: usize = 0;
const TAB_LAUNCH: usize = 1;
const TAB_MODELS: usize = 2;
const TAB_VERSIONS: usize = 3;
const TAB_SEARCH: usize = 4;
const TAB_LOGS: usize = 5;
const TAB_GATEWAY: usize = 6;
const TAB_COUNT: usize = 7;

const TAB_NAMES: [&str; 7] = ["Overview", "Launch", "Models", "Engine", "Search", "Logs", "Gateway"];
const TAB_SUBS: [&str; 7] = [
    "Services, hardware and quick launch",
    "Presets and launch configuration",
    "Model catalogue and downloads",
    "Basalt engine releases",
    "SearXNG metasearch server",
    "Live service logs",
    "Embedded gateway, keys and connection test",
];

const LOG_SOURCES: [(&str, fn(&Layout) -> PathBuf); 4] = [
    ("Basalt engine", |l| l.basalt_log()),
    ("SearXNG", |l| l.searxng_log()),
    ("SearXNG errors", |l| l.searxng_err_log()),
    ("Beacon launcher", |l| l.launcher_log()),
];

const REASONS: [&str; 6] = ["(default)", "none", "minimal", "low", "medium", "high"];

// ---------------------------------------------------------------- palette

const fn rgb(bgr: u32) -> Color32 {
    Color32::from_rgb((bgr & 0xFF) as u8, ((bgr >> 8) & 0xFF) as u8, ((bgr >> 16) & 0xFF) as u8)
}

const BG: Color32 = rgb(theme::BG);
const PANEL: Color32 = rgb(theme::PANEL);
const CARD: Color32 = rgb(theme::CARD);
const CARD_BORDER: Color32 = rgb(theme::CARD_BORDER);
const TEXT: Color32 = rgb(theme::TEXT);
const TEXT_DIM: Color32 = rgb(theme::TEXT_DIM);
const ACCENT: Color32 = rgb(theme::ACCENT);
const GREEN: Color32 = rgb(theme::GREEN);
const RED: Color32 = rgb(theme::RED);
const YELLOW: Color32 = rgb(theme::YELLOW);
const HOVER: Color32 = rgb(theme::HOVER);
const INPUT_BG: Color32 = rgb(theme::INPUT_BG);
const ACCENT_SOFT: Color32 = rgb(theme::ACCENT_SOFT);
const ACCENT_HOVER: Color32 = rgb(theme::ACCENT_HOVER);
const ACCENT_PRESSED: Color32 = rgb(theme::ACCENT_PRESSED);
const ACCENT_TEXT: Color32 = rgb(theme::ACCENT_TEXT);
const BTN_BG: Color32 = rgb(theme::BTN_BG);
const BTN_HOVER: Color32 = rgb(theme::BTN_HOVER);
const BTN_PRESSED: Color32 = rgb(theme::BTN_PRESSED);
const BTN_BORDER: Color32 = rgb(theme::BTN_BORDER);
const ROW_ALT: Color32 = rgb(theme::ROW_ALT);

fn bold_family() -> FontFamily {
    FontFamily::Name("bold".into())
}
fn f_bold(size: f32) -> FontId {
    FontId::new(size, bold_family())
}
fn f_body(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}
fn f_mono(size: f32) -> FontId {
    FontId::new(size, FontFamily::Monospace)
}

// ---------------------------------------------------------------- worker results / actions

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
    /// Silent Pi sync (auto, while a server is already running) — updates the
    /// status line without a modal dialog.
    PiSynced { msg: String, id: String, ctx: u64, pi_ctx: Option<u64> },
    /// Live snapshot of what Basalt is serving (`/v1/models` + `/props` + `/health`).
    Served { info: Option<ServedModel> },
    Info { msg: String },
    Hw { hw: Hardware },
    Setup { msg: String, err: bool },
    SearxCheck { latest: SearxVersion, up_to_date: bool },
    GwStatus { st: GatewayStatus },
    GwProbe { report: ProbeReport },
    GwDone { msg: String, err: bool },
}

#[derive(Clone, Copy, PartialEq)]
pub enum DlKind {
    Model,
    Update,
}

#[derive(Clone, Copy, PartialEq)]
enum MsgKind {
    Info,
    Warn,
    Error,
}

#[derive(Clone)]
enum PendingAction {
    DeletePreset(usize),
    SavePresetAs,
    StartModelDownload {
        url: String,
        part: PathBuf,
        final_path: PathBuf,
        total: Option<u64>,
        file: String,
    },
    InstallDownload(PathBuf),
    KeepDownload(PathBuf),
    InstallSelectedDownload(PathBuf),
    DeleteModel(PathBuf),
    ActivateRelease(PathBuf, String),
    CleanupReleases,
    ImportModels { files: Vec<PathBuf>, total: u64 },
    InstallUpdate(UpstreamRelease),
    SearxInstall(SearxVersion),
    LaunchBasalt(PathBuf),
    /// Kill a server process (used for instances that were started outside
    /// Beacon) after the user confirmed it.
    StopProcess {
        name: String,
        pid: u32,
        expect: Vec<String>,
    },
    GwRevokeKey(String),
    GwRestartGateway,
}

enum Dialog {
    Info {
        title: String,
        text: String,
        kind: MsgKind,
        on_ok: Option<PendingAction>,
    },
    Confirm {
        title: String,
        text: String,
        on_yes: PendingAction,
        on_no: Option<PendingAction>,
    },
    Input {
        title: String,
        prompt: String,
        value: String,
        on_ok: PendingAction,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum DialogOutcome {
    Ok,
    Cancel,
    Yes,
    No,
}

static SETUP_STAGE: Mutex<String> = Mutex::new(String::new());

// ---------------------------------------------------------------- fonts / style

fn setup_fonts_and_style(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
    let fdir = PathBuf::from(windir).join("Fonts");
    let mut prop = fonts
        .families
        .get(&FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();
    let mut bold_chain = prop.clone();
    if let Ok(b) = std::fs::read(fdir.join("segoeui.ttf")) {
        fonts
            .font_data
            .insert("segoe_ui".to_owned(), std::sync::Arc::new(egui::FontData::from_owned(b)));
        prop.insert(0, "segoe_ui".to_owned());
        bold_chain = prop.clone();
    }
    if let Ok(b) = std::fs::read(fdir.join("segoeuib.ttf")) {
        fonts.font_data.insert(
            "segoe_ui_bold".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(b)),
        );
        bold_chain.insert(0, "segoe_ui_bold".to_owned());
    }
    if let Ok(b) = std::fs::read(fdir.join("consola.ttf")) {
        fonts
            .font_data
            .insert("consola".to_owned(), std::sync::Arc::new(egui::FontData::from_owned(b)));
        let mono = fonts.families.entry(FontFamily::Monospace).or_default();
        mono.insert(0, "consola".to_owned());
    }
    fonts.families.insert(FontFamily::Proportional, prop);
    fonts.families.insert(bold_family(), bold_chain);
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (egui::TextStyle::Heading, f_bold(19.0)),
            (egui::TextStyle::Body, f_body(13.5)),
            (egui::TextStyle::Monospace, f_mono(11.5)),
            (egui::TextStyle::Button, f_body(12.5)),
            (egui::TextStyle::Small, f_body(11.0)),
        ]
        .into_iter()
        .collect();
        style.spacing.item_spacing = egui::vec2(8.0, 7.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.interact_size = egui::vec2(36.0, 28.0);
        style.spacing.combo_width = 180.0;
        style.spacing.scroll.floating = false;
        style.spacing.scroll.bar_width = 9.0;
        style.spacing.scroll.bar_inner_margin = 2.0;
        style.spacing.scroll.bar_outer_margin = 2.0;
        style.visuals = dark_visuals();
    });
}

fn dark_visuals() -> egui::Visuals {
    let mut v = egui::Visuals::dark();
    v.dark_mode = true;
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.window_stroke = Stroke::new(1.0, CARD_BORDER);
    v.window_corner_radius = CornerRadius::same(10);
    v.extreme_bg_color = INPUT_BG;
    v.text_edit_bg_color = Some(INPUT_BG);
    v.faint_bg_color = ROW_ALT;
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT;
    v.selection.stroke = Stroke::new(1.0, TEXT);
    v.widgets.noninteractive.bg_fill = CARD;
    v.widgets.noninteractive.weak_bg_fill = CARD;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD_BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(6);
    v.widgets.noninteractive.expansion = 0.0;
    v.widgets.inactive.bg_fill = BTN_BG;
    v.widgets.inactive.weak_bg_fill = BTN_BG;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, BTN_BORDER);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.inactive.corner_radius = CornerRadius::same(6);
    v.widgets.inactive.expansion = 0.0;
    v.widgets.hovered.bg_fill = BTN_HOVER;
    v.widgets.hovered.weak_bg_fill = BTN_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, BTN_BORDER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.hovered.corner_radius = CornerRadius::same(6);
    v.widgets.hovered.expansion = 0.0;
    v.widgets.active.bg_fill = BTN_PRESSED;
    v.widgets.active.weak_bg_fill = BTN_PRESSED;
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.active.corner_radius = CornerRadius::same(6);
    v.widgets.active.expansion = 0.0;
    v.widgets.open.bg_fill = BTN_HOVER;
    v.widgets.open.weak_bg_fill = BTN_HOVER;
    v.widgets.open.bg_stroke = Stroke::new(1.0, BTN_BORDER);
    v.widgets.open.fg_stroke = Stroke::new(1.0, TEXT);
    v.widgets.open.corner_radius = CornerRadius::same(6);
    v.widgets.open.expansion = 0.0;
    v
}

// ---------------------------------------------------------------- entry

pub fn run() {
    if !single_instance_guard() {
        focus_existing_window();
        std::process::exit(0);
    }
    win32::set_dpi_awareness();
    let layout = Layout::new();
    let settings = load_app_settings(&layout);
    if let Some(tag) = repair_current_link(&layout) {
        log_line(&layout, &format!("Repaired the 'current' link (folder moved/copied) -> {tag}"));
    }

    let ctx = egui::Context::default();
    setup_fonts_and_style(&ctx);
    let (tray_rx, tray) = win32::spawn_tray(
        &format!("{} {} — local model launcher", APP_NAME, APP_VERSION),
        ctx.clone(),
    );
    let start_visible = !(settings.start_minimized && tray.is_some());

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Beacon — local model launcher")
            .with_inner_size([1020.0, 700.0])
            .with_min_inner_size([900.0, 600.0])
            .with_app_id("Beacon")
            .with_icon(std::sync::Arc::new(win32::app_icon_data()))
            .with_visible(start_visible),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    let app_layout = layout.clone();
    let res = eframe::run_native_ext(
        "Beacon",
        options,
        Some(ctx),
        Box::new(move |cc| {
            Ok(Box::new(App::new(
                cc,
                app_layout,
                settings,
                tray_rx,
                tray,
            )) as Box<dyn eframe::App>)
        }),
    );
    let _ = res;
}

unsafe extern "system" fn enum_focus_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let mut buf = [0u16; 256];
    let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) as usize;
    if n > 0 {
        let title = String::from_utf16_lossy(&buf[..n]);
        if title.contains("local model launcher") {
            if IsWindowVisible(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
            *(lparam as *mut bool) = true;
            return 0;
        }
    }
    1
}

fn focus_existing_window() {
    unsafe {
        use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
        // Ask the running instance to show + focus its viewport (proper egui
        // viewport state, works even if the window started hidden in the tray).
        let ev_name = beacon_ui::ws("Local\\BeaconShowEvent");
        let ev = OpenEventW(EVENT_MODIFY_STATE, 0, ev_name.as_ptr());
        if !ev.is_null() {
            SetEvent(ev);
            CloseHandle(ev);
        }
        let mut found = false;
        EnumWindows(Some(enum_focus_window), &mut found as *mut bool as isize);
    }
}

// ---------------------------------------------------------------- App

pub struct App {
    layout: Layout,
    hwnd: isize,
    ctx: egui::Context,
    tx: Sender<WorkerResult>,
    rx: Receiver<WorkerResult>,
    tray_rx: Receiver<TrayCmd>,
    tray: Option<TrayHandle>,
    wake_rx: Receiver<()>,

    settings: AppSettings,
    presets: Vec<Preset>,
    sel_preset: Option<usize>,
    ov_preset: usize,
    hw: Hardware,
    lib: Vec<LibraryRow>,
    lib_only_fit: bool,
    lib_sel: Option<usize>,
    lib_filtering: bool,
    releases: Vec<Release>,
    rel_sel: Option<usize>,
    pending_update: Option<UpstreamRelease>,

    busy: bool,
    last_msg: String,
    warnings: String,
    tab: usize,

    bs: ServiceStatus,
    ss: ServiceStatus,
    served: Option<ServedModel>,
    /// Preset name matched to the served model (cached; refreshed with `served`).
    served_preset: Option<String>,
    served_inflight: bool,
    next_served: Instant,
    pi_synced: Option<(String, u64)>,
    pi_sync_inflight: bool,
    next_pi_sync: Instant,
    /// Context window Pi's models.json currently has for the served model id.
    pi_ctx: Option<u64>,
    /// Last preset launch Beacon recorded (cached; the card must not read the
    /// state file on every frame).
    last_launch: Option<ActiveLaunch>,
    autostart_on: bool,
    status_tick: u32,
    next_status: Instant,

    log_source: usize,
    log_cache: String,
    log_follow: bool,
    next_log: Instant,

    dl: Option<Download>,
    dl_dest: Option<PathBuf>,
    dl_kind: DlKind,
    setup_mode: bool,
    progress_title: String,
    next_dl: Instant,

    // Launch editor state
    ed_model: Option<usize>,
    model_list: Vec<String>,
    kv_formats: Vec<String>,
    ed_kv: usize,
    ed_reason: usize,
    ed_context: String,
    ed_temp: String,
    ed_topp: String,
    ed_topk: String,
    ed_maxrun: String,
    ed_ramres: String,
    ed_vramres: String,
    ed_resbudget: String,
    ed_fitmax: bool,

    // cached info text
    search_info: String,
    search_body: String,
    search_installed: bool,
    setup_hint: Option<String>,

    // Gateway tab state
    gw_status: Option<GatewayStatus>,
    gw_status_inflight: bool,
    next_gw_status: Instant,
    gw_busy: bool,
    gw_keys: Vec<KeyEntry>,
    gw_keys_err: Option<String>,
    gw_sel_key: Option<usize>,
    gw_new_name: String,
    gw_new_daily: String,
    gw_new_rpm: String,
    gw_form_err: Option<String>,
    gw_created: Option<(String, String)>,
    gw_test_key: String,
    gw_probe: Option<ProbeReport>,
    relay_cfg: crate::tunnel::RelayConfig,
    relay_port_buf: String,

    dialog: Option<Dialog>,
    input_focus_pending: bool,
    pending_hide: bool,
    exiting: bool,
    cleaned_up: bool,

    debug_state: bool,
    debug_rects: BTreeMap<String, [f32; 4]>,
}

impl App {
    fn new(
        cc: &eframe::CreationContext<'_>,
        layout: Layout,
        settings: AppSettings,
        tray_rx: Receiver<TrayCmd>,
        tray: Option<TrayHandle>,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        let mut hwnd: isize = 0;
        if let Ok(wh) = cc.window_handle() {
            if let RawWindowHandle::Win32(w) = wh.as_raw() {
                let h = w.hwnd.get() as HWND;
                hwnd = h as isize;
                unsafe {
                    win32::enable_dark_mode(h);
                }
            }
        }
        let (tx, rx) = mpsc::channel();
        let (wake_tx, wake_rx) = mpsc::channel::<()>();
        unsafe {
            use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject, INFINITE};
            let ev_name = beacon_ui::ws("Local\\BeaconShowEvent");
            let ev = CreateEventW(std::ptr::null(), 0, 0, ev_name.as_ptr());
            if !ev.is_null() {
                let ctx2 = ctx.clone();
                let ev_i = ev as isize;
                std::thread::spawn(move || loop {
                    let r = WaitForSingleObject(ev_i as HANDLE, INFINITE);
                    if r == 0 {
                        let _ = wake_tx.send(());
                        ctx2.request_repaint();
                    } else {
                        break;
                    }
                });
            }
        }
        let pending_hide = settings.start_minimized && tray.is_some();
        let kv_formats = all_kv_formats();
        let debug_state = std::env::var("BEACON_DEBUG_STATE").map(|v| v == "1").unwrap_or(false);
        let mut app = App {
            layout,
            hwnd,
            ctx,
            tx,
            rx,
            tray_rx,
            tray,
            wake_rx,
            settings,
            presets: Vec::new(),
            sel_preset: None,
            ov_preset: 0,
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
            // TEMP-DEV (revert): allow opening a specific tab for layout screenshots.
            tab: std::env::var("BEACON_TAB").ok().and_then(|v| v.parse().ok()).unwrap_or(TAB_OVERVIEW),
            bs: ServiceStatus { running: false, pid: None, image: String::new(), internal: false },
            ss: ServiceStatus { running: false, pid: None, image: String::new(), internal: false },
            served: None,
            served_preset: None,
            served_inflight: false,
            next_served: Instant::now(),
            pi_synced: None,
            pi_sync_inflight: false,
            next_pi_sync: Instant::now(),
            pi_ctx: None,
            last_launch: None,
            autostart_on: autostart_enabled(),
            status_tick: 0,
            next_status: Instant::now() + Duration::from_millis(1500),
            log_source: 0,
            log_cache: String::new(),
            log_follow: true,
            next_log: Instant::now(),
            dl: None,
            dl_dest: None,
            dl_kind: DlKind::Model,
            setup_mode: false,
            progress_title: String::new(),
            next_dl: Instant::now(),
            ed_model: None,
            model_list: Vec::new(),
            kv_formats,
            ed_kv: 0,
            ed_reason: 0,
            ed_context: String::new(),
            ed_temp: String::new(),
            ed_topp: String::new(),
            ed_topk: String::new(),
            ed_maxrun: String::new(),
            ed_ramres: String::new(),
            ed_vramres: String::new(),
            ed_resbudget: String::new(),
            ed_fitmax: false,
            search_info: String::new(),
            search_body: String::new(),
            search_installed: false,
            setup_hint: None,
            gw_status: None,
            gw_status_inflight: false,
            next_gw_status: Instant::now() + Duration::from_secs(5),
            gw_busy: false,
            gw_keys: Vec::new(),
            gw_keys_err: None,
            gw_sel_key: None,
            gw_new_name: String::new(),
            gw_new_daily: String::new(),
            gw_new_rpm: String::new(),
            gw_form_err: None,
            gw_created: None,
            gw_test_key: String::new(),
            gw_probe: None,
            relay_cfg: crate::tunnel::RelayConfig::default(),
            relay_port_buf: String::new(),
            dialog: None,
            input_focus_pending: false,
            pending_hide,
            exiting: false,
            cleaned_up: false,
            debug_state,
            debug_rects: BTreeMap::new(),
        };
        app.refresh_model_list();
        app.ed_model = if app.model_list.is_empty() { None } else { Some(0) };
        app.presets = load_presets(&app.layout);
        app.last_launch = load_active_launch(&app.layout);
        if !app.presets.is_empty() {
            app.select_preset(0);
        }
        app.update_status_cached();
        app.announce_external_instances();
        app.refresh_search_info();
        app.refresh_setup_hint();
        match gateway::ensure_config(&app.layout) {
            Ok(cfg) => match crate::embed_gateway::start(&cfg) {
                Ok(msg) => {
                    log_line(&app.layout, &format!("Startup: {msg}"));
                }
                Err(e) => {
                    let msg = format!("Embedded gateway failed to start: {e}");
                    log_line(&app.layout, &format!("Startup: {msg}"));
                    app.last_msg = msg;
                }
            },
            Err(e) => {
                let msg = format!("Gateway config error: {e}");
                log_line(&app.layout, &format!("Startup: {msg}"));
                app.last_msg = msg;
            }
        }
        {
            let dir = gateway::state_dir(&app.layout);
            let rp = crate::tunnel::ensure_config(&dir);
            app.relay_cfg = crate::tunnel::load_config(&rp);
            app.relay_port_buf = app.relay_cfg.port.to_string();
            if app.relay_cfg.enabled {
                if let Err(e) = app.apply_relay() {
                    let msg = format!("Public access failed to start: {e}");
                    log_line(&app.layout, &format!("Startup: {msg}"));
                    app.last_msg = msg;
                }
            }
        }
        if app.tab == TAB_GATEWAY {
            app.refresh_gw_keys();
            app.spawn_gw_status();
        }
        // initial async loads
        let layout = app.layout.clone();
        app.spawn_worker(move || WorkerResult::Hw { hw: detect_hardware(&layout) });
        app.refresh_library();
        app.refresh_releases();
        app
    }

    fn record(&mut self, key: &str, rect: egui::Rect) {
        if self.debug_state {
            self.debug_rects.insert(
                key.to_string(),
                [rect.min.x, rect.min.y, rect.width(), rect.height()],
            );
        }
    }

    fn spawn_worker<F>(&self, f: F)
    where
        F: FnOnce() -> WorkerResult + Send + 'static,
    {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let r = f();
            let _ = tx.send(r);
            ctx.request_repaint();
        });
    }

    fn update_status_cached(&mut self) {
        self.bs = basalt_status();
        self.ss = searxng_status();
    }

    /// At startup: look for servers already listening on our ports (started by
    /// hand, by a previous Beacon run, or by another tool). Beacon "hooks" into
    /// them — they count as running and their UI/API is usable — and tells the
    /// user instead of silently spawning a second copy.
    fn announce_external_instances(&mut self) {
        let mut lines: Vec<String> = Vec::new();
        let mut log: Vec<String> = Vec::new();
        for (name, st, port) in [
            ("Basalt", self.bs.clone(), BASALT_PORT),
            ("SearXNG", self.ss.clone(), SEARXNG_PORT),
        ] {
            if st.running && !st.internal {
                let pid = st.pid.unwrap_or_default();
                let who = if st.image.is_empty() {
                    String::new()
                } else {
                    format!(", {}", st.image)
                };
                lines.push(format!("  •  {name} — port {port}, PID {pid}{who}"));
                log.push(format!("{name} on port {port} (PID {pid}{who})"));
            }
        }
        if lines.is_empty() {
            return;
        }
        let text = format!(
            "Beacon found servers that were started outside of it:\n\n{}\n\nBeacon has attached to them: they are shown as running, their UI/API can be used as usual, and the Stop button will terminate them. Beacon will not start a second copy on the same port while it is in use.",
            lines.join("\n")
        );
        log_line(
            &self.layout,
            &format!("Startup: attached to externally started {}", log.join(", ")),
        );
        self.dialog = Some(Dialog::Info {
            title: "Already running".into(),
            text,
            kind: MsgKind::Warn,
            on_ok: None,
        });
    }

    /// Message to show instead of launching when the service port is taken.
    fn already_running_notice(name: &str, st: &ServiceStatus, port: u16, open_label: &str) -> Option<String> {
        if !st.running {
            return None;
        }
        let pid = st.pid.unwrap_or_default();
        let who = if st.image.is_empty() {
            String::new()
        } else {
            format!(", {}", st.image)
        };
        Some(if st.internal {
            format!(
                "{name} is already running on port {port} (PID {pid}{who}).\n\nUse '{open_label}' to talk to it, or stop it first if you want to launch a new instance."
            )
        } else {
            format!(
                "{name} is already running outside Beacon on port {port} (PID {pid}{who}).\n\nBeacon attached to that instance — use '{open_label}' to talk to it, or press Stop to terminate it before launching a new one."
            )
        })
    }

    // ------------------------------------------------------------ dialogs

    fn info(&mut self, text: &str, title: &str) {
        self.dialog = Some(Dialog::Info {
            title: title.to_string(),
            text: text.to_string(),
            kind: MsgKind::Info,
            on_ok: None,
        });
    }
    fn error(&mut self, text: &str) {
        self.dialog = Some(Dialog::Info {
            title: "Beacon".into(),
            text: text.to_string(),
            kind: MsgKind::Error,
            on_ok: None,
        });
    }
    fn warn(&mut self, text: &str) {
        self.dialog = Some(Dialog::Info {
            title: "Beacon".into(),
            text: text.to_string(),
            kind: MsgKind::Warn,
            on_ok: None,
        });
    }
    fn confirm(&mut self, title: &str, text: &str, on_yes: PendingAction) {
        self.dialog = Some(Dialog::Confirm {
            title: title.to_string(),
            text: text.to_string(),
            on_yes,
            on_no: None,
        });
    }
    fn confirm_no(&mut self, title: &str, text: &str, on_yes: PendingAction, on_no: PendingAction) {
        self.dialog = Some(Dialog::Confirm {
            title: title.to_string(),
            text: text.to_string(),
            on_yes,
            on_no: Some(on_no),
        });
    }
    fn input(&mut self, title: &str, prompt: &str, on_ok: PendingAction) {
        self.dialog = Some(Dialog::Input {
            title: title.to_string(),
            prompt: prompt.to_string(),
            value: String::new(),
            on_ok,
        });
        self.input_focus_pending = true;
    }

    fn progress_open(&self) -> bool {
        self.dl.is_some() || self.setup_mode
    }

    fn close_progress(&mut self) {
        self.setup_mode = false;
        self.dl = None;
        self.dl_dest = None;
    }

    // ------------------------------------------------------------ timers

    fn tick_status(&mut self) {
        self.status_tick += 1;
        if self.status_tick % 10 == 1 && !self.busy && self.tab == TAB_OVERVIEW {
            let layout = self.layout.clone();
            self.spawn_worker(move || WorkerResult::Hw { hw: detect_hardware(&layout) });
        }
        self.update_status_cached();
        if self.status_tick % 10 == 1 {
            self.refresh_setup_hint();
        }
        self.tick_served();
    }

    /// Refresh the "what is Basalt serving right now" snapshot (model, quant,
    /// context, KV cache, sampling defaults). Runs in a worker thread — the UI
    /// thread must never block on HTTP.
    fn tick_served(&mut self) {
        if !self.bs.running {
            // Server gone: drop the snapshot so the UI never shows stale info.
            if self.served.is_some() {
                self.served = None;
            }
            self.served_preset = None;
            self.pi_synced = None;
            self.pi_ctx = None;
            return;
        }
        if self.served_inflight || Instant::now() < self.next_served {
            return;
        }
        self.served_inflight = true;
        self.spawn_worker(move || WorkerResult::Served {
            info: served_model(Duration::from_secs(3)),
        });
    }

    /// Re-write Pi's `models.json` when the served model or its context window
    /// changed (e.g. Beacon attached to a server started outside it, or the
    /// engine was still loading on the last poll).
    fn maybe_auto_pi_sync(&mut self) {
        if !self.settings.pi_sync || self.pi_sync_inflight {
            return;
        }
        let Some(s) = self.served.clone() else { return };
        if s.id.is_empty() || s.context == 0 {
            return;
        }
        if self.pi_synced.as_ref() == Some(&(s.id.clone(), s.context)) {
            return;
        }
        if Instant::now() < self.next_pi_sync {
            return;
        }
        self.pi_sync_inflight = true;
        // Retry a failed sync after 20 s instead of hammering the file.
        self.next_pi_sync = Instant::now() + Duration::from_secs(20);
        let id = s.id.clone();
        let ctx = s.context;
        self.spawn_worker(move || {
            let msg = sync_pi_config(&id, &id, ctx, None, true);
            let pi_ctx = pi_model_context(None, &id);
            WorkerResult::PiSynced { msg, id, ctx, pi_ctx }
        });
    }

    fn tick_log(&mut self) {
        let path = LOG_SOURCES[self.log_source].1(&self.layout);
        let text = tail_file(&path, 400);
        if text != self.log_cache {
            self.log_cache = text;
        }
    }

    fn tick_download(&mut self) {
        let dl = match self.dl.clone() {
            Some(d) => d,
            None => return,
        };
        match dl.state() {
            DlState::Done => {
                if self.dl_kind == DlKind::Model {
                    if let Some(dest) = self.dl_dest.clone() {
                        let part = dl.dest.clone();
                        if let Err(e) = std::fs::rename(&part, &dest) {
                            self.dl = None;
                            self.dl_dest = None;
                            self.busy = false;
                            self.handle_worker_result(WorkerResult::UpdateError {
                                msg: format!(
                                    "Download finished but could not be saved to {}: {e}",
                                    dest.display()
                                ),
                            });
                            return;
                        }
                        self.dl = None;
                        self.dl_dest = None;
                        self.busy = false;
                        let name = dest.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        let size = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
                        let text = format!(
                            "Download complete: {name} ({})\n\nInstall it into the models folder now?",
                            fmt_bytes(size)
                        );
                        self.confirm_no(
                            "Install model",
                            &text,
                            PendingAction::InstallDownload(dest.clone()),
                            PendingAction::KeepDownload(dest.clone()),
                        );
                        self.refresh_library();
                    }
                }
            }
            DlState::Cancelled => {
                self.dl = None;
                self.dl_dest = None;
                self.handle_worker_result(WorkerResult::Info {
                    msg: "Download cancelled — the partial file is kept and the next attempt resumes.".into(),
                });
            }
            DlState::Failed(e) => {
                self.dl = None;
                self.dl_dest = None;
                self.handle_worker_result(WorkerResult::UpdateError { msg: e });
            }
            DlState::Running => {}
        }
    }

    // ------------------------------------------------------------ close/exit

    fn shutdown_services(&mut self) {
        let pids: Vec<u32> = spawned_pids().into_iter().collect();
        for pid in pids {
            if let Some(image) = spawned_image(pid) {
                // Image check: a PID reused by another program is refused, not killed.
                let _ = stop_process_tree(pid, &[image.as_str()]);
            }
        }
    }

    fn cleanup(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        crate::tunnel::stop();
        crate::edge::stop();
        crate::embed_gateway::stop();
        self.shutdown_services();
        if let Some(t) = self.tray.take() {
            t.shutdown();
        }
    }

    // ------------------------------------------------------------ worker results

    fn handle_worker_result(&mut self, r: WorkerResult) {
        match r {
            WorkerResult::ServiceStarted { name } => {
                self.busy = false;
                self.last_msg = format!("{name} started");
                self.update_status_cached();
                self.refresh_search_info();
            }
            WorkerResult::ServiceStopped { name } => {
                self.busy = false;
                self.last_msg = format!("{name} stopped");
                self.update_status_cached();
                self.refresh_search_info();
            }
            WorkerResult::ServiceError { name, msg } => {
                self.busy = false;
                self.last_msg = msg.clone();
                self.update_status_cached();
                self.error(&format!("{name}: {msg}"));
            }
            WorkerResult::Library { lib, hw } => {
                self.lib_filtering = false;
                if hw.probed {
                    self.hw = hw.clone();
                }
                self.lib = lib;
                self.lib_sel = None;
                self.refresh_setup_hint();
            }
            WorkerResult::Releases { rels } => {
                self.releases = rels;
                self.rel_sel = None;
            }
            WorkerResult::CleanupReport { report } => {
                self.busy = false;
                let mut lines = vec![format!(
                    "Removed: {}",
                    if report.removed.is_empty() {
                        "nothing".to_string()
                    } else {
                        report.removed.join(", ")
                    }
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
                self.last_msg = "Cleanup finished".into();
                self.update_status_cached();
                self.info(&lines.join("\n"), "Cleanup report");
                self.refresh_releases();
                self.refresh_setup_hint();
            }
            WorkerResult::UpdateFound { rel, up_to_date } => {
                self.busy = false;
                if up_to_date {
                    self.last_msg = "You are on the latest version".into();
                    self.update_status_cached();
                    self.info("Beacon is up to date with the latest GitHub release.", "Beacon");
                } else {
                    self.pending_update = Some(rel);
                    self.prompt_install_update();
                }
            }
            WorkerResult::UpdateError { msg } => {
                self.busy = false;
                self.last_msg = msg.clone();
                self.update_status_cached();
                if self.dl_kind == DlKind::Update && self.dl.is_some() {
                    self.close_progress();
                }
                self.error(&msg);
            }
            WorkerResult::PiSync { msg } => {
                self.busy = false;
                self.last_msg = msg.clone();
                self.update_status_cached();
                // The launch-time sync always happens before the server reports
                // its model: give the silent auto-sync a little back-off so it
                // can confirm the same values instead of racing this one.
                self.next_pi_sync = Instant::now() + Duration::from_secs(20);
                self.info(&msg, "Beacon");
            }
            WorkerResult::PiSynced { msg, id, ctx, pi_ctx } => {
                self.pi_sync_inflight = false;
                self.last_msg = msg.clone();
                self.pi_ctx = pi_ctx;
                if msg.starts_with("Pi config synced") {
                    self.pi_synced = Some((id, ctx));
                }
                // Nothing to reopen (or the user's file could not be read):
                // stay quiet, keep the message in the status bar and retry
                // after the backoff in `maybe_auto_pi_sync`.
            }
            WorkerResult::Served { info } => {
                self.served_inflight = false;
                self.next_served = Instant::now() + Duration::from_secs(3);
                self.served_preset = info
                    .as_ref()
                    .and_then(|s| match_active_preset(&self.layout, &self.presets, s));
                self.served = info;
                self.maybe_auto_pi_sync();
            }
            WorkerResult::Info { msg } => {
                self.busy = false;
                let was_update = self.dl_kind == DlKind::Update && self.dl.is_some();
                if was_update {
                    self.close_progress();
                    self.refresh_releases();
                    self.refresh_setup_hint();
                }
                if !msg.is_empty() {
                    self.last_msg = msg.clone();
                    self.update_status_cached();
                    self.info(&msg, "Beacon");
                }
            }
            WorkerResult::Hw { hw } => {
                let was_probed = self.hw.probed;
                self.hw = hw;
                if !was_probed && self.hw.probed {
                    self.refresh_library();
                }
            }
            WorkerResult::Setup { msg, err } => {
                self.busy = false;
                self.setup_mode = false;
                self.close_progress();
                self.last_msg = if err {
                    format!("Setup failed: {}", msg.lines().next().unwrap_or(""))
                } else {
                    msg.clone()
                };
                self.update_status_cached();
                self.refresh_library();
                self.refresh_releases();
                self.refresh_search_info();
                self.refresh_setup_hint();
                if err {
                    self.error(&msg);
                } else if !msg.is_empty() {
                    self.info(&msg, "Beacon");
                }
            }
            WorkerResult::SearxCheck { latest, up_to_date } => {
                self.busy = false;
                self.update_status_cached();
                if up_to_date {
                    let cur = searxng::installed_version(&self.layout)
                        .map(|v| v.version())
                        .unwrap_or_default();
                    self.last_msg = format!("SearXNG is up to date ({cur})");
                    self.update_status_cached();
                    self.info(&format!("SearXNG is up to date ({cur})."), "Beacon");
                } else {
                    let cur = searxng::installed_version(&self.layout)
                        .map(|v| format!("installed {} ", v.version()))
                        .unwrap_or_else(|| "not installed".to_string());
                    let text = format!(
                        "A newer SearXNG version is available: {} ({}).\n\nDownload and install it now? Your settings.yml and models are kept.",
                        latest.version(),
                        cur
                    );
                    self.confirm("SearXNG update", &text, PendingAction::SearxInstall(latest));
                }
            }
            WorkerResult::GwStatus { st } => {
                self.gw_status_inflight = false;
                self.gw_status = Some(st);
                if self.tab == TAB_GATEWAY {
                    self.refresh_gw_keys();
                }
            }
            WorkerResult::GwProbe { report } => {
                self.gw_busy = false;
                self.last_msg = report.summary.clone();
                self.gw_probe = Some(report);
            }
            WorkerResult::GwDone { msg, err } => {
                self.gw_busy = false;
                self.last_msg = msg.clone();
                if self.tab == TAB_GATEWAY {
                    self.refresh_gw_keys();
                    self.spawn_gw_status();
                }
                if err {
                    self.error(&msg);
                } else {
                    self.info(&msg, "Gateway");
                }
            }
        }
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.tray_rx.try_recv() {
            match cmd {
                TrayCmd::Show => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                TrayCmd::BasaltUi => win32::open_url(&format!("http://127.0.0.1:{BASALT_PORT}")),
                TrayCmd::SearxUi => win32::open_url(&format!("http://127.0.0.1:{SEARXNG_PORT}")),
                TrayCmd::ToggleAutostart => {
                    let on = !autostart_enabled();
                    match set_autostart(on) {
                        Ok(()) => {
                            self.last_msg = if on {
                                "Autostart enabled".into()
                            } else {
                                "Autostart disabled".into()
                            };
                        }
                        Err(e) => self.last_msg = format!("Autostart change failed: {e}"),
                    }
                    self.autostart_on = autostart_enabled();
                    self.update_status_cached();
                }
                TrayCmd::ToggleMinimize => {
                    self.settings.start_minimized = !self.settings.start_minimized;
                    let _ = save_app_settings(&self.layout, &self.settings);
                }
                TrayCmd::Exit => {
                    self.exiting = true;
                    self.cleanup();
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    // The viewport is usually hidden when the tray menu is used,
                    // so don't rely on the close request being processed: the
                    // services and the tray icon are already gone at this point,
                    // just end the process.
                    std::process::exit(0);
                }
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.dialog.is_some() || self.progress_open() || self.gw_created.is_some() {
            return;
        }
        let mut new_tab: Option<usize> = None;
        ctx.input_mut(|i| {
            let ctrl_shift = egui::Modifiers {
                ctrl: true,
                shift: true,
                ..Default::default()
            };
            if i.consume_key(ctrl_shift, egui::Key::Tab) {
                new_tab = Some((self.tab + TAB_COUNT - 1) % TAB_COUNT);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Tab) {
                new_tab = Some((self.tab + 1) % TAB_COUNT);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Num1) {
                new_tab = Some(0);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Num2) {
                new_tab = Some(1);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Num3) {
                new_tab = Some(2);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Num4) {
                new_tab = Some(3);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Num5) {
                new_tab = Some(4);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Num6) {
                new_tab = Some(5);
            } else if i.consume_key(egui::Modifiers::CTRL, egui::Key::Num7) {
                new_tab = Some(TAB_GATEWAY);
            }
        });
        if let Some(t) = new_tab {
            self.select_tab(t);
        }
    }

    fn select_tab(&mut self, idx: usize) {
        if idx >= TAB_COUNT {
            return;
        }
        if self.tab == TAB_GATEWAY && idx != TAB_GATEWAY {
            self.gw_test_key.clear();
        }
        self.tab = idx;
        match idx {
            TAB_LAUNCH => self.refresh_model_list(),
            TAB_SEARCH => self.refresh_search_info(),
            TAB_LOGS => {
                self.log_cache.clear();
                self.log_follow = true;
                self.tick_log();
                self.next_log = Instant::now() + Duration::from_secs(1);
            }
            TAB_OVERVIEW => self.refresh_setup_hint(),
            TAB_GATEWAY => {
                self.refresh_gw_keys();
                self.spawn_gw_status();
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------ editor / presets

    fn refresh_model_list(&mut self) {
        let old_sel = self.ed_model.and_then(|i| self.model_list.get(i).cloned());
        self.model_list = installed_models(&self.layout)
            .iter()
            .map(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        if let Some(name) = old_sel {
            self.ed_model = self.model_list.iter().position(|m| m == &name);
        } else if self.model_list.is_empty() {
            self.ed_model = None;
        }
    }

    fn fill_editor_from_preset(&mut self, p: &Preset) {
        self.ed_context = p.max_context.map(|v| v.to_string()).unwrap_or_default();
        self.ed_temp = p.temperature.map(fmt_f).unwrap_or_default();
        self.ed_topp = p.top_p.map(fmt_f).unwrap_or_default();
        self.ed_topk = p.top_k.map(|v| v.to_string()).unwrap_or_default();
        self.ed_maxrun = p.max_running.map(|v| v.to_string()).unwrap_or_default();
        self.ed_ramres = p.ram_reserve_mib.map(|v| v.to_string()).unwrap_or_default();
        self.ed_vramres = p.vram_reserve_mib.map(|v| v.to_string()).unwrap_or_default();
        self.ed_resbudget = p.resident_budget_gib.map(fmt_f).unwrap_or_default();

        self.model_list = installed_models(&self.layout)
            .iter()
            .map(|m| {
                m.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        if let Some(pin) = &p.model {
            self.ed_model = self.model_list.iter().position(|m| m == pin);
        } else {
            self.ed_model = if self.model_list.is_empty() { None } else { Some(0) };
        }
        self.ed_kv = match &p.kv {
            Some(k) => self.kv_formats.iter().position(|x| x == k).unwrap_or(0),
            None => 0,
        };
        self.ed_reason = match &p.reasoning_effort {
            Some(e) => REASONS.iter().position(|x| x == e).unwrap_or(0),
            None => 0,
        };
        self.ed_fitmax = p.fit_max_tokens.unwrap_or(false);
    }

    fn preset_from_editor(&self) -> Preset {
        let parse_i = |s: &str| -> Option<i64> { s.trim().parse().ok() };
        let parse_f = |s: &str| -> Option<f64> { s.trim().parse().ok() };
        let mut p = Preset {
            name: String::new(),
            model: self
                .ed_model
                .and_then(|i| self.model_list.get(i).cloned())
                .filter(|s| !s.is_empty()),
            max_context: parse_i(&self.ed_context),
            kv: self
                .kv_formats
                .get(self.ed_kv)
                .cloned()
                .filter(|s| !s.is_empty()),
            fit_max_tokens: Some(self.ed_fitmax),
            max_running: parse_i(&self.ed_maxrun),
            temperature: parse_f(&self.ed_temp),
            top_p: parse_f(&self.ed_topp),
            top_k: parse_i(&self.ed_topk),
            reasoning_effort: if self.ed_reason > 0 {
                REASONS.get(self.ed_reason).map(|s| s.to_string())
            } else {
                None
            },
            ram_reserve_mib: parse_i(&self.ed_ramres),
            vram_reserve_mib: parse_i(&self.ed_vramres),
            resident_budget_gib: parse_f(&self.ed_resbudget),
        };
        if let Some(i) = self.sel_preset {
            if let Some(cur) = self.presets.get(i) {
                p.name = cur.name.clone();
            }
        }
        p
    }

    fn select_preset(&mut self, idx: usize) {
        if idx >= self.presets.len() {
            return;
        }
        self.sel_preset = Some(idx);
        let p = self.presets[idx].clone();
        self.fill_editor_from_preset(&p);
    }

    fn select_preset_name(&mut self, name: &str) {
        if let Some(i) = self.presets.iter().position(|p| p.name == name) {
            self.select_preset(i);
        }
    }

    fn save_current_preset(&mut self) {
        let idx = match self.sel_preset {
            Some(i) => i,
            None => {
                self.warn("Select a preset first (or use 'Save as…').");
                return;
            }
        };
        if idx >= self.presets.len() {
            return;
        }
        let mut p = self.preset_from_editor();
        p.name = self.presets[idx].name.clone();
        self.presets[idx] = p;
        match save_presets(&self.layout, &self.presets) {
            Ok(()) => self.last_msg = format!("Preset '{}' saved", self.presets[idx].name),
            Err(e) => self.last_msg = format!("Save failed: {e}"),
        }
    }

    // ------------------------------------------------------------ library / releases / search info

    fn library_filtered(&self) -> Vec<LibraryRow> {
        self.lib
            .iter()
            .filter(|r| !self.lib_only_fit || !r.fit.starts_with("No"))
            .cloned()
            .collect()
    }

    fn library_detail_text(&self) -> String {
        let rows = self.library_filtered();
        let row = self.lib_sel.and_then(|i| rows.get(i).cloned());
        match &row {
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
        }
    }

    fn refresh_library(&mut self) {
        if self.lib_filtering {
            return;
        }
        self.lib_filtering = true;
        let layout = self.layout.clone();
        let hw = self.hw.clone();
        self.spawn_worker(move || {
            let lib = build_library(&layout, &hw);
            WorkerResult::Library { lib, hw }
        });
    }

    fn refresh_releases(&mut self) {
        let layout = self.layout.clone();
        self.spawn_worker(move || {
            let rels = list_releases(&layout);
            WorkerResult::Releases { rels }
        });
    }

    fn refresh_search_info(&mut self) {
        let installed = searxng::is_installed(&self.layout);
        let ver = searxng::installed_version(&self.layout);
        let st = searxng_status();
        self.search_installed = installed;
        self.search_info = if installed {
            let v = match &ver {
                Some(v) => format!("version {}", v.version()),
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
            "SearXNG: not installed yet.\nClick 'Install SearXNG' to download the latest version (source + a self-contained Python runtime, ~150 MB, no system Python needed).".to_string()
        };
        self.search_body = format!(
            "SearXNG is the local metasearch server used as the web-search tool by Pi and other agents.\n\n\
SearXNG lives entirely inside this folder:\n  source:   {app}\n  runtime:  {rt}  (Python {py} embedded, pip deps inside)\n  settings: {st}\n\n\
Search endpoint (JSON): http://127.0.0.1:{port}/search?format=json\n\
Web UI:                 http://127.0.0.1:{port}\n\n\
How it works:\n  • 'Install SearXNG' downloads the latest source from GitHub (searxng/searxng) and the Windows embeddable Python runtime, then installs the Python dependencies into the runtime. No system Python is required, so the folder stays portable.\n  • 'Update SearXNG' replaces the source with the newest GitHub commit and refreshes the dependencies. settings.yml is never overwritten.\n  • 'Repair dependencies' re-runs 'pip install -r requirements.txt'.\n  • 'Edit settings.yml' opens the config (port, engines, limiter, secret_key). Restart SearXNG after editing.\n  • 'Check for updates' compares the installed commit with the latest commit on GitHub.",
            app = self.layout.searxng_app().display(),
            rt = self.layout.searxng_runtime().display(),
            st = self.layout.searxng_settings().display(),
            py = searxng::PYTHON_EMBED_VERSION,
            port = SEARXNG_PORT,
        );
    }

    fn refresh_setup_hint(&mut self) {
        self.setup_hint = setup_hint(&self.layout);
    }

    // ------------------------------------------------------------ action execution

    fn execute_action(&mut self, action: PendingAction, input: Option<String>) {
        match action {
            PendingAction::DeletePreset(idx) => {
                if idx < self.presets.len() {
                    let name = self.presets[idx].name.clone();
                    self.presets.remove(idx);
                    let _ = save_presets(&self.layout, &self.presets);
                    if self.presets.is_empty() {
                        self.sel_preset = None;
                    } else {
                        self.select_preset(0);
                    }
                    self.last_msg = format!("Preset '{name}' deleted");
                    self.update_status_cached();
                }
            }
            PendingAction::SavePresetAs => {
                if let Some(raw) = input {
                    let name = raw.trim().to_string();
                    if !name.is_empty() {
                        let mut p = self.preset_from_editor();
                        p.name = name.clone();
                        if !self.presets.iter().any(|x| x.name == name) {
                            self.presets.push(p);
                        }
                        match save_presets(&self.layout, &self.presets) {
                            Ok(()) => {
                                self.select_preset_name(&name);
                                self.last_msg = format!("Preset '{name}' saved");
                            }
                            Err(e) => self.last_msg = format!("Save failed: {e}"),
                        }
                        self.update_status_cached();
                    }
                }
            }
            PendingAction::StartModelDownload { url, part, final_path, total, file } => {
                match downloads::start(&url, part, total) {
                    Ok(dl) => {
                        self.dl = Some(dl);
                        self.dl_dest = Some(final_path);
                        self.dl_kind = DlKind::Model;
                        self.busy = true;
                        self.progress_title = format!("Downloading {file}");
                        self.next_dl = Instant::now();
                    }
                    Err(e) => {
                        self.last_msg = e.clone();
                        self.update_status_cached();
                        self.error(&e);
                    }
                }
            }
            PendingAction::InstallDownload(dest) => {
                let msg = self.install_download_file(&dest);
                self.handle_worker_result(WorkerResult::Info { msg });
            }
            PendingAction::KeepDownload(dest) => {
                let name = dest
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let msg = format!(
                    "Saved {name} in the downloads folder. Use 'Install selected download' to move it into models later."
                );
                self.handle_worker_result(WorkerResult::Info { msg });
            }
            PendingAction::InstallSelectedDownload(src) => {
                let msg = self.install_download_file(&src);
                if msg.starts_with("Install failed") {
                    self.last_msg = msg.clone();
                    self.update_status_cached();
                    self.error(&msg);
                } else {
                    self.handle_worker_result(WorkerResult::Info { msg });
                    self.refresh_library();
                }
            }
            PendingAction::DeleteModel(path) => match std::fs::remove_file(long_path(&path)) {
                Ok(()) => {
                    log_line(&self.layout, &format!("Deleted model {}", path.display()));
                    self.last_msg = format!(
                        "Deleted {}",
                        path.file_name().unwrap_or_default().to_string_lossy()
                    );
                    self.update_status_cached();
                    self.lib_sel = None;
                    self.refresh_library();
                }
                Err(e) => {
                    self.last_msg = format!("Delete failed: {e}");
                    self.update_status_cached();
                    self.error(&format!("Could not delete {}: {e}", path.display()));
                }
            },
            PendingAction::ActivateRelease(dir, tag) => match switch_current(&self.layout, &dir) {
                Ok(()) => {
                    log_line(&self.layout, &format!("Switched active release to {tag}"));
                    self.last_msg = format!("Active release: {tag}");
                    self.update_status_cached();
                    self.refresh_releases();
                }
                Err(e) => {
                    self.last_msg = e.clone();
                    self.update_status_cached();
                    self.error(&e);
                }
            },
            PendingAction::CleanupReleases => {
                let keep = active_release(&self.layout).map(|r| r.dir);
                let keep_dir = keep.unwrap_or_else(|| self.layout.releases_dir());
                let layout = self.layout.clone();
                self.busy = true;
                self.last_msg = "Cleaning up old releases…".into();
                self.spawn_worker(move || WorkerResult::CleanupReport {
                    report: cleanup_old_releases(&layout, &keep_dir),
                });
            }
            PendingAction::ImportModels { files, total } => {
                self.busy = true;
                self.last_msg = "Importing models…".into();
                self.refresh_setup_hint();
                self.setup_mode = true;
                if let Ok(mut g) = SETUP_STAGE.lock() {
                    g.clear();
                }
                self.progress_title = "Importing models".into();
                let layout = self.layout.clone();
                self.spawn_worker(move || {
                    let stage = |s: &str| {
                        if let Ok(mut g) = SETUP_STAGE.lock() {
                            *g = s.to_string();
                        }
                    };
                    let dest_dir = layout.models_dir();
                    let _ = std::fs::create_dir_all(&dest_dir);
                    let mut copied = 0usize;
                    let mut copied_bytes = 0u64;
                    let n = files.len();
                    for (i, src) in files.iter().enumerate() {
                        let name = src
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        let dest = dest_dir.join(&name);
                        match copy_file_with_progress(src, &dest, &|frac, done, total| {
                            stage(&format!(
                                "Copying {} ({}/{}) — {} / {} ({:.0}%)",
                                name,
                                i + 1,
                                n,
                                fmt_bytes(done),
                                fmt_bytes(total),
                                frac * 100.0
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
                        msg: format!(
                            "Imported {copied} model(s) ({}) into the models folder.",
                            fmt_bytes(copied_bytes)
                        ),
                        err: false,
                    }
                });
                let _ = total;
            }
            PendingAction::InstallUpdate(rel) => {
                self.start_update_download(rel);
            }
            PendingAction::SearxInstall(v) => {
                self.start_searxng_install(Some(v));
            }
            PendingAction::LaunchBasalt(cfg) => {
                self.start_basalt_with_pi(cfg);
            }
            PendingAction::StopProcess { name, pid, expect } => {
                self.stop_pid(&name, pid, expect);
            }
            PendingAction::GwRevokeKey(name) => {
                let dir = gateway::state_dir(&self.layout);
                match gateway::revoke_key(&gateway::config_path(&dir), &name) {
                    Ok(()) => {
                        self.last_msg = format!("Key '{name}' revoked — applied immediately");
                        self.gw_sel_key = None;
                        self.refresh_gw_keys();
                        self.spawn_gw_status();
                    }
                    Err(e) => {
                        self.last_msg = e.clone();
                        self.error(&e);
                    }
                }
            }
            PendingAction::GwRestartGateway => {
                if !self.gw_busy {
                    self.gw_busy = true;
                    self.last_msg = "Restarting gateway…".into();
                    let dir = gateway::state_dir(&self.layout);
                    self.spawn_worker(move || {
                        let cfg = gateway::config_path(&dir);
                        match crate::embed_gateway::start(&cfg) {
                            Ok(msg) => WorkerResult::GwDone { msg, err: false },
                            Err(e) => WorkerResult::GwDone { msg: e, err: true },
                        }
                    });
                }
            }
        }
    }

    // ------------------------------------------------------------ service actions

    fn stop_service(&mut self, name: &str, port: u16, expect: &[&str]) {
        if self.busy {
            return;
        }
        let st = if port == BASALT_PORT {
            basalt_status()
        } else {
            searxng_status()
        };
        if !st.running {
            self.last_msg = format!("{name} is not running");
            self.update_status_cached();
            return;
        }
        let pid = match st.pid {
            Some(p) => p,
            None => return,
        };
        let expect: Vec<String> = expect.iter().map(|s| s.to_string()).collect();
        if !st.internal {
            // Started outside Beacon (manually, or a leftover from another
            // run): confirm first, then terminate the process owning the port.
            let who = if st.image.is_empty() {
                String::new()
            } else {
                format!(" ({})", st.image)
            };
            let text = format!(
                "{name} is running outside Beacon (PID {pid}{who}) on port {port}.\n\nStop that process? Beacon will terminate it."
            );
            self.confirm(
                &format!("Stop {name}"),
                &text,
                PendingAction::StopProcess {
                    name: name.to_string(),
                    pid,
                    expect,
                },
            );
            return;
        }
        self.stop_pid(name, pid, expect);
    }

    /// Terminate `pid` (and any Beacon-spawned ancestor) after checking that
    /// its image really is one of the expected server executables.
    fn stop_pid(&mut self, name: &str, pid: u32, expect: Vec<String>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let name = name.to_string();
        let kill_pid = spawned_ancestor(pid).unwrap_or(pid);
        let mut expect_list = expect;
        if kill_pid != pid {
            let img = process_image(kill_pid);
            if !img.is_empty() {
                expect_list = vec![img];
            }
        }
        log_line(
            &self.layout,
            &format!(
                "Stopping {name}: PID {kill_pid} (port owner PID {pid}, image '{}')",
                process_image(pid)
            ),
        );
        self.spawn_worker(move || {
            let expect_slice: Vec<&str> = expect_list.iter().map(|s| s.as_str()).collect();
            match stop_process_tree(kill_pid, &expect_slice) {
                Ok(()) => WorkerResult::ServiceStopped { name },
                Err(e) => WorkerResult::ServiceError { name, msg: e },
            }
        });
        self.update_status_cached();
    }

    fn start_searxng_worker(&mut self) {
        if self.busy {
            return;
        }
        let st = searxng_status();
        if let Some(msg) = App::already_running_notice("SearXNG", &st, SEARXNG_PORT, "Open web UI") {
            self.ss = st;
            self.warn(&msg);
            return;
        }
        self.busy = true;
        let layout = self.layout.clone();
        self.spawn_worker(move || match start_searxng(&layout) {
            Ok(pid) => {
                if wait_for_port(SEARXNG_PORT, Duration::from_secs(30), None) {
                    WorkerResult::ServiceStarted {
                        name: "SearXNG".into(),
                    }
                } else {
                    WorkerResult::ServiceError {
                        name: "SearXNG".into(),
                        msg: format!(
                            "SearXNG (PID {pid}) did not open port {SEARXNG_PORT} within 30 s. Check the SearXNG log on the Logs tab."
                        ),
                    }
                }
            }
            Err(e) => WorkerResult::ServiceError {
                name: "SearXNG".into(),
                msg: e,
            },
        });
        self.update_status_cached();
    }

    fn start_basalt_worker(&mut self, config_path: PathBuf) {
        if self.busy {
            return;
        }
        self.busy = true;
        // A new engine instance may serve a different model/context: let the
        // auto Pi sync run again once it reports what it serves.
        self.pi_synced = None;
        self.served_preset = None;
        self.served = None;
        let layout = self.layout.clone();
        self.spawn_worker(move || match start_basalt(&layout, &config_path) {
            Ok(pid) => {
                if wait_for_port(BASALT_PORT, Duration::from_secs(60), None) {
                    WorkerResult::ServiceStarted {
                        name: "Basalt".into(),
                    }
                } else {
                    WorkerResult::ServiceError {
                        name: "Basalt".into(),
                        msg: format!(
                            "Basalt (PID {pid}) did not open port {BASALT_PORT} within 60 s. Check the Basalt log on the Logs tab."
                        ),
                    }
                }
            }
            Err(e) => WorkerResult::ServiceError {
                name: "Basalt".into(),
                msg: e,
            },
        });
        self.update_status_cached();
    }

    fn start_basalt_with_pi(&mut self, config_path: PathBuf) {
        if self.busy {
            return;
        }
        let st = basalt_status();
        if let Some(msg) = App::already_running_notice("Basalt", &st, BASALT_PORT, "Open UI") {
            self.bs = st;
            self.warn(&msg);
            return;
        }
        let pi_sync = self.settings.pi_sync;
        let layout = self.layout.clone();
        self.busy = true;
        self.spawn_worker(move || match start_basalt(&layout, &config_path) {
            Ok(pid) => {
                if !wait_for_port(BASALT_PORT, Duration::from_secs(90), None) {
                    return WorkerResult::ServiceError {
                        name: "Basalt".into(),
                        msg: format!(
                            "Basalt (PID {pid}) did not open port {BASALT_PORT} within 90 s. Check the Basalt log on the Logs tab."
                        ),
                    };
                }
                if pi_sync {
                    // The engine binds its port seconds before the weights are
                    // loaded; poll until it reports its real context window
                    // (a single immediate query returns none, which is how Pi
                    // kept a stale 128K entry after a 256K launch).
                    let cfg_ctx = config_context_hint(&config_path).unwrap_or(0);
                    match wait_for_served_model(Duration::from_secs(180)) {
                        Some((model_id, ctx)) if ctx > 0 => {
                            let msg = sync_pi_config(&model_id, &model_id, ctx, None, true);
                            return WorkerResult::PiSync {
                                msg: format!("Basalt started. {msg}"),
                            };
                        }
                        Some((model_id, _)) if cfg_ctx > 0 => {
                            // The engine never reported a context: the launched
                            // preset's value is still better than stale data.
                            let msg = sync_pi_config(&model_id, &model_id, cfg_ctx, None, true);
                            return WorkerResult::PiSync {
                                msg: format!(
                                    "Basalt started. {msg} (context from the preset — the engine did not report one)."
                                ),
                            };
                        }
                        _ => {
                            return WorkerResult::PiSync {
                                msg: "Basalt started. Pi sync: could not query /v1/models.".into(),
                            };
                        }
                    }
                }
                WorkerResult::ServiceStarted {
                    name: "Basalt".into(),
                }
            }
            Err(e) => WorkerResult::ServiceError {
                name: "Basalt".into(),
                msg: e,
            },
        });
        self.update_status_cached();
    }

    fn do_launch(&mut self, preset: Preset) {
        if self.busy {
            return;
        }
        // Never stack a second engine on a port that is already serving.
        let st = basalt_status();
        if let Some(msg) = App::already_running_notice("Basalt", &st, BASALT_PORT, "Open UI") {
            self.bs = st;
            self.warn(&msg);
            return;
        }
        let model = match resolve_preset_model(&self.layout, &preset) {
            Some(m) => m,
            None => {
                let msg = format!(
                    "No installed Basalt model matches preset '{}' (model: {:?}).\nDownload one on the Models tab or install a release.",
                    preset.name, preset.model
                );
                self.error(&msg);
                return;
            }
        };
        let engine_dir = active_release(&self.layout).map(|r| r.dir);
        let families = load_families(engine_dir.as_deref());
        let kv_map = parse_kv_map(engine_dir.as_deref(), &families);
        let (config, warnings) =
            build_launch_config(&self.layout, &preset, &model, &families, &kv_map, false);
        self.warnings = warnings.join("\n");
        // Remember which preset produced this config, so the UI can name the
        // running preset even after a Beacon restart.
        let eff_ctx = config
            .pointer("/models/0/max-context")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let kv = config
            .pointer("/models/0/kv")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let rec = ActiveLaunch {
            preset: preset.name.clone(),
            model: model
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default(),
            context: eff_ctx,
            kv,
        };
        save_active_launch(&self.layout, &rec);
        self.last_launch = Some(rec);
        let config_path = match write_launch_config(&self.layout, &config) {
            Ok(p) => p,
            Err(e) => {
                self.error(&format!("Failed to write launch config: {e}"));
                return;
            }
        };
        log_line(
            &self.layout,
            &format!("Launch preset '{}' with model {}", preset.name, model.display()),
        );
        if !self.warnings.is_empty() {
            self.dialog = Some(Dialog::Info {
                title: "Beacon".into(),
                text: self.warnings.clone(),
                kind: MsgKind::Warn,
                on_ok: Some(PendingAction::LaunchBasalt(config_path)),
            });
        } else {
            self.start_basalt_with_pi(config_path);
        }
    }

    fn start_searxng_install(&mut self, ver: Option<SearxVersion>) {
        if self.busy {
            return;
        }
        if searxng_status().running {
            self.error("SearXNG is running. Stop it before installing or updating.");
            return;
        }
        self.busy = true;
        self.last_msg = "Setting up SearXNG…".into();
        self.setup_mode = true;
        if let Ok(mut g) = SETUP_STAGE.lock() {
            g.clear();
        }
        self.progress_title = "SearXNG setup".into();
        self.update_status_cached();
        let layout = self.layout.clone();
        self.spawn_worker(move || {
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

    fn check_searxng_updates(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.last_msg = "Checking GitHub for the latest SearXNG commit…".into();
        self.update_status_cached();
        let layout = self.layout.clone();
        self.spawn_worker(move || match searxng::fetch_latest_commit() {
            Ok(latest) => {
                let up_to_date = searxng::installed_version(&layout)
                    .map(|v| v.commit == latest.commit)
                    .unwrap_or(false);
                WorkerResult::SearxCheck { latest, up_to_date }
            }
            Err(e) => WorkerResult::UpdateError { msg: e },
        });
    }

    fn repair_searxng_deps(&mut self) {
        if self.busy {
            return;
        }
        if !self.layout.searxng_app().join("requirements.txt").is_file() {
            self.info(
                "SearXNG source is not installed yet. Click 'Install SearXNG' first.",
                "Beacon",
            );
            return;
        }
        if searxng_status().running {
            self.error("SearXNG is running. Stop it before changing its dependencies.");
            return;
        }
        self.busy = true;
        self.last_msg = "Repairing SearXNG dependencies…".into();
        self.setup_mode = true;
        if let Ok(mut g) = SETUP_STAGE.lock() {
            g.clear();
        }
        self.progress_title = "SearXNG dependencies".into();
        self.update_status_cached();
        let layout = self.layout.clone();
        self.spawn_worker(move || {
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

    // ------------------------------------------------------------ models actions

    fn download_selected(&mut self) {
        if self.busy || self.dl.is_some() {
            return;
        }
        let idx = match self.lib_sel {
            Some(i) => i,
            None => {
                self.warn("Select a model pack first.");
                return;
            }
        };
        let rows = self.library_filtered();
        let row = match rows.get(idx) {
            Some(r) => r.clone(),
            None => return,
        };
        if !row.downloadable || row.repo.is_empty() || row.file.is_empty() {
            self.warn("This pack cannot be downloaded (no Hugging Face repository listed).");
            return;
        }
        if row.installed {
            self.info("This model is already installed.", "Beacon");
            return;
        }
        let downloads = self.layout.downloads_dir();
        let _ = std::fs::create_dir_all(&downloads);
        let final_path = downloads.join(&row.file);
        let part = downloads.join(format!("{}.part", row.file));
        if final_path.is_file() {
            let msg = format!("Already downloaded:\n{}", final_path.display());
            self.info(&msg, "Beacon");
            return;
        }
        let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
        let total = row.size_gib.map(|g| (g * 1024.0 * 1024.0 * 1024.0) as u64);
        let url = hf_resolve_url(&row.repo, &row.file);
        let file = row.file.clone();
        if have > 0 {
            let total_s = total.map(fmt_bytes).unwrap_or_else(|| "?".to_string());
            let text = format!(
                "A partial download exists ({} of {}). Resume?",
                fmt_bytes(have),
                total_s
            );
            self.confirm(
                "Beacon",
                &text,
                PendingAction::StartModelDownload {
                    url,
                    part,
                    final_path,
                    total,
                    file,
                },
            );
        } else {
            self.execute_action(
                PendingAction::StartModelDownload {
                    url,
                    part,
                    final_path,
                    total,
                    file,
                },
                None,
            );
        }
    }

    fn install_selected_download(&mut self) {
        let downloads = self.layout.downloads_dir();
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
            self.info(
                "No completed .basalt downloads in the downloads folder.",
                "Beacon",
            );
            return;
        }
        let src = candidates[0].clone();
        let dest_dir = self.layout.models_dir();
        let _ = std::fs::create_dir_all(&dest_dir);
        let dest = dest_dir.join(src.file_name().unwrap());
        if dest.exists() {
            let msg = format!("A model with that name already exists:\n{}", dest.display());
            self.error(&msg);
            return;
        }
        let text = format!("Move {} into the models folder?", src.display());
        self.confirm(
            "Beacon",
            &text,
            PendingAction::InstallSelectedDownload(src),
        );
    }

    fn install_download_file(&mut self, src: &Path) -> String {
        let dest_dir = self.layout.models_dir();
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
                log_line(
                    &self.layout,
                    &format!("Installed download to models: {}", dest.display()),
                );
                format!(
                    "Installed {}",
                    dest.file_name().unwrap_or_default().to_string_lossy()
                )
            }
            Err(e) => format!("Install failed: {e}"),
        }
    }

    fn delete_selected_model(&mut self) {
        let rows = self.library_filtered();
        let row = match self.lib_sel.and_then(|i| rows.get(i).cloned()) {
            Some(r) => r,
            None => {
                self.warn("Select an installed model in the list first.");
                return;
            }
        };
        let path = match &row.installed_path {
            Some(p) if row.installed => p.clone(),
            _ => {
                self.warn("The selected row is not an installed model file. Installed models show 'yes' in the Installed column.");
                return;
            }
        };
        if basalt_status().running {
            self.error("Basalt is running. Stop it before deleting a model file.");
            return;
        }
        let size = std::fs::metadata(&path)
            .map(|m| fmt_bytes(m.len()))
            .unwrap_or_default();
        let text = format!(
            "Delete {} ({size})?\n\nThis permanently removes the model file from the models folder.\n{}",
            path.file_name().unwrap_or_default().to_string_lossy(),
            path.display()
        );
        self.confirm("Delete model", &text, PendingAction::DeleteModel(path));
    }

    fn import_models_from_folder(&mut self) {
        if self.busy {
            return;
        }
        let folder = match win32::pick_folder(
            self.hwnd as HWND,
            "Choose a folder containing .basalt model files",
        ) {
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
        let dest_dir = self.layout.models_dir();
        let _ = std::fs::create_dir_all(&dest_dir);
        let to_copy: Vec<PathBuf> = files
            .into_iter()
            .filter(|p| !dest_dir.join(p.file_name().unwrap_or_default()).exists())
            .collect();
        if to_copy.is_empty() {
            self.info(
                "No new .basalt files to import from that folder (they are already installed or the folder has none).",
                "Import models",
            );
            return;
        }
        let total: u64 = to_copy
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
            .sum();
        let text = format!(
            "Copy {} model file(s) ({}) into the models folder?\n\nFrom: {}\nTo:   {}",
            to_copy.len(),
            fmt_bytes(total),
            folder.display(),
            dest_dir.display()
        );
        self.confirm(
            "Import models",
            &text,
            PendingAction::ImportModels {
                files: to_copy,
                total,
            },
        );
    }

    // ------------------------------------------------------------ engine actions

    fn clean_up_releases(&mut self) {
        if self.busy {
            return;
        }
        let keep = active_release(&self.layout).map(|r| r.dir);
        let prompt = match &keep {
            Some(d) => format!(
                "Remove older release folders now?\n\nKeeping the active release:\n{}\n\nOnly provably safe folders are removed; anything doubtful is kept and reported with a reason.",
                d.display()
            ),
            None => "No release is currently active.\n\nRemove older release folders now?\n\nOnly provably safe folders are removed; anything doubtful is kept and reported with a reason.".to_string(),
        };
        self.confirm(
            "Clean up old releases?",
            &prompt,
            PendingAction::CleanupReleases,
        );
    }

    fn activate_selected_release(&mut self) {
        let idx = match self.rel_sel {
            Some(i) => i,
            None => {
                self.warn("Select a release first.");
                return;
            }
        };
        let rel = match self.releases.get(idx) {
            Some(r) => r.clone(),
            None => return,
        };
        if !rel.complete() {
            self.error(&format!("{} is incomplete; refusing to activate.", rel.tag));
            return;
        }
        if basalt_status().running {
            self.error("Basalt is running. Stop it before switching versions.");
            return;
        }
        let text = format!("Switch the active release to {}?", rel.tag);
        self.confirm(
            "Beacon",
            &text,
            PendingAction::ActivateRelease(rel.dir.clone(), rel.tag.clone()),
        );
    }

    fn check_for_updates(&mut self) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.last_msg = "Checking GitHub for updates…".into();
        self.update_status_cached();
        let current_tag = active_release(&self.layout).map(|r| r.tag).unwrap_or_default();
        self.spawn_worker(move || match fetch_latest_release() {
            Ok(rel) => {
                let up_to_date = match (parse_version(&rel.tag), parse_version(&current_tag)) {
                    (Some(l), Some(c)) => l <= c,
                    _ => normalize_tag(&rel.tag) == normalize_tag(&current_tag),
                };
                WorkerResult::UpdateFound { rel, up_to_date }
            }
            Err(e) => WorkerResult::UpdateError { msg: e },
        });
    }

    fn prompt_install_update(&mut self) {
        let rel = match self.pending_update.clone() {
            Some(r) => r,
            None => return,
        };
        let asset = match rel.windows_asset() {
            Some(a) => a.clone(),
            None => {
                self.warn("The latest GitHub release has no Windows zip asset.");
                return;
            }
        };
        let sha = asset.sha256();
        if sha.is_empty() {
            let text = format!(
                "{} is available, but GitHub publishes no SHA-256 digest for it.\nInstall without integrity verification?",
                rel.tag
            );
            self.confirm("Beacon", &text, PendingAction::InstallUpdate(rel));
        } else {
            let text = format!("{} is available. Download and install it now?", rel.tag);
            self.confirm("Beacon", &text, PendingAction::InstallUpdate(rel));
        }
    }

    fn start_update_download(&mut self, rel: UpstreamRelease) {
        let asset = match rel.windows_asset() {
            Some(a) => a.clone(),
            None => {
                self.busy = false;
                self.warn("The latest GitHub release has no Windows zip asset.");
                return;
            }
        };
        let sha = asset.sha256();
        let downloads = self.layout.downloads_dir();
        let _ = std::fs::create_dir_all(&downloads);
        let zip_path = downloads.join(format!("beacon-{}-windows.zip", rel.tag));
        let part = downloads.join(format!("beacon-{}-windows.zip.part", rel.tag));
        self.busy = true;
        match downloads::start(&asset.url, part.clone(), Some(asset.size)) {
            Ok(dl) => {
                self.dl = Some(dl.clone());
                self.dl_dest = Some(zip_path.clone());
                self.dl_kind = DlKind::Update;
                self.progress_title = format!("Downloading {} …", rel.tag);
                self.next_dl = Instant::now();
                let layout = self.layout.clone();
                let rel_tag = rel.tag.clone();
                let zip_final = zip_path.clone();
                let part_final = part.clone();
                let tx = self.tx.clone();
                let ctx = self.ctx.clone();
                std::thread::spawn(move || {
                    let state = dl.wait();
                    if state == DlState::Done {
                        let _ = std::fs::rename(&part_final, &zip_final);
                        let res = match install_release_zip(
                            &layout,
                            &zip_final,
                            &rel_tag,
                            &sha,
                            !sha.is_empty(),
                        ) {
                            Ok(release) => {
                                let _ = std::fs::remove_file(&zip_final);
                                WorkerResult::Info {
                                    msg: format!(
                                        "Installed {}. Old releases can be cleaned up on the Versions tab.",
                                        release.tag
                                    ),
                                }
                            }
                            Err(e) => WorkerResult::UpdateError { msg: e },
                        };
                        let _ = tx.send(res);
                        ctx.request_repaint();
                    }
                });
                self.update_status_cached();
            }
            Err(e) => {
                self.busy = false;
                self.last_msg = e.clone();
                self.update_status_cached();
                self.error(&e);
            }
        }
    }

    // ------------------------------------------------------------ UI: helpers

    fn button(&mut self, ui: &mut egui::Ui, key: &str, text: &str, primary: bool, enabled: bool) -> bool {
        self.button_tip(ui, key, text, primary, enabled, None)
    }

    fn button_tip(
        &mut self,
        ui: &mut egui::Ui,
        key: &str,
        text: &str,
        primary: bool,
        enabled: bool,
        tip: Option<&str>,
    ) -> bool {
        let font = f_body(12.5);
        let galley = ui.painter().layout_no_wrap(text.to_string(), font.clone(), TEXT);
        let w = (galley.size().x + 24.0).max(56.0);
        let sense = if enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 30.0), sense);
        let hovered = enabled && resp.hovered();
        let down = enabled && resp.is_pointer_button_down_on();
        let fill = if !enabled {
            PANEL
        } else if primary {
            if down {
                ACCENT_PRESSED
            } else if hovered {
                ACCENT_HOVER
            } else {
                ACCENT
            }
        } else if down {
            BTN_PRESSED
        } else if hovered {
            BTN_HOVER
        } else {
            BTN_BG
        };
        let stroke_col = if !enabled {
            PANEL
        } else if primary {
            ACCENT
        } else {
            BTN_BORDER
        };
        let text_col = if !enabled {
            TEXT_DIM
        } else if primary {
            ACCENT_TEXT
        } else {
            TEXT
        };
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, stroke_col),
            StrokeKind::Inside,
        );
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            f_body(12.5),
            text_col,
        );
        self.record(key, rect);
        let resp = if let Some(t) = tip {
            resp.on_hover_text(t)
        } else {
            resp
        };
        enabled && resp.clicked()
    }

    // ------------------------------------------------------------ UI: root

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("Beacon").font(f_bold(22.0)).color(TEXT));
                ui.label(
                    RichText::new("local model launcher")
                        .font(f_body(10.5))
                        .color(TEXT_DIM),
                );
            });
        });
        ui.add_space(18.0);
        for i in 0..TAB_COUNT {
            let selected = self.tab == i;
            let w = ui.available_width();
            let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 36.0), egui::Sense::click());
            let hovered = resp.hovered();
            let p = ui.painter();
            if selected {
                p.rect_filled(rect, CornerRadius::same(8), ACCENT_SOFT);
                p.rect_filled(
                    egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
                    CornerRadius::same(2),
                    ACCENT,
                );
            } else if hovered {
                p.rect_filled(rect, CornerRadius::same(8), HOVER);
            }
            let icon_col = if selected { ACCENT } else { TEXT_DIM };
            let text_col = if selected { TEXT } else { TEXT_DIM };
            let cx = rect.left() + 22.0;
            let cy = rect.center().y;
            match i {
                0 => {
                    for (dx, dy) in [(-4.5, -4.5), (4.5, -4.5), (-4.5, 4.5), (4.5, 4.5)] {
                        let r = egui::Rect::from_center_size(
                            egui::pos2(cx + dx, cy + dy),
                            egui::vec2(5.0, 5.0),
                        );
                        p.rect_filled(r, CornerRadius::same(1), icon_col);
                    }
                }
                1 => {
                    p.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(cx - 4.0, cy - 6.0),
                            egui::pos2(cx + 6.0, cy),
                            egui::pos2(cx - 4.0, cy + 6.0),
                        ],
                        icon_col,
                        Stroke::NONE,
                    ));
                }
                2 => {
                    for dy in [-5.0, 0.0, 5.0] {
                        let r = egui::Rect::from_min_size(
                            egui::pos2(cx - 6.0, cy + dy - 1.5),
                            egui::vec2(12.0, 3.0),
                        );
                        p.rect_filled(r, CornerRadius::same(1), icon_col);
                    }
                }
                3 => {
                    p.circle_stroke(egui::pos2(cx, cy), 5.5, Stroke::new(1.6, icon_col));
                    p.circle_filled(egui::pos2(cx, cy), 2.0, icon_col);
                }
                4 => {
                    p.circle_stroke(egui::pos2(cx - 1.5, cy - 1.5), 4.8, Stroke::new(1.6, icon_col));
                    p.line_segment(
                        [egui::pos2(cx + 2.2, cy + 2.2), egui::pos2(cx + 6.5, cy + 6.5)],
                        Stroke::new(1.8, icon_col),
                    );
                }
                5 => {
                    for (len, dy) in [(11.0, -4.5), (8.0, 0.0), (12.0, 4.5)] {
                        p.line_segment(
                            [
                                egui::pos2(cx - 6.0, cy + dy),
                                egui::pos2(cx - 6.0 + len, cy + dy),
                            ],
                            Stroke::new(1.6, icon_col),
                        );
                    }
                }
                _ => {
                    // Gateway: a ring node with links on both sides.
                    p.circle_stroke(egui::pos2(cx, cy), 5.6, Stroke::new(1.6, icon_col));
                    p.circle_filled(egui::pos2(cx, cy), 2.0, icon_col);
                    p.line_segment(
                        [egui::pos2(cx - 9.0, cy), egui::pos2(cx - 5.6, cy)],
                        Stroke::new(1.6, icon_col),
                    );
                    p.line_segment(
                        [egui::pos2(cx + 5.6, cy), egui::pos2(cx + 9.0, cy)],
                        Stroke::new(1.6, icon_col),
                    );
                }
            }
            ui.painter().text(
                egui::pos2(rect.left() + 42.0, cy),
                Align2::LEFT_CENTER,
                TAB_NAMES[i],
                f_body(if selected { 13.5 } else { 13.0 }),
                text_col,
            );
            self.record(&format!("nav_{i}"), rect);
            if resp.clicked() {
                self.select_tab(i);
            }
        }
        ui.add_space(18.0);
        // Loaded preset / served model badge — visible from every tab.
        ui.label(
            RichText::new("LOADED")
                .font(f_bold(9.5))
                .color(TEXT_DIM),
        );
        ui.add_space(3.0);
        if self.bs.running {
            match self.served.clone() {
                Some(s) => {
                    let name = self
                        .served_preset
                        .clone()
                        .unwrap_or_else(|| {
                            if s.alias.is_empty() { s.id.clone() } else { s.alias.clone() }
                        });
                    ui.add(
                        egui::Label::new(RichText::new(name).font(f_bold(12.5)).color(ACCENT))
                            .wrap(),
                    );
                    let mut bits: Vec<String> = Vec::new();
                    if s.context > 0 {
                        bits.push(fmt_ctx_short(s.context));
                    }
                    if !s.quant.is_empty() {
                        bits.push(s.quant.clone());
                    }
                    if !s.kv.is_empty() {
                        bits.push(format!("kv {}", s.kv));
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(bits.join(" · ")).font(f_body(10.5)).color(TEXT_DIM),
                        )
                        .wrap(),
                    );
                }
                None => {
                    ui.add(
                        egui::Label::new(
                            RichText::new("querying engine…").font(f_body(11.0)).color(TEXT_DIM),
                        )
                        .wrap(),
                    );
                }
            }
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new("Basalt stopped").font(f_body(11.0)).color(TEXT_DIM),
                )
                .wrap(),
            );
        }
        ui.add_space(14.0);
        ui.label(
            RichText::new(format!("v{}", APP_VERSION))
                .font(f_body(10.5))
                .color(TEXT_DIM),
        );
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let left = format!(
            "{}   |   {}",
            fmt_service_status_short(&self.bs, "Basalt"),
            fmt_service_status_short(&self.ss, "SearXNG")
        );
        let busy = if self.busy { "  ·  working…" } else { "" };
        let right = format!("{}{}", self.last_msg, busy);
        let font = f_body(11.0);
        // item spacing between the halves + a little breathing room, so the two
        // texts never touch even when the message has to be ellipsized
        let gap = 8.0 + 16.0;
        let avail = ui.available_width();
        let h = ui.available_height();
        let measure = |ui: &egui::Ui, s: &str| {
            ui.painter()
                .layout_no_wrap(s.to_string(), font.clone(), TEXT_DIM)
                .size()
                .x
        };
        let left_w = measure(ui, &left);
        // The service line keeps its space (capped at 60% of the bar); the
        // transient message is flush right and gets whatever is left, so the
        // two halves can never overlap.
        let lw = left_w.min(avail * 0.60).min((avail - gap).max(0.0));
        let rw_area = (avail - lw - gap).max(0.0);
        ui.horizontal_centered(|ui| {
            ui.allocate_ui_with_layout(
                egui::vec2(lw, h),
                UiLayout::left_to_right(Align::Center),
                |ui| {
                    ui.set_max_width(lw);
                    ui.add(
                        egui::Label::new(RichText::new(&left).font(font.clone()).color(TEXT_DIM))
                            .truncate(),
                    );
                },
            );
            if !right.is_empty() && rw_area > 1.0 {
                // Push the message to the right edge, keeping the 16 px
                // breathing room away from the service line.
                ui.add_space(16.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(rw_area, h),
                    UiLayout::right_to_left(Align::Center),
                    |ui| {
                        ui.set_max_width(rw_area);
                        ui.add(
                            egui::Label::new(
                                RichText::new(&right).font(font.clone()).color(TEXT_DIM),
                            )
                            .truncate(),
                        );
                    },
                );
            }
        });
    }

    fn page_header(&self, ui: &mut egui::Ui) {
        ui.label(RichText::new(TAB_NAMES[self.tab]).font(f_bold(20.0)).color(TEXT));
        ui.add_space(1.0);
        ui.label(
            RichText::new(TAB_SUBS[self.tab])
                .font(f_body(11.5))
                .color(TEXT_DIM),
        );
        ui.add_space(12.0);
    }

    fn content(&mut self, ui: &mut egui::Ui) {
        match self.tab {
            TAB_OVERVIEW => self.tab_overview(ui),
            TAB_LAUNCH => self.tab_launch(ui),
            TAB_MODELS => self.tab_models(ui),
            TAB_VERSIONS => self.tab_engine(ui),
            TAB_SEARCH => self.tab_search(ui),
            TAB_LOGS => self.tab_logs(ui),
            TAB_GATEWAY => self.tab_gateway(ui),
            _ => {}
        }
    }

    // ------------------------------------------------------------ tab: Overview

    fn service_card(&mut self, ui: &mut egui::Ui, is_basalt: bool) {
        let st = if is_basalt { self.bs.clone() } else { self.ss.clone() };
        let title = if is_basalt {
            "Basalt — inference engine"
        } else {
            "SearXNG — metasearch"
        };
        let sub = if is_basalt {
            format!(
                "Active release: {}  ·  {}  ·  API http://127.0.0.1:{}",
                active_release(&self.layout)
                    .map(|r| r.tag)
                    .unwrap_or_else(|| "—".into()),
                fmt_num(installed_models(&self.layout).len() as i64),
                BASALT_PORT
            )
        } else if searxng::is_installed(&self.layout) {
            format!(
                "Web UI http://127.0.0.1:{}  ·  used by Pi web_search",
                SEARXNG_PORT
            )
        } else {
            "Not installed yet — open the Search tab to install it".to_string()
        };
        let (dot_color, status_text) = if st.running && st.internal {
            (
                GREEN,
                format!(
                    "Running — PID {}",
                    st.pid.map(|p| p.to_string()).unwrap_or_default()
                ),
            )
        } else if st.running {
            (
                YELLOW,
                format!(
                    "Running outside Beacon — PID {}",
                    st.pid.map(|p| p.to_string()).unwrap_or_default()
                ),
            )
        } else {
            (TEXT_DIM, "Stopped".to_string())
        };
        let prefix = if is_basalt { "ov_basalt" } else { "ov_searx" };
        let mut clicked: Option<&'static str> = None;
        card_sized_ui(ui, 168.0, |ui| {
            ui.label(RichText::new(title).font(f_bold(14.0)).color(TEXT));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let (r, _) =
                    ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                ui.painter()
                    .circle_filled(r.center(), 5.0, dot_color);
                ui.add(
                    egui::Label::new(
                        RichText::new(&status_text).font(f_body(12.0)).color(TEXT),
                    )
                    .wrap(),
                );
            });
            ui.add_space(3.0);
            ui.add(
                egui::Label::new(
                    RichText::new(sub).font(f_body(10.5)).color(TEXT_DIM),
                )
                .wrap(),
            );
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if self.button(
                    ui,
                    &format!("{prefix}_start"),
                    "Start",
                    false,
                    !st.running,
                ) {
                    clicked = Some("start");
                }
                if self.button(
                    ui,
                    &format!("{prefix}_stop"),
                    "Stop",
                    false,
                    st.running,
                ) {
                    clicked = Some("stop");
                }
                if self.button(ui, &format!("{prefix}_ui"), "Open UI", false, true) {
                    clicked = Some("ui");
                }
                if self.button(ui, &format!("{prefix}_logs"), "Logs", false, true) {
                    clicked = Some("logs");
                }
            });
        });
        if let Some(c) = clicked {
            if is_basalt {
                match c {
                    "start" => {
                        let p = self
                            .presets
                            .get(self.ov_preset)
                            .cloned()
                            .or_else(|| self.presets.first().cloned());
                        match p {
                            Some(p) => self.do_launch(p),
                            None => self.warn("No presets defined. Create one on the Launch tab."),
                        }
                    }
                    "stop" => self.stop_service("Basalt", BASALT_PORT, &["basalt.exe", "python.exe"]),
                    "ui" => win32::open_url(&format!("http://127.0.0.1:{BASALT_PORT}")),
                    "logs" => {
                        if let Some(dir) = self.layout.basalt_log().parent() {
                            win32::open_folder(dir);
                        }
                    }
                    _ => {}
                }
            } else {
                match c {
                    "start" => self.start_searxng_worker(),
                    "stop" => self.stop_service("SearXNG", SEARXNG_PORT, &["python.exe", "pythonw.exe"]),
                    "ui" => win32::open_url(&format!("http://127.0.0.1:{SEARXNG_PORT}")),
                    "logs" => {
                        if let Some(dir) = self.layout.searxng_log().parent() {
                            win32::open_folder(dir);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    /// "Served model" card: which preset is loaded and what the engine is
    /// actually serving (model file, quant, context window, KV cache, sampling).
    fn served_card(&mut self, ui: &mut egui::Ui) {
        let running = self.bs.running;
        let served = self.served.clone();
        let preset = self.served_preset.clone();
        let pi_ctx = self.pi_ctx;
        let last = self.last_launch.clone();
        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Served model").font(f_bold(14.0)).color(TEXT));
                ui.add_space(10.0);
                let (col, text) = match (&served, running) {
                    (Some(s), _) if s.loading => (YELLOW, "Loading weights…".to_string()),
                    (Some(s), _) if s.asleep => (YELLOW, "Asleep (wakes on request)".to_string()),
                    (Some(s), _) if s.loaded => (GREEN, "Ready".to_string()),
                    (Some(_), _) => (YELLOW, "Engine up".to_string()),
                    (None, true) => (TEXT_DIM, "Querying the engine…".to_string()),
                    (None, false) => (TEXT_DIM, "Basalt is stopped".to_string()),
                };
                ui.label(RichText::new(text).font(f_body(11.5)).color(col));
            });
            ui.add_space(6.0);
            let Some(s) = served else {
                if let Some(rec) = last {
                    if !rec.preset.is_empty() {
                        info_row(
                            ui,
                            "Last launch",
                            &format!("{}  ·  {}", rec.preset, fmt_ctx(rec.context)),
                            TEXT_DIM,
                        );
                    }
                } else if !running {
                    info_row(
                        ui,
                        "Preset",
                        "Start Basalt to load a preset — this card then shows the loaded preset, model, quant, context and KV cache.",
                        TEXT_DIM,
                    );
                }
                return;
            };

            info_row(
                ui,
                "Preset",
                preset.as_deref().unwrap_or("Custom config — not launched from a preset"),
                if preset.is_some() { ACCENT } else { TEXT },
            );
            let file = if s.file.is_empty() { s.alias.clone() } else { s.file.clone() };
            let quant = if s.quant.is_empty() {
                String::new()
            } else {
                format!("   ·   quant {}", s.quant)
            };
            info_row(ui, "Model", &format!("{file}{quant}"), TEXT);
            let ctx_max = if s.max_context > 0 && s.max_context != s.context {
                format!("   ·   engine max {}", fmt_ctx(s.max_context))
            } else {
                String::new()
            };
            info_row(
                ui,
                "Context",
                &format!("{}{ctx_max}", fmt_ctx(s.context)),
                if s.context > 0 { TEXT } else { YELLOW },
            );
            let mut engine_bits: Vec<String> = Vec::new();
            if !s.kv.is_empty() {
                engine_bits.push(format!("KV cache {}", s.kv));
            }
            if s.slots > 0 {
                engine_bits.push(format!(
                    "{} slot{} on {} GPU{}",
                    s.slots,
                    if s.slots == 1 { "" } else { "s" },
                    s.gpus,
                    if s.gpus == 1 { "" } else { "s" }
                ));
            }
            if !engine_bits.is_empty() {
                info_row(ui, "Engine", &engine_bits.join("   ·   "), TEXT);
            }
            let mut sample: Vec<String> = Vec::new();
            if let Some(t) = s.temperature {
                sample.push(format!("temp {t:.2}"));
            }
            if let Some(p) = s.top_p {
                sample.push(format!("top_p {p:.2}"));
            }
            if let Some(k) = s.top_k {
                sample.push(format!("top_k {k}"));
            }
            if !sample.is_empty() {
                info_row(ui, "Sampling", &sample.join("   ·   "), TEXT);
            }
            if !s.reasoning_efforts.is_empty() || !s.reasoning_default.is_empty() {
                let mut r = String::new();
                if !s.reasoning_default.is_empty() {
                    r.push_str(&format!("default {} ", s.reasoning_default));
                }
                if !s.reasoning_efforts.is_empty() {
                    r.push_str(&format!("({})", s.reasoning_efforts.join(", ")));
                }
                info_row(ui, "Reasoning", r.trim(), TEXT);
            }
            if !s.id.is_empty() {
                info_row(ui, "Model id", &format!("{}   ·   clients (Pi, gateway) use this id", s.id), TEXT);
            }
            // Pi's own view: shows a stale contextWindow at a glance.
            if self.settings.pi_sync {
                match pi_ctx {
                    Some(c) if c == s.context => info_row(
                        ui,
                        "Pi config",
                        &format!("contextWindow {} — in sync", fmt_num(c as i64)),
                        GREEN,
                    ),
                    Some(c) => info_row(
                        ui,
                        "Pi config",
                        &format!(
                            "contextWindow {} — stale (open /model in Pi or start a new session to pick up {}). Syncing…",
                            fmt_num(c as i64),
                            fmt_num(s.context as i64)
                        ),
                        YELLOW,
                    ),
                    None => info_row(
                        ui,
                        "Pi config",
                        "no entry for this model yet — syncing…",
                        TEXT_DIM,
                    ),
                }
            } else {
                info_row(ui, "Pi config", "sync disabled", TEXT_DIM);
            }
            if !s.engine.is_empty() {
                info_row(ui, "Build", &s.engine, TEXT_DIM);
            }
        });
    }

    fn tab_overview(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.page_header(ui);
                if let Some(hint) = self.setup_hint.clone() {
                    card_ui(ui, |ui| {
                        ui.label(
                            RichText::new("Welcome to Beacon")
                                .font(f_bold(14.0))
                                .color(YELLOW),
                        );
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(hint).font(f_body(12.0)).color(TEXT),
                            )
                            .wrap(),
                        );
                    });
                    ui.add_space(10.0);
                }
                ui.columns(2, |cols| {
                    self.service_card(&mut cols[0], true);
                    self.service_card(&mut cols[1], false);
                });
                ui.add_space(10.0);
                self.served_card(ui);
                ui.add_space(10.0);
                card_ui(ui, |ui| {
                    let hw_text = if self.hw.probed {
                        format!(
                            "GPU: {}   ·   VRAM {} free of {}   ·   RAM {} free of {}   ·   Disk {} free",
                            if self.hw.gpu_name.is_empty() {
                                "no NVIDIA GPU detected".to_string()
                            } else {
                                self.hw.gpu_name.clone()
                            },
                            fmt_gib(self.hw.vram_free_gib),
                            fmt_gib(self.hw.vram_total_gib),
                            fmt_gib(self.hw.ram_free_gib),
                            fmt_gib(self.hw.ram_total_gib),
                            fmt_gib(self.hw.disk_free_gib),
                        )
                    } else {
                        "Probing hardware…".to_string()
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(hw_text).font(f_body(12.0)).color(TEXT_DIM),
                        )
                        .wrap(),
                    );
                });
                ui.add_space(10.0);
                card_ui(ui, |ui| {
                    ui.label(RichText::new("Quick launch").font(f_bold(14.0)).color(TEXT));
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("Preset:").font(f_body(12.0)).color(TEXT_DIM),
                        );
                        let names: Vec<String> =
                            self.presets.iter().map(|p| p.name.clone()).collect();
                        if self.ov_preset >= names.len() {
                            self.ov_preset = 0;
                        }
                        let cur_text = names
                            .get(self.ov_preset)
                            .cloned()
                            .unwrap_or_else(|| "(no presets)".to_string());
                        let mut sel = self.ov_preset;
                        egui::ComboBox::from_id_salt("ov_preset")
                            .selected_text(RichText::new(cur_text).color(TEXT))
                            .width(280.0)
                            .show_ui(ui, |ui| {
                                for (i, name) in names.iter().enumerate() {
                                    let r = ui.selectable_label(sel == i, name);
                                    self.record(&format!("ov_preset_opt_{i}"), r.rect);
                                    if r.clicked() {
                                        sel = i;
                                    }
                                }
                            });
                        if sel != self.ov_preset && sel < names.len() {
                            self.ov_preset = sel;
                        }
                        if self.button(ui, "overview_launch", "Launch Basalt", true, true) {
                            let p = self
                                .presets
                                .get(self.ov_preset)
                                .cloned()
                                .or_else(|| self.presets.first().cloned());
                            match p {
                                Some(p) => self.do_launch(p),
                                None => self.warn(
                                    "No presets defined. Create one on the Launch tab.",
                                ),
                            }
                        }
                    });
                });
                ui.add_space(10.0);
                card_ui(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        let mut on = self.autostart_on;
                        let r = ui.checkbox(&mut on, "Launch Beacon at Windows startup");
                        self.record("ov_autostart", r.rect);
                        if r.changed() {
                            match set_autostart(on) {
                                Ok(()) => {
                                    self.last_msg = if on {
                                        "Autostart enabled".into()
                                    } else {
                                        "Autostart disabled".into()
                                    }
                                }
                                Err(e) => self.last_msg = format!("Autostart change failed: {e}"),
                            }
                            self.autostart_on = autostart_enabled();
                            self.update_status_cached();
                        }
                        ui.add_space(8.0);
                        let mut min = self.settings.start_minimized;
                        let r2 = ui.checkbox(&mut min, "Start minimized to tray");
                        self.record("ov_minimize", r2.rect);
                        if r2.changed() {
                            self.settings.start_minimized = min;
                            let _ = save_app_settings(&self.layout, &self.settings);
                            self.last_msg = if min {
                                "Start minimized enabled".into()
                            } else {
                                "Start minimized disabled".into()
                            };
                            self.update_status_cached();
                        }
                        ui.add_space(8.0);
                        if self.button(ui, "ov_data", "Open data folder", false, true) {
                            win32::open_folder(&self.layout.app_root);
                        }
                    });
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Data folder: {}", self.layout.app_root.display()))
                                .font(f_body(10.5))
                                .color(TEXT_DIM),
                        )
                        .wrap(),
                    );
                });
            });
    }

    // ------------------------------------------------------------ tab: Launch

    fn tab_launch(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.page_header(ui);
                let left_w = 230.0f32;
                ui.horizontal_top(|ui| {
                    ui.vertical(|ui| {
                            ui.set_width(left_w);
                            card_ui(ui, |ui| {
                                ui.label(
                                    RichText::new("Presets").font(f_bold(13.5)).color(TEXT),
                                );
                                ui.add_space(4.0);
                                let list_h = 236.0;
                                let mut select_req: Option<usize> = None;
                                egui::ScrollArea::vertical()
                                    .id_salt("preset_list")
                                    .max_height(list_h)
                                    .min_scrolled_height(list_h)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.set_min_height(list_h);
                                        if self.presets.is_empty() {
                                            ui.label(
                                                RichText::new("No presets yet")
                                                    .font(f_body(12.0))
                                                    .color(TEXT_DIM),
                                            );
                                        }
                                        let count = self.presets.len();
                                        for i in 0..count {
                                            let name = self.presets[i].name.clone();
                                            let selected = self.sel_preset == Some(i);
                                            if self.preset_row(ui, i, &name, selected) {
                                                select_req = Some(i);
                                            }
                                        }
                                    });
                                if let Some(i) = select_req {
                                    self.select_preset(i);
                                }
                                ui.add_space(6.0);
                                let btn_w = ui.available_width();
                                if self.button_fw(
                                    ui,
                                    "launch_save",
                                    "Save preset",
                                    false,
                                    true,
                                    btn_w,
                                ) {
                                    self.save_current_preset();
                                }
                                if self.button_fw(
                                    ui,
                                    "launch_saveas",
                                    "Save as…",
                                    false,
                                    true,
                                    btn_w,
                                ) {
                                    self.input(
                                        "Save preset as",
                                        "Preset name:",
                                        PendingAction::SavePresetAs,
                                    );
                                }
                                if self.button_fw(
                                    ui,
                                    "launch_delete",
                                    "Delete preset",
                                    false,
                                    true,
                                    btn_w,
                                ) {
                                    if let Some(idx) = self.sel_preset {
                                        if idx < self.presets.len() {
                                            let name = self.presets[idx].name.clone();
                                            let text =
                                                format!("Delete preset '{name}'?");
                                            self.confirm(
                                                "Beacon",
                                                &text,
                                                PendingAction::DeletePreset(idx),
                                            );
                                        }
                                    }
                                }
                                if self.button_fw(
                                    ui,
                                    "launch_from_cfg",
                                    "Launch from config file…",
                                    false,
                                    true,
                                    btn_w,
                                ) {
                                    let filter = "Basalt configs\0*.json\0All files\0*.*\0";
                                    if let Some(path) = win32::open_file_dialog(
                                        self.hwnd as HWND,
                                        "Choose a Basalt config file",
                                        filter,
                                    ) {
                                        let p = PathBuf::from(&path);
                                        match launch_existing_config(&self.layout, &p) {
                                            Ok(cfg) => {
                                                // A hand-picked config has no presets
                                                // name: clear the launch record so
                                                // the UI falls back to matching the
                                                // served model against the presets.
                                                let cfg_ctx = config_context_hint(&cfg).unwrap_or(0);
                                                let rec = ActiveLaunch {
                                                    preset: String::new(),
                                                    model: String::new(),
                                                    context: cfg_ctx,
                                                    kv: String::new(),
                                                };
                                                save_active_launch(&self.layout, &rec);
                                                self.last_launch = Some(rec);
                                                self.start_basalt_worker(cfg)
                                            }
                                            Err(e) => {
                                                self.last_msg = e.clone();
                                                self.update_status_cached();
                                                self.error(&e);
                                            }
                                        }
                                    }
                                }
                                ui.add_space(2.0);
                                let mut pi = self.settings.pi_sync;
                                let r = ui.checkbox(&mut pi, "Update Pi config on launch");
                                self.record("launch_pi_sync", r.rect);
                                if r.changed() {
                                    self.settings.pi_sync = pi;
                                    let _ = save_app_settings(&self.layout, &self.settings);
                                }
                                // What Pi currently has on disk for the served model.
                                let pi_line = match (self.served.as_ref(), self.pi_ctx) {
                                    (Some(s), Some(c)) if s.context > 0 && c != s.context => {
                                        format!(
                                            "Pi has contextWindow {} for {} — the engine serves {} (it will re-sync on the next poll).",
                                            fmt_num(c as i64),
                                            s.id,
                                            fmt_num(s.context as i64)
                                        )
                                    }
                                    (Some(s), Some(c)) if s.context == c => format!(
                                        "Pi models.json: {} → contextWindow {} (in sync with the running engine).",
                                        s.id,
                                        fmt_num(c as i64)
                                    ),
                                    (Some(s), None) => format!(
                                        "Pi models.json has no entry for {} yet.",
                                        s.id
                                    ),
                                    _ => String::new(),
                                };
                                if !pi_line.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(pi_line)
                                                .font(f_body(10.5))
                                                .color(TEXT_DIM),
                                        )
                                        .wrap(),
                                    );
                                }
                            });
                    });
                    ui.add_space(12.0);
                    let right_w = ui.available_width().max(320.0);
                    ui.vertical(|ui| {
                            ui.set_width(right_w);
                            card_ui(ui, |ui| {
                                let full = ui.available_width();
                                // Model
                                ui.label(
                                    RichText::new("Model").font(f_body(11.0)).color(TEXT_DIM),
                                );
                                let model_text = self
                                    .ed_model
                                    .and_then(|i| self.model_list.get(i).cloned())
                                    .unwrap_or_default();
                                let mut sel_model = self.ed_model;
                                egui::ComboBox::from_id_salt("launch_model")
                                    .selected_text(RichText::new(model_text).color(TEXT))
                                    .width(full)
                                    .show_ui(ui, |ui| {
                                        for (i, m) in self.model_list.iter().enumerate() {
                                            if ui
                                                .selectable_label(sel_model == Some(i), m)
                                                .clicked()
                                            {
                                                sel_model = Some(i);
                                            }
                                        }
                                    });
                                if sel_model != self.ed_model {
                                    self.ed_model = sel_model;
                                }
                                ui.add_space(4.0);
                                ui.columns(2, |cols| {
                                    field_label(&mut cols[0], "Max context (tokens)");
                                    cols[0].add(
                                        egui::TextEdit::singleline(&mut self.ed_context)
                                            .desired_width(f32::INFINITY),
                                    );
                                    field_label(&mut cols[1], "KV cache format");
                                    let kv_text = self
                                        .kv_formats
                                        .get(self.ed_kv)
                                        .cloned()
                                        .unwrap_or_default();
                                    let mut sel_kv = self.ed_kv;
                                    let r = egui::ComboBox::from_id_salt("launch_kv")
                                        .selected_text(RichText::new(kv_text).color(TEXT))
                                        .width(cols[1].available_width())
                                        .show_ui(&mut cols[1], |ui| {
                                            for (i, k) in self.kv_formats.iter().enumerate() {
                                                if ui
                                                    .selectable_label(sel_kv == i, k)
                                                    .clicked()
                                                {
                                                    sel_kv = i;
                                                }
                                            }
                                        })
                                        .response;
                                    let kv_info: Vec<(&str, &str)> = kv_info();
                                    let tip = kv_info
                                        .iter()
                                        .map(|(k, d)| format!("{k}: {d}"))
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    r.on_hover_text(tip);
                                    if sel_kv != self.ed_kv {
                                        self.ed_kv = sel_kv;
                                    }
                                });
                                ui.add_space(4.0);
                                ui.columns(3, |cols| {
                                    field_label(&mut cols[0], "Temperature");
                                    cols[0].add(
                                        egui::TextEdit::singleline(&mut self.ed_temp)
                                            .desired_width(f32::INFINITY),
                                    );
                                    field_label(&mut cols[1], "Top-p");
                                    cols[1].add(
                                        egui::TextEdit::singleline(&mut self.ed_topp)
                                            .desired_width(f32::INFINITY),
                                    );
                                    field_label(&mut cols[2], "Top-k");
                                    cols[2].add(
                                        egui::TextEdit::singleline(&mut self.ed_topk)
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.columns(2, |cols| {
                                    field_label(&mut cols[0], "Reasoning effort");
                                    let mut sel_reason = self.ed_reason;
                                    egui::ComboBox::from_id_salt("launch_reason")
                                        .selected_text(
                                            RichText::new(REASONS[sel_reason]).color(TEXT),
                                        )
                                        .width(cols[0].available_width())
                                        .show_ui(&mut cols[0], |ui| {
                                            for (i, r) in REASONS.iter().enumerate() {
                                                if ui
                                                    .selectable_label(sel_reason == i, *r)
                                                    .clicked()
                                                {
                                                    sel_reason = i;
                                                }
                                            }
                                        });
                                    if sel_reason != self.ed_reason {
                                        self.ed_reason = sel_reason;
                                    }
                                    field_label(&mut cols[1], "Max running (images)");
                                    cols[1].add(
                                        egui::TextEdit::singleline(&mut self.ed_maxrun)
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.columns(3, |cols| {
                                    field_label(&mut cols[0], "RAM reserve (MiB)");
                                    cols[0].add(
                                        egui::TextEdit::singleline(&mut self.ed_ramres)
                                            .desired_width(f32::INFINITY),
                                    );
                                    field_label(&mut cols[1], "VRAM reserve (MiB)");
                                    cols[1].add(
                                        egui::TextEdit::singleline(&mut self.ed_vramres)
                                            .desired_width(f32::INFINITY),
                                    );
                                    field_label(&mut cols[2], "Resident budget (GiB)");
                                    cols[2].add(
                                        egui::TextEdit::singleline(&mut self.ed_resbudget)
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                                ui.add_space(6.0);
                                let r = ui.checkbox(
                                    &mut self.ed_fitmax,
                                    "Fit max tokens to hardware",
                                );
                                self.record("launch_fitmax", r.rect);
                                r.on_hover_text("Let Basalt pick the largest context that fits this GPU/RAM.");
                                ui.add_space(4.0);
                                field_label(ui, "Warnings / notes");
                                let warn_text = if self.warnings.is_empty() {
                                    "(none)".to_string()
                                } else {
                                    self.warnings.clone()
                                };
                                egui::Frame::NONE
                                    .fill(INPUT_BG)
                                    .stroke(Stroke::new(1.0, CARD_BORDER))
                                    .corner_radius(6)
                                    .inner_margin(Margin::same(6))
                                    .show(ui, |ui| {
                                        // Fill the box exactly: content + 2*(margin 6 + stroke 1).
                                        ui.set_width(ui.available_width());
                                        egui::ScrollArea::vertical()
                                            .id_salt("warn_box")
                                            .max_height(70.0)
                                            .auto_shrink([false, false])
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(&warn_text)
                                                            .font(f_body(11.5))
                                                            .color(if self.warnings.is_empty() {
                                                                TEXT_DIM
                                                            } else {
                                                                TEXT
                                                            }),
                                                    )
                                                    .selectable(true)
                                                    .wrap(),
                                                );
                                            });
                                    });
                                ui.add_space(8.0);
                                ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                                    if self.button(
                                        ui,
                                        "launch_go",
                                        "Launch Basalt",
                                        true,
                                        true,
                                    ) {
                                        let p = self.preset_from_editor();
                                        self.do_launch(p);
                                    }
                                });
                            });
                    });
                });
            });
    }

    fn preset_row(
        &mut self,
        ui: &mut egui::Ui,
        idx: usize,
        name: &str,
        selected: bool,
    ) -> bool {
        let w = ui.available_width();
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(w, 28.0), egui::Sense::click());
        if selected {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), ACCENT_SOFT);
            ui.painter().rect_filled(
                egui::Rect::from_min_size(rect.min, egui::vec2(3.0, rect.height())),
                CornerRadius::same(2),
                ACCENT,
            );
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(6), HOVER);
        }
        ui.painter().text(
            egui::pos2(rect.left() + 12.0, rect.center().y),
            Align2::LEFT_CENTER,
            name,
            f_body(12.5),
            if selected { TEXT } else { TEXT },
        );
        self.record(&format!("preset_row_{idx}"), rect);
        resp.clicked()
    }

    fn button_fw(
        &mut self,
        ui: &mut egui::Ui,
        key: &str,
        text: &str,
        primary: bool,
        enabled: bool,
        width: f32,
    ) -> bool {
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(width, 30.0), if enabled { egui::Sense::click() } else { egui::Sense::hover() });
        let hovered = enabled && resp.hovered();
        let down = enabled && resp.is_pointer_button_down_on();
        let fill = if !enabled {
            PANEL
        } else if primary {
            if down {
                ACCENT_PRESSED
            } else if hovered {
                ACCENT_HOVER
            } else {
                ACCENT
            }
        } else if down {
            BTN_PRESSED
        } else if hovered {
            BTN_HOVER
        } else {
            BTN_BG
        };
        let stroke_col = if !enabled { PANEL } else if primary { ACCENT } else { BTN_BORDER };
        let text_col = if !enabled { TEXT_DIM } else if primary { ACCENT_TEXT } else { TEXT };
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(6), fill);
        p.rect_stroke(
            rect,
            CornerRadius::same(6),
            Stroke::new(1.0, stroke_col),
            StrokeKind::Inside,
        );
        p.text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            f_body(12.5),
            text_col,
        );
        self.record(key, rect);
        enabled && resp.clicked()
    }

    // ------------------------------------------------------------ tab: Models

    fn tab_models(&mut self, ui: &mut egui::Ui) {
        self.page_header(ui);
        let rows = self.library_filtered();
        let installed = self.lib.iter().filter(|r| r.installed).count();
        let can_dl = self
            .lib_sel
            .and_then(|i| rows.get(i))
            .map(|r| r.downloadable)
            .unwrap_or(false);

        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                let r = ui.checkbox(&mut self.lib_only_fit, "Only likely fits");
                self.record("models_onlyfit", r.rect);
                let rr = r.on_hover_text("Show only packs whose estimate says they likely fit this PC.");
                if rr.changed() {
                    self.lib_sel = None;
                }
                if self.button(ui, "models_refresh", "Refresh", false, true) {
                    self.refresh_library();
                }
                if self.button(ui, "models_download", "Download selected", true, can_dl) {
                    self.download_selected();
                }
                if self.button(
                    ui,
                    "models_install",
                    "Install selected download",
                    false,
                    true,
                ) {
                    self.install_selected_download();
                }
                ui.label(
                    RichText::new(format!("{} packs · {} installed", self.lib.len(), installed))
                        .font(f_body(11.5))
                        .color(TEXT),
                );
            });
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                if self.button(ui, "models_delete", "Delete selected model", false, true) {
                    self.delete_selected_model();
                }
                if self.button(ui, "models_import", "Import from folder…", false, true) {
                    self.import_models_from_folder();
                }
                if self.button(ui, "models_open", "Open models folder", false, true) {
                    let _ = std::fs::create_dir_all(self.layout.models_dir());
                    win32::open_folder(&self.layout.models_dir());
                }
                if self.button(
                    ui,
                    "models_open_dl",
                    "Open downloads folder",
                    false,
                    true,
                ) {
                    let _ = std::fs::create_dir_all(self.layout.downloads_dir());
                    win32::open_folder(&self.layout.downloads_dir());
                }
            });
        });
        ui.add_space(10.0);
        // Leave room for the detail card plus both 10 px gaps and the
        // vertical item spacing that egui inserts before each card; without
        // that the detail card was pushed past the bottom of the window at
        // the default size and its bottom border got clipped.
        let gap = ui.spacing().item_spacing.y;
        let detail_h = 96.0f32;
        let table_h = (ui.available_height() - detail_h - 10.0 - gap).max(120.0);
        // TableBuilder keeps the header outside the scrolling body, so leave
        // room for it when sizing the body; otherwise the card grows past its
        // budget and squeezes the detail card below it.
        let header_h = 22.0 + ui.visuals().table.cell_margin.sum().y;
        let body_h = (table_h - CARD_CHROME - header_h).max(60.0);
        card_sized_ui(ui, table_h, |ui| {
            let table = TableBuilder::new(ui)
                .id_salt("lib_table")
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::click())
                .cell_layout(UiLayout::left_to_right(Align::Center))
                .min_scrolled_height(body_h)
                .max_scroll_height(body_h)
                // Keep the fixed columns narrow enough that the table fits
                // the card at the 1020x700 default and 900x600 minimum size.
                // If the column minimums exceed the available width, the table
                // (and the detail card below it) grows wider than the panel and
                // clips against the right window edge.
                .column(Column::initial(200.0).at_least(110.0).clip(true))
                .column(Column::initial(96.0).at_least(70.0).clip(true))
                .column(Column::exact(54.0))
                .column(Column::exact(56.0))
                .column(Column::initial(74.0).at_least(60.0).clip(true))
                .column(
                    Column::remainder()
                        .at_least(80.0)
                        .clip(true)
                        .resizable(false),
                );
            table
                .header(22.0, |mut header| {
                    for title in ["Model", "Family", "Installed", "Size", "KV options", "Fit estimate"] {
                        header.col(|ui| {
                            ui.label(
                                RichText::new(title)
                                    .font(f_bold(11.5))
                                    .color(TEXT_DIM),
                            );
                        });
                    }
                })
                .body(|body| {
                    body.rows(22.0, rows.len(), |mut row| {
                        let i = row.index();
                        row.set_selected(self.lib_sel == Some(i));
                        let r = &rows[i];
                        let installed_s = if r.installed { "yes" } else { "—" };
                        let size_s = r
                            .size_gib
                            .map(|v| format!("{v:.1} GiB"))
                            .unwrap_or_else(|| "—".to_string());
                        let kv_s = r.kv.join(", ");
                        let fit_s = format!("{} — {}", r.fit, r.fit_detail);
                        row.col(|ui| {
                            cell_text(ui, &r.name, f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(ui, &r.family_name, f_body(12.0), TEXT_DIM);
                        });
                        row.col(|ui| {
                            cell_text(ui, installed_s, f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(ui, &size_s, f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(ui, &kv_s, f_body(11.5), TEXT_DIM);
                        });
                        row.col(|ui| {
                            cell_text(ui, &fit_s, f_body(11.5), TEXT_DIM);
                        });
                        let resp = row.response();
                        self.record(&format!("models_row_{i}"), resp.rect);
                        if resp.double_clicked() {
                            self.lib_sel = Some(i);
                            self.download_selected();
                        } else if resp.clicked() {
                            self.lib_sel = Some(i);
                        }
                    });
                });
        });
        ui.add_space(10.0);
        let detail = self.library_detail_text();
        // Fill whatever height is left so the card always ends on the panel's
        // bottom margin, even if the table above grew a little.
        let detail_h = ui.available_height().max(48.0);
        let inner_h = (detail_h - CARD_CHROME).max(10.0);
        card_sized_ui(ui, detail_h, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("lib_detail")
                .max_height(inner_h)
                .min_scrolled_height(inner_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&detail).font(f_body(11.5)).color(TEXT),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                });
        });
    }

    // ------------------------------------------------------------ tab: Engine

    fn tab_engine(&mut self, ui: &mut egui::Ui) {
        self.page_header(ui);
        let current = active_release(&self.layout);
        let info_txt = match &current {
            Some(c) => format!("Active release: {}  ·  {} installed", c.tag, self.releases.len()),
            None => format!(
                "No active release (flat root install or none). {} folders found.",
                self.releases.len()
            ),
        };
        card_ui(ui, |ui| {
            ui.label(RichText::new(info_txt).font(f_body(12.5)).color(TEXT));
        });
        ui.add_space(10.0);
        let bottom_h = 42.0f32;
        let table_h = (ui.available_height() - bottom_h).max(120.0);
        let inner_h = (table_h - CARD_CHROME).max(60.0);
        card_sized_ui(ui, table_h, |ui| {
            let rels = self.releases.clone();
            let current_tag = current.as_ref().map(|c| c.tag.clone());
            let table = TableBuilder::new(ui)
                .id_salt("rel_table")
                .striped(true)
                .resizable(true)
                .sense(egui::Sense::click())
                .cell_layout(UiLayout::left_to_right(Align::Center))
                .min_scrolled_height(inner_h)
                .max_scroll_height(inner_h)
                .column(Column::initial(130.0).at_least(70.0).clip(true))
                .column(Column::initial(110.0).at_least(70.0).clip(true))
                .column(Column::exact(60.0))
                .column(Column::remainder().at_least(150.0).clip(true));
            table
                .header(22.0, |mut header| {
                    for title in ["Version", "Status", "Active", "Location"] {
                        header.col(|ui| {
                            ui.label(
                                RichText::new(title)
                                    .font(f_bold(11.5))
                                    .color(TEXT_DIM),
                            );
                        });
                    }
                })
                .body(|body| {
                    body.rows(22.0, rels.len(), |mut row| {
                        let i = row.index();
                        row.set_selected(self.rel_sel == Some(i));
                        let rel = &rels[i];
                        let is_active = current_tag.as_deref() == Some(rel.tag.as_str());
                        let status = if rel.complete() { "complete" } else { "incomplete" };
                        let active = if is_active { "●" } else { "" };
                        let loc = rel.dir.to_string_lossy().into_owned();
                        row.col(|ui| {
                            cell_text(ui, &rel.tag, f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(ui, status, f_body(12.0), TEXT_DIM);
                        });
                        row.col(|ui| {
                            cell_text(ui, active, f_body(12.0), GREEN);
                        });
                        row.col(|ui| {
                            cell_text(ui, &loc, f_body(11.5), TEXT_DIM);
                        });
                        let resp = row.response();
                        self.record(&format!("engine_row_{i}"), resp.rect);
                        if resp.clicked() {
                            self.rel_sel = Some(i);
                        }
                    });
                });
        });
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            if self.button(ui, "engine_activate", "Activate selected", false, true) {
                self.activate_selected_release();
            }
            if self.button(ui, "engine_check", "Check for updates", true, true) {
                self.check_for_updates();
            }
            if self.button(ui, "engine_open", "Open releases folder", false, true) {
                win32::open_folder(&self.layout.releases_dir());
            }
            if self.button(ui, "engine_clean", "Clean up old releases", false, true) {
                self.clean_up_releases();
            }
        });
    }

    // ------------------------------------------------------------ tab: Search

    fn tab_search(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.page_header(ui);
                let info = self.search_info.clone();
                let installed = self.search_installed;
                card_ui(ui, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(info).font(f_body(12.5)).color(TEXT))
                            .wrap(),
                    );
                    if installed {
                        let url = format!("http://127.0.0.1:{SEARXNG_PORT}");
                        let link = ui.add(
                            egui::Label::new(
                                RichText::new(format!("Web UI: {url}"))
                                    .font(f_body(12.0))
                                    .color(ACCENT),
                            )
                            .sense(egui::Sense::click()),
                        );
                        if link.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if link.clicked() {
                            win32::open_url(&url);
                        }
                    }
                });
                ui.add_space(10.0);
                card_ui(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if self.button(ui, "search_start", "Start SearXNG", false, true) {
                            self.start_searxng_worker();
                        }
                        if self.button(ui, "search_stop", "Stop SearXNG", false, true) {
                            self.stop_service(
                                "SearXNG",
                                SEARXNG_PORT,
                                &["python.exe", "pythonw.exe"],
                            );
                        }
                        if self.button(ui, "search_open_ui", "Open web UI", false, true) {
                            win32::open_url(&format!("http://127.0.0.1:{SEARXNG_PORT}"));
                        }
                        if self.button(ui, "search_settings", "Edit settings.yml", false, true) {
                            if self.layout.searxng_settings().is_file() {
                                win32::open_folder(&self.layout.searxng_settings());
                            } else {
                                self.info(
                                    "SearXNG settings.yml does not exist yet. Install SearXNG first.",
                                    "Beacon",
                                );
                            }
                        }
                        if self.button(ui, "search_folder", "Open folder", false, true) {
                            let _ = std::fs::create_dir_all(&self.layout.searxng_root);
                            win32::open_folder(&self.layout.searxng_root);
                        }
                    });
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        let install_label = if installed {
                            "Update SearXNG"
                        } else {
                            "Install SearXNG"
                        };
                        if self.button(ui, "search_install", install_label, true, true) {
                            self.start_searxng_install(None);
                        }
                        if self.button(ui, "search_check", "Check for updates", false, true) {
                            self.check_searxng_updates();
                        }
                        if self.button(ui, "search_repair", "Repair dependencies", false, true) {
                            self.repair_searxng_deps();
                        }
                    });
                });
                ui.add_space(10.0);
                let body = self.search_body.clone();
                card_ui(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("search_detail")
                        .max_height(300.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&body)
                                        .font(f_body(11.5))
                                        .color(TEXT_DIM),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        });
                });
            });
    }

    // ------------------------------------------------------------ tab: Logs

    fn tab_logs(&mut self, ui: &mut egui::Ui) {
        self.page_header(ui);
        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Log file:").font(f_body(12.0)).color(TEXT_DIM));
                let mut sel = self.log_source;
                let resp = egui::ComboBox::from_id_salt("log_source")
                    .selected_text(
                        RichText::new(LOG_SOURCES[self.log_source].0).color(TEXT),
                    )
                    .width(230.0)
                    .show_ui(ui, |ui| {
                        for (i, (name, _)) in LOG_SOURCES.iter().enumerate() {
                            let r = ui.selectable_label(sel == i, *name);
                            self.record(&format!("logs_source_opt_{i}"), r.rect);
                            if r.clicked() {
                                sel = i;
                            }
                        }
                    })
                    .response;
                self.record("logs_source", resp.rect);
                if sel != self.log_source {
                    self.log_source = sel;
                    self.log_cache.clear();
                    self.log_follow = true;
                    self.tick_log();
                    self.next_log = Instant::now() + Duration::from_secs(1);
                }
                if self.button(ui, "logs_open", "Open folder", false, true) {
                    let path = LOG_SOURCES[self.log_source].1(&self.layout);
                    if let Some(dir) = path.parent() {
                        win32::open_folder(dir);
                    }
                }
            });
        });
        ui.add_space(10.0);
        let h = ui.available_height();
        let log_text = if self.log_cache.is_empty() {
            "(no log output yet)".to_string()
        } else {
            self.log_cache.clone()
        };
        let follow = self.log_follow;
        let inner_h = (h - CARD_CHROME).max(60.0);
        let mut out_opt: Option<(f32, f32, egui::Rect)> = None;
        card_sized_ui(ui, h, |ui| {
            ui.set_min_height(inner_h);
            let out = egui::ScrollArea::vertical()
                .id_salt("log_view")
                .auto_shrink([false, false])
                .stick_to_bottom(follow)
                .max_height(inner_h)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&log_text)
                                .font(f_mono(11.5))
                                .color(TEXT),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                });
            out_opt = Some((
                out.state.clamped_offset().y,
                (out.content_size.y - out.inner_rect.height()).max(0.0),
                out.inner_rect,
            ));
        });
        if let Some((off_y, max_off, rect)) = out_opt {
            let (scroll_delta, pointer_pos) = ui.ctx().input(|i| (i.smooth_scroll_delta.y, i.pointer.latest_pos()));
            let scrolled_up = pointer_pos.map(|p| rect.contains(p)).unwrap_or(false) && scroll_delta > 0.5;
            let at_bottom = max_off <= 0.5 || off_y >= max_off - 4.0;
            if scrolled_up {
                self.log_follow = false;
            } else if at_bottom {
                self.log_follow = true;
            }
        }
    }

    // ------------------------------------------------------------ tab: Gateway

    fn refresh_gw_keys(&mut self) {
        let dir = gateway::state_dir(&self.layout);
        match gateway::load_keys(&gateway::config_path(&dir)) {
            Ok(keys) => {
                self.gw_keys = keys;
                self.gw_keys_err = None;
                if let Some(i) = self.gw_sel_key {
                    if i >= self.gw_keys.len() {
                        self.gw_sel_key = None;
                    }
                }
            }
            Err(e) => {
                self.gw_keys.clear();
                self.gw_sel_key = None;
                self.gw_keys_err = Some(e);
            }
        }
    }

    fn spawn_gw_status(&mut self) {
        if self.gw_status_inflight {
            return;
        }
        self.gw_status_inflight = true;
        self.next_gw_status = Instant::now() + Duration::from_secs(5);
        let dir = gateway::state_dir(&self.layout);
        self.spawn_worker(move || WorkerResult::GwStatus {
            st: gateway::status(&dir),
        });
    }

    fn start_gw_probe(&mut self) {
        if self.gw_busy {
            return;
        }
        self.gw_busy = true;
        self.gw_probe = None;
        let dir = gateway::state_dir(&self.layout);
        let key = self.gw_test_key.trim().to_string();
        let key_opt = if key.is_empty() { None } else { Some(key) };
        self.spawn_worker(move || WorkerResult::GwProbe {
            report: gateway::probe(&dir, key_opt.as_deref()),
        });
    }

    fn tab_gateway(&mut self, ui: &mut egui::Ui) {
        self.page_header(ui);
        egui::ScrollArea::vertical()
            .id_salt("gw_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                self.gw_status_card(ui);
                ui.add_space(10.0);
                self.gw_public_access_card(ui);
                ui.add_space(10.0);
                self.gw_live_card(ui);
                ui.add_space(10.0);
                self.gw_usage_card(ui);
                ui.add_space(10.0);
                self.gw_keys_card(ui);
                ui.add_space(10.0);
                self.gw_test_card(ui);
                ui.add_space(4.0);
            });
    }

    /// Status of the embedded gateway + its controls (restart, open folder).
    fn gw_status_card(&mut self, ui: &mut egui::Ui) {
        let dir = gateway::state_dir(&self.layout);
        // Cheap read of the background status poll; no TCP connect in the UI thread.
        let running = self
            .gw_status
            .as_ref()
            .map(|s| {
                s.checks
                    .iter()
                    .any(|c| c.label == "Embedded gateway" && c.state == CheckState::Ok)
            })
            .unwrap_or(false);
        let addr = crate::embed_gateway::running_addr();
        // Tunnel / TLS edge state lives in the public-access card; the embedded
        // gateway state is the header line here — don't repeat them.
        let checks: Vec<Check> = self
            .gw_status
            .as_ref()
            .map(|s| {
                s.checks
                    .iter()
                    .filter(|c| !matches!(c.label, "Embedded gateway" | "Public tunnel" | "TLS edge"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let have_status = self.gw_status.is_some();
        let busy = self.gw_busy;
        let mut do_open_dir = false;
        let mut do_restart = false;
        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Gateway").font(f_bold(15.0)).color(TEXT));
                ui.add_space(8.0);
                let (col, label) = if running {
                    (
                        GREEN,
                        match addr {
                            Some(a) => format!("running on {a}"),
                            None => "running".to_string(),
                        },
                    )
                } else {
                    (RED, "stopped".to_string())
                };
                ui.label(RichText::new(label).font(f_bold(12.5)).color(col));
                ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                    if self.button_tip(
                        ui,
                        "gw_restart",
                        "Restart gateway",
                        false,
                        !busy,
                        Some("Restart the in-process listener on port 8787. Keys reload automatically; in-flight API requests fail."),
                    ) {
                        do_restart = true;
                    }
                    if self.button_tip(
                        ui,
                        "gw_open_dir",
                        "Open state folder",
                        false,
                        true,
                        Some("gateway.json, relay.json, usage.jsonl and ACME certs"),
                    ) {
                        do_open_dir = true;
                    }
                    if busy {
                        ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                    }
                });
            });
            ui.add_space(4.0);
            if !have_status {
                ui.label(
                    RichText::new("Checking gateway…")
                        .font(f_body(12.0))
                        .color(TEXT_DIM),
                );
            }
            for c in &checks {
                let col = match c.state {
                    CheckState::Ok => GREEN,
                    CheckState::Warn => YELLOW,
                    CheckState::Fail => RED,
                };
                ui.horizontal(|ui| {
                    let (r, _) =
                        ui.allocate_exact_size(egui::vec2(12.0, 18.0), egui::Sense::hover());
                    ui.painter().circle_filled(r.center(), 5.0, col);
                    ui.add_sized(
                        [150.0, 20.0],
                        egui::Label::new(RichText::new(c.label).font(f_bold(12.5)).color(TEXT)),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&c.detail).font(f_body(12.0)).color(TEXT_DIM),
                        )
                        .wrap(),
                    );
                });
            }
        });
        if do_open_dir {
            let _ = std::fs::create_dir_all(&dir);
            win32::open_folder(&dir);
        }
        if do_restart {
            self.confirm(
                "Restart gateway",
                "Restart the embedded gateway now?\n\nThe in-process listener on port 8787 is stopped and started again; keys reload automatically. In-flight API requests will fail.",
                PendingAction::GwRestartGateway,
            );
        }
    }

    /// Start/stop the TLS edge + tunnel according to `self.relay_cfg`.
    fn apply_relay(&mut self) -> Result<String, String> {
        let port: u16 = self
            .relay_port_buf
            .trim()
            .parse()
            .map_err(|_| "tunnel port must be a number (1-65535)".to_string())?;
        if port == 0 {
            return Err("tunnel port must be 1-65535".into());
        }
        self.relay_cfg.port = port;
        if self.relay_cfg.enabled {
            let dir = gateway::state_dir(&self.layout);
            // relay.json is already saved as enabled; refuse unlimited limits.
            crate::embed_gateway::validate_public(&gateway::config_path(&dir))?;
            let cache = dir.join("certs");
            let edge_msg = crate::edge::start(
                &self.relay_cfg.domain,
                &self.relay_cfg.email,
                self.relay_cfg.acme_production,
                &cache,
                "127.0.0.1:8787",
            )?;
            if let Err(e) = crate::tunnel::start(&self.relay_cfg) {
                crate::edge::stop();
                return Err(e);
            }
            log_line(&self.layout, &format!("Public access: {edge_msg}"));
            Ok(format!(
                "Public access enabled for https://{} (tunnel → {}:{})",
                self.relay_cfg.domain.trim(),
                self.relay_cfg.host.trim(),
                self.relay_cfg.port
            ))
        } else {
            crate::tunnel::stop();
            crate::edge::stop();
            Ok("Public access stopped".into())
        }
    }

    /// Relay + TLS edge: one card with state, public URL and the settings form.
    fn gw_public_access_card(&mut self, ui: &mut egui::Ui) {
        let busy = self.gw_busy;
        let ts = crate::tunnel::status();
        let tunnel_running = crate::tunnel::is_running();
        let edge_up = crate::edge::is_running();
        let edge_text = crate::edge::status_text();
        let active = tunnel_running || edge_up;
        let online = ts.connected && edge_up;
        let mut do_apply = false;
        let mut do_stop = false;
        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Public access").font(f_bold(15.0)).color(TEXT));
                ui.add_space(8.0);
                let (col, label) = if online {
                    (GREEN, "online".to_string())
                } else if active {
                    (
                        YELLOW,
                        if ts.connected {
                            "TLS edge starting…".to_string()
                        } else {
                            "connecting…".to_string()
                        },
                    )
                } else {
                    (TEXT_DIM, "off".to_string())
                };
                ui.label(RichText::new(label).font(f_bold(12.5)).color(col));
            });
            let domain = self.relay_cfg.domain.trim().to_string();
            if !domain.is_empty() && (active || self.relay_cfg.enabled) {
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!("https://{domain}/v1/..."))
                        .font(f_mono(13.0))
                        .color(if online { TEXT } else { TEXT_DIM }),
                );
            }
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Calls go through the relay VM (deploy/relay/relayd.py) → pinned-TLS tunnel → Beacon's TLS edge → embedded gateway. Keys, quotas and rate limits apply to every public call.",
                    )
                    .font(f_body(12.0))
                    .color(TEXT_DIM),
                )
                .wrap(),
            );
            let mut details: Vec<String> = Vec::new();
            if tunnel_running && !ts.detail.is_empty() {
                details.push(format!("Tunnel: {}", ts.detail));
            }
            if tunnel_running && ts.connected {
                if ts.connected_since > 0 {
                    let up = unix_now().saturating_sub(ts.connected_since);
                    details.push(format!("up {}", fmt_uptime(up)));
                }
                details.push(format!(
                    "{} stream{} open, {} total",
                    ts.streams_active,
                    if ts.streams_active == 1 { "" } else { "s" },
                    ts.streams_total
                ));
                details.push(format!(
                    "↑{} ↓{}",
                    fmt_bytes(ts.bytes_up),
                    fmt_bytes(ts.bytes_down)
                ));
                if ts.reconnects > 0 {
                    details.push(format!("{} reconnect{}", ts.reconnects, if ts.reconnects == 1 { "" } else { "s" }));
                }
            }
            if !ts.last_error.is_empty() && (!ts.connected || ts.last_error_age_s < 300) {
                details.push(format!(
                    "last error {} ago: {}",
                    fmt_uptime(ts.last_error_age_s),
                    ts.last_error
                ));
            }
            if edge_up && !edge_text.is_empty() {
                details.push(format!("Edge: {edge_text}"));
            }
            if !details.is_empty() {
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(details.join("  ·  "))
                            .font(f_body(11.5))
                            .color(TEXT_DIM),
                    )
                    .wrap(),
                );
            }
            ui.add_space(8.0);

            let field_w = (ui.available_width() - 130.0).max(240.0);
            egui::Grid::new("relay_grid")
                .num_columns(2)
                .spacing([10.0, 8.0])
                .show(ui, |ui| {
                    field_label(ui, "VM host");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_cfg.host)
                            .id_salt("relay_host")
                            .desired_width(field_w)
                            .font(f_mono(13.0))
                            .hint_text("relay VM address or IP"),
                    );
                    ui.end_row();
                    field_label(ui, "Tunnel port");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_port_buf)
                            .id_salt("relay_port")
                            .desired_width(field_w)
                            .font(f_mono(13.0))
                            .hint_text("80 (shared with the HTTP redirect)"),
                    );
                    ui.end_row();
                    field_label(ui, "Public domain");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_cfg.domain)
                            .id_salt("relay_domain")
                            .desired_width(field_w)
                            .font(f_mono(13.0))
                            .hint_text("llm.example.com"),
                    );
                    ui.end_row();
                    field_label(ui, "ACME email");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_cfg.email)
                            .id_salt("relay_email")
                            .desired_width(field_w)
                            .font(f_mono(13.0))
                            .hint_text("optional Let's Encrypt contact"),
                    );
                    ui.end_row();
                    field_label(ui, "Tunnel token");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_cfg.token)
                            .id_salt("relay_token")
                            .password(true)
                            .desired_width(field_w)
                            .font(f_mono(13.0))
                            .hint_text("from /etc/llm-relay/token on the VM"),
                    );
                    ui.end_row();
                    field_label(ui, "Cert pin (SHA-256)");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.relay_cfg.pin_sha256)
                            .id_salt("relay_pin")
                            .desired_width(field_w)
                            .font(f_mono(12.0))
                            .hint_text("relay TLS certificate fingerprint printed by setup-relay.sh"),
                    );
                    ui.end_row();
                });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.checkbox(
                    &mut self.relay_cfg.acme_production,
                    RichText::new("Let's Encrypt production (uncheck for staging)").font(f_body(12.0)),
                );
                ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                    if active {
                        if self.button(ui, "relay_stop", "Stop", false, !busy) {
                            do_stop = true;
                        }
                        ui.add_space(6.0);
                        if self.button_tip(
                            ui,
                            "relay_apply",
                            "Save & restart",
                            true,
                            !busy,
                            Some("Save these settings and restart the tunnel + TLS edge"),
                        ) {
                            do_apply = true;
                        }
                    } else if self.button_tip(
                        ui,
                        "relay_apply",
                        "Start public access",
                        true,
                        !busy,
                        Some("Save these settings, start the TLS edge and connect the tunnel"),
                    ) {
                        do_apply = true;
                    }
                });
            });
        });
        if do_apply {
            self.relay_cfg.enabled = true;
            let dir = gateway::state_dir(&self.layout);
            let path = crate::tunnel::config_path(&dir);
            match crate::tunnel::save_config(&path, &self.relay_cfg) {
                Ok(()) => match self.apply_relay() {
                    Ok(msg) => {
                        self.last_msg = msg.clone();
                        log_line(&self.layout, &format!("Public access: {msg}"));
                        self.spawn_gw_status();
                    }
                    Err(e) => self.error(&format!("Public access failed: {e}")),
                },
                Err(e) => self.error(&format!("Could not save relay config: {e}")),
            }
        }
        if do_stop {
            self.relay_cfg.enabled = false;
            let dir = gateway::state_dir(&self.layout);
            let path = crate::tunnel::config_path(&dir);
            let _ = crate::tunnel::save_config(&path, &self.relay_cfg);
            let _ = self.apply_relay();
            self.last_msg = "Public access stopped".into();
            self.spawn_gw_status();
        }
    }

    /// Live in-process counters: in-flight requests, queue, per-key RPM/quota
    /// and the most recent requests. Read straight from the running gateway.
    fn gw_live_card(&mut self, ui: &mut egui::Ui) {
        let live = crate::embed_gateway::live_snapshot();
        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Live").font(f_bold(15.0)).color(TEXT));
                ui.add_space(8.0);
                match &live {
                    Some(l) => {
                        ui.label(
                            RichText::new(format!(
                                "{} request{} since start · {} error{}",
                                l.requests_total,
                                if l.requests_total == 1 { "" } else { "s" },
                                l.errors_total,
                                if l.errors_total == 1 { "" } else { "s" }
                            ))
                            .font(f_body(12.5))
                            .color(TEXT_DIM),
                        );
                    }
                    None => {
                        ui.label(RichText::new("gateway stopped").font(f_body(12.5)).color(TEXT_DIM));
                    }
                }
            });
            let Some(l) = &live else {
                ui.add_space(2.0);
                ui.label(
                    RichText::new("Start the gateway to see live requests.")
                        .font(f_body(12.0))
                        .color(TEXT_DIM),
                );
                return;
            };
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                let conc = if l.conc_limit == 0 {
                    format!("{} (unlimited)", l.conc_used)
                } else {
                    format!("{} / {}", l.conc_used, l.conc_limit)
                };
                chip(ui, "In flight", &l.in_flight.to_string(), if l.in_flight > 0 { ACCENT } else { TEXT });
                chip(ui, "Concurrency", &conc, if l.conc_limit > 0 && l.conc_used >= l.conc_limit as usize { YELLOW } else { TEXT });
                chip(ui, "Queued", &l.queued.to_string(), if l.queued > 0 { YELLOW } else { TEXT });
            });
            if !l.keys.is_empty() {
                ui.add_space(4.0);
                for k in &l.keys {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [120.0, 18.0],
                            egui::Label::new(RichText::new(&k.name).font(f_bold(12.5)).color(TEXT)),
                        );
                        let rpm = if k.rpm_limit == 0 {
                            format!("{} req/min (unlimited)", k.rpm_used)
                        } else {
                            format!("{} / {} req/min", k.rpm_used, k.rpm_limit)
                        };
                        let rpm_col = if k.rpm_limit > 0 && k.rpm_used as u64 >= k.rpm_limit { YELLOW } else { TEXT_DIM };
                        ui.label(RichText::new(rpm).font(f_body(11.5)).color(rpm_col));
                        ui.add_space(8.0);
                        let q = if k.daily_limit == 0 {
                            format!("{} tokens today (unlimited)", fmt_count(k.today_tokens))
                        } else {
                            format!("{} / {} tokens today", fmt_count(k.today_tokens), fmt_count(k.daily_limit))
                        };
                        let q_col = if k.daily_limit > 0 && k.today_tokens >= k.daily_limit { RED } else { TEXT_DIM };
                        ui.label(RichText::new(q).font(f_body(11.5)).color(q_col));
                        if k.in_flight > 0 {
                            ui.add_space(8.0);
                            ui.label(RichText::new(format!("{} active", k.in_flight)).font(f_bold(11.5)).color(ACCENT));
                        }
                    });
                }
            }
            ui.add_space(6.0);
            if l.recent.is_empty() {
                ui.label(
                    RichText::new("No requests yet.")
                        .font(f_body(12.0))
                        .color(TEXT_DIM),
                );
                return;
            }
            // Newest first.
            let rows: Vec<&crate::embed_gateway::LiveRequest> = l.recent.iter().rev().collect();
            let body_h = (rows.len() as f32 * 22.0 + 26.0).clamp(60.0, 210.0);
            TableBuilder::new(ui)
                .id_salt("gw_live_table")
                .striped(true)
                .resizable(false)
                .cell_layout(UiLayout::left_to_right(Align::Center))
                .min_scrolled_height(body_h)
                .max_scroll_height(body_h)
                .column(Column::exact(58.0))
                .column(Column::initial(96.0).at_least(60.0).clip(true))
                .column(Column::initial(150.0).at_least(90.0).clip(true))
                .column(Column::exact(40.0))
                .column(Column::exact(58.0))
                .column(Column::exact(72.0))
                .column(Column::remainder().at_least(90.0).clip(true))
                .header(22.0, |mut header| {
                    for title in ["Time", "Key", "Path", "HTTP", "ms", "Tokens", "Peer"] {
                        header.col(|ui| {
                            ui.label(RichText::new(title).font(f_bold(11.5)).color(TEXT_DIM));
                        });
                    }
                })
                .body(|body| {
                    body.rows(22.0, rows.len(), |mut row| {
                        let r = rows[row.index()];
                        let time = r.ts.get(11..19).unwrap_or(&r.ts);
                        let status_col = if r.status == 200 {
                            GREEN
                        } else if r.status == 499 || r.status == 429 {
                            YELLOW
                        } else {
                            RED
                        };
                        let tokens = r.prompt_tokens.saturating_add(r.completion_tokens);
                        row.col(|ui| {
                            cell_text(ui, time, f_mono(11.5), TEXT_DIM);
                        });
                        row.col(|ui| {
                            cell_text(ui, &r.key, f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(ui, &r.path, f_mono(11.5), TEXT_DIM);
                        });
                        row.col(|ui| {
                            cell_text(ui, &r.status.to_string(), f_bold(12.0), status_col);
                        });
                        row.col(|ui| {
                            cell_text(ui, &r.ms.to_string(), f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(ui, &fmt_count(tokens), f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            let peer = if r.ip.is_empty() { "local" } else { &r.ip };
                            cell_text(ui, peer, f_mono(11.5), TEXT_DIM);
                        });
                    });
                });
        });
    }

    /// Usage rollup: today / 7 days / 30 days per key, plus a daily bar chart.
    /// Aggregated on the status-poll worker from usage.jsonl + usage-daily.jsonl.
    fn gw_usage_card(&mut self, ui: &mut egui::Ui) {
        let usage = self.gw_status.as_ref().map(|s| s.usage.clone());
        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Usage").font(f_bold(15.0)).color(TEXT));
                ui.add_space(8.0);
                match &usage {
                    Some(u) if u.loaded => {
                        ui.label(
                            RichText::new(format!(
                                "{} tokens / {} requests in the last 30 days",
                                fmt_count(u.month_tokens),
                                u.month_requests
                            ))
                            .font(f_body(12.5))
                            .color(TEXT_DIM),
                        );
                    }
                    Some(_) => {
                        ui.label(RichText::new("no requests recorded yet").font(f_body(12.5)).color(TEXT_DIM));
                    }
                    None => {
                        ui.label(RichText::new("loading…").font(f_body(12.5)).color(TEXT_DIM));
                    }
                }
            });
            let Some(u) = &usage else { return };
            if !u.days.is_empty() {
                ui.add_space(8.0);
                draw_day_bars(ui, &u.days);
            }
            if u.keys.is_empty() {
                return;
            }
            ui.add_space(8.0);
            let rows = &u.keys;
            let body_h = (rows.len() as f32 * 24.0 + 28.0).clamp(56.0, 176.0);
            TableBuilder::new(ui)
                .id_salt("gw_usage_table")
                .striped(true)
                .resizable(false)
                .cell_layout(UiLayout::left_to_right(Align::Center))
                .min_scrolled_height(body_h)
                .max_scroll_height(body_h)
                .column(Column::initial(130.0).at_least(70.0).clip(true))
                .column(Column::exact(78.0))
                .column(Column::exact(96.0))
                .column(Column::exact(120.0))
                .column(Column::exact(56.0))
                .column(Column::exact(62.0))
                .column(Column::remainder().at_least(80.0).clip(true))
                .header(22.0, |mut header| {
                    for title in ["Key", "Today", "7 days", "30 days", "Errors", "Avg ms", "In / out (30d)"] {
                        header.col(|ui| {
                            ui.label(RichText::new(title).font(f_bold(11.5)).color(TEXT_DIM));
                        });
                    }
                })
                .body(|body| {
                    body.rows(24.0, rows.len(), |mut row| {
                        let k = &rows[row.index()];
                        row.col(|ui| {
                            cell_text(ui, &k.key, f_body(12.5), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(ui, &fmt_count(k.today_tokens), f_body(12.0), TEXT);
                        });
                        row.col(|ui| {
                            cell_text(
                                ui,
                                &format!("{} / {}", fmt_count(k.week_tokens), k.week_requests),
                                f_body(12.0),
                                TEXT,
                            );
                        });
                        row.col(|ui| {
                            cell_text(
                                ui,
                                &format!("{} / {}", fmt_count(k.month_tokens), k.month_requests),
                                f_body(12.0),
                                TEXT,
                            );
                        });
                        row.col(|ui| {
                            cell_text(
                                ui,
                                &k.month_errors.to_string(),
                                f_body(12.0),
                                if k.month_errors > 0 { YELLOW } else { TEXT_DIM },
                            );
                        });
                        row.col(|ui| {
                            cell_text(ui, &k.month_avg_ms.to_string(), f_body(12.0), TEXT_DIM);
                        });
                        row.col(|ui| {
                            cell_text(
                                ui,
                                &format!(
                                    "{} / {}",
                                    fmt_count(k.month_prompt),
                                    fmt_count(k.month_completion)
                                ),
                                f_body(12.0),
                                TEXT_DIM,
                            );
                        });
                    });
                });
        });
    }

    fn gw_keys_card(&mut self, ui: &mut egui::Ui) {
        let keys: Vec<KeyEntry> = self.gw_keys.clone();
        let err = self.gw_keys_err.clone();
        card_ui(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Keys").font(f_bold(15.0)).color(TEXT));
                ui.add_space(8.0);
                ui.label(
                    RichText::new(format!(
                        "{} key{}",
                        keys.len(),
                        if keys.len() == 1 { "" } else { "s" }
                    ))
                    .font(f_body(12.5))
                    .color(TEXT_DIM),
                );
            });
            ui.add_space(4.0);
            if let Some(e) = &err {
                ui.label(RichText::new(e).font(f_body(12.0)).color(RED));
            }
            if !keys.is_empty() {
                // Never pass 0 here: an inner ScrollArea (the table body) inside the
                // tab's outer ScrollArea collapses to zero height without a positive
                // min_scrolled_height (egui issue #1097).
                let body_h = (keys.len() as f32 * 24.0 + 4.0).clamp(64.0, 176.0);
                TableBuilder::new(ui)
                    .id_salt("gw_keys_table")
                    .striped(true)
                    .resizable(true)
                    .sense(egui::Sense::click())
                    .cell_layout(UiLayout::left_to_right(Align::Center))
                    .min_scrolled_height(body_h)
                    .max_scroll_height(176.0)
                    .column(Column::initial(180.0).at_least(100.0).clip(true))
                    .column(Column::initial(120.0).at_least(80.0).clip(true))
                    .column(Column::initial(80.0).at_least(50.0).clip(true))
                    .column(
                        Column::remainder()
                            .at_least(120.0)
                            .clip(true)
                            .resizable(false),
                    )
                    .header(24.0, |mut header| {
                        for title in ["Name", "Daily tokens", "RPM", "Hash"] {
                            header.col(|ui| {
                                ui.label(
                                    RichText::new(title)
                                        .font(f_bold(12.0))
                                        .color(TEXT_DIM),
                                );
                            });
                        }
                    })
                    .body(|body| {
                        body.rows(24.0, keys.len(), |mut row| {
                            let i = row.index();
                            row.set_selected(self.gw_sel_key == Some(i));
                            let k = &keys[i];
                            let daily_s = if k.daily_tokens == 0 {
                                "unlimited".to_string()
                            } else {
                                k.daily_tokens.to_string()
                            };
                            let rpm_s = if k.rpm == 0 {
                                "unlimited".to_string()
                            } else {
                                k.rpm.to_string()
                            };
                            row.col(|ui| {
                                cell_text(ui, &k.name, f_body(12.5), TEXT);
                            });
                            row.col(|ui| {
                                cell_text(ui, &daily_s, f_body(12.5), TEXT);
                            });
                            row.col(|ui| {
                                cell_text(ui, &rpm_s, f_body(12.5), TEXT);
                            });
                            row.col(|ui| {
                                cell_text(ui, &k.hash_prefix, f_mono(12.0), TEXT_DIM);
                            });
                            let resp = row.response();
                            self.record(&format!("gw_row_{i}"), resp.rect);
                            if resp.clicked() {
                                self.gw_sel_key = Some(i);
                            }
                        });
                    });
            } else {
                ui.label(
                    RichText::new("No keys yet — create one below.")
                        .font(f_body(12.0))
                        .color(TEXT_DIM),
                );
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let can_revoke = self
                    .gw_sel_key
                    .and_then(|i| self.gw_keys.get(i))
                    .is_some();
                if self.button(ui, "gw_revoke", "Revoke selected", false, can_revoke) {
                    if let Some(k) = self.gw_sel_key.and_then(|i| self.gw_keys.get(i)).cloned() {
                        self.confirm(
                            "Revoke key",
                            &format!(
                                "Revoke key '{}'?\n\nClients using it will get 401 immediately. This cannot be undone.",
                                k.name
                            ),
                            PendingAction::GwRevokeKey(k.name.clone()),
                        );
                    }
                }
                if self.gw_sel_key.is_none() && !keys.is_empty() {
                    ui.label(
                        RichText::new("select a row to revoke it")
                            .font(f_body(11.5))
                            .color(TEXT_DIM),
                    );
                }
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                field_label(ui, "Name");
                ui.add(
                    egui::TextEdit::singleline(&mut self.gw_new_name)
                        .id_salt("gw_new_name")
                        .desired_width(140.0)
                        .font(f_body(13.0))
                        .hint_text("friend's name"),
                );
                field_label(ui, "Daily tokens");
                ui.add(
                    egui::TextEdit::singleline(&mut self.gw_new_daily)
                        .id_salt("gw_new_daily")
                        .desired_width(96.0)
                        .font(f_body(13.0))
                        .hint_text("default"),
                );
                field_label(ui, "RPM");
                ui.add(
                    egui::TextEdit::singleline(&mut self.gw_new_rpm)
                        .id_salt("gw_new_rpm")
                        .desired_width(72.0)
                        .font(f_body(13.0))
                        .hint_text("default"),
                );
                if self.button(ui, "gw_create", "Create key", true, true) {
                    let name = self.gw_new_name.trim().to_string();
                    let parse_num = |s: &str, what: &str| -> Result<Option<u64>, String> {
                        let t = s.trim();
                        if t.is_empty() {
                            Ok(None)
                        } else {
                            t.parse::<u64>()
                                .map(Some)
                                .map_err(|_| format!("{what} must be a non-negative whole number"))
                        }
                    };
                    let res = (|| -> Result<(KeyEntry, String), String> {
                        let daily = parse_num(&self.gw_new_daily, "Daily tokens")?;
                        let rpm = parse_num(&self.gw_new_rpm, "RPM")?;
                        let dir = gateway::state_dir(&self.layout);
                        gateway::add_key(&gateway::config_path(&dir), &name, daily, rpm)
                    })();
                    match res {
                        Ok((entry, token)) => {
                            self.gw_created = Some((entry.name.clone(), token));
                            self.gw_new_name.clear();
                            self.gw_new_daily.clear();
                            self.gw_new_rpm.clear();
                            self.gw_form_err = None;
                            self.last_msg = format!("Key '{}' created — applied immediately", entry.name);
                            self.refresh_gw_keys();
                            self.spawn_gw_status();
                        }
                        Err(e) => self.gw_form_err = Some(e),
                    }
                }
            });
            if let Some(e) = &self.gw_form_err {
                ui.label(RichText::new(e).font(f_body(12.0)).color(RED));
            }
        });
    }

    fn gw_test_card(&mut self, ui: &mut egui::Ui) {
        let busy = self.gw_busy;
        let probe = self.gw_probe.clone();
        card_ui(ui, |ui| {
            ui.label(RichText::new("Test a key").font(f_bold(15.0)).color(TEXT));
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Paste an API key to verify it against the embedded gateway. Keys are stored only as hashes, so the fk_... value is shown once when created — never stored. The pasted key is not saved.",
                    )
                    .font(f_body(12.0))
                    .color(TEXT_DIM),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.gw_test_key)
                        .id_salt("gw_test_key")
                        .password(true)
                        .desired_width(340.0)
                        .font(f_mono(13.0))
                        .hint_text("fk_name_…"),
                );
                let label = if busy { "Testing…" } else { "Test key" };
                if self.button(ui, "gw_test", label, true, !busy) {
                    self.start_gw_probe();
                }
                if busy {
                    ui.add(egui::Spinner::new().size(14.0).color(ACCENT));
                }
            });
            if let Some(rep) = &probe {
                ui.add_space(8.0);
                for s in &rep.steps {
                    let col = if s.ok { GREEN } else { RED };
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(
                            egui::vec2(14.0, 18.0),
                            egui::Sense::hover(),
                        );
                        ui.painter().circle_filled(r.center(), 4.5, col);
                        ui.add_sized(
                            [180.0, 20.0],
                            egui::Label::new(
                                RichText::new(&s.name).font(f_body(12.5)).color(TEXT),
                            ),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new(&s.detail).font(f_body(12.0)).color(TEXT_DIM),
                            )
                            .wrap(),
                        );
                    });
                }
                ui.add_space(4.0);
                let all_ok = rep.steps.iter().all(|s| s.ok);
                ui.label(
                    RichText::new(&rep.summary)
                        .font(f_bold(13.0))
                        .color(if all_ok { GREEN } else { RED }),
                );
            }
        });
    }

    fn show_gw_key_modal(&mut self, ctx: &egui::Context) {
        let Some((name, token)) = self.gw_created.clone() else {
            return;
        };
        let modal_frame = egui::Frame::NONE
            .fill(CARD)
            .stroke(Stroke::new(1.0, CARD_BORDER))
            .corner_radius(12)
            .inner_margin(Margin::same(18));
        let mut copy_clicked = false;
        let mut done_clicked = false;
        egui::Modal::new(egui::Id::unique("beacon_gw_key"))
            .backdrop_color(Color32::from_black_alpha(160))
            .frame(modal_frame)
            .show(ctx, |ui| {
                ui.set_width(480.0);
                ui.label(
                    RichText::new("Key created — copy it now")
                        .font(f_bold(15.0))
                        .color(TEXT),
                );
                ui.add_space(6.0);
                ui.label(
                    RichText::new(format!(
                        "Key for '{name}' — this is the only time it will be shown."
                    ))
                    .font(f_body(12.0))
                    .color(TEXT_DIM),
                );
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(RichText::new(&token).font(f_mono(13.0)).color(TEXT))
                        .selectable(true)
                        .wrap(),
                );
                ui.add_space(8.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "It is stored only as a SHA-256 hash in gateway.json — if you lose it you must revoke the key and create a new one. Keys apply immediately.",
                        )
                        .font(f_body(11.0))
                        .color(YELLOW),
                    )
                    .wrap(),
                );
                ui.add_space(12.0);
                ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                    let (_, resp_done) = modal_button(ui, "Done", false);
                    if resp_done.clicked() {
                        done_clicked = true;
                    }
                    ui.add_space(6.0);
                    let (_, resp_copy) = modal_button(ui, "Copy key", true);
                    if resp_copy.clicked() {
                        copy_clicked = true;
                    }
                });
            });
        if copy_clicked {
            ctx.copy_text(token.clone());
            self.last_msg = "Key copied to clipboard".into();
        }
        if done_clicked {
            self.gw_created = None;
        }
    }

    // ------------------------------------------------------------ modals

    fn show_modals(&mut self, ctx: &egui::Context) {
        if self.progress_open() {
            self.show_progress_modal(ctx);
        }
        if let Some(dlg) = self.dialog.take() {
            self.show_dialog(ctx, dlg);
        }
        if self.gw_created.is_some() {
            self.show_gw_key_modal(ctx);
        }
    }

    fn show_progress_modal(&mut self, ctx: &egui::Context) {
        let title = self.progress_title.clone();
        let mut stage = String::new();
        let mut frac: Option<f32> = None;
        let mut cancel_enabled = false;
        if let Some(dl) = &self.dl {
            let st = dl.state();
            if st == DlState::Running {
                stage = downloads::progress_label(dl);
                let (done, total, _) = dl.progress();
                if let Some(t) = total {
                    if t > 0 {
                        frac = Some(((done as f64 / t as f64) as f32).clamp(0.0, 1.0));
                    }
                }
                cancel_enabled = true;
            } else if st == DlState::Done && self.dl_kind == DlKind::Update {
                stage = "Installing update…".into();
            } else {
                stage = downloads::progress_label(dl);
            }
        } else if self.setup_mode {
            if let Ok(g) = SETUP_STAGE.lock() {
                stage = g.clone();
            }
        }
        if stage.is_empty() {
            stage = "Starting…".into();
        }
        let mut cancel_clicked = false;
        let debug = self.debug_state;
        let rects = &mut self.debug_rects;
        let modal_frame = egui::Frame::NONE
            .fill(CARD)
            .stroke(Stroke::new(1.0, CARD_BORDER))
            .corner_radius(12)
            .inner_margin(Margin::same(18));
        egui::Modal::new(egui::Id::new("beacon_progress"))
            .backdrop_color(Color32::from_black_alpha(140))
            .frame(modal_frame)
            .show(ctx, |ui| {
                ui.set_width(440.0);
                ui.label(RichText::new(&title).font(f_bold(15.0)).color(TEXT));
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(RichText::new(&stage).font(f_body(12.0)).color(TEXT_DIM))
                        .wrap(),
                );
                ui.add_space(10.0);
                if let Some(f) = frac {
                    ui.add(
                        egui::ProgressBar::new(f)
                            .desired_width(ui.available_width())
                            .desired_height(14.0)
                            .fill(ACCENT)
                            .show_percentage(),
                    );
                } else {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(18.0).color(ACCENT));
                        ui.label(
                            RichText::new("Working…").font(f_body(12.0)).color(TEXT_DIM),
                        );
                    });
                }
                if cancel_enabled {
                    ui.add_space(10.0);
                    ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(92.0, 30.0),
                            egui::Sense::click(),
                        );
                        let hovered = resp.hovered();
                        let fill = if hovered { BTN_HOVER } else { BTN_BG };
                        let p = ui.painter();
                        p.rect_filled(rect, CornerRadius::same(6), fill);
                        p.rect_stroke(
                            rect,
                            CornerRadius::same(6),
                            Stroke::new(1.0, BTN_BORDER),
                            StrokeKind::Inside,
                        );
                        p.text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "Cancel",
                            f_body(12.5),
                            TEXT,
                        );
                        if debug {
                            rects.insert(
                                "progress_cancel".into(),
                                [rect.min.x, rect.min.y, rect.width(), rect.height()],
                            );
                        }
                        if resp.clicked() {
                            cancel_clicked = true;
                        }
                    });
                }
            });
        if cancel_clicked {
            if let Some(dl) = &self.dl {
                dl.cancel();
            }
        }
    }

    fn show_dialog(&mut self, ctx: &egui::Context, mut dlg: Dialog) {
        let mut outcome: Option<DialogOutcome> = None;
        // keyboard handling: Consume Enter / Escape in the right precedence.
        let mut input_ok = false;
        let mut input_cancel = false;
        let mut info_ok = false;
        let confirm_yes = false;
        let mut confirm_no = false;
        let is_input = matches!(dlg, Dialog::Input { .. });
        ctx.input_mut(|i| {
            if is_input {
                if i.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
                    input_ok = true;
                }
                if i.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
                    input_cancel = true;
                }
            } else {
                match &dlg {
                    Dialog::Info { .. } => {
                        if i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            || i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                        {
                            info_ok = true;
                        }
                    }
                    Dialog::Confirm { .. } => {
                        // No is the default: Enter/Escape both choose No.
                        if i.consume_key(egui::Modifiers::NONE, egui::Key::Enter)
                            || i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)
                        {
                            confirm_no = true;
                        }
                    }
                    _ => {}
                }
            }
        });
        if input_ok {
            outcome = Some(DialogOutcome::Ok);
        } else if input_cancel {
            outcome = Some(DialogOutcome::Cancel);
        } else if info_ok {
            outcome = Some(DialogOutcome::Ok);
        } else if confirm_no {
            outcome = Some(DialogOutcome::No);
        }
        let _ = confirm_yes;

        let debug = self.debug_state;
        let rects = &mut self.debug_rects;
        let focus_pending = std::mem::take(&mut self.input_focus_pending);
        let modal_frame = egui::Frame::NONE
            .fill(CARD)
            .stroke(Stroke::new(1.0, CARD_BORDER))
            .corner_radius(12)
            .inner_margin(Margin::same(18));
        egui::Modal::new(egui::Id::new("beacon_dialog"))
            .backdrop_color(Color32::from_black_alpha(150))
            .frame(modal_frame)
            .show(ctx, |ui| {
                ui.set_width(440.0);
                match &mut dlg {
                    Dialog::Info {
                        title,
                        text,
                        kind,
                        on_ok: _,
                    } => {
                        ui.horizontal(|ui| {
                            let (r, _) = ui.allocate_exact_size(
                                egui::vec2(14.0, 14.0),
                                egui::Sense::hover(),
                            );
                            let col = match kind {
                                MsgKind::Info => ACCENT,
                                MsgKind::Warn => YELLOW,
                                MsgKind::Error => RED,
                            };
                            ui.painter().circle_filled(r.center(), 6.0, col);
                            ui.label(RichText::new(title.as_str()).font(f_bold(15.0)).color(TEXT));
                        });
                        ui.add_space(8.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(text.as_str()).font(f_body(12.5)).color(TEXT),
                            )
                            .wrap(),
                        );
                        ui.add_space(12.0);
                        ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                            let (rect, resp) = modal_button(ui, "OK", true);
                            if debug {
                                rects.insert(
                                    "dialog_ok".into(),
                                    [rect.min.x, rect.min.y, rect.width(), rect.height()],
                                );
                            }
                            if resp.clicked() {
                                outcome = Some(DialogOutcome::Ok);
                            }
                        });
                    }
                    Dialog::Confirm {
                        title,
                        text,
                        on_yes: _,
                        on_no: _,
                    } => {
                        ui.label(RichText::new(title.as_str()).font(f_bold(15.0)).color(TEXT));
                        ui.add_space(8.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(text.as_str()).font(f_body(12.5)).color(TEXT),
                            )
                            .wrap(),
                        );
                        ui.add_space(12.0);
                        ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                            let (rect_y, resp_y) = modal_button(ui, "Yes", true);
                            if debug {
                                rects.insert(
                                    "dialog_yes".into(),
                                    [rect_y.min.x, rect_y.min.y, rect_y.width(), rect_y.height()],
                                );
                            }
                            if resp_y.clicked() {
                                outcome = Some(DialogOutcome::Yes);
                            }
                            ui.add_space(6.0);
                            let (rect_n, resp_n) = modal_button(ui, "No", false);
                            if debug {
                                rects.insert(
                                    "dialog_no".into(),
                                    [rect_n.min.x, rect_n.min.y, rect_n.width(), rect_n.height()],
                                );
                            }
                            if resp_n.clicked() {
                                outcome = Some(DialogOutcome::No);
                            }
                        });
                    }
                    Dialog::Input {
                        title,
                        prompt,
                        value,
                        on_ok: _,
                    } => {
                        ui.label(RichText::new(title.as_str()).font(f_bold(15.0)).color(TEXT));
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new(prompt.as_str())
                                .font(f_body(12.0))
                                .color(TEXT_DIM),
                        );
                        ui.add_space(4.0);
                        let edit = egui::TextEdit::singleline(value)
                            .id(egui::Id::new("beacon_dialog_input"))
                            .desired_width(f32::INFINITY)
                            .font(f_body(13.0));
                        let resp = ui.add(edit);
                        if focus_pending {
                            resp.request_focus();
                        }
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            outcome = Some(DialogOutcome::Ok);
                        }
                        ui.add_space(12.0);
                        ui.with_layout(UiLayout::right_to_left(Align::Center), |ui| {
                            let (rect_ok, resp_ok) = modal_button(ui, "OK", true);
                            if debug {
                                rects.insert(
                                    "dialog_ok".into(),
                                    [rect_ok.min.x, rect_ok.min.y, rect_ok.width(), rect_ok.height()],
                                );
                            }
                            if resp_ok.clicked() {
                                outcome = Some(DialogOutcome::Ok);
                            }
                            ui.add_space(6.0);
                            let (rect_c, resp_c) = modal_button(ui, "Cancel", false);
                            if debug {
                                rects.insert(
                                    "dialog_cancel".into(),
                                    [rect_c.min.x, rect_c.min.y, rect_c.width(), rect_c.height()],
                                );
                            }
                            if resp_c.clicked() {
                                outcome = Some(DialogOutcome::Cancel);
                            }
                        });
                    }
                }
            });

        match (&dlg, outcome) {
            (
                Dialog::Info {
                    on_ok, ..
                },
                Some(DialogOutcome::Ok),
            ) => {
                if let Some(act) = on_ok.clone() {
                    self.execute_action(act, None);
                }
                // otherwise: closed
            }
            (Dialog::Info { .. }, None) => {
                self.dialog = Some(dlg);
            }
            (
                Dialog::Confirm {
                    on_yes, ..
                },
                Some(DialogOutcome::Yes),
            ) => {
                self.execute_action(on_yes.clone(), None);
            }
            (Dialog::Confirm { on_no, .. }, Some(DialogOutcome::No)) => {
                if let Some(act) = on_no.clone() {
                    self.execute_action(act, None);
                }
            }
            (Dialog::Confirm { .. }, None) => {
                self.dialog = Some(dlg);
            }
            (Dialog::Input { on_ok, value, .. }, Some(DialogOutcome::Ok)) => {
                let act = on_ok.clone();
                let val = value.clone();
                self.execute_action(act, Some(val));
            }
            (Dialog::Input { .. }, Some(DialogOutcome::Cancel)) => {}
            (Dialog::Input { .. }, None) => {
                self.dialog = Some(dlg);
            }
            _ => {}
        }
    }
}

fn modal_button(ui: &mut egui::Ui, text: &str, primary: bool) -> (egui::Rect, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(88.0, 30.0), egui::Sense::click());
    let hovered = resp.hovered();
    let down = resp.is_pointer_button_down_on();
    let fill = if primary {
        if down {
            ACCENT_PRESSED
        } else if hovered {
            ACCENT_HOVER
        } else {
            ACCENT
        }
    } else if down {
        BTN_PRESSED
    } else if hovered {
        BTN_HOVER
    } else {
        BTN_BG
    };
    let stroke_col = if primary { ACCENT } else { BTN_BORDER };
    let text_col = if primary { ACCENT_TEXT } else { TEXT };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(6), fill);
    p.rect_stroke(
        rect,
        CornerRadius::same(6),
        Stroke::new(1.0, stroke_col),
        StrokeKind::Inside,
    );
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        f_body(12.5),
        text_col,
    );
    (rect, resp)
}

/// Small "label value" pair used in the Gateway cards.
fn chip(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) {
    ui.label(RichText::new(label).font(f_body(11.5)).color(TEXT_DIM));
    ui.label(RichText::new(value).font(f_bold(12.5)).color(color));
    ui.add_space(12.0);
}

fn fmt_count(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1e9)
    } else if n >= 1_000_000 {
        format!("{:.2}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}

fn fmt_bytes(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < units.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", units[i])
    }
}

fn fmt_uptime(s: u64) -> String {
    if s >= 86_400 {
        format!("{}d {}h", s / 86_400, (s % 86_400) / 3600)
    } else if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Daily token bars for the Usage card (oldest left, newest right).
fn draw_day_bars(ui: &mut egui::Ui, days: &[crate::usage_stats::UsageDay]) {
    let width = (ui.available_width() - 4.0).max(120.0);
    let height = 44.0;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(width + 4.0, height + 16.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let bars = egui::Rect::from_min_size(rect.min, egui::vec2(width, height));
    let max = days.iter().map(|d| d.tokens).max().unwrap_or(1).max(1) as f32;
    let n = days.len() as f32;
    let gap = 2.0;
    let bw = ((width - gap * (n - 1.0)) / n).max(2.0);
    for (i, d) in days.iter().enumerate() {
        let h = ((d.tokens as f32 / max) * (height - 2.0)).max(1.5);
        let x = bars.left() + i as f32 * (bw + gap);
        let bar = egui::Rect::from_min_max(
            egui::pos2(x, bars.bottom() - h),
            egui::pos2(x + bw, bars.bottom()),
        );
        let col = if d.errors > 0 && d.errors >= d.requests { RED } else { ACCENT };
        painter.rect_filled(bar, 1.0, col);
    }
    painter.line_segment(
        [
            egui::pos2(bars.left(), bars.bottom() + 0.5),
            egui::pos2(bars.right(), bars.bottom() + 0.5),
        ],
        egui::Stroke::new(1.0, CARD_BORDER),
    );
    // Oldest / newest date label under the chart.
    if let (Some(first), Some(last)) = (days.first(), days.last()) {
        painter.text(
            egui::pos2(bars.left(), bars.bottom() + 3.0),
            Align2::LEFT_TOP,
            &first.day[5..],
            f_mono(10.0),
            TEXT_DIM,
        );
        painter.text(
            egui::pos2(bars.right(), bars.bottom() + 3.0),
            Align2::RIGHT_TOP,
            &last.day[5..],
            f_mono(10.0),
            TEXT_DIM,
        );
    }
    if resp.hovered() {
        if let Some(pos) = resp.hover_pos() {
            let idx = (((pos.x - bars.left()) / (bw + gap)).floor() as isize).clamp(0, days.len() as isize - 1) as usize;
            if let Some(d) = days.get(idx) {
                resp.on_hover_text(format!(
                    "{} — {} tokens, {} requests{}",
                    d.day,
                    fmt_count(d.tokens),
                    d.requests,
                    if d.errors > 0 {
                        format!(", {} errors", d.errors)
                    } else {
                        String::new()
                    }
                ));
            }
        }
    }
}

fn cell_text(ui: &mut egui::Ui, text: &str, font: FontId, color: Color32) {
    let rect = ui.max_rect();
    ui.painter().text(
        egui::pos2(rect.left() + 2.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        font,
        color,
    );
}

fn field_label(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).font(f_body(12.0)).color(TEXT_DIM));
}

/// Context window as "262,144 tokens (256K)".
fn fmt_ctx(n: u64) -> String {
    if n == 0 {
        return "unknown".into();
    }
    let k = n as f64 / 1024.0;
    let short = if n >= 1024 {
        if (k - k.round()).abs() < 0.05 {
            format!("{}K", k.round() as u64)
        } else {
            format!("{k:.1}K")
        }
    } else {
        String::new()
    };
    if short.is_empty() {
        format!("{} tokens", fmt_num(n as i64))
    } else {
        format!("{} tokens ({short})", fmt_num(n as i64))
    }
}

/// Context window short form: "256K".
fn fmt_ctx_short(n: u64) -> String {
    if n == 0 {
        return "? ctx".into();
    }
    let k = n as f64 / 1024.0;
    if n >= 1024 && (k - k.round()).abs() < 0.05 {
        format!("{}K ctx", k.round() as u64)
    } else {
        format!("{} ctx", fmt_num(n as i64))
    }
}

/// One "Label   value" line used by the Served-model card.
fn info_row(ui: &mut egui::Ui, label: &str, value: &str, color: Color32) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(104.0, 18.0),
            UiLayout::left_to_right(Align::Center),
            |ui| {
                ui.set_max_width(104.0);
                ui.label(RichText::new(label).font(f_body(11.5)).color(TEXT_DIM));
            },
        );
        ui.add(egui::Label::new(RichText::new(value).font(f_body(12.0)).color(color)).wrap());
    });
}

/// Inner padding of every card, and the frame border width. Card content is
/// sized as `available - 2 * (CARD_PAD + CARD_STROKE)` so a card's outer edge
/// lines up exactly with the panel margin.
const CARD_PAD: f32 = 14.0;
const CARD_STROKE: f32 = 1.0;
const CARD_CHROME: f32 = 2.0 * (CARD_PAD + CARD_STROKE);

fn card_frame() -> egui::Frame {
    egui::Frame::NONE
        .fill(CARD)
        .stroke(Stroke::new(CARD_STROKE, CARD_BORDER))
        .corner_radius(10)
        .inner_margin(Margin::same(CARD_PAD as i8))
}

/// Fill the parent width exactly. Using the frame's own available width (instead
/// of `parent_width - padding`) keeps every card on the same right margin and
/// stops the width from creeping outward card after card.
fn fill_frame_width(ui: &mut egui::Ui) -> f32 {
    let w = ui.available_width().max(10.0);
    ui.set_width(w);
    w
}

fn card_ui<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    card_frame()
        .show(ui, |ui| {
            fill_frame_width(ui);
            add(ui)
        })
        .inner
}

fn card_sized_ui<R>(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let inner_h = (height - CARD_CHROME).max(10.0);
    card_frame()
        .show(ui, |ui| {
            fill_frame_width(ui);
            ui.set_min_height(inner_h);
            // Keep the card from growing past the height we budgeted for it
            // (a scroll area with auto_shrink=false otherwise fills the whole
            // remaining panel and pushes the card off the bottom edge).
            ui.set_max_height(inner_h);
            add(ui)
        })
        .inner
}

// ---------------------------------------------------------------- misc helpers

fn fmt_f(v: f64) -> String {
    if v == v.trunc() {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

/// Compact service state for the status bar (the detailed wording lives in the
/// overview cards and the tooltip-free status dump).
fn fmt_service_status_short(st: &ServiceStatus, name: &str) -> String {
    if !st.running {
        format!("{name}: stopped")
    } else if st.internal {
        format!("{name}: running (PID {})", st.pid.unwrap_or_default())
    } else {
        format!("{name}: running (PID {}, external)", st.pid.unwrap_or_default())
    }
}

fn fmt_service_status(st: &ServiceStatus, name: &str) -> String {
    let pid = st.pid.unwrap_or_default();
    if !st.running {
        format!("{name}: stopped")
    } else if st.internal {
        format!("{name}: running (PID {pid})")
    } else if st.image.is_empty() {
        format!("{name}: running outside Beacon (PID {pid})")
    } else {
        format!(
            "{name}: running outside Beacon — port owned by '{}' (PID {pid})",
            st.image
        )
    }
}

fn resolve_preset_model(layout: &Layout, preset: &Preset) -> Option<PathBuf> {
    let installed = installed_models(layout);
    if let Some(pin) = &preset.model {
        let p = PathBuf::from(pin);
        if p.is_file() {
            return Some(p);
        }
        let pin_l = pin.to_lowercase();
        for m in &installed {
            let name = m
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase();
            if name.contains(&pin_l) || pin_l.contains(&name) {
                return Some(m.clone());
            }
        }
        return None;
    }
    installed.first().cloned()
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
            stage(
                if total > 0 {
                    done as f64 / total as f64
                } else {
                    0.0
                },
                done,
                total,
            );
        }
    }
    let _ = fout.sync_all();
    Ok(done)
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
        missing.push("• Search — open the Search tab and click 'Install SearXNG'.".into());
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

// ---------------------------------------------------------------- eframe App

impl App {
    fn maybe_dump_state(&mut self) {
        if !self.debug_state {
            return;
        }
        let sel_name = self
            .sel_preset
            .and_then(|i| self.presets.get(i).map(|p| p.name.clone()))
            .unwrap_or_default();
        let editor_model = self
            .ed_model
            .and_then(|i| self.model_list.get(i).cloned())
            .unwrap_or_default();
        let editor_kv = self.kv_formats.get(self.ed_kv).cloned().unwrap_or_default();
        let editor_reason = REASONS.get(self.ed_reason).cloned().unwrap_or_default();
        let filtered: Vec<&LibraryRow> = self
            .lib
            .iter()
            .filter(|r| !self.lib_only_fit || !r.fit.starts_with("No"))
            .collect();
        let dialog_json = match &self.dialog {
            None => serde_json::Value::Null,
            Some(Dialog::Info { title, kind, .. }) => serde_json::json!({
                "kind": match kind { MsgKind::Info => "info", MsgKind::Warn => "warn", MsgKind::Error => "error" },
                "title": title,
            }),
            Some(Dialog::Confirm { title, .. }) => serde_json::json!({
                "kind": "confirm",
                "title": title,
            }),
            Some(Dialog::Input { title, value, .. }) => serde_json::json!({
                "kind": "input",
                "title": title,
                "value": value,
            }),
        };
        let ppp = self.ctx.pixels_per_point();
        let scr = self.ctx.content_rect();
        let pointer = self.ctx.input(|i| i.pointer.latest_pos()).map(|p| [p.x, p.y]);
        let interact = self.ctx.input(|i| i.pointer.interact_pos()).map(|p| [p.x, p.y]);
        let value = serde_json::json!({
            "tab": self.tab,
            "tab_name": TAB_NAMES[self.tab],
            "pixels_per_point": ppp,
            "screen_rect": [scr.min.x, scr.min.y, scr.width(), scr.height()],
            "pointer": pointer,
            "interact": interact,
            "presets": self.presets.len(),
            "sel_preset": self.sel_preset,
            "sel_preset_name": sel_name,
            "preset_names": self.presets.iter().map(|p| p.name.clone()).collect::<Vec<_>>(),
            "overview_preset": self.ov_preset,
            "editor": {
                "model": editor_model,
                "models": self.model_list,
                "context": self.ed_context,
                "kv": editor_kv,
                "temperature": self.ed_temp,
                "top_p": self.ed_topp,
                "top_k": self.ed_topk,
                "reasoning": editor_reason,
                "max_running": self.ed_maxrun,
                "ram_reserve": self.ed_ramres,
                "vram_reserve": self.ed_vramres,
                "resident_budget": self.ed_resbudget,
                "fit_max": self.ed_fitmax,
            },
            "lib_total": self.lib.len(),
            "lib_filtered": filtered.len(),
            "lib_only_fit": self.lib_only_fit,
            "lib_sel": self.lib_sel,
            "lib_row_names": filtered.iter().map(|r| r.name.clone()).collect::<Vec<_>>(),
            "lib_detail": self.library_detail_text(),
            "releases": self.releases.len(),
            "rel_sel": self.rel_sel,
            "release_tags": self.releases.iter().map(|r| r.tag.clone()).collect::<Vec<_>>(),
            "log_source": self.log_source,
            "log_source_name": LOG_SOURCES[self.log_source].0,
            "log_len": self.log_cache.len(),
            "log_lines": self.log_cache.lines().count(),
            "log_follow": self.log_follow,
            "search_installed": self.search_installed,
            "search_info": self.search_info,
            "busy": self.busy,
            "last_msg": self.last_msg,
            "dl_kind": if self.dl.is_some() { Some(match self.dl_kind { DlKind::Model => "model", DlKind::Update => "update" }) } else { None },
            "dl_state": self.dl.as_ref().map(|d| format!("{:?}", d.state())),
            "progress_title": self.progress_title,
            "setup_mode": self.setup_mode,
            "dialog": dialog_json,
            "warnings": self.warnings,
            "status_basalt": fmt_service_status(&self.bs, "Basalt"),
            "status_searxng": fmt_service_status(&self.ss, "SearXNG"),
            "autostart": self.autostart_on,
            "tray": self.tray.is_some(),
            "pending_hide": self.pending_hide,
            "settings": {
                "start_minimized": self.settings.start_minimized,
                "pi_sync": self.settings.pi_sync,
            },
            "served": self.served.as_ref().map(|s| serde_json::json!({
                "id": s.id,
                "alias": s.alias,
                "file": s.file,
                "quant": s.quant,
                "context": s.context,
                "max_context": s.max_context,
                "kv": s.kv,
                "slots": s.slots,
                "gpus": s.gpus,
                "loaded": s.loaded,
                "loading": s.loading,
                "asleep": s.asleep,
            })),
            "served_preset": self.served_preset,
            "pi_context": self.pi_ctx,
            "rects": self.debug_rects,
        });
        let dir = self.layout.logs_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state-dump.json");
        if let Ok(text) = serde_json::to_string_pretty(&value) {
            let tmp = dir.join("state-dump.json.tmp");
            if std::fs::write(&tmp, text).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ctx = ctx.clone();
        if self.pending_hide {
            self.pending_hide = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        while self.wake_rx.try_recv().is_ok() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        self.poll_tray(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.ctx = ctx.clone();
        self.debug_rects.clear();

        // drain worker results
        while let Ok(r) = self.rx.try_recv() {
            self.handle_worker_result(r);
        }
        // window close behaviour: closing the window never ends Beacon — it
        // hides to the tray and keeps both services alive. Only "Exit" in the
        // tray menu (or a shutdown request) really quits.
        if ctx.input(|i| i.viewport().close_requested()) && !self.exiting {
            if self.tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                self.last_msg =
                    "Beacon is still running in the system tray — right-click its icon to exit".into();
            } else {
                self.exiting = true;
            }
        }
        self.handle_shortcuts(&ctx);

        // timers
        let now = Instant::now();
        if now >= self.next_status {
            self.tick_status();
            self.next_status = now + Duration::from_millis(1500);
        }
        if self.tab == TAB_LOGS && now >= self.next_log {
            self.tick_log();
            self.next_log = now + Duration::from_secs(1);
        }
        if self.tab == TAB_GATEWAY && now >= self.next_gw_status {
            self.spawn_gw_status();
        }
        if self.progress_open() && now >= self.next_dl {
            self.tick_download();
            self.next_dl = now + Duration::from_millis(250);
        }

        // panels
        egui::Panel::left("beacon_sidebar")
            .exact_size(210.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin { left: 16, right: 16, top: 10, bottom: 10 }),
            )
            .show(ui, |ui| self.sidebar(ui));
        egui::Panel::bottom("beacon_statusbar")
            .exact_size(28.0)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::NONE
                    .fill(PANEL)
                    .inner_margin(Margin { left: 16, right: 16, top: 4, bottom: 4 }),
            )
            .show(ui, |ui| self.status_bar(ui));
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(BG)
                    .inner_margin(Margin::same(16)),
            )
            .show(ui, |ui| self.content(ui));

        self.show_modals(&ctx);

        // schedule next repaint
        let mut after_ms = 1500u64;
        if self.tab == TAB_LOGS {
            after_ms = after_ms.min(1000);
        }
        if self.tab == TAB_GATEWAY {
            after_ms = after_ms.min(1000);
        }
        if self.progress_open() {
            after_ms = after_ms.min(250);
        }
        ctx.request_repaint_after(Duration::from_millis(after_ms));

        self.maybe_dump_state();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.cleanup();
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }
}

impl Drop for App {
    fn drop(&mut self) {
        if !self.cleaned_up {
            self.cleanup();
        }
    }
}
