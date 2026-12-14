//! Worktree-local markers and user-local answers, compatible with the npm client.
use crate::{
    context::{Context, Launch},
    git,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

pub(crate) fn read_json(path: &Path) -> Option<Value> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(65537)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 65536 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}
pub(crate) fn write_json(path: &Path, value: Value) -> io::Result<()> {
    let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    writeln!(file, "{value}")?;
    file.persist(path)?;
    Ok(())
}
pub(crate) fn slug(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
pub(crate) fn marker(root: &Path) -> Option<String> {
    read_json(&root.join(".shepherd"))?["workspace"]
        .as_str()
        .filter(|s| slug(s))
        .map(String::from)
}
fn decline_path(input: &Launch, root: &Path) -> Option<PathBuf> {
    let normalized = root.to_str()?;
    #[cfg(windows)]
    let normalized = normalized
        .trim_start_matches(r"\\?\")
        .replace('/', r"\")
        .to_lowercase();
    let hash = format!("{:x}", Sha256::digest(normalized.as_bytes()));
    Some(
        input
            .home
            .as_ref()?
            .join(".shepherd/declined")
            .join(&hash[..16]),
    )
}
pub(crate) fn declined(input: &Launch, root: Option<&Path>, linked: bool) -> bool {
    let Some(file) = root.and_then(|r| decline_path(input, r)) else {
        return false;
    };
    if linked {
        let _ = fs::remove_file(file);
        return false;
    }
    read_json(&file).is_some_and(|v| v["declinedAt"].is_string())
}
pub fn link(ctx: &mut Context, workspace: &str) -> io::Result<()> {
    if !slug(workspace) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let root = ctx.root.as_deref().ok_or(io::ErrorKind::NotFound)?;
    write_json(&root.join(".shepherd"), json!({"workspace":workspace}))?;
    ctx.declined = declined(&ctx.launch, Some(root), true);
    ctx.workspace = workspace.into();
    ctx.linked = true;
    Ok(())
}
pub fn unlink(ctx: &mut Context) -> io::Result<()> {
    if let Some(root) = &ctx.root
        && let Err(e) = fs::remove_file(root.join(".shepherd"))
        && e.kind() != io::ErrorKind::NotFound
    {
        return Err(e);
    }
    ctx.linked = false;
    decline(ctx)
}
pub fn decline(ctx: &mut Context) -> io::Result<()> {
    if ctx.linked {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    ctx.declined = true;
    if let Some(file) = ctx
        .root
        .as_deref()
        .and_then(|r| decline_path(&ctx.launch, r))
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        write_json(&file, json!({"declinedAt":now.as_millis().to_string()}))?;
    }
    Ok(())
}

pub struct Tripwire(Option<HashSet<String>>);
impl Tripwire {
    pub fn start(ctx: &Context) -> Self {
        Self(if ctx.linked || ctx.declined {
            None
        } else {
            git::edits(&ctx.launch)
        })
    }
    /// Poll every 30 seconds when the client supports elicitation.
    pub fn poll(&mut self, ctx: &Context) -> bool {
        if ctx.linked || ctx.declined {
            self.0 = None;
        }
        let Some(baseline) = &self.0 else {
            return false;
        };
        if git::edits(&ctx.launch).is_some_and(|paths| !paths.is_subset(baseline)) {
            self.0 = None;
            return true;
        }
        false
    }
}
pub const NEVER: &str = "No — don't ask again";
pub fn popup(repo: &str, slugs: &[String]) -> Option<Value> {
    let mut choices: Vec<_> = slugs
        .iter()
        .map(String::as_str)
        .filter(|s| slug(s))
        .collect();
    if choices.is_empty() {
        return None;
    }
    choices.push(NEVER);
    Some(
        json!({"message":format!("Shepherd: \"{repo}\" isn't linked to a team workspace, so teammates can't see the work happening here. Link it to start coordinating? This writes a small .shepherd file naming the workspace (commit it so teammates inherit the link). Dismiss to decide later — you'll be asked again next session."),
"requestedSchema":{"type":"object","properties":{"decision":{"type":"string","title":"Workspace","description":format!("Use the arrow keys (→) to view your workspaces. Pick one to link this repo, or \"{NEVER}\"."),"enum":choices}},"required":["decision"]}}),
    )
}
pub fn decision<'a>(response: &'a Value, slugs: &[String]) -> Option<&'a str> {
    let choice = response["content"]["decision"].as_str()?;
    (response["action"] == "accept"
        && (choice == NEVER || (slug(choice) && slugs.iter().any(|s| s == choice))))
    .then_some(choice)
}
