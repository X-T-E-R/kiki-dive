//! How a Chat run ends: failures, stops and delivery problems must account for every
//! request the user already sent, and a run must not hold the desktop it never used.
//!
//! Runs against an in-process daemon (`FakeDesktop` + `NoopOverlay`) and a loopback model.

mod support;

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use divekit_contract::{ClientIdentity, GrantOwner, InputDomain};
use kiki_dive_runtime::config::AppConfig as DeskAppConfig;
use divekit_desktop::desktop::{DesktopBackend, FakeDesktop};
use kiki_dive_runtime::telemetry::JsonlLedger;
use kiki_dive_cli::brain_run::{
    BrainConfig, BrainRunOutcome, BrainRunResult, ChatFollowUpRequest, ChatSessionHooks, ChatToolOutcome,
    ChatTurnEvent, InputSource, execute_prompt_with_telemetry,
};
use kiki_dive_cli::e1_client::E1Client;
use serde_json::json;
use support::{FormBDaemon, HttpFixture, MockHttpResponse, non_blank_frame};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

type Reply = oneshot::Receiver<Result<BrainRunResult, String>>;

fn local_config(endpoint: &str) -> DeskAppConfig {
    DeskAppConfig::from_toml_str(&format!(
        r#"version = 1
local_only = true

[providers.local]
kind = "openai-compat"
model = "deepseek-chat"
endpoint = "{endpoint}/v1"

[routing]
speech = "disabled"
brain = "local"
decide = "local"
motor = "direct"
verify = "os"

[chat.post_action]
mode = "adaptive"
stable_ms = 20
nochange_ms = 40
max_wait_ms = 80
sample_ms = 10
"#
    ))
    .expect("parse local config")
}

fn answer(content: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-answer",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 80, "completion_tokens": 4, "total_tokens": 84}
        }),
    )
}

fn type_a_call() -> MockHttpResponse {
    tool_call("desktop_act", r#"{"steps":[{"op":"type","text":"A"}]}"#)
}

fn tool_call(name: &str, arguments: &str) -> MockHttpResponse {
    MockHttpResponse::json(
        200,
        json!({
            "id": "chatcmpl-act",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": arguments
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 80, "completion_tokens": 4, "total_tokens": 84}
        }),
    )
}

fn unauthorized() -> MockHttpResponse {
    MockHttpResponse::json(401, json!({"error": {"message": "bad key"}}))
}

struct Harness {
    selection: BrainConfig,
    daemon: FormBDaemon,
    ledger: JsonlLedger,
    run_dir: tempfile::TempDir,
}

impl Harness {
    async fn start(endpoint: &str) -> Self {
        Self::start_with(&local_config(endpoint)).await
    }

    async fn start_with(app: &DeskAppConfig) -> Self {
        let desktop = Arc::new(FakeDesktop::new());
        desktop.set_frame(non_blank_frame()).expect("seed frame");
        let daemon = FormBDaemon::start(app, desktop as Arc<dyn DesktopBackend>).await;
        let run_dir = tempfile::tempdir().expect("run dir");
        Self {
            selection: BrainConfig::from_app(app).expect("BrainConfig"),
            daemon,
            ledger: JsonlLedger::new(run_dir.path().join("ledger")).expect("ledger"),
            run_dir,
        }
    }

    async fn run(
        &self,
        prompt: &str,
        hooks: ChatSessionHooks,
    ) -> Result<BrainRunOutcome, kiki_dive_cli::error::Error> {
        tokio::time::timeout(
            Duration::from_secs(20),
            execute_prompt_with_telemetry(
                prompt,
                &self.selection,
                &self.daemon.endpoint,
                &self.ledger,
                self.run_dir.path(),
                None,
                hooks,
            ),
        )
        .await
        .expect("run must finish")
    }
}

fn session_hooks(
    session_id: Uuid,
    rx: Option<mpsc::UnboundedReceiver<ChatFollowUpRequest>>,
) -> ChatSessionHooks {
    ChatSessionHooks {
        session_id: Some(session_id),
        followup_rx: rx,
        ..ChatSessionHooks::default()
    }
}

fn chat_journals(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("read run dir")
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .filter(|name| name.starts_with("brain-session-"))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acknowledged_steer_survives_a_failed_turn_and_reaches_the_next_prompt() {
    let (tx, rx) = mpsc::unbounded_channel();
    let calls = Arc::new(AtomicUsize::new(0));
    let ack = Arc::new(Mutex::new(None));
    let ack_in_http = Arc::clone(&ack);
    let model = HttpFixture::start(move |_request| {
        if calls.fetch_add(1, Ordering::SeqCst) > 0 {
            return answer("好的。");
        }
        let (reply, on_reply) = oneshot::channel();
        tx.send(ChatFollowUpRequest::steer(
            "顺便把标题改成周报",
            InputSource::VoiceAsr,
            reply,
        ))
        .ok()
        .expect("steer accepted");
        *ack_in_http.lock().unwrap() = Some(on_reply.blocking_recv());
        unauthorized()
    });
    let harness = Harness::start(&model.base_url).await;
    let session_id = Uuid::new_v4();

    let error = harness
        .run("打开文档", session_hooks(session_id, Some(rx)))
        .await
        .expect_err("401 fails the turn");
    let acknowledged = ack.lock().unwrap().take().expect("steer sent");
    assert!(
        acknowledged.expect("reply channel").is_ok(),
        "precondition: the steer was answered as queued"
    );
    assert!(
        error.to_string().contains("顺便把标题改成周报"),
        "the failure must name the message that was not handled: {error}"
    );

    harness
        .run("再试一次", session_hooks(session_id, None))
        .await
        .expect("second turn");
    let second = model.requests().last().unwrap().body.clone();
    assert!(second.contains("顺便把标题改成周报"), "{second}");
    assert!(second.contains("再试一次"));

    harness
        .run("第三句", session_hooks(session_id, None))
        .await
        .expect("third turn");
    let third = model.requests().last().unwrap().body.clone();
    assert!(
        !third.contains("顺便把标题改成周报"),
        "a delivered message must not be repeated: {third}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_follow_up_is_answered_with_the_failure_instead_of_silence() {
    let (tx, rx) = mpsc::unbounded_channel();
    let pending: Arc<Mutex<Option<Reply>>> = Arc::new(Mutex::new(None));
    let pending_in_http = Arc::clone(&pending);
    let model = HttpFixture::start(move |_request| {
        let (reply, on_reply) = oneshot::channel();
        tx.send(ChatFollowUpRequest::text("然后再保存", reply))
            .ok()
            .expect("follow-up accepted");
        *pending_in_http.lock().unwrap() = Some(on_reply);
        std::thread::sleep(Duration::from_millis(40));
        unauthorized()
    });
    let harness = Harness::start(&model.base_url).await;

    harness
        .run("打开文档", session_hooks(Uuid::new_v4(), Some(rx)))
        .await
        .expect_err("401 fails the turn");
    let reply = pending.lock().unwrap().take().expect("follow-up sent");
    let message = reply
        .await
        .expect("a queued follow-up must get an answer")
        .expect_err("it was not run");
    assert!(message.contains("没有处理"), "{message}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn saying_stop_ends_the_run_as_stopped_not_failed() {
    let (tx, rx) = mpsc::unbounded_channel();
    let model = HttpFixture::start(move |_request| {
        let (reply, on_reply) = oneshot::channel();
        tx.send(ChatFollowUpRequest::steer("停", InputSource::Text, reply))
            .ok()
            .expect("stop accepted");
        let _ = on_reply.blocking_recv();
        std::thread::sleep(Duration::from_millis(60));
        answer("来不及说完")
    });
    let harness = Harness::start(&model.base_url).await;

    let outcome = harness
        .run("慢慢做", session_hooks(Uuid::new_v4(), Some(rx)))
        .await
        .expect("stopping on request is not a failure");
    assert!(outcome.result.stopped);
    assert!(!outcome.result.completed);
    assert_eq!(outcome.result.summary, "已停止。");
    assert_eq!(serde_json::to_value(&outcome.result).unwrap()["stopped"], true);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_answer_ignores_a_busy_desktop_and_actions_give_the_desktop_back() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |_request| {
        match calls.fetch_add(1, Ordering::SeqCst) {
            0 => answer("等于四。"),
            1 => type_a_call(),
            _ => answer("输入好了。"),
        }
    });
    let harness = Harness::start(&model.base_url).await;
    let other = E1Client::new(harness.daemon.endpoint.clone());
    let acquire = || {
        other.acquire_lease(
            ClientIdentity::new("someone-else", GrantOwner::Cli, None),
            InputDomain::local_desktop(),
            None,
        )
    };

    let held = acquire().await.expect("occupy the desktop");
    let outcome = harness
        .run("二加二等于几？", ChatSessionHooks::default())
        .await
        .expect("a question needs no desktop");
    assert_eq!(outcome.result.summary, "等于四。");
    other.release_lease(&held).await.expect("free the desktop");

    harness
        .run("打一个字母", ChatSessionHooks::default())
        .await
        .expect("typing turn");
    acquire()
        .await
        .expect("the desktop must be free again after the run");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_hears_what_a_turn_says_and_does() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |_request| match calls.fetch_add(1, Ordering::SeqCst) {
        0 => {
            let mut call = tool_call("list_directory", r#"{"path":"nowhere"}"#);
            call.body = call.body.replace("call_1", "call_0");
            call
        }
        1 => type_a_call(),
        _ => {
            let piece = |delta: serde_json::Value, end: Option<&str>| {
                let choice = json!({"index": 0, "delta": delta, "finish_reason": end});
                format!("data: {}\n\n", json!({"id": "s", "choices": [choice]}))
            };
            let body = [
                piece(json!({"role": "assistant", "content": "输入"}), None),
                piece(json!({"content": "好了"}), None),
                piece(json!({"content": "。"}), Some("stop")),
                "data: [DONE]\n\n".to_owned(),
            ];
            MockHttpResponse::raw(200, "text/event-stream", body.concat())
        }
    });
    let harness = Harness::start(&model.base_url).await;
    let heard = Arc::new(Mutex::new(Vec::new()));
    let hearing = Arc::clone(&heard);

    let outcome = harness
        .run(
            "打一个字母",
            ChatSessionHooks {
                on_turn_event: Some(Arc::new(move |event| hearing.lock().unwrap().push(event))),
                ..ChatSessionHooks::default()
            },
        )
        .await
        .expect("turn");
    assert_eq!(outcome.result.summary, "输入好了。");

    let mut tools = Vec::new();
    let mut said = String::new();
    for event in heard.lock().unwrap().drain(..) {
        match event {
            ChatTurnEvent::Text { delta, begins } => {
                assert_eq!(begins, said.is_empty());
                said.push_str(&delta);
            }
            ChatTurnEvent::ToolStarted { id, name, .. } => tools.push((id, name, None)),
            ChatTurnEvent::ToolFinished { id, outcome, .. } => {
                assert!(said.is_empty(), "the answer comes after the tools");
                let tool = tools.last_mut().expect("it was started");
                assert_eq!(tool.0, id, "one after the other");
                tool.2 = Some(outcome);
            }
        }
    }
    assert_eq!(said, "输入好了。");
    assert_ne!(tools[0].0, tools[1].0);
    let went: Vec<_> = tools
        .iter()
        .map(|(_, name, outcome)| (name.as_str(), *outcome))
        .collect();
    assert_eq!(
        went,
        [
            ("list_directory", Some(ChatToolOutcome::Failed)),
            ("desktop_act", Some(ChatToolOutcome::Succeeded)),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_first_turn_leaves_no_orphan_journal() {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = HttpFixture::start(move |_request| {
        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
            unauthorized()
        } else {
            answer("好的。")
        }
    });
    let harness = Harness::start(&model.base_url).await;

    harness
        .run("打开文档", ChatSessionHooks::default())
        .await
        .expect_err("401 fails the turn");
    assert_eq!(chat_journals(harness.run_dir.path()), Vec::<String>::new());

    harness
        .run("再试一次", ChatSessionHooks::default())
        .await
        .expect("second turn");
    assert_eq!(
        chat_journals(harness.run_dir.path())
            .iter()
            .filter(|name| name.ends_with(".jsonl"))
            .count(),
        1,
        "a successful turn keeps its journal"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undeliverable_answer_is_still_returned_with_a_warning() {
    let stop = Arc::new(Mutex::new(None::<tokio_util::sync::CancellationToken>));
    let stop_in_http = Arc::clone(&stop);
    let model = HttpFixture::start(move |_request| {
        if let Some(token) = stop_in_http.lock().unwrap().take() {
            token.cancel();
        }
        std::thread::sleep(Duration::from_millis(150));
        answer("答案是四。")
    });
    let harness = Harness::start(&model.base_url).await;
    *stop.lock().unwrap() = Some(harness.daemon.stop_token());

    let outcome = harness
        .run("二加二等于几？", ChatSessionHooks::default())
        .await
        .expect("the answer exists, so the turn succeeded");
    assert!(outcome.result.completed);
    assert_eq!(outcome.result.summary, "答案是四。");
    assert_eq!(outcome.result.warnings.len(), 1, "{:?}", outcome.result.warnings);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_model_reads_the_screen_for_the_chat_model() {
    let model = HttpFixture::start(move |request| {
        if request.path.starts_with("/helper/") {
            answer("合计 42 元")
        } else if request.body.contains("合计 42 元") {
            answer("合计是 42 元。")
        } else {
            tool_call("read_screen", r#"{"mode":"text","question":"合计多少"}"#)
        }
    });
    let mut app = local_config(&model.base_url);
    app.providers.get_mut("local").expect("chat model").vision = Some(false);
    let mut reader = app.providers["local"].clone();
    reader.endpoint = Some(format!("{}/helper/v1", model.base_url));
    reader.vision = Some(true);
    app.providers.insert("reader".into(), reader);
    app.assist.ocr = Some("reader".into());
    let harness = Harness::start_with(&app).await;

    let outcome = harness
        .run("屏幕上的合计是多少？", ChatSessionHooks::default())
        .await
        .expect("answered");
    assert_eq!(outcome.result.summary, "合计是 42 元。");

    let requests = model.requests();
    let helper: Vec<_> = requests
        .iter()
        .filter(|request| request.path.starts_with("/helper/"))
        .collect();
    assert_eq!(helper.len(), 1);
    assert!(helper[0].body.contains("data:image/"), "the helper gets the picture");
    assert!(helper[0].body.contains("合计多少"), "and the question");
    assert!(
        requests
            .iter()
            .filter(|request| !request.path.starts_with("/helper/"))
            .all(|request| !request.body.contains("data:image/")),
        "a chat model that cannot see is never sent one"
    );
    harness.daemon.shutdown().await;
}
