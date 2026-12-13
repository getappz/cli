//! `projects.ensureScratch`, `projects.createNew` and `projects.createFromThread`: projects
//! in folders under the T3 home, and the folder each new "No project" thread gets in scratch.

use super::git_vcs::git_cmd;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};
use unicode_normalization::UnicodeNormalization;

const ICON_BACKGROUNDS: [&str; 15] = [
    "#dc2626", "#ea580c", "#d97706", "#16a34a", "#059669", "#0d9488", "#0891b2", "#0284c7",
    "#2563eb", "#4f46e5", "#7c3aed", "#9333ea", "#c026d3", "#db2777", "#e11d48",
];
const NO_SCRATCH_PROJECT: &str = "Failed to create the project for threads without a project.";
const NO_FOLDER: &str = "Failed to create the project folder.";
const NO_THREAD_FOLDER: &str = "Failed to create the folder for threads without a project.";
const NOT_OWN_FOLDER: &str = "Only a No project thread with its own folder can become a project.";

/// The folder of the built-in "No project" project.
pub(crate) fn scratch_root(dir: &Path) -> Option<PathBuf> {
    dir.parent().map(|home| home.join("scratch"))
}

/// Whether two paths name the same folder.
pub(crate) fn same_folder(left: &Path, right: &Path) -> bool {
    let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    real(left) == real(right)
}

fn open_state(dir: &Path) -> Result<Connection, String> {
    let db =
        Connection::open_with_flags(dir.join("statev2.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| error.to_string())?;
    db.busy_timeout(std::time::Duration::from_secs(5))
        .map_err(|error| error.to_string())?;
    Ok(db)
}

pub(super) fn project_at(dir: &Path, root: &Path) -> Result<Option<String>, String> {
    let db = open_state(dir)?;
    let projects = crate::project_cli::shell_projects(&db).map_err(|error| error.to_string())?;
    Ok(projects
        .iter()
        .find(|project| {
            project["workspaceRoot"]
                .as_str()
                .is_some_and(|other| same_folder(Path::new(other), root))
        })
        .and_then(|project| project["id"].as_str().map(str::to_owned)))
}

/// The scratch root, refused when the T3 home is inside a Git checkout.
fn usable_scratch_root(dir: &Path) -> Result<PathBuf, String> {
    let (Some(home), Some(root)) = (dir.parent(), scratch_root(dir)) else {
        return Err("Threads without a project are not available on this environment.".into());
    };
    // Scratch inside a checkout would inherit its Git status and checkpoints.
    if let Ok((0, out, _)) = git_cmd(home, &["rev-parse", "--show-toplevel"]) {
        let repository: PathBuf = Path::new(out.trim()).components().collect();
        let repository = repository.display();
        return Err(format!(
            "Threads without a project are off because the T3 home {} is inside the Git repository {repository}. If that repository was created by mistake, move {repository}/.git out of the way; otherwise point T3CODE_HOME (or --base-dir) at a folder outside it. Then restart T3 Code.",
            home.display()
        ));
    }
    Ok(root)
}

pub(super) fn ensure_scratch(dir: &Path) -> Result<Value, String> {
    let root = usable_scratch_root(dir)?;
    fs::create_dir_all(&root).map_err(|_| NO_THREAD_FOLDER)?;
    if let Some(id) = project_at(dir, &root)? {
        return Ok(json!({"projectId":id}));
    }
    let id = uuid::Uuid::new_v4().to_string();
    let create = json!({"type":"project.create","commandId":format!("scratch-project:{id}"),
        "projectId":id,"title":"No project","workspaceRoot":root});
    if crate::project_cli::mutate_request(dir, &create).is_err() {
        // Another request may have registered it first.
        return project_at(dir, &root)?
            .map(|id| json!({"projectId":id}))
            .ok_or_else(|| NO_SCRATCH_PROJECT.into());
    }
    // Set only at creation, so a user's own icon is never overwritten.
    let icon = json!({"type":"project.update","commandId":format!("scratch-project-icon:{id}"),
        "projectId":id,"projectIcon":{"kind":"lucide","name":"message-square-dashed","color":"gray"}});
    crate::project_cli::mutate_request(dir, &icon).map_err(|_| NO_SCRATCH_PROJECT)?;
    Ok(json!({"projectId":id}))
}

/// Whether a project rooted at `root` is "No project", in a T3 home that allows its folders.
pub(crate) fn is_scratch_project(dir: &Path, root: &Path) -> bool {
    scratch_root(dir).is_some_and(|scratch| same_folder(root, &scratch))
        && usable_scratch_root(dir).is_ok()
}

/// Node's `folderForThread`: claims a folder of its own for a new "No project" thread, named by
/// the date, the first words of its opening text and the end of its id.
pub(crate) fn claim_thread_folder(
    root: &Path,
    thread: &str,
    text: &str,
    date: &str,
) -> Result<PathBuf, String> {
    fs::create_dir_all(root).map_err(|_| NO_THREAD_FOLDER)?;
    let folded = fold_latin(text).to_lowercase();
    let mut words = slug_words(&folded).take(5).collect::<Vec<_>>().join("-");
    words.truncate(48);
    let words = words.trim_end_matches('-');
    let thread = thread.to_lowercase();
    let id: String = slug_words(&thread).collect();
    let name = |id: &str| {
        let parts = [date, words, id];
        parts
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-")
    };
    let full = name(&id);
    let short = name(&id[id.len().saturating_sub(8)..]);
    let random =
        std::iter::repeat_with(|| format!("{full}-{}", &uuid::Uuid::new_v4().to_string()[..8]));
    for candidate in [short, full.clone()].into_iter().chain(random) {
        let folder = root.join(candidate);
        // Creating without parents claims the name; a taken one moves on.
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => break,
        }
    }
    Err(NO_THREAD_FOLDER.into())
}

/// The runs of ASCII letters and digits in lowercased text.
fn slug_words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_ascii_lowercase() && !c.is_ascii_digit())
        .filter(|word| !word.is_empty())
}

/// Node's `foldLatinDiacritics`.
fn fold_latin(text: &str) -> String {
    text.chars()
        // Latin letters that decomposition leaves whole.
        .map(|letter| match letter {
            'Ŀ' => "L".into(),
            'ŀ' => "l".into(),
            'ŉ' => "n".into(),
            'Đ' | 'Ð' => "D".into(),
            'đ' | 'ð' => "d".into(),
            'ß' => "ss".into(),
            'ẞ' => "SS".into(),
            'Ł' => "L".into(),
            'ł' => "l".into(),
            'Ø' => "O".into(),
            'ø' => "o".into(),
            'Æ' => "AE".into(),
            'æ' => "ae".into(),
            'Œ' => "OE".into(),
            'œ' => "oe".into(),
            'Þ' => "TH".into(),
            'þ' => "th".into(),
            'Ħ' => "H".into(),
            'ħ' => "h".into(),
            'ı' => "i".into(),
            'ĸ' => "q".into(),
            'Ŋ' => "N".into(),
            'ŋ' => "n".into(),
            'Ŧ' => "T".into(),
            'ŧ' => "t".into(),
            other => other.to_string(),
        })
        .collect::<String>()
        .nfkd()
        .filter(|mark| !('\u{300}'..='\u{36f}').contains(mark))
        .collect()
}

/// Node's `newProjectFolderName`.
fn folder_name(name: &str) -> String {
    let folded = fold_latin(name).to_lowercase();
    let mut slug = slug_words(&folded).collect::<Vec<_>>().join("-");
    slug.truncate(64);
    let slug = slug.trim_end_matches('-');
    let reserved = matches!(slug, "con" | "prn" | "aux" | "nul")
        || slug
            .strip_prefix("com")
            .or_else(|| slug.strip_prefix("lpt"))
            .is_some_and(|n| matches!(n.as_bytes(), [b'1'..=b'9']));
    match slug {
        "" => "project".into(),
        slug if reserved => format!("{slug}-project"),
        slug => slug.into(),
    }
}

fn icon_svg(name: &str) -> String {
    let mut initials = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(2)
        .filter_map(|word| word.chars().next())
        .collect::<String>()
        .to_uppercase();
    if initials.is_empty() {
        initials = name.trim().chars().take(1).collect();
    }
    let hash = name.chars().fold(0u32, |hash, c| {
        hash.wrapping_mul(31).wrapping_add(u32::from(c))
    });
    let background = ICON_BACKGROUNDS[hash as usize % ICON_BACKGROUNDS.len()];
    let size = if initials.encode_utf16().count() > 1 {
        26
    } else {
        32
    };
    let initials = initials
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">\n  <rect width=\"64\" height=\"64\" rx=\"14\" fill=\"{background}\"/>\n  <text x=\"32\" y=\"32\" dy=\"0.35em\" text-anchor=\"middle\" font-family=\"ui-sans-serif, system-ui, -apple-system, sans-serif\" font-size=\"{size}\" font-weight=\"600\" fill=\"#ffffff\">{initials}</text>\n</svg>\n"
    )
}

/// Makes the repository and its first commit. The commit's failure is reported, not fatal.
fn scaffold(folder: &Path, name: &str) -> Result<Option<String>, String> {
    let git = |args: &[&str]| {
        git_cmd(folder, args).map_err(|error| {
            if error.starts_with("Failed to spawn git") {
                "Git isn't installed on this machine. Install Git to create a project.".to_owned()
            } else {
                NO_FOLDER.to_owned()
            }
        })
    };
    let required = |args: &[&str]| match git(args)? {
        (0, ..) => Ok(()),
        _ => Err(NO_FOLDER.to_owned()),
    };
    let (_, configured, _) = git(&["config", "--get", "init.defaultBranch"])?;
    let branch = Some(configured.trim())
        .filter(|branch| !branch.is_empty())
        .unwrap_or("main");
    required(&["init", &format!("--initial-branch={branch}")])?;
    let readme = format!(
        "<img src=\"assets/icon.svg\" width=\"64\" height=\"64\" alt=\"\">\n\n# {name}\n\nCreated in [T3 Code](https://t3.codes).\n"
    );
    fs::write(folder.join("README.md"), readme)
        .and_then(|()| fs::create_dir(folder.join("assets")))
        .and_then(|()| fs::write(folder.join("assets/icon.svg"), icon_svg(name)))
        .map_err(|_| NO_FOLDER)?;
    // Named and forced, so global ignore rules cannot drop them.
    required(&[
        "-c",
        "core.safecrlf=false",
        "add",
        "--force",
        "--",
        "README.md",
        "assets/icon.svg",
    ])?;
    let (code, _, stderr) = git(&["commit", "--message", "Initial commit"])?;
    if code == 0 {
        return Ok(None);
    }
    let unknown = ["identity unknown", "tell me who you are", "was given"];
    let lower = stderr.to_lowercase();
    Ok(Some(if unknown.iter().any(|text| lower.contains(text)) {
        "Git has no name or email on this machine. Set user.name and user.email, then commit."
            .into()
    } else {
        stderr
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("Git could not make the first commit.")
            .to_owned()
    }))
}

fn claim_folder(root: &Path, name: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(root).map_err(|_| NO_FOLDER)?;
    let slug = folder_name(name);
    for attempt in 1..=100 {
        let folder = root.join(if attempt == 1 {
            slug.clone()
        } else {
            format!("{slug}-{attempt}")
        });
        // Making the folder claims its name against a racing request.
        match fs::create_dir(&folder) {
            Ok(()) => return Ok(folder),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => break,
        }
    }
    Err(NO_FOLDER.into())
}

/// A new repository named after `name`, registered as a project.
pub(crate) fn create_named(
    dir: &Path,
    name: &str,
    scripts: Option<&Value>,
) -> Result<Value, String> {
    let home = dir.parent().ok_or(NO_FOLDER)?;
    let folder = claim_folder(&home.join("projects"), name)?;
    let remove = || {
        let _ = fs::remove_dir_all(&folder);
    };
    let commit_error = scaffold(&folder, name).inspect_err(|_| remove())?;
    let id = uuid::Uuid::new_v4().to_string();
    let mut request = json!({"type":"project.create","commandId":format!("named-project:{id}"),
        "projectId":id,"title":name,"workspaceRoot":folder});
    if let Some(scripts) = scripts {
        request["scripts"] = scripts.clone();
    }
    if crate::project_cli::mutate_request(dir, &request).is_err() {
        // Keep a folder that a project owns despite the failure.
        if matches!(project_at(dir, &folder), Ok(None)) {
            remove();
        }
        return Err("Failed to create the project.".into());
    }
    let mut created = json!({"projectId":id,"workspaceRoot":folder});
    if let Some(error) = commit_error {
        created["commitError"] = error.into();
    }
    Ok(created)
}

/// Node's `normalizeProjectPathForComparison`.
fn folder_key(path: &str) -> String {
    let path = path.trim();
    let drive = matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    let mut key = path.trim_end_matches(['/', '\\']);
    if key.is_empty() {
        key = path;
    }
    if drive || path.starts_with("\\\\") {
        key.replace('/', "\\").to_lowercase()
    } else {
        key.to_owned()
    }
}

/// Turns a No project thread's folder into a project, in place, and moves every No project
/// thread working in that folder into it. Running it again finishes a partial move.
fn create_from_thread(dir: &Path, thread_id: &str) -> Result<Value, String> {
    const UNREAD: &str = "Could not read the thread.";
    const UNLISTED: &str = "Could not read the threads in this folder.";
    const NOT_CREATED: &str = "Could not create the project.";
    let db = open_state(dir)?;
    let thread: Value = db
        .query_row(
            "SELECT payload_json FROM orchestration_v2_projection_threads
             WHERE thread_id=?1 AND deleted_at IS NULL",
            [thread_id],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|_| UNREAD)?
        .ok_or("Thread not found.")
        .and_then(|payload| serde_json::from_str(&payload).map_err(|_| UNREAD))?;
    let projects = crate::project_cli::shell_projects(&db)
        .map_err(|_| "Could not read the thread's project.")?;
    let root_of = |id: &Value| {
        projects
            .iter()
            .find(|project| project["id"] == *id)
            .and_then(|project| project["workspaceRoot"].as_str())
    };
    let scratch = usable_scratch_root(dir).map_err(|_| NOT_OWN_FOLDER)?;
    let is_scratch =
        |id: &Value| root_of(id).is_some_and(|root| same_folder(Path::new(root), &scratch));
    let current = root_of(&thread["projectId"]);
    let folder = thread["worktreePath"]
        .as_str()
        .or(current)
        .ok_or(NOT_OWN_FOLDER)?;
    let from_scratch = is_scratch(&thread["projectId"]);
    // A thread already rooted at its folder is a partial earlier promotion; finish it.
    if !(from_scratch || current == Some(folder))
        || !Path::new(folder)
            .parent()
            .is_some_and(|parent| same_folder(parent, &scratch))
    {
        return Err(NOT_OWN_FOLDER.into());
    }

    let title = thread["title"].as_str().unwrap_or_default().to_owned();
    let mut moving = Vec::new();
    if from_scratch {
        moving.push((thread_id.to_owned(), title.clone()));
    }
    let mut query = db
        .prepare(
            "SELECT thread_id,project_id,title,json_extract(payload_json,'$.worktreePath')
             FROM orchestration_v2_projection_threads
             WHERE deleted_at IS NULL AND thread_id<>?1
               AND json_extract(payload_json,'$.worktreePath') IS NOT NULL
             ORDER BY updated_at,thread_id",
        )
        .map_err(|_| UNLISTED)?;
    let others = query
        .query_map([thread_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .map_err(|_| UNLISTED)?;
    let key = folder_key(folder);
    for other in others {
        let (id, project, name, path) = other.map_err(|_| UNLISTED)?;
        if folder_key(&path) == key && is_scratch(&project.into()) {
            moving.push((id, name));
        }
    }
    // Refused before the project exists, which cannot be undone.
    for (id, name) in &moving {
        if crate::provider_jobs::unfinished_work(&db, id)
            .map_err(|_| format!("Could not read \"{name}\"."))?
        {
            return Err(format!(
                "\"{name}\" is still working. Finish or stop it first."
            ));
        }
    }

    let project_id = match project_at(dir, Path::new(folder))? {
        Some(id) => id,
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            let create = json!({"type":"project.create",
                "commandId":format!("scratch-promotion-project:{id}"),
                "projectId":id,"title":title,"workspaceRoot":folder});
            if crate::project_cli::mutate_request(dir, &create).is_ok() {
                id
            } else {
                // Another request may have registered it first.
                project_at(dir, Path::new(folder))?.ok_or(NOT_CREATED)?
            }
        }
    };
    crate::provider_jobs::adopt_folder(dir, &moving, &project_id)?;
    Ok(json!({"projectId":project_id}))
}

pub(crate) fn handle(dir: &Path, tag: &str, payload: &Value) -> Result<Value, String> {
    if tag == "projects.ensureScratch" {
        return ensure_scratch(dir);
    }
    if tag == "projects.createFromThread" {
        let thread = payload["threadId"]
            .as_str()
            .filter(|id| !id.trim().is_empty())
            .ok_or("Invalid thread identifier.")?;
        return create_from_thread(dir, thread);
    }
    let name = payload["name"]
        .as_str()
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.encode_utf16().count() <= 200)
        .ok_or("Invalid project name.")?;
    create_named(dir, name, None)
}

#[cfg(test)]
mod tests {
    use super::{claim_thread_folder, folder_key, folder_name};

    #[test]
    fn folder_keys_match_node() {
        assert_eq!(folder_key("C:/Work/App/"), folder_key("c:\\work\\app"));
        assert_eq!(folder_key("/work/app/"), "/work/app");
        assert_ne!(folder_key("/work/App"), folder_key("/work/app"));
        assert_eq!(folder_key("/"), "/");
    }

    #[test]
    fn a_thread_folder_is_named_as_node_names_it() {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().join("scratch");
        let claim = |thread, text| {
            let folder = claim_thread_folder(&root, thread, text, "2026-01-02").unwrap();
            assert!(folder.is_dir());
            folder.file_name().unwrap().to_string_lossy().into_owned()
        };
        let text = "Fix the \u{141}ogin page, please: and then";
        assert_eq!(
            claim("one-same-suffix", text),
            "2026-01-02-fix-the-login-page-please-mesuffix"
        );
        // The short id is taken, so the whole one is used.
        assert_eq!(
            claim("two-same-suffix", text),
            "2026-01-02-fix-the-login-page-please-twosamesuffix"
        );
        assert_eq!(claim("wordless-thread", "!!!"), "2026-01-02-ssthread");
    }

    #[test]
    fn folder_names_match_node() {
        for (name, folder) in [
            ("My Cool App!", "my-cool-app"),
            ("Ünïcode Straße", "unicode-strasse"),
            ("  --  ", "project"),
            ("CON", "con-project"),
            ("com10", "com10"),
            ("日本語", "project"),
        ] {
            assert_eq!(folder_name(name), folder, "{name}");
        }
        assert_eq!(
            folder_name(&format!("{} b", "a".repeat(63))),
            "a".repeat(63)
        );
    }
}
