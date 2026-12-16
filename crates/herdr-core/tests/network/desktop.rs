//! Opt-in Linux smoke with a real app worker and pinned ADM, through a scratch paired link.
mod viewer;
use super::{HostedRelay, MockCloud, TestRuntime, join_via_stdin, wait_connected};
use crate::common::{Session, wait_until};
use iroh::SecretKey;
use serde_json::{Value, json};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

struct Workspace<'a> {
    from: &'a Session,
    key: String,
}

impl Workspace<'_> {
    fn rpc(&self, op: &str, action: &str, params: Value) -> Value {
        self.from.connect().call(
            1,
            "desktop.exchange",
            json!({
                "on":"desktop", "session":self.key, "request":{"op":op,"action":action,"params":params}
            }),
        )
    }

    fn call(&self, op: &str, action: &str, params: Value) -> Value {
        let reply = self.rpc(op, action, params);
        assert!(reply.get("error").is_none() && reply["result"].get("error").is_none(), "{reply}");
        reply["result"].clone()
    }
}

impl Drop for Workspace<'_> {
    fn drop(&mut self) {
        let _ = self.rpc("poll", "close", Value::Null);
        let _ = self.rpc("close", "disconnect", Value::Null);
    }
}

#[test]
#[ignore = "needs local Herdr app and ADM Linux binaries in HERDR_DESKTOP_E2E_APP and HERDR_ADM"]
fn real_desktop_worker_stream_input_and_resume() {
    let app = std::fs::canonicalize(PathBuf::from(std::env::var_os("HERDR_DESKTOP_E2E_APP").unwrap())).unwrap();
    let adm = std::fs::canonicalize(PathBuf::from(std::env::var_os("HERDR_ADM").unwrap())).unwrap();
    let runtime = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&runtime.handle(), signer.public());
    let cloud = MockCloud::start(&runtime.handle(), relay.url.clone(), signer);
    let from = Session::new();
    let mut desktop = Session::new();
    symlink(&app, desktop.root.join("app")).unwrap();
    symlink(&adm, desktop.root.join("adm")).unwrap();
    let worker = desktop.root.join("desktop-worker");
    std::fs::write(
        &worker,
        "#!/bin/sh\nbase=$(dirname -- \"$0\")\nexport HERDR_ADM=\"$base/adm\"\nexec \"$base/app\" \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
    desktop.env.push(("HERDR_DESKTOP_WORKER".into(), worker.display().to_string()));
    from.json(&["login", "--cloud", &cloud.url, "--name", "viewer"]);
    wait_until("viewer connected", || from.json(&["network", "status"])["sync_state"] == "connected");
    let invite = from.json(&["invite", "--no-admin"]);
    join_via_stdin(&desktop, invite["token"].as_str().unwrap(), "desktop");
    wait_connected(&from, "desktop");
    let workspace = Workspace { from: &from, key: super::random_hex::<16>() };
    let size = json!({"width":800,"height":500});
    let info = workspace.call("open", "create", size.clone());
    assert_eq!(info["status"], "running");
    assert_eq!(info["width"], 800);
    assert!(info.get("directory").is_none());
    workspace.call("poll", "visible", json!({"show":true}));
    wait_until("paired display frame", || {
        workspace.call("poll", "frame", Value::Null)["frame"].as_str().is_some_and(|frame| frame.starts_with("iVBOR"))
    });
    workspace.call("poll", "input.move", json!({"x":400,"y":250}));
    workspace.call("poll", "input.click", json!({"x":400,"y":250,"button":"left"}));
    assert!(workspace.call("poll", "screenshot", Value::Null)["data"].as_str().unwrap().starts_with("iVBOR"));
    workspace.call("close", "disconnect", Value::Null);
    let resumed = workspace.call("open", "resume", size);
    assert_eq!(resumed["status"], "running");
    assert_eq!(resumed["height"], 500);
    assert_eq!(workspace.call("poll", "close", Value::Null)["ok"], true);
    workspace.call("close", "disconnect", Value::Null);
    if std::env::var_os("HERDR_DESKTOP_E2E_VIEW").is_some() {
        viewer::smoke(&from, &adm, &app);
    }
}
