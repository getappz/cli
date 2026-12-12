//! `t3 dev-install`: build the Rust CLI from the checkout you are in and install it over the `t3`
//! that runs the command, like `appz dev-install`. Run it from the installed copy, for example the
//! desktop app's `standalone-rust\t3.exe`; a running server keeps the old image until it restarts.
//! A build that fails `--version` never replaces a working install.
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

const VERIFY_TIMEOUT: Duration = Duration::from_secs(15);
const USAGE: &str = "Usage: t3 dev-install [--debug] [--dry-run]

Build rust/app from the Appz Studio checkout in the current directory and install it over this t3.

  --debug    Build in debug mode instead of the default --release
  --dry-run  Build and verify, but report what would be installed without replacing
";

pub(crate) fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    let (command, options) = args.split_first()?;
    if command != "dev-install" {
        return None;
    }
    let (mut release, mut dry_run) = (true, false);
    for option in options {
        match option.to_str() {
            Some("--debug") => release = false,
            Some("--dry-run") => dry_run = true,
            Some("--help" | "-h") => {
                print!("{USAGE}");
                return Some(ExitCode::SUCCESS);
            }
            _ => {
                eprintln!("Unknown option: {}\n\n{USAGE}", option.to_string_lossy());
                return Some(ExitCode::FAILURE);
            }
        }
    }
    Some(match run(release, dry_run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("t3 dev-install: {error}");
            ExitCode::FAILURE
        }
    })
}

fn run(release: bool, dry_run: bool) -> Result<(), String> {
    let cwd =
        std::env::current_dir().map_err(|e| format!("cannot read the current directory: {e}"))?;
    let manifest = manifest(&cwd).ok_or(
        "Run t3 dev-install inside a Appz Studio checkout (one with rust/app/Cargo.toml).",
    )?;
    let target =
        std::env::current_exe().map_err(|e| format!("cannot determine the running t3: {e}"))?;
    eprintln!(
        "Building {} ({})",
        manifest.display(),
        if release { "release" } else { "debug" }
    );
    let built = build(&manifest, release)?;
    if !built.exists() {
        return Err(format!(
            "cargo reported {} but it does not exist",
            built.display()
        ));
    }
    verify(&built).map_err(|e| format!("the new build failed verification: {e}"))?;
    if same_file(&built, &target) {
        return Err(format!(
            "refusing to install over the build output itself ({}). \
            Run dev-install from your installed t3.",
            target.display()
        ));
    }
    if dry_run {
        println!(
            "Dry run: would install {} -> {}",
            built.display(),
            target.display()
        );
        return Ok(());
    }
    replace(&built, &target).map_err(|e| format!("installing {}: {e}", target.display()))?;
    println!("Installed {} -> {}", built.display(), target.display());
    println!("Restart anything running the old t3 (the desktop app or `t3 serve`) to use it.");
    Ok(())
}

/// The CLI's manifest in the checkout containing `cwd`.
fn manifest(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors().find_map(|dir| {
        let nested = dir.join("rust/app/Cargo.toml");
        if nested.is_file() {
            return Some(nested);
        }
        (dir.ends_with("rust/app") && dir.join("Cargo.toml").is_file())
            .then(|| dir.join("Cargo.toml"))
    })
}

fn build(manifest: &Path, release: bool) -> Result<PathBuf, String> {
    let mut cmd = Command::new("cargo");
    cmd.args([
        "build",
        "--locked",
        "--bin",
        "appz-code",
        "--message-format",
        "json-render-diagnostics",
        "--manifest-path",
    ])
    .arg(manifest);
    if release {
        cmd.arg("--release");
    }
    // Progress goes to the terminal; stdout carries the JSON naming the binary.
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("failed to run cargo build: {e}"))?;
    let mut json = String::new();
    let read = child
        .stdout
        .take()
        .expect("stdout is piped")
        .read_to_string(&mut json);
    let status = child.wait().map_err(|e| format!("waiting on cargo: {e}"))?;
    read.map_err(|e| format!("reading cargo output: {e}"))?;
    if !status.success() {
        return Err("cargo build failed".into());
    }
    executable(&json).ok_or_else(|| "cargo build did not report an appz-code executable".into())
}

/// The `t3` binary in cargo's JSON output, wherever a target triple or profile put it.
fn executable(json: &str) -> Option<PathBuf> {
    json.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["reason"] == "compiler-artifact" && row["target"]["name"] == "appz-code")
        .filter_map(|row| row["executable"].as_str().map(PathBuf::from))
        .last()
}

fn verify(binary: &Path) -> Result<(), String> {
    let mut child = Command::new(binary)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to run --version: {e}"))?;
    let deadline = Instant::now() + VERIFY_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("--version exited with {status}")),
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("--version timed out".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("waiting on --version: {e}"));
            }
        }
    }
}

/// Installs `new` at `target` without ever leaving a partial binary there: the copy is staged
/// beside the target and renamed into place. Windows will not replace a running exe but lets it
/// be renamed, so a locked target moves aside under a unique `.old-*` name, swept by later installs.
fn replace(new: &Path, target: &Path) -> std::io::Result<()> {
    let dir = target.parent().unwrap_or(Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with(&format!("{name}.old-"))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let staged = dir.join(format!("{name}.new"));
    if let Err(error) = std::fs::copy(new, &staged) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    if std::fs::rename(&staged, target).is_ok() {
        return Ok(());
    }
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let aside = dir.join(format!("{name}.old-{}-{unique}", std::process::id()));
    if let Err(error) = std::fs::rename(target, &aside) {
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&staged, target) {
        let _ = std::fs::rename(&aside, target);
        let _ = std::fs::remove_file(&staged);
        return Err(error);
    }
    let _ = std::fs::remove_file(&aside);
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executable_reads_the_t3_artifact_under_a_target_triple() {
        let json = concat!(
            r#"{"reason":"compiler-artifact","target":{"name":"serde"},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"appz-code"},"executable":"/repo/target/x86_64-pc-windows-msvc/release/appz-code.exe"}"#,
            "\n",
            "not json\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );
        assert_eq!(
            executable(json),
            Some(PathBuf::from(
                "/repo/target/x86_64-pc-windows-msvc/release/appz-code.exe"
            ))
        );
        assert_eq!(
            executable(
                r#"{"reason":"compiler-artifact","target":{"name":"appz-code"},"executable":null}"#
            ),
            None
        );
    }

    #[test]
    fn manifest_is_found_from_the_root_or_inside_rust_app() {
        let root = tempfile::tempdir().unwrap();
        let app = root.path().join("rust/app");
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::write(app.join("Cargo.toml"), "").unwrap();
        for cwd in [root.path().to_owned(), app.clone(), app.join("src")] {
            assert_eq!(
                manifest(&cwd),
                Some(app.join("Cargo.toml")),
                "{}",
                cwd.display()
            );
        }
    }

    #[test]
    fn replace_swaps_the_target_and_keeps_it_when_the_copy_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (new, target) = (dir.path().join("new"), dir.path().join("t3"));
        std::fs::write(&new, b"fresh").unwrap();
        std::fs::write(&target, b"stale").unwrap();
        replace(&new, &target).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh");
        assert!(replace(&dir.path().join("missing"), &target).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"fresh");
    }

    #[test]
    fn replace_twice_ignores_leftovers_it_cannot_remove() {
        let dir = tempfile::tempdir().unwrap();
        let (new, target) = (dir.path().join("new"), dir.path().join("t3.exe"));
        // Stand-ins for a moved-aside exe that is still running: they cannot be deleted.
        std::fs::create_dir_all(dir.path().join("t3.exe.old-1-1/busy")).unwrap();
        std::fs::create_dir_all(dir.path().join("t3.old/busy")).unwrap();
        std::fs::write(&target, b"stale").unwrap();
        for content in [b"one", b"two"] {
            std::fs::write(&new, content).unwrap();
            replace(&new, &target).unwrap();
            assert_eq!(std::fs::read(&target).unwrap(), content);
        }
        assert!(!dir.path().join("t3.exe.new").exists());
    }

    #[test]
    fn verify_rejects_a_missing_binary() {
        assert!(verify(Path::new("t3-dev-install-missing-binary")).is_err());
    }
}
