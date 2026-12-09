use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

pub fn copy_fixture(name: &str, destination: &Path) {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    let bin_dir = BUILT.get_or_init(|| {
        let app = Path::new(env!("CARGO_MANIFEST_DIR"));
        let target = app.join("target/test-fixtures");
        let output = Command::new(env!("CARGO"))
            .current_dir(app)
            .args([
                "build",
                "--locked",
                "--offline",
                "--package",
                "t3-test-fixtures",
                "--bins",
                "--target-dir",
            ])
            .arg(&target)
            .env("CARGO_BUILD_BUILD_DIR", &target)
            .output()
            .expect("start Cargo for provider fixtures");
        assert!(
            output.status.success(),
            "building provider fixtures failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        target.join("debug")
    });
    let source = bin_dir.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    if fs::hard_link(&source, destination).is_err() {
        fs::copy(&source, destination).expect("copy provider fixture");
    }
}
