use std::fs;
use std::path::Path;
use std::process::{Child, Command, Stdio};

fn start(path: &Path) -> Child {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .arg("__environment-id")
        .arg(path)
        .env("PATH", "")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap()
}

#[test]
fn concurrent_initializers_and_restarts_share_one_id_without_node() {
    for existing in [None, Some(" \n"), Some("\u{feff}legacy-id\n")] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("environment-id");
        if let Some(existing) = existing {
            fs::write(&path, existing).unwrap();
        }
        let children: Vec<_> = (0..8).map(|_| start(&path)).collect();
        let outputs: Vec<_> = children
            .into_iter()
            .map(|child| child.wait_with_output().unwrap())
            .collect();
        let restart = start(&path).wait_with_output().unwrap();
        assert!(restart.status.success());
        assert!(
            outputs
                .iter()
                .all(|out| out.status.success() && out.stdout == restart.stdout)
        );
        let stdout = String::from_utf8(restart.stdout).unwrap();
        if existing.is_some_and(|value| value.contains("legacy-id")) {
            assert_eq!(stdout.trim(), "legacy-id");
            assert_eq!(fs::read_to_string(&path).unwrap(), existing.unwrap());
        } else {
            assert_eq!(
                uuid::Uuid::parse_str(stdout.trim())
                    .unwrap()
                    .get_version_num(),
                4
            );
            assert_eq!(fs::read_to_string(&path).unwrap().trim(), stdout.trim());
        }
    }
}
