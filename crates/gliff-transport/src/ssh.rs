//! Spawn `gliff-server --stdio` over ssh and expose its stdio as a stream.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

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
        }
    }
}

/// The spawned ssh process and its piped stdio, joined into one duplex stream.
pub struct SshStream {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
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
/// asks for low-latency queuing, and unknown host keys are accepted unless
/// ssh config says otherwise. stderr is forwarded to the client's stderr while
/// keeping a short tail for error classification.
pub fn spawn_ssh(target: &SshTarget) -> std::io::Result<SshStream> {
    let mut cmd = ssh_command(target);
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
        stderr_tail,
    })
}

fn ssh_command(target: &SshTarget) -> Command {
    let mut cmd = Command::new("ssh");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.arg("-T")
        .arg("-o")
        .arg("Compression=no")
        .arg("-o")
        .arg("IPQoS=lowdelay");
    #[cfg(target_os = "macos")]
    {
        // Let GUI launches (Finder / Dock / Spotlight) reuse passphrases saved
        // in macOS Keychain automatically without requiring a Terminal agent.
        cmd.arg("-o")
            .arg("UseKeychain=yes")
            .arg("-o")
            .arg("AddKeysToAgent=yes");
    }
    cmd.args(&target.ssh_args);
    // No terminal to answer the host-key prompt: trust a host on first
    // connect, as typing "yes" would. A changed key still fails. Only when
    // the user's ssh config leaves the default, since -o would override it.
    if host_key_checking_is_default(target) {
        cmd.arg("-o").arg("StrictHostKeyChecking=accept-new");
    }
    cmd.arg("--")
        .arg(&target.host)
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
    cmd
}

/// Remove stale `known_hosts` entries for `host` (resolving its effective
/// `HostName` and `Port` via `ssh -G` so aliases and non-22 ports are handled).
pub fn clear_known_host(host: &str, ssh_args: &[String]) -> std::io::Result<()> {
    let mut targets = Vec::<String>::new();
    let mut g = std::process::Command::new("ssh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        g.creation_flags(CREATE_NO_WINDOW);
    }
    if let Ok(out) = g
        .arg("-G")
        .args(ssh_args)
        .arg("--")
        .arg(host)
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
    let raw_host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host).trim();
    if !raw_host.is_empty() && !targets.iter().any(|t| t == raw_host) {
        targets.push(raw_host.to_owned());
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

/// Whether ssh's effective StrictHostKeyChecking for this host is the default
/// `ask`, i.e. neither ssh config nor ssh_args set it.
fn host_key_checking_is_default(target: &SshTarget) -> bool {
    let mut cmd = std::process::Command::new("ssh");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let Ok(out) = cmd
        .arg("-G")
        .args(&target.ssh_args)
        .arg("--")
        .arg(&target.host)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|l| l == "stricthostkeychecking ask")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn askpass_is_configured_only_when_requested() {
        use std::ffi::OsStr;

        let mut target = SshTarget::new("example.test");
        let cmd = ssh_command(&target);
        assert_eq!(cmd.as_std().get_envs().count(), 0);

        let program = PathBuf::from("gliff helper");
        target.askpass = Some(SshAskpass {
            program: program.clone(),
            env: vec![("GLIFF_ASKPASS_TEST".into(), "test-value".into())],
        });
        let cmd = ssh_command(&target);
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
        let cmd = ssh_command(&target);
        let args: Vec<_> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_str().unwrap())
            .collect();
        let host = args.iter().position(|a| *a == target.host).unwrap();
        assert_eq!(args[host - 1], "--");
    }
}
