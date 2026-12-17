//! `subscribeVcsStatus` and `subscribeVcsBranch`. Node pushes from its status
//! broadcaster; here each stream reads git again once something it can see has
//! moved: a Git call or file write through this server, a settled run, or the
//! repository's own HEAD, index and fetch state.

use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, failure, json, reply_frame, scope_denied,
};
use crate::serve::git_vcs;
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        LazyLock, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::SystemTime,
};

static CHANGES: AtomicU64 = AtomicU64::new(0);

/// The folders whose change totals a full status stream is showing, on any connection.
static TOTALS: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);

struct Demand(PathBuf);

impl Demand {
    fn new(folder: PathBuf) -> Self {
        if let Ok(mut totals) = TOTALS.lock() {
            *totals.entry(folder.clone()).or_default() += 1;
        }
        Self(folder)
    }
}

impl Drop for Demand {
    fn drop(&mut self) {
        if let Ok(mut totals) = TOTALS.lock()
            && let Some(count) = totals.get_mut(&self.0)
        {
            *count -= 1;
            if *count == 0 {
                totals.remove(&self.0);
            }
        }
    }
}

fn totals_wanted(folder: &Path) -> bool {
    TOTALS
        .lock()
        .is_ok_and(|totals| totals.contains_key(folder))
}

/// A call that may have changed a repository's status has finished.
pub(crate) fn changed() {
    CHANGES.fetch_add(1, Ordering::Relaxed);
}

#[derive(PartialEq)]
struct Stamp {
    changes: u64,
    settled: u64,
    polls: u64,
    /// Another stream asked for this folder's totals.
    totals: bool,
    files: [Option<(SystemTime, u64)>; 4],
}

impl Stamp {
    fn read(cwd: &Path) -> Self {
        let git = git_dir(cwd);
        Self {
            changes: CHANGES.load(Ordering::Relaxed),
            settled: crate::provider_jobs::settled_epoch(),
            polls: 0,
            totals: false,
            files: ["HEAD", "index", "FETCH_HEAD", "logs/HEAD"].map(|name| {
                let meta = std::fs::metadata(git.as_ref()?.join(name)).ok()?;
                Some((meta.modified().ok()?, meta.len()))
            }),
        }
    }
}

/// The folder holding `cwd`'s HEAD. A linked worktree's `.git` file names it.
fn git_dir(cwd: &Path) -> Option<PathBuf> {
    let dot = cwd
        .ancestors()
        .map(|folder| folder.join(".git"))
        .find(|path| path.exists())?;
    if dot.is_dir() {
        return Some(dot);
    }
    let link = std::fs::read_to_string(&dot).ok()?;
    Some(
        dot.parent()?
            .join(link.trim_end().strip_prefix("gitdir: ")?),
    )
}

/// Where the refs live, which linked worktrees share.
fn common_dir(cwd: &Path) -> Option<PathBuf> {
    let git = git_dir(cwd)?;
    std::fs::canonicalize(match std::fs::read_to_string(git.join("commondir")) {
        Ok(common) => git.join(common.trim()),
        Err(_) => git,
    })
    .ok()
}

pub(in crate::serve) fn refresh_upstream(cwd: &str, authority: &Arc<auth::Authority>) {
    let cwd = Path::new(cwd.trim());
    if let Some(common) = common_dir(cwd) {
        crate::serve::git_fetch::refresh(&common, cwd, authority);
    }
}

fn read_branch(cwd: &Path) -> Value {
    let Some(head) = git_dir(cwd).and_then(|git| std::fs::read_to_string(git.join("HEAD")).ok())
    else {
        return json!({"refName":null,"isRepo":false});
    };
    let mut name = head
        .trim_end()
        .strip_prefix("ref: refs/heads/")
        .map(str::to_owned);
    // A reftable repository keeps this placeholder here and the branch elsewhere.
    if name.as_deref() == Some(".invalid") {
        name = git_vcs::git_cmd(cwd, &["branch", "--show-current"])
            .ok()
            .map(|(_, out, _)| out.trim().to_owned())
            .filter(|out| !out.is_empty());
    }
    json!({"refName":name,"isRepo":true})
}

/// Splits one status read into the stream's local and remote halves. A `full`
/// read also looks up the pull request.
fn read_status(cwd: &Path, full: bool, with_changes: bool) -> Result<(Value, Value), Value> {
    let mut local = git_vcs::vcs_refresh_status(cwd, with_changes)?;
    if full {
        let default = git_vcs::default_branch(cwd);
        crate::serve::git_pr::apply(cwd, &mut local, default, false);
    }
    let mut remote = serde_json::Map::new();
    if let Some(status) = local.as_object_mut() {
        for key in [
            "hasUpstream",
            "aheadCount",
            "behindCount",
            "aheadOfDefaultCount",
            "pr",
        ] {
            if let Some(value) = status.remove(key) {
                remote.insert(key.to_owned(), value);
            }
        }
    }
    let remote = if local["isRepo"] == true {
        Value::Object(remote)
    } else {
        Value::Null
    };
    Ok((local, remote))
}

pub(super) struct Watch {
    cwd: PathBuf,
    /// `None` for the branch-only stream.
    include_remote: Option<bool>,
    /// Held while a full status stream is open.
    _demand: Option<Demand>,
    fetch_demand: Option<Arc<()>>,
    _pr_demand: Option<crate::serve::git_pr::Demand>,
    /// The canonical `cwd`, to find other streams' demand by.
    folder: PathBuf,
    seen: Option<Stamp>,
    /// `Err(None)` is a session that may no longer read.
    reading: Option<tokio::task::JoinHandle<Result<(Value, Value), Option<Value>>>>,
    sent: Option<(Value, Value)>,
    waiting_for_ack: bool,
}

impl Drop for Watch {
    fn drop(&mut self) {
        // Abort queued reads. An active refs scan observes release of the shared demand.
        if let Some(reading) = &self.reading {
            reading.abort();
        }
    }
}

impl Watch {
    pub(super) fn new(input: &Value) -> Option<Self> {
        let payload = &input["payload"];
        let cwd = payload["cwd"]
            .as_str()
            .filter(|cwd| !cwd.trim().is_empty())?;
        let include_remote = match input["tag"].as_str()? {
            "subscribeVcsBranch" => None,
            "subscribeVcsStatus" => Some(match payload.get("includeRemote") {
                None => true,
                Some(include) => include.as_bool()?,
            }),
            _ => return None,
        };
        let cwd = PathBuf::from(cwd);
        let folder = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        Some(Self {
            _pr_demand: (include_remote == Some(true))
                .then(|| crate::serve::git_pr::retain(&folder)),
            fetch_demand: (include_remote == Some(true))
                .then(|| common_dir(&cwd))
                .flatten()
                .map(|common| crate::serve::git_fetch::retain(&common)),
            _demand: (include_remote == Some(true)).then(|| Demand::new(folder.clone())),
            folder,
            cwd,
            include_remote,
            seen: None,
            reading: None,
            sent: None,
            waiting_for_ack: false,
        })
    }

    pub(super) fn ack(&mut self) {
        self.waiting_for_ack = false;
    }

    pub(super) fn is_new(&self) -> bool {
        self.seen.is_none()
    }

    /// The events that bring the client from what it holds to this read.
    fn events(&mut self, local: Value, mut remote: Value) -> Vec<Value> {
        let mut events = Vec::new();
        match (self.include_remote, &self.sent) {
            (None, sent) => {
                if sent.as_ref().is_none_or(|(branch, _)| *branch != local) {
                    events.push(local.clone());
                }
            }
            (Some(include), sent) => {
                if !include {
                    remote = Value::Null;
                }
                // Node's snapshot has no remote half yet; it follows on its own.
                if sent.is_none() {
                    events.push(json!({"_tag":"snapshot","local":local,"remote":null}));
                }
                if sent
                    .as_ref()
                    .map_or(!remote.is_null(), |(_, old)| *old != remote)
                {
                    events.push(json!({"_tag":"remoteUpdated","remote":remote}));
                }
                if sent.as_ref().is_some_and(|(old, _)| *old != local) {
                    events.push(json!({"_tag":"localUpdated","local":local}));
                }
            }
        }
        self.sent = Some((local, remote));
        events
    }
}

pub(super) async fn update(
    watches: &mut BTreeMap<RpcId, Watch>,
    authority: &Arc<auth::Authority>,
    sid: &str,
    socket: &mut WebSocket,
) -> bool {
    let mut frames = Vec::new();
    let mut ended = Vec::new();
    for (id, watch) in watches.iter_mut() {
        // Like Node, only a full subscriber keeps the upstream fetched.
        let polled = (watch.include_remote == Some(true))
            .then(|| common_dir(&watch.cwd))
            .flatten();
        if let Some(common) = &polled {
            watch
                .fetch_demand
                .get_or_insert_with(|| crate::serve::git_fetch::retain(common));
            crate::serve::git_fetch::tick(common, &watch.cwd, authority);
        }
        if watch.waiting_for_ack {
            continue;
        }
        if let Some(reading) = watch.reading.take_if(|reading| reading.is_finished()) {
            match reading.await {
                Ok(Ok((local, remote))) => {
                    let events = watch.events(local, remote);
                    if !events.is_empty() {
                        watch.waiting_for_ack = true;
                        frames.push(json!({"_tag":"Chunk","requestId":id,"values":events}));
                    }
                }
                Ok(Err(cause)) => {
                    ended.push(id.clone());
                    frames.push(match cause {
                        Some(cause) => failure(id, cause),
                        None => scope_denied(id, READ_SCOPE),
                    });
                }
                Err(_) => {
                    ended.push(id.clone());
                    frames.push(super::super::exit(id, None));
                }
            }
        } else if watch.reading.is_none() {
            let mut stamp = Stamp::read(&watch.cwd);
            if let Some(common) = &polled {
                stamp.polls = crate::serve::git_fetch::polls(common);
            }
            stamp.totals = watch.include_remote == Some(false) && totals_wanted(&watch.folder);
            // Arriving demand reads again; departing demand waits for the next change, as in Node.
            if let Some(seen) = &mut watch.seen {
                seen.totals &= stamp.totals;
                if *seen == stamp {
                    continue;
                }
            }
            let totals = stamp.totals;
            watch.seen = Some(stamp);
            let (authority, sid) = (authority.clone(), sid.to_owned());
            let (cwd, include_remote) = (watch.cwd.clone(), watch.include_remote);
            let fetch_demand = watch.fetch_demand.as_ref().map(Arc::downgrade);
            // Off the socket loop: a large repository takes a while to read.
            watch.reading = Some(tokio::task::spawn_blocking(move || {
                if !authority.has_scope(&sid, READ_SCOPE) {
                    return Err(None);
                }
                match include_remote {
                    None => Ok((read_branch(&cwd), Value::Null)),
                    // Like Node, once one stream of a folder is full, every status stream
                    // of it gets the branch's change totals.
                    Some(full) => {
                        let (local, mut remote) =
                            read_status(&cwd, full, full || totals).map_err(Some)?;
                        if remote.is_object()
                            && let Some((common, demand)) = polled.zip(fetch_demand)
                        {
                            let (revision, moved) =
                                crate::serve::git_fetch::revision(&common, &cwd, &demand);
                            if moved {
                                // A client that reloads for this must not get the older list.
                                authority.git_refs.invalidate();
                            }
                            remote["refsRevision"] = revision.into();
                        }
                        Ok((local, remote))
                    }
                }
            }));
        }
    }
    for id in ended {
        watches.remove(&id);
    }
    for frame in frames {
        if socket.send(reply_frame(frame)).await.is_err() {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::super::{Lifecycle, Subscriptions};
    use super::*;

    #[test]
    fn ending_a_subscription_cancels_a_queued_status_read() {
        for ending in ["interrupt", "disconnect", "replace"] {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .max_blocking_threads(1)
                .build()
                .unwrap();
            let (started, ready) = std::sync::mpsc::channel();
            let (release, held) = std::sync::mpsc::channel();
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            runtime.block_on(async {
                let blocker = tokio::task::spawn_blocking(move || {
                    started.send(()).unwrap();
                    held.recv().unwrap();
                });
                ready.recv().unwrap();
                let directory = tempfile::tempdir().unwrap();
                let id = RpcId::Text("queued".into());
                let mut connection = Subscriptions::new(Lifecycle::default(), false);
                assert!(connection.start(
                    &id,
                    &json!({
                        "tag":"subscribeVcsStatus",
                        "payload":{"cwd":directory.path(),"includeRemote":false}
                    })
                ));
                let observed = ran.clone();
                connection.vcs.get_mut(&id).unwrap().reading =
                    Some(tokio::task::spawn_blocking(move || {
                        observed.store(true, Ordering::SeqCst);
                        Ok((Value::Null, Value::Null))
                    }));
                if ending == "interrupt" {
                    assert!(connection.interrupt(&id).is_some());
                    assert!(!connection.contains(&id));
                    assert!(connection.interrupt(&id).is_none());
                } else if ending == "replace" {
                    assert!(connection.start(
                        &id,
                        &json!({
                            "tag":"subscribeVcsBranch",
                            "payload":{"cwd":directory.path()}
                        })
                    ));
                    assert!(connection.contains(&id));
                    assert!(connection.vcs[&id].include_remote.is_none());
                    assert!(connection.vcs[&id].reading.is_none());
                }
                if ending != "replace" {
                    drop(connection);
                }
                release.send(()).unwrap();
                blocker.await.unwrap();
            });
            drop(runtime);
            assert!(
                !ran.load(Ordering::SeqCst),
                "released subscription must not start queued Git work (ending={ending})"
            );
        }
    }

    #[test]
    fn vcs_totals_demand_is_released_on_interrupt_and_connection_drop() {
        let directory = tempfile::tempdir().unwrap();
        let folder = std::fs::canonicalize(directory.path()).unwrap();
        std::fs::create_dir(folder.join(".git")).unwrap();
        let common = common_dir(&folder).unwrap();
        let input = json!({"tag":"subscribeVcsStatus","payload":{"cwd":folder}});
        let first = RpcId::Text("first".into());
        let second = RpcId::Text("second".into());
        let mut connection = Subscriptions::new(Lifecycle::default(), false);
        let mut peer = Subscriptions::new(Lifecycle::default(), false);
        assert!(!totals_wanted(&folder));
        let mut lightweight = Subscriptions::new(Lifecycle::default(), false);
        for tag in ["subscribeVcsBranch", "subscribeVcsStatus"] {
            let id = RpcId::Text(tag.into());
            assert!(lightweight.start(
                &id,
                &json!({"tag":tag,"payload":{"cwd":folder,"includeRemote":false}}),
            ));
            assert!(!totals_wanted(&folder));
        }
        assert!(connection.start(&first, &input));
        assert!(peer.start(&second, &input));
        let demand = {
            let held = crate::serve::git_fetch::retain(&common);
            Arc::downgrade(&held)
        };
        assert_eq!(demand.strong_count(), 2);
        assert_eq!(TOTALS.lock().unwrap().get(&folder), Some(&2));

        let exit = connection.interrupt(&first).unwrap();
        assert_eq!(exit["exit"]["cause"][0]["_tag"], "Interrupt");
        assert!(!connection.contains(&first));
        assert!(connection.interrupt(&first).is_none());
        assert_eq!(TOTALS.lock().unwrap().get(&folder), Some(&1));
        assert_eq!(demand.strong_count(), 1);
        assert!(peer.interrupt(&second).is_some());
        assert!(!totals_wanted(&folder));
        assert_eq!(demand.strong_count(), 0);
        assert!(lightweight.contains(&RpcId::Text("subscribeVcsBranch".into())));
        assert!(lightweight.contains(&RpcId::Text("subscribeVcsStatus".into())));
        drop(lightweight);
        assert!(!totals_wanted(&folder));

        assert!(connection.start(&first, &input));
        let restarted = {
            let held = crate::serve::git_fetch::retain(&common);
            Arc::downgrade(&held)
        };
        assert_eq!(restarted.strong_count(), 1);
        assert_eq!(demand.strong_count(), 0);
        assert!(totals_wanted(&folder));
        drop(connection);
        assert_eq!(restarted.strong_count(), 0);
        assert!(!totals_wanted(&folder));
    }
}
