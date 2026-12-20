//! Remember what the last successful dependency install saw, so `build`, `test`,
//! `lint`, `format` and `dev` can skip `mise install` and the package manager
//! when nothing they read has changed.
//!
//! Only plain JavaScript projects are tracked. Anything whose install can depend
//! on other files (install scripts, workspaces, local-path dependencies, custom
//! commands, other toolchains) is installed every time.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::detect::DetectedToolchain;
use crate::storage::FnvHasher;

/// Reinstall at least this often: `latest`/`lts` tools and registry ranges move
/// without any file in the project changing.
const MAX_AGE: Duration = Duration::from_hours(24);

const PROJECT_FILES: &[&str] = &[
    "package.json",
    "package-lock.json",
    "npm-shrinkwrap.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "bunfig.toml",
    ".yarnrc",
    ".yarnrc.yml",
    ".pnpmfile.cjs",
    ".nvmrc",
    ".node-version",
];

/// Settings that apply from the project directory or any directory above it.
const INHERITED_FILES: &[&str] = &[
    ".npmrc",
    ".tool-versions",
    "mise.toml",
    ".mise.toml",
    "mise.local.toml",
    ".mise.local.toml",
    ".config/mise/config.toml",
];

const ENV: &[&str] = &[
    "NODE_ENV",
    "npm_config_production",
    "NPM_CONFIG_PRODUCTION",
    "npm_config_omit",
    "npm_config_registry",
];

const INSTALL_COMMANDS: &[&str] = &["npm install", "pnpm install", "yarn install", "bun install"];

const INSTALL_SCRIPTS: &[&str] = &[
    "preinstall",
    "install",
    "postinstall",
    "prepublish",
    "preprepare",
    "prepare",
    "postprepare",
];

fn stamp_path(root: &Path) -> PathBuf {
    root.join(".appz").join("install.stamp")
}

fn add(hasher: &mut FnvHasher, name: &str, content: &[u8]) {
    // Length-prefixed, so content cannot pose as the next entry.
    hasher.update(format!("{name}\0{}\0", content.len()).as_bytes());
    hasher.update(content);
}

fn add_file(hasher: &mut FnvHasher, path: &Path) {
    if let Ok(content) = fs::read(path) {
        add(hasher, &path.to_string_lossy(), &content);
    }
}

fn package_json(dir: &Path) -> Option<serde_json::Value> {
    serde_json::from_slice(&fs::read(dir.join("package.json")).ok()?).ok()
}

/// Whether an install of this manifest reads only the files that are hashed.
fn is_self_contained(manifest: &serde_json::Value) -> bool {
    let has = |key: &str| manifest.get(key).is_some();
    if has("workspaces") || has("pnpm") || has("patchedDependencies") {
        return false;
    }
    let scripts = manifest.get("scripts");
    if INSTALL_SCRIPTS
        .iter()
        .any(|s| scripts.is_some_and(|v| v.get(s).is_some()))
    {
        return false;
    }
    [
        "dependencies",
        "devDependencies",
        "optionalDependencies",
        "peerDependencies",
    ]
    .iter()
    .filter_map(|k| manifest.get(k).and_then(|v| v.as_object()))
    .flat_map(|deps| deps.values().filter_map(|v| v.as_str()))
    .all(|spec| {
        !["file:", "link:", "portal:", "workspace:", ".", "/", "~/"]
            .iter()
            .any(|p| spec.starts_with(p))
    })
}

/// A `[tasks.install]` the user has changed may do more than install.
fn install_task_is_generated(root: &Path) -> bool {
    let Ok(text) = fs::read_to_string(root.join("mise.toml")) else {
        return true;
    };
    let Ok(config) = text.parse::<toml::Table>() else {
        return false;
    };
    let Some(task) = config.get("tasks").and_then(|t| t.get("install")) else {
        return true;
    };
    let Some(task) = task.as_table() else {
        return false;
    };
    let plain = |v: &toml::Value| v.as_str().is_some_and(|c| INSTALL_COMMANDS.contains(&c));
    task.keys()
        .all(|k| ["run", "sources", "outputs"].contains(&k.as_str()))
        && task.get("run").is_some_and(|run| match run.as_array() {
            Some(commands) => commands.iter().all(plain),
            None => plain(run),
        })
}

/// Hash of everything an install reads, or `None` if that cannot be known.
fn inputs(root: &Path, toolchains: &[DetectedToolchain]) -> Option<FnvHasher> {
    let trackable = toolchains.iter().all(|tc| {
        tc.slug != "rust"
            && tc
                .install_command
                .as_deref()
                .is_none_or(|c| INSTALL_COMMANDS.contains(&c))
    });
    if !trackable
        || !is_self_contained(&package_json(root)?)
        // npm builds this with node-gyp on every install.
        || root.join("binding.gyp").exists()
        || root.join("pnpm-workspace.yaml").exists()
        || !install_task_is_generated(root)
    {
        return None;
    }

    let root = crate::paths::canonicalize(root).ok()?;
    let mut hasher = FnvHasher::new();
    for tc in toolchains {
        let entry = format!("{} {} {:?}", tc.slug, tc.version, tc.install_command);
        add(&mut hasher, "toolchain", entry.as_bytes());
    }
    for name in PROJECT_FILES {
        add_file(&mut hasher, &root.join(name));
    }
    for dir in root.ancestors() {
        let member = dir != root
            && (dir.join("pnpm-workspace.yaml").exists()
                || package_json(dir).is_some_and(|p| p.get("workspaces").is_some()));
        if member {
            return None;
        }
        for name in INHERITED_FILES {
            add_file(&mut hasher, &dir.join(name));
        }
    }
    if let Some(home) = std::env::home_dir() {
        for name in INHERITED_FILES {
            add_file(&mut hasher, &home.join(name));
        }
    }
    for name in ENV {
        if let Ok(value) = std::env::var(name) {
            add(&mut hasher, name, value.as_bytes());
        }
    }
    Some(hasher)
}

/// Whether every package the manifest asks for is there. Optional and peer
/// dependencies may be left out on purpose.
fn declared_packages_present(root: &Path) -> bool {
    if root.join(".pnp.cjs").is_file() || root.join(".pnp.js").is_file() {
        return true;
    }
    let Some(manifest) = package_json(root) else {
        return false;
    };
    ["dependencies", "devDependencies"]
        .iter()
        .filter_map(|k| manifest.get(k).and_then(|v| v.as_object()))
        .flat_map(|deps| deps.keys())
        .all(|name| {
            root.join("node_modules")
                .join(name)
                .join("package.json")
                .is_file()
        })
}

/// `inputs` plus the state of what was installed. A directory's mtime changes
/// when a package is added to or removed from it.
fn fingerprint(root: &Path, toolchains: &[DetectedToolchain]) -> Option<String> {
    let mut hasher = inputs(root, toolchains)?;
    if !declared_packages_present(root) {
        return None;
    }
    let mut installed = false;
    for name in [
        "node_modules",
        "node_modules/.bin",
        "node_modules/.package-lock.json",
        "node_modules/.modules.yaml",
        "node_modules/.yarn-state.yml",
        ".pnp.cjs",
        ".pnp.js",
    ] {
        if let Ok(modified) = fs::metadata(root.join(name)).and_then(|m| m.modified()) {
            installed |= name == "node_modules" || name.starts_with(".pnp");
            add(&mut hasher, name, format!("{modified:?}").as_bytes());
        }
    }
    installed.then(|| hasher.finish_hex())
}

/// Whether a successful install of this project can be remembered.
#[must_use]
pub fn install_is_trackable(root: &Path, toolchains: &[DetectedToolchain]) -> bool {
    inputs(root, toolchains).is_some()
}

/// Whether nothing an install reads or wrote has changed since the recorded one.
#[must_use]
pub fn install_is_current(root: &Path, toolchains: &[DetectedToolchain]) -> bool {
    let path = stamp_path(root);
    let fresh = fs::metadata(&path)
        .and_then(|m| m.modified())
        .is_ok_and(|t| {
            SystemTime::now()
                .duration_since(t)
                .is_ok_and(|age| age < MAX_AGE)
        });
    fresh
        && fs::read_to_string(&path)
            .is_ok_and(|saved| fingerprint(root, toolchains).as_deref() == Some(saved.as_str()))
}

/// Call before installing, so a half-finished install is not taken as current.
pub fn forget_install(root: &Path) {
    let _ = fs::remove_file(stamp_path(root));
}

/// Call after an install that succeeded. Best effort: without a stamp the next
/// command installs again.
pub fn record_install(root: &Path, toolchains: &[DetectedToolchain]) {
    if let Some(hash) = fingerprint(root, toolchains) {
        let _ = fs::create_dir_all(root.join(".appz"));
        let _ = fs::write(stamp_path(root), hash);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"{"dependencies":{"a":"1.0.0"},"devDependencies":{"@s/b":"1.0.0"}}"#;

    fn project(manifest: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("package.json"), manifest).unwrap();
        for name in ["a", "@s/b"] {
            let package = dir.path().join("node_modules").join(name);
            fs::create_dir_all(&package).unwrap();
            fs::write(package.join("package.json"), "{}").unwrap();
        }
        dir
    }

    fn toolchain(slug: &'static str, install: Option<&str>) -> DetectedToolchain {
        DetectedToolchain {
            name: "t",
            slug,
            mise_plugin: slug,
            version: "lts".into(),
            version_files: &[],
            frameworks: Vec::new(),
            build_command: None,
            install_command: install.map(String::from),
            dev_command: None,
            test_command: None,
            lint_command: None,
            format_command: None,
            format_tool: None,
            output_directory: None,
            env_prefix: None,
        }
    }

    fn node() -> Vec<DetectedToolchain> {
        vec![toolchain("node", None)]
    }

    fn recorded(manifest: &str) -> tempfile::TempDir {
        let dir = project(manifest);
        record_install(dir.path(), &node());
        dir
    }

    #[test]
    fn current_only_after_a_recorded_install() {
        let dir = project(MANIFEST);
        assert!(!install_is_current(dir.path(), &node()));
        record_install(dir.path(), &node());
        assert!(install_is_current(dir.path(), &node()));
    }

    #[test]
    fn source_edits_keep_it_current() {
        let dir = recorded(MANIFEST);
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.js"), "1").unwrap();
        assert!(install_is_current(dir.path(), &node()));
    }

    #[test]
    fn any_changed_input_reinstalls() {
        for name in [
            "package.json",
            "package-lock.json",
            "pnpm-lock.yaml",
            "yarn.lock",
            "bun.lock",
            ".npmrc",
            ".nvmrc",
            "mise.toml",
        ] {
            let dir = recorded(MANIFEST);
            // Still valid, so the content and not a parse failure is what counts.
            let changed = match name {
                "package.json" => r#"{"dependencies":{"a":"2.0.0"}}"#,
                _ => "# changed",
            };
            fs::write(dir.path().join(name), changed).unwrap();
            assert!(!install_is_current(dir.path(), &node()), "{name}");
        }
    }

    #[test]
    fn a_changed_toolchain_version_reinstalls() {
        let dir = recorded(MANIFEST);
        let mut changed = node();
        changed[0].version = "22".into();
        assert!(!install_is_current(dir.path(), &changed));
    }

    #[test]
    fn removed_dependencies_reinstall() {
        for gone in ["node_modules", "node_modules/a", "node_modules/@s/b"] {
            let dir = recorded(MANIFEST);
            fs::remove_dir_all(dir.path().join(gone)).unwrap();
            assert!(!install_is_current(dir.path(), &node()), "{gone}");
        }
        // Gutted, with the directory left in place.
        let dir = recorded(MANIFEST);
        fs::remove_file(dir.path().join("node_modules/a/package.json")).unwrap();
        assert!(!install_is_current(dir.path(), &node()));
    }

    #[test]
    fn a_removed_transitive_package_reinstalls() {
        let dir = project(MANIFEST);
        let transitive = dir.path().join("node_modules/transitive");
        fs::create_dir_all(&transitive).unwrap();
        record_install(dir.path(), &node());
        // Coarse filesystem clocks must still see the directory change.
        std::thread::sleep(Duration::from_millis(50));
        fs::remove_dir_all(transitive).unwrap();
        assert!(!install_is_current(dir.path(), &node()));
    }

    #[test]
    fn a_missing_declared_package_is_never_recorded() {
        let dir = recorded(r#"{"dependencies":{"not-there":"1.0.0"}}"#);
        assert!(!stamp_path(dir.path()).exists());
    }

    #[test]
    fn absent_optional_packages_are_allowed() {
        let dir = recorded(r#"{"optionalDependencies":{"other-os":"1.0.0"}}"#);
        assert!(install_is_current(dir.path(), &node()));
    }

    #[test]
    fn an_old_stamp_reinstalls() {
        let dir = recorded(MANIFEST);
        fs::File::options()
            .write(true)
            .open(stamp_path(dir.path()))
            .unwrap()
            .set_modified(SystemTime::now() - MAX_AGE - Duration::from_secs(1))
            .unwrap();
        assert!(!install_is_current(dir.path(), &node()));
    }

    #[test]
    fn projects_that_read_other_files_are_never_current() {
        for manifest in [
            r#"{"scripts":{"postinstall":"prisma generate"}}"#,
            r#"{"scripts":{"prepare":"x"}}"#,
            r#"{"workspaces":["packages/*"]}"#,
            r#"{"pnpm":{"patchedDependencies":{}}}"#,
            r#"{"dependencies":{"a":"file:../a"}}"#,
            r#"{"devDependencies":{"a":"workspace:*"}}"#,
            r#"{"dependencies":{"a":"../a"}}"#,
            "not json",
        ] {
            let dir = recorded(manifest);
            assert!(!install_is_trackable(dir.path(), &node()), "{manifest}");
            assert!(!install_is_current(dir.path(), &node()), "{manifest}");
        }
    }

    #[test]
    fn other_toolchains_and_custom_installs_are_never_current() {
        for extra in [
            toolchain("rust", None),
            toolchain("python", Some("pip install -r requirements.txt")),
            toolchain("nextjs", Some("npm ci && ./gen.sh")),
        ] {
            let dir = project(MANIFEST);
            let mut all = node();
            all.push(extra);
            assert!(!install_is_trackable(dir.path(), &all));
        }
    }

    #[test]
    fn a_native_addon_or_workspace_is_never_current() {
        for name in ["binding.gyp", "pnpm-workspace.yaml"] {
            let dir = project(MANIFEST);
            fs::write(dir.path().join(name), "").unwrap();
            assert!(!install_is_trackable(dir.path(), &node()), "{name}");
        }
        let parent = project(r#"{"workspaces":["app"]}"#);
        let app = parent.path().join("app");
        fs::create_dir_all(app.join("node_modules")).unwrap();
        fs::write(app.join("package.json"), MANIFEST).unwrap();
        assert!(!install_is_trackable(&app, &node()));
    }

    #[test]
    fn only_the_generated_install_task_is_trackable() {
        let dir = project(MANIFEST);
        let task = |body: &str| {
            fs::write(
                dir.path().join("mise.toml"),
                format!("[tasks.install]\n{body}"),
            )
            .unwrap();
            install_is_trackable(dir.path(), &node())
        };
        assert!(task("run = [\"npm install\"]\nsources = [\"**/*\"]"));
        assert!(task("run = \"pnpm install\""));
        assert!(!task("run = \"npm install && ./gen.sh\""));
        assert!(!task("run = \"npm install\"\ndepends = [\"gen\"]"));
    }
}
