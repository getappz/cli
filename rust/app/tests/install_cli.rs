use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Command, Output},
};
const VERSION: &str = env!("CARGO_PKG_VERSION");
const BIN: &str = if cfg!(windows) { "appz-code.exe" } else { "appz-code" };
const LINK: &str = if cfg!(windows) { "appz-code.cmd" } else { "appz-code" };
struct Fixture {
    root: tempfile::TempDir,
    home: PathBuf,
    bin: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("t3 home");
        let bin = root.path().join("bin");
        Self { root, home, bin }
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_appz-code"));
        c.env("T3CODE_HOME", &self.home)
            .env("T3CODE_INSTALL_BIN_DIR", &self.bin)
            .env(
                "T3CODE_DEV_MANAGED_POLICY_PATH",
                self.root.path().join("no-policy"),
            )
            .env("HOME", self.root.path())
            .env("USERPROFILE", self.root.path())
            .env("LOCALAPPDATA", self.root.path().join("localappdata"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("PATH", self.root.path().join("empty"))
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env("NO_COLOR", "1");
        c
    }
    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }
    fn image(&self, v: &str) -> PathBuf {
        self.home.join("runtime/standalone").join(v).join(BIN)
    }
}
fn success(o: Output) {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr))
}
#[test]
fn install_and_remove_preserve_foreign_files() {
    let f = Fixture::new();
    success(f.run(&["install"]));
    success(f.run(&["install"]));
    assert!(f.image(VERSION).is_file());
    let owned_link = f.bin.join(LINK);
    let foreign = f.root.path().join("foreign").join(LINK);
    fs::create_dir(foreign.parent().unwrap()).unwrap();
    fs::write(&foreign, "foreign launcher").unwrap();
    let registry = f.home.join("runtime/launchers");
    writeln!(
        fs::OpenOptions::new().append(true).open(&registry).unwrap(),
        "{}",
        foreign.display()
    )
    .unwrap();
    let unknown = f.image("9.0.0");
    fs::create_dir_all(unknown.parent().unwrap()).unwrap();
    fs::write(&unknown, "private binary").unwrap();
    let data = f.home.join("userdata");
    fs::create_dir(&data).unwrap();
    fs::write(data.join("keep"), "keep").unwrap();
    assert!(!f.run(&["uninstall"]).status.success());
    assert!(owned_link.exists());
    success(f.run(&["uninstall", "--yes"]));
    assert!(!f.image(VERSION).exists());
    assert!(!owned_link.exists());
    assert_eq!(fs::read_to_string(foreign).unwrap(), "foreign launcher");
    assert_eq!(fs::read_to_string(unknown).unwrap(), "private binary");
    assert!(data.join("keep").is_file());
}
#[test]
fn install_refuses_foreign_launcher_and_update_rejects_invalid_version() {
    let f = Fixture::new();
    fs::create_dir_all(&f.bin).unwrap();
    let link = f.bin.join(LINK);
    fs::write(&link, "foreign").unwrap();
    assert!(!f.run(&["install"]).status.success());
    assert_eq!(fs::read_to_string(link).unwrap(), "foreign");
    assert!(!f.run(&["update", "../elsewhere"]).status.success());
    assert!(!f.run(&["update", "0.0.1"]).status.success());
    success(f.run(&["update", VERSION]));
}
#[cfg(unix)]
#[test]
fn refuses_runtime_and_version_symlink_redirection() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    fs::create_dir(&f.home).unwrap();
    let other = f.root.path().join("elsewhere");
    fs::create_dir(&other).unwrap();
    let runtime = f.home.join("runtime");
    symlink(&other, &runtime).unwrap();
    assert!(!f.run(&["install"]).status.success());
    assert_eq!(fs::read_dir(&other).unwrap().count(), 0);
    fs::remove_file(&runtime).unwrap();
    fs::create_dir_all(runtime.join("standalone")).unwrap();
    symlink(&other, runtime.join("standalone").join(VERSION)).unwrap();
    assert!(!f.run(&["install"]).status.success());
    assert_eq!(fs::read_dir(other).unwrap().count(), 0);
}
fn mirror(files: HashMap<String, Vec<u8>>) -> (String, std::thread::JoinHandle<()>) {
    let sock = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", sock.local_addr().unwrap());
    let task = std::thread::spawn(move || {
        for _ in 0..files.len() {
            let (mut stream, _) = sock.accept().unwrap();
            let mut request = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            reader.read_line(&mut request).unwrap();
            let route = request.split_whitespace().nth(1).unwrap();
            let body = files.get(route).unwrap();
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                body.len()
            )
            .unwrap();
            stream.write_all(body).unwrap();
        }
    });
    (url, task)
}
fn release_archive(f: &Fixture, v: &str, ready: bool) -> (String, Vec<u8>) {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let os = if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let stem = format!("appz-code-{v}-{os}-{arch}");
    let dir = f.root.path().join(&stem);
    fs::create_dir_all(dir.join("client")).unwrap();
    fs::write(dir.join("client/index.html"), v).unwrap();
    let src = f.root.path().join("peer.rs");
    fs::write(&src,format!(r##"fn main() {{std::hint::black_box("T3CODE-STANDALONE-RUST/1/v{v}/END");let args:Vec<_>=std::env::args().collect();if args.get(1).map(String::as_str)==Some("__service-preflight"){{println!("{{}}",r#"{{"status":"{}","version":"{v}","reason":"synthetic preflight block"}}"#);}}else{{println!("{v}");}}}}"##,if ready{"ready"}else{"blocked"})).unwrap();
    success(
        Command::new("rustc")
            .arg(&src)
            .arg("-o")
            .arg(dir.join(BIN))
            .output()
            .unwrap(),
    );
    let file = format!("{stem}.{}", if cfg!(windows) { "zip" } else { "tar.gz" });
    let archive = f.root.path().join(&file);
    let tar = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/tar.exe")
    } else {
        Path::new("/usr/bin/tar").into()
    };
    success(
        Command::new(tar)
            .current_dir(f.root.path())
            .arg(if cfg!(windows) { "-acf" } else { "-czf" })
            .arg(&archive)
            .arg(&stem)
            .output()
            .unwrap(),
    );
    (file, fs::read(&archive).unwrap())
}
#[test]
fn install_takes_the_web_app_along_and_uninstall_removes_it() {
    let f = Fixture::new();
    let package = f.root.path().join("package");
    fs::create_dir_all(package.join("client/assets")).unwrap();
    fs::write(package.join("client/index.html"), "page").unwrap();
    fs::write(package.join("client/assets/app.js"), "script").unwrap();
    fs::copy(env!("CARGO_BIN_EXE_appz-code"), package.join(BIN)).unwrap();
    let donor = f.cmd();
    let mut c = Command::new(package.join(BIN));
    for (key, value) in donor.get_envs() {
        match value {
            Some(value) => c.env(key, value),
            None => c.env_remove(key),
        };
    }
    success(c.arg("install").output().unwrap());
    let client = f.image(VERSION).with_file_name("client");
    assert_eq!(
        fs::read_to_string(client.join("index.html")).unwrap(),
        "page"
    );
    assert_eq!(
        fs::read_to_string(client.join("assets/app.js")).unwrap(),
        "script"
    );
    success(f.run(&["uninstall", "--yes"]));
    assert!(!client.exists());
}
// cmd reads a batch file in the console's code page, so a user folder such as this one
// cannot be spelled out in the launcher.
#[cfg(windows)]
#[test]
fn the_command_works_from_a_user_folder_with_accents() {
    let mut f = Fixture::new();
    let user = f.root.path().join("José 中");
    f.home = user.join(".appz");
    f.bin = user.join(".local").join("bin");
    success(f.run(&["install"]));
    let launcher = f.bin.join(LINK);
    let script = fs::read_to_string(&launcher).unwrap();
    assert!(script.is_ascii() && script.contains("%~dp0"), "{script}");
    let ran = Command::new(&launcher).arg("--version").output().unwrap();
    assert!(String::from_utf8_lossy(&ran.stdout).contains(VERSION), "{ran:?}");
    // Installing again and uninstalling both have to read the launcher back.
    success(f.run(&["install"]));
    success(f.run(&["uninstall", "--yes"]));
    assert!(!launcher.exists());
}
// cmd reads a batch file line by line, so one that is deleted or rewritten while it runs
// must not have anything left to read.
#[cfg(windows)]
#[test]
fn the_command_can_remove_itself_and_still_reports_the_exit_code() {
    let f = Fixture::new();
    success(f.run(&["install"]));
    // The launcher 0.1.13 wrote is still recognized as ours, and replaced.
    let launcher = f.bin.join(LINK);
    let current = fs::read_to_string(&launcher).unwrap();
    let previous = current.replace("(goto) 2>nul & ", "");
    assert_ne!(previous, current);
    fs::write(&launcher, previous).unwrap();
    success(f.run(&["install"]));
    assert_eq!(fs::read_to_string(&launcher).unwrap(), current);
    let through_launcher = |args: &[&str]| {
        let donor = f.cmd();
        let mut c = Command::new(f.bin.join(LINK));
        for (key, value) in donor.get_envs() {
            match value {
                Some(value) => c.env(key, value),
                None => c.env_remove(key),
            };
        }
        c.args(args).output().unwrap()
    };
    assert_eq!(
        through_launcher(&["update", "../elsewhere"]).status.code(),
        Some(1)
    );
    let removed = through_launcher(&["uninstall", "--yes"]);
    assert!(removed.status.success(), "{removed:?}");
    assert!(!f.bin.join(LINK).exists());
}
#[test]
fn update_checks_archive_and_database_before_switching_launchers() {
    let f = Fixture::new();
    success(f.run(&["install"]));
    let old = fs::read_link(f.bin.join(LINK)).ok();
    let before = if cfg!(windows) {
        fs::read(f.bin.join(LINK)).unwrap()
    } else {
        vec![]
    };
    for (v, ready, good_hash) in [
        ("9.1.0", false, false),
        ("9.2.0", false, true),
        ("9.3.0", true, true),
    ] {
        let (file, archive) = release_archive(&f, v, ready);
        let hash = if good_hash {
            format!("{:x}", Sha256::digest(&archive))
        } else {
            "0".repeat(64)
        };
        let (url, task) = mirror(HashMap::from([
            (
                format!("/appz-code-v{v}/SHA256SUMS"),
                format!("{hash}  {file}\n").into_bytes(),
            ),
            (format!("/appz-code-v{v}/{file}"), archive),
        ]));
        let o = f
            .cmd()
            .args(["update", v])
            .env("T3CODE_RELEASE_BASE_URL", url)
            .output()
            .unwrap();
        task.join().unwrap();
        if ready {
            success(o);
            assert!(f.image(v).is_file());
            let page = f.image(v).with_file_name("client").join("index.html");
            assert_eq!(fs::read_to_string(page).unwrap(), v, "the update left the web app behind");
            if cfg!(windows) {
                assert!(fs::read_to_string(f.bin.join(LINK)).unwrap().contains(v))
            } else {
                assert_eq!(fs::read_link(f.bin.join(LINK)).unwrap(), f.image(v))
            }
        } else {
            assert!(!o.status.success());
            assert!(!f.image(v).exists());
            assert!(
                String::from_utf8_lossy(&o.stderr).contains(if good_hash {
                    "synthetic preflight block"
                } else {
                    "checksum"
                }),
                "{}",
                String::from_utf8_lossy(&o.stderr)
            );
            if cfg!(windows) {
                assert_eq!(fs::read(f.bin.join(LINK)).unwrap(), before)
            } else {
                assert_eq!(fs::read_link(f.bin.join(LINK)).ok(), old)
            }
        }
        assert!(f.image(VERSION).is_file());
    }
}
#[test]
fn an_installed_executable_can_uninstall_itself() {
    let f = Fixture::new();
    success(f.run(&["install"]));
    let mut c = Command::new(f.image(VERSION));
    let donor = f.cmd();
    for (key, value) in donor.get_envs() {
        if let Some(value) = value {
            c.env(key, value);
        } else {
            c.env_remove(key);
        }
    }
    c.args(["uninstall", "--yes"]);
    #[cfg(not(windows))]
    success(c.output().unwrap());
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::process::Stdio;
        use std::time::Duration;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let image_lock = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(f.image(VERSION))
            .unwrap();
        let mut child = c.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        assert!(
            stdout
                .lines()
                .any(|line| line.unwrap().starts_with("Removed "))
        );
        // Keep delete sharing blocked as the uninstaller advances from the launcher to the image.
        std::thread::sleep(Duration::from_millis(200));
        drop(image_lock);
        success(child.wait_with_output().unwrap());
    }
    assert!(!f.bin.join(LINK).exists());
    let versions = f.home.join("runtime/standalone");
    for _ in 0..120 {
        if !versions.exists() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!(
        "Installed image cleanup did not finish: {:?}",
        fs::read_dir(versions).unwrap().collect::<Vec<_>>()
    );
}
#[cfg(target_os = "linux")]
#[test]
fn service_activation_rolls_back_a_failed_restart_and_can_defer_until_restart() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let f = Fixture::new();
    let tools = f.root.path().join("empty");
    fs::create_dir(&tools).unwrap();
    let fake = tools.join("systemctl");
    fs::write(
        &fake,
        r#"#!/bin/sh
case "$*" in
*restart*)
    state="$T3CODE_HOME/runtime/service-state.json"
    if [ -d "$state.selection-lock" ]; then : > "$T3CODE_HOME/manager-held-lease"; fi
    if [ -n "$EXTERNAL_SELECTION" ]; then printf '%s' "$EXTERNAL_SELECTION" > "$state"; fi
    if [ "$REPLACE_IDENTICAL_SELECTION" = yes ]; then
        /bin/cp "$state" "$state.replacement" && /bin/mv "$state.replacement" "$state" || exit 2
    fi
    [ "$FAIL_RESTART" != yes ] ;;
*) exit 0 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    success(f.run(&["install"]));
    let login = tools.join("loginctl");
    fs::write(&login, "#!/bin/sh\necho yes\n").unwrap();
    fs::set_permissions(login, fs::Permissions::from_mode(0o755)).unwrap();
    success(f.run(&["service", "install"]));
    let state = f.home.join("runtime/service-state.json");
    let installed = serde_json::json!({
        "protocol": 4, "activeVersion": VERSION,
        "update": {"id": "previous-update", "status": "committed",
                   "fromVersion": "0.0.1", "targetVersion": VERSION},
    });
    fs::write(&state, installed.to_string()).unwrap();
    let selected = || serde_json::from_slice::<serde_json::Value>(&fs::read(&state).unwrap()).unwrap();
    let v = "9.4.0";
    let (file, archive) = release_archive(&f, v, true);
    let hash = format!("{:x}", Sha256::digest(&archive));
    let (url, task) = mirror(HashMap::from([
        (
            format!("/appz-code-v{v}/SHA256SUMS"),
            format!("{hash}  {file}\n").into_bytes(),
        ),
        (format!("/appz-code-v{v}/{file}"), archive),
    ]));
    let o = f
        .cmd()
        .args(["update", v, "--yes"])
        .env("T3CODE_RELEASE_BASE_URL", &url)
        .env("FAIL_RESTART", "yes")
        .output()
        .unwrap();
    task.join().unwrap();
    assert!(!o.status.success());
    assert_eq!(selected(), installed);
    assert_eq!(fs::read_link(f.bin.join(LINK)).unwrap(), f.image(VERSION));
    assert!(!f.home.join("manager-held-lease").exists());

    let identical = f.cmd()
        .args(["update", v, "--yes"])
        .env("T3CODE_RELEASE_BASE_URL", &url)
        .env("FAIL_RESTART", "yes")
        .env("REPLACE_IDENTICAL_SELECTION", "yes")
        .output().unwrap();
    assert!(!identical.status.success());
    assert_eq!(selected(), serde_json::json!({"protocol": 4, "activeVersion": v}));
    fs::write(&state, installed.to_string()).unwrap();

    let external = serde_json::json!({"protocol": 4, "activeVersion": "0.0.2"});
    let o = f.cmd()
        .args(["update", v, "--yes"])
        .env("T3CODE_RELEASE_BASE_URL", &url)
        .env("FAIL_RESTART", "yes")
        .env("EXTERNAL_SELECTION", external.to_string())
        .output().unwrap();
    assert!(!o.status.success());
    assert_eq!(selected(), external);
    assert!(!f.home.join("manager-held-lease").exists());

    let runtime = state.parent().unwrap();
    let lock = runtime.join("service-state.json.selection-lock");
    fs::create_dir(&lock).unwrap();
    let proc_stat = fs::read_to_string("/proc/stat").unwrap();
    let boot = proc_stat.lines().find_map(|line| line.strip_prefix("btime ")).unwrap();
    let owner = lock.join(format!(
        "{}.{boot}.00000000-0000-4000-8000-000000000000",
        std::process::id(),
    ));
    fs::write(&owner, "").unwrap();
    let mut update = f.cmd().args(["update", v])
        .env("T3CODE_RELEASE_BASE_URL", url)
        .env("FAIL_RESTART", "yes")
        .stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let waited = loop {
        if fs::read_dir(runtime).unwrap().any(|entry| {
            entry.unwrap().file_name().to_string_lossy().starts_with("service-state.json.selection-lock.")
        }) {
            break true;
        }
        if update.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(25));
    };
    let unchanged = selected() == external;
    let owns_lease = owner.is_file();
    if owns_lease {
        fs::remove_file(owner).unwrap();
        if let Err(error) = fs::remove_dir(lock) {
            assert!(matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty,
            ), "could not release the fixture lease: {error}");
        }
    }
    if !waited || !owns_lease {
        let _ = update.kill();
    }
    let output = update.wait_with_output().unwrap();
    assert!(waited && unchanged && owns_lease, "activation did not wait for the current lease: {output:?}");
    success(output);
    assert_eq!(selected(), serde_json::json!({"protocol": 4, "activeVersion": v}));
    let out = f.run(&["__service-launcher", "--base-dir", f.home.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Active child exited unexpectedly (0)."));
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), v);
}
