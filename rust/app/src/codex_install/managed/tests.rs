use super::*;
use std::{io::BufRead, net::TcpListener};

#[test]
fn active_runtime_lease_blocks_pruning_and_removal() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("userdata");
    let root = root(&dir);
    fs::create_dir_all(&dir).unwrap();
    for version in ["0.166.0", "0.167.0", "0.168.0"] {
        fs::create_dir_all(root.join(version)).unwrap();
    }
    fs::write(root.join("active.json"), r#"{"version":"0.168.0"}"#).unwrap();
    let configured = root.join("0.166.0").join("codex");
    fs::write(
        dir.join("settings.json"),
        json!({"providerInstances":{"custom":{"driver":"codex","config":{"binaryPath":configured}}}}).to_string(),
    ).unwrap();
    let manager = Manager::default();
    let runtime = lease(&dir).unwrap();
    assert_eq!(manager.state(&dir)["canRemove"], true);
    prune(&dir);
    assert!(root.join("0.167.0").exists());
    assert_eq!(manager.remove(&dir, || true), Err(RUNTIME_IN_USE));
    drop(runtime);
    prune(&dir);
    assert!(!root.join("0.167.0").exists());
    assert!(root.join("0.166.0").exists());
    assert!(root.join("0.168.0").exists());
    assert!(
        manager
            .remove(&dir, || true)
            .unwrap_err()
            .contains("custom path")
    );
    fs::remove_file(dir.join("settings.json")).unwrap();
    assert!(manager.remove(&dir, || false).is_err());
    assert!(root.exists());
    assert_eq!(manager.remove(&dir, || true).unwrap()["canRemove"], false);
    assert!(!root.exists());
}

#[test]
fn pooled_executable_lease_blocks_removal() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("userdata");
    let root = root(&dir);
    let executable = root.join("0.168.0").join("codex");
    fs::create_dir_all(root.join("0.168.0")).unwrap();
    fs::create_dir_all(&dir).unwrap();
    assert!(executable_lease(&executable).unwrap().is_none());
    drop(lease(&dir).unwrap());
    let pooled = executable_lease(&executable).unwrap();
    assert!(pooled.is_some());
    assert!(
        executable_lease(&home.path().join("bin").join("codex"))
            .unwrap()
            .is_none()
    );
    let manager = Manager::default();
    assert_eq!(manager.remove(&dir, || true), Err(RUNTIME_IN_USE));
    drop(pooled);
    // A subprocess spawned by a parallel test holds a copy of the lease until it execs.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let removed = loop {
        match manager.remove(&dir, || true) {
            Err(RUNTIME_IN_USE) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20))
            }
            result => break result,
        }
    };
    assert_eq!(removed.unwrap()["canRemove"], false);
    assert!(!root.exists());
}

/// A child forked while a lease is open keeps that lock until it execs (Linux CI flake).
#[cfg(unix)]
#[test]
fn removal_waits_out_a_child_that_inherited_a_dropped_lease() {
    use std::os::unix::process::CommandExt;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("userdata");
    let root = root(&dir);
    fs::create_dir_all(root.join("0.168.0")).unwrap();
    fs::create_dir_all(&dir).unwrap();
    let pooled = lease(&dir).unwrap();
    let mut command = std::process::Command::new("true");
    // Safety: the hook only sleeps, which is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            thread::sleep(Duration::from_millis(300));
            Ok(())
        });
    }
    let child = thread::spawn(move || command.status().unwrap());
    thread::sleep(Duration::from_millis(100));
    drop(pooled);
    assert_eq!(
        Manager::default().remove(&dir, || true).unwrap()["canRemove"],
        false
    );
    assert!(!root.exists());
    assert!(child.join().unwrap().success());
}

fn http(responses: Vec<(String, Vec<u8>)>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for (path, body) in responses {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut request = std::io::BufReader::new(&socket);
            let mut first = String::new();
            request.read_line(&mut first).unwrap();
            assert_eq!(first.split_whitespace().nth(1), Some(path.as_str()));
            for line in request.lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(&body).unwrap();
        }
    });
    (base, server)
}

fn archive(executable: &Path, version: &str, target: &str, reported: &str) -> Vec<u8> {
    let mut archive = tar::Builder::new(flate2::write::GzEncoder::new(
        Vec::new(),
        flate2::Compression::fast(),
    ));
    let suffix = env::consts::EXE_SUFFIX;
    let entrypoint = format!("bin/codex{suffix}");
    let manifest = json!({
        "version":version,"target":target,"layoutVersion":1,"entrypoint":entrypoint,
    })
    .to_string();
    let mut entry = |path: &str, bytes: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(bytes.len() as u64);
        header.set_cksum();
        archive.append_data(&mut header, path, bytes).unwrap();
    };
    entry("codex-package.json", manifest.as_bytes());
    entry(&entrypoint, &fs::read(executable).unwrap());
    entry("bin/codex.fixture-version", reported.as_bytes());
    entry(
        &format!("bin/codex-code-mode-host{suffix}"),
        b"fixture host",
    );
    entry(&format!("codex-path/rg{suffix}"), b"fixture rg");
    archive.into_inner().unwrap().finish().unwrap()
}

fn queued(dir: &Path, release: &Release, previous: Option<&Runtime>) -> Manager {
    let manager = Manager::default();
    let mut state = snapshot(previous, Some(release));
    state["operationId"] = json!("fixture");
    state["phase"] = json!("downloading");
    {
        let mut inner = manager.inner.lock().unwrap();
        inner.state = Some(state);
        inner.operation_running = true;
    }
    manager.work(dir, Some(release.clone()), previous.cloned());
    manager
}

#[test]
fn loopback_install_and_update_validate_before_activating() {
    let Some(mut release) = pinned() else { return };
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("userdata");
    let executable = temp
        .path()
        .join(format!("fixture{}", env::consts::EXE_SUFFIX));
    compiler::copy_fixture("provider", &executable);
    let archive_v1 = archive(&executable, PIN, release.target, PIN);
    release.bytes = Some(archive_v1.len() as u64);
    release.sha256 = format!("{:x}", Sha256::digest(&archive_v1));
    let (base, server) = http(vec![("/first".into(), archive_v1)]);
    release.url = format!("{base}/first");
    let manager = queued(&dir, &release, None);
    assert_eq!(
        manager.state(&dir)["phase"],
        "succeeded",
        "{}",
        manager.state(&dir)
    );
    assert_eq!(
        manager.state(&dir)["downloadedBytes"],
        release.bytes.unwrap()
    );
    server.join().unwrap();
    let previous = saved(&dir).unwrap();
    let initial = fs::read(root(&dir).join("active.json")).unwrap();

    let next = "0.167.0";
    for (target, reported, bad_digest, message) in [
        (release.target, next, true, "SHA-256"),
        ("wrong-platform", next, false, "expected runtime"),
        (release.target, PIN, false, "wrong version"),
    ] {
        let body = archive(&executable, next, target, reported);
        let bytes = body.len() as u64;
        let sha256 = if bad_digest {
            "0".repeat(64)
        } else {
            format!("{:x}", Sha256::digest(&body))
        };
        let (base, server) = http(vec![("/invalid".into(), body)]);
        let invalid = Release {
            version: next.into(),
            url: format!("{base}/invalid"),
            bytes: Some(bytes),
            sha256,
            ..release.clone()
        };
        let manager = queued(&dir, &invalid, Some(&previous));
        let state = manager.state(&dir);
        assert_eq!(state["phase"], "failed");
        assert!(
            state["message"].as_str().unwrap().contains(message),
            "{state}"
        );
        assert_eq!(state["installedVersion"], PIN);
        assert_eq!(fs::read(root(&dir).join("active.json")).unwrap(), initial);
        assert_eq!(saved(&dir).unwrap().path, previous.path);
        assert!(!root(&dir).join(next).exists());
        server.join().unwrap();
    }

    let valid = archive(&executable, next, release.target, next);
    let sha256 = format!("{:x}", Sha256::digest(&valid));
    let asset = format!("codex-package-{}.tar.gz", release.target);
    let prefix = format!("/rust-v{next}");
    let (base, server) = http(vec![
        (
            "/latest".into(),
            json!({"version":next}).to_string().into_bytes(),
        ),
        (
            format!("{prefix}/codex-package_SHA256SUMS"),
            format!("{sha256}  {asset}\n").into_bytes(),
        ),
        (format!("{prefix}/{asset}"), valid),
    ]);
    let update = upstream(&release, &format!("{base}/latest"), &base).unwrap();
    let chosen = offer(Some(&previous), Some(&update)).unwrap();
    assert_eq!(chosen.version, next);
    let session = lease(&dir).unwrap();
    let manager = queued(&dir, &chosen, Some(&previous));
    let state = manager.state(&dir);
    assert_eq!(state["phase"], "succeeded", "{state}");
    assert_eq!(state["installedVersion"], next);
    assert_eq!(saved(&dir).unwrap().version, next);
    // Like Node, a running session keeps its release until a later prune.
    assert!(previous.path.exists());
    drop(session);
    prune(&dir);
    assert!(!previous.path.exists());
    assert!(offer(saved(&dir).as_ref(), Some(&update)).is_none());
    server.join().unwrap();
}

#[test]
fn startup_upgrades_only_an_active_runtime_older_than_the_pin() {
    let Some(pin) = pinned() else { return };
    let runtime = |version: &str| Runtime {
        path: PathBuf::from("codex"),
        version: version.into(),
        source: "managed",
    };
    assert!(outdated(Some(&runtime("0.160.0")), Some(&pin)));
    assert!(!outdated(Some(&runtime(PIN)), Some(&pin)));
    assert!(!outdated(Some(&runtime("0.170.0")), Some(&pin)));
    assert!(!outdated(None, Some(&pin)));
    let temp = tempfile::tempdir().unwrap();
    let manager = Arc::new(Manager::default());
    assert!(!manager.upgrade_on_startup(temp.path().join("userdata")));
    assert!(manager.state(&temp.path().join("userdata"))["operationId"].is_null());
}
