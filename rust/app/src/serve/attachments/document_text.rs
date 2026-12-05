use super::PART_PREFIX;
use crate::provider_run::Tree;
use serde_json::Value;
use std::{
    env,
    ffi::OsStr,
    fmt::Write as _,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
    time::{Duration, Instant},
};

const MAX_INPUT: u64 = 16 * 1024 * 1024;
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
const MAX_MEMORY: usize = 768 * 1024 * 1024;
const TRUNCATION_NOTICE: &[u8] = b"\n\n[Document text capped at 4 MiB.]\n";
pub(super) const TIME_LIMIT: Duration = Duration::from_secs(15);

pub(crate) fn run(path: &Path, extension: &OsStr) -> ExitCode {
    #[cfg(target_os = "linux")]
    if !limit_memory() {
        return ExitCode::FAILURE;
    }
    let convert = || -> Option<()> {
        let extension = extension.to_str()?;
        let info = fs::symlink_metadata(path).ok()?;
        if !info.is_file() || !(1..=MAX_INPUT).contains(&info.len()) {
            return None;
        }
        let mut bytes = Vec::with_capacity(info.len() as usize);
        File::open(path)
            .ok()?
            .take(MAX_INPUT + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_INPUT {
            return None;
        }
        let markdown = if extension == "ipynb" {
            notebook_text(&bytes)?
        } else {
            let format = anydoc::Format::from_extension(extension)?;
            anydoc::to_markdown_bytes(&bytes, format).ok()?
        };
        if markdown.trim().is_empty() {
            return None;
        }
        let truncated = markdown.len() > MAX_OUTPUT;
        let tail = if truncated { TRUNCATION_NOTICE } else { b"" };
        let mut end = markdown.len().min(MAX_OUTPUT - tail.len());
        while !markdown.is_char_boundary(end) {
            end -= 1;
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(&markdown.as_bytes()[..end]).ok()?;
        stdout.write_all(tail).ok()
    };
    if convert().is_some() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn notebook_text(bytes: &[u8]) -> Option<String> {
    let notebook: Value =
        serde_json::from_slice(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes)).ok()?;
    let mut markdown = String::new();
    for (index, cell) in notebook["cells"].as_array()?.iter().enumerate() {
        if markdown.len() > MAX_OUTPUT {
            break;
        }
        let kind = match cell["cell_type"].as_str() {
            Some("markdown") => "markdown",
            Some("code") => "code",
            Some("raw") => "raw",
            _ => continue,
        };
        let _ = write!(markdown, "\n\n## Cell {} ({kind})\n\n", index + 1);
        append_notebook_lines(&mut markdown, &cell["source"]);
        if let Some(outputs) = cell["outputs"].as_array() {
            for output in outputs {
                if markdown.len() > MAX_OUTPUT {
                    break;
                }
                markdown.push('\n');
                match output["output_type"].as_str() {
                    Some("stream") => append_notebook_lines(&mut markdown, &output["text"]),
                    Some("display_data" | "execute_result" | "update_display_data") => {
                        let data = &output["data"];
                        let text = data.get("text/plain").unwrap_or(&data["text/markdown"]);
                        append_notebook_lines(&mut markdown, text);
                    }
                    Some("error") => {
                        let name = output["ename"].as_str().unwrap_or_default();
                        let message = output["evalue"].as_str().unwrap_or_default();
                        markdown.push_str(name);
                        if !name.is_empty() && !message.is_empty() {
                            markdown.push_str(": ");
                        }
                        markdown.push_str(message);
                        if let Some(frames) = output["traceback"].as_array() {
                            for frame in frames.iter().filter_map(Value::as_str) {
                                markdown.push('\n');
                                markdown.push_str(frame);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    Some(markdown)
}

fn append_notebook_lines(markdown: &mut String, value: &Value) {
    if let Some(text) = value.as_str() {
        markdown.push_str(text);
    } else if let Some(lines) = value.as_array() {
        for line in lines.iter().filter_map(Value::as_str) {
            markdown.push_str(line);
        }
    }
}

#[cfg(target_os = "linux")]
fn limit_memory() -> bool {
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    unsafe {
        if libc::getrlimit(libc::RLIMIT_AS, limit.as_mut_ptr()) != 0 {
            return false;
        }
        let mut limit = limit.assume_init();
        limit.rlim_cur = limit.rlim_cur.min(MAX_MEMORY as libc::rlim_t);
        libc::setrlimit(libc::RLIMIT_AS, &limit) == 0
    }
}

fn usable_text(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .is_ok_and(|info| info.is_file() && (1..=MAX_OUTPUT as u64).contains(&info.len()))
}

pub(super) fn context_path(
    path: &Path,
    size: u64,
    active: Option<&dyn Fn() -> bool>,
    deadline: Instant,
) -> Option<PathBuf> {
    let extension = path.extension()?;
    let extension = extension.to_str()?;
    if extension != "ipynb" {
        anydoc::Format::from_extension(extension)?;
    }
    if !(1..=MAX_INPUT).contains(&size) {
        return None;
    }
    let mut name = path.as_os_str().to_os_string();
    name.push(".txt");
    let destination = PathBuf::from(name);
    // The queue's input budget check reserves the path without starting extraction.
    let Some(active) = active else {
        return Some(destination);
    };
    if usable_text(&destination) {
        return Some(destination);
    }
    if !active() || Instant::now() >= deadline {
        return None;
    }

    let part = tempfile::Builder::new()
        .prefix(PART_PREFIX)
        .suffix(".part")
        .tempfile_in(path.parent()?)
        .ok()?;
    let mut command = Command::new(env::current_exe().ok()?);
    command
        .env_clear()
        .env("RAYON_NUM_THREADS", "1")
        .arg("__document-text")
        .arg(path)
        .arg(extension)
        .stdin(Stdio::null())
        .stdout(part.reopen().ok()?)
        .stderr(Stdio::null());
    #[cfg(windows)]
    if let Some(system_root) = env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    let mut child = Tree::with_memory_limit(&mut command, MAX_MEMORY).ok()?;
    let status = loop {
        if Instant::now() >= deadline || !active() {
            return None;
        }
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        thread::sleep(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(60)),
        );
    };
    if !status.success() || Instant::now() >= deadline || !active() || !usable_text(part.path()) {
        return None;
    }
    match part.persist_noclobber(&destination) {
        Ok(_) => Some(destination),
        Err(error)
            if error.error.kind() == io::ErrorKind::AlreadyExists && usable_text(&destination) =>
        {
            Some(destination)
        }
        Err(_) => None,
    }
}
