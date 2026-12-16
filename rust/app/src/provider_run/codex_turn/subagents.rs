//! What the app server says about Codex native subagents on a parent turn's connection:
//! `collabAgentToolCall` (multi-agent v1), `subAgentActivity` (v2) and the child threads' own
//! notifications, as Node's `CodexAdapterV2` reads them.
use super::{AppServer, Event, Value, json};
use std::{collections::{HashMap, HashSet}, time::{Duration, Instant}};

#[derive(Default)]
pub(super) struct Subagents {
    children: HashSet<String>,
    parents: HashMap<String, String>,
    commands: HashMap<(String, String), Value>,
    /// Threads other than the parent with a turn in progress. A child's `turn/started` can
    /// arrive before the parent names it.
    working: HashSet<String>,
    active_turns: HashMap<String, String>,
    retired_turns: HashSet<(String, String)>,
    command_turns: HashMap<(String, String), String>,
    /// Pending model lookups: request id to child, and whether it is the `thread/resume` retry.
    lookups: HashMap<u64, (String, bool, Instant)>,
    selections: HashMap<String, Value>,
    idle_metadata: HashSet<String>,
    // Frames wait for their native turn, which can outlive the parent turn.
    pending: HashMap<String, Vec<(String, Value)>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    mod compiler {
        include!(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/compiler.rs"));
    }

    fn lookup_server() -> (tempfile::TempDir, AppServer) {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join(format!("codex_lookup{}", std::env::consts::EXE_SUFFIX));
        compiler::copy_fixture("codex_lookup", &executable);
        let server = AppServer::spawn(std::process::Command::new(executable)).unwrap();
        (dir, server)
    }

    fn drain_idle_fixture(server: &mut AppServer, frames: Value) -> Vec<Value> {
        server
            .send(json!({"method":"fixture/idle","params":{"frames":frames}}))
            .unwrap();
        let mut drained = Vec::new();
        loop {
            let frame = server.receive_fixture_frame();
            if frame["method"] == "fixture/drained" {
                return drained;
            }
            drained.push(frame);
        }
    }

    fn ready_idle_fixture(idle: &mut super::super::Idle) {
        // The marker follows the unsubscribe reply and thread/closed on the fixture's stdout.
        idle.ready_frames
            .extend(drain_idle_fixture(&mut idle.server, json!([])));
        assert!(idle.ready(&mut || true));
    }

    #[test]
    fn warm_turn_reuses_process_when_thread_was_already_unsubscribed() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join(format!("codex_lookup{}", std::env::consts::EXE_SUFFIX));
        compiler::copy_fixture("codex_lookup", &executable);
        let mut turn = lookup_turn(dir.path());
        turn.executable = executable;
        turn.launch_args.push("--fixture-already-unsubscribed".into());
        let pool = super::super::Pool::default();
        let run = |ordinal, turn: &super::super::Turn| {
            super::super::run(
                &pool, ("codex", "parent", ordinal), turn, || true, || false,
                |_| Ok(None), || Ok(None), |_| Ok(()),
            ).unwrap()
        };

        let first = run(1, &turn);
        {
            let mut entries = pool.idle.lock().unwrap();
            let entry = entries.front_mut().unwrap();
            let reply = entry.server.receive_fixture_frame();
            assert!(entry.is_unsubscribe_response(&reply));
            assert_eq!(reply["result"]["status"], "notSubscribed");
            entry.ready_frames.push_back(reply);
        }
        turn.resume = Some(first.session_id.clone());
        let second = run(2, &turn);
        assert_eq!(first.session_id, second.session_id);
        assert_eq!(first.cursor.as_deref(), Some("00000000-0000-4000-8000-000000000001"));
        assert_eq!(
            second.cursor.as_deref(), Some("00000000-0000-4000-8000-000000000002"),
            "second turn should increment the same app-server's counter",
        );
        pool.idle.lock().unwrap().pop_front().unwrap().server.finish_lookup_fixture();
    }

    #[test]
    fn exited_pool_settles_children_and_requests_before_releasing_only_its_process() {
        use super::super::{Key, PendingRequest, Pool};
        let (dir, server) = lookup_server();
        let key = Key {
            instance: "codex".into(),
            preview_thread_id: None,
            cwd: dir.path().into(),
            executable: std::env::current_exe().unwrap(),
            environment: Vec::new(),
            launch_args: Vec::new(),
        };
        let pool = Pool::default();
        let mut agents = Subagents::default();
        for child in ["child", "sibling"] {
            agents.children.insert(child.into());
            agents
                .notification(
                    "turn/started",
                    &json!({"threadId":child,"turn":{"id":format!("{child}-turn")}}),
                    &mut |_| Ok(()),
                )
                .unwrap();
        }
        pool.put(key.clone(), server, "parent".into(), "owner", 7, agents);
        {
            let mut idle = pool.idle.lock().unwrap();
            let entry = &mut idle[0];
            ready_idle_fixture(entry);
            entry.requests.insert(
                "pending".into(),
                PendingRequest {
                    wire_id: json!(88),
                    kind: "command",
                    method: "approval",
                    params: json!({}),
                },
            );
            entry.server.finish_lookup_fixture();
        }
        let (_peer_dir, peer) = lookup_server();
        pool.put(
            key.clone(),
            peer,
            "peer-parent".into(),
            "peer",
            8,
            Subagents::default(),
        );
        for session in ["parent", "peer-parent"] {
            pool.approvals.lock().unwrap().insert(
                (key.clone(), session.into()),
                ("full-access".into(), Default::default()),
            );
        }
        ready_idle_fixture(&mut pool.idle.lock().unwrap()[1]);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        {
            let mut idle = pool.idle.lock().unwrap();
            let server = &mut idle[1].server;
            let id = server.next_id();
            server.request(json!({"id":id,"method":"fixture/lifetime","params":{"address":listener.local_addr().unwrap().to_string()}}), id,
                Instant::now() + Duration::from_secs(10), &mut || true).unwrap();
        }
        let (mut lifetime, _) = listener.accept().unwrap();
        lifetime
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut events = Vec::new();
        let mut fail_once = true;
        assert!(
            pool.poll_idle(
                |tid, _, event| {
                    if let Event::Subagent(change) = event {
                        if change["type"] == "status" && fail_once {
                            fail_once = false;
                            return Err("writer unavailable".into());
                        }
                        events.push((tid.to_owned(), change.clone()));
                    }
                    Ok(())
                },
                |_, _, _| Ok(None)
            )
            .is_err()
        );
        assert_eq!(
            pool.idle.lock().unwrap().len(),
            2,
            "failed persistence must retain cleanup"
        );
        assert_eq!(pool.approvals.lock().unwrap().len(), 2);
        pool.prune();
        pool.poll_idle(
            |tid, ordinal, event| {
                if let Event::Subagent(change) = event {
                    events.push((tid.to_owned(), change.clone()));
                }
                assert!(matches!((tid, ordinal), ("owner", 7) | ("peer", 8)));
                Ok(())
            },
            |_, _, _| panic!("dead process request must not be polled again"),
        )
        .unwrap();
        for child in ["child", "sibling"] {
            assert_eq!(
                events
                    .iter()
                    .filter(|(tid, change)| tid == "owner"
                        && change["thread"] == child
                        && change["status"] == "failed"
                        && change["turn"] == format!("{child}-turn"))
                    .count(),
                1
            );
        }
        assert!(events.iter().any(|(tid, change)| tid == "owner"
            && change["type"] == "process-exited"
            && change["requests"] == json!(["pending"])));
        pool.release_thread("owner", 7);
        pool.release_thread("peer", 7);
        pool.release_instance("unrelated-instance");
        assert_eq!(pool.approvals.lock().unwrap().len(), 2);
        let mut idle = pool.idle.lock().unwrap();
        assert_eq!(idle.len(), 1);
        assert_eq!(idle[0].thread_id, "peer");
        assert!(idle[0].server.running());
        drop(idle);
        pool.release_thread("peer", 8);
        use std::io::Read;
        match lifetime.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
            result => panic!("final release did not terminate its process: {result:?}"),
        }
        assert!(pool.idle.lock().unwrap().is_empty());
        assert_eq!(pool.approvals.lock().unwrap().len(), 1);
    }

    #[test]
    fn continuing_child_keeps_approval_ownership_across_root_reset() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        agents.notification(
            "turn/started",
            &json!({"threadId":"child","turn":{"id":"original-child-turn"}}),
            &mut |_| Ok(()),
        ).unwrap();
        let current = json!({"threadId":"child","turnId":"original-child-turn"});
        let stale = json!({"threadId":"child","turnId":"older-child-turn"});
        assert_eq!(agents.approval_owner(&current, false).as_deref(), Some("child"));
        assert!(agents.approval_owner(&stale, false).is_none());

        // Completed and failed roots can settle while this native child turn continues.
        agents.next_turn();
        assert!(agents.approval_owner(&stale, false).is_none());
        assert_eq!(
            agents.approval_owner(&current, false).as_deref(),
            Some("child"),
            "root reset must retain the continuing child's original owner",
        );
    }

    #[test]
    fn retired_turns_cannot_reclaim_children_or_discard_future_frames() {
        let mut agents = Subagents::default();
        agents.children.extend(["child".into(), "sibling".into()]);
        let (_dir, mut server) = lookup_server();
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event {
                events.push(value.clone());
            }
            Ok(())
        };
        agents
            .route(
                &mut server,
                "turn/started",
                &json!({"threadId":"sibling","turn":{"id":"peer"}}),
                &mut emit,
            )
            .unwrap();
        for (current, next) in [("one", "two"), ("two", "three")] {
            if current == "two" {
                assert!(agents.route(&mut server, "turn/started",
                    &json!({"threadId":"child","turn":{"id":current}}),
                    &mut |_| Err("writer unavailable".into())).is_err());
            }
            agents
                .route(
                    &mut server,
                    "turn/started",
                    &json!({"threadId":"child","turn":{"id":current}}),
                    &mut emit,
                )
                .unwrap();
            agents
                .route(
                    &mut server,
                    "item/agentMessage/delta",
                    &json!({"threadId":"child","turnId":next,"itemId":"reply","delta":next}),
                    &mut emit,
                )
                .unwrap();
            agents.route(&mut server, "item/completed", &json!({"threadId":"child","turnId":next,
                "item":{"id":format!("spawn-{next}"),"type":"collabAgentToolCall","tool":"spawnAgent",
                    "receiverThreadIds":[format!("nested-{next}")],"model":"offline"}}), &mut emit).unwrap();
            agents
                .route(
                    &mut server,
                    "turn/completed",
                    &json!({"threadId":"child","turn":{"id":current,"status":"completed"}}),
                    &mut emit,
                )
                .unwrap();
            assert!(
                !agents.awaiting_registration(&json!({"threadId":"child","turnId":current}), false),
                "retired request must not wait for another start"
            );
            agents
                .route(
                    &mut server,
                    "turn/started",
                    &json!({"threadId":"child","turn":{"id":current}}),
                    &mut emit,
                )
                .unwrap();
            assert!(
                agents
                    .approval_owner(&json!({"threadId":"child","turnId":current}), false)
                    .is_none(),
                "retired start reclaimed ownership"
            );
            assert!(
                agents.awaiting_registration(&json!({"threadId":"child","turnId":next}), false)
            );
        }
        agents
            .route(
                &mut server,
                "turn/started",
                &json!({"threadId":"child","turn":{"id":"three"}}),
                &mut emit,
            )
            .unwrap();
        assert_eq!(
            agents
                .approval_owner(&json!({"threadId":"child","turnId":"three"}), false)
                .as_deref(),
            Some("child")
        );
        assert!(
            agents
                .approval_owner(&json!({"threadId":"parent","turnId":"three"}), false)
                .is_none()
        );
        assert!(
            agents
                .approval_owner(&json!({"threadId":"sibling","turnId":"three"}), false)
                .is_none()
        );
        assert_eq!(
            agents
                .approval_owner(&json!({"threadId":"sibling","turnId":"peer"}), false)
                .as_deref(),
            Some("sibling")
        );
        for turn in ["two", "three"] {
            assert_eq!(agents.parents.get(&format!("nested-{turn}")).map(String::as_str), Some("child"));
        }
        let messages: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "message")
            .map(|event| event["text"].clone())
            .collect();
        assert_eq!(messages, vec![json!("two"), json!("three")]);
        server.finish_lookup_fixture();
    }

    #[test]
    fn pooled_child_activity_and_response_keep_original_owner() {
        use super::super::{Key, Pool};
        let (dir, server) = lookup_server();
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        agents.children.insert("sibling".into());
        let pool = Pool::default();
        let key = Key {
            instance: "codex".into(), preview_thread_id: None, cwd: dir.path().into(),
            executable: std::env::current_exe().unwrap(), environment: Vec::new(), launch_args: Vec::new(),
        };
        pool.put(key.clone(), server, "parent".into(), "original-app-thread", 7, agents);
        assert!(pool.take(&key).is_none(), "native children retain their originating process owner");
        let mut idle = pool.idle.lock().unwrap().pop_front().unwrap();
        ready_idle_fixture(&mut idle);
        let unsubscribe = idle.unsubscribe;
        // A peer barrier makes every frame available before the bounded dispatcher pass.
        idle.deferred_frames.extend(drain_idle_fixture(&mut idle.server, json!([
            {"method":"turn/started","params":{"threadId":"child","turn":{"id":"child-turn"}}},
            {"method":"item/agentMessage/delta","params":{"threadId":"child","turnId":"child-turn","itemId":"reply","delta":"idle reply"}},
            {"id":"rejected-parent","method":"item/commandExecution/requestApproval","params":{"threadId":"parent","turnId":"child-turn"}},
            {"id":"rejected-sibling","method":"item/commandExecution/requestApproval","params":{"threadId":"sibling","turnId":"child-turn"}},
            {"id":"rejected-stale","method":"item/commandExecution/requestApproval","params":{"threadId":"child","turnId":"stale"}},
            {"id":unsubscribe,"method":"item/commandExecution/requestApproval","params":{"threadId":"child","turnId":"child-turn","itemId":"command","command":"echo offline"}}
        ])));
        pool.idle.lock().unwrap().push_back(idle);
        let mut events = Vec::new();
        assert!(pool.poll_idle(|_, _, _| Err("writer unavailable".into()), |_, _, _| Ok(None)).is_err());
        pool.poll_idle(|thread, ordinal, event| {
            assert_eq!((thread, ordinal), ("original-app-thread", 7));
            events.push(event.clone());
            Ok(())
        }, |_, _, _| Ok(None)).unwrap();
        let request = events.iter().find_map(|event| match event {
            Event::Request { id, params, .. } => {
                assert_eq!(params["approvalOwnerThreadId"], "child");
                Some(id.clone())
            }
            _ => None,
        }).expect("idle child approval sharing the unsubscribe reply ID was discarded");
        assert!(events.iter().any(|event| matches!(event, Event::Subagent(value) if value["type"] == "message" && value["thread"] == "child")));
        {
            let idle = pool.idle.lock().unwrap();
            let agents = &idle[0].subagents;
            assert!(agents.approval_owner(&json!({"threadId":"parent","turnId":"child-turn"}), false).is_none());
            assert!(agents.approval_owner(&json!({"threadId":"sibling","turnId":"child-turn"}), false).is_none());
            assert!(agents.approval_owner(&json!({"threadId":"child","turnId":"stale"}), false).is_none());
        }
        assert!(pool.take(&key).is_none(), "pending response must retain its process");
        // Every cached peer is busy: capacity pressure must preserve their owners too.
        for index in 0..super::super::IDLE_LIMIT {
            let (_dir, server) = lookup_server();
            let mut peer = Subagents::default();
            peer.children.insert("peer-child".into());
            peer.notification("turn/started", &json!({"threadId":"peer-child","turn":{"id":"peer-turn"}}), &mut |_| Ok(())).unwrap();
            pool.put(key.clone(), server, "peer-parent".into(), "peer-app-thread", index as i64, peer);
        }
        {
            let mut idle = pool.idle.lock().unwrap();
            assert_eq!(idle.len(), super::super::IDLE_LIMIT + 1, "capacity evicted pending child work");
            assert_eq!(idle[0].thread_id, "original-app-thread");
            while idle.len() > 1 { idle.pop_back().unwrap().server.finish_lookup_fixture(); }
        }
        pool.idle.lock().unwrap()[0].since = Instant::now() - super::super::IDLE_TIMEOUT;
        pool.prune();
        assert_eq!(pool.idle.lock().unwrap().len(), 1, "lease expiry killed a pending child response");
        pool.poll_idle(|_, _, _| Ok(()), |thread, ordinal, id| {
            assert_eq!((thread, ordinal, id), ("original-app-thread", 7, request.as_str()));
            Ok(Some(json!({"decision":"accept"})))
        }).unwrap();
        pool.idle.lock().unwrap()[0].since = Instant::now() - super::super::IDLE_TIMEOUT;
        pool.prune();
        assert_eq!(pool.idle.lock().unwrap().len(), 1, "lease expiry killed a working child");
        let mut idle = pool.idle.lock().unwrap().pop_front().unwrap();
        let id = idle.server.next_id();
        let verified = idle.server.request(json!({"id":id,"method":"fixture/verify"}), id,
            Instant::now() + Duration::from_secs(10), &mut || true).unwrap();
        assert_eq!(verified, json!({"delivered":true,"rejected":["rejected-parent","rejected-sibling","rejected-stale"]}));
        idle.server.send(json!({"method":"fixture/complete"})).unwrap();
        let completed = idle.server.receive_fixture_frame();
        idle.deferred_frames.push_back(completed);
        pool.idle.lock().unwrap().push_back(idle);
        pool.poll_idle(|thread, ordinal, event| {
            assert_eq!((thread, ordinal), ("original-app-thread", 7));
            if let Event::Subagent(value) = event { events.push(Event::Subagent(value.clone())); }
            else { panic!("child completion escaped into parent events"); }
            Ok(())
        }, |_, _, _| panic!("response delivered twice")).unwrap();
        assert!(events.iter().any(|event| matches!(event, Event::Subagent(value) if value["type"] == "status" && value["thread"] == "child" && value["status"] == "completed")));
        assert_eq!(events.iter().filter(|event| matches!(event, Event::Request { .. })).count(), 1);
        assert!(pool.take(&key).is_none(), "completed children still retain their originating owner");
        let (_survivor_dir, survivor) = lookup_server();
        pool.put(key.clone(), survivor, "other-parent".into(), "other-app-thread", 8, Subagents::default());
        {
            let mut idle = pool.idle.lock().unwrap();
            idle[0].since = Instant::now() - super::super::IDLE_TIMEOUT;
            ready_idle_fixture(&mut idle[1]);
        }
        pool.prune();
        let idle = pool.idle.lock().unwrap();
        assert_eq!(idle.len(), 1, "settled child lease must expire independently");
        assert_eq!(idle[0].thread_id, "other-app-thread");
        drop(idle);
        for index in 0..super::super::IDLE_LIMIT {
            let (_dir, server) = lookup_server();
            pool.put(key.clone(), server, "settled-parent".into(), "settled-peer", index as i64, Subagents::default());
        }
        let mut idle = pool.idle.lock().unwrap();
        assert_eq!(idle.len(), super::super::IDLE_LIMIT, "settled cache must remain bounded");
        assert!(idle.iter().all(|entry| entry.thread_id == "settled-peer"));
        while let Some(mut entry) = idle.pop_front() { entry.server.finish_lookup_fixture(); }
    }

    #[test]
    fn pooled_metadata_publishes_without_starting_another_turn() {
        use super::super::{Key, Pool};
        let (dir, server) = lookup_server();
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        let pool = Pool::default();
        let key = Key {
            instance: "codex".into(), preview_thread_id: None, cwd: dir.path().into(),
            executable: std::env::current_exe().unwrap(), environment: Vec::new(), launch_args: Vec::new(),
        };
        pool.put(key.clone(), server, "parent".into(), "app-thread", 7, agents);
        // Drain through the fixture's unsubscribe acknowledgement, without starting a turn.
        let mut idle = pool.idle.lock().unwrap().pop_front().unwrap();
        ready_idle_fixture(&mut idle);
        pool.idle.lock().unwrap().push_back(idle);
        assert!(pool.poll_idle(|_, _, _| Err("writer unavailable".into()), |_, _, _| Ok(None)).is_err());
        let mut events = Vec::new();
        pool.poll_idle(|thread, ordinal, event| {
            assert_eq!((thread, ordinal), ("app-thread", 7));
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        }, |_, _, _| Ok(None)).unwrap();
        assert_eq!(events, vec![json!({"type":"model","thread":"child","model":"while-pooled"})]);
        pool.poll_idle(|_, _, _| panic!("metadata published twice"), |_, _, _| Ok(None)).unwrap();
        pool.idle.lock().unwrap().pop_front().unwrap().server.finish_lookup_fixture();
    }

    fn lookup_turn(cwd: &std::path::Path) -> super::super::Turn {
        super::super::Turn {
            environment: Vec::new(), launch_args: Vec::new(), local_acp: None, provider: super::super::Provider::Codex,
            executable: std::env::current_exe().unwrap(), cwd: cwd.to_owned(), model: None, effort: None,
            service_tier: None, runtime_mode: "full-access".into(), plan: false, prompt: "hi".into(),
            resume: Some("11111111-1111-4111-8111-111111111111".into()),
            fork_session: false, preview_thread_id: None, delivery_scope: None,
            skill_state_dir: None, user_mcp_servers: Vec::new(), antigravity: None, instance: None, cursor: None,
            resume_cursor: None, images: Vec::new(), preview: None,
        }
    }

    #[test]
    fn warm_resume_retains_child_metadata_before_its_reply() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        let (dir, mut server) = lookup_server();
        let turn = lookup_turn(dir.path());
        super::super::open_thread(&mut server, &turn, "dangerFullAccess", Instant::now() + Duration::from_secs(5), &mut || true, &mut agents).unwrap();
        server.finish_lookup_fixture();
        agents.next_turn();
        let mut events = Vec::new();
        agents.replay_idle_metadata(&mut |event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        }).unwrap();
        assert_eq!(events, vec![json!({"type":"model","thread":"child","model":"during-resume"})]);
        assert!(agents.approval_owner(&json!({"threadId":"child","turnId":"stale"}), false).is_none());
        agents.replay_idle_metadata(&mut |_| panic!("metadata published twice")).unwrap();
    }

    #[test]
    fn idle_metadata_survives_reopen_without_carrying_activity() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        agents.selections.insert("child".into(), json!({"type":"model","thread":"child","model":"old","effort":"low","tier":"fast"}));
        for frame in [
            json!({"method":"thread/settings/updated","params":{"threadId":"child","threadSettings":{"model":"idle","effort":null}}}),
            json!({"method":"model/rerouted","params":{"threadId":"child","toModel":"latest"}}),
            json!({"method":"model/rerouted","params":{"threadId":"unrelated","toModel":"foreign"}}),
            json!({"method":"turn/started","params":{"threadId":"child","turn":{"id":"old"}}}),
            json!({"method":"item/agentMessage/delta","params":{"threadId":"child","delta":"stale"}}),
        ] {
            agents.idle_notification(&frame).unwrap();
        }
        agents.next_turn();
        let mut reopened = Vec::new();
        agents.replay_idle_metadata(&mut |event| {
            if let Event::Subagent(value) = event { reopened.push(value.clone()); }
            Ok(())
        }).unwrap();
        assert_eq!(reopened, vec![agents.selections["child"].clone()]);
        agents.replay_idle_metadata(&mut |_| panic!("idle metadata replayed twice")).unwrap();
        assert_eq!(agents.selections["child"]["model"], "latest");
        assert_eq!(agents.selections["child"]["effort"], Value::Null);
        assert_eq!(agents.selections["child"]["tier"], "fast");
        assert!(!agents.selections.contains_key("unrelated"));
        assert!(agents.pending.is_empty());
        assert!(agents.idle());
        assert!(agents.approval_owner(&json!({"threadId":"child","turnId":"old"}), false).is_none());
        let mut events = Vec::new();
        agents.notification("turn/started", &json!({"threadId":"child","turn":{"id":"new"}}), &mut |event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        }).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "turn");
        assert_eq!(events[0]["turn"], "new");
        agents.parents.insert("child".into(), "outer".into());
        agents.idle_notification(&json!({"method":"model/rerouted","params":{"threadId":"child","toModel":"nested"}})).unwrap();
        agents.next_turn();
        let mut nested = Vec::new();
        agents.replay_idle_metadata(&mut |event| {
            if let Event::Subagent(value) = event { nested.push(value.clone()); }
            Ok(())
        }).unwrap();
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0]["owners"], json!(["outer"]));
        assert_eq!(nested[0]["model"], "nested");
        assert!(!agents.idle());
        assert_eq!(agents.approval_owner(&json!({"threadId":"child","turnId":"new"}), false).as_deref(), Some("outer"));
    }

    #[test]
    fn preregistration_approval_waits_only_for_an_observed_native_turn() {
        let mut agents = Subagents::default();
        let params = json!({"threadId":"child","turnId":"turn"});
        assert!(!agents.awaiting_registration(&params, false));
        agents.notification("turn/started", &json!({"threadId":"child","turn":{"id":"turn"}}), &mut |_| Ok(())).unwrap();
        assert!(agents.awaiting_registration(&params, false));
        assert!(!agents.awaiting_registration(&json!({"threadId":"child","turnId":"stale"}), false));
        assert!(!agents.awaiting_registration(&json!({"threadId":"other","turnId":"turn"}), false));
        assert!(agents.awaiting_registration(&json!({"conversationId":"child"}), true));
        let frame = json!({"id":71,"method":"item/fileChange/requestApproval","params":params});
        let now = Instant::now();
        let mut requests = super::super::early_requests::EarlyRequests::default();
        requests.insert(frame.clone(), now);
        assert!(requests.take(now, |frame| agents.approval_owner(&frame["params"], false).is_some()).is_none());
        agents.children.insert("child".into());
        agents.active_turns.insert("child".into(), "turn".into());
        assert_eq!(requests.take(now, |frame| agents.approval_owner(&frame["params"], false).is_some()), Some(frame));
        assert!(!agents.awaiting_registration(&params, false));
        agents.next_turn();
        assert!(agents.awaiting_registration(&params, false));
        assert!(agents.approval_owner(&params, false).is_none());
    }

    #[test]
    fn known_child_approval_waits_for_its_turn_started() {
        let mut agents = Subagents::default();
        agents.children.extend(["child".into(), "nested".into()]);
        agents.parents.insert("nested".into(), "child".into());
        agents.notification("turn/started", &json!({"threadId":"nested","turn":{"id":"stale"}}), &mut |_| Ok(())).unwrap();
        agents.notification("turn/completed", &json!({"threadId":"nested","turn":{"id":"stale","status":"completed"}}), &mut |_| Ok(())).unwrap();
        let frame = json!({"id":"wire-early","method":"item/fileChange/requestApproval",
            "params":{"threadId":"nested","turnId":"next","itemId":"file"}});
        let params = &frame["params"];
        assert!(agents.awaiting_registration(params, false));
        assert!(agents.approval_owner(params, false).is_none());
        assert!(!agents.awaiting_registration(&json!({"threadId":"unknown","turnId":"next"}), false));
        assert!(!agents.awaiting_registration(&json!({"threadId":"nested","turnId":""}), false));
        assert!(!agents.awaiting_registration(&json!({"conversationId":"nested"}), true));
        let now = Instant::now();
        let mut requests = super::super::early_requests::EarlyRequests::default();
        requests.insert(frame.clone(), now);
        assert!(requests.take(now, |frame| agents.approval_owner(&frame["params"], false).is_some()).is_none());
        agents.notification("turn/started", &json!({"threadId":"nested","turn":{"id":"next"}}), &mut |_| Ok(())).unwrap();
        assert_eq!(agents.approval_owner(params, false).as_deref(), Some("child"));
        assert_eq!(requests.take(now, |frame| agents.approval_owner(&frame["params"], false).is_some()), Some(frame.clone()));
        assert!(!agents.awaiting_registration(&json!({"threadId":"nested","turnId":"stale"}), false));
        agents.next_turn();
        requests.insert(frame.clone(), now);
        assert_eq!(requests.take(now + Duration::from_secs(5), |_| false), Some(frame));
        assert!(requests.is_empty());
    }
    #[test]
    fn approvals_require_the_active_child_turn_and_use_the_outermost_owner() {
        let mut agents = Subagents::default();
        agents.children.extend(["child".into(), "nested".into()]);
        agents.parents.insert("nested".into(), "child".into());
        agents.active_turns.insert("nested".into(), "new".into());
        assert_eq!(
            agents
                .approval_owner(&json!({"threadId":"nested","turnId":"new"}), false)
                .as_deref(),
            Some("child")
        );
        assert!(
            agents
                .approval_owner(&json!({"threadId":"nested","turnId":"old"}), false)
                .is_none()
        );
        assert!(
            agents
                .approval_owner(&json!({"threadId":"unknown","turnId":"new"}), false)
                .is_none()
        );
        assert!(
            agents
                .approval_owner(&json!({"threadId":"child","turnId":"new"}), false)
                .is_none()
        );
        assert_eq!(
            agents
                .approval_owner(&json!({"conversationId":"nested"}), true)
                .as_deref(),
            Some("child")
        );
        agents.next_turn();
        assert!(
            agents
                .approval_owner(&json!({"conversationId":"nested"}), true)
                .is_none()
        );
    }

    #[test]
    fn late_child_completion_does_not_end_a_newer_native_turn() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event {
                events.push(value.clone());
            }
            Ok(())
        };
        for (method, turn) in [
            ("turn/started", "old"),
            ("turn/started", "new"),
            ("turn/completed", "old"),
        ] {
            agents
                .notification(
                    method,
                    &json!({"threadId":"child","turn":{"id":turn,"status":"completed"}}),
                    &mut emit,
                )
                .unwrap();
        }
        assert!(
            !agents.idle(),
            "an old turn must not release the active child"
        );
        assert_eq!(events.len(), 2);
        agents
            .notification(
                "turn/completed",
                &json!({"threadId":"child","turn":{"id":"new","status":"completed"}}),
                &mut |_: &Event| Ok(()),
            )
            .unwrap();
        assert!(agents.idle());
        agents.next_turn();
        let mut after_reset = Vec::new();
        for (method, params) in [
            (
                "item/agentMessage/delta",
                json!({"threadId":"child","turnId":"next","itemId":"message","delta":"deferred"}),
            ),
            (
                "turn/completed",
                json!({"threadId":"child","turn":{"id":"old","status":"completed"}}),
            ),
        ] {
            agents
                .notification(method, &params, &mut |event| {
                    if let Event::Subagent(value) = event {
                        after_reset.push(value.clone());
                    }
                    Ok(())
                })
                .unwrap();
        }
        assert!(
            after_reset.is_empty(),
            "reset child ownership must reject stale completion"
        );
        agents
            .notification(
                "turn/started",
                &json!({"threadId":"child","turn":{"id":"next"}}),
                &mut |event| {
                    if let Event::Subagent(value) = event {
                        after_reset.push(value.clone());
                    }
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(after_reset.len(), 2);
        assert_eq!(after_reset[0]["type"], "turn");
        assert_eq!(after_reset[1]["text"], "deferred");
        assert!(!agents.idle());
    }

    #[test]
    fn nested_activity_registers_and_replays_descendants_under_their_owner() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        let (_fixture, mut server) = lookup_server();
        let mut events = Vec::new();
        for (method, params) in [
            ("item/agentMessage/delta", json!({"threadId":"grandchild","itemId":"reply","delta":"early"})),
            ("item/started", json!({"threadId":"child","item":{"id":"nested","type":"subAgentActivity","kind":"started","agentThreadId":"grandchild","agentPath":"worker"}})),
            ("item/completed", json!({"threadId":"child","item":{"id":"nested","type":"subAgentActivity","kind":"started","agentThreadId":"grandchild"}})),
            ("item/completed", json!({"threadId":"grandchild","item":{"id":"deep","type":"collabAgentToolCall","tool":"spawnAgent","receiverThreadIds":["deep"],"model":"test"}})),
            ("item/agentMessage/delta", json!({"threadId":"deep","itemId":"reply","delta":"deep reply"})),
            ("turn/completed", json!({"threadId":"grandchild","turn":{"status":"completed"}})),
        ] {
            agents.route(&mut server, method, &params, &mut |event| {
                if let Event::Subagent(value) = event { events.push(value.clone()); }
                Ok(())
            }).unwrap();
        }
        assert_eq!(events.len(), 5);
        assert_eq!(events[0]["type"], "spawn");
        assert_eq!(events[0]["owners"], json!(["child"]));
        assert_eq!(events[1]["text"], "early");
        assert_eq!(events[1]["owners"], json!(["child"]));
        assert_eq!(events[2]["owners"], json!(["child", "grandchild"]));
        assert_eq!(events[3]["text"], "deep reply");
        assert_eq!(events[3]["owners"], json!(["child", "grandchild"]));
        assert_eq!(events[4]["status"], "completed");
        server.finish_lookup_fixture();
        agents.next_turn();
        assert_eq!(agents.parents["deep"], "grandchild");
    }

    #[test]
    fn resumed_session_routes_known_children_without_replaying_old_frames() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        agents.working.insert("child".into());
        agents.pending.insert("unrelated".into(), vec![("turn/started".into(), json!({"threadId":"unrelated"}))]);
        agents.lookups.insert(42, ("child".into(), false, Instant::now() + Duration::from_secs(5)));
        agents.next_turn();
        assert!(agents.idle());
        assert!(agents.pending.is_empty());
        let mut events = Vec::new();
        for (method, params) in [
            ("turn/started", json!({"threadId":"child"})),
            ("item/agentMessage/delta", json!({"threadId":"child","itemId":"reply","delta":"second turn"})),
            ("turn/completed", json!({"threadId":"child","turn":{"status":"completed"}})),
        ] {
            agents.notification(method, &params, &mut |event| {
                if let Event::Subagent(value) = event { events.push(value.clone()); }
                Ok(())
            }).unwrap();
        }
        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["type"], "turn");
        assert_eq!(events[1]["text"], "second turn");
        assert_eq!(events[2]["status"], "completed");
        assert!(agents.idle());
    }

    #[test]
    fn duplicate_spawn_supplies_a_missing_model_without_another_child() {
        let mut children = Subagents::default();
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event {
                events.push(value.clone());
            }
            Ok(())
        };
        let (_fixture, mut server) = lookup_server();
        children
            .spawn(
                &mut server,
                "child",
                json!({"type":"spawn","thread":"child","model":null}),
                &mut emit,
            )
            .unwrap();
        children
            .spawn(
                &mut server,
                "child",
                json!({"type":"spawn","thread":"child","model":"reported","effort":"high"}),
                &mut emit,
            )
            .unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1],
            json!({"type":"model","thread":"child","model":"reported","effort":"high","tier":null})
        );
        assert_eq!(children.children.len(), 1);
        children.lookups.insert(42, ("child".into(), false, Instant::now() + Duration::from_secs(5)));
        children
            .response(
                &mut server,
                &json!({"id":42,"result":{"thread":{"id":"child","model":"stale"}}}),
                &mut |event| {
                    if let Event::Subagent(value) = event {
                        events.push(value.clone());
                    }
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(events.len(), 2);
        server.finish_lookup_fixture();
    }

    #[test]
    fn child_selection_before_registration_survives_a_late_lookup() {
        let mut children = Subagents::default();
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event {
                events.push(value.clone());
            }
            Ok(())
        };
        children
            .notification(
                "thread/settings/updated",
                &json!({"threadId":"child",
            "threadSettings":{"model":"first","effort":"high","serviceTier":"fast"}}),
                &mut emit,
            )
            .unwrap();
        children
            .notification(
                "thread/settings/updated",
                &json!({"threadId":"child","threadSettings":{"model":"updated"}}),
                &mut emit,
            )
            .unwrap();
        children
            .notification(
                "model/rerouted",
                &json!({"threadId":"child","toModel":"latest"}),
                &mut emit,
            )
            .unwrap();
        let (_fixture, mut server) = lookup_server();
        children
            .spawn(
                &mut server,
                "child",
                json!({"type":"spawn","thread":"child","model":"stale"}),
                &mut emit,
            )
            .unwrap();
        children.lookups.insert(42, ("child".into(), false, Instant::now() + Duration::from_secs(5)));
        assert!(
            children
                .response(
                    &mut server,
                    &json!({"id":42,"result":{"thread":{"id":"child","model":"stale"}}}),
                    &mut emit
                )
                .unwrap()
        );
        assert_eq!(
            events,
            vec![
                json!({"type":"spawn","thread":"child","model":"latest","effort":"high","tier":"fast"})
            ]
        );
        assert!(children.lookups.is_empty());
        children.notification(
            "thread/settings/updated",
            &json!({"threadId":"child","threadSettings":{"model":"cleared","effort":null}}),
            &mut |_| Ok(()),
        ).unwrap();
        assert_eq!(children.selections["child"]["effort"], Value::Null);
        assert_eq!(children.selections["child"]["tier"], "fast");
        children.notification(
            "thread/settings/updated",
            &json!({"threadId":"child","threadSettings":{"model":"cleared","serviceTier":null}}),
            &mut |_| Ok(()),
        ).unwrap();
        assert_eq!(children.selections["child"]["tier"], Value::Null);
        server.finish_lookup_fixture();
    }

    #[test]
    fn registered_child_reasoning_deltas_keep_stream_and_part_identity() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        let mut events = Vec::new();
        for (method, index) in [
            ("item/reasoning/summaryTextDelta", "summaryIndex"),
            ("item/reasoning/textDelta", "contentIndex"),
        ] {
            agents.notification(method,
                &json!({"threadId":"child","itemId":"thought","delta":"Thinking",(index):2}),
                &mut |event| {
                    if let Event::Subagent(value) = event { events.push(value.clone()); }
                    Ok(())
                }).unwrap();
        }
        assert_eq!(events, vec![
            json!({"type":"reasoning","thread":"child","item":"thought","summary":["Thinking"],"index":2,"streaming":true}),
            json!({"type":"reasoning","thread":"child","item":"thought","content":["Thinking"],"index":2,"streaming":true}),
        ]);
    }

    #[test]
    fn child_messages_stream_without_becoming_results() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        let mut events = Vec::new();
        for (method, params) in [
            ("item/agentMessage/delta", json!({"threadId":"other","itemId":"reply","delta":"ignored"})),
            ("item/agentMessage/delta", json!({"threadId":"child","itemId":"reply","delta":"Hello"})),
            ("item/completed", json!({"threadId":"child","item":{"id":"reply","type":"agentMessage","text":"","phase":"final_answer"}})),
        ] {
            agents.notification(method, &params, &mut |event| {
                if let Event::Subagent(value) = event { events.push(value.clone()); }
                Ok(())
            }).unwrap();
        }
        assert_eq!(events, vec![
            json!({"type":"message","thread":"child","item":"reply","text":"Hello","streaming":true,"final":false}),
            json!({"type":"message","thread":"child","item":"reply","text":"","final":true}),
        ]);
    }

    #[test]
    fn child_tools_stream_output_and_keep_children_isolated() {
        let mut agents = Subagents::default();
        agents.children.extend(["one".into(), "two".into()]);
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        };
        for child in ["one", "two"] {
            agents.notification("item/started", &json!({"threadId":child,"item":{
                "id":"cmd","type":"commandExecution","command":"pwd","status":"inProgress"}}), &mut emit).unwrap();
        }
        for delta in ["hello", " world"] {
            agents.notification("item/commandExecution/outputDelta", &json!({"threadId":"one","itemId":"cmd","delta":delta}), &mut emit).unwrap();
        }
        agents.notification("item/completed", &json!({"threadId":"one","item":{
            "id":"cmd","type":"commandExecution","command":"pwd","exitCode":0,"status":"completed"}}), &mut emit).unwrap();
        agents.notification("item/commandExecution/outputDelta", &json!({"threadId":"one","itemId":"cmd","delta":"late"}), &mut emit).unwrap();
        assert_eq!(events.len(), 5);
        assert_eq!(events[3]["work"]["aggregated_output"], "hello world");
        assert_eq!(events[4]["work"]["aggregated_output"], "hello world");
        assert_eq!(events[4]["work"]["exit_code"], 0);
        assert!(agents.commands[&("two".into(), "cmd".into())]["aggregated_output"].is_null());
    }

    #[test]
    fn finished_child_waits_for_model_only_until_lookup_deadline() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        agents.lookups.insert(1, ("child".into(), false, Instant::now() + Duration::from_secs(5)));
        assert!(!agents.idle());
        agents.lookups.get_mut(&1).unwrap().2 = Instant::now();
        assert!(agents.idle());
    }

    #[test]
    fn known_child_message_waits_for_its_observed_turn() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        agents.parents.insert("child".into(), "outer".into());
        agents.notification("turn/started", &json!({"threadId":"child","turn":{"id":"older"}}), &mut |_| Ok(())).unwrap();
        agents.notification("turn/completed", &json!({"threadId":"child","turn":{"id":"older","status":"completed"}}), &mut |_| Ok(())).unwrap();
        let (_fixture, mut server) = lookup_server();
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        };
        for (turn, text) in [("older", "stale"), ("new", "early")] {
            agents.route(&mut server, "item/agentMessage/delta",
                &json!({"threadId":"child","turnId":turn,"itemId":"reply","delta":text}), &mut emit).unwrap();
            agents.route(&mut server, "item/completed",
                &json!({"threadId":"child","turnId":turn,"item":{"id":"reply","type":"agentMessage","text":text,"phase":"final_answer"}}), &mut emit).unwrap();
        }
        assert!(events.is_empty(), "messages must wait for turn ownership");
        assert!(!agents.idle(), "pending child frames must retain their process");
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        };
        let started = json!({"threadId":"child","turn":{"id":"new"}});
        agents.route(&mut server, "turn/started", &started, &mut emit).unwrap();
        agents.route(&mut server, "turn/started", &started, &mut emit).unwrap();
        let messages: Vec<_> = events.iter().filter(|value| value["type"] == "message").collect();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["text"], "early");
        assert_eq!(messages[0]["owners"], json!(["outer"]));
        assert_eq!(messages[1]["text"], "early");
        assert_eq!(messages[1]["owners"], json!(["outer"]));
        assert_eq!(messages[1]["final"], true);
        assert!(agents.pending.is_empty());
        server.finish_lookup_fixture();
    }

    #[test]
    fn known_child_reasoning_and_commands_wait_for_their_observed_turn() {
        let mut agents = Subagents::default();
        agents.children.insert("child".into());
        agents.parents.insert("child".into(), "outer".into());
        agents.notification("turn/started", &json!({"threadId":"child","turn":{"id":"older"}}), &mut |_| Ok(())).unwrap();
        agents.notification("turn/completed", &json!({"threadId":"child","turn":{"id":"older","status":"completed"}}), &mut |_| Ok(())).unwrap();
        let (_fixture, mut server) = lookup_server();
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        };
        for (turn, text) in [("older", "stale"), ("new", "early")] {
            for (method, params) in [
                ("item/started", json!({"threadId":"child","turnId":turn,"item":{"id":"cmd","type":"commandExecution","command":"pwd","status":"inProgress"}})),
                ("item/commandExecution/outputDelta", json!({"threadId":"child","turnId":turn,"itemId":"cmd","delta":text})),
                ("item/completed", json!({"threadId":"child","turnId":turn,"item":{"id":"cmd","type":"commandExecution","command":"pwd","status":"completed","exitCode":0}})),
                ("item/reasoning/summaryTextDelta", json!({"threadId":"child","turnId":turn,"itemId":"reason","summaryIndex":0,"delta":text})),
                ("item/reasoning/textDelta", json!({"threadId":"child","turnId":turn,"itemId":"reason","contentIndex":0,"delta":text})),
                ("item/completed", json!({"threadId":"child","turnId":turn,"item":{"id":"reason","type":"reasoning","summary":[text],"content":[text]}})),
            ] {
                agents.route(&mut server, method, &params, &mut emit).unwrap();
            }
        }
        assert!(events.is_empty(), "activity must wait for turn ownership");
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        };
        let started = json!({"threadId":"child","turn":{"id":"new"}});
        agents.route(&mut server, "turn/started", &started, &mut emit).unwrap();
        agents.route(&mut server, "turn/started", &started, &mut emit).unwrap();
        for (method, params) in [
            ("item/reasoning/textDelta", json!({"threadId":"child","turnId":"older","itemId":"reason","contentIndex":0,"delta":"stale"})),
            ("item/reasoning/summaryTextDelta", json!({"threadId":"child","turnId":"older","itemId":"reason","summaryIndex":0,"delta":"stale"})),
            ("item/completed", json!({"threadId":"child","turnId":"older","item":{"id":"reason","type":"reasoning","summary":["stale"],"content":["stale"]}})),
        ] {
            agents.route(&mut server, method, &params, &mut emit).unwrap();
        }
        let reasoning: Vec<_> = events.iter().filter(|value| value["type"] == "reasoning").collect();
        assert_eq!(reasoning.len(), 3);
        assert_eq!(reasoning[0]["summary"], json!(["early"]));
        assert_eq!(reasoning[1]["content"], json!(["early"]));
        assert_eq!(reasoning[2]["summary"], json!(["early"]));
        assert_eq!(reasoning[2]["content"], json!(["early"]));
        assert!(reasoning.iter().all(|value| value["owners"] == json!(["outer"])));
        let work: Vec<_> = events.iter().filter(|value| value["type"] == "work").collect();
        assert_eq!(work.len(), 3);
        assert_eq!(work[1]["work"]["aggregated_output"], "early");
        assert_eq!(work[2]["work"]["aggregated_output"], "early");
        assert!(work.iter().all(|value| value["owners"] == json!(["outer"])));
        assert!(agents.commands.is_empty());
        assert!(agents.pending.is_empty());
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        };
        for (method, params) in [
            ("item/started", json!({"threadId":"child","turnId":"new","item":{"id":"background","type":"commandExecution","command":"pwd","status":"inProgress"}})),
            ("turn/completed", json!({"threadId":"child","turn":{"id":"new","status":"completed"}})),
            ("item/commandExecution/outputDelta", json!({"threadId":"child","turnId":"new","itemId":"background","delta":"late"})),
            ("item/completed", json!({"threadId":"child","turnId":"new","item":{"id":"background","type":"commandExecution","command":"pwd","status":"completed","exitCode":0}})),
        ] {
            agents.route(&mut server, method, &params, &mut emit).unwrap();
        }
        assert_eq!(events.last().unwrap()["work"]["aggregated_output"], "late");
        assert!(agents.commands.is_empty());
        assert!(agents.pending.is_empty());
        server.finish_lookup_fixture();
    }

    #[test]
    fn early_child_notifications_replay_after_spawn_in_order() {
        let mut agents = Subagents::default();
        let mut events = Vec::new();
        let mut emit = |event: &Event| {
            if let Event::Subagent(value) = event { events.push(value.clone()); }
            Ok(())
        };
        for (method, params) in [
            ("turn/started", json!({"threadId":"child","turn":{"id":"turn"}})),
            ("item/started", json!({"threadId":"child","item":{"id":"cmd","type":"commandExecution","command":"pwd","status":"inProgress"}})),
            ("item/commandExecution/outputDelta", json!({"threadId":"child","itemId":"cmd","delta":"workspace"})),
            ("item/completed", json!({"threadId":"child","item":{"id":"cmd","type":"commandExecution","command":"pwd","status":"completed","exitCode":0}})),
            ("item/agentMessage/delta", json!({"threadId":"child","itemId":"reply","delta":"done"})),
            ("turn/completed", json!({"threadId":"child","turn":{"status":"completed"}})),
            ("item/agentMessage/delta", json!({"threadId":"unrelated","itemId":"reply","delta":"ignored"})),
        ] {
            agents.notification(method, &params, &mut emit).unwrap();
        }
        let (_fixture, mut server) = lookup_server();
        agents.spawn(&mut server, "child", json!({"type":"spawn","thread":"child","model":"known"}), &mut emit).unwrap();
        assert_eq!(events.len(), 7);
        assert_eq!(events[0]["type"], "spawn");
        assert_eq!(events[1]["type"], "turn");
        assert_eq!(events[4]["work"]["aggregated_output"], "workspace");
        assert_eq!(events[5]["text"], "done");
        assert_eq!(events[6]["status"], "completed");
        assert!(agents.idle());
        agents.spawn(&mut server, "child", json!({"type":"spawn","thread":"child","model":"known"}), &mut |_| panic!("duplicate replay")).unwrap();
        server.finish_lookup_fixture();
    }

}

fn event(value: Value, emit: &mut dyn FnMut(&Event) -> Result<(), String>) -> Result<(), String> {
    emit(&Event::Subagent(value))
}

fn owners(parents: &HashMap<String, String>, thread: &str) -> Vec<String> {
    let mut path = Vec::new();
    let mut owner = parents.get(thread);
    while let Some(parent) = owner {
        path.push(parent.clone());
        owner = parents.get(parent);
    }
    path.reverse();
    path
}

impl Subagents {
    pub(super) fn process_exited(&mut self, error: &str) -> Vec<Event> {
        let events = self
            .working
            .iter()
            .filter(|thread| self.children.contains(*thread))
            .map(|thread| {
                Event::Subagent(
                    json!({"type":"status","thread":thread,"turn":self.active_turns.get(thread),
                "status":"failed","result":error}),
                )
            })
            .collect();
        self.working.clear();
        self.active_turns.clear();
        events
    }

    pub(super) fn has_children(&self) -> bool {
        !self.children.is_empty()
    }

    pub(super) fn awaiting_registration(&self, params: &Value, legacy: bool) -> bool {
        let Some(thread) = params[if legacy { "conversationId" } else { "threadId" }].as_str() else { return false };
        if self.retired_request(params) { return false; }
        if self.children.contains(thread) {
            return !legacy && self.active_turns.get(thread).map(String::as_str) != params["turnId"].as_str()
                && params["turnId"].as_str().is_some_and(|id| !id.is_empty());
        }
        self.pending.get(thread).is_some_and(|frames| {
            frames.iter().any(|(method, started)| method == "turn/started" && started["turn"]["id"].as_str().is_some_and(|id| !id.is_empty())
                && (legacy || started["turn"]["id"] == params["turnId"]))
        })
    }

    pub(super) fn approval_owner(&self, params: &Value, legacy: bool) -> Option<String> {
        let thread = params[if legacy { "conversationId" } else { "threadId" }].as_str()?;
        if !self.children.contains(thread) || !self.active_turns.contains_key(thread) {
            return None;
        }
        if !legacy && params["turnId"].as_str() != self.active_turns.get(thread).map(String::as_str)
        {
            return None;
        }
        Some(
            owners(&self.parents, thread)
                .last()
                .map_or(thread, String::as_str)
                .to_owned(),
        )
    }

    pub(super) fn next_turn(&mut self) {
        self.commands.clear();
        self.active_turns.retain(|thread, _| self.children.contains(thread) && self.working.contains(thread));
        self.working.retain(|thread| self.active_turns.contains_key(thread));
        self.lookups.clear();
        self.pending.retain(|thread, _| self.children.contains(thread));
    }

    pub(super) fn retired_request(&self, params: &Value) -> bool {
        match (params["threadId"].as_str(), params["turnId"].as_str()) {
            (Some(thread), Some(turn)) => self
                .retired_turns
                .contains(&(thread.to_owned(), turn.to_owned())),
            _ => false,
        }
    }

    fn frame_ready(&mut self, method: &str, params: &Value) -> bool {
        let Some(thread) = params["threadId"].as_str() else {
            return true;
        };
        let turn = if matches!(method, "turn/started" | "turn/completed") {
            params["turn"]["id"].as_str()
        } else {
            params["turnId"].as_str()
        };
        let Some(turn) = turn.filter(|turn| !turn.is_empty()) else {
            return true;
        };
        let key = (thread.to_owned(), turn.to_owned());
        let command = (
            thread.to_owned(),
            params["itemId"]
                .as_str()
                .or_else(|| params["item"]["id"].as_str())
                .unwrap_or_default()
                .to_owned(),
        );
        // Settled commands retain their native owner until their final item arrives.
        if (method == "item/commandExecution/outputDelta"
            || (method == "item/completed" && params["item"]["type"] == "commandExecution"))
            && self
                .command_turns
                .get(&command)
                .is_some_and(|owner| owner == turn)
        {
            return true;
        }
        if self.retired_turns.contains(&key) {
            return false;
        }
        if self.children.contains(thread)
            && method != "turn/started"
            && (method.starts_with("item/") || method == "turn/completed")
            && self.active_turns.get(thread).map(String::as_str) != Some(turn)
        {
            self.pending
                .entry(thread.to_owned())
                .or_default()
                .push((method.to_owned(), params.clone()));
            return false;
        }
        true
    }

    pub(super) fn replay_idle_metadata(
        &mut self,
        emit: &mut dyn FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        for thread in self.idle_metadata.clone() {
            if let Some(selection) = self.selections.get(&thread) {
                let mut selection = selection.clone();
                let path = owners(&self.parents, &thread);
                if !path.is_empty() {
                    selection["owners"] = json!(path);
                }
                event(selection, emit)?;
            }
            self.idle_metadata.remove(&thread);
        }
        Ok(())
    }

    pub(super) fn idle_notification(&mut self, frame: &Value) -> Result<(), String> {
        let Some(method) = frame["method"].as_str() else { return Ok(()) };
        let params = &frame["params"];
        if !matches!(method, "thread/settings/updated" | "model/rerouted")
            || !params["threadId"].as_str().is_some_and(|thread| self.children.contains(thread))
        {
            return Ok(());
        }
        // Idle frames have no new run owner. Retain metadata without replaying old activity.
        self.notification(method, params, &mut |_| Ok(()))?;
        self.idle_metadata.insert(params["threadId"].as_str().unwrap().to_owned());
        Ok(())
    }

    pub(super) fn idle(&mut self) -> bool {
        self.lookups.retain(|_, (_, _, deadline)| Instant::now() < *deadline);
        self.lookups.is_empty() && self.working.is_disjoint(&self.children)
            && self.pending.keys().all(|thread| !self.children.contains(thread))
    }

    fn spawn(
        &mut self,
        server: &mut AppServer,
        child: &str,
        mut spawn: Value,
        emit: &mut dyn FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        if !self.selections.contains_key(child)
            && let Some(model) = spawn["model"].as_str().filter(|model| !model.is_empty())
        {
            let selection = json!({"type":"model","thread":child,"model":model,
                "effort":spawn["effort"],"tier":spawn["tier"]});
            self.selections.insert(child.to_owned(), selection.clone());
            if self.children.contains(child) {
                event(selection, emit)?;
            }
        }
        if !self.children.insert(child.to_owned()) {
            return Ok(());
        }
        self.working.insert(child.to_owned());
        if let Some(selection) = self.selections.get(child) {
            for field in ["model", "effort", "tier"] {
                spawn[field] = selection[field].clone();
            }
        }
        let known = spawn["model"].is_string();
        event(spawn, emit)?;
        if let Some(pending) = self.pending.remove(child) {
            for (method, params) in pending {
                self.route(server, &method, &params, emit)?;
            }
        }
        // Multi-agent v2 does not say which model the child runs.
        if !known {
            let id = server.next_id();
            server.send(json!({"id":id,"method":"thread/read","params":{"threadId":child,"includeTurns":false}}))?;
            self.lookups.insert(id, (child.to_owned(), false, Instant::now() + Duration::from_secs(5)));
        }
        Ok(())
    }

    /// Takes the reply to a model lookup, returning false for any other frame.
    pub(super) fn response(
        &mut self,
        server: &mut AppServer,
        frame: &Value,
        emit: &mut dyn FnMut(&Event) -> Result<(), String>,
    ) -> Result<bool, String> {
        if !frame["method"].is_null() {
            return Ok(false);
        }
        let Some((child, resumed, deadline)) = frame["id"].as_u64().and_then(|id| self.lookups.remove(&id))
        else {
            return Ok(false);
        };
        // Notifications are newer than the snapshot returned by a model lookup.
        if self.selections.contains_key(&child) {
            return Ok(true);
        }
        let result = &frame["result"];
        let thread = &result["thread"];
        let source = if resumed { result } else { thread };
        let model = source["model"]
            .as_str()
            .filter(|model| !model.trim().is_empty());
        if thread["id"] == child.as_str()
            && let Some(model) = model
        {
            let owners = owners(&self.parents, &child);
            event(
                json!({"type":"model","thread":child,"model":model.trim(),"owners":owners,
                "effort":source["reasoningEffort"],"tier":source["serviceTier"]}),
                emit,
            )?;
        } else if !resumed {
            let id = server.next_id();
            server.send(json!({"id":id,"method":"thread/resume","params":{"threadId":child,"excludeTurns":true}}))?;
            self.lookups.insert(id, (child, true, deadline));
        }
        Ok(true)
    }

    /// A parent turn's `subAgentActivity` or `collabAgentToolCall` item.
    pub(super) fn item(
        &mut self,
        server: &mut AppServer,
        completed: bool,
        item: &Value,
        emit: &mut dyn FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(call) = item["id"].as_str() else {
            return Ok(());
        };
        if item["type"] == "subAgentActivity" {
            let Some(child) = item["agentThreadId"].as_str() else {
                return Ok(());
            };
            match item["kind"].as_str() {
                Some("started") => self.spawn(server, child, json!({"type":"spawn","thread":child,
                    "item":format!("{call}:{child}"),"toolCall":call,"prompt":"","title":item["agentPath"],
                    "model":null,"effort":null}), emit)?,
                Some(status @ ("completed" | "interrupted")) if completed => {
                    self.working.remove(child);
                    event(json!({"type":"status","thread":child,"status":status}), emit)?;
                }
                _ => {}
            }
            return Ok(());
        }
        // A collab call names its receivers once it completes.
        if !completed {
            return Ok(());
        }
        if item["tool"] == "spawnAgent" {
            for child in item["receiverThreadIds"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                let model = item["model"].as_str().filter(|model| !model.is_empty());
                self.spawn(server, child, json!({"type":"spawn","thread":child,
                    "item":format!("{call}:{child}"),"toolCall":call,"prompt":item["prompt"],"title":null,
                    "model":model,"effort":item["reasoningEffort"]}), emit)?;
            }
        }
        for (child, state) in item["agentsStates"].as_object().into_iter().flatten() {
            let status = match state["status"].as_str() {
                Some("pendingInit") => "pending",
                Some("running") => "running",
                Some("interrupted") => "interrupted",
                Some("completed") => "completed",
                Some("errored" | "notFound") => "failed",
                Some("shutdown") => "cancelled",
                _ => continue,
            };
            if !matches!(status, "pending" | "running") {
                self.working.remove(child);
            }
            event(
                json!({"type":"status","thread":child,"status":status,"result":state["message"]}),
                emit,
            )?;
        }
        Ok(())
    }

    pub(super) fn route(
        &mut self,
        server: &mut AppServer,
        method: &str,
        params: &Value,
        emit: &mut dyn FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(thread) = params["threadId"].as_str() else { return Ok(()) };
        if !self.frame_ready(method, params) { return Ok(()); }
        let pending = if method == "turn/started" { self.pending.remove(thread) } else { None };
        let path = owners(&self.parents, thread);
        let item = &params["item"];
        if self.children.contains(thread)
            && matches!(method, "item/started" | "item/completed")
            && matches!(item["type"].as_str(), Some("subAgentActivity" | "collabAgentToolCall"))
        {
            let descendants: Vec<String> = if item["type"] == "subAgentActivity" && item["kind"] == "started" {
                item["agentThreadId"].as_str().into_iter().map(str::to_owned).collect()
            } else if item["tool"] == "spawnAgent" && method == "item/completed" {
                item["receiverThreadIds"].as_array().into_iter().flatten()
                    .filter_map(Value::as_str).map(str::to_owned).collect()
            } else { Vec::new() };
            for child in descendants {
                // A native thread has one owner; never introduce a cycle on a repeated spawn.
                if child != thread && !self.children.contains(&child) && !path.contains(&child) {
                    self.parents.entry(child).or_insert_with(|| thread.to_owned());
                }
            }
            let parents = self.parents.clone();
            return self.item(server, method == "item/completed", item, &mut |change| {
                if let Event::Subagent(value) = change {
                    let mut value = value.clone();
                    if value.get("owners").is_none() {
                        value["owners"] = json!(owners(&parents, value["thread"].as_str().unwrap_or_default()));
                    }
                    emit(&Event::Subagent(value))
                } else { emit(change) }
            });
        }
        let mut nested_emit = |change: &Event| {
            if let Event::Subagent(value) = change {
                let mut value = value.clone();
                if !path.is_empty() && value.get("owners").is_none() { value["owners"] = json!(path); }
                emit(&Event::Subagent(value))
            } else {
                emit(change)
            }
        };
        if let Err(error) = self.notification(method, params, &mut nested_emit) {
            self.pending.entry(thread.to_owned()).or_default().extend(pending.into_iter().flatten());
            return Err(error);
        }
        let mut pending = pending.into_iter().flatten();
        while let Some((method, params)) = pending.next() {
            if let Err(error) = self.route(server, &method, &params, emit) {
                let frames = self.pending.entry(thread.to_owned()).or_default();
                frames.push((method, params));
                frames.extend(pending);
                return Err(error);
            }
        }
        Ok(())
    }

    /// A notification for a thread other than the parent's.
    pub(super) fn notification(
        &mut self,
        method: &str,
        params: &Value,
        emit: &mut dyn FnMut(&Event) -> Result<(), String>,
    ) -> Result<(), String> {
        let Some(thread) = params["threadId"].as_str() else {
            return Ok(());
        };
        if !self.frame_ready(method, params) { return Ok(()); }
        let known = self.children.contains(thread);
        // Codex can publish child items before the parent's spawn item names the child.
        if !known && matches!(method,
            "turn/started" | "turn/completed" | "item/started" | "item/completed"
            | "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta"
            | "item/commandExecution/outputDelta" | "item/agentMessage/delta") {
            self.pending.entry(thread.to_owned()).or_default()
                .push((method.to_owned(), params.clone()));
            return Ok(());
        }
        match method {
            "thread/settings/updated" => {
                let settings = &params["threadSettings"];
                if let Some(model) = settings["model"]
                    .as_str()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                {
                    let selection = self.selections.entry(thread.to_owned())
                        .or_insert_with(|| json!({"type":"model","thread":thread,"effort":null,"tier":null}));
                    selection["model"] = model.into();
                    for (source, target) in [("effort", "effort"), ("serviceTier", "tier")] {
                        if let Some(value) = settings.get(source) {
                            selection[target] = value.clone();
                        }
                    }
                    if known {
                        event(selection.clone(), emit)?;
                    }
                }
            }
            "model/rerouted" => {
                if let Some(model) = params["toModel"]
                    .as_str()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                {
                    let selection = self
                        .selections
                        .entry(thread.to_owned())
                        .or_insert_with(|| json!({"type":"model","thread":thread}));
                    selection["model"] = model.into();
                    if known {
                        event(
                            json!({"type":"model","thread":thread,"model":model,"preserveOptions":true}),
                            emit,
                        )?;
                    }
                }
            }
            "turn/started" => {
                if let Some(turn) = params["turn"]["id"].as_str().filter(|id| !id.is_empty()) {
                    if let Some(previous) = self.active_turns.insert(thread.to_owned(), turn.to_owned())
                        && previous != turn {
                        self.retired_turns.insert((thread.to_owned(), previous));
                    }
                } else {
                    self.active_turns.remove(thread);
                }
                self.working.insert(thread.to_owned());
                if known {
                    event(json!({"type":"turn","thread":thread,"turn":params["turn"]["id"]}), emit)?;
                    if let Some(pending) = self.pending.remove(thread) {
                        for (method, params) in pending {
                            self.notification(&method, &params, emit)?;
                        }
                    }
                    if self.idle_metadata.remove(thread)
                        && let Some(selection) = self.selections.get(thread)
                    {
                        event(selection.clone(), emit)?;
                    }
                }
            }
            "turn/completed" => {
                if let Some(completed) = params["turn"]["id"].as_str()
                    && self.active_turns.get(thread).map(String::as_str) != Some(completed)
                {
                    return Ok(());
                }
                if let Some(turn) = self.active_turns.remove(thread) {
                    self.retired_turns.insert((thread.to_owned(), turn));
                }
                self.working.remove(thread);
                if known {
                    let status = match params["turn"]["status"].as_str() {
                        Some("completed") => "completed",
                        Some("interrupted") => "interrupted",
                        _ => "failed",
                    };
                    event(
                        json!({"type":"status","thread":thread,"turn":params["turn"]["id"],"status":status}),
                        emit,
                    )?;
                }
            }
            "item/reasoning/summaryTextDelta" | "item/reasoning/textDelta" if known => {
                let (stream, index) = if method == "item/reasoning/summaryTextDelta" {
                    ("summary", "summaryIndex")
                } else {
                    ("content", "contentIndex")
                };
                if let (Some(id), Some(delta), Some(index)) = (
                    params["itemId"].as_str(), params["delta"].as_str(), params[index].as_u64(),
                ) {
                    event(json!({"type":"reasoning","thread":thread,"item":id,
                        (stream):[delta],"index":index,"streaming":true}), emit)?;
                }
            }
            "item/completed" if known && params["item"]["type"] == "reasoning" => {
                let item = &params["item"];
                if let Some(id) = item["id"].as_str() {
                    event(json!({"type":"reasoning","thread":thread,"item":id,
                        "summary":item["summary"],"content":item["content"]}), emit)?;
                }
            }
            "item/started" | "item/completed" if known && !matches!(params["item"]["type"].as_str(), Some("agentMessage" | "reasoning")) => {
                if let Some(mut work) = super::work_item(&params["item"], method == "item/completed") {
                    if work["type"] == "reasoning" { return Ok(()) }
                    if let Some(id) = work["id"].as_str() {
                        let key = (thread.to_owned(), id.to_owned());
                        if method == "item/completed" {
                            self.command_turns.remove(&key);
                            if let Some(previous) = self.commands.remove(&key)
                                && work["aggregated_output"].is_null() {
                                work["aggregated_output"] = previous["aggregated_output"].clone();
                            }
                        } else if work["type"] == "command_execution" {
                            if let Some(turn) = params["turnId"].as_str() {
                                self.command_turns.insert(key.clone(), turn.to_owned());
                            }
                            self.commands.insert(key, work.clone());
                        }
                        event(json!({"type":"work","thread":thread,"work":work}), emit)?;
                    }
                }
            }
            "item/commandExecution/outputDelta" if known => {
                if let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str())
                    && let Some(work) = self.commands.get_mut(&(thread.to_owned(), id.to_owned())) {
                    super::append_command_output(work, delta);
                    event(json!({"type":"work","thread":thread,"work":work}), emit)?;
                }
            }
            "item/agentMessage/delta" if known => {
                if let (Some(id), Some(delta)) = (params["itemId"].as_str(), params["delta"].as_str()) {
                    event(json!({"type":"message","thread":thread,"item":id,"text":delta,
                        "streaming":true,"final":false}), emit)?;
                }
            }
            "item/completed" if known && params["item"]["type"] == "agentMessage" => {
                let item = &params["item"];
                if let (Some(id), Some(text)) = (item["id"].as_str(), item["text"].as_str())
                {
                    // Commentary is shown in the child, but only a final answer is its result.
                    let answer = matches!(item["phase"].as_str(), None | Some("final_answer"));
                    event(
                        json!({"type":"message","thread":thread,"item":id,"text":text,"final":answer}),
                        emit,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }
}

