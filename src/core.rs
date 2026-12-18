//! core — typed state, atomic storage, API client, sing-box config & engine lifecycle.
//! Pure library module: returns Result<T, String> and performs no stdout/stderr printing.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(crate) const API_BASE: &str = "https://faygoconnect.com/api/v1";
pub(crate) const DEFAULT_MIXED_PORT: u16 = 2080;
#[cfg(unix)]
pub(crate) const UA: &str = concat!("faygo-linux/", env!("CARGO_PKG_VERSION"));
#[cfg(windows)]
pub(crate) const UA: &str = concat!("faygo-windows/", env!("CARGO_PKG_VERSION"));
#[cfg(windows)]
pub(crate) fn custom_windows_token() -> Option<&'static str> {
    option_env!("FAYGO_DEFAULT_TOKEN").filter(|s| !s.is_empty())
}
const RULE_SET_TTL_SECS: u64 = 7 * 24 * 3600;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
const EMBEDDED_SING_BOX_GZ: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/sing-box.exe.gz"));

#[cfg(windows)]
fn ensure_embedded_core() -> Result<PathBuf, String> {
    let bin_dir = data_dir().join("bin");
    let dst = bin_dir.join("sing-box.exe");
    let stamp = bin_dir.join("sing-box.stamp");
    let expected = format!("{}", EMBEDDED_SING_BOX_GZ.len());
    let up_to_date = dst.is_file()
        && fs::read_to_string(&stamp)
            .map(|s| s.trim() == expected)
            .unwrap_or(false);
    if !up_to_date {
        let mut decoder = flate2::read::GzDecoder::new(EMBEDDED_SING_BOX_GZ);
        let mut raw = Vec::new();
        decoder
            .read_to_end(&mut raw)
            .map_err(|e| format!("decompress sing-box.exe: {e}"))?;
        if let Err(e) = write_atomic(&dst, &raw) {
            if dst.is_file() {
                log_line(&format!("reuse locked sing-box.exe ({e})"));
                return Ok(dst);
            }
            return Err(e);
        }
        let _ = write_atomic(&stamp, expected.as_bytes());
    }
    Ok(dst)
}

#[cfg(windows)]
pub(crate) fn win_is_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| {
        use std::os::windows::process::CommandExt;
        let Ok(out) = Command::new("whoami")
            .args(["/groups"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        else {
            return false;
        };
        let s = String::from_utf8_lossy(&out.stdout);
        s.contains("S-1-16-12288") || s.contains("S-1-16-16384")
    })
}

#[cfg(windows)]
pub(crate) fn win_relaunch_elevated() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let escaped = exe.display().to_string().replace('\'', "''");
    let ps_cmd = format!("Start-Process -FilePath '{escaped}' -ArgumentList 'gui' -Verb RunAs");
    let status = Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_cmd])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map_err(|e| format!("elevate: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err("запрос прав администратора отклонён".into())
    }
}

#[cfg(windows)]
pub(crate) fn win_set_system_proxy(port: Option<u16>) {
    use std::os::windows::process::CommandExt;
    let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    match port {
        Some(p) => {
            let server = format!("127.0.0.1:{p}");
            let _ = Command::new("reg")
                .args(["add", key, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", "1", "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            let _ = Command::new("reg")
                .args(["add", key, "/v", "ProxyServer", "/t", "REG_SZ", "/d", &server, "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
            let _ = Command::new("reg")
                .args([
                    "add",
                    key,
                    "/v",
                    "ProxyOverride",
                    "/t",
                    "REG_SZ",
                    "/d",
                    "localhost;127.*;10.*;172.16.*;192.168.*;<local>",
                    "/f",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        None => {
            let _ = Command::new("reg")
                .args(["add", key, "/v", "ProxyEnable", "/t", "REG_DWORD", "/d", "0", "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
    }
}

#[cfg(windows)]
pub(crate) const GITHUB_RELEASES_LATEST: &str =
    "https://api.github.com/repos/WhiteXoff/faygo/releases/latest";
#[cfg(windows)]
pub(crate) const GDRIVE_UPDATE_URL: &str =
    "https://drive.usercontent.google.com/download?id=1UxiL-gYoF8iNNe7iEqRFyJpRt4Gm1sF6&export=download&confirm=t";

#[cfg(windows)]
#[derive(Clone)]
pub(crate) struct UpdateCandidate {
    pub(crate) size: u64,
    pub(crate) stamp_tag: String,
    pub(crate) primary_url: String,
    pub(crate) fallback_url: Option<String>,
    pub(crate) needs_update: bool,
}

#[cfg(windows)]
#[derive(Serialize, Deserialize, Default)]
struct UpdateStamp {
    content_length: u64,
    last_modified: String,
}

#[cfg(windows)]
fn update_stamp_file() -> PathBuf {
    state_dir().join("update.json")
}

#[cfg(windows)]
pub(crate) fn win_cleanup_old_exe() {
    if let Ok(exe) = std::env::current_exe() {
        let old = exe.with_extension("exe.old");
        let _ = fs::remove_file(old);
        let new_tmp = exe.with_extension("exe.new");
        let _ = fs::remove_file(new_tmp);
    }
}

#[cfg(windows)]
fn check_needs_update(len: u64, stamp_tag: &str, matches_cur_tag: bool) -> bool {
    let stamp_path = update_stamp_file();
    if let Ok(raw) = fs::read_to_string(&stamp_path) {
        if let Ok(st) = serde_json::from_str::<UpdateStamp>(&raw) {
            return !(st.content_length == len && st.last_modified == stamp_tag);
        }
    }
    if matches_cur_tag {
        if let Ok(exe) = std::env::current_exe() {
            if let Ok(meta) = fs::metadata(&exe) {
                if meta.len() == len {
                    let st = UpdateStamp {
                        content_length: len,
                        last_modified: stamp_tag.to_string(),
                    };
                    if let Ok(s) = serde_json::to_string_pretty(&st) {
                        let _ = write_atomic(&stamp_path, s.as_bytes());
                    }
                    return false;
                }
            }
        }
    }
    true
}

#[cfg(windows)]
fn check_github_release() -> Result<UpdateCandidate, String> {
    let resp = http_agent()
        .get(GITHUB_RELEASES_LATEST)
        .set("User-Agent", UA)
        .set("Accept", "application/vnd.github+json")
        .call()
        .map_err(|e| format!("github check: {e}"))?;
    let body = resp
        .into_string()
        .map_err(|e| format!("read github release: {e}"))?;
    let v: Value =
        serde_json::from_str(&body).map_err(|e| format!("parse release JSON: {e}"))?;
    let tag = v.get("tag_name").and_then(|s| s.as_str()).unwrap_or("");
    let asset = v
        .get("assets")
        .and_then(|a| a.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|x| x.get("name").and_then(|n| n.as_str()) == Some("faygo.exe"))
        })
        .ok_or_else(|| "в релизе GitHub нет faygo.exe".to_string())?;
    let len = asset
        .get("size")
        .and_then(|n| n.as_u64())
        .filter(|&n| n > 1_000_000)
        .ok_or_else(|| "некорректный размер faygo.exe в релизе".to_string())?;
    let updated_at = asset
        .get("updated_at")
        .and_then(|s| s.as_str())
        .unwrap_or("");
    let stamp_tag = format!("gh:{tag}@{updated_at}");
    let url = asset
        .get("browser_download_url")
        .and_then(|s| s.as_str())
        .filter(|s| s.starts_with("https://"))
        .ok_or_else(|| "отсутствует browser_download_url".to_string())?
        .to_string();
    let cur_tag = concat!("v", env!("CARGO_PKG_VERSION"));
    let needs_update = check_needs_update(len, &stamp_tag, tag == cur_tag);
    Ok(UpdateCandidate {
        size: len,
        stamp_tag,
        primary_url: url,
        fallback_url: Some(GDRIVE_UPDATE_URL.to_string()),
        needs_update,
    })
}

#[cfg(windows)]
fn check_gdrive_release() -> Result<UpdateCandidate, String> {
    let resp = http_agent()
        .head(GDRIVE_UPDATE_URL)
        .set("User-Agent", UA)
        .call()
        .map_err(|e| format!("gdrive check: {e}"))?;
    let ct = resp.header("content-type").unwrap_or("").to_ascii_lowercase();
    if ct.contains("text/html") {
        return Err("Google Drive вернул HTML вместо файла".into());
    }
    let len = resp
        .header("content-length")
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&n| n > 1_000_000)
        .ok_or_else(|| "некорректный content-length Google Drive".to_string())?;
    let lm = resp.header("last-modified").unwrap_or("").trim();
    let stamp_tag = format!("gd:{lm}");
    let needs_update = check_needs_update(len, &stamp_tag, true);
    Ok(UpdateCandidate {
        size: len,
        stamp_tag,
        primary_url: GDRIVE_UPDATE_URL.to_string(),
        fallback_url: None,
        needs_update,
    })
}

#[cfg(windows)]
pub(crate) fn win_check_update_meta() -> Result<UpdateCandidate, String> {
    match check_github_release() {
        Ok(c) => Ok(c),
        Err(gh_err) => {
            log_line(&format!("github update check failed ({gh_err}), trying Google Drive"));
            check_gdrive_release().map_err(|gd_err| format!("{gh_err}; fallback: {gd_err}"))
        }
    }
}

#[cfg(windows)]
fn download_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(30))
        .timeout(Duration::from_secs(300))
        .build()
}

#[cfg(windows)]
fn fetch_exe_bytes(
    url: &str,
    expected_len: Option<u64>,
    on_progress: &dyn Fn(u64, u64),
) -> Result<Vec<u8>, String> {
    let resp = download_agent()
        .get(url)
        .set("User-Agent", UA)
        .call()
        .map_err(|e| format!("download update: {e}"))?;
    let ct = resp.header("content-type").unwrap_or("").to_ascii_lowercase();
    if ct.contains("text/html") {
        return Err("сервер вернул HTML вместо exe".into());
    }
    let header_len = resp
        .header("content-length")
        .and_then(|s| s.trim().parse::<u64>().ok());
    let total = expected_len.or(header_len).unwrap_or(0);
    let cap = (total.min(150 * 1024 * 1024)) as usize;
    let mut data = Vec::with_capacity(cap);
    let mut reader = resp.into_reader().take(150 * 1024 * 1024);
    let mut buf = [0u8; 64 * 1024];
    let mut last_report = 0u64;
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("read update: {e}"))?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        let cur = data.len() as u64;
        if cur - last_report >= 512 * 1024 || (total > 0 && cur >= total) {
            last_report = cur;
            on_progress(cur, total);
        }
    }
    if data.len() < 1_000_000 || &data[..2] != b"MZ" {
        return Err("скачанный файл не является корректным PE/exe".into());
    }
    if let Some(exp) = expected_len {
        if exp > 0 && data.len() as u64 != exp {
            return Err(format!("неполное скачивание: {} из {} байт", data.len(), exp));
        }
    }
    Ok(data)
}

#[cfg(windows)]
pub(crate) fn win_download_and_apply_update<F: FnOnce(), P: Fn(u64, u64)>(
    cand: &UpdateCandidate,
    stop_daemon: F,
    on_progress: P,
) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let cur_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let new_exe = cur_exe.with_extension("exe.new");
    let old_exe = cur_exe.with_extension("exe.old");

    let data = match fetch_exe_bytes(&cand.primary_url, Some(cand.size), &on_progress) {
        Ok(d) => d,
        Err(e) => {
            if let Some(fb) = &cand.fallback_url {
                log_line(&format!("primary update download failed ({e}), trying Google Drive"));
                fetch_exe_bytes(fb, None, &on_progress)
                    .map_err(|e2| format!("{e}; fallback: {e2}"))?
            } else {
                return Err(e);
            }
        }
    };

    write_atomic(&new_exe, &data)?;
    stop_daemon();
    std::thread::sleep(Duration::from_millis(350));

    let stamp = UpdateStamp {
        content_length: data.len() as u64,
        last_modified: cand.stamp_tag.clone(),
    };
    if let Ok(body) = serde_json::to_string_pretty(&stamp) {
        let _ = write_atomic(&update_stamp_file(), body.as_bytes());
    }

    let _ = fs::remove_file(&old_exe);
    let mut swapped = false;
    for _ in 0..8 {
        if fs::rename(&cur_exe, &old_exe).is_ok() {
            let mut moved_new = false;
            for _ in 0..8 {
                if fs::rename(&new_exe, &cur_exe).is_ok() {
                    moved_new = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            if moved_new {
                swapped = true;
                break;
            }
            // Restore previous binary before falling back so the folder never loses faygo.exe.
            for _ in 0..8 {
                if fs::rename(&old_exe, &cur_exe).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if swapped {
        let _ = Command::new(&cur_exe).arg("gui").spawn();
        std::process::exit(0);
    }

    let src_ps = new_exe.display().to_string().replace('\'', "''");
    let dst_ps = cur_exe.display().to_string().replace('\'', "''");
    let old_ps = old_exe.display().to_string().replace('\'', "''");
    let ps_script = format!(
        "Start-Sleep -Milliseconds 1200; \
         for ($i=0; $i -lt 10; $i++) {{ \
           try {{ \
             if (Test-Path -LiteralPath '{src_ps}') {{ \
               if (Test-Path -LiteralPath '{dst_ps}') {{ Move-Item -LiteralPath '{dst_ps}' -Destination '{old_ps}' -Force }}; \
               Move-Item -LiteralPath '{src_ps}' -Destination '{dst_ps}' -Force; \
               break \
             }} \
           }} catch {{ Start-Sleep -Milliseconds 300 }} \
         }}; \
         if (Test-Path -LiteralPath '{dst_ps}') {{ Start-Process -FilePath '{dst_ps}' -ArgumentList 'gui' }}"
    );
    Command::new("powershell")
        .args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps_script])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("spawn updater powershell: {e}"))?;
    std::process::exit(0);
}

// ---------------- XDG / Windows directories & atomic file I/O ----------------

pub(crate) fn home() -> PathBuf {
    #[cfg(unix)]
    {
        std::env::var("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/home"))
    }
    #[cfg(windows)]
    {
        std::env::var("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("C:\\Users\\Default"))
    }
}

#[cfg(unix)]
fn xdg_dir(env_key: &str, fallback_rel: &str) -> PathBuf {
    let base = std::env::var(env_key)
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(fallback_rel));
    base.join("faygo")
}

#[cfg(windows)]
fn win_appdata_dir(env_key: &str, fallback_rel: &str, sub: Option<&str>) -> PathBuf {
    let base = std::env::var(env_key)
        .map(PathBuf::from)
        .unwrap_or_else(|_| home().join(fallback_rel));
    let root = base.join("faygo");
    match sub {
        Some(s) => root.join(s),
        None => root,
    }
}

pub(crate) fn config_dir() -> PathBuf {
    #[cfg(unix)]
    {
        xdg_dir("XDG_CONFIG_HOME", ".config")
    }
    #[cfg(windows)]
    {
        win_appdata_dir("APPDATA", "AppData\\Roaming", None)
    }
}

pub(crate) fn state_dir() -> PathBuf {
    #[cfg(unix)]
    {
        xdg_dir("XDG_STATE_HOME", ".local/state")
    }
    #[cfg(windows)]
    {
        win_appdata_dir("LOCALAPPDATA", "AppData\\Local", Some("state"))
    }
}

pub(crate) fn cache_dir() -> PathBuf {
    #[cfg(unix)]
    {
        xdg_dir("XDG_CACHE_HOME", ".cache")
    }
    #[cfg(windows)]
    {
        win_appdata_dir("LOCALAPPDATA", "AppData\\Local", Some("cache"))
    }
}

pub(crate) fn data_dir() -> PathBuf {
    #[cfg(unix)]
    {
        xdg_dir("XDG_DATA_HOME", ".local/share")
    }
    #[cfg(windows)]
    {
        win_appdata_dir("LOCALAPPDATA", "AppData\\Local", Some("data"))
    }
}

pub(crate) fn auth_file() -> PathBuf {
    config_dir().join("auth.json")
}

pub(crate) fn settings_file() -> PathBuf {
    config_dir().join("settings.json")
}

pub(crate) fn desired_file() -> PathBuf {
    state_dir().join("desired.json")
}

pub(crate) fn state_file() -> PathBuf {
    state_dir().join("state.json")
}

pub(crate) fn locations_cache_file() -> PathBuf {
    state_dir().join("faygo_locations.json")
}

pub(crate) fn logs_dir() -> PathBuf {
    state_dir().join("logs")
}

pub(crate) fn profiles_dir() -> PathBuf {
    config_dir().join("profiles")
}

pub(crate) fn write_atomic(path: &Path, data: &[u8]) -> Result<(), String> {
    write_atomic_mode(path, data, None)
}

pub(crate) fn write_atomic_mode(path: &Path, data: &[u8], mode: Option<u32>) -> Result<(), String> {
    let parent = path.parent().ok_or_else(|| "missing parent dir".to_string())?;
    fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("tmp");
    let tmp = parent.join(format!(".{file_name}.{}.{nanos}.tmp", std::process::id()));
    {
        let mut f = fs::File::create(&tmp).map_err(|e| format!("create {}: {e}", tmp.display()))?;
        if let Some(m) = mode {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(fs::Permissions::from_mode(m));
            }
        }
        f.write_all(data)
            .and_then(|_| f.sync_all())
            .map_err(|e| {
                let _ = fs::remove_file(&tmp);
                format!("write {}: {e}", tmp.display())
            })?;
    }
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("rename {}: {e}", path.display())
    })
}

pub(crate) fn log_line(msg: &str) {
    let ts = unix_now();
    let p = logs_dir().join("faygo.log");
    if let Some(parent) = p.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(p)
        .and_then(|mut f| writeln!(f, "{ts} {msg}"));
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------- settings & auth ----------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub(crate) dns: Option<String>,
    pub(crate) kill_switch: bool,
    pub(crate) ks_block_lan: bool,
    pub(crate) ks_strict_dns: bool,
    pub(crate) always_on: bool,
    pub(crate) routing: Option<String>,
    pub(crate) last_gate: Option<i64>,
    pub(crate) win_tun: Option<bool>,
    pub(crate) log_endpoint: Option<String>,
    pub(crate) auto_send_logs: Option<bool>,
    pub(crate) sandbox_probe: Option<bool>,
}

impl Settings {
    pub(crate) fn load() -> Self {
        fs::read_to_string(settings_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save_key(key: &str, value: Value) -> Result<(), String> {
        let path = settings_file();
        let mut v: Value = match fs::read_to_string(&path) {
            Ok(s) if !s.trim().is_empty() => {
                serde_json::from_str(&s).map_err(|e| format!("corrupt {}: {e}", path.display()))?
            }
            _ => json!({}),
        };
        let Some(obj) = v.as_object_mut() else {
            return Err("settings.json root is not an object".into());
        };
        obj.insert(key.to_string(), value);
        let body = serde_json::to_string_pretty(&v).map_err(|e| e.to_string())?;
        write_atomic(&path, body.as_bytes())
    }

    pub(crate) fn routing_mode(&self) -> &str {
        match self.routing.as_deref() {
            Some("strict") => "strict",
            Some("direct") => "direct",
            _ => "bypass",
        }
    }

    pub(crate) fn use_tun(&self) -> bool {
        #[cfg(unix)]
        {
            true
        }
        #[cfg(windows)]
        {
            self.win_tun.unwrap_or_else(win_is_elevated)
        }
    }

    pub(crate) fn resolved_log_endpoint(&self) -> Option<String> {
        self.log_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
            .map(String::from)
            .or_else(|| {
                option_env!("FAYGO_LOG_ENDPOINT")
                    .map(str::trim)
                    .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
                    .map(String::from)
            })
    }

    pub(crate) fn use_auto_send_logs(&self) -> bool {
        self.auto_send_logs.unwrap_or(cfg!(windows))
    }

    pub(crate) fn use_sandbox_probe(&self) -> bool {
        self.sandbox_probe.unwrap_or(cfg!(windows))
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
pub(crate) struct Auth {
    pub(crate) token: Option<String>,
    pub(crate) hwid: Option<String>,
}

pub(crate) fn auth_load() -> Auth {
    #[allow(unused_mut)]
    let mut a: Auth = fs::read_to_string(auth_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    #[cfg(windows)]
    if let Some(def_tok) = custom_windows_token() {
        let dup = format!("{def_tok}-{def_tok}");
        if a.token.as_deref() == Some(dup.as_str()) {
            a.token = Some(def_tok.to_string());
            let _ = auth_save(&a);
        }
    }
    a
}

pub(crate) fn auth_save(a: &Auth) -> Result<(), String> {
    let body = serde_json::to_string_pretty(a).map_err(|e| e.to_string())?;
    write_atomic_mode(&auth_file(), body.as_bytes(), Some(0o600))
}

fn is_valid_header_val(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

pub(crate) fn validate_header_token(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Err("ключ (X) не может быть пустым".into());
    }
    if !is_valid_header_val(s) {
        return Err("ключ (X) должен содержать только видимые ASCII-символы без пробелов".into());
    }
    Ok(s.to_string())
}

pub(crate) fn validate_header_hwid(raw: &str) -> Result<Option<String>, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if !is_valid_header_val(s) {
        return Err("HWID должен содержать только видимые ASCII-символы без пробелов".into());
    }
    Ok(Some(s.to_string()))
}

pub(crate) fn default_hwid() -> String {
    static HWID: OnceLock<String> = OnceLock::new();
    HWID.get_or_init(|| {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            if let Ok(out) = Command::new("reg")
                .args([
                    "query",
                    r"HKLM\SOFTWARE\Microsoft\Cryptography",
                    "/v",
                    "MachineGuid",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output()
            {
                let stdout = String::from_utf8_lossy(&out.stdout);
                for line in stdout.lines() {
                    if line.contains("MachineGuid") {
                        if let Some(val) = line.split_whitespace().last() {
                            let trimmed = val.trim();
                            if !trimmed.is_empty() {
                                return trimmed.to_string();
                            }
                        }
                    }
                }
            }
            return std::env::var("COMPUTERNAME")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "faygo-windows-default".into());
        }
        #[cfg(unix)]
        {
            fs::read_to_string("/etc/machine-id")
                .map(|s| s.trim().to_string())
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "faygo-linux-default".into())
        }
    })
    .clone()
}

pub(crate) fn auth_headers() -> Result<(String, String), String> {
    let a = auth_load();
    let token = a
        .token
        .or_else(|| std::env::var("FAYGO_TOKEN").ok())
        .filter(|t| !t.is_empty());
    #[cfg(windows)]
    let token = token.or_else(|| custom_windows_token().map(str::to_string));
    let token = token
        .ok_or_else(|| "not authenticated: run `faygo token <TOKEN>` or set FAYGO_TOKEN".to_string())?;
    let hwid = a.hwid.unwrap_or_else(default_hwid);
    Ok((token, hwid))
}

pub(crate) fn auth_summary() -> String {
    let a = auth_load();
    #[cfg(windows)]
    let tok: &str = a
        .token
        .as_deref()
        .or_else(|| custom_windows_token())
        .unwrap_or("");
    #[cfg(unix)]
    let tok = a.token.as_deref().unwrap_or("");
    let masked = if tok.is_empty() {
        "(none)".to_string()
    } else if tok.len() > 11 {
        format!("{}...{}", &tok[..7], &tok[tok.len() - 4..])
    } else {
        "***".to_string()
    };
    let hw = a.hwid.unwrap_or_else(default_hwid);
    format!("access key: {masked}\nhwid:       {hw}\nset via:    faygo token <KEY>")
}

// ---------------- desired & runtime state ----------------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub(crate) enum DesiredState {
    Off,
    On { gate_id: i64, tun: bool },
}

impl Default for DesiredState {
    fn default() -> Self {
        Self::Off
    }
}

impl DesiredState {
    pub(crate) fn load() -> Self {
        fs::read_to_string(desired_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(&desired_file(), body.as_bytes())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum ConnState {
    Disconnected {
        last_error: Option<String>,
    },
    Connecting {
        gate_id: i64,
        gate_name: String,
        step: String,
        attempt: u32,
    },
    Connected {
        gate_id: i64,
        gate_name: String,
        since: u64,
        entry_ip: Option<String>,
        exit_ip: Option<String>,
        latency_ms: Option<u32>,
        rx_bytes: u64,
        tx_bytes: u64,
        routing: String,
        mixed_port: u16,
    },
    Degraded {
        gate_id: i64,
        gate_name: String,
        since: u64,
        entry_ip: Option<String>,
        exit_ip: Option<String>,
        reason: String,
        failing_for_s: u32,
        routing: String,
    },
    Reconnecting {
        gate_id: i64,
        gate_name: String,
        attempt: u32,
        retry_in_s: u32,
        reason: String,
    },
    Disconnecting,
}

impl Default for ConnState {
    fn default() -> Self {
        Self::Disconnected { last_error: None }
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(default)]
pub(crate) struct RuntimeState {
    pub(crate) pid: Option<u32>,
    pub(crate) proc_start_ticks: Option<u64>,
    pub(crate) started_at: Option<u64>,
    pub(crate) profile: Option<String>,
    pub(crate) gate_id: Option<i64>,
    pub(crate) gate_name: Option<String>,
    pub(crate) entry_ip: Option<String>,
    pub(crate) exit_ip: Option<String>,
    pub(crate) mixed_port: Option<u16>,
    pub(crate) clash_port: Option<u16>,
}

impl RuntimeState {
    pub(crate) fn load() -> Self {
        fs::read_to_string(state_file())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub(crate) fn save(&self) -> Result<(), String> {
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        write_atomic(&state_file(), body.as_bytes())
    }

    pub(crate) fn clear() {
        let _ = fs::remove_file(state_file());
    }
}

#[cfg(unix)]
pub(crate) fn proc_start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, rest) = stat.rsplit_once(") ")?;
    let mut fields = rest.split_whitespace();
    let state = fields.next()?;
    if matches!(state, "Z" | "X") {
        return None;
    }
    // Field 3 is index 0 in `rest` (after state), field 22 (starttime) is index 19.
    fields.nth(18)?.parse::<u64>().ok()
}

#[cfg(windows)]
pub(crate) fn proc_start_ticks(pid: u32) -> Option<u64> {
    use std::os::windows::process::CommandExt;
    let out = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    let needle = format!("\"{pid}\"");
    if s.contains(&needle) { Some(0) } else { None }
}

#[cfg(unix)]
pub(crate) fn engine_alive(pid: u32, expected_start: Option<u64>, profile_path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Some(actual_start) = proc_start_ticks(pid) else {
        return false;
    };
    if let Some(exp) = expected_start {
        if actual_start != exp {
            return false;
        }
    }
    let Ok(cmd) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let needle = profile_path.as_os_str().as_bytes();
    cmd.split(|b| *b == 0).any(|arg| arg == needle)
}

#[cfg(windows)]
pub(crate) fn engine_alive(pid: u32, _expected_start: Option<u64>, _profile_path: &Path) -> bool {
    use std::os::windows::process::CommandExt;
    let Ok(out) = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    else {
        return false;
    };
    let s = String::from_utf8_lossy(&out.stdout).to_ascii_lowercase();
    s.contains("sing-box") && s.contains(&format!("\"{pid}\""))
}

// ---------------- backend API & domain models ----------------

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct Gateway {
    pub(crate) name: String,
    pub(crate) address: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct Location {
    pub(crate) id: i64,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) shortname: String,
    #[serde(default)]
    pub(crate) is_best: bool,
    #[serde(default)]
    pub(crate) gateways: Vec<Gateway>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(crate) struct ProfileInfo {
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) data_usage: i64,
    #[serde(default)]
    pub(crate) data_limit: i64,
    #[serde(default)]
    pub(crate) expiration_at: String,
}

static HTTP_AGENT: OnceLock<ureq::Agent> = OnceLock::new();

pub(crate) fn http_agent() -> &'static ureq::Agent {
    HTTP_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout(Duration::from_secs(25))
            .build()
    })
}

fn trunc_log(s: &str, max: usize) -> String {
    let single = s.replace('\r', "").replace('\n', " ");
    if single.chars().count() <= max {
        single
    } else {
        let cut: String = single.chars().take(max).collect();
        format!("{cut}...({}b)", s.len())
    }
}

pub(crate) fn api_json(method: &str, path_with_query: &str) -> Result<Value, String> {
    let (token, hwid) = auth_headers()?;
    let url = format!("{API_BASE}{path_with_query}");
    log_line(&format!(
        "HTTP -> {method} {url} | UA={UA} | X-Access-Key={token} | X-HWID={hwid}"
    ));
    let resp = http_agent()
        .request(method, &url)
        .set("User-Agent", UA)
        .set("X-Access-Key", &token)
        .set("X-HWID", &hwid)
        .set("Accept", "application/json")
        .call()
        .map_err(|e| match e {
            ureq::Error::Status(c, r) => {
                let body = r.into_string().unwrap_or_default();
                log_line(&format!(
                    "HTTP <- {c} {path_with_query} | body={}",
                    trunc_log(&body, 1500)
                ));
                format!("HTTP {c} for {path_with_query}: {body}")
            }
            other => {
                let msg = format!("network error ({path_with_query}): {other}");
                log_line(&format!("HTTP <- ERR {msg}"));
                msg
            }
        })?;
    let status = resp.status();
    let body = resp
        .into_string()
        .map_err(|e| format!("read error ({path_with_query}): {e}"))?;
    log_line(&format!(
        "HTTP <- {status} {path_with_query} | body={}",
        trunc_log(&body, 1500)
    ));
    if body.trim().is_empty() {
        Ok(json!({}))
    } else {
        serde_json::from_str(&body)
            .map_err(|e| format!("bad JSON from {path_with_query}: {e}"))
    }
}

pub(crate) fn fetch_locations() -> Result<Vec<Location>, String> {
    let v = api_json("GET", "/public/connection/list")?;
    let locs: Vec<Location> =
        serde_json::from_value(v.clone()).map_err(|e| format!("parse locations: {e}"))?;
    let _ = write_atomic(
        &locations_cache_file(),
        serde_json::to_string(&v).unwrap_or_default().as_bytes(),
    );
    Ok(locs)
}

pub(crate) fn load_cached_locations() -> Vec<Location> {
    fs::read_to_string(locations_cache_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(crate) fn resolve_gate_name(gate_id: i64, backend_gate_name: Option<&str>) -> String {
    if let Some(loc) = load_cached_locations().into_iter().find(|l| l.id == gate_id) {
        return loc.name;
    }
    match backend_gate_name {
        Some(n) if !n.is_empty() && n != "gate" => n.to_string(),
        _ => format!("Gate #{gate_id}"),
    }
}

pub(crate) fn fetch_profile() -> Result<ProfileInfo, String> {
    let v = api_json("GET", "/public/subscription/profile")?;
    serde_json::from_value(v).map_err(|e| format!("parse profile: {e}"))
}

// ---------------- rule-set caching & config merge ----------------

fn fnv1a64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

pub(crate) fn cached_rule_sets(rule_sets: Value) -> Value {
    let Value::Array(sets) = rule_sets else {
        return json!([]);
    };
    let mut out = Vec::with_capacity(sets.len());
    for rs in sets {
        let tag = rs.get("tag").and_then(|t| t.as_str()).unwrap_or("");
        let url = rs.get("url").and_then(|u| u.as_str()).unwrap_or("");
        let fmt = rs.get("format").and_then(|f| f.as_str()).unwrap_or("");
        let rtype = rs.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if rtype != "remote" || fmt != "binary" || url.is_empty() || tag.is_empty() {
            out.push(rs);
            continue;
        }
        let file = cache_dir().join(format!("{tag}-{:016x}.srs", fnv1a64(url)));
        let fresh = fs::metadata(&file)
            .ok()
            .filter(|m| m.len() > 0)
            .and_then(|m| m.modified().ok())
            .and_then(|mt| SystemTime::now().duration_since(mt).ok())
            .map(|age| age.as_secs() < RULE_SET_TTL_SECS)
            .unwrap_or(false);

        if fresh {
            out.push(json!({
                "type": "local",
                "tag": tag,
                "format": "binary",
                "path": file.to_string_lossy(),
            }));
            continue;
        }

        let downloaded = http_agent()
            .get(url)
            .set("User-Agent", UA)
            .call()
            .ok()
            .and_then(|resp| {
                let mut body = Vec::new();
                resp.into_reader().take(8 * 1024 * 1024).read_to_end(&mut body).ok()?;
                if body.len() >= 8 * 1024 * 1024 || body.is_empty() {
                    return None;
                }
                write_atomic(&file, &body).ok()?;
                Some(())
            });

        if downloaded.is_some() || file.exists() {
            out.push(json!({
                "type": "local",
                "tag": tag,
                "format": "binary",
                "path": file.to_string_lossy(),
            }));
        } else {
            out.push(rs);
        }
    }
    json!(out)
}

pub(crate) fn merge_config(
    backend_cfg: &Value,
    tun: bool,
    settings: &Settings,
    mixed_port: u16,
    clash_port: u16,
) -> Result<Value, String> {
    let raw_outbounds = backend_cfg
        .get("outbounds")
        .and_then(|o| o.as_array())
        .ok_or_else(|| "backend config missing outbounds".to_string())?;

    let mut outbounds: Vec<Value> = raw_outbounds
        .iter()
        .filter(|o| o.get("type").and_then(|t| t.as_str()) != Some("dns"))
        .cloned()
        .map(|mut o| {
            let t = o.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(t, "direct" | "block" | "dns" | "") {
                if let Some(obj) = o.as_object_mut() {
                    obj.entry("connect_timeout").or_insert_with(|| json!("5s"));
                    obj.entry("tcp_keep_alive").or_insert_with(|| json!("15s"));
                    obj.entry("tcp_keep_alive_interval")
                        .or_insert_with(|| json!("15s"));
                }
            }
            o
        })
        .collect();

    let proxy_tag = outbounds
        .iter()
        .find(|o| !matches!(o.get("type").and_then(|t| t.as_str()), Some("direct" | "block" | "dns")))
        .and_then(|o| o.get("tag").and_then(|t| t.as_str()))
        .map(str::to_string)
        .ok_or_else(|| "backend config has no proxy outbound".to_string())?;

    if !outbounds.iter().any(|o| o.get("tag").and_then(|t| t.as_str()) == Some("direct")) {
        outbounds.push(json!({"type": "direct", "tag": "direct"}));
    }

    let raw_sets = backend_cfg
        .get("route")
        .and_then(|r| r.get("rule_set"))
        .cloned()
        .unwrap_or_else(|| json!([]));
    let rule_sets = cached_rule_sets(raw_sets);
    let set_tags: Vec<String> = rule_sets
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|s| s.get("tag").and_then(|t| t.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let has_geoip = set_tags.iter().any(|t| t == "geoip");
    let has_geosite = set_tags.iter().any(|t| t == "geosite");

    let mut inbounds = vec![json!({
        "type": "mixed",
        "tag": "mixed-in",
        "listen": "127.0.0.1",
        "listen_port": mixed_port
    })];
    if tun {
        #[cfg(windows)]
        let (mtu, stack) = (1400, "mixed");
        #[cfg(unix)]
        let (mtu, stack) = (1500, "system");
        inbounds.push(json!({
            "type": "tun",
            "tag": "tun-in",
            "interface_name": "faygo0",
            "address": ["172.19.5.1/28"],
            "mtu": mtu,
            "auto_route": true,
            "strict_route": false,
            "stack": stack
        }));
    }

    let proxy_dns = settings
        .dns
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("1.1.1.1");
    let routing_mode = settings.routing_mode();

    let mut route_rules = vec![
        json!({"action": "sniff"}),
        json!({"protocol": "dns", "action": "hijack-dns"}),
    ];
    let mut bypass_tags = Vec::new();
    if has_geoip {
        bypass_tags.push("geoip");
    }
    if has_geosite {
        bypass_tags.push("geosite");
    }
    let route_final = match routing_mode {
        "strict" => proxy_tag.as_str(),
        "direct" => {
            route_rules.push(json!({"outbound": "direct"}));
            "direct"
        }
        _ => {
            if !bypass_tags.is_empty() {
                route_rules.push(json!({"outbound": "direct", "rule_set": bypass_tags}));
            }
            proxy_tag.as_str()
        }
    };

    let dns_rules = if routing_mode == "bypass" && has_geosite {
        json!([{"rule_set": "geosite", "server": "local"}])
    } else {
        json!([])
    };
    let dns_final = if routing_mode == "direct" { "local" } else { "proxy" };

    let mut route_obj = serde_json::Map::new();
    route_obj.insert("rules".into(), json!(route_rules));
    route_obj.insert("rule_set".into(), rule_sets);
    route_obj.insert("final".into(), json!(route_final));
    route_obj.insert("auto_detect_interface".into(), json!(true));
    route_obj.insert("default_domain_resolver".into(), json!(dns_final));
    #[cfg(unix)]
    route_obj.insert("default_mark".into(), json!(KS_MARK));

    Ok(json!({
        "log": {
            "level": if cfg!(windows) { "info" } else { "warn" },
            "timestamp": true,
            "output": logs_dir().join("sing-box.log").to_string_lossy().to_string()
        },
        "experimental": {
            "clash_api": {
                "external_controller": format!("127.0.0.1:{clash_port}")
            }
        },
        "dns": {
            "servers": [
                {"tag": "proxy", "type": "udp", "server": proxy_dns, "detour": proxy_tag},
                {"tag": "local", "type": "local"}
            ],
            "rules": dns_rules,
            "final": dns_final,
            "strategy": "ipv4_only",
            "independent_cache": true
        },
        "inbounds": inbounds,
        "outbounds": outbounds,
        "route": Value::Object(route_obj)
    }))
}

pub(crate) fn extract_entry_ip(backend_cfg: &Value) -> Option<String> {
    backend_cfg
        .get("outbounds")
        .and_then(|o| o.as_array())
        .and_then(|arr| {
            arr.iter().find_map(|o| {
                let t = o.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if matches!(t, "direct" | "block" | "dns") {
                    return None;
                }
                o.get("server").and_then(|s| s.as_str()).map(String::from)
            })
        })
}

pub(crate) fn extract_proxy_tag(cfg: &Value) -> String {
    cfg.get("outbounds")
        .and_then(|o| o.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|o| !matches!(o.get("type").and_then(|t| t.as_str()), Some("direct" | "block" | "dns")))
                .and_then(|o| o.get("tag").and_then(|t| t.as_str()))
        })
        .unwrap_or("proxy")
        .to_string()
}

// ---------------- core binary, resolvectl shim, and engine ----------------

pub(crate) fn find_core() -> Result<PathBuf, String> {
    if let Ok(s) = fs::read_to_string(config_dir().join("config.json")) {
        if let Some(c) = serde_json::from_str::<Value>(&s)
            .ok()
            .and_then(|v| v.get("core").and_then(|c| c.as_str()).map(String::from))
        {
            let p = PathBuf::from(&c);
            if p.is_file() {
                return Ok(p);
            }
            return Err(format!("core binary in config.json not found: {c}"));
        }
    }
    let core_name = if cfg!(windows) { "sing-box.exe" } else { "sing-box" };
    #[cfg(windows)]
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join(core_name);
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(core_name);
            if cand.is_file() {
                return Ok(cand);
            }
        }
    }
    #[cfg(unix)]
    let fixed_list = [
        home().join(".local/bin/sing-box"),
        PathBuf::from("/opt/happ/bin/tun/sing-box"),
        PathBuf::from("/usr/bin/sing-box"),
    ];
    #[cfg(windows)]
    let fixed_list = [
        data_dir().join("sing-box.exe"),
        data_dir().join("bin").join("sing-box.exe"),
    ];
    for fixed in fixed_list {
        if fixed.is_file() {
            return Ok(fixed);
        }
    }
    #[cfg(windows)]
    {
        return ensure_embedded_core();
    }
    #[cfg(unix)]
    Err(format!("{core_name} not found in PATH or standard locations"))
}

fn ensure_resolvectl_shim() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        return None;
    }
    #[cfg(unix)]
    {
        let bin_dir = data_dir().join("bin");
        fs::create_dir_all(&bin_dir).ok()?;
        let shim = bin_dir.join("resolvectl");
        if !shim.exists() {
            fs::write(&shim, "#!/bin/sh\nexit 0\n").ok()?;
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&shim, fs::Permissions::from_mode(0o755));
        }
        Some(bin_dir)
    }
}

pub(crate) fn pick_free_port(preferred: Option<u16>) -> u16 {
    if let Some(p) = preferred {
        if TcpListener::bind(("127.0.0.1", p)).is_ok() {
            return p;
        }
    }
    TcpListener::bind(("127.0.0.1", 0))
        .ok()
        .and_then(|l| l.local_addr().ok())
        .map(|a| a.port())
        .unwrap_or(DEFAULT_MIXED_PORT)
}

fn port_open(port: u16) -> bool {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok()
}

pub(crate) fn probe_tcp_ms(host: &str, port: u16) -> Option<u32> {
    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    let start = std::time::Instant::now();
    TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).ok()?;
    Some(start.elapsed().as_millis().max(1) as u32)
}

pub(crate) fn read_tail(path: &Path, n: usize) -> Vec<String> {
    let Ok(body) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut lines: Vec<String> = body.lines().map(String::from).collect();
    if lines.len() > n {
        lines = lines.split_off(lines.len() - n);
    }
    lines
}

pub(crate) fn stop_existing_engine(st: &RuntimeState, profile_path: &Path) {
    let Some(pid) = st.pid else { return };
    if !engine_alive(pid, st.proc_start_ticks, profile_path) {
        return;
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if !engine_alive(pid, st.proc_start_ticks, profile_path) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
        std::thread::sleep(Duration::from_millis(150));
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        std::thread::sleep(Duration::from_millis(150));
    }
}

pub(crate) struct Engine {
    pub(crate) child: Child,
    pub(crate) pid: u32,
    pub(crate) start_ticks: u64,
}

impl Engine {
    pub(crate) fn start(
        profile_path: &Path,
        tun: bool,
        mixed_port: u16,
        clash_port: u16,
    ) -> Result<Self, String> {
        let core = find_core()?;
        log_line(&format!(
            "engine start: core={} profile={} tun={} mixed={} clash={}",
            core.display(),
            profile_path.display(),
            tun,
            mixed_port,
            clash_port
        ));
        let mut check_cmd = Command::new(&core);
        check_cmd.args(["check", "-c"]).arg(profile_path);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            check_cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let check = check_cmd
            .output()
            .map_err(|e| format!("sing-box check failed: {e}"))?;
        if !check.status.success() {
            let err = String::from_utf8_lossy(&check.stderr).trim().to_string();
            return Err(format!("invalid sing-box config: {err}"));
        }

        let _ = fs::create_dir_all(logs_dir());
        let sb_log = logs_dir().join("sing-box.log");
        if fs::metadata(&sb_log).map(|m| m.len()).unwrap_or(0) > 0 {
            let old = logs_dir().join("sing-box.log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&sb_log, &old);
        }
        let stderr_path = logs_dir().join("sing-box.stderr");
        let stderr_file = fs::File::create(&stderr_path)
            .map_err(|e| format!("open {}: {e}", stderr_path.display()))?;
        let stdout_file = stderr_file
            .try_clone()
            .map_err(|e| format!("clone stderr fd: {e}"))?;

        let mut cmd = Command::new(&core);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Some(shim_dir) = ensure_resolvectl_shim() {
            let cur_path = std::env::var("PATH").unwrap_or_default();
            let new_path = if cur_path.is_empty() {
                shim_dir.to_string_lossy().into_owned()
            } else {
                format!("{}:{cur_path}", shim_dir.display())
            };
            cmd.env("PATH", new_path);
        }
        let mut child = cmd
            .arg("run")
            .arg("-c")
            .arg(profile_path)
            .stdout(Stdio::from(stdout_file))
            .stderr(Stdio::from(stderr_file))
            .spawn()
            .map_err(|e| format!("spawn sing-box failed: {e}"))?;

        let pid = child.id();
        #[cfg(windows)]
        let wait_secs = 20;
        #[cfg(unix)]
        let wait_secs = 8;
        let deadline = std::time::Instant::now() + Duration::from_secs(wait_secs);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let tail = read_tail(&stderr_path, 8).join(" | ");
                return Err(if tail.is_empty() {
                    format!("sing-box exited early ({status})")
                } else {
                    format!("sing-box exited ({status}): {tail}")
                });
            }
            #[cfg(unix)]
            let tun_ok = !tun || Path::new("/sys/class/net/faygo0").exists();
            #[cfg(windows)]
            let tun_ok = true;
            if tun_ok && port_open(mixed_port) && port_open(clash_port) {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let tail = read_tail(&stderr_path, 8).join(" | ");
                return Err(if tail.is_empty() {
                    "sing-box timed out waiting for TUN/ports".into()
                } else {
                    format!("sing-box startup timeout: {tail}")
                });
            }
            std::thread::sleep(Duration::from_millis(120));
        }

        let start_ticks = proc_start_ticks(pid).unwrap_or(0);
        Ok(Self {
            child,
            pid,
            start_ticks,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_header_token_and_hwid_syntax() {
        assert_eq!(
            validate_header_token("  11111111-2222-3333-4444-555555555555  ").unwrap(),
            "11111111-2222-3333-4444-555555555555"
        );
        assert!(validate_header_token("").is_err());
        assert!(validate_header_token("bad key with space").is_err());
        assert_eq!(validate_header_hwid("   ").unwrap(), None);
        assert_eq!(
            validate_header_hwid("mamu-razraba-ebal-vibecodera-sdelau-port-na-linux").unwrap(),
            Some("mamu-razraba-ebal-vibecodera-sdelau-port-na-linux".to_string())
        );
        assert!(validate_header_hwid("bad\nhwid").is_err());
    }

    #[test]
    fn merge_config_validates_outbounds_and_bypass_dns() {
        let backend = json!({
            "outbounds": [
                {"type": "vless", "tag": "proxy", "server": "1.2.3.4"},
                {"type": "direct", "tag": "direct"}
            ],
            "route": {
                "rule_set": [
                    {"type": "local", "tag": "geoip", "format": "binary", "path": "/tmp/geoip.srs"},
                    {"type": "local", "tag": "geosite", "format": "binary", "path": "/tmp/geosite.srs"}
                ]
            }
        });
        let settings = Settings {
            dns: Some("1.1.1.1".into()),
            kill_switch: false,
            ks_block_lan: false,
            ks_strict_dns: false,
            always_on: false,
            routing: Some("bypass".into()),
            last_gate: Some(2),
            win_tun: None,
            ..Settings::default()
        };
        let cfg = merge_config(&backend, true, &settings, 2080, 19090).unwrap();
        assert_eq!(cfg["dns"]["final"], "proxy");
        assert_eq!(cfg["dns"]["rules"][0]["server"], "local");
        assert_eq!(cfg["dns"]["servers"][0]["detour"], "proxy");
        assert_eq!(cfg["route"]["final"], "proxy");
        #[cfg(unix)]
        assert_eq!(cfg["route"]["default_mark"], KS_MARK);
        assert_eq!(cfg["experimental"]["clash_api"]["external_controller"], "127.0.0.1:19090");
        assert_eq!(cfg["inbounds"][1]["type"], "tun");
        assert_eq!(cfg["inbounds"][1]["address"], json!(["172.19.5.1/28"]));
    }

    #[test]
    fn ks_plan_render_is_bounded_and_starts_with_lan() {
        let mut plan = KsPlan {
            allow_lan: true,
            ..Default::default()
        };
        plan.vpn.insert("1.2.3.4".parse().unwrap());
        plan.ctl.insert("185.65.148.47".parse().unwrap());
        plan.dns.insert("8.8.8.8".parse().unwrap());
        let out = plan.render();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.first().copied(), Some("lan 1"));
        assert!(lines.contains(&"vpn 1.2.3.4"));
        assert!(lines.contains(&"ctl 185.65.148.47"));
        assert!(lines.contains(&"dns 8.8.8.8"));
        assert!(lines.len() <= 64);
    }

    #[test]
    fn merge_config_skips_missing_rule_sets() {
        let backend = json!({
            "outbounds": [{"type": "vless", "tag": "vless-out", "server": "1.2.3.4"}]
        });
        let settings = Settings::default();
        let cfg = merge_config(&backend, false, &settings, 2080, 19090).unwrap();
        assert_eq!(cfg["dns"]["rules"], json!([]));
        assert_eq!(cfg["route"]["final"], "vless-out");
    }

    #[test]
    fn proc_start_ticks_self_nonzero() {
        let pid = std::process::id();
        assert!(proc_start_ticks(pid).is_some());
    }
}

// ---------------- health probes (clash_api + exit IP) ----------------

fn decode_chunked(body: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(body.len());
    let mut pos = 0usize;
    while pos < body.len() {
        let line_rel = body[pos..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or_else(|| "malformed chunked header".to_string())?;
        let size_line = std::str::from_utf8(&body[pos..pos + line_rel])
            .map_err(|e| format!("chunked utf8: {e}"))?;
        let hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(hex, 16)
            .map_err(|e| format!("chunked size '{hex}': {e}"))?;
        pos += line_rel + 2;
        if size == 0 {
            return Ok(out);
        }
        if pos + size + 2 > body.len() {
            return Err("truncated chunked body".to_string());
        }
        out.extend_from_slice(&body[pos..pos + size]);
        pos += size + 2;
    }
    Err("missing zero-length terminating chunk".to_string())
}

fn parse_http_json_response(raw: &[u8]) -> Result<Value, String> {
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| "malformed clash_api HTTP response".to_string())?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|e| format!("clash_api head: {e}"))?;
    let body_raw = &raw[split + 4..];
    let code: u16 = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let is_chunked = head.lines().any(|l| {
        if let Some((k, v)) = l.split_once(':') {
            k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
        } else {
            false
        }
    });
    let decoded;
    let body_bytes = if is_chunked {
        decoded = decode_chunked(body_raw)?;
        decoded.as_slice()
    } else {
        body_raw
    };
    let body_str = std::str::from_utf8(body_bytes).map_err(|e| format!("clash_api utf8: {e}"))?;
    if !(200..300).contains(&code) {
        return Err(format!("clash_api HTTP {code}: {}", body_str.trim()));
    }
    serde_json::from_str(body_str.trim()).map_err(|e| format!("clash_api JSON: {e}"))
}

fn http_get_local(port: u16, path: &str, timeout: Duration) -> Result<Value, String> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(800))
        .map_err(|e| format!("clash_api connect: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).map_err(|e| e.to_string())?;
    parse_http_json_response(&raw)
}

#[cfg(test)]
mod http_tests {
    use super::parse_http_json_response;

    #[test]
    fn parses_chunked_clash_api_response() {
        let chunk1 = br#"{"downloadTotal":12117464,"#;
        let chunk2 = br#""uploadTotal":164048551}"#;
        let mut raw = Vec::new();
        raw.extend_from_slice(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n",
        );
        raw.extend_from_slice(format!("{:x}\r\n", chunk1.len()).as_bytes());
        raw.extend_from_slice(chunk1);
        raw.extend_from_slice(b"\r\n");
        raw.extend_from_slice(format!("{:x}\r\n", chunk2.len()).as_bytes());
        raw.extend_from_slice(chunk2);
        raw.extend_from_slice(b"\r\n0\r\n\r\n");

        let v = parse_http_json_response(&raw).expect("chunked JSON should parse");
        assert_eq!(v["downloadTotal"].as_u64(), Some(12117464));
        assert_eq!(v["uploadTotal"].as_u64(), Some(164048551));
    }

    #[test]
    fn parses_plain_clash_api_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"delay\":102}";
        let v = parse_http_json_response(raw).expect("plain JSON should parse");
        assert_eq!(v["delay"].as_u64(), Some(102));
    }
}

pub(crate) fn probe_delay(clash_port: u16, proxy_tag: &str) -> Result<u32, String> {
    let urls = [
        "https%3A%2F%2Fcp.cloudflare.com%2Fgenerate_204",
        "http%3A%2F%2Fconnectivitycheck.gstatic.com%2Fgenerate_204",
    ];
    let mut last_err = String::from("probe failed");
    for u in urls {
        let path = format!("/proxies/{proxy_tag}/delay?timeout=5000&url={u}");
        match http_get_local(clash_port, &path, Duration::from_millis(6000)) {
            Ok(v) => {
                if let Some(d) = v.get("delay").and_then(|d| d.as_u64()) {
                    return Ok(d as u32);
                }
                last_err = v
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("delay missing")
                    .to_string();
            }
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

pub(crate) fn fetch_traffic(clash_port: u16) -> Option<(u64, u64)> {
    let v = http_get_local(clash_port, "/connections", Duration::from_secs(2)).ok()?;
    let rx = v.get("downloadTotal").and_then(|n| n.as_u64()).unwrap_or(0);
    let tx = v.get("uploadTotal").and_then(|n| n.as_u64()).unwrap_or(0);
    Some((rx, tx))
}

pub(crate) fn fetch_exit_ip(mixed_port: u16) -> Option<String> {
    let addr: SocketAddr = ([127, 0, 0, 1], mixed_port).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(4)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let req = "GET http://api.ipify.org/ HTTP/1.1\r\nHost: api.ipify.org\r\nConnection: close\r\n\r\n";
    stream.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    stream.read_to_string(&mut raw).ok()?;
    let (head, body) = raw.split_once("\r\n\r\n")?;
    let status_ok = head
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .map(|c| c == "200")
        .unwrap_or(false);
    if !status_ok {
        return None;
    }
    let ip = body.trim();
    ip.parse::<IpAddr>().ok().map(|parsed| parsed.to_string())
}

// ---------------- kill switch (nftables via root helper) ----------------

pub(crate) const KS_HELPER: &str = "/usr/local/libexec/faygo-killswitch";
pub(crate) const KS_MARKER: &str = "/run/faygo-killswitch.armed";
pub(crate) const KS_MARK: u32 = 0x6667;
const SUDO: &str = "/usr/sbin/sudo";
const PKEXEC: &str = "/usr/sbin/pkexec";
const API_HOST: &str = "faygoconnect.com";
const API_SEED_IPS: &[&str] = &["185.65.148.47"];
pub(crate) const KS_HELPER_SH: &str = include_str!("../packaging/faygo-killswitch.sh");
pub(crate) const KS_INSTALL_SH: &str = include_str!("../packaging/ks-install.sh");
pub(crate) const KS_UNINSTALL_SH: &str = include_str!("../packaging/ks-uninstall.sh");

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KsAvail {
    Ready,
    NotInstalled,
    NotAuthorized,
    Insecure,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case")]
pub(crate) enum KsStatus {
    Disabled { avail: KsAvail },
    Unavailable { avail: KsAvail },
    Standby,
    Armed,
    Blocking { since: u64 },
    Error { message: String },
    Orphaned,
}

pub(crate) fn ks_availability() -> KsAvail {
    #[cfg(windows)]
    {
        return KsAvail::NotInstalled;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        for p in [KS_HELPER, "/usr/local/libexec"] {
            match fs::metadata(p) {
                Err(_) if p == KS_HELPER => return KsAvail::NotInstalled,
                Ok(m) if m.uid() != 0 || m.mode() & 0o022 != 0 => return KsAvail::Insecure,
                _ => {}
            }
        }
        let ok = Command::new(SUDO)
            .args(["-n", "-l", KS_HELPER, "status"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            KsAvail::Ready
        } else {
            KsAvail::NotAuthorized
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct KsPlan {
    pub(crate) vpn: BTreeSet<IpAddr>,
    pub(crate) ctl: BTreeSet<IpAddr>,
    pub(crate) dns: BTreeSet<IpAddr>,
    pub(crate) allow_lan: bool,
}

impl KsPlan {
    pub(crate) fn render(&self) -> String {
        let mut s = format!("lan {}\n", self.allow_lan as u8);
        for (k, set) in [("vpn", &self.vpn), ("ctl", &self.ctl), ("dns", &self.dns)] {
            for ip in set.iter().take(20) {
                s.push_str(&format!("{k} {ip}\n"));
            }
        }
        s
    }
}

fn ks_helper(verb: &str, stdin: Option<&str>) -> Result<String, String> {
    #[cfg(windows)]
    {
        let _ = (verb, stdin);
        return Err("kill switch is only supported on Linux".into());
    }
    #[cfg(unix)]
    {
        let mut child = Command::new(SUDO)
            .args(["-n", KS_HELPER, verb])
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("sudo: {e}"))?;
        if let (Some(body), Some(mut si)) = (stdin, child.stdin.take()) {
            si.write_all(body.as_bytes())
                .map_err(|e| format!("helper stdin: {e}"))?;
        }
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(format!(
                "kill switch {verb}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

pub(crate) fn ks_apply(p: &KsPlan) -> Result<(), String> {
    ks_helper("enable", Some(&p.render())).map(drop)
}

pub(crate) fn ks_disable() -> Result<(), String> {
    #[cfg(windows)]
    {
        return Ok(());
    }
    #[cfg(unix)]
    ks_helper("disable", None).map(drop)
}

pub(crate) fn ks_is_armed() -> Result<bool, String> {
    #[cfg(windows)]
    {
        return Ok(false);
    }
    #[cfg(unix)]
    ks_helper("status", None).map(|s| s == "armed")
}

pub(crate) fn ks_marker_present() -> bool {
    #[cfg(windows)]
    {
        return false;
    }
    #[cfg(unix)]
    Path::new(KS_MARKER).exists()
}

pub(crate) enum Elevate {
    Pkexec,
    Sudo,
}

fn run_elevated(how: Elevate, script: &str, stdin: &str) -> Result<(), String> {
    let bin = match how {
        Elevate::Pkexec => PKEXEC,
        Elevate::Sudo => SUDO,
    };
    let mut child = Command::new(bin)
        .args(["/bin/sh", "-c", script, "faygo-ks"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{bin}: {e}"))?;
    child
        .stdin
        .take()
        .ok_or_else(|| "no stdin".to_string())?
        .write_all(stdin.as_bytes())
        .map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    match (out.status.success(), out.status.code()) {
        (true, _) => Ok(()),
        (_, Some(126)) => Err("authorization cancelled".into()),
        (_, Some(127)) => Err("no polkit agent — run `faygo kill-switch install` in a terminal".into()),
        _ => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}

pub(crate) fn ks_install(how: Elevate) -> Result<(), String> {
    run_elevated(how, KS_INSTALL_SH, KS_HELPER_SH)
}

pub(crate) fn ks_uninstall(how: Elevate) -> Result<(), String> {
    run_elevated(how, KS_UNINSTALL_SH, "")
}

pub(crate) fn resolve_ips(host: &str) -> Vec<IpAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![ip];
    }
    (host, 443)
        .to_socket_addrs()
        .map(|it| it.map(|a| a.ip()).collect())
        .unwrap_or_default()
}

pub(crate) fn system_dns_servers() -> Vec<IpAddr> {
    for f in ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"] {
        let v: Vec<IpAddr> = fs::read_to_string(f)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().strip_prefix("nameserver"))
            .filter_map(|r| r.trim().split('%').next()?.parse().ok())
            .filter(|ip: &IpAddr| !ip.is_loopback())
            .collect();
        if !v.is_empty() {
            return v;
        }
    }
    Vec::new()
}

pub(crate) fn extract_proxy_servers(cfg: &Value) -> Vec<String> {
    cfg.get("outbounds")
        .and_then(|o| o.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|o| {
                    !matches!(
                        o.get("type").and_then(|t| t.as_str()),
                        Some("direct" | "block" | "dns" | "selector" | "urltest")
                    )
                })
                .filter_map(|o| o.get("server").and_then(|s| s.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub(crate) struct KsPins {
    pub(crate) api: Vec<IpAddr>,
    pub(crate) gates: BTreeMap<String, Vec<IpAddr>>,
}

impl KsPins {
    fn path() -> PathBuf {
        state_dir().join("ks_pins.json")
    }
    pub(crate) fn load() -> Self {
        fs::read_to_string(Self::path())
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
    fn save(&self) {
        let _ = write_atomic(&Self::path(), serde_json::to_vec(self).unwrap_or_default().as_slice());
    }
    pub(crate) fn refresh_api() {
        let ips = resolve_ips(API_HOST);
        if !ips.is_empty() {
            let mut p = Self::load();
            p.api = ips;
            p.save();
        }
    }
    pub(crate) fn record_gate(gate_id: i64, ips: &[IpAddr]) {
        if ips.is_empty() {
            return;
        }
        let mut p = Self::load();
        p.gates.insert(gate_id.to_string(), ips.to_vec());
        p.save();
    }
}

pub(crate) fn ks_plan(gate_id: i64, fresh_vpn: &[IpAddr], s: &Settings) -> KsPlan {
    let pins = KsPins::load();
    let mut p = KsPlan {
        allow_lan: !s.ks_block_lan,
        ..Default::default()
    };
    p.vpn.extend(fresh_vpn.iter().copied());
    p.vpn
        .extend(pins.gates.get(&gate_id.to_string()).into_iter().flatten().copied());
    p.ctl.extend(pins.api.iter().copied());
    if p.ctl.is_empty() {
        p.ctl
            .extend(API_SEED_IPS.iter().filter_map(|s| s.parse::<IpAddr>().ok()));
    }
    if !s.ks_strict_dns {
        p.dns.extend(system_dns_servers());
    }
    p
}

// ---------------- diagnostic log reporting ----------------

const REPORT_COOLDOWN_SECS: u64 = 120;
const REPORT_MAX_BYTES: usize = 5800;

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct PendingReport {
    reason: String,
    report: String,
    created_at: u64,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct ReportMeta {
    last_sent_at: u64,
    last_queued_at: u64,
}

fn pending_report_file() -> PathBuf {
    state_dir().join("pending_report.json")
}

fn report_meta_file() -> PathBuf {
    state_dir().join("report_meta.json")
}

fn load_report_meta() -> ReportMeta {
    fs::read_to_string(report_meta_file())
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_report_meta(meta: &ReportMeta) {
    if let Ok(b) = serde_json::to_vec(meta) {
        let _ = write_atomic(&report_meta_file(), &b);
    }
}

pub(crate) fn mask_token(tok: &str) -> String {
    let t = tok.trim();
    if t.is_empty() {
        "(none)".to_string()
    } else if t.len() > 11 {
        format!("{}..{} (len={})", &t[..4], &t[t.len() - 4..], t.len())
    } else {
        format!("*** (len={})", t.len())
    }
}

pub(crate) fn redact_secrets(text: &str, token: Option<&str>) -> String {
    let Some(tok) = token.map(str::trim).filter(|s| !s.is_empty()) else {
        return text.to_string();
    };
    text.replace(tok, &mask_token(tok))
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes.saturating_sub(24);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n...(truncated {}b)", &s[..end], s.len())
}

pub(crate) fn build_diagnostic_report(reason: &str) -> String {
    let a = auth_load();
    let raw_tok = a.token.clone().or_else(|| std::env::var("FAYGO_TOKEN").ok());
    let masked_tok = raw_tok.as_deref().map(mask_token).unwrap_or_else(|| "(none)".into());
    let hw = a.hwid.unwrap_or_else(default_hwid);
    let st = Settings::load();
    let os_name = std::env::consts::OS;
    #[cfg(windows)]
    let elev = win_is_elevated();
    #[cfg(unix)]
    let elev = libc_is_root_hint();

    let mut out = Vec::new();
    out.push("--- client state ---".to_string());
    out.push(format!(
        "v{} | os={} | elevated={} | tun={} | routing={} | reason={} | key={} | X-HWID={}",
        env!("CARGO_PKG_VERSION"),
        os_name,
        elev,
        st.use_tun(),
        st.routing_mode(),
        reason,
        masked_tok,
        hw
    ));

    let diag_log = read_tail(&logs_dir().join("diag.log"), 15);
    if !diag_log.is_empty() {
        out.push("--- net diag ---".into());
        for line in diag_log {
            out.push(redact_secrets(&line, raw_tok.as_deref()));
        }
    }

    let sb_probe = read_tail(&logs_dir().join("sandbox.log"), 15);
    if !sb_probe.is_empty() {
        out.push("--- sandbox ---".into());
        for line in sb_probe {
            out.push(redact_secrets(&line, raw_tok.as_deref()));
        }
    }

    let fg_log = read_tail(&logs_dir().join("faygo.log"), 25);
    if !fg_log.is_empty() {
        out.push("--- faygo log ---".into());
        for line in fg_log {
            out.push(redact_secrets(&line, raw_tok.as_deref()));
        }
    }
    let sb_err = read_tail(&logs_dir().join("sing-box.stderr"), 15);
    if !sb_err.is_empty() {
        out.push("--- sing-box stderr ---".into());
        out.extend(sb_err);
    }
    let sb_log = read_tail(&logs_dir().join("sing-box.log"), 30);
    if !sb_log.is_empty() {
        out.push("--- sing-box log ---".into());
        out.extend(sb_log);
    }
    truncate_utf8(&out.join("\n"), REPORT_MAX_BYTES)
}

fn core_version_line(bin: &Path) -> String {
    let mut cmd = Command::new(bin);
    cmd.arg("version");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    match cmd.output() {
        Ok(out) => {
            let txt = String::from_utf8_lossy(&out.stdout);
            let first = txt.lines().find(|l| !l.trim().is_empty()).unwrap_or("?");
            let err = String::from_utf8_lossy(&out.stderr);
            if out.status.success() {
                first.trim().to_string()
            } else {
                format!("exit={:?} {}", out.status.code(), trunc_log(err.trim(), 80))
            }
        }
        Err(e) => format!("exec err: {e}"),
    }
}

/// Runs a non-invasive network + core diagnostic sweep (core binary, DNS, API, all gate TCP:443),
/// persists a masked snapshot to `logs_dir()/diag.log`, and returns the formatted report section.
pub(crate) fn run_network_diagnostics() -> String {
    let raw_tok = auth_load()
        .token
        .or_else(|| std::env::var("FAYGO_TOKEN").ok());
    let st = Settings::load();
    let mut lines = Vec::new();
    lines.push(format!("ts={} os={} ver={}", unix_now(), std::env::consts::OS, env!("CARGO_PKG_VERSION")));

    match find_core() {
        Ok(bin) => {
            let ver = core_version_line(&bin);
            #[cfg(windows)]
            let wintun = bin.parent().map(|d| d.join("wintun.dll").is_file()).unwrap_or(false);
            #[cfg(unix)]
            let wintun = true;
            lines.push(format!("core=ok path={} ver=\"{}\" wintun={}", bin.display(), ver, wintun));
        }
        Err(e) => lines.push(format!("core=ERR {}", trunc_log(&e, 120))),
    }

    let sys_dns: Vec<String> = system_dns_servers().into_iter().map(|ip| ip.to_string()).collect();
    lines.push(format!(
        "sys_dns=[{}]",
        if sys_dns.is_empty() { "none".into() } else { sys_dns.join(", ") }
    ));

    let dns_checks: Vec<String> = ["faygoconnect.com", "www.youtube.com", "discord.com"]
        .into_iter()
        .map(|host| {
            let t0 = std::time::Instant::now();
            let ips = resolve_ips(host);
            let ms = t0.elapsed().as_millis();
            format!("{host}={}({ms}ms)", ips.len())
        })
        .collect();
    lines.push(format!("dns_resolve: {}", dns_checks.join(" | ")));

    let t_prof = std::time::Instant::now();
    match fetch_profile() {
        Ok(p) => lines.push(format!(
            "api_profile=ok ({}ms) name={} used={}MB exp={}",
            t_prof.elapsed().as_millis(),
            p.name,
            p.data_usage / (1024 * 1024),
            p.expiration_at
        )),
        Err(e) => lines.push(format!(
            "api_profile=ERR ({}ms) {}",
            t_prof.elapsed().as_millis(),
            redact_secrets(&trunc_log(&e, 120), raw_tok.as_deref())
        )),
    }

    let t_locs = std::time::Instant::now();
    let (locs, locs_src) = match fetch_locations() {
        Ok(v) => {
            lines.push(format!("api_locs=ok ({}ms) count={}", t_locs.elapsed().as_millis(), v.len()));
            (v, "live")
        }
        Err(e) => {
            lines.push(format!(
                "api_locs=ERR ({}ms) {}",
                t_locs.elapsed().as_millis(),
                redact_secrets(&trunc_log(&e, 120), raw_tok.as_deref())
            ));
            (load_cached_locations(), "cache")
        }
    };

    let mut targets: Vec<(i64, String, String)> = Vec::new();
    let mut seen = BTreeSet::new();
    for loc in &locs {
        for gw in &loc.gateways {
            let key = (loc.id, gw.address.clone());
            if seen.insert(key) {
                let code = if loc.shortname.is_empty() {
                    loc.name.clone()
                } else {
                    loc.shortname.clone()
                };
                targets.push((loc.id, code, gw.address.clone()));
                break;
            }
        }
        if targets.len() >= 28 {
            break;
        }
    }

    if targets.is_empty() {
        lines.push(format!("gates_tcp443 ({locs_src}): none (no live or cached locations)"));
    } else {
        let handles: Vec<_> = targets
            .into_iter()
            .map(|(id, code, addr)| {
                std::thread::spawn(move || (id, code, addr.clone(), probe_tcp_ms(&addr, 443)))
            })
            .collect();
        let mut results = Vec::new();
        for h in handles {
            if let Ok(r) = h.join() {
                results.push(r);
            }
        }
        results.sort_by_key(|(id, _, _, _)| *id);
        let ok_cnt = results.iter().filter(|(_, _, _, ms)| ms.is_some()).count();
        let total = results.len();
        let summary: Vec<String> = results
            .into_iter()
            .map(|(id, code, addr, ms)| match ms {
                Some(v) => format!("#{id}:{code}({addr})={v}ms"),
                None => format!("#{id}:{code}({addr})=FAIL"),
            })
            .collect();
        lines.push(format!("gates_tcp443 ({locs_src} {ok_cnt}/{total}):"));
        for chunk in summary.chunks(4) {
            lines.push(format!("  {}", chunk.join(" | ")));
        }
    }

    lines.push(format!(
        "diag_endpoint={}",
        st.resolved_log_endpoint().unwrap_or_else(|| "(none)".into())
    ));

    let body = lines.join("\n");
    let _ = fs::create_dir_all(logs_dir());
    let _ = write_atomic(&logs_dir().join("diag.log"), body.as_bytes());
    log_line("diag sweep complete");
    body
}

pub(crate) struct SandboxOutcome {
    pub(crate) ok: bool,
    pub(crate) auth_rejected: bool,
    pub(crate) summary: String,
}

pub(crate) fn build_sandbox_config(
    backend_cfg: &Value,
    settings: &Settings,
    mixed_port: u16,
    clash_port: u16,
    sandbox_log_path: &Path,
) -> Result<Value, String> {
    let mut merged = merge_config(backend_cfg, false, settings, mixed_port, clash_port)?;
    if let Some(log_obj) = merged.get_mut("log").and_then(|v| v.as_object_mut()) {
        log_obj.insert(
            "output".into(),
            json!(sandbox_log_path.to_string_lossy().to_string()),
        );
    }
    Ok(merged)
}

/// Launches an isolated localhost-only `sing-box` sandbox instance (`tun = false`, zero system proxy,
/// ephemeral `127.0.0.1` ports), tests proxy delay + exit IP through that sandbox, kills the child,
/// and records a masked trace to `logs_dir()/sandbox.log`. Never intercepts OS traffic.
pub(crate) fn run_sandbox_probe(preferred_gate: Option<i64>) -> SandboxOutcome {
    use std::sync::atomic::{AtomicBool, Ordering};
    static SANDBOX_ACTIVE: AtomicBool = AtomicBool::new(false);

    struct BusyReset<'a>(&'a AtomicBool);
    impl Drop for BusyReset<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Release);
        }
    }

    if SANDBOX_ACTIVE.swap(true, Ordering::AcqRel) {
        return SandboxOutcome {
            ok: false,
            auth_rejected: false,
            summary: "sandbox probe already running".into(),
        };
    }
    let _busy_guard = BusyReset(&SANDBOX_ACTIVE);

    let raw_tok = auth_load()
        .token
        .or_else(|| std::env::var("FAYGO_TOKEN").ok());
    let settings = Settings::load();
    let gate_id = preferred_gate.or(settings.last_gate).unwrap_or(2);
    let mut lines = Vec::new();
    lines.push(format!(
        "ts={} mode=sandbox-no-hijack gate={} os={} ver={}",
        unix_now(),
        gate_id,
        std::env::consts::OS,
        env!("CARGO_PKG_VERSION")
    ));

    let finish = |ok: bool, auth_rejected: bool, mut log_lines: Vec<String>| -> SandboxOutcome {
        let joined = redact_secrets(&log_lines.join("\n"), raw_tok.as_deref());
        let _ = fs::create_dir_all(logs_dir());
        let _ = write_atomic(&logs_dir().join("sandbox.log"), joined.as_bytes());
        let headline = log_lines
            .pop()
            .unwrap_or_else(|| "sandbox finished".into());
        let headline_clean = redact_secrets(&headline, raw_tok.as_deref());
        log_line(&format!("sandbox: {headline_clean}"));
        SandboxOutcome {
            ok,
            auth_rejected,
            summary: headline_clean,
        }
    };

    let resp = match api_json("GET", &format!("/public/connection/connect?gate_id={gate_id}")) {
        Ok(v) => v,
        Err(e) => {
            let auth_rej = e.contains("401")
                || e.contains("403")
                || e.contains("404")
                || e.contains("Invalid access")
                || e.contains("FAYGO_TOKEN")
                || e.contains("hwIDs");
            lines.push(format!("result=ERR step=api err={}", trunc_log(&e, 140)));
            return finish(false, auth_rej, lines);
        }
    };

    let backend_cfg = &resp["configuration"];
    let entry_ip = extract_entry_ip(backend_cfg).unwrap_or_else(|| "?".into());
    let sb_mixed = pick_free_port(None);
    let mut sb_clash = pick_free_port(None);
    if sb_clash == sb_mixed {
        sb_clash = pick_free_port(Some(sb_mixed.saturating_add(1)));
    }

    let sb_log_path = logs_dir().join("sandbox-sing-box.log");
    let sb_stderr_path = logs_dir().join("sandbox.stderr");
    let _ = fs::create_dir_all(logs_dir());
    let _ = fs::write(&sb_log_path, "");

    let merged = match build_sandbox_config(backend_cfg, &settings, sb_mixed, sb_clash, &sb_log_path) {
        Ok(v) => v,
        Err(e) => {
            if !matches!(DesiredState::load(), DesiredState::On { .. }) {
                let _ = api_json("GET", "/public/connection/disconnect");
            }
            lines.push(format!("result=ERR step=merge entry={entry_ip} err={}", trunc_log(&e, 120)));
            return finish(false, false, lines);
        }
    };

    let proxy_tag = extract_proxy_tag(&merged);
    let profile_path = profiles_dir().join("sandbox.json");
    let cfg_bytes = serde_json::to_string_pretty(&merged).unwrap_or_default();
    if let Err(e) = write_atomic(&profile_path, cfg_bytes.as_bytes()) {
        if !matches!(DesiredState::load(), DesiredState::On { .. }) {
            let _ = api_json("GET", "/public/connection/disconnect");
        }
        lines.push(format!("result=ERR step=write_cfg err={e}"));
        return finish(false, false, lines);
    }

    let core_bin = match find_core() {
        Ok(b) => b,
        Err(e) => {
            lines.push(format!("result=ERR step=find_core err={}", trunc_log(&e, 120)));
            return finish(false, false, lines);
        }
    };

    let mut check_cmd = Command::new(&core_bin);
    check_cmd.args(["check", "-c"]).arg(&profile_path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        check_cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(chk) = check_cmd.output() {
        if !chk.status.success() {
            let err = String::from_utf8_lossy(&chk.stderr).trim().to_string();
            lines.push(format!("result=ERR step=check err={}", trunc_log(&err, 120)));
            return finish(false, false, lines);
        }
    }

    let Ok(stderr_file) = fs::File::create(&sb_stderr_path) else {
        lines.push("result=ERR step=stderr_open".into());
        return finish(false, false, lines);
    };
    let Ok(stdout_file) = stderr_file.try_clone() else {
        lines.push("result=ERR step=stderr_clone".into());
        return finish(false, false, lines);
    };

    let mut cmd = Command::new(&core_bin);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Some(shim_dir) = ensure_resolvectl_shim() {
        let cur_path = std::env::var("PATH").unwrap_or_default();
        let new_path = if cur_path.is_empty() {
            shim_dir.to_string_lossy().into_owned()
        } else {
            format!("{}:{cur_path}", shim_dir.display())
        };
        cmd.env("PATH", new_path);
    }

    let mut child = match cmd
        .arg("run")
        .arg("-c")
        .arg(&profile_path)
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            lines.push(format!("result=ERR step=spawn err={e}"));
            return finish(false, false, lines);
        }
    };

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut ready_err: Option<String> = None;
    loop {
        if let Ok(Some(st)) = child.try_wait() {
            let tail = read_tail(&sb_stderr_path, 4).join(" | ");
            ready_err = Some(format!("exited ({st}) {tail}"));
            break;
        }
        if port_open(sb_mixed) && port_open(sb_clash) {
            break;
        }
        if std::time::Instant::now() >= deadline {
            ready_err = Some("ports startup timeout".into());
            break;
        }
        std::thread::sleep(Duration::from_millis(120));
    }

    let (ok, summary_line) = if let Some(err) = ready_err {
        let _ = child.kill();
        let _ = child.wait();
        (false, format!("result=ERR step=boot entry={entry_ip} err={}", trunc_log(&err, 120)))
    } else {
        std::thread::sleep(Duration::from_millis(350));
        let delay = probe_delay(sb_clash, &proxy_tag);
        let exit_ip = fetch_exit_ip(sb_mixed);
        let _ = child.kill();
        let _ = child.wait();
        match (&delay, &exit_ip) {
            (Ok(ms), Some(ip)) => (
                true,
                format!("result=OK entry={entry_ip} exit={ip} delay={ms}ms"),
            ),
            (Ok(ms), None) => (
                true,
                format!("result=PARTIAL entry={entry_ip} delay={ms}ms exit_ip=ERR"),
            ),
            (Err(de), Some(ip)) => (
                true,
                format!("result=PARTIAL entry={entry_ip} exit={ip} delay_err={}", trunc_log(de, 80)),
            ),
            (Err(de), None) => (
                false,
                format!("result=FAIL entry={entry_ip} delay_err={} exit_ip=ERR", trunc_log(de, 90)),
            ),
        }
    };

    if !matches!(DesiredState::load(), DesiredState::On { .. }) {
        let _ = api_json("GET", "/public/connection/disconnect");
    }

    for l in read_tail(&sb_log_path, 8) {
        lines.push(format!("sb: {}", trunc_log(&l, 150)));
    }
    if !ok {
        for l in read_tail(&sb_stderr_path, 4) {
            lines.push(format!("err: {}", trunc_log(&l, 150)));
        }
    }
    lines.push(summary_line);
    finish(ok, false, lines)
}

#[cfg(unix)]
fn libc_is_root_hint() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2))
                .map(|uid| uid == "0")
        })
        .unwrap_or(false)
}

pub(crate) fn queue_diagnostic_report(reason: &str) {
    let st = Settings::load();
    if !st.use_auto_send_logs() || st.resolved_log_endpoint().is_none() {
        return;
    }
    let now = unix_now();
    let mut meta = load_report_meta();
    if now.saturating_sub(meta.last_queued_at) < REPORT_COOLDOWN_SECS
        || now.saturating_sub(meta.last_sent_at) < REPORT_COOLDOWN_SECS
    {
        return;
    }
    meta.last_queued_at = now;
    save_report_meta(&meta);
    let pending = PendingReport {
        reason: reason.to_string(),
        report: build_diagnostic_report(reason),
        created_at: now,
    };
    if let Ok(b) = serde_json::to_vec_pretty(&pending) {
        let _ = write_atomic(&pending_report_file(), &b);
    }
}

pub(crate) fn send_diagnostic_report(
    reason: &str,
    report_override: Option<&str>,
) -> Result<String, String> {
    let st = Settings::load();
    let endpoint = st.resolved_log_endpoint().ok_or_else(|| {
        "URL отправки логов не задан (укажите endpoint в Настройках)".to_string()
    })?;
    let a = auth_load();
    let hw = a.hwid.unwrap_or_else(default_hwid);
    let report = report_override
        .map(String::from)
        .unwrap_or_else(|| build_diagnostic_report(reason));
    let payload = json!({
        "app": "faygo",
        "version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS,
        "hwid": hw,
        "reason": reason,
        "ts": unix_now(),
        "report": report,
    });
    let body = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    let mut req = http_agent()
        .post(&endpoint)
        .set("User-Agent", UA)
        .set("Content-Type", "application/json");
    if let Some(tok) = option_env!("FAYGO_LOG_TOKEN").filter(|s| !s.is_empty()) {
        req = req.set("X-Report-Token", tok);
    }
    match req.send_string(&body) {
        Ok(resp) => {
            let status = resp.status();
            let _ = fs::remove_file(pending_report_file());
            let mut meta = load_report_meta();
            meta.last_sent_at = unix_now();
            save_report_meta(&meta);
            log_line(&format!("diag upload ok HTTP {status} ({reason})"));
            Ok(format!("Логи отправлены (HTTP {status})"))
        }
        Err(ureq::Error::Status(code, resp)) => {
            let msg = resp.into_string().unwrap_or_default();
            let err = format!("HTTP {code}: {}", trunc_log(&msg, 120));
            log_line(&format!("diag upload failed: {err}"));
            Err(err)
        }
        Err(ureq::Error::Transport(t)) => {
            let err = format!("network: {t}");
            log_line(&format!("diag upload failed: {err}"));
            Err(err)
        }
    }
}

pub(crate) fn flush_pending_report_async() {
    let path = pending_report_file();
    if !path.is_file() {
        return;
    }
    let st = Settings::load();
    if !st.use_auto_send_logs() || st.resolved_log_endpoint().is_none() {
        return;
    }
    std::thread::spawn(move || {
        let Ok(raw) = fs::read_to_string(&path) else {
            return;
        };
        let Ok(pending) = serde_json::from_str::<PendingReport>(&raw) else {
            let _ = fs::remove_file(&path);
            return;
        };
        let now = unix_now();
        let meta = load_report_meta();
        if now.saturating_sub(meta.last_sent_at) < REPORT_COOLDOWN_SECS {
            return;
        }
        if now.saturating_sub(pending.created_at) > 24 * 3600 {
            let _ = fs::remove_file(&path);
            return;
        }
        let _ = send_diagnostic_report(&pending.reason, Some(&pending.report));
    });
}

#[cfg(test)]
mod diag_tests {
    use super::*;

    #[test]
    fn redacts_secret_tokens_and_bounds_report_utf8() {
        let tok = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let sample = format!("HTTP GET url key={tok} X-Access-Key={tok}");
        let red = redact_secrets(&sample, Some(tok));
        assert!(!red.contains(tok));
        assert!(red.contains("aaaa..eeee (len=36)"));

        let big = "тест-".repeat(2000);
        let bounded = truncate_utf8(&big, 5800);
        assert!(bounded.len() <= 5840);
        assert!(std::str::from_utf8(bounded.as_bytes()).is_ok());
    }

    #[test]
    fn build_sandbox_config_has_no_tun_inbound() {
        let backend = json!({
            "outbounds": [
                {"type": "vless", "tag": "proxy", "server": "1.2.3.4"},
                {"type": "direct", "tag": "direct"}
            ],
            "route": {"rule_set": []}
        });
        let settings = Settings::default();
        let sb_log = PathBuf::from("/tmp/faygo-sandbox-test.log");
        let cfg = build_sandbox_config(&backend, &settings, 41234, 41235, &sb_log).unwrap();
        let inbounds = cfg["inbounds"].as_array().unwrap();
        assert_eq!(inbounds.len(), 1);
        assert_eq!(inbounds[0]["type"].as_str(), Some("mixed"));
        assert!(!inbounds.iter().any(|i| i["type"].as_str() == Some("tun")));
        assert_eq!(cfg["log"]["output"].as_str(), Some("/tmp/faygo-sandbox-test.log"));
    }
}
