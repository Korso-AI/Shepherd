//! Each accepted launch owns its state. A failed switch never uses the old session.
use crate::{
    consent,
    context::Context,
    hub::{self, Error},
    wire::*,
};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

mod notice;
pub struct Session {
    pub ctx: Context,
    pub(crate) mail: crate::mailbox::Mailbox,
    pub(crate) next_beat: Option<Instant>,
    pub(crate) retries: u32,
    pub(crate) last_presence: Instant,
    pub(crate) degraded: bool,
    pub active: Option<JoinResponse>,
    pub failure: Option<Error>,
    pub client: Option<String>,
    pub tripwire: Option<consent::Tripwire>,
    pub pending: Option<(Instant, Vec<String>)>,
    pub guidance: Option<String>,
    pub(crate) notified: bool,
}
pub async fn open(ctx: Context) -> Session {
    let mut session = Session {
        ctx,
        mail: Default::default(),
        next_beat: None,
        retries: 0,
        last_presence: Instant::now(),
        degraded: false,
        active: None,
        failure: None,
        client: None,
        tripwire: None,
        pending: None,
        guidance: None,
        notified: false,
    };
    if session.ctx.linked && !session.mismatch() {
        session.join().await
    }
    session
}
impl Session {
    pub fn visible(&self) -> bool {
        self.ctx.linked || !self.ctx.declined
    }
    fn hosted(&self) -> bool {
        self.ctx.launch.get("SHEPHERD_TOKEN").is_some()
    }
    fn mismatch(&self) -> bool {
        (!self.hosted()
            && self
                .ctx
                .launch
                .get("WORKSPACE")
                .is_some_and(|w| w != self.ctx.workspace))
            || matches!(self.failure, Some(Error::Status(403 | 404)))
    }
    fn cause(&self) -> &'static str {
        match self.failure {
            Some(Error::Status(429)) => "capacity exceeded, coordination degraded",
            Some(Error::Status(401)) => "hub rejected the team token (check SHEPHERD/TEAM token)",
            Some(Error::Status(400) | Error::Malformed) => {
                "hub rejected the join (workspace/branch not allowed, or returned an invalid response)"
            }
            Some(Error::Unavailable | Error::Timeout) => "hub unreachable at startup",
            Some(_) => "join failed with an unexpected error",
            None => "coordination session not established yet",
        }
    }
    pub async fn gate(&mut self) -> Result<(), String> {
        if !self.ctx.linked {
            return Err("This repo isn't linked to a Shepherd workspace — run `link` to choose one, or `decline` to stay uncoordinated and not be asked again.".into());
        }
        if self.active.is_none()
            && self.next_beat.is_none_or(|due| Instant::now() >= due)
            && !self.mismatch()
            && matches!(
                self.failure,
                None | Some(Error::Timeout | Error::Unavailable | Error::Status(429 | 500..=599))
            )
        {
            self.join().await
        }
        if self.mismatch() {
            return Err(format!(
                "This repo is linked to `{}` but your configured token is for a different workspace — coordination disabled.",
                self.ctx.workspace
            ));
        }
        if self.active.is_none() {
            return Err(format!(
                "Shepherd coordination session not ready ({}) — proceeding uncoordinated.",
                self.cause()
            ));
        }
        Ok(())
    }
    pub async fn join(&mut self) {
        let ctx = &self.ctx;
        let mut body = json!({"workspace":ctx.workspace,"repo":ctx.repo,"branch":ctx.branch,"human":ctx.human,"program":ctx.program});
        if let Some(model) = &ctx.model {
            body["model"] = json!(model)
        }
        let result = if JoinRequest::try_from(body.clone()).is_ok() {
            hub::request(ctx, "/join", Some(body)).await
        } else {
            Err(Error::Malformed)
        };
        match result {
            Ok(active) => {
                crate::mailbox::disk(|| {
                    self.mail = Default::default();
                    self.mail.advertise(ctx, self.client.as_deref());
                })
                .await;
                self.next_beat = Some(crate::scheduler::first(ctx));
                self.degraded = false;
                self.retries = 0;
                self.last_presence = Instant::now();
                self.active = Some(active);
                self.failure = None
            }
            Err(error) => {
                self.next_beat = None;
                if error.transient() {
                    self.retry(Instant::now(), error);
                }
                self.active = None;
                self.failure = Some(error)
            }
        }
    }
    pub(crate) fn retry(&mut self, now: Instant, error: Error) {
        let delay = hub::backoff(self.retries);
        // Reserve four interactive tokens plus the join after a 429.
        let delay = if matches!(error, Error::Status(429)) {
            delay.max(Duration::from_secs(6) + hub::backoff(0))
        } else {
            delay
        };
        self.next_beat = Some(now + delay);
        self.retries = self.retries.saturating_add(1);
    }
    pub(crate) fn interrupted(&mut self) {
        self.guidance=Some("Shepherd presence interrupted. Call sync and reassert intended claims before relying on them.".into());
    }
    // Acquiring a disk slot can suspend and be cancelled. Remove all authority
    // and delivery state from the session before handing off cleanup.
    fn detach(
        &mut self,
        failure: Option<Error>,
    ) -> (Option<JoinResponse>, crate::mailbox::Mailbox) {
        self.next_beat = None;
        self.degraded = false;
        self.retries = 0;
        self.failure = failure;
        (self.active.take(), std::mem::take(&mut self.mail))
    }
    pub(crate) async fn rejected(&mut self, error: Error) {
        let (_, mail) = self.detach(Some(error));
        self.interrupted();
        let missing = error == Error::Status(404);
        if missing {
            // A lost session requires a fresh authorized join even after cancellation.
            self.retry(Instant::now(), error);
        }
        crate::mailbox::disk(move || drop(mail)).await;
        if missing {
            self.join().await;
        }
    }
    pub async fn close(&mut self) {
        let _ = tokio::time::timeout(Duration::from_secs(5), self.leave()).await;
    }
    pub async fn leave(&mut self) {
        let (active, mail) = self.detach(None);
        crate::mailbox::disk(move || drop(mail)).await;
        if let Some(active) = active {
            let _ = hub::request::<Value>(
                &self.ctx,
                "/leave",
                Some(json!({"sessionId":active.session_id})),
            )
            .await;
        }
    }
    async fn slugs(&self) -> Result<Vec<String>, Error> {
        if !self.hosted() {
            return Ok(vec![
                self.ctx.launch.get("WORKSPACE").unwrap_or("default").into(),
            ]);
        }
        let result: ListWorkspacesResponse = hub::request(&self.ctx, "/workspaces", None).await?;
        let mut names = vec![];
        for w in result.workspaces {
            if !consent::slug(&w.slug) {
                return Err(Error::Malformed);
            }
            names.push(w.slug)
        }
        Ok(names)
    }
    pub async fn link(&mut self, requested: Option<&str>) -> Result<String, String> {
        let slugs = match self.slugs().await {
            Ok(slugs) => slugs,
            Err(e) => {
                if matches!(e, Error::Status(401 | 403)) {
                    self.rejected(e).await;
                }
                return Ok(format!(
                    "Couldn't reach the coordination hub to list your workspaces — link not changed. {}",
                    e.detail("/workspaces")
                ));
            }
        };
        if slugs.is_empty() {
            return Ok("Your account isn't a member of any workspaces yet — nothing to link to. Create one in the Shepherd dashboard, then run `link` again.".into());
        }
        let Some(slug) = requested.or_else(|| (slugs.len() == 1).then_some(slugs[0].as_str()))
        else {
            return Ok(format!(
                "You're a member of multiple Shepherd workspaces:\n  - {}\n\nAsk the user which one to use for this repo, then call `link` again with it as the `workspace` argument.",
                slugs.join("\n  - ")
            ));
        };
        if !slugs.iter().any(|s| s == slug) {
            if !self.hosted() {
                let allowed = &slugs[0];
                return Ok(format!(
                    "This self-host deployment only serves the workspace `{allowed}`; you asked for `{slug}`. Choose: {allowed}"
                ));
            }
            return Ok(format!(
                "You're not a member of `{slug}`; choose one of: {}",
                slugs.join(", ")
            ));
        }
        let switching = self.ctx.workspace != slug;
        consent::link(&mut self.ctx, slug).map_err(|_| "Unable to write the repository marker.")?;
        self.pending = None;
        self.tripwire = None;
        if switching {
            self.guidance = None;
            self.leave().await
        }
        if self.active.is_none() {
            self.join().await
        }
        if self.active.is_some() {
            Ok(format!(
                "Linked this repo to `{slug}` — coordinating in `{slug}` now."
            ))
        } else {
            Ok(format!(
                "Linked this repo to `{slug}`, but coordination couldn't start just now ({}). It'll connect on your next tool call or session.",
                self.cause()
            ))
        }
    }
    pub async fn unlink(&mut self) -> Result<String, String> {
        let result = consent::unlink(&mut self.ctx);
        if !self.ctx.linked {
            self.guidance = None;
            self.leave().await;
        }
        result.map_err(|_| "Unable to remove the marker or record the local decline.")?;
        Ok("Unlinked — this repo will stay uncoordinated and won't ask again. Run `link` to re-enable.".into())
    }
    pub fn decline(&mut self) -> Result<String, String> {
        if self.ctx.linked {
            return Ok(format!(
                "Already coordinating `{}` — run `unlink` to stop coordinating this repo.",
                self.ctx.workspace
            ));
        }
        consent::decline(&mut self.ctx).map_err(|_| "Unable to record the local decline.")?;
        self.pending = None;
        self.tripwire = None;
        Ok(
            "Won't coordinate this repo or ask again. Run `link` anytime to change your mind."
                .into(),
        )
    }
    pub async fn poll(&mut self) -> Option<Value> {
        let mut trip = self.tripwire.take()?;
        let ctx = self.ctx.clone();
        let (trip, changed) = tokio::task::spawn_blocking(move || {
            let changed = trip.poll(&ctx);
            (trip, changed)
        })
        .await
        .ok()?;
        if !changed {
            self.tripwire = Some(trip);
            return None;
        }
        let slugs = self.slugs().await.ok()?;
        let params = consent::popup(&self.ctx.repo, &slugs)?;
        self.pending = Some((Instant::now(), slugs));
        Some(
            json!({"jsonrpc":"2.0","id":"shepherd-link","method":"elicitation/create","params":params}),
        )
    }
    pub async fn answer(&mut self, result: &Value) {
        let Some((start, choices)) = self.pending.take() else {
            return;
        };
        if start.elapsed() > Duration::from_secs(600) || self.ctx.linked || self.ctx.declined {
            return;
        }
        match consent::decision(result, &choices) {
            Some(consent::NEVER) => {
                let _ = self.decline();
            }
            Some(slug) => {
                if self.link(Some(slug)).await.is_ok() && self.ctx.linked {
                    self.guidance = Some(format!(
                        "The user just linked this repository to the `{slug}` workspace — coordination is NOW ACTIVE. Standing procedure from here on: call `work` (one-line intent + pathGlobs) BEFORE changing files in an area; `done` when that unit of work is complete; `announce` anything teammates need to know; `sync` when you resume or switch tasks. Start by calling `work` for the files you're editing right now."
                    ))
                }
            }
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn blocked_cleanup_cannot_retain_old_authority() {
        let tmp = tempfile::tempdir().unwrap();
        let mut launch = crate::context::Launch::capture().unwrap();
        launch.cwd = tmp.path().into();
        launch.home = Some(tmp.path().into());
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        launch.env = [
            ("TEAM_TOKEN", "fake"),
            ("HUB_URL", "http://localhost:1"),
            ("WORKSPACE", "new"),
            ("HUMAN", "tester"),
            ("BRANCH", "main"),
            ("REPO", "repo"),
        ]
        .into_iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
        let mut session = open(crate::context::resolve(launch).unwrap()).await;
        let _all = crate::mailbox::SLOTS.acquire_many(8).await.unwrap();
        for op in ["switch", "unlink", "reject", "missing"] {
            session.ctx.workspace = "old".into();
            session.ctx.linked = true;
            session.next_beat = Some(Instant::now());
            session.active = Some(
                JoinResponse::try_from(
                    json!({"sessionId":"12345678-ABCD-0000-1234-123456789abc","agentName":"test"}),
                )
                .unwrap(),
            );
            session.mail.ack.push(1.into());
            let error = Error::Status(if op == "missing" { 404 } else { 403 });
            let result = tokio::time::timeout(Duration::from_millis(10), async {
                match op {
                    "switch" => {
                        session.link(Some("new")).await.unwrap();
                    }
                    "unlink" => {
                        session.unlink().await.unwrap();
                    }
                    _ => session.rejected(error).await,
                }
            })
            .await;
            assert!(result.is_err());
            assert!(session.active.is_none(), "{op}");
            assert!(session.mail.ack.is_empty());
            assert_eq!(session.next_beat.is_some(), op == "missing");
            match op {
                "switch" => assert_eq!(session.ctx.workspace, "new"),
                "unlink" => assert!(!session.ctx.linked),
                _ => assert_eq!(session.failure, Some(error)),
            }
        }
    }
}
