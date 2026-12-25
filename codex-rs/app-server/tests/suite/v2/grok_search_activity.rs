//! Schematic deterministic wire fixtures, not backend captures. The public
//! client observes canonical Web through the stock typed public boundary.
use anyhow::Context;
use anyhow::Result;
use app_test_support::TestAppServer;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::routing::post;
use codex_app_server_protocol::CodexErrorInfo;
use codex_app_server_protocol::JSONRPCMessage;
use codex_app_server_protocol::ThreadHistoryMode;
use codex_app_server_protocol::ThreadItem;
use codex_app_server_protocol::ThreadItemPayload;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::ThreadTurnsListResponse;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnError;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_app_server_protocol::UserInput;
use core_test_support::responses;
use pretty_assertions::assert_eq;
use serde_json::Value;
use serde_json::json;
use std::collections::VecDeque;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use test_case::test_case;
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::time::timeout;

#[cfg(any(target_os = "macos", windows))]
const WAIT: Duration = Duration::from_secs(60);
#[cfg(not(any(target_os = "macos", windows)))]
const WAIT: Duration = Duration::from_secs(10);

struct GatedSearchServer {
    uri: String,
    frames: Vec<mpsc::Sender<Option<String>>>,
    requests: mpsc::Receiver<Value>,
    task: tokio::task::JoinHandle<()>,
}

impl GatedSearchServer {
    async fn start() -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let uri = format!("http://{}", listener.local_addr()?);
        let (request_tx, requests) = mpsc::channel(4);
        let mut frames = Vec::new();
        let mut receivers = VecDeque::new();
        for _ in 0..3 {
            let (tx, rx) = mpsc::channel::<Option<String>>(8);
            frames.push(tx);
            receivers.push_back(rx);
        }
        let receivers = Arc::new(Mutex::new(receivers));
        let app = Router::new().route(
            "/api/codex/responses",
            post(move |Json(body): Json<Value>| {
                let request_tx = request_tx.clone();
                let receivers = Arc::clone(&receivers);
                async move {
                    request_tx.send(body).await.expect("request capture");
                    let rx = receivers
                        .lock()
                        .await
                        .pop_front()
                        .expect("scripted request");
                    let body =
                        Body::from_stream(futures::stream::unfold(rx, |mut rx| async move {
                            let frame = rx.recv().await.flatten()?;
                            Some((Ok::<_, Infallible>(frame), rx))
                        }));
                    ([("content-type", "text/event-stream")], body)
                }
            }),
        );
        let task = tokio::spawn(async move {
            axum::serve(listener, app)
                .await
                .expect("gated model server");
        });
        Ok(Self {
            uri,
            frames,
            requests,
            task,
        })
    }

    async fn send(&self, request: usize, events: Vec<Value>) -> Result<()> {
        self.frames[request]
            .send(Some(responses::sse(events)))
            .await?;
        Ok(())
    }
}

impl Drop for GatedSearchServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Fixture {
    home: TempDir,
    server: GatedSearchServer,
    app: TestAppServer,
    thread_id: String,
    turn_id: String,
}

impl Fixture {
    async fn start(retries: u32, idle_timeout_ms: u64) -> Result<Self> {
        Self::start_with_history_mode(retries, idle_timeout_ms, None).await
    }

    async fn start_with_history_mode(
        retries: u32,
        idle_timeout_ms: u64,
        history_mode: Option<ThreadHistoryMode>,
    ) -> Result<Self> {
        let server = GatedSearchServer::start().await?;
        let home = TempDir::new()?;
        super::grok_provider_binding::write_grok_fixture(home.path(), &server.uri)?;
        let path = home.path().join("config.toml");
        let mut config: toml::Value = toml::from_str(&std::fs::read_to_string(&path)?)?;
        let root = config.as_table_mut().context("fixture config table")?;
        root.insert("web_search".into(), "live".into());
        let tools = root
            .get_mut("tools")
            .and_then(toml::Value::as_table_mut)
            .context("fixture tools table")?;
        tools.insert(
            "web_search".into(),
            toml::from_str::<toml::Value>("allowed_domains = [\"example.com\"]")?,
        );
        let update_plan = tools
            .get_mut("update_plan")
            .and_then(toml::Value::as_table_mut)
            .context("fixture update_plan tool table")?;
        update_plan.insert("enabled".into(), true.into());
        let provider = root
            .get_mut("model_providers")
            .and_then(toml::Value::as_table_mut)
            .and_then(|providers| providers.get_mut("grok"))
            .and_then(toml::Value::as_table_mut)
            .context("fixture Grok provider table")?;
        provider.insert("stream_max_retries".into(), i64::from(retries).into());
        provider.insert(
            "stream_idle_timeout_ms".into(),
            i64::try_from(idle_timeout_ms)?.into(),
        );
        std::fs::write(path, toml::to_string(&config)?)?;
        let mut app = TestAppServer::builder()
            .with_codex_home(home.path())
            .build_initialized_with_timeout(WAIT)
            .await?;
        let request = app
            .send_thread_start_request_with_auto_env(ThreadStartParams {
                model: Some("grok-4.6".into()),
                history_mode,
                ..Default::default()
            })
            .await?;
        let started: ThreadStartResponse = timeout(WAIT, app.read_response(request)).await??;
        let thread_id = started.thread.id;
        let mut fixture = Self {
            home,
            server,
            app,
            thread_id,
            turn_id: String::new(),
        };
        fixture.start_turn().await?;
        Ok(fixture)
    }

    async fn start_turn(&mut self) -> Result<()> {
        let request = self
            .app
            .send_turn_start_request(TurnStartParams {
                thread_id: self.thread_id.clone(),
                input: vec![UserInput::Text {
                    text: "Search fixture query".into(),
                    text_elements: vec![],
                }],
                ..Default::default()
            })
            .await?;
        let started: TurnStartResponse = timeout(WAIT, self.app.read_response(request)).await??;
        self.turn_id = started.turn.id;
        Ok(())
    }
}

fn web(status: &str) -> Value {
    json!({"type":"web_search_call", "id":"web-1", "status":status,
        "action":{"type":"search", "query":"fixture query"}})
}

fn prefix() -> Vec<Value> {
    let mut added = responses::ev_message_item_added("message-0", "");
    added["output_index"] = json!(0);
    vec![
        responses::ev_response_created("response-reused"),
        added,
        json!({"type":"response.output_text.delta","output_index":0,"item_id":"message-0","delta":"A"}),
        json!({"type":"response.output_item.added","output_index":1,"item":web("in_progress")}),
        json!({"type":"response.web_search_call.searching","output_index":1,"item_id":"web-1"}),
    ]
}

fn settlement() -> Vec<Value> {
    vec![
        json!({"type":"response.web_search_call.completed","output_index":1,"item_id":"web-1"}),
        json!({"type":"response.output_item.done","output_index":1,"item":web("completed")}),
    ]
}

fn suffix() -> Vec<Value> {
    let mut done = responses::ev_assistant_message("message-0", "AB");
    done["output_index"] = json!(0);
    vec![
        json!({"type":"response.output_text.delta","output_index":0,"item_id":"message-0","delta":"B"}),
        done,
        responses::ev_completed("response-reused"),
    ]
}

#[derive(Default)]
struct Observed {
    text: String,
    started_searches: Vec<Value>,
    canonical_searches: Vec<Value>,
    warnings: Vec<String>,
}

impl Observed {
    async fn until(&mut self, app: &mut TestAppServer, method: &str) -> Result<Value> {
        timeout(WAIT, async {
            loop {
                let JSONRPCMessage::Notification(notification) = app.read_next_message().await?
                else {
                    continue;
                };
                assert_ne!(notification.method, "item/searchActivity");
                let params = notification.params.context("notification params")?;
                assert_ne!(params["item"]["type"], "xSearch");
                match notification.method.as_str() {
                    "warning" => self.warnings.push(
                        params["message"]
                            .as_str()
                            .context("warning message")?
                            .into(),
                    ),
                    "item/agentMessage/delta" => self
                        .text
                        .push_str(params["delta"].as_str().context("text delta")?),
                    "item/completed"
                        if matches!(params["item"]["type"].as_str(), Some("webSearch")) =>
                    {
                        self.canonical_searches.push(params["item"].clone())
                    }
                    "item/started" if params["item"]["type"] == "webSearch" => {
                        self.started_searches.push(params["item"].clone())
                    }
                    _ => {}
                }
                if notification.method == method {
                    return Ok(params);
                }
            }
        })
        .await?
    }
}

#[tokio::test]
async fn grok_public_web_search_preserves_typed_history_and_followup() -> Result<()> {
    let mut fixture = Fixture::start(/*retries*/ 0, /*idle_timeout_ms*/ 120_000).await?;
    let first_request = timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("first request")?;
    assert!(
        first_request["tools"]
            .as_array()
            .context("tools")?
            .iter()
            .any(|tool| tool["type"] == "web_search")
    );
    let mut seen = Observed::default();
    fixture.server.send(/*request*/ 0, prefix()).await?;
    fixture.server.send(/*request*/ 0, settlement()).await?;
    fixture.server.send(/*request*/ 0, suffix()).await?;
    let completed: TurnCompletedNotification =
        serde_json::from_value(seen.until(&mut fixture.app, "turn/completed").await?)?;
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    assert_eq!(seen.text, "AB");
    assert_eq!(seen.canonical_searches.len(), 1);
    fixture.start_turn().await?;
    let followup = timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("followup request")?;
    let hosted = followup["input"]
        .as_array()
        .context("followup input")?
        .iter()
        .filter(|item| item["type"] == "web_search_call")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        hosted,
        vec![
            json!({"type":"web_search_call","id":"web-1","status":"completed","action":{"type":"search","query":"fixture query"}})
        ]
    );
    assert!(
        followup["input"]
            .as_array()
            .context("follow-up input array")?
            .iter()
            .all(|item| item["call_id"] != "web-1")
    );
    let mut reply = responses::ev_message_item_added("followup", "");
    reply["output_index"] = json!(0);
    let mut done = responses::ev_assistant_message("followup", "done");
    done["output_index"] = json!(0);
    fixture
        .server
        .send(
            /*request*/ 1,
            vec![reply, done, responses::ev_completed("followup")],
        )
        .await?;
    seen.until(&mut fixture.app, "turn/completed").await?;
    drop(fixture.app);
    let mut cold = TestAppServer::builder()
        .with_codex_home(fixture.home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    let request = cold
        .send_thread_read_request(ThreadReadParams {
            thread_id: fixture.thread_id,
            include_turns: true,
        })
        .await?;
    let read: ThreadReadResponse = timeout(WAIT, cold.read_response(request)).await??;
    let items = read
        .thread
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter(|item| matches!(&item.payload, ThreadItemPayload::WebSearch(_)))
        .collect::<Vec<_>>();
    assert_eq!(items.len(), 1);
    assert_eq!(serde_json::to_value(items[0])?, seen.canonical_searches[0]);
    assert!(
        !cold
            .pending_notification_methods()
            .iter()
            .any(|method| method == "item/searchActivity")
    );
    Ok(())
}

fn failed_web() -> Value {
    json!({"type":"web_search_call", "id":"web-failed", "status":"failed",
        "action":{"type":"open_page", "url":"https://example.com/unavailable"}})
}

fn indexed_failed_web(index: u64) -> Vec<Value> {
    let mut running = failed_web();
    running["status"] = json!("in_progress");
    vec![
        json!({"type":"response.output_item.added","output_index":index,"item":running}),
        json!({"type":"response.output_item.done","output_index":index,"item":failed_web()}),
    ]
}

async fn assert_failed_web_has_no_public_history_item(
    app: &mut TestAppServer,
    thread_id: &str,
    recovered: bool,
) -> Result<()> {
    let read = read_thread(app, thread_id).await?;
    let request = app
        .send_thread_turns_list_request(ThreadTurnsListParams {
            thread_id: thread_id.into(),
            defer_images: false,
            cursor: None,
            limit: Some(10),
            sort_direction: None,
            items_view: Some(TurnItemsView::Full),
        })
        .await?;
    let page: ThreadTurnsListResponse = timeout(WAIT, app.read_response(request)).await??;
    assert!(page.next_cursor.is_none());
    for turns in [
        read.thread.turns.iter().collect::<Vec<_>>(),
        page.data.iter().map(|row| &row.turn).collect(),
    ] {
        let searches = turns
            .into_iter()
            .flat_map(|turn| &turn.items)
            .filter_map(|item| match &item.payload {
                ThreadItemPayload::WebSearch(search) => Some(search.id.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(searches, if recovered { vec!["web-1"] } else { vec![] });
    }
    Ok(())
}

#[test_case(ThreadHistoryMode::Legacy, true; "legacy_recovery")]
#[test_case(ThreadHistoryMode::Paginated, true; "paginated_recovery")]
#[test_case(ThreadHistoryMode::Legacy, false; "legacy_failure_only")]
#[test_case(ThreadHistoryMode::Paginated, false; "paginated_failure_only")]
#[tokio::test]
async fn grok_public_failed_web_warns_without_success_credit_and_replays_truthfully(
    history_mode: ThreadHistoryMode,
    recovered: bool,
) -> Result<()> {
    let mut fixture = Fixture::start_with_history_mode(
        /*retries*/ 0,
        /*idle_timeout_ms*/ 120_000,
        Some(history_mode),
    )
    .await?;
    timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("first request")?;
    let mut seen = Observed::default();
    let mut frames = vec![responses::ev_response_created("recoverable-web")];
    frames.extend(indexed_failed_web(/*index*/ 0));
    fixture.server.send(/*request*/ 0, frames).await?;
    seen.until(&mut fixture.app, "warning").await?;
    assert_eq!(
        seen.warnings,
        vec!["A hosted Web operation failed; the response can continue with other results."]
    );
    assert!(seen.started_searches.is_empty());
    assert!(seen.canonical_searches.is_empty());

    let mut frames = if recovered {
        indexed_web(/*index*/ 1, "fixture query")
    } else {
        Vec::new()
    };
    let message_index = if recovered { 2 } else { 1 };
    let mut added = responses::ev_message_item_added("final", "");
    added["output_index"] = json!(message_index);
    let mut done = responses::ev_assistant_message("final", "done");
    done["output_index"] = json!(message_index);
    frames.extend([added, done, responses::ev_completed("recoverable-web")]);
    fixture.server.send(/*request*/ 0, frames).await?;
    let completed: TurnCompletedNotification =
        serde_json::from_value(seen.until(&mut fixture.app, "turn/completed").await?)?;
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    assert!(completed.turn.error.is_none());
    assert_eq!(seen.canonical_searches.len(), usize::from(recovered));
    assert_eq!(seen.started_searches.len(), usize::from(recovered));
    assert_failed_web_has_no_public_history_item(&mut fixture.app, &fixture.thread_id, recovered)
        .await?;

    fixture.start_turn().await?;
    let followup = timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("followup request")?;
    let hosted = followup["input"]
        .as_array()
        .context("followup input")?
        .iter()
        .filter(|item| item["type"] == "web_search_call")
        .cloned()
        .collect::<Vec<_>>();
    let mut expected = vec![failed_web()];
    if recovered {
        expected.push(web("completed"));
    }
    assert_eq!(hosted, expected);
    let mut added = responses::ev_message_item_added("followup", "");
    added["output_index"] = json!(0);
    let mut done = responses::ev_assistant_message("followup", "done");
    done["output_index"] = json!(0);
    fixture
        .server
        .send(
            /*request*/ 1,
            vec![added, done, responses::ev_completed("followup")],
        )
        .await?;
    let completed: TurnCompletedNotification =
        serde_json::from_value(seen.until(&mut fixture.app, "turn/completed").await?)?;
    assert_eq!(completed.turn.status, TurnStatus::Completed);
    drop(fixture.app);
    let mut cold = TestAppServer::builder()
        .with_codex_home(fixture.home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    // Warnings are live observations, not a new durable public item. A restart
    // must not reinterpret the retained failed ResponseItem as a Web success.
    assert_failed_web_has_no_public_history_item(&mut cold, &fixture.thread_id, recovered).await?;
    Ok(())
}

#[test_case(false; "same_response")]
#[test_case(true; "next_sampling")]
#[tokio::test]
async fn grok_public_failed_web_identity_cannot_be_rebound(next_sampling: bool) -> Result<()> {
    let mut fixture = Fixture::start(/*retries*/ 0, /*idle_timeout_ms*/ 120_000).await?;
    timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("first request")?;
    let mut seen = Observed::default();
    fixture
        .server
        .send(/*request*/ 0, indexed_failed_web(/*index*/ 0))
        .await?;
    seen.until(&mut fixture.app, "warning").await?;
    let (request, index) = if next_sampling {
        fixture
            .server
            .send(
                /*request*/ 0,
                vec![json!({"type":"response.completed",
                    "response":{"id":"failed-attempt","end_turn":false}})],
            )
            .await?;
        let followup = timeout(WAIT, fixture.server.requests.recv())
            .await?
            .context("same-turn followup")?;
        assert!(
            followup["input"]
                .as_array()
                .context("input")?
                .contains(&failed_web())
        );
        (1, 0)
    } else {
        (0, 1)
    };
    fixture
        .server
        .send(request, indexed_failed_web(index))
        .await?;
    let completed: TurnCompletedNotification =
        serde_json::from_value(seen.until(&mut fixture.app, "turn/completed").await?)?;
    assert_eq!(completed.turn.status, TurnStatus::Failed);
    assert!(seen.started_searches.is_empty());
    assert!(seen.canonical_searches.is_empty());
    assert_eq!(seen.warnings.len(), 1);
    assert_failed_web_has_no_public_history_item(&mut fixture.app, &fixture.thread_id, false)
        .await?;
    Ok(())
}

fn indexed_web(index: u64, query: &str) -> Vec<Value> {
    let mut running = web("in_progress");
    running["action"]["query"] = json!(query);
    let mut completed = running.clone();
    completed["status"] = json!("completed");
    vec![
        json!({"type":"response.output_item.added","output_index":index,"item":running}),
        json!({"type":"response.output_item.done","output_index":index,"item":completed}),
    ]
}

async fn read_thread(app: &mut TestAppServer, thread_id: &str) -> Result<ThreadReadResponse> {
    let request = app
        .send_thread_read_request(ThreadReadParams {
            thread_id: thread_id.into(),
            include_turns: true,
        })
        .await?;
    timeout(WAIT, app.read_response(request)).await?
}

fn assert_first_search_preserved(
    read: &ThreadReadResponse,
    turn_id: &str,
    expected: &Value,
) -> Result<()> {
    let turn = read
        .thread
        .turns
        .iter()
        .find(|turn| turn.id == turn_id)
        .context("original turn")?;
    let same_id = turn
        .items
        .iter()
        .map(serde_json::to_value)
        .collect::<serde_json::Result<Vec<_>>>()?
        .into_iter()
        .filter(|item| item["id"] == "web-1")
        .collect::<Vec<_>>();
    assert_eq!(same_id, vec![expected.clone()]);
    assert_eq!(expected["query"], "first");
    Ok(())
}

#[derive(Clone, Copy)]
enum SearchCollision {
    SameResponse,
    NextSampling,
    LaterMessage,
    LaterLocalCall,
}

#[test_case(SearchCollision::SameResponse; "same_response")]
#[test_case(SearchCollision::NextSampling; "next_sampling_same_turn")]
#[test_case(SearchCollision::LaterMessage; "later_non_web_item")]
#[test_case(SearchCollision::LaterLocalCall; "later_local_call_identity")]
#[tokio::test]
async fn grok_public_search_activity_retained_id_cannot_be_rebound(
    collision: SearchCollision,
) -> Result<()> {
    let mut fixture = Fixture::start(/*retries*/ 0, /*idle_timeout_ms*/ 120_000).await?;
    let original_turn_id = fixture.turn_id.clone();
    let request = timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("first request")?;
    let mut seen = Observed::default();
    fixture
        .server
        .send(/*request*/ 0, indexed_web(/*index*/ 0, "first"))
        .await?;
    while seen.canonical_searches.is_empty() {
        seen.until(&mut fixture.app, "item/completed").await?;
    }
    let first_canonical = seen.canonical_searches[0].clone();
    let (stream, index) = if matches!(collision, SearchCollision::NextSampling) {
        fixture
            .server
            .send(
                /*request*/ 0,
                vec![json!({"type":"response.completed",
            "response":{"id":"first-sampling","end_turn":false}})],
            )
            .await?;
        let followup = timeout(WAIT, fixture.server.requests.recv())
            .await?
            .context("same-turn followup")?;
        assert_eq!(
            followup["input"]
                .as_array()
                .context("same-turn follow-up input array")?
                .iter()
                .filter(|item| item["type"] == "web_search_call")
                .cloned()
                .collect::<Vec<_>>(),
            vec![
                json!({"type":"web_search_call","id":"web-1","status":"completed","action":{"type":"search","query":"first"}})
            ]
        );
        (1, 0)
    } else {
        (0, 1)
    };
    let frames = match collision {
        SearchCollision::SameResponse | SearchCollision::NextSampling => {
            indexed_web(index, "second")
        }
        SearchCollision::LaterMessage => {
            let item = json!({"type":"message","id":"web-1","role":"assistant",
                "content":[{"type":"output_text","text":"second"}]});
            vec![
                json!({"type":"response.output_item.added","output_index":index,"item":item}),
                json!({"type":"response.output_item.done","output_index":index,"item":item}),
            ]
        }
        SearchCollision::LaterLocalCall => {
            let name = codex_tools::flat_wire_name(
                "function",
                &codex_tools::ToolName::plain("update_plan"),
            );
            assert!(
                request["tools"]
                    .as_array()
                    .context("advertised tool array")?
                    .iter()
                    .any(|tool| tool["name"] == name)
            );
            let item = json!({"type":"function_call","id":"local-raw","call_id":"web-1","name":name,
                "arguments":json!({"plan":[{"step":"must not replace retained search","status":"in_progress"}]}).to_string()});
            vec![
                json!({"type":"response.output_item.added","output_index":index,"item":item}),
                json!({"type":"response.output_item.done","output_index":index,"item":item}),
            ]
        }
    };
    fixture.server.send(stream, frames).await?;
    let completed: TurnCompletedNotification =
        serde_json::from_value(seen.until(&mut fixture.app, "turn/completed").await?)?;
    assert_eq!(completed.thread_id, fixture.thread_id);
    assert_eq!(completed.turn.id, original_turn_id);
    assert_eq!(completed.turn.status, TurnStatus::Failed);
    // Failed-turn notifications omit items; read/replay below proves retention.
    assert_eq!(completed.turn.items_view, TurnItemsView::NotLoaded);
    assert_eq!(completed.turn.items, Vec::<ThreadItem>::new());
    let reason = match collision {
        SearchCollision::SameResponse | SearchCollision::NextSampling => {
            "search item ID is already used in this turn"
        }
        SearchCollision::LaterMessage | SearchCollision::LaterLocalCall => {
            "retained search item ID cannot be rebound in this turn"
        }
    };
    assert_eq!(
        completed.turn.error,
        Some(TurnError {
            misalignment: None,
            message: format!("stream disconnected before completion: {reason}"),
            codex_error_info: Some(CodexErrorInfo::Other),
            additional_details: None,
        })
    );

    assert_eq!(seen.canonical_searches, vec![first_canonical.clone()]);
    let warm = read_thread(&mut fixture.app, &fixture.thread_id).await?;
    assert_first_search_preserved(&warm, &original_turn_id, &first_canonical)?;

    // A real subsequent request must replay only the first retained result.
    fixture.start_turn().await?;
    let followup = timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("post-failure followup")?;
    assert_eq!(
        followup["input"]
            .as_array()
            .context("follow-up input array")?
            .iter()
            .filter(|item| item["type"] == "web_search_call")
            .cloned()
            .collect::<Vec<_>>(),
        vec![
            json!({"type":"web_search_call","id":"web-1","status":"completed","action":{"type":"search","query":"first"}})
        ]
    );
    let mut added = responses::ev_message_item_added("followup", "");
    added["output_index"] = json!(0);
    let mut done = responses::ev_assistant_message("followup", "done");
    done["output_index"] = json!(0);
    fixture
        .server
        .send(
            stream + 1,
            vec![added, done, responses::ev_completed("followup")],
        )
        .await?;
    seen.until(&mut fixture.app, "turn/completed").await?;
    drop(fixture.app);
    let mut cold = TestAppServer::builder()
        .with_codex_home(fixture.home.path())
        .build_initialized_with_timeout(WAIT)
        .await?;
    let read = read_thread(&mut cold, &fixture.thread_id).await?;
    assert_first_search_preserved(&read, &original_turn_id, &first_canonical)?;
    Ok(())
}

#[tokio::test]
async fn grok_public_retired_x_fails_without_public_search_or_local_tool_items() -> Result<()> {
    let mut fixture = Fixture::start(/*retries*/ 0, /*idle_timeout_ms*/ 120_000).await?;
    let request = timeout(WAIT, fixture.server.requests.recv())
        .await?
        .context("request")?;
    assert!(
        request["tools"]
            .as_array()
            .context("tools")?
            .iter()
            .all(|tool| tool["type"] != "x_search")
    );
    let item = json!({"type":"custom_tool_call", "id":"retired-x", "call_id":"call-x",
        "name":"x_keyword_search", "status":"in_progress", "input":"{}"});
    fixture
        .server
        .send(
            /*request*/ 0,
            vec![
                responses::ev_response_created("retired-x"),
                json!({"type":"response.output_item.added", "output_index":0, "item":item}),
            ],
        )
        .await?;
    let mut seen = Observed::default();
    let completed: TurnCompletedNotification =
        serde_json::from_value(seen.until(&mut fixture.app, "turn/completed").await?)?;
    assert_eq!(completed.turn.status, TurnStatus::Failed);
    assert!(
        completed
            .turn
            .error
            .context("explicit retired X failure")?
            .message
            .contains("Hosted X Search is retired")
    );
    assert!(seen.canonical_searches.is_empty());
    let read = read_thread(&mut fixture.app, &fixture.thread_id).await?;
    assert!(
        read.thread
            .turns
            .iter()
            .flat_map(|turn| &turn.items)
            .all(|item| !matches!(
                &item.payload,
                ThreadItemPayload::DynamicToolCall { .. }
                    | ThreadItemPayload::CommandExecution { .. }
                    | ThreadItemPayload::WebSearch(_)
            ))
    );
    Ok(())
}

#[tokio::test]
async fn grok_public_search_activity_new_turn_may_reuse_a_retained_provider_id() -> Result<()> {
    let mut fixture = Fixture::start(/*retries*/ 0, /*idle_timeout_ms*/ 120_000).await?;
    let mut seen = Observed::default();
    let mut turns = Vec::new();
    for (request, query) in ["first", "second"].into_iter().enumerate() {
        if request > 0 {
            fixture.start_turn().await?;
        }
        turns.push(fixture.turn_id.clone());
        let mut frames = indexed_web(/*index*/ 0, query);
        frames.push(responses::ev_completed(query));
        fixture.server.send(request, frames).await?;
        let completed: TurnCompletedNotification =
            serde_json::from_value(seen.until(&mut fixture.app, "turn/completed").await?)?;
        assert_eq!(completed.turn.status, TurnStatus::Completed);
    }
    assert_eq!(
        seen.canonical_searches
            .iter()
            .map(|item| item["query"].as_str().context("canonical search query"))
            .collect::<Result<Vec<_>>>()?,
        vec!["first", "second"]
    );
    let read = read_thread(&mut fixture.app, &fixture.thread_id).await?;
    assert_first_search_preserved(&read, &turns[0], &seen.canonical_searches[0])?;
    assert_eq!(read.thread.turns.iter().find(|turn| turn.id == turns[1]).context("second turn retained history")?.items.iter()
        .filter(|item| matches!(&item.payload, ThreadItemPayload::WebSearch(search) if search.id == "web-1" && search.query == "second")).count(), 1);
    Ok(())
}

#[tokio::test]
async fn grok_public_search_activity_multiple_interleaved_searches_keep_their_identity()
-> Result<()> {
    let mut fixture = Fixture::start(/*retries*/ 0, /*idle_timeout_ms*/ 120_000).await?;
    let mut seen = Observed::default();
    fixture.server.send(/*request*/ 0, prefix()).await?;
    let mut second = web("in_progress");
    second["id"] = json!("web-2");
    fixture
        .server
        .send(
            /*request*/ 0,
            vec![json!({"type":"response.output_item.added","output_index":2,"item":second})],
        )
        .await?;
    second["status"] = json!("completed");
    fixture
        .server
        .send(
            /*request*/ 0,
            vec![json!({"type":"response.output_item.done","output_index":2,"item":second})],
        )
        .await?;
    fixture.server.send(/*request*/ 0, settlement()).await?;
    assert!(seen.canonical_searches.is_empty());
    fixture.server.send(/*request*/ 0, suffix()).await?;
    seen.until(&mut fixture.app, "turn/completed").await?;
    assert_eq!(seen.text, "AB");
    assert_eq!(
        seen.canonical_searches
            .iter()
            .map(|item| item["id"].as_str().context("canonical search item ID"))
            .collect::<Result<Vec<_>>>()?,
        vec!["web-1", "web-2"]
    );
    Ok(())
}
