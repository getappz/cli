//! Node's `withWorkspaceLease`, and the folders this server's provider processes run in.

use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
};

static HELD: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static FREED: Condvar = Condvar::new();
static LIVE: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Exclusive use of one folder, keyed by its path as Node keys it. Not reentrant.
pub(crate) struct Lease(PathBuf);

pub(crate) fn acquire(cwd: &Path) -> Lease {
    let key = std::path::absolute(cwd).unwrap_or_else(|_| cwd.into());
    let mut held = FREED
        .wait_while(HELD.lock().unwrap(), |held| held.contains(&key))
        .unwrap();
    held.insert(key.clone());
    Lease(key)
}

impl Drop for Lease {
    fn drop(&mut self) {
        HELD.lock().unwrap().remove(&self.0);
        FREED.notify_all();
    }
}

/// Counts a provider process as running in its folder until dropped.
pub(crate) struct Live(PathBuf);

pub(crate) fn record(cwd: &Path) -> Live {
    LIVE.lock().unwrap().push(cwd.into());
    Live(cwd.into())
}

/// Records a provider that is starting, once nothing else holds its folder.
pub(crate) fn start(cwd: &Path) -> Live {
    let _lease = acquire(cwd);
    record(cwd)
}

pub(crate) fn any_live(matches: impl Fn(&Path) -> bool) -> bool {
    // Cloned so `matches`, which reads the disk, runs unlocked.
    let live = LIVE.lock().unwrap().clone();
    live.iter().any(|cwd| matches(cwd))
}

impl Drop for Live {
    fn drop(&mut self) {
        let mut live = LIVE.lock().unwrap();
        if let Some(at) = live.iter().position(|cwd| *cwd == self.0) {
            live.swap_remove(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn a_leased_folder_holds_off_a_provider_start() {
        let temp = tempfile::tempdir().unwrap();
        let (tree, other) = (temp.path().join("tree"), temp.path().join("other"));
        let lease = acquire(&tree);
        // Another folder is never held up.
        drop(start(&other));
        let (started, wait) = mpsc::channel();
        let starting = thread::spawn({
            let tree = tree.clone();
            move || started.send(start(&tree)).unwrap()
        });
        assert!(wait.recv_timeout(Duration::from_millis(200)).is_err());
        assert!(!any_live(|cwd| cwd == tree));
        drop(lease);
        let live = wait.recv_timeout(Duration::from_secs(10)).unwrap();
        starting.join().unwrap();
        assert!(any_live(|cwd| cwd == tree));
        // The lease covers startup only.
        drop(acquire(&tree));
        drop(live);
        assert!(!any_live(|cwd| cwd == tree));
    }

    #[test]
    fn a_folder_stays_live_until_its_last_process_ends() {
        let temp = tempfile::tempdir().unwrap();
        let tree = temp.path().join("tree");
        let (first, second) = (record(&tree), record(&tree));
        drop(first);
        assert!(any_live(|cwd| cwd == tree));
        drop(second);
        assert!(!any_live(|cwd| cwd == tree));
    }
}
