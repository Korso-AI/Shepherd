//! One budget per origin and credential, including across workspace changes.
use crate::{
    context::Context,
    git,
    hub::{self, Error},
    session::Session,
    wire::{HeartbeatRequest, HeartbeatResponse},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

struct Bucket {
    last: Instant,
    tokens: f64,
    phase: u32,
}
impl Bucket {
    // A low-discrepancy sequence spreads even small simultaneous groups.
    fn stagger(&mut self) -> Duration {
        self.phase = (self.phase + 37082) % 60000;
        Duration::from_millis(self.phase.max(1) as u64)
    }

    fn take(&mut self, path: &str, now: Instant) -> Result<(), Error> {
        if now < self.last {
            return Err(Error::Status(429));
        }
        self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64()).min(60.);
        self.last = now;
        // Leave room during a burst of joins for existing sessions.
        let reserve = if matches!(path, "/join" | "/leave") {
            4.
        } else {
            0.
        };
        if self.tokens < reserve + 1. {
            return Err(Error::Status(429));
        }
        self.tokens -= 1.;
        Ok(())
    }
}
static BUCKETS: LazyLock<Mutex<HashMap<[u8; 32], Bucket>>> = LazyLock::new(Default::default);
fn with_bucket<T>(ctx: &Context, f: impl FnOnce(&mut Bucket, Instant) -> T) -> T {
    let origin = url::Url::parse(&ctx.hub_url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default();
    let key = Sha256::new()
        .chain_update(origin)
        .chain_update([0])
        .chain_update(&ctx.token)
        .finalize()
        .into();
    let mut buckets = BUCKETS.lock().unwrap();
    let now = Instant::now();
    buckets.retain(|_, b| now.saturating_duration_since(b.last).as_secs() < 120);
    f(
        buckets.entry(key).or_insert(Bucket {
            last: now,
            tokens: 60.,
            phase: 0,
        }),
        now,
    )
}
pub(crate) fn admit(ctx: &Context, path: &str) -> Result<(), Error> {
    with_bucket(ctx, |b, now| b.take(path, now))
}
pub(crate) fn throttle(ctx: &Context) {
    with_bucket(ctx, |b, now| {
        b.tokens = 0.;
        b.last = now + Duration::from_secs(1);
    })
}
pub(crate) fn first(ctx: &Context) -> Instant {
    with_bucket(ctx, |b, now| {
        let delay = if ctx.heartbeat_seconds == 60 {
            b.stagger()
        } else {
            Duration::from_secs(ctx.heartbeat_seconds)
        };
        now.checked_add(delay)
            .unwrap_or(now + Duration::from_secs(u32::MAX.into()))
    })
}
pub async fn tick(s: &mut Session, now: Instant) -> Result<(), Error> {
    let Some(active) = &s.active else {
        return Ok(());
    };
    if s.next_beat.is_none_or(|due| now < due) {
        return Ok(());
    }
    s.next_beat = now.checked_add(Duration::from_secs(s.ctx.heartbeat_seconds));
    // A timed-out blocking task can still be running. Bound those tasks
    // separately from Git's subprocess limit and skip reports on saturation.
    static REPORTS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
    let report = if let Ok(permit) = REPORTS.try_acquire() {
        let ctx = s.ctx.clone();
        tokio::time::timeout(
            Duration::from_millis(800),
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                git::report(&ctx)
            }),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
    } else {
        None
    };
    let req = HeartbeatRequest {
        session_id: active.session_id.clone(),
        change_report: report,
        deliver_announcements: Some(true),
        ack_announcement_ids: (!s.mail.ack.is_empty()).then(|| s.mail.ack.clone()),
    };
    let result: Result<HeartbeatResponse, _> =
        hub::request(&s.ctx, "/heartbeat", Some(serde_json::json!(req))).await;
    s.degraded = result.is_err();
    let mut response = result?;
    // Hooks cannot apply the MCP output filter. Remove reflected capabilities
    // before serializing anything to the user's inbox.
    for item in &mut response.announcements {
        for field in [
            &mut item.from_agent_name,
            &mut item.from_human,
            &mut item.body,
            &mut item.created_at,
        ]
        .into_iter()
        .chain(item.target_agent_name.iter_mut())
        {
            for secret in [&s.ctx.token, &active.session_id] {
                if !secret.is_empty() && field.contains(secret) {
                    *field = field.replace(secret, "[redacted]");
                }
            }
        }
    }
    s.mail
        .fetched(&s.ctx, s.client.as_deref(), response.announcements);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_budget_and_overload() {
        let start = Instant::now();
        let mut bucket = Bucket {
            last: start,
            tokens: 60.,
            phase: 0,
        };
        let mut calls = Vec::new();
        for _ in 0..32 {
            bucket.take("/join", start).unwrap();
            let offset = bucket.stagger();
            for minute in 0..10 {
                calls.push((
                    start + offset + Duration::from_secs(60 * minute),
                    "/heartbeat",
                ));
            }
        }
        for i in 0..200 {
            calls.push((start + Duration::from_secs(i * 3), "/sync"));
        }
        calls.sort();
        for (when, path) in calls {
            bucket.take(path, when).unwrap();
        }
        let now = start + Duration::from_secs(700);
        let accepted = (0..64)
            .filter(|_| bucket.take("/join", now).is_ok())
            .count();
        assert_eq!(accepted, 56);
        for path in ["/sync", "/heartbeat", "/announce", "/work"] {
            bucket.take(path, now).unwrap();
        }
        assert_eq!(bucket.take("/sync", now), Err(Error::Status(429)));
        bucket
            .take("/heartbeat", now + Duration::from_secs(1))
            .unwrap();
    }
}
