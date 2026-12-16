use std::io::{self, BufRead, Write};

fn main() {
    let already_unsubscribed = std::env::args().any(|arg| arg == "--fixture-already-unsubscribed");
    let mut turn_number = 0;
    let mut output = io::stdout().lock();
    let mut delivered = false;
    let mut rejected = Vec::new();
    let mut unsubscribe_id = None;
    let mut _lifetime = None;
    for line in io::stdin().lock().lines() {
        let frame: serde_json::Value = serde_json::from_str(&line.unwrap()).unwrap();
        let finish = frame["method"] == "fixture/finish";
        if already_unsubscribed {
            let id = &frame["id"];
            let params = &frame["params"];
            let reply = match frame["method"].as_str() {
                Some("initialize") => serde_json::json!({}),
                Some("initialized") => continue,
                Some("thread/resume") => serde_json::json!({"thread":{"id":params["threadId"]}}),
                Some("thread/unsubscribe") => serde_json::json!({"status":"notSubscribed"}),
                Some("turn/start") => {
                    turn_number += 1;
                    let turn = format!("00000000-0000-4000-8000-{turn_number:012}");
                    writeln!(output, "{}", serde_json::json!({"id":id,"result":{"turn":{"id":turn}}})).unwrap();
                    writeln!(output, "{}", serde_json::json!({"method":"turn/completed","params":{
                        "threadId":params["threadId"],"turn":{"id":turn,"status":"completed"}}})).unwrap();
                    output.flush().unwrap();
                    continue;
                }
                Some("fixture/finish") => serde_json::json!({}),
                _ => panic!("Unexpected warm-turn fixture message: {frame}"),
            };
            writeln!(output, "{}", serde_json::json!({"id":id,"result":reply})).unwrap();
            output.flush().unwrap();
            if finish { return; }
            continue;
        }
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
