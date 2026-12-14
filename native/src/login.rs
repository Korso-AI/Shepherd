//! Hosted CLI only. Neither approval nor management is used by the daemon.
mod browser;
use crate::{
    context::Launch,
    credentials::{self, Management, Profile, Store, Vault, origin},
};
use LoginError::*;
pub use browser::authorize;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env,
    io::{self, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use url::Url;

const DEFAULT: &str = "https://korsoai.com";

#[derive(Debug, PartialEq)]
pub enum LoginError {
    Keychain,
    Local,
    Busy,
    Incomplete,
    Origin,
    Invalid,
    Browser,
    Cancelled,
    Remote,
    Missing,
    Pending,
    Explicit,
}

impl From<LoginError> for io::Error {
    fn from(error: LoginError) -> Self {
        io::Error::other(match error {
            Keychain => {
                "Shepherd cannot access the OS keychain. Configure HUB_URL and SHEPHERD_TOKEN or TEAM_TOKEN explicitly."
            }
            Local => "Shepherd cannot access the local device record.",
            Incomplete => {
                "Shepherd profile cleanup was interrupted. Run shepherd logout before pairing again."
            }
            Busy => "Another login or logout is in progress for this profile.",
            Origin => {
                "Expected a trusted HTTPS origin matching this profile. Check HUB_URL and --console."
            }
            Invalid => {
                "Use shepherd login [--console https://host] or shepherd logout. SHEPHERD_PROFILE accepts 1-64 letters, digits, hyphens or underscores."
            }
            Browser => "Unable to open a browser for Shepherd approval.",
            Cancelled => "Shepherd approval cancelled, invalid or expired.",
            Remote => {
                "Shepherd device exchange unconfirmed. Check devices at /shepherd/device on your console before retrying."
            }
            Missing => {
                "No paired Shepherd device. Run shepherd login or configure explicit credentials."
            }
            Pending => {
                "Remote revocation unconfirmed. The agent token may still work. Revoke this device at /shepherd/device on your console."
            }
            Explicit => {
                "Explicit environment tokens are independent of login. Unset SHEPHERD_TOKEN and TEAM_TOKEN to manage a paired profile."
            }
        })
    }
}

fn explicit() -> bool {
    ["SHEPHERD_TOKEN", "TEAM_TOKEN"]
        .iter()
        .any(|k| env::var_os(k).is_some())
}
fn profile() -> Result<String, LoginError> {
    match env::var("SHEPHERD_PROFILE") {
        Ok(name) => Ok(name),
        Err(env::VarError::NotPresent) => Ok("default".into()),
        Err(_) => Err(Invalid),
    }
}
fn home() -> Result<PathBuf, LoginError> {
    env::home_dir().ok_or(Local)
}
fn hub() -> Result<Option<String>, LoginError> {
    env::var_os("HUB_URL")
        .map(|v| origin(v.to_str().ok_or(Origin)?))
        .transpose()
}

pub(crate) fn configure_relay(l: &mut Launch) -> io::Result<()> {
    if explicit() {
        return Ok(());
    }
    configure(l, &Vault, &profile()?)?;
    if l.get("SHEPHERD_DEVICE").is_some() {
        // Launch capture drops non-Unicode values. Never ignore a malformed override.
        hub()?;
    }
    Ok(())
}
pub fn configure(l: &mut Launch, store: &impl Store, name: &str) -> Result<(), LoginError> {
    if l.get("SHEPHERD_TOKEN").is_some() || l.get("TEAM_TOKEN").is_some() {
        return Ok(());
    }
    // Credentialless launches still serve ping and configuration diagnostics.
    let home = l.home.as_deref().ok_or(Local)?;
    if !credentials::configured(home, name)? {
        return Ok(());
    }
    let (p, id) = Profile::load(home, name, store)?.ok_or(Missing)?;
    p.install(store, &id, l)
}

pub struct Device {
    profile: Profile,
    id: String,
    management: Management,
}
impl Device {
    pub(crate) fn token_key(&self, id: &str) -> String {
        format!("minted-{}", self.profile.key(id))
    }
    pub fn console(&self) -> &str {
        &self.profile.console
    }
    pub fn management_token(&self) -> &str {
        &self.management.token
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply {
    device_id: String,
    agent_token: Option<String>,
    management_token: String,
    expires_at: String,
    hub_origin: String,
}
fn opaque(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}
fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}
impl Reply {
    fn validate(
        &self,
        expected: Option<&str>,
        previous: Option<&str>,
    ) -> Result<Management, LoginError> {
        let expires = OffsetDateTime::parse(&self.expires_at, &Rfc3339)
            .map_err(|_| Remote)?
            .unix_timestamp();
        if !crate::wire::uuid(&self.device_id)
            || !opaque(&self.management_token)
            || self.management_token.len() != 43
            || expires <= now()
        {
            return Err(Remote);
        }
        let hub = origin(&self.hub_origin)?;
        if expected.is_some_and(|s| s != hub) {
            return Err(Origin);
        }
        match (&self.agent_token, previous) {
            (Some(agent), None)
                if agent.len() >= 47 && agent.starts_with("shp_") && opaque(agent) => {}
            (None, Some(id)) if id == self.device_id => {}
            _ => return Err(Remote),
        }
        Ok(Management {
            token: self.management_token.clone(),
            expires,
        })
    }
}

fn post(console: &str, path: &str, body: Value, token: Option<&str>) -> Result<Value, LoginError> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| Remote)?;
    let mut req = client
        .post(format!("{console}/api/shepherd-device/{path}"))
        .json(&body);
    if let Some(token) = token {
        req = req.bearer_auth(token);
    }
    let response = req.send().map_err(|_| Remote)?;
    if response.status() != 200 {
        return Err(Remote);
    }
    let mut bytes = Vec::new();
    response
        .take(16385)
        .read_to_end(&mut bytes)
        .map_err(|_| Remote)?;
    if bytes.len() > 16384 {
        return Err(Remote);
    }
    serde_json::from_slice(&bytes).map_err(|_| Remote)
}
fn exchange(console: &str, id: Option<&str>) -> Result<Reply, LoginError> {
    authorize(
        console,
        id,
        Duration::from_secs(300),
        browser::open,
        |body| {
            let reply = post(console, "exchange", body, None)?;
            if reply.get("agentToken").is_none() {
                return Err(Remote);
            }
            serde_json::from_value(reply).map_err(|_| Remote)
        },
    )
}
fn revoke(console: &str, id: &str, token: &str) -> Result<(), LoginError> {
    match post(console, "revoke", json!({"deviceId":id}), Some(token)) {
        Ok(v) if v["revoked"] == true => Ok(()),
        _ => Err(Pending),
    }
}

fn existing(
    home: &Path,
    name: &str,
    console: Option<&str>,
    hub: Option<&str>,
    store: &impl Store,
) -> Result<Option<(Profile, String)>, LoginError> {
    let binding = Profile::load(home, name, store)?;
    if let Some((p, _)) = &binding
        && (console.is_some_and(|s| s != p.console) || hub.is_some_and(|s| s != p.hub))
    {
        return Err(Origin);
    }
    Ok(binding)
}
fn renew(p: &Profile, id: &str) -> Result<Management, LoginError> {
    exchange(&p.console, Some(id))?.validate(Some(&p.hub), Some(id))
}
fn resume(
    p: Profile,
    id: String,
    login: bool,
    store: &impl Store,
    renew: impl FnOnce(&Profile, &str) -> Result<Management, LoginError>,
) -> Result<Device, LoginError> {
    p.agent(store, &id)?;
    let management = match p.management(store, &id) {
        Ok(current) if !login && current.expires > now() + 30 => current,
        _ => {
            let grant = renew(&p, &id)?;
            p.renew(store, &id, &grant.token, grant.expires)?;
            grant
        }
    };
    Ok(Device {
        profile: p,
        id,
        management,
    })
}

fn load(console: Option<&str>, login: bool) -> Result<Device, LoginError> {
    if explicit() {
        return Err(Explicit);
    }
    let home = home()?;
    let name = profile()?;
    let _guard = credentials::lock(&home, &name)?;
    let hub = hub()?;
    if let Some((p, id)) = existing(&home, &name, console, hub.as_deref(), &Vault)? {
        return resume(p, id, login, &Vault, renew);
    }
    if !login {
        return Err(Missing);
    }
    let console = console.unwrap_or(DEFAULT);
    let reply = exchange(console, None)?;
    let save = || {
        let management = reply.validate(hub.as_deref(), None)?;
        let p = Profile::new(&home, &name, &reply.hub_origin, console)?;
        let id = reply.device_id.clone();
        p.save(
            &Vault,
            &id,
            reply.agent_token.as_deref().ok_or(Remote)?,
            &management.token,
            management.expires,
        )?;
        Ok(Device {
            profile: p,
            id,
            management,
        })
    };
    save().or_else(|error| {
        if crate::wire::uuid(&reply.device_id)
            && opaque(&reply.management_token)
            && reply.management_token.len() == 43
        {
            revoke(console, &reply.device_id, &reply.management_token)?;
        } else {
            return Err(Pending);
        }
        Err(error)
    })
}

pub fn pair(origin: &Url) -> Result<Device, LoginError> {
    load(Some(&credentials::origin(origin.as_str())?), true)
}
// Browser-only actions use the existing console binding without renewing a
// grant or requiring a device login before accepting the first invitation.
pub(crate) fn browser_action(path: &str) -> Result<(), LoginError> {
    if explicit() {
        return Err(Explicit);
    }
    let home = home()?;
    let name = profile()?;
    let console = if credentials::configured(&home, &name)? {
        existing(&home, &name, None, hub()?.as_deref(), &Vault)?
            .ok_or(Missing)?
            .0
            .console
    } else {
        DEFAULT.to_owned()
    };
    let target = Url::parse(&format!("{console}{path}")).map_err(|_| Origin)?;
    browser::open(&target)
}

pub fn management() -> Result<Device, LoginError> {
    load(None, false)
}

fn disconnect(
    p: &Profile,
    id: &str,
    store: &impl Store,
    renew: impl FnOnce(&Profile, &str) -> Result<Management, LoginError>,
    revoke: impl FnOnce(&str, &str, &str) -> Result<(), LoginError>,
) -> Result<(), LoginError> {
    let grant = p.management(store, id);
    let local = p.remove(store, id);
    let grant = match grant {
        Ok(grant) if grant.expires > now() + 30 => grant,
        _ => renew(p, id).map_err(|_| Pending)?,
    };
    let result = revoke(&p.console, id, &grant.token);
    result?;
    local
}
fn sign_out(device: Option<&Device>) -> Result<(), LoginError> {
    if explicit() {
        return Err(Explicit);
    }
    let home = home()?;
    let name = profile()?;
    let _guard = credentials::lock(&home, &name)?;
    let (p, id) = existing(
        &home,
        &name,
        device.map(Device::console),
        hub()?.as_deref(),
        &Vault,
    )?
    .ok_or(Missing)?;
    if device.is_some_and(|d| d.id != id) {
        return Err(Origin);
    }
    eprintln!(
        "If interrupted, confirm revocation of device {id} at {}/shepherd/device.",
        p.console
    );
    disconnect(&p, &id, &Vault, renew, revoke)
}
pub fn logout(device: &Device) -> Result<(), LoginError> {
    sign_out(Some(device))
}
pub fn run(mode: &str, args: &[String]) -> io::Result<()> {
    match (mode, args) {
        ("login", []) => {
            load(None, true)?;
        }
        ("login", [flag, url]) if flag == "--console" => {
            pair(&Url::parse(url).map_err(|_| Origin)?)?;
        }
        ("logout", []) => {
            sign_out(None)?;
            println!("Shepherd device revoked.");
            return Ok(());
        }
        _ => return Err(Invalid.into()),
    }
    println!("Shepherd profile paired.");
    Ok(())
}

#[cfg(test)]
mod tests;
