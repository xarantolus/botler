//! Chats (agent instances): naming, spawning, listing, reading and archiving them.

use std::sync::Arc;

use botler_core::defs::{AgentKind, Capability};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

use super::{Caller, Op, OpError, SendMessage, Who};
use crate::hub::{Hub, HubError};
use crate::router;

/// How much of each chat's task `list_chats` shows.
const TASK_CHARS: usize = 300;

#[derive(Debug, Deserialize, JsonSchema, TS)]
pub struct SetChatTitle {
    pub title: String,
    /// Lowercase words joined by dashes, 3 to 60 characters.
    pub slug: String,
}

#[derive(Debug, Serialize, TS)]
pub struct ChatTitled {
    pub instance: String,
    pub title: String,
    pub slug: String,
}

impl Op for SetChatTitle {
    const NAME: &'static str = "set_chat_title";
    const DESCRIPTION: &'static str = "Name your chat so the user can find it: a short title and a unique slug like `groundstation-antenna-fix` (lowercase words joined by dashes, project or topic first). The slug is the chat's name in its link and for messages. Do this after the first message of a new chat (unless your spawner named it), again if the topic changes, and when the user asks you to rename yourself. A title the user gave stays; the slug still changes.";
    const WHO: Who = Who::UserAndAgents;
    type Output = ChatTitled;

    async fn call(self, hub: &Arc<Hub>, caller: &Caller) -> Result<ChatTitled, OpError> {
        let instance = caller.agent("only agents name chats")?;
        check_slug(&self.slug)?;
        let current = hub.store.instance(instance).await?;
        // The user's title stays; the slug (the chat's name in links and messages) still changes.
        let title = match current.title.filter(|_| current.titled_by_user) {
            Some(t) => t,
            None => check_title(&self.title)?,
        };
        name_chat(hub, instance, &title, &self.slug).await?;
        Ok(ChatTitled { instance: instance.into(), title, slug: self.slug })
    }
}

/// A slug: 3 to 60 lowercase letters and digits in dash-separated words.
fn check_slug(slug: &str) -> Result<(), OpError> {
    let ok = (3..=60).contains(&slug.len())
        && botler_core::defs::valid_name(slug)
        && !slug.ends_with('-')
        && !slug.contains("--");
    if !ok {
        return Err(OpError::BadRequest("slug must be 3-60 lowercase letters/digits in dash-separated words".into()));
    }
    Ok(())
}

fn check_title(title: &str) -> Result<String, OpError> {
    let title = title.trim();
    if title.is_empty() || title.len() > 120 {
        return Err(OpError::BadRequest("title must be 1-120 characters".into()));
    }
    Ok(title.into())
}

async fn name_chat(hub: &Hub, instance: &str, title: &str, slug: &str) -> Result<(), OpError> {
    hub.store.set_instance_title(instance, title, slug).await.map_err(|e| match e {
        botler_store::Error::SlugTaken(s) => OpError::BadRequest(format!("{s} is taken; pick another slug")),
        other => other.into(),
    })
}

#[derive(Debug, Deserialize, JsonSchema, TS)]
#[ts(optional_fields)]
pub struct SpawnAgent {
    /// Agent definition under `agents/`, e.g. `dev`.
    pub definition: String,
    pub task: String,
    /// The new chat's name in links and messages, like `mattermost-websocket-bridge` (see
    /// `set_chat_title`); without one it is `<definition>-<random>` until the chat names itself.
    #[serde(default)]
    pub slug: Option<String>,
    /// Its title (default: from the slug).
    #[serde(default)]
    pub title: Option<String>,
    /// What the new chat gets beyond its definition.
    #[serde(default)]
    pub env: Option<SpawnEnv>,
}

#[derive(Debug, Default, Deserialize, JsonSchema, TS)]
#[ts(optional_fields)]
pub struct SpawnEnv {
    /// Secret groups (memory notes say which fits the work, e.g. `github-ssh`).
    #[serde(default)]
    #[ts(optional, as = "Option<Vec<String>>")]
    pub secrets: Vec<String>,
    /// Network shares, mounted read-only.
    #[serde(default)]
    #[ts(optional, as = "Option<Vec<String>>")]
    pub mounts: Vec<String>,
}

#[derive(Debug, Serialize, TS)]
pub struct AgentSpawned {
    pub instance: String,
    /// Its name in links and messages, if given.
    pub slug: Option<String>,
    /// Resources it holds from the start (`secret:<group>`, `mount:<name>`).
    pub granted: Vec<String>,
    /// Access requests the user decides; the new chat is woken with each answer.
    pub requested: Vec<String>,
}

impl Op for SpawnAgent {
    const NAME: &'static str = "spawn_agent";
    const DESCRIPTION: &'static str = "Start a new instance of an agent definition with a task. It reports back to you by message; if it has not by `reply_within` (botler.toml, default 20m), you get a `reply.overdue` event. Name it with `slug` (e.g. `mattermost-websocket-bridge`) so the user can tell chats apart. `env = {secrets: [...], mounts: [...]}` gives it secret groups and shares beyond its definition: what you hold yourself or policy allows is granted at once, the rest is asked of the user. Give the child the access its task needs; never tell it to work around missing access.";
    const WHO: Who = Who::UserAndAgents;
    type Output = AgentSpawned;

    async fn call(self, hub: &Arc<Hub>, caller: &Caller) -> Result<AgentSpawned, OpError> {
        use botler_core::defs::{GrantMode, Resource, ResourceKind};
        let env = self.env.unwrap_or_default();
        let wanted: Vec<Resource> = env
            .secrets
            .iter()
            .map(|s| Resource::new(ResourceKind::Secret, s.clone()))
            .chain(env.mounts.iter().map(|m| Resource::new(ResourceKind::Mount, m.clone())))
            .collect();
        let applied = hub.applied().await;
        let def = applied
            .defs
            .agents
            .get(&self.definition)
            .ok_or_else(|| HubError::Undefined { kind: "agent", name: self.definition.clone() })?;
        let wanted: Vec<Resource> =
            wanted.into_iter().filter(|r| !botler_core::defs::env_gives(&def.spec.env, r, None)).collect();
        for r in &wanted {
            crate::grants::check(&applied.defs, def, r, None)?;
        }
        if let Some(slug) = &self.slug {
            check_slug(slug)?;
            if hub.store.resolve_instance(slug).await?.is_some() {
                return Err(OpError::BadRequest(format!("{slug} is taken; pick another slug")));
            }
        }
        let title = match (&self.title, &self.slug) {
            (Some(t), _) => Some(check_title(t)?),
            (None, Some(s)) => Some(capitalized(&s.replace('-', " "))),
            (None, None) => None,
        };
        let parent = caller.instance();
        let instance = router::new_instance(hub, &self.definition, parent, Some(&self.task)).await?;
        if let (Some(slug), Some(title)) = (&self.slug, &title) {
            name_chat(hub, &instance, title, slug).await?;
        }
        let (mut granted, mut requested) = (Vec::new(), Vec::new());
        for r in &wanted {
            // The user decides directly; a parent passes on what it holds; policy may allow it.
            let by = match parent {
                None => Some("user".to_string()),
                Some(p) if crate::grants::holds(hub, p, r, None).await? => Some(format!("spawn:{p}")),
                Some(_) if applied.defs.grant_policy.mode(r) == GrantMode::Auto => Some("policy".into()),
                Some(_) => None,
            };
            match by {
                Some(by) => {
                    crate::grants::give(hub, &instance, r, None, &by, false).await?;
                    granted.push(r.to_string());
                }
                None => {
                    let reason = format!("{} spawned this chat for: {}", parent.unwrap_or("someone"), self.task);
                    if let crate::grants::Requested::Asked(d) =
                        crate::grants::request(hub, &instance, r, &reason, None).await?
                    {
                        requested.push(d.id);
                    }
                }
            }
        }
        router::send_task(hub, &instance, parent, Some(&self.task), None, None).await?;
        if let Some(me) = parent {
            crate::turns::expect_reply(hub, me, &instance, None, None).await?;
        }
        Ok(AgentSpawned { instance, slug: self.slug, granted, requested })
    }
}

fn capitalized(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

#[derive(Debug, Deserialize, JsonSchema, TS)]
pub struct ListChats {}

#[derive(Debug, Serialize, TS)]
pub struct Chats {
    pub chats: Vec<ChatSummary>,
    pub agent_definitions: Vec<AgentDefinitionSummary>,
}

#[derive(Debug, Serialize, TS)]
pub struct ChatSummary {
    pub chat: String,
    pub title: Option<String>,
    pub slug: Option<String>,
    pub definition: String,
    pub state: ChatState,
    /// The start of the task it was started with (`read_session` has all of it).
    pub task: Option<String>,
    pub last_active: DateTime<Utc>,
}

#[derive(Debug, Serialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ChatState {
    /// Working on a turn.
    Working,
    /// Awake, waiting for input.
    Idle,
    Asleep,
}

#[derive(Debug, Serialize, TS)]
pub struct AgentDefinitionSummary {
    pub definition: String,
    pub description: String,
    pub kind: AgentKind,
}

impl Op for ListChats {
    const NAME: &'static str = "list_chats";
    const DESCRIPTION: &'static str = "Every chat (agent instance), running or asleep, with its title, slug and what it was doing, plus the agent definitions you can spawn. Messaging a sleeping chat wakes it with its conversation and workspace intact.";
    const WHO: Who = Who::UserAndAgents;
    type Output = Chats;

    async fn call(self, hub: &Arc<Hub>, _: &Caller) -> Result<Chats, OpError> {
        let applied = hub.applied().await;
        let agent_definitions = applied
            .defs
            .agents
            .values()
            .map(|d| AgentDefinitionSummary {
                definition: d.name.clone(),
                description: d.spec.description.clone(),
                kind: d.spec.kind,
            })
            .collect();
        let mut chats = Vec::new();
        for i in hub.store.live_instances().await? {
            let busy = hub.agents.get(&i.name).await.is_some_and(|a| a.busy());
            let state = match i.state {
                _ if busy => ChatState::Working,
                botler_store::InstanceState::Running => ChatState::Idle,
                _ => ChatState::Asleep,
            };
            chats.push(ChatSummary {
                chat: i.name,
                title: i.title,
                slug: i.slug,
                definition: i.definition,
                state,
                task: i.task.map(|t| botler_core::text::ellipsize(&t, TASK_CHARS)),
                last_active: i.last_active,
            });
        }
        Ok(Chats { chats, agent_definitions })
    }
}

#[derive(Debug, Deserialize, JsonSchema, TS)]
#[ts(optional_fields)]
pub struct ReadSession {
    pub instance: String,
    /// How many of the most recent messages (default 20, max 200).
    #[serde(default)]
    pub last: Option<u32>,
    /// An entry id (from `search`): read the messages around it instead of the latest.
    #[serde(default)]
    pub around: Option<String>,
    /// With `around`: how many messages before and after it (default 5, max 50).
    #[serde(default)]
    pub n: Option<u32>,
}

#[derive(Debug, Serialize, TS)]
pub struct SessionMessages {
    pub instance: String,
    pub messages: Vec<SessionMessage>,
}

#[derive(Debug, Serialize, TS)]
pub struct SessionMessage {
    /// The entry id, for `around`.
    pub id: String,
    /// `user`, `assistant`, `toolResult`, `note` or `compaction`.
    pub role: &'static str,
    /// At most 4000 characters.
    pub text: String,
    pub at: Option<String>,
}

impl Op for ReadSession {
    const NAME: &'static str = "read_session";
    const DESCRIPTION: &'static str = "Read the recent messages of a session: your own, or another instance's (what it has been doing) if you may. `around` (an entry id from `search`) reads the messages around that entry instead.";
    const WHO: Who = Who::UserAndAgents;
    type Output = SessionMessages;

    async fn call(self, hub: &Arc<Hub>, caller: &Caller) -> Result<SessionMessages, OpError> {
        let inst = hub
            .store
            .resolve_instance(&self.instance)
            .await?
            .ok_or_else(|| OpError::BadRequest(format!("no chat named {}", self.instance)))?;
        if caller.instance() != Some(inst.name.as_str()) {
            caller.require(Capability::ReadSessions)?;
        }
        // The current session, or for `around` the (possibly older) session holding that entry.
        let mut files = crate::sessions::files(hub, &inst.name).await?;
        files.reverse();
        let mut text = String::new();
        for (i, f) in files.iter().enumerate() {
            let path = hub.paths.sessions(&inst.name).join(f);
            let t = match tokio::fs::read_to_string(&path).await {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(HubError::Io(e).into()),
            };
            let found = self.around.as_deref().is_none_or(|id| t.contains(&format!("\"id\":\"{id}\"")));
            if i == 0 || found {
                text = t;
            }
            if found {
                break;
            }
        }
        if text.is_empty() {
            return Ok(SessionMessages { instance: inst.name, messages: vec![] });
        }
        // Every entry in file order: compaction keeps the history, so this includes what was compacted.
        let mut messages: Vec<SessionMessage> = text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|e| crate::sessions::parse_entry(&e))
            .filter_map(|item| {
                use crate::sessions::Item;
                let (id, at, role, text) = match item {
                    Item::User { id, at, text, .. } => (id, at, "user", text),
                    Item::Assistant { id, at, text, .. } => (id, at, "assistant", text),
                    Item::ToolResult { id, at, text, .. } => (id, at, "toolResult", text),
                    Item::Note { id, at, text, .. } => (id, at, "note", text),
                    Item::Compaction { id, at, summary } => (id, at, "compaction", summary),
                    Item::SessionStarted { id, at, summary, .. } => (id, at, "handover", summary),
                };
                (!text.is_empty()).then(|| SessionMessage { id, role, text: text.chars().take(4000).collect(), at })
            })
            .collect();
        let range = match &self.around {
            Some(entry) => {
                // A tool call's ref (`<entry>#<call>`) reads around its entry.
                let entry = entry.split('#').next().unwrap_or(entry);
                let i = messages.iter().position(|m| m.id == entry).ok_or_else(|| {
                    OpError::BadRequest(format!("no message {entry} in {}'s current session", inst.name))
                })?;
                let n = self.n.unwrap_or(5).min(50) as usize;
                i.saturating_sub(n)..(i + n + 1).min(messages.len())
            }
            None => messages.len().saturating_sub(self.last.unwrap_or(20).min(200) as usize)..messages.len(),
        };
        Ok(SessionMessages { instance: inst.name, messages: messages.drain(range).collect() })
    }
}

#[derive(Debug, Deserialize, JsonSchema, TS)]
#[ts(optional_fields)]
pub struct HandoverReady {
    /// Everything you did in this chat, for someone who has not read it.
    pub summary: String,
    /// Work you did not finish.
    #[serde(default)]
    #[ts(optional, as = "Option<Vec<String>>")]
    pub outstanding: Vec<String>,
    /// Where your state lives: branches, files, memory notes, external systems.
    #[serde(default)]
    #[ts(optional, as = "Option<Vec<String>>")]
    pub state: Vec<String>,
    /// Who should continue the outstanding work, if anyone.
    #[serde(default)]
    pub handoff: Option<Handoff>,
}

#[derive(Debug, Deserialize, JsonSchema, TS)]
#[ts(rename = "ArchiveHandoff", optional_fields)]
pub struct Handoff {
    /// An existing chat (name or slug) to send the work to...
    #[serde(default)]
    pub to: Option<String>,
    /// ...or an agent definition to spawn for it.
    #[serde(default)]
    pub spawn: Option<String>,
    /// What they should do; include everything they need.
    pub message: String,
}

#[derive(Debug, Serialize, TS)]
pub struct HandedOver {
    pub chat: String,
    /// The chat that continues the outstanding work.
    pub handed_to: Option<String>,
    pub archived: bool,
    /// For a handover to yourself: the fresh session file you continue in.
    pub session: Option<String>,
    pub note: String,
}

impl Op for HandoverReady {
    const NAME: &'static str = "handover_ready";
    const DESCRIPTION: &'static str = "Hand over: after an archive.requested or handover.requested event, or (not in a persistent chat) by yourself once your task is done and the user has what they need, which archives this chat. Give what you did, what is outstanding, where your state lives, and optionally who should continue. For a handover to yourself you continue on a fresh session that starts from this report.";
    const WHO: Who = Who::UserAndAgents;
    const ENDS_TURN: bool = true;
    type Output = HandedOver;

    async fn call(mut self, hub: &Arc<Hub>, caller: &Caller) -> Result<HandedOver, OpError> {
        let name = caller.agent("only agents hand over")?;
        let inst = hub.store.instance(name).await?;
        let to = crate::handover::pending(hub, name).await?;
        // A chat done with its task may archive itself; a persistent one only when asked.
        if inst.archive_requested_at.is_none() && to.is_none() && inst.persistent {
            return Err(OpError::BadRequest("nobody asked for a handover; keep working".into()));
        }
        if self.summary.trim().len() < 20 {
            return Err(OpError::BadRequest("the summary must describe what you did".into()));
        }
        let report = |s: &Self| botler_store::HandoverReport {
            summary: s.summary.clone(),
            outstanding: s.outstanding.clone(),
            state: s.state.clone(),
            handoff: None,
        };
        if to.as_deref() == Some(crate::handover::SELF) {
            let session = crate::handover::rollover(hub, name, &report(&self)).await?;
            crate::handover::done(hub, name).await?;
            return Ok(HandedOver {
                chat: name.into(),
                handed_to: None,
                archived: false,
                session: Some(session),
                note: "Stop now: you continue on a fresh session that starts from this report.".into(),
            });
        }
        // A handover the user aimed at someone: they get the report unless the agent named one.
        if let (Some(to), None) = (&to, &self.handoff) {
            let mut text = format!("Taking over from `{name}`.\n\n{}", self.summary);
            for o in &self.outstanding {
                text.push_str(&format!("\n- outstanding: {o}"));
            }
            for s in &self.state {
                text.push_str(&format!("\n- state: {s}"));
            }
            // A chat, or a persistent agent (one chat of its own); anything else is spawned.
            let existing = hub.store.resolve_instance(to).await?.is_some()
                || hub.applied().await.defs.agents.get(to).is_some_and(|d| d.spec.kind == AgentKind::Persistent);
            self.handoff = Some(Handoff {
                to: existing.then(|| to.clone()),
                spawn: (!existing).then(|| to.clone()),
                message: text,
            });
        }
        let mut handed_to = None;
        if let Some(h) = &self.handoff {
            handed_to = Some(match (&h.to, &h.spawn) {
                (Some(to), None) => {
                    let message = SendMessage {
                        to: to.clone(),
                        text: h.message.clone(),
                        urgent: false,
                        reply_to: None,
                        expect_reply_within: None,
                        files: vec![],
                    };
                    message.call(hub, caller).await?;
                    to.clone()
                }
                (None, Some(def)) => router::spawn(hub, def, Some(name), Some(&h.message), None, None).await?,
                _ => return Err(OpError::BadRequest("handoff needs exactly one of `to` or `spawn`".into())),
            });
        }
        let report = botler_store::ArchiveRecord {
            confirmed_by_agent: true,
            forced: false,
            reason: None,
            report: Some(botler_store::HandoverReport {
                summary: self.summary,
                outstanding: self.outstanding,
                state: self.state,
                handoff: self.handoff.map(|h| botler_store::Handoff { to: h.to, spawn: h.spawn, message: h.message }),
            }),
            handed_to: handed_to.clone(),
            at: Utc::now(),
            freed_bytes: None,
        };
        hub.store.archive_instance(name, &report).await?;
        crate::handover::done(hub, name).await?;
        crate::agents::stop_after_reply(hub, name).await;
        tracing::info!(instance = name, handed_to = ?handed_to, "chat archived");
        Ok(HandedOver {
            chat: name.into(),
            handed_to,
            archived: true,
            session: None,
            note: "Archived. Stop now; you will be restored if messaged.".into(),
        })
    }
}
