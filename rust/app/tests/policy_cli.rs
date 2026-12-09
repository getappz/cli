use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::tempdir;
fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .args(args)
        .env("PATH", "")
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("T3CODE_HOME", home)
        .env("T3CODE_DEV_MANAGED_POLICY_PATH", home.join("policy.json"))
        .output()
        .unwrap()
}
#[test]
fn checks_and_shows_policy_with_the_reference_fingerprint_without_node() {
    let dir = tempdir().unwrap();
    let p = dir.path().join("policy.json");
    fs::write(&p,r#"{"limits":{"telemetry":false,"clients":["desktop"],"maxRuntimeMode":"auto-accept-edits"},"organization":" Example Corp ","schemaVersion":1}"#).unwrap();
    for args in [
        vec!["policy", "check", "~/policy.json"],
        vec!["policy", "show"],
    ] {
        let out = run(dir.path(), &args);
        assert!(out.status.success(), "{:?}", out);
        assert!(
            String::from_utf8(out.stdout)
                .unwrap()
                .contains("fingerprint f716b00ffc01")
        );
    }
    fs::write(
        &p,
        r#"{"schemaVersion":1,"organization":"Acme","limits":{"typo":true}}"#,
    )
    .unwrap();
    assert_eq!(
        run(dir.path(), &["policy", "check", "~/policy.json"])
            .status
            .code(),
        Some(77)
    );
    fs::write(&p,r#"{"schemaVersion":1,"organization":"Acme","settings":{"enableAgentBrowserAccess":{"locked":true,"value":"false"}}}"#).unwrap();
    assert_eq!(
        run(dir.path(), &["policy", "check", "~/policy.json"])
            .status
            .code(),
        Some(77)
    );
}
#[test]
fn writes_the_administrator_templates_without_node() {
    let d = tempdir().unwrap();
    let out = run(d.path(), &["policy", "templates", "~/out"]);
    assert!(out.status.success(), "{:?}", out);
    assert_eq!(
        fs::read_to_string(d.path().join("out/windows/t3code.admx")).unwrap(),
        include_str!("../src/policy/t3code.admx")
    );
    let profile = fs::read_to_string(d.path().join("out/macos/t3code.mobileconfig")).unwrap();
    assert!(profile.contains("<key>PayloadUUID</key>"));
    assert!(profile.contains("Example Corp"));
    let settings = run(d.path(), &["policy", "settings"]);
    assert!(settings.status.success());
    assert_eq!(
        String::from_utf8(settings.stdout).unwrap(),
        include_str!("../src/policy/settings.txt")
    );
}
