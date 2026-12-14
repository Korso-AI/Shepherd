//! The hosted console accepts one named operation per request. No retries,
//! redirects, arbitrary paths or upstream error bodies in diagnostics.
use crate::{
    commands::{CliError, Command, Output, Profile, id},
    wire::*,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    io::{self, Read},
    time::Duration,
};
const MANAGE: &str = "/api/shepherd-device/manage";
fn uncertain() -> CliError {
    io::Error::other("No valid response. Check current state before retrying a change.")
}
pub fn request(
    origin: &str,
    token: &str,
    path: &str,
    body: Option<&Value>,
) -> io::Result<(u16, Value)> {
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|_| uncertain())?;
    let url = format!("{origin}{path}");
    let req = match body {
        Some(value) => client.post(url).json(value),
        None => client.get(url),
    };
    let response = req.bearer_auth(token).send().map_err(|_| uncertain())?;
    let status = response.status().as_u16();
    if status != 200 {
        return Ok((status, Value::Null));
    }
    let mut bytes = Vec::new();
    const MAX: u64 = 16 * 1024 * 1024;
    response
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| uncertain())?;
    if bytes.len() as u64 > MAX {
        return Err(uncertain());
    }
    Ok((
        status,
        serde_json::from_slice(&bytes).map_err(|_| uncertain())?,
    ))
}
fn validated<T: DeserializeOwned + Serialize>(raw: Value) -> io::Result<Value> {
    serde_json::to_value(serde_json::from_value::<T>(raw).map_err(|_| uncertain())?)
        .map_err(|_| uncertain())
}
fn store(profile: &Profile, raw: Value) -> io::Result<Value> {
    let minted: MintTokenResponse = serde_json::from_value(raw).map_err(|_| uncertain())?;
    if !id(&minted.id) || minted.token.is_empty() {
        return Err(uncertain());
    }
    match (profile.save)(&minted.id, &minted.token) {
        Ok(key) => Ok(json!({"id":minted.id,"keychain":key})),
        Err(_) => Err(io::Error::other(format!(
            "Token {} created but secure storage failed. Revoke this ID immediately in the same scope.",
            minted.id
        ))),
    }
}
fn response(op: &str, raw: Value, profile: &Profile, email: bool) -> io::Result<Value> {
    match op {
        "team.list" => validated::<ListWorkspacesResponse>(raw),
        "team.create" => validated::<CreateWorkspaceResponse>(raw),
        "team.members" => validated::<ListMembersResponse>(raw),
        "team.invite" if email => validated::<InviteByEmailResponse>(raw),
        "team.invite" => {
            let mut invite = validated::<InviteResponse>(raw)?;
            let code = invite["code"]
                .as_str()
                .filter(|c| id(c))
                .ok_or_else(uncertain)?;
            let link = format!("{}/shepherd/join/{code}", profile.console);
            invite.as_object_mut().unwrap().remove("code");
            invite["link"] = json!(link);
            Ok(invite)
        }
        "team.invites" => validated::<ListEmailInvitesResponse>(raw),
        "team.remove" => validated::<RemoveMemberResponse>(raw),
        "team.role" => validated::<SetMemberRoleResponse>(raw),
        "team.transfer" => validated::<TransferOwnershipResponse>(raw),
        "team.leave" => validated::<LeaveWorkspaceResponse>(raw),
        "team.delete" => validated::<DeleteWorkspaceResponse>(raw),
        "token.list" => validated::<ListTokensResponse>(raw),
        "token.create" => store(profile, raw),
        "token.revoke" | "team.revoke-invite" => validated::<RevokeResponse>(raw),
        "status" => validated::<WorkspaceLandscapeResponse>(raw),
        "announce" => validated::<WorkspaceAnnounceResponse>(raw),
        "feedback" => validated::<FeedbackResponse>(raw),
        _ => Err(uncertain()),
    }
}
pub fn send(command: Command, profile: &Profile) -> Result<Output, CliError> {
    let Command { op, mut body } = command;
    let email = body.get("email").is_some();
    let (status, raw) = if profile.hosted {
        body["op"] = json!(op);
        (profile.request)(MANAGE, Some(&body))?
    } else {
        let unsupported = || {
            io::Error::other("TEAM_TOKEN supports status, announce and feedback without --team.")
        };
        if body.get("workspaceId").is_some() {
            return Err(unsupported());
        }
        match op {
            "status" => (profile.request)("/workspace/landscape", None)?,
            "announce" => (profile.request)("/workspace/announce", Some(&body))?,
            "feedback" => (profile.request)("/feedback", Some(&body))?,
            _ => return Err(unsupported()),
        }
    };
    match status {
        200 => response(op, raw, profile, email),
        501 if email => Err(io::Error::other(
            "Email disabled. To create a link, run shepherd team invite --link --team ID.",
        )),
        409 => Err(io::Error::other(
            "409 conflict. Check ownership, membership and last-admin restrictions.",
        )),
        401 if profile.hosted => Err(io::Error::other("401 access denied. Run shepherd login.")),
        _ => Err(io::Error::other(format!(
            "Shepherd returned HTTP {status}. Check access and current state before retrying."
        ))),
    }
}
