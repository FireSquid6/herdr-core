//! CLI-only filesystem and streaming operations. Never exposed over stdio RPC.
use super::{Args, call, prepare};
use crate::platform;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::io::Write;

pub(super) fn execute(args: &Args, mut request: Value) -> Result<Value, String> {
    let mut recording = if let Some(path) = &args.record {
        if request.get("token").is_none() {
            return Err("record requires an authenticated operation".into());
        }
        Some(platform::append_recording(path).map_err(|err| err.to_string())?)
    } else {
        None
    };
    let reply = call(&request)?;
    if let Some(file) = &mut recording {
        let fields = request.as_object_mut().unwrap();
        for key in ["pane", "tab", "token"] {
            fields.remove(key);
        }
        file.write_all(format!("{request}\n").as_bytes())
            .map_err(|err| format!("operation succeeded but recording failed: {err}"))?;
    }
    if args.output.is_none() && args.diff.is_none() && args.compare.is_none() {
        return Ok(reply);
    }
    artifact(args, reply)
}

pub(super) fn replay(args: &Args, target: Value) -> Result<Value, String> {
    let [path] = args.args.as_slice() else {
        return Err("expected replay FILE".into());
    };
    if args.record.is_some()
        || target.as_object().unwrap().keys().any(|key| !matches!(key.as_str(), "pane" | "tab" | "token"))
    {
        return Err("replay accepts only target options".into());
    }
    let target = prepare("snapshot", target, &[])?;
    let steps = std::fs::read_to_string(path).map_err(|err| err.to_string())?;
    let mut replayed = 0;
    for line in steps.lines() {
        let mut step: Value = serde_json::from_str(line).map_err(|_| "invalid recording line")?;
        let fields = step.as_object_mut().ok_or("expected a recording object")?;
        let op = fields.remove("op").ok_or("missing recording operation")?;
        let op = op.as_str().ok_or("invalid recording operation")?;
        if matches!(op, "ls" | "open" | "attach") {
            return Err("cannot replay unauthenticated operations".into());
        }
        for key in ["pane", "tab", "token"] {
            if fields.insert(key.into(), target[key].clone()).is_some() {
                return Err("recording cannot specify a target or credential".into());
            }
        }
        call(&prepare(op, step, &[])?)?;
        replayed += 1;
    }
    Ok(json!({"replayed":replayed}))
}

// A changed label shouldn't require sending the whole element catalog twice.
fn element_changes(before: &Value, after: &Value) -> Option<Value> {
    fn index(elements: &Value) -> Option<std::collections::BTreeMap<&str, &Value>> {
        elements.as_array()?.iter().map(|item| Some((item["ref"].as_str()?, item))).collect()
    }
    let previous = index(before)?;
    let current = index(after)?;
    let removed: Vec<_> = previous.keys().filter(|id| !current.contains_key(**id)).collect();
    let updated: Vec<_> =
        current.iter().filter_map(|(id, item)| (previous.get(id) != Some(item)).then_some(item)).collect();
    let mut delta = json!({"removed":removed,"updated":updated});
    if removed.is_empty() && updated.is_empty() {
        delta["order"] = json!(after.as_array()?.iter().map(|row| &row["ref"]).collect::<Vec<_>>());
    }
    Some(delta)
}

#[test]
fn snapshot_delta_only_returns_changed_elements() {
    let before = json!([{"ref":"a"},{"ref":"b"},{"ref":"c"}]);
    let after = json!([{"ref":"a"},{"ref":"b","checked":true}]);
    assert_eq!(element_changes(&before, &after), Some(json!({"removed":["c"],"updated":[after[1]]})));
}

fn artifact(args: &Args, reply: Value) -> Result<Value, String> {
    let bytes = if args.op == "screenshot" {
        let data = reply["data"].as_str().ok_or("missing screenshot data")?;
        let png = STANDARD.decode(data).map_err(|_| "invalid screenshot encoding")?;
        if !png.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("expected PNG screenshot".into());
        }
        png
    } else {
        reply.to_string().into_bytes()
    };
    let mut result = json!({});
    if let Some(path) = &args.compare {
        let baseline = std::fs::read(path).map_err(|err| err.to_string())?;
        result["equal"] = json!(baseline == bytes);
    }
    if let Some(path) = &args.diff {
        let baseline = std::fs::read(path).map_err(|err| err.to_string())?;
        let before: serde_json::Map<String, Value> =
            serde_json::from_slice(&baseline).map_err(|_| "invalid snapshot baseline")?;
        let after = reply.as_object().unwrap();
        let mut changes = json!({});
        for key in before.keys().chain(after.keys()) {
            if before.get(key) != after.get(key) {
                if key == "elements"
                    && let (Some(old), Some(new)) = (before.get(key), after.get(key))
                    && let Some(delta) = element_changes(old, new)
                {
                    changes[key] = delta;
                } else {
                    changes[key] = json!({"before":before.get(key),"after":after.get(key)});
                }
            }
        }
        result["equal"] = json!(before == *after);
        result["changes"] = changes;
    }
    if let Some(path) = &args.output {
        platform::private_file(path).and_then(|mut file| file.write_all(&bytes)).map_err(|err| err.to_string())?;
        result["bytes"] = json!(bytes.len());
    }
    Ok(result)
}

pub(super) fn follow(request: &Value) -> Result<(), String> {
    let mut previous = std::collections::HashSet::new();
    let mut out = std::io::stdout().lock();
    loop {
        let reply = call(request)?;
        let entries = reply["entries"].as_array().ok_or("missing console entries")?;
        let mut current = std::collections::HashSet::new();
        for entry in entries {
            let id = entry.get("id").unwrap_or(entry);
            if current.insert(id.clone()) && !previous.contains(id) {
                writeln!(out, "{entry}").map_err(|err| err.to_string())?;
            }
        }
        previous = current;
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}
