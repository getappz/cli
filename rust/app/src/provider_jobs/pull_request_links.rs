//! A thread's pull request links: `thread.pull-request.link`/`unlink` as Node's decider applies
//! them, and the MCP link tools and `pullRequests.linkedThreads` over them.
use super::*;
use crate::forge_urls::{self, Key};
use crate::serve::pull_request_ci;
use chrono::{SecondsFormat, Utc};
use std::collections::{HashMap, HashSet};

pub(super) const COMMANDS: [&str; 2] = ["thread.pull-request.link", "thread.pull-request.unlink"];
const SOURCES: [&str; 5] = ["manual", "created", "agent", "stack", "stack-dismissed"];
const DISMISSED: &str = "stack-dismissed";
const PAGE_SIZE: usize = 50;
pub(crate) const CHILD_REPORT_NEXT: &str =
    "End your reply with: PR <full URL>, head <SHA>, checks and reviews <state>.";

/// A refusal with the code Node's tool reports.
pub(crate) type Refusal = (&'static str, String);

pub(super) fn visible(link: &Value) -> bool {
    link["source"] != DISMISSED
}

pub(super) fn key_of(link: &Value) -> Key {
    forge_urls::normalize(
        link["host"].as_str().unwrap_or_default(),
        link["repository"].as_str().unwrap_or_default(),
        link["number"].as_u64().unwrap_or_default(),
        link["url"].as_str(),
    )
}

/// The key of a legacy `linkedPullRequest` or `branchPullRequest`, which names no host.
fn legacy_key(linked: &Value) -> Key {
    let url = linked["url"].as_str().unwrap_or_default();
    let number = linked["number"].as_u64().unwrap_or_default();
    if let Some(parsed) =
        forge_urls::parse_change_request_url(url).filter(|parsed| parsed.number == number)
    {
        return forge_urls::normalize_link(&parsed);
    }
    let host = url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase));
    Key {
        host: host.unwrap_or_else(|| "unknown".into()),
        repository: linked["repository"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_lowercase(),
        number,
    }
}

fn new_link(key: &Key, url: &str, source: &str, at: &str) -> Value {
    json!({"host":key.host,"repository":key.repository,"number":key.number,"url":url,
        "source":source,"linkedAt":at,"snapshot":null,"stack":null})
}

/// `threadPullRequestsOf`: a thread saved before links existed holds one legacy link.
fn links_of(thread: &Value) -> Vec<Value> {
    if let Some(links) = thread["pullRequests"].as_array() {
        return links.clone();
    }
    let linked = &thread["linkedPullRequest"];
    if !linked.is_object() {
        return Vec::new();
    }
    let url = linked["url"].as_str().unwrap_or_default();
    vec![new_link(
        &legacy_key(linked),
        url,
        "manual",
        "1970-01-01T00:00:00.000Z",
    )]
}

struct Change<'a> {
    pub(crate) key: Key,
    /// `None` unlinks.
    link: Option<(&'a str, &'a str, Option<&'a str>)>,
}

/// Applies the command to the thread, as Node's decider does.
fn apply(thread: &mut Value, change: &Change, at: &str) {
    let links = links_of(thread);
    let existing = links.iter().position(|link| key_of(link) == change.key);
    let branch = thread["branchPullRequest"].clone();
    let branch_key = branch.is_object().then(|| legacy_key(&branch));
    let next = match change.link {
        Some((url, source, web_url)) => {
            let undismisses = existing.is_some_and(|i| links[i]["source"] == DISMISSED)
                && !matches!(source, "stack" | DISMISSED);
            if existing.is_some() && !undismisses {
                return;
            }
            let url = forge_urls::canonicalize_url(url);
            if existing.is_none()
                && links
                    .iter()
                    .any(|link| visible(link) && link["url"] == url.as_str())
            {
                return;
            }
            let mut link = match existing {
                Some(i) => {
                    let mut link = links[i].clone();
                    link["source"] = source.into();
                    link["url"] = url.into();
                    link
                }
                None => new_link(&change.key, &url, source, at),
            };
            if let Some(web_url) = web_url {
                link["repositoryWebUrl"] = web_url.into();
            }
            // A link hides the branch pull request, so the first one keeps it: always when the
            // user links, and for one opened here when it is in another repository.
            let keeps = source == "manual"
                || (source == "created"
                    && branch_key.as_ref().is_some_and(|branch| {
                        branch.host != change.key.host || branch.repository != change.key.repository
                    }));
            let mut next = Vec::new();
            if let Some(branch_key) = branch_key.filter(|branch_key| {
                keeps
                    && !links.iter().any(visible)
                    && *branch_key != change.key
                    && !links.iter().any(|link| key_of(link) == *branch_key)
            }) {
                let url = forge_urls::canonicalize_url(branch["url"].as_str().unwrap_or_default());
                next.push(new_link(&branch_key, &url, "manual", at));
            }
            next.extend(links.into_iter().filter(|link| key_of(link) != change.key));
            next.push(link);
            next
        }
        None => {
            let Some(existing) = existing else { return };
            // Clients show the branch's pull request when nothing is linked, so it needs a
            // tombstone too, or unlinking it brings it straight back.
            let tombstone = branch_key.as_ref() == Some(&change.key)
                || links[existing]["source"] == "stack"
                || !links[existing]["stack"].is_null()
                || links.iter().any(|link| {
                    link["host"]
                        .as_str()
                        .is_some_and(|h| h.to_lowercase() == change.key.host)
                        && link["repository"]
                            .as_str()
                            .is_some_and(|r| r.to_lowercase() == change.key.repository)
                        && link["stack"]["layers"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .any(|layer| layer["number"].as_u64() == Some(change.key.number))
                });
            let mut next = links;
            if tombstone {
                let link = &mut next[existing];
                if let Some(link) = link.as_object_mut()
                    && let Some(watch) = link.remove("watch")
                {
                    link.insert("endedWatch".into(), watch);
                }
                link["source"] = DISMISSED.into();
            } else {
                next.remove(existing);
            }
            next
        }
    };
    let legacy = &thread["linkedPullRequest"];
    let keeps_legacy = legacy.is_object() && {
        let key = legacy_key(legacy);
        next.iter().any(|link| visible(link) && key_of(link) == key)
    };
    if !keeps_legacy {
        thread["linkedPullRequest"] = Value::Null;
    }
    thread["pullRequests"] = next.into();
    thread["updatedAt"] = at.into();
}

fn now() -> String {
    chrono::DateTime::<Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    let text = |key: &str| {
        input[key]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    };
    let invalid = || "Invalid pull request link command";
    let command_id = text("commandId")
        .filter(|id| valid_browser_id(id))
        .ok_or_else(invalid)?;
    let thread_id = text("threadId")
        .filter(|id| valid_browser_id(id))
        .ok_or_else(invalid)?;
    let number = input["number"]
        .as_u64()
        .filter(|n| (1..(1 << 53)).contains(n))
        .ok_or_else(invalid)?;
    let host = text("host").ok_or_else(invalid)?;
    let repository = text("repository").ok_or_else(invalid)?;
    let link = if input["type"] == COMMANDS[0] {
        let source = text("source")
            .filter(|source| SOURCES.contains(source))
            .ok_or_else(invalid)?;
        Some((
            text("url").ok_or_else(invalid)?,
            source,
            text("repositoryWebUrl"),
        ))
    } else {
        None
    };
    let change = Change {
        key: forge_urls::normalize(host, repository, number, link.map(|(url, ..)| url)),
        link,
    };
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, command_id)?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let mut thread = organize::read_thread(&tx, thread_id)?;
    let at = now();
    apply(&mut thread, &change, &at);
    organize::save_thread(&tx, thread_id, "thread.pull-request-synced", &thread, &at)?;
    let result = control::commit(tx, thread_id, &key, input)?;
    publish_projection(thread_id);
    // A new link reads at once.
    if thread["pullRequests"].as_array().is_some_and(|links| {
        links.iter().any(|link| key_of(link) == change.key && link["snapshot"].is_null())
    }) {
        super::pull_request_sync::request(change.key.clone());
    }
    Ok(result)
}

/// The pull request a tool call names, resolved against the thread's project.
pub(crate) struct Target {
    pub(crate) key: Key,
    pub(crate) url: String,
}

impl Target {
    fn json(&self) -> Value {
        json!({"host":self.key.host,"repository":self.key.repository,"number":self.key.number,"url":self.url})
    }
}

/// `resolveTarget`: a URL, or a repository and number on the named or the project's host.
pub(crate) fn resolve(
    args: &Value,
    remote: Option<&forge_urls::Remote>,
) -> std::result::Result<Target, Refusal> {
    let refuse = |code, message: &str| Err((code, message.to_owned()));
    if let Some(url) = args["url"].as_str() {
        let Some(parsed) = forge_urls::parse_change_request_url(url.trim()) else {
            return refuse(
                "PullRequestUrlInvalidError",
                "This is not a recognised pull request URL. Pass repository and number instead.",
            );
        };
        return Ok(Target {
            key: forge_urls::normalize_link(&parsed),
            url: forge_urls::canonicalize_url(url.trim()),
        });
    }
    let (Some(repository), Some(number)) = (args["repository"].as_str(), args["number"].as_u64())
    else {
        return refuse(
            "PullRequestTargetIncompleteError",
            "Pass either url, or both repository and number.",
        );
    };
    let repository = repository.trim().to_lowercase();
    let host = args["host"]
        .as_str()
        .map(str::trim)
        .map(str::to_owned)
        .or_else(|| remote.map(forge_urls::Remote::change_request_host));
    let Some(host) = host.map(|host| host.to_lowercase()) else {
        return refuse(
            "PullRequestHostRequiredError",
            "This thread's project has no recognised remote. Pass host or url.",
        );
    };
    let Some(forge) = forge_urls::forge_for_host(&host, remote.and_then(|remote| remote.forge))
    else {
        return refuse(
            "PullRequestUrlUnavailableError",
            "This thread's project is on a host with no known pull request URL shape. Pass url.",
        );
    };
    let remote_url = remote.map(|remote| remote.url.as_str());
    let Some(url) = forge_urls::change_request_url(forge, &host, &repository, number, remote_url)
    else {
        return refuse(
            "PullRequestRepositoryInvalidError",
            "Pass repository as owner/repo, without the host.",
        );
    };
    Ok(Target {
        key: forge_urls::normalize(&host, &repository, number, Some(&url)),
        url: forge_urls::canonicalize_url(&url),
    })
}

fn project_remote(db: &Connection, project: &str) -> Result<Option<forge_urls::Remote>> {
    let root: Option<String> = db
        .query_row(
            "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
            [project],
            |row| row.get(0),
        )
        .optional()?;
    Ok(root.and_then(|root| {
        let root = Path::new(&root);
        // Node's project identity prefers `upstream` over `origin`.
        crate::serve::git_vcs::remote_url(root, "upstream")
            .or_else(|| crate::serve::git_vcs::origin_remote_url(root))
            .and_then(|url| forge_urls::parse_remote(&url))
    }))
}

/// 1-based position and size of each link's chain: native stacks first, then base branches that
/// are another link's head branch.
fn chains(links: &[Value]) -> Vec<(&'static str, Vec<&Value>, Vec<usize>)> {
    let links: Vec<&Value> = links.iter().filter(|link| visible(link)).collect();
    let id = |link: &Value| {
        let key = key_of(link);
        format!("{}/{}#{}", key.host, key.repository, key.number)
    };
    let mut chains = Vec::new();
    let mut placed = HashSet::new();
    let mut stacks: Vec<(String, Vec<&Value>)> = Vec::new();
    for link in &links {
        if link["stack"].is_null() {
            continue;
        }
        let key = key_of(link);
        let stack = format!(
            "{}/{}#stack:{}",
            key.host, key.repository, link["stack"]["id"]
        );
        match stacks.iter_mut().find(|(name, _)| *name == stack) {
            Some((_, members)) => members.push(link),
            None => stacks.push((stack, vec![link])),
        }
    }
    for (_, mut members) in stacks {
        let numbers: HashSet<u64> = members
            .iter()
            .filter_map(|m| m["number"].as_u64())
            .collect();
        // Saved snapshots can lag behind newer members of the same stack.
        let layers = members
            .iter()
            .filter_map(|member| member["stack"]["layers"].as_array())
            .rev()
            .max_by_key(|layers| {
                let covered = layers
                    .iter()
                    .filter(|l| l["number"].as_u64().is_some_and(|n| numbers.contains(&n)))
                    .count();
                (covered, layers.len())
            })
            .cloned()
            .unwrap_or_default();
        members.sort_by_key(|member| {
            layers
                .iter()
                .position(|l| l["number"] == member["number"])
                .unwrap_or(layers.len())
        });
        placed.extend(members.iter().map(|member| id(member)));
        let depths = (0..members.len()).collect();
        chains.push(("native", members, depths));
    }
    let remaining: Vec<&Value> = links
        .into_iter()
        .filter(|link| !placed.contains(&id(link)))
        .collect();
    let branch = |link: &Value, field: &str| {
        let key = key_of(link);
        link["snapshot"][field]
            .as_str()
            .map(|branch| format!("{}/{}:{branch}", key.host, key.repository))
    };
    // A head branch two links share names no parent.
    let mut heads: HashMap<String, Option<&Value>> = HashMap::new();
    for link in &remaining {
        if let Some(head) = branch(link, "headBranch") {
            heads
                .entry(head)
                .and_modify(|link| *link = None)
                .or_insert(Some(link));
        }
    }
    let mut children: HashMap<String, Vec<&Value>> = HashMap::new();
    let mut bases = Vec::new();
    for link in &remaining {
        let parent = branch(link, "baseBranch")
            .and_then(|base| heads.get(&base).copied().flatten())
            .filter(|parent| !std::ptr::eq(*parent, *link));
        match parent {
            Some(parent) => children.entry(id(parent)).or_default().push(link),
            None => bases.push(*link),
        }
    }
    for base in bases {
        let (mut layers, mut depths) = (Vec::new(), Vec::new());
        let mut pending = vec![(base, 0)];
        while let Some((link, depth)) = pending.pop() {
            if !placed.insert(id(link)) {
                continue;
            }
            layers.push(link);
            depths.push(depth);
            for child in children.get(&id(link)).into_iter().flatten().rev() {
                pending.push((child, depth + 1));
            }
        }
        if !layers.is_empty() {
            chains.push(("derived", layers, depths));
        }
    }
    chains
}

/// A total order that survives unlinking, so a cursor names a position rather than an index.
fn position(link: &Value) -> String {
    let text = |key: &str| link[key].as_str().unwrap_or_default();
    format!(
        "{} {} {} {:010}",
        text("linkedAt"),
        text("host"),
        text("repository"),
        link["number"].as_u64().unwrap_or_default()
    )
}

fn list(thread: &Value, cursor: Option<&str>, states: &[&str]) -> Value {
    let links = links_of(thread);
    let chains = chains(&links);
    let mut after: Vec<(String, &Value)> = links
        .iter()
        .filter(|link| visible(link))
        // An empty list is no filter: clients that fill every optional field send `[]`.
        .filter(|link| {
            states.is_empty()
                || states.contains(&link["snapshot"]["state"].as_str().unwrap_or("open"))
        })
        .map(|link| (position(link), link))
        .filter(|(position, _)| cursor.is_none_or(|cursor| position.as_str() > cursor))
        .collect();
    after.sort_by(|a, b| a.0.cmp(&b.0));
    let next = (after.len() > PAGE_SIZE).then(|| after[PAGE_SIZE - 1].0.clone());
    after.truncate(PAGE_SIZE);
    let page: HashSet<Key> = after.iter().map(|(_, link)| key_of(link)).collect();
    let entries: Vec<Value> = after
        .iter()
        .map(|(_, link)| {
            let key = key_of(link);
            let stack = chains.iter().find_map(|(kind, layers, depths)| {
                let index = layers.iter().position(|layer| key_of(layer) == key)?;
                (layers.len() > 1).then(|| json!({"kind":kind,"position":depths[index] + 1,"size":layers.len()}))
            });
            let snapshot = |field: &str| link["snapshot"][field].clone();
            json!({"host":key.host,"repository":link["repository"],"number":link["number"],"url":link["url"],
                "source":link["source"],"watching":!link["watch"].is_null(),"state":snapshot("state"),
                "title":snapshot("title"),"headBranch":snapshot("headBranch"),"baseBranch":snapshot("baseBranch"),
                "isDraft":snapshot("isDraft"),"stack":stack})
        })
        .collect();
    let chains: Vec<Value> = chains
        .iter()
        .filter(|(_, layers, _)| layers.iter().any(|layer| page.contains(&key_of(layer))))
        .map(|(kind, layers, _)| json!({"kind":kind,"numbers":layers.iter().map(|l| l["number"].clone()).collect::<Vec<_>>()}))
        .collect();
    json!({"pullRequests":entries,"chains":chains,"nextCursor":next})
}

/// `listLinkedPullRequestThreads`, over a reference whose host defaults to its project's.
pub(crate) fn linked_threads(dir: &Path, input: &Value) -> Result<Value> {
    let (Some(project), Some(repository), Some(number)) = (
        input["projectId"].as_str(),
        input["repository"].as_str(),
        input["number"].as_u64(),
    ) else {
        return Err("Invalid pull request reference".into());
    };
    let db = open(dir)?;
    let host = match input["host"].as_str() {
        Some(host) => host.to_owned(),
        None => match project_remote(&db, project)? {
            Some(remote) => remote.change_request_host(),
            None => return Ok(json!({"threads":[]})),
        },
    };
    let key = forge_urls::normalize(&host, repository, number, None);
    let mut statement = db.prepare(
        "SELECT t.thread_id,t.project_id,t.title,t.archived_at,
           (json_extract(t.payload_json,'$.settledAt') IS NOT NULL
             OR json_extract(t.payload_json,'$.settledOverride') IS 'settled'),
           link.value
         FROM orchestration_v2_projection_threads AS t
         JOIN json_each(t.payload_json,'$.pullRequests') AS link
         WHERE json_extract(link.value,'$.number')=?1
           AND json_extract(link.value,'$.source')!='stack-dismissed'
           AND t.deleted_at IS NULL
           AND json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
         ORDER BY t.updated_at DESC,t.thread_id ASC",
    )?;
    let rows = statement.query_map([number as i64], |row| {
        Ok((
            json!({"id":row.get::<_, String>(0)?,"projectId":row.get::<_, String>(1)?,
                "title":row.get::<_, String>(2)?,"archivedAt":row.get::<_, Option<String>>(3)?,
                "settled":row.get::<_, bool>(4)?}),
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut threads = Vec::new();
    for row in rows {
        let (thread, link) = row?;
        if key_of(&serde_json::from_str(&link)?) == key {
            threads.push(thread);
        }
    }
    Ok(json!({ "threads": threads }))
}

/// The caller's thread, and its project's remote unless the project is gone.
pub(crate) fn caller_thread(
    dir: &Path,
    principal: &McpPrincipal,
) -> std::result::Result<(Value, Option<Option<forge_urls::Remote>>), String> {
    let failed = "Could not read this thread's project.";
    let Some(thread_id) = principal.thread_id.as_deref() else {
        return Err("Pass threadId: this MCP client is not running inside a T3 thread.".into());
    };
    let db = open(dir).map_err(|_| failed)?;
    let thread: Option<String> = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|_| failed)?;
    let thread: Value = thread
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| format!("Thread {thread_id} was not found."))?;
    let project = thread["projectId"].as_str().unwrap_or_default();
    let live = db
        .query_row(
            "SELECT 1 FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
            [project],
            |_| Ok(()),
        )
        .optional()
        .map_err(|_| failed)?;
    let remote = match live {
        Some(()) => Some(project_remote(&db, project).map_err(|_| failed)?),
        None => None,
    };
    Ok((thread, remote))
}

fn no_project(repository: &str) -> String {
    format!(
        "No project in this environment is a checkout of {repository}, so its pull requests cannot be read here. Add one with t3_project_create."
    )
}

/// The caller's thread and its project's workspace root.
pub(crate) fn thread_and_root(
    dir: &Path,
    principal: &McpPrincipal,
) -> std::result::Result<(Value, String), String> {
    let (thread, _) = caller_thread(dir, principal)?;
    let root = open(dir)
        .and_then(|db| {
            Ok(db.query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
                [thread["projectId"].as_str().unwrap_or_default()],
                |row| row.get(0),
            )?)
        })
        .map_err(|_| "Could not read this thread's project.")?;
    Ok((thread, root))
}

/// Links the pull request the caller just opened or found to its thread.
pub(crate) fn link_opened(
    dir: &Path,
    principal: &McpPrincipal,
    url: &str,
    source: &str,
) -> std::result::Result<(), String> {
    let (_, remote) = caller_thread(dir, principal)?;
    let target = resolve(&json!({"url":url}), remote.flatten().as_ref()).map_err(|(_, why)| why)?;
    let thread_id = principal.thread_id.as_deref().unwrap_or_default();
    let input = json!({"type":COMMANDS[0],"commandId":format!("server:mcp-pr:{thread_id}:{}", id()),
        "threadId":thread_id,"host":target.key.host,"repository":target.key.repository,
        "number":target.key.number,"url":target.url,"source":source});
    dispatch(dir, &input, || true)
        .map(|_| ())
        .map_err(|_| "Could not link the pull request.".to_owned())
}

/// The host and `owner/name` of the repository the caller's thread works in.
pub(crate) fn thread_repository(
    dir: &Path,
    principal: &McpPrincipal,
) -> std::result::Result<(String, String), String> {
    let (_, remote) = caller_thread(dir, principal)?;
    let remote = remote.ok_or_else(|| no_project(""))?;
    let remote = remote.ok_or("This thread's project has no recognised remote.")?;
    let host = remote.change_request_host();
    if forge_urls::forge_for_host(&host, remote.forge) != Some(forge_urls::Forge::GitHub) {
        return Err("This server lists pull requests only on GitHub.".into());
    }
    let repository =
        repository_of(&remote.url).ok_or("This thread's project has no recognised remote.")?;
    Ok((host, repository))
}

/// The pull request a tool call names, defaulting to the one for the caller's branch.
pub(crate) fn locate(
    dir: &Path,
    args: &Value,
    principal: &McpPrincipal,
) -> std::result::Result<pull_request_ci::Target, String> {
    let (thread, remote) = caller_thread(dir, principal)?;
    let Some(remote) = remote else {
        let repository = args["repository"].as_str().unwrap_or_default();
        return Err(no_project(repository));
    };

    // Status sync sets branchPullRequest later, so a PR this thread just opened counts too,
    // unless it is another branch's.
    let links = links_of(&thread);
    let opened = links
        .iter()
        .rev()
        .find(|link| {
            link["source"] == "created"
                && (link["snapshot"].is_null()
                    || link["snapshot"]["headBranch"] == thread["branch"])
        })
        .filter(|_| thread["branchPullRequest"].is_null());
    let named = match args["number"].as_u64() {
        Some(number) => {
            let repository = args["repository"].as_str().map(str::to_owned).or_else(|| {
                remote
                    .as_ref()
                    .and_then(|remote| repository_of(&remote.url))
            });
            json!({"number":number,"repository":repository})
        }
        None => {
            let branch = Some(&thread["branchPullRequest"])
                .filter(|linked| !linked.is_null())
                .or(opened)
                .ok_or("This thread's branch has no known PR. Pass number, or open one with pull_request_create.")?;
            json!({"number":branch["number"],"repository":branch["repository"]})
        }
    };
    let target = resolve(&named, remote.as_ref()).map_err(|(_, message)| message)?;
    let forge =
        forge_urls::forge_for_host(&target.key.host, remote.and_then(|remote| remote.forge));
    if forge != Some(forge_urls::Forge::GitHub) {
        return Err("This server reaches pull requests only on GitHub.".into());
    }
    Ok(pull_request_ci::Target {
        project_id: thread["projectId"].as_str().unwrap_or_default().to_owned(),
        host: target.key.host,
        repository: target.key.repository,
        number: target.key.number,
        url: target.url,
        expect_head: opened
            .filter(|link| args["number"].is_null() && link["snapshot"].is_null())
            .map(|_| thread["branch"].clone()),
    })
}

/// The `owner/name` a remote URL points at.
fn repository_of(remote: &str) -> Option<String> {
    let path = match url::Url::parse(remote) {
        Ok(url) if url.has_host() => url.path().to_owned(),
        _ => remote.split_once(':')?.1.to_owned(),
    };
    let path = path.trim_matches('/').trim_end_matches(".git");
    path.contains('/').then(|| path.to_lowercase())
}

/// The link tools. Arguments have passed their schema.
pub(crate) fn mcp_call(
    dir: &Path,
    tool: &str,
    args: &Value,
    principal: &McpPrincipal,
    plan_caller: bool,
) -> std::result::Result<Value, Refusal> {
    let failed = |message: &str| {
        let message = message.to_owned();
        move |_: Box<dyn std::error::Error + Send + Sync>| ("invalid_request", message)
    };
    let watching = tool.ends_with("watch_pull_request");
    let failure = if watching {
        "Could not change whether the pull request is watched."
    } else if tool.starts_with("unlink") {
        "Could not unlink the pull request."
    } else if tool.starts_with("list") {
        "Could not list the pull request."
    } else {
        "Could not link the pull request."
    };
    let writes = tool != "list_thread_pull_requests";
    let caller = principal.thread_id.as_deref();
    let requested = args["threadId"].as_str();
    let db = open(dir).map_err(failed(failure))?;
    if writes && let Some(target) = requested.filter(|target| caller != Some(*target)) {
        organize::check_target_limits(&db, principal, plan_caller, target)?;
    }
    let thread_id = requested.or(caller).ok_or_else(|| {
        (
            "PullRequestThreadRequiredError",
            "Pass threadId: this MCP client is not running inside a T3 thread.".to_owned(),
        )
    })?;
    let thread: Option<String> = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread_id],
            |row| row.get(0),
        )
        .optional()
        .map_err(|error| failed(failure)(error.into()))?;
    let thread: Value = thread
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or_else(|| {
            (
                "thread_not_found",
                format!("Thread {thread_id} was not found."),
            )
        })?;
    let links = links_of(&thread);
    let linked = |key: &Key| {
        links
            .iter()
            .any(|link| visible(link) && key_of(link) == *key)
    };
    let next =
        (thread["lineage"]["relationshipToParent"] == "subagent").then_some(CHILD_REPORT_NEXT);
    let command = |kind: &str, key: &Key| {
        json!({"type":kind,"commandId":format!("server:mcp-pr:{thread_id}:{}", id()),"threadId":thread_id,
            "host":key.host,"repository":key.repository,"number":key.number})
    };
    let link = |target: &Target| {
        let mut input = command(COMMANDS[0], &target.key);
        input["url"] = target.url.as_str().into();
        input["source"] = "agent".into();
        dispatch(dir, &input, || true).map_err(failed(failure))
    };
    let unlink =
        |key: &Key| dispatch(dir, &command(COMMANDS[1], key), || true).map_err(failed(failure));
    let resolve_own = || {
        let remote = project_remote(&db, thread["projectId"].as_str().unwrap_or_default())
            .map_err(failed(failure))?;
        resolve(args, remote.as_ref())
    };
    let strings = |key: &str| {
        args[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
    };
    match tool {
        "watch_pull_request" | "unwatch_pull_request" => {
            let target = resolve_own()?;
            let watch = tool == "watch_pull_request";
            let set = super::pull_request_watch_reactor::set_watching(
                dir,
                thread_id,
                &target.key,
                &target.url,
                watch,
                args["until"].as_str(),
            )
            .map_err(|error| ("invalid_request", error.to_string()))?;
            let mut result = target.json();
            result["watching"] = set.watching.into();
            result["wasWatching"] = set.was_watching.into();
            if let Some(checks) = set.checks_state {
                result["checksState"] = checks.into();
            }
            if let Some(state) = set.state {
                result["state"] = state.into();
                result["next"] = format!("This PR is already {state}, so there is nothing to watch. Report that and end your turn.").into();
            } else if set.checks_state == Some("passing") {
                result["next"] = "Checks already pass on this head, so no wake will come for them. Act on that now; the watch still wakes you on later changes.".into();
            }
            Ok(result)
        }
        "link_pull_request" => {
            let target = resolve_own()?;
            let already = linked(&target.key);
            if !already {
                link(&target)?;
            }
            let mut result = target.json();
            result["alreadyLinked"] = already.into();
            if let Some(next) = next {
                result["next"] = next.into();
            }
            Ok(result)
        }
        "link_pull_requests" => {
            let mut targets: Vec<Target> = Vec::new();
            let mut invalid = Vec::new();
            for url in strings("urls") {
                match resolve(&json!({"url":url}), None) {
                    Err(_) => invalid.push(url.trim()),
                    Ok(target) if targets.iter().any(|seen| seen.key == target.key) => {}
                    Ok(target) => targets.push(target),
                }
            }
            let (already, fresh): (Vec<&Target>, Vec<&Target>) =
                targets.iter().partition(|t| linked(&t.key));
            for target in &fresh {
                link(target)?;
            }
            let grouped = |targets: &[&Target]| {
                group(
                    targets
                        .iter()
                        .map(|t| (format!("{}/{}", t.key.host, t.key.repository), &t.key, None)),
                )
            };
            let mut result = json!({"linked":grouped(&fresh),"alreadyLinked":grouped(&already),"linkedCount":targets.len()});
            if !invalid.is_empty() {
                result["invalidUrls"] = invalid.into();
            }
            if let Some(next) = next {
                result["next"] = next.into();
            }
            Ok(result)
        }
        "unlink_pull_request" => {
            let target = resolve_own()?;
            let was = linked(&target.key);
            if was {
                unlink(&target.key)?;
            }
            Ok(
                json!({"host":target.key.host,"repository":target.key.repository,"number":target.key.number,"wasLinked":was}),
            )
        }
        "unlink_pull_requests" => {
            let states = strings("states");
            let shown: Vec<&Value> = links.iter().filter(|link| visible(link)).collect();
            let matching: Vec<(Key, &str)> = shown
                .iter()
                .filter_map(|link| {
                    let state = link["snapshot"]["state"]
                        .as_str()
                        .filter(|state| states.contains(state))?;
                    Some((key_of(link), state))
                })
                .collect();
            for (key, _) in &matching {
                unlink(key)?;
            }
            let unlinked = group(matching.iter().map(|(key, state)| {
                (
                    format!("{}/{}/{state}", key.host, key.repository),
                    key,
                    Some(*state),
                )
            }));
            Ok(
                json!({"unlinked":unlinked,"unlinkedCount":matching.len(),"remaining":shown.len() - matching.len()}),
            )
        }
        _ => Ok(list(&thread, args["cursor"].as_str(), &strings("states"))),
    }
}

/// Numbers grouped by repository (and state) keep a large batch's result small.
fn group<'a>(items: impl Iterator<Item = (String, &'a Key, Option<&'a str>)>) -> Vec<Value> {
    let mut groups: Vec<(String, Value)> = Vec::new();
    for (name, key, state) in items {
        match groups.iter_mut().find(|(seen, _)| *seen == name) {
            Some((_, group)) => {
                if let Some(numbers) = group["numbers"].as_array_mut() {
                    numbers.push(key.number.into());
                }
            }
            None => {
                let mut group =
                    json!({"host":key.host,"repository":key.repository,"numbers":[key.number]});
                if let Some(state) = state {
                    group["state"] = state.into();
                }
                groups.push((name, group));
            }
        }
    }
    groups.into_iter().map(|(_, group)| group).collect()
}
