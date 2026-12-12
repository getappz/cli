use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant};

struct Fixture {
    root: tempfile::TempDir,
    base: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().join("T3 home");
        fs::create_dir(&base).unwrap();
        Self { root, base }
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_appz-code"));
        c.current_dir(self.root.path())
            .env("T3CODE_HOME", &self.base)
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("LOCALAPPDATA", self.root.path().join("appdata"))
            .env("SystemRoot", self.root.path())
            .env("USERNAME", "fixture")
            .env("USERDOMAIN", "T3")
            .env("PATH", self.root.path().join("tools"))
            .env("NO_COLOR", "1")
            .env("T3_TEST_CALLS", self.root.path().join("calls"));
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }
    fn status(&self) -> Value {
        let o = self.run(&["status", "--json"]);
        assert!(o.status.success(), "{:?}", o.stderr);
        serde_json::from_slice(&o.stdout).unwrap()
    }
    fn manager(&self) {
        let dir = if cfg!(windows) {
            self.root.path().join("System32")
        } else {
            self.root.path().join("tools")
        };
        fs::create_dir_all(&dir).unwrap();
        let exe = if cfg!(windows) {
            "schtasks.exe"
        } else if cfg!(target_os = "macos") {
            "launchctl"
        } else {
            "systemctl"
        };
        let stub = self.root.path().join("manager.rs");
        fs::write(&stub,r#"use std::{env,fs::OpenOptions,io::Write};
fn main(){let a=env::args().skip(1).collect::<Vec<_>>().join(" ");
if env::current_exe().unwrap().file_name().unwrap()=="id"{println!("1000");return;}
writeln!(OpenOptions::new().create(true).append(true).open(env::var_os("T3_TEST_CALLS").unwrap()).unwrap(),"{a}").unwrap();
if a.contains("is-enabled"){println!("enabled");}
if a.contains("is-active"){println!("active");}
if a.contains("--property=Linger"){println!("yes");}
if let Some(unit) = env::var_os("T3_TEST_UNIT") {
    let mut lease = unit;
    lease.push(".selection-lock");
    let runtime = std::path::PathBuf::from(env::var_os("T3CODE_HOME").unwrap()).join("runtime");
    assert!(!std::path::Path::new(&lease).exists());
    assert!(!runtime.join("service-state.json.selection-lock").exists());
    if env::var("T3_TEST_RESELECT_ON").is_ok_and(|step| a.contains(&step)) {
        std::fs::write(runtime.join("service-state.json"), "{\"protocol\":4,\"activeVersion\":\"999.0.0\"}").unwrap();
        std::fs::write(runtime.join(".restart-pending"), "999.0.0\n").unwrap();
    }
}
if env::var("T3_TEST_FAIL").is_ok_and(|v|a.contains(&v)){std::process::exit(1);}}
"#).unwrap();
        let built = Command::new("rustc")
            .args(["--edition", "2024"])
            .arg(&stub)
            .arg("-o")
            .arg(dir.join(exe))
            .status()
            .unwrap();
        assert!(built.success());
        if cfg!(target_os = "macos") {
            fs::copy(dir.join(exe), dir.join("id")).unwrap();
        }
        if cfg!(target_os = "linux") {
            fs::copy(dir.join(exe), dir.join("sudo")).unwrap();
            fs::copy(dir.join(exe), dir.join("loginctl")).unwrap();
        }
    }
    fn unit(&self) -> PathBuf {
        self.root.path().join(if cfg!(windows) {
            "appdata/t3code/t3code-task.xml"
        } else if cfg!(target_os = "macos") {
            "Library/LaunchAgents/com.t3tools.t3code.service.plist"
        } else {
            "config/systemd/user/t3code.service"
        })
    }

    fn node_candidate(&self, version: &str) -> PathBuf {
        let dir = self.base.join("runtime/versions").join(version);
        fs::create_dir_all(&dir).unwrap();
        let executable = if cfg!(windows) {
            "appz-code.exe"
        } else {
            "appz-code"
        };
        fs::write(dir.join(executable), "fixture candidate").unwrap();
        dir
    }

    fn native_candidate(&self, version: &str, body: &str) {
        let dir = self.base.join("runtime/standalone").join(version);
        fs::create_dir_all(&dir).unwrap();
        let executable = if cfg!(windows) {
            "appz-code.exe"
        } else {
            "appz-code"
        };
        let source = self.root.path().join("candidate.rs");
        fs::write(
            &source,
            format!(
                r#"fn main() {{ eprintln!("T3CODE-STANDALONE-RUST/1/v{version}/END"); {body} }}"#,
            ),
        )
        .unwrap();
        assert!(
            Command::new("rustc")
                .arg(&source)
                .arg("-o")
                .arg(dir.join(executable))
                .status()
                .unwrap()
                .success()
        );
    }
}

struct Launcher(Child);

impl Drop for Launcher {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn launch(f: &Fixture) -> Launcher {
    let stderr = fs::File::create(f.root.path().join("launcher-stderr")).unwrap();
    let mut cmd = f.cmd();
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        cmd.env("SystemRoot", system_root);
    }
    Launcher(
        cmd.arg("__service-launcher")
            .env("T3CODE_HOST", "127.0.0.1")
            .env_remove("T3CODE_PORT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(stderr)
            .spawn()
            .unwrap(),
    )
}

fn await_launch(f: &Fixture, launcher: &mut Launcher, condition: impl Fn() -> bool) {
    await_launch_within(f, launcher, Duration::from_secs(20), condition);
}

fn await_launch_within(
    f: &Fixture,
    launcher: &mut Launcher,
    timeout: Duration,
    condition: impl Fn() -> bool,
) {
    let deadline = Instant::now() + timeout;
    while !condition() {
        assert!(
            launcher.0.try_wait().unwrap().is_none(),
            "launcher exited: {}",
            fs::read_to_string(f.root.path().join("launcher-stderr")).unwrap()
        );
        assert!(
            Instant::now() < deadline,
            "launcher timed out: {}",
            fs::read_to_string(f.root.path().join("launcher-stderr")).unwrap()
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn await_exit(launcher: &mut Launcher) -> ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = launcher.0.try_wait().unwrap() {
            return status;
        }
        assert!(Instant::now() < deadline, "launcher did not stop");
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn launcher_holds_serving_lock_until_shutdown() {
    let f = Fixture::new();
    let serving = f.base.join("runtime/service-serving.lock");
    let runtime = f.base.join("userdata/server-runtime.json");
    fs::create_dir_all(runtime.parent().unwrap()).unwrap();
    fs::write(&runtime, format!(r#"{{"pid":{}}}"#, std::process::id())).unwrap();
    let mut launcher = launch(&f);
    await_launch(&f, &mut launcher, || {
        fs::read(&runtime)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|runtime| runtime["ownerId"].is_string())
    });
    let lock = rusqlite::Connection::open(&serving).unwrap();
    lock.busy_timeout(Duration::ZERO).unwrap();
    assert_eq!(
        lock.execute_batch("BEGIN EXCLUSIVE")
            .unwrap_err()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy),
    );
    #[cfg(unix)]
    {
        assert_eq!(
            unsafe { libc::kill(launcher.0.id() as i32, libc::SIGTERM) },
            0
        );
        assert!(await_exit(&mut launcher).success());
        assert!(!runtime.exists());
    }
    #[cfg(windows)]
    drop(launcher);
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let owner = rusqlite::Connection::open(f.base.join("userdata/server-owner.sqlite")).unwrap();
    owner.busy_timeout(Duration::from_secs(5)).unwrap();
    owner.execute_batch("BEGIN EXCLUSIVE").unwrap();
}

#[test]
fn launcher_releases_serving_lock_when_another_server_owns_the_home() {
    let f = Fixture::new();
    let userdata = f.base.join("userdata");
    fs::create_dir(&userdata).unwrap();
    let owner = rusqlite::Connection::open(userdata.join("server-owner.sqlite")).unwrap();
    owner.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let mut launcher = launch(&f);
    let serving = f.base.join("runtime/service-serving.lock");
    await_launch(&f, &mut launcher, || {
        fs::read_to_string(f.root.path().join("launcher-stderr"))
            .unwrap()
            .contains("This service starts again once it stops.")
    });
    let lock = rusqlite::Connection::open(&serving).unwrap();
    lock.busy_timeout(Duration::from_secs(5)).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    assert!(launcher.0.try_wait().unwrap().is_none());
    assert!(!userdata.join("server-runtime.json").exists());
    #[cfg(windows)]
    {
        let lifetime_path = f.base.join("runtime/service-launcher.lock");
        assert!(lifetime_path.is_file());
        let lifetime = rusqlite::Connection::open(lifetime_path).unwrap();
        lifetime.busy_timeout(Duration::ZERO).unwrap();
        assert_eq!(
            lifetime
                .execute_batch("BEGIN EXCLUSIVE")
                .unwrap_err()
                .sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseBusy),
        );
        drop(launcher);
        lifetime.execute_batch("BEGIN EXCLUSIVE").unwrap();
    }
}

#[cfg(windows)]
#[test]
fn launcher_waits_for_the_previous_launcher_before_reading_the_selection() {
    let f = Fixture::new();
    let runtime = f.base.join("runtime");
    fs::create_dir(&runtime).unwrap();
    let previous = rusqlite::Connection::open(runtime.join("service-launcher.lock")).unwrap();
    previous.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let selection = runtime.join("service-state.json");
    fs::write(&selection, r#"{"protocol":4,"activeVersion":"1.0.0"}"#).unwrap();
    let marker = runtime.join(".restart-pending");
    fs::write(&marker, "2.0.0\n").unwrap();

    let mut next = launch(&f);
    std::thread::sleep(Duration::from_millis(750));
    assert!(next.0.try_wait().unwrap().is_none());
    assert!(!runtime.join("service-serving.lock").exists());
    fs::write(&selection, r#"{"protocol":4,"activeVersion":"2.0.0"}"#).unwrap();
    drop(previous);

    assert_eq!(await_exit(&mut next).code(), Some(1));
    let stderr = fs::read_to_string(f.root.path().join("launcher-stderr")).unwrap();
    assert!(
        stderr.contains("active standalone service executable is missing"),
        "{stderr}"
    );
    assert!(!marker.exists());
}

#[test]
fn launcher_acknowledges_only_restart_markers_for_the_active_version_or_older() {
    let f = Fixture::new();
    let runtime = f.base.join("runtime");
    let marker = runtime.join(".restart-pending");
    fs::create_dir(&runtime).unwrap();
    fs::write(
        runtime.join("service-state.json"),
        r#"{"protocol":4,"activeVersion":"2.0.0"}"#,
    )
    .unwrap();

    for (awaited, retained) in [
        (" 1.0.0\n", false),
        ("2.0.0+other-build\n", false),
        ("\u{feff}2.0.0\n", false),
        ("2.0.1-rc.1\n", true),
        ("v2.0.0\n", true),
        ("\u{0085}2.0.0\n", true),
    ] {
        fs::write(&marker, awaited).unwrap();
        let result = f.run(&["__service-launcher"]);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1));
        assert!(
            stderr.contains("active standalone service executable is missing"),
            "{stderr}"
        );
        if retained {
            assert_eq!(fs::read_to_string(&marker).unwrap(), awaited);
        } else {
            assert!(!marker.exists(), "restart marker retained for {awaited:?}");
        }
    }
}

#[test]
fn launcher_preserves_the_restart_marker_when_the_update_record_changes() {
    let f = Fixture::new();
    let runtime = f.base.join("runtime");
    let selection = runtime.join("service-state.json");
    let marker = runtime.join(".restart-pending");
    let lease = runtime.join("service-state.json.selection-lock");
    let owner = lease.join(format!("{}.unknown.fixture", std::process::id()));
    fs::create_dir_all(&lease).unwrap();
    fs::write(&owner, "").unwrap();
    let state = r#"{"protocol":4,"activeVersion":"2.0.0","update":{"id":"trial-before","status":"failed","fromVersion":"2.0.0","targetVersion":"3.0.0"}}"#;
    fs::write(&selection, state).unwrap();
    fs::write(&marker, "2.0.0\n").unwrap();

    let mut launcher = launch(&f);
    await_launch(&f, &mut launcher, || {
        fs::read_dir(&runtime).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("service-state.json.selection-lock.")
        })
    });
    fs::write(&selection, state.replace("trial-before", "trial-after")).unwrap();
    fs::remove_file(owner).unwrap();
    assert_eq!(await_exit(&mut launcher).code(), Some(1));
    let stderr = fs::read_to_string(f.root.path().join("launcher-stderr")).unwrap();
    assert!(
        stderr.contains("active standalone service executable is missing"),
        "{stderr}"
    );
    assert!(!stderr.contains("Could not clear"), "{stderr}");
    assert_eq!(fs::read_to_string(marker).unwrap(), "2.0.0\n");
}

#[test]
fn launcher_preserves_an_unfinished_service_update_and_its_database() {
    let f = Fixture::new();
    fs::write(
        f.node_candidate("999.0.0-rc.1").join(".install-complete"),
        "\u{feff}999.0.0-rc.1\n",
    )
    .unwrap();
    let selection = f.base.join("runtime/service-state.json");
    let database = f.base.join("data/statev2.sqlite");
    fs::create_dir_all(selection.parent().unwrap()).unwrap();
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    fs::write(&database, "trial database contents").unwrap();
    let state = serde_json::json!({
        "protocol": 4, "activeVersion": env!("CARGO_PKG_VERSION"),
        "update": { "id": "fixture-trial", "status": "pending", "dbPath": database,
                    "fromVersion": env!("CARGO_PKG_VERSION"), "targetVersion": "999.0.0-rc.1" },
    })
    .to_string();
    fs::write(&selection, &state).unwrap();
    let backup = f.base.join("runtime/db-backup/fixture-trial");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join("database"), "preserved snapshot").unwrap();
    let run = |message: &str| {
        let result = f.run(&["__service-launcher"]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains(message),
            "{result:?}"
        );
        assert_eq!(fs::read_to_string(&selection).unwrap(), state);
        assert_eq!(
            fs::read_to_string(&database).unwrap(),
            "trial database contents"
        );
        assert!(!f.base.join("userdata/statev2.sqlite").exists());
    };
    run("A service update is pending.");
    fs::remove_file(backup.join("database")).unwrap();
    fs::write(backup.join(".restore-pending"), "").unwrap();
    run("The staged database restore for update fixture-trial must finish");

    let service_log = f.root.path().join("service.log");
    let logged = f.run(&[
        "__service-launcher",
        "--log-file",
        service_log.to_str().unwrap(),
    ]);
    assert_eq!(logged.status.code(), Some(1), "{logged:?}");
    assert!(
        fs::read_to_string(service_log)
            .unwrap()
            .contains("[service-launcher] The staged database restore")
    );

    let direct_log = f.root.path().join("direct.log");
    let mut direct = Launcher(
        f.cmd()
            .args(["serve", "--no-browser"])
            .stdout(Stdio::null())
            .stderr(fs::File::create(&direct_log).unwrap())
            .spawn()
            .unwrap(),
    );
    assert_eq!(await_exit(&mut direct).code(), Some(1));
    assert!(
        fs::read_to_string(direct_log)
            .unwrap()
            .contains("The staged database restore")
    );
    assert!(!f.base.join("userdata/statev2.sqlite").exists());
    assert_eq!(
        fs::read_to_string(&database).unwrap(),
        "trial database contents"
    );
}

#[test]
fn launcher_finishes_an_interrupted_database_restore_before_starting_the_previous_version() {
    let f = Fixture::new();
    let runtime = f.base.join("runtime");
    let selection = runtime.join("service-state.json");
    let backup = runtime.join("db-backup/fixture-trial");
    let database = f.base.join("userdata/statev2.sqlite");
    fs::create_dir_all(&backup).unwrap();
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    let state = serde_json::json!({
        "protocol": 4, "activeVersion": "1.0.0",
        "update": { "id": "fixture-trial", "status": "pending", "dbPath": database,
                    "fromVersion": "1.0.0", "targetVersion": "999.0.0" },
    });
    fs::write(&selection, state.to_string()).unwrap();
    fs::write(&database, "trial database").unwrap();
    fs::write(database.with_extension("sqlite-wal"), "trial WAL").unwrap();
    fs::write(database.with_extension("sqlite-shm"), "trial SHM").unwrap();
    fs::write(backup.join("database"), "previous database").unwrap();
    fs::write(backup.join(".restore-pending"), "").unwrap();

    fs::create_dir(backup.join("database-wal")).unwrap();
    let result = f.run(&["__service-launcher"]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("is not a regular file"));
    assert_eq!(fs::read_to_string(&database).unwrap(), "trial database");
    assert!(backup.join(".restore-pending").exists());
    fs::remove_dir(backup.join("database-wal")).unwrap();
    fs::write(backup.join("database-wal"), "previous WAL").unwrap();

    let owner = rusqlite::Connection::open(f.base.join("userdata/server-owner.sqlite")).unwrap();
    owner.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let log = f.root.path().join("launcher-stderr");
    let mut waiting = Launcher(
        f.cmd()
            .arg("__service-launcher")
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    await_launch(&f, &mut waiting, || {
        fs::read_to_string(&log)
            .unwrap()
            .contains("Waiting to restore the database")
    });
    assert_eq!(fs::read_to_string(&database).unwrap(), "trial database");
    assert!(backup.join(".restore-pending").exists());
    drop(waiting);
    drop(owner);

    fs::write(&database, "partially restored database").unwrap();
    let database_alias = f.base.join("userdata/linked-database.sqlite");
    fs::hard_link(&database, &database_alias).unwrap();
    let result = f.run(&["__service-launcher"]);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(
        stderr.contains("active standalone service executable is missing"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(&database).unwrap(), "previous database");
    assert_eq!(
        fs::read_to_string(database_alias).unwrap(),
        "previous database"
    );
    assert_eq!(
        fs::read_to_string(database.with_extension("sqlite-wal")).unwrap(),
        "previous WAL"
    );
    assert!(!database.with_extension("sqlite-shm").exists());
    let recovered: Value = serde_json::from_slice(&fs::read(selection).unwrap()).unwrap();
    assert_eq!(recovered["activeVersion"], "1.0.0");
    assert_eq!(
        recovered["update"],
        serde_json::json!({
            "id": "fixture-trial", "status": "failed", "reason": "rollback-interrupted",
            "fromVersion": "1.0.0", "targetVersion": "999.0.0",
        })
    );
    assert!(!backup.exists());
}

#[test]
fn launcher_rolls_back_when_the_staged_candidate_is_missing_or_incomplete() {
    for snapshot_exists in [false, true] {
        let f = Fixture::new();
        let runtime = f.base.join("runtime");
        let selection = runtime.join("service-state.json");
        let database = f.base.join("userdata/statev2.sqlite");
        let backup = runtime.join("db-backup/fixture-trial");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::write(&database, "current database").unwrap();
        if snapshot_exists {
            fs::create_dir(f.node_candidate("2.0.0").join(".install-complete")).unwrap();
            let native = runtime.join("standalone/2.0.0");
            fs::create_dir_all(&native).unwrap();
            let executable = if cfg!(windows) {
                "appz-code.exe"
            } else {
                "appz-code"
            };
            fs::write(native.join(executable), "").unwrap();
            fs::create_dir_all(&backup).unwrap();
            fs::write(backup.join("database"), "previous database").unwrap();
        }
        let state = serde_json::json!({
            "protocol": 4, "activeVersion": "1.0.0",
            "update": { "id": "fixture-trial", "status": "pending", "dbPath": database,
                        "fromVersion": "1.0.0", "targetVersion": "2.0.0" },
        });
        fs::write(&selection, state.to_string()).unwrap();

        let result = f.run(&["__service-launcher"]);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("active standalone service executable is missing"),
            "{stderr}"
        );
        let recovered: Value = serde_json::from_slice(&fs::read(selection).unwrap()).unwrap();
        assert_eq!(recovered["activeVersion"], "1.0.0");
        assert_eq!(recovered["update"]["status"], "failed");
        assert_eq!(recovered["update"]["reason"], "target-runtime-missing");
        assert_eq!(
            fs::read_to_string(database).unwrap(),
            if snapshot_exists {
                "previous database"
            } else {
                "current database"
            }
        );
        assert!(!backup.exists());
    }
}

#[test]
fn launcher_creates_one_snapshot_before_a_staged_update_trial() {
    let f = Fixture::new();
    f.native_candidate(
        "2.0.0",
        r#"
        let home = std::path::PathBuf::from(std::env::var_os("T3CODE_HOME").unwrap());
        std::fs::write(home.join("runtime/candidate-started"), "").unwrap();
        loop { std::thread::sleep(std::time::Duration::from_secs(1)); }
    "#,
    );
    let runtime = f.base.join("runtime");
    let started = runtime.join("candidate-started");
    let selection = runtime.join("service-state.json");
    let backup = runtime.join("db-backup/fixture-trial");
    let staging = runtime.join("db-backup/fixture-trial.standalone-staging");
    let database = f.base.join("userdata/statev2.sqlite");
    let wal = database.with_extension("sqlite-wal");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    fs::create_dir_all(&staging).unwrap();
    fs::write(staging.join("database"), "abandoned incomplete copy").unwrap();
    fs::write(&database, "active database").unwrap();
    fs::write(&wal, "active WAL").unwrap();
    let state = serde_json::json!({
        "protocol": 4, "activeVersion": "1.0.0",
        "update": { "id": "fixture-trial", "status": "pending", "dbPath": database,
                    "fromVersion": "1.0.0", "targetVersion": "2.0.0" },
    });
    fs::write(&selection, state.to_string()).unwrap();

    let run = || {
        let mut launcher = launch(&f);
        await_launch_within(&f, &mut launcher, Duration::from_secs(60), || {
            started.is_file()
        });
        assert_eq!(fs::read_to_string(&selection).unwrap(), state.to_string());
        assert_eq!(
            fs::read_to_string(backup.join("database")).unwrap(),
            "active database"
        );
        assert_eq!(
            fs::read_to_string(backup.join("database-wal")).unwrap(),
            "active WAL"
        );
        assert!(!backup.join("database-shm").exists());
        assert!(!staging.exists());
        drop(launcher);
        fs::remove_file(&started).unwrap();
    };
    run();
    fs::write(&database, "changed after the snapshot").unwrap();
    fs::write(&wal, "changed WAL").unwrap();
    run();
    assert_eq!(
        fs::read_to_string(&database).unwrap(),
        "changed after the snapshot"
    );

    fs::create_dir(backup.join("database-shm")).unwrap();
    let result = f.run(&["__service-launcher"]);
    assert!(String::from_utf8_lossy(&result.stderr).contains("is not a regular file"));
    assert_eq!(
        fs::read_to_string(backup.join("database")).unwrap(),
        "active database"
    );
}

#[test]
fn trial_server_waits_for_a_commit_message_and_a_committed_selection() {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    use std::cell::RefCell;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    for (authenticate_controller, commit_selection) in [(false, false), (true, false), (true, true)]
    {
        let f = Fixture::new();
        let version = env!("CARGO_PKG_VERSION");
        let runtime = f.base.join("runtime");
        let selection = runtime.join("service-state.json");
        let backup = runtime.join("db-backup/fixture-trial");
        let database = f.base.join("userdata/statev2.sqlite");
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("PRAGMA user_version = 0").unwrap();
        drop(db);
        fs::copy(&database, backup.join("database")).unwrap();
        let mut state = serde_json::json!({
            "protocol": 4, "activeVersion": "0.0.1",
            "update": { "id": "fixture-trial", "status": "pending", "dbPath": database,
                        "fromVersion": "0.0.1", "targetVersion": version },
        });
        fs::write(&selection, state.to_string()).unwrap();
        let owner = rusqlite::Connection::open(runtime.join("service-serving.lock")).unwrap();
        owner.execute_batch("BEGIN EXCLUSIVE").unwrap();

        let control = TcpListener::bind("127.0.0.1:0").unwrap();
        control.set_nonblocking(true).unwrap();
        let token = "2bdbbf40-3180-47a8-ba5f-9f9a8801372b";
        let context = serde_json::json!({
            "port": control.local_addr().unwrap().port(), "token": token, "updateId": "fixture-trial",
        });
        let log = f.root.path().join("launcher-stderr");
        let mut cmd = f.cmd();
        if let Some(system_root) = std::env::var_os("SystemRoot") {
            cmd.env("SystemRoot", system_root);
        }
        cmd.args(["serve", "--no-browser"])
            .env("T3CODE_HOST", "127.0.0.1")
            .env_remove("T3CODE_PORT")
            .env("T3_STANDALONE_TRIAL", context.to_string());
        if !authenticate_controller {
            let snapshot = backup.join("database");
            fs::remove_file(&snapshot).unwrap();
            fs::hard_link(&database, &snapshot).unwrap();
            let bad_snapshot = cmd.output().unwrap();
            assert!(String::from_utf8_lossy(&bad_snapshot.stderr).contains("overlapping paths"));
            fs::remove_file(&snapshot).unwrap();
            fs::copy(&database, snapshot).unwrap();
        }
        let mut trial = Launcher(
            cmd.stdout(Stdio::null())
                .stderr(fs::File::create(&log).unwrap())
                .spawn()
                .unwrap(),
        );
        let accepted = RefCell::new(None);
        await_launch(&f, &mut trial, || match control.accept() {
            Ok((socket, _)) => {
                accepted.replace(Some(socket));
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(error) => panic!("{error}"),
        });
        let mut control = accepted.into_inner().unwrap();
        control.set_nonblocking(false).unwrap();
        control
            .set_read_timeout(Some(Duration::from_secs(15)))
            .unwrap();
        let mut reader = BufReader::new(control.try_clone().unwrap());
        let mut receive = || {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        };
        let hello = receive();
        assert_eq!(hello["type"], "hello");
        let proof = |kind: &str| {
            let mut mac = Hmac::<Sha256>::new_from_slice(token.as_bytes()).unwrap();
            mac.update(kind.as_bytes());
            mac.update(b"\0fixture-trial");
            serde_json::json!(mac.finalize().into_bytes().as_slice())
        };
        assert_eq!(hello["proof"], proof("hello"));
        assert!(hello.get("token").is_none());
        writeln!(
            control,
            "{}",
            serde_json::json!({
                "type": "start", "updateId": "fixture-trial", "proof":
                    if authenticate_controller { proof("start") } else { hello["proof"].clone() },
            })
        )
        .unwrap();
        if !authenticate_controller {
            assert_eq!(await_exit(&mut trial).code(), Some(1));
            assert!(
                fs::read_to_string(log)
                    .unwrap()
                    .contains("unexpected control message")
            );
            let db = rusqlite::Connection::open(&database).unwrap();
            let migrated: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'native_provider_jobs')",
                [], |row| row.get(0),
            ).unwrap();
            assert!(!migrated);
            continue;
        }
        let prepared = receive();
        assert_eq!(prepared["type"], "prepared");
        assert_eq!(prepared["updateId"], "fixture-trial");
        assert_eq!(prepared["version"], version);
        assert_eq!(prepared["proof"], proof("prepared"));
        let port = prepared["port"].as_u64().unwrap() as u16;
        let url = format!("http://127.0.0.1:{port}/.well-known/t3/environment");
        let http = ureq::AgentBuilder::new()
            .timeout(Duration::from_secs(3))
            .build();
        let mut waiting = TcpStream::connect(("127.0.0.1", port)).unwrap();
        waiting
            .set_read_timeout(Some(Duration::from_millis(200)))
            .unwrap();
        waiting
            .write_all(b"GET /.well-known/t3/environment HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let error = waiting.read(&mut [0]).unwrap_err();
        assert!(matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ));
        drop(waiting);
        let runtime_record = f.base.join("userdata/server-runtime.json");
        assert!(!runtime_record.exists());
        if commit_selection {
            state["activeVersion"] = version.into();
            state["update"]["status"] = "committed".into();
            fs::write(&selection, state.to_string()).unwrap();
        }
        writeln!(
            control,
            "{}",
            serde_json::json!({
                "type": "committed", "updateId": "fixture-trial", "proof": proof("committed"),
            })
        )
        .unwrap();
        if commit_selection {
            await_launch(&f, &mut trial, || http.get(&url).call().is_ok());
            assert!(runtime_record.exists());
        } else {
            assert_eq!(await_exit(&mut trial).code(), Some(1));
            assert!(
                fs::read_to_string(log)
                    .unwrap()
                    .contains("was not committed")
            );
            assert!(!runtime_record.exists());
        }
    }
}

#[test]
fn launcher_commits_a_native_trial_or_restores_the_snapshot_when_it_exits() {
    let current = env!("CARGO_PKG_VERSION");
    for fails in [false, true] {
        let f = Fixture::new();
        f.manager();
        assert!(f.run(&["service", "install"]).status.success());
        let runtime = f.base.join("runtime");
        let selection = runtime.join("service-state.json");
        let backup = runtime.join("db-backup/native-trial");
        let database = f.base.join("userdata/statev2.sqlite");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        let db = rusqlite::Connection::open(&database).unwrap();
        db.execute_batch("PRAGMA user_version = 0").unwrap();
        drop(db);
        let (previous, target) = if fails {
            (current, "999.0.0")
        } else {
            ("0.0.1", current)
        };
        if fails {
            f.native_candidate(target, "std::process::exit(17);");
            fs::create_dir_all(&backup).unwrap();
            fs::copy(&database, backup.join("database")).unwrap();
            fs::write(backup.join(".trial-started"), "").unwrap();
            rusqlite::Connection::open(&database)
                .unwrap()
                .execute_batch("CREATE TABLE trial_only (value INTEGER)")
                .unwrap();
        }
        let state = serde_json::json!({
            "protocol": 4, "activeVersion": previous,
            "update": { "id": "native-trial", "status": "pending", "fromVersion": previous,
                        "targetVersion": target, "dbPath": database },
        });
        fs::write(&selection, state.to_string()).unwrap();

        let mut launcher = launch(&f);
        let record = f.base.join("userdata/server-runtime.json");
        await_launch_within(&f, &mut launcher, Duration::from_secs(60), || {
            record.is_file() && !backup.exists()
        });
        let selected: Value = serde_json::from_slice(&fs::read(&selection).unwrap()).unwrap();
        assert_eq!(selected["activeVersion"], current);
        if fails {
            assert_eq!(selected["update"]["status"], "rolled-back");
            assert_eq!(selected["update"]["reason"], "candidate-exited:17");
            let db = rusqlite::Connection::open(&database).unwrap();
            let trial_data: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = 'trial_only')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(!trial_data);
        } else {
            assert_eq!(selected["update"]["status"], "committed");
        }
    }
}

#[test]
fn native_server_requests_activation_and_reports_rollback_on_reconnect() {
    use serde_json::json;
    use tungstenite::{Message, connect};

    let f = Fixture::new();
    f.manager();
    assert!(f.run(&["service", "install"]).status.success());
    let target = "999.0.0";
    f.native_candidate(
        target,
        r#"
        if std::env::args().nth(1).as_deref() == Some("__service-preflight") {
            println!("{{\"status\":\"ready\",\"version\":\"999.0.0\"}}");
        } else {
            std::process::exit(17);
        }
    "#,
    );
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    fs::write(f.base.join("service.env"), format!("T3CODE_PORT={port}\n")).unwrap();
    let mut launcher = launch(&f);
    let runtime = f.base.join("userdata/server-runtime.json");
    let read_json =
        |path: &Path| -> Option<Value> { serde_json::from_slice(&fs::read(path).ok()?).ok() };
    await_launch_within(&f, &mut launcher, Duration::from_secs(60), || {
        runtime.is_file()
    });
    let old_pid = read_json(&runtime).unwrap()["pid"].clone();
    let mut pair = f.cmd();
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        pair.env("SystemRoot", system_root);
    }
    let pair = pair
        .args([
            "pair",
            "--scope",
            "orchestration:read",
            "--scope",
            "environment:maintain",
        ])
        .output()
        .unwrap();
    assert!(
        pair.status.success(),
        "{}",
        String::from_utf8_lossy(&pair.stderr)
    );
    let text = String::from_utf8(pair.stdout).unwrap();
    let credential = text
        .lines()
        .find_map(|line| line.strip_prefix("Token: "))
        .unwrap();
    let http = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(10))
        .build();
    let origin = format!("http://127.0.0.1:{port}");
    let listening = || {
        http.get(&format!("{origin}/.well-known/t3/environment"))
            .call()
            .is_ok()
    };
    await_launch(&f, &mut launcher, listening);
    let authenticated = http
        .post(&format!("{origin}/api/auth/browser-session"))
        .set("Content-Type", "application/json")
        .send_string(&json!({"credential": credential}).to_string())
        .unwrap();
    let cookie = authenticated
        .header("Set-Cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let open = || {
        let ticket: Value = serde_json::from_str(
            &http
                .post(&format!("{origin}/api/auth/websocket-ticket/rpc"))
                .set("Cookie", cookie)
                .call()
                .unwrap()
                .into_string()
                .unwrap(),
        )
        .unwrap();
        let (mut socket, _) = connect(format!(
            "ws://127.0.0.1:{port}/ws?orchestrationProtocol=2&wsTicket={}",
            ticket["ticket"].as_str().unwrap()
        ))
        .unwrap();
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_mut() {
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
        }
        socket
    };

    let mut ws = open();
    ws.send(Message::Text(
        json!({"_tag":"Request", "id":"update", "tag":"server.updateServerWithProgress",
        "headers":[], "payload":{"targetVersion":target}})
        .to_string()
        .into(),
    ))
    .unwrap();
    for stage in ["downloading", "installing"] {
        let message: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(
            message["values"][0],
            json!({"type":"progress", "stage":stage}),
            "{message}"
        );
        ws.send(Message::Text(
            r#"{"_tag":"Ack","requestId":"update"}"#.into(),
        ))
        .unwrap();
    }
    let complete: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(complete["values"][0]["type"], "complete");
    let result = &complete["values"][0]["result"];
    assert_eq!(result["targetVersion"], target);
    let id = result["updateId"].as_str().unwrap();
    ws.send(Message::Text(
        r#"{"_tag":"Ack","requestId":"update"}"#.into(),
    ))
    .unwrap();
    let finished: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(finished["exit"]["_tag"], "Success");
    drop(ws);

    let selection = f.base.join("runtime/service-state.json");
    await_launch_within(&f, &mut launcher, Duration::from_secs(60), || {
        read_json(&selection).is_some_and(|state| state["update"]["status"] == "rolled-back")
            && read_json(&runtime).is_some_and(|state| state["pid"] != old_pid)
            && listening()
    });
    let mut ws = open();
    ws.send(Message::Text(r#"{"_tag":"Request","id":"ready","tag":"subscribeServerLifecycle","headers":[],"payload":{}}"#.into())).unwrap();
    let lifecycle: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
    assert_eq!(
        lifecycle["values"][1]["payload"]["updateOutcome"],
        json!({
            "id": id, "fromVersion": env!("CARGO_PKG_VERSION"), "targetVersion": target,
            "status": "rolled-back", "reason": "candidate-exited:17"
        })
    );
}

#[test]
fn launcher_applies_an_update_requested_by_the_active_node_server() {
    let Ok(node) = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
    else {
        return;
    };
    assert!(node.status.success());
    let f = Fixture::new();
    let target = env!("CARGO_PKG_VERSION");
    f.manager();
    assert!(f.run(&["service", "install"]).status.success());
    let runtime = f.base.join("runtime");
    let selection = runtime.join("service-state.json");
    let database = f.base.join("userdata/statev2.sqlite");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("PRAGMA user_version = 0")
        .unwrap();
    let active = runtime.join("versions/0.0.1");
    fs::create_dir_all(&active).unwrap();
    let executable = if cfg!(windows) {
        "appz-code.exe"
    } else {
        "appz-code"
    };
    fs::copy(
        String::from_utf8_lossy(&node.stdout).trim(),
        active.join(executable),
    )
    .unwrap();
    fs::write(active.join(".install-complete"), "0.0.1\n").unwrap();
    fs::write(&selection, r#"{"protocol":4,"activeVersion":"0.0.1"}"#).unwrap();
    fs::write(f.root.path().join("serve"), format!(r#"
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const base = process.env.T3CODE_HOME;
const request = (dbPath) => process.send({{ type: 'request-update', targetVersion: '{target}', dbPath }});
let rejected = false;
process.on('message', (message) => {{
  if (message.type === 'update-rejected') {{
    assert.equal(rejected, false);
    rejected = true;
    request(path.join(base, 'userdata/statev2.sqlite'));
  }} else if (message.type === 'update-accepted') {{
    assert.ok(rejected);
    const selected = JSON.parse(fs.readFileSync(path.join(base, 'runtime/service-state.json')));
    assert.equal(selected.activeVersion, '0.0.1');
    assert.equal(selected.update.status, 'pending');
    assert.equal(selected.update.id, message.updateId);
    fs.writeFileSync(path.join(base, 'runtime/request-acknowledged'), message.updateId);
  }} else if (message.type === 'stop') {{
    assert.ok(fs.existsSync(path.join(base, 'runtime/request-acknowledged')));
    fs.writeFileSync(path.join(base, 'runtime/stopped-for-update'), 'stopped');
    process.exit(0);
  }}
}});
request('statev2.sqlite');
"#)).unwrap();

    let mut launcher = launch(&f);
    await_launch_within(&f, &mut launcher, Duration::from_secs(20), || {
        f.base.join("userdata/server-runtime.json").is_file()
    });
    let selected: Value = serde_json::from_slice(&fs::read(&selection).unwrap()).unwrap();
    assert_eq!(selected["activeVersion"], target);
    assert_eq!(selected["update"]["status"], "committed");
    assert_eq!(
        selected["update"]["id"],
        fs::read_to_string(runtime.join("request-acknowledged")).unwrap()
    );
    assert!(runtime.join("stopped-for-update").is_file());
}

#[test]
fn launcher_commits_and_restarts_a_node_backed_candidate() {
    let Ok(node) = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
    else {
        return;
    };
    if !node.status.success() {
        return;
    }
    let f = Fixture::new();
    let runtime = f.base.join("runtime");
    let selection = runtime.join("service-state.json");
    let database = f.base.join("userdata/statev2.sqlite");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    fs::write(&database, "fixture database").unwrap();
    let candidate = runtime.join("versions/2.0.0");
    fs::create_dir_all(&candidate).unwrap();
    let executable = if cfg!(windows) {
        "appz-code.exe"
    } else {
        "appz-code"
    };
    fs::copy(
        String::from_utf8_lossy(&node.stdout).trim(),
        candidate.join(executable),
    )
    .unwrap();
    let companion = if cfg!(windows) {
        "t3-native.exe"
    } else {
        "t3-native"
    };
    let companion = candidate.join(companion);
    fs::write(&companion, "fixture ownership helper").unwrap();
    fs::write(candidate.join(".install-complete"), "2.0.0\n").unwrap();
    fs::write(f.root.path().join("serve"), r#"
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const { spawn } = require('node:child_process');
const base = process.env.T3CODE_HOME;
const context = JSON.parse(process.env.T3_SERVICE_LAUNCHER_CONTEXT);
assert.equal(context.protocol, 3);
assert.equal(context.childVersion, '2.0.0');
assert.equal(context.update.id, context.update.status === 'rolled-back' ? 'failed-rust-trial' : 'node-trial');
const publish = () => {
  const selected = JSON.parse(fs.readFileSync(path.join(base, 'runtime/service-state.json'), 'utf8'));
  assert.equal(selected.activeVersion, '2.0.0');
  assert.equal(selected.update.status, context.update.status === 'pending' ? 'committed' : context.update.status);
  fs.writeFileSync(path.join(base, 'userdata/server-runtime.json'), context.update.status);
};
if (context.update.status === 'pending') {
  process.on('message', (message) => {
    assert.deepEqual(message, { type: 'committed', updateId: 'node-trial' });
    publish();
  });
  const competingWriter = path.join(base, 'runtime/competing-writer');
  if (fs.existsSync(competingWriter)) {
    fs.writeFileSync(context.update.dbPath, 'new data from a competing writer');
  }
  const ownership = spawn(process.env.T3CODE_RUST_OWNERSHIP,
    ['__hold-ownership', path.join(base, 'userdata/server-owner.sqlite')],
    { stdio: ['pipe', 'pipe', 'inherit'], windowsHide: true });
  ownership.stdout.once('data', (data) => {
    if (fs.existsSync(competingWriter)) {
      assert.equal(data.toString().trim(), 'busy');
      fs.writeFileSync(competingWriter, 'refused');
      process.exit(78);
    }
    assert.equal(data.toString().trim(), 'held');
    const prepare = () => process.send({type: 'prepared', updateId: 'node-trial'});
    if (fs.existsSync(path.join(base, 'runtime/release-owner'))) {
      ownership.once('exit', prepare);
      ownership.stdin.end();
    } else {
      prepare();
    }
  });
} else {
  publish();
}
process.on('disconnect', () => process.exit(0));
setInterval(() => {}, 1000);
"#).unwrap();
    let state = serde_json::json!({
        "protocol": 4, "activeVersion": "1.0.0",
        "update": { "id": "node-trial", "status": "pending", "dbPath": database,
                    "fromVersion": "1.0.0", "targetVersion": "2.0.0" },
    });
    fs::write(&selection, state.to_string()).unwrap();
    let record = f.base.join("userdata/server-runtime.json");
    // The stub's write is not atomic, so wait for the content rather than the file.
    let published = |status: &str| fs::read_to_string(&record).is_ok_and(|value| value == status);
    let mut launcher = launch(&f);
    await_launch_within(&f, &mut launcher, Duration::from_secs(60), || {
        published("pending")
    });
    drop(launcher);
    fs::remove_file(&record).unwrap();
    fs::remove_file(&companion).unwrap();

    let mut restarted = launch(&f);
    await_launch_within(&f, &mut restarted, Duration::from_secs(60), || {
        published("committed")
    });
    drop(restarted);
    fs::remove_file(&record).unwrap();
    f.native_candidate("999.0.0", "std::process::exit(17);");
    fs::write(
        &selection,
        serde_json::json!({
            "protocol": 4, "activeVersion": "2.0.0",
            "update": { "id": "failed-rust-trial", "status": "pending", "dbPath": database,
                        "fromVersion": "2.0.0", "targetVersion": "999.0.0" },
        })
        .to_string(),
    )
    .unwrap();
    let mut fallback = launch(&f);
    await_launch_within(&f, &mut fallback, Duration::from_secs(60), || {
        published("rolled-back")
    });
    let restored: Value = serde_json::from_slice(&fs::read(&selection).unwrap()).unwrap();
    assert_eq!(restored["activeVersion"], "2.0.0");
    assert_eq!(restored["update"]["reason"], "candidate-exited:17");
    drop(fallback);
    fs::remove_file(&record).unwrap();
    fs::write(&companion, "fixture ownership helper").unwrap();

    fs::write(&selection, state.to_string()).unwrap();
    let release_owner = runtime.join("release-owner");
    fs::write(&release_owner, "ready").unwrap();
    let backup = runtime.join("db-backup/node-trial");
    let mut abandoned = launch(&f);
    await_launch_within(&f, &mut abandoned, Duration::from_secs(60), || {
        fs::read_to_string(&selection).is_ok_and(|value| value.contains("node-ownership-lost"))
            && !backup.exists()
    });
    assert!(!record.exists());
    drop(abandoned);
    fs::remove_file(release_owner).unwrap();

    fs::write(&selection, state.to_string()).unwrap();
    let writer = runtime.join("competing-writer");
    fs::write(&writer, "ready").unwrap();
    let mut refused = launch(&f);
    await_launch_within(&f, &mut refused, Duration::from_secs(60), || {
        fs::read_to_string(&writer).is_ok_and(|value| value == "refused") && !backup.exists()
    });
    assert_eq!(fs::read_to_string(selection).unwrap(), state.to_string());
    assert_eq!(
        fs::read_to_string(database).unwrap(),
        "new data from a competing writer"
    );
    assert!(!record.exists());
}

#[test]
fn launcher_discards_a_stale_trial_snapshot_after_another_server_writes() {
    for owner_still_running in [true, false] {
        let f = Fixture::new();
        f.manager();
        assert!(f.run(&["service", "install"]).status.success());
        let runtime = f.base.join("runtime");
        let backup = runtime.join("db-backup/native-trial");
        let selection = runtime.join("service-state.json");
        let database = f.base.join("userdata/statev2.sqlite");
        fs::create_dir_all(database.parent().unwrap()).unwrap();
        fs::create_dir_all(&backup).unwrap();
        fs::write(backup.join("database"), "obsolete snapshot").unwrap();
        fs::write(&database, "data written by the actual owner").unwrap();
        let _owner = owner_still_running.then(|| {
            let owner =
                rusqlite::Connection::open(f.base.join("userdata/server-owner.sqlite")).unwrap();
            owner.execute_batch("BEGIN EXCLUSIVE").unwrap();
            owner
        });
        let state = serde_json::json!({
            "protocol": 4, "activeVersion": "0.0.1",
            "update": { "id": "native-trial", "status": "pending", "fromVersion": "0.0.1",
                        "targetVersion": env!("CARGO_PKG_VERSION"), "dbPath": database },
        });
        fs::write(&selection, state.to_string()).unwrap();

        let mut launcher = launch(&f);
        await_launch_within(&f, &mut launcher, Duration::from_secs(60), || {
            !backup.exists()
        });
        assert_eq!(fs::read_to_string(selection).unwrap(), state.to_string());
        assert_eq!(
            fs::read_to_string(database).unwrap(),
            "data written by the actual owner"
        );
    }
}

#[test]
fn launcher_discards_only_the_selected_terminal_update_backup() {
    let f = Fixture::new();
    let runtime = f.base.join("runtime");
    let selection = runtime.join("service-state.json");
    let backup_root = runtime.join("db-backup");
    let unrelated = backup_root.join("unrelated-update");
    fs::create_dir_all(&unrelated).unwrap();
    fs::write(unrelated.join("database"), "unrelated backup").unwrap();

    for (status, active) in [
        ("committed", "2.0.0"),
        ("rolled-back", "1.0.0"),
        ("failed", "1.0.0"),
        ("pending", "1.0.0"),
    ] {
        let backup = backup_root.join(status);
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("database"), "selected backup").unwrap();
        let mut update = serde_json::json!({
            "id": status, "status": status, "fromVersion": "1.0.0", "targetVersion": "2.0.0",
        });
        if status == "pending" {
            fs::write(
                f.node_candidate("2.0.0").join(".install-complete"),
                "2.0.0\n",
            )
            .unwrap();
            update["dbPath"] = serde_json::json!(f.base.join("userdata/statev2.sqlite"));
            fs::create_dir(backup.join("database-wal")).unwrap();
        }
        let state = serde_json::json!({"protocol": 4, "activeVersion": active, "update": update});
        fs::write(&selection, state.to_string()).unwrap();

        let result = f.run(&["__service-launcher"]);
        let stderr = String::from_utf8_lossy(&result.stderr);
        if status == "pending" {
            assert!(stderr.contains("is not a regular file"), "{stderr}");
            assert!(backup.is_dir());
        } else {
            assert!(
                stderr.contains("active standalone service executable is missing"),
                "{stderr}"
            );
            assert!(!backup.exists(), "left the {status} backup in place");
        }
        assert_eq!(fs::read_to_string(&selection).unwrap(), state.to_string());
        assert_eq!(
            fs::read_to_string(unrelated.join("database")).unwrap(),
            "unrelated backup"
        );
    }
}

#[test]
fn launcher_ignores_backup_cleanup_ids_outside_the_backup_root() {
    let f = Fixture::new();
    let runtime = f.base.join("runtime");
    fs::create_dir_all(runtime.join("db-backup")).unwrap();
    let unrelated = runtime.join("other-data");
    fs::create_dir(&unrelated).unwrap();
    fs::write(unrelated.join("database"), "keep me").unwrap();
    let state = serde_json::json!({
        "protocol": 4, "activeVersion": "1.0.0",
        "update": {"id": "../other-data", "status": "failed", "fromVersion": "1.0.0",
                   "targetVersion": "2.0.0"},
    });
    let check = |state: &Value| {
        fs::write(runtime.join("service-state.json"), state.to_string()).unwrap();
        let result = f.run(&["__service-launcher"]);
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(
            stderr.contains("active standalone service executable is missing"),
            "{stderr}"
        );
        assert_eq!(
            fs::read_to_string(unrelated.join("database")).unwrap(),
            "keep me"
        );
    };
    check(&state);
    #[cfg(unix)]
    {
        let mut state = state;
        let link = runtime.join("db-backup/linked-update");
        std::os::unix::fs::symlink(&unrelated, &link).unwrap();
        state["update"]["id"] = "linked-update".into();
        check(&state);
        assert!(fs::symlink_metadata(link).unwrap().is_symlink());

        let redirected = f.root.path().join("redirected-backups");
        let redirected_backup = redirected.join("linked-update");
        fs::create_dir_all(&redirected_backup).unwrap();
        fs::write(redirected_backup.join("database"), "keep me too").unwrap();
        let backup_root = runtime.join("db-backup");
        fs::rename(&backup_root, runtime.join("old-backups")).unwrap();
        std::os::unix::fs::symlink(&redirected, &backup_root).unwrap();
        check(&state);
        assert_eq!(
            fs::read_to_string(redirected_backup.join("database")).unwrap(),
            "keep me too"
        );
    }
}

#[test]
fn status_and_unconfigured_commands_run_without_node_or_a_service_manager() {
    let f = Fixture::new();
    let status = f.status();
    assert_eq!(
        status.pointer("/service/installed"),
        Some(&Value::Bool(false))
    );
    assert_eq!(status.pointer("/lan/enabled"), Some(&Value::Bool(false)));
    fs::write(
        f.base.join("service.env"),
        "export T3CODE_LAN=yes\nT3CODE_HOST='127.0.0.3' # note\n",
    )
    .unwrap();
    assert_eq!(
        f.status().pointer("/lan/hostOverride").unwrap(),
        "127.0.0.3"
    );
    assert_eq!(f.status().pointer("/lan/enabled"), Some(&Value::Bool(true)));
    for action in ["restart", "uninstall"] {
        let o = f.run(&["service", action]);
        assert!(o.status.success());
        assert_eq!(
            String::from_utf8(o.stdout).unwrap(),
            "Appz Studio service is not installed.\n"
        );
    }
    let o = f.run(&["up", "--no-lan"]);
    assert!(o.status.success(), "{:?}", o.stderr);
    assert_eq!(
        f.status().pointer("/lan/enabled"),
        Some(&Value::Bool(false))
    );
    assert!(!f.unit().exists());
}

#[test]
fn lifecycle_only_invokes_an_isolated_fake_manager_and_refuses_a_foreign_home() {
    let f = Fixture::new();
    f.manager();
    let install = f.run(&["service", "install"]);
    assert!(
        install.status.success(),
        "{}",
        String::from_utf8_lossy(&install.stderr)
    );
    assert!(f.unit().exists());
    assert_eq!(
        f.status().pointer("/service/installedVersion").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        f.status().pointer("/lan/inheritedDefault"),
        Some(&Value::Bool(false))
    );
    assert_eq!(
        f.status().pointer("/lan/enabled"),
        Some(&Value::Bool(false))
    );
    fs::write(
        f.base.join("service.env"),
        "# An older service had no LAN setting.\n",
    )
    .unwrap();
    assert_eq!(
        f.status().pointer("/lan/inheritedDefault"),
        Some(&Value::Bool(true))
    );
    let foreign = f.root.path().join("other-home");
    let status = f
        .cmd()
        .env("T3CODE_HOME", foreign)
        .args(["status", "--json"])
        .output()
        .unwrap();
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        Path::new(
            status
                .pointer("/service/otherBaseDir")
                .unwrap()
                .as_str()
                .unwrap()
        ),
        f.base
    );
    assert!(f.run(&["service", "restart"]).status.success());
    assert!(f.run(&["service", "uninstall"]).status.success());
    assert!(!f.unit().exists());
    assert!(f.root.path().join("calls").exists());
}

#[test]
#[cfg(windows)]
fn task_scheduler_restart_waits_for_launcher_exit_before_registering() {
    let f = Fixture::new();
    f.manager();
    assert!(f.run(&["service", "install"]).status.success());
    let calls = f.root.path().join("calls");
    fs::write(&calls, "").unwrap();
    let lock = rusqlite::Connection::open(f.base.join("runtime/service-launcher.lock")).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let stderr = f.root.path().join("launcher-stderr");
    let mut restart = Launcher(
        f.cmd()
            .args(["service", "restart"])
            .env_remove("T3_BOOT_SERVICE_UNIT")
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    await_launch(&f, &mut restart, || {
        fs::read_to_string(&calls).unwrap().contains("/End /TN")
    });
    std::thread::sleep(Duration::from_millis(300));
    let stopping = fs::read_to_string(&calls).unwrap();
    assert!(
        stopping.starts_with("/Change /TN t3code-T3-fixture /DISABLE\n/End /TN"),
        "{stopping}"
    );
    assert!(
        !stopping.contains("/Create") && !stopping.contains("/Run"),
        "{stopping}"
    );
    assert!(restart.0.try_wait().unwrap().is_none());

    drop(lock);
    assert!(
        await_exit(&mut restart).success(),
        "{}",
        fs::read_to_string(stderr).unwrap()
    );
    let activated = fs::read_to_string(&calls).unwrap();
    let mut activation = activated.lines().skip(2);
    let registered = activation
        .next()
        .and_then(|line| line.strip_prefix("/Create /XML "))
        .and_then(|args| args.strip_suffix(" /TN t3code-T3-fixture /F"))
        .unwrap_or_else(|| panic!("{activated}"));
    assert_eq!(
        fs::canonicalize(registered).unwrap(),
        fs::canonicalize(f.unit()).unwrap()
    );
    assert_eq!(activation.next(), Some("/Run /TN t3code-T3-fixture"));
    assert_eq!(activation.next(), None);

    fs::write(&calls, "").unwrap();
    let failed = f
        .cmd()
        .args(["service", "restart"])
        .env_remove("T3_BOOT_SERVICE_UNIT")
        .env("T3_TEST_FAIL", "/Create")
        .output()
        .unwrap();
    assert!(!failed.status.success());
    let fallback = fs::read_to_string(calls).unwrap();
    assert!(
        fallback.ends_with("/Change /TN t3code-T3-fixture /ENABLE\n/Run /TN t3code-T3-fixture\n"),
        "{fallback}"
    );
}

#[test]
#[cfg(windows)]
fn task_scheduler_queues_restart_from_inside_the_service() {
    let f = Fixture::new();
    f.manager();
    assert!(f.run(&["service", "install"]).status.success());
    let calls = f.root.path().join("calls");
    fs::write(&calls, "").unwrap();
    let lock = rusqlite::Connection::open(f.base.join("runtime/service-launcher.lock")).unwrap();
    lock.execute_batch("BEGIN EXCLUSIVE").unwrap();

    let restart = |fail_registration| {
        let mut cmd = f.cmd();
        cmd.args(["service", "restart"])
            .env("T3_BOOT_SERVICE_UNIT", "t3code-task.xml")
            .env_remove("T3_BOOT_WINDOWS_LAUNCHER_PID");
        if fail_registration {
            cmd.env("T3_TEST_FAIL", "/Create");
        }
        cmd.output().unwrap()
    };
    assert!(!restart(true).status.success());
    let failed = fs::read_to_string(&calls).unwrap();
    assert!(failed.starts_with("/Create "), "{failed}");
    assert_eq!(failed.lines().count(), 1, "{failed}");

    fs::write(&calls, "").unwrap();
    let output = restart(false);
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Queued a restart"));
    let activated = fs::read_to_string(calls).unwrap();
    assert!(activated.starts_with("/Create "), "{activated}");
    assert_eq!(
        activated.lines().skip(1).collect::<Vec<_>>(),
        ["/End /TN t3code-T3-fixture", "/Run /TN t3code-T3-fixture"]
    );
    drop(lock);
}

#[test]
#[cfg(windows)]
fn task_scheduler_handoff_runs_from_the_launcher() {
    let f = Fixture::new();
    f.manager();
    assert!(f.run(&["service", "install"]).status.success());
    fs::write(
        f.base.join("service.env"),
        format!("SystemRoot={}\n", std::env::var("SystemRoot").unwrap()),
    )
    .unwrap();
    let calls = f.root.path().join("calls");
    fs::write(&calls, "").unwrap();
    let stderr = f.root.path().join("launcher-stderr");
    let mut launcher = Launcher(
        f.cmd()
            .args(["__service-launcher", "--service-unit", "t3code-task.xml"])
            .env("T3CODE_HOST", "127.0.0.1")
            .env_remove("T3CODE_PORT")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    await_launch(&f, &mut launcher, || {
        f.base.join("userdata/server-runtime.json").exists()
    });

    let output = f
        .cmd()
        .args(["service", "restart"])
        .env("T3_BOOT_SERVICE_UNIT", "t3code-task.xml")
        .env("T3_BOOT_WINDOWS_LAUNCHER_PID", launcher.0.id().to_string())
        .output()
        .unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Queued a restart"));
    assert!(
        await_exit(&mut launcher).success(),
        "{}",
        fs::read_to_string(stderr).unwrap()
    );
    let activated = fs::read_to_string(calls).unwrap();
    assert!(activated.starts_with("/Create "), "{activated}");
    assert_eq!(
        activated.lines().skip(1).collect::<Vec<_>>(),
        ["/End /TN t3code-T3-fixture", "/Run /TN t3code-T3-fixture"]
    );
}

#[test]
#[cfg(target_os = "linux")]
fn systemd_restart_reactivates_the_saved_unit_and_queues_from_inside_the_service() {
    let f = Fixture::new();
    f.manager();
    assert!(f.run(&["service", "install"]).status.success());
    let unit =
        fs::read_to_string(f.root.path().join("config/systemd/user/t3code.service")).unwrap();
    // uresourced loops on this preference (upstream #25185).
    assert!(!unit.contains("ManagedOOMPreference"), "{unit}");
    assert!(unit.contains("OOMScoreAdjust=100\n"), "{unit}");
    let calls = f.root.path().join("calls");
    let restart = |inside: bool, fail: Option<&str>| {
        fs::write(&calls, "").unwrap();
        let mut cmd = f.cmd();
        cmd.args(["service", "restart"])
            .env_remove("T3_BOOT_SERVICE_UNIT");
        if inside {
            cmd.env("T3_BOOT_SERVICE_UNIT", "t3code.service");
        }
        if let Some(step) = fail {
            cmd.env("T3_TEST_FAIL", step);
        }
        let output = cmd.output().unwrap();
        let steps = fs::read_to_string(&calls).unwrap();
        let steps: Vec<_> = steps
            .lines()
            .filter(|line| {
                matches!(
                    line.split_whitespace().nth(1),
                    Some("stop" | "daemon-reload" | "enable" | "reset-failed" | "restart")
                )
            })
            .map(str::to_owned)
            .collect();
        (output, steps)
    };

    let (output, steps) = restart(false, None);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        steps,
        [
            "--user stop t3code.service",
            "--user daemon-reload",
            "--user enable t3code.service",
            "--user reset-failed t3code.service",
            "--user restart t3code.service",
        ]
    );

    let (output, steps) = restart(false, Some("daemon-reload"));
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(
        steps,
        [
            "--user stop t3code.service",
            "--user daemon-reload",
            "--user reset-failed t3code.service",
            "--user restart t3code.service",
        ]
    );

    let (output, steps) = restart(true, None);
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout)
            .contains("Queued a restart of the Appz Studio service")
    );
    assert_eq!(
        steps,
        [
            "--user daemon-reload",
            "--user enable t3code.service",
            "--user reset-failed t3code.service",
            "--user restart --no-block t3code.service",
        ]
    );
}

#[test]
fn failed_registration_leaves_the_selection_retryable() {
    let f = Fixture::new();
    f.manager();
    let fail = if cfg!(windows) {
        "/Create"
    } else if cfg!(target_os = "macos") {
        "bootstrap"
    } else {
        "daemon-reload"
    };
    let out = f
        .cmd()
        .env("T3_TEST_FAIL", fail)
        .env("T3_TEST_UNIT", f.unit())
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(f.unit().is_file());
    let runtime = f.base.join("runtime");
    let selection: Value =
        serde_json::from_slice(&fs::read(runtime.join("service-state.json")).unwrap()).unwrap();
    assert_eq!(selection["activeVersion"], env!("CARGO_PKG_VERSION"));
    assert_eq!(
        fs::read_to_string(runtime.join(".restart-pending"))
            .unwrap()
            .trim(),
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(
        fs::read_to_string(f.base.join("service.env")).unwrap(),
        "T3CODE_LAN=false\n"
    );

    let retry = f
        .cmd()
        .env("T3_TEST_UNIT", f.unit())
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(retry.status.success(), "{retry:?}");
    assert!(!runtime.join(".restart-pending").exists());
}

#[test]
fn install_preserves_a_newer_selection_written_during_activation() {
    let f = Fixture::new();
    f.manager();
    let activation = if cfg!(windows) {
        "/Run"
    } else if cfg!(target_os = "macos") {
        "bootstrap"
    } else {
        "restart"
    };
    let output = f
        .cmd()
        .env("T3_TEST_UNIT", f.unit())
        .env("T3_TEST_RESELECT_ON", activation)
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let runtime = f.base.join("runtime");
    assert_eq!(
        fs::read_to_string(runtime.join(".restart-pending")).unwrap(),
        "999.0.0\n"
    );
    let selection: Value =
        serde_json::from_slice(&fs::read(runtime.join("service-state.json")).unwrap()).unwrap();
    assert_eq!(selection["activeVersion"], "999.0.0");
}

#[test]
fn failed_first_up_preserves_the_explicit_lan_setting_for_retry() {
    let f = Fixture::new();
    f.manager();
    let activation = if cfg!(windows) {
        "/Run"
    } else if cfg!(target_os = "macos") {
        "bootstrap"
    } else {
        "restart"
    };
    let output = f
        .cmd()
        .env("T3_TEST_FAIL", activation)
        .args(["up", "--lan"])
        .output()
        .unwrap();
    assert!(!output.status.success(), "{output:?}");
    assert!(f.unit().is_file());
    assert_eq!(
        fs::read_to_string(f.base.join("service.env")).unwrap(),
        "T3CODE_LAN=true\n"
    );
    assert!(f.run(&["service", "install"]).status.success());
    assert_eq!(
        fs::read_to_string(f.base.join("service.env")).unwrap(),
        "T3CODE_LAN=true\n"
    );
}

#[test]
fn install_rechecks_selection_under_the_shared_state_and_unit_leases() {
    let f = Fixture::new();
    f.manager();
    let runtime = f.base.join("runtime");
    let unit = f.unit();
    let unit_dir = unit.parent().unwrap();
    let unit_name = unit.file_name().unwrap().to_string_lossy();
    let state_lock = runtime.join("service-state.json.selection-lock");
    let unit_lock = unit_dir.join(format!("{unit_name}.selection-lock"));
    let own = |path: &Path| {
        fs::create_dir_all(path).unwrap();
        fs::write(
            path.join(format!("{}.unknown.fixture", std::process::id())),
            "",
        )
        .unwrap();
    };
    let release = |path: &Path| {
        fs::remove_file(path.join(format!("{}.unknown.fixture", std::process::id()))).unwrap();
        if let Err(error) = fs::remove_dir(path) {
            assert!(matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::DirectoryNotEmpty
                    | std::io::ErrorKind::PermissionDenied
            ));
        }
    };
    own(&state_lock);
    own(&unit_lock);
    let stderr = f.root.path().join("launcher-stderr");
    let mut child = Launcher(
        f.cmd()
            .args(["service", "install"])
            .stdout(Stdio::null())
            .stderr(fs::File::create(&stderr).unwrap())
            .spawn()
            .unwrap(),
    );
    let waiting = |directory: &Path, prefix: &str| {
        fs::read_dir(directory).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(prefix)
        })
    };
    await_launch(&f, &mut child, || {
        waiting(&runtime, "service-state.json.selection-lock.")
    });
    assert!(!unit.exists());
    let state = runtime.join("service-state.json");
    let pending = r#"{"protocol":4,"activeVersion":"0.1.0","update":{"status":"pending"}}"#;
    fs::write(&state, pending).unwrap();
    release(&state_lock);
    await_launch(&f, &mut child, || {
        waiting(unit_dir, &format!("{unit_name}.selection-lock."))
    });
    assert!(!unit.exists());
    release(&unit_lock);
    assert_eq!(await_exit(&mut child).code(), Some(1));
    assert!(
        fs::read_to_string(stderr)
            .unwrap()
            .contains("A service update is pending.")
    );
    assert_eq!(fs::read_to_string(state).unwrap(), pending);
    assert!(!unit.exists());
}

#[test]
fn up_preserves_settings_when_a_needed_restart_fails() {
    let f = Fixture::new();
    f.manager();
    assert!(f.run(&["service", "install"]).status.success());
    let original = "T3CODE_LAN=true\n# keep exactly this text\nOTHER='more\nthan one line'\n";
    fs::write(f.base.join("service.env"), original).unwrap();
    let fail = if cfg!(windows) {
        "/Run"
    } else if cfg!(target_os = "macos") {
        "kickstart"
    } else {
        "restart"
    };
    let out = f
        .cmd()
        .env("T3_TEST_FAIL", fail)
        .args(["up", "--no-lan"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        fs::read_to_string(f.base.join("service.env")).unwrap(),
        original
    );
    assert!(f.run(&["up", "--no-lan"]).status.success());
    let after = fs::read_to_string(f.base.join("service.env")).unwrap();
    assert!(after.contains("# keep exactly this text\nOTHER='more\nthan one line'\n"));
    assert!(after.contains("T3CODE_LAN=false"));
}

#[cfg(target_os = "linux")]
#[test]
fn protect_stages_user_dropins_with_a_fake_privileged_manager() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let f = Fixture::new();
    f.manager();
    let apply = f.run(&["service", "protect", "--yes"]);
    assert!(
        apply.status.success(),
        "{}",
        String::from_utf8_lossy(&apply.stderr)
    );
    let dropin = f
        .root
        .path()
        .join("config/systemd/user/t3code.service.d/90-t3code-protect.conf");
    assert_eq!(
        fs::read_to_string(&dropin).unwrap(),
        "[Service]\nOOMScoreAdjust=-900\n"
    );
    let log = fs::read_to_string(f.root.path().join("calls")).unwrap();
    assert!(log.contains("-- /bin/sh -c"));
    assert!(log.contains("MemoryLow=2G"));
    let undo = f.run(&["service", "protect", "--yes", "--undo"]);
    assert!(
        undo.status.success(),
        "{}",
        String::from_utf8_lossy(&undo.stderr)
    );
    assert!(!dropin.exists());
}

#[test]
#[ignore = "requires the published Node release directory in T3_TEST_NODE_RELEASE"]
fn launcher_falls_back_to_packaged_node_http_server() {
    let release = std::env::var_os("T3_TEST_NODE_RELEASE").expect("Set T3_TEST_NODE_RELEASE");
    let release = Path::new(&release);
    let marker = fs::read_to_string(release.join(".install-complete")).unwrap();
    let version = marker.trim();
    assert!(
        version.starts_with("0.")
            && version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
    );
    fn stage(source: &Path, target: &Path) {
        fs::create_dir_all(target).unwrap();
        for entry in fs::read_dir(source).unwrap() {
            let entry = entry.unwrap();
            let destination = target.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                stage(&entry.path(), &destination);
            } else {
                fs::copy(entry.path(), destination).unwrap();
            }
        }
    }
    let f = Fixture::new();
    let candidate = f.base.join("runtime/versions").join(version);
    stage(release, &candidate);
    let userdata = f.base.join("userdata");
    fs::create_dir_all(&userdata).unwrap();
    let database = userdata.join("statev2.sqlite");
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("PRAGMA user_version=0")
        .unwrap();
    f.native_candidate("999.0.0", "std::process::exit(17);");
    let selection = f.base.join("runtime/service-state.json");
    fs::write(
        &selection,
        serde_json::json!({
            "protocol": 4, "activeVersion": version,
            "update": { "id": "actual-node-fallback", "status": "pending", "dbPath": database,
                        "fromVersion": version, "targetVersion": "999.0.0" },
        })
        .to_string(),
    )
    .unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    fs::write(f.base.join("service.env"), format!("T3CODE_PORT={port}\n")).unwrap();
    let mut launcher = launch(&f);
    let url = format!("http://127.0.0.1:{port}/.well-known/t3/environment");
    let http = ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(2))
        .build();
    await_launch_within(&f, &mut launcher, Duration::from_secs(60), || {
        http.get(&url).call().is_ok()
    });
    let response: Value =
        serde_json::from_str(&http.get(&url).call().unwrap().into_string().unwrap()).unwrap();
    assert!(response.is_object(), "{response}");
    let selected: Value = serde_json::from_slice(&fs::read(selection).unwrap()).unwrap();
    assert_eq!(selected["activeVersion"], version);
    assert_eq!(selected["update"]["status"], "rolled-back");
    assert_eq!(selected["update"]["reason"], "candidate-exited:17");
    let executable = if cfg!(windows) {
        "appz-code.exe"
    } else {
        "appz-code"
    };
    let pair = Command::new(candidate.join(executable))
        .args(["pair", "--scope", "orchestration:read", "--base-dir"])
        .arg(&f.base)
        .output()
        .unwrap();
    assert!(pair.status.success(), "Node pairing command failed");
    let output = String::from_utf8(pair.stdout).unwrap();
    let credential = output
        .lines()
        .find_map(|line| line.strip_prefix("Token: "))
        .expect("Node pairing produced no token");
    let origin = format!("http://127.0.0.1:{port}");
    let authenticated = http
        .post(&format!("{origin}/api/auth/browser-session"))
        .set("Content-Type", "application/json")
        .send_string(&serde_json::json!({"credential":credential}).to_string())
        .expect("Node HTTP server did not redeem its pairing token");
    let cookie = authenticated
        .header("Set-Cookie")
        .unwrap()
        .split(';')
        .next()
        .unwrap();
    let session = http
        .get(&format!("{origin}/api/auth/session"))
        .set("Cookie", cookie)
        .call()
        .unwrap();
    let session: Value = serde_json::from_str(&session.into_string().unwrap()).unwrap();
    assert!(session["sessionId"].as_str().is_some());
}
