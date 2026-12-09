use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

fn run(base: &Path, cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .args(args)
        .current_dir(cwd)
        .env("T3CODE_HOME", base)
        .env("USERPROFILE", base)
        .env("HOME", base)
        .env("PATH", "")
        .output()
        .unwrap()
}

fn result(output: Output) -> Value {
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn selections_are_persistent_isolated_and_contained() {
    let home = tempfile::tempdir().unwrap();
    let base = home.path();
    let first = base.join("first");
    let second = base.join("second");
    for project in [&first, &second] {
        fs::create_dir(project).unwrap();
        fs::write(project.join("DESIGN.md"), "Prefer the existing button").unwrap();
        assert!(
            run(base, base, &["project", "add", project.to_str().unwrap()])
                .status
                .success()
        );
    }
    fs::write(first.join("tokens.json"), "{}").unwrap();
    let design = |cwd: &Path, args: &[&str]| {
        let mut cmd = vec!["design"];
        cmd.extend_from_slice(args);
        run(base, cwd, &cmd)
    };
    let selected = json!({"selection":{"designFile":"DESIGN.md","tokensFile":"tokens.json"}});
    assert_eq!(
        result(design(
            &first,
            &["select", "DESIGN.md", "--tokens", "tokens.json"]
        )),
        selected
    );
    for file in [
        "../second/DESIGN.md",
        "..\\second\\DESIGN.md",
        "C:\\temp\\design.md",
        "C:relative",
        "/etc/hosts",
        "missing.md",
    ] {
        assert!(
            !design(&first, &["select", file]).status.success(),
            "{file}"
        );
    }
    #[cfg(windows)]
    {
        let junction = first.join("external");
        let created = Command::new("powershell.exe")
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "New-Item -ItemType Junction -Path $env:T3_TEST_LINK -Target $env:T3_TEST_TARGET",
            ])
            .env("T3_TEST_LINK", &junction)
            .env("T3_TEST_TARGET", &second)
            .output()
            .unwrap();
        assert!(created.status.success(), "{created:?}");
        assert!(
            !design(&first, &["select", "external/DESIGN.md"])
                .status
                .success()
        );
        fs::remove_dir(junction).unwrap();
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(second.join("DESIGN.md"), first.join("escape.md")).unwrap();
        assert!(!design(&first, &["select", "escape.md"]).status.success());
    }
    assert_eq!(result(design(&first, &["status"])), selected);
    assert_eq!(
        result(design(&second, &["status"])),
        json!({"selection":null})
    );
    assert!(!design(base, &["status"]).status.success());
    let db = rusqlite::Connection::open(base.join("userdata/statev2.sqlite")).unwrap();
    let id: String = db
        .query_row(
            "SELECT project_id FROM projection_projects WHERE title='first'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        result(design(base, &["status", "--project", &id])),
        selected
    );
    assert_eq!(
        result(design(&first, &["clear"])),
        json!({"selection":null})
    );
}
