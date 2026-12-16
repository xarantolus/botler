//! Change previews: the capability diff between two commits, a human-readable deployment summary,
//! and the transaction decision table.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::defs::{
    CapabilityPolicy, Definitions, EnvEscalation, Environment, GrantMode, Lifetime, ResolvedTrigger, SecretClass,
    Target, TriggerKind,
};
use crate::limits::default_limit;

/// Why a change needs the user's approval (never auto-merged).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Escalation {
    ProtectedPath {
        path: String,
    },
    SecretGranted {
        secret: String,
        group: String,
        to: String,
    },
    SecretDeclared {
        secret: String,
        group: String,
        class: SecretClass,
    },
    SecretClassChanged {
        secret: String,
    },
    NetworkOpened {
        agent: String,
    },
    CapabilityAdded {
        agent: String,
        capability: String,
    },
    McpAccessAdded {
        agent: String,
        service: String,
    },
    LimitRaised {
        owner: String,
        operation: String,
    },
    ToolEffect {
        tool: String,
        effect: String,
    },
    ApprovalRemoved {
        tool: String,
    },
    WebhookAdded {
        name: String,
    },
    ServiceAdded {
        job: String,
    },
    /// A job may call a model it could not before (it spends money).
    ModelsGranted {
        job: String,
        model: String,
    },
    /// A job's runs may clone the monorepo and push branches for the chat that started them.
    MonorepoGranted {
        job: String,
    },
    /// A job may read events of these types from the journal.
    EventsReadable {
        job: String,
        events: String,
    },
    /// A service gets (or changes) a UI the user opens inside botler.
    AppAdded {
        job: String,
    },
    /// A job or service may now reach another service.
    ServiceReached {
        job: String,
        service: String,
    },
    /// A service port is newly published on the host (or its mapping changed).
    PortPublished {
        job: String,
        /// e.g. `your network at 0.0.0.0:8080`.
        reach: String,
    },
    /// An agent gets a new (or changed) stdio MCP server: code that runs in its container.
    McpStdioAdded {
        agent: String,
        server: String,
        command: String,
    },
    /// A network share is defined, or its definition (secrets, path, mode) changes.
    MountDefined {
        mount: String,
    },
    /// An agent or job definition mounts a share (or now read-write).
    MountGranted {
        mount: String,
        to: String,
        mode: crate::defs::MountMode,
    },
    /// `policies/grants.toml` lets chats get a resource without asking the user.
    GrantAuto {
        resource: String,
    },
    /// An action (which may use hub-class secrets) is new, or its code or anything its image is
    /// built from changed. Each run's arguments are approved separately; this approves the code.
    ActionChanged {
        action: String,
        /// The changed path its image is built from (`None`: it is new).
        #[serde(default)]
        via: Option<String>,
    },
    /// A channel (a service that speaks as the user) is new, or its code or anything its image is
    /// built from changed.
    ChannelChanged {
        job: String,
        /// The changed path its image is built from (`None`: it is new).
        #[serde(default)]
        via: Option<String>,
    },
    /// The protection policy itself could not be evaluated; treated as touching everything.
    InvalidPolicy {
        detail: String,
    },
}

impl Escalation {
    pub fn explain(&self) -> String {
        match self {
            Self::ProtectedPath { path } => format!("edits protected path `{path}`"),
            Self::SecretGranted { secret, group, to } => format!("gives {to} secret `{secret}` (group `{group}`)"),
            Self::SecretDeclared { secret, group, class } => {
                format!("declares new {} secret `{secret}` in group `{group}`", format!("{class:?}").to_lowercase())
            }
            Self::SecretClassChanged { secret } => format!("changes the class, group or delivery of secret `{secret}`"),
            Self::NetworkOpened { agent } => format!("gives agent `{agent}` network access"),
            Self::CapabilityAdded { agent, capability } => {
                format!("gives agent `{agent}` the `{capability}` capability")
            }
            Self::McpAccessAdded { agent, service } => format!("lets agent `{agent}` reach service `{service}`"),
            Self::LimitRaised { owner, operation } => format!("raises the `{operation}` rate limit for {owner}"),
            Self::ToolEffect { tool, effect } => format!("tool `{tool}` gains effect `{effect}`"),
            Self::ApprovalRemoved { tool } => format!("action `{tool}` no longer requires approval"),
            Self::WebhookAdded { name } => format!("opens webhook `/hooks/{name}` to inbound calls"),
            Self::ServiceAdded { job } => format!("adds always-on service `{job}`"),
            Self::ModelsGranted { job, model } => format!("lets job `{job}` call model `{model}` (spends money)"),
            Self::AppAdded { job } => format!("shows service `{job}`'s web UI as an app in botler"),
            Self::MonorepoGranted { job } => {
                format!("lets job `{job}` read the monorepo and push branches for the chat that started it")
            }
            Self::EventsReadable { job, events } => format!("lets job `{job}` read `{events}` events"),
            Self::ServiceReached { job, service } => format!("lets job `{job}` reach service `{service}`"),
            Self::PortPublished { job, reach } => format!("makes service `{job}` reachable from {reach}"),
            Self::McpStdioAdded { agent, server, command } => {
                format!("runs MCP server `{server}` (`{command}`) inside agent `{agent}`'s container")
            }
            Self::MountDefined { mount } => format!("defines network share `{mount}` (mounts/{mount}.toml)"),
            Self::MountGranted { mount, to, mode } => format!(
                "mounts share `{mount}` {} into {to}",
                if *mode == crate::defs::MountMode::ReadWrite { "read-write" } else { "read-only" }
            ),
            Self::GrantAuto { resource } => format!("lets any chat get `{resource}` without asking you"),
            Self::ActionChanged { action, via: None } => {
                format!("adds action `{action}`, which may use hub-held secrets")
            }
            Self::ActionChanged { action, via: Some(path) } => format!(
                "changes action `{action}`, which may use hub-held secrets: its image is built from `{path}`, which this change edits"
            ),
            Self::ChannelChanged { job, via: None } => {
                format!("adds channel `{job}`, which carries messages as you from outside")
            }
            Self::ChannelChanged { job, via: Some(path) } => format!(
                "changes channel `{job}`, which carries messages as you from outside: its image is built from `{path}`, which this change edits"
            ),
            Self::InvalidPolicy { detail } => {
                format!("cannot evaluate protected paths ({detail}); treating all paths as protected")
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Added,
    Removed,
    Changed,
    Unchanged,
}

#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize, ts_rs::TS)]
pub struct TriggerPreview {
    pub id: String,
    pub status: Status,
    /// Plain-language "when".
    pub when: String,
    /// Plain-language "what".
    pub then: String,
    /// The event type pattern an event trigger listens for.
    #[serde(default)]
    pub event: Option<String>,
    /// The prompt it sends, in full.
    #[serde(default)]
    pub prompt: Option<String>,
    /// Next fire times for schedules (UTC).
    pub upcoming: Vec<DateTime<Utc>>,
    pub shadow: bool,
    /// For changed triggers: what it was before.
    #[serde(default)]
    pub before: Option<Before>,
}

#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize, ts_rs::TS)]
pub struct Before {
    pub when: String,
    pub then: String,
}

/// Something that runs continuously (a service, an always-on agent) starting or stopping.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize, ts_rs::TS)]
pub struct Activity {
    pub status: Status,
    pub what: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize, ts_rs::TS)]
pub struct ItemChange {
    pub kind: String,
    pub name: String,
    pub status: Status,
}

/// The full preview of applying `new` on top of `old`.
#[derive(Clone, Debug, PartialEq, Serialize, serde::Deserialize, ts_rs::TS)]
pub struct ChangeSummary {
    pub items: Vec<ItemChange>,
    #[serde(default)]
    pub activities: Vec<Activity>,
    /// Plain-language warnings about likely mistakes.
    #[serde(default)]
    pub checks: Vec<String>,
    pub triggers: Vec<TriggerPreview>,
    pub escalations: Vec<Escalation>,
}

pub const UPCOMING: usize = 5;

/// The paths only the user may approve changes to: `defs`' protection policy plus the built-ins.
/// `Err` (why) if the policy has invalid globs; callers then treat every path as protected.
pub fn protected_paths(defs: &Definitions) -> Result<globset::GlobSet, String> {
    let mut builder = globset::GlobSetBuilder::new();
    let mut invalid = Vec::new();
    let builtin = CapabilityPolicy::ALWAYS_PROTECTED.iter().copied().chain(["policies/capabilities.toml"]);
    for p in defs.policy.protected_paths.iter().map(String::as_str).chain(builtin) {
        match globset::Glob::new(p) {
            Ok(g) => {
                builder.add(g);
            }
            Err(e) => invalid.push(format!("{p:?}: {e}")),
        }
    }
    if !invalid.is_empty() {
        return Err(invalid.join("; "));
    }
    builder.build().map_err(|e| e.to_string())
}

/// Compare two definition sets. `changed_paths` are repo paths touched by the change.
pub fn preview(old: &Definitions, new: &Definitions, changed_paths: &[String], now: DateTime<Utc>) -> ChangeSummary {
    let mut esc = BTreeSet::new();

    // Protection is judged by the *old* policy plus the built-ins, so a change cannot unprotect
    // paths and edit them in the same step.
    let set = match protected_paths(old) {
        Ok(set) => Some(set),
        Err(detail) => {
            esc.insert(Escalation::InvalidPolicy { detail });
            None
        }
    };
    for p in changed_paths {
        if set.as_ref().is_none_or(|set| set.is_match(p)) {
            esc.insert(Escalation::ProtectedPath { path: p.clone() });
        }
    }

    for (name, decl) in &new.secrets {
        match old.secrets.get(name) {
            None => {
                esc.insert(Escalation::SecretDeclared {
                    secret: name.clone(),
                    group: decl.group.clone(),
                    class: decl.class,
                });
            }
            Some(o) if o.class != decl.class || o.file != decl.file || o.group != decl.group => {
                esc.insert(Escalation::SecretClassChanged { secret: name.clone() });
            }
            _ => {}
        }
    }

    // Grants expanded to individual secrets: a secret added to an already granted group is a
    // new grant too, so a definition cannot grow its own access unnoticed.
    let grants = |d: &Definitions| -> BTreeSet<(String, String, String)> {
        let mut g = BTreeSet::new();
        let mut add = |groups: &[String], extra: &[String], to: String| {
            for s in d.secrets_for(groups, extra) {
                g.insert((s.name.clone(), s.group.clone(), to.clone()));
            }
        };
        for a in d.agents.values() {
            add(&a.spec.env.secrets, &[], format!("agent `{}`", a.name));
        }
        for j in d.jobs.values() {
            add(&j.spec.env.secrets, &[], format!("job `{}`", j.name));
        }
        // One label for every model key, so moving it between routes and `[models]` is no grant.
        for (_, s) in d.instance.models.key_secrets() {
            add(&[], &[s.to_string()], "model calls".to_string());
        }
        g
    };
    let old_grants = grants(old);
    for (secret, group, to) in grants(new).difference(&old_grants) {
        esc.insert(Escalation::SecretGranted { secret: secret.clone(), group: group.clone(), to: to.clone() });
    }

    // Secret grants are compared per secret above; tools and homes are no escalation (yet).
    let none = Environment::default();
    for a in new.agents.values() {
        let prev = old.agents.get(&a.name);
        for e in prev.map_or(&none, |p| &p.spec.env).escalations(&a.spec.env) {
            let agent = a.name.clone();
            esc.insert(match e {
                EnvEscalation::Mount { name, mode } => {
                    Escalation::MountGranted { mount: name, to: format!("agent `{agent}`"), mode }
                }
                EnvEscalation::Network => Escalation::NetworkOpened { agent },
                EnvEscalation::Service(service) => Escalation::McpAccessAdded { agent, service },
                EnvEscalation::McpStdio { server, command } => Escalation::McpStdioAdded { agent, server, command },
                _ => continue,
            });
        }
        // Spawning is a base capability; listing it changes nothing.
        for c in a.spec.capabilities.iter().filter(|c| **c != crate::defs::Capability::Spawn) {
            if !prev.is_some_and(|p| p.spec.capabilities.contains(c)) {
                esc.insert(Escalation::CapabilityAdded { agent: a.name.clone(), capability: c.as_str().into() });
            }
        }
        for (op, lim) in &a.spec.limits {
            let baseline = prev.and_then(|p| p.spec.limits.get(op)).copied().unwrap_or_else(|| default_limit(op));
            if !lim.is_at_most(&baseline) {
                esc.insert(Escalation::LimitRaised { owner: format!("agent `{}`", a.name), operation: op.clone() });
            }
        }
    }
    for j in new.jobs.values() {
        let prev = old.jobs.get(&j.name);
        // Ask once per service: when it first runs (new, enabled, or turned from a oneshot). Later
        // code-only changes do not ask; new secrets, ports and network still do.
        if j.spec.is_service() && !prev.is_some_and(|p| p.spec.is_service()) {
            esc.insert(Escalation::ServiceAdded { job: j.name.clone() });
        }
        for m in &j.spec.models {
            if !prev.is_some_and(|p| p.spec.models.contains(m)) {
                esc.insert(Escalation::ModelsGranted { job: j.name.clone(), model: m.clone() });
            }
        }
        if let (Some(b), Some(p)) = (&j.spec.budget, prev) {
            let before = p.spec.budget.clone().unwrap_or_else(|| old.instance.defaults.budget.clone());
            if b.usd_per_day.unwrap_or(f64::INFINITY) > before.usd_per_day.unwrap_or(f64::INFINITY) {
                esc.insert(Escalation::LimitRaised {
                    owner: format!("job `{}`", j.name),
                    operation: "usd_per_day".into(),
                });
            }
        }
        if j.spec.monorepo && !prev.is_some_and(|p| p.spec.monorepo) {
            esc.insert(Escalation::MonorepoGranted { job: j.name.clone() });
        }
        for r in &j.spec.reads {
            if !prev.is_some_and(|p| p.spec.reads.contains(r)) {
                esc.insert(Escalation::EventsReadable { job: j.name.clone(), events: r.clone() });
            }
        }
        if j.spec.app.is_some() && !prev.is_some_and(|p| p.spec.app.is_some()) {
            esc.insert(Escalation::AppAdded { job: j.name.clone() });
        }
        if j.spec.is_service() {
            let before = prev.filter(|o| o.spec.is_service()).map_or(&none, |o| &o.spec.env);
            for e in before.escalations(&j.spec.env) {
                if let EnvEscalation::Port(p) = e {
                    esc.insert(Escalation::PortPublished { job: j.name.clone(), reach: p.reach() });
                }
            }
        }
        for e in prev.map_or(&none, |p| &p.spec.env).escalations(&j.spec.env) {
            match e {
                EnvEscalation::Mount { name, mode } => {
                    esc.insert(Escalation::MountGranted { mount: name, to: format!("job `{}`", j.name), mode });
                }
                EnvEscalation::Service(service) => {
                    esc.insert(Escalation::ServiceReached { job: j.name.clone(), service });
                }
                _ => {}
            }
        }
        for (op, lim) in &j.spec.limits {
            let baseline = prev.and_then(|p| p.spec.limits.get(op)).copied().unwrap_or_else(|| default_limit(op));
            if !lim.is_at_most(&baseline) {
                esc.insert(Escalation::LimitRaised { owner: format!("job `{}`", j.name), operation: op.clone() });
            }
        }
    }

    for t in new.tools.values() {
        let prev = old.tools.get(&t.name);
        for e in &t.effects {
            let sensitive = e == "outbound" || e.starts_with("secret:") || e == "fs_write_outside";
            if sensitive && !prev.is_some_and(|p| p.effects.contains(e)) {
                esc.insert(Escalation::ToolEffect { tool: t.name.clone(), effect: e.clone() });
            }
        }
        if prev.is_some_and(|p| p.approval) && !t.approval {
            esc.insert(Escalation::ApprovalRemoved { tool: t.name.clone() });
        }
    }

    for m in new.mounts.values() {
        if old.mounts.get(&m.name).is_none_or(|o| o.spec != m.spec) {
            esc.insert(Escalation::MountDefined { mount: m.name.clone() });
        }
    }

    for (resource, mode) in &new.grant_policy.resources {
        if *mode == GrantMode::Auto && old.grant_policy.resources.get(resource) != Some(&GrantMode::Auto) {
            esc.insert(Escalation::GrantAuto { resource: resource.clone() });
        }
    }

    for j in new.jobs.values().filter(|j| j.spec.lifetime == Lifetime::Action) {
        let was_action = old.jobs.get(&j.name).is_some_and(|o| o.spec.lifetime == Lifetime::Action);
        let via = j.code.touched(old.jobs.get(&j.name).map(|o| &o.code), changed_paths);
        if !was_action || via.is_some() {
            esc.insert(Escalation::ActionChanged { action: j.name.clone(), via: via.filter(|_| was_action).cloned() });
        }
    }
    for j in new.jobs.values().filter(|j| j.spec.channel) {
        let was_channel = old.jobs.get(&j.name).is_some_and(|o| o.spec.channel);
        let via = j.code.touched(old.jobs.get(&j.name).map(|o| &o.code), changed_paths);
        if !was_channel || via.is_some() {
            esc.insert(Escalation::ChannelChanged { job: j.name.clone(), via: via.filter(|_| was_channel).cloned() });
        }
    }

    let old_hooks: BTreeSet<_> = webhooks(old).collect();
    for h in webhooks(new) {
        if !old_hooks.contains(&h) {
            esc.insert(Escalation::WebhookAdded { name: h });
        }
    }

    let mut items = Vec::new();
    diff_items(&mut items, "agent", &old.agents, &new.agents);
    diff_items(&mut items, "job", &old.jobs, &new.jobs);
    diff_items(&mut items, "secret", &old.secrets, &new.secrets);
    diff_items(&mut items, "tool", &old.tools, &new.tools);
    diff_items(&mut items, "event type", &old.events, &new.events);
    diff_items(&mut items, "mount", &old.mounts, &new.mounts);

    let mut triggers = Vec::new();
    for t in new.triggers.values() {
        let (status, before) = match old.triggers.get(&t.id) {
            None => (Status::Added, None),
            Some(o) if o != t => {
                let was = describe_trigger(o, Status::Removed, now);
                (Status::Changed, Some(Before { when: was.when, then: was.then }))
            }
            Some(_) => (Status::Unchanged, None),
        };
        let mut preview = describe_trigger(t, status, now);
        preview.before = before;
        triggers.push(preview);
    }
    for t in old.triggers.values() {
        if !new.triggers.contains_key(&t.id) {
            triggers.push(describe_trigger(t, Status::Removed, now));
        }
    }

    let mut activities = Vec::new();
    // Key -> (description, the definition it runs: a change restarts it).
    let running = |d: &Definitions| -> BTreeMap<String, (String, String)> {
        let mut m = BTreeMap::new();
        for j in d.services() {
            let mut what = format!("service `{}` runs continuously ({})", j.name, j.spec.description);
            if let Some(p) = j.spec.env.port {
                what.push_str(&format!(", on port {p} inside the services network"));
            }
            for p in &j.spec.env.publish {
                what.push_str(&format!(", reachable from {} (container port {})", p.reach(), p.port));
            }
            m.insert(format!("service:{}", j.name), (what, format!("{:?}", j.spec)));
        }
        for a in d.persistent_agents().filter(|a| a.spec.always_on) {
            m.insert(
                format!("agent:{}", a.name),
                (format!("agent `{}` stays awake at all times", a.name), String::new()),
            );
        }
        m
    };
    let (was, will) = (running(old), running(new));
    for (k, (what, def)) in &will {
        match was.get(k) {
            None => activities.push(Activity { status: Status::Added, what: what.clone() }),
            Some((_, old_def)) if old_def != def => activities
                .push(Activity { status: Status::Changed, what: format!("{what}; restarted with the new definition") }),
            Some(_) => {}
        }
    }
    for (k, (what, _)) in &was {
        if !will.contains_key(k) {
            activities.push(Activity { status: Status::Removed, what: what.clone() });
        }
    }

    let checks = likely_mistakes(old, new, now);
    ChangeSummary { items, activities, checks, triggers, escalations: esc.into_iter().collect() }
}

/// Things that are valid but probably not what the author meant.
fn likely_mistakes(old: &Definitions, new: &Definitions, now: DateTime<Utc>) -> Vec<String> {
    let mut out = Vec::new();
    let day = now + chrono::Duration::days(1);
    for t in new.triggers.values() {
        let TriggerKind::Schedule(spec) = &t.kind else { continue };
        let unchanged = old.triggers.get(&t.id) == Some(t);
        if unchanged {
            continue;
        }
        // Bounded: a per-second cron would otherwise enumerate 86400 times.
        const CAP: usize = 3000;
        let fires = spec.upcoming(now, CAP).into_iter().take_while(|f| *f <= day).count();
        if fires > 24 {
            let every = 24 * 60 / fires.max(1);
            out.push(format!(
                "`{}` fires {}{} times in the next 24 hours (about every {} min); is that intended?",
                t.id,
                if fires >= CAP { "at least " } else { "" },
                fires,
                every.max(1)
            ));
        }
        if spec.upcoming(now, 1).first().is_none_or(|f| *f > now + chrono::Duration::days(30)) {
            out.push(format!("`{}` does not fire in the next 30 days.", t.id));
        }
    }
    for kind in old.events.keys() {
        if new.events.contains_key(kind) {
            continue;
        }
        let listeners: Vec<&str> = new
            .triggers
            .values()
            .filter(|t| matches!(&t.kind, TriggerKind::On { pattern } if crate::routing::matches_type(pattern, kind)))
            .map(|t| t.id.as_str())
            .collect();
        if !listeners.is_empty() {
            out.push(format!(
                "event type `{kind}` is removed but still listened to by {}; emitting it will now be rejected.",
                listeners.join(", ")
            ));
        }
    }
    for t in new.triggers.values() {
        if let TriggerKind::On { pattern } = &t.kind
            && !new.events.keys().any(|k| crate::routing::matches_type(pattern, k))
            && !crate::catalog::BUILTIN.iter().any(|b| crate::routing::matches_type(pattern, b.kind))
            && old.triggers.get(&t.id) != Some(t)
        {
            out.push(format!("`{}` listens for `{pattern}`, which matches no declared event type.", t.id));
        }
    }
    for j in new.jobs.values().filter(|j| j.spec.lifetime == Lifetime::Oneshot) {
        let ran_before = old.triggers.values().any(|t| t.target == crate::defs::Target::Run(j.name.clone()));
        let runs_now = new.triggers.values().any(|t| t.target == crate::defs::Target::Run(j.name.clone()))
            || new.jobs.values().any(|o| o.spec.on_failure == Some(crate::defs::Target::Run(j.name.clone())));
        if ran_before && !runs_now {
            out.push(format!("job `{}` is no longer run by any trigger (it still exists).", j.name));
        }
    }
    for a in new.agents.values() {
        let before = old.agents.get(&a.name).map(|p| p.spec.env.home.as_deref());
        if before.is_none_or(|h| h == a.spec.env.home.as_deref()) {
            continue;
        }
        match &a.spec.env.home {
            Some(home) => {
                let others: Vec<&str> = new
                    .agents
                    .values()
                    .filter(|o| o.name != a.name && o.spec.env.home.as_deref() == Some(home.as_str()))
                    .map(|o| o.name.as_str())
                    .collect();
                out.push(format!(
                    "agent `{}` switches to the shared home `{home}`{}; files in its previous home are not moved.",
                    a.name,
                    if others.is_empty() { String::new() } else { format!(" (shared with {})", others.join(", ")) }
                ));
            }
            None => out.push(format!(
                "agent `{}` stops using a shared home: each instance gets its own; the shared files are not moved.",
                a.name
            )),
        }
    }
    out
}

fn webhooks(d: &Definitions) -> impl Iterator<Item = String> + '_ {
    d.triggers.values().filter_map(|t| match &t.kind {
        TriggerKind::Webhook { name } => Some(name.clone()),
        _ => None,
    })
}

fn diff_items<T: PartialEq>(
    out: &mut Vec<ItemChange>,
    kind: &'static str,
    old: &BTreeMap<String, T>,
    new: &BTreeMap<String, T>,
) {
    for (name, v) in new {
        let status = match old.get(name) {
            None => Status::Added,
            Some(o) if o != v => Status::Changed,
            Some(_) => continue,
        };
        out.push(ItemChange { kind: kind.to_string(), name: name.clone(), status });
    }
    for name in old.keys() {
        if !new.contains_key(name) {
            out.push(ItemChange { kind: kind.to_string(), name: name.clone(), status: Status::Removed });
        }
    }
}

pub fn describe_target(t: &Target) -> String {
    match t {
        Target::Resume(n) => format!("message the `{n}` agent"),
        Target::Spawn(n) => format!("start a new `{n}` agent"),
        Target::Run(n) => format!("run job `{n}`"),
    }
}

pub fn describe_trigger(t: &ResolvedTrigger, status: Status, now: DateTime<Utc>) -> TriggerPreview {
    let (when, upcoming) = match &t.kind {
        TriggerKind::Schedule(s) => {
            (s.describe(), if status == Status::Removed { vec![] } else { s.upcoming(now, UPCOMING) })
        }
        TriggerKind::On { pattern } => {
            let mut w = format!("When an event of type `{pattern}` arrives");
            if !t.spec.filter.is_empty() {
                let conds: Vec<String> = t.spec.filter.iter().map(|(k, v)| format!("{k} = {v}")).collect();
                w.push_str(&format!(" where {}", conds.join(" and ")));
            }
            (w, vec![])
        }
        TriggerKind::Webhook { name } => (format!("When `/hooks/{name}` is called"), vec![]),
    };
    let mut then = describe_target(&t.target);
    if let Some(p) = &t.spec.prompt {
        let short: String = p.chars().take(80).collect();
        then.push_str(&format!(" with \"{short}{}\"", if p.chars().count() > 80 { "…" } else { "" }));
    }
    TriggerPreview {
        id: t.id.clone(),
        status,
        when,
        then,
        event: match &t.kind {
            TriggerKind::On { pattern } => Some(pattern.clone()),
            _ => None,
        },
        prompt: t.spec.prompt.clone(),
        upcoming,
        shadow: t.spec.mode == crate::defs::Mode::Shadow,
        before: None,
    }
}

impl ChangeSummary {
    /// Markdown rendering for agents (tool results) and the approval dialog.
    pub fn to_markdown(&self, tz: chrono_tz::Tz) -> String {
        let fmt_times = |ts: &[DateTime<Utc>]| -> String {
            ts.iter()
                .map(|u| u.with_timezone(&tz).format("%a %Y-%m-%d %H:%M %Z").to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let trigger_line = |t: &TriggerPreview| -> String {
            let mut l = format!("- {}: {} *(`{}`)*", t.when, t.then, t.id);
            if t.shadow {
                l.push_str(" *(shadow mode: recorded, not executed)*");
            }
            l.push('\n');
            if !t.upcoming.is_empty() {
                l.push_str(&format!("  - next: {}\n", fmt_times(&t.upcoming)));
            }
            l
        };
        let mut s = String::new();
        if !self.checks.is_empty() {
            s.push_str("**Check this (likely mistakes):**\n");
            for c in &self.checks {
                s.push_str(&format!("- {c}\n"));
            }
            s.push('\n');
        }
        if self.escalations.is_empty() {
            s.push_str("**Approval:** no capability changes; the reviewer can approve this alone.\n\n");
        } else {
            s.push_str("**Needs the user's approval because it:**\n");
            for e in &self.escalations {
                s.push_str(&format!("- {}\n", e.explain()));
            }
            s.push('\n');
        }

        let starts: Vec<String> = self
            .triggers
            .iter()
            .filter(|t| t.status == Status::Added)
            .map(trigger_line)
            .chain(self.activities.iter().filter(|a| a.status == Status::Added).map(|a| format!("- {}\n", a.what)))
            .collect();
        if !starts.is_empty() {
            s.push_str("**Will start happening:**\n");
            s.extend(starts);
            s.push('\n');
        }
        let stops: Vec<String> = self
            .triggers
            .iter()
            .filter(|t| t.status == Status::Removed)
            .map(|t| format!("- {}: {} *(`{}`)*\n", t.when, t.then, t.id))
            .chain(self.activities.iter().filter(|a| a.status == Status::Removed).map(|a| format!("- {}\n", a.what)))
            .collect();
        if !stops.is_empty() {
            s.push_str("**Will stop happening:**\n");
            s.extend(stops);
            s.push('\n');
        }
        let changed: Vec<&TriggerPreview> = self.triggers.iter().filter(|t| t.status == Status::Changed).collect();
        let changed_activities: Vec<&Activity> =
            self.activities.iter().filter(|a| a.status == Status::Changed).collect();
        if !changed.is_empty() || !changed_activities.is_empty() {
            s.push_str("**Will change:**\n");
            for a in changed_activities {
                s.push_str(&format!("- {}\n", a.what));
            }
            for t in changed {
                match &t.before {
                    Some(b) => s.push_str(&format!(
                        "- `{}`: was \"{}: {}\", becomes \"{}: {}\"\n",
                        t.id, b.when, b.then, t.when, t.then
                    )),
                    None => s.push_str(&format!("- `{}`: {}: {}\n", t.id, t.when, t.then)),
                }
                if !t.upcoming.is_empty() {
                    s.push_str(&format!("  - next: {}\n", fmt_times(&t.upcoming)));
                }
            }
            s.push('\n');
        }
        if !self.items.is_empty() {
            s.push_str("**Definitions:**\n");
            for (status, label) in
                [(Status::Added, "added"), (Status::Removed, "removed"), (Status::Changed, "changed")]
            {
                let names: Vec<String> = self
                    .items
                    .iter()
                    .filter(|i| i.status == status)
                    .map(|i| format!("{} `{}`", i.kind, i.name))
                    .collect();
                if !names.is_empty() {
                    s.push_str(&format!("- {label}: {}\n", names.join(", ")));
                }
            }
        }
        if s.trim().is_empty() { "No effective changes.".into() } else { s }
    }
}

/// Reviewer verdict on a proposal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, serde::Deserialize, schemars::JsonSchema, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Approve,
    /// Approve, but the reviewer wants the user to look.
    Escalate,
    Reject,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Merge,
    AskUser,
    Reject,
}

/// The transaction decision table. Gate failures never reach this point. `None` means there is
/// no review (no reviewer defined, or it failed or timed out): the user decides, never auto-merge.
pub fn decide(summary: &ChangeSummary, verdict: Option<Verdict>) -> Decision {
    match verdict {
        Some(Verdict::Reject) => Decision::Reject,
        None | Some(Verdict::Escalate) => Decision::AskUser,
        Some(Verdict::Approve) if summary.escalations.is_empty() => Decision::Merge,
        Some(Verdict::Approve) => Decision::AskUser,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::defs::{MemTree, load};

    fn base() -> MemTree {
        MemTree::new()
            .with("botler.toml", "timezone = \"Europe/Berlin\"\n[models]\ndefault = \"p/m\"\n")
            .with("images/agent/Dockerfile", "FROM x")
            .with(
                "secrets.toml",
                "[[group]]\nname = \"gitlab\"\nclass = \"container\"\n[[group.secret]]\nname = \"GITLAB_TOKEN\"\n",
            )
            .with("agents/main/agent.toml", "kind = \"persistent\"\n")
            .with("agents/main/AGENTS.md", "hi")
            .with("agents/triage/agent.toml", "")
            .with("agents/triage/AGENTS.md", "hi")
    }

    fn defs(t: &MemTree) -> Definitions {
        load(t).into_result().unwrap_or_else(|d| panic!("{d:#?}"))
    }

    #[test]
    fn new_cron_trigger_is_described_and_autonomous() {
        let old = defs(&base());
        let new_tree = base().with(
            "triggers/digest.toml",
            "[[trigger]]\nname = \"digest\"\ncron = \"0 7 * * 1-5\"\ntarget = { resume = \"main\" }\nprompt = \"Write my daily digest\"\n",
        );
        let new = defs(&new_tree);
        let s = preview(&old, &new, &["triggers/digest.toml".into()], Utc::now());
        assert!(s.escalations.is_empty(), "{:?}", s.escalations);
        assert_eq!(decide(&s, Some(Verdict::Approve)), Decision::Merge);
        assert_eq!(decide(&s, None), Decision::AskUser, "a missing review never merges");
        let t = &s.triggers[0];
        assert_eq!(t.status, Status::Added);
        assert_eq!(t.upcoming.len(), UPCOMING);
        let md = s.to_markdown(chrono_tz::Europe::Berlin);
        assert!(md.contains("**Will start happening:**") && md.contains("message the `main` agent"), "{md}");
        assert!(md.contains("next:"), "{md}");
    }

    fn service(port: u16, host_port: u16) -> String {
        format!(
            "lifetime = \"service\"\ncommand = [\"python\", \"-m\", \"app\"]\nport = {port}\n[[publish]]\nport = {port}\nhost_port = {host_port}\n"
        )
    }

    #[test]
    fn published_ports_and_stdio_mcp_escalate_and_show_up() {
        let with_svc = |host_port: u16| {
            base().with("jobs/app/job.toml", service(8000, host_port)).with("jobs/app/Dockerfile", "FROM x").with(
                "agents/main/agent.toml",
                "kind = \"persistent\"\nmcp = [\"app\"]\n[mcp_stdio.fs]\ncommand = [\"npx\", \"fs-mcp\"]\n",
            )
        };
        let (old, new) = (defs(&base()), defs(&with_svc(8080)));
        let s = preview(&old, &new, &[], Utc::now());
        let reach = "your network at 0.0.0.0:8080".to_string();
        assert!(s.escalations.contains(&Escalation::PortPublished { job: "app".into(), reach: reach.clone() }));
        assert!(s.escalations.contains(&Escalation::McpAccessAdded { agent: "main".into(), service: "app".into() }));
        assert!(s.escalations.contains(&Escalation::McpStdioAdded {
            agent: "main".into(),
            server: "fs".into(),
            command: "npx fs-mcp".into()
        }));
        let md = s.to_markdown(chrono_tz::Europe::Berlin);
        assert!(md.contains("reachable from your network at 0.0.0.0:8080"), "{md}");
        assert!(
            md.contains("**Will start happening:**") && md.contains("on port 8000 inside the services network"),
            "{md}"
        );

        // Moving the port is a new exposure and restarts the service; an identical tree is quiet.
        let s = preview(&new, &defs(&with_svc(8081)), &[], Utc::now());
        assert_eq!(s.escalations.len(), 1, "{:?}", s.escalations);
        assert!(s.to_markdown(chrono_tz::Europe::Berlin).contains("**Will change:**\n- service `app`"));
        assert!(preview(&new, &defs(&with_svc(8080)), &[], Utc::now()).escalations.is_empty());
    }

    #[test]
    fn a_service_asks_once() {
        let svc = |toml: &str| defs(&base().with("jobs/w/job.toml", toml).with("jobs/w/Dockerfile", "FROM x"));
        let added = Escalation::ServiceAdded { job: "w".into() };
        let paths = ["jobs/w/src/w/__main__.py".to_string()];
        let esc = |old: &Definitions, new: &Definitions| preview(old, new, &paths, Utc::now()).escalations;
        let v1 = svc("lifetime = \"service\"\ncommand = [\"w\"]\n");
        assert_eq!(esc(&defs(&base()), &v1), std::slice::from_ref(&added), "the first deployment asks");
        let v2 = svc("lifetime = \"service\"\ncommand = [\"w\", \"--fast\"]\n");
        let s = preview(&v1, &v2, &paths, Utc::now());
        assert!(s.escalations.is_empty(), "code-only changes do not: {:?}", s.escalations);
        assert_eq!(decide(&s, Some(Verdict::Approve)), Decision::Merge);
        let v3 = svc("lifetime = \"service\"\ncommand = [\"w\"]\nsecrets = [\"gitlab\"]\n");
        assert_eq!(
            esc(&v2, &v3),
            [Escalation::SecretGranted { secret: "GITLAB_TOKEN".into(), group: "gitlab".into(), to: "job `w`".into() }],
            "new secrets still do"
        );

        // Turning a oneshot into a service asks; a disabled service asks when it is enabled.
        let oneshot = svc("command = [\"w\"]\n");
        assert_eq!(esc(&oneshot, &v1), std::slice::from_ref(&added));
        let disabled = svc("lifetime = \"service\"\nenabled = false\ncommand = [\"w\"]\n");
        assert!(esc(&defs(&base()), &disabled).is_empty());
        assert!(disabled.services().next().is_none(), "a disabled service does not run");
        assert_eq!(esc(&disabled, &v1), [added]);
    }

    #[test]
    fn service_ports_are_validated() {
        let errors = |t: MemTree| -> Vec<String> {
            load(&t)
                .diagnostics
                .into_iter()
                .filter(|d| d.severity == crate::defs::Severity::Error)
                .map(|d| d.message)
                .collect()
        };
        let t = base()
            .with("jobs/a/job.toml", service(8000, 80))
            .with("jobs/a/Dockerfile", "FROM x")
            .with("jobs/b/job.toml", service(8000, 80))
            .with("jobs/b/Dockerfile", "FROM x")
            .with("jobs/c/job.toml", "command = [\"x\"]\nport = 1\n")
            .with("jobs/c/Dockerfile", "FROM x")
            .with("jobs/d/job.toml", "lifetime = \"service\"\ncommand = [\"x\"]\n")
            .with("jobs/d/Dockerfile", "FROM x")
            .with("agents/main/agent.toml", "kind = \"persistent\"\nmcp = [\"d\"]\nnetwork = \"none\"\n");
        let e = errors(t).join("\n");
        assert!(e.contains("below 1024"), "{e}");
        assert!(e.contains("host port 80 is already published by service `a`"), "{e}");
        assert!(e.contains("only apply to services"), "{e}");
        assert!(e.contains("declares no `port`"), "{e}");
        assert!(e.contains("network = \"none\""), "{e}");
    }

    #[test]
    fn secret_grant_and_protected_path_escalate() {
        let old = defs(&base());
        let new_tree = base().with("agents/main/agent.toml", "kind = \"persistent\"\nsecrets = [\"gitlab\"]\n");
        let new = defs(&new_tree);
        let s = preview(&old, &new, &["agents/main/agent.toml".into(), "policies/reviewer.md".into()], Utc::now());
        assert!(s.escalations.contains(&Escalation::SecretGranted {
            secret: "GITLAB_TOKEN".into(),
            group: "gitlab".into(),
            to: "agent `main`".into()
        }));
        assert!(s.escalations.contains(&Escalation::ProtectedPath { path: "policies/reviewer.md".into() }));
        assert_eq!(decide(&s, Some(Verdict::Approve)), Decision::AskUser);
        assert_eq!(decide(&s, Some(Verdict::Reject)), Decision::Reject);
    }

    #[test]
    fn growing_a_granted_group_is_a_new_grant() {
        let granted = base().with("agents/main/agent.toml", "kind = \"persistent\"\nsecrets = [\"gitlab\"]\n");
        let old = defs(&granted);
        let grown = granted.clone().with(
            "secrets.toml",
            "[[group]]\nname = \"gitlab\"\nclass = \"container\"\n[[group.secret]]\nname = \"GITLAB_TOKEN\"\n[[group.secret]]\nname = \"GITLAB_ADMIN_TOKEN\"\n",
        );
        let s = preview(&old, &defs(&grown), &[], Utc::now());
        assert!(
            s.escalations
                .iter()
                .any(|e| matches!(e, Escalation::SecretGranted { secret, .. } if secret == "GITLAB_ADMIN_TOKEN")),
            "{:?}",
            s.escalations
        );
    }

    #[test]
    fn changed_and_removed_schedules_are_described() {
        let with = |cron: &str| {
            base().with(
                "triggers/d.toml",
                format!("[[trigger]]\nname = \"d\"\ncron = \"{cron}\"\ntarget = {{ resume = \"main\" }}\n[[trigger]]\nname = \"gone\"\nevery = \"1h\"\ntarget = {{ resume = \"main\" }}\n"),
            )
        };
        let old = defs(&with("0 7 * * 1-5"));
        let new = defs(&base().with(
            "triggers/d.toml",
            "[[trigger]]\nname = \"d\"\ncron = \"30 6 * * *\"\ntarget = { resume = \"main\" }\n",
        ));
        let md = preview(&old, &new, &[], Utc::now()).to_markdown(chrono_tz::UTC);
        assert!(
            md.contains("**Will change:**") && md.contains("was \"At 07:00") && md.contains("becomes \"At 06:30"),
            "{md}"
        );
        assert!(md.contains("**Will stop happening:**") && md.contains("Every 1h"), "{md}");
    }

    #[test]
    fn likely_mistakes_are_called_out() {
        let old = defs(&base().with("events/e.toml", "[[event]]\ntype = \"mail.received\"\n").with(
            "triggers/t.toml",
            "[[trigger]]\nname = \"m\"\non = \"mail.received\"\ntarget = { resume = \"main\" }\n",
        ));
        let new = defs(
            &base()
                .with("triggers/t.toml", "[[trigger]]\nname = \"m\"\non = \"mail.received\"\ntarget = { resume = \"main\" }\n[[trigger]]\nname = \"spam\"\ncron = \"* * * * *\"\ntarget = { resume = \"main\" }\n[[trigger]]\nname = \"typo\"\non = \"mial.*\"\ntarget = { resume = \"main\" }\n"),
        );
        let md = preview(&old, &new, &[], Utc::now()).to_markdown(chrono_tz::UTC);
        assert!(md.contains("Check this") && md.contains("fires 1440 times"), "{md}");
        assert!(md.contains("event type `mail.received` is removed but still listened to"), "{md}");
        assert!(md.contains("listens for `mial.*`, which matches no declared event type"), "{md}");
    }

    #[test]
    fn switching_homes_is_called_out() {
        let old = defs(&base());
        let new = defs(
            &base()
                .with("agents/main/agent.toml", "kind = \"persistent\"\nhome = \"station\"\n")
                .with("agents/triage/agent.toml", "home = \"station\"\n"),
        );
        let md = preview(&old, &new, &[], Utc::now()).to_markdown(chrono_tz::UTC);
        assert!(md.contains("agent `main` switches to the shared home `station` (shared with triage)"), "{md}");
        let back = preview(&new, &old, &[], Utc::now()).to_markdown(chrono_tz::UTC);
        assert!(back.contains("agent `main` stops using a shared home"), "{back}");
    }

    #[test]
    fn renamed_scratch_key_names_its_replacement() {
        let r = load(&base().with("agents/main/agent.toml", "kind = \"persistent\"\nscratch = \"x\"\n"));
        assert!(r.definitions.is_none());
        assert!(
            r.diagnostics.iter().any(|d| d.path == "agents/main/agent.toml" && d.message.contains("renamed to `home`")),
            "{:?}",
            r.diagnostics
        );
        let bad = load(&base().with("agents/main/agent.toml", "kind = \"persistent\"\nhome = \"Bad Name\"\n"));
        assert!(bad.diagnostics.iter().any(|d| d.message.contains("home name")), "{:?}", bad.diagnostics);
    }

    #[test]
    fn unprotecting_is_still_protected() {
        let old = defs(&base());
        let new = defs(&base().with("policies/capabilities.toml", "protected_paths = []\n"));
        let s = preview(&old, &new, &["policies/capabilities.toml".into()], Utc::now());
        assert!(!s.escalations.is_empty());
    }

    #[test]
    fn raised_limit_escalates_tightened_does_not() {
        let old = defs(&base());
        let tight =
            defs(&base().with(
                "agents/main/agent.toml",
                "kind = \"persistent\"\n[limits.send_message]\nburst = 5\nper = \"1m\"\n",
            ));
        assert!(preview(&old, &tight, &[], Utc::now()).escalations.is_empty());
        let loose = defs(&base().with(
            "agents/main/agent.toml",
            "kind = \"persistent\"\n[limits.send_message]\nburst = 500\nper = \"1m\"\n",
        ));
        assert!(!preview(&old, &loose, &[], Utc::now()).escalations.is_empty());
    }

    #[test]
    fn auto_grant_policy_escalates() {
        let old = defs(&base());
        let new = defs(
            &base().with("policies/grants.toml", "[resources]\n\"secret:nas\" = \"auto\"\n\"secret:x\" = \"ask\"\n"),
        );
        let s = preview(&old, &new, &["policies/grants.toml".into()], Utc::now());
        assert!(s.escalations.contains(&Escalation::GrantAuto { resource: "secret:nas".into() }), "{s:?}");
        assert!(
            !s.escalations.iter().any(|e| matches!(e, Escalation::GrantAuto { resource } if resource == "secret:x"))
        );
        let t = base().with("policies/grants.toml", "[resources]\n\"disk:x\" = \"auto\"\n");
        let bad: Vec<String> = load(&t).errors().map(|d| d.message.clone()).collect();
        assert!(bad.iter().any(|m| m.contains("unknown resource kind")), "{bad:?}");
    }

    /// Only actions may hold hub-class secrets; they need an args schema and no triggers.
    #[test]
    fn actions_alone_hold_hub_secrets() {
        let hub_group = "[[group]]\nname = \"mail\"\nclass = \"hub\"\n[[group.secret]]\nname = \"SMTP_PASS\"\n";
        let t = |job: &str| {
            base()
                .with("secrets.toml", hub_group)
                .with("jobs/send/job.toml", job)
                .with("jobs/send/Dockerfile", "FROM x")
        };
        let errors = |job: &str| load(&t(job)).errors().map(|d| d.message.clone()).collect::<Vec<_>>();
        let ok = "lifetime = \"action\"\ncommand = [\"x\"]\nsecrets = [\"mail\"]\nargs = { type = \"object\" }\n";
        assert!(errors(ok).is_empty(), "{:?}", errors(ok));
        assert!(errors("command = [\"x\"]\nsecrets = [\"mail\"]\n").iter().any(|m| m.contains("hub-class")));
        assert!(errors("lifetime = \"action\"\ncommand = [\"x\"]\n").iter().any(|m| m.contains("needs `args`")));
        let bad_schema = "lifetime = \"action\"\ncommand = [\"x\"]\nargs = { type = 5 }\n";
        assert!(errors(bad_schema).iter().any(|m| m.contains("not a valid JSON Schema")));
        let triggered = format!("{ok}[[trigger]]\nname = \"t\"\ncron = \"0 7 * * *\"\n");
        assert!(errors(&triggered).iter().any(|m| m.contains("cannot have triggers")), "{:?}", errors(&triggered));
        assert!(errors("command = [\"x\"]\nargs = {}\n").iter().any(|m| m.contains("only applies to actions")));
    }

    /// The user approves an action's code (each run's arguments are approved separately).
    #[test]
    fn action_code_changes_ask_the_user() {
        let action = "lifetime = \"action\"\ncommand = [\"x\"]\nargs = { type = \"object\" }\n";
        let with = base().with("jobs/send/job.toml", action).with(
            "jobs/send/Dockerfile",
            "FROM x\nCOPY packages/shared /app/packages/shared\nCOPY jobs/send /app/jobs/send\n",
        );
        let (old, new) = (defs(&base()), defs(&with));
        let changed = |paths: &[&str]| -> Vec<Escalation> {
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            preview(&defs(&with), &new, &paths, Utc::now())
                .escalations
                .into_iter()
                .filter(|e| matches!(e, Escalation::ActionChanged { .. }))
                .collect()
        };
        let added = preview(&old, &new, &["jobs/send/job.toml".into()], Utc::now());
        assert!(
            added.escalations.contains(&Escalation::ActionChanged { action: "send".into(), via: None }),
            "a new action"
        );
        assert_eq!(
            changed(&["jobs/send/send.py"]),
            vec![Escalation::ActionChanged { action: "send".into(), via: Some("jobs/send/send.py".into()) }]
        );
        assert_eq!(changed(&["packages/shared/mail.py"]).len(), 1, "shared code it is built from");
        assert!(changed(&["jobs/other/run.py", "agents/main/AGENTS.md"]).is_empty());
        assert!(changed(&["jobs/sender/x.py"]).is_empty(), "a prefix is not the directory");
    }

    /// A channel speaks as the user: every change to it asks, not only the first.
    #[test]
    fn channel_changes_always_ask_the_user() {
        let channel = "lifetime = \"service\"\ncommand = [\"x\"]\nchannel = true\n";
        let with = base().with("jobs/tg/job.toml", channel).with("jobs/tg/Dockerfile", "FROM x");
        let new = defs(&with);
        let changed = |paths: &[&str]| -> Vec<Escalation> {
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            preview(&new, &new, &paths, Utc::now())
                .escalations
                .into_iter()
                .filter(|e| matches!(e, Escalation::ChannelChanged { .. }))
                .collect()
        };
        let added = preview(&defs(&base()), &new, &["jobs/tg/job.toml".into()], Utc::now());
        assert!(added.escalations.contains(&Escalation::ChannelChanged { job: "tg".into(), via: None }));
        assert_eq!(
            changed(&["jobs/tg/bot.py"]),
            vec![Escalation::ChannelChanged { job: "tg".into(), via: Some("jobs/tg/bot.py".into()) }]
        );
        assert!(changed(&["jobs/other/x.py"]).is_empty());
        // Built from its directory and the lock (as the template's channels are): other tools,
        // and lock entries it does not install, are not its code.
        let lock = |web: &str| {
            format!(
                "version = 1\n\n[[package]]\nname = \"tg-bot\"\nsource = {{ editable = \"jobs/tg\" }}\ndependencies = [{{ name = \"httpx\" }}]\n\n\
                 [[package]]\nname = \"httpx\"\nversion = \"0.27\"\n\n[[package]]\nname = \"web\"\nversion = \"{web}\"\n"
            )
        };
        let locked = |tree: MemTree| {
            tree.with(
                "jobs/tg/Dockerfile",
                "FROM botler/image-agent\nCOPY pyproject.toml uv.lock /app/\nCOPY jobs/tg /app/jobs/tg\n",
            )
            .with("jobs/tg/pyproject.toml", "[project]\nname = \"tg_bot\"\n")
        };
        let before = defs(&locked(with.clone()).with("uv.lock", lock("1")));
        let esc = |after: &MemTree, paths: &[&str]| {
            let paths: Vec<String> = paths.iter().map(|p| p.to_string()).collect();
            preview(&before, &defs(after), &paths, Utc::now()).escalations
        };
        let other_tool = locked(with.clone()).with("uv.lock", lock("2"));
        assert!(esc(&other_tool, &["tools/web/images.py", "tools/web/pyproject.toml", "uv.lock"]).is_empty());
        let its_dep = locked(with.clone()).with("uv.lock", lock("1").replace("0.27", "0.28"));
        assert_eq!(
            esc(&its_dep, &["uv.lock"]),
            vec![Escalation::ChannelChanged { job: "tg".into(), via: Some("uv.lock".into()) }]
        );
        assert!(
            esc(&other_tool, &["images/agent/Dockerfile"]).contains(&Escalation::ChannelChanged {
                job: "tg".into(),
                via: Some("images/agent/Dockerfile".into())
            }),
            "the image it builds on"
        );
        assert_eq!(
            Escalation::ChannelChanged { job: "tg".into(), via: Some("packages/shared/x.py".into()) }.explain(),
            "changes channel `tg`, which carries messages as you from outside: its image is built from \
             `packages/shared/x.py`, which this change edits"
        );
        // A Dockerfile copying its whole context: everything in it counts.
        let all = locked(with.clone()).with("uv.lock", lock("1")).with("jobs/tg/Dockerfile", "FROM x\nCOPY . /app\n");
        assert_eq!(esc(&all, &["tools/web/images.py"]).len(), 1);
        let oneshot =
            base().with("jobs/tg/job.toml", "command = [\"x\"]\nchannel = true\n").with("jobs/tg/Dockerfile", "FROM x");
        assert!(load(&oneshot).errors().any(|d| d.message.contains("`channel` needs a service")));
    }

    #[test]
    fn mounts_are_validated_and_escalate() {
        use crate::defs::MountMode;
        let nas = "[[group]]\nname = \"gitlab\"\nclass = \"container\"\n[[group.secret]]\nname = \"GITLAB_TOKEN\"\n\
                   [[group]]\nname = \"nas\"\nclass = \"container\"\n[[group.secret]]\nname = \"NAS_HOST\"\n\
                   [[group.secret]]\nname = \"NAS_USER\"\n[[group.secret]]\nname = \"NAS_PASS\"\n";
        let tree = |agent: &str, mount: &str| {
            base()
                .with("secrets.toml", nas)
                .with("mounts/photos.toml", mount)
                .with("agents/main/agent.toml", format!("kind = \"persistent\"\n{agent}"))
        };
        let share = "type = \"smb\"\nsecrets = \"nas\"\nremote_path = \"photos\"\npath = \"/mnt/photos\"\n";
        let old = defs(&base().with("secrets.toml", nas));
        let new = defs(&tree("mounts = { photos = \"ro\" }\n", share));
        let s = preview(&old, &new, &[], Utc::now());
        assert!(s.escalations.contains(&Escalation::MountDefined { mount: "photos".into() }), "{s:?}");
        let granted =
            Escalation::MountGranted { mount: "photos".into(), to: "agent `main`".into(), mode: MountMode::ReadOnly };
        assert!(s.escalations.contains(&granted), "{s:?}");
        assert!(s.items.iter().any(|i| i.kind == "mount" && i.name == "photos"));
        // Unchanged: nothing to approve again.
        assert!(preview(&new, &new, &[], Utc::now()).escalations.is_empty());

        let errors = |t: &MemTree| load(t).errors().map(|d| d.message.clone()).collect::<Vec<_>>();
        let rw = errors(&tree("mounts = { photos = \"rw\" }\n", share));
        assert!(rw.iter().any(|e| e.contains("read_only = true") && e.contains("cannot be \"rw\"")), "{rw:?}");
        let missing = errors(&tree("mounts = { other = \"ro\" }\n", share));
        assert!(missing.iter().any(|e| e.contains("mount \"other\" is not defined")), "{missing:?}");
        let webdav = errors(&tree("", "type = \"webdav\"\nsecrets = \"nas\"\npath = \"/mnt/photos\"\n"));
        assert!(webdav.iter().any(|e| e.contains("NAS_HOST") && e.contains("_URL")), "{webdav:?}");
        assert!(webdav.iter().any(|e| e.contains("no secret ending in _URL")), "{webdav:?}");
        let hub = errors(&tree("", "type = \"smb\"\nsecrets = \"gitlab-x\"\npath = \"/mnt/photos\"\n"));
        assert!(hub.iter().any(|e| e.contains("secret group gitlab-x is not declared")), "{hub:?}");
    }
}
