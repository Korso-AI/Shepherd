//! The input and output halves share only this relay's launch and outstanding IDs.
//! A broken pipe invalidates every outstanding call, even if send() succeeded.
use crate::{
    context::Launch,
    ipc::{self, Channel, MAX_FRAME, MAX_QUEUE},
};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    io::{self, BufRead, Read, Write},
    sync::{Arc, Mutex},
    thread,
};

const INTERRUPTED: &str = "Shepherd interrupted. Outcome of any pending change is uncertain. Call sync and reassert intended claims before relying on them.";

pub struct Initialization {
    generation: u16,
    launch: Launch,
    initialize: Option<Vec<u8>>,
}

pub fn resume(saved: &Initialization) -> io::Result<Channel> {
    let mut tx = ipc::connect(saved.generation)?;
    tx.send(&serde_json::to_vec(&saved.launch)?)?;
    if let Some(request) = &saved.initialize {
        tx.send(request)?;
    }
    Ok(tx)
}
struct State {
    saved: Initialization,
    tx: Option<Channel>,
    pending: HashSet<String>,
    bytes: usize,
}

impl State {
    fn forward(&mut self, line: &[u8]) -> io::Result<()> {
        let Ok(message) = serde_json::from_slice::<Value>(line) else {
            return Ok(());
        };
        if message["jsonrpc"] != "2.0" {
            return Ok(());
        }
        if message["method"] == "notifications/cancelled" {
            let key = message["params"]["requestId"].to_string();
            if self.pending.remove(&key) {
                self.bytes -= key.len()
            }
        } else if message.get("method").is_some()
            && (message["id"].is_string() || message["id"].is_number())
        {
            let key = message["id"].to_string();
            if self.pending.contains(&key) {
                return Ok(());
            }
            self.bytes += key.len();
            if self.bytes > MAX_QUEUE || self.pending.len() >= 64 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.pending.insert(key);
            if message["method"] == "initialize" {
                self.saved.initialize = Some(line.to_vec())
            }
        }
        if let Some(tx) = &mut self.tx
            && tx.send(line).is_err()
        {
            // The reader owns reconnection. Never resend this frame.
            self.tx = None;
        }
        Ok(())
    }
}
fn emit(reply: &Value) -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{reply}")?;
    out.flush()
}
fn output(mut rx: Channel, shared: Arc<Mutex<State>>) -> io::Result<()> {
    let mut interrupted = false;
    let mut restoring = false;
    loop {
        while let Ok(data) = rx.receive() {
            let mut reply: Value = serde_json::from_slice(&data)?;
            if reply.get("method").is_none() {
                // Replies are serialized by the daemon. Only consume our
                // replayed initialize, even when the next call reuses its ID.
                if restoring {
                    restoring = false;
                    continue;
                }
                let key = reply["id"].to_string();
                let mut state = shared.lock().unwrap();
                if !state.pending.remove(&key) {
                    continue;
                }
                state.bytes -= key.len();
            }
            if interrupted && let Some(items) = reply["result"]["content"].as_array_mut() {
                items.push(json!({"type":"text","text":INTERRUPTED}));
                interrupted = false;
            }
            emit(&reply)?;
        }
        interrupted = true;
        let mut attempt = 0;
        loop {
            let (failed, connected) = {
                let mut state = shared.lock().unwrap();
                state.tx = None;
                state.bytes = 0;
                let failed = std::mem::take(&mut state.pending);
                restoring = state.saved.initialize.is_some();
                let connected = resume(&state.saved).and_then(|tx| {
                    let reader = tx.try_clone()?;
                    state.tx = Some(tx);
                    Ok(reader)
                });
                (failed, connected)
            };
            for key in failed {
                let id: Value = serde_json::from_str(&key)?;
                emit(
                    &json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":INTERRUPTED}}),
                )?;
            }
            if let Ok(reader) = connected {
                rx = reader;
                break;
            }
            thread::sleep(crate::hub::backoff(attempt));
            attempt += 1;
        }
    }
}
pub fn run(generation: u16) -> io::Result<()> {
    let saved = Initialization {
        generation,
        launch: Launch::capture()?,
        initialize: None,
    };
    let tx = resume(&saved)?;
    let rx = tx.try_clone()?;
    let state = Arc::new(Mutex::new(State {
        saved,
        tx: Some(tx),
        pending: HashSet::new(),
        bytes: 0,
    }));
    let shared = state.clone();
    thread::Builder::new().spawn(move || {
        let _ = output(rx, shared);
        std::process::exit(1)
    })?;
    let mut stdin = io::stdin().lock();
    let mut line = vec![];
    loop {
        line.clear();
        if stdin
            .by_ref()
            .take(MAX_FRAME as u64 + 1)
            .read_until(b'\n', &mut line)?
            == 0
        {
            return Ok(());
        }
        if line.last() == Some(&b'\n') {
            line.pop();
        }
        if line.len() > MAX_FRAME {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        state.lock().unwrap().forward(&line)?;
    }
}
