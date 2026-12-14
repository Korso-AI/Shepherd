//! The pool holds connections keyed by origin. Never put relay-specific headers on it.
use crate::{context::Context, ipc::MAX_FRAME, wire};
use reqwest::{Client, redirect};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::{sync::LazyLock, time::Duration};

static CLIENT: LazyLock<Result<Client, reqwest::Error>> = LazyLock::new(|| {
    Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(5))
        .pool_max_idle_per_host(4)
        .build()
});

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Error {
    Unavailable,
    Timeout,
    Status(u16),
    Malformed,
}
impl Error {
    pub(crate) fn transient(self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Unavailable | Self::Status(429 | 500..=599)
        )
    }
    pub fn detail(self, path: &str) -> String {
        match self {
            Self::Unavailable => format!("Hub unreachable ({path})"),
            Self::Timeout => format!("Hub request timed out after 5000ms ({path})"),
            Self::Status(code) => format!("Hub returned HTTP {code} for {path}"),
            Self::Malformed => "Invalid hub response".into(),
        }
    }
}
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        if e.is_timeout() {
            Self::Timeout
        } else {
            Self::Unavailable
        }
    }
}
pub async fn request<T: DeserializeOwned>(
    ctx: &Context,
    path: &str,
    body: Option<Value>,
) -> Result<T, Error> {
    // Only GET is a pure read. Even /sync consumes announcements.
    if body.is_none() {
        for attempt in 0..2 {
            match once(ctx, path, None).await {
                Err(e) if e.transient() => {
                    // A throttled bucket pauses for one second and needs
                    // another second to refill its first token.
                    let pause = if e == Error::Status(429) {
                        Duration::from_secs(2)
                    } else {
                        Duration::ZERO
                    };
                    tokio::time::sleep(pause + backoff(attempt)).await
                }
                result => return result,
            }
        }
    }
    once(ctx, path, body).await
}
pub(crate) fn backoff(attempt: u32) -> Duration {
    let ceiling = (1000u64 << attempt.min(5)).min(30000);
    let jitter = getrandom::u64().unwrap_or_default() % (ceiling / 2);
    Duration::from_millis(ceiling / 2 + jitter)
}
async fn once<T: DeserializeOwned>(
    ctx: &Context,
    path: &str,
    body: Option<Value>,
) -> Result<T, Error> {
    if !crate::credentials::active(&ctx.launch) {
        return Err(Error::Status(401));
    }
    crate::scheduler::admit(ctx, path)?;
    let client = CLIENT.as_ref().map_err(|_| Error::Unavailable)?;
    let url = format!("{}{path}", ctx.hub_url);
    let req = match body {
        Some(v) => client.post(url).json(&v),
        None => client.get(url),
    };
    let mut res = req.bearer_auth(&ctx.token).send().await?;
    if res.status().as_u16() == 429 {
        crate::scheduler::throttle(ctx)
    }
    if !res.status().is_success() {
        return Err(Error::Status(res.status().as_u16()));
    }
    let mut data = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        if data.len() + chunk.len() > MAX_FRAME {
            return Err(Error::Malformed);
        }
        data.extend_from_slice(&chunk)
    }
    wire::decode(&data).map_err(|_| Error::Malformed)
}
