//! A fresh directory per join prevents both PID reuse and re-linking from
//! inheriting old messages. The kernel releases the liveness lock on crash.
use crate::{
    consent,
    context::{Context, Launch},
    ipc::MAX_FRAME,
    wire::Announcement,
};
use serde::{Deserialize, Serialize};
use serde_json::Number;
use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;

pub(crate) static SLOTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

// Keep the queue mutation and its in-memory bookkeeping in one poll so
// cancellation cannot consume a message behind a cancelled request. Tokio
// hands the async worker to a replacement thread during the blocking section.
pub(crate) async fn disk<T>(work: impl FnOnce() -> T) -> T {
    use tokio::runtime::{Handle, RuntimeFlavor};
    let _slot = SLOTS.acquire().await.unwrap();
    if Handle::current().runtime_flavor() == RuntimeFlavor::MultiThread {
        tokio::task::block_in_place(work)
    } else {
        // Single-threaded embedders have no worker pool to hand off to.
        work()
    }
}

pub(crate) fn directory(launch: &Launch) -> Option<PathBuf> {
    launch
        .get("SHEPHERD_INBOX_DIR")
        .map(|p| launch.cwd.join(p))
        .or_else(|| Some(launch.home.as_ref()?.join(".shepherd/inbox")))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Meta {
    pub cwd: PathBuf,
    pub parent: u32,
    pub relay: u32,
    pub relay_start: Option<u64>,
    pub parent_start: Option<u64>,
    pub client: Option<String>,
    pub workspace: String,
}
struct Local {
    _live: File,
    dir: TempDir,
}

fn lock(path: &Path) -> io::Result<File> {
    let guard = File::options()
        .read(true)
        .write(true)
        .open(path.join("guard"))?;
    guard.try_lock().map_err(io::Error::from)?;
    Ok(guard)
}

fn read(path: &Path) -> io::Result<Vec<Announcement>> {
    let file = path.join("queue");
    if !file.try_exists()? {
        return Ok(vec![]);
    }
    if fs::symlink_metadata(&file)?.len() > MAX_FRAME as u64 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(serde_json::from_slice(&fs::read(file)?)?)
}

pub(crate) fn take(path: &Path) -> io::Result<Vec<Announcement>> {
    let _guard = lock(path)?;
    let items = read(path)?;
    if !items.is_empty() {
        fs::remove_file(path.join("queue"))?
    }
    Ok(items)
}
impl Local {
    fn new(ctx: &Context, client: Option<&str>) -> io::Result<Self> {
        let root = directory(&ctx.launch).ok_or(io::ErrorKind::NotFound)?;
        fs::create_dir_all(&root)?;
        let prefix = format!(
            "native-{}-{:032x}-",
            ctx.launch.pid,
            u128::from_be_bytes(ctx.launch.nonce)
        );
        let dir = tempfile::Builder::new().prefix(&prefix).tempdir_in(root)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
        }
        File::create(dir.path().join("guard"))?;
        let live = File::create(dir.path().join("live"))?;
        live.try_lock().map_err(io::Error::from)?;
        let local = Self { dir, _live: live };
        local.advertise(ctx, client)?;
        Ok(local)
    }
    fn advertise(&self, ctx: &Context, client: Option<&str>) -> io::Result<()> {
        let launch = &ctx.launch;
        let meta = Meta {
            cwd: launch.cwd.clone(),
            parent: launch.ancestry.first().copied().unwrap_or_default(),
            relay: launch.pid,
            relay_start: launch.relay_start,
            parent_start: launch.parent_start,
            client: client
                .and_then(crate::hook::kind)
                .or(launch.client.as_deref())
                .map(str::to_owned),
            workspace: ctx.workspace.clone(),
        };
        consent::write_json(&self.dir.path().join("meta"), serde_json::to_value(meta)?)
    }
    fn store(&self, items: &[Announcement]) -> io::Result<()> {
        let path = self.dir.path();
        let _guard = lock(path)?;
        let mut queue = read(path)?;
        queue.extend_from_slice(items);
        let bytes = serde_json::to_vec(&queue)?;
        if bytes.len() > MAX_FRAME / 2 {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let mut file = tempfile::NamedTempFile::new_in(path)?;
        file.write_all(&bytes)?;
        file.as_file().sync_all()?;
        file.persist(path.join("queue"))?;
        #[cfg(unix)]
        File::open(path)?.sync_all()?;
        Ok(())
    }
}

#[derive(Default)]
pub struct Mailbox {
    local: Option<Local>,
    briefing: Option<Announcement>,
    briefed: bool,
    seen: HashSet<Number>,
    recent: VecDeque<Number>,
    pub(crate) ack: Vec<Number>,
}
impl Mailbox {
    fn remember(&mut self, id: &Number) -> bool {
        if !self.seen.insert(id.clone()) {
            return false;
        }
        self.recent.push_back(id.clone());
        // Hub tools mark delivery immediately and a successful heartbeat
        // confirms the previous batch. Keep two full batches for overlap.
        if self.recent.len() > 2 * 200 {
            self.seen.remove(&self.recent.pop_front().unwrap());
        }
        true
    }
    pub(crate) fn initialize(&mut self, ctx: &Context, client: Option<&str>) {
        self.advertise(ctx, client);
        if self.briefed || client.and_then(crate::hook::kind) == Some("claude") {
            return;
        }
        self.briefed = true;
        let item = Announcement {
            id: (-1).into(),
            from_agent_name: "shepherd".into(),
            from_human: "shepherd".into(),
            target_agent_name: None,
            created_at: String::new(),
            body: format!(
                "Shepherd coordination is ACTIVE for this repository (workspace `{}`). Call `work` with a one-line intent and `pathGlobs` BEFORE changing files, including plans and design docs. Hold one claim across edits in the same area. Call `done` with its `workItemId` when complete, `announce` anything teammates need and `sync` when you resume or switch tasks. Skip `work` for read-only exploration. Coordinate conflicts or choose different work. These tools are advisory.",
                ctx.workspace
            ),
        };
        if self
            .local
            .as_ref()
            .is_none_or(|local| local.store(std::slice::from_ref(&item)).is_err())
        {
            self.briefing = Some(item);
        }
    }
    pub(crate) fn advertise(&mut self, ctx: &Context, client: Option<&str>) {
        if let Some(local) = &self.local {
            let _ = local.advertise(ctx, client);
        } else {
            self.local = Local::new(ctx, client).ok();
        }
    }
    pub(crate) fn fetched(
        &mut self,
        ctx: &Context,
        client: Option<&str>,
        items: Vec<Announcement>,
    ) {
        self.ack.clear();
        if self.local.is_none() {
            self.advertise(ctx, client)
        }
        let Some(local) = &self.local else { return };
        let mut batch = HashSet::new();
        let fresh: Vec<_> = items
            .into_iter()
            .filter(|a| !self.seen.contains(&a.id) && batch.insert(a.id.clone()))
            .collect();
        if !fresh.is_empty() && local.store(&fresh).is_ok() {
            for item in fresh {
                self.remember(&item.id);
                self.ack.push(item.id);
            }
        }
    }
    pub(crate) fn merge(&mut self, items: Vec<Announcement>) -> Vec<Announcement> {
        let mut result = self
            .local
            .as_ref()
            .and_then(|local| take(local.dir.path()).ok())
            .unwrap_or_default();
        result.extend(self.briefing.take());
        result.extend(items.into_iter().filter(|a| self.remember(&a.id)));
        result.sort_by(|a, b| {
            a.id.as_f64()
                .partial_cmp(&b.id.as_f64())
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        result
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn slow_mail_does_not_stop_other_sessions() {
    let (ready, start) = tokio::sync::oneshot::channel();
    let (resume, blocked) = std::sync::mpsc::channel();
    let slow = tokio::spawn(async move {
        disk(move || {
            ready.send(()).unwrap();
            blocked
                .recv_timeout(std::time::Duration::from_secs(3))
                .unwrap();
        })
        .await
    });
    start.await.unwrap();
    tokio::spawn(async move { resume.send(()).unwrap() })
        .await
        .unwrap();
    slow.await.unwrap();
}

#[test]
fn recent_delivery_window_is_bounded() {
    let mut mail = Mailbox::default();
    for id in 0..1000 {
        assert!(mail.remember(&id.into()));
    }
    assert_eq!(mail.seen.len(), 400);
    for id in 600..1000 {
        assert!(!mail.remember(&id.into()));
    }
}
