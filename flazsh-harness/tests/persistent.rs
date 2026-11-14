use flazsh::framing::{encode, Parser};
use flazsh_harness::client::connect_many;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixListener,
    task::JoinSet,
};

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Live(Arc<AtomicUsize>);
impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn all300_original_streams_remain_open_through_idle_and_post_idle_nonce() {
    // Unix socket paths must fit sun_path even in deeply nested worktrees.
    let fixture = Fixture(std::env::temp_dir().join(format!("fz-h-{}", std::process::id())));
    std::fs::create_dir(&fixture.0).unwrap();
    let socket = fixture.0.join("s");
    let listener = UnixListener::bind(&socket).unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let accepted = Arc::new(AtomicUsize::new(0));
    let (server_active, server_accepted) = (active.clone(), accepted.clone());
    let server = tokio::spawn(async move {
        let mut peers = JoinSet::new();
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            server_active.fetch_add(1, Ordering::SeqCst);
            server_accepted.fetch_add(1, Ordering::SeqCst);
            let live = Live(server_active.clone());
            peers.spawn(async move {
                let _live = live;
                let mut parser = Parser::new(8192);
                let mut buf = [0u8; 8192];
                loop {
                    let count = stream.read(&mut buf).await.unwrap();
                    if count == 0 {
                        break;
                    }
                    let mut frames = Vec::new();
                    parser
                        .feed(&buf[..count], |frame| frames.push(frame))
                        .unwrap();
                    for frame in frames {
                        let mut fields = frame.fields[..4].to_vec();
                        let response = match frame.op.as_str() {
                            "HELLO" => {
                                fields.extend([
                                    b"boot".to_vec(),
                                    b"transport".to_vec(),
                                    b"0".to_vec(),
                                ]);
                                "HELLO_ACK"
                            }
                            "PING" => {
                                fields.push(frame.fields[4].clone());
                                "PONG"
                            }
                            _ => panic!("unexpected test request"),
                        };
                        let refs: Vec<_> = fields.iter().map(Vec::as_slice).collect();
                        let mut wire = Vec::new();
                        encode(&mut wire, frame.reqid, response, &refs);
                        stream.write_all(&wire).await.unwrap();
                    }
                }
            });
        }
    });
    let mut pending = JoinSet::new();
    let mut clients: Vec<_> = connect_many(&socket, 300, 0, "/fixture")
        .await
        .unwrap()
        .into_iter()
        .map(|(client, _)| client)
        .collect();
    assert_eq!(active.load(Ordering::SeqCst), 300);
    assert_eq!(accepted.load(Ordering::SeqCst), 300);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(180);
    for mut client in clients.drain(..) {
        pending.spawn(async move {
            client.idle_until(deadline).await.unwrap();
            client
        });
    }
    for _ in 0..3 {
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(active.load(Ordering::SeqCst), 300);
    }
    while let Some(client) = pending.join_next().await {
        clients.push(client.unwrap());
    }
    for mut client in clients.drain(..) {
        pending.spawn(async move {
            client.ping().await.unwrap();
            client
        });
    }
    while let Some(client) = pending.join_next().await {
        clients.push(client.unwrap());
    }
    assert_eq!(clients.len(), 300);
    assert_eq!(accepted.load(Ordering::SeqCst), 300);
    assert_eq!(active.load(Ordering::SeqCst), 300);
    assert!(clients.iter().all(|client| client.replies == 2));
    drop(clients);
    tokio::time::timeout(Duration::from_secs(2), async {
        while active.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    server.abort();
    let _ = server.await;
}
