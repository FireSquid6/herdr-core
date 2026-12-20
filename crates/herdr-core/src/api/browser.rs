//! Authenticated browser TCP sessions. Browser rendering never runs here.

use super::*;
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};
use tokio::time::timeout;

mod forward;
mod tcp;
pub(crate) use forward::Forwards;
pub(super) use tcp::TunnelRequest;
use tcp::{PROTOCOL, Tunnel};

pub(crate) const FEATURE: &str = "browser_tcp_v1";
pub(crate) const SSH_FEATURE: &str = "browser_ssh_tcp_v1";
pub(crate) const SSH_BRIDGE_ENV: &str = "HC_SSH_BROWSER_BRIDGE";
pub(crate) const SSH_OPT_IN: &str = "HERDR_BROWSER_SSH";
pub(crate) const OPT_IN: &str = "HERDR_BROWSER_TUNNEL";
const MAX_SESSIONS: usize = 8;
const IDLE: Duration = Duration::from_secs(60);

pub(crate) struct Lease {
    owner: String,
    closed: watch::Receiver<()>,
}

impl Lease {
    pub(crate) fn new(closed: watch::Receiver<()>) -> Self {
        Self { owner: crate::platform::random_hex(), closed }
    }
}

type Reply = Result<BrowserResult, RpcError>;
struct Request {
    object: BrowserResult,
    reply: oneshot::Sender<Reply>,
    _in_flight: tokio::sync::OwnedSemaphorePermit,
}

pub(crate) struct Session {
    owner: String,
    requests: mpsc::Sender<Request>,
    slot: Arc<Semaphore>,
}

pub(super) fn validate_session(session: &str) -> Result<(), RpcError> {
    if !is_hex_id(session) {
        return Err(RpcError::invalid_params("session must be 32 lowercase hex digits"));
    }
    Ok(())
}

fn is_hex_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

pub(super) fn destination(
    call: Ctx<'_>,
    on: &str,
    transport: Option<&BrowserTransport>,
    allow_name: bool,
) -> Result<crate::machines::Machine, RpcError> {
    let st = call.lock();
    st.machines
        .iter()
        .find(|m| m.id == on)
        .or_else(|| allow_name.then(|| st.machines.iter().find(|m| m.name == on)).flatten())
        .filter(|m| match transport {
            Some(BrowserTransport::Ssh) => !m.is_network() && !m.via,
            None => m.is_network(),
        })
        .cloned()
        .ok_or_else(|| crate::machines::unknown(&st.machines, on))
}

pub(super) async fn exchange(call: Ctx<'_>, mut p: BrowserParams) -> Reply {
    validate_session(&p.session)?;
    let ssh = p.transport == Some(BrowserTransport::Ssh);
    let conn = call.conn.filter(|conn| conn.browser_lease.is_some());
    if conn.is_none() && !from_afar(call) {
        let machine = destination(call, &p.on, p.transport.as_ref(), !is_hex_id(&p.on))?;
        p.on.clone_from(&machine.id);
        return forward::exchange(call, &machine, p).await;
    }
    let denied = || {
        RpcError::new("denied", "browser tunnel requires an authenticated destination on the selected transport", "")
    };
    let conn = conn.ok_or_else(denied)?;
    let lease = conn.browser_lease.as_ref().filter(|lease| lease.closed.has_changed().is_ok()).ok_or_else(denied)?;
    let paired = call.peer.filter(|peer| peer.trusted() && !peer.restricted());
    if p.on != call.info.id || !(if ssh { !conn.network } else { conn.network && paired.is_some() }) {
        return Err(denied());
    }
    if std::env::var(OPT_IN).as_deref() != Ok("1") || (ssh && std::env::var(SSH_OPT_IN).as_deref() != Ok("1")) {
        return Err(RpcError::new(
            "denied",
            "browser TCP tunnels are disabled on this machine",
            if ssh {
                "set HERDR_BROWSER_TUNNEL=1 and HERDR_BROWSER_SSH=1 on the destination core"
            } else {
                "set HERDR_BROWSER_TUNNEL=1 on the destination core"
            },
        ));
    }

    let opening = p.request.get("op").and_then(Value::as_str) == Some("open");
    let listeners = if opening {
        tcp::check_size(&p.request)?;
        tcp::parse_open(&p.request)?
    } else {
        false
    };
    let owner = &lease.owner;
    let key = (if ssh { owner.clone() } else { String::new() }, p.session);
    let (reply, response) = oneshot::channel();
    {
        let mut st = call.lock();
        if opening {
            if st.browsers.contains_key(&key) {
                return Err(RpcError::new("conflict", "browser tunnel session already open", ""));
            }
            if st.browsers.len() >= MAX_SESSIONS {
                return Err(RpcError::new("unavailable", "browser tunnel session limit reached", "close a session"));
            }
            let (requests, rx) = mpsc::channel(1);
            let mut closed = lease.closed.clone();
            let paired = paired.cloned();
            let core = call.core.clone();
            let entry = key.clone();
            tokio::spawn(async move {
                let last = tokio::select! {
                    biased;
                    _ = closed.changed() => None,
                    () = crate::network::peer_closed(paired.as_ref()) => None,
                    last = serve(listeners, rx) => last,
                };
                core.lock().browsers.remove(&entry);
                if let Some((reply, result)) = last {
                    let _ = reply.send(result);
                }
            });
            st.browsers
                .insert(key.clone(), Session { owner: owner.clone(), requests, slot: Arc::new(Semaphore::new(1)) });
        }
        let session = st.browsers.get(&key).filter(|s| &s.owner == owner).ok_or_else(|| {
            RpcError::new("not_found", "no such browser tunnel session", "open a new session after reconnecting")
        })?;
        let busy = || RpcError::new("conflict", "browser tunnel session busy", "send only one poll at a time");
        let in_flight = session.slot.clone().try_acquire_owned().map_err(|_| busy())?;
        session.requests.try_send(Request { object: p.request, reply, _in_flight: in_flight }).map_err(|_| busy())?;
    }
    response.await.map_err(|_| RpcError::new("unavailable", "browser tunnel lease ended", "open a new session"))?
}

async fn serve(listeners: bool, mut requests: mpsc::Receiver<Request>) -> Option<(oneshot::Sender<Reply>, Reply)> {
    let Request { mut reply, _in_flight, .. } = requests.recv().await?;
    let opened = tokio::select! {
        biased;
        () = reply.closed() => return None,
        opened = async {
            if listeners {
                tcp::listeners().await
            } else {
                Ok(BrowserResult::from_iter([("protocol".into(), PROTOCOL.into())]))
            }
        } => opened,
    };
    if opened.is_err() {
        return Some((reply, opened));
    }
    drop(_in_flight);
    reply.send(opened).ok()?;
    let mut tunnel = Tunnel::default();
    loop {
        let Request { object, mut reply, _in_flight } = timeout(IDLE, requests.recv()).await.ok()??;
        let (terminal, result) = tokio::select! {
            biased;
            () = reply.closed() => return None,
            result = tunnel.exchange(object) => result,
        };
        if terminal || result.is_err() {
            return Some((reply, result));
        }
        drop(_in_flight);
        reply.send(result).ok()?;
    }
}
