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
    waiting: Vec<([u8; 16], Instant)>,
}
impl Bucket {
    // A low-discrepancy sequence spreads even small simultaneous groups.
    fn stagger(&mut self) -> Duration {
        self.phase = (self.phase + 37082) % 60000;
        Duration::from_millis(self.phase.max(1) as u64)
    }

    fn take(&mut self, path: &str, now: Instant, nonce: [u8; 16]) -> Result<(), Error> {
        self.waiting.retain(|(id, last)| {
            !(path == "/leave" && nonce == *id)
                && now.saturating_duration_since(*last) < Duration::from_secs(30)
        });
        if now >= self.last {
            self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64()).min(60.);
            self.last = now;
        }
        // Reserve each refill for the oldest waiting relay. A later relay may
        // still consume any surplus. Interactive calls can bypass the queue.
        let position = self.waiting.iter().position(|(id, _)| *id == nonce);
        let reserve = match path {
            "/heartbeat" => position.unwrap_or(self.waiting.len()),
            "/join" | "/leave" => 4 + self.waiting.len(),
            _ => 0,
        };
        if now < self.last || self.tokens < (reserve + 1) as f64 {
            if path == "/heartbeat" {
                match position {
                    Some(i) => self.waiting[i].1 = now,
                    None => self.waiting.push((nonce, now)),
                }
            }
            return Err(Error::Status(429));
        }
        if path == "/heartbeat"
            && let Some(i) = position
        {
            self.waiting.remove(i);
        }
        self.tokens -= 1.;
        Ok(())
    }
    fn retry(&self, nonce: [u8; 16]) -> Duration {
        let rank = self
            .waiting
            .iter()
            .position(|(id, _)| *id == nonce)
            .unwrap_or(1);
        Duration::from_secs((rank + 1).min(10) as u64)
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
            waiting: vec![],
        }),
        now,
    )
}
pub(crate) fn admit(ctx: &Context, path: &str) -> Result<(), Error> {
    with_bucket(ctx, |b, now| b.take(path, now, ctx.launch.nonce))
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
    if s.next_beat.is_none_or(|due| now < due) {
        return Ok(());
    }
    if s.active.is_none() {
        s.join().await;
        return s.failure.map_or(Ok(()), Err);
    }
    if now.saturating_duration_since(s.last_presence) >= Duration::from_secs(120) {
        s.interrupted();
    }
    let active = s.active.as_ref().unwrap();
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
    if matches!(result, Err(Error::Status(429))) {
        let delay = with_bucket(&s.ctx, |b, _| b.retry(s.ctx.launch.nonce));
        s.next_beat = Some(now.max(Instant::now()) + delay);
    }
    let mut response = match result {
        Err(e) => {
            if matches!(e, Error::Status(401 | 403 | 404)) {
                s.rejected(e).await;
            } else if e.transient() && e != Error::Status(429) {
                s.retry(now.max(Instant::now()), e);
            }
            return Err(e);
        }
        Ok(response) => response,
    };
    s.last_presence = now;
    s.retries = 0;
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
    crate::mailbox::disk(|| {
        s.mail
            .fetched(&s.ctx, s.client.as_deref(), response.announcements)
    })
    .await;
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
            waiting: vec![],
        };
        let mut calls = Vec::new();
        for _ in 0..32 {
            bucket.take("/join", start, [0; 16]).unwrap();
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
            bucket.take(path, when, [0; 16]).unwrap();
        }
        let now = start + Duration::from_secs(700);
        let accepted = (0..64)
            .filter(|_| bucket.take("/join", now, [0; 16]).is_ok())
            .count();
        assert_eq!(accepted, 56);
        for path in ["/sync", "/heartbeat", "/announce", "/work"] {
            bucket.take(path, now, [0; 16]).unwrap();
        }
        assert_eq!(bucket.take("/sync", now, [0; 16]), Err(Error::Status(429)));
        bucket
            .take("/heartbeat", now + Duration::from_secs(1), [0; 16])
            .unwrap();
    }

    #[test]
    fn saturated_heartbeats_share_refills() {
        let start = Instant::now();
        let mut bucket = Bucket {
            last: start,
            tokens: 60.,
            phase: 0,
            waiting: vec![],
        };
        let mut next = [0; 64];
        let mut counts = [0; 64];
        let mut denied = 0;
        for second in 0..1800 {
            let now = start + Duration::from_secs(second);
            if second % 3 == 0 {
                bucket.take("/sync", now, [0; 16]).unwrap();
            }
            for id in 0..64 {
                if next[id] > second {
                    continue;
                }
                if bucket.take("/heartbeat", now, [id as u8; 16]).is_ok() {
                    counts[id] += 1;
                    next[id] = second + 60;
                } else {
                    denied += 1;
                    next[id] = second + bucket.retry([id as u8; 16]).as_secs();
                }
            }
        }
        assert!(denied > 0);
        assert!(counts.iter().all(|n| *n >= 18), "{counts:?}");
        assert!(counts.iter().max().unwrap() - counts.iter().min().unwrap() <= 1);
    }
}
