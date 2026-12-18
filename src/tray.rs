//! tray — live StatusNotifierItem + D-Bus Menu driven by ConnState.
//! Hosted inside `faygo daemon` (or standalone via `faygo tray` over D-Bus).

#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::process::Command;
use std::sync::mpsc::Sender;
#[cfg(unix)]
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use zbus::blocking::{Connection, MessageIterator};
#[cfg(unix)]
use zbus::interface;
#[cfg(unix)]
use zbus::zvariant::{ObjectPath, Value};

use crate::core::{ConnState, KsAvail, KsStatus};
#[cfg(unix)]
use crate::core;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayVisual {
    Off,
    Busy,
    On,
    Degraded,
}

#[derive(Clone)]
pub(crate) struct TraySnapshot {
    pub(crate) visual: TrayVisual,
    pub(crate) tooltip: String,
    pub(crate) connected: bool,
    pub(crate) busy: bool,
    pub(crate) menu_rev: u32,
}

impl Default for TraySnapshot {
    fn default() -> Self {
        Self {
            visual: TrayVisual::Off,
            tooltip: "Faygo Connect — Отключено".into(),
            connected: false,
            busy: false,
            menu_rev: 1,
        }
    }
}

impl TraySnapshot {
    pub(crate) fn from_conn(st: &ConnState, ks: &KsStatus, prev_rev: u32) -> Self {
        let (mut visual, mut tooltip, connected, busy) = match st {
            ConnState::Disconnected { last_error: Some(e) } => (
                TrayVisual::Off,
                format!("Faygo Connect — Отключено ({e})"),
                false,
                false,
            ),
            ConnState::Disconnected { last_error: None } => (
                TrayVisual::Off,
                "Faygo Connect — Отключено".into(),
                false,
                false,
            ),
            ConnState::Connecting { gate_name, step, .. } => (
                TrayVisual::Busy,
                format!("Faygo Connect — Подключение ({gate_name}: {step})"),
                false,
                true,
            ),
            ConnState::Connected {
                gate_name,
                exit_ip,
                latency_ms,
                ..
            } => {
                let mut parts = vec![gate_name.clone()];
                if let Some(ip) = exit_ip {
                    parts.push(ip.clone());
                }
                if let Some(ms) = latency_ms {
                    parts.push(format!("{ms} ms"));
                }
                (
                    TrayVisual::On,
                    format!("Faygo Connect — {}", parts.join(" · ")),
                    true,
                    false,
                )
            }
            ConnState::Degraded {
                gate_name, reason, ..
            } => (
                TrayVisual::Degraded,
                format!("Faygo Connect — Проблема ({gate_name}: {reason})"),
                true,
                false,
            ),
            ConnState::Reconnecting {
                gate_name,
                attempt,
                retry_in_s,
                ..
            } => (
                TrayVisual::Busy,
                format!("Faygo Connect — Переподключение #{attempt} через {retry_in_s}s ({gate_name})"),
                false,
                true,
            ),
            ConnState::Disconnecting => (
                TrayVisual::Busy,
                "Faygo Connect — Отключение...".into(),
                false,
                true,
            ),
        };
        let ks_tag = match ks {
            KsStatus::Armed => Some("KS: armed"),
            KsStatus::Blocking { .. } => {
                visual = TrayVisual::Degraded;
                Some("KS: blocking")
            }
            KsStatus::Error { .. } => {
                visual = TrayVisual::Degraded;
                Some("KS: error")
            }
            KsStatus::Standby => Some("KS: standby"),
            KsStatus::Unavailable { .. } => Some("KS: not installed"),
            KsStatus::Orphaned => {
                visual = TrayVisual::Degraded;
                Some("KS: orphaned")
            }
            KsStatus::Disabled { .. } => None,
        };
        if let Some(tag) = ks_tag {
            tooltip.push_str(" · ");
            tooltip.push_str(tag);
        }
        Self {
            visual,
            tooltip,
            connected,
            busy,
            menu_rev: prev_rev.saturating_add(1),
        }
    }
}

pub(crate) enum TrayAction {
    Show,
    Connect,
    Disconnect,
    Quit,
}

#[cfg(unix)]
mod unix_tray {
    use super::*;

    #[derive(Clone)]
    pub(crate) struct TrayHandle {
    conn: Connection,
    snap: Arc<Mutex<TraySnapshot>>,
}

impl TrayHandle {
    pub(crate) fn update(&self, st: &ConnState, ks: &KsStatus) {
        let changed = {
            let mut g = self.snap.lock().unwrap_or_else(|e| e.into_inner());
            let next = TraySnapshot::from_conn(st, ks, g.menu_rev);
            let same = g.visual == next.visual
                && g.tooltip == next.tooltip
                && g.connected == next.connected
                && g.busy == next.busy;
            if same {
                return;
            }
            *g = next;
            g.menu_rev
        };
        if let Ok(iface) = self
            .conn
            .object_server()
            .interface::<_, Sni>("/StatusNotifierItem")
        {
            let ctxt = iface.signal_context();
            let _ = zbus::block_on(Sni::new_icon(ctxt));
            let _ = zbus::block_on(Sni::new_tool_tip(ctxt));
            let _ = zbus::block_on(Sni::new_status(ctxt));
        }
        if let Ok(menu_ref) = self.conn.object_server().interface::<_, MenuBar>("/MenuBar") {
            let ctxt = menu_ref.signal_context();
            let _ = zbus::block_on(MenuBar::layout_updated(ctxt, changed, 0));
        }
    }
}

fn icon_dir() -> &'static str {
    static DIR: OnceLock<String> = OnceLock::new();
    DIR.get_or_init(|| {
        core::data_dir()
            .join("tray")
            .to_string_lossy()
            .into_owned()
    })
}

fn render_cube_pixmap(outer: (u8, u8, u8), inner: (u8, u8, u8)) -> Vec<u8> {
    const N: usize = 32;
    let mut buf = Vec::with_capacity(N * N * 4);
    for y in 0..N {
        for x in 0..N {
            let dx = (x as f32 - 15.5).abs();
            let dy = (y as f32 - 15.5).abs();
            let in_outer = dx <= 13.0 && dy <= 13.0 && (dx + dy <= 21.0);
            let in_inner = dx <= 5.5 && dy <= 5.5;
            let (a, r, g, b) = if in_inner {
                (255u8, inner.0, inner.1, inner.2)
            } else if in_outer {
                (255u8, outer.0, outer.1, outer.2)
            } else {
                (0u8, 0u8, 0u8, 0u8)
            };
            buf.extend_from_slice(&[a, r, g, b]);
        }
    }
    buf
}

fn pixmap_for(v: TrayVisual) -> Vec<(i32, i32, Vec<u8>)> {
    static OFF: OnceLock<Vec<u8>> = OnceLock::new();
    static BUSY: OnceLock<Vec<u8>> = OnceLock::new();
    static ON: OnceLock<Vec<u8>> = OnceLock::new();
    static DEGRADED: OnceLock<Vec<u8>> = OnceLock::new();
    let bytes = match v {
        TrayVisual::Off => OFF.get_or_init(|| render_cube_pixmap((72, 74, 92), (140, 145, 175))),
        TrayVisual::Busy => BUSY.get_or_init(|| render_cube_pixmap((215, 150, 45), (255, 215, 120))),
        TrayVisual::On => ON.get_or_init(|| render_cube_pixmap((151, 71, 255), (210, 170, 255))),
        TrayVisual::Degraded => DEGRADED.get_or_init(|| render_cube_pixmap((225, 85, 70), (255, 185, 170))),
    };
    vec![(32, 32, bytes.clone())]
}

fn current_uid() -> String {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(1))
                .map(str::to_string)
        })
        .unwrap_or_else(|| "1000".into())
}

pub(crate) fn show_or_spawn_gui(conn: &Connection) {
    let raised = conn
        .call_method(
            Some("org.faygo.Gui1"),
            "/org/faygo/Gui1",
            Some("org.faygo.Gui1"),
            "Raise",
            &(),
        )
        .is_ok();
    if raised {
        return;
    }

    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = Command::new(exe);
    cmd.arg("gui");

    if std::env::var_os("WAYLAND_DISPLAY").is_none() && std::env::var_os("DISPLAY").is_none() {
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR")
            .unwrap_or_else(|_| format!("/run/user/{}", current_uid()));
        if let Ok(rd) = std::fs::read_dir(&runtime_dir) {
            for entry in rd.flatten() {
                let name = entry.file_name();
                let s = name.to_string_lossy();
                if s.starts_with("wayland-") && !s.ends_with(".lock") {
                    cmd.env("WAYLAND_DISPLAY", s.as_ref());
                    cmd.env("XDG_RUNTIME_DIR", &runtime_dir);
                    break;
                }
            }
        }
        if std::env::var_os("DISPLAY").is_none() {
            if let Ok(rd) = std::fs::read_dir("/tmp/.X11-unix") {
                if let Some(entry) = rd.flatten().next() {
                    let s = entry.file_name().to_string_lossy().into_owned();
                    if let Some(num) = s.strip_prefix('X') {
                        cmd.env("DISPLAY", format!(":{num}"));
                    }
                }
            }
        }
    }

    if let Ok(mut child) = cmd.spawn() {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

struct Sni {
    snap: Arc<Mutex<TraySnapshot>>,
    tx: Sender<TrayAction>,
}

#[interface(name = "org.kde.StatusNotifierItem")]
impl Sni {
    #[zbus(property)]
    fn category(&self) -> &str { "ApplicationStatus" }
    #[zbus(property)]
    fn id(&self) -> &str { "faygo" }
    #[zbus(property)]
    fn title(&self) -> &str { "Faygo Connect" }
    #[zbus(property)]
    fn status(&self) -> &str {
        let g = self.snap.lock().unwrap_or_else(|e| e.into_inner());
        match g.visual {
            TrayVisual::Off => "Passive",
            _ => "Active",
        }
    }
    #[zbus(property)]
    fn icon_name(&self) -> &str { "" }
    #[zbus(property)]
    fn icon_theme_path(&self) -> &str { icon_dir() }
    #[zbus(property)]
    fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
        let v = self.snap.lock().unwrap_or_else(|e| e.into_inner()).visual;
        pixmap_for(v)
    }
    #[zbus(property)]
    fn item_is_menu(&self) -> bool { false }
    #[zbus(property)]
    fn tool_tip(&self) -> (String, Vec<(i32, i32, Vec<u8>)>, String, String) {
        let tip = self.snap.lock().unwrap_or_else(|e| e.into_inner()).tooltip.clone();
        ("faygo".into(), vec![], tip, String::new())
    }
    #[zbus(property)]
    fn menu(&self) -> ObjectPath<'static> {
        ObjectPath::from_static_str_unchecked("/MenuBar")
    }

    #[zbus(signal)]
    async fn new_icon(ctxt: &zbus::SignalContext<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_tool_tip(ctxt: &zbus::SignalContext<'_>) -> zbus::Result<()>;
    #[zbus(signal)]
    async fn new_status(ctxt: &zbus::SignalContext<'_>) -> zbus::Result<()>;

    fn activate(&self, _x: i32, _y: i32) {
        let _ = self.tx.send(TrayAction::Show);
    }
    fn context_menu(&self, _x: i32, _y: i32) {}
    fn scroll(&self, _delta: i32, _dir: &str) {}
    fn secondary_activate(&self, _x: i32, _y: i32) {}
}

struct MenuBar {
    snap: Arc<Mutex<TraySnapshot>>,
    tx: Sender<TrayAction>,
}

#[interface(name = "com.canonical.dbusmenu")]
impl MenuBar {
    #[zbus(property)]
    fn status(&self) -> &str { "normal" }
    #[zbus(property)]
    fn text_direction(&self) -> &str { "ltr" }
    #[zbus(property)]
    fn icon_theme_path(&self) -> &str { icon_dir() }
    #[zbus(property)]
    fn version(&self) -> u32 { 4 }

    #[zbus(signal)]
    async fn layout_updated(ctxt: &zbus::SignalContext<'_>, revision: u32, parent: i32) -> zbus::Result<()>;

    fn get_layout(&self, _parent: i32, _depth: i32, _props: Vec<String>)
        -> zbus::fdo::Result<(u32, (i32, HashMap<String, Value<'static>>, Vec<Value<'static>>))>
    {
        type Props = HashMap<String, Value<'static>>;
        type Item = (i32, Props, Vec<Value<'static>>);
        let g = self.snap.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let item = |id: i32, label: &str, enabled: bool| -> Item {
            let mut d: Props = HashMap::new();
            d.insert("type".into(), Value::new("standard".to_string()));
            d.insert("label".into(), Value::new(label.to_string()));
            d.insert("enabled".into(), Value::new(enabled));
            d.insert("visible".into(), Value::new(true));
            (id, d, vec![])
        };
        let sep = |id: i32| -> Item {
            let mut d: Props = HashMap::new();
            d.insert("type".into(), Value::new("separator".to_string()));
            d.insert("visible".into(), Value::new(true));
            (id, d, vec![])
        };
        let mut root_props: Props = HashMap::new();
        root_props.insert("type".into(), Value::new("menu".to_string()));
        root_props.insert("children-display".into(), Value::new("submenu".to_string()));
        let can_connect = !g.connected && !g.busy;
        let can_disconnect = g.connected && !g.busy;
        let root = (0i32, root_props, vec![
            Value::new(item(1, "Показать", true)),
            Value::new(sep(2)),
            Value::new(item(3, "Подключить", can_connect)),
            Value::new(item(4, "Отключить", can_disconnect)),
            Value::new(sep(5)),
            Value::new(item(6, "Выйти", true)),
        ]);
        Ok((g.menu_rev, root))
    }

    fn get_property(&self, _id: i32, _name: &str) -> zbus::fdo::Result<Value<'static>> {
        Ok(Value::new("standard".to_string()))
    }
    fn get_group_properties(&self, _ids: Vec<i32>, _props: Vec<String>)
        -> zbus::fdo::Result<Vec<(i32, HashMap<String, Value<'static>>)>>
    {
        Ok(vec![])
    }
    fn event(&self, id: i32, event: &str, _data: Value<'_>, _ts: u32) {
        if event != "clicked" {
            return;
        }
        let act = match id {
            1 => TrayAction::Show,
            3 => TrayAction::Connect,
            4 => TrayAction::Disconnect,
            6 => TrayAction::Quit,
            _ => return,
        };
        let _ = self.tx.send(act);
    }
    fn about_to_show(&self, _id: i32) -> bool { false }
}

fn register_sni(conn: &Connection, service_name: &str) -> bool {
    conn.call_method(
        Some("org.kde.StatusNotifierWatcher"),
        "/StatusNotifierWatcher",
        Some("org.kde.StatusNotifierWatcher"),
        "RegisterStatusNotifierItem",
        &(service_name,),
    )
    .is_ok()
}

pub(crate) fn start_sni(tx: Sender<TrayAction>) -> Result<TrayHandle, String> {
    let conn = Connection::session().map_err(|e| format!("session bus: {e}"))?;
    let snap = Arc::new(Mutex::new(TraySnapshot::default()));
    conn.object_server()
        .at(
            "/StatusNotifierItem",
            Sni {
                snap: snap.clone(),
                tx: tx.clone(),
            },
        )
        .map_err(|e| format!("SNI object: {e}"))?;
    conn.object_server()
        .at(
            "/MenuBar",
            MenuBar {
                snap: snap.clone(),
                tx,
            },
        )
        .map_err(|e| format!("MenuBar object: {e}"))?;

    let service_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    conn.request_name(service_name.as_str())
        .map_err(|e| format!("request SNI name: {e}"))?;
    let _ = register_sni(&conn, &service_name);

    // Watch NameOwnerChanged for StatusNotifierWatcher so panel restarts re-register.
    let watch_conn = conn.clone();
    let watch_name = service_name.clone();
    std::thread::spawn(move || {
        let rule = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.DBus")
            .and_then(|b| b.member("NameOwnerChanged"))
            .and_then(|b| b.arg(0, "org.kde.StatusNotifierWatcher"))
            .map(|b| b.build());
        if let Ok(rule) = rule {
            if let Ok(iter) = MessageIterator::for_match_rule(rule, &watch_conn, Some(16)) {
                for msg in iter.flatten() {
                    if let Ok((_name, _old, new_owner)) = msg.body().deserialize::<(String, String, String)>() {
                        if !new_owner.is_empty() {
                            std::thread::sleep(Duration::from_millis(250));
                            let _ = register_sni(&watch_conn, &watch_name);
                        }
                    }
                }
            }
        }
    });

    Ok(TrayHandle { conn, snap })
}

/// Standalone `faygo tray` fallback: attaches to `org.faygo.Connect1` over D-Bus.
pub(crate) fn run() -> i32 {
    let (tx, rx) = std::sync::mpsc::channel::<TrayAction>();
    let handle = match start_sni(tx) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("tray: {e}");
            return 1;
        }
    };
    let conn = match Connection::session() {
        Ok(c) => c,
        Err(_) => return 1,
    };

    // Sync state from daemon every 2s when running standalone.
    let poll_conn = conn.clone();
    let poll_handle = handle.clone();
    std::thread::spawn(move || loop {
        if let Some(st) = crate::daemon::client_get_state(&poll_conn) {
            let ks = crate::daemon::client_get_kill_switch(&poll_conn)
                .unwrap_or(KsStatus::Disabled { avail: KsAvail::NotInstalled });
            poll_handle.update(&st, &ks);
        }
        std::thread::sleep(Duration::from_secs(2));
    });

    while let Ok(act) = rx.recv() {
        match act {
            TrayAction::Show => show_or_spawn_gui(&conn),
            TrayAction::Connect => {
                let gate = core::Settings::load().last_gate.unwrap_or(2);
                let _ = crate::daemon::client_connect(&conn, gate, true);
            }
            TrayAction::Disconnect => {
                let _ = crate::daemon::client_disconnect(&conn);
            }
            TrayAction::Quit => {
                let _ = crate::daemon::client_disconnect(&conn);
                std::process::exit(0);
            }
        }
    }
    0
}
}

#[cfg(unix)]
pub(crate) use unix_tray::*;

#[cfg(windows)]
mod win_tray {
    use super::*;
    use std::process::Command;
    use std::sync::mpsc::{channel, Sender};
    use std::time::Duration;
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{Icon, MouseButton, TrayIconBuilder, TrayIconEvent};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE,
    };

    #[derive(Clone)]
    pub(crate) struct TrayHandle {
        tx: Sender<TraySnapshot>,
    }

    impl TrayHandle {
        pub(crate) fn update(&self, st: &ConnState, ks: &KsStatus) {
            let snap = TraySnapshot::from_conn(st, ks, 0);
            let _ = self.tx.send(snap);
        }
    }

    fn make_icon(visual: TrayVisual) -> Result<Icon, String> {
        let size = 32usize;
        let mut rgba = vec![0u8; size * size * 4];
        let (r, g, b) = match visual {
            TrayVisual::Off => (110u8, 108u8, 130u8),
            TrayVisual::Busy => (174u8, 115u8, 255u8),
            TrayVisual::On => (151u8, 71u8, 255u8),
            TrayVisual::Degraded => (235u8, 170u8, 60u8),
        };
        for y in 0..size {
            for x in 0..size {
                let dx = (x as f32) - 15.5;
                let dy = (y as f32) - 15.5;
                let dist = (dx * dx + dy * dy).sqrt();
                let idx = (y * size + x) * 4;
                if dist <= 13.5 {
                    rgba[idx] = r;
                    rgba[idx + 1] = g;
                    rgba[idx + 2] = b;
                    rgba[idx + 3] = 255;
                }
            }
        }
        Icon::from_rgba(rgba, size as u32, size as u32).map_err(|e| e.to_string())
    }

    pub(crate) fn start_win_tray(action_tx: Sender<TrayAction>) -> Result<TrayHandle, String> {
        let (snap_tx, snap_rx) = channel::<TraySnapshot>();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();

        std::thread::spawn(move || {
            let menu = Menu::new();
            let item_show = MenuItem::new("Показать Faygo", true, None);
            let item_conn = MenuItem::new("Подключить", true, None);
            let item_disc = MenuItem::new("Отключить", true, None);
            let item_quit = MenuItem::new("Выход", true, None);
            let _ = menu.append(&item_show);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_conn);
            let _ = menu.append(&item_disc);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_quit);

            let icon = match make_icon(TrayVisual::Off) {
                Ok(i) => i,
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                    return;
                }
            };
            let tray = match TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip("Faygo Connect — Отключено")
                .with_icon(icon)
                .build()
            {
                Ok(t) => t,
                Err(e) => {
                    let _ = ready_tx.send(Err(e.to_string()));
                    return;
                }
            };
            let _ = ready_tx.send(Ok(()));

            let show_id = item_show.id().clone();
            let conn_id = item_conn.id().clone();
            let disc_id = item_disc.id().clone();
            let quit_id = item_quit.id().clone();
            let mut last_visual = TrayVisual::Off;

            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                loop {
                    while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                        TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
                        if matches!(
                            ev,
                            TrayIconEvent::Click {
                                button: MouseButton::Left,
                                ..
                            } | TrayIconEvent::DoubleClick {
                                button: MouseButton::Left,
                                ..
                            }
                        ) {
                            let _ = action_tx.send(TrayAction::Show);
                        }
                    }
                    while let Ok(ev) = MenuEvent::receiver().try_recv() {
                        if ev.id == show_id {
                            let _ = action_tx.send(TrayAction::Show);
                        } else if ev.id == conn_id {
                            let _ = action_tx.send(TrayAction::Connect);
                        } else if ev.id == disc_id {
                            let _ = action_tx.send(TrayAction::Disconnect);
                        } else if ev.id == quit_id {
                            let _ = action_tx.send(TrayAction::Quit);
                            return;
                        }
                    }
                    while let Ok(snap) = snap_rx.try_recv() {
                        let _ = tray.set_tooltip(Some(&snap.tooltip));
                        if snap.visual != last_visual {
                            last_visual = snap.visual;
                            if let Ok(ic) = make_icon(snap.visual) {
                                let _ = tray.set_icon(Some(ic));
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
            }
        });

        ready_rx
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| "tray init timeout".to_string())??;
        Ok(TrayHandle { tx: snap_tx })
    }

    pub(crate) fn show_or_spawn_gui() {
        if let Ok(exe) = std::env::current_exe() {
            let _ = Command::new(exe).arg("gui").spawn();
        }
    }

    pub(crate) fn run() -> i32 {
        0
    }
}

#[cfg(windows)]
pub(crate) use win_tray::*;
