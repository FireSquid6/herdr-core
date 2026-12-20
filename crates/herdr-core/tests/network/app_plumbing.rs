use super::{HostedRelay, MockCloud, TestRuntime, exec_stdout, join_via_stdin, wait_connected};
use crate::common::{Session, fake_ssh, framed::Framed, wait_until};
use herdr_core::wire;
use iroh::SecretKey;
use serde_json::{Value, json};
use std::io::{Read, Write};

#[test]
fn app_login_returns_a_code_before_approval_and_enrolls_the_core() {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let session = Session::new();
    let start = session.json(&["network", "login", "start", "--cloud", &cloud.url, "--name", "dev-vps"]);
    assert_eq!(start, json!({"url":"http://127.0.0.1/approve", "user_code":"TEST-1234", "expires_in_secs":60}));
    assert!(!cloud.saw_substring("/api/v1/login/poll"));
    assert_eq!(session.json(&["network", "status"])["joined"], false);
    let approved = session.json(&["network", "login", "wait"]);
    assert_eq!(approved["name"], "dev-vps");
    assert_eq!(approved["cloud_url"], cloud.url);
    let status = session.json(&["network", "status"]);
    assert_eq!(status["joined"], true);
    assert_eq!(status["network_id"], approved["network_id"]);
    assert_eq!(status["own_name"], "dev-vps");
    let (_, err) = session.err(&["--json", "network", "login", "start", "--cloud", &cloud.url]);
    assert_eq!(err["error"]["kind"], "conflict", "{err}");
}

#[test]
fn app_login_cancel_unblocks_wait_and_cloud_conflict_gives_join_hint() {
    let rt = TestRuntime::new();
    let cloud = MockCloud::start(&rt.handle(), "http://127.0.0.1:1".into(), SecretKey::generate());
    let session = Session::new();
    cloud.hold_login(true);
    session.json(&["network", "login", "start", "--cloud", &cloud.url]);
    std::thread::scope(|scope| {
        let wait = scope.spawn(|| session.err(&["--json", "network", "login", "wait"]).1);
        wait_until("wait is polling", || cloud.saw_substring("/api/v1/login/poll"));
        assert_eq!(session.json(&["network", "login", "cancel"])["cancelled"], true);
        let error = wait.join().unwrap();
        assert_eq!(error["error"]["kind"], "cancelled", "{error}");
    });
    assert_eq!(session.json(&["network", "status"])["joined"], false);

    cloud.set_login_conflict();
    session.json(&["network", "login", "start", "--cloud", &cloud.url]);
    let (_, err) = session.err(&["--json", "network", "login", "wait"]);
    assert_eq!(err["error"]["kind"], "conflict", "{err}");
    assert!(err["error"]["message"].as_str().unwrap().contains("account already has a herd"), "{err}");
    assert!(err["error"]["hint"].as_str().unwrap().contains("invite"), "{err}");
    assert_eq!(session.json(&["network", "status"])["joined"], false);
}

#[test]
fn disconnected_or_cancelled_login_wait_clears_the_attempt() {
    let rt = TestRuntime::new();
    for framed in [false, true] {
        let cloud = MockCloud::start(&rt.handle(), "http://127.0.0.1:1".into(), SecretKey::generate());
        let session = Session::new();
        cloud.hold_login(true);
        session.json(&["network", "login", "start", "--cloud", &cloud.url]);
        let wait = json!({"jsonrpc": "2.0", "id": 42, "method": "network.login.wait", "params": {}});
        if framed {
            let mut conn = Framed::open(&session);
            conn.send(0, wire::DATA, wait.to_string().as_bytes());
            wait_until("framed wait is polling", || cloud.saw_substring("/api/v1/login/poll"));
            let cancel = json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": 42}});
            conn.send(0, wire::DATA, cancel.to_string().as_bytes());
            assert_login_wait_cleared(&session);
        } else {
            let mut conn = session.connect();
            writeln!(conn.writer, "{wait}").unwrap();
            wait_until("plain wait is polling", || cloud.saw_substring("/api/v1/login/poll"));
            drop(conn);
            assert_login_wait_cleared(&session);
        }
        assert_eq!(session.json(&["network", "status"])["joined"], false);
    }
}

fn assert_login_wait_cleared(session: &Session) {
    wait_until("the abandoned wait releases the login attempt", || {
        let reply = session.connect().call(1, "network.login.wait", json!({}));
        reply["error"]["data"]["kind"] == "not_found"
    });
}

#[test]
fn a_peer_connection_cannot_manage_login() {
    let session = Session::new();
    session.json(&["server", "status"]);
    let mut conn = session.connect();
    let hello = conn.call(1, "hello", json!({"framed": true, "core": {"id": "peer-id", "name": "peer"}}));
    assert_eq!(hello["result"]["framed"], true);

    for method in ["network.login.start", "network.login.wait", "network.login.cancel"] {
        let request = json!({"jsonrpc": "2.0", "id": 2, "method": method, "params": {}});
        conn.writer.write_all(&wire::encode(0, wire::DATA, request.to_string().as_bytes())).unwrap();
        let mut header = [0; wire::HEADER];
        conn.reader.read_exact(&mut header).unwrap();
        let (channel, kind, len) = wire::decode_header(&header).unwrap();
        assert_eq!((channel, kind), (0, wire::DATA));
        let mut payload = vec![0; len];
        conn.reader.read_exact(&mut payload).unwrap();
        let reply: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(reply["error"]["data"]["kind"], "denied", "{reply}");
    }
}

#[test]
fn hosted_relay_status_reports_cut_and_recovers_when_a_ticket_is_issued() {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let session = Session::new();
    cloud.cut_relay(true);
    cloud.set_first_login_ttl(60);
    session.json(&["login", "--cloud", &cloud.url]);

    wait_until("relay cut", || session.json(&["network", "status"])["relay_state"] == "cut");
    cloud.cut_relay(false);
    let calls = cloud.ticket_refresh_calls();
    let started = std::time::Instant::now();
    let refreshed = session.connect().call(1, "network.reload", json!({}));
    assert!(refreshed.get("error").is_none(), "{refreshed}");
    super::wait_until_for("background ticket recovery", std::time::Duration::from_secs(40), || {
        cloud.ticket_refresh_calls() > calls
    });
    assert!(started.elapsed() >= std::time::Duration::from_secs(29), "reload bypassed Cut backoff");
    wait_until("relay ticket renewed", || session.json(&["network", "status"])["relay_state"] == "ok");
}

#[test]
fn ssh_only_removal_leaves_the_shadowed_herd_member_available() {
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let worker = Session::new();
    let mut admin = Session::new();
    admin.env.push(fake_ssh(&admin, &[("dev-vps", &worker)]));
    let ssh = admin.json(&["machine", "add", "dev-vps", "--session", "test"]);
    let ssh_id = &ssh["id"];
    assert!(ssh_id.is_string());
    admin.json(&["login", "--cloud", &cloud.url]);
    wait_until("admin connected to the mirror", || admin.json(&["network", "status"])["sync_state"] == "connected");
    let invite = admin.json(&["invite", "--no-admin"]);
    let joined = join_via_stdin(&worker, invite["token"].as_str().unwrap(), "dev-vps");
    wait_until("the herd member and SSH entry share the name dev-vps", || {
        let status = admin.json(&["network", "status"]);
        status["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|member| member["key"] == joined["key"] && member["name"] == "dev-vps")
    });
    let machines = admin.json(&["machine", "ls"]);
    let views = machines["machines"].as_array().unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(&views[0]["id"], ssh_id);
    assert_ne!(views[0]["network"], true);
    assert_eq!(views[0]["shadows_network"], "dev-vps");

    let (_, err) = admin.err(&["--json", "machine", "rm", "dev-vps"]);
    assert_eq!(err["error"]["kind"], "invalid_params", "{err}");
    let removed = admin.json(&["machine", "rm", "--ssh", "dev-vps"]);
    assert_eq!(removed["removed"], "dev-vps");
    let (_, err) = admin.err(&["--json", "machine", "rm", "--ssh", "dev-vps"]);
    assert_eq!(err["error"]["kind"], "machine_unknown", "{err}");
    let status = admin.json(&["network", "status"]);
    assert!(status["members"].as_array().unwrap().iter().any(|m| m["key"] == joined["key"]), "{status}");
    let machines = admin.json(&["machine", "ls"]);
    let views = machines["machines"].as_array().unwrap();
    assert_eq!(views.len(), 1, "{views:?}");
    assert_eq!(views[0]["key"], joined["key"]);
    assert_eq!(&views[0]["id"], ssh_id);
    assert_eq!(views[0]["network"], true);
    wait_connected(&admin, "dev-vps");
    assert_eq!(exec_stdout(&admin, "dev-vps", &["echo", "via-herd"]).trim(), "via-herd");
}

#[test]
fn paired_browser_tunnel_and_desktop_worker_have_independent_leases() {
    use std::io::Read;
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    let rt = TestRuntime::new();
    let signer = SecretKey::generate();
    let relay = HostedRelay::start(&rt.handle(), signer.public());
    let cloud = MockCloud::start(&rt.handle(), relay.url.clone(), signer);
    let laptop = Session::new();
    let mut desktop = Session::new();
    desktop.env.push(("HERDR_BROWSER_TUNNEL".into(), "1".into()));
    let desktop_worker = desktop.root.join("desktop");
    std::fs::write(
        &desktop_worker,
        r#"#!/bin/sh
[ "$1" = desktop-worker ] || exit 1
[ "${#HERDR_DESKTOP_SESSION}" = 32 ] || exit 1
case "$HERDR_DESKTOP_NAMESPACE" in *:net:*:*) ;; *) exit 1 ;; esac
while IFS= read -r line; do printf '{"desktop_pid":%s,"echo":%s}\n' "$$" "$line"; done
"#,
    )
    .unwrap();
    std::fs::set_permissions(&desktop_worker, std::fs::Permissions::from_mode(0o700)).unwrap();
    desktop.env.push(("HERDR_DESKTOP_WORKER".into(), desktop_worker.display().to_string()));
    let login = laptop.json(&["login", "--cloud", &cloud.url, "--name", "laptop"]);
    wait_until("laptop connected", || laptop.json(&["network", "status"])["sync_state"] == "connected");
    let invite = laptop.json(&["invite", "--no-admin"]);
    join_via_stdin(&desktop, invite["token"].as_str().unwrap(), "desktop");
    let id = desktop.json(&["server", "status"])["core"]["id"].clone();
    let laptop_id = laptop.json(&["server", "status"])["core"]["id"].clone();
    for (viewer, destination) in [(&laptop, &id), (&desktop, &laptop_id)] {
        wait_until("paired browser destination connected", || {
            viewer.json(&["machine", "ls"])["machines"]
                .as_array()
                .unwrap()
                .iter()
                .any(|machine| &machine["id"] == destination && machine["state"] == "connected")
        });
    }
    let session = super::random_hex::<16>();
    let open = json!({"op":"open","protocol":"tcp-v1"});
    let poll = json!({"op":"poll","events":[]});
    let close = json!({"op":"close"});
    let exchange = |from: &Session, on: &Value, request| {
        from.connect().call(1, "browser.exchange", json!({"on":on, "session":session, "request":request}))
    };
    let wrong_transport = laptop.connect().call(
        1,
        "browser.exchange",
        json!({"on":id,"transport":"ssh","session":session,"request":open}),
    );
    assert_eq!(wrong_transport["error"]["data"]["kind"], "machine_unknown");
    assert_eq!(exchange(&desktop, &id, open.clone())["error"]["data"]["kind"], "machine_unknown");
    assert_eq!(
        exchange(&desktop, &laptop_id, open.clone())["error"]["data"]["kind"],
        "denied",
        "paired destination must opt in"
    );
    assert_eq!(exchange(&laptop, &id, json!({"op":"open"}))["error"]["data"]["kind"], "invalid_params");
    for bad in ["A".repeat(32), "0".repeat(31)] {
        let params = json!({"on":id,"session":bad,"request":open});
        let error = laptop.connect().call(1, "browser.exchange", params);
        assert_eq!(error["error"]["data"]["kind"], "invalid_params");
    }
    let desktop_exchange = |from: &Session, destination: &Value, op: &str| {
        from.connect().call(1, "desktop.exchange", json!({"on":destination, "session":session, "request":{"op":op}}))
    };
    assert_eq!(desktop_exchange(&desktop, &id, "open")["error"]["data"]["kind"], "machine_unknown");
    let opened = desktop_exchange(&laptop, &id, "open");
    let desktop_pid = opened["result"]["desktop_pid"].as_i64().expect("paired desktop worker ran");
    assert_eq!(exchange(&laptop, &id, open.clone())["result"], json!({"protocol":"tcp-v1"}));
    assert_eq!(desktop_exchange(&laptop, &id, "open")["error"]["data"]["kind"], "conflict");
    assert_eq!(desktop_exchange(&laptop, &id, "poll")["result"]["desktop_pid"], desktop_pid);
    assert_eq!(exchange(&laptop, &id, close)["result"], json!({}));
    assert_eq!(exchange(&laptop, &id, poll.clone())["error"]["data"]["kind"], "not_found");
    assert_eq!(desktop_exchange(&laptop, &id, "close")["result"]["echo"], json!({"op":"close"}));
    assert_eq!(desktop_exchange(&laptop, &id, "poll")["error"]["data"]["kind"], "not_found");
    assert_eq!(exchange(&laptop, &id, open.clone())["result"], json!({"protocol":"tcp-v1"}));
    for count in 2..=9 {
        let params = json!({"on":id,"session":super::random_hex::<16>(),"request":open});
        let response = laptop.connect().call(1, "browser.exchange", params);
        if count <= 8 {
            assert_eq!(response["result"], json!({"protocol":"tcp-v1"}));
        } else {
            assert_eq!(response["error"]["data"]["kind"], "unavailable");
        }
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut reply =
        exchange(&laptop, &id, json!({"op":"poll","events":[{"type":"open","id":1,"host":"localhost","port":port}]}));
    loop {
        let events = reply["result"]["events"].as_array().unwrap_or_else(|| panic!("invalid poll reply: {reply}"));
        if !events.is_empty() {
            assert_eq!(events, &[json!({"type":"ready","id":1})]);
            break;
        }
        reply = exchange(&laptop, &id, poll.clone());
    }
    let (mut socket, _) = listener.accept().unwrap();
    let written = exchange(&laptop, &id, json!({"op":"poll","events":[{"type":"data","id":1,"data":"cGFpcmVk"}]}));
    assert!(written["result"]["events"].is_array(), "{written}");
    let mut data = [0; 6];
    // Polling drives destination writes, so wait for returned credit before reading.
    let mut credit: u64 =
        written["result"]["events"].as_array().unwrap().iter().filter_map(|event| event["bytes"].as_u64()).sum();
    while credit < 6 {
        let reply = exchange(&laptop, &id, poll.clone());
        credit += reply["result"]["events"]
            .as_array()
            .unwrap_or_else(|| panic!("invalid poll reply: {reply}"))
            .iter()
            .filter_map(|event| event["bytes"].as_u64())
            .sum::<u64>();
    }
    socket.read_exact(&mut data).unwrap();
    assert_eq!(&data, b"paired");
    desktop.json(&["machine", "block", login["own_key"].as_str().unwrap()]);
    assert_eq!(socket.read(&mut [0]).unwrap(), 0, "blocked member kept its destination socket open");
}
