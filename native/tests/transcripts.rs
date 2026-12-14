use serde_json::{Value, json};
use shepherd::{
    context::{self, Launch},
    mcp, session,
};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

const PRIVATE: &str = "99999999-1111-4111-8111-111111111111";
fn legacy() -> Value {
    serde_json::from_str(include_str!("legacy.json")).unwrap()
}

struct Hub {
    url: String,
    _stop: Arc<()>,
}
fn hub(handler: impl Fn(&str, &str, Value) -> (u16, Value) + Send + Sync + 'static) -> Hub {
    let socket = TcpListener::bind("127.0.0.1:0").unwrap();
    socket.set_nonblocking(true).unwrap();
    let url = format!("http://{}", socket.local_addr().unwrap());
    let stop = Arc::new(());
    let alive = Arc::downgrade(&stop);
    let handler = Arc::new(handler);
    thread::spawn(move || {
        while alive.strong_count() > 0 {
            if let Ok((mut stream, _)) = socket.accept() {
                let handler = handler.clone();
                thread::spawn(move || {
                    stream.set_nonblocking(false).unwrap();
                    let (path, token, body) = read(&mut stream);
                    let (status, result) = handler(&path, &token, body);
                    let text = result.to_string();
                    let location = result["location"]
                        .as_str()
                        .map(|s| format!("Location: {s}\r\n"))
                        .unwrap_or_default();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} test\r\n{location}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                        text.len()
                    );
                });
            } else {
                thread::sleep(Duration::from_millis(2))
            }
        }
    });
    Hub { url, _stop: stop }
}
fn read(stream: &mut TcpStream) -> (String, String, Value) {
    let mut reader = BufReader::new(stream);
    let mut lines = reader.by_ref().lines().map(Result::unwrap);
    let path = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_string();
    let mut token = String::new();
    let mut n = 0;
    for header in lines.take_while(|h| !h.is_empty()) {
        let (key, val) = header.split_once(": ").unwrap();
        match key.to_ascii_lowercase().as_str() {
            "authorization" => token = val.strip_prefix("Bearer ").unwrap().to_owned(),
            "content-length" => n = val.parse().unwrap(),
            _ => {}
        }
    }
    let mut bytes = vec![0; n];
    reader.read_exact(&mut bytes).unwrap();
    (
        path,
        token,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}
fn fixture(linked: bool) -> TempDir {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join(".git")).unwrap();
    if linked {
        fs::write(tmp.path().join(".shepherd"), r#"{"workspace":"fixture"}"#).unwrap()
    }
    tmp
}
fn context(tmp: &TempDir, h: &Hub) -> context::Context {
    let mut input = Launch {
        pid: 1,
        relay_start: None,
        parent_start: None,
        nonce: [3; 16],
        ancestry: vec![],
        client: None,
        cwd: tmp.path().into(),
        home: Some(tmp.path().join("home")),
        env: Default::default(),
    };
    for (k, v) in [
        ("HUB_URL", h.url.as_str()),
        ("HUMAN", "tester"),
        ("WORKSPACE", "fixture"),
        ("TEAM_TOKEN", "fixture-credential"),
        ("BRANCH", "main"),
        ("REPO", "fixture"),
    ] {
        input.env.insert(k.into(), v.into());
    }
    context::resolve(input).unwrap()
}
fn joined() -> Value {
    json!({"agentName":"agent-1","sessionId":PRIVATE})
}
fn rpc(name: &str) -> Value {
    json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":name,"arguments":{}}})
}
async fn invoke(s: &mut session::Session, req: Value) -> Value {
    let reply = mcp::dispatch(s, serde_json::from_value(req).unwrap()).await;
    assert!(
        !reply.to_string().contains(PRIVATE) && !reply.to_string().contains("fixture-credential")
    );
    reply
}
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

struct Relay {
    child: Child,
    rx: mpsc::Receiver<Value>,
    _tmp: TempDir,
}
impl Relay {
    fn start(h: &Hub, credential: &str) -> Self {
        let tmp = fixture(true);
        let mut child = Command::new(env!("CARGO_BIN_EXE_shepherd"))
            .arg("mcp")
            .current_dir(tmp.path())
            .env(
                "SHEPHERD_GENERATION",
                (1000 + std::process::id() % 50000).to_string(),
            )
            .env("HUB_URL", &h.url)
            .env("TEAM_TOKEN", "wrong")
            .env("SHEPHERD_TOKEN", credential)
            .env("HOME", tmp.path().join("home"))
            .env("USERPROFILE", tmp.path().join("home"))
            .env("REPO", "fixture")
            .env("BRANCH", "main")
            .env("HUMAN", "tester")
            .env("SHEPHERD_NO_AUTO_HOOKS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            rx,
            _tmp: tmp,
        }
    }
    fn send(&mut self, msg: Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{msg}").unwrap()
    }
    fn next(&self) -> Value {
        self.rx.recv_timeout(Duration::from_secs(10)).unwrap()
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
    }
}
struct Daemon(Child);
impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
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
            json!({"sessionId":PRIVATE,"agentName":"unit","latestClientVersion":"9.9.9"}),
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
