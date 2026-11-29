use std::process::Command;

#[test]
fn named_environments_isolate_reads_writes_and_child_commands() {
    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    std::fs::create_dir(project.path().join(".git")).unwrap();
    let vault = |args: &[&str], success: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_appz"))
            .current_dir(project.path())
            .env("APPZ_VAULT_HOME_OVERRIDE", home.path())
            .env("APPZ_VAULT_KEYRING", "off")
            .env("APPZ_VAULT_PASSPHRASE", "test passphrase")
            .args(["--json", "vault"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(
            out.status.success(),
            success,
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };

    vault(&["set", "TOKEN", "default"], true);
    vault(
        &[
            "set",
            "TOKEN",
            "global-staging",
            "--global",
            "--environment",
            "staging",
        ],
        true,
    );
    vault(
        &["--env", "staging", "set", "TOKEN", "project-staging"],
        true,
    );
    vault(&["set", "TOKEN", "production", "--env", "production"], true);
    assert_eq!(vault(&["get", "TOKEN"], true), "default");
    assert_eq!(
        vault(&["get", "TOKEN", "--env", "production"], true),
        "production"
    );
    assert_eq!(
        vault(&["get", "TOKEN", "--global", "--env", "staging"], true),
        "global-staging"
    );
    assert_eq!(vault(&["ls", "--env", "staging"], true), r#"["TOKEN"]"#);
    let exported: serde_json::Value = serde_json::from_str(&vault(
        &["export", "--env", "staging", "--format", "json"],
        true,
    ))
    .unwrap();
    assert_eq!(exported, serde_json::json!({"TOKEN": "project-staging"}));

    let mut run = vec!["run", "--env", "staging", "--only", "TOKEN", "--"];
    #[cfg(windows)]
    run.extend(["cmd.exe", "/d", "/c", "echo", "%TOKEN%"]);
    #[cfg(not(windows))]
    run.extend(["printenv", "TOKEN"]);
    assert_eq!(vault(&run, true), "project-staging");

    vault(
        &["expire", "TOKEN", "--env", "staging", "--ttl", "1d"],
        true,
    );
    vault(&["check", "--env", "staging"], false);
    vault(&["check", "--env", "production"], true);
    vault(&["rm", "TOKEN", "--env", "staging"], true);
    assert_eq!(
        vault(&["get", "TOKEN", "--env", "staging"], true),
        "global-staging"
    );
    vault(&["rm", "TOKEN", "--global", "--env", "staging"], true);
    assert!(vault(&["get", "TOKEN", "--env", "staging"], false).is_empty());
    assert!(vault(&["export", "--env", "missing"], false).is_empty());
    assert!(
        vault(
            &[
                "run",
                "--env",
                "missing",
                "--",
                env!("CARGO_BIN_EXE_appz"),
                "--version"
            ],
            false
        )
        .is_empty()
    );
    vault(&["set", "TOKEN", "bad", "--env", "../escape"], false);
    assert_eq!(vault(&["get", "TOKEN"], true), "default");
}

#[test]
fn vault_run_keeps_the_unlock_passphrase_out_of_the_child() {
    let home = tempfile::tempdir().unwrap();
    let binary = env!("CARGO_BIN_EXE_appz");
    let run = |args: &[&str]| {
        Command::new(binary)
            .current_dir(home.path())
            .env("APPZ_VAULT_HOME_OVERRIDE", home.path())
            .env("APPZ_VAULT_KEYRING", "off")
            .env("APPZ_VAULT_PASSPHRASE", "test passphrase")
            .args(args)
            .output()
            .unwrap()
    };
    let set = run(&["vault", "set", "--global", "TOKEN", "test value"]);
    assert!(
        set.status.success(),
        "{}",
        String::from_utf8_lossy(&set.stderr)
    );
    let child = run(&[
        "vault", "run", "--global", "--", binary, "vault", "get", "--global", "TOKEN",
    ]);
    assert!(!child.status.success());
    assert!(String::from_utf8_lossy(&child.stderr).contains("vault is locked"));
    assert!(child.stdout.is_empty());
}
