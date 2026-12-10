//! SSH tunnels to a Redis server only reachable from another host.
//!
//! A tunnel exists only when asked for: a profile's `ssh` block or `--ssh`.
//! It runs the system `ssh` (`ssh -N -L …`), so the user's `~/.ssh/config`,
//! agent, jump hosts and `known_hosts` apply, and no SSH stack is built in.

#[cfg(unix)]
use std::path::Path;
use std::{ffi::OsString, fmt, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use color_eyre::eyre::{eyre, Result};
use parking_lot::Mutex;
use serde::Deserialize;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    task::JoinHandle,
};
use tokio_util::sync::CancellationToken;

/// `ssh: { host, user, port, identity_file, jump, options }` of a profile.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SshProfile {
    /// The SSH host, or a `Host` alias from `~/.ssh/config`.
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    /// Passed as `-i`; `~/` is expanded.
    #[serde(alias = "identityFile")]
    pub identity_file: Option<PathBuf>,
    /// A jump host, passed as `-J`.
    pub jump: Option<String>,
    /// Extra `-o Key=Value` options.
    #[serde(default)]
    pub options: Vec<String>,
}

/// The SSH host a target is reached through, validated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<PathBuf>,
    pub jump: Option<String>,
    pub options: Vec<String>,
}

impl SshTarget {
    /// The profile's `ssh` block, checked.
    ///
    /// # Errors
    ///
    /// A field that is empty or could be read by `ssh` as an option.
    pub fn from_profile(profile: &SshProfile) -> Result<Self, String> {
        let target = Self {
            host: profile.host.clone(),
            user: profile.user.clone(),
            port: profile.port,
            identity_file: profile.identity_file.clone(),
            jump: profile.jump.clone(),
            options: profile.options.clone(),
        };
        target.validate()?;
        Ok(target)
    }

    /// `--ssh [user@]host[:port]`; an IPv6 host with a port goes in brackets
    /// (`[::1]:22`).
    ///
    /// # Errors
    ///
    /// An empty host or user, a bad port, or a value `ssh` could read as an
    /// option.
    pub fn parse_flag(value: &str) -> Result<Self, String> {
        let value = value.trim();
        let value = value.strip_prefix("ssh://").unwrap_or(value);
        let (user, rest) = match value.rsplit_once('@') {
            Some((user, rest)) => (Some(user.to_owned()), rest),
            None => (None, value),
        };
        let (host, port) = split_host_port(rest)?;
        let target = Self {
            host,
            user,
            port,
            identity_file: None,
            jump: None,
            options: Vec::new(),
        };
        target.validate()?;
        Ok(target)
    }

    fn validate(&self) -> Result<(), String> {
        check_word("host", &self.host)?;
        if let Some(user) = &self.user {
            check_word("user", user)?;
            if user.contains('@') {
                return Err("the ssh user can't contain `@`".to_owned());
            }
        }
        if let Some(jump) = &self.jump {
            check_word("jump", jump)?;
        }
        if self.port == Some(0) {
            return Err("the ssh port can't be 0".to_owned());
        }
        for option in &self.options {
            let option = option.trim();
            if option.is_empty() || option.starts_with('-') || !option.contains(['=', ' ']) {
                return Err(format!(
                    "ssh option `{option}` should look like `Key=Value`"
                ));
            }
        }
        Ok(())
    }

    /// `[user@]host`, as `ssh` takes it.
    #[must_use]
    pub fn destination(&self) -> String {
        match &self.user {
            Some(user) => format!("{user}@{}", self.host),
            None => self.host.clone(),
        }
    }
}

/// `deploy@bastion:22 via gw`, for `--print-target`.
impl fmt::Display for SshTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.destination())?;
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        if let Some(jump) = &self.jump {
            write!(f, " via {jump}")?;
        }
        Ok(())
    }
}

/// How long `ssh` may take to set the tunnel up, a passphrase or password
/// prompt included. Unreachable hosts fail sooner, on `ConnectTimeout`.
const READY_TIMEOUT: Duration = Duration::from_mins(2);

/// The socket's name in the tunnel's private directory.
#[cfg(unix)]
const SOCKET: &str = "redis.sock";

/// How many of `ssh`'s last stderr lines an error quotes.
const STDERR_LINES: usize = 8;

/// Where the tunnel's local end listens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalEnd {
    /// A socket in a private directory: no TCP port is opened at all.
    #[cfg(unix)]
    Unix(PathBuf),
    /// A port on `127.0.0.1`. For TLS (redis-rs can't run it over a unix
    /// socket) rrover holds the port itself and relays it to the socket;
    /// on Windows `ssh` binds it.
    Tcp(u16),
}

impl LocalEnd {
    /// The address to reach the server through, with `remote`'s TLS
    /// settings kept.
    #[must_use]
    pub fn addr(&self, remote: &redis::ConnectionAddr) -> redis::ConnectionAddr {
        match (self, remote) {
            (
                Self::Tcp(port),
                redis::ConnectionAddr::TcpTls {
                    insecure,
                    tls_params,
                    ..
                },
            ) => redis::ConnectionAddr::TcpTls {
                host: "127.0.0.1".to_owned(),
                port: *port,
                insecure: *insecure,
                tls_params: tls_params.clone(),
            },
            (Self::Tcp(port), _) => redis::ConnectionAddr::Tcp("127.0.0.1".to_owned(), *port),
            #[cfg(unix)]
            (Self::Unix(path), _) => redis::ConnectionAddr::Unix(path.clone()),
        }
    }
}

/// Defaults rrover wants for a tunnel, as `(ssh -G key, ssh's own default,
/// option)`. `-o` beats `~/.ssh/config`, so one is passed only where `ssh -G`
/// shows that nothing set the key: the user's config keeps its say.
///
/// `LogLevel` is left alone: below `INFO`, `ssh` doesn't say why the SSH
/// host couldn't reach the server ([`Tunnel::explain`]).
const SOFT_DEFAULTS: [(&str, &str, &str); 2] = [
    // Fail fast on an unreachable host instead of the TCP timeout.
    ("connecttimeout", "none", "ConnectTimeout=10"),
    // Notice a dead link, so the tunnel is restarted.
    ("serveraliveinterval", "0", "ServerAliveInterval=15"),
];

/// How long `ssh -G` (which only reads config files) may take.
const CONFIG_TIMEOUT: Duration = Duration::from_secs(5);

/// The [`SOFT_DEFAULTS`] the user's `ssh` config leaves unset for `ssh`. All
/// of them if `ssh -G` can't tell (an old `ssh`, an error).
async fn soft_defaults(ssh: &SshTarget) -> Vec<&'static str> {
    let all = || SOFT_DEFAULTS.iter().map(|(_, _, option)| *option).collect();
    let mut args: Vec<OsString> = vec!["-G".into()];
    args.extend(user_args(ssh));
    args.push("--".into());
    args.push(ssh.destination().into());
    let output = Command::new("ssh")
        .args(&args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(CONFIG_TIMEOUT, output).await {
        Ok(Ok(output)) if output.status.success() => output,
        _ => return all(),
    };
    let config = String::from_utf8_lossy(&output.stdout);
    let value = |key: &str| {
        config.lines().find_map(|line| {
            let (k, v) = line.split_once(' ')?;
            k.eq_ignore_ascii_case(key).then(|| v.trim())
        })
    };
    SOFT_DEFAULTS
        .iter()
        .filter(|(key, unset, _)| value(key).is_none_or(|v| v.eq_ignore_ascii_case(unset)))
        .map(|(_, _, option)| *option)
        .collect()
}

/// What the user chose: their `-o` options, port, jump host and identity.
fn user_args(ssh: &SshTarget) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    for option in &ssh.options {
        args.push("-o".into());
        args.push(option.trim().into());
    }
    if let Some(port) = ssh.port {
        args.push("-p".into());
        args.push(port.to_string().into());
    }
    if let Some(jump) = &ssh.jump {
        args.push("-J".into());
        args.push(jump.into());
    }
    if let Some(identity) = &ssh.identity_file {
        args.push("-i".into());
        args.push(identity.as_os_str().to_owned());
    }
    args
}

/// The `ssh` arguments for a tunnel from `local` to `host:port` as seen
/// from the SSH host. The options that make the tunnel work come first, as
/// `ssh` keeps the first value of each; then the user's; then `soft`, from
/// [`soft_defaults`].
#[must_use]
pub fn ssh_args(
    ssh: &SshTarget,
    local: &LocalEnd,
    host: &str,
    port: u16,
    soft: &[&str],
) -> Vec<OsString> {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let forward = match local {
        #[cfg(unix)]
        LocalEnd::Unix(path) => {
            let mut forward = path.as_os_str().to_owned();
            forward.push(format!(":{host}:{port}"));
            forward
        }
        LocalEnd::Tcp(local_port) => format!("127.0.0.1:{local_port}:{host}:{port}").into(),
    };
    let mut args: Vec<OsString> = Vec::new();
    let mut push = |a: &str| args.push(a.into());
    // No shell, no stdin, no tty: only the forward.
    push("-N");
    push("-n");
    push("-T");
    for option in [
        "ExitOnForwardFailure=yes",
        // A shared master connection would hold the forward, not this
        // process, which then can't tell when it ends.
        "ControlPath=none",
        "StreamLocalBindUnlink=yes",
    ] {
        push("-o");
        push(option);
    }
    // The user's options go before `soft`, so theirs win.
    args.extend(user_args(ssh));
    for option in soft {
        args.push("-o".into());
        args.push((*option).into());
    }
    args.push("-L".into());
    args.push(forward);
    args.push("--".into());
    args.push(ssh.destination().into());
    args
}

/// The pids of the running `ssh` children, for the panic hook and a forced
/// exit, which end the process without running destructors.
static CHILDREN: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// The tunnels' private directories, for the same reason.
#[cfg(unix)]
static DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Stop every tunnel's `ssh` and remove its directory. For the panic hook
/// and a forced exit only; a tunnel cleans up after itself when dropped.
pub fn kill_all() {
    #[cfg(unix)]
    for dir in std::mem::take(&mut *DIRS.lock()) {
        let _ = std::fs::remove_dir_all(dir);
    }
    let pids = std::mem::take(&mut *CHILDREN.lock());
    #[cfg(unix)]
    for pid in pids {
        if let Ok(pid) = libc::pid_t::try_from(pid) {
            // SAFETY: sends SIGTERM to a child this process spawned.
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
    #[cfg(not(unix))]
    drop(pids);
}

fn forget_child(pid: Option<u32>) {
    if let Some(pid) = pid {
        CHILDREN.lock().retain(|p| *p != pid);
    }
}

/// A private directory for the tunnel's socket, removed on drop.
#[cfg(unix)]
struct PrivateDir(PathBuf);

#[cfg(unix)]
impl PrivateDir {
    /// A new `0700` directory in the temp dir (`/tmp` if the socket path
    /// there would be too long for a unix socket). `mkdir` never follows a
    /// symlink and fails if the name is taken, so nobody else's directory
    /// is used.
    fn create() -> std::io::Result<Self> {
        use std::os::unix::fs::DirBuilderExt;
        /// `sun_path` holds 104 bytes on macOS, 108 on Linux.
        const MAX_SOCKET_PATH: usize = 100;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let name = format!("rrover-ssh-{}-{nanos:x}", std::process::id());
        let mut path = std::env::temp_dir().join(&name);
        if path.join(SOCKET).as_os_str().len() > MAX_SOCKET_PATH {
            path = Path::new("/tmp").join(&name);
        }
        if let Some(parent) = path.parent() {
            sweep_stale_dirs(parent);
        }
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        DIRS.lock().push(path.clone());
        Ok(Self(path))
    }
}

/// Remove the tunnel directories of rrover processes that are gone (killed
/// before they could clean up). Only directories of this user, never a
/// symlink.
#[cfg(unix)]
fn sweep_stale_dirs(parent: &Path) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    // SAFETY: `geteuid` has no preconditions.
    let uid = unsafe { libc::geteuid() };
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("rrover-ssh-"))
            .and_then(|rest| rest.split('-').next())
            .and_then(|pid| pid.parse::<libc::pid_t>().ok())
        else {
            continue;
        };
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !meta.is_dir() || meta.uid() != uid || is_running(pid) || in_use(&entry.path(), &meta) {
            continue;
        }
        let _ = std::fs::remove_dir_all(entry.path());
    }
}

/// Whether a tunnel directory may still serve a session whose pid this
/// process can't see (another PID namespace sharing `/tmp`): its socket
/// answers, or it changed more recently than a tunnel takes to come up.
#[cfg(unix)]
fn in_use(dir: &Path, meta: &std::fs::Metadata) -> bool {
    let recent = meta
        .modified()
        .ok()
        .and_then(|at| at.elapsed().ok())
        .is_none_or(|age| age < READY_TIMEOUT);
    recent || std::os::unix::net::UnixStream::connect(dir.join(SOCKET)).is_ok()
}

/// Whether a process `pid` exists (it may belong to another user).
#[cfg(unix)]
fn is_running(pid: libc::pid_t) -> bool {
    if pid <= 0 {
        return true;
    }
    // SAFETY: signal 0 only checks that the process exists.
    let alive = unsafe { libc::kill(pid, 0) } == 0;
    alive || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(unix)]
impl Drop for PrivateDir {
    fn drop(&mut self) {
        DIRS.lock().retain(|dir| *dir != self.0);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a tunnel's supervisor reports during a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TunnelEvent {
    /// `ssh` exited; it is being restarted.
    Lost,
    /// A new `ssh` is up on the same local end.
    Restored,
    /// The first restart of an outage failed (`ssh`'s last stderr); it is
    /// retried with backoff.
    StillDown(String),
}

impl TunnelEvent {
    /// The toast for it.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Lost => "ssh tunnel lost · reconnecting".to_owned(),
            Self::Restored => "ssh tunnel back up".to_owned(),
            Self::StillDown(detail) => format!("ssh tunnel still down: {detail}"),
        }
    }
}

type Listener = Arc<Mutex<Option<Box<dyn Fn(TunnelEvent) + Send + Sync>>>>;
/// `ssh`'s last stderr lines, shared by each `ssh` a tunnel runs.
type Lines = Arc<Mutex<Vec<String>>>;

/// How long a restarted `ssh` may take; it can't prompt, so no human waits.
const RESTART_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// The longest wait between two restarts.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// A running `ssh -N -L`, restarted if it exits. Dropping it stops `ssh`
/// and removes the socket.
pub struct Tunnel {
    /// Where the client connects.
    local: LocalEnd,
    /// The running `ssh`'s last stderr lines.
    stderr: Lines,
    listener: Listener,
    cancel: CancellationToken,
    supervisor: Option<JoinHandle<()>>,
    /// Relays [`Tunnel::local`]'s port to `ssh`'s socket (TLS on Unix).
    bridge: Option<JoinHandle<()>>,
    #[cfg(unix)]
    _dir: PrivateDir,
}

impl Tunnel {
    /// Start `ssh` and wait until the forward is up. `tls`: the client will
    /// speak TLS through it, which needs a TCP local end.
    ///
    /// # Errors
    ///
    /// `ssh` isn't installed, exits (host key, auth, forward refused; the
    /// error quotes its stderr), or isn't ready within [`READY_TIMEOUT`].
    pub async fn open(ssh: &SshTarget, host: &str, port: u16, tls: bool) -> Result<Self> {
        let cancel = CancellationToken::new();
        // `forward`: where `ssh` listens; `local`: where the client connects.
        #[cfg(unix)]
        let (forward, local, bridge, dir) = {
            let dir = PrivateDir::create()
                .map_err(|e| eyre!("can't create a directory for the ssh tunnel: {e}"))?;
            let socket = dir.0.join(SOCKET);
            if tls {
                // A port held from now until the tunnel closes: no other
                // process can take it while `ssh` logs in or restarts.
                let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                    .await
                    .map_err(|e| eyre!("can't open a local port for the ssh tunnel: {e}"))?;
                let local = LocalEnd::Tcp(listener.local_addr()?.port());
                let bridge = tokio::spawn(bridge(listener, socket.clone(), cancel.clone()));
                (LocalEnd::Unix(socket), local, Some(bridge), dir)
            } else {
                (
                    LocalEnd::Unix(socket.clone()),
                    LocalEnd::Unix(socket),
                    None,
                    dir,
                )
            }
        };
        #[cfg(not(unix))]
        let (forward, local, bridge) = {
            let _ = tls;
            let local = LocalEnd::Tcp(free_port()?);
            (local.clone(), local, None)
        };
        let soft = soft_defaults(ssh).await;
        let args = ssh_args(ssh, &forward, host, port, &soft);
        log::info!("Opening an ssh tunnel through {ssh} to {host}:{port}");
        let stderr: Lines = Arc::default();
        let mut first = Proc::spawn(&args, &stderr)?;
        let ready = first.wait_ready(&forward, READY_TIMEOUT).await;
        if let Err(e) = ready {
            cancel.cancel();
            return Err(eyre!("ssh tunnel through {} failed: {e}", ssh.host));
        }
        log::info!("ssh tunnel through {ssh} is up");

        // A restart runs under the TUI: it must never prompt.
        let mut restart_args = args;
        restart_args.splice(3..3, ["-o".into(), "BatchMode=yes".into()]);
        let listener: Listener = Arc::new(Mutex::new(None));
        let supervisor = tokio::spawn(supervise(
            first,
            stderr.clone(),
            restart_args,
            forward,
            listener.clone(),
            cancel.clone(),
        ));
        Ok(Self {
            local,
            stderr,
            listener,
            cancel,
            supervisor: Some(supervisor),
            bridge,
            #[cfg(unix)]
            _dir: dir,
        })
    }

    /// Where the client connects.
    #[must_use]
    pub fn local(&self) -> &LocalEnd {
        &self.local
    }

    /// `error`, from connecting through the tunnel, with why `ssh` says the
    /// SSH host couldn't reach the server (wrong address, nothing
    /// listening), if it said so. The ready tunnel can't tell: `ssh` opens
    /// the server's side only per connection.
    pub async fn explain(&self, error: color_eyre::eyre::Report) -> color_eyre::eyre::Report {
        // Let the reader catch `ssh`'s line about this connection.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let refused = self
            .stderr
            .lock()
            .iter()
            .rev()
            .find(|line| line.contains("open failed"))
            .cloned();
        match refused {
            Some(line) => error.wrap_err(format!(
                "the SSH host could not reach the server ({line}); the URL must be the \
                 server's address as seen from the SSH host"
            )),
            None => error,
        }
    }

    /// Call `listener` when `ssh` exits, comes back, or fails to.
    pub fn on_event(&self, listener: impl Fn(TunnelEvent) + Send + Sync + 'static) {
        *self.listener.lock() = Some(Box::new(listener));
    }

    /// Stop `ssh` and wait for it.
    pub async fn close(mut self) {
        self.cancel.cancel();
        if let Some(supervisor) = self.supervisor.take() {
            let _ = supervisor.await;
        }
        if let Some(bridge) = self.bridge.take() {
            let _ = bridge.await;
        }
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.cancel.cancel();
        // Dropping the supervisor's future drops the child, which
        // `kill_on_drop` stops.
        if let Some(supervisor) = self.supervisor.take() {
            supervisor.abort();
        }
        if let Some(bridge) = self.bridge.take() {
            bridge.abort();
        }
    }
}

/// Relay each connection to `listener` to `ssh`'s `socket`, until `cancel`.
/// While `ssh` restarts, a connection is closed at once, as a refused one
/// would be.
#[cfg(unix)]
async fn bridge(listener: tokio::net::TcpListener, socket: PathBuf, cancel: CancellationToken) {
    loop {
        let accepted = tokio::select! {
            () = cancel.cancelled() => return,
            accepted = listener.accept() => accepted,
        };
        let mut tcp = match accepted {
            Ok((tcp, _)) => tcp,
            Err(e) => {
                log::debug!("ssh tunnel: accept failed: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let socket = socket.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let Ok(mut unix) = tokio::net::UnixStream::connect(&socket).await else {
                return;
            };
            let _ = tcp.set_nodelay(true);
            tokio::select! {
                () = cancel.cancelled() => {}
                _ = tokio::io::copy_bidirectional(&mut tcp, &mut unix) => {}
            }
        });
    }
}

/// Watch `proc`; when it exits, restart it with backoff until `cancel`.
async fn supervise(
    mut proc: Proc,
    stderr: Lines,
    args: Vec<OsString>,
    local: LocalEnd,
    listener: Listener,
    cancel: CancellationToken,
) {
    let emit = |event: TunnelEvent| {
        if let Some(listener) = listener.lock().as_ref() {
            listener(event);
        }
    };
    loop {
        let status = tokio::select! {
            () = cancel.cancelled() => {
                proc.stop().await;
                return;
            }
            status = proc.child.wait() => status,
        };
        // Let the reader catch the last lines.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let status = status.map_or_else(|e| e.to_string(), |s| s.to_string());
        log::warn!("ssh tunnel lost: {}", proc.exit_detail(&status));
        drop(proc);
        emit(TunnelEvent::Lost);

        let mut backoff = Duration::from_secs(1);
        let mut reported = false;
        let mut last_detail = String::new();
        proc = loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(backoff) => {}
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
            #[cfg(unix)]
            if let LocalEnd::Unix(path) = &local {
                // The old socket would look ready before the new ssh is.
                let _ = std::fs::remove_file(path);
            }
            let attempt = match Proc::spawn(&args, &stderr) {
                Ok(mut next) => {
                    let ready = tokio::select! {
                        () = cancel.cancelled() => {
                            next.stop().await;
                            return;
                        }
                        ready = next.wait_ready(&local, RESTART_READY_TIMEOUT) => ready,
                    };
                    match ready {
                        Ok(()) => Ok(next),
                        Err(detail) => {
                            next.stop().await;
                            Err(detail)
                        }
                    }
                }
                Err(e) => Err(e.to_string()),
            };
            match attempt {
                Ok(next) => {
                    log::info!("ssh tunnel is back up");
                    emit(TunnelEvent::Restored);
                    break next;
                }
                Err(detail) => {
                    // Retried every `MAX_BACKOFF` until it works or the
                    // session ends: log each reason once.
                    if detail == last_detail {
                        log::debug!("ssh tunnel restart failed again: {detail}");
                    } else {
                        log::warn!("ssh tunnel restart failed: {detail}");
                        last_detail.clone_from(&detail);
                    }
                    if !reported {
                        reported = true;
                        emit(TunnelEvent::StillDown(detail));
                    }
                }
            }
        };
    }
}

/// One `ssh` process.
struct Proc {
    child: Child,
    pid: Option<u32>,
    /// `ssh`'s last stderr lines; every line is also logged.
    stderr: Lines,
}

impl Proc {
    /// Start `ssh args…`; its stderr lines replace `stderr`'s.
    fn spawn(args: &[OsString], stderr: &Lines) -> Result<Self> {
        let mut command = Command::new("ssh");
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        prepare_child(&mut command);
        let mut child = command.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                eyre!("`ssh` was not found: install OpenSSH or put `ssh` on PATH")
            } else {
                eyre!("can't start `ssh`: {e}")
            }
        })?;
        let pid = child.id();
        if let Some(pid) = pid {
            CHILDREN.lock().push(pid);
        }
        stderr.lock().clear();
        let stderr = stderr.clone();
        if let Some(pipe) = child.stderr.take() {
            tokio::spawn(collect_stderr(pipe, stderr.clone()));
        }
        Ok(Self { child, pid, stderr })
    }

    async fn wait_ready(&mut self, local: &LocalEnd, within: Duration) -> Result<(), String> {
        let deadline = tokio::time::Instant::now() + within;
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                // Let the reader catch the last lines.
                tokio::time::sleep(Duration::from_millis(100)).await;
                return Err(self.exit_detail(&status.to_string()));
            }
            if is_listening(local).await {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(format!("not ready after {}s", within.as_secs()));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// `ssh`'s last stderr lines, or `status` if it printed nothing.
    fn exit_detail(&self, status: &str) -> String {
        let lines = self.stderr.lock();
        if lines.is_empty() {
            format!("ssh exited ({status})")
        } else {
            lines.join("; ")
        }
    }

    /// Stop `ssh` and wait for it.
    async fn stop(mut self) {
        let _ = self.child.kill().await;
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // `kill_on_drop` stops the child.
        forget_child(self.pid.take());
    }
}

/// Set `ssh` up so that only rrover ends it:
///
/// - It ignores `SIGINT` and `SIGQUIT`. A Ctrl-C or Ctrl-\\ meant for the
///   external editor (the terminal is not in raw mode then) reaches every
///   process in rrover's group, `ssh` too. `ssh` keeps an ignored signal
///   ignored; rrover's own handler stops it ([`stop_on_signals`]).
/// - On Linux the kernel stops it when rrover dies, even by `SIGKILL`,
///   which runs no destructor. Linux ties this to the spawning *thread*:
///   tunnels are spawned on the main thread or a runtime worker, which live
///   as long as rrover does.
#[cfg(unix)]
fn prepare_child(command: &mut Command) {
    #[cfg(target_os = "linux")]
    // SAFETY: `getpid` has no preconditions.
    let parent = unsafe { libc::getpid() };
    // SAFETY: between fork and exec the closure calls only the
    // async-signal-safe `signal`, `prctl`, `getppid` and `_exit`.
    unsafe {
        command.pre_exec(move || {
            for signal in [libc::SIGINT, libc::SIGQUIT] {
                if libc::signal(signal, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
            }
            #[cfg(target_os = "linux")]
            {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // rrover died before `prctl`: no signal would come.
                if libc::getppid() != parent {
                    libc::_exit(1);
                }
            }
            Ok(())
        });
    }
}

/// Until rrover exits, on `SIGTERM`, `SIGHUP` or `SIGINT`: the first one
/// calls `quit`, which returns whether it started a clean quit (one that
/// stops `ssh`); otherwise, and on a second signal, `ssh` is stopped and
/// rrover exits at once. Without this these signals would end rrover with
/// no destructor run, leaving `ssh` and its session to the SSH host behind.
///
/// # Errors
///
/// A signal handler can't be installed.
#[cfg(unix)]
pub fn stop_on_signals(
    quit: impl Fn() -> bool + Send + 'static,
) -> std::io::Result<JoinHandle<()>> {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    let mut int = signal(SignalKind::interrupt())?;
    Ok(tokio::spawn(async move {
        let mut seen = false;
        loop {
            let number = tokio::select! {
                Some(()) = term.recv() => libc::SIGTERM,
                Some(()) = hup.recv() => libc::SIGHUP,
                Some(()) = int.recv() => libc::SIGINT,
                else => return,
            };
            log::info!("Got signal {number}; stopping the ssh tunnel");
            if !seen && quit() {
                seen = true;
                continue;
            }
            kill_all();
            let _ = crate::tui::restore();
            std::process::exit(128 + number);
        }
    }))
}

/// Whether the forward accepts connections yet. `ssh` creates the socket or
/// opens the port only once it is logged in and the forward is set up.
async fn is_listening(local: &LocalEnd) -> bool {
    match local {
        #[cfg(unix)]
        LocalEnd::Unix(path) => Path::new(path).exists(),
        LocalEnd::Tcp(port) => tokio::net::TcpStream::connect(("127.0.0.1", *port))
            .await
            .is_ok(),
    }
}

/// A port on `127.0.0.1` that is free now. `ssh` binds it a moment later;
/// if someone takes it meanwhile, `ExitOnForwardFailure` makes that an error.
#[cfg(not(unix))]
fn free_port() -> Result<u16> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0))
        .map_err(|e| eyre!("can't find a free local port for the ssh tunnel: {e}"))?;
    Ok(listener.local_addr()?.port())
}

/// Log each stderr line of `ssh` and keep the last [`STDERR_LINES`].
async fn collect_stderr(pipe: tokio::process::ChildStderr, lines: Lines) {
    let mut reader = BufReader::new(pipe).lines();
    while let Ok(Some(line)) = reader.next_line().await {
        let line = crate::redis_client::escape::printable(line.trim()).into_owned();
        if line.is_empty() {
            continue;
        }
        // Said for every connection over a unix socket; harmless.
        if line.contains("TCP_NODELAY") {
            log::debug!("ssh: {line}");
            continue;
        }
        log::warn!("ssh: {line}");
        let mut lines = lines.lock();
        if lines.len() == STDERR_LINES {
            lines.remove(0);
        }
        lines.push(line);
    }
}

/// `host`, `host:22`, `[::1]:22` or a bare IPv6 address.
fn split_host_port(value: &str) -> Result<(String, Option<u16>), String> {
    let parse_port = |port: &str| {
        port.parse::<u16>()
            .map_err(|_| format!("`{port}` is not an ssh port"))
    };
    if let Some(rest) = value.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| "an IPv6 ssh host needs its closing `]`".to_owned())?;
        let port = match after {
            "" => None,
            port => Some(parse_port(port.strip_prefix(':').unwrap_or(port))?),
        };
        return Ok((host.to_owned(), port));
    }
    match value.split_once(':') {
        Some((host, port)) if !port.contains(':') => Ok((host.to_owned(), Some(parse_port(port)?))),
        _ => Ok((value.to_owned(), None)),
    }
}

/// Non-empty, no whitespace, and not starting with `-` (so `ssh` can't read
/// it as an option).
fn check_word(name: &str, value: &str) -> Result<(), String> {
    if value.is_empty() {
        return Err(format!("the ssh {name} is empty"));
    }
    if value.starts_with('-') || value.chars().any(char::is_whitespace) {
        return Err(format!(
            "the ssh {name} `{value}` can't start with `-` or contain spaces"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;

    use super::{ssh_args, LocalEnd, SshProfile, SshTarget};

    fn args(ssh: &SshTarget, local: &LocalEnd, host: &str) -> Vec<String> {
        ssh_args(
            ssh,
            local,
            host,
            6379,
            &["ConnectTimeout=10", "ServerAliveInterval=15"],
        )
        .into_iter()
        .map(|a| a.into_string().unwrap())
        .collect()
    }

    #[test]
    fn ssh_args_forward_only_and_keep_the_tunnel_options_first() {
        let ssh = SshTarget::from_profile(&SshProfile {
            host: "bastion".into(),
            user: Some("deploy".into()),
            port: Some(2222),
            identity_file: Some("/keys/id".into()),
            jump: Some("gw".into()),
            options: vec![
                "ServerAliveInterval=5".into(),
                "ExitOnForwardFailure=no".into(),
            ],
        })
        .unwrap();
        let args = args(&ssh, &LocalEnd::Tcp(40000), "10.0.3.7");
        let joined = args.join(" ");
        assert!(
            joined.starts_with("-N -n -T -o ExitOnForwardFailure=yes"),
            "{joined}"
        );
        // `ssh` keeps the first value: ours for the tunnel, the user's for
        // the rest.
        let at = |needle: &str| joined.find(needle).unwrap();
        assert!(at("ExitOnForwardFailure=yes") < at("ExitOnForwardFailure=no"));
        assert!(at("ServerAliveInterval=5") < at("ServerAliveInterval=15"));
        assert!(joined.contains("-p 2222 -J gw -i /keys/id"), "{joined}");
        assert!(
            joined.ends_with("-L 127.0.0.1:40000:10.0.3.7:6379 -- deploy@bastion"),
            "{joined}"
        );
        assert!(!joined.contains("StrictHostKeyChecking"), "{joined}");
    }

    /// `-o` beats `~/.ssh/config`: a default rrover passes would silently
    /// replace the user's own value, so it's left out when one is set.
    #[tokio::test]
    async fn soft_defaults_leave_what_the_user_set_alone() {
        if std::process::Command::new("ssh")
            .arg("-V")
            .output()
            .is_err()
        {
            return; // no OpenSSH here
        }
        let ssh = SshTarget::from_profile(&SshProfile {
            host: "example.invalid".into(),
            options: vec!["ServerAliveInterval=7".into()],
            ..SshProfile::default()
        })
        .unwrap();
        let soft = super::soft_defaults(&ssh).await;
        assert!(
            !soft.iter().any(|o| o.starts_with("ServerAliveInterval")),
            "{soft:?}"
        );
    }

    #[test]
    fn ipv6_remote_hosts_are_bracketed() {
        let ssh = SshTarget::parse_flag("b").unwrap();
        let joined = args(&ssh, &LocalEnd::Tcp(1), "::1").join(" ");
        assert!(joined.contains("-L 127.0.0.1:1:[::1]:6379"), "{joined}");
    }

    #[cfg(unix)]
    #[test]
    fn a_unix_local_end_forwards_a_socket() {
        let ssh = SshTarget::parse_flag("b").unwrap();
        let local = LocalEnd::Unix("/tmp/d/redis.sock".into());
        let joined = args(&ssh, &local, "127.0.0.1").join(" ");
        assert!(
            joined.contains("-L /tmp/d/redis.sock:127.0.0.1:6379 -- b"),
            "{joined}"
        );
        assert_eq!(
            local.addr(&redis::ConnectionAddr::Tcp("127.0.0.1".into(), 6379)),
            redis::ConnectionAddr::Unix("/tmp/d/redis.sock".into())
        );
    }

    #[test]
    fn a_tcp_local_end_keeps_tls() {
        let remote = redis::ConnectionAddr::TcpTls {
            host: "cache.internal".into(),
            port: 6380,
            insecure: true,
            tls_params: None,
        };
        let redis::ConnectionAddr::TcpTls {
            host,
            port,
            insecure,
            ..
        } = LocalEnd::Tcp(41000).addr(&remote)
        else {
            panic!("TLS dropped");
        };
        assert_eq!((host.as_str(), port, insecure), ("127.0.0.1", 41000, true));
    }

    #[cfg(unix)]
    #[test]
    fn dirs_of_gone_processes_are_swept() {
        // Short: the socket path must fit in `sun_path`.
        let parent = std::path::Path::new("/tmp").join(format!("rrsw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&parent);
        std::fs::create_dir_all(&parent).unwrap();
        // pid_t::MAX is never a running process; our own pid is.
        let dead = |n: u8| parent.join(format!("rrover-ssh-{}-{n}", libc::pid_t::MAX));
        let (gone, recent, serving) = (dead(1), dead(2), dead(3));
        let ours = parent.join(format!("rrover-ssh-{}-2", std::process::id()));
        let other = parent.join("unrelated");
        for dir in [&gone, &recent, &serving, &ours, &other] {
            std::fs::create_dir(dir).unwrap();
        }
        // A pid this process can't see may live in another PID namespace:
        // a directory whose socket answers is kept, whatever its age.
        let _listener =
            std::os::unix::net::UnixListener::bind(serving.join(super::SOCKET)).unwrap();
        let long_ago = std::time::SystemTime::now() - std::time::Duration::from_mins(10);
        for dir in [&gone, &serving] {
            std::fs::File::open(dir)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }
        super::sweep_stale_dirs(&parent);
        assert!(!gone.exists());
        assert!(recent.exists() && serving.exists());
        assert!(ours.exists() && other.exists());
        std::fs::remove_dir_all(&parent).unwrap();
    }

    /// The TLS end is a port rrover holds the whole time: it relays to
    /// `ssh`'s socket when that is up, and closes a connection while not.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_tls_bridge_relays_its_held_port_to_the_socket() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = super::PrivateDir::create().unwrap();
        let socket = dir.0.join("redis.sock");
        let port_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = port_listener.local_addr().unwrap().port();
        let cancel = tokio_util::sync::CancellationToken::new();
        let bridge = tokio::spawn(super::bridge(port_listener, socket.clone(), cancel.clone()));

        // No `ssh` yet: the connection is accepted, then closed.
        let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(tcp.read(&mut buf).await.unwrap(), 0);

        // `ssh` up (an echo server stands in for it).
        let unix = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(async move {
            let (mut conn, _) = unix.accept().await.unwrap();
            let mut buf = [0u8; 4];
            conn.read_exact(&mut buf).await.unwrap();
            conn.write_all(&buf).await.unwrap();
        });
        let mut tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        tcp.write_all(b"PING").await.unwrap();
        tcp.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"PING");

        cancel.cancel();
        bridge.await.unwrap();
        // The port is released only now.
        assert!(tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err());
    }

    #[cfg(unix)]
    #[test]
    fn the_private_dir_is_owner_only_and_removed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = super::PrivateDir::create().unwrap();
        let path = dir.0.clone();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        drop(dir);
        assert!(!path.exists());
    }

    fn flag(value: &str) -> (Option<String>, String, Option<u16>) {
        let t = SshTarget::parse_flag(value).unwrap();
        (t.user, t.host, t.port)
    }

    #[test]
    fn the_flag_takes_user_host_and_port() {
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(flag("bastion"), (None, "bastion".into(), None));
        assert_eq!(
            flag("deploy@bastion"),
            (s("deploy"), "bastion".into(), None)
        );
        assert_eq!(
            flag("deploy@bastion:2222"),
            (s("deploy"), "bastion".into(), Some(2222))
        );
        assert_eq!(
            flag("ssh://root@10.0.0.1:22"),
            (s("root"), "10.0.0.1".into(), Some(22))
        );
        assert_eq!(flag("[::1]:2200"), (None, "::1".into(), Some(2200)));
        assert_eq!(flag("::1"), (None, "::1".into(), None));
    }

    #[test]
    fn values_ssh_would_read_as_options_are_refused() {
        for bad in [
            "",
            "-oProxyCommand=x",
            "a@-b",
            "host:0",
            "host:port",
            "@host",
            "a b",
            "[::1",
        ] {
            assert!(SshTarget::parse_flag(bad).is_err(), "accepted {bad:?}");
        }
        let profile = SshProfile {
            host: "h".into(),
            options: vec!["-oProxyCommand=x".into()],
            ..SshProfile::default()
        };
        assert!(SshTarget::from_profile(&profile).is_err());
        let profile = SshProfile {
            host: "h".into(),
            jump: Some("-J".into()),
            ..SshProfile::default()
        };
        assert!(SshTarget::from_profile(&profile).is_err());
    }

    #[test]
    fn display_names_user_port_and_jump() {
        let profile = SshProfile {
            host: "bastion".into(),
            user: Some("deploy".into()),
            port: Some(22),
            jump: Some("gw".into()),
            options: vec!["ServerAliveInterval=15".into()],
            ..SshProfile::default()
        };
        let target = SshTarget::from_profile(&profile).unwrap();
        assert_eq!(target.to_string(), "deploy@bastion:22 via gw");
        assert_eq!(target.destination(), "deploy@bastion");
    }

    #[test]
    fn profiles_refuse_unknown_fields() {
        let parsed: Result<SshProfile, _> = json5::from_str(r#"{ host: "h", hots: "x" }"#);
        assert!(parsed.is_err());
        let parsed: SshProfile =
            json5::from_str(r#"{ host: "h", identityFile: "~/.ssh/k", options: ["A=b"] }"#)
                .unwrap();
        assert_eq!(
            parsed.identity_file.as_deref(),
            Some(std::path::Path::new("~/.ssh/k"))
        );
    }
}
