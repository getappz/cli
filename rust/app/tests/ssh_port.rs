use std::net::{Ipv4Addr, TcpListener};
use std::process::Command;

#[test]
fn port_selection_runs_inside_t3_without_node() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let port = listener.local_addr().unwrap().port().to_string();
    let state = std::env::temp_dir().join(format!("t3-port-{}-{port}", std::process::id()));
    std::fs::create_dir(&state).unwrap();
    let file = state.join("port");
    std::fs::write(&file, format!("{port}\n")).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_t3"))
            .args(["__ssh-helper", "pick-port"])
            .arg(&file)
            .args(["3773", "1"])
            .env("PATH", "")
            .env("RUST_ANYTHING_FALLBACK_LOG", state.join("fallback"))
            .output()
            .unwrap()
    };
    let busy = run();
    drop(listener);
    let free = run();
    let fallbacks = std::fs::read(state.join("fallback")).unwrap();
    std::fs::remove_dir_all(state).unwrap();
    assert_eq!(busy.status.code(), Some(1));
    assert!(busy.stdout.is_empty());
    assert!(free.status.success());
    assert_eq!(free.stdout, port.as_bytes());
    assert!(fallbacks.is_empty());
}
