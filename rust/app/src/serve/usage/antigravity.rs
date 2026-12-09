#[cfg(test)]
mod tests {
    use super::*;

    fn varint(mut value: u64) -> Vec<u8> {
        let mut bytes = Vec::new();
        while value >= 128 {
            bytes.push(value as u8 | 128);
            value >>= 7;
        }
        bytes.push(value as u8);
        bytes
    }

    fn field(tag: u64, bytes: &[u8]) -> Vec<u8> {
        [
            varint(tag * 8 + 2),
            varint(bytes.len() as u64),
            bytes.to_vec(),
        ]
        .concat()
    }

    fn number(tag: u64, value: u64) -> Vec<u8> {
        [varint(tag * 8), varint(value)].concat()
    }

    #[test]
    fn reads_steps_and_generations_and_merges_retry_identities() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("conversation.db");
        let connection = rusqlite::Connection::open(&file).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE gen_metadata (idx INTEGER, data BLOB);
             CREATE TABLE steps (idx INTEGER, metadata BLOB);",
            )
            .unwrap();
        let generation = field(
            1,
            &[
                number(3, 123),
                field(19, b"Gemini 9.1 Flash (High)"),
                field(
                    4,
                    &[number(1, 123), number(2, 10), field(11, b"r1")].concat(),
                ),
                field(
                    17,
                    &field(
                        2,
                        &[number(1, 1026), number(2, 5), number(9, 2), number(10, 3)].concat(),
                    ),
                ),
            ]
            .concat(),
        );
        let step = field(
            9,
            &[
                number(1, 123),
                number(2, 20),
                number(3, 3),
                field(11, b"r1"),
            ]
            .concat(),
        );
        connection
            .execute("INSERT INTO gen_metadata VALUES (1, ?)", [&generation])
            .unwrap();
        connection
            .execute("INSERT INTO steps VALUES (1, ?)", [&step])
            .unwrap();
        drop(connection);

        let database = read_database(&file, 100).unwrap().unwrap();
        let mut records = merge_databases(&[(0, Arc::new(database))], 0);
        records.sort_by(|a, b| a.2.model.cmp(&b.2.model));
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].2.model, "claude-opus-4-6");
        assert_eq!(records[0].2.tokens, [5, 0, 0, 5, 2]);
        assert_eq!(records[1].2.model, "gemini-9.1-flash-high");
        assert_eq!(records[1].2.rate_model.as_deref(), Some("gemini-9.1-flash"));
        assert_eq!(records[1].2.tokens, [20, 0, 0, 3, 0]);
    }

    #[test]
    fn ignores_unread_managed_profiles_even_when_another_instance_is_allowed() {
        let state = tempfile::tempdir().unwrap();
        for (id, tokens) in [("allowed", 5), ("denied", 99), ("removed", 10)] {
            let directory = state
                .path()
                .join("providers")
                .join("antigravity")
                .join(profile_key(id))
                .join("antigravity-acp")
                .join("conversations");
            fs::create_dir_all(&directory).unwrap();
            let connection = Connection::open(directory.join(format!("{id}.db"))).unwrap();
            connection
                .execute("CREATE TABLE steps (idx INTEGER, metadata BLOB)", [])
                .unwrap();
            let usage = field(9, &[number(1, 1026), number(2, tokens)].concat());
            connection
                .execute("INSERT INTO steps VALUES (1, ?)", [&usage])
                .unwrap();
        }
        let value = super::super::json!({
            "providerInstances": {
                "allowed": {"driver":"antigravity","usageAccess":"allowed","environment":[
                    {"name":"ANTIGRAVITY_DATA_DIR","value":state.path().join("empty")}
                ]},
                "denied": {"driver":"antigravity","usageAccess":"denied"}
            }
        });
        let window_input =
            super::super::json!({"sinceDay":"2026-12-01","untilDay":"2026-12-08","timeZone":"UTC"});
        let window = Window::read(&window_input).unwrap();
        let allowed = vec![(
            "allowed".into(),
            value["providerInstances"]["allowed"].clone(),
        )];
        let records: Vec<_> = scan(state.path(), &allowed, &value, 0, &window)
            .into_iter()
            .flat_map(|(_, scan)| scan.records)
            .map(|record| record.tokens[0])
            .collect();
        assert_eq!(records, vec![5, 10]);
    }
}
use super::{
    Value, Window, canonical_root, host_path, instance_environment,
    transcripts::{Record, Scan},
};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

type Fields<'a> = HashMap<u64, Vec<Field<'a>>>;
type Decode<T> = Result<T, Box<dyn std::error::Error>>;

enum Field<'a> {
    Number(u64),
    Bytes(&'a [u8]),
}

fn malformed() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Invalid Antigravity metadata")
}

fn take<'a>(input: &mut &'a [u8], size: usize) -> io::Result<&'a [u8]> {
    let (prefix, rest) = input.split_at_checked(size).ok_or_else(malformed)?;
    *input = rest;
    Ok(prefix)
}

fn varint(input: &mut &[u8]) -> io::Result<u64> {
    let mut number = 0;
    for shift in (0..64).step_by(7) {
        let byte = take(input, 1)?[0];
        if shift == 63 && byte > 1 {
            break;
        }
        number |= u64::from(byte & 127) << shift;
        if byte < 128 {
            return Ok(number);
        }
    }
    Err(malformed())
}

fn fields(mut input: &[u8]) -> io::Result<Fields<'_>> {
    let mut result = Fields::new();
    while !input.is_empty() {
        let tag = varint(&mut input)?;
        if tag / 8 == 0 || tag > (1 << 53) - 1 {
            return Err(malformed());
        }
        let value = match tag % 8 {
            0 => Field::Number(varint(&mut input)?),
            2 => {
                let length = usize::try_from(varint(&mut input)?).map_err(|_| malformed())?;
                Field::Bytes(take(&mut input, length)?)
            }
            1 | 5 => {
                take(&mut input, if tag % 8 == 1 { 8 } else { 4 })?;
                continue;
            }
            _ => return Err(malformed()),
        };
        result.entry(tag / 8).or_default().push(value);
    }
    Ok(result)
}

fn number_at(value: &Fields<'_>, id: u64) -> u64 {
    match value.get(&id).and_then(|entries| entries.first()) {
        Some(Field::Number(number)) if *number < (1 << 53) => *number,
        _ => 0,
    }
}

fn bytes_at<'a>(value: &Fields<'a>, id: u64) -> Option<&'a [u8]> {
    match value.get(&id)?.first()? {
        Field::Bytes(bytes) => Some(bytes),
        Field::Number(_) => None,
    }
}

fn nested<'a>(value: &Fields<'a>, id: u64) -> io::Result<Fields<'a>> {
    fields(bytes_at(value, id).unwrap_or_default())
}

fn text_at<'a>(value: &Fields<'a>, id: u64) -> io::Result<&'a str> {
    Ok(std::str::from_utf8(bytes_at(value, id).unwrap_or_default())
        .map_err(|_| malformed())?
        .trim())
}

fn timestamp(value: &Fields<'_>) -> Option<i64> {
    let seconds = number_at(value, 1);
    (seconds > 0).then_some((seconds * 1000 + number_at(value, 2) / 1_000_000) as i64)
}

static CLAUDE_VERSION: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^claude-(\d+(?:\.\d+)?)-(sonnet|opus|haiku)").unwrap());
static TRAILING_QUALIFIER: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"\s*\(([^)]*)\)\s*$").unwrap());
static CONCRETE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^(gemini-\d|claude-(sonnet|opus|haiku)-\d|gpt-)").unwrap()
});
static FLASH_ROUTE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^gemini-3-flash-(agent(-[ab])?|[ab])$").unwrap());

fn model_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let normalized = TRAILING_QUALIFIER.replace(&lower, "-$1");
    let normalized = normalized.split_whitespace().collect::<Vec<_>>().join("-");
    if normalized.starts_with("claude-") {
        CLAUDE_VERSION
            .replace(&normalized, "claude-$2-$1")
            .replace('.', "-")
    } else {
        normalized
    }
}

fn concrete(model: &str) -> bool {
    CONCRETE.is_match(model) && !FLASH_ROUTE.is_match(model)
}

pub(super) fn rate_model(model: &str) -> &str {
    let base = [
        "-extra-low",
        "-low",
        "-medium",
        "-high",
        "-tiered",
        "-control",
        "-thinking",
        "-agent",
        "-orchestrator",
        "-trial",
        "-n",
        "-r",
    ]
    .into_iter()
    .find_map(|suffix| model.strip_suffix(suffix))
    .unwrap_or(model);
    match model {
        _ if FLASH_ROUTE.is_match(model) => "gemini-3.5-flash",
        "gemini-3.7-flash-safety-le" => "gemini-3.7-flash",
        "gemini-pro-orchestrator-neon" => "gemini-4-neon",
        "gemini-pro-orchestrator-argon" | "gemini-pro-orchestrator-g1-pro" => "gemini-4-argon",
        "gemini-pro-orchestrator" => "gemini-4-carbon",
        _ if base == "gemini-3-flash" => "gemini-3-flash-preview",
        _ => base,
    }
}

fn fallback_model(id: u64) -> Option<&'static str> {
    Some(match id {
        246 => "gemini-2.5-pro",
        312 => "gemini-2.5-flash",
        313 | 329 => "gemini-2.5-flash-thinking",
        330 => "gemini-2.5-flash-lite",
        281 | 282 => "claude-sonnet-4",
        290 | 291 => "claude-opus-4",
        333 | 334 => "claude-sonnet-4-5",
        340 | 341 => "claude-haiku-4-5",
        342 => "gpt-oss-120b-medium",
        1026 => "claude-opus-4-6",
        1035 => "claude-sonnet-4-6",
        1016 | 1036 | 1037 => "gemini-3.1-pro",
        1018 | 1084 | 1047 => "gemini-3-flash-preview",
        1020 => "gemini-3.5-flash-medium",
        1021 => "gemini-3.1-flash-image",
        1050 => "gemini-3.1-flash-lite",
        1071 => "gemini-3.6-flash-high",
        1072 => "gemini-3.6-flash-medium",
        1073 => "gemini-3.6-flash-low",
        1132 | 1133 => "gemini-3.5-flash-high",
        1187 => "gemini-3.5-flash-extra-low",
        1196 | 1266 => "gemini-3.6-flash",
        1298 => "gemini-3.7-flash-high",
        1299 => "gemini-3.7-flash-medium",
        1300 => "gemini-3.7-flash-low",
        1301 => "gemini-3.7-flash-tiered",
        1318 => "gemini-3.8-flash-high",
        1319 => "gemini-3.8-flash-medium",
        1320 => "gemini-3.8-flash-low",
        1322 => "gemini-3.8-flash-tiered",
        1402 => "claude-opus-5-5",
        1417 | 1418 | 1419 => "gemini-4-argon",
        1427 | 1437 => "gemini-4-carbon",
        1525 | 1526 | 1527 => "gemini-4-hydrogen",
        1532 | 1533 => "gemini-4-neon",
        1537 => "gemini-pro-orchestrator-neon",
        1667 => "gemini-pro-orchestrator",
        1669 => "gemini-4-hydrogen-orchestrator",
        1681 => "gemini-pro-orchestrator-argon",
        _ => return None,
    })
}

struct Usage {
    id: u64,
    tokens: [u64; 5],
    keys: Vec<String>,
}

fn read_usage(usage: Fields<'_>) -> io::Result<Usage> {
    let reasoning = number_at(&usage, 9);
    let output = number_at(&usage, 3).max(reasoning + number_at(&usage, 10));
    let mut keys = Vec::new();
    for kind in [11, 12, 7] {
        let key = text_at(&usage, kind)?;
        if !key.is_empty() {
            keys.push(format!("antigravity:{kind}:{key}"));
        }
    }
    Ok(Usage {
        id: number_at(&usage, 1),
        tokens: [
            number_at(&usage, 2),
            number_at(&usage, 5),
            number_at(&usage, 4),
            output,
            reasoning.min(output),
        ],
        keys,
    })
}

struct Metadata {
    model: String,
    id: u64,
    timestamp: Option<i64>,
    usages: Vec<Usage>,
}

fn read_metadata(bytes: &[u8], step: bool) -> io::Result<Metadata> {
    let root = fields(bytes)?;
    let data = if step {
        root
    } else {
        fields(bytes_at(&root, 1).ok_or_else(malformed)?)?
    };
    let descriptor = if step {
        nested(&data, 24)?
    } else {
        Fields::new()
    };
    let descriptor = if step { &descriptor } else { &data };
    let primary = bytes_at(&data, if step { 9 } else { 4 })
        .map(|bytes| fields(bytes).and_then(read_usage))
        .transpose()?;
    let mut id = number_at(descriptor, if step { 1 } else { 3 });
    if id == 0 {
        id = primary.as_ref().map_or(0, |usage| usage.id);
    }
    let mut usages: Vec<_> = primary.into_iter().collect();
    for retry in data
        .get(&(if step { 28 } else { 17 }))
        .into_iter()
        .flatten()
    {
        let Field::Bytes(retry) = retry else {
            return Err(malformed());
        };
        if let Some(bytes) = bytes_at(&fields(retry)?, 2) {
            usages.push(read_usage(fields(bytes)?)?);
        }
    }
    let names = [
        model_name(text_at(descriptor, if step { 12 } else { 19 })?),
        model_name(text_at(descriptor, if step { 8 } else { 21 })?),
    ];
    let model = names
        .iter()
        .find(|name| concrete(name))
        .or_else(|| {
            names.iter().find(|name| {
                !name.is_empty() && !name.starts_with("model_") && !name.starts_with("model-")
            })
        })
        .cloned()
        .unwrap_or_default();
    let at = if step {
        let stamp = timestamp(&nested(&data, 8)?);
        if stamp.is_some() {
            stamp
        } else {
            timestamp(&nested(&data, 1)?)
        }
    } else {
        timestamp(&nested(&nested(&data, 9)?, 4)?)
    };
    Ok(Metadata {
        model,
        id,
        timestamp: at,
        usages,
    })
}

#[derive(Clone)]
struct Candidate {
    record: Record,
    id: u64,
    keys: Vec<String>,
    time_quality: u8,
}

type Models = HashMap<u64, Option<String>>;

struct Database {
    candidates: Vec<Candidate>,
    names: Models,
}

fn remember(names: &mut Models, id: u64, name: Option<&str>) {
    names
        .entry(id)
        .and_modify(|old| {
            if old.as_deref().map(rate_model) != name.map(rate_model) {
                *old = None;
            }
        })
        .or_insert_with(|| name.map(str::to_owned));
}

fn read_database(path: &Path, modified: i64) -> Decode<Option<Database>> {
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_millis(100))?;
    let transaction = connection.transaction()?;
    let tables: HashSet<String> = transaction
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table'")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    if !tables.contains("gen_metadata") && !tables.contains("steps") {
        return Ok(None);
    }

    let mut trajectory_timestamp = None;
    if tables.contains("trajectory_metadata_blob") {
        let mut statement = transaction.prepare("SELECT data FROM trajectory_metadata_blob")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let data: Vec<u8> = row.get(0)?;
            trajectory_timestamp = timestamp(&nested(&fields(&data)?, 2)?);
            if trajectory_timestamp.is_some() {
                break;
            }
        }
    }
    let read_entries = |table: &str, column: &str, step: bool| -> Decode<Vec<(i64, Metadata)>> {
        if !tables.contains(table) {
            return Ok(Vec::new());
        }
        let mut query =
            transaction.prepare(&format!("SELECT idx, {column} FROM {table} ORDER BY rowid"))?;
        let mut rows = query.query([])?;
        let mut entries = Vec::new();
        while let Some(row) = rows.next()? {
            let data: Option<Vec<u8>> = row.get(1)?;
            if step && data.is_none() {
                continue;
            }
            entries.push((
                row.get(0)?,
                read_metadata(&data.ok_or_else(malformed)?, step)?,
            ));
        }
        entries.sort_by_key(|(idx, _)| *idx);
        Ok(entries)
    };
    let generations = read_entries("gen_metadata", "data", false)?;
    let steps = read_entries("steps", "metadata", true)?;
    let generation_by_id: HashMap<_, _> =
        generations.iter().map(|(idx, data)| (*idx, data)).collect();
    let session = path.file_stem().unwrap_or_default().to_string_lossy();
    let mut names = Models::new();
    for (_, data) in generations.iter().chain(&steps) {
        if data.id > 0 && concrete(&data.model) {
            remember(&mut names, data.id, Some(&data.model));
        }
    }
    let mut candidates = Vec::new();
    for (source, entries) in [("step", &steps), ("generation", &generations)] {
        for (index, (idx, entry)) in entries.iter().enumerate() {
            for (usage_index, usage) in entry.usages.iter().enumerate() {
                if usage.tokens[..4] == [0; 4] {
                    continue;
                }
                let id = if usage.id == 0 { entry.id } else { usage.id };
                let matches = |data: &Metadata| id == 0 || data.id == id;
                let model = if matches(entry) && !entry.model.is_empty() {
                    entry.model.as_str()
                } else if source == "step" {
                    generation_by_id
                        .get(idx)
                        .filter(|data| matches(data))
                        .map_or("", |data| data.model.as_str())
                } else {
                    ""
                };
                candidates.push(Candidate {
                    record: Record {
                        timestamp: entry.timestamp.or(trajectory_timestamp).unwrap_or(modified),
                        session: session.to_string(),
                        model: model.to_owned(),
                        key: Some(usage.keys.first().cloned().unwrap_or_else(|| {
                            format!("antigravity:{session}:{source}:{index}:{usage_index}")
                        })),
                        tokens: usage.tokens,
                        rate_model: None,
                        model_calls: 0,
                        one_hour: 0,
                        cost: None,
                        fast: false,
                        ultrafast: false,
                    },
                    id,
                    keys: usage.keys.clone(),
                    time_quality: if entry.timestamp.is_some() {
                        2
                    } else {
                        u8::from(trajectory_timestamp.is_some())
                    },
                });
            }
        }
    }
    Ok(Some(Database { candidates, names }))
}

struct Group {
    parent: usize,
    size: usize,
    owner: usize,
    file: usize,
    record: Record,
    model_quality: u8,
    time_quality: u8,
}

fn group_root(groups: &mut [Group], mut index: usize) -> usize {
    while groups[index].parent != index {
        groups[index].parent = groups[groups[index].parent].parent;
        index = groups[index].parent;
    }
    index
}

fn union(groups: &mut [Group], left: usize, right: usize) {
    let mut a = group_root(groups, left);
    let mut b = group_root(groups, right);
    if a == b {
        return;
    }
    if groups[a].size < groups[b].size {
        std::mem::swap(&mut a, &mut b);
    }
    let [target, other] = groups.get_disjoint_mut([a, b]).expect("distinct roots");
    let earlier = other.owner < target.owner;
    if other.model_quality > target.model_quality
        || (other.model_quality == target.model_quality && earlier)
    {
        target.record.model.clone_from(&other.record.model);
        target.model_quality = other.model_quality;
    }
    if other.time_quality > target.time_quality
        || (other.time_quality == target.time_quality
            && other.record.timestamp < target.record.timestamp)
    {
        target.record.timestamp = other.record.timestamp;
        target.time_quality = other.time_quality;
    }
    if earlier {
        target.owner = other.owner;
        target.file = other.file;
        target.record.session.clone_from(&other.record.session);
        target.record.key.clone_from(&other.record.key);
    }
    for (held, incoming) in target.record.tokens.iter_mut().zip(other.record.tokens) {
        *held = (*held).max(incoming);
    }
    target.size += other.size;
    other.parent = a;
}

fn merge_databases(files: &[(usize, Arc<Database>)], since: i64) -> Vec<(usize, usize, Record)> {
    let mut models = Models::new();
    for (_, file) in files {
        for (id, name) in &file.names {
            remember(&mut models, *id, name.as_deref());
        }
    }
    let mut identities = HashMap::new();
    let mut groups = Vec::new();
    for (file, (_, data)) in files.iter().enumerate() {
        for candidate in &data.candidates {
            let mut record = candidate.record.clone();
            let quality = if concrete(&record.model) {
                4
            } else if let Some(Some(learned)) = models.get(&candidate.id) {
                record.model.clone_from(learned);
                3
            } else if let Some(fallback) =
                fallback_model(candidate.id).filter(|_| !models.contains_key(&candidate.id))
            {
                record.model = fallback.to_owned();
                2
            } else if !record.model.is_empty() {
                1
            } else {
                record.model = if candidate.id == 0 {
                    "antigravity-unknown".to_owned()
                } else {
                    format!("antigravity-model-{}", candidate.id)
                };
                0
            };
            let index = groups.len();
            groups.push(Group {
                parent: index,
                size: 1,
                owner: index,
                file,
                record,
                model_quality: quality,
                time_quality: candidate.time_quality,
            });
            for key in &candidate.keys {
                if let Some(existing) = identities.insert(key, index) {
                    union(&mut groups, index, existing);
                }
            }
        }
    }
    groups
        .into_iter()
        .enumerate()
        .filter_map(|(index, mut group)| {
            if group.parent != index || group.record.timestamp < since {
                return None;
            }
            let rate = rate_model(&group.record.model);
            if rate != group.record.model {
                group.record.rate_model = Some(rate.to_owned());
            }
            Some((files[group.file].0, group.file, group.record))
        })
        .collect()
}

#[derive(PartialEq, Eq)]
struct FileStamp {
    size: u64,
    modified: Option<SystemTime>,
    changed: (i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> io::Result<Self> {
        let stat = fs::metadata(path)?;
        #[cfg(unix)]
        let changed = {
            use std::os::unix::fs::MetadataExt;
            (stat.ctime(), stat.ctime_nsec())
        };
        #[cfg(windows)]
        let changed = {
            use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_BASIC_INFO, FILE_READ_ATTRIBUTES, FileBasicInfo, GetFileInformationByHandleEx,
            };
            let file = fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .open(path)?;
            let mut basic = FILE_BASIC_INFO::default();
            // The file owns the handle for the duration of this call.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&mut basic as *mut FILE_BASIC_INFO).cast(),
                    size_of::<FILE_BASIC_INFO>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            (basic.ChangeTime, 0)
        };
        #[cfg(not(any(unix, windows)))]
        let changed = (0, 0);
        Ok(Self {
            size: stat.len(),
            modified: stat.modified().ok(),
            changed,
        })
    }

    fn milliseconds(&self) -> i64 {
        self.modified
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .and_then(|time| i64::try_from(time.as_millis()).ok())
            .unwrap_or_default()
    }
}

struct Cached {
    database: FileStamp,
    wal: Option<FileStamp>,
    data: Option<Arc<Database>>,
}

static CACHE: Mutex<Option<HashMap<PathBuf, Cached>>> = Mutex::new(None);

fn read_file(path: &Path, cache: &mut HashMap<PathBuf, Cached>) -> Decode<Option<Arc<Database>>> {
    let database = FileStamp::read(path)?;
    let mut wal_path = path.as_os_str().to_owned();
    wal_path.push("-wal");
    let wal = FileStamp::read(Path::new(&wal_path)).ok();
    if let Some(cached) = cache
        .get(path)
        .filter(|saved| saved.database == database && saved.wal == wal)
    {
        return Ok(cached.data.clone());
    }
    let data = read_database(path, database.milliseconds())?.map(Arc::new);
    if cache.len() > 64 {
        cache.retain(|cached_path, _| cached_path.is_file());
        if cache.len() > 64 {
            cache.clear();
        }
    }
    cache.insert(
        path.to_owned(),
        Cached {
            database,
            wal,
            data: data.clone(),
        },
    );
    Ok(data)
}

fn walk(
    folder: &Path,
    source: usize,
    visited: &mut HashSet<PathBuf>,
    cache: &mut HashMap<PathBuf, Cached>,
    databases: &mut Vec<(usize, Arc<Database>)>,
) -> bool {
    let listing = match fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(error) => return error.kind() != io::ErrorKind::NotFound,
    };
    let mut entries: Vec<_> = listing.collect();
    entries.sort_by_key(|entry| entry.as_ref().ok().map(|entry| entry.file_name()));
    let mut failed = false;
    for entry in entries {
        let Ok(entry) = entry else {
            failed = true;
            continue;
        };
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            failed = true;
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if entry
                    .metadata()
                    .is_ok_and(|meta| meta.file_attributes() & 0x400 != 0)
                {
                    continue;
                }
            }
            failed |= walk(&path, source, visited, cache, databases);
        } else if kind.is_file() && path.extension().is_some_and(|ext| ext == "db") {
            let path = canonical_root(path);
            if visited.insert(path.clone()) {
                match read_file(&path, cache) {
                    Ok(Some(database)) => databases.push((source, database)),
                    Ok(None) => (),
                    Err(_) => failed = true,
                }
            }
        }
    }
    failed
}

fn profile_key(instance_id: &str) -> String {
    format!("{:x}", Sha256::digest(instance_id.as_bytes()))
}

pub(super) fn scan(
    dir: &Path,
    instances: &[(String, Value)],
    settings: &Value,
    since: i64,
    _window: &Window<'_>,
) -> Vec<(PathBuf, Scan)> {
    if instances.is_empty() {
        return Vec::new();
    }
    let home = host_path();
    let defaults = [
        ".gemini/antigravity",
        ".gemini/antigravity-cli",
        ".gemini/antigravity-ide",
        ".gemini/antigravity-backup",
        ".config/antigravity",
    ];
    let profiles = dir.join("providers").join("antigravity");
    let mut roots = Vec::new();
    for (_, instance) in instances {
        let configured = instance_environment(instance, "ANTIGRAVITY_DATA_DIR").unwrap_or_default();
        let selected: Vec<_> = configured
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if selected.is_empty() {
            roots.extend(defaults.iter().map(|root| home.join(root)));
        } else {
            roots.extend(selected.into_iter().map(|root| {
                if root == "~" {
                    home.clone()
                } else if let Some(relative) =
                    root.strip_prefix("~/").or_else(|| root.strip_prefix("~\\"))
                {
                    home.join(relative)
                } else {
                    PathBuf::from(root)
                }
            }));
        }
    }
    for (id, _) in instances {
        roots.push(profiles.join(profile_key(id)).join("antigravity-acp"));
    }
    let unread: HashSet<_> = settings["providerInstances"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(id, instance)| {
            instance["driver"] == "antigravity"
                && !instances.iter().any(|(allowed, _)| allowed == *id)
        })
        .map(|(id, _)| profile_key(id))
        .collect();
    for entry in fs::read_dir(profiles).into_iter().flatten().flatten() {
        if !unread.contains(entry.file_name().to_string_lossy().as_ref()) {
            roots.push(entry.path().join("antigravity-acp"));
        }
    }
    let mut storage = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    let cache = storage.get_or_insert_with(HashMap::new);
    let mut visited = HashSet::new();
    let mut seen = HashSet::new();
    let mut databases = Vec::new();
    let mut sources = Vec::new();
    for root in roots {
        let root = std::path::absolute(&root).unwrap_or(root);
        let root = canonical_root(root);
        let nested = root.join("conversations");
        let root = if nested.exists() {
            canonical_root(nested)
        } else {
            root
        };
        if !seen.insert(root.clone()) {
            continue;
        }
        let failed = walk(&root, sources.len(), &mut visited, cache, &mut databases);
        let (status, message) = if failed {
            (
                "partial",
                Some("Some Antigravity history could not be read.".into()),
            )
        } else if !root.exists() {
            (
                "missing",
                Some("No transcript directory on this environment.".into()),
            )
        } else {
            ("ok", None)
        };
        sources.push((
            root,
            Scan {
                status,
                message,
                ..Scan::default()
            },
        ));
    }
    cache.retain(|path, _| visited.contains(path));
    drop(storage);
    let mut files = HashSet::new();
    for (source, file, record) in merge_databases(&databases, since) {
        let scan = &mut sources[source].1;
        scan.scanned += usize::from(files.insert(file));
        scan.records.push(record);
    }
    sources
}
