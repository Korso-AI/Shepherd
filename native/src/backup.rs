use crate::install::FILES;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub struct Backup {
    pub id: Option<String>,
    pub conflicts: Vec<String>,
    pub(crate) home: PathBuf,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct Change {
    pub file: String,
    pub before: Option<String>,
    pub after: String,
}

pub(crate) fn read(path: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => fs::read_to_string(path).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        _ => Err(io::Error::other("expected regular settings file")),
    }
}

pub(crate) fn checked(home: &Path, file: &str) -> io::Result<PathBuf> {
    let mut path = home.to_owned();
    for part in file.split('/') {
        path.push(part);
        match fs::symlink_metadata(&path) {
            #[cfg(windows)]
            Ok(meta)
                if std::os::windows::fs::MetadataExt::file_attributes(&meta)
                    & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
                    != 0 =>
            {
                return Err(io::Error::other("refusing settings reparse point"));
            }
            Ok(meta) if meta.is_symlink() => {
                return Err(io::Error::other("refusing settings symlink"));
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(path)
}

pub(crate) fn lock(home: &Path) -> io::Result<fs::File> {
    let path = checked(home, ".shepherd/install.lock")?;
    fs::create_dir_all(path.parent().unwrap())?;
    let file = fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    file.try_lock()?;
    Ok(file)
}

fn stage(path: &Path, body: &[u8]) -> io::Result<NamedTempFile> {
    let dir = path.parent().unwrap();
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    #[cfg(windows)]
    crate::ipc::platform::restrict_file(tmp.path())?;
    tmp.write_all(body)?;
    tmp.as_file().sync_all()?;
    Ok(tmp)
}

fn replace(home: &Path, c: &Change, undo: bool) -> io::Result<()> {
    let path = checked(home, &c.file)?;
    let (expected, next) = if undo {
        (Some(&c.after), c.before.as_ref())
    } else {
        (c.before.as_ref(), Some(&c.after))
    };
    let staged = next.map(|body| stage(&path, body.as_bytes())).transpose()?;
    if read(&path)?.as_ref() != expected {
        return Err(io::Error::other(format!("concurrent edit to {}", c.file)));
    }
    match staged {
        Some(tmp) if expected.is_none() => {
            tmp.persist_noclobber(path)?;
        }
        Some(tmp) => {
            tmp.persist(path)?;
        }
        None => fs::remove_file(path)?,
    }
    Ok(())
}

fn transact(home: &Path, changes: &[Change], undo: bool, id: &str) -> io::Result<()> {
    let mut pending = Vec::new();
    for c in changes {
        if !FILES.contains(&c.file.as_str()) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let current = read(&checked(home, &c.file)?)?;
        if undo && current == c.before {
            continue;
        }
        if (undo && current.as_ref() != Some(&c.after)) || (!undo && current != c.before) {
            return Err(io::Error::other(format!(
                "settings changed: {}; backup {id}",
                c.file
            )));
        }
        pending.push(c);
    }
    for (i, c) in pending.iter().enumerate() {
        if let Err(err) = replace(home, c, undo) {
            let mut failed = false;
            for prev in pending[..i].iter().rev() {
                failed |= replace(home, prev, !undo).is_err();
            }
            return Err(io::Error::other(format!(
                "{}: {err}; backup {id}; rollback incomplete: {failed}",
                c.file
            )));
        }
    }
    Ok(())
}

fn manifest(home: &Path, id: &str) -> io::Result<PathBuf> {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    checked(home, &format!(".shepherd/backups/{id}.json"))
}

pub(crate) fn save(home: &Path, changes: &[Change]) -> io::Result<Option<String>> {
    if changes.is_empty() {
        return Ok(None);
    }
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|_| io::ErrorKind::Other)?;
    let id = format!("{:032x}", u128::from_le_bytes(nonce));
    let path = manifest(home, &id)?;
    stage(&path, &serde_json::to_vec(changes)?)?.persist_noclobber(path)?;
    transact(home, changes, false, &id)?;
    Ok(Some(id))
}

pub fn restore(backup: &Backup) -> io::Result<()> {
    let Some(id) = &backup.id else { return Ok(()) };
    let _lock = lock(&backup.home)?;
    let body = fs::read(manifest(&backup.home, id)?)?;
    let changes: Vec<Change> =
        serde_json::from_slice(&body).map_err(|_| io::ErrorKind::InvalidData)?;
    transact(&backup.home, &changes, true, id)
}
