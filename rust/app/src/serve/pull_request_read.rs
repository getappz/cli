//! The `pull_request_read` tool, over the same reads the browser uses. GitHub only.
use super::{
    pull_request_ci::{self, Target},
    pull_requests,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::path::Path;

const CONVERSATION_PAGE_CHARS: usize = 32_000;
const THREAD_COMMENT_PAGES: usize = 4;
const DIFF_PAGE_FILES: usize = 100;

#[derive(Debug, PartialEq)]
pub(crate) enum Cursor {
    Diff(usize),
    /// Offsets into the unfiltered lists. `None` marks a list the read did not ask for.
    Conversation {
        threads: Option<usize>,
        comments: Option<usize>,
        include_resolved: bool,
    },
}

impl Cursor {
    fn encode(&self) -> String {
        let value = match self {
            Self::Diff(at) => json!({"diff":at.to_string()}),
            Self::Conversation {
                threads,
                comments,
                include_resolved,
            } => json!({"threads":threads,"comments":comments,"includeResolved":include_resolved}),
        };
        URL_SAFE_NO_PAD.encode(value.to_string())
    }

    pub(crate) fn decode(text: &str) -> Result<Self, String> {
        let invalid = "This cursor is not from this tool. Pass a nextCursor from its last result.";
        let value: Value = URL_SAFE_NO_PAD
            .decode(text.trim())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .ok_or(invalid)?;
        if let Some(at) = value["diff"].as_str() {
            return Ok(Self::Diff(at.parse().map_err(|_| invalid)?));
        }
        let offset = |key: &str| match &value[key] {
            Value::Null => Ok(None),
            at => at.as_u64().map(|at| Some(at as usize)).ok_or(invalid),
        };
        Ok(Self::Conversation {
            threads: offset("threads")?,
            comments: offset("comments")?,
            include_resolved: value["includeResolved"].as_bool().ok_or(invalid)?,
        })
    }
}

fn list<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value[key].as_array().map(Vec::as_slice).unwrap_or_default()
}

/// One page of review threads then comments, sized for an agent's context.
fn conversation_page(
    activity: &Value,
    threads_from: Option<usize>,
    comments_from: Option<usize>,
    include_resolved: bool,
) -> (Vec<&Value>, Vec<&Value>, Option<Cursor>) {
    let threads = list(activity, "reviewThreads");
    let comments = list(activity, "comments");
    let (mut page_threads, mut page_comments) = (Vec::new(), Vec::new());
    let mut size = 0;
    let mut fits = |item: &Value, empty: bool| {
        let next = size + item.to_string().len();
        let fits = next <= CONVERSATION_PAGE_CHARS || empty;
        if fits {
            size = next;
        }
        fits
    };
    let mut thread = threads_from.map(|at| at.min(threads.len()));
    let mut comment = comments_from.map(|at| at.min(comments.len()));
    // Review threads come first: they hold the feedback an agent acts on.
    while let Some(at) = thread.filter(|at| *at < threads.len()) {
        let next = &threads[at];
        if include_resolved || next["isResolved"] != true {
            if !fits(next, page_threads.is_empty()) {
                break;
            }
            page_threads.push(next);
        }
        thread = Some(at + 1);
    }
    let threads_done = thread.is_none_or(|at| at == threads.len());
    if threads_done {
        while let Some(at) = comment.filter(|at| *at < comments.len()) {
            let next = &comments[at];
            if !fits(next, page_threads.is_empty() && page_comments.is_empty()) {
                break;
            }
            page_comments.push(next);
            comment = Some(at + 1);
        }
    }
    let done = threads_done && comment.is_none_or(|at| at == comments.len());
    let next = (!done).then_some(Cursor::Conversation {
        threads: thread,
        comments: comment,
        include_resolved,
    });
    (page_threads, page_comments, next)
}

fn checks_summary(checks: &[Value]) -> Value {
    let (mut passed, mut pending, mut failed) = (0, 0, Vec::new());
    for check in checks {
        match check["status"].as_str() {
            Some("failure" | "cancelled") => failed.push(check["name"].clone()),
            Some("pending" | "action-required") => pending += 1,
            _ => passed += 1,
        }
    }
    json!({"passed":passed,"pending":pending,"failed":failed})
}

/// Whole files of the patch, from file `from`.
fn diff_page(patch: &str, from: usize) -> Value {
    let starts: Vec<usize> = patch
        .match_indices("diff --git ")
        .map(|(at, _)| at)
        .filter(|at| *at == 0 || patch.as_bytes()[at - 1] == b'\n')
        .collect();
    let start = match from {
        0 => 0,
        _ => starts.get(from).copied().unwrap_or(patch.len()),
    };
    let next = starts.get(from.saturating_add(DIFF_PAGE_FILES)).copied();
    json!({"patch":&patch[start..next.unwrap_or(patch.len())],"truncated":next.is_some(),
        "nextCursor":next.map(|_| Cursor::Diff(from + DIFF_PAGE_FILES).encode())})
}

fn comment(comment: &Value) -> Value {
    json!({"author":comment["author"]["login"],"body":comment["body"],"createdAt":comment["createdAt"]})
}

/// The error is the tool's whole message. Arguments have passed their schema.
pub(crate) fn call(
    dir: &Path,
    args: &Value,
    cursor: Option<Cursor>,
    target: &Target,
) -> Result<Value, String> {
    let failed = |error: Value| {
        let detail = error["requirement"]
            .as_str()
            .or_else(|| error["detail"].as_str())
            .or_else(|| error["reason"].as_str())
            .unwrap_or("GitHub request failed.");
        format!("Pull request operation read failed: {detail}")
    };
    let reference = json!({"projectId":target.project_id,"repository":target.repository,
        "number":target.number,"host":target.host,"allowStale":false});
    let read =
        |tag: &str, payload: &Value| pull_requests::handle(dir, tag, payload).map_err(failed);
    // A cursor continues the one section it came from, with that read's options.
    let asked = |section: &str| {
        list(args, "include")
            .iter()
            .any(|include| include == section)
    };
    let include_resolved = match cursor {
        Some(Cursor::Conversation {
            include_resolved, ..
        }) => include_resolved,
        _ => args["includeResolved"] == true,
    };
    let (threads_from, comments_from, diff_from) = match cursor {
        Some(Cursor::Diff(at)) => (None, None, Some(at)),
        Some(Cursor::Conversation {
            threads, comments, ..
        }) => (threads, comments, None),
        None => (
            asked("threads").then_some(0),
            asked("comments").then_some(0),
            asked("diff").then_some(0),
        ),
    };
    let section = |name: &str| cursor.is_none() && asked(name);

    let detail = read("pullRequests.detail", &reference)?;
    if target
        .expect_head
        .as_ref()
        .is_some_and(|expected| *expected != detail["headBranch"])
    {
        return Err(pull_request_ci::BRANCH_HAS_NONE.into());
    }
    let checks = pull_request_ci::check_runs(dir, target)?;
    let activity = read("pullRequests.activity", &reference)?;
    let threads = list(&activity, "reviewThreads");
    let mut result = json!({
        "host":target.host,"repository":target.repository,"number":target.number,"url":target.url,
        "title":detail["title"],"state":detail["state"],"isDraft":detail["isDraft"],
        "author":detail["author"]["login"],"headBranch":detail["headBranch"],
        "baseBranch":detail["baseBranch"],"headSha":detail["headSha"],
        "mergeability":detail["mergeability"],"behindBy":Value::Null,
        "autoMergeEnabled":detail["autoMergeEnabled"],"checks":checks_summary(&checks),
        "unresolvedThreads":threads.iter().filter(|thread| thread["isResolved"] != true).count(),
    });
    if activity["reviewThreadsTruncated"] == true {
        result["unresolvedThreadsTruncated"] = true.into();
    }
    if section("body") {
        result["body"] = detail["body"].clone();
    }
    if section("checks") {
        result["checkRuns"] = Value::Array(checks);
    }
    if threads_from.is_some() || comments_from.is_some() {
        let (page_threads, page_comments, next) =
            conversation_page(&activity, threads_from, comments_from, include_resolved);
        let mut conversation = json!({
            "truncated":(comments_from.is_some() && activity["commentsTruncated"] == true)
                || (threads_from.is_some() && activity["reviewThreadsTruncated"] == true),
            "nextCursor":next.map(|next| next.encode()),
        });
        if threads_from.is_some() {
            let mut shown = Vec::new();
            for thread in page_threads {
                let mut comments: Vec<Value> =
                    list(thread, "comments").iter().map(comment).collect();
                let mut after = thread["nextCommentsCursor"].clone();
                for _ in 0..THREAD_COMMENT_PAGES {
                    if !after.is_string() {
                        break;
                    }
                    let mut payload = reference.clone();
                    payload["threadId"] = thread["id"].clone();
                    payload["cursor"] = after.clone();
                    let Ok(page) = read("pullRequests.threadComments", &payload) else {
                        break;
                    };
                    comments.extend(list(&page, "comments").iter().map(comment));
                    after = page["nextCursor"].clone();
                }
                shown.push(
                    json!({"id":thread["id"],"path":thread["path"],"line":thread["line"],
                    "isResolved":thread["isResolved"],"isOutdated":thread["isOutdated"],
                    "comments":comments,"moreComments":after.is_string()}),
                );
            }
            conversation["reviewThreads"] = shown.into();
        }
        if comments_from.is_some() {
            conversation["comments"] = page_comments
                .into_iter()
                .map(|entry| {
                    let mut shown = comment(entry);
                    for key in ["id", "kind", "path", "reviewState"] {
                        shown[key] = entry[key].clone();
                    }
                    shown
                })
                .collect();
        }
        result["conversation"] = conversation;
    }
    if let Some(from) = diff_from {
        let diff = read("pullRequests.diff", &reference)?;
        result["diff"] = diff_page(diff["patch"].as_str().unwrap_or_default(), from);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_the_conversation_threads_first() {
        let long = "x".repeat(20_000);
        let activity = json!({
            "reviewThreads":[{"id":"a","isResolved":true},{"id":"b","body":long},{"id":"c","body":long}],
            "comments":[{"id":"d"}],
        });
        let (threads, comments, next) = conversation_page(&activity, Some(0), Some(0), false);
        assert_eq!((threads.len(), comments.len()), (1, 0));
        let next = Cursor::decode(&next.unwrap().encode()).unwrap();
        assert_eq!(
            next,
            Cursor::Conversation {
                threads: Some(2),
                comments: Some(0),
                include_resolved: false
            }
        );
        let (threads, comments, next) = conversation_page(&activity, Some(2), Some(0), false);
        assert_eq!((threads.len(), comments.len(), next), (1, 1, None));
        assert!(Cursor::decode("nope").is_err());
    }

    #[test]
    fn pages_a_diff_by_whole_files() {
        let patch: String = (0..101)
            .map(|n| format!("diff --git a/{n} b/{n}\n+diff --git inside\n"))
            .collect();
        let first = diff_page(&patch, 0);
        assert_eq!(first["truncated"], true);
        let next = Cursor::decode(first["nextCursor"].as_str().unwrap()).unwrap();
        assert_eq!(next, Cursor::Diff(100));
        let rest = diff_page(&patch, 100);
        assert_eq!(
            rest["patch"],
            "diff --git a/100 b/100\n+diff --git inside\n"
        );
        assert_eq!(rest["truncated"], false);
    }
}
