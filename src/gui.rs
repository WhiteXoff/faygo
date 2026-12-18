//! gui — single-instance eframe/egui desktop view over `org.faygo.Connect1` D-Bus.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
#[cfg(unix)]
use zbus::blocking::MessageIterator;
#[cfg(unix)]
use zbus::interface;

use crate::core::{self, ConnState, KsAvail, KsStatus, Location, Settings};
use crate::daemon;

// ---------------- theme ----------------

const BG: egui::Color32 = egui::Color32::from_rgb(0, 0, 0);
const CARD: egui::Color32 = egui::Color32::from_rgb(8, 8, 9);
const CARD2: egui::Color32 = egui::Color32::from_rgb(14, 14, 17);
const ACCENT: egui::Color32 = egui::Color32::from_rgb(151, 71, 255);
const ACCENT_BRIGHT: egui::Color32 = egui::Color32::from_rgb(174, 115, 255);
const ACCENT_DIM: egui::Color32 = egui::Color32::from_rgb(56, 36, 115);
const ACCENT_CORE: egui::Color32 = egui::Color32::from_rgb(186, 124, 255);
const OFFCUBE: egui::Color32 = egui::Color32::from_rgb(28, 27, 33);
const SQUARE: egui::Color32 = egui::Color32::from_rgb(76, 45, 140);
const SQUARE_L: egui::Color32 = egui::Color32::from_rgb(174, 135, 255);
const CONNECTED: egui::Color32 = egui::Color32::from_rgb(120, 190, 100);
const WARN: egui::Color32 = egui::Color32::from_rgb(235, 170, 60);
const DANGER: egui::Color32 = egui::Color32::from_rgb(235, 75, 75);
const TEXT: egui::Color32 = egui::Color32::from_rgb(225, 228, 240);
const MUTED: egui::Color32 = egui::Color32::from_rgb(122, 128, 160);

const FONT_REGULAR: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Regular.ttf");
const FONT_MEDIUM: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Medium.ttf");
const FONT_SEMIBOLD: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-SemiBold.ttf");
const FONT_BOLD: &[u8] = include_bytes!("../assets/fonts/IBMPlexMono-Bold.ttf");

fn install_fonts(cc: &eframe::CreationContext) {
    let mut defs = egui::FontDefinitions::default();
    for (name, bytes) in [
        ("ibm-regular", FONT_REGULAR),
        ("ibm-medium", FONT_MEDIUM),
        ("ibm-semibold", FONT_SEMIBOLD),
        ("ibm-bold", FONT_BOLD),
    ] {
        defs.font_data
            .insert(name.into(), egui::FontData::from_static(bytes));
    }
    for fam in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        for (idx, name) in ["ibm-regular", "ibm-medium", "ibm-semibold", "ibm-bold"]
            .into_iter()
            .enumerate()
        {
            if let Some(slot) = defs.families.get_mut(&fam) {
                if slot.len() > idx {
                    slot.remove(idx);
                }
                slot.insert(idx, name.into());
            }
        }
    }
    cc.egui_ctx.set_fonts(defs);
}

fn install_theme(cc: &eframe::CreationContext) {
    let mut v = egui::Visuals::dark();
    v.dark_mode = true;
    v.panel_fill = CARD;
    v.window_fill = CARD;
    v.extreme_bg_color = BG;
    v.faint_bg_color = CARD2;
    v.override_text_color = Some(TEXT);
    v.selection.bg_fill = ACCENT_DIM;
    v.selection.stroke = egui::Stroke::new(1.0_f32, ACCENT_BRIGHT);
    v.window_stroke = egui::Stroke::new(1.0_f32, OFFCUBE);
    let w = &mut v.widgets;
    for s in [
        &mut w.noninteractive,
        &mut w.inactive,
        &mut w.hovered,
        &mut w.active,
        &mut w.open,
    ] {
        s.bg_fill = CARD2;
        s.weak_bg_fill = CARD2;
        s.bg_stroke = egui::Stroke::new(1.0_f32, OFFCUBE);
        s.fg_stroke = egui::Stroke::new(1.0_f32, TEXT);
        s.rounding = egui::Rounding::same(8.0);
    }
    w.noninteractive.bg_fill = CARD;
    w.noninteractive.weak_bg_fill = CARD;
    w.noninteractive.bg_stroke = egui::Stroke::NONE;
    w.hovered.weak_bg_fill = ACCENT_DIM;
    w.hovered.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT);
    w.active.weak_bg_fill = ACCENT;
    w.active.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT_BRIGHT);
    w.open.weak_bg_fill = CARD2;
    w.open.bg_stroke = egui::Stroke::new(1.0_f32, ACCENT_DIM);

    // Override both Dark and Light theme palettes so Windows Light Mode never washes out controls.
    cc.egui_ctx.set_theme(egui::Theme::Dark);
    cc.egui_ctx.set_visuals_of(egui::Theme::Dark, v.clone());
    cc.egui_ctx.set_visuals_of(egui::Theme::Light, v);
    cc.egui_ctx.style_mut(|s| {
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.text_styles
            .insert(egui::TextStyle::Body.into(), egui::FontId::proportional(14.0));
        s.text_styles
            .insert(egui::TextStyle::Heading.into(), egui::FontId::proportional(22.0));
        s.text_styles
            .insert(egui::TextStyle::Button.into(), egui::FontId::proportional(13.0));
    });
}

// ---------------- single-instance D-Bus ----------------

#[cfg(unix)]
const GUI_BUS_NAME: &str = "org.faygo.Gui1";
#[cfg(unix)]
const GUI_OBJ_PATH: &str = "/org/faygo/Gui1";

#[cfg(unix)]
struct GuiDbusService {
    tx: Sender<GuiEvent>,
    ctx: Arc<Mutex<Option<egui::Context>>>,
}

#[cfg(unix)]
#[interface(name = "org.faygo.Gui1")]
impl GuiDbusService {
    fn raise(&self) {
        let _ = self.tx.send(GuiEvent::Raise);
        if let Ok(g) = self.ctx.lock() {
            if let Some(c) = g.as_ref() {
                c.request_repaint();
            }
        }
    }
}

// ---------------- view helpers ----------------

fn flag_for(short: &str) -> &'static str {
    match short {
        "BST" => "AUTO",
        "SE" => "SE",
        "FI" => "FI",
        "LV" => "LV",
        "RU" => "RU",
        "AT" => "AT",
        "US" => "US",
        "UK" | "GB" => "GB",
        "AE" => "AE",
        "TR" => "TR",
        "NO" => "NO",
        "NG" => "NG",
        "KZ" => "KZ",
        "JP" => "JP",
        "HK" => "HK",
        "BE" => "BE",
        "BG" => "BG",
        "AR" => "AR",
        "PL" => "PL",
        "DE" => "DE",
        "NL" => "NL",
        _ => "??",
    }
}

fn fmt_bytes(v: i64) -> String {
    if v < 0 {
        return "?".into();
    }
    let v = v as f64;
    if v >= 1e9 {
        format!("{:.2} GB", v / 1e9)
    } else if v >= 1e6 {
        format!("{:.1} MB", v / 1e6)
    } else if v >= 1e3 {
        format!("{:.0} KB", v / 1e3)
    } else {
        format!("{:.0} B", v)
    }
}

fn routing_label(mode: &str) -> &'static str {
    match mode {
        "strict" => "Всё через VPN",
        "direct" => "Прямой",
        _ => "Обход RU",
    }
}

// ---------------- pixel glyphs ----------------

const POWER_ICON: &[(f32, f32, f32, f32)] = &[
    (0.44, 0.14, 0.12, 0.34),
    (0.24, 0.24, 0.12, 0.12),
    (0.64, 0.24, 0.12, 0.12),
    (0.16, 0.36, 0.12, 0.28),
    (0.72, 0.36, 0.12, 0.28),
    (0.22, 0.64, 0.12, 0.12),
    (0.66, 0.64, 0.12, 0.12),
    (0.32, 0.72, 0.36, 0.12),
];

const POWER_OFF: &[(f32, f32, f32, f32)] = &[
    (0.45, 0.18, 0.10, 0.28),
    (0.24, 0.28, 0.10, 0.10),
    (0.66, 0.28, 0.10, 0.10),
    (0.18, 0.38, 0.10, 0.26),
    (0.72, 0.38, 0.10, 0.26),
    (0.24, 0.64, 0.10, 0.10),
    (0.66, 0.64, 0.10, 0.10),
    (0.34, 0.72, 0.32, 0.10),
];

const NAV_HOME: &[(f32, f32, f32, f32)] = &[
    (0.45, 0.12, 0.10, 0.10),
    (0.35, 0.22, 0.30, 0.10),
    (0.25, 0.32, 0.50, 0.10),
    (0.15, 0.42, 0.70, 0.10),
    (0.22, 0.52, 0.18, 0.34),
    (0.60, 0.52, 0.18, 0.34),
    (0.40, 0.52, 0.20, 0.14),
];

const NAV_LOCATIONS: &[(f32, f32, f32, f32)] = &[
    (0.22, 0.14, 0.56, 0.10),
    (0.14, 0.24, 0.10, 0.52),
    (0.76, 0.24, 0.10, 0.52),
    (0.22, 0.76, 0.56, 0.10),
    (0.14, 0.45, 0.72, 0.10),
    (0.45, 0.14, 0.10, 0.72),
];

const NAV_SPLIT: &[(f32, f32, f32, f32)] = &[
    (0.18, 0.24, 0.34, 0.10),
    (0.42, 0.14, 0.10, 0.30),
    (0.52, 0.24, 0.30, 0.10),
    (0.48, 0.66, 0.34, 0.10),
    (0.48, 0.56, 0.10, 0.30),
    (0.18, 0.66, 0.30, 0.10),
];

const NAV_SETTINGS: &[(f32, f32, f32, f32)] = &[
    (0.42, 0.10, 0.16, 0.12),
    (0.42, 0.78, 0.16, 0.12),
    (0.10, 0.42, 0.12, 0.16),
    (0.78, 0.42, 0.12, 0.16),
    (0.20, 0.20, 0.12, 0.12),
    (0.68, 0.20, 0.12, 0.12),
    (0.20, 0.68, 0.12, 0.12),
    (0.68, 0.68, 0.12, 0.12),
    (0.26, 0.26, 0.48, 0.12),
    (0.26, 0.62, 0.48, 0.12),
    (0.26, 0.38, 0.12, 0.24),
    (0.62, 0.38, 0.12, 0.24),
];

const NAV_LOGS: &[(f32, f32, f32, f32)] = &[
    (0.18, 0.20, 0.64, 0.10),
    (0.18, 0.45, 0.64, 0.10),
    (0.18, 0.70, 0.44, 0.10),
];

const FLAG_ICON: &[(f32, f32, f32, f32)] = &[
    (0.18, 0.15, 0.12, 0.72),
    (0.30, 0.15, 0.52, 0.16),
    (0.30, 0.31, 0.46, 0.16),
    (0.30, 0.47, 0.52, 0.14),
];

fn draw_glyph(p: &egui::Painter, rect: egui::Rect, cells: &[(f32, f32, f32, f32)], color: egui::Color32) {
    let w = rect.width();
    let h = rect.height();
    for &(rx, ry, rw, rh) in cells {
        p.rect_filled(
            egui::Rect::from_min_size(
                rect.left_top() + egui::vec2(rx * w, ry * h),
                egui::vec2(rw * w, rh * h),
            ),
            0.0,
            color,
        );
    }
}

// ---------------- app state ----------------

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Home,
    Locations,
    Split,
    Logs,
    Settings,
}

enum GuiEvent {
    Conn(ConnState),
    Ks(KsStatus),
    DaemonDown { ks_armed: bool },
    KsAction(Result<(), String>),
    Locs(Result<Vec<Location>, String>),
    Profile(Result<(i64, String), String>),
    Logs(Vec<String>),
    GatePings(std::collections::HashMap<i64, u32>),
    ReportResult(Result<String, String>),
    DiagDone(Option<Result<String, String>>),
    #[cfg(windows)]
    UpdateStatus { busy: bool, msg: Option<String> },
    ActionError(Option<String>),
    #[cfg(unix)]
    Raise,
}

struct App {
    rx: Receiver<GuiEvent>,
    tx: Sender<GuiEvent>,
    conn_state: ConnState,
    ks_status: Option<KsStatus>,
    ks_busy: bool,
    daemon_down: bool,
    locs: Vec<Location>,
    locs_status: String,
    gate_pings: std::collections::HashMap<i64, u32>,
    pings_busy: bool,
    data_used: Option<i64>,
    eval_expires: Option<String>,
    ui_error: Option<String>,
    settings: Settings,
    dns_buf: String,
    auth_key_buf: String,
    auth_hwid_buf: String,
    auth_status: Option<(bool, String)>,
    has_auth: bool,
    auth_summary_cache: String,
    default_hwid_cache: String,
    core_path: String,
    log_lines: Vec<String>,
    logs_text: String,
    logs_copied_at: Option<Instant>,
    last_logs_poll: Instant,
    log_endpoint_buf: String,
    report_busy: bool,
    diag_busy: bool,
    report_status: Option<(bool, String)>,
    tab: Tab,
    ctx: Arc<Mutex<Option<egui::Context>>>,
    conn_anim: f32,
    hover_anim: f32,
    click_ripple: Option<f32>,
    #[cfg(windows)]
    notice_expanded: bool,
    #[cfg(windows)]
    update_status: Option<String>,
    #[cfg(windows)]
    update_busy: bool,
}

impl App {
    fn new(
        cc: &eframe::CreationContext,
        tx: Sender<GuiEvent>,
        rx: Receiver<GuiEvent>,
        shared_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) -> Self {
        install_fonts(cc);
        install_theme(cc);
        if let Ok(mut g) = shared_ctx.lock() {
            *g = Some(cc.egui_ctx.clone());
        }
        let settings = Settings::load();
        let dns_buf = settings.dns.clone().unwrap_or_default();
        let log_endpoint_buf = settings.log_endpoint.clone().unwrap_or_default();
        let auth_loaded = core::auth_load();
        let auth_key_buf = auth_loaded
            .token
            .or_else(|| core::auth_headers().ok().map(|(t, _)| t))
            .unwrap_or_default();
        let auth_hwid_buf = auth_loaded.hwid.unwrap_or_default();
        let core_path = core::find_core()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|e| e);

        let mut app = Self {
            rx,
            tx,
            conn_state: ConnState::default(),
            ks_status: None,
            ks_busy: false,
            daemon_down: false,
            locs: core::load_cached_locations(),
            locs_status: "...".into(),
            gate_pings: std::collections::HashMap::new(),
            pings_busy: false,
            data_used: None,
            eval_expires: None,
            ui_error: None,
            settings,
            dns_buf,
            auth_key_buf,
            auth_hwid_buf,
            auth_status: None,
            has_auth: core::auth_headers().is_ok(),
            auth_summary_cache: core::auth_summary(),
            default_hwid_cache: core::default_hwid(),
            core_path,
            log_lines: Vec::new(),
            logs_text: String::new(),
            logs_copied_at: None,
            last_logs_poll: Instant::now() - Duration::from_secs(10),
            log_endpoint_buf,
            report_busy: false,
            diag_busy: false,
            report_status: None,
            tab: Tab::Home,
            ctx: shared_ctx,
            conn_anim: 0.0,
            hover_anim: 0.0,
            click_ripple: None,
            #[cfg(windows)]
            notice_expanded: false,
            #[cfg(windows)]
            update_status: None,
            #[cfg(windows)]
            update_busy: false,
        };
        if !app.locs.is_empty() {
            app.locs_status = format!("{} servers (cache)", app.locs.len());
        }
        app.start_dbus_watcher();
        core::flush_pending_report_async();
        if core::auth_headers().is_ok() {
            app.refresh_profile();
            app.refresh_locs();
        }
        #[cfg(windows)]
        {
            let (tok, hw) = core::auth_headers().unwrap_or_else(|e| (e, core::default_hwid()));
            core::log_line(&format!(
                "gui start: v{} elevated={} tun={} routing={} key={} hwid={} core={}",
                env!("CARGO_PKG_VERSION"),
                core::win_is_elevated(),
                app.settings.use_tun(),
                app.settings.routing_mode(),
                tok,
                hw,
                app.core_path
            ));
            app.check_updates(true);
        }
        app
    }

    fn spawn<F: FnOnce(Sender<GuiEvent>, Option<egui::Context>) + Send + 'static>(&self, f: F) {
        let tx = self.tx.clone();
        let ctx = self.ctx.lock().ok().and_then(|g| g.clone());
        std::thread::spawn(move || {
            f(tx, ctx.clone());
            if let Some(c) = ctx {
                c.request_repaint();
            }
        });
    }

    #[cfg(windows)]
    fn start_dbus_watcher(&self) {
        self.spawn(|tx, ctx| {
            let conn = ();
            if let Err(e) = daemon::ensure_daemon(&conn) {
                let _ = tx.send(GuiEvent::ActionError(Some(e)));
                return;
            }
            if let Some(st) = daemon::client_get_state(&conn) {
                let _ = tx.send(GuiEvent::Conn(st));
            }
            if let Some(ks) = daemon::client_get_kill_switch(&conn) {
                let _ = tx.send(GuiEvent::Ks(ks));
            }
            if let Some(c) = &ctx {
                c.request_repaint();
            }
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if let Some(st) = daemon::client_get_state(&conn) {
                    let _ = tx.send(GuiEvent::Conn(st));
                    if let Some(ks) = daemon::client_get_kill_switch(&conn) {
                        let _ = tx.send(GuiEvent::Ks(ks));
                    }
                } else {
                    let _ = tx.send(GuiEvent::DaemonDown {
                        ks_armed: core::ks_marker_present(),
                    });
                }
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            }
        });
    }

    #[cfg(unix)]
    fn start_dbus_watcher(&self) {
        self.spawn(|tx, ctx| {
            let Ok(conn) = daemon::ipc_connect() else {
                let _ = tx.send(GuiEvent::ActionError(Some("session D-Bus unavailable".into())));
                return;
            };
            if let Err(e) = daemon::ensure_daemon(&conn) {
                let _ = tx.send(GuiEvent::ActionError(Some(e)));
                return;
            }
            if let Some(st) = daemon::client_get_state(&conn) {
                let _ = tx.send(GuiEvent::Conn(st));
            }
            if let Some(ks) = daemon::client_get_kill_switch(&conn) {
                let _ = tx.send(GuiEvent::Ks(ks));
            }
            if let Some(c) = &ctx {
                c.request_repaint();
            }

            // Listen for PropertiesChanged on org.faygo.Connect1.
            let tx_sig = tx.clone();
            let ctx_sig = ctx.clone();
            let conn_sig = conn.clone();
            std::thread::spawn(move || {
                let rule = zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .interface("org.freedesktop.DBus.Properties")
                    .and_then(|b| b.member("PropertiesChanged"))
                    .and_then(|b| b.path(daemon::OBJ_PATH))
                    .map(|b| b.build());
                if let Ok(rule) = rule {
                    if let Ok(iter) = MessageIterator::for_match_rule(rule, &conn_sig, Some(32)) {
                        for msg in iter.flatten() {
                            if let Ok((iface, changed, _)) = msg.body().deserialize::<(
                                String,
                                std::collections::HashMap<String, zbus::zvariant::OwnedValue>,
                                Vec<String>,
                            )>() {
                                if iface == daemon::IFACE_NAME {
                                    if let Some(val) = changed.get("StateJson") {
                                        if let Ok(s) = <&str>::try_from(val) {
                                            if let Ok(st) = serde_json::from_str::<ConnState>(s) {
                                                let _ = tx_sig.send(GuiEvent::Conn(st));
                                            }
                                        }
                                    }
                                    if let Some(val) = changed.get("KillSwitchJson") {
                                        if let Ok(s) = <&str>::try_from(val) {
                                            if let Ok(ks) = serde_json::from_str::<KsStatus>(s) {
                                                let _ = tx_sig.send(GuiEvent::Ks(ks));
                                            }
                                        }
                                    }
                                    if let Some(c) = &ctx_sig {
                                        c.request_repaint();
                                    }
                                }
                            }
                        }
                    }
                }
            });

            // Watch NameOwnerChanged for org.faygo.Connect1 so orphan KS blocks are surfaced immediately.
            let tx_owner = tx.clone();
            let ctx_owner = ctx.clone();
            let conn_owner = conn.clone();
            std::thread::spawn(move || {
                let rule = zbus::MatchRule::builder()
                    .msg_type(zbus::message::Type::Signal)
                    .interface("org.freedesktop.DBus")
                    .and_then(|b| b.member("NameOwnerChanged"))
                    .and_then(|b| b.arg(0, daemon::BUS_NAME))
                    .map(|b| b.build());
                if let Ok(rule) = rule {
                    if let Ok(iter) = MessageIterator::for_match_rule(rule, &conn_owner, Some(16)) {
                        for msg in iter.flatten() {
                            if let Ok((_name, _old, new_owner)) = msg.body().deserialize::<(String, String, String)>() {
                                if new_owner.is_empty() {
                                    let _ = tx_owner.send(GuiEvent::DaemonDown {
                                        ks_armed: core::ks_marker_present(),
                                    });
                                } else {
                                    if let Some(st) = daemon::client_get_state(&conn_owner) {
                                        let _ = tx_owner.send(GuiEvent::Conn(st));
                                    }
                                    if let Some(ks) = daemon::client_get_kill_switch(&conn_owner) {
                                        let _ = tx_owner.send(GuiEvent::Ks(ks));
                                    }
                                }
                                if let Some(c) = &ctx_owner {
                                    c.request_repaint();
                                }
                            }
                        }
                    }
                }
            });

            // Low-frequency safety poll (3s) in case daemon restarted.
            loop {
                std::thread::sleep(Duration::from_secs(3));
                if let Some(st) = daemon::client_get_state(&conn) {
                    let _ = tx.send(GuiEvent::Conn(st));
                    if let Some(ks) = daemon::client_get_kill_switch(&conn) {
                        let _ = tx.send(GuiEvent::Ks(ks));
                    }
                } else {
                    let _ = tx.send(GuiEvent::DaemonDown {
                        ks_armed: core::ks_marker_present(),
                    });
                }
                if let Some(c) = &ctx {
                    c.request_repaint();
                }
            }
        });
    }

    fn refresh_profile(&self) {
        self.spawn(|tx, _| {
            let ev = match core::fetch_profile() {
                Ok(p) => GuiEvent::Profile(Ok((p.data_usage, p.expiration_at))),
                Err(e) => GuiEvent::Profile(Err(e)),
            };
            let _ = tx.send(ev);
        });
    }

    fn refresh_locs(&self) {
        self.spawn(|tx, _| {
            let ev = match core::fetch_locations() {
                Ok(l) => GuiEvent::Locs(Ok(l)),
                Err(e) => GuiEvent::Locs(Err(e)),
            };
            let _ = tx.send(ev);
        });
    }

    fn refresh_logs(&mut self) {
        self.last_logs_poll = Instant::now();
        self.spawn(|tx, _| {
            let mut out = Vec::new();
            #[cfg(windows)]
            {
                let (tok, hw) = core::auth_headers().unwrap_or_else(|e| (e, core::default_hwid()));
                let st = core::Settings::load();
                out.push("--- client state ---".into());
                out.push(format!(
                    "v{} | elevated={} | tun={} | routing={} | X-Access-Key={} | X-HWID={}",
                    env!("CARGO_PKG_VERSION"),
                    core::win_is_elevated(),
                    st.use_tun(),
                    st.routing_mode(),
                    tok,
                    hw
                ));
            }
            let diag_log = core::read_tail(&core::logs_dir().join("diag.log"), 20);
            if !diag_log.is_empty() {
                out.push("--- net diag ---".into());
                out.extend(diag_log);
            }
            let sb_probe = core::read_tail(&core::logs_dir().join("sandbox.log"), 15);
            if !sb_probe.is_empty() {
                out.push("--- sandbox ---".into());
                out.extend(sb_probe);
            }
            let fg_log = core::read_tail(&core::logs_dir().join("faygo.log"), 45);
            if !fg_log.is_empty() {
                out.push("--- faygo log ---".into());
                out.extend(fg_log);
            }
            let sb_err = core::read_tail(&core::logs_dir().join("sing-box.stderr"), 25);
            if !sb_err.is_empty() {
                out.push("--- sing-box stderr ---".into());
                out.extend(sb_err);
            }
            let sb_log = core::read_tail(&core::logs_dir().join("sing-box.log"), 45);
            if !sb_log.is_empty() {
                out.push("--- sing-box log ---".into());
                out.extend(sb_log);
            }
            if out.is_empty() {
                out.push("(логи пока пустые)".into());
            }
            let _ = tx.send(GuiEvent::Logs(out));
        });
    }

    fn default_gate_id(&self) -> i64 {
        self.settings
            .last_gate
            .or_else(|| self.locs.iter().find(|l| l.is_best).map(|l| l.id))
            .or_else(|| self.locs.first().map(|l| l.id))
            .unwrap_or(2)
    }

    fn ping_locations(&mut self) {
        if self.pings_busy || self.locs.is_empty() {
            return;
        }
        self.pings_busy = true;
        let targets: Vec<(i64, String)> = self
            .locs
            .iter()
            .filter_map(|l| l.gateways.first().map(|g| (l.id, g.address.clone())))
            .collect();
        self.spawn(move |tx, _| {
            let handles: Vec<_> = targets
                .into_iter()
                .map(|(id, addr)| {
                    std::thread::spawn(move || (id, core::probe_tcp_ms(&addr, 443)))
                })
                .collect();
            let mut map = std::collections::HashMap::new();
            for h in handles {
                if let Ok((id, Some(ms))) = h.join() {
                    map.insert(id, ms);
                }
            }
            let _ = tx.send(GuiEvent::GatePings(map));
        });
    }

    fn send_report_now(&mut self) {
        if self.report_busy || self.diag_busy {
            return;
        }
        self.report_busy = true;
        self.report_status = Some((true, "Отправка логов...".into()));
        self.spawn(|tx, _| {
            let r = core::send_diagnostic_report("manual", None);
            let _ = tx.send(GuiEvent::ReportResult(r));
        });
    }

    fn run_diagnostics_now(&mut self) {
        if self.diag_busy || self.report_busy {
            return;
        }
        self.diag_busy = true;
        self.report_status = Some((true, "Диагностика сети и 21 шлюза...".into()));
        self.spawn(|tx, _| {
            let _ = core::run_network_diagnostics();
            let upload = if Settings::load().resolved_log_endpoint().is_some() {
                let report = core::build_diagnostic_report("network_diag");
                Some(core::send_diagnostic_report("network_diag", Some(&report)))
            } else {
                None
            };
            let _ = tx.send(GuiEvent::DiagDone(upload));
        });
    }

    fn run_sandbox_now(&mut self) {
        if self.diag_busy || self.report_busy {
            return;
        }
        if !matches!(self.conn_state, ConnState::Disconnected { .. }) {
            self.report_status = Some((
                false,
                "Песочница запускается только при отключённом основном VPN".into(),
            ));
            return;
        }
        self.diag_busy = true;
        self.report_status = Some((true, "Тест в песочнице (без перехвата трафика)...".into()));
        let gate_opt = self.settings.last_gate;
        self.spawn(move |tx, _| {
            let _ = core::run_sandbox_probe(gate_opt);
            let upload = if Settings::load().resolved_log_endpoint().is_some() {
                let report = core::build_diagnostic_report("sandbox_manual");
                Some(core::send_diagnostic_report("sandbox_manual", Some(&report)))
            } else {
                None
            };
            let _ = tx.send(GuiEvent::DiagDone(upload));
        });
    }

    #[cfg(windows)]
    fn check_updates(&mut self, silent_if_current: bool) {
        if self.update_busy {
            return;
        }
        self.update_busy = true;
        if !silent_if_current {
            self.update_status = Some("Проверка обновлений...".into());
        }
        self.spawn(move |tx, ctx| {
            match core::win_check_update_meta() {
                Ok(cand) if cand.needs_update => {
                    let _ = tx.send(GuiEvent::UpdateStatus {
                        busy: true,
                        msg: Some(format!(
                            "Скачивание обновления ({:.1} МБ)...",
                            cand.size as f64 / (1024.0 * 1024.0)
                        )),
                    });
                    if let Some(c) = &ctx {
                        c.request_repaint();
                    }
                    let last_mark = std::sync::atomic::AtomicU64::new(0);
                    let tx_prog = tx.clone();
                    let ctx_prog = ctx.clone();
                    if let Err(e) = core::win_download_and_apply_update(
                        &cand,
                        daemon::client_quit_daemon,
                        move |cur, total| {
                            let prev = last_mark.load(std::sync::atomic::Ordering::Relaxed);
                            let done = total > 0 && cur >= total;
                            if !done && cur.saturating_sub(prev) < 256 * 1024 {
                                return;
                            }
                            last_mark.store(cur, std::sync::atomic::Ordering::Relaxed);
                            let cur_mb = cur as f64 / (1024.0 * 1024.0);
                            let msg = if total > 0 {
                                let tot_mb = total as f64 / (1024.0 * 1024.0);
                                let pct = ((cur as f64 / total as f64) * 100.0).min(100.0);
                                format!("Скачивание обновления: {cur_mb:.1} / {tot_mb:.1} МБ ({pct:.0}%)")
                            } else {
                                format!("Скачивание обновления: {cur_mb:.1} МБ...")
                            };
                            let _ = tx_prog.send(GuiEvent::UpdateStatus {
                                busy: true,
                                msg: Some(msg),
                            });
                            if let Some(c) = &ctx_prog {
                                c.request_repaint();
                            }
                        },
                    ) {
                        core::log_line(&format!("auto-update failed: {e}"));
                        let _ = tx.send(GuiEvent::UpdateStatus {
                            busy: false,
                            msg: Some(format!("Ошибка обновления: {e}")),
                        });
                    }
                }
                Ok(_) => {
                    let _ = tx.send(GuiEvent::UpdateStatus {
                        busy: false,
                        msg: if silent_if_current {
                            None
                        } else {
                            Some("Установлена последняя версия".into())
                        },
                    });
                }
                Err(e) => {
                    core::log_line(&format!("update check error: {e}"));
                    let _ = tx.send(GuiEvent::UpdateStatus {
                        busy: false,
                        msg: if silent_if_current {
                            None
                        } else {
                            Some(e)
                        },
                    });
                }
            }
        });
    }

    fn sync_auth_cache(&mut self) {
        self.has_auth = core::auth_headers().is_ok();
        self.auth_summary_cache = core::auth_summary();
        self.default_hwid_cache = core::default_hwid();
    }

    fn save_auth_buffers(&mut self) -> bool {
        match (
            core::validate_header_token(&self.auth_key_buf),
            core::validate_header_hwid(&self.auth_hwid_buf),
        ) {
            (Ok(tok), Ok(hw)) => {
                self.auth_key_buf = tok.clone();
                self.auth_hwid_buf = hw.clone().unwrap_or_default();
                let a = core::Auth {
                    token: Some(tok),
                    hwid: hw,
                };
                match core::auth_save(&a) {
                    Ok(()) => {
                        self.sync_auth_cache();
                        self.auth_status = Some((true, "Сохранено в auth.json".into()));
                        self.ui_error = None;
                        self.refresh_profile();
                        self.refresh_locs();
                        true
                    }
                    Err(e) => {
                        self.auth_status = Some((false, e));
                        false
                    }
                }
            }
            (Err(e), _) | (_, Err(e)) => {
                self.auth_status = Some((false, e));
                false
            }
        }
    }

    fn connect(&mut self, gate_id: i64) {
        self.ui_error = None;
        self.settings.last_gate = Some(gate_id);
        let tun = self.settings.use_tun();
        self.conn_state = ConnState::Connecting {
            gate_id,
            gate_name: core::resolve_gate_name(gate_id, None),
            step: "отправка команды демону...".into(),
            attempt: 1,
        };
        self.spawn(move |tx, _| {
            let res = daemon::ipc_connect()
                .map_err(|e| format!("session bus: {e}"))
                .and_then(|c| daemon::client_connect(&c, gate_id, tun));
            if let Err(e) = res {
                let _ = tx.send(GuiEvent::ActionError(Some(e)));
            }
        });
    }

    fn disconnect(&mut self) {
        self.ui_error = None;
        self.conn_state = ConnState::Disconnecting;
        self.spawn(|tx, _| {
            let res = daemon::ipc_connect()
                .map_err(|e| format!("session bus: {e}"))
                .and_then(|c| daemon::client_disconnect(&c));
            if let Err(e) = res {
                let _ = tx.send(GuiEvent::ActionError(Some(e)));
            }
        });
    }

    fn set_routing(&mut self, key: String) {
        self.settings.routing = Some(key.clone());
        let should_reconnect = matches!(
            self.conn_state,
            ConnState::Connected { .. } | ConnState::Degraded { .. }
        );
        self.spawn(move |tx, _| {
            if let Err(e) = Settings::save_key("routing", Value::String(key)) {
                let _ = tx.send(GuiEvent::ActionError(Some(e)));
                return;
            }
            if should_reconnect {
                if let Ok(c) = daemon::ipc_connect() {
                    if let Err(e) = daemon::client_reconnect(&c) {
                        let _ = tx.send(GuiEvent::ActionError(Some(e)));
                    }
                }
            }
        });
    }

    fn commit_dns(&mut self) {
        let trimmed = self.dns_buf.trim().to_string();
        let next = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.clone())
        };
        if next == self.settings.dns {
            return;
        }
        self.settings.dns = next.clone();
        let should_reconnect = matches!(
            self.conn_state,
            ConnState::Connected { .. } | ConnState::Degraded { .. }
        );
        self.spawn(move |tx, _| {
            let val = next.map(Value::String).unwrap_or(Value::Null);
            if let Err(e) = Settings::save_key("dns", val) {
                let _ = tx.send(GuiEvent::ActionError(Some(e)));
                return;
            }
            if should_reconnect {
                if let Ok(c) = daemon::ipc_connect() {
                    let _ = daemon::client_reconnect(&c);
                }
            }
        });
    }

    fn handle_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                GuiEvent::Conn(st) => {
                    self.daemon_down = false;
                    if matches!(st, ConnState::Connected { .. } | ConnState::Connecting { .. }) {
                        self.ui_error = None;
                    }
                    self.conn_state = st;
                }
                GuiEvent::Ks(ks) => {
                    self.daemon_down = false;
                    self.ks_status = Some(ks);
                }
                GuiEvent::DaemonDown { ks_armed } => {
                    self.daemon_down = true;
                    if ks_armed {
                        self.ks_status = Some(KsStatus::Orphaned);
                    }
                }
                GuiEvent::KsAction(res) => {
                    self.ks_busy = false;
                    match res {
                        Ok(()) => self.ui_error = None,
                        Err(e) => self.ui_error = Some(e),
                    }
                }
                GuiEvent::Locs(Ok(l)) => {
                    self.locs = l;
                    self.locs_status = format!("{} servers (live)", self.locs.len());
                }
                GuiEvent::Locs(Err(e)) => {
                    self.locs_status = format!("fetch failed: {e}");
                }
                GuiEvent::Profile(Ok((used, expires))) => {
                    self.data_used = Some(used);
                    self.eval_expires = Some(expires);
                }
                GuiEvent::Profile(Err(e)) => {
                    self.ui_error = Some(format!("profile: {e}"));
                }
                GuiEvent::Logs(lines) => {
                    self.logs_text = lines.join("\n");
                    self.log_lines = lines;
                }
                GuiEvent::GatePings(map) => {
                    self.pings_busy = false;
                    self.gate_pings = map;
                }
                GuiEvent::ReportResult(res) => {
                    self.report_busy = false;
                    self.report_status = Some(match res {
                        Ok(msg) => (true, msg),
                        Err(e) => (false, e),
                    });
                }
                GuiEvent::DiagDone(upload) => {
                    self.diag_busy = false;
                    self.refresh_logs();
                    self.report_status = Some(match upload {
                        Some(Ok(msg)) => (true, format!("Диагностика готова · {msg}")),
                        Some(Err(e)) => (false, format!("Диагностика в логах · загрузка: {e}")),
                        None => (true, "Диагностика сохранена в Логи".into()),
                    });
                }
                #[cfg(windows)]
                GuiEvent::UpdateStatus { busy, msg } => {
                    self.update_busy = busy;
                    self.update_status = msg;
                }
                GuiEvent::ActionError(err) => {
                    self.ui_error = err;
                }
                #[cfg(unix)]
                GuiEvent::Raise => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
            }
        }

        let target = match self.conn_state {
            ConnState::Connected { .. } | ConnState::Degraded { .. } => 1.0_f32,
            _ => 0.0_f32,
        };
        let dt = ctx.input(|i| i.stable_dt).min(0.1);
        let d = target - self.conn_anim;
        if d.abs() > 0.01 {
            let alpha = 1.0 - (-10.0 * dt).exp();
            self.conn_anim += d * alpha;
            ctx.request_repaint_after(Duration::from_millis(33));
        } else {
            self.conn_anim = target;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events(ctx);
        if self.tab == Tab::Logs && self.last_logs_poll.elapsed() >= Duration::from_secs(2) {
            self.refresh_logs();
        }
        ctx.request_repaint_after(Duration::from_millis(500));

        egui::CentralPanel::default()
            .frame(egui::Frame { fill: BG, ..Default::default() })
            .show(ctx, |_ui| {});

        egui::SidePanel::left("nav")
            .exact_width(148.0)
            .frame(egui::Frame {
                fill: CARD,
                inner_margin: egui::Margin::symmetric(10.0, 14.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    let logo_rect = egui::Rect::from_min_size(ui.cursor().min, egui::vec2(34.0, 34.0));
                    draw_logo_mark(ui.painter(), logo_rect, ACCENT);
                    ui.add_space(40.0);
                    ui.label(egui::RichText::new("faygo").strong().size(17.0).color(TEXT));
                });
                ui.add_space(30.0);
                self.tab = nav_list(ui, self.tab);
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .size(10.0)
                            .color(MUTED),
                    );
                    #[cfg(windows)]
                    {
                        ui.add_space(4.0);
                        let lbl = if self.update_busy {
                            "Обновление..."
                        } else {
                            "Обновить"
                        };
                        if ui
                            .add_enabled(!self.update_busy, egui::Button::new(lbl))
                            .clicked()
                        {
                            self.check_updates(false);
                        }
                    }
                });
            });

        match self.tab {
            Tab::Home => self.show_home(ctx),
            Tab::Locations => self.show_locations(ctx),
            Tab::Split => self.show_split(ctx),
            Tab::Logs => self.show_logs(ctx),
            Tab::Settings => self.show_settings(ctx),
        }
    }
}

fn nav_list(ui: &mut egui::Ui, current: Tab) -> Tab {
    let mut next = current;
    let items: &[(Tab, &[(f32, f32, f32, f32)], &str)] = &[
        (Tab::Home, NAV_HOME, "Главная"),
        (Tab::Locations, NAV_LOCATIONS, "Локации"),
        (Tab::Split, NAV_SPLIT, "Роутинг"),
        (Tab::Logs, NAV_LOGS, "Логи"),
        (Tab::Settings, NAV_SETTINGS, "Настройки"),
    ];
    for (tab, glyph, label) in items {
        let sel = *tab == current;
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), egui::Sense::click());
        if sel {
            ui.painter().rect_filled(rect, 8.0, CARD2);
            ui.painter().rect_filled(
                egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 8.0), egui::vec2(3.0, 24.0)),
                1.5,
                ACCENT,
            );
        } else if resp.hovered() {
            ui.painter().rect_filled(rect, 8.0, CARD2);
            let col = egui::Color32::from_rgba_unmultiplied(ACCENT.r(), ACCENT.g(), ACCENT.b(), 70);
            ui.painter().rect_filled(
                egui::Rect::from_min_size(rect.left_top() + egui::vec2(0.0, 8.0), egui::vec2(2.0, 24.0)),
                1.0,
                col,
            );
        }
        let col = if sel {
            ACCENT_BRIGHT
        } else if resp.hovered() {
            ACCENT_BRIGHT.gamma_multiply(0.75)
        } else {
            MUTED
        };
        draw_glyph(
            ui.painter(),
            egui::Rect::from_min_size(rect.left_top() + egui::vec2(12.0, 10.0), egui::vec2(20.0, 20.0)),
            glyph,
            col,
        );
        ui.painter().text(
            rect.left_top() + egui::vec2(42.0, 20.0),
            egui::Align2::LEFT_CENTER,
            *label,
            egui::FontId::proportional(13.0),
            if sel { TEXT } else { MUTED },
        );
        if resp.clicked() {
            next = *tab;
        }
        ui.add_space(4.0);
    }
    next
}

impl App {
    fn show_home(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame {
                fill: BG,
                inner_margin: egui::Margin::same(24.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                let saved = ui.clip_rect();
                ui.set_clip_rect(ui.max_rect());
                mosaic(ui);
                ui.set_clip_rect(saved);

                if self.daemon_down && matches!(self.ks_status, Some(KsStatus::Orphaned)) {
                    orphan_banner(ui, &self.tx, self.ctx.clone());
                    ui.add_space(10.0);
                }

                #[cfg(windows)]
                {
                    notice_banner(ui, &mut self.notice_expanded);
                    ui.add_space(10.0);
                    if let Some(upd) = &self.update_status {
                        egui::Frame::default()
                            .fill(ACCENT_DIM.gamma_multiply(0.35))
                            .stroke(egui::Stroke::new(1.0_f32, ACCENT))
                            .rounding(8.0)
                            .inner_margin(egui::Margin::symmetric(12.0, 6.0))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(egui::RichText::new(upd).size(11.5).color(TEXT));
                            });
                        ui.add_space(8.0);
                    }
                }

                if !self.has_auth {
                    egui::Frame::default()
                        .fill(CARD)
                        .stroke(egui::Stroke::new(1.0_f32, ACCENT))
                        .rounding(10.0)
                        .inner_margin(12.0)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.label(
                                egui::RichText::new("Ключ не задан — введите ключ доступа:")
                                    .strong()
                                    .size(12.5)
                                    .color(TEXT),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("X (key):").size(12.0).color(MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.auth_key_buf)
                                        .desired_width(280.0)
                                        .hint_text("xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"),
                                );
                                if ui.button("Сохранить ключ").clicked() {
                                    self.save_auth_buffers();
                                }
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new("HWID:").size(12.0).color(MUTED));
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.auth_hwid_buf)
                                        .desired_width(280.0)
                                        .hint_text(format!("по умолчанию: {}", self.default_hwid_cache)),
                                );
                            });
                            if let Some((ok, msg)) = &self.auth_status {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(msg)
                                        .size(11.0)
                                        .color(if *ok { CONNECTED } else { DANGER }),
                                );
                            }
                        });
                    ui.add_space(10.0);
                }

                let (is_on, is_busy, is_degraded, since_opt, srv_name, srv_sub, status_line, status_col, detail_line, err_line) =
                    match &self.conn_state {
                        ConnState::Connected {
                            gate_id,
                            gate_name,
                            since,
                            exit_ip,
                            latency_ms,
                            rx_bytes,
                            tx_bytes,
                            routing,
                            ..
                        } => {
                            let ip_str = exit_ip.as_deref().unwrap_or("проверка IP...");
                            let lat_str = latency_ms
                                .map(|m| format!(" · {m} ms"))
                                .unwrap_or_default();
                            let detail = format!(
                                "{ip_str}{lat_str}  •  ↓ {} ↑ {}  •  {}",
                                fmt_bytes(*rx_bytes as i64),
                                fmt_bytes(*tx_bytes as i64),
                                routing_label(routing)
                            );
                            (
                                true,
                                false,
                                false,
                                Some(*since),
                                gate_name.clone(),
                                format!("Gate #{gate_id}"),
                                "Подключено".to_string(),
                                CONNECTED,
                                Some(detail),
                                None,
                            )
                        }
                        ConnState::Degraded {
                            gate_id,
                            gate_name,
                            since,
                            reason,
                            failing_for_s,
                            routing,
                            ..
                        } => (
                            true,
                            false,
                            true,
                            Some(*since),
                            gate_name.clone(),
                            format!("Gate #{gate_id} · {}", routing_label(routing)),
                            format!("Проблема с туннелем ({failing_for_s}с)"),
                            WARN,
                            None,
                            Some(reason.clone()),
                        ),
                        ConnState::Connecting {
                            gate_id,
                            gate_name,
                            step,
                            attempt,
                        } => {
                            let st = if *attempt > 1 {
                                format!("Подключение #{attempt} · {step}")
                            } else {
                                format!("Подключение · {step}")
                            };
                            (
                                false,
                                true,
                                false,
                                None,
                                gate_name.clone(),
                                format!("Gate #{gate_id}"),
                                st,
                                ACCENT_BRIGHT,
                                None,
                                None,
                            )
                        }
                        ConnState::Reconnecting {
                            gate_id,
                            gate_name,
                            attempt,
                            retry_in_s,
                            reason,
                        } => (
                            false,
                            true,
                            false,
                            None,
                            gate_name.clone(),
                            format!("Gate #{gate_id}"),
                            format!("Переподключение #{attempt} через {retry_in_s}с"),
                            WARN,
                            None,
                            Some(reason.clone()),
                        ),
                        ConnState::Disconnecting => (
                            false,
                            true,
                            false,
                            None,
                            core::resolve_gate_name(self.default_gate_id(), None),
                            "Отключение...".into(),
                            "Отключение...".into(),
                            MUTED,
                            None,
                            None,
                        ),
                        ConnState::Disconnected { last_error } => {
                            let def_id = self.default_gate_id();
                            let name = core::resolve_gate_name(def_id, None);
                            (
                                false,
                                false,
                                false,
                                None,
                                name,
                                format!("Gate #{def_id} · {}", routing_label(self.settings.routing_mode())),
                                "Отключено".into(),
                                MUTED,
                                None,
                                last_error.clone(),
                            )
                        }
                    };

                let size = 170.0_f32;
                let t = ui.input(|i| i.time) as f32;
                let dt = ui.input(|i| i.stable_dt).min(0.1);
                let block_h = size + 185.0 + 64.0;
                let avail = ui.available_height();
                if avail > block_h {
                    ui.add_space((avail - block_h) * 0.36);
                }

                let _ = ui.allocate_ui_with_layout(
                    egui::vec2(ui.available_width(), size + 135.0),
                    egui::Layout::top_down(egui::Align::Center),
                    |ui| {
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
                        let p = ui.painter();
                        let hovered = resp.hovered();
                        let pressed = resp.is_pointer_button_down_on();
                        if hovered {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        let htarget = if hovered { 1.0_f32 } else { 0.0_f32 };
                        let hd = htarget - self.hover_anim;
                        if hd.abs() > 0.01 {
                            self.hover_anim += hd * (1.0 - (-12.0 * dt).exp());
                            ui.ctx().request_repaint_after(Duration::from_millis(33));
                        }
                        let ha = self.hover_anim;
                        if pressed && self.click_ripple.is_none() {
                            self.click_ripple = Some(t);
                        }
                        let scale = if pressed { 0.96 } else { 1.0 + ha * 0.03 };
                        let tilt = if hovered {
                            let c = rect.center();
                            egui::vec2(
                                (resp.hover_pos().unwrap_or(c).x - c.x) * 0.04,
                                (resp.hover_pos().unwrap_or(c).y - c.y) * 0.04,
                            )
                        } else {
                            egui::vec2(0.0, 0.0)
                        };
                        let rect = rect.scale_from_center(scale).translate(tilt);

                        let dark = if pressed {
                            OFFCUBE.gamma_multiply(0.7)
                        } else if hovered {
                            OFFCUBE.gamma_multiply(1.25)
                        } else {
                            OFFCUBE
                        };
                        let lit_base = if is_degraded { WARN } else { ACCENT };
                        let lit = if pressed {
                            lit_base.gamma_multiply(0.75)
                        } else if hovered && !is_degraded {
                            ACCENT_BRIGHT
                        } else {
                            lit_base
                        };
                        let a = self.conn_anim;
                        let fill = egui::Color32::from_rgb(
                            (dark.r() as f32 + (lit.r() as f32 - dark.r() as f32) * a) as u8,
                            (dark.g() as f32 + (lit.g() as f32 - dark.g() as f32) * a) as u8,
                            (dark.b() as f32 + (lit.b() as f32 - dark.b() as f32) * a) as u8,
                        );
                        p.rect_filled(rect, 10.0, fill);

                        if a > 0.02 {
                            let c = rect.center();
                            let r = rect.width() * 0.48;
                            let core_col = egui::Color32::from_rgba_unmultiplied(
                                ACCENT_CORE.r(),
                                ACCENT_CORE.g(),
                                ACCENT_CORE.b(),
                                (80.0 * a) as u8,
                            );
                            let edge = egui::Color32::from_rgba_unmultiplied(
                                ACCENT_CORE.r(),
                                ACCENT_CORE.g(),
                                ACCENT_CORE.b(),
                                0,
                            );
                            let n = 40usize;
                            let mut mesh = egui::epaint::Mesh::default();
                            mesh.vertices.push(egui::epaint::Vertex {
                                pos: c,
                                uv: egui::epaint::WHITE_UV,
                                color: core_col,
                            });
                            for i in 0..=n {
                                let ang = i as f32 / n as f32 * std::f32::consts::TAU;
                                mesh.vertices.push(egui::epaint::Vertex {
                                    pos: egui::pos2(c.x + ang.cos() * r, c.y + ang.sin() * r),
                                    uv: egui::epaint::WHITE_UV,
                                    color: edge,
                                });
                            }
                            for i in 0..n {
                                mesh.indices.extend_from_slice(&[0, (i + 1) as u32, (i + 2) as u32]);
                            }
                            p.add(egui::Shape::mesh(mesh));
                            let rim = egui::Color32::from_rgba_unmultiplied(
                                ACCENT_CORE.r(),
                                ACCENT_CORE.g(),
                                ACCENT_CORE.b(),
                                (230.0 * a) as u8,
                            );
                            p.rect_stroke(rect.shrink(0.5), 10.0, egui::Stroke::new(1.3_f32, rim));
                        } else if is_busy {
                            p.rect_stroke(rect, 10.0, egui::Stroke::new(1.0_f32, ACCENT_DIM));
                        }

                        if is_busy {
                            let c = rect.center();
                            let r = rect.width() * (0.20 + ha * 0.02);
                            let rot = t * (3.5 + ha * 2.0);
                            let arc_pts: Vec<egui::Pos2> = (0..20)
                                .map(|i| {
                                    let ang = rot + i as f32 / 20.0 * std::f32::consts::TAU * 0.8;
                                    egui::pos2(c.x + ang.cos() * r, c.y + ang.sin() * r)
                                })
                                .collect();
                            p.add(egui::Shape::line(arc_pts, egui::Stroke::new(7.0 + ha * 1.0, ACCENT)));
                            ui.ctx().request_repaint_after(Duration::from_millis(33));
                        } else {
                            let glyph = if is_on { POWER_ICON } else { POWER_OFF };
                            let col_off = TEXT.gamma_multiply(0.9);
                            let gcol = egui::Color32::from_rgba_unmultiplied(
                                (col_off.r() as f32 + (255.0 - col_off.r() as f32) * a) as u8,
                                (col_off.g() as f32 + (255.0 - col_off.g() as f32) * a) as u8,
                                (col_off.b() as f32 + (255.0 - col_off.b() as f32) * a) as u8,
                                (200.0 + 55.0 * a) as u8,
                            );
                            draw_glyph(p, rect.shrink(rect.width() * 0.20), glyph, gcol);
                        }

                        if a > 0.02 && ha > 0.02 {
                            let glow = egui::Color32::from_rgba_unmultiplied(
                                ACCENT_CORE.r(),
                                ACCENT_CORE.g(),
                                ACCENT_CORE.b(),
                                (40.0 * ha) as u8,
                            );
                            p.rect_stroke(rect.expand(1.0), 11.0, egui::Stroke::new(2.0_f32, glow));
                        }

                        if let Some(t0) = self.click_ripple {
                            let age = t - t0;
                            if age < 0.6 {
                                let prog = age / 0.6;
                                let expand = prog * 14.0;
                                let alpha = ((1.0 - prog).powi(2) * 120.0) as u8;
                                let col = egui::Color32::from_rgba_unmultiplied(
                                    ACCENT_CORE.r(),
                                    ACCENT_CORE.g(),
                                    ACCENT_CORE.b(),
                                    alpha,
                                );
                                p.rect_stroke(
                                    rect.expand(expand),
                                    10.0 + expand * 0.4,
                                    egui::Stroke::new(2.0_f32, col),
                                );
                                ui.ctx().request_repaint_after(Duration::from_millis(33));
                            } else {
                                self.click_ripple = None;
                            }
                        }

                        if resp.clicked() {
                            if matches!(self.conn_state, ConnState::Disconnecting) {
                                // Ignore duplicate clicks while disconnecting.
                            } else if is_on || is_busy {
                                self.disconnect();
                            } else {
                                let g = self.default_gate_id();
                                self.connect(g);
                            }
                        }

                        ui.add_space(18.0);
                        ui.label(egui::RichText::new(status_line).size(14.0).color(status_col));
                        if let Some(ks) = &self.ks_status {
                            ks_badge(ui, ks);
                        }
                        if self.settings.always_on {
                            ui.label(egui::RichText::new("ALWAYS-ON · автоподключение включено").size(10.0).color(ACCENT_BRIGHT));
                        }

                        if is_on || is_busy {
                            ui.add_space(6.0);
                            let elapsed = since_opt
                                .map(|s| core::unix_now().saturating_sub(s))
                                .unwrap_or(0);
                            let h = elapsed / 3600;
                            let m = (elapsed % 3600) / 60;
                            let sec = elapsed % 60;
                            ui.label(
                                egui::RichText::new(format!("{h:02}:{m:02}:{sec:02}"))
                                    .monospace()
                                    .strong()
                                    .size(44.0)
                                    .color(TEXT),
                            );
                            if let Some(detail) = detail_line {
                                ui.label(egui::RichText::new(detail).size(12.0).color(MUTED));
                            }
                        }
                    },
                );
                ui.add_space(28.0);

                // server card — single exact rect for background, border, hover, and click hit-test
                let card_w = (ui.available_width() * 0.82).min(520.0).max(260.0);
                let pad_x = ((ui.available_width() - card_w) * 0.5).max(0.0);
                let mut go_locations = false;
                ui.horizontal(|ui| {
                    ui.add_space(pad_x);
                    let (rect, resp) =
                        ui.allocate_exact_size(egui::vec2(card_w, 64.0), egui::Sense::click());
                    let hovered = resp.hovered();
                    if hovered {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                    }
                    let bg = if hovered { CARD2 } else { CARD };
                    let stroke = if hovered {
                        egui::Stroke::new(1.5_f32, ACCENT_BRIGHT)
                    } else {
                        egui::Stroke::new(1.0_f32, ACCENT_DIM)
                    };
                    let cp = ui.painter().with_clip_rect(rect);
                    cp.rect_filled(rect, 12.0, bg);
                    cp.rect_stroke(rect.shrink(0.5), 12.0, stroke);

                    let chip = egui::Rect::from_min_size(
                        rect.left_top() + egui::vec2(16.0, 18.0),
                        egui::vec2(28.0, 28.0),
                    );
                    cp.rect_filled(chip, 6.0, ACCENT);
                    draw_glyph(&cp, chip.shrink(7.0), FLAG_ICON, egui::Color32::WHITE);

                    cp.text(
                        rect.left_top() + egui::vec2(56.0, 15.0),
                        egui::Align2::LEFT_TOP,
                        &srv_name,
                        egui::FontId::proportional(14.0),
                        TEXT,
                    );
                    cp.text(
                        rect.left_top() + egui::vec2(56.0, 36.0),
                        egui::Align2::LEFT_TOP,
                        &srv_sub,
                        egui::FontId::proportional(11.0),
                        MUTED,
                    );

                    let bar_col = if is_degraded {
                        WARN
                    } else if is_on {
                        CONNECTED
                    } else {
                        MUTED
                    };
                    let baseline = rect.center().y + 10.0;
                    let x0 = rect.right() - 58.0;
                    for (i, h) in [9.0_f32, 15.0, 21.0].iter().enumerate() {
                        let x = x0 + i as f32 * 8.0;
                        cp.rect_filled(
                            egui::Rect::from_min_size(
                                egui::pos2(x, baseline - h),
                                egui::vec2(5.5, *h),
                            ),
                            1.0,
                            bar_col,
                        );
                    }
                    cp.text(
                        egui::pos2(rect.right() - 20.0, rect.center().y),
                        egui::Align2::CENTER_CENTER,
                        "›",
                        egui::FontId::proportional(24.0),
                        TEXT,
                    );

                    if resp.clicked() {
                        go_locations = true;
                    }
                });
                if go_locations {
                    self.tab = Tab::Locations;
                }

                if let Some(e) = self.ui_error.as_ref().or(err_line.as_ref()) {
                    ui.add_space(12.0);
                    ui.label(egui::RichText::new(e).color(DANGER).size(11.0));
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "traffic {} • expires {}",
                            fmt_bytes(self.data_used.unwrap_or(-1)),
                            self.eval_expires.as_deref().unwrap_or("—")
                        ))
                        .size(10.0)
                        .color(MUTED),
                    );
                });
            });
    }

    fn show_locations(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame {
                fill: BG,
                inner_margin: egui::Margin::same(20.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Локации").strong().size(16.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Обновить").clicked() {
                            self.refresh_locs();
                        }
                        let disconn = matches!(self.conn_state, ConnState::Disconnected { .. });
                        let ping_lbl = if self.pings_busy { "Пинг..." } else { "Пинг" };
                        if ui
                            .add_enabled(disconn && !self.pings_busy, egui::Button::new(ping_lbl))
                            .on_disabled_hover_text("пинг измеряется при отключённом VPN")
                            .clicked()
                        {
                            self.ping_locations();
                        }
                    });
                });
                ui.label(egui::RichText::new(&self.locs_status).size(11.0).color(MUTED));
                ui.add_space(12.0);
                let active_gate = match &self.conn_state {
                    ConnState::Connected { gate_id, .. }
                    | ConnState::Degraded { gate_id, .. }
                    | ConnState::Connecting { gate_id, .. } => Some(*gate_id),
                    _ => None,
                };
                let locs = self.locs.clone();
                let mut connect_to: Option<i64> = None;
                egui::ScrollArea::vertical().show(ui, |ui| {
                    if let Some(best) = locs.iter().find(|l| l.is_best).or_else(|| locs.first()) {
                        let (rect, resp) =
                            ui.allocate_exact_size(egui::vec2(ui.available_width(), 64.0), egui::Sense::click());
                        ui.painter().rect_filled(rect, 14.0, CARD);
                        ui.painter().rect_stroke(rect, 14.0, egui::Stroke::new(1.5_f32, ACCENT));
                        let chip = egui::Rect::from_min_size(
                            rect.left_top() + egui::vec2(14.0, 14.0),
                            egui::vec2(36.0, 36.0),
                        );
                        ui.painter().rect_filled(chip, 8.0, ACCENT);
                        draw_glyph(ui.painter(), chip.shrink(9.0), FLAG_ICON, egui::Color32::WHITE);
                        ui.painter().text(
                            rect.left_top() + egui::vec2(64.0, 18.0),
                            egui::Align2::LEFT_TOP,
                            "Лучший сервер",
                            egui::FontId::proportional(15.0),
                            TEXT,
                        );
                        ui.painter().text(
                            rect.left_top() + egui::vec2(64.0, 40.0),
                            egui::Align2::LEFT_TOP,
                            &best.name,
                            egui::FontId::proportional(11.0),
                            MUTED,
                        );
                        ui.painter().text(
                            egui::pos2(rect.right() - 20.0, rect.center().y),
                            egui::Align2::CENTER_CENTER,
                            "›",
                            egui::FontId::proportional(28.0),
                            TEXT,
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            ui.painter()
                                .rect_stroke(rect.shrink(0.5), 14.0, egui::Stroke::new(1.5_f32, ACCENT_BRIGHT));
                        }
                        if resp.clicked() {
                            connect_to = Some(best.id);
                        }
                        ui.add_space(10.0);
                    }

                    for l in &locs {
                        let selected = active_gate == Some(l.id);
                        let (rect, resp) =
                            ui.allocate_exact_size(egui::vec2(ui.available_width(), 56.0), egui::Sense::click());
                        ui.painter().rect_filled(rect, 12.0, if selected { CARD2 } else { CARD });
                        if selected {
                            ui.painter().rect_stroke(rect.shrink(0.5), 12.0, egui::Stroke::new(1.2_f32, ACCENT));
                        } else if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            ui.painter().rect_stroke(rect.shrink(0.5), 12.0, egui::Stroke::new(1.0_f32, ACCENT_DIM));
                        }
                        let chip = egui::Rect::from_min_size(
                            rect.left_top() + egui::vec2(14.0, 15.0),
                            egui::vec2(34.0, 26.0),
                        );
                        ui.painter().rect_filled(chip, 6.0, ACCENT_DIM);
                        ui.painter().rect_stroke(chip, 6.0, egui::Stroke::new(1.0_f32, ACCENT));
                        ui.painter().text(
                            chip.center(),
                            egui::Align2::CENTER_CENTER,
                            flag_for(&l.shortname),
                            egui::FontId::proportional(10.0),
                            TEXT,
                        );
                        ui.painter().text(
                            rect.left_top() + egui::vec2(56.0, 12.0),
                            egui::Align2::LEFT_TOP,
                            &l.name,
                            egui::FontId::proportional(14.0),
                            TEXT,
                        );
                        let gw_count = l.gateways.len();
                        let gw_addr = l
                            .gateways
                            .first()
                            .map(|g| format!(" · {}", g.address))
                            .unwrap_or_default();
                        let sub = if gw_count == 1 {
                            format!("1 узел{gw_addr}")
                        } else {
                            format!("{gw_count} узлов{gw_addr}")
                        };
                        ui.painter().text(
                            rect.left_top() + egui::vec2(56.0, 34.0),
                            egui::Align2::LEFT_TOP,
                            sub,
                            egui::FontId::proportional(11.0),
                            MUTED,
                        );
                        let ping_ms = self.gate_pings.get(&l.id).copied();
                        let bar_col = if selected {
                            CONNECTED
                        } else if let Some(ms) = ping_ms {
                            if ms < 120 {
                                CONNECTED
                            } else if ms < 250 {
                                WARN
                            } else {
                                DANGER
                            }
                        } else {
                            MUTED
                        };
                        if let Some(ms) = ping_ms {
                            ui.painter().text(
                                egui::pos2(rect.right() - 60.0, rect.center().y),
                                egui::Align2::RIGHT_CENTER,
                                format!("{ms} ms"),
                                egui::FontId::monospace(11.0),
                                bar_col,
                            );
                        }
                        let base_y = rect.center().y + 10.0;
                        let bx = rect.right() - 50.0;
                        for (i, h) in [8.0_f32, 13.0, 18.0].iter().enumerate() {
                            let x = bx + i as f32 * 7.0;
                            ui.painter().rect_filled(
                                egui::Rect::from_min_size(egui::pos2(x, base_y - h), egui::vec2(4.5, *h)),
                                1.0,
                                bar_col,
                            );
                        }
                        ui.painter().text(
                            egui::pos2(rect.right() - 16.0, rect.center().y),
                            egui::Align2::CENTER_CENTER,
                            "›",
                            egui::FontId::proportional(22.0),
                            MUTED,
                        );
                        if resp.clicked() {
                            connect_to = Some(l.id);
                        }
                        ui.add_space(8.0);
                    }
                });
                if let Some(id) = connect_to {
                    self.connect(id);
                    self.tab = Tab::Home;
                }
            });
    }

    fn show_split(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame {
                fill: BG,
                inner_margin: egui::Margin::same(20.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("Роутинг").strong().size(16.0));
                ui.add_space(10.0);

                let cur = self.settings.routing_mode().to_string();
                let mut next_mode: Option<String> = None;

                egui::Frame::default()
                    .fill(CARD)
                    .rounding(14.0)
                    .inner_margin(16.0)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Режим (применяется сразу / с переподключением)").strong().size(13.0));
                        ui.add_space(8.0);
                        let modes = [
                            ("strict", "Всё через VPN", "весь трафик в туннель"),
                            ("bypass", "Обход для RU", "RU сайты напрямую (по умолчанию)"),
                            ("direct", "Прямой (только прокси)", "трафик напрямую, VPN только через 127.0.0.1:2080"),
                        ];
                        for (key, label, hint) in modes {
                            let sel = cur == key;
                            let (rect, resp) =
                                ui.allocate_exact_size(egui::vec2(ui.available_width(), 44.0), egui::Sense::click());
                            if sel {
                                ui.painter().rect_filled(rect, 10.0, CARD2);
                                ui.painter().rect_stroke(rect, 10.0, egui::Stroke::new(1.5_f32, ACCENT));
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, 10.0, CARD2);
                            }
                            let dot_c = rect.left_center() + egui::vec2(14.0, 0.0);
                            ui.painter().circle_filled(dot_c, 5.0, if sel { ACCENT } else { MUTED });
                            if sel {
                                ui.painter().circle_stroke(dot_c, 7.0, egui::Stroke::new(1.5_f32, ACCENT));
                            }
                            ui.painter().text(
                                rect.left_top() + egui::vec2(32.0, 12.0),
                                egui::Align2::LEFT_TOP,
                                label,
                                egui::FontId::proportional(13.0),
                                TEXT,
                            );
                            ui.painter().text(
                                rect.left_top() + egui::vec2(32.0, 30.0),
                                egui::Align2::LEFT_TOP,
                                hint,
                                egui::FontId::proportional(11.0),
                                MUTED,
                            );
                            if resp.clicked() && !sel {
                                next_mode = Some(key.to_string());
                            }
                            ui.add_space(6.0);
                        }
                    });

                if let Some(mode) = next_mode {
                    self.set_routing(mode);
                }

                ui.add_space(12.0);
                egui::Frame::default()
                    .fill(CARD)
                    .rounding(14.0)
                    .inner_margin(16.0)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("DNS и защита").strong().size(13.0));
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("DNS:").size(12.0).color(MUTED));
                            let resp = ui.add(
                                egui::TextEdit::singleline(&mut self.dns_buf)
                                    .desired_width(140.0)
                                    .hint_text("1.1.1.1"),
                            );
                            if resp.lost_focus() {
                                self.commit_dns();
                            }
                            ui.label(
                                egui::RichText::new("сохраняется по Enter/потере фокуса")
                                    .size(10.0)
                                    .color(MUTED),
                            );
                        });
                        ui.add_space(12.0);
                        // Always-On VPN toggle
                        let ao_on = self.settings.always_on;
                        if draw_toggle_pill(
                            ui,
                            "Непрерывный VPN (Always-On)",
                            "автозапуск при входе и постоянное удержание туннеля",
                            ao_on,
                            true,
                        ) {
                            let next = !ao_on;
                            self.settings.always_on = next;
                            self.spawn(move |tx, _| {
                                let r = daemon::ipc_connect()
                                    .map_err(|e| e.to_string())
                                    .and_then(|c| daemon::client_set_always_on(&c, next));
                                let _ = tx.send(GuiEvent::KsAction(r));
                            });
                        }

                        ui.add_space(10.0);
                        #[cfg(windows)]
                        {
                            let elevated = core::win_is_elevated();
                            let tun_on = self.settings.use_tun();
                            let sub = if elevated {
                                "перенаправлять весь трафик ПК через Wintun (админ)"
                            } else {
                                "при выключенном TUN работает системный прокси без прав админа"
                            };
                            if draw_toggle_pill(
                                ui,
                                "TUN-интерфейс (Wintun)",
                                sub,
                                tun_on,
                                true,
                            ) {
                                let next = !tun_on;
                                self.settings.win_tun = Some(next);
                                let should_reconnect = matches!(
                                    self.conn_state,
                                    ConnState::Connected { .. } | ConnState::Degraded { .. }
                                );
                                self.spawn(move |tx, _| {
                                    let r = Settings::save_key("win_tun", Value::Bool(next)).and_then(|_| {
                                        if should_reconnect {
                                            daemon::ipc_connect()
                                                .and_then(|c| {
                                                    let gate = Settings::load().last_gate.unwrap_or(2);
                                                    daemon::client_connect(&c, gate, next)
                                                })
                                        } else {
                                            Ok(())
                                        }
                                    });
                                    let _ = tx.send(GuiEvent::KsAction(r));
                                });
                            }
                            if !elevated {
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("Сейчас без прав администратора (системный прокси)")
                                            .size(10.5)
                                            .color(WARN),
                                    );
                                    if ui.small_button("Перезапустить от администратора").clicked() {
                                        match core::win_relaunch_elevated() {
                                            Ok(()) => std::process::exit(0),
                                            Err(e) => self.ui_error = Some(e),
                                        }
                                    }
                                });
                            }
                        }
                        #[cfg(unix)]
                        {
                        // Kill Switch toggle + installer
                        let ks = self
                            .ks_status
                            .clone()
                            .unwrap_or(KsStatus::Disabled {
                                avail: KsAvail::NotInstalled,
                            });
                        let (ks_on, avail) = match &ks {
                            KsStatus::Disabled { avail } => (false, *avail),
                            KsStatus::Unavailable { avail } => (true, *avail),
                            _ => (true, KsAvail::Ready),
                        };
                        let busy = self.ks_busy;
                        if draw_toggle_pill(
                            ui,
                            "Kill switch",
                            "блокировать весь интернет вне туннеля (nftables)",
                            ks_on,
                            avail == KsAvail::Ready && !busy,
                        ) {
                            self.ks_busy = true;
                            self.spawn(move |tx, _| {
                                let r = daemon::ipc_connect()
                                    .map_err(|e| e.to_string())
                                    .and_then(|c| daemon::client_set_kill_switch(&c, !ks_on));
                                let _ = tx.send(GuiEvent::KsAction(r));
                            });
                        }
                        if avail != KsAvail::Ready {
                            let msg = match avail {
                                KsAvail::Insecure => "помощник небезопасен (не root-owned) — переустановите",
                                _ => "требуется root-помощник nftables (/usr/local/libexec/faygo-killswitch)",
                            };
                            ui.label(egui::RichText::new(msg).size(10.0).color(WARN));
                            if ui
                                .add_enabled(!busy, egui::Button::new("Установить (пароль администратора)"))
                                .clicked()
                            {
                                self.ks_busy = true;
                                self.spawn(|tx, _| {
                                    let r = core::ks_install(core::Elevate::Pkexec).and_then(|_| {
                                        daemon::ipc_connect()
                                            .map_err(|e| e.to_string())
                                            .and_then(|c| daemon::client_recheck_kill_switch(&c))
                                    });
                                    let _ = tx.send(GuiEvent::KsAction(r));
                                });
                            }
                        } else {
                            ui.add_space(6.0);
                            let mut block_lan = self.settings.ks_block_lan;
                            let mut strict_dns = self.settings.ks_strict_dns;
                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut block_lan, "Блокировать LAN").changed() {
                                    self.settings.ks_block_lan = block_lan;
                                    self.spawn(move |tx, _| {
                                        let r = Settings::save_key("ks_block_lan", Value::Bool(block_lan))
                                            .and_then(|_| {
                                                daemon::ipc_connect()
                                                    .map_err(|e| e.to_string())
                                                    .and_then(|c| daemon::client_recheck_kill_switch(&c))
                                            });
                                        let _ = tx.send(GuiEvent::KsAction(r));
                                    });
                                }
                                if ui.checkbox(&mut strict_dns, "Строгий DNS").changed() {
                                    self.settings.ks_strict_dns = strict_dns;
                                    self.spawn(move |tx, _| {
                                        let r = Settings::save_key("ks_strict_dns", Value::Bool(strict_dns))
                                            .and_then(|_| {
                                                daemon::ipc_connect()
                                                    .map_err(|e| e.to_string())
                                                    .and_then(|c| daemon::client_recheck_kill_switch(&c))
                                            });
                                        let _ = tx.send(GuiEvent::KsAction(r));
                                    });
                                }
                            });
                        }
                        if self.daemon_down && matches!(self.ks_status, Some(KsStatus::Orphaned)) {
                            ui.add_space(10.0);
                            orphan_banner(ui, &self.tx, self.ctx.clone());
                        }
                        }
                    });
            });
    }

    fn show_logs(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame {
                fill: BG,
                inner_margin: egui::Margin::same(20.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Логи (sing-box + faygo)").strong().size(16.0));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Обновить").clicked() {
                            self.refresh_logs();
                        }
                        let send_lbl = if self.report_busy {
                            "Отправка..."
                        } else {
                            "Отправить логи"
                        };
                        if ui
                            .add_enabled(!self.report_busy && !self.diag_busy, egui::Button::new(send_lbl))
                            .clicked()
                        {
                            self.send_report_now();
                        }
                        let diag_lbl = if self.diag_busy {
                            "Проверка..."
                        } else {
                            "Диагностика"
                        };
                        if ui
                            .add_enabled(!self.diag_busy && !self.report_busy, egui::Button::new(diag_lbl))
                            .clicked()
                        {
                            self.run_diagnostics_now();
                        }
                        let copied_recent = self
                            .logs_copied_at
                            .map(|t| t.elapsed() < Duration::from_secs(2))
                            .unwrap_or(false);
                        let copy_lbl = if copied_recent { "Скопировано" } else { "Скопировать всё" };
                        if ui.button(copy_lbl).clicked() {
                            ctx.copy_text(self.logs_text.clone());
                            self.logs_copied_at = Some(Instant::now());
                        }
                        if ui.button("Очистить").clicked() {
                            for name in [
                                "faygo.log",
                                "diag.log",
                                "sandbox.log",
                                "sandbox-sing-box.log",
                                "sandbox.stderr",
                                "sing-box.log",
                                "sing-box.stderr",
                            ] {
                                let _ = std::fs::write(core::logs_dir().join(name), "");
                            }
                            self.log_lines.clear();
                            self.logs_text = "(логи очищены)".into();
                        }
                    });
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("папка: {}", core::logs_dir().display()))
                            .size(10.5)
                            .color(MUTED),
                    );
                    if let Some((ok, msg)) = &self.report_status {
                        ui.label(
                            egui::RichText::new(format!("· {msg}"))
                                .size(10.5)
                                .color(if *ok { CONNECTED } else { DANGER }),
                        );
                    }
                });
                ui.add_space(8.0);
                egui::Frame::default()
                    .fill(CARD)
                    .rounding(10.0)
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical().stick_to_bottom(true).show(ui, |ui| {
                            let mut view = self.logs_text.as_str();
                            ui.add(
                                egui::TextEdit::multiline(&mut view)
                                    .font(egui::TextStyle::Monospace)
                                    .text_color(TEXT)
                                    .desired_width(f32::INFINITY)
                                    .desired_rows(22)
                                    .frame(false),
                            );
                        });
                    });
            });
    }

    fn show_settings(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame {
                fill: BG,
                inner_margin: egui::Margin::same(20.0),
                ..Default::default()
            })
            .show(ctx, |ui| {
                ui.label(egui::RichText::new("Настройки").strong().size(16.0));
                ui.add_space(10.0);
                egui::ScrollArea::vertical().show(ui, |ui| {
                egui::Frame::default()
                    .fill(CARD)
                    .rounding(14.0)
                    .inner_margin(16.0)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new("Auth (X-Access-Key / X-HwID)").strong().size(13.0));
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("X (key):").size(12.0).color(MUTED));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.auth_key_buf)
                                    .desired_width(320.0)
                                    .hint_text("xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx"),
                            );
                        });
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("HWID:").size(12.0).color(MUTED));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.auth_hwid_buf)
                                    .desired_width(320.0)
                                    .hint_text(format!("по умолчанию: {}", self.default_hwid_cache)),
                            );
                        });
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if ui.button("Сохранить Auth").clicked() {
                                self.save_auth_buffers();
                            }
                            if ui.button("Сбросить HWID").clicked() {
                                self.auth_hwid_buf.clear();
                                let mut a = core::auth_load();
                                if a.token.is_none() && !self.auth_key_buf.trim().is_empty() {
                                    a.token = Some(self.auth_key_buf.trim().to_string());
                                }
                                a.hwid = None;
                                match core::auth_save(&a) {
                                    Ok(()) => {
                                        self.sync_auth_cache();
                                        self.auth_status = Some((
                                            true,
                                            format!("HWID сброшен (по умолчанию: {})", self.default_hwid_cache),
                                        ));
                                    }
                                    Err(e) => {
                                        self.auth_status = Some((false, e));
                                    }
                                }
                            }
                        });
                        if let Some((ok, msg)) = &self.auth_status {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(msg)
                                    .size(11.0)
                                    .color(if *ok { CONNECTED } else { DANGER }),
                            );
                        }
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(&self.auth_summary_cache).size(11.0).color(MUTED));
                        ui.add_space(10.0);
                        ui.label(egui::RichText::new("Core").strong().size(13.0));
                        ui.label(
                            egui::RichText::new(format!("core: {}", self.core_path))
                                .size(11.0)
                                .color(MUTED),
                        );
                        ui.add_space(10.0);
                        #[cfg(windows)]
                        {
                            ui.label(egui::RichText::new("Обновления (GitHub + Google Drive fallback)").strong().size(13.0));
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let lbl = if self.update_busy {
                                    "Проверка / загрузка..."
                                } else {
                                    "Проверить обновления"
                                };
                                if ui.add_enabled(!self.update_busy, egui::Button::new(lbl)).clicked() {
                                    self.check_updates(false);
                                }
                                if let Some(msg) = &self.update_status {
                                    ui.label(egui::RichText::new(msg).size(11.0).color(ACCENT_BRIGHT));
                                }
                            });
                            ui.add_space(10.0);
                        }
                        ui.label(egui::RichText::new("Диагностика и авто-логи").strong().size(13.0));
                        ui.add_space(4.0);
                        let mut auto_send = self.settings.use_auto_send_logs();
                        if ui
                            .checkbox(&mut auto_send, "Автоотправка логов при сбоях (ключ маскируется)")
                            .changed()
                        {
                            self.settings.auto_send_logs = Some(auto_send);
                            let _ = Settings::save_key("auto_send_logs", Value::Bool(auto_send));
                        }
                        let mut auto_sandbox = self.settings.use_sandbox_probe();
                        if ui
                            .checkbox(
                                &mut auto_sandbox,
                                "Фоновый тест в песочнице при сбое (без перехвата трафика)",
                            )
                            .changed()
                        {
                            self.settings.sandbox_probe = Some(auto_sandbox);
                            let _ = Settings::save_key("sandbox_probe", Value::Bool(auto_sandbox));
                        }
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("URL сборщика:").size(12.0).color(MUTED));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.log_endpoint_buf)
                                    .desired_width(270.0)
                                    .hint_text("https://faygo-logs.<name>.workers.dev"),
                            );
                            if ui.button("Сохранить URL").clicked() {
                                let trimmed = self.log_endpoint_buf.trim().to_string();
                                let val = if trimmed.is_empty() {
                                    self.settings.log_endpoint = None;
                                    Value::Null
                                } else {
                                    self.settings.log_endpoint = Some(trimmed.clone());
                                    Value::String(trimmed)
                                };
                                match Settings::save_key("log_endpoint", val) {
                                    Ok(()) => {
                                        self.report_status = Some((true, "URL сохранён".into()));
                                    }
                                    Err(e) => {
                                        self.report_status = Some((false, e));
                                    }
                                }
                            }
                        });
                        ui.horizontal(|ui| {
                            let send_lbl = if self.report_busy { "Отправка..." } else { "Отправить сейчас" };
                            if ui
                                .add_enabled(!self.report_busy && !self.diag_busy, egui::Button::new(send_lbl))
                                .clicked()
                            {
                                self.send_report_now();
                            }
                            let diag_lbl = if self.diag_busy { "Проверка..." } else { "Диагностика сети" };
                            if ui
                                .add_enabled(!self.diag_busy && !self.report_busy, egui::Button::new(diag_lbl))
                                .clicked()
                            {
                                self.run_diagnostics_now();
                            }
                            if ui
                                .add_enabled(!self.diag_busy && !self.report_busy, egui::Button::new("Тест в песочнице"))
                                .clicked()
                            {
                                self.run_sandbox_now();
                            }
                            if let Some((ok, msg)) = &self.report_status {
                                ui.label(
                                    egui::RichText::new(msg)
                                        .size(11.0)
                                        .color(if *ok { CONNECTED } else { DANGER }),
                                );
                            }
                        });
                        ui.add_space(10.0);
                        ui.label(egui::RichText::new("About").strong().size(13.0));
                        ui.label(
                            egui::RichText::new(concat!(
                                "faygo ",
                                env!("CARGO_PKG_VERSION"),
                                " — open-source Linux & Windows client for Faygo Connect.\nSingle daemon + sing-box."
                            ))
                            .size(11.0)
                            .color(MUTED),
                        );
                    });
                });
            });
    }
}

fn mosaic(ui: &mut egui::Ui) {
    let rect = ui.max_rect();
    let p = ui.painter();
    let s: f32 = 22.0;
    let pad = 14.0;
    for (dx, dy, c) in [
        (0.0, 0.0, SQUARE_L),
        (s * 0.9, s * 0.9, SQUARE),
        (s * 1.8, 0.0, ACCENT),
        (s * 0.9, s * 1.8, SQUARE_L),
        (s * 1.8, s * 0.9, SQUARE),
    ] {
        p.rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.right() - pad - s - dx, rect.top() + pad + dy),
                egui::vec2(s, s),
            ),
            0.0,
            c,
        );
    }
    let mid_y = rect.top() + rect.height() * 0.42;
    for (dx, dy, c) in [
        (0.0, 0.0, SQUARE),
        (s, s, SQUARE_L),
        (0.0, s * 2.0, ACCENT),
    ] {
        p.rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.left() + pad + dx, mid_y + dy),
                egui::vec2(s, s),
            ),
            0.0,
            c,
        );
    }
    for (dx, dy, c) in [(s * 0.9, 0.0, SQUARE), (0.0, s * 0.9, SQUARE_L)] {
        p.rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(rect.right() - pad - s - dx, rect.bottom() - pad - s - dy),
                egui::vec2(s, s),
            ),
            0.0,
            c,
        );
    }
}

fn draw_logo_mark(p: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    const MASK: [&str; 16] = [
        "................",
        "................",
        "................",
        "..........###...",
        "...###....###...",
        "...###..#####...",
        "...###..###.....",
        "...###..###.....",
        "...########.....",
        "...######.......",
        "...#########....",
        "...#########....",
        "...#########....",
        "................",
        "................",
        "................",
    ];
    let cell = rect.width() / 16.0;
    for (gy, row) in MASK.iter().enumerate() {
        for (gx, ch) in row.chars().enumerate() {
            if ch == '#' {
                p.rect_filled(
                    egui::Rect::from_min_size(
                        rect.left_top() + egui::vec2(gx as f32 * cell, gy as f32 * cell),
                        egui::vec2(cell, cell),
                    ),
                    0.0,
                    color,
                );
            }
        }
    }
}

fn ks_badge(ui: &mut egui::Ui, ks: &KsStatus) {
    let now = core::unix_now();
    let (txt, col) = match ks {
        KsStatus::Disabled { .. } => return,
        KsStatus::Standby => ("KILL SWITCH · ожидание".to_string(), MUTED),
        KsStatus::Armed => ("KILL SWITCH · защита активна".into(), CONNECTED),
        KsStatus::Blocking { since } => (
            format!("KILL SWITCH · интернет заблокирован {}с", now.saturating_sub(*since)),
            WARN,
        ),
        KsStatus::Unavailable { .. } => ("KILL SWITCH · не установлен — трафик не защищён".into(), WARN),
        KsStatus::Error { message } => (format!("KILL SWITCH · НЕ ЗАЩИЩАЕТ: {message}"), DANGER),
        KsStatus::Orphaned => ("KILL SWITCH · блокирует, демон не запущен".into(), DANGER),
    };
    ui.add_space(4.0);
    egui::Frame::default()
        .fill(col.gamma_multiply(0.12))
        .stroke(egui::Stroke::new(1.0_f32, col))
        .rounding(8.0)
        .inner_margin(egui::Margin::symmetric(10.0, 4.0))
        .show(ui, |ui| ui.label(egui::RichText::new(txt).size(11.0).color(col)));
}

fn draw_toggle_pill(
    ui: &mut egui::Ui,
    title: &str,
    subtitle: &str,
    on: bool,
    interactive: bool,
) -> bool {
    let sense = if interactive {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 38.0), sense);
    if interactive && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let label_col = if on && interactive { TEXT } else { MUTED };
    ui.painter().text(
        rect.left_top() + egui::vec2(0.0, 4.0),
        egui::Align2::LEFT_TOP,
        title,
        egui::FontId::proportional(13.0),
        label_col,
    );
    ui.painter().text(
        rect.left_top() + egui::vec2(0.0, 22.0),
        egui::Align2::LEFT_TOP,
        subtitle,
        egui::FontId::proportional(10.0),
        MUTED,
    );
    let pill = egui::Rect::from_min_size(
        rect.right_top() + egui::vec2(-46.0, 9.0),
        egui::vec2(38.0, 20.0),
    );
    let pill_col = if !interactive {
        CARD2
    } else if on {
        ACCENT
    } else {
        CARD2
    };
    ui.painter().rect_filled(pill, 10.0, pill_col);
    let knob_x = if on { pill.right() - 11.0 } else { pill.left() + 11.0 };
    let knob_col = if interactive { egui::Color32::WHITE } else { MUTED };
    ui.painter()
        .circle_filled(egui::pos2(knob_x, pill.center().y), 7.0, knob_col);
    interactive && resp.clicked()
}

#[cfg(windows)]
fn notice_banner(ui: &mut egui::Ui, expanded: &mut bool) {
    egui::Frame::default()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, ACCENT_DIM))
        .rounding(10.0)
        .inner_margin(egui::Margin::symmetric(12.0, 9.0))
        .show(ui, |ui| {
            let total_w = ui.available_width();
            ui.set_width(total_w);
            ui.horizontal(|ui| {
                let btn_w = 96.0;
                let text_w = (total_w - btn_w - 12.0).max(160.0);
                ui.allocate_ui_with_layout(
                    egui::vec2(text_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "- проект блять создан для друзей от имени АРТУРА\n\
                                     если вы кому то передадите впн без спроса я приеду к вашей маме и вам будет очень очень плохо а вашей маме очень очень хорошо",
                                )
                                .size(11.5)
                                .color(TEXT),
                            )
                            .wrap(),
                        );
                    },
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                    let label = if *expanded { "Свернуть" } else { "Подробнее" };
                    if ui.small_button(label).clicked() {
                        *expanded = !*expanded;
                    }
                });
            });
            if *expanded {
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "ядро там уебищное закрытое так что за ваши данные я не ручаюсь я постараюсь посмотреть как свободное время будет что там за хуйня но мне похуй честно\n\
                             обращайтесь лично ко мне если есть вопросы",
                        )
                        .size(11.0)
                        .color(MUTED),
                    )
                    .wrap(),
                );
            }
        });
}

fn orphan_banner(
    ui: &mut egui::Ui,
    tx: &Sender<GuiEvent>,
    ctx: Arc<Mutex<Option<egui::Context>>>,
) {
    egui::Frame::default()
        .fill(DANGER.gamma_multiply(0.15))
        .stroke(egui::Stroke::new(1.0_f32, DANGER))
        .rounding(10.0)
        .inner_margin(10.0)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("Kill switch блокирует интернет, но демон не запущен.")
                    .size(12.0)
                    .color(TEXT),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui.button("Запустить демон").clicked() {
                    let tx = tx.clone();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || {
                        let r = daemon::ipc_connect()
                            .and_then(|c| daemon::ensure_daemon(&c));
                        let _ = tx.send(GuiEvent::KsAction(r));
                        if let Ok(g) = ctx.lock() {
                            if let Some(c) = g.as_ref() {
                                c.request_repaint();
                            }
                        }
                    });
                }
                if ui.button("Снять блокировку").clicked() {
                    let tx = tx.clone();
                    let ctx = ctx.clone();
                    std::thread::spawn(move || {
                        let _ = tx.send(GuiEvent::KsAction(core::ks_disable()));
                        if let Ok(g) = ctx.lock() {
                            if let Some(c) = g.as_ref() {
                                c.request_repaint();
                            }
                        }
                    });
                }
            });
        });
}

pub(crate) fn run(minimized: bool) -> i32 {
    #[cfg(windows)]
    core::win_cleanup_old_exe();
    let (tx, rx) = channel::<GuiEvent>();
    let shared_ctx: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

    // Single-instance check: if GUI is already open on D-Bus, raise it and exit.
    #[cfg(unix)]
    let _dbus_conn = if let Ok(conn) = daemon::ipc_connect() {
        let ok = conn
            .object_server()
            .at(
                GUI_OBJ_PATH,
                GuiDbusService {
                    tx: tx.clone(),
                    ctx: shared_ctx.clone(),
                },
            )
            .is_ok();
        if ok && conn.request_name(GUI_BUS_NAME).is_err() {
            let _ = conn.call_method(
                Some(GUI_BUS_NAME),
                GUI_OBJ_PATH,
                Some(GUI_BUS_NAME),
                "Raise",
                &(),
            );
            return 0;
        }
        Some(conn)
    } else {
        None
    };

    let mut vp = egui::ViewportBuilder::default()
        .with_title("Faygo Connect")
        .with_app_id("faygo")
        .with_inner_size([880.0, 560.0])
        .with_min_inner_size([720.0, 480.0])
        .with_decorations(cfg!(windows))
        .with_resizable(true)
        .with_maximize_button(true)
        .with_minimize_button(true)
        .with_active(!minimized);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")) {
        vp = vp.with_icon(std::sync::Arc::new(icon));
    }
    let opts = eframe::NativeOptions {
        viewport: vp,
        ..eframe::NativeOptions::default()
    };
    match eframe::run_native(
        "Faygo Connect",
        opts,
        Box::new(move |cc| Ok(Box::new(App::new(cc, tx, rx, shared_ctx)))),
    ) {
        Ok(()) => 0,
        Err(e) => {
            let msg = format!("gui init failed: {e}");
            core::log_line(&msg);
            #[cfg(windows)]
            crate::win_error_box("Faygo Connect — Ошибка запуска", &msg);
            eprintln!("gui: {e}");
            1
        }
    }
}
