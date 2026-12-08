//! macOS Low-Latency Wi-Fi guard (`awdl0` pause/restore).
//!
//! On macOS, `awdl0` (Apple Wireless Direct Link — AirDrop, Handoff, Continuity)
//! periodically switches the single Wi-Fi radio off-channel (~every 491 ms for
//! 60–90 ms) whenever the Wi-Fi AP is not on an AWDL social channel (44/149).
//! That freezes TCP mouse/keyboard traffic twice a second.
//!
//! Opting into `AwdlGuard` pauses `awdl0` while Gliff is open and automatically
//! brings it back up when toggled off or when Gliff closes. A one-time native
//! macOS administrator prompt installs a strictly-scoped `/etc/sudoers.d/gliff-awdl`
//! rule limited solely to `/sbin/ifconfig awdl0 down` and `/sbin/ifconfig awdl0 up`
//! so future toggles and launches require zero password prompts.

use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(1500);

extern "C" {
    fn gliff_awdl0_is_up() -> bool;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnableError {
    Cancelled,
    Failed(String),
}

fn sudo_ifconfig_awdl0(up: bool) -> bool {
    let verb = if up { "up" } else { "down" };
    Command::new("/usr/bin/sudo")
        .args(["-n", "/sbin/ifconfig", "awdl0", verb])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn other_gliff_instance_running() -> bool {
    let me = std::process::id().to_string();
    let Ok(out) = Command::new("/usr/bin/pgrep")
        .args(["-x", "gliff-bin"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .any(|pid| !pid.is_empty() && pid != me)
}

/// Runs a one-time native macOS Touch ID / Administrator prompt to install a
/// strictly-scoped sudoers rule for `/sbin/ifconfig awdl0 down|up` and pause
/// `awdl0` immediately.
fn install_sudoers_and_pause() -> Result<(), EnableError> {
    let script = concat!(
        "do shell script \"",
        "TMP=$(mktemp /tmp/gliff-awdl.XXXXXX) && ",
        "printf '%s\\n' '%admin ALL=(root) NOPASSWD: /sbin/ifconfig awdl0 down, /sbin/ifconfig awdl0 up' > \\\"$TMP\\\" && ",
        "chmod 0440 \\\"$TMP\\\" && ",
        "chown root:wheel \\\"$TMP\\\" && ",
        "if /usr/sbin/visudo -cf \\\"$TMP\\\" >/dev/null 2>&1; then ",
        "mkdir -p /etc/sudoers.d && mv \\\"$TMP\\\" /etc/sudoers.d/gliff-awdl && /sbin/ifconfig awdl0 down; ",
        "else rm -f \\\"$TMP\\\"; exit 1; fi",
        "\" with administrator privileges ",
        "with prompt \"Gliff needs one-time administrator permission to pause macOS AirDrop/AWDL Wi-Fi scans while Gliff is open (eliminating periodic mouse stutter). AirDrop is restored automatically when Gliff closes.\""
    );

    let out = Command::new("/usr/bin/osascript")
        .args(["-e", script])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| EnableError::Failed(format!("could not launch osascript: {e}")))?;

    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if stderr.contains("-128") || stderr.to_ascii_lowercase().contains("cancel") {
        Err(EnableError::Cancelled)
    } else if stderr.is_empty() {
        Err(EnableError::Failed(
            "administrator authorization failed".into(),
        ))
    } else {
        Err(EnableError::Failed(stderr))
    }
}

/// Keeps `awdl0` paused while held, automatically restoring `awdl0 up` on drop.
pub struct AwdlGuard {
    stop: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
    force_restore: bool,
}

impl AwdlGuard {
    /// Start silently if passwordless `sudo -n /sbin/ifconfig awdl0 down` is
    /// already authorized. Never prompts the user on startup.
    pub fn try_start_silent() -> Option<Self> {
        if !sudo_ifconfig_awdl0(false) {
            return None;
        }
        Some(Self::spawn_keeper())
    }

    /// Enable interactively: uses passwordless `sudo -n` if already installed,
    /// otherwise prompts once via macOS's native administrator sheet.
    pub fn enable_interactive() -> Result<Self, EnableError> {
        if !sudo_ifconfig_awdl0(false) {
            install_sudoers_and_pause()?;
        }
        Ok(Self::spawn_keeper())
    }

    /// Explicitly disable Low-Latency Wi-Fi and immediately restore `awdl0 up`.
    pub fn stop_and_restore(mut self) {
        self.force_restore = true;
        drop(self);
    }

    fn spawn_keeper() -> Self {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let stop_bg = stop.clone();
        let join = thread::Builder::new()
            .name("gliff-awdl-keeper".into())
            .spawn(move || {
                let (lock, cvar) = &*stop_bg;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let (guard, _) = cvar
                        .wait_timeout(stopped, POLL_INTERVAL)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = guard;
                    if *stopped {
                        break;
                    }
                    // SAFETY: Pure POSIX `ioctl(SIOCGIFFLAGS)` check on `"awdl0"`.
                    let is_up = unsafe { gliff_awdl0_is_up() };
                    if is_up {
                        let _ = sudo_ifconfig_awdl0(false);
                    }
                }
            })
            .ok();
        Self {
            stop,
            join,
            force_restore: false,
        }
    }
}

impl Drop for AwdlGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        if self.force_restore || !other_gliff_instance_running() {
            let _ = sudo_ifconfig_awdl0(true);
        }
    }
}
