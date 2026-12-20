use super::{BrowserResult, Reply, RpcError, Value, json};
use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::future::{Future, poll_fn};
use std::io;
use std::net::ToSocketAddrs;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::time::timeout;

#[cfg(test)]
mod tests;

pub(super) const PROTOCOL: &str = "tcp-v1";
pub(super) const MAX_JSON: usize = 240 << 10;
const MAX_EVENTS: usize = 128;
const MAX_STREAMS: usize = 32;
const CHUNK: usize = 32 << 10;
const WINDOW: usize = 128 << 10;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_WAIT: Duration = Duration::from_millis(100);
// Five full base64 chunks still leave room for every control event in a batch.
const DATA_PER_REPLY: usize = 5;
static DNS_SLOTS: Semaphore = Semaphore::const_new(MAX_STREAMS);

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::api) enum TunnelRequest {
    Open {
        protocol: Protocol,
        #[serde(default)]
        listeners: bool,
    },
    Poll {
        #[schemars(length(max = 128))]
        events: Vec<ClientEvent>,
    },
    Close {},
}

#[derive(Deserialize, JsonSchema)]
pub(in crate::api) enum Protocol {
    #[serde(rename = "tcp-v1")]
    TcpV1,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::api) enum ClientEvent {
    Open { id: NonZeroU32, host: String, port: u16 },
    Data { id: NonZeroU32, data: String },
    Credit { id: NonZeroU32, bytes: NonZeroU32 },
    Eof { id: NonZeroU32 },
    Reset { id: NonZeroU32 },
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum ServerEvent {
    Ready { id: NonZeroU32 },
    Data { id: NonZeroU32, data: String },
    Credit { id: NonZeroU32, bytes: NonZeroU32 },
    Eof { id: NonZeroU32 },
    Reset { id: NonZeroU32 },
}

fn invalid() -> RpcError {
    RpcError::invalid_params("invalid browser tcp-v1 request or stream event")
}

fn object(value: Value) -> BrowserResult {
    value.as_object().expect("JSON object").clone()
}

pub(super) fn check_size(object: &BrowserResult) -> Result<(), RpcError> {
    if serde_json::to_vec(object).expect("JSON object").len() > MAX_JSON {
        return Err(RpcError::invalid_params("browser tunnel request exceeds 240 KiB"));
    }
    Ok(())
}

pub(super) fn parse_open(object: &BrowserResult) -> Result<bool, RpcError> {
    match serde_json::from_value(Value::Object(object.clone())) {
        Ok(TunnelRequest::Open { protocol: Protocol::TcpV1, listeners }) => Ok(listeners),
        _ => Err(RpcError::invalid_params("browser open requires protocol tcp-v1 and optional boolean listeners")),
    }
}

pub(super) fn check_reply(op: &str, listeners: bool, reply: Value) -> Reply {
    let invalid =
        || RpcError::new("unavailable", "invalid browser tcp-v1 reply from destination", "open a new session");
    let object = reply.as_object().ok_or_else(invalid)?;
    if serde_json::to_vec(object).expect("JSON object").len() > MAX_JSON {
        return Err(invalid());
    }
    let valid = match op {
        "open" if listeners => object.len() == 2 && reply["protocol"] == PROTOCOL && reply["listeners"].is_string(),
        "open" => object.len() == 1 && reply["protocol"] == PROTOCOL,
        "poll" => {
            object.len() == 1
                && reply["events"].as_array().is_some_and(|events| {
                    events.len() <= MAX_EVENTS
                        && events.iter().all(|event| match serde_json::from_value(event.clone()) {
                            Ok(ServerEvent::Data { data, .. }) => decode(&data).is_ok(),
                            Ok(ServerEvent::Credit { bytes, .. }) => bytes.get() as usize <= WINDOW,
                            Ok(_) => true,
                            Err(_) => false,
                        })
                })
        }
        "close" => object.is_empty(),
        _ => false,
    };
    if !valid {
        return Err(invalid());
    }
    Ok(object.clone())
}

pub(super) async fn listeners() -> Reply {
    let unavailable =
        || RpcError::new("unavailable", "cannot read TCP listeners on destination", "check that ss is available");
    let mut child = tokio::process::Command::new("ss")
        .args(["-H", "-ltnp"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| unavailable())?;
    let mut output = child.stdout.take().expect("piped stdout").take(MAX_JSON as u64);
    let mut bytes = Vec::new();
    timeout(CONNECT_TIMEOUT, async {
        output.read_to_end(&mut bytes).await?;
        if bytes.len() < MAX_JSON && !child.wait().await?.success() {
            return Err(io::Error::other("ss failed"));
        }
        Ok(())
    })
    .await
    .map_err(|_| unavailable())?
    .map_err(|_| unavailable())?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    let reply = json!({"protocol": PROTOCOL, "listeners": text});
    let excess = reply.to_string().len().saturating_sub(MAX_JSON);
    if excess == 0 {
        return Ok(object(reply));
    }
    text.truncate(text.floor_char_boundary(text.len().saturating_sub(excess)));
    Ok(object(json!({"protocol": PROTOCOL, "listeners": text})))
}

fn decode(data: &str) -> Result<Vec<u8>, RpcError> {
    if data.is_empty() || data.len() > CHUNK.div_ceil(3) * 4 {
        return Err(invalid());
    }
    let bytes = STANDARD.decode(data).map_err(|_| invalid())?;
    if bytes.len() > CHUNK {
        return Err(invalid());
    }
    Ok(bytes)
}

#[derive(Default)]
pub(super) struct Tunnel {
    streams: VecDeque<Stream>,
    last_id: u32,
}

struct Stream {
    id: NonZeroU32,
    socket: Socket,
    writing: VecDeque<u8>,
    read_credit: usize,
    client_eof: bool,
    read_eof: bool,
    write_eof: bool,
}

type Connect = Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>>;

enum Socket {
    Opening(Connect),
    Ready(TcpStream),
}

async fn connect(host: String, port: u16) -> io::Result<TcpStream> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return TcpStream::connect((ip, port)).await;
    }
    // System DNS can outlive cancellation; keep its slot until getaddrinfo actually returns.
    let slot = DNS_SLOTS.acquire().await.expect("DNS slots never close");
    let addrs = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        (host.as_str(), port).to_socket_addrs().map(|addrs| addrs.collect::<Vec<_>>())
    })
    .await??;
    TcpStream::connect(addrs.as_slice()).await
}

impl Tunnel {
    pub(super) async fn exchange(&mut self, object: BrowserResult) -> (bool, Reply) {
        if let Err(error) = check_size(&object) {
            return (true, Err(error));
        }
        match serde_json::from_value(Value::Object(object)) {
            Ok(TunnelRequest::Close {}) => (true, Ok(BrowserResult::new())),
            Ok(TunnelRequest::Poll { events }) if events.len() <= MAX_EVENTS => (false, self.poll(events).await),
            _ => (true, Err(invalid())),
        }
    }

    async fn poll(&mut self, incoming: Vec<ClientEvent>) -> Reply {
        let immediate = !incoming.is_empty();
        let mut events = Vec::new();
        for event in incoming {
            self.apply(event, &mut events)?;
        }
        let _ = timeout(
            POLL_WAIT,
            poll_fn(|cx| {
                self.pump(cx, &mut events);
                if immediate || !events.is_empty() { Poll::Ready(()) } else { Poll::Pending }
            }),
        )
        .await;
        Ok(object(json!({"events": events})))
    }

    fn apply(&mut self, event: ClientEvent, outgoing: &mut Vec<ServerEvent>) -> Result<(), RpcError> {
        let (id, bytes) = match event {
            ClientEvent::Open { id, host, port } => {
                if id.get() <= self.last_id || !valid_host(&host) || port == 0 {
                    return Err(invalid());
                }
                self.last_id = id.get();
                if self.streams.len() == MAX_STREAMS {
                    outgoing.push(ServerEvent::Reset { id });
                } else {
                    self.streams.push_back(Stream::new(id, host, port));
                }
                return Ok(());
            }
            ClientEvent::Data { id, ref data } => (id, decode(data)?),
            ClientEvent::Credit { id, bytes } if bytes.get() as usize <= WINDOW => (id, Vec::new()),
            ClientEvent::Eof { id } | ClientEvent::Reset { id } => (id, Vec::new()),
            ClientEvent::Credit { .. } => return Err(invalid()),
        };
        if id.get() > self.last_id {
            return Err(invalid());
        }
        let Some(index) = self.streams.iter().position(|stream| stream.id == id) else {
            return Ok(()); // Late traffic crossed a reset or completed half-close.
        };
        if matches!(event, ClientEvent::Reset { .. }) {
            self.streams.swap_remove_back(index);
            return Ok(());
        }
        self.streams[index].receive(event, bytes)
    }

    fn pump(&mut self, cx: &mut Context<'_>, events: &mut Vec<ServerEvent>) {
        let mut data_left = DATA_PER_REPLY;
        loop {
            let before = data_left;
            self.streams.retain_mut(|stream| {
                if events.len() > MAX_EVENTS - 2 {
                    return true;
                }
                match stream.pump(cx, events, &mut data_left) {
                    Ok(retire) => !retire,
                    Err(_) => {
                        events.push(ServerEvent::Reset { id: stream.id });
                        false
                    }
                }
            });
            if data_left == before {
                return;
            }
            if self.streams.len() > 1 {
                self.streams.rotate_left(1);
            }
            if data_left == 0 {
                return;
            }
        }
    }
}

fn valid_host(host: &str) -> bool {
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let dns = host.strip_suffix('.').unwrap_or(host);
    dns.len() <= 253
        && dns.split('.').all(|label| {
            let bytes = label.as_bytes();
            bytes.len() <= 63
                && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
                && bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        })
}

impl Stream {
    fn new(id: NonZeroU32, host: String, port: u16) -> Self {
        let connect = timeout(CONNECT_TIMEOUT, connect(host, port));
        Self {
            id,
            socket: Socket::Opening(Box::pin(async { connect.await? })),
            writing: VecDeque::new(),
            read_credit: WINDOW,
            client_eof: false,
            read_eof: false,
            write_eof: false,
        }
    }

    fn receive(&mut self, event: ClientEvent, bytes: Vec<u8>) -> Result<(), RpcError> {
        if !matches!(self.socket, Socket::Ready(_)) {
            return Err(invalid());
        }
        match event {
            ClientEvent::Data { .. } if !self.client_eof && self.writing.len() + bytes.len() <= WINDOW => {
                self.writing.extend(bytes);
            }
            ClientEvent::Credit { bytes, .. } if self.read_credit + bytes.get() as usize <= WINDOW => {
                self.read_credit += bytes.get() as usize;
            }
            ClientEvent::Eof { .. } if !self.client_eof => self.client_eof = true,
            _ => return Err(invalid()),
        }
        Ok(())
    }

    fn pump(&mut self, cx: &mut Context<'_>, events: &mut Vec<ServerEvent>, data_left: &mut usize) -> io::Result<bool> {
        let socket = match &mut self.socket {
            Socket::Opening(connect) => {
                if let Poll::Ready(socket) = connect.as_mut().poll(cx) {
                    self.socket = Socket::Ready(socket?);
                    events.push(ServerEvent::Ready { id: self.id });
                }
                return Ok(false);
            }
            Socket::Ready(socket) => socket,
        };
        if !self.writing.is_empty()
            && let Poll::Ready(written) = Pin::new(&mut *socket).poll_write(cx, self.writing.as_slices().0)
        {
            let written = written?;
            let bytes = NonZeroU32::new(written as u32).ok_or(io::ErrorKind::WriteZero)?;
            self.writing.drain(..written);
            events.push(ServerEvent::Credit { id: self.id, bytes });
        }
        if self.client_eof
            && self.writing.is_empty()
            && !self.write_eof
            && let Poll::Ready(shutdown) = Pin::new(&mut *socket).poll_shutdown(cx)
        {
            shutdown?;
            self.write_eof = true;
        }
        if !self.read_eof && self.read_credit > 0 && *data_left > 0 {
            let mut bytes = [0; CHUNK];
            let mut output = ReadBuf::new(&mut bytes[..self.read_credit.min(CHUNK)]);
            if let Poll::Ready(result) = Pin::new(socket).poll_read(cx, &mut output) {
                result?;
                let data = output.filled();
                if data.is_empty() {
                    self.read_eof = true;
                    events.push(ServerEvent::Eof { id: self.id });
                } else {
                    self.read_credit -= data.len();
                    *data_left -= 1;
                    events.push(ServerEvent::Data { id: self.id, data: STANDARD.encode(data) });
                }
            }
        }
        Ok(self.read_eof && self.write_eof)
    }
}
