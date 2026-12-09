use std::{
    fs,
    path::Path,
    process::{Command, Output},
};
use tempfile::tempdir;

fn cli(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .env("T3CODE_HOME", home)
        .args(["skills"])
        .args(args)
        .output()
        .unwrap()
}

fn success(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn write_bundle(root: &Path, name: &str, body: &str) {
    fs::create_dir_all(root.join("references")).unwrap();
    fs::write(
        root.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: >-\n  A skill for testing\n  shared bundles.\n---\n\n{body}\n"),
    )
    .unwrap();
    fs::write(
        root.join("references/check list.txt"),
        "a bundled reference\n",
    )
    .unwrap();
}

#[test]
fn skills_ignore_server_only_environment_options() {
    let scratch = tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_appz-code"))
        .env("T3CODE_PORT", "invalid")
        .env("T3CODE_NO_BROWSER", "invalid")
        .env("VITE_DEV_SERVER_URL", "invalid")
        .args(["skills", "--base-dir"])
        .arg(scratch.path())
        .arg("list")
        .output()
        .unwrap();
    assert_eq!(success(output), "");
}

#[test]
fn stores_the_complete_bundle_in_the_selected_environment() {
    let scratch = tempdir().unwrap();
    let home = scratch.path().join("T3 home");
    let other_home = scratch.path().join("other home");
    let bundle = scratch.path().join("bundle with spaces");
    write_bundle(&bundle, "bundle-test", "original instructions\x1b[31m");

    success(cli(&home, &["add", bundle.to_str().unwrap()]));
    let summary = success(cli(&home, &["list"]));
    assert!(summary.contains("bundle-test"));
    assert!(summary.contains("A skill for testing shared bundles."));
    assert!(!summary.contains("original instructions"));
    assert!(!success(cli(&other_home, &["list"])).contains("bundle-test"));
    assert!(
        !success(cli(
            &home,
            &["--base-dir", other_home.to_str().unwrap(), "list"]
        ))
        .contains("bundle-test")
    );

    let show = success(cli(&home, &["show", "bundle-test"]));
    assert!(show.contains("original instructions"));
    assert!(!show.contains('\x1b'));
    assert!(show.contains("references/check list.txt"));
    assert!(show.contains("bundle with spaces"));
    let installed = home.join("userdata/skills/bundle-test");
    assert_eq!(
        fs::read(installed.join("SKILL.md")).unwrap(),
        fs::read(bundle.join("SKILL.md")).unwrap()
    );
    assert_eq!(
        fs::read_to_string(installed.join("references/check list.txt")).unwrap(),
        "a bundled reference\n"
    );

    success(cli(&home, &["remove", "bundle-test"]));
    assert!(!installed.exists());
    assert!(!success(cli(&home, &["list"])).contains("bundle-test"));
    assert!(bundle.join("SKILL.md").exists());
}

#[test]
fn rejects_conflicts_and_invalid_bundles_without_changing_installed_skills() {
    let scratch = tempdir().unwrap();
    let home = scratch.path().join("home");
    let original = scratch.path().join("original");
    let other = scratch.path().join("other");
    write_bundle(&original, "bundle-test", "original instructions");
    success(cli(&home, &["add", original.to_str().unwrap()]));
    write_bundle(&other, "bundle-test", "replacement instructions");
    let duplicate = cli(&home, &["add", other.to_str().unwrap()]);
    assert!(!duplicate.status.success());
    assert!(String::from_utf8_lossy(&duplicate.stderr).contains("already installed"));

    write_bundle(&other, "too-large", "replacement instructions");
    let large = fs::File::create(other.join("references/large.txt")).unwrap();
    large.set_len(2 * 1024 * 1024).unwrap();
    drop(large);
    let invalid = cli(&home, &["add", other.to_str().unwrap()]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("too large"));

    fs::remove_file(other.join("references/large.txt")).unwrap();
    write_bundle(&other, "../escape", "invalid name");
    assert!(
        !cli(&home, &["add", other.to_str().unwrap()])
            .status
            .success()
    );
    write_bundle(&other, "reserved-file", "reserved provenance filename");
    fs::write(other.join(".T3-SOURCE.JSON"), "untrusted provenance").unwrap();
    assert!(
        !cli(&home, &["add", other.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(
        success(cli(&home, &["list"])),
        "bundle-test\tA skill for testing shared bundles.\n"
    );
    let show = success(cli(&home, &["show", "bundle-test"]));
    assert!(show.contains("original instructions"));
    assert!(!show.contains("replacement instructions"));
}

#[test]
fn rejects_directory_links_during_import() {
    let scratch = tempdir().unwrap();
    let home = scratch.path().join("home");
    let bundle = scratch.path().join("bundle");
    let outside = scratch.path().join("outside");
    write_bundle(&bundle, "blocked-link", "instructions");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("private.txt"), "private").unwrap();
    let link = bundle.join("linked");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, &link).unwrap();
    #[cfg(windows)]
    assert!(
        Command::new("cmd")
            .args(["/d", "/c", "mklink", "/j"])
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap()
            .status
            .success()
    );

    let invalid = cli(&home, &["add", bundle.to_str().unwrap()]);
    assert!(!invalid.status.success());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("link"));
    assert!(!home.join("userdata/skills/blocked-link").exists());
}
