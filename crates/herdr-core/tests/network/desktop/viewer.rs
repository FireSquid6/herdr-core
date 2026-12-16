use super::{Session, Workspace, wait_until};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct View<'a> {
    from: &'a Session,
    adm: &'a Path,
    app: &'a Path,
    home: PathBuf,
    display: String,
    grant: Option<(String, String)>,
}

fn json_output(output: Output) -> Value {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

fn adm_command(from: &Session, adm: &Path) -> Command {
    let mut cmd = from.program(adm);
    cmd.env("ADM_RUNTIME_DIR", from.root.join("v"));
    cmd
}

impl<'a> View<'a> {
    fn open(from: &'a Session, adm: &'a Path, app: &'a Path) -> Self {
        let home = from.root.join("app-home");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            home.join("settings.json"),
            json!({"telemetry":false,"updates":"off","core":from.bin}).to_string(),
        )
        .unwrap();
        std::fs::write(home.join("shared.json"), r#"{"frame.welcomed":"skip"}"#).unwrap();
        let create = json_output(adm_command(from, adm).arg("create").output().unwrap());
        let view = Self { from, adm, app, home, display: create["id"].as_str().unwrap().into(), grant: None };
        let mut run = adm_command(from, adm);
        run.args(["exec", &view.display, "env"])
            .arg(format!("HC_SOCKET={}", from.socket().display()))
            .arg(format!("HERDR_APP_HOME={}", view.home.display()))
            .arg(format!("HERDR_CORE_DIRS={}", from.bin.parent().unwrap().display()));
        for name in ["VK_DRIVER_FILES", "VK_LOADER_LAYERS_DISABLE", "LD_LIBRARY_PATH", "FONTCONFIG_FILE"] {
            if let Ok(value) = std::env::var(name) {
                run.arg(format!("{name}={value}"));
            }
        }
        let launched = json_output(run.arg(app).output().unwrap());
        json_output(
            adm_command(from, adm)
                .args(["wait-window", &view.display, "--pid", &launched["pid"].to_string(), "--timeout", "40000"])
                .output()
                .unwrap(),
        );
        view
    }

    fn app(&self) -> Command {
        let mut cmd = self.from.program(self.app);
        cmd.env("HERDR_APP_HOME", &self.home);
        cmd
    }

    fn cli(&self) -> Command {
        let mut cmd = self.from.cmd();
        cmd.env("HERDR_APP_HOME", &self.home).arg("desktop");
        if let Some((pane, key)) = &self.grant {
            cmd.env("HERDR_DESKTOP", pane).env("HERDR_DESKTOP_TOKEN", key);
        }
        cmd
    }

    fn desktop(&self, args: &[&str]) -> Value {
        json_output(self.cli().args(args).output().unwrap())
    }
}

impl Drop for View<'_> {
    fn drop(&mut self) {
        if self.grant.is_some() {
            let _ = self.cli().args(["close", "--confirm"]).output();
        }
        // If the app could not acknowledge a create/close, recover only its own test ledger's keys.
        if let Ok(file) = std::fs::read(self.home.join("desktop-owners.json"))
            && let Ok(records) = serde_json::from_slice::<serde_json::Map<String, Value>>(&file)
        {
            for record in records.into_values() {
                if let Some(key) = record["id"].as_str() {
                    let workspace = Workspace { from: self.from, key: key.into() };
                    if workspace.rpc("poll", "info", Value::Null).get("error").is_some() {
                        let _ = workspace.rpc("open", "resume", Value::Null);
                    }
                    // Workspace::drop closes it, then ends the lease.
                }
            }
        }
        let _ = adm_command(self.from, self.adm).args(["destroy", &self.display]).output();
    }
}

pub(super) fn smoke(from: &Session, adm: &Path, app: &Path) {
    let mut view = View::open(from, adm, app);
    wait_until("paired workspace document is ready", || {
        let reply = view
            .app()
            .args(["do", "space.new", "--name", "Paired", "--machine", "desktop", "--folder", "/tmp"])
            .output()
            .unwrap();
        if !reply.status.success() {
            let text = String::from_utf8_lossy(&reply.stdout);
            assert!(text.contains("layout"), "{text}");
        }
        reply.status.success()
    });
    let opened = view.desktop(&["open", "--place", "right"]);
    view.grant = Some((opened["pane"].as_str().unwrap().into(), opened["token"].as_str().unwrap().into()));
    assert!(opened["pane"].as_str().unwrap().starts_with("desktop/"));
    view.desktop(&[
        "exec",
        "--cwd",
        "/tmp",
        "--",
        "foot",
        "--app-id",
        "paired-fixture",
        "-o",
        "main.font=monospace:size=26",
        "/bin/sh",
        "-c",
        r#"echo paired-guest; IFS= read -r line; printf '\033]0;%s\007' "$line"; exec cat"#,
    ]);
    let ready = view.desktop(&["window", "wait", r#"{"appId":"paired-fixture"}"#]);
    assert_eq!(ready["appId"], "paired-fixture");
    view.desktop(&["input", "type", r#"{"text":"remote-input"}"#]);
    view.desktop(&["input", "key", r#"{"chord":"Return"}"#]);
    let title = view.desktop(&["window", "wait", r#"{"title":"remote-input"}"#]);
    assert_eq!(title["appId"], "paired-fixture");
    let pane = &view.grant.as_ref().unwrap().0;
    wait_until("paired GPUI frame rendered", || {
        view.desktop(&["list"])["desktops"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["pane"] == *pane && row["streaming"] == true)
    });
    if let Some(file) = std::env::var_os("HERDR_DESKTOP_E2E_EVIDENCE") {
        json_output(adm_command(from, adm).args(["screenshot", &view.display]).arg(file).output().unwrap());
    }
    assert_eq!(view.desktop(&["close", "--confirm"])["ok"], true);
    view.grant = None;
}
