//! One bounded JSON-lines worker per browser capability, owned by the paired line.

use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::Value;
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

const MAX_SESSIONS: usize = 8;
const MAX_REQUEST: usize = 256 << 10;
const MAX_H264: usize = 4 << 20;
const MAX_REPLY: usize = MAX_H264 + MAX_REQUEST;
const IDLE: Duration = Duration::from_secs(60);
const EXCHANGE: Duration = Duration::from_secs(15);

type Reply = Result<BrowserResult, RpcError>;

struct Request {
    line: Vec<u8>,
    close: bool,
    reply: oneshot::Sender<Reply>,
}

pub(crate) struct Session {
    owner: String,
    requests: mpsc::Sender<Request>,
}

fn unavailable() -> RpcError {
    RpcError::new("unavailable", "browser worker unavailable or invalid reply", "open a new session")
}

async fn forward(call: Ctx<'_>, mut p: BrowserParams) -> Reply {
    let machine = {
        let st = call.lock();
        st.machines
            .iter()
            .find(|m| m.id == p.on)
            .or_else(|| st.machines.iter().find(|m| m.name == p.on))
            .filter(|m| m.is_network())
            .cloned()
            .ok_or_else(|| crate::machines::unknown(&st.machines, &p.on))?
    };
    p.on.clone_from(&machine.id);
    let result = crate::remote::forward(call, &machine, "browser.exchange", json!(p)).await?;
    match result {
        Value::Object(object) => Ok(object),
        _ => Err(unavailable()),
    }
}

pub(super) async fn exchange(call: Ctx<'_>, p: BrowserParams) -> Reply {
    if p.session.len() != 32 || !p.session.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(RpcError::invalid_params("session must be 32 lowercase hex digits"));
    }
    let op = match p.request.get("op").and_then(Value::as_str) {
        Some(op @ ("open" | "poll" | "close")) => op,
        _ => return Err(RpcError::invalid_params("request.op must be open, poll or close")),
    };
    let mut line = serde_json::to_vec(&p.request).expect("JSON object");
    if line.len() > MAX_REQUEST {
        return Err(RpcError::invalid_params("browser request exceeds 256 KiB"));
    }
    if !from_afar(call) {
        return forward(call, p).await;
    }
    let peer = call.peer.filter(|peer| peer.trusted() && !peer.restricted());
    let Some(peer) = peer.filter(|_| p.on == call.info.id) else {
        return Err(RpcError::new("denied", "browser requires a paired destination", ""));
    };
    let owner = peer.grant_key();
    let (reply, response) = oneshot::channel();
    line.push(b'\n');
    {
        let mut st = call.lock();
        if op == "open" {
            if st.browsers.contains_key(&p.session) {
                return Err(RpcError::new("conflict", "browser session already open", ""));
            }
            if st.browsers.len() >= MAX_SESSIONS {
                return Err(RpcError::new("unavailable", "browser session limit reached", "close a session"));
            }
            let (requests, rx) = mpsc::channel(1);
            let closed = peer.closed();
            let core = call.core.clone();
            let session = p.session.clone();
            tokio::spawn(async move {
                let last = tokio::select! {
                    biased;
                    () = closed => None,
                    last = run(rx) => last,
                };
                core.lock().browsers.remove(&session);
                if let Some((reply, result)) = last {
                    let _ = reply.send(result);
                }
            });
            st.browsers.insert(p.session.clone(), Session { owner: owner.clone(), requests });
        }
        let session = st
            .browsers
            .get(&p.session)
            .filter(|s| s.owner == owner)
            .ok_or_else(|| RpcError::new("not_found", "no such browser session", ""))?;
        session
            .requests
            .try_send(Request { line, close: op == "close", reply })
            .map_err(|_| RpcError::new("conflict", "browser session busy", ""))?;
    }
    response.await.map_err(|_| unavailable())?
}

// A timeout or disconnected peer can kill the worker before its own cleanup.
struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = std::fs::remove_dir_all(path) {
                eprintln!("browser scratch cleanup: {error}");
            }
        });
    }
}

async fn run(mut requests: mpsc::Receiver<Request>) -> Option<(oneshot::Sender<Reply>, Reply)> {
    let path = std::path::PathBuf::from(std::env::var_os("HERDR_BROWSER_WORKER")?);
    if !path.is_absolute() {
        return None;
    }
    let dir = std::env::temp_dir().join(format!("hc-browser-{}", crate::platform::random_hex()));
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&dir).ok()?;
    let scratch = Scratch(dir);
    let mut child = Command::new(path)
        .env("TMPDIR", &scratch.0)
        .env("HERDR_BROWSER_WORKER_MODE", "1")
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut input = child.stdin.take()?;
    let mut output = BufReader::new(child.stdout.take()?);
    loop {
        let Request { line, close, mut reply } = tokio::select! {
            request = timeout(IDLE, requests.recv()) => request.ok()??,
            _ = child.wait() => return None,
        };
        let exchange = transact(&mut input, &mut output, &line);
        let result = tokio::select! {
            () = reply.closed() => return None,
            result = timeout(EXCHANGE, exchange) => result.ok().flatten().ok_or_else(unavailable),
        };
        if close || result.is_err() {
            return Some((reply, result));
        }
        reply.send(result).ok()?;
    }
}

async fn transact(input: &mut ChildStdin, output: &mut BufReader<ChildStdout>, line: &[u8]) -> Option<BrowserResult> {
    input.write_all(line).await.ok()?;
    let mut bytes = Vec::new();
    output.take(MAX_REPLY as u64 + 1).read_until(b'\n', &mut bytes).await.ok()?;
    if bytes.last() != Some(&b'\n') {
        return None;
    }
    let object: BrowserResult = serde_json::from_slice(&bytes).ok()?;
    if let Some(data) = object.get("h264") {
        let encoded = data.as_str()?;
        if encoded.len() > MAX_H264 || STANDARD.decode(encoded).is_err() {
            return None;
        }
    }
    Some(object)
}
