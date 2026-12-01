//! Application state and top-level UI.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use egui::{Align, Align2, Key, Layout, RichText, Sense};
use tokio::sync::oneshot;

use crate::config::{Bookmark, Config, Site};
use crate::pane::{Pane, PaneEnv, Side, pane_ui};
use crate::remote::{Cmd, ConnectParams, Event, HostKeyReply, Job, Remote, join_remote, remote_parent};
use crate::util;

pub enum Action {
    Focus(Side),
    Go(Side, String),
    Up(Side),
    Home(Side),
    Refresh(Side),
    /// Copy `names` from pane `from` to the other side. `dest` overrides the
    /// destination directory (drop onto a folder).
    Transfer { from: Side, names: Vec<String>, dest: Option<String> },
    TransferSelection(Side),
    Delete(Side),
    Rename(Side),
    Mkdir(Side),
    AddBookmark(Side),
    RemoveBookmark(Side, usize),
    ShowLogin,
    Disconnect,
}

#[derive(PartialEq)]
enum ConnState {
    Disconnected,
    Connecting,
    Connected,
}

enum InputKind {
    Mkdir(Side),
    Rename(Side, String),
    Bookmark(Side, String),
}

enum Pending {
    Delete(Side, Vec<String>),
    Transfer { from: Side, names: Vec<String>, dest: String },
}

enum Dialog {
    Input { title: String, value: String, kind: InputKind, fresh: bool },
    Confirm { title: String, text: String, ok: String, action: Pending },
    Message { title: String, text: String },
}

struct HostKeyPrompt {
    host: String,
    key_type: String,
    fingerprint: String,
    reply: Option<oneshot::Sender<HostKeyReply>>,
}

struct JobUi {
    id: u64,
    label: String,
    file: String,
    done: u64,
    total: u64,
    cancel: Arc<AtomicBool>,
}

struct Login {
    open: bool,
    /// Index into `cfg.sites`, or None for an unsaved "new site".
    selected: Option<usize>,
    form: Site,
    port_text: String,
    password: String,
    error: Option<String>,
}

pub struct App {
    cfg: Config,
    remote: Remote,
    local: Pane,
    remote_pane: Pane,
    conn: ConnState,
    /// The site we are connected (or connecting) to.
    site: Option<Site>,
    login: Login,
    host_key: Option<HostKeyPrompt>,
    dialog: Option<Dialog>,
    jobs: Vec<JobUi>,
    next_job: u64,
    status: String,
    focus: Side,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, quick: Option<Site>) -> Self {
        cc.egui_ctx.all_styles_mut(|s| {
            s.interaction.selectable_labels = false;
        });
        let cfg = Config::load();
        // Apps launched from Finder / the Start menu get "/" (or the install
        // dir) as their working directory; open the home folder instead.
        let start = std::env::current_dir()
            .ok()
            .filter(|p| p.parent().is_some() && launched_from_terminal())
            .or_else(dirs::home_dir)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "/".into());
        let mut app = App {
            remote: Remote::spawn(cc.egui_ctx.clone()),
            local: Pane::new(Side::Local),
            remote_pane: Pane::new(Side::Remote),
            conn: ConnState::Disconnected,
            site: None,
            login: Login {
                open: true,
                selected: None,
                form: quick.clone().unwrap_or_else(Site::new),
                port_text: quick.as_ref().map(|s| s.port.to_string()).unwrap_or_else(|| "22".into()),
                password: String::new(),
                error: None,
            },
            host_key: None,
            dialog: None,
            jobs: Vec::new(),
            next_job: 1,
            status: "Ready".into(),
            focus: Side::Local,
            cfg,
        };
        app.go_local(start);
        if quick.is_none() && !app.cfg.sites.is_empty() {
            app.select_site(Some(0));
        }
        app
    }

    fn pane(&mut self, side: Side) -> &mut Pane {
        match side {
            Side::Local => &mut self.local,
            Side::Remote => &mut self.remote_pane,
        }
    }

    fn connected(&self) -> bool {
        self.conn == ConnState::Connected
    }

    fn save_cfg(&mut self) {
        if let Err(e) = self.cfg.save() {
            self.status = format!("Could not save settings: {e}");
        }
    }

    fn message(&mut self, title: &str, text: impl Into<String>) {
        self.dialog = Some(Dialog::Message { title: title.into(), text: text.into() });
    }

    // ------------------------------------------------------------ navigation

    fn go_local(&mut self, path: String) {
        let path = crate::remote::expand_tilde(&path).to_string_lossy().into_owned();
        // Canonicalize so ".." and relative paths typed by the user resolve.
        let path = if path.is_empty() {
            path
        } else {
            std::fs::canonicalize(&path).map(|p| clean_local(p)).unwrap_or(path)
        };
        match util::list_local(&path) {
            Ok(entries) => {
                let same = self.local.path == path;
                self.local.set_listing(path, entries, self.cfg.show_hidden, same);
            }
            Err(e) => {
                self.local.path_edit = self.local.path.clone();
                self.status = format!("Cannot open {path}: {e}");
            }
        }
    }

    fn go(&mut self, side: Side, path: String) {
        match side {
            Side::Local => self.go_local(path),
            Side::Remote => {
                if self.connected() {
                    self.remote_pane.loading = true;
                    self.remote.send(Cmd::List(path));
                }
            }
        }
    }

    fn refresh(&mut self, side: Side) {
        let path = self.pane(side).path.clone();
        self.go(side, path);
    }

    // ------------------------------------------------------------ connection

    fn select_site(&mut self, idx: Option<usize>) {
        self.login.selected = idx;
        self.login.form = idx.and_then(|i| self.cfg.sites.get(i).cloned()).unwrap_or_else(Site::new);
        self.login.port_text = self.login.form.port.to_string();
        self.login.password.clear();
        self.login.error = None;
    }

    /// Validates the login form into `login.form`.
    fn read_form(&mut self) -> Result<Site, String> {
        let mut s = self.login.form.clone();
        s.host = s.host.trim().to_string();
        s.user = s.user.trim().to_string();
        // Allow pasting "user@host" into the host field.
        if let Some((u, h)) = s.host.clone().split_once('@') {
            if s.user.is_empty() {
                s.user = u.to_string();
            }
            s.host = h.to_string();
        }
        if s.host.is_empty() {
            return Err("Enter a host name.".into());
        }
        if s.user.is_empty() {
            return Err("Enter a user name.".into());
        }
        s.port = match self.login.port_text.trim() {
            "" => 22,
            t => t.parse().ok().filter(|p| *p != 0).ok_or("Port must be a number between 1 and 65535.")?,
        };
        Ok(s)
    }

    fn start_connect(&mut self) {
        let site = match self.read_form() {
            Ok(s) => s,
            Err(e) => {
                self.login.error = Some(e);
                return;
            }
        };
        self.login.error = None;
        self.conn = ConnState::Connecting;
        self.remote.send(Cmd::Connect(ConnectParams {
            host: site.host.clone(),
            port: site.port,
            user: site.user.clone(),
            password: self.login.password.clone(),
            key_file: site.key_file.clone(),
        }));
        self.site = Some(site);
    }

    fn handle_events(&mut self) {
        while let Ok(ev) = self.remote.events.try_recv() {
            match ev {
                Event::Status(s) => self.status = s,
                Event::HostKey { host, key_type, fingerprint, reply } => {
                    self.host_key = Some(HostKeyPrompt { host, key_type, fingerprint, reply: Some(reply) });
                }
                Event::Connected { home } => {
                    self.conn = ConnState::Connected;
                    self.login.open = false;
                    self.login.password.clear();
                    let site = self.site.clone().unwrap_or_default();
                    self.status = format!("Connected to {}", site.address());
                    self.focus = Side::Remote;
                    if !site.local_dir.trim().is_empty() {
                        self.go_local(site.local_dir.trim().to_string());
                    }
                    let start = if site.remote_dir.trim().is_empty() { home.clone() } else { site.remote_dir.trim().to_string() };
                    self.remote_pane.path = home;
                    self.go(Side::Remote, start);
                }
                Event::ConnectFailed(e) => {
                    self.conn = ConnState::Disconnected;
                    self.site = None;
                    self.host_key = None;
                    self.status = "Connection failed".into();
                    self.login.error = Some(e);
                    self.login.open = true;
                }
                Event::Disconnected(why) => {
                    self.conn = ConnState::Disconnected;
                    self.site = None;
                    self.host_key = None;
                    self.remote_pane = Pane::new(Side::Remote);
                    self.focus = Side::Local;
                    self.status = why;
                }
                Event::Listing { requested, result } => {
                    self.remote_pane.loading = false;
                    match result {
                        Ok((path, entries)) => {
                            let same = self.remote_pane.path == path && !self.remote_pane.all.is_empty();
                            self.remote_pane.set_listing(path, entries, self.cfg.show_hidden, same);
                        }
                        Err(e) => {
                            self.remote_pane.path_edit = self.remote_pane.path.clone();
                            self.status = format!("Cannot open {requested}: {e}");
                            // A failed start directory should not leave the pane blank.
                            if self.remote_pane.all.is_empty() && requested != self.remote_pane.path && self.connected() {
                                self.refresh(Side::Remote);
                            }
                        }
                    }
                }
                Event::OpDone(result) => {
                    match result {
                        Ok(s) => self.status = s,
                        Err(e) => self.message("Error", e),
                    }
                    self.refresh(Side::Remote);
                }
                Event::Progress { id, file, done, total } => {
                    if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                        j.file = file;
                        j.done = done;
                        j.total = total;
                    }
                }
                Event::JobDone { id, upload, result } => {
                    self.jobs.retain(|j| j.id != id);
                    match result {
                        Ok(s) => self.status = s,
                        Err(e) if e == "cancelled" || e.ends_with(": cancelled") => self.status = "Transfer cancelled".into(),
                        Err(e) => self.message("Transfer failed", e),
                    }
                    self.refresh(if upload { Side::Remote } else { Side::Local });
                }
            }
        }
    }

    // ------------------------------------------------------------ operations

    fn request_transfer(&mut self, from: Side, names: Vec<String>, dest: Option<String>) {
        if names.is_empty() {
            return;
        }
        if !self.connected() {
            self.status = "Not connected — open a session first".into();
            return;
        }
        let to = from.other();
        let into_cwd = dest.is_none();
        let dest = dest.unwrap_or_else(|| self.pane(to).path.clone());
        if into_cwd {
            // Top-level name clashes are visible in the destination listing.
            let clashes: Vec<&String> = names.iter().filter(|n| self.pane_ref(to).all.iter().any(|e| &e.name == *n)).collect();
            if !clashes.is_empty() {
                let mut text = format!("{} item(s) already exist in\n{dest}\n\n", clashes.len());
                for n in clashes.iter().take(8) {
                    text.push_str(&format!("  • {n}\n"));
                }
                if clashes.len() > 8 {
                    text.push_str("  …\n");
                }
                text.push_str("\nExisting files will be overwritten; folders will be merged.");
                self.dialog = Some(Dialog::Confirm {
                    title: "Overwrite?".into(),
                    text,
                    ok: "Overwrite".into(),
                    action: Pending::Transfer { from, names, dest },
                });
                return;
            }
        }
        self.start_transfer(from, names, dest);
    }

    fn pane_ref(&self, side: Side) -> &Pane {
        match side {
            Side::Local => &self.local,
            Side::Remote => &self.remote_pane,
        }
    }

    fn start_transfer(&mut self, from: Side, names: Vec<String>, dest: String) {
        let src_dir = self.pane(from).path.clone();
        let job = Job { id: self.next_job, cancel: Arc::new(AtomicBool::new(false)) };
        self.next_job += 1;
        let what = if names.len() == 1 { names[0].clone() } else { format!("{} items", names.len()) };
        let (arrow, cmd) = match from {
            Side::Local => (
                "Upload",
                Cmd::Upload {
                    job: job.clone(),
                    sources: names.iter().map(|n| PathBuf::from(util::local_join(&src_dir, n))).collect(),
                    dest_dir: dest.clone(),
                },
            ),
            Side::Remote => (
                "Download",
                Cmd::Download {
                    job: job.clone(),
                    sources: names.iter().map(|n| join_remote(&src_dir, n)).collect(),
                    dest_dir: PathBuf::from(&dest),
                },
            ),
        };
        self.jobs.push(JobUi {
            id: job.id,
            label: format!("{arrow}: {what} to {dest}"),
            file: "Queued".into(),
            done: 0,
            total: 0,
            cancel: job.cancel,
        });
        self.remote.send(cmd);
    }

    fn upload_os_drop(&mut self, paths: Vec<PathBuf>) {
        if !self.connected() {
            self.status = "Connect to a server before dropping files to upload".into();
            return;
        }
        let dest = self.remote_pane.path.clone();
        let job = Job { id: self.next_job, cancel: Arc::new(AtomicBool::new(false)) };
        self.next_job += 1;
        self.jobs.push(JobUi {
            id: job.id,
            label: format!("Upload: {} dropped item(s) to {dest}", paths.len()),
            file: "Queued".into(),
            done: 0,
            total: 0,
            cancel: job.cancel.clone(),
        });
        self.remote.send(Cmd::Upload { job, sources: paths, dest_dir: dest });
    }

    fn do_delete(&mut self, side: Side, names: Vec<String>) {
        let dir = self.pane(side).path.clone();
        match side {
            Side::Local => {
                let mut err = None;
                for n in &names {
                    let p = PathBuf::from(util::local_join(&dir, n));
                    // symlink_metadata: remove links themselves, never their targets.
                    let r = match std::fs::symlink_metadata(&p) {
                        Ok(md) if md.is_dir() => std::fs::remove_dir_all(&p),
                        Ok(_) => std::fs::remove_file(&p),
                        Err(e) => Err(e),
                    };
                    if let Err(e) = r {
                        err = Some(format!("Cannot delete {}: {e}", p.display()));
                        break;
                    }
                }
                match err {
                    Some(e) => self.message("Error", e),
                    None => self.status = format!("Deleted {} item(s)", names.len()),
                }
                self.refresh(Side::Local);
            }
            Side::Remote => {
                self.remote.send(Cmd::Delete(names.iter().map(|n| join_remote(&dir, n)).collect()));
            }
        }
    }

    fn apply_input(&mut self, kind: InputKind, value: String) {
        let value = value.trim().to_string();
        match kind {
            InputKind::Mkdir(side) => {
                if !util::valid_name(&value) {
                    return self.message("Invalid name", "Folder names cannot be empty or contain slashes.");
                }
                let dir = self.pane(side).path.clone();
                match side {
                    Side::Local => {
                        match std::fs::create_dir(util::local_join(&dir, &value)) {
                            Ok(()) => self.status = format!("Created {value}"),
                            Err(e) => self.message("Error", format!("Cannot create {value}: {e}")),
                        }
                        self.refresh(Side::Local);
                    }
                    Side::Remote => self.remote.send(Cmd::Mkdir(join_remote(&dir, &value))),
                }
            }
            InputKind::Rename(side, old) => {
                if value == old {
                    return;
                }
                if !util::valid_name(&value) {
                    return self.message("Invalid name", "Names cannot be empty or contain slashes.");
                }
                let dir = self.pane(side).path.clone();
                match side {
                    Side::Local => {
                        let (from, to) = (util::local_join(&dir, &old), util::local_join(&dir, &value));
                        // fs::rename silently replaces an existing file; refuse instead.
                        if std::fs::symlink_metadata(&to).is_ok() {
                            return self.message("Error", format!("{value} already exists."));
                        }
                        match std::fs::rename(&from, &to) {
                            Ok(()) => self.status = format!("Renamed to {value}"),
                            Err(e) => self.message("Error", format!("Cannot rename {old}: {e}")),
                        }
                        self.refresh(Side::Local);
                    }
                    Side::Remote => {
                        if self.remote_pane.all.iter().any(|e| e.name == value) {
                            return self.message("Error", format!("{value} already exists."));
                        }
                        self.remote.send(Cmd::Rename { from: join_remote(&dir, &old), to: join_remote(&dir, &value) });
                    }
                }
            }
            InputKind::Bookmark(side, path) => {
                let name = if value.is_empty() { path.clone() } else { value };
                let host = match side {
                    Side::Local => String::new(),
                    Side::Remote => self.site.as_ref().map(|s| s.host.clone()).unwrap_or_default(),
                };
                let bm = Bookmark { name, path, host };
                match side {
                    Side::Local => self.cfg.local_bookmarks.push(bm),
                    Side::Remote => self.cfg.remote_bookmarks.push(bm),
                }
                self.status = "Bookmark added".into();
                self.save_cfg();
            }
        }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Focus(side) => self.focus = side,
            Action::Go(side, path) => self.go(side, path),
            Action::Up(side) => {
                let path = self.pane(side).path.clone();
                let parent = match side {
                    Side::Local => util::local_parent(&path),
                    Side::Remote => Some(remote_parent(&path)).filter(|p| *p != path),
                };
                if let Some(p) = parent {
                    // Re-select the folder we came out of, like WinSCP does.
                    let came_from = match side {
                        Side::Local => std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()),
                        Side::Remote => path.trim_end_matches('/').rsplit('/').next().map(str::to_string),
                    };
                    self.pane(side).select_after_load = came_from;
                    self.go(side, p);
                }
            }
            Action::Home(side) => match side {
                Side::Local => {
                    if let Some(h) = dirs::home_dir() {
                        self.go_local(h.to_string_lossy().into_owned());
                    }
                }
                Side::Remote => self.go(Side::Remote, ".".into()),
            },
            Action::Refresh(side) => self.refresh(side),
            Action::Transfer { from, names, dest } => self.request_transfer(from, names, dest),
            Action::TransferSelection(side) => {
                let names = self.pane(side).selected_names();
                if names.is_empty() {
                    self.status = "Select files to transfer first".into();
                } else {
                    self.request_transfer(side, names, None);
                }
            }
            Action::Delete(side) => {
                let names = self.pane(side).selected_names();
                if names.is_empty() {
                    return;
                }
                let where_ = if side == Side::Local { "this computer" } else { "the server" };
                let mut text = format!("Permanently delete {} item(s) from {where_}?\n\n", names.len());
                for n in names.iter().take(8) {
                    text.push_str(&format!("  • {n}\n"));
                }
                if names.len() > 8 {
                    text.push_str("  …\n");
                }
                text.push_str("\nFolders are deleted with everything inside. This cannot be undone.");
                self.dialog = Some(Dialog::Confirm { title: "Delete".into(), text, ok: "Delete".into(), action: Pending::Delete(side, names) });
            }
            Action::Rename(side) => {
                let names = self.pane(side).selected_names();
                if let [name] = names.as_slice() {
                    self.dialog = Some(Dialog::Input {
                        title: format!("Rename {name}"),
                        value: name.clone(),
                        kind: InputKind::Rename(side, name.clone()),
                        fresh: true,
                    });
                } else {
                    self.status = "Select exactly one item to rename".into();
                }
            }
            Action::Mkdir(side) => {
                if side == Side::Remote && !self.connected() {
                    return;
                }
                self.dialog = Some(Dialog::Input { title: "New folder".into(), value: "New folder".into(), kind: InputKind::Mkdir(side), fresh: true });
            }
            Action::AddBookmark(side) => {
                let path = self.pane(side).path.clone();
                if path.is_empty() {
                    return;
                }
                let default = match side {
                    Side::Local => std::path::Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned()),
                    Side::Remote => path.trim_end_matches('/').rsplit('/').next().filter(|s| !s.is_empty()).map(str::to_string),
                }
                .unwrap_or_else(|| path.clone());
                self.dialog = Some(Dialog::Input { title: format!("Bookmark {path}"), value: default, kind: InputKind::Bookmark(side, path), fresh: true });
            }
            Action::RemoveBookmark(side, idx) => {
                let list = match side {
                    Side::Local => &mut self.cfg.local_bookmarks,
                    Side::Remote => &mut self.cfg.remote_bookmarks,
                };
                if idx < list.len() {
                    list.remove(idx);
                    self.save_cfg();
                }
            }
            Action::ShowLogin => {
                self.login.open = true;
                self.login.error = None;
            }
            Action::Disconnect => {
                if self.conn != ConnState::Disconnected {
                    for j in &self.jobs {
                        j.cancel.store(true, Ordering::Relaxed);
                    }
                    self.remote.send(Cmd::Disconnect);
                }
            }
        }
    }

    // ------------------------------------------------------------ UI pieces

    fn bookmarks_for(&self, side: Side) -> Vec<(usize, Bookmark)> {
        match side {
            Side::Local => self.cfg.local_bookmarks.iter().cloned().enumerate().collect(),
            Side::Remote => {
                let host = self.site.as_ref().map(|s| s.host.as_str()).unwrap_or("");
                self.cfg
                    .remote_bookmarks
                    .iter()
                    .cloned()
                    .enumerate()
                    .filter(|(_, b)| b.host.is_empty() || b.host == host)
                    .collect()
            }
        }
    }

    fn modal_open(&self) -> bool {
        self.login.open || self.dialog.is_some() || self.host_key.is_some()
    }

    fn shortcuts(&mut self, ctx: &egui::Context, actions: &mut Vec<Action>) {
        if self.modal_open() || ctx.text_edit_focused() {
            return;
        }
        let side = self.focus;
        let connected = self.connected();
        let busy = self.conn != ConnState::Disconnected;
        let (mut mv, mut open, mut all, mut jump) = (0i32, false, false, 0i32);
        // Every F-key action also has a Ctrl (Cmd on macOS) combo, because
        // Mac keyboards send F-keys only while Fn is held.
        ctx.input(|i| {
            let m = i.modifiers;
            let plain = !m.command && !m.alt && !m.shift;
            let cmd = m.command && !m.alt && !m.shift;
            let cmd_shift = m.command && m.shift && !m.alt;
            let key = |k| i.key_pressed(k);
            if connected && ((plain && key(Key::F5)) || (cmd && key(Key::T))) {
                actions.push(Action::TransferSelection(side));
            }
            if (plain && key(Key::F2)) || (cmd && key(Key::E)) {
                actions.push(Action::Rename(side));
            }
            if (plain && key(Key::F7)) || (cmd_shift && key(Key::N)) {
                actions.push(Action::Mkdir(side));
            }
            if (plain && (key(Key::F8) || key(Key::Delete))) || (cmd && key(Key::Backspace)) {
                actions.push(Action::Delete(side));
            }
            if (plain && key(Key::Backspace)) || (cmd && key(Key::ArrowUp)) {
                actions.push(Action::Up(side));
            }
            if cmd && key(Key::R) {
                actions.push(Action::Refresh(side));
            }
            if cmd && key(Key::N) {
                actions.push(Action::ShowLogin);
            }
            if busy && cmd && key(Key::D) {
                actions.push(Action::Disconnect);
            }
            if cmd && key(Key::B) {
                actions.push(Action::AddBookmark(side));
            }
            if plain && key(Key::Tab) {
                actions.push(Action::Focus(side.other()));
            }
            all = cmd && key(Key::A);
            open = (plain && key(Key::Enter)) || (cmd && key(Key::ArrowDown));
            if plain {
                mv = key(Key::ArrowDown) as i32 - key(Key::ArrowUp) as i32;
                if key(Key::PageDown) {
                    mv = 15;
                }
                if key(Key::PageUp) {
                    mv = -15;
                }
                jump = key(Key::End) as i32 - key(Key::Home) as i32;
            }
        });
        let pane = self.pane(side);
        if jump != 0 {
            pane.jump(jump > 0);
        }
        if all {
            pane.selected = (0..pane.entries.len()).collect();
        }
        if mv != 0 {
            pane.move_cursor(mv);
        }
        if open {
            if let Some(a) = pane.open_cursor() {
                actions.push(a);
            }
        }
    }

    fn top_bars(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let connected = self.connected();
        let busy = self.conn != ConnState::Disconnected;
        let side = self.focus;
        egui::Panel::top("menu").show(ui, |ui| {
            egui::MenuBar::new().ui(ui, |ui| {
                ui.menu_button("Session", |ui| {
                    if ui.add(egui::Button::new("New connection…").shortcut_text(keys("Ctrl+N", "Cmd+N"))).clicked() {
                        actions.push(Action::ShowLogin);
                    }
                    if ui.add_enabled(busy, egui::Button::new("Disconnect").shortcut_text(keys("Ctrl+D", "Cmd+D"))).clicked() {
                        actions.push(Action::Disconnect);
                    }
                    ui.separator();
                    if ui.button("Quit").clicked() {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
                ui.menu_button("Files", |ui| {
                    if ui.add_enabled(connected, egui::Button::new("Copy to other side").shortcut_text(keys("F5 / Ctrl+T", "Cmd+T"))).clicked() {
                        actions.push(Action::TransferSelection(side));
                    }
                    if ui.add(egui::Button::new("Rename").shortcut_text(keys("F2 / Ctrl+E", "Cmd+E"))).clicked() {
                        actions.push(Action::Rename(side));
                    }
                    if ui.add(egui::Button::new("New folder").shortcut_text(keys("F7 / Ctrl+Shift+N", "Cmd+Shift+N"))).clicked() {
                        actions.push(Action::Mkdir(side));
                    }
                    if ui.add(egui::Button::new("Delete").shortcut_text(keys("F8 / Del", "Cmd+Backspace"))).clicked() {
                        actions.push(Action::Delete(side));
                    }
                });
                ui.menu_button("View", |ui| {
                    if ui.checkbox(&mut self.cfg.show_hidden, "Show hidden files").changed() {
                        let h = self.cfg.show_hidden;
                        self.local.refilter(h);
                        self.remote_pane.refilter(h);
                        self.save_cfg();
                    }
                    if ui.add(egui::Button::new("Refresh").shortcut_text(keys("Ctrl+R", "Cmd+R"))).clicked() {
                        actions.push(Action::Refresh(side));
                    }
                    if ui.button("Refresh both panes").clicked() {
                        actions.push(Action::Refresh(Side::Local));
                        actions.push(Action::Refresh(Side::Remote));
                    }
                    ui.separator();
                    egui::widgets::global_theme_preference_buttons(ui);
                });
            });
        });
        egui::Panel::top("toolbar").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().button_padding = egui::vec2(8.0, 4.0);
                if ui.button("🖧 New session").on_hover_text(format!("Open the login dialog ({})", keys("Ctrl+N", "Cmd+N"))).clicked() {
                    actions.push(Action::ShowLogin);
                }
                if ui.add_enabled(busy, egui::Button::new("⏏ Disconnect")).clicked() {
                    actions.push(Action::Disconnect);
                }
                ui.separator();
                if ui.add_enabled(connected, egui::Button::new("Upload ➡")).on_hover_text(format!("Copy the local selection to the server ({})", keys("F5 / Ctrl+T", "Cmd+T"))).clicked() {
                    actions.push(Action::TransferSelection(Side::Local));
                }
                if ui.add_enabled(connected, egui::Button::new("⬅ Download")).on_hover_text(format!("Copy the remote selection to this computer ({})", keys("F5 / Ctrl+T", "Cmd+T"))).clicked() {
                    actions.push(Action::TransferSelection(Side::Remote));
                }
                ui.separator();
                if ui.button("🗀 New folder").on_hover_text(keys("F7 / Ctrl+Shift+N", "Cmd+Shift+N")).clicked() {
                    actions.push(Action::Mkdir(side));
                }
                if ui.button("✏ Rename").on_hover_text(keys("F2 / Ctrl+E", "Cmd+E")).clicked() {
                    actions.push(Action::Rename(side));
                }
                if ui.button("🗑 Delete").on_hover_text(keys("F8 / Delete", "Cmd+Backspace")).clicked() {
                    actions.push(Action::Delete(side));
                }
            });
            ui.add_space(2.0);
        });
    }

    fn bottom_bars(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                let color = match self.conn {
                    ConnState::Connected => egui::Color32::from_rgb(60, 170, 80),
                    ConnState::Connecting => egui::Color32::from_rgb(220, 160, 40),
                    ConnState::Disconnected => egui::Color32::GRAY,
                };
                let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
                ui.painter().circle_filled(rect.center(), 4.0, color);

                // Shortcut hints on the right, dropping the least important
                // ones until the status message keeps at least 200px.
                let hints = shortcut_hints(self.connected(), self.conn != ConnState::Disconnected);
                let room = ui.available_width() - 200.0;
                let galley = (0..=hints.len()).rev().map(|n| hints_galley(ui, &hints[..n])).find(|g| g.size().x <= room);
                let hint_w = galley.as_ref().map_or(0.0, |g| g.size().x + 8.0);
                let status_w = (ui.available_width() - hint_w).max(0.0);
                ui.allocate_ui_with_layout(egui::vec2(status_w, ui.available_height()), Layout::left_to_right(Align::Center), |ui| {
                    ui.add(egui::Label::new(&self.status).truncate());
                });
                if let Some(g) = galley {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(egui::Label::new(g).selectable(false)).on_hover_text(shortcut_help());
                    });
                }
            });
        });
        if !self.jobs.is_empty() {
            egui::Panel::bottom("jobs").show(ui, |ui| {
                ui.add_space(2.0);
                for (i, j) in self.jobs.iter().enumerate() {
                    ui.horizontal(|ui| {
                        if ui.small_button("✖").on_hover_text("Cancel this transfer").clicked() {
                            j.cancel.store(true, Ordering::Relaxed);
                        }
                        let frac = if j.total > 0 { j.done as f32 / j.total as f32 } else { 0.0 };
                        let text = if i > 0 && j.done == 0 {
                            format!("{} — waiting", j.label)
                        } else {
                            format!("{} — {}  ({} / {})", j.label, j.file, util::human_size(j.done), util::human_size(j.total))
                        };
                        ui.add(egui::ProgressBar::new(frac).text(text));
                    });
                }
                ui.add_space(2.0);
            });
        }
    }

    fn login_ui(&mut self, ctx: &egui::Context) {
        if !self.login.open {
            return;
        }
        let mut open = true;
        let connecting = self.conn == ConnState::Connecting;
        let mut do_login = false;
        let mut select: Option<Option<usize>> = None;
        egui::Window::new("Login")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.allocate_ui_with_layout(egui::vec2(590.0, 262.0), Layout::left_to_right(Align::Min), |ui| {
                    ui.vertical(|ui| {
                        ui.set_width(190.0);
                        ui.strong("Sites");
                        egui::ScrollArea::vertical().max_height(236.0).auto_shrink([false, false]).show(ui, |ui| {
                            if ui.selectable_label(self.login.selected.is_none(), "➕ New site").clicked() {
                                select = Some(None);
                            }
                            for (i, s) in self.cfg.sites.iter().enumerate() {
                                let r = ui.selectable_label(self.login.selected == Some(i), format!("🖥 {}", s.name));
                                if r.clicked() {
                                    select = Some(Some(i));
                                }
                                if r.double_clicked() {
                                    select = Some(Some(i));
                                    do_login = true;
                                }
                            }
                        });
                    });
                    ui.separator();
                    ui.vertical(|ui| {
                        ui.add_enabled_ui(!connecting, |ui| {
                            let f = &mut self.login.form;
                            egui::Grid::new("login_form").num_columns(2).spacing([10.0, 8.0]).show(ui, |ui| {
                                ui.label("Site name");
                                ui.add(egui::TextEdit::singleline(&mut f.name).hint_text("only needed to save").desired_width(250.0));
                                ui.end_row();
                                ui.label("Host name");
                                ui.horizontal(|ui| {
                                    ui.add(egui::TextEdit::singleline(&mut f.host).hint_text("example.com").desired_width(162.0));
                                    ui.label("Port");
                                    ui.add(egui::TextEdit::singleline(&mut self.login.port_text).desired_width(48.0));
                                });
                                ui.end_row();
                                ui.label("User name");
                                ui.add(egui::TextEdit::singleline(&mut f.user).desired_width(250.0));
                                ui.end_row();
                                ui.label("Password");
                                let r = ui.add(
                                    egui::TextEdit::singleline(&mut self.login.password)
                                        .password(true)
                                        .hint_text("or key passphrase — never saved")
                                        .desired_width(250.0),
                                );
                                if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                                    do_login = true;
                                }
                                ui.end_row();
                                ui.label("Private key");
                                ui.add(egui::TextEdit::singleline(&mut f.key_file).hint_text("optional, e.g. ~/.ssh/id_ed25519").desired_width(250.0));
                                ui.end_row();
                                ui.label("Remote folder");
                                ui.add(egui::TextEdit::singleline(&mut f.remote_dir).hint_text("optional start folder").desired_width(250.0));
                                ui.end_row();
                                ui.label("Local folder");
                                ui.add(egui::TextEdit::singleline(&mut f.local_dir).hint_text("optional start folder").desired_width(250.0));
                                ui.end_row();
                            });
                        });
                        ui.add_space(6.0);
                        if let Some(e) = &self.login.error {
                            ui.set_max_width(340.0);
                            ui.colored_label(ui.visuals().error_fg_color, e);
                        }
                        if connecting {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label(&self.status);
                            });
                        }
                    });
                });
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.add_enabled(!connecting, egui::Button::new("💾 Save")).clicked() {
                        self.save_site();
                    }
                    if ui.add_enabled(!connecting && self.login.selected.is_some(), egui::Button::new("🗑 Delete")).clicked() {
                        if let Some(i) = self.login.selected {
                            self.cfg.sites.remove(i);
                            self.save_cfg();
                            select = Some(None);
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if connecting {
                            if ui.button("Cancel").clicked() {
                                self.remote.send(Cmd::Disconnect);
                            }
                        } else if ui.button(RichText::new("  Login  ").strong()).clicked() {
                            do_login = true;
                        }
                    });
                });
            });
        if let Some(s) = select {
            self.select_site(s);
        }
        if do_login && !connecting {
            self.start_connect();
        }
        if !open {
            self.login.open = false;
        }
    }

    fn save_site(&mut self) {
        let mut site = match self.read_form() {
            Ok(s) => s,
            Err(e) => {
                self.login.error = Some(e);
                return;
            }
        };
        if site.name.trim().is_empty() {
            site.name = site.address();
        }
        site.name = site.name.trim().to_string();
        // Saving under an existing name updates that site.
        let idx = match self.login.selected.or_else(|| self.cfg.sites.iter().position(|s| s.name == site.name)) {
            Some(i) if i < self.cfg.sites.len() => {
                self.cfg.sites[i] = site.clone();
                i
            }
            _ => {
                self.cfg.sites.push(site.clone());
                self.cfg.sites.len() - 1
            }
        };
        self.login.selected = Some(idx);
        self.login.form = site;
        self.login.error = None;
        self.status = "Site saved".into();
        self.save_cfg();
    }

    fn host_key_ui(&mut self, ctx: &egui::Context) {
        let Some(hk) = &mut self.host_key else { return };
        let mut answer = None;
        egui::Modal::new(egui::Id::new("host_key")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.heading("Unknown server");
            ui.add_space(6.0);
            ui.label(format!("The identity of {} is not known yet. Its {} key fingerprint is:", hk.host, hk.key_type));
            ui.add_space(4.0);
            ui.monospace(&hk.fingerprint);
            ui.add_space(4.0);
            ui.label("Continue only if this matches the fingerprint given by the server's administrator.");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("Trust and remember").clicked() {
                    answer = Some(HostKeyReply::TrustAndSave);
                }
                if ui.button("Trust once").clicked() {
                    answer = Some(HostKeyReply::TrustOnce);
                }
                if ui.button("Cancel").clicked() {
                    answer = Some(HostKeyReply::Reject);
                }
            });
        });
        if let Some(a) = answer {
            if let Some(tx) = hk.reply.take() {
                let _ = tx.send(a);
            }
            self.host_key = None;
        }
    }

    fn dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.dialog else { return };
        // None = keep open, Some(true) = confirmed, Some(false) = dismissed.
        let mut outcome = None;
        let resp = egui::Modal::new(egui::Id::new("dialog")).show(ctx, |ui| {
            ui.set_max_width(440.0);
            match dialog {
                Dialog::Input { title, value, fresh, .. } => {
                    ui.heading(title.as_str());
                    ui.add_space(6.0);
                    let r = ui.add(egui::TextEdit::singleline(value).desired_width(340.0));
                    if *fresh {
                        r.request_focus();
                        *fresh = false;
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        outcome = Some(true);
                    }
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button("OK").clicked() {
                            outcome = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            outcome = Some(false);
                        }
                    });
                }
                Dialog::Confirm { title, text, ok, .. } => {
                    ui.heading(title.as_str());
                    ui.add_space(6.0);
                    ui.label(text.as_str());
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.button(ok.as_str()).clicked() {
                            outcome = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            outcome = Some(false);
                        }
                    });
                }
                Dialog::Message { title, text } => {
                    ui.heading(title.as_str());
                    ui.add_space(6.0);
                    ui.label(text.as_str());
                    ui.add_space(8.0);
                    if ui.button("OK").clicked() {
                        outcome = Some(false);
                    }
                }
            }
        });
        if outcome.is_none() && resp.should_close() {
            outcome = Some(false);
        }
        match outcome {
            Some(true) => match self.dialog.take() {
                Some(Dialog::Input { value, kind, .. }) => self.apply_input(kind, value),
                Some(Dialog::Confirm { action, .. }) => match action {
                    Pending::Delete(side, names) => self.do_delete(side, names),
                    Pending::Transfer { from, names, dest } => self.start_transfer(from, names, dest),
                },
                _ => {}
            },
            Some(false) => self.dialog = None,
            None => {}
        }
    }
}

/// Narrowest a pane may get: enough for the toolbar buttons and the start
/// of the file names.
// ------------------------------------------------------------ shortcuts

const MAC: bool = cfg!(target_os = "macos");

/// Pick the label for this platform: Ctrl/F-keys elsewhere, Cmd on macOS.
fn keys(other: &'static str, mac: &'static str) -> &'static str {
    if MAC { mac } else { other }
}

/// Short `key action` pairs for the status bar, most important first.
fn shortcut_hints(connected: bool, busy: bool) -> Vec<(&'static str, &'static str)> {
    let mut v = Vec::new();
    if connected {
        v.push((keys("F5", "Cmd+T"), "Copy"));
    }
    v.extend([
        (keys("F2", "Cmd+E"), "Rename"),
        (keys("F7", "Cmd+Shift+N"), "MkDir"),
        (keys("F8", "Cmd+Bksp"), "Delete"),
        (keys("Enter", "Return"), "Open"),
        (keys("Bksp", "Cmd+Up"), "Up"),
        ("Tab", "Switch"),
        (keys("Ctrl+R", "Cmd+R"), "Refresh"),
        (keys("Ctrl+B", "Cmd+B"), "Bookmark"),
    ]);
    v.push(if busy { (keys("Ctrl+D", "Cmd+D"), "Disconnect") } else { (keys("Ctrl+N", "Cmd+N"), "Connect") });
    v
}

fn hints_galley(ui: &egui::Ui, hints: &[(&str, &str)]) -> Arc<egui::Galley> {
    use egui::text::{LayoutJob, TextFormat};
    let font = egui::FontId::proportional(11.5);
    let key = TextFormat { font_id: font.clone(), color: ui.visuals().strong_text_color(), ..Default::default() };
    let label = TextFormat { font_id: font, color: ui.visuals().weak_text_color(), ..Default::default() };
    let mut job = LayoutJob::default();
    for (i, (k, a)) in hints.iter().enumerate() {
        if i > 0 {
            job.append("   ", 0.0, label.clone());
        }
        job.append(k, 0.0, key.clone());
        job.append(" ", 0.0, label.clone());
        job.append(a, 0.0, label.clone());
    }
    ui.fonts_mut(|f| f.layout_job(job))
}

fn shortcut_help() -> &'static str {
    if MAC {
        "Cmd+T  Copy selection to the other side\n\
         Cmd+E  Rename\n\
         Cmd+Shift+N  New folder\n\
         Cmd+Backspace / fn+Delete  Delete\n\
         Return / Cmd+Down  Open folder\n\
         Cmd+Up  Parent folder\n\
         Tab  Switch pane\n\
         Up / Down / Home / End / PgUp / PgDn  Move\n\
         Cmd+A  Select all\n\
         Cmd+R  Refresh\n\
         Cmd+B  Bookmark this folder\n\
         Cmd+N  New connection\n\
         Cmd+D  Disconnect\n\
         (F2 / F5 / F7 / F8 also work with fn)"
    } else {
        "F5 / Ctrl+T  Copy selection to the other side\n\
         F2 / Ctrl+E  Rename\n\
         F7 / Ctrl+Shift+N  New folder\n\
         F8 / Delete / Ctrl+Backspace  Delete\n\
         Enter / Ctrl+Down  Open folder\n\
         Backspace / Ctrl+Up  Parent folder\n\
         Tab  Switch pane\n\
         Up / Down / Home / End / PgUp / PgDn  Move\n\
         Ctrl+A  Select all\n\
         Ctrl+R  Refresh\n\
         Ctrl+B  Bookmark this folder\n\
         Ctrl+N  New connection\n\
         Ctrl+D  Disconnect"
    }
}

const MIN_PANE: f32 = 240.0;
const DIVIDER: f32 = 6.0;

fn clamp_split(full: egui::Rect, frac: f32) -> f32 {
    let w = full.width().max(1.0);
    let min = (MIN_PANE / w).min(0.5);
    if frac.is_finite() { frac.clamp(min, 1.0 - min) } else { 0.5 }
}

fn split_rects(full: egui::Rect, frac: f32) -> (egui::Rect, egui::Rect, egui::Rect) {
    let x = full.left() + full.width() * clamp_split(full, frac);
    let left = egui::Rect::from_min_max(full.min, egui::pos2(x - DIVIDER / 2.0, full.bottom()));
    let divider = egui::Rect::from_min_max(egui::pos2(x - DIVIDER / 2.0, full.top()), egui::pos2(x + DIVIDER / 2.0, full.bottom()));
    let right = egui::Rect::from_min_max(egui::pos2(x + DIVIDER / 2.0, full.top()), full.max);
    (left, divider, right)
}

/// True when started from a shell, where the working directory is meaningful.
fn launched_from_terminal() -> bool {
    std::env::var_os("TERM").is_some() || std::env::var_os("PROMPT").is_some() || std::env::var_os("PWD").is_some()
}

fn clean_local(p: PathBuf) -> String {
    let s = p.to_string_lossy().into_owned();
    // Strip the Windows verbatim prefix that canonicalize() adds.
    s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.handle_events();

        let mut actions: Vec<Action> = Vec::new();
        self.shortcuts(&ctx, &mut actions);

        // Files dragged in from the desktop / another file manager.
        let dropped: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().filter_map(|f| f.path.clone()).collect());
        if !dropped.is_empty() {
            self.upload_os_drop(dropped);
        }

        self.top_bars(ui, &mut actions);
        self.bottom_bars(ui);

        let connected = self.connected();
        let local_env = PaneEnv {
            title: "This computer".into(),
            active: true,
            connected,
            focused: self.focus == Side::Local,
            bookmarks: self.bookmarks_for(Side::Local),
        };
        let remote_env = PaneEnv {
            title: match (&self.conn, &self.site) {
                (ConnState::Connected, Some(s)) => s.address(),
                (ConnState::Connecting, _) => "Connecting…".into(),
                _ => "Not connected".into(),
            },
            active: connected,
            connected,
            focused: self.focus == Side::Remote,
            bookmarks: self.bookmarks_for(Side::Remote),
        };
        egui::CentralPanel::default().frame(egui::Frame::central_panel(ui.style()).inner_margin(0)).show(ui, |ui| {
            let full = ui.max_rect();
            let (left, divider, right) = split_rects(full, self.cfg.split);

            // Divider: drag to resize; the split is kept as a fraction so both
            // panes keep their proportions when the window is resized.
            let resp = ui.interact(divider, egui::Id::new("pane_divider"), Sense::click_and_drag()).on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            if resp.dragged() {
                if let Some(p) = ui.ctx().pointer_interact_pos() {
                    self.cfg.split = clamp_split(full, (p.x - full.left()) / full.width());
                }
            }
            if resp.drag_stopped() {
                self.save_cfg();
            }
            if resp.double_clicked() {
                self.cfg.split = 0.5;
                self.save_cfg();
            }
            let stroke = if resp.hovered() || resp.dragged() {
                ui.visuals().widgets.hovered.fg_stroke
            } else {
                ui.visuals().widgets.noninteractive.bg_stroke
            };
            ui.painter().vline(divider.center().x, divider.y_range(), stroke);

            for (rect, pane, env) in [(left, &mut self.local, &local_env), (right, &mut self.remote_pane, &remote_env)] {
                let inner = rect.shrink(4.0);
                let mut child = ui.new_child(egui::UiBuilder::new().max_rect(inner).id_salt(pane.side).layout(Layout::top_down(Align::Min)));
                child.set_clip_rect(rect.intersect(ui.clip_rect()));
                pane_ui(&mut child, pane, env, &mut actions);
            }
        });

        crate::pane::drag_overlay(&ctx);

        self.login_ui(&ctx);
        self.dialog_ui(&ctx);
        self.host_key_ui(&ctx);

        for a in actions {
            self.apply(a);
        }
    }
}
