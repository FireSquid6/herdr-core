use super::*;
use crate::machines::Machine;
use std::collections::HashMap;
use std::sync::Mutex;
use tokio::time::Instant;

const METHOD: &str = "browser.exchange";

/// Per authenticated line, not per machine name. A replacement line cannot send old session data.
#[derive(Default)]
pub(crate) struct Forwards(Mutex<HashMap<String, Option<Instant>>>);

struct InFlight<'a> {
    forwards: &'a Forwards,
    session: &'a str,
    keep: bool,
}

impl Forwards {
    fn begin<'a>(&'a self, session: &'a str, opening: bool) -> Result<InFlight<'a>, RpcError> {
        let mut entries = self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = Instant::now();
        entries.retain(|_, idle| idle.is_none_or(|at| now.duration_since(at) < IDLE));
        match entries.get(session) {
            Some(_) if opening => return Err(RpcError::new("conflict", "browser tunnel session already open", "")),
            Some(None) => {
                return Err(RpcError::new("conflict", "browser tunnel session busy", "send only one poll at a time"));
            }
            None if !opening => {
                return Err(RpcError::new("not_found", "no browser tunnel session on this line", "open a new session"));
            }
            None if entries.len() >= MAX_SESSIONS => {
                return Err(RpcError::new("unavailable", "browser tunnel session limit reached", "close a session"));
            }
            _ => {}
        }
        entries.insert(session.to_owned(), None);
        Ok(InFlight { forwards: self, session, keep: false })
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        let mut entries = self.forwards.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.keep {
            entries.insert(self.session.to_owned(), Some(Instant::now()));
        } else {
            entries.remove(self.session);
        }
    }
}

pub(super) async fn exchange(call: Ctx<'_>, machine: &Machine, params: BrowserParams) -> Reply {
    let op = params.request.get("op").and_then(Value::as_str).unwrap_or_default();
    let size = tcp::check_size(&params.request);
    let listeners = if op == "open" {
        size.clone()?;
        tcp::parse_open(&params.request)?
    } else {
        false
    };
    let invalid = size.err().or_else(|| {
        (!matches!(op, "open" | "poll" | "close"))
            .then(|| RpcError::invalid_params("request.op must be open, poll or close"))
    });
    let (line, deadline) = crate::remote::browser_line(call, machine).await?;
    let mut flight = match line.browser_forwards.begin(&params.session, op == "open") {
        Ok(flight) => flight,
        Err(error) => return Err(invalid.unwrap_or(error)),
    };
    let close = || {
        line.call(
            &machine.name,
            METHOD,
            json!({
                "on": params.on, "transport": params.transport, "session": params.session, "request": {"op":"close"}
            }),
            deadline,
        )
    };
    if let Some(error) = invalid {
        let _ = close().await;
        return Err(error);
    }
    let raw = line.call(&machine.name, METHOD, json!(params), deadline).await?;
    let reply = tcp::check_reply(op, listeners, raw);
    if reply.is_err() {
        let _ = close().await;
    }
    flight.keep = reply.is_ok() && op != "close";
    reply
}
