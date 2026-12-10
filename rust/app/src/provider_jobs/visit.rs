use super::*;
use chrono::{DateTime, SecondsFormat, Utc};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

pub(super) fn dispatch(dir: &Path, input: &Value, authorized: impl Fn() -> bool) -> Result<Value> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Visit {
        command_id: String,
        thread_id: String,
        visited_at: String,
        #[serde(default)]
        opened: bool,
        search_query: Option<String>,
    }
    let visit: Visit = serde_json::from_value(input.clone())?;
    if !valid_browser_id(&visit.thread_id) || !valid_browser_id(&visit.command_id) {
        return Err("Invalid thread or command id".into());
    }
    let instant = DateTime::parse_from_rfc3339(&visit.visited_at)?;
    if input.get("searchQuery").is_some_and(Value::is_null)
        || visit
            .search_query
            .as_ref()
            .is_some_and(|s| s.encode_utf16().count() > 200)
    {
        return Err("Invalid search query".into());
    }
    let mut db = open(dir)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !authorized() {
        return Err("Missing orchestration permission".into());
    }
    let key = browser_request_key(false, &visit.command_id)?;
    if let Some(result) = request_receipt(&tx, &key, input)? {
        return Ok(result);
    }
    let thread = &visit.thread_id;
    let receipt = tx
        .query_row(
            "SELECT aggregate_kind, aggregate_id, status, result_sequence, error
         FROM orchestration_command_receipts WHERE command_id=?1",
            [&visit.command_id],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    if let Some((kind, target, status, sequence, error)) = receipt {
        if kind != "thread" || &target != thread {
            return Err("Command id was already used for another target".into());
        }
        if status != "accepted" {
            return Err(error
                .unwrap_or_else(|| "Previously rejected.".into())
                .into());
        }
        return Ok(json!({"sequence":sequence}));
    }
    let (mut projection, provider): (Value, String) = tx.query_row(
        "SELECT payload_json, coalesce(provider_instance_id, default_provider)
         FROM orchestration_v2_projection_threads WHERE thread_id=?1 AND deleted_at IS NULL",
        [thread],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let previous = projection["lastVisitedAt"]
        .as_str()
        .map(DateTime::parse_from_rfc3339)
        .transpose()?;
    let forward = previous.is_none_or(|old| instant.timestamp_millis() > old.timestamp_millis());
    let at = DateTime::<Utc>::from(std::time::SystemTime::now());
    let occurred = at.to_rfc3339_opts(SecondsFormat::Millis, true);
    if forward || visit.opened {
        if forward {
            projection["lastVisitedAt"] = instant
                .with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Millis, true)
                .into();
        }
        let mut payload = json!({"lastVisitedAt":projection["lastVisitedAt"]});
        if visit.opened {
            let opens = record_open(
                &projection["opens"],
                at.timestamp_millis(),
                visit.search_query.as_deref(),
            );
            payload["opens"] = opens.clone();
            projection["opens"] = opens;
        }
        tx.execute(
            "UPDATE orchestration_v2_projection_threads SET payload_json=?2 WHERE thread_id=?1",
            params![thread, projection.to_string()],
        )?;
        let metadata = json!({"providerInstanceId":provider});
        tx.execute("INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,command_id,correlation_id,actor_kind,payload_json,metadata_json,application_event_version)
            SELECT ?1,'thread',?2,coalesce(max(stream_version)+1,0),'thread.visit-recorded',?3,?4,?4,'server',?5,?6,2 FROM orchestration_events WHERE aggregate_kind='thread' AND stream_id=?2",
            params![id(),thread,occurred,visit.command_id,payload.to_string(),metadata.to_string()])?;
    }
    let result = command_result(&tx, thread)?;
    tx.execute("INSERT INTO orchestration_command_receipts(command_id,aggregate_kind,aggregate_id,command_type,accepted_at,result_sequence,status)
        VALUES(?1,'thread',?2,'thread.visit',?3,?4,'accepted')",
        params![visit.command_id,thread,occurred,result["sequence"].as_i64()])?;
    save_receipt(&tx, &key, input, &result)?;
    tx.commit()?;
    if forward || visit.opened {
        publish_projection(thread);
    }
    Ok(result)
}

fn picked_query(query: &str) -> String {
    let space = |c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}');
    let query = query
        .trim_matches(|c| space(c) || matches!(c, '"' | '\'' | '\x60' | '“' | '”' | '‘' | '’'));
    let folded: String = query
        .nfc()
        .map(|c| {
            // The palette preserves UTF-16 offsets: expansions and supplementary characters stay intact.
            if c.is_ascii() || c.len_utf16() == 2 {
                return c;
            }
            let mut folded = std::iter::once(c)
                .nfkd()
                .filter(|c| !is_combining_mark(*c))
                .flat_map(char::to_lowercase);
            let Some(single) = folded.next() else {
                return c;
            };
            if single.len_utf16() != 1 || folded.next().is_some() {
                return c;
            }
            match single {
                'ς' => 'σ',
                '‘' | '’' => '\'',
                'ł' => 'l',
                'ø' => 'o',
                'đ' | 'ð' => 'd',
                'ħ' => 'h',
                'ı' => 'i',
                other => other,
            }
        })
        .collect();
    let words = folded
        .to_lowercase()
        .split(space)
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut units = 0;
    let cut: String = words
        .chars()
        .take_while(|c| {
            units += c.len_utf16();
            units <= 32
        })
        .collect();
    cut.trim_matches(space).to_owned()
}

fn record_open(previous: &Value, at: i64, query: Option<&str>) -> Value {
    const DAY: i64 = 86_400_000;
    let old_open = previous["openedAt"].as_i64();
    let last = previous["scoredAt"].as_i64().or(old_open);
    let opened = old_open.unwrap_or(at).max(at);
    let pick = picked_query(query.unwrap_or(""));
    let earlier = previous["picks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            entry["at"]
                .as_i64()
                .is_some_and(|t| at.saturating_sub(t) <= 21 * DAY)
        });
    let picks: Vec<Value> = if pick.is_empty() {
        earlier.cloned().collect()
    } else {
        std::iter::once(json!({"query":pick,"at":at}))
            .chain(earlier.filter(|entry| entry["query"] != pick).cloned())
            .take(3)
            .collect()
    };
    let old_score = previous["score"].as_f64().unwrap_or_default();
    let (score, scored) = match last {
        Some(t) if at.saturating_sub(t) < 600_000 => (old_score, t),
        Some(t) => (
            old_score * 2f64.powf(-(at.saturating_sub(t) as f64) / (14 * DAY) as f64) + 1.0,
            at,
        ),
        None => (1.0, at),
    };
    let mut result = json!({"openedAt":opened,"score":score,"picks":picks});
    if scored != opened {
        result["scoredAt"] = scored.into();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeat_open_keeps_score_and_updates_search_pick() {
        let first = record_open(&Value::Null, 1000, Some("  Fix  RPC  "));
        let next = record_open(&first, 2000, Some("fix rpc"));
        assert_eq!(
            next,
            json!({"openedAt":2000,"scoredAt":1000,"score":1.0,"picks":[{"at":2000,"query":"fix rpc"}]})
        );
    }

    #[test]
    fn picks_match_palette_folding_and_utf16_limit() {
        assert_eq!(
            picked_query(" \u{feff}“Cafe\u{301}\tŁÓDŹ　Ø ı Œ ﬃ ς ‘test’!” "),
            "cafe lodz o i œ ﬃ σ 'test'!"
        );
        assert_eq!(picked_query("ＷＯＲＤ\u{85}X"), "word\u{85}x");
        assert_eq!(
            picked_query(&format!("{}🐈", "x".repeat(31))),
            "x".repeat(31)
        );
        assert_eq!(
            picked_query(&format!("{}🐈x", "x".repeat(30))),
            format!("{}🐈", "x".repeat(30))
        );
        assert_eq!(picked_query("க்"), "க்");
    }

    #[test]
    fn browser_visits_commit_and_replay_against_the_migrated_store() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        crate::serve::bootstrap(dir).unwrap();
        let _workers = prepare(dir, None)?;
        let mut db = open(dir)?;
        let created = "2026-01-01T00:00:00.000Z";
        let tx = db.transaction()?;
        projection::create_thread(
            &tx,
            "thread",
            "project",
            "Example",
            &json!({"instanceId":"codex","model":"test"}),
            "codex",
            "auto",
            "default",
            "web",
            None,
            (None, None),
            None,
            None,
            created,
        )?;
        tx.commit()?;
        let call = |input: &Value, allowed| dispatch_browser_command(dir, input, || allowed);
        let projection = || {
            db.query_row("SELECT payload_json FROM orchestration_v2_projection_threads WHERE thread_id='thread'", [], |row| row.get::<_,Value>(0))
        };
        let events = || {
            db.query_row("SELECT count(*) FROM orchestration_events WHERE event_type='thread.visit-recorded'", [], |row| row.get::<_,i64>(0))
        };
        let mut input = json!({"type":"thread.visit","commandId":"visit","threadId":"thread","visitedAt":"2026-02-03T05:00:00+05:00","opened":true,"searchQuery":"“Café”"});
        assert!(call(&input, false).is_err());
        assert_eq!(events()?, 0);
        assert_eq!(projection()?["lastVisitedAt"], Value::Null);
        let result = call(&input, true)?;
        assert_eq!(call(&input, true)?, result);
        assert!(call(&input, false).is_err());
        let thread = projection()?;
        assert_eq!(thread["lastVisitedAt"], "2026-02-03T00:00:00.000Z");
        assert_eq!(thread["updatedAt"], created);
        assert_eq!(thread["opens"]["picks"][0]["query"], "cafe");
        let (sequence, occurred, payload, metadata) = db.query_row(
            "SELECT sequence,occurred_at,payload_json,metadata_json FROM orchestration_events
             WHERE aggregate_kind='thread' AND stream_id='thread' AND stream_version=1 AND event_type='thread.visit-recorded'
               AND command_id='visit' AND correlation_id='visit' AND actor_kind='server' AND application_event_version=2",
            [], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,String>(1)?,row.get::<_,Value>(2)?,row.get::<_,Value>(3)?)))?;
        assert_eq!(result, json!({"sequence":sequence}));
        assert_eq!(
            payload,
            json!({"lastVisitedAt":thread["lastVisitedAt"],"opens":thread["opens"]})
        );
        assert_eq!(metadata, json!({"providerInstanceId":"codex"}));
        assert_eq!(
            DateTime::parse_from_rfc3339(&occurred)?.timestamp_millis(),
            thread["opens"]["openedAt"].as_i64().unwrap()
        );
        input["opened"] = false.into();
        input["visitedAt"] = created.into();
        assert!(call(&input, true).is_err());
        input["commandId"] = "stale".into();
        assert_eq!(call(&input, true)?, result);
        assert_eq!(projection()?, thread);
        assert_eq!(events()?, 1);
        input["commandId"] = "reopened".into();
        input["opened"] = true.into();
        input["searchQuery"] = "Next".into();
        let reopened = call(&input, true)?;
        assert!(reopened["sequence"].as_i64().unwrap() > sequence);
        assert_eq!(projection()?["lastVisitedAt"], thread["lastVisitedAt"]);
        assert_eq!(projection()?["opens"]["picks"][0]["query"], "next");
        // A receipt written by the TypeScript server has no native receipt alongside it.
        db.execute("DELETE FROM native_provider_receipts", [])?;
        assert_eq!(call(&input, true)?, reopened);
        input["threadId"] = "different".into();
        assert!(call(&input, true).is_err());
        input["threadId"] = "thread".into();
        db.execute("UPDATE orchestration_command_receipts SET status='rejected', error='rejected by server' WHERE command_id='reopened'", [])?;
        assert_eq!(
            call(&input, true).unwrap_err().to_string(),
            "rejected by server"
        );
        assert_eq!(events()?, 2);
        Ok(())
    }
}
