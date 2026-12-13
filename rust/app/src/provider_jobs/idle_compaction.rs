use super::*;
use std::{collections::HashMap, time::SystemTime};

const MIN_CONTEXT_TOKENS: u64 = 200_000;
const LEAD: Duration = Duration::from_secs(120);
const PROMPT: &str = "/compact";
const MODE: &str = "beforeCacheExpires";

pub(super) fn mode<'a>(cfg: &'a Value, instance: &str) -> &'a str {
    cfg["providerInstances"][instance]["config"]["idleCompaction"]
        .as_str()
        .filter(|mode| matches!(*mode, "off" | "onReturn" | MODE))
        .unwrap_or_else(|| crate::serve::idle_compaction_mode(cfg))
}

pub(super) struct Timer {
    thread: String,
    run: String,
    ordinal: i64,
    expires: SystemTime,
}

impl Timer {
    pub(super) fn for_completion(
        tx: &Transaction,
        tid: &str,
        rid: &str,
        result: &provider_run::Completed,
    ) -> Option<Self> {
        let expires = result.prompt_cache_expires_at?;
        if result.context_tokens.unwrap_or(0) < MIN_CONTEXT_TOKENS {
            return None;
        }
        let ordinal = tx
            .query_row(
                "SELECT ordinal FROM orchestration_v2_projection_runs
             WHERE run_id=?1 AND status='completed' AND provider='claudeAgent'",
                [rid],
                |row| row.get(0),
            )
            .ok()?;
        Some(Self {
            thread: tid.into(),
            run: rid.into(),
            ordinal,
            expires,
        })
    }
}

#[derive(Default)]
pub(super) struct Timers(HashMap<String, Timer>);

impl Timers {
    pub(super) fn insert(&mut self, timer: Timer) {
        if self
            .0
            .get(&timer.thread)
            .is_none_or(|current| current.ordinal <= timer.ordinal)
        {
            self.0.insert(timer.thread.clone(), timer);
        }
    }

    pub(super) fn dispatch_due(&mut self, dir: &Path) {
        if super::worker::is_load_gated()
            || crate::auto_router::SystemResources::sample(super::worker::active_turn_count())
                .pressure
                != crate::auto_router::SystemPressure::Normal
        {
            return;
        }
        self.dispatch_at(dir, SystemTime::now());
    }

    fn dispatch_at(&mut self, dir: &Path, clock: SystemTime) {
        self.0.retain(|tid, timer| {
            let Ok(remaining) = timer.expires.duration_since(clock) else {
                return false;
            };
            if remaining.is_zero() {
                return false;
            }
            if remaining > LEAD {
                return true;
            }
            match enqueue(dir, tid, &timer.run, clock) {
                Ok(_) => false,
                // Keep the timer on a transient store error, up to the original expiry.
                Err(error) => {
                    eprintln!("Could not schedule Claude idle compaction for {tid}: {error}");
                    true
                }
            }
        });
    }
}

fn enqueue(dir: &Path, tid: &str, rid: &str, clock: SystemTime) -> Result<bool> {
    let cfg = settings(dir)?;
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let at = chrono::DateTime::<chrono::Utc>::from(clock)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let eligible: Option<(String, String, String)> = tx.query_row(
        "SELECT t.project_id,t.provider_instance_id,json_extract(t.payload_json,'$.modelSelection')
         FROM orchestration_v2_projection_threads t
         JOIN projection_projects p ON p.project_id=t.project_id
         JOIN orchestration_v2_projection_runs r ON r.thread_id=t.thread_id
         JOIN orchestration_v2_projection_messages m ON m.message_id=json_extract(r.payload_json,'$.userMessageId')
         JOIN orchestration_v2_projection_provider_threads pt ON pt.provider_thread_id=r.provider_thread_id
         JOIN native_provider_threads n ON n.thread_id=t.thread_id
         WHERE t.thread_id=?1 AND r.run_id=?2 AND r.status='completed' AND r.completed_at IS NOT NULL
           AND t.archived_at IS NULL AND t.deleted_at IS NULL AND p.archived_at IS NULL AND p.deleted_at IS NULL
           AND json_extract(t.payload_json,'$.settledAt') IS NULL
           AND coalesce(json_extract(t.payload_json,'$.handoff.state'),'failed')='failed'
           AND json_extract(t.payload_json,'$.settledOverride') IS NOT 'settled'
           AND coalesce(julianday(json_extract(t.payload_json,'$.snoozedUntil')) > julianday(?3),0)=0
           AND json_extract(t.payload_json,'$.lineage.relationshipToParent') IS NOT 'subagent'
           AND json_extract(t.payload_json,'$.lineage.sideChat') IS NOT 1
           AND json_extract(t.payload_json,'$.lineage.workflowStep') IS NOT 1
           AND r.provider_instance_id=t.provider_instance_id AND pt.provider='claudeAgent'
           AND pt.thread_id=t.thread_id
           AND json_extract(pt.payload_json,'$.providerInstanceId')=t.provider_instance_id
           AND json_extract(pt.payload_json,'$.nativeThreadRef.nativeId')=n.native_session
           AND coalesce(json_extract(t.payload_json,'$.activeProviderThreadId'),pt.provider_thread_id)=pt.provider_thread_id
           AND lower(trim(json_extract(m.payload_json,'$.text'),char(9,10,11,12,13,32)))<>?4
           AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_runs other WHERE other.thread_id=t.thread_id
               AND (other.status IN ('queued','preparing','starting','running','waiting')
                 OR (other.ordinal>r.ordinal AND (other.status<>'cancelled'
                      OR json_extract(other.payload_json,'$.startedAt') IS NOT NULL))))
           AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_runtime_requests request
                         WHERE request.thread_id=t.thread_id AND request.status='pending')
           AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_context_transfers transfer
                         WHERE transfer.target_thread_id=t.thread_id AND transfer.status='pending'
                           AND transfer.type IN ('merge_back','fork'))
           AND coalesce(json_array_length(json_extract(pt.payload_json,'$.pendingBackgroundTasks')),0)=0
           AND NOT EXISTS(SELECT 1 FROM orchestration_v2_projection_turn_items item
                         JOIN orchestration_v2_projection_runs owner ON owner.run_id=item.run_id
                         WHERE item.thread_id=t.thread_id AND owner.status<>'rolled_back'
                           AND item.status IN ('pending','running','waiting')
                           AND item.type IN ('command_execution','dynamic_tool','subagent')
                           AND (item.type<>'subagent' OR json_extract(item.payload_json,'$.origin') IS NOT 'app_owned')
                           AND json_extract(item.payload_json,'$.providerThreadId')=pt.provider_thread_id)",
        params![tid, rid, at, PROMPT],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional()?;
    let Some((project, instance, selection)) = eligible else {
        return Ok(false);
    };
    if mode(&cfg, &instance) != MODE
        || !matches!(driver(&cfg, &instance), Ok((Provider::Claude, _)))
        || cfg["projectSettingsOverrides"][project.as_str()]["providerInstances"][instance.as_str()]
            ["enabled"]
            == false
    {
        return Ok(false);
    }
    let selection: Value = serde_json::from_str(&selection)?;
    if selection["instanceId"] != instance {
        return Ok(false);
    }
    let compact_run = id();
    let message = format!("idle-compact:{tid}:{rid}");
    projection::create_run(
        &tx,
        tid,
        &compact_run,
        &message,
        &selection,
        "claudeAgent",
        "preparing",
        false,
        None,
        &at,
    )?;
    projection::message_state(
        &tx,
        tid,
        &compact_run,
        &message,
        "user",
        "server",
        PROMPT,
        &[],
        None,
        None,
        &at,
        false,
        None,
        Some(MODE),
        None,
    )?;
    tx.execute(
        "INSERT INTO native_provider_jobs(run_id,thread_id,project_id,selection,mode,prompt,state)
         VALUES (?1,?2,?3,?4,'approval-required',?5,'queued')",
        params![compact_run, tid, project, selection.to_string(), PROMPT],
    )?;
    tx.commit()?;
    publish_projection(tid);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_claude_run_enqueues_one_visible_compaction_for_the_current_session() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        crate::migrations::startup::standalone(&dir.join("statev2.sqlite"), |_| Ok(())).unwrap();
        let workers = worker::prepare(dir, None).unwrap();
        let binary = dir.join(if cfg!(windows) {
            "claude.exe"
        } else {
            "claude"
        });
        provider_run::compiler::copy_fixture("provider", &binary);
        fs::write(dir.join("workspace"), "").unwrap();
        let mut db = open(dir).unwrap();
        let clock = SystemTime::now();
        let at = now();
        let tx = db.transaction().unwrap();
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,scripts_json,created_at,updated_at,tracked_folders_json)
            VALUES('project','Project',?1,'[]',?2,?2,'[]')", params![dir.to_str(), at]).unwrap();
        let selection = json!({"instanceId":"custom-claude","model":"fixture-model","options":[]});
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Thread",
            &selection,
            "claudeAgent",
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
        projection::create_run(
            &tx,
            "thread",
            "run",
            "message",
            &selection,
            "claudeAgent",
            "running",
            false,
        None,
        &at,
        )
        .unwrap();
        projection::message(
            &tx,
            "thread",
            "run",
            "message",
            "user",
            "web",
            "task",
            &[],
            None,
            None,
            None,
            &at,
        )
        .unwrap();
        let session = "12345678-1234-4abc-8123-123456789abc";
        provider_turn::start(&tx, "run", Provider::Claude, "custom-claude", session, &at).unwrap();
        let expires = clock + LEAD;
        let usage = json!({"usedTokens":240_000,"maxTokens":null,"updatedAt":at,
            "promptCacheExpiresAt":chrono::DateTime::<chrono::Utc>::from(expires).to_rfc3339()});
        provider_turn::end(&tx, "run", "completed", &at, Some(&usage)).unwrap();
        let recorded: String = tx.query_row(
            "SELECT json_extract(payload_json,'$.tokenUsage') FROM orchestration_v2_projection_provider_turns",
            [], |row| row.get(0),
        ).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&recorded).unwrap(), usage);
        projection::status(&tx, "run", "completed", &at).unwrap();
        tx.execute(
            "INSERT INTO native_provider_threads VALUES('thread',?1)",
            [session],
        )
        .unwrap();
        tx.commit().unwrap();

        let configure = |mode: &str, project_enabled: bool| {
            fs::write(dir.join("settings.json"), json!({
                "idleCompaction":"off",
                "providerInstances":{"custom-claude":{"driver":"claudeAgent","config":{"idleCompaction":mode,"binaryPath":binary}}},
                "projectSettingsOverrides":{"project":{"providerInstances":{"custom-claude":{"enabled":project_enabled}}}}
            }).to_string()).unwrap();
        };
        configure("off", true);
        assert!(!enqueue(dir, "thread", "run", clock).unwrap());
        configure("beforeCacheExpires", false);
        assert!(!enqueue(dir, "thread", "run", clock).unwrap());
        configure("beforeCacheExpires", true);
        db.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.settledOverride','settled')", []).unwrap();
        assert!(!enqueue(dir, "thread", "run", clock).unwrap());
        db.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_remove(payload_json,'$.settledOverride')", []).unwrap();
        // A thread waiting to move, moving or moved starts nothing here.
        db.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_set(payload_json,'$.handoff.state','pending')", []).unwrap();
        assert!(!enqueue(dir, "thread", "run", clock).unwrap());
        db.execute("UPDATE orchestration_v2_projection_threads SET payload_json=json_remove(payload_json,'$.handoff')", []).unwrap();

        let mut result = provider_run::Completed {
            session_id: session.into(),
            cursor: None,
            text: String::new(),
            completed_at: None,
            context_tokens: Some(MIN_CONTEXT_TOKENS - 1),
            prompt_cache_expires_at: Some(expires),
        };
        let tx = db.transaction().unwrap();
        assert!(Timer::for_completion(&tx, "thread", "run", &result).is_none());
        result.context_tokens = Some(MIN_CONTEXT_TOKENS);
        let timer = || Timer::for_completion(&tx, "thread", "run", &result).unwrap();
        let expired = timer();
        let waiting = timer();
        tx.commit().unwrap();
        let mut timers = Timers::default();
        timers.insert(expired);
        timers.dispatch_at(dir, expires);
        assert!(timers.0.is_empty());
        timers.insert(waiting);
        timers.dispatch_at(dir, expires - LEAD - Duration::from_millis(1));
        assert_eq!(timers.0.len(), 1);
        db.execute(
            "UPDATE native_provider_threads SET native_session='different-session'",
            [],
        )
        .unwrap();
        assert!(!enqueue(dir, "thread", "run", clock).unwrap());
        db.execute(
            "UPDATE native_provider_threads SET native_session=?1",
            [session],
        )
        .unwrap();
        timers.dispatch_at(dir, expires - LEAD);
        assert!(timers.0.is_empty());
        assert!(!enqueue(dir, "thread", "run", clock).unwrap());
        let (prompt, message): (String, String) = db
            .query_row(
                "SELECT job.prompt,message.payload_json FROM native_provider_jobs job
             JOIN orchestration_v2_projection_messages message USING(run_id)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(prompt, "/compact");
        let message: Value = serde_json::from_str(&message).unwrap();
        assert_eq!(message["createdBy"], "agent");
        assert_eq!(message["creationSource"], "server");
        assert_eq!(message["idleCompaction"], "beforeCacheExpires");

        assert_eq!(
            driver(&settings(dir).unwrap(), "custom-claude").unwrap().1,
            binary
        );
        // A turn waits out whatever holds its folder, such as a worktree removal.
        let lease = crate::workspace_lease::acquire(dir);
        let mut epoch = worker::settled_epoch();
        workers.activate();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let state = || {
            db.query_row("SELECT state,error FROM native_provider_jobs", [], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })
            .unwrap()
        };
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(state().0, "running");
        drop(lease);
        while matches!(state().0.as_str(), "queued" | "running")
            && std::time::Instant::now() < deadline
        {
            worker::wait_settled(
                &mut epoch,
                deadline.saturating_duration_since(std::time::Instant::now()),
            );
        }
        let recorded_session: String = db
            .query_row(
                "SELECT native_session FROM native_provider_threads",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(state(), ("completed".into(), None));
        assert_eq!(recorded_session, session);
    }
}
