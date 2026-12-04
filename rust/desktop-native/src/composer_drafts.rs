use craft_settings::{DiskFiles, Location, Portable, Probe, SettingsFiles, paths};
use eframe::egui;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const DEBOUNCE: Duration = Duration::from_millis(350);
const SAVE_ERROR: &str = "Composer drafts could not be saved on this device.";

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub enum Target {
    Project(String),
    Thread { project: String, thread: String },
}

type Records = BTreeMap<Target, Value>;

#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    drafts: Vec<(Target, Value)>,
}

fn read(path: &Path) -> io::Result<Records> {
    let Some(bytes) = DiskFiles.read_bytes(path)? else {
        return Ok(Records::new());
    };
    let document: Document = serde_json::from_slice(&bytes)?;
    if document.version != 1 {
        return Err(io::Error::other("unsupported draft format"));
    }
    Ok(document.drafts.into_iter().collect())
}

#[derive(Default)]
struct Store {
    path: Option<PathBuf>,
    records: Records,
    // The pre-edit value fences an acknowledgement against a newer edit in another window.
    originals: BTreeMap<Target, Option<Value>>,
    due: Option<Instant>,
    error: bool,
    ctx: Option<egui::Context>,
}

impl Store {
    fn flush(&mut self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if self.originals.is_empty() {
            return Ok(());
        }
        DiskFiles.create_dir(path.parent().expect("draft directory"))?;
        let _guard = DiskFiles
            .lock(path)
            .ok_or_else(|| io::Error::other("draft file is locked"))?;
        let mut records = read(path)?;
        for (key, original) in &self.originals {
            if let Some(value) = self.records.get(key) {
                records.insert(key.clone(), value.clone());
            } else if records.get(key) == original.as_ref() {
                records.remove(key);
            }
        }
        let document = Document {
            version: 1,
            drafts: records.into_iter().collect(),
        };
        let text = serde_json::to_string(&document)?;
        // Stay within the read limit of Craft's settings filesystem.
        if text.len() as u64 > craft_settings::store::MAX_CONFIG_BYTES {
            return Err(io::Error::other("draft storage is full"));
        }
        DiskFiles.write(path, &text)?;
        self.originals.clear();
        self.due = None;
        Ok(())
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

#[derive(Clone, Default)]
pub struct Drafts(Arc<Mutex<Store>>);

impl Drafts {
    pub fn open(location: &Location, scope: &str, ctx: &egui::Context) -> Self {
        if scope.len() != 64
            || !scope
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        {
            return Self::default();
        }
        let path = paths::resolve(
            "t3-desktop-native",
            &Portable::DEFAULT,
            location,
            &Probe::default(),
        )
        .dir
        .map(|dir| dir.join("composer-drafts").join(format!("{scope}.json")));
        let loaded = path
            .as_ref()
            .map_or_else(|| Ok(Records::new()), |p| read(p));
        Self(Arc::new(Mutex::new(Store {
            path,
            error: loaded.is_err(),
            records: loaded.unwrap_or_default(),
            ctx: Some(ctx.clone()),
            due: None,
            originals: BTreeMap::new(),
        })))
    }

    pub fn get(&self, key: &Target) -> Option<Value> {
        self.0.lock().unwrap().records.get(key).cloned()
    }

    pub fn put(&self, key: Target, value: Option<Value>) {
        let mut store = self.0.lock().unwrap();
        if store.records.get(&key) == value.as_ref() {
            return;
        }
        if store.path.is_some() {
            let original = store.records.get(&key).cloned();
            store.originals.entry(key.clone()).or_insert(original);
            store.due = Some(Instant::now() + DEBOUNCE);
            if let Some(ctx) = &store.ctx {
                ctx.request_repaint_after(DEBOUNCE);
            }
        }
        match value {
            Some(value) => {
                store.records.insert(key, value);
            }
            None => {
                store.records.remove(&key);
            }
        }
    }

    pub fn checkpoint(&self) {
        let mut store = self.0.lock().unwrap();
        if store.due.is_some() && store.flush().is_err() {
            store.error = true;
            store.due = Some(Instant::now() + Duration::from_secs(10));
        }
    }

    pub fn save(&self, force: bool) -> Option<&'static str> {
        let mut store = self.0.lock().unwrap();
        if store.due.is_some_and(|due| force || due <= Instant::now()) && store.flush().is_err() {
            store.error = true;
            store.due = Some(Instant::now() + Duration::from_secs(10));
        }
        if let (Some(ctx), Some(due)) = (&store.ctx, store.due) {
            ctx.request_repaint_after(due.saturating_duration_since(Instant::now()));
        }
        std::mem::take(&mut store.error).then_some(SAVE_ERROR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    #[test]
    fn upgraded_profile_merges_windows_isolates_scopes_and_keeps_newer_edits() {
        let dir = std::env::temp_dir().join(crate::new_thread::request_id());
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.toml"), "existing preferences").unwrap();
        let location = Location::Dir(dir.clone());
        let open =
            |scope: &str| Drafts::open(&location, &scope.repeat(64), &egui::Context::default());
        let first = open("a");
        let second = open("a");
        let key = Target::Thread {
            project: "p".into(),
            thread: "t".into(),
        };
        let other = Target::Project("p".into());
        first.put(key.clone(), Some(json!("  ")));
        assert_eq!(first.save(true), None);
        second.put(other.clone(), Some(json!("first message")));
        assert_eq!(second.save(true), None);
        assert_eq!(open("a").get(&key), Some(json!("  ")));
        assert_eq!(open("b").get(&key), None);
        let revised = open("a");
        revised.put(key.clone(), Some(json!("newer")));
        revised.save(true);
        first.put(key.clone(), None);
        first.save(true);
        let cold = open("a");
        assert_eq!(cold.get(&key), Some(json!("newer")));
        assert_eq!(cold.get(&other), Some(json!("first message")));
        cold.put(key.clone(), None);
        cold.save(true);
        assert_eq!(open("a").get(&key), None);
        assert_eq!(
            fs::read_to_string(dir.join("config.toml")).unwrap(),
            "existing preferences"
        );
        fs::write(
            dir.join("composer-drafts")
                .join(format!("{}.json", "a".repeat(64))),
            r#"{"version":2,"drafts":[]}"#,
        )
        .unwrap();
        let newer = open("a");
        newer.put(key, Some(json!("stay in memory")));
        assert!(newer.save(true).is_some());
        drop(newer);
        assert_eq!(
            fs::read_to_string(
                dir.join("composer-drafts")
                    .join(format!("{}.json", "a".repeat(64)))
            )
            .unwrap(),
            r#"{"version":2,"drafts":[]}"#
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
