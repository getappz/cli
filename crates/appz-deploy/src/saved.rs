//! Last live reply of each read-only listing, kept beside `auth.json` so it can
//! be shown before the network answers, or when it doesn't.
//!
//! A saved copy never stands in for a live answer on its own: callers opt in
//! through [`replay`], and they show its age. Only requests sent with [`call`]
//! are kept, and only if the API's `Cache-Control` allows it. Never use it for replies that carry secrets (`get-session`, env
//! values, webhook secrets).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

/// Oldest entries beyond this are dropped when a new one is written.
const MAX_ENTRIES: usize = 200;
/// Its mtime is the last time this machine changed something through the API.
const CHANGED: &str = "changed";

static REPLAYING: AtomicBool = AtomicBool::new(false);
static UNREACHABLE: AtomicBool = AtomicBool::new(false);
static OLDEST: Mutex<Option<SystemTime>> = Mutex::new(None);

fn dir() -> Option<PathBuf> {
    // Unit tests mock the API: never write into the developer's home.
    if cfg!(test) && std::env::var_os("APPZ_VAULT_HOME_OVERRIDE").is_none() {
        return None;
    }
    Some(crate::auth_file_path().with_file_name("saved"))
}

/// One file per account, team and query. `None`: not worth keeping, because
/// relative times and page cursors make a new URL on every run.
fn entry(dir: &Path, req: &ureq::Request) -> Option<PathBuf> {
    let url = req.url();
    if ["since=", "until=", "cursor="]
        .iter()
        .any(|p| url.contains(p))
    {
        return None;
    }
    let key = format!("{}\n{url}", req.header("Authorization").unwrap_or(""));
    Some(dir.join(format!("{}.json", blake3::hash(key.as_bytes()).to_hex())))
}

/// Send a read-only request and keep its reply; during [`replay`], answer from
/// the kept reply instead and never touch the network.
#[allow(clippy::result_large_err)] // ureq's own error type
pub fn call(req: ureq::Request) -> Result<ureq::Response, ureq::Error> {
    let path = dir().and_then(|d| entry(&d, &req));
    if REPLAYING.load(Ordering::SeqCst) {
        return match path.and_then(|p| read(&p)) {
            Some((body, at)) => {
                let mut oldest = OLDEST.lock().unwrap();
                *oldest = Some(oldest.map_or(at, |o| o.min(at)));
                ureq::Response::new(200, "OK", &body)
            }
            None => Err(ureq::Error::Status(
                504,
                ureq::Response::new(504, "No saved copy", "")?,
            )),
        };
    }
    let started = SystemTime::now();
    let resp = match req.call() {
        Ok(r) => r,
        Err(e) => {
            UNREACHABLE.store(matches!(e, ureq::Error::Transport(_)), Ordering::SeqCst);
            // Access was revoked or the resource is gone: so is its copy.
            if let (ureq::Error::Status(401 | 403 | 404, _), Some(p)) = (&e, &path) {
                let _ = std::fs::remove_file(p);
            }
            return Err(e);
        }
    };
    let Some(path) = path.filter(|_| resp.status() == 200 && std::env::var_os("CI").is_none())
    else {
        return Ok(resp);
    };
    if !may_keep(resp.header("Cache-Control")) {
        let _ = std::fs::remove_file(path);
        return Ok(resp);
    }
    let mut body = Vec::new();
    if let Err(e) = std::io::Read::read_to_end(&mut resp.into_reader(), &mut body) {
        UNREACHABLE.store(true, Ordering::SeqCst);
        return Err(e.into());
    }
    let body = String::from_utf8_lossy(&body);
    // A captive portal answers 200 with HTML.
    if serde_json::from_str::<serde::de::IgnoredAny>(&body).is_ok() {
        let _ = write(&path, &body, started);
    }
    ureq::Response::new(200, "OK", &body)
}

/// The API marks replies that must not be written down with `no-store`.
fn may_keep(cache_control: Option<&str>) -> bool {
    !cache_control.is_some_and(|v| {
        v.split(',')
            .any(|d| d.trim().eq_ignore_ascii_case("no-store"))
    })
}

fn read(path: &Path) -> Option<(String, SystemTime)> {
    let body = std::fs::read_to_string(path).ok()?;
    Some((body, path.metadata().ok()?.modified().ok()?))
}

fn create(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// `at` is when the request began: a change made while it was in flight may be
/// missing from the reply, so it must count as older than that change.
///
/// Atomic, so a concurrent `appz` never reads half a reply. Temp files are
/// created owner-only on Unix and keep that mode when renamed.
fn write(path: &Path, body: &str, at: SystemTime) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    create(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut tmp, body.as_bytes())?;
    tmp.as_file().set_modified(at)?;
    tmp.persist(path).map_err(|e| e.error)?;
    prune(dir, MAX_ENTRIES)
}

fn prune(dir: &Path, max: usize) -> std::io::Result<()> {
    let mut files: Vec<_> = std::fs::read_dir(dir)?
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .collect();
    if files.len() > max {
        files.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
        for old in &files[..files.len() - max] {
            let _ = std::fs::remove_file(old.path());
        }
    }
    Ok(())
}

/// Run `f` with every [`call`] answered from saved copies. Returns its result
/// and the age of the oldest copy used, or `None` if any copy was missing.
pub fn replay<T, E>(f: impl FnOnce() -> Result<T, E>) -> Option<(T, SystemTime)> {
    *OLDEST.lock().unwrap() = None;
    REPLAYING.store(true, Ordering::SeqCst);
    let out = f();
    REPLAYING.store(false, Ordering::SeqCst);
    out.ok().zip(*OLDEST.lock().unwrap())
}

/// Whether the last failed [`call`] got no answer at all (as opposed to being
/// refused by the API).
pub fn unreachable() -> bool {
    UNREACHABLE.load(Ordering::SeqCst)
}

/// Note a change made from this machine, so copies from before it are not
/// shown: your own deploy or delete must not appear undone for a moment.
pub(crate) fn note_change() {
    if let Some(d) = dir().filter(|d| d.is_dir()) {
        let _ = std::fs::write(d.join(CHANGED), b"");
    }
}

/// Whether a copy saved at `at` is older than the last change made here.
pub fn predates_change(at: SystemTime) -> bool {
    dir()
        .and_then(|d| d.join(CHANGED).metadata().ok()?.modified().ok())
        .is_some_and(|changed| at <= changed)
}

/// Forget everything (login and logout).
pub(crate) fn clear() {
    if let Some(d) = dir() {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn get(url: &str, token: &str) -> ureq::Request {
        ureq::get(url).set("Authorization", &format!("Bearer {token}"))
    }

    #[test]
    fn entries_are_separate_per_account_team_and_query() {
        let d = Path::new("saved");
        let base = "https://api.test/v0/projects";
        let of = |u: &str, t| entry(d, &get(u, t)).unwrap();
        let a = of(base, "t1");
        assert_eq!(a, of(base, "t1"));
        assert_ne!(a, of(base, "t2"), "another account");
        assert_ne!(a, of(&format!("{base}?teamId=x"), "t1"), "another team");
        assert!(!a.to_string_lossy().contains("t1"), "no token in the name");
        for q in ["since=1", "until=1", "cursor=c"] {
            assert_eq!(entry(d, &get(&format!("{base}?{q}"), "t1")), None);
        }
    }

    #[test]
    fn no_store_replies_are_not_kept() {
        assert!(may_keep(None));
        assert!(may_keep(Some("private, no-cache")));
        assert!(!may_keep(Some("private, no-store")));
        assert!(!may_keep(Some("No-Store")));
    }

    #[test]
    fn a_copy_is_as_old_as_its_request() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("a.json");
        let at = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000);
        write(&path, "[]", at).unwrap();
        assert_eq!(read(&path), Some(("[]".to_string(), at)));
    }

    #[test]
    fn prune_drops_the_oldest() {
        let d = tempfile::tempdir().unwrap();
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            let f = std::fs::File::create(d.path().join(format!("{name}.json"))).unwrap();
            f.set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(i as u64 + 1))
                .unwrap();
        }
        std::fs::write(d.path().join(CHANGED), b"").unwrap();
        prune(d.path(), 2).unwrap();
        assert!(!d.path().join("a.json").exists());
        assert!(d.path().join("b.json").exists() && d.path().join("c.json").exists());
        assert!(d.path().join(CHANGED).exists());
    }
}
