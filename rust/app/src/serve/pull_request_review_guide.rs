//! Port of `PullRequestReviewGuideService.ts`: reads stored guides and writes new ones from a
//! scratch checkout of the pull request's head. GitHub only, like the reads it builds on.
use super::{auth::McpPrincipal, git_vcs, pull_requests};
use crate::{
    forge_urls,
    provider_jobs::{pull_request_links, review_guide},
    sqlite_writer::SqliteWriter,
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard},
    time::Duration,
};

mod change;
pub(crate) use change::clip;

const FETCH_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Runs in progress or failed, by server directory and pull request, with the claim that owns each.
static RUNS: LazyLock<Mutex<HashMap<(PathBuf, String), (String, Value)>>> =
    LazyLock::new(Default::default);

fn runs() -> MutexGuard<'static, HashMap<(PathBuf, String), (String, Value)>> {
    RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn failed(detail: impl ToString) -> Value {
    pull_requests::operation_error("generateReviewGuide", &detail.to_string())
}

fn now() -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// The checkout's own remote for a repository: `upstream`, else its `origin` fork.
fn own_remote(root: &Path, host: &str, repository: &str) -> Option<&'static str> {
    ["upstream", "origin"].into_iter().find(|name| {
        // The URL before or after `insteadOf`.
        let configured = git(root, &["config", "--get", &format!("remote.{name}.url")]).ok();
        [configured, git_vcs::remote_url(root, name)]
            .into_iter()
            .flatten()
            .filter_map(|url| pull_requests::parse_github_remote(url.trim()))
            .any(|(own_host, own)| {
                own_host.eq_ignore_ascii_case(host) && own.eq_ignore_ascii_case(repository)
            })
    })
}

struct Subject {
    project: String,
    root: PathBuf,
    host: String,
    repository: String,
    number: u64,
}

impl Subject {
    fn of(dir: &Path, payload: &Value) -> Result<Self, Value> {
        let unknown = || {
            pull_requests::operation_error("reviewGuide", "Could not identify this pull request's host.")
        };
        let project = payload["projectId"].as_str().unwrap_or_default();
        let db = super::shell::open(dir).map_err(|_| unknown())?;
        let root: String = db
            .query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL",
                [project],
                |row| row.get(0),
            )
            .map_err(|_| unknown())?;
        let root = PathBuf::from(root);
        let host = payload["host"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| {
                git_vcs::remote_url(&root, "upstream")
                    .or_else(|| git_vcs::origin_remote_url(&root))
                    .and_then(|url| forge_urls::parse_remote(&url))
                    .map(|remote| remote.change_request_host())
            })
            .ok_or_else(unknown)?;
        let number = payload["number"].as_u64().unwrap_or(0);
        let repository = payload["repository"].as_str().unwrap_or_default();
        let key = forge_urls::normalize(&host, repository, number, None);
        Ok(Self {
            project: project.to_owned(),
            root,
            host: key.host,
            repository: key.repository,
            number,
        })
    }

    fn key(&self, dir: &Path) -> (PathBuf, String) {
        (dir.to_owned(), format!("{}/{}#{}", self.host, self.repository, self.number))
    }

    /// The payload the pull request reads take, always fresh.
    fn reference(&self) -> Value {
        json!({"projectId":self.project,"repository":self.repository,"number":self.number,
            "host":self.host,"allowStale":false})
    }

    fn remote(&self) -> Result<&'static str, Value> {
        own_remote(&self.root, &self.host, &self.repository).ok_or_else(|| {
            failed("Guides are written from this project's checkout, and this pull request is in another repository. Write it from a project that is a checkout of that repository.")
        })
    }

    fn stored(&self, dir: &Path) -> Result<Value, Value> {
        let unreadable = || {
            pull_requests::operation_error("reviewGuide", "Could not read the stored review guide.")
        };
        let text: Option<String> = super::shell::open(dir)
            .map_err(|_| unreadable())?
            .query_row(
                "SELECT guide_json FROM pull_request_review_guides WHERE host=?1 AND repository=?2 AND number=?3",
                params![self.host, self.repository, self.number as i64],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| unreadable())?;
        match text {
            Some(text) => serde_json::from_str(&text).map_err(|_| unreadable()),
            None => Ok(Value::Null),
        }
    }
}

pub(crate) fn get(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let subject = Subject::of(dir, payload)?;
    let guide = subject.stored(dir)?;
    let detail = pull_requests::handle(dir, "pullRequests.detail", &subject.reference())?;
    let run = runs().get(&subject.key(dir)).map(|(_, run)| run.clone());
    Ok(json!({"guide":guide,"run":run,"currentHeadSha":detail["headSha"].as_str()}))
}

/// Starts a run, or joins the one already writing this head. The flag says whether it started.
pub(crate) fn generate(dir: &Path, payload: &Value) -> Result<(Value, bool), Value> {
    let config = review_guide::settings(dir)?;
    if config["reviewGuidesEnabled"] != true {
        return Err(failed("Review guides are off. Turn them on in Settings → Source control & issues."));
    }
    let subject = Subject::of(dir, payload)?;
    let remote = subject.remote()?;
    let head = |detail: &Value| detail["headSha"].as_str().map(str::to_owned);
    let detail = pull_requests::handle(dir, "pullRequests.detail", &subject.reference())?;
    let stored = subject.stored(dir)?;
    let current = head(&detail)
        .ok_or_else(|| failed("This host did not report the pull request's head commit."))?;
    // Re-read the head so a stale click cannot replace a newer head's run.
    let latest = pull_requests::handle(dir, "pullRequests.detail", &subject.reference())?;
    if head(&latest).as_deref() != Some(&current) {
        return Err(failed("The pull request changed while the guide was starting. Try again."));
    }
    let running = json!({"_tag":"Running","headSha":current,"startedAt":now()});
    let claim = uuid::Uuid::new_v4().to_string();
    let key = subject.key(dir);
    {
        let mut runs = runs();
        if let Some((_, run)) = runs.get(&key) {
            if run["_tag"] == "Running" && run["headSha"] == running["headSha"] {
                return Ok((json!({"guide":stored,"run":run,"currentHeadSha":current}), false));
            }
        }
        runs.insert(key.clone(), (claim.clone(), running.clone()));
    }
    let answer = json!({"guide":stored,"run":running,"currentHeadSha":current});
    let dir = dir.to_owned();
    std::thread::spawn(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write(&dir, &subject, remote, &detail, &current, &claim, &key)
        }))
        .unwrap_or_else(|_| Err("The review guide could not be written.".into()));
        let mut runs = runs();
        if runs.get(&key).is_none_or(|(owner, _)| *owner != claim) {
            return;
        }
        match outcome {
            Ok(()) => {
                runs.remove(&key);
            }
            Err(detail) => {
                eprintln!("Review guide generation failed for {}: {detail}", key.1);
                let run = json!({"_tag":"Failed","headSha":current,"failedAt":now(),
                    "detail":match detail.trim() { "" => "The review guide could not be written.", detail => detail }});
                runs.insert(key, (claim, run));
            }
        }
    });
    Ok((answer, true))
}

fn write(
    dir: &Path,
    subject: &Subject,
    remote: &str,
    detail: &Value,
    head: &str,
    claim: &str,
    key: &(PathBuf, String),
) -> Result<(), String> {
    let said = |error: Value| {
        error["detail"]
            .as_str()
            .unwrap_or("The review guide could not be written.")
            .to_owned()
    };
    let activity = pull_requests::handle(dir, "pullRequests.activity", &subject.reference()).map_err(said)?;
    let config = review_guide::settings(dir).map_err(said)?;
    let selection = review_guide::selection(&config, &subject.project).map_err(|e| e.to_string())?;
    let instructions = config["projectSettingsOverrides"][&subject.project]
        .get("reviewGuideInstructions")
        .unwrap_or(&config["reviewGuideInstructions"])
        .as_str()
        .unwrap_or_default();

    // A guide without its stack is still a guide.
    let stack = pull_requests::handle(dir, "pullRequests.stack", &subject.reference()).unwrap_or_default();
    let checkout = Checkout::new(dir, subject, remote, detail, head, claim, &stack)?;
    let base_branch = detail["baseBranch"].as_str().unwrap_or_default();
    let prompt = review_guide::prompt(&review_guide::Subject {
        number: subject.number,
        title: detail["title"].as_str().unwrap_or_default(),
        description: detail["body"].as_str().unwrap_or_default(),
        base_branch,
        base_commit: &checkout.base_commit,
        settled_review: &change::settled_review(&activity),
        instructions,
        stack: &checkout.stack,
    });
    let answer = review_guide::run(
        dir,
        &config,
        (&subject.project, &subject.root),
        &selection,
        &checkout.path,
        &prompt,
    )
        .map_err(|error| error.to_string())?;
    let guide: change::Guide = serde_json::from_value(answer)
        .map_err(|_| "The provider returned invalid structured output.".to_owned())?;
    let guide = change::normalize(guide, &checkout.change()?);
    drop(checkout);

    let mut stored = json!({"headSha":head,"generatedAt":now(),"modelSelection":selection});
    stored["stops"] = serde_json::to_value(guide.stops).map_err(|error| error.to_string())?;
    let text = stored.to_string();
    let (host, repository, number) = (subject.host.clone(), subject.repository.clone(), subject.number as i64);
    // Held across the write so a newer claim cannot take over between the check and the store.
    let runs = runs();
    if runs.get(key).is_none_or(|(owner, _)| owner != claim) {
        return Ok(());
    }
    SqliteWriter::for_dir(dir)
        .and_then(|writer| {
            writer.write(move |tx| {
                tx.execute(
                    "INSERT INTO pull_request_review_guides (host, repository, number, guide_json)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (host, repository, number) DO UPDATE SET guide_json = excluded.guide_json",
                    params![host, repository, number, text],
                )?;
                Ok(())
            })
        })
        .map_err(|_| "Could not store the review guide.".to_owned())
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    match git_vcs::git_cmd_within(cwd, args, None, FETCH_TIMEOUT)? {
        (0, out, _) => Ok(out),
        (_, _, error) => Err(error.trim().to_owned()),
    }
}

/// The commit a host reported as a pull request's head, fetched when this checkout lacks it.
fn fetch_head(root: &Path, remote: &str, number: u64, reported: &str, branch: &str) -> Result<String, String> {
    let fetch = |reference: &str| git(root, &["fetch", "--quiet", "--no-tags", "--", remote, reference]);
    let resolve = |revision: &str| {
        git(root, &["rev-parse", "--verify", &format!("{revision}^{{commit}}")])
            .map(|out| out.trim().to_owned())
    };
    let sha = reported.to_ascii_lowercase();
    if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("The host reported a head for #{number} that is not a commit hash."));
    }
    // rev-parse prefers same-named branches and tags over short hashes.
    let resolve_head = || {
        let commit = resolve(&sha)?;
        if commit.starts_with(&sha) {
            Ok(commit)
        } else {
            Err(format!("{sha} names {commit} here, a branch or tag rather than the commit."))
        }
    };
    let fetched = |reference: &str| fetch(reference).and_then(|_| resolve_head());
    let branch_ref = format!("refs/heads/{branch}");
    let mut failures = Vec::new();
    let mut found = None;
    for source in 0..4 {
        let (name, result) = match source {
            0 => ("local objects".to_owned(), resolve_head()),
            1 if sha.len() == 40 || sha.len() == 64 => ("the commit".to_owned(), fetched(&sha)),
            2 => (
                format!("branch {branch}"),
                git(root, &["check-ref-format", &branch_ref]).and_then(|_| fetched(&branch_ref)),
            ),
            3 => {
                let reference = format!("refs/pull/{number}/head");
                let result = fetched(&reference);
                (reference, result)
            }
            _ => continue,
        };
        match result {
            Ok(commit) => {
                found = Some(commit);
                break;
            }
            Err(error) => failures.push(format!("{name}: {error}")),
        }
    }
    found.ok_or_else(|| {
        format!("Could not find head {sha} of #{number}. {}", failures.join(" "))
    })
}

/// The pull request's head checked out beside the project, removed when dropped.
struct Checkout {
    root: PathBuf,
    path: PathBuf,
    base_commit: String,
    /// The stack's layers, bottom first, with each head as this checkout knows it.
    stack: Vec<Value>,
    _directory: tempfile::TempDir,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let path = self.path.to_string_lossy();
        if let Err(error) = git(&self.root, &["worktree", "remove", "--force", &path]) {
            eprintln!("Could not remove a review guide checkout: {error}");
        }
    }
}

/// The run's base ref, deleted however the checkout ends.
struct BaseRef<'a>(&'a Path, String);

impl Drop for BaseRef<'_> {
    fn drop(&mut self) {
        let _ = git(self.0, &["update-ref", "-d", &self.1]);
    }
}

impl Checkout {
    fn new(
        dir: &Path,
        subject: &Subject,
        remote: &str,
        detail: &Value,
        head: &str,
        run: &str,
        stack: &Value,
    ) -> Result<Self, String> {
        let root = &subject.root;
        let fetch = |reference: &str| git(root, &["fetch", "--quiet", "--no-tags", "--", remote, reference]);
        let resolve = |revision: &str| {
            git(root, &["rev-parse", "--verify", &format!("{revision}^{{commit}}")])
                .map(|out| out.trim().to_owned())
        };
        let base = detail["baseBranch"].as_str().unwrap_or_default();
        git(root, &["check-ref-format", "--branch", base])?;
        if base.starts_with('+') || base.contains(':') {
            return Err("The pull request's base branch name is not one git can fetch.".into());
        }
        // FETCH_HEAD is workspace-global; isolate this run's base from concurrent fetches.
        let base_ref = BaseRef(root, format!("refs/t3/review-guide/{run}/base"));
        fetch(&format!("+refs/heads/{base}:{}", base_ref.1))?;
        let base_tip = resolve(&base_ref.1)?;

        let branch = detail["headBranch"].as_str().unwrap_or_default();
        let commit = fetch_head(root, remote, subject.number, head, branch)?;
        let stack = stack["layers"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|layer| {
                let number = layer["number"].as_u64().unwrap_or(0);
                // The other layers are context, so a head that cannot be fetched is left out
                // rather than failing the run.
                let resolved = if number == subject.number {
                    Some(commit.clone())
                } else {
                    layer["headSha"].as_str().and_then(|sha| {
                        let branch = layer["headBranch"].as_str().unwrap_or_default();
                        fetch_head(root, remote, number, sha, branch)
                            .inspect_err(|error| {
                                eprintln!("Review guide could not read the head of stack layer #{number}: {error}")
                            })
                            .ok()
                    })
                };
                json!({"number":number,"title":layer["title"],"state":layer["state"],"headSha":resolved})
            })
            .collect();

        // Node's worktrees directory sits beside the server's state directory.
        let worktrees = dir.parent().unwrap_or(dir).join("worktrees");
        std::fs::create_dir_all(&worktrees).map_err(|error| error.to_string())?;
        let directory = tempfile::Builder::new()
            .prefix("review-guide-")
            .tempdir_in(&worktrees)
            .map_err(|error| error.to_string())?;
        let path = directory.path().join("checkout");
        // Scratch checkout for reading the change: repository hooks only slow or fail it.
        git(root, &["-c", "core.hooksPath=/dev/null", "worktree", "add", "--detach", "--quiet",
            &path.to_string_lossy(), &commit])?;
        let mut checkout = Self {
            root: root.clone(),
            path,
            base_commit: String::new(),
            stack,
            _directory: directory,
        };
        checkout.base_commit = git(&checkout.path, &["merge-base", &base_tip, "HEAD"])?.trim().to_owned();
        Ok(checkout)
    }

    fn change(&self) -> Result<change::Change, String> {
        let range = format!("{}...HEAD", self.base_commit);
        // Override user diff prefixes so the parser can find headers.
        let diff = |extra: &[&str]| {
            let mut args = vec!["-c", "core.quotePath=false", "diff", "--src-prefix=a/", "--dst-prefix=b/"];
            args.extend_from_slice(extra);
            args.push(&range);
            git(&self.path, &args)
        };
        Ok(change::parse(
            &diff(&["--name-only", "-z"])?,
            &diff(&["--unified=0", "--no-color", "--no-ext-diff", "--no-textconv"])?,
        ))
    }
}

/// `write_pull_request_guides` and `read_pull_request_guide`. Arguments have passed their schema.
pub(crate) fn mcp_call(dir: &Path, principal: &McpPrincipal, tool: &str, args: &Value) -> Result<Value, String> {
    let caller = pull_request_links::caller_thread(dir, principal).ok();
    let remote = caller.as_ref().and_then(|(_, remote)| remote.as_ref()?.as_ref());
    let caller_project = caller.as_ref().and_then(|(thread, _)| thread["projectId"].as_str());
    let projects = super::shell::open(dir)
        .ok()
        .and_then(|db| crate::project_cli::shell_projects(&db).ok())
        .ok_or("Could not list this environment's projects.")?;
    // A pull request is read and written through a project that is a checkout of it, the
    // caller's first.
    let holder = |host: &str, repository: &str| {
        let holds = |project: &&Value| {
            project["workspaceRoot"]
                .as_str()
                .is_some_and(|root| own_remote(Path::new(root), host, repository).is_some())
        };
        projects
            .iter()
            .find(|project| project["id"].as_str() == caller_project && holds(project))
            .or_else(|| projects.iter().find(holds))
            .and_then(|project| project["id"].as_str())
    };
    let unheld = |repository: &str| {
        format!("No project in this environment is a checkout of {repository}, so its pull requests cannot be read here. Add one with t3_project_create.")
    };
    let identity = |target: &pull_request_links::Target| {
        json!({"host":target.key.host,"repository":target.key.repository,
            "number":target.key.number,"url":target.url})
    };
    let payload = |project: &str, target: &pull_request_links::Target| {
        json!({"projectId":project,"host":target.key.host,"repository":target.key.repository,
            "number":target.key.number})
    };
    let detail = |error: Value| {
        error["detail"]
            .as_str()
            .or_else(|| error["requirement"].as_str())
            .or_else(|| error["reason"].as_str())
            .unwrap_or("GitHub request failed.")
            .to_owned()
    };

    if tool == "read_pull_request_guide" {
        let target = pull_request_links::resolve(args, remote).map_err(|(_, message)| message)?;
        let project = holder(&target.key.host, &target.key.repository)
            .or(caller_project)
            .ok_or_else(|| unheld(&target.key.repository))?;
        let read = get(dir, &payload(project, &target)).map_err(detail)?;
        let mut result = identity(&target);
        for key in ["guide", "run", "currentHeadSha"] {
            result[key] = read[key].clone();
        }
        result["stale"] = matches!(
            (read["guide"]["headSha"].as_str(), read["currentHeadSha"].as_str()),
            (Some(written), Some(current)) if written != current
        )
        .into();
        return Ok(result);
    }

    let write = |input: &Value| {
        let failure = |mut identity: Value, detail: String| {
            identity["outcome"] = "failed".into();
            identity["detail"] = detail.into();
            identity
        };
        let target = match pull_request_links::resolve(input, remote) {
            Ok(target) => target,
            Err((_, message)) => {
                let text = |key: &str| input[key].as_str().unwrap_or_default();
                let named = json!({"host":text("host"),"repository":text("repository"),
                    "number":input["number"].as_u64().unwrap_or(0),"url":text("url")});
                return failure(named, message);
            }
        };
        let mut result = identity(&target);
        let Some(project) = holder(&target.key.host, &target.key.repository) else {
            return failure(result, unheld(&target.key.repository));
        };
        match generate(dir, &payload(project, &target)) {
            Ok((_, started)) => {
                result["outcome"] = if started { "started" } else { "running" }.into();
                result["detail"] = Value::Null;
                result
            }
            Err(error) => failure(result, detail(error)),
        }
    };
    let guides: Vec<Value> = args["pullRequests"].as_array().into_iter().flatten().map(write).collect();
    Ok(json!({ "guides": guides }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_out_the_head_and_reads_its_change() {
        let temp = tempfile::tempdir().unwrap();
        let origin = temp.path().join("origin");
        let project = temp.path().join("project");
        std::fs::create_dir_all(&origin).unwrap();
        let run = |cwd: &Path, args: &[&str]| {
            let mut all = vec!["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"];
            all.extend_from_slice(args);
            git(cwd, &all).unwrap()
        };
        run(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("kept.txt"), "one\n").unwrap();
        run(&origin, &["add", "."]);
        run(&origin, &["commit", "-qm", "base"]);
        let base = run(&origin, &["rev-parse", "HEAD"]).trim().to_owned();
        run(temp.path(), &["clone", "-q", "origin", "project"]);
        // The head exists only on the remote, so the checkout has to fetch it.
        run(&origin, &["checkout", "-qb", "feature"]);
        std::fs::write(origin.join("kept.txt"), "one\ntwo\n").unwrap();
        std::fs::write(origin.join("new file.txt"), "new\n").unwrap();
        run(&origin, &["add", "."]);
        run(&origin, &["commit", "-qm", "head"]);
        let head = run(&origin, &["rev-parse", "HEAD"]).trim().to_owned();

        let subject = Subject {
            project: "p".into(),
            root: project.clone(),
            host: "github.com".into(),
            repository: "o/r".into(),
            number: 1,
        };
        let detail = json!({"baseBranch":"main","headBranch":"feature"});
        let state = temp.path().join("userdata");
        let stack = json!({"layers":[
            {"number":1,"headBranch":"feature","state":"open","headSha":head},
            {"number":2,"headBranch":"main","state":"merged","headSha":base},
            {"number":3,"headBranch":"gone","state":"open","headSha":"0123456789abcdef0123456789abcdef01234567"},
        ]});
        let checkout = Checkout::new(&state, &subject, "origin", &detail, &head, "run", &stack).unwrap();
        assert_eq!(
            checkout.stack.iter().map(|layer| layer["headSha"].as_str()).collect::<Vec<_>>(),
            [Some(head.as_str()), Some(base.as_str()), None]
        );
        assert!(checkout.path.starts_with(temp.path().join("worktrees")));
        let empty = serde_json::from_value(json!({"stops":[]})).unwrap();
        let guide = change::normalize(empty, &checkout.change().unwrap());
        assert_eq!(
            serde_json::to_value(guide).unwrap()["stops"][0]["files"],
            json!([{"path":"kept.txt"},{"path":"new file.txt"}])
        );
        let path = checkout.path.clone();
        drop(checkout);
        assert!(!path.exists());
        assert_eq!(git(&project, &["for-each-ref", "refs/t3"]).unwrap(), "");
    }
}
