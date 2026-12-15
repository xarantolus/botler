//! Agent instances: waking pi in a container, delivering queued events, metering usage, and
//! putting idle instances to sleep.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use botler_core::catalog;
use botler_core::defs::{AgentDef, Budget, Environment, MountMode, Workspace};
use botler_core::event::kinds;
use botler_core::loops::TurnLog;
use botler_core::payloads::{
    AgentIdlePayload, BuiltinPayload, DeliveryEnvelope, EnvironmentUpdatedPayload, MessagePayload, SendMode,
};
use botler_core::{Event, Source};
use botler_runtime::{ContainerSpec, Disposition, Mount, PiClient, PiError, PiEvent, PiEventKind, Streaming};
use botler_store::{Delivery, Dialog, Instance, InstanceState};
use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use serde_json::json;
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::agent_env::AgentEnv;
use crate::auth::Principal;
use crate::environment::{self, Runnable};
use crate::hub::{Hub, HubError, Live, Result, builtin};
use crate::phase::{AgentStatus, WakePhase, WakeStep};
use crate::{images, ops, pi_config, prompt};

/// The forwarder (`images/agent-base/forward.mjs`, shipped with the hub and mounted).
pub const FORWARDER: &str = "/botler/forward/forward.mjs";
/// Attempts before a delivery pi keeps rejecting is dropped.
const MAX_ATTEMPTS: i64 = 5;
/// Every agent's persistent home: `$HOME` and the working directory.
pub const HOME: &str = "/home/agent";
/// Where a `workspace = "monorepo"` agent's own clone is mounted, inside its home.
pub const MONOREPO: &str = "/home/agent/monorepo";

pub struct LiveAgent {
    pub instance: String,
    pub wake: String,
    pub container: String,
    pub pi: PiClient,
    /// What this container was started with. When the applied definitions or the chat's grants
    /// change it, the agent is restarted between turns (see [`drifted`]).
    env: AgentEnv,
    /// The applied commit and grants `env` was last found current for (skips recomputing it).
    checked: std::sync::Mutex<String>,
    /// What changed since its previous container, told with its next delivery.
    changes: std::sync::Mutex<Vec<String>>,
    busy: AtomicBool,
    /// pi is compacting the session (between its `compaction_start` and `compaction_end`).
    compacting: AtomicBool,
    /// The user's messages handed to pi as steers in its current run: pi holds them until the
    /// running tool calls are done. Until the session shows them, the web app lists them as on
    /// their way (they can no longer be taken back).
    steered: std::sync::Mutex<Vec<String>>,
    last_active: std::sync::Mutex<DateTime<Utc>>,
    /// Set when the hub stops the agent on purpose (idle, kill switch), so the exit is not a crash.
    stopping: AtomicBool,
    /// The hub aborted the running turn (the user's stop, a budget, the kill switch): pi's
    /// "operation was aborted" ending it is not a model failure to retry.
    aborted: AtomicBool,
    /// The running turn answers the user: its end counts as the chat writing (the list's order).
    answering: AtomicBool,
    /// What it did this turn: decides whether its parent hears about the end of the turn.
    turn: std::sync::Mutex<TurnLog>,
    /// The error of the turn's last model call, if it failed: the turn failed when it settles.
    error: std::sync::Mutex<Option<(String, Option<String>)>>,
    /// Held while a delivery is handed to pi and recorded as delivered. pi can start and settle
    /// the turn before its response to the prompt is processed, so the end-of-turn handling takes
    /// it before looking up the delivery that started the turn.
    delivering: Mutex<()>,
    kill: Mutex<Option<oneshot::Sender<()>>>,
    /// Set when it mounts a share read-write: pending uploads are drained through it before a stop.
    drain: Option<Arc<dyn botler_runtime::Containers>>,
    /// Shares that failed to mount have been reported (once per wake).
    mounts_reported: AtomicBool,
    /// What it did this wake, for its memory checkpoint ([`crate::checkpoint`]).
    since: std::sync::Mutex<crate::checkpoint::Since>,
}

impl LiveAgent {
    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn compacting(&self) -> bool {
        self.compacting.load(Ordering::SeqCst)
    }

    /// Abort the running turn; it ends without counting as a failure.
    pub async fn abort(&self) -> std::result::Result<(), PiError> {
        self.aborted.store(true, Ordering::SeqCst);
        self.pi.abort().await
    }

    /// Being stopped: its container is on the way out, so nothing more is delivered to it (the
    /// exit wakes the dispatcher, which delivers to a fresh container instead).
    pub fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    /// Deliveries of the user's messages pi holds as steers (see `steered`).
    pub fn steered(&self) -> Vec<String> {
        self.steered.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn touch(&self) {
        *self.last_active.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Utc::now();
    }

    /// The agent sent `to` a message through the hub during its current turn.
    pub fn record_message(&self, to: &str) {
        self.turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner).messaged(to);
    }

    fn turn(&self) -> std::sync::MutexGuard<'_, TurnLog> {
        self.turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The turn's model error and what the call went to.
    fn error(&self) -> std::sync::MutexGuard<'_, Option<(String, Option<String>)>> {
        self.error.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn since(&self) -> std::sync::MutexGuard<'_, crate::checkpoint::Since> {
        self.since.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn last_active(&self) -> DateTime<Utc> {
        *self.last_active.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) async fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(containers) = &self.drain {
            crate::mounts::drain(containers, &self.container).await;
        }
        if let Some(k) = self.kill.lock().await.take()
            && k.send(()).is_err()
        {
            tracing::debug!(instance = %self.instance, "agent already exited");
        }
    }
}

/// Live pi connections, by instance name.
#[derive(Default)]
pub struct Agents {
    live: Mutex<HashMap<String, Arc<LiveAgent>>>,
    /// The current wake id per instance. Agent tokens are valid only for their wake, so a
    /// stopped session's token is dead immediately. Registered before the container starts,
    /// because pi connects to MCP as soon as it boots.
    wakes: Mutex<HashMap<String, String>>,
    /// Consecutive unexpected exits per instance, and when the next start is allowed.
    crashes: Mutex<HashMap<String, (u32, DateTime<Utc>)>>,
    /// What waking is doing right now, or why the last wake failed (for viewers).
    phases: Mutex<HashMap<String, WakePhase>>,
    /// Serialises waking per instance so one is never started twice; others wake meanwhile (a
    /// wake can build an image for minutes).
    waking: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    /// Instances a delivery task runs for (one at a time each, all instances at once), and
    /// whether a pass skipped it meanwhile (then another pass follows the task).
    delivering: Mutex<HashMap<String, bool>>,
    /// The applied commit and when it was first seen, to restart agents once per burst of merges.
    applied_at: Mutex<Option<(String, DateTime<Utc>)>>,
    /// The hub is shutting down: turns it aborts were cut off, not ended (resumed at boot).
    shutting_down: AtomicBool,
}

impl std::fmt::Debug for Agents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Agents(..)")
    }
}

impl Agents {
    pub async fn get(&self, instance: &str) -> Option<Arc<LiveAgent>> {
        self.live.lock().await.get(instance).cloned()
    }

    pub async fn all(&self) -> Vec<Arc<LiveAgent>> {
        self.live.lock().await.values().cloned().collect()
    }

    /// The current wake phase or last wake error of an instance, if any.
    pub async fn phase(&self, instance: &str) -> Option<WakePhase> {
        self.phases.lock().await.get(instance).cloned()
    }

    /// Make `wake` the current session of `instance`: tokens of any other wake stop working.
    pub async fn begin_wake(&self, instance: &str, wake: &str) {
        self.wakes.lock().await.insert(instance.to_string(), wake.to_string());
    }

    /// Whether `wake` is the current session of `instance`.
    pub async fn is_current(&self, instance: &str, wake: &str) -> bool {
        self.wakes.lock().await.get(instance).is_some_and(|w| w == wake)
    }
}

pub fn container_name(hub: &Hub, instance: &str) -> String {
    format!("botler-{}-agent-{instance}", hub.id)
}

pub fn branch_for(instance: &str) -> String {
    format!("agents/{instance}/work")
}

/// Deliver everything queued, waking instances as needed.
pub async fn dispatch_pending(hub: &Arc<Hub>) -> Result<()> {
    if hub.paused().await? {
        return Ok(());
    }
    // Each instance in its own task: one waking slowly (building its image) holds up no other.
    let mut tasks = Vec::new();
    for (name, wakes) in hub.store.instances_with_pending().await? {
        // Notes alone never wake an agent; they ride along with whatever wakes it next.
        if !wakes && hub.agents.get(&name).await.is_none_or(|a| a.stopping()) {
            continue;
        }
        {
            let mut running = hub.agents.delivering.lock().await;
            if let Some(skipped) = running.get_mut(&name) {
                *skipped = true; // a task for it runs; another pass follows it
                continue;
            }
            running.insert(name.clone(), false);
        }
        let hub = hub.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(e) = deliver_to(&hub, &name).await {
                tracing::warn!(instance = %name, error = %e, "delivery deferred");
            }
            if hub.agents.delivering.lock().await.remove(&name) == Some(true) {
                hub.dispatch_notify.notify_one();
            }
        }));
    }
    for t in tasks {
        if let Err(e) = t.await {
            tracing::error!(error = %e, "a delivery task panicked");
        }
    }
    Ok(())
}

async fn deliver_to(hub: &Arc<Hub>, name: &str) -> Result<()> {
    let instance = hub.store.instance(name).await?;
    if instance.state == InstanceState::Archived {
        crate::restore::restore(hub, name, false).await?;
    }
    if let Some(b) = hub.store.breaker(&format!("instance:{name}")).await? {
        tracing::debug!(instance = %name, reason = %b.reason, "instance paused by breaker; deliveries wait");
        return Ok(());
    }
    if let Some(b) = crate::holds::held(hub, name).await? {
        tracing::debug!(instance = %name, provider = %b.subject, "its provider is held; deliveries wait");
        return Ok(());
    }
    if hub.agents.get(name).await.is_some_and(|a| a.stopping()) {
        return Ok(()); // delivered to its next container once this one has exited
    }
    if let Some(agent) = hub.agents.get(name).await
        && drifted(hub, &agent).await?
    {
        // A merge or a grant changed what its container should be: restart it (once its turn is
        // over) so the delivery reaches the new one. The exit wakes the dispatcher again. pi's
        // own compaction before a prompt counts as busy: stopping it loses the prompt.
        if !agent.busy() && !agent.pi.is_busy().await? {
            tracing::info!(instance = %name, "environment changed; restarting the container");
            agent.stop().await;
        }
        return Ok(());
    }
    let agent = ensure_awake(hub, &instance).await?;
    if !agent.env.env.mounts.is_empty() && !agent.mounts_reported.load(Ordering::SeqCst) {
        // pi answers only once the mount entrypoint has handed over to it.
        agent.pi.is_busy().await?;
        let failed = crate::mounts::failures(hub, &agent.container, &agent.env.env).await?;
        let notes = crate::mounts::report(hub, name, &failed).await?;
        agent.changes.lock().unwrap_or_else(std::sync::PoisonError::into_inner).extend(notes);
        agent.mounts_reported.store(true, Ordering::SeqCst);
    }
    // pi refuses prompts while it compacts: the deliveries wait for the loop's next round.
    if agent.pi.is_compacting().await? {
        return Ok(());
    }
    // A turn this loop started may not show as busy yet: queued messages wait for it too.
    let mut started = false;
    let changes = std::mem::take(&mut *agent.changes.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    if !changes.is_empty() {
        // Ahead of the rest, as a note: the agent reads it with what woke it.
        let payload = BuiltinPayload::EnvironmentUpdated(EnvironmentUpdatedPayload { changes });
        let ev = builtin(payload, Source::Hub)?.to(name);
        hub.store.append_event(&ev).await?;
        hub.store.mark_routed(&ev.id.to_string()).await?;
        let d = hub.store.enqueue_delivery_with(&ev.id.to_string(), name, None, None, true, None).await?;
        started |= deliver_one(hub, &agent, &d, started).await?;
    }
    for d in hub.store.pending_deliveries(name).await? {
        started |= deliver_one(hub, &agent, &d, started).await?;
    }
    Ok(())
}

/// Below this, compacting saves little (pi keeps the most recent sixth of `compact_at` anyway).
const IDLE_COMPACT_FLOOR: u64 = 40_000;
/// The quiet spell (its last activity) each chat's warm compaction was last tried for.
const IDLE_COMPACTED: &str = "hub:idle-compacted";

/// Compact a chat quiet for `defaults.compact_when_idle` while its provider still has the context
/// cached (reading it costs a fraction then): its next turn, maybe hours later, starts from a
/// summary instead of sending the whole old context again, uncached. Once per quiet spell (a
/// compaction that fails is not tried again), in the background: it can take minutes.
async fn compact_warm(agent: &Arc<LiveAgent>, hub: &Hub) -> Result<()> {
    let spell = agent.last_active().to_rfc3339();
    if hub.store.kv_get(IDLE_COMPACTED, &agent.instance).await?.as_deref() == Some(spell.as_str()) {
        return Ok(());
    }
    hub.store.kv_set(IDLE_COMPACTED, &agent.instance, &spell).await?;
    if agent.pi.is_busy().await? {
        return Ok(());
    }
    let stats = agent.pi.session_stats().await?;
    let tokens = stats.pointer("/contextUsage/tokens").and_then(serde_json::Value::as_u64).unwrap_or(0);
    if tokens < IDLE_COMPACT_FLOOR {
        return Ok(());
    }
    tracing::info!(instance = %agent.instance, tokens, "quiet chat: compacting while its context is cached");
    let agent = agent.clone();
    tokio::spawn(async move {
        match agent.pi.compact().await {
            // Still compacting: pi reports the end in the session.
            Ok(()) | Err(PiError::Timeout { .. }) => {}
            // All of it is recent: pi keeps that anyway.
            Err(PiError::Rejected { error, .. }) if error.starts_with("Nothing to compact") => {
                tracing::info!(instance = %agent.instance, %error, "quiet chat: nothing old enough to compact");
            }
            Err(e) => tracing::warn!(instance = %agent.instance, error = %e, "could not compact the quiet chat"),
        }
    });
    Ok(())
}

/// A message the user queued: held (pending, cancellable) until the agent's whole run ends. One
/// sent as a steer goes to pi right away instead, which adds it, with any other steers waiting,
/// once the running tool calls are done, before its next model call (a running tool is never
/// stopped).
fn is_queued_message(ev: &Event) -> Result<bool> {
    Ok(ev.user_message()?.is_some_and(|m| m.mode == Some(SendMode::Queue)))
}

/// The text pi receives for one delivery. The botler extension recognises the prefix, drops
/// duplicate ids, and renders the header. `previous` is when the instance's last delivery
/// arrived: the header notes a long gap since then. `open` are the chat's open requests: a
/// user's message lists them, since a reply in the chat often answers one.
/// Also returns the event's whole text when it is longer than [`MAX_BODY`]: the envelope then
/// carries its start, and the rest is for the chat's inbox ([`event_file`]).
pub fn envelope(
    d: &Delivery,
    ev: &Event,
    tz: chrono_tz::Tz,
    now: DateTime<Utc>,
    previous: Option<DateTime<Utc>>,
    open: &[Dialog],
) -> Result<(String, Option<String>)> {
    let mut rendered = catalog::render(ev, d.prompt.as_deref());
    if ev.source == Source::User && !open.is_empty() {
        let list: Vec<String> = open.iter().map(|o| format!("- `{}`: {}", o.id, o.question)).collect();
        rendered.push_str(&format!(
            "\n\n(Your requests still open:\n{}\nIf this message answers one or makes it moot, withdraw it with cancel_request.)",
            list.join("\n")
        ));
    }
    // The user's own words always go in whole; a large event (a trial's output, a digest of
    // listings) would otherwise fill the context and be resent on every call until compacted.
    let mut full = None;
    if ev.source != Source::User && rendered.len() > MAX_BODY {
        let cut = rendered.floor_char_boundary(MAX_BODY);
        let rest = rendered.len() - cut;
        let shown = format!(
            "{}\n\n[… {rest} more characters: the whole event is in {}/{}]",
            &rendered[..cut],
            crate::uploads::INBOX,
            event_file(ev)
        );
        full = Some(std::mem::replace(&mut rendered, shown));
    }
    let body = DeliveryEnvelope {
        id: d.id.clone(),
        event: ev.id.to_string(),
        kind: ev.kind.clone(),
        from: ev.source.key(),
        provenance: ev.provenance,
        correlation: ev.correlation.unwrap_or(ev.id).to_string(),
        body: rendered,
        quiet: d.quiet,
        at: botler_core::clock::format_local(now, tz),
        gap: botler_core::clock::gap_note(now, previous),
    };
    let json = serde_json::to_string(&body)?;
    Ok((format!("botler:delivery {json}"), full))
}

/// How much of an event's text goes into the context (about 2k tokens).
pub const MAX_BODY: usize = 8_000;

/// Where a large event's whole text is, under the chat's inbox.
pub fn event_file(ev: &Event) -> String {
    format!("events/{}.md", ev.id)
}

/// Hand one delivery to pi. Returns whether it started a turn; a queued message is left pending
/// while one runs (`turn_started`: by this dispatch, maybe not reported busy yet).
async fn deliver_one(hub: &Hub, agent: &LiveAgent, d: &Delivery, turn_started: bool) -> Result<bool> {
    let ev = hub.store.event(&d.event_id).await?;
    let busy = agent.pi.is_busy().await?;
    if (busy || turn_started) && is_queued_message(&ev)? {
        tracing::debug!(delivery = %d.id, "queued message waits for the turn to end");
        return Ok(false);
    }
    let previous = hub.store.last_delivered(&d.instance).await?.and_then(|p| p.delivered_at);
    let open = match ev.source {
        Source::User => hub.store.open_dialogs().await?.into_iter().filter(|o| o.instance == d.instance).collect(),
        _ => Vec::new(),
    };
    let (text, full) = envelope(d, &ev, hub.applied().await.defs.timezone, Utc::now(), previous, &open)?;
    if let Some(full) = full {
        let path = hub.paths.inbox(&d.instance).join(event_file(&ev));
        if let Some(dir) = path.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        tokio::fs::write(&path, full).await?;
    }
    let streaming = if busy {
        // The user and urgent events interrupt at the next turn boundary; everything else waits.
        Some(if ev.urgent || ev.source == Source::User { Streaming::Steer } else { Streaming::FollowUp })
    } else {
        None
    };
    hub.store.mark_delivery_attempt(&d.id).await?;
    let starts = !busy && !d.quiet;
    if starts {
        // In flight from now on (before pi reports it): a hub that stops here resumes it at boot.
        hub.store.begin_turn(&d.instance).await?;
    }
    let _delivering = agent.delivering.lock().await;
    // A message, from the user or another chat, is what the chat list's time shows (and the reply
    // to it); hub events and timers are not. Marked before pi gets it: a quick turn can settle
    // before `prompt` returns, and its reply would then count for the next turn instead.
    let message = ev.source == Source::User || ev.kind == kinds::MESSAGE;
    let was_answering = message && agent.answering.swap(true, Ordering::SeqCst);
    let result = agent.pi.prompt(&text, &[], streaming).await;
    if message && !was_answering && result.is_err() {
        agent.answering.store(false, Ordering::SeqCst);
    }
    if starts && matches!(result, Ok(Disposition::Handled) | Err(PiError::Rejected { .. })) {
        hub.store.end_turn(&d.instance, false).await?; // no turn after all
    }
    match result {
        Ok(disposition) => {
            hub.store.mark_delivered(&d.id).await?;
            if !d.quiet {
                // What it waited for (or something else) arrived: its `wait` is over.
                crate::ops::end_waits(hub, &d.instance).await?;
            }
            if ev.source == Source::User {
                agent.since().talked();
            }
            if message {
                hub.store.touch_message(&d.instance).await?;
            }
            if streaming == Some(Streaming::Steer) && ev.source == Source::User {
                agent.steered.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(d.id.clone());
            }
            // Busy is driven only by pi's own agent_start/agent_settled events: setting it here
            // would race with a settle that arrives before this response is processed.
            tracing::debug!(delivery = %d.id, ?disposition, "delivered");
            agent.touch();
            Ok(starts)
        }
        Err(PiError::Rejected { error, .. }) if d.attempts + 1 >= MAX_ATTEMPTS => {
            tracing::error!(delivery = %d.id, %error, "pi keeps rejecting delivery; dropping it");
            hub.store.drop_delivery(&d.id, &format!("rejected by pi: {error}")).await?;
            Ok(false)
        }
        Err(e) => Err(e.into()),
    }
}

async fn set_phase(hub: &Hub, instance: &str, step: WakeStep) {
    hub.agents.phases.lock().await.insert(instance.to_string(), WakePhase::Waking { step });
    broadcast_state(hub, instance, AgentStatus::Waking { step });
}

/// Return the live agent for `instance`, starting its container if needed. Progress and the
/// reason for a failure are visible through [`Agents::phase`].
pub async fn ensure_awake(hub: &Arc<Hub>, instance: &Instance) -> Result<Arc<LiveAgent>> {
    if let Some(a) = hub.agents.get(&instance.name).await {
        return Ok(a);
    }
    match wake(hub, instance).await {
        Ok(a) => {
            hub.agents.phases.lock().await.remove(&instance.name);
            Ok(a)
        }
        Err(e) => {
            let msg = format!("could not start: {e}");
            hub.agents.phases.lock().await.insert(instance.name.clone(), WakePhase::Failed { error: msg.clone() });
            if let Err(err) = hub.store.set_instance_state(&instance.name, InstanceState::Dormant, None).await {
                tracing::error!(instance = %instance.name, error = %err, "could not reset instance state");
            }
            broadcast_state(hub, &instance.name, AgentStatus::Failed { error: msg });
            Err(e)
        }
    }
}

async fn wake(hub: &Arc<Hub>, instance: &Instance) -> Result<Arc<LiveAgent>> {
    let lock = hub.agents.waking.lock().await.entry(instance.name.clone()).or_default().clone();
    let result = {
        let _guard = lock.lock().await;
        wake_locked(hub, instance).await
    };
    let mut waking = hub.agents.waking.lock().await;
    // The map's and this one: nobody else waits to wake it, so the lock goes.
    if Arc::strong_count(&lock) == 2 {
        waking.remove(&instance.name);
    }
    result
}

async fn wake_locked(hub: &Arc<Hub>, instance: &Instance) -> Result<Arc<LiveAgent>> {
    if let Some(a) = hub.agents.get(&instance.name).await {
        return Ok(a);
    }
    if let Some((_, until)) = hub.agents.crashes.lock().await.get(&instance.name)
        && *until > Utc::now()
    {
        return Err(HubError::Backoff { instance: instance.name.clone(), until: *until });
    }
    let applied = hub.applied().await;
    let def = applied
        .defs
        .agents
        .get(&instance.definition)
        .ok_or_else(|| HubError::Undefined { kind: "agent", name: instance.definition.clone() })?;
    let limit = def.spec.limits.get("wake").copied().unwrap_or_else(|| botler_core::limits::default_limit("wake"));
    if let Err(e) = hub.rate_limit(&format!("agent:{}", instance.name), "wake", limit).await {
        let reason = format!("woken too often ({e})");
        if hub.store.trip_breaker(&format!("instance:{}", instance.name), "wake", &reason).await? {
            let text = format!("Agent `{}` was {reason} and is paused until you clear it.", instance.name);
            alarm(hub, &text).await?;
            crate::channels::tell_user(hub, &format!("⚠ {text}")).await?;
        }
        return Err(e);
    }

    hub.store.set_instance_state(&instance.name, InstanceState::Starting, None).await?;
    set_phase(hub, &instance.name, WakeStep::BuildingImage).await;
    let image = images::ensure_agent_image(hub, def.spec.env.image(), &applied.commit).await?;
    set_phase(hub, &instance.name, WakeStep::PreparingWorkspace).await;
    let branch = prepare_workspace(hub, instance, def).await?;
    prepare_home(hub, instance, def).await?;
    // pi resumes a session in the working directory recorded in its header, not its own.
    let session = hub.paths.sessions(&instance.name).join(&instance.session_file);
    if crate::sessions::retarget_cwd(&session, HOME).await? {
        tracing::info!(instance = %instance.name, cwd = HOME, "moved the session's working directory");
    }
    set_phase(hub, &instance.name, WakeStep::StartingContainer).await;
    let wake = uuid::Uuid::now_v7().simple().to_string();
    // The definition's environment plus what the chat holds, on every wake.
    let agent_env = crate::agent_env::compute(hub, instance, def, &applied, Some(image.clone())).await?;
    let checked = check_key(hub, &applied, &instance.name).await?;
    let changes = remember_env(hub, &instance.name, &agent_env).await?;
    let env = agent_env.env.clone();
    let spec = container_spec(hub, instance, def, &env, &applied, image, branch.as_deref(), &wake).await?;
    free_name(hub, &spec.name).await?;
    tracing::info!(instance = %instance.name, %wake, "waking agent");
    hub.agents.begin_wake(&instance.name, &wake).await;
    let attached = match hub.containers.run_attached(&spec).await {
        Ok(a) => a,
        Err(e) => {
            hub.agents.wakes.lock().await.remove(&instance.name);
            return Err(e.into());
        }
    };
    let (pi, events) = PiClient::connect(attached.stdin, attached.stdout, hub.config.pi_timeout);
    let agent = Arc::new(LiveAgent {
        instance: instance.name.clone(),
        wake,
        container: spec.name.clone(),
        pi,
        env: agent_env,
        checked: std::sync::Mutex::new(checked),
        changes: std::sync::Mutex::new(changes),
        busy: AtomicBool::new(false),
        compacting: AtomicBool::new(false),
        steered: std::sync::Mutex::default(),
        last_active: std::sync::Mutex::new(Utc::now()),
        stopping: AtomicBool::new(false),
        aborted: AtomicBool::new(false),
        answering: AtomicBool::new(false),
        turn: std::sync::Mutex::default(),
        error: std::sync::Mutex::default(),
        delivering: Mutex::default(),
        kill: Mutex::new(Some(attached.kill)),
        drain: env.mounts.values().any(|m| *m == MountMode::ReadWrite).then(|| hub.containers.clone()),
        mounts_reported: AtomicBool::new(false),
        since: std::sync::Mutex::default(),
    });
    hub.agents.live.lock().await.insert(instance.name.clone(), agent.clone());
    hub.store.set_instance_state(&instance.name, InstanceState::Running, Some(&spec.name)).await?;
    broadcast_state(hub, &instance.name, AgentStatus::Running);
    tokio::spawn(pump(hub.clone(), agent.clone(), events));
    tokio::spawn(watch_exit(hub.clone(), agent.clone(), attached.exited, attached.stderr));
    Ok(agent)
}

/// kv owner of each instance's last container environment (to tell it what changed).
const ENV_KV: &str = "hub:agent-env";
/// A burst of merges within this long restarts an idle agent once.
pub const RESTART_DEBOUNCE_SECS: i64 = 10;

/// Store `env` as `instance`'s current environment; returns what changed since the previous one.
async fn remember_env(hub: &Hub, instance: &str, env: &AgentEnv) -> Result<Vec<String>> {
    let json = |e: serde_json::Error| HubError::Io(std::io::Error::other(e));
    let previous: Option<AgentEnv> = match hub.store.kv_get(ENV_KV, instance).await? {
        // A shape from an older hub is no basis for a comparison.
        Some(v) => serde_json::from_str(&v).ok(),
        None => None,
    };
    hub.store.kv_set(ENV_KV, instance, &serde_json::to_string(env).map_err(json)?).await?;
    Ok(previous.map(|p| crate::agent_env::changes(&p, env)).unwrap_or_default())
}

/// What `agent`'s environment was computed for: the applied commit and its grants.
async fn check_key(hub: &Hub, applied: &crate::hub::Applied, instance: &str) -> Result<String> {
    let (_, grants) = crate::grants::environment(hub, instance).await?;
    let compact_at = hub.store.instance(instance).await?.compact_at;
    Ok(format!("{} {} {compact_at:?}", applied.commit, grants.join(",")))
}

/// Whether `agent`'s container no longer matches what it would get now (after a merge or a
/// grant). Cheap when nothing changed since the last check.
async fn drifted(hub: &Hub, agent: &LiveAgent) -> Result<bool> {
    let applied = hub.applied().await;
    let key = check_key(hub, &applied, &agent.instance).await?;
    let lock = || agent.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if *lock() == key {
        return Ok(false);
    }
    let instance = hub.store.instance(&agent.instance).await?;
    // A removed definition keeps running agents as they are until they sleep.
    let Some(def) = applied.defs.agents.get(&instance.definition) else { return Ok(false) };
    let now = crate::agent_env::compute(hub, &instance, def, &applied, None).await?;
    if now == agent.env {
        *lock() = key;
        return Ok(false);
    }
    Ok(true)
}

/// Rewrite a running chat's pi `settings.json` after the user changed its context size. pi read
/// it at start; the extension reads it again before each compaction, so the new size applies at
/// once (the restart between turns that follows makes pi itself use it).
pub async fn write_pi_settings(hub: &Hub, name: &str) -> Result<()> {
    if hub.agents.get(name).await.is_none() {
        return Ok(());
    }
    let instance = hub.store.instance(name).await?;
    let applied = hub.applied().await;
    let Some(def) = applied.defs.agents.get(&instance.definition) else { return Ok(()) };
    let Some(route) = applied.defs.model_for(&def.spec) else { return Ok(()) };
    let known = crate::model_catalog::known(hub, &route).await;
    let compact_at = crate::agent_env::compact_at(&instance, def, &applied);
    let body = to_json(&crate::model_catalog::pi_settings(known.as_ref(), compact_at))?;
    // Written in place: the container has this file bind-mounted.
    tokio::fs::write(hub.paths.agent_dir(name).join("settings.json"), body).await?;
    Ok(())
}

/// After a merge (or a grant): build the images running agents now need, then restart those whose
/// environment changed, each once its turn is over and no further merge came within
/// [`RESTART_DEBOUNCE_SECS`]. They resume the same session with the same home; always-on agents
/// are started again right away, others when their next message arrives.
pub async fn refresh_environments(hub: &Hub, now: DateTime<Utc>) -> Result<()> {
    let applied = hub.applied().await;
    let since = {
        let mut seen = hub.agents.applied_at.lock().await;
        match &*seen {
            Some((commit, at)) if *commit == applied.commit => *at,
            _ => {
                *seen = Some((applied.commit.clone(), now));
                now
            }
        }
    };
    for agent in hub.agents.all().await {
        if !drifted(hub, &agent).await? {
            continue;
        }
        let instance = hub.store.instance(&agent.instance).await?;
        if let Some(def) = applied.defs.agents.get(&instance.definition)
            && let Err(e) = images::ensure_agent_image(hub, def.spec.env.image(), &applied.commit).await
        {
            tracing::error!(instance = %agent.instance, error = %e, "could not build the new image; restart waits");
            continue;
        }
        if agent.busy() || now - since < Duration::seconds(RESTART_DEBOUNCE_SECS) {
            continue;
        }
        tracing::info!(instance = %agent.instance, "environment changed; restarting between turns");
        agent.stop().await;
    }
    Ok(())
}

/// The host directory mounted as an instance's home: its own, or the shared one its definition
/// names. Created on first use and never deleted (sleeping and archiving keep it).
pub fn home_dir(hub: &Hub, instance: &Instance, env: &Environment) -> std::path::PathBuf {
    match &env.home {
        Some(name) => hub.paths.shared_home(name),
        None => hub.paths.home(&instance.name),
    }
}

async fn prepare_home(hub: &Hub, instance: &Instance, def: &AgentDef) -> Result<()> {
    crate::storage::unpack_home(hub, &instance.name).await?;
    let home = home_dir(hub, instance, &def.spec.env);
    tokio::fs::create_dir_all(&home).await?;
    // Before homes, `workspace = "volume"` agents had a private directory at `/workspace`. The
    // home replaces it; its contents move into the home once so nothing is lost.
    let legacy = hub.paths.workspace(&instance.name);
    if def.spec.env.workspace() != Workspace::Monorepo && legacy.exists() {
        let mut to = home.join("workspace");
        if to.exists() {
            to = home.join(format!("workspace-{}", instance.name));
        }
        tracing::info!(instance = %instance.name, from = %legacy.display(), to = %to.display(), "moving the old private workspace into the home");
        tokio::fs::rename(&legacy, &to).await?;
    }
    Ok(())
}

/// Clone the monorepo into a new workspace (never touching an existing one: agents own it).
async fn prepare_workspace(hub: &Hub, instance: &Instance, def: &AgentDef) -> Result<Option<String>> {
    let dir = hub.paths.workspace(&instance.name);
    match def.spec.env.workspace() {
        Workspace::None | Workspace::Volume => Ok(None),
        Workspace::Monorepo => {
            let branch = branch_for(&instance.name);
            if !dir.join(".git").exists() {
                let tmp = dir.with_extension("cloning");
                if tmp.exists() {
                    tokio::fs::remove_dir_all(&tmp).await?;
                }
                git_fresh(&[
                    "clone",
                    "--quiet",
                    &crate::config::path_str(hub.repo.git_dir()),
                    &crate::config::path_str(&tmp),
                ])
                .await?;
                let origin = format!("{}/git/monorepo.git", hub.config.container_url);
                git_fresh(&["-C", &crate::config::path_str(&tmp), "remote", "set-url", "origin", &origin]).await?;
                git_fresh(&["-C", &crate::config::path_str(&tmp), "checkout", "--quiet", "-b", &branch]).await?;
                tokio::fs::rename(&tmp, &dir).await?;
            }
            Ok(Some(branch))
        }
    }
}

/// git on directories the hub just created itself (never on agent-owned checkouts).
async fn git_fresh(args: &[&str]) -> Result<()> {
    let out = tokio::process::Command::new("git")
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .await?;
    if !out.status.success() {
        return Err(HubError::Repo(botler_repo::Error::Git {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        }));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn container_spec(
    hub: &Hub,
    instance: &Instance,
    def: &AgentDef,
    env: &Environment,
    applied: &crate::hub::Applied,
    image: String,
    branch: Option<&str>,
    wake: &str,
) -> Result<ContainerSpec> {
    let route = applied
        .defs
        .model_for(&def.spec)
        .ok_or_else(|| HubError::Undefined { kind: "model for agent", name: def.name.clone() })?;

    // The forwarder relays 127.0.0.1:7420 to the hub's socket, then runs pi.
    let mut command = vec![
        "node".to_string(),
        FORWARDER.into(),
        "pi".into(),
        "--mode".into(),
        "rpc".into(),
        "--no-approve".into(),
        "--session".into(),
        format!("/botler/sessions/{}", instance.session_file),
        "--model".into(),
        format!("{}/{}", route.provider, route.id),
        "--append-system-prompt".into(),
        "/botler/agent-dir/botler.md".into(),
        "-e".into(),
        "/botler/extension/index.ts".into(),
    ];
    if let Some(t) = &route.thinking {
        command.extend(["--thinking".into(), t.clone()]);
    }
    // Agent-authored pi resources come from the applied main commit, never from the agent's own
    // branch, so an agent cannot load unreviewed code into itself.
    let pi_res = crate::images::pi_resources(hub, &applied.commit).await?;
    if let Some(pi_res) = &pi_res {
        for (flag, sub) in [("--skill", "skills"), ("--prompt-template", "prompts")] {
            if has_entries(&pi_res.join(sub)) {
                command.extend([flag.into(), format!("/botler/pi/{sub}")]);
            }
        }
        for ext in list_files(&pi_res.join("extensions"), "ts") {
            command.extend(["-e".into(), format!("/botler/pi/extensions/{ext}")]);
        }
    }

    let route_key: Vec<String> = route.api_key_secret.iter().cloned().collect();
    let what = Runnable::Agent { instance, wake };
    let mut spec = environment::container_spec(hub, env, what, image, command, &route_key).await?;
    let vars = &mut spec.env;
    vars.insert("PI_OFFLINE".into(), "1".into());
    vars.insert("BOTLER_INSTANCE".into(), instance.name.clone());
    // Commits in the workspace are the chat's: `git commit` needs an identity.
    let email = format!("{}@botler.invalid", instance.name);
    for (key, value) in [
        ("GIT_AUTHOR_NAME", &instance.name),
        ("GIT_COMMITTER_NAME", &instance.name),
        ("GIT_AUTHOR_EMAIL", &email),
        ("GIT_COMMITTER_EMAIL", &email),
    ] {
        vars.insert(key.into(), value.clone());
    }
    // Lets git in the workspace push to the hub without storing the token in .git/config.
    vars.insert("GIT_CONFIG_COUNT".into(), "2".into());
    vars.insert("GIT_CONFIG_KEY_0".into(), format!("http.{}/git/.extraHeader", hub.config.container_url));
    vars.insert("GIT_CONFIG_VALUE_0".into(), format!("Authorization: Bearer {}", vars["BOTLER_TOKEN"]));
    // Clones made before the hub moved behind the socket have the old TCP origin.
    vars.insert("GIT_CONFIG_KEY_1".into(), format!("url.{}/.insteadOf", hub.config.container_url));
    vars.insert("GIT_CONFIG_VALUE_1".into(), format!("http://host.containers.internal:{}/", hub.config.listen.port()));

    // Rendered pi config: a tmpfs agent dir with read-only files on top (pi needs to write locks).
    let dir = hub.paths.agent_dir(&instance.name);
    tokio::fs::create_dir_all(&dir).await?;
    let known = crate::model_catalog::known(hub, &route).await;
    let compact_at = crate::agent_env::compact_at(instance, def, applied);
    let provider = pi_config::Provider {
        api_key: route.api_key_secret.as_ref().map(|s| format!("${s}")),
        base_url: route.base_url.clone(),
        compat: (route.provider == botler_core::defs::OPENROUTER)
            .then_some(pi_config::Compat { open_router_routing: pi_config::OpenRouterRouting::CHEAPEST }),
        model_overrides: [(route.id.clone(), crate::model_catalog::pi_model(&route, known.as_ref()))].into(),
    };
    let models = pi_config::Models { providers: [(route.provider.clone(), provider)].into() };
    let mut servers = mcp_stdio(env);
    servers.insert(
        "botler".into(),
        pi_config::McpServer::Http {
            url: format!("{}/mcp", hub.config.container_url),
            headers: [("Authorization".into(), "Bearer ${BOTLER_TOKEN}".into())].into(),
            description:
                "The botler hub: messaging, timers, spawning agents, asking the user, proposing changes, incidents."
                    .into(),
            // The extension's turn-ending tools replace these. `attach_files` is a direct tool (not
            // called from a codemode script), so the files it shows are in the transcript at its call.
            tool_exposure: ops::turn_ending()
                .map(|n| (n.to_string(), pi_config::ToolExposure::Hidden))
                .chain([(<ops::AttachFiles as ops::Op>::NAME.to_string(), pi_config::ToolExposure::Direct)])
                .collect(),
        },
    );
    // Python tools this agent is granted (`tools` globs); the extension registers them.
    let tools = applied.defs.tools_for(&def.spec.env);
    // Hub ops that end the turn; the extension registers them with `terminate: true`.
    let principal = Principal::Agent { instance: instance.name.clone(), wake: wake.into() };
    let caller = ops::Caller { principal, capabilities: def.spec.capabilities.clone(), runnable: None };
    let files: Vec<(&str, String)> = vec![
        ("models.json", to_json(&models)?),
        ("settings.json", to_json(&crate::model_catalog::pi_settings(known.as_ref(), compact_at))?),
        ("tools.json", to_json(&tools)?),
        ("turn-tools.json", to_json(&ops::turn_ending_tools(&caller))?),
        ("mcp.json", to_json(&pi_config::Mcp { mcp_servers: servers })?),
        ("mcp-services.json", to_json(&mcp_services(applied, env))?),
        ("services.json", to_json(&service_addresses(hub, applied, env).await?)?),
        // Memory indexes are read once per wake, so the prompt stays stable within a session.
        ("botler.md", prompt::render(instance, def, branch) + &crate::memory::index_section(hub, def).await?),
        ("AGENTS.md", def.prompt.clone().unwrap_or_default()),
    ];
    let mounts = &mut spec.mounts;
    mounts.push(Mount::Tmpfs { dst: "/botler/agent-dir".into() });
    for (name, body) in &files {
        let host = dir.join(name);
        tokio::fs::write(&host, body).await?;
        mounts.push(Mount::Bind { src: host, dst: format!("/botler/agent-dir/{name}"), read_only: true });
    }
    mounts.extend(crate::memory::mounts(hub, def).await?);
    let sessions = hub.paths.sessions(&instance.name);
    tokio::fs::create_dir_all(&sessions).await?;
    mounts.push(Mount::Bind { src: sessions, dst: "/botler/sessions".into(), read_only: false });
    mounts.push(Mount::Bind {
        src: hub.paths.assets().join("extension"),
        dst: "/botler/extension".into(),
        read_only: true,
    });
    let inbox = hub.paths.inbox(&instance.name);
    tokio::fs::create_dir_all(&inbox).await?;
    mounts.push(Mount::Bind { src: inbox, dst: crate::uploads::INBOX.into(), read_only: true });
    mounts.push(Mount::Bind {
        src: hub.paths.assets().join("forward"),
        dst: "/botler/forward".into(),
        read_only: true,
    });
    if let Some(src) = pi_res {
        mounts.push(Mount::Bind { src, dst: "/botler/pi".into(), read_only: true });
    }
    Ok(spec)
}

/// Where a service this agent may reach is (`/botler/agent-dir/services.json`).
#[derive(serde::Serialize)]
struct ServiceAddress {
    name: String,
    /// Its name on the services network (`http://<host>:<port>`).
    host: String,
    /// Its current IP there, for clients that reject host names (Chrome DevTools checks the
    /// `Host` header). `null` while the service is not running; it may change when the service
    /// restarts, and is refreshed when this agent wakes.
    ip: Option<String>,
    port: u16,
    /// The service's run while this agent woke: a later run may serve other tools and has
    /// another IP, so the agent is restarted when idle ([`reconnect_services`]).
    run: Option<String>,
}

async fn service_addresses(hub: &Hub, applied: &crate::hub::Applied, env: &Environment) -> Result<Vec<ServiceAddress>> {
    let mut out = Vec::new();
    for svc in env.reached() {
        // Validation guarantees a service with a port.
        let Some(port) = applied.defs.jobs.get(&svc).and_then(|j| j.spec.env.port) else { continue };
        let info = hub.containers.inspect(&crate::services::container_name(hub, &svc)).await?;
        let running = info.filter(|c| c.running);
        let ip = running.as_ref().and_then(|c| c.ips.get(&hub.network()).cloned());
        let run = running.and_then(|c| c.labels.get(crate::jobs::RUN_LABEL).cloned());
        out.push(ServiceAddress { host: svc.clone(), name: svc, ip, port, run });
    }
    Ok(out)
}

/// MCP servers granted services serve, reached directly on the services network (they get no
/// botler token). The extension registers them (`mcp-services.json`) rather than pi's `mcp.json`:
/// pi gives up on a configured server it cannot reach as the session starts (the service
/// restarting just then), while a registered one the extension can register again.
fn mcp_services(applied: &crate::hub::Applied, env: &Environment) -> BTreeMap<String, pi_config::McpService> {
    let mut servers = BTreeMap::new();
    for svc in &env.mcp {
        // Validation guarantees a service with a port.
        let Some(port) = applied.defs.jobs.get(svc).and_then(|j| j.spec.env.port) else { continue };
        let url = format!("http://{svc}:{port}/mcp"); // the service's alias on the network
        servers.insert(svc.clone(), pi_config::McpService { url });
    }
    servers
}

/// `mcp.json` entries for the stdio servers pi starts inside the container.
fn mcp_stdio(env: &Environment) -> BTreeMap<String, pi_config::McpServer> {
    let mut servers = BTreeMap::new();
    for (name, s) in &env.mcp_stdio {
        let Some((command, args)) = s.command.split_first() else { continue };
        servers.insert(
            name.clone(),
            pi_config::McpServer::Stdio { command: command.clone(), args: args.to_vec(), env: s.env.clone() },
        );
    }
    servers
}

fn to_json(v: &impl Serialize) -> Result<String> {
    serde_json::to_string_pretty(v).map_err(HubError::from)
}

fn has_entries(dir: &Path) -> bool {
    std::fs::read_dir(dir).is_ok_and(|mut rd| rd.any(|e| e.is_ok_and(|e| e.file_name() != "README.md")))
}

fn list_files(dir: &Path, ext: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<String> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(&format!(".{ext}")))
        .collect();
    out.sort();
    out
}

/// Consume pi's events: live view, busy tracking, usage and budgets.
async fn pump(hub: Arc<Hub>, agent: Arc<LiveAgent>, mut events: mpsc::Receiver<PiEvent>) {
    while let Some(ev) = events.recv().await {
        hub.send_pi(&agent.instance, || crate::live::without_image_data(ev.raw.clone()));
        match &ev.kind {
            PiEventKind::AgentStart => {
                agent.busy.store(true, Ordering::SeqCst);
                if let Err(e) = hub.store.begin_turn(&agent.instance).await {
                    tracing::error!(instance = %agent.instance, error = %e, "could not record the turn's start");
                }
                agent.turn().reset();
                *agent.error() = None;
                // pi is up and working: the instance is healthy again.
                hub.agents.crashes.lock().await.remove(&agent.instance);
                if hub.agents.phases.lock().await.remove(&agent.instance).is_some() {
                    broadcast_state(&hub, &agent.instance, AgentStatus::Running);
                }
            }
            PiEventKind::AgentSettled => {
                agent.busy.store(false, Ordering::SeqCst);
                if hub.agents.shutting_down.load(Ordering::SeqCst) {
                    // Aborted by the shutdown: cut off, not over. It is resumed at the next boot.
                    continue;
                }
                // Read before the turn's end clears it: the reply goes where the turn was asked.
                let began = match hub.store.turn_started_at(&agent.instance).await {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::error!(instance = %agent.instance, error = %e, "could not read the turn's start");
                        None
                    }
                };
                if let Err(e) = hub.store.end_turn(&agent.instance, true).await {
                    tracing::error!(instance = %agent.instance, error = %e, "could not record the turn's end");
                }
                agent.steered.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                agent.touch();
                if let Err(e) = hub.store.touch_instance(&agent.instance).await {
                    tracing::error!(instance = %agent.instance, error = %e, "could not record activity");
                }
                if agent.answering.swap(false, Ordering::SeqCst)
                    && let Err(e) = hub.store.touch_message(&agent.instance).await
                {
                    tracing::error!(instance = %agent.instance, error = %e, "could not record the reply");
                }
                let aborted = agent.aborted.swap(false, Ordering::SeqCst);
                let failed = agent.error().take().filter(|_| !aborted);
                let ended = match crate::checkpoint::ended(&hub, &agent, failed.as_ref().map(|(e, _)| e.as_str())).await
                {
                    Ok(true) => Ok(()),
                    Ok(false) if aborted => Ok(()),
                    Ok(false) => match failed {
                        Some((err, called)) => crate::turns::failed(&hub, &agent, &err, called.as_deref()).await,
                        None => turn_succeeded(&hub, &agent, began).await,
                    },
                    Err(e) => Err(e),
                };
                if let Err(e) = ended {
                    tracing::error!(instance = %agent.instance, error = %e, "could not handle the end of the turn");
                }
                hub.dispatch_notify.notify_one();
            }
            PiEventKind::MessageEnd { role, usage, error, called } => {
                if role == "assistant" {
                    if let Some(err) = error {
                        tracing::warn!(instance = %agent.instance, %err, called = called.as_deref().unwrap_or("?"), "model call failed");
                    }
                    *agent.error() = error.clone().map(|e| (e, called.clone()));
                }
                if let Some(u) = usage
                    && let Err(e) = meter(&hub, &agent, u).await
                {
                    tracing::error!(instance = %agent.instance, error = %e, "usage metering failed");
                }
            }
            PiEventKind::ToolStart { tool } => {
                agent.turn().tool_started(tool);
                agent.since().tool();
            }
            // Only a turn that keeps getting cut off without getting anywhere is given up on.
            PiEventKind::ToolEnd { .. } => {
                if let Err(e) = hub.store.turn_progressed(&agent.instance).await {
                    tracing::error!(instance = %agent.instance, error = %e, "could not record the turn's progress");
                }
            }
            PiEventKind::Other { r#type } if r#type == "compaction_start" || r#type == "compaction_end" => {
                agent.compacting.store(r#type == "compaction_start", Ordering::SeqCst);
            }
            _ => {}
        }
    }
}

async fn turn_succeeded(hub: &Hub, agent: &LiveAgent, began: Option<DateTime<Utc>>) -> Result<()> {
    crate::turns::succeeded(hub, &agent.instance).await?;
    if let Some(binding) = crate::channels::replying_to(hub, &agent.instance, began).await? {
        crate::channels::turn_ended(hub, &binding, &last_reply(agent).await).await?;
    }
    notify_parent(hub, agent).await?;
    crate::handover::check(hub, agent).await
}

/// The delivery that started the agent's current turn. A delivery still being recorded may be
/// it: wait for it. pi's response to the prompt is read by the client's reader task, not the
/// pump, so this cannot deadlock, and the prompt is bounded by the pi timeout.
pub(crate) async fn turn_start(hub: &Hub, agent: &LiveAgent) -> Result<Option<Delivery>> {
    let _delivering = agent.delivering.lock().await;
    Ok(hub.store.last_delivered(&agent.instance).await?)
}

/// The text of the agent's last reply (empty when pi cannot say).
async fn last_reply(agent: &LiveAgent) -> String {
    match agent.pi.command(json!({ "type": "get_last_assistant_text" })).await {
        Ok(d) => d.get("text").and_then(|t| t.as_str()).unwrap_or("").to_owned(),
        Err(e) => {
            tracing::warn!(instance = %agent.instance, error = %e, "could not read last reply");
            String::new()
        }
    }
}

/// Tell the agent that spawned this one that it ended its turn, with its final answer, unless
/// the last thing it did was messaging the parent (which already has the news) or the turn
/// answered the hub's own archive or handover request (housekeeping, not news). Routed like a
/// message from the child: it counts for the pair breaker, and an acknowledgement ("Done,
/// thanks.") arrives as a note that does not wake the parent. Chained to the delivery that
/// started the turn so the hop limit still bounds runaway chains.
async fn notify_parent(hub: &Hub, agent: &LiveAgent) -> Result<()> {
    let instance = hub.store.instance(&agent.instance).await?;
    let Some(parent) = instance.parent.clone() else { return Ok(()) };
    if agent.turn().ended_by_messaging(&parent) {
        tracing::debug!(instance = %agent.instance, %parent, "turn ended by messaging the parent; no notice");
        return Ok(());
    }
    let last_reply: String = last_reply(agent).await.chars().take(4000).collect();
    let idle = BuiltinPayload::AgentIdle(AgentIdlePayload {
        instance: instance.name.clone(),
        title: instance.title.clone(),
        slug: instance.slug.clone(),
        last_reply,
    });
    let mut ev = builtin(idle, Source::Agent(instance.name.clone()))?.to(parent.clone());
    let mut by_user = false;
    if let Some(d) = turn_start(hub, agent).await? {
        let started = hub.store.event(&d.event_id).await?;
        if [kinds::ARCHIVE_REQUESTED, kinds::HANDOVER_REQUESTED].contains(&started.kind.as_str()) {
            tracing::debug!(instance = %agent.instance, kind = %started.kind, "housekeeping turn; no notice");
            return Ok(());
        }
        by_user = started.source == Source::User;
        ev = ev.in_reply_to(&started);
    }
    // The user talked with the chat directly: the parent reads how it went when it next wakes
    // (waking it for each of those turns costs a turn over its whole context).
    if by_user {
        return crate::router::note_event(hub, &parent, ev).await;
    }
    hub.emit(ev).await?;
    Ok(())
}

/// A chat's budget for today (its own or the default, plus what the user allowed on top today),
/// what it used today, and today's local date.
pub async fn budget_today(hub: &Hub, instance: &str) -> Result<(Budget, botler_store::UsageTotals, String)> {
    let now = Utc::now();
    let inst = hub.store.instance(instance).await?;
    let applied = hub.applied().await;
    let mut budget: Budget = applied
        .defs
        .agents
        .get(&inst.definition)
        .and_then(|d| d.spec.budget.clone())
        .unwrap_or_else(|| applied.defs.instance.defaults.budget.clone());
    let local = now.with_timezone(&applied.defs.timezone).date_naive();
    let day_start = local
        .and_hms_opt(0, 0, 0)
        .and_then(|t| t.and_local_timezone(applied.defs.timezone).earliest())
        .map_or(now - Duration::hours(24), |t| t.with_timezone(&Utc));
    let day = local.to_string();
    let (usd, tokens) = hub.store.budget_extra(instance, &day).await?;
    budget.usd_per_day = budget.usd_per_day.map(|b| b + usd);
    budget.tokens_per_day = budget.tokens_per_day.map(|b| b + u64::try_from(tokens).unwrap_or(0));
    Ok((budget, hub.store.usage_since(Some(instance), day_start).await?, day))
}

/// Record usage and stop the agent when it exceeds its budget (stop and report, never truncate).
async fn meter(hub: &Hub, agent: &LiveAgent, u: &botler_runtime::Usage) -> Result<()> {
    hub.store
        .record_call(&agent.instance, Utc::now(), &u.model, u.total_tokens, u.cache_read_tokens, u.cost_usd)
        .await?;
    let (budget, today, _) = budget_today(hub, &agent.instance).await?;
    let over = match (budget.usd_per_day, budget.tokens_per_day) {
        (Some(usd), _) if today.cost_usd > usd => {
            Some(format!("spent ${:.2} today (budget ${usd:.2})", today.cost_usd))
        }
        (_, Some(tok)) if today.tokens > i64::try_from(tok).unwrap_or(i64::MAX) => {
            Some(format!("used {} tokens today (budget {tok})", today.tokens))
        }
        _ => None,
    };
    if let Some(reason) = over
        && hub.store.trip_breaker(&format!("instance:{}", agent.instance), "budget", &reason).await?
    {
        tracing::warn!(instance = %agent.instance, %reason, "budget exceeded; stopping agent");
        if let Err(e) = agent.abort().await {
            tracing::warn!(instance = %agent.instance, error = %e, "abort after budget failed");
        }
        let text = format!(
            "Agent `{}` {reason} and was stopped. Allow it more for today, or raise its budget; it runs \
             again tomorrow otherwise.",
            agent.instance
        );
        alarm(hub, &text).await?;
        // Botler may be the one stopped, or busy: the user hears it from the hub as well.
        crate::channels::tell_user(hub, &format!("⚠ {text}")).await?;
    }
    Ok(())
}

/// Clear the budget breakers of chats within their budget again: the next day, or a budget raised
/// in `botler.toml`. A daily budget stops a chat for the rest of its day, not until someone notices.
pub async fn renew_budgets(hub: &Hub) -> Result<()> {
    for b in hub.store.breakers().await?.into_iter().filter(|b| b.kind == "budget") {
        let Some(instance) = b.subject.strip_prefix("instance:") else { continue };
        if hub.store.find_instance(instance).await?.is_none() {
            continue;
        }
        let (budget, today, _) = budget_today(hub, instance).await?;
        let under = budget.usd_per_day.is_none_or(|usd| today.cost_usd <= usd)
            && budget.tokens_per_day.is_none_or(|t| today.tokens <= i64::try_from(t).unwrap_or(i64::MAX));
        if under && hub.store.clear_breaker(&b.subject).await? {
            tracing::info!(%instance, "within its budget again; budget breaker cleared");
            hub.dispatch_notify.notify_one();
        }
    }
    Ok(())
}

async fn watch_exit(
    hub: Arc<Hub>,
    agent: Arc<LiveAgent>,
    exited: oneshot::Receiver<Option<i32>>,
    stderr: botler_runtime::StderrTail,
) {
    let code = match exited.await {
        Ok(c) => c,
        Err(_) => {
            tracing::warn!(instance = %agent.instance, "exit status lost");
            None
        }
    };
    // The hub going down takes its containers with it: no crash.
    let deliberate = agent.stopping.load(Ordering::SeqCst) || hub.agents.shutting_down.load(Ordering::SeqCst);
    // Idle or crashed, every instance only goes to sleep: it is woken by its next message with
    // its session and workspace intact. Ending a chat is an explicit act (archiving). Recorded
    // while it is still listed as live (and so not woken again), so that no longer being live
    // always means its sleep is recorded.
    let state = InstanceState::Dormant;
    if let Err(e) = hub.store.set_instance_state(&agent.instance, state, None).await {
        tracing::error!(instance = %agent.instance, error = %e, "could not record agent exit");
    }
    // No turn survives its container; only one the shutdown cut off is resumed at boot.
    if !hub.agents.shutting_down.load(Ordering::SeqCst)
        && let Err(e) = hub.store.end_turn(&agent.instance, false).await
    {
        tracing::error!(instance = %agent.instance, error = %e, "could not record the turn's end");
    }
    {
        let mut live = hub.agents.live.lock().await;
        if live.get(&agent.instance).is_some_and(|a| Arc::ptr_eq(a, &agent)) {
            live.remove(&agent.instance);
        }
    }
    {
        // Revoke this session's token.
        let mut wakes = hub.agents.wakes.lock().await;
        if wakes.get(&agent.instance).is_some_and(|w| *w == agent.wake) {
            wakes.remove(&agent.instance);
        }
    }
    // A scheduled retry or a failed turn stays visible while it sleeps.
    let status = hub.agents.phase(&agent.instance).await.map_or(AgentStatus::Dormant, AgentStatus::from);
    broadcast_state(&hub, &agent.instance, status);
    if !deliberate {
        let tail = stderr.text();
        tracing::warn!(instance = %agent.instance, ?code, stderr = %tail, "agent container exited unexpectedly");
        if let Err(e) = record_crash(&hub, &agent.instance, code, tail).await {
            tracing::error!(instance = %agent.instance, error = %e, "could not record agent crash");
        }
    }
    // Anything still queued wakes it again (subject to the wake limit).
    hub.dispatch_notify.notify_one();
}

/// Consecutive crashes before an incident is opened.
const CRASH_INCIDENT_AFTER: u32 = 3;
const MAX_BACKOFF_SECS: u64 = 300;

/// Back off exponentially after an unexpected exit; open an incident if it keeps happening.
async fn record_crash(hub: &Hub, instance: &str, code: Option<i32>, stderr: String) -> Result<()> {
    let count = {
        let mut crashes = hub.agents.crashes.lock().await;
        let entry = crashes.entry(instance.to_string()).or_insert((0, Utc::now()));
        entry.0 += 1;
        let secs = 2u64.saturating_pow(entry.0).min(MAX_BACKOFF_SECS);
        entry.1 = Utc::now() + Duration::seconds(i64::try_from(secs).unwrap_or(300));
        entry.0
    };
    if count == CRASH_INCIDENT_AFTER {
        crate::failures::report(
            hub,
            crate::failures::Failure {
                runnable: format!("agent:{instance}"),
                kind: "start",
                exit_code: code.map(i64::from),
                run_id: None,
                logs_tail: stderr,
                commit: Some(hub.applied().await.commit.clone()),
                event_id: None,
            },
        )
        .await?;
    }
    Ok(())
}

/// How long an idle agent stays up when all it waits for is the user (or a proposal). The answer
/// arrives as an event and wakes it with its session and home, so waiting asleep loses nothing.
const WAITING_GRACE_SECS: i64 = 120;

/// Whether everything `instance` still waits for is outside it: open questions, credential
/// requests or approvals it created, or unfinished proposals (and nothing queued for it).
async fn waiting_on_user(hub: &Hub, instance: &str) -> Result<bool> {
    let dialogs = hub.store.open_dialogs().await?.into_iter().any(|d| d.instance == instance);
    let proposals = hub.store.unfinished_proposals().await?.into_iter().any(|p| p.instance == instance);
    Ok(dialogs || proposals)
}

/// Put idle agents to sleep (they wake on their next message). Agents that only wait for the
/// user sleep after a short grace period instead of their full idle timeout. Before that, one
/// that talked with the user and wrote no memory gets its memory checkpoint ([`crate::checkpoint`]);
/// always-on agents get it too when idle, and stay up.
pub async fn reap_idle(hub: &Hub, now: DateTime<Utc>) -> Result<()> {
    let applied = hub.applied().await;
    // One agent's failure does not keep the others running.
    for agent in hub.agents.all().await {
        if let Err(e) = reap_one(hub, &applied, &agent, now).await {
            tracing::warn!(instance = %agent.instance, error = %e, "idle check failed");
        }
    }
    Ok(())
}

async fn reap_one(hub: &Hub, applied: &crate::hub::Applied, agent: &Arc<LiveAgent>, now: DateTime<Utc>) -> Result<()> {
    // A checkpoint ends by putting the agent to sleep; one that takes too long is cut short.
    let checkpoint = agent.since().sent_at();
    if let Some(at) = checkpoint {
        if crate::checkpoint::overdue(at, now) {
            tracing::warn!(instance = %agent.instance, "memory checkpoint timed out; stopping");
            agent.stop().await;
        }
        return Ok(());
    }
    if agent.busy() {
        return Ok(());
    }
    let instance = hub.store.instance(&agent.instance).await?;
    let def = applied.defs.agents.get(&instance.definition);
    let always_on = def.is_some_and(|d| d.spec.always_on);
    let idle = def.and_then(|d| d.spec.idle_timeout).unwrap_or(applied.defs.instance.defaults.idle_timeout);
    if !hub.store.pending_deliveries(&agent.instance).await?.is_empty() {
        return Ok(());
    }
    let idle_for = now - agent.last_active();
    if let Some(after) = applied.defs.instance.defaults.compact_when_idle
        && idle_for >= after.as_chrono()
        && def.is_some_and(|d| d.spec.hands_over())
        && instance.archive_requested_at.is_none()
    {
        compact_warm(agent, hub).await?;
    }
    // Stopping it would cut a compaction short.
    match agent.pi.is_compacting().await {
        Ok(false) => {}
        Ok(true) => return Ok(()),
        // Its pi is gone: it was just stopped (restarted for a service, say) and is on its way out.
        Err(PiError::Closed) => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    let waiting =
        !always_on && idle_for > Duration::seconds(WAITING_GRACE_SECS) && waiting_on_user(hub, &agent.instance).await?;
    if idle_for <= idle.as_chrono() && !waiting {
        return Ok(());
    }
    if let Some(def) = def
        && crate::checkpoint::due(hub, agent, def).await?
    {
        crate::checkpoint::send(hub, agent, now).await?;
    } else if always_on {
        return Ok(());
    } else if waiting {
        tracing::info!(instance = %agent.instance, "waiting on the user; sleeping until the answer arrives");
        agent.stop().await;
    } else {
        tracing::info!(instance = %agent.instance, "idle; stopping");
        agent.stop().await;
    }
    Ok(())
}

/// Free the container name for a new wake: a restarted agent's container may still be there.
/// `stop` only ends its process and Podman removes the container (`--rm`) a moment later; started
/// before that, the new one failed with "the container name is already in use", which counted as
/// a crash. An exited one is removed now, a running one (on its way out) is given 5 seconds.
async fn free_name(hub: &Hub, name: &str) -> Result<()> {
    for _ in 0..20 {
        match hub.containers.inspect(name).await? {
            None => return Ok(()),
            Some(c) if !c.running => break,
            Some(_) => tokio::time::sleep(std::time::Duration::from_millis(250)).await,
        }
    }
    tracing::info!(container = %name, "removing the previous container of this chat");
    hub.containers.remove(name).await?;
    Ok(())
}

/// Abort `chat`'s running turn, if one runs (the user's stop or interrupt); whether one did.
/// pi returns once the agent is idle, so what is delivered next starts a new turn. Its parent
/// does not hear of it as the end of an ordinary turn.
pub async fn abort_turn(hub: &Hub, chat: &str) -> Result<bool> {
    let Some(agent) = hub.agents.get(chat).await.filter(|a| a.busy()) else { return Ok(false) };
    if let Some(parent) = hub.store.instance(chat).await?.parent {
        agent.record_message(&parent);
    }
    agent.abort().await?;
    Ok(true)
}

/// Stop an agent shortly after its current tool call returns (archiving).
pub async fn stop_after_reply(hub: &Hub, instance: &str) {
    if let Some(agent) = hub.agents.get(instance).await {
        tokio::spawn(async move {
            // Let the tool result reach the model and the turn finish.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            agent.stop().await;
        });
    }
}

/// Stop every agent (kill switch / shutdown). They come back on their next delivery.
pub async fn stop_all(hub: &Hub) {
    for agent in hub.agents.all().await {
        if let Err(e) = agent.abort().await {
            tracing::debug!(instance = %agent.instance, error = %e, "abort before stop failed");
        }
        agent.stop().await;
    }
}

/// Stop every agent because the hub is shutting down. Turns it cuts off stay recorded as in
/// flight, so the next boot wakes them to continue ([`reconcile_on_boot`]).
pub async fn shutdown(hub: &Hub) {
    hub.agents.shutting_down.store(true, Ordering::SeqCst);
    stop_all(hub).await;
}

/// Boots in a row a turn is resumed after; the next one opens an incident instead (the turn may
/// be what takes the hub down).
pub const MAX_RESUMES: u32 = 2;

/// After a restart no pi connection survives: mark instances dormant, remove leftovers, and wake
/// the chats whose turn the restart cut off.
pub async fn reconcile_on_boot(hub: &Hub) -> Result<()> {
    let interrupted = hub.store.take_interrupted_turns().await?;
    let n = hub.store.reset_running_instances().await?;
    let leftovers = hub.containers.list(&hub.labels("agent")).await?;
    for c in leftovers {
        hub.containers.remove(&c.name).await?;
    }
    if n > 0 {
        tracing::info!(instances = n, "agents were running before restart; they wake on their next delivery");
    }
    for t in interrupted {
        if hub.store.instance(&t.instance).await?.state == InstanceState::Archived {
            continue;
        }
        if t.interruptions > MAX_RESUMES {
            tracing::error!(instance = %t.instance, interruptions = t.interruptions, "turn keeps being cut off; not resuming it");
            let failure = crate::failures::Failure {
                runnable: format!("agent:{}", t.instance),
                kind: "interrupted",
                exit_code: None,
                run_id: None,
                logs_tail: format!(
                    "The hub stopped during this chat's turn {} boots in a row (the turn may be what takes it down). \
                     It was not woken again; a message to it continues it.",
                    t.interruptions
                ),
                commit: Some(hub.applied().await.commit.clone()),
                event_id: None,
            };
            crate::failures::report(hub, failure).await?;
            continue;
        }
        resume_turn(hub, &t).await?;
    }
    Ok(())
}

/// Wake a chat whose turn the hub's restart cut off. Its note goes ahead of anything else queued
/// for it, so it starts the one turn and the rest follow.
async fn resume_turn(hub: &Hub, t: &botler_store::InterruptedTurn) -> Result<()> {
    let at = botler_core::clock::format_local(Utc::now(), hub.applied().await.defs.timezone);
    let mut text = format!(
        "The botler hub restarted at {at} while you were working; your turn was cut off. Your last tool call may \
         not have finished, or its result is missing. Check where you were (e.g. git status, files, running jobs) \
         and continue your task."
    );
    if let Some(reminder) = crate::handover::reminder(hub, &t.instance).await? {
        text.push_str(reminder);
    }
    let mut ev =
        builtin(BuiltinPayload::Message(MessagePayload { text, files: vec![], mode: None, via: None }), Source::Hub)?
            .to(t.instance.clone());
    if let Some(d) = hub.store.last_delivered(&t.instance).await? {
        ev = ev.in_reply_to(&hub.store.event(&d.event_id).await?);
    }
    hub.store.append_event(&ev).await?;
    hub.store.mark_routed(&ev.id.to_string()).await?;
    let d = hub.store.enqueue_delivery(&ev.id.to_string(), &t.instance, None, None).await?;
    hub.store.backdate_delivery(&d.id, t.started_at).await?;
    tracing::info!(instance = %t.instance, interruptions = t.interruptions, "resuming a turn the restart cut off");
    hub.dispatch_notify.notify_one();
    Ok(())
}

/// Record a phase that outlives the wake (a scheduled retry, a failed turn) and show it.
pub(crate) async fn show_phase(hub: &Hub, instance: &str, phase: WakePhase) {
    hub.agents.phases.lock().await.insert(instance.to_string(), phase.clone());
    broadcast_state(hub, instance, phase.into());
}

pub(crate) fn broadcast_state(hub: &Hub, instance: &str, status: AgentStatus) {
    if hub.live.send(Live::Instance { instance: instance.into(), status }).is_err() {
        tracing::trace!("no live viewers");
    }
}

/// An urgent note to the front door (`botler`) from the hub.
pub async fn alarm(hub: &Hub, text: &str) -> Result<()> {
    let ev = builtin(
        BuiltinPayload::Message(MessagePayload { text: text.into(), files: vec![], mode: None, via: None }),
        Source::Hub,
    )?
    .to(botler_core::FRONT_DOOR)
    .urgent(true);
    hub.emit(ev).await?;
    Ok(())
}

/// Keep `always_on` agents running (started at boot, restarted after a crash).
pub async fn keep_always_on(hub: &Arc<Hub>) -> Result<()> {
    if hub.paused().await? {
        return Ok(());
    }
    let applied = hub.applied().await;
    for def in applied.defs.persistent_agents().filter(|d| d.spec.always_on) {
        if hub.agents.get(&def.name).await.is_some() {
            continue;
        }
        let instance = match hub.store.find_instance(&def.name).await? {
            Some(i) => i,
            None => {
                hub.store
                    .create_instance(&botler_store::NewInstance {
                        name: def.name.clone(),
                        definition: def.name.clone(),
                        persistent: true,
                        session_file: format!("{}.jsonl", def.name),
                        branch: None,
                        parent: None,
                        depth: 0,
                        task: None,
                    })
                    .await?
            }
        };
        if hub.store.breaker(&format!("instance:{}", instance.name)).await?.is_some()
            || crate::holds::held(hub, &instance.name).await?.is_some()
        {
            continue;
        }
        if let Err(e) = ensure_awake(hub, &instance).await {
            tracing::warn!(instance = %instance.name, error = %e, "always-on agent could not start");
        }
    }
    Ok(())
}

/// A chat that woke while a service it uses was down has none of that service's tools: pi
/// connects its MCP servers once, at start, and `services.json` has no address for it. One that
/// woke before the service restarted (a deploy) has its old tools and IP: pi lists a server's
/// tools once, as it connects. Once the service is back (running, and heartbeating if it declares
/// `[health]`), restart such a chat when it is idle; always-on ones come right back, others with
/// their next message.
pub async fn reconnect_services(hub: &Hub) -> Result<()> {
    let applied = hub.applied().await;
    let ready: Vec<(String, String)> = hub
        .store
        .active_runs()
        .await?
        .into_iter()
        .filter(|r| r.kind == botler_store::RunKind::Service && r.status == botler_store::RunStatus::Running)
        .filter(|r| {
            applied.defs.jobs.get(&r.runnable).is_some_and(|j| j.spec.health.is_none()) || r.heartbeat_at.is_some()
        })
        .map(|r| (r.runnable, r.id))
        .collect();
    for agent in hub.agents.all().await {
        if agent.busy() || agent.stopping() {
            continue;
        }
        let file = hub.paths.agent_dir(&agent.instance).join("services.json");
        let text = match tokio::fs::read_to_string(&file).await {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        let listed: Vec<serde_json::Value> = serde_json::from_str(&text)?;
        let back = listed.iter().find_map(|s| {
            let (name, run) = ready.iter().find(|(n, _)| s["name"].as_str() == Some(n))?;
            (s["ip"].is_null() || s["run"].as_str() != Some(run)).then_some(name)
        });
        if let Some(service) = back {
            tracing::info!(instance = %agent.instance, service, "a service it uses is back or restarted; restarting it to connect");
            agent.stop().await;
        }
    }
    Ok(())
}

/// Run forever: deliver when woken, keep always-on agents up, reap idle agents periodically.
pub async fn run(hub: Arc<Hub>) {
    loop {
        if let Err(e) = reconnect_services(&hub).await {
            tracing::error!(error = %e, "service reconnect check failed");
        }
        if let Err(e) = renew_budgets(&hub).await {
            tracing::error!(error = %e, "budget renewal failed");
        }
        if let Err(e) = keep_always_on(&hub).await {
            tracing::error!(error = %e, "always-on check failed");
        }
        if let Err(e) = refresh_environments(&hub, Utc::now()).await {
            tracing::error!(error = %e, "environment refresh failed");
        }
        // Not awaited: a pass waits for its slowest wake, the next messages must not.
        let h = hub.clone();
        tokio::spawn(async move {
            if let Err(e) = dispatch_pending(&h).await {
                tracing::error!(error = %e, "dispatch failed");
            }
        });
        if let Err(e) = reap_idle(&hub, Utc::now()).await {
            tracing::error!(error = %e, "idle reaping failed");
        }
        tokio::select! {
            _ = hub.dispatch_notify.notified() => {}
            _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
        }
    }
}
