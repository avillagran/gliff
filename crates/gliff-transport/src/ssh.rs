//! Spawn `gliff-server --stdio` over ssh and expose its stdio as a stream,
//! plus the one-shot exec helpers (`gliff-server --cua-status` and friends)
//! that the CLI and the GTK UI share.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::process::{Child, ChildStdin, ChildStdout, Command};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

const STDERR_TAIL_LINES: usize = 16;

/// How to reach the server host over ssh.
#[derive(Debug, Clone)]
pub struct SshTarget {
    /// `user@host` or an ssh config alias.
    pub host: String,
    /// Remote `gliff-server` path (default: `gliff-server` on PATH).
    pub server_bin: String,
    /// Extra args passed to the server after `--stdio`.
    pub server_args: Vec<String>,
    /// Extra ssh options (e.g. `-J jump`).
    pub ssh_args: Vec<String>,
    /// Optional helper for interactive authentication without a terminal.
    pub askpass: Option<SshAskpass>,
    /// Accept an unknown host key on first connect, when ssh config leaves
    /// that open. `false` makes ssh refuse one, whatever ssh config says:
    /// for a server gliff found by itself on a host that is already known.
    pub accept_new_host_keys: bool,
}

#[derive(Debug, Clone)]
pub struct SshAskpass {
    pub program: PathBuf,
    pub env: Vec<(String, String)>,
}

impl SshTarget {
    pub fn new(host: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            server_bin: "gliff-server".into(),
            server_args: Vec::new(),
            ssh_args: Vec::new(),
            askpass: None,
            accept_new_host_keys: true,
        }
    }
}

/// The spawned ssh process and its piped stdio, joined into one duplex stream.
pub struct SshStream {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    /// No known-hosts file named this host before the connection, and an
    /// unknown key was going to be accepted.
    pub first_contact: bool,
    stderr_tail: Arc<Mutex<Vec<String>>>,
}

impl SshStream {
    /// Handle to the last few lines written to ssh stderr (forwarded to our
    /// own stderr as well), used to diagnose pre-auth failures such as a
    /// changed host key.
    pub fn stderr_tail(&self) -> Arc<Mutex<Vec<String>>> {
        self.stderr_tail.clone()
    }
}

/// Spawn ssh. Compression is off (video is already compressed), the socket
/// asks for low-latency queuing, and an unknown host key is accepted on
/// first connect unless ssh config says otherwise. stderr is forwarded to the
/// client's stderr while keeping a short tail for error classification.
pub fn spawn_ssh(target: &SshTarget) -> io::Result<SshStream> {
    let (cmd, first_contact) = ssh_command(target);
    let mut stream = spawn_piped(cmd)?;
    stream.first_contact = first_contact;
    Ok(stream)
}

/// The ssh command for `target`, and whether this is the first contact with
/// the host.
fn ssh_command(target: &SshTarget) -> (Command, bool) {
    let (host, port) = split_host_port(&target.host);
    let mut ssh_args = Vec::with_capacity(target.ssh_args.len() + 2);
    if let Some(port) = port {
        ssh_args.push("-p".into());
        ssh_args.push(port.to_string());
    }
    ssh_args.extend(target.ssh_args.iter().cloned());
    let config = ssh_config(&ssh_args, &host).map(|out| out.stdout);
    let policy = if target.accept_new_host_keys {
        config
            .as_deref()
            .is_some_and(host_key_checking_is_default)
            .then_some("accept-new")
    } else {
        // Whatever the user set, and even if ssh config could not be read:
        // gliff chose to come here, not the user.
        Some("yes")
    };
    let first_contact = target.accept_new_host_keys
        && config
            .filter(|c| policy.is_some() || takes_new_host_keys(c))
            .and_then(|c| SshConfigView::parse(&c))
            .is_some_and(|view| !view.host_is_known());
    let mut cmd = Command::new("ssh");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.args(base_args(&ssh_args, &host, policy))
        .arg(&target.server_bin)
        .arg("--stdio")
        .args(&target.server_args);
    if let Some(askpass) = &target.askpass {
        cmd.env("SSH_ASKPASS", &askpass.program)
            .env("SSH_ASKPASS_REQUIRE", "force")
            .envs(askpass.env.iter().map(|(key, value)| (key, value)));
        if std::env::var_os("DISPLAY").is_none() {
            cmd.env("DISPLAY", ":0");
        }
    }
    (cmd, first_contact)
}

fn spawn_piped(mut cmd: Command) -> io::Result<SshStream> {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.stdin(std::process::Stdio::piped());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn()?;
    let stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr_tail = Arc::new(Mutex::new(Vec::<String>::new()));
    if let Some(stderr) = child.stderr.take() {
        let tail = stderr_tail.clone();
        // Convert tokio ChildStderr -> std pipe via async task so we don't need
        // OS-specific fd conversions on Windows.
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader as AsyncBufReader};
            let mut lines = AsyncBufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                eprintln!("{line}");
                if !line.trim().is_empty() {
                    if let Ok(mut guard) = tail.lock() {
                        if guard.len() == STDERR_TAIL_LINES {
                            guard.remove(0);
                        }
                        guard.push(line);
                    }
                }
            }
        });
    }
    Ok(SshStream {
        child,
        stdin,
        stdout,
        first_contact: false,
        stderr_tail,
    })
}

/// Append `:port` to an SSH host specification (wrapping bare IPv6 literals in
/// `[...]`) so callers can switch a host without an explicit port to e.g. `:2222`.
pub fn with_ssh_port(spec: &str, port: u16) -> String {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.contains("://") || split_host_port(trimmed).1.is_some() {
        return trimmed.to_owned();
    }
    let (user_prefix, host_part) = match trimmed.rsplit_once('@') {
        Some((u, h)) => (format!("{u}@"), h),
        None => (String::new(), trimmed),
    };
    if host_part.contains(':') && !host_part.starts_with('[') {
        format!("{user_prefix}[{host_part}]:{port}")
    } else {
        format!("{user_prefix}{host_part}:{port}")
    }
}

/// The gliff-osx or gliff-win server on port 2222 of `target`'s host, for when
/// the default port led to no gliff server. `None` when something chose the
/// port already (an inline one, `ssh_args`, or ssh config), when the host is
/// behind a proxy, or when no gliff server answers there.
///
/// Anyone can answer on port 2222 with the right greeting, so that alone earns
/// no trust. A new key is accepted there only if `first_contact` (from
/// [`SshStream::first_contact`]) says the host was not known when the user
/// asked for it, and no key is on file for port 2222 either. Blocks for the
/// time of a few short commands and one TCP probe.
pub async fn gliff_port_target(target: &SshTarget, first_contact: bool) -> Option<SshTarget> {
    gliff_target_on(target, first_contact, GLIFF_ALT_SSH_PORT).await
}

async fn gliff_target_on(
    target: &SshTarget,
    first_contact: bool,
    gliff_port: u16,
) -> Option<SshTarget> {
    if split_host_port(&target.host).1.is_some()
        || target.host.contains("://")
        || args_set_port(&target.ssh_args)
    {
        return None;
    }
    let config = ssh_config(&target.ssh_args, &target.host)?;
    let view = SshConfigView::parse(&config.stdout)?;
    if view.proxied
        || view.port != 22
        || config_sets_port(&config.stderr, |p| std::fs::read_to_string(p).ok())
        || !probe_gliff_ssh_port(&view.hostname, gliff_port).await
    {
        return None;
    }
    let mut found = target.clone();
    found.host = with_ssh_port(&target.host, gliff_port);
    found.accept_new_host_keys =
        target.accept_new_host_keys && first_contact && !view.key_is_known(gliff_port);
    Some(found)
}

/// Probe `ssh_host` on `port` (e.g. `2222`) and return `true` if a Gliff
/// embedded SSH server (`gliff-win` or `gliff-osx`, banner `SSH-2.0-gliff...`)
/// answers within a short timeout.
async fn probe_gliff_ssh_port(ssh_host: &str, port: u16) -> bool {
    use tokio::io::AsyncReadExt;
    use tokio::time::{timeout, Duration};

    let (clean, existing_port) = split_host_port(ssh_host);
    if existing_port.is_some() || clean.is_empty() || clean.contains("://") {
        return false;
    }
    let bare = clean
        .rsplit_once('@')
        .map_or(clean.as_str(), |(_, h)| h)
        .trim_matches(|c| c == '[' || c == ']');
    if bare.is_empty() || bare.starts_with('-') {
        return false;
    }
    let Ok(Ok(mut stream)) = timeout(
        Duration::from_millis(750),
        tokio::net::TcpStream::connect((bare, port)),
    )
    .await
    else {
        return false;
    };
    let mut buf = [0u8; 64];
    let Ok(Ok(n)) = timeout(Duration::from_millis(500), stream.read(&mut buf)).await else {
        return false;
    };
    buf[..n].starts_with(b"SSH-2.0-gliff")
}

/// The ssh options every gliff connection uses, ending with `--` and the
/// host, so a host can never be read as an ssh option.
fn base_args(ssh_args: &[String], host: &str, host_key_policy: Option<&str>) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-T", "-o", "Compression=no", "-o", "IPQoS=lowdelay"]
        .into_iter()
        .map(OsString::from)
        .collect();
    #[cfg(target_os = "macos")]
    {
        // Let GUI launches (Finder / Dock / Spotlight) reuse passphrases saved
        // in macOS Keychain automatically without requiring a Terminal agent.
        args.extend(
            ["-o", "UseKeychain=yes", "-o", "AddKeysToAgent=yes"]
                .into_iter()
                .map(OsString::from),
        );
    }
    // Before `ssh_args`, since ssh keeps the first value it is given.
    if let Some(policy) = host_key_policy {
        args.push("-o".into());
        args.push(format!("StrictHostKeyChecking={policy}").into());
    }
    args.extend(ssh_args.iter().map(OsString::from));
    args.push("--".into());
    args.push(host.into());
    args
}

/// How long `ssh -G` or `ssh-keygen -F` may run before being killed.
const SSH_CONFIG_TIMEOUT: Duration = Duration::from_secs(2);

/// Effective configuration and debug trace from `ssh -G -v`.
struct SshConfigOutput {
    stdout: String,
    stderr: String,
}

/// Remove stale `known_hosts` entries for `host` (resolving its effective
/// `HostName` and `Port` via `ssh -G` so aliases and non-22 ports are handled).
pub fn clear_known_host(host: &str, ssh_args: &[String]) -> std::io::Result<()> {
    let (clean_host, explicit_port) = split_host_port(host);
    let mut targets = Vec::<String>::new();
    let mut g = std::process::Command::new("ssh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        g.creation_flags(CREATE_NO_WINDOW);
    }
    g.arg("-G");
    if let Some(port) = explicit_port {
        g.arg("-p").arg(port.to_string());
    }
    if let Ok(out) = g
        .args(ssh_args)
        .arg("--")
        .arg(&clean_host)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    {
        let mut hostname: Option<String> = None;
        let mut port: Option<String> = None;
        for line in BufReader::new(out.stdout.as_slice())
            .lines()
            .map_while(Result::ok)
        {
            if let Some(v) = line.strip_prefix("hostname ") {
                hostname = Some(v.trim().to_owned());
            } else if let Some(v) = line.strip_prefix("port ") {
                port = Some(v.trim().to_owned());
            }
        }
        if let Some(hn) = hostname {
            if let Some(p) = port.as_deref().filter(|p| *p != "22") {
                targets.push(format!("[{hn}]:{p}"));
            }
            targets.push(hn);
        }
    }
    let raw_host = clean_host
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(&clean_host)
        .trim();
    if !raw_host.is_empty() {
        if let Some(p) = explicit_port.filter(|p| *p != 22) {
            let bracketed = format!("[{raw_host}]:{p}");
            if !targets.iter().any(|t| t == &bracketed) {
                targets.push(bracketed);
            }
        }
        if !targets.iter().any(|t| t == raw_host) {
            targets.push(raw_host.to_owned());
        }
    }
    for entry in targets {
        let mut cmd = std::process::Command::new("ssh-keygen");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let _ = cmd
            .args(["-R", &entry])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    Ok(())
}

/// Whether `ssh -G` reports the default `StrictHostKeyChecking ask`, i.e.
/// neither ssh config nor `ssh_args` set it. Only then does gliff trust a
/// host on first connect, as typing "yes" would: there is no terminal to
/// answer the prompt in, and -o would override what the user chose. A
/// changed key still fails.
fn host_key_checking_is_default(config: &str) -> bool {
    config.lines().any(|l| l == "stricthostkeychecking ask")
}

/// Whether the user set ssh to take unknown host keys by itself. `ssh -G`
/// prints `no` and `off` as `false`.
fn takes_new_host_keys(config: &str) -> bool {
    config.lines().any(|l| {
        matches!(
            l,
            "stricthostkeychecking accept-new" | "stricthostkeychecking false"
        )
    })
}

/// `ssh -G -v`: the effective client configuration and matched config-file
/// trace for `host`, bounded by [`SSH_CONFIG_TIMEOUT`], or `None` when ssh
/// cannot be run or times out.
fn ssh_config(ssh_args: &[String], host: &str) -> Option<SshConfigOutput> {
    let mut cmd = std::process::Command::new("ssh");
    cmd.arg("-G").arg("-v").args(ssh_args).arg("--").arg(host);
    let out = run_cmd_with_timeout(cmd, SSH_CONFIG_TIMEOUT)?;
    out.status.success().then(|| SshConfigOutput {
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    })
}

struct CmdOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Run a short subprocess with piped stdout/stderr and a hard wall-clock limit,
/// which covers the pipes as well as the process.
fn run_cmd_with_timeout(mut cmd: std::process::Command, timeout: Duration) -> Option<CmdOutput> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = drain(child.stdout.take()?);
    let stderr = drain(child.stderr.take()?);
    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 1u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Ok(None) => {
                std::thread::sleep(Duration::from_millis(sleep_ms));
                sleep_ms = (sleep_ms * 2).min(10);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let status = status?;
    let pipes_by = Instant::now() + PIPE_GRACE;
    Some(CmdOutput {
        status,
        stdout: stdout.take(pipes_by),
        stderr: stderr.take(pipes_by),
    })
}

/// How long the pipes of a command that ended may stay open. A helper it left
/// running, such as one a `Match exec` started, can hold them for good.
const PIPE_GRACE: Duration = Duration::from_millis(250);

/// How much of a command's output is kept; the rest is read and dropped.
const MOST_OUTPUT: usize = 1 << 20;

/// A pipe being read to its end on a thread of its own.
struct Drain {
    buf: Arc<Mutex<Vec<u8>>>,
    ended: mpsc::Receiver<()>,
}

fn drain(mut pipe: impl Read + Send + 'static) -> Drain {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let (done, ended) = mpsc::channel();
    let into = buf.clone();
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        while let Ok(n) = pipe.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let mut into = into.lock().unwrap_or_else(|e| e.into_inner());
            if into.len() < MOST_OUTPUT {
                into.extend_from_slice(&chunk[..n]);
            }
        }
        let _ = done.send(());
    });
    Drain { buf, ended }
}

impl Drain {
    /// What the pipe gave until its end, or until `deadline`.
    fn take(self, deadline: Instant) -> Vec<u8> {
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = self.ended.recv_timeout(left);
        std::mem::take(&mut self.buf.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// One command run on a host over ssh exec, such as
/// `gliff-server --cua-status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshExecTarget {
    /// `user@host` or an ssh config alias.
    pub host: String,
    /// The remote command line, already quoted for the remote shell.
    pub command: String,
    /// Extra ssh options (e.g. `-J jump` or `-p 2222`).
    pub ssh_args: Vec<String>,
    /// Accept an unknown host key on first connect, as the video connection
    /// does (`StrictHostKeyChecking=accept-new`, only when ssh config leaves
    /// the default). `false` leaves host-key checking to ssh alone.
    pub accept_new_host_keys: bool,
}

impl SshExecTarget {
    pub fn new(host: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            host: host.into(),
            command: command.into(),
            ssh_args: Vec::new(),
            accept_new_host_keys: true,
        }
    }

    /// A target for a destination as the user typed it: an inline port
    /// (`user@host:2222`) becomes `-p`, and a host with no port configured
    /// falls back to port 2222 (gliff-osx, gliff-win) when port 22 refuses
    /// the connection and 2222 accepts it. A host reached through that
    /// fallback never gets its key trusted on first use: whoever answers on
    /// 2222 was not chosen by the user, so ssh verifies `[host]:2222` against
    /// `known_hosts` as usual. May block for two short TCP probes, so call it
    /// off the UI thread.
    pub fn resolved(
        destination: &str,
        command: impl Into<String>,
        mut ssh_args: Vec<String>,
    ) -> Self {
        let (host, port_args, fallback) = resolve_ssh_destination(destination, &ssh_args);
        ssh_args.extend(port_args);
        Self {
            host,
            command: command.into(),
            ssh_args,
            accept_new_host_keys: !fallback,
        }
    }
}

/// The full argv (starting with `ssh`) that runs `target`, with the same
/// hardening as the video connection. Shared by [`spawn_ssh_exec`] and
/// callers that spawn processes their own way, such as `gio::Subprocess`.
/// Runs `ssh -G` once to read the host-key policy.
pub fn ssh_exec_argv(target: &SshExecTarget) -> Vec<OsString> {
    let mut argv = vec![OsString::from("ssh")];
    let policy = (target.accept_new_host_keys
        && ssh_config(&target.ssh_args, &target.host)
            .is_some_and(|out| host_key_checking_is_default(&out.stdout)))
    .then_some("accept-new");
    argv.extend(base_args(&target.ssh_args, &target.host, policy));
    argv.push(OsString::from(&target.command));
    argv
}

/// Spawn [`ssh_exec_argv`] with piped stdin and stdout and inherited stderr.
pub fn spawn_ssh_exec(target: &SshExecTarget) -> io::Result<SshStream> {
    let argv = ssh_exec_argv(target);
    let mut cmd = Command::new(&argv[0]);
    cmd.args(&argv[1..]);
    spawn_piped(cmd)
}

/// The port gliff-osx and gliff-win serve ssh on when port 22 is taken by
/// the system's own server, or not available to a user app.
const GLIFF_ALT_SSH_PORT: u16 = 2222;
/// How long one TCP probe of a candidate port may take.
const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(400);

/// Split an inline port off a destination: `user@host:2222` gives
/// `("user@host", Some(2222))` and `[::1]:2222` gives `("::1", Some(2222))`.
/// A bare IPv6 address, an `ssh://` URI (which ssh parses itself), or
/// anything else without a valid port is returned unchanged.
pub fn split_host_port(destination: &str) -> (String, Option<u16>) {
    let destination = destination.trim();
    let unchanged = || (destination.to_owned(), None);
    if destination.is_empty() || destination.contains("://") {
        return unchanged();
    }
    let (user, host) = match destination.rfind('@') {
        Some(at) => destination.split_at(at + 1),
        None => ("", destination),
    };
    if let Some(bracketed) = host.strip_prefix('[') {
        let Some((addr, rest)) = bracketed.split_once(']') else {
            return unchanged();
        };
        let port = match rest {
            "" => None,
            _ => match rest.strip_prefix(':').and_then(parse_port) {
                Some(port) => Some(port),
                None => return unchanged(),
            },
        };
        return (format!("{user}{addr}"), port);
    }
    match host.split_once(':') {
        Some((name, port)) if !name.is_empty() && !port.contains(':') => match parse_port(port) {
            Some(port) => (format!("{user}{name}"), Some(port)),
            None => unchanged(),
        },
        _ => unchanged(),
    }
}

fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&p| p != 0)
}

/// The ssh host and the port arguments for a destination as the user typed
/// it: an inline port becomes `-p PORT`; otherwise see
/// [`resolve_ssh_port_args`]. The flag says the port is the 2222 fallback.
fn resolve_ssh_destination(destination: &str, ssh_args: &[String]) -> (String, Vec<String>, bool) {
    match split_host_port(destination) {
        (host, Some(port)) => (host, vec!["-p".into(), port.to_string()], false),
        (host, None) => {
            let args = resolve_ssh_port_args(&host, ssh_args);
            let fallback = !args.is_empty();
            (host, args, fallback)
        }
    }
}

/// Extra ssh arguments that pick the port for `host`: `-p 2222` when
/// nothing chose a port (no `-p`/`Port` in `ssh_args`, and `ssh -G` reports
/// the default 22 with no proxy), port 22 refuses the connection, and port
/// [`GLIFF_ALT_SSH_PORT`] accepts it. Otherwise empty, and ssh connects as
/// it would on its own. Probes take at most a few hundred milliseconds.
fn resolve_ssh_port_args(host: &str, ssh_args: &[String]) -> Vec<String> {
    if args_set_port(ssh_args) {
        return Vec::new();
    }
    let Some(cfg) = ssh_config(ssh_args, host) else {
        return Vec::new();
    };
    let Some(mut view) = SshConfigView::parse(&cfg.stdout) else {
        return Vec::new();
    };
    if view.port == 22 && config_sets_port(&cfg.stderr, |p| std::fs::read_to_string(p).ok()) {
        view.explicit_port = true;
    }
    match fallback_port(&view, probe_port) {
        Some(port) => vec!["-p".into(), port.to_string()],
        None => Vec::new(),
    }
}

/// Return the keyword of an ssh_config directive line, skipping blank lines
/// and `#` comments.
fn ssh_config_keyword(line: &str) -> Option<&str> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == '=')
        .next()
        .filter(|k| !k.is_empty())
}

/// Whether the ssh_config section starting at 0-based `start_line` sets `Port`
/// before the next `Host` or `Match` block.
fn section_sets_port(lines: &[String], start_line: usize) -> bool {
    for line in lines.iter().skip(start_line) {
        let Some(kw) = ssh_config_keyword(line) else {
            continue;
        };
        if kw.eq_ignore_ascii_case("host") || kw.eq_ignore_ascii_case("match") {
            break;
        }
        if kw.eq_ignore_ascii_case("port") {
            return true;
        }
    }
    false
}

/// Inspect `ssh -G -v` stderr to detect whether any applied ssh_config
/// preamble or matched `Host`/`Match` block explicitly configured `Port`
/// (including `Port 22`), which `ssh -G` stdout cannot distinguish from the
/// default port 22.
fn config_sets_port(stderr: &str, read_file: impl Fn(&Path) -> Option<String>) -> bool {
    let mut cache: HashMap<PathBuf, Option<Vec<String>>> = HashMap::new();
    for raw_line in stderr.lines() {
        let line = raw_line.trim();
        let (path, start_line) = if let Some(path) =
            line.strip_prefix("debug1: Reading configuration data ")
        {
            (Path::new(path.trim()), 0usize)
        } else {
            let Some(rest) = line.strip_prefix("debug1: ") else {
                continue;
            };
            let Some((path_str, after_line)) = rest.rsplit_once(" line ") else {
                continue;
            };
            let Some((num_str, action)) = after_line.split_once(": ") else {
                continue;
            };
            if !(action.starts_with("Applying options for ") || action.starts_with("Matched ")) {
                continue;
            }
            let Ok(line_no) = num_str.parse::<usize>() else {
                continue;
            };
            // `line_no` is 1-based and points at the `Host`/`Match` header;
            // scan directives starting on the following line (`line_no`).
            (Path::new(path_str.trim()), line_no)
        };
        let lines = cache.entry(path.to_path_buf()).or_insert_with(|| {
            read_file(path).map(|text| text.lines().map(str::to_owned).collect())
        });
        if lines
            .as_deref()
            .is_some_and(|l| section_sets_port(l, start_line))
        {
            return true;
        }
    }
    false
}

/// Whether `ssh_args` choose a port: `-p N`, `-pN`, `-o Port=N` or `-oPort N`.
fn args_set_port(args: &[String]) -> bool {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        if arg == "-p" || arg.strip_prefix("-p").and_then(parse_port).is_some() {
            return true;
        }
        let option = if arg == "-o" {
            it.next().map(String::as_str)
        } else {
            arg.strip_prefix("-o")
        };
        let key = option.and_then(|o| o.split(['=', ' ', '\t']).next());
        if key.is_some_and(|k| k.eq_ignore_ascii_case("port")) {
            return true;
        }
    }
    false
}

/// The parts of `ssh -G` output the port fallback looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SshConfigView {
    hostname: String,
    port: u16,
    /// An explicit `Port` directive matched in ssh config (even `Port 22`).
    explicit_port: bool,
    /// A ProxyJump or ProxyCommand is set: the host may not be reachable
    /// from here directly, so probing it means nothing.
    proxied: bool,
    /// Every file the known-hosts options may name; see [`known_hosts_paths`].
    known_hosts_files: Vec<PathBuf>,
    /// Known hosts may also be somewhere this cannot look.
    known_hosts_elsewhere: bool,
    /// The name ssh files this host's key under in place of its own.
    host_key_alias: Option<String>,
}

impl SshConfigView {
    /// Whether ssh may already know a key for this host on the port in use.
    fn host_is_known(&self) -> bool {
        self.key_is_known(self.port)
    }

    /// Whether ssh may already know a key for this host on `port`. An alias
    /// is one name for every port.
    fn key_is_known(&self, port: u16) -> bool {
        let name = match (&self.host_key_alias, port) {
            (Some(alias), _) => alias.clone(),
            (None, 22) => self.hostname.clone(),
            (None, port) => format!("[{}]:{port}", self.hostname),
        };
        self.known_hosts_elsewhere || host_in_known_hosts(&name, &self.known_hosts_files)
    }

    fn parse(output: &str) -> Option<Self> {
        // The variables ssh itself goes by on each system.
        let home =
            std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
        let (mut hostname, mut port, mut proxied) = (None, None, false);
        let mut known_hosts_files = Vec::new();
        let mut known_hosts_elsewhere = false;
        let mut host_key_alias = None;
        for line in output.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            let value = value.trim();
            match key {
                "hostname" => hostname = Some(value.to_owned()),
                "port" => port = value.parse().ok(),
                "hostkeyalias" => host_key_alias = Some(value.to_owned()),
                "proxyjump" | "proxycommand" => proxied |= !value.eq_ignore_ascii_case("none"),
                "userknownhostsfile" | "globalknownhostsfile" => {
                    match known_hosts_paths(value, home.as_deref()) {
                        Some(paths) => known_hosts_files.extend(paths),
                        None => known_hosts_elsewhere = true,
                    }
                }
                "knownhostscommand" => {
                    known_hosts_elsewhere |= !value.eq_ignore_ascii_case("none");
                }
                _ => {}
            }
        }
        Some(Self {
            hostname: hostname.filter(|h| !h.is_empty())?,
            port: port?,
            explicit_port: false,
            proxied,
            known_hosts_files,
            known_hosts_elsewhere,
            host_key_alias,
        })
    }
}

/// The files a known-hosts option of `ssh -G` may name, or `None` when that
/// cannot be told. ssh prints the paths unquoted with a space between them,
/// so a path with spaces looks like several: every run of neighbouring words
/// is a candidate. One that is no file does no harm, and the real paths are
/// always among them, relative ones included: ssh runs in this directory too.
fn known_hosts_paths(value: &str, home: Option<&Path>) -> Option<Vec<PathBuf>> {
    const MOST_WORDS: usize = 16;
    let words: Vec<&str> = value.split(' ').collect();
    if words.len() > MOST_WORDS {
        return None;
    }
    let mut paths = Vec::new();
    for from in 0..words.len() {
        for to in from..words.len() {
            match expand_ssh_path(&words[from..=to].join(" "), home) {
                ExpandedPath::Path(p) => paths.push(p),
                ExpandedPath::Unexpandable => return None,
            }
        }
    }
    Some(paths)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExpandedPath {
    Path(PathBuf),
    Unexpandable,
}

/// Expand leading `~/` and OpenSSH `%d` (home directory) / `%%` tokens.
/// Returns `Unexpandable` for `~user/...` or other `%`-tokens (`%h`, `%r`, …)
/// so callers do not falsely assume a configured key is missing.
fn expand_ssh_path(raw: &str, home: Option<&Path>) -> ExpandedPath {
    let raw = raw.trim_matches('"');
    let home_str = home.and_then(|h| h.to_str());
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();

    if let Some('~') = chars.peek().copied() {
        chars.next();
        match chars.peek().copied() {
            Some('/') | None => {
                let Some(h) = home_str else {
                    return ExpandedPath::Unexpandable;
                };
                out.push_str(h);
            }
            Some(_) => return ExpandedPath::Unexpandable,
        }
    }

    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => out.push('%'),
                Some('d') => {
                    let Some(h) = home_str else {
                        return ExpandedPath::Unexpandable;
                    };
                    out.push_str(h);
                }
                _ => return ExpandedPath::Unexpandable,
            }
        } else {
            out.push(c);
        }
    }
    ExpandedPath::Path(PathBuf::from(out))
}

/// Whether `hostname` already has a key in any of `known_hosts_files` (handles
/// hashed entries via `ssh-keygen -F`). Returns `true` conservatively if
/// `ssh-keygen` fails or times out so fallback never bypasses host verification
/// on tool failure.
fn host_in_known_hosts(hostname: &str, known_hosts_files: &[PathBuf]) -> bool {
    if known_hosts_files.is_empty() {
        let mut cmd = std::process::Command::new("ssh-keygen");
        cmd.arg("-F").arg(hostname);
        return match run_cmd_with_timeout(cmd, SSH_CONFIG_TIMEOUT) {
            Some(out) => out.status.success() && !out.stdout.is_empty(),
            None => true,
        };
    }
    for file in known_hosts_files {
        if !file.is_file() {
            continue;
        }
        let mut cmd = std::process::Command::new("ssh-keygen");
        cmd.arg("-F").arg(hostname).arg("-f").arg(file);
        match run_cmd_with_timeout(cmd, SSH_CONFIG_TIMEOUT) {
            Some(out) if out.status.success() && !out.stdout.is_empty() => return true,
            Some(_) => {}
            None => return true,
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortState {
    Open,
    Refused,
    /// Timed out, unreachable, or the name did not resolve.
    Unknown,
}

fn fallback_port(view: &SshConfigView, probe: impl Fn(&str, u16) -> PortState) -> Option<u16> {
    if view.proxied || view.explicit_port || view.port != 22 {
        return None;
    }
    if probe(&view.hostname, 22) != PortState::Refused {
        return None;
    }
    (probe(&view.hostname, GLIFF_ALT_SSH_PORT) == PortState::Open).then_some(GLIFF_ALT_SSH_PORT)
}

/// TCP-connect to `host:port`, trying at most two of its addresses.
fn probe_port(host: &str, port: u16) -> PortState {
    let Ok(addrs) = (host, port).to_socket_addrs() else {
        return PortState::Unknown;
    };
    let addrs: Vec<SocketAddr> = addrs.take(2).collect();
    probe_addrs(&addrs, PORT_PROBE_TIMEOUT)
}

fn probe_addrs(addrs: &[SocketAddr], timeout: Duration) -> PortState {
    let mut state = PortState::Unknown;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(_) => return PortState::Open,
            Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => state = PortState::Refused,
            Err(_) => {}
        }
    }
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn askpass_is_configured_only_when_requested() {
        use std::ffi::OsStr;

        let mut target = SshTarget::new("example.test");
        let (cmd, _) = ssh_command(&target);
        assert_eq!(cmd.as_std().get_envs().count(), 0);

        let program = PathBuf::from("gliff helper");
        target.askpass = Some(SshAskpass {
            program: program.clone(),
            env: vec![("GLIFF_ASKPASS_TEST".into(), "test-value".into())],
        });
        let (cmd, _) = ssh_command(&target);
        let env: std::collections::BTreeMap<_, _> = cmd.as_std().get_envs().collect();
        assert_eq!(env[OsStr::new("SSH_ASKPASS")], Some(program.as_os_str()));
        assert_eq!(
            env[OsStr::new("SSH_ASKPASS_REQUIRE")],
            Some(OsStr::new("force"))
        );
        assert_eq!(
            env[OsStr::new("GLIFF_ASKPASS_TEST")],
            Some(OsStr::new("test-value"))
        );
        assert_eq!(
            env.get(OsStr::new("DISPLAY")).copied().flatten(),
            std::env::var_os("DISPLAY")
                .is_none()
                .then_some(OsStr::new(":0")),
        );
    }

    #[test]
    fn host_cannot_supply_ssh_options() {
        let target = SshTarget::new("-oProxyCommand=touch /tmp/unwanted");
        let (cmd, _) = ssh_command(&target);
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        let host = args.iter().position(|a| *a == target.host).unwrap();
        assert_eq!(args[host - 1], "--");
    }

    #[test]
    fn splits_host_and_port_for_inline_ssh_ports() {
        assert_eq!(
            split_host_port("192.168.1.75:2222"),
            ("192.168.1.75".into(), Some(2222))
        );
        assert_eq!(
            split_host_port("Kuyen@192.168.1.75:2222"),
            ("Kuyen@192.168.1.75".into(), Some(2222))
        );
        assert_eq!(
            split_host_port("2@192.168.1.75:2222"),
            ("2@192.168.1.75".into(), Some(2222))
        );
        assert_eq!(
            split_host_port("user@[::1]:2222"),
            ("user@::1".into(), Some(2222))
        );
        assert_eq!(split_host_port("fe80::1"), ("fe80::1".into(), None));
        assert_eq!(
            split_host_port("ssh://user@192.168.1.75:2222"),
            ("ssh://user@192.168.1.75:2222".into(), None)
        );
        assert_eq!(split_host_port("winpc"), ("winpc".into(), None));

        let target = SshTarget::new("Kuyen@192.168.1.75:2222");
        let (cmd, _) = ssh_command(&target);
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        let p_idx = args.iter().position(|a| *a == "-p").unwrap();
        assert_eq!(args[p_idx + 1], "2222");
        let host_idx = args
            .iter()
            .position(|a| *a == "Kuyen@192.168.1.75")
            .unwrap();
        assert_eq!(args[host_idx - 1], "--");
    }

    #[test]
    fn formats_host_with_port() {
        assert_eq!(with_ssh_port("192.168.1.75", 2222), "192.168.1.75:2222");
        assert_eq!(with_ssh_port("2@192.168.1.75", 2222), "2@192.168.1.75:2222");
        assert_eq!(with_ssh_port("fe80::1", 2222), "[fe80::1]:2222");
        assert_eq!(with_ssh_port("user@fe80::1", 2222), "user@[fe80::1]:2222");
        assert_eq!(
            with_ssh_port("192.168.1.75:2222", 2222),
            "192.168.1.75:2222"
        );
    }

    #[tokio::test]
    async fn probes_gliff_ssh_banner_and_rejects_other_servers() {
        use tokio::io::AsyncWriteExt;

        let gliff_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let gliff_port = gliff_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = gliff_listener.accept().await {
                let _ = s.write_all(b"SSH-2.0-gliff_win\r\n").await;
            }
        });
        assert!(probe_gliff_ssh_port("127.0.0.1", gliff_port).await);

        let other_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other_port = other_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = other_listener.accept().await {
                let _ = s.write_all(b"SSH-2.0-OpenSSH_9.9\r\n").await;
            }
        });
        assert!(!probe_gliff_ssh_port("127.0.0.1", other_port).await);
        assert!(!probe_gliff_ssh_port("127.0.0.1:2222", gliff_port).await);
    }

    #[test]
    fn exec_host_cannot_supply_ssh_options() {
        let target = SshExecTarget::new("-oProxyCommand=touch /tmp/unwanted", "true");
        let argv: Vec<_> = ssh_exec_argv(&target)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(argv[0], "ssh");
        assert_eq!(
            &argv[1..6],
            ["-T", "-o", "Compression=no", "-o", "IPQoS=lowdelay"]
        );
        let host = argv.iter().position(|a| *a == target.host).unwrap();
        assert_eq!(argv[host - 1], "--");
        // The command is the one argument after the host.
        assert_eq!(argv[host + 1..], ["true"]);
    }

    #[test]
    fn exec_keeps_extra_ssh_args_before_the_host() {
        let mut target = SshExecTarget::new("box", "gliff-server --cua-status");
        target.ssh_args = vec!["-p".into(), "2222".into()];
        let argv: Vec<_> = ssh_exec_argv(&target)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let p = argv.iter().position(|a| a == "-p").unwrap();
        let dashes = argv.iter().position(|a| a == "--").unwrap();
        assert!(p < dashes);
        assert_eq!(argv[p + 1], "2222");
        assert_eq!(argv[dashes + 1..], ["box", "gliff-server --cua-status"]);
    }

    #[test]
    fn the_port_fallback_never_trusts_a_new_host_key() {
        let argv = |target: &SshExecTarget| -> Vec<String> {
            ssh_exec_argv(target)
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect()
        };
        let mut target = SshExecTarget::new("box", "true");
        // A fresh ssh config leaves StrictHostKeyChecking at its default.
        target.ssh_args = vec!["-F".into(), "/dev/null".into()];
        let chosen = argv(&target);
        target.accept_new_host_keys = false;
        let fallback = argv(&target);
        assert!(!fallback.iter().any(|a| a.contains("StrictHostKeyChecking")));
        // Where ssh runs at all, the user's own choice keeps trust on first use.
        if ssh_config(&target.ssh_args, "box").is_some() {
            assert!(chosen
                .iter()
                .any(|a| a == "StrictHostKeyChecking=accept-new"));
        }
        // An inline port is the user's choice too.
        let inline = SshExecTarget::resolved("box:2222", "true", Vec::new());
        assert!(inline.accept_new_host_keys);
        assert_eq!(inline.ssh_args, ["-p", "2222"]);
    }

    #[test]
    fn inline_ports_split_off() {
        let split = |d: &str| split_host_port(d);
        assert_eq!(split("user@mac:2222"), ("user@mac".into(), Some(2222)));
        assert_eq!(split("mac:22"), ("mac".into(), Some(22)));
        assert_eq!(split("[::1]:2222"), ("::1".into(), Some(2222)));
        assert_eq!(
            split("me@[fe80::1]:2200"),
            ("me@fe80::1".into(), Some(2200))
        );
        assert_eq!(split("me@[fe80::1]"), ("me@fe80::1".into(), None));
        for unchanged in [
            "user@host",
            "host",
            "::1",
            "me@fe80::1",
            "host:",
            "host:0",
            "host:65536",
            "host:22x",
            ":22",
            "[::1",
            "[::1]x",
            "ssh://me@host:2222",
        ] {
            assert_eq!(split(unchanged), (unchanged.into(), None), "{unchanged}");
        }
    }

    #[test]
    fn explicit_ports_in_args_are_found() {
        let set =
            |args: &[&str]| args_set_port(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert!(set(&["-p", "2200"]));
        assert!(set(&["-p2200"]));
        assert!(set(&["-o", "Port=2200"]));
        assert!(set(&["-o", "port 2200"]));
        assert!(set(&["-oPort=2200"]));
        assert!(set(&["-J", "jump", "-o", "PORT=1"]));
        assert!(!set(&[]));
        assert!(!set(&["-J", "jump"]));
        assert!(!set(&["-o", "ProxyJump=jump"]));
        assert!(!set(&["-o", "Portable=yes"]));
        assert!(!set(&["-pfoo"]));
    }

    #[test]
    fn ssh_g_output_is_parsed() {
        let out =
            "user me\nhostname mac.local\nport 22\nproxycommand none\nstricthostkeychecking ask\n";
        assert_eq!(
            SshConfigView::parse(out),
            Some(SshConfigView {
                hostname: "mac.local".into(),
                port: 22,
                explicit_port: false,
                proxied: false,
                known_hosts_files: Vec::new(),
                known_hosts_elsewhere: false,
                host_key_alias: None,
            })
        );
        let jumped = "hostname 10.0.0.2\nport 22\nproxyjump bastion\n";
        assert!(SshConfigView::parse(jumped).unwrap().proxied);
        assert_eq!(SshConfigView::parse("port 22\n"), None);
        assert_eq!(SshConfigView::parse("hostname h\nport x\n"), None);
    }

    fn view(port: u16, proxied: bool) -> SshConfigView {
        SshConfigView {
            hostname: "mac".into(),
            port,
            explicit_port: false,
            proxied,
            known_hosts_files: Vec::new(),
            known_hosts_elsewhere: false,
            host_key_alias: None,
        }
    }

    fn fake(p22: PortState, p2222: PortState) -> impl Fn(&str, u16) -> PortState {
        move |host, port| {
            assert_eq!(host, "mac");
            match port {
                22 => p22,
                2222 => p2222,
                _ => panic!("probed port {port}"),
            }
        }
    }

    #[test]
    fn falls_back_to_2222_only_when_22_refuses_and_2222_answers() {
        use PortState::*;
        assert_eq!(
            fallback_port(&view(22, false), fake(Refused, Open)),
            Some(2222)
        );
        assert_eq!(fallback_port(&view(22, false), fake(Open, Open)), None);
        assert_eq!(fallback_port(&view(22, false), fake(Unknown, Open)), None);
        assert_eq!(
            fallback_port(&view(22, false), fake(Refused, Refused)),
            None
        );
        assert_eq!(
            fallback_port(&view(22, false), fake(Refused, Unknown)),
            None
        );
    }

    #[test]
    fn configured_ports_and_proxies_are_never_probed() {
        let never = |_: &str, _: u16| -> PortState { panic!("must not probe") };
        assert_eq!(fallback_port(&view(2200, false), never), None);
        assert_eq!(fallback_port(&view(22, true), never), None);
        let explicit_22 = SshConfigView {
            explicit_port: true,
            ..view(22, false)
        };
        assert_eq!(fallback_port(&explicit_22, never), None);
    }

    #[test]
    fn explicit_port_22_in_config_is_detected() {
        let cfg = "\
Host test22
  HostName 127.0.0.1
  Port 22
Host testdef
  HostName 127.0.0.1
  # Port 22
Host *
  ServerAliveInterval 60
";
        let read = |p: &Path| (p == Path::new("/tmp/ssh_config")).then(|| cfg.to_owned());
        let stderr_22 = "\
debug1: Reading configuration data /tmp/ssh_config
debug1: /tmp/ssh_config line 1: Applying options for test22
debug1: /tmp/ssh_config line 7: Applying options for *
";
        assert!(config_sets_port(stderr_22, read));

        let stderr_def = "\
debug1: Reading configuration data /tmp/ssh_config
debug1: /tmp/ssh_config line 4: Applying options for testdef
debug1: /tmp/ssh_config line 7: Applying options for *
";
        assert!(!config_sets_port(stderr_def, read));

        let global_cfg = "Port=22\nHost foo\n  HostName 127.0.0.1\n";
        let stderr_global = "debug1: Reading configuration data /tmp/global_cfg\n";
        assert!(config_sets_port(stderr_global, |p| {
            (p == Path::new("/tmp/global_cfg")).then(|| global_cfg.to_owned())
        }));
    }

    #[test]
    fn probe_tells_open_from_refused() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let open = listener.local_addr().unwrap();
        assert_eq!(probe_addrs(&[open], PORT_PROBE_TIMEOUT), PortState::Open);
        assert_eq!(probe_addrs(&[], PORT_PROBE_TIMEOUT), PortState::Unknown);
        drop(listener);
        // A just-released port has nothing listening on it, unless a test
        // running in parallel took it in the meantime: try a few ports.
        let refused = (0..10).any(|_| {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .unwrap();
            probe_addrs(&[port], PORT_PROBE_TIMEOUT) == PortState::Refused
                && probe_port("127.0.0.1", port.port()) == PortState::Refused
        });
        assert!(refused, "no released port was refused");
    }

    /// The build machines do not all have OpenSSH.
    fn installed(program: &str) -> bool {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
    }

    const KEY: &str =
        "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";

    /// Ask the real ssh about a known host: its name on either port and an
    /// alias must count, whatever the attempt on port 22 printed.
    #[test]
    fn a_known_host_never_gets_a_new_key_accepted() {
        if !installed("ssh") || !installed("ssh-keygen") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let known = dir.path().join("known_hosts");
        std::fs::write(&known, format!("box,[box]:2222,alias {KEY}\n")).unwrap();
        let command = |host: &str, extra: &[&str], accept_new: bool| {
            let mut target = SshTarget::new(host);
            target.ssh_args = [
                "-F",
                "/dev/null",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
            ]
            .map(String::from)
            .to_vec();
            target
                .ssh_args
                .push(format!("UserKnownHostsFile={}", known.display()));
            target.ssh_args.extend(extra.iter().map(|a| a.to_string()));
            target.accept_new_host_keys = accept_new;
            let (cmd, first_contact) = ssh_command(&target);
            let policy = cmd
                .as_std()
                .get_args()
                .filter_map(|a| a.to_str()?.strip_prefix("StrictHostKeyChecking="))
                .map(str::to_owned)
                .next();
            (policy, first_contact)
        };
        let new = Some("accept-new".to_owned());
        assert_eq!(command("other", &[], true), (new.clone(), true));
        assert_eq!(command("box", &[], true), (new.clone(), false));
        assert_eq!(command("box:2222", &[], true), (new.clone(), false));
        assert_eq!(command("box:2200", &[], true), (new.clone(), true));
        assert_eq!(
            command("other", &["-o", "HostKeyAlias=alias"], true),
            (new, false)
        );
        // Without a new key to accept, ssh must refuse rather than ask.
        assert_eq!(command("other", &[], false), (Some("yes".into()), false));
        // What the user set stays, and nothing is added to it. It is a first
        // contact only if that takes a new key.
        for (setting, takes_new) in [("accept-new", true), ("no", true), ("yes", false)] {
            let option = format!("StrictHostKeyChecking={setting}");
            for (host, unknown) in [("other", true), ("box", false)] {
                assert_eq!(
                    command(host, &["-o", &option], true),
                    (Some(setting.to_owned()), takes_new && unknown),
                    "{host} {setting}"
                );
            }
        }
    }

    /// Ask the real ssh what the fallback's arguments come to, with the user's
    /// own setting in ssh config and on the command line.
    #[test]
    fn a_fallback_without_a_trusted_key_is_always_strict() {
        if !installed("ssh") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        for setting in ["accept-new", "no", "ask"] {
            let config = dir.path().join(setting);
            std::fs::write(&config, format!("StrictHostKeyChecking {setting}\n")).unwrap();
            for extra in [None, Some(format!("StrictHostKeyChecking={setting}"))] {
                let mut target = SshTarget::new("box");
                target.ssh_args = vec!["-F".into(), config.display().to_string()];
                if let Some(extra) = extra {
                    target.ssh_args.extend(["-o".into(), extra]);
                }
                target.accept_new_host_keys = false;
                let (cmd, _) = ssh_command(&target);
                let out = std::process::Command::new("ssh")
                    .arg("-G")
                    .args(cmd.as_std().get_args())
                    .output()
                    .unwrap();
                let effective = String::from_utf8_lossy(&out.stdout).into_owned();
                assert!(
                    effective.lines().any(|l| l == "stricthostkeychecking true"),
                    "{setting}: {effective}"
                );
            }
        }
        // ssh config that cannot be read must not loosen it either.
        let mut broken = SshTarget::new("box");
        broken.ssh_args = vec!["-F".into(), "/nonexistent/config".into()];
        broken.accept_new_host_keys = false;
        let (cmd, first_contact) = ssh_command(&broken);
        assert!(cmd
            .as_std()
            .get_args()
            .any(|a| a == "StrictHostKeyChecking=yes"));
        assert!(!first_contact);
    }

    #[test]
    fn a_key_is_looked_up_under_the_name_ssh_uses() {
        if !installed("ssh-keygen") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known_hosts");
        std::fs::write(&file, format!("alias,[stale]:2222 {KEY}\n")).unwrap();
        let known = |lines: &str| {
            let config = format!("port 22\nuserknownhostsfile {}\n{lines}", file.display());
            SshConfigView::parse(&config).unwrap().key_is_known(2222)
        };
        assert!(known("hostname stale\n"));
        assert!(!known("hostname box\n"));
        assert!(known("hostname box\nhostkeyalias alias\n"));
        // Known on port 2222 only: new on port 22, but not for the fallback.
        let config = format!(
            "port 22\nhostname stale\nuserknownhostsfile {}\n",
            file.display()
        );
        let view = SshConfigView::parse(&config).unwrap();
        assert!(!view.host_is_known());
        assert!(view.key_is_known(2222));
        // With an alias, ssh does not look at the host's own name.
        assert!(!known("hostname stale\nhostkeyalias other\n"));
        // A command of the user's may know the key, and ours would replace it.
        assert!(known("hostname box\nknownhostscommand /usr/bin/keys %H\n"));
    }

    #[test]
    fn known_hosts_paths_with_spaces_are_looked_in() {
        if !installed("ssh-keygen") {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("known hosts");
        let key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
        std::fs::write(&file, format!("box {key}\n")).unwrap();
        // As `ssh -G` prints two files, the first with a space in its name.
        let config = format!(
            "hostname box\nport 22\nuserknownhostsfile {} /nonexistent/kh2\n",
            file.display()
        );
        let view = SshConfigView::parse(&config).unwrap();
        assert!(!view.known_hosts_elsewhere);
        assert!(host_in_known_hosts("box", &view.known_hosts_files));
        assert!(!host_in_known_hosts("other", &view.known_hosts_files));

        let elsewhere = |line: &str| {
            SshConfigView::parse(&format!("hostname box\nport 22\n{line}\n"))
                .unwrap()
                .known_hosts_elsewhere
        };
        assert!(elsewhere("userknownhostsfile /keys/%h"));
        let mixed = known_hosts_paths("known_hosts /etc/ssh/kh", None).unwrap();
        assert!(mixed.contains(&PathBuf::from("known_hosts")));
        assert!(mixed.contains(&PathBuf::from("/etc/ssh/kh")));
        assert!(elsewhere("knownhostscommand /usr/bin/keys %H"));
        assert!(!elsewhere("userknownhostsfile none"));
    }

    /// The greeting on port 2222 is not proof of who answers: only a host
    /// that was new when the user asked for it may bring a new key there.
    #[tokio::test]
    async fn a_gliff_server_found_on_a_known_host_is_not_trusted() {
        use tokio::io::AsyncWriteExt;

        if !installed("ssh") || !installed("ssh-keygen") {
            return;
        }
        let listen = |greeting: &'static [u8]| async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move {
                while let Ok((mut s, _)) = listener.accept().await {
                    let _ = s.write_all(greeting).await;
                }
            });
            port
        };
        let gliff = listen(b"SSH-2.0-gliff_osx\r\n").await;
        let other = listen(b"SSH-2.0-OpenSSH_10.2\r\n").await;

        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty");
        std::fs::write(&empty, "").unwrap();
        let on_file = dir.path().join("on_file");
        std::fs::write(&on_file, format!("[127.0.0.1]:{gliff} {KEY}\n")).unwrap();
        let target = |known: &Path, extra: &[&str]| {
            let mut target = SshTarget::new("me@127.0.0.1");
            target.ssh_args = [
                "-F",
                "/dev/null",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
            ]
            .map(String::from)
            .to_vec();
            target
                .ssh_args
                .push(format!("UserKnownHostsFile={}", known.display()));
            target.ssh_args.extend(extra.iter().map(|a| a.to_string()));
            target
        };

        let new = gliff_target_on(&target(&empty, &[]), true, gliff)
            .await
            .unwrap();
        assert_eq!(new.host, format!("me@127.0.0.1:{gliff}"));
        assert!(new.accept_new_host_keys);
        // The attempt on port 22 found a machine that was known already.
        let known = gliff_target_on(&target(&empty, &[]), false, gliff).await;
        assert!(!known.unwrap().accept_new_host_keys);
        // One on file for the gliff port has to match.
        let stale = gliff_target_on(&target(&on_file, &[]), true, gliff).await;
        assert!(!stale.unwrap().accept_new_host_keys);

        for (target, port) in [
            (target(&empty, &[]), other),
            (target(&empty, &["-p", "22"]), gliff),
            (target(&empty, &["-o", "ProxyJump=hop"]), gliff),
        ] {
            assert!(gliff_target_on(&target, true, port).await.is_none());
        }
    }
}
