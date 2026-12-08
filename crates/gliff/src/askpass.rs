//! OpenSSH runs a second copy of Gliff to relay prompts to the session window.
//!
//! When the user opts to save credentials, Gliff persists them after the
//! connection succeeds:
//! - SSH key passphrases are stored via `ssh-add --apple-use-keychain` on macOS
//!   (or `ssh-add` on Linux/Windows) so future connections unlock automatically.
//! - Remote SSH passwords trigger idempotent installation of the local public
//!   key (`~/.ssh/id_ed25519.pub`, generated automatically if absent) into the
//!   remote host's `~/.ssh/authorized_keys`.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gliff_transport::{SshAskpass, SshTarget};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream as AsyncStream};
use tokio::sync::{oneshot, Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::timeout;

const ADDR: &str = "GLIFF_ASKPASS_ADDR";
const TOKEN: &str = "GLIFF_ASKPASS_TOKEN";
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_LINE: u64 = 16 * 1024;
const MAX_CONNECTIONS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[serde(rename = "")]
    Password,
    Confirm,
    None,
}

#[derive(Deserialize, Serialize)]
struct Request {
    token: String,
    prompt: String,
    kind: Kind,
}

#[derive(Deserialize, Serialize)]
struct Response {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    secret: Option<String>,
}

/// User's reply from the in-app SSH authentication dialog.
#[derive(Clone, Debug)]
pub struct AskpassAnswer {
    pub secret: String,
    pub remember: bool,
}

/// Credential chosen to be saved once the SSH connection succeeds.
#[derive(Clone, Debug)]
pub enum PendingSave {
    KeyPassphrase {
        key_path: PathBuf,
        passphrase: String,
    },
    RemotePassword {
        password: String,
    },
}

pub struct AskpassPrompt {
    pub host: String,
    pub prompt: String,
    pub kind: Kind,
    /// When the prompt asks for a local SSH key passphrase, this holds the key path.
    pub key_path: Option<PathBuf>,
    pub reply: oneshot::Sender<Option<AskpassAnswer>>,
}

/// Extract a local SSH private key path from OpenSSH's passphrase prompt, e.g.
/// `Enter passphrase for key '/Users/alice/.ssh/id_ed25519': `.
pub fn parse_key_path_from_prompt(prompt: &str) -> Option<PathBuf> {
    let lower = prompt.to_ascii_lowercase();
    let idx = lower.find("passphrase for key ")?;
    let rest = prompt[idx + "passphrase for key ".len()..].trim();
    let path = if let Some(inner) = rest.strip_prefix('\'') {
        inner.split('\'').next()?
    } else if let Some(inner) = rest.strip_prefix('"') {
        inner.split('"').next()?
    } else {
        rest.trim_end_matches(':').trim()
    };
    if path.is_empty() {
        None
    } else {
        Some(PathBuf::from(path))
    }
}

/// Runs before tracing, argument parsing and GTK startup.
pub fn maybe_run_helper() -> Option<i32> {
    let addr = std::env::var_os(ADDR)?;
    let token = std::env::var_os(TOKEN)?;
    let kind = match std::env::var("SSH_ASKPASS_PROMPT").as_deref() {
        Ok("confirm") => Kind::Confirm,
        Ok("none") => Kind::None,
        _ => Kind::Password,
    };
    let request = Request {
        token: token.to_string_lossy().into_owned(),
        prompt: std::env::args_os()
            .nth(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .unwrap_or_default(),
        kind,
    };
    let code = match request_secret(&addr.to_string_lossy(), &request) {
        Ok(Some(secret)) => {
            let mut stdout = io::stdout().lock();
            match writeln!(stdout, "{secret}").and_then(|()| stdout.flush()) {
                Ok(()) => 0,
                Err(_) => 1,
            }
        }
        _ => 1,
    };
    Some(code)
}

fn request_secret(addr: &str, request: &Request) -> io::Result<Option<String>> {
    let addr: SocketAddr = addr
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    if !addr.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected loopback",
        ));
    }
    let mut stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_read_timeout(Some(PROMPT_TIMEOUT + IO_TIMEOUT))?;
    stream.write_all(&json_line(request)?)?;

    let mut line = Vec::new();
    BufReader::new(stream.take(MAX_LINE)).read_until(b'\n', &mut line)?;
    let response: Response = parse_line(&line)?;
    Ok(response
        .secret
        .filter(|secret| response.ok && !secret.contains(['\r', '\n', '\0'])))
}

fn json_line(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(value)?;
    if line.len() as u64 >= MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "askpass message too long",
        ));
    }
    line.push(b'\n');
    Ok(line)
}

fn parse_line<T: serde::de::DeserializeOwned>(line: &[u8]) -> io::Result<T> {
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "incomplete askpass message",
        ));
    }
    Ok(serde_json::from_slice(line)?)
}

#[derive(Default)]
struct Cancellation {
    cancelled: AtomicBool,
    notify: Notify,
}

pub struct AskpassBroker {
    config: SshAskpass,
    state: Arc<Cancellation>,
    task: JoinHandle<()>,
}

impl AskpassBroker {
    pub fn config(&self) -> SshAskpass {
        self.config.clone()
    }

    pub fn cancelled(&self) -> bool {
        self.state.cancelled.load(Ordering::Acquire)
    }

    pub async fn wait_for_cancel(&self) {
        self.state.notify.notified().await;
    }
}

impl Drop for AskpassBroker {
    fn drop(&mut self) {
        // The listener owns the JoinSet, which aborts every in-flight request.
        self.task.abort();
    }
}

pub async fn start_broker(
    host: String,
    pending_save: Arc<Mutex<Option<PendingSave>>>,
    send_prompt: impl Fn(AskpassPrompt) + Clone + Send + 'static,
) -> anyhow::Result<AskpassBroker> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mut random = [0u8; 32];
    getrandom::fill(&mut random)
        .map_err(|e| anyhow::anyhow!("cannot get askpass randomness: {e}"))?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let config = SshAskpass {
        program: std::env::current_exe()?,
        env: vec![
            (ADDR.into(), listener.local_addr()?.to_string()),
            (TOKEN.into(), token.clone()),
        ],
    };
    let state = Arc::new(Cancellation::default());
    let task = tokio::spawn({
        let state = state.clone();
        async move {
            let mut requests = JoinSet::new();
            let prompt_slot = Arc::new(Semaphore::new(1));
            let host: Arc<str> = host.into();
            let token: Arc<str> = token.into();
            loop {
                tokio::select! {
                    _ = requests.join_next(), if !requests.is_empty() => {}
                    accepted = listener.accept(), if requests.len() < MAX_CONNECTIONS => {
                        let Ok((stream, _)) = accepted else { break };
                        let (host, token) = (host.clone(), token.clone());
                        let (state, prompt_slot) = (state.clone(), prompt_slot.clone());
                        let pending_save = pending_save.clone();
                        let send_prompt = send_prompt.clone();
                        requests.spawn(async move {
                            let _ = serve_request(
                                stream,
                                &host,
                                &token,
                                &state,
                                &prompt_slot,
                                &pending_save,
                                send_prompt,
                            )
                            .await;
                        });
                    }
                }
            }
        }
    });
    Ok(AskpassBroker {
        config,
        state,
        task,
    })
}

fn token_matches(expected: &[u8], received: &[u8]) -> bool {
    // The token length is public. Always compare all bytes of a matching length.
    expected.len() == received.len()
        && expected
            .iter()
            .zip(received)
            .fold(0, |diff, (a, b)| std::hint::black_box(diff | (a ^ b)))
            == 0
}

async fn serve_request(
    mut stream: AsyncStream,
    host: &str,
    token: &str,
    state: &Cancellation,
    prompt_slot: &Semaphore,
    pending_save: &Arc<Mutex<Option<PendingSave>>>,
    send_prompt: impl Fn(AskpassPrompt),
) -> io::Result<()> {
    let mut line = Vec::new();
    let mut reader = tokio::io::BufReader::new((&mut stream).take(MAX_LINE));
    timeout(IO_TIMEOUT, reader.read_until(b'\n', &mut line)).await??;
    let request: Request = parse_line(&line)?;
    if !token_matches(token.as_bytes(), request.token.as_bytes()) {
        return Ok(());
    }

    let key_path = if request.kind == Kind::Password {
        parse_key_path_from_prompt(&request.prompt)
    } else {
        None
    };
    let key_path_for_save = key_path.clone();
    let kind = request.kind;

    let answer = tokio::select! {
        biased;
        answer = timeout(PROMPT_TIMEOUT, async move {
            let _slot = prompt_slot.acquire().await.ok()?;
            if state.cancelled.load(Ordering::Acquire) {
                return None;
            }
            let (reply, answer) = oneshot::channel();
            send_prompt(AskpassPrompt {
                host: host.to_owned(),
                prompt: request.prompt,
                kind,
                key_path,
                reply,
            });
            let ans = answer.await.ok()?;
            if ans.is_none() {
                state.cancelled.store(true, Ordering::Release);
            }
            Some(ans)
        }) => answer.ok().flatten(),
        // Stop waiting if OpenSSH kills a notice helper or the helper times out.
        _ = stream.read_u8() => return Ok(()),
    };
    let user_cancelled = matches!(answer, Some(None));
    let secret = answer.flatten().map(|ans| {
        if ans.remember && kind == Kind::Password && !ans.secret.is_empty() {
            let item = match key_path_for_save {
                Some(path) => PendingSave::KeyPassphrase {
                    key_path: path,
                    passphrase: ans.secret.clone(),
                },
                None => PendingSave::RemotePassword {
                    password: ans.secret.clone(),
                },
            };
            if let Ok(mut guard) = pending_save.lock() {
                *guard = Some(item);
            }
        }
        ans.secret
    });
    let response = Response {
        ok: secret.is_some(),
        secret,
    };
    let written = timeout(IO_TIMEOUT, stream.write_all(&json_line(&response)?)).await;
    if user_cancelled {
        state.notify.notify_one();
    }
    written?
}

/// Persist verified SSH credentials in the background so future connections
/// succeed automatically without prompting.
pub fn persist_in_background(target: SshTarget, save: PendingSave) {
    let _ = std::thread::Builder::new()
        .name("gliff-ssh-save".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                match save {
                    PendingSave::KeyPassphrase {
                        key_path,
                        passphrase,
                    } => {
                        if let Err(e) = save_key_passphrase(&key_path, passphrase).await {
                            tracing::warn!(
                                key = %key_path.display(),
                                error = %e,
                                "could not save SSH key passphrase"
                            );
                        } else {
                            tracing::info!(
                                key = %key_path.display(),
                                "saved SSH key passphrase for automatic sign-in"
                            );
                        }
                    }
                    PendingSave::RemotePassword { password } => {
                        if let Err(e) = install_local_key_on_remote(&target, password).await {
                            tracing::warn!(
                                host = %target.host,
                                error = %e,
                                "could not install SSH key on remote host"
                            );
                        } else {
                            tracing::info!(
                                host = %target.host,
                                "installed local SSH public key on remote host for automatic sign-in"
                            );
                        }
                    }
                }
            });
        });
}

async fn start_silent_broker(secret: String) -> anyhow::Result<AskpassBroker> {
    let secret = Arc::new(secret);
    let dummy_save = Arc::new(Mutex::new(None));
    start_broker("save".into(), dummy_save, move |prompt| {
        let answer = match prompt.kind {
            Kind::Password => Some(AskpassAnswer {
                secret: (*secret).clone(),
                remember: false,
            }),
            Kind::Confirm => Some(AskpassAnswer {
                secret: "yes".into(),
                remember: false,
            }),
            Kind::None => Some(AskpassAnswer {
                secret: String::new(),
                remember: false,
            }),
        };
        let _ = prompt.reply.send(answer);
    })
    .await
}

async fn save_key_passphrase(key_path: &Path, passphrase: String) -> anyhow::Result<()> {
    let broker = start_silent_broker(passphrase).await?;
    let askpass = broker.config();
    let mut cmd = tokio::process::Command::new("ssh-add");
    #[cfg(target_os = "macos")]
    cmd.arg("--apple-use-keychain");
    cmd.arg(key_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .env("SSH_ASKPASS", &askpass.program)
        .env("SSH_ASKPASS_REQUIRE", "force")
        .envs(askpass.env.iter().map(|(k, v)| (k, v)));
    if std::env::var_os("DISPLAY").is_none() {
        cmd.env("DISPLAY", ":0");
    }
    let out = timeout(Duration::from_secs(15), cmd.output()).await??;
    if !out.status.success() {
        anyhow::bail!(
            "ssh-add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

pub(crate) fn ensure_local_public_key() -> anyhow::Result<String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("cannot locate home directory"))?;
    let ssh_dir = home.join(".ssh");
    for name in ["id_ed25519.pub", "id_ecdsa.pub", "id_rsa.pub"] {
        let path = ssh_dir.join(name);
        if let Ok(text) = std::fs::read_to_string(&path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Ok(trimmed.to_owned());
            }
        }
    }
    std::fs::create_dir_all(&ssh_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700));
    }
    let key_path = ssh_dir.join("id_ed25519");
    let status = std::process::Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&key_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()?;
    anyhow::ensure!(status.success(), "ssh-keygen failed to create id_ed25519");
    let pub_text = std::fs::read_to_string(ssh_dir.join("id_ed25519.pub"))?;
    let trimmed = pub_text.trim();
    anyhow::ensure!(!trimmed.is_empty(), "generated public key is empty");
    Ok(trimmed.to_owned())
}

async fn install_local_key_on_remote(target: &SshTarget, password: String) -> anyhow::Result<()> {
    let pubkey = ensure_local_public_key()?;
    let broker = start_silent_broker(password).await?;
    let askpass = broker.config();

    let mut cmd = tokio::process::Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "PubkeyAuthentication=no",
        "-o",
        "NumberOfPasswordPrompts=1",
    ])
    .args(&target.ssh_args)
    .arg("--")
    .arg(&target.host)
    .arg("sh -c 'umask 077 && k=$(cat) && [ -n \"$k\" ] && mkdir -p ~/.ssh && touch ~/.ssh/authorized_keys && (grep -qxF \"$k\" ~/.ssh/authorized_keys || printf \"%s\\n\" \"$k\" >> ~/.ssh/authorized_keys)'")
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::piped())
    .env("SSH_ASKPASS", &askpass.program)
    .env("SSH_ASKPASS_REQUIRE", "force")
    .envs(askpass.env.iter().map(|(k, v)| (k, v)));
    if std::env::var_os("DISPLAY").is_none() {
        cmd.env("DISPLAY", ":0");
    }

    let mut child = cmd.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(pubkey.as_bytes()).await?;
        stdin.write_all(b"\n").await?;
        stdin.shutdown().await?;
    }
    let out = timeout(Duration::from_secs(20), child.wait_with_output()).await??;
    if !out.status.success() {
        anyhow::bail!(
            "remote key install failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    async fn broker() -> (
        AskpassBroker,
        UnboundedReceiver<AskpassPrompt>,
        Arc<Mutex<Option<PendingSave>>>,
    ) {
        let (tx, rx) = unbounded_channel();
        let pending = Arc::new(Mutex::new(None));
        let broker = start_broker("test-host".into(), pending.clone(), move |prompt| {
            let _ = tx.send(prompt);
        })
        .await
        .unwrap();
        (broker, rx, pending)
    }

    fn helper(
        broker: &AskpassBroker,
        replace_token: bool,
    ) -> JoinHandle<io::Result<Option<String>>> {
        let [(_, addr), (_, mut token)] = broker.config().env.try_into().unwrap();
        if replace_token {
            token = "g".repeat(token.len());
        }
        tokio::task::spawn_blocking(move || {
            request_secret(
                &addr,
                &Request {
                    token,
                    prompt: "Password: ".into(),
                    kind: Kind::Password,
                },
            )
        })
    }

    async fn result(helper: JoinHandle<io::Result<Option<String>>>) -> io::Result<Option<String>> {
        timeout(IO_TIMEOUT, helper).await.unwrap().unwrap()
    }

    #[test]
    fn parses_key_path_from_openssh_passphrase_prompt() {
        assert_eq!(
            parse_key_path_from_prompt("Enter passphrase for key '/Users/alice/.ssh/id_ed25519': "),
            Some(PathBuf::from("/Users/alice/.ssh/id_ed25519"))
        );
        assert_eq!(
            parse_key_path_from_prompt("node@192.168.1.177's password: "),
            None
        );
    }

    #[tokio::test]
    async fn valid_token_delivers_prompt_and_reply() {
        let (broker, mut prompts, pending) = broker().await;
        let helper = helper(&broker, false);
        let prompt = timeout(IO_TIMEOUT, prompts.recv()).await.unwrap().unwrap();
        assert_eq!(prompt.host, "test-host");
        assert_eq!(prompt.prompt, "Password: ");
        assert!(matches!(prompt.kind, Kind::Password));
        prompt
            .reply
            .send(Some(AskpassAnswer {
                secret: "a passphrase 🔑".into(),
                remember: true,
            }))
            .unwrap();
        assert_eq!(
            result(helper).await.unwrap().as_deref(),
            Some("a passphrase 🔑")
        );
        assert!(!broker.cancelled());
        assert!(matches!(
            *pending.lock().unwrap(),
            Some(PendingSave::RemotePassword { .. })
        ));
    }

    #[tokio::test]
    async fn wrong_token_is_closed_without_prompting() {
        let (broker, mut prompts, _pending) = broker().await;
        let error = result(helper(&broker, true)).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(prompts.try_recv().is_err());
        assert!(!broker.cancelled());
    }

    #[tokio::test]
    async fn cancelling_returns_a_negative_reply_and_notifies_the_worker() {
        let (broker, mut prompts, _pending) = broker().await;
        let running_helper = helper(&broker, false);
        let prompt = timeout(IO_TIMEOUT, prompts.recv()).await.unwrap().unwrap();
        prompt.reply.send(None).unwrap();
        assert_eq!(result(running_helper).await.unwrap(), None);
        timeout(IO_TIMEOUT, broker.wait_for_cancel()).await.unwrap();
        assert!(broker.cancelled());
        assert_eq!(result(helper(&broker, false)).await.unwrap(), None);
        assert!(prompts.try_recv().is_err());
    }

    #[tokio::test]
    async fn dropping_broker_unblocks_an_in_flight_helper() {
        let (broker, mut prompts, _pending) = broker().await;
        let helper = helper(&broker, false);
        let mut prompt = timeout(IO_TIMEOUT, prompts.recv()).await.unwrap().unwrap();
        drop(broker);
        assert_eq!(
            result(helper).await.unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        timeout(IO_TIMEOUT, prompt.reply.closed()).await.unwrap();
    }
}
