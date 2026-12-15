use std::io::{self, BufRead, Write};

fn main() {
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let frame: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let finish = frame["method"] == "fixture/finish";
        assert!(finish || frame["method"] == "thread/read");
        writeln!(output, "{}", serde_json::json!({"id":frame["id"],"result":{}})).unwrap();
        output.flush().unwrap();
        if finish {
            return;
        }
    }
}
