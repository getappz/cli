use super::*;
use crate::serve::attachments::{ReferenceFile, reference_file};
use serde_json::json;

pub(crate) const PREFIX: &str = "/api/projects/references/";

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Reference {
    pub(super) id: String,
    source_thread_id: String,
    attachment_id: String,
    created_at: String,
}

impl Reference {
    pub(super) fn new(
        dir: &Path,
        main: &Connection,
        project: &str,
        source_thread_id: String,
        attachment_id: String,
        created_at: &str,
    ) -> Result<Self> {
        let reference = Self {
            id: Uuid::new_v4().to_string(),
            source_thread_id,
            attachment_id,
            created_at: created_at.into(),
        };
        reference.file(dir, main, project)?;
        Ok(reference)
    }

    pub(super) fn same_file(&self, other: &Self) -> bool {
        self.source_thread_id == other.source_thread_id && self.attachment_id == other.attachment_id
    }

    fn file(&self, dir: &Path, main: &Connection, project: &str) -> Result<ReferenceFile> {
        check_thread(main, project, &self.source_thread_id)?;
        let matched: Option<String> = internal(
            main.query_row(
                &format!(
                    "SELECT a.value FROM orchestration_v2_projection_messages m
                     JOIN json_each(m.payload_json, '$.attachments') a ON a.type='object'
                     WHERE m.thread_id=?1 AND json_extract(a.value,'$.id')=?2 AND {} LIMIT 1",
                    crate::legacy_history::published_message(),
                ),
                params![self.source_thread_id, self.attachment_id],
                |r| r.get(0),
            )
            .optional(),
        )?;
        let metadata: Value =
            internal(serde_json::from_str(&matched.ok_or(StatusCode::NOT_FOUND)?))?;
        reference_file(dir, &self.source_thread_id, &metadata).ok_or(StatusCode::NOT_FOUND)
    }

    pub(super) fn listing(
        &self,
        dir: &Path,
        main: &Connection,
        project: &str,
    ) -> Result<Option<Value>> {
        match self.file(dir, main, project) {
            Ok(file) => Ok(Some(
                json!({"id":self.id,"sourceThreadId":self.source_thread_id,
                "name":file.name,"sizeBytes":file.size,"createdAt":self.created_at,
                "downloadPath":path(project, &self.id)}),
            )),
            Err(StatusCode::NOT_FOUND) => Ok(None),
            Err(error) => Err(error),
        }
    }
}

pub(super) fn path(project: &str, reference: &str) -> String {
    let mut url = url::Url::parse("http://localhost/api/projects/references/").unwrap();
    url.path_segments_mut()
        .unwrap()
        .pop_if_empty()
        .extend([project, reference]);
    url.path().to_owned()
}

pub(super) fn find(
    dir: &Path,
    main: &Connection,
    project: &str,
    state: &ProjectState,
    reference: &str,
) -> Result<ReferenceFile> {
    state
        .references
        .iter()
        .find(|entry| entry.id == reference)
        .ok_or(StatusCode::NOT_FOUND)?
        .file(dir, main, project)
}

pub(super) fn sources(
    dir: &Path,
    main: &Connection,
    project: &str,
    state: &ProjectState,
) -> Result<Vec<Value>> {
    let mut statement = internal(main.prepare(&format!(
        "SELECT t.thread_id, t.title, a.value FROM orchestration_v2_projection_threads t
         JOIN orchestration_v2_projection_messages m ON m.thread_id=t.thread_id
         JOIN json_each(m.payload_json, '$.attachments') a ON a.type='object'
         WHERE t.project_id=?1 AND t.deleted_at IS NULL AND {}
         ORDER BY m.updated_at DESC, m.message_id, a.key LIMIT 50",
        crate::legacy_history::published_message(),
    )))?;
    let rows = internal(statement.query_map([project], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    }))?;
    let mut sources = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for row in rows {
        let (thread, title, raw) = internal(row)?;
        let metadata: Value = internal(serde_json::from_str(&raw))?;
        let Some(attachment) = metadata["id"].as_str() else {
            continue;
        };
        if state
            .references
            .iter()
            .any(|entry| entry.source_thread_id == thread && entry.attachment_id == attachment)
            || !seen.insert((thread.clone(), attachment.to_owned()))
        {
            continue;
        }
        if let Some(file) = reference_file(dir, &thread, &metadata) {
            sources.push(json!({"sourceThreadId":thread,"attachmentId":attachment,"threadTitle":title,"name":file.name}));
        }
    }
    Ok(sources)
}

pub(crate) fn download(dir: &Path, main: &Connection, uri: &str) -> Option<ReferenceFile> {
    let (project, reference) = uri.strip_prefix(PREFIX)?.split_once('/')?;
    let project = percent_encoding::percent_decode_str(project)
        .decode_utf8()
        .ok()?;
    if path(&project, reference) != uri {
        return None;
    }
    check_project(main, &project).ok()?;
    let side = open_store(dir, true).ok()?;
    find(
        dir,
        main,
        &project,
        &load_state(&side, &project).ok()?,
        reference,
    )
    .ok()
}
