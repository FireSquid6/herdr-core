//! Line-delimited JSON-RPC and MCP. No filesystem helpers on this interface.
use super::{OPS, call, field_type, prepare};
use crate::rpc::{RpcError, response};
use serde_json::{Value, json};
use std::io::{BufRead, Write};

fn tools() -> Value {
    let mut tools = Vec::new();
    for &(op, required, optional) in OPS {
        let mut properties = json!({});
        for field in required.split_whitespace().chain(optional.split_whitespace()) {
            properties[field] = json!({"type":field_type(field)});
        }
        if !matches!(op, "ls" | "open") {
            for field in ["pane", "tab", "token"] {
                if field != "token" || op != "attach" {
                    properties[field] =
                        json!({"type":"string","description":"Defaults to the matching HERDR_BROWSER_* setting"});
                }
            }
        }
        if matches!(op, "wait" | "assert") {
            properties["condition"]["enum"] = json!([
                "visible",
                "hidden",
                "text",
                "url",
                "title",
                "response",
                "no-console-errors",
                "no-failed-requests"
            ]);
            properties["value"]["description"] = json!("Required except for no-console-errors and no-failed-requests");
        }
        if op == "open" {
            properties["profile"]["enum"] = json!(["ephemeral", "workspace"]);
        }
        if op == "attach" {
            properties["mode"]["enum"] = json!(["observe", "control"]);
        }
        let required: Vec<_> = required
            .split_whitespace()
            .filter(|key| match *key {
                "ref" => !optional.contains("x y"),
                "value" => !matches!(op, "wait" | "assert"),
                _ => true,
            })
            .collect();
        let description = match op {
            "attach" => "Request human approval for one tab. Keep the returned token private.".to_string(),
            "open" => "Open a URL in an ephemeral (default) or workspace profile.".to_string(),
            _ => format!("Browser {op} in the running Herdr app"),
        };
        tools.push(json!({"name":format!("browser_{op}").replace('.',"_"),"description":description,
            "inputSchema":{"type":"object","properties":properties,"required":required,"additionalProperties":false}}));
    }
    json!({"tools":tools})
}

fn dispatch(method: &str, mut params: Value, mcp: bool, defaults: &Value) -> Result<Value, RpcError> {
    if mcp {
        match method {
            "initialize" => {
                let supported = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
                let version =
                    params["protocolVersion"].as_str().filter(|v| supported.contains(v)).unwrap_or("2025-06-18");
                return Ok(json!({
                    "protocolVersion":version,
                    "capabilities":{"tools":{}},
                    "serverInfo":{"name":"hc-browser","version":env!("CARGO_PKG_VERSION")}
                }));
            }
            "ping" => return Ok(json!({})),
            "tools/list" => return Ok(tools()),
            "tools/call" => {}
            _ => return Err(RpcError::unknown_method("unsupported MCP method")),
        }
    }
    let (op, mut fields) = if mcp {
        let name = params["name"]
            .as_str()
            .and_then(|name| name.strip_prefix("browser_"))
            .ok_or_else(|| RpcError::invalid_params("expected browser tool"))?;
        let op = if name == "tab_new" { "tab.new" } else { name };
        (op, params.get("arguments").cloned().unwrap_or_else(|| json!({})))
    } else {
        (method.strip_prefix("browser.").unwrap_or(method), params.take())
    };
    if !OPS.iter().any(|item| item.0 == op) {
        return Err(RpcError::unknown_method("unsupported browser operation"));
    }
    let map = fields.as_object_mut().ok_or_else(|| RpcError::invalid_params("expected object arguments"))?;
    for (key, value) in defaults.as_object().unwrap() {
        map.entry(key).or_insert_with(|| value.clone());
    }
    let result = prepare(op, fields, &[])
        .map_err(RpcError::invalid_params)
        .and_then(|request| call(&request).map_err(|err| RpcError::new("browser", err, "")));
    if !mcp {
        return result;
    }
    Ok(match result {
        Ok(data) if op == "screenshot" => {
            json!({"content":[{"type":"image","data":data["data"],"mimeType":"image/png"}]})
        }
        Ok(data) => json!({"content":[{"type":"text","text":data.to_string()}],"structuredContent":data}),
        Err(err) => json!({"isError":true,"content":[{"type":"text","text":err.message}]}),
    })
}

fn handle(line: &str, mcp: bool, defaults: &Value) -> Option<Value> {
    let Ok(mut message) = serde_json::from_str::<Value>(line) else {
        return Some(response(Value::Null, Err(RpcError::parse_error("invalid JSON"))));
    };
    let id = message.get("id").cloned();
    let params = message.get_mut("params").map(Value::take).unwrap_or_else(|| json!({}));
    let Some(method) = message["method"].as_str().filter(|_| message["jsonrpc"] == "2.0") else {
        return Some(response(Value::Null, Err(RpcError::invalid_request("expected JSON-RPC 2.0 request"))));
    };
    let id = id?;
    Some(response(id, dispatch(method, params, mcp, defaults)))
}

pub(super) fn serve(mcp: bool, defaults: Value) -> Result<(), String> {
    let mut out = std::io::stdout().lock();
    for line in std::io::stdin().lock().lines() {
        if let Some(reply) = handle(&line.map_err(|err| err.to_string())?, mcp, &defaults) {
            writeln!(out, "{reply}").and_then(|_| out.flush()).map_err(|err| err.to_string())?;
        }
    }
    Ok(())
}
