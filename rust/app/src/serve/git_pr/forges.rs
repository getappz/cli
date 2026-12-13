//! A branch's merge or pull requests on GitLab and Azure DevOps, read through `glab` and `az` as
//! Node's providers read them, in the shape the GitHub query answers with.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use url::Url;

/// One CLI run: the arguments, answered with its stdout.
pub(super) type Run<'a> = dyn Fn(Vec<String>) -> Result<String, String> + Sync + 'a;

/// What JavaScript's `encodeURIComponent` leaves alone.
const COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')');

fn encode(value: &str) -> String {
    utf8_percent_encode(value, COMPONENT).to_string()
}

fn text(value: &Value) -> Option<&str> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn entries(raw: &str, cli: &str) -> Result<Vec<Value>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(raw).map_err(|_| format!("{cli} returned an invalid list."))
}

fn project_path(project: &Value) -> Option<&str> {
    let namespace = &project["namespace"];
    text(&project["path_with_namespace"])
        .or_else(|| text(&project["pathWithNamespace"]))
        .or_else(|| text(&namespace["full_path"]))
        .or_else(|| text(&namespace["fullPath"]))
        .or_else(|| text(&namespace["path"]))
}

/// The path of each source project, asked for eight at a time as Node does.
fn project_paths(run: &Run, ids: &[u64]) -> HashMap<u64, String> {
    let mut paths = HashMap::new();
    for batch in ids.chunks(8) {
        std::thread::scope(|scope| {
            let asked: Vec<_> = batch
                .iter()
                .map(|&id| {
                    let path = scope.spawn(move || {
                        let raw = run(vec!["api".into(), format!("projects/{id}")]).ok()?;
                        let project: Value = serde_json::from_str(&raw).ok()?;
                        text(&project["path_with_namespace"]).map(str::to_owned)
                    });
                    (id, path)
                })
                .collect();
            paths.extend(
                asked
                    .into_iter()
                    .filter_map(|(id, path)| Some((id, path.join().ok()??))),
            );
        });
    }
    paths
}

/// `glab mr list` for one source branch. A `fork` head also asks for the path of a source project
/// the list names only by id.
pub(super) fn gitlab(
    run: &Run,
    branch: &str,
    open: bool,
    fork: bool,
) -> Result<Vec<Value>, String> {
    let mut args = vec!["mr", "list", "--source-branch", branch];
    if !open {
        args.push("--all");
    }
    args.extend(["--per-page", "100", "--output", "json"]);
    let listed = entries(
        &run(args.into_iter().map(str::to_owned).collect())?,
        "GitLab CLI",
    )?;
    let crosses = |entry: &Value| match (
        entry["source_project_id"].as_u64(),
        entry["target_project_id"].as_u64(),
    ) {
        (Some(source), Some(target)) => Some(source != target),
        _ => project_path(&entry["source_project"])
            .zip(project_path(&entry["target_project"]))
            .map(|(source, target)| !source.eq_ignore_ascii_case(target)),
    };
    let unnamed: BTreeSet<u64> = listed
        .iter()
        .filter(|entry| fork && crosses(entry) == Some(true))
        .filter(|entry| project_path(&entry["source_project"]).is_none())
        .filter_map(|entry| entry["source_project_id"].as_u64())
        .collect();
    let paths = project_paths(run, &unnamed.into_iter().collect::<Vec<_>>());
    Ok(listed
        .iter()
        .map(|entry| {
            let cross = crosses(entry);
            let source = project_path(&entry["source_project"])
                .map(str::to_owned)
                .or_else(|| paths.get(&entry["source_project_id"].as_u64()?).cloned());
            let state = entry["state"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            json!({
                "number": entry["iid"],
                "title": entry["title"],
                "url": entry["web_url"],
                "baseRefName": entry["target_branch"],
                "headRefName": entry["source_branch"],
                "headRefOid": entry["sha"],
                "state": match state.as_str() {
                    "merged" => "MERGED",
                    "closed" => "CLOSED",
                    _ => "OPEN",
                },
                "isDraft": entry["draft"] == true || entry["work_in_progress"] == true,
                "updatedAt": entry["updated_at"],
                "isCrossRepository": cross,
                "headRepository": { "nameWithOwner": source },
                "headRepositoryOwner": {
                    "login": source.as_deref().and_then(|path| path.split('/').next()),
                },
            })
        })
        .collect())
}

struct Scope {
    organization: String,
    project: String,
    repository: String,
}

/// The organization, project and repository an Azure remote names, as `az` takes them.
fn azure_scope(remote: &str) -> Option<Scope> {
    let spelled = if remote.contains("://") {
        remote.to_owned()
    } else {
        let (authority, path) = remote.split_once(':')?;
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        format!("ssh://{host}/{path}")
    };
    let url = Url::parse(&spelled).ok()?;
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let mut parts: Vec<String> = url
        .path()
        .strip_prefix('/')?
        .trim_end_matches('/')
        .split('/')
        .map(|part| Some(percent_decode_str(part).decode_utf8().ok()?.into_owned()))
        .collect::<Option<_>>()?;
    let legacy = host.ends_with(".visualstudio.com");
    let organization = match url.scheme() {
        "ssh" if host == "ssh.dev.azure.com" || host == "vs-ssh.visualstudio.com" => {
            if parts.len() != 4 || parts.remove(0) != "v3" {
                return None;
            }
            parts.remove(0)
        }
        "https" => {
            let organization = if host == "dev.azure.com" {
                (!parts.is_empty()).then(|| parts.remove(0))?
            } else {
                let organization = host.strip_suffix(".visualstudio.com")?;
                if organization.contains('.') {
                    return None;
                }
                if parts.first()?.eq_ignore_ascii_case("defaultcollection") {
                    parts.remove(0);
                }
                organization.to_owned()
            };
            if parts.len() == 2 && parts[0] == "_git" && !parts[1].is_empty() {
                parts.insert(0, parts[1].clone());
            }
            if parts.len() != 3 || parts[1] != "_git" {
                return None;
            }
            parts.remove(1);
            organization
        }
        _ => return None,
    };
    let [project, repository] = <[String; 2]>::try_from(parts).ok()?;
    // `az` replaces a value starting with `@` by the contents of that local file.
    let unsafe_part = |part: &String| {
        part.is_empty()
            || part.starts_with('@')
            || part.contains(|c: char| c.is_control() || matches!(c, '/' | '\\'))
    };
    if [&organization, &project, &repository]
        .into_iter()
        .any(unsafe_part)
    {
        return None;
    }
    Some(Scope {
        organization: if legacy {
            format!("https://{organization}.visualstudio.com")
        } else {
            format!("https://dev.azure.com/{}", encode(&organization))
        },
        project,
        repository,
    })
}

/// The pull request's page: the link Azure gives, else one built from the repository it names.
fn azure_web_url(entry: &Value) -> Option<String> {
    let number = entry["pullRequestId"].as_u64()?;
    if let Some(link) = text(&entry["_links"]["web"]["href"]) {
        return Some(link.to_owned());
    }
    let repository = &entry["repository"];
    if let Some(web) = text(&repository["webUrl"]) {
        return Some(format!(
            "{}/pullrequest/{number}",
            web.trim_end_matches('/')
        ));
    }
    let api = text(&entry["url"]);
    let organization = api.and_then(|api| {
        let url = Url::parse(api).ok()?;
        let mut segments = url.path_segments()?.filter(|segment| !segment.is_empty());
        let first = segments.clone().next()?;
        segments
            .any(|segment| segment.eq_ignore_ascii_case("_apis"))
            .then_some(())?;
        let host = url.host_str()?;
        let origin = url.origin().ascii_serialization();
        if host.eq_ignore_ascii_case("dev.azure.com") {
            Some(format!("{origin}/{first}"))
        } else {
            host.ends_with(".visualstudio.com").then_some(origin)
        }
    });
    let named = (
        organization,
        text(&repository["project"]["name"]),
        text(&repository["name"]),
    );
    match named {
        (Some(organization), Some(project), Some(name)) => Some(format!(
            "{organization}/{}/_git/{}/pullrequest/{number}",
            encode(project),
            encode(name)
        )),
        _ => api.map(str::to_owned),
    }
}

/// `az repos pr list` for one source branch, scoped to the repository `remote` names.
pub(super) fn azure(
    run: &Run,
    remote: &str,
    branch: &str,
    open: bool,
) -> Result<Vec<Value>, String> {
    let prefix = ["refs/heads/", "refs/pull/", "refs/tags/"]
        .into_iter()
        .find(|prefix| branch.starts_with(prefix))
        .unwrap_or("");
    let scope = azure_scope(remote);
    let mut args: Vec<String> = ["repos", "pr", "list", "--detect"]
        .map(str::to_owned)
        .to_vec();
    args.push(if scope.is_some() { "false" } else { "true" }.to_owned());
    args.push(format!(
        "--source-branch={prefix}{}",
        encode(&branch[prefix.len()..])
    ));
    let status = if open { "active" } else { "all" };
    args.extend(["--status", status, "--top", "100"].map(str::to_owned));
    if let Some(scope) = scope {
        args.extend(["--organization".to_owned(), scope.organization]);
        args.push(format!("--project={}", scope.project));
        args.push(format!("--repository={}", scope.repository));
    }
    let listed = entries(&run(args)?, "Azure CLI")?;
    let short = |name: &Value| {
        name.as_str()
            .map(|name| name.trim().trim_start_matches("refs/heads/").to_owned())
    };
    Ok(listed
        .iter()
        .map(|entry| {
            let status = entry["status"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            // The last change `az` reports: when it closed, else when it was opened.
            let updated = text(&entry["closedDate"]).or_else(|| text(&entry["creationDate"]));
            json!({
                "number": entry["pullRequestId"],
                "title": entry["title"],
                "url": azure_web_url(entry),
                "baseRefName": short(&entry["targetRefName"]),
                "headRefName": short(&entry["sourceRefName"]),
                "headRefOid": entry["lastMergeSourceCommit"]["commitId"],
                "state": match status.as_str() {
                    "completed" => "MERGED",
                    "abandoned" => "CLOSED",
                    _ => "OPEN",
                },
                "isDraft": entry["isDraft"],
                "updatedAt": updated,
                "isCrossRepository": !entry["forkSource"].is_null(),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    #[test]
    fn gitlab_asks_for_fork_projects_together() {
        let started = (Mutex::new(0), Condvar::new());
        let run = |args: Vec<String>| {
            if args[0] != "api" {
                return Ok(r#"[{"iid":1,"source_project_id":2,"target_project_id":1},
                    {"iid":2,"source_project_id":3,"target_project_id":1}]"#
                    .to_owned());
            }
            let (count, all) = &started;
            let mut count = count.lock().unwrap();
            *count += 1;
            all.notify_all();
            let (_count, wait) = all
                .wait_timeout_while(count, Duration::from_secs(5), |count| *count < 2)
                .unwrap();
            if wait.timed_out() {
                return Err("asked one at a time".to_owned());
            }
            Ok(format!(
                r#"{{"path_with_namespace":"{}/app"}}"#,
                &args[1][9..]
            ))
        };
        let found = gitlab(&run, "feature", false, true).unwrap();
        assert_eq!(found[0]["headRepository"]["nameWithOwner"], "2/app");
        assert_eq!(found[1]["headRepository"]["nameWithOwner"], "3/app");
    }

    #[test]
    fn gitlab_names_a_fork_head_by_asking_for_its_project() {
        let asked = Mutex::new(Vec::new());
        let run = |args: Vec<String>| {
            asked.lock().unwrap().push(args.join(" "));
            Ok(if args[0] == "api" {
                r#"{"path_with_namespace":"me/tools/app"}"#.to_owned()
            } else {
                r#"[{"iid":4,"title":"t","web_url":"u","source_branch":"feature",
                    "target_branch":"main","state":"opened","work_in_progress":true,
                    "source_project_id":2,"target_project_id":1}]"#
                    .to_owned()
            })
        };
        let found = gitlab(&run, "feature", false, true).unwrap();
        assert_eq!(found[0]["state"], "OPEN");
        assert_eq!(found[0]["isDraft"], true);
        assert_eq!(found[0]["isCrossRepository"], true);
        assert_eq!(found[0]["headRepository"]["nameWithOwner"], "me/tools/app");
        assert_eq!(found[0]["headRepositoryOwner"]["login"], "me");
        assert_eq!(
            *asked.lock().unwrap(),
            [
                "mr list --source-branch feature --all --per-page 100 --output json",
                "api projects/2"
            ]
        );
    }

    #[test]
    fn azure_lists_in_the_repository_the_remote_names() {
        let asked = Mutex::new(String::new());
        let run = |args: Vec<String>| {
            *asked.lock().unwrap() = args.join(" ");
            Ok(r#"[{"pullRequestId":7,"title":"t","status":"completed",
                "sourceRefName":"refs/heads/topic/a","targetRefName":"refs/heads/main",
                "creationDate":"2026-01-01T00:00:00Z","closedDate":"2026-01-02T00:00:00Z",
                "forkSource":null,"url":"https://dev.azure.com/org/_apis/git/pullRequests/7",
                "repository":{"name":"the app","project":{"name":"proj"}}}]"#
                .to_owned())
        };
        let found = azure(
            &run,
            "git@ssh.dev.azure.com:v3/org/proj/app",
            "topic/a",
            true,
        )
        .unwrap();
        assert_eq!(found[0]["state"], "MERGED");
        assert_eq!(found[0]["headRefName"], "topic/a");
        assert_eq!(found[0]["updatedAt"], "2026-01-02T00:00:00Z");
        assert_eq!(
            found[0]["url"],
            "https://dev.azure.com/org/proj/_git/the%20app/pullrequest/7"
        );
        assert_eq!(
            *asked.lock().unwrap(),
            "repos pr list --detect false --source-branch=topic%2Fa --status active --top 100 \
             --organization https://dev.azure.com/org --project=proj --repository=app"
        );
    }

    #[test]
    fn azure_reads_each_form_of_remote() {
        let read = |remote| {
            azure_scope(remote).map(|scope| [scope.organization, scope.project, scope.repository])
        };
        let legacy = ["https://org.visualstudio.com", "my proj", "app"].map(str::to_owned);
        assert_eq!(
            read("https://org.visualstudio.com/DefaultCollection/my%20proj/_git/app"),
            Some(legacy)
        );
        let short = ["https://dev.azure.com/org", "app", "app"].map(str::to_owned);
        assert_eq!(read("https://org@dev.azure.com/org/_git/app"), Some(short));
        assert_eq!(read("https://dev.azure.com/org/@file/_git/app"), None);
        assert_eq!(read("https://git.example/org/proj/_git/app"), None);
    }
}
