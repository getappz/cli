use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::tempdir;
fn run(base: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .arg("theme")
        .args(args)
        .env("PATH", "")
        .env("HOME", base)
        .env("USERPROFILE", base)
        .env("T3CODE_HOME", base)
        .output()
        .unwrap()
}
#[test]
fn selects_publishes_and_clears_without_node() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    let state = base.join("userdata");
    fs::create_dir(&state).unwrap();
    fs::write(
        state.join("settings.json"),
        "{ /* old user settings */ \"other\":7,}",
    )
    .unwrap();
    let empty = run(base, &["show"]);
    assert!(
        String::from_utf8(empty.stdout)
            .unwrap()
            .contains("Environment theme: not set.")
    );
    assert!(run(base, &["set", "ocean"]).status.success());
    let file = base.join("nightfall.json");
    let bytes = r##"{"name":"Nightfall","appearance":"dark","canvas":"#000","accent":"#fc3"}"##;
    fs::write(&file, bytes).unwrap();
    let out = run(base, &["set", file.to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        fs::read_to_string(state.join("themes/nightfall.json")).unwrap(),
        bytes
    );
    let shown = run(base, &["show"]);
    let shown = String::from_utf8(shown.stdout).unwrap();
    assert!(shown.contains("Environment theme: \"nightfall\"."));
    assert!(shown.contains("Published themes: nightfall."));
    assert!(run(base, &["clear"]).status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(state.join("settings.json")).unwrap()).unwrap(),
        json!({"other":7})
    );
}
#[test]
fn rejects_a_publish_that_would_evict_a_theme_and_rolls_back() {
    let dir = tempdir().unwrap();
    let base = dir.path();
    let themes = base.join("userdata/themes");
    fs::create_dir_all(&themes).unwrap();
    let bytes = r##"{"name":"Theme","appearance":"dark","colors":{"bg":"#abc"}}"##;
    for index in 0..32 {
        fs::write(themes.join(format!("z{index}.json")), bytes).unwrap();
    }
    let input = base.join("a.json");
    fs::write(&input, bytes).unwrap();
    let out = run(base, &["set", input.to_str().unwrap()]);
    assert!(!out.status.success());
    assert!(!themes.join("a.json").exists());
    assert_eq!(fs::read_dir(&themes).unwrap().count(), 32);
    assert!(!base.join("userdata/settings.json").exists());
}
