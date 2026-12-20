use super::*;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

async fn poll(tunnel: &mut Tunnel, events: Vec<Value>) -> Vec<ServerEvent> {
    let (closed, reply) = tunnel.exchange(object(json!({"op":"poll","events":events}))).await;
    assert!(!closed);
    serde_json::from_value(reply.unwrap().remove("events").unwrap()).unwrap()
}

async fn open(tunnel: &mut Tunnel, listener: &TcpListener) -> TcpStream {
    let mut events = poll(
        tunnel,
        vec![json!({
            "type":"open", "id":1, "host":"127.0.0.1", "port":listener.local_addr().unwrap().port(),
        })],
    )
    .await;
    while events.is_empty() {
        events = poll(tunnel, vec![]).await;
    }
    assert!(matches!(&events[..], [ServerEvent::Ready { id }] if id.get() == 1), "{events:?}");
    listener.accept().await.unwrap().0
}

#[tokio::test]
async fn tcp_half_close_preserves_data_and_credit_in_both_directions() {
    let mut tunnel = Tunnel::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut socket = open(&mut tunnel, &listener).await;
    let sent = vec![7; WINDOW];
    let mut inbound: Vec<_> = sent
        .chunks(CHUNK)
        .map(|bytes| {
            json!({
                "type":"data", "id":1, "data":STANDARD.encode(bytes),
            })
        })
        .collect();
    inbound.push(json!({"type":"eof", "id":1}));
    let (got, ()) = tokio::join!(
        async {
            let mut got = Vec::new();
            socket.read_to_end(&mut got).await.unwrap();
            got
        },
        async {
            let mut written = 0;
            loop {
                for event in poll(&mut tunnel, std::mem::take(&mut inbound)).await {
                    match event {
                        ServerEvent::Credit { bytes, .. } => written += bytes.get() as usize,
                        other => panic!("unexpected event before TCP peer sent anything: {other:?}"),
                    }
                }
                if written == WINDOW {
                    break;
                }
            }
        }
    );
    assert_eq!(got, sent);

    let received = vec![13; WINDOW + 1];
    let ((), mut data) = tokio::join!(
        async {
            socket.write_all(&received).await.unwrap();
            socket.shutdown().await.unwrap();
        },
        async {
            let mut got = Vec::new();
            while got.len() < WINDOW {
                for event in poll(&mut tunnel, vec![]).await {
                    match event {
                        ServerEvent::Data { data, .. } => got.extend(STANDARD.decode(data).unwrap()),
                        other => panic!("read past receive credit: {other:?}"),
                    }
                }
            }
            got
        }
    );
    assert_eq!(data, received[..WINDOW]);
    assert!(poll(&mut tunnel, vec![json!({"type":"credit","id":1,"bytes":1})]).await.iter().all(|event| {
        if let ServerEvent::Data { data: chunk, .. } = event {
            data.extend(STANDARD.decode(chunk).unwrap());
            true
        } else {
            false
        }
    }));
    while data.len() < received.len() {
        for event in poll(&mut tunnel, vec![]).await {
            let ServerEvent::Data { data: chunk, .. } = event else { panic!("{event:?}") };
            data.extend(STANDARD.decode(chunk).unwrap());
        }
    }
    assert_eq!(data, received);
    let mut inbound = vec![json!({"type":"credit", "id":1, "bytes":1})];
    loop {
        let events = poll(&mut tunnel, std::mem::take(&mut inbound)).await;
        if !events.is_empty() {
            assert!(matches!(&events[..], [ServerEvent::Eof { id }] if id.get() == 1), "{events:?}");
            break;
        }
    }
    assert!(poll(&mut tunnel, vec![json!({"type":"reset", "id":1})]).await.is_empty());
}

#[tokio::test]
async fn over_cap_streams_are_reset_and_late_events_are_ignored() {
    let mut tunnel = Tunnel::default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let events = poll(
        &mut tunnel,
        (1..=128)
            .map(|id| {
                json!({
                    "type":"open", "id":id, "host":"127.0.0.1", "port":port,
                })
            })
            .collect(),
    )
    .await;
    let resets: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ServerEvent::Reset { id } => Some(id.get()),
            _ => None,
        })
        .collect();
    assert_eq!(resets, (33..=128).collect::<Vec<_>>());
    let reply = poll(&mut tunnel, vec![json!({"type":"eof", "id":128})]).await;
    assert!(reply.iter().all(|event| matches!(event, ServerEvent::Ready { .. })));
    let (_, error) = tunnel
        .exchange(object(json!({"op":"poll","events":[{"type":"open","id":128,"host":"127.0.0.1","port":port}]})))
        .await;
    assert_eq!(error.unwrap_err().kind, "invalid_params");
}

#[tokio::test(start_paused = true)]
async fn invalid_batches_are_rejected_and_empty_polls_are_bounded() {
    let mut tunnel = Tunnel::default();
    let start = tokio::time::Instant::now();
    assert!(poll(&mut tunnel, vec![]).await.is_empty());
    assert_eq!(start.elapsed(), Duration::from_millis(100));
    for request in [
        json!({"op":"poll","events": vec![json!({"type":"reset","id":1});129]}),
        json!({"op":"poll","events":[{"type":"data","id":1,"data":"A".repeat(240 << 10)}]}),
        json!({"op":"poll","events":[{"type":"open","id":0,"host":"example.org","port":80}]}),
        json!({"op":"poll","events":[{"type":"open","id":1,"host":"fe80::1%eth0","port":80}]}),
        json!({"op":"poll","events":[{"type":"data","id":1,"data":"AQ"}]}),
        json!({"op":"poll","events":[{"type":"credit","id":1,"bytes":0}]}),
    ] {
        let (_, reply) = Tunnel::default().exchange(object(request)).await;
        assert_eq!(reply.unwrap_err().kind, "invalid_params");
    }
}

#[tokio::test]
async fn early_data_and_window_overflow_fail_closed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (_, reply) = Tunnel::default()
        .exchange(object(json!({"op":"poll", "events":[
            {"type":"open","id":1,"host":"127.0.0.1","port":port},
            {"type":"data","id":1,"data":"AQ=="},
        ]})))
        .await;
    assert_eq!(reply.unwrap_err().kind, "invalid_params");
    let mut tunnel = Tunnel::default();
    let _socket = open(&mut tunnel, &listener).await;
    let (_, reply) = tunnel.exchange(object(json!({"op":"poll", "events":[{"type":"credit","id":1,"bytes":1}]}))).await;
    assert_eq!(reply.unwrap_err().kind, "invalid_params");
}
