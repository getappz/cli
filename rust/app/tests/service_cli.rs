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
        let mut c = Command::new(env!("CARGO_BIN_EXE_t3"));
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
    let deadline = Instant::now() + Duration::from_secs(20);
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
}

#[test]
fn launcher_preserves_an_unfinished_service_update_and_its_database() {
    let f = Fixture::new();
    let selection = f.base.join("runtime/service-state.json");
    let database = f.base.join("data/statev2.sqlite");
    fs::create_dir_all(selection.parent().unwrap()).unwrap();
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    fs::write(&database, "trial database contents").unwrap();
    let state = serde_json::json!({
        "protocol": 4, "activeVersion": env!("CARGO_PKG_VERSION"),
        "update": { "id": "fixture-trial", "status": "pending", "dbPath": database,
                    "fromVersion": env!("CARGO_PKG_VERSION"), "targetVersion": "999.0.0" },
    })
    .to_string();
    fs::write(&selection, &state).unwrap();
    let run = |message: &str| {
        let result = f.run(&["__service-launcher"]);
        assert_eq!(result.status.code(), Some(1), "{result:?}");
        assert!(String::from_utf8_lossy(&result.stderr).contains(message), "{result:?}");
        assert_eq!(fs::read_to_string(&selection).unwrap(), state);
        assert_eq!(fs::read_to_string(&database).unwrap(), "trial database contents");
        assert!(!f.base.join("userdata").exists());
    };
    run("A service update is pending.");
    let backup = f.base.join("runtime/db-backup/fixture-trial");
    fs::create_dir_all(&backup).unwrap();
    fs::write(backup.join(".restore-pending"), "").unwrap();
    run("The staged database restore for update fixture-trial must finish");

    let service_log = f.root.path().join("service.log");
    let logged = f.run(&["__service-launcher", "--log-file", service_log.to_str().unwrap()]);
    assert_eq!(logged.status.code(), Some(1), "{logged:?}");
    assert!(fs::read_to_string(service_log).unwrap().contains("[service-launcher] The staged database restore"));

    let direct_log = f.root.path().join("direct.log");
    let mut direct = Launcher(f.cmd()
        .args(["serve", "--no-browser"])
        .stdout(Stdio::null())
        .stderr(fs::File::create(&direct_log).unwrap())
        .spawn().unwrap());
    assert_eq!(await_exit(&mut direct).code(), Some(1));
    assert!(fs::read_to_string(direct_log).unwrap().contains("The staged database restore"));
    assert!(!f.base.join("userdata/statev2.sqlite").exists());
    assert_eq!(fs::read_to_string(&database).unwrap(), "trial database contents");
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
            "T3 Code service is not installed.\n"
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
fn failed_registration_rolls_back_unit_state_and_access_settings() {
    let f = Fixture::new();
    f.manager();
    let fail = if cfg!(windows) {
        "/Create"
    } else if cfg!(target_os = "macos") {
        "bootstrap"
    } else {
        "daemon-reload"
    };
    // No LAN change is needed to exercise a failed registration.
    let out = f
        .cmd()
        .env("T3_TEST_FAIL", fail)
        .args(["service", "install"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!f.unit().exists());
    assert!(!f.base.join("runtime/service-state.json").exists());
}

#[test]
fn up_preserves_settings_when_a_needed_restart_fails() {
    let f=Fixture::new();
    f.manager();
    assert!(f.run(&["service","install"]).status.success());
    let original="T3CODE_LAN=true\n# keep exactly this text\nOTHER='more\nthan one line'\n";
    fs::write(f.base.join("service.env"),original).unwrap();
    let fail=if cfg!(windows){"/Run"}else if cfg!(target_os="macos"){"kickstart"}else{"restart"};
    let out=f.cmd().env("T3_TEST_FAIL",fail).args(["up","--no-lan"]).output().unwrap();
    assert!(!out.status.success());
    assert_eq!(fs::read_to_string(f.base.join("service.env")).unwrap(),original);
    assert!(f.run(&["up","--no-lan"]).status.success());
    let after=fs::read_to_string(f.base.join("service.env")).unwrap();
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
