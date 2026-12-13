//! Node's `thread.delete`: the thread goes with its side chats and the subagents working for it,
//! nested ones too.
use super::*;
use std::collections::BTreeSet;

/// Deleted threads and the attachments nothing else shows.
#[derive(Default)]
pub(crate) struct Deleted {
    pub(crate) threads: Vec<String>,
    pub(crate) files: BTreeSet<String>,
}

impl Deleted {
    /// What a committed deletion still owes outside the database.
    pub(crate) fn clear(&self, dir: &Path, mut release: impl FnMut(&str)) {
        for thread in &self.threads {
            release(thread);
            publish_projection(thread);
        }
        for file in &self.files {
            // The purge retries what stays behind, from the thread's `attachment.cleanup` effect.
            let _ = crate::serve::attachments::delete_stored(dir, file);
        }
    }
}

pub(crate) fn dispatch(
    dir: &Path,
    input: &Value,
    authorized: impl Fn() -> bool,
    release: impl FnMut(&str),
) -> Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields, rename_all = "camelCase")]
    struct Command {
        #[serde(rename = "type")]
        _kind: String,
        command_id: String,
        thread_id: String,
        only_if_unused: Option<bool>,
    }
    let command: Command = serde::Deserialize::deserialize(input)?;
    if !valid_browser_id(&command.command_id) || !valid_browser_id(&command.thread_id) {
        return Err("Invalid command or thread identifier".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, &command.command_id)?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let thread_id = command.thread_id.as_str();
    // A thread that is already gone takes another delete, as in Node.
    let deleted: Option<bool> = tx
        .query_row(
            "SELECT deleted_at IS NOT NULL FROM orchestration_v2_projection_threads
             WHERE thread_id=?1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(deleted) = deleted else {
        return Err(format!("No orchestration projection exists for thread {thread_id}.").into());
    };
    // A message sent since the client looked keeps the thread.
    let used: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1)
             OR EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE thread_id=?1)",
        [thread_id],
        |row| row.get(0),
    )?;
    let threads: Vec<String> = if deleted || (command.only_if_unused == Some(true) && used) {
        Vec::new()
    } else {
        tx.prepare(
            "WITH RECURSIVE taken(id) AS (
                 VALUES(?1)
                 UNION
                 SELECT child.thread_id FROM orchestration_v2_projection_threads AS child
                 JOIN taken ON json_extract(child.payload_json,'$.lineage.parentThreadId')=taken.id
                 WHERE child.deleted_at IS NULL
                   AND (json_extract(child.payload_json,'$.lineage.relationshipToParent')='subagent'
                     OR json_extract(child.payload_json,'$.lineage.sideChat')=1)
             )
             SELECT id FROM taken",
        )?
        .query_map([thread_id], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?
    };
    let at = now();
    let mut files = BTreeSet::new();
    for thread in &threads {
        let runs: Vec<String> = tx
            .prepare(
                "SELECT run_id FROM native_provider_jobs
                 WHERE thread_id=?1 AND state IN ('queued','running')",
            )?
            .query_map([thread], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        // A queued turn never starts. A running one stops once it sees its thread is gone.
        for run in runs {
            control::stop_native_job(&tx, thread, &run, true, None)?;
        }
        let payload: String = tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [thread],
            |row| row.get(0),
        )?;
        let cmd = if thread == thread_id {
            command.command_id.clone()
        } else {
            format!("{}:cascade:{thread}", command.command_id)
        };
        let payload = serde_json::from_str(&payload)?;
        files.extend(crate::project_cli::delete_thread(&tx, thread, &cmd, &at, payload)?);
    }
    let sequence: i64 = tx.query_row(
        "SELECT coalesce(max(sequence),0) FROM orchestration_events",
        [],
        |row| row.get(0),
    )?;
    let result = json!({"sequence": sequence});
    save_receipt(&tx, &key, input, &result)?;
    tx.commit()?;
    worker::notify();
    Deleted { threads, files }.clear(dir, release);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::*;

    #[test]
    fn a_delete_takes_side_chats_and_subagents_and_stops_queued_turns() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let _workers = worker::prepare(dir, None).unwrap();
        let mut db = open(dir).unwrap();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"codex","model":"gpt-5","options":[]});
        for thread in ["parent", "child", "grandchild", "side", "fork", "used"] {
            projection::create_thread(
                &tx,
                thread,
                "project",
                "Thread",
                &selection,
                "codex",
                "approval-required",
                "default",
                "web",
                None,
                None,
                None,
                None,
                &at,
            )
            .unwrap();
        }
        for (thread, parent, path, value) in [
            (
                "child",
                "parent",
                "$.lineage.relationshipToParent",
                "'subagent'",
            ),
            (
                "grandchild",
                "child",
                "$.lineage.relationshipToParent",
                "'subagent'",
            ),
            ("side", "parent", "$.lineage.sideChat", "json('true')"),
            ("fork", "parent", "$.lineage.relationshipToParent", "'fork'"),
        ] {
            tx.execute(
                &format!(
                    "UPDATE orchestration_v2_projection_threads SET payload_json=json_set(
                     payload_json,'$.lineage.parentThreadId',?2,'{path}',{value}) WHERE thread_id=?1"
                ),
                params![thread, parent],
            )
            .unwrap();
        }
        for thread in ["child", "used"] {
            let run = format!("{thread}-run");
            projection::create_run(
                &tx,
                thread,
                &run,
                &format!("{thread}-message"),
                &selection,
                "codex",
                "queued",
                false,
                None,
                &at,
            )
            .unwrap();
            tx.execute(
                "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
                 VALUES(?1,?2,'project','{}','default','go','queued')",
                params![run, thread],
            )
            .unwrap();
        }
        // The parent is mid-turn with a steer its provider has not read.
        projection::create_run(
            &tx,
            "parent",
            "parent-run",
            "parent-message",
            &selection,
            "codex",
            "running",
            false,
            None,
            &at,
        )
        .unwrap();
        tx.execute(
            "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
             VALUES('parent-run','parent','project','{}','default','go','running')",
            [],
        )
        .unwrap();
        projection::message(
            &tx,
            "parent",
            "parent-run",
            "steer",
            "user",
            "web",
            "also",
            &[],
            None,
            None,
            None,
            &at,
        )
        .unwrap();
        control::enqueue_steer(&tx, "parent", "parent-run", "steer", "also", &at).unwrap();
        // Files tool results point at go with their thread; another thread's id stays.
        let attachments = dir.join("attachments");
        std::fs::create_dir_all(&attachments).unwrap();
        let id = |thread: &str, n: u8| format!("{thread}-00000000-0000-4000-8000-00000000000{n}");
        let rendered = format!("{}-html", id("parent", 1));
        let viewed = format!("{}-html", id("parent", 2));
        let recorded = format!("{}-webm", id("parent", 3));
        let borrowed = format!("{}-html", id("used", 4));
        let html = |id: &str| json!({"htmlRender":{"attachmentId":id,"title":"Page","height":100}});
        for (item, tool, output) in [
            ("render", "mcp__t3-code__html_render", html(&rendered)),
            ("borrow", "html_render", html(&borrowed)),
            (
                "view",
                "demo.chart",
                json!({"t3McpApp":{"attachmentId":viewed,"server":"demo","tool":"chart",
                    "resourceUri":"ui://demo/chart"}}),
            ),
            ("record", "t3-code.preview_recording_stop", json!({"id":recorded})),
        ] {
            tx.execute(
                "INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,ordinal,type,status,updated_at,payload_json)
                 VALUES(?1,'parent',1,'dynamic_tool','completed',?2,?3)",
                params![item, at, json!({"toolName":tool,"output":output}).to_string()],
            )
            .unwrap();
        }
        let files = [
            format!("{rendered}.html"),
            format!("{viewed}.html"),
            format!("{recorded}.webm"),
            format!("{borrowed}.html"),
        ];
        for file in &files {
            std::fs::write(attachments.join(file), "x").unwrap();
        }
        tx.commit().unwrap();
        let deleted = || -> Vec<String> {
            db.prepare(
                "SELECT thread_id FROM orchestration_v2_projection_threads
                 WHERE deleted_at IS NOT NULL ORDER BY thread_id",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
        };

        let unused = json!({"type":"thread.delete", "commandId":"unused", "threadId":"used",
            "onlyIfUnused":true});
        dispatch_browser_command(dir, &unused, || true).unwrap();
        assert!(deleted().is_empty());

        let command = json!({"type":"thread.delete", "commandId":"delete", "threadId":"parent"});
        let first = dispatch_browser_command(dir, &command, || true).unwrap();
        assert_eq!(deleted(), ["child", "grandchild", "parent", "side"]);
        assert_eq!(
            files.map(|file| attachments.join(file).exists()),
            [false, false, false, true]
        );
        assert_eq!(
            dispatch_browser_command(dir, &command, || true).unwrap(),
            first
        );
        let state = |run: &str| -> (String, String) {
            db.query_row(
                "SELECT job.state,run.status FROM native_provider_jobs job
                 JOIN orchestration_v2_projection_runs run USING(run_id) WHERE run_id=?1",
                [run],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(
            state("child-run"),
            ("interrupted".into(), "cancelled".into())
        );
        assert_eq!(state("used-run"), ("queued".into(), "queued".into()));
        // The stopped worker recovers unread steers; a deleted thread gets no run from them.
        let mut ending = open(dir).unwrap();
        let tx = ending.transaction().unwrap();
        control::recover_steers(&tx, "parent", "parent-run", &now()).unwrap();
        let left: (i64, i64) = tx
            .query_row(
                "SELECT (SELECT count(*) FROM orchestration_v2_projection_runs WHERE thread_id='parent'),
                        (SELECT count(*) FROM native_provider_steers)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(left, (1, 0));
        drop(tx);
        let again = json!({"type":"thread.delete", "commandId":"again", "threadId":"parent"});
        assert_eq!(
            dispatch_browser_command(dir, &again, || true).unwrap(),
            first
        );
        let unknown = json!({"type":"thread.delete", "commandId":"unknown", "threadId":"nope"});
        assert!(dispatch_browser_command(dir, &unknown, || true).is_err());

        // Deleting the project clears what its remaining threads left behind.
        db.execute(
            "INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,ordinal,type,status,updated_at,payload_json)
             VALUES('own','used',1,'dynamic_tool','completed',?1,?2)",
            params![at, json!({"toolName":"html_render","output":html(&borrowed)}).to_string()],
        )
        .unwrap();
        let mut released = Vec::new();
        let remove = json!({"type":"project.delete", "commandId":"remove",
            "projectId":"project", "force":true});
        crate::project_cli::mutate_request_releasing(dir, &remove, |thread| {
            released.push(thread.to_owned())
        })
        .unwrap();
        released.sort();
        assert_eq!(released, ["fork", "used"]);
        assert!(!attachments.join(format!("{borrowed}.html")).exists());

        // A file that could not be removed, stood in for by a folder of its name, keeps its effect
        // and its thread's content until a later sweep removes it.
        fs::create_dir(attachments.join(format!("{borrowed}.html"))).unwrap();
        let mut purging = open(dir).unwrap();
        crate::doctor_cli::store::purge(&mut purging).unwrap();
        let owed: i64 = db
            .query_row(
                "SELECT count(*) FROM orchestration_v2_effect_outbox
                 WHERE status='pending' AND effect_type='attachment.cleanup'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(owed, 1);
        fs::remove_dir(attachments.join(format!("{borrowed}.html"))).unwrap();

        // The server's sweep then drops the deleted threads' content.
        crate::doctor_cli::store::purge(&mut purging).unwrap();
        let left: (i64, i64) = db
            .query_row(
                "SELECT (SELECT count(*) FROM orchestration_v2_projection_turn_items WHERE thread_id='used'),
                        (SELECT count(*) FROM orchestration_v2_effect_outbox WHERE status='pending')",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(left, (0, 0));
    }
}
