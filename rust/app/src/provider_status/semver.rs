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
pub(super) struct Semver {
    core: (u64, u64, u64),
    /// A release sorts after every prerelease of its version.
    release: bool,
    prerelease: Vec<Identifier>,
}

pub(super) fn semver(text: &str) -> Option<Semver> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
