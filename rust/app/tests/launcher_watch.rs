//! Node's `launcherWatch.ts`: a server started by an app stops when that app is gone, so an
//! orphaned server never keeps the T3 home's ownership lock from the app's next launch.
use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

fn sleeper() -> Child {
    let mut command = if cfg!(windows) {
        let mut ping = Command::new("ping");
        ping.args(["-n", "120", "127.0.0.1"]);
        ping
    } else {
        let mut sleep = Command::new("sleep");
        sleep.arg("120");
        sleep
    };
    command
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn serve(home: &Path, launcher: Option<u32>) -> Child {
    let port = std::net::TcpListener::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let mut command = Command::new(env!("CARGO_BIN_EXE_appz-code"));
    command
        .env("T3CODE_HOME", home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .args([
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            &port,
            "--no-browser",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(pid) = launcher {
        command.env("T3CODE_LAUNCHER_PID", pid.to_string());
    }
    command.spawn().unwrap()
}

fn ready(home: &Path, server: &mut Child) {
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(bytes) = fs::read(home.join("userdata/server-runtime.json"))
            && serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["pid"] == server.id()
        {
            return;
        }
        assert!(
            Instant::now() < end && server.try_wait().unwrap().is_none(),
            "server did not start"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

fn exits_within(server: &mut Child, limit: Duration) -> bool {
    let end = Instant::now() + limit;
    while Instant::now() < end {
        if server.try_wait().unwrap().is_some() {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn server_stops_when_its_launcher_is_gone_and_frees_the_home() {
    let temp = tempfile::tempdir().unwrap();
    let mut launcher = sleeper();
    let mut server = serve(temp.path(), Some(launcher.id()));
    ready(temp.path(), &mut server);
    assert!(
        !exits_within(&mut server, Duration::from_secs(3)),
        "server stopped while its launcher lives"
    );
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    let stopped = exits_within(&mut server, Duration::from_secs(15));
    if !stopped {
        let _ = server.kill();
    }
    assert!(stopped, "server outlived its launcher");
    assert!(
        !temp.path().join("userdata/server-runtime.json").exists(),
        "the stopped server unpublished itself"
    );
    let mut next = serve(temp.path(), None);
    ready(temp.path(), &mut next);
    let _ = next.kill();
    let _ = next.wait();
}

#[test]
fn server_without_a_launcher_keeps_running() {
    let temp = tempfile::tempdir().unwrap();
    let mut server = serve(temp.path(), None);
    ready(temp.path(), &mut server);
    assert!(!exits_within(&mut server, Duration::from_secs(3)));
    let _ = server.kill();
    let _ = server.wait();
}

#[test]
fn server_started_for_a_launcher_that_is_already_gone_stops() {
    let temp = tempfile::tempdir().unwrap();
    let mut launcher = sleeper();
    let pid = launcher.id();
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    let mut server = serve(temp.path(), Some(pid));
    let stopped = exits_within(&mut server, Duration::from_secs(20));
    if !stopped {
        let _ = server.kill();
    }
    assert!(stopped, "server ran without its launcher");
    let mut stderr = String::new();
    std::io::Read::read_to_string(&mut server.stderr.take().unwrap(), &mut stderr).unwrap();
    assert!(
        stderr.contains("launcher"),
        "stopped for another reason: {stderr}"
    );
}
