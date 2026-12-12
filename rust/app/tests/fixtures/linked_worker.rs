mod codex_compat;

use std::{
    env, fs,
    io::{self, Read},
};

fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "app-server") {
        codex_compat::run(&args);
        return;
    }
    assert_eq!(fs::read_to_string("workspace").unwrap(), "target-workspace");
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt).unwrap();
    assert!(prompt.contains("home-only instruction"));
    assert!(!prompt.contains("never-forwarded"));
    if args[0] == "exec" {
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--sandbox", "read-only"])
        );
        assert!(prompt.ends_with("fixture linked worker task"));
        println!(
            "{}",
            r#"{"type":"thread.started","thread_id":"12345678-1234-4abc-8123-123456789abc"}"#
        );
        println!(
            "{}",
            r#"{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Linked fixture result"}}"#
        );
        println!(
            "{}",
            r#"{"type":"turn.completed","usage":{"input_tokens":2,"output_tokens":2}}"#
        );
    } else {
        assert_eq!(args[0], "--print");
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--permission-mode", "manual"])
        );
        let task = prompt
            .split_once("\n\nRequested changes:\n")
            .map_or(prompt.as_str(), |(task, _)| task);
        assert!(task.ends_with("fixture linked Claude task"));
        println!(
            "{}",
            r#"{"type":"system","subtype":"init","session_id":"12345678-1234-4abc-8123-123456789abd"}"#
        );
        println!(
            "{}",
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Linked Claude result"}]}}"#
        );
        println!(
            "{}",
            r#"{"type":"result","subtype":"success","is_error":false,"result":"Linked Claude result","session_id":"12345678-1234-4abc-8123-123456789abd"}"#
        );
    }
}
