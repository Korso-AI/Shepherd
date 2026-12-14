//! Local, mutually authenticated channels. No launch data precedes readiness.
use std::{
    io::{self, ErrorKind, Read, Write},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
#[cfg_attr(unix, path = "ipc/unix.rs")]
#[cfg_attr(windows, path = "ipc/windows.rs")]
pub(crate) mod platform;
pub use platform::Listener;
pub const MAX_FRAME: usize = 8 * 1024 * 1024;
pub const MAX_QUEUE: usize = 2 * MAX_FRAME;
pub(crate) const TIMEOUT: Duration = Duration::from_secs(5);

pub fn read_frame(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME {
        return Err(ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    Ok(bytes)
}
pub fn write_frame(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    if bytes.len() > MAX_FRAME {
        return Err(ErrorKind::InvalidInput.into());
    }
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)
}

pub struct Channel {
    stream: platform::Stream,
    pub daemon_pid: u32,
    pub other_clients: u32,
}
impl Channel {
    pub fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            ..*self
        })
    }
    pub(crate) fn disconnect_server(&self) {
        #[cfg(unix)]
        let _ = self.stream.shutdown(std::net::Shutdown::Both);
        #[cfg(windows)]
        self.stream.disconnect();
    }
    pub fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        write_frame(&mut self.stream, bytes)
    }
    pub fn receive(&mut self) -> io::Result<Vec<u8>> {
        // Idle sessions can wait forever. Partial frames must keep making progress.
        let mut first = [0];
        self.stream.read_exact(&mut first)?;
        self.stream.set_read_timeout(Some(TIMEOUT))?;
        let frame = read_frame(&mut first.as_slice().chain(&mut self.stream));
        self.stream.set_read_timeout(None)?;
        frame
    }
}

fn greeting(generation: u16) -> [u8; 6] {
    let [a, b] = generation.to_le_bytes();
    [b'S', b'H', b'P', 1, a, b]
}
fn check(stream: &mut platform::Stream, generation: u16) -> io::Result<()> {
    let mut hello = [0; 6];
    stream.read_exact(&mut hello)?;
    if hello != greeting(generation) {
        return Err(ErrorKind::InvalidData.into());
    }
    Ok(())
}
pub(crate) fn accept(
    mut stream: platform::Stream,
    generation: u16,
    other_clients: u32,
) -> io::Result<Channel> {
    stream.write_all(&greeting(generation))?;
    check(&mut stream, generation)?;
    let daemon_pid = std::process::id();
    stream.write_all(&daemon_pid.to_le_bytes())?;
    stream.write_all(&other_clients.to_le_bytes())?;
    stream.set_read_timeout(None)?;
    Ok(Channel {
        stream,
        daemon_pid,
        other_clients,
    })
}
fn handshake(mut stream: platform::Stream, generation: u16) -> io::Result<Channel> {
    check(&mut stream, generation)?;
    stream.write_all(&greeting(generation))?;
    let mut field = [0; 4];
    stream.read_exact(&mut field)?;
    let daemon_pid = u32::from_le_bytes(field);
    stream.read_exact(&mut field)?;
    stream.set_read_timeout(None)?;
    Ok(Channel {
        stream,
        daemon_pid,
        other_clients: u32::from_le_bytes(field),
    })
}
/// Attach without starting a daemon.
pub fn existing(generation: u16) -> io::Result<Channel> {
    let _guard = platform::lock(generation)?;
    handshake(platform::open(generation)?, generation)
}

// setsid detaches the daemon from the terminal, but the launching relay
// remains its parent even after startup fails or the handshake times out.
#[derive(Default)]
struct Startup(Option<std::process::Child>);
#[cfg(unix)]
impl Drop for Startup {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

pub fn connect(generation: u16) -> io::Result<Channel> {
    let _guard = platform::lock(generation)?;
    let start = Instant::now();
    let mut startup = Startup::default();
    loop {
        match platform::open(generation) {
            Ok(stream) => return handshake(stream, generation),
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::ConnectionRefused) => {
                if startup.0.is_none() {
                    let mut command = Command::new(std::env::current_exe()?);
                    command
                        // Windows pins a process's working directory until exit. The
                        // daemon can outlive the worktree of its first relay.
                        .current_dir(std::env::temp_dir())
                        .env_remove("TEAM_TOKEN")
                        .arg("daemon")
                        .arg(generation.to_string())
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null());
                    // Credentials and repository settings belong to the connecting relay.
                    for (key, _) in std::env::vars_os() {
                        if key
                            .to_string_lossy()
                            .to_ascii_uppercase()
                            .starts_with("SHEPHERD_")
                        {
                            command.env_remove(key);
                        }
                    }
                    #[cfg(windows)]
                    platform::isolate_stdio()?;
                    platform::detach(&mut command);
                    startup.0 = Some(command.spawn()?);
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => return Err(e),
        }
        if start.elapsed() > TIMEOUT {
            return Err(ErrorKind::TimedOut.into());
        }
        if let Some(process) = &mut startup.0
            && process.try_wait()?.is_some()
        {
            return Err(io::Error::other("daemon startup failed"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn detached_child_is_reaped_while_parent_lives() {
    let child = Command::new("true").spawn().unwrap();
    let pid = child.id() as i32;
    drop(Startup(Some(child)));
    let start = Instant::now();
    // Signal zero probes existence without delivering a signal.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(start.elapsed() < TIMEOUT);
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::ESRCH));
}
