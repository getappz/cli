use std::path::Path;

/// Check if `mise` is on PATH. Returns true if available.
pub fn mise_on_path() -> bool {
    command::Command::new("mise")
        .arg("--version")
        .without_shell()
        .set_error_on_nonzero(false)
        .exec()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Install mise using the platform-native method.
/// Windows → winget, macOS → brew, Linux → curl | sh
pub fn install_mise() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        if command::Command::new("winget")
            .args(["install", "jdx.mise"])
            .without_shell()
            .exec_interactive()
            .map_err(|e| format!("failed to launch winget: {e}"))?
            .success()
        {
            return Ok(());
        }
        if command::interrupted() {
            return Err("mise install cancelled".to_string());
        }
        if command::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                "irm https://mise.jdx.dev/install.ps1 | iex",
            ])
            .without_shell()
            .exec_interactive()
            .map_err(|e| format!("failed to launch powershell: {e}"))?
            .success()
        {
            return Ok(());
        }
        Err("winget and PowerShell install both failed".to_string())
    }

    #[cfg(target_os = "macos")]
    {
        if command::Command::new("brew")
            .args(["install", "mise"])
            .without_shell()
            .exec_interactive()
            .map_err(|e| format!("failed to launch brew: {e}"))?
            .success()
        {
            return Ok(());
        }
        if command::Command::new("sh")
            .args(["-c", "curl -fsSL https://mise.jdx.dev/install.sh | sh"])
            .without_shell()
            .exec_interactive()
            .map_err(|e| format!("failed to run curl install: {e}"))?
            .success()
        {
            return Ok(());
        }
        Err("brew and curl install both failed".to_string())
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if command::Command::new("sh")
            .args(["-c", "curl -fsSL https://mise.jdx.dev/install.sh | sh"])
            .without_shell()
            .exec_interactive()
            .map_err(|e| format!("failed to run curl install: {e}"))?
            .success()
        {
            return Ok(());
        }
        Err("mise install failed — install manually from https://mise.jdx.dev".to_string())
    }
}

/// Ensure mise is installed, installing if missing.
/// Returns Ok if available after check/install.
pub fn ensure_mise(_root: &Path) -> Result<(), String> {
    if mise_on_path() {
        return Ok(());
    }

    eprintln!("mise not found — installing via platform-native method...");
    install_mise()?;

    // Verify install succeeded
    if mise_on_path() {
        Ok(())
    } else {
        Err("mise installed but not on PATH — restart your terminal or add it manually".to_string())
    }
}

/// Install `spec` (e.g. `npm:wrangler`) as a global mise tool. Output is
/// captured so `--json` stdout stays clean; mise's stderr is the error text.
pub fn install_global_tool(spec: &str) -> Result<(), String> {
    let out = command::Command::new("mise")
        .args(["use", "-g", spec])
        .without_shell()
        .set_error_on_nonzero(false)
        .exec()
        .map_err(|e| format!("failed to run 'mise use -g {spec}': {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "'mise use -g {spec}' failed:\n{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// Whether `mise install` in `dir` would change nothing: mise reports no tool
/// missing, and no config it loads hooks into installing (those hooks run even
/// when there is nothing to install). Takes a fraction of the time of the
/// install itself, which rescans every project mise knows about. Anything that
/// cannot be read counts as "would change something". `ask` runs `mise` with
/// the given arguments and returns its output, `None` if it failed.
#[must_use]
pub fn mise_install_is_noop(ask: impl Fn(&[&str]) -> Option<String> + Sync) -> bool {
    std::thread::scope(|scope| {
        let missing = scope.spawn(|| ask(&["ls", "--missing", "--json"]));
        let configs = ask(&["config", "ls", "--json"]);
        match (missing.join(), configs) {
            (Ok(Some(missing)), Some(configs)) => {
                nothing_to_install(missing.as_bytes(), configs.as_bytes())
            }
            _ => false,
        }
    })
}

/// Run `mise` in `dir` and return what it printed, `None` if it failed.
#[must_use]
pub fn ask_mise(dir: &Path, args: &[&str]) -> Option<String> {
    command::Command::new("mise")
        .args(args)
        .cwd(dir)
        .without_shell()
        .set_error_on_nonzero(false)
        .exec()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
}

/// Judge the output of `mise ls --missing --json` and `mise config ls --json`.
fn nothing_to_install(missing: &[u8], configs: &[u8]) -> bool {
    let none_missing =
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(missing)
            .is_ok_and(|tools| tools.is_empty());
    none_missing
        && serde_json::from_slice::<Vec<serde_json::Value>>(configs).is_ok_and(|configs| {
            configs.iter().all(|config| {
                config
                    .get("path")
                    .and_then(|p| p.as_str())
                    .and_then(|p| std::fs::read_to_string(p).ok())
                    .is_some_and(|text| !may_hook_into_install(&text))
            })
        })
}

fn may_hook_into_install(config: &str) -> bool {
    // Parsed and written back, so an escaped key cannot hide. Version files are
    // not TOML and are searched as they are.
    let decoded = config.parse::<toml::Table>().map(|t| t.to_string());
    let text = decoded.as_deref().unwrap_or(config);
    text.contains("postinstall") || text.contains("preinstall")
}

/// Bin directories of every tool mise has active for `dir` (global config plus
/// the project's `mise.toml`), via `mise bin-paths`. Lets callers find mise
/// installed CLIs even when mise's shims/activation are not on `PATH`. Empty
/// when mise is missing or the command fails.
pub fn mise_bin_paths(dir: &Path) -> Vec<std::path::PathBuf> {
    let Ok(out) = command::Command::new("mise")
        .arg("bin-paths")
        .cwd(dir)
        .without_shell()
        .set_error_on_nonzero(false)
        .exec()
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(std::path::PathBuf::from)
        .collect()
}

/// Mark a project's mise.toml as trusted so mise will auto-activate its
/// tool versions. Best-effort — appz generated the file itself, so a
/// failure here is a warning for the caller to surface, not a hard error.
pub fn trust(root: &Path) -> Result<(), String> {
    command::Command::new("mise")
        .arg("trust")
        .cwd(root)
        .without_shell()
        .run()
        .map_err(|e| format!("failed to run 'mise trust': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mise_install_is_skipped_only_when_it_would_do_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let listing = |content: &str| {
            let path = dir.path().join("mise.toml");
            std::fs::write(&path, content).unwrap();
            serde_json::to_vec(&serde_json::json!([{ "path": path }])).unwrap()
        };
        let plain = listing("[tools]\nnode = \"lts\"\n");
        assert!(nothing_to_install(b"{}", &plain));
        assert!(!nothing_to_install(
            br#"{"jq":[{"version":"1.6"}]}"#,
            &plain
        ));
        assert!(!nothing_to_install(b"", &plain));
        assert!(!nothing_to_install(b"{}", b"not json"));
        assert!(!nothing_to_install(
            b"{}",
            br#"[{"path":"/no/such/mise.toml"}]"#
        ));
        for hook in ["postinstall", "preinstall", r#""post\u0069nstall""#] {
            let hooked = listing(&format!("[hooks]\n{hook} = \"echo\"\n"));
            assert!(!nothing_to_install(b"{}", &hooked), "{hook}");
        }
    }
}
