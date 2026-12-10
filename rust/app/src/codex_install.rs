pub(crate) mod managed;

use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
#[cfg(not(windows))]
use {std::fs::File, std::io::Read};

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
}

fn nonempty_file(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|info| info.is_file() && info.len() > 0)
}

pub fn inspect(executable: &Path, real: &Path) -> Value {
    let Some(dir) = real.parent() else {
        return Value::Null;
    };
    let name = real
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let manager = matches!(
        name.strip_suffix(".exe").unwrap_or(&name),
        "volta-shim" | "mise" | "aqua-proxy"
    );
    #[cfg(windows)]
    let launcher = manager
        || !real
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
        || ["bunx", "shim"]
            .iter()
            .any(|ext| nonempty_file(&real.with_extension(ext)));
    #[cfg(not(windows))]
    let launcher = manager || {
        let mut header = [0; 2];
        File::open(real)
            .and_then(|mut f| f.read_exact(&mut header))
            .is_ok()
            && header == *b"#!"
    };
    if launcher {
        let manifests = [
            executable
                .parent()
                .unwrap_or(Path::new(""))
                .join("node_modules/@openai/codex/package.json"),
            dir.join("../package.json"),
        ];
        let version = manifests.iter().find_map(|path| {
            let bytes = fs::read(path).ok()?;
            let package = serde_json::from_slice::<Package>(&bytes).ok()?;
            (package.name == "@openai/codex").then_some(package.version)
        });
        return json!({ "kind": "launcher", "npmVersion": version });
    }
    let host = dir.join(if cfg!(windows) {
        "codex-code-mode-host.exe"
    } else {
        "codex-code-mode-host"
    });
    if !nonempty_file(&host) {
        return Value::Null;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !fs::metadata(host).is_ok_and(|info| info.permissions().mode() & 0o111 != 0) {
            return Value::Null;
        }
    }
    json!({ "kind": "native", "npmVersion": null })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinguishes_launchers_and_native_payloads() {
        let root = tempfile::tempdir().unwrap();
        let bin = root.path().join("bin");
        fs::create_dir(&bin).unwrap();
        let exe = bin.join(if cfg!(windows) { "codex.exe" } else { "codex" });
        fs::write(&exe, "native").unwrap();
        assert_eq!(inspect(&exe, &exe), Value::Null);
        let host = bin.join(if cfg!(windows) {
            "codex-code-mode-host.exe"
        } else {
            "codex-code-mode-host"
        });
        fs::write(&host, "native host").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&host, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(inspect(&exe, &exe), Value::Null);
            fs::set_permissions(&host, fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(
            inspect(&exe, &exe),
            json!({"kind":"native","npmVersion":null})
        );
        if cfg!(windows) {
            fs::write(exe.with_extension("shim"), "shim").unwrap();
        } else {
            fs::write(&exe, "#!/bin/sh").unwrap();
        }
        fs::write(
            root.path().join("package.json"),
            r#"{"name":"@openai/codex","version":"1.2.3"}"#,
        )
        .unwrap();
        assert_eq!(
            inspect(&exe, &exe),
            json!({"kind":"launcher","npmVersion":"1.2.3"})
        );
    }
}
