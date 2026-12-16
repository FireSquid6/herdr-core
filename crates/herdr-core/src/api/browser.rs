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
const BROWSER_IDLE: Duration = Duration::from_secs(60);
const DESKTOP_IDLE: Duration = Duration::from_secs(5);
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

#[derive(Clone, Copy, PartialEq)]
enum Worker {
    Browser,
    Desktop,
}

impl Worker {
    fn method(self) -> &'static str {
        match self {
            Self::Browser => "browser.exchange",
            Self::Desktop => "desktop.exchange",
        }
    }

    fn executable(self) -> &'static str {
        match self {
            Self::Browser => "HERDR_BROWSER_WORKER",
            Self::Desktop => "HERDR_DESKTOP_WORKER",
        }
    }

    fn unavailable(self) -> RpcError {
        RpcError::new(
            "unavailable",
            format!("{} worker unavailable or invalid reply", self.method()),
            "check the paired machine runtime",
        )
    }
}

async fn forward(worker: Worker, call: Ctx<'_>, mut p: BrowserParams) -> Reply {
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
    let result = crate::remote::forward(call, &machine, worker.method(), json!(p)).await?;
    match result {
        Value::Object(object) => Ok(object),
        _ => Err(worker.unavailable()),
    }
}

pub(super) async fn exchange(call: Ctx<'_>, p: BrowserParams) -> Reply {
    route(Worker::Browser, call, p).await
}

pub(super) async fn desktop(call: Ctx<'_>, p: DesktopParams) -> Reply {
    route(Worker::Desktop, call, BrowserParams { on: p.on, session: p.session, request: p.request }).await
}

async fn route(worker: Worker, call: Ctx<'_>, p: BrowserParams) -> Reply {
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
        return forward(worker, call, p).await;
    }
    let peer = call.peer.filter(|peer| peer.trusted() && !peer.restricted());
    let Some(peer) = peer.filter(|_| p.on == call.info.id) else {
        return Err(RpcError::new("denied", "worker requires a paired destination", ""));
    };
    let owner = peer.grant_key();
    let namespace = format!("{}:{owner}", call.info.id);
    let key = format!("{}:{}", worker.method(), p.session);
    let (reply, response) = oneshot::channel();
    line.push(b'\n');
    {
        let mut st = call.lock();
        if op == "open" {
            if st.browsers.contains_key(&key) {
                return Err(RpcError::new("conflict", "worker session already open", ""));
            }
            if st.browsers.len() >= MAX_SESSIONS {
                return Err(RpcError::new("unavailable", "browser session limit reached", "close a session"));
            }
            let (requests, rx) = mpsc::channel(1);
            let closed = peer.closed();
            let core = call.core.clone();
            let entry = key.clone();
            tokio::spawn(async move {
                let last = tokio::select! {
                    biased;
                    () = closed => None,
                    last = run(worker, &namespace, &p.session, rx) => last,
                };
                core.lock().browsers.remove(&entry);
                if let Some((reply, result)) = last {
                    let _ = reply.send(result);
                }
            });
            st.browsers.insert(key.clone(), Session { owner: owner.clone(), requests });
        }
        let session = st
            .browsers
            .get(&key)
            .filter(|s| s.owner == owner)
            .ok_or_else(|| RpcError::new("not_found", "no such browser session", ""))?;
        session
            .requests
            .try_send(Request { line, close: op == "close", reply })
            .map_err(|_| RpcError::new("conflict", "browser session busy", ""))?;
    }
    response.await.map_err(|_| worker.unavailable())?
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

async fn run(
    worker: Worker,
    namespace: &str,
    session: &str,
    mut requests: mpsc::Receiver<Request>,
) -> Option<(oneshot::Sender<Reply>, Reply)> {
    let path = std::path::PathBuf::from(std::env::var_os(worker.executable())?);
    if !path.is_absolute() {
        return None;
    }
    let dir = std::env::temp_dir().join(format!("hc-browser-{}", crate::platform::random_hex()));
    crate::platform::create_browser_scratch(&dir).ok()?;
    let scratch = Scratch(dir);
    let mut command = Command::new(path);
    command.env("TMPDIR", &scratch.0);
    match worker {
        Worker::Browser => {
            command.env("HERDR_BROWSER_WORKER_MODE", "1");
        }
        Worker::Desktop => {
            command
                .arg("desktop-worker")
                .env("HERDR_DESKTOP_NAMESPACE", namespace)
                .env("HERDR_DESKTOP_SESSION", session);
        }
    }
    let mut child =
        command.kill_on_drop(true).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut input = child.stdin.take()?;
    let mut output = BufReader::new(child.stdout.take()?);
    // Ending a desktop lease drops the control connection and its held inputs,
    // not the owned desktop. A crashed viewer can leave its core connection online.
    let idle = if worker == Worker::Desktop { DESKTOP_IDLE } else { BROWSER_IDLE };
    loop {
        let Request { line, close, mut reply } = tokio::select! {
            request = timeout(idle, requests.recv()) => request.ok()??,
            _ = child.wait() => return None,
        };
        let exchange = transact(&mut input, &mut output, &line);
        let result = tokio::select! {
            () = reply.closed() => return None,
            result = timeout(EXCHANGE, exchange) => result.ok().flatten().ok_or_else(|| worker.unavailable()),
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
