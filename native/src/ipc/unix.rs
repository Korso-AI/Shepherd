use super::TIMEOUT;
use std::{
    fs::{self, DirBuilder, File},
    io::{self, ErrorKind},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::PathBuf,
    process::Command,
    thread,
    time::{Duration, Instant},
};

pub type Stream = UnixStream;
fn uid() -> u32 {
    unsafe { libc::geteuid() }
}
fn path(g: u16) -> io::Result<PathBuf> {
    let dir = PathBuf::from(format!("/tmp/shepherd-{}", uid()));
    if let Err(e) = DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != ErrorKind::AlreadyExists
    {
        return Err(e);
    }
    let info = fs::symlink_metadata(&dir)?;
    if !info.is_dir() || info.uid() != uid() || info.mode() & 0o077 != 0 {
        return Err(ErrorKind::PermissionDenied.into());
    }
    Ok(dir.join(g.to_string()))
}
fn file(g: u16, name: &str) -> io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path(g)?.with_extension(name))
}
pub fn lock(g: u16) -> io::Result<File> {
    let guard = file(g, "startup")?;
    let start = Instant::now();
    loop {
        match guard.try_lock() {
            Ok(()) => return Ok(guard),
            Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < TIMEOUT => {
                thread::sleep(Duration::from_millis(5))
            }
            Err(e) => return Err(e.into()),
        }
    }
}
fn checked(stream: Stream) -> io::Result<Stream> {
    #[cfg(target_os = "linux")]
    let peer = unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut len = std::mem::size_of_val(&cred) as _;
        use std::os::fd::AsRawFd;
        if libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        cred.uid
    };
    #[cfg(not(target_os = "linux"))]
    let peer = unsafe {
        use std::os::fd::AsRawFd;
        let (mut user, mut group) = (0, 0);
        if libc::getpeereid(stream.as_raw_fd(), &mut user, &mut group) != 0 {
            return Err(io::Error::last_os_error());
        }
        user
    };
    if peer != uid() {
        return Err(ErrorKind::PermissionDenied.into());
    }
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(stream)
}
pub fn open(g: u16) -> io::Result<Stream> {
    checked(Stream::connect(path(g)?)?)
}
pub struct Listener {
    inner: UnixListener,
    _owner: File,
}
impl Listener {
    pub fn bind(g: u16) -> io::Result<Self> {
        let owner = file(g, "owner")?;
        owner.try_lock()?;
        let socket = path(g)?;
        if let Ok(info) = fs::symlink_metadata(&socket) {
            if !info.file_type().is_socket() || info.uid() != uid() {
                return Err(ErrorKind::PermissionDenied.into());
            }
            match Stream::connect(&socket) {
                Err(e) if e.kind() == ErrorKind::ConnectionRefused => fs::remove_file(&socket)?,
                _ => return Err(ErrorKind::AddrInUse.into()),
            }
        }
        Ok(Self {
            inner: UnixListener::bind(socket)?,
            _owner: owner,
        })
    }
    pub fn accept(&mut self) -> io::Result<Stream> {
        checked(self.inner.accept()?.0)
    }
}
pub fn detach(command: &mut Command) {
    // SAFETY: setsid is async-signal-safe between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
}
