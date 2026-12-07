use super::*;

#[test]
fn stores_ciphertext_and_preserves_exact_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vault.json");
    let passphrase = "a long, temporary test passphrase";
    create_vault(&path, passphrase).unwrap();
    let key = open_vault(&path, passphrase).unwrap();

    let value = " test-only secret\nwith spaces ";
    write_secret(&path, &key.dek, "demo", value).unwrap();

    assert!(
        !std::fs::read_to_string(&path)
            .unwrap()
            .contains(value.trim())
    );
    assert!(open_vault(&path, "incorrect").is_err());
    let reopened = open_vault(&path, passphrase).unwrap();
    assert_eq!(
        read_secret(&read_vault_body(&path).unwrap(), &reopened.dek, "demo")
            .unwrap()
            .as_str(),
        value
    );
    assert!(!valid_name("bad/name"));
}
