//! `agentSessions.scan`: finds folders that Claude and Codex sessions on this machine ran in,
//! following Node's `AgentSessionScanner` scan path. Pi transcripts and import are not ported.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant, UNIX_EPOCH};

use serde_json::{Value, json};

mod import;
mod transcript;

pub(super) use import::import;

const METADATA_READ_BYTES: u64 = 8 * 1024;
const MAX_TRANSCRIPT_SCAN_BYTES: u64 = 1024 * 1024;
const MAX_CODEX_PROJECT_ROOT_ROWS: i64 = 100_000;
const MAX_TRANSCRIPTS_PER_SOURCE: usize = 5000;
const MAX_DISCOVERY_OPERATIONS_PER_SOURCE: i64 = MAX_TRANSCRIPTS_PER_SOURCE as i64 * 4;
const MAX_METADATA_BYTES_PER_SOURCE: u64 = 64 * 1024 * 1024;
const MAX_METADATA_OPERATIONS_PER_SOURCE: i64 = MAX_TRANSCRIPTS_PER_SOURCE as i64 * 4;
const MAX_METADATA_RECORDS_PER_SOURCE: i64 = 100_000;
const MAX_METADATA_RECORDS_PER_TRANSCRIPT: i64 = 1_000;
const GIT_FILE_READ_DEADLINE: Duration = Duration::from_secs(2);
const MAX_GIT_FILE_BYTES: u64 = 1024 * 1024;
const GIT_FILE_READ_CONCURRENCY: usize = 16;
const BLOCKED_GIT_FILE_RETRY: Duration = Duration::from_secs(5 * 60);
const MAX_BLOCKED_GIT_FILE_PATHS: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Source {
    Claude,
    Codex,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Source::Claude => "claudeAgent",
            Source::Codex => "codex",
        }
    }
}

#[derive(Clone)]
struct Transcript {
    path: PathBuf,
    home: PathBuf,
    mtime_ms: i64,
    size: u64,
    instance: String,
    project_roots: Option<Vec<String>>,
}

struct Budget {
    bytes: u64,
    operations: i64,
    records: i64,
    truncated: bool,
}

struct Raw {
    cwd: String,
    source: Source,
    instance: String,
    transcripts: Vec<Transcript>,
    thread_count: usize,
    last_active_ms: i64,
}

/// The folders the scan treats as T3's own or as scratch space, as Node's scanner does.
pub(super) struct Host {
    pub home: PathBuf,
    pub temp: PathBuf,
    pub base: PathBuf,
}

impl Host {
    pub(super) fn current(state_dir: &Path) -> Self {
        Host {
            home: super::usage::host_path(),
            temp: std::env::temp_dir(),
            // Node's base folder holds the state folder and its `worktrees` beside it.
            base: state_dir.parent().unwrap_or(state_dir).to_path_buf(),
        }
    }
}

struct Paths<'a> {
    host: &'a Host,
    base: PathBuf,
    worktrees: PathBuf,
    real_base: PathBuf,
    real_worktrees: PathBuf,
    roots: HashSet<String>,
    ancestors: [PathBuf; 2],
}

impl<'a> Paths<'a> {
    fn new(host: &'a Host) -> Self {
        let base = resolve(&host.base);
        let worktrees = base.join("worktrees");
        let roots = [
            &host.home,
            &host.temp,
            Path::new("/tmp"),
            Path::new("/private/tmp"),
        ]
        .into_iter()
        .map(|dir| comparison_key(&resolve(dir)))
        .collect();
        Paths {
            host,
            real_base: real_path(&base),
            real_worktrees: real_path(&worktrees),
            base,
            worktrees,
            roots,
            ancestors: [
                host.home.join("Downloads"),
                host.home.join("Documents").join("Codex"),
            ],
        }
    }

    fn is_scratch(&self, path: &Path) -> bool {
        self.roots.contains(&comparison_key(path))
            || self
                .ancestors
                .iter()
                .any(|ancestor| worktree_match_key(path).starts_with(&worktree_match_key(ancestor)))
    }

    fn is_t3_owned(&self, path: &Path, real: bool) -> bool {
        let (base, worktrees) = if real {
            (&self.real_base, &self.real_worktrees)
        } else {
            (&self.base, &self.worktrees)
        };
        let key = worktree_match_key(path);
        key.starts_with(&worktree_match_key(base))
            || key.starts_with(&worktree_match_key(worktrees))
            || key.contains("/.t3/worktrees/")
    }

    fn is_excluded(&self, path: &Path, real: bool) -> bool {
        self.is_scratch(path) || self.is_t3_owned(path, real)
    }

    fn expand(&self, value: &str) -> PathBuf {
        expand_home(value, &self.host.home)
    }
}

pub(super) fn scan(
    state_dir: &Path,
    host: &Host,
    projects: Result<Vec<(String, String)>, String>,
) -> Result<Value, Value> {
    let settings = super::rpc_config::effective_saved_settings(state_dir);
    let paths = Paths::new(host);
    let (raw, truncated) = collect_candidates(&settings, &paths);
    let projects = projects.map_err(
        |cause| json!({"_tag":"AgentSessionScanError","operation":"read-projects","cause":cause}),
    )?;

    let directories: Vec<PathBuf> = raw
        .iter()
        .filter_map(|candidate| {
            let expanded = paths.expand(candidate.cwd.trim());
            expanded.is_absolute().then(|| resolve(&expanded))
        })
        .collect();
    let directory_projects = resolve_directory_projects(&paths, &directories);

    struct Merged {
        path: PathBuf,
        sources: Vec<Source>,
        thread_count: usize,
        last_active_ms: i64,
        git: Value,
    }
    let mut order = Vec::new();
    let mut merged: HashMap<String, Merged> = HashMap::new();
    for candidate in &raw {
        let expanded = paths.expand(candidate.cwd.trim());
        if !expanded.is_absolute() {
            continue;
        }
        let Some(Some(project)) = directory_projects.get(&resolve(&expanded)) else {
            continue;
        };
        match merged.get_mut(&project.key) {
            None => {
                order.push(project.key.clone());
                merged.insert(
                    project.key.clone(),
                    Merged {
                        path: project.path.clone(),
                        sources: vec![candidate.source],
                        thread_count: candidate.thread_count,
                        last_active_ms: candidate.last_active_ms,
                        git: project.git.clone(),
                    },
                );
            }
            Some(existing) => {
                if !existing.sources.contains(&candidate.source) {
                    existing.sources.push(candidate.source);
                }
                existing.thread_count += candidate.thread_count;
                existing.last_active_ms = existing.last_active_ms.max(candidate.last_active_ms);
            }
        }
    }

    // Persisted roots resolve too; transcripts may reach the same folder through other symlinks.
    let mut imported: HashMap<String, (String, String)> = HashMap::new();
    for (id, root) in projects {
        let resolved = resolve(&paths.expand(&root));
        imported.insert(comparison_key(&resolved), (id.clone(), root.clone()));
        imported.insert(directory_identity(&resolved, None), (id, root));
    }

    let mut candidates: Vec<Value> = order
        .into_iter()
        .map(|key| {
            let entry = &merged[&key];
            let project = imported
                .get(&comparison_key(&entry.path))
                .or_else(|| imported.get(&key));
            let path = project
                .map(|(_, root)| root.clone())
                .unwrap_or_else(|| entry.path.to_string_lossy().into_owned());
            let title = Path::new(&path)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| path.clone());
            let mut candidate = json!({
                "path": path,
                "title": title,
                "sources": entry.sources.iter().map(|source| source.name()).collect::<Vec<_>>(),
                "threadCount": entry.thread_count,
                "lastActiveAt": iso(entry.last_active_ms),
                "alreadyImported": project.is_some(),
                "git": entry.git,
            });
            if let Some((id, _)) = project {
                candidate["projectId"] = json!(id);
            }
            candidate
        })
        .collect();
    candidates.sort_by(|left, right| {
        let (l, r) = (
            left["lastActiveAt"].as_str(),
            right["lastActiveAt"].as_str(),
        );
        r.cmp(&l)
            .then_with(|| left["path"].as_str().cmp(&right["path"].as_str()))
    });

    let mut result = json!({
        "candidates": candidates,
        "scannedAt": super::rpc_config::server_time(),
    });
    if truncated {
        result["truncated"] = json!(true);
    }
    Ok(result)
}

fn collect_candidates(settings: &Value, paths: &Paths) -> (Vec<Raw>, bool) {
    let mut raw = Vec::new();
    let mut truncated = false;
    for source in [Source::Claude, Source::Codex] {
        let mut instances: Vec<(String, Value)> = settings["providerInstances"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, instance)| instance["driver"] == source.name())
            .map(|(id, instance)| (id.clone(), instance.clone()))
            .collect();
        if settings["providerInstances"].get(source.name()).is_none() {
            instances.push((source.name().into(), json!({"driver": source.name()})));
        }
        instances.retain(|(_, instance)| super::usage::enabled(instance));
        instances.sort_by_key(|(id, _)| id != source.name());

        let mut homes: Vec<(PathBuf, String)> = Vec::new();
        let mut seen = HashSet::new();
        for (id, instance) in instances {
            let home = match source {
                Source::Claude => claude_home(&instance, paths),
                Source::Codex => codex_home(&instance, paths),
            };
            if seen.insert(directory_identity(&home, None)) {
                homes.push((home, id));
            }
        }

        let discover = |home: &(PathBuf, String), budget: i64| match source {
            Source::Claude => discover_claude(&home.0, &home.1, budget),
            Source::Codex => discover_codex(&home.0, &home.1, budget),
        };
        let shares = split_budget(MAX_DISCOVERY_OPERATIONS_PER_SOURCE, homes.len());
        let mut discovered: Vec<Discovery> = homes
            .iter()
            .zip(shares)
            .map(|(home, share)| {
                if share == 0 {
                    Discovery {
                        transcripts: Vec::new(),
                        truncated: true,
                        used: 0,
                    }
                } else {
                    discover(home, share)
                }
            })
            .collect();
        // Budget small homes left unused goes to homes that ran out, which rescan with it.
        let mut unused = MAX_DISCOVERY_OPERATIONS_PER_SOURCE
            - discovered.iter().map(|result| result.used).sum::<i64>();
        let mut starved: Vec<usize> = (0..discovered.len())
            .filter(|&index| discovered[index].truncated)
            .collect();
        while unused > 0 && !starved.is_empty() {
            for (position, &index) in starved.iter().enumerate() {
                if unused <= 0 {
                    break;
                }
                let before = discovered[index].used;
                let remaining = (starved.len() - position) as i64;
                let extra = (unused + remaining - 1) / remaining;
                discovered[index] = discover(&homes[index], before + extra);
                unused -= discovered[index].used - before;
            }
            starved.retain(|&index| discovered[index].truncated);
        }

        let mut transcripts = Vec::new();
        for result in discovered {
            truncated |= result.truncated;
            transcripts.extend(result.transcripts);
        }
        transcripts.sort_by(|left, right| {
            right
                .mtime_ms
                .cmp(&left.mtime_ms)
                .then_with(|| left.path.cmp(&right.path))
        });
        if transcripts.len() > MAX_TRANSCRIPTS_PER_SOURCE {
            truncated = true;
        }
        let mut budget = Budget {
            bytes: MAX_METADATA_BYTES_PER_SOURCE,
            operations: MAX_METADATA_OPERATIONS_PER_SOURCE,
            records: MAX_METADATA_RECORDS_PER_SOURCE,
            truncated: false,
        };
        raw.extend(group_by_cwd(
            source,
            select_round_robin(transcripts),
            &mut budget,
            paths,
        ));
        truncated |= budget.truncated;
    }
    (raw, truncated)
}

fn claude_home(instance: &Value, paths: &Paths) -> PathBuf {
    let configured = instance["config"]["homePath"].as_str().unwrap_or("").trim();
    if !configured.is_empty() {
        return resolve(&paths.expand(configured));
    }
    let environment = super::usage::instance_environment(instance, "CLAUDE_CONFIG_DIR");
    match environment
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        Some(value) => resolve(&paths.expand(value)),
        None => paths.host.home.join(".claude"),
    }
}

fn codex_home(instance: &Value, paths: &Paths) -> PathBuf {
    let config = &instance["config"];
    let configured = config["homePath"].as_str().unwrap_or("").trim();
    let shadow = config["shadowHomePath"].as_str().unwrap_or("").trim();
    let environment = super::usage::instance_environment(instance, "CODEX_HOME");
    let home = if configured.is_empty() && shadow.is_empty() {
        environment.filter(|value| !value.trim().is_empty())
    } else {
        Some(configured.to_owned())
    };
    match home.as_deref().filter(|value| !value.trim().is_empty()) {
        Some(value) => resolve(&paths.expand(value)),
        None => resolve(&paths.host.home.join(".codex")),
    }
}

fn split_budget(budget: i64, count: usize) -> Vec<i64> {
    let count = count as i64;
    (0..count)
        .map(|index| budget / count + i64::from(index < budget % count))
        .collect()
}

/// Takes transcripts from each provider instance in turn, newest first, up to the per-source cap.
fn select_round_robin(transcripts: Vec<Transcript>) -> Vec<Transcript> {
    let mut groups: Vec<(String, std::vec::IntoIter<Transcript>)> = Vec::new();
    let mut by_instance: HashMap<String, Vec<Transcript>> = HashMap::new();
    for transcript in transcripts {
        if !by_instance.contains_key(&transcript.instance) {
            groups.push((transcript.instance.clone(), Vec::new().into_iter()));
        }
        by_instance
            .entry(transcript.instance.clone())
            .or_default()
            .push(transcript);
    }
    for (instance, iterator) in &mut groups {
        *iterator = by_instance.remove(instance).unwrap_or_default().into_iter();
    }
    let mut pending: Vec<_> = groups.into_iter().map(|(_, iterator)| iterator).collect();
    let mut selected = Vec::new();
    while !pending.is_empty() && selected.len() < MAX_TRANSCRIPTS_PER_SOURCE {
        let mut next_round = Vec::new();
        for mut iterator in pending {
            if selected.len() == MAX_TRANSCRIPTS_PER_SOURCE {
                break;
            }
            if let Some(next) = iterator.next() {
                selected.push(next);
                next_round.push(iterator);
            }
        }
        pending = next_round;
    }
    selected
}

struct Discovery {
    transcripts: Vec<Transcript>,
    truncated: bool,
    used: i64,
}

struct Operations {
    remaining: i64,
    truncated: bool,
}

impl Operations {
    fn list(&mut self, directory: &Path) -> Vec<String> {
        if self.remaining <= 0 {
            self.truncated = true;
            return Vec::new();
        }
        self.remaining -= 1;
        list_directory(directory)
    }

    fn exhausted(&mut self) -> bool {
        if self.remaining <= 0 {
            self.truncated = true;
        }
        self.remaining <= 0
    }
}

fn list_directory(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn mtime_ms(metadata: &fs::Metadata) -> Option<i64> {
    let modified = metadata.modified().ok()?;
    Some(match modified.duration_since(UNIX_EPOCH) {
        Ok(after) => after.as_millis() as i64,
        Err(before) => -(before.duration().as_millis() as i64),
    })
}

fn transcript(path: PathBuf, home: &Path, instance: &str) -> Option<Transcript> {
    let metadata = fs::metadata(&path).ok().filter(fs::Metadata::is_file)?;
    Some(Transcript {
        home: home.to_path_buf(),
        mtime_ms: mtime_ms(&metadata)?,
        size: metadata.len(),
        instance: instance.to_owned(),
        project_roots: None,
        path,
    })
}

fn discover_claude(home: &Path, instance: &str, budget: i64) -> Discovery {
    let projects = home.join("projects");
    let mut operations = Operations {
        remaining: budget,
        truncated: false,
    };
    // Folder names carry no date, so the newest folders are read first and a short budget drops
    // the oldest sessions. Dating has its own allowance, apart from the reads.
    let mut dates_remaining = budget;
    let mut dated = Vec::new();
    let mut undated = Vec::new();
    for name in operations.list(&projects) {
        if dates_remaining <= 0 {
            undated.push(name);
            continue;
        }
        dates_remaining -= 1;
        let Some(metadata) = fs::metadata(projects.join(&name))
            .ok()
            .filter(fs::Metadata::is_dir)
        else {
            continue;
        };
        dated.push((mtime_ms(&metadata).unwrap_or(0), name));
    }
    dated.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    let mut transcripts = Vec::new();
    'folders: for name in dated.into_iter().map(|(_, name)| name).chain(undated) {
        if operations.exhausted() {
            break;
        }
        let directory = projects.join(name);
        for entry in operations.list(&directory) {
            if !entry.ends_with(".jsonl") {
                continue;
            }
            if operations.exhausted() {
                break 'folders;
            }
            operations.remaining -= 1;
            transcripts.extend(transcript(directory.join(entry), home, instance));
        }
    }
    Discovery {
        transcripts,
        truncated: operations.truncated,
        used: budget - operations.remaining,
    }
}

fn is_compressed(path: &Path) -> bool {
    path.to_string_lossy().ends_with(".jsonl.zst")
}

fn sorted_descending(mut names: Vec<String>) -> Vec<String> {
    names.sort();
    names.reverse();
    names
}

fn discover_codex(home: &Path, instance: &str, budget: i64) -> Discovery {
    let sessions = home.join("sessions");
    let mut operations = Operations {
        remaining: budget,
        truncated: false,
    };
    let mut transcripts = Vec::new();
    for year in sorted_descending(operations.list(&sessions)) {
        if operations.exhausted() {
            break;
        }
        for month in sorted_descending(operations.list(&sessions.join(&year))) {
            if operations.exhausted() {
                break;
            }
            for day in sorted_descending(operations.list(&sessions.join(&year).join(&month))) {
                if operations.exhausted() {
                    break;
                }
                let directory = sessions.join(&year).join(&month).join(day);
                for entry in sorted_descending(operations.list(&directory)) {
                    if !entry.starts_with("rollout-")
                        || !(entry.ends_with(".jsonl") || entry.ends_with(".jsonl.zst"))
                    {
                        continue;
                    }
                    if operations.exhausted() {
                        break;
                    }
                    operations.remaining -= 1;
                    transcripts.extend(transcript(directory.join(entry), home, instance));
                }
            }
        }
    }
    let roots = codex_project_roots(home);
    for transcript in &mut transcripts {
        transcript.project_roots =
            codex_thread_id(&transcript.path).and_then(|id| roots.get(&id).cloned());
    }
    Discovery {
        transcripts,
        truncated: operations.truncated,
        used: budget - operations.remaining,
    }
}

fn codex_rollout_captures(path: &Path) -> Option<(String, Option<String>)> {
    static PATTERN: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let pattern = PATTERN.get_or_init(|| {
        let id = "[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}";
        regex::Regex::new(&format!(r"(?i)-({id})(?:_({id}))?\.jsonl(?:\.zst)?$")).unwrap()
    });
    let path = path.to_string_lossy();
    pattern.captures(&path).map(|captures| {
        (
            captures[1].to_owned(),
            captures.get(2).map(|rollout| rollout.as_str().to_owned()),
        )
    })
}

fn codex_thread_id(path: &Path) -> Option<String> {
    codex_rollout_captures(path).map(|(thread, _)| thread)
}

/// Original rollouts end in their thread ID, rewound ones in `<thread ID>_<rollout ID>`.
fn codex_rollout_id(path: &Path) -> Option<String> {
    codex_rollout_captures(path).map(|(thread, rollout)| rollout.unwrap_or(thread))
}

/// Codex records a chat's project only in its state database; moving a chat leaves the rollout cwd.
fn codex_project_roots(home: &Path) -> HashMap<String, Vec<String>> {
    let read = || -> rusqlite::Result<HashMap<String, Vec<String>>> {
        let db = rusqlite::Connection::open_with_flags(
            home.join("state_5.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_millis(100))?;
        let mut statement = db.prepare(
            "SELECT threads.id AS id, project_roots.path AS path
             FROM threads JOIN project_roots ON project_roots.project_id = threads.project_id
             ORDER BY threads.rowid DESC, project_roots.position LIMIT ?1",
        )?;
        let mut roots: HashMap<String, Vec<String>> = HashMap::new();
        let mut rows = statement.query([MAX_CODEX_PROJECT_ROOT_ROWS])?;
        while let Some(row) = rows.next()? {
            let (Ok(id), Ok(root)) = (row.get::<_, String>(0), row.get::<_, String>(1)) else {
                continue;
            };
            if !root.trim().is_empty() {
                roots.entry(id).or_default().push(root);
            }
        }
        Ok(roots)
    };
    read().unwrap_or_default()
}

fn group_by_cwd(
    source: Source,
    transcripts: Vec<Transcript>,
    budget: &mut Budget,
    paths: &Paths,
) -> Vec<Raw> {
    let mut order = Vec::new();
    let mut groups: HashMap<(String, String), Raw> = HashMap::new();
    for transcript in transcripts {
        let Some(cwd) = read_cwd(source, &transcript, budget) else {
            continue;
        };
        let cwd = project_cwd(cwd, transcript.project_roots.as_deref(), paths);
        let key = (transcript.instance.clone(), cwd.clone());
        match groups.get_mut(&key) {
            Some(group) => {
                group.last_active_ms = group.last_active_ms.max(transcript.mtime_ms);
                group.thread_count += 1;
                group.transcripts.push(transcript);
            }
            None => {
                order.push(key.clone());
                groups.insert(
                    key,
                    Raw {
                        cwd,
                        source,
                        instance: transcript.instance.clone(),
                        last_active_ms: transcript.mtime_ms,
                        transcripts: vec![transcript],
                        thread_count: 1,
                    },
                );
            }
        }
    }
    order
        .into_iter()
        .filter_map(|key| groups.remove(&key))
        .collect()
}

/// Only chats left in a scratch folder, such as Codex's, take their project's root.
fn project_cwd(cwd: String, roots: Option<&[String]>, paths: &Paths) -> String {
    let Some(first) = roots.and_then(<[String]>::first) else {
        return cwd;
    };
    let resolved = resolve(&paths.expand(cwd.trim()));
    if !paths.is_scratch(&resolved) || paths.is_t3_owned(&resolved, false) {
        return cwd;
    }
    if paths.is_t3_owned(&real_path(&resolved), true) {
        cwd
    } else {
        first.clone()
    }
}

/// The first cwd a transcript names, or none when it names none within the read budget.
fn read_cwd(source: Source, transcript: &Transcript, budget: &mut Budget) -> Option<String> {
    if transcript.size == 0 {
        return None;
    }
    if budget.bytes == 0 || budget.operations < 2 || budget.records == 0 {
        budget.truncated = true;
        return None;
    }
    budget.operations -= 1;
    let file = fs::File::open(&transcript.path).ok()?;
    let compressed = is_compressed(&transcript.path);
    let mut reader: Box<dyn Read> = if compressed {
        Box::new(zstd::stream::read::Decoder::new(file).ok()?)
    } else {
        Box::new(file)
    };
    let size = if compressed {
        u64::MAX
    } else {
        transcript.size
    };
    let mut record = RecordReader::new(source);
    let mut records_read = 0;
    let mut reserve = |budget: &mut Budget| {
        if records_read == MAX_METADATA_RECORDS_PER_TRANSCRIPT || budget.records == 0 {
            budget.truncated = true;
            return false;
        }
        records_read += 1;
        budget.records -= 1;
        true
    };

    let max_bytes = MAX_TRANSCRIPT_SCAN_BYTES.min(size);
    let mut bytes_read = 0;
    let mut chunk = vec![0; METADATA_READ_BYTES as usize];
    while bytes_read < max_bytes {
        if budget.bytes == 0 || budget.operations == 0 {
            budget.truncated = true;
            return None;
        }
        let read_size = METADATA_READ_BYTES
            .min(max_bytes - bytes_read)
            .min(budget.bytes);
        budget.operations -= 1;
        budget.bytes -= read_size;
        let got = reader.read(&mut chunk[..read_size as usize]).ok()?;
        if got == 0 {
            return (record.started && reserve(budget))
                .then(|| record.finish())
                .flatten()
                .flatten();
        }
        bytes_read += got as u64;
        let mut start = 0;
        while start < got {
            let newline = memchr::memchr(b'\n', &chunk[start..got]).map(|index| start + index);
            let end = newline.unwrap_or(got);
            if end > start
                && let Some(cwd) = record.write(&chunk[start..end])
            {
                return reserve(budget).then_some(cwd);
            }
            let Some(newline) = newline else { break };
            if !reserve(budget) {
                return None;
            }
            if let Some(cwd) = record.finish() {
                return cwd;
            }
            start = newline + 1;
        }
    }
    if bytes_read < size {
        budget.truncated = true;
        return None;
    }
    (record.started && reserve(budget))
        .then(|| record.finish())
        .flatten()
        .flatten()
}

/// One JSONL record. Claude writes `cwd` before its message, so a top-level `cwd` string is taken
/// as soon as it ends rather than after a record that may carry a large image.
struct RecordReader {
    source: Source,
    line: Vec<u8>,
    started: bool,
    top: TopLevelStrings,
}

impl RecordReader {
    fn new(source: Source) -> Self {
        RecordReader {
            source,
            line: Vec::new(),
            started: false,
            top: TopLevelStrings::default(),
        }
    }

    fn write(&mut self, bytes: &[u8]) -> Option<String> {
        self.started = true;
        self.line.extend_from_slice(bytes);
        self.top.feed(bytes)
    }

    /// None when the record names no cwd; Some(None) when it rules the transcript out.
    fn finish(&mut self) -> Option<Option<String>> {
        let line = std::mem::take(&mut self.line);
        *self = RecordReader::new(self.source);
        let value: Value = serde_json::from_str(&String::from_utf8_lossy(&line)).ok()?;
        extract_cwd(&value, self.source)
    }
}

fn extract_cwd(record: &Value, source: Source) -> Option<Option<String>> {
    let record = record.as_object()?;
    fn non_empty(value: &Value) -> Option<&str> {
        value.as_str().filter(|text| !text.trim().is_empty())
    }
    if let Some(cwd) = record.get("cwd").and_then(non_empty) {
        return Some(Some(cwd.to_owned()));
    }
    let payload = record.get("payload")?.as_object()?;
    if source == Source::Codex
        && record.get("type").and_then(Value::as_str) == Some("session_meta")
        && payload
            .get("source")
            .and_then(Value::as_object)
            .is_some_and(|origin| {
                origin.contains_key("subagent") || origin.contains_key("subAgent")
            })
    {
        return Some(None);
    }
    payload
        .get("cwd")
        .and_then(non_empty)
        .map(|cwd| Some(cwd.to_owned()))
}

/// Reports a top-level `"cwd"` string value of a JSON object as soon as its closing quote arrives.
#[derive(Default)]
struct TopLevelStrings {
    depth: usize,
    object: bool,
    in_string: bool,
    escaped: bool,
    after_colon: bool,
    capture: Option<Vec<u8>>,
    key: Option<String>,
    found: bool,
}

impl TopLevelStrings {
    fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        for &byte in bytes {
            if self.in_string {
                if let Some(capture) = &mut self.capture {
                    capture.push(byte);
                }
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                    if let Some(mut raw) = self.capture.take() {
                        raw.insert(0, b'"');
                        let text: Option<String> = serde_json::from_slice(&raw).ok();
                        if self.after_colon {
                            if self.key.as_deref() == Some("cwd")
                                && !self.found
                                && let Some(text) = text.filter(|text| !text.trim().is_empty())
                            {
                                self.found = true;
                                return Some(text);
                            }
                        } else {
                            self.key = text;
                        }
                    }
                }
                continue;
            }
            match byte {
                b'"' => {
                    self.in_string = true;
                    if self.depth == 1 && self.object {
                        self.capture = Some(Vec::new());
                    }
                }
                b'{' | b'[' => {
                    if self.depth == 0 {
                        self.object = byte == b'{';
                    }
                    self.depth += 1;
                }
                b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                b':' if self.depth == 1 => self.after_colon = true,
                b',' if self.depth == 1 => {
                    self.after_colon = false;
                    self.key = None;
                }
                _ => {}
            }
        }
        None
    }
}

struct Project {
    key: String,
    path: PathBuf,
    git: Value,
    worktree_git_dir: Option<PathBuf>,
}

/// Maps each folder to the project it counts toward: a linked worktree counts toward its checkout.
fn resolve_directory_projects(
    paths: &Paths,
    directories: &[PathBuf],
) -> HashMap<PathBuf, Option<Project>> {
    let mut stats: Vec<(PathBuf, Option<fs::Metadata>)> = Vec::new();
    let mut seen = HashSet::new();
    for directory in directories {
        if seen.insert(directory.clone()) {
            stats.push((directory.clone(), project_directory_stats(paths, directory)));
        }
    }
    let identities = read_git_identities(
        &stats
            .iter()
            .filter(|(_, metadata)| metadata.is_some())
            .map(|(directory, _)| directory.clone())
            .collect::<Vec<_>>(),
    );
    stats
        .into_iter()
        .map(|(directory, metadata)| {
            let project = match (metadata, identities.get(&directory)) {
                (Some(metadata), Some(GitIdentity::Repository(git))) => Some(Project {
                    key: directory_identity(&directory, Some(&metadata)),
                    path: directory.clone(),
                    git: git.clone(),
                    worktree_git_dir: None,
                }),
                (Some(metadata), Some(GitIdentity::NotGit)) => Some(Project {
                    key: directory_identity(&directory, Some(&metadata)),
                    path: directory.clone(),
                    git: Value::Null,
                    worktree_git_dir: None,
                }),
                (Some(_), Some(GitIdentity::Worktree { main, git, git_dir })) => {
                    main.as_ref().and_then(|main| {
                        let metadata = project_directory_stats(paths, main)?;
                        Some(Project {
                            key: directory_identity(main, Some(&metadata)),
                            path: main.clone(),
                            git: git.clone(),
                            worktree_git_dir: Some(git_dir.clone()),
                        })
                    })
                }
                _ => None,
            };
            (directory, project)
        })
        .collect()
}

/// A folder that may be offered as a project, or none when it is missing or excluded.
fn project_directory_stats(paths: &Paths, directory: &Path) -> Option<fs::Metadata> {
    if paths.is_excluded(directory, false) {
        return None;
    }
    let metadata = fs::metadata(directory).ok().filter(fs::Metadata::is_dir)?;
    // Symlinks can disguise excluded worktree paths; their targets are checked too.
    (!paths.is_excluded(&real_path(directory), true)).then_some(metadata)
}

enum GitIdentity {
    Repository(Value),
    Worktree {
        main: Option<PathBuf>,
        git: Value,
        git_dir: PathBuf,
    },
    NotGit,
}

/// Reads every folder's git identity in three phases of concurrent reads.
fn read_git_identities(directories: &[PathBuf]) -> HashMap<PathBuf, GitIdentity> {
    let mut identities = HashMap::new();
    let mut repositories: Vec<(PathBuf, PathBuf, bool)> = Vec::new();
    let mut pointers = Vec::new();
    for directory in directories {
        let git = directory.join(".git");
        match fs::metadata(&git) {
            Err(_) => {
                identities.insert(directory.clone(), GitIdentity::NotGit);
            }
            Ok(metadata) if metadata.is_dir() => repositories.push((directory.clone(), git, false)),
            Ok(_) => pointers.push((directory.clone(), git)),
        }
    }

    let texts = read_git_files(pointers.iter().map(|(_, git)| git.clone()).collect());
    let mut linked = Vec::new();
    for (directory, git) in pointers {
        let target = texts
            .get(&git)
            .and_then(|text| text.strip_prefix("gitdir: "))
            .map(|target| target.trim_end_matches(['\r', '\n']))
            .filter(|target| !target.is_empty());
        let Some(target) = target else {
            identities.insert(directory, GitIdentity::NotGit);
            continue;
        };
        let git_dir = resolve(&directory.join(target));
        let parent_name = git_dir.parent().and_then(Path::file_name);
        if parent_name.is_some_and(|name| name == "worktrees") {
            linked.push((directory, git_dir));
        } else {
            repositories.push((directory, git_dir, false));
        }
    }

    let texts = read_git_files(
        linked
            .iter()
            .map(|(_, git)| git.join("commondir"))
            .collect(),
    );
    let mut worktree_git_dirs = HashMap::new();
    for (directory, git_dir) in linked {
        let common = texts
            .get(&git_dir.join("commondir"))
            .map_or("", |text| text.trim());
        if common.is_empty() {
            identities.insert(
                directory,
                GitIdentity::Worktree {
                    main: None,
                    git: Value::Null,
                    git_dir,
                },
            );
        } else {
            let common_dir = resolve(&git_dir.join(common));
            worktree_git_dirs.insert(directory.clone(), git_dir);
            repositories.push((directory, common_dir, true));
        }
    }

    let texts = read_git_files(
        repositories
            .iter()
            .map(|(_, git, _)| git.join("config"))
            .collect(),
    );
    for (directory, git_dir, linked) in repositories {
        let config = texts
            .get(&git_dir.join("config"))
            .map_or("", String::as_str);
        let origin = origin_url_from_git_config(config);
        let git = json!({
            "remoteKey": origin.as_deref().map(normalize_git_remote_url),
            "repository": origin.as_deref().and_then(repository_path_from_remote_url),
        });
        // Bare repositories have no main checkout, so their linked worktrees stand alone.
        if linked && !is_bare_git_config(config) {
            // Only a common dir named .git sits inside its main checkout, and an unreadable
            // config cannot rule out a bare repository.
            let main = (!config.is_empty()
                && git_dir.file_name().is_some_and(|name| name == ".git"))
            .then(|| git_dir.parent().map(Path::to_path_buf))
            .flatten();
            let git_dir = worktree_git_dirs.remove(&directory).unwrap_or(git_dir);
            identities.insert(directory, GitIdentity::Worktree { main, git, git_dir });
        } else {
            identities.insert(directory, GitIdentity::Repository(git));
        }
    }
    identities
}

static BLOCKED_GIT_FILES: Mutex<Vec<(PathBuf, Instant)>> = Mutex::new(Vec::new());

/// Reads small git files, "" when missing or unreadable. Outside Windows, opening a file under
/// macOS privacy protection or a FIFO can block forever, so each read gets a deadline and a path
/// that outlived it is skipped for a while.
fn read_git_files(files: Vec<PathBuf>) -> HashMap<PathBuf, String> {
    let read = |path: &Path| -> String {
        fs::File::open(path)
            .and_then(|file| {
                let mut text = String::new();
                file.take(MAX_GIT_FILE_BYTES)
                    .read_to_string(&mut text)
                    .map(|_| text)
            })
            .unwrap_or_default()
    };
    let mut unique = Vec::new();
    for file in files {
        if !unique.contains(&file) {
            unique.push(file);
        }
    }
    if cfg!(windows) {
        return unique
            .into_iter()
            .map(|file| (file.clone(), read(&file)))
            .collect();
    }
    let now = Instant::now();
    let mut contents = HashMap::new();
    for batch in unique.chunks(GIT_FILE_READ_CONCURRENCY) {
        let (sender, receiver) = mpsc::channel();
        let mut pending = HashSet::new();
        for file in batch {
            let blocked = BLOCKED_GIT_FILES.lock().unwrap_or_else(|e| e.into_inner());
            if blocked
                .iter()
                .any(|(path, until)| path == file && *until > now)
            {
                contents.insert(file.clone(), String::new());
                continue;
            }
            drop(blocked);
            pending.insert(file.clone());
            let sender = sender.clone();
            let file = file.clone();
            std::thread::spawn(move || {
                let text = read(&file);
                let _ = sender.send((file, text));
            });
        }
        let deadline = Instant::now() + GIT_FILE_READ_DEADLINE;
        while !pending.is_empty() {
            let Ok((file, text)) =
                receiver.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            else {
                break;
            };
            pending.remove(&file);
            contents.insert(file, text);
        }
        let mut blocked = BLOCKED_GIT_FILES.lock().unwrap_or_else(|e| e.into_inner());
        blocked.retain(|(path, until)| *until > now && !pending.contains(path));
        for file in pending {
            if blocked.len() >= MAX_BLOCKED_GIT_FILE_PATHS {
                blocked.remove(0);
            }
            blocked.push((file.clone(), now + BLOCKED_GIT_FILE_RETRY));
            contents.insert(file, String::new());
        }
    }
    contents
}

fn directory_identity(path: &Path, known: Option<&fs::Metadata>) -> String {
    let resolved = resolve(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = known.cloned().or_else(|| fs::metadata(&resolved).ok());
        if let Some(metadata) = metadata.filter(|metadata| metadata.ino() > 0) {
            return format!("inode:{}:{}", metadata.dev(), metadata.ino());
        }
    }
    #[cfg(not(unix))]
    let _ = known;
    format!("path:{}", comparison_key(&real_path(&resolved)))
}

fn real_path(path: &Path) -> PathBuf {
    if fs::metadata(path).is_err() {
        return path.to_path_buf();
    }
    super::usage::canonical_root(path.to_path_buf())
}

/// Node's `path.resolve`: absolute, with `.` and `..` folded away.
fn resolve(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

fn expand_home(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        home.to_path_buf()
    } else if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        home.join(rest)
    } else {
        PathBuf::from(value)
    }
}

/// Node's `normalizeProjectPathForComparison`: Windows paths compare case-insensitively.
fn comparison_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    let text = text.trim();
    let bytes = text.as_bytes();
    let drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2).is_none_or(|byte| matches!(byte, b'/' | b'\\'));
    let root = text == "/" || text == "\\" || (drive && text.len() == 3);
    let mut trimmed = if root {
        text.to_owned()
    } else if text.starts_with('/') {
        text.trim_end_matches('/').to_owned()
    } else {
        text.trim_end_matches(['/', '\\']).to_owned()
    };
    if trimmed.is_empty() {
        trimmed = text.to_owned();
    }
    if trimmed.len() == 2 && drive {
        trimmed.push('\\');
    }
    if drive || trimmed.starts_with("\\\\") {
        trimmed.replace('/', "\\").to_lowercase()
    } else {
        trimmed
    }
}

fn worktree_match_key(path: &Path) -> String {
    let key = format!("{}/", path.to_string_lossy().replace('\\', "/"));
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

fn iso(ms: i64) -> Value {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|time| json!(time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)))
        .unwrap_or(Value::Null)
}

fn git_config_lines(text: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut pending = String::new();
    let mut quoted = false;
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let mut continued = false;
        if line.ends_with('\\') || !pending.is_empty() {
            let mut chars = line.chars();
            while let Some(c) = chars.next() {
                match c {
                    '"' => quoted = !quoted,
                    '#' | ';' if !quoted => break,
                    '\\' => {
                        continued = chars.next().is_none();
                    }
                    _ => {}
                }
            }
        }
        if continued {
            pending.push_str(&line[..line.len() - 1]);
            continue;
        }
        if !quoted {
            lines.push(format!("{pending}{line}"));
        }
        pending.clear();
        quoted = false;
    }
    if !pending.is_empty() && !quoted {
        lines.push(pending);
    }
    lines
}

fn trim_git(value: &str) -> &str {
    value.trim_matches([' ', '\t', '\n', '\r', '\x0c', '\x0b'])
}

fn git_config_value(raw: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
            continue;
        }
        if c == '"' {
            quoted = !quoted;
            continue;
        }
        if !quoted && (c == '#' || c == ';') {
            break;
        }
        out.push(c);
    }
    trim_git(&out).to_owned()
}

fn origin_url_from_git_config(text: &str) -> Option<String> {
    static HEADER: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    static URL: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let header = HEADER.get_or_init(|| {
        regex::Regex::new(r#"(?is)^\[\s*remote(?:\s+"((?:\\.|[^"\\])+)"|\.([^\]\s]+))\s*\](.*)$"#)
            .unwrap()
    });
    let url = URL.get_or_init(|| regex::Regex::new(r"(?is)^url\s*=\s*(.*)$").unwrap());
    let unescape = regex::Regex::new(r"\\(.)").unwrap();
    let mut section: Option<String> = None;
    let mut origin = None;
    let mut first = None;
    for raw in git_config_lines(text) {
        let mut line = trim_git(&raw).to_owned();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(captures) = header.captures(&line) {
            section = captures
                .get(1)
                .map(|quoted| unescape.replace_all(quoted.as_str(), "$1").into_owned())
                .or_else(|| captures.get(2).map(|dotted| dotted.as_str().to_lowercase()));
            line = trim_git(&captures[3]).to_owned();
        } else if line.starts_with('[') {
            section = None;
            continue;
        }
        let Some(section) = &section else { continue };
        let Some(captures) = url.captures(&line) else {
            continue;
        };
        let value = git_config_value(&captures[1]);
        if value.is_empty() {
            continue;
        }
        if section == "origin" {
            origin.get_or_insert(value);
        } else {
            first.get_or_insert(value);
        }
    }
    origin.or(first)
}

fn is_bare_git_config(text: &str) -> bool {
    let header = regex::Regex::new(r"^\[\s*([^\]]*?)\s*\](.*)$").unwrap();
    let bare_line = regex::Regex::new(r"(?i)^bare\s*(?:=(.*)|[#;].*)?$").unwrap();
    let mut in_core = false;
    let mut bare = false;
    for raw in git_config_lines(text) {
        let mut line = raw.trim().to_owned();
        if let Some(captures) = header.captures(&line) {
            in_core = captures[1].to_lowercase() == "core";
            line = captures[2].trim().to_owned();
        }
        if !in_core {
            continue;
        }
        let Some(captures) = bare_line.captures(&line) else {
            continue;
        };
        let value = captures.get(1).map_or_else(
            || "true".to_owned(),
            |value| git_config_value(value.as_str()).to_lowercase(),
        );
        bare = is_true_git_value(&value);
    }
    bare
}

fn is_true_git_value(value: &str) -> bool {
    if matches!(value, "true" | "yes" | "on") {
        return true;
    }
    let pattern = regex::Regex::new(r"^([+-]?)(0x[0-9a-f]+|0[0-7]*|[1-9][0-9]*)([kmg]?)$").unwrap();
    let Some(captures) = pattern.captures(value) else {
        return false;
    };
    let digits = &captures[2];
    let magnitude = if let Some(hex) = digits.strip_prefix("0x") {
        i128::from_str_radix(hex, 16)
    } else if digits.starts_with('0') {
        i128::from_str_radix(digits, 8)
    } else {
        digits.parse()
    };
    let Ok(magnitude) = magnitude else {
        return false;
    };
    let scale = match &captures[3] {
        "k" => 1024,
        "m" => 1024 * 1024,
        "g" => 1024 * 1024 * 1024,
        _ => 1,
    };
    let number = magnitude * scale * if &captures[1] == "-" { -1 } else { 1 };
    number != 0 && (i128::from(i32::MIN)..=i128::from(i32::MAX)).contains(&number)
}

fn strip_git_suffix(path: &str) -> String {
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".git") {
        path[..path.len() - 4].to_owned()
    } else {
        path.to_owned()
    }
}

fn lower_case_remote(value: &str, drop_suffix: bool) -> String {
    let trimmed = value.trim().trim_end_matches('/');
    let path = if drop_suffix {
        strip_git_suffix(trimmed)
    } else {
        trimmed.to_owned()
    };
    path.to_lowercase()
}

/// Node's `parseGitRemoteRepository`: host and repository path, lower case, without `.git`.
fn parse_git_remote_repository(value: &str) -> Option<(String, String)> {
    let normalized = lower_case_remote(value, false);
    let scheme = regex::Regex::new(r"(?i)^(?:ssh|https?|git)://").unwrap();
    if scheme.is_match(&normalized) {
        let url = url::Url::parse(&value.trim().to_lowercase()).ok()?;
        let path = crate::forge_urls::canonical_repository_path(url.path().trim_end_matches('/'));
        let segments: Vec<_> = path
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect();
        if let Some(host) = url.host_str().filter(|host| !host.is_empty())
            && segments.len() > 1
        {
            return Some((
                host.to_owned(),
                strip_git_suffix(&segments.join("/"))
                    .trim_end_matches('/')
                    .to_owned(),
            ));
        }
    }
    let drive = regex::Regex::new(r"(?i)^[a-z]:").unwrap();
    if drive.is_match(&normalized) {
        return None;
    }
    let scp = regex::Regex::new(
        r"(?i)^(?:[^-@/\\:\s][^/\\:\s]*@)?(\[[0-9a-f:.]+\]|[^@:/\\\s\[\]]+):/?((?:[^/\s]| )+(?:/+(?:[^/\s]| )+)+)$",
    )
    .unwrap();
    let captures = scp.captures(&normalized)?;
    let host = captures[1].to_owned();
    let slashes = regex::Regex::new("/+").unwrap();
    let path = strip_git_suffix(&crate::forge_urls::canonical_repository_path(
        &slashes.replace_all(&captures[2], "/"),
    ))
    .trim_end_matches('/')
    .to_owned();
    if !host.starts_with('[') {
        return Some((host, path));
    }
    let host = url::Url::parse(&format!("ssh://{host}"))
        .ok()?
        .host_str()?
        .to_owned();
    Some((host, path))
}

/// Node's `normalizeGitRemoteUrl`, without the per-host spellings its source control registry adds.
fn normalize_git_remote_url(value: &str) -> String {
    if let Some((host, path)) = parse_git_remote_repository(value) {
        return format!("{host}/{path}");
    }
    let remote = lower_case_remote(value, true);
    let url = regex::Regex::new(r"^([a-z][a-z0-9+.-]*)://(?:([^/?#]*)@)?([^?#]*)").unwrap();
    let Some(captures) = url.captures(&remote) else {
        return remote;
    };
    let scheme = &captures[1];
    let userinfo = captures.get(2).map_or("", |user| user.as_str());
    let user = userinfo.split(':').next().unwrap_or("");
    let rest = &captures[3];
    let login = if scheme == "ssh" && !user.is_empty() {
        format!("{user}@")
    } else {
        String::new()
    };
    lower_case_remote(&format!("{scheme}://{login}{rest}"), true)
}

/// Node's `RepositoryIdentityResolver` for the common case: the `upstream` or `origin` fetch
/// remote, else the first by name. It omits `gh repo set-default`, `insteadOf` and SSH aliases.
pub(crate) fn repository_identity(cwd: &std::path::Path) -> Option<Value> {
    let git = |dir: &std::path::Path, args: &[&str]| {
        let mut command = std::process::Command::new("git");
        command.current_dir(dir).args(args).env_remove("GIT_DIR").env_remove("GIT_WORK_TREE");
        let output = command.output().ok()?;
        output.status.success().then(|| String::from_utf8_lossy(&output.stdout).into_owned())
    };
    let root = git(cwd, &["rev-parse", "--show-toplevel"])?.trim().to_owned();
    let listed = git(cwd, &["remote", "-v"])?;
    let mut remotes = std::collections::BTreeMap::new();
    for line in listed.lines() {
        let Some((name, rest)) = line.split_once('\t') else {
            continue;
        };
        let Some(url) = rest.split(" (fetch)").next().filter(|url| url.len() < rest.len()) else {
            continue;
        };
        // A path or `file:` remote names no repository another machine shares.
        if url.starts_with("file:") || !url.contains(':') || std::path::Path::new(url).exists() {
            continue;
        }
        let clean = match url::Url::parse(url) {
            Ok(mut parsed) if parsed.has_host() && parsed.scheme().starts_with("http") => {
                let _ = parsed.set_username("");
                let _ = parsed.set_password(None);
                parsed.to_string()
            }
            _ => url.to_owned(),
        };
        remotes.insert(name.to_owned(), clean);
    }
    let (name, url) = ["upstream", "origin"]
        .iter()
        .find_map(|name| remotes.get_key_value(*name))
        .or_else(|| remotes.iter().next())?;
    Some(json!({"canonicalKey":normalize_git_remote_url(url),"rootPath":root,
        "locator":{"source":"git-remote","remoteName":name,"remoteUrl":url}}))
}

fn repository_path_from_remote_url(url: &str) -> Option<String> {
    let remote = url.trim();
    let scheme = regex::Regex::new(r"(?i)^(?:ssh|https?|git)://").unwrap();
    let trimmed = if scheme.is_match(remote) {
        remote.split(['?', '#']).next().unwrap_or("")
    } else {
        remote
    };
    if trimmed.is_empty() {
        return None;
    }
    let pattern = fancy_regex::Regex::new(
        r"(?i)^(?:[^@/:\s]+@[^:/\s]+:/?|[^@:/\\\s]{2,}:(?!:)/?|(?:ssh|https?|git)://[^/]+/)((?:[^/\s]+/)+[^/\s]+?)(?:\.git)?/?$",
    )
    .unwrap();
    let captures = pattern.captures(trimmed).ok()??;
    let path = captures.get(1)?.as_str().trim();
    (!path.is_empty()).then(|| path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(root: &Path) -> Host {
        Host {
            home: root.join("home"),
            temp: root.join("tmp"),
            base: root.join("t3"),
        }
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn git_repo(dir: &Path, origin: &str) {
        write(
            &dir.join(".git").join("config"),
            &format!("[core]\n\tbare = false\n[remote \"origin\"]\n\turl = {origin}\n"),
        );
    }

    #[test]
    fn scan_groups_claude_and_codex_sessions_by_project() {
        let root = tempfile::tempdir().unwrap();
        let root = &super::super::usage::canonical_root(root.path().to_path_buf());
        let host = host(root);
        let state = host.base.join("userdata");
        fs::create_dir_all(&state).unwrap();
        let app = root.join("code").join("app");
        let tool = root.join("code").join("tool");
        git_repo(&app, "git@github.com:Acme/App.git");
        fs::create_dir_all(&tool).unwrap();
        // A linked worktree counts toward its main checkout.
        let linked = root.join("code").join("app-feature");
        let worktree_meta = app.join(".git").join("worktrees").join("feature");
        write(
            &linked.join(".git"),
            &format!("gitdir: {}\n", worktree_meta.display()),
        );
        write(&worktree_meta.join("commondir"), "../..\n");

        let claude = host.home.join(".claude").join("projects");
        let message = "x".repeat(20_000);
        write(
            &claude.join("-app").join("a.jsonl"),
            &format!(
                "{{\"type\":\"user\",\"cwd\":{},\"message\":{{\"content\":\"{message}\"}}}}\n",
                json!(app)
            ),
        );
        write(
            &claude.join("-app").join("b.jsonl"),
            &format!("{{\"type\":\"summary\"}}\n{{\"cwd\":{}}}\n", json!(linked)),
        );
        // Sessions in T3's own folders and in the home folder are not offered.
        write(
            &claude.join("-t3").join("c.jsonl"),
            &format!(
                "{{\"cwd\":{}}}\n",
                json!(host.base.join("worktrees").join("x"))
            ),
        );
        write(
            &claude.join("-home").join("d.jsonl"),
            &format!("{{\"cwd\":{}}}\n", json!(host.home)),
        );

        let codex = host
            .home
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("12")
            .join("01");
        let id = "0198a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        write(
            &codex.join(format!("rollout-2026-12-01T00-00-00-{id}.jsonl")),
            &format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{}}}}}\n",
                json!(tool)
            ),
        );
        write(
            &codex.join("rollout-2026-12-01T00-00-01-1198a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b.jsonl"),
            &format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{},\"source\":{{\"subagent\":\"review\"}}}}}}\n",
                json!(app)
            ),
        );

        let projects = vec![("project-1".to_owned(), tool.to_string_lossy().into_owned())];
        let result = scan(&state, &host, Ok(projects)).unwrap();
        let candidates = result["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{result:#}");
        let app_candidate = candidates.iter().find(|c| c["title"] == "app").unwrap();
        assert_eq!(app_candidate["path"], json!(app));
        assert_eq!(app_candidate["sources"], json!(["claudeAgent"]));
        assert_eq!(app_candidate["threadCount"], 2);
        assert_eq!(app_candidate["alreadyImported"], false);
        assert_eq!(
            app_candidate["git"],
            json!({"remoteKey":"github.com/acme/app","repository":"Acme/App"})
        );
        let tool_candidate = candidates.iter().find(|c| c["title"] == "tool").unwrap();
        assert_eq!(tool_candidate["sources"], json!(["codex"]));
        assert_eq!(tool_candidate["projectId"], "project-1");
        assert_eq!(tool_candidate["alreadyImported"], true);
        assert_eq!(tool_candidate["git"], Value::Null);
        assert!(result.get("truncated").is_none());
    }

    #[test]
    fn codex_chats_in_scratch_folders_take_their_project_root() {
        let root = tempfile::tempdir().unwrap();
        let root = &super::super::usage::canonical_root(root.path().to_path_buf());
        let host = host(root);
        let project = root.join("code").join("moved");
        fs::create_dir_all(&project).unwrap();
        let codex_home = host.home.join(".codex");
        let id = "0198a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        fs::create_dir_all(codex_home.join("sessions/2026/12/01")).unwrap();
        let compressed = zstd::encode_all(
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{}}}}}\n",
                json!(host.home.join("Downloads"))
            )
            .as_bytes(),
            0,
        )
        .unwrap();
        fs::write(
            codex_home
                .join("sessions/2026/12/01")
                .join(format!("rollout-x-{id}.jsonl.zst")),
            compressed,
        )
        .unwrap();
        let db = rusqlite::Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        db.execute_batch(&format!(
            "CREATE TABLE threads(id TEXT, project_id TEXT);
             CREATE TABLE project_roots(project_id TEXT, path TEXT, position INTEGER);
             INSERT INTO threads VALUES ('{id}', 'p');
             INSERT INTO project_roots VALUES ('p', '{}', 0);",
            project.display()
        ))
        .unwrap();
        drop(db);

        let state = host.base.join("userdata");
        fs::create_dir_all(&state).unwrap();
        let result = scan(&state, &host, Ok(Vec::new())).unwrap();
        let candidates = result["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1, "{result:#}");
        assert_eq!(candidates[0]["path"], json!(project));
    }

    #[test]
    fn top_level_cwd_is_read_before_the_record_ends() {
        let mut reader = RecordReader::new(Source::Claude);
        assert_eq!(
            reader.write(br#"{"type":"user","message":{"cwd":"/nested"},"cwd":"/a\"b""#),
            Some("/a\"b".into())
        );
        let mut reader = RecordReader::new(Source::Codex);
        assert_eq!(reader.write(br#"{"payload":{"cwd":"/p"}"#), None);
    }

    #[test]
    fn git_remotes_normalize_like_node() {
        assert_eq!(
            normalize_git_remote_url("https://user:pw@GitHub.com/Acme/App.git/"),
            "github.com/acme/app"
        );
        assert_eq!(
            normalize_git_remote_url("ssh://git@host:22/a/b.git"),
            "host/a/b"
        );
        assert_eq!(normalize_git_remote_url("C:/repos/app.git"), "c:/repos/app");
        assert_eq!(
            normalize_git_remote_url("https://user:pw@host/x?y"),
            "https://host/x"
        );
        assert_eq!(
            repository_path_from_remote_url("git@github.com:Acme/App.git").as_deref(),
            Some("Acme/App")
        );
        assert_eq!(repository_path_from_remote_url("/local/path"), None);
        assert_eq!(
            origin_url_from_git_config(
                "[remote \"up\"]\n url = a\n[remote \"origin\"] url = \"b\" # c\n"
            ),
            Some("b".into())
        );
        assert!(is_bare_git_config("[core]\n\tbare\n"));
        assert!(!is_bare_git_config("[core]\n\tbare = 0\n"));
    }
}
