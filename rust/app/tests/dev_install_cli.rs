use std::process::Command;

fn dev_install(cwd: &std::path::Path, args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .current_dir(cwd)
        .arg("dev-install")
        .args(args)
        .output()
        .unwrap();
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn dev_install_needs_a_checkout() {
    let outside = tempfile::tempdir().unwrap();
    let (ok, stderr) = dev_install(outside.path(), &["--dry-run"]);
    assert!(!ok);
    assert!(
        stderr.contains("Run t3 dev-install inside a Appz Studio checkout"),
        "{stderr}"
    );
}

#[test]
fn dev_install_rejects_unknown_options() {
    let outside = tempfile::tempdir().unwrap();
    let (ok, stderr) = dev_install(outside.path(), &["--bogus"]);
    assert!(!ok);
    assert!(stderr.contains("Unknown option: --bogus"), "{stderr}");
}

#[test]
fn dev_install_help_names_its_options() {
    let outside = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .current_dir(outside.path())
        .args(["dev-install", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8_lossy(&output.stdout);
    for option in ["--debug", "--dry-run"] {
        assert!(help.contains(option), "{help}");
    }
}
