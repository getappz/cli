use std::{env, fs, path::PathBuf};

fn main() {
    // Compile the server's registered migrations into the CLI, including names used to detect forks.
    let source = "../../apps/server/src/persistence/Migrations.ts";
    println!("cargo:rerun-if-changed={source}");
    let ts = fs::read_to_string(source).expect("read server migration registry");
    let entries = ts
        .split_once("const migrationEntries = [")
        .and_then(|(_, rest)| rest.split_once("] as const;"))
        .expect("expected the server migrationEntries table")
        .0;
    let mut manifest = String::from("&[");
    let mut last_id = 0;
    for row in entries
        .lines()
        .map(str::trim)
        .filter(|row| !row.is_empty() && !row.starts_with("//"))
    {
        let fields = row
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix("],"))
            .expect("expected a migration tuple");
        let mut fields = fields.split(',').map(str::trim);
        let id: i64 = fields
            .next()
            .unwrap()
            .parse()
            .expect("expected a numeric migration ID");
        let name = fields
            .next()
            .and_then(|s| s.strip_prefix('"')?.strip_suffix('"'))
            .expect("expected a migration name");
        assert!(
            id > last_id
                && !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        );
        assert!(fields.next().is_some_and(|s| !s.is_empty()) && fields.next().is_none());
        manifest.push_str(&format!("({id},{name:?}),"));
        last_id = id;
    }
    assert!(last_id > 0, "empty server migration registry");
    manifest.push(']');
    fs::write(
        PathBuf::from(env::var_os("OUT_DIR").unwrap()).join("migration_manifest.rs"),
        manifest,
    )
    .unwrap();
}
