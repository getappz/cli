//! Node's `resolveWorktreeCleanup`, the eligibility rules and the scratch folder holds.
//! Nothing here deletes anything.

use crate::provider_jobs::{managed::set_path, settlement::script::saved_settings};
use rusqlite::Connection;
use serde_json::Value;
use std::{fs, path::Path};

const DAY_MS: i64 = 86_400_000;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The saved settings with the managed policy's cleanup keys, as Node reads them.
pub(super) fn settings(state: &Path) -> Result<Value> {
    let mut settings = saved_settings(state)?;
    let Some((_, policy)) = crate::policy_cli::installed_policy()? else {
        return Ok(settings);
    };
    let Some(entries) = policy["settings"].as_object() else {
        return Ok(settings);
    };
    for locked in [false, true] {
        for (key, entry) in entries {
            let path: Vec<_> = key.split('.').collect();
            if entry["locked"] != locked
                || !matches!(
                    path[0],
                    "storageCleanup"
                        | "worktreeCleanup"
                        | "autoResumeLimitedThreads"
                        | "snoozeLimitedThreads"
                        | "worktreesDirectory"
                        | "previousWorktreesDirectories"
                )
            {
                continue;
            }
            set_path(&mut settings, &path, &entry["value"], locked);
            if locked
                && path[0] == "worktreeCleanup"
                && let Some(projects) = settings
                    .get_mut("projectSettingsOverrides")
                    .and_then(Value::as_object_mut)
            {
                for project in projects
                    .values_mut()
                    .filter(|project| project.get(path[0]).is_some())
                {
                    set_path(project, &path, &entry["value"], true);
                }
            }
        }
    }
    Ok(settings)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Rules {
    pub(super) keep_when: &'static str,
    pub(super) after_days: Option<i64>,
    pub(super) settled_after_days: Option<i64>,
    pub(super) on_merge: bool,
    pub(super) on_delete: bool,
    pub(super) unchanged: bool,
}

impl Rules {
    pub(super) fn enabled(&self) -> bool {
        self.after_days.is_some()
            || self.settled_after_days.is_some()
            || self.on_merge
            || self.on_delete
            || self.unchanged
    }

    fn read(value: &Value) -> Self {
        // A value Node would not decode never makes anything removable.
        let days = |key: &str, min: i64| {
            value[key]
                .as_i64()
                .filter(|days| (min..=3650).contains(days))
        };
        Self {
            keep_when: match value["worktreeKeepWhen"].as_str() {
                None | Some("uncommitted-changes") => "uncommitted-changes",
                Some("tracked-changes") => "tracked-changes",
                Some(_) => "any-local-files",
            },
            after_days: days("worktreeAfterDays", 1),
            settled_after_days: days("worktreeSettledAfterDays", 0),
            on_merge: value["worktreeOnMerge"] == true,
            on_delete: value["worktreeOnDelete"] == true,
            unchanged: value["worktreeUnchanged"] == true,
        }
    }
}

pub(super) fn resolve(settings: &Value, project: Option<&str>) -> Rules {
    let policy = project
        .and_then(|id| settings["projectSettingsOverrides"][id].get("worktreeCleanup"))
        .unwrap_or(&settings["worktreeCleanup"]);
    let defaults = Rules::read(&settings["storageCleanup"]);
    match policy["mode"].as_str() {
        Some("custom") => Rules::read(&policy["rules"]),
        Some("off") => Rules {
            keep_when: defaults.keep_when,
            ..Rules::read(&Value::Null)
        },
        _ => defaults,
    }
}

/// Whether any project or the environment has a worktree rule.
pub(super) fn any_enabled(settings: &Value) -> bool {
    resolve(settings, None).enabled()
        || settings["projectSettingsOverrides"]
            .as_object()
            .is_some_and(|projects| {
                projects
                    .keys()
                    .any(|id| resolve(settings, Some(id)).enabled())
            })
}

/// What age, settling and deletion say before Git is read.
pub(super) struct Due {
    /// Why the worktree is already removable.
    pub(super) removal: Option<String>,
    pub(super) not_due: String,
    pub(super) unchanged_applies: bool,
}

pub(super) struct Facts {
    pub(super) deleted: bool,
    pub(super) archived: bool,
    pub(super) activity_ms: i64,
    /// When the ancestor that settles the thread did; `None` when nothing settles it.
    pub(super) settled_at_ms: Option<i64>,
}

pub(super) fn due(rules: &Rules, facts: &Facts, now_ms: i64) -> Due {
    let idle = now_ms - facts.activity_ms;
    let idle_days = idle.div_euclid(DAY_MS);
    let old = !facts.deleted && rules.after_days.is_some_and(|days| idle > days * DAY_MS);
    let settled_for = facts
        .settled_at_ms
        .map(|at| now_ms - at.max(facts.activity_ms));
    let settled_days = settled_for.map_or(0, |ms| ms.div_euclid(DAY_MS));
    let settled = matches!(
        (settled_for, rules.settled_after_days),
        (Some(ms), Some(days)) if ms >= days * DAY_MS
    );
    // A worktree is unchanged before its first commit, so only finished threads qualify.
    let unchanged_applies = rules.unchanged && (settled_for.is_some() || facts.archived);
    let removal = if facts.deleted {
        Some("thread was deleted".into())
    } else if old {
        Some(format!("inactive for {idle_days} days"))
    } else {
        settled.then(|| format!("settled for {settled_days} days"))
    };
    let not_due = match (rules.after_days, rules.settled_after_days) {
        (Some(days), _) if !facts.deleted => format!("inactive for {idle_days} of {days} days"),
        (_, Some(_)) if settled_for.is_none() => "not settled".into(),
        (_, Some(days)) => format!("settled for {settled_days} of {days} days"),
        _ if rules.on_merge => "not merged".into(),
        _ if unchanged_applies => "has commits beyond the default branch".into(),
        _ if rules.unchanged => "not settled".into(),
        _ => "no rules apply".into(),
    };
    Due {
        removal,
        not_due,
        unchanged_applies,
    }
}

/// Squash and rebase merges require the merged pull request to name this exact head commit.
pub(super) fn pull_request_merged(
    pull_request: &Value,
    branch: &str,
    default_branch: &str,
    head: &str,
    integrated: bool,
) -> bool {
    pull_request["state"] == "merged"
        && (integrated
            || (pull_request["headRef"] == branch
                && pull_request["baseRef"] == default_branch
                && pull_request["headSha"] == head))
}

/// Why a scratch folder must stay. Nothing can bring its files back, so these hold whatever
/// the retention says.
pub(super) fn scratch_keep_reason(
    db: &Connection,
    folder: &Path,
    threads: &[&str],
    keep_when: &str,
) -> Result<Option<String>> {
    let (Some(parent), Some(name)) = (folder.parent(), folder.file_name()) else {
        return Ok(Some("folder is a symbolic link".into()));
    };
    if fs::canonicalize(folder)? != fs::canonicalize(parent)?.join(name) {
        return Ok(Some("folder is a symbolic link".into()));
    }
    // Every file here is untracked, and only "tracked-changes" lets cleanup delete those.
    if keep_when != "tracked-changes" {
        for entry in fs::read_dir(folder)? {
            let file = entry?.file_name();
            if file != "node_modules" {
                return Ok(Some(format!(
                    "has local files ({})",
                    file.to_string_lossy()
                )));
            }
        }
    }
    // Each run of a scheduled task works on what its earlier runs left in the folder.
    let mut scheduled = db.prepare(
        "SELECT thread_id FROM scheduled_tasks WHERE enabled = 1 AND thread_id IS NOT NULL",
    )?;
    let mut rows = scheduled.query([])?;
    while let Some(row) = rows.next()? {
        if threads.contains(&row.get::<_, String>(0)?.as_str()) {
            return Ok(Some("thread has a scheduled task".into()));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_project_policy_replaces_or_turns_off_the_environment_rules() {
        let settings = json!({
            "storageCleanup": {"worktreeAfterDays": 7, "worktreeKeepWhen": "tracked-changes"},
            "projectSettingsOverrides": {
                "off": {"worktreeCleanup": {"mode": "off"}},
                "own": {"worktreeCleanup": {"mode": "custom", "rules": {
                    "worktreeAfterDays": 0, "worktreeOnDelete": true, "worktreeKeepWhen": "?"}}},
                "inherit": {"worktreeCleanup": null},
            },
        });
        let environment = resolve(&settings, None);
        assert_eq!(environment.after_days, Some(7));
        assert_eq!(resolve(&settings, Some("inherit")), environment);
        assert_eq!(resolve(&settings, Some("absent")), environment);
        let off = resolve(&settings, Some("off"));
        assert!(!off.enabled());
        assert_eq!(off.keep_when, "tracked-changes");
        let own = resolve(&settings, Some("own"));
        // Zero days would remove at once, so it is not a rule.
        assert_eq!((own.after_days, own.on_delete), (None, true));
        assert_eq!(own.keep_when, "any-local-files");
        assert!(any_enabled(&settings));
        assert!(!any_enabled(&json!({})));
    }

    #[test]
    fn age_settling_and_deletion_decide_what_is_due() {
        let now = 100 * DAY_MS;
        let rules = |value: Value| Rules::read(&value);
        let facts = |activity: i64, settled: Option<i64>| Facts {
            deleted: false,
            archived: false,
            activity_ms: activity * DAY_MS,
            settled_at_ms: settled.map(|day| day * DAY_MS),
        };
        let after = rules(json!({"worktreeAfterDays": 10}));
        assert_eq!(due(&after, &facts(90, None), now).removal, None);
        assert_eq!(
            due(&after, &facts(90, None), now).not_due,
            "inactive for 10 of 10 days"
        );
        assert_eq!(
            due(&after, &facts(89, None), now).removal.as_deref(),
            Some("inactive for 11 days")
        );
        let settled = rules(json!({"worktreeSettledAfterDays": 5}));
        assert_eq!(due(&settled, &facts(1, None), now).not_due, "not settled");
        // Activity after settling restarts the count.
        assert_eq!(
            due(&settled, &facts(97, Some(1)), now).not_due,
            "settled for 3 of 5 days"
        );
        assert_eq!(
            due(&settled, &facts(1, Some(95)), now).removal.as_deref(),
            Some("settled for 5 days")
        );
        let unchanged = rules(json!({"worktreeUnchanged": true}));
        assert!(!due(&unchanged, &facts(1, None), now).unchanged_applies);
        assert!(due(&unchanged, &facts(1, Some(2)), now).unchanged_applies);
    }

    #[test]
    fn a_merged_pull_request_must_name_this_head_unless_integrated() {
        let pr = json!({"state":"merged","headRef":"b","baseRef":"main","headSha":"abc"});
        assert!(pull_request_merged(&pr, "b", "main", "abc", false));
        assert!(!pull_request_merged(&pr, "b", "main", "def", false));
        assert!(pull_request_merged(&pr, "b", "main", "def", true));
        assert!(!pull_request_merged(&Value::Null, "b", "main", "abc", true));
    }

    #[test]
    fn a_scratch_folder_is_held_by_its_files_and_scheduled_tasks() {
        let temp = tempfile::tempdir().unwrap();
        let folder = fs::canonicalize(temp.path()).unwrap().join("scratch");
        fs::create_dir_all(folder.join("node_modules")).unwrap();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE scheduled_tasks(enabled INTEGER, thread_id TEXT);
             INSERT INTO scheduled_tasks VALUES (0,'off'), (1,'on'), (1,NULL);",
        )
        .unwrap();
        let reason = |threads: &[&str], keep_when: &str| {
            scratch_keep_reason(&db, &folder, threads, keep_when).unwrap()
        };
        assert_eq!(reason(&["off"], "uncommitted-changes"), None);
        assert_eq!(
            reason(&["off", "on"], "uncommitted-changes").as_deref(),
            Some("thread has a scheduled task")
        );
        fs::write(folder.join("notes"), "x").unwrap();
        assert_eq!(
            reason(&[], "any-local-files").as_deref(),
            Some("has local files (notes)")
        );
        assert_eq!(reason(&[], "tracked-changes"), None);
    }
}
