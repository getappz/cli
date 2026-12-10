use regex::{Captures, Regex};
use rusqlite::{Connection, Transaction, params};
use std::{borrow::Cow, error::Error, sync::LazyLock};

const JS_WHITESPACE: &str = "\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";
const PLACEHOLDER: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

// Preserve messageSearchIndex.ts SQL text as recorded in sqlite_schema.
fn excluded_thread(alias: &str) -> String {
    format!(
        "
  {alias}.deleted_at IS NOT NULL
  OR {alias}.archived_at IS NOT NULL
  OR (
    json_valid({alias}.payload_json) IS 1
    AND (
      json_extract({alias}.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract({alias}.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract({alias}.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type({alias}.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract({alias}.payload_json, '$.handoff.state') IS 'departed'
    )
  )
"
    )
}

// `current` is migration 130's thread filter; earlier migrations record the subagent-only one.
pub(crate) fn message_search_condition(row: &str) -> String {
    condition(row, true)
}

fn condition(row: &str, current: bool) -> String {
    let threads = if current {
        format!(
            "SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = {row}.thread_id
      AND ({})",
            excluded_thread("excluded_threads")
        )
    } else {
        format!(
            "SELECT 1 FROM orchestration_v2_projection_threads AS subagent_threads
    WHERE subagent_threads.thread_id = {row}.thread_id
      AND json_valid(subagent_threads.payload_json)
      AND json_extract(subagent_threads.payload_json, '$.lineage.relationshipToParent') = 'subagent'"
        )
    };
    format!(
        "
  \n  {row}.streaming = 0
  AND json_valid({row}.payload_json)
  AND (
    {row}.role = 'assistant'
    OR (
      {row}.role = 'user'
      AND COALESCE(json_extract({row}.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    {threads}
  )

  AND \n  CASE
    WHEN NOT json_valid({row}.payload_json) THEN NULL
    WHEN substr(json_extract({row}.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract({row}.payload_json, '$.text'), 12), '{JS_WHITESPACE}')
    ELSE json_extract({row}.payload_json, '$.text')
  END COLLATE BINARY <> '{PLACEHOLDER}'

"
    )
}

fn folded(row: &str, readable: bool) -> String {
    let raw = format!("json_extract({row}.payload_json, '$.text')");
    let source = if readable {
        format!("COALESCE({row}.search_text, {raw})")
    } else {
        raw
    };
    format!("replace(replace({source}, '’', ''''), '‘', '''')")
}

fn has_index(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'orchestration_v2_message_search'")?
        .exists([])
}

fn has_search_text(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare("SELECT 1 FROM pragma_table_info('orchestration_v2_projection_messages') WHERE name = 'search_text'")?
        .exists([])
}

/// Refills the index from the messages table, inside the caller's transaction.
pub(crate) fn rebuild(db: &Connection) -> rusqlite::Result<()> {
    if !has_index(db)? {
        return Ok(());
    }
    let readable = has_search_text(db)?;
    db.execute_batch(&format!(
        "INSERT INTO orchestration_v2_message_search (orchestration_v2_message_search) VALUES ('delete-all');
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT messages.rowid, {} FROM orchestration_v2_projection_messages AS messages
        WHERE {} AND json_extract(messages.payload_json, '$.text') IS NOT NULL",
        folded("messages", readable),
        condition("messages", true)
    ))
}

// Keep excluded threads out of FTS5 so they never eat the candidate cap.
fn thread_triggers(tx: &Transaction<'_>) -> rusqlite::Result<()> {
    let old = excluded_thread("old");
    let new = excluded_thread("new");
    let text = folded("messages", has_search_text(tx)?);
    let eligible = condition("messages", true);
    tx.execute_batch(&format!(
        "CREATE TRIGGER orchestration_v2_message_search_thread_exclude
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN NOT ({old})
        AND ({new})
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
      END;
CREATE TRIGGER orchestration_v2_message_search_thread_include
      AFTER UPDATE ON orchestration_v2_projection_threads
      WHEN ({old})
        AND NOT ({new})
      BEGIN
        DELETE FROM orchestration_v2_message_search
        WHERE rowid IN (
          SELECT messages.rowid
          FROM orchestration_v2_projection_messages AS messages
          WHERE messages.thread_id = new.thread_id
            AND messages.streaming = 0
        );
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT messages.rowid, {text}
        FROM orchestration_v2_projection_messages AS messages
        WHERE messages.thread_id = new.thread_id
          AND {eligible}
          AND json_extract(messages.payload_json, '$.text') IS NOT NULL;
      END;"
    ))
}

fn triggers(tx: &Transaction<'_>, replace: bool, current: bool) -> rusqlite::Result<()> {
    if replace {
        if !has_index(tx)? {
            return Ok(());
        }
        tx.execute_batch(
            "DROP TRIGGER orchestration_v2_message_search_insert;
            DROP TRIGGER orchestration_v2_message_search_update;
            DROP TRIGGER orchestration_v2_message_search_delete;",
        )?;
    }
    let readable = has_search_text(tx)?;
    let new_text = folded("new", readable);
    let old_text = folded("old", readable);
    let eligible = condition("new", current);
    tx.execute_batch(&format!(
        "CREATE TRIGGER orchestration_v2_message_search_insert
      AFTER INSERT ON orchestration_v2_projection_messages
      WHEN {eligible}
      BEGIN
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, {new_text}
        WHERE json_extract(new.payload_json, '$.text') IS NOT NULL;
      END;
CREATE TRIGGER orchestration_v2_message_search_update
      AFTER UPDATE ON orchestration_v2_projection_messages
      WHEN (old.streaming = 0 OR new.streaming = 0)
        AND (
          old.streaming IS NOT new.streaming
          OR old.role IS NOT new.role
          OR NOT (json_valid(old.payload_json) AND json_valid(new.payload_json))
          OR {old_text} IS NOT {new_text}
          OR json_extract(old.payload_json, '$.createdBy')
            IS NOT json_extract(new.payload_json, '$.createdBy')
        )
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid AND old.streaming = 0;
        INSERT INTO orchestration_v2_message_search (rowid, text)
        SELECT new.rowid, {new_text}
        WHERE {eligible}
          AND json_extract(new.payload_json, '$.text') IS NOT NULL;
      END;
CREATE TRIGGER orchestration_v2_message_search_delete
      AFTER DELETE ON orchestration_v2_projection_messages
      WHEN old.streaming = 0
      BEGIN
        DELETE FROM orchestration_v2_message_search WHERE rowid = old.rowid;
      END;"
    ))
}

pub(super) fn apply(tx: &Transaction<'_>, id: i64) -> Result<(), Box<dyn Error>> {
    match id {
        69 => {
            let create = tx.execute_batch(
                "CREATE VIRTUAL TABLE orchestration_v2_message_search USING fts5(
      text,
      content = '',
      contentless_delete = 1,
      tokenize = 'trigram remove_diacritics 1'
    )",
            );
            if matches!(create.as_ref().err().and_then(|err| err.sqlite_error()), Some(err) if err.extended_code == rusqlite::ffi::SQLITE_ERROR)
            {
                eprintln!("Message search index unavailable; search will scan messages.");
                return Ok(());
            }
            create?;
            triggers(tx, false, false)?;
            tx.execute_batch(&format!(
                "INSERT INTO orchestration_v2_message_search (rowid, text)
                SELECT messages.rowid, {} FROM orchestration_v2_projection_messages AS messages
                WHERE {} AND json_extract(messages.payload_json, '$.text') IS NOT NULL",
                folded("messages", false),
                condition("messages", false)
            ))?;
        }
        74 => triggers(tx, true, false)?,
        81 => {
            tx.execute_batch(
                "ALTER TABLE orchestration_v2_projection_messages ADD COLUMN search_text TEXT",
            )?;
            triggers(tx, true, false)?;
            let mut page = tx.prepare("SELECT message_id, json_extract(payload_json, '$.text')
                FROM orchestration_v2_projection_messages WHERE message_id > ?1
                AND payload_json LIKE '%t3-citation://%' AND json_type(payload_json, '$.text') = 'text'
                ORDER BY message_id LIMIT 500")?;
            let mut update = tx.prepare("UPDATE orchestration_v2_projection_messages SET search_text = ?1 WHERE message_id = ?2")?;
            let mut after = String::new();
            loop {
                let rows = page
                    .query_map([&after], |row| {
                        let text =
                            String::from_utf8_lossy(row.get_ref(1)?.as_bytes()?).into_owned();
                        Ok((row.get::<_, String>(0)?, text))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                let count = rows.len();
                for (id, text) in rows {
                    if let Some(readable) = readable_text(&text) {
                        update.execute(params![readable, id])?;
                    }
                    after = id;
                }
                if count < 500 {
                    break;
                }
            }
        }
        130 => {
            if has_index(tx)? {
                triggers(tx, true, true)?;
                thread_triggers(tx)?;
                rebuild(tx)?;
            }
        }
        _ => return Err("Unknown search migration".into()),
    }
    Ok(())
}

const CITATION_PREFIX: &str = "t3-citation://v1/";
const MAX_HREF: usize = 9 * (8000 + 8000 + 3 * 4096 + 2 * 32) + 1000;

fn citation_text(href: &str) -> Option<String> {
    if href.encode_utf16().count() > MAX_HREF {
        return None;
    }
    let url = url::Url::parse(href).ok()?;
    if url.fragment().is_some_and(|hash| !hash.is_empty()) {
        return None;
    }
    let (ids, _) = href.strip_prefix(CITATION_PREFIX)?.split_once('?')?;
    let mut ids = ids.split('/');
    for _ in 0..3 {
        let part = ids.next()?;
        // JS decodeURIComponent rejects malformed escapes and invalid UTF-8 in IDs.
        if part.as_bytes().iter().enumerate().any(|(i, &b)| {
            b == b'%'
                && !part
                    .as_bytes()
                    .get(i + 1..i + 3)
                    .is_some_and(|bytes| bytes.iter().all(u8::is_ascii_hexdigit))
        }) {
            return None;
        }
        let id = percent_encoding::percent_decode_str(part)
            .decode_utf8()
            .ok()?;
        let id = id.trim_matches(|c| JS_WHITESPACE.contains(c));
        if id.is_empty() || id.encode_utf16().count() > 4096 {
            return None;
        }
    }
    if ids.next().is_some() {
        return None;
    }

    let mut fields = std::collections::HashMap::new();
    for (key, value) in url.query_pairs() {
        if !matches!(
            key.as_ref(),
            "text" | "comment" | "start" | "end" | "prefix" | "suffix"
        ) || fields.insert(key, value).is_some()
        {
            return None;
        }
    }
    let offset = |name| {
        let value = fields.get(name)?;
        if value.len() > 16 || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= 9_007_199_254_740_991)
    };
    let text = fields.get("text")?;
    if text.trim_matches(|c| JS_WHITESPACE.contains(c)).is_empty()
        || text.encode_utf16().count() > 8000
        || offset("end")? <= offset("start")?
        || fields.get("prefix")?.encode_utf16().count() > 32
        || fields.get("suffix")?.encode_utf16().count() > 32
    {
        return None;
    }
    Some(match fields.get("comment") {
        None => text.to_string(),
        Some(comment) if comment.encode_utf16().count() <= 8000 => {
            format!("{text}\nComment: {comment}")
        }
        Some(_) => return None,
    })
}

fn readable_text(text: &str) -> Option<String> {
    static CITATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            &r"\[Assistant quote\]\((t3-citation://v1/[^)@S@]+)\)".replace("@S@", JS_WHITESPACE),
        )
        .unwrap()
    });
    // The address grammar handles balanced brackets, escaped characters and optional link titles.
    static LINK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&
        r#"(!?\[)((?:[^\[\]\n]|\[[^\[\]\n]*\])*)(\]\((?:<(?:\\[^\r\n\x{2028}\x{2029}]|[^<>\\\n])*>|(?:\\[^@S@]|[^()@S@\\]|\([^()@S@]*\))*)(?:[ \t]+(?:"[^"\n]*"|'[^'\n]*'|\((?:\\[^\r\n\x{2028}\x{2029}]|[^()\\\n])*\)))?[ \t]*\))"#.replace("@S@", JS_WHITESPACE)
    ).unwrap()
    });
    static ESCAPED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"\\([\\*_~&])|&#9(1|3);").unwrap());
    let cited = CITATION.replace_all(text, |m: &Captures<'_>| {
        citation_text(&m[1]).unwrap_or_else(|| m[0].to_owned())
    });
    let readable = LINK.replace_all(&cited, |m: &Captures<'_>| {
        match ESCAPED.replace_all(&m[2], |entity: &Captures<'_>| {
            if let Some(c) = entity.get(1) {
                c.as_str().to_owned()
            } else if &entity[2] == "1" {
                "[".into()
            } else {
                "]".into()
            }
        }) {
            Cow::Borrowed(_) => m[0].to_owned(),
            Cow::Owned(label) => label,
        }
    });
    (readable != text).then(|| readable.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    const QUOTE: &str = "[Assistant quote](t3-citation://v1/./thread/msg?text=The+pilot%E2%80%99s+r%C3%A9sum%C3%A9&start=0&end=10&prefix=secretbeacon&suffix=&comment=read+it)";

    #[test]
    fn citation_and_markdown_transformations_follow_the_wire_contract() {
        assert_eq!(
            readable_text(&format!("{QUOTE} [\\_file\\_](<local file>)")).as_deref(),
            Some("The pilot’s résumé\nComment: read it _file_")
        );
        for invalid in [
            QUOTE.replace("/./", "/%ff/"),
            QUOTE.replace("/./", "/%/"),
            QUOTE.replace("&end=10", "&end=0"),
            QUOTE.replace("&end=10", "&end=9007199254740992"),
            QUOTE.replace("&comment=read+it", "&text=duplicate"),
            QUOTE.replace("secretbeacon", &"🦊".repeat(17)),
            QUOTE.replace("t3-citation://v1/", "t3-citation://v2/"),
        ] {
            assert!(readable_text(&invalid).is_none(), "{invalid}");
        }
        assert_eq!(
            readable_text(r"![ref&#91;1&#93;](relative(a) 'title') plain [label](x)").as_deref(),
            Some("ref[1] plain [label](x)")
        );
    }

    #[test]
    fn legacy_rows_triggers_and_paged_citation_backfill_match_search_behavior() {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch("CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT,payload_json TEXT);
            CREATE TABLE orchestration_v2_projection_messages(message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, streaming INTEGER, payload_json TEXT);
            INSERT INTO orchestration_v2_projection_threads VALUES ('sub','{\"lineage\":{\"relationshipToParent\":\"subagent\"}}');").unwrap();
        let insert = |id: &str,
                      thread: &str,
                      role: &str,
                      streaming: i64,
                      text: &str,
                      author: &str| {
            tx.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,payload_json) VALUES (?1,?2,?3,?4,?5)",
                params![id,thread,role,streaming,serde_json::json!({"text":text,"createdBy":author}).to_string()]).unwrap();
        };
        let count = |query| {
            tx.query_row("SELECT count(*) FROM orchestration_v2_message_search WHERE orchestration_v2_message_search MATCH ?1",
            [query], |row| row.get::<_,i64>(0)).unwrap()
        };
        insert("regular", "main", "user", 0, "needle", "user");
        insert("notice", "main", "user", 0, "needle", "agent");
        insert("reply", "main", "assistant", 1, "needle", "agent");
        insert("child", "sub", "assistant", 0, "needle", "agent");
        insert(
            "placeholder",
            "main",
            "user",
            0,
            &format!("Ultrathink:\u{feff}{PLACEHOLDER}"),
            "user",
        );
        apply(&tx, 69).unwrap();
        assert_eq!(count("needle"), 1);
        assert_eq!(count("attached"), 0);
        apply(&tx, 74).unwrap();
        tx.execute(
            "UPDATE orchestration_v2_projection_messages SET streaming=0 WHERE message_id='reply'",
            [],
        )
        .unwrap();
        assert_eq!(count("needle"), 2);
        for n in 0..501 {
            insert(
                &format!("quoted-{n}"),
                "main",
                "assistant",
                0,
                QUOTE,
                "agent",
            );
        }
        assert_eq!(count("secretbeacon"), 501);
        apply(&tx, 81).unwrap();
        assert_eq!(count("secretbeacon"), 0);
        assert_eq!(count("\"pilot's resume\""), 501);
        let text: String = tx.query_row("SELECT search_text FROM orchestration_v2_projection_messages WHERE message_id='quoted-500'",[],|r|r.get(0)).unwrap();
        assert_eq!(text, "The pilot’s résumé\nComment: read it");
        tx.execute(
            "DELETE FROM orchestration_v2_projection_messages WHERE message_id='quoted-0'",
            [],
        )
        .unwrap();
        assert_eq!(count("\"read it\""), 500);
        tx.commit().unwrap();
    }

    #[test]
    fn only_searchable_threads_stay_in_the_index() {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        tx.execute_batch("CREATE TABLE orchestration_v2_projection_threads(thread_id TEXT,payload_json TEXT,archived_at TEXT,deleted_at TEXT);
            CREATE TABLE orchestration_v2_projection_messages(message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, streaming INTEGER, payload_json TEXT);").unwrap();
        apply(&tx, 69).unwrap();
        apply(&tx, 81).unwrap();
        let message = |id: &str, thread: &str| {
            tx.execute("INSERT INTO orchestration_v2_projection_messages(message_id,thread_id,role,streaming,payload_json) VALUES (?1,?2,'assistant',0,'{\"text\":\"needle\"}')",
                params![id, thread]).unwrap();
        };
        for (thread, payload) in [
            ("main", "{}"),
            ("sub", r#"{"lineage":{"relationshipToParent":"subagent"}}"#),
            ("side", r#"{"lineage":{"sideChat":true}}"#),
            ("step", r#"{"lineage":{"workflowStep":true}}"#),
            ("delegated", r#"{"delegatedFrom":{}}"#),
            ("departed", r#"{"handoff":{"state":"departed"}}"#),
            ("archived", "{}"),
            ("deleted", "{}"),
        ] {
            tx.execute("INSERT INTO orchestration_v2_projection_threads(thread_id,payload_json) VALUES (?1,?2)", [thread, payload]).unwrap();
            message(thread, thread);
        }
        tx.execute_batch("UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='archived';
            UPDATE orchestration_v2_projection_threads SET deleted_at='now' WHERE thread_id='deleted';").unwrap();
        let count = || {
            tx.query_row("SELECT count(*) FROM orchestration_v2_message_search WHERE orchestration_v2_message_search MATCH 'needle'",
                [], |row| row.get::<_, i64>(0)).unwrap()
        };
        apply(&tx, 130).unwrap();
        assert_eq!(count(), 1);
        tx.execute_batch("UPDATE orchestration_v2_projection_threads SET archived_at='now' WHERE thread_id='main'").unwrap();
        assert_eq!(count(), 0);
        message("while-archived", "main");
        assert_eq!(count(), 0);
        tx.execute_batch("UPDATE orchestration_v2_projection_threads SET archived_at=NULL WHERE thread_id='main'").unwrap();
        assert_eq!(count(), 2);
        rebuild(&tx).unwrap();
        assert_eq!(count(), 2);
    }
}
