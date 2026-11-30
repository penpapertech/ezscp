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
        upload: bool,
        result: Result<String, String>,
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
                    out.send(Event::JobDone { id: job.id, upload: true, result: Err("Not connected".into()) });
                    continue;
                };
                let (sftp, out, lock) = (c.sftp.clone(), out.clone(), xfer_lock.clone());
                tokio::spawn(async move {
                    let _guard = lock.lock().await;
                    let mut prog = Prog::new(out.clone(), &job);
                    let result = upload(&sftp, sources, dest_dir, &mut prog).await;
                    out.send(Event::JobDone { id: job.id, upload: true, result: result.map_err(|e| format!("{e:#}")) });
                });
            }
            Cmd::Download { job, sources, dest_dir } => {
                let Some(c) = &conn else {
                    out.send(Event::JobDone { id: job.id, upload: false, result: Err("Not connected".into()) });
                    continue;
                };
                let (sftp, out, lock) = (c.sftp.clone(), out.clone(), xfer_lock.clone());
                tokio::spawn(async move {
                    let _guard = lock.lock().await;
                    let mut prog = Prog::new(out.clone(), &job);
                    let result = download(&sftp, sources, dest_dir, &mut prog).await;
                    out.send(Event::JobDone { id: job.id, upload: false, result: result.map_err(|e| format!("{e:#}")) });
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
        let mut src = tokio::fs::File::open(&local).await.with_context(|| format!("cannot open {}", local.display()))?;
        let mut dst = sftp.create(remote.as_str()).await.with_context(|| format!("cannot create remote file {remote}"))?;
        if let Err(e) = copy(&mut src, &mut dst, &label, prog).await {
            drop(dst);
            // Don't leave a truncated file behind.
            let _ = sftp.remove_file(remote.as_str()).await;
            return Err(e.context(format!("uploading {label}")));
        }
    }
    prog.report("", true);
    Ok(summary("Uploaded", n, prog.done, skipped))
}

async fn download(sftp: &SftpSession, sources: Vec<String>, dest_dir: PathBuf, prog: &mut Prog) -> Result<String> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(String, PathBuf)> = Vec::new();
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
            files.push((remote, local));
        } else {
            skipped += 1;
        }
    }

    for d in &dirs {
        tokio::fs::create_dir_all(d).await.with_context(|| format!("cannot create {}", d.display()))?;
    }

    let n = files.len();
    for (remote, local) in files {
        prog.check()?;
        let label = remote_name(&remote).to_string();
        let mut src = sftp.open(remote.as_str()).await.with_context(|| format!("cannot open remote file {remote}"))?;
        let mut dst = tokio::fs::File::create(&local).await.with_context(|| format!("cannot create {}", local.display()))?;
        if let Err(e) = copy(&mut src, &mut dst, &label, prog).await {
            drop(dst);
            let _ = tokio::fs::remove_file(&local).await;
            return Err(e.context(format!("downloading {label}")));
        }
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
