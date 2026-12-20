use super::{Arc, Connection, Path, StatusCode, Value, json, shell};
use crate::thread_history as history;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod cohort;
mod compact;
mod replay;
pub(super) use compact::{BodyDeduper, Encoding};
mod wire;
pub(in crate::serve) use wire::calls_t3_tool;
use wire::items as wire_items;
pub(crate) use wire::{compact, tool_attachment, truncate};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

const PAGE_ITEMS: usize = 75;
const PAGE_BYTES: usize = 1_048_576;
const ITEM_PAYLOAD: &str = "json_set(i.payload_json,'$.id',i.turn_item_id,'$.ordinal',i.ordinal)";
const MESSAGES: &str =
    "SELECT payload_json FROM orchestration_v2_projection_messages WHERE thread_id=?1";

pub(super) enum View {
    Full,
    Bounded,
    History,
}

pub(super) fn http_route(path: &str) -> Option<(String, View)> {
    let path = path.strip_prefix("/api/orchestration/threads/")?;
    let (raw_id, view) = if let Some(id) = path.strip_suffix("/bounded") {
        (id, View::Bounded)
    } else if let Some(id) = path.strip_suffix("/history") {
        (id, View::History)
    } else {
        (path, View::Full)
    };
    if raw_id.contains('/') {
        return None;
    }
    let id = percent_encoding::percent_decode_str(raw_id)
        .decode_utf8()
        .ok()?;
    (!id.is_empty() && id.trim() == id).then(|| (id.into_owned(), view))
}

pub(super) fn http_snapshot(
    dir: &Path,
    id: &str,
    view: View,
    query: &str,
) -> std::result::Result<Value, StatusCode> {
    if matches!(view, View::History) {
        return history_page(dir, id, query);
    }
    let query: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let enabled = |key| query.get(key).is_some_and(|value| value == "1");
    let bounded = matches!(view, View::Bounded);
    let mut snapshot = snapshot_with_options(dir, id, bounded, enabled("deferWork"))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
        .ok_or(StatusCode::NOT_FOUND)?;
    if bounded {
        Encoding {
            compact_turn_items: enabled("compactTurnItems"),
            dedupe_bodies: enabled("dedupeBodies"),
            compact_ids: enabled("compactIds"),
        }
        .snapshot(&mut snapshot);
    }
    snapshot.as_object_mut().unwrap().remove("kind");
    Ok(snapshot)
}

#[derive(Deserialize, Serialize)]
struct Cursor {
    v: u8,
    seq: u64,
    st: String,
    si: String,
    p: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    o: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    inclusive: bool,
}

fn history_page(dir: &Path, id: &str, query: &str) -> std::result::Result<Value, StatusCode> {
    let query: BTreeMap<_, _> = url::form_urlencoded::parse(query.as_bytes()).collect();
    let invalid = StatusCode::BAD_REQUEST;
    let encoded = query
        .get("cursor")
        .filter(|value| value.len() <= 4096)
        .ok_or(invalid)?;
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|_| invalid)?;
    let cursor: Cursor = serde_json::from_slice(&decoded).map_err(|_| invalid)?;
    if cursor.v != 1 || cursor.st.trim().is_empty() || cursor.si.trim().is_empty() {
        return Err(invalid);
    }

    let internal = StatusCode::INTERNAL_SERVER_ERROR;
    let db = shell::open(dir).map_err(|_| internal)?;
    crate::legacy_history::ensure_transcript(dir, &db, id).map_err(|_| internal)?;
    let tx = db.unchecked_transaction().map_err(|_| internal)?;
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads
         WHERE thread_id=?1 AND deleted_at IS NULL)",
            [id],
            |row| row.get(0),
        )
        .map_err(|_| internal)?;
    if !exists {
        return Err(StatusCode::NOT_FOUND);
    }
    let sequence = u64::try_from(sequence(&tx, id).map_err(|_| internal)?).map_err(|_| internal)?;
    if cursor.seq > sequence {
        return Err(invalid);
    }
    let target = query.get("throughEntryId").map(|value| value.as_ref());
    let detached = query.get("detach").is_some_and(|value| value == "1");
    let deferred = detached || query.get("deferWork").is_some_and(|value| value == "1");
    let work = query.get("view").is_some_and(|view| view == "work");
    let conversation = query.get("view").is_some_and(|view| view == "conversation");
    let around = match target {
        Some(target) if detached && !work => {
            detached_page(&tx, id, &cursor, target, sequence, conversation).map_err(|_| internal)?
        }
        _ => None,
    };
    let is_detached = around.is_some();
    let lineage = history::lineage(&tx, id).map_err(|_| internal)?;
    let (entries, items, cursor, window_start) = if let Some(around) = around {
        around
    } else {
        let mut target = target;
        // A jump that stays with the page keeps every work row but the target's group.
        let inline_limit = if target.is_some() && !detached {
            1
        } else {
            150
        };
        let window = if work {
            None
        } else {
            windowed(
                &tx,
                &lineage,
                id,
                &cursor,
                deferred.then_some(inline_limit),
                target,
            )
            .map_err(|_| internal)?
        };
        // A window already ends at the cursor, and is folded if the page folds.
        let folded = window.is_some();
        let (mut entries, end, earlier_turns, window_start) = if let Some(window) = window {
            let end = window.entries.len();
            (window.entries, end, window.earlier_turns, window.more)
        } else {
            let entries = history::visible(&tx, id).map_err(|_| internal)?;
            let end = entries
                .iter()
                .position(|row| row.source == cursor.st && row.id == cursor.si)
                .map(|index| index + usize::from(cursor.inclusive))
                .or_else(|| {
                    if cursor.st == id
                        && let Some(ordinal) = cursor.o.and_then(|value| i64::try_from(value).ok())
                    {
                        return Some(
                            entries
                                .iter()
                                .position(|row| {
                                    row.visibility == "local"
                                        && (row.ordinal, row.id.as_str())
                                            >= (ordinal, cursor.si.as_str())
                                })
                                .unwrap_or(entries.len()),
                        );
                    }
                    entries
                        .iter()
                        .any(|entry| entry.source == cursor.st)
                        .then(|| {
                            if cursor.inclusive {
                                entries
                                    .iter()
                                    .position(|entry| {
                                        entry.source == cursor.st
                                            && u64::try_from(entry.ordinal)
                                                .is_ok_and(|ordinal| ordinal > cursor.p as u64)
                                    })
                                    .unwrap_or(entries.len())
                            } else {
                                cursor.p.min(entries.len())
                            }
                        })
                })
                .ok_or(invalid)?;
            (entries, end, false, false)
        };
        if work {
            entries.truncate(end);
            let start = entries
                .iter()
                .position(|entry| target == Some(entry.id.as_str()) && entry.kind != "fork")
                .ok_or(invalid)?;
            entries = history::work_page(&tx, entries, start).map_err(|_| internal)?;
            target = None;
        } else if deferred && !folded {
            entries =
                fold_history(&tx, entries, end, inline_limit, target).map_err(|_| internal)?;
        } else {
            entries.truncate(end);
        }
        let (items, cursor) = page(
            &tx,
            &entries,
            sequence,
            None,
            target,
            false,
            earlier_turns,
            folded.then_some(&lineage),
        )
        .map_err(|_| internal)?;
        (entries, items, cursor, window_start)
    };
    let mut page_items = if work {
        Vec::new()
    } else {
        let before = entries
            .first()
            .filter(|_| window_start)
            .map(|first| first.bound(false));
        required_interrupts(&tx, &lineage, &entries, &items, before.as_ref())
            .map_err(|_| internal)?
    };
    page_items.extend(items);
    let items: Vec<_> = page_items
        .into_iter()
        .enumerate()
        .filter_map(|(position, mut row)| {
            row["position"] = json!(position);
            (!conversation || conversation_item(&row["item"])).then_some(row)
        })
        .collect();
    let subagents = subagent_records(&tx, id, &items).map_err(|_| internal)?;
    tx.commit().map_err(|_| internal)?;
    let mut response = json!({
        "snapshotSequence": sequence,
        "items": items,
        "nextCursor": cursor,
        "hasMoreHistory": cursor.is_some(),
    });
    if !subagents.is_empty() {
        response["subagents"] = json!(subagents);
    }
    if is_detached {
        response["detached"] = true.into();
    }
    if query.get("compactIds").is_some_and(|value| value == "1") {
        compact::id_table(&mut response, None);
    }
    Ok(response)
}

fn conversation_item(item: &Value) -> bool {
    !matches!(
        item["type"].as_str(),
        Some("command_execution" | "reasoning" | "file_change" | "dynamic_tool")
    )
}

/// A history page's rows, its items, the next cursor, and whether rows precede the first.
type Paged = (Vec<history::Entry>, Vec<Value>, Option<String>, bool);

/// The page around a jump target far before the cursor. It ends some way past the target, so it
/// reads only the rows near it. `None` when the target is near, absent, or not reached.
fn detached_page(
    db: &Connection,
    id: &str,
    cursor: &Cursor,
    target: &str,
    sequence: u64,
    conversation: bool,
) -> Result<Option<Paged>> {
    let lineage = history::lineage(db, id)?;
    for boundary in detached_boundaries(db, id, cursor, target)? {
        let before = history::Bound {
            ordinal: boundary,
            ..lineage.newest()
        };
        let window = grown_window(db, &lineage, &before, Some(150), Some(target), false)?;
        let (items, next) = page(
            db,
            &window.entries,
            sequence,
            None,
            None,
            true,
            window.earlier_turns,
            Some(&lineage),
        )?;
        if items.iter().any(|row| {
            (!conversation || conversation_item(&row["item"]))
                && (row["item"]["id"] == target || row["item"]["messageId"] == target)
        }) {
            return Ok(Some((window.entries, items, next, window.more)));
        }
    }
    Ok(None)
}

fn detached_boundaries(
    db: &Connection,
    id: &str,
    cursor: &Cursor,
    target: &str,
) -> Result<Vec<i64>> {
    if cursor.st != id
        || db.query_row(
            "SELECT json_extract(payload_json,'$.forkedFrom.type') IS 'run'
         FROM orchestration_v2_projection_threads WHERE thread_id=?1",
            [id],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Ok(Vec::new());
    }
    let from = db
        .query_row(
            "SELECT ordinal FROM orchestration_v2_projection_turn_items
         WHERE thread_id=?1 AND turn_item_id=?2",
            rusqlite::params![id, cursor.si],
            |row| row.get::<_, i64>(0),
        )
        .optional()?
        .or_else(|| cursor.o.and_then(|value| i64::try_from(value).ok()));
    let by_message = db
        .query_row(
            "SELECT ordinal FROM orchestration_v2_projection_turn_items
             WHERE thread_id=?1 AND json_extract(payload_json,'$.messageId')=?2
               AND type IN ('user_message','assistant_message') AND json_valid(payload_json)
             ORDER BY ordinal LIMIT 1",
            rusqlite::params![id, target],
            |row| row.get::<_, i64>(0),
        )
        .optional()?;
    let target = match by_message {
        Some(ordinal) => Some(ordinal),
        None => db
            .query_row(
                "SELECT ordinal FROM orchestration_v2_projection_turn_items
                 WHERE thread_id=?1 AND turn_item_id=?2",
                rusqlite::params![id, target],
                |row| row.get::<_, i64>(0),
            )
            .optional()?,
    };
    let (Some(from), Some(target)) = (from, target) else {
        return Ok(Vec::new());
    };
    // Node measures the distance in persisted rows, including rows hidden from the response.
    let mut query = db.prepare_cached(
        "SELECT ordinal, type='user_message' AND CASE WHEN json_valid(payload_json) THEN
             json_extract(payload_json,'$.createdBy') IS 'user'
             AND coalesce(json_extract(payload_json,'$.inputIntent') IN ('turn_start','queued_turn'), 0)
             ELSE 0 END
         FROM orchestration_v2_projection_turn_items
         WHERE thread_id=?1 AND ordinal>?2 AND ordinal<?3 ORDER BY ordinal LIMIT 1001",
    )?;
    let between = query
        .query_map(rusqlite::params![id, target, from], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if between.len() <= 1000 {
        return Ok(Vec::new());
    }
    let lead = between[350].0;
    let near = between[30].0;
    let turns: Vec<_> = between[..=350]
        .iter()
        .enumerate()
        .filter(|(_, (_, user_turn))| *user_turn)
        .take(17)
        .collect();
    let primary = turns
        .last()
        .filter(|(index, _)| turns.len() == 17 || index * 2 >= 350)
        .map_or(lead, |(_, (ordinal, _))| *ordinal);
    let mut boundaries = vec![primary];
    if near != primary {
        boundaries.push(near);
    }
    Ok(boundaries)
}

fn fold_history(
    db: &Connection,
    mut entries: Vec<history::Entry>,
    end: usize,
    inline_limit: usize,
    target: Option<&str>,
) -> Result<Vec<history::Entry>> {
    let mut omitted = BTreeSet::new();
    for group in history::foldable_groups(db, &entries, inline_limit)? {
        let first = group[0];
        let Some(&last) = group.last() else { continue };
        let anchor = &entries[last];
        let position = usize::try_from(anchor.ordinal)?;
        let cursor = Cursor {
            v: 1,
            seq: 0,
            st: anchor.source.clone(),
            si: anchor.id.clone(),
            p: position,
            o: None,
            inclusive: true,
        };
        let deferred = json!({
            "cursor":URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor)?),
            "itemCount":group.len(),"lastOrdinal":position,
        });
        for index in group.into_iter().skip(1) {
            if target != Some(entries[index].id.as_str()) {
                omitted.insert(index);
            }
        }
        entries[first].deferred = Some(deferred);
    }
    entries.truncate(end);
    Ok(entries
        .into_iter()
        .enumerate()
        .filter_map(|(index, entry)| (!omitted.contains(&index)).then_some(entry))
        .collect())
}

/// Rows read straight from the database around a history cursor, instead of the whole index.
struct Window {
    entries: Vec<history::Entry>,
    /// Whether rows before the window start a turn, which a window without one cannot show.
    earlier_turns: bool,
    /// Whether more rows exist before `entries[0]`.
    more: bool,
}

// Every page is capped at 500 rows, so one more row tells whether anything precedes it.
const WINDOW: usize = 501;
// A bounded open reads at most 502 rows, so it needs one more than that.
const OPEN_WINDOW: usize = 503;

/// Reads a history page's rows around its cursor. A cursor that names no visible row goes through
/// the whole index. `inline_limit` is set when the page folds work, and `target` when it must reach
/// back to an entry.
fn windowed(
    db: &Connection,
    lineage: &history::Lineage,
    id: &str,
    cursor: &Cursor,
    inline_limit: Option<usize>,
    target: Option<&str>,
) -> Result<Option<Window>> {
    let bound = if let Some(found) =
        history::find(db, lineage, &cursor.st, &cursor.si, cursor.inclusive)?
    {
        found
    } else if cursor.st == id
        && let Some(ordinal) = cursor.o.and_then(|value| i64::try_from(value).ok())
    {
        history::Bound {
            ordinal,
            id: &cursor.si,
            ..lineage.newest()
        }
    } else {
        return Ok(None);
    };
    if inline_limit.is_some() || target.is_some() {
        grown_window(db, lineage, &bound, inline_limit, target, target.is_some()).map(Some)
    } else {
        tail_window(db, lineage, &bound, WINDOW).map(Some)
    }
}

/// `tail_window` for a page that folds finished work or jumps to `target`. Folded runs are read
/// whole so their groups come out as in the whole index, and rows are read further back until no
/// page can reach the start, or with `reach` until the page can reach `target`.
fn grown_window(
    db: &Connection,
    lineage: &history::Lineage,
    bound: &history::Bound<'_>,
    inline_limit: Option<usize>,
    target: Option<&str>,
    reach: bool,
) -> Result<Window> {
    let mut rows = OPEN_WINDOW;
    loop {
        let mut entries = history::tail(db, lineage, bound, rows)?;
        let more = entries.len() == rows;
        let start = entries.first().filter(|_| more).map(|first| {
            let (segment, ordinal, id) = first.key();
            (segment, ordinal, id.to_owned())
        });
        if inline_limit.is_some()
            && let Some((low, high)) = run_extent(db, &entries)?
        {
            entries = history::between(db, lineage, low, high)?;
        }
        let at = (bound.segment, bound.ordinal, bound.id);
        let end = entries
            .partition_point(|entry| entry.key() < at || (bound.inclusive && entry.key() == at));
        match inline_limit {
            Some(limit) => entries = fold_history(db, entries, end, limit, target)?,
            None => entries.truncate(end),
        }
        if let Some((segment, ordinal, first)) = &start {
            entries.retain(|entry| entry.key() >= (*segment, *ordinal, first.as_str()));
        }
        // A page holds at most 500 rows and 20 turns, and the open path reads at most 502. A page
        // with a target instead ends at the turn holding it, and its cursor needs a row before that.
        let enough = match target.filter(|_| reach) {
            Some(target) => entries
                .iter()
                .position(|entry| entry.message_id.as_deref().unwrap_or(&entry.id) == target)
                .is_some_and(|at| {
                    entries
                        .iter()
                        .take(at + 1)
                        .skip(1)
                        .any(|row| row.starts_turn)
                }),
            None => {
                entries.len() >= OPEN_WINDOW
                    || entries.iter().filter(|entry| entry.starts_turn).count() > 20
            }
        };
        if !more || enough {
            let earlier_turns = earlier_turns(db, lineage, &entries, more)?;
            return Ok(Window {
                entries,
                earlier_turns,
                more,
            });
        }
        rows *= 2;
    }
}

/// The range that holds `entries` and every row of their runs with work rows, as
/// `(segment, ordinal)` ends. Only the first and last threads of a window can hold part of a run.
fn run_extent(
    db: &Connection,
    entries: &[history::Entry],
) -> Result<Option<((usize, i64), (usize, i64))>> {
    let (Some(first), Some(last)) = (entries.first(), entries.last()) else {
        return Ok(None);
    };
    let (mut low, mut high) = ((first.key().0, first.key().1), (last.key().0, last.key().1));
    let head = entries.partition_point(|entry| entry.key().0 == low.0);
    if let Some((from, _)) = history::work_run_extent(db, &entries[..head])? {
        low.1 = low.1.min(from);
    }
    let tail = entries.partition_point(|entry| entry.key().0 < high.0);
    if let Some((_, to)) = history::work_run_extent(db, &entries[tail..])? {
        high.1 = high.1.max(to);
    }
    Ok(Some((low, high)))
}

/// Whether rows before a window start a turn, when the window itself starts none.
fn earlier_turns(
    db: &Connection,
    lineage: &history::Lineage,
    entries: &[history::Entry],
    more: bool,
) -> Result<bool> {
    let Some(first) = entries.first().filter(|_| more) else {
        return Ok(false);
    };
    Ok(!entries.iter().any(|entry| entry.starts_turn)
        && history::has_turn_before(db, lineage, &first.bound(false))?)
}

/// The last `rows` rows before `bound`, and whether anything precedes them.
fn tail_window(
    db: &Connection,
    lineage: &history::Lineage,
    bound: &history::Bound<'_>,
    rows: usize,
) -> Result<Window> {
    let entries = history::tail(db, lineage, bound, rows)?;
    let more = entries.len() == rows;
    let earlier_turns = earlier_turns(db, lineage, &entries, more)?;
    Ok(Window {
        entries,
        earlier_turns,
        more,
    })
}

fn required_interrupts(
    db: &Connection,
    lineage: &history::Lineage,
    entries: &[history::Entry],
    items: &[Value],
    earlier: Option<&history::Bound<'_>>,
) -> Result<Vec<Value>> {
    let mut pending: BTreeSet<_> = items
        .iter()
        .filter(|row| row["item"]["type"] == "run_interrupt_result")
        .filter_map(|row| {
            Some((
                row["sourceThreadId"].as_str()?,
                row["item"]["runId"].as_str()?,
            ))
        })
        .collect();
    for row in items
        .iter()
        .filter(|row| row["item"]["type"] == "run_interrupt_request")
    {
        if let (Some(source), Some(run)) = (
            row["sourceThreadId"].as_str(),
            row["item"]["runId"].as_str(),
        ) {
            pending.remove(&(source, run));
        }
    }
    let mut before = Vec::new();
    if let Some(bound) = earlier {
        let sources: BTreeSet<_> = pending.iter().map(|(source, _)| *source).collect();
        for source in sources {
            let runs: Vec<_> = pending
                .iter()
                .filter(|(thread, _)| *thread == source)
                .map(|(_, run)| *run)
                .collect();
            before.extend(history::interrupt_requests(
                db, lineage, source, &runs, bound,
            )?);
        }
        before.sort_by(|a, b| a.key().cmp(&b.key()));
    }
    before
        .iter()
        .chain(entries)
        .filter(|entry| {
            entry.kind == "run_interrupt_request"
                && entry
                    .run_id
                    .as_deref()
                    .is_some_and(|run| pending.contains(&(entry.source.as_str(), run)))
        })
        .map(|entry| {
            Ok(
                json!({"position":0,"visibility":entry.visibility,"sourceThreadId":entry.source,
            "sourceItemId":entry.id,"item":wire::item(entry.item(db)?)}),
            )
        })
        .collect()
}

fn page(
    db: &Connection,
    entries: &[history::Entry],
    sequence: u64,
    snapshot_budget: Option<usize>,
    target: Option<&str>,
    detached: bool,
    earlier_turns: bool,
    // Set when `entries` is not the whole index, to number an inherited cursor row.
    lineage: Option<&history::Lineage>,
) -> Result<(Vec<Value>, Option<String>)> {
    let turn_aware = earlier_turns || entries.iter().any(|entry| entry.starts_turn);
    let target_index = target.and_then(|target| {
        entries
            .iter()
            .position(|entry| entry.message_id.as_deref().unwrap_or(&entry.id) == target)
    });
    let jump = target_index.is_some();
    let max_turns = if let Some(index) = target_index {
        entries[index..]
            .iter()
            .filter(|entry| entry.starts_turn)
            .count()
            + usize::from(!entries[index].starts_turn)
    } else if snapshot_budget.is_some() {
        10
    } else {
        20
    };
    let limit = if jump {
        4_000
    } else if detached || turn_aware {
        500
    } else {
        PAGE_ITEMS
    };
    let budget = snapshot_budget.unwrap_or(if jump { 8 * PAGE_BYTES } else { PAGE_BYTES });
    let (mut size, mut turns, mut raw_turns) = (0, 0, 0);
    let mut rows = Vec::new();
    for entry in entries.iter().rev().take(limit) {
        if (turn_aware && turns == max_turns) || (!jump && turn_aware && raw_turns == 150) {
            break;
        }
        let item = wire::item(entry.item(db)?);
        let mut row = json!({"position":0,"visibility":entry.visibility,"sourceThreadId":entry.source,
            "sourceItemId":entry.id,"item":item});
        if snapshot_budget.is_some() && entry.visibility == "local" {
            size += row["item"].to_string().len();
        }
        size += row.to_string().len();
        if size > budget && !rows.is_empty() {
            break;
        }
        turns += usize::from(entry.starts_turn);
        raw_turns += usize::from(entry.raw_turn);
        row["position"] = json!(entries.len() - rows.len() - 1);
        rows.push(row);
    }
    if !jump && !detached && turns == 0 {
        rows.truncate(PAGE_ITEMS);
    }
    let start = entries.len() - rows.len();
    let cursor = if start > 0 {
        let anchor = &entries[start];
        let position = match lineage {
            Some(lineage) if anchor.visibility != "local" => {
                history::position(db, lineage, anchor)?
            }
            _ => start,
        };
        let cursor = Cursor {
            v: 1,
            seq: sequence,
            st: anchor.source.clone(),
            si: anchor.id.clone(),
            p: if anchor.visibility == "local" {
                usize::try_from(anchor.ordinal).unwrap_or(position)
            } else {
                position
            },
            o: (anchor.visibility == "local")
                .then(|| u64::try_from(anchor.ordinal).ok())
                .flatten(),
            inclusive: false,
        };
        Some(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&cursor)?))
    } else {
        None
    };
    rows.reverse();
    for (position, row) in rows.iter_mut().enumerate() {
        row["position"] = json!(position);
    }
    Ok((rows, cursor))
}

/// `orchestration.getTurnItem`.
pub(super) fn turn_item(dir: &Path, thread: &str, item: &str) -> Result<Value> {
    let item = stored_item(dir, thread, item)?.map(wire::detail);
    Ok(json!({"item":item}))
}

/// The item with its whole output, before the wire bounds it.
pub(super) fn stored_item(dir: &Path, thread: &str, item: &str) -> Result<Option<Value>> {
    let db = shell::open(dir)?;
    crate::legacy_history::ensure_transcript(dir, &db, thread)?;
    let tx = db.unchecked_transaction()?;
    tx.query_row("SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
        [thread], |_| Ok(()))?;
    let raw: Option<String> = tx
        .query_row(
            &format!(
                "SELECT {ITEM_PAYLOAD} FROM orchestration_v2_projection_turn_items i
          WHERE i.thread_id=?1 AND i.turn_item_id=?2"
            ),
            [thread, item],
            |row| row.get(0),
        )
        .optional()?;
    let mut item: Option<Value> = raw.map(|raw| serde_json::from_str(&raw)).transpose()?;
    if let Some(item) = &mut item {
        restore_command_notice(&tx, thread, item)?;
    }
    tx.commit()?;
    Ok(item)
}

fn restore_command_notice(db: &Connection, thread: &str, item: &mut Value) -> Result<()> {
    static SUMMARY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"^Command "(.+)(?:\u{2026}|\u{e2}\u{20ac}\u{a6})" (?:finished|failed|was stopped|updated)(?: \(exit -?[0-9]+\))?$"#,
        )
        .unwrap()
    });
    const SPACE: &str = "\t\n\u{000b}\u{000c}\r \u{00a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";
    if item["type"] != "notification"
        || item["source"]["kind"] != "command"
        || item["detail"]
            .as_str()
            .is_some_and(|detail| !detail.trim_matches(|ch| SPACE.contains(ch)).is_empty())
    {
        return Ok(());
    }
    let Some(prefix) = item["summary"]
        .as_str()
        .and_then(|summary| SUMMARY.captures(summary))
    else {
        return Ok(());
    };
    let (Some(run), Some(ordinal)) = (item["runId"].as_str(), item["ordinal"].as_i64()) else {
        return Ok(());
    };
    let mut query = db.prepare_cached(
        "SELECT DISTINCT trim(json_extract(payload_json,'$.input'),?5)
         FROM orchestration_v2_projection_turn_items
         WHERE thread_id=?1 AND run_id=?2 AND ordinal<?3 AND type='command_execution'
           AND provider_thread_id IS ?4 AND json_valid(payload_json)
           AND substr(ltrim(json_extract(payload_json,'$.input'),?5),1,length(?6))=?6
         LIMIT 2",
    )?;
    let mut rows = query.query(rusqlite::params![
        thread,
        run,
        ordinal,
        item["providerThreadId"].as_str(),
        SPACE,
        &prefix[1],
    ])?;
    if let Some(row) = rows.next()? {
        let command: String = row.get(0)?;
        if rows.next()?.is_none() {
            item["detail"] = command.into();
        }
    }
    Ok(())
}

pub(super) fn snapshot(dir: &Path, id: &str, bounded: bool) -> Result<Option<Value>> {
    snapshot_with_options(dir, id, bounded, false)
}

fn snapshot_with_options(
    dir: &Path,
    id: &str,
    bounded: bool,
    deferred: bool,
) -> Result<Option<Value>> {
    shell::with_cached_reader(dir, |db| {
        crate::legacy_history::ensure_transcript(dir, db, id)?;
        let tx = db.unchecked_transaction()?;
        let result = read(&tx, id, bounded, deferred)?;
        tx.commit()?;
        Ok(result)
    })
}

type Cached = (i64, Option<Arc<Value>>);

#[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Selection {
    pub id: String,
    pub bounded: bool,
    pub deferred: bool,
}

pub(super) struct Update {
    pub snapshot: Arc<Value>,
    pub replay: Option<Vec<Value>>,
}

#[derive(Default)]
pub(super) struct Feed {
    db: Option<Connection>,
    snapshots: BTreeMap<Selection, Cached>,
}

impl Feed {
    pub(super) fn read<K: Clone + Ord>(
        &mut self,
        dir: &Path,
        active: &BTreeSet<Selection>,
        requested: &BTreeMap<K, (Selection, Option<u64>)>,
    ) -> Result<BTreeMap<K, Result<Option<Update>>>> {
        self.snapshots.retain(|id, _| active.contains(id));
        if requested.is_empty() {
            return Ok(BTreeMap::new());
        }
        if self.db.is_none() {
            self.db = Some(shell::open(dir)?);
        }
        let db = self.db.as_ref().unwrap();
        let mut result = BTreeMap::new();
        for (request_id, (selection, _)) in requested {
            if !self.snapshots.contains_key(selection)
                && let Err(error) = crate::legacy_history::ensure_transcript(dir, db, &selection.id)
            {
                result.insert(request_id.clone(), Err(error));
            }
        }
        let tx = db.unchecked_transaction()?;
        let version = tx.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        for (request_id, (selection, after)) in requested {
            if result.contains_key(request_id) {
                continue;
            }
            let entry = self
                .snapshots
                .entry(selection.clone())
                .or_insert((-1, None));
            if entry.0 != version {
                // A bad projection for one thread should not end other thread subscriptions.
                let next = match read(&tx, &selection.id, selection.bounded, selection.deferred) {
                    Ok(Some(snapshot)) => Some(snapshot),
                    Ok(None) => deleted_head(&tx, &selection.id).ok().flatten(),
                    Err(_) => None,
                };
                if entry.1.as_deref() != next.as_ref() {
                    entry.1 = next.map(Arc::new);
                }
                entry.0 = version;
            }
            let update = (|| {
                let Some(snapshot) = &entry.1 else {
                    return Ok(None);
                };
                let Some(through) = snapshot["snapshotSequence"].as_u64() else {
                    return Ok(None);
                };
                let deleted = snapshot.get("kind").is_none();
                let replay = after
                    .filter(|&after| after < through)
                    .map(|after| replay::read(&tx, &selection.id, after, through, deleted))
                    .transpose()?
                    .flatten();
                if deleted && replay.is_none() && *after != Some(through) {
                    return Ok(None);
                }
                Ok(Some(Update {
                    snapshot: snapshot.clone(),
                    replay,
                }))
            })();
            result.insert(request_id.clone(), update);
        }
        tx.commit()?;
        Ok(result)
    }
}

// A deleted thread can resume its event stream but has no snapshot to send.
fn deleted_head(db: &Connection, id: &str) -> Result<Option<Value>> {
    let deleted: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM orchestration_v2_projection_threads
         WHERE thread_id=?1 AND deleted_at IS NOT NULL)",
        [id],
        |row| row.get(0),
    )?;
    if !deleted {
        return Ok(None);
    }
    Ok(Some(json!({"snapshotSequence":sequence(db, id)?})))
}

fn read(db: &Connection, id: &str, bounded: bool, deferred: bool) -> Result<Option<Value>> {
    let raw = db.query_row(
        "SELECT json_set(payload_json, '$.id', thread_id, '$.projectId', project_id,
                  '$.title', title, '$.providerInstanceId', coalesce(provider_instance_id, default_provider),
                  '$.runtimeMode', runtime_mode, '$.interactionMode', interaction_mode,
                  '$.activeProviderThreadId', active_provider_thread_id, '$.createdAt', created_at,
                  '$.updatedAt', updated_at, '$.archivedAt', archived_at, '$.deletedAt', deleted_at)
         FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
        [id], |row| row.get::<_, String>(0),
    ).optional()?;
    let Some(raw) = raw else { return Ok(None) };
    let mut thread: Value = serde_json::from_str(&raw)?;
    for field in ["branch", "worktreePath", "forkedFrom"] {
        if thread.get(field).is_none() {
            thread[field] = Value::Null;
        }
    }
    if thread["modelSelection"].is_object() && thread["modelSelection"].get("instanceId").is_none()
    {
        thread["modelSelection"]["instanceId"] = thread["providerInstanceId"].clone();
    }

    let sequence = sequence(db, id)?;
    let lineage = history::lineage(db, id)?;
    // A bounded open shows the newest rows, and the cohort reads at most 502 of them.
    let latest = if bounded {
        let newest = lineage.newest();
        // Work folds only in a thread with a user turn.
        Some(
            if deferred && history::has_turn_before(db, &lineage, &newest)? {
                grown_window(db, &lineage, &newest, Some(150), None, false)?
            } else {
                tail_window(db, &lineage, &newest, OPEN_WINDOW)?
            },
        )
    } else {
        None
    };
    let (entries, earlier_turns) = match latest {
        Some(window) => (window.entries, window.earlier_turns),
        None => (history::visible(db, id)?, false),
    };
    let cohort = bounded
        .then(|| cohort::Cohort::load(db, id, &entries))
        .transpose()?;
    let runs_sql = "SELECT json_set(payload_json, '$.id', run_id, '$.threadId', thread_id, '$.ordinal', ordinal,
          '$.status', status, '$.providerThreadId', provider_thread_id, '$.requestedAt', requested_at,
          '$.providerInstanceId', coalesce(provider_instance_id, json_extract(payload_json,'$.modelSelection.instanceId')),
          '$.completedAt', completed_at, '$.startedAt', json_extract(payload_json,'$.startedAt'),
          '$.rootNodeId', json_extract(payload_json,'$.rootNodeId'), '$.activeAttemptId', json_extract(payload_json,'$.activeAttemptId'),
          '$.checkpointId', json_extract(payload_json,'$.checkpointId'), '$.contextHandoffId', json_extract(payload_json,'$.contextHandoffId'))
         FROM orchestration_v2_projection_runs WHERE thread_id=?1";
    let runs = if let Some(cohort) = &cohort {
        records(
            db,
            cohort.run_params(id),
            &format!("{runs_sql} {} ORDER BY ordinal", cohort.run_filter()),
        )?
    } else {
        records(db, [id], &format!("{runs_sql} ORDER BY ordinal"))?
    };
    let mut projection = json!({
        "updatedAt":thread["updatedAt"],"thread":thread,"runs":runs,"messages":[],
        "turnItems":[],"visibleTurnItems":[],
        "subagents":[],"checkpointScopes":[],"checkpoints":[],"contextHandoffs":[],"contextTransfers":[],
    });
    for (field, table, order) in [
        ("attempts", "run_attempts", "run_id, attempt_ordinal"),
        ("nodes", "nodes", "rowid"),
        (
            "providerSessions",
            "provider_sessions",
            "updated_at, provider_session_id",
        ),
        (
            "providerThreads",
            "provider_threads",
            "updated_at, provider_thread_id",
        ),
        (
            "providerTurns",
            "provider_turns",
            "provider_thread_id, ordinal",
        ),
        (
            "runtimeRequests",
            "runtime_requests",
            "created_at, runtime_request_id",
        ),
        ("plans", "plans", "rowid"),
        (
            "contextHandoffs",
            "context_handoffs",
            "updated_at, context_handoff_id",
        ),
        (
            "checkpointScopes",
            "checkpoint_scopes",
            "created_at, scope_id",
        ),
        ("checkpoints", "checkpoints", "captured_at, checkpoint_id"),
    ] {
        let mut rows = if let Some(cohort) = &cohort {
            cohort.controls(db, id, table)?
        } else {
            records(
                db,
                [id],
                &format!(
                    "SELECT payload_json FROM orchestration_v2_projection_{table} WHERE thread_id=?1 ORDER BY {order}"
                ),
            )?
        };
        match field {
            "checkpoints" => rows.iter_mut().for_each(wire::cap_checkpoint),
            "contextHandoffs" => rows.iter_mut().for_each(wire::cap_handoff),
            "providerSessions" => rows.iter_mut().for_each(wire::provider_session_defaults),
            "providerThreads" => rows.iter_mut().for_each(wire::provider_thread_defaults),
            _ => {}
        }
        projection[field] = rows.into();
    }
    projection["contextTransfers"] = if let Some(cohort) = &cohort {
        cohort.controls(db, id, "context_transfers")?
    } else {
        records(db, [id], "SELECT payload_json FROM orchestration_v2_projection_context_transfers
             WHERE target_thread_id=?1 OR source_thread_id=?1 ORDER BY updated_at,context_transfer_id")?
    }.into();
    let (items, visible_items, messages, cursor) = if let Some(cohort) = &cohort {
        let retained = wire_items(cohort.dependencies(db, id)?);
        projection["subagents"] = cohort.controls(db, id, "subagents")?.into();
        let bytes = bounded_control_bytes(&projection);
        let reserved = retained.iter().map(|item| item.to_string().len()).sum();
        let budget = snapshot_window_budget(bytes, reserved);
        let (window, cursor) = page(
            db,
            &entries,
            u64::try_from(sequence)?,
            Some(budget),
            None,
            false,
            earlier_turns,
            Some(&lineage),
        )?;
        let mut items: Vec<_> = window
            .iter()
            .filter(|row| row["visibility"] == "local")
            .map(|row| row["item"].clone())
            .collect();
        let present: BTreeSet<_> = items
            .iter()
            .filter_map(|item| item["id"].as_str().map(str::to_owned))
            .collect();
        items.extend(
            retained
                .into_iter()
                .filter(|item| item["id"].as_str().is_none_or(|id| !present.contains(id))),
        );
        let messages = window_messages(db, id, &items, &runs, &cohort.message_ordinals()?)?;
        (items, window, messages, cursor)
    } else {
        let items = wire_items(records(
            db,
            [id],
            &format!(
                "SELECT {ITEM_PAYLOAD} FROM orchestration_v2_projection_turn_items i
                     WHERE i.thread_id=?1 ORDER BY i.ordinal,i.turn_item_id"
            ),
        )?);
        let local: BTreeMap<_, _> = items
            .iter()
            .filter_map(|item| Some((item["id"].as_str()?, item)))
            .collect();
        let mut visible = Vec::new();
        for (position, entry) in entries.iter().enumerate() {
            let item = if let Some(item) = local
                .get(entry.id.as_str())
                .filter(|_| entry.visibility == "local")
            {
                (*item).clone()
            } else {
                wire::item(entry.item(db)?)
            };
            visible.push(json!({"position":position,"visibility":entry.visibility,"sourceThreadId":entry.source,
                "sourceItemId":entry.id,"item":item}));
        }
        let messages = records(
            db,
            [id],
            &format!("{MESSAGES} ORDER BY created_at,message_id"),
        )?;
        (items, visible, messages, None)
    };
    if !bounded {
        projection["subagents"] = records(
            db,
            [id],
            "SELECT payload_json FROM orchestration_v2_projection_subagents
            WHERE thread_id=?1 ORDER BY coalesce(started_at,''),subagent_id",
        )?
        .into();
    }
    projection["messages"] = messages.into();
    projection["turnItems"] = items.into();
    projection["visibleTurnItems"] = visible_items.into();
    if bounded {
        retain_history_controls(&mut projection);
    }
    let mut snapshot =
        json!({"kind":"snapshot","snapshotSequence":sequence,"projection":projection});
    if bounded {
        let latest: Option<i64> = db.query_row(
            "SELECT ordinal FROM orchestration_v2_projection_turn_items WHERE thread_id=?1 ORDER BY ordinal DESC LIMIT 1",
            [id], |row| row.get(0),
        ).optional()?;
        snapshot["latestLocalTurnOrdinal"] = json!(latest);
        snapshot["hasMoreHistory"] = cursor.is_some().into();
        snapshot["historyCursor"] = json!(cursor);
    }
    Ok(Some(snapshot))
}

fn latest_todo_list(projection: &Value) -> Option<&str> {
    let fields = projection.as_object().unwrap();
    let runs: BTreeMap<_, _> = fields["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|run| Some((run["id"].as_str()?, run["ordinal"].as_u64()?)))
        .collect();
    fields["plans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|plan| plan["kind"] == "todo_list" && plan["status"] != "superseded")
        .filter_map(|plan| Some((runs.get(plan["runId"].as_str()?)?, plan["id"].as_str()?)))
        .max_by_key(|(ordinal, _)| **ordinal)
        .map(|(_, id)| id)
}

fn snapshot_window_budget(control: usize, dependencies: usize) -> usize {
    (PAGE_BYTES / 2).saturating_sub(dependencies).max(
        PAGE_BYTES
            .saturating_sub(dependencies)
            .saturating_sub(control)
            .saturating_sub(1024),
    )
}

fn bounded_control_bytes(projection: &Value) -> usize {
    let control = projection
        .as_object()
        .unwrap()
        .iter()
        .filter(|(field, _)| !matches!(field.as_str(), "plans" | "contextHandoffs"))
        .map(|(field, value)| (field.as_str(), value))
        .collect::<BTreeMap<_, _>>();
    let bytes = serde_json::to_vec(&control).unwrap().len();
    let latest_todo = latest_todo_list(projection);
    let plans: Vec<_> = projection["plans"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|plan| {
            plan["status"] == "active"
                || (latest_todo.is_some() && plan["id"].as_str() == latest_todo)
        })
        .collect();
    let handoffs: Vec<_> = projection["contextHandoffs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|handoff| matches!(handoff["status"].as_str(), Some("pending" | "ready")))
        .collect();
    bytes
        + ",\"plans\":".len()
        + serde_json::to_vec(&plans).unwrap().len()
        + ",\"contextHandoffs\":".len()
        + serde_json::to_vec(&handoffs).unwrap().len()
}

fn retain_history_controls(projection: &mut Value) {
    let latest_todo = latest_todo_list(projection).map(str::to_owned);
    let fields = projection.as_object_mut().unwrap();
    let plan_ids: BTreeSet<_> = fields["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| matches!(item["type"].as_str(), Some("proposed_plan" | "todo_list")))
        .filter_map(|item| item["planId"].as_str().map(str::to_owned))
        .collect();
    let handoff_ids: BTreeSet<_> = fields["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "handoff")
        .filter_map(|item| item["contextHandoffId"].as_str().map(str::to_owned))
        .collect();
    fields
        .get_mut("plans")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .retain_mut(|plan| {
            if plan["status"] == "active"
                || (latest_todo.is_some() && plan["id"].as_str() == latest_todo.as_deref())
            {
                return true;
            }
            if !plan["id"].as_str().is_some_and(|id| plan_ids.contains(id)) {
                return false;
            }
            if plan["kind"] == "proposed_plan" {
                plan["markdown"] = "".into();
            } else if let Some(fields) = plan.as_object_mut() {
                fields.remove("explanation");
            }
            plan["detailInTurnItem"] = true.into();
            true
        });
    fields
        .get_mut("contextHandoffs")
        .unwrap()
        .as_array_mut()
        .unwrap()
        .retain_mut(|handoff| {
            if matches!(handoff["status"].as_str(), Some("pending" | "ready")) {
                return true;
            }
            if !handoff["id"]
                .as_str()
                .is_some_and(|id| handoff_ids.contains(id))
            {
                return false;
            }
            handoff["summaryText"] = "".into();
            handoff["detailInTurnItem"] = true.into();
            true
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_a_legacy_command_notice_only_from_a_unique_same_run_match() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_turn_items
                (thread_id,run_id,ordinal,type,provider_thread_id,payload_json);
             INSERT INTO orchestration_v2_projection_turn_items VALUES
                ('t','r',1,'command_execution',NULL,json_object('input','  app first  ')),
                ('t','other-run',2,'command_execution',NULL,json_object('input','app unrelated'));",
        )
        .unwrap();
        let notice = json!({"type":"notification","source":{"kind":"command"},"runId":"r","ordinal":3,
            "summary":"Command \"app\u{2026}\" finished"});
        let mut restored = notice.clone();
        restore_command_notice(&db, "t", &mut restored).unwrap();
        assert_eq!(restored["detail"], "app first");
        db.execute_batch(
            "INSERT INTO orchestration_v2_projection_turn_items VALUES
                ('t','r',2,'command_execution',NULL,json_object('input','app second'));",
        )
        .unwrap();
        let mut ambiguous = notice;
        restore_command_notice(&db, "t", &mut ambiguous).unwrap();
        assert!(ambiguous.get("detail").is_none());
    }

    #[test]
    fn reserves_bytes_for_controls_without_starving_the_history_window() {
        assert_eq!(snapshot_window_budget(100_000, 200), PAGE_BYTES - 101_224);
        assert_eq!(snapshot_window_budget(800_000, 200), PAGE_BYTES / 2 - 200);
        assert_eq!(snapshot_window_budget(800_000, PAGE_BYTES), 0);
    }

    #[test]
    fn charges_exact_json_bytes_for_retained_controls() {
        let projection = json!({
            "runs":[], "plans":[{"id":"old","status":"completed"},{"id":"active","status":"active"}],
            "contextHandoffs":[{"id":"old","status":"used"},{"id":"ready","status":"ready"}],
        });
        let retained = json!({
            "runs":[], "plans":[{"id":"active","status":"active"}],
            "contextHandoffs":[{"id":"ready","status":"ready"}],
        });
        assert_eq!(
            bounded_control_bytes(&projection),
            retained.to_string().len()
        );
    }

    #[test]
    fn bounded_messages_keep_latest_and_active_run_messages_outside_the_timeline() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_messages
                (thread_id, message_id, run_id, created_at, payload_json);
             INSERT INTO orchestration_v2_projection_messages VALUES
                ('thread','latest-answer','latest',2,'{\"id\":\"latest-answer\"}'),
                ('thread','active-answer','active',1,'{\"id\":\"active-answer\"}'),
                ('thread','latest-extra','latest',3,'{\"id\":\"latest-extra\"}'),
                ('thread','queued-answer','queued',4,'{\"id\":\"queued-answer\"}'),
                ('thread','old-answer','old',3,'{\"id\":\"old-answer\"}'),
                ('other','foreign-answer','latest',4,'{\"id\":\"foreign-answer\"}');",
        )
        .unwrap();
        let runs = [
            json!({"id":"old","status":"completed"}),
            json!({"id":"queued","status":"queued"}),
            json!({"id":"active","status":"running"}),
            json!({"id":"latest","status":"completed"}),
        ];
        assert_eq!(
            window_messages(
                &db,
                "thread",
                &[],
                &runs,
                &BTreeMap::from([("latest-answer".into(), 1), ("old-answer".into(), 2)])
            )
            .unwrap(),
            [
                json!({"id":"latest-answer"}),
                json!({"id":"active-answer"}),
                json!({"id":"latest-extra"}),
                json!({"id":"queued-answer"}),
            ],
        );
    }

    #[test]
    fn bounded_controls_include_active_and_visible_plan_and_handoff_records() {
        let mut projection = json!({
            "runs":[{"id":"run","ordinal":3}],
            "turnItems":[{"type":"proposed_plan","planId":"visible"},{"type":"handoff","contextHandoffId":"handoff"}],
            "plans":[
                {"id":"old","status":"completed"},
                {"id":"todo","runId":"run","kind":"todo_list","status":"completed"},
                {"id":"visible","kind":"proposed_plan","status":"completed","markdown":"body"},
                {"id":"active","kind":"proposed_plan","status":"active","markdown":"active body"},
            ],
            "contextHandoffs":[
                {"id":"old-handoff","status":"used"},
                {"id":"handoff","status":"used","summaryText":"body"},
                {"id":"pending","status":"pending","summaryText":""},
            ],
        });
        retain_history_controls(&mut projection);
        assert_eq!(projection["plans"].as_array().unwrap().len(), 3);
        assert_eq!(projection["plans"][0]["id"], "todo");
        assert_eq!(projection["plans"][1]["markdown"], "");
        assert_eq!(projection["plans"][1]["detailInTurnItem"], true);
        assert_eq!(projection["plans"][2]["markdown"], "active body");
        assert_eq!(projection["contextHandoffs"].as_array().unwrap().len(), 2);
        assert_eq!(projection["contextHandoffs"][0]["detailInTurnItem"], true);
    }
}

fn subagent_records(db: &Connection, id: &str, items: &[Value]) -> Result<Vec<Value>> {
    let ids: BTreeSet<_> = items
        .iter()
        .filter(|row| row["sourceThreadId"] == id && row["item"]["type"] == "subagent")
        .filter_map(|row| row["item"]["subagentId"].as_str())
        .collect();
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    records(
        db,
        rusqlite::params![id, serde_json::to_string(&ids)?],
        "SELECT payload_json FROM orchestration_v2_projection_subagents
          WHERE thread_id=?1 AND subagent_id IN (SELECT value FROM json_each(?2))
          ORDER BY coalesce(started_at,''),subagent_id",
    )
}

fn window_messages(
    db: &Connection,
    id: &str,
    items: &[Value],
    runs: &[Value],
    cohort_messages: &BTreeMap<String, i64>,
) -> Result<Vec<Value>> {
    let mut ids: BTreeSet<_> = items
        .iter()
        .filter_map(|item| item["messageId"].as_str())
        .collect();
    let mut retained_runs = BTreeSet::new();
    for (index, run) in runs.iter().enumerate() {
        let live = matches!(
            run["status"].as_str(),
            Some("preparing" | "starting" | "running" | "waiting" | "queued")
        );
        if index + 1 == runs.len() || live {
            ids.extend(run["userMessageId"].as_str());
            retained_runs.extend(run["id"].as_str());
        }
    }
    records(
        db,
        rusqlite::params![
            id,
            serde_json::to_string(&ids)?,
            serde_json::to_string(&retained_runs)?,
            serde_json::to_string(cohort_messages)?,
        ],
        "WITH cohort AS MATERIALIZED (SELECT key, value FROM json_each(?4))
         SELECT message.payload_json FROM orchestration_v2_projection_messages message
         LEFT JOIN cohort ON cohort.key=message.message_id
         WHERE message.thread_id=?1 AND message.message_id IN (
            SELECT value FROM json_each(?2) UNION SELECT key FROM cohort
            UNION SELECT message_id FROM orchestration_v2_projection_messages
            WHERE run_id IN (SELECT value FROM json_each(?3))
         ) AND (
            message_id IN (SELECT value FROM json_each(?2))
            OR (run_id IN (SELECT value FROM json_each(?3))
                AND (cohort.key IS NOT NULL OR json_valid(payload_json)))
            OR CASE WHEN cohort.key IS NOT NULL AND json_valid(payload_json) THEN
                json_type(payload_json,'$.workflowScript')='true'
                OR json_type(payload_json,'$.delegatedCompletion') IS NOT NULL
            END
        ) ORDER BY cohort.value NULLS LAST, julianday(created_at), message_id",
    )
}

fn sequence(db: &Connection, id: &str) -> rusqlite::Result<i64> {
    db.query_row(
        "SELECT coalesce(max(sequence),0) FROM orchestration_events
         WHERE stream_id=?1 AND aggregate_kind='thread' AND application_event_version=2",
        [id],
        |row| row.get(0),
    )
}

fn records(db: &Connection, params: impl rusqlite::Params, sql: &str) -> Result<Vec<Value>> {
    let mut query = db.prepare_cached(sql)?;
    let rows = query.query_map(params, |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}
