use super::*;
use std::{
    collections::{HashMap, VecDeque},
    sync::{LazyLock, Mutex},
};

struct Document {
    entry: PathBuf,
    revision: Uuid,
    files: HashMap<PathBuf, Option<String>>,
    overflow: bool,
}

static DOCUMENTS: LazyLock<Mutex<VecDeque<Document>>> = LazyLock::new(Mutex::default);

fn read(dir: &Path, base: &Path, path: &Path) -> Option<String> {
    let real = path.canonicalize().ok()?;
    if !real.starts_with(base) {
        return None;
    }
    let (file, id) = open_checked(dir, &real)?;
    file_revision(&file, &id)
}

fn record(doc: &mut Document, path: PathBuf, revision: Option<String>) {
    if let Some(last) = doc.files.get_mut(&path) {
        if *last != revision {
            *last = revision;
            doc.revision = Uuid::new_v4();
        }
    } else if doc.files.len() < 256 {
        doc.files.insert(path, revision);
    } else {
        doc.overflow = true;
    }
}

pub(super) fn observe(dir: &Path, entry: &Path, base: &Path, requested: &Path) {
    let mut documents = DOCUMENTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(doc) = documents.iter_mut().find(|d| d.entry == entry)
        && !doc.overflow
    {
        record(doc, requested.to_owned(), read(dir, base, requested));
    }
}

pub(super) fn revision(dir: &Path, entry: &Path, base: &Path) -> Option<String> {
    let mut documents = DOCUMENTS.lock().unwrap_or_else(|e| e.into_inner());
    let mut doc = documents
        .iter()
        .position(|d| d.entry == entry)
        .and_then(|i| documents.remove(i))
        .unwrap_or_else(|| Document {
            entry: entry.to_owned(),
            revision: Uuid::new_v4(),
            files: HashMap::new(),
            overflow: false,
        });
    if !doc.overflow {
        for (path, old) in &mut doc.files {
            let latest = read(dir, base, path);
            if *old != latest {
                *old = latest;
                doc.revision = Uuid::new_v4();
            }
        }
        if !doc.files.contains_key(entry) {
            record(&mut doc, entry.to_owned(), read(dir, base, entry));
        }
    }
    let revision = (!doc.overflow).then(|| doc.revision.to_string());
    if documents.len() >= 64 {
        documents.pop_front();
    }
    documents.push_back(doc);
    revision
}
