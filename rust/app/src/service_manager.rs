use super::{Options, Result, Status, VERSION, env_entries, hint, read};
use crate::service_state::{PendingUpdate, Selection, guard_database, read_selection};
use crate::service_version::{compare, is_exact};
use crate::{service_trial::Control, service_update};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::time::Duration;

#[path = "service_selection_lock.rs"]
mod selection_lock;
#[path = "service_space.rs"]
pub(super) mod space;
pub(crate) use selection_lock::file_identity;
#[path = "service_node.rs"]
mod node;
#[path = "service_restore.rs"]
mod restore;
pub(crate) use restore::{authorize_node_ownership, begin_trial, validate_trial_snapshot};

const WINDOWS_SERVICE_UNIT: &str = "t3code-task.xml";
const WINDOWS_LAUNCHER_PID: &str = "T3_BOOT_WINDOWS_LAUNCHER_PID";
const WINDOWS_RESTART_REQUEST: &str = "runtime/.windows-restart-request";

fn prepare_write(path: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    let dir = path.parent().ok_or("Missing service directory")?;
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
    file.write_all(bytes)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|e| e.to_string())?;
    Ok(file)
}

pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<()> {
    prepare_write(path, bytes)?
        .persist(path)
        .map_err(|e| format!("{}: {}", path.display(), e.error))?;
    Ok(())
}
fn call(program: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    if out.status.success() {
        return Ok(());
    }
    Err(format!(
        "{} {}: {}",
        program.display(),
        args.join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    ))
}
#[cfg(target_os = "linux")]
fn systemd_ready() -> Result<()> {
    if call(Path::new("systemctl"), &["--user", "show-environment"]).is_err() {
        return Err("[user-manager-unavailable] Cannot reach the systemd user manager. Run `systemctl --user status` in a login session for the service user. Install your distribution's systemd user-session support if it is missing; do not run T3 with sudo.".into());
    }
    let uid = unsafe { libc::geteuid() }.to_string();
    let response = Command::new("loginctl")
        .args(["show-user", &uid, "--property=Linger", "--value"])
        .output()
        .ok()
        .filter(|r| r.status.success());
    match response.as_ref().map(|r|String::from_utf8_lossy(&r.stdout).trim().to_owned()).as_deref() {
        Some("yes")=>Ok(()),
        Some("no")=>Err("[linger-disabled] Lingering is disabled. Appz Studio will stop when your last login session ends and will not start at boot. Run `sudo loginctl enable-linger \"$(id -un)\"` on this machine, then retry the service command as your normal user.".into()),
        _=>Err("[linger-unavailable] Cannot check whether this user can run services after logout. Run `loginctl show-user \"$(id -un)\" --property=Linger` and check that systemd-logind is available.".into()),
    }
}
fn xml(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
fn systemd_arg(v: &str) -> String {
    format!(
        "\"{}\"",
        v.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('%', "%%")
    )
}
fn system32(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32")
        .join(name)
}
fn task_name() -> String {
    format!(
        "t3code-{}-{}",
        std::env::var("USERDOMAIN").unwrap_or_default(),
        std::env::var("USERNAME").unwrap_or_default()
    )
}

fn definition(s: &Status, exe: &Path) -> Result<String> {
    let base = s.base.to_str().ok_or("Service path must be UTF-8")?;
    let exe = exe.to_str().ok_or("Executable path must be UTF-8")?;
    let log = s.log().display().to_string();
    if [base, exe, &log]
        .iter()
        .any(|s| s.chars().any(char::is_control))
    {
        return Err("The service path contains an unsupported control character.".into());
    }
    Ok(match std::env::consts::OS {
        "linux" => format!(
            "[Unit]\nDescription=Appz Studio server\nStartLimitIntervalSec=300\nStartLimitBurst=5\n\n[Service]\nType=simple\nWorkingDirectory=%h\nEnvironment=T3CODE_HOME={}\nEnvironment=T3_BOOT_SERVICE_UNIT=t3code.service\nExecStart={} __service-launcher\nKillMode=mixed\nOOMPolicy=continue\nRestart=always\nRestartSec=5\nCPUWeight=1000\nIOWeight=1000\nMemoryLow=1536M\nOOMScoreAdjust=100\nStandardOutput=append:{}\nStandardError=append:{}\n\n[Install]\nWantedBy=default.target\n",
            systemd_arg(base),
            systemd_arg(exe).replace('$', "$$"),
            log.replace('%', "%%"),
            log.replace('%', "%%")
        ),
        "macos" => format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>Label</key><string>com.t3tools.t3code.service</string><key>ProgramArguments</key><array><string>{}</string><string>__service-launcher</string></array><key>EnvironmentVariables</key><dict><key>T3CODE_HOME</key><string>{}</string><key>T3_BOOT_SERVICE_UNIT</key><string>com.t3tools.t3code.service.plist</string></dict><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>StandardOutPath</key><string>{}</string><key>StandardErrorPath</key><string>{}</string></dict></plist>\n",
            xml(exe),
            xml(base),
            xml(&log),
            xml(&log)
        ),
        "windows" => {
            let user = format!(
                "{}\\{}",
                std::env::var("USERDOMAIN").unwrap_or_default(),
                std::env::var("USERNAME").unwrap_or_default()
            );
            let args = format!(
                "--headless \"{exe}\" \"__service-launcher\" \"--base-dir\" \"{}\" \"--log-file\" \"{log}\" \"--service-unit\" \"t3code-task.xml\"",
                format!(
                    "{base}{}",
                    "\\".repeat(base.len() - base.trim_end_matches('\\').len())
                )
            );
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\r\n<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\"><RegistrationInfo><Description>Appz Studio server</Description></RegistrationInfo><Triggers><LogonTrigger><Repetition><Interval>PT1M</Interval><StopAtDurationEnd>false</StopAtDurationEnd></Repetition><UserId>{}</UserId></LogonTrigger></Triggers><Principals><Principal id=\"Author\"><UserId>{}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy><DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries><ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>5</Priority></Settings><Actions Context=\"Author\"><Exec><Command>{}</Command><Arguments>{}</Arguments></Exec></Actions></Task>\r\n",
                xml(&user),
                xml(&user),
                xml(&system32("conhost.exe").to_string_lossy()),
                xml(&args)
            )
        }
        _ => return Err("Background service unavailable.".into()),
    })
}
fn encode(text: &str) -> Vec<u8> {
    if cfg!(windows) {
        [255, 254]
            .into_iter()
            .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
            .collect()
    } else {
        text.as_bytes().to_vec()
    }
}

fn command(action: &str, unit: &Path) -> Result<()> {
    match std::env::consts::OS {
        "linux" => {
            let ctl = Path::new("systemctl");
            match action {
                "install" => {
                    call(ctl, &["--user", "daemon-reload"])?;
                    call(ctl, &["--user", "enable", "t3code.service"])?;
                    call(ctl, &["--user", "restart", "t3code.service"])
                }
                "maintenance-stop" => call(ctl, &["--user", "stop", "t3code.service"]),
                "maintenance-start" => call(ctl, &["--user", "start", "t3code.service"]),
                "restart" => call(ctl, &["--user", "restart", "t3code.service"]),
                "uninstall" => call(ctl, &["--user", "disable", "--now", "t3code.service"]),
                "reload" => call(ctl, &["--user", "daemon-reload"]),
                _ => unreachable!(),
            }
        }
        "macos" => {
            let uid = Command::new("id")
                .arg("-u")
                .output()
                .map_err(|e| e.to_string())?;
            let uid = String::from_utf8_lossy(&uid.stdout)
                .trim()
                .parse::<u32>()
                .map_err(|e| e.to_string())?;
            let domain = format!("gui/{uid}");
            let ctl = Path::new("launchctl");
            launchd_command(action, &domain, unit, |args| call(ctl, args))
        }
        "windows" => {
            let ctl = system32("schtasks.exe");
            let name = task_name();
            match action {
                "install" | "restart-prepare" => {
                    call(
                        &ctl,
                        &[
                            "/Create",
                            "/TN",
                            &name,
                            "/XML",
                            unit.to_str().ok_or("Invalid task path")?,
                            "/F",
                        ],
                    )?;
                    if action == "restart-prepare" {
                        Ok(())
                    } else {
                        end_and_run_windows_task(&ctl, &name)
                    }
                }
                "maintenance-stop" => {
                    call(&ctl, &["/Change", "/TN", &name, "/Disable"])?;
                    call(&ctl, &["/End", "/TN", &name])
                }
                "maintenance-start" => {
                    call(&ctl, &["/Change", "/TN", &name, "/Enable"])?;
                    call(&ctl, &["/Run", "/TN", &name])
                }
                "restart" => end_and_run_windows_task(&ctl, &name),
                "uninstall" => {
                    let _ = call(&ctl, &["/End", "/TN", &name]);
                    call(&ctl, &["/Delete", "/TN", &name, "/F"])
                }
                "reload" => Ok(()),
                _ => unreachable!(),
            }
        }
        _ => Err("Background service unavailable.".into()),
    }
}

fn launchd_command(
    action: &str,
    domain: &str,
    unit: &Path,
    mut run: impl FnMut(&[&str]) -> Result<()>,
) -> Result<()> {
    let target = format!("{domain}/com.t3tools.t3code.service");
    let plist = || unit.to_str().ok_or("Invalid plist path");
    match action {
        "install" => {
            let _ = run(&["bootout", &target]);
            run(&["enable", &target])?;
            run(&["bootstrap", domain, plist()?])
        }
        "maintenance-stop" | "uninstall" => run(&["bootout", &target]),
        "maintenance-start" => run(&["bootstrap", domain, plist()?]),
        "restart" => {
            let bootstrap = ["bootstrap", domain, plist()?];
            // Wait for launchd to unload the old agent before reloading its plist.
            let _ = run(&["bootout", "--wait", &target]);
            let _ = run(&["enable", &target]);
            let result = run(&bootstrap);
            if result.is_err() {
                let _ = run(&bootstrap);
            }
            result
        }
        "reload" => Ok(()),
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod launchd_tests {
    use super::*;

    #[test]
    fn restart_reloads_the_saved_plist_even_if_the_agent_was_unloaded() {
        let mut calls = Vec::new();
        let result = launchd_command(
            "restart",
            "gui/501",
            Path::new("saved agent.plist"),
            |args| {
                calls.push(args.join(" "));
                match args[0] {
                    "bootout" | "enable" => Err("agent not loaded".into()),
                    _ => Ok(()),
                }
            },
        );
        assert_eq!(result, Ok(()));
        assert_eq!(
            calls,
            [
                "bootout --wait gui/501/com.t3tools.t3code.service",
                "enable gui/501/com.t3tools.t3code.service",
                "bootstrap gui/501 saved agent.plist",
            ]
        );
    }

    #[test]
    fn restart_attempts_to_restore_service_after_bootstrap_failure() {
        let mut starts = 0;
        let result = launchd_command(
            "restart",
            "gui/501",
            Path::new("saved agent.plist"),
            |args| {
                if args[0] == "bootstrap" {
                    starts += 1;
                    if starts == 1 {
                        return Err("first bootstrap failed".into());
                    }
                }
                Ok(())
            },
        );
        assert_eq!(starts, 2);
        assert_eq!(result, Err("first bootstrap failed".into()));
    }
}

fn end_and_run_windows_task(scheduler: &Path, task: &str) -> Result<()> {
    let _ = call(scheduler, &["/End", "/TN", task]);
    call(scheduler, &["/Run", "/TN", task])
}

fn restart_systemd(queued: bool) -> Result<()> {
    const UNIT: &str = "t3code.service";
    let systemctl = |args: &[&str]| call(Path::new("systemctl"), args);
    let reset_failed = || {
        let _ = systemctl(&["--user", "reset-failed", UNIT]);
    };
    if !queued {
        systemctl(&["--user", "stop", UNIT])?;
    }
    let activate = || {
        systemctl(&["--user", "daemon-reload"])?;
        systemctl(&["--user", "enable", UNIT])?;
        reset_failed();
        if queued {
            systemctl(&["--user", "restart", "--no-block", UNIT])
        } else {
            systemctl(&["--user", "restart", UNIT])
        }
    };
    let result = activate();
    if result.is_err() && !queued {
        // Try to bring the stopped service back even if refreshing its definition failed.
        reset_failed();
        let _ = systemctl(&["--user", "restart", UNIT]);
    }
    result
}

fn restart_windows(base: &Path, unit: &Path) -> Result<()> {
    use crate::ownership;

    let scheduler = system32("schtasks.exe");
    let task = task_name();
    let xml = unit.to_str().ok_or("Invalid task path")?;
    {
        let _unit = selection_lock::acquire(unit).map_err(|error| error.to_string())?;
        if let Err(error) = call(&scheduler, &["/Change", "/TN", &task, "/DISABLE"]) {
            let absent = Command::new(&scheduler)
                .args(["/Query", "/TN", &task, "/HRESULT"])
                .output()
                .is_ok_and(|out| out.status.code().map(|code| code as u32) == Some(0x80070002));
            if !absent {
                return Err(error);
            }
        }
    }
    // Ending the scheduled task can return before the console and launcher exit.
    let _ = call(&scheduler, &["/End", "/TN", &task]);
    let path = launcher_lock_path(base);
    let start = std::time::Instant::now();
    while path
        .try_exists()
        .map_err(|error| format!("{}: {error}", path.display()))?
    {
        match ownership::acquire(&path, Duration::ZERO) {
            Ok(_) => break,
            Err(error) if !ownership::busy(&error) => {
                return Err(format!("{}: {error}", path.display()));
            }
            Err(_) if start.elapsed() >= Duration::from_secs(120) => {
                return Err(
                    "Timed out waiting for the Appz Studio service launcher to stop.".into(),
                );
            }
            Err(_) => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    let run = || call(&scheduler, &["/Run", "/TN", &task]);
    let result =
        call(&scheduler, &["/Create", "/XML", xml, "/TN", &task, "/F"]).and_then(|()| run());
    if result.is_err() {
        let _ = call(&scheduler, &["/Change", "/TN", &task, "/ENABLE"]).and_then(|()| run());
    }
    result
}

fn validate_owner(s: &Status, unit: &Path) -> Result<()> {
    if let Some(other) = s.other() {
        return Err(format!(
            "The Appz Studio service serves {}. Pass its --base-dir to manage it.",
            other.display()
        ));
    }
    if s.installed() && s.owner.is_none() {
        return Err(format!(
            "The service's T3 home could not be determined. Check {}.",
            unit.display()
        ));
    }
    Ok(())
}

fn write_install_file(path: &Path, contents: &[u8]) -> Result<()> {
    write(path, contents)?;
    sync_parent(path)
}

fn sync_parent(path: &Path) -> Result<()> {
    // NTFS journals the rename. POSIX needs an explicit directory sync.
    #[cfg(unix)]
    if let Some(directory) = path.parent()
        && let Err(error) = fs::File::open(directory).and_then(|file| file.sync_all())
        && error.raw_os_error() != Some(libc::EPERM)
    {
        return Err(format!("{}: {error}", directory.display()));
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn check_install_version(s: &Status, opts: &Options) -> Result<()> {
    use crate::service_version::{compare, is_exact};

    if !opts.downgrade
        && let Some(version) = s.version.as_deref().filter(|version| is_exact(version))
        && compare(VERSION, version).is_lt()
    {
        return Err(format!(
            "Refusing to replace t3@{version} with older t3@{VERSION}. Run the command again with --allow-downgrade to continue."
        ));
    }
    Ok(())
}

fn install(s: &Status, unit: &Path, opts: &Options) -> Result<bool> {
    check_install_version(s, opts)?;
    #[cfg(target_os = "linux")]
    systemd_ready()?;
    let binary = crate::install_cli::pin_service_binary(&s.base)?;
    let was_running = s.installed() && running(unit);
    let state_path = s.base.join("runtime/service-state.json");
    let restart_pending = s.base.join("runtime/.restart-pending");
    let previously_installed = {
        let _state = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
        let _unit = selection_lock::acquire(unit).map_err(|error| error.to_string())?;
        let refreshed = Status::load(opts.base.as_deref())?;
        validate_owner(&refreshed, unit)?;
        if read(&state_path)?
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .is_some_and(|state| {
                state
                    .pointer("/update/status")
                    .is_some_and(|status| status == "pending")
            })
        {
            return Err("A service update is pending.".into());
        }
        check_install_version(&refreshed, opts)?;
        let rendered = definition(&refreshed, &binary)?;
        if was_running
            && refreshed.definition.as_deref() == Some(&rendered)
            && refreshed.version.as_deref() == Some(VERSION)
            && !restart_pending
                .try_exists()
                .map_err(|error| error.to_string())?
        {
            return Ok(false);
        }
        fs::create_dir_all(refreshed.log().parent().unwrap()).map_err(|error| error.to_string())?;
        if !refreshed.installed()
            && !refreshed.variables.contains_key("T3CODE_HOST")
            && !refreshed.variables.contains_key("T3CODE_LAN")
        {
            let service_env = refreshed.base.join("service.env");
            let mut settings = read(&service_env)?.unwrap_or_default();
            if !settings.is_empty() && !settings.ends_with('\n') {
                settings.push('\n');
            }
            settings.push_str("T3CODE_LAN=false\n");
            write(&service_env, settings.as_bytes())?;
        }
        write(&restart_pending, format!("{VERSION}\n").as_bytes())?;
        let selected =
            serde_json::to_string_pretty(&json!({"protocol": 4, "activeVersion": VERSION}))
                .map_err(|error| error.to_string())?;
        write_install_file(&state_path, format!("{selected}\n").as_bytes())?;
        write_install_file(unit, &encode(&rendered))?;
        refreshed.installed()
    };

    // The manager may wait for a launcher that itself needs the selection lease.
    if let Err(error) = command("install", unit) {
        if previously_installed {
            let _ = command("restart", unit);
        }
        return Err(error);
    }

    let _state = selection_lock::acquire(&state_path).map_err(|error| error.to_string())?;
    let state = read(&state_path)?.and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if state.is_some_and(|state| {
        matches!(state["protocol"].as_f64(), Some(3.0 | 4.0))
            && state["activeVersion"] == VERSION
            && state.get("update").is_none()
    }) {
        match fs::remove_file(&restart_pending) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(true)
}
pub(super) fn running(_unit: &Path) -> bool {
    if cfg!(target_os = "linux") {
        return call(
            Path::new("systemctl"),
            &["--user", "is-active", "t3code.service"],
        )
        .is_ok();
    }
    if cfg!(windows) {
        let cmd = system32("WindowsPowerShell/v1.0/powershell.exe");
        if cmd.is_file() {
            // Task Scheduler's numeric state is locale-independent.
            return Command::new(cmd).args(["-NoProfile","-NonInteractive","-Command",
                "$ErrorActionPreference='Stop'; $s=New-Object -ComObject Schedule.Service; $s.Connect(); $t=$s.GetFolder('\\').GetTask($env:T3_SERVICE_TASK_QUERY); if($t.State -eq 4){exit 0}else{exit 1}"])
                .env("T3_SERVICE_TASK_QUERY",task_name()).output().is_ok_and(|p|p.status.success());
        }
        return call(&system32("schtasks.exe"), &["/Query", "/TN", &task_name()]).is_ok();
    }
    let uid = Command::new("id")
        .arg("-u")
        .output()
        .ok()
        .and_then(|out| String::from_utf8(out.stdout).ok())
        .and_then(|v| v.trim().parse::<u32>().ok());
    uid.is_some_and(|uid| {
        call(
            Path::new("launchctl"),
            &["print", &format!("gui/{uid}/com.t3tools.t3code.service")],
        )
        .is_ok()
    })
}
pub(super) fn change(action: &str, s: &Status, opts: &Options) -> Result<()> {
    change_version(action, s, opts, None)
}

fn service_operation_lock(unit: &Path) -> std::io::Result<fs::File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(unit.with_extension("t3-lock"))
}

pub(super) fn change_version(
    action: &str,
    s: &Status,
    opts: &Options,
    target_version: Option<&str>,
) -> Result<()> {
    let unit = s.unit.as_deref().ok_or("Background service unavailable.")?;
    fs::create_dir_all(unit.parent().unwrap()).map_err(|e| e.to_string())?;
    let lock = service_operation_lock(unit).map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|_| "Another service operation is in progress.")?;
    let refreshed = Status::load(opts.base.as_deref())?;
    validate_owner(&refreshed, unit)?;
    match action {
        "activate-native" => {
            if !is_native_service(&refreshed)? {
                return Err("The standalone service definition changed.".into());
            }
            let v = target_version.ok_or("Missing target version")?;
            crate::install_cli::pinned_service_binary(&s.base, v)?;
            let path = s.base.join("runtime/service-state.json");
            let selected = serde_json::to_vec_pretty(&json!({"protocol": 4, "activeVersion": v}))
                .map_err(|e| e.to_string())?;
            let (old, published) = {
                let _selection = selection_lock::acquire(&path).map_err(|e| e.to_string())?;
                let old = fs::read(&path).map_err(|e| e.to_string())?;
                let state: Value = serde_json::from_slice(&old).map_err(|e| e.to_string())?;
                if state
                    .pointer("/update/status")
                    .is_some_and(|status| status == "pending")
                {
                    return Err("A service update is pending.".into());
                }
                let prepared = prepare_write(&path, &selected)?;
                let published = selection_lock::PublishedSelection::publish(prepared, &path)
                    .map_err(|error| format!("{}: {error}", path.display()))?;
                (old, published)
            };
            if opts.yes
                && let Err(err) = command("restart", unit)
            {
                let restored = {
                    let _selection = selection_lock::acquire(&path).map_err(|e| e.to_string())?;
                    if published
                        .unchanged(&path, &selected)
                        .map_err(|error| error.to_string())?
                    {
                        write(&path, &old)?;
                        true
                    } else {
                        false
                    }
                };
                if restored {
                    let _ = command("restart", unit);
                }
                return Err(err);
            }
        }
        "install" | "update" => {
            if action == "update" {
                println!(
                    "`t3 service update` is deprecated: run `t3 update` to move to a newer release, or `t3 service install` to repair the service. Repairing now."
                );
            }
            if install(&refreshed, unit, opts)? {
                println!(
                    "Service {} · t3@{VERSION}\nLog: {}",
                    if refreshed.installed() {
                        "updated"
                    } else {
                        "installed"
                    },
                    s.log().display()
                );
                if action == "install" && !refreshed.installed() {
                    println!(
                        "Run `{}` to choose how your other devices reach it.",
                        hint("up", opts.base.as_deref())
                    );
                }
            } else {
                println!(
                    "Appz Studio service is already installed with t3@{VERSION} ({}).",
                    std::env::current_exe()
                        .map_err(|e| e.to_string())?
                        .display()
                );
            }
        }
        "restart" => {
            let service_unit = std::env::var_os("T3_BOOT_SERVICE_UNIT");
            let queued = service_unit.as_deref().is_some_and(|unit| {
                (cfg!(target_os = "linux") && unit == "t3code.service")
                    || (cfg!(windows) && unit == WINDOWS_SERVICE_UNIT)
            });
            if cfg!(target_os = "linux") {
                restart_systemd(queued)?;
            } else if cfg!(windows) {
                if queued {
                    command("restart-prepare", unit)?;
                    if let Some(pid) = std::env::var(WINDOWS_LAUNCHER_PID)
                        .ok()
                        .and_then(|pid| pid.parse::<u32>().ok())
                    {
                        write(
                            &refreshed.base.join(WINDOWS_RESTART_REQUEST),
                            pid.to_string().as_bytes(),
                        )?;
                    } else {
                        command("restart", unit)?;
                    }
                } else {
                    restart_windows(&refreshed.base, unit)?;
                }
            } else {
                command("restart", unit)?;
            }
            let on_version = refreshed
                .version
                .as_ref()
                .map(|v| format!(" on t3@{v}"))
                .unwrap_or_default();
            if queued {
                println!(
                    "Queued a restart of the Appz Studio service{on_version}. This session runs inside the service and disconnects when it goes down.\nLogs: {}",
                    refreshed.log().display(),
                );
            } else {
                println!("Restarted the Appz Studio service{on_version}.");
            }
        }
        "uninstall" | "uninstall-native" => {
            if action == "uninstall-native" && !is_native_service(&refreshed)? {
                return Err("The standalone service definition changed.".into());
            }
            command("uninstall", unit)?;
            fs::remove_file(unit).map_err(|e| e.to_string())?;
            command("reload", unit)?;
            println!("Removed the Appz Studio service.");
        }
        _ => unreachable!(),
    }
    Ok(())
}

pub(super) fn is_native_service(s: &Status) -> Result<bool> {
    if s.other().is_some() || s.owner.is_none() {
        return Ok(false);
    }
    let Some(unit_text) = s.definition.as_deref() else {
        return Ok(false);
    };
    let versions = s.base.join("runtime/standalone");
    if !versions.is_dir() {
        return Ok(false);
    }
    for e in fs::read_dir(versions).map_err(|e| e.to_string())? {
        let e = e.map_err(|e| e.to_string())?;
        let Some(v) = e.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let exe = e.path().join(if cfg!(windows) {
            "appz-code.exe"
        } else {
            "appz-code"
        });
        if definition(s, &exe)? == unit_text
            && crate::install_cli::pinned_service_binary(&s.base, &v).is_ok()
        {
            return Ok(true);
        }
    }
    Ok(false)
}
pub(super) fn launch(args: &[OsString]) -> Result<ExitCode> {
    let mut args = args.iter();
    let mut base = std::env::var_os("T3CODE_HOME").map(PathBuf::from);
    let mut log = None;
    let mut unit = None;
    while let Some(key) = args.next() {
        let value = args.next().ok_or("Missing service launcher argument")?;
        match key.to_str() {
            Some("--base-dir") => base = Some(value.into()),
            Some("--log-file") => log = Some(PathBuf::from(value)),
            Some("--service-unit") => unit = Some(value),
            _ => return Err("Unknown service launcher argument".into()),
        }
    }
    let base = base.ok_or("Missing service T3 home")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let log = log
        .map(|path| OpenOptions::new().create(true).append(true).open(path))
        .transpose()
        .map_err(|error| error.to_string())?;
    let result = runtime.block_on(supervise(&base, log.as_ref(), unit));
    if let (Err(error), Some(mut log)) = (&result, log.as_ref()) {
        let _ = writeln!(log, "[service-launcher] {error}");
    }
    result
}

fn service_command(
    base: &Path,
    version: Option<&str>,
    log: Option<&fs::File>,
    unit: Option<&OsString>,
) -> Result<Command> {
    let binary = if let Some(version) = version {
        crate::install_cli::pinned_service_binary(base, version)?
    } else {
        std::env::current_exe().map_err(|e| e.to_string())?
    };
    let mut command = configured_service_command(base, binary, log, unit)?;
    command.env(crate::service_state::LAUNCHER_ENV, "1");
    Ok(command)
}

fn configured_service_command(
    base: &Path,
    binary: PathBuf,
    log: Option<&fs::File>,
    unit: Option<&OsString>,
) -> Result<Command> {
    let mut cmd = Command::new(binary);
    let vars: std::collections::HashMap<_, _> =
        env_entries(&read(&base.join("service.env"))?.unwrap_or_default())
            .into_iter()
            .map(|(k, v, _)| (k, v))
            .collect();
    cmd.args(["serve", "--no-browser", "--base-dir"])
        .arg(base)
        .envs(&vars)
        .env_remove(crate::service_trial::ENV)
        .env_remove(service_update::ENV)
        .env_remove(crate::service_state::LAUNCHER_ENV)
        .env_remove(node::CONTEXT)
        .env_remove(node::OWNER_ATTEMPT)
        .env_remove("NODE_CHANNEL_FD")
        .env_remove("NODE_CHANNEL_SERIALIZATION_MODE")
        .env("T3CODE_HOME", base);
    if let Some(unit) = unit {
        cmd.env("T3_BOOT_SERVICE_UNIT", unit);
    }
    if cfg!(windows) && unit.is_some_and(|unit| unit == WINDOWS_SERVICE_UNIT) {
        cmd.env(WINDOWS_LAUNCHER_PID, std::process::id().to_string());
    }
    if !vars.contains_key("T3CODE_HOST")
        && std::env::var_os("T3CODE_HOST").is_none()
        && vars.get("T3CODE_LAN").map_or_else(
            || std::env::var_os("T3_BOOT_SERVICE_UNIT").is_some() || unit.is_some(),
            |v| matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1"),
        )
    {
        cmd.args(["--host", "0.0.0.0"]);
    }
    if let Some(file) = log {
        cmd.stdout(Stdio::from(file.try_clone().map_err(|e| e.to_string())?))
            .stderr(Stdio::from(file.try_clone().map_err(|e| e.to_string())?));
    }
    Ok(cmd)
}

fn clear_restart_pending(base: &Path, marker: &Path, started: &Selection) -> Result<()> {
    let _lease = selection_lock::acquire(&base.join("runtime/service-state.json"))
        .map_err(|error| error.to_string())?;
    let selected = read_selection(base)?;
    let Ok(awaited) = fs::read_to_string(marker) else {
        return Ok(());
    };
    // JavaScript trim includes a BOM and excludes U+0085.
    let awaited =
        awaited.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{0085}'));
    if selected.is_some_and(|selected| {
        selected.version == started.version && selected.update_identity == started.update_identity
    }) && is_exact(awaited)
        && !compare(awaited, &started.version).is_gt()
    {
        match fs::remove_file(marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

fn launcher_lock_path(base: &Path) -> PathBuf {
    base.join("runtime/service-launcher.lock")
}

#[cfg(windows)]
async fn acquire_launcher_lock(base: &Path) -> Result<rusqlite::Connection> {
    use crate::ownership;

    let runtime = base.join("runtime");
    fs::create_dir_all(&runtime).map_err(|error| format!("{}: {error}", runtime.display()))?;
    let path = launcher_lock_path(base);
    let mut attempt = 0;
    loop {
        attempt += 1;
        match ownership::acquire(&path, Duration::ZERO) {
            Ok(lock) => return Ok(lock),
            Err(error) if !ownership::busy(&error) => {
                return Err(format!("{}: {error}", path.display()));
            }
            Err(_) if attempt == 240 => {
                return Err(
                    "Another Appz Studio service launcher still runs for this T3 home.".into(),
                );
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}

async fn supervise(
    base: &Path,
    log: Option<&fs::File>,
    unit: Option<&OsString>,
) -> Result<ExitCode> {
    use crate::ownership;

    let log_state = |line: &str| {
        let mut stderr = std::io::stderr().lock();
        let mut file = log;
        let writer: &mut dyn Write = match file.as_mut() {
            Some(file) => file,
            None => &mut stderr,
        };
        let _ = writeln!(writer, "[service-launcher] {line}");
    };
    let serving_path = ownership::serving_lock_path(base);
    let state_dir = base.join("userdata");
    let stop = launcher_shutdown();
    tokio::pin!(stop);
    // Task Scheduler can report the old task stopped before its launcher exits.
    #[cfg(windows)]
    let _launcher = tokio::select! {
        biased;
        _ = &mut stop => return Ok(ExitCode::SUCCESS),
        lock = acquire_launcher_lock(base) => lock?,
    };
    let restart_request = base.join(WINDOWS_RESTART_REQUEST);
    let accepts_restart = cfg!(windows) && unit.is_some_and(|unit| unit == WINDOWS_SERVICE_UNIT);
    if accepts_restart {
        // Discard a request left by an interrupted launcher before accepting new requests.
        let _ = fs::remove_file(&restart_request);
    }
    let restart = wait_for_windows_restart(base, &restart_request, accepts_restart);
    tokio::pin!(restart);
    // A low-disk retry keeps its version even if an update selects a later restart.
    let mut selection = read_selection(base)?;
    let mut recovering = true;
    let mut serving = None;
    let mut child_failure = None;
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(ExitCode::SUCCESS),
            () = std::future::ready(()) => {}
        }
        // Match the upstream advisory lock. A transient probe or an unwritable lock
        // must not prevent the server from trying to acquire its actual state lock.
        let mut serving_error = None;
        if child_failure.is_none() {
            let attempt = fs::create_dir_all(base.join("runtime"))
                .map_err(|error| error.to_string())
                .and_then(|()| {
                    match ownership::acquire(&serving_path, Duration::from_millis(250)) {
                        Ok(lock) => Ok(Some(lock)),
                        Err(error) if ownership::busy(&error) => Ok(None),
                        Err(error) => Err(error.to_string()),
                    }
                });
            match attempt {
                Ok(lock) => serving = lock,
                Err(error) => {
                    drop(serving.take());
                    serving_error = Some(error);
                }
            }
        }
        if std::mem::take(&mut recovering)
            && let Some(started) = selection.as_ref()
        {
            let marker = base.join("runtime/.restart-pending");
            if let Err(error) = clear_restart_pending(base, &marker, started) {
                log_state(&format!("Could not clear {}: {error}", marker.display()));
            }
            let _ = restore::discard_terminal(base, started);
        }
        let pending = selection.as_ref().and_then(|state| state.pending.clone());
        let database = pending.as_ref().map(|pending| pending.database.as_path());
        let needs_snapshot = match pending.as_ref() {
            Some(pending) => restore::failure_reason(base, pending)?.is_none(),
            None => false,
        };
        if !needs_snapshot && let Some(available) = space::blocker(base, database) {
            drop(serving.take());
            log_state(&format!(
                "Appz Studio needs at least {} bytes free before starting the server; {available} bytes available. Waiting for free space before retrying.",
                space::MINIMUM,
            ));
            tokio::select! {
                biased;
                _ = &mut stop => return Ok(ExitCode::SUCCESS),
                () = space::wait_for_space(base, database) => {}
            }
            child_failure = None;
            continue;
        }
        if let Some(error) = child_failure {
            return Err(error);
        }
        let mut activated = None;
        if let Some(pending) = pending.as_ref() {
            let failed = !needs_snapshot;
            if let Some(error) = serving_error {
                return Err(format!(
                    "Could not lock {} for the staged update: {error}",
                    serving_path.display()
                ));
            }
            let recovery = if serving.is_none() {
                restore::Recovery::HomeOwned
            } else if failed {
                restore::pending_failure(base, &state_dir, pending)?
            } else {
                restore::prepare_snapshot(base, &state_dir, pending)?
            };
            if matches!(recovery, restore::Recovery::HomeOwned) {
                drop(serving.take());
                if failed {
                    log_state(
                        "Another Appz Studio server owns this T3 home. Waiting to restore the database.",
                    );
                } else {
                    log_state(
                        "Another Appz Studio server owns this T3 home. Waiting to snapshot the database.",
                    );
                }
                tokio::select! {
                    biased;
                    _ = &mut stop => return Ok(ExitCode::SUCCESS),
                    () = wait_for_free_home(&state_dir) => {}
                }
                selection = read_selection(base)?;
                continue;
            }
            selection = read_selection(base)?;
            if !failed
                && selection.as_ref().and_then(|state| state.pending.as_ref()) == Some(pending)
            {
                let native = crate::install_cli::pinned_service_candidate_exists(
                    base,
                    &pending.target_version,
                )?;
                let node_binary = if native {
                    None
                } else {
                    node::trial_candidate(base, &pending.target_version)
                        .map_err(|error| error.to_string())?
                };
                if native || node_binary.is_some() {
                    match activate_trial(base, pending, log, unit, stop.as_mut(), node_binary)
                        .await?
                    {
                        TrialResult::Active(child, channel) => {
                            selection = read_selection(base)?;
                            activated = Some((child, channel));
                        }
                        TrialResult::Stopped => return Ok(ExitCode::SUCCESS),
                        TrialResult::Retry => {
                            drop(serving.take());
                            selection = read_selection(base)?;
                            continue;
                        }
                        TrialResult::HomeOwned => {
                            drop(serving.take());
                            log_state(
                                "Another Appz Studio server owns this T3 home. Waiting to retry the staged update.",
                            );
                            tokio::select! {
                                biased;
                                _ = &mut stop => return Ok(ExitCode::SUCCESS),
                                () = wait_for_free_home(&state_dir) => {}
                            }
                            selection = read_selection(base)?;
                            continue;
                        }
                    }
                }
            }
        }
        let (mut child, mut active_channel) = if let Some(activated) = activated {
            activated
        } else {
            // A trial may have migrated the database before recording its outcome.
            guard_database(base)?;
            if let Some(selected) = selection.as_ref()
                && selected
                    .update_identity
                    .as_ref()
                    .is_some_and(|(_, status)| status == "committed")
                && !restore::confirm_committed_selection(base, selected)?
            {
                drop(serving.take());
                selection = read_selection(base)?;
                continue;
            }
            let version = selection.as_ref().map(|state| state.version.as_str());
            active_child(base, version, log, unit).await?
        };
        let mut handoff = None;
        let mut native_stop = None;
        let status = loop {
            let message = async {
                match (&mut active_channel, handoff) {
                    (Some(ActiveChannel::Node(channel)), None) => {
                        channel.receive().await.map(|value| (None, value))
                    }
                    (Some(ActiveChannel::Native(channel)), None) => channel
                        .receive()
                        .await
                        .map(|(control, value)| (Some(control), value)),
                    _ => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _operation = &mut restart => {
                    // Keep the child job alive until Task Scheduler accepts the replacement.
                    end_and_run_windows_task(&system32("schtasks.exe"), &task_name())?;
                    return Ok(ExitCode::SUCCESS);
                }
                _ = &mut stop => {
                    stop_active_child(&mut child, &mut active_channel, native_stop.take()).await;
                    return Ok(ExitCode::SUCCESS);
                }
                status = child_exit(&mut child) => break Some(status.map_err(|error| error.to_string())?),
                () = async {
                    match handoff {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => {
                    stop_active_child(&mut child, &mut active_channel, native_stop.take()).await;
                    break None;
                }
                message = message => {
                    let Ok((control, message)) = message else {
                        active_channel = None;
                        continue;
                    };
                    if message["type"] != "request-update" {
                        continue;
                    }
                    let result = if serving.is_some() {
                        stage_update_request(base, selection.as_ref(), &message)
                    } else {
                        Err("The launcher does not hold the service lock.".into())
                    };
                    if let Some(mut control) = control {
                        let sent = tokio::time::timeout(Duration::from_secs(2), service_update::reply(&mut control, &result)).await;
                        if result.is_ok() && sent.is_ok_and(|result| result.is_ok()) {
                            native_stop = Some(control);
                        }
                    } else if let Some(ActiveChannel::Node(channel)) = &mut active_channel {
                        let reply = match &result {
                            Ok(id) => json!({"type": "update-accepted", "updateId": id}),
                            Err(reason) => json!({"type": "update-rejected", "reason": reason}),
                        };
                        if !tokio::time::timeout(Duration::from_secs(2), channel.send(reply)).await
                            .is_ok_and(|result| result.is_ok())
                        {
                            active_channel = None;
                        }
                    }
                    if result.is_ok() {
                        handoff = Some(tokio::time::Instant::now() + Duration::from_secs(2));
                    }
                }
            }
        };
        drop(child);
        if handoff.is_some() {
            drop(serving.take());
            selection = read_selection(base)?;
            continue;
        }
        let status = status.expect("active child exit without a scheduled handoff");
        if status.code() != Some(i32::from(ownership::STATE_DIR_OWNED_EXIT_CODE)) {
            let code = status
                .code()
                .map_or_else(|| "unknown".into(), |code| code.to_string());
            child_failure = Some(format!("Active child exited unexpectedly ({code})."));
            continue;
        }
        drop(serving.take());
        log_state(
            "Another Appz Studio server owns this T3 home. This service starts again once it stops.",
        );
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(ExitCode::SUCCESS),
            () = wait_for_free_home(&state_dir) => {}
        }
        log_state("The T3 home is free again. Starting the server.");
        selection = read_selection(base)?;
    }
}

async fn stop_active_child(
    child: &mut crate::provider_run::Tree,
    channel: &mut Option<ActiveChannel>,
    native_stop: Option<Control>,
) {
    if let Some(mut control) = native_stop {
        let _ = tokio::time::timeout(Duration::from_secs(2), control.send("stop", json!({}))).await;
    } else if let Some(ActiveChannel::Node(channel)) = channel {
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            channel.send(json!({"type": "stop"})),
        )
        .await;
    } else {
        #[cfg(unix)]
        child.terminate();
        #[cfg(not(unix))]
        return;
    }
    let _ = tokio::time::timeout(Duration::from_secs(5), child_exit(child)).await;
}

fn stage_update_request(
    base: &Path,
    active: Option<&Selection>,
    message: &Value,
) -> Result<String> {
    let active = active.ok_or("The requesting server is not the selected active version.")?;
    let version = message["targetVersion"]
        .as_str()
        .filter(|version| is_exact(version))
        .ok_or("The requested target is not an exact version.")?;
    if !compare(version, &active.version).is_gt() {
        return Err("Remote updates must select a newer server version.".into());
    }
    let database = message["dbPath"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or("The requested database path is not absolute.")?;
    let state_path = base.join("runtime/service-state.json");
    let _lease = selection_lock::try_acquire(&state_path)
        .map_err(|error| error.to_string())?
        .ok_or("Another process is changing the service selection.")?;
    let selected = read_selection(base)?;
    if selected
        .as_ref()
        .is_some_and(|state| state.pending.is_some())
    {
        return Err("Another server update is already pending.".into());
    }
    if selected.as_ref() != Some(active) {
        return Err("The requesting server is not the selected active version.".into());
    }
    if !crate::install_cli::pinned_service_candidate_exists(base, version)?
        && node::trial_candidate(base, version)
            .map_err(|error| error.to_string())?
            .is_none()
    {
        return Err(
            "The requested target runtime is missing, incomplete, or cannot run a trial.".into(),
        );
    }
    let pending = PendingUpdate {
        id: uuid::Uuid::new_v4().to_string(),
        database: database.to_path_buf(),
        from_version: active.version.clone(),
        target_version: version.into(),
    };
    restore::check_snapshot_capacity(base, &base.join("userdata"), &pending)?;
    restore::publish_pending(&state_path, &pending)?;
    Ok(pending.id)
}

enum ActiveChannel {
    Node(node::Channel),
    Native(service_update::Launcher),
}

enum TrialResult {
    Active(crate::provider_run::Tree, Option<ActiveChannel>),
    Stopped,
    Retry,
    HomeOwned,
}

async fn active_child(
    base: &Path,
    version: Option<&str>,
    log: Option<&fs::File>,
    unit: Option<&OsString>,
) -> Result<(crate::provider_run::Tree, Option<ActiveChannel>)> {
    if let Some(version) = version
        && !crate::install_cli::pinned_service_candidate_exists(base, version)?
        && let Some(binary) = node::candidate(base, version).map_err(|error| error.to_string())?
    {
        let mut command = configured_service_command(base, binary, log, unit)?;
        let channel = node::Channel::attach(&mut command, base, version, None).await?;
        let child =
            crate::provider_run::Tree::new(&mut command).map_err(|error| error.to_string())?;
        return Ok((child, Some(ActiveChannel::Node(channel))));
    }
    let mut command = service_command(base, version, log, unit)?;
    let channel = service_update::Launcher::attach(&mut command).await;
    let child = crate::provider_run::Tree::new(&mut command).map_err(|error| error.to_string())?;
    Ok((child, channel.map(ActiveChannel::Native)))
}

enum TrialChannel {
    Native(tokio::net::TcpListener, crate::service_trial::Context),
    Node(node::Channel),
}

enum PreparedChannel {
    Native(crate::service_trial::Control),
    Node(node::Channel),
}

async fn activate_trial(
    base: &Path,
    pending: &PendingUpdate,
    log: Option<&fs::File>,
    unit: Option<&OsString>,
    mut stop: std::pin::Pin<&mut impl std::future::Future<Output = ()>>,
    node_binary: Option<PathBuf>,
) -> Result<TrialResult> {
    use crate::{
        provider_run::Tree,
        service_trial::{Context, ENV},
    };
    let node_attempt = node_binary
        .as_ref()
        .map(|_| uuid::Uuid::new_v4().to_string());
    let rollback = |status, reason: &str| {
        if let Some(attempt) = &node_attempt
            && !restore::node_trial_admitted(base, pending, attempt)?
        {
            restore::preserve_unadmitted_node_trial(base, pending, false)?;
        }
        let recovery =
            restore::rollback_trial(base, &base.join("userdata"), pending, status, reason)?;
        Ok(match recovery {
            restore::Recovery::Ready => TrialResult::Retry,
            restore::Recovery::HomeOwned => TrialResult::HomeOwned,
        })
    };
    let exited = |status: ExitStatus| {
        if status.code() == Some(i32::from(crate::ownership::STATE_DIR_OWNED_EXIT_CODE)) {
            restore::invalidate_contended_trial(base, pending)?;
            return Ok(TrialResult::HomeOwned);
        }
        let code = status
            .code()
            .map_or_else(|| "unknown".into(), |code| code.to_string());
        rollback("rolled-back", &format!("candidate-exited:{code}"))
    };
    let mut native_updates = None;
    let (mut command, channel) = if let Some(binary) = node_binary {
        let mut command = configured_service_command(base, binary, log, unit)?;
        command
            .env(
                "T3CODE_RUST_OWNERSHIP",
                std::env::current_exe().map_err(|error| error.to_string())?,
            )
            .env(
                node::OWNER_ATTEMPT,
                node_attempt.as_deref().expect("Node trial attempt"),
            );
        let channel = node::Channel::attach(
            &mut command,
            base,
            &pending.target_version,
            Some(&pending.id),
        )
        .await?;
        if !restore::preflight_node_trial(base, pending)? {
            restore::invalidate_contended_trial(base, pending)?;
            return Ok(TrialResult::HomeOwned);
        }
        (command, TrialChannel::Node(channel))
    } else {
        let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(|error| error.to_string())?;
        let context = Context {
            port: listener
                .local_addr()
                .map_err(|error| error.to_string())?
                .port(),
            token: uuid::Uuid::new_v4().to_string(),
            update_id: pending.id.clone(),
        };
        let env = serde_json::to_string(&context).map_err(|error| error.to_string())?;
        let mut command = match service_command(base, Some(&pending.target_version), log, unit) {
            Ok(command) => command,
            Err(_) => return rollback("failed", "candidate-start-failed"),
        };
        command.env(ENV, env);
        native_updates = service_update::Launcher::attach(&mut command).await;
        (command, TrialChannel::Native(listener, context))
    };
    let mut child = match Tree::new(&mut command) {
        Ok(child) => child,
        Err(_) => return rollback("failed", "candidate-start-failed"),
    };
    drop(command);
    let prepared = async {
        match channel {
            TrialChannel::Native(listener, context) => {
                wait_for_trial_ready(listener, context, &pending.target_version)
                    .await
                    .map(PreparedChannel::Native)
            }
            TrialChannel::Node(mut channel) => {
                let message = channel.receive().await?;
                if message["type"] != "prepared" || message["updateId"] != pending.id {
                    return Err("The Node trial reported an unexpected update".into());
                }
                Ok(PreparedChannel::Node(channel))
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = &mut stop => return Ok(TrialResult::Stopped),
        status = child_exit(&mut child) => {
            let status = status.map_err(|error| error.to_string())?;
            drop(child);
            return exited(status);
        }
        ready = tokio::time::timeout(Duration::from_secs(30 * 60), prepared) => ready,
    };
    let mut control = match result {
        Ok(Ok(control)) => control,
        Ok(Err(_)) => {
            // The control stream can close before the process reports its exit status.
            let status = tokio::select! {
                biased;
                _ = &mut stop => return Ok(TrialResult::Stopped),
                result = tokio::time::timeout(Duration::from_secs(2), child_exit(&mut child)) => result,
            };
            drop(child);
            if let Ok(Ok(status)) = status {
                return exited(status);
            }
            return rollback("rolled-back", "invalid-prepared");
        }
        Err(_) => {
            drop(child);
            return rollback("rolled-back", "prepared-timeout");
        }
    };
    if let Some(attempt) = &node_attempt
        && !restore::node_trial_admitted(base, pending, attempt)?
    {
        drop(child);
        restore::preserve_unadmitted_node_trial(base, pending, true)?;
        return Ok(TrialResult::Retry);
    }
    let state_path = base.join("runtime/service-state.json");
    let lease = tokio::select! {
        biased;
        _ = &mut stop => return Ok(TrialResult::Stopped),
        lease = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let Some(lease) = selection_lock::try_acquire(&state_path)? {
                    break Ok::<_, std::io::Error>(lease);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }) => lease.map_err(|_| "Timed out waiting to commit the staged update".to_owned())?
            .map_err(|error| error.to_string())?,
    };
    if let Some(status) = child.try_wait().map_err(|error| error.to_string())? {
        drop(lease);
        drop(child);
        return exited(status);
    }
    tokio::select! {
        biased;
        _ = &mut stop => return Ok(TrialResult::Stopped),
        () = std::future::ready(()) => {}
    }
    if let Some(attempt) = &node_attempt
        && !restore::node_trial_owner_alive(base, pending, attempt)?
    {
        drop(lease);
        drop(child);
        return rollback("rolled-back", "node-ownership-lost");
    }
    if !restore::commit_trial(base, pending, lease)? {
        return Ok(TrialResult::Retry);
    }
    // Once the selection is durable, a lost reply restarts the committed version.
    let reply = async {
        match &mut control {
            PreparedChannel::Native(control) => control.send("committed", json!({})).await,
            PreparedChannel::Node(channel) => {
                channel
                    .send(json!({"type":"committed", "updateId": pending.id}))
                    .await
            }
        }
    };
    let sent = tokio::select! {
        biased;
        _ = &mut stop => return Ok(TrialResult::Stopped),
        reply = tokio::time::timeout(Duration::from_secs(5), reply) =>
            reply.is_ok_and(|result| result.is_ok()),
    };
    if let Ok(Some(selected)) = read_selection(base)
        && let Err(error) = restore::discard_terminal(base, &selected)
    {
        eprintln!("[service-launcher] Could not discard the trial snapshot: {error}");
    }
    if sent {
        let channel = match control {
            PreparedChannel::Node(channel) => Some(ActiveChannel::Node(channel)),
            PreparedChannel::Native(_) => native_updates.map(ActiveChannel::Native),
        };
        Ok(TrialResult::Active(child, channel))
    } else {
        Ok(TrialResult::Retry)
    }
}

async fn wait_for_trial_ready(
    listener: tokio::net::TcpListener,
    context: crate::service_trial::Context,
    version: &str,
) -> Result<crate::service_trial::Control> {
    let (mut control, _) = Control::accept(&listener, &context, "hello", false).await?;
    control.send("start", json!({})).await?;
    let prepared = control.expect("prepared").await?;
    if prepared["version"] != version
        || !prepared["port"]
            .as_u64()
            .is_some_and(|port| (1..=u64::from(u16::MAX)).contains(&port))
    {
        return Err("The staged trial reported an unexpected version or port".into());
    }
    Ok(control)
}

async fn wait_for_windows_restart(base: &Path, request: &Path, enabled: bool) -> fs::File {
    let (Some(base), Some(unit)) = (base.to_str(), super::unit_path().filter(|_| enabled)) else {
        return std::future::pending().await;
    };
    let pid = std::process::id().to_string();
    loop {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if read(request).is_ok_and(|contents| contents.as_deref() == Some(pid.as_str()))
            && let Ok(lock) = service_operation_lock(&unit)
            && lock.try_lock().is_ok()
        {
            let _ = fs::remove_file(request);
            if Status::load(Some(base))
                .is_ok_and(|status| status.owner.is_some() && status.other().is_none())
            {
                return lock;
            }
        }
    }
}

async fn launcher_shutdown() {
    #[cfg(windows)]
    {
        use std::io::IsTerminal;

        if std::io::stdin().is_terminal() {
            let (closed, console_lost) = tokio::sync::oneshot::channel();
            // Task Scheduler ends the headless console without sending Ctrl+C.
            let watcher = std::thread::Builder::new().spawn(move || {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
                let _ = closed.send(());
            });
            if watcher.is_ok() {
                tokio::select! {
                    _ = console_lost => {}
                    _ = crate::serve::shutdown() => {}
                }
                return;
            }
        }
    }
    crate::serve::shutdown().await;
}

async fn wait_for_free_home(dir: &Path) {
    let mut free = false;
    loop {
        tokio::time::sleep(Duration::from_secs(30)).await;
        let available = !crate::ownership::state_dir_owned(dir);
        // A restarting desktop server gets the same two-probe grace period as Node.
        if available && free {
            return;
        }
        free = available;
    }
}

async fn child_exit(child: &mut crate::provider_run::Tree) -> std::io::Result<ExitStatus> {
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
#[cfg(not(target_os = "linux"))]
pub(super) fn protect(_s: &Status, _o: &Options) -> Result<()> {
    println!("Service protection needs Linux with systemd.");
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn protect(s: &Status, o: &Options) -> Result<()> {
    use std::io::{BufRead, IsTerminal};
    const NAME: &str = "90-t3code-protect.conf";
    let uid = unsafe { libc::geteuid() };
    if uid == 0 {
        println!(
            "Run `t3 service protect` as the user that runs Appz Studio, without sudo. It asks for sudo when it needs root."
        );
        return Ok(());
    }
    let Some(user_dir) = s.unit.as_ref().and_then(|p| p.parent()) else {
        println!("Service protection needs Linux with systemd.");
        return Ok(());
    };
    if call(Path::new("systemctl"), &["--user", "show-environment"]).is_err() {
        println!("Service protection needs Linux with systemd.");
        return Ok(());
    }
    let ask = |message: &str| -> Result<bool> {
        if o.yes {
            return Ok(true);
        }
        if !std::io::stdin().is_terminal() {
            return Ok(false);
        }
        print!("{message} [y/N] ");
        std::io::stdout().flush().map_err(|e| e.to_string())?;
        let mut line = String::new();
        std::io::stdin()
            .lock()
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        Ok(matches!(
            line.trim().to_ascii_lowercase().as_str(),
            "y" | "yes"
        ))
    };
    let root = Path::new("/etc/systemd/system");
    let manager = format!("user@{uid}.service");
    let mut system = vec![
        ("user.slice".to_owned(), "[Slice]\nMemoryLow=2G\n", true),
        (
            format!("user-{uid}.slice"),
            "[Slice]\nMemoryLow=2G\n",
            false,
        ),
        (
            manager.clone(),
            "[Service]\nMemoryLow=2G\nOOMScoreAdjust=-900\n",
            false,
        ),
    ];
    let mut remote = vec![];
    for unit in ["tailscaled.service", "ssh.service", "sshd.service"] {
        let output = Command::new("systemctl")
            .args(["show", "--property=Id,LoadState", unit])
            .output();
        if let Ok(output) = output {
            let text = String::from_utf8_lossy(&output.stdout);
            let id = text.lines().find_map(|l| l.strip_prefix("Id="));
            if text.lines().any(|s| s == "LoadState=loaded") && id == Some(unit) {
                remote.push(unit);
            }
        }
    }
    if o.undo || (!remote.is_empty() && ask("Protect SSH and Tailscale from memory pressure too?")?)
    {
        system.push(("system.slice".to_owned(), "[Slice]\nMemoryLow=512M\n", true));
        for unit in ["tailscaled.service", "ssh.service", "sshd.service"] {
            if o.undo || remote.contains(&unit) {
                system.push((
                    unit.into(),
                    "[Service]\nMemoryLow=256M\nOOMScoreAdjust=-900\n",
                    true,
                ));
            }
        }
    }
    let defaults = user_dir
        .parent()
        .unwrap_or(user_dir)
        .join("user.conf.d")
        .join(NAME);
    let user = [
        (
            user_dir.join("app.slice.d").join(NAME),
            "[Slice]\nMemoryLow=1536M\n",
        ),
        (
            user_dir.join("init.scope.d").join(NAME),
            "[Scope]\nMemoryLow=256M\n",
        ),
        (
            user_dir.join("t3code.service.d").join(NAME),
            "[Service]\nOOMScoreAdjust=-900\n",
        ),
    ];
    let dropin = |unit: &str| root.join(format!("{unit}.d")).join(NAME);
    if o.undo
        && !defaults.exists()
        && !user.iter().any(|(p, _)| p.exists())
        && !system.iter().any(|(u, _, _)| dropin(u).exists())
    {
        println!("Appz Studio service protection is not set up.");
        return Ok(());
    }
    for (unit, _, _) in &system {
        println!("  {}", dropin(unit).display());
    }
    if !ask(if o.undo {
        "Remove these settings?"
    } else {
        "Apply these settings?"
    })? {
        return Ok(());
    }
    let remove = |path: &Path| match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    };
    if o.undo {
        for (p, _) in &user {
            remove(p)?;
        }
        call(Path::new("systemctl"), &["--user", "daemon-reload"])?;
    }
    let had_defaults = defaults.exists();
    if !o.undo {
        write(&defaults, b"[Manager]\nDefaultOOMScoreAdjust=200\n")?;
    }
    // Every privileged path below is derived exclusively from the numeric uid or fixed unit names.
    let mut script = String::from("set -eu\n");
    if o.undo {
        for (unit, _, shared) in &system {
            if !shared {
                script.push_str(&format!("rm -f '{}'\n", dropin(unit).display()));
            }
        }
        script.push_str("set -- /etc/systemd/system/user@*.service.d/90-t3code-protect.conf\nif [ ! -e \"$1\" ]; then\n");
        for (unit, _, shared) in &system {
            if *shared {
                script.push_str(&format!("rm -f '{}'\n", dropin(unit).display()));
            }
        }
        script.push_str("fi\n");
    } else {
        for (unit, contents, _) in &system {
            let file = dropin(unit);
            script.push_str(&format!(
                "mkdir -p '{}'\ncat > '{}' <<'T3CONFIG'\n{contents}T3CONFIG\n",
                file.parent().unwrap().display(),
                file.display()
            ));
        }
    }
    script.push_str("systemctl daemon-reload\n");
    for unit in std::iter::once(manager.as_str()).chain(remote) {
        script.push_str(&format!("pid=$(systemctl show --property=MainPID --value '{unit}')\ncase \"$pid\" in ''|0|*[!0-9]*) ;; *) systemctl show --property=OOMScoreAdjust --value '{unit}' > \"/proc/$pid/oom_score_adj\" || true ;; esac\n"));
    }
    let result = Command::new("sudo")
        .args(["--", "/bin/sh", "-c", &script])
        .status()
        .map_err(|e| e.to_string());
    if !matches!(result,Ok(s) if s.success()) {
        if !o.undo && !had_defaults && !dropin(&manager).exists() {
            remove(&defaults)?;
        }
        return Err("Could not change privileged systemd protection settings.".into());
    }
    if o.undo {
        remove(&defaults)?;
    } else {
        for (p, contents) in &user {
            write(p, contents.as_bytes())?;
        }
    }
    call(Path::new("systemctl"), &["--user", "daemon-reload"])?;
    println!(
        "{}",
        if o.undo {
            "Removed Appz Studio service protection."
        } else {
            "Protected Appz Studio. Memory protection applies now; the server takes its OOM score after `t3 service restart`. Undo with `t3 service protect --undo`."
        }
    );
    Ok(())
}

pub(super) fn with_stopped(base: &Path, operation: impl FnOnce() -> Result<()>) -> Result<()> {
    let base = base.to_str().ok_or("Invalid home path")?;
    let s = Status::load(Some(base))?;
    if s.owner.is_none() || s.other().is_some() {
        return operation();
    }
    let unit = s.unit.as_deref().ok_or("Missing service definition")?;
    let lock = service_operation_lock(unit).map_err(|e| e.to_string())?;
    lock.try_lock()
        .map_err(|_| "Another service operation is in progress.")?;
    let s = Status::load(Some(base))?;
    if s.owner.is_none() || s.other().is_some() {
        return operation();
    }
    let mut restore = running(unit);
    if cfg!(target_os = "linux") {
        restore |= call(
            Path::new("systemctl"),
            &["--user", "is-enabled", "t3code.service"],
        )
        .is_ok();
    }
    #[cfg(windows)]
    {
        let shell = system32("WindowsPowerShell/v1.0/powershell.exe");
        if shell.is_file() {
            let out=Command::new(shell).args(["-NoProfile","-NonInteractive","-Command",
            "$ErrorActionPreference='Stop';$s=New-Object -ComObject Schedule.Service;$s.Connect();$t=$s.GetFolder('\\').GetTask($env:T3_SERVICE_TASK_QUERY);if($t.Enabled -or $t.State -eq 4){exit 0}else{exit 1}"]).env("T3_SERVICE_TASK_QUERY",task_name()).output().map_err(|e|e.to_string())?;
            match out.status.code() {
                Some(0) => restore = true,
                Some(1) => {}
                _ => return Err("Cannot determine task state.".into()),
            }
        }
    }
    let stopped = command("maintenance-stop", unit);
    let result = if restore {
        stopped.and_then(|_| operation())
    } else {
        operation()
    };
    let resumed = if restore {
        command("maintenance-start", unit)
    } else {
        Ok(())
    };
    result.and(resumed)
}
