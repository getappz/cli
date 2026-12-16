use std::io::{self, BufRead, Write};

fn main() {
    let mut output = io::stdout().lock();
    let mut delivered = false;
    let mut rejected = Vec::new();
    let mut unsubscribe_id = None;
    let mut _lifetime = None;
    for line in io::stdin().lock().lines() {
        let frame: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let finish = frame["method"] == "fixture/finish";
        if frame["method"] == "fixture/lifetime" {
            _lifetime = Some(std::net::TcpStream::connect(frame["params"]["address"].as_str().unwrap()).unwrap());
            writeln!(output, "{}", serde_json::json!({"id":frame["id"],"result":{}})).unwrap();
            output.flush().unwrap();
            continue;
        }
        if frame["id"].as_str().is_some_and(|id| id.starts_with("rejected-")) && frame["method"].is_null() {
            assert_eq!(frame["error"]["code"], -32601);
            rejected.push(frame["id"].clone());
            continue;
        }
        if frame["method"] == "fixture/idle" {
            for notification in frame["params"]["frames"].as_array().unwrap() {
                writeln!(output, "{notification}").unwrap();
            }
            writeln!(output, "{}", serde_json::json!({"method":"fixture/drained"})).unwrap();
            output.flush().unwrap();
            continue;
        }
        if let Some(id) = unsubscribe_id
            && frame["id"] == id
            && frame["method"].is_null()
        {
            assert_eq!(frame["result"]["decision"], "accept");
            delivered = true;
            continue;
        }
        if frame["method"] == "fixture/verify" {
            writeln!(output, "{}", serde_json::json!({"id":frame["id"],"result":{"delivered":delivered,"rejected":rejected}})).unwrap();
            output.flush().unwrap();
            continue;
        }
        if frame["method"] == "fixture/complete" {
            writeln!(output, "{}", serde_json::json!({"method":"turn/completed","params":{"threadId":"child","turn":{"id":"child-turn","status":"completed"}}})).unwrap();
            output.flush().unwrap();
            continue;
        }
        if frame["method"] == "thread/unsubscribe" {
            unsubscribe_id = Some(frame["id"].as_u64().unwrap());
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
