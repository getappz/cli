use std::io::{self, BufRead, Write};

fn main() {
    let mut output = io::stdout().lock();
    for line in io::stdin().lock().lines() {
        let frame: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let finish = frame["method"] == "fixture/finish";
        if frame["method"] == "thread/unsubscribe" {
            for notification in [
                serde_json::json!({"method":"model/rerouted","params":{"threadId":"child","toModel":"while-pooled"}}),
                serde_json::json!({"id":frame["id"],"result":{"status":"unsubscribed"}}),
                serde_json::json!({"method":"thread/closed","params":{"threadId":frame["params"]["threadId"]}}),
            ] {
                writeln!(output, "{notification}").unwrap();
            }
            output.flush().unwrap();
            continue;
        }
        if frame["method"] == "thread/resume" {
            for notification in [
                serde_json::json!({"method":"model/rerouted","params":{"threadId":"child","toModel":"during-resume"}}),
                serde_json::json!({"method":"model/rerouted","params":{"threadId":"foreign","toModel":"foreign"}}),
                serde_json::json!({"method":"turn/started","params":{"threadId":"child","turn":{"id":"stale"}}}),
                serde_json::json!({"id":frame["id"],"result":{"thread":{"id":frame["params"]["threadId"]}}}),
            ] {
                writeln!(output, "{notification}").unwrap();
            }
            output.flush().unwrap();
            continue;
        }
        assert!(finish || frame["method"] == "thread/read");
        writeln!(output, "{}", serde_json::json!({"id":frame["id"],"result":{}})).unwrap();
        output.flush().unwrap();
        if finish {
            return;
        }
    }
}
