use crate::policy_cli::{expand, state_directory};
use crate::project_scripts::ProjectDefaults;
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, params,
    types::Value as SqlValue,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsString,
    path::{Component, Path, PathBuf},
    process::ExitCode,
    time::SystemTime,
};
use uuid::Uuid;

mod deletion;
pub(crate) use deletion::thread as delete_thread;
use crate::provider_jobs::delete::Deleted;
mod fields;
mod folders;
mod migration_log;
mod validation;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Mutation {
    Add {
        root: PathBuf,
        title: Option<String>,
        track: Vec<PathBuf>,
    },
    Rename {
        identifier: String,
        title: String,
    },
    Remove {
        identifier: String,
        force: bool,
    },
}

fn normalized(path: &Path) -> Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => (),
            c => out.push(c.as_os_str()),
        }
    }
    Ok(out)
}
fn target_path(value: &str) -> Result<PathBuf> {
    let path = normalized(&expand(value))?;
    if path.is_dir() {
        Ok(path)
    } else {
        normalized(&expand(value.trim()))
    }
}
fn decode(args: &[OsString]) -> Result<(Option<String>, Mutation)> {
    let args: Vec<_> = args
        .iter()
        .map(|s| s.to_str().ok_or("Invalid command encoding."))
        .collect::<std::result::Result<_, _>>()?;
    let Some((&command, rest)) = args.split_first() else {
        return Err("Expected project command.".into());
    };
    let mut args = rest.iter().copied();
    let mut base = None;
    let mut name = None;
    let mut track = Vec::new();
    let mut positional = Vec::new();
    let mut force = false;
    while let Some(arg) = args.next() {
        if arg == "--" {
            positional.extend(args);
            break;
        }
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg, None), |(a, b)| (a, Some(b)));
        match flag {
            "--title" | "--base-dir" | "--track" => {
                let v = inline
                    .or_else(|| args.next())
                    .ok_or_else(|| format!("Missing value for {flag}"))?;
                match flag {
                    "--base-dir" => base = Some(v.to_string()),
                    "--title" if command == "add" => name = Some(validation::trim(v).to_string()),
                    "--track" if command == "add" => track.push(v),
                    _ => return Err(format!("Unknown option {flag}").into()),
                }
            }
            "--force" if command == "remove" && inline.is_none() => force = true,
            _ if arg.starts_with('-') => return Err(format!("Unknown option {arg}").into()),
            _ => positional.push(arg),
        }
    }
    let mutation = match (command, positional.as_slice()) {
        ("add", [raw]) => {
            if validation::trim(raw).is_empty() {
                return Err(validation::Blank::AddPath.into());
            }
            if track.iter().any(|folder| validation::trim(folder).is_empty()) {
                return Err(validation::Blank::AddTrack.into());
            }
            let root = target_path(raw)?;
            if !root.is_dir() {
                return Err(
                    format!("Workspace root is not a directory: {}", root.display()).into(),
                );
            }
            let mut tracked = Vec::new();
            for folder in track {
                let path = normalized(&expand(folder))?;
                if !tracked.contains(&path) {
                    tracked.push(path);
                }
            }
            Mutation::Add {
                root,
                title: name,
                track: tracked,
            }
        }
        ("rename", [id, t]) => Mutation::Rename {
            identifier: (*id).into(),
            title: validation::trim(t).into(),
        },
        ("remove", [id]) => Mutation::Remove {
            identifier: (*id).into(),
            force,
        },
        _ => return Err(format!("Invalid arguments for project {command}.").into()),
    };
    Ok((base, mutation))
}
struct Row {
    id: String,
    title: String,
    archived: bool,
    folders: Vec<Value>,
}
fn row(tx: &Connection, id: Option<&str>, root: &Path) -> Result<Option<Row>> {
    let record=tx.query_row("SELECT project_id,title,archived_at IS NOT NULL,tracked_folders_json FROM projection_projects WHERE deleted_at IS NULL AND (project_id=?1 OR workspace_root=?2) ORDER BY project_id IS ?1 DESC LIMIT 1",params![id,root.to_str().ok_or("Invalid project path")?],|r|{
        let raw:String=r.get(3)?;
        Ok((r.get(0)?,r.get(1)?,r.get(2)?,raw))
    }).optional()?;
    match record {
        Some((id, title, archived, raw)) => Ok(Some(Row {
            id,
            title,
            archived,
            folders: serde_json::from_str(&raw)?,
        })),
        // Windows paths are case-insensitive: another spelling of the folder is the same project.
        None => match other_spelling(tx, root)? {
            Some(id) => row(tx, Some(&id), root),
            None => Ok(None),
        },
    }
}
/// What two spellings of one Windows folder share. `None` for any other kind of path.
pub(crate) fn windows_key(path: &str) -> Option<String> {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes.get(2).is_none_or(|c| matches!(c, b'/' | b'\\'));
    (drive || path.starts_with(r"\\"))
        .then(|| path.trim_end_matches(['/', '\\']).replace('/', "\\").to_lowercase())
}
fn other_spelling(db: &Connection, root: &Path) -> Result<Option<String>> {
    let Some(key) = root.to_str().and_then(windows_key) else {
        return Ok(None);
    };
    let mut query = db.prepare(
        "SELECT project_id,workspace_root FROM projection_projects WHERE deleted_at IS NULL",
    )?;
    let mut rows = query.query([])?;
    while let Some(found) = rows.next()? {
        if windows_key(&found.get::<_, String>(1)?).as_ref() == Some(&key) {
            return Ok(Some(found.get(0)?));
        }
    }
    Ok(None)
}
struct Planned {
    request: Option<Value>,
    message: String,
}
fn plan(db: &Connection, m: &Mutation) -> Result<Planned> {
    let mut request = json!({"commandId":Uuid::new_v4().to_string()});
    let mut message;
    match m {
        Mutation::Add { root, title, track } => {
            let found = row(db, None, root)?;
            if found.as_ref().is_some_and(|r| !r.archived) {
                return Err(
                    format!("An active project already exists for '{}'.", root.display()).into(),
                );
            }
            if title.as_deref() == Some("") {
                return Err(validation::Blank::AddTitle {
                    restoring: found.is_some(),
                }
                .into());
            }
            let mut named: Vec<_> = track
                .iter()
                .map(|p| folders::entry(p, None, false))
                .collect();
            if let Some(r) = found {
                let mut kept: Vec<_> = r
                    .folders
                    .into_iter()
                    .filter(|v| v["discovered"] != true)
                    .collect();
                named.retain(|v| !kept.iter().any(|x| x["path"] == v["path"]));
                let n = named.len();
                kept.extend(named);
                folders::limit(kept.len())?;
                request["type"] = json!("project.update");
                request["projectId"] = json!(r.id);
                request["archived"] = json!(false);
                if let Some(name) = title {
                    request["title"] = json!(name)
                }
                if n > 0 {
                    request["trackedFolders"] = json!(kept)
                }
                message = format!(
                    "Unarchived project {} ({}) at {}.",
                    r.id,
                    title.as_ref().unwrap_or(&r.title),
                    root.display()
                );
                if n > 0 {
                    message.push_str(&format!(
                        " It now also covers {n} more folder{}.",
                        if n == 1 { "" } else { "s" }
                    ))
                }
            } else {
                folders::limit(named.len())?;
                let f = folders::merge(root, named);
                let id = Uuid::new_v4().to_string();
                let name = title
                    .as_deref()
                    .or_else(|| {
                        root.file_name()?
                            .to_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    })
                    .unwrap_or("project");
                request["type"] = json!("project.create");
                request["projectId"] = json!(id);
                request["title"] = json!(name);
                request["workspaceRoot"] = json!(root);
                if !f.is_empty() {
                    request["trackedFolders"] = json!(f)
                }
                message = format!("Added project {id} ({name}) at {}.", root.display());
                if !f.is_empty() {
                    message.push_str(&format!(
                        " It also covers {} other folder{}.",
                        f.len(),
                        if f.len() == 1 { "" } else { "s" }
                    ))
                }
            }
        }
        Mutation::Rename { identifier, .. } | Mutation::Remove { identifier, .. } => {
            let id = validation::trim(identifier);
            if id.is_empty() {
                let validation = match m {
                    Mutation::Rename { .. } => validation::Blank::RenameId,
                    _ => validation::Blank::RemoveId,
                };
                return Err(validation.into());
            }
            let r = row(db, Some(id), &target_path(identifier)?)?
                .ok_or_else(|| format!("No active project found for '{id}'."))?;
            request["projectId"] = json!(r.id);
            if let Mutation::Rename { title, .. } = m {
                if title.is_empty() {
                    return Err(validation::Blank::RenameTitle.into());
                }
                if &r.title == title {
                    return Ok(Planned {
                        request: None,
                        message: format!("Project {} is already named {title}.", r.id),
                    });
                }
                request["type"] = json!("project.update");
                request["title"] = json!(title);
                message = format!("Renamed project {} to {title}.", r.id);
            } else {
                request["type"] = json!("project.delete");
                if let Mutation::Remove { force: true, .. } = m {
                    request["force"] = json!(true)
                }
                message = format!("Removed project {} ({}).", r.id, r.title);
            }
        }
    }
    Ok(Planned {
        request: Some(request),
        message,
    })
}
fn str_field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.trim() == *s)
        .ok_or_else(|| format!("Expected nonempty {key}.").into())
}
pub(crate) fn list_page(db: &Connection, cursor: usize, limit: usize) -> Result<Value> {
    let mut stmt=db.prepare("SELECT project_id FROM projection_projects WHERE deleted_at IS NULL ORDER BY created_at ASC,project_id ASC LIMIT ?1 OFFSET ?2")?;
    let ids = stmt
        .query_map(
            params![
                i64::try_from(limit)?.saturating_add(1),
                i64::try_from(cursor)?
            ],
            |r| r.get::<_, String>(0),
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = (ids.len() > limit).then(|| cursor.saturating_add(limit));
    let projects = ids
        .iter()
        .take(limit)
        .map(|id| snapshot(db, id))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"projects":projects,"nextCursor":next}))
}
const PROJECT_SNAPSHOT: &str = "SELECT json_object('id',project_id,'title',title,'workspaceRoot',workspace_root,'defaultModelSelection',json(default_model_selection_json),'faviconPath',favicon_path,'projectIcon',json(project_icon_json),'defaultThreadEnvMode',default_thread_env_mode,'autoPull',json(CASE auto_pull WHEN 1 THEN 'true' ELSE 'false' END),'scripts',json(scripts_json),'trackedFolders',json(tracked_folders_json),'pinnedAt',pinned_at,'archivedAt',archived_at,'createdAt',created_at,'updatedAt',updated_at,'deletedAt',deleted_at,'repositoryIdentity',NULL) FROM projection_projects";

pub(crate) fn shell_projects(db: &Connection) -> Result<Vec<Value>> {
    let sql = format!("{PROJECT_SNAPSHOT} WHERE deleted_at IS NULL ORDER BY created_at, project_id");
    let mut query = db.prepare(&sql)?;
    let rows = query.query_map([], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

/// A project that has not been deleted.
pub(crate) fn read(db: &Connection, id: &str) -> Result<Option<Value>> {
    Ok(if exists(db, id)? {
        Some(snapshot(db, id)?)
    } else {
        None
    })
}

fn snapshot(db: &Connection, id: &str) -> Result<Value> {
    let sql = format!("{PROJECT_SNAPSHOT} WHERE project_id=?");
    Ok(serde_json::from_str(
        &db.query_row(&sql, [id], |r| r.get::<_, String>(0))?,
    )?)
}

pub(crate) use folders::{WorkspaceHeads, task_folder};
/// `workspace.scanFolders` for a path as a client names it. Fails with the text to show.
pub(crate) fn scan_folders(raw: &str) -> std::result::Result<Value, String> {
    let named = expand(raw.trim());
    let folder = normalized(&named).unwrap_or(named);
    folders::scan(&folder).ok_or_else(|| format!("Could not read {}.", folder.display()))
}

pub(crate) fn workspace_folder_projection(db: &Connection, id: &str) -> rusqlite::Result<(String, String)> {
    db.prepare_cached(
        "SELECT workspace_root,tracked_folders_json FROM projection_projects WHERE project_id=? AND deleted_at IS NULL"
    )?.query_row(
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
}

pub(crate) fn workspace_folders(
    (root, tracked): (String, String),
    heads: &WorkspaceHeads,
) -> Result<Value> {
    let tracked: Value = serde_json::from_str(&tracked)?;
    let named = tracked
        .as_array()
        .into_iter()
        .flatten()
        .filter(|folder| folder["discovered"] != true)
        .cloned()
        .collect();
    let mut folders = folders::merge(Path::new(&root), named);
    let mut repositories = Vec::new();
    for folder in &mut folders {
        let Some(path) = folder["path"].as_str().map(PathBuf::from) else {
            continue;
        };
        let state = if path.join(".git").exists() {
            "git"
        } else if path.is_dir() {
            "plain"
        } else {
            "missing"
        };
        folder["state"] = state.into();
        if state == "git" {
            match heads.cached(&path) {
                Some(true) => folder["hasCommits"] = false.into(),
                Some(false) => {}
                None => repositories.push((path, folder)),
            }
        }
    }
    let check_head = |(path, folder): (PathBuf, &mut Value)| {
        if heads.has_no_commits(&path) {
            folder["hasCommits"] = false.into();
        }
    };
    let mut repositories = repositories.into_iter();
    while let Some(first) = repositories.next() {
        if repositories.len() == 0 {
            check_head(first);
            break;
        }
        std::thread::scope(|scope| {
            for repo in repositories.by_ref().take(7) {
                scope.spawn(move || check_head(repo));
            }
            check_head(first);
        });
    }
    Ok(json!({"folders":folders}))
}
fn validate_folders(root: &Path, raw: &Value, kept: &[Value]) -> Result<Vec<Value>> {
    let entries = raw.as_array().ok_or("Expected a tracked folder list.")?;
    folders::limit(entries.len())?;
    let real_root = root.canonicalize().unwrap_or_else(|_| root.to_owned());
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for e in entries {
        if e["discovered"] == true {
            continue;
        }
        let p = Path::new(str_field(e, "path")?);
        let name = str_field(e, "name")?;
        if !p.is_absolute() || name.encode_utf16().count() > 128 {
            return Err("Invalid tracked folder.".into());
        }
        let p = normalized(p)?;
        let real = p.canonicalize().unwrap_or_else(|_| p.clone());
        if real_root == real || root == p {
            return Err(
                "The project's own folder is always part of it; track other folders.".into(),
            );
        }
        if real_root.starts_with(&real) || root.starts_with(&p) {
            return Err(format!(
                "Tracked folder '{}' contains the project's own folder.",
                p.display()
            )
            .into());
        }
        if !seen.insert(real) {
            return Err(format!("Tracked folder '{}' is listed twice.", p.display()).into());
        }
        if !p.is_dir() && !kept.iter().any(|v| v["path"] == e["path"]) {
            return Err(format!("'{}' is not a folder on this machine.", p.display()).into());
        }
        out.push(folders::entry(&p, Some(name), false));
    }
    Ok(folders::merge(root, out))
}
pub(crate) fn apply(
    tx: &Transaction<'_>,
    req: &Value,
) -> Result<(Value, Option<ProjectDefaults>, Deleted)> {
    let id = str_field(req, "projectId")?;
    let cmd = str_field(req, "commandId")?;
    let kind = str_field(req, "type")?;
    let (command, kind_event, keys) = match kind {
        "project.create" => (
            "project.create",
            "project.created",
            &[
                "title",
                "workspaceRoot",
                "createWorkspaceRootIfMissing",
                "defaultModelSelection",
                "scripts",
                "trackedFolders",
            ][..],
        ),
        "project.update" => (
            "project.meta.update",
            "project.meta-updated",
            &[
                "title",
                "workspaceRoot",
                "defaultModelSelection",
                "autoPull",
                "projectIcon",
                "faviconPath",
                "defaultThreadEnvMode",
                "scripts",
                "trackedFolders",
                "trackFolders",
                "untrackFolders",
                "pinned",
                "archived",
            ][..],
        ),
        "project.delete" => ("project.delete", "project.deleted", &["force"][..]),
        _ => return Err("Invalid project mutation type.".into()),
    };
    let request = req.as_object().ok_or("Invalid project mutation.")?;
    if request.keys().any(|k| {
        !["projectId", "commandId", "type"].contains(&k.as_str()) && !keys.contains(&k.as_str())
    }) {
        return Err("Unsupported project mutation field.".into());
    }
    let receipt=tx.query_row("SELECT aggregate_id,command_type,status FROM orchestration_command_receipts WHERE command_id=?",[cmd],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?))).optional()?;
    if let Some((owner, cmd_type, status)) = receipt {
        if owner == id && cmd_type == command && status == "accepted" {
            return Ok((snapshot(tx, id)?, None, Deleted::default()));
        }
        return Err("Command id is already in use.".into());
    }
    let mut given = serde_json::Map::new();
    for key in keys.iter().filter(|key| {
        ![
            "workspaceRoot",
            "trackedFolders",
            "trackFolders",
            "untrackFolders",
        ]
        .contains(key)
    }) {
        if let Some(value) = req.get(*key) {
            given.insert((*key).into(), fields::parse(key, value)?);
        }
    }
    let mut settings = fields::settings(&given);
    let mut deleted = Deleted::default();
    // Settings writes are refused under a managed policy, so nothing is committed first.
    if settings.is_some() && !matches!(crate::policy_cli::installed_policy(), Ok(None)) {
        return Err("Project settings are managed by policy on this machine.".into());
    }
    let now = DateTime::<Utc>::from(SystemTime::now()).to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut payload = json!({"projectId":id});
    if kind == "project.create" {
        let root = fields::workspace_root(
            &req["workspaceRoot"],
            given.get("createWorkspaceRootIfMissing") == Some(&Value::Bool(true)),
        )?;
        let name = given
            .get("title")
            .and_then(Value::as_str)
            .ok_or("Expected nonempty title.")?;
        if row(tx, None, &root)?.is_some() {
            return Err(
                format!("An active project already exists for '{}'.", root.display()).into(),
            );
        }
        let folders =
            validate_folders(&root, req.get("trackedFolders").unwrap_or(&json!([])), &[])?;
        let model = given
            .get("defaultModelSelection")
            .cloned()
            .unwrap_or_default();
        let scripts = given.get("scripts").cloned().unwrap_or_else(|| json!([]));
        tx.execute("INSERT INTO projection_projects(project_id,title,workspace_root,default_model_selection_json,scripts_json,created_at,updated_at,tracked_folders_json) VALUES(?1,?2,?3,?4,?5,?6,?6,?7)",params![id,name,root.to_str(),(!model.is_null()).then(|| model.to_string()),scripts.to_string(),now,serde_json::to_string(&folders)?])?;
        payload = json!({"projectId":id,"title":name,"workspaceRoot":root,"defaultModelSelection":model,"faviconPath":null,"projectIcon":null,"scripts":scripts});
        if !folders.is_empty() {
            payload["trackedFolders"] = json!(folders)
        }
        payload["createdAt"] = json!(now);
        payload["updatedAt"] = json!(now);
    } else {
        let project =
            snapshot(tx, id).map_err(|_| format!("No active project found for '{id}'."))?;
        if !project["deletedAt"].is_null() {
            return Err(format!("No active project found for '{id}'.").into());
        }
        if kind == "project.update" {
            update(tx, req, &given, &project, &now, &mut payload)?;
        } else {
            deleted = deletion::children(
                tx,
                id,
                cmd,
                &now,
                given.get("force") == Some(&Value::Bool(true)),
            )?;
            tx.execute(
                "UPDATE projection_projects SET deleted_at=?1,updated_at=?1 WHERE project_id=?2",
                params![now, id],
            )?;
            payload["deletedAt"] = json!(now);
            settings = Some(ProjectDefaults::Forget);
        }
    }
    let event = format!("event:command:{cmd}:{}", Uuid::new_v4());
    tx.execute("INSERT INTO orchestration_events(event_id,aggregate_kind,stream_id,stream_version,event_type,occurred_at,command_id,correlation_id,actor_kind,payload_json,metadata_json,application_event_version) SELECT ?1,'project',?2,COALESCE(MAX(stream_version)+1,0),?3,?4,?5,?5,'client',?6,'{}',2 FROM orchestration_events WHERE aggregate_kind='project' AND stream_id=?2",params![event,id,kind_event,now,cmd,payload.to_string()])?;
    tx.execute("INSERT INTO orchestration_command_receipts(command_id,aggregate_kind,aggregate_id,accepted_at,result_sequence,status,command_type) VALUES (?1,'project',?2,?3,?4,'accepted',?5)",params![cmd,id,now,tx.last_insert_rowid(),command])?;
    Ok((snapshot(tx, id)?, settings, deleted))
}
/// Fills the `project.meta-updated` payload and brings the project row in step with it.
fn update(
    tx: &Transaction<'_>,
    req: &Value,
    given: &serde_json::Map<String, Value>,
    project: &Value,
    now: &str,
    payload: &mut Value,
) -> Result<()> {
    let id = str_field(req, "projectId")?;
    fields::check_update(given, project)?;
    let previous = str_field(project, "workspaceRoot")?;
    let mut root = PathBuf::from(previous);
    if let Some(raw) = req.get("workspaceRoot").filter(|raw| *raw != previous) {
        root = fields::workspace_root(raw, false)?;
        if root.to_str() != Some(previous) {
            if row(tx, None, &root)?.is_some_and(|other| other.id != id) {
                return Err(
                    format!("An active project already exists for '{}'.", root.display()).into(),
                );
            }
            payload["workspaceRoot"] = json!(root)
        }
    }
    let list = |key: &str| {
        req.get(key)
            .map(|value| value.as_array().ok_or("Expected a tracked folder list."))
            .transpose()
    };
    let replaced = list("trackedFolders")?;
    let tracking = list("trackFolders")?.map(Vec::as_slice).unwrap_or_default();
    let untracked = list("untrackFolders")?
        .into_iter()
        .flatten()
        .map(|entry| {
            let path = entry.as_str().map(validation::trim);
            normalized(Path::new(
                path.filter(|path| !path.is_empty())
                    .ok_or("Invalid tracked folder.")?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let moved = payload.get("workspaceRoot").is_some();
    if replaced.is_some() || !tracking.is_empty() || !untracked.is_empty() || moved {
        let current = project["trackedFolders"]
            .as_array()
            .ok_or("Invalid stored tracked folders.")?;
        // Two spellings of one folder resolve to the same path.
        let resolved = |folder: &Value| {
            folder["path"]
                .as_str()
                .and_then(|path| normalized(Path::new(path)).ok())
        };
        let mut next: Vec<Value> = replaced
            .unwrap_or(current)
            .iter()
            .filter(|folder| {
                folder["discovered"] != true
                    && resolved(folder).is_none_or(|path| !untracked.contains(&path))
            })
            .cloned()
            .collect();
        for folder in tracking {
            if !next.iter().any(|kept| resolved(kept) == resolved(folder)) {
                next.push(folder.clone());
            }
        }
        payload["trackedFolders"] = json!(validate_folders(&root, &json!(next), current)?);
    }
    for key in [
        "title",
        "defaultModelSelection",
        "defaultThreadEnvMode",
        "autoPull",
        "faviconPath",
        "projectIcon",
        "scripts",
    ] {
        if let Some(value) = given.get(key) {
            payload[key] = value.clone()
        }
    }
    // Repeating a pin or archive keeps the original time.
    for (flag, stamp) in [("pinned", "pinnedAt"), ("archived", "archivedAt")] {
        if let Some(on) = given.get(flag) {
            payload[stamp] =
                json!((on == &Value::Bool(true)).then(|| project[stamp].as_str().unwrap_or(now)))
        }
    }
    payload["updatedAt"] = json!(now);
    for (key, value) in payload.as_object().into_iter().flatten() {
        let column = match key.as_str() {
            "title" => "title",
            "workspaceRoot" => "workspace_root",
            "defaultModelSelection" => "default_model_selection_json",
            "defaultThreadEnvMode" => "default_thread_env_mode",
            "autoPull" => "auto_pull",
            "faviconPath" => "favicon_path",
            "projectIcon" => "project_icon_json",
            "scripts" => "scripts_json",
            "trackedFolders" => "tracked_folders_json",
            "pinnedAt" => "pinned_at",
            "archivedAt" => "archived_at",
            "updatedAt" => "updated_at",
            _ => continue,
        };
        let value = match value {
            Value::Null => SqlValue::Null,
            Value::Bool(on) => SqlValue::Integer(i64::from(*on)),
            Value::String(text) => SqlValue::Text(text.clone()),
            other => SqlValue::Text(other.to_string()),
        };
        tx.execute(
            &format!("UPDATE projection_projects SET {column}=?1 WHERE project_id=?2"),
            params![value, id],
        )?;
    }
    if given.contains_key("title") {
        tx.execute(
            "UPDATE projection_projects SET has_custom_title=1 WHERE project_id=?",
            [id],
        )?;
    }
    Ok(())
}
pub(crate) fn mutate_request(dir: &Path, request: &Value) -> std::result::Result<Value, String> {
    mutate_request_releasing(dir, request, |_| {})
}

/// What a client is told when `mutate_request` fails: Node words a project that is missing or
/// already registered no further than this.
pub(crate) fn client_message(error: String) -> String {
    if error.starts_with("No active project found for")
        || error.starts_with("An active project already exists for")
    {
        "Failed to mutate project.".into()
    } else {
        error
    }
}

/// `mutate_request` where a server runs: `release` closes what it holds for each deleted thread.
pub(crate) fn mutate_request_releasing(
    dir: &Path,
    request: &Value,
    release: impl FnMut(&str),
) -> std::result::Result<Value, String> {
    let run = || -> Result<Value> {
        let mut db = Connection::open_with_flags(
            dir.join("statev2.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (project, settings, deleted) = apply(&tx, request)?;
        tx.commit()?;
        deleted.clear(dir, release);
        let id = str_field(request, "projectId")?;
        crate::serve::save_project_settings(dir, id, settings)?;
        if request["type"] == "project.delete" {
            crate::serve::project_clones::discard(dir, id);
        }
        Ok(project)
    };
    run().map_err(|e| e.to_string())
}
pub(crate) fn exists(db: &Connection, project_id: &str) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM projection_projects WHERE project_id=?1 AND deleted_at IS NULL)",
        [project_id],
        |row| row.get(0),
    )
}

pub fn dispatch(args: &[OsString]) -> Option<ExitCode> {
    if args.first()? != "project" {
        return None;
    }
    if args.get(1).is_some_and(|arg| arg == "coordinate") {
        return Some(crate::project_coordination::dispatch(&args[2..]));
    }
    let run = || -> Result<String> {
        let (base, m) = decode(&args[1..])?;
        let dir = state_directory(base.as_deref());
        // A server registered here may be mid-restart: creating its database now
        // would leave an empty one behind it.
        let database = dir.join("statev2.sqlite");
        if dir.join("server-runtime.json").is_file() && !database.is_file() {
            return Err(format!(
                "Appz Studio's database is not at {}. The server may be restarting.",
                database.display()
            )
            .into());
        }
        let owner = crate::serve::ownership(&dir);
        let live = if owner.is_ok() {
            crate::serve::bootstrap_with_report(&dir, migration_log::reporter())
                .map_err(|e| e.to_string())?;
            None
        } else {
            Some(
                crate::serve::auth::cli_session(
                    &dir,
                    &["orchestration:operate", "orchestration:read"],
                )
                .map_err(|e| e.to_string())?,
            )
        };
        let db = Connection::open_with_flags(
            dir.join("statev2.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let planned = plan(&db, &m)?;
        if let Some(request) = planned.request {
            if let Some(s) = live {
                post(&s.origin, &s.token, "/api/projects/mutate", &request)?;
            } else {
                mutate_request(&dir, &request)?;
            }
        }
        Ok(planned.message)
    };
    Some(match run() {
        Ok(line) => {
            println!("{line}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            if let Some(validation) = e.downcast_ref::<validation::Blank>() {
                validation.print();
            } else {
                eprintln!("{e}");
            }
            ExitCode::FAILURE
        }
    })
}
pub(crate) fn post(origin: &str, token: &str, path: &str, req: &Value) -> Result<ureq::Response> {
    let mut url = url::Url::parse(origin)?;
    if url.scheme() != "http"
        || !url
            .host_str()
            .and_then(|h| h.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback())
    {
        return Err("Invalid local server address.".into());
    }
    url.set_path(path);
    let client = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(std::time::Duration::from_secs(if path == crate::project_coordination::PATH { 60 } else { 15 }))
        .build();
    match client
        .post(url.as_str())
        .set("Authorization", &format!("Bearer {token}"))
        .set("Content-Type", "application/json")
        .send_bytes(&serde_json::to_vec(req)?)
    {
        Ok(response) if response.status() == 200 => Ok(response),
        Err(ureq::Error::Status(code, response)) => Err(format!(
            "Local server rejected project mutation ({code}): {}",
            response.into_string()?
        )
        .into()),
        _ => Err("Could not submit the local project mutation.".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_folders_match_in_any_letter_case_and_other_paths_do_not() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(r"CREATE TABLE projection_projects(project_id TEXT PRIMARY KEY,title TEXT,
            workspace_root TEXT,archived_at TEXT,deleted_at TEXT,tracked_folders_json TEXT);
            INSERT INTO projection_projects VALUES
            ('gone','G','C:\Work\Repo',NULL,'now','[]'),
            ('win','W','C:\Work\Repo',NULL,NULL,'[]'),
            ('upper','U','C:\WORK\OTHER',NULL,NULL,'[]'),
            ('lower','L','c:\work\other',NULL,NULL,'[]'),
            ('share','S','\\Host\Share\Repo',NULL,NULL,'[]'),
            ('unix','X','/work/Repo',NULL,NULL,'[]');").unwrap();
        let found = |id: Option<&str>, root: &str| row(&db, id, Path::new(root)).unwrap().map(|r| r.id);
        assert_eq!(found(None, r"c:\work\repo").as_deref(), Some("win"));
        assert_eq!(found(None, "c:/WORK/repo/").as_deref(), Some("win"));
        assert_eq!(found(None, r"\\host\share\repo").as_deref(), Some("share"));
        assert_eq!(found(None, r"c:\work\other").as_deref(), Some("lower"), "an exact folder wins");
        assert_eq!(found(Some("upper"), r"c:\work\other").as_deref(), Some("upper"), "an id wins");
        assert_eq!(found(Some("nope"), r"C:\work\REPO").as_deref(), Some("win"));
        assert_eq!(found(None, "/work/repo"), None);
        assert_eq!(found(None, r"c:\work\rep"), None);
    }
}
