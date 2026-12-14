use shepherd::{
    consent::{self, Tripwire},
    context::{Context, Launch, resolve},
    git,
};
use std::{fs, path::Path, process::Command};
fn launch(dir: &Path, home: &Path) -> Launch {
    let mut l = Launch::capture().unwrap();
    l.cwd = dir.into();
    l.home = Some(home.into());
    l.env
        .retain(|k, _| matches!(k.as_str(), "PATH" | "SystemRoot" | "TEMP" | "TMP"));
    for (key, value) in [
        ("HUB_URL", "http://localhost:8080"),
        ("TEAM_TOKEN", "fixture"),
        ("WORKSPACE", "fallback"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ] {
        l.env.insert(key.into(), value.into());
    }
    l
}
fn run(dir: &Path, args: &[&str]) {
    assert!(
        Command::new("git")
            .env_clear()
            .envs(
                ["PATH", "SystemRoot", "TEMP", "TMP"]
                    .into_iter()
                    .filter_map(|key| std::env::var_os(key).map(|value| (key, value)))
            )
            .env("HOME", dir)
            .env("USERPROFILE", dir)
            .current_dir(dir)
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join("missing"))
            .status()
            .unwrap()
            .success()
    );
}
fn init(dir: &Path) {
    run(dir, &["init", "-b", "main"]);
    run(dir, &["config", "user.name", "José Lee"]);
    run(dir, &["config", "user.email", "fixture@example.invalid"]);
    run(dir, &["commit", "--allow-empty", "-m", "base"]);
}
fn two_worktrees(name: &str, first: &str, second: &str) -> [Context; 2] {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    let a = home.join(name);
    let b = home.join("other");
    fs::create_dir(&a).unwrap();
    init(&a);
    run(
        &a,
        &[
            "remote",
            "add",
            "origin",
            "https://example.invalid/org/Test.git",
        ],
    );
    run(&a, &["switch", "-c", first]);
    run(&a, &["worktree", "add", "-b", second, b.to_str().unwrap()]);
    fs::write(
        a.join(".shepherd"),
        r#"{"workspace":"marker-wins","HUB_URL":"http://evil.invalid"}"#,
    )
    .unwrap();
    let [left, right] = [a, b].map(|dir| resolve(launch(&dir, home)).unwrap());
    assert_eq!(left.repo, "test");
    assert_eq!(left.human, name);
    assert_eq!(left.hub_url, "http://localhost:8080");
    assert_eq!(resolve(launch(home, home)).unwrap().human, name);
    [left, right]
}
#[test]
fn sibling_worktrees() {
    let [a, b] = two_worktrees("José Lee", "feature/a", "feature/b");
    assert_ne!(a.branch, b.branch);
    assert_eq!(a.repo, b.repo);
    assert_eq!(a.workspace, "marker-wins");
    assert!(!b.linked);
}
fn prompts_after_edit(decline: bool) -> usize {
    let tmp = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init(root);
    let sub = root.join("sub");
    fs::create_dir(&sub).unwrap();
    let mut ctx = resolve(launch(&sub, home.path())).unwrap();
    if decline {
        consent::decline(&mut ctx).unwrap();
    }
    let ctx = resolve(launch(&sub, home.path())).unwrap();
    let mut watch = Tripwire::start(&ctx);
    fs::write(sub.join("new"), "edit").unwrap();
    (0..2).filter(|_| watch.poll(&ctx)).count()
}
#[test]
fn declined_subdir() {
    assert_eq!(prompts_after_edit(true), 0);
}
#[test]
fn one_prompt() {
    assert_eq!(prompts_after_edit(false), 1);
}
#[test]
fn overrides_and_guard() {
    let tmp = tempfile::tempdir().unwrap();
    let mut l = launch(tmp.path(), tmp.path());
    l.env
        .insert("HUB_URL".into(), "http://localhost.example.org".into());
    assert!(resolve(l.clone()).is_err());
    for (k, v) in [
        ("SHEPHERD_ALLOW_INSECURE_HTTP", "yes"),
        ("HUMAN", "sam"),
        ("REPO", "org/App"),
        ("BRANCH", "test"),
        ("SHEPHERD_TOKEN", "preferred"),
    ] {
        l.env.insert(k.into(), v.into());
    }
    let c = resolve(l.clone()).unwrap();
    assert!(c.token == "preferred");
    assert_eq!((&*c.human, &*c.repo, &*c.branch), ("sam", "app", "test"));
    assert!(git::report(&c).is_none());
    assert!(!c.linked);
    l.env.remove("TEAM_TOKEN");
    l.env.remove("SHEPHERD_TOKEN");
    assert!(resolve(l).is_err());
}
#[test]
fn trims_report() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = tmp.path();
    init(root);
    run(
        root,
        &[
            "remote",
            "add",
            "origin",
            "https://user:secret@host.invalid",
        ],
    );
    let mut l = launch(root, home.path());
    l.env.insert("BASE_BRANCH".into(), "main".into());
    run(root, &["switch", "-c", "feature"]);
    fs::write(root.join("file"), "v").unwrap();
    run(root, &["add", "file"]);
    run(root, &["commit", "-m", "first"]);
    let ctx = resolve(l).unwrap();
    assert!(!ctx.repo.contains("secret"));
    assert_eq!(git::report(&ctx).unwrap().entries[0].paths, ["file"]);
    for i in 0..501 {
        fs::write(root.join(format!("{i}{}", "x".repeat(110))), "v").unwrap();
    }
    let report = git::report(&ctx).unwrap();
    assert!(report.truncated);
    assert!(serde_json::to_vec(&report).unwrap().len() <= 49152);
}

#[test]
fn explicit_choices_and_unlink() {
    use serde_json::json;
    let tmp = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let root = tmp.path();
    fs::create_dir(root.join(".git")).unwrap();
    fs::write(root.join(".shepherd"), r#"{"workspace":"bad/slug"}"#).unwrap();
    let mut l = launch(root, home.path());
    l.env.remove("PATH");
    let mut ctx = resolve(l.clone()).unwrap();
    assert!(!ctx.linked && !ctx.declined);
    let choices = ["team".to_string()];
    assert!(consent::popup("repo", &[]).is_none());
    let prompt = consent::popup("repo", &choices).unwrap();
    assert_eq!(
        prompt["requestedSchema"]["properties"]["decision"]["enum"],
        json!(["team", consent::NEVER])
    );
    let answer =
        |action: &str, choice: &str| json!({"action":action,"content":{"decision":choice}});
    assert!(consent::decision(&answer("cancel", "team"), &choices).is_none());
    assert!(consent::decision(&answer("accept", "other"), &choices).is_none());
    let reply = answer("accept", "team");
    consent::link(&mut ctx, consent::decision(&reply, &choices).unwrap()).unwrap();
    assert!(resolve(l.clone()).unwrap().linked);
    assert!(consent::decline(&mut ctx).is_err());
    consent::unlink(&mut ctx).unwrap();
    let dormant = resolve(l.clone()).unwrap();
    assert!(dormant.declined && !dormant.linked);
    consent::link(&mut ctx, "team").unwrap();
    fs::remove_file(root.join(".shepherd")).unwrap();
    assert!(!resolve(l).unwrap().declined);
}
#[cfg(unix)]
#[test]
fn stalled_git_omits_report() {
    use std::time::{Duration, Instant};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let mut l = launch(root, root);
    for (k, v) in [
        ("HUMAN", "fixture"),
        ("REPO", "repo"),
        ("BRANCH", "main"),
        ("PATH", root.to_str().unwrap()),
    ] {
        l.env.insert(k.into(), v.into());
    }
    // Create the executable in a single-threaded child. An unrelated fork during
    // fs::write can inherit the writable fd until exec and cause ETXTBSY here.
    let script = r#"#!/bin/sh
(
    trap "" PIPE
    : > ready
    i=0
    while [ ! -f probe ]; do
        i=$((i+1))
        if [ "$i" -gt 200 ]; then exit 1; fi
        /bin/sleep 0.05
    done
    if echo probe 2>/dev/null; then echo open > pending; else echo closed > pending; fi
    /bin/mv pending result
) &
wait
"#
    .replace("\r\n", "\n");
    let created = Command::new("/bin/sh")
        .env_clear()
        .current_dir(root)
        .args([
            "-c",
            r#"printf '%s' "$1" > git && /bin/chmod 700 git"#,
            "fixture",
            &script,
        ])
        .status()
        .expect("spawn fixture writer");
    assert!(
        created.success(),
        "could not install fixture Git: {created}"
    );
    let ctx = resolve(l).unwrap();
    let start = Instant::now();
    assert!(git::report(&ctx).is_none());
    let elapsed = start.elapsed();
    assert!(
        root.join("ready").is_file(),
        "fixture descendant did not start before report returned in {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(2) && elapsed < Duration::from_secs(8),
        "expected Git timeout, got {elapsed:?}"
    );
    // Probe only after report returned. A leaked reader would accept the write.
    fs::write(root.join("probe"), "").expect("release descendant");
    let result = root.join("result");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !result.exists() {
        assert!(
            Instant::now() < deadline,
            "fixture descendant started but failed to publish its pipe probe"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        fs::read_to_string(result)
            .expect("read descendant probe")
            .trim(),
        "closed",
        "Git reader still held the pipe after timeout"
    );
}
