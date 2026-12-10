use crate::mcp_client::Client;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};
mod write;

/// A blank path resolves to the current folder, which the user did not name.
const BLANK_PROJECT: &str = "The project cannot be empty.";
/// A `beforePosition` past every item, so a read starts at the newest.
const NEWEST_POSITION: i64 = (1 << 53) - 1;

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "thread" {
        return None;
    }
    let action = args.get(1)?.to_str()?;
    if matches!(action, "start" | "send") {
        return Some(write::dispatch(action, &args[2..]));
    }
    if !matches!(action, "list" | "show") {
        return None;
    }
    Some(match read_command(action, &args[2..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    })
}
fn read_command(action: &str, args: &[OsString]) -> Result<(), String> {
    let mut base = None;
    let mut json = false;
    let mut project = ".";
    let mut count = 10usize;
    let mut positional = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let arg = arg.to_str().ok_or("Invalid command encoding")?;
        if arg == "--" {
            positional.extend(args.map(|s| s.to_str().unwrap_or("")));
            break;
        }
        let (k, v) = arg
            .split_once('=')
            .map_or((arg, None), |(k, v)| (k, Some(v)));
        match k {
            "--json" => {
                json = match v {
                    None | Some("true") => true,
                    Some("false") => false,
                    _ => return Err("Invalid value for --json".into()),
                }
            }
            "--base-dir" | "--project" | "--messages" => {
                let v = v
                    .or_else(|| args.next()?.to_str())
                    .ok_or_else(|| format!("Missing value for flag {k}"))?;
                match k {
                    "--base-dir" => base = Some(v),
                    "--project" if action == "list" => project = v,
                    "--messages" if action == "show" => {
                        count = v
                            .parse()
                            .map_err(|_| "Expected a nonnegative message count.")?
                    }
                    _ => return Err(format!("Unrecognized option {k}")),
                }
            }
            _ if arg.starts_with('-') => return Err(format!("Unrecognized option {arg}")),
            _ => positional.push(arg),
        }
    }
    if action == "list" && !positional.is_empty() || action == "show" && positional.len() != 1 {
        return Err(format!("Invalid arguments for thread {action}"));
    }
    if action == "show" && positional[0].trim().is_empty() {
        return Err(format!("'{}' is not a thread id.", positional[0]));
    }
    if action == "list" && project.trim().is_empty() {
        return Err(BLANK_PROJECT.into());
    }
    let mut client = Client::local_as(
        base,
        "t3 thread cli",
        "read-only",
        crate::mcp_client::SHORT_LEASE,
    )?;
    if action == "list" {
        let id = project_id(&mut client, project)?;
        let mut threads = pages(
            &mut client,
            "t3_thread_list",
            "threads",
            json!({"projectId":id,"includeSubagents":true}),
        )?;
        threads.retain(|v| v["relationshipToParent"] != "subagent");
        if json {
            println!("{}", json!(threads));
        } else {
            for t in threads {
                println!(
                    "{}  {:11}  {}",
                    text(&t, "threadId"),
                    text(&t, "status"),
                    text(&t, "title")
                )
            }
        }
        return Ok(());
    }
    show(&mut client, positional[0].trim(), count, json)
}
fn pages(
    client: &mut Client,
    tool: &str,
    field: &str,
    mut args: Value,
) -> Result<Vec<Value>, String> {
    let mut rows = Vec::new();
    let mut cursor = 0;
    args["limit"] = 100.into();
    loop {
        args["cursor"] = cursor.into();
        let page = client.tool(tool, args.clone())?;
        rows.extend(
            page[field]
                .as_array()
                .ok_or("Invalid page")?
                .iter()
                .cloned(),
        );
        match page.get("nextCursor") {
            Some(Value::Null) => return Ok(rows),
            Some(v) if v.as_u64().is_some_and(|n| n > cursor) => cursor = v.as_u64().unwrap(),
            _ => return Err("Invalid page cursor".into()),
        }
    }
}
fn canonical(path: &Path) -> PathBuf {
    if let Ok(p) = path.canonicalize() {
        return p;
    }
    let mut existing = path;
    while !existing.exists() {
        let Some(parent) = existing.parent() else {
            return path.into();
        };
        existing = parent
    }
    existing
        .canonicalize()
        .unwrap_or_else(|_| existing.into())
        .join(path.strip_prefix(existing).unwrap())
}
fn project_id(client: &mut Client, identifier: &str) -> Result<String, String> {
    let projects = pages(client, "t3_project_list", "projects", json!({}))?;
    if projects.iter().any(|p| p["id"] == identifier) {
        return Ok(identifier.into());
    }
    let requested =
        std::path::absolute(crate::policy_cli::expand(identifier)).map_err(|e| e.to_string())?;
    let target = canonical(&requested);
    let roots: Vec<_> = projects
        .iter()
        .map(|p| (p, canonical(Path::new(text(p, "workspaceRoot")))))
        .collect();
    let contains = |candidate: &Path| {
        let mut matches: Vec<_> = roots
            .iter()
            .filter(|(_, p)| candidate.starts_with(p))
            .collect();
        matches.sort_by_key(|(p, root)| {
            std::cmp::Reverse((
                root.components().count(),
                if requested.starts_with(text(p, "workspaceRoot")) {
                    text(p, "workspaceRoot").len()
                } else {
                    0
                },
            ))
        });
        matches
    };
    if let Some((p, _)) = contains(&target).first() {
        return Ok(text(p, "id").into());
    }
    let not_found = || {
        format!(
            "No Appz Studio project matches '{identifier}'. Pass a project id or a path inside a project."
        )
    };
    let cwd = target
        .ancestors()
        .find(|p| p.is_dir())
        .ok_or_else(not_found)?;
    let mut git = Command::new("git");
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
        "GIT_CEILING_DIRECTORIES",
    ] {
        git.env_remove(key);
    }
    let list = git
        .args(["worktree", "list", "--porcelain", "-z"])
        .current_dir(cwd)
        .output()
        .map_err(|_| not_found())?;
    if !list.status.success() {
        return Err(not_found());
    }
    let listing = String::from_utf8_lossy(&list.stdout);
    let checkouts: Vec<_> = listing
        .split("\0\0")
        .filter_map(|s| {
            let mut lines = s.split('\0');
            let path = lines.next()?.strip_prefix("worktree ")?;
            (!lines.any(|l| l == "bare" || l.starts_with("prunable")))
                .then(|| canonical(Path::new(path)))
        })
        .collect();
    let own = checkouts
        .iter()
        .filter(|p| target.starts_with(p))
        .max_by_key(|p| p.components().count())
        .ok_or_else(not_found)?;
    let suffix = target.strip_prefix(own).unwrap();
    let mut seen = HashSet::new();
    let mut options = vec![];
    for checkout in checkouts.iter().filter(|p| *p != own) {
        let matches = contains(&checkout.join(suffix));
        for (p, path) in &matches {
            if path.components().count() != matches[0].1.components().count() {
                break;
            }
            if seen.insert(text(p, "id")) {
                options.push(*p)
            }
        }
    }
    match options.as_slice() {
        [p] => Ok(text(p, "id").into()),
        [] => Err(not_found()),
        _ => Err(format!(
            "'{identifier}' is in a git worktree shared by several projects: {}. Pass a project id instead.",
            options
                .iter()
                .map(|p| format!("{} ({})", text(p, "title"), text(p, "id")))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}
fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}
fn timeline(client: &mut Client, id: &str, view: &str) -> Result<(Value, Vec<Value>), String> {
    let mut thread = client.tool(
        "t3_thread_read",
        json!({"threadId":id,"limit":1,"runLimit":1}),
    )?["thread"]
        .clone();
    let mut after = -1;
    let mut items = Vec::new();
    loop {
        let page=client.tool("t3_thread_read",json!({"threadId":id,"view":view,"limit":100,"runLimit":1,"maxCharsPerItem":20000,"afterPosition":after}))?;
        if let (Some(o), Some(n)) = (thread.as_object_mut(), page["thread"].as_object()) {
            o.extend(n.clone())
        }
        items.extend(
            page["items"]
                .as_array()
                .ok_or("Invalid thread timeline")?
                .iter()
                .cloned(),
        );
        if page["hasMore"] != true {
            break;
        }
        after = page["nextPosition"]
            .as_i64()
            .filter(|n| *n > after)
            .ok_or("Invalid timeline cursor")?;
    }
    Ok((thread, items))
}
/// Pages back from the newest item while `next` names another page size. Items
/// come back oldest first; `None` means the server predates `beforePosition`.
fn backward(
    mut read: impl FnMut(Value) -> Result<Value, String>,
    mut args: Value,
    mut limit: usize,
    mut next: impl FnMut(&[Value]) -> Option<usize>,
) -> Result<Option<(Value, Vec<Value>)>, String> {
    let mut before = NEWEST_POSITION;
    let mut thread = Value::Null;
    let mut pages = Vec::new();
    loop {
        args["beforePosition"] = before.into();
        args["limit"] = limit.into();
        let page = match read(args.clone()) {
            Ok(page) => page,
            Err(_) if pages.is_empty() => return Ok(None),
            Err(error) => return Err(error),
        };
        if pages.is_empty() && page.get("earlierPosition").is_none() {
            return Ok(None);
        }
        // Only the newest page carries pull request previews; later pages omit them.
        match (thread.as_object_mut(), page["thread"].as_object()) {
            (Some(thread), Some(older)) => thread.extend(older.clone()),
            _ => thread = page["thread"].clone(),
        }
        let items: Vec<_> = page["items"]
            .as_array()
            .ok_or("Invalid thread timeline")?
            .iter()
            .filter(|v| v["position"].as_i64().is_some_and(|p| p < before))
            .cloned()
            .collect();
        let wanted = next(&items);
        pages.push(items);
        // A cursor that does not move back would read forever.
        match (wanted, page["earlierPosition"].as_i64()) {
            (Some(wanted), Some(earlier)) if earlier < before => {
                (limit, before) = (wanted, earlier)
            }
            _ => break,
        }
    }
    pages.reverse();
    Ok(Some((thread, pages.concat())))
}
/// The newest items of `view`, oldest first. An older server is read forward in full.
fn newest(
    client: &mut Client,
    id: &str,
    view: &str,
    chars: usize,
    limit: usize,
    next: impl FnMut(&[Value]) -> Option<usize>,
) -> Result<(Value, Vec<Value>), String> {
    let args = json!({"threadId":id,"view":view,"runLimit":1,"maxCharsPerItem":chars});
    match backward(
        |args| client.tool("t3_thread_read", args),
        args,
        limit,
        next,
    )? {
        Some(read) => Ok(read),
        None => timeline(client, id, view),
    }
}
/// The newest item of `kind` that `run` produced.
fn run_item(
    client: &mut Client,
    id: &str,
    run: &Value,
    kind: &str,
) -> Result<Option<Value>, String> {
    let view = if kind == "assistant_message" {
        "messages"
    } else {
        "activity"
    };
    let found = |v: &Value| v["type"] == kind && v["runId"] == *run;
    // One character per item: only the match's text is wanted, and `full_text` reads it.
    let (_, items) = newest(client, id, view, 1, 100, |page| {
        (!page.iter().any(found)).then_some(100)
    })?;
    Ok(items.into_iter().rev().find(found))
}
fn full_text(client: &mut Client, id: &str, item: &Value) -> Result<String, String> {
    let mut item = item.clone();
    let mut output = text(&item, "text").to_owned();
    let mut last = 0;
    while item["textTruncated"] == true {
        let Some(offset) = item["nextTextOffset"].as_u64() else {
            break;
        };
        if offset <= last {
            return Err("Invalid text cursor".into());
        }
        last = offset;
        let page=client.tool("t3_thread_read",json!({"threadId":id,"itemId":item["itemId"],"textOffset":offset,"runLimit":1,"maxCharsPerItem":20000}))?;
        let Some(chunk) = page["items"]
            .as_array()
            .and_then(|a| a.iter().find(|v| v["itemId"] == item["itemId"]))
        else {
            break;
        };
        output.push_str(text(chunk, "text"));
        item = chunk.clone();
    }
    Ok(output)
}
fn show(client: &mut Client, id: &str, count: usize, as_json: bool) -> Result<(), String> {
    let message = |v: &Value| {
        matches!(
            v["type"].as_str(),
            Some("assistant_message" | "user_message")
        )
    };
    let mut found = 0;
    // Items can be long, so a page asks only for the messages still missing.
    let (thread, items) = newest(client, id, "messages", 20000, count.clamp(1, 100), |page| {
        found += page.iter().filter(|v| message(v)).count();
        (found < count).then(|| (count - found).min(100))
    })?;
    let mut latest: Vec<_> = items
        .iter()
        .rev()
        .filter(|v| message(v))
        .take(count)
        .collect();
    latest.reverse();
    let mut messages = vec![];
    for item in latest {
        messages.push(json!({"messageId":item["messageId"],"role":if item["type"]=="assistant_message"{"assistant"}else if item["createdBy"]=="system"{"system"}else{"user"},"runId":item["runId"],"text":full_text(client,id,item)?}));
    }
    let mut error = Value::Null;
    if !thread["latestRunId"].is_null()
        && matches!(
            text(&thread, "status"),
            "failed" | "cancelled" | "interrupted" | "rolled_back"
        )
    {
        if let Some(e) = run_item(client, id, &thread["latestRunId"], "error")? {
            error = full_text(client, id, &e)?.into()
        }
    }
    if as_json {
        println!(
            "{}",
            json!({"thread":thread,"messages":messages,"error":error})
        );
        return Ok(());
    }
    println!(
        "{}\n{}  {}  {}/{}",
        text(&thread, "title"),
        id,
        text(&thread, "status"),
        text(&thread, "providerInstanceId"),
        text(&thread, "model")
    );
    if let Some(worktree) = thread["worktreePath"].as_str() {
        println!(
            "{}  {worktree}",
            thread["branch"].as_str().unwrap_or("(no branch)")
        )
    }
    if let Some(n) = thread["pendingRequestCount"].as_u64().filter(|v| *v > 0) {
        println!("Waiting for {n} answer(s).")
    }
    if let Some(e) = error.as_str() {
        println!("Error: {e}")
    }
    for m in messages {
        println!("\n[{}]\n{}", text(&m, "role"), text(&m, "text"))
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A thread of `total` messages served the way `t3_thread_read` pages backward.
    fn page(total: i64, args: &Value) -> Value {
        let before = args["beforePosition"].as_i64().unwrap().min(total);
        let first = (before - args["limit"].as_i64().unwrap()).max(0);
        let items: Vec<_> = (first..before).map(|n| json!({"position":n})).collect();
        let mut thread = json!({"id":"t"});
        if before == total {
            thread["preview"] = "newest page only".into();
        }
        json!({"thread":thread,"items":items,"earlierPosition":if first > 0 {json!(first)} else {Value::Null}})
    }
    fn positions(items: &[Value]) -> Vec<i64> {
        items
            .iter()
            .map(|v| v["position"].as_i64().unwrap())
            .collect()
    }

    #[test]
    fn reads_only_the_newest_pages_and_keeps_them_in_order() {
        let mut limits = vec![];
        let mut found = 0;
        let (thread, items) = backward(
            |args| {
                limits.push(args["limit"].as_i64().unwrap());
                Ok(page(10_000, &args))
            },
            json!({}),
            3,
            |newest| {
                found += newest.len();
                (found < 6).then_some(3)
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(limits, [3, 3]);
        assert_eq!(positions(&items), [9994, 9995, 9996, 9997, 9998, 9999]);
        assert_eq!(thread["preview"], "newest page only");
    }

    #[test]
    fn stops_at_the_start_of_the_thread() {
        let (_, items) = backward(|args| Ok(page(3, &args)), json!({}), 2, |_| Some(2))
            .unwrap()
            .unwrap();
        assert_eq!(positions(&items), [0, 1, 2]);
    }

    #[test]
    fn a_cursor_that_does_not_move_back_ends_the_read() {
        let mut reads = 0;
        let (_, items) = backward(
            |_| {
                reads += 1;
                Ok(json!({"thread":{},"items":[{"position":5}],"earlierPosition":5}))
            },
            json!({}),
            1,
            |_| Some(1),
        )
        .unwrap()
        .unwrap();
        assert_eq!((reads, positions(&items)), (2, vec![5]));
    }

    #[test]
    fn a_server_without_backward_paging_is_left_to_the_forward_read() {
        for reply in [
            Err("Unexpected key beforePosition".to_owned()),
            Ok(json!({"thread":{},"items":[]})),
        ] {
            let read = backward(|_| reply.clone(), json!({}), 1, |_| None).unwrap();
            assert!(read.is_none(), "{reply:?}");
        }
    }
}
