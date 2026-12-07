use crate::skills;
use std::path::Path;

const USAGE: &str = "Usage: t3 skills [--base-dir <dir>] <command>\n\n  list\n  show <name>\n  add <folder>\n  add <https-git-url> [--ref <ref>] [--path <path>]\n  remove <name>";

fn terminal_text(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

pub(crate) fn run(state: &Path, args: &[String]) -> Result<(), String> {
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["--help" | "-h"] => println!("{USAGE}"),
        ["list"] => {
            for skill in skills::catalog(state, None, usize::MAX)? {
                println!("{}\t{}", skill.name, terminal_text(&skill.description));
            }
        }
        ["show", name] => {
            let (skill, source) = skills::show(state, name)?;
            print!("{}", terminal_text(&skill.instructions));
            if !skill.files.is_empty() {
                println!("\nFiles:");
                for file in skill.files {
                    println!("  {file}");
                }
            }
            match source {
                Some(skills::Source::Folder { path }) => {
                    println!("\nSource: {}", terminal_text(&path.to_string_lossy()));
                }
                Some(skills::Source::Git {
                    url,
                    reference,
                    path,
                    commit,
                }) => {
                    println!(
                        "\nSource: {}\nRef: {}\nCommit: {}",
                        terminal_text(&url),
                        terminal_text(&reference),
                        terminal_text(&commit),
                    );
                    if let Some(path) = path {
                        println!("Path: {}", terminal_text(&path));
                    }
                }
                None => {}
            }
        }
        ["add", source, options @ ..] => {
            let name = if source.contains("://") {
                let mut reference = None;
                let mut path = None;
                let mut options = options.chunks_exact(2);
                for option in &mut options {
                    match option {
                        ["--ref", value] if reference.is_none() => reference = Some(*value),
                        ["--path", value] if path.is_none() => path = Some(*value),
                        _ => return Err(USAGE.into()),
                    }
                }
                if !options.remainder().is_empty() {
                    return Err(USAGE.into());
                }
                skills::add_git(state, source, reference, path)?
            } else {
                if !options.is_empty() {
                    return Err(USAGE.into());
                }
                skills::add_folder(state, Path::new(source))?
            };
            println!("Installed {name}");
        }
        ["remove", name] => {
            skills::remove(state, name)?;
            println!("Removed {name}");
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}
