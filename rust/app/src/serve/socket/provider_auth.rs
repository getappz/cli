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

pub(super) fn mutate(
    authority: &auth::Authority,
    sid: &str,
    request: &RpcId,
    payload: &Value,
    logout: bool,
) -> Value {
    if !authority.has_scope(sid, MANAGE) {
        return scope_denied(request, MANAGE);
    }
    let Some(instance) = super::provider_install::instance_id(&payload["instanceId"]) else {
        return exit(request, None);
    };
    let operation = if logout { "logout" } else { "removeMethod" };
    if let Err(error) = require(authority, instance, operation) {
        return failure(request, error);
    }
    let result = if logout {
        authority.codex_signin.logout(authority.dir(), instance)
    } else {
        let Some(method) = payload["methodId"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 128 && id.trim() == *id)
        else {
            return exit(request, None);
        };
        authority.codex_signin.remove_method(authority.dir(), instance, method)
    };
    match result {
        Ok(state) => exit(request, Some(state)),
        Err((operation, detail)) => failure(request, setup_error(instance, operation, detail)),
    }
}
