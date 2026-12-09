use serde_json::{Value, json};
use std::{fs, process::Command};

#[test]
fn imports_then_selects_an_export_in_a_registered_project() {
    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("app");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        workspace.join("export.json"),
        include_str!(
            "../../vendor/designflare/tests/fixtures/legacy/extraction-synthetic.sample.json"
        ),
    )
    .unwrap();
    let command = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
            .args(args)
            .current_dir(&workspace)
            .env("T3CODE_HOME", home.path())
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        output.stdout
    };
    command(&["project", "add", workspace.to_str().unwrap()]);
    let imported: Value =
        serde_json::from_slice(&command(&["design", "import", "export.json"])).unwrap();
    assert_eq!(
        imported,
        json!({"designFile":"DESIGN.md","tokensFile":"design.tokens.json"})
    );
    let status: Value = serde_json::from_slice(&command(&["design", "status"])).unwrap();
    assert_eq!(status, json!({"selection":null}));
    let selection: Value = serde_json::from_slice(&command(&[
        "design",
        "select",
        "DESIGN.md",
        "--tokens",
        "design.tokens.json",
    ]))
    .unwrap();
    assert_eq!(selection["selection"], imported);
}
