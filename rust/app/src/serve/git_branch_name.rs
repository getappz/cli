//! The branch names Node derives from a commit subject (`packages/shared/src/git.ts`).

use std::collections::HashSet;
use unicode_normalization::UnicodeNormalization;

/// Accented Latin letters become ASCII; other scripts pass through.
fn fold(text: &str) -> String {
    let mut plain = String::new();
    for letter in text.chars() {
        let folded = match letter {
            'Ŀ' => "L",
            'ŀ' | 'ł' => "l",
            'ŉ' => "n",
            'Đ' | 'Ð' => "D",
            'đ' | 'ð' => "d",
            'ß' => "ss",
            'ẞ' => "SS",
            'Ł' => "L",
            'Ø' => "O",
            'ø' => "o",
            'Æ' => "AE",
            'æ' => "ae",
            'Œ' => "OE",
            'œ' => "oe",
            'Þ' => "TH",
            'þ' => "th",
            'Ħ' => "H",
            'ħ' => "h",
            'ı' => "i",
            'ĸ' => "q",
            'Ŋ' => "N",
            'ŋ' => "n",
            'Ŧ' => "T",
            'ŧ' => "t",
            _ => {
                plain.push(letter);
                continue;
            }
        };
        plain.push_str(folded);
    }
    plain
        .nfkd()
        .filter(|mark| !('\u{300}'..='\u{36f}').contains(mark))
        .collect()
}

fn feature_name(subject: &str) -> String {
    let edge = |c: char| matches!(c, '.' | '/' | '_' | '-') || c.is_whitespace();
    let lower = fold(subject)
        .trim()
        .to_lowercase()
        .replace(['\'', '"', '`'], "");
    let mut fragment = String::new();
    for c in lower.trim_matches(edge).chars() {
        let c = match c {
            'a'..='z' | '0'..='9' | '/' | '_' => c,
            _ => '-',
        };
        if !(matches!(c, '/' | '-') && fragment.ends_with(c)) {
            fragment.push(c);
        }
    }
    let cut: String = fragment.trim_matches(edge).chars().take(64).collect();
    let fragment = match cut.trim_end_matches(edge) {
        "" => "update",
        fragment => fragment,
    };
    if fragment.contains('/') {
        fragment.to_owned()
    } else {
        format!("feature/{fragment}")
    }
}

/// The subject's branch name, numbered until no part of it collides with an existing branch.
pub(super) fn unused<'a>(existing: impl Iterator<Item = &'a str>, subject: &str) -> String {
    let existing: HashSet<String> = existing.map(|name| name.trim().to_lowercase()).collect();
    let preferred = feature_name(subject);
    let parts: Vec<&str> = preferred.split('/').collect();
    let mut resolved = String::new();
    for (index, part) in parts.iter().enumerate() {
        let base = match resolved.as_str() {
            "" => (*part).to_owned(),
            resolved => format!("{resolved}/{part}"),
        };
        let taken = |candidate: &str| {
            let below = format!("{candidate}/");
            existing.contains(candidate)
                || (index + 1 == parts.len()
                    && existing.iter().any(|name| name.starts_with(&below)))
        };
        let mut candidate = base.clone();
        let mut suffix = 2;
        while taken(&candidate) {
            candidate = format!("{base}-{suffix}");
            suffix += 1;
        }
        resolved = candidate;
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::unused;

    #[test]
    fn names_follow_the_subject_and_avoid_existing_branches() {
        let none = std::iter::empty;
        assert_eq!(
            unused(none(), "Fix: Đặt lại tên!"),
            "feature/fix-dat-lai-ten"
        );
        assert_eq!(unused(none(), "fix/the thing"), "fix/the-thing");
        assert_eq!(unused(none(), "..."), "feature/update");
        let existing = ["Feature/add", "feature/add-2/x"];
        assert_eq!(unused(existing.into_iter(), "add"), "feature/add-3");
        assert_eq!(unused(["feature"].into_iter(), "add"), "feature-2/add");
    }
}
