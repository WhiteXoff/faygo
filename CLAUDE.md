# faygo — single-binary Faygo Connect client (Linux & Windows)

## Purpose
Single Rust binary serving GUI (`faygo` / `faygo gui`), supervisor daemon (`faygo daemon`), tray helper (`faygo tray`), and CLI commands (`faygo <verb>`). Linux uses `zbus` D-Bus (`org.faygo.Connect1` / `org.faygo.Gui1`), SNI tray, `nftables` kill switch, and external `sing-box`. Windows embeds gzip-compressed `sing-box.exe` + `requireAdministrator` manifest in `build.rs`, runs daemon over localhost TCP JSON-lines (`win_rpc`), and checks GitHub Releases (`WhiteXoff/faygo`) with Google Drive fallback for updates.

## Layout
- `src/main.rs` — argv dispatcher and Windows GUI subsystem + panic MessageBox hook.
- `src/core.rs` — config/auth/settings/state storage, backend HTTP client (`X-Access-Key`, `X-HwID`), `merge_config`, `Engine` lifecycle, `sing-box` extraction/rotation, `clash_api` probes, Windows update checker/downloader, `OnceLock`-cached elevation/HWID helpers.
- `src/daemon.rs` — single-owner VPN supervisor, failover, health monitor, Linux D-Bus + kill switch, Windows TCP RPC server.
- `src/gui.rs` — `eframe`/`egui` desktop UI with cached auth/HWID state, `request_repaint_after` throttled animations, inline key setup, gateway TCP ping, log viewer, and Windows updater progress bar.
- `src/tray.rs` — Linux `StatusNotifierItem` + D-Bus menu; Windows `tray-icon` integration.
- `src/cli.rs` — CLI verb dispatcher.
- `build.rs` — embeds `sing-box.exe.gz` and Windows UAC `requireAdministrator` resource via `llvm-rc`.
- `packaging/` — Linux `nftables` kill switch helper, Polkit install/uninstall scripts, and `cloudflare-worker.js` log relay template.
- `assets/` — IBM Plex Mono fonts and `icon.png`.

## Build & Run Commands
    CARGO_TARGET_DIR=/home/a/.cache/faygo-target cargo test
    CARGO_TARGET_DIR=/home/a/.cache/faygo-target cargo build --release
    RUSTUP_HOME=/home/a/.cache/rustup-win XWIN_CACHE_DIR=/home/a/.cache/xwin CARGO_TARGET_DIR=/home/a/.cache/faygo-target FAYGO_LOG_ENDPOINT=https://faygo-logs.whitexdddd.workers.dev cargo xwin build --release --target x86_64-pc-windows-msvc

## Constraints
- Preserve Linux architecture untouched behind `#[cfg(unix)]`: tray stays a separate process on Wayland (`org.faygo.Gui1` for single-instance raise), config/state live under `~/.config/faygo/` and `~/.local/state/faygo/`.
- On Windows, keep UAC `requireAdministrator` for WinTUN (`TUN` mode falls back to Windows System Proxy if disabled), and NEVER compile `FAYGO_DEFAULT_TOKEN` or bot tokens into public releases.
- Always copy `/home/a/.cache/faygo-target` release binaries atomically to `/home/a/.local/bin/faygo` (Linux) and `/home/a/Downloads/faygo-win/faygo.exe` (Windows).
