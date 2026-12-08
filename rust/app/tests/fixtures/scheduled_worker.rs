mod codex_compat;

use std::io::Read;

fn main() {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "app-server") {
        codex_compat::run(&args);
        return;
    }
    assert_eq!(args[0], "exec");
    assert!(
        args.windows(2)
            .any(|args| args == ["--sandbox", "workspace-write"])
    );
    assert_eq!(std::fs::read_to_string("workspace").unwrap(), "Scheduled");
    let mut prompt = String::new();
    std::io::stdin().read_to_string(&mut prompt).unwrap();
    assert!(prompt.ends_with("Inspect the scheduled report"));
    println!(
        "{}",
        r#"{"type":"thread.started","thread_id":"12345678-1234-4abc-8123-123456789abc"}"#
    );
    println!(
        "{}",
        r#"{"type":"item.completed","item":{"id":"done","type":"agent_message","text":"Scheduled report checked"}}"#
    );
    println!(
        "{}",
        r#"{"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}"#
    );
}
