//! `subscribeVcsStatus` and `subscribeVcsBranch`. Node pushes from its status
//! broadcaster; here each stream reads git again once something it can see has
//! moved: a Git call or file write through this server, a settled run, or the
//! repository's own HEAD, index and fetch state.

use super::super::{
    Arc, READ_SCOPE, RpcId, Value, WebSocket, auth, failure, json, reply_frame, scope_denied,
};
use crate::serve::git_vcs;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

static CHANGES: AtomicU64 = AtomicU64::new(0);

/// A call that may have changed a repository's status has finished.
pub(crate) fn changed() {
    CHANGES.fetch_add(1, Ordering::Relaxed);
}

#[derive(PartialEq)]
struct Stamp {
    changes: u64,
    settled: u64,
    polls: u64,
    files: [Option<(SystemTime, u64)>; 4],
}

impl Stamp {
    fn read(cwd: &Path) -> Self {
        let git = git_dir(cwd);
        Self {
            changes: CHANGES.load(Ordering::Relaxed),
            settled: crate::provider_jobs::settled_epoch(),
            polls: 0,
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
    Some(match std::fs::read_to_string(git.join("commondir")) {
        Ok(common) => git.join(common.trim()),
        Err(_) => git,
    })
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

/// Splits one status read into the stream's local and remote halves.
fn read_status(cwd: &Path, with_changes: bool) -> Result<(Value, Value), Value> {
    let mut local = git_vcs::vcs_refresh_status(cwd, with_changes)?;
    if with_changes {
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
    seen: Option<Stamp>,
    /// `Err(None)` is a session that may no longer read.
    reading: Option<tokio::task::JoinHandle<Result<(Value, Value), Option<Value>>>>,
    sent: Option<(Value, Value)>,
    waiting_for_ack: bool,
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
        Some(Self {
            cwd: cwd.into(),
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
            if watch.seen.as_ref() == Some(&stamp) {
                continue;
            }
            watch.seen = Some(stamp);
            let (authority, sid) = (authority.clone(), sid.to_owned());
            let (cwd, include_remote) = (watch.cwd.clone(), watch.include_remote);
            // Off the socket loop: a large repository takes a while to read.
            watch.reading = Some(tokio::task::spawn_blocking(move || {
                if !authority.has_scope(&sid, READ_SCOPE) {
                    return Err(None);
                }
                match include_remote {
                    None => Ok((read_branch(&cwd), Value::Null)),
                    // Like Node, only a full subscriber gets the branch's change totals.
                    Some(full) => {
                        let (local, mut remote) = read_status(&cwd, full).map_err(Some)?;
                        if full
                            && remote.is_object()
                            && let Some(common) = common_dir(&cwd)
                        {
                            let (revision, moved) = crate::serve::git_fetch::revision(&common, &cwd);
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
