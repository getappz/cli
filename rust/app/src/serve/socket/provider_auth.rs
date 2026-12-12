use super::{RpcId, Value, auth, exit, failure, json, rpc_config, scope_denied};

pub(super) const MANAGE: &str = "providers:manage";

fn setup_error(instance: &str, operation: &str, detail: &str) -> Value {
    json!({"_tag":"ProviderSetupError","instanceId":instance,"operation":operation,"detail":detail})
}

enum Driver {
    Codex,
    Grok,
    Acp,
}

/// Managed Codex, Grok Build and ACP Registry agents have Appz Studio sign-in, as in Node's
/// provider registry.
fn require(authority: &auth::Authority, instance: &str, operation: &str) -> Result<Driver, Value> {
    let settings = rpc_config::get_settings(authority.dir());
    let entry = &settings["providerInstances"][instance];
    let driver =
        |name: &str| entry["driver"] == name || (instance == name && entry["driver"].is_null());
    if driver("codex") && crate::codex_managed::managed(entry) {
        return Ok(Driver::Codex);
    }
    if driver("cursor") {
        return Ok(Driver::Grok);
    }
    if entry["driver"] == "acpRegistry" {
        return Ok(Driver::Acp);
    }
    Err(setup_error(
        instance,
        operation,
        "This provider does not support sign-in in Appz Studio.",
    ))
}

/// What Node's Cursor driver reads from the instance settings and its environment.
fn grok<'a>(
    authority: &'a auth::Authority,
    instance: &'a str,
    settings: &'a Value,
) -> crate::provider_run::cursor::signin::Instance<'a> {
    let entry = &settings["providerInstances"][instance];
    let configured_key =
        crate::serve::provider_configuration::environment(authority.dir(), instance, entry)
            .is_ok_and(|environment| {
                environment.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("CURSOR_API_KEY") && !value.trim().is_empty()
                })
            });
    crate::provider_run::cursor::signin::Instance {
        dir: authority.dir(),
        id: instance,
        display_name: entry["displayName"]
            .as_str()
            .filter(|name| !name.trim().is_empty())
            .unwrap_or("Grok Build"),
        enabled: entry["enabled"] != false,
        configured_key,
    }
}

pub(super) fn watch(
    authority: &auth::Authority,
    sid: &str,
    instance: &str,
) -> Result<Value, Value> {
    Ok(match require(authority, instance, "subscribe")? {
        Driver::Codex => authority.codex_signin.watch(authority.dir(), instance, sid),
        Driver::Grok => authority.grok_signin.watch(instance, sid),
        Driver::Acp => authority.acp_signin.watch(authority.dir(), instance, sid),
    })
}

fn operation_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| !id.is_empty() && id.len() <= 128 && id.trim() == *id)
}

/// Node's `ProviderAuthService.stopSessions`, run before a credential change.
fn stop_sessions(
    dir: &std::path::Path,
    instance: &str,
    codex: &std::sync::Arc<crate::provider_run::CodexPool>,
) -> impl FnOnce() -> Result<(), (&'static str, &'static str)> + Send + 'static {
    let (dir, instance, codex) = (dir.to_owned(), instance.to_owned(), codex.clone());
    move || {
        crate::provider_jobs::stop_instance_sessions(&dir, &instance, &codex).map_err(|_| {
            (
                "stopSessions",
                "Could not stop all sessions for this provider. Try again.",
            )
        })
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
    if operation == "respond"
        && (operation_id(&payload["flowId"]).is_none()
            || operation_id(&payload["interactionId"]).is_none()
            || !valid_response(&payload["response"]))
    {
        return exit(request, None);
    }
    match require(authority, instance, operation) {
        // Only ACP Registry sign-in shows an interaction that takes a response.
        Ok(Driver::Codex | Driver::Grok) if operation == "respond" => {
            let detail = "This sign-in interaction is no longer available.";
            return failure(request, setup_error(instance, operation, detail));
        }
        Ok(Driver::Codex) => {}
        Ok(Driver::Grok) => {
            return match grok_mutate(authority, sid, payload, instance, operation) {
                Ok(Some(state)) => exit(request, Some(state)),
                Ok(None) => exit(request, None),
                Err((operation, detail)) => {
                    failure(request, setup_error(instance, operation, detail))
                }
            };
        }
        Ok(Driver::Acp) => {
            return match acp_mutate(authority, sid, payload, instance, operation, codex) {
                Ok(Some(state)) => exit(request, Some(state)),
                Ok(None) => exit(request, None),
                Err((operation, detail)) => {
                    failure(request, setup_error(instance, operation, &detail))
                }
            };
        }
        Err(error) => return failure(request, error),
    }
    let (sign_in, dir) = (&authority.codex_signin, authority.dir());
    let stop_sessions = stop_sessions(dir, instance, codex);
    let result = match operation {
        "logout" => sign_in.logout(dir, instance, stop_sessions),
        "removeMethod" => {
            let Some(method) = operation_id(&payload["methodId"]) else {
                return exit(request, None);
            };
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
            sign_in.start(
                dir,
                instance,
                sid,
                method,
                payload["returnUrl"].as_str(),
                client_callback,
                stop_sessions,
            )
        }
        _ => {
            let Some(flow) = operation_id(&payload["flowId"]) else {
                return exit(request, None);
            };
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

/// `ProviderAuthResponse`.
fn valid_response(response: &Value) -> bool {
    let bounded = |value: &Value, max: usize| {
        value
            .as_str()
            .is_some_and(|text| text.encode_utf16().count() <= max)
    };
    match response["type"].as_str() {
        Some("browser") => matches!(response["action"].as_str(), Some("accept" | "decline")),
        Some("terminal") => {
            let between =
                |value: &Value, max| value.as_u64().is_some_and(|n| (1..=max).contains(&n));
            bounded(&response["data"], 4_096)
                && response.get("binary").is_none_or(Value::is_boolean)
                && response
                    .get("size")
                    .is_none_or(|size| between(&size["cols"], 500) && between(&size["rows"], 200))
        }
        Some("credentials") => response["values"].as_object().is_some_and(|values| {
            values.len() <= 16 && values.values().all(|value| bounded(value, 16_384))
        }),
        _ => false,
    }
}

/// Node's Cursor controller; `None` is a malformed request.
fn grok_mutate(
    authority: &auth::Authority,
    sid: &str,
    payload: &Value,
    instance: &str,
    operation: &str,
) -> Result<Option<Value>, crate::provider_run::cursor::signin::Failure> {
    let settings = rpc_config::get_settings(authority.dir());
    let sign_in = &authority.grok_signin;
    let flow = || operation_id(&payload["flowId"]);
    Ok(Some(match operation {
        "start" => {
            if payload
                .get("methodId")
                .is_some_and(|id| operation_id(id).is_none())
                || payload
                    .get("callbackMode")
                    .is_some_and(|mode| mode != "server" && mode != "client")
            {
                return Ok(None);
            }
            sign_in.start(grok(authority, instance, &settings), sid, || Ok(()))?
        }
        "logout" => sign_in.logout(grok(authority, instance, &settings), || Ok(()))?,
        "removeMethod" => {
            return Err((
                "removeMethod",
                "This provider does not support removing saved sign-in methods.",
            ));
        }
        "cancel" => {
            let Some(flow) = flow() else { return Ok(None) };
            sign_in.cancel(instance, sid, flow)?
        }
        _ => {
            if flow().is_none() {
                return Ok(None);
            }
            sign_in.complete()?
        }
    }))
}

/// Node's ACP Registry controller; `None` is a malformed request.
fn acp_mutate(
    authority: &auth::Authority,
    sid: &str,
    payload: &Value,
    instance: &str,
    operation: &str,
    codex: &std::sync::Arc<crate::provider_run::CodexPool>,
) -> Result<Option<Value>, crate::serve::acp_registry::signin::Error> {
    let (sign_in, dir) = (&authority.acp_signin, authority.dir());
    let stop_sessions = {
        let (dir, codex) = (dir.to_owned(), codex.clone());
        move |instance: &str| {
            crate::provider_jobs::stop_instance_sessions(&dir, instance, &codex).is_ok()
        }
    };
    let changed = {
        let dir = dir.to_owned();
        move |instance: &str| crate::provider_status::refresh(&dir, Some(instance))
    };
    let flow = || operation_id(&payload["flowId"]);
    Ok(Some(match operation {
        "start" => {
            let method = match payload.get("methodId") {
                None => None,
                Some(id) => match operation_id(id) {
                    Some(id) => Some(id),
                    None => return Ok(None),
                },
            };
            if payload
                .get("callbackMode")
                .is_some_and(|mode| mode != "server" && mode != "client")
            {
                return Ok(None);
            }
            sign_in.start(dir, instance, sid, method, stop_sessions, changed)?
        }
        "logout" => sign_in.logout(dir, instance, stop_sessions, changed)?,
        "removeMethod" => {
            let detail = "This provider does not support removing saved sign-in methods.";
            return Err(("removeMethod", detail.to_owned()));
        }
        "cancel" => {
            let Some(flow) = flow() else { return Ok(None) };
            sign_in.cancel(instance, sid, flow)?
        }
        "respond" => {
            let (Some(flow), Some(interaction)) = (flow(), operation_id(&payload["interactionId"]))
            else {
                return Ok(None);
            };
            sign_in.respond(instance, sid, flow, interaction, &payload["response"])?
        }
        _ => {
            let Some(flow) = flow() else { return Ok(None) };
            sign_in.complete(instance, sid, flow)?
        }
    }))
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
    let operation = if method == "provider.chatgpt.import-profile" {
        "import"
    } else {
        "export"
    };
    match require(authority, instance, operation) {
        Ok(Driver::Codex) => {}
        Ok(Driver::Grok | Driver::Acp) => {
            let detail = "This provider does not support ChatGPT profile transfer.";
            return failure(request, setup_error(instance, operation, detail));
        }
        Err(error) => return failure(request, error),
    }
    let dir = authority.dir();
    let result = if operation == "export" {
        let Some(method) = payload["methodId"].as_str() else {
            return exit(request, None);
        };
        crate::codex_managed::signin::reconnect_profile(dir, instance, method)
    } else {
        if !crate::codex_managed::signin::valid_transfer(&payload["profile"]) {
            return exit(request, None);
        }
        authority.codex_signin.import_profile(
            dir,
            instance,
            &payload["profile"],
            stop_sessions(dir, instance, codex),
        )
    };
    match result {
        Ok(value) => exit(request, Some(value)),
        Err((operation, detail)) => failure(request, setup_error(instance, operation, detail)),
    }
}

/// Starts `provider.chatgpt.handoff.subscribe`; the caller has checked `providers:manage`.
pub(super) fn handoff(
    authority: &auth::Authority,
    sid: &str,
    payload: &Value,
) -> Result<crate::codex_managed::signin::Handoff, Option<Value>> {
    let instance = super::provider_install::instance_id(&payload["instanceId"]).ok_or(None)?;
    let text = |key: &str, limit: usize| payload[key].as_str().filter(|value| value.len() <= limit);
    let environment_id = text("environmentId", 256)
        .filter(|id| !id.trim().is_empty())
        .ok_or(None)?;
    let return_url = text("returnUrl", 4_096).ok_or(None)?;
    text("attemptId", 128).ok_or(None)?;
    let profile = match &payload["profile"] {
        Value::Null if payload.get("profile").is_some() => None,
        profile => Some(
            crate::codex_managed::signin::valid_profile(profile)
                .ok_or(None)?
                .clone(),
        ),
    };
    authority
        .codex_signin
        .handoff(
            authority.dir(),
            crate::codex_managed::signin::HandoffRequest {
                instance: instance.to_owned(),
                owner: sid.to_owned(),
                environment_id: environment_id.to_owned(),
                return_url: return_url.to_owned(),
                profile,
            },
        )
        .map_err(|(operation, detail)| Some(setup_error(instance, operation, detail)))
}
