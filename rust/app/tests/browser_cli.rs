use std::process::Command;

#[cfg(not(target_os = "linux"))]
#[test]
fn setup_on_a_host_that_needs_no_setup() {
    let result = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .args(["browser", "setup"])
        .env("PATH", "")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert_eq!(
        result.stdout,
        b"Nothing to set up: T3's browser runs as is on this system.\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn reports_missing_fonts_to_an_unprivileged_user() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .args(["browser", "setup", "--base-dir"])
        .arg(home.path())
        .env("PATH", "")
        .env_remove("SUDO_USER")
        .output()
        .unwrap();
    assert!(result.status.success());
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("This needs root.")
    );
}
