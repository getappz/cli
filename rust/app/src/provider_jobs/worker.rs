use super::*;
use std::sync::OnceLock;

const SCHEMA:&str="
 CREATE TABLE IF NOT EXISTS native_provider_threads(thread_id TEXT PRIMARY KEY,native_session TEXT);
 CREATE TABLE IF NOT EXISTS native_provider_jobs(run_id TEXT PRIMARY KEY,thread_id TEXT NOT NULL,project_id TEXT NOT NULL,
   selection TEXT NOT NULL,mode TEXT NOT NULL,prompt TEXT NOT NULL,state TEXT NOT NULL,error TEXT);
 CREATE INDEX IF NOT EXISTS native_provider_pending ON native_provider_jobs(state,thread_id);
 CREATE UNIQUE INDEX IF NOT EXISTS native_provider_running ON native_provider_jobs(thread_id) WHERE state='running';
 CREATE TABLE IF NOT EXISTS native_provider_receipts(request_key TEXT PRIMARY KEY,args TEXT NOT NULL,result TEXT NOT NULL);";
pub(crate) struct Workers {
    stop: Arc<AtomicBool>,
    activation: Arc<OnceLock<()>>,
    handles: Vec<thread::JoinHandle<()>>,
}
impl Workers {
    pub(crate) fn activate(&self) {
        let _ = self.activation.set(());
    }
}
impl Drop for Workers {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.activate();
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}
pub(crate) fn prepare(dir: &Path) -> std::result::Result<Workers, String> {
    let mut db = open(dir).map_err(|e| e.to_string())?;
    let tx = db
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    tx.execute_batch(SCHEMA).map_err(|e| e.to_string())?;
    let active = tx
        .prepare("SELECT run_id FROM native_provider_jobs WHERE state='running'")
        .and_then(|mut q| {
            q.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| e.to_string())?;
    for rid in active {
        end(
            &tx,
            &rid,
            "interrupted",
            Some("Server stopped while the provider was running"),
        )
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    let mut workers = Workers {
        stop: Arc::new(AtomicBool::new(false)),
        activation: Arc::new(OnceLock::new()),
        handles: vec![],
    };
    for _ in 0..2 {
        let dir = dir.to_owned();
        let stop = workers.stop.clone();
        let activation = workers.activation.clone();
        workers.handles.push(
            thread::Builder::new()
                .name("t3-provider-turn".into())
                .spawn(move || {
                    activation.wait();
                    while !stop.load(Ordering::Acquire) {
                        match take(&dir) {
                            Ok(Some((rid, tid))) => {
                                let result = execute(&dir, &rid, &tid, &stop);
                                let status = if stop.load(Ordering::Acquire) {
                                    "interrupted"
                                } else if result.is_ok() {
                                    "completed"
                                } else {
                                    "failed"
                                };
                                let error = result.err().map(|e| e.to_string());
                                // Never rerun a provider to repair a failed final database write.
                                loop {
                                    let saved = (|| -> Result<()> {
                                        let mut db = open(&dir)?;
                                        let tx = db.transaction_with_behavior(
                                            TransactionBehavior::Immediate,
                                        )?;
                                        end(&tx, &rid, status, error.as_deref())?;
                                        tx.commit()?;
                                        Ok(())
                                    })();
                                    if saved.is_ok() || stop.load(Ordering::Acquire) {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(250));
                                }
                            }
                            Ok(None) => thread::sleep(Duration::from_millis(150)),
                            Err(_) => thread::sleep(Duration::from_millis(500)),
                        }
                    }
                })
                .map_err(|e| e.to_string())?,
        );
    }
    Ok(workers)
}
fn take(dir: &Path) -> Result<Option<(String, String)>> {
    let mut db = open(dir)?;
    const NEXT_THREAD:&str="SELECT j.thread_id FROM native_provider_jobs j
        JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
        WHERE j.state='queued' AND coalesce(json_extract(r.payload_json,'$.queueHeld'),0)=0
        AND NOT EXISTS(SELECT 1 FROM native_provider_jobs k WHERE k.thread_id=j.thread_id AND k.state='running')
        ORDER BY j.rowid LIMIT 1";
    if db.query_row(NEXT_THREAD, [], |_| Ok(())).optional()?.is_none() {
        return Ok(None);
    }
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let Some(tid) = tx.query_row(NEXT_THREAD, [], |row| row.get::<_, String>(0)).optional()? else {
        return Ok(None);
    };
    let rid: String = tx.query_row(
        "SELECT j.run_id FROM native_provider_jobs j JOIN orchestration_v2_projection_runs r ON r.run_id=j.run_id
         WHERE j.thread_id=?1 AND j.state='queued' AND coalesce(json_extract(r.payload_json,'$.queueHeld'),0)=0
         ORDER BY (r.status='preparing') DESC, coalesce(json_extract(r.payload_json,'$.queuePosition'),r.ordinal),r.ordinal LIMIT 1",
        [&tid], |row| row.get(0),
    )?;
    tx.execute(
        "UPDATE native_provider_jobs SET state='running' WHERE run_id=?1",
        [&rid],
    )?;
    let at = now();
    projection::apply_job_model(&tx, &rid, &at)?;
    projection::status(&tx, &rid, "running", &at)?;
    tx.commit()?;
    Ok(Some((rid, tid)))
}
fn execute(dir: &Path, rid: &str, tid: &str, stop: &AtomicBool) -> Result<()> {
    let db = open(dir)?;
    let (raw,mode,prompt,workspace,resume):(String,String,String,String,Option<String>)=db.query_row("SELECT j.selection,j.mode,j.prompt,p.workspace_root,n.native_session FROM native_provider_jobs j JOIN native_provider_threads n ON n.thread_id=j.thread_id
        JOIN projection_projects p ON p.project_id=j.project_id JOIN orchestration_v2_projection_threads t ON t.thread_id=j.thread_id
        WHERE j.run_id=?1 AND p.archived_at IS NULL AND p.deleted_at IS NULL AND t.archived_at IS NULL AND t.deleted_at IS NULL",[rid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let selection: Value = serde_json::from_str(&raw)?;
    if crate::policy_cli::installed_policy()?.is_some() {
        return Err("Managed provider execution is unavailable".into());
    }
    let cfg = settings(dir)?;
    let (provider, executable) = driver(
        &cfg,
        selection["instanceId"].as_str().ok_or("Invalid provider")?,
    )?;
    let raw_attachments: Option<String> = db.query_row(
        "SELECT json_extract(message.payload_json,'$.attachments')
         FROM orchestration_v2_projection_runs AS run
         JOIN orchestration_v2_projection_messages AS message
           ON message.message_id=json_extract(run.payload_json,'$.userMessageId')
         WHERE run.run_id=?1 AND message.run_id=run.run_id AND message.role='user'",
        [rid], |row| row.get(0),
    ).optional()?.flatten();
    let attachments = raw_attachments.as_deref().map(serde_json::from_str::<Vec<Value>>)
        .transpose()?.unwrap_or_default();
    let active = || {
        !stop.load(Ordering::Acquire) && db.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_threads t ON t.thread_id=r.thread_id JOIN projection_projects p ON p.project_id=t.project_id
        WHERE r.run_id=?1 AND r.status='running' AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL)",[rid],|r|r.get::<_,bool>(0)).unwrap_or(false)
    };
    let (prompt, images) = if attachments.is_empty() {
        (prompt, Vec::new())
    } else {
        // A busy read should skip optional extraction without delaying the child deadline.
        db.busy_timeout(Duration::ZERO)?;
        let inputs = crate::serve::attachments::provider_inputs(dir, tid, prompt, &attachments, Some(&active));
        db.busy_timeout(DB_BUSY_TIMEOUT)?;
        inputs?
    };
    let turn = Turn {
        provider,
        executable,
        cwd: PathBuf::from(workspace),
        model: Some(selection["model"].as_str().ok_or("Invalid model")?.into()),
        runtime_mode: mode,
        prompt,
        resume,
        images,
    };
    let mut seen = String::new();
    let result = provider_run::run(&turn, active, |event| {
        let apply = || -> Result<()> {
            match event {
                provider_run::Event::Started(session) => {
                    db.execute(
                        "UPDATE native_provider_threads SET native_session=?1 WHERE thread_id=?2",
                        params![session, tid],
                    )?;
                }
                provider_run::Event::AssistantText(text) => {
                    let mut writer = open(dir)?;
                    let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    save_response(&tx, tid, rid, text)?;
                    tx.commit()?;
                }
            }
            Ok(())
        };
        apply().map_err(|e| e.to_string())?;
        if let provider_run::Event::AssistantText(text) = event {
            seen = text.clone();
        }
        Ok(())
    });
    if result.as_ref().is_err_and(|error| error == provider_run::CONVERSATION_LOST) {
        db.execute("UPDATE native_provider_threads SET native_session=NULL WHERE thread_id=?1", [tid])?;
    }
    let result = result?;
    if !result.text.trim().is_empty() && seen.is_empty() {
        let tx = Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
        save_response(&tx, tid, rid, &result.text)?;
        tx.commit()?;
    }
    db.execute(
        "UPDATE native_provider_threads SET native_session=?1 WHERE thread_id=?2",
        params![result.session_id, tid],
    )?;
    Ok(())
}
fn save_response(tx: &Transaction, tid: &str, rid: &str, text: &str) -> Result<()> {
    if tx.query_row("SELECT status='running' FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid], |row| row.get::<_, bool>(0)).optional()? == Some(true) {
        projection::message(tx, tid, rid, &id(), "assistant", "provider", text, &[], &now())?;
    }
    Ok(())
}

fn end(tx: &Transaction, rid: &str, status: &str, error: Option<&str>) -> Result<()> {
    let at = now();
    let current: Option<String> = tx
        .query_row(
            "SELECT status FROM orchestration_v2_projection_runs WHERE run_id=?1",
            [rid],
            |r| r.get(0),
        )
        .optional()?;
    let (status, error) = if current.as_deref() == Some("interrupted") {
        ("interrupted", None)
    } else {
        (status, error)
    };
    let changed = tx.execute(
        "UPDATE native_provider_jobs SET state=?1,error=?2 WHERE run_id=?3 AND state='running'",
        params![status, error, rid],
    )?;
    if changed != 1 || current.as_deref() != Some("running") {
        return Ok(());
    }
    projection::status(tx, rid, status, &at)?;
    if let Some(error) = error {
        let tid: String = tx.query_row(
            "SELECT thread_id FROM native_provider_jobs WHERE run_id=?1",
            [rid],
            |r| r.get(0),
        )?;
        let ordinal:i64=tx.query_row("SELECT coalesce(max(ordinal),0)+1 FROM orchestration_v2_projection_turn_items WHERE thread_id=?1",[&tid],|r|r.get(0))?;
        let item = id();
        let payload = json!({"id":item,"threadId":tid,"runId":rid,"nodeId":format!("node:{rid}"),"providerThreadId":null,"providerTurnId":null,
            "nativeItemRef":null,"parentItemId":null,"ordinal":ordinal,"status":"completed","title":null,"startedAt":at,"completedAt":at,"updatedAt":at,"type":"system_notice","message":error});
        tx.execute("INSERT INTO orchestration_v2_projection_turn_items(turn_item_id,thread_id,run_id,node_id,ordinal,type,status,updated_at,payload_json) VALUES (?1,?2,?3,?4,?5,'system_notice','completed',?6,?7)",params![item,tid,rid,format!("node:{rid}"),ordinal,at,payload.to_string()])?;
        projection::event(tx, &tid, Some(rid), "turn-item.updated", &payload, &at)?;
    }
    Ok(())
}
