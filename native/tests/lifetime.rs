use shepherd::ipc::{MAX_FRAME, existing, read_frame, write_frame};
use std::{
    io::{Cursor, Read},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn generation(slot: u16) -> u16 {
    1000 + (std::process::id() % 30000) as u16 * 2 + slot
}
fn launch(g: u16) -> std::process::Child {
    Command::new(env!("CARGO_BIN_EXE_shepherd"))
        .arg("mcp")
        .env("TEAM_TOKEN", "synthetic-lifetime-fixture")
        .env("SHEPHERD_GENERATION", g.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap()
}
fn wait_for(g: u16, count: u32) -> u32 {
    let start = Instant::now();
    loop {
        if let Ok(channel) = existing(g)
            && channel.other_clients == count
        {
            return channel.daemon_pid;
        }
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "expected {count} connected relays"
        );
        thread::sleep(Duration::from_millis(50));
    }
}
#[test]
fn concurrent_launch() {
    let g = generation(0);
    let mut relays: Vec<_> = (0..32).map(|_| launch(g)).collect();
    let pid = wait_for(g, 32);
    relays[0].kill().unwrap();
    relays[0].wait().unwrap();
    assert_eq!(wait_for(g, 31), pid);
    for mut child in relays.into_iter().skip(1) {
        drop(child.stdin.take());
        assert!(child.wait().unwrap().success());
    }
    assert_eq!(wait_for(g, 0), pid);
    thread::sleep(Duration::from_secs(62));
    assert!(existing(g).is_err());
}
#[test]
fn late_reconnect_and_generations() {
    let a = generation(1);
    let b = a + 1;
    let mut first = launch(a);
    let pid = wait_for(a, 1);
    let mut second = launch(b);
    assert_ne!(pid, wait_for(b, 1));
    assert!(first.wait().unwrap().success());
    thread::sleep(Duration::from_secs(59));
    let mut late = launch(a);
    assert_eq!(pid, wait_for(a, 1));
    thread::sleep(Duration::from_secs(3));
    assert_eq!(pid, wait_for(a, 1));
    assert!(late.wait().unwrap().success());
    assert!(second.wait().unwrap().success());
}
#[test]
fn fragmented_frames() {
    struct Fragment(Cursor<Vec<u8>>);
    impl Read for Fragment {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(&mut b[..1])
        }
    }
    let mut bytes = vec![];
    write_frame(&mut bytes, b"fragment").unwrap();
    assert_eq!(
        read_frame(&mut Fragment(Cursor::new(bytes))).unwrap(),
        b"fragment"
    );
    assert!(read_frame(&mut &((MAX_FRAME + 1) as u32).to_le_bytes()[..]).is_err());
}
#[test]
fn wrong_peer() {
    let generation = generation(3);

    use std::io::Write;
    let mut listener = shepherd::ipc::Listener::bind(generation).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_shepherd"))
        .arg("mcp")
        .env("TEAM_TOKEN", "synthetic-lifetime-fixture")
        .env("SHEPHERD_GENERATION", generation.to_string())
        .env("SHEPHERD_TOKEN", "synthetic-test-value")
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stream = listener.accept().unwrap();
    stream.write_all(b"WRONG!").unwrap();
    let mut bytes = vec![];
    if let Err(err) = stream.read_to_end(&mut bytes) {
        assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    }
    assert_eq!(bytes.len(), 0);
    assert!(!child.wait().unwrap().success());
}
#[test]
fn restart_after_owner_loss_and_stdio_ping() {
    use std::io::{BufRead, BufReader, Write};
    let generation = generation(4);
    let mut daemon = Command::new(env!("CARGO_BIN_EXE_shepherd"))
        .args(["daemon", &generation.to_string()])
        .spawn()
        .unwrap();
    assert_eq!(wait_for(generation, 0), daemon.id());
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    let mut relay = Command::new(env!("CARGO_BIN_EXE_shepherd"))
        .arg("mcp")
        .env("TEAM_TOKEN", "synthetic-lifetime-fixture")
        .env("SHEPHERD_GENERATION", generation.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = relay.stdin.take().unwrap();
    input
        .write_all(
            br#"{"jsonrpc":"2.0","id":1,"method":"ping"}
"#,
        )
        .unwrap();
    let mut line = String::new();
    BufReader::new(relay.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line).unwrap(),
        serde_json::json!({"jsonrpc":"2.0","id":1,"result":{}})
    );
    drop(input);
    assert!(relay.wait().unwrap().success());
}

#[test]
fn releases_launch_directory() {
    let repo = tempfile::tempdir().unwrap();
    let g = generation(9);
    let mut relay = Command::new(env!("CARGO_BIN_EXE_shepherd"))
        .arg("mcp")
        .env("TEAM_TOKEN", "synthetic-lifetime-fixture")
        .current_dir(repo.path())
        .env("SHEPHERD_GENERATION", g.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = wait_for(g, 1);
    assert!(relay.wait().unwrap().success());
    assert_eq!(pid, wait_for(g, 0));
    let mut stdout = relay.stdout.take().unwrap();
    let (send, eof) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = send.send(stdout.read(&mut [0u8]));
    });
    assert_eq!(
        eof.recv_timeout(Duration::from_secs(2))
            .expect("idle daemon must release the relay stdout")
            .unwrap(),
        0
    );
    repo.close().expect("idle daemon must release the worktree");
}
