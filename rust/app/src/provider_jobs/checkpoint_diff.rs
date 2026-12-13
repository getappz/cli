//! Node's CheckpointDiffQuery: the thread folder's patch between two turns' checkpoints.

use super::*;
use std::io::Read;
use std::process::Stdio;

const MAX_OUTPUT_BYTES: usize = 10_000_000;
const TRUNCATED_MARKER: &str = "\n\n[truncated]";

struct Checkpoint {
    scope: String,
    scope_ordinal: i64,
    run_ordinal: i64,
    ready: bool,
    reference: String,
    cwd: String,
}

pub(crate) fn read(dir: &Path, input: &Value, full_thread: bool) -> Result<Value> {
    let thread = input["threadId"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or("Invalid thread identifier")?;
    let from = if full_thread {
        Some(0)
    } else {
        input["fromTurnCount"].as_i64()
    };
    let (Some(from), Some(to)) = (from, input["toTurnCount"].as_i64()) else {
        return Err("Invalid turn range".into());
    };
    if from < 0 || from > to {
        return Err("Invalid turn range".into());
    }
    let ignore_whitespace = match input.get("ignoreWhitespace") {
        Some(value) => value.as_bool().ok_or("Invalid ignoreWhitespace option")?,
        None => true,
    };
    let result =
        |diff: String| json!({"threadId":thread,"fromTurnCount":from,"toTurnCount":to,"diff":diff});
    if from == to {
        return Ok(result(String::new()));
    }
    let db = open(dir)?;
    // Turns are completed runs' checkpoints; Node records `missing` ones for folders without Git.
    let mut query = db.prepare(
        "SELECT c.scope_id,c.ordinal_within_scope,c.app_run_ordinal,c.status='ready',
                coalesce(json_extract(c.payload_json,'$.ref'),''),
                coalesce(json_extract(s.payload_json,'$.cwd'),'')
         FROM orchestration_v2_projection_checkpoints c
         JOIN orchestration_v2_projection_checkpoint_scopes s
           ON s.scope_id=c.scope_id AND s.thread_id=c.thread_id
         JOIN orchestration_v2_projection_runs r ON r.run_id=c.run_id AND r.status='completed'
         JOIN orchestration_v2_projection_threads t ON t.thread_id=c.thread_id AND t.deleted_at IS NULL
         WHERE c.thread_id=?1 AND c.status IN ('ready','missing') AND c.app_run_ordinal IS NOT NULL
           AND json_extract(s.payload_json,'$.repositoryPath') IS NULL
         ORDER BY c.app_run_ordinal",
    )?;
    let turns = query
        .query_map([thread], |row| {
            Ok(Checkpoint {
                scope: row.get(0)?,
                scope_ordinal: row.get(1)?,
                run_ordinal: row.get(2)?,
                ready: row.get(3)?,
                reference: row.get(4)?,
                cwd: row.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if to > turns.last().map_or(0, |turn| turn.run_ordinal) {
        return Err("Turn range is unavailable".into());
    }
    let target = turns
        .iter()
        .find(|turn| turn.run_ordinal == to)
        .ok_or("Checkpoint is unavailable")?;
    if !target.ready {
        return Ok(result(String::new()));
    }
    let base = if from == 0 {
        db.query_row(
            "SELECT scope_id FROM orchestration_v2_projection_checkpoint_scopes
             WHERE thread_id=?1 AND json_extract(payload_json,'$.kind')='root_run'
               AND json_extract(payload_json,'$.repositoryPath') IS NULL
             ORDER BY rowid LIMIT 1",
            [thread],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|scope| checkpoint::scope_ref(&scope, 0))
    } else {
        // Capture compares against the preceding scope ordinal, whatever run it belongs to.
        let parent: Option<String> = if from == to - 1 {
            db.query_row(
                "SELECT json_extract(payload_json,'$.ref') FROM orchestration_v2_projection_checkpoints
                 WHERE thread_id=?1 AND scope_id=?2 AND ordinal_within_scope=?3 AND status='ready'",
                params![thread, target.scope, target.scope_ordinal - 1],
                |row| row.get(0),
            )
            .optional()?
        } else {
            None
        };
        parent.or_else(|| {
            turns.iter().find(|turn| turn.ready && turn.run_ordinal == from)
                .map(|turn| turn.reference.clone())
        })
    }
    .ok_or("Checkpoint is unavailable")?;
    Ok(result(patch(
        Path::new(&target.cwd),
        &base,
        &target.reference,
        ignore_whitespace,
    )?))
}

fn patch(cwd: &Path, from: &str, to: &str, ignore_whitespace: bool) -> Result<String> {
    // The refs are stored data: only checkpoint refs reach Git's command line.
    if ![from, to].iter().all(|name| name.starts_with("refs/t3/")) {
        return Err("Invalid checkpoint reference".into());
    }
    let mut command = checkpoint::git(cwd);
    command.args([
        "-c",
        "diff.relative=false",
        "-c",
        "diff.suppressBlankEmpty=false",
        "diff",
        "--patch",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--submodule=short",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ]);
    if ignore_whitespace {
        command.arg("--ignore-all-space");
    }
    command
        .arg(format!("{from}^{{commit}}"))
        .arg(format!("{to}^{{commit}}"));
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut output = Vec::new();
    // One extra byte distinguishes an exact fit from a truncated patch.
    let read = child
        .stdout
        .take()
        .ok_or("Git produced no output stream")?
        .take(MAX_OUTPUT_BYTES as u64 + 1)
        .read_to_end(&mut output);
    let truncated = output.len() > MAX_OUTPUT_BYTES;
    if truncated || read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if !truncated {
        if !status.success() {
            return Err("Checkpoint ref is unavailable for diff operation".into());
        }
        return Ok(String::from_utf8_lossy(&output).into_owned());
    }
    output.truncate(MAX_OUTPUT_BYTES - TRUNCATED_MARKER.len());
    // Drop a character cut in half at the byte boundary.
    if let Err(error) = std::str::from_utf8(&output) {
        if error.error_len().is_none() {
            output.truncate(error.valid_up_to());
        }
    }
    Ok(String::from_utf8_lossy(&output).into_owned() + TRUNCATED_MARKER)
}
