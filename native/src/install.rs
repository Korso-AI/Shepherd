mod claude;
mod codex;
mod cursor;
mod pi;
use crate::backup::{self, Change};
pub use crate::backup::{Backup, restore};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{self, Write},
    path::Path,
};

pub type InstallError = io::Error;
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ClientKind {
    Codex,
    Claude,
    Cursor,
    Pi,
}
use ClientKind::*;
pub(crate) const FILES: [&str; 7] = [
    ".codex/config.toml",
    ".claude.json",
    ".claude/settings.json",
    ".cursor/mcp.json",
    ".cursor/hooks.json",
    ".pi/agent/mcp.json",
    ".pi/agent/extensions/shepherd-inbox.js",
];

fn invalid() -> io::Error {
    io::Error::other("unsupported settings format")
}
fn executable(home: &Path) -> io::Result<String> {
    let src = env::current_exe()?;
    let bytes = fs::read(&src)?;
    let hash = format!("{:x}", Sha256::digest(&bytes));
    let path = backup::checked(
        home,
        &format!(
            ".shepherd/bin/{}-{}/shepherd{}",
            env!("CARGO_PKG_VERSION"),
            &hash[..16],
            env::consts::EXE_SUFFIX
        ),
    )?;
    if !path.try_exists()? {
        let dir = path.parent().unwrap();
        fs::create_dir_all(dir)?;
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(&bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            temp.as_file()
                .set_permissions(fs::Permissions::from_mode(0o700))?;
        }
        temp.as_file().sync_all()?;
        temp.persist_noclobber(&path)?;
    } else if fs::read(&path)? != bytes {
        return Err(invalid());
    }
    let path = path.to_str().ok_or_else(invalid)?;
    if path.contains(['"', '$', '\x60', '\r', '\n', '%']) {
        return Err(invalid());
    }
    Ok(path.to_owned())
}

fn package(arg: &str) -> bool {
    let Some(version) = arg.strip_prefix("--package=@korso/shepherd") else {
        return false;
    };
    version.is_empty()
        || version.strip_prefix('@').is_some_and(|v| {
            v.split('.').count() == 3
                && v.split('.')
                    .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        })
}
fn native(cmd: &str, bin: &str) -> bool {
    let Some(root) = Path::new(bin).parent().and_then(Path::parent) else {
        return false;
    };
    let path = Path::new(cmd);
    let Some(dir) = path.parent() else {
        return false;
    };
    if dir.parent() != Some(root) || path.file_name() != Path::new(bin).file_name() {
        return false;
    }
    dir.file_name()
        .and_then(|s| s.to_str())
        .and_then(|s| s.rsplit_once('-'))
        .is_some_and(|(version, hash)| {
            package(&format!("--package=@korso/shepherd@{version}"))
                && hash.len() == 16
                && hash.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

fn managed(cmd: &str, args: &[&str], bin: &str) -> bool {
    (cmd == "shepherd-mcp" && args.is_empty())
        || (cmd == "npx" && matches!(args,["-y",p,"shepherd-mcp"] if package(p)))
        || (native(cmd, bin) && args == ["mcp"])
}

struct Plan<'a> {
    home: &'a Path,
    bin: String,
    hook: String,
    client: &'static str,
    conflicts: Vec<String>,
    changes: Vec<Change>,
    disabled: bool,
    upgrading: bool,
}
impl Plan<'_> {
    fn conflict(&mut self, what: &str) {
        self.conflicts
            .push(format!("{}: preserved {what}", self.client))
    }
    fn edit(
        &mut self,
        index: usize,
        update: fn(&mut Self, Option<&str>) -> io::Result<String>,
    ) -> io::Result<()> {
        let file = FILES[index];
        let before = backup::read(&backup::checked(self.home, file)?)?;
        let after = update(self, before.as_deref())
            .map_err(|_| io::Error::other(format!("cannot migrate {file}")))?;
        if before.as_ref() != Some(&after) {
            self.changes.push(Change {
                file: file.into(),
                before,
                after,
            });
        }
        Ok(())
    }
    fn mcp(&mut self, src: Option<&str>) -> io::Result<String> {
        let raw = src.unwrap_or("{}");
        let mut doc = parse(raw)?;
        let servers = doc
            .as_object_mut()
            .ok_or_else(invalid)?
            .entry("mcpServers")
            .or_insert(json!({}))
            .as_object_mut()
            .ok_or_else(invalid)?;
        if let Some(old) = servers.get("shepherd") {
            self.upgrading = native(old["command"].as_str().unwrap_or(""), &self.bin);
            self.disabled |= old["env"]["SHEPHERD_NO_AUTO_HOOKS"] == "1";
            let args = old
                .get("args")
                .map(|a| serde_json::from_value::<Vec<String>>(a.clone()))
                .transpose()
                .map_err(|_| invalid())?
                .unwrap_or_default();
            if !managed(
                old["command"].as_str().unwrap_or(""),
                &args.iter().map(String::as_str).collect::<Vec<_>>(),
                &self.bin,
            ) {
                self.conflict("custom MCP command");
                self.disabled = true;
                return Ok(raw.into());
            }
        }
        let server = servers.entry("shepherd").or_insert(json!({}));
        server["command"] = json!(self.bin);
        server["args"] = json!(["mcp"]);
        if self.client != "claude" {
            server
                .as_object_mut()
                .ok_or_else(invalid)?
                .entry("env")
                .or_insert(json!({}))
                .as_object_mut()
                .ok_or_else(invalid)?
                .entry("PROGRAM")
                .or_insert(json!(self.client));
        }
        pretty(&doc)
    }
    fn fresh(&self) -> io::Result<bool> {
        Ok(!self.upgrading
            && !backup::checked(self.home, &format!(".shepherd/hooks/{}.json", self.client))?
                .try_exists()?)
    }
    fn owned(&self, cmd: &str) -> bool {
        let script = self.home.join(".shepherd/hooks/shepherd-inbox-hook.mjs");
        let mode = self.hook.rsplit_once(' ').unwrap().1;
        cmd.strip_prefix('"')
            .and_then(|c| c.strip_suffix(&format!("\" inbox-hook {mode}")))
            .is_some_and(|c| native(c, &self.bin))
            || cmd
                == format!(
                    "node \"{}\"",
                    script.display().to_string().replace('\\', "/")
                )
            || matches!(cmd.split(' ').collect::<Vec<_>>().as_slice(),["npx","-y",p,"shepherd-inbox-hook"] if package(p))
    }
}
fn parse(raw: &str) -> io::Result<Value> {
    serde_json::from_str(raw).map_err(|_| invalid())
}
fn pretty(doc: &Value) -> io::Result<String> {
    Ok(serde_json::to_string_pretty(doc)? + "\n")
}

pub fn apply(home: &Path, clients: &[ClientKind]) -> Result<Backup, InstallError> {
    if clients.is_empty() || !home.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let _lock = backup::lock(home)?;
    let mut plan = Plan {
        home,
        bin: executable(home)?,
        changes: vec![],
        conflicts: vec![],
        client: "",
        hook: String::new(),
        disabled: false,
        upgrading: false,
    };
    for (i, &client) in clients.iter().enumerate() {
        if clients[..i].contains(&client) {
            continue;
        }
        plan.upgrading = false;
        plan.disabled = env::var("SHEPHERD_NO_AUTO_HOOKS").as_deref() == Ok("1");
        plan.client = match client {
            Codex => "codex",
            Claude => "claude",
            Cursor => "cursor",
            Pi => "pi",
        };
        let mode = if client == Claude {
            "claude-code"
        } else {
            plan.client
        };
        plan.hook = format!("\"{}\" inbox-hook {mode}", plan.bin.replace('\\', "/"));
        if client == Codex {
            plan.edit(0, Plan::codex)?;
            continue;
        }
        let index = match client {
            Claude => 1,
            Cursor => 3,
            _ => 5,
        };
        plan.edit(index, Plan::mcp)?;
        if !plan.disabled
            && (plan.fresh()? || backup::checked(home, FILES[index + 1])?.try_exists()?)
        {
            plan.edit(
                index + 1,
                match client {
                    Claude => Plan::claude,
                    Cursor => Plan::cursor,
                    _ => Plan::pi,
                },
            )?;
        }
    }
    Ok(Backup {
        home: home.into(),
        id: backup::save(home, &plan.changes)?,
        conflicts: plan.conflicts,
    })
}

pub fn run(args: &[String]) -> io::Result<()> {
    let home = env::home_dir().ok_or_else(invalid)?;
    if let [flag, id] = args
        && flag == "--restore"
    {
        return restore(&Backup {
            home,
            id: Some(id.clone()),
            conflicts: vec![],
        });
    }
    let clients = args
        .iter()
        .map(|a| match a.as_str() {
            "codex" => Ok(Codex),
            "claude" | "claude-code" => Ok(Claude),
            "cursor" => Ok(Cursor),
            "pi" => Ok(Pi),
            _ => Err(io::Error::other(
                "install codex|claude|cursor|pi ... or install --restore ID",
            )),
        })
        .collect::<io::Result<Vec<_>>>()?;
    let backup = apply(&home, &clients)?;
    for conflict in backup.conflicts {
        eprintln!("Conflict: {conflict}")
    }
    if let Some(id) = backup.id {
        println!("Restore with shepherd install --restore {id}")
    } else {
        println!("No changes")
    }
    Ok(())
}
