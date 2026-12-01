//! Background SSH/SFTP worker.
//!
//! The UI thread sends [`Cmd`]s and receives [`Event`]s; everything network
//! related runs on a tokio runtime owned by a dedicated thread, so the UI
//! never blocks on the network.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use russh::client;
use russh::keys::agent::AgentIdentity;
use russh::keys::agent::client::AgentClient;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use russh_sftp::client::SftpSession;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::sync;

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub size: u64,
    /// Seconds since the Unix epoch.
    pub mtime: Option<i64>,
    /// Unix permission bits, when known.
    pub perms: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Login password; doubles as the passphrase of `key_file` if encrypted.
    pub password: String,
    pub key_file: String,
}

pub enum HostKeyReply {
    TrustAndSave,
    TrustOnce,
    Reject,
}

#[derive(Clone)]
pub struct Job {
    pub id: u64,
    pub cancel: Arc<AtomicBool>,
}

pub enum Cmd {
    Connect(ConnectParams),
    Disconnect,
    List(String),
    Mkdir(String),
    Rename {
        from: String,
        to: String,
    },
    /// Delete files and directories (recursively).
    Delete(Vec<String>),
    Upload {
        job: Job,
        sources: Vec<PathBuf>,
        dest_dir: String,
    },
    Download {
        job: Job,
        sources: Vec<String>,
        dest_dir: PathBuf,
    },
    /// Download files and folders into a single zip file on this computer.
    DownloadZip {
        job: Job,
        sources: Vec<String>,
        zip_path: PathBuf,
    },
    /// Walk both folders for a synchronisation preview.
    SyncScan {
        id: u64,
        local: String,
        remote: String,
        cancel: Arc<AtomicBool>,
    },
    SyncRun {
        job: Job,
        local_root: String,
        remote_root: String,
        ops: Vec<sync::Op>,
    },
    #[doc(hidden)]
    ConnectDone(u64, Result<Box<Conn>, String>),
}

pub enum Event {
    Status(String),
    HostKey {
        host: String,
        key_type: String,
        fingerprint: String,
        reply: oneshot::Sender<HostKeyReply>,
    },
    Connected {
        home: String,
    },
    ConnectFailed(String),
    Disconnected(String),
    Listing {
        requested: String,
        /// Canonical path and its entries.
        result: Result<(String, Vec<Entry>), String>,
    },
    /// A remote mkdir/rename/delete finished.
    OpDone(Result<String, String>),
    Progress {
        id: u64,
        file: String,
        done: u64,
        total: u64,
    },
    JobDone {
        id: u64,
        /// Which panes may have changed and need a refresh.
        local_changed: bool,
        remote_changed: bool,
        result: Result<String, String>,
    },
    SyncScanned {
        id: u64,
        result: Result<sync::Scan, String>,
    },
}

/// Handle owned by the UI.
pub struct Remote {
    tx: mpsc::UnboundedSender<Cmd>,
    pub events: std::sync::mpsc::Receiver<Event>,
}

impl Remote {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (etx, erx) = std::sync::mpsc::channel();
        let out = Out { tx: etx, ctx };
        let itx = tx.clone();
        std::thread::Builder::new()
            .name("ezscp-net".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("failed to start tokio runtime");
                rt.block_on(run(rx, itx, out));
            })
            .expect("failed to spawn network thread");
        Remote { tx, events: erx }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }
}

#[derive(Clone)]
struct Out {
    tx: std::sync::mpsc::Sender<Event>,
    ctx: egui::Context,
}

impl Out {
    fn send(&self, ev: Event) {
        let _ = self.tx.send(ev);
        self.ctx.request_repaint();
    }
    fn status(&self, s: impl Into<String>) {
        self.send(Event::Status(s.into()));
    }
}

pub struct Conn {
    handle: client::Handle<ClientHandler>,
    sftp: Arc<SftpSession>,
}

struct ClientHandler {
    host: String,
    port: u16,
    out: Out,
}

impl client::Handler for ClientHandler {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            bail!("the server presented a host certificate, which is not supported");
        };
        match russh::keys::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => return Ok(true),
            Err(russh::keys::Error::KeyChanged { line }) => bail!(
                "HOST KEY MISMATCH for {}: the server's key differs from the one saved in \
                 ~/.ssh/known_hosts (line {line}). This can mean someone is intercepting the \
                 connection. If the server was legitimately reinstalled, remove that line and \
                 reconnect.",
                self.host
            ),
            // Unknown host, or no known_hosts file yet: ask the user.
            Ok(false) | Err(_) => {}
        }
        let (tx, rx) = oneshot::channel();
        self.out.send(Event::HostKey {
            host: format!("{}:{}", self.host, self.port),
            key_type: key.algorithm().to_string(),
            fingerprint: key.fingerprint(HashAlg::Sha256).to_string(),
            reply: tx,
        });
        match rx.await.unwrap_or(HostKeyReply::Reject) {
            HostKeyReply::TrustAndSave => {
                if let Err(e) = russh::keys::known_hosts::learn_known_hosts(&self.host, self.port, key)
                {
                    self.out.status(format!("Could not save host key: {e}"));
                }
                Ok(true)
            }
            HostKeyReply::TrustOnce => Ok(true),
            HostKeyReply::Reject => bail!("host key was not accepted"),
        }
    }
}

async fn run(mut rx: mpsc::UnboundedReceiver<Cmd>, itx: mpsc::UnboundedSender<Cmd>, out: Out) {
    let mut conn: Option<Box<Conn>> = None;
    let mut connecting: Option<tokio::task::JoinHandle<()>> = None;
    let mut generation: u64 = 0;
    // Transfers run one at a time, in the order they were queued.
    let xfer_lock = Arc::new(Mutex::new(()));
    let mut tick = tokio::time::interval(Duration::from_secs(1));

    loop {
        let cmd = tokio::select! {
            cmd = rx.recv() => match cmd { Some(c) => c, None => break },
            _ = tick.tick() => {
                if conn.as_ref().is_some_and(|c| c.handle.is_closed()) {
                    conn = None;
                    out.send(Event::Disconnected("Connection lost".into()));
                }
                continue;
            }
        };

        match cmd {
            Cmd::Connect(params) => {
                if let Some(h) = connecting.take() {
                    h.abort();
                }
                if let Some(c) = conn.take() {
                    close(c).await;
                }
                generation += 1;
                let (out2, itx2, generation2) = (out.clone(), itx.clone(), generation);
                connecting = Some(tokio::spawn(async move {
                    let res = connect(params, out2).await.map(Box::new);
                    let _ = itx2.send(Cmd::ConnectDone(generation2, res.map_err(|e| format!("{e:#}"))));
                }));
            }
            Cmd::ConnectDone(g, res) => {
                if g != generation {
                    if let Ok(c) = res {
                        close(c).await;
                    }
                    continue;
                }
                connecting = None;
                match res {
                    Ok(c) => {
                        let home = c
                            .sftp
                            .canonicalize(".")
                            .await
                            .unwrap_or_else(|_| "/".into());
                        conn = Some(c);
                        out.send(Event::Connected { home });
                    }
                    Err(e) => out.send(Event::ConnectFailed(e)),
                }
            }
            Cmd::Disconnect => {
                generation += 1;
                if let Some(h) = connecting.take() {
                    h.abort();
                }
                if let Some(c) = conn.take() {
                    close(c).await;
                }
                out.send(Event::Disconnected("Disconnected".into()));
            }
            Cmd::List(path) => {
                let Some(c) = &conn else { continue };
                let (sftp, out) = (c.sftp.clone(), out.clone());
                tokio::spawn(async move {
                    let result = list(&sftp, &path).await.map_err(|e| format!("{e:#}"));
                    out.send(Event::Listing { requested: path, result });
                });
            }
            Cmd::Mkdir(path) => {
                let Some(c) = &conn else { continue };
                let (sftp, out) = (c.sftp.clone(), out.clone());
                tokio::spawn(async move {
                    let r = sftp.create_dir(path.as_str()).await;
                    out.send(Event::OpDone(match r {
                        Ok(()) => Ok(format!("Created {path}")),
                        Err(e) => Err(format!("Cannot create {path}: {e}")),
                    }));
                });
            }
            Cmd::Rename { from, to } => {
                let Some(c) = &conn else { continue };
                let (sftp, out) = (c.sftp.clone(), out.clone());
                tokio::spawn(async move {
                    // Plain SFTP rename fails if the target exists, so nothing is overwritten.
                    let r = sftp.rename(from.as_str(), to.as_str()).await;
                    out.send(Event::OpDone(match r {
                        Ok(()) => Ok(format!("Renamed to {to}")),
                        Err(e) => Err(format!("Cannot rename {from}: {e}")),
                    }));
                });
            }
            Cmd::Delete(paths) => {
                let Some(c) = &conn else { continue };
                let (sftp, out) = (c.sftp.clone(), out.clone());
                tokio::spawn(async move {
                    let n = paths.len();
                    let mut result = Ok(format!("Deleted {n} item(s)"));
                    for p in paths {
                        out.status(format!("Deleting {p}…"));
                        if let Err(e) = remove_recursive(&sftp, p.clone()).await {
                            result = Err(format!("Cannot delete {p}: {e:#}"));
                            break;
                        }
                    }
                    out.send(Event::OpDone(result));
                });
            }
            Cmd::Upload { job, sources, dest_dir } => {
                let Some(c) = &conn else {
                    out.send(Event::JobDone { id: job.id, local_changed: false, remote_changed: true, result: Err("Not connected".into()) });
                    continue;
                };
                let (sftp, out, lock) = (c.sftp.clone(), out.clone(), xfer_lock.clone());
                tokio::spawn(async move {
                    let _guard = lock.lock().await;
                    let mut prog = Prog::new(out.clone(), &job);
                    let result = upload(&sftp, sources, dest_dir, &mut prog).await;
                    out.send(Event::JobDone { id: job.id, local_changed: false, remote_changed: true, result: result.map_err(|e| format!("{e:#}")) });
                });
            }
            Cmd::Download { job, sources, dest_dir } => {
                let Some(c) = &conn else {
                    out.send(Event::JobDone { id: job.id, local_changed: true, remote_changed: false, result: Err("Not connected".into()) });
                    continue;
                };
                let (sftp, out, lock) = (c.sftp.clone(), out.clone(), xfer_lock.clone());
                tokio::spawn(async move {
                    let _guard = lock.lock().await;
                    let mut prog = Prog::new(out.clone(), &job);
                    let result = download(&sftp, sources, dest_dir, &mut prog).await;
                    out.send(Event::JobDone { id: job.id, local_changed: true, remote_changed: false, result: result.map_err(|e| format!("{e:#}")) });
                });
            }
            Cmd::DownloadZip { job, sources, zip_path } => {
                let Some(c) = &conn else {
                    out.send(Event::JobDone { id: job.id, local_changed: true, remote_changed: false, result: Err("Not connected".into()) });
                    continue;
                };
                let (sftp, out, lock) = (c.sftp.clone(), out.clone(), xfer_lock.clone());
                tokio::spawn(async move {
                    let _guard = lock.lock().await;
                    let mut prog = Prog::new(out.clone(), &job);
                    let result = download_zip(&sftp, sources, zip_path, &mut prog).await;
                    out.send(Event::JobDone { id: job.id, local_changed: true, remote_changed: false, result: result.map_err(|e| format!("{e:#}")) });
                });
            }
            Cmd::SyncScan { id, local, remote, cancel } => {
                let Some(c) = &conn else {
                    out.send(Event::SyncScanned { id, result: Err("Not connected".into()) });
                    continue;
                };
                let (sftp, out) = (c.sftp.clone(), out.clone());
                tokio::spawn(async move {
                    let result = sync_scan(&sftp, &local, &remote, &cancel, &out).await.map_err(|e| format!("{e:#}"));
                    out.send(Event::SyncScanned { id, result });
                });
            }
            Cmd::SyncRun { job, local_root, remote_root, ops } => {
                let Some(c) = &conn else {
                    out.send(Event::JobDone { id: job.id, local_changed: true, remote_changed: true, result: Err("Not connected".into()) });
                    continue;
                };
                let (sftp, out, lock) = (c.sftp.clone(), out.clone(), xfer_lock.clone());
                tokio::spawn(async move {
                    let _guard = lock.lock().await;
                    let mut prog = Prog::new(out.clone(), &job);
                    let result = sync_run(&sftp, PathBuf::from(local_root), remote_root, ops, &mut prog).await;
                    out.send(Event::JobDone { id: job.id, local_changed: true, remote_changed: true, result: result.map_err(|e| format!("{e:#}")) });
                });
            }
        }
    }
}

async fn close(c: Box<Conn>) {
    let _ = c.sftp.close().await;
    let _ = c
        .handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await;
}

// ---------------------------------------------------------------- connect

async fn connect(p: ConnectParams, out: Out) -> Result<Conn> {
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        nodelay: true,
        ..Default::default()
    });
    out.status(format!("Connecting to {}:{}…", p.host, p.port));
    let stream = tokio::time::timeout(
        Duration::from_secs(20),
        tokio::net::TcpStream::connect((p.host.as_str(), p.port)),
    )
    .await
    .map_err(|_| anyhow!("connection to {}:{} timed out", p.host, p.port))?
    .with_context(|| format!("cannot connect to {}:{}", p.host, p.port))?;
    let _ = stream.set_nodelay(true);

    let handler = ClientHandler { host: p.host.clone(), port: p.port, out: out.clone() };
    let mut handle = client::connect_stream(config, stream, handler).await?;

    out.status(format!("Authenticating as {}…", p.user));
    authenticate(&mut handle, &p).await?;

    out.status("Starting SFTP session…");
    let channel = handle.channel_open_session().await?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .context("the server refused the SFTP subsystem")?;
    let sftp = SftpSession::new(channel.into_stream()).await?;
    sftp.set_timeout(60);
    Ok(Conn { handle, sftp: Arc::new(sftp) })
}

pub fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/").or_else(|| p.strip_prefix("~\\")) {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if p == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(p)
}

async fn authenticate(h: &mut client::Handle<ClientHandler>, p: &ConnectParams) -> Result<()> {
    let user = p.user.as_str();
    let rsa_hash = h.best_supported_rsa_hash().await?.flatten();
    let mut tried: Vec<&str> = Vec::new();

    // 1. Explicit key file.
    if !p.key_file.trim().is_empty() {
        let path = expand_tilde(p.key_file.trim());
        let pass = (!p.password.is_empty()).then_some(p.password.as_str());
        let key = load_secret_key(&path, pass).map_err(|e| {
            anyhow!(
                "cannot load private key {}: {e}. If the key is passphrase-protected, \
                 type the passphrase into the password field.",
                path.display()
            )
        })?;
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
        if h.authenticate_publickey(user, key).await?.success() {
            return Ok(());
        }
        tried.push("key file");
    }

    // 2. SSH agent.
    if agent_auth(h, user, rsa_hash).await {
        return Ok(());
    }
    tried.push("ssh-agent");

    // 3. Unencrypted default keys (only when no key file was given, to keep
    //    the number of attempts below the server's limit).
    if p.key_file.trim().is_empty() {
        if let Some(home) = dirs::home_dir() {
            for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
                let Ok(key) = load_secret_key(home.join(".ssh").join(name), None) else {
                    continue;
                };
                let key = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
                if h.authenticate_publickey(user, key).await?.success() {
                    return Ok(());
                }
            }
            tried.push("default keys");
        }
    }

    // 4. Password, then keyboard-interactive answering every prompt with it.
    if !p.password.is_empty() {
        if h.authenticate_password(user, p.password.as_str()).await?.success() {
            return Ok(());
        }
        tried.push("password");

        use client::KeyboardInteractiveAuthResponse as K;
        let mut resp = h.authenticate_keyboard_interactive_start(user, None::<String>).await?;
        for _ in 0..3 {
            match resp {
                K::Success => return Ok(()),
                K::Failure { .. } => break,
                K::InfoRequest { prompts, .. } => {
                    let answers = prompts.iter().map(|_| p.password.clone()).collect();
                    resp = h.authenticate_keyboard_interactive_respond(answers).await?;
                }
            }
        }
        if matches!(resp, K::Success) {
            return Ok(());
        }
    }

    bail!(
        "authentication failed for {user} (tried: {}){}",
        tried.join(", "),
        if p.password.is_empty() { " — no password was entered" } else { "" }
    )
}

async fn agent_auth(h: &mut client::Handle<ClientHandler>, user: &str, rsa_hash: Option<HashAlg>) -> bool {
    #[cfg(unix)]
    {
        match AgentClient::connect_env().await {
            Ok(agent) => agent_auth_with(agent, h, user, rsa_hash).await,
            Err(_) => false,
        }
    }
    #[cfg(windows)]
    {
        if let Ok(agent) = AgentClient::connect_named_pipe(r"\\.\pipe\openssh-ssh-agent").await {
            if agent_auth_with(agent, h, user, rsa_hash).await {
                return true;
            }
        }
        match AgentClient::connect_pageant().await {
            Ok(agent) => agent_auth_with(agent, h, user, rsa_hash).await,
            Err(_) => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (h, user, rsa_hash);
        false
    }
}

async fn agent_auth_with<S>(
    mut agent: AgentClient<S>,
    h: &mut client::Handle<ClientHandler>,
    user: &str,
    rsa_hash: Option<HashAlg>,
) -> bool
where
    S: russh::keys::agent::client::AgentStream + Send + Unpin + 'static,
{
    let Ok(ids) = agent.request_identities().await else {
        return false;
    };
    // Servers typically allow ~6 attempts in total; don't burn them all here.
    for id in ids.into_iter().take(4) {
        let AgentIdentity::PublicKey { key, .. } = id else {
            continue;
        };
        let hash = if key.algorithm().is_rsa() { rsa_hash } else { None };
        if let Ok(r) = h.authenticate_publickey_with(user, key, hash, &mut agent).await {
            if r.success() {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------- file ops

pub fn join_remote(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub fn remote_parent(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) | None => "/".into(),
        Some(i) => trimmed[..i].into(),
    }
}

fn remote_name(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or(path)
}

/// Names coming from the server must be plain file names: a hostile server
/// must not be able to write outside the chosen download directory.
fn safe_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\\') && !name.contains('\0')
}

async fn list(sftp: &SftpSession, path: &str) -> Result<(String, Vec<Entry>)> {
    let canon = sftp.canonicalize(path).await?;
    let mut entries = Vec::new();
    for e in sftp.read_dir(canon.as_str()).await? {
        let name = e.file_name();
        if name == "." || name == ".." {
            continue;
        }
        let mut md = e.metadata();
        let ft = md.file_type();
        let is_link = ft.is_symlink();
        let mut is_dir = ft.is_dir();
        if is_link {
            // Resolve the link so directories behind links can be entered.
            if let Ok(target) = sftp.metadata(join_remote(&canon, &name)).await {
                is_dir = target.file_type().is_dir();
                md = target;
            }
        }
        entries.push(Entry {
            name,
            is_dir,
            is_link,
            size: md.size.unwrap_or(0),
            mtime: md.mtime.map(i64::from),
            perms: md.permissions,
        });
    }
    Ok((canon, entries))
}

fn remove_recursive(sftp: &SftpSession, path: String) -> std::pin::Pin<Box<dyn Future<Output = Result<()>> + Send + '_>> {
    Box::pin(async move {
        // lstat: a symlink to a directory is removed as a link, never followed.
        let md = sftp.symlink_metadata(path.as_str()).await?;
        if md.file_type().is_dir() {
            for e in sftp.read_dir(path.as_str()).await? {
                let name = e.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                remove_recursive(sftp, join_remote(&path, &name)).await?;
            }
            sftp.remove_dir(path.as_str()).await?;
        } else {
            sftp.remove_file(path.as_str()).await?;
        }
        Ok(())
    })
}

struct Prog {
    out: Out,
    id: u64,
    cancel: Arc<AtomicBool>,
    done: u64,
    total: u64,
    last: Instant,
}

impl Prog {
    fn new(out: Out, job: &Job) -> Self {
        Prog { out, id: job.id, cancel: job.cancel.clone(), done: 0, total: 0, last: Instant::now() - Duration::from_secs(1) }
    }
    fn check(&self) -> Result<()> {
        if self.cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        Ok(())
    }
    fn report(&mut self, file: &str, force: bool) {
        if force || self.last.elapsed() > Duration::from_millis(80) {
            self.last = Instant::now();
            self.out.send(Event::Progress { id: self.id, file: file.to_string(), done: self.done, total: self.total });
        }
    }
}

const BUF: usize = 256 * 1024;

async fn copy<R, W>(src: &mut R, dst: &mut W, label: &str, prog: &mut Prog) -> Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; BUF];
    prog.report(label, true);
    loop {
        prog.check()?;
        let n = src.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        dst.write_all(&buf[..n]).await?;
        prog.done += n as u64;
        prog.report(label, false);
    }
    dst.flush().await?;
    dst.shutdown().await?;
    Ok(())
}

async fn upload(sftp: &SftpSession, sources: Vec<PathBuf>, dest_dir: String, prog: &mut Prog) -> Result<String> {
    // Scan first so the total size is known.
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<(PathBuf, String, u64)> = Vec::new();
    let mut skipped = 0usize;
    let mut stack: Vec<(PathBuf, String)> = Vec::new();
    for src in sources {
        let name = src
            .file_name()
            .ok_or_else(|| anyhow!("cannot upload {}", src.display()))?
            .to_string_lossy()
            .into_owned();
        stack.push((src, join_remote(&dest_dir, &name)));
    }
    prog.out.send(Event::Progress { id: prog.id, file: "Scanning…".into(), done: 0, total: 0 });
    let top_level = stack.len();
    let mut seen = 0usize;
    while let Some((local, remote)) = stack.pop() {
        prog.check()?;
        seen += 1;
        let lmd = tokio::fs::symlink_metadata(&local).await.with_context(|| format!("cannot read {}", local.display()))?;
        if lmd.is_dir() {
            dirs.push(remote.clone());
            let mut rd = tokio::fs::read_dir(&local).await.with_context(|| format!("cannot read {}", local.display()))?;
            while let Some(e) = rd.next_entry().await? {
                let name = e.file_name().to_string_lossy().into_owned();
                stack.push((e.path(), join_remote(&remote, &name)));
            }
        } else {
            // Follows symlinks to files; symlinked directories below the top
            // level are skipped so link cycles cannot recurse forever.
            match tokio::fs::metadata(&local).await {
                Ok(md) if md.is_file() => {
                    prog.total += md.len();
                    files.push((local, remote, md.len()));
                }
                Ok(md) if md.is_dir() && seen <= top_level => {
                    dirs.push(remote.clone());
                    let mut rd = tokio::fs::read_dir(&local).await?;
                    while let Some(e) = rd.next_entry().await? {
                        let name = e.file_name().to_string_lossy().into_owned();
                        stack.push((e.path(), join_remote(&remote, &name)));
                    }
                }
                _ => skipped += 1,
            }
        }
    }

    // Parents were pushed before their children, so this order is safe.
    for d in &dirs {
        prog.check()?;
        if sftp.create_dir(d.as_str()).await.is_err() {
            let exists = sftp.metadata(d.as_str()).await.map(|m| m.file_type().is_dir()).unwrap_or(false);
            if !exists {
                bail!("cannot create remote directory {d}");
            }
        }
    }

    let n = files.len();
    for (local, remote, _) in files {
        prog.check()?;
        let label = remote_name(&remote).to_string();
        put_file(sftp, &local, &remote, &label, prog).await?;
    }
    prog.report("", true);
    Ok(summary("Uploaded", n, prog.done, skipped))
}

async fn download(sftp: &SftpSession, sources: Vec<String>, dest_dir: PathBuf, prog: &mut Prog) -> Result<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(String, PathBuf, Option<u32>)> = Vec::new();
    let mut skipped = 0usize;
    let mut stack: Vec<(String, PathBuf, bool)> = Vec::new();
    for src in sources {
        let name = remote_name(&src).to_string();
        if !safe_name(&name) {
            bail!("refusing unsafe file name {name:?}");
        }
        stack.push((src, dest_dir.join(&name), true));
    }
    prog.out.send(Event::Progress { id: prog.id, file: "Scanning…".into(), done: 0, total: 0 });
    while let Some((remote, local, top)) = stack.pop() {
        prog.check()?;
        let lmd = sftp.symlink_metadata(remote.as_str()).await.with_context(|| format!("cannot read {remote}"))?;
        let mut ft = lmd.file_type();
        let mut md = lmd;
        if ft.is_symlink() {
            match sftp.metadata(remote.as_str()).await {
                Ok(t) => {
                    ft = t.file_type();
                    md = t;
                    // As with uploads: only follow directory links picked explicitly.
                    if ft.is_dir() && !top {
                        skipped += 1;
                        continue;
                    }
                }
                Err(_) => {
                    skipped += 1;
                    continue;
                }
            }
        }
        if ft.is_dir() {
            dirs.push(local.clone());
            for e in sftp.read_dir(remote.as_str()).await.with_context(|| format!("cannot read {remote}"))? {
                let name = e.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                if !safe_name(&name) {
                    skipped += 1;
                    continue;
                }
                stack.push((join_remote(&remote, &name), local.join(&name), false));
            }
        } else if ft.is_file() {
            prog.total += md.size.unwrap_or(0);
            files.push((remote, local, md.mtime));
        } else {
            skipped += 1;
        }
    }

    for d in &dirs {
        tokio::fs::create_dir_all(d).await.with_context(|| format!("cannot create {}", d.display()))?;
    }

    let n = files.len();
    for (remote, local, mtime) in files {
        prog.check()?;
        let label = remote_name(&remote).to_string();
        get_file(sftp, &remote, &local, mtime, &label, prog).await?;
    }
    prog.report("", true);
    Ok(summary("Downloaded", n, prog.done, skipped))
}

fn summary(verb: &str, files: usize, bytes: u64, skipped: usize) -> String {
    let mut s = format!("{verb} {files} file(s), {}", crate::util::human_size(bytes));
    if skipped > 0 {
        s.push_str(&format!(" — skipped {skipped} link(s)/special file(s)"));
    }
    s
}

/// Name of the temporary file a transfer writes before renaming it into place,
/// so an interrupted transfer never destroys the previous version.
fn part_name(name: &str) -> String {
    format!(".{name}.ezscp-part")
}

fn mtime_secs(md: &std::fs::Metadata) -> Option<i64> {
    let t = md.modified().ok()?;
    Some(match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    })
}

/// Upload one file, keeping its modification time.
async fn put_file(sftp: &SftpSession, local: &std::path::Path, remote: &str, label: &str, prog: &mut Prog) -> Result<()> {
    let tmp = join_remote(&remote_parent(remote), &part_name(remote_name(remote)));
    let mut src = tokio::fs::File::open(local).await.with_context(|| format!("cannot open {}", local.display()))?;
    let mtime = src.metadata().await.ok().as_ref().and_then(mtime_secs);
    let mut dst = sftp.create(tmp.as_str()).await.with_context(|| format!("cannot create remote file {tmp}"))?;
    if let Err(e) = copy(&mut src, &mut dst, label, prog).await {
        drop(dst);
        let _ = sftp.remove_file(tmp.as_str()).await;
        return Err(e.context(format!("uploading {label}")));
    }
    drop(dst);
    if let Some(m) = mtime.and_then(|m| u32::try_from(m).ok()) {
        let attrs = russh_sftp::protocol::FileAttributes { atime: Some(m), mtime: Some(m), ..Default::default() };
        let _ = sftp.set_metadata(tmp.as_str(), attrs).await;
    }
    // SFTP v3 rename refuses to replace a file, so remove the old one first.
    if sftp.rename(tmp.as_str(), remote).await.is_err() {
        let _ = sftp.remove_file(remote).await;
        if let Err(e) = sftp.rename(tmp.as_str(), remote).await {
            let _ = sftp.remove_file(tmp.as_str()).await;
            bail!("cannot replace remote file {remote}: {e}");
        }
    }
    Ok(())
}

/// Download one file, keeping its modification time.
async fn get_file(sftp: &SftpSession, remote: &str, local: &std::path::Path, mtime: Option<u32>, label: &str, prog: &mut Prog) -> Result<()> {
    let name = local.file_name().ok_or_else(|| anyhow!("bad local path {}", local.display()))?.to_string_lossy();
    let tmp = local.with_file_name(part_name(&name));
    let mut src = sftp.open(remote).await.with_context(|| format!("cannot open remote file {remote}"))?;
    let mut dst = tokio::fs::File::create(&tmp).await.with_context(|| format!("cannot create {}", tmp.display()))?;
    if let Err(e) = copy(&mut src, &mut dst, label, prog).await {
        drop(dst);
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.context(format!("downloading {label}")));
    }
    let dst = dst.into_std().await;
    if let Some(m) = mtime {
        let _ = dst.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(m.into()));
    }
    drop(dst);
    // rename() replaces an existing file atomically (also on Windows).
    if let Err(e) = tokio::fs::rename(&tmp, local).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        bail!("cannot replace {}: {e}", local.display());
    }
    Ok(())
}

// ---------------------------------------------------------------- sync

fn local_rel(root: &std::path::Path, rel: &str) -> PathBuf {
    rel.split('/').fold(root.to_path_buf(), |p, c| p.join(c))
}

fn scan_local(root: &std::path::Path, cancel: &AtomicBool, out: &Out) -> Result<(sync::Tree, usize)> {
    let mut tree = sync::Tree::default();
    let mut skipped = 0;
    let mut stack = vec![String::new()];
    let mut n = 0usize;
    while let Some(rel) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let dir = if rel.is_empty() { root.to_path_buf() } else { local_rel(root, &rel) };
        for e in std::fs::read_dir(&dir).with_context(|| format!("cannot read {}", dir.display()))? {
            let e = e?;
            let Some(name) = e.file_name().to_str().map(str::to_string) else {
                skipped += 1;
                continue;
            };
            if name.ends_with(".ezscp-part") {
                continue;
            }
            let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            // symlink_metadata: links are skipped, never followed.
            let md = e.path().symlink_metadata()?;
            if md.is_dir() {
                tree.dirs.insert(child.clone());
                stack.push(child);
            } else if md.is_file() {
                tree.files.insert(child, sync::Stat { size: md.len(), mtime: mtime_secs(&md).unwrap_or(0) });
            } else {
                skipped += 1;
            }
            n += 1;
            if n % 500 == 0 {
                out.status(format!("Scanning local folder… {n} items"));
            }
        }
    }
    Ok((tree, skipped))
}

async fn scan_remote(sftp: &SftpSession, root: &str, cancel: &AtomicBool, out: &Out) -> Result<(sync::Tree, usize)> {
    let mut tree = sync::Tree::default();
    let mut skipped = 0;
    let mut stack = vec![String::new()];
    let mut n = 0usize;
    while let Some(rel) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let dir = if rel.is_empty() { root.to_string() } else { join_remote(root, &rel) };
        for e in sftp.read_dir(dir.as_str()).await.with_context(|| format!("cannot read {dir}"))? {
            let name = e.file_name();
            if name == "." || name == ".." || name.ends_with(".ezscp-part") {
                continue;
            }
            if !safe_name(&name) {
                skipped += 1;
                continue;
            }
            let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
            // read_dir reports lstat data: links show up as links and are skipped.
            let md = e.metadata();
            let ft = md.file_type();
            if ft.is_dir() {
                tree.dirs.insert(child.clone());
                stack.push(child);
            } else if ft.is_file() {
                tree.files.insert(child, sync::Stat { size: md.size.unwrap_or(0), mtime: md.mtime.map_or(0, i64::from) });
            } else {
                skipped += 1;
            }
            n += 1;
            if n % 500 == 0 {
                out.status(format!("Scanning remote folder… {n} items"));
            }
        }
    }
    Ok((tree, skipped))
}

async fn sync_scan(sftp: &SftpSession, local: &str, remote: &str, cancel: &Arc<AtomicBool>, out: &Out) -> Result<sync::Scan> {
    let local_root = crate::util::clean_local(std::fs::canonicalize(expand_tilde(local)).with_context(|| format!("cannot open local folder {local}"))?);
    let remote_root = sftp.canonicalize(remote).await.with_context(|| format!("cannot open remote folder {remote}"))?;
    if !sftp.metadata(remote_root.as_str()).await?.file_type().is_dir() {
        bail!("{remote_root} is not a folder");
    }
    out.status("Scanning local folder…");
    let (root, c, o) = (PathBuf::from(&local_root), cancel.clone(), out.clone());
    let (ltree, lskip) = tokio::task::spawn_blocking(move || scan_local(&root, &c, &o)).await??;
    out.status("Scanning remote folder…");
    let (rtree, rskip) = scan_remote(sftp, &remote_root, cancel, out).await?;
    out.status("Compared folders");
    Ok(sync::Scan { local_root, remote_root, local: ltree, remote: rtree, skipped: lskip + rskip })
}

async fn sync_run(sftp: &SftpSession, local_root: PathBuf, remote_root: String, ops: Vec<sync::Op>, prog: &mut Prog) -> Result<String> {
    use sync::Op;
    prog.total = ops.iter().map(Op::size).sum();
    let (mut up, mut down, mut copies) = (0usize, 0usize, 0usize);
    let mut failed: Vec<String> = Vec::new();
    for op in ops {
        prog.check()?;
        let r: Result<()> = async {
            match &op {
                Op::MkdirLocal(rel) => Ok(tokio::fs::create_dir_all(local_rel(&local_root, rel)).await?),
                Op::MkdirRemote(rel) => {
                    let p = join_remote(&remote_root, rel);
                    if sftp.create_dir(p.as_str()).await.is_err() && !sftp.metadata(p.as_str()).await.is_ok_and(|m| m.file_type().is_dir()) {
                        bail!("cannot create remote folder {p}");
                    }
                    Ok(())
                }
                Op::Upload { rel, .. } => {
                    put_file(sftp, &local_rel(&local_root, rel), &join_remote(&remote_root, rel), rel, prog).await?;
                    up += 1;
                    Ok(())
                }
                Op::Download { rel, .. } => {
                    let remote = join_remote(&remote_root, rel);
                    let mtime = sftp.metadata(remote.as_str()).await?.mtime;
                    get_file(sftp, &remote, &local_rel(&local_root, rel), mtime, rel, prog).await?;
                    down += 1;
                    Ok(())
                }
                Op::RenameLocal { from, to } => {
                    let to = local_rel(&local_root, to);
                    if tokio::fs::symlink_metadata(&to).await.is_ok() {
                        bail!("{} already exists", to.display());
                    }
                    tokio::fs::rename(local_rel(&local_root, from), &to).await?;
                    copies += 1;
                    Ok(())
                }
                Op::RenameRemote { from, to } => {
                    sftp.rename(join_remote(&remote_root, from), join_remote(&remote_root, to)).await?;
                    copies += 1;
                    Ok(())
                }
            }
        }
        .await;
        if let Err(e) = r {
            prog.check()?;
            let what = match &op {
                Op::MkdirLocal(p) | Op::MkdirRemote(p) => p,
                Op::Upload { rel, .. } | Op::Download { rel, .. } => rel,
                Op::RenameLocal { from, .. } | Op::RenameRemote { from, .. } => from,
            };
            failed.push(format!("{what}: {e:#}"));
        }
    }
    prog.report("", true);
    let mut msg = format!("Sync finished: {up} uploaded, {down} downloaded");
    if copies > 0 {
        msg.push_str(&format!(", {copies} kept as copies"));
    }
    if failed.is_empty() {
        Ok(msg)
    } else {
        let mut text = format!("{msg}, {} failed:\n\n", failed.len());
        for f in failed.iter().take(10) {
            text.push_str(&format!("  • {f}\n"));
        }
        if failed.len() > 10 {
            text.push_str("  …\n");
        }
        Err(anyhow!(text))
    }
}

// ---------------------------------------------------------------- zip

struct ZipItem {
    /// Path inside the archive, `/`-separated.
    name: String,
    remote: String,
    is_dir: bool,
    size: u64,
    mtime: Option<u32>,
    perms: Option<u32>,
}

type Zip = zip::ZipWriter<std::io::BufWriter<std::fs::File>>;

fn zip_time(mtime: Option<u32>) -> zip::DateTime {
    use chrono::{Datelike, TimeZone, Timelike};
    mtime
        .and_then(|m| chrono::Local.timestamp_opt(m.into(), 0).single())
        .and_then(|t| {
            zip::DateTime::from_date_and_time(t.year() as u16, t.month() as u8, t.day() as u8, t.hour() as u8, t.minute() as u8, t.second() as u8).ok()
        })
        .unwrap_or_default()
}

async fn download_zip(sftp: &SftpSession, sources: Vec<String>, zip_path: PathBuf, prog: &mut Prog) -> Result<String> {
    // Scan first so the total size is known.
    let mut items: Vec<ZipItem> = Vec::new();
    let mut skipped = 0usize;
    let mut stack: Vec<(String, String, bool)> = Vec::new();
    for src in sources.iter().rev() {
        let name = remote_name(src).to_string();
        if !safe_name(&name) {
            bail!("refusing unsafe file name {name:?}");
        }
        stack.push((src.clone(), name, true));
    }
    prog.out.send(Event::Progress { id: prog.id, file: "Scanning…".into(), done: 0, total: 0 });
    while let Some((remote, name, top)) = stack.pop() {
        prog.check()?;
        let mut md = sftp.symlink_metadata(remote.as_str()).await.with_context(|| format!("cannot read {remote}"))?;
        if md.file_type().is_symlink() {
            match sftp.metadata(remote.as_str()).await {
                // Only follow links to folders that were picked explicitly.
                Ok(t) if !(t.file_type().is_dir() && !top) => md = t,
                _ => {
                    skipped += 1;
                    continue;
                }
            }
        }
        let ft = md.file_type();
        if ft.is_dir() {
            let mut children: Vec<String> = Vec::new();
            for e in sftp.read_dir(remote.as_str()).await.with_context(|| format!("cannot read {remote}"))? {
                let n = e.file_name();
                if n == "." || n == ".." {
                    continue;
                }
                if !safe_name(&n) {
                    skipped += 1;
                    continue;
                }
                children.push(n);
            }
            children.sort();
            for n in children.into_iter().rev() {
                stack.push((join_remote(&remote, &n), format!("{name}/{n}"), false));
            }
            items.push(ZipItem { name, remote, is_dir: true, size: 0, mtime: md.mtime, perms: md.permissions });
        } else if ft.is_file() {
            let size = md.size.unwrap_or(0);
            prog.total += size;
            items.push(ZipItem { name, remote, is_dir: false, size, mtime: md.mtime, perms: md.permissions });
        } else {
            skipped += 1;
        }
    }

    let file_name = zip_path.file_name().ok_or_else(|| anyhow!("bad zip path {}", zip_path.display()))?.to_string_lossy().into_owned();
    let tmp = zip_path.with_file_name(part_name(&file_name));
    let file = std::fs::File::create(&tmp).with_context(|| format!("cannot create {}", tmp.display()))?;
    let mut zip: Zip = zip::ZipWriter::new(std::io::BufWriter::new(file));
    let written = write_zip(sftp, &items, &mut zip, prog).await;
    let finished = written.and_then(|n| {
        let mut w = zip.finish()?;
        std::io::Write::flush(&mut w)?;
        Ok(n)
    });
    let n = match finished {
        Ok(n) => n,
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
    };
    if let Err(e) = std::fs::rename(&tmp, &zip_path) {
        let _ = std::fs::remove_file(&tmp);
        bail!("cannot write {}: {e}", zip_path.display());
    }
    prog.report("", true);
    let mut msg = format!("Saved {n} file(s), {} into {}", crate::util::human_size(prog.done), zip_path.display());
    if skipped > 0 {
        msg.push_str(&format!(" — skipped {skipped} link(s)/special file(s)"));
    }
    Ok(msg)
}

async fn write_zip(sftp: &SftpSession, items: &[ZipItem], zip: &mut Zip, prog: &mut Prog) -> Result<usize> {
    use zip::write::SimpleFileOptions;
    let mut buf = vec![0u8; BUF];
    let mut n = 0;
    for it in items {
        prog.check()?;
        let mut opts = SimpleFileOptions::default().last_modified_time(zip_time(it.mtime));
        if let Some(p) = it.perms {
            opts = opts.unix_permissions(p & 0o777);
        }
        if it.is_dir {
            zip.add_directory(it.name.as_str(), opts)?;
            continue;
        }
        let opts = opts.compression_method(zip::CompressionMethod::Deflated).large_file(it.size >= u32::MAX as u64);
        zip.start_file(it.name.as_str(), opts)?;
        let label = remote_name(&it.remote).to_string();
        let mut src = sftp.open(it.remote.as_str()).await.with_context(|| format!("cannot open remote file {}", it.remote))?;
        prog.report(&label, true);
        loop {
            prog.check()?;
            let k = src.read(&mut buf).await?;
            if k == 0 {
                break;
            }
            // Compressing and writing to disk is blocking work.
            tokio::task::block_in_place(|| std::io::Write::write_all(zip, &buf[..k]))?;
            prog.done += k as u64;
            prog.report(&label, false);
        }
        n += 1;
    }
    Ok(n)
}
