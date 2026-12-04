pub(super) fn matches_static_etag(if_none_match: &str, opaque_tag: &str) -> bool {
    if_none_match.split(',').any(|value| {
        let candidate = trim_header(value);
        let candidate_tag = candidate
            .strip_prefix("W/")
            .or_else(|| candidate.strip_prefix("w/"))
            .unwrap_or(candidate);
        candidate == "*" || (!opaque_tag.is_empty() && candidate_tag == opaque_tag)
    })
}

pub(super) fn trim_header(value: &str) -> &str {
    value.trim_matches(|c: char| c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace()))
}
