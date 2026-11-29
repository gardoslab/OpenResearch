//! SSH backend — run an experiment as a detached process on your own box.
//!
//! No scheduler: the target is a plain server you can `ssh` into. Everything
//! shells out to the `ssh` binary (like the k8s backend shells out to
//! `kubectl`), so auth is your `~/.ssh/config` + agent/keys — orx never reads a
//! key. A detached local service shares one persistent helper channel per target.
//! Unix attaches only to an authenticated master; Windows keeps the explicitly
//! authenticated ssh process alive. Background user-host work never logs in.
//!
//! A run from orx 0.2 lives in a remote run directory `<root>/runs/<run_id>/` (root defaults to
//! `~/.orx`) holding:
//!   run.sh      the launcher (exported env + snapshot-and-run payload)
//!   log         merged stdout/stderr
//!   pid         the detached process-group leader
//!   exit_code   written when the payload finishes

pub(crate) mod cleanup;
mod container;
pub(crate) mod hosts;
#[cfg(unix)]
mod prepared;
pub(crate) mod service;
#[cfg(unix)]
pub(crate) mod sharing;
pub use container::{
    resolve as resolve_container, validate_reference as validate_container_reference, ContainerRun,
};

#[cfg(unix)]
use std::path::PathBuf;
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

use crate::error::{anyhow, Result};

const ROUTE_FIELDS: &str = "hostname|user|port|controlpath|proxyjump|proxycommand|identityfile|certificatefile|identityagent|identitiesonly|pubkeyauthentication|passwordauthentication|kbdinteractiveauthentication|preferredauthentications|gssapiauthentication|hostbasedauthentication|hostkeyalias|stricthostkeychecking|userknownhostsfile|globalknownhostsfile|hostkeyalgorithms|pubkeyacceptedalgorithms|proxyusefdpass|bindaddress|bindinterface";

fn route_configuration(output: &str) -> String {
    // Match final can repeat unrelated list settings such as SendEnv.
    output
        .lines()
        .filter(|line| {
            line.split_once(' ')
                .is_some_and(|(key, _)| ROUTE_FIELDS.split('|').any(|field| field == key))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keep sockets out of config paths, which can exceed macOS's 104-byte limit.
#[cfg(unix)]
fn control_dir() -> PathBuf {
    control_dir_for(&crate::config::config_dir())
}

#[cfg(unix)]
fn control_dir_for(config_dir: &std::path::Path) -> PathBuf {
    use std::hash::{Hash as _, Hasher as _};

    let uid = unsafe { libc::geteuid() };
    let mut namespace = std::collections::hash_map::DefaultHasher::new();
    config_dir.hash(&mut namespace);
    PathBuf::from("/tmp").join(format!("orx-ssh-{uid}-{:08x}", namespace.finish() as u32))
}

#[cfg(unix)]
fn prepare_control_dir() -> Result<()> {
    let dir = control_dir();
    std::fs::create_dir_all(&dir).map_err(|e| {
        anyhow!(
            "Could not create SSH control directory {}: {e}",
            dir.display()
        )
    })?;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    let metadata = std::fs::symlink_metadata(&dir)?;
    let uid = unsafe { libc::geteuid() };
    if !metadata.file_type().is_dir() || metadata.uid() != uid {
        return Err(anyhow!(
            "SSH control path {} is not an owner-controlled directory.",
            dir.display()
        ));
    }
    let mut permissions = metadata.permissions();
    permissions.set_mode(0o700);
    std::fs::set_permissions(&dir, permissions)?;
    Ok(())
}

#[cfg(not(unix))]
fn prepare_control_dir() -> Result<()> {
    Ok(())
}

pub fn validate_host_options(options: &crate::config::SshHostSettings) -> Result<()> {
    if let Some(reference) = &options.container {
        validate_container_reference(reference)?;
    }
    if let Some(root) = &options.remote_root {
        validate_remote_root(root)?;
    }
    Ok(())
}

/// A configured remote storage root: absolute and free of shell metacharacters,
/// so it stays one path however a remote shell or batch script reads it.
pub fn validate_remote_root(root: &str) -> Result<()> {
    let components = root.strip_prefix('/').map(|rest| rest.split('/'));
    let valid = components.is_some_and(|mut components| {
        components.all(|part| {
            !matches!(part, "" | "." | "..")
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "._-+@".contains(c))
        })
    });
    if !valid {
        return Err(anyhow!(
            "Remote storage root must be an absolute path like /scratch/<user>/orx (letters, digits, . _ - + @; no trailing slash)."
        ));
    }
    Ok(())
}

/// A run's remote dir: under the configured root, or `$HOME`-relative by default.
pub fn remote_run_dir(root: Option<&str>, run_id: &str) -> String {
    match root {
        Some(root) => format!("{root}/runs/{run_id}"),
        None => format!(".orx/runs/{run_id}"),
    }
}

fn remote_source_dir(root: Option<&str>) -> String {
    match root {
        Some(root) => format!("{root}/source"),
        None => ".orx/source".into(),
    }
}

/// One shell word for a remote path; relative paths resolve against `$HOME`.
pub(crate) fn shell_path(path: &str) -> String {
    if path.starts_with('/') {
        sh_quote(path)
    } else {
        format!("\"$HOME/{path}\"")
    }
}

pub fn resolve_options(
    args: &crate::ExpRunArgs,
    settings: &crate::config::SshSettings,
) -> Result<(String, crate::config::SshHostSettings)> {
    let host = args
        .host
        .as_ref()
        .or(settings.default_host.as_ref())
        .filter(|host| !host.trim().is_empty())
        .ok_or_else(|| {
            anyhow!("SSH requires --host <alias> or a default host saved in SSH compute settings.")
        })?
        .clone();
    let saved = settings.hosts.get(&host).cloned().unwrap_or_default();
    let container = if args.no_container {
        None
    } else {
        args.container.clone().or_else(|| saved.container.clone())
    };
    let options = crate::config::SshHostSettings { container, ..saved };
    validate_host_options(&options)?;
    Ok((host, options))
}

/// An ssh endpoint. The classic ssh backend connects by `~/.ssh/config` alias
/// (`SshTarget::alias`); backends that learn an endpoint at runtime (an
/// OpenResearch box on a provider-assigned host:port) pass an explicit
/// `user@host` plus the options no config file knows about.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SshTarget {
    #[serde(skip)]
    pub(crate) transport:
        Option<std::sync::Arc<crate::engine::adapters::openresearch::LegacyTransport>>,
    /// What goes after `--`: an alias, or `user@host`.
    pub dest: String,
    #[serde(default)]
    pub managed_generation: Option<String>,
    #[serde(default)]
    pub auth_agent: Option<String>,
    #[serde(default)]
    pub run_id: Option<String>,
    /// Extra ssh args before `--` (e.g. `["-p", "2222", "-o", …]`).
    pub extra_opts: Vec<String>,
    /// Whether batch calls to this endpoint can authenticate unaided. Defaults
    /// to [`SecondFactor::None`] from both constructors, so every backend that
    /// predates this field is unchanged.
    #[serde(default)]
    pub second_factor: SecondFactor,
}

/// Whether this endpoint's *batch* calls can authenticate on their own.
///
/// `BatchMode=yes` does not merely silence keyboard-interactive — OpenSSH's
/// `authmethod_is_enabled` honours each method's `batch_flag`, so BatchMode
/// **removes** kbdint from the client's candidate list. On a host configured
/// `AuthenticationMethods publickey,keyboard-interactive` the key clears stage
/// one, the server asks for stage two, and the client has nothing left to
/// offer. A multiplexed session skips authentication entirely, which is why a
/// live ControlMaster — not a key — is the real credential on such a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SecondFactor {
    /// A key or agent is sufficient; `BatchMode=yes` authenticates cold. Every
    /// backend other than SGE.
    #[default]
    None,
    /// sshd demands `publickey,keyboard-interactive` (Duo/PAM — BU's SCC). A
    /// live ControlMaster is a hard prerequisite for every batch call.
    Required,
}

/// How to treat the remote's SSH host key for a `host_port` target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostKeyPolicy {
    /// `~/.ssh/config` + the user's own `known_hosts` decide everything — impose
    /// nothing. For a user-typed hostname they may already have pinned.
    UserConfig,
    /// `StrictHostKeyChecking=accept-new` against the user's real `known_hosts`:
    /// genuine trust-on-first-use — the first connection is accepted and
    /// recorded, and a later key change is caught. For a freshly-seen box
    /// identified by a raw IP (nothing to have pinned yet).
    AcceptNew,
    /// `StrictHostKeyChecking=no` + `UserKnownHostsFile=/dev/null`: accept any
    /// key every time, persist nothing. ONLY for machine-provisioned boxes whose
    /// proxy `host:port` pairs are recycled by the provider, where a real pin
    /// would just produce spurious mismatches (see `openresearch_ssh_target`).
    Ephemeral,
}

impl SshTarget {
    pub fn for_run(mut self, run_id: &str) -> Self {
        self.run_id = Some(run_id.to_owned());
        self
    }

    /// A bare alias — `~/.ssh/config` alone decides the endpoint.
    pub fn alias(host: &str) -> Self {
        Self {
            dest: host.to_string(),
            managed_generation: None,
            auth_agent: crate::local::shell_env::var("SSH_AUTH_SOCK")
                .map(|value| value.to_string_lossy().into_owned()),
            run_id: None,
            transport: None,
            extra_opts: Vec::new(),
            second_factor: SecondFactor::None,
        }
    }

    /// Opt this endpoint into the ControlMaster-is-mandatory contract.
    pub fn with_second_factor(mut self, second_factor: SecondFactor) -> Self {
        self.second_factor = second_factor;
        self
    }

    /// `dest` (an alias or `user@host`) on an explicit `port`, with an explicit
    /// host-key `policy`. Centralizes the `-p`/`-o` opt vector that both the
    /// `--remote` CLI and the openresearch backend need, so the host-key
    /// rationale lives in one place ([`HostKeyPolicy`]) instead of drifting
    /// across call sites.
    pub fn host_port(dest: String, port: u16, policy: HostKeyPolicy) -> Self {
        let mut extra_opts = vec!["-p".into(), port.to_string()];
        match policy {
            HostKeyPolicy::UserConfig => {}
            HostKeyPolicy::AcceptNew => {
                extra_opts.extend(["-o".into(), "StrictHostKeyChecking=accept-new".into()]);
            }
            HostKeyPolicy::Ephemeral => {
                extra_opts.extend([
                    "-o".into(),
                    "StrictHostKeyChecking=no".into(),
                    "-o".into(),
                    format!("UserKnownHostsFile={}", discarded_known_hosts().display()),
                    "-o".into(),
                    "LogLevel=ERROR".into(),
                ]);
            }
        }
        Self {
            dest,
            extra_opts,
            second_factor: SecondFactor::None,
            managed_generation: None,
            auth_agent: crate::local::shell_env::var("SSH_AUTH_SOCK")
                .map(|value| value.to_string_lossy().into_owned()),
            run_id: None,
            transport: None,
        }
    }
}

#[cfg(unix)]
fn discarded_known_hosts() -> PathBuf {
    PathBuf::from("/dev/null")
}

/// Windows' OpenSSH has no `/dev/null`, and would create a `\dev\null` on the current drive.
#[cfg(not(unix))]
fn discarded_known_hosts() -> std::path::PathBuf {
    crate::config::config_dir().join("ephemeral-known-hosts")
}

#[cfg(unix)]
fn control_path(target: &SshTarget) -> PathBuf {
    if target.extra_opts.is_empty() {
        return prepared::cached(target)
            .map(|connection| control_dir().join(connection.publication.socket_name))
            .unwrap_or_else(|| control_dir().join("%C"));
    }
    // A 16-hex hash leaves room for ssh's temporary bind suffix. It folds in
    // the extra opts so different ports never share a control socket.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    target.dest.hash(&mut h);
    target.extra_opts.hash(&mut h);
    target.auth_agent.hash(&mut h);
    control_dir().join(format!("{:016x}", h.finish()))
}

/// Shared ssh options: setup may prompt, background work never does; on unix one shared
/// socket lets a single login cover both.
///
/// `ServerAlive*` is not decoration. `ConnectTimeout` only bounds the TCP
/// handshake, and a multiplexed call performs no handshake at all — it hands
/// the channel to a master that already holds the socket. If that socket is
/// half-open (laptop sleep, a Wi-Fi/VPN change, a NAT table reaped mid-run)
/// nothing below the application layer ever notices: the master stays
/// resident, `ssh -O check` keeps answering "running" because it is a local
/// unix-socket query, and every channel opened through it blocks forever.
/// Keepalives are the only thing that turns that into an observable failure —
/// after `Interval * CountMax` (~90s) the master exits, its control socket
/// goes away, and callers get a prompt error they can recover from.
fn ssh_opts(target: &SshTarget, batch: bool) -> Vec<String> {
    #[cfg(unix)]
    if target.extra_opts.is_empty() {
        if let Some(connection) = prepared::cached(target) {
            return ssh_opts_prepared(target, batch, &connection);
        }
    }
    ssh_options(target, batch, multiplexing_opts(target), None)
}

#[cfg(unix)]
fn ssh_opts_prepared(
    target: &SshTarget,
    batch: bool,
    connection: &prepared::Prepared,
) -> Vec<String> {
    ssh_options(
        target,
        batch,
        multiplexing_opts_for(
            &connection
                .path
                .with_file_name(&connection.publication.socket_name),
        ),
        Some(&connection.snapshot),
    )
}

fn ssh_options(
    target: &SshTarget,
    batch: bool,
    multiplexing: Vec<String>,
    config: Option<&std::path::Path>,
) -> Vec<String> {
    let mut opts = vec![
        "-o".into(),
        format!("BatchMode={}", if batch { "yes" } else { "no" }),
        "-o".into(),
        "ConnectTimeout=10".into(),
        "-o".into(),
        "ServerAliveInterval=30".into(),
        "-o".into(),
        "ServerAliveCountMax=3".into(),
        "-o".into(),
        "TCPKeepAlive=yes".into(),
    ];
    opts.extend(multiplexing);
    opts.extend(target.extra_opts.iter().cloned());
    let config = config.map_or_else(crate::config::ssh_config, std::path::Path::to_path_buf);
    opts.extend(["-F".into(), config.to_string_lossy().into_owned()]);
    opts
}

#[cfg(unix)]
fn multiplexing_opts(target: &SshTarget) -> Vec<String> {
    multiplexing_opts_for(&control_path(target))
}

#[cfg(unix)]
fn multiplexing_opts_for(path: &std::path::Path) -> Vec<String> {
    vec![
        "-o".into(),
        "ControlMaster=auto".into(),
        "-o".into(),
        format!("ControlPath={}", path.display()),
        "-o".into(),
        "ControlPersist=86400".into(),
    ]
}

/// Win32-OpenSSH cannot multiplex, and a ControlPath inherited from ssh_config fails the
/// connection ("getsockname failed: Not a socket"); only explicit opts override it.
#[cfg(not(unix))]
fn multiplexing_opts(_target: &SshTarget) -> Vec<String> {
    vec![
        "-o".into(),
        "ControlMaster=no".into(),
        "-o".into(),
        "ControlPath=none".into(),
    ]
}

/// Arguments for a long-lived local forward, riding the same authenticated
/// ControlMaster as settings and background jobs where the platform has one.
pub(crate) fn forward_args(
    target: &SshTarget,
    forward: &str,
    remote_cmd: &str,
) -> Result<Vec<String>> {
    prepare_control_dir()?;
    let mut args = ssh_opts(target, true);
    // Keepalives come from `ssh_opts`; a forward adds only its own failure mode.
    args.extend(["-o".into(), "ExitOnForwardFailure=yes".into()]);
    args.extend([
        // No PTY: the remote session bearer is delivered over stdin and must
        // never be echoed by terminal line discipline.
        "-T".into(),
        "-L".into(),
        forward.into(),
        "--".into(),
        target.dest.clone(),
        remote_cmd.into(),
    ]);
    Ok(args)
}

pub(crate) struct InteractiveConnection {
    pub args: Vec<String>,
    #[cfg(unix)]
    _lock: crate::file_lock::FileLock,
}

/// Retires unusable Unix masters and holds their lock through the interactive login.
pub(crate) async fn prepare_interactive_connection(
    target: &SshTarget,
    persist: Option<u64>,
    remote_command: Option<String>,
) -> Result<InteractiveConnection> {
    prepare_control_dir()?;
    #[cfg(unix)]
    let connection = if target.extra_opts.is_empty() {
        Some(prepared::prepare(target, true).await?)
    } else {
        None
    };
    #[cfg(unix)]
    let path = connection
        .as_ref()
        .map(|connection| connection.path.clone())
        .unwrap_or_else(|| control_path(target));
    #[cfg(unix)]
    let options = connection
        .as_ref()
        .map(|connection| ssh_opts_prepared(target, false, connection))
        .unwrap_or_else(|| ssh_opts(target, false));
    #[cfg(not(unix))]
    let options = ssh_opts(target, false);
    #[cfg(unix)]
    let lock = lock_master(&path).await?;
    #[cfg(unix)]
    if control_master(target, &path, &options, "check").await? {
        if !master_accepts_sessions(target, &path, &options).await?
            && !control_master(target, &path, &options, "stop").await?
        {
            return Err(anyhow!("Could not retire the existing SSH connection; retry Connect once the gateway responds."));
        }
    } else {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut args = Vec::new();
    if let Some(seconds) = persist {
        args.extend(["-o".into(), format!("ControlPersist={seconds}")]);
    }
    args.extend(options);
    args.extend([
        "--".into(),
        target.dest.clone(),
        remote_command.unwrap_or_else(|| "true".into()),
    ]);
    Ok(InteractiveConnection {
        args,
        #[cfg(unix)]
        _lock: lock,
    })
}

#[cfg(unix)]
async fn lock_master(path: &std::path::Path) -> Result<crate::file_lock::FileLock> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    Ok(crate::file_lock::FileLock::new(file))
}

#[cfg(unix)]
async fn control_master(
    target: &SshTarget,
    path: &std::path::Path,
    options: &[String],
    operation: &str,
) -> Result<bool> {
    let mut command = crate::process::tokio_command("ssh");
    command
        .env("ORX_SSH_PROBE", "1")
        .args(["-O", operation, "-S"])
        .arg(path)
        .args(options)
        .arg("--")
        .arg(&target.dest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let status = tokio::time::timeout(Duration::from_secs(10), command.status())
        .await
        .map_err(|_| anyhow!("Timed out trying to {operation} the SSH master; retry Connect once the gateway responds."))?
        .map_err(|e| anyhow!("Could not {operation} the SSH master: {e}"))?;
    Ok(status.success())
}

pub(crate) fn interactive_args(target: &SshTarget) -> Result<Vec<String>> {
    prepare_control_dir()?;
    let mut args = ssh_opts(target, false);
    args.extend(["--".into(), target.dest.clone(), "true".into()]);
    Ok(args)
}

#[cfg(not(unix))]
pub(crate) async fn master_is_running(_target: &SshTarget) -> Result<bool> {
    Ok(false)
}

#[cfg(unix)]
pub(crate) async fn master_is_running(target: &SshTarget) -> Result<bool> {
    prepare_control_dir()?;
    let path = resolved_control_path(target).await?;
    if !path.try_exists()? {
        return Ok(false);
    }
    let options = ssh_opts(target, true);
    control_master(target, &path, &options, "check").await
}

/// A batch call refused to run: this endpoint needs a second factor and its
/// multiplexed master is gone. Recoverable — nothing about the remote job
/// changed, only our transport — so callers `downcast_ref` to tell it apart
/// from a real remote failure and never mark a live job failed.
#[derive(Debug, Clone)]
pub struct MasterRequired {
    pub dest: String,
    /// Exactly what a human can run to re-establish it.
    pub login_command: String,
}

impl std::fmt::Display for MasterRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{host} requires a second factor (Duo) that orx's background connections cannot \
             answer. They ride one SSH session you open yourself:\n\n    {orx} ssh connect \
             {host}\n\nApprove the prompt; orx keeps that session alive for every submit, \
             status poll and log read. A plain `ssh {host}` will not do — orx uses its own \
             private ControlPath.",
            host = self.dest,
            orx = crate::invocation::orx(),
        )?;
        // The raw form, for anyone debugging outside orx — it carries the
        // private ControlPath that makes a plain `ssh` insufficient.
        if !self.login_command.is_empty() {
            write!(f, "\n\n(equivalently: {})", self.login_command)?;
        }
        Ok(())
    }
}

impl std::error::Error for MasterRequired {}

/// Does this ssh failure mean the second factor could never be attempted?
/// Backstop for the race where the master dies between check and exec.
pub fn is_second_factor_failure(message: &str) -> bool {
    message.contains("Permission denied") && message.contains("keyboard-interactive")
}

fn master_required(target: &SshTarget) -> MasterRequired {
    MasterRequired {
        dest: target.dest.clone(),
        login_command: master_login_command(target).unwrap_or_default(),
    }
}

/// `Ok(())` unless this endpoint needs a second factor and has no live master.
/// Free for every existing backend — the flag short-circuits before any syscall.
async fn require_master(target: &SshTarget) -> Result<()> {
    if target.second_factor == SecondFactor::None {
        return Ok(());
    }
    if master_is_running(target).await.unwrap_or(false) {
        return Ok(());
    }
    Err(master_required(target).into())
}

/// The exact shell command that re-establishes the multiplexed master these
/// batch calls ride on.
///
/// This is NOT `ssh <alias>`: orx keeps its control socket in a private
/// `/tmp/orx-ssh-<uid>-<hash>/` directory, so a plain login authenticates a
/// session orx cannot see. The rendered command carries orx's ControlPath.
pub fn master_login_command(target: &SshTarget) -> Result<String> {
    let args = interactive_args(target)?;
    let mut parts = vec!["ssh".to_string()];
    parts.extend(
        args.into_iter()
            .map(|a| if a.contains(' ') { sh_quote(&a) } else { a }),
    );
    Ok(parts.join(" "))
}

/// The ControlPath a live master is listening on, for anyone riding the
/// session from outside orx (a shell, another tool, a coding agent poking at
/// the host directly). It is a real unix socket on disk — `ssh -S <this> --
/// <dest> <cmd>` authenticates nothing and just hands the channel to
/// whichever process already holds it, orx or not. `None` on Windows, where
/// there is no master to point at.
#[cfg(unix)]
pub fn control_path_for_riding(target: &SshTarget) -> Option<PathBuf> {
    Some(control_path(target))
}

#[cfg(not(unix))]
pub fn control_path_for_riding(_target: &SshTarget) -> Option<std::path::PathBuf> {
    None
}

#[cfg(unix)]
const MASTER_PROBE_TIMEOUT: Duration = Duration::from_secs(45);

/// Try to (re)establish the master WITHOUT a terminal.
///
/// Runs the interactive method — the only one that can reach
/// keyboard-interactive at all — but shaped so it is *structurally* incapable
/// of prompting, so it can never wedge a headless supervisor:
///   * `setsid()` before exec: no controlling terminal, so OpenSSH's
///     `open("/dev/tty")` fails and `readpassphrase(RPP_REQUIRE_TTY)` returns
///     ENOTTY instead of blocking. (`/dev/null` on stdin is NOT enough —
///     `read_passphrase` is called without `RP_ALLOW_STDIN` and reads the tty.)
///   * `SSH_ASKPASS_REQUIRE=force` with `SSH_ASKPASS` pointed at a path that
///     does not exist, and `DISPLAY` cleared.
///   * `NumberOfPasswordPrompts=1`: one empty answer, not three.
///   * `PasswordAuthentication=no`: BatchMode=no would otherwise re-enable
///     password auth and send that empty string as a unix password.
///   * an outer timeout, independent of the local OpenSSH version's behaviour.
///
/// Inside the cluster's second-factor grace window (SCC: 30 days per source
/// IP plus login node) PAM answers with zero prompts and this succeeds
/// silently, so
/// a master lost to laptop sleep or a network change self-heals. Outside it,
/// ssh exits in seconds. Returns `Ok(false)` — not an error — for the expired
/// grace: that is a normal, user-actionable state.
#[cfg(unix)]
pub(crate) async fn ensure_master_headless(target: &SshTarget) -> Result<bool> {
    if master_is_running(target).await.unwrap_or(false) {
        return Ok(true);
    }
    prepare_control_dir()?;
    let mut args = ssh_opts(target, false);
    for option in [
        "NumberOfPasswordPrompts=1",
        "PasswordAuthentication=no",
        "KbdInteractiveAuthentication=yes",
    ] {
        args.extend(["-o".into(), option.into()]);
    }
    args.extend(["-T".into(), "--".into(), target.dest.clone(), "true".into()]);

    let mut cmd = crate::process::tokio_command("ssh");
    cmd.args(args)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .env("SSH_ASKPASS", "/nonexistent/orx-never-prompts")
        .env_remove("DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // SAFETY: setsid() is async-signal-safe and the child is about to exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    match tokio::time::timeout(MASTER_PROBE_TIMEOUT, cmd.status()).await {
        Ok(Ok(_)) => master_is_running(target).await,
        Ok(Err(e)) => Err(anyhow!("Could not run ssh: {e}")),
        Err(_) => Ok(false), // kill_on_drop reaps it
    }
}

/// Windows cannot multiplex, so there is no master to establish.
#[cfg(not(unix))]
pub(crate) async fn ensure_master_headless(_target: &SshTarget) -> Result<bool> {
    Ok(false)
}

/// A remote run dir rendered as a single shell word.
///
/// A relative dir keeps the historical `$HOME`-anchored meaning (the ssh and
/// slurm backends' `.orx/runs/<id>`); an ABSOLUTE dir is used verbatim and
/// single-quoted — the SGE backend roots its runs on a project filesystem
/// because SCC home dirs carry a hard 10 GB quota. The relative branch emits
/// the exact literal the callers used before, so those backends' remote
/// commands are unchanged.
pub(crate) fn remote_path(dir: &str) -> String {
    // Never `Path::is_absolute()`: this is a POSIX remote path being judged on
    // a possibly-Windows client.
    if dir.starts_with('/') {
        sh_quote(dir)
    } else {
        format!("\"$HOME/{dir}\"")
    }
}

#[cfg(unix)]
async fn master_accepts_sessions(
    target: &SshTarget,
    path: &std::path::Path,
    options: &[String],
) -> Result<bool> {
    let mut command = crate::process::tokio_command("ssh");
    command
        .env("ORX_SSH_PROBE", "1")
        // Refused mux sessions can fall back to a new transport; this probe must not.
        .args([
            "-oBatchMode=yes",
            "-oControlMaster=no",
            "-oControlPersist=no",
            "-oProxyCommand=false",
            "-oClearAllForwardings=yes",
            "-oRemoteCommand=none",
            "-T",
            "-S",
        ])
        .arg(path)
        .args(options)
        .args(["--", &target.dest, "echo __ORX_SESSION_OK__"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| anyhow!("Timed out probing the existing SSH connection; retry Connect once the gateway responds."))??;
    Ok(output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line == "__ORX_SESSION_OK__"))
}

#[cfg(unix)]
async fn resolved_control_path(target: &SshTarget) -> Result<PathBuf> {
    if !target.extra_opts.is_empty() {
        return Ok(control_path(target));
    }
    Ok(prepared::prepare(target, false).await?.path)
}

pub(crate) fn prepare_sharing_env(cmd: &mut tokio::process::Command) {
    cmd.env_remove("ORX_SSH_PROBE");
    #[cfg(unix)]
    cmd.env("ORX_SSH_CONTROL_DIR", control_dir());
    #[cfg(not(unix))]
    cmd.env_remove("ORX_SSH_CONTROL_DIR");
}

pub(crate) async fn setup_connection_sharing(target: &SshTarget) -> Option<String> {
    #[cfg(unix)]
    if target.extra_opts.is_empty() && target.transport.is_none() {
        return sharing::setup(target).await.err().map(|error| {
            format!("SSH login succeeded, but connection sharing is unavailable: {error}")
        });
    }
    #[cfg(not(unix))]
    let _ = target;
    None
}

/// Run a command on `target` over ssh, feeding `stdin` if given, returning stdout.
/// A non-zero exit is an error carrying stderr (the ssh/remote failure reason).
/// Shared with the slurm backend, which drives a cluster's login node the same
/// way, and the openresearch backend, which drives a provisioned box.
pub(crate) async fn ssh_run(
    target: &SshTarget,
    remote_cmd: &str,
    stdin: Option<&str>,
) -> Result<String> {
    if target.second_factor == SecondFactor::Required {
        return direct_run(target, remote_cmd, stdin).await;
    }
    if let Some(transport) = &target.transport {
        return transport
            .execute(remote_cmd, stdin.map(str::as_bytes).unwrap_or_default())
            .await;
    }
    service::execute(target, remote_cmd, stdin.map(str::as_bytes)).await
}

/// Ceiling on one non-streaming remote command.
///
/// Belt to the keepalives' braces: those let a dead master notice within ~90s,
/// but nothing bounds a call that is merely pathological (an NFS-blocked
/// `tail` on a hung mount, a login node under load, a `qstat` behind a stuck
/// qmaster). The supervisor's poll and log-tail loops are the ones that matter
/// — each caller treats a timeout as a retryable error, so the cost of being
/// wrong here is one wasted poll, while the cost of no ceiling at all is a run
/// whose log silently stops advancing until someone notices by eye.
const SSH_EXEC_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) async fn direct_run(
    target: &SshTarget,
    command: &str,
    input: Option<&str>,
) -> Result<String> {
    direct_run_bytes(target, command, input.map(str::as_bytes)).await
}

pub(crate) async fn direct_run_bytes(
    target: &SshTarget,
    remote_cmd: &str,
    stdin: Option<&[u8]>,
) -> Result<String> {
    match tokio::time::timeout(
        SSH_EXEC_TIMEOUT,
        ssh_run_bytes_inner(target, remote_cmd, stdin),
    )
    .await
    {
        Ok(result) => result,
        // `kill_on_drop` reaps the child as the future is dropped.
        Err(_) => Err(anyhow!(
            "ssh {} timed out after {}s running a remote command.",
            target.dest,
            SSH_EXEC_TIMEOUT.as_secs()
        )),
    }
}

async fn ssh_run_bytes_inner(
    target: &SshTarget,
    remote_cmd: &str,
    stdin: Option<&[u8]>,
) -> Result<String> {
    prepare_control_dir()?;
    require_master(target).await?;
    #[cfg(unix)]
    if target.extra_opts.is_empty() {
        prepared::prepare(target, false).await?;
    }
    let mut cmd = crate::process::tokio_command("ssh");
    cmd.env("ORX_SSH_PROBE", "1");
    cmd.args(ssh_opts(target, true))
        .arg("--")
        .arg(&target.dest)
        .arg(remote_cmd)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            anyhow!("`ssh` not found on PATH — the SSH backend needs the OpenSSH client.")
        } else {
            anyhow!("Could not run ssh: {e}")
        }
    })?;
    if let Some(input) = stdin {
        use tokio::io::AsyncWriteExt as _;
        if let Some(mut pipe) = child.stdin.take() {
            let _ = pipe.write_all(input).await;
            drop(pipe); // EOF
        }
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| anyhow!("ssh wait failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        // Race: the master died between require_master and the exec.
        if target.second_factor == SecondFactor::Required && is_second_factor_failure(err) {
            return Err(master_required(target).into());
        }
        return Err(anyhow!(
            "ssh {} failed{}: {}",
            target.dest,
            out.status
                .code()
                .map(|c| format!(" (exit {c})"))
                .unwrap_or_default(),
            if err.is_empty() { "no stderr" } else { err }
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// As [`ssh_run`], but streams a local file to the remote command's stdin.
///
/// Deliberately NOT under [`SSH_EXEC_TIMEOUT`]: this is the source-archive
/// upload, whose duration scales with the snapshot size and the link, so any
/// fixed ceiling would abort legitimate transfers. It runs on the user-facing
/// submit path where a stall is visible, not inside a headless supervisor
/// loop, and the keepalives in [`ssh_opts`] still bound a dead connection.
async fn ssh_run_file(
    target: &SshTarget,
    remote_cmd: &str,
    source: &std::path::Path,
) -> Result<String> {
    prepare_control_dir()?;
    require_master(target).await?;
    let mut child = crate::process::tokio_command("ssh")
        .args(ssh_opts(target, true))
        .arg("--")
        .arg(&target.dest)
        .arg(remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| anyhow!("Could not run ssh: {e}"))?;
    let mut file = tokio::fs::File::open(source).await?;
    if let Some(mut pipe) = child.stdin.take() {
        tokio::io::copy(&mut file, &mut pipe).await?;
        drop(pipe);
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| anyhow!("ssh wait failed: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        if target.second_factor == SecondFactor::Required && is_second_factor_failure(err) {
            return Err(master_required(target).into());
        }
        return Err(anyhow!("ssh {} failed: {}", target.dest, err));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Upload a content-addressed tar once, then materialize it into this run's
/// private `repo/` directory. Both the cache write and extraction are safe to
/// repeat after a client or supervisor restart.
pub async fn stage_source(
    target: &SshTarget,
    run_id: &str,
    archive: &std::path::Path,
    digest: &str,
    container: Option<&ContainerRun>,
) -> Result<String> {
    stage_source_under(target, None, run_id, archive, digest, container).await
}

/// As [`stage_source`], but rooted at `base` — an ABSOLUTE remote directory —
/// when given. `None` means `$HOME`. Returns the run dir: relative to `$HOME`
/// for `None`, absolute otherwise.
///
/// The presence probe is `test -r`, not `test -f`: under an absolute base the
/// tree may be a shared group filesystem, where another user's 0600 cache entry
/// exists but cannot be read — `-f` would report it present and the following
/// `tar -xf` would fail with EACCES.
pub async fn stage_source_under(
    target: &SshTarget,
    base: Option<&str>,
    run_id: &str,
    archive: &std::path::Path,
    digest: &str,
    container: Option<&ContainerRun>,
) -> Result<String> {
    let root = match base {
        Some(base) => format!("{}/.orx", base.trim_end_matches('/')),
        None => ".orx".to_string(),
    };
    let dir = format!("{root}/runs/{run_id}");
    let cache = format!("{root}/source/{digest}.tar");
    let (d, c) = (remote_path(&dir), remote_path(&cache));
    let runs = remote_path(&format!("{root}/runs"));
    let source = remote_path(&format!("{root}/source"));

    let present = ssh_run(
        target,
        &format!("test -r {c} && echo present || true"),
        None,
    )
    .await?;
    if present.trim() != "present" {
        let upload = format!(
            "umask 077; mkdir -p {source}; \
             tmp={c}.tmp.$$; cat > \"$tmp\" && mv \"$tmp\" {c}"
        );
        ssh_run_file(target, &upload, archive).await?;
    }
    if let Some(_container) = container {
        return Err(anyhow!(
            "Containers are not supported with stage_source_under"
        ));
    } else {
        ssh_run(
            target,
            &format!(
                "umask 077; mkdir -p {runs} {d}/repo; \
                 chmod 700 {runs} {d} {d}/repo; \
                 tar -xf {c} -C {d}/repo"
            ),
            None,
        )
        .await?;
    }
    Ok(dir)
}

/// One poll of the remote log past `skip` lines. Unlike the streaming backends
/// this returns promptly (the supervisor loops every ~2s); `idle` is unused.
pub async fn stream_logs(
    target: &SshTarget,
    dir: &str,
    skip: u64,
    _idle: Duration,
    sink: &mut (dyn FnMut(&str) + Send),
) -> Result<u64> {
    let cmd = format!(
        "tail -n +{} {}/log 2>/dev/null || true",
        skip + 1,
        remote_path(dir)
    );
    let out = ssh_run(target, &cmd, None).await?;
    let mut seen = skip;
    // A trailing newline yields a final empty element under split('\n'); use
    // lines() which ignores it, matching the "one line = one log line" contract.
    for line in out.lines() {
        seen += 1;
        sink(line);
    }
    Ok(seen)
}

/// A negative age (the file is stamped in the remote's future) counts as fresh.
#[cfg(test)]
fn parse_log_age(out: &str) -> Option<Duration> {
    let secs: i64 = out.trim().parse().ok()?;
    Some(Duration::from_secs(secs.max(0) as u64))
}

/// Single-quote a value for safe embedding in the remote bash script.
pub(crate) fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

const HOST_PROCESS_HELPERS: &str = r#"
host_process_alive() {
    local p="$1" stat fields pgid state file
    if [ -r "/proc/$p/stat" ]; then
        IFS= read -r stat < "/proc/$p/stat" || return 1
        stat=${stat##*) }
        read -ra fields <<< "$stat"
        if [ "${fields[0]}" != Z ] && [ "${fields[0]}" != X ]; then return 0; fi
        if [ "${fields[2]}" = "$p" ]; then
            for file in /proc/[0-9]*/stat; do
                IFS= read -r stat < "$file" 2>/dev/null || continue
                stat=${stat##*) }
                read -ra fields <<< "$stat"
                if [ "${fields[2]}" = "$p" ] && [ "${fields[0]}" != Z ] && [ "${fields[0]}" != X ]; then return 0; fi
            done
            return 1
        fi
        return 1
    else
        stat=$(ps -o pgid= -o stat= -p "$p" 2>/dev/null) || return 1
        read -r pgid state <<< "$stat"
        if [[ $state != Z* && $state != X* ]]; then return 0; fi
        if [ "$pgid" = "$p" ]; then
            ps -e -o pgid= -o stat= | awk -v p="$p" '$1 == p && $2 !~ /^[ZX]/ { alive=1 } END { exit !alive }'
        else
            return 1
        fi
    fi
}

host_group_alive() {
    local p="$1" file stat fields
    if [ -d /proc ]; then
        for file in /proc/[0-9]*/stat; do
            IFS= read -r stat < "$file" 2>/dev/null || continue
            stat=${stat##*) }
            read -ra fields <<< "$stat"
            if [ "${fields[2]}" = "$p" ] && [ "${fields[0]}" != Z ] && [ "${fields[0]}" != X ]; then return 0; fi
        done
        return 1
    fi
    ps -e -o pgid= -o stat= 2>/dev/null | awk -v p="$p" '$1 == p && $2 !~ /^[ZX]/ { alive=1 } END { exit !alive }'
}
"#;

/// Per-host readiness for the Settings UI: can we reach it and execute snapshots?
pub struct SshPreflight {
    pub reachable: bool,
    pub tools_found: bool,
    pub missing_tools: Vec<String>,
    pub error: Option<String>,
}

pub async fn preflight(target: &SshTarget) -> SshPreflight {
    match ssh_run(
        target,
        "command -v bash >/dev/null 2>&1 || echo MISSING_BASH; \
         command -v tar >/dev/null 2>&1 || echo MISSING_TAR",
        None,
    )
    .await
    {
        Ok(out) => {
            if let Some(warning) = setup_connection_sharing(target).await {
                eprintln!("orx: warning: {warning}");
            }
            let missing_tools = [("MISSING_BASH", "bash"), ("MISSING_TAR", "tar")]
                .into_iter()
                .filter(|(marker, _)| out.contains(marker))
                .map(|(_, tool)| tool.to_string())
                .collect::<Vec<_>>();
            let error = (!missing_tools.is_empty()).then(|| {
                format!(
                    "This host needs {} installed before orx can copy and run experiments. Install the missing tools, then retest.",
                    missing_tools.join(" and ")
                )
            });
            SshPreflight {
                reachable: true,
                tools_found: missing_tools.is_empty(),
                missing_tools,
                error,
            }
        }
        Err(e) => SshPreflight {
            reachable: false,
            tools_found: false,
            missing_tools: Vec::new(),
            error: Some(e.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_roots_are_absolute_plain_paths() {
        for root in ["/scratch/me/orx", "/data/user.name/orx-1", "/gpfs/a+b@c"] {
            validate_remote_root(root).unwrap();
        }
        for root in [
            "",
            "/",
            "scratch/orx",
            "~/orx",
            "/scratch/orx/",
            "/scratch//orx",
            "/scratch/../etc",
            "/scratch/$USER",
            "/scratch/a b",
            "/scratch/`id`",
            "/scratch/x;rm",
            "/scratch/'q'",
        ] {
            assert!(validate_remote_root(root).is_err(), "{root}");
        }
        assert_eq!(remote_run_dir(None, "r1"), ".orx/runs/r1");
        assert_eq!(
            remote_run_dir(Some("/scratch/orx"), "r1"),
            "/scratch/orx/runs/r1"
        );
        assert_eq!(shell_path(".orx/runs/r1"), "\"$HOME/.orx/runs/r1\"");
        assert_eq!(shell_path("/scratch/orx/runs/r1"), "'/scratch/orx/runs/r1'");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn interactive_login_removes_orphaned_sockets_and_broken_symlinks() {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let target = SshTarget::alias(&format!("orx-test-{}", uuid::Uuid::new_v4()));
        prepare_control_dir().unwrap();
        let path = resolved_control_path(&target).await.unwrap();
        drop(UnixListener::bind(&path).unwrap());
        prepare_interactive_connection(&target, None, None)
            .await
            .unwrap();
        assert!(std::fs::symlink_metadata(&path).is_err());
        symlink(path.with_extension("missing"), &path).unwrap();
        let args = prepare_interactive_connection(&target, Some(120), None)
            .await
            .unwrap();
        assert!(std::fs::symlink_metadata(&path).is_err());
        assert_eq!(args.args[..2], ["-o", "ControlPersist=120"]);
        let socket = UnixListener::bind(&path).unwrap();
        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            prepare_interactive_connection(&target, None, None)
        )
        .await
        .is_err());
        assert!(path.exists());
        drop(socket);
        drop(args);
        assert!(prepare_interactive_connection(&target, None, None)
            .await
            .is_ok());
        let opts = ssh_opts(&target, true);
        for option in [
            "ServerAliveInterval=30",
            "ServerAliveCountMax=3",
            "TCPKeepAlive=yes",
        ] {
            assert!(opts.iter().any(|value| value == option));
        }
    }

    /// Replaces a forked child with `sleep`. Sleeping in place would hold every descriptor the
    /// test process had open, so other tests' pipes, sockets and locks would not close.
    #[cfg(unix)]
    fn exec_sleep() -> ! {
        let argv = [c"sleep".as_ptr(), c"60".as_ptr(), std::ptr::null()];
        unsafe {
            libc::execv(c"/bin/sleep".as_ptr(), argv.as_ptr());
            libc::_exit(127)
        }
    }

    #[cfg(unix)]
    #[test]
    fn host_probe_waits_for_live_group_members() {
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            unsafe { libc::setsid() };
            let member = unsafe { libc::fork() };
            if member == 0 {
                exec_sleep();
            }
            unsafe { libc::_exit(0) };
        }

        let mut zombie = false;
        for _ in 0..100 {
            let output = crate::process::command("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .unwrap();
            zombie = String::from_utf8_lossy(&output.stdout)
                .trim()
                .starts_with('Z');
            if zombie {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let alive = || {
            crate::process::command("bash")
                .arg("-c")
                .arg(format!("{HOST_PROCESS_HELPERS}\nhost_process_alive {pid}"))
                .status()
                .unwrap()
                .success()
        };
        let with_member = alive();
        unsafe { libc::kill(-pid, libc::SIGKILL) };
        let mut without_member = false;
        for _ in 0..100 {
            if !alive() {
                without_member = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        assert!(zombie);
        assert!(with_member);
        assert!(without_member);
    }

    #[test]
    fn alias_target_adds_no_extra_opts() {
        let target = SshTarget::alias("mybox");
        assert_eq!(target.dest, "mybox");
        assert!(target.extra_opts.is_empty());
        // No `-p`/`-o Strict…` beyond the shared multiplexing opts and `-F`.
        let shared = 12 + multiplexing_opts(&target).len();
        assert_eq!(ssh_opts(&target, true).len(), shared);
    }

    #[test]
    fn host_port_policy_shapes_the_opt_vector() {
        // UserConfig: -p only, user's own config/known_hosts untouched.
        let t = SshTarget::host_port("root@h".into(), 2222, HostKeyPolicy::UserConfig);
        assert_eq!(t.extra_opts, vec!["-p".to_string(), "2222".to_string()]);

        // AcceptNew: real TOFU — accept-new, but NOT /dev/null.
        let t = SshTarget::host_port("root@h".into(), 2222, HostKeyPolicy::AcceptNew);
        let joined = t.extra_opts.join(" ");
        assert!(joined.contains("-p 2222"));
        assert!(joined.contains("StrictHostKeyChecking=accept-new"));
        assert!(!joined.contains("/dev/null"));

        // Ephemeral: provider box — accept-anything, persist nothing. Assert the
        // EXACT vector so the openresearch backend (which relies on this shape,
        // incl. LogLevel=ERROR and ordering) can't silently drift.
        let t = SshTarget::host_port("root@h".into(), 2222, HostKeyPolicy::Ephemeral);
        let (head, known_hosts, tail) = (&t.extra_opts[..5], &t.extra_opts[5], &t.extra_opts[6..]);
        assert_eq!(head, ["-p", "2222", "-o", "StrictHostKeyChecking=no", "-o"]);
        assert_eq!(tail, ["-o", "LogLevel=ERROR"]);
        #[cfg(unix)]
        assert_eq!(known_hosts, "UserKnownHostsFile=/dev/null");
        // By shape: on Windows it follows XDG_CONFIG_HOME, which telemetry tests mutate.
        #[cfg(not(unix))]
        assert!(
            known_hosts.starts_with("UserKnownHostsFile=")
                && known_hosts.ends_with("ephemeral-known-hosts")
        );
    }

    #[cfg(unix)]
    #[test]
    fn multiplexing_is_on_and_persistent() {
        let opts = multiplexing_opts(&SshTarget::alias("cluster"));
        assert_eq!(opts[0..2], ["-o", "ControlMaster=auto"]);
        assert!(opts[3].starts_with("ControlPath="));
        assert_eq!(opts[4..6], ["-o", "ControlPersist=86400"]);
    }

    /// Present and off, not absent: a user's own ssh_config would otherwise
    /// re-enable a ControlPath that fails the connection.
    #[cfg(not(unix))]
    #[test]
    fn multiplexing_is_disabled_not_omitted() {
        assert_eq!(
            multiplexing_opts(&SshTarget::alias("cluster")),
            vec!["-o", "ControlMaster=no", "-o", "ControlPath=none"],
        );
    }

    /// Explicit targets on the same host but different ports must not share a
    /// ControlMaster socket — the opts are part of the ControlPath hash.
    #[cfg(unix)]
    #[test]
    fn control_path_differs_per_port() {
        let control_path = |t: &SshTarget| {
            ssh_opts(t, true)
                .into_iter()
                .find(|o| o.starts_with("ControlPath="))
                .unwrap()
        };
        let mk = |port: &str| SshTarget {
            dest: "root@h".to_string(),
            managed_generation: None,
            auth_agent: crate::local::shell_env::var("SSH_AUTH_SOCK")
                .map(|value| value.to_string_lossy().into_owned()),
            run_id: None,
            transport: None,
            extra_opts: vec!["-p".into(), port.into()],
            second_factor: SecondFactor::None,
        };
        assert_ne!(control_path(&mk("22022")), control_path(&mk("22023")));
        assert_eq!(control_path(&mk("22022")), control_path(&mk("22022")));
    }

    /// THE load-bearing invariant of the second-factor design. The master is
    /// primed by the Settings "Connect" button, which builds a plain
    /// `alias()` (i.e. `SecondFactor::None`). If the flag entered the control
    /// path hash, SGE's batch calls would look for a socket at a different
    /// path and Connect would silently stop helping.
    #[cfg(unix)]
    #[test]
    fn second_factor_does_not_change_the_control_path() {
        let plain = SshTarget::alias("scc1");
        let guarded = SshTarget::alias("scc1").with_second_factor(SecondFactor::Required);
        assert_eq!(control_path(&plain), control_path(&guarded));
    }

    /// The flag must not leak into the argv either — it only gates whether we
    /// spawn at all.
    #[test]
    fn batch_opts_are_identical_for_both_second_factor_values() {
        let plain = SshTarget::alias("scc1");
        let guarded = SshTarget::alias("scc1").with_second_factor(SecondFactor::Required);
        assert_eq!(ssh_opts(&plain, true), ssh_opts(&guarded, true));
    }

    #[test]
    fn log_age_reads_the_remote_answer_and_ignores_anything_else() {
        assert_eq!(parse_log_age("5421\n"), Some(Duration::from_secs(5421)));
        assert_eq!(parse_log_age("-3\n"), Some(Duration::ZERO));
        assert_eq!(parse_log_age(""), None, "no file, so no answer");
        assert_eq!(parse_log_age("stat: cannot stat"), None);
    }

    /// Relative dirs keep the historical `$HOME` anchor byte-for-byte; an
    /// absolute dir is single-quoted and used verbatim.
    #[test]
    fn remote_path_anchors_relative_dirs_and_passes_absolute_through() {
        assert_eq!(remote_path(".orx/runs/r1"), "\"$HOME/.orx/runs/r1\"");
        assert_eq!(
            remote_path("/projectnb/herbdl/workspaces/herb/faridkar/.orx/runs/r1"),
            "'/projectnb/herbdl/workspaces/herb/faridkar/.orx/runs/r1'"
        );
    }

    /// The Duo-lapse signature, and the false positive it must not catch: a
    /// remote `Permission denied` from the command itself is exit 1, and never
    /// mentions keyboard-interactive.
    #[test]
    fn second_factor_failure_is_distinguished_from_a_remote_permission_error() {
        assert!(is_second_factor_failure(
            "ssh scc1 failed (exit 255): faridkar@scc1.bu.edu: Permission denied \
             (publickey,keyboard-interactive)."
        ));
        assert!(!is_second_factor_failure(
            "ssh scc1 failed (exit 1): mkdir: cannot create directory: Permission denied"
        ));
        assert!(!is_second_factor_failure(
            "ssh scc1 failed (exit 255): Connection timed out"
        ));
    }

    /// A target that needs no second factor must never touch the filesystem or
    /// fork `ssh -O check` — the gate is free for every existing backend.
    #[tokio::test]
    async fn require_master_is_free_for_targets_without_a_second_factor() {
        let plain = SshTarget::alias("definitely-not-a-real-host-orx-test");
        assert!(require_master(&plain).await.is_ok());
    }

    /// A guarded target with no live master fails fast with the typed,
    /// downcastable error rather than a raw ssh string.
    #[cfg(unix)]
    #[tokio::test]
    async fn require_master_rejects_a_guarded_target_without_a_master() {
        let guarded = SshTarget::alias("definitely-not-a-real-host-orx-test")
            .with_second_factor(SecondFactor::Required);
        let err = require_master(&guarded).await.unwrap_err();
        assert!(
            err.downcast_ref::<MasterRequired>().is_some(),
            "expected MasterRequired, got: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn control_path_fits_macos_unix_socket_limit() {
        let option = ssh_opts(
            &SshTarget::host_port("root@ssh3.vast.ai".into(), 22, HostKeyPolicy::Ephemeral),
            true,
        )
        .into_iter()
        .find(|o| o.starts_with("ControlPath="))
        .unwrap();
        let path = option.strip_prefix("ControlPath=").unwrap();

        assert!(path.starts_with("/tmp/orx-ssh-"));
        assert!(path.len() + 17 < 104, "{path}");
    }

    #[cfg(unix)]
    #[test]
    fn interactive_and_batch_modes_share_the_control_path() {
        let target = SshTarget::alias("cluster");
        let option = |batch| {
            ssh_opts(&target, batch)
                .into_iter()
                .find(|arg| arg.starts_with("ControlPath="))
                .unwrap()
        };

        assert_eq!(option(true), option(false));
    }

    #[test]
    fn batch_mode_follows_the_mode_flag() {
        let target = SshTarget::alias("cluster");
        assert!(ssh_opts(&target, true).contains(&"BatchMode=yes".to_string()));
        assert!(ssh_opts(&target, false).contains(&"BatchMode=no".to_string()));
    }
}
