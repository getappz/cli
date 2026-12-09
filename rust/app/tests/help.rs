use std::process::Command;

#[test]
fn help_runs_without_node_on_path() {
    for (prefix, expected) in [
        (
            &[][..],
            include_bytes!("../../app-cases/help.stdout").as_slice(),
        ),
        (
            &["serve"][..],
            include_bytes!("../../app-cases/serve-help.stdout").as_slice(),
        ),
    ] {
        for flags in [
            &["-h"][..],
            &["--help"],
            &["--help", "--version"],
            &["-h", "--version"],
            &["--version", "--help"],
            &["--version", "-h"],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
                .args(prefix)
                .args(flags)
                .env("PATH", "")
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{prefix:?} {flags:?}: {:?}",
                output.stderr
            );
            assert_eq!(output.stdout, expected, "{prefix:?} {flags:?}");
            assert!(output.stderr.is_empty(), "{prefix:?} {flags:?}");
        }
    }
}
