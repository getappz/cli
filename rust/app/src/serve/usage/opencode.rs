use super::transcripts::{Record, Scan, text, tokens};
use super::{Window, canonical_root, host_path, instance_environment};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, UNIX_EPOCH},
};

pub(super) fn roots(instance: &Value) -> Vec<PathBuf> {
    let mut paths: Vec<_> = instance_environment(instance, "OPENCODE_DATA_DIR")
        .into_iter()
        .flat_map(|roots| {
            roots
                .split(',')
                .map(str::trim)
                .filter(|root| !root.is_empty())
                .map(super::expand_home)
                .collect::<Vec<_>>()
        })
        .collect();
    if paths.is_empty() {
        let home = instance_environment(instance, "XDG_DATA_HOME")
            .map(|home| PathBuf::from(home.trim()))
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| host_path().join(".local/share"));
        paths.push(home.join("opencode"));
    }
    paths.into_iter().map(canonical_root).collect()
}

fn first<'a>(values: &[&'a Value]) -> &'a str {
    values
        .iter()
        .map(|value| text(value))
        .find(|value| !value.is_empty())
        .unwrap_or_default()
}

fn message(value: &Value, id: &str, session: &str, created: Option<f64>) -> Option<Record> {
    if value.get("role").is_some_and(|role| role != "assistant") {
        return None;
    }
    let usage = &value["tokens"];
    let model_ref = &value["model"];
    let model = first(&[&model_ref["id"], &model_ref["modelID"], &value["modelID"]]);
    let provider = first(&[&model_ref["providerID"], &value["providerID"]]);
    let time = &value["time"]["created"];
    let timestamp = if time.is_null() {
        created?
    } else {
        time.as_f64()?
    };
    let reasoning = tokens(&usage["reasoning"]);
    let totals = [
        tokens(&usage["input"]),
        tokens(&usage["cache"]["read"]),
        tokens(&usage["cache"]["write"]),
        tokens(&usage["output"]) + reasoning,
        reasoning,
    ];
    if model.is_empty() || totals == [0; 5] {
        return None;
    }
    let id = if id.is_empty() {
        text(&value["id"])
    } else {
        id
    };
    let session = if session.is_empty() {
        text(&value["sessionID"])
    } else {
        session
    };
    let free = matches!(provider, "opencode" | "opencode-go") && model.ends_with("-free");
    Some(Record {
        timestamp: timestamp as i64,
        session: session.into(),
        model: model.into(),
        rate_model: (provider == "opencode-go" && !model.contains('/'))
            .then(|| format!("opencode_go/{model}")),
        key: (!id.is_empty()).then(|| format!("opencode:{id}")),
        tokens: totals,
        one_hour: 0,
        cost: value["cost"]
            .as_f64()
            .filter(|n| *n > 0.0 || (free && *n == 0.0)),
        fast: false,
        ultrafast: false,
        model_calls: 0,
    })
}

fn strings(db: &Connection, sql: &str) -> rusqlite::Result<HashSet<String>> {
    db.prepare(sql)?
        .query_map([], |row| row.get("name"))?
        .collect()
}

fn database(path: &Path, since: i64, mut append: impl FnMut(Record)) -> rusqlite::Result<()> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    db.busy_timeout(Duration::from_millis(100))?;
    let db = db.transaction()?;
    let tables = strings(&db, "SELECT name FROM sqlite_master WHERE type = 'table'")?;
    let seq_columns = if tables.contains("session_message") {
        strings(&db, "PRAGMA table_info(session_message)")?
    } else {
        HashSet::new()
    };
    let mut forks = HashMap::new();
    if seq_columns.contains("seq")
        && tables.contains("session_v2")
        && strings(&db, "PRAGMA table_info(session_v2)")?.contains("fork_boundary")
    {
        let mut query = db.prepare(
            "SELECT fork.id, fork.fork_session_id, fork.time_created,
                (SELECT MAX(copied.seq) FROM session_message AS copied
                 WHERE copied.session_id = fork.fork_session_id
                   AND CASE json_extract(fork.fork_boundary, '$.type')
                       WHEN 'through' THEN copied.seq <= boundary.seq
                       WHEN 'before' THEN copied.seq < boundary.seq END)
             FROM session_v2 AS fork
             JOIN session_message AS boundary ON boundary.session_id = fork.fork_session_id
               AND boundary.id = json_extract(
                   CASE WHEN json_valid(fork.fork_boundary) THEN fork.fork_boundary END, '$.messageID')
             WHERE fork.fork_session_id IS NOT NULL AND json_valid(fork.fork_boundary)",
        )?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            if let (Ok(seq), Ok(created)) = (row.get::<_, i64>(3), row.get::<_, i64>(2)) {
                forks.insert(
                    row.get::<_, String>(0)?,
                    (row.get::<_, String>(1)?, seq, created),
                );
            }
        }
    }
    let mut originals = HashSet::new();
    if !tables.contains("message") && !tables.contains("session_message") {
        return Err(rusqlite::Error::InvalidQuery);
    }
    for table in ["message", "session_message"] {
        if !tables.contains(table) {
            continue;
        }
        let columns = strings(&db, &format!("PRAGMA table_info({table})"))?;
        let has_time = columns.contains("time_created");
        let timestamp = if has_time { "time_created" } else { "NULL" };
        let lineage = if table == "session_message" && !forks.is_empty() {
            "seq"
        } else {
            "NULL"
        };
        let kind = if table == "session_message" {
            "type IN ('assistant', 'compaction')"
        } else {
            "true"
        };
        // Project only usage fields so message bodies never enter Rust.
        let sql = format!(
            "SELECT id, session_id, {timestamp}, {lineage}, json_object(
            'tokens', data -> '$.tokens', 'cost', data -> '$.cost', 'model', data -> '$.model',
            'modelID', data -> '$.modelID', 'providerID', data -> '$.providerID',
            'time', data -> '$.time', 'id', data -> '$.id', 'sessionID', data -> '$.sessionID')
            FROM {table}
            WHERE {kind} AND {} AND CASE WHEN typeof(data) = 'text' AND json_valid(data)
                THEN json_type(data, '$.role') IS NULL OR data ->> '$.role' = 'assistant' END
            ORDER BY rowid",
            if has_time {
                "time_created >= ?1"
            } else {
                "true"
            }
        );
        let mut query = db.prepare(&sql)?;
        let mut rows = if has_time {
            query.query([since])?
        } else {
            query.query([])?
        };
        while let Some(row) = rows.next()? {
            let value: Value = serde_json::from_str(
                row.get_ref(4)?
                    .as_str()
                    .map_err(|_| rusqlite::Error::InvalidQuery)?,
            )
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
            let id: String = row.get(0).unwrap_or_default();
            let session: String = row.get(1).unwrap_or_default();
            let Some(record) = message(&value, &id, &session, row.get::<_, f64>(2).ok()) else {
                continue;
            };
            if let Ok(seq) = row.get::<_, i64>(3) {
                let mut session = record.session.as_str();
                let mut visited = HashSet::new();
                while let Some((parent, boundary, created)) = forks.get(session) {
                    if seq > *boundary || record.timestamp >= *created || !visited.insert(session) {
                        break;
                    }
                    session = parent;
                }
                if !originals.insert((session.to_owned(), seq)) {
                    continue;
                }
            }
            append(record);
        }
    }
    Ok(())
}

pub(super) fn scan_root(root: &Path, since: i64, window: &Window<'_>) -> Scan {
    static DATABASE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^opencode(?:-[a-zA-Z0-9_-]+)?\.db$").unwrap());
    let mut scan = Scan::default();
    let mut seen = HashSet::new();
    let mut found = false;
    let mut failed = false;
    let mut databases = Vec::new();
    match fs::read_dir(root) {
        Ok(entries) => {
            for entry in entries {
                let Ok(entry) = entry else {
                    failed = true;
                    continue;
                };
                if DATABASE.is_match(&entry.file_name().to_string_lossy()) {
                    match entry.file_type() {
                        Ok(kind) if kind.is_file() => databases.push(entry.path()),
                        Ok(_) => {}
                        Err(error) => failed |= error.kind() != io::ErrorKind::NotFound,
                    }
                }
            }
        }
        Err(error) => failed |= error.kind() != io::ErrorKind::NotFound,
    }
    databases.sort_by(|a, b| {
        (a.file_name().unwrap_or_default() != "opencode.db", a)
            .cmp(&(b.file_name().unwrap_or_default() != "opencode.db", b))
    });
    let mut add = |records: Vec<Record>, seen: &mut HashSet<String>| {
        let before = scan.records.len();
        for record in records {
            if record.timestamp >= since
                && record.key.as_ref().map_or_else(
                    || window.bucket(record.timestamp).is_some(),
                    |key| seen.insert(key.clone()),
                )
            {
                scan.records.push(record);
            }
        }
        scan.scanned += usize::from(before != scan.records.len());
    };
    for path in databases {
        found = true;
        let mut records = Vec::new();
        failed |= database(&path, since, |record| records.push(record)).is_err();
        add(records, &mut seen);
    }
    let mut pending = vec![root.join("storage/message")];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                failed |= error.kind() != io::ErrorKind::NotFound;
                continue;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                failed = true;
                continue;
            };
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(path),
                Ok(kind) if kind.is_file() && path.extension().is_some_and(|ext| ext == "json") => {
                    found = true;
                    let id = path
                        .file_stem()
                        .and_then(|id| id.to_str())
                        .unwrap_or_default();
                    if seen.contains(&format!("opencode:{id}")) {
                        continue;
                    }
                    if entry
                        .metadata()
                        .and_then(|meta| meta.modified())
                        .ok()
                        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                        .is_some_and(|time| (time.as_millis() as i64) < since)
                    {
                        continue;
                    }
                    let mut records = Vec::new();
                    match fs::read(&path) {
                        Ok(bytes) => {
                            if let Ok(value) = serde_json::from_slice(&bytes) {
                                records.extend(message(&value, id, "", None));
                            }
                        }
                        Err(error) => failed |= error.kind() != io::ErrorKind::NotFound,
                    }
                    add(records, &mut seen);
                }
                Ok(_) => {}
                Err(error) => failed |= error.kind() != io::ErrorKind::NotFound,
            }
        }
    }
    if failed {
        scan.status = "partial";
        scan.message = Some("Some OpenCode history could not be read.".into());
    } else if !found {
        scan.status = "missing";
        scan.message = Some("No transcript directory on this environment.".into());
    }
    scan
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fork_copies_do_not_count_as_new_usage() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("opencode.db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch(
            "CREATE TABLE session_v2(id TEXT, fork_session_id TEXT, time_created INTEGER, fork_boundary TEXT);
             CREATE TABLE session_message(id TEXT, session_id TEXT, seq INTEGER, time_created INTEGER, type TEXT, data TEXT);
             INSERT INTO session_v2 VALUES('child','parent',200,'{\"type\":\"through\",\"messageID\":\"boundary\"}');",
        ).unwrap();
        let data = json!({"modelID":"example","tokens":{"input":10}}).to_string();
        for (id, session, seq, time) in [
            ("boundary", "parent", 1, 100),
            ("copy", "child", 1, 100),
            ("new", "child", 2, 300),
        ] {
            db.execute(
                "INSERT INTO session_message VALUES(?1,?2,?3,?4,'assistant',?5)",
                (id, session, seq, time, &data),
            )
            .unwrap();
        }
        let mut ids = Vec::new();
        database(&path, 0, |record| ids.push(record.key.unwrap())).unwrap();
        assert_eq!(ids, ["opencode:boundary", "opencode:new"]);
    }

    #[test]
    fn sqlite_takes_precedence_over_legacy_and_counts_compaction() {
        let root = tempfile::tempdir().unwrap();
        let db = Connection::open(root.path().join("opencode.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE message(id TEXT, session_id TEXT, time_created INTEGER, data TEXT);
             CREATE TABLE session_message(id TEXT, session_id TEXT, time_created INTEGER, type TEXT, data TEXT);",
        ).unwrap();
        let time = 1_700_000_000_000_i64;
        let message = json!({"model":{"id":"example-free","providerID":"opencode-go"},
            "tokens":{"input":10,"output":5,"reasoning":2,"cache":{"read":3,"write":4}},"cost":0});
        db.execute(
            "INSERT INTO message VALUES('same','s',?1,?2)",
            (time, message.to_string()),
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_message VALUES('new','s',?1,'compaction',?2)",
            (time, message.to_string()),
        )
        .unwrap();
        db.execute(
            "INSERT INTO session_message VALUES('skip','s',?1,'user',?2)",
            (time, message.to_string()),
        )
        .unwrap();
        let folder = root.path().join("storage/message/s");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("same.json"), message.to_string()).unwrap();
        let args = json!({"sinceDay":"2023-11-14","untilDay":"2023-11-14","timeZone":"UTC"});
        let scan = scan_root(root.path(), 0, &Window::read(&args).unwrap());
        assert_eq!(scan.status, "ok");
        assert_eq!(scan.scanned, 1);
        assert_eq!(scan.records.len(), 2);
        assert_eq!(scan.records[0].tokens, [10, 3, 4, 7, 2]);
        assert_eq!(
            scan.records[0].rate_model.as_deref(),
            Some("opencode_go/example-free")
        );
        assert_eq!(scan.records[0].cost, Some(0.0));
    }
}
