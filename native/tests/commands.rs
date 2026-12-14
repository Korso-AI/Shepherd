use serde_json::{Value, json};
use shepherd::commands::{Command, Profile, execute};
use std::cell::RefCell;

fn check(
    args: &str,
    hosted: bool,
    response: (u16, Value),
    confirm: &str,
) -> (Vec<String>, Result<Value, String>) {
    let routes = RefCell::new(Vec::new());
    let request = |path: &str, _: Option<&Value>| {
        routes.borrow_mut().push(path.to_owned());
        Ok(response.clone())
    };
    let profile = Profile {
        hosted,
        console: "https://console.invalid",
        request: &request,
        confirm: &|target| Ok(target == confirm),
        save: &|_, _| panic!(),
    };
    let result = execute(
        Command::parse(
            &args
                .split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        &profile,
    )
    .map_err(|e| e.to_string());
    (routes.into_inner(), result)
}
#[test]
fn ambiguous_team() {
    let team = |id: &str| json!({"id":id,"slug":id,"name":id,"role":"admin","isOwner":true});
    let (requests, result) = check(
        "team invite --link",
        true,
        (200, json!({"workspaces":[team("a"),team("b")]})),
        "",
    );
    assert_eq!(requests.len(), 1);
    assert!(result.unwrap_err().contains("--team"));
}
#[test]
fn no_mail() {
    let (requests, result) = check(
        "team invite user@example.invalid --team a",
        true,
        (501, json!({})),
        "",
    );
    assert_eq!(requests.len(), 1);
    assert!(result.unwrap_err().contains("--link"));
}
#[test]
fn last_admin() {
    let (requests, result) = check("team leave --team a", true, (409, json!({})), "a");
    assert_eq!(requests.len(), 1);
    assert!(result.unwrap_err().contains("409"));
}
#[test]
fn self_host() {
    let status = json!({"agents":[],"tasks":[],"announcements":[],"serverTime":"today","sessionId":"hidden"});
    let (requests, result) = check("status", false, (200, status), "");
    assert_eq!(requests, ["/workspace/landscape"]);
    assert!(result.unwrap().get("sessionId").is_none());
    assert!(check("team list", false, (200, json!({})), "").0.is_empty());
}
#[test]
fn wrong_confirmation() {
    assert!(
        check("team transfer bob --team a", true, (200, json!({})), "a")
            .0
            .is_empty()
    );
}
#[test]
fn no_admin_tools() {
    for tool in shepherd::mcp::tools() {
        let name = tool["name"].as_str().unwrap();
        assert!(
            !["team", "token", "transfer", "invite", "delete"]
                .iter()
                .any(|part| name.contains(part))
        );
    }
}
#[test]
fn minted_token_goes_only_to_secure_storage() {
    let cmd = || Command::parse(&["token".into(), "create".into()]).unwrap();
    let saved = RefCell::new(false);
    let profile = Profile {
        hosted: true,
        console: "https://console.invalid",
        request: &|path, body| {
            assert_eq!(path, "/api/shepherd-device/manage");
            assert_eq!(body, Some(&json!({"op":"token.create"})));
            Ok((200, json!({"token":"test-only","id":"one"})))
        },
        confirm: &|_| panic!(),
        save: &|id, token| {
            *saved.borrow_mut() = id == "one" && token == "test-only";
            Ok("entry".into())
        },
    };
    let value = execute(cmd(), &profile).unwrap();
    assert!(*saved.borrow());
    assert!(!value.to_string().contains("test-only"));
    let failed = Profile {
        save: &|_, _| Err(std::io::Error::other("test-only")),
        ..profile
    };
    let error = execute(cmd(), &failed).unwrap_err().to_string();
    assert!(!error.contains("test-only"));
    assert!(error.contains("Revoke"));
}

#[test]
fn sole_team_requires_confirmation_before_writing() {
    let requests = RefCell::new(Vec::new());
    let request = |_: &str, body: Option<&Value>| {
        let value = body.unwrap().clone();
        requests.borrow_mut().push(value.clone());
        Ok((
            200,
            if value["op"] == "team.list" {
                json!({"workspaces":[{"id":"a","name":"A","slug":"a","isOwner":true,"role":"admin"}]})
            } else {
                json!({"ok":true,"announcementIds":[1]})
            },
        ))
    };
    let profile = Profile {
        hosted: true,
        console: "https://console.invalid",
        request: &request,
        confirm: &|_| Ok(false),
        save: &|_, _| panic!(),
    };
    let cmd =
        || Command::parse(&["announce", "news", "--target", "agent"].map(str::to_owned)).unwrap();
    assert!(execute(cmd(), &profile).is_err());
    assert_eq!(requests.borrow().len(), 1);
    let accepted = Profile {
        confirm: &|id| Ok(id == "a"),
        ..profile
    };
    execute(cmd(), &accepted).unwrap();
    assert_eq!(
        requests.borrow().last().unwrap(),
        &json!({"op":"announce","body":"news","targetAgentName":"agent","workspaceId":"a"})
    );
}

#[test]
fn status_preserves_member_and_operator_messages() {
    let announcement = json!({"fromAgentName":"sender","fromHuman":"person","body":"text","targetAgentName":null,"repo":"app","fromAdmin":true,"toAdmin":false,"targetMemberName":"alice","createdAt":"today"});
    let mut reply = announcement.clone();
    reply["fromAdmin"] = json!(false);
    reply["toAdmin"] = json!(true);
    reply["targetMemberName"] = Value::Null;
    let data =
        json!({"agents":[],"tasks":[],"announcements":[announcement,reply],"serverTime":"now"});
    let (_, result) = check("status --team a", true, (200, data.clone()), "");
    assert_eq!(result.unwrap(), data);
}

#[test]
fn self_host_binary_uses_only_team_bearer() {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_shepherd"));
    child
        .env_remove("SHEPHERD_TOKEN")
        .env("TEAM_TOKEN", "synthetic")
        .env("HUB_URL", &origin);
    let server = std::thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut headers = BufReader::new(&conn).lines().map(Result::unwrap);
        assert_eq!(headers.next().unwrap(), "GET /workspace/landscape HTTP/1.1");
        let received: Vec<_> = headers.take_while(|s| !s.is_empty()).collect();
        assert!(
            received
                .iter()
                .any(|s| s.eq_ignore_ascii_case("authorization: Bearer synthetic"))
        );
        let body=json!({"agents":[],"tasks":[],"announcements":[],"serverTime":"today","sessionId":"hidden"}).to_string();
        write!(
            conn,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    });
    let output = child.arg("status").output().unwrap();
    assert!(output.status.success());
    server.join().unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["serverTime"], "today");
    assert!(value.get("sessionId").is_none());
    assert!(!value.to_string().contains("synthetic"));
}

#[test]
fn unsupported_flags_are_never_write_arguments() {
    for line in [
        "token create --help",
        "team create --dry-run",
        "token create -x --team a",
        "announce --help",
        "feedback bug --verbose",
        "team role --bad admin",
        "token revoke -h",
        "token create --team -x",
    ] {
        let args = line
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        assert!(Command::parse(&args).is_err(), "{line}");
    }
    assert!(Command::parse(&["token", "create", "ci-job"].map(str::to_owned)).is_ok());
}

#[test]
fn nested_help_precedes_authentication_and_prompts() {
    for args in [
        ["token", "create", "--help"],
        ["team", "revoke-invite", "-h"],
    ] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_shepherd"))
            .env("TEAM_TOKEN", "synthetic")
            .env_remove("HUB_URL")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        assert!(
            String::from_utf8(output.stdout)
                .unwrap()
                .contains("shepherd token")
        );
    }
}
