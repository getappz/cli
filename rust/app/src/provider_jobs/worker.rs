use super::*;
use std::sync::OnceLock;

const SCHEMA:&str="
 CREATE TABLE IF NOT EXISTS native_provider_threads(thread_id TEXT PRIMARY KEY,native_session TEXT);
 CREATE TABLE IF NOT EXISTS native_provider_owner(thread_id TEXT PRIMARY KEY,instance TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS native_provider_context(thread_id TEXT PRIMARY KEY,session TEXT NOT NULL,tokens INTEGER NOT NULL);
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
pub(crate) fn prepare(
    dir: &Path,
    preview: Option<Arc<crate::serve::preview::Preview>>,
) -> std::result::Result<Workers, String> {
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
            None,
        )
        .map_err(|e| e.to_string())?;
    }
    // A run another server (such as the Node server this one replaced) left unfinished has no
    // job here and would show as working forever.
    let orphaned = tx
        .prepare("SELECT run_id FROM orchestration_v2_projection_runs r
            WHERE status IN ('preparing','starting','running','waiting')
              AND NOT EXISTS(SELECT 1 FROM native_provider_jobs j WHERE j.run_id=r.run_id AND j.state IN ('queued','running'))")
        .and_then(|mut q| {
            q.query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(|e| e.to_string())?;
    let at = now();
    for rid in orphaned {
        projection::cancel_after_restart(&tx, &rid, &at).map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    let mut workers = Workers {
        stop: Arc::new(AtomicBool::new(false)),
        activation: Arc::new(OnceLock::new()),
        handles: vec![],
    };
    // Like the Node orchestrator, every thread may run one turn at a time with no global cap:
    // `take` claims at most one job per thread, and each claimed job gets its own thread.
    let dir = dir.to_owned();
    let stop = workers.stop.clone();
    let activation = workers.activation.clone();
    workers.handles.push(
        thread::Builder::new()
            .name("t3-provider-dispatch".into())
            .spawn(move || {
                activation.wait();
                let mut turns: Vec<thread::JoinHandle<()>> = Vec::new();
                while !stop.load(Ordering::Acquire) {
                    turns.retain(|turn| !turn.is_finished());
                    match take(&dir) {
                        Ok(Some((rid, tid))) => {
                            let (dir, stop, preview) = (dir.clone(), stop.clone(), preview.clone());
                            let spawned = thread::Builder::new()
                                .name("t3-provider-turn".into())
                                .spawn(move || run_turn(&dir, &rid, &tid, &stop, preview.as_ref()));
                            match spawned {
                                Ok(turn) => turns.push(turn),
                                // The claimed job stays running; the next start marks it interrupted.
                                Err(_) => thread::sleep(Duration::from_millis(500)),
                            }
                        }
                        Ok(None) => thread::sleep(Duration::from_millis(150)),
                        Err(_) => thread::sleep(Duration::from_millis(500)),
                    }
                }
                for turn in turns {
                    let _ = turn.join();
                }
            })
            .map_err(|e| e.to_string())?,
    );
    Ok(workers)
}
fn run_turn(
    dir: &Path,
    rid: &str,
    tid: &str,
    stop: &AtomicBool,
    preview: Option<&Arc<crate::serve::preview::Preview>>,
) {
    let result = execute(dir, rid, tid, stop, preview);
    let status = if stop.load(Ordering::Acquire) {
        "interrupted"
    } else if result.is_ok() {
        "completed"
    } else {
        "failed"
    };
    let (compaction, error) = match result {
        Ok(compaction) => (compaction, None),
        Err(error) => (None, Some(error.to_string())),
    };
    // Never rerun a provider to repair a failed final database write.
    loop {
        let saved = (|| -> Result<()> {
            let mut db = open(dir)?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            end(&tx, rid, status, error.as_deref(), compaction.as_ref())?;
            tx.commit()?;
            Ok(())
        })();
        if saved.is_ok() || stop.load(Ordering::Acquire) {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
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
struct Compaction {
    result: provider_run::Completed,
    driver: &'static str,
    selection: Value,
    compacted: bool,
    show_reply: bool,
    transfers: Vec<(Value, Value)>,
}

fn execute(
    dir: &Path,
    rid: &str,
    tid: &str,
    stop: &AtomicBool,
    preview: Option<&Arc<crate::serve::preview::Preview>>,
) -> Result<Option<Compaction>> {
    let db = open(dir)?;
    let (raw,mode,prompt,workspace,resume):(String,String,String,String,Option<String>)=db.query_row("SELECT j.selection,j.mode,j.prompt,coalesce(json_extract(t.payload_json,'$.worktreePath'),p.workspace_root),n.native_session FROM native_provider_jobs j JOIN native_provider_threads n ON n.thread_id=j.thread_id
        JOIN projection_projects p ON p.project_id=j.project_id JOIN orchestration_v2_projection_threads t ON t.thread_id=j.thread_id
        WHERE j.run_id=?1 AND p.archived_at IS NULL AND p.deleted_at IS NULL AND t.archived_at IS NULL AND t.deleted_at IS NULL",[rid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let selection: Value = serde_json::from_str(&raw)?;
    if crate::policy_cli::installed_policy()?.is_some() {
        return Err("Managed provider execution is unavailable".into());
    }
    let cfg = settings(dir)?;
    let instance = selection["instanceId"].as_str().ok_or("Invalid provider")?;
    let (provider, executable) = driver(&cfg, instance)?;
    let owner: String = db.query_row(
        "SELECT coalesce((SELECT instance FROM native_provider_owner WHERE thread_id=?1),
          (SELECT json_extract(selection,'$.instanceId') FROM native_provider_jobs
            WHERE thread_id=?1 AND state='completed' ORDER BY rowid DESC LIMIT 1),
          provider_instance_id) FROM orchestration_v2_projection_threads WHERE thread_id=?1",
        [tid], |row| row.get(0))?;
    let switching = owner != instance;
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
    let compact = attachments.is_empty() && prompt.trim().eq_ignore_ascii_case("/compact");
    let merge = merge_back::pending(&db, tid)?.map(|transfer| {
        let handoff = merge_back::prepare(&db, &transfer, tid, rid)?;
        Ok::<_, Box<dyn std::error::Error + Send + Sync>>((transfer, handoff))
    }).transpose()?;
    let fork = fork::pending(&db, tid)?;
    if (merge.is_some() || fork.is_some()) && prompt.trim_start().starts_with('/') {
        return Err("Send an ordinary message to apply the pending handoff.".into());
    }
    let threshold = std::env::var("T3CODE_AUTO_COMPACT_TOKENS")
        .ok()
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or(100_000);
    let automatic = !compact
        && !prompt.trim_start().starts_with('/')
        && threshold > 0
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM native_provider_context WHERE thread_id=?1 AND session=?2 AND tokens>=?3)",
            params![tid, resume, threshold],
            |row| row.get::<_, bool>(0),
        )?;
    let active = || {
        !stop.load(Ordering::Acquire) && db.query_row("SELECT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs r JOIN orchestration_v2_projection_threads t ON t.thread_id=r.thread_id JOIN projection_projects p ON p.project_id=t.project_id
        WHERE r.run_id=?1 AND r.status='running' AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL)",[rid],|r|r.get::<_,bool>(0)).unwrap_or(false)
    };
    let (mut prompt, images) = if compact {
        (handoff::prepare(&db, tid, rid)?, Vec::new())
    } else if attachments.is_empty() {
        (prompt, Vec::new())
    } else {
        // A busy read should skip optional extraction without delaying the child deadline.
        db.busy_timeout(Duration::ZERO)?;
        let inputs = crate::serve::attachments::provider_inputs(dir, tid, prompt, &attachments, Some(&active));
        db.busy_timeout(DB_BUSY_TIMEOUT)?;
        inputs?
    };
    let mut transfers = Vec::new();
    if let Some(fork) = fork {
        let mut handoff = handoff::bootstrap_context(&db, tid, rid)?
            .ok_or("Could not prepare the pending fork handoff")?;
        handoff["transferId"] = fork["id"].clone();
        if let Some(provider_thread) = fork["sourcePoint"]["providerThreadId"].as_str() {
            handoff["fromProviderThreadIds"] = json!([provider_thread]);
        }
        let mut context = handoff["summaryText"].as_str().ok_or("Missing fork context")?.to_owned();
        transfers.push((fork, handoff));
        if let Some((transfer, handoff)) = merge {
            context.push_str("\n\n");
            context.push_str(handoff["summaryText"].as_str().ok_or("Missing merge-back context")?);
            transfers.push((transfer, handoff));
        }
        prompt = format!("{context}\n\nCurrent user request:\n{prompt}");
    } else if !compact && (automatic || switching || merge.is_some()) {
        let mut context = handoff::provider_context_optional(&db, tid, rid)?.unwrap_or_default();
        if let Some((transfer, handoff)) = merge {
            context.push_str("\n\n");
            context.push_str(handoff["summaryText"].as_str().ok_or("Missing merge-back context")?);
            transfers.push((transfer, handoff));
        }
        if !context.is_empty() {
            prompt = format!("{context}\n\nCurrent user request:\n{prompt}");
        }
    } else if !compact && resume.is_none() && !prompt.trim_start().starts_with('/') {
        if let Some(context) = handoff::bootstrap_context(&db, tid, rid)? {
            let context = context["summaryText"].as_str().ok_or("Missing handoff context")?;
            prompt = format!("{context}\n\nCurrent user request:\n{prompt}");
        }
    }
    let turn = Turn {
        provider,
        executable,
        cwd: PathBuf::from(workspace),
        model: Some(selection["model"].as_str().ok_or("Invalid model")?.into()),
        runtime_mode: if compact { "approval-required".into() } else { mode },
        prompt,
        resume: if compact || automatic || switching || !transfers.is_empty() { None } else { resume.clone() },
        images,
        delivery_scope: (!compact).then(|| (dir.to_owned(), rid.into())),
        preview: preview.filter(|_| !compact).map(|service| service.authorize()),
    };
    if compact || automatic || switching || !transfers.is_empty() {
        // Keep the original session until the replacement and its run commit together.
        // Show the work while it runs; the session and the reply commit with the run.
        let mut native: Option<provider_turn::Native> = None;
        let result = provider_run::run(&turn, active, |event| {
            let mut apply = || -> Result<()> {
                let mut writer = open(dir)?;
                let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
                match event {
                    provider_run::Event::Started(session) => if native.is_none() {
                        native = Some(provider_turn::start(&tx, rid, provider, instance, session, &now())?);
                    },
                    provider_run::Event::Item(item) => if let Some(native) = &native {
                        provider_turn::item(&tx, rid, native, item, &now())?;
                    },
                    provider_run::Event::AssistantText(_) => {}
                }
                tx.commit()?;
                Ok(())
            };
            // Work items only show progress: a failed write must not fail the provider turn.
            match apply() {
                Err(error) if !matches!(event, provider_run::Event::Item(_)) => Err(error.to_string()),
                _ => Ok(()),
            }
        })?;
        if !switching && resume.as_deref() == Some(result.session_id.as_str()) {
            return Err("Provider returned the existing session during a portable handoff".into());
        }
        let driver = match provider {
            Provider::Codex => "codex",
            Provider::Claude => "claudeAgent",
        };
        return Ok(Some(Compaction { result, driver, selection, compacted: compact || automatic,
            show_reply: !compact, transfers }));
    }
    let mut seen = String::new();
    let mut native: Option<provider_turn::Native> = None;
    let result = provider_run::run(&turn, active, |event| {
        let mut apply = || -> Result<()> {
            match event {
                provider_run::Event::Started(session) => {
                    let tx = Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
                    tx.execute(
                        "UPDATE native_provider_threads SET native_session=?1 WHERE thread_id=?2",
                        params![session, tid],
                    )?;
                    save_owner(&tx, tid, instance)?;
                    if native.is_none() {
                        native = Some(provider_turn::start(&tx, rid, provider, instance, session, &now())?);
                    }
                    tx.commit()?;
                }
                provider_run::Event::AssistantText(text) => {
                    let mut writer = open(dir)?;
                    let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    if let (Some(mid), Some(native)) = (save_response(&tx, tid, rid, text)?, &native) {
                        provider_turn::claim(&tx, native, &mid, &now())?;
                    }
                    tx.commit()?;
                }
                provider_run::Event::Item(item) => {
                    if let Some(native) = &native {
                        let mut writer = open(dir)?;
                        let tx = writer.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        provider_turn::item(&tx, rid, native, item, &now())?;
                        tx.commit()?;
                    }
                }
            }
            Ok(())
        };
        // Work items only show progress: a failed write must not fail the provider turn.
        match apply() {
            Err(error) if !matches!(event, provider_run::Event::Item(_)) => return Err(error.to_string()),
            _ => {}
        }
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
    let tx = Transaction::new_unchecked(&db, TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE native_provider_threads SET native_session=?1 WHERE thread_id=?2",
        params![result.session_id, tid],
    )?;
    save_context(&tx, tid, &result)?;
    save_owner(&tx, tid, instance)?;
    tx.commit()?;
    Ok(None)
}

fn save_owner(tx: &Transaction, tid: &str, instance: &str) -> Result<()> {
    tx.execute("INSERT INTO native_provider_owner(thread_id,instance) VALUES (?1,?2)
      ON CONFLICT(thread_id) DO UPDATE SET instance=excluded.instance", params![tid,instance])?;
    Ok(())
}

fn save_context(tx: &Transaction, tid: &str, result: &provider_run::Completed) -> Result<()> {
    if let Some(tokens) = result.context_tokens.and_then(|value| i64::try_from(value).ok()) {
        tx.execute(
            "INSERT INTO native_provider_context(thread_id,session,tokens) VALUES (?1,?2,?3)
             ON CONFLICT(thread_id) DO UPDATE SET session=excluded.session,tokens=excluded.tokens",
            params![tid, result.session_id, tokens],
        )?;
    } else {
        tx.execute("DELETE FROM native_provider_context WHERE thread_id=?1", [tid])?;
    }
    Ok(())
}
fn save_response(tx: &Transaction, tid: &str, rid: &str, text: &str) -> Result<Option<String>> {
    if tx.query_row("SELECT status='running' FROM orchestration_v2_projection_runs WHERE run_id=?1",
        [rid], |row| row.get::<_, bool>(0)).optional()? != Some(true) {
        return Ok(None);
    }
    let mid = id();
    projection::message(tx, tid, rid, &mid, "assistant", "provider", text, &[], &now())?;
    Ok(Some(mid))
}

fn end(
    tx: &Transaction,
    rid: &str,
    status: &str,
    error: Option<&str>,
    compaction: Option<&Compaction>,
) -> Result<()> {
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
    if changed != 1 {
        return Ok(());
    }
    // A stopped run is already terminal; its attempt, provider turn and open items still end.
    provider_turn::end(tx, rid, status, &at)?;
    if current.as_deref() != Some("running") {
        return Ok(());
    }
    if let Some(compaction) = compaction.filter(|_| status == "completed") {
        let tid: String = tx.query_row(
            "SELECT thread_id FROM native_provider_jobs WHERE run_id=?1",
            [rid],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE native_provider_threads SET native_session=?1 WHERE thread_id=?2",
            params![compaction.result.session_id, tid],
        )?;
        let instance = compaction.selection["instanceId"].as_str().ok_or("Missing provider instance")?;
        let provider = if compaction.driver == "codex" { Provider::Codex } else { Provider::Claude };
        projection::select_model(tx, &tid, &compaction.selection, provider, &at)?;
        save_owner(tx, &tid, instance)?;
        if compaction.compacted {
            projection::compacted(tx, &tid, rid, compaction.driver, &at)?;
        }
        save_context(tx, &tid, &compaction.result)?;
        for (transfer, handoff) in &compaction.transfers {
            merge_back::consume(tx, transfer.clone(), handoff.clone(), &compaction.result.session_id, instance, &at)?;
        }
        if compaction.show_reply && !compaction.result.text.trim().is_empty() {
            save_response(tx, &tid, rid, &compaction.result.text)?;
        }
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
