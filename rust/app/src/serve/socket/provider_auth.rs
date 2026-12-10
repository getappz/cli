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
    let stop_sessions = {
        let (dir, instance, codex) = (dir.to_owned(), instance.to_owned(), codex.clone());
        move || {
            crate::provider_jobs::stop_instance_sessions(&dir, &instance, &codex)
                .map_err(|_| ("stopSessions", "Could not stop all sessions for this provider. Try again."))
        }
    };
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
