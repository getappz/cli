use serde_json::Value;

pub fn paths(source: &str) -> Option<Vec<String>> {
    let manifest: Value = serde_json::from_str(source).ok()?;
    let mut paths = Vec::new();
    for entry in manifest.as_object()?.values() {
        let entry = entry.as_object()?;
        paths.push(entry.get("file")?.as_str()?);
        for field in ["css", "assets"] {
            if let Some(files) = entry.get(field) {
                for file in files.as_array()? {
                    paths.push(file.as_str()?);
                }
            }
        }
    }
    paths.retain(|path| is_fingerprinted_asset(path));
    paths.sort_unstable_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    paths.dedup();
    Some(paths.into_iter().map(str::to_owned).collect())
}

fn is_fingerprinted_asset(path: &str) -> bool {
    let Some(path) = path.strip_prefix("assets/") else {
        return false;
    };
    let filename_start = path.rfind('/').map_or(0, |slash| slash + 1);
    let prefix_end = path
        .find(['\n', '\r', '\u{2028}', '\u{2029}'])
        .unwrap_or(path.len());
    let bytes = path.as_bytes();
    path.match_indices('.').any(|(dot, _)| {
        let Some(dash) = dot.checked_sub(9) else {
            return false;
        };
        dot >= filename_start
            && dot + 1 < bytes.len()
            && dash > 0
            && dash <= prefix_end
            && bytes[dash] == b'-'
            && bytes[dash + 1..dot]
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}
