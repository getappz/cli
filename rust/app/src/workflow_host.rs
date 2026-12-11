mod bridge;

use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

use bridge::{LocalModules, TypeScript, finish, install_commonjs, sqlite};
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
            .spawn(move || {
                if let Err(error) = run(&dir, root, &files, &receiver) {
                    eprintln!("Workflow engine: {error}");
                    while let Ok(request) = receiver.try_recv() {
                        let _ = request.reply.send(Err(error.clone()));
                    }
                }
            })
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
        if worker.is_none() {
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

fn run(
    dir: &Path,
    root: PathBuf,
    files: &[PathBuf],
    requests: &mpsc::Receiver<Request>,
) -> Result<(), String> {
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
    // Regenerate the vendored bundle with node rust/app/tests/build_workflow_host.mjs.
    let source = zstd::decode_all(&include_bytes!("workflow_host/runtime.js.zst")[..])
        .map_err(|error| error.to_string())?;
    context.with(|ctx| {
        let setup = || -> rquickjs::Result<()> {
            let globals = ctx.globals();
            let db = Rc::new(db);
            let transaction_db = db.clone();
            #[cfg(debug_assertions)]
            let armed = Cell::new(false);
            globals.set(
                "workflowHostSql",
                Func::from(
                    move |ctx: Ctx<'_>, sql: String, input: String, safe: bool| {
                        let result = sqlite(&db, &sql, &input, safe)
                            .map_err(|error| Exception::throw_message(&ctx, &error.to_string()));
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
            let agent_dir = dir.to_owned();
            globals.set(
                "workflowHostAgent",
                Func::from(move |ctx: Ctx<'_>, action: String, input: String| {
                    let result = (|| {
                        let input = serde_json::from_str(&input)?;
                        crate::provider_jobs::workflow::call(&agent_dir, &action, &input)
                    })();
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
            finish(&ctx, &ready, deadline.get())?;
            Ok(())
        };
        setup().catch(&ctx).map_err(|error| error.to_string())?;
        Ok::<(), String>(())
    })?;
    let mut next_settings_check = Instant::now() + SETTINGS_INTERVAL;
    loop {
        let now = Instant::now();
        if now >= next_settings_check {
            if !crate::mcp_server::workflows_enabled(dir) {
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
                        .map_err(|error| error.to_string())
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
    Ok(())
}

/// Debug builds only, for crash tests: once a statement containing
/// `T3CODE_TEST_WORKFLOW_EXIT_AFTER` (whitespace collapsed) has been committed, the server exits
/// at once, without destructors or the engine's next write.
#[cfg(debug_assertions)]
fn exit_after(db: &Connection, sql: &str, armed: &Cell<bool>) {
    static AT: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
        std::env::var("T3CODE_TEST_WORKFLOW_EXIT_AFTER")
            .ok()
            .filter(|at| !at.is_empty())
    });
    let Some(at) = AT.as_deref() else { return };
    let sql = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    if sql.contains(at) {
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
