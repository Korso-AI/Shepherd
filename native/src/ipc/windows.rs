use super::TIMEOUT;
use std::{
    ffi::CStr,
    io::{self, ErrorKind, Read, Write},
    os::windows::{
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::CommandExt,
    },
    process::Command,
    ptr::{null, null_mut},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    Security::{Authorization::*, *},
    Storage::FileSystem::*,
    System::{IO::*, Pipes::*, Threading::*},
};

fn owned(h: HANDLE) -> io::Result<OwnedHandle> {
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedHandle::from_raw_handle(h) })
}
fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
fn sid(process: HANDLE) -> io::Result<String> {
    unsafe {
        let mut token = null_mut();
        check(OpenProcessToken(process, TOKEN_QUERY, &mut token))?;
        let token = owned(token)?;
        // TOKEN_USER plus the largest SID, pointer-aligned.
        let mut data = [0usize; 32];
        let mut size = 0;
        check(GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut size,
        ))?;
        let user = &*data.as_ptr().cast::<TOKEN_USER>();
        let mut text = null_mut();
        check(ConvertSidToStringSidA(user.User.Sid, &mut text))?;
        let result = CStr::from_ptr(text.cast()).to_string_lossy().into_owned();
        LocalFree(text.cast());
        Ok(result)
    }
}
fn user() -> io::Result<String> {
    sid(unsafe { GetCurrentProcess() })
}
fn wide(value: String) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}
fn name(g: u16) -> io::Result<Vec<u16>> {
    Ok(wide(format!(r"\\.\pipe\shepherd-{}-{g}", user()?)))
}

struct Acl(SECURITY_ATTRIBUTES);
impl Acl {
    fn private() -> io::Result<Self> {
        let descriptor = wide(format!("D:P(A;;GA;;;{})", user()?));
        let mut p = null_mut();
        unsafe {
            check(ConvertStringSecurityDescriptorToSecurityDescriptorW(
                descriptor.as_ptr(),
                SDDL_REVISION_1,
                &mut p,
                null_mut(),
            ))?
        }
        Ok(Self(SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: p,
            bInheritHandle: 0,
        }))
    }
}
impl Drop for Acl {
    fn drop(&mut self) {
        unsafe {
            LocalFree(self.0.lpSecurityDescriptor);
        }
    }
}
pub struct Guard(OwnedHandle);
impl Drop for Guard {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.0.as_raw_handle());
        }
    }
}
pub fn lock(g: u16) -> io::Result<Guard> {
    let name = wide(format!(r"Global\shepherd-{}-{g}", user()?));
    let acl = Acl::private()?;
    unsafe {
        let h = owned(CreateMutexW(&acl.0, 0, name.as_ptr()))?;
        match WaitForSingleObject(h.as_raw_handle(), TIMEOUT.as_millis() as u32) {
            WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Guard(h)),
            WAIT_TIMEOUT => Err(ErrorKind::TimedOut.into()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

pub struct Stream {
    file: OwnedHandle,
    timeout: u32,
}
impl Stream {
    pub(super) fn disconnect(&self) {
        // SAFETY: this server handle is live and refers only to this pipe instance.
        unsafe {
            DisconnectNamedPipe(self.file.as_raw_handle());
        }
    }
    fn checked(file: OwnedHandle, server: bool) -> io::Result<Self> {
        let mut pid = 0;
        unsafe {
            let query = if server {
                GetNamedPipeClientProcessId
            } else {
                GetNamedPipeServerProcessId
            };
            check(query(file.as_raw_handle(), &mut pid))?;
            let peer = owned(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid))
                .map_err(|_| io::Error::from(ErrorKind::PermissionDenied))?;
            if sid(peer.as_raw_handle())? != user()? {
                return Err(ErrorKind::PermissionDenied.into());
            }
        }
        Ok(Self {
            file,
            timeout: TIMEOUT.as_millis() as u32,
        })
    }
    pub fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        self.timeout = timeout.map_or(INFINITE, |d| d.as_millis() as u32);
        Ok(())
    }
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            file: self.file.try_clone()?,
            timeout: self.timeout,
        })
    }
}

// Each operation owns its event. Before dropping the stack OVERLAPPED or the caller's
// buffer we must reap even a cancelled operation, including a completion racing timeout.
fn operation(
    file: &OwnedHandle,
    timeout: u32,
    start: impl FnOnce(HANDLE, *mut OVERLAPPED) -> i32,
) -> io::Result<usize> {
    unsafe {
        let event = owned(CreateEventW(null(), 1, 0, null()))?;
        let mut op = OVERLAPPED {
            hEvent: event.as_raw_handle(),
            ..std::mem::zeroed()
        };
        let h = file.as_raw_handle();
        if start(h, &mut op) == 0 && GetLastError() != ERROR_IO_PENDING {
            return Err(io::Error::last_os_error());
        }
        let mut count = 0;
        if GetOverlappedResultEx(h, &op, &mut count, timeout, 0) == 0 {
            let err = io::Error::last_os_error();
            CancelIoEx(h, &op);
            GetOverlappedResult(h, &op, &mut count, 1);
            if err.raw_os_error() == Some(WAIT_TIMEOUT as i32) {
                return Err(ErrorKind::TimedOut.into());
            }
            return Err(err);
        }
        Ok(count as usize)
    }
}
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        operation(&self.file, self.timeout, |h, op| unsafe {
            ReadFile(h, buf.as_mut_ptr(), buf.len() as u32, null_mut(), op)
        })
    }
}
impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        operation(&self.file, TIMEOUT.as_millis() as u32, |h, op| unsafe {
            WriteFile(h, buf.as_ptr(), buf.len() as u32, null_mut(), op)
        })
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub fn open(g: u16) -> io::Result<Stream> {
    let file = unsafe {
        owned(CreateFileW(
            name(g)?.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            0,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null_mut(),
        ))
    };
    match file {
        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
            Err(ErrorKind::WouldBlock.into())
        }
        other => Stream::checked(other?, false),
    }
}
fn pipe(g: u16, first: bool) -> io::Result<OwnedHandle> {
    let acl = Acl::private()?;
    let flags = PIPE_ACCESS_DUPLEX
        | FILE_FLAG_OVERLAPPED
        | if first {
            FILE_FLAG_FIRST_PIPE_INSTANCE
        } else {
            0
        };
    unsafe {
        owned(CreateNamedPipeW(
            name(g)?.as_ptr(),
            flags,
            PIPE_REJECT_REMOTE_CLIENTS,
            if cfg!(test) {
                2
            } else {
                PIPE_UNLIMITED_INSTANCES
            },
            65536,
            65536,
            0,
            &acl.0,
        ))
    }
}
pub struct Listener {
    pending: OwnedHandle,
    g: u16,
}
impl Listener {
    pub fn bind(g: u16) -> io::Result<Self> {
        Ok(Self {
            pending: pipe(g, true)?,
            g,
        })
    }
    pub fn accept(&mut self) -> io::Result<Stream> {
        let result = operation(&self.pending, INFINITE, |h, op| unsafe {
            ConnectNamedPipe(h, op)
        });
        let next = match pipe(self.g, false) {
            Ok(next) => next,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                // No slot for another instance. Recycle only the newcomer and
                // keep all established sessions and the listener alive.
                unsafe {
                    DisconnectNamedPipe(self.pending.as_raw_handle());
                }
                return Err(ErrorKind::BrokenPipe.into());
            }
            Err(e) => return Err(e),
        };
        let connected = std::mem::replace(&mut self.pending, next);
        if let Err(e) = result
            && e.raw_os_error() != Some(ERROR_PIPE_CONNECTED as i32)
        {
            if e.raw_os_error() == Some(ERROR_NO_DATA as i32) {
                return Err(ErrorKind::BrokenPipe.into());
            }
            return Err(e);
        }
        Stream::checked(connected, true)
    }
}
/// Redirecting the daemon's standard streams doesn't prevent CreateProcess
/// from duplicating other inheritable handles. Keep the relay's MCP pipes
/// private so its parent sees EOF immediately when that relay exits.
pub fn isolate_stdio() -> io::Result<()> {
    for handle in [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ] {
        // SAFETY: these borrowed standard handles stay valid for this call.
        unsafe {
            if GetFileType(handle) == FILE_TYPE_PIPE {
                check(SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0))?;
            }
        }
    }
    Ok(())
}

pub fn detach(command: &mut Command) {
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(test)]
#[test]
fn saturated_listener_preserves_first_client() {
    let g = 63000 + (std::process::id() % 1000) as u16;
    let mut listener = Listener::bind(g).unwrap();
    let mut client = open(g).unwrap();
    let mut server = listener.accept().unwrap();
    let extra = open(g).unwrap();
    assert_eq!(
        listener.accept().err().unwrap().kind(),
        ErrorKind::BrokenPipe
    );
    drop(extra);
    server.write_all(b"x").unwrap();
    let mut byte = [0];
    client.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [b'x']);
    drop(server);
    drop(client);
    // A recycled pipe becomes available once ConnectNamedPipe runs again.
    let accept = std::thread::spawn(move || listener.accept());
    let start = std::time::Instant::now();
    let _new_client = loop {
        match open(g) {
            Ok(client) => break client,
            Err(e) if e.kind() == ErrorKind::WouldBlock && start.elapsed() < TIMEOUT => {
                std::thread::sleep(Duration::from_millis(5))
            }
            Err(e) => panic!("{e}"),
        }
    };
    let _new_server = accept.join().unwrap().unwrap();
}

pub(crate) fn restrict_file(path: &std::path::Path) -> io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    let file = std::fs::OpenOptions::new()
        .access_mode(WRITE_DAC)
        .open(path)?;
    let acl = Acl::private()?;
    unsafe {
        check(SetKernelObjectSecurity(
            file.as_raw_handle(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            acl.0.lpSecurityDescriptor,
        ))
    }
}
