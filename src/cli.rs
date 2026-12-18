//! cli — thin CLI dispatcher over `crate::core` and `crate::daemon` D-Bus RPC.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::core::{self, ConnState, DesiredState, KsStatus, RuntimeState, Settings};
use crate::daemon;

const USAGE: &str = r#"faygo — Faygo Connect client for Linux

USAGE:
  faygo               open the GUI (default)
  faygo gui           open the GUI
  faygo daemon        run the D-Bus supervisor + tray
  faygo tray          run standalone status-notifier tray
  faygo token <TOKEN> save API access key
  faygo profile       show subscription profile
  faygo locations     list servers from backend
  faygo connect <gate_id> [--tun]   connect via daemon (default last gate or 2)
  faygo disconnect    disconnect and keep disconnected
  faygo reconnect     reconnect active session
  faygo status        show live daemon/tunnel status
  faygo kill-switch status|on|off|release|install|uninstall
  faygo always-on status|on|off
  faygo import <file> save manual sing-box config as profile
  faygo list          list saved profiles
  faygo diag          run network + gate TCP/443 diagnostics (add --send to upload)
  faygo sandbox       run isolated no-hijack sing-box probe (add --send to upload)
  faygo api <path>    raw GET /api/v1<path>

Env override: FAYGO_TOKEN. Auth stored in ~/.config/faygo/auth.json (0600).
"#;

fn cmd_token(args: &[String]) -> i32 {
    let Some(t) = args.first() else {
        println!("{}", core::auth_summary());
        return 0;
    };
    let mut a = core::auth_load();
    a.token = Some(t.clone());
    match core::auth_save(&a) {
        Ok(()) => {
            println!("token saved (0600)");
            0
        }
        Err(e) => {
            eprintln!("save token failed: {e}");
            1
        }
    }
}

fn cmd_profile() -> i32 {
    match core::fetch_profile() {
        Ok(p) => {
            println!("subscription profile:");
            println!("  name:       {}", p.name);
            println!("  data_used:  {} bytes", p.data_usage);
            println!("  data_limit: {} bytes", p.data_limit);
            println!("  expires:    {}", p.expiration_at);
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn cmd_locations() -> i32 {
    match core::fetch_locations() {
        Ok(arr) => {
            println!("locations: {}", arr.len());
            for loc in &arr {
                println!(
                    "  #{:<4} {:<18} {:<6} best={} gateways={}",
                    loc.id,
                    loc.name,
                    loc.shortname,
                    loc.is_best,
                    loc.gateways.len()
                );
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn cmd_connect(args: &[String]) -> i32 {
    let gate: i64 = args
        .first()
        .and_then(|s| s.parse().ok())
        .or_else(|| Settings::load().last_gate)
        .unwrap_or(2);
    let tun = args.iter().any(|a| a == "--tun")
        || fs::read_to_string(core::config_dir().join("config.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("tun").and_then(|t| t.as_bool()))
            .unwrap_or(true);

    let conn = match daemon::ipc_connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("session D-Bus unavailable: {e}");
            return 1;
        }
    };
    if let Err(e) = daemon::client_connect(&conn, gate, tun) {
        eprintln!("connect failed: {e}");
        return 1;
    }

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last_step = String::new();
    while Instant::now() < deadline {
        if let Some(st) = daemon::client_get_state(&conn) {
            match st {
                ConnState::Connecting { gate_name, step, .. } => {
                    if step != last_step {
                        println!("connecting ({gate_name}): {step}");
                        last_step = step;
                    }
                }
                ConnState::Connected {
                    gate_id,
                    gate_name,
                    exit_ip,
                    latency_ms,
                    mixed_port,
                    ..
                } => {
                    println!(
                        "connected: {gate_name} (gate {gate_id}), exit={}, latency={}ms, proxy=127.0.0.1:{mixed_port}",
                        exit_ip.as_deref().unwrap_or("?"),
                        latency_ms.map(|m| m.to_string()).unwrap_or_else(|| "?".into())
                    );
                    return 0;
                }
                ConnState::Reconnecting { reason, .. } | ConnState::Disconnected { last_error: Some(reason) } => {
                    eprintln!("connect failed: {reason}");
                    return 1;
                }
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    eprintln!("connect still in progress; check `faygo status`");
    0
}

fn cmd_disconnect() -> i32 {
    let _ = DesiredState::Off.save();
    if let Ok(conn) = daemon::ipc_connect() {
        if daemon::daemon_running(&conn) {
            if let Err(e) = daemon::client_disconnect(&conn) {
                eprintln!("disconnect failed: {e}");
                return 1;
            }
            println!("disconnected");
            return 0;
        }
    }
    let st = RuntimeState::load();
    if let Some(prof) = st.profile.as_deref() {
        let p = core::profiles_dir().join(format!("{prof}.json"));
        core::stop_existing_engine(&st, &p);
    }
    let _ = core::api_json("GET", "/public/connection/disconnect");
    RuntimeState::clear();
    println!("disconnected");
    0
}

fn cmd_reconnect() -> i32 {
    let conn = match daemon::ipc_connect() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("session D-Bus unavailable: {e}");
            return 1;
        }
    };
    match daemon::client_reconnect(&conn) {
        Ok(()) => {
            println!("reconnecting");
            0
        }
        Err(e) => {
            eprintln!("reconnect failed: {e}");
            1
        }
    }
}

fn cmd_status() -> i32 {
    if let Ok(conn) = daemon::ipc_connect() {
        if daemon::daemon_running(&conn) {
            if let Some(st) = daemon::client_get_state(&conn) {
                match st {
                    ConnState::Connected {
                        gate_id,
                        gate_name,
                        since,
                        exit_ip,
                        latency_ms,
                        rx_bytes,
                        tx_bytes,
                        routing,
                        mixed_port,
                        ..
                    } => {
                        let up = core::unix_now().saturating_sub(since);
                        println!(
                            "status: connected (gate {gate_id} {gate_name}, exit {}, latency {}ms, rx {}B, tx {}B, routing {routing}, proxy 127.0.0.1:{mixed_port}, uptime {up}s)",
                            exit_ip.as_deref().unwrap_or("?"),
                            latency_ms.map(|m| m.to_string()).unwrap_or_else(|| "?".into()),
                            rx_bytes,
                            tx_bytes,
                        );
                        return 0;
                    }
                    ConnState::Degraded {
                        gate_id,
                        gate_name,
                        reason,
                        failing_for_s,
                        ..
                    } => {
                        println!("status: degraded (gate {gate_id} {gate_name}, {failing_for_s}s: {reason})");
                        return 0;
                    }
                    ConnState::Connecting { gate_id, gate_name, step, attempt } => {
                        println!("status: connecting (gate {gate_id} {gate_name}, attempt #{attempt}: {step})");
                        return 1;
                    }
                    ConnState::Reconnecting { gate_id, gate_name, attempt, retry_in_s, reason } => {
                        println!("status: reconnecting (gate {gate_id} {gate_name}, attempt #{attempt} in {retry_in_s}s: {reason})");
                        return 1;
                    }
                    ConnState::Disconnecting => {
                        println!("status: disconnecting");
                        return 1;
                    }
                    ConnState::Disconnected { last_error } => {
                        if let Some(e) = last_error {
                            println!("status: disconnected (last error: {e})");
                        } else {
                            println!("status: disconnected");
                        }
                        return 1;
                    }
                }
            }
        }
    }
    // Fallback if daemon isn't running: verify PID + start time + cmdline.
    let st = RuntimeState::load();
    if let (Some(pid), Some(prof)) = (st.pid, st.profile.as_deref()) {
        let p = core::profiles_dir().join(format!("{prof}.json"));
        if core::engine_alive(pid, st.proc_start_ticks, &p) {
            println!("status: connected (pid {pid}, profile {prof}, daemon offline)");
            return 0;
        }
    }
    println!("status: disconnected (daemon offline)");
    1
}

fn cmd_kill_switch(args: &[String]) -> i32 {
    let conn = daemon::ipc_connect().ok();
    let up = conn.as_ref().map(daemon::daemon_running).unwrap_or(false);
    let res: Result<String, String> = match args.first().map(String::as_str).unwrap_or("status") {
        "status" => {
            let avail = core::ks_availability();
            let st = conn
                .as_ref()
                .filter(|_| up)
                .and_then(daemon::client_get_kill_switch)
                .unwrap_or(if core::ks_marker_present() {
                    KsStatus::Orphaned
                } else {
                    KsStatus::Disabled { avail }
                });
            Ok(format!(
                "helper:  {avail:?}\nsetting: {}\nstatus:  {}",
                Settings::load().kill_switch,
                serde_json::to_string(&st).unwrap_or_default()
            ))
        }
        "on" => conn
            .as_ref()
            .ok_or_else(|| "no session D-Bus".to_string())
            .and_then(|c| daemon::client_set_kill_switch(c, true))
            .map(|_| "kill switch: on".into()),
        "off" => match conn.as_ref() {
            Some(c) => daemon::client_set_kill_switch(c, false),
            None => Settings::save_key("kill_switch", serde_json::json!(false))
                .and_then(|_| core::ks_disable()),
        }
        .map(|_| "kill switch: off (rules removed)".into()),
        "release" => core::ks_disable()
            .map(|_| "rules removed (setting unchanged; daemon re-arms on next connect)".into()),
        "install" => core::ks_install(core::Elevate::Sudo).map(|_| {
            if let Some(c) = &conn {
                let _ = daemon::client_recheck_kill_switch(c);
            }
            "helper installed".into()
        }),
        "uninstall" => {
            if let Some(c) = &conn {
                let _ = daemon::client_set_kill_switch(c, false);
            }
            core::ks_uninstall(core::Elevate::Sudo).map(|_| "helper removed".into())
        }
        _ => Err("usage: faygo kill-switch status|on|off|release|install|uninstall".into()),
    };
    match res {
        Ok(m) => {
            println!("{m}");
            0
        }
        Err(e) => {
            eprintln!("kill-switch: {e}");
            1
        }
    }
}

fn cmd_always_on(args: &[String]) -> i32 {
    let conn = daemon::ipc_connect().ok();
    let res: Result<String, String> = match args.first().map(String::as_str).unwrap_or("status") {
        "status" => Ok(format!("always_on: {}", Settings::load().always_on)),
        "on" => conn
            .as_ref()
            .ok_or_else(|| "no session D-Bus".to_string())
            .and_then(|c| daemon::client_set_always_on(c, true))
            .map(|_| "always_on: on".into()),
        "off" => match conn.as_ref() {
            Some(c) => daemon::client_set_always_on(c, false),
            None => Settings::save_key("always_on", serde_json::json!(false)),
        }
        .map(|_| "always_on: off".into()),
        _ => Err("usage: faygo always-on status|on|off".into()),
    };
    match res {
        Ok(m) => {
            println!("{m}");
            0
        }
        Err(e) => {
            eprintln!("always-on: {e}");
            1
        }
    }
}

fn cmd_import(path: &str) -> i32 {
    let src = Path::new(path);
    if !src.exists() {
        eprintln!("no such file: {path}");
        return 2;
    }
    let name = src
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("default")
        .to_string();
    let dest = core::profiles_dir().join(format!("{name}.json"));
    match fs::read_to_string(src).and_then(|c| {
        serde_json::from_str::<Value>(&c)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
    }) {
        Ok(val) => {
            let body = serde_json::to_string_pretty(&val).unwrap_or_default();
            if let Err(e) = core::write_atomic(&dest, body.as_bytes()) {
                eprintln!("save profile failed: {e}");
                return 3;
            }
            println!("imported: {name}");
            0
        }
        Err(e) => {
            eprintln!("not valid sing-box JSON: {e}");
            3
        }
    }
}

fn cmd_list() -> i32 {
    match fs::read_dir(core::profiles_dir()) {
        Ok(rd) => {
            let mut any = false;
            for e in rd.flatten() {
                if let Some(n) = e.path().file_stem().and_then(|s| s.to_str()) {
                    println!("{n}");
                    any = true;
                }
            }
            if !any {
                println!("no profiles yet");
            }
        }
        Err(_) => println!("no profiles dir yet"),
    }
    0
}

fn cmd_api(path: &str) -> i32 {
    match core::api_json("GET", path) {
        Ok(v) => {
            println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
            0
        }
        Err(e) => {
            eprintln!("raw api: {e}");
            1
        }
    }
}

fn cmd_diag(args: &[String]) -> i32 {
    let summary = core::run_network_diagnostics();
    println!("{summary}");
    if args.iter().any(|a| a == "--send") {
        let report = core::build_diagnostic_report("cli_diag");
        match core::send_diagnostic_report("cli_diag", Some(&report)) {
            Ok(msg) => println!("\nupload: {msg}"),
            Err(e) => {
                eprintln!("\nupload failed: {e}");
                return 1;
            }
        }
    }
    0
}

fn cmd_sandbox(args: &[String]) -> i32 {
    let gate = Settings::load().last_gate;
    let out = core::run_sandbox_probe(gate);
    println!("{}", out.summary);
    if args.iter().any(|a| a == "--send") {
        let report = core::build_diagnostic_report("cli_sandbox");
        match core::send_diagnostic_report("cli_sandbox", Some(&report)) {
            Ok(msg) => println!("upload: {msg}"),
            Err(e) => {
                eprintln!("upload failed: {e}");
                return 1;
            }
        }
    }
    if out.ok { 0 } else { 1 }
}

pub(crate) fn dispatch(args: &[String]) -> i32 {
    match args.first().map(|s| s.as_str()).unwrap_or("") {
        "token" => cmd_token(&args[1..]),
        "profile" => cmd_profile(),
        "locations" => cmd_locations(),
        "connect" => cmd_connect(&args[1..]),
        "disconnect" => cmd_disconnect(),
        "reconnect" => cmd_reconnect(),
        "status" => cmd_status(),
        "kill-switch" => cmd_kill_switch(&args[1..]),
        "always-on" => cmd_always_on(&args[1..]),
        "import" => match args.get(1) {
            Some(p) => cmd_import(p),
            None => {
                eprintln!("import requires a file");
                2
            }
        },
        "list" => cmd_list(),
        "diag" => cmd_diag(&args[1..]),
        "sandbox" => cmd_sandbox(&args[1..]),
        "api" => match args.get(1) {
            Some(p) => cmd_api(p),
            None => {
                eprintln!("api requires a path");
                2
            }
        },
        _ => {
            print!("{USAGE}");
            1
        }
    }
}
