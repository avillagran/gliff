//! The host-owned driver daemon, the MCP bridge, and the kill switch.
//!
//! One [`CuaManager`] per server process owns a private `cua-driver serve
//! --embedded` daemon on an endpoint of its own (`p-<pid>.sock` in a private
//! directory on Unix, an unguessable `\\.\pipe\gliff-cua-<pid>-<nonce>` on
//! Windows) and bridges each `--cua-mcp` session to its own `cua-driver mcp
//! --embedded` proxy. It never adopts a daemon it did not start.
//! [`CuaManager::stop`] (or disabling CUA) cuts every bridge at once.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{watch, Mutex};
use tokio::time::{sleep, sleep_until, timeout, Instant};

use crate::config::{ensure_private_dir, CuaConfig, CuaPaths, PermissionMode};
use crate::download::{install_driver, resolve_driver_binary_with_trust};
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
/// How long a proxy that closed its stdout gets to report its exit status.
const PROXY_EXIT_WAIT: Duration = Duration::from_secs(1);
const STDERR_TAIL: usize = 20;
/// The line-delimited JSON request that asks a cua-driver daemon to exit.
const SHUTDOWN_REQUEST: &[u8] = b"{\"method\":\"shutdown\"}\n";

/// What the embedding server knows about its host.
///
/// Build it with [`HostOptions::new`] and change the fields you need; new
/// fields get defaults there, so struct-update construction keeps working.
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
    /// The server runs with more privileges than the users who can write to
    /// its config or `PATH` (the gliff-win service runs as SYSTEM): the
    /// driver is only taken from the managed install or from next to the
    /// server's executable (see [`resolve_driver_binary_with_trust`]).
    /// Default `false`.
    pub privileged_host: bool,
    /// Several server processes run CUA side by side, one per ssh connection
    /// (`gliff-server` on Linux). Each still owns only its own daemon, so one
    /// session ending never touches another; [`CuaManager::stop`] also asks
    /// every peer daemon in [`CuaPaths::endpoint_dir`] to shut down, and
    /// [`CuaManager::status`] counts them. Default `false`.
    pub per_process_endpoint: bool,
    /// Stop the daemon as soon as the last MCP session ends, so no idle
    /// daemon keeps the host's screen and input grants. Default `true`.
    pub stop_when_idle: bool,
}

impl HostOptions {
    pub fn new(paths: CuaPaths) -> Self {
        Self {
            paths,
            host_bundle_id: None,
            extra_env: Vec::new(),
            override_enabled: None,
            override_mode: None,
            privileged_host: false,
            per_process_endpoint: false,
            stop_when_idle: true,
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
    /// The daemon's stdin, held open for its lifetime: with
    /// `CUA_DRIVER_PARENT_LIVENESS_STDIN` the driver exits when it closes,
    /// so the daemon never outlives this process, however it ends.
    _liveness_stdin: Option<ChildStdin>,
}

type Tail = Arc<StdMutex<VecDeque<String>>>;

struct Inner {
    opts: HostOptions,
    /// This process's own daemon endpoint.
    endpoint: PathBuf,
    daemon: Mutex<Option<Daemon>>,
    config_lock: StdMutex<()>,
    /// Serialises installs, so two never replace the driver at once.
    install_lock: Mutex<()>,
    /// Bumped by [`CuaManager::stop`]; every bridge and startup watches it.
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
        let endpoint = own_endpoint(&opts.paths);
        Self {
            inner: Arc::new(Inner {
                opts,
                endpoint,
                daemon: Mutex::new(None),
                config_lock: StdMutex::new(()),
                install_lock: Mutex::new(()),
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

    /// The endpoint this process's daemon listens on: `p-<pid>.sock` in
    /// [`CuaPaths::endpoint_dir`] on Unix, a pipe name with the pid and a
    /// random nonce on Windows.
    pub fn endpoint(&self) -> &Path {
        &self.inner.endpoint
    }

    /// The effective configuration: the config file as it is now, with the
    /// host's overrides applied. Re-read on every call, so a toggle in the
    /// tray or the file takes effect without restarting the server.
    pub fn config(&self) -> Result<CuaConfig> {
        CuaConfig::load(&self.paths().config_file).map(|cfg| self.apply_overrides(cfg))
    }

    /// Number of MCP sessions currently bridged (or starting) in this process.
    pub fn active_clients(&self) -> usize {
        self.inner.active.load(Ordering::SeqCst)
    }

    /// Persist the host setting. Disabling first stops the daemon and every
    /// session, whatever the config file holds, and replaces a config file
    /// that cannot be read with a disabled default one.
    pub async fn set_enabled(&self, enabled: bool) -> Result<CuaConfig> {
        if enabled {
            self.update_config(|cfg| cfg.enabled = true)?;
            return self.config();
        }
        self.stop().await;
        {
            let _guard = self
                .inner
                .config_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let path = &self.paths().config_file;
            let cfg = match CuaConfig::load(path) {
                Ok(cfg) => CuaConfig {
                    enabled: false,
                    ..cfg
                },
                Err(e) => {
                    tracing::warn!("cua: replacing an unreadable config while disabling: {e:#}");
                    CuaConfig {
                        enabled: false,
                        ..CuaConfig::default()
                    }
                }
            };
            cfg.save(path)?;
        }
        // A session that started between the stop and the save is cut too.
        if self.active_clients() > 0 || self.inner.daemon.lock().await.is_some() {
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
        let driver = self.resolve_driver(&cfg);
        if let Some(bin) = cfg.driver_bin.as_deref() {
            if self.inner.opts.privileged_host && bin.is_file() && driver.as_deref() != Some(bin) {
                notes.push(format!(
                    "configured driver_bin {} is ignored: this host only runs a driver from {} \
                     or next to its own executable",
                    bin.display(),
                    paths
                        .managed_bin
                        .parent()
                        .unwrap_or(&paths.managed_bin)
                        .display()
                ));
            }
        }
        // A disabled host runs nothing, not even `cua-driver --version`.
        let driver_version = match &driver {
            Some(path) if cfg.enabled => driver_version(path).await,
            _ => None,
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

        let own_running = endpoint_ready(self.endpoint()).await;
        let peers = self.live_peers().await;
        let legacy = self.legacy_endpoint();
        let legacy_running = match legacy {
            Some(path) => endpoint_ready(path).await,
            None => false,
        };
        if let Some(path) = legacy.filter(|_| legacy_running) {
            notes.push(format!(
                "a cua-driver daemon from an earlier gliff release listens on {}; stop it with \
                 --cua-stop",
                path.display()
            ));
        }
        let socket_path = if own_running {
            self.endpoint()
        } else {
            peers.first().map_or(self.endpoint(), PathBuf::as_path)
        };
        CuaStatus {
            enabled: cfg.enabled,
            installed: driver.is_some(),
            driver_path: driver.map(|p| p.display().to_string()),
            driver_version,
            running: own_running || !peers.is_empty() || legacy_running,
            permission_mode: cfg.permission_mode,
            // Each peer is one session in another server process.
            active_clients: self.active_clients() + peers.len(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            socket_path: socket_path.display().to_string(),
            notes,
        }
    }

    /// Download and install the driver (see [`install_driver`]). This does not
    /// check the host setting, so the host's own UI can install before enabling.
    /// Installs are serialised, and the daemon is stopped first so the
    /// driver being replaced is not running (Windows cannot replace a
    /// running executable).
    pub async fn install(&self, version: Option<&str>) -> Result<CuaInstallResult> {
        let _installing = self.inner.install_lock.lock().await;
        self.stop().await;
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

    /// Start this process's private daemon unless it is already running, and
    /// return the driver executable. [`CuaManager::stop`] aborts a startup.
    pub async fn ensure_daemon_running(&self) -> Result<PathBuf> {
        let mut kill = self.inner.kill.subscribe();
        kill.borrow_and_update();
        self.start_daemon(&mut kill).await
    }

    async fn start_daemon(&self, kill: &mut watch::Receiver<u64>) -> Result<PathBuf> {
        let cfg = self.config()?;
        self.check_enabled(&cfg)?;
        let driver = self.resolve_driver(&cfg).ok_or(CuaError::NotInstalled)?;
        let endpoint = self.endpoint();

        let mut daemon = self.inner.daemon.lock().await;
        if let Some(d) = daemon.as_mut() {
            if is_alive(&mut d.child)
                && d.mode == cfg.permission_mode
                && endpoint_ready(endpoint).await
            {
                return Ok(driver);
            }
            let _ = d.child.kill().await;
            *daemon = None;
            wait_quiet(endpoint, Instant::now() + DISCONNECT_WAIT).await;
        }
        prepare_endpoint(endpoint).await?;

        let mode = cfg.permission_mode;
        let mut cmd = Command::new(&driver);
        cmd.args(["serve", "--embedded", "--socket"])
            .arg(endpoint)
            .args(["--permission-mode", mode.as_str()]);
        if mode == PermissionMode::Unrestricted {
            cmd.arg("--dangerously-bypass-approvals");
        }
        cmd.env("CUA_DRIVER_EMBEDDED", "1")
            .env("CUA_DRIVER_PARENT_LIVENESS_STDIN", "1");
        no_telemetry(&mut cmd);
        if let Some(id) = &cfg.host_bundle_id {
            cmd.env("CUA_DRIVER_HOST_BUNDLE_ID", id);
        }
        cmd.envs(self.inner.opts.extra_env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        hide_windows_console(&mut cmd);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting {} serve", driver.display()))?;
        let liveness = child.stdin.take();
        let tail: Tail = Arc::default();
        let stderr = log_stderr(&mut child, "serve", Some(tail.clone()));

        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait()? {
                if let Some(task) = stderr {
                    let _ = timeout(Duration::from_millis(500), task).await;
                }
                bail!(
                    "cua-driver serve exited ({status}) before it was ready{}",
                    tail_detail(&tail)
                );
            }
            if endpoint_ready(endpoint).await {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill().await;
                bail!(
                    "cua-driver serve did not open {} within {}s",
                    endpoint.display(),
                    READY_TIMEOUT.as_secs()
                );
            }
            tokio::select! {
                _ = sleep(READY_POLL) => {}
                changed = kill.changed() => if changed.is_ok() {
                    let _ = child.kill().await;
                    return Err(CuaError::Stopped.into());
                },
            }
        }
        tracing::info!("cua: daemon ready on {} ({mode} mode)", endpoint.display());
        *daemon = Some(Daemon {
            child,
            mode,
            _liveness_stdin: liveness,
        });
        Ok(driver)
    }

    /// Bridge one MCP session: `reader` feeds a `cua-driver mcp` proxy's
    /// stdin and its stdout goes to `writer`. Returns when either side
    /// closes (with an error if the proxy failed), or with
    /// [`CuaError::Stopped`] when the host pulls the kill switch. With
    /// [`HostOptions::stop_when_idle`], the last session to end stops the
    /// daemon.
    pub async fn run_mcp_bridge<R, W>(&self, reader: R, writer: W) -> Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let mut kill = self.inner.kill.subscribe();
        kill.borrow_and_update();
        // Counted from the start, so an idle stop never races a session
        // that is still starting its daemon.
        let client = ClientGuard::new(self.clone());
        let outcome = self.bridge(&mut kill, reader, writer).await;
        client.finish().await;
        outcome
    }

    async fn bridge<R, W>(
        &self,
        kill: &mut watch::Receiver<u64>,
        mut reader: R,
        mut writer: W,
    ) -> Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let driver = self.start_daemon(kill).await?;

        let mut mcp_cmd = Command::new(&driver);
        mcp_cmd
            .args(["mcp", "--embedded", "--socket"])
            .arg(self.endpoint())
            .env("CUA_DRIVER_EMBEDDED", "1");
        no_telemetry(&mut mcp_cmd);
        mcp_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        hide_windows_console(&mut mcp_cmd);
        let mut child = mcp_cmd
            .spawn()
            .with_context(|| format!("starting {} mcp", driver.display()))?;
        let tail: Tail = Arc::default();
        let stderr = log_stderr(&mut child, "mcp", Some(tail.clone()));
        let stdin = child.stdin.take().context("mcp proxy stdin")?;
        let mut stdout = child.stdout.take().context("mcp proxy stdout")?;

        enum End {
            /// The client closed its input and the proxy had its grace.
            Drained,
            /// The proxy closed its output.
            ProxyClosed,
        }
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
                        break copied
                            .map(|_| End::ProxyClosed)
                            .context("writing to the MCP client");
                    }
                    _ = kill.changed() => break Err(CuaError::Stopped.into()),
                    _ = sleep_until(drain_until.unwrap_or_else(Instant::now)),
                        if drain_until.is_some() => break Ok(End::Drained),
                }
            }
        };
        let outcome = match outcome {
            Ok(End::ProxyClosed) => match timeout(PROXY_EXIT_WAIT, child.wait()).await {
                Ok(Ok(status)) if !status.success() => {
                    if let Some(task) = stderr {
                        let _ = timeout(Duration::from_millis(500), task).await;
                    }
                    if self.daemon_died().await {
                        Err(CuaError::Stopped.into())
                    } else {
                        Err(anyhow!(
                            "cua-driver mcp exited ({status}){}",
                            tail_detail(&tail)
                        ))
                    }
                }
                _ => Ok(()),
            },
            Ok(End::Drained) => Ok(()),
            Err(e) => Err(e),
        };
        let _ = child.kill().await;
        let _ = writer.flush().await;
        outcome
    }

    /// Whether this process's daemon was running and has exited, as when
    /// another process's kill switch shut it down.
    async fn daemon_died(&self) -> bool {
        let mut daemon = self.inner.daemon.lock().await;
        daemon.as_mut().is_some_and(|d| !is_alive(&mut d.child))
    }

    /// Stop the daemon if no session uses it any more.
    async fn stop_if_idle(&self) {
        let mut daemon = self.inner.daemon.lock().await;
        if self.active_clients() > 0 {
            return;
        }
        let Some(mut d) = daemon.take() else {
            return;
        };
        let _ = d.child.kill().await;
        wait_quiet(self.endpoint(), Instant::now() + DISCONNECT_WAIT).await;
        #[cfg(unix)]
        remove_stale_socket(self.endpoint()).await;
        tracing::info!("cua: last session ended; daemon stopped");
    }

    /// The kill switch: cut every MCP session and stop this process's
    /// daemon, the daemon of an earlier gliff release on the shared
    /// endpoint, and, with [`HostOptions::per_process_endpoint`], every peer
    /// daemon. A daemon counts as stopped only once its endpoint went quiet.
    pub async fn stop(&self) -> CuaStopResult {
        let local_clients = self.active_clients();
        self.inner
            .kill
            .send_modify(|gen| *gen = gen.wrapping_add(1));
        let deadline = Instant::now() + DISCONNECT_WAIT;
        let endpoint = self.endpoint();

        let mut stopped_daemon = false;
        let own = self.inner.daemon.lock().await.take();
        if let Some(mut d) = own {
            let alive = is_alive(&mut d.child);
            let _ = d.child.kill().await;
            // Wait for the endpoint to go quiet, so a restart cannot mistake
            // the dying daemon for a live one.
            stopped_daemon = wait_quiet(endpoint, deadline).await && alive;
        }

        // Daemons of other processes: ask each live one to shut down, then
        // wait for them together.
        let peers = self.live_peers().await;
        let legacy = match self.legacy_endpoint() {
            Some(path) if endpoint_ready(path).await => Some(path.to_path_buf()),
            _ => None,
        };
        let targets: Vec<PathBuf> = peers.iter().cloned().chain(legacy).collect();
        for target in &targets {
            request_remote_shutdown(target).await;
        }
        let mut peers_stopped = 0;
        for target in &targets {
            if wait_quiet(target, deadline).await {
                stopped_daemon = true;
                peers_stopped += usize::from(peers.contains(target));
            } else {
                tracing::warn!(
                    "cua: the daemon on {} did not stop when asked",
                    target.display()
                );
            }
        }

        #[cfg(unix)]
        {
            remove_stale_socket(endpoint).await;
            for target in &targets {
                remove_stale_socket(target).await;
            }
            if self.inner.opts.per_process_endpoint {
                for path in peer_endpoints(&self.paths().endpoint_dir(), endpoint) {
                    remove_stale_socket(&path).await;
                }
            }
        }
        while self.active_clients() > 0 && Instant::now() < deadline {
            sleep(Duration::from_millis(10)).await;
        }
        let disconnected_clients = local_clients + peers_stopped;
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
    /// [`exit_code_for`]. Remote installs require the host setting to be on.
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

    fn resolve_driver(&self, cfg: &CuaConfig) -> Option<PathBuf> {
        resolve_driver_binary_with_trust(cfg, self.paths(), self.inner.opts.privileged_host)
    }

    /// The shared endpoint of earlier releases, when it is not our own.
    fn legacy_endpoint(&self) -> Option<&Path> {
        Some(self.paths().socket_path.as_path()).filter(|p| *p != self.endpoint())
    }

    /// The other server processes' daemons that answer, with
    /// [`HostOptions::per_process_endpoint`].
    async fn live_peers(&self) -> Vec<PathBuf> {
        if !self.inner.opts.per_process_endpoint {
            return Vec::new();
        }
        let mut live = Vec::new();
        for path in peer_endpoints(&self.paths().endpoint_dir(), self.endpoint()) {
            if endpoint_ready(&path).await {
                live.push(path);
            }
        }
        live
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

/// Counts a bridged session for as long as it lives. The last one to end
/// stops an idle daemon, also when the bridge future is dropped mid-session.
struct ClientGuard {
    manager: CuaManager,
    armed: bool,
}

impl ClientGuard {
    fn new(manager: CuaManager) -> Self {
        manager.inner.active.fetch_add(1, Ordering::SeqCst);
        Self {
            manager,
            armed: true,
        }
    }

    /// Whether this was the last session and the daemon should stop.
    fn release(&mut self) -> bool {
        self.armed = false;
        let last = self.manager.inner.active.fetch_sub(1, Ordering::SeqCst) == 1;
        last && self.manager.inner.opts.stop_when_idle
    }

    async fn finish(mut self) {
        if self.release() {
            self.manager.stop_if_idle().await;
        }
    }
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if self.armed && self.release() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let manager = self.manager.clone();
                handle.spawn(async move { manager.stop_if_idle().await });
            }
        }
    }
}

/// This process's daemon endpoint for `paths`. The first manager of a
/// process gets `p-<pid>.sock`, later ones `p-<pid>-<n>.sock`. On Windows,
/// where any user can create a pipe name first, a random nonce keeps the
/// name from being predicted and squatted.
fn own_endpoint(paths: &CuaPaths) -> PathBuf {
    static MANAGERS: AtomicU64 = AtomicU64::new(0);
    let n = MANAGERS.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let id = if n == 0 {
        pid.to_string()
    } else {
        format!("{pid}-{n}")
    };
    if cfg!(windows) {
        PathBuf::from(format!(
            "{}-{id}-{:016x}",
            paths.socket_path.display(),
            random_nonce()
        ))
    } else {
        paths.endpoint_dir().join(format!("p-{id}.sock"))
    }
}

/// 64 unpredictable bits from std's randomly keyed hasher.
fn random_nonce() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    hasher.write_u128(now.as_nanos());
    hasher.write_u32(std::process::id());
    hasher.finish()
}

/// The `p-*.sock` sockets in `dir` other than `own`. Nothing on Windows,
/// whose pipes cannot be listed this way.
fn peer_endpoints(dir: &Path, own: &Path) -> Vec<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut found: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with("p-")
                    && name.ends_with(".sock")
                    && e.file_type().is_ok_and(|t| t.is_socket())
            })
            .map(|e| e.path())
            .filter(|p| p != own)
            .collect();
        found.sort();
        found
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, own);
        Vec::new()
    }
}

/// Make `endpoint` ready for a daemon of ours: a private directory on Unix,
/// and nobody listening there. A listener we did not start is never adopted:
/// it is asked to shut down, and if it does not, the start fails.
async fn prepare_endpoint(endpoint: &Path) -> Result<()> {
    #[cfg(unix)]
    if let Some(dir) = endpoint.parent() {
        ensure_private_dir(dir)?;
    }
    #[cfg(not(unix))]
    let _ = ensure_private_dir;
    if endpoint_ready(endpoint).await {
        request_remote_shutdown(endpoint).await;
        if !wait_quiet(endpoint, Instant::now() + DISCONNECT_WAIT).await {
            bail!(
                "{} is already in use by a daemon this process did not start; refusing to use it",
                endpoint.display()
            );
        }
    }
    #[cfg(unix)]
    remove_stale_socket(endpoint).await;
    Ok(())
}

fn json_line<T: Serialize>(value: &T) -> String {
    let mut line = serde_json::to_string(value).expect("CUA responses always serialize");
    line.push('\n');
    line
}

fn is_alive(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

/// Opt every driver process out of telemetry.
fn no_telemetry(cmd: &mut Command) {
    cmd.env("CUA_TELEMETRY", "0").env("DO_NOT_TRACK", "1");
}

fn tail_detail(tail: &Tail) -> String {
    let tail = tail
        .lock()
        .map(|t| Vec::from(t.clone()))
        .unwrap_or_default();
    if tail.is_empty() {
        String::new()
    } else {
        format!(": {}", tail.join(" | "))
    }
}

/// Forward a child's stderr to the log, keeping the last lines in `tail`.
/// Lines need not be UTF-8 (a localized Windows console is not).
fn log_stderr(
    child: &mut Child,
    role: &'static str,
    tail: Option<Tail>,
) -> Option<tokio::task::JoinHandle<()>> {
    let stderr = child.stderr.take()?;
    Some(tokio::spawn(async move {
        let mut reader = BufReader::new(stderr);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let line = String::from_utf8_lossy(&buf)
                .trim_end_matches(['\r', '\n'])
                .to_owned();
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
    no_telemetry(&mut cmd);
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

/// Wait until `endpoint` stops accepting connections, or `deadline`.
/// Returns whether it went quiet.
async fn wait_quiet(endpoint: &Path, deadline: Instant) -> bool {
    loop {
        if !endpoint_ready(endpoint).await {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        sleep(Duration::from_millis(10)).await;
    }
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

/// Ask a daemon this process did not start (another `gliff-server --cua-mcp`
/// on Linux, or one from an earlier release) to shut down, using
/// cua-driver's line-delimited JSON protocol on its endpoint.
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
    if stream.write_all(SHUTDOWN_REQUEST).await.is_err() {
        return false;
    }
    let _ = stream.flush().await;
    let mut reply = Vec::new();
    let _ = BufReader::new(stream).read_until(b'\n', &mut reply).await;
    true
}

#[cfg(windows)]
async fn send_shutdown(path: &Path) -> bool {
    let Ok(mut pipe) = tokio::net::windows::named_pipe::ClientOptions::new().open(path) else {
        return false;
    };
    if pipe.write_all(SHUTDOWN_REQUEST).await.is_err() {
        return false;
    }
    let _ = pipe.flush().await;
    let mut reply = Vec::new();
    let _ = BufReader::new(pipe).read_until(b'\n', &mut reply).await;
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

/// Remove a leftover socket file that nobody listens on: only a socket
/// (never another kind of file), and only when connecting to it is refused.
/// One that answers, or cannot be probed, is left alone.
#[cfg(unix)]
async fn remove_stale_socket(path: &Path) {
    use std::os::unix::fs::FileTypeExt;
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
        return;
    }
    let refused = matches!(
        timeout(PROBE_TIMEOUT, tokio::net::UnixStream::connect(path)).await,
        Ok(Err(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused
    );
    if refused {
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
    async fn status_while_disabled_runs_no_driver() {
        let dir = tempfile::tempdir().unwrap();
        // A "driver" that would leave a mark if it were ever run.
        let marker = dir.path().join("ran");
        let script = dir.path().join("cua-driver");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\ntouch '{}'\necho cua-driver 1\n",
                marker.display()
            ),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mgr = manager(
            dir.path(),
            Some(CuaConfig {
                enabled: false,
                driver_bin: Some(script.clone()),
                ..CuaConfig::default()
            }),
        );
        let status = mgr.status().await;
        assert!(status.installed);
        assert_eq!(status.driver_path, Some(script.display().to_string()));
        assert_eq!(status.driver_version, None);
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn disabling_fixes_a_malformed_config() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = manager(dir.path(), None);
        std::fs::write(&mgr.paths().config_file, "{ not json").unwrap();
        assert!(mgr.config().is_err());
        // Enabling cannot guess what the owner meant…
        assert!(mgr.set_enabled(true).await.is_err());
        // …but turning it off always works.
        let cfg = mgr.set_enabled(false).await.unwrap();
        assert!(!cfg.enabled);
        assert_eq!(
            CuaConfig::load(&mgr.paths().config_file).unwrap(),
            CuaConfig {
                enabled: false,
                ..CuaConfig::default()
            }
        );
    }

    #[test]
    fn endpoints_are_per_process_and_never_the_shared_one() {
        let dir = tempfile::tempdir().unwrap();
        let a = manager(dir.path(), None);
        let b = manager(dir.path(), None);
        assert_ne!(a.endpoint(), a.paths().socket_path);
        assert_ne!(a.endpoint(), b.endpoint());
        let pid = std::process::id().to_string();
        for mgr in [&a, &b] {
            let name = mgr.endpoint().file_name().unwrap().to_string_lossy();
            assert!(
                name.starts_with(&format!("p-{pid}")) && name.ends_with(".sock"),
                "{name}"
            );
            assert_eq!(
                mgr.endpoint().parent(),
                Some(dir.path().join("cua").as_path())
            );
        }
        let opts = HostOptions::new(a.paths().clone());
        assert!(!opts.privileged_host && !opts.per_process_endpoint && opts.stop_when_idle);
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
            printf 'boom: no \377compositor\n' >&2
            exit 7
        fi
        echo "$*" > "$0.args"
        env > "$0.env"
        echo $$ > "$4.pid.tmp" && mv "$4.pid.tmp" "$4.pid"
        exec sleep 30
        ;;
    mcp)
        env > "$0.mcp-env"
        if [ -n "$FAKE_MCP_FAIL" ]; then
            echo "mcp: lost the daemon" >&2
            exit 3
        fi
        exec cat
        ;;
esac
"#;

        struct Fixture {
            dir: tempfile::TempDir,
            mgr: CuaManager,
            script: PathBuf,
            daemons: Vec<tokio::task::JoinHandle<()>>,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                for daemon in &self.daemons {
                    daemon.abort();
                }
            }
        }

        impl Fixture {
            /// Another manager on the same paths, as another server
            /// process would have, with a fake socket of its own.
            fn peer(&mut self, change: impl FnOnce(&mut HostOptions)) -> CuaManager {
                let mut opts = self.mgr.options().clone();
                change(&mut opts);
                let mgr = CuaManager::new(opts);
                self.daemons
                    .push(tokio::spawn(fake_socket(mgr.endpoint().to_path_buf())));
                mgr
            }
        }

        fn fixture(mode: PermissionMode, extra_env: Vec<(String, String)>) -> Fixture {
            fixture_with(mode, |opts| opts.extra_env = extra_env)
        }

        fn fixture_with(mode: PermissionMode, change: impl FnOnce(&mut HostOptions)) -> Fixture {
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
            change(&mut opts);
            let mgr = CuaManager::new(opts);
            let daemon = tokio::spawn(fake_socket(mgr.endpoint().to_path_buf()));
            Fixture {
                dir,
                mgr,
                script,
                daemons: vec![daemon],
            }
        }

        /// The script cannot listen on a socket itself, so this does it on
        /// behalf of each fake `serve` process for as long as it lives, and
        /// answers a shutdown request by ending that process.
        async fn fake_socket(socket: PathBuf) {
            let mut pid_file = socket.clone().into_os_string();
            pid_file.push(".pid");
            let pid_file = PathBuf::from(pid_file);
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
                // A real daemon closes its socket as it shuts down, before
                // its parent reaps it.
                let shut = Arc::new(std::sync::atomic::AtomicBool::new(false));
                while alive() && !shut.load(Ordering::SeqCst) {
                    let Ok(Ok((stream, _))) =
                        timeout(Duration::from_millis(20), listener.accept()).await
                    else {
                        continue;
                    };
                    let pid = pid.clone();
                    let shut = shut.clone();
                    tokio::spawn(async move {
                        let mut line = String::new();
                        let mut reader = tokio::io::BufReader::new(stream);
                        let read = timeout(Duration::from_secs(1), reader.read_line(&mut line));
                        if read.await.is_ok() && line.contains("\"shutdown\"") {
                            shut.store(true, Ordering::SeqCst);
                            let _ = std::process::Command::new("kill").arg(&pid).status();
                        }
                    });
                }
                drop(listener);
                let _ = std::fs::remove_file(&socket);
            }
        }

        async fn wait_until_quiet(endpoint: &Path) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while endpoint_ready(endpoint).await {
                assert!(Instant::now() < deadline, "daemon still listening");
                sleep(Duration::from_millis(20)).await;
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
            let socket = fx.mgr.endpoint().display().to_string();
            assert_ne!(fx.mgr.endpoint(), fx.mgr.paths().socket_path);
            assert_eq!(
                args.trim(),
                format!("serve --embedded --socket {socket} --permission-mode standard")
            );
            let env = std::fs::read_to_string(fx.script.with_extension("env")).unwrap();
            for var in [
                "CUA_DRIVER_EMBEDDED=1",
                "CUA_DRIVER_PARENT_LIVENESS_STDIN=1",
                "CUA_TELEMETRY=0",
                "DO_NOT_TRACK=1",
            ] {
                assert!(env.lines().any(|l| l == var), "{var}");
            }
            let mcp_env = std::fs::read_to_string(fx.script.with_extension("mcp-env")).unwrap();
            assert!(mcp_env.lines().any(|l| l == "CUA_TELEMETRY=0"));
            assert!(mcp_env.lines().any(|l| l == "DO_NOT_TRACK=1"));
            assert!(env
                .lines()
                .any(|l| l == "CUA_DRIVER_HOST_BUNDLE_ID=com.omacom.gliff"));
            assert!(env.lines().any(|l| l == "WAYLAND_DISPLAY=wayland-test"));

            let status = fx.mgr.status().await;
            assert!(status.enabled && status.installed && status.running);
            assert_eq!(status.active_clients, 1);
            assert_eq!(status.driver_version.as_deref(), Some("9.9.9-test"));
            assert_eq!(status.socket_path, socket);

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
            let fx = fixture_with(PermissionMode::Standard, |o| o.stop_when_idle = false);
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
        async fn last_session_stops_an_idle_daemon() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            let mut out = Vec::new();
            let code = timeout(
                Duration::from_secs(10),
                fx.mgr
                    .handle_exec_command(CuaCommand::Mcp, &b"hello\n"[..], &mut out),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(code, EXIT_OK);
            assert_eq!(out, b"hello\n");
            assert!(fx.mgr.inner.daemon.lock().await.is_none());
            wait_until_quiet(fx.mgr.endpoint()).await;
            assert!(!fx.mgr.status().await.running);
        }

        #[tokio::test]
        async fn a_failing_proxy_is_an_error() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(
                PermissionMode::Standard,
                vec![("FAKE_MCP_FAIL".into(), "1".into())],
            );
            let mut out = Vec::new();
            let err = timeout(
                Duration::from_secs(10),
                fx.mgr
                    .handle_exec_command(CuaCommand::Mcp, tokio::io::empty(), &mut out),
            )
            .await
            .unwrap();
            // The proxy exits at once: either before the client's EOF
            // grace ran out (an error), or the grace won the race.
            if let Err(err) = err {
                let msg = format!("{err:#}");
                assert!(msg.contains("cua-driver mcp exited"), "{msg}");
                assert!(msg.contains("lost the daemon"), "{msg}");
            }
            fx.mgr.stop().await;
        }

        #[tokio::test]
        async fn kill_switch_aborts_a_slow_start() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            // Nothing listens for this daemon, so its start would wait the
            // whole readiness timeout.
            for daemon in &fx.daemons {
                daemon.abort();
            }
            let mgr = fx.mgr.clone();
            let start = tokio::spawn(async move { mgr.ensure_daemon_running().await });
            sleep(Duration::from_millis(300)).await;
            let began = Instant::now();
            fx.mgr.stop().await;
            let err = timeout(Duration::from_secs(3), start)
                .await
                .expect("startup still blocked")
                .unwrap()
                .unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_STOPPED);
            assert!(began.elapsed() < Duration::from_secs(5));
        }

        #[tokio::test]
        async fn sessions_in_other_processes_are_independent_but_stoppable() {
            let _lock = SPAWN_LOCK.lock().await;
            let mut fx = fixture_with(PermissionMode::Standard, |o| o.per_process_endpoint = true);
            let a = fx.mgr.clone();
            let b = fx.peer(|_| {});
            a.ensure_daemon_running().await.unwrap();
            b.ensure_daemon_running().await.unwrap();
            assert_ne!(a.endpoint(), b.endpoint());

            // A third process (`--cua-status`) sees both sessions.
            let c = fx.peer(|_| {});
            let status = c.status().await;
            assert!(status.running);
            assert_eq!(status.active_clients, 2);

            // Session A ending never touches session B.
            a.stop_if_idle().await;
            wait_until_quiet(a.endpoint()).await;
            assert!(endpoint_ready(b.endpoint()).await);
            assert_eq!(c.status().await.active_clients, 1);

            // `--cua-stop` from another process stops every peer daemon.
            let stop = c.stop().await;
            assert_eq!(
                stop,
                CuaStopResult {
                    ok: true,
                    stopped_daemon: true,
                    disconnected_clients: 1
                }
            );
            wait_until_quiet(b.endpoint()).await;
            let status = c.status().await;
            assert!(!status.running);
            assert_eq!(status.active_clients, 0);
            // Their sockets are gone, and nothing else was removed.
            let left: Vec<_> = std::fs::read_dir(fx.dir.path().join("cua"))
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.ends_with(".sock"))
                .collect();
            assert!(left.is_empty(), "{left:?}");
        }

        #[tokio::test]
        async fn a_foreign_listener_is_never_adopted() {
            let _lock = SPAWN_LOCK.lock().await;
            let fx = fixture(PermissionMode::Standard, Vec::new());
            // Something already listens on the shared endpoint of earlier
            // releases; the manager starts its own daemon regardless.
            let legacy = UnixListener::bind(&fx.mgr.paths().socket_path).unwrap();
            fx.mgr.ensure_daemon_running().await.unwrap();
            assert!(serve_args(&fx.script).contains(&fx.mgr.endpoint().display().to_string()));
            drop(legacy);
            fx.mgr.stop().await;

            // A listener squatting our own endpoint that does not shut down
            // when asked makes the start fail instead of being used.
            for daemon in &fx.daemons {
                daemon.abort();
            }
            wait_until_quiet(fx.mgr.endpoint()).await;
            let _ = std::fs::remove_file(fx.mgr.endpoint());
            let squatter = UnixListener::bind(fx.mgr.endpoint()).unwrap();
            let accept = tokio::spawn(async move {
                let mut held = Vec::new();
                while let Ok((s, _)) = squatter.accept().await {
                    held.push(s);
                }
            });
            let err = fx.mgr.ensure_daemon_running().await.unwrap_err();
            assert!(format!("{err:#}").contains("refusing"), "{err:#}");
            accept.abort();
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
            wait_until_quiet(fx.mgr.endpoint()).await;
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
            // A byte that is not UTF-8 does not stop the stderr reader.
            assert!(msg.contains("boom: no \u{fffd}compositor"), "{msg}");
            assert!(msg.contains("exited"), "{msg}");
        }
    }
}
