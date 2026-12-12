use super::*;
use std::collections::HashSet;
use std::time::Instant;

type AttachmentResult<T> = std::result::Result<T, String>;

pub(crate) fn thread_segment(thread: &str) -> AttachmentResult<String> {
    let mut segment = String::new();
    for ch in thread.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            segment.push(ch);
        } else if !segment.ends_with('-') {
            segment.push('-');
        }
    }
    let trimmed = segment.trim_matches(['-', '_']);
    let shortened = &trimmed[..trimmed.len().min(80)];
    match shortened.trim_end_matches(['-', '_']) {
        "" => Err("Invalid thread id for attachments".into()),
        "pending" => Ok("_pending".into()),
        value => Ok(value.into()),
    }
}

struct Attachment<'a> {
    id: &'a str,
    segment: &'a str,
    kind: &'a str,
    name: String,
    mime: String,
    ext: String,
    size: u64,
}

impl<'a> Attachment<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        let id = value["id"].as_str()?.trim();
        let (segment, suffix) = attachment_id(id)?;
        let kind = value["type"].as_str()?;
        let mime = value["mimeType"].as_str()?.trim().to_ascii_lowercase();
        let name = attachment_name(value["name"].as_str()?, kind == "file", &mime)?;
        let (ext, limit) = match kind {
            "file" if !mime.is_empty() && mime.encode_utf16().count() <= 100 => {
                let ext = file_extension(&name);
                if suffix != Some(ext.as_str()) {
                    return None;
                }
                (ext, MAX_FILE_BYTES)
            }
            "image" if suffix.is_none() => (extension(&mime)?.to_owned(), MAX_IMAGE_BYTES),
            _ => return None,
        };
        let size = value["sizeBytes"]
            .as_u64()
            .filter(|size| (1..=limit).contains(size))?;
        Some(Self {
            id,
            segment,
            kind,
            name,
            mime,
            ext,
            size,
        })
    }
}

fn check_file(path: &Path, size: u64) -> AttachmentResult<()> {
    let metadata = fs::symlink_metadata(path).map_err(|_| "Attachment was removed or expired")?;
    if !metadata.is_file() || metadata.len() != size {
        return Err("Stored file does not match the attachment".into());
    }
    Ok(())
}

pub(crate) fn thread_attachment_is_pending(item: &Value) -> bool {
    item["id"]
        .as_str()
        .and_then(|id| attachment_id(id.trim()))
        .is_some_and(|(segment, _)| segment == "pending")
}

/// Why a pending upload cannot be claimed, in Node's words.
pub(crate) fn pending_upload_problem(dir: &Path, item: &Value) -> Option<String> {
    if !thread_attachment_is_pending(item) {
        return None;
    }
    let name = item["name"].as_str().unwrap_or_default();
    let problem = |reason: &str| Some(format!("Attachment '{name}' cannot be sent: {reason}."));
    let Some(attachment) = Attachment::parse(item) else {
        return problem("attachment type does not match the upload");
    };
    let path = dir
        .join("attachments")
        .join(format!("{}.{}", attachment.id, attachment.ext));
    match fs::symlink_metadata(path) {
        Ok(metadata) if !metadata.is_file() => problem("attachment not found (removed or expired)"),
        Ok(metadata) if metadata.len() != attachment.size => problem("stored size does not match"),
        Ok(_) => None,
        Err(_) => problem("attachment not found (removed or expired)"),
    }
}

pub(crate) struct ReferenceFile {
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) size: u64,
}

pub(crate) fn reference_file(dir: &Path, thread: &str, metadata: &Value) -> Option<ReferenceFile> {
    let attachment = Attachment::parse(metadata)?;
    if attachment.segment != thread_segment(thread).ok()? {
        return None;
    }
    let path = dir
        .join("attachments")
        .join(format!("{}.{}", attachment.id, attachment.ext));
    check_file(&path, attachment.size).ok()?;
    Some(ReferenceFile {
        path,
        name: attachment.name,
        size: attachment.size,
    })
}

#[derive(Default)]
pub(crate) struct ClaimedAttachments {
    pub(crate) metadata: Vec<Value>,
    staged: Vec<(tempfile::TempPath, PathBuf)>,
    paths: Vec<PathBuf>,
}

impl ClaimedAttachments {
    pub(crate) fn stage(
        dir: &Path,
        thread: &str,
        message: Option<&str>,
        items: &[Value],
        existing: &[Value],
    ) -> AttachmentResult<Self> {
        let mut claimed = Self::default();
        if items.is_empty() {
            return Ok(claimed);
        }
        if items.len() > 100 {
            return Err("A message may contain up to 100 attachments".into());
        }
        let dir = dir.join("attachments");
        let segment = thread_segment(thread)?;
        let mut seen = HashSet::new();
        let mut total = 0;
        let mut sources = Vec::with_capacity(items.len());
        for item in items {
            let attachment = Attachment::parse(item).ok_or("Invalid attachment metadata")?;
            let retained = attachment.segment != "pending";
            if !seen.insert(attachment.id) || (retained && attachment.segment != segment) {
                return Err(
                    "Expected distinct uploads or existing attachments from this message".into(),
                );
            }
            if extension(&attachment.mime).is_some() {
                total += attachment.size;
            }
            if total > 80 * 1024 * 1024 {
                return Err("Images may total up to 80 MiB per message".into());
            }
            let source = dir.join(format!("{}.{}", attachment.id, attachment.ext));
            check_file(&source, attachment.size)?;
            if retained
                && !existing.contains(item)
                && !(attachment.kind == "image"
                    && message.is_some_and(|message| {
                        inline::matches_message(
                            &source,
                            attachment.size,
                            attachment.id,
                            thread,
                            &segment,
                            message,
                        )
                    }))
            {
                return Err("Attachment does not belong to this message".into());
            }
            sources.push((attachment, item, source, retained));
        }
        for (attachment, item, source, retained) in sources {
            if retained {
                claimed.metadata.push(item.clone());
                continue;
            }
            let Attachment {
                kind,
                name,
                mime,
                ext,
                size,
                ..
            } = attachment;
            let mut id = format!("{segment}-{}", Uuid::new_v4());
            if kind == "file" {
                id.push('-');
                id.push_str(&ext);
            }
            let target = dir.join(format!("{id}.{ext}"));
            let mut uploaded = fs::File::open(source)
                .map_err(|_| "Attachment was removed or expired")?
                .take(size + 1);
            let mut file = tempfile::Builder::new()
                .prefix(PART_PREFIX)
                .suffix(".part")
                .tempfile_in(&dir)
                .map_err(|_| "Could not stage attachment")?;
            if io::copy(&mut uploaded, file.as_file_mut())
                .map_err(|_| "Could not copy attachment")?
                != size
            {
                return Err("Stored file does not match the attachment".into());
            }
            claimed.staged.push((file.into_temp_path(), target));
            let mut metadata =
                json!({"type":kind,"id":id,"name":name,"mimeType":mime,"sizeBytes":size});
            if kind == "file" && item["source"]["_tag"] == "pasted-text" {
                metadata["source"] = json!({"_tag":"pasted-text"});
            }
            claimed.metadata.push(metadata);
        }
        Ok(claimed)
    }

    pub(crate) fn publish(&mut self) -> AttachmentResult<()> {
        for (part, target) in self.staged.drain(..) {
            part.persist_noclobber(&target)
                .map_err(|_| "Could not claim attachment")?;
            self.paths.push(target);
        }
        Ok(())
    }

    pub(crate) fn answer_references(
        &mut self,
        dir: &Path,
        thread: &str,
        range: std::ops::Range<usize>,
        active: &dyn Fn() -> bool,
    ) -> AttachmentResult<String> {
        let deadline = Instant::now() + document_text::TIME_LIMIT;
        let mut references = Vec::new();
        for metadata in &self.metadata[range] {
            let file = reference_file(dir, thread, metadata)
                .ok_or("Could not access answer attachment")?;
            let kind = metadata["type"]
                .as_str()
                .ok_or("Invalid answer attachment")?;
            let mut line = format!(
                "Attached {kind} {}: {}",
                serde_json::to_string(&file.name).map_err(|error| error.to_string())?,
                serde_json::to_string(&file.path).map_err(|error| error.to_string())?
            );
            if let Some(extracted) =
                document_text::context_path(&file.path, file.size, Some(active), deadline)
            {
                line.push_str(&format!(
                    " (text extracted to: {})",
                    serde_json::to_string(&extracted).map_err(|error| error.to_string())?
                ));
                self.paths.push(extracted);
            }
            references.push(line);
        }
        Ok(references.join("\n"))
    }

    pub(crate) fn keep(mut self) {
        self.paths.clear();
    }
}

impl Drop for ClaimedAttachments {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = fs::remove_file(path);
        }
    }
}

pub(crate) fn provider_inputs(
    dir: &Path,
    thread: &str,
    mut prompt: String,
    items: &[Value],
    active: Option<&dyn Fn() -> bool>,
) -> AttachmentResult<(String, Vec<PathBuf>)> {
    let mut images = Vec::new();
    if items.is_empty() {
        return Ok((prompt, images));
    }
    let dir = dir.join("attachments");
    let segment = thread_segment(thread)?;
    let deadline = Instant::now() + document_text::TIME_LIMIT;
    for item in items {
        let Attachment {
            id,
            segment: owner,
            kind,
            name,
            ext,
            size,
            ..
        } = Attachment::parse(item).ok_or("Invalid saved attachment metadata")?;
        if owner != segment {
            return Err("Attachment belongs to another thread".into());
        }
        let path = dir.join(format!("{id}.{ext}"));
        check_file(&path, size)?;
        if kind == "image" {
            images.push(path);
        } else {
            let name = serde_json::to_string(&name).map_err(|err| err.to_string())?;
            let file =
                serde_json::to_string(path.to_str().ok_or("Invalid attachment path encoding")?)
                    .map_err(|err| err.to_string())?;
            if !prompt.is_empty() {
                prompt.push_str("\n\n");
            }
            prompt.push_str(&format!("[Attached file {name} is saved at: {file}"));
            if let Some(extracted) = document_text::context_path(&path, size, active, deadline) {
                let extracted = serde_json::to_string(&extracted.to_string_lossy())
                    .map_err(|err| err.to_string())?;
                prompt.push_str(&format!(" (text extracted to: {extracted})"));
            }
            prompt.push(']');
        }
    }
    Ok((prompt, images))
}
