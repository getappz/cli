use rusqlite::{Connection, OptionalExtension, params, types::Value as SqlValue};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(crate) struct Entry {
    pub source: String,
    pub id: String,
    pub ordinal: i64,
    pub kind: String,
    pub starts_turn: bool,
    pub message_id: Option<String>,
    pub raw_turn: bool,
    pub run_id: Option<String>,
    pub visibility: &'static str,
    /// Which thread of the lineage the row came from, oldest first.
    segment: usize,
    marker: Option<Value>,
    pub deferred: Option<Value>,
}

impl Entry {
    /// Where the row sits in its lineage. A fork marker comes before its thread's own rows.
    pub fn key(&self) -> (usize, i64, &str) {
        match self.marker {
            Some(_) => (self.segment, MARKER, ""),
            None => (self.segment, self.ordinal, &self.id),
        }
    }

    /// The position just before this row, or just after it when `inclusive`.
    pub fn bound(&self, inclusive: bool) -> Bound<'_> {
        let (segment, ordinal, id) = self.key();
        Bound {
            segment,
            ordinal,
            id,
            inclusive,
        }
    }

    pub fn item(&self, db: &Connection) -> Result<Value> {
        if let Some(marker) = &self.marker {
            return Ok(marker.clone());
        }
        let payload: String = db.query_row(
            "SELECT json_set(payload_json,'$.id',turn_item_id,'$.ordinal',ordinal)
             FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 AND turn_item_id=?2",
            params![self.source, self.id],
            |row| row.get(0),
        )?;
        let mut item: Value = serde_json::from_str(&payload)?;
        if let Some(deferred) = &self.deferred {
            item["deferredWork"] = deferred.clone();
        }
        Ok(item)
    }
}

// Older native jobs wrote 'turn_start' for their queued prompt.
// Check `r.status` before `i.payload_json` so completed/running turns short-circuit without reading JSON blobs.
pub(crate) const LOCAL_VISIBILITY: &str = "
    NOT (i.type='user_message'
       AND (r.status IS 'queued' OR
            (r.status IS 'cancelled' AND json_extract(r.payload_json,'$.startedAt') IS NULL) OR
            (r.status IS 'rolled_back' AND ?2 IS NOT NULL
             AND json_extract(r.payload_json,'$.startedAt') IS NULL
             AND EXISTS (SELECT 1 FROM orchestration_v2_projection_run_attempts a
                         WHERE a.run_id=i.run_id AND a.status='cancelled')))
       AND CASE WHEN json_valid(i.payload_json) THEN
           json_extract(i.payload_json,'$.inputIntent') IS 'queued_turn'
           OR (json_extract(i.payload_json,'$.inputIntent') IS 'turn_start'
               AND i.turn_item_id IS 'item:' || json_extract(r.payload_json,'$.userMessageId')
               AND i.node_id IS 'node:' || r.run_id)
           ELSE 0 END)
    AND NOT (i.type='run_interrupt_result'
       AND EXISTS (SELECT 1 FROM orchestration_v2_projection_run_attempts a
                   WHERE a.run_id=i.run_id AND a.root_node_id=i.node_id AND a.status='superseded')
       AND NOT EXISTS (SELECT 1 FROM orchestration_v2_projection_turn_items paired
                       WHERE paired.thread_id=i.thread_id AND paired.run_id=i.run_id
                         AND paired.type='run_interrupt_request' AND paired.status<>'cancelled'))";

const WORK_ITEM: &str = "SELECT i.status='completed' AND i.inline_work_output=0,
       a.attempt_id, r.status IS 'completed' OR a.status IS 'superseded'
     FROM orchestration_v2_projection_turn_items i
     LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id AND r.thread_id=i.thread_id
     LEFT JOIN orchestration_v2_projection_nodes n ON n.node_id=i.node_id
     LEFT JOIN orchestration_v2_projection_run_attempts a ON a.attempt_id=(
       SELECT attempt_id FROM orchestration_v2_projection_run_attempts
       WHERE run_id=i.run_id AND root_node_id=coalesce(n.root_node_id,i.node_id)
       ORDER BY attempt_ordinal DESC LIMIT 1)
     WHERE i.thread_id=?1 AND i.turn_item_id=?2";

fn work_item(
    query: &mut rusqlite::Statement<'_>,
    entry: &Entry,
) -> rusqlite::Result<(bool, Option<String>, bool)> {
    query.query_row(params![entry.source, entry.id], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
}

fn work_type(kind: &str) -> bool {
    matches!(
        kind,
        "command_execution"
            | "reasoning"
            | "file_change"
            | "file_search"
            | "web_search"
            | "dynamic_tool"
    )
}

pub(crate) fn work_page(db: &Connection, entries: Vec<Entry>, start: usize) -> Result<Vec<Entry>> {
    let mut query = db.prepare_cached(WORK_ITEM)?;
    let anchor = &entries[start];
    let (_, attempt, _) = work_item(&mut query, anchor)?;
    let source = anchor.source.clone();
    let run = anchor.run_id.clone();
    let mut results = Vec::new();
    for entry in entries.into_iter().skip(start) {
        if entry.source != source || entry.run_id != run || !work_type(&entry.kind) {
            continue;
        }
        let (completed, entry_attempt, _) = work_item(&mut query, &entry)?;
        if completed && entry_attempt == attempt {
            results.push(entry);
        }
    }
    Ok(results)
}

pub(crate) fn foldable_groups(
    db: &Connection,
    entries: &[Entry],
    inline_limit: usize,
) -> Result<Vec<Vec<usize>>> {
    let mut blocked = BTreeSet::new();
    for entry in entries {
        let Some(run) = entry.run_id.as_deref() else {
            continue;
        };
        if matches!(
            entry.kind.as_str(),
            "run_interrupt_request" | "run_interrupt_result"
        ) {
            blocked.insert(run);
        } else if entry.kind == "error" {
            let item = entry.item(db)?;
            if item["status"] == "failed" && item["parentItemId"].is_null() {
                blocked.insert(run);
            }
        }
    }
    let mut query = db.prepare_cached(WORK_ITEM)?;
    let mut segments = BTreeMap::new();
    let mut groups: BTreeMap<_, Vec<_>> = BTreeMap::new();
    for (index, entry) in entries.iter().enumerate() {
        let Some(run) = entry.run_id.as_deref() else {
            continue;
        };
        let segment = segments.entry(run).or_insert(0);
        if entry.kind == "user_message" {
            *segment += 1;
        }
        if blocked.contains(run) || !work_type(&entry.kind) {
            continue;
        }
        let (completed, attempt, foldable) = work_item(&mut query, entry)?;
        if completed && foldable {
            groups
                .entry((&entry.source, run, *segment, attempt))
                .or_default()
                .push(index);
        }
    }
    Ok(groups
        .into_values()
        .filter(|group| group.len() > inline_limit)
        .collect())
}

pub(crate) fn visible(db: &Connection, thread: &str) -> Result<Vec<Entry>> {
    let lineage = lineage(db, thread)?;
    let mut entries = Vec::new();
    for (index, segment) in lineage.0.iter().enumerate() {
        entries.extend(segment.marker(index));
        entries.extend(local(
            db,
            segment,
            index,
            "",
            &[],
            "ORDER BY i.ordinal,i.turn_item_id",
        )?);
    }
    let mut started = BTreeSet::new();
    for entry in &mut entries {
        if matches!(entry.kind.as_str(), "user_message" | "notification") {
            let first = entry
                .run_id
                .as_ref()
                .is_some_and(|id| started.insert(id.clone()));
            if entry.kind == "notification" {
                entry.raw_turn = first;
            }
        }
    }
    Ok(entries)
}

/// One thread's share of a history.
struct Segment {
    thread: String,
    /// The fork that limits these rows: the child thread and the parent run's ordinal.
    cutoff: Option<(String, i64)>,
    v1_import: bool,
    /// The fork row ahead of this thread's own rows: the parent thread and the item.
    marker: Option<(String, Value)>,
}

impl Segment {
    fn marker(&self, segment: usize) -> Option<Entry> {
        let (source, marker) = self.marker.as_ref()?;
        Some(Entry {
            source: source.clone(),
            id: format!("turn-item:fork:{}", self.thread),
            ordinal: 0,
            kind: "fork".into(),
            starts_turn: false,
            // A parent's own fork row is inherited, like the rows around it.
            visibility: if self.cutoff.is_some() {
                "inherited"
            } else {
                "synthetic"
            },
            segment,
            marker: Some(marker.clone()),
            deferred: None,
            message_id: None,
            raw_turn: false,
            run_id: None,
        })
    }
}

/// The threads a history is read from, the oldest ancestor first and the thread itself last.
pub(crate) struct Lineage(Vec<Segment>);

impl Lineage {
    /// The index of the segment holding `thread`'s own rows.
    pub fn segment_of(&self, thread: &str) -> Option<usize> {
        self.0.iter().position(|segment| segment.thread == thread)
    }

    /// The position after every row.
    pub fn newest(&self) -> Bound<'static> {
        Bound {
            segment: self.0.len().saturating_sub(1),
            ordinal: i64::MAX,
            id: "",
            inclusive: false,
        }
    }
}

pub(crate) fn lineage(db: &Connection, thread: &str) -> Result<Lineage> {
    Ok(Lineage(segments(db, thread, None, &mut BTreeSet::new())?))
}

fn segments(
    db: &Connection,
    thread: &str,
    cutoff: Option<(&str, i64)>,
    seen: &mut BTreeSet<String>,
) -> Result<Vec<Segment>> {
    if !seen.insert(thread.to_owned()) {
        return Ok(Vec::new());
    }
    let meta: Option<(String, String)> = db
        .query_row(
            "SELECT payload_json,created_at FROM orchestration_v2_projection_threads
         WHERE thread_id=?1 AND (?2 OR deleted_at IS NULL)",
            params![thread, cutoff.is_some()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((meta, created_at)) = meta else {
        return Ok(Vec::new());
    };
    let meta: Value = serde_json::from_str(&meta)?;
    let fork = &meta["forkedFrom"];
    let mut found = Vec::new();
    let mut marker = None;
    if meta["lineage"]["sideChat"] != true
        && fork["type"] == "run"
        && let (Some(parent), Some(run)) = (fork["threadId"].as_str(), fork["runId"].as_str())
        && !seen.contains(parent)
    {
        let ordinal: Option<i64> = db.query_row(
            "SELECT ordinal FROM orchestration_v2_projection_runs WHERE thread_id=?1 AND run_id=?2",
            params![parent, run], |row| row.get(0),
        ).optional()?;
        if let Some(ordinal) = ordinal {
            found = segments(db, parent, Some((thread, ordinal)), seen)?;
        }
        if ordinal.is_some()
            || db.query_row(
                "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1)",
                [parent],
                |row| row.get::<_, bool>(0),
            )?
        {
            let item = json!({
                "id":format!("turn-item:fork:{thread}"),"threadId":thread,"runId":null,"nodeId":null,
                "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,
                "status":"completed","title":"Forked from conversation","startedAt":null,
                "completedAt":created_at,"updatedAt":created_at,"type":"fork","source":fork,
                "targetThreadId":thread,
            });
            marker = Some((parent.to_owned(), item));
        }
    }
    found.push(Segment {
        thread: thread.to_owned(),
        cutoff: cutoff.map(|(child, ordinal)| (child.to_owned(), ordinal)),
        v1_import: meta["historyOrigin"] == "v1_import",
        marker,
    });
    Ok(found)
}

const STARTS_TURN: &str = "CASE WHEN i.type='user_message' AND json_valid(i.payload_json) THEN
             (json_extract(i.payload_json,'$.createdBy') IS 'user'
                AND coalesce(json_extract(i.payload_json,'$.inputIntent') IN ('turn_start','queued_turn'),0))
             ELSE 0 END";

/// The query for a segment's visible rows. `filter` (its arguments bound from `?5`) narrows them;
/// `tail` supplies the ORDER BY and any LIMIT.
fn local_sql(columns: &str, filter: &str, tail: &str) -> String {
    format!(
        "SELECT {columns}
         FROM orchestration_v2_projection_turn_items i
         LEFT JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id AND r.thread_id=i.thread_id
         LEFT JOIN orchestration_v2_projection_threads fork ON fork.thread_id=?2
         WHERE i.thread_id=?1 AND (
           (?2 IS NULL AND r.status IS NOT 'rolled_back')
           OR (?2 IS NOT NULL AND (
             (i.run_id IS NULL AND ?4)
             OR (r.ordinal<=?3 AND CASE WHEN fork.fork_run_ids_json IS NOT NULL THEN
               r.run_id IN (SELECT value FROM json_each(
               (SELECT fork_run_ids_json FROM orchestration_v2_projection_threads WHERE thread_id=?2)))
               ELSE NOT coalesce(r.status='rolled_back'
                 AND julianday(r.completed_at)<julianday(fork.created_at),0) END)
           ))
         ) AND {LOCAL_VISIBILITY}
           AND (i.turn_item_id NOT GLOB 'migration:v1:turn-item:*' OR {published})
           {filter}
         {tail}",
        published = crate::legacy_history::published_event("i.thread_id", "i.turn_item_id"),
    )
}

fn local_params(segment: &Segment, args: &[SqlValue]) -> Vec<SqlValue> {
    let cutoff = segment.cutoff.as_ref();
    let mut params: Vec<SqlValue> = vec![
        segment.thread.clone().into(),
        cutoff.map(|(child, _)| child.clone()).into(),
        cutoff.map(|(_, ordinal)| *ordinal).into(),
        segment.v1_import.into(),
    ];
    params.extend_from_slice(args);
    params
}

fn local(
    db: &Connection,
    segment: &Segment,
    index: usize,
    filter: &str,
    args: &[SqlValue],
    tail: &str,
) -> Result<Vec<Entry>> {
    let columns = format!(
        "i.turn_item_id,i.ordinal,i.type,{STARTS_TURN},
           CASE WHEN i.type IN ('user_message','assistant_message') AND json_valid(i.payload_json)
                THEN json_extract(i.payload_json,'$.messageId') END,
           CASE WHEN i.type='user_message' AND json_valid(i.payload_json) THEN
             coalesce(json_extract(i.payload_json,'$.inputIntent') IN ('turn_start','queued_turn'),0)
             ELSE 0 END,
           i.run_id"
    );
    let mut query = db.prepare_cached(&local_sql(&columns, filter, tail))?;
    let visibility = if segment.cutoff.is_some() {
        "inherited"
    } else {
        "local"
    };
    let rows = query.query_map(
        rusqlite::params_from_iter(local_params(segment, args)),
        |row| {
            Ok(Entry {
                source: segment.thread.clone(),
                id: row.get(0)?,
                ordinal: row.get(1)?,
                kind: row.get(2)?,
                starts_turn: row.get(3)?,
                visibility,
                segment: index,
                marker: None,
                deferred: None,
                message_id: row.get(4)?,
                raw_turn: row.get(5)?,
                run_id: row.get(6)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The ordinal of a fork marker's position, below every stored row.
pub(crate) const MARKER: i64 = i64::MIN;

/// A position in a lineage, ordered by `(segment, ordinal, id)`.
pub(crate) struct Bound<'a> {
    pub segment: usize,
    pub ordinal: i64,
    pub id: &'a str,
    pub inclusive: bool,
}

impl Bound<'_> {
    fn filter(&self) -> String {
        let op = if self.inclusive { "<=" } else { "<" };
        format!("AND (i.ordinal<?5 OR (i.ordinal=?5 AND i.turn_item_id{op}?6))")
    }

    fn args(&self) -> [SqlValue; 2] {
        [self.ordinal.into(), self.id.to_owned().into()]
    }

    /// Whether the fork marker of `segment` lies before this position.
    fn past_marker(&self, segment: usize) -> bool {
        segment < self.segment || self.ordinal > MARKER || self.inclusive
    }

    /// The filter and arguments for the rows of `segment`, which is at or before this one.
    fn narrow(&self, segment: usize) -> (String, Vec<SqlValue>) {
        if segment == self.segment {
            (self.filter(), self.args().into())
        } else {
            (String::new(), Vec::new())
        }
    }

    /// The segments that hold rows before this position, with each one's index.
    fn segments<'l>(
        &self,
        lineage: &'l Lineage,
    ) -> impl DoubleEndedIterator<Item = (usize, &'l Segment)> {
        lineage.0.iter().enumerate().take(self.segment + 1)
    }
}

/// The position of a row, if it is visible in `thread`'s share of the lineage.
pub(crate) fn find<'a>(
    db: &Connection,
    lineage: &Lineage,
    thread: &str,
    id: &'a str,
    inclusive: bool,
) -> Result<Option<Bound<'a>>> {
    for (index, segment) in lineage.0.iter().enumerate() {
        // A marker names the parent thread, though it sits ahead of the child's rows.
        if let Some((source, _)) = &segment.marker
            && source == thread
            && id.strip_prefix("turn-item:fork:") == Some(segment.thread.as_str())
        {
            return Ok(Some(Bound {
                segment: index,
                ordinal: MARKER,
                id: "",
                inclusive,
            }));
        }
        if segment.thread == thread {
            let rows = local(
                db,
                segment,
                index,
                "AND i.turn_item_id=?5",
                &[id.to_owned().into()],
                "LIMIT 1",
            )?;
            if let Some(row) = rows.first() {
                return Ok(Some(Bound {
                    segment: index,
                    ordinal: row.ordinal,
                    id,
                    inclusive,
                }));
            }
        }
    }
    Ok(None)
}

/// The last `limit` visible rows before `before`, oldest first. This equals the matching end of
/// `visible`, `raw_turn` included.
pub(crate) fn tail(
    db: &Connection,
    lineage: &Lineage,
    before: &Bound<'_>,
    limit: usize,
) -> Result<Vec<Entry>> {
    let mut newest_first = Vec::new();
    for (index, segment) in before.segments(lineage).rev() {
        if newest_first.len() == limit {
            break;
        }
        let (filter, args) = before.narrow(index);
        let mut rows = local(
            db,
            segment,
            index,
            &filter,
            &args,
            &format!(
                "ORDER BY i.ordinal DESC,i.turn_item_id DESC LIMIT {}",
                limit - newest_first.len()
            ),
        )?;
        rows.reverse();
        mark_raw_turns(db, segment, &mut rows)?;
        newest_first.extend(rows.into_iter().rev());
        if newest_first.len() < limit && before.past_marker(index) {
            newest_first.extend(segment.marker(index));
        }
    }
    newest_first.reverse();
    Ok(newest_first)
}

/// The visible rows from `low` to `high`, both `(segment, ordinal)` and inclusive, oldest first,
/// as `tail` returns them.
pub(crate) fn between(
    db: &Connection,
    lineage: &Lineage,
    low: (usize, i64),
    high: (usize, i64),
) -> Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for (index, segment) in lineage.0.iter().enumerate().take(high.0 + 1).skip(low.0) {
        let from = if index == low.0 { low.1 } else { MARKER };
        let to = if index == high.0 { high.1 } else { i64::MAX };
        if from == MARKER {
            entries.extend(segment.marker(index));
        }
        let mut rows = local(
            db,
            segment,
            index,
            "AND i.ordinal BETWEEN ?5 AND ?6",
            &[from.into(), to.into()],
            "ORDER BY i.ordinal,i.turn_item_id",
        )?;
        mark_raw_turns(db, segment, &mut rows)?;
        entries.extend(rows);
    }
    Ok(entries)
}

/// How many rows of `visible` come before `entry`.
pub(crate) fn position(db: &Connection, lineage: &Lineage, entry: &Entry) -> Result<usize> {
    let before = entry.bound(false);
    let mut count = 0;
    for (index, segment) in before.segments(lineage) {
        let (filter, args) = before.narrow(index);
        let mut query = db.prepare_cached(&local_sql("COUNT(*)", &filter, ""))?;
        let rows: i64 = query.query_row(
            rusqlite::params_from_iter(local_params(segment, &args)),
            |row| row.get(0),
        )?;
        count += usize::try_from(rows)?
            + usize::from(segment.marker.is_some() && before.past_marker(index));
    }
    Ok(count)
}

/// The first and last ordinals of the runs that have work rows among `entries`.
pub(crate) fn work_run_extent(db: &Connection, entries: &[Entry]) -> Result<Option<(i64, i64)>> {
    let runs: BTreeSet<_> = entries
        .iter()
        .filter(|entry| work_type(&entry.kind))
        .filter_map(|entry| entry.run_id.as_deref())
        .collect();
    if runs.is_empty() {
        return Ok(None);
    }
    // One lookup per run keeps both ends on the run index, as Node does.
    Ok(Some(db.query_row(
        "SELECT MIN(run.low), MAX(run.high) FROM (SELECT
           (SELECT MIN(ordinal) FROM orchestration_v2_projection_turn_items WHERE run_id=wanted.value) AS low,
           (SELECT MAX(ordinal) FROM orchestration_v2_projection_turn_items WHERE run_id=wanted.value) AS high
         FROM json_each(?1) AS wanted) AS run",
        [serde_json::to_string(&runs)?],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?))
}

/// A window can start mid-run, so an earlier message of a run may sit outside it.
fn mark_raw_turns(db: &Connection, segment: &Segment, rows: &mut [Entry]) -> Result<()> {
    let mut started = BTreeSet::new();
    for index in 0..rows.len() {
        let entry = &rows[index];
        let Some(run) = entry.run_id.clone() else {
            continue;
        };
        if !matches!(entry.kind.as_str(), "user_message" | "notification") {
            continue;
        }
        let first = started.insert(run.clone());
        if entry.kind == "notification" {
            let raw_turn = first
                && local(
                    db,
                    segment,
                    entry.segment,
                    "AND i.run_id=?5 AND i.type IN ('user_message','notification')
                     AND (i.ordinal<?6 OR (i.ordinal=?6 AND i.turn_item_id<?7))",
                    &[run.into(), entry.ordinal.into(), entry.id.clone().into()],
                    "LIMIT 1",
                )?
                .is_empty();
            rows[index].raw_turn = raw_turn;
        }
    }
    Ok(())
}

/// Whether any visible row before `before` starts a turn.
pub(crate) fn has_turn_before(
    db: &Connection,
    lineage: &Lineage,
    before: &Bound<'_>,
) -> Result<bool> {
    for (index, segment) in before.segments(lineage).rev() {
        let (filter, args) = before.narrow(index);
        let filter = format!("{filter} AND ({STARTS_TURN})");
        if !local(db, segment, index, &filter, &args, "LIMIT 1")?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Visible interrupt requests of one thread's given runs that sit before `before`.
pub(crate) fn interrupt_requests(
    db: &Connection,
    lineage: &Lineage,
    thread: &str,
    runs: &[&str],
    before: &Bound<'_>,
) -> Result<Vec<Entry>> {
    let Some(index) = lineage
        .segment_of(thread)
        .filter(|&index| index <= before.segment)
    else {
        return Ok(Vec::new());
    };
    let (filter, mut args) = before.narrow(index);
    let filter = format!(
        "{filter} AND i.type='run_interrupt_request'
           AND i.run_id IN (SELECT value FROM json_each(?{}))",
        5 + args.len()
    );
    args.push(serde_json::to_string(runs)?.into());
    local(
        db,
        &lineage.0[index],
        index,
        &filter,
        &args,
        "ORDER BY i.ordinal,i.turn_item_id",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thread_with_mixed_rows() -> Connection {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads
                (thread_id PRIMARY KEY,payload_json,created_at,deleted_at,fork_run_ids_json);
             CREATE TABLE orchestration_v2_projection_runs
                (run_id PRIMARY KEY,thread_id,ordinal,status,payload_json,completed_at);
             CREATE TABLE orchestration_v2_projection_run_attempts
                (attempt_id,run_id,root_node_id,status,attempt_ordinal);
             CREATE TABLE orchestration_v2_projection_turn_items
                (thread_id,turn_item_id,ordinal,type,run_id,node_id,status,inline_work_output,payload_json);
             CREATE INDEX turn_items_ordinal ON orchestration_v2_projection_turn_items
                (thread_id,ordinal,turn_item_id);
             CREATE TABLE orchestration_v2_legacy_imports (thread_id,transcript_imported_at);
             CREATE TABLE orchestration_events (event_id,sequence);
             INSERT INTO orchestration_v2_projection_threads VALUES
                ('t',json_object('forkedFrom',NULL),'2026-01-01',NULL,NULL);",
        )
        .unwrap();
        let mut ordinal = 0;
        for run in 1..=40 {
            let status = match run % 9 {
                0 => "queued",
                4 => "cancelled",
                _ => "completed",
            };
            db.execute(
                "INSERT INTO orchestration_v2_projection_runs VALUES (?1,'t',?2,?3,json_object('userMessageId','u'||?2),'2026-01-02')",
                params![format!("run-{run}"), run, status],
            )
            .unwrap();
            let kinds: &[(&str, &str)] = &[
                (
                    "user_message",
                    if run % 5 == 0 || run % 9 == 0 || run % 9 == 4 {
                        "queued_turn"
                    } else {
                        "turn_start"
                    },
                ),
                ("notification", ""),
                ("command_execution", ""),
                ("run_interrupt_request", ""),
                ("assistant_message", ""),
                ("notification", ""),
                ("run_interrupt_result", ""),
            ];
            for (index, (kind, intent)) in kinds.iter().enumerate() {
                // Every third row reuses the previous ordinal so ordering falls back to the id.
                if index % 3 != 2 {
                    ordinal += 1;
                }
                db.execute(
                    "INSERT INTO orchestration_v2_projection_turn_items VALUES
                        ('t',?1,?2,?3,?4,?5,'completed',0,
                         json_object('messageId','m'||?1,'inputIntent',?6,'createdBy','user'))",
                    params![
                        format!("item-{run}-{}", 9 - index),
                        ordinal,
                        kind,
                        format!("run-{run}"),
                        format!("node:run-{run}"),
                        intent
                    ],
                )
                .unwrap();
            }
        }
        db
    }

    #[test]
    fn windows_match_the_whole_index() {
        let db = thread_with_mixed_rows();
        assert_windows_match(&db, "t");
        // A fork of a fork: inherited rows, two markers, and rows of its own on each.
        for (child, parent, run) in [("c", "t", "run-30"), ("g", "c", "c-run-2")] {
            db.execute(
                "INSERT INTO orchestration_v2_projection_threads VALUES
                    (?1,json_object('forkedFrom',json_object('type','run','threadId',?2,'runId',?3)),
                     '2026-01-03',NULL,NULL)",
                params![child, parent, run],
            )
            .unwrap();
            for ordinal in 1..=3i64 {
                let run = format!("{child}-run-{ordinal}");
                db.execute(
                    "INSERT INTO orchestration_v2_projection_runs VALUES (?1,?2,?3,'completed','{}','2026-01-04')",
                    params![run, child, ordinal],
                )
                .unwrap();
                for (position, kind) in
                    (0i64..).zip(["user_message", "notification", "run_interrupt_request"])
                {
                    db.execute(
                        "INSERT INTO orchestration_v2_projection_turn_items VALUES
                            (?1,?2,?3,?4,?5,'node','completed',0,
                             json_object('inputIntent','turn_start','createdBy','user'))",
                        params![
                            child,
                            format!("{run}-{kind}"),
                            (ordinal - 1) * 3 + position,
                            kind,
                            run
                        ],
                    )
                    .unwrap();
                }
            }
            assert_windows_match(&db, child);
        }
        let hidden = db
            .query_row(
                "SELECT turn_item_id FROM orchestration_v2_projection_turn_items i
                 JOIN orchestration_v2_projection_runs r ON r.run_id=i.run_id
                 WHERE r.status='queued' AND i.type='user_message' LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .unwrap();
        let own = lineage(&db, "t").unwrap();
        assert!(find(&db, &own, "t", &hidden, false).unwrap().is_none());
        let all = visible(&db, "t").unwrap();
        let last = all.last().unwrap();
        let runs = ["run-3", "run-17"];
        let requests = interrupt_requests(&db, &own, "t", &runs, &last.bound(false)).unwrap();
        let expected: Vec<_> = all
            .iter()
            .take(all.len() - 1)
            .filter(|row| {
                row.kind == "run_interrupt_request"
                    && row.run_id.as_deref().is_some_and(|run| runs.contains(&run))
            })
            .map(|row| row.id.clone())
            .collect();
        assert_eq!(
            requests.into_iter().map(|row| row.id).collect::<Vec<_>>(),
            expected
        );
    }

    fn assert_windows_match(db: &Connection, thread: &str) {
        let all = visible(db, thread).unwrap();
        let lineage = lineage(db, thread).unwrap();
        assert!(all.len() > 100);
        let shape = |rows: &[Entry]| {
            rows.iter()
                .map(|row| {
                    (
                        row.id.clone(),
                        row.visibility,
                        row.ordinal,
                        row.starts_turn,
                        row.raw_turn,
                    )
                })
                .collect::<Vec<_>>()
        };
        for (index, row) in all.iter().enumerate() {
            assert_eq!(position(db, &lineage, row).unwrap(), index, "{}", row.id);
            let found = find(db, &lineage, &row.source, &row.id, false)
                .unwrap()
                .unwrap();
            assert_eq!(
                (found.segment, found.ordinal),
                (row.key().0, row.key().1),
                "{}",
                row.id
            );
            for inclusive in [false, true] {
                let end = index + usize::from(inclusive);
                for limit in [1, 5, 501] {
                    let got = tail(db, &lineage, &row.bound(inclusive), limit).unwrap();
                    assert_eq!(
                        shape(&got),
                        shape(&all[end.saturating_sub(limit)..end]),
                        "{} inclusive={inclusive} limit={limit}",
                        row.id
                    );
                }
            }
            let turns_before = all[..index].iter().any(|row| row.starts_turn);
            assert_eq!(
                has_turn_before(db, &lineage, &row.bound(false)).unwrap(),
                turns_before
            );
        }
        let newest = tail(db, &lineage, &lineage.newest(), all.len() + 1).unwrap();
        assert_eq!(shape(&newest), shape(&all));
        let whole = between(
            db,
            &lineage,
            (0, MARKER),
            (lineage.newest().segment, i64::MAX),
        )
        .unwrap();
        assert_eq!(shape(&whole), shape(&all));
    }
}
