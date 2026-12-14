use shepherd::{
    context::Launch,
    credentials::{self, Profile},
    login::{self, LoginError},
};
use std::{collections::HashMap, time::Duration};
use url::Url;
#[path = "common/vault.rs"]
mod vault;
use vault::Fake;
fn launch() -> Launch {
    let mut l = Launch::capture().unwrap();
    l.env.clear();
    l
}
#[test]
fn no_keychain() {
    let mut l = launch();
    l.env.insert("TEAM_TOKEN".into(), "explicit".into());
    let store = Fake::default();
    login::configure(&mut l, &store, "default").unwrap();
    assert!(store.0.borrow().is_empty());
    assert!(l.get("SHEPHERD_TOKEN").is_none());
}
#[test]
fn wrong_state() {
    let mut called = false;
    let result = login::authorize(
        "https://console.test",
        None,
        Duration::from_secs(2),
        |url| {
            let callback = url.query_pairs().find(|p| p.0 == "callback").unwrap().1;
            let mut socket = std::net::TcpStream::connect(
                Url::parse(&callback)
                    .unwrap()
                    .socket_addrs(|| None)
                    .unwrap()[0],
            )
            .unwrap();
            use std::io::Write;
            write!(
                socket,
                "GET /callback?state={}&code={} HTTP/1.1\r\n\r\n",
                "a".repeat(43),
                "A".repeat(43)
            )
            .unwrap();
            Ok(())
        },
        |_| {
            called = true;
            Ok(())
        },
    );
    assert!(result.is_err());
    assert!(!called);
}
#[test]
fn two_profiles() {
    let home = tempfile::tempdir().unwrap();
    let store = Fake::default();
    for name in ["one", "two"] {
        let p = Profile::new(
            home.path(),
            name,
            "https://hub.test",
            "https://console.test",
        )
        .unwrap();
        p.save(
            &store,
            "00000000-0000-4000-8000-000000000001",
            &format!("shp_{name}"),
            "management",
            42,
        )
        .unwrap();
    }
    let mut l = launch();
    l.home = Some(home.path().into());
    l.env.insert("HUB_URL".into(), "https://hub.test".into());
    login::configure(&mut l, &store, "one").unwrap();
    assert_eq!(l.get("SHEPHERD_TOKEN"), Some("shp_one"));
    assert!(!serde_json::to_string(&l).unwrap().contains("management"));
}
#[test]
fn changed_hub_never_receives_a_token() {
    let home = tempfile::tempdir().unwrap();
    let store = Fake::default();
    let p = Profile::new(
        home.path(),
        "one",
        "https://hub.test",
        "https://console.test",
    )
    .unwrap();
    p.save(
        &store,
        "00000000-0000-4000-8000-000000000001",
        "agent",
        "management",
        42,
    )
    .unwrap();
    for value in [
        "https://other.test",
        "https://hub.test:1234",
        "https://hub.test/path",
        "http://hub.test",
        "https://hub.test@other.test",
    ] {
        let mut l = launch();
        l.home = Some(home.path().into());
        l.env.insert("HUB_URL".into(), value.into());
        assert_eq!(
            login::configure(&mut l, &store, "one"),
            Err(LoginError::Origin)
        );
        assert!(l.get("SHEPHERD_TOKEN").is_none());
    }
}

#[test]
fn expiry_and_cancel_never_exchange() {
    for timeout in [Duration::ZERO, Duration::from_secs(1)] {
        let mut addr = None;
        let result = login::authorize(
            "https://console.test",
            None,
            timeout,
            |url| {
                let callback = url.query_pairs().find(|p| p.0 == "callback").unwrap().1;
                addr = Some(
                    Url::parse(&callback)
                        .unwrap()
                        .socket_addrs(|| None)
                        .unwrap()[0],
                );
                if timeout.is_zero() {
                    Ok(())
                } else {
                    Err(LoginError::Cancelled)
                }
            },
            |_| -> Result<(), LoginError> { panic!("approval missing") },
        );
        assert_eq!(result, Err(LoginError::Cancelled));
        assert!(
            std::net::TcpStream::connect_timeout(&addr.unwrap(), Duration::from_millis(100))
                .is_err()
        );
    }
}

#[test]
fn proof_bound_loopback() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
    use sha2::{Digest, Sha256};
    use std::io::Write;
    let mut browser = HashMap::new();
    let proof = login::authorize(
        "https://console.test",
        Some("00000000-0000-4000-8000-000000000001"),
        Duration::from_secs(3),
        |url| {
            assert_eq!(url.path(), "/shepherd/device");
            assert!(url.query().unwrap().contains("127%2E0%2E0%2E1"));
            browser = url.query_pairs().into_owned().collect();
            let callback = Url::parse(&browser["callback"]).unwrap();
            assert_eq!(callback.host_str(), Some("127.0.0.1"));
            assert_eq!(callback.path(), "/callback");
            let mut socket =
                std::net::TcpStream::connect(callback.socket_addrs(|| None).unwrap()[0]).unwrap();
            write!(
                socket,
                "GET /callback?state={}&code={} HTTP/1.1\r\n\r\n",
                browser["state"],
                "A".repeat(43)
            )
            .unwrap();
            Ok(())
        },
        Ok,
    )
    .unwrap();
    assert_eq!(browser["deviceId"], "00000000-0000-4000-8000-000000000001");
    assert!(!browser.contains_key("verifier"));
    assert_eq!(proof["callback"], browser["callback"]);
    assert_eq!(
        B64.encode(Sha256::digest(proof["verifier"].as_str().unwrap())),
        browser["challenge"]
    );
}

#[test]
fn logout_disables_an_already_connected_daemon() {
    use serde_json::json;
    use shepherd::ipc;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        process::Command,
        thread,
        time::Instant,
    };
    let home = tempfile::tempdir().unwrap();
    let id = "00000000-0000-4000-8000-000000000001";
    let p = Profile::new(
        home.path(),
        "paired",
        "https://hub.test",
        "https://console.test",
    )
    .unwrap();
    let store = Fake::default();
    p.save(&store, id, "shp_agent", "management", 42).unwrap();
    let mut l = launch();
    l.cwd = home.path().into();
    l.home = Some(home.path().into());
    login::configure(&mut l, &store, "paired").unwrap();
    let hub = TcpListener::bind("127.0.0.1:0").unwrap();
    // Replace HTTPS transport only inside this synthetic IPC fixture.
    l.env.insert(
        "HUB_URL".into(),
        format!("http://{}", hub.local_addr().unwrap()),
    );
    for (k, v) in [("HUMAN", "tester"), ("REPO", "fixture"), ("BRANCH", "main")] {
        l.env.insert(k.into(), v.into());
    }
    let g = (5000 + std::process::id() % 50000) as u16;
    struct Guard(std::process::Child);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let daemon = Guard(
        Command::new(env!("CARGO_BIN_EXE_shepherd"))
            .args(["daemon", &g.to_string()])
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut channel = loop {
        if let Ok(ch) = ipc::existing(g) {
            break ch;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10))
    };
    assert_eq!(channel.daemon_pid, daemon.0.id());
    channel.send(&serde_json::to_vec(&l).unwrap()).unwrap();
    let request=serde_json::to_vec(&json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"link","arguments":{}}})).unwrap();
    channel.send(&request).unwrap();
    hub.set_nonblocking(true).unwrap();
    let mut stream = loop {
        if let Ok((stream, _)) = hub.accept() {
            break stream;
        }
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(5))
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = [0; 2048];
    let mut len = 0;
    while !bytes[..len].windows(4).any(|s| s == b"\r\n\r\n") {
        let n = stream.read(&mut bytes[len..]).unwrap();
        assert!(n > 0);
        len += n;
    }
    assert!(String::from_utf8_lossy(&bytes[..len]).contains("Bearer shp_agent"));
    let body = r#"{"workspaces":[]}"#;
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
    drop(stream);
    let first = String::from_utf8(channel.receive().unwrap()).unwrap();
    assert!(first.contains("isn't a member"));
    p.remove(&store, id).unwrap();
    channel.send(&request).unwrap();
    let reply = String::from_utf8(channel.receive().unwrap()).unwrap();
    assert!(reply.contains("401"));
    assert!(!reply.contains("shp_agent") && !reply.contains("management"));
    assert!(hub.accept().is_err());
    assert!(store.0.borrow().is_empty());
}
