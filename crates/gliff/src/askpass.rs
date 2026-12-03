//! OpenSSH runs a second copy of Gliff to relay prompts to the session window.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use gliff_transport::SshAskpass;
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

#[derive(Clone, Copy, Deserialize, Serialize)]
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

pub struct AskpassPrompt {
    pub host: String,
    pub prompt: String,
    pub kind: Kind,
    pub reply: oneshot::Sender<Option<String>>,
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
                        let send_prompt = send_prompt.clone();
                        requests.spawn(async move {
                            let _ = serve_request(stream, &host, &token, &state, &prompt_slot, send_prompt).await;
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
    send_prompt: impl Fn(AskpassPrompt),
) -> io::Result<()> {
    let mut line = Vec::new();
    let mut reader = tokio::io::BufReader::new((&mut stream).take(MAX_LINE));
    timeout(IO_TIMEOUT, reader.read_until(b'\n', &mut line)).await??;
    let request: Request = parse_line(&line)?;
    if !token_matches(token.as_bytes(), request.token.as_bytes()) {
        return Ok(());
    }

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
                kind: request.kind,
                reply,
            });
            let secret = answer.await.ok()?;
            if secret.is_none() {
                state.cancelled.store(true, Ordering::Release);
            }
            Some(secret)
        }) => answer.ok().flatten(),
        // Stop waiting if OpenSSH kills a notice helper or the helper times out.
        _ = stream.read_u8() => return Ok(()),
    };
    let user_cancelled = matches!(answer, Some(None));
    let secret = answer.flatten();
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

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};

    async fn broker() -> (AskpassBroker, UnboundedReceiver<AskpassPrompt>) {
        let (tx, rx) = unbounded_channel();
        let broker = start_broker("test-host".into(), move |prompt| {
            let _ = tx.send(prompt);
        })
        .await
        .unwrap();
        (broker, rx)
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

    #[tokio::test]
    async fn valid_token_delivers_prompt_and_reply() {
        let (broker, mut prompts) = broker().await;
        let helper = helper(&broker, false);
        let prompt = timeout(IO_TIMEOUT, prompts.recv()).await.unwrap().unwrap();
        assert_eq!(prompt.host, "test-host");
        assert_eq!(prompt.prompt, "Password: ");
        assert!(matches!(prompt.kind, Kind::Password));
        prompt.reply.send(Some("a passphrase 🔑".into())).unwrap();
        assert_eq!(
            result(helper).await.unwrap().as_deref(),
            Some("a passphrase 🔑")
        );
        assert!(!broker.cancelled());
    }

    #[tokio::test]
    async fn wrong_token_is_closed_without_prompting() {
        let (broker, mut prompts) = broker().await;
        let error = result(helper(&broker, true)).await.unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
        assert!(prompts.try_recv().is_err());
        assert!(!broker.cancelled());
    }

    #[tokio::test]
    async fn cancelling_returns_a_negative_reply_and_notifies_the_worker() {
        let (broker, mut prompts) = broker().await;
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
        let (broker, mut prompts) = broker().await;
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
