//! A pull request's changed lines by kind. The path rules mirror
//! `packages/shared/src/changedFileKind.ts`; change both together.

use super::{
    READ_CACHE_TTL, github_graphql, github_token, operation_error, require_project, split_repo,
};
use regex::Regex;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::Path,
    sync::{LazyLock, Mutex, OnceLock},
    time::Instant,
};

const FILE_STATS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, $after: String) { repository(owner: $owner, name: $name) { pullRequest(number: $number) { files(first: 100, after: $after) { pageInfo { hasNextPage endCursor } nodes { path additions deletions } } } } }";
const MAX_PAGES: usize = 5;

const GENERATED_FILES: &[&str] = &[
    "bun.lock",
    "bun.lockb",
    "cargo.lock",
    "composer.lock",
    "deno.lock",
    "flake.lock",
    "gemfile.lock",
    "go.sum",
    "gradle.lockfile",
    "mix.lock",
    "npm-shrinkwrap.json",
    "package-lock.json",
    "packages.lock.json",
    "pipfile.lock",
    "pnpm-lock.yaml",
    "podfile.lock",
    "poetry.lock",
    "pubspec.lock",
    "uv.lock",
    "yarn.lock",
];
const GENERATED_DIRS: &[&str] = &["__generated__", "_generated", "generated"];
const MOCK_DIRS: &[&str] = &[
    "__fixtures__",
    "__mocks__",
    "__snapshots__",
    "fakes",
    "fixture",
    "fixtures",
    "mock",
    "mocks",
    "stubs",
    "testdata",
];
const TEST_DIRS: &[&str] = &[
    "__tests__",
    "__test__",
    "cypress",
    "e2e",
    "evals",
    "spec",
    "specs",
    "test",
    "tests",
];

static GENERATED_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\.generated\.|\.gen\.|\.g\.dart$|\.pb\.go$|_pb2(_grpc)?\.py$|\.pb\.(cc|h)$|\.min\.(js|css)$|\.([cm]?js|jsx|d\.[cm]?ts|css)\.map$)").unwrap()
});
static MOCK_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\.snap$|\.(mocks?|fixtures?|stubs?|fakes?)\.[^.]+$)").unwrap()
});
// Case-sensitive after the prefix: `MockClock.ts` is a mock, `Mockup.ts` is not.
static MOCK_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^([Mm]ocks?|[Ff]ixtures?|[Ss]tubs?|[Ff]akes?)([-_.A-Z]|$)").unwrap()
});
static TEST_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(\.(test|spec|e2e|eval|stories)\.[^.]+$|\.(test|spec)-d\.[cm]?[jt]sx?$|\.cy\.[cm]?[jt]sx?$|_(tests?|spec)\.[^.]+$|^test_.+\.py$|^conftest\.py$|^(vitest|jest)\.setup\.[^.]+$)").unwrap()
});
static CLASS_TEST_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(Tests?|Spec)\.(java|kt|kts|scala|groovy|cs|php|swift|m)$").unwrap()
});
static DOCS_NAME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\.(md|mdx|markdown|rst|adoc|txt)$").unwrap());
static NOT_DOCS_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(requirements.*|constraints.*|CMakeLists|robots|llms)\.txt$").unwrap()
});

fn classify(path: &str) -> &'static str {
    let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path));
    let in_dir = |set: &[&str]| {
        dirs.split('/')
            .any(|dir| set.contains(&dir.to_lowercase().as_str()))
    };
    if GENERATED_FILES.contains(&name.to_lowercase().as_str())
        || GENERATED_NAME.is_match(name)
        || in_dir(GENERATED_DIRS)
    {
        "generated"
    } else if MOCK_NAME.is_match(name) || MOCK_PREFIX.is_match(name) || in_dir(MOCK_DIRS) {
        "mocks"
    } else if TEST_NAME.is_match(name) || CLASS_TEST_NAME.is_match(name) || in_dir(TEST_DIRS) {
        "tests"
    } else if DOCS_NAME.is_match(name) && !NOT_DOCS_NAME.is_match(name) {
        "docs"
    } else {
        "code"
    }
}

fn summarize(files: &[Value]) -> Value {
    let mut lines: HashMap<&str, (u64, u64)> = HashMap::new();
    for file in files {
        let Some(path) = file["path"].as_str().filter(|path| !path.is_empty()) else {
            continue;
        };
        let held = lines.entry(classify(path)).or_default();
        held.0 += file["additions"].as_u64().unwrap_or(0);
        held.1 += file["deletions"].as_u64().unwrap_or(0);
    }
    let count = |kind: &str| {
        let (additions, deletions) = lines.get(kind).copied().unwrap_or_default();
        json!({ "additions": additions, "deletions": deletions })
    };
    json!({
        "code": count("code"),
        "tests": count("tests"),
        "mocks": count("mocks"),
        "generated": count("generated"),
        "docs": count("docs"),
    })
}

type Cache = Mutex<HashMap<(String, String, u64), (Value, Instant)>>;

pub(super) fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Null when the file list is too long to read whole, so no partial total is shown.
pub(super) fn change_breakdown(dir: &Path, payload: &Value) -> Result<Value, Value> {
    let project = require_project(dir, payload)?;
    let number = payload["number"].as_u64().unwrap_or(0);
    let key = (project.host.clone(), project.repository.clone(), number);
    if let Ok(held) = cache().lock() {
        if let Some((value, at)) = held.get(&key) {
            if at.elapsed() < READ_CACHE_TTL {
                return Ok(value.clone());
            }
        }
    }
    let token = github_token(dir, &project.host)?;
    let (owner, name) = split_repo(&project.repository)?;
    let mut files = Vec::new();
    let mut after = Value::Null;
    let mut breakdown = Value::Null;
    for _ in 0..MAX_PAGES {
        let data = github_graphql(
            &project.host,
            &token,
            FILE_STATS_QUERY,
            json!({ "owner": owner, "name": name, "number": number, "after": after }),
        )?;
        let pull_request = &data["repository"]["pullRequest"];
        if pull_request.is_null() {
            return Err(operation_error(
                "changeBreakdown",
                &format!("Pull request #{number} not found."),
            ));
        }
        let page = &pull_request["files"];
        files.extend(page["nodes"].as_array().into_iter().flatten().cloned());
        after = page["pageInfo"]["endCursor"].clone();
        if page["pageInfo"]["hasNextPage"] != true || after.is_null() {
            breakdown = summarize(&files);
            break;
        }
    }
    if let Ok(mut held) = cache().lock() {
        if held.len() >= 128 {
            held.clear();
        }
        held.insert(key, (breakdown.clone(), Instant::now()));
    }
    Ok(breakdown)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Cases and expected kinds follow `changedFileKind.test.ts`.
    #[test]
    fn sorts_files_by_path() {
        for (path, kind) in [
            ("src/app.ts", "code"),
            ("src/app.test.ts", "tests"),
            ("src/__tests__/app.ts", "tests"),
            ("src/FooTest.java", "tests"),
            ("src/Latest.java", "code"),
            ("src/MockClock.ts", "mocks"),
            ("src/Mockup.ts", "code"),
            ("tests/fixtures/a.json", "mocks"),
            ("Cargo.lock", "generated"),
            ("src/api.generated.ts", "generated"),
            ("dist/app.js.map", "generated"),
            ("docs/guide.md", "docs"),
            ("requirements-dev.txt", "code"),
        ] {
            assert_eq!(classify(path), kind, "{path}");
        }
    }

    #[test]
    fn totals_every_kind() {
        let summary = summarize(&[
            json!({"path":"a.ts","additions":2,"deletions":1}),
            json!({"path":"b.ts","additions":3,"deletions":0}),
            json!({"path":"a.test.ts","additions":5,"deletions":4}),
        ]);
        assert_eq!(summary["code"], json!({"additions":5,"deletions":1}));
        assert_eq!(summary["tests"], json!({"additions":5,"deletions":4}));
        assert_eq!(summary["docs"], json!({"additions":0,"deletions":0}));
    }
}
