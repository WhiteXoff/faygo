# faygo — single-binary Faygo Connect client (Linux)

## Purpose
One Rust binary that is the whole client: GUI (default), CLI verbs, and the
status-notifier tray. Replaces the old `faygo-cli` + `faygo-gui` + `faygo-tray`
trio (2026-10-31). All logic lives in `cli.rs`; gui/tray call it in-process.

## Layout
- `src/main.rs` — argv dispatcher: no args/`gui`→GUI, `tray`→SNI, else→CLI.
- `src/cli.rs`  — the core: auth, backend API, config merge, sing-box spawn,
  connect/disconnect/status/token/import/list/api. `pub(crate)` items.
- `src/gui.rs`  — eframe/egui window; calls `cli::dispatch`/`api_json` on
  worker threads, paints the egui UI. No subprocess.
- `src/tray.rs` — StatusNotifierItem process (`faygo tray`), babysat by
  `faygo-daemon`; menu actions call `cli::dispatch`; "Show"→`faygo gui`.
- `assets/fonts/` — IBM Plex Mono + emoji fallback for the GUI.

## Commands
    cargo build --release        # → target/release/faygo
    faygo                        # GUI (default)
    faygo gui [--minimized]
    faygo tray                   # SNI helper (daemon spawns this)
    faygo token/profile/locations/connect/disconnect/status/import/list/api

## Install
`~/.local/bin/faygo` (binary) + `~/.local/bin/faygo-daemon` (bash keeper) +
`~/.local/share/applications/faygo-connect.desktop` (Exec=`faygo gui`,
StartupWMClass=`faygo`) + icons in `~/.local/share/icons/hicolor/*/apps/faygo.png`
+ `~/.local/share/faygo/tray/faygo.png` (48px, the `icon_theme_path` target).

## Constraints
- Tray must stay a separate process (Wayland can't re-show a hidden window).
- Core subprocess is upstream `sing-box` (cap_net_admin for `--tun`).
- State/config: `~/.config/faygo/`, `~/.local/state/faygo/`.
