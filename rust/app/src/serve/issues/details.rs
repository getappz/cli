//! Node's detail cache in `issue/IssueService.ts`: one issue as one tracker account sees it,
//! shared between readers for 30 s.
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(30);
const CAPACITY: usize = 512;

#[derive(Default)]
struct Details {
    read: HashMap<String, (Instant, Value)>,
    /// Counts writes, so a read that began before one is not kept.
    written: u64,
}

static DETAILS: LazyLock<Mutex<Details>> = LazyLock::new(Default::default);

fn details() -> MutexGuard<'static, Details> {
    DETAILS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The answer read within the last 30 s, else `load`'s. `refresh` reads the tracker again.
pub(super) fn read(
    key: &str,
    refresh: bool,
    now: Instant,
    load: impl FnOnce() -> Result<Value, Value>,
) -> Result<Value, Value> {
    let fresh = |at: Instant| now.saturating_duration_since(at) < TTL;
    let written = {
        let mut details = details();
        if refresh {
            details.read.remove(key);
        }
        if let Some((at, found)) = details.read.get(key)
            && fresh(*at)
        {
            return Ok(found.clone());
        }
        details.written
    };
    let found = load()?;
    let mut details = details();
    if details.written == written {
        if details.read.len() >= CAPACITY {
            details.read.retain(|_, (at, _)| fresh(*at));
        }
        if details.read.len() >= CAPACITY {
            let oldest = details.read.iter().min_by_key(|(_, (at, _))| *at);
            if let Some(oldest) = oldest.map(|(key, _)| key.clone()) {
                details.read.remove(&oldest);
            }
        }
        details.read.insert(key.to_owned(), (now, found.clone()));
    }
    Ok(found)
}

/// After a write, the next read must see it.
pub(super) fn forget(key: &str) {
    let mut details = details();
    details.read.remove(key);
    details.written += 1;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    /// A write anywhere discards reads in flight, so these tests take turns.
    static TURN: Mutex<()> = Mutex::new(());

    #[test]
    fn a_read_is_shared_for_thirty_seconds_unless_refreshed_or_written() {
        let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        let start = Instant::now();
        let at = |key: &str, refresh: bool, seconds: u64, answer: u64| {
            let now = start + Duration::from_secs(seconds);
            read(key, refresh, now, || Ok(json!(answer))).unwrap()
        };
        assert_eq!(at("shared", false, 0, 1), 1);
        assert_eq!(at("shared", false, 29, 2), 1);
        assert_eq!(at("shared", false, 30, 3), 3);
        assert_eq!(at("shared", true, 31, 4), 4);
        forget("shared");
        assert_eq!(at("shared", false, 32, 5), 5);
    }

    #[test]
    fn a_failure_or_a_read_a_write_overtook_is_not_kept() {
        let _turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        assert!(read("failed", false, now, || Err(json!("no"))).is_err());
        assert_eq!(read("failed", false, now, || Ok(json!(1))).unwrap(), 1);
        let overtaken = read("overtaken", false, now, || {
            forget("overtaken");
            Ok(json!("old"))
        });
        assert_eq!(overtaken.unwrap(), "old");
        let next = read("overtaken", false, now, || Ok(json!("new")));
        assert_eq!(next.unwrap(), "new");
    }
}
