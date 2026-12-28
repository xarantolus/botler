//! Services: supervised long-running containers (fake runtime).

mod common;

use std::sync::Arc;

use botler_hub::auth::Principal;
use botler_hub::{agents, control, ops, services};
use botler_runtime::NetworkMode;
use botler_store::{IncidentStatus, Run, RunKind, RunStatus};
use chrono::{Duration, Utc};
use common::job;
use serde_json::json;

const SVC: &str = "lifetime = \"service\"\ncommand = [\"python\", \"-m\", \"app\"]\nport = 8000\n";

fn refs(v: &[(String, String)]) -> Vec<(&str, &str)> {
    v.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect()
}

async fn with_service(toml: &str) -> common::Env {
    let e = common::env().await;
    e.commit(&refs(&job("app", toml))).await;
    e
}

async fn runs(e: &common::Env) -> Vec<Run> {
    e.hub.store.runs_for("app", 50).await.unwrap()
}

async fn current(e: &common::Env) -> Run {
    runs(e).await.into_iter().next().expect("a run")
}

/// The service under test's open incidents (the template's own services may open theirs when a
/// test moves the clock past their heartbeats).
async fn app_incidents(e: &common::Env) -> Vec<botler_store::Incident> {
    e.hub.store.open_incidents().await.unwrap().into_iter().filter(|i| i.runnable == "app").collect()
}

fn exit(e: &common::Env, code: i64) {
    e.fake.exit(&services::container_name(&e.hub, "app"), code);
}

#[tokio::test]
async fn service_starts_on_its_network_with_a_stable_name() {
    let e = with_service(SVC).await;
    services::reconcile(&e.hub).await.unwrap();
    let run = current(&e).await;
    assert_eq!((run.kind, run.status), (RunKind::Service, RunStatus::Running));
    let c = &e.fake.containers()[&services::container_name(&e.hub, "app")];
    assert_eq!(c.spec.network, NetworkMode::Named(e.hub.network()));
    assert_eq!(c.spec.network_aliases, ["app"]);
    assert!(e.fake.networks().contains(&e.hub.network()));
    // Running is the desired state: another pass changes nothing.
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(runs(&e).await.len(), 1);
}

#[tokio::test]
async fn exits_restart_with_backoff_and_a_crash_loop_waits_for_resolution() {
    let toml = format!("{SVC}[restart]\ncrashloop_count = 3\ncrashloop_window = \"1d\"\n");
    let e = with_service(&toml).await;
    let t0 = Utc::now();
    services::reconcile_at(&e.hub, t0).await.unwrap();

    exit(&e, 1);
    services::reconcile_at(&e.hub, Utc::now()).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Failed, "backing off (2s after one failure)");
    services::reconcile_at(&e.hub, Utc::now() + Duration::seconds(3)).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Running, "restarted after the backoff");
    let incidents = app_incidents(&e).await;
    assert_eq!((incidents.len(), incidents[0].kind.as_str()), (1, "exit"));

    for i in 1..=2 {
        exit(&e, 1);
        services::reconcile_at(&e.hub, Utc::now() + Duration::hours(i)).await.unwrap();
    }
    assert_eq!(runs(&e).await.len(), 3, "the third failure is a crash loop: no fourth start");
    let incidents = app_incidents(&e).await;
    assert_eq!(incidents.len(), 1, "one incident for the whole storm");
    assert_eq!((incidents[0].kind.as_str(), incidents[0].count), ("crashloop", 4));
    for _ in 0..3 {
        services::reconcile_at(&e.hub, Utc::now() + Duration::hours(5)).await.unwrap();
    }
    assert_eq!(runs(&e).await.len(), 3, "failed stays failed");
    assert_eq!(app_incidents(&e).await[0].count, 4, "reported once");

    e.hub.store.resolve_incident(&incidents[0].id, "fixed the config file").await.unwrap();
    services::reconcile_at(&e.hub, Utc::now()).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Running, "resolving restarts it at once");
    assert!(app_incidents(&e).await.is_empty());
}

#[tokio::test]
async fn missing_or_failed_heartbeats_are_unhealthy() {
    let e = with_service(&format!("{SVC}[health]\nheartbeat = \"1m\"\ngrace = \"1s\"\n")).await;
    services::reconcile(&e.hub).await.unwrap();
    let run = current(&e).await;
    services::reconcile_at(&e.hub, Utc::now() + Duration::seconds(50)).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Running, "within grace + heartbeat");

    let caller = ops::Caller::resolve(&e.hub, Principal::Run { run_id: run.id.clone() }).await.unwrap();
    ops::call(&e.hub, &caller, "health", json!({"ok": true})).await.unwrap();
    let beat = e.hub.store.run(&run.id).await.unwrap().heartbeat_at.unwrap();
    services::reconcile_at(&e.hub, beat + Duration::seconds(50)).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Running);
    services::reconcile_at(&e.hub, beat + Duration::seconds(70)).await.unwrap();
    let ended = e.hub.store.run(&run.id).await.unwrap();
    assert_eq!(ended.status, RunStatus::Failed);
    assert!(ended.reason.unwrap().contains("no health heartbeat"));
    assert_eq!(e.hub.store.open_incidents().await.unwrap()[0].kind, "unhealthy");
    let stale = ops::Caller::resolve(&e.hub, Principal::Run { run_id: run.id.clone() }).await;
    assert!(stale.is_err(), "the token died with the run");

    // The service can also report itself unhealthy.
    services::reconcile_at(&e.hub, Utc::now() + Duration::minutes(10)).await.unwrap();
    let run = current(&e).await;
    assert_eq!(run.status, RunStatus::Running);
    let caller = ops::Caller::resolve(&e.hub, Principal::Run { run_id: run.id.clone() }).await.unwrap();
    ops::call(&e.hub, &caller, "health", json!({"ok": false, "reason": "database gone"})).await.unwrap();
    // Handled apart from the request (stopping the service drops the request it came on).
    let mut ended = e.hub.store.run(&run.id).await.unwrap();
    for _ in 0..100 {
        if ended.status != RunStatus::Running
            && !e.fake.containers().contains_key(&services::container_name(&e.hub, "app"))
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        ended = e.hub.store.run(&run.id).await.unwrap();
    }
    assert!(ended.status == RunStatus::Failed && ended.reason.unwrap().contains("database gone"));
    assert!(!e.fake.containers().contains_key(&services::container_name(&e.hub, "app")));
}

#[tokio::test]
async fn a_heartbeat_missed_while_the_hub_was_down_is_not_unhealthy() {
    let e = with_service(&format!("{SVC}[health]\nheartbeat = \"1m\"\ngrace = \"1s\"\n")).await;
    services::reconcile(&e.hub).await.unwrap();
    let run = current(&e).await;
    // It started and last beat long before this hub did: nobody was there to take the next.
    let before = e.hub.started - Duration::minutes(20);
    sqlx::query("UPDATE runs SET started_at = ? WHERE id = ?")
        .bind(before.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .bind(&run.id)
        .execute(e.hub.store.pool())
        .await
        .unwrap();
    e.hub.store.heartbeat(&run.id, before).await.unwrap();
    services::reconcile_at(&e.hub, e.hub.started + Duration::seconds(50)).await.unwrap();
    assert_eq!(e.hub.store.run(&run.id).await.unwrap().status, RunStatus::Running, "due one from the hub's start");
    services::reconcile_at(&e.hub, e.hub.started + Duration::seconds(70)).await.unwrap();
    assert_eq!(e.hub.store.run(&run.id).await.unwrap().status, RunStatus::Failed, "but then due");
}

#[tokio::test]
async fn pause_stops_and_resume_restarts() {
    let e = with_service(SVC).await;
    services::reconcile(&e.hub).await.unwrap();
    control::pause(&e.hub).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Cancelled);
    assert!(e.fake.containers().is_empty());
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(runs(&e).await.len(), 1, "nothing starts while paused");
    control::resume(&e.hub).await.unwrap();
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Running);
    assert!(e.hub.store.open_incidents().await.unwrap().is_empty(), "stopping on purpose is no failure");
}

#[tokio::test]
async fn only_changes_to_its_inputs_restart_it_and_removal_stops_it() {
    let e = with_service(SVC).await;
    services::reconcile(&e.hub).await.unwrap();
    let first = current(&e).await;
    e.commit(&[("agents/chat/AGENTS.md", "changed\n")]).await;
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(current(&e).await.id, first.id, "an unrelated merge leaves it alone");

    e.commit(&[("jobs/app/app.py", "print('v2')\n")]).await;
    // Its new image builds first (the old one serving meanwhile), then it is swapped.
    let mut second = current(&e).await;
    for _ in 0..100 {
        services::reconcile(&e.hub).await.unwrap();
        second = current(&e).await;
        if second.id != first.id {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_ne!(second.id, first.id);
    assert_eq!(e.hub.store.run(&first.id).await.unwrap().status, RunStatus::Cancelled);
    assert_eq!(second.status, RunStatus::Running);

    e.commit(&[("jobs/app/job.toml", "command = [\"true\"]\n")]).await; // now a oneshot
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(e.hub.store.run(&second.id).await.unwrap().status, RunStatus::Cancelled);
    assert!(!e.fake.containers().contains_key(&services::container_name(&e.hub, "app")));
    assert!(e.hub.store.open_incidents().await.unwrap().is_empty());
}

#[tokio::test]
async fn published_ports_are_mapped_and_a_taken_port_is_an_incident() {
    let fake = botler_runtime::fake::Fake::new();
    let a = common::env_on(Arc::new(fake.clone()), fake.clone()).await;
    let b = common::env_on(Arc::new(fake.clone()), fake.clone()).await;
    let toml = format!("{SVC}[[publish]]\nport = 8000\nhost_port = 18080\n");
    for e in [&a, &b] {
        e.commit(&refs(&job("app", &toml))).await;
        services::reconcile(&e.hub).await.unwrap();
    }
    let c = &fake.containers()[&services::container_name(&a.hub, "app")];
    assert_eq!(c.spec.ports[0].bind, "0.0.0.0");
    assert_eq!((c.spec.ports[0].host_port, c.spec.ports[0].port), (18080, 8000));
    let status = services::status(&a.hub).await.unwrap();
    assert!(
        status[0].state == botler_hub::wire::ServiceState::Running && status[0].published[0].url.ends_with(":18080"),
        "{status:?}"
    );

    let failed = current(&b).await;
    assert_eq!(failed.status, RunStatus::Failed);
    assert!(failed.reason.as_deref().unwrap().contains("host port 0.0.0.0:18080 is already in use"), "{failed:?}");
    let inc = &b.hub.store.open_incidents().await.unwrap()[0];
    assert_eq!((inc.kind.as_str(), inc.status), ("start", IncidentStatus::Open));
}

#[tokio::test]
async fn hubs_sharing_a_runtime_leave_each_other_alone() {
    let fake = botler_runtime::fake::Fake::new();
    let a = common::env_on(Arc::new(fake.clone()), fake.clone()).await;
    let b = common::env_on(Arc::new(fake.clone()), fake.clone()).await;
    assert_ne!(a.hub.id, b.hub.id);
    for e in [&a, &b] {
        e.commit(&refs(&job("app", SVC))).await;
        services::reconcile(&e.hub).await.unwrap();
    }
    // Both wake their front door: same instance name, different containers.
    for e in [&a, &b] {
        e.hub.store.set_secret(&e.hub.secret_key, "OPENROUTER_API_KEY", "sk-test").await.unwrap();
        let ev = botler_core::Event::new(
            botler_core::event::kinds::MESSAGE,
            botler_core::Source::User,
            botler_core::Provenance::Trusted,
            Utc::now(),
        )
        .to("botler")
        .payload(json!({"text": "hi"}));
        e.hub.emit(ev).await.unwrap();
        e.route().await;
        agents::dispatch_pending(&e.hub).await.unwrap();
    }
    let mine =
        |e: &common::Env| fake.containers().keys().filter(|n| n.starts_with(&format!("botler-{}-", e.hub.id))).count();
    // Each: its front door, `app` and the template's `browser`.
    assert_eq!((mine(&a), mine(&b)), (3, 3));
    agents::stop_all(&b.hub).await;
    // B restarts (removing its leftover agents), pauses and drops its service.
    agents::reconcile_on_boot(&b.hub).await.unwrap();
    control::pause(&b.hub).await.unwrap();
    services::reconcile(&b.hub).await.unwrap();
    assert_eq!((mine(&a), mine(&b)), (3, 0));
    assert_eq!(current(&a).await.status, RunStatus::Running);
    // An exit event of B's service never reaches A's runs, and A's own reconcile keeps it running.
    services::reconcile(&a.hub).await.unwrap();
    assert_eq!(runs(&a).await.len(), 1);
}

#[tokio::test]
async fn granted_agents_join_the_network_and_get_mcp_servers() {
    use botler_core::event::kinds;
    use botler_core::{Event, Provenance, Source};

    let e = with_service(SVC).await;
    e.hub.store.set_secret(&e.hub.secret_key, "OPENROUTER_API_KEY", "sk-test").await.unwrap();
    e.commit(&[
        (
            "agents/user/agent.toml",
            "kind = \"persistent\"\nmcp = [\"app\"]\n[mcp_stdio.fs]\ncommand = [\"npx\", \"-y\", \"fs-mcp\", \".\"]\nenv = { ROOT = \"/home/agent\" }\n",
        ),
        ("agents/user/AGENTS.md", "uses the app"),
    ])
    .await;
    let ev = Event::new(kinds::MESSAGE, Source::User, Provenance::Trusted, Utc::now())
        .to("user")
        .payload(json!({"text": "hi"}));
    e.hub.emit(ev).await.unwrap();
    e.route().await;
    agents::dispatch_pending(&e.hub).await.unwrap();

    let c = &e.fake.containers()[&agents::container_name(&e.hub, "user")];
    assert_eq!(c.spec.network, NetworkMode::Named(e.hub.network()));
    let read = |file: &str| -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(e.hub.paths.agent_dir("user").join(file)).unwrap()).unwrap()
    };
    assert_eq!(read("mcp-services.json")["app"], json!({"url": "http://app:8000/mcp"}));
    let mcp = read("mcp.json");
    let servers = &mcp["mcpServers"];
    assert!(servers.get("app").is_none(), "the extension registers it");
    assert_eq!(servers["fs"]["command"], "npx");
    assert_eq!(servers["fs"]["args"], json!(["-y", "fs-mcp", "."]));
    assert_eq!(servers["fs"]["env"]["ROOT"], "/home/agent");
    assert!(servers["botler"]["url"].as_str().unwrap().ends_with("/mcp"));
}

/// Real Podman (`BOTLER_PODMAN_TESTS=1`; needs the agent base image, which it never builds): a
/// Python HTTP service is reachable by name from an agent-style container on the hub's network
/// and on its published host port. (Containers reach the hub itself over its socket:
/// `tests/socket.rs`.) Removes its containers, network and images afterwards.
#[tokio::test]
async fn podman_service_is_reachable_by_name_and_on_its_host_port() {
    use botler_runtime::{ContainerSpec, Containers};
    if std::env::var("BOTLER_PODMAN_TESTS").as_deref() != Ok("1") {
        return;
    }
    let rt = Arc::new(botler_runtime::Cli::detect(None).await.unwrap());
    if rt.image_id(botler_hub::assets::AGENT_BASE_LATEST).await.unwrap().is_none() {
        eprintln!("skipped: no agent base image");
        return;
    }
    let e = common::env_on(rt.clone(), botler_runtime::fake::Fake::new()).await;

    let host_port = 20000 + (std::process::id() % 20000) as u16;
    let toml = format!(
        "lifetime = \"service\"\ncommand = [\"python3\", \"-m\", \"http.server\", \"8000\"]\nport = 8000\n[[publish]]\nport = 8000\nhost_port = {host_port}\n"
    );
    e.commit(&refs(&job("web", &toml))).await;
    services::reconcile(&e.hub).await.unwrap();
    let run = e.hub.store.runs_for("web", 1).await.unwrap().remove(0);
    assert_eq!(run.status, RunStatus::Running, "{run:?}");

    let probe = "import time, urllib.request as u\n\
         def get(url):\n    err = None\n    for _ in range(50):\n        try:\n            return u.urlopen(url, timeout=2).status\n        except Exception as e:\n            err = e\n            time.sleep(0.2)\n    return repr(err)\n\
         print('service', get('http://web:8000/'))\n"
        .to_string();
    let name = format!("botler-{}-probe", e.hub.id);
    let spec = ContainerSpec {
        name: name.clone(),
        image: botler_hub::assets::AGENT_BASE_LATEST.into(),
        command: vec!["python3".into(), "-c".into(), probe],
        labels: e.hub.labels("test"),
        network: botler_runtime::NetworkMode::Named(e.hub.network()),
        ..Default::default()
    };
    rt.run_detached(&spec).await.unwrap();
    while rt.inspect(&name).await.unwrap().is_some_and(|c| c.running) {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    let logs = rt.logs(&name, 50).await.unwrap();

    // From the host, on the published port.
    let mut from_host = String::new();
    for _ in 0..50 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok(mut s) = tokio::net::TcpStream::connect(("127.0.0.1", host_port)).await {
            s.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
            s.read_to_string(&mut from_host).await.unwrap();
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    rt.remove(&name).await.unwrap();
    services::stop(&e.hub, &run, "test done").await.unwrap();
    let net = tokio::process::Command::new(&rt.info().binary).args(["network", "rm", &e.hub.network()]).output();
    assert!(net.await.unwrap().status.success(), "removing the test network");
    let owned = e.hub.labels("x").into_iter().filter(|(k, _)| k == botler_hub::images::OWNER_LABEL).collect();
    for t in rt.images(&owned).await.unwrap() {
        rt.remove_image(&t).await.unwrap();
    }

    assert!(logs.contains("service 200"), "{logs}");
    assert!(from_host.starts_with("HTTP/1.0 200"), "{from_host}");
}

#[tokio::test]
async fn a_changed_service_keeps_serving_while_its_new_image_builds() {
    let e = with_service(SVC).await;
    services::reconcile(&e.hub).await.unwrap();
    let first = current(&e).await;
    e.fake.set_slow_builds("job-app", std::time::Duration::from_millis(600));
    e.commit(&[("jobs/app/app.py", "print('v2')\n")]).await;
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(current(&e).await.id, first.id, "the old one serves while the new image builds");
    assert_eq!(current(&e).await.status, RunStatus::Running);
    // Shown as updating, and an agent's restart leaves it to the swap.
    assert_eq!(services::status(&e.hub).await.unwrap()[0].state, botler_hub::wire::ServiceState::Updating);
    let agent = ops::Caller {
        principal: Principal::Agent { instance: "botler".into(), wake: "w".into() },
        capabilities: vec![],
        runnable: None,
    };
    let out = ops::call(&e.hub, &agent, "restart_service", json!({"service": "app"})).await.unwrap();
    assert!(out["stopped"].is_null() && out["note"].as_str().unwrap().contains("swaps"), "{out}");
    assert_eq!(current(&e).await.id, first.id);
    for _ in 0..100 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        services::reconcile(&e.hub).await.unwrap();
        let now = current(&e).await;
        if now.id != first.id {
            assert_eq!(now.status, RunStatus::Running);
            assert_eq!(services::status(&e.hub).await.unwrap()[0].state, botler_hub::wire::ServiceState::Running);
            return;
        }
    }
    panic!("never swapped to the new image");
}

#[tokio::test]
async fn a_service_missing_a_secret_value_asks_the_user_once_instead_of_an_incident() {
    let e = common::env().await;
    let secrets = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../template/secrets.toml")).unwrap()
        + "\n[[group]]\nname = \"bot\"\nclass = \"container\"\n[[group.secret]]\nname = \"BOT_TOKEN\"\n";
    let mut files = job("app", &format!("{SVC}secrets = [\"bot\"]\n"));
    files.push(("secrets.toml".into(), secrets));
    e.commit(&refs(&files)).await;
    let t0 = Utc::now();
    services::reconcile_at(&e.hub, t0).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Failed);
    // Retried later: still one request.
    services::reconcile_at(&e.hub, t0 + Duration::hours(1)).await.unwrap();
    assert_eq!(runs(&e).await.len(), 2, "it tried again");
    let asks: Vec<_> = e
        .hub
        .store
        .open_dialogs()
        .await
        .unwrap()
        .into_iter()
        .filter(|d| d.about.contains(&"secret-group:bot".to_string()))
        .collect();
    assert_eq!(asks.len(), 1, "{asks:?}");
    assert_eq!(asks[0].instance, "botler");
    assert!(asks[0].detail.as_deref().unwrap().contains("`app` cannot start"));
    assert!(e.hub.store.incidents_for("app", 5).await.unwrap().is_empty(), "nothing to triage");
}

#[tokio::test]
async fn an_upstream_image_runs_as_it_is_and_the_hub_checks_its_health() {
    let e = common::env().await;
    let toml = "lifetime = \"service\"\nfrom = \"docker.io/library/postgres:16-alpine\"\nvolume = true\nport = 5432\n\
                environment = { PGDATA = \"/data/pgdata\" }\n\
                [health]\nheartbeat = \"1m\"\ngrace = \"1s\"\ncommand = [\"pg_isready\"]\n";
    e.commit(&[("jobs/app/job.toml", toml)]).await;
    services::reconcile(&e.hub).await.unwrap();
    let run = current(&e).await;
    assert_eq!(run.status, RunStatus::Running);
    let name = services::container_name(&e.hub, "app");
    let spec = e.fake.containers()[&name].spec.clone();
    assert!(spec.command.is_empty(), "the image's own command");
    assert_eq!(spec.env["PGDATA"], "/data/pgdata");
    let volume = spec.mounts.iter().find(|m| matches!(m, botler_runtime::Mount::Volume { .. }));
    assert!(matches!(volume, Some(botler_runtime::Mount::Volume { chown: true, .. })), "owned by the image's user");
    assert!(e.fake.builds().iter().any(|b| b.contains("job-app") && b.ends_with("jobs/app/Dockerfile")));

    // Shared Python code is no input of an upstream image: a change there leaves it running.
    e.commit(&[("packages/x/x.py", "x = 1\n")]).await;
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(current(&e).await.id, run.id);

    // A passing check is the heartbeat.
    services::reconcile_at(&e.hub, Utc::now() + Duration::seconds(30)).await.unwrap();
    assert!(e.fake.execs().iter().any(|(c, cmd)| *c == name && cmd == &["pg_isready"]));
    let beat = e.hub.store.run(&run.id).await.unwrap().heartbeat_at.expect("a heartbeat");

    // A failing one is retried; one slow or failed check on a busy host is no outage.
    e.fake.set_exec_failure(Some("no response"));
    services::reconcile_at(&e.hub, beat + Duration::seconds(30)).await.unwrap();
    services::reconcile_at(&e.hub, beat + Duration::seconds(45)).await.unwrap();
    let checks = || e.fake.execs().iter().filter(|(c, _)| *c == name).count();
    assert_eq!(checks(), 2, "the passing check and one failure: the retry waits 30s");
    services::reconcile_at(&e.hub, beat + Duration::seconds(70)).await.unwrap();
    assert_eq!(current(&e).await.status, RunStatus::Running, "overdue, but only two checks failed");
    // A passing retry ends the streak.
    e.fake.set_exec_failure(None);
    services::reconcile_at(&e.hub, beat + Duration::seconds(100)).await.unwrap();
    let beat = e.hub.store.run(&run.id).await.unwrap().heartbeat_at.unwrap();
    assert_eq!(checks(), 4);
    // Unhealthy once three checks in a row failed and the heartbeat is overdue, with the check's output.
    e.fake.set_exec_failure(Some("no response"));
    for s in [20, 50, 80] {
        assert_eq!(current(&e).await.status, RunStatus::Running);
        services::reconcile_at(&e.hub, beat + Duration::seconds(s)).await.unwrap();
    }
    let ended = e.hub.store.run(&run.id).await.unwrap();
    assert_eq!(ended.status, RunStatus::Failed);
    let reason = ended.reason.unwrap();
    assert!(reason.contains("`pg_isready` failed") && reason.contains("no response"), "{reason}");
}

/// An incident whose failure went away by itself is resolved: a service running again for ten
/// minutes, a job whose next run succeeded. A crash loop stays open.
#[tokio::test]
async fn an_incident_that_went_away_by_itself_is_resolved() {
    let e = with_service(SVC).await;
    let store = &e.hub.store;
    let (svc, _) = store.record_failure("web", "exit", None).await.unwrap();
    let (job, _) = store.record_failure("nightly", "exit", None).await.unwrap();
    let (looping, _) = store.record_failure("other", "crashloop", None).await.unwrap();
    // Timestamps are in milliseconds: the runs start strictly after the failures.
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    let new = |runnable: &str, kind| botler_store::NewRun {
        runnable: runnable.into(),
        kind,
        trigger_id: None,
        event_id: None,
        commit_id: None,
    };
    let web = store.create_run(&new("web", RunKind::Service)).await.unwrap();
    store.start_run(&web.id, "c1").await.unwrap();
    let nightly = store.create_run(&new("nightly", RunKind::Oneshot)).await.unwrap();
    store.start_run(&nightly.id, "c2").await.unwrap();
    let status = |id: String| async move { store.incident(&id).await.unwrap().status };

    // Up for a minute, and the job still running: not yet.
    botler_hub::failures::recover(&e.hub, Utc::now() + Duration::minutes(1)).await.unwrap();
    assert_eq!(status(svc.id.clone()).await, IncidentStatus::Open);
    assert_eq!(status(job.id.clone()).await, IncidentStatus::Open);

    store.finish_run(&nightly.id, RunStatus::Succeeded, Some(0), None).await.unwrap();
    botler_hub::failures::recover(&e.hub, Utc::now() + Duration::minutes(11)).await.unwrap();
    assert_eq!(status(svc.id.clone()).await, IncidentStatus::Resolved);
    assert_eq!(status(job.id.clone()).await, IncidentStatus::Resolved);
    assert_eq!(status(looping.id.clone()).await, IncidentStatus::Open);
    assert!(store.incident(&svc.id).await.unwrap().resolution.unwrap().contains("by itself"));
}

#[tokio::test]
async fn jobs_read_only_the_event_types_they_declare() {
    use botler_core::event::{Provenance, Source, kinds};
    let e = with_service(&format!("{SVC}reads = [\"monitor.*\"]\n")).await;
    services::reconcile(&e.hub).await.unwrap();
    let at = Utc::now();
    let source = || Source::Runnable("monitor".into());
    for kind in ["monitor.listing", "monitor.price", "mail.received"] {
        let ev = botler_core::Event::new(kind, source(), Provenance::External, at);
        e.hub.store.append_event(&ev).await.unwrap();
    }
    let user = botler_core::Event::new(kinds::MESSAGE, Source::User, Provenance::Trusted, at);
    e.hub.store.append_event(&user.payload(json!({"text": "private"}))).await.unwrap();

    let caller = ops::Caller::resolve(&e.hub, Principal::Run { run_id: current(&e).await.id }).await.unwrap();
    let get = |q: serde_json::Value| ops::call(&e.hub, &caller, "get_events", q);
    let kinds_of = |v: serde_json::Value| {
        v.as_array().unwrap().iter().map(|e| e["type"].as_str().unwrap().to_string()).collect::<Vec<_>>()
    };
    assert_eq!(kinds_of(get(json!({"type": "monitor.listing"})).await.unwrap()), ["monitor.listing"]);
    let mut all = kinds_of(get(json!({"type": "monitor.*"})).await.unwrap());
    all.sort();
    assert_eq!(all, ["monitor.listing", "monitor.price"]);
    assert!(matches!(get(json!({"type": "mail.received"})).await, Err(ops::OpError::Forbidden(_))));
    assert!(matches!(get(json!({"type": "*"})).await, Err(ops::OpError::Forbidden(_))));
    assert!(matches!(get(json!({})).await, Err(ops::OpError::BadRequest(_))), "a job names the type");

    // Declaring a new type to read asks the user.
    let applied = e.hub.applied().await;
    let mut before = applied.defs.clone();
    before.jobs.get_mut("app").unwrap().spec.reads.clear();
    let esc = botler_core::change::preview(&before, &applied.defs, &[], Utc::now()).escalations;
    assert!(esc.iter().any(|x| matches!(x,
        botler_core::change::Escalation::EventsReadable { job, events } if job == "app" && events == "monitor.*")));
}

#[tokio::test]
async fn a_restart_leaves_the_next_runs_container_alone() {
    let e = with_service(SVC).await;
    services::reconcile(&e.hub).await.unwrap();
    let old = current(&e).await;
    let name = services::container_name(&e.hub, "app");
    // The run is ended (as a stop does first) while its container still stops: no second run yet.
    e.hub.store.finish_run(&old.id, RunStatus::Cancelled, None, Some("restarted")).await.unwrap();
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(runs(&e).await.len(), 1);
    // Nor once it exited, before its logs are collected and it is removed; then the next run starts
    // under the same name.
    e.fake.exit(&name, 0);
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!(runs(&e).await.len(), 1);
    e.hub.containers.remove(&name).await.unwrap();
    services::reconcile(&e.hub).await.unwrap();
    let new = current(&e).await;
    assert_ne!(new.id, old.id);
    assert_eq!(new.status, RunStatus::Running);
    // The old container's exit, handled late, does not take the new one with it.
    botler_hub::jobs::on_exit(&e.hub, &old.id, Some(0), false).await.unwrap();
    assert!(e.fake.containers()[&name].running);
    services::reconcile(&e.hub).await.unwrap();
    assert_eq!((current(&e).await.id, current(&e).await.status), (new.id, RunStatus::Running));
    assert!(app_incidents(&e).await.is_empty());
}
