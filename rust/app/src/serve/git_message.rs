//! Commit messages the server writes when the client sends none.

use super::git_vcs::{git_cmd, git_error};
use serde_json::{Value, json};
use std::{fs, path::Path};

const SUMMARY_MAX: usize = 6_000;
const PATCH_MAX: usize = 40_000;
const INSTRUCTIONS_MAX: usize = 20_000;
const INSTRUCTION_FILE_MAX: u64 = 20_000;
const SUBJECT_MAX: usize = 72;

const CONVENTIONAL: &str = "Use Conventional Commits when generating commit subjects. Prefer the \
narrowest accurate type and include a scope only when it is obvious from the diff. Start the \
description after the colon with a lowercase word, never a proper noun or acronym, because \
commitlint rejects a capitalized description.";
const REPO_CONVENTIONS: &str =
    "Follow the repository's established commit message style when examples are available.";

/// What is staged, as the prompt describes it.
pub(super) struct Staged {
    pub(super) summary: String,
    pub(super) patch: String,
}

pub(super) struct Message {
    pub(super) subject: String,
    pub(super) body: String,
    /// The branch the writer suggests, when asked for one.
    pub(super) branch: Option<String>,
}

/// Asks the project's source control writer to describe `staged`.
pub(super) fn generate(
    state: &Path,
    project: Option<&str>,
    dir: &Path,
    branch: Option<&str>,
    staged: &Staged,
    include_branch: bool,
) -> Result<Message, Value> {
    let cwd = dir.to_string_lossy();
    let refused = |detail: String| json!({"_tag":"TextGenerationError","operation":"generateCommitMessage","detail":detail});
    let settings = crate::provider_jobs::settings(state).map_err(|e| {
        git_error(
            "GitManager.runStackedAction",
            "git",
            &cwd,
            &e.to_string(),
            None,
        )
    })?;
    let mut style = &settings["sourceControlWritingStyle"];
    if let Some(project) = project {
        let overridden =
            &settings["projectSettingsOverrides"][project]["sourceControlWritingStyle"];
        if overridden.is_object() {
            style = overridden;
        }
    }
    let mut keys = vec!["subject", "body"];
    if include_branch {
        keys.push("branch");
    }
    let properties: serde_json::Map<String, Value> = keys
        .iter()
        .map(|key| ((*key).into(), json!({"type":"string"})))
        .collect();
    let schema = json!({"type":"object","properties":properties,"required":keys,"additionalProperties":false});
    let mut lines = vec![
        "You write concise git commit messages.".to_owned(),
        format!("Return a JSON object with keys: {}.", keys.join(", ")),
        "Rules:".into(),
        "- subject must be imperative, <= 72 chars, and no trailing period".into(),
        "- body can be empty string or short bullet points".into(),
    ];
    if include_branch {
        lines.push("- branch must be a short semantic git branch fragment for this change".into());
    }
    lines.push("- capture the primary user-visible or developer-visible change".into());
    let conventional = style["mode"] == "conventional_commits";
    let instructions = instructions(dir, style);
    if !instructions.trim().is_empty() {
        lines.push(String::new());
        lines.push("Additional instructions:".into());
        lines.push(limit(instructions.trim(), INSTRUCTIONS_MAX));
    }
    lines.extend([
        String::new(),
        format!("Branch: {}", branch.unwrap_or("(detached)")),
        String::new(),
        "Staged files:".into(),
        limit(&staged.summary, SUMMARY_MAX),
        String::new(),
        "Staged patch:".into(),
        limit(&staged.patch, PATCH_MAX),
    ]);
    let generated = crate::provider_jobs::write_source_control_text(
        state,
        project.unwrap_or(""),
        dir,
        &lines.join("\n"),
        &schema.to_string(),
    )
    .map_err(|e| refused(e.to_string()))?;
    let (Some(subject), Some(body)) = (generated["subject"].as_str(), generated["body"].as_str())
    else {
        return Err(refused("The provider returned no commit message.".into()));
    };
    Ok(Message {
        subject: subject_line(subject, conventional),
        body: body.trim().to_owned(),
        branch: generated["branch"].as_str().map(str::to_owned),
    })
}

/// The writing style's commit instructions.
fn instructions(dir: &Path, style: &Value) -> String {
    match style["mode"].as_str() {
        Some("conventional_commits") => CONVENTIONAL.into(),
        Some("custom") => style["customInstructions"].as_str().unwrap_or("").into(),
        _ => {
            let mut examples = Vec::new();
            let log = [
                "log",
                "-n",
                "20",
                "--no-merges",
                "--no-show-signature",
                "--pretty=format:%s",
            ];
            if let Ok((0, out, _)) = git_cmd(dir, &log) {
                let subjects: Vec<&str> = out
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .collect();
                if !subjects.is_empty() {
                    examples.push(format!(
                        "Recent commit subjects from this repository:\n{}",
                        subjects.join("\n")
                    ));
                }
            }
            let agents = instruction_file(dir, "AGENTS.md");
            if !agents.is_empty() {
                examples.push(format!("Local AGENTS.md:\n{agents}"));
            }
            let claude = instruction_file(dir, "CLAUDE.md");
            // CLAUDE.md is often a link to or copy of AGENTS.md.
            if !claude.is_empty() && claude != agents {
                examples.push(format!("Local CLAUDE.md:\n{claude}"));
            }
            if examples.is_empty() {
                REPO_CONVENTIONS.into()
            } else {
                format!("{REPO_CONVENTIONS}\n\n{}", examples.join("\n\n"))
            }
        }
    }
}

/// A small file that really is inside the checkout, or nothing.
fn instruction_file(dir: &Path, name: &str) -> String {
    let inside = || -> Option<String> {
        let root = fs::canonicalize(dir).ok()?;
        let path = fs::canonicalize(root.join(name)).ok()?;
        let file = fs::metadata(&path).ok()?;
        (path.starts_with(&root) && file.is_file() && file.len() <= INSTRUCTION_FILE_MAX)
            .then(|| fs::read_to_string(&path).ok())?
            .map(|text| text.trim().to_owned())
    };
    inside().unwrap_or_default()
}

fn limit(value: &str, max: usize) -> String {
    match value.char_indices().nth(max) {
        None => value.to_owned(),
        Some((end, _)) => format!("{}\n\n[truncated]", &value[..end]),
    }
}

/// Node's subject clean-up: one line, no trailing period, at most 72 characters.
fn subject_line(raw: &str, conventional: bool) -> String {
    let line = raw.trim().lines().next().unwrap_or("").trim();
    let mut subject = line.trim_end_matches('.').trim().to_owned();
    if conventional {
        lowercase_description(&mut subject);
    }
    let cut: String = subject.chars().take(SUBJECT_MAX).collect();
    match cut.trim_end() {
        "" => "Update project files".into(),
        cut => cut.into(),
    }
}

/// `feat: Add` becomes `feat: add`; acronyms and names like GitHub are left alone.
fn lowercase_description(subject: &mut String) {
    let Some((kind, description)) = subject.split_once(": ") else {
        return;
    };
    let kind = kind.strip_suffix('!').unwrap_or(kind);
    let (kind, scope) = kind.split_once('(').unwrap_or((kind, "x)"));
    let is_type = !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_lowercase())
        && scope.ends_with(')')
        && scope.matches(')').count() == 1;
    let word: String = description
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect();
    let mut letters = word.chars();
    if is_type
        && letters.next().is_some_and(|c| c.is_ascii_uppercase())
        && letters.all(|c| c.is_ascii_lowercase())
    {
        let at = subject.len() - description.len();
        subject[at..at + 1].make_ascii_lowercase();
    }
}

#[cfg(test)]
mod tests {
    use super::subject_line;

    #[test]
    fn subjects_are_cleaned_as_node_cleans_them() {
        assert_eq!(subject_line(" Add it.. \nmore", false), "Add it");
        assert_eq!(
            subject_line("feat(web)!: Add it", true),
            "feat(web)!: add it"
        );
        assert_eq!(subject_line("fix: GitHub links", true), "fix: GitHub links");
        assert_eq!(subject_line("Note: Add it", true), "Note: Add it");
        assert_eq!(subject_line("...", false), "Update project files");
    }
}
