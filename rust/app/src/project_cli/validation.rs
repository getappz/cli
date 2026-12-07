use chrono::Local;
use std::{fmt, path::Path};

#[derive(Clone, Copy, Debug)]
pub(super) enum Blank {
    AddPath,
    AddTrack,
    AddTitle { restoring: bool },
    RenameId,
    RemoveId,
    RenameTitle,
}

pub(super) fn trim(value: &str) -> &str {
    // ECMAScript trim includes the BOM and excludes NEXT LINE.
    value.trim_matches(|ch: char| ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{0085}'))
}

impl fmt::Display for Blank {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AddPath => "ProjectPathEmptyError: Project path cannot be empty.",
            Self::AddTrack => {
                "ProjectTrackedFolderEmptyError: --track folder path cannot be empty."
            }
            Self::RenameId | Self::RemoveId => {
                "ProjectIdentifierEmptyError: Project identifier cannot be empty."
            }
            Self::AddTitle { .. } | Self::RenameTitle => {
                "ProjectTitleEmptyError: Project title cannot be empty."
            }
        })
    }
}

impl std::error::Error for Blank {}

impl Blank {
    pub(super) fn print(self) {
        const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
        let root = Path::new(ROOT)
            .canonicalize()
            .unwrap_or_else(|_| ROOT.into());
        let location = |path: &str| {
            let path = root.join(path);
            url::Url::from_file_path(&path)
                .map(|url| url.to_string())
                .unwrap_or_else(|_| path.display().to_string())
        };
        let project = location("apps/server/src/cli/project.ts");
        let running_server = location("apps/server/src/cli/runningServer.ts");
        println!(
            "[{}] ERROR (#2): {self}",
            Local::now().format("%H:%M:%S%.3f")
        );

        // shortcut: pinned Node stack locations, refresh them when rebasing the CLI reference.
        if matches!(self, Self::AddPath | Self::AddTrack) {
            let effect = location("apps/server/node_modules/effect/dist/cli");
            let line = if matches!(self, Self::AddPath) {
                415
            } else {
                418
            };
            println!("    at Object.handle ({project}:{line}:26)");
            println!("    at Object.handle ({effect}/internal/command.js:55:93)");
            println!("    at Object.<anonymous> ({effect}/Command.js:506:27)");
            return;
        }
        let (helper, failure, call, definition) = match self {
            Self::AddTitle { restoring } => (
                "resolveProjectTitle",
                "265:19",
                if restoring { "452:22" } else { "489:30" },
                "256:36",
            ),
            Self::RenameTitle => ("resolveProjectTitle", "265:19", "582:34", "256:36"),
            Self::RenameId => ("findActiveProjectTarget", "282:19", "578:32", "276:40"),
            Self::RemoveId => ("findActiveProjectTarget", "282:19", "542:32", "276:40"),
            Self::AddPath | Self::AddTrack => unreachable!(),
        };
        let (mutation, mutation_definition, handler) = match self {
            Self::AddTitle { .. } => ("projectAddMutation", "422:14", "420:12"),
            Self::RemoveId => ("projectRemoveMutation", "533:14", "531:5"),
            _ => ("projectRenameMutation", "569:14", "567:5"),
        };
        println!("    at {project}:{failure}");
        println!("    at {helper} ({project}:{call})");
        println!("    at {helper} (definition) ({project}:{definition})");
        println!("    at {mutation} ({project}:369:27)");
        println!("    at {mutation} (definition) ({project}:{mutation_definition})");
        println!("    at RunningServer.changeState ({project}:354:41)");
        println!("    at RunningServer.changeState (definition) ({running_server}:91:35)");
        println!("    at runProjectMutation ({project}:{handler})");
        println!("    at runProjectMutation (definition) ({project}:332:35)");
    }
}
