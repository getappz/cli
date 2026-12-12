mod bridge;
pub(crate) mod definitions;

use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

use bridge::{LocalModules, Sources, TypeScript, finish, install_commonjs, sqlite, track_sources};
use rquickjs::{
    CatchResultExt, Context, Ctx, Exception, Function, Module, Promise, Runtime, function::Func,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};

const COMMAND_DEADLINE: Duration = Duration::from_secs(45);
const BOOT_DEADLINE: Duration = Duration::from_secs(20);
const SETTINGS_INTERVAL: Duration = Duration::from_millis(500);

type Reply = Result<Value, String>;
struct Request {
    input: Value,
    reply: mpsc::SyncSender<Reply>,
    expires: Instant,
}

#[derive(Default)]
pub(crate) struct Host {
    worker: Mutex<Option<Worker>>,
}

struct Worker {
    sender: Option<mpsc::SyncSender<Request>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Host {
    fn spawn(dir: &Path) -> Result<Option<Worker>, String> {
        let (root, files) = definitions(dir).map_err(|error| error.to_string())?;
        if files.is_empty() {
            return Ok(None);
        }
        let (sender, receiver) = mpsc::sync_channel(32);
        let dir = dir.to_owned();
        let thread = std::thread::Builder::new()
            .name("workflow-host".into())
            .stack_size(8 * 1024 * 1024)
            .spawn(move || serve(&dir, root, files, &receiver))
            .map_err(|error| error.to_string())?;
        Ok(Some(Worker {
            sender: Some(sender),
            thread: Some(thread),
        }))
    }

    pub(crate) fn warm(&self, dir: &Path) {
        if !crate::mcp_server::workflows_enabled(dir) {
            return;
        }
        let mut worker = self.worker.lock().unwrap();
        // A host whose first set did not start has ended; a saved fix starts it again.
        let ended = worker
            .as_ref()
            .is_some_and(|w| w.thread.as_ref().is_none_or(|thread| thread.is_finished()));
        if worker.is_none() || ended {
            *worker = None;
            match Self::spawn(dir) {
                Ok(started) => *worker = started,
                Err(error) => eprintln!("Workflow engine: {error}"),
            }
        }
    }

    pub(crate) fn call(&self, dir: &Path, input: Value) -> Result<Option<Value>, String> {
        if !crate::mcp_server::workflows_enabled(dir) {
            return Err(crate::mcp_server::WORKFLOWS_OFF.into());
        }
        let (reply, result) = mpsc::sync_channel(1);
        let wait = COMMAND_DEADLINE + BOOT_DEADLINE;
        let mut request = Request {
            input,
            reply,
            expires: Instant::now() + wait,
        };
        {
            let mut worker = self.worker.lock().unwrap();
            for _ in 0..2 {
                if worker.is_none() {
                    *worker = Self::spawn(dir)?;
                }
                let Some(sender) = worker.as_ref().and_then(|worker| worker.sender.as_ref()) else {
                    return Ok(None);
                };
                match sender.try_send(request) {
                    Ok(()) => {
                        return {
                            drop(worker);
                            result
                                .recv_timeout(wait)
                                .map_err(|_| String::from("Workflow engine stopped or timed out"))?
                                .map(Some)
                        };
                    }
                    Err(mpsc::TrySendError::Full(_)) => {
                        return Err("Workflow engine is busy".into());
                    }
                    Err(mpsc::TrySendError::Disconnected(pending)) => {
                        request = pending;
                        *worker = None;
                    }
                }
            }
        }
        Err("Workflow engine stopped".into())
    }
}

pub(crate) fn definitions(dir: &Path) -> std::io::Result<(PathBuf, Vec<PathBuf>)> {
    let path = std::env::var_os("T3CODE_WORKFLOWS")
        .map(PathBuf::from)
        .unwrap_or_else(|| dir.parent().unwrap_or(dir).join("workflows"));
    definition_files(&path)
}

pub(super) fn definition_files(path: &Path) -> std::io::Result<(PathBuf, Vec<PathBuf>)> {
    static NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[A-Za-z0-9_][A-Za-z0-9_.-]*\.(ts|mts|js|mjs)$").unwrap()
    });
    let is_definition = |path: &Path| {
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| NAME.is_match(name))
    };
    let (root, mut files) = match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => {
            let mut files = Vec::new();
            for entry in fs::read_dir(path)? {
                let file = entry?.path();
                if is_definition(&file) && file.is_file() {
                    files.push(file);
                }
            }
            (path.to_owned(), files)
        }
        Ok(meta) if meta.is_file() && is_definition(path) => (
            path.parent().unwrap_or(Path::new(".")).to_owned(),
            vec![path.to_owned()],
        ),
        Ok(_) => return Ok((path.to_owned(), Vec::new())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((path.to_owned(), Vec::new()));
        }
        Err(error) => return Err(error),
    };
    if files.is_empty() {
        return Ok((root, files));
    }
    let root = if root.as_os_str().is_empty() {
        Path::new(".").canonicalize()?
    } else {
        root.canonicalize()?
    };
    for file in &mut files {
        *file = file.canonicalize()?;
        if !file.starts_with(&root) {
            return Err(std::io::Error::other(
                "Workflow definition is outside its directory",
            ));
        }
    }
    files.sort();
    files.dedup();
    Ok((root, files))
}

/// What a definition set was loaded from: its files and every source the engine read.
struct Loaded {
    files: Vec<PathBuf>,
    sources: Sources,
}

impl Loaded {
    /// The folder's definitions and the sources this set read, as they are on disk now.
    fn digest(&self, files: &[PathBuf], read: impl Fn(&Path) -> Option<String>) -> Vec<u8> {
        let mut digest = Sha256::new();
        for file in files {
            digest.update(file.as_os_str().as_encoded_bytes());
            digest.update([0]);
        }
        for path in self.sources.keys() {
            digest.update(path.as_os_str().as_encoded_bytes());
            match read(path) {
                Some(source) => digest.update([&[1], Sha256::digest(source).as_slice()].concat()),
                None => digest.update([0]),
            }
        }
        digest.finalize().to_vec()
    }

    fn own_digest(&self) -> Vec<u8> {
        self.digest(&self.files, |path| self.sources.get(path).cloned())
    }
}

/// Runs the engine, and starts it again when a definition file or a file it imports changes,
/// as Node's `WorkflowRuntime` does. A set that does not start leaves the last one that did
/// running from the sources it was loaded from, until the files change again.
fn serve(
    dir: &Path,
    mut root: PathBuf,
    mut files: Vec<PathBuf>,
    requests: &mpsc::Receiver<Request>,
) {
    let mut good: Option<(PathBuf, Loaded)> = None;
    let mut pinned: Option<Sources> = None;
    // The files a set that did not start was read from, which the restored set is watched by.
    let mut failed: Option<Loaded> = None;
    loop {
        let restoring = pinned.is_some();
        track_sources(pinned.take());
        let mut candidate: Option<Vec<u8>> = None;
        let mut watched = failed.take();
        let mut base: Option<Vec<u8>> = None;
        let mut changed = || {
            // Measured from what the engine read while it started, as found on disk then.
            let watched = watched.get_or_insert_with(|| Loaded {
                files: files.clone(),
                sources: bridge::sources_read(),
            });
            let base = base.get_or_insert_with(|| watched.own_digest());
            let Ok((_, now)) = definitions(dir) else {
                return false;
            };
            let digest = watched.digest(&now, |path| bridge::read_disk(path));
            if digest == *base {
                candidate = None;
                return false;
            }
            // Editors write in steps: take a change once it holds across two checks.
            let settled = candidate.as_ref() == Some(&digest);
            candidate = Some(digest);
            settled
        };
        if !restoring {
            definitions::checking(dir, &root, &files);
        }
        let outcome = run(dir, root.clone(), &files, requests, &mut changed, restoring);
        drop(changed);
        let read = track_sources(None);
        match outcome {
            Ok(false) => return,
            Ok(true) if !restoring => {
                good = Some((
                    root.clone(),
                    Loaded {
                        files: files.clone(),
                        sources: read,
                    },
                ));
            }
            Ok(true) => {}
            Err(error) => {
                eprintln!("Workflow engine: {error}");
                if !restoring {
                    definitions::failed(&error);
                }
                match good.as_ref() {
                    Some((good_root, loaded)) if !restoring => {
                        eprintln!("Workflow engine: keeping the definitions that last started");
                        let mut sources = read;
                        for path in loaded.sources.keys() {
                            if !sources.contains_key(path)
                                && let Some(source) = bridge::read_disk(path)
                            {
                                sources.insert(path.clone(), source);
                            }
                        }
                        failed = Some(Loaded {
                            files: files.clone(),
                            sources,
                        });
                        root = good_root.clone();
                        files = loaded.files.clone();
                        pinned = Some(loaded.sources.clone());
                        continue;
                    }
                    _ => {
                        while let Ok(request) = requests.try_recv() {
                            let _ = request.reply.send(Err(error.clone()));
                        }
                        return;
                    }
                }
            }
        }
        match definitions(dir) {
            Ok((next_root, next_files)) => {
                root = next_root;
                files = next_files;
            }
            Err(error) => eprintln!("Workflow engine: {error}"),
        }
    }
}

fn run(
    dir: &Path,
    root: PathBuf,
    files: &[PathBuf],
    requests: &mpsc::Receiver<Request>,
    changed: &mut dyn FnMut() -> bool,
    restoring: bool,
) -> Result<bool, String> {
    let db = Connection::open_with_flags(
        dir.join("statev2.sqlite"),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .map_err(|error| error.to_string())?;
    db.busy_timeout(Duration::from_secs(5))
        .map_err(|error| error.to_string())?;
    db.execute_batch("PRAGMA foreign_keys=ON")
        .map_err(|error| error.to_string())?;
    check_journal(&db)?;
    let (_runtime, context, deadline, _) = start(dir, root, files, Some(db))?;
    if !restoring {
        definitions::started();
    }
    host_loop(dir, &context, &deadline, requests, changed)
}

type Started = (Runtime, Context, Rc<Cell<Instant>>, String);

/// The bundle loaded for `files`. With `db` it boots the engine; without, it only checks what
/// each file defines, and the check's report is the returned text.
fn start(
    dir: &Path,
    root: PathBuf,
    files: &[PathBuf],
    db: Option<Connection>,
) -> Result<Started, String> {
    let runtime = Runtime::new().map_err(|error| error.to_string())?;
    runtime.set_memory_limit(128 * 1024 * 1024);
    runtime.set_max_stack_size(4 * 1024 * 1024);
    let deadline = Rc::new(Cell::new(Instant::now() + BOOT_DEADLINE));
    let interrupt_at = deadline.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() >= interrupt_at.get())));
    let resolver = LocalModules(root);
    runtime.set_loader(resolver, TypeScript(files.to_vec()));
    let files = serde_json::to_string(files).map_err(|error| error.to_string())?;
    let context = Context::full(&runtime).map_err(|error| error.to_string())?;
    // Regenerate the vendored bundle with node rust/app/tests/build_workflow_host.mjs.
    let source = zstd::decode_all(&include_bytes!("workflow_host/runtime.js.zst")[..])
        .map_err(|error| error.to_string())?;
    let report = context.with(|ctx| {
        let setup = || -> rquickjs::Result<String> {
            let globals = ctx.globals();
            #[cfg(debug_assertions)]
            let armed = Cell::new(false);
            // The interrupt deadline bounds the engine's own JavaScript. Time spent blocked in a
            // host call (a busy database, a Git fetch for an agent's worktree) is given back.
            let blocked = |deadline: &Rc<Cell<Instant>>, started: Instant| {
                deadline.set(deadline.get() + started.elapsed());
            };
            if let Some(db) = db {
                let db = Rc::new(db);
                let transaction_db = db.clone();
                let sql_deadline = deadline.clone();
                globals.set(
                    "workflowHostSql",
                    Func::from(
                        move |ctx: Ctx<'_>, sql: String, input: String, safe: bool| {
                            let started = Instant::now();
                            let result = sqlite(&db, &sql, &input, safe).map_err(|error| {
                                Exception::throw_message(&ctx, &error.to_string())
                            });
                            blocked(&sql_deadline, started);
                            #[cfg(debug_assertions)]
                            exit_after(&db, &sql, &armed);
                            result
                        },
                    ),
                )?;
                globals.set(
                    "workflowHostInTransaction",
                    Func::from(move || !transaction_db.is_autocommit()),
                )?;
            } else {
                globals.set("workflowHostCheck", true)?;
            }
            let agent_dir = dir.to_owned();
            let agent_deadline = deadline.clone();
            globals.set(
                "workflowHostAgent",
                Func::from(move |ctx: Ctx<'_>, action: String, input: String| {
                    let started = Instant::now();
                    let result = (|| {
                        let input = serde_json::from_str(&input)?;
                        crate::provider_jobs::workflow::call(&agent_dir, &action, &input)
                    })();
                    blocked(&agent_deadline, started);
                    result
                        .map(|value| value.to_string())
                        .map_err(|error| Exception::throw_message(&ctx, &error.to_string()))
                }),
            )?;
            globals.set(
                "workflowProbeSha256",
                Func::from(|data: Vec<u8>| Sha256::digest(data).to_vec()),
            )?;
            globals.set(
                "workflowProbeUtf8",
                Func::from(|text: String| text.into_bytes()),
            )?;
            globals.set(
                "workflowProbeDecodeUtf8",
                Func::from(|ctx: Ctx<'_>, bytes: Vec<u8>, fatal: bool| {
                    if fatal {
                        String::from_utf8(bytes)
                            .map_err(|error| Exception::throw_type(&ctx, &error.to_string()))
                    } else {
                        Ok(String::from_utf8_lossy(&bytes).into_owned())
                    }
                }),
            )?;
            globals.set(
                "workflowHostRandom",
                Func::from(|ctx: Ctx<'_>, size: usize| {
                    if size > 65_536 {
                        return Err(Exception::throw_range(
                            &ctx,
                            "Too many random bytes requested",
                        ));
                    }
                    let mut bytes = vec![0u8; size];
                    getrandom::fill(&mut bytes)
                        .map_err(|error| Exception::throw_message(&ctx, &error.to_string()))?;
                    Ok(bytes)
                }),
            )?;
            globals.set(
                "workflowHostLog",
                Func::from(|line: String| eprintln!("Workflow engine: {line}")),
            )?;
            if let Ok(zone) = iana_time_zone::get_timezone() {
                globals.set("workflowHostTimeZone", zone)?;
            }
            install_commonjs(&ctx)?;
            ctx.eval::<(), _>(include_str!("workflow_host/prelude.mjs"))?;
            globals.set("workflowHostFiles", files)?;
            let (_, loaded) =
                Module::declare(ctx.clone(), "t3-workflow-runtime.mjs", source)?.eval()?;
            loaded.finish::<()>()?;
            let ready: Promise = globals.get("workflowHostReady")?;
            finish(&ctx, &ready, deadline.get())
        };
        setup().catch(&ctx).map_err(|error| error.to_string())
    })?;
    Ok((runtime, context, deadline, report))
}

fn host_loop(
    dir: &Path,
    context: &Context,
    deadline: &Cell<Instant>,
    requests: &mpsc::Receiver<Request>,
    changed: &mut dyn FnMut() -> bool,
) -> Result<bool, String> {
    let mut next_settings_check = Instant::now() + SETTINGS_INTERVAL;
    let mut reload = false;
    loop {
        let now = Instant::now();
        if now >= next_settings_check {
            if !crate::mcp_server::workflows_enabled(dir) {
                break;
            }
            if changed() {
                reload = true;
                break;
            }
            next_settings_check = now + SETTINGS_INTERVAL;
        }
        deadline.set(now + BOOT_DEADLINE);
        let wait = context.with(|ctx| {
            ctx.drain_jobs().map_err(|error| {
                error
                    .into_value(&ctx)
                    .map_or_else(|_| error.to_string(), |value| format!("{value:?}"))
            })?;
            (|| -> rquickjs::Result<i64> {
                let tick: Function = ctx.globals().get("workflowProbeTick")?;
                tick.call(())
            })()
            .catch(&ctx)
            .map_err(|error| error.to_string())
        })?;
        let wait = if wait < 0 {
            SETTINGS_INTERVAL
        } else {
            Duration::from_millis(wait as u64).min(SETTINGS_INTERVAL)
        };
        match requests.recv_timeout(wait) {
            Ok(request) if Instant::now() >= request.expires => {
                let _ = request
                    .reply
                    .send(Err("Workflow request expired before execution".into()));
            }
            Ok(request) if !crate::mcp_server::workflows_enabled(dir) => {
                let _ = request
                    .reply
                    .send(Err(crate::mcp_server::WORKFLOWS_OFF.into()));
                break;
            }
            Ok(request) => {
                deadline.set((Instant::now() + COMMAND_DEADLINE).min(request.expires));
                let result = context
                    .with(|ctx| {
                        (|| -> rquickjs::Result<String> {
                            let call: Function = ctx.globals().get("workflowHostCall")?;
                            let pending: Promise = call.call((request.input.to_string(),))?;
                            finish(&ctx, &pending, deadline.get())
                        })()
                        .catch(&ctx)
                        // Node answers with the error's message, without its name or stack.
                        .map_err(|error| match &error {
                            rquickjs::CaughtError::Exception(exception) => {
                                exception.message().unwrap_or_else(|| error.to_string())
                            }
                            _ => error.to_string(),
                        })
                    })
                    .and_then(|output| {
                        serde_json::from_str(&output).map_err(|error| error.to_string())
                    });
                let _ = request.reply.send(result);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    deadline.set(Instant::now() + Duration::from_secs(2));
    context.with(|ctx| {
        let _ = (|| -> rquickjs::Result<String> {
            let close: Function = ctx.globals().get("workflowHostClose")?;
            let pending: Promise = close.call(())?;
            finish(&ctx, &pending, deadline.get())
        })()
        .catch(&ctx);
    });
    Ok(reload)
}

/// Debug builds only, for crash tests: once a statement containing
/// `T3CODE_TEST_WORKFLOW_EXIT_AFTER` (whitespace collapsed) has changed rows and been committed,
/// the server exits at once, without destructors or the engine's next write. A replay that
/// changes nothing, such as a restart ending an ended run again, does not count.
#[cfg(debug_assertions)]
fn exit_after(db: &Connection, sql: &str, armed: &Cell<bool>) {
    static AT: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
        std::env::var("T3CODE_TEST_WORKFLOW_EXIT_AFTER")
            .ok()
            .filter(|at| !at.is_empty())
    });
    let Some(at) = AT.as_deref() else { return };
    let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if sql.contains(at) && db.changes() > 0 {
        armed.set(true);
    }
    if armed.get() && db.is_autocommit() {
        eprintln!("Workflow engine: exiting after {at:?} for a crash test");
        std::process::exit(86);
    }
}

fn check_journal(db: &Connection) -> Result<(), String> {
    // These are the SQLite message and reply layouts of the pinned Effect cluster.
    // Refuse a partial or different journal before the cluster creates or updates it.
    let expected = [
        (
            "cluster_messages",
            "id:INTEGER,message_id:TEXT,shard_id:TEXT,entity_type:TEXT,entity_id:TEXT,kind:INTEGER,tag:TEXT,payload:TEXT,headers:TEXT,trace_id:TEXT,span_id:TEXT,sampled:BOOLEAN,processed:BOOLEAN,request_id:INTEGER,reply_id:INTEGER,last_reply_id:INTEGER,last_read:TEXT,deliver_at:INTEGER",
        ),
        (
            "cluster_replies",
            "id:INTEGER,kind:INTEGER,request_id:INTEGER,payload:TEXT,sequence:INTEGER,acked:BOOLEAN",
        ),
    ];
    let mut formats = db
        .prepare(
            "SELECT group_concat(name || ':' || type, ',')
         FROM (SELECT name, type FROM pragma_table_xinfo(?1) ORDER BY cid)",
        )
        .map_err(|error| error.to_string())?;
    let mut present = 0;
    for (table, format) in expected {
        let actual: Option<String> = formats
            .query_row([table], |row| row.get(0))
            .map_err(|error| error.to_string())?;
        if let Some(actual) = actual {
            if actual != format {
                return Err(format!(
                    "Workflow journal has an incompatible {table} schema"
                ));
            }
            present += 1;
        }
    }
    if present == 1 {
        return Err("Workflow journal is missing its message or reply table".into());
    }
    Ok(())
}
