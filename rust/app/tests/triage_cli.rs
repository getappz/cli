use std::{fs, process::Command};
#[test]
fn creates_a_manual_triage_session_when_no_agent_is_installed() {
    let home = tempfile::tempdir().unwrap();
    let result = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .arg("triage")
        .env("PATH", "")
        .env("T3CODE_HOME", home.path())
        .output()
        .unwrap();
    assert!(result.status.success(), "{:?}", result.stderr);
    let session = fs::read_dir(home.path().join("userdata").join("triage"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let context = session.join("context.md");
    let details = fs::read_to_string(&context).unwrap();
    assert!(details.contains("Runtime: standalone Rust CLI"));
    assert!(
        details.contains(
            &home
                .path()
                .join("userdata")
                .join("statev2.sqlite")
                .display()
                .to_string()
        )
    );
    assert!(details.contains("not running (no server-runtime.json"));
    let prompt = fs::read_to_string(session.join("triage-playbook.md")).unwrap();
    assert!(prompt.contains(&context.display().to_string()));
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("No supported agent CLI")
    );
}
