//! Paired desktop worker leases.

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
const IDLE: Duration = Duration::from_secs(5);
const EXCHANGE: Duration = Duration::from_secs(15);

type Reply = Result<DesktopResult, RpcError>;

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
    RpcError::new(
        "unavailable",
        "desktop.exchange worker unavailable or invalid reply",
        "check the destination machine runtime",
    )
}

pub(super) async fn exchange(call: Ctx<'_>, mut p: DesktopParams) -> Reply {
    browser::validate_session(&p.session)?;
    let op = match p.request.get("op").and_then(Value::as_str) {
        Some(op @ ("open" | "poll" | "close")) => op,
        _ => return Err(RpcError::invalid_params("request.op must be open, poll or close")),
    };
    let mut line = serde_json::to_vec(&p.request).expect("JSON object");
    if line.len() > MAX_REQUEST {
        return Err(RpcError::invalid_params("desktop request exceeds 256 KiB"));
    }
    if !from_afar(call) && call.conn.is_none_or(|conn| conn.browser_lease.is_none()) {
        let machine = browser::destination(call, &p.on, None, true)?;
        p.on.clone_from(&machine.id);
        let result = crate::remote::forward(call, &machine, "desktop.exchange", json!(p)).await?;
        return match result {
            Value::Object(object) => Ok(object),
            _ => Err(unavailable()),
        };
    }
    let peer =
        call.peer.filter(|peer| p.on == call.info.id && peer.trusted() && !peer.restricted()).ok_or_else(|| {
            RpcError::new("denied", "worker requires an authenticated destination on the selected transport", "")
        })?;
    let owner = peer.grant_key();
    let (reply, response) = oneshot::channel();
    line.push(b'\n');
    {
        let mut st = call.lock();
        if op == "open" {
            if st.desktops.contains_key(&p.session) {
                return Err(RpcError::new("conflict", "worker session already open", ""));
            }
            if st.desktops.len() >= MAX_SESSIONS {
                return Err(RpcError::new("unavailable", "desktop session limit reached", "close a session"));
            }
            let (requests, rx) = mpsc::channel(1);
            let closed = peer.closed();
            let core = call.core.clone();
            let session = p.session.clone();
            let namespace = format!("{}:{owner}", call.info.id);
            tokio::spawn(async move {
                let last = tokio::select! {
                    biased;
                    () = closed => None,
                    last = run(&namespace, &session, rx) => last,
                };
                core.lock().desktops.remove(&session);
                if let Some((reply, result)) = last {
                    let _ = reply.send(result);
                }
            });
            st.desktops.insert(p.session.clone(), Session { owner: owner.clone(), requests });
        }
        let session = st
            .desktops
            .get(&p.session)
            .filter(|s| s.owner == owner)
            .ok_or_else(|| RpcError::new("not_found", "no such desktop session", ""))?;
        session
            .requests
            .try_send(Request { line, close: op == "close", reply })
            .map_err(|_| RpcError::new("conflict", "desktop session busy", ""))?;
    }
    response.await.map_err(|_| unavailable())?
}

struct Scratch(std::path::PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let path = self.0.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(error) = std::fs::remove_dir_all(path) {
                eprintln!("desktop scratch cleanup: {error}");
            }
        });
    }
}

async fn run(
    namespace: &str,
    session: &str,
    mut requests: mpsc::Receiver<Request>,
) -> Option<(oneshot::Sender<Reply>, Reply)> {
    let path = std::path::PathBuf::from(std::env::var_os("HERDR_DESKTOP_WORKER")?);
    if !path.is_absolute() {
        return None;
    }
    let dir = std::env::temp_dir().join(format!("hc-browser-{}", crate::platform::random_hex()));
    crate::platform::create_browser_scratch(&dir).ok()?;
    let scratch = Scratch(dir);
    let mut child = Command::new(path)
        .arg("desktop-worker")
        .env("TMPDIR", &scratch.0)
        .env("HERDR_DESKTOP_NAMESPACE", namespace)
        .env("HERDR_DESKTOP_SESSION", session)
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut input = child.stdin.take()?;
    let mut output = BufReader::new(child.stdout.take()?);
    let exited = child.wait();
    tokio::pin!(exited);
    // Ending a lease drops the connection and held inputs, not the owned desktop.
    loop {
        let Request { line, close, mut reply } = tokio::select! {
            request = timeout(IDLE, requests.recv()) => request.ok()??,
            _ = &mut exited => return None,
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

async fn transact(input: &mut ChildStdin, output: &mut BufReader<ChildStdout>, line: &[u8]) -> Option<DesktopResult> {
    input.write_all(line).await.ok()?;
    let mut bytes = Vec::new();
    output.take(MAX_REPLY as u64 + 1).read_until(b'\n', &mut bytes).await.ok()?;
    if bytes.last() != Some(&b'\n') {
        return None;
    }
    let object: DesktopResult = serde_json::from_slice(&bytes).ok()?;
    if let Some(data) = object.get("h264") {
        let encoded = data.as_str()?;
        if encoded.len() > MAX_H264 || STANDARD.decode(encoded).is_err() {
            return None;
        }
    }
    Some(object)
}
