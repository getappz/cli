mod discovery;
pub(super) use discovery::{SourceControlDiscovery, capture, gitlab_auth_status, host_path};
pub(in crate::serve) use discovery::{
    bitbucket_authorization, host_settings, tanstack_source_enabled,
};

use super::{keybindings::parse_lenient_json, rpc_config::effective_saved_settings, usage};
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

fn file(path: &Path) -> Option<Value> {
    match fs::read_to_string(path) {
        Ok(text) => parse_lenient_json(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(json!({})),
        Err(_) => None,
    }
}

fn disabled(settings: &Value) -> Option<bool> {
    settings.as_object()?;
    if let Some(permissions) = settings.get("permissions") {
        permissions.as_object()?;
    }
    for value in [
        settings.get("disableAutoMode"),
        settings.pointer("/permissions/disableAutoMode"),
        settings.pointer("/permissions/disableBypassPermissionsMode"),
    ]
    .into_iter()
    .flatten()
    {
        if value != "disable" && value != false {
            return None;
        }
    }
    Some(
        settings["disableAutoMode"] == "disable"
            || settings["permissions"]["disableAutoMode"] == "disable",
    )
}

// Tokenize quoted CLI words without expanding environment variables or running a shell.
fn launch_settings(args: &str, cwd: &Path) -> Option<Value> {
    let mut chars = args.chars().peekable();
    let mut next_word = || {
        while chars.next_if(|c| c.is_whitespace()).is_some() {}
        chars.peek()?;
        let mut word = String::new();
        let mut quote = None;
        while let Some(c) = chars.next() {
            if quote == Some(c) {
                quote = None;
            } else if quote.is_none() && matches!(c, '"' | '\'') {
                quote = Some(c);
            } else if quote.is_none() && c.is_whitespace() {
                break;
            } else if c == '\\'
                && quote != Some('\'')
                && chars
                    .peek()
                    .is_some_and(|c| matches!(c, '"' | '\'' | '\\' | ' '))
            {
                word.push(chars.next()?);
            } else {
                word.push(c);
            }
        }
        Some(word)
    };
    let mut selected = None;
    while let Some(word) = next_word() {
        if word == "--" {
            break;
        }
        if word == "--settings" {
            selected = Some(next_word()?);
        } else if let Some(value) = word.strip_prefix("--settings=") {
            selected = Some(value.to_owned());
        }
    }
    let Some(value) = selected else {
        return Some(json!({}));
    };
    let value = value.trim();
    if value.starts_with('{') {
        parse_lenient_json(value)
    } else {
        parse_lenient_json(&fs::read_to_string(cwd.join(usage::expand_home(value))).ok()?)
    }
}

fn scan_directory(dir: &Path, settings: &Value, cwd: &Path) -> PathBuf {
    let default = dir.parent().unwrap_or(dir).join("worktrees");
    if cwd.exists()
        || !cwd.is_absolute()
        || cwd
            .components()
            .any(|c| c == std::path::Component::ParentDir)
    {
        return cwd.into();
    }
    let managed = std::iter::once(default)
        .chain(
            std::iter::once(&settings["worktreesDirectory"])
                .chain(
                    settings["previousWorktreesDirectories"]
                        .as_array()
                        .into_iter()
                        .flatten(),
                )
                .filter_map(Value::as_str)
                .map(usage::expand_home),
        )
        .any(|root| {
            root.is_absolute()
                && root.parent().is_some()
                && cwd.parent().and_then(Path::parent) == Some(root.as_path())
        });
    if managed {
        let query = "SELECT p.workspace_root FROM orchestration_v2_projection_threads t JOIN projection_projects p ON p.project_id=t.project_id
            WHERE json_extract(t.payload_json,'$.worktreePath')=?1 AND json_extract(t.payload_json,'$.branch') IS NOT NULL
            AND t.deleted_at IS NULL AND p.deleted_at IS NULL ORDER BY t.archived_at IS NOT NULL LIMIT 1";
        if let Ok(root) = rusqlite::Connection::open_with_flags(
            dir.join("statev2.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .and_then(|db| {
            db.query_row(query, [cwd.to_string_lossy().as_ref()], |row| {
                row.get::<_, String>(0)
            })
        }) {
            return root.into();
        }
    }
    cwd.into()
}

fn mode_limit(dir: &Path, settings: &Value, id: &str, cwd: &Path) -> Option<&'static str> {
    let instance = &settings["providerInstances"][id];
    if instance["driver"].as_str().unwrap_or(id) != "claudeAgent" {
        return None;
    }
    let config = instance
        .get("config")
        .unwrap_or(&settings["providers"]["claudeAgent"]);
    let home = config["homePath"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(usage::expand_home)
        .or_else(|| {
            usage::instance_environment(instance, "CLAUDE_CONFIG_DIR")
                .filter(|s| !s.trim().is_empty())
                .map(|s| usage::expand_home(&s))
        })
        .unwrap_or_else(|| usage::host_path().join(".claude"));
    let cwd = scan_directory(dir, settings, cwd);
    let remote = disabled(&file(&home.join("remote-settings.json"))?)?;
    let user = disabled(&file(&home.join("settings.json"))?)?;
    let launch = disabled(&launch_settings(
        config["launchArgs"].as_str().unwrap_or(""),
        &cwd,
    )?)?;
    let mut managed = remote;
    for root in managed_roots() {
        managed |= disabled(&file(&root.join("managed-settings.json"))?)?;
        if let Ok(entries) = fs::read_dir(root.join("managed-settings.d")) {
            for entry in entries.flatten().filter(|e| {
                e.path().extension().is_some_and(|x| x == "json")
                    && !e.file_name().to_string_lossy().starts_with('.')
            }) {
                managed |= disabled(&file(&entry.path())?)?;
            }
        }
    }
    let project = ["settings.json", "settings.local.json"]
        .into_iter()
        .try_fold(false, |any, name| {
            Some(any | disabled(&file(&cwd.join(".claude").join(name))?)?)
        })?;
    if managed {
        Some("managed-settings")
    } else if user || launch {
        Some("user-settings")
    } else if project {
        Some("project-settings")
    } else {
        None
    }
}

fn managed_roots() -> Vec<PathBuf> {
    if cfg!(windows) {
        ["ProgramData", "ProgramFiles"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(|p| PathBuf::from(p).join("ClaudeCode"))
            .collect()
    } else if cfg!(target_os = "macos") {
        vec!["/Library/Application Support/ClaudeCode".into()]
    } else {
        vec!["/etc/claude-code".into()]
    }
}

pub(super) fn runtime_mode_limits(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let id = payload["instanceId"]
        .as_str()
        .map(str::trim)
        .filter(|id| crate::provider_jobs::valid_instance_id(id))
        .ok_or(Value::Null)?;
    let cwd = payload["cwd"]
        .as_str()
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .ok_or(Value::Null)?;
    let limit = mode_limit(dir, &effective_saved_settings(dir), id, Path::new(cwd));
    Ok(
        json!({"limits":limit.map(|reason| json!({"mode":"auto","reason":reason})).into_iter().collect::<Vec<_>>() }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_limit_queries_before_reading_settings() {
        let dir = tempfile::tempdir().unwrap();
        for payload in [
            Value::Null,
            json!({}),
            json!({"instanceId":"codex","cwd":true}),
            json!({"instanceId":"codex","cwd":"   "}),
            json!({"instanceId":"7bad","cwd":"."}),
            json!({"instanceId":"a".repeat(65),"cwd":"."}),
        ] {
            assert_eq!(runtime_mode_limits(dir.path(), &payload), Err(Value::Null));
        }
        assert_eq!(
            runtime_mode_limits(dir.path(), &json!({"instanceId":" codex ","cwd":" . "})),
            Ok(json!({"limits":[]}))
        );
    }
    #[test]
    fn reports_broadest_claude_limit_and_handles_malformed_settings() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        fs::create_dir_all(cwd.join(".claude")).unwrap();
        let home = dir.path().join("home");
        fs::create_dir(&home).unwrap();
        let mut settings = json!({"providerInstances":{"named":{"driver":"claudeAgent","config":{"homePath":home}}}});
        fs::write(
            cwd.join(".claude/settings.local.json"),
            r#"{"permissions":{"disableAutoMode":"disable"}}"#,
        )
        .unwrap();
        assert_eq!(
            mode_limit(dir.path(), &settings, "named", &cwd),
            Some("project-settings")
        );
        settings["providerInstances"]["named"]["config"]["launchArgs"] =
            json!(r#"--settings '{"disableAutoMode":"disable"}'"#);
        assert_eq!(
            mode_limit(dir.path(), &settings, "named", &cwd),
            Some("user-settings")
        );
        fs::write(
            home.join("remote-settings.json"),
            r#"{"disableAutoMode":"disable"}"#,
        )
        .unwrap();
        assert_eq!(
            mode_limit(dir.path(), &settings, "named", &cwd),
            Some("managed-settings")
        );
        fs::write(home.join("remote-settings.json"), "invalid").unwrap();
        assert_eq!(mode_limit(dir.path(), &settings, "named", &cwd), None);
        assert_eq!(mode_limit(dir.path(), &settings, "codex", &cwd), None);
    }
}
