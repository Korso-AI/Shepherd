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
    serde_json::from_str(include_str!("../legacy.json")).unwrap()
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
