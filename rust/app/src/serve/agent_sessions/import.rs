//! `agentSessions.import`: turns the recent Claude and Codex sessions that ran in a project into
//! settled threads, following Node's `AgentSessionImporter` and `AgentSessionScanner.recentThreads`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use super::transcript::{
    Identity, MAX_IMPORTED_TRANSCRIPT_BYTES, Meta, Parsed, Prefix, Record, Thread, ThreadMessage,
    codex_history_base, is_compressed, parse_codex_thread_names, parse_records, path_identity,
    read_transcript,
};
use super::{
    Host, Paths, Project, Raw, Source, collect_candidates, comparison_key, directory_identity,
    project_cwd, read_git_files, real_path, resolve, resolve_directory_projects,
};
use crate::sqlite_writer::SqliteWriter;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const IMPORT_EVENT_PREFIX: &str = "agent-session-import:v2";
const RECENT_THREAD_WINDOW_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const MAX_IMPORT_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_IMPORT_TRANSCRIPTS: usize = 100;
const MAX_CODEX_SESSION_INDEX_BYTES: u64 = 1024 * 1024;
const GIT_BRANCH_DEADLINE: Duration = Duration::from_secs(2);
const DEFAULT_CODEX_MODEL: &str = "gpt-6-astra";
const DEFAULT_CLAUDE_MODEL: &str = "claude-opus-5-5";
const RUNTIME_MODES: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

static IMPORTING: Mutex<()> = Mutex::new(());

const URI_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn encode_part(part: &str) -> String {
    utf8_percent_encode(part, URI_COMPONENT).to_string()
}

struct Worktree {
    path: PathBuf,
    branch: Option<String>,
}

struct ImportSource {
    source: Source,
    instance: String,
    session_id: String,
    identity: Identity,
}

impl ImportSource {
    fn thread_id(&self) -> String {
        format!("import:{}:{}", self.instance, self.session_id)
    }

    fn json(&self) -> Value {
        let identity = &self.identity;
        json!({
            "provider": self.source.name(),
            "providerInstanceId": self.instance,
            "providerSessionId": self.session_id,
            "filePath": identity.file_path,
            "size": identity.size,
            "mtimeMs": identity.mtime_ms,
            "device": identity.device,
            "inode": identity.inode,
            "birthtimeMs": identity.birthtime_ms,
        })
    }
}

enum Outcome {
    Skipped,
    AlreadyImported(ImportSource),
    Duplicate(ImportSource),
    Importable {
        thread: Thread,
        source: ImportSource,
        worktree: Option<Worktree>,
    },
}

fn same_identity(stored: &Value, current: &Identity) -> bool {
    let number = |value: &Value| value.as_f64();
    let optional = |value: &Value, expected: Option<i64>| match expected {
        None => value.is_null(),
        Some(expected) => number(value) == Some(expected as f64),
    };
    let inode = &stored["inode"];
    if inode.is_number() && number(inode).is_none_or(|inode| inode.abs() > 9_007_199_254_740_991.0)
    {
        return false;
    }
    let stored_inode = match inode {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    };
    stored["filePath"].as_str() == Some(current.file_path.as_str())
        && number(&stored["size"]) == Some(current.size as f64)
        && optional(&stored["mtimeMs"], current.mtime_ms)
        && number(&stored["device"]) == Some(current.device as f64)
        && stored_inode == current.inode
        && optional(&stored["birthtimeMs"], current.birthtime_ms)
}

struct Scope<'a> {
    paths: &'a Paths<'a>,
    root_identity: String,
    projects: HashMap<PathBuf, Option<Project>>,
    worktrees: HashMap<PathBuf, Option<Worktree>>,
}

impl Scope<'_> {
    fn belongs(&mut self, resolved: &Path) -> bool {
        if directory_identity(resolved, None) == self.root_identity {
            return true;
        }
        if !self.projects.contains_key(resolved) {
            let found = resolve_directory_projects(self.paths, &[resolved.to_path_buf()])
                .remove(resolved)
                .flatten();
            self.projects.insert(resolved.to_path_buf(), found);
        }
        self.projects[resolved]
            .as_ref()
            .is_some_and(|project| project.key == self.root_identity)
    }

    /// The root's linked worktree a session ran in, or none when it ran in the root.
    fn worktree(&mut self, resolved: &Path) -> Option<Worktree> {
        if let Some(known) = self.worktrees.get(resolved) {
            return known.as_ref().map(|worktree| Worktree {
                path: worktree.path.clone(),
                branch: worktree.branch.clone(),
            });
        }
        let git_dir = if directory_identity(resolved, None) == self.root_identity {
            None
        } else {
            self.projects
                .get(resolved)
                .and_then(Option::as_ref)
                .and_then(|project| project.worktree_git_dir.clone())
        };
        let worktree = git_dir.map(|git_dir| {
            let head_path = git_dir.join("HEAD");
            let head = read_git_files(vec![head_path.clone()])
                .remove(&head_path)
                .unwrap_or_default();
            let mut branch = head
                .trim_matches(|c: char| c.is_ascii_whitespace())
                .strip_prefix("ref: refs/heads/")
                .filter(|branch| !branch.is_empty())
                .map(str::to_owned);
            // Reftable repositories keep this placeholder in HEAD, so only Git knows the branch.
            if branch.as_deref() == Some(".invalid") {
                branch = symbolic_ref_branch(resolved);
            }
            Worktree {
                path: resolved.to_path_buf(),
                branch,
            }
        });
        self.worktrees.insert(
            resolved.to_path_buf(),
            worktree.as_ref().map(|worktree| Worktree {
                path: worktree.path.clone(),
                branch: worktree.branch.clone(),
            }),
        );
        worktree
    }
}

fn symbolic_ref_branch(directory: &Path) -> Option<String> {
    let directory = directory.to_path_buf();
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(
            std::process::Command::new("git")
                .arg("-C")
                .arg(&directory)
                .args(["symbolic-ref", "--quiet", "HEAD"])
                .output(),
        );
    });
    let output = receiver.recv_timeout(GIT_BRANCH_DEADLINE).ok()?.ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout)
        .trim_matches(|c: char| c.is_ascii_whitespace())
        .strip_prefix("refs/heads/")
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned)
}

fn codex_rollout_path(raw: &[Raw], instance: &str, rollout_id: &str) -> Option<PathBuf> {
    raw.iter()
        .filter(|candidate| candidate.source == Source::Codex && candidate.instance == instance)
        .flat_map(|candidate| &candidate.transcripts)
        .find(|transcript| {
            super::codex_rollout_id(&transcript.path).is_some_and(|id| id == rollout_id)
        })
        .map(|transcript| transcript.path.clone())
}

fn read_codex_thread_names(home: &Path) -> HashMap<String, String> {
    let read = || -> Option<String> {
        let mut file = fs::File::open(home.join("session_index.jsonl")).ok()?;
        let size = file.metadata().ok()?.len();
        let start = size.saturating_sub(MAX_CODEX_SESSION_INDEX_BYTES + 1);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        let contents = String::from_utf8_lossy(&bytes).into_owned();
        // A tail read starts one byte early so a preceding newline keeps the first complete record.
        Some(if start > 0 {
            contents[contents.find('\n').map_or(0, |index| index + 1)..].to_owned()
        } else {
            contents
        })
    };
    read().map_or_else(HashMap::new, |contents| parse_codex_thread_names(&contents))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

struct Eligible<'a> {
    candidate: &'a Raw,
    transcript: &'a super::Transcript,
}

fn recent_threads(
    dir: &Path,
    host: &Host,
    workspace_root: &str,
    completed: &[Value],
    each: &mut dyn FnMut(Outcome),
) {
    let paths = Paths::new(host);
    let root = resolve(&paths.expand(workspace_root));
    let real_root = real_path(&root);
    if paths.is_excluded(&root, false) || paths.is_excluded(&real_root, true) {
        return;
    }
    let now = now_ms();
    let cutoff = now - RECENT_THREAD_WINDOW_MS;
    let settings = crate::serve::rpc_config::effective_saved_settings(dir);
    let (raw, _) = collect_candidates(&settings, &paths);

    // The scan counts a linked worktree's sessions toward its main checkout, so import them with it.
    let directories: Vec<PathBuf> = raw
        .iter()
        .filter_map(|candidate| {
            let expanded = paths.expand(candidate.cwd.trim());
            expanded.is_absolute().then(|| resolve(&expanded))
        })
        .collect();
    let mut scope = Scope {
        paths: &paths,
        root_identity: directory_identity(&root, None),
        projects: resolve_directory_projects(&paths, &directories),
        worktrees: HashMap::new(),
    };

    let mut eligible: Vec<Eligible> = Vec::new();
    for candidate in &raw {
        let expanded = paths.expand(candidate.cwd.trim());
        if !expanded.is_absolute() || !scope.belongs(&resolve(&expanded)) {
            continue;
        }
        eligible.extend(
            candidate
                .transcripts
                .iter()
                .filter(|transcript| transcript.mtime_ms >= cutoff && transcript.mtime_ms <= now)
                .map(|transcript| Eligible {
                    candidate,
                    transcript,
                }),
        );
    }
    eligible.sort_by(|left, right| {
        right
            .transcript
            .mtime_ms
            .cmp(&left.transcript.mtime_ms)
            .then_with(|| left.transcript.path.cmp(&right.transcript.path))
    });

    let mut completed_by_file: HashMap<(String, String), Vec<&Value>> = HashMap::new();
    for source in completed {
        if let (Some(instance), Some(file)) = (
            source["providerInstanceId"].as_str(),
            source["filePath"].as_str(),
        ) {
            completed_by_file
                .entry((instance.to_owned(), file.to_owned()))
                .or_default()
                .push(source);
        }
    }
    let mut imported_sessions: HashSet<(String, String)> = HashSet::new();
    let mut codex_names: HashMap<PathBuf, HashMap<String, String>> = HashMap::new();
    let mut bytes_remaining = MAX_IMPORT_BYTES;
    let mut decompression_remaining = MAX_IMPORT_BYTES;
    let mut transcripts_remaining = MAX_IMPORT_TRANSCRIPTS;

    for Eligible {
        candidate,
        transcript,
    } in eligible
    {
        let source = candidate.source;
        let completed = completed_by_file.get(&(
            candidate.instance.clone(),
            transcript.path.to_string_lossy().into_owned(),
        ));
        if completed.is_none() && (transcripts_remaining == 0 || bytes_remaining == 0) {
            each(Outcome::Skipped);
            continue;
        }
        let Some(identity) = path_identity(&transcript.path) else {
            each(Outcome::Skipped);
            continue;
        };
        let completed_source = completed.and_then(|sources| {
            sources.iter().copied().find(|stored| {
                stored["provider"].as_str() == Some(source.name())
                    && same_identity(stored, &identity)
            })
        });
        if let Some(stored) = completed_source {
            let key = (
                candidate.instance.clone(),
                stored["providerSessionId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            if !imported_sessions.insert(key.clone()) {
                continue;
            }
            each(Outcome::AlreadyImported(ImportSource {
                source,
                instance: key.0,
                session_id: key.1,
                identity,
            }));
            continue;
        }
        let compressed = is_compressed(&transcript.path);
        if transcripts_remaining == 0
            || identity.size > MAX_IMPORTED_TRANSCRIPT_BYTES
            || identity.size > bytes_remaining
            || (compressed && decompression_remaining == 0)
        {
            each(Outcome::Skipped);
            continue;
        }
        bytes_remaining -= identity.size;
        let Some(snapshot) = read_transcript(
            &transcript.path,
            &identity,
            source,
            &mut decompression_remaining,
            None,
        ) else {
            each(Outcome::Skipped);
            continue;
        };
        let Some(cwd) = snapshot.cwd.clone() else {
            each(Outcome::Skipped);
            continue;
        };
        let adjusted = project_cwd(cwd, transcript.project_roots.as_deref(), &paths);
        let expanded = paths.expand(adjusted.trim());
        if !expanded.is_absolute() || !scope.belongs(&resolve(&expanded)) {
            each(Outcome::Skipped);
            continue;
        }
        let worktree = scope.worktree(&resolve(&expanded));

        let inherited = if source == Source::Codex {
            read_codex_history_base(
                &raw,
                &candidate.instance,
                &snapshot.records,
                snapshot.history_bytes,
                &mut bytes_remaining,
                &mut decompression_remaining,
            )
        } else {
            None
        };
        let stem = transcript
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let suffix = if compressed { ".jsonl.zst" } else { ".jsonl" };
        let fallback_session_id = stem.strip_suffix(suffix).unwrap_or(&stem);
        let meta = Meta {
            source,
            instance: &candidate.instance,
            fallback_session_id,
            last_active_ms: transcript.mtime_ms,
        };
        let parsed = match &inherited {
            Some(inherited) => {
                let records: Vec<Record> = inherited
                    .iter()
                    .cloned()
                    .chain(snapshot.records.iter().cloned())
                    .collect();
                parse_records(&meta, &records, &snapshot.claude, snapshot.dropped)
            }
            None => parse_records(&meta, &snapshot.records, &snapshot.claude, snapshot.dropped),
        };
        let mut thread = match parsed {
            Parsed::Empty => {
                // None means an unreadable history base, which may hold the conversation.
                if source == Source::Codex && inherited.is_none() {
                    each(Outcome::Skipped);
                }
                continue;
            }
            Parsed::Unusable => {
                each(Outcome::Skipped);
                continue;
            }
            Parsed::Thread(thread) => thread,
        };
        // Unusable transcripts still cost bytes, but charging a slot would block older sessions
        // on every retry because those files are never recorded as imported.
        transcripts_remaining -= 1;
        if source == Source::Codex {
            let names = codex_names
                .entry(transcript.home.clone())
                .or_insert_with(|| read_codex_thread_names(&transcript.home));
            if let Some(name) = names.get(&thread.session_id) {
                thread.title = name.clone();
            }
        }
        let import_source = ImportSource {
            source,
            instance: thread.instance.clone(),
            session_id: thread.session_id.clone(),
            identity,
        };
        let key = (thread.instance.clone(), thread.session_id.clone());
        if !imported_sessions.insert(key) {
            each(Outcome::Duplicate(import_source));
            continue;
        }
        each(Outcome::Importable {
            thread,
            source: import_source,
            worktree,
        });
    }
}

/// Reads the prefixes a rewound rollout inherits, oldest first. Without all of them the rollout
/// is imported on its own.
fn read_codex_history_base(
    raw: &[Raw],
    instance: &str,
    records: &[Record],
    mut history_bytes: u64,
    bytes_remaining: &mut u64,
    decompression_remaining: &mut u64,
) -> Option<Vec<Record>> {
    let mut prefixes: Vec<Vec<Record>> = Vec::new();
    let mut visited = HashSet::new();
    let mut base = codex_history_base(records);
    while let Some(current) = base {
        let path = if visited.contains(&current.thread_id) {
            None
        } else {
            codex_rollout_path(raw, instance, &current.thread_id)
        }?;
        let compressed = is_compressed(&path);
        let allowance = if compressed {
            *decompression_remaining
        } else {
            *bytes_remaining
        };
        if current.end_byte_offset > allowance {
            return None;
        }
        visited.insert(current.thread_id.clone());
        let identity = path_identity(&path)?;
        if !compressed {
            *bytes_remaining -= current.end_byte_offset;
        }
        let inherited = read_transcript(
            &path,
            &identity,
            Source::Codex,
            decompression_remaining,
            Some(Prefix {
                end_byte_offset: current.end_byte_offset,
                history_bytes,
            }),
        )?;
        history_bytes = inherited.history_bytes;
        base = codex_history_base(&inherited.records);
        // The rollout's own session_meta names the thread; inherited ones may name a fork parent.
        prefixes.insert(
            0,
            inherited
                .records
                .into_iter()
                .filter(|record| !record.is("session_meta"))
                .collect(),
        );
    }
    Some(prefixes.concat())
}

fn rank(mode: &str) -> Option<usize> {
    RUNTIME_MODES.iter().position(|known| *known == mode)
}

/// Imports run in full access, except under a policy ceiling: then in the project's default,
/// which the policy keeps under it, so imported threads never sit above the ceiling.
fn runtime_mode(dir: &Path, project_id: &str) -> String {
    let ceiling = crate::policy_cli::installed_policy()
        .ok()
        .flatten()
        .and_then(|(_, document)| {
            document["limits"]["maxRuntimeMode"]
                .as_str()
                .map(str::to_owned)
        });
    let Some(ceiling) = ceiling else {
        return "full-access".to_owned();
    };
    let settings = crate::serve::rpc_config::effective_saved_settings(dir);
    let mode = settings["projectSettingsOverrides"][project_id]["defaultRuntimeMode"]
        .as_str()
        .or(settings["defaultRuntimeMode"].as_str())
        .filter(|mode| rank(mode).is_some())
        .unwrap_or("full-access");
    match (rank(mode), rank(&ceiling)) {
        (Some(mode_rank), Some(ceiling_rank)) if mode_rank > ceiling_rank => ceiling,
        _ => mode.to_owned(),
    }
}

fn scan_error(cause: impl ToString) -> Value {
    json!({"_tag":"AgentSessionScanError","operation":"read-projects","cause":cause.to_string()})
}

/// Transcripts earlier imports recorded for this project's live threads.
fn completed_sources(db: &rusqlite::Connection, project_id: &str) -> rusqlite::Result<Vec<Value>> {
    let mut statement = db.prepare(
        "SELECT r.runtime_payload_json FROM provider_session_runtime r
         JOIN orchestration_v2_projection_threads t ON t.thread_id = r.thread_id
         WHERE t.project_id = ?1 AND t.deleted_at IS NULL AND r.runtime_payload_json IS NOT NULL",
    )?;
    let payloads = statement
        .query_map([project_id], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(payloads
        .into_iter()
        .filter_map(|payload| serde_json::from_str::<Value>(&payload).ok())
        .filter_map(|payload| match &payload["importedTranscripts"] {
            Value::Array(sources) if sources.iter().all(valid_stored_source) => {
                Some(sources.clone())
            }
            _ => None,
        })
        .flatten()
        .collect())
}

fn valid_stored_source(source: &Value) -> bool {
    let text = |key: &str| {
        source[key]
            .as_str()
            .is_some_and(|text| !text.trim().is_empty())
    };
    let number_or_null = |key: &str| source[key].is_null() || source[key].is_number();
    matches!(
        source["provider"].as_str(),
        Some("claudeAgent" | "codex" | "pi")
    ) && text("providerInstanceId")
        && text("providerSessionId")
        && text("filePath")
        && source["size"].is_u64()
        && number_or_null("mtimeMs")
        && source["device"].is_number()
        && (source["inode"].is_null() || source["inode"].is_string() || source["inode"].is_number())
        && number_or_null("birthtimeMs")
}

pub(in crate::serve) fn import(
    dir: &Path,
    host: &Host,
    payload: &Value,
) -> std::result::Result<Value, Value> {
    fn trimmed(value: &Value) -> Option<&str> {
        value
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }
    let project_id = trimmed(&payload["projectId"]).ok_or(Value::Null)?;
    let expected_root = match payload.get("expectedWorkspaceRoot") {
        None | Some(Value::Null) => None,
        Some(value) => Some(trimmed(value).ok_or(Value::Null)?),
    };
    let _serial = IMPORTING.lock().unwrap_or_else(|e| e.into_inner());

    let db = crate::serve::shell::open(dir).map_err(scan_error)?;
    let workspace_root: Option<String> = db
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id = ?1 AND deleted_at IS NULL",
            [project_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(scan_error)?;
    let Some(workspace_root) = workspace_root else {
        return Err(json!({
            "_tag":"AgentSessionImportProjectNotFoundError","projectId":project_id
        }));
    };
    if expected_root.is_some_and(|expected| {
        comparison_key(Path::new(&workspace_root)) != comparison_key(Path::new(expected))
    }) {
        return Err(json!({
            "_tag":"AgentSessionImportProjectChangedError","projectId":project_id
        }));
    }
    let mode = runtime_mode(dir, project_id);
    let completed = completed_sources(&db, project_id).map_err(scan_error)?;
    drop(db);

    let writer = SqliteWriter::for_dir(dir).map_err(scan_error)?;
    let mut imported_thread_ids: HashSet<String> = HashSet::new();
    let (mut imported, mut skipped) = (0u64, 0u64);
    recent_threads(
        dir,
        host,
        &workspace_root,
        &completed,
        &mut |outcome| match outcome {
            Outcome::Skipped => skipped += 1,
            Outcome::AlreadyImported(source) => {
                imported_thread_ids.insert(source.thread_id());
            }
            Outcome::Duplicate(source) => {
                let thread_id = source.thread_id();
                if imported_thread_ids.contains(&thread_id) {
                    let source = source.json().to_string();
                    let _ = writer.write(move |tx| record_transcript(tx, &thread_id, &source));
                }
            }
            Outcome::Importable {
                thread,
                source,
                worktree,
            } => {
                let thread_id = source.thread_id();
                let job = Job {
                    project_id: project_id.to_owned(),
                    workspace_root: workspace_root.clone(),
                    thread_id: thread_id.clone(),
                    runtime_mode: mode.clone(),
                    thread,
                    source: source.json().to_string(),
                    worktree,
                };
                match writer.write(move |tx| commit(tx, &job)) {
                    Ok(Commit::Created) => {
                        imported_thread_ids.insert(thread_id);
                        imported += 1;
                    }
                    Ok(Commit::Recorded) => {
                        imported_thread_ids.insert(thread_id);
                    }
                    Ok(Commit::Ignored) => {}
                    Ok(Commit::Skipped) => skipped += 1,
                    Err(error) => {
                        eprintln!("Could not import an agent session: {error}");
                        skipped += 1;
                    }
                }
            }
        },
    );
    Ok(json!({"importedCount":imported,"skippedCount":skipped}))
}

struct Job {
    project_id: String,
    workspace_root: String,
    thread_id: String,
    runtime_mode: String,
    thread: Thread,
    source: String,
    worktree: Option<Worktree>,
}

enum Commit {
    Created,
    Recorded,
    Ignored,
    Skipped,
}

fn commit(tx: &Transaction, job: &Job) -> Result<Commit> {
    let thread = &job.thread;
    if thread.source == Source::Claude && !is_session_uuid(&thread.session_id) {
        eprintln!(
            "Session '{}' from '{}' cannot be resumed.",
            thread.session_id,
            thread.source.name()
        );
        return Ok(Commit::Skipped);
    }
    let existing: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT project_id, payload_json, deleted_at FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [&job.thread_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((project_id, payload, deleted_at)) = existing else {
        return create(tx, job);
    };
    let payload: Value = serde_json::from_str(&payload)?;
    if project_id != job.project_id {
        eprintln!(
            "Imported thread '{}' belongs to project '{project_id}', not '{}'.",
            job.thread_id, job.project_id
        );
        return Ok(Commit::Skipped);
    }
    if payload["historyOrigin"] != "v1_import" {
        eprintln!(
            "Imported thread '{}' already contains non-imported activity.",
            job.thread_id
        );
        return Ok(Commit::Skipped);
    }
    if deleted_at.is_some() {
        return Ok(Commit::Skipped);
    }
    update(tx, job, payload["createdAt"].as_str().unwrap_or_default())
}

fn is_session_uuid(id: &str) -> bool {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| {
            regex::Regex::new(
                r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$",
            )
            .unwrap()
        })
        .is_match(id)
}

fn message_id(thread_id: &str, index: usize) -> String {
    format!("{thread_id}:{index:06}")
}

fn turn_item_id(thread_id: &str, index: usize) -> String {
    format!("{IMPORT_EVENT_PREFIX}:turn-item:{thread_id}:{index:06}")
}

fn truncated_item_id(thread_id: &str) -> String {
    format!("{IMPORT_EVENT_PREFIX}:history-truncated:{thread_id}")
}

fn event(
    tx: &Transaction,
    thread_id: &str,
    event_id: &str,
    kind: &str,
    at: &str,
    payload: &Value,
    metadata: &Value,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,actor_kind,payload_json,metadata_json,application_event_version)
         VALUES (?1,'thread',?2,coalesce((
             SELECT stream_version+1 FROM orchestration_events WHERE aggregate_kind='thread' AND stream_id=?2
             ORDER BY stream_version DESC LIMIT 1
         ),0),?3,?4,'server',?5,?6,2)",
    )?
    .execute(params![
        event_id,
        thread_id,
        kind,
        at,
        payload.to_string(),
        metadata.to_string()
    ])?;
    Ok(())
}

/// Run-less items take the next free slot, and keep it when their message is revised.
fn position(tx: &Transaction, thread_id: &str, item_id: &str) -> Result<i64> {
    tx.execute(
        "INSERT INTO orchestration_v2_turn_item_positions(thread_id,turn_item_id,ordinal)
         SELECT ?1, ?2, coalesce(max(ordinal), 0) + 1 FROM orchestration_v2_turn_item_positions
         WHERE thread_id = ?1 AND ordinal >= 0 AND ordinal <= 999999
         ON CONFLICT(thread_id,turn_item_id) DO NOTHING",
        params![thread_id, item_id],
    )?;
    Ok(tx.query_row(
        "SELECT ordinal FROM orchestration_v2_turn_item_positions WHERE thread_id = ?1 AND turn_item_id = ?2",
        params![thread_id, item_id],
        |row| row.get(0),
    )?)
}

struct Fresh<'a> {
    stable_ids: bool,
    thread_id: &'a str,
}

impl Fresh<'_> {
    fn event_id(&self, stable: String) -> String {
        if self.stable_ids {
            stable
        } else {
            uuid::Uuid::new_v4().to_string()
        }
    }
}

fn turn_item_row(
    tx: &Transaction,
    thread_id: &str,
    item: &mut Value,
    kind: &str,
    at: &str,
) -> Result<()> {
    let id = item["id"].as_str().unwrap_or_default().to_owned();
    let ordinal = position(tx, thread_id, &id)?;
    item["ordinal"] = json!(ordinal);
    tx.execute(
        "INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json)
         VALUES (?1,?2,NULL,NULL,?3,?4,'completed',?5,?6)
         ON CONFLICT(turn_item_id) DO UPDATE SET ordinal=excluded.ordinal,type=excluded.type,
           status=excluded.status,updated_at=excluded.updated_at,payload_json=excluded.payload_json",
        params![id, thread_id, ordinal, kind, at, item.to_string()],
    )?;
    Ok(())
}

fn truncated_notice(tx: &Transaction, fresh: &Fresh, at: &str, omitted: usize) -> Result<()> {
    let thread_id = fresh.thread_id;
    let item_id = truncated_item_id(thread_id);
    let noun = if omitted == 1 {
        "message was"
    } else {
        "messages were"
    };
    let mut item = json!({
        "id":item_id,"threadId":thread_id,"runId":null,"nodeId":null,"providerThreadId":null,
        "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,
        "status":"completed","title":null,"startedAt":at,"completedAt":at,"updatedAt":at,
        "type":"system_notice",
        "message":format!("{omitted} earlier {noun} not imported. This thread keeps the first user message and the most recent history. The original session transcript is unchanged."),
    });
    turn_item_row(tx, thread_id, &mut item, "system_notice", at)?;
    event(
        tx,
        thread_id,
        &fresh.event_id(item_id),
        "turn-item.updated",
        at,
        &item,
        &json!({}),
    )
}

fn write_message(
    tx: &Transaction,
    fresh: &Fresh,
    index: usize,
    message: &ThreadMessage,
) -> Result<()> {
    let thread_id = fresh.thread_id;
    let at = &message.created_at;
    let id = message_id(thread_id, index);
    let item_id = turn_item_id(thread_id, index);
    let user = message.role == super::transcript::Role::User;
    let payload = json!({
        "createdBy":if user {"user"} else {"agent"},"creationSource":"server","id":id,
        "threadId":thread_id,"runId":null,"nodeId":null,"role":message.role.name(),
        "text":message.text,"attachments":[],"streaming":false,"createdAt":at,"updatedAt":at,
    });
    tx.execute(
        "INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,run_id,node_id,role,streaming,created_at,updated_at,payload_json,search_text)
         VALUES (?1,?2,NULL,NULL,?3,0,?4,?4,?5,?6)
         ON CONFLICT(message_id) DO UPDATE SET role=excluded.role,created_at=excluded.created_at,
           updated_at=excluded.updated_at,payload_json=excluded.payload_json,search_text=excluded.search_text",
        params![id, thread_id, message.role.name(), at, payload.to_string(), message.text],
    )?;
    event(
        tx,
        thread_id,
        &fresh.event_id(format!(
            "{IMPORT_EVENT_PREFIX}:message:{thread_id}:{index:06}"
        )),
        "message.updated",
        at,
        &payload,
        &json!({}),
    )?;
    let mut item = json!({
        "id":item_id,"threadId":thread_id,"runId":null,"nodeId":null,"providerThreadId":null,
        "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":index + 1,
        "status":"completed","title":null,"startedAt":at,"completedAt":at,"updatedAt":at,
    });
    let kind = if user {
        item["createdBy"] = json!("user");
        item["creationSource"] = json!("server");
        item["type"] = json!("user_message");
        item["messageId"] = json!(id);
        item["inputIntent"] = json!("turn_start");
        item["text"] = json!(message.text);
        item["attachments"] = json!([]);
        "user_message"
    } else {
        item["type"] = json!("assistant_message");
        item["messageId"] = json!(id);
        item["text"] = json!(message.text);
        item["streaming"] = json!(false);
        "assistant_message"
    };
    turn_item_row(tx, thread_id, &mut item, kind, at)?;
    event(
        tx,
        thread_id,
        &fresh.event_id(item_id),
        "turn-item.updated",
        at,
        &item,
        &json!({}),
    )
}

fn provider_thread_id(driver: &str, instance: &str, native_thread_id: &str) -> String {
    [
        "provider-thread",
        "provider",
        driver,
        "provider-instance",
        instance,
        "native-thread",
        native_thread_id,
    ]
    .map(encode_part)
    .join(":")
}

fn create(tx: &Transaction, job: &Job) -> Result<Commit> {
    let thread = &job.thread;
    let thread_id = job.thread_id.as_str();
    let driver = thread.source.name();
    let instance = thread.instance.as_str();
    let native_thread_id = thread.session_id.as_str();
    let provider_thread = provider_thread_id(driver, instance, native_thread_id);

    let owned: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_provider_threads
          WHERE driver = ?1 AND provider_instance_id = ?2 AND thread_id IS NOT ?3
            AND json_extract(payload_json, '$.nativeThreadRef.nativeId') = ?4)",
        params![driver, instance, thread_id, native_thread_id],
        |row| row.get(0),
    )?;
    if owned {
        return Ok(Commit::Ignored);
    }

    let model = thread.model.clone().unwrap_or_else(|| {
        match thread.source {
            Source::Claude => DEFAULT_CLAUDE_MODEL,
            Source::Codex => DEFAULT_CODEX_MODEL,
        }
        .to_owned()
    });
    let title = if js_blank(&thread.title) {
        "Untitled thread"
    } else {
        thread.title.as_str()
    };
    let selection = json!({"instanceId":instance,"model":model});
    let (created, updated) = (thread.created_at.as_str(), thread.updated_at.as_str());
    let worktree_path = job
        .worktree
        .as_ref()
        .map(|worktree| worktree.path.to_string_lossy().into_owned());
    let app_thread = json!({
        "createdBy":"system","creationSource":"server","id":thread_id,"projectId":job.project_id,
        "title":title,"providerInstanceId":instance,"modelSelection":selection,
        "runtimeMode":job.runtime_mode,"interactionMode":"default",
        "branch":job.worktree.as_ref().and_then(|worktree| worktree.branch.clone()),
        "worktreePath":worktree_path,"linkedPullRequest":null,"branchPullRequest":null,
        "activeProviderThreadId":provider_thread,"historyOrigin":"v1_import",
        "lineage":{"parentThreadId":null,"relationshipToParent":null,"rootThreadId":thread_id},
        "forkedFrom":null,"createdAt":created,"updatedAt":updated,"archivedAt":null,
        "settledOverride":"settled","settledAt":updated,"unsettledAt":null,"snoozedUntil":null,
        "snoozedAt":null,"pinnedAt":null,"pinOrderKey":null,"activeOrderKey":null,
        "lastVisitedAt":null,"deletedAt":null,
    });
    tx.execute(
        "INSERT INTO orchestration_v2_projection_threads
         (thread_id,project_id,title,default_provider,provider_instance_id,runtime_mode,interaction_mode,active_provider_thread_id,created_at,updated_at,payload_json)
         VALUES (?1,?2,?3,?4,?5,?6,'default',?7,?8,?9,?10)",
        params![
            thread_id,
            job.project_id,
            title,
            driver,
            instance,
            job.runtime_mode,
            provider_thread,
            created,
            updated,
            app_thread.to_string()
        ],
    )?;
    event(
        tx,
        thread_id,
        &format!("{IMPORT_EVENT_PREFIX}:thread:{thread_id}:created"),
        "thread.created",
        created,
        &app_thread,
        &json!({"providerInstanceId":instance}),
    )?;
    let fresh = Fresh {
        stable_ids: true,
        thread_id,
    };
    if thread.omitted > 0 {
        truncated_notice(tx, &fresh, created, thread.omitted)?;
    }
    for (index, message) in thread.messages.iter().enumerate() {
        write_message(tx, &fresh, index, message)?;
    }
    let provider_payload = json!({
        "id":provider_thread,"driver":driver,"providerInstanceId":instance,"providerSessionId":null,
        "appThreadId":thread_id,"ownerNodeId":null,
        "nativeThreadRef":{"driver":driver,"nativeId":native_thread_id,"strength":"strong"},
        "nativeConversationHeadRef":null,"status":"idle","firstRunOrdinal":null,
        "lastRunOrdinal":null,"handoffIds":[],"forkedFrom":null,"pendingBackgroundTasks":[],
        "createdAt":created,"updatedAt":updated,
    });
    tx.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads
         (provider_thread_id,thread_id,owner_node_id,provider,provider_session_id,status,first_run_ordinal,last_run_ordinal,updated_at,payload_json,driver,provider_instance_id)
         VALUES (?1,?2,NULL,?3,NULL,'idle',NULL,NULL,?4,?5,?3,?6)",
        params![provider_thread, thread_id, driver, updated, provider_payload.to_string(), instance],
    )?;
    event(
        tx,
        thread_id,
        &format!("{IMPORT_EVENT_PREFIX}:provider-thread:{provider_thread}"),
        "provider-thread.updated",
        updated,
        &provider_payload,
        &json!({"driver":driver,"providerInstanceId":instance}),
    )?;
    persist_runtime(tx, job)?;
    record_transcript(tx, thread_id, &job.source)?;
    Ok(Commit::Created)
}

fn js_blank(text: &str) -> bool {
    text.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
        .is_empty()
}

/// A transcript can change after the import. A thread without runs holds only imported history,
/// so it takes the changed messages; the transcript is recorded only once the thread holds
/// exactly its messages.
fn update(tx: &Transaction, job: &Job, created_at: &str) -> Result<Commit> {
    let thread = &job.thread;
    let thread_id = job.thread_id.as_str();
    let stored_count: i64 = tx.query_row(
        "SELECT count(*) FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
        [thread_id],
        |row| row.get(0),
    )?;
    let runs: i64 = tx.query_row(
        "SELECT count(*) FROM orchestration_v2_projection_runs WHERE thread_id = ?1",
        [thread_id],
        |row| row.get(0),
    )?;
    let mut changed = Vec::new();
    for (index, message) in thread.messages.iter().enumerate() {
        let stored: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT role, json_extract(payload_json, '$.text') FROM orchestration_v2_projection_messages
                 WHERE thread_id = ?1 AND message_id = ?2",
                params![thread_id, message_id(thread_id, index)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let same = stored.is_some_and(|(role, text)| {
            role == message.role.name() && text.as_deref() == Some(message.text.as_str())
        });
        if !same {
            changed.push(index);
        }
    }
    let in_sync = changed.is_empty() && stored_count as usize == thread.messages.len();
    if !in_sync {
        if runs > 0 || stored_count as usize > thread.messages.len() {
            return Ok(Commit::Skipped);
        }
        // Import event ids name a message slot, and a slot's later revisions need their own.
        let fresh = Fresh {
            stable_ids: false,
            thread_id,
        };
        if thread.omitted > 0 {
            truncated_notice(tx, &fresh, created_at, thread.omitted)?;
        }
        for index in changed {
            write_message(tx, &fresh, index, &thread.messages[index])?;
        }
    }
    persist_runtime(tx, job)?;
    record_transcript(tx, thread_id, &job.source)?;
    Ok(Commit::Recorded)
}

fn persist_runtime(tx: &Transaction, job: &Job) -> Result<()> {
    let thread = &job.thread;
    let driver = thread.source.name();
    let thread_id = job.thread_id.as_str();
    let cursor = match thread.source {
        Source::Claude => json!({"threadId":thread_id,"resume":thread.session_id}),
        Source::Codex => json!({"threadId":thread.session_id}),
    };
    let cwd = job.worktree.as_ref().map_or_else(
        || job.workspace_root.clone(),
        |worktree| worktree.path.to_string_lossy().into_owned(),
    );
    tx.execute(
        "INSERT INTO provider_session_runtime(thread_id,provider_name,provider_instance_id,adapter_key,runtime_mode,status,last_seen_at,resume_cursor_json,runtime_payload_json)
         VALUES (?1,?2,?3,?2,?4,'stopped',?5,?6,
           CASE WHEN json_type(?7) = 'object' THEN json_remove(?7, '$.importedTranscripts') ELSE ?7 END)
         ON CONFLICT (thread_id) DO NOTHING",
        params![
            thread_id,
            driver,
            thread.instance,
            job.runtime_mode,
            thread.updated_at,
            cursor.to_string(),
            json!({"cwd":cwd}).to_string()
        ],
    )?;
    tx.execute(
        "CREATE TABLE IF NOT EXISTS native_provider_threads(thread_id TEXT PRIMARY KEY,native_session TEXT)",
        [],
    )?;
    tx.execute(
        "INSERT INTO native_provider_threads(thread_id,native_session) VALUES (?1,?2)
         ON CONFLICT(thread_id) DO UPDATE SET native_session = coalesce(native_session, excluded.native_session)",
        params![thread_id, thread.session_id],
    )?;
    Ok(())
}

fn record_transcript(tx: &Transaction, thread_id: &str, source: &str) -> Result<()> {
    tx.execute(
        "WITH current_runtime AS (
           SELECT CASE
             WHEN json_valid(runtime_payload_json) THEN CASE
               WHEN json_type(runtime_payload_json) = 'object' THEN runtime_payload_json
               ELSE '{}'
             END
             ELSE '{}'
           END AS payload
           FROM provider_session_runtime
           WHERE thread_id = ?1
         )
         UPDATE provider_session_runtime
         SET runtime_payload_json = (
           SELECT json_set(
             payload,
             '$.importedTranscripts',
             json((
               SELECT json_group_array(json(value))
               FROM (
                 SELECT value
                 FROM json_each(CASE
                   WHEN json_type(payload, '$.importedTranscripts') = 'array'
                   THEN json_extract(payload, '$.importedTranscripts')
                   ELSE '[]'
                 END)
                 WHERE CASE
                   WHEN type = 'object' THEN
                     json_extract(value, '$.providerInstanceId')
                       IS NOT json_extract(?2, '$.providerInstanceId')
                     OR json_extract(value, '$.filePath') IS NOT json_extract(?2, '$.filePath')
                   ELSE 0
                 END
                 UNION ALL
                 SELECT ?2 AS value
               )
             ))
           )
           FROM current_runtime
         )
         WHERE thread_id = ?1",
        params![thread_id, source],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn lines(records: &[Value]) -> String {
        records.iter().map(|record| format!("{record}\n")).collect()
    }

    struct Fixture {
        _root: tempfile::TempDir,
        host: Host,
        state: PathBuf,
        repo: PathBuf,
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let base = crate::serve::usage::canonical_root(root.path().to_path_buf());
        let host = Host {
            home: base.join("home"),
            temp: base.join("tmp"),
            base: base.join("t3"),
        };
        let state = host.base.join("userdata");
        fs::create_dir_all(&state).unwrap();
        crate::migrations::startup::standalone(&state.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let repo = base.join("code").join("repo");
        write(
            &repo.join(".git").join("config"),
            "[core]\n\tbare = false\n",
        );
        let db = rusqlite::Connection::open(state.join("statev2.sqlite")).unwrap();
        db.execute(
            "INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
             VALUES('project','Repo',?1,'[]','2026-12-01T00:00:00.000Z','2026-12-01T00:00:00.000Z','[]')",
            [repo.to_string_lossy()],
        )
        .unwrap();
        Fixture {
            _root: root,
            host,
            state,
            repo,
        }
    }

    fn thread_titles(state: &Path) -> Vec<String> {
        let db = crate::serve::shell::open(state).unwrap();
        let mut statement = db
            .prepare(
                "SELECT title FROM orchestration_v2_projection_threads
                 WHERE project_id = 'project' AND deleted_at IS NULL ORDER BY title",
            )
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn imports_recent_claude_and_codex_sessions_once() {
        let Fixture {
            host, state, repo, ..
        } = &fixture();
        let session = "5f0c6a52-8d1e-4f7a-9b3c-2e4d6f8a0b1c";
        write(
            &host
                .home
                .join(".claude")
                .join("projects")
                .join("-repo")
                .join(format!("{session}.jsonl")),
            &lines(&[
                json!({"type":"user","cwd":repo,"sessionId":session,
                    "message":{"role":"user","content":"Fix the project"}}),
                json!({"type":"assistant","sessionId":session,
                    "message":{"role":"assistant","content":[{"type":"text","text":"Done"}]}}),
            ]),
        );
        let rollout = "0198a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        write(
            &host
                .home
                .join(".codex")
                .join("sessions")
                .join("2026")
                .join("12")
                .join("01")
                .join(format!("rollout-2026-12-01T00-00-00-{rollout}.jsonl")),
            &lines(&[
                json!({"type":"session_meta","payload":{"id":rollout,"cwd":repo}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"Write the docs"}}),
                json!({"type":"response_item","payload":{"type":"message","role":"assistant",
                    "content":[{"type":"output_text","text":"Written"}]}}),
            ]),
        );

        let payload = json!({"projectId":"project","expectedWorkspaceRoot":repo});
        let first = import(state, host, &payload).unwrap();
        assert_eq!(first, json!({"importedCount":2,"skippedCount":0}));
        assert_eq!(thread_titles(state), ["Fix the project", "Write the docs"]);

        let again = import(state, host, &payload).unwrap();
        assert_eq!(again, json!({"importedCount":0,"skippedCount":0}));
        assert_eq!(thread_titles(state).len(), 2);
    }

    #[test]
    fn rejects_a_missing_or_moved_project() {
        let Fixture { host, state, .. } = &fixture();
        assert_eq!(
            import(state, host, &json!({"projectId":"other"})).unwrap_err(),
            json!({"_tag":"AgentSessionImportProjectNotFoundError","projectId":"other"})
        );
        assert_eq!(
            import(
                state,
                host,
                &json!({"projectId":"project","expectedWorkspaceRoot":"/elsewhere"})
            )
            .unwrap_err(),
            json!({"_tag":"AgentSessionImportProjectChangedError","projectId":"project"})
        );
        assert_eq!(
            import(state, host, &json!({"projectId":" "})),
            Err(Value::Null)
        );
    }
}
