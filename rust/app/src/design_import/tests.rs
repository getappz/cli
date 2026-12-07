use super::*;
use std::fs;

const EXPORT: &str = include_str!(
    "../../../vendor/designflare/tests/fixtures/legacy/extraction-synthetic.sample.json"
);

#[test]
fn imports_designflare_export_without_selecting_or_overwriting_files() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("export.json"), EXPORT).unwrap();
    let imported = import(root.path(), "export.json").unwrap();
    assert_eq!(
        imported,
        serde_json::json!({"designFile":"DESIGN.md","tokensFile":"design.tokens.json"})
    );
    let design = fs::read_to_string(root.path().join("DESIGN.md")).unwrap();
    assert!(design.starts_with("---\n"));
    assert!(design.contains("colors:"));
    let tokens = fs::read_to_string(root.path().join("design.tokens.json")).unwrap();
    assert!(designflare_format::dtcg_validate::validate_tokens(&tokens).valid);
    assert!(import(root.path(), "export.json").is_err());
    assert_eq!(
        fs::read_to_string(root.path().join("DESIGN.md")).unwrap(),
        design
    );
}

#[test]
fn conflicts_and_invalid_exports_leave_the_workspace_intact() {
    let root = tempfile::tempdir().unwrap();
    let export = root.path().join("export.json");
    fs::write(&export, EXPORT).unwrap();
    let tokens = root.path().join("design.tokens.json");
    fs::write(&tokens, "existing").unwrap();
    assert!(import(root.path(), "export.json").is_err());
    assert!(!root.path().join("DESIGN.md").exists());
    assert_eq!(fs::read_to_string(&tokens).unwrap(), "existing");
    fs::remove_file(tokens).unwrap();
    for invalid in ["{", "{}", r#"{"unrelated":true}"#] {
        fs::write(&export, invalid).unwrap();
        assert!(import(root.path(), "export.json").is_err());
    }
    fs::File::create(&export)
        .unwrap()
        .set_len(MAX_EXPORT + 1)
        .unwrap();
    assert!(import(root.path(), "export.json").is_err());
    assert!(import(root.path(), "../export.json").is_err());
    assert!(!root.path().join("DESIGN.md").exists());
    assert!(!root.path().join("design.tokens.json").exists());
}
