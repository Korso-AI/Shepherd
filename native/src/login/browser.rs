use super::{
    LoginError::{self, *},
    origin,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use url::Url;

#[cfg(windows)]
pub(super) fn open(url: &Url) -> Result<(), LoginError> {
    use std::ptr::null;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let url: Vec<_> = url.as_str().encode_utf16().chain([0]).collect();
    // ShellExecuteW hands the URL directly to the registered browser without a command shell.
    let status = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            null(),
            url.as_ptr(),
            null(),
            null(),
            1,
        )
    };
    if status as isize <= 32 {
        return Err(Browser);
    }
    Ok(())
}
#[cfg(unix)]
pub(super) fn open(url: &Url) -> Result<(), LoginError> {
    use std::process::{Command, Stdio};
    let opener = if cfg!(target_os = "macos") {
        "/usr/bin/open"
    } else {
        "xdg-open"
    };
    Command::new(opener)
        .arg(url.as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| Browser)?;
    Ok(())
}

fn random() -> Result<String, LoginError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Local)?;
    Ok(B64.encode(bytes))
}

fn callback(stream: &mut TcpStream, state: &str, deadline: Instant) -> Result<String, LoginError> {
    let mut buf = [0u8; 4096];
    let mut len = 0;
    while !buf[..len].windows(4).any(|s| s == b"\r\n\r\n") {
        let left = deadline
            .checked_duration_since(Instant::now())
            .ok_or(Cancelled)?;
        stream
            .set_read_timeout(Some(left.min(Duration::from_secs(3))))
            .map_err(|_| Cancelled)?;
        let n = stream.read(&mut buf[len..]).map_err(|_| Cancelled)?;
        if n == 0 {
            return Err(Cancelled);
        }
        len += n;
    }
    let line = std::str::from_utf8(&buf[..len])
        .map_err(|_| Cancelled)?
        .lines()
        .next()
        .ok_or(Cancelled)?;
    let query = line
        .strip_prefix("GET /callback?")
        .and_then(|s| s.strip_suffix(" HTTP/1.1"))
        .ok_or(Cancelled)?;
    let mut code = None;
    let mut verified = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match &*key {
            "state" if !verified && bool::from(value.as_bytes().ct_eq(state.as_bytes())) => {
                verified = true
            }
            "code"
                if code.is_none() && value.len() == 43 && B64.decode(value.as_bytes()).is_ok() =>
            {
                code = Some(value.into_owned())
            }
            _ => return Err(Cancelled),
        }
    }
    code.filter(|_| verified && Instant::now() < deadline)
        .ok_or(Cancelled)
}

pub fn authorize<T>(
    console: &str,
    id: Option<&str>,
    timeout: Duration,
    open: impl FnOnce(&Url) -> Result<(), LoginError>,
    exchange: impl FnOnce(serde_json::Value) -> Result<T, LoginError>,
) -> Result<T, LoginError> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|_| Local)?;
    listener.set_nonblocking(true).map_err(|_| Local)?;
    let uri = format!(
        "http://{}/callback",
        listener.local_addr().map_err(|_| Local)?
    );
    let verifier = random()?;
    let state = random()?;
    let mut url =
        Url::parse(&format!("{}/shepherd/device", origin(console)?)).map_err(|_| Origin)?;
    let host = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let label = format!("Shepherd CLI ({}) {}", std::env::consts::OS, host);
    let label: String = label
        .chars()
        .filter(|c| c.is_ascii_graphic() || *c == ' ')
        .take(80)
        .collect();
    url.query_pairs_mut()
        .append_pair("callback", &uri)
        .append_pair("state", &state)
        .append_pair("challenge", &B64.encode(Sha256::digest(&verifier)))
        .append_pair("device", label.trim());
    if let Some(id) = id {
        url.query_pairs_mut().append_pair("deviceId", id);
    }
    let deadline = Instant::now() + timeout.min(Duration::from_secs(300));
    // NextURL rewrites literal loopback IPs even inside a query to localhost.
    // Escape dots on the browser leg so approval and exchange bind the same URI.
    let query = url.query().ok_or(Origin)?.replace('.', "%2E");
    url.set_query(Some(&query));
    open(&url)?;
    let mut stream = loop {
        if Instant::now() >= deadline {
            return Err(Cancelled);
        }
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20))
            }
            _ => return Err(Local),
        }
    };
    drop(listener);
    let code = callback(&mut stream, &state, deadline)?;
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _=stream.write_all(b"HTTP/1.1 200 OK\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nReturn to Shepherd CLI to check the result.");
    drop(stream);
    exchange(serde_json::json!({"verifier":verifier,"code":code,"callback":uri}))
}
