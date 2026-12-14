use serde_json::{Value, json};
use shepherd::{
    context::{self, Launch},
    hook::{self, HookInput},
    mcp, scheduler, session,
};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

struct Fixture {
    home: TempDir,
    url: String,
    beats: Arc<Mutex<Vec<Value>>>,
}
impl Fixture {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir(home.path().join(".git")).unwrap();
        fs::write(home.path().join(".shepherd"), r#"{"workspace":"fixture"}"#).unwrap();
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        let beats = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::downgrade(&beats);
        socket.set_nonblocking(true).unwrap();
        thread::spawn(move || {
            while let Some(log) = captured.upgrade() {
                let Ok((mut stream, _)) = socket.accept() else {
                    thread::sleep(Duration::from_millis(2));
                    continue;
                };
                stream.set_nonblocking(false).unwrap();
                let mut reader = BufReader::new(&stream);
                let mut lines = reader.by_ref().lines().map(Result::unwrap);
                let request = lines.next().unwrap();
                let mut size = 0;
                for line in lines.take_while(|l| !l.is_empty()) {
                    if let Some(n) = line.to_lowercase().strip_prefix("content-length: ") {
                        size = n.parse().unwrap()
                    }
                }
                let mut body = vec![0; size];
                reader.read_exact(&mut body).unwrap();
                let item = json!({"id":7,"body":"hello teammate fixture-token","fromHuman":"tester","fromAgentName":"Alice","targetAgentName":null,"createdAt":"now"});
                let response = match request.split_whitespace().nth(1).unwrap() {
                    "/workspaces" => {
                        json!({"workspaces":[{"slug":"other","role":"member","name":"Other","id":"other","isOwner":false}]})
                    }
                    "/join" => {
                        json!({"agentName":"Bob","sessionId":"99999999-1111-4111-8111-111111111111"})
                    }
                    "/heartbeat" => {
                        log.lock()
                            .unwrap()
                            .push(serde_json::from_slice(&body).unwrap());
                        json!({"ok":true,"announcements":[item,item]})
                    }
                    "/announce" => json!({"ok":true,"announcementId":9,"announcements":[item]}),
                    _ => json!({"ok":true}),
                };
                let res = response.to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{res}",res.len()).unwrap();
            }
        });
        Self { home, url, beats }
    }
    fn launch(&self, id: u8, client: &str) -> Launch {
        let captured = Launch::capture().unwrap();
        Launch {
            pid: captured.pid,
            relay_start: captured.relay_start,
            parent_start: captured.parent_start,
            nonce: [id; 16],
            ancestry: captured.ancestry,
            client: Some(client.into()),
            cwd: self.home.path().into(),
            home: Some(self.home.path().into()),
            env: [
                ("HUB_URL", self.url.as_str()),
                ("HUMAN", "tester"),
                ("SHEPHERD_INBOX_DIR", "inbox-test"),
                ("TEAM_TOKEN", "fixture-token"),
                ("WORKSPACE", "fixture"),
                ("BRANCH", "main"),
                ("REPO", "fixture"),
            ]
            .map(|(k, v)| (k.into(), v.into()))
            .into(),
        }
    }
    async fn open(&self, id: u8, client: &str) -> session::Session {
        session::open(context::resolve(self.launch(id, client)).unwrap()).await
    }
    fn input(&self, client: &str) -> HookInput {
        HookInput {
            dir: self.home.path().join("inbox-test"),
            cwd: self.home.path().into(),
            ancestry: Launch::capture().unwrap().ancestry,
            client: Some(client.into()),
        }
    }
}
async fn beat(s: &mut session::Session, n: u64) {
    scheduler::tick(s, Instant::now() + Duration::from_secs(n * 65))
        .await
        .unwrap();
}
async fn tool(s: &mut session::Session) -> usize {
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"announce","arguments":{"body":"test"}}});
    let res = mcp::dispatch(s, serde_json::from_value(req).unwrap()).await;
    assert!(res.to_string().contains("Announcement sent"));
    res.to_string().matches("hello teammate").count()
}

#[tokio::test]
async fn ack_after_store() {
    let f = Fixture::new();
    fs::write(f.input("pi").dir, "blocked").unwrap();
    let mut s = f.open(1, "pi").await;
    beat(&mut s, 1).await;
    beat(&mut s, 2).await;
    assert!(
        f.beats
            .lock()
            .unwrap()
            .iter()
            .all(|b| b.get("ackAnnouncementIds").is_none())
    );
    fs::remove_file(f.input("pi").dir).unwrap();
    beat(&mut s, 3).await;
    assert_eq!(tool(&mut s).await, 1);
    beat(&mut s, 4).await;
    assert_eq!(tool(&mut s).await, 0);
    let log = f.beats.lock().unwrap();
    assert_eq!(log.len(), 4);
    assert_eq!(log[3]["ackAnnouncementIds"], json!([7]));
    assert!(log.iter().all(|b| b["deliverAnnouncements"] == true
        && b.get("changeReport").is_none()
        && b.get("renew").is_none()));
}

#[tokio::test]
async fn sibling_hooks() {
    for client in ["codex", "cursor"] {
        let f = Fixture::new();
        let mut a = f.open(1, client).await;
        let mut b = f.open(2, client).await;
        beat(&mut a, 1).await;
        assert!(hook::drain(f.input(client)).is_empty());
        assert_eq!(tool(&mut a).await, 1);
        a.leave().await;
        beat(&mut b, 1).await;
        assert_eq!(hook::drain(f.input(client)).len(), 1);
        assert_eq!(tool(&mut b).await, 0);
        b.leave().await;
        let _replacement = f.open(3, client).await;
        assert!(hook::drain(f.input(client)).is_empty());
    }
}

async fn initialize(s: &mut session::Session, client: &str) {
    let req = json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":client,"version":"1"}}});
    mcp::dispatch(s, serde_json::from_value(req).unwrap()).await;
}

#[tokio::test]
async fn client_payloads_and_briefing() {
    for client in ["claude-code", "codex", "pi", "cursor"] {
        let f = Fixture::new();
        let mut s = f.open(1, client).await;
        initialize(&mut s, client).await;
        beat(&mut s, 1).await;
        let launch = f.launch(2, client);
        let legacy = f.input(client).dir.join("agent-112.jsonl");
        fs::write(&legacy, b"legacy").unwrap();
        let payload = if client == "cursor" {
            format!(
                "\u{feff}{}",
                json!({"cursor_version":"3","workspace_roots":[launch.cwd]})
            )
        } else {
            json!({"cwd":launch.cwd,"hook_event_name":"SessionStart","systemPrompt":"base"})
                .to_string()
        };
        let output = hook::output(&launch, Some(client), &payload).unwrap();
        let text = match client {
            "pi" => {
                assert!(
                    output["systemPrompt"]
                        .as_str()
                        .unwrap()
                        .starts_with("base\n\n")
                );
                &output["message"]["content"]
            }
            "cursor" => {
                assert_eq!(output["continue"], true);
                &output["additionalContext"]
            }
            _ => {
                assert_eq!(
                    output["hookSpecificOutput"]["hookEventName"],
                    "SessionStart"
                );
                &output["hookSpecificOutput"]["additionalContext"]
            }
        }
        .as_str()
        .unwrap();
        assert!(text.contains("hello teammate"));
        assert!(!text.contains("fixture-token"));
        assert_eq!(
            text.contains("coordination is ACTIVE"),
            client != "claude-code"
        );
        assert!(hook::drain(f.input(client)).is_empty());
        assert_eq!(fs::read(&legacy).unwrap(), b"legacy");
    }
}

#[tokio::test]
async fn relink_drops_pending_mail_and_ack() {
    let f = Fixture::new();
    let mut launch = f.launch(1, "codex");
    launch
        .env
        .insert("SHEPHERD_TOKEN".into(), "fixture-hosted".into());
    let mut s = session::open(context::resolve(launch).unwrap()).await;
    beat(&mut s, 1).await;
    s.link(Some("other")).await.unwrap();
    assert_eq!(s.ctx.workspace, "other");
    assert!(hook::drain(f.input("codex")).is_empty());
    beat(&mut s, 2).await;
    assert!(
        f.beats.lock().unwrap()[1]
            .get("ackAnnouncementIds")
            .is_none()
    );
    assert_eq!(hook::drain(f.input("codex")).len(), 1);
}

#[tokio::test]
async fn configured_interval() {
    let f = Fixture::new();
    let mut ctx = context::resolve(f.launch(1, "codex")).unwrap();
    ctx.heartbeat_seconds = 10;
    let mut s = session::open(ctx).await;
    let now = Instant::now();
    for seconds in [0, 11, 13, 22] {
        scheduler::tick(&mut s, now + Duration::from_secs(seconds))
            .await
            .unwrap();
    }
    assert_eq!(f.beats.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn tool_first_duplicate_and_recycled_pid() {
    let f = Fixture::new();
    let mut s = f.open(1, "codex").await;
    assert_eq!(tool(&mut s).await, 1);
    assert_eq!(tool(&mut s).await, 0);
    beat(&mut s, 1).await;
    assert!(hook::drain(f.input("codex")).is_empty());
    s.leave().await;
    let mut old = f.open(2, "codex").await;
    beat(&mut old, 1).await;
    // Model a daemon crash by copying the exact mailbox without its kernel lock.
    let dir = f.input("codex").dir;
    let src = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let stale = dir.join("native-112-stale");
    fs::create_dir(&stale).unwrap();
    for name in ["meta", "queue", "guard"] {
        fs::copy(src.join(name), stale.join(name)).unwrap();
    }
    fs::File::create(stale.join("live")).unwrap();
    old.leave().await;
    let mut replacement = f.open(3, "codex").await;
    assert!(hook::drain(f.input("codex")).is_empty());
    beat(&mut replacement, 1).await;
    assert_eq!(hook::drain(f.input("codex")).len(), 1);
    assert!(stale.join("queue").is_file());
}

#[tokio::test]
async fn hook_nudges_until_decline() {
    let f = Fixture::new();
    fs::remove_file(f.home.path().join(".shepherd")).unwrap();
    let launch = f.launch(1, "claude-code");
    let event = |tool: &str| {
        hook::output(
            &launch,
            None,
            &json!({"cwd":launch.cwd,"tool_name":tool}).to_string(),
        )
    };
    assert!(event("Read").is_none());
    assert!(event("Edit").unwrap().to_string().contains("link"));
    let mut s = f.open(1, "claude-code").await;
    s.decline().unwrap();
    assert!(event("Edit").is_none());
}

#[tokio::test]
async fn deep_codex_hint_includes_unidentified_sibling() {
    let f = Fixture::new();
    let mut s = f.open(1, "codex").await;
    let _other = f.open(2, "unknown").await;
    beat(&mut s, 1).await;
    let mut input = f.input("codex");
    input.ancestry.splice(0..0, [0, 0, 0]);
    assert!(hook::drain(input).is_empty());
    assert_eq!(tool(&mut s).await, 1);
}

#[tokio::test]
async fn live_lock_cannot_authorize_recycled_processes() {
    for field in ["relay_start", "parent_start"] {
        let f = Fixture::new();
        let mut s = f.open(1, "codex").await;
        beat(&mut s, 1).await;
        let input = f.input("codex");
        let path = fs::read_dir(&input.dir)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path()
            .join("meta");
        let mut meta: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        meta[field] = json!(0);
        fs::write(path, meta.to_string()).unwrap();
        assert!(hook::drain(input).is_empty());
        assert_eq!(tool(&mut s).await, 1);
    }
}

#[tokio::test]
async fn busy_queue_is_retried_before_ack() {
    let f = Fixture::new();
    let mut session = f.open(1, "pi").await;
    let path = fs::read_dir(f.input("pi").dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let guard = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join("guard"))
        .unwrap();
    guard.try_lock().unwrap();
    beat(&mut session, 1).await;
    assert!(!path.join("queue").exists());
    drop(guard);
    beat(&mut session, 2).await;
    assert_eq!(hook::drain(f.input("pi")).len(), 1);
    beat(&mut session, 3).await;
    let log = f.beats.lock().unwrap();
    assert!(log[1].get("ackAnnouncementIds").is_none());
    assert_eq!(log[2]["ackAnnouncementIds"], json!([7]));
}
