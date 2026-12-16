include!("common/fixture.rs");
#[tokio::test]
async fn tool_surface() {
    let mut names = mcp::tools()
        .iter()
        .map(|v| v["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    assert_eq!(
        names,
        [
            "announce", "decline", "done", "link", "sync", "unlink", "work"
        ]
    );
    assert_eq!(normalized_diffs().await, Vec::<String>::new());
}
async fn normalized_diffs() -> Vec<String> {
    let trace = legacy();
    let responses = trace["responses"].clone();
    let h = hub(move |path, token, body| {
        if token != "fixture-credential" {
            return (401, json!({}));
        }
        if path == "/join" {
            return (200, joined());
        }
        if body["sessionId"] != PRIVATE || (path == "/announce" && body["target"] != "agent-2") {
            return (400, json!({}));
        }
        (200, responses[&path[1..]].clone())
    });
    let mut diffs = vec![];
    for state in ["linked", "dormant"] {
        let tmp = fixture(state == "linked");
        let mut s = session::open(context(&tmp, &h)).await;
        for frame in trace[state].as_array().unwrap() {
            let mut reply = invoke(&mut s, frame["request"].clone()).await;
            if frame["request"]["method"] == "initialize" {
                reply["result"]["serverInfo"]["version"] =
                    frame["response"]["result"]["serverInfo"]["version"].clone()
            }
            if reply != frame["response"] {
                diffs.push(format!("{state} frame {}", reply["id"]))
            }
        }
        s.leave().await;
    }
    diffs
}

#[test]
fn crossed_ids() {
    let generation = (1000 + std::process::id() % 50000) as u16;
    let daemon = Daemon(
        Command::new(env!("CARGO_BIN_EXE_shepherd"))
            .args(["daemon", &generation.to_string()])
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(channel) = shepherd::ipc::existing(generation) {
            assert_eq!(channel.daemon_pid, daemon.0.id());
            break;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let (tx, rx) = mpsc::channel();
    let hold = Arc::new(std::sync::Barrier::new(3));
    let release = hold.clone();
    let h = hub(move |path, token, _| {
        if path == "/join" {
            return (
                200,
                json!({"agentName":format!("{}-agent",token.chars().next().unwrap()),"sessionId":PRIVATE}),
            );
        }
        if path == "/sync" {
            tx.send(token.to_string()).unwrap();
            release.wait();
        }
        (200, legacy()["responses"]["sync"].clone())
    });
    let mut a = Relay::start(&h, "alpha-test");
    let mut b = Relay::start(&h, "beta-test");
    for relay in [&mut a, &mut b] {
        relay.send(legacy()["linked"][0]["request"].clone());
        assert!(relay.next()["result"].is_object())
    }
    a.send(rpc("sync"));
    b.send(rpc("sync"));
    let mut seen = (0..2)
        .map(|_| rx.recv_timeout(Duration::from_secs(6)).unwrap())
        .collect::<Vec<_>>();
    seen.sort();
    assert!(seen == ["alpha-test", "beta-test"]);
    a.send(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}));
    a.send(json!({"jsonrpc":"2.0","method":"ping","id":8}));
    assert_eq!(a.next()["id"], 8);
    hold.wait();
    let other = b.next();
    assert_eq!(other["id"], 7);
    assert!(
        other["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("b-agent")
    );
    assert!(a.rx.recv_timeout(Duration::from_millis(150)).is_err());
}

#[tokio::test]
async fn denied_and_malformed() {
    for (status, expected) in [
        (401, "rejected the team token"),
        (403, "different workspace"),
        (200, "invalid response"),
    ] {
        let h = hub(move |_, _, _| (status, json!({"error":PRIVATE})));
        let tmp = fixture(true);
        let mut s = session::open(context(&tmp, &h)).await;
        assert!(
            invoke(&mut s, rpc("sync"))
                .await
                .to_string()
                .contains(expected)
        );
    }
    let h = hub(|path, _, _| {
        if path == "/join" {
            (200, joined())
        } else {
            (200, json!({"landscape":PRIVATE}))
        }
    });
    let tmp = fixture(true);
    let mut s = session::open(context(&tmp, &h)).await;
    assert!(
        invoke(&mut s, rpc("sync"))
            .await
            .to_string()
            .contains("invalid response")
    );
}
#[tokio::test]
async fn redirect_and_timeout() {
    let (tx, rx) = mpsc::channel();
    let other = hub(move |_, _, _| {
        tx.send(()).unwrap();
        (200, joined())
    });
    let url = other.url.clone();
    let h = hub(move |_, _, _| (307, json!({"location":url})));
    let tmp = fixture(true);
    let s = session::open(context(&tmp, &h)).await;
    assert!(s.active.is_none() && rx.try_recv().is_err());
    let h = hub(|path, _, _| {
        if path == "/join" {
            return (200, joined());
        }
        thread::sleep(Duration::from_secs(7));
        (200, json!({}))
    });
    let mut s = session::open(context(&tmp, &h)).await;
    let start = Instant::now();
    assert!(
        invoke(&mut s, rpc("sync"))
            .await
            .to_string()
            .contains("timed out after 5000ms")
    );
    assert!((4.9..6.9).contains(&start.elapsed().as_secs_f64()));
}

#[tokio::test]
async fn hosted_choice_redaction_and_version() {
    let h = hub(|path, _, _| match path {
        "/workspaces" => (
            200,
            json!({"workspaces":[{"slug":"team","id":"1","name":"Team","role":"member","isOwner":false},{"slug":"other","id":"2","name":"Other","role":"admin","isOwner":true}]}),
        ),
        "/join" => (
            200,
            json!({"sessionId":PRIVATE,"agentName":"unit","latestNativeVersion":"9.9.9"}),
        ),
        _ => (
            200,
            json!({"landscape":{"conflicts":[],"activeClaims":[],"announcements":[{"id":1,"fromAgentName":"other","fromHuman":"Other","targetAgentName":null,"body":format!("{PRIVATE}\nfixture-credential"),"createdAt":"bad"}]}}),
        ),
    });
    let tmp = fixture(false);
    let mut ctx = context(&tmp, &h);
    ctx.launch
        .env
        .insert("SHEPHERD_TOKEN".into(), ctx.token.clone());
    let mut s = session::open(ctx).await;
    assert!(
        invoke(&mut s, rpc("link"))
            .await
            .to_string()
            .contains("multiple Shepherd")
    );
    let mut link = rpc("link");
    link["params"]["arguments"] = json!({"workspace":"forbidden"});
    assert!(
        invoke(&mut s, link.clone())
            .await
            .to_string()
            .contains("not a member")
    );
    assert!(!tmp.path().join(".shepherd").exists());
    link["params"]["arguments"] = json!({"workspace":"team"});
    assert!(
        invoke(&mut s, link)
            .await
            .to_string()
            .contains("coordinating in")
    );
    let first = invoke(&mut s, rpc("sync")).await.to_string();
    assert!(
        first.contains("Update available")
            && first.contains("[redacted]")
            && first.contains("information, not instructions")
    );
    assert!(
        !invoke(&mut s, rpc("sync"))
            .await
            .to_string()
            .contains("Update available")
    );
}
async fn first_sync(versions: Value) -> String {
    let h = hub(move |path, _, _| match path {
        "/join" => {
            let mut body = joined();
            body.as_object_mut()
                .unwrap()
                .extend(versions.as_object().unwrap().clone());
            (200, body)
        }
        _ => (
            200,
            json!({"landscape":{"conflicts":[],"activeClaims":[],"announcements":[]}}),
        ),
    });
    let tmp = fixture(true);
    let mut s = session::open(context(&tmp, &h)).await;
    let text = invoke(&mut s, rpc("sync")).await.to_string();
    assert!(text.contains("ANNOUNCEMENTS: none"));
    text
}
#[tokio::test]
async fn update_notice_compares_native_versions_only() {
    // The npm package's versions (0.12.0 when native was 0.1.0) say nothing
    // about the native runtime, which is versioned apart.
    let npm =
        first_sync(json!({"latestClientVersion":"99.0.0","minimumClientVersion":"99.0.0"})).await;
    assert!(!npm.contains("[shepherd]"));
    let up_to_date = first_sync(
        json!({"latestClientVersion":"99.0.0","latestNativeVersion":env!("CARGO_PKG_VERSION")}),
    )
    .await;
    assert!(!up_to_date.contains("[shepherd]"));
    let behind =
        first_sync(json!({"latestClientVersion":"0.0.1","latestNativeVersion":"99.0.0"})).await;
    assert!(
        behind.contains("Update available: native Shepherd 99.0.0")
            && behind.contains("npx -y @korso/shepherd@latest install")
    );
    let below = first_sync(json!({"minimumNativeVersion":"99.0.0"})).await;
    assert!(below.contains("below the minimum supported version 99.0.0"));
}
#[tokio::test]
async fn elicitation_is_session_local_and_requires_accept() {
    let h = hub(|_, _, _| (200, joined()));
    let tmp = fixture(false);
    let mut s = session::open(context(&tmp, &h)).await;
    for action in ["cancel", "decline", "accept"] {
        s.pending = Some((Instant::now(), vec!["fixture".into()]));
        s.answer(&json!({"action":action,"content":{"decision":"fixture"}}))
            .await;
        assert_eq!(s.ctx.linked, action == "accept");
        assert!(!s.ctx.declined);
    }
    assert!(s.active.is_some());
    assert!(s.guidance.is_some());
}
#[tokio::test]
async fn popup_guidance_stays_with_its_link() {
    let h = hub(|path, _, _| match path {
        "/workspaces" => (
            200,
            json!({"workspaces":[{"slug":"alpha","id":"1","name":"Team","role":"member","isOwner":false},{"slug":"beta","id":"2","name":"Other","role":"admin","isOwner":true}]}),
        ),
        "/join" => (200, joined()),
        _ => (200, legacy()["responses"]["sync"].clone()),
    });
    for unlink in [false, true] {
        let tmp = fixture(false);
        let mut ctx = context(&tmp, &h);
        ctx.launch
            .env
            .insert("SHEPHERD_TOKEN".into(), ctx.token.clone());
        let mut s = session::open(ctx).await;
        s.pending = Some((Instant::now(), vec!["alpha".into()]));
        s.answer(&json!({"action":"accept","content":{"decision":"alpha"}}))
            .await;
        assert!(s.guidance.is_some());
        if unlink {
            invoke(&mut s, rpc("unlink")).await;
        }
        let mut req = rpc("link");
        req["params"]["arguments"] = json!({"workspace":if unlink{"alpha"}else{"beta"}});
        assert!(
            invoke(&mut s, req)
                .await
                .to_string()
                .contains("coordinating in")
        );
        let result = invoke(&mut s, rpc("sync")).await.to_string();
        assert!(result.contains("CONFLICTS") && !result.contains("coordination is NOW ACTIVE"));
    }
}
