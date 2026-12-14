//! Daemon-side Git reads. Each subprocess inherits only its relay's scoped settings.
use crate::{
    context::{Context, GIT_ENV, Launch},
    wire::{
        CHANGE_REPORT_MAX_BYTES, ChangeReport, ChangeReportEntry, ChangeReportEntryKind as Kind,
    },
};
use std::{
    collections::HashSet,
    io::Read,
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    sync::{Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

static AVAILABLE: Mutex<usize> = Mutex::new(4);
static WAKE: Condvar = Condvar::new();
struct Permit;
impl Permit {
    fn acquire() -> Self {
        let mut slots = WAKE
            .wait_while(AVAILABLE.lock().unwrap(), |n| *n == 0)
            .unwrap();
        *slots -= 1;
        Self
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        *AVAILABLE.lock().unwrap() += 1;
        WAKE.notify_one();
    }
}

fn run(l: &Launch, args: &[&str]) -> Result<Option<String>, ()> {
    let _permit = Permit::acquire();
    let exe = if cfg!(windows) { "git.exe" } else { "git" };
    let path = std::env::split_paths(l.get("PATH").ok_or(())?)
        .filter(|p| p.is_absolute())
        .map(|p| p.join(exe))
        .find(|p| p.is_file())
        .ok_or(())?;
    let mut cmd = Command::new(path);
    cmd.current_dir(&l.cwd)
        .env_clear()
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.quotePath=false",
        ])
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    for k in GIT_ENV {
        if let Some(v) = l.get(k) {
            cmd.env(k, v);
        }
    }
    if let Some(home) = &l.home {
        cmd.env("HOME", home).env("USERPROFILE", home);
    }
    cmd.env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }
    let mut child = cmd.spawn().map_err(|_| ())?;
    let result = collect(&mut child);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    result
}

// Read on the caller's thread. A descendant may retain the write end after Git
// exits, so a blocking read_to_end (even on a helper thread) is not bounded.
fn collect(child: &mut Child) -> Result<Option<String>, ()> {
    const LIMIT: usize = 64 * 1024 * 1024;
    let mut stdout = child.stdout.take().unwrap();
    let mut data = Vec::new();
    let mut buf = [0; 16384];
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut eof = false;
    while Instant::now() < deadline {
        if !eof && readable(&stdout)? {
            let n = stdout.read(&mut buf).map_err(|_| ())?;
            if data.len() + n > LIMIT {
                return Err(());
            }
            if n > 0 {
                data.extend_from_slice(&buf[..n]);
                continue;
            }
            eof = true;
        }
        if eof && let Some(status) = child.try_wait().map_err(|_| ())? {
            return Ok(status
                .success()
                .then(|| String::from_utf8_lossy(&data).into_owned()));
        }
        thread::sleep(Duration::from_millis(2));
    }
    Err(())
}

#[cfg(unix)]
fn readable(stdout: &ChildStdout) -> Result<bool, ()> {
    use std::os::fd::AsRawFd;
    let mut pollfd = libc::pollfd {
        fd: stdout.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one live descriptor and one writable pollfd, with no other reader.
    match unsafe { libc::poll(&mut pollfd, 1, 0) } {
        0 => Ok(false),
        1 => Ok(true), // POLLHUP also allows an immediate EOF read.
        _ => Err(()),
    }
}

#[cfg(windows)]
fn readable(stdout: &ChildStdout) -> Result<bool, ()> {
    use std::{os::windows::io::AsRawHandle, ptr::null_mut};
    use windows_sys::Win32::{
        Foundation::{ERROR_BROKEN_PIPE, GetLastError},
        System::Pipes::PeekNamedPipe,
    };
    let mut available = 0;
    // SAFETY: the pipe handle stays live and the only output pointer is writable.
    unsafe {
        if PeekNamedPipe(
            stdout.as_raw_handle(),
            null_mut(),
            0,
            null_mut(),
            &mut available,
            null_mut(),
        ) != 0
        {
            Ok(available > 0)
        } else if GetLastError() == ERROR_BROKEN_PIPE {
            Ok(true) // ChildStdout maps ERROR_BROKEN_PIPE to EOF.
        } else {
            Err(())
        }
    }
}
pub(crate) fn read(l: &Launch, args: &[&str]) -> Option<String> {
    run(l, args).ok()??.trim().to_owned().into()
}
pub(crate) fn branch(l: &Launch) -> Option<String> {
    read(l, &["rev-parse", "--abbrev-ref", "HEAD"]).filter(|s| !s.is_empty())
}
pub(crate) fn human(l: &Launch) -> Option<String> {
    read(l, &["rev-parse", "--is-inside-work-tree"])?;
    ["user.name", "user.email"].iter().find_map(|key| {
        let name = read(l, &["config", key])?;
        let local = name.split('@').next()?.trim();
        (!local.is_empty()).then(|| local.into())
    })
}
fn remote(s: &str) -> Option<String> {
    let clean = s.split(['?', '#']).next()?;
    let path = if let Some((_, host)) = clean.split_once("://") {
        host.split_once('/')?.1
    } else if let Some((user, host)) = clean
        .split_once('@')
        .filter(|(user, _)| !user.contains('/'))
    {
        if user.is_empty() {
            return None;
        }
        host.split_once(':')?.1
    } else {
        clean.split_once('/')?.1
    };
    let mut segments = path.rsplit('/').filter(|s| !s.is_empty());
    let name = segments.next()?;
    segments.next()?;
    (!name.contains(['@', ':']) && !name.contains(char::is_control)).then(|| name.into())
}
pub(crate) fn repo(l: &Launch) -> Option<String> {
    read(l, &["config", "--get", "remote.origin.url"])
        .and_then(|s| remote(&s))
        .or_else(|| {
            let top = read(l, &["rev-parse", "--show-toplevel"])?;
            Some(Path::new(&top).file_name()?.to_str()?.into())
        })
}
pub(crate) fn edits(l: &Launch) -> Option<HashSet<String>> {
    Some(
        run(l, &["status", "--porcelain"])
            .ok()??
            .lines()
            .filter_map(|line| line.get(3..).map(String::from))
            .collect(),
    )
}
fn base(l: &Launch) -> Result<Option<String>, ()> {
    if let Some(name) = l.get("BASE_BRANCH") {
        return Ok(Some(name.into()));
    }
    if let Some(sym) = run(l, &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"])? {
        return Ok(Some(sym.trim().trim_start_matches("refs/remotes/").into()));
    }
    for name in ["origin/main", "origin/master"] {
        if run(
            l,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/remotes/{name}"),
            ],
        )?
        .is_some()
        {
            return Ok(Some(name.into()));
        }
    }
    Ok(None)
}
fn dirty(status: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    let mut fields = status.split_terminator('\0');
    while let Some(row) = fields.next() {
        let Some(path) = row.get(3..) else {
            continue;
        };
        let source = if row[..2].contains(['R', 'C']) {
            fields.next()
        } else {
            None
        };
        for path in Some(path).into_iter().chain(source) {
            if !path.is_empty() && seen.insert(path) {
                paths.push(path.into());
            }
        }
    }
    paths
}

fn entries(out: &str, r: &mut ChangeReport) {
    let mut count = 0;
    for record in out.split('\x01').skip(1) {
        let Some((header, files)) = record.split_once('\n') else {
            continue;
        };
        let Some((sha, message)) = header.split_once('\0') else {
            continue;
        };
        let mut paths: Vec<String> = files
            .lines()
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect();
        if paths.is_empty() {
            continue;
        }
        count += 1;
        r.truncated |= paths.len() > 500 || count >= 100;
        paths.truncate(500);
        r.entries.push(ChangeReportEntry {
            kind: Kind::Committed,
            sha: Some(sha.into()),
            message: Some(message.into()),
            paths,
        });
    }
}
fn fit(mut r: ChangeReport) -> Option<ChangeReport> {
    let mut bytes = serde_json::to_vec(&r).ok()?.len();
    if bytes > CHANGE_REPORT_MAX_BYTES {
        r.truncated = true;
        bytes = serde_json::to_vec(&r).ok()?.len();
    }
    while bytes > CHANGE_REPORT_MAX_BYTES {
        let last = r.entries.last_mut()?;
        if matches!(last.kind, Kind::Committed) {
            bytes -= serde_json::to_vec(&last).ok()?.len() + usize::from(r.entries.len() > 1);
            r.entries.pop();
        } else {
            if last.paths.len() <= 1 {
                return None;
            }
            last.paths.truncate(last.paths.len().div_ceil(2));
            bytes = serde_json::to_vec(&r).ok()?.len();
        }
    }
    ChangeReport::try_from(serde_json::to_value(r).ok()?).ok()
}
/// Omit an unavailable report without disrupting presence.
pub fn report(ctx: &Context) -> Option<ChangeReport> {
    let l = &ctx.launch;
    let branch = branch(l)?;
    let head = read(l, &["rev-parse", "HEAD"])?;
    let base = base(l).ok()?;
    let mut paths =
        dirty(&run(l, &["status", "--porcelain", "-z", "--untracked-files=all"]).ok()??);
    let mut r = ChangeReport {
        branch,
        head,
        base_branch: base.clone().unwrap_or_else(|| "(unknown)".into()),
        truncated: paths.len() > 500,
        entries: vec![],
    };
    if !paths.is_empty() {
        paths.truncate(500);
        r.entries.push(ChangeReportEntry {
            kind: Kind::Uncommitted,
            sha: None,
            message: None,
            paths,
        });
    }
    if let Some(name) = base
        && !name.starts_with('-')
        && let Some(out) = run(
            l,
            &[
                "log",
                &format!("{name}..HEAD"),
                "--name-only",
                "--max-count=100",
                "--format=%x01%H%x00%s",
                "--",
            ],
        )
        .ok()?
    {
        entries(&out, &mut r);
    }
    fit(r)
}

#[test]
fn already_truncated_dirty_entry_one_byte_over_budget() {
    let mut report = ChangeReport {
        branch: "main".into(),
        head: "abcd".into(),
        base_branch: "base".into(),
        truncated: true,
        entries: vec![ChangeReportEntry {
            kind: Kind::Uncommitted,
            sha: None,
            message: None,
            paths: vec!["x".repeat(975); 50],
        }],
    };
    let extra = CHANGE_REPORT_MAX_BYTES + 1 - serde_json::to_vec(&report).unwrap().len();
    for path in &mut report.entries[0].paths[..extra % 50] {
        path.push('a');
    }
    for path in &mut report.entries[0].paths {
        path.push_str(&"a".repeat(extra / 50));
    }
    assert_eq!(
        serde_json::to_vec(&report).unwrap().len(),
        CHANGE_REPORT_MAX_BYTES + 1
    );
    report.entries.push(ChangeReportEntry {
        kind: Kind::Committed,
        sha: Some("a".repeat(40)),
        message: Some("test".into()),
        paths: vec!["test".into()],
    });
    let trimmed = fit(report).expect("retain dirty entry");
    assert_eq!(trimmed.entries[0].paths.len(), 25);
    assert!(serde_json::to_vec(&trimmed).unwrap().len() <= CHANGE_REPORT_MAX_BYTES);
}
