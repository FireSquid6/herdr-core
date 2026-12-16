#![cfg(unix)]
mod common;
use common::Session;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::process::{Command, Stdio};

fn browser(session: &Session) -> Command {
    let mut cmd = session.cmd();
    cmd.arg("browser")
        .current_dir(&session.root)
        .env("HERDR_APP_HOME", &session.root)
        .env("HC_SESSION", "invalid/core")
        .env("HERDR_BROWSER_PANE", "p1")
        .env("HERDR_BROWSER_TAB", "b2")
        .env("HERDR_BROWSER_TOKEN", "test-secret");
    cmd
}

fn stub(session: &Session, replies: Vec<Value>) -> std::thread::JoinHandle<Vec<Value>> {
    let listener = UnixListener::bind(session.root.join("herdr-app.sock")).unwrap();
    std::thread::spawn(move || {
        replies
            .into_iter()
            .map(|reply| {
                let (mut stream, _) = listener.accept().unwrap();
                let line = BufReader::new(&stream).lines().next().unwrap().unwrap();
                writeln!(stream, "{reply}").unwrap();
                serde_json::from_str(&line).unwrap()
            })
            .collect()
    })
}

fn success(cmd: &mut Command) -> Value {
    let output = cmd.output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn browser_uses_only_the_app_and_scopes_credentials() {
    let session = Session::new();
    let server = stub(
        &session,
        vec![json!({"tabs":[]}), json!({"token":"new"}), json!({"ok":true}), json!({"error":"invalid test-secret"})],
    );
    assert_eq!(success(browser(&session).arg("ls")), json!({"tabs":[]}));
    assert_eq!(
        success(browser(&session).args(["attach", "--agent", "qa", "--mode", "control", "--eval"]))["token"],
        "new"
    );
    success(browser(&session).args(["fill", "e1", "hello"]));
    let output = browser(&session).arg("snapshot").output().unwrap();
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("test-secret"));
    assert_eq!(
        server.join().unwrap(),
        vec![
            json!({"browser":{"op":"ls"}}),
            json!({"browser":{"op":"attach","pane":"p1","tab":"b2","agent":"qa","mode":"control","eval":true}}),
            json!({"browser":{"op":"fill","pane":"p1","tab":"b2","token":"test-secret","ref":"e1","value":"hello"}}),
            json!({"browser":{"op":"snapshot","pane":"p1","tab":"b2","token":"test-secret"}})
        ]
    );
}

fn exchange(session: &Session, mode: &str, input: &[Value]) -> Vec<Value> {
    let mut child = browser(session).arg(mode).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for message in input {
        writeln!(stdin, "{message}").unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().lines().map(|line| serde_json::from_str(line).unwrap()).collect()
}

#[test]
fn stdio_tools_and_rpc_use_validated_app_operations_only() {
    let session = Session::new();
    let server = stub(&session, vec![json!({"pane":"p3","tab":"b1"}), json!({"text":"ok"})]);
    let replies = exchange(
        &session,
        "mcp",
        &[
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser_open","arguments":{"url":"https://example.org"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"browser_screenshot","arguments":{"output":"bad"}}}),
        ],
    );
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["result"]["protocolVersion"], "2025-06-18");
    assert!(replies[1]["result"]["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "browser_click"));
    assert_eq!(replies[2]["result"]["structuredContent"]["tab"], "b1");
    assert_eq!(replies[3]["result"]["isError"], true);
    assert!(!session.root.join("bad").exists());
    let rpc = exchange(&session, "rpc", &[json!({"jsonrpc":"2.0","id":"abc","method":"browser.snapshot"})]);
    assert_eq!(rpc, vec![json!({"jsonrpc":"2.0","id":"abc","result":{"text":"ok"}})]);
    let calls = server.join().unwrap();
    assert_eq!(calls[0], json!({"browser":{"op":"open","url":"https://example.org","profile":"ephemeral"}}));
    assert_eq!(calls[1]["browser"]["op"], "snapshot");
}

#[test]
fn wait_rechecks_and_assert_fails_on_mismatch() {
    let session = Session::new();
    let server = stub(&session, vec![json!({"visible":false}), json!({"visible":true}), json!({"text":"not yet"})]);
    success(browser(&session).args(["wait", "visible", "e7", "--timeout-ms", "2000"]));
    assert!(!browser(&session).args(["assert", "text", "done"]).output().unwrap().status.success());
    let calls = server.join().unwrap();
    assert_eq!(calls[0]["browser"]["ref"], "e7");
    assert_eq!(calls[1]["browser"]["op"], "visible");
    assert_eq!(calls[2]["browser"]["op"], "snapshot");
}

#[test]
fn recording_omits_authority_and_replay_requires_fresh_target() {
    let session = Session::new();
    let server = stub(&session, vec![json!({}), json!({}), json!({}), json!({})]);
    success(browser(&session).args(["click", "e1", "--record", "steps"]));
    success(browser(&session).args(["press", "Enter", "--record", "steps"]));
    let steps = std::fs::read_to_string(session.root.join("steps")).unwrap();
    assert!(!steps.contains("test-secret") && !steps.contains("token") && !steps.contains("pane"));
    assert_eq!(success(browser(&session).args(["replay", "steps", "--token", "replacement"]))["replayed"], 2);
    let calls = server.join().unwrap();
    assert_eq!(calls[2]["browser"]["token"], "replacement");
    assert_eq!(calls[3]["browser"]["key"], "Enter");
    assert!(
        !browser(&session).args(["fill", "e1", "test-secret", "--record", "steps"]).output().unwrap().status.success()
    );
    assert_eq!(std::fs::read_to_string(session.root.join("steps")).unwrap(), steps);
}

#[test]
fn capture_and_compare_private_artifacts() {
    let session = Session::new();
    let png =
        json!({"data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8DwHwAFgAI/UkM7AAAAAElFTkSuQmCC"});
    let server = stub(&session, vec![json!({"title":"before"}), json!({"title":"after"}), png.clone(), png]);
    success(browser(&session).args(["snapshot", "--output", "baseline"]));
    let diff = success(browser(&session).args(["snapshot", "--diff", "baseline"]));
    assert_eq!(diff["changes"]["title"], json!({"before":"before","after":"after"}));
    success(browser(&session).args(["screenshot", "--full-page", "--annotate", "--output", "shot.png"]));
    assert!(std::fs::read(session.root.join("shot.png")).unwrap().starts_with(b"\x89PNG"));
    assert_eq!(success(browser(&session).args(["screenshot", "--compare", "shot.png"]))["equal"], true);
    let calls = server.join().unwrap();
    assert_eq!(calls[2]["browser"]["full_page"], true);
    assert_eq!(calls[2]["browser"]["annotate"], true);
}

#[test]
fn follow_emits_new_console_entries_until_detached() {
    let session = Session::new();
    let server = stub(
        &session,
        vec![json!({"entries":[{"id":1}]}), json!({"entries":[{"id":1},{"id":2}]}), json!({"error":"detached"})],
    );
    let output = browser(&session).args(["console", "--level", "warn", "--follow"]).output().unwrap();
    assert_eq!(String::from_utf8(output.stdout).unwrap(), "{\"id\":1}\n{\"id\":2}\n");
    assert!(!output.status.success());
    assert_eq!(server.join().unwrap()[2]["browser"]["level"], "warn");
}

#[test]
fn target_and_profile_checks_happen_before_connecting() {
    let session = Session::new();
    for (args, expected) in [
        (&["snapshot"][..], "missing --token"),
        (&["open"], "missing url"),
        (&["open", "https://example.org", "--profile", "personal"], "user-opened"),
        (&["attach", "--mode", "observe", "--agent", ""], "agent"),
    ] {
        let output = browser(&session).env_remove("HERDR_BROWSER_TOKEN").args(args).output().unwrap();
        assert!(!output.status.success());
        let error = String::from_utf8(output.stderr).unwrap();
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn personal_and_xdg_homes_select_their_own_socket() {
    for (name, path) in [("herdr-personal", ".local/share/herdr-personal/app"), ("other", "config/herdr-app")] {
        let session = Session::new();
        let dir = session.root.join(path);
        std::fs::create_dir_all(&dir).unwrap();
        let server = stub(&session, vec![json!({"tabs":[]})]);
        std::fs::rename(session.root.join("herdr-app.sock"), dir.join("herdr-app.sock")).unwrap();
        success(browser(&session).env_remove("HERDR_APP_HOME").env("HC_SESSION", name).arg("ls"));
        assert_eq!(server.join().unwrap()[0], json!({"browser":{"op":"ls"}}));
    }
}

#[test]
fn wait_retries_navigation_but_not_permission_errors() {
    let session = Session::new();
    let server = stub(
        &session,
        vec![
            json!({"error":"page navigated"}),
            json!({"error":"Execution context was destroyed."}),
            json!({"error":"Page not ready"}),
            json!({"title":"Owned tab first"}),
            json!({"error":"Invalid or revoked tab grant"}),
        ],
    );
    success(browser(&session).args(["wait", "title", "Owned tab first"]));
    let output = browser(&session).args(["wait", "title", "gone"]).output().unwrap();
    assert!(String::from_utf8_lossy(&output.stderr).contains("revoked"));
    assert_eq!(server.join().unwrap().len(), 5);
}

#[test]
fn new_inner_tab_and_annotated_snapshot_are_authenticated() {
    let session = Session::new();
    let server = stub(&session, vec![json!({"tab":"next"}), json!({"elements":[]})]);
    success(browser(&session).args(["tab", "new", "https://example.org"]));
    success(browser(&session).args(["snapshot", "--annotate"]));
    let calls = server.join().unwrap();
    assert_eq!(
        calls[0]["browser"],
        json!({"op":"tab.new","pane":"p1","tab":"b2","token":"test-secret","url":"https://example.org"})
    );
    assert_eq!(calls[1]["browser"]["annotate"], true);
}

#[test]
fn diagnostics_distinguish_requests_from_responses_and_poll_for_clean_logs() {
    let session = Session::new();
    let server = stub(
        &session,
        vec![
            json!({"entries":[{"url":"https://example.org/api"}]}),
            json!({"entries":[{"url":"https://example.org/api","status":200}]}),
            json!({"entries":[]}),
            json!({"entries":[{"failed":true}]}),
            json!({"entries":[]}),
            json!({"entries":[{"level":"error"}]}),
        ],
    );
    success(browser(&session).args(["wait", "response", "/api"]));
    success(browser(&session).args(["assert", "no-console-errors", "--timeout-ms", "0"]));
    success(browser(&session).args(["wait", "no-failed-requests"]));
    let out = browser(&session).args(["wait", "no-console-errors", "--timeout-ms", "0"]).output().unwrap();
    assert!(!out.status.success());
    let calls = server.join().unwrap();
    assert_eq!(calls[1]["browser"]["op"], "network");
    assert_eq!(calls[2]["browser"]["level"], "error");
    assert_eq!(calls[3]["browser"]["failed"], true);
}
