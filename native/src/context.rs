//! Only the relay reads process configuration. Launch is the first private IPC frame.
use crate::{consent, git, wire::canonical_repo};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, env, io, path::PathBuf};
pub(crate) mod ancestry;

pub(crate) const GIT_ENV: &[&str] = &[
    "PATH",
    "SystemRoot",
    "TEMP",
    "TMP",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_SYSTEM",
    "GIT_OPTIONAL_LOCKS",
];
const CONFIG: &[&str] = &[
    "HUB_URL",
    "TEAM_TOKEN",
    "SHEPHERD_TOKEN",
    "WORKSPACE",
    "REPO",
    "BRANCH",
    "BASE_BRANCH",
    "HUMAN",
    "PROGRAM",
    "MODEL",
    "HEARTBEAT_INTERVAL_SECONDS",
    "SHEPHERD_INBOX_DIR",
    "SHEPHERD_NO_AUTO_HOOKS",
    "SHEPHERD_ALLOW_INSECURE_HTTP",
];

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Launch {
    pub pid: u32,
    #[serde(default)]
    pub relay_start: Option<u64>,
    #[serde(default)]
    pub parent_start: Option<u64>,
    pub nonce: [u8; 16],
    pub ancestry: Vec<u32>,
    pub cwd: PathBuf,
    pub home: Option<PathBuf>,
    pub client: Option<String>,
    pub env: BTreeMap<String, String>,
}
impl Launch {
    pub fn capture() -> io::Result<Self> {
        let pid = std::process::id();
        let env: BTreeMap<_, _> = CONFIG
            .iter()
            .chain(GIT_ENV)
            .filter_map(|&k| Some((k.to_owned(), env::var(k).ok()?)))
            .collect();
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| io::Error::other("relay identity unavailable"))?;
        let ancestry = ancestry::parents(pid);
        Ok(Self {
            pid,
            relay_start: ancestry::start(pid),
            parent_start: ancestry.first().and_then(|p| ancestry::start(*p)),
            nonce,
            ancestry,
            cwd: env::current_dir()?,
            home: env::home_dir(),
            client: env.get("PROGRAM").cloned(),
            env,
        })
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.env.get(key).map(String::as_str)
    }
    fn enabled(&self, key: &str) -> bool {
        matches!(
            self.get(key)
                .unwrap_or_default()
                .to_ascii_lowercase()
                .as_str(),
            "1" | "yes" | "true"
        )
    }
}

#[derive(Debug)]
pub struct ConfigError(pub &'static str);

#[derive(Clone)]
pub struct Context {
    pub launch: Launch,
    pub hub_url: String,
    pub token: String,
    pub workspace: String,
    pub repo: String,
    pub branch: String,
    pub human: String,
    pub program: String,
    pub model: Option<String>,
    pub heartbeat_seconds: u64,
    pub inbox_dir: Option<PathBuf>,
    pub no_auto_hooks: bool,
    pub root: Option<PathBuf>,
    pub linked: bool,
    pub declined: bool,
}

pub(crate) fn origin(input: &Launch) -> Result<String, ConfigError> {
    let invalid = ConfigError("invalid HUB_URL");
    let url = url::Url::parse(input.get("HUB_URL").ok_or(ConfigError("missing HUB_URL"))?)
        .map_err(|_| ConfigError("invalid HUB_URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(invalid);
    }
    if url.scheme() == "http"
        && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    {
        if !input.enabled("SHEPHERD_ALLOW_INSECURE_HTTP") {
            return Err(ConfigError(
                "nonlocal HTTP requires SHEPHERD_ALLOW_INSECURE_HTTP=1",
            ));
        }
        eprintln!("[shepherd] WARNING: nonlocal HTTP sends credentials in cleartext");
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn human(input: &Launch) -> String {
    if let Some(name) = input.get("HUMAN") {
        return name.into();
    }
    let cache = input
        .home
        .as_ref()
        .map(|h| h.join(".shepherd/identity.json"));
    if let Some(name) = git::human(input) {
        if let Some(path) = cache {
            let _ = consent::write_json(&path, serde_json::json!({"human":name}));
        }
        return name;
    }
    if let Some(value) = cache.and_then(|p| consent::read_json(&p))
        && let Some(name) = value["human"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        return name.into();
    }
    format!(
        "Agent{:08x}",
        u32::from_le_bytes(input.nonce[..4].try_into().unwrap())
    )
}

pub fn resolve(input: Launch) -> Result<Context, ConfigError> {
    if !input.cwd.is_absolute()
        || input.home.as_ref().is_some_and(|p| !p.is_absolute())
        || input.env.iter().any(|(k, v)| {
            (k != "SHEPHERD_DEVICE"
                && !CONFIG.contains(&k.as_str())
                && !GIT_ENV.contains(&k.as_str()))
                || (CONFIG.contains(&k.as_str())
                    && !k.starts_with("SHEPHERD_ALLOW")
                    && k != "SHEPHERD_NO_AUTO_HOOKS"
                    && v.is_empty())
        })
    {
        return Err(ConfigError("invalid launch configuration"));
    }
    let hub_url = origin(&input)?;
    let token = input
        .get("SHEPHERD_TOKEN")
        .or_else(|| input.get("TEAM_TOKEN"))
        .filter(|s| !s.contains(char::is_control))
        .ok_or(ConfigError("missing or invalid token"))?
        .into();
    let heartbeat_seconds = input
        .get("HEARTBEAT_INTERVAL_SECONDS")
        .unwrap_or("60")
        .parse::<u64>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or(ConfigError("invalid heartbeat interval"))?;
    let root = input
        .cwd
        .ancestors()
        .find(|p| p.join(".git").exists())
        .map(PathBuf::from);
    let marker = root.as_deref().and_then(consent::marker);
    let linked = marker.is_some();
    let declined = consent::declined(&input, root.as_deref(), linked);
    let repo = input
        .get("REPO")
        .map(String::from)
        .or_else(|| git::repo(&input))
        .unwrap_or_else(|| "unknown-repo".into());
    Ok(Context {
        hub_url,
        token,
        heartbeat_seconds,
        root,
        linked,
        declined,
        workspace: marker.unwrap_or_else(|| input.get("WORKSPACE").unwrap_or("default").into()),
        repo: canonical_repo(&repo),
        branch: input
            .get("BRANCH")
            .map(String::from)
            .or_else(|| git::branch(&input))
            .unwrap_or_else(|| "HEAD".into()),
        human: human(&input),
        program: input.get("PROGRAM").unwrap_or("claude-code").into(),
        model: input.get("MODEL").map(String::from),
        inbox_dir: input.get("SHEPHERD_INBOX_DIR").map(|p| input.cwd.join(p)),
        no_auto_hooks: input.enabled("SHEPHERD_NO_AUTO_HOOKS"),
        launch: input,
    })
}
