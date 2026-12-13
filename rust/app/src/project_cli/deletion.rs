use super::{Result, str_field};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use uuid::Uuid;
pub(super) fn children(
    tx: &Transaction<'_>,
    project: &str,
    command: &str,
    now: &str,
    force: bool,
) -> Result<()> {
    let mut stmt=tx.prepare("SELECT thread_id,payload_json FROM orchestration_v2_projection_threads WHERE project_id=? AND deleted_at IS NULL ORDER BY created_at DESC,thread_id")?;
    let rows = stmt
        .query_map([project], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if !rows.is_empty() && !force {
        return Err(format!("Project {project} is not empty.").into());
    }
    for (thread, raw) in rows {
        let cmd = format!("{command}:delete-thread:{thread}");
        Delete {
            tx,
            thread: &thread,
            cmd: &cmd,
            now,
        }
        .apply(serde_json::from_str(&raw)?)?;
    }
    Ok(())
}
/// Node's `thread.delete`: the thread, then the side chats and subagent threads under it. With
/// `only_if_unused` a thread that has a run or a message is kept. Answers with the deleted ids.
pub(crate) fn thread(
    tx: &Transaction<'_>,
    thread_id: &str,
    command: &str,
    now: &str,
    only_if_unused: bool,
) -> Result<Vec<String>> {
    let live = |id: &str| {
        tx.query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [id],
            |r| r.get::<_, String>(0),
        )
        .optional()
    };
    if live(thread_id)?.is_none() {
        // Node accepts a repeat delete of a thread it has already deleted.
        let known: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1)",
            [thread_id],
            |r| r.get(0),
        )?;
        return match known {
            true => Ok(Vec::new()),
            false => Err(format!("Thread {thread_id} was not found.").into()),
        };
    }
    let used: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs WHERE thread_id=?1)
            OR EXISTS(SELECT 1 FROM orchestration_v2_projection_messages WHERE thread_id=?1)",
        [thread_id],
        |r| r.get(0),
    )?;
    if only_if_unused && used {
        return Ok(Vec::new());
    }
    let mut ids = vec![thread_id.to_owned()];
    let mut nested = tx.prepare(
        "SELECT thread_id FROM orchestration_v2_projection_threads
         WHERE deleted_at IS NULL AND json_extract(payload_json,'$.lineage.parentThreadId')=?1
           AND (json_extract(payload_json,'$.lineage.relationshipToParent')='subagent'
             OR json_extract(payload_json,'$.lineage.sideChat')=1)
         ORDER BY thread_id",
    )?;
    let mut next = 0;
    while next < ids.len() {
        let children = nested
            .query_map([&ids[next]], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for child in children {
            if !ids.contains(&child) {
                ids.push(child);
            }
        }
        next += 1;
    }
    for (index, id) in ids.iter().enumerate() {
        // A queued turn must not start, and a held one has nothing left to wait for.
        tx.execute(
            "UPDATE native_provider_jobs SET state='cancelled' WHERE thread_id=?1 AND state='queued'",
            [id],
        )?;
        tx.execute(
            "DELETE FROM native_provider_setup_waits WHERE thread_id=?1",
            [id],
        )?;
        let cmd = match index {
            0 => command.to_owned(),
            _ => format!("{command}:cascade:{id}"),
        };
        let raw = live(id)?.ok_or("Thread projection disappeared.")?;
        Delete {
            tx,
            thread: id,
            cmd: &cmd,
            now,
        }
        .apply(serde_json::from_str(&raw)?)?;
    }
    Ok(ids)
}
struct Delete<'a, 'db> {
    tx: &'a Transaction<'db>,
    thread: &'a str,
    cmd: &'a str,
    now: &'a str,
}
impl Delete<'_, '_> {
    fn rows(&self, sql: &str) -> Result<Vec<Value>> {
        let rows = self
            .tx
            .prepare(sql)?
            .query_map([self.thread], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .iter()
            .map(|s| serde_json::from_str(s))
            .collect::<serde_json::Result<_>>()?)
    }
    fn emit(&self, kind: &str, payload: &Value, mut meta: Value) -> Result<i64> {
        meta.as_object_mut()
            .ok_or("Invalid thread event metadata.")?
            .retain(|_, v| !v.is_null());
        let id = format!("event:command:{}:{}", self.cmd, Uuid::new_v4());
        self.tx.execute("INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,command_id,correlation_id,actor_kind,payload_json,metadata_json,application_event_version) SELECT ?1,'thread',?2,COALESCE(MAX(stream_version)+1,0),?3,?4,?5,?5,'server',?6,?7,2 FROM orchestration_events WHERE aggregate_kind='thread' AND stream_id=?2",params![id,self.thread,kind,self.now,self.cmd,payload.to_string(),meta.to_string()])?;
        Ok(self.tx.last_insert_rowid())
    }
    fn effect(&self, suffix: &str, value: Value) -> Result<()> {
        self.tx.execute("INSERT INTO orchestration_v2_effect_outbox(effect_id,command_id,thread_id,effect_type,payload_json,status,attempt_count,available_at,created_at,updated_at) VALUES (?1,?2,?3,?4,?5,'pending',0,?6,?6,?6)",params![format!("effect:{}:{suffix}",self.cmd),self.cmd,self.thread,str_field(&value,"type")?,value.to_string(),self.now])?;
        Ok(())
    }
    fn apply(&self, mut t: Value) -> Result<()> {
        if str_field(&t, "id")? != self.thread {
            return Err("Thread projection identity mismatch.".into());
        }
        let pending:bool=self.tx.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_legacy_imports WHERE thread_id=? AND transcript_imported_at IS NULL)",[self.thread],|r|r.get(0))?;
        if pending {
            return Err("A legacy transcript must be imported before deleting this thread.".into());
        }
        let files = self.attachments()?;
        t["titleRegeneration"] = Value::Null;
        t["updatedAt"] = json!(self.now);
        t["deletedAt"] = json!(self.now);
        let mut seq = self.emit(
            "thread.deleted",
            &t,
            json!({"providerInstanceId":t["providerInstanceId"]}),
        )?;
        self.tx.execute("UPDATE orchestration_v2_projection_threads SET updated_at=?1,deleted_at=?1,payload_json=?2 WHERE thread_id=?3",params![self.now,t.to_string(),self.thread])?;
        let mut runs=self.rows("SELECT payload_json FROM orchestration_v2_projection_runs WHERE thread_id=? ORDER BY ordinal,run_id")?;
        let mut active = HashMap::new();
        for run in &mut runs {
            if !matches!(
                run["status"].as_str(),
                Some("preparing" | "queued" | "starting" | "running" | "waiting")
            ) {
                continue;
            }
            let id = str_field(run, "id")?.to_owned();
            active.insert(id.clone(), run["providerInstanceId"].clone());
            run["status"] = json!("cancelled");
            run["queuePosition"] = Value::Null;
            run["completedAt"] = json!(self.now);
            seq = self.emit(
                "run.updated",
                run,
                json!({"runId":id,"providerInstanceId":run["providerInstanceId"]}),
            )?;
            self.tx.execute("UPDATE orchestration_v2_projection_runs SET status='cancelled',completed_at=?1,payload_json=?2 WHERE run_id=?3",params![self.now,run.to_string(),id])?;
        }
        for mut a in self.rows("SELECT payload_json FROM orchestration_v2_projection_run_attempts WHERE thread_id=? ORDER BY attempt_ordinal,attempt_id")?{
            let Some(p)=a["runId"].as_str().and_then(|id|active.get(id)) else{continue};
            if !matches!(a["status"].as_str(),Some("pending"|"running")){continue}
            a["status"]=json!("cancelled");a["completedAt"]=json!(self.now);
            seq=self.emit("run-attempt.updated",&a,json!({"runId":a["runId"],"nodeId":a["rootNodeId"],"providerInstanceId":p}))?;
            self.tx.execute("UPDATE orchestration_v2_projection_run_attempts SET status='cancelled',payload_json=?1 WHERE attempt_id=?2",params![a.to_string(),str_field(&a,"id")?])?;
        }
        for mut n in self.rows("SELECT payload_json FROM orchestration_v2_projection_nodes WHERE thread_id=? ORDER BY started_at,node_id")?{
            let Some(p)=n["runId"].as_str().and_then(|id|active.get(id)) else{continue};
            if !matches!(n["status"].as_str(),Some("pending"|"running"|"waiting")){continue}
            n["status"]=json!("cancelled");n["completedAt"]=json!(self.now);
            seq=self.emit("node.updated",&n,json!({"runId":n["runId"],"nodeId":n["id"],"providerInstanceId":p}))?;
            self.tx.execute("UPDATE orchestration_v2_projection_nodes SET status='cancelled',completed_at=?1,payload_json=?2 WHERE node_id=?3",params![self.now,n.to_string(),str_field(&n,"id")?])?;
        }
        for mut r in self.rows("SELECT payload_json FROM orchestration_v2_projection_runtime_requests WHERE thread_id=? AND status='pending' ORDER BY created_at,runtime_request_id")?{
            r["status"]=json!("cancelled");r["responseCapability"]=json!({"type":"not_resumable","reason":"The thread was deleted."});r["resolvedAt"]=json!(self.now);
            seq=self.emit("runtime-request.updated",&r,json!({"nodeId":r["nodeId"]}))?;
            self.tx.execute("UPDATE orchestration_v2_projection_runtime_requests SET status='cancelled',resolved_at=?1,payload_json=?2 WHERE runtime_request_id=?3",params![self.now,r.to_string(),str_field(&r,"id")?])?;
        }
        let mut tasks=self.rows("SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id=? AND origin='app_owned' ORDER BY started_at,subagent_id")?;
        for mut run in runs {
            let id = str_field(&run, "id")?.to_owned();
            if run.get("delegatedCompletion").is_none() && !tasks.iter().any(|t| t["runId"] == id) {
                continue;
            }
            run["delegatedCompletion"] = json!({"disposition":"disposed","nextGeneration":run["delegatedCompletion"]["nextGeneration"].as_u64().unwrap_or(1),"delivery":null});
            seq=self.emit("run.updated",&run,json!({"runId":id,"nodeId":run["rootNodeId"],"providerInstanceId":run["providerInstanceId"]}))?;
            self.tx.execute(
                "UPDATE orchestration_v2_projection_runs SET payload_json=? WHERE run_id=?",
                params![run.to_string(), id],
            )?;
            for task in tasks.iter_mut().filter(|t| t["runId"] == id) {
                if matches!(
                    task["completionDelivery"]["state"].as_str(),
                    Some("acknowledged" | "delivered" | "disposed")
                ) {
                    continue;
                }
                task["completionDelivery"] = json!({"state":"disposed","observedByRunId":null});
                task["updatedAt"] = json!(self.now);
                seq=self.emit("subagent.updated",task,json!({"runId":id,"nodeId":task["id"],"driver":task["driver"],"providerInstanceId":task["providerInstanceId"]}))?;
                self.tx.execute("UPDATE orchestration_v2_projection_subagents SET completion_delivery_state='disposed',updated_at=?1,payload_json=?2 WHERE subagent_id=?3",params![self.now,task.to_string(),str_field(task,"id")?])?;
            }
        }
        for s in self.rows("SELECT s.payload_json FROM orchestration_v2_projection_provider_sessions s JOIN orchestration_v2_projection_provider_session_bindings b USING(provider_session_id) WHERE b.thread_id=? AND s.status<>'stopped' ORDER BY s.updated_at,s.provider_session_id")?{
            let id=str_field(&s,"id")?;
            seq=self.emit("provider-session.detached",&json!({"providerSessionId":id,"detachedAt":self.now,"reason":"Thread deleted."}),json!({"driver":s["driver"],"providerInstanceId":s["providerInstanceId"]}))?;
            self.tx.execute("DELETE FROM orchestration_v2_projection_provider_session_bindings WHERE provider_session_id=? AND thread_id=?",params![id,self.thread])?;
            self.effect(&format!("provider-session.detach:{id}"),json!({"type":"provider-session.detach","providerSessionId":id,"detail":"Thread deleted.","revokeMcpCredential":true}))?;
        }
        // Node's `deleteForThread`: automations bound to the thread go with it, with their webhook
        // deliveries. The queued cleanup effect below finds nothing left to do.
        self.tx.execute("DELETE FROM scheduled_task_webhook_deliveries WHERE task_id IN (SELECT task_id FROM scheduled_tasks WHERE thread_id=?1)",[self.thread])?;
        self.tx.execute("DELETE FROM scheduled_tasks WHERE thread_id=?1",[self.thread])?;
        for effect in [
            "scheduled-tasks.cleanup",
            "terminal.cleanup",
            "preview.cleanup",
        ] {
            self.effect(effect, json!({"type":effect}))?
        }
        if !files.is_empty() {
            self.effect(
                "attachment.cleanup",
                json!({"type":"attachment.cleanup","attachmentIds":files}),
            )?
        }
        self.effect(
            "thread-content.purge",
            json!({"type":"thread-content.purge"}),
        )?;
        self.tx.execute("INSERT INTO orchestration_command_receipts(command_id,aggregate_kind,aggregate_id,command_type,accepted_at,result_sequence,status) VALUES (?1,'thread',?2,'thread.delete',?3,?4,'accepted')",params![self.cmd,self.thread,self.now,seq])?;
        self.tx.execute("INSERT INTO orchestration_v2_projection_metadata(projection_name,schema_version,last_sequence,updated_at) VALUES ('thread-projections',2,?1,?2) ON CONFLICT(projection_name) DO UPDATE SET schema_version=2,last_sequence=excluded.last_sequence,updated_at=excluded.updated_at",params![seq,self.now])?;
        Ok(())
    }
    fn attachment_range(&self, thread: &str, from: i64, through: i64) -> Result<BTreeSet<String>> {
        let mut ids = BTreeSet::new();
        for (table, joins, filter) in [
            (
                "messages",
                "json_each(p.payload_json,'$.attachments') a",
                "1",
            ),
            (
                "turn_items",
                "json_each(p.payload_json,'$.questionAnswer.attachmentsByQuestionId') q,json_each(q.value) a",
                "p.type='user_input_request'",
            ),
        ] {
            let sql = format!(
                "SELECT DISTINCT json_extract(a.value,'$.id') FROM orchestration_v2_projection_{table} p LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=p.run_id,{joins} WHERE p.thread_id=? AND coalesce(r.ordinal,-1) BETWEEN ? AND ? AND {filter}"
            );
            ids.extend(
                self.tx
                    .prepare(&sql)?
                    .query_map(params![thread, from, through], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?,
            );
        }
        Ok(ids)
    }
    fn attachments(&self) -> Result<BTreeSet<String>> {
        let bounds = |id: &str| -> rusqlite::Result<(Option<i64>, Option<i64>)> {
            self.tx.query_row(
                include_str!("live_fork_runs.sql"),
                params![id, self.thread],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
        };
        let unshown = |id: &str, from: i64, through: i64| -> Result<BTreeSet<String>> {
            let mut ids = self.attachment_range(id, from, through)?;
            if from > -1 && !ids.is_empty() {
                let held = self.attachment_range(id, -1, from - 1)?;
                ids.retain(|x| !held.contains(x))
            }
            Ok(ids)
        };
        let (own, _) = bounds(self.thread)?;
        let mut ids = unshown(self.thread, own.map_or(-1, |n| n + 1), i64::MAX)?;
        let sources = self
            .tx
            .prepare(include_str!("deleted_sources.sql"))?
            .query_map([self.thread], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for source in sources {
            let (through, held) = bounds(&source)?;
            if let Some(n) = through {
                ids.extend(unshown(&source, held.map_or(-1, |x| x + 1), n)?)
            }
        }
        ids.extend(self.tx.prepare("SELECT DISTINCT json_extract(a.value,'$.id') FROM orchestration_v2_projection_threads t,json_each(t.payload_json,'$.guestShare.messages') m,json_each(m.value,'$.attachments') a WHERE t.thread_id=? AND json_extract(m.value,'$.status')='pending'")?.query_map([self.thread],|r|r.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?);
        Ok(ids)
    }
}
