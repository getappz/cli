//! The background fetch behind a full VCS status subscription, and the refs counter a client
//! reloads its branch list on.

use super::{
    auth::Authority,
    git_vcs::{git_read_cancelled, refs_digest, vcs_refresh_status},
};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, LazyLock, Mutex, Weak, mpsc},
    time::{Duration, Instant},
};

const DEFAULT_INTERVAL: Duration = Duration::from_secs(30);
/// However low the setting, a repository is not fetched more often than this.
const MIN_INTERVAL: Duration = Duration::from_secs(15);
const FAILURE_BASE: Duration = Duration::from_secs(30);
const FAILURE_MAX: Duration = Duration::from_secs(15 * 60);
const TIMEOUT: Duration = Duration::from_secs(60);
/// A remote fetched this recently is not fetched again, as in Node.
const FRESH: Duration = Duration::from_secs(15);
/// How long an explicit refresh waits for its fetch before it answers from the old refs.
const REFRESH_WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Repository {
    demand: Weak<()>,
    next: Option<Instant>,
    running: bool,
    /// Held while fetching, so the poll and an explicit refresh share one fetch.
    fetching: Arc<Mutex<HashMap<String, Fetched>>>,
    /// Held while pulling.
    pulling: Arc<Mutex<()>>,
    digest: Option<String>,
    revision: u64,
    polls: u64,
}

/// What the last fetch of one remote found.
struct Fetched {
    until: Instant,
    failures: u32,
}

/// By git common directory, so linked worktrees share one schedule.
static REPOSITORIES: LazyLock<Mutex<HashMap<PathBuf, Repository>>> =
    LazyLock::new(Default::default);

fn repositories() -> std::sync::MutexGuard<'static, HashMap<PathBuf, Repository>> {
    REPOSITORIES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

pub(super) fn retain(common: &Path) -> Arc<()> {
    let mut repositories = repositories();
    let repository = repositories.entry(common.to_owned()).or_default();
    repository.demand.upgrade().unwrap_or_else(|| {
        let demand = Arc::new(());
        repository.demand = Arc::downgrade(&demand);
        repository.next = None;
        demand
    })
}

/// How many times this server has seen the repository's refs move, and whether this read did.
pub(super) fn revision(common: &Path, cwd: &Path, demand: &Weak<()>) -> (u64, bool) {
    let digest = refs_digest(cwd, &|| demand.strong_count() == 0);
    let mut repositories = repositories();
    let repository = repositories.entry(common.to_owned()).or_default();
    let (Some(digest), Some(_demand)) = (digest, demand.upgrade()) else {
        return (repository.revision, false);
    };
    let moved = repository.digest.as_ref().is_some_and(|old| old != &digest);
    if moved {
        repository.revision += 1;
    }
    repository.digest = Some(digest);
    (repository.revision, moved)
}

/// Moves when a poll finishes, so a full subscription reads again as Node does each interval.
pub(super) fn polls(common: &Path) -> u64 {
    repositories()
        .get(common)
        .map_or(0, |repository| repository.polls)
}

/// Fetches the current branch's upstream when one is due, and pulls it if the project asks.
/// Cheap enough for every socket tick.
pub(super) fn tick(common: &Path, cwd: &Path, authority: &Arc<Authority>) {
    let (first, demand) = {
        let mut repositories = repositories();
        let repository = repositories.entry(common.to_owned()).or_default();
        if repository.running || repository.next.is_some_and(|next| next > Instant::now()) {
            return;
        }
        repository.running = true;
        (repository.next.is_none(), repository.demand.clone())
    };
    let (common, cwd, authority) = (common.to_owned(), cwd.to_owned(), authority.clone());
    std::thread::spawn(move || poll(&common, &cwd, &authority, first, &demand));
}

fn poll(common: &Path, cwd: &Path, authority: &Authority, first: bool, demand: &Weak<()>) {
    let settings = super::limit_sources::settings(authority.dir());
    let interval = interval(&settings);
    // Like Node, the first read always runs; later ones only while a client is looking.
    // Node also pauses on host power, which this server does not read.
    let (performance, pause_low_power) = client_rules(&settings);
    let folder = cwd.to_string_lossy();
    if !first
        && !authority
            .activity
            .watches_status(&folder, performance, pause_low_power)
    {
        let mut repositories = repositories();
        let repository = repositories.entry(common.to_owned()).or_default();
        repository.running = false;
        repository.next =
            (demand.strong_count() > 0).then(|| Instant::now() + interval.max(MIN_INTERVAL));
        return;
    }
    let failures = (!interval.is_zero()).then(|| fetch_if_stale(common, cwd, Some(demand)));
    if demand.strong_count() == 0 {
        let mut repositories = repositories();
        let repository = repositories.entry(common.to_owned()).or_default();
        repository.running = false;
        repository.next = None;
        return;
    }
    if failures == Some(Some(0)) {
        auto_pull(common, cwd, authority, &settings);
    }
    let mut repositories = repositories();
    let repository = repositories.entry(common.to_owned()).or_default();
    repository.running = false;
    let failures = failures.flatten().unwrap_or(0);
    let wait = if failures > 0 {
        cooldown(failures)
    } else if interval.is_zero() {
        DEFAULT_INTERVAL
    } else {
        interval.max(MIN_INTERVAL)
    };
    repository.next = Some(Instant::now() + wait);
    if !interval.is_zero() {
        repository.polls += 1;
    }
}

/// What an explicit status refresh does first: fetches the upstream, then pulls if the project
/// asks. Like Node it pulls on what the last fetch left even when this one failed or is slow.
pub(super) fn refresh(common: &Path, cwd: &Path, authority: &Arc<Authority>) {
    let settings = super::limit_sources::settings(authority.dir());
    if interval(&settings).is_zero() {
        return;
    }
    let (done, fetched) = mpsc::channel();
    let (held, folder) = (common.to_owned(), cwd.to_owned());
    std::thread::spawn(move || {
        fetch_if_stale(&held, &folder, None);
        let _ = done.send(());
    });
    let _ = fetched.recv_timeout(REFRESH_WAIT);
    auto_pull(common, cwd, authority, &settings);
}

fn cooldown(failures: u32) -> Duration {
    FAILURE_BASE
        .saturating_mul(1 << failures.saturating_sub(1).min(16))
        .min(FAILURE_MAX)
}

/// Fetches the upstream's remote unless that was just done or is backing off. How many times it
/// has now failed in a row, or `None` without a remote upstream.
fn fetch_if_stale(common: &Path, cwd: &Path, demand: Option<&Weak<()>>) -> Option<u32> {
    let cancelled = || demand.is_some_and(|demand| demand.strong_count() == 0);
    let remote = upstream_remote(cwd, &cancelled)?;
    let fetching = repositories()
        .entry(common.to_owned())
        .or_default()
        .fetching
        .clone();
    let mut remotes = fetching.lock().unwrap_or_else(|error| error.into_inner());
    if cancelled() {
        return None;
    }
    let before = match remotes.get(&remote) {
        Some(last) if last.until > Instant::now() => return Some(last.failures),
        last => last.map_or(0, |last| last.failures),
    };
    let failures = if fetch_remote_with_demand(cwd, &remote, demand)? {
        0
    } else {
        before + 1
    };
    let wait = if failures > 0 {
        cooldown(failures)
    } else {
        FRESH
    };
    remotes.insert(
        remote,
        Fetched {
            until: Instant::now() + wait,
            failures,
        },
    );
    Some(failures)
}

/// Pulls a project's default branch when it asks for that, and drops what the pull made stale.
fn auto_pull(common: &Path, cwd: &Path, authority: &Authority, settings: &serde_json::Value) {
    let folder = cwd.to_string_lossy();
    if !authority.auto_pull(&folder, settings) {
        return;
    }
    let pulling = repositories()
        .entry(common.to_owned())
        .or_default()
        .pulling
        .clone();
    let _pulling = pulling.lock().unwrap_or_else(|error| error.into_inner());
    if pull(cwd) {
        authority.git_refs.invalidate();
        super::git_pr::forget(&folder);
    }
}

/// Fast-forwards a clean default branch that is only behind. Whether it moved.
fn pull(cwd: &Path) -> bool {
    let Ok(status) = vcs_refresh_status(cwd, false) else {
        return false;
    };
    if status["isDefaultRef"] != true
        || status["hasWorkingTreeChanges"] != false
        || status["hasUpstream"] != true
        || status["aheadCount"] != 0
        || status["behindCount"].as_u64().unwrap_or(0) == 0
    {
        return false;
    }
    // No deadline: killing Git mid-checkout would strand a half-updated tree.
    let pulled = quiet_git(cwd, &["pull", "--quiet", "--ff-only"])
        .status()
        .is_ok_and(|status| status.success());
    if !pulled {
        eprintln!("Automatic project pull failed");
    }
    pulled
}

fn profile(settings: &serde_json::Value) -> Option<&str> {
    let background = &settings["backgroundActivity"];
    match background["profile"].as_str() {
        Some("custom") => background["baseProfile"].as_str(),
        profile => profile,
    }
    .or_else(|| settings["backgroundActivityProfile"].as_str())
}

/// Whether unfocused clients count, and whether a client saving power is passed over.
fn client_rules(settings: &serde_json::Value) -> (bool, bool) {
    let performance = profile(settings) == Some("performance");
    let pause_low_power = settings["backgroundActivity"]["overrides"]["pauseWhenClientLowPower"]
        .as_bool()
        .unwrap_or(!performance);
    (performance, pause_low_power)
}

/// `automaticGitFetchInterval` as the background activity profile resolves it; zero is off.
fn interval(settings: &serde_json::Value) -> Duration {
    let background = &settings["backgroundActivity"];
    let profile = profile(settings);
    background["overrides"]["automaticGitFetchInterval"]
        .as_u64()
        .or_else(|| settings["automaticGitFetchInterval"].as_u64())
        .map(Duration::from_millis)
        .unwrap_or(match profile {
            Some("performance") => Duration::from_secs(15),
            Some("battery-saver") => Duration::ZERO,
            _ => DEFAULT_INTERVAL,
        })
}

/// Git with nobody there to answer a prompt.
fn quiet_git(cwd: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (key, value) in [
        ("GCM_INTERACTIVE", "never"),
        ("GIT_ASKPASS", ""),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("SSH_ASKPASS", ""),
        ("SSH_ASKPASS_REQUIRE", "never"),
    ] {
        command.env(key, value);
    }
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
    ] {
        command.env_remove(key);
    }
    command
}

/// The remote the current branch's upstream is on, unless that is a local branch.
fn upstream_remote(cwd: &Path, cancelled: &dyn Fn() -> bool) -> Option<String> {
    let read = |args: &[&str]| {
        let output = git_read_cancelled(cwd, args, cancelled).ok()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let value = stdout.trim();
        (output.status.success() && !value.is_empty()).then(|| value.to_owned())
    };
    let head = read(&["symbolic-ref", "--quiet", "HEAD"])?;
    read(&["for-each-ref", "--format=%(upstream:remotename)", &head]).filter(|remote| remote != ".")
}

/// `None` when the branch has no remote upstream, else whether the fetch worked.
pub(super) fn fetch(cwd: &Path) -> Option<bool> {
    upstream_remote(cwd, &|| false).map(|remote| fetch_remote(cwd, &remote))
}

fn fetch_remote(cwd: &Path, remote: &str) -> bool {
    fetch_remote_with_demand(cwd, remote, None).unwrap_or(false)
}

fn fetch_remote_with_demand(cwd: &Path, remote: &str, demand: Option<&Weak<()>>) -> Option<bool> {
    if demand.is_some_and(|demand| demand.strong_count() == 0) {
        return None;
    }
    // No FETCH_HEAD: it is written without a lock, and a user's own `git pull` reads it.
    let mut command = quiet_git(
        cwd,
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
        ],
    );
    command.arg(remote);
    let Ok(mut child) = command.spawn() else {
        return Some(false);
    };
    wait_for_fetch_with_demand(&mut child, TIMEOUT, demand)
}

#[cfg(test)]
fn wait_for_fetch(child: &mut std::process::Child, timeout: Duration) -> bool {
    wait_for_fetch_with_demand(child, timeout, None).unwrap_or(false)
}

fn wait_for_fetch_with_demand(
    child: &mut std::process::Child,
    timeout: Duration,
    demand: Option<&Weak<()>>,
) -> Option<bool> {
    let deadline = Instant::now() + timeout;
    loop {
        if demand.is_some_and(|demand| demand.strong_count() == 0) {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.success()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Some(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::serve::git_vcs::git_cmd;
    use serde_json::json;

    #[test]
    fn final_vcs_demand_cancels_upstream_and_refs_reads() {
        let fixture = tempfile::tempdir().unwrap();
        let fake_git = fixture
            .path()
            .join(format!("git{}", std::env::consts::EXE_SUFFIX));
        assert!(
            Command::new("rustc")
                .args(["--edition", "2024"])
                .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pr_lookup_git.rs"))
                .arg("-o")
                .arg(fake_git)
                .status()
                .unwrap()
                .success()
        );
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear();
        for name in ["SystemRoot", "WINDIR", "TEMP", "TMP"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        let output = command
            .args([
                "--ignored",
                "--exact",
                "serve::git_fetch::tests::vcs_demand_git_reads_child_fixture",
            ])
            .env("PATH", fixture.path())
            .env("T3_A2_FETCH_FIXTURE", "1")
            .current_dir(fixture.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[tokio::test]
    #[ignore = "process-isolated fixture for final_vcs_demand_cancels_upstream_and_refs_reads"]
    async fn vcs_demand_git_reads_child_fixture() {
        if std::env::var_os("T3_A2_FETCH_FIXTURE").is_none() {
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        let stage = cwd.join("blocked-stage");
        std::fs::write(&stage, "fetch-upstream-held").unwrap();
        assert_eq!(
            release_during_git_read(cwd, |folder, demand| {
                fetch_if_stale(folder, folder, Some(demand))
            })
            .await,
            None
        );
        let fetching = repositories().get(cwd).unwrap().fetching.clone();
        assert!(fetching.lock().unwrap().is_empty());

        let retry = retain(cwd);
        let demand = Arc::downgrade(&retry);
        std::fs::write(&stage, "fetch-upstream-error").unwrap();
        assert_eq!(fetch_if_stale(cwd, cwd, Some(&demand)), None);
        assert!(fetching.lock().unwrap().is_empty());
        std::fs::write(&stage, "fetch-upstream-retry").unwrap();
        assert_eq!(fetch_if_stale(cwd, cwd, Some(&demand)), Some(0));
        assert_eq!(fetching.lock().unwrap()["origin"].failures, 0);
        drop(retry);

        let reader = retain(cwd);
        let demand = Arc::downgrade(&reader);
        std::fs::write(&stage, "refs-revision-before").unwrap();
        assert_eq!(revision(cwd, cwd, &demand), (0, false));
        let digest = repositories().get(cwd).unwrap().digest.clone().unwrap();
        drop(reader);
        std::fs::write(&stage, "refs-revision-held").unwrap();
        assert_eq!(
            release_during_git_read(cwd, |folder, demand| revision(folder, folder, demand)).await,
            (0, false)
        );
        assert_eq!(
            repositories().get(cwd).unwrap().digest.as_ref(),
            Some(&digest)
        );
        let reader = retain(cwd);
        let demand = Arc::downgrade(&reader);
        std::fs::write(&stage, "refs-revision-error").unwrap();
        assert_eq!(revision(cwd, cwd, &demand), (0, false));
        assert_eq!(
            repositories().get(cwd).unwrap().digest.as_ref(),
            Some(&digest)
        );
        std::fs::write(&stage, "refs-revision-retry").unwrap();
        assert_eq!(revision(cwd, cwd, &demand), (1, true));
        assert_eq!(revision(cwd, cwd, &demand), (1, false));
    }

    async fn release_during_git_read<T: Send + 'static>(
        cwd: &Path,
        read: impl FnOnce(&Path, &Weak<()>) -> T + Send + 'static,
    ) -> T {
        use std::io::{Read, Write};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        std::fs::write(
            cwd.join("child-address"),
            listener.local_addr().unwrap().to_string(),
        )
        .unwrap();
        let first = retain(cwd);
        let survivor = retain(cwd);
        let demand = Arc::downgrade(&first);
        let (done, result) = mpsc::channel();
        let folder = cwd.to_owned();
        let worker = std::thread::spawn(move || {
            done.send(read(&folder, &demand)).unwrap();
        });
        let guard = Duration::from_secs(5);
        let (socket, _) = tokio::time::timeout(guard, listener.accept())
            .await
            .expect("Git read did not start")
            .unwrap();
        let mut socket = socket.into_std().unwrap();
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(guard)).unwrap();
        let mut started = [0; 7];
        socket.read_exact(&mut started).unwrap();
        assert_eq!(&started, b"started");
        drop(first);
        socket.write_all(b"p").unwrap();
        let mut alive = [0; 5];
        socket.read_exact(&mut alive).unwrap();
        assert_eq!(&alive, b"alive");
        drop(survivor);
        let cancelled = result.recv_timeout(guard);
        if cancelled.is_err() {
            let _ = socket.write_all(b"x");
        }
        worker.join().unwrap();
        let result = cancelled.expect("Git read survived final release");
        let closed = socket.read(&mut [0]);
        assert!(
            matches!(closed, Ok(0))
                || closed.is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionReset)
        );
        result
    }

    #[test]
    fn new_fetch_demand_does_not_inherit_a_released_schedule() {
        let root = tempfile::tempdir().unwrap();
        let common = root.path();
        let first = retain(common);
        let deadline = Instant::now() + DEFAULT_INTERVAL;
        repositories().get_mut(common).unwrap().next = Some(deadline);
        let peer = retain(common);
        assert_eq!(repositories().get(common).unwrap().next, Some(deadline));
        drop(first);
        let another = retain(common);
        assert_eq!(repositories().get(common).unwrap().next, Some(deadline));
        drop(peer);
        drop(another);
        let restarted = retain(common);
        let next = repositories().get(common).unwrap().next;
        drop(restarted);
        repositories().remove(common);
        assert!(
            next.is_none(),
            "new demand must start with an immediate poll"
        );
    }

    #[test]
    fn paused_poll_releases_its_schedule_when_demand_ends() {
        let root = tempfile::tempdir().unwrap();
        let common = root.path().join("repository");
        let state = root.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let authority = Authority::new(&state, String::new(), "http://localhost".into()).unwrap();
        let held = retain(&common);
        let demand = Arc::downgrade(&held);
        repositories().get_mut(&common).unwrap().running = true;
        poll(&common, &common, &authority, false, &demand);
        {
            let repositories = repositories();
            let repository = repositories.get(&common).unwrap();
            assert!(!repository.running);
            assert!(
                repository.next.is_some(),
                "active paused demand keeps its schedule"
            );
            assert_eq!(repository.polls, 0);
        }
        drop(held);
        let restarted = retain(&common);
        repositories().get_mut(&common).unwrap().running = true;
        poll(&common, &common, &authority, false, &demand);
        {
            let repositories = repositories();
            let repository = repositories.get(&common).unwrap();
            assert!(!repository.running);
            assert!(
                repository.next.is_none(),
                "released poll must not delay new demand"
            );
            assert_eq!(repository.polls, 0);
        }
        drop(restarted);
        repositories().remove(&common);
    }

    #[test]
    fn released_fetch_demand_does_not_reuse_a_cached_result() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path();
        git(cwd, &["init", "-q", "-b", "main"]);
        git(
            cwd,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "first",
                "--allow-empty",
            ],
        );
        git(cwd, &["remote", "add", "origin", "unused.invalid"]);
        git(cwd, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        git(cwd, &["branch", "--set-upstream-to=origin/main"]);
        let held = retain(cwd);
        let demand = Arc::downgrade(&held);
        repositories()
            .get_mut(cwd)
            .unwrap()
            .fetching
            .lock()
            .unwrap()
            .insert(
                "origin".into(),
                Fetched {
                    until: Instant::now() + FRESH,
                    failures: 3,
                },
            );
        assert_eq!(fetch_if_stale(cwd, cwd, Some(&demand)), Some(3));
        drop(held);
        let restarted = retain(cwd);
        assert_eq!(fetch_if_stale(cwd, cwd, Some(&demand)), None);
        assert_eq!(fetch_if_stale(cwd, cwd, None), Some(3));
        drop(restarted);
        repositories().remove(cwd);
    }

    #[test]
    fn final_fetch_demand_cancels_without_backoff_and_reaps_the_child() {
        let root = tempfile::tempdir().unwrap();
        let first = retain(root.path());
        let peer = retain(root.path());
        let demand = Arc::downgrade(&first);
        drop(first);
        assert_eq!(demand.strong_count(), 1, "a peer still needs the fetch");
        let mut shared = quiet_git(root.path(), &["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(shared.try_wait().unwrap().is_none());
        drop(shared.stdin.take());
        let fetched = wait_for_fetch_with_demand(&mut shared, TIMEOUT, Some(&demand));
        assert_eq!(
            fetched,
            Some(true),
            "releasing one subscriber must let the peer's fetch finish"
        );
        assert!(shared.try_wait().unwrap().is_some());
        drop(peer);
        assert_eq!(demand.strong_count(), 0);
        let restarted = retain(root.path());
        assert_eq!(
            demand.strong_count(),
            0,
            "new demand cannot revive an old fetch"
        );
        let mut child = quiet_git(root.path(), &["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(child.try_wait().unwrap().is_none());
        let fetched = wait_for_fetch_with_demand(&mut child, TIMEOUT, Some(&demand));
        let status = child.try_wait().unwrap();
        if status.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(
            fetched, None,
            "cancellation must not become a failed fetch/backoff"
        );
        assert!(status.is_some(), "cancelled fetch child must be reaped");
        drop(restarted);
        repositories().remove(root.path());
    }

    #[test]
    fn fetch_timeout_kills_and_reaps_the_child() {
        let root = tempfile::tempdir().unwrap();
        let mut child = quiet_git(root.path(), &["hash-object", "--stdin"])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(child.try_wait().unwrap().is_none());
        let fetched = wait_for_fetch(&mut child, Duration::ZERO);
        let status = child.try_wait().unwrap();
        if status.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert!(!fetched);
        assert!(status.is_some(), "timed-out fetch child must be reaped");
    }

    #[test]
    fn the_interval_follows_the_setting_then_the_profile() {
        assert_eq!(interval(&json!({})), DEFAULT_INTERVAL);
        let saver = json!({"backgroundActivity":{"profile":"battery-saver"}});
        assert_eq!(interval(&saver), Duration::ZERO);
        let custom = json!({"backgroundActivity":{"profile":"custom","baseProfile":"battery-saver",
            "overrides":{"automaticGitFetchInterval":90_000}}});
        assert_eq!(interval(&custom), Duration::from_secs(90));
    }

    fn git(cwd: &Path, args: &[&str]) -> String {
        let (code, out, error) = git_cmd(cwd, args).unwrap();
        assert_eq!(code, 0, "git {args:?}: {error}");
        out.trim().to_owned()
    }

    #[test]
    fn only_a_clean_default_branch_that_is_behind_is_pulled() {
        let root = tempfile::tempdir().unwrap();
        let at = |name: &str| root.path().join(name);
        let commit = |repository: &Path, message: &str| {
            git(
                repository,
                &[
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@example.invalid",
                    "commit",
                    "-qm",
                    message,
                    "--allow-empty",
                ],
            );
        };
        git(
            root.path(),
            &["init", "-q", "--bare", "-b", "main", "origin.git"],
        );
        git(root.path(), &["clone", "-q", "origin.git", "theirs"]);
        commit(&at("theirs"), "first");
        git(&at("theirs"), &["push", "-q", "origin", "HEAD:main"]);
        git(root.path(), &["clone", "-q", "origin.git", "mine"]);
        let mine = at("mine");
        assert!(!pull(&mine), "nothing to pull");
        commit(&at("theirs"), "second");
        git(&at("theirs"), &["push", "-q", "origin", "HEAD:main"]);
        assert_eq!(fetch(&mine), Some(true));
        std::fs::write(mine.join("draft"), "x").unwrap();
        assert!(!pull(&mine), "uncommitted work");
        std::fs::remove_file(mine.join("draft")).unwrap();
        git(&mine, &["switch", "-qc", "side", "--track", "origin/main"]);
        assert!(!pull(&mine), "not the default branch");
        git(&mine, &["switch", "-q", "main"]);
        assert!(pull(&mine));
        assert_eq!(
            git(&mine, &["rev-parse", "HEAD"]),
            git(&at("theirs"), &["rev-parse", "HEAD"])
        );
    }
}
