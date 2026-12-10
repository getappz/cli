//! Node's `parseSemver` and `compareSemverVersions` (packages/shared/src/semver.ts).

/// A prerelease identifier, ordered as `comparePrereleaseIdentifier` orders them: numbers before
/// text.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Identifier {
    Number(u128),
    Text(String),
}

/// `parseSemver` and `compareSemverVersions`: build metadata is dropped, a short version is padded
/// with zeros, and a prerelease sorts before its release.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Semver {
    core: (u64, u64, u64),
    /// A release sorts after every prerelease of its version.
    release: bool,
    prerelease: Vec<Identifier>,
}

pub(crate) fn semver(text: &str) -> Option<Semver> {
    let text = text.trim().split('+').next().unwrap_or_default();
    let (main, prerelease) = text.split_once('-').unwrap_or((text, ""));
    let mut segments: Vec<&str> = main
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    while !segments.is_empty() && segments.len() < 3 {
        segments.push("0");
    }
    let first = segments.first_mut()?;
    *first = first.strip_prefix('v').unwrap_or(first);
    let [major, minor, patch] = segments[..] else {
        return None;
    };
    let number = |s: &str| {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u64>().ok())?
    };
    let identifiers: Vec<Identifier> = prerelease
        .split('.')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| match s.bytes().all(|b| b.is_ascii_digit()) {
            true => s
                .parse()
                .map_or_else(|_| Identifier::Text(s.into()), Identifier::Number),
            false => Identifier::Text(s.into()),
        })
        .collect();
    Some(Semver {
        core: (number(major)?, number(minor)?, number(patch)?),
        release: identifiers.is_empty(),
        prerelease: identifiers,
    })
}

/// `satisfiesSemverRange`: whether `version` (its core only; a prerelease or build is ignored)
/// meets `range`, comparator sets joined by `||`, each of `^`, `>=`, `>`, `<=`, `<` or `=` (the
/// default) and a version with optional minor and patch.
pub(crate) fn satisfies_range(version: &str, range: &str) -> bool {
    static VERSION: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(\d+)(?:\.(\d+))?(?:\.(\d+))?(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$").unwrap()
    });
    static SPACED: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"(\^|>=|>|<=|<|=)\s+(v?\d)").unwrap());
    static COMPARATOR: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(\^|>=|>|<=|<|=)?\s*v?(\d+)(?:\.(\d+))?(?:\.(\d+))?$").unwrap()
    });
    let normalized = version.trim();
    let normalized = normalized.strip_prefix('v').unwrap_or(normalized);
    let Some(parts) = VERSION.captures(normalized) else {
        return false;
    };
    let number = |m: Option<regex::Match>| m.map_or(Some(0), |m| m.as_str().parse::<u64>().ok());
    let Some(version) = number(parts.get(1))
        .zip(number(parts.get(2)))
        .zip(number(parts.get(3)))
        .map(|((major, minor), patch)| (major, minor, patch))
    else {
        return false;
    };
    range.split("||").any(|group| {
        let group = SPACED.replace_all(group.trim(), "$1$2");
        let comparators: Vec<&str> = group.split_whitespace().collect();
        !comparators.is_empty()
            && comparators.iter().all(|comparator| {
                let Some(parts) = COMPARATOR.captures(comparator) else {
                    return false;
                };
                let Some(target) = number(parts.get(2))
                    .zip(number(parts.get(3)))
                    .zip(number(parts.get(4)))
                    .map(|((major, minor), patch)| (major, minor, patch))
                else {
                    return false;
                };
                let compared = version.cmp(&target);
                match parts.get(1).map_or("=", |m| m.as_str()) {
                    "^" if compared.is_lt() => false,
                    "^" if target.0 > 0 || parts.get(3).is_none() => version.0 == target.0,
                    "^" if target.1 > 0 || parts.get(4).is_none() => {
                        version.0 == 0 && version.1 == target.1
                    }
                    "^" => version.0 == 0 && version.1 == 0 && version.2 == target.2,
                    ">=" => compared.is_ge(),
                    ">" => compared.is_gt(),
                    "<=" => compared.is_le(),
                    "<" => compared.is_lt(),
                    _ => compared.is_eq(),
                }
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_match_like_satisfies_semver_range() {
        for (version, range, expected) in [
            ("1.5.22", ">=1.5.0 <2", true),
            ("1.4.9", ">=1.5.0 <2", false),
            ("2.0.0", ">=1.5.0 <2", false),
            ("1.4.5", "=1.4.5 || =1.4.1", true),
            ("1.4.1", "=1.4.5 || =1.4.1", true),
            ("1.4.2", "1.4.5 || 1.4.1", false),
            ("0.1.13", ">=0.1.10", true),
            ("0.1.9", ">=0.0.42 <0.1.10", true),
            ("v1.2.3-beta+b", ">= 1.2.3", true),
            ("1.3.0", "^1.2", true),
            ("0.3.1", "^0.3", true),
            ("0.4.0", "^0.3.1", false),
            ("1.2", "<1.2.1", true),
            ("x", ">=0", false),
            ("1.0.0", "~1", false),
            ("1.0.0", "", false),
        ] {
            assert_eq!(
                satisfies_range(version, range),
                expected,
                "{version} {range}"
            );
        }
    }

    #[test]
    fn semver_orders_like_compare_semver_versions() {
        let v = |text| semver(text).unwrap();
        assert!(v("0.152.9") < v("0.153.0"));
        assert!(v("0.153.0-alpha.1") < v("0.153.0"));
        assert!(v("0.153.0-alpha.1") < v("0.153.0-alpha.2"));
        assert!(v("0.153.0-alpha") < v("0.153.0-alpha.1"));
        assert!(v("0.153.0-1") < v("0.153.0-alpha"));
        assert!(v("1.2") == v("1.2.0+build"));
        assert!(v("v1.2.3") == v("1.2.3"));
        assert!(semver("1.2.3.4").is_none());
        assert!(semver("x.1.2").is_none());
    }
}
