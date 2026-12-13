use super::*;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

fn resolved(driver: &str, path: &str) -> Option<Updater> {
    resolve(driver, Path::new(path), Path::new(path), &[])
}

#[test]
fn native_installs_run_their_own_updater() {
    let claude = resolved("claudeAgent", "/home/u/.local/share/claude/versions/2.1.0").unwrap();
    assert_eq!((claude.args.as_slice(), claude.lock_key.as_str()), (["update".to_owned()].as_slice(), "claudeAgent-native"));
    assert_eq!(claude.command(), "/home/u/.local/share/claude/versions/2.1.0 update");

    let codex = resolved("codex", "/home/u/.codex/packages/standalone/releases/0.9/codex").unwrap();
    assert_eq!(codex.lock_key, "codex-native");
    assert!(codex.environment.contains(&("CODEX_HOME".into(), "/home/u/.codex".into())));
}

#[test]
fn global_npm_installs_update_through_npm_at_their_prefix() {
    let npm = resolved("codex", "/usr/local/lib/node_modules/@openai/codex/bin/codex.js").unwrap();
    assert_eq!(npm.executable, "npm");
    assert_eq!(npm.args, ["install", "-g", "--prefix", "/usr/local", "--allow-scripts=@openai/codex", "@openai/codex@latest"]);
    assert_eq!(npm.lock_key, "npm-global:/usr/local");
    // A native-looking launcher that resolves into an npm global belongs to npm.
    let delegated = resolve(
        "claudeAgent",
        Path::new("/home/u/.local/share/claude/claude"),
        Path::new("/opt/node/lib/node_modules/@anthropic-ai/claude-code/cli.js"),
        &[],
    ).unwrap();
    assert_eq!(delegated.lock_key, "npm-global:/opt/node");
    // mise's own Node keeps npm globals; other mise tools are mise's.
    assert!(resolved("codex", "/home/u/.local/share/mise/installs/node/22.1.0/lib/node_modules/@openai/codex/bin/codex.js").is_some());
}

#[test]
fn other_installers_and_unknown_paths_stay_manual() {
    for (driver, path) in [
        ("codex", "/home/u/.local/share/mise/installs/codex/0.9/bin/codex"),
        ("codex", "/home/u/.bun/install/global/node_modules/@openai/codex/bin/codex.js"),
        ("codex", "/home/u/projects/pnpm/node_modules/@openai/codex/bin/codex.js"),
        ("codex", "/home/u/.volta/tools/image/packages/@openai/codex/lib/node_modules/@openai/codex/bin/codex.js"),
        ("codex", "/home/u/.volta/bin/codex"),
        ("codex", "/nix/store/abc-codex/bin/codex"),
        ("claudeAgent", "C:/Users/u/AppData/Local/Microsoft/WinGet/Links/claude.exe"),
        ("claudeAgent", "/usr/bin/claude"),
        ("codex", "/project/node_modules/@openai/codex/bin/codex.js"),
        ("kiro", "/home/u/.local/share/claude/versions/1"),
    ] {
        assert_eq!(resolved(driver, path), None, "{path}");
    }
}

#[test]
fn quoting_matches_the_shell_the_user_would_paste_into() {
    let updater = Updater {
        executable: "/opt/my tools/claude".into(), args: vec!["update".into()], lock_key: "k".into(),
        environment: Vec::new(), npm_prefix: None,
    };
    let expected = if cfg!(windows) { "& '/opt/my tools/claude' update" } else { "'/opt/my tools/claude' update" };
    assert_eq!(updater.command(), expected);
}

#[test]
fn progress_lines_and_failure_messages_follow_node() {
    let (lines, partial) = split_lines("dow", "nloading\r50%\x1b[1Gdone\npart");
    assert_eq!((lines, partial.as_str()), (vec!["downloading".to_owned(), "50%".into(), "done".into()], "part"));
    assert_eq!(progress_line("  \x1b[32mok\x1b[0m   now "), Some("ok now".into()));
    assert_eq!(progress_line("half\x1b["), None);
    assert_eq!(progress_line(&"x".repeat(300)).unwrap().chars().count(), 200);

    let output = Output { code: Some(1), stdout: "fetching\n".into(), stderr: "Error: EACCES\nTry running claude doctor\n".into() };
    assert_eq!(failure_message(&output), "Update command exited with code 1: Error: EACCES");
    let quiet = Output { code: None, stdout: String::new(), stderr: String::new() };
    assert_eq!(failure_message(&quiet), "Update command failed.");
}

/// A fake updater: prints progress, then exits with `code`.
fn fake_updater(dir: &Path, code: i32) -> Updater {
    #[cfg(windows)]
    let script = {
        let path = dir.join("updater.cmd");
        fs::write(&path, format!("@echo off\r\necho Installing 1.2.0\r\necho error: disk full 1>&2\r\nexit /b {code}\r\n")).unwrap();
        path
    };
    #[cfg(unix)]
    let script = {
        let path = dir.join("updater");
        fs::write(&path, format!("#!/bin/sh\necho Installing 1.2.0\necho 'error: disk full' >&2\nexit {code}\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path
    };
    Updater {
        executable: script.display().to_string(), args: vec!["update".into()], lock_key: "fake".into(),
        environment: Vec::new(), npm_prefix: None,
    }
}

#[test]
fn the_updater_runs_to_its_end_and_reports_its_output() {
    let dir = tempfile::tempdir().unwrap();
    let ok = run_updater(&fake_updater(dir.path(), 0), &|_| {}).unwrap();
    assert_eq!(ok.code, Some(0));
    assert!(ok.stdout.contains("Installing 1.2.0"), "{}", ok.stdout);
    let failed = run_updater(&fake_updater(dir.path(), 3), &|_| {}).unwrap();
    assert_eq!(failure_message(&failed), "Update command exited with code 3: error: disk full");
    assert_eq!(command_output(&failed).as_deref().map(|text| text.starts_with("error: disk full")), Some(true));
}

#[test]
fn an_update_waits_for_started_work_and_holds_back_new_work() {
    let instances = ["gate-a".to_owned()];
    let started = enter("gate-a");
    let updated = Arc::new(AtomicBool::new(false));
    let update = {
        let updated = updated.clone();
        let instances = instances.clone();
        thread::spawn(move || drain(&instances, || updated.store(true, Ordering::SeqCst)))
    };
    thread::sleep(Duration::from_millis(100));
    assert!(!updated.load(Ordering::SeqCst), "the update ran while work was starting");
    drop(started);
    update.join().unwrap();
    assert!(updated.load(Ordering::SeqCst));
    // Another instance never waits.
    drop(enter("gate-b"));
}

#[test]
fn the_machine_lock_is_a_lease_another_server_can_see() {
    let key = format!("test-lock-{}", std::process::id());
    let held = machine_lock(&key).unwrap();
    assert!(held.path.is_dir());
    let path = held.path.clone();
    drop(held);
    assert!(!path.exists());
}

#[test]
fn claude_native_installs_ask_their_release_channel() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let served = thread::spawn(move || {
        use std::io::Write;
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0; 2048];
        let read = stream.read(&mut request).unwrap();
        let line = String::from_utf8_lossy(&request[..read]).lines().next().unwrap().to_owned();
        write!(stream, "HTTP/1.1 200 OK\r\ncontent-length: 6\r\nconnection: close\r\n\r\n2.3.4\n").unwrap();
        line
    });
    *TEST_RELEASES.lock().unwrap() = Some(base);
    let config = tempfile::tempdir().unwrap();
    fs::write(config.path().join("settings.json"), r#"{"autoUpdatesChannel":"stable"}"#).unwrap();
    let environment = [("CLAUDE_CONFIG_DIR".to_owned(), config.path().display().to_string())];
    let updater = resolved("claudeAgent", "/home/u/.local/share/claude/versions/2.1.0").unwrap();
    let state = tempfile::tempdir().unwrap();
    let found = latest(state.path(), "claudeAgent", Some(&updater), &environment, true);
    *TEST_RELEASES.lock().unwrap() = None;
    assert_eq!(found.as_deref(), Some("2.3.4"));
    assert_eq!(served.join().unwrap(), "GET /stable HTTP/1.1");
}

#[test]
fn bun_and_pnpm_globals_update_through_their_package_manager() {
    let bun = resolved("codex", "/home/u/.bun/bin/codex").unwrap();
    assert_eq!((bun.executable.as_str(), bun.lock_key.as_str()), ("bun", "bun-global"));
    assert_eq!(bun.args, ["i", "-g", "@openai/codex@latest"]);
    let pnpm = resolved("codex", "/home/u/.local/share/pnpm/codex").unwrap();
    assert_eq!((pnpm.executable.as_str(), pnpm.lock_key.as_str()), ("pnpm", "pnpm-global"));
    assert_eq!(pnpm.args.last().unwrap(), "@openai/codex@latest");
    // pnpm names the advertised release; bun and prereleases keep `@latest`.
    assert_eq!(pinned(&pnpm, Some("1.2.3")).args.last().unwrap(), "@openai/codex@1.2.3");
    assert_eq!(pinned(&pnpm, Some("1.2.3-beta.1")).args.last().unwrap(), "@openai/codex@latest");
    assert_eq!(pinned(&bun, Some("1.2.3")).args, bun.args);
}

#[test]
fn bun_outdated_reads_the_latest_column() {
    let table = "| Package | Current | Update | Latest |\n|---|---|---|---|\n| @openai/codex | 0.1.0 | 0.1.0 | 0.2.0 * |\n";
    assert_eq!(bun_outdated_latest(table, "@openai/codex").as_deref(), Some("0.2.0"));
    assert_eq!(bun_outdated_latest(table, "other"), None);
}

#[test]
fn an_updatable_install_offers_the_action() {
    let mut advisory = version::advisory(Some("1.0.0"), Some(&version::Latest {
        version: Some("1.1.0".into()), checked_at: "now".into(), install_path: None,
    }), "now");
    let updater = resolved("codex", "/usr/local/lib/node_modules/@openai/codex/bin/codex.js");
    apply_to_advisory(&mut advisory, updater.as_ref());
    assert_eq!(advisory["canUpdate"], true);
    assert_eq!(advisory["canInstallVersion"], true);
    assert_eq!(advisory["message"], "Install the update now or review provider settings.");
    assert_eq!(advisory["updateCommand"], "npm install -g --prefix /usr/local --allow-scripts=@openai/codex @openai/codex@latest");
    // Native updaters cannot name a release.
    let mut native = advisory.clone();
    apply_to_advisory(&mut native, resolved("claudeAgent", "/home/u/.local/share/claude/versions/2.1.0").as_ref());
    assert_eq!(native["canInstallVersion"], false);
}

#[test]
fn package_manager_installs_can_name_a_release() {
    let npm = resolved("codex", "/usr/local/lib/node_modules/@openai/codex/bin/codex.js").unwrap();
    assert_eq!(targeted(&npm, "1.2.3").unwrap().args.last().unwrap(), "@openai/codex@1.2.3");
    assert_eq!(targeted(&npm, "1.2.3-beta.1"), None);
    let yarn = resolved("codex", "/home/u/.config/yarn/global/node_modules/@openai/codex/bin/codex.js").unwrap();
    assert_eq!((yarn.executable.as_str(), yarn.lock_key.as_str()), ("yarn", "yarn-global"));
    assert_eq!(targeted(&yarn, "1.2.3").unwrap().args, ["global", "add", "@openai/codex@1.2.3"]);
    assert_eq!(targeted(&resolved("claudeAgent", "/home/u/.local/share/claude/versions/2.1.0").unwrap(), "1.2.3"), None);
}

#[test]
fn volta_installs_update_through_volta_once_its_image_proves_them() {
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let shim = bin.join("codex");
    fs::write(&shim, "#!/bin/bash\nvolta run \"$(basename $0)\" \"$@\"\n").unwrap();
    // Without the package image the shim proves nothing.
    assert_eq!(resolve("codex", &shim, &shim, &[]), None);
    fs::create_dir_all(home.path().join("tools/image/packages/@openai/codex")).unwrap();
    let volta = resolve("codex", &shim, &shim, &[]).unwrap();
    assert_eq!((volta.executable.as_str(), volta.lock_key.as_str()), ("volta", "volta"));
    assert_eq!(volta.args, ["install", "@openai/codex@latest"]);
    // POSIX shims link to `volta-shim`.
    let linked = resolve("codex", &shim, &home.path().join("bin/volta-shim"), &[]).unwrap();
    assert_eq!(linked.lock_key, "volta");
    fs::write(&shim, "#!/bin/sh\nexec codex\n").unwrap();
    assert_eq!(resolve("codex", &shim, &shim, &[]), None);
}

/// A fake package manager that answers once `delay` has passed.
fn fake_probe(dir: &Path, delay_seconds: u32) -> PathBuf {
    #[cfg(windows)]
    let path = {
        let path = dir.join("slow.cmd");
        fs::write(&path, format!("@echo off\r\nping -n {} 127.0.0.1 >nul\r\necho 9.9.9\r\n", delay_seconds + 1)).unwrap();
        path
    };
    #[cfg(unix)]
    let path = {
        let path = dir.join("slow");
        fs::write(&path, format!("#!/bin/sh\nsleep {delay_seconds}\necho 9.9.9\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        fs::set_permissions(&path, permissions).unwrap();
        path
    };
    path
}

/// A fake installer `name` in `dir`: `windows` is a batch body, `unix` a shell body.
fn fake_tool(dir: &Path, name: &str, windows: &str, unix: &str) {
    #[cfg(windows)]
    fs::write(dir.join(format!("{name}.cmd")), format!("@echo off\r\n{}\r\n", windows.replace('\n', "\r\n"))).unwrap();
    #[cfg(unix)]
    {
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{unix}\n")).unwrap();
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        fs::set_permissions(&path, permissions).unwrap();
    }
    let _ = (windows, unix);
}

fn slashed(path: &Path) -> String {
    super::super::dunce_path(path).replace('\\', "/")
}

#[test]
fn mise_latest_installs_upgrade_through_mise() {
    let root = tempfile::tempdir().unwrap();
    let root = PathBuf::from(super::super::dunce_path(&fs::canonicalize(root.path()).unwrap()));
    let bin = root.join("bin");
    let tool_dir = root.join("mise/installs/claude");
    for dir in [&bin, &tool_dir.join("2.0.0/bin"), &tool_dir.join("latest/bin")] {
        fs::create_dir_all(dir).unwrap();
    }
    let real = tool_dir.join("2.0.0/bin/claude");
    let linked = tool_dir.join("latest/bin/claude");
    fs::write(&real, "").unwrap();
    fs::write(&linked, "").unwrap();
    let install = slashed(&tool_dir.join("2.0.0"));
    let listing = format!(r#"[{{"install_path":"{install}","active":true,"requested_version":"latest"}}]"#);
    let configured = format!(r#"{{"npm:@anthropic-ai/claude-code":[{{"install_path":"{install}"}}]}}"#);
    let which = slashed(&real);
    fake_tool(
        &bin,
        "mise",
        &format!("if \"%1\"==\"which\" echo {which}& exit /b 0\nif \"%1\"==\"latest\" echo 2.5.0& exit /b 0\nif \"%4\"==\"claude\" (echo {listing}) else (echo {configured})"),
        &format!("case \"$1 $4\" in\n'which '*) echo '{which}';;\n'latest '*) echo 2.5.0;;\n'ls claude') echo '{listing}';;\n*) echo '{configured}';;\nesac"),
    );
    let environment = [("PATH".to_owned(), bin.display().to_string())];
    let mise = resolve("claudeAgent", &linked, &real, &environment).unwrap();
    assert_eq!((mise.lock_key.as_str(), mise.args.as_slice()), ("mise", ["upgrade".to_owned(), "npm:@anthropic-ai/claude-code".into()].as_slice()));
    assert_eq!(mise.command(), "mise upgrade npm:@anthropic-ai/claude-code");
    assert_eq!(targeted(&mise, "1.2.3"), None);
    let state = tempfile::tempdir().unwrap();
    assert_eq!(latest(state.path(), "claudeAgent", Some(&mise), &environment, true).as_deref(), Some("2.5.0"));
    // A fixed version's path keeps running the binary an upgrade prunes.
    assert_eq!(resolve("claudeAgent", &real, &real, &environment), None);
    // Without mise to ask, a mise install stays manual.
    assert_eq!(resolve("claudeAgent", &linked, &real, &[("PATH".into(), root.join("none").display().to_string())]), None);
}

#[test]
fn homebrew_kegs_upgrade_through_the_brew_that_owns_them() {
    let root = tempfile::tempdir().unwrap();
    let root = PathBuf::from(super::super::dunce_path(&fs::canonicalize(root.path()).unwrap()));
    let (keg, tools) = (root.join("Cellar/codex/1.0.0/bin"), root.join("tools"));
    fs::create_dir_all(&keg).unwrap();
    fs::create_dir_all(&tools).unwrap();
    let real = keg.join("codex");
    fs::write(&real, "").unwrap();
    let prefix = slashed(&root);
    let info = r#"{"formulae":[{"versions":{"stable":"1.4.0"}}]}"#;
    fake_tool(
        &tools,
        "brew",
        &format!("if \"%1\"==\"--prefix\" echo {prefix}& exit /b 0\necho {info}"),
        &format!("case \"$1\" in\n--prefix) echo '{prefix}';;\n*) echo '{info}';;\nesac"),
    );
    let environment = [("PATH".to_owned(), tools.display().to_string())];
    let brew = resolve("codex", &real, &real, &environment).unwrap();
    assert_eq!((brew.lock_key.as_str(), brew.args.as_slice()), ("homebrew", ["upgrade".to_owned(), "codex".into()].as_slice()));
    assert_eq!(brew.command(), "brew upgrade codex");
    assert_eq!(targeted(&brew, "1.2.3"), None);
    let state = tempfile::tempdir().unwrap();
    assert_eq!(latest(state.path(), "codex", Some(&brew), &environment, true).as_deref(), Some("1.4.0"));
    // A brew that owns another prefix proves nothing.
    let other = root.join("Other/Cellar/codex/1.0.0/bin/codex");
    assert_eq!(resolve("codex", &other, &other, &environment), None);
    assert_eq!(homebrew_latest(r#"{"casks":[{"version":"2.0.1,abc"}]}"#, true).as_deref(), Some("2.0.1"));
    assert_eq!(homebrew_latest(r#"{"casks":[{"version":"latest"}]}"#, true), None);
}

#[test]
fn vite_plus_globals_install_through_vp() {
    let vp = resolved("codex", "/home/u/.vite-plus/bin/codex").unwrap();
    assert_eq!((vp.lock_key.as_str(), vp.args.as_slice()), ("vite-plus-global", ["i".to_owned(), "-g".into(), "@openai/codex".into()].as_slice()));
    assert_eq!(vp.command(), "vp i -g @openai/codex");
    assert_eq!(targeted(&vp, "1.2.3").unwrap().args, ["i", "-g", "@openai/codex@1.2.3"]);
    assert_eq!(npm_pack_version("openai-codex-0.5.0.tgz\n", "@openai/codex").as_deref(), Some("0.5.0"));
    assert_eq!(npm_pack_version("other-0.5.0.tgz", "@openai/codex"), None);

    // Under `vp env off` the shim runs the next codex on PATH, which owns the install.
    let root = tempfile::tempdir().unwrap();
    let (data, system) = (root.path().join(".vite-plus"), root.path().join(".bun/bin"));
    for dir in [&data.join("bin"), &system] {
        fs::create_dir_all(dir).unwrap();
        fake_tool(dir, "codex", "exit /b 0", "exit 0");
    }
    let shim = data.join("bin").join(if cfg!(windows) { "codex.cmd" } else { "codex" });
    let path = env::join_paths([data.join("bin"), system]).unwrap().to_string_lossy().into_owned();
    let environment = [("PATH".to_owned(), path), ("VP_HOME".to_owned(), data.display().to_string())];
    assert_eq!(resolve("codex", &shim, &shim, &environment).unwrap().lock_key, "vite-plus-global");
    fs::write(data.join("config.json"), r#"{"shimMode":"system_first"}"#).unwrap();
    assert_eq!(resolve("codex", &shim, &shim, &environment).unwrap().lock_key, "bun-global");
}

#[test]
fn chocolatey_installs_advise_choco_upgrade_without_running_it() {
    assert_eq!(chocolatey_latest("Claude-Code|2.1.5\r\n").as_deref(), Some("2.1.5"));
    assert_eq!(chocolatey_latest("claude-code-beta|3.0.0\n"), None);
    let choco = resolved("claudeAgent", "C:/ProgramData/chocolatey/bin/claude.exe");
    if !cfg!(windows) {
        assert_eq!(choco, None);
        return;
    }
    let choco = choco.unwrap();
    assert!(!choco.runs());
    let mut advisory = version::advisory(Some("1.0.0"), Some(&version::Latest {
        version: Some("1.1.0".into()), checked_at: "now".into(), install_path: None,
    }), "now");
    let manual_message = advisory["message"].clone();
    apply_to_advisory(&mut advisory, Some(&choco));
    assert_eq!((&advisory["canUpdate"], &advisory["canInstallVersion"]), (&json!(false), &json!(false)));
    assert_eq!(advisory["updateCommand"], "choco upgrade claude-code");
    assert_eq!(advisory["message"], manual_message);
    // `ChocolateyInstall` moves the shim.
    let moved = resolve("claudeAgent", Path::new("D:/choco/bin/claude.exe"), Path::new("D:/choco/bin/claude.exe"), &[("ChocolateyInstall".into(), "D:\\choco\\".into())]);
    assert_eq!(moved.map(|updater| updater.lock_key), Some(MANUAL.to_owned()));
}

#[cfg(unix)]
#[test]
fn macports_installs_advise_port_upgrade_when_port_owns_them() {
    // (launcher outside the prefix's bin, npm-shaped target, `port provides` script, expected command)
    let fixtures = [
        (true, false, "for file in \"$@\"; do [ \"$file\" = provides ] || echo \"$file is provided by: claude-code\"; done", Some(Some("sudo port upgrade claude-code"))),
        (false, true, "exit 1", Some(None)),
        (false, true, "for file in \"$@\"; do [ \"$file\" = provides ] || echo \"$file is not provided by a MacPorts port.\"; done", None),
    ];
    for (alias, npm, script, expected) in fixtures {
        let root = tempfile::tempdir().unwrap();
        let prefix = fs::canonicalize(root.path()).unwrap();
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fake_tool(&prefix.join("bin"), "port", "", script);
        let real = if npm { prefix.join("lib/node_modules/@anthropic-ai/claude-code/cli.js") } else { prefix.join("share/claude-code/claude") };
        let resolved = if alias { prefix.join(".local/bin/claude") } else { prefix.join("bin/claude") };
        for file in [&real, &resolved] {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, "").unwrap();
        }
        let updater = resolve("claudeAgent", &resolved, &real, &[("PATH".into(), String::new())]);
        match expected {
            Some(command) => {
                assert!(updater.as_ref().is_none_or(|updater| !updater.runs()), "{script}");
                assert_eq!(updater.map(|updater| updater.command()).as_deref(), command, "{script}");
            }
            None => assert_eq!(updater.unwrap().lock_key, format!("npm-global:{}", normalize(&prefix.display().to_string()))),
        }
    }
}

#[test]
fn a_hung_probe_is_no_answer() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(probe_with(&fake_probe(dir.path(), 0), &[], &["--version"], &[0], &[], PROBE_TIMEOUT).as_deref().map(str::trim), Some("9.9.9"));
    let started = std::time::Instant::now();
    assert_eq!(probe_with(&fake_probe(dir.path(), 30), &[], &["--version"], &[0], &[], Duration::from_millis(300)), None);
    assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
}
