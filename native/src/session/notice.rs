use super::Session;
use crate::consent::{read_json, write_json};
use serde_json::json;
use std::time::{SystemTime, UNIX_EPOCH};

const VERSION: &str = env!("CARGO_PKG_VERSION");
fn version(s: &str) -> Option<Vec<u64>> {
    let v = s.trim().trim_start_matches('v');
    let end = v
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(v.len());
    let mut parts = v[..end]
        .trim_end_matches('.')
        .split('.')
        .map(str::parse)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    while parts.last() == Some(&0) {
        parts.pop();
    }
    Some(parts)
}
impl Session {
    pub fn notice(&mut self) -> Option<String> {
        if self.notified {
            return None;
        }
        let active = self.active.as_ref()?;
        let valid =
            |s: &&str| s.len() <= 64 && !s.contains(char::is_control) && version(s).is_some();
        // The native runtime is versioned apart from @korso/shepherd on npm, so
        // compare only against the native versions; the client ones are npm's.
        let latest = active.latest_native_version.as_deref().filter(valid);
        let minimum = active.minimum_native_version.as_deref().filter(valid);
        if latest.is_none() && minimum.is_none() {
            return None;
        }
        self.notified = true;
        let current = version(VERSION)?;
        let path = self
            .ctx
            .launch
            .home
            .as_ref()
            .map(|h| h.join(".shepherd/native-update-nudge.json"));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis() as u64;
        let message = if let Some(min) = minimum.filter(|s| version(s).is_some_and(|v| v > current))
        {
            let part = latest
                .map(|s| format!(" (latest: {s})"))
                .unwrap_or_default();
            format!(
                "This client ({VERSION}) is below the minimum supported version {min}{part} — coordination may misbehave until it is updated."
            )
        } else {
            let latest = latest?;
            if version(latest)? <= current {
                return None;
            }
            if let Some(stamp) = path.as_deref().and_then(read_json)
                && stamp["latest"].as_str().and_then(version) >= version(latest)
                && stamp["at"]
                    .as_u64()
                    .is_some_and(|n| now.saturating_sub(n) < 86400000)
            {
                return None;
            }
            format!("Update available: native Shepherd {latest} (this machine runs {VERSION}).")
        };
        if let Some(file) = path {
            let _ = write_json(&file, json!({"latest":latest.unwrap_or(VERSION),"at":now}));
        }
        Some(format!(
            "[shepherd] {message} Let your human know, and suggest `npx -y @korso/shepherd@latest install`, which installs the latest native release."
        ))
    }
}
