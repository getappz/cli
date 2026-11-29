use std::process::Command;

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
