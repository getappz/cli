use std::process::Command;

#[test]
fn version_runs_without_node_on_path() {
    for args in [
        &["--version"][..],
        &["-v"],
        &["--version=true"],
        &["serve", "--version"],
        &["serve", "-v"],
        &["--version", "--log-level", "none"],
        &["--log-level", "none", "serve", "--version"],
        &["serve", "--version", "--log-level=error"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(args)
            .env("PATH", "")
            .output()
            .unwrap();

        assert!(output.status.success(), "{args:?}: {:?}", output.stderr);
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim_end(),
            concat!("t3 v", env!("CARGO_PKG_VERSION")),
        );
        assert!(output.stderr.is_empty());
    }
}
