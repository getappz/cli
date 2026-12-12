//! The definition files as a person reads and changes them, as Node's `WorkflowDefinitions`
//! serves them. The engine still loads the folder as one set (see `serve`), so a file that does
//! not load keeps the whole last good set running, where Node keeps only that file's last version.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

const NAMING: &str = "Name the file with letters, digits, dashes, underscores and dots, ending in .ts: for example release.ts.";
/// How long a save or removal waits for the engine to take the change before answering. Taking
/// it is a check and a boot; on a loaded Windows host that passed 15 seconds.
const TAKE_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Problem {
    message: String,
    file: Option<String>,
    line: Option<u64>,
}

impl Problem {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            file: None,
            line: None,
        }
    }

    fn json(&self) -> Value {
        let mut value = json!({ "message": self.message });
        if let Some(file) = &self.file {
            value["file"] = file.clone().into();
        }
        if let Some(line) = self.line {
            value["line"] = line.into();
        }
        value
    }

    fn told(&self) -> String {
        match &self.file {
            Some(file) => format!("{file}: {}", self.message),
            None => self.message.clone(),
        }
    }
}

/// What one file defines, or why it does not load.
type Checked = Result<Vec<String>, Problem>;

struct State {
    revision: u64,
    /// Goes up once the engine has started or failed on a set.
    loads: u64,
    /// The workflows each file defines in the set that runs, by file name.
    running: BTreeMap<String, Vec<String>>,
    /// The last set checked, which becomes `running` once the engine starts on it.
    pending: BTreeMap<String, Vec<String>>,
    /// Why each file is not what runs.
    files: BTreeMap<String, Vec<Problem>>,
    /// What is wrong between files or with the engine.
    between: Vec<Problem>,
}

static STATE: Mutex<State> = Mutex::new(State {
    revision: 0,
    loads: 0,
    running: BTreeMap::new(),
    pending: BTreeMap::new(),
    files: BTreeMap::new(),
    between: Vec::new(),
});

fn is_definition(name: &str) -> bool {
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*\.(ts|mts|js|mjs)$").unwrap()
    });
    NAME.is_match(name)
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The folder or one file the server reads its workflows from, as Node resolves it.
struct Target {
    target: PathBuf,
    directory: PathBuf,
    single: bool,
}

fn target(dir: &Path) -> Target {
    let configured = std::env::var_os("T3CODE_WORKFLOWS")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.parent().unwrap_or(dir).join("workflows"));
    let target = std::path::absolute(&configured).unwrap_or(configured);
    let single = is_definition(&file_name(&target));
    let directory = if single {
        target.parent().unwrap_or(&target).to_owned()
    } else {
        target.clone()
    };
    Target {
        target,
        directory,
        single,
    }
}

impl Target {
    fn names(&self) -> std::io::Result<Vec<String>> {
        if self.single {
            return Ok(if self.target.is_file() {
                vec![file_name(&self.target)]
            } else {
                Vec::new()
            });
        }
        let mut names = match fs::read_dir(&self.directory) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        names.sort();
        Ok(names)
    }

    fn alone(&self) -> Problem {
        Problem::new(format!(
            "This server reads its workflows from {} alone.",
            self.target.display()
        ))
    }

    /// Why `name` cannot be a file here, if it cannot.
    fn refused(&self, name: &str) -> Option<Problem> {
        if self.single && name != file_name(&self.target) {
            Some(self.alone())
        } else if is_definition(name) {
            None
        } else {
            Some(Problem::new(NAMING))
        }
    }
}

/// Runs not ended yet, by the workflow version they need.
fn unfinished(dir: &Path) -> BTreeMap<String, u64> {
    let Ok(db) = rusqlite::Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    ) else {
        return BTreeMap::new();
    };
    let rows = db
        .prepare(
            "SELECT engine_tag, COUNT(*) FROM workflow_runs WHERE ended_at IS NULL GROUP BY engine_tag",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64)))?
                .collect::<Result<BTreeMap<_, _>, _>>()
        });
    rows.unwrap_or_default()
}

/// Node's `definitionProblems`: workflows defined in two files, and versions that runs still
/// need. Each comes with the files that could be its cause.
fn between_files(
    files: &BTreeMap<String, Vec<String>>,
    unfinished: &BTreeMap<String, u64>,
    before: &BTreeMap<String, Vec<String>>,
) -> Vec<(Problem, Vec<String>, bool)> {
    let mut where_defined: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (name, tags) in files {
        for tag in tags {
            where_defined.entry(tag).or_default().push(name);
        }
    }
    let mut problems = Vec::new();
    for (tag, names) in &where_defined {
        if names.len() > 1 {
            let mut unique = names.clone();
            unique.dedup();
            problems.push((
                Problem::new(format!(
                    "{tag} is defined twice, in {}. A workflow's name and version name one body.",
                    unique.join(" and ")
                )),
                unique.iter().map(|name| name.to_string()).collect(),
                true,
            ));
        }
    }
    for (tag, runs) in unfinished {
        if !where_defined.contains_key(tag.as_str()) {
            let verb = if *runs == 1 { "has" } else { "have" };
            problems.push((
                Problem::new(format!(
                    "{tag} is no longer defined, and {runs} of its runs {verb} not ended. Keep that version until they end, or cancel them first."
                )),
                before
                    .iter()
                    .filter(|(_, tags)| tags.contains(tag))
                    .map(|(name, _)| name.clone())
                    .collect(),
                false,
            ));
        }
    }
    problems
}

/// Loads `files` on their own thread, without an engine, and says what each defines.
fn check(dir: &Path, root: &Path, files: &[PathBuf]) -> BTreeMap<PathBuf, Checked> {
    let (dir, root, list) = (dir.to_owned(), root.to_owned(), files.to_vec());
    let report = std::thread::Builder::new()
        .name("workflow-check".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || super::start(&dir, root, &list, None).map(|started| started.3))
        .map_err(|error| error.to_string())
        .and_then(|thread| thread.join().map_err(|_| String::from("The check stopped")))
        .and_then(|report| report);
    let parsed = report.and_then(|report| {
        serde_json::from_str::<BTreeMap<PathBuf, Value>>(&report).map_err(|error| error.to_string())
    });
    files
        .iter()
        .map(|file| {
            let name = file_name(file);
            let checked = match &parsed {
                Err(error) => Err(Problem {
                    message: error.clone(),
                    file: Some(name),
                    line: None,
                }),
                Ok(report) => match report.get(file) {
                    Some(Value::Object(entry)) if entry.contains_key("workflows") => {
                        Ok(entry["workflows"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .filter_map(|tag| tag.as_str().map(str::to_owned))
                            .collect())
                    }
                    Some(entry) => Err(Problem {
                        message: entry["problem"].as_str().unwrap_or_default().to_owned(),
                        line: line_in(entry["stack"].as_str().unwrap_or_default(), &name),
                        file: Some(name),
                    }),
                    None => Err(Problem {
                        message: String::from("It was not loaded."),
                        file: Some(name),
                        line: None,
                    }),
                },
            };
            (file.clone(), checked)
        })
        .collect()
}

/// The line of `name` a stack points at, as Node's `loadProblem` finds it.
fn line_in(stack: &str, name: &str) -> Option<u64> {
    stack.split(name).skip(1).find_map(|rest| {
        let digits = rest.strip_prefix(':')?;
        let end = digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len());
        digits[..end].parse().ok()
    })
}

/// Before the engine starts on `files`: what each defines and what is wrong with the set.
pub(super) fn checking(dir: &Path, root: &Path, files: &[PathBuf]) {
    let checked = check(dir, root, files);
    let runs = unfinished(dir);
    let mut state = STATE.lock().unwrap();
    let mut loaded = BTreeMap::new();
    let mut problems: BTreeMap<String, Vec<Problem>> = BTreeMap::new();
    for (file, result) in checked {
        let name = file_name(&file);
        match result {
            Ok(tags) => {
                loaded.insert(name, tags);
            }
            Err(problem) => problems.entry(name).or_default().push(problem),
        }
    }
    let mut between = Vec::new();
    for (problem, involved, clash) in between_files(&loaded, &runs, &state.running) {
        // Between files that define the same workflow, the first in the folder's order stays.
        let culprits = if clash { &involved[1..] } else { &involved[..] };
        if culprits.is_empty() {
            between.push(problem);
            continue;
        }
        for name in culprits {
            problems.entry(name.clone()).or_default().push(Problem {
                file: Some(name.clone()),
                ..problem.clone()
            });
        }
    }
    state.pending = loaded;
    state.files = problems;
    state.between = between;
    state.revision += 1;
}

/// The engine started on the set last checked.
pub(super) fn started() {
    let mut state = STATE.lock().unwrap();
    state.running = std::mem::take(&mut state.pending);
    state.loads += 1;
    state.revision += 1;
}

/// The engine did not start on the set last checked; the last good set runs instead.
pub(super) fn failed(error: &str) {
    let mut state = STATE.lock().unwrap();
    state.pending.clear();
    state.between.push(Problem::new(format!(
        "The workflow engine did not start: {error}"
    )));
    state.loads += 1;
    state.revision += 1;
}

fn off(target: &Target) -> Value {
    json!({
        "directory": target.directory.display().to_string(),
        "single": target.single,
        "files": [],
        "problems": [{ "message": crate::mcp_server::WORKFLOWS_OFF }],
        "revision": 0,
        "problem": null,
    })
}

/// `workflows.getDefinition`: the files as they are on disk, with what is wrong with them.
pub(crate) fn read(dir: &Path) -> Value {
    let target = target(dir);
    if !crate::mcp_server::workflows_enabled(dir) {
        return off(&target);
    }
    let entries = target.names().unwrap_or_default();
    let misnamed = entries
        .iter()
        .filter(|entry| {
            !entry.starts_with('.')
                && [".ts", ".mts", ".js", ".mjs"]
                    .iter()
                    .any(|ext| entry.ends_with(ext))
                && !is_definition(entry)
        })
        .map(|entry| Problem {
            message: format!("It is not loaded. {NAMING}"),
            file: Some(entry.clone()),
            line: None,
        })
        .collect::<Vec<_>>();
    let names = entries
        .into_iter()
        .filter(|entry| is_definition(entry))
        .collect::<Vec<_>>();
    let state = STATE.lock().unwrap();
    let files = names
        .iter()
        .map(|name| {
            json!({
                "name": name,
                "source": fs::read_to_string(target.directory.join(name)).unwrap_or_default(),
                "workflows": state.running.get(name).cloned().unwrap_or_default(),
                "problems": state.files.get(name).into_iter().flatten().map(Problem::json).collect::<Vec<_>>(),
            })
        })
        .collect::<Vec<_>>();
    let gone = state
        .files
        .iter()
        .filter(|(name, _)| !names.contains(name))
        .flat_map(|(_, problems)| problems.iter().cloned());
    let problems = misnamed
        .iter()
        .cloned()
        .chain(state.between.iter().cloned())
        .chain(gone)
        .collect::<Vec<_>>();
    let all = state
        .files
        .values()
        .flatten()
        .chain(&misnamed)
        .chain(&state.between)
        .map(Problem::told)
        .collect::<Vec<_>>();
    json!({
        "directory": target.directory.display().to_string(),
        "single": target.single,
        "files": files,
        "problems": problems.iter().map(Problem::json).collect::<Vec<_>>(),
        "revision": state.revision,
        "problem": if all.is_empty() { Value::Null } else { all.join("\n").into() },
    })
}

fn refusal(problems: Vec<Problem>) -> Value {
    json!({
        "changed": false,
        "problems": problems.iter().map(Problem::json).collect::<Vec<_>>(),
    })
}

/// What is wrong with the folder once `change` is made to the files that run.
fn would_break(
    dir: &Path,
    change: impl FnOnce(&mut BTreeMap<String, Vec<String>>),
) -> Vec<Problem> {
    let before = STATE.lock().unwrap().running.clone();
    let mut files = before.clone();
    change(&mut files);
    between_files(&files, &unfinished(dir), &before)
        .into_iter()
        .map(|(problem, _, _)| problem)
        .collect()
}

/// What keeps the change to `name` from running, once the engine has taken it.
fn taken(dir: &Path, host: &super::Host, name: &str) -> Value {
    let loads = STATE.lock().unwrap().loads;
    host.warm(dir);
    let deadline = Instant::now() + TAKE_WAIT;
    let mut problems = None;
    while Instant::now() < deadline {
        let state = STATE.lock().unwrap();
        if state.loads != loads {
            problems = Some(
                state
                    .files
                    .get(name)
                    .into_iter()
                    .flatten()
                    .chain(&state.between)
                    .cloned()
                    .collect::<Vec<_>>(),
            );
            break;
        }
        drop(state);
        std::thread::sleep(Duration::from_millis(100));
    }
    let problems = problems.unwrap_or_else(|| {
        vec![Problem::new(
            "The change was written, but the workflow engine has not taken it yet.",
        )]
    });
    json!({
        "changed": true,
        "problems": problems.iter().map(Problem::json).collect::<Vec<_>>(),
    })
}

static DRAFTS: AtomicU64 = AtomicU64::new(0);

/// `workflows.saveDefinition`: checks `source` as the file `name`, and writes it when nothing
/// is wrong with it.
pub(crate) fn save(dir: &Path, host: &super::Host, name: &str, source: &str) -> Value {
    let target = target(dir);
    if !crate::mcp_server::workflows_enabled(dir) {
        return refusal(vec![Problem::new(crate::mcp_server::WORKFLOWS_OFF)]);
    }
    if let Some(problem) = target.refused(name) {
        return refusal(vec![problem]);
    }
    let file = target.directory.join(name);
    // Beside the real file, so what it imports resolves the same way. The dot keeps it out.
    let extension = Path::new(name)
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let draft = target.directory.join(format!(
        ".{name}.check-{}{extension}",
        DRAFTS.fetch_add(1, Ordering::Relaxed) + 1
    ));
    let checked = fs::create_dir_all(&target.directory)
        .and_then(|()| fs::write(&draft, source))
        .and_then(|()| Ok((target.directory.canonicalize()?, draft.canonicalize()?)))
        .map(|(root, draft)| check(dir, &root, std::slice::from_ref(&draft)).remove(&draft));
    let _ = fs::remove_file(&draft);
    let tags = match checked {
        Err(error) => {
            return refusal(vec![Problem::new(format!(
                "Could not write in {}: {error}",
                target.directory.display()
            ))]);
        }
        Ok(None) => return refusal(vec![Problem::new("It was not loaded.")]),
        Ok(Some(Err(problem))) => {
            return refusal(vec![Problem {
                file: Some(name.to_owned()),
                ..problem
            }]);
        }
        Ok(Some(Ok(tags))) => tags,
    };
    let problems = would_break(dir, |files| {
        files.insert(name.to_owned(), tags);
    });
    if !problems.is_empty() {
        return refusal(problems);
    }
    if let Err(error) = fs::write(&file, source) {
        return refusal(vec![Problem::new(format!(
            "Could not write {}: {error}",
            file.display()
        ))]);
    }
    taken(dir, host, name)
}

/// `workflows.deleteDefinition`: takes a file away, unless runs still need what it defines.
pub(crate) fn remove(dir: &Path, host: &super::Host, name: &str) -> Value {
    let target = target(dir);
    if !crate::mcp_server::workflows_enabled(dir) {
        return refusal(vec![Problem::new(crate::mcp_server::WORKFLOWS_OFF)]);
    }
    if target.single {
        return refusal(vec![target.alone()]);
    }
    if let Some(problem) = target.refused(name) {
        return refusal(vec![problem]);
    }
    let problems = would_break(dir, |files| {
        files.remove(name);
    });
    if !problems.is_empty() {
        return refusal(problems);
    }
    let file = target.directory.join(name);
    if let Err(error) = fs::remove_file(&file) {
        // Node's `FileSystem.remove` text, which it gets from an `lstat` first.
        let error = match error.kind() {
            std::io::ErrorKind::NotFound => format!(
                "NotFound: FileSystem.remove ({0}): ENOENT: no such file or directory, lstat '{0}'",
                file.display()
            ),
            _ => error.to_string(),
        };
        return refusal(vec![Problem::new(format!(
            "Could not delete {name}: {error}"
        ))]);
    }
    taken(dir, host, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(name, tags)| {
                (
                    name.to_string(),
                    tags.iter().map(|tag| tag.to_string()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn finds_clashes_and_versions_runs_still_need() {
        let before = files(&[("a.ts", &["one@1"]), ("b.ts", &["two@1"])]);
        let after = files(&[("a.ts", &["one@1"]), ("c.ts", &["one@1"])]);
        let runs = BTreeMap::from([("two@1".to_string(), 2)]);
        let problems = between_files(&after, &runs, &before);
        assert_eq!(
            problems[0].0.message,
            "one@1 is defined twice, in a.ts and c.ts. A workflow's name and version name one body."
        );
        assert_eq!(
            (problems[0].1.clone(), problems[0].2),
            (vec!["a.ts".into(), "c.ts".into()], true)
        );
        assert_eq!(
            problems[1].0.message,
            "two@1 is no longer defined, and 2 of its runs have not ended. Keep that version until they end, or cancel them first."
        );
        assert_eq!(
            (problems[1].1.clone(), problems[1].2),
            (vec!["b.ts".into()], false)
        );
    }

    #[test]
    fn finds_the_line_a_stack_points_at() {
        let stack = "    at <anonymous> (C:\\w\\.release.ts.check-1.ts:7:3)\n";
        assert_eq!(line_in(stack, ".release.ts.check-1.ts"), Some(7));
        assert_eq!(line_in("no place", "release.ts"), None);
    }
}
