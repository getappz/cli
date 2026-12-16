use std::{path::Path, process::Command};

pub(crate) const WORKER_ENV: &str = "T3CODE_CURSOR_SDK_WORKER";

pub(crate) fn configure(
    command: &mut Command,
    resources: Option<&Path>,
    development_entry: Option<&Path>,
    overridden: bool,
) {
    if overridden {
        return;
    }
    let packaged = resources
        .map(|dir| dir.join("cursor-sdk-worker"))
        .filter(|dir| dir.join("node_modules/@cursor/sdk/package.json").is_file())
        .map(|dir| dir.join("t3.exe"));
    if let Some(entry) = packaged
        .as_deref()
        .filter(|path| path.is_absolute() && path.is_file())
        .or_else(|| development_entry.filter(|path| path.is_absolute() && path.is_file()))
    {
        command.env(WORKER_ENV, entry);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_worker_takes_precedence_over_the_development_entry() {
        let resources =
            std::env::temp_dir().join(format!("t3-cursor-worker-{}", std::process::id()));
        std::fs::create_dir(&resources).unwrap();
        let worker = resources.join("cursor-sdk-worker").join("t3.exe");
        let sdk_manifest = worker.with_file_name("node_modules/@cursor/sdk/package.json");
        std::fs::create_dir_all(sdk_manifest.parent().unwrap()).unwrap();
        std::fs::write(&worker, []).unwrap();
        let development_entry = std::env::current_exe().unwrap();
        let mut command = Command::new("appz-code");
        configure(&mut command, Some(&resources), None, false);
        assert_eq!(command.get_envs().count(), 0);
        std::fs::write(sdk_manifest, "{}").unwrap();
        configure(
            &mut command,
            Some(&resources),
            Some(&development_entry),
            false,
        );
        std::fs::remove_dir_all(&resources).unwrap();
        assert_eq!(
            command
                .get_envs()
                .find(|(key, _)| *key == WORKER_ENV)
                .and_then(|(_, value)| value),
            Some(worker.as_os_str())
        );
    }

    #[test]
    fn development_server_receives_the_sdk_entry() {
        let entry = std::env::current_exe().unwrap();
        let mut command = Command::new("appz-code");
        configure(&mut command, None, Some(&entry), false);
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == WORKER_ENV && value == Some(entry.as_os_str()))
        );
        assert_eq!(command.get_args().count(), 0);
    }

    #[test]
    fn explicit_worker_and_missing_bundle_are_left_alone() {
        let entry = std::env::current_exe().unwrap();
        let mut command = Command::new("appz-code");
        configure(&mut command, None, Some(&entry), true);
        assert_eq!(command.get_envs().count(), 0);
        configure(
            &mut command,
            Some(&entry),
            Some(&entry.join("missing")),
            false,
        );
        assert_eq!(command.get_envs().count(), 0);
    }
}
