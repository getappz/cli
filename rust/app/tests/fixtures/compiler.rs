pub fn fixture_compiler() -> std::process::Command {
    let executable = std::env::current_exe().unwrap();
    let deps = executable.parent().unwrap();
    let serde = std::fs::read_dir(deps)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("libserde_json-") && name.ends_with(".rlib")
        })
        .max_by_key(|entry| {
            entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
        })
        .expect("Cargo built serde_json")
        .path();
    let mut command = std::process::Command::new("rustc");
    command
        .arg("-L")
        .arg(format!("dependency={}", deps.display()))
        .arg("--extern")
        .arg(format!("serde_json={}", serde.display()));
    command
}
