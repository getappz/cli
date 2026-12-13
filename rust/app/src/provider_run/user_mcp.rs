//! The user's saved MCP servers for one thread, as Node's `resolveAgentTools` resolves them
//! (project overrides, then the thread's, disabled ones dropped, stored secrets filled in), and
//! each provider's shape for them from Node's adapters.
use crate::mcp_server::mcp_servers::secret_name;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::Path,
};

/// Node's `ResolvedMcpServer`s, sorted by name.
pub(crate) fn resolve(dir: &Path, settings: &Value, project: Option<&str>, thread_overrides: &Value) -> Vec<Value> {
    let mut merged = settings["mcpServers"].as_object().cloned().unwrap_or_default();
    // Node's `mergeProjectMcpServers`: a project entry without a transport only switches one.
    if let Some(id) = project
        && let Some(entries) = settings["projectSettingsOverrides"][id]["mcpServers"].as_object()
    {
        for (name, entry) in entries {
            let enabled = entry["enabled"].as_bool().unwrap_or(true);
            if let Some(transport) = entry.get("transport") {
                merged.insert(name.clone(), json!({"enabled": enabled, "transport": transport}));
            } else if let Some(inherited) = merged.get_mut(name) {
                inherited["enabled"] = enabled.into();
            }
        }
    }
    let mut servers: Vec<Value> = merged
        .into_iter()
        .filter_map(|(name, server)| {
            let enabled = thread_overrides[&name].as_bool()
                .unwrap_or_else(|| server["enabled"].as_bool().unwrap_or(true));
            let mut transport = server.get("transport").filter(|_| enabled)?.clone();
            // The secret lives under the entry's owner: the project when it defines the transport.
            let owner = project.filter(|id| {
                settings["projectSettingsOverrides"][id]["mcpServers"][&name].get("transport").is_some()
            });
            materialize(dir, owner, &name, &mut transport);
            Some(json!({"name": name, "transport": transport}))
        })
        .collect();
    servers.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    servers
}

/// Node's `materializeMcpServerSecrets`: a value typed into the file wins over a stored one.
fn materialize(dir: &Path, project: Option<&str>, server: &str, transport: &mut Value) {
    let fill = |kind: &str, variable: &mut Value| {
        if variable["sensitive"] != true || variable["valueRedacted"] != true
            || !variable["value"].as_str().unwrap_or_default().is_empty()
        {
            return;
        }
        let name = if kind == "oauth" { "clientSecret" } else { variable["name"].as_str().unwrap_or_default() };
        let path = dir.join("secrets").join(format!("{}.bin", secret_name(project, server, kind, name)));
        variable["value"] = fs::read_to_string(path).unwrap_or_default().into();
    };
    let (key, kind) = if transport["type"] == "stdio" { ("env", "env") } else { ("headers", "header") };
    for variable in transport.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten() {
        fill(kind, variable);
    }
    if let Some(secret) = transport.pointer_mut("/oauth/clientSecret") {
        fill("oauth", secret);
    }
}

/// Node's `mcpServerVariableRecord`: a redacted variable with no stored value is left out.
fn record(variables: &Value) -> Map<String, Value> {
    variables.as_array().into_iter().flatten()
        .filter(|v| !(v["valueRedacted"] == true && v["value"].as_str().unwrap_or_default().is_empty()))
        .map(|v| (v["name"].as_str().unwrap_or_default().to_owned(), v["value"].clone()))
        .collect()
}

fn pairs(variables: &Value) -> Value {
    record(variables).into_iter().map(|(name, value)| json!({"name": name, "value": value})).collect()
}

fn client_secret(transport: &Value) -> Option<&Value> {
    transport.pointer("/oauth/clientSecret/value").filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
}

/// Node's `claudeUserMcpServers`; Cursor's `cursorMcpServers` is the same without OAuth.
pub(crate) fn claude(server: &Value, oauth: bool) -> Value {
    let t = &server["transport"];
    if t["type"] == "stdio" {
        return json!({"type":"stdio","command":t["command"],"args":t["args"],"env":record(&t["env"])});
    }
    let mut config = json!({"type":"http","url":t["url"],"headers":record(&t["headers"])});
    if oauth && let Some(id) = t.pointer("/oauth/clientId") {
        config["oauth"] = json!({"clientId": id});
        if let Some(secret) = client_secret(t) {
            config["oauth"]["clientSecret"] = secret.clone();
        }
    }
    config
}

/// Node's `codexUserMcpServers`, without the `mcp_servers.` prefix.
pub(crate) fn codex(server: &Value) -> Value {
    let t = &server["transport"];
    if t["type"] == "stdio" {
        return json!({"command":t["command"],"args":t["args"],"env":record(&t["env"])});
    }
    let mut config = json!({"url":t["url"],"http_headers":record(&t["headers"])});
    if let Some(id) = t.pointer("/oauth/clientId") {
        config["oauth"] = json!({"client_id": id});
        if let Some(secret) = client_secret(t) {
            config["oauth"]["client_secret"] = secret.clone();
        }
    }
    config
}

/// Node's `acpUserMcpServers`.
pub(crate) fn acp(server: &Value) -> Value {
    let t = &server["transport"];
    if t["type"] == "stdio" {
        // ACP wants an absolute command, so a bare name is looked up on the agent's PATH, which
        // the server's own `PATH` variable overrides. Sent as typed when it isn't there.
        let env = record(&t["env"]);
        let path = ["PATH", "Path", "path"].iter().find_map(|key| env.get(*key)?.as_str());
        let command = t["command"].as_str().unwrap_or_default();
        let command = crate::serve::editors::command_path_with(command, path)
            .unwrap_or_else(|| command.to_owned());
        return json!({"name":server["name"],"command":command,"args":t["args"],"env":pairs(&t["env"])});
    }
    json!({"type":"http","name":server["name"],"url":t["url"],"headers":pairs(&t["headers"])})
}

/// Node's ACP session `mcpServers`: T3's own entries, then the user's. An agent that doesn't
/// advertise http rejects the whole session over one http entry, so those are dropped unless
/// `http` (Antigravity takes them unadvertised).
pub(crate) fn acp_session(user: &[Value], own: Vec<Value>, initialized: &Value, http: bool) -> Vec<Value> {
    let http = http || initialized["agentCapabilities"]["mcpCapabilities"]["http"] == true;
    own.into_iter().chain(user.iter().map(acp)).filter(|server| http || server["type"] != "http").collect()
}

/// Node's `withEnvironmentReferences`: a variable the server lacks may be exported by the user's
/// shell profile, which a desktop launch never read. Read each turn, so a rotated token arrives.
pub(crate) fn expand_from_environment(servers: Vec<Value>) -> Vec<Value> {
    let unset = std::cell::RefCell::new(BTreeSet::new());
    expand(servers.clone(), |name| {
        if std::env::var_os(name).is_none() {
            unset.borrow_mut().insert(name.to_owned());
        }
        None
    });
    let shell = login_shell_variables(std::env::var_os("SHELL"), &unset.into_inner());
    expand(servers, |name| std::env::var(name).ok().or_else(|| shell.get(name).cloned()))
}

/// The first of Node's `listLoginShellCandidates`: `$SHELL`, else the account's shell (a launcher
/// may start T3 without `SHELL`), else the platform's.
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn login_shell(shell: Option<String>, account: Option<String>) -> String {
    let fallback = if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/bash" };
    [shell, account].iter().flatten().map(|shell| shell.trim()).find(|shell| !shell.is_empty())
        .unwrap_or(fallback).to_owned()
}

/// Node's `readUserLoginShell`: the shell in the user's passwd entry.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn account_shell() -> Option<String> {
    // SAFETY: `passwd` is plain C data, so all zeroes is a valid value.
    let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is live for the call, and the length is the buffer's own.
    let status = unsafe {
        libc::getpwuid_r(libc::geteuid(), &mut entry, buffer.as_mut_ptr(), buffer.len(), &mut found)
    };
    if status != 0 || found.is_null() || entry.pw_shell.is_null() {
        return None;
    }
    // SAFETY: on success `pw_shell` is a C string inside `buffer`, which is still alive.
    unsafe { std::ffi::CStr::from_ptr(entry.pw_shell) }.to_str().ok().map(str::to_owned)
}

/// Node's `readLoginShellVariables`. `names` are identifiers, so they are safe as shell words.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn login_shell_variables(shell: Option<OsString>, names: &BTreeSet<String>) -> BTreeMap<String, String> {
    use crate::serve::editors::{Ran, run};
    if names.is_empty() {
        return BTreeMap::new();
    }
    let shell = login_shell(shell.and_then(|shell| shell.into_string().ok()), account_shell());
    // A profile may replace PATH, so as in Node `printenv` is also resolved on T3's own PATH.
    let printenv = crate::serve::editors::command_path_with("printenv", None)
        .filter(|path| !path.contains(['\'', '\\']))
        .unwrap_or_else(|| "/usr/bin/printenv".to_owned());
    // The inner `/bin/sh` reads exported variables with one syntax under bash, zsh and fish.
    let script = format!(
        r#"/bin/sh -c 'p=$(command -v printenv) || p=$1; shift; printf "T3_MCP_ENV\000"; for name; do printf "%s\000" "$("$p" "$name")"; done' t3 '{printenv}' {}"#,
        names.iter().map(String::as_str).collect::<Vec<_>>().join(" ")
    );
    let Ran::Done(true, output) = run(&shell, &["-ilc", &script], std::time::Duration::from_secs(5)) else {
        return BTreeMap::new();
    };
    // Whatever the profile printed comes before the marker.
    let Some((_, values)) = output.rsplit_once("T3_MCP_ENV\0") else {
        return BTreeMap::new();
    };
    names.iter().zip(values.split('\0'))
        .filter(|(_, value)| !value.is_empty())
        .map(|(name, value)| (name.clone(), value.to_owned()))
        .collect()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn login_shell_variables(_: Option<OsString>, _: &BTreeSet<String>) -> BTreeMap<String, String> {
    BTreeMap::new()
}

/// Node's `expandEnvironmentReferences`: `${NAME}`, `${env:NAME}` and `${NAME:-default}` in a
/// server's command, args, env, url, headers and OAuth client. A server naming an unset variable
/// with no default is left out, since it would start without its credential.
pub(crate) fn expand(servers: Vec<Value>, lookup: impl Fn(&str) -> Option<String>) -> Vec<Value> {
    servers.into_iter().filter_map(|mut server| {
        let mut unset = false;
        let mut expand = |value: &mut Value| {
            if let Some(text) = value.as_str() {
                *value = expand_text(text, &lookup, &mut unset).into();
            }
        };
        let t = &mut server["transport"];
        for key in ["command", "url"] {
            if let Some(value) = t.get_mut(key) {
                expand(value);
            }
        }
        for value in t.get_mut("args").and_then(Value::as_array_mut).into_iter().flatten() {
            expand(value);
        }
        for key in ["env", "headers"] {
            for variable in t.get_mut(key).and_then(Value::as_array_mut).into_iter().flatten() {
                expand(&mut variable["value"]);
            }
        }
        for pointer in ["/oauth/clientId", "/oauth/clientSecret/value"] {
            if let Some(value) = t.pointer_mut(pointer) {
                expand(value);
            }
        }
        (!unset).then_some(server)
    }).collect()
}

fn expand_text(text: &str, lookup: &impl Fn(&str) -> Option<String>, unset: &mut bool) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some((name, fallback, end)) = tail.strip_prefix("env:").and_then(reference).or_else(|| reference(tail))
        else {
            out.push_str("${");
            rest = tail;
            continue;
        };
        let variable = lookup(name);
        match fallback {
            // As in a shell, a default also stands in for an empty variable.
            Some(default) => out.push_str(variable.as_deref().filter(|v| !v.is_empty()).unwrap_or(default)),
            None => match variable {
                Some(value) => out.push_str(&value),
                None => *unset = true,
            },
        }
        rest = end;
    }
    out.push_str(rest);
    out
}

/// `NAME}` or `NAME:-default}` at the start of `body`: the name, the default, and what follows.
fn reference(body: &str) -> Option<(&str, Option<&str>, &str)> {
    let len = body.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(body.len());
    let name = &body[..len];
    if name.is_empty() || name.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let after = &body[len..];
    if let Some(end) = after.strip_prefix('}') {
        return Some((name, None, end));
    }
    let default = after.strip_prefix(":-")?;
    let close = default.find('}')?;
    Some((name, Some(&default[..close]), &default[close + 1..]))
}

/// A JSON value as a TOML inline value, for `codex exec -c key=value`.
pub(crate) fn toml_inline(value: &Value) -> String {
    match value {
        Value::Object(map) => format!("{{{}}}", map.iter()
            .map(|(key, value)| format!("{} = {}", json!(key), toml_inline(value)))
            .collect::<Vec<_>>().join(", ")),
        Value::Array(items) => format!("[{}]", items.iter().map(toml_inline).collect::<Vec<_>>().join(", ")),
        other => other.to_string(),
    }
}

/// A saved stdio server and a saved http one, for launcher tests.
#[cfg(test)]
pub(crate) fn launch_fixture() -> Vec<Value> {
    vec![
        json!({"name":"gh","transport":{"type":"stdio","command":"gh-mcp","args":["-v"],"env":[{"name":"TOKEN","value":"t"}]}}),
        json!({"name":"web","transport":{"type":"http","url":"https://web","headers":[]}}),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_project_and_thread_overrides_and_stored_secrets() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("secrets")).unwrap();
        fs::write(dir.path().join("secrets")
            .join(format!("{}.bin", secret_name(None, "gh", "env", "TOKEN"))), "s3cret").unwrap();
        let settings = json!({
            "mcpServers": {
                "gh": {"enabled": true, "transport": {"type":"stdio","command":"gh-mcp","args":["-v"],
                    "env":[{"name":"TOKEN","value":"","sensitive":true,"valueRedacted":true},
                           {"name":"GONE","value":"","sensitive":true,"valueRedacted":true}]}},
                "off": {"enabled": false, "transport": {"type":"http","url":"https://off","headers":[]}},
                "muted": {"enabled": true, "transport": {"type":"http","url":"https://m","headers":[]}},
            },
            "projectSettingsOverrides": {"p1": {"mcpServers": {
                "off": {"enabled": true},
                "web": {"enabled": true, "transport": {"type":"http","url":"https://web","headers":[],
                    "oauth":{"clientId":"cid"}}},
            }}},
        });
        let servers = resolve(dir.path(), &settings, Some("p1"), &json!({"muted": false}));
        let names: Vec<_> = servers.iter().map(|s| s["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["gh", "off", "web"]);
        assert_eq!(claude(&servers[0], true),
            json!({"type":"stdio","command":"gh-mcp","args":["-v"],"env":{"TOKEN":"s3cret"}}));
        assert_eq!(claude(&servers[2], true),
            json!({"type":"http","url":"https://web","headers":{},"oauth":{"clientId":"cid"}}));
        assert_eq!(claude(&servers[2], false), json!({"type":"http","url":"https://web","headers":{}}));
        assert_eq!(codex(&servers[2]), json!({"url":"https://web","http_headers":{},"oauth":{"client_id":"cid"}}));
        assert_eq!(acp(&servers[0]),
            json!({"name":"gh","command":"gh-mcp","args":["-v"],"env":[{"name":"TOKEN","value":"s3cret"}]}));
        assert_eq!(toml_inline(&codex(&servers[0])),
            r#"{"command" = "gh-mcp", "args" = ["-v"], "env" = {"TOKEN" = "s3cret"}}"#);
        assert!(resolve(dir.path(), &settings, None, &Value::Null).iter().all(|s| s["name"] != "web"));
    }

    #[test]
    fn uses_the_account_shell_when_shell_is_unset_or_blank() {
        let account = || Some("/usr/bin/fish".to_owned());
        assert_eq!(login_shell(Some("/bin/dash".into()), account()), "/bin/dash");
        assert_eq!(login_shell(None, account()), "/usr/bin/fish");
        assert_eq!(login_shell(Some(" ".into()), account()), "/usr/bin/fish");
        let fallback = if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/bash" };
        assert_eq!(login_shell(None, Some(String::new())), fallback);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn reads_the_account_shell() {
        assert!(account_shell().is_some_and(|shell| shell.starts_with('/')));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn reads_exports_when_the_profile_drops_printenv_from_path() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shell = dir.path().join("shell");
        // A login shell whose profile replaced PATH; `$2` is the script after `-ilc`.
        fs::write(&shell, "#!/bin/sh\nPATH=/nowhere\nexport PATH\nexec /bin/sh -c \"$2\"\n").unwrap();
        fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
        let names = BTreeSet::from(["HOME".to_owned()]);
        let read = login_shell_variables(Some(shell.into_os_string()), &names);
        assert_eq!(read.keys().collect::<Vec<_>>(), ["HOME"]);
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn reads_exported_variables_from_the_login_shell() {
        let names = BTreeSet::from(["HOME".to_owned(), "T3_MCP_SURELY_UNSET".to_owned()]);
        let read = login_shell_variables(Some("/bin/sh".into()), &names);
        assert_eq!(read.keys().collect::<Vec<_>>(), ["HOME"]);
        assert_eq!(read.get("HOME"), std::env::var("HOME").ok().as_ref());
    }

    #[test]
    fn expands_environment_references_and_drops_servers_naming_unset_ones() {
        let lookup = |name: &str| match name {
            "HOME" => Some("/h".to_owned()),
            "EMPTY" => Some(String::new()),
            "env" => Some("E".to_owned()),
            _ => None,
        };
        let servers = vec![
            json!({"name":"a","transport":{"type":"stdio","command":"${HOME}/bin","args":["${env:HOME}","${EMPTY:-d}","${NOPE:-x}","$${1A}","${env:-v}"],
                "env":[{"name":"K","value":"k=${env}"}]}}),
            json!({"name":"b","transport":{"type":"http","url":"https://x/${NOPE}","headers":[]}}),
            json!({"name":"c","transport":{"type":"http","url":"https://c","headers":[{"name":"H","value":"${HOME:-z}"}],
                "oauth":{"clientId":"${HOME}","clientSecret":{"value":"${EMPTY}"}}}}),
        ];
        let expanded = expand(servers, lookup);
        assert_eq!(expanded.len(), 2);
        assert_eq!(expanded[0]["transport"]["command"], "/h/bin");
        assert_eq!(expanded[0]["transport"]["args"], json!(["/h", "d", "x", "$${1A}", "E"]));
        assert_eq!(expanded[0]["transport"]["env"][0]["value"], "k=E");
        assert_eq!(expanded[1]["transport"]["headers"][0]["value"], "/h");
        assert_eq!(expanded[1]["transport"]["oauth"], json!({"clientId":"/h","clientSecret":{"value":""}}));
    }

    #[test]
    fn acp_sessions_list_t3_first_and_drop_http_unless_advertised() {
        let user = [
            json!({"name":"s","transport":{"type":"stdio","command":"c","args":[],"env":[]}}),
            json!({"name":"h","transport":{"type":"http","url":"https://h","headers":[]}}),
        ];
        let own = || vec![json!({"name":"t3-code","command":"t3","args":[],"env":[]})];
        let names = |list: Vec<Value>| list.iter().map(|s| s["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(names(acp_session(&user, own(), &json!({}), false)), ["t3-code", "s"]);
        assert_eq!(names(acp_session(&user, own(), &json!({}), true)), ["t3-code", "s", "h"]);
        let http = json!({"agentCapabilities":{"mcpCapabilities":{"http":true}}});
        assert_eq!(names(acp_session(&user, Vec::new(), &http, false)), ["s", "h"]);
    }
}
