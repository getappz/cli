use crate::orchestration_replay;
use rusqlite::{
    Connection, OpenFlags, Statement,
    config::DbConfig,
    types::{Value, ValueRef},
};
use serde_json::json;
use std::{
    collections::HashMap,
    ffi::CStr,
    io::{self, BufReader, Read, Write},
    path::Path,
    process::ExitCode,
    time::Duration,
};

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

struct Input<'a>(&'a [u8]);
impl<'a> Input<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (head, tail) = self
            .0
            .split_at_checked(n)
            .ok_or_else(|| invalid("Truncated SQLite request"))?;
        self.0 = tail;
        Ok(head)
    }
    fn byte(&mut self) -> io::Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn sized(&mut self) -> io::Result<&'a [u8]> {
        let n = self.u32()? as usize;
        self.bytes(n)
    }
    fn text(&mut self) -> io::Result<&'a str> {
        std::str::from_utf8(self.sized()?).map_err(|_| invalid("Invalid UTF-8 in SQLite request"))
    }
    fn scalar(&mut self, tag: u8) -> io::Result<Value> {
        Ok(match tag {
            0 => Value::Null,
            1 => Value::Real(f64::from_le_bytes(self.bytes(8)?.try_into().unwrap())),
            2 => Value::Integer(i64::from_le_bytes(self.bytes(8)?.try_into().unwrap())),
            3 => Value::Text(self.text()?.to_owned()),
            4 => Value::Blob(self.sized()?.to_owned()),
            _ => return Err(invalid("Invalid SQLite binding")),
        })
    }
}

fn frame(output: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let n = u32::try_from(body.len()).map_err(|_| invalid("SQLite message too large"))?;
    output.write_all(&n.to_le_bytes())?;
    output.write_all(body)?;
    output.flush()
}
fn control(output: &mut impl Write, message: serde_json::Value) -> io::Result<()> {
    let mut body = vec![0];
    serde_json::to_writer(&mut body, &message)?;
    frame(output, &body)
}
fn sized(bytes: &mut Vec<u8>, value: &[u8]) {
    bytes.extend_from_slice(&(value.len() as u32).to_le_bytes());
    bytes.extend_from_slice(value);
}

#[derive(Debug)]
struct Failure {
    code: &'static str,
    errcode: Option<i32>,
    message: String,
    operation: &'static str,
}
impl Failure {
    fn bind(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code,
            errcode: None,
            message: msg.into(),
            operation: "execute",
        }
    }
    fn sqlite(error: rusqlite::Error, operation: &'static str) -> Self {
        let errcode = error.sqlite_error().map(|e| e.extended_code);
        let message = match &error {
            rusqlite::Error::SqlInputError { msg, .. } => msg.clone(),
            _ => error.to_string(),
        };
        Self {
            code: "ERR_SQLITE_ERROR",
            errcode,
            message,
            operation,
        }
    }
    fn json(&self) -> serde_json::Value {
        let mut value = json!({"message":self.message,"code":self.code,"operation":self.operation});
        if let Some(code) = self.errcode {
            value["errcode"] = json!(code);
            // SQLite returns process-lifetime static strings for all result codes.
            value["errstr"] = json!(
                unsafe { CStr::from_ptr(rusqlite::ffi::sqlite3_errstr(code)) }.to_string_lossy()
            );
        }
        value
    }
}
impl From<io::Error> for Failure {
    fn from(e: io::Error) -> Self {
        Self::bind("ERR_INVALID_STATE", e.to_string())
    }
}

fn integer(bytes: &mut Vec<u8>, value: i64, big: bool) -> Result<(), Failure> {
    if big {
        bytes.push(2);
        bytes.extend_from_slice(&value.to_le_bytes());
    } else {
        if value.unsigned_abs() >= 1u64 << 53 {
            return Err(Failure::bind(
                "ERR_OUT_OF_RANGE",
                format!("Value is too large to be represented as a JavaScript number: {value}"),
            ));
        }
        bytes.push(1);
        bytes.extend_from_slice(&(value as f64).to_le_bytes());
    }
    Ok(())
}
fn cell(bytes: &mut Vec<u8>, value: ValueRef<'_>, big: bool) -> Result<(), Failure> {
    match value {
        ValueRef::Null => bytes.push(0),
        ValueRef::Integer(n) => integer(bytes, n, big)?,
        ValueRef::Real(n) => {
            bytes.push(1);
            bytes.extend_from_slice(&n.to_le_bytes());
        }
        ValueRef::Text(s) => {
            bytes.push(3);
            sized(bytes, s);
        }
        ValueRef::Blob(b) => {
            bytes.push(4);
            sized(bytes, b);
        }
    }
    Ok(())
}

fn bind(stmt: &mut Statement<'_>, input: &mut Input<'_>) -> Result<(), Failure> {
    stmt.clear_bindings();
    let count = input.u32()?;
    let mut positional = 1;
    for index in 0..count {
        let tag = input.byte()?;
        if tag == 5 && index == 0 {
            let mut names = HashMap::new();
            for n in 1..=stmt.parameter_count() {
                if let Some(full) = stmt.parameter_name(n) {
                    let bare = &full[1..];
                    if let Some((_, old)) = names.insert(bare.to_owned(), (n, full.to_owned())) {
                        return Err(Failure::bind(
                            "ERR_INVALID_STATE",
                            format!(
                                "Cannot create bare named parameter '{bare}' because of conflicting names '{old}' and '{full}'."
                            ),
                        ));
                    }
                }
            }
            let entries = input.u32()?;
            for _ in 0..entries {
                let key = input.text()?;
                let n = stmt
                    .parameter_index(key)
                    .map_err(|e| Failure::sqlite(e, "execute"))?
                    .or_else(|| names.get(key).map(|entry| entry.0))
                    .ok_or_else(|| {
                        Failure::bind(
                            "ERR_INVALID_STATE",
                            format!("Unknown named parameter '{key}'"),
                        )
                    })?;
                let tag = input.byte()?;
                stmt.raw_bind_parameter(n, input.scalar(tag)?)
                    .map_err(|e| Failure::sqlite(e, "execute"))?;
            }
        } else {
            let value = input.scalar(tag)?;
            while positional <= stmt.parameter_count()
                && stmt
                    .parameter_name(positional)
                    .is_some_and(|s| !s.starts_with('?'))
            {
                positional += 1;
            }
            stmt.raw_bind_parameter(positional, value)
                .map_err(|e| Failure::sqlite(e, "execute"))?;
            positional += 1;
        }
    }
    if !input.0.is_empty() {
        return Err(invalid("Trailing SQLite request data").into());
    }
    Ok(())
}

fn execute(
    db: &Connection,
    stmt: &mut Statement<'_>,
    id: u32,
    flags: u8,
    input: &mut Input<'_>,
    out: &mut impl Write,
) -> Result<(), Failure> {
    bind(stmt, input)?;
    let big = flags & 1 != 0;
    let columns = stmt.column_count();
    if columns == 0 {
        stmt.raw_execute()
            .map_err(|e| Failure::sqlite(e, "execute"))?;
        if flags & 4 != 0 {
            let mut body = vec![2];
            body.extend_from_slice(&id.to_le_bytes());
            integer(&mut body, db.changes() as i64, big)?;
            integer(&mut body, db.last_insert_rowid(), big)?;
            frame(out, &body)?;
        } else {
            control(out, json!({"id":id,"rows":[]}))?;
        }
        return Ok(());
    }
    let mut rows = stmt.raw_query();
    let Some(first) = rows.next().map_err(|e| Failure::sqlite(e, "execute"))? else {
        control(out, json!({"id":id,"rows":[]}))?;
        return Ok(());
    };
    // Stepping recompiles an expired statement after ALTER TABLE; only then are the column names final.
    let columns = first.as_ref().column_count();
    let mut prefix = vec![1];
    prefix.extend_from_slice(&id.to_le_bytes());
    prefix.push(flags & 2);
    prefix.extend_from_slice(&(columns as u32).to_le_bytes());
    for name in first.as_ref().column_names() {
        sized(&mut prefix, name.as_bytes());
    }
    let mut batch = prefix.clone();
    let mut row_buffer = Vec::new();
    let mut count = 0;
    let mut bytes = 0;
    let mut next = Some(first);
    while let Some(row) = next {
        row_buffer.clear();
        let mut row_bytes = 0;
        for col in 0..columns {
            let value = row
                .get_ref(col)
                .map_err(|e| Failure::sqlite(e, "execute"))?;
            row_bytes += match value {
                ValueRef::Text(s) => s.len() * 2,
                ValueRef::Blob(b) => b.len(),
                _ => 8,
            };
            cell(&mut row_buffer, value, big)?;
        }
        if count > 0 && (count >= 16384 || bytes + row_bytes > 8 * 1024 * 1024) {
            batch[5] |= 1;
            frame(out, &batch)?;
            batch.clear();
            batch.extend_from_slice(&prefix);
            count = 0;
            bytes = 0;
        }
        batch.extend_from_slice(&row_buffer);
        count += 1;
        bytes += row_bytes;
        next = rows.next().map_err(|e| Failure::sqlite(e, "execute"))?;
    }
    frame(out, &batch)?;
    Ok(())
}

fn run_query(
    db: &Connection,
    id: u32,
    input: &mut Input<'_>,
    out: &mut impl Write,
) -> Result<(), Failure> {
    let flags = input.byte()?;
    let sql = input.text()?;
    let replay_statement;
    let sql = if let Some(operation) = sql.strip_prefix("T3 REPLAY ") {
        replay_statement = orchestration_replay::statement(operation)
            .ok_or_else(|| invalid("Unknown orchestration replay operation"))?;
        &replay_statement
    } else {
        sql
    };
    for _ in 0..input.u32()? {
        db.execute_batch(input.text()?)
            .map_err(|e| Failure::sqlite(e, "execute"))?;
    }
    if sql == "T3 AUTH inspect" {
        if input.u32()? != 1 || input.byte()? != 3 {
            return Err(invalid("Expected session authorization input").into());
        }
        let request = input.text()?;
        if !input.0.is_empty() {
            return Err(invalid("Unexpected session authorization arguments").into());
        }
        let row = crate::session_authority::inspect(db, request)
            .map_err(|error| Failure::sqlite(error, "execute"))?;
        control(out, json!({"id":id,"rows":[row]}))?;
        return Ok(());
    }
    if sql == "T3 RPC peerLinks.names" {
        if db.is_autocommit() || input.u32()? != 1 || input.byte()? != 3 {
            return Err(invalid("peerLinks.names requires a transaction and a session ID").into());
        }
        let session_id = input.text()?;
        if !input.0.is_empty() {
            return Err(invalid("Unexpected peerLinks.names arguments").into());
        }
        let row = crate::peer_names::rpc(db, session_id)
            .map_err(|error| Failure::sqlite(error, "execute"))?;
        control(out, json!({"id": id, "rows": [row]}))?;
        return Ok(());
    }
    // node:sqlite prepares the first executable statement and ignores its tail.
    let trimmed = sql.trim().trim_end_matches(';').trim();
    if trimmed.is_empty() || trimmed.starts_with(['-', '/', ';']) || trimmed.contains(';') {
        use rusqlite::fallible_iterator::FallibleIterator;
        let mut statements = rusqlite::Batch::new(db, sql);
        let Some(mut stmt) = statements
            .next()
            .map_err(|e| Failure::sqlite(e, "prepare"))?
        else {
            return Err(Failure {
                code: "ERR_INVALID_ARG_VALUE",
                errcode: None,
                message: "The SQL query contains no statements.".into(),
                operation: "prepare",
            });
        };
        return execute(db, &mut stmt, id, flags, input, out);
    }
    if flags & 8 != 0 {
        let mut stmt = db
            .prepare_cached(sql)
            .map_err(|e| Failure::sqlite(e, "prepare"))?;
        let result = execute(db, &mut stmt, id, flags, input, out);
        if result.is_err() {
            stmt.discard();
        }
        result
    } else {
        let mut stmt = db.prepare(sql).map_err(|e| Failure::sqlite(e, "prepare"))?;
        execute(db, &mut stmt, id, flags, input, out)
    }
}

fn open(
    file: &Path,
    read_only: bool,
    reader: bool,
    busy_timeout_ms: u32,
) -> Result<Connection, Failure> {
    let open = || -> rusqlite::Result<Connection> {
        let flags = if read_only {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        };
        let db = Connection::open_with_flags(file, flags)?;
        db.busy_timeout(Duration::from_millis(busy_timeout_ms.into()))?;
        // Readers get no pragmas from callers; without this their sorts and temp tables spill to files.
        db.pragma_update(None, "temp_store", "MEMORY")?;
        db.pragma_update(None, "cache_size", -16000)?;
        db.set_prepared_statement_cache_capacity(200);
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DDL, false)?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
        Ok(db)
    };
    let db = open().map_err(|e| Failure::sqlite(e, "open"))?;
    let mode: String = db
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .map_err(|e| Failure::sqlite(e, "open"))?;
    if reader && mode != "wal" {
        return Err(Failure {
            code: "ERR_SQLITE_NOT_WAL",
            message: format!("database uses journal_mode {mode}, not wal"),
            operation: "open",
            errcode: None,
        });
    }
    Ok(db)
}

fn serve(file: &Path, role: &str, busy_timeout_ms: u32) -> io::Result<()> {
    if !matches!(role, "writer" | "reader" | "readonly-writer") {
        return Err(invalid("Invalid SQLite role"));
    }
    let mut out = io::stdout().lock();
    let db = match open(file, role != "writer", role == "reader", busy_timeout_ms) {
        Ok(db) => db,
        Err(error) => {
            let mut msg = error.json();
            msg["type"] = json!("unavailable");
            control(&mut out, msg)?;
            return Ok(());
        }
    };
    let checkpoint =
        if role == "writer" && !file.as_os_str().is_empty() && file != Path::new(":memory:") {
            crate::sqlite_checkpoint::Checkpointer::start(&db, file)
        } else {
            None
        };
    control(&mut out, json!({"type":"ready"}))?;
    // A parent exiting during a long read closes its pipe. Interrupt SQLite even while the query is stepping.
    let interrupt = db.get_interrupt_handle();
    let abandoned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let closed = abandoned.clone();
    let (send, requests) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut stdin = BufReader::new(io::stdin().lock());
        loop {
            let mut header = [0; 4];
            if stdin.read_exact(&mut header).is_err() {
                break;
            }
            let n = u32::from_le_bytes(header);
            if n == 0 {
                return;
            }
            let mut body = Vec::new();
            if stdin
                .by_ref()
                .take(n.into())
                .read_to_end(&mut body)
                .is_err()
                || body.len() != n as usize
            {
                break;
            }
            if send.send(body).is_err() {
                return;
            }
        }
        closed.store(true, std::sync::atomic::Ordering::Release);
        interrupt.interrupt();
    });
    for body in requests {
        if abandoned.load(std::sync::atomic::Ordering::Acquire) {
            break;
        }
        let mut input = Input(&body);
        let id = input.u32()?;
        if let Err(error) = run_query(&db, id, &mut input, &mut out) {
            control(&mut out, json!({"id":id,"error":error.json()}))?;
        }
        if let Some(checkpoint) = &checkpoint {
            checkpoint.notify();
        }
    }
    if role == "writer" {
        let _ = db.execute_batch("PRAGMA optimize;");
    }
    Ok(())
}

pub fn run(file: &Path, role: &std::ffi::OsStr, busy_timeout_ms: u32) -> ExitCode {
    match serve(file, role.to_str().unwrap_or(""), busy_timeout_ms) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("SQLite worker: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_role_keeps_sorts_and_temp_tables_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("state.sqlite");
        Connection::open(&file)
            .unwrap()
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x)")
            .unwrap();
        for (read_only, reader) in [(true, true), (true, false), (false, false)] {
            let db = open(&file, read_only, reader, 5000).unwrap();
            let store: i64 = db.query_row("PRAGMA temp_store", [], |r| r.get(0)).unwrap();
            assert_eq!(store, 2, "read_only={read_only} reader={reader}");
            let cache_size: i64 = db.query_row("PRAGMA cache_size", [], |r| r.get(0)).unwrap();
            assert_eq!(cache_size, -16000, "read_only={read_only} reader={reader}");
        }
    }
}
