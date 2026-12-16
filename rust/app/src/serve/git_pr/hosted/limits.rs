//! What Node's Bitbucket and Cursor Origin clients keep between lookups.

use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    sync::{Condvar, Mutex, MutexGuard, PoisonError, TryLockError},
    time::{Duration, Instant},
};

/// A reply that was not a 2xx with JSON; `status` is 0 when none arrived.
#[derive(Debug, Default)]
pub(super) struct Refused {
    pub status: u16,
    pub retry_after: Option<String>,
    pub detail: String,
}

const SLOTS: u8 = 4;
const COOLDOWN: Duration = Duration::from_secs(30);
const MAX_COOLDOWN: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
struct Pause {
    running: u8,
    until: Option<Instant>,
    /// 429s in a row, and a count that tells a request whether one landed while it was out.
    attempt: u32,
    generation: u64,
}

/// Four requests at once, and a pause for every one of them after a 429. Every lookup here is a
/// background read, so a paused one fails at once.
pub(super) struct Throttle {
    pause: Mutex<Pause>,
    freed: Condvar,
}

fn retry_in(header: &str) -> Option<Duration> {
    let header = header.trim();
    if header.bytes().all(|byte| byte.is_ascii_digit()) {
        return header.parse().ok().map(Duration::from_secs);
    }
    let at = DateTime::parse_from_rfc2822(header).ok()?;
    (at.with_timezone(&Utc) - Utc::now()).to_std().ok()
}

impl Throttle {
    pub(super) const fn new() -> Self {
        Self {
            pause: Mutex::new(Pause {
                running: 0,
                until: None,
                attempt: 0,
                generation: 0,
            }),
            freed: Condvar::new(),
        }
    }

    fn pause(&self) -> MutexGuard<'_, Pause> {
        self.pause.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn run(
        &self,
        cancelled: &dyn Fn() -> bool,
        send: impl FnOnce() -> Result<Value, Refused>,
    ) -> Result<Value, String> {
        let mut pause = self.pause();
        while pause.running >= SLOTS {
            if cancelled() {
                return Err("git command canceled".into());
            }
            pause = self
                .freed
                .wait_timeout(pause, Duration::from_millis(10))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        if cancelled() {
            return Err("git command canceled".into());
        }
        if pause.until.is_some_and(|until| until > Instant::now()) {
            return Err("Bitbucket requests are paused until the rate limit resets.".into());
        }
        pause.running += 1;
        let lease = pause.generation;
        drop(pause);
        let answer = send();
        let mut pause = self.pause();
        pause.running -= 1;
        let now = Instant::now();
        let until = pause.until.filter(|until| *until > now);
        match &answer {
            Err(refused) if refused.status == 429 => {
                let asked = refused
                    .retry_after
                    .as_deref()
                    .and_then(retry_in)
                    .filter(|wait| !wait.is_zero())
                    .and_then(|wait| now.checked_add(wait));
                if pause.generation > lease {
                    // Another 429 already counted this burst; only a later time moves it.
                    pause.until = pause.until.max(asked);
                } else {
                    pause.attempt += 1;
                    let doubled =
                        COOLDOWN.saturating_mul(1 << pause.attempt.saturating_sub(1).min(10));
                    pause.until = until.max(asked.or(Some(now + doubled.min(MAX_COOLDOWN))));
                    pause.generation = lease + 1;
                }
            }
            Ok(_) if pause.generation == lease && until.is_none() => {
                pause.attempt = 0;
                pause.until = None;
            }
            _ => {}
        }
        drop(pause);
        self.freed.notify_all();
        answer.map_err(|refused| refused.detail)
    }
}

const SESSION: Duration = Duration::from_secs(5 * 60);
/// A failed read is shared this long, so a burst while signed out spawns one CLI.
const SIGNED_OUT: Duration = Duration::from_secs(10);

type Token = Result<String, String>;

/// The `origin` CLI's token: held for five minutes, and read again once when it is refused.
pub(super) struct Session(Mutex<Option<(Instant, Token)>>);

impl Session {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    fn held(
        &self,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<MutexGuard<'_, Option<(Instant, Token)>>, String> {
        loop {
            if cancelled() {
                return Err("git command canceled".into());
            }
            match self.0.try_lock() {
                Ok(held) => return Ok(held),
                Err(TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn token(&self, read: &dyn Fn() -> Token, cancelled: &dyn Fn() -> bool) -> Token {
        let mut held = self.held(cancelled)?;
        if let Some((at, token)) = held.as_ref()
            && at.elapsed() < if token.is_ok() { SESSION } else { SIGNED_OUT }
        {
            return token.clone();
        }
        let token = read();
        if cancelled() {
            return Err("git command canceled".into());
        }
        *held = Some((Instant::now(), token.clone()));
        token
    }

    pub(super) fn get(
        &self,
        read: &dyn Fn() -> Token,
        cancelled: &dyn Fn() -> bool,
        send: impl Fn(&str) -> Result<Value, Refused>,
    ) -> Result<Value, String> {
        let token = self.token(read, cancelled)?;
        let answer = match send(&token) {
            Err(refused) if refused.status == 401 => {
                let mut held = self.held(cancelled)?;
                // A late 401 must not discard another request's fresh token.
                if matches!(held.as_ref(), Some((_, Ok(held))) if *held == token) {
                    *held = None;
                }
                drop(held);
                send(&self.token(read, cancelled)?)
            }
            answer => answer,
        };
        answer.map_err(|refused| refused.detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{cell::Cell, sync::mpsc};

    fn refused(status: u16, retry_after: Option<&str>) -> Result<Value, Refused> {
        Err(Refused {
            status,
            retry_after: retry_after.map(str::to_owned),
            detail: format!("HTTP {status}"),
        })
    }

    #[test]
    fn a_waiting_slot_can_cancel_without_changing_throttle_state() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let throttle = Throttle::new();
        throttle.pause().running = SLOTS;
        let canceled = AtomicBool::new(false);
        let (started, waiting) = mpsc::channel();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                throttle.run(
                    &|| {
                        started.send(()).unwrap();
                        canceled.load(Ordering::Acquire)
                    },
                    || panic!("canceled reader acquired a slot"),
                )
            });
            waiting.recv().unwrap();
            canceled.store(true, Ordering::Release);
            assert_eq!(worker.join().unwrap(), Err("git command canceled".into()));
        });
        let pause = throttle.pause();
        assert_eq!(pause.running, SLOTS);
        assert_eq!(pause.attempt, 0);
        assert!(pause.until.is_none());
    }

    #[test]
    fn a_429_pauses_every_later_request() {
        let throttle = Throttle::new();
        assert_eq!(
            throttle.run(&|| false, || refused(429, Some("60"))),
            Err("HTTP 429".into())
        );
        let sent = Cell::new(false);
        let answer = throttle.run(&|| false, || {
            sent.set(true);
            Ok(json!(1))
        });
        assert!(answer.unwrap_err().contains("paused"));
        assert!(!sent.get());
    }

    #[test]
    fn a_fifth_request_waits_for_a_slot() {
        let throttle = Throttle::new();
        let (started, starts) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let released = Mutex::new(released);
        std::thread::scope(|scope| {
            for _ in 0..5 {
                let (started, released, throttle) = (started.clone(), &released, &throttle);
                scope.spawn(move || {
                    throttle.run(&|| false, || {
                        started.send(()).unwrap();
                        released.lock().unwrap().recv().unwrap();
                        Ok(json!(1))
                    })
                });
            }
            for _ in 0..4 {
                starts.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            let fifth = starts.recv_timeout(Duration::from_millis(200));
            for _ in 0..5 {
                release.send(()).unwrap();
            }
            assert!(fifth.is_err());
        });
    }

    #[test]
    fn interrupted_session_reads_and_lock_waits_are_neutral() {
        let session = Session::new();
        let canceled = Cell::new(false);
        let read = || {
            canceled.set(true);
            Err("interrupted".into())
        };
        assert_eq!(
            session.token(&read, &|| canceled.get()),
            Err("git command canceled".into())
        );
        assert!(session.0.lock().unwrap().is_none());
        assert_eq!(
            session.token(&|| Ok("fresh".into()), &|| false),
            Ok("fresh".into())
        );

        let held = session.0.lock().unwrap();
        let probes = Cell::new(0);
        assert_eq!(
            session.token(&|| panic!("must not read while locked"), &|| {
                probes.set(probes.get() + 1);
                probes.get() > 1
            }),
            Err("git command canceled".into())
        );
        assert_eq!(held.as_ref().unwrap().1, Ok("fresh".into()));
    }

    #[test]
    fn a_refused_token_is_read_again_once_and_then_held() {
        let session = Session::new();
        let reads = Cell::new(0);
        let read = || {
            reads.set(reads.get() + 1);
            Ok(format!("token{}", reads.get()))
        };
        let send = |token: &str| {
            if token == "token1" {
                refused(401, None)
            } else {
                Ok(json!(token))
            }
        };
        assert_eq!(session.get(&read, &|| false, send), Ok(json!("token2")));
        assert_eq!(session.get(&read, &|| false, send), Ok(json!("token2")));
        assert_eq!(reads.get(), 2);
    }
}
