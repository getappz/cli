use std::{ffi::OsString, process::ExitCode};

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let [command, action, flags @ ..] = args else {
        return None;
    };
    if command != "browser" || action != "setup" {
        return None;
    }
    let base = match flags {
        [] => None,
        [key, value] if key == "--base-dir" => value.to_str(),
        [option] if option.to_str()?.starts_with("--base-dir=") => {
            option.to_str()?.strip_prefix("--base-dir=")
        }
        _ => {
            eprintln!("Invalid arguments for browser setup");
            return Some(ExitCode::FAILURE);
        }
    };
    #[cfg(not(target_os = "linux"))]
    {
        let _ = base;
        println!("Nothing to set up: T3's browser runs as is on this system.");
        Some(ExitCode::SUCCESS)
    }
    #[cfg(target_os = "linux")]
    {
        Some(match linux::setup(base) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        })
    }
}
#[cfg(target_os = "linux")]
mod linux {
    use std::{
        env,
        ffi::OsStr,
        fs,
        io::{Read, Write},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    const PROFILE: &str = "/etc/apparmor.d/t3-chrome-headless-shell";
    const PROFILE_TEXT: &str = "# Written by `t3 browser setup`: lets Appz Studio's headless browser use Chrome's sandbox.\nabi <abi/4.0>,\ninclude <tunables/global>\n\nprofile t3-chrome-headless-shell /**/tools/chrome-headless-shell/*/*/chrome-headless-shell flags=(unconfined) {\n  userns,\n\n  include if exists <local/t3-chrome-headless-shell>\n}\n";
    const READY: &str = "This host is ready for T3's browser.";
    const ROOT: &str = "T3 server is running as root; Chrome's sandbox cannot start. Run T3 as a nonroot user. Otherwise set `T3CODE_SERVER_BROWSER_SANDBOX=0` in the T3 server's environment and restart the server; this disables Chrome's sandbox. Manual: `T3CODE_SERVER_BROWSER_SANDBOX=0 t3 serve`. Systemd: add `Environment=T3CODE_SERVER_BROWSER_SANDBOX=0` under `[Service]`, reload systemd, then restart the service. `t3 browser setup` cannot fix root sandboxing.";
    const PACKAGES: &[&[&str]] = &[
        &["libnss3"],
        &["libglib2.0-0t64", "libglib2.0-0"],
        &["libatk1.0-0t64", "libatk1.0-0"],
        &["libatk-bridge2.0-0t64", "libatk-bridge2.0-0"],
        &["libatspi2.0-0t64", "libatspi2.0-0"],
        &["libdbus-1-3"],
        &["libx11-6"],
        &["libxcb1"],
        &["libxcomposite1"],
        &["libxdamage1"],
        &["libxext6"],
        &["libxfixes3"],
        &["libxrandr2"],
        &["libxkbcommon0"],
        &["libgbm1"],
        &["libasound2t64", "libasound2"],
        &["libexpat1"],
    ];
    fn sys(program: &str) -> Command {
        let path = if unsafe { libc::geteuid() } == 0 {
            ["/usr/sbin", "/usr/bin", "/sbin", "/bin"]
                .iter()
                .map(|d| Path::new(d).join(program))
                .find(|p| p.is_file())
                .unwrap_or_else(|| Path::new("/usr/bin").join(program))
        } else {
            program.into()
        };
        Command::new(path)
    }
    fn capture(cmd: &mut Command) -> String {
        let Ok(mut child) = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return String::new();
        };
        fn read(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<Vec<u8>> {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = r.by_ref().take(1024 * 1024).read_to_end(&mut buf);
                buf
            })
        }
        let out = read(child.stdout.take().unwrap());
        let err = read(child.stderr.take().unwrap());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if matches!(child.try_wait(), Ok(Some(_))) {
                break;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return String::new();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let mut bytes = out.join().unwrap_or_default();
        bytes.extend(err.join().unwrap_or_default());
        String::from_utf8_lossy(&bytes).into_owned()
    }
    fn run(step: &str, program: &str, args: &[&str]) -> Result<(), String> {
        let status = sys(program)
            .args(args)
            .status()
            .map_err(|e| format!("Could not {step}: {e}"))?;
        if status.success() {
            Ok(())
        } else {
            Err(format!(
                "Could not {step}: {program} exited with {}",
                status.code().unwrap_or(1)
            ))
        }
    }
    fn find_browser(base: &Path) -> Option<PathBuf> {
        for platform in fs::read_dir(base.join("tools/chrome-headless-shell"))
            .ok()?
            .flatten()
        {
            if let Ok(versions) = fs::read_dir(platform.path()) {
                for version in versions.flatten() {
                    let file = version.path().join("chrome-headless-shell");
                    if file.is_file() {
                        return Some(file);
                    }
                }
            }
        }
        None
    }
    fn probe(program: &OsStr, args: &[&OsStr], user: Option<&str>) -> String {
        let mut cmd = if let Some(user) = user {
            let mut cmd = sys("runuser");
            cmd.args(["-u", user, "--"]).arg(program);
            cmd
        } else {
            Command::new(program)
        };
        capture(cmd.args(args))
    }
    pub fn setup(explicit: Option<&str>) -> Result<(), String> {
        let root = unsafe { libc::geteuid() } == 0;
        let sudo_user = env::var("SUDO_USER")
            .ok()
            .filter(|v| !v.is_empty() && v != "root");
        let chosen = explicit
            .map(str::to_owned)
            .or_else(|| env::var("T3CODE_HOME").ok());
        let base = if let Some(base) = &chosen {
            crate::policy_cli::expand(base)
        } else {
            let name = sudo_user.as_deref().and_then(|u| {
                capture(sys("getent").args(["passwd", u]))
                    .split(':')
                    .nth(5)
                    .map(PathBuf::from)
            });
            name.unwrap_or_else(crate::policy_cli::home).join(".appz")
        };
        let base = std::path::absolute(base).map_err(|e| e.to_string())?;
        let quoted = |s: &str| format!("'{}'", s.replace('\'', "'\"'\"'"));
        let mut command = "sudo t3 browser setup".to_owned();
        if chosen.is_some() {
            command.push_str(&format!(" --base-dir {}", quoted(&base.to_string_lossy())))
        }
        let restricted =
            fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
                .is_ok_and(|s| s.trim() == "1");
        let needs_profile = restricted && (root || !Path::new(PROFILE).exists());
        let warn = root
            && sudo_user.is_none()
            && env::var("T3CODE_SERVER_BROWSER_SANDBOX").as_deref() != Ok("0");
        let browser = find_browser(&base);
        let mut missing = Vec::new();
        if let Some(browser) = &browser {
            let demote = if root {
                Some(sudo_user.as_deref().unwrap_or("nobody"))
            } else {
                None
            };
            let version = probe(browser.as_os_str(), &[OsStr::new("--version")], demote);
            if let Some(error) = version
                .split("error while loading shared libraries: ")
                .nth(1)
                .and_then(|s| s.split(':').next())
            {
                let libs = probe(OsStr::new("/usr/bin/ldd"), &[browser.as_os_str()], demote);
                missing = libs
                    .lines()
                    .filter_map(|s| s.trim().strip_suffix(" => not found").map(str::to_owned))
                    .collect();
                if missing.is_empty() {
                    missing.push(error.into())
                }
            }
        }
        let font = || {
            !capture(sys("fc-match").args(["--format=%{file}", "sans-serif"]))
                .trim()
                .is_empty()
        };
        let needs_fonts = !font();
        if !needs_profile && missing.is_empty() && !needs_fonts {
            let msg = if warn {
                ROOT
            } else if browser.is_some() {
                READY
            } else {
                "Chrome's sandbox is allowed here. T3's browser installs on first use; if it then reports missing libraries, run this again."
            };
            println!("{msg}");
            if restricted && !root {
                println!(
                    "If the browser still reports a blocked sandbox, the AppArmor profile at {PROFILE} is not loaded. To load it, run:\n\n  {command}\n"
                );
            }
            return Ok(());
        }
        if !root {
            if needs_profile {
                println!(
                    "This host blocks the sandbox T3's browser runs in. Setup installs an AppArmor profile at {PROFILE} that allows it."
                )
            }
            if !missing.is_empty() {
                println!(
                    "T3's browser is missing {}; setup installs them.",
                    missing.join(", ")
                )
            }
            if needs_fonts {
                println!("T3's browser needs fontconfig and system fonts; setup installs them.")
            }
            println!("\nThis needs root. Run:\n\n  {command}\n");
            return Ok(());
        }
        if needs_profile {
            let wrote = match fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(PROFILE)
            {
                Ok(mut f) => {
                    f.write_all(PROFILE_TEXT.as_bytes())
                        .map_err(|e| e.to_string())?;
                    true
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(e) => return Err(format!("Could not write {PROFILE}: {e}")),
            };
            run(
                "load the AppArmor profile",
                "apparmor_parser",
                &["-r", PROFILE],
            )?;
            println!(
                "{} the AppArmor profile at {PROFILE} that allows Chrome's sandbox for T3's browser.",
                if wrote {
                    "Wrote and loaded"
                } else {
                    "Reloaded"
                }
            );
        }
        if (!missing.is_empty() || needs_fonts) && !Path::new("/usr/bin/apt-get").exists() {
            if !missing.is_empty() {
                println!(
                    "T3's browser is missing {}. Install them with your package manager, then run this again.",
                    missing.join(", ")
                )
            }
            if needs_fonts {
                println!(
                    "T3's browser needs fontconfig and system fonts. Install them with your package manager, then run this again."
                )
            }
            return Ok(());
        }
        if !missing.is_empty() || needs_fonts {
            run("refresh the package lists", "apt-get", &["update"])?
        }
        if !missing.is_empty() {
            let mut args = vec!["install", "-y", "--no-install-recommends"];
            for names in PACKAGES {
                args.push(
                    names
                        .iter()
                        .copied()
                        .find(|name| {
                            capture(sys("apt-cache").args(["policy", name]).env("LC_ALL", "C"))
                                .lines()
                                .any(|l| {
                                    l.trim().strip_prefix("Candidate:").is_some_and(|x| {
                                        !x.trim().is_empty() && x.trim() != "(none)"
                                    })
                                })
                        })
                        .unwrap_or(names[0]),
                );
            }
            run("install the browser's libraries", "apt-get", &args)?;
            println!("Installed the browser's libraries.");
        }
        if needs_fonts {
            run(
                "install the browser's fonts",
                "apt-get",
                &[
                    "install",
                    "-y",
                    "--no-install-recommends",
                    "fontconfig",
                    "fonts-liberation",
                ],
            )?;
            if !font() {
                println!(
                    "Font packages are installed, but Fontconfig still finds no system font. Check its configuration and run setup again."
                );
                return Ok(());
            }
            println!(
                "Installed the browser's fonts. Restart the T3 server if browser tabs were already open."
            );
        }
        println!("{}", if warn { ROOT } else { READY });
        Ok(())
    }
}
