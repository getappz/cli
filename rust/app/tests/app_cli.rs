use sha2::{Digest, Sha256};
use std::path::Path;
use std::process::Command;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn desktop_activation_runs_with_no_node_and_validates_the_request_id() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().join("home");
    let workspace = fixture.path().join("project");
    let state = base.join("userdata");
    let hash: String = Sha256::digest(state.to_string_lossy().as_bytes())[..12]
        .iter()
        .map(|v| format!("{v:02x}"))
        .collect();
    #[cfg(windows)]
    let listener = tokio::net::windows::named_pipe::ServerOptions::new()
        .first_pipe_instance(true)
        .create(format!(r"\\.\pipe\t3code-app-{hash}"))
        .unwrap();
    #[cfg(unix)]
    let listener = {
        use std::os::unix::fs::PermissionsExt;
        let private = fixture
            .path()
            .join(format!("t3code-{}", unsafe { libc::getuid() }));
        std::fs::create_dir(&private).unwrap();
        std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
        tokio::net::UnixListener::bind(private.join(format!("{hash}.sock"))).unwrap()
    };
    let child = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .args(["app", "--base-dir"])
        .arg(&base)
        .arg(&workspace)
        .env("PATH", "")
        .env("TMPDIR", fixture.path())
        .env_remove("SSH_CONNECTION")
        .env_remove("SSH_TTY")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    #[cfg(windows)]
    let stream = {
        listener.connect().await.unwrap();
        listener
    };
    #[cfg(unix)]
    let stream = listener.accept().await.unwrap().0;
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await.unwrap();
    let req: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(req["version"], 1);
    assert_eq!(req["type"], "open-workspace");
    assert_eq!(Path::new(req["workspaceRoot"].as_str().unwrap()), workspace);
    let response = serde_json::json!({"version":1,"requestId":req["requestId"],"ok":true,"projectId":"p","threadId":"t"});
    stream
        .get_mut()
        .write_all(format!("{response}\n").as_bytes())
        .await
        .unwrap();
    stream.get_mut().flush().await.unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        String::from_utf8(result.stdout).unwrap().trim_end(),
        format!("Opened {} in Appz Studio.", workspace.display())
    );
}
