use shepherd::install::{ClientKind::*, apply, restore};
use std::{fs, process::Command};

#[test]
fn custom_hook() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("space é");
    fs::create_dir_all(home.join(".codex")).unwrap();
    let path = home.join(".codex/config.toml");
    let original = "# keep\r\n[mcp_servers.shepherd]\r\ncommand='npx' # pinned\r\nargs=['-y','--package=@korso/shepherd','shepherd-mcp']\r\n[mcp_servers.shepherd.env]\r\nTEAM_TOKEN='fixture'\r\n[[hooks.SessionStart]]\r\n[[hooks.SessionStart.hooks]]\r\ntype='command'\r\ncommand='custom shepherd-inbox-hook'\r\n";
    fs::write(&path, original).unwrap();
    let clients = [Codex, Claude, Cursor, Pi];
    let first = apply(&home, &clients).unwrap();
    assert!(!first.conflicts.is_empty());
    let extension =
        fs::read_to_string(home.join(".pi/agent/extensions/shepherd-inbox.js")).unwrap();
    for part in [
        "before_agent_start",
        "ctx.cwd",
        "event.systemPrompt",
        "inbox-hook",
        "JSON.parse",
    ] {
        assert!(extension.contains(part));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file = home
            .join(".shepherd/backups")
            .join(format!("{}.json", first.id.as_ref().unwrap()));
        assert_eq!(fs::metadata(file).unwrap().permissions().mode() & 0o077, 0);
    }
    let migrated = fs::read_to_string(&path).unwrap();
    for keep in [
        "# keep",
        "# pinned",
        "fixture",
        "custom shepherd-inbox-hook",
        "mcp",
    ] {
        assert!(migrated.contains(keep));
    }
    assert!(!migrated.contains("npx"));
    assert!(apply(&home, &clients).unwrap().id.is_none());
    let json: serde_json::Value =
        serde_json::from_slice(&fs::read(home.join(".cursor/mcp.json")).unwrap()).unwrap();
    let bin = json["mcpServers"]["shepherd"]["command"].as_str().unwrap();
    assert!(std::path::Path::new(bin).is_absolute());
    let temp = tempfile::tempdir().unwrap();
    let sandbox = temp.path();
    let output = Command::new(env!("CARGO_BIN_EXE_shepherd"))
        .args(["install", "cursor"])
        .env("HOME", sandbox)
        .env("USERPROFILE", sandbox)
        .current_dir(sandbox)
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output);
    let config: serde_json::Value =
        serde_json::from_slice(&fs::read(sandbox.join(".cursor/mcp.json")).unwrap()).unwrap();
    let bin = config["mcpServers"]["shepherd"]["command"]
        .as_str()
        .unwrap();
    assert!(
        Command::new(bin)
            .args(["inbox-hook", "cursor"])
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .current_dir(&home)
            .output()
            .unwrap()
            .status
            .success()
    );
    fs::write(&path, "edited").unwrap();
    assert!(restore(&first).is_err());
    assert!(home.join(".cursor/mcp.json").exists());
    fs::write(&path, migrated).unwrap();
    restore(&first).unwrap();
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    assert!(!home.join(".cursor/mcp.json").exists());
}
#[test]
fn malformed_later_client() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join(".claude.json"), "{").unwrap();
    assert!(apply(home.path(), &[Cursor, Claude]).is_err());
    assert!(!home.path().join(".cursor/mcp.json").exists());
}

#[test]
fn recognized_and_removed_hooks() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    for dir in [
        ".codex",
        ".cursor",
        ".shepherd/hooks",
        ".pi/agent/extensions",
    ] {
        fs::create_dir_all(home.join(dir)).unwrap();
    }
    let codex = home.join(".codex/config.toml");
    fs::write(&codex,"# Added by Shepherd: delivers teammate announcements to the agent. Remove to disable.\n[[hooks.UserPromptSubmit]]\ncommand = [\"npx\", \"-y\", \"--package=@korso/shepherd@0.1.2\", \"shepherd-inbox-hook\"]\n").unwrap();
    let cursor = home.join(".cursor/hooks.json");
    fs::write(&cursor,r#"{"hooks":{"beforeSubmitPrompt":[{"command":"other"},{"command":"npx -y --package=@korso/shepherd shepherd-inbox-hook"}]}}"#).unwrap();
    fs::write(home.join(".shepherd/hooks/claude.json"), "{}").unwrap();
    let extension = home.join(".pi/agent/extensions/shepherd-inbox.js");
    fs::write(&extension, "// mine").unwrap();
    let first = apply(home, &[Codex, Cursor, Claude, Pi]).unwrap();
    assert_eq!(first.conflicts.len(), 1);
    let body = fs::read_to_string(&codex).unwrap();
    assert_eq!(body.matches("inbox-hook codex").count(), 3);
    assert!(!body.contains("npx"));
    assert_eq!(fs::read_to_string(extension).unwrap(), "// mine");
    assert!(!home.join(".claude/settings.json").exists());
    let body = fs::read_to_string(&cursor).unwrap();
    assert!(body.contains("other") && body.contains("inbox-hook cursor") && !body.contains("npx"));
    fs::remove_file(&cursor).unwrap();
    let before = fs::read_to_string(&codex).unwrap();
    let second = apply(home, &[Codex, Cursor]).unwrap();
    assert_eq!(before, fs::read_to_string(&codex).unwrap());
    assert!(second.id.is_none());
    assert!(!cursor.exists());
}

#[test]
fn disabled_hooks() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    fs::create_dir(home.join(".codex")).unwrap();
    let path = home.join(".codex/config.toml");
    fs::write(&path, "[features]\nhooks = false\n").unwrap();
    fs::write(home.join(".claude.json"),r#"{"mcpServers":{"shepherd":{"command":"shepherd-mcp","env":{"SHEPHERD_NO_AUTO_HOOKS":"1","TEAM_TOKEN":"fixture"}}}}"#).unwrap();
    apply(home, &[Codex, Claude]).unwrap();
    assert!(!home.join(".claude/settings.json").exists());
    assert!(
        fs::read_to_string(home.join(".claude.json"))
            .unwrap()
            .contains("fixture")
    );
    assert!(!fs::read_to_string(path).unwrap().contains("inbox-hook"));
}

#[cfg(windows)]
#[test]
fn late_sharing_violation_rolls_back_earlier_files() {
    use std::os::windows::fs::OpenOptionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let file = home.join(".claude.json");
    fs::write(&file, "{}").unwrap();
    let _reader = fs::File::options()
        .read(true)
        .share_mode(1)
        .open(&file)
        .unwrap();
    let err = apply(home, &[Cursor, Claude]).err().unwrap();
    assert!(err.to_string().contains("rollback incomplete: false"));
    assert!(!home.join(".cursor/mcp.json").exists());
    assert!(!home.join(".cursor/hooks.json").exists());
    assert_eq!(fs::read_to_string(file).unwrap(), "{}");
}
