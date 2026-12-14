//! The IPC reader remains responsive to cancellation while the session awaits HTTP.
use super::{Request, dispatch};
use crate::{
    context::{self, Launch},
    ipc::{Channel, MAX_QUEUE},
    session,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    runtime::Handle,
    sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
};

type Pending = Arc<Mutex<HashMap<String, Option<oneshot::Sender<()>>>>>;
struct Frame {
    message: Value,
    cancel: oneshot::Receiver<()>,
    _permit: OwnedSemaphorePermit,
}

pub fn run(mut reader: Channel, runtime: Handle) -> io::Result<()> {
    let launch: Launch = serde_json::from_slice(&reader.receive()?)?;
    let writer = reader.try_clone()?;
    let (tx, rx) = mpsc::channel(32);
    let pending = Pending::default();
    let bytes = Arc::new(Semaphore::new(MAX_QUEUE));
    let (_live, closed) = oneshot::channel();
    runtime.spawn(serve(launch, writer, rx, pending.clone(), closed));
    loop {
        let data = reader.receive()?;
        let Ok(message) = serde_json::from_slice::<Value>(&data) else {
            continue;
        };
        if message["jsonrpc"] != "2.0" {
            continue;
        }
        if message["method"] == "notifications/cancelled" {
            if let Some(cancel) = pending
                .lock()
                .unwrap()
                .get_mut(&message["params"]["requestId"].to_string())
                .and_then(Option::take)
            {
                let _ = cancel.send(());
            }
            continue;
        }
        let (stop, cancel) = oneshot::channel();
        if message.get("method").is_some() {
            if !message["id"].is_string() && !message["id"].is_number() {
                continue;
            }
            let mut map = pending.lock().unwrap();
            let key = message["id"].to_string();
            if map.contains_key(&key) {
                continue;
            }
            map.insert(key, Some(stop));
        } else if message["id"] != "shepherd-link" {
            continue;
        }
        let permit = bytes
            .clone()
            .try_acquire_many_owned(data.len() as u32)
            .map_err(|_| io::ErrorKind::WouldBlock)?;
        tx.try_send(Frame {
            message,
            cancel,
            _permit: permit,
        })
        .map_err(|_| io::ErrorKind::WouldBlock)?;
    }
}
async fn send(mut channel: Channel, reply: Value) -> Option<Channel> {
    tokio::task::spawn_blocking(move || {
        let result = serde_json::to_vec(&reply)
            .map_err(io::Error::from)
            .and_then(|data| channel.send(&data));
        if result.is_err() {
            // The blocking reader owns a clone and may never receive another frame.
            channel.disconnect_server();
            return None;
        }
        Some(channel)
    })
    .await
    .ok()?
}
async fn serve(
    launch: Launch,
    mut writer: Channel,
    mut rx: mpsc::Receiver<Frame>,
    pending: Pending,
    closed: oneshot::Receiver<()>,
) {
    let Ok(resolved) = tokio::task::spawn_blocking(move || context::resolve(launch)).await else {
        return;
    };
    let mut session = None;
    let run = async {
        session = match resolved {
            Ok(ctx) => Some(session::open(ctx).await),
            Err(_) => None,
        };
        let mut tick = tokio::time::interval(Duration::from_secs(30));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        loop {
            let visible = session.as_ref().is_some_and(|s| s.visible());
            let delay = session
                .as_ref()
                .and_then(|s| s.next_beat)
                .map(|due| due.saturating_duration_since(std::time::Instant::now()))
                .unwrap_or(Duration::from_secs(3600));
            let reply = tokio::select! {
                _ = tokio::time::sleep(delay) => {
                    if let Some(s) = &mut session {
                        let _ = crate::scheduler::tick(s, std::time::Instant::now()).await;
                    }
                    None
                },

                _ = tick.tick() => match &mut session {
                    Some(s) => s.poll().await,
                    None => None,
                },
                next = rx.recv() => {
                    let Some(frame) = next else { break };
                    if rx.is_closed() { break }
                    respond(&mut session,frame,&pending).await
                }
            };
            if session.as_ref().is_some_and(|s| s.visible()) != visible {
                let notice = json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"});
                let Some(next) = send(writer, notice).await else {
                    break;
                };
                writer = next
            }
            if let Some(reply) = reply {
                let Some(next) = send(writer, reply).await else {
                    break;
                };
                writer = next
            }
        }
    };
    tokio::select! {biased; _=closed=>{},_=run=>{}}
    if let Some(s) = &mut session {
        s.close().await
    }
}
async fn process(session: &mut Option<session::Session>, msg: Value) -> Value {
    let id = msg["id"].clone();
    if msg["method"] == "ping" {
        return json!({"jsonrpc":"2.0","id":id,"result":{}});
    }
    let Some(s) = session else {
        return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"Invalid Shepherd launch configuration"}});
    };
    match serde_json::from_value::<Request>(msg) {
        Ok(req) => dispatch(s, req).await,
        Err(_) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"Invalid MCP request"}})
        }
    }
}

async fn respond(
    session: &mut Option<session::Session>,
    frame: Frame,
    pending: &Pending,
) -> Option<Value> {
    if frame.message.get("method").is_none() {
        if let Some(s) = session {
            s.answer(&frame.message["result"]).await
        }
        return None;
    }
    let key = frame.message["id"].to_string();
    let reply = tokio::select! {
        biased;
        _ = frame.cancel => None,
        result = process(session,frame.message) => Some(result),
    };
    pending.lock().unwrap().remove(&key);
    reply
}
