//! daemon — single-owner VPN supervisor (`org.faygo.Connect1` D-Bus service)
//! + in-process live StatusNotifierItem tray.

use std::fs;
use std::net::IpAddr;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use serde_json::json;
#[cfg(unix)]
use zbus::blocking::{Connection, MessageIterator};
#[cfg(unix)]
use zbus::interface;

use crate::core::{
    self, ConnState, DesiredState, Engine, KsAvail, KsPins, KsPlan, KsStatus, RuntimeState,
    Settings,
};
use crate::tray::{self, TrayAction, TrayHandle};

#[cfg(unix)]
pub(crate) type IpcConn = Connection;
#[cfg(windows)]
pub(crate) type IpcConn = ();

pub(crate) fn ipc_connect() -> Result<IpcConn, String> {
    #[cfg(unix)]
    {
        Connection::session().map_err(|e| e.to_string())
    }
    #[cfg(windows)]
    {
        Ok(())
    }
}

pub(crate) const BUS_NAME: &str = "org.faygo.Connect1";
pub(crate) const OBJ_PATH: &str = "/org/faygo/Connect1";
pub(crate) const IFACE_NAME: &str = "org.faygo.Connect1";

static SHUTDOWN: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn on_signal(_sig: i32) {
    SHUTDOWN.store(true, Ordering::Relaxed);
}

#[cfg(unix)]
extern "C" {
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}

fn install_signal_handlers() {
    #[cfg(unix)]
    unsafe {
        signal(15, on_signal); // SIGTERM
        signal(2, on_signal);  // SIGINT
    }
}

fn kill_pid(pid: u32, force: bool) {
    #[cfg(unix)]
    {
        let sig = if force { "-KILL" } else { "-TERM" };
        let _ = Command::new("kill")
            .args([sig, &pid.to_string()])
            .status();
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = force;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(0x0800_0000)
            .status();
    }
}

enum SupMsg {
    Connect {
        gate_id: i64,
        tun: bool,
        reply: Option<Sender<Result<(), String>>>,
    },
    Disconnect {
        reply: Option<Sender<Result<(), String>>>,
    },
    Reconnect {
        reply: Option<Sender<Result<(), String>>>,
    },
    SetKillSwitch {
        enabled: bool,
    },
    RecheckKillSwitch,
    SetAlwaysOn {
        enabled: bool,
    },
    KsPrepare {
        gen_id: u64,
        vpn_ips: Vec<IpAddr>,
        reply: Sender<Result<(), String>>,
    },
    KsRefresh,
    Step {
        gen_id: u64,
        step: String,
    },
    ConnectDone {
        gen_id: u64,
        gate_id: i64,
        gate_name: String,
        res: Result<StartedEngine, String>,
    },
    EngineExited {
        gen_id: u64,
        detail: String,
    },
    ProbeResult {
        gen_id: u64,
        delay: Result<u32, String>,
        traffic: Option<(u64, u64)>,
        exit_ip: Option<String>,
    },
    ProbeNow,
    SandboxDone {
        ok: bool,
        auth_rejected: bool,
    },
    Quit,
}

struct StartedEngine {
    pid: u32,
    start_ticks: u64,
    tun: bool,
    mixed_port: u16,
    clash_port: u16,
    proxy_tag: String,
    entry_ip: Option<String>,
    exit_ip: Option<String>,
    latency_ms: Option<u32>,
    routing: String,
    profile_name: String,
    exited_rx: Receiver<()>,
    child_reaper: Option<std::thread::JoinHandle<()>>,
}

struct ActiveEngine {
    gen_id: u64,
    pid: u32,
    tun: bool,
    mixed_port: u16,
    clash_port: u16,
    proxy_tag: String,
    since: u64,
    entry_ip: Option<String>,
    exit_ip: Option<String>,
    latency_ms: Option<u32>,
    rx_bytes: u64,
    tx_bytes: u64,
    routing: String,
    fail_streak: u32,
    probe_window: u8,
    probe_samples: u8,
    degraded_since: Option<Instant>,
    exited_rx: Receiver<()>,
    _reaper: Option<std::thread::JoinHandle<()>>,
}

impl ActiveEngine {
    fn record_probe(&mut self, ok: bool) -> u32 {
        let bit = if ok { 0 } else { 1 };
        self.probe_window = ((self.probe_window << 1) | bit) & 0b0011_1111;
        self.probe_samples = self.probe_samples.saturating_add(1).min(6);
        self.probe_window.count_ones()
    }

    fn stop(&mut self) {
        #[cfg(windows)]
        if !self.tun {
            core::win_set_system_proxy(None);
        }
        kill_pid(self.pid, false);
        if self.exited_rx.recv_timeout(Duration::from_secs(3)).is_err() {
            kill_pid(self.pid, true);
            let _ = self.exited_rx.recv_timeout(Duration::from_secs(1));
        }
    }
}

struct KillSwitch {
    enabled: bool,
    avail: KsAvail,
    applied: Option<KsPlan>,
    vpn_ips: Vec<IpAddr>,
    error: Option<String>,
    blocking_since: Option<u64>,
    last_verify: Instant,
}

impl KillSwitch {
    fn load() -> Self {
        Self {
            enabled: Settings::load().kill_switch,
            avail: core::ks_availability(),
            applied: None,
            vpn_ips: Vec::new(),
            error: None,
            blocking_since: None,
            last_verify: Instant::now(),
        }
    }

    fn should_arm(&self, d: &DesiredState) -> bool {
        self.enabled && self.avail == KsAvail::Ready && matches!(d, DesiredState::On { tun: true, .. })
    }

    fn reconcile(&mut self, d: &DesiredState) {
        if let (true, DesiredState::On { gate_id, .. }) = (self.should_arm(d), d) {
            let plan = core::ks_plan(*gate_id, &self.vpn_ips, &Settings::load());
            if self.applied.as_ref() != Some(&plan) {
                match core::ks_apply(&plan) {
                    Ok(()) => {
                        core::log_line("kill_switch armed");
                        self.applied = Some(plan);
                        self.error = None;
                    }
                    Err(e) => {
                        core::log_line(&e);
                        self.error = Some(e);
                    }
                }
            }
        } else if self.applied.is_some() || core::ks_marker_present() {
            self.disarm();
        }
    }

    fn disarm(&mut self) {
        if self.avail != KsAvail::Ready && !core::ks_marker_present() {
            return;
        }
        match core::ks_disable() {
            Ok(()) => {
                core::log_line("kill_switch off");
                self.applied = None;
                self.error = None;
                self.blocking_since = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    fn verify(&mut self, d: &DesiredState) {
        self.last_verify = Instant::now();
        if self.applied.is_some() && core::ks_is_armed() == Ok(false) {
            core::log_line("kill_switch table removed externally — re-applying");
            self.applied = None;
        }
        self.reconcile(d);
    }

    fn track(&mut self, st: &ConnState) {
        let up = matches!(st, ConnState::Connected { .. } | ConnState::Degraded { .. });
        if self.applied.is_some() && !up {
            self.blocking_since.get_or_insert_with(core::unix_now);
        } else {
            self.blocking_since = None;
        }
    }

    fn status(&self) -> KsStatus {
        if !self.enabled {
            return KsStatus::Disabled { avail: self.avail };
        }
        if self.avail != KsAvail::Ready {
            return KsStatus::Unavailable { avail: self.avail };
        }
        if let Some(m) = &self.error {
            return KsStatus::Error { message: m.clone() };
        }
        match (self.applied.is_some(), self.blocking_since) {
            (false, _) => KsStatus::Standby,
            (true, None) => KsStatus::Armed,
            (true, Some(since)) => KsStatus::Blocking { since },
        }
    }
}

#[cfg(unix)]
struct ConnectService {
    state_json: String,
    ks_json: String,
    tx: Sender<SupMsg>,
}

#[cfg(unix)]
impl ConnectService {
    fn fire(&self, msg: SupMsg) -> (bool, String) {
        if self.tx.send(msg).is_err() {
            (false, "daemon shutting down".into())
        } else {
            (true, String::new())
        }
    }
}

#[cfg(unix)]
#[interface(name = "org.faygo.Connect1")]
impl ConnectService {
    #[zbus(property)]
    fn state_json(&self) -> &str {
        &self.state_json
    }

    #[zbus(property)]
    fn kill_switch_json(&self) -> &str {
        &self.ks_json
    }

    fn get_state(&self) -> String {
        self.state_json.clone()
    }

    fn get_kill_switch(&self) -> String {
        self.ks_json.clone()
    }

    fn connect(&self, gate_id: i64, tun: bool) -> (bool, String) {
        self.fire(SupMsg::Connect { gate_id, tun, reply: None })
    }

    fn disconnect(&self) -> (bool, String) {
        self.fire(SupMsg::Disconnect { reply: None })
    }

    fn reconnect(&self) -> (bool, String) {
        self.fire(SupMsg::Reconnect { reply: None })
    }

    fn set_kill_switch(&self, enabled: bool) -> (bool, String) {
        if enabled {
            let avail = core::ks_availability();
            if avail != KsAvail::Ready {
                return (
                    false,
                    format!("kill switch helper {avail:?}; run `faygo kill-switch install`"),
                );
            }
        }
        if let Err(e) = Settings::save_key("kill_switch", json!(enabled)) {
            return (false, e);
        }
        self.fire(SupMsg::SetKillSwitch { enabled })
    }

    fn recheck_kill_switch(&self) -> (bool, String) {
        self.fire(SupMsg::RecheckKillSwitch)
    }

    fn set_always_on(&self, enabled: bool) -> (bool, String) {
        if let Err(e) = Settings::save_key("always_on", json!(enabled)) {
            return (false, e);
        }
        self.fire(SupMsg::SetAlwaysOn { enabled })
    }

    fn quit(&self) -> bool {
        let _ = self.tx.send(SupMsg::Quit);
        true
    }
}

#[cfg(unix)]
struct Publisher {
    conn: Connection,
    tray: Option<TrayHandle>,
    last_json: String,
    last_ks: String,
}

#[cfg(unix)]
impl Publisher {
    fn publish(&mut self, st: &ConnState, ks: &KsStatus) {
        if let Some(t) = &self.tray {
            t.update(st, ks);
        }
        let state_str = serde_json::to_string(st).unwrap_or_default();
        let ks_str = serde_json::to_string(ks).unwrap_or_default();
        let state_changed = state_str != self.last_json;
        let ks_changed = ks_str != self.last_ks;
        if !state_changed && !ks_changed {
            return;
        }
        if let Ok(iface_ref) = self
            .conn
            .object_server()
            .interface::<_, ConnectService>(OBJ_PATH)
        {
            let mut iface = iface_ref.get_mut();
            if state_changed {
                self.last_json = state_str.clone();
                iface.state_json = state_str;
                let _ = zbus::block_on(iface.state_json_changed(iface_ref.signal_context()));
            }
            if ks_changed {
                self.last_ks = ks_str.clone();
                iface.ks_json = ks_str;
                let _ = zbus::block_on(iface.kill_switch_json_changed(iface_ref.signal_context()));
            }
        }
    }
}

#[cfg(windows)]
struct Publisher {
    shared: std::sync::Arc<std::sync::Mutex<(String, String)>>,
    tray: Option<TrayHandle>,
    last_json: String,
    last_ks: String,
}

#[cfg(windows)]
impl Publisher {
    fn publish(&mut self, st: &ConnState, ks: &KsStatus) {
        if let Some(t) = &self.tray {
            t.update(st, ks);
        }
        let state_str = serde_json::to_string(st).unwrap_or_default();
        let ks_str = serde_json::to_string(ks).unwrap_or_default();
        if state_str == self.last_json && ks_str == self.last_ks {
            return;
        }
        self.last_json = state_str.clone();
        self.last_ks = ks_str.clone();
        if let Ok(mut g) = self.shared.lock() {
            *g = (state_str, ks_str);
        }
    }
}

fn spawn_connect_worker(
    sup_tx: Sender<SupMsg>,
    gen_id: u64,
    gate_id: i64,
    tun: bool,
) {
    std::thread::spawn(move || {
        let send_step = |step: &str| {
            let _ = sup_tx.send(SupMsg::Step {
                gen_id,
                step: step.to_string(),
            });
        };

        core::KsPins::refresh_api();
        send_step("загрузка конфига...");
        let resp = match core::api_json("GET", &format!("/public/connection/connect?gate_id={gate_id}")) {
            Ok(v) => v,
            Err(e) => {
                let _ = sup_tx.send(SupMsg::ConnectDone {
                    gen_id,
                    gate_id,
                    gate_name: core::resolve_gate_name(gate_id, None),
                    res: Err(e),
                });
                return;
            }
        };

        let gate_name = core::resolve_gate_name(gate_id, resp["gate_name"].as_str());
        let backend_cfg = &resp["configuration"];
        let settings = Settings::load();
        let routing = settings.routing_mode().to_string();
        let entry_ip = core::extract_entry_ip(backend_cfg);

        send_step("подготовка правил...");
        let mixed_port = core::pick_free_port(Some(core::DEFAULT_MIXED_PORT));
        let clash_port = core::pick_free_port(None);
        let merged = match core::merge_config(backend_cfg, tun, &settings, mixed_port, clash_port) {
            Ok(c) => c,
            Err(e) => {
                let _ = sup_tx.send(SupMsg::ConnectDone {
                    gen_id,
                    gate_id,
                    gate_name,
                    res: Err(e),
                });
                return;
            }
        };

        let proxy_tag = core::extract_proxy_tag(&merged);
        let profile_name = format!("gate{gate_id}");
        let profile_path = core::profiles_dir().join(format!("{profile_name}.json"));
        let cfg_bytes = serde_json::to_string_pretty(&merged).unwrap_or_default();
        if let Err(e) = core::write_atomic(&profile_path, cfg_bytes.as_bytes()) {
            let _ = sup_tx.send(SupMsg::ConnectDone {
                gen_id,
                gate_id,
                gate_name,
                res: Err(e),
            });
            return;
        }

        send_step("kill switch...");
        let vpn_ips: Vec<IpAddr> = core::extract_proxy_servers(backend_cfg)
            .iter()
            .flat_map(|s| core::resolve_ips(s))
            .collect();
        KsPins::record_gate(gate_id, &vpn_ips);
        let (ktx, krx) = channel();
        let _ = sup_tx.send(SupMsg::KsPrepare {
            gen_id,
            vpn_ips,
            reply: ktx,
        });
        if let Ok(Err(e)) = krx.recv_timeout(Duration::from_secs(10)) {
            core::log_line(&format!("kill switch prepare failed (continuing): {e}"));
        }

        send_step("запуск sing-box...");
        let engine = match Engine::start(&profile_path, tun, mixed_port, clash_port) {
            Ok(e) => e,
            Err(e) => {
                let _ = sup_tx.send(SupMsg::ConnectDone {
                    gen_id,
                    gate_id,
                    gate_name,
                    res: Err(e),
                });
                return;
            }
        };

        send_step("проверка туннеля...");
        let latency_ms = core::probe_delay(clash_port, &proxy_tag).ok();
        let exit_ip = core::fetch_exit_ip(mixed_port);

        let pid = engine.pid;
        let start_ticks = engine.start_ticks;
        let mut child = engine.child;
        let (exit_tx, exit_rx) = channel();
        let sup_tx_exit = sup_tx.clone();
        let reaper = std::thread::spawn(move || {
            let detail = match child.wait() {
                Ok(s) => format!("sing-box exited ({s})"),
                Err(e) => format!("sing-box wait error: {e}"),
            };
            let _ = exit_tx.send(());
            let _ = sup_tx_exit.send(SupMsg::EngineExited { gen_id, detail });
        });

        let _ = sup_tx.send(SupMsg::ConnectDone {
            gen_id,
            gate_id,
            gate_name,
            res: Ok(StartedEngine {
                pid,
                start_ticks,
                tun,
                mixed_port,
                clash_port,
                proxy_tag,
                entry_ip,
                exit_ip,
                latency_ms,
                routing,
                profile_name,
                exited_rx: exit_rx,
                child_reaper: Some(reaper),
            }),
        });
    });
}

fn spawn_probe_worker(
    sup_tx: Sender<SupMsg>,
    gen_id: u64,
    clash_port: u16,
    mixed_port: u16,
    proxy_tag: String,
    need_exit_ip: bool,
) {
    std::thread::spawn(move || {
        let delay = core::probe_delay(clash_port, &proxy_tag);
        let traffic = core::fetch_traffic(clash_port);
        let exit_ip = if need_exit_ip {
            core::fetch_exit_ip(mixed_port)
        } else {
            None
        };
        let _ = sup_tx.send(SupMsg::ProbeResult {
            gen_id,
            delay,
            traffic,
            exit_ip,
        });
    });
}

#[cfg(unix)]
fn spawn_system_watcher(sup_tx: Sender<SupMsg>) {
    std::thread::spawn(move || {
        let Ok(sys) = Connection::system() else { return };
        if let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.login1.Manager")
            .and_then(|b| b.member("PrepareForSleep"))
            .map(|b| b.build())
        {
            let tx = sup_tx.clone();
            let c = sys.clone();
            std::thread::spawn(move || {
                if let Ok(iter) = MessageIterator::for_match_rule(rule, &c, Some(8)) {
                    for msg in iter.flatten() {
                        if let Ok(sleeping) = msg.body().deserialize::<bool>() {
                            if !sleeping {
                                std::thread::sleep(Duration::from_secs(2));
                                let _ = tx.send(SupMsg::ProbeNow);
                            }
                        }
                    }
                }
            });
        }
        if let Ok(rule) = zbus::MatchRule::builder()
            .msg_type(zbus::message::Type::Signal)
            .interface("org.freedesktop.NetworkManager")
            .and_then(|b| b.member("StateChanged"))
            .map(|b| b.build())
        {
            let tx = sup_tx;
            std::thread::spawn(move || {
                if let Ok(iter) = MessageIterator::for_match_rule(rule, &sys, Some(8)) {
                    for msg in iter.flatten() {
                        if let Ok(state) = msg.body().deserialize::<u32>() {
                            let _ = tx.send(SupMsg::KsRefresh);
                            // NM_STATE_CONNECTED_GLOBAL == 70
                            if state == 70 {
                                let _ = tx.send(SupMsg::ProbeNow);
                            }
                        }
                    }
                }
            });
        }
    });
}

fn backoff_secs(attempt: u32) -> u32 {
    match attempt {
        0 | 1 => 1,
        2 => 2,
        3 => 4,
        4 => 8,
        5 => 15,
        6 => 30,
        _ => 60,
    }
}

fn select_failover_from(
    locations: &[core::Location],
    current_gate: i64,
    cooldown_gates: &[i64],
) -> i64 {
    let eligible = |l: &&core::Location| {
        l.id != current_gate && !l.gateways.is_empty() && !cooldown_gates.contains(&l.id)
    };
    if let Some(loc) = locations.iter().find(|l| l.is_best && eligible(l)) {
        return loc.id;
    }
    if let Some(loc) = locations.iter().find(|l| l.id != 1 && eligible(l)) {
        return loc.id;
    }
    if let Some(loc) = locations.iter().find(|l| eligible(l)) {
        return loc.id;
    }
    if let Some(loc) = locations
        .iter()
        .find(|l| l.is_best && l.id != current_gate && !l.gateways.is_empty())
    {
        return loc.id;
    }
    current_gate
}

fn pick_failover_gate(current_gate: i64, recent_failed: &[(i64, Instant)]) -> i64 {
    let cooldown: Vec<i64> = recent_failed
        .iter()
        .filter(|(_, ts)| ts.elapsed() < Duration::from_secs(180))
        .map(|(id, _)| *id)
        .collect();
    let locs = core::load_cached_locations();
    select_failover_from(&locs, current_gate, &cooldown)
}

#[cfg(windows)]
fn spawn_system_watcher(_sup_tx: Sender<SupMsg>) {}

pub(crate) fn run() -> i32 {
    install_signal_handlers();

    let (sup_tx, sup_rx) = channel::<SupMsg>();
    let initial_state = ConnState::default();
    let initial_json = serde_json::to_string(&initial_state).unwrap_or_default();
    let mut ks = KillSwitch::load();
    let initial_ks_json = serde_json::to_string(&ks.status()).unwrap_or_default();

    #[cfg(unix)]
    let conn = {
        let conn = match Connection::session() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("daemon: session D-Bus unavailable: {e}");
                return 1;
            }
        };
        if let Err(e) = conn.object_server().at(
            OBJ_PATH,
            ConnectService {
                state_json: initial_json,
                ks_json: initial_ks_json,
                tx: sup_tx.clone(),
            },
        ) {
            eprintln!("daemon: export D-Bus object failed: {e}");
            return 1;
        }
        if let Err(e) = conn.request_name(BUS_NAME) {
            eprintln!("daemon: already running or name rejected ({BUS_NAME}): {e}");
            return 0;
        }
        let (tray_tx, tray_rx) = channel::<TrayAction>();
        let tray_handle = match tray::start_sni(tray_tx) {
            Ok(h) => Some(h),
            Err(e) => {
                core::log_line(&format!("tray start skipped: {e}"));
                None
            }
        };
        let tray_sup = sup_tx.clone();
        let tray_conn = conn.clone();
        std::thread::spawn(move || {
            while let Ok(act) = tray_rx.recv() {
                match act {
                    TrayAction::Show => tray::show_or_spawn_gui(&tray_conn),
                    TrayAction::Connect => {
                        let s = Settings::load();
                        let gate = s.last_gate.unwrap_or(2);
                        let _ = tray_sup.send(SupMsg::Connect {
                            gate_id: gate,
                            tun: s.use_tun(),
                            reply: None,
                        });
                    }
                    TrayAction::Disconnect => {
                        let _ = tray_sup.send(SupMsg::Disconnect { reply: None });
                    }
                    TrayAction::Quit => {
                        let _ = tray_sup.send(SupMsg::Quit);
                        break;
                    }
                }
            }
        });
        (conn, tray_handle)
    };

    #[cfg(windows)]
    let (shared_state, win_tray_handle) = {
        if daemon_running(&()) {
            eprintln!("daemon: already running");
            return 0;
        }
        let shared = std::sync::Arc::new(std::sync::Mutex::new((initial_json, initial_ks_json)));
        if let Err(e) = win_rpc::start_server(sup_tx.clone(), shared.clone()) {
            eprintln!("daemon: TCP RPC failed: {e}");
            return 1;
        }
        let (tray_tx, tray_rx) = channel::<TrayAction>();
        let tray_handle = match tray::start_win_tray(tray_tx) {
            Ok(h) => Some(h),
            Err(e) => {
                core::log_line(&format!("win tray start skipped: {e}"));
                None
            }
        };
        let tray_sup = sup_tx.clone();
        std::thread::spawn(move || {
            while let Ok(act) = tray_rx.recv() {
                match act {
                    TrayAction::Show => tray::show_or_spawn_gui(),
                    TrayAction::Connect => {
                        let s = Settings::load();
                        let gate = s.last_gate.unwrap_or(2);
                        let _ = tray_sup.send(SupMsg::Connect {
                            gate_id: gate,
                            tun: s.use_tun(),
                            reply: None,
                        });
                    }
                    TrayAction::Disconnect => {
                        let _ = tray_sup.send(SupMsg::Disconnect { reply: None });
                    }
                    TrayAction::Quit => {
                        let _ = tray_sup.send(SupMsg::Quit);
                        break;
                    }
                }
            }
        });
        (shared, tray_handle)
    };

    spawn_system_watcher(sup_tx.clone());

    #[cfg(unix)]
    let mut publisher = Publisher {
        conn: conn.0.clone(),
        tray: conn.1,
        last_json: String::new(),
        last_ks: String::new(),
    };
    #[cfg(windows)]
    let mut publisher = Publisher {
        shared: shared_state,
        tray: win_tray_handle,
        last_json: String::new(),
        last_ks: String::new(),
    };

    let mut active: Option<ActiveEngine> = None;
    let mut desired = DesiredState::load();
    let settings_boot = Settings::load();
    if settings_boot.always_on && matches!(desired, DesiredState::Off) {
        desired = DesiredState::On {
            gate_id: settings_boot.last_gate.unwrap_or(2),
            tun: settings_boot.use_tun(),
        };
        let _ = desired.save();
    }
    let mut state = ConnState::default();
    let mut gen_id: u64 = 1;
    let mut attempt: u32 = 0;
    let mut recovery_count: u32 = 0;
    let mut recent_gate_fails: Vec<(i64, Instant)> = Vec::new();
    let mut retry_at: Option<Instant> = None;
    let mut last_probe = Instant::now();
    let mut probe_in_flight = false;
    let mut connect_in_flight = false;
    let mut sandbox_in_flight = false;
    let mut next_sandbox_at = Instant::now() + Duration::from_secs(15);

    // Clean any stale engine left by a previous daemon crash before evaluating desired state.
    let old_rt = RuntimeState::load();
    if let (Some(_pid), Some(prof)) = (old_rt.pid, old_rt.profile.as_deref()) {
        let prof_path = core::profiles_dir().join(format!("{prof}.json"));
        core::stop_existing_engine(&old_rt, &prof_path);
        RuntimeState::clear();
    }

    // Reconcile Kill Switch BEFORE first connect (crash recovery or pre-tunnel arming).
    ks.reconcile(&desired);
    macro_rules! publish {
        () => {{
            ks.track(&state);
            let k = ks.status();
            publisher.publish(&state, &k);
        }};
    }

    if let DesiredState::On { gate_id, tun } = desired.clone() {
        attempt = 1;
        connect_in_flight = true;
        let gname = core::resolve_gate_name(gate_id, None);
        state = ConnState::Connecting {
            gate_id,
            gate_name: gname,
            step: "запуск...".into(),
            attempt,
        };
        publish!();
        spawn_connect_worker(sup_tx.clone(), gen_id, gate_id, tun);
    } else {
        publish!();
    }
    core::flush_pending_report_async();

    loop {
        if SHUTDOWN.load(Ordering::Relaxed) {
            if let Some(mut eng) = active.take() {
                eng.stop();
            }
            ks.disarm();
            RuntimeState::clear();
            break;
        }

        match sup_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(msg) => match msg {
                SupMsg::Connect { gate_id, tun, reply } => {
                    desired = DesiredState::On { gate_id, tun };
                    let _ = desired.save();
                    let _ = Settings::save_key("last_gate", json!(gate_id));
                    next_sandbox_at = Instant::now() + Duration::from_secs(180);
                    gen_id = gen_id.wrapping_add(1);
                    attempt = 1;
                    recovery_count = 0;
                    recent_gate_fails.clear();
                    retry_at = None;
                    probe_in_flight = false;
                    if let Some(mut eng) = active.take() {
                        eng.stop();
                    }
                    ks.vpn_ips.clear();
                    ks.reconcile(&desired);
                    connect_in_flight = true;
                    state = ConnState::Connecting {
                        gate_id,
                        gate_name: core::resolve_gate_name(gate_id, None),
                        step: "загрузка конфига...".into(),
                        attempt,
                    };
                    publish!();
                    spawn_connect_worker(sup_tx.clone(), gen_id, gate_id, tun);
                    if let Some(r) = reply {
                        let _ = r.send(Ok(()));
                    }
                }
                SupMsg::Disconnect { reply } => {
                    let already_idle = matches!(desired, DesiredState::Off)
                        && active.is_none()
                        && !connect_in_flight
                        && matches!(state, ConnState::Disconnected { .. });
                    if already_idle {
                        if let Some(r) = reply {
                            let _ = r.send(Ok(()));
                        }
                        continue;
                    }
                    desired = DesiredState::Off;
                    let _ = desired.save();
                    gen_id = gen_id.wrapping_add(1);
                    attempt = 0;
                    recovery_count = 0;
                    recent_gate_fails.clear();
                    retry_at = None;
                    connect_in_flight = false;
                    probe_in_flight = false;
                    if let Some(mut eng) = active.take() {
                        state = ConnState::Disconnecting;
                        publish!();
                        eng.stop();
                    }
                    ks.reconcile(&desired);
                    next_sandbox_at = Instant::now() + Duration::from_secs(180);
                    std::thread::spawn(|| {
                        let _ = core::api_json("GET", "/public/connection/disconnect");
                    });
                    RuntimeState::clear();
                    core::log_line("disconnected");
                    core::flush_pending_report_async();
                    state = ConnState::Disconnected { last_error: None };
                    publish!();
                    if let Some(r) = reply {
                        let _ = r.send(Ok(()));
                    }
                }
                SupMsg::Reconnect { reply } => {
                    match desired.clone() {
                        DesiredState::On { gate_id, tun } => {
                            gen_id = gen_id.wrapping_add(1);
                            attempt = 1;
                            retry_at = None;
                            probe_in_flight = false;
                            if let Some(mut eng) = active.take() {
                                eng.stop();
                            }
                            connect_in_flight = true;
                            state = ConnState::Connecting {
                                gate_id,
                                gate_name: core::resolve_gate_name(gate_id, None),
                                step: "переподключение...".into(),
                                attempt,
                            };
                            publish!();
                            spawn_connect_worker(sup_tx.clone(), gen_id, gate_id, tun);
                            if let Some(r) = reply {
                                let _ = r.send(Ok(()));
                            }
                        }
                        DesiredState::Off => {
                            if let Some(r) = reply {
                                let _ = r.send(Ok(()));
                            }
                        }
                    }
                }
                SupMsg::SetKillSwitch { enabled } => {
                    ks.avail = core::ks_availability();
                    ks.enabled = enabled;
                    ks.reconcile(&desired);
                    publish!();
                }
                SupMsg::RecheckKillSwitch => {
                    ks.avail = core::ks_availability();
                    ks.reconcile(&desired);
                    publish!();
                }
                SupMsg::SetAlwaysOn { enabled } => {
                    if enabled && matches!(desired, DesiredState::Off) {
                        let s = Settings::load();
                        let gate_id = s.last_gate.unwrap_or(2);
                        let tun = s.use_tun();
                        desired = DesiredState::On { gate_id, tun };
                        let _ = desired.save();
                        gen_id = gen_id.wrapping_add(1);
                        attempt = 1;
                        recovery_count = 0;
                        recent_gate_fails.clear();
                        retry_at = None;
                        ks.vpn_ips.clear();
                        ks.reconcile(&desired);
                        connect_in_flight = true;
                        state = ConnState::Connecting {
                            gate_id,
                            gate_name: core::resolve_gate_name(gate_id, None),
                            step: "загрузка конфига...".into(),
                            attempt,
                        };
                        publish!();
                        spawn_connect_worker(sup_tx.clone(), gen_id, gate_id, tun);
                    }
                }
                SupMsg::KsPrepare { gen_id: g, vpn_ips, reply } => {
                    if g == gen_id {
                        ks.vpn_ips = vpn_ips;
                        ks.reconcile(&desired);
                        publish!();
                    }
                    let _ = reply.send(ks.error.clone().map_or(Ok(()), Err));
                }
                SupMsg::KsRefresh => {
                    ks.reconcile(&desired);
                    publish!();
                }
                SupMsg::Step { gen_id: g, step } => {
                    if g == gen_id {
                        if let ConnState::Connecting { gate_id, gate_name, attempt: a, .. } = &state {
                            state = ConnState::Connecting {
                                gate_id: *gate_id,
                                gate_name: gate_name.clone(),
                                step,
                                attempt: *a,
                            };
                            publisher.publish(&state, &ks.status());
                        }
                    }
                }
                SupMsg::ConnectDone { gen_id: g, gate_id, gate_name, res } => {
                    if g != gen_id {
                        if let Ok(mut started) = res {
                            kill_pid(started.pid, false);
                            let _ = started.exited_rx.recv_timeout(Duration::from_secs(2));
                            if let Some(h) = started.child_reaper.take() {
                                let _ = h.join();
                            }
                        }
                        continue;
                    }
                    connect_in_flight = false;
                    match res {
                        Ok(mut started) => {
                            let since = core::unix_now();
                            let rt = RuntimeState {
                                pid: Some(started.pid),
                                proc_start_ticks: Some(started.start_ticks),
                                started_at: Some(since),
                                profile: Some(started.profile_name.clone()),
                                gate_id: Some(gate_id),
                                gate_name: Some(gate_name.clone()),
                                entry_ip: started.entry_ip.clone(),
                                exit_ip: started.exit_ip.clone(),
                                mixed_port: Some(started.mixed_port),
                                clash_port: Some(started.clash_port),
                            };
                            let _ = rt.save();
                            core::log_line(&format!(
                                "connected profile={} gate={} pid={} exit={}",
                                started.profile_name,
                                gate_id,
                                started.pid,
                                started.exit_ip.as_deref().unwrap_or("?")
                            ));
                            #[cfg(windows)]
                            if !started.tun {
                                core::win_set_system_proxy(Some(started.mixed_port));
                            }
                            state = ConnState::Connected {
                                gate_id,
                                gate_name: gate_name.clone(),
                                since,
                                entry_ip: started.entry_ip.clone(),
                                exit_ip: started.exit_ip.clone(),
                                latency_ms: started.latency_ms,
                                rx_bytes: 0,
                                tx_bytes: 0,
                                routing: started.routing.clone(),
                                mixed_port: started.mixed_port,
                            };
                            active = Some(ActiveEngine {
                                gen_id,
                                pid: started.pid,
                                tun: started.tun,
                                mixed_port: started.mixed_port,
                                clash_port: started.clash_port,
                                proxy_tag: started.proxy_tag,
                                since,
                                entry_ip: started.entry_ip,
                                exit_ip: started.exit_ip,
                                latency_ms: started.latency_ms,
                                rx_bytes: 0,
                                tx_bytes: 0,
                                routing: started.routing,
                                fail_streak: 0,
                                probe_window: 0,
                                probe_samples: 0,
                                degraded_since: None,
                                exited_rx: started.exited_rx,
                                _reaper: started.child_reaper.take(),
                            });
                            last_probe = Instant::now();
                            attempt = 0;
                            publish!();
                        }
                        Err(err) => {
                            core::log_line(&format!("connect error gate={gate_id}: {err}"));
                            if let DesiredState::On { gate_id: cur_gate, tun } = desired {
                                attempt = attempt.saturating_add(1);
                                recent_gate_fails.retain(|(_, ts)| ts.elapsed() < Duration::from_secs(180));
                                recent_gate_fails.push((cur_gate, Instant::now()));
                                let next_gate = if attempt >= 3 {
                                    let cand = pick_failover_gate(cur_gate, &recent_gate_fails);
                                    if cand != cur_gate {
                                        core::log_line(&format!("connect failed {attempt}x on gate {cur_gate}, failing over to gate {cand}"));
                                        desired = DesiredState::On { gate_id: cand, tun };
                                        let _ = desired.save();
                                    }
                                    cand
                                } else {
                                    cur_gate
                                };
                                if attempt >= 2 {
                                    core::queue_diagnostic_report("connect_error");
                                    if active.is_none() {
                                        core::flush_pending_report_async();
                                    }
                                }
                                if attempt >= 5
                                    && Settings::load().use_sandbox_probe()
                                    && !matches!(ks.status(), KsStatus::Armed { .. })
                                {
                                    core::log_line(
                                        "connect failed 5x; pausing TUN loop for background sandbox probe",
                                    );
                                    desired = DesiredState::Off;
                                    let _ = desired.save();
                                    retry_at = None;
                                    next_sandbox_at = Instant::now() + Duration::from_secs(10);
                                    state = ConnState::Disconnected {
                                        last_error: Some(format!(
                                            "Пауза после 5 сбоев · автотест в песочнице: {err}"
                                        )),
                                    };
                                } else {
                                    let wait_s = backoff_secs(attempt);
                                    retry_at = Some(Instant::now() + Duration::from_secs(wait_s as u64));
                                    state = ConnState::Reconnecting {
                                        gate_id: next_gate,
                                        gate_name: core::resolve_gate_name(next_gate, None),
                                        attempt,
                                        retry_in_s: wait_s,
                                        reason: err,
                                    };
                                }
                            } else {
                                core::queue_diagnostic_report("connect_error");
                                if active.is_none() {
                                    core::flush_pending_report_async();
                                }
                                state = ConnState::Disconnected {
                                    last_error: Some(err),
                                };
                            }
                            publisher.publish(&state, &ks.status());
                        }
                    }
                }
                SupMsg::EngineExited { gen_id: g, detail } => {
                    if g != gen_id {
                        continue;
                    }
                    if let Some(eng) = active.take() {
                        #[cfg(windows)]
                        if !eng.tun {
                            core::win_set_system_proxy(None);
                        }
                    }
                    probe_in_flight = false;
                    RuntimeState::clear();
                    core::log_line(&format!("engine exited: {detail}"));
                    core::queue_diagnostic_report("engine_exited");
                    core::flush_pending_report_async();
                    if let DesiredState::On { gate_id, tun } = desired {
                        attempt = attempt.saturating_add(1);
                        recent_gate_fails.retain(|(_, ts)| ts.elapsed() < Duration::from_secs(180));
                        recent_gate_fails.push((gate_id, Instant::now()));
                        let next_gate = if attempt >= 2 {
                            let cand = pick_failover_gate(gate_id, &recent_gate_fails);
                            if cand != gate_id {
                                core::log_line(&format!("engine exited on gate {gate_id}, switching to gate {cand}"));
                                desired = DesiredState::On { gate_id: cand, tun };
                                let _ = desired.save();
                            }
                            cand
                        } else {
                            gate_id
                        };
                        if attempt >= 5
                            && Settings::load().use_sandbox_probe()
                            && !matches!(ks.status(), KsStatus::Armed { .. })
                        {
                            core::log_line(
                                "engine exited 5x; pausing TUN loop for background sandbox probe",
                            );
                            desired = DesiredState::Off;
                            let _ = desired.save();
                            retry_at = None;
                            next_sandbox_at = Instant::now() + Duration::from_secs(10);
                            state = ConnState::Disconnected {
                                last_error: Some(format!(
                                    "Пауза после 5 сбоев · автотест в песочнице: {detail}"
                                )),
                            };
                        } else {
                            let wait_s = backoff_secs(attempt);
                            retry_at = Some(Instant::now() + Duration::from_secs(wait_s as u64));
                            state = ConnState::Reconnecting {
                                gate_id: next_gate,
                                gate_name: core::resolve_gate_name(next_gate, None),
                                attempt,
                                retry_in_s: wait_s,
                                reason: detail,
                            };
                        }
                    } else {
                        state = ConnState::Disconnected {
                            last_error: Some(detail),
                        };
                    }
                    publish!();
                }
                SupMsg::ProbeResult { gen_id: g, delay, traffic, exit_ip } => {
                    if g != gen_id {
                        continue;
                    }
                    probe_in_flight = false;
                    let Some(eng) = active.as_mut() else { continue };
                    let prev_traffic = eng.rx_bytes.saturating_add(eng.tx_bytes);
                    let mut traffic_moved = false;
                    if let Some((rx, tx)) = traffic {
                        traffic_moved = rx.saturating_add(tx) > prev_traffic;
                        eng.rx_bytes = rx;
                        eng.tx_bytes = tx;
                    }
                    if let Some(ip) = exit_ip {
                        eng.exit_ip = Some(ip);
                    }
                    let effective_delay = match delay {
                        Ok(ms) => Ok(ms),
                        Err(_) if traffic_moved => Ok(eng.latency_ms.unwrap_or(1)),
                        Err(e) => Err(e),
                    };
                    match effective_delay {
                        Ok(ms) => {
                            let window_fails = eng.record_probe(true);
                            eng.latency_ms = Some(ms);
                            eng.fail_streak = 0;
                            if window_fails <= 2 {
                                eng.degraded_since = None;
                                if core::unix_now().saturating_sub(eng.since) >= 120 {
                                    attempt = 0;
                                    recovery_count = 0;
                                } else if core::unix_now().saturating_sub(eng.since) >= 60 {
                                    attempt = 0;
                                }
                                if let DesiredState::On { gate_id, .. } = desired {
                                    state = ConnState::Connected {
                                        gate_id,
                                        gate_name: core::resolve_gate_name(gate_id, None),
                                        since: eng.since,
                                        entry_ip: eng.entry_ip.clone(),
                                        exit_ip: eng.exit_ip.clone(),
                                        latency_ms: eng.latency_ms,
                                        rx_bytes: eng.rx_bytes,
                                        tx_bytes: eng.tx_bytes,
                                        routing: eng.routing.clone(),
                                        mixed_port: eng.mixed_port,
                                    };
                                    publish!();
                                }
                            } else if let DesiredState::On { gate_id, .. } = desired {
                                let d0 = *eng.degraded_since.get_or_insert_with(Instant::now);
                                let failing_for_s = d0.elapsed().as_secs() as u32;
                                state = ConnState::Degraded {
                                    gate_id,
                                    gate_name: core::resolve_gate_name(gate_id, None),
                                    since: eng.since,
                                    entry_ip: eng.entry_ip.clone(),
                                    exit_ip: eng.exit_ip.clone(),
                                    reason: format!("нестабильно ({window_fails}/{} сбоев)", eng.probe_samples),
                                    failing_for_s,
                                    routing: eng.routing.clone(),
                                };
                                publish!();
                            }
                        }
                        Err(reason) => {
                            let window_fails = eng.record_probe(false);
                            eng.fail_streak = eng.fail_streak.saturating_add(1);
                            let should_recover = eng.fail_streak >= 6
                                || (eng.probe_samples >= 6 && window_fails >= 5);
                            if should_recover {
                                recovery_count = recovery_count.saturating_add(1);
                                recent_gate_fails.retain(|(_, ts)| ts.elapsed() < Duration::from_secs(180));
                                if let DesiredState::On { gate_id, tun } = desired {
                                    recent_gate_fails.push((gate_id, Instant::now()));
                                    let target_gate = if recovery_count >= 2 {
                                        pick_failover_gate(gate_id, &recent_gate_fails)
                                    } else {
                                        gate_id
                                    };
                                    if target_gate != gate_id {
                                        core::log_line(&format!(
                                            "health failed (streak={}, win={}/{}): {reason}; switching gate {} -> {}",
                                            eng.fail_streak, window_fails, eng.probe_samples, gate_id, target_gate
                                        ));
                                        desired = DesiredState::On { gate_id: target_gate, tun };
                                        let _ = desired.save();
                                    } else {
                                        core::log_line(&format!(
                                            "health failed (streak={}, win={}/{}): {reason}; reconnecting gate {}",
                                            eng.fail_streak, window_fails, eng.probe_samples, gate_id
                                        ));
                                    }
                                    gen_id = gen_id.wrapping_add(1);
                                    attempt = 1;
                                    if let Some(mut old) = active.take() {
                                        old.stop();
                                    }
                                    core::queue_diagnostic_report("health_failed");
                                    core::flush_pending_report_async();
                                    connect_in_flight = true;
                                    let next_name = core::resolve_gate_name(target_gate, None);
                                    state = ConnState::Connecting {
                                        gate_id: target_gate,
                                        gate_name: next_name.clone(),
                                        step: if target_gate != gate_id {
                                            format!("переключение на {next_name}...")
                                        } else {
                                            "перезапуск после сбоя...".into()
                                        },
                                        attempt,
                                    };
                                    publish!();
                                    spawn_connect_worker(sup_tx.clone(), gen_id, target_gate, tun);
                                }
                            } else if eng.fail_streak >= 2 || window_fails >= 3 {
                                let d0 = *eng.degraded_since.get_or_insert_with(Instant::now);
                                let failing_for_s = d0.elapsed().as_secs() as u32;
                                if let DesiredState::On { gate_id, .. } = desired {
                                    state = ConnState::Degraded {
                                        gate_id,
                                        gate_name: core::resolve_gate_name(gate_id, None),
                                        since: eng.since,
                                        entry_ip: eng.entry_ip.clone(),
                                        exit_ip: eng.exit_ip.clone(),
                                        reason,
                                        failing_for_s,
                                        routing: eng.routing.clone(),
                                    };
                                    publish!();
                                }
                            }
                        }
                    }
                }
                SupMsg::ProbeNow => {
                    if let Some(eng) = active.as_ref() {
                        if !probe_in_flight {
                            probe_in_flight = true;
                            last_probe = Instant::now();
                            spawn_probe_worker(
                                sup_tx.clone(),
                                eng.gen_id,
                                eng.clash_port,
                                eng.mixed_port,
                                eng.proxy_tag.clone(),
                                eng.exit_ip.is_none(),
                            );
                        }
                    }
                }
                SupMsg::SandboxDone {
                    ok: _ok,
                    auth_rejected,
                } => {
                    sandbox_in_flight = false;
                    let delay_s = if auth_rejected { 600 } else { 180 };
                    next_sandbox_at = Instant::now() + Duration::from_secs(delay_s);
                }
                SupMsg::Quit => {
                    desired = DesiredState::Off;
                    let _ = desired.save();
                    if let Some(mut eng) = active.take() {
                        eng.stop();
                    }
                    ks.reconcile(&desired);
                    let _ = core::api_json("GET", "/public/connection/disconnect");
                    RuntimeState::clear();
                    break;
                }
            },
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // Every 30s: verify nftables kill switch wasn't flushed externally.
        if ks.last_verify.elapsed() >= Duration::from_secs(30) {
            ks.verify(&desired);
            publish!();
        }

        // Periodic health probe every 5s while connected.
        if let Some(eng) = active.as_ref() {
            if !probe_in_flight && last_probe.elapsed() >= Duration::from_secs(5) {
                probe_in_flight = true;
                last_probe = Instant::now();
                spawn_probe_worker(
                    sup_tx.clone(),
                    eng.gen_id,
                    eng.clash_port,
                    eng.mixed_port,
                    eng.proxy_tag.clone(),
                    eng.exit_ip.is_none(),
                );
            }
        }

        // Exponential backoff countdown & retry trigger.
        if let (Some(deadline), DesiredState::On { gate_id, tun }) = (retry_at, desired.clone()) {
            if !connect_in_flight {
                let now = Instant::now();
                if now >= deadline {
                    retry_at = None;
                    gen_id = gen_id.wrapping_add(1);
                    connect_in_flight = true;
                    state = ConnState::Connecting {
                        gate_id,
                        gate_name: core::resolve_gate_name(gate_id, None),
                        step: format!("повтор #{attempt}..."),
                        attempt,
                    };
                    publish!();
                    spawn_connect_worker(sup_tx.clone(), gen_id, gate_id, tun);
                } else if let ConnState::Reconnecting {
                    gate_id: g,
                    gate_name,
                    attempt: a,
                    reason,
                    ..
                } = &state
                {
                    let rem = deadline.saturating_duration_since(now).as_secs() as u32 + 1;
                    state = ConnState::Reconnecting {
                        gate_id: *g,
                        gate_name: gate_name.clone(),
                        attempt: *a,
                        retry_in_s: rem,
                        reason: reason.clone(),
                    };
                    publish!();
                }
            }
        }

        // Background non-hijacking sandbox probe while disconnected.
        if !sandbox_in_flight
            && active.is_none()
            && !connect_in_flight
            && retry_at.is_none()
            && matches!(desired, DesiredState::Off)
            && matches!(state, ConnState::Disconnected { .. })
            && Instant::now() >= next_sandbox_at
        {
            let st = Settings::load();
            if st.use_sandbox_probe() && core::auth_headers().is_ok() {
                sandbox_in_flight = true;
                let gate_opt = st.last_gate;
                let tx = sup_tx.clone();
                std::thread::spawn(move || {
                    let out = core::run_sandbox_probe(gate_opt);
                    core::queue_diagnostic_report("sandbox_probe");
                    core::flush_pending_report_async();
                    let _ = tx.send(SupMsg::SandboxDone {
                        ok: out.ok,
                        auth_rejected: out.auth_rejected,
                    });
                });
            } else {
                next_sandbox_at = Instant::now() + Duration::from_secs(180);
            }
        }
    }

    let _ = fs::remove_file(core::state_file());
    0
}

// ---------------- D-Bus client helpers (Unix) ----------------

#[cfg(unix)]
mod unix_client {
    use super::*;

    pub(crate) fn daemon_running(conn: &Connection) -> bool {
        conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "NameHasOwner",
            &(BUS_NAME,),
        )
        .ok()
        .and_then(|r| r.body().deserialize::<bool>().ok())
        .unwrap_or(false)
    }

    pub(crate) fn ensure_daemon(conn: &Connection) -> Result<(), String> {
        if daemon_running(conn) {
            return Ok(());
        }
        let _ = Command::new("systemctl")
            .args(["--user", "start", "faygo-daemon.service"])
            .status();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if daemon_running(conn) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        Command::new("setsid")
            .arg(exe)
            .arg("daemon")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn daemon: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if daemon_running(conn) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("faygo daemon did not start on D-Bus".into())
    }

    pub(crate) fn client_get_state(conn: &Connection) -> Option<ConnState> {
        let reply = conn
            .call_method(Some(BUS_NAME), OBJ_PATH, Some(IFACE_NAME), "GetState", &())
            .ok()?;
        let json_str: String = reply.body().deserialize().ok()?;
        serde_json::from_str(&json_str).ok()
    }

    fn call_daemon<B: serde::Serialize + zbus::zvariant::DynamicType>(
        conn: &Connection,
        method: &str,
        body: &B,
    ) -> Result<(), String> {
        let reply = conn
            .call_method(Some(BUS_NAME), OBJ_PATH, Some(IFACE_NAME), method, body)
            .map_err(|e| format!("dbus {method}: {e}"))?;
        let (ok, err): (bool, String) = reply.body().deserialize().map_err(|e| e.to_string())?;
        if ok { Ok(()) } else { Err(err) }
    }

    pub(crate) fn client_connect(conn: &Connection, gate_id: i64, tun: bool) -> Result<(), String> {
        ensure_daemon(conn)?;
        call_daemon(conn, "Connect", &(gate_id, tun))
    }

    pub(crate) fn client_disconnect(conn: &Connection) -> Result<(), String> {
        if !daemon_running(conn) {
            return Ok(());
        }
        call_daemon(conn, "Disconnect", &())?;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if matches!(
                client_get_state(conn),
                Some(ConnState::Disconnected { .. })
            ) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    pub(crate) fn client_reconnect(conn: &Connection) -> Result<(), String> {
        ensure_daemon(conn)?;
        call_daemon(conn, "Reconnect", &())
    }

    pub(crate) fn client_get_kill_switch(conn: &Connection) -> Option<KsStatus> {
        let r = conn
            .call_method(Some(BUS_NAME), OBJ_PATH, Some(IFACE_NAME), "GetKillSwitch", &())
            .ok()?;
        let s: String = r.body().deserialize().ok()?;
        serde_json::from_str(&s).ok()
    }

    pub(crate) fn client_set_kill_switch(conn: &Connection, on: bool) -> Result<(), String> {
        if on {
            ensure_daemon(conn)?;
            return call_daemon(conn, "SetKillSwitch", &(on,));
        }
        let r = if daemon_running(conn) {
            call_daemon(conn, "SetKillSwitch", &(on,))
        } else {
            Settings::save_key("kill_switch", json!(false))
        };
        if core::ks_availability() == KsAvail::Ready {
            core::ks_disable()?;
        }
        r
    }

    pub(crate) fn client_recheck_kill_switch(conn: &Connection) -> Result<(), String> {
        if daemon_running(conn) {
            call_daemon(conn, "RecheckKillSwitch", &())
        } else {
            Ok(())
        }
    }

    pub(crate) fn client_set_always_on(conn: &Connection, on: bool) -> Result<(), String> {
        if on {
            ensure_daemon(conn)?;
        }
        if daemon_running(conn) {
            call_daemon(conn, "SetAlwaysOn", &(on,))
        } else {
            Settings::save_key("always_on", json!(on))
        }
    }
}

#[cfg(unix)]
pub(crate) use unix_client::*;

#[cfg(windows)]
mod win_rpc {
    use super::*;
    use std::io::{BufRead, BufReader, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::windows::process::CommandExt;
    use std::sync::{Arc, Mutex};

    fn port_file() -> std::path::PathBuf {
        core::state_dir().join("daemon.port")
    }

    fn read_port() -> Option<u16> {
        fs::read_to_string(port_file())
            .ok()
            .and_then(|s| s.trim().parse::<u16>().ok())
    }

    pub(crate) fn start_server(
        tx: Sender<SupMsg>,
        shared: Arc<Mutex<(String, String)>>,
    ) -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let port = listener.local_addr().map_err(|e| e.to_string())?.port();
        core::write_atomic(&port_file(), port.to_string().as_bytes())?;

        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let tx = tx.clone();
                let shared = shared.clone();
                std::thread::spawn(move || handle_client(stream, tx, shared));
            }
        });
        Ok(())
    }

    fn handle_client(
        mut stream: TcpStream,
        tx: Sender<SupMsg>,
        shared: Arc<Mutex<(String, String)>>,
    ) {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = String::new();
        let mut reader = BufReader::new(match stream.try_clone() {
            Ok(s) => s,
            Err(_) => return,
        });
        if reader.read_line(&mut line).is_err() {
            return;
        }
        let Ok(req) = serde_json::from_str::<serde_json::Value>(line.trim()) else {
            return;
        };
        let op = req.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let resp = match op {
            "Ping" => json!({"ok": true, "elevated": core::win_is_elevated()}),
            "GetState" => {
                let s = shared.lock().map(|g| g.0.clone()).unwrap_or_default();
                json!({"ok": true, "data": s})
            }
            "GetKillSwitch" => {
                let s = shared.lock().map(|g| g.1.clone()).unwrap_or_default();
                json!({"ok": true, "data": s})
            }
            "Connect" => {
                let gate_id = req.get("gate_id").and_then(|v| v.as_i64()).unwrap_or(2);
                let tun = req.get("tun").and_then(|v| v.as_bool()).unwrap_or(true);
                fire(&tx, SupMsg::Connect { gate_id, tun, reply: None })
            }
            "Disconnect" => fire(&tx, SupMsg::Disconnect { reply: None }),
            "Reconnect" => fire(&tx, SupMsg::Reconnect { reply: None }),
            "SetKillSwitch" => {
                let enabled = req.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                if enabled {
                    json!({"ok": false, "err": "kill switch is only supported on Linux"})
                } else {
                    let _ = Settings::save_key("kill_switch", json!(false));
                    fire(&tx, SupMsg::SetKillSwitch { enabled })
                }
            }
            "RecheckKillSwitch" => fire(&tx, SupMsg::RecheckKillSwitch),
            "SetAlwaysOn" => {
                let enabled = req.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                match Settings::save_key("always_on", json!(enabled)) {
                    Ok(()) => fire(&tx, SupMsg::SetAlwaysOn { enabled }),
                    Err(e) => json!({"ok": false, "err": e}),
                }
            }
            "Quit" => {
                let _ = tx.send(SupMsg::Quit);
                json!({"ok": true})
            }
            _ => json!({"ok": false, "err": "unknown op"}),
        };
        let _ = writeln!(stream, "{resp}");
    }

    fn fire(tx: &Sender<SupMsg>, msg: SupMsg) -> serde_json::Value {
        if tx.send(msg).is_err() {
            json!({"ok": false, "err": "daemon shutting down"})
        } else {
            json!({"ok": true})
        }
    }

    fn call_rpc(req: serde_json::Value) -> Result<serde_json::Value, String> {
        let port = read_port().ok_or_else(|| "daemon not running".to_string())?;
        let mut stream = TcpStream::connect_timeout(
            &([127, 0, 0, 1], port).into(),
            Duration::from_millis(500),
        )
        .map_err(|e| format!("daemon rpc connect: {e}"))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        writeln!(stream, "{req}").map_err(|e| e.to_string())?;
        let mut line = String::new();
        BufReader::new(stream)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        serde_json::from_str(line.trim()).map_err(|e| e.to_string())
    }

    pub(crate) fn daemon_running(_conn: &IpcConn) -> bool {
        call_rpc(json!({"op": "Ping"}))
            .ok()
            .and_then(|v| v.get("ok").and_then(|b| b.as_bool()))
            .unwrap_or(false)
    }

    pub(crate) fn ensure_daemon(conn: &IpcConn) -> Result<(), String> {
        if let Ok(v) = call_rpc(json!({"op": "Ping"})) {
            if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
                let daemon_elev = v.get("elevated").and_then(|b| b.as_bool()).unwrap_or(false);
                if !core::win_is_elevated() || daemon_elev {
                    return Ok(());
                }
                let _ = call_rpc(json!({"op": "Quit"}));
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        if daemon_running(conn) {
            return Ok(());
        }
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        Command::new(exe)
            .arg("daemon")
            .creation_flags(0x0800_0000)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn daemon: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if daemon_running(conn) {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Err("faygo daemon did not start".into())
    }

    pub(crate) fn client_get_state(_conn: &IpcConn) -> Option<ConnState> {
        let v = call_rpc(json!({"op": "GetState"})).ok()?;
        let s = v.get("data")?.as_str()?;
        serde_json::from_str(s).ok()
    }

    fn call_ok(req: serde_json::Value) -> Result<(), String> {
        let v = call_rpc(req)?;
        if v.get("ok").and_then(|b| b.as_bool()).unwrap_or(false) {
            Ok(())
        } else {
            Err(v
                .get("err")
                .and_then(|e| e.as_str())
                .unwrap_or("daemon error")
                .to_string())
        }
    }

    pub(crate) fn client_connect(conn: &IpcConn, gate_id: i64, tun: bool) -> Result<(), String> {
        ensure_daemon(conn)?;
        call_ok(json!({"op": "Connect", "gate_id": gate_id, "tun": tun}))
    }

    pub(crate) fn client_disconnect(conn: &IpcConn) -> Result<(), String> {
        if !daemon_running(conn) {
            return Ok(());
        }
        call_ok(json!({"op": "Disconnect"}))?;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline {
            if matches!(client_get_state(conn), Some(ConnState::Disconnected { .. })) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    pub(crate) fn client_reconnect(conn: &IpcConn) -> Result<(), String> {
        ensure_daemon(conn)?;
        call_ok(json!({"op": "Reconnect"}))
    }

    pub(crate) fn client_get_kill_switch(_conn: &IpcConn) -> Option<KsStatus> {
        let v = call_rpc(json!({"op": "GetKillSwitch"})).ok()?;
        let s = v.get("data")?.as_str()?;
        serde_json::from_str(s).ok()
    }

    pub(crate) fn client_set_kill_switch(conn: &IpcConn, on: bool) -> Result<(), String> {
        if on {
            ensure_daemon(conn)?;
            return call_ok(json!({"op": "SetKillSwitch", "on": on}));
        }
        if daemon_running(conn) {
            call_ok(json!({"op": "SetKillSwitch", "on": on}))
        } else {
            Settings::save_key("kill_switch", json!(false))
        }
    }

    pub(crate) fn client_recheck_kill_switch(conn: &IpcConn) -> Result<(), String> {
        if daemon_running(conn) {
            call_ok(json!({"op": "RecheckKillSwitch"}))
        } else {
            Ok(())
        }
    }

    pub(crate) fn client_set_always_on(conn: &IpcConn, on: bool) -> Result<(), String> {
        if on {
            ensure_daemon(conn)?;
        }
        if daemon_running(conn) {
            call_ok(json!({"op": "SetAlwaysOn", "on": on}))
        } else {
            Settings::save_key("always_on", json!(on))
        }
    }

    pub(crate) fn client_quit_daemon() {
        let _ = call_rpc(json!({"op": "Quit"}));
    }
}

#[cfg(windows)]
pub(crate) use win_rpc::*;

#[cfg(test)]
mod tests {
    use super::select_failover_from;
    use crate::core::{Gateway, Location};

    fn loc(id: i64, is_best: bool, has_gw: bool) -> Location {
        Location {
            id,
            name: format!("Gate {id}"),
            shortname: format!("G{id}"),
            is_best,
            gateways: if has_gw {
                vec![Gateway {
                    name: "gw".into(),
                    address: "1.2.3.4".into(),
                }]
            } else {
                Vec::new()
            },
        }
    }

    #[test]
    fn failover_prefers_best_non_cooldown_gate() {
        let locs = vec![
            loc(1, false, true),
            loc(2, true, true),
            loc(3, true, true),
            loc(4, false, true),
        ];
        assert_eq!(select_failover_from(&locs, 2, &[]), 3);
        assert_eq!(select_failover_from(&locs, 2, &[3]), 4);
        assert_eq!(select_failover_from(&locs, 2, &[3, 4]), 1);
    }

    #[test]
    fn failover_skips_empty_gateways_and_handles_single_gate() {
        let locs = vec![loc(2, true, true), loc(3, true, false)];
        assert_eq!(select_failover_from(&locs, 2, &[]), 2);
    }
}
