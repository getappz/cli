use super::delivery::deliver;
use std::fs;

#[test]
fn delivered_copy_survives_workspace_removal_and_retries() {
    let state = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    fs::write(workspace.path().join("report.md"), b"test results").unwrap();
    let file = deliver(state.path(), workspace.path(), "run-1", "report.md").unwrap();
    let retry = deliver(state.path(), workspace.path(), "run-1", "report.md").unwrap();
    assert_eq!(file, retry);
    workspace.close().unwrap();
    assert_eq!(file.name, "report.md");
    assert_eq!(
        fs::read(
            state
                .path()
                .join("attachments")
                .join(format!("{}.md", file.id))
        )
        .unwrap(),
        b"test results"
    );
}

#[test]
fn rejects_paths_outside_the_workspace() {
    let state = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir_in(state.path()).unwrap();
    let sibling = state.path().join("private.txt");
    fs::write(&sibling, b"private").unwrap();
    assert!(deliver(state.path(), workspace.path(), "run-1", "../private.txt").is_err());
    assert!(
        deliver(
            state.path(),
            workspace.path(),
            "run-1",
            sibling.to_str().unwrap()
        )
        .is_err()
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(sibling, workspace.path().join("link.txt")).unwrap();
        assert!(deliver(state.path(), workspace.path(), "run-1", "link.txt").is_err());
    }
}
