# ezscp

A cross-platform, WinSCP-style two-pane SFTP file manager written in Rust
(egui for the UI, russh for SSH — no OpenSSL or libssh2 to install).

Left pane: this computer. Right pane: the server.

## Features

- Login dialog with a quick connection form and saved sites
  (passwords are never written to disk)
- Auth: private key file, ssh-agent / Pageant, default `~/.ssh/id_*` keys,
  password, keyboard-interactive
- Host keys checked against `~/.ssh/known_hosts`; unknown hosts prompt with
  the fingerprint, changed keys are refused
- Drag files and folders between the panes (drop on a folder to copy into it),
  or drop files from your desktop onto the window to upload
- Per-pane folder bookmarks (remote bookmarks are remembered per host)
- New folder, rename, delete, overwrite confirmation, transfer queue with
  progress and cancel

## Build and run

    cargo run --release                 # opens the login dialog
    cargo run --release -- user@host:22 # pre-fills the login dialog

The binary is `target/release/ezscp` (`ezscp.exe` on Windows). Build on each
OS you want a binary for. Linux needs the usual X11/Wayland dev packages, e.g.
on Debian/Ubuntu: `libxkbcommon-dev libwayland-dev libx11-dev libgl1-mesa-dev`.

### Prebuilt binaries

GitHub Actions builds Linux (x86_64), Windows (x86_64) and a universal macOS
app (Apple Silicon + Intel) on every push to `main`; download them from the
run's **Summary** page, in the **Artifacts** list at the bottom. Pushing a tag like `v0.1.0` also publishes them as
a GitHub Release.

**macOS:** open `ezscp-macos.dmg` and drag **ezscp** onto **Applications**.
The app isn't notarized by Apple, so the first launch is blocked: go to
**System Settings → Privacy & Security**, click **Open Anyway** next to the
ezscp message, and confirm. (Or run `xattr -dr com.apple.quarantine
/Applications/ezscp.app` once.) After that it opens normally.

To build the app yourself on a Mac: `./macos/make-app.sh` (writes
`dist/ezscp.app` and `dist/ezscp-macos.dmg`).

## Keys

| Key | Action |
| --- | --- |
| F5 | Copy selection to the other side |
| F2 / F7 / F8 or Delete | Rename / new folder / delete |
| Enter / Backspace | Open folder / parent folder |
| Tab | Switch pane |
| Ctrl+A, Ctrl/Shift+click | Select all / multi-select |
| Ctrl+R / Ctrl+N | Refresh / new session |
| Drag / double-click the divider | Resize panes / reset to 50:50 |

Settings live in the platform config directory (`~/.config/ezscp/config.json`
on Linux, `~/Library/Application Support/ezscp` on macOS,
`%APPDATA%\ezscp` on Windows).
