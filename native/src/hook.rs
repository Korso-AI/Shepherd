//! Local only. Resolve ambiguity before touching a queue, even when just one
//! sibling has messages. The next successful tool response is the fallback.
use crate::{consent, context::Launch, format, mailbox, mcp::SURFACE, wire::Announcement};
use serde_json::{Value, json};
use std::{
    fs::TryLockError,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

pub struct HookInput {
    pub dir: PathBuf,
    pub cwd: PathBuf,
    pub ancestry: Vec<u32>,
    pub client: Option<String>,
}

pub(crate) fn kind(name: &str) -> Option<&'static str> {
    let name = name.to_ascii_lowercase();
    ["claude", "codex", "cursor"]
        .into_iter()
        .find(|prefix| name.contains(prefix))
        .or_else(|| {
            name.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|s| s == "pi")
                .then_some("pi")
        })
}
fn same(a: &Path, b: &Path) -> bool {
    #[cfg(windows)]
    {
        let normalize = |p: &Path| {
            p.to_string_lossy()
                .trim_start_matches(r"\\?\")
                .replace('/', r"\")
                .to_lowercase()
        };
        normalize(a) == normalize(b)
    }
    #[cfg(not(windows))]
    {
        a == b
    }
}

fn select(input: &HookInput) -> Option<(PathBuf, File)> {
    let root = input.cwd.ancestors().find(|p| p.join(".git").exists())?;
    let workspace = consent::marker(root)?;
    let hint = input.client.as_deref().and_then(kind);
    let reach = match hint {
        Some("pi") => 1,
        Some("codex") => 7,
        _ => 2,
    };
    let mut best = usize::MAX;
    let mut winner = None;
    for entry in fs::read_dir(&input.dir).ok()? {
        let entry = entry.ok()?;
        if !entry.file_name().to_string_lossy().starts_with("native-")
            || !entry.file_type().ok()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        let Ok(live) = File::open(path.join("live")) else {
            continue;
        };
        match live.try_lock_shared() {
            Err(TryLockError::WouldBlock) => {}
            Ok(()) => continue,
            Err(_) => return None,
        }
        let meta: mailbox::Meta =
            serde_json::from_value(consent::read_json(&path.join("meta"))?).ok()?;
        if !same(&input.cwd, &meta.cwd) || meta.workspace != workspace {
            continue;
        }
        let client = meta.client.as_deref().and_then(kind);
        if let (Some(a), Some(b)) = (client, hint)
            && a != b
        {
            continue;
        }
        let Some(depth) = input
            .ancestry
            .iter()
            .take(reach)
            .position(|pid| *pid > 1 && meta.parent == *pid)
        else {
            continue;
        };
        let relay = meta.relay_start?;
        let parent = meta.parent_start?;
        if parent > relay
            || crate::context::ancestry::start(meta.relay)? != relay
            || crate::context::ancestry::start(meta.parent)? != parent
        {
            return None;
        }
        if depth == best {
            winner = None
        }
        if depth < best {
            best = depth;
            winner = Some((path, live))
        }
    }
    winner
}

pub fn drain(input: HookInput) -> Vec<Announcement> {
    let Some((path, _live)) = select(&input) else {
        return vec![];
    };
    mailbox::take(&path).unwrap_or_default()
}

const NUDGE: &str = "[Shepherd] This repo is not linked to a Shepherd workspace and has not been declined. Before writing files here, call the shepherd `link` tool with no argument: it auto-links if the user belongs to exactly one workspace, or lists workspaces — then ask the user \"Coordinate this repo with Shepherd? Which workspace?\" and call `link <workspace>` with their answer, or `decline` if they say no. Ask at most once per repo.";

pub fn output(launch: &Launch, client: Option<&str>, raw: &str) -> Option<Value> {
    let payload: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}')).ok()?;
    let cursor = payload["cursor_version"].is_string()
        || payload["workspace_roots"].is_array()
        || client == Some("cursor");
    let cwd = payload["cwd"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or_else(|| payload["workspace_roots"][0].as_str())?;
    #[cfg(windows)]
    let cwd = if cwd.starts_with('/') && cwd.as_bytes().get(2) == Some(&b':') {
        &cwd[1..]
    } else {
        cwd
    };
    let cwd = PathBuf::from(cwd);
    if !cwd.is_absolute() {
        return None;
    }
    let root = cwd.ancestors().find(|p| p.join(".git").exists())?;
    let mut parts = vec![];
    let marker = consent::marker(root);
    if marker.is_none()
        && matches!(
            payload["tool_name"].as_str(),
            None | Some("Edit" | "Write" | "MultiEdit" | "NotebookEdit")
        )
        && !consent::declined(launch, Some(root), false)
    {
        parts.push(NUDGE.into());
    }
    if let Some(dir) = mailbox::directory(launch) {
        let items = drain(HookInput {
            dir,
            cwd,
            ancestry: launch.ancestry.clone(),
            client: if cursor {
                Some("cursor".into())
            } else {
                client.map(str::to_owned)
            },
        });
        if !items.is_empty() {
            let count = items.len();
            let plural = if count == 1 { "" } else { "s" };
            parts.push(format::announcements(&items, false).replacen(
                "Messages for you:",
                &format!("[Shepherd] {count} announcement{plural} from your teammates:"),
                1,
            ))
        }
    }
    let text = parts.join("\n\n");
    if client == Some("pi") {
        let mut result = json!({});
        if let Some(slug) = marker {
            let procedure = SURFACE["linked"]
                .as_str()?
                .replace("`fixture`", &format!("`{slug}`"));
            result["systemPrompt"] = json!(format!(
                "{}\n\n{procedure}",
                payload["systemPrompt"].as_str().unwrap_or_default()
            ));
        }
        if !text.is_empty() {
            result["message"] = json!({"customType":"shepherd-inbox","display":true,"content":text})
        }
        return (result != json!({})).then_some(result);
    }
    if text.is_empty() {
        return None;
    }
    if cursor {
        return Some(json!({"continue":true,"additionalContext":text}));
    }
    let event = payload["hook_event_name"].as_str().unwrap_or("PreToolUse");
    Some(json!({"hookSpecificOutput":{"hookEventName":event,"additionalContext":text}}))
}

pub fn run(args: &[String]) {
    let mut raw = String::new();
    if let Ok(launch) = Launch::capture()
        && io::stdin()
            .take(crate::ipc::MAX_FRAME as u64)
            .read_to_string(&mut raw)
            .is_ok()
        && let Some(out) = output(&launch, args.first().map(String::as_str), &raw)
    {
        let _ = serde_json::to_writer(io::stdout(), &out);
    }
}
