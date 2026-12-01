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
- Synchronize a local and a remote folder (both ways or one way): preview
  every change first; for files that differ on both sides choose per file to
  keep the later one, the larger one, or both (the other is saved as
  `name (copy).ext`). Nothing is ever deleted. Recent syncs can be run again
  from a drop-down (Files → Run a recent sync again).
- Download remote files and folders as one zip file (right-click → Download
  as zip…, or Files menu), saved to the current local folder or anywhere you
  pick
- Transfers keep file modification times and write to a temporary file first,
  so an interrupted copy never destroys the previous version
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

| Key (Windows / Linux) | Key (macOS) | Action |
| --- | --- | --- |
| F5 or Ctrl+T | Cmd+T | Copy selection to the other side |
| F2 or Ctrl+E | Cmd+E | Rename |
| F7 or Ctrl+Shift+N | Cmd+Shift+N | New folder |
| F8, Delete or Ctrl+Backspace | Cmd+Backspace | Delete |
| Enter or Ctrl+Down | Return or Cmd+Down | Open folder |
| Backspace or Ctrl+Up | Cmd+Up | Parent folder |
| Tab | Tab | Switch pane |
| Arrows, Home/End, PgUp/PgDn | same | Move the cursor |
| Ctrl+A, Ctrl/Shift+click | Cmd+A, Cmd/Shift+click | Select all / multi-select |
| Ctrl+R | Cmd+R | Refresh |
| Ctrl+B | Cmd+B | Bookmark the current folder |
| Ctrl+S | Cmd+S | Synchronize folders |
| Ctrl+N / Ctrl+D | Cmd+N / Cmd+D | New session / disconnect |
| Drag / double-click the divider | same | Resize panes / reset to 50:50 |

Settings live in the platform config directory (`~/.config/ezscp/config.json`
on Linux, `~/Library/Application Support/ezscp` on macOS,
`%APPDATA%\ezscp` on Windows).

## License

Public domain ([The Unlicense](LICENSE)): use, copy, change or sell it however you like, no credit needed.
