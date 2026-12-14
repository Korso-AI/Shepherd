//! One logical MCP server per relay, including its capability negotiation.
use crate::{
    consent, format, git,
    hub::{self, Error},
    session::Session,
    wire::*,
};
use rmcp::model::{ClientRequest, JsonRpcRequest};
use serde_json::{Value, json};
use std::sync::LazyLock;
pub type Request = JsonRpcRequest<ClientRequest>;
pub type Response = Value;
static SURFACE: LazyLock<Value> =
    LazyLock::new(|| serde_json::from_str(include_str!("surface.json")).unwrap());
pub fn tools() -> &'static [Value] {
    SURFACE["tools"].as_array().unwrap()
}

async fn initialize(s: &mut Session, p: &Value) -> Value {
    s.client = p["clientInfo"]["name"].as_str().map(str::to_owned);
    let instructions = if s.ctx.linked {
        SURFACE["linked"]
            .as_str()
            .unwrap()
            .replace("`fixture`", &format!("`{}`", s.ctx.workspace))
    } else if s.ctx.declined {
        "Shepherd (team coordination) is connected, but the user declined coordination for this repository. Do not call Shepherd tools or bring up coordination here. If the user asks to start coordinating this repo, call `link`.".into()
    } else {
        if p["capabilities"]["elicitation"].is_object() {
            let ctx = s.ctx.clone();
            s.tripwire = tokio::task::spawn_blocking(move || consent::Tripwire::start(&ctx))
                .await
                .ok()
        }
        SURFACE["dormant"].as_str().unwrap().to_owned()
    };
    let version = p["protocolVersion"]
        .as_str()
        .filter(|v| {
            matches!(
                *v,
                "2024-10-07" | "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25"
            )
        })
        .unwrap_or("2025-11-25");
    json!({"protocolVersion":version,"serverInfo":{"name":"shepherd","version":env!("CARGO_PKG_VERSION")},"capabilities":{"tools":{"listChanged":true}},"instructions":instructions})
}

pub async fn dispatch(s: &mut Session, request: Request) -> Response {
    let id = request.id;
    let req = json!(request.request);
    let p = &req["params"];
    let result = match req["method"].as_str() {
        Some("initialize") => initialize(s, p).await,
        Some("ping") => json!({}),
        Some("tools/list") => {
            json!({"tools":tools().iter().filter(|t|s.visible()||t["name"]=="link").collect::<Vec<_>>()})
        }
        Some("tools/call") => {
            let previous = s.active.as_ref().map(|j| j.session_id.clone());
            let name = p["name"].as_str().unwrap_or("");
            let result = call(s, name, p.get("arguments").cloned().unwrap_or(json!({}))).await;
            let error = result.is_err();
            let mut text = result.unwrap_or_else(|e| e);
            for secret in [
                Some(&s.ctx.token),
                previous.as_ref(),
                s.active.as_ref().map(|j| &j.session_id),
            ]
            .into_iter()
            .flatten()
            {
                if !secret.is_empty() {
                    text = text.replace(secret, "[redacted]")
                }
            }
            let mut v = json!({"content":[{"type":"text","text":text}]});
            if error {
                v["isError"] = json!(true)
            }
            v
        }
        _ => {
            return json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}});
        }
    };
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn invalid(name: &str, args: &Value) -> String {
    let schema = &tools().iter().find(|t| t["name"] == name).unwrap()["inputSchema"];
    let mut missing = Vec::new();
    for key in schema["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if args.get(key).is_some() {
            continue;
        }
        let Some(expected) = schema["properties"][key]["type"].as_str() else {
            continue;
        };
        missing.push(format!("  {{\n    \"code\": \"invalid_type\",\n    \"expected\": \"{expected}\",\n    \"received\": \"undefined\",\n    \"path\": [\n      \"{key}\"\n    ],\n    \"message\": \"Required\"\n  }}"));
    }
    let detail = if missing.is_empty() {
        "Check the tool input schema.".into()
    } else {
        format!("[\n{}\n]", missing.join(",\n"))
    };
    format!("MCP error -32602: Input validation error: Invalid arguments for tool {name}: {detail}")
}
async fn call(s: &mut Session, name: &str, args: Value) -> Result<String, String> {
    if !tools().iter().any(|t| t["name"] == name) {
        return Err(format!("MCP error -32602: Tool {name} not found"));
    }
    if name != "link" && !s.visible() {
        return Err(format!("MCP error -32602: Tool {name} disabled"));
    }
    let mut body = match name {
        "link" => {
            let slug = args
                .get("workspace")
                .map(|v| {
                    v.as_str()
                        .filter(|w| !w.is_empty())
                        .ok_or_else(|| invalid(name, &args))
                })
                .transpose()?;
            return s.link(slug).await;
        }
        "unlink" => return s.unlink().await,
        "decline" => return s.decline(),
        "work" => WorkAgentInput::try_from(args.clone()).map(|v| json!(v)),
        "done" => DoneAgentInput::try_from(args.clone()).map(|v| json!(v)),
        "announce" => AnnounceAgentInput::try_from(args.clone()).map(|v| json!(v)),
        _ => SyncAgentInput::try_from(args.clone()).map(|v| json!(v)),
    }
    .map_err(|_| invalid(name, &args))?;
    if let Err(advisory) = s.gate().await {
        return Ok(advisory);
    }
    let active = s.active.as_ref().unwrap();
    body["sessionId"] = json!(active.session_id);
    if matches!(name, "sync" | "work") {
        let ctx = s.ctx.clone();
        if let Ok(Some(report)) = tokio::task::spawn_blocking(move || git::report(&ctx)).await {
            body["changeReport"] = json!(report)
        }
    }
    let path = format!("/{name}");
    let mut text = match coordinate(s, &path, body).await {
        Ok(text) => text,
        Err(Error::Malformed) => {
            return Ok(
                "Coordination hub returned an invalid response — proceeding uncoordinated.".into(),
            );
        }
        Err(e) => {
            return Ok(format!(
                "Coordination hub unreachable — proceeding uncoordinated. {}",
                e.detail(&path)
            ));
        }
    };
    for extra in [s.guidance.take(), s.notice()].into_iter().flatten() {
        text.push_str("\n\n");
        text.push_str(&extra)
    }
    Ok(text)
}
async fn coordinate(s: &mut Session, path: &str, body: Value) -> Result<String, Error> {
    let ctx = &s.ctx;
    let (l, id) = match path {
        "/work" => {
            let r: WorkResponse = hub::request(ctx, path, Some(body)).await?;
            (r.landscape, Some(r.work_item_id))
        }
        "/sync" => {
            let r: SyncResponse = hub::request(ctx, path, Some(body)).await?;
            (r.landscape, None)
        }
        _ => {
            let (mut base, items) = if path == "/done" {
                let r: DoneResponse = hub::request(ctx, path, Some(body)).await?;
                (
                    "Work item released. Call work again before your next edit in a new area."
                        .to_string(),
                    r.announcements,
                )
            } else {
                let r: AnnounceResponse = hub::request(ctx, path, Some(body)).await?;
                (
                    format!("Announcement sent (id: {}).", r.announcement_id),
                    r.announcements,
                )
            };
            if !items.is_empty() {
                base.push_str("\n\n");
                base.push_str(&format::announcements(&items, false))
            }
            return Ok(base);
        }
    };
    let mut text = format::landscape(&l, &s.active.as_ref().unwrap().agent_name, id.as_deref());
    if !l.change_records.is_empty() {
        let launch = ctx.launch.clone();
        if let Ok(section) =
            tokio::task::spawn_blocking(move || format::changes(&launch, &l.change_records)).await
        {
            text.push_str(&section)
        }
    }
    Ok(text)
}
pub(crate) mod connection;
