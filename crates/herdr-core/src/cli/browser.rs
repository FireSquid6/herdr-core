//! Client of the running app, deliberately independent of the core RPC client.
mod local;
mod stdio;
use crate::platform;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

#[derive(clap::Args, serde::Serialize)]
#[command(after_help = "ls | open URL [--profile ephemeral|workspace] [--place PLACE] [--space SPACE]
attach --pane P --tab T --agent NAME --mode observe|control [--eval] [--sensitive] [--upload]
After approval, supply --pane, --tab and --token (prefer HERDR_BROWSER_PANE/TAB/TOKEN).
tab new URL | detach | history | close | navigate URL | back | forward | reload | stop
snapshot [--annotate] [--output FILE] [--diff FILE] | screenshot [--full-page] [--ref REF] [--annotate] [-o PNG] [--compare PNG]
(inspect|styles|text|html|bounds|highlight|visible|click|dblclick|hover|focus) REF
(fill|type|select) REF VALUE | press KEY [--ref REF] | check REF [--checked true|false] | drag REF TO
scroll DX DY | upload REF PATH | viewport WIDTH HEIGHT | theme THEME | eval EXPRESSION
wait CONDITION [VALUE] [--timeout-ms 5000] | assert CONDITION [VALUE] (zero timeout: check once)
Conditions: visible/hidden REF, text/url/title/response SUBSTRING, no-console-errors, no-failed-requests.
console [--level LEVEL] [--follow] | network [--failed] | response ID | mock URL [--status CODE] [--body BODY] | unmock
replay FILE (run trusted JSONL steps on the current target)
rpc (JSON-RPC browser.OP) | mcp (MCP tools browser_OP); one JSON line per message
Use named flags instead of positional fields, e.g. click --x 20 --y 30.")]
pub(super) struct Args {
    /// Operation listed below.
    #[serde(skip)]
    op: String,
    /// Append this successful authenticated operation to a private JSONL file.
    #[arg(long)]
    #[serde(skip)]
    record: Option<PathBuf>,
    /// Save a screenshot (PNG) or snapshot (JSON) to a new private file.
    #[arg(short, long)]
    #[serde(skip)]
    output: Option<PathBuf>,
    /// Compare snapshot fields with a saved JSON snapshot.
    #[arg(long)]
    #[serde(skip)]
    diff: Option<PathBuf>,
    /// Compare screenshot PNG bytes with a saved file.
    #[arg(long)]
    #[serde(skip)]
    compare: Option<PathBuf>,
    /// Poll console and stream new entries, one JSON line each.
    #[arg(long)]
    #[serde(skip)]
    follow: bool,
    /// Positional operation fields.
    #[serde(skip)]
    #[arg(allow_negative_numbers = true)]
    args: Vec<String>,
    /// Wait or assertion condition.
    #[arg(long)]
    condition: Option<String>,
    /// Wait budget in milliseconds (default 5000).
    #[arg(long)]
    timeout_ms: Option<u64>,
    /// App pane ID (HERDR_BROWSER_PANE).
    #[arg(long)]
    pane: Option<String>,
    /// Browser tab ID (HERDR_BROWSER_TAB).
    #[arg(long)]
    tab: Option<String>,
    /// Private grant (prefer HERDR_BROWSER_TOKEN; argv may be visible).
    #[arg(long)]
    token: Option<String>,
    /// Agent requesting approval.
    #[arg(long)]
    agent: Option<String>,
    /// Attach access: observe or control.
    #[arg(long)]
    mode: Option<String>,
    /// Open, navigate or mock URL.
    #[arg(long)]
    url: Option<String>,
    /// Open placement.
    #[arg(long)]
    place: Option<String>,
    /// Open in this space.
    #[arg(long)]
    space: Option<String>,
    /// Open profile: ephemeral (default) or workspace.
    #[arg(long)]
    profile: Option<String>,
    /// Element reference from snapshot.
    #[arg(long)]
    r#ref: Option<String>,
    /// Input, selection or expected substring.
    #[arg(long)]
    value: Option<String>,
    /// Key to press.
    #[arg(long)]
    key: Option<String>,
    /// Drag destination reference.
    #[arg(long)]
    to: Option<String>,
    /// Absolute upload path.
    #[arg(long)]
    path: Option<String>,
    /// Browser theme.
    #[arg(long)]
    theme: Option<String>,
    /// Script for eval.
    #[arg(long)]
    expression: Option<String>,
    /// Console level filter.
    #[arg(long)]
    level: Option<String>,
    /// Network request ID for response.
    #[arg(long)]
    id: Option<String>,
    /// Mock response body.
    #[arg(long)]
    body: Option<String>,
    /// Pointer X coordinate.
    #[arg(long, allow_negative_numbers = true)]
    x: Option<i64>,
    /// Pointer Y coordinate.
    #[arg(long, allow_negative_numbers = true)]
    y: Option<i64>,
    /// Horizontal scroll delta.
    #[arg(long, allow_negative_numbers = true)]
    dx: Option<i64>,
    /// Vertical scroll delta.
    #[arg(long, allow_negative_numbers = true)]
    dy: Option<i64>,
    /// Viewport width.
    #[arg(long)]
    width: Option<u32>,
    /// Viewport height.
    #[arg(long)]
    height: Option<u32>,
    /// Mock HTTP status.
    #[arg(long)]
    status: Option<u32>,
    #[arg(long)]
    checked: Option<bool>,
    /// Request script execution at attach.
    #[arg(long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    eval: bool,
    /// Request sensitive response access at attach.
    #[arg(long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    sensitive: bool,
    /// Request uploads at attach.
    #[arg(long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    upload: bool,
    /// Capture the entire page.
    #[arg(long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    full_page: bool,
    /// Annotate snapshot or screenshot.
    #[arg(long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    annotate: bool,
    /// Only failed network requests.
    #[arg(long)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    failed: bool,
}

// Required fields first (positional order), then optional named fields.
const OPS: &[(&str, &str, &str)] = &[
    ("wait", "condition value", "timeout_ms"),
    ("assert", "condition value", "timeout_ms"),
    ("ls", "", ""),
    ("open", "url", "place space profile"),
    ("attach", "agent mode", "eval sensitive upload"),
    ("detach", "", ""),
    ("history", "", ""),
    ("close", "", ""),
    ("navigate", "url", ""),
    ("back", "", ""),
    ("forward", "", ""),
    ("reload", "", ""),
    ("stop", "", ""),
    ("snapshot", "", "annotate"),
    ("tab.new", "url", ""),
    ("inspect", "ref", ""),
    ("styles", "ref", ""),
    ("text", "ref", ""),
    ("html", "ref", ""),
    ("bounds", "ref", ""),
    ("highlight", "ref", ""),
    ("visible", "ref", ""),
    ("click", "ref", "x y"),
    ("dblclick", "ref", "x y"),
    ("hover", "ref", "x y"),
    ("fill", "ref value", ""),
    ("type", "ref value", ""),
    ("press", "key", "ref"),
    ("select", "ref value", ""),
    ("check", "ref", "checked"),
    ("scroll", "dx dy", "ref x y"),
    ("drag", "ref to", ""),
    ("focus", "ref", ""),
    ("upload", "ref path", ""),
    ("screenshot", "", "full_page ref annotate"),
    ("viewport", "width height", ""),
    ("theme", "theme", ""),
    ("eval", "expression", ""),
    ("console", "", "level"),
    ("network", "", "failed"),
    ("response", "id", ""),
    ("mock", "url", "status body"),
    ("unmock", "", ""),
];

fn field_type(key: &str) -> &'static str {
    match key {
        "timeout_ms" | "x" | "y" | "dx" | "dy" | "width" | "height" | "status" => "integer",
        "eval" | "sensitive" | "upload" | "checked" | "full_page" | "annotate" | "failed" => "boolean",
        _ => "string",
    }
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

pub(super) fn app_socket() -> Result<PathBuf, String> {
    let home = if let Some(dir) = env("HERDR_APP_HOME") {
        PathBuf::from(dir)
    } else if env("HC_SESSION").as_deref() == Some("herdr-personal") {
        PathBuf::from(env("HOME").ok_or("missing HOME")?).join(".local/share/herdr-personal/app")
    } else {
        let config = env("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| platform::data_dirs().1);
        config.join("herdr-app")
    };
    Ok(home.join("herdr-app.sock"))
}

fn prepare(op: &str, mut fields: Value, args: &[String]) -> Result<Value, String> {
    let (_, required, optional) = OPS.iter().find(|item| item.0 == op).ok_or("unknown browser operation")?;
    let map = fields.as_object_mut().ok_or("expected an object")?;
    let mut positional = args.iter();
    for key in required.split_whitespace() {
        if !map.contains_key(key)
            && let Some(arg) = positional.next()
        {
            let value = if field_type(key) == "integer" {
                json!(arg.parse::<i64>().map_err(|_| "expected an integer")?)
            } else {
                json!(arg)
            };
            map.insert(key.into(), value);
        }
        if key == "ref" && optional.contains("x y") && map.contains_key("x") && map.contains_key("y") {
            continue;
        }
        if key == "value"
            && matches!(map.get("condition").and_then(Value::as_str), Some("no-console-errors" | "no-failed-requests"))
        {
            if map.contains_key(key) {
                return Err("this condition takes no value".into());
            }
            continue;
        }
        if !map.contains_key(key) {
            return Err(format!("missing {key}"));
        }
    }
    if positional.next().is_some() {
        return Err("too many arguments".into());
    }
    for (key, value) in map.iter() {
        if !matches!(key.as_str(), "pane" | "tab" | "token")
            && !required.split_whitespace().chain(optional.split_whitespace()).any(|k| k == key)
        {
            return Err("unexpected browser parameter".into());
        }
        let valid = match field_type(key) {
            "integer" => value.is_i64(),
            "boolean" => value.is_boolean(),
            _ => value.is_string(),
        };
        if !valid {
            return Err(format!("invalid {key}"));
        }
    }
    let inherited = env("HERDR_BROWSER_TOKEN");
    let tokens = [map.get("token").and_then(Value::as_str), inherited.as_deref()];
    for secret in tokens.into_iter().flatten().filter(|s| !s.is_empty()) {
        if map.iter().any(|(key, field)| key != "token" && field.as_str().is_some_and(|text| text.contains(secret))) {
            return Err("refusing to use a browser credential as data".into());
        }
    }
    for key in ["url", "agent", "ref"] {
        if map.get(key).and_then(Value::as_str).is_some_and(|s| s.trim().is_empty()) {
            return Err(format!("missing {key}"));
        }
    }
    if map.contains_key("x") != map.contains_key("y") {
        return Err("provide both x and y".into());
    }
    if op == "open" {
        let profile = map.entry("profile").or_insert(json!("ephemeral"));
        if !matches!(profile.as_str(), Some("ephemeral" | "workspace")) {
            return Err("open supports ephemeral or workspace; attach to a user-opened personal tab".into());
        }
    }
    if op == "attach" && !matches!(map["mode"].as_str(), Some("observe" | "control")) {
        return Err("expected observe or control".into());
    }
    for key in ["pane", "tab", "token"] {
        if matches!(op, "ls" | "open") || (key == "token" && op == "attach") {
            map.remove(key);
            continue;
        }
        let var = format!("HERDR_BROWSER_{}", key.to_uppercase());
        let field = map.entry(key).or_insert_with(|| json!(env(&var)));
        if field.as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err(format!("missing --{key} or {var}"));
        }
    }
    map.insert("op".into(), json!(op));
    Ok(fields)
}

fn redact(value: &mut Value, token: Option<&str>) {
    match value {
        Value::Object(map) => {
            map.remove("token");
            for field in map.values_mut() {
                redact(field, token);
            }
        }
        Value::Array(items) => {
            for field in items {
                redact(field, token);
            }
        }
        Value::String(s) => {
            if let Some(secret) = token
                && s.contains(secret)
            {
                *s = s.replace(secret, "[redacted]");
            }
        }
        _ => {}
    }
}

fn call(request: &Value) -> Result<Value, String> {
    match request["op"].as_str() {
        Some("wait" | "assert") => check(request.clone()),
        // Attach, uploads and remote interactions can all require human approval.
        _ => send(request, Duration::from_secs(90)),
    }
}

fn navigating(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    [
        "page navigated",
        "page not ready",
        "context not ready",
        "context is not ready",
        "execution context was destroyed",
        "cannot find context",
        "no main frame",
    ]
    .iter()
    .any(|state| error.contains(state))
}

fn check(mut request: Value) -> Result<Value, String> {
    let fields = request.as_object_mut().unwrap();
    let condition = fields.remove("condition").unwrap();
    let expected = fields.remove("value").unwrap_or_default();
    let timeout = fields.remove("timeout_ms").unwrap_or(json!(5000));
    let timeout = Duration::from_millis(timeout.as_u64().ok_or("invalid timeout")?);
    let once = request["op"] == "assert" || timeout.is_zero();
    let key = condition.as_str().unwrap();
    match key {
        "visible" | "hidden" => {
            request["op"] = json!("visible");
            request["ref"] = expected.clone();
        }
        "text" | "url" | "title" => request["op"] = json!("snapshot"),
        "response" => request["op"] = json!("network"),
        "no-console-errors" => {
            request["op"] = json!("console");
            request["level"] = json!("error");
        }
        "no-failed-requests" => {
            request["op"] = json!("network");
            request["failed"] = json!(true);
        }
        _ => return Err("unknown browser condition".into()),
    }
    let start = Instant::now();
    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        if !once && remaining.is_zero() {
            return Err(format!("timed out waiting for {key}"));
        }
        let reply = match send(&request, if once { Duration::from_secs(30) } else { remaining }) {
            Ok(reply) => reply,
            Err(error) if !once && navigating(&error) => Value::Null,
            Err(error) => return Err(error),
        };
        let matched = match key {
            "visible" | "hidden" => reply["visible"].as_bool() == Some(key == "visible"),
            "no-console-errors" | "no-failed-requests" => reply["entries"].as_array().is_some_and(Vec::is_empty),
            "response" => reply["entries"].as_array().is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry["status"].is_number()
                        && entry["url"].as_str().is_some_and(|url| url.contains(expected.as_str().unwrap()))
                })
            }),
            _ => reply[key].as_str().is_some_and(|actual| actual.contains(expected.as_str().unwrap())),
        };
        if matched {
            return Ok(json!({"matched":true}));
        }
        if once {
            return Err(format!("{key} assertion failed"));
        }
        std::thread::sleep(Duration::from_millis(200).min(timeout.saturating_sub(start.elapsed())));
    }
}

fn send(request: &Value, timeout: Duration) -> Result<Value, String> {
    let attach = request["op"] == "attach";
    let mut reply = app_call(&json!({"browser":request}), timeout)?;
    if !attach || reply.get("error").is_some() {
        let inherited = env("HERDR_BROWSER_TOKEN");
        redact(&mut reply, request["token"].as_str().or(inherited.as_deref()));
    }
    if let Some(error) = reply.get("error") {
        return Err(error.as_str().unwrap_or("browser operation failed").into());
    }
    Ok(reply)
}

pub(super) fn app_call(request: &Value, timeout: Duration) -> Result<Value, String> {
    let path = app_socket()?;
    let mut stream = platform::browser_socket(&path, timeout)
        .map_err(|err| format!("cannot connect to running app at {}: {err}", path.display()))?;
    writeln!(stream, "{request}").map_err(|err| err.to_string())?;
    let mut line = String::new();
    BufReader::new(stream.take(128 * 1024 * 1024)).read_line(&mut line).map_err(|err| err.to_string())?;
    let reply: Value = serde_json::from_str(&line).map_err(|_| "invalid app response")?;
    if !reply.is_object() || !line.ends_with('\n') {
        return Err("expected an app response object".into());
    }
    Ok(reply)
}

pub(super) fn run(mut args: Args) -> Result<(), String> {
    if args.op == "tab" && args.args.first().is_some_and(|arg| arg == "new") {
        args.op = "tab.new".into();
        args.args.remove(0);
    }
    if (args.output.is_some() && !matches!(args.op.as_str(), "snapshot" | "screenshot"))
        || (args.diff.is_some() && args.op != "snapshot")
        || (args.compare.is_some() && args.op != "screenshot")
    {
        return Err("--output is for screenshot/snapshot, --diff for snapshot, --compare for screenshot".into());
    }
    if args.follow && (args.op != "console" || args.record.is_some()) {
        return Err("--follow requires console without --record".into());
    }
    let mut fields = json!(args);
    fields.as_object_mut().unwrap().retain(|_, value| !value.is_null());
    if args.op == "replay" {
        let result = local::replay(&args, fields)?;
        return writeln!(std::io::stdout(), "{result}").map_err(|err| err.to_string());
    }
    if matches!(args.op.as_str(), "mcp" | "rpc" | "json-rpc") {
        if args.record.is_some()
            || !args.args.is_empty()
            || fields.as_object().unwrap().keys().any(|key| !matches!(key.as_str(), "pane" | "tab" | "token"))
        {
            return Err("stdio accepts only target options".into());
        }
        return stdio::serve(args.op == "mcp", fields);
    }
    let request = prepare(&args.op, fields, &args.args)?;
    if args.follow {
        return local::follow(&request);
    }
    let reply = local::execute(&args, request)?;
    writeln!(std::io::stdout(), "{reply}").map_err(|err| err.to_string())
}
