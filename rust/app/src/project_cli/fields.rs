//! Input checks for `projects.mutate`, following `ProjectCreatePayload`, `ProjectUpdatePayload`
//! and the rules `ProjectService` applies to them.

use super::{Result, expand, normalized, validation::trim};
use crate::model_selection::normalize_default;
use crate::project_scripts::ProjectDefaults;
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};
use unicode_segmentation::UnicodeSegmentation;

const ICON_COLORS: [&str; 18] = [
    "gray", "red", "orange", "amber", "yellow", "lime", "green", "emerald", "teal", "cyan", "sky",
    "blue", "indigo", "violet", "purple", "fuchsia", "pink", "rose",
];
const MAX_SCRIPT_ID_LENGTH: usize = 24;

fn text(value: &Value, max: usize) -> Option<String> {
    let text = trim(value.as_str()?);
    (!text.is_empty() && text.encode_utf16().count() <= max).then(|| text.to_owned())
}

/// One request field as it is stored. Folders are checked against the project and not here.
pub(super) fn parse(key: &str, value: &Value) -> Result<Value> {
    let nullable = |parsed: Option<Value>| {
        if value.is_null() {
            Some(Value::Null)
        } else {
            parsed
        }
    };
    let parsed = match key {
        "title" => text(value, usize::MAX).map(Value::from),
        "autoPull" | "pinned" | "archived" | "force" | "createWorkspaceRootIfMissing" => {
            value.is_boolean().then(|| value.clone())
        }
        "defaultModelSelection" => normalize_default(value),
        "defaultThreadEnvMode" => {
            nullable(matches!(value.as_str(), Some("local" | "worktree")).then(|| value.clone()))
        }
        "faviconPath" => nullable(favicon(value)),
        "projectIcon" => nullable(icon(value)),
        "scripts" => scripts(value),
        _ => None,
    };
    parsed.ok_or_else(|| format!("Invalid project {key}.").into())
}

fn favicon(value: &Value) -> Option<Value> {
    let path = text(value, 1024)?;
    let (_, extension) = path.rsplit_once('.')?;
    [
        "avif", "gif", "icns", "ico", "jpg", "jpeg", "png", "svg", "webp",
    ]
    .iter()
    .any(|known| extension.eq_ignore_ascii_case(known))
    .then(|| path.clone().into())
}

fn icon(value: &Value) -> Option<Value> {
    let color = || {
        value["color"]
            .as_str()
            .filter(|color| ICON_COLORS.contains(color))
    };
    match value["kind"].as_str()? {
        "lucide" => {
            let name = text(&value["name"], 64)?;
            name.split('-')
                .all(|word| {
                    !word.is_empty()
                        && word
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
                .then_some(())?;
            Some(json!({"kind":"lucide","name":name,"color":color()?}))
        }
        "emoji" => Some(json!({"kind":"emoji","emoji":text(&value["emoji"], 32)?})),
        "monogram" => {
            let letters = text(&value["text"], 32)?;
            regex::Regex::new(r"^[\p{L}\p{N}][\p{L}\p{N}\p{M}\x{200c}\x{200d}]*$")
                .ok()?
                .is_match(&letters)
                .then_some(())?;
            Some(json!({"kind":"monogram","text":letters,"color":color()?}))
        }
        _ => None,
    }
}

fn scripts(value: &Value) -> Option<Value> {
    let mut value = value.clone();
    for script in value.as_array_mut()? {
        for key in ["id", "name", "command", "previewUrl"] {
            if let Some(field) = script.get_mut(key) {
                *field = trim(field.as_str()?).into();
            }
        }
    }
    crate::project_scripts::scripts(&value)
}

/// Rules that need the stored project, applied to an update only, as in Node.
pub(super) fn check_update(fields: &Map<String, Value>, project: &Value) -> Result<()> {
    if let Some(icon) = fields.get("projectIcon")
        && icon["kind"] == "monogram"
        && icon["text"]
            .as_str()
            .is_some_and(|letters| letters.graphemes(true).count() > 2)
    {
        return Err("Project monograms must contain at most two characters.".into());
    }
    let existing = project["scripts"].as_array();
    for script in fields
        .get("scripts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let id = script["id"].as_str().unwrap_or_default();
        let known = existing.is_some_and(|all| all.iter().any(|old| old["id"] == script["id"]));
        let valid = id.len() <= MAX_SCRIPT_ID_LENGTH
            && !id.starts_with('-')
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !known && !valid {
            return Err(format!(
                "Script IDs must be 1-{MAX_SCRIPT_ID_LENGTH} lowercase letters, digits or hyphens, starting with a letter or digit (got {} characters).",
                id.encode_utf16().count()
            )
            .into());
        }
    }
    Ok(())
}

/// The project defaults a mutation also saves to Settings.
pub(super) fn settings(fields: &Map<String, Value>) -> Option<ProjectDefaults> {
    let changes: Vec<_> = [
        ("scripts", "defaultProjectScripts"),
        ("defaultModelSelection", "defaultModelSelection"),
        ("defaultThreadEnvMode", "defaultThreadEnvMode"),
        ("autoPull", "defaultAutoPull"),
    ]
    .into_iter()
    .filter_map(|(field, setting)| {
        let value = fields.get(field)?;
        Some((setting, (!value.is_null()).then(|| value.clone())))
    })
    .collect();
    (!changes.is_empty()).then(|| ProjectDefaults::Set(changes))
}

/// The folder a project is added at or moved to.
pub(super) fn workspace_root(raw: &Value, create: bool) -> Result<PathBuf> {
    let raw = text(raw, usize::MAX).ok_or("Expected nonempty workspaceRoot.")?;
    if cfg!(windows) && is_wsl_share(&raw) {
        return Err(format!(
            "{raw} is inside WSL. Add it to the WSL backend instead of the Windows one."
        )
        .into());
    }
    let root = normalized(&expand(&raw))?;
    if create && !root.exists() {
        std::fs::create_dir_all(&root)?;
    }
    if !root.is_dir() {
        return Err(format!("Workspace root is not a directory: {}", root.display()).into());
    }
    if is_worktree_container(&root) {
        return Err(format!(
            "{} holds a repository's worktrees but is not a checkout itself. Add one of its worktrees as the project instead.",
            root.display()
        )
        .into());
    }
    Ok(root)
}

fn is_wsl_share(path: &str) -> bool {
    regex::Regex::new(r"(?i)^[\\/]{2}(?:[?.][\\/]UNC[\\/])?wsl(?:\.localhost|\$)[\\/]")
        .is_ok_and(|share| share.is_match(path))
}

/// A folder holding only a repository's metadata and worktrees. Anything that cannot be
/// established answers `false`.
fn is_worktree_container(root: &Path) -> bool {
    // A `.git` directory is an ordinary checkout, so only a gitfile costs any Git process.
    let Ok(gitfile) = std::fs::read_to_string(root.join(".git")) else {
        return false;
    };
    let Some(target) = gitfile
        .strip_prefix("gitdir: ")
        .map(|target| target.trim_end_matches(['\r', '\n']))
        .filter(|target| !target.is_empty())
    else {
        return false;
    };
    let (Ok(real_root), Ok(git_dir)) = (root.canonicalize(), root.join(target).canonicalize())
    else {
        return false;
    };
    if git_dir == real_root || !git_dir.starts_with(&real_root) {
        return false;
    }
    let git = |args: &[&str]| {
        crate::serve::git_vcs::git_cmd(root, args)
            .ok()
            .and_then(|(code, stdout, _)| (code == 0).then_some(stdout))
    };
    let Some(bare) = git(&["rev-parse", "--is-bare-repository"]) else {
        return false;
    };
    if bare.trim() != "true"
        && (git(&["rev-parse", "--quiet", "--verify", "HEAD^{commit}"]).is_none()
            || git_dir.join("index").exists())
    {
        return false;
    }
    let Some(worktrees) = git(&["worktree", "list", "--porcelain"]) else {
        return false;
    };
    // The first entry is the main worktree.
    worktrees
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .skip(1)
        .filter_map(|path| Path::new(path).canonicalize().ok())
        .any(|path| path != real_root && path.starts_with(&real_root))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_fields_as_the_node_contracts_do() {
        assert_eq!(parse("title", &json!("  A  ")).unwrap(), "A");
        assert_eq!(
            parse("defaultThreadEnvMode", &Value::Null).unwrap(),
            Value::Null
        );
        assert!(parse("defaultThreadEnvMode", &json!("remote")).is_err());
        assert_eq!(parse("faviconPath", &json!("a/B.PNG")).unwrap(), "a/B.PNG");
        assert!(parse("faviconPath", &json!("a/b.txt")).is_err());
        assert_eq!(
            parse(
                "projectIcon",
                &json!({"kind":"lucide","name":"folder-git-2","color":"sky","extra":1})
            )
            .unwrap(),
            json!({"kind":"lucide","name":"folder-git-2","color":"sky"})
        );
        assert!(
            parse(
                "projectIcon",
                &json!({"kind":"lucide","name":"A","color":"sky"})
            )
            .is_err()
        );
        let long = Map::from_iter([(
            "projectIcon".into(),
            json!({"kind":"monogram","text":"abc","color":"red"}),
        )]);
        assert!(check_update(&long, &json!({"scripts":[]})).is_err());
        let scripts = |id: &str| Map::from_iter([("scripts".into(), json!([{"id":id}]))]);
        assert!(check_update(&scripts("Bad"), &json!({"scripts":[]})).is_err());
        assert!(check_update(&scripts("Bad"), &json!({"scripts":[{"id":"Bad"}]})).is_ok());
        assert!(is_wsl_share(r"\\wsl.localhost\Ubuntu\home"));
        assert!(!is_wsl_share(r"C:\wsl\home"));
    }
}
