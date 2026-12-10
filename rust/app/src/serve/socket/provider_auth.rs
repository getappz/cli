use super::{RpcId, Value, auth, exit, failure, json, rpc_config, scope_denied};

pub(super) const MANAGE: &str = "providers:manage";

fn setup_error(instance: &str, operation: &str, detail: &str) -> Value {
    json!({"_tag":"ProviderSetupError","instanceId":instance,"operation":operation,"detail":detail})
}

/// Only managed Codex instances have Appz Studio sign-in, as in Node's provider registry.
fn require(authority: &auth::Authority, instance: &str, operation: &str) -> Result<(), Value> {
    let settings = rpc_config::get_settings(authority.dir());
    let entry = &settings["providerInstances"][instance];
    let codex = entry["driver"] == "codex" || (instance == "codex" && entry["driver"].is_null());
    if !codex || !crate::codex_managed::managed(entry) {
        return Err(setup_error(instance, operation, "This provider does not support sign-in in Appz Studio."));
    }
    Ok(())
}

pub(super) fn watch(authority: &auth::Authority, sid: &str, instance: &str) -> Result<Value, Value> {
    require(authority, instance, "subscribe")?;
    Ok(authority.codex_signin.watch(authority.dir(), instance, sid))
}

fn operation_id(value: &Value) -> Option<&str> {
    value.as_str().filter(|id| !id.is_empty() && id.len() <= 128 && id.trim() == *id)
}

/// Node's `ProviderAuthService.stopSessions`, run before a credential change.
fn stop_sessions(
    dir: &std::path::Path,
    instance: &str,
    codex: &std::sync::Arc<crate::provider_run::CodexPool>,
) -> impl FnOnce() -> Result<(), (&'static str, &'static str)> + Send + 'static {
    let (dir, instance, codex) = (dir.to_owned(), instance.to_owned(), codex.clone());
    move || {
        crate::provider_jobs::stop_instance_sessions(&dir, &instance, &codex)
            .map_err(|_| ("stopSessions", "Could not stop all sessions for this provider. Try again."))
    }
}

pub(super) fn mutate(
    authority: &auth::Authority,
    sid: &str,
    request: &RpcId,
    payload: &Value,
    method: &str,
    codex: &std::sync::Arc<crate::provider_run::CodexPool>,
) -> Value {
    if !authority.has_scope(sid, MANAGE) {
        return scope_denied(request, MANAGE);
    }
    let Some(instance) = super::provider_install::instance_id(&payload["instanceId"]) else {
        return exit(request, None);
    };
    let operation = method.strip_prefix("provider.auth.").unwrap_or(method);
    if let Err(error) = require(authority, instance, operation) {
        return failure(request, error);
    }
    let (sign_in, dir) = (&authority.codex_signin, authority.dir());
    let stop_sessions = stop_sessions(dir, instance, codex);
    let result = match operation {
        "logout" => sign_in.logout(dir, instance, stop_sessions),
        "removeMethod" => {
            let Some(method) = operation_id(&payload["methodId"]) else { return exit(request, None) };
            sign_in.remove_method(dir, instance, method)
        }
        "start" => {
            let method = match payload.get("methodId") {
                None => None,
                Some(id) => match operation_id(id) {
                    Some(id) => Some(id),
                    None => return exit(request, None),
                },
            };
            let client_callback = match payload.get("callbackMode").map(Value::as_str) {
                None | Some(Some("server")) => false,
                Some(Some("client")) => true,
                Some(_) => return exit(request, None),
            };
            sign_in.start(dir, instance, sid, method, payload["returnUrl"].as_str(), client_callback, stop_sessions)
        }
        _ => {
            let Some(flow) = operation_id(&payload["flowId"]) else { return exit(request, None) };
            if operation == "cancel" {
                sign_in.cancel(instance, sid, flow)
            } else {
                let Some(callback) = payload["callbackUrl"]
                    .as_str()
                    .map(str::trim)
                    .filter(|url| !url.is_empty() && url.len() <= 16_384)
                else {
                    return exit(request, None);
                };
                sign_in.complete(dir, instance, sid, flow, callback)
            }
        }
    };
    match result {
        Ok(state) => exit(request, Some(state)),
        Err((operation, detail)) => failure(request, setup_error(instance, operation, detail)),
    }
}

/// `provider.chatgpt.reconnect-profile` and `provider.chatgpt.import-profile`.
pub(super) fn transfer(
    authority: &auth::Authority,
    sid: &str,
    request: &RpcId,
    payload: &Value,
    method: &str,
    codex: &std::sync::Arc<crate::provider_run::CodexPool>,
) -> Value {
    if !authority.has_scope(sid, MANAGE) {
        return scope_denied(request, MANAGE);
    }
    let Some(instance) = super::provider_install::instance_id(&payload["instanceId"]) else {
        return exit(request, None);
    };
    let operation = if method == "provider.chatgpt.import-profile" { "import" } else { "export" };
    if let Err(error) = require(authority, instance, operation) {
        return failure(request, error);
    }
    let dir = authority.dir();
    let result = if operation == "export" {
        let Some(method) = payload["methodId"].as_str() else { return exit(request, None) };
        crate::codex_managed::signin::reconnect_profile(dir, instance, method)
    } else {
        if !crate::codex_managed::signin::valid_transfer(&payload["profile"]) {
            return exit(request, None);
        }
        authority.codex_signin.import_profile(dir, instance, &payload["profile"], stop_sessions(dir, instance, codex))
    };
    match result {
        Ok(value) => exit(request, Some(value)),
        Err((operation, detail)) => failure(request, setup_error(instance, operation, detail)),
    }
}

/// Starts `provider.chatgpt.handoff.subscribe`; the caller has checked `providers:manage`.
pub(super) fn handoff(authority: &auth::Authority, sid: &str, payload: &Value) -> Result<crate::codex_managed::signin::Handoff, Option<Value>> {
    let instance = super::provider_install::instance_id(&payload["instanceId"]).ok_or(None)?;
    let text = |key: &str, limit: usize| payload[key].as_str().filter(|value| value.len() <= limit);
    let environment_id = text("environmentId", 256).filter(|id| !id.trim().is_empty()).ok_or(None)?;
    let return_url = text("returnUrl", 4_096).ok_or(None)?;
    text("attemptId", 128).ok_or(None)?;
    let profile = match &payload["profile"] {
        Value::Null if payload.get("profile").is_some() => None,
        profile => Some(crate::codex_managed::signin::valid_profile(profile).ok_or(None)?.clone()),
    };
    authority
        .codex_signin
        .handoff(authority.dir(), crate::codex_managed::signin::HandoffRequest {
            instance: instance.to_owned(),
            owner: sid.to_owned(),
            environment_id: environment_id.to_owned(),
            return_url: return_url.to_owned(),
            profile,
        })
        .map_err(|(operation, detail)| Some(setup_error(instance, operation, detail)))
}
