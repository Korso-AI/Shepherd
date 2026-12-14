//! Profile selection lives in the OS vault. The daemon sees only a revocable,
//! non-secret device marker, never a keychain entry or a management credential.
use crate::{
    context::Launch,
    login::LoginError::{self, *},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
};
use url::Url;

pub trait Store {
    fn read(&self, key: &str) -> Result<Option<String>, LoginError>;
    fn write(&self, key: &str, value: &str) -> Result<(), LoginError>;
    fn delete(&self, key: &str) -> Result<(), LoginError>;
}
pub struct Vault;
fn entry(key: &str) -> Result<keyring::Entry, LoginError> {
    keyring::Entry::new("com.korsoai.shepherd", key).map_err(|_| Keychain)
}
impl Store for Vault {
    fn read(&self, key: &str) -> Result<Option<String>, LoginError> {
        match entry(key)?.get_password() {
            Ok(v) => Ok(Some(v)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(_) => Err(Keychain),
        }
    }
    fn write(&self, key: &str, value: &str) -> Result<(), LoginError> {
        entry(key)?.set_password(value).map_err(|_| Keychain)
    }
    fn delete(&self, key: &str) -> Result<(), LoginError> {
        match entry(key)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(_) => Err(Keychain),
        }
    }
}

pub(crate) fn origin(value: &str) -> Result<String, LoginError> {
    let url = Url::parse(value).map_err(|_| Origin)?;
    let canonical = url.origin().ascii_serialization();
    if url.scheme() != "https" || url.as_str() != format!("{canonical}/") {
        return Err(Origin);
    }
    Ok(canonical)
}

fn index(name: &str) -> Result<String, LoginError> {
    if !(1..=64).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Invalid);
    }
    Ok(format!("profile-{:x}", Sha256::digest(name)))
}
fn directory(home: &Path) -> PathBuf {
    home.join(".shepherd/profiles")
}
fn paired(home: &Path, index: &str) -> PathBuf {
    directory(home).join(index).with_extension("paired")
}
pub(crate) fn configured(home: &Path, name: &str) -> Result<bool, LoginError> {
    Ok(paired(home, &index(name)?).is_file())
}
pub(crate) fn lock(home: &Path, name: &str) -> Result<File, LoginError> {
    let dir = directory(home);
    fs::create_dir_all(&dir).map_err(|_| Local)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(index(name)?))
        .map_err(|_| Local)?;
    file.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => Busy,
        std::fs::TryLockError::Error(_) => Local,
    })?;
    Ok(file)
}

#[derive(Serialize, Deserialize)]
struct Binding {
    console: String,
    hub: String,
    id: String,
}

pub struct Profile {
    home: PathBuf,
    index: String,
    pub(crate) console: String,
    pub(crate) hub: String,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Management {
    pub token: String,
    pub expires: i64,
}

impl Profile {
    pub fn new(home: &Path, name: &str, hub: &str, console: &str) -> Result<Self, LoginError> {
        Ok(Self {
            home: home.into(),
            index: index(name)?,
            hub: origin(hub)?,
            console: origin(console)?,
        })
    }
    pub(crate) fn load(
        home: &Path,
        name: &str,
        store: &impl Store,
    ) -> Result<Option<(Self, String)>, LoginError> {
        let Some(raw) = store.read(&index(name)?)? else {
            return Ok(None);
        };
        let b: Binding = serde_json::from_str(&raw).map_err(|_| Keychain)?;
        let p = Self::new(home, name, &b.hub, &b.console)?;
        if !crate::wire::uuid(&b.id) {
            return Err(Local);
        }
        Ok(Some((p, b.id)))
    }
    pub(crate) fn key(&self, id: &str) -> String {
        format!(
            "{:x}",
            Sha256::digest(format!(
                "{}\n{}\n{}\n{id}",
                self.index, self.console, self.hub
            ))
        )
    }
    fn marker(&self, id: &str) -> PathBuf {
        directory(&self.home).join(self.key(id))
    }
    pub(crate) fn agent(&self, store: &impl Store, id: &str) -> Result<String, LoginError> {
        // Only logout may recover a binding after interrupted deletion.
        if !paired(&self.home, &self.index).is_file() || !self.marker(id).is_file() {
            return Err(Incomplete);
        }
        store
            .read(&format!("agent-{}", self.key(id)))?
            .ok_or(Keychain)
    }
    pub(crate) fn management(
        &self,
        store: &impl Store,
        id: &str,
    ) -> Result<Management, LoginError> {
        let raw = store
            .read(&format!("cli-{}", self.key(id)))?
            .ok_or(Keychain)?;
        serde_json::from_str(&raw).map_err(|_| Keychain)
    }
    pub(crate) fn renew(
        &self,
        store: &impl Store,
        id: &str,
        token: &str,
        expires: i64,
    ) -> Result<(), LoginError> {
        let raw = serde_json::to_string(&Management {
            token: token.into(),
            expires,
        })
        .map_err(|_| Invalid)?;
        store.write(&format!("cli-{}", self.key(id)), &raw)
    }
    pub fn save(
        &self,
        store: &impl Store,
        id: &str,
        agent: &str,
        token: &str,
        expires: i64,
    ) -> Result<(), LoginError> {
        if !crate::wire::uuid(id) {
            return Err(Invalid);
        }
        let raw = serde_json::to_string(&Binding {
            console: self.console.clone(),
            hub: self.hub.clone(),
            id: id.into(),
        })
        .map_err(|_| Invalid)?;
        fs::create_dir_all(directory(&self.home)).map_err(|_| Local)?;
        let result = (|| {
            store.write(&format!("agent-{}", self.key(id)), agent)?;
            self.renew(store, id, token, expires)?;
            store.write(&self.index, &raw)?;
            File::create_new(self.marker(id)).map_err(|_| Local)?;
            File::create_new(paired(&self.home, &self.index)).map_err(|_| Local)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = self.remove(store, id);
        }
        result
    }
    pub fn remove(&self, store: &impl Store, id: &str) -> Result<(), LoginError> {
        // Keep the binding addressable for logout until cleanup has succeeded.
        let marker = clear(self.marker(id));
        let selected = clear(paired(&self.home, &self.index));
        let agent = store.delete(&format!("agent-{}", self.key(id)));
        let cli = store.delete(&format!("cli-{}", self.key(id)));
        marker.and(selected).and(agent).and(cli)?;
        store.delete(&self.index)
    }
    pub(crate) fn install(
        &self,
        store: &impl Store,
        id: &str,
        l: &mut Launch,
    ) -> Result<(), LoginError> {
        if let Some(hub) = l.get("HUB_URL")
            && origin(hub)? != self.hub
        {
            return Err(Origin);
        }
        let token = self.agent(store, id)?;
        l.env.insert("HUB_URL".into(), self.hub.clone());
        l.env.insert("SHEPHERD_TOKEN".into(), token);
        l.env.insert("SHEPHERD_DEVICE".into(), self.key(id));
        Ok(())
    }
}
fn clear(path: PathBuf) -> Result<(), LoginError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(Local),
    }
}
pub(crate) fn active(l: &Launch) -> bool {
    let Some(key) = l.get("SHEPHERD_DEVICE") else {
        return true;
    };
    key.len() == 64
        && key.bytes().all(|b| b.is_ascii_hexdigit())
        && l.home
            .as_ref()
            .is_some_and(|h| directory(h).join(key).is_file())
}
