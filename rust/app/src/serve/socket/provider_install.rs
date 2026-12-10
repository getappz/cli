use super::{RpcId, Value, auth, exit, failure, json, rpc_config, scope_denied};

const MANAGE: &str = "providers:manage";

pub(super) fn instance_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|id| crate::provider_jobs::valid_instance_id(id))
}

fn setup_error(instance: &str, operation: &str, detail: &str) -> Value {
    json!({"_tag":"ProviderSetupError","instanceId":instance,"operation":operation,"detail":detail})
}

fn require(
    authority: &auth::Authority,
    instance: &str,
    operation: &str,
    start: bool,
) -> Result<Value, Value> {
    let settings = rpc_config::get_settings(authority.dir());
    let entry = &settings["providerInstances"][instance];
    if entry["driver"] != "codex" && !(instance == "codex" && entry["driver"].is_null()) {
        return Err(setup_error(
            instance,
            operation,
            "Managed installation is not available for this provider instance.",
        ));
    }
    if !crate::codex_managed::managed(entry) {
        return Err(setup_error(
            instance,
            operation,
            "Choose managed setup to install Codex in Appz Studio.",
        ));
    }
    if start && !crate::codex_install::managed::default_binary(entry) {
        return Err(setup_error(
            instance,
            operation,
            "This instance uses a custom executable. Clear its binary path to manage installation in Appz Studio.",
        ));
    }
    Ok(settings)
}

pub(super) fn watch(authority: &auth::Authority, instance: &str) -> Result<Value, Value> {
    let settings = require(authority, instance, "observe-install", false)?;
    let dir = authority.dir();
    if matches!(crate::policy_cli::installed_policy(), Ok(None)) {
        authority.codex_install.watch(
            dir.to_owned(),
            settings["enableProviderUpdateChecks"] != false,
        );
    }
    Ok(authority.codex_install.state(dir))
}

pub(super) fn mutate(
    authority: &auth::Authority,
    sid: &str,
    request: &RpcId,
    payload: &Value,
    operation: &str,
) -> Value {
    let permitted = || authority.has_scope(sid, MANAGE);
    if !permitted() {
        return scope_denied(request, MANAGE);
    }
    let Some(instance) = instance_id(&payload["instanceId"]) else {
        return exit(request, None);
    };
    if let Err(error) = require(authority, instance, operation, operation != "cancel") {
        return failure(request, error);
    }
    if !matches!(crate::policy_cli::installed_policy(), Ok(None)) {
        return failure(
            request,
            setup_error(
                instance,
                operation,
                "Managed provider installation is unavailable.",
            ),
        );
    }
    let result = match operation {
        "install" => authority
            .codex_install
            .start(authority.dir().to_owned(), permitted),
        "remove-install" => authority.codex_install.remove(authority.dir(), permitted),
        _ => {
            let Some(id) = payload["operationId"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 128 && id.trim() == *id)
            else {
                return exit(request, None);
            };
            if !permitted() {
                return scope_denied(request, MANAGE);
            }
            authority.codex_install.cancel(id)
        }
    };
    if !permitted() {
        return scope_denied(request, MANAGE);
    }
    match result {
        Ok(state) => exit(request, Some(state)),
        Err(detail) => failure(request, setup_error(instance, operation, detail)),
    }
}
