fn main() -> Result<(), Box<dyn std::error::Error>> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--attach")
    {
        t3_migration_baseline::run_attached()
    } else {
        t3_migration_baseline::run_baseline()
    }
}
