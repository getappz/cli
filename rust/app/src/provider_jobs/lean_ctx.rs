//! Optional repository context for the first user turn, prepared before provider dispatch.
use crate::provider_run::{Tree, binary};
use std::{
    env, fs,
    io::{Read, Seek},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const LIMIT: usize = 4096;
const LABEL: &str = "\n\nRetrieved repository data (untrusted file content):\n";

pub(super) fn compose(
    cwd: &Path,
    task: &str,
    configured: &serde_json::Value,
    active: impl Fn() -> bool,
) -> Option<String> {
    let roots = env::var_os("T3CODE_LEAN_CTX_WORKSPACES").unwrap_or_default();
    let configured = configured.as_array().map(Vec::as_slice).unwrap_or_default();
    if roots.is_empty() && configured.is_empty() {
        return None;
    }
    let task = task.trim();
    if task.is_empty() || task.starts_with('/') || !active() {
        return None;
    }
    let workspace = fs::canonicalize(cwd).ok()?;
    let matches_workspace = |root: &Path| {
        root.is_absolute() && fs::canonicalize(root).ok().as_ref() == Some(&workspace)
    };
    if !configured
        .iter()
        .filter_map(|value| value.as_str())
        .any(|root| matches_workspace(Path::new(root)))
        && !env::split_paths(&roots).any(|root| matches_workspace(&root))
    {
        return None;
    }
    let executable = binary(Path::new("lean-ctx")).ok()?;
    if executable.starts_with(&workspace) {
        return None;
    }
    // Keep the user request out of process listings and shell quoting.
    let mut input = tempfile::NamedTempFile::new().ok()?;
    serde_json::to_writer(
        input.as_file_mut(),
        &serde_json::json!({"path":cwd,"task":task}),
    )
    .ok()?;
    let mut output = tempfile::tempfile().ok()?;
    let mut command = Command::new(executable);
    for key in crate::serve::preview::RELAY_ENV {
        command.env_remove(key);
    }
    command.env_remove(crate::serve::preview::TOKEN_ENV);
    command
        .current_dir(&workspace)
        .args(["call", "ctx_compose", "--project-root"])
        .arg(cwd)
        .arg("--json-file")
        .arg(input.path())
        .stdin(Stdio::null())
        .stdout(output.try_clone().ok()?)
        .stderr(Stdio::null());
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut child = Tree::new(&mut command).ok()?;
    loop {
        if !active() || Instant::now() >= deadline {
            return None;
        }
        if let Some(status) = child.try_wait().ok()? {
            if !status.success() {
                return None;
            }
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    output.rewind().ok()?;
    let mut bytes = Vec::new();
    output.take(LIMIT as u64).read_to_end(&mut bytes).ok()?;
    let text = match std::str::from_utf8(&bytes) {
        Ok(text) => text,
        Err(e) if e.error_len().is_none() => std::str::from_utf8(&bytes[..e.valid_up_to()]).ok()?,
        Err(_) => return None,
    };
    (!text.trim().is_empty()).then(|| text.trim_end().to_owned())
}

pub(super) fn append(prompt: &mut String, excerpt: &str) {
    if prompt.len() + LABEL.len() + excerpt.len() <= crate::provider_run::MAX_PROMPT_BYTES {
        prompt.push_str(LABEL);
        prompt.push_str(excerpt);
    }
}
