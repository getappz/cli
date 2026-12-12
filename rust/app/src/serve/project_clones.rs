//! `projectClone.*`: Git clones the server tracks, so clients can watch, cancel and retry
//! them. Kept in memory as in Node: a restart forgets them and leaves the project.

mod git;

use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

const DONE_RETENTION: Duration = Duration::from_secs(30);
/// Git prints nothing while a transfer waits on the network.
const STALL_AFTER: Duration = Duration::from_secs(20);
const DETAIL_MAX: usize = 200;
const ERROR_MAX: usize = 1000;
const IN_PROGRESS: &str = "A clone into this destination is already in progress.";
const FAILED: &str = "The source control operation could not be completed.";

struct Tracked {
    dir: PathBuf,
    snapshot: Value,
    /// What git is given; it may carry a login and never leaves the server.
    url: String,
    fallback: Option<Arc<git::Fallback>>,
    destination: PathBuf,
    /// Also tells this run apart from any that replaces it.
    cancel: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    spoke: Instant,
    done_at: Option<Instant>,
}

static CLONES: Mutex<Vec<Tracked>> = Mutex::new(Vec::new());
/// Serializes start, cancel, retry and discard, so a retry cannot race a clone.
static ACTION: Mutex<()> = Mutex::new(());
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn clamp(text: &str, max: usize) -> String {
    if text.encode_utf16().count() <= max {
        return text.to_owned();
    }
    let mut units = 0;
    let mut kept: String = text
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units < max
        })
        .collect();
    kept.push('…');
    kept
}

fn project_id(tracked: &Tracked) -> &str {
    tracked.snapshot["projectId"].as_str().unwrap_or_default()
}

fn running(tracked: &Tracked) -> bool {
    tracked.snapshot["phase"] == "running"
}

fn bump(tracked: &mut Tracked) {
    tracked.snapshot["sequence"] = (SEQUENCE.fetch_add(1, Ordering::SeqCst) + 1).into();
}

fn change(run: &Arc<AtomicBool>, update: impl FnOnce(&mut Tracked)) {
    if let Some(tracked) = lock(&CLONES)
        .iter_mut()
        .find(|tracked| Arc::ptr_eq(&tracked.cancel, run))
    {
        update(tracked);
        bump(tracked);
    }
}

/// This server's clones, as `subscribeProjectClones` sends them.
pub(crate) fn list(dir: &Path) -> Vec<Value> {
    let mut clones = lock(&CLONES);
    clones.retain(|tracked| {
        tracked
            .done_at
            .is_none_or(|done| done.elapsed() < DONE_RETENTION)
    });
    clones
        .iter_mut()
        .filter(|tracked| tracked.dir == dir)
        .map(|tracked| {
            if running(tracked)
                && tracked.snapshot["stalled"] != true
                && tracked.spoke.elapsed() >= STALL_AFTER
            {
                tracked.snapshot["stalled"] = true.into();
                bump(tracked);
            }
            tracked.snapshot.clone()
        })
        .collect()
}

/// Why a thread cannot start on a project yet: its files are not there.
pub(crate) fn refusal(dir: &Path, id: &str) -> Option<&'static str> {
    let clones = lock(&CLONES);
    let tracked = clones
        .iter()
        .find(|tracked| tracked.dir == dir && project_id(tracked) == id)?;
    match tracked.snapshot["phase"].as_str() {
        Some("done") => None,
        Some("running") => Some("The repository is still being cloned."),
        _ => Some("The repository was not cloned. Retry the clone first."),
    }
}

fn repository_error(provider: &str, operation: &str, detail: &str) -> Value {
    json!({"_tag":"SourceControlRepositoryError","provider":provider,"operation":operation,"detail":detail})
}

/// The destination as an absolute path that is empty or does not exist yet.
fn prepare(raw: &str) -> Result<PathBuf, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Choose a destination path before cloning.");
    }
    let expanded = super::provider_configuration::expand_home_path(trimmed);
    let destination: PathBuf = std::path::absolute(expanded)
        .map_err(|_| FAILED)?
        .components()
        .collect();
    if destination.exists() {
        let mut entries = fs::read_dir(&destination)
            .map_err(|_| "Destination path already exists and is not a directory.")?;
        if entries.next().is_some() {
            return Err("Destination path already exists and is not empty.");
        }
    } else if let Some(parent) = destination.parent().filter(|parent| !parent.exists()) {
        fs::create_dir_all(parent).map_err(|_| FAILED)?;
    }
    Ok(destination)
}

/// Empties a partial checkout, keeping the folder itself.
fn discard_files(destination: &Path) -> Result<(), &'static str> {
    const UNREADABLE: &str = "The clone destination could not be inspected.";
    let names = match fs::read_dir(destination) {
        Ok(entries) => entries
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<Vec<_>>>()
            .map_err(|_| UNREADABLE)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(_) => return Err(UNREADABLE),
    };
    // Anything without a `.git` beside it arrived after the empty-folder check.
    if !names.is_empty() && !names.iter().any(|name| name == ".git") {
        return Err("Destination path contains files that are not from the clone.");
    }
    // A git that was just stopped may still be closing its files.
    for attempt in 0.. {
        let removed = match fs::remove_dir_all(destination) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => fs::create_dir_all(destination),
        };
        match removed {
            Ok(()) => break,
            Err(_) if attempt < 5 => thread::sleep(Duration::from_millis(200)),
            Err(_) => return Err("The partial clone could not be removed."),
        }
    }
    Ok(())
}

fn work(
    dir: PathBuf,
    id: String,
    url: String,
    fallback: Option<Arc<git::Fallback>>,
    destination: PathBuf,
    run: Arc<AtomicBool>,
) {
    let result = git::run(
        &url,
        fallback.as_deref(),
        &destination,
        &run,
        &mut |progress| {
            change(&run, |tracked| {
                tracked.spoke = Instant::now();
                tracked.snapshot["stage"] = progress.stage.into();
                tracked.snapshot["percent"] = json!(progress.percent);
                tracked.snapshot["detail"] =
                    json!(progress.detail.map(|detail| clamp(&detail, DETAIL_MAX)));
                tracked.snapshot["stalled"] = false.into();
            });
        },
    );
    let (phase, error) = match &result {
        Ok(()) => ("done", None),
        Err(_) if run.load(Ordering::SeqCst) => ("cancelled", None),
        Err(detail) => ("failed", Some(clamp(detail, ERROR_MAX))),
    };
    change(&run, |tracked| {
        tracked.snapshot["phase"] = phase.into();
        tracked.snapshot["endedAt"] = now().into();
        tracked.snapshot["stalled"] = false.into();
        tracked.snapshot["error"] = json!(error);
        if phase == "done" {
            tracked.snapshot["percent"] = 100.into();
            tracked.done_at = Some(Instant::now());
        }
    });
    if phase == "done" {
        // Tells clients the folder now holds the repository.
        let update = json!({"type":"project.update","commandId":format!("project-clone-done:{id}"),
            "projectId":id});
        if let Err(error) = crate::project_cli::mutate_request(&dir, &update) {
            eprintln!("Failed to refresh the cloned project: {error}");
        }
    }
}

fn launch(tracked: &mut Tracked) {
    let (dir, id, url) = (
        tracked.dir.clone(),
        project_id(tracked).to_owned(),
        tracked.url.clone(),
    );
    let (fallback, destination) = (tracked.fallback.clone(), tracked.destination.clone());
    let run = tracked.cancel.clone();
    tracked.spoke = Instant::now();
    tracked.worker = Some(thread::spawn(move || {
        work(dir, id, url, fallback, destination, run)
    }));
}

/// Stops a clone and waits for it to end. Must not hold `CLONES`.
fn stop(dir: &Path, id: &str) {
    let worker = lock(&CLONES)
        .iter_mut()
        .find(|tracked| tracked.dir == dir && project_id(tracked) == id)
        .and_then(|tracked| {
            let worker = tracked.worker.take()?;
            if running(tracked) {
                tracked.cancel.store(true, Ordering::SeqCst);
            }
            Some(worker)
        });
    if let Some(worker) = worker {
        let _ = worker.join();
    }
}

fn find(dir: &Path, id: &str) -> Option<(String, PathBuf)> {
    lock(&CLONES)
        .iter()
        .find(|tracked| tracked.dir == dir && project_id(tracked) == id)
        .map(|tracked| {
            (
                tracked.snapshot["phase"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
                tracked.destination.clone(),
            )
        })
}

fn text<'a>(input: &'a Value, key: &str) -> Option<&'a str> {
    input[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn start(dir: &Path, input: &Value) -> Result<Value, Value> {
    let provider = text(input, "provider");
    let provider_name = provider.unwrap_or("unknown");
    let refused = |operation, detail| repository_error(provider_name, operation, detail);
    let (Some(id), Some(title), Some(_), Some(raw)) = (
        text(input, "projectId"),
        text(input, "title"),
        text(input, "createdAt"),
        input["destinationPath"].as_str(),
    ) else {
        return Err(refused("cloneRepository", "Invalid clone request."));
    };
    let protocol = input["protocol"].as_str().unwrap_or("auto");
    let destination = prepare(raw).map_err(|detail| refused("cloneRepository", detail))?;

    let mut repository = Value::Null;
    let mut url = text(input, "remoteUrl").map(str::to_owned);
    if let (Some(provider), Some(name)) = (provider, text(input, "repository")) {
        if provider == "unknown" {
            return Err(refused(
                "lookupRepository",
                "Choose a source control provider before continuing.",
            ));
        }
        if provider != "github" {
            return Err(refused("lookupRepository", FAILED));
        }
        repository = super::source_control::lookup(dir, name)
            .ok_or_else(|| refused("lookupRepository", FAILED))?;
        let key = if protocol == "https" { "url" } else { "sshUrl" };
        url = repository[key].as_str().map(str::to_owned);
    }
    let url = url.ok_or_else(|| {
        refused(
            "cloneRepository",
            "Enter a repository path or clone URL before cloning.",
        )
    })?;
    let remote = git::redact_url(&url);
    let urls = repository["url"]
        .as_str()
        .zip(repository["sshUrl"].as_str());
    let fallback = git::fallback(protocol, &url, urls).map(Arc::new);
    let cwd = destination.to_string_lossy().into_owned();

    let run = Arc::new(AtomicBool::new(false));
    {
        let mut clones = lock(&CLONES);
        let overlaps = |tracked: &Tracked| {
            tracked.dir == dir && (project_id(tracked) == id || tracked.destination == destination)
        };
        // Only a running clone owns its destination; an ended one is superseded.
        if clones.iter().any(|t| overlaps(t) && running(t)) {
            return Err(refused("cloneRepository", IN_PROGRESS));
        }
        clones.retain(|tracked| !overlaps(tracked));
        let mut tracked = Tracked {
            dir: dir.to_owned(),
            snapshot: json!({"projectId":id,"remoteUrl":remote,"destinationPath":cwd,
                "repository":repository,"phase":"running","stage":"connecting","percent":null,
                "detail":null,"stalled":false,"error":null,"startedAt":now(),"endedAt":null}),
            url,
            fallback,
            destination: destination.clone(),
            cancel: run.clone(),
            worker: None,
            spoke: Instant::now(),
            done_at: None,
        };
        bump(&mut tracked);
        // Registered before the project, so a racing thread or delete sees the clone.
        clones.push(tracked);
    }
    let forget = || lock(&CLONES).retain(|t| !Arc::ptr_eq(&t.cancel, &run));
    let create = json!({"type":"project.create","commandId":format!("project-clone-create:{id}"),
        "projectId":id,"title":title,"workspaceRoot":cwd,"createWorkspaceRootIfMissing":true});
    let mut owner = id.to_owned();
    if crate::project_cli::mutate_request(dir, &create).is_err() {
        // A failed clone's project still owns its folder after a restart forgets the clone,
        // so clone for that project instead.
        let Ok(Some(existing)) = super::managed_projects::project_at(dir, &destination) else {
            forget();
            return Err(json!({"_tag":"OrchestrationDispatchCommandError",
                "message":"Failed to create clone project."}));
        };
        owner = existing;
        if find(dir, &owner).is_some() && owner != id {
            forget();
            return Err(refused("cloneRepository", IN_PROGRESS));
        }
    }
    change(&run, |tracked| {
        tracked.snapshot["projectId"] = owner.as_str().into();
        launch(tracked);
    });
    Ok(json!({"projectId":owner,"cwd":cwd,"remoteUrl":remote,"repository":repository}))
}

fn cancel(dir: &Path, id: &str) -> bool {
    let Some((phase, destination)) = find(dir, id) else {
        return false;
    };
    if phase != "running" {
        return false;
    }
    stop(dir, id);
    // Git may have finished while it was being stopped.
    if find(dir, id).is_some_and(|(phase, _)| phase == "cancelled") {
        let _ = discard_files(&destination);
    }
    true
}

fn retry(dir: &Path, id: &str) -> Result<bool, Value> {
    let Some((phase, destination)) = find(dir, id) else {
        return Ok(false);
    };
    if phase != "failed" && phase != "cancelled" {
        return Ok(false);
    }
    discard_files(&destination)
        .map_err(|detail| repository_error("unknown", "discardClone", detail))?;
    if let Some(tracked) = lock(&CLONES)
        .iter_mut()
        .find(|tracked| tracked.dir == dir && project_id(tracked) == id)
    {
        tracked.cancel = Arc::new(AtomicBool::new(false));
        for (key, value) in [
            ("phase", json!("running")),
            ("stage", json!("connecting")),
            ("percent", Value::Null),
            ("detail", Value::Null),
            ("stalled", json!(false)),
            ("error", Value::Null),
            ("startedAt", json!(now())),
            ("endedAt", Value::Null),
        ] {
            tracked.snapshot[key] = value;
        }
        bump(tracked);
        launch(tracked);
    }
    Ok(true)
}

/// Forgets a deleted project's clone, removing a checkout that never finished.
pub(crate) fn discard(dir: &Path, id: &str) {
    let _action = lock(&ACTION);
    let Some((_, destination)) = find(dir, id) else {
        return;
    };
    stop(dir, id);
    if find(dir, id).is_some_and(|(phase, _)| phase != "done") {
        let _ = discard_files(&destination);
    }
    lock(&CLONES).retain(|tracked| tracked.dir != dir || project_id(tracked) != id);
}

pub(crate) fn handle(dir: &Path, tag: &str, payload: &Value) -> Result<Value, Value> {
    let _action = lock(&ACTION);
    if tag == "projectClone.start" {
        return start(dir, payload);
    }
    let id = text(payload, "projectId").unwrap_or_default();
    let applied = match tag {
        "projectClone.cancel" => cancel(dir, id),
        _ => retry(dir, id)?,
    };
    Ok(json!({ "applied": applied }))
}
