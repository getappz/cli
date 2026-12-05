use chrono::{DateTime, NaiveDate};
use rusqlite::{OptionalExtension, Transaction, named_params};
use std::collections::{BTreeMap, HashMap};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn millis(value: &str) -> Option<i64> {
    let value = value.trim();
    DateTime::parse_from_rfc3339(value)
        .or_else(|_| DateTime::parse_from_rfc2822(value))
        .ok()
        .map(|t| t.timestamp_millis())
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()?
                .and_hms_opt(0, 0, 0)
                .map(|d| d.and_utc().timestamp_millis())
        })
}

struct Repair {
    settled_at: String,
    cutoff: i64,
    activity: Option<(i64, String)>,
}

fn record(repairs: &mut [Repair], value: Option<&str>) {
    if let Some((value, time)) = value.and_then(|s| millis(s).map(|t| (s, t))) {
        for repair in repairs {
            if time <= repair.cutoff && repair.activity.as_ref().is_none_or(|(old, _)| time > *old)
            {
                repair.activity = Some((time, value.to_owned()));
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    Running,
    Completed,
    Interrupted,
    Error,
}

struct Turn {
    state: State,
    checkpoint: Option<f64>,
}

pub(super) fn apply(tx: &Transaction<'_>) -> Result<()> {
    let [settlements, messages, events, threads, projections, history] =
        include!("../../data/schema/queries_66.rs");
    let mut by_thread = BTreeMap::<String, Vec<Repair>>::new();
    let mut stmt = tx.prepare(settlements)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let settled_at: String = row.get(1)?;
        let cutoff = millis(&settled_at)
            .ok_or_else(|| format!("Invalid legacy settlement date: {settled_at}"))?;
        by_thread.entry(row.get(0)?).or_default().push(Repair {
            settled_at,
            cutoff,
            activity: None,
        });
    }
    let mut messages = tx.prepare(messages)?;
    let mut events = tx.prepare(events)?;
    for (thread_id, mut repairs) in by_thread {
        for index in 0..repairs.len() {
            let created: Option<String> = messages.query_row(
                named_params!{":threadId":thread_id, ":repair_occurredAt":repairs[index].settled_at},|r| r.get(0)
            ).optional()?;
            record(&mut repairs, created.as_deref());
        }
        let mut turns = HashMap::<String, Turn>::new();
        let mut active: Option<String> = None;
        let mut after: i64 = 0;
        loop {
            let mut rows = events.query(
                named_params! {":threadId":thread_id,":afterSequence":after,":pageSize":500},
            )?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                count += 1;
                after = row.get(0)?;
                let event: String = row.get(1)?;
                let turn_id: Option<String> = row.get(3)?;
                let text = |idx| row.get::<_, Option<String>>(idx);
                match event.as_str() {
                    "thread.created" => {
                        turns.clear();
                        active = None;
                    }
                    "thread.turn-start-requested" => record(&mut repairs, text(4)?.as_deref()),
                    "thread.session-set" => {
                        let status = text(9)?;
                        active = if status.as_deref() == Some("running") {
                            text(10)?
                        } else {
                            None
                        };
                        let occurred = text(2)?;
                        let ended = text(11)?
                            .filter(|s| millis(s).is_some())
                            .or(occurred.clone());
                        let state = match status.as_deref() {
                            Some("error") => Some(State::Error),
                            Some("interrupted" | "stopped") => Some(State::Interrupted),
                            Some("idle" | "ready") => Some(State::Completed),
                            _ if active.is_some() => Some(State::Completed),
                            _ => None,
                        };
                        if let Some(state) = state {
                            for (id, turn) in &mut turns {
                                if turn.state == State::Running && Some(id) != active.as_ref() {
                                    turn.state = state;
                                    record(&mut repairs, ended.as_deref());
                                }
                            }
                        }
                        if let Some(id) = &active {
                            match turns.get_mut(id) {
                                None => {
                                    turns.insert(
                                        id.clone(),
                                        Turn {
                                            state: State::Running,
                                            checkpoint: None,
                                        },
                                    );
                                    record(&mut repairs, occurred.as_deref());
                                }
                                Some(t) if t.state == State::Interrupted => {
                                    t.state = State::Running
                                }
                                _ => {}
                            }
                        }
                    }
                    "thread.message-sent" => {
                        let Some(id) = turn_id else { continue };
                        if text(7)?.as_deref() != Some("assistant") {
                            continue;
                        }
                        record(&mut repairs, text(4)?.as_deref());
                        let finished = row.get::<_, Option<f64>>(8)? == Some(0.)
                            && active.as_ref() != Some(&id);
                        let turn = turns.entry(id).or_insert(Turn {
                            state: State::Running,
                            checkpoint: None,
                        });
                        if finished && turn.state == State::Running {
                            record(&mut repairs, text(5)?.as_deref());
                            turn.state = State::Completed;
                        }
                    }
                    "thread.turn-interrupt-requested" => {
                        if let Some(id) = turn_id {
                            record(&mut repairs, text(4)?.as_deref());
                            turns
                                .entry(id)
                                .or_insert(Turn {
                                    state: State::Interrupted,
                                    checkpoint: None,
                                })
                                .state = State::Interrupted;
                        }
                    }
                    "thread.turn-diff-completed" => {
                        if let Some(id) = turn_id {
                            let turn = turns.entry(id.clone()).or_insert(Turn {
                                state: State::Running,
                                checkpoint: None,
                            });
                            if active.as_ref() != Some(&id) && turn.state != State::Interrupted {
                                turn.state = State::Completed;
                            }
                            turn.checkpoint = row.get(12)?;
                        }
                    }
                    "thread.reverted" => {
                        let count = row.get::<_, Option<f64>>(13)?.unwrap_or(0.);
                        turns.retain(|_, t| t.checkpoint.is_some_and(|c| c <= count));
                    }
                    _ => {}
                }
            }
            if count < 500 {
                break;
            }
        }
        for r in repairs {
            let activity = r.activity.map(|(_, date)| date);
            for sql in [threads, projections, history] {
                tx.execute(sql,named_params!{":repair_activityAt":activity,":threadId":thread_id,":repair_occurredAt":r.settled_at})?;
            }
        }
    }
    Ok(())
}
