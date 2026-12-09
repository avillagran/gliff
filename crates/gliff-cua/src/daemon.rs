//! The host-owned driver daemon, the MCP bridge, and the kill switch.
//!
//! One [`CuaManager`] per server process owns a private `cua-driver serve
//! --embedded` daemon and bridges each `--cua-mcp` session to its own
//! `cua-driver mcp --embedded` proxy. [`CuaManager::stop`] (or disabling CUA)
//! cuts every bridge at once.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{watch, Mutex};
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::config::{create_private_dir, CuaConfig, CuaPaths, PermissionMode};
use crate::download::{install_driver, resolve_driver_binary};
use crate::protocol::{
    CuaCommand, CuaErrorResponse, CuaInstallResult, CuaStatus, CuaStopResult, EXIT_DISABLED,
    EXIT_ERROR, EXIT_NOT_INSTALLED, EXIT_OK, EXIT_STOPPED,
};

const READY_TIMEOUT: Duration = Duration::from_secs(10);
const READY_POLL: Duration = Duration::from_millis(50);
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const VERSION_TIMEOUT: Duration = Duration::from_secs(3);
/// How long the proxy may keep answering after the client closed its input.
const DRAIN_GRACE: Duration = Duration::from_secs(2);
const DISCONNECT_WAIT: Duration = Duration::from_secs(2);
const STDERR_TAIL: usize = 20;

/// What the embedding server knows about its host.
#[derive(Debug, Clone)]
pub struct HostOptions {
    pub paths: CuaPaths,
    /// Bundle id the daemon reports, so macOS TCC grants follow the host app.
    /// The config file's `host_bundle_id` takes precedence.
    pub host_bundle_id: Option<String>,
    /// Extra environment for the daemon, such as the compositor session
    /// variables a server spawned by sshd does not inherit.
    pub extra_env: Vec<(String, String)>,
    /// Forces `enabled` regardless of the config file (a CLI flag).
    pub override_enabled: Option<bool>,
    /// Forces the permission mode regardless of the config file.
    pub override_mode: Option<PermissionMode>,
}

impl HostOptions {
    pub fn new(paths: CuaPaths) -> Self {
        Self {
            paths,
            host_bundle_id: None,
            extra_env: Vec::new(),
            override_enabled: None,
            override_mode: None,
        }
    }
}

/// Refusals with a stable code and exit status of their own.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CuaError {
    #[error(
        "computer use is disabled on this host; the host owner must enable it in the gliff \
         settings or in {}",
        config.display()
    )]
    Disabled { config: PathBuf },
    #[error("cua-driver is not installed on this host; install it with --cua-install")]
    NotInstalled,
    #[error("computer use was stopped by the host")]
    Stopped,
}

impl CuaError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Disabled { .. } => "disabled",
            Self::NotInstalled => "not_installed",
            Self::Stopped => "stopped",
        }
    }

    pub fn exit_code(&self) -> u32 {
        match self {
            Self::Disabled { .. } => EXIT_DISABLED,
            Self::NotInstalled => EXIT_NOT_INSTALLED,
            Self::Stopped => EXIT_STOPPED,
        }
    }
}

/// The exec exit status for a failed CUA operation.
pub fn exit_code_for(err: &anyhow::Error) -> u32 {
    err.downcast_ref::<CuaError>()
        .map_or(EXIT_ERROR, CuaError::exit_code)
}

/// The JSON a failed CUA command prints.
pub fn error_response(err: &anyhow::Error) -> CuaErrorResponse {
    CuaErrorResponse {
        ok: false,
        code: err
            .downcast_ref::<CuaError>()
            .map_or("error", CuaError::code)
            .to_owned(),
        error: format!("{err:#}"),
    }
}

struct Daemon {
    child: Child,
    mode: PermissionMode,
}

struct Inner {
    opts: HostOptions,
    daemon: Mutex<Option<Daemon>>,
    config_lock: StdMutex<()>,
    /// Bumped by [`CuaManager::stop`]; every bridge watches it.
    kill: watch::Sender<u64>,
    active: Arc<AtomicUsize>,
}

/// Shared CUA state for one server process. Cloning is cheap.
#[derive(Clone)]
pub struct CuaManager {
    inner: Arc<Inner>,
}

impl CuaManager {
    pub fn new(opts: HostOptions) -> Self {
        Self {
            inner: Arc::new(Inner {
                opts,
                daemon: Mutex::new(None),
                config_lock: StdMutex::new(()),
                kill: watch::channel(0).0,
                active: Arc::new(AtomicUsize::new(0)),
            }),
        }
    }

    pub fn options(&self) -> &HostOptions {
        &self.inner.opts
    }

    pub fn paths(&self) -> &CuaPaths {
        &self.inner.opts.paths
    }

    /// The effective configuration: the config file as it is now, with the
    /// host's overrides applied. Re-read on every call, so a toggle in the
    /// tray or the file takes effect without restarting the server.
    pub fn config(&self) -> Result<CuaConfig> {
        CuaConfig::load(&self.paths().config_file).map(|cfg| self.apply_overrides(cfg))
    }

    /// Number of MCP sessions currently bridged.
    pub fn active_clients(&self) -> usize {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Persist the opt-in. Disabling also stops the daemon and every session.
    pub async fn set_enabled(&self, enabled: bool) -> Result<CuaConfig> {
        self.update_config(|cfg| cfg.enabled = enabled)?;
        if !enabled {
            self.stop().await;
        }
        self.config()
    }

    /// Persist the permission mode. The driver fixes the mode for a daemon's
    /// lifetime, so a running daemon is restarted and its sessions are cut.
    pub async fn set_permission_mode(&self, mode: PermissionMode) -> Result<CuaConfig> {
        self.update_config(|cfg| cfg.permission_mode = mode)?;
        let cfg = self.config()?;
        let stale = {
            let mut daemon = self.inner.daemon.lock().await;
            daemon
                .as_mut()
                .is_some_and(|d| d.mode != cfg.permission_mode && is_alive(&mut d.child))
        };
        if stale {
            self.stop().await;
            if cfg.enabled {
                self.ensure_daemon_running().await?;
            }
        }
        Ok(cfg)
    }

    pub async fn status(&self) -> CuaStatus {
        let mut notes = Vec::new();
        let cfg = self.config().unwrap_or_else(|e| {
            notes.push(format!("{e:#}"));
            self.apply_overrides(CuaConfig::default())
        });
        let paths = self.paths();
        if let Some(bin) = cfg.driver_bin.as_deref().filter(|p| !p.is_file()) {
            notes.push(format!(
                "configured driver_bin {} does not exist",
                bin.display()
            ));
        }
        let driver = resolve_driver_binary(&cfg, paths);
        let driver_version = match &driver {
            Some(path) => driver_version(path).await,
            None => None,
        };
        if !cfg.enabled {
            notes.push(
                CuaError::Disabled {
                    config: paths.config_file.clone(),
                }
                .to_string(),
            );
        }
        if driver.is_none() {
            notes.push(CuaError::NotInstalled.to_string());
        }
        if cfg.permission_mode == PermissionMode::Unrestricted {
            notes.push("unrestricted mode: cua-driver approvals are bypassed".into());
        }
        if cfg!(target_os = "macos") && cfg.enabled {
            notes
                .push("macOS asks for Accessibility and Screen Recording for the gliff app".into());
        }
        CuaStatus {
            enabled: cfg.enabled,
            installed: driver.is_some(),
            driver_path: driver.map(|p| p.display().to_string()),
            driver_version,
            running: endpoint_ready(&paths.socket_path).await,
            permission_mode: cfg.permission_mode,
            active_clients: self.active_clients(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            socket_path: paths.socket_path.display().to_string(),
            notes,
        }
    }

    /// Download and install the driver (see [`install_driver`]). This does not
    /// check the opt-in, so the host's own UI can install before enabling.
    pub async fn install(&self, version: Option<&str>) -> Result<CuaInstallResult> {
        let paths = self.paths().clone();
        let version = version.map(str::to_owned);
        tokio::task::spawn_blocking(move || {
            install_driver(&paths, version.as_deref(), |msg| {
                tracing::info!("cua: {msg}")
            })
        })
        .await
        .context("install task panicked")?
    }

    /// Start the private daemon unless a healthy one is already listening,
    /// and return the driver executable.
    pub async fn ensure_daemon_running(&self) -> Result<PathBuf> {
        let cfg = self.config()?;
        self.check_enabled(&cfg)?;
        let paths = self.paths();
        let driver = resolve_driver_binary(&cfg, paths).ok_or(CuaError::NotInstalled)?;
        let socket = &paths.socket_path;

        let mut daemon = self.inner.daemon.lock().await;
        if let Some(d) = daemon.as_mut() {
            if is_alive(&mut d.child)
                && d.mode == cfg.permission_mode
                && endpoint_ready(socket).await
            {
                return Ok(driver);
            }
            let _ = d.child.kill().await;
            *daemon = None;
        } else if endpoint_ready(socket).await {
            // Another gliff process in this session owns a daemon on our socket.
            tracing::debug!("cua: reusing the daemon on {}", socket.display());
            return Ok(driver);
        }

        #[cfg(unix)]
        {
            remove_stale_socket(socket);
            if let Some(dir) = socket.parent() {
                create_private_dir(dir)?;
            }
        }
        #[cfg(not(unix))]
        let _ = create_private_dir;

        let mode = cfg.permission_mode;
        let mut cmd = Command::new(&driver);
        cmd.args(["serve", "--embedded", "--socket"])
            .arg(socket)
            .args(["--permission-mode", mode.as_str()]);
        if mode == PermissionMode::Unrestricted {
            cmd.arg("--dangerously-bypass-approvals");
        }
        cmd.env("CUA_DRIVER_EMBEDDED", "1");
        if let Some(id) = &cfg.host_bundle_id {
            cmd.env("CUA_DRIVER_HOST_BUNDLE_ID", id);
        }
        cmd.envs(self.inner.opts.extra_env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        hide_windows_console(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting {} serve", driver.display()))?;
        let tail = Arc::new(StdMutex::new(VecDeque::new()));
        let stderr = log_stderr(&mut child, "serve", Some(tail.clone()));

        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait()? {
                if let Some(task) = stderr {
                    let _ = timeout(Duration::from_millis(500), task).await;
                }
                let tail = tail
                    .lock()
                    .map(|t| Vec::from(t.clone()))
                    .unwrap_or_default();
                let detail = if tail.is_empty() {
                    String::new()
                } else {
                    format!(": {}", tail.join(" | "))
                };
                bail!("cua-driver serve exited ({status}) before it was ready{detail}");
            }
            if endpoint_ready(socket).await {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill().await;
                bail!(
                    "cua-driver serve did not open {} within {}s",
                    socket.display(),
                    READY_TIMEOUT.as_secs()
                );
            }
            sleep(READY_POLL).await;
        }
        tracing::info!("cua: daemon ready on {} ({mode} mode)", socket.display());
        *daemon = Some(Daemon { child, mode });
        Ok(driver)
    }

    /// Bridge one MCP session: `reader` feeds a `cua-driver mcp` proxy's
    /// stdin and its stdout goes to `writer`. Returns when either side
    /// closes, or with [`CuaError::Stopped`] when the host pulls the kill
    /// switch.
    pub async fn run_mcp_bridge<R, W>(&self, mut reader: R, mut writer: W) -> Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut kill = self.inner.kill.subscribe();
        kill.borrow_and_update();
        let driver = self.ensure_daemon_running().await?;
        let _client = ClientGuard::new(self.inner.active.clone());

        let mut mcp_cmd = Command::new(&driver);
        mcp_cmd
            .args(["mcp", "--embedded", "--socket"])
            .arg(&self.paths().socket_path)
            .env("CUA_DRIVER_EMBEDDED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        hide_windows_console(&mut mcp_cmd);
        let mut child = mcp_cmd
            .spawn()
            .with_context(|| format!("starting {} mcp", driver.display()))?;
        log_stderr(&mut child, "mcp", None);
        let stdin = child.stdin.take().context("mcp proxy stdin")?;
        let mut stdout = child.stdout.take().context("mcp proxy stdout")?;

        let outcome = {
            let to_proxy = async {
                let mut stdin = stdin;
                let copied = tokio::io::copy(&mut reader, &mut stdin).await;
                let _ = stdin.shutdown().await;
                copied
            };
            let from_proxy = async {
                let copied = tokio::io::copy(&mut stdout, &mut writer).await;
                let _ = writer.flush().await;
                copied
            };
            tokio::pin!(to_proxy, from_proxy);
            let mut drain_until: Option<Instant> = None;
            loop {
                tokio::select! {
                    copied = &mut to_proxy, if drain_until.is_none() => match copied {
                        Ok(_) => drain_until = Some(Instant::now() + DRAIN_GRACE),
                        Err(e) => break Err(anyhow::Error::new(e).context("reading the MCP client")),
                    },
                    copied = &mut from_proxy => {
                        break copied.map(drop).context("writing to the MCP client");
                    }
                    _ = kill.changed() => break Err(CuaError::Stopped.into()),
                    _ = sleep_until(drain_until.unwrap_or_else(Instant::now)),
                        if drain_until.is_some() => break Ok(()),
                }
            }
        };
        let _ = child.kill().await;
        let _ = writer.flush().await;
        outcome
    }

    /// The kill switch: cut every MCP session and stop the daemon.
    pub async fn stop(&self) -> CuaStopResult {
        let disconnected_clients = self.active_clients();
        self.inner
            .kill
            .send_modify(|gen| *gen = gen.wrapping_add(1));
        let stopped_daemon = match self.inner.daemon.lock().await.take() {
            Some(mut d) => {
                let alive = is_alive(&mut d.child);
                let _ = d.child.kill().await;
                alive
            }
            None => request_remote_shutdown(&self.paths().socket_path).await,
        };
        let deadline = Instant::now() + DISCONNECT_WAIT;
        // Wait for the endpoint to go quiet, so a restart cannot mistake the
        // dying daemon for a live one.
        while stopped_daemon
            && Instant::now() < deadline
            && endpoint_ready(&self.paths().socket_path).await
        {
            sleep(Duration::from_millis(10)).await;
        }
        #[cfg(unix)]
        if !endpoint_ready(&self.paths().socket_path).await {
            remove_stale_socket(&self.paths().socket_path);
        }
        while self.active_clients() > 0 && Instant::now() < deadline {
            sleep(Duration::from_millis(10)).await;
        }
        if stopped_daemon || disconnected_clients > 0 {
            tracing::info!("cua: stopped ({disconnected_clients} session(s) cut)");
        }
        CuaStopResult {
            ok: true,
            stopped_daemon,
            disconnected_clients,
        }
    }

    /// Serve one exec request. JSON commands write one line to `writer` (a
    /// [`CuaErrorResponse`] on failure) and return the exit status. `Mcp`
    /// streams the session; if it cannot start or is stopped, the error is
    /// returned for the host to print on stderr, exiting with
    /// [`exit_code_for`]. Remote installs require the opt-in.
    pub async fn handle_exec_command<R, W>(
        &self,
        cmd: CuaCommand,
        reader: R,
        mut writer: W,
    ) -> Result<u32>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let response = match cmd {
            CuaCommand::Mcp => return self.run_mcp_bridge(reader, writer).await.map(|()| EXIT_OK),
            CuaCommand::Status => Ok(json_line(&self.status().await)),
            CuaCommand::Stop => Ok(json_line(&self.stop().await)),
            CuaCommand::Install { version } => self.remote_install(version.as_deref()).await,
        };
        let (line, code) = match response {
            Ok(line) => (line, EXIT_OK),
            Err(e) => (json_line(&error_response(&e)), exit_code_for(&e)),
        };
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;
        Ok(code)
    }

    async fn remote_install(&self, version: Option<&str>) -> Result<String> {
        self.check_enabled(&self.config()?)?;
        Ok(json_line(&self.install(version).await?))
    }

    fn check_enabled(&self, cfg: &CuaConfig) -> Result<()> {
        if cfg.enabled {
            Ok(())
        } else {
            Err(CuaError::Disabled {
                config: self.paths().config_file.clone(),
            }
            .into())
        }
    }

    fn apply_overrides(&self, mut cfg: CuaConfig) -> CuaConfig {
        let opts = &self.inner.opts;
        if let Some(enabled) = opts.override_enabled {
            cfg.enabled = enabled;
        }
        if let Some(mode) = opts.override_mode {
            cfg.permission_mode = mode;
        }
        if cfg.host_bundle_id.is_none() {
            cfg.host_bundle_id = opts.host_bundle_id.clone();
        }
        cfg
    }

    fn update_config(&self, change: impl FnOnce(&mut CuaConfig)) -> Result<()> {
        let _guard = self
            .inner
            .config_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = &self.paths().config_file;
        let mut cfg = CuaConfig::load(path)?;
        change(&mut cfg);
        cfg.save(path)
    }
}

/// Counts a bridged session for as long as it lives.
struct ClientGuard(Arc<AtomicUsize>);

impl ClientGuard {
    fn new(count: Arc<AtomicUsize>) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn json_line<T: Serialize>(value: &T) -> String {
    let mut line = serde_json::to_string(value).expect("CUA responses always serialize");
    line.push('\n');
    line
}

fn is_alive(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

/// Forward a child's stderr to the log, keeping the last lines in `tail`.
fn log_stderr(
    child: &mut Child,
    role: &'static str,
    tail: Option<Arc<StdMutex<VecDeque<String>>>>,
) -> Option<tokio::task::JoinHandle<()>> {
    let stderr = child.stderr.take()?;
    Some(tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            tracing::debug!("cua-driver {role}: {line}");
            if let Some(tail) = &tail {
                if let Ok(mut tail) = tail.lock() {
                    if tail.len() == STDERR_TAIL {
                        tail.pop_front();
                    }
                    tail.push_back(line);
                }
            }
        }
    }))
}

async fn driver_version(driver: &Path) -> Option<String> {
    let mut cmd = Command::new(driver);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    hide_windows_console(&mut cmd);
    let output = cmd.output();
    let output = timeout(VERSION_TIMEOUT, output).await.ok()?.ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let version = line
        .strip_prefix("cua-driver")
        .map_or(line, str::trim_start);
    Some(version.to_owned()).filter(|v| !v.is_empty())
}

/// Whether the daemon endpoint accepts connections.
async fn endpoint_ready(path: &Path) -> bool {
    timeout(PROBE_TIMEOUT, probe(path)).await.unwrap_or(false)
}

#[cfg(unix)]
async fn probe(path: &Path) -> bool {
    tokio::net::UnixStream::connect(path).await.is_ok()
}

#[cfg(windows)]
async fn probe(path: &Path) -> bool {
    const ERROR_PIPE_BUSY: i32 = 231;
    match tokio::net::windows::named_pipe::ClientOptions::new().open(path) {
        Ok(_) => true,
        Err(e) => e.raw_os_error() == Some(ERROR_PIPE_BUSY),
    }
}

#[cfg(not(any(unix, windows)))]
async fn probe(_: &Path) -> bool {
    false
}

/// Ask a daemon started by another gliff process (such as a separate SSH
/// `gliff-server --cua-mcp` invocation on Linux) to shut down over the private
/// daemon socket using cua-driver's line-delimited JSON protocol.
async fn request_remote_shutdown(path: &Path) -> bool {
    timeout(PROBE_TIMEOUT, send_shutdown(path))
        .await
        .unwrap_or(false)
}

#[cfg(unix)]
async fn send_shutdown(path: &Path) -> bool {
    let Ok(mut stream) = tokio::net::UnixStream::connect(path).await else {
        return false;
    };
    if stream
        .write_all(b"{\"method\":\"shutdown\"}\n")
        .await
        .is_err()
    {
        return false;
    }
    let _ = stream.flush().await;
    let mut reply = String::new();
    let _ = BufReader::new(stream).read_line(&mut reply).await;
    true
}

#[cfg(windows)]
async fn send_shutdown(path: &Path) -> bool {
    let Ok(mut pipe) = tokio::net::windows::named_pipe::ClientOptions::new().open(path) else {
        return false;
    };
    if pipe
        .write_all(b"{\"method\":\"shutdown\"}\n")
        .await
        .is_err()
    {
        return false;
    }
    let _ = pipe.flush().await;
    let mut reply = String::new();
    let _ = BufReader::new(pipe).read_line(&mut reply).await;
    true
}

#[cfg(not(any(unix, windows)))]
async fn send_shutdown(_: &Path) -> bool {
    false
}

/// Prevent Windows from flashing a visible console window when spawning
/// `cua-driver.exe` from the `GliffWin` background service.
#[cfg(windows)]
fn hide_windows_console(cmd: &mut Command) {
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_windows_console(_cmd: &mut Command) {}

/// Remove a leftover socket file nobody listens on. Only sockets are removed.
#[cfg(unix)]
fn remove_stale_socket(path: &Path) {
    use std::os::unix::fs::FileTypeExt;
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manager(dir: &Path, cfg: Option<CuaConfig>) -> CuaManager {
        let paths = CuaPaths {
            config_file: dir.join("cua.json"),
            managed_bin: dir.join("bin/no-such-driver"),
            socket_path: dir.join("cua.sock"),
        };
        if let Some(cfg) = cfg {
            cfg.save(&paths.config_file).unwrap();
        }
        CuaManager::new(HostOptions::new(paths))
    }

    async fn exec(mgr: &CuaManager, cmd: CuaCommand) -> (Result<u32>, String) {
        let mut out = Vec::new();
        let code = mgr
            .handle_exec_command(cmd, tokio::io::empty(), &mut out)
            .await;
        (code, String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn disabled_refuses_mcp_and_install() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(
            dir.path(),
            Some(CuaConfig {
                enabled: false,
                ..CuaConfig::default()
            }),
        );

        let (code, out) = exec(&mgr, CuaCommand::Mcp).await;
        let err = code.unwrap_err();
        assert!(matches!(
            err.downcast_ref::<CuaError>(),
            Some(CuaError::Disabled { .. })
        ));
        assert_eq!(exit_code_for(&err), EXIT_DISABLED);
        assert!(out.is_empty());
        assert_eq!(mgr.active_clients(), 0);
        assert!(mgr.ensure_daemon_running().await.is_err());

        let (code, out) = exec(&mgr, CuaCommand::Install { version: None }).await;
        assert_eq!(code.unwrap(), EXIT_DISABLED);
        let resp: CuaErrorResponse = serde_json::from_str(&out).unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.code, "disabled");
        assert!(!dir.path().join("bin").exists());
    }

    #[tokio::test]
    async fn status_and_stop_work_while_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(
            dir.path(),
            Some(CuaConfig {
                enabled: false,
                ..CuaConfig::default()
            }),
        );

        let (code, out) = exec(&mgr, CuaCommand::Status).await;
        assert_eq!(code.unwrap(), EXIT_OK);
        assert!(out.ends_with('\n') && out.trim_end().lines().count() == 1);
        let status: CuaStatus = serde_json::from_str(&out).unwrap();
        assert!(!status.enabled);
        assert!(!status.running);
        assert_eq!(status.permission_mode, PermissionMode::Standard);
        assert_eq!(status.os, std::env::consts::OS);
        assert!(status.notes.iter().any(|n| n.contains("disabled")));

        let (code, out) = exec(&mgr, CuaCommand::Stop).await;
        assert_eq!(code.unwrap(), EXIT_OK);
        let stop: CuaStopResult = serde_json::from_str(&out).unwrap();
        assert_eq!(
            stop,
            CuaStopResult {
                ok: true,
                stopped_daemon: false,
                disconnected_clients: 0
            }
        );
    }

    #[tokio::test]
    async fn config_is_live_and_overridable() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(dir.path(), None);
        assert!(mgr.config().unwrap().enabled);

        // An edit made behind the manager's back is seen on the next call.
        let disabled = CuaConfig {
            enabled: false,
            ..CuaConfig::default()
        };
        disabled.save(&mgr.paths().config_file).unwrap();
        assert!(!mgr.config().unwrap().enabled);

        let cfg = mgr.set_enabled(true).await.unwrap();
        assert!(cfg.enabled);
        assert!(CuaConfig::load(&mgr.paths().config_file).unwrap().enabled);

        let cfg = mgr.set_enabled(false).await.unwrap();
        assert!(!cfg.enabled);
        assert!(!CuaConfig::load(&mgr.paths().config_file).unwrap().enabled);

        let cfg = mgr
            .set_permission_mode(PermissionMode::Unrestricted)
            .await
            .unwrap();
        assert_eq!(cfg.permission_mode, PermissionMode::Unrestricted);

        let mut opts = mgr.options().clone();
        opts.override_enabled = Some(true);
        opts.override_mode = Some(PermissionMode::Standard);
        opts.host_bundle_id = Some("com.omacom.gliff".into());
        let forced = CuaManager::new(opts).config().unwrap();
        assert!(forced.enabled);
        assert_eq!(forced.permission_mode, PermissionMode::Standard);
        assert_eq!(forced.host_bundle_id.as_deref(), Some("com.omacom.gliff"));
    }

    #[test]
    fn error_codes() {
        let err = anyhow::Error::from(CuaError::NotInstalled).context("starting");
        assert_eq!(exit_code_for(&err), EXIT_NOT_INSTALLED);
        assert_eq!(error_response(&err).code, "not_installed");
        let err = anyhow::anyhow!("boom");
        assert_eq!(exit_code_for(&err), EXIT_ERROR);
        assert_eq!(error_response(&err).code, "error");
        assert_eq!(exit_code_for(&CuaError::Stopped.into()), EXIT_STOPPED);
    }

    /// Process-level tests with a shell script standing in for cua-driver.
    #[cfg(unix)]
    mod process {
        use super::*;
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncBufReadExt;
        use tokio::net::UnixListener;

        /// Serialises the tests that spawn processes, so no concurrent fork
        /// can hold a script open for writing while another test runs it.
        static SPAWN_LOCK: Mutex<()> = Mutex::const_new(());

        const FAKE_DRIVER: &str = r#"#!/bin/sh
case "$1" in
    --version) echo "cua-driver 9.9.9-test" ;;
    serve)
        if [ -n "$FAKE_SERVE_FAIL" ]; then
            echo "boom: no compositor" >&2
            exit 7
        fi
        echo "$*" > "$0.args"
        env > "$0.env"
        echo $$ > "$0.pid.tmp" && mv "$0.pid.tmp" "$0.pid"
        exec sleep 30
        ;;
    mcp) exec cat ;;
esac
"#;

        struct Fixture {
            _dir: tempfile::TempDir,
            mgr: CuaManager,
            script: PathBuf,
            daemon: tokio::task::JoinHandle<()>,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                self.daemon.abort();
            }
        }

        fn fixture(mode: PermissionMode, extra_env: Vec<(String, String)>) -> Fixture {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("cua-driver");
            std::fs::write(&script, FAKE_DRIVER).unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

            let mgr = manager(
                dir.path(),
                Some(CuaConfig {
                    enabled: true,
                    permission_mode: mode,
                    driver_bin: Some(script.clone()),
                    host_bundle_id: Some("com.omacom.gliff".into()),
                }),
            );
            let mut opts = mgr.options().clone();
            opts.extra_env = extra_env;
            let mgr = CuaManager::new(opts);
            let daemon = tokio::spawn(fake_socket(script.clone(), mgr.paths().socket_path.clone()));
            Fixture {
                _dir: dir,
                mgr,
                script,
                daemon,
            }
        }

        /// The script cannot listen on a socket itself, so this does it on
        /// behalf of each fake `serve` process for as long as it lives.
        async fn fake_socket(script: PathBuf, socket: PathBuf) {
            let pid_file = script.with_extension("pid");
            loop {
                let Ok(pid) = std::fs::read_to_string(&pid_file) else {
                    sleep(Duration::from_millis(10)).await;
                    continue;
                };
                std::fs::remove_file(&pid_file).unwrap();
                let pid = pid.trim().to_owned();
                let listener = UnixListener::bind(&socket).unwrap();
                let alive = || {
                    std::process::Command::new("kill")
                        .args(["-0", &pid])
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success())
                };
                while alive() {
                    let _ = timeout(Duration::from_millis(20), listener.accept()).await;
                }
                drop(listener);
                let _ = std::fs::remove_file(&socket);
            }
        }

        fn serve_args(script: &Path) -> String {
            std::fs::read_to_string(script.with_extension("args")).unwrap()
        }

        #[tokio::test]
        async fn bridge_echoes_and_kill_switch_cuts_it() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(
                PermissionMode::Standard,
                vec![("WAYLAND_DISPLAY".into(), "wayland-test".into())],
            );
            let (client, server) = tokio::io::duplex(4096);
            let (server_r, server_w) = tokio::io::split(server);
            let mgr = fx.mgr.clone();
            let bridge = tokio::spawn(async move {
                mgr.handle_exec_command(CuaCommand::Mcp, server_r, server_w)
                    .await
            });

            let (client_r, mut client_w) = tokio::io::split(client);
            let mut client_r = tokio::io::BufReader::new(client_r);
            let request = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}\n";
            client_w.write_all(request.as_bytes()).await.unwrap();
            let mut echoed = String::new();
            timeout(Duration::from_secs(10), client_r.read_line(&mut echoed))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(echoed, request);

            let args = serve_args(&fx.script);
            let socket = fx.mgr.paths().socket_path.display().to_string();
            assert_eq!(
                args.trim(),
                format!("serve --embedded --socket {socket} --permission-mode standard")
            );
            let env = std::fs::read_to_string(fx.script.with_extension("env")).unwrap();
            assert!(env.lines().any(|l| l == "CUA_DRIVER_EMBEDDED=1"));
            assert!(env
                .lines()
                .any(|l| l == "CUA_DRIVER_HOST_BUNDLE_ID=com.omacom.gliff"));
            assert!(env.lines().any(|l| l == "WAYLAND_DISPLAY=wayland-test"));

            let status = fx.mgr.status().await;
            assert!(status.enabled && status.installed && status.running);
            assert_eq!(status.active_clients, 1);
            assert_eq!(status.driver_version.as_deref(), Some("9.9.9-test"));

            let stop = fx.mgr.stop().await;
            assert_eq!(
                stop,
                CuaStopResult {
                    ok: true,
                    stopped_daemon: true,
                    disconnected_clients: 1
                }
            );
            let err = timeout(Duration::from_secs(5), bridge)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_STOPPED);
            assert_eq!(fx.mgr.active_clients(), 0);
            let mut rest = String::new();
            assert_eq!(client_r.read_line(&mut rest).await.unwrap(), 0);
        }

        #[tokio::test]
        async fn client_eof_ends_bridge_cleanly() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            let mut out = Vec::new();
            let code = timeout(
                Duration::from_secs(10),
                fx.mgr
                    .handle_exec_command(CuaCommand::Mcp, &b"line one\nline two\n"[..], &mut out),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(code, EXIT_OK);
            assert_eq!(out, b"line one\nline two\n");
            assert_eq!(fx.mgr.active_clients(), 0);

            // The daemon outlives the session and is reused by the next one.
            let first = serve_args(&fx.script);
            std::fs::remove_file(fx.script.with_extension("args")).unwrap();
            fx.mgr.ensure_daemon_running().await.unwrap();
            assert!(!fx.script.with_extension("args").exists());
            assert!(first.contains("serve --embedded"));
            fx.mgr.stop().await;
        }

        #[tokio::test]
        async fn mode_change_restarts_with_bypass_flag() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            fx.mgr.ensure_daemon_running().await.unwrap();
            assert!(!serve_args(&fx.script).contains("bypass"));

            fx.mgr
                .set_permission_mode(PermissionMode::Unrestricted)
                .await
                .unwrap();
            assert!(serve_args(&fx.script)
                .contains("--permission-mode unrestricted --dangerously-bypass-approvals"));

            // Disabling is the kill switch too.
            fx.mgr.set_enabled(false).await.unwrap();
            assert!(fx.mgr.ensure_daemon_running().await.is_err());
            let deadline = Instant::now() + Duration::from_secs(5);
            while endpoint_ready(&fx.mgr.paths().socket_path).await {
                assert!(Instant::now() < deadline, "daemon still listening");
                sleep(Duration::from_millis(20)).await;
            }
        }

        #[tokio::test]
        async fn serve_failure_reports_stderr() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(
                PermissionMode::Standard,
                vec![("FAKE_SERVE_FAIL".into(), "1".into())],
            );
            let err = fx.mgr.ensure_daemon_running().await.unwrap_err();
            let msg = format!("{err:#}");
            assert!(msg.contains("boom: no compositor"), "{msg}");
            assert!(msg.contains("exited"), "{msg}");
        }
    }
}
