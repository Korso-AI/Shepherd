//! Human CLI only. Never expose management routes through the MCP dispatcher.
use crate::{
    context,
    credentials::{Store, Vault},
    login, management,
};
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Write},
};

pub type CliError = io::Error;
pub type Output = Value;
type Request<'a> = dyn Fn(&str, Option<&Value>) -> io::Result<(u16, Value)> + 'a;
pub struct Profile<'a> {
    pub hosted: bool,
    pub console: &'a str,
    pub request: &'a Request<'a>,
    pub confirm: &'a dyn Fn(&str) -> io::Result<bool>,
    pub save: &'a dyn Fn(&str, &str) -> io::Result<String>,
}

pub struct Command {
    pub(crate) op: &'static str,
    pub(crate) body: Value,
}
const USAGE: &str = "shepherd team list | create NAME | invite EMAIL | invite --link [--days N] [--uses N] | invites | revoke-invite | members | remove ACCOUNT | role ACCOUNT admin|member | transfer ACCOUNT | leave | delete
shepherd token list | create [NAME] | revoke ID
shepherd status | announce MESSAGE [--repo REPO] [--target AGENT] | feedback bug|suggestion|other MESSAGE
Use --team ID for workspace operations. Omit for account tokens and account feedback.
shepherd team accept | account delete | billing (browser)
Invitation codes for accept and revoke-invite are read from stdin.";
fn usage() -> CliError {
    io::Error::new(io::ErrorKind::InvalidInput, USAGE)
}
pub(crate) fn id(value: &str) -> bool {
    (1..=256).contains(&value.len())
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

fn input(prompt: &str) -> io::Result<String> {
    eprint!("{prompt} ");
    io::stderr().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().to_owned())
}
fn code() -> io::Result<String> {
    let value = input("Invitation code:")?;
    if !id(&value) {
        return Err(usage());
    }
    Ok(value)
}
fn argument(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('-')
}

fn flag<'a>(args: &mut Vec<&'a str>, key: &str) -> io::Result<Option<&'a str>> {
    let Some(i) = args.iter().position(|v| *v == key) else {
        return Ok(None);
    };
    args.remove(i);
    if args.contains(&key) || i >= args.len() || !argument(args[i]) {
        return Err(usage());
    }
    Ok(Some(args.remove(i)))
}
impl Command {
    fn new(op: &'static str, body: Value) -> Self {
        Self { op, body }
    }
    pub fn parse(args: &[String]) -> Result<Self, CliError> {
        let mut args: Vec<_> = args.iter().map(String::as_str).collect();
        let team = flag(&mut args, "--team")?;
        let (op, mut body) = match args.as_slice() {
            ["team", "list"] => ("team.list", json!({})),
            ["team", "create", name] if argument(name) => ("team.create", json!({"name":name})),
            ["team", "invite", "--link", rest @ ..] => ("team.invite", link(rest)?),
            ["team", "invite", email] if argument(email) && email.contains('@') => {
                ("team.invite", json!({"email":email}))
            }
            ["team", "invites"] => ("team.invites", json!({})),
            ["team", "revoke-invite"] => ("team.revoke-invite", json!({"code":code()?})),
            ["team", "members"] => ("team.members", json!({})),
            ["team", "remove", user] if argument(user) && id(user) => {
                ("team.remove", json!({"accountId":user}))
            }
            ["team", "role", user, role @ ("admin" | "member")] if argument(user) && id(user) => {
                ("team.role", json!({"accountId":user,"role":role}))
            }
            ["team", "transfer", user] if argument(user) && id(user) => {
                ("team.transfer", json!({"accountId":user}))
            }
            ["team", "leave"] => ("team.leave", json!({})),
            ["team", "delete"] => ("team.delete", json!({})),
            ["token", "list"] => ("token.list", json!({})),
            ["token", "create"] => ("token.create", json!({})),
            ["token", "create", name] if argument(name) => ("token.create", json!({"name":name})),
            ["token", "revoke", token] if argument(token) && id(token) => {
                ("token.revoke", json!({"tokenId":token}))
            }
            ["status"] => ("status", json!({})),
            ["announce", message, rest @ ..] if argument(message) => {
                ("announce", announcement(message, rest)?)
            }
            ["feedback", kind @ ("bug" | "suggestion" | "other"), message] if argument(message) => {
                ("feedback", json!({"type":kind,"body":message}))
            }
            _ => return Err(usage()),
        };
        if let Some(team) = team {
            if !id(team) || matches!(op, "team.list" | "team.create") {
                return Err(usage());
            }
            body["workspaceId"] = json!(team);
        }
        Ok(Self::new(op, body))
    }
}
fn link(rest: &[&str]) -> io::Result<Value> {
    let mut args = rest.to_vec();
    let mut body = json!({});
    for (key, field) in [("--days", "expiresInDays"), ("--uses", "maxUses")] {
        if let Some(v) = flag(&mut args, key)? {
            body[field] = json!(v.parse::<u32>().ok().filter(|n| *n > 0).ok_or_else(usage)?);
        }
    }
    if !args.is_empty() {
        return Err(usage());
    }
    Ok(body)
}
fn announcement(message: &str, rest: &[&str]) -> io::Result<Value> {
    let mut args = rest.to_vec();
    let mut body = json!({"body":message});
    for (key, field) in [("--repo", "repo"), ("--target", "targetAgentName")] {
        if let Some(v) = flag(&mut args, key)? {
            body[field] = json!(v);
        }
    }
    if !args.is_empty() {
        return Err(usage());
    }
    Ok(body)
}
fn require(profile: &Profile, target: &str) -> io::Result<()> {
    if !(profile.confirm)(target)? {
        return Err(io::Error::other("Cancelled. No change made."));
    }
    Ok(())
}
pub fn execute(mut command: Command, profile: &Profile) -> Result<Output, CliError> {
    if !profile.hosted {
        return management::send(command, profile);
    }
    let op = command.op;
    let scoped = matches!(op, "status" | "announce")
        || (op.starts_with("team.") && !matches!(op, "team.create" | "team.list"));
    if scoped && command.body.get("workspaceId").is_none() {
        let list = management::send(Command::new("team.list", json!({})), profile)?;
        let [team] = list["workspaces"].as_array().unwrap().as_slice() else {
            return Err(io::Error::other(
                "Choose --team ID from shepherd team list.",
            ));
        };
        let selected = team["id"].as_str().filter(|s| id(s)).ok_or_else(usage)?;
        eprintln!("Selected team {} ({selected})", team["name"]);
        if !matches!(
            op,
            "status"
                | "team.members"
                | "team.invites"
                | "team.leave"
                | "team.delete"
                | "team.revoke-invite"
        ) {
            require(profile, selected)?;
        }
        command.body["workspaceId"] = json!(selected);
    }
    let target = match op {
        "team.remove" | "team.role" | "team.transfer" => Some("accountId"),
        "token.revoke" => Some("tokenId"),
        "team.leave" | "team.delete" | "team.revoke-invite" => Some("workspaceId"),
        _ => None,
    };
    if let Some(key) = target {
        eprintln!(
            "{op} in {}",
            command.body["workspaceId"].as_str().unwrap_or("account")
        );
        require(profile, command.body[key].as_str().ok_or_else(usage)?)?;
    }
    management::send(command, profile)
}

fn confirm(target: &str) -> io::Result<bool> {
    Ok(input(&format!("Type {target} to confirm:"))? == target)
}
fn print(value: Output) -> io::Result<()> {
    writeln!(io::stdout().lock(), "{value:#}")
}
pub fn run(args: &[String]) -> io::Result<()> {
    let strings: Vec<_> = args.iter().map(String::as_str).collect();
    if strings.iter().any(|arg| matches!(*arg, "--help" | "-h")) {
        println!("{USAGE}");
        return Ok(());
    }
    let browser = browser_path(&strings)?;
    if let Some(path) = browser {
        return Ok(login::browser_action(&path)?);
    }
    let command = Command::parse(args)?;
    if let Some(token) = env::var_os("TEAM_TOKEN") {
        if env::var_os("SHEPHERD_TOKEN").is_some() {
            return Err(usage());
        }
        let hub =
            context::origin(&context::Launch::capture()?).map_err(|e| io::Error::other(e.0))?;
        let token = token.to_str().filter(|s| !s.is_empty()).ok_or_else(usage)?;
        return print(execute(
            command,
            &Profile {
                hosted: false,
                console: "",
                request: &|path, body| management::request(&hub, token, path, body),
                confirm: &confirm,
                save: &|_, _| Err(usage()),
            },
        )?);
    }
    let device = login::management()?;
    let revoked = (command.op == "token.revoke")
        .then(|| device.token_key(command.body["tokenId"].as_str().unwrap()));
    let result = execute(
        command,
        &Profile {
            hosted: true,
            console: device.console(),
            request: &|path, body| {
                management::request(device.console(), device.management_token(), path, body)
            },
            confirm: &confirm,
            save: &|id, token| {
                let key = device.token_key(id);
                Vault.write(&key, token)?;
                Ok(key)
            },
        },
    )?;
    if let Some(key) = revoked {
        Vault
            .delete(&key)
            .map_err(|_| io::Error::other("Token revoked, but local credential removal failed."))?;
    }
    print(result)
}

fn browser_path(strings: &[&str]) -> io::Result<Option<String>> {
    Ok(match strings {
        ["team", "accept"] => Some(format!("/shepherd/join/{}", code()?)),
        ["account", "delete"] => Some("/shepherd/account/delete".into()),
        ["billing"] => {
            eprintln!(
                "On the board, select Config, then Billing. On the account page, select Billing."
            );
            Some("/shepherd".into())
        }
        _ => None,
    })
}

#[test]
fn billing_uses_the_shared_entry_for_legacy_board_and_migrated_account_home() {
    let path = browser_path(&["billing"]).unwrap().unwrap();
    for console in ["https://legacy.example", "https://migrated.example"] {
        let target = url::Url::parse(&format!("{console}{path}")).unwrap();
        assert_eq!(target.as_str(), format!("{console}/shepherd"));
    }
    assert!(browser_path(&["billing", "extra"]).unwrap().is_none());
}
