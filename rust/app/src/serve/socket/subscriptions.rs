use super::{
    Arc, OPERATE_SCOPE, READ_SCOPE, RpcId, Value, WebSocket, auth, exit, failure, json, missing_thread, read_denied, reply_frame,
    lifecycle::Lifecycle, rpc_config, scheduled_tasks, shell, thread_detail, thread_find, thread_id,
};
use crate::mcp_server::WorkflowFeed;
use std::collections::{BTreeMap, BTreeSet, HashMap};

mod command_output;
mod desktop;
mod relay;
mod vcs;
mod worktree_setup;
pub(in crate::serve) use vcs::changed as repository_changed;
pub(in crate::serve) use vcs::refresh_upstream;

#[derive(Clone, Copy)]
enum Kind {
    Runs {
        changes: bool,
    },
    Counts,
    Config,
    Lifecycle,
    ResourceTelemetry,
    ScheduledTasks,
    Shell {
        completion: bool,
        trims: shell::Trims,
    },
    Thread {
        completion: bool,
        after_sequence: Option<u64>,
    },
    Idle,
}

struct Subscription {
    kind: Kind,
    thread: Option<thread_detail::Selection>,
    thread_encoding: thread_detail::Encoding,
    thread_bodies: Option<thread_detail::BodyDeduper>,
    waiting_for_ack: bool,
    previous: Option<Arc<Value>>,
    /// The untrimmed shell behind `previous`.
    previous_shell: Option<Arc<Value>>,
    dirty: bool,
    /// The `provider_status::generation` this stream last sent the providers for.
    statuses: u64,
    source_updates: bool,
    usage_commands: bool,
    previous_coverage: Option<super::limit_sources::CommandCoverage>,
    previous_sources: Option<Vec<Value>>,
}

struct Find {
    /// Dropping it cancels the search.
    _search: thread_find::Search,
    unary: bool,
    last: Option<Value>,
    /// The request's failure, still without its message.
    refusal: Value,
}

pub(super) struct Subscriptions {
    feed: WorkflowFeed,
    shell: Option<Arc<std::sync::Mutex<shell::Feed>>>,
    /// When the commit behind the pending sidebar refresh was seen.
    saved_at: Option<std::time::Instant>,
    threads: thread_detail::Feed,
    active: BTreeMap<RpcId, Subscription>,
    desktop: BTreeMap<RpcId, desktop::Subscription>,
    vcs: BTreeMap<RpcId, vcs::Watch>,
    setups: BTreeMap<RpcId, worktree_setup::Watch>,
    outputs: BTreeMap<RpcId, command_output::Watch>,
    relays: relay::Relays,
    finds: BTreeMap<RpcId, Find>,
    lifecycle: tokio::sync::watch::Receiver<Arc<Value>>,
    http_sources: bool,
}

impl Subscriptions {
    pub(super) fn new(lifecycle: Lifecycle, http_sources: bool) -> Self {
        Self {
            feed: WorkflowFeed::default(),
            shell: None,
            saved_at: None,
            threads: thread_detail::Feed::default(),
            active: BTreeMap::new(),
            desktop: BTreeMap::new(),
            vcs: BTreeMap::new(),
            setups: BTreeMap::new(),
            outputs: BTreeMap::new(),
            relays: relay::Relays::new(),
            finds: BTreeMap::new(),
            lifecycle: lifecycle.subscribe(),
            http_sources,
        }
    }

    pub(super) fn contains(&self, id: &RpcId) -> bool {
        self.active.contains_key(id)
            || self.desktop.contains_key(id)
            || self.vcs.contains_key(id)
            || self.setups.contains_key(id)
            || self.outputs.contains_key(id)
            || self.relays.contains(id)
            || self.finds.contains_key(id)
    }

    pub(super) fn start_find(
        &mut self,
        id: &RpcId,
        search: thread_find::Search,
        unary: bool,
        refusal: Value,
    ) {
        let find = Find {
            _search: search,
            unary,
            last: None,
            refusal,
        };
        self.finds.insert(id.clone(), find);
    }

    /// The socket frame a search result becomes; a unary call answers once, with the last one.
    pub(super) fn find_reply(&mut self, id: &RpcId, frame: thread_find::Frame) -> Option<Value> {
        let find = self.finds.get_mut(id)?;
        Some(match frame {
            thread_find::Frame::Result(value) if find.unary => {
                find.last = Some(value);
                return None;
            }
            thread_find::Frame::Result(value) => {
                json!({"_tag":"Chunk","requestId":id,"values":[value]})
            }
            thread_find::Frame::Done => {
                let last = self.finds.remove(id)?.last;
                exit(id, Some(last.unwrap_or(Value::Null)))
            }
            thread_find::Frame::Failed(error) => {
                let mut refusal = self.finds.remove(id)?.refusal;
                refusal["cause"]["message"] = error.into();
                failure(id, refusal)
            }
        })
    }

    pub(super) fn start_terminal(&mut self, id: &RpcId, stream: crate::serve::terminal::Output, scope: &'static str) {
        self.desktop.insert(id.clone(), desktop::Subscription::terminal(stream, scope));
    }

    pub(super) fn start_handoff(&mut self, id: &RpcId, handoff: crate::codex_managed::signin::Handoff) {
        self.desktop.insert(id.clone(), desktop::Subscription::handoff(handoff));
    }

    pub(super) fn start_desktop(
        &mut self,
        id: &RpcId,
        input: &Value,
        authority: &auth::Authority,
    ) -> bool {
        let Some(stream) = desktop::Subscription::new(input, authority) else {
            return false;
        };
        self.desktop.insert(id.clone(), stream);
        true
    }

    pub(super) fn start_relay(&mut self, id: &RpcId, dir: &std::path::Path, input: &Value) -> bool {
        self.relays.start(id, dir, &input["payload"])
    }

    /// The next frame of a linked environment's thread stream.
    /// Waits for a lifecycle change or a relayed frame. `None` means the lifecycle channel closed.
    pub(super) async fn wake(&mut self) -> Option<Option<Value>> {
        tokio::select! {
            changed = self.lifecycle.changed() => {
                changed.ok()?;
                self.mark_lifecycle_dirty();
                Some(None)
            }
            frame = self.relays.next() => Some(Some(frame)),
        }
    }

    pub(super) fn start(&mut self, id: &RpcId, input: &Value) -> bool {
        if !input["payload"].is_object() {
            return false;
        }
        if matches!(
            input["tag"].as_str(),
            Some("subscribeVcsStatus" | "subscribeVcsBranch")
        ) {
            let Some(watch) = vcs::Watch::new(input) else {
                return false;
            };
            self.vcs.insert(id.clone(), watch);
            return true;
        }
        if input["tag"] == "orchestration.subscribeCommandOutput" {
            let Some(watch) = command_output::Watch::new(input) else {
                return false;
            };
            self.outputs.insert(id.clone(), watch);
            return true;
        }
        if input["tag"] == "subscribeWorktreeSetup" {
            let Some(watch) = worktree_setup::Watch::new(input) else {
                return false;
            };
            self.setups.insert(id.clone(), watch);
            return true;
        }
        let changes = match input["payload"].get("changes") {
            None => false,
            Some(Value::Bool(changes)) => *changes,
            _ => return false,
        };
        let mut thread = None;
        let kind = match input["tag"].as_str() {
            Some("workflows.counts") => Kind::Counts,
            Some("subscribeServerConfig") => Kind::Config,
            Some("subscribeServerLifecycle") => Kind::Lifecycle,
            Some("subscribeResourceTelemetry") => Kind::ResourceTelemetry,
            Some("scheduledTasks.subscribe") => Kind::ScheduledTasks,
            Some("orchestration.subscribeShell") => Kind::Shell {
                completion: input["payload"]["requestCompletionMarker"] == true,
                trims: shell::Trims {
                    idle_subagents: input["payload"]["omitIdleSubagents"] == true,
                    older_settled: input["payload"]["omitOlderSettled"] == true,
                },
            },
            Some("orchestration.subscribeThread") => {
                let Some(id) = thread_id(input) else {
                    return false;
                };
                let after_sequence = match input["payload"].get("afterSequence") {
                    None | Some(Value::Null) => None,
                    Some(sequence) => match sequence.as_u64() {
                        Some(sequence) => Some(sequence),
                        None => return false,
                    },
                };
                thread = Some(thread_detail::Selection {
                    id: id.to_owned(),
                    bounded: input["payload"]["acceptBoundedSnapshot"] == true,
                    deferred: input["payload"]["acceptDeferredWork"] == true,
                });
                Kind::Thread {
                    completion: input["payload"]["requestCompletionMarker"] == true,
                    after_sequence,
                }
            }
            Some(
                "pullRequests.subscribeRefreshes"
                | "pullRequests.subscribeLinkedThreadRefreshes"
                | "orchestration.subscribePromptSuggestion",
            ) => Kind::Idle,
            _ => Kind::Runs { changes },
        };
        let thread_encoding = thread_detail::Encoding {
            compact_turn_items: input["payload"]["acceptCompactTurnItems"] == true,
            dedupe_bodies: input["payload"]["acceptDedupedBodies"] == true,
            compact_ids: input["payload"]["acceptCompactIds"] == true,
        };
        if matches!(kind, Kind::Shell { .. }) {
            // A new sidebar reads for itself rather than share an earlier signal's read.
            self.saved_at = None;
        }
        self.active.insert(
            id.clone(),
            Subscription {
                kind,
                dirty: thread.is_some() || matches!(kind, Kind::Lifecycle | Kind::Shell { .. }),
                thread_bodies: (thread.is_some() && thread_encoding.dedupe_bodies)
                    .then(thread_detail::BodyDeduper::default),
                thread_encoding,
                thread,
                waiting_for_ack: false,
                previous: None,
                previous_shell: None,
                statuses: 0,
                source_updates: matches!(kind, Kind::Config) && input["payload"]["usageLimitSources"] == true,
                previous_sources: None,
                usage_commands: matches!(kind, Kind::Config) && input["payload"]["usageLimitsCommand"] == true,
                previous_coverage: None,
            },
        );
        true
    }

    pub(super) fn ack(&mut self, id: &RpcId) {
        if let Some(stream) = self.active.get_mut(id) {
            stream.waiting_for_ack = false;
        }
        if let Some(stream) = self.desktop.get_mut(id) {
            stream.ack();
        }
        if let Some(watch) = self.vcs.get_mut(id) {
            watch.ack();
        }
        if let Some(watch) = self.setups.get_mut(id) {
            watch.ack();
        }
        if let Some(watch) = self.outputs.get_mut(id) {
            watch.ack();
        }
    }

    pub(super) fn has_threads(&self) -> bool {
        self.active.values().any(|stream| stream.thread.is_some())
    }

    pub(super) fn mark_dirty(&mut self, thread: Option<&str>) {
        for stream in self.active.values_mut() {
            if stream.thread.as_ref().is_some_and(|selection| thread.is_none_or(|id| selection.id == id)) {
                stream.dirty = true;
            }
        }
    }

    pub(super) fn has_shell(&self) -> bool {
        self.active.values().any(|stream| matches!(stream.kind, Kind::Shell { .. }))
    }

    pub(super) fn mark_shell_dirty(&mut self, seen: std::time::Instant) {
        self.saved_at = Some(seen);
        for stream in self.active.values_mut().filter(|stream| matches!(stream.kind, Kind::Shell { .. })) {
            stream.dirty = true;
        }
    }

    pub(super) fn needs_refresh(&self) -> bool {
        self.active.values().any(|stream| stream.dirty && !stream.waiting_for_ack)
            || self.vcs.values().any(vcs::Watch::is_new)
            || self.setups.values().any(worktree_setup::Watch::is_new)
            || self.outputs.values().any(command_output::Watch::is_new)
    }

    fn mark_lifecycle_dirty(&mut self) {
        for stream in self.active.values_mut().filter(|stream| matches!(stream.kind, Kind::Lifecycle)) {
            stream.dirty = true;
        }
    }

    pub(super) fn interrupt(&mut self, id: &RpcId) -> Option<Value> {
        if self.active.remove(id).is_none()
            && self.desktop.remove(id).is_none()
            && self.vcs.remove(id).is_none()
            && self.setups.remove(id).is_none()
            && self.outputs.remove(id).is_none()
            && !self.relays.interrupt(id)
            && self.finds.remove(id).is_none()
        {
            return None;
        }
        Some(
            json!({"_tag":"Exit","requestId":id,"exit":{"_tag":"Failure","cause":[{"_tag":"Interrupt","fiberId":null}]}}),
        )
    }

    pub(super) async fn update(
        &mut self,
        authority: &Arc<auth::Authority>,
        config: &Value,
        sid: &str,
        socket: &mut WebSocket,
        dirty_only: bool,
    ) -> bool {
        if !dirty_only && !desktop::update(&mut self.desktop, authority, sid, socket).await {
            return false;
        }
        if !vcs::update(&mut self.vcs, authority, sid, socket).await {
            return false;
        }
        if !worktree_setup::update(&mut self.setups, authority, sid, socket).await {
            return false;
        }
        if !command_output::update(&mut self.outputs, authority, sid, socket).await {
            return false;
        }
        if self.active.is_empty() {
            self.threads = thread_detail::Feed::default();
            return true;
        }
        let generation = crate::provider_status::generation();
        let mut runs = false;
        let mut counts = false;
        let mut settings = false;
        let mut automations = false;
        let mut wants_telemetry = false;
        let mut shell_trims = Vec::new();
        let active_threads: BTreeSet<_> = self
            .active
            .values()
            .filter_map(|stream| stream.thread.clone())
            .collect();
        let mut requested_threads = BTreeMap::new();
        for (request_id, stream) in self
            .active
            .iter_mut()
            // The sidebar waits for a save rather than the tick, which would rebuild it again.
            .filter(|(_, stream)| {
                let ticked = !dirty_only && !matches!(stream.kind, Kind::Shell { .. });
                !stream.waiting_for_ack && (ticked || stream.dirty)
            })
        {
            stream.dirty = false;
            match stream.kind {
                Kind::Runs { .. } => runs = true,
                Kind::Counts => counts = true,
                Kind::Config => settings = true,
                Kind::Lifecycle | Kind::Idle => {}
                Kind::ResourceTelemetry => wants_telemetry = true,
                Kind::ScheduledTasks => automations = true,
                Kind::Shell { trims, .. } => {
                    if !shell_trims.contains(&trims) {
                        shell_trims.push(trims);
                    }
                }
                Kind::Thread { after_sequence, .. } => {
                    if let Some(thread) = &stream.thread {
                        let after = stream
                            .previous
                            .as_ref()
                            .and_then(|snapshot| snapshot["snapshotSequence"].as_u64())
                            .or(after_sequence);
                        requested_threads.insert(request_id.clone(), (thread.clone(), after));
                    }
                }
            }
        }
        let a = authority.clone();
        let sid = sid.to_owned();
        let http_sources = self.http_sources;
        let mut feed = std::mem::take(&mut self.feed);
        let shell = (!shell_trims.is_empty())
            .then(|| self.shell.get_or_insert_with(|| authority.shell_feed()).clone());
        let mut threads = std::mem::take(&mut self.threads);
        let signal = shell.as_ref().and_then(|_| self.saved_at.take());
        let result = tokio::task::spawn_blocking(move || {
            if !a.has_scope(&sid, READ_SCOPE) {
                return None;
            }
            let values = if runs || counts {
                feed.read(a.dir(), runs, counts)
            } else {
                Ok([None, None])
            };
            let settings = settings.then(|| {
                let mut state = rpc_config::state(a.dir(), a.has_scope(&sid, "diagnostics:read"));
                super::limit_sources::shape_settings(&mut state["settings"], http_sources);
                Arc::new(state)
            });
            let telemetry = (wants_telemetry && a.has_scope(&sid, "diagnostics:read"))
                .then(super::super::diagnostics::resource_telemetry_snapshot);
            let tasks = automations
                .then(|| scheduled_tasks::list(a.dir(), a.has_scope(&sid, OPERATE_SCOPE)).map(Arc::new).map_err(|_| ()))
                .transpose();
            let snapshot = shell.map_or_else(
                || Ok(Vec::new()),
                |shell| {
                    let mut shell = shell.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let views = shell_trims
                        .into_iter()
                        .map(|trims| Ok((trims, shell.view(a.dir(), trims, signal).map_err(|_| ())?)))
                        .collect::<Result<Vec<_>, ()>>();
                    if views.is_err() {
                        *shell = shell::Feed::default();
                    }
                    views
                },
            );
            let details = threads
                .read(a.dir(), &active_threads, &requested_threads)
                .map_err(|_| ());
            a.has_scope(&sid, READ_SCOPE)
                .then_some((feed, threads, values, settings, telemetry, tasks, snapshot, details))
        })
        .await;
        let (values, settings, telemetry, tasks, snapshot, details) = match result {
            Ok(Some((feed, threads, values, settings, telemetry, tasks, snapshot, details))) => {
                self.feed = feed;
                self.threads = threads;
                (values, settings, telemetry, tasks, snapshot, details)
            }
            failure => {
                let denied = matches!(failure, Ok(None));
                for (id, _) in std::mem::take(&mut self.active) {
                    let reply = if denied {
                        read_denied(&id)
                    } else {
                        exit(&id, None)
                    };
                    if socket.send(reply_frame(reply)).await.is_err() {
                        return false;
                    }
                }
                return true;
            }
        };
        let failed: Vec<_> = self
            .active
            .iter()
            .filter(|(id, stream)| match stream.kind {
                Kind::Runs { .. } | Kind::Counts => values.is_err(),
                Kind::Shell { .. } => snapshot.is_err(),
                Kind::ScheduledTasks => tasks.is_err(),
                Kind::Thread { .. } => match &details {
                    Ok(details) => details.get(*id).is_some_and(|update| !matches!(update, Ok(Some(_)))),
                    Err(()) => true,
                },
                Kind::Config | Kind::Lifecycle | Kind::Idle => false,
                Kind::ResourceTelemetry => telemetry.is_none(),
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in failed {
            let reply = match self.active.remove(&id).and_then(|stream| stream.thread) {
                Some(thread) if details.as_ref().ok().and_then(|details| details.get(&id)).is_some_and(Result::is_err) => {
                    failure(&id, json!({"_tag":"OrchestrationV2GetThreadProjectionError","threadId":thread.id,
                        "message":format!("Failed while replaying orchestration V2 thread {}", thread.id)}))
                }
                Some(thread) => missing_thread(&id, &thread.id),
                None => exit(&id, None),
            };
            if socket.send(reply_frame(reply)).await.is_err() {
                return false;
            }
        }
        let values = values.unwrap_or([None, None]);
        let lifecycle = Some(self.lifecycle.borrow().clone());
        let snapshot = snapshot.unwrap_or_default();
        let tasks = tasks.unwrap_or_default();
        let mut details = details.unwrap_or_default();
        let sources = self.active.values().any(|stream| (stream.source_updates || stream.usage_commands) && !stream.waiting_for_ack)
            .then(|| super::limit_sources::current(authority.dir()));
        let coverage = sources.as_deref().map(super::limit_sources::command_coverage);
        for (id, stream) in self
            .active
            .iter_mut()
            .filter(|(_, stream)| !stream.waiting_for_ack)
        {
            if dirty_only
                && !matches!(stream.kind, Kind::Lifecycle | Kind::Shell { .. })
                && !details.contains_key(id)
            {
                continue;
            }
            let (thread_snapshot, replay) =
                details.remove(id).and_then(Result::ok).flatten().map_or((None, None), |update| {
                    (Some(update.snapshot), update.replay)
                });
            let view = match stream.kind {
                Kind::Shell { trims, .. } => {
                    snapshot.iter().find(|entry| entry.0 == trims).map(|entry| entry.1.clone())
                }
                _ => None,
            };
            let value = match stream.kind {
                Kind::Runs { .. } => &values[0],
                Kind::Counts => &values[1],
                Kind::Config => &settings,
                Kind::Lifecycle => &lifecycle,
                Kind::ResourceTelemetry => &telemetry,
                Kind::ScheduledTasks => &tasks,
                Kind::Shell { .. } => &view.as_ref().map(|view| view.sent.clone()),
                Kind::Thread { .. } => &thread_snapshot,
                Kind::Idle => &None,
            };
            let Some(value) = value else {
                continue;
            };
            let unchanged = stream.previous.as_ref().is_some_and(|previous| {
                Arc::ptr_eq(previous, value)
                    || (matches!(stream.kind, Kind::Config | Kind::ScheduledTasks) && previous == value)
                    || (matches!(stream.kind, Kind::ResourceTelemetry)
                        && previous["readAt"] == value["readAt"])
            });
            // A probe that finishes between snapshots arrives as `providerStatuses`, as in Node.
            let probed =
                unchanged && matches!(stream.kind, Kind::Config) && stream.statuses != generation;
            let sources_changed = stream.source_updates
                && stream.previous_sources.as_ref() != sources.as_ref();
            let commands_changed = stream.usage_commands && stream.previous_coverage.as_ref() != coverage.as_ref();
            if unchanged && !probed && !sources_changed && !commands_changed {
                continue;
            }
            if matches!(stream.kind, Kind::Config) {
                stream.statuses = generation;
            }
            let initial = stream.previous.is_none();
            let caught_up = initial
                && matches!(stream.kind, Kind::Thread { after_sequence: Some(sequence), .. }
                    if value["snapshotSequence"].as_u64() == Some(sequence));
            let replayed = replay.is_some() || matches!(stream.kind, Kind::Lifecycle);
            let mut items = match stream.kind {
                Kind::Lifecycle => lifecycle_items(value, stream.previous.as_deref()),
                Kind::Shell { .. } if !unchanged => view
                    .as_ref()
                    .zip(stream.previous_shell.as_deref().zip(stream.previous.as_deref()))
                    .and_then(|(view, (before, held))| {
                        shell::changes(before, &view.full, held, &view.sent)
                    })
                    .unwrap_or_default(),
                _ => replay.unwrap_or_default(),
            };
            if !caught_up && !replayed && items.is_empty() && (!unchanged || probed || commands_changed) {
                items.push(match (&stream.previous, stream.kind) {
                    (Some(previous), Kind::Runs { changes: true }) => changes(previous, value),
                    (Some(previous), Kind::Config)
                        if !commands_changed && only_keybindings_changed(previous, value) =>
                    {
                        json!({"version":1,"type":"keybindingsUpdated","payload":{"keybindings":value["keybindings"],"issues":value["issues"]}})
                    }
                    (_, Kind::Config) => {
                        let mut config = rpc_config::snapshot(authority.dir(), config, value.as_ref().clone());
                        if stream.usage_commands && let Some(coverage) = &coverage {
                            stream.previous_coverage = Some(coverage.clone());
                            super::limit_sources::with_commands(&mut config["providers"], coverage.clone());
                        }
                        if probed || (commands_changed && unchanged) {
                            json!({"version":1,"type":"providerStatuses","payload":{"providers":config["providers"].take()}})
                        } else {
                            json!({"version":1,"type":"snapshot","config":config})
                        }
                    }
                    (_, Kind::Shell { .. }) => json!({"kind":"snapshot","snapshot":value.as_ref()}),
                    _ => value.as_ref().clone(),
                });
            }
            if stream.thread.is_some() {
                for item in &mut items {
                    if let Some(bodies) = &mut stream.thread_bodies {
                        bodies.apply(item);
                    }
                    if item["kind"] == "snapshot" {
                        stream.thread_encoding.snapshot(item);
                    }
                }
            }
            if initial
                && matches!(
                    stream.kind,
                    Kind::Shell { completion: true, .. }
                        | Kind::Thread {
                            completion: true,
                            ..
                        }
                )
            {
                items.push(json!({"kind":"synchronized"}));
            }
            if sources_changed {
                stream.previous_sources.clone_from(&sources);
                items.push(json!({"version":1,"type":"usageLimitSourcesUpdated","payload":{"sources":sources}}));
            }
            if !items.is_empty() {
                let frame = json!({"_tag":"Chunk","requestId":id,"values":items});
                if socket.send(reply_frame(frame)).await.is_err() {
                    return false;
                }
                stream.waiting_for_ack = true;
            }
            stream.previous = Some(value.clone());
            stream.previous_shell = view.map(|view| view.full);
        }
        true
    }
}

fn lifecycle_items(snapshot: &Value, previous: Option<&Value>) -> Vec<Value> {
    let after = previous
        .and_then(Value::as_array)
        .and_then(|events| events.last())
        .and_then(|event| event["sequence"].as_u64())
        .unwrap_or(0);
    snapshot.as_array().into_iter().flatten()
        .filter(|event| event["sequence"].as_u64().is_some_and(|sequence| sequence > after))
        .cloned()
        .collect()
}

fn only_keybindings_changed(previous: &Value, next: &Value) -> bool {
    let same = |key: &str| previous[key] == next[key];
    ["settings", "providers", "editors"].into_iter().all(same)
        && !(same("keybindings") && same("issues"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_changed_threads_refresh_when_ready() {
        let mut subscriptions = Subscriptions::new(Lifecycle::default(), false);
        let id = RpcId::Text("request".into());
        let input = json!({
            "tag": "orchestration.subscribeThread",
            "payload": { "threadId": "thread" }
        });
        assert!(subscriptions.start(&id, &input));
        assert!(subscriptions.needs_refresh());

        let stream = subscriptions.active.get_mut(&id).unwrap();
        stream.dirty = false;
        stream.waiting_for_ack = true;
        subscriptions.mark_dirty(Some("unrelated"));
        assert!(!subscriptions.active[&id].dirty);
        subscriptions.mark_dirty(Some("thread"));
        assert!(!subscriptions.needs_refresh());

        subscriptions.ack(&id);
        assert!(subscriptions.needs_refresh());
    }

    #[test]
    fn the_sidebar_refreshes_on_subscribe_and_after_a_save() {
        let mut subscriptions = Subscriptions::new(Lifecycle::default(), false);
        assert!(!subscriptions.has_shell());
        let id = RpcId::Text("request".into());
        let input = json!({"tag": "orchestration.subscribeShell", "payload": {}});
        assert!(subscriptions.start(&id, &input));
        assert!(subscriptions.has_shell() && subscriptions.needs_refresh());

        subscriptions.active.get_mut(&id).unwrap().dirty = false;
        subscriptions.mark_shell_dirty(std::time::Instant::now());
        assert!(subscriptions.needs_refresh());
    }

    #[test]
    fn allows_more_than_eight_concurrent_subscriptions_like_node() {
        let mut subs = Subscriptions::new(Lifecycle::default(), false);
        let tags = [
            "subscribeServerConfig",
            "orchestration.subscribeShell",
            "subscribeServerLifecycle",
            "subscribeResourceTelemetry",
            "scheduledTasks.subscribe",
            "subscribeVcsStatus",
            "subscribeWorktreeSetup",
            "workflows.subscribe",
            "workflows.counts",
            "pullRequests.subscribeRefreshes",
            "pullRequests.subscribeLinkedThreadRefreshes",
        ];
        for (idx, tag) in tags.iter().enumerate() {
            let id = RpcId::Text(format!("req-{idx}"));
            let input = json!({ "tag": tag, "payload": { "cwd": ".", "threadId": "thread" } });
            assert!(subs.start(&id, &input), "failed to start {tag}");
        }
        let thread_id = RpcId::Text("req-thread".to_owned());
        let thread_input = json!({
            "tag": "orchestration.subscribeThread",
            "payload": { "threadId": "thread-1", "afterSequence": null }
        });
        assert!(subs.start(&thread_id, &thread_input));
        assert_eq!(subs.active.len() + subs.vcs.len() + subs.setups.len(), 12);
    }

    #[tokio::test]
    async fn migration_completion_survives_ack_and_replaces_running_for_new_subscribers() {
        let lifecycle = Lifecycle::default();
        lifecycle.publish("legacyThreadMigration", json!({"status":"running","totalThreadCount":2}));
        lifecycle.publish("welcome", json!({}));
        lifecycle.publish("ready", json!({}));
        let mut subscriptions = Subscriptions::new(lifecycle.clone(), false);
        let id = RpcId::Text("early".to_owned());
        assert!(subscriptions.start(&id, &json!({"tag":"subscribeServerLifecycle","payload":{}})));

        let running = subscriptions.lifecycle.borrow().clone();
        let initial = lifecycle_items(&running, None);
        assert_eq!(initial[0]["payload"], json!({"status":"running","totalThreadCount":2}));
        assert_eq!(initial[0]["sequence"], 1);
        let stream = subscriptions.active.get_mut(&id).unwrap();
        stream.dirty = false;
        stream.waiting_for_ack = true;
        stream.previous = Some(running.clone());

        let complete = json!({"status":"complete","totalThreadCount":2});
        lifecycle.publish("legacyThreadMigration", complete.clone());
        assert_eq!(subscriptions.wake().await, Some(None));
        assert!(!subscriptions.needs_refresh());
        subscriptions.ack(&id);
        assert!(subscriptions.needs_refresh());

        let latest = subscriptions.lifecycle.borrow().clone();
        let completion = json!({"version":1,"sequence":4,"type":"legacyThreadMigration","payload":complete});
        assert_eq!(lifecycle_items(&latest, Some(&running)), [completion.clone()]);
        assert_eq!(lifecycle_items(&latest, None), [initial[1].clone(), initial[2].clone(), completion]);
        assert!(lifecycle_items(&latest, Some(&latest)).is_empty());
    }
}

fn changes(previous: &Value, next: &Value) -> Value {
    // After toggling workflows, clients need the entire new catalog and state.
    if previous["workflows"] != next["workflows"] || previous["definition"] != next["definition"] {
        return next.clone();
    }
    let (runs, removed) = changed_entries(&previous["runs"], &next["runs"], "runId");
    let (questions, closed) = changed_entries(&previous["questions"], &next["questions"], "name");
    let removed: Vec<_> = removed.iter().map(|run| &run["runId"]).collect();
    let closed: Vec<_> = closed
        .iter()
        .map(|q| json!({"runId":q["runId"],"name":q["name"]}))
        .collect();
    json!({"_tag":"changed","runs":runs,"removed":removed,"questions":questions,"closed":closed})
}

fn changed_entries<'a>(
    previous: &'a Value,
    next: &'a Value,
    field: &str,
) -> (Vec<&'a Value>, Vec<&'a Value>) {
    fn key<'a>(entry: &'a Value, field: &str) -> (&'a str, &'a str) {
        (
            entry["runId"].as_str().unwrap_or_default(),
            entry[field].as_str().unwrap_or_default(),
        )
    }
    let previous = previous.as_array().map_or(&[][..], Vec::as_slice);
    let next = next.as_array().map_or(&[][..], Vec::as_slice);
    let mut old: HashMap<_, _> = previous
        .iter()
        .map(|entry| (key(entry, field), entry))
        .collect();
    let updated = next
        .iter()
        .filter(|entry| old.remove(&key(entry, field)) != Some(*entry))
        .collect();
    let removed = previous
        .iter()
        .filter(|entry| old.contains_key(&key(entry, field)))
        .collect();
    (updated, removed)
}
