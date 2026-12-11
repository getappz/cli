use super::{Connection, OptionalExtension, PAGE_ITEMS, Result, Value, history, records};
use std::collections::BTreeMap;

const LIVE_RUN: &str = "'queued','preparing','starting','running','waiting'";
const LIVE_NODE: &str = "'pending','starting','running','waiting'";

// The database window has two extra rows or turns for paging lookahead. Control
// records belong to that candidate window, before the wire byte budget trims it.
pub(super) struct Cohort {
    ids: String,
    items: String,
    nodes: String,
    latest_todo: Option<String>,
}

impl Cohort {
    pub(super) fn load(db: &Connection, thread: &str, entries: &[history::Entry]) -> Result<Self> {
        let local: Vec<_> = entries
            .iter()
            .rev()
            .filter(|row| row.source == thread)
            .collect();
        let user_turns: Vec<_> = local
            .iter()
            .enumerate()
            .filter(|(_, row)| row.starts_turn)
            .take(12)
            .map(|(index, _)| index)
            .collect();
        let row_limit = if user_turns.first().is_some_and(|&index| index < 500) {
            502
        } else {
            PAGE_ITEMS + 2
        };
        let raw_limit = local
            .iter()
            .enumerate()
            .filter(|(_, row)| row.raw_turn)
            .nth(151)
            .map_or(local.len(), |(index, _)| index + 1);
        let limit = user_turns
            .get(11)
            .map_or(raw_limit, |index| index + 1)
            .min(row_limit);
        let items = serde_json::to_string(
            &local
                .iter()
                .take(limit)
                .map(|row| &row.id)
                .collect::<Vec<_>>(),
        )?;
        // CROSS JOIN keeps the wanted ids outermost; the planner otherwise reads the whole
        // thread once for each of them.
        let ids: Value = serde_json::from_str(&db.query_row(
            "WITH selected AS (
                SELECT i.turn_item_id, i.run_id, i.type FROM json_each(?2) wanted
                CROSS JOIN orchestration_v2_projection_turn_items i ON i.turn_item_id=wanted.value
                WHERE i.thread_id=?1
             ), retained AS (
                SELECT turn_item_id FROM selected
                UNION SELECT turn_item_id FROM (
                    SELECT turn_item_id FROM orchestration_v2_projection_turn_items
                    WHERE thread_id=?1 ORDER BY ordinal DESC,turn_item_id DESC LIMIT 1
                )
                UNION SELECT turn_item_id FROM orchestration_v2_projection_turn_items
                WHERE thread_id=?1 AND type='run_interrupt_request' AND status<>'cancelled'
                  AND run_id IN (SELECT run_id FROM selected WHERE type='run_interrupt_result')
             )
             SELECT json_object(
                'item',json_group_array(i.turn_item_id),
                'run',json_group_array(i.run_id),'node',json_group_array(i.node_id),
                'providerThread',json_group_array(i.provider_thread_id),
                'providerTurn',json_group_array(i.provider_turn_id),
                'message',json_group_array(CASE
                    WHEN i.type IN ('user_message','assistant_message') AND json_valid(i.payload_json)
                    THEN json_array(json_extract(i.payload_json,'$.messageId'),i.ordinal) END),
                'plan',json_group_array(CASE WHEN json_valid(i.payload_json) THEN json_extract(i.payload_json,'$.planId') END),
                'checkpoint',json_group_array(CASE WHEN json_valid(i.payload_json) THEN json_extract(i.payload_json,'$.checkpointId') END),
                'handoff',json_group_array(CASE WHEN json_valid(i.payload_json) THEN json_extract(i.payload_json,'$.contextHandoffId') END)
             ) FROM retained JOIN orchestration_v2_projection_turn_items i USING (turn_item_id)",
            rusqlite::params![thread, items], |row| row.get::<_, String>(0),
        )?)?;
        let latest_todo = db.query_row(
            "SELECT p.plan_id FROM orchestration_v2_projection_plans p
             JOIN orchestration_v2_projection_runs r ON r.run_id=p.run_id AND r.thread_id=p.thread_id
             WHERE p.thread_id=?1 AND p.kind='todo_list' AND p.status<>'superseded'
             ORDER BY r.ordinal DESC, (
                SELECT MAX(i.ordinal) FROM orchestration_v2_projection_turn_items i
                WHERE i.thread_id=p.thread_id AND i.run_id=p.run_id AND i.type='todo_list'
                  AND CASE WHEN json_valid(i.payload_json) THEN json_extract(i.payload_json,'$.planId') END=p.plan_id
             ) DESC, p.plan_id DESC LIMIT 1",
            [thread], |row| row.get(0),
        ).optional()?;
        let items = ids["item"].to_string();
        let ids = ids.to_string();
        let nodes = db.query_row(
            &format!("WITH RECURSIVE retained(node_id) AS (
                SELECT value FROM json_each(?2,'$.node')
                UNION SELECT node_id FROM orchestration_v2_projection_nodes n
                WHERE n.thread_id=?1 AND n.status IN ({LIVE_NODE}) AND NOT (
                    n.kind='todo_list' AND n.run_id IS NOT NULL AND NOT EXISTS (
                        SELECT 1 FROM orchestration_v2_projection_runs r
                        WHERE r.run_id=n.run_id AND r.status IN ({LIVE_RUN})))
                UNION SELECT root_node_id FROM orchestration_v2_projection_run_attempts
                WHERE thread_id=?1 AND (status IN ({LIVE_NODE}) OR {run_ids})
                UNION SELECT json_extract(payload_json,'$.rootNodeId') FROM orchestration_v2_projection_runs
                WHERE thread_id=?1 AND (status IN ({LIVE_RUN}) OR {run_ids})
                UNION SELECT node_id FROM orchestration_v2_projection_runtime_requests
                WHERE thread_id=?1 AND status IN ('pending','waiting')
                UNION SELECT parent_node_id FROM orchestration_v2_projection_subagents
                WHERE thread_id=?1 AND status IN ({LIVE_NODE})
                UNION SELECT node_id FROM orchestration_v2_projection_provider_turns
                WHERE thread_id=?1 AND status IN ('starting','running','waiting')
                UNION SELECT n.parent_node_id FROM retained JOIN orchestration_v2_projection_nodes n
                  ON n.node_id=retained.node_id AND n.thread_id=?1
             ) SELECT json_group_array(node_id) FROM retained WHERE node_id IS NOT NULL",
                run_ids = member("run_id", "run")),
            rusqlite::params![thread, ids], |row| row.get(0),
        )?;
        Ok(Self {
            ids,
            items,
            nodes,
            latest_todo,
        })
    }

    pub(super) fn controls(
        &self,
        db: &Connection,
        thread: &str,
        table: &str,
    ) -> Result<Vec<Value>> {
        let run = member("run_id", "run");
        let node = node_member("node_id");
        let provider_thread = member("provider_thread_id", "providerThread");
        let provider_turn = member("provider_turn_id", "providerTurn");
        let (filter, order) = match table {
            "run_attempts" => (format!("status IN ({LIVE_NODE}) OR {run}"), "run_id, attempt_ordinal"),
            "nodes" => (node, "coalesce(started_at,''), node_id"),
            "subagents" => (format!("status IN ({LIVE_NODE}) OR {run} OR {}", node_member("parent_node_id")), "coalesce(started_at,''), subagent_id"),
            "provider_sessions" => return records(db, rusqlite::params![thread, self.ids],
                "SELECT DISTINCT s.payload_json FROM orchestration_v2_projection_provider_sessions s
                 JOIN orchestration_v2_projection_provider_session_bindings b USING (provider_session_id)
                 LEFT JOIN orchestration_v2_projection_provider_threads t USING (provider_session_id)
                 WHERE b.thread_id=?1 AND (s.status IN ('starting','running','waiting')
                    OR t.provider_thread_id IN (SELECT value FROM json_each(?2,'$.providerThread')))
                 ORDER BY s.updated_at,s.provider_session_id"),
            "provider_threads" => return records(db, rusqlite::params![thread, self.ids, self.nodes],
                &format!("SELECT payload_json FROM orchestration_v2_projection_provider_threads
                 WHERE (thread_id=?1 AND status='active') OR {provider_thread} OR {}
                 ORDER BY coalesce(first_run_ordinal,0),provider_thread_id", node_member("owner_node_id"))),
            "provider_turns" => (format!("status IN ('starting','running','waiting') OR {provider_turn} OR {node}"), "provider_thread_id, ordinal"),
            "runtime_requests" => (format!("status IN ('pending','waiting') OR {node} OR {provider_turn}"), "created_at, runtime_request_id"),
            "plans" => (format!("(status='active' AND NOT (
                kind='todo_list' AND run_id IS NOT NULL AND NOT EXISTS (
                    SELECT 1 FROM orchestration_v2_projection_runs r
                    WHERE r.run_id=record.run_id AND r.status IN ({LIVE_RUN}))))
                OR plan_id=?3 OR {}", member("plan_id", "plan")),
                "CASE WHEN plan_id=?3 THEN (
                    SELECT max(other.plan_id) FROM orchestration_v2_projection_plans other
                    WHERE other.thread_id=?1 AND other.run_id=record.run_id)
                 ELSE plan_id END, plan_id=?3"),
            "checkpoint_scopes" => (format!("{run} OR {node} OR kind='manual'"), "ordinal_within_parent, scope_id"),
            "checkpoints" => (format!("status IN ('pending','capturing')
                OR (run_id IS NULL AND ordinal_within_scope=0 AND status='ready')
                OR checkpoint_id=(SELECT checkpoint_id FROM orchestration_v2_projection_checkpoints
                    WHERE thread_id=?1 AND status='ready' AND app_run_ordinal IS NOT NULL
                    ORDER BY app_run_ordinal DESC LIMIT 1)
                OR {run} OR {node} OR {}", member("checkpoint_id", "checkpoint")), "scope_id, ordinal_within_scope"),
            "context_handoffs" => (format!("status IN ('pending','ready') OR {}", member("context_handoff_id", "handoff")), "rowid"),
            "context_transfers" => return records(db, rusqlite::params![thread, self.ids],
                &format!("SELECT payload_json FROM orchestration_v2_projection_context_transfers
                WHERE (target_thread_id=?1 OR source_thread_id=?1) AND (
                    status IN ('pending','running','waiting') OR {} OR {})
                ORDER BY rowid", member("target_run_id", "run"), member("json_extract(payload_json,'$.contextHandoffId')", "handoff"))),
            _ => unreachable!("unknown bounded control table"),
        };
        let sql = format!(
            "SELECT payload_json FROM orchestration_v2_projection_{table} record
             WHERE thread_id=?1 AND ({filter}) ORDER BY {order}"
        );
        let mut query = db.prepare_cached(&sql)?;
        let mut params = vec![Some(thread), Some(self.ids.as_str())];
        if query.parameter_count() == 3 {
            params.push(if table == "plans" {
                self.latest_todo.as_deref()
            } else {
                Some(&self.nodes)
            });
        }
        let rows = query.query_map(rusqlite::params_from_iter(params), |row| {
            row.get::<_, String>(0)
        })?;
        rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
    }

    pub(super) fn run_filter(&self) -> String {
        let silent = |alias: &str| {
            format!(
                "(
            {alias}.status<>'failed' AND EXISTS (
                SELECT 1 FROM orchestration_v2_projection_messages prompt
                WHERE prompt.message_id=json_extract({alias}.payload_json,'$.userMessageId')
                  AND prompt.role='user'
                  AND lower(trim(json_extract(prompt.payload_json,'$.text'),
                    char(9,10,11,12,13,32,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,
                         8200,8201,8202,8232,8233,8239,8287,12288,65279)))='/compact'
                  AND coalesce(json_array_length(prompt.payload_json,'$.attachments'),0)=0
                  AND (json_extract(prompt.payload_json,'$.idleCompaction') IS NOT NULL
                    OR (json_extract(prompt.payload_json,'$.createdBy')='agent'
                        AND json_extract(prompt.payload_json,'$.creationSource')='server'))
            ) AND NOT EXISTS (
                SELECT 1 FROM orchestration_v2_projection_turn_items item
                WHERE item.thread_id={alias}.thread_id AND item.run_id={alias}.run_id
                  AND item.type='compaction' AND item.status='failed'
            ))"
            )
        };
        format!(
            "AND (status IN ({LIVE_RUN}) OR {} OR run_id=?3
            OR run_id=(SELECT r.run_id FROM orchestration_v2_projection_runs r
                WHERE r.thread_id=?1 AND NOT (r.status='queued' AND
                  json_extract(r.payload_json,'$.queueHeld') IS 1)
                AND NOT (r.status='cancelled' AND json_extract(r.payload_json,'$.startedAt') IS NULL
                    AND r.completed_at IS NOT NULL AND EXISTS (
                        SELECT 1 FROM orchestration_v2_projection_runs older
                        WHERE older.thread_id=r.thread_id AND older.ordinal<r.ordinal
                          AND older.status<>'queued' AND NOT {older_silent}
                          AND (older.completed_at IS NULL OR julianday(older.completed_at)>=julianday(r.completed_at))
                    ))
                AND NOT {silent}
                ORDER BY r.ordinal DESC,r.run_id DESC LIMIT 1)
            OR (?3 IS NOT NULL AND run_id=(
                SELECT r.run_id FROM orchestration_v2_projection_runs r
                WHERE r.thread_id=?1 AND r.provider_thread_id IS NOT NULL
                  AND json_extract(r.payload_json,'$.startedAt') IS NOT NULL
                ORDER BY r.ordinal DESC LIMIT 1)))",
            member("run_id", "run"),
            silent = silent("r"),
            older_silent = silent("older"),
        )
    }

    pub(super) fn run_params<'a>(&'a self, thread: &'a str) -> [Option<&'a str>; 3] {
        [
            Some(thread),
            Some(self.ids.as_str()),
            self.latest_todo.as_deref(),
        ]
    }

    pub(super) fn dependencies(&self, db: &Connection, thread: &str) -> Result<Vec<Value>> {
        records(db, rusqlite::params![thread, self.items],
            "SELECT json_set(i.payload_json,'$.id', i.turn_item_id,'$.ordinal',i.ordinal)
             FROM orchestration_v2_projection_turn_items i
             WHERE i.thread_id=?1 AND (
                (i.type='run_interrupt_request' AND i.turn_item_id IN (SELECT value FROM json_each(?2)))
                OR (i.type IN ('user_input_request','approval_request') AND EXISTS (
                     SELECT 1 FROM orchestration_v2_projection_runtime_requests r
                     WHERE r.thread_id=?1 AND r.status='pending'
                       AND (r.node_id=i.node_id OR i.turn_item_id IN (SELECT value FROM json_each(?2)))
                       AND r.runtime_request_id=CASE WHEN json_valid(i.payload_json)
                           THEN json_extract(i.payload_json,'$.requestId') END
                )))
             ORDER BY i.ordinal,i.turn_item_id")
    }

    pub(super) fn message_ordinals(&self) -> Result<BTreeMap<String, i64>> {
        let ids: Value = serde_json::from_str(&self.ids)?;
        let mut ordinals = BTreeMap::new();
        for row in ids["message"].as_array().unwrap() {
            if let (Some(id), Some(ordinal)) = (row[0].as_str(), row[1].as_i64()) {
                ordinals
                    .entry(id.to_owned())
                    .and_modify(|current| *current = ordinal.min(*current))
                    .or_insert(ordinal);
            }
        }
        Ok(ordinals)
    }
}

fn member(column: &str, group: &str) -> String {
    format!("{column} IN (SELECT value FROM json_each(?2,'$.{group}'))")
}

fn node_member(column: &str) -> String {
    format!("{column} IN (SELECT value FROM json_each(?3))")
}
