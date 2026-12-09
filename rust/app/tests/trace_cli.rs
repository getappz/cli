use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn invoke(base: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .arg("trace")
        .args(args)
        .env("PATH", "")
        .env("NO_COLOR", "1")
        .env("T3CODE_HOME", base)
        .env_remove("T3CODE_TRACE_FILE")
        .env("T3CODE_TRACE_MAX_FILES", "2")
        .current_dir(base)
        .output()
        .unwrap()
}

fn path(base: &Path) -> std::path::PathBuf {
    let logs = base.join("userdata").join("logs");
    fs::create_dir_all(&logs).unwrap();
    logs.join("server.trace.ndjson")
}

#[test]
fn reads_rotations_and_computes_precise_percentiles_without_node() {
    let dir = tempfile::tempdir().unwrap();
    let trace = path(dir.path());
    let span = |name: &str, duration: f64, end: &str| json!({"name":name,"durationMs":duration,"endTimeUnixNano":end});
    let mut older = span("rpc", 999.4, "1795478399998999950");
    older["status"] = json!({"code":"2"});
    let mut newer = span("rpc", 999.6, "1795478399999999999");
    newer["attributes"] = json!({"effect.fiber.interrupted":true});
    fs::write(trace.with_extension("ndjson.2"), format!("{older}\n")).unwrap();
    fs::write(trace.with_extension("ndjson.1"), "malformed\n\n").unwrap();
    fs::write(&trace, format!("{newer}\r\n")).unwrap();
    let result = invoke(dir.path(), &["summary"]);
    assert!(result.status.success(), "{:?}", result.stderr);
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.starts_with("2 spans ended from 2026-11-23T23:59:59.998Z to 2026-11-23T23:59:59.999Z (0 min).\nSkipped 1 line that is not a span.\n\n"),"{stdout}");
    assert_eq!(
        stdout
            .lines()
            .last()
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
        ["rpc", "2", "119994.1", "999ms", "1s", "1s", "1", "1"]
    );
    assert!(result.stderr.is_empty());
}

#[test]
fn sorts_limits_counts_and_filters_a_window_without_node() {
    let dir = tempfile::tempdir().unwrap();
    let p = path(dir.path());
    fs::write(
        &p,
        ["z", "Ä", "a"]
            .map(|n| json!({"name":n,"durationMs":1,"endTimeUnixNano":"1000000"}).to_string())
            .join("\n"),
    )
    .unwrap();
    let result = invoke(dir.path(), &["summary", "--limit=1"]);
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(text.lines().any(|s| s.starts_with("a ")), "{text}");
    assert!(text.contains("2 more span names. Use --limit to show more."));
    let result = invoke(dir.path(), &["summary", "--since", "1 nano"]);
    assert_eq!(
        String::from_utf8(result.stdout).unwrap(),
        format!(
            "No spans found in {} or its rotated files in that window.\n",
            p.display()
        )
    );
}

#[test]
fn isolates_unreadable_files_and_validates_flags_without_node() {
    let dir = tempfile::tempdir().unwrap();
    let p = path(dir.path());
    fs::create_dir(p.with_extension("ndjson.1")).unwrap();
    let result = invoke(dir.path(), &["summary"]);
    assert!(!result.status.success());
    assert!(
        String::from_utf8(result.stderr)
            .unwrap()
            .contains("Failed to read local trace file")
    );
    fs::write(p, "not json\n").unwrap();
    let result = invoke(dir.path(), &["summary"]);
    assert!(result.status.success());
    assert!(
        String::from_utf8(result.stdout)
            .unwrap()
            .contains("Skipped 1 line that is not a span.")
    );
    for (args, reason) in [
        (
            vec!["summary", "--limit", "0"],
            "greater than or equal to 1",
        ),
        (vec!["summary", "--since", "oops"], "Invalid duration"),
        (
            vec!["summary", "--limit", "2", "--limit", "3"],
            "2 occurrences",
        ),
        (vec!["summary", "--unknown"], "Unrecognized flag"),
    ] {
        let result = invoke(dir.path(), &args);
        assert!(!result.status.success());
        assert!(String::from_utf8(result.stderr).unwrap().contains(reason));
        assert!(
            String::from_utf8(result.stdout)
                .unwrap()
                .contains("t3 trace summary [flags]")
        );
    }
    assert!(invoke(dir.path(), &["--help"]).status.success());
}
