use std::{
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
    process::ExitCode,
    time::{Duration, SystemTime},
};

use clap::{Arg, ArgAction, Command, builder::PathBufValueParser};
use serde::Serialize;

const MIB: u64 = 1024 * 1024;
const IDLE: Duration = Duration::from_secs(14 * 86_400);
const LIMIT: usize = 50;
const ARTIFACTS: &[(&[&str], &[&str])] = &[
    (&["Cargo.toml"], &["target"]),
    (
        &["package.json"],
        &[
            "node_modules",
            ".next",
            ".nuxt",
            ".turbo",
            ".svelte-kit",
            ".vite",
            ".astro",
            ".expo",
        ],
    ),
    (
        &["pyproject.toml", "requirements.txt", "setup.py"],
        &[
            ".venv",
            "__pycache__",
            ".pytest_cache",
            ".mypy_cache",
            ".ruff_cache",
        ],
    ),
    (&["build.gradle", "build.gradle.kts"], &[".gradle"]),
    (&["Package.swift"], &[".build"]),
    (&["pubspec.yaml"], &[".dart_tool"]),
    (&["project.godot"], &[".godot"]),
    (
        &["ProjectSettings/ProjectVersion.txt"],
        &["Library", "Temp"],
    ),
];

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Checkup {
    artifacts: Vec<Finding>,
    idle_projects: Vec<Finding>,
    large_files: Vec<Finding>,
    incomplete: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Finding {
    path: PathBuf,
    size_bytes: u64,
    reason: String,
}

pub(crate) fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "clean" {
        return None;
    }
    let command = Command::new("t3 clean")
        .about("Preview workspace build artifacts, idle agent projects, and large files.")
        .arg(
            Arg::new("path")
                .value_name("PATH")
                .default_value(".")
                .value_parser(PathBufValueParser::new()),
        )
        .arg(
            Arg::new("checkup")
                .long("checkup")
                .help("Run a read-only storage checkup (default)")
                .action(ArgAction::SetTrue),
        )
        .arg(Arg::new("json").long("json").action(ArgAction::SetTrue));
    let matches = match command.try_get_matches_from(args) {
        Ok(matches) => matches,
        Err(error) => {
            let _ = error.print();
            return Some(ExitCode::from(error.exit_code() as u8));
        }
    };
    let root = matches.get_one::<PathBuf>("path").expect("default path");
    let result = checkup(root, SystemTime::now()).and_then(|report| {
        if matches.get_flag("json") {
            println!("{}", serde_json::to_string(&report)?);
        } else {
            for (label, entries) in [
                ("Build artifacts", &report.artifacts),
                ("Idle agent projects", &report.idle_projects),
                ("Large files", &report.large_files),
            ] {
                println!("{label} ({})", entries.len());
                for item in entries {
                    println!(
                        "  {:>10}  {}  {}",
                        size(item.size_bytes),
                        item.path.display(),
                        item.reason
                    );
                }
            }
            if report.incomplete > 0 {
                println!("Could not finish inspecting {} path(s).", report.incomplete);
            }
        }
        Ok(())
    });
    Some(match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("t3 clean: {error}");
            ExitCode::FAILURE
        }
    })
}

fn size(bytes: u64) -> String {
    if bytes < MIB {
        format!("{bytes} B")
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

fn walker(root: &Path) -> ignore::WalkBuilder {
    let mut walk = ignore::WalkBuilder::new(root);
    walk.standard_filters(false)
        .follow_links(false)
        .same_file_system(true)
        .filter_entry(|entry| {
            entry.depth() == 0 || (!linked(entry.path()) && !recovery_dir(entry.file_name()))
        });
    walk
}

fn linked(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.is_symlink()
}

fn recovery_dir(name: &std::ffi::OsStr) -> bool {
    [".agentflare-clean-trash", ".trash"]
        .iter()
        .any(|dir| name.eq_ignore_ascii_case(dir))
}

fn artifact_marker(path: &Path) -> Option<&'static str> {
    let (parent, name) = (path.parent()?, path.file_name()?.to_str()?);
    ARTIFACTS.iter().find_map(|(markers, dirs)| {
        if !dirs.contains(&name) {
            return None;
        }
        markers
            .iter()
            .copied()
            .find(|marker| parent.join(marker).is_file())
    })
}

fn project_marker(path: &Path) -> Option<&'static str> {
    let agent = [
        "AGENTS.md",
        "CLAUDE.md",
        ".agents",
        ".claude",
        ".cursor",
        ".opencode",
        ".windsurf",
    ]
    .into_iter()
    .find(|name| fs::symlink_metadata(path.join(name)).is_ok())?;
    let project = ARTIFACTS
        .iter()
        .flat_map(|(markers, _)| markers.iter().copied())
        .chain([
            "go.mod",
            "pom.xml",
            "composer.json",
            "CMakeLists.txt",
            "Gemfile",
        ])
        .any(|marker| path.join(marker).is_file());
    project.then_some(agent)
}

fn stats(path: &Path) -> io::Result<Option<(u64, SystemTime)>> {
    let mut bytes = 0_u64;
    let mut newest = SystemTime::UNIX_EPOCH;
    for entry in walker(path).build() {
        let entry = entry.map_err(io::Error::other)?;
        if entry.file_name().eq_ignore_ascii_case(".git") {
            return Ok(None);
        }
        let meta = entry.metadata().map_err(io::Error::other)?;
        newest = newest.max(meta.modified()?);
        if meta.is_file() {
            bytes = bytes.saturating_add(meta.len());
        }
    }
    Ok(Some((bytes, newest)))
}

fn record(entries: &mut Vec<Finding>, item: Finding) {
    let key = |item: &Finding| std::cmp::Reverse(item.size_bytes);
    let position =
        entries.partition_point(|entry| (key(entry), &entry.path) < (key(&item), &item.path));
    if position < LIMIT {
        entries.insert(position, item);
        entries.truncate(LIMIT);
    }
}

fn checkup(root: &Path, now: SystemTime) -> io::Result<Checkup> {
    let scan_root = root.canonicalize()?;
    if !scan_root.is_dir()
        || scan_root.parent().is_none()
        || std::env::home_dir()
            .and_then(|home| home.canonicalize().ok())
            .as_ref()
            == Some(&scan_root)
    {
        return Err(io::Error::other(
            "pass a workspace directory below your home or filesystem root",
        ));
    }
    let mut result = Checkup::default();
    let outside_git = !scan_root
        .ancestors()
        .any(|path| fs::symlink_metadata(path.join(".git")).is_ok());
    inspect(&scan_root, &scan_root, 1, outside_git, now, &mut result)?;
    Ok(result)
}

fn inspect(
    root: &Path,
    dir: &Path,
    depth: u8,
    outside_git: bool,
    now: SystemTime,
    result: &mut Checkup,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let Ok(entry) = entry else {
            result.incomplete += 1;
            continue;
        };
        if entry.file_name().eq_ignore_ascii_case(".git") || recovery_dir(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let relative = path.strip_prefix(root).expect("scan descends from root");
        let Ok(kind) = entry.file_type() else {
            result.incomplete += 1;
            continue;
        };
        if kind.is_dir() && !linked(&path) {
            let artifact = artifact_marker(&path);
            let agent = (outside_git && depth == 1)
                .then(|| project_marker(&path))
                .flatten();
            if artifact.is_some() || agent.is_some() {
                match stats(&path) {
                    Ok(Some((size_bytes, newest))) => {
                        let age = now.duration_since(newest).unwrap_or_default();
                        if let Some(marker) = artifact {
                            record(
                                &mut result.artifacts,
                                Finding {
                                    path: relative.into(),
                                    size_bytes,
                                    reason: marker.into(),
                                },
                            );
                            continue;
                        } else if let Some(marker) = agent.filter(|_| age >= IDLE) {
                            record(
                                &mut result.idle_projects,
                                Finding {
                                    path: relative.into(),
                                    size_bytes,
                                    reason: format!(
                                        "{marker}, no changes for {} days",
                                        age.as_secs() / 86_400
                                    ),
                                },
                            );
                        }
                    }
                    Ok(None) => (),
                    Err(_) => result.incomplete += 1,
                }
            }
            if depth < 6 && inspect(root, &path, depth + 1, outside_git, now, result).is_err() {
                result.incomplete += 1;
            }
        } else if kind.is_file() {
            match entry.metadata() {
                Ok(meta) if meta.len() >= 100 * MIB => record(
                    &mut result.large_files,
                    Finding {
                        path: relative.into(),
                        size_bytes: meta.len(),
                        reason: String::new(),
                    },
                ),
                Ok(_) => (),
                Err(_) => result.incomplete += 1,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkup_classifies_without_altering_files_or_listing_large_artifacts_twice() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path().join("experiment");
        fs::create_dir_all(project.join(".vite")).unwrap();
        fs::write(project.join("package.json"), "{}").unwrap();
        fs::write(project.join("AGENTS.md"), "agent instructions").unwrap();
        for path in [
            project.join(".vite/cache"),
            project.join("export"),
            root.path().join("target"),
        ] {
            fs::File::create(path).unwrap().set_len(100 * MIB).unwrap();
        }
        let now = SystemTime::now();
        let recent = checkup(root.path(), now).unwrap();
        assert!(recent.idle_projects.is_empty());
        assert_eq!(recent.artifacts[0].path, Path::new("experiment/.vite"));
        assert_eq!(recent.large_files.len(), 2);
        let later = now + IDLE + Duration::from_secs(60);
        assert_eq!(
            checkup(root.path(), later).unwrap().idle_projects[0].path,
            Path::new("experiment")
        );
        fs::create_dir(project.join(".git")).unwrap();
        assert!(
            checkup(root.path(), later)
                .unwrap()
                .idle_projects
                .is_empty()
        );
        assert!(project.join(".vite/cache").is_file());
    }
}
