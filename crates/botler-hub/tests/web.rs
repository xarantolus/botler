//! The web app's surface: the route table matches the router, the SPA is served, and the live
//! WebSocket authenticates and streams events.

mod common;

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use botler_core::{Event, Provenance, Source};
use botler_hub::auth::Principal;
use chrono::Utc;
use common::env;
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

/// Every route in the generated client's table is served (and requires the token), except
/// signing in, which is how a device gets its cookie.
#[tokio::test]
async fn route_table_matches_router() {
    let e = env().await;
    let app = botler_hub::api::router(e.hub.clone());
    let table = botler_hub::wire::route_table(&ts_rs::Config::new());
    assert!(table.len() > 20);
    for r in table.into_iter().filter(|r| r.name != "login") {
        let path = r.path.replace("{id}", "x").replace("{instance}", "x").replace("{name}", "x");
        let req = Request::builder().method(r.method).uri(&path).body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{} {} ({})", r.method, path, r.name);
    }
}

#[tokio::test]
async fn serves_the_app_and_the_legacy_page() {
    let e = env().await;
    let app = botler_hub::api::router(e.hub.clone());
    for (path, status) in [("/", StatusCode::OK), ("/chat/main", StatusCode::OK), ("/legacy", StatusCode::OK)] {
        let resp = app.clone().oneshot(Request::get(path).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), status, "{path}");
    }
    let resp = app.clone().oneshot(Request::get("/api/v1/nope").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

/// The API and the app are compressed for clients that accept it.
#[tokio::test]
async fn responses_are_compressed() {
    let e = env().await;
    let app = botler_hub::api::router(e.hub.clone());
    let token = e.hub.tokens.issue(&Principal::User, chrono::Duration::hours(1), Utc::now());
    for path in ["/api/v1/status", "/"] {
        let req = Request::get(path)
            .header("authorization", format!("Bearer {token}"))
            .header("accept-encoding", "gzip")
            .body(Body::empty())
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert_eq!(resp.headers().get("content-encoding").map(|v| v.to_str().unwrap()), Some("gzip"), "{path}");
    }
}

async fn serve(e: &common::Env) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = botler_hub::api::router(e.hub.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("ws://{addr}/api/v1/live")
}

async fn next_json<S>(ws: &mut S) -> Value
where
    S: futures::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("message in time");
        match msg.expect("stream open").expect("no socket error") {
            Message::Text(t) => return serde_json::from_str(&t).unwrap(),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn live_rejects_missing_and_bad_tokens() {
    let e = env().await;
    let url = serve(&e).await;

    // No auth message: the first message is something else.
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::text(json!({ "type": "watch", "instance": "main" }).to_string())).await.unwrap();
    let m = next_json(&mut ws).await;
    assert_eq!(m["kind"], "error", "{m}");
    match tokio::time::timeout(Duration::from_secs(5), ws.next()).await.unwrap() {
        Some(Ok(Message::Close(Some(f)))) => assert_eq!(u16::from(f.code), botler_hub::live::CLOSE_UNAUTHORIZED),
        other => panic!("expected close, got {other:?}"),
    }

    // A forged token.
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::text(json!({ "type": "auth", "token": "user.x.1.sig" }).to_string())).await.unwrap();
    assert_eq!(next_json(&mut ws).await["kind"], "error");

    // An agent token is not enough.
    let agent = e.hub.tokens.issue(
        &Principal::Agent { instance: "main".into(), wake: "w".into() },
        chrono::Duration::hours(1),
        Utc::now(),
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::text(json!({ "type": "auth", "token": agent }).to_string())).await.unwrap();
    assert_eq!(next_json(&mut ws).await["kind"], "error");
}

#[tokio::test]
async fn live_streams_emitted_events() {
    let e = env().await;
    let url = serve(&e).await;
    let token = e.hub.tokens.issue(&Principal::User, chrono::Duration::hours(1), Utc::now());
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::text(json!({ "type": "auth", "token": token }).to_string())).await.unwrap();
    assert_eq!(next_json(&mut ws).await["kind"], "ready");

    let ev = Event::new("test.ping", Source::Hub, Provenance::Trusted, Utc::now()).payload(json!({ "n": 1 }));
    let ev = e.hub.emit(ev).await.unwrap();
    let m = next_json(&mut ws).await;
    assert_eq!(m["kind"], "event");
    assert_eq!(m["event"]["id"], ev.id.to_string());
    assert_eq!(m["event"]["type"], "test.ping");

    // Pi events reach only a client watching that chat, and its session follows: the items
    // after the last one the client has, saying which that was.
    e.hub.store.set_secret(&e.hub.secret_key, "OPENROUTER_API_KEY", "sk").await.unwrap();
    let hi = Event::new(botler_core::event::kinds::MESSAGE, Source::User, Provenance::Trusted, Utc::now())
        .to("botler")
        .payload(json!({"text": "hi"}));
    e.hub.emit(hi).await.unwrap();
    e.route().await;
    let file = e.hub.store.instance("botler").await.unwrap().session_file;
    let dir = e.hub.paths.sessions("botler");
    std::fs::create_dir_all(&dir).unwrap();
    let entry = |id: &str, parent: Option<&str>, role: &str| {
        format!(
            "{}\n",
            json!({"type": "message", "id": id, "parentId": parent, "timestamp": "2026-10-30T10:00:00Z",
                   "message": {"role": role, "content": [{"type": "text", "text": id}]}})
        )
    };
    let path = dir.join(file);
    std::fs::write(&path, entry("u1", None, "user") + &entry("a1", Some("u1"), "assistant")).unwrap();
    let session = |m: &Value| m["kind"] == "session";
    let next_session = async |ws: &mut _| loop {
        let m = next_json(ws).await;
        if session(&m) {
            return m;
        }
    };
    // An item the client has that is not in the session: the latest page, to replace.
    ws.send(Message::text(json!({ "type": "watch", "instance": "botler", "after": "gone" }).to_string()))
        .await
        .unwrap();
    let m = next_session(&mut ws).await;
    assert_eq!((m["after"].clone(), m["view"]["continues"].clone()), (Value::Null, json!(false)), "{m}");
    let last = m["view"]["items"].as_array().unwrap().last().map(|i| i["id"].clone()).unwrap_or(Value::Null);
    assert_eq!(last, "a1");
    let more = std::fs::read_to_string(&path).unwrap() + &entry("u2", Some("a1"), "user");
    std::fs::write(&path, more).unwrap();
    e.hub.send_pi("other", || json!({ "type": "agent_start" }));
    e.hub.send_pi("botler", || json!({ "type": "agent_end" }));
    let m = next_json(&mut ws).await;
    assert_eq!((m["kind"].as_str(), m["instance"].as_str()), (Some("pi"), Some("botler")), "{m}");
    assert_eq!(m["event"]["type"], "agent_end");
    let m = next_session(&mut ws).await;
    assert_eq!((m["after"].clone(), m["view"]["continues"].clone()), (last, json!(true)), "{m}");
    assert_eq!(
        m["view"]["items"].as_array().unwrap().iter().map(|i| i["id"].clone()).collect::<Vec<_>>(),
        [json!("u2")]
    );
}

/// While the agent works, a queued message waits in the hub (listed in the session, cancellable)
/// until its run ends; a steered one goes to pi at once (listed, not cancellable, until the run
/// settles: pi adds it after the running tool calls).
#[tokio::test]
async fn queued_messages_wait_for_the_turn_and_can_be_taken_back() {
    let e = env().await;
    e.hub.store.set_secret(&e.hub.secret_key, "OPENROUTER_API_KEY", "sk-test").await.unwrap();
    let app = botler_hub::api::router(e.hub.clone());
    let token = e.hub.tokens.issue(&Principal::User, chrono::Duration::hours(1), Utc::now());
    let req = |method: &str, uri: &str, body: Option<Value>| {
        let app = app.clone();
        let req = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
            .unwrap();
        async move {
            let resp = app.oneshot(req).await.unwrap();
            let status = resp.status();
            let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null))
        }
    };
    let pump = || async {
        for _ in 0..3 {
            e.route().await;
            botler_hub::agents::dispatch_pending(&e.hub).await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    let chat = botler_hub::router::new_instance(&e.hub, "chat", None, None).await.unwrap();
    let container = botler_hub::agents::container_name(&e.hub, &chat);
    let session = format!("/api/v1/sessions/{chat}");
    e.fake.set_hold_turns(true);

    let say = |text: &str, mode: &str| json!({ "to": chat, "text": text, "mode": mode });
    assert_eq!(req("POST", "/api/v1/messages", Some(say("first", "queue"))).await.0, StatusCode::OK);
    pump().await;
    assert_eq!(e.fake.prompts(&container).len(), 1, "an idle agent gets a queued message right away");

    req("POST", "/api/v1/messages", Some(say("later", "queue"))).await;
    req("POST", "/api/v1/messages", Some(say("and this", "queue"))).await;
    req("POST", "/api/v1/messages", Some(say("stop!", "steer"))).await;
    pump().await;
    assert_eq!(e.fake.prompt_behaviors(&container), [None, Some("steer".to_string())]);
    let (_, view) = req("GET", &session, None).await;
    let queued = view["queued"].as_array().unwrap();
    // The steer is pi's (it adds it once the running tool calls are done): listed until the
    // session has it, first, and no longer cancellable.
    let listed = |q: &Value| (q["text"].as_str().unwrap().to_string(), q["mode"].clone(), q["handed_over"].clone());
    assert_eq!(
        queued.iter().map(listed).collect::<Vec<_>>(),
        [
            ("stop!".to_string(), json!("steer"), json!(true)),
            ("later".to_string(), json!("queue"), json!(false)),
            ("and this".to_string(), json!("queue"), json!(false)),
        ]
    );
    let steer = queued[0]["delivery"].as_str().unwrap().to_string();
    assert_eq!(req("DELETE", &format!("/api/v1/messages/{steer}"), None).await.0, StatusCode::CONFLICT);

    // Take one back; the other is delivered when the turn ends.
    let id = queued[2]["delivery"].as_str().unwrap().to_string();
    assert_eq!(req("DELETE", &format!("/api/v1/messages/{id}"), None).await.0, StatusCode::OK);
    assert!(e.fake.pi_event(&container, json!({ "type": "agent_settled" })));
    pump().await;
    let prompts = e.fake.prompts(&container);
    assert_eq!(prompts.len(), 3);
    assert!(prompts[2].contains("later") && !prompts.iter().any(|p| p.contains("and this")));
    assert_eq!(req("GET", &session, None).await.1["queued"], json!([]));

    // Delivered (or already taken back) messages cannot be taken back.
    let delivered = e.hub.store.last_delivered(&chat).await.unwrap().unwrap().id;
    assert_eq!(req("DELETE", &format!("/api/v1/messages/{delivered}"), None).await.0, StatusCode::CONFLICT);
    assert_eq!(req("DELETE", &format!("/api/v1/messages/{id}"), None).await.0, StatusCode::CONFLICT);

    // An interrupt stops the running turn ("later" is still held by the fake) and starts a new one.
    assert!(e.hub.agents.get(&chat).await.unwrap().busy());
    req("POST", "/api/v1/messages", Some(say("change of plan", "interrupt"))).await;
    pump().await;
    let behaviors = e.fake.prompt_behaviors(&container);
    assert!(e.fake.prompts(&container).last().unwrap().contains("change of plan"));
    assert_eq!(behaviors.last().unwrap(), &None, "a new turn, not a steer");

    // Stop keeps the user's queued messages, held; one is sent at once, one taken back.
    req("POST", "/api/v1/messages", Some(say("keep me", "queue"))).await;
    req("POST", "/api/v1/messages", Some(say("me too", "queue"))).await;
    e.route().await;
    let stop = req("POST", "/api/v1/ops/stop_chat", Some(json!({"chat": chat}))).await;
    assert_eq!(stop.1["stopped"][0]["held"], 2, "{stop:?}");
    pump().await;
    let (_, view) = req("GET", &session, None).await;
    let held: Vec<(String, Value)> =
        view["queued"].as_array().unwrap().iter().map(|q| (q["text"].as_str().unwrap().into(), q["held"].clone())).collect();
    let why = json!("held since you stopped the chat");
    assert_eq!(held, [("keep me".to_string(), why.clone()), ("me too".to_string(), why)]);
    let before = e.fake.prompts(&container).len();
    let ids: Vec<String> =
        view["queued"].as_array().unwrap().iter().map(|q| q["delivery"].as_str().unwrap().to_string()).collect();
    assert_eq!(req("POST", &format!("/api/v1/messages/{}/send", ids[0]), None).await.0, StatusCode::OK);
    assert_eq!(req("DELETE", &format!("/api/v1/messages/{}", ids[1]), None).await.0, StatusCode::OK);
    pump().await;
    let prompts = e.fake.prompts(&container);
    assert_eq!(prompts.len(), before + 1);
    assert!(prompts.last().unwrap().contains("keep me"));
    assert_eq!(req("POST", &format!("/api/v1/messages/{}/send", ids[0]), None).await.0, StatusCode::CONFLICT);
}

/// The shared state comes with `ready`, then only what changed; a refresh is answered by id.
#[tokio::test]
async fn live_sends_the_state_then_what_changed() {
    let e = env().await;
    e.hub.store.set_secret(&e.hub.secret_key, "OPENROUTER_API_KEY", "sk").await.unwrap();
    let hi = Event::new(botler_core::event::kinds::MESSAGE, Source::User, Provenance::Trusted, Utc::now())
        .to("botler")
        .payload(json!({"text": "hi"}));
    e.hub.emit(hi).await.unwrap();
    e.route().await;
    let url = serve(&e).await;
    let token = e.hub.tokens.issue(&Principal::User, chrono::Duration::hours(1), Utc::now());
    let (mut ws, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    ws.send(Message::text(json!({ "type": "auth", "token": token }).to_string())).await.unwrap();
    let ready = next_json(&mut ws).await;
    assert_eq!(ready["kind"], "ready");
    let state = &ready["state"];
    assert!(state["status"].is_object() && state["usage"].is_object() && state["dialogs"].is_object(), "{state}");
    assert_eq!(state["all_instances"], true);
    assert!(state["instances"].as_array().unwrap().iter().any(|i| i["name"] == "botler"));

    // Nothing changed: the refresh's answer carries nothing else.
    ws.send(Message::text(json!({ "type": "refresh", "id": 1 }).to_string())).await.unwrap();
    let m = next_json(&mut ws).await;
    assert_eq!(
        m,
        json!({"kind": "state", "patch": {"instances": [], "all_instances": false, "removed_instances": [], "refresh": 1}})
    );

    // A new title: that chat's row only.
    e.hub.store.set_user_title("botler", "Trip planning").await.unwrap();
    ws.send(Message::text(json!({ "type": "refresh", "id": 2 }).to_string())).await.unwrap();
    let m = next_json(&mut ws).await;
    let rows = m["patch"]["instances"].as_array().unwrap();
    assert_eq!(
        (rows.len(), rows[0]["title"].as_str(), m["patch"]["refresh"].as_u64()),
        (1, Some("Trip planning"), Some(2)),
        "{m}"
    );
    assert!(m["patch"].get("status").is_none(), "{m}");
}
