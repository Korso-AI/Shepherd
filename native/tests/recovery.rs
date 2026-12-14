include!("common/fixture.rs");
use shepherd::{ipc, scheduler};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
#[test]
fn interrupted_announce() {
    let g = (1000 + std::process::id() % 50000) as u16;
    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_shepherd"))
            .args(["daemon", &g.to_string()])
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    while ipc::existing(g).is_err() {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10))
    }
    let (tx, rx) = mpsc::channel();
    let (restoring, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    let blocked = std::sync::Mutex::new(blocked);
    let joins = AtomicUsize::new(0);
    let (left, leave) = mpsc::channel();
    let writes = Arc::new(AtomicUsize::new(0));
    let count = writes.clone();
    let h = hub(move |path, token, _| {
        if !matches!(token, "a-test" | "b-test") {
            return (401, json!({}));
        }
        match path {
            "/join" if token == "a-test" && joins.fetch_add(1, SeqCst) == 1 => {
                restoring.send(()).unwrap();
                blocked
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(4))
                    .unwrap();
                (200, joined())
            }
            "/join" => (200, joined()),
            "/leave" => {
                let _ = left.send(());
                (200, json!({"ok":true}))
            }
            "/work" => {
                tx.send(()).unwrap();
                thread::sleep(Duration::from_secs(6));
                (200, json!({}))
            }
            "/announce" => {
                count.fetch_add(1, SeqCst);
                tx.send(()).unwrap();
                thread::sleep(Duration::from_secs(2));
                (200, json!({}))
            }
            _ => (200, legacy()["responses"]["sync"].clone()),
        }
    });
    let home = fixture(false);
    let mut stalled = Command::new(env!("CARGO_BIN_EXE_shepherd"))
        .arg("mcp")
        .current_dir(home.path())
        .env("SHEPHERD_GENERATION", g.to_string())
        .env("HUB_URL", &h.url)
        .env_remove("SHEPHERD_TOKEN")
        .env("TEAM_TOKEN", "stalled-test")
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        stalled.stdin.as_mut().unwrap(),
        "{}",
        json!({"jsonrpc":"2.0","method":"ping","id":"x".repeat(1024*1024)})
    )
    .unwrap();
    let mut a = Relay::start(&h, "a-test");
    let mut b = Relay::start(&h, "b-test");
    for (index, r) in [&mut a, &mut b].into_iter().enumerate() {
        let mut init = legacy()["linked"][0]["request"].clone();
        init["params"]["clientInfo"]["name"] = json!("codex");
        if index == 1 {
            init["id"] = json!(1);
            init["params"]["clientInfo"]["version"] = json!("");
            let padding = ipc::MAX_FRAME - init.to_string().len();
            init["params"]["clientInfo"]["version"] = json!("x".repeat(padding));
            assert_eq!(init.to_string().len(), ipc::MAX_FRAME);
        }
        r.send(init);
        assert!(r.next()["result"].is_object());
    }
    let mut announce = rpc("announce");
    announce["params"]["arguments"] = json!({"body":"hello"});
    a.send(announce);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    stalled.kill().unwrap();
    stalled.wait().unwrap();
    drop(daemon);
    let reply = a.next().to_string();
    assert!(reply.contains("uncertain") && reply.contains("sync") && reply.contains("reassert"));
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let init_id = &legacy()["linked"][0]["request"]["id"];
    a.send(
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":init_id}}),
    );
    for id in [801, 802] {
        a.send(json!({"jsonrpc":"2.0","method":"ping","id":id}));
    }
    thread::sleep(Duration::from_millis(100));
    release.send(()).unwrap();
    assert_eq!(a.next()["id"], 801);
    assert_eq!(a.next()["id"], 802);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ipc::existing(g).is_ok_and(|c| c.other_clients == 2) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(50))
    }
    for r in [&mut a, &mut b] {
        r.send(rpc("sync"));
        let response = r.next();
        assert_eq!(response["id"], 7);
        assert!(response["result"]["content"].is_array());
        assert!(response.to_string().contains("reassert"));
        let root = r._tmp.path().join("home/.shepherd/inbox");
        assert!(fs::read_dir(root).unwrap().flatten().any(|entry| {
            let dir = entry.path();
            let Ok(file) = fs::File::options()
                .read(true)
                .write(true)
                .open(dir.join("live"))
            else {
                return false;
            };
            if file.try_lock().is_ok() {
                return false;
            }
            let meta: Value = serde_json::from_slice(&fs::read(dir.join("meta")).unwrap()).unwrap();
            meta["client"] == "codex" && meta["relay"] == r.child.id()
        }));
    }
    assert_eq!(writes.load(SeqCst), 1);
    let mut work = rpc("work");
    work["params"]["arguments"] = json!({"intent":"testing","pathGlobs":["src/**"]});
    a.send(work);
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(a);
    leave.recv_timeout(Duration::from_secs(4)).unwrap();
    // The request fits but the tools list plus the echoed ID cannot.
    // Leave stdin open and idle until the relay reports the interruption.
    b.send(json!({"jsonrpc":"2.0","method":"tools/list","id":"x".repeat(ipc::MAX_FRAME - 256)}));
    assert_eq!(b.next()["error"]["code"], -32000);
    b.send(json!({"jsonrpc":"2.0","method":"ping","id":44}));
    assert_eq!(b.next()["id"], 44);
    b.send(rpc("sync"));
    assert!(b.next()["result"]["content"].is_array());
}
#[tokio::test]
async fn sleep_then_revoke() {
    let h = hub(|path, token, _| match path {
        "/join" => (200, joined()),
        "/heartbeat" if token == "fixture-credential" => (401, json!({})),
        _ => (200, json!({"ok":true})),
    });
    let tmp = fixture(true);
    let mut a = session::open(context(&tmp, &h)).await;
    let mut ctx = context(&tmp, &h);
    ctx.token = "other-test".into();
    let mut b = session::open(ctx).await;
    let wake = Instant::now() + Duration::from_secs(130);
    assert!(scheduler::tick(&mut a, wake).await.is_err());
    scheduler::tick(&mut b, wake).await.unwrap();
    assert!(a.active.is_none() && b.active.is_some());
    assert!(a.gate().await.is_err());
    b.close().await;
    assert_eq!(
        fs::read_dir(tmp.path().join("home/.shepherd/inbox"))
            .unwrap()
            .count(),
        0
    );
}
#[tokio::test]
async fn throttled_join() {
    let joins = Arc::new(AtomicUsize::new(0));
    let count = joins.clone();
    let h = hub(move |path, _, _| match path {
        "/join" if count.fetch_add(1, SeqCst) == 0 => (429, json!({})),
        "/join" => (200, joined()),
        "/heartbeat" => (404, json!({})),
        _ => (200, legacy()["responses"]["sync"].clone()),
    });
    let tmp = fixture(true);
    let mut s = session::open(context(&tmp, &h)).await;
    assert!(s.active.is_none());
    assert!(s.gate().await.is_err());
    assert_eq!(joins.load(SeqCst), 1);
    tokio::time::sleep(Duration::from_secs(7)).await;
    scheduler::tick(&mut s, Instant::now()).await.unwrap();
    assert!(s.active.is_some());
    assert_eq!(joins.load(SeqCst), 2);
}
#[tokio::test]
async fn stale_session() {
    let joins = Arc::new(AtomicUsize::new(0));
    let count = joins.clone();
    let h = hub(move |path, _, _| match path {
        "/join" => {
            count.fetch_add(1, SeqCst);
            (200, joined())
        }
        "/heartbeat" => (404, json!({})),
        _ => (200, legacy()["responses"]["sync"].clone()),
    });
    let tmp = fixture(true);
    let mut s = session::open(context(&tmp, &h)).await;
    let _ = scheduler::tick(&mut s, Instant::now() + Duration::from_secs(130)).await;
    assert!(s.active.is_some());
    assert_eq!(joins.load(SeqCst), 2);
    assert!(
        invoke(&mut s, rpc("sync"))
            .await
            .to_string()
            .contains("reassert")
    );
}

#[tokio::test]
async fn read_recovers_but_uncertain_write_is_never_replayed() {
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let (r, w) = (reads.clone(), writes.clone());
    let h = hub(move |path, _, _| match path {
        "/join" => (200, joined()),
        "/workspaces" if r.fetch_add(1, SeqCst) == 0 => (503, json!({})),
        "/workspaces" => (200, json!({"workspaces":[]})),
        "/announce" => {
            w.fetch_add(1, SeqCst);
            (503, json!({}))
        }
        _ => (200, json!({})),
    });
    let tmp = fixture(true);
    let mut ctx = context(&tmp, &h);
    ctx.launch
        .env
        .insert("SHEPHERD_TOKEN".into(), ctx.token.clone());
    let mut s = session::open(ctx).await;
    assert!(s.link(None).await.unwrap().contains("nothing to link"));
    assert_eq!(reads.load(SeqCst), 2);
    let mut req = rpc("announce");
    req["params"]["arguments"] = json!({"body":"hello"});
    assert!(invoke(&mut s, req).await.to_string().contains("uncertain"));
    assert_eq!(writes.load(SeqCst), 1);
}

#[tokio::test]
async fn cancelled_rejoin_keeps_retry_scheduled() {
    let joins = AtomicUsize::new(0);
    let (started, mut waiting) = tokio::sync::mpsc::channel(1);
    let h = hub(move |path, _, _| match path {
        "/join" => {
            if joins.fetch_add(1, SeqCst) == 1 {
                started.blocking_send(()).unwrap();
                thread::sleep(Duration::from_secs(3));
            }
            (200, joined())
        }
        "/sync" => (404, json!({})),
        _ => (200, json!({"ok":true})),
    });
    let tmp = fixture(true);
    let mut s = session::open(context(&tmp, &h)).await;
    tokio::select! {
        _=invoke(&mut s,rpc("sync"))=>panic!("expected blocked replacement join"),
        ready=waiting.recv()=>assert_eq!(ready,Some(())),
    }
    assert!(s.active.is_none());
    scheduler::tick(&mut s, Instant::now() + Duration::from_secs(31))
        .await
        .unwrap();
    assert!(s.active.is_some());
}
