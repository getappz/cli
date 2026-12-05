use std::{fs, time::UNIX_EPOCH};

fn max_age_ms(name: &str) -> Option<f64> {
    if name.starts_with("..") || name.contains(['/', '\\']) {
        return None;
    }
    if name.ends_with(".part") {
        return Some(3_600_000.0);
    }
    let name = name
        .strip_suffix(".txt")
        .filter(|base| base.contains('.'))
        .unwrap_or(name);
    let (id, _) = name.rsplit_once('.')?;
    let (prefix, tail) = id.as_bytes().split_at_checked(8)?;
    if !prefix.eq_ignore_ascii_case(b"pending-") {
        return None;
    }
    let (uuid, suffix) = tail.split_at_checked(36)?;
    if !uuid.iter().enumerate().all(|(i, b)| match i {
        8 | 13 | 18 | 23 => *b == b'-',
        _ => b.is_ascii_hexdigit(),
    }) {
        return None;
    }
    if !suffix.is_empty()
        && !(suffix[0] == b'-'
            && (2..=11).contains(&suffix.len())
            && suffix[1..].iter().all(u8::is_ascii_alphanumeric))
    {
        return None;
    }
    Some(86_400_000.0)
}

#[napi_derive::napi]
pub fn sweep_stale_pending_attachments(directory: String, now_ms: f64) -> u32 {
    let Ok(directory) = fs::canonicalize(directory) else {
        return 0;
    };
    if directory.parent().is_none() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return 0;
    };
    let mut deleted = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(age) = name.to_str().and_then(max_age_ms) else {
            continue;
        };
        let path = entry.path();
        let Ok(modified) = fs::metadata(&path).and_then(|m| m.modified()) else {
            continue;
        };
        let modified_ms = match modified.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_secs_f64() * 1000.0,
            Err(e) => -e.duration().as_secs_f64() * 1000.0,
        };
        if now_ms - modified_ms > age && fs::remove_file(path).is_ok() {
            deleted += 1;
        }
    }
    deleted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_pending_uploads_and_partials_expire() {
        let id = "PENDING-01234567-89ab-cdef-0123-456789abcdef";
        for suffix in [".jpg", "-log.log.txt", ".txt"] {
            assert_eq!(max_age_ms(&format!("{id}{suffix}")), Some(86_400_000.0));
        }
        for name in [
            format!("{id}.log.meta.txt"),
            format!("thread-{id}.jpg"),
            format!("{id}-.jpg"),
            "..unsafe.part".into(),
        ] {
            assert_eq!(max_age_ms(&name), None);
        }
        assert_eq!(max_age_ms("file.part"), Some(3_600_000.0));
    }
}
