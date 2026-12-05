use std::{cmp::Ordering, sync::LazyLock};

pub(crate) fn is_exact(version: &str) -> bool {
    static PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
        let number = r"(?:0|[1-9][0-9]*)";
        let identifier = format!(r"(?:{number}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)");
        regex::Regex::new(&format!(
            r"^{number}\.{number}\.{number}(?:-{identifier}(?:\.{identifier})*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
        ))
        .expect("valid service SemVer expression")
    });
    PATTERN.is_match(version)
}

/// Compare versions already validated by is_exact. Build metadata has no precedence.
pub(crate) fn compare(left: &str, right: &str) -> Ordering {
    fn parts(version: &str) -> (&str, Option<&str>) {
        let version = version.split('+').next().unwrap_or(version);
        version
            .split_once('-')
            .map_or((version, None), |(core, pre)| (core, Some(pre)))
    }
    let (core, pre) = parts(left);
    let (other_core, other_pre) = parts(right);
    let numeric = |left: &str, right: &str| (left.len(), left).cmp(&(right.len(), right));
    // Exact numeric components cannot contain leading zeros.
    for (left, right) in core.split('.').zip(other_core.split('.')) {
        let order = numeric(left, right);
        if order != Ordering::Equal {
            return order;
        }
    }
    let (Some(pre), Some(other_pre)) = (pre, other_pre) else {
        return pre.is_none().cmp(&other_pre.is_none());
    };
    for (left, right) in pre.split('.').zip(other_pre.split('.')) {
        let order = match (
            left.bytes().all(|b| b.is_ascii_digit()),
            right.bytes().all(|b| b.is_ascii_digit()),
        ) {
            (true, true) => numeric(left, right),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.cmp(right),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    pre.split('.').count().cmp(&other_pre.split('.').count())
}
