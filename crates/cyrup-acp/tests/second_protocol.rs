//! Protocol v2 on the wire, in what the protocol's own test kit cannot make happen: questions,
//! subagents, and a client that comes back in the middle of the work.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};

use cyrup_core::{
    AssistantMessage, CancelToken, Content, ExtensionId, StopReason, Tool, ToolCallId, ToolError,
    ToolResult, ToolUpdate, ToolUpdateSink,
};
use cyrup_ext::{
    ChildAgent, ChildAgentEnd, ChildAgentEvent, DialogOptions, ExtError, HookOutcome, HostCtx,
    HostEvent, HostServices, InitApi, NativeExtension,
};
use cyrup_provider::faux::{FauxProvider, faux_assistant_message, faux_text, faux_tool_call};
use serde_json::{Value, json};
use support::{Harness, dump, in_local_set, index_of_response, is_response_to, updates_of};
use tokio::sync::Notify;

/// What the tools of a test need: the host, and the word to go on.
#[derive(Clone, Default)]
struct Helpers {
    services: Arc<Mutex<Option<Arc<dyn HostServices>>>>,
    go_on: Arc<Notify>,
}

#[async_trait::async_trait]
impl NativeExtension for Helpers {
    fn id(&self) -> ExtensionId {
        ExtensionId::from("helpers")
    }
    async fn init(&self, api: &mut InitApi) -> Result<(), ExtError> {
        for name in ["ask", "delegate", "wait"] {
            let parameters = json!({"type": "object"});
            api.register_tool(Arc::new(Helper(name, self.clone(), parameters)));
        }
        Ok(())
    }
    fn set_host_services(&self, services: Arc<dyn HostServices>) {
        *self.services.lock().unwrap() = Some(services);
    }
    async fn on_event(&self, _event: &HostEvent, _ctx: &HostCtx) -> HookOutcome {
        HookOutcome::Noop
    }
}

struct Helper(&'static str, Helpers, Value);

#[async_trait::async_trait]
impl Tool for Helper {
    fn name(&self) -> &str {
        self.0
    }
    fn parameters(&self) -> &Value {
        &self.2
    }
    async fn execute(
        &self,
        call_id: ToolCallId,
        _params: Value,
        cancel: CancelToken,
        mut on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let services = self.1.services.lock().unwrap().clone().unwrap();
        let text = match self.0 {
            "ask" => {
                let ask =
                    move || services.confirm("Go on?", "It is safe.", &DialogOptions::default());
                let answer = tokio::task::spawn_blocking(ask).await.unwrap();
                format!("answer: {answer}")
            }
            "delegate" => {
                let sink = services.child_agents().unwrap();
                let id = "child";
                sink.send(ChildAgentEvent::Started(ChildAgent {
                    id: id.into(),
                    agent: "scout".into(),
                    task: "Look around.".into(),
                    cwd: std::env::temp_dir(),
                    tool_call: call_id.to_string(),
                    stop: cancel.child_token(),
                }))
                .unwrap();
                let line = |line: Value| {
                    let (id, line) = (id.into(), line.to_string());
                    sink.send(ChildAgentEvent::Line { id, line }).unwrap();
                };
                line(json!({"type": "session", "id": "own"}));
                line(json!({"type": "message_update",
                    "assistantMessageEvent": {"type": "text_delta", "delta": "Nothing here."}}));
                let (id, end) = (id.into(), ChildAgentEnd::Done);
                sink.send(ChildAgentEvent::Ended { id, end }).unwrap();
                "one report".to_owned()
            }
            _ => {
                on_update(ToolUpdate {
                    content: vec![Content::text("half done")],
                    ..ToolUpdate::default()
                });
                self.1.go_on.notified().await;
                "all done".to_owned()
            }
        };
        Ok(ToolResult {
            content: vec![Content::text(text)],
            ..ToolResult::default()
        })
    }
}

fn calls(tool: &str) -> Vec<AssistantMessage> {
    let call = faux_tool_call(tool, json!({}));
    let before = faux_text("Let me see.");
    vec![
        faux_assistant_message(vec![before, call], StopReason::ToolUse),
        faux_assistant_message(vec![faux_text("done")], StopReason::Stop),
    ]
}

/// A client of protocol v2, and its first session.
async fn start(responses: Vec<AssistantMessage>) -> (Harness, Helpers, String) {
    let helpers = Helpers::default();
    let extension = Some(Arc::new(helpers.clone()) as Arc<dyn NativeExtension>);
    let mut h = Harness::start_extended(FauxProvider::new(), responses, extension).await;
    let hello = json!({"protocolVersion": 2, "info": {"name": "test", "version": "1"},
        "capabilities": {"elicitation": {"form": {}}}});
    let id = h.client.request("initialize", hello).await;
    let answer = h.client.response_to(id).await;
    assert_eq!(answer["result"]["protocolVersion"], 2, "{answer}");
    let chat = open(&mut h).await;
    (h, helpers, chat)
}

async fn open(h: &mut Harness) -> String {
    let id = h
        .client
        .request("session/new", json!({"cwd": h.cwd.path()}))
        .await;
    let answer = h.client.response_to(id).await;
    let chat = answer["result"]["sessionId"].as_str();
    let chat = chat.unwrap_or_else(|| panic!("{answer}")).to_owned();
    h.client.drain_until(|v| is_idle(v, &chat)).await;
    chat
}

async fn prompt(h: &mut Harness, chat: &str) -> i64 {
    let prompt = json!([{"type": "text", "text": "go"}]);
    let params = json!({"sessionId": chat, "prompt": prompt});
    h.client.request("session/prompt", params).await
}

fn is_idle(frame: &Value, chat: &str) -> bool {
    let params = &frame["params"];
    params["sessionId"] == chat && params["update"]["state"] == "idle"
}

fn states<'a>(frames: &'a [Value], chat: &str) -> Vec<&'a str> {
    let all = updates_of(frames, "state_update");
    let own = all.iter().filter(|v| v["params"]["sessionId"] == chat);
    own.filter_map(|v| v["params"]["update"]["state"].as_str())
        .collect()
}

async fn reply(h: &mut Harness, question: &Value, result: Value) {
    let answer = json!({"jsonrpc": "2.0", "id": question["id"], "result": result});
    h.client.send_frame(&answer).await;
}

fn is_question(frame: &Value) -> bool {
    matches!(
        frame["method"].as_str(),
        Some("session/request_permission" | "elicitation/create")
    )
}

#[test]
fn a_question_makes_the_session_wait_for_the_person() {
    in_local_set(|| async {
        let (mut h, _, chat) = start(calls("ask")).await;
        let id = prompt(&mut h, &chat).await;
        let mut frames = h.client.drain_until(is_question).await;
        let question = frames.last().unwrap().clone();
        assert!(is_question(&question), "{}", dump(&frames));
        // The prompt was answered when it was taken in, long before its work is done.
        let answer = &frames[index_of_response(&frames, id)];
        let said = updates_of(&frames, "user_message");
        assert_eq!(
            answer["result"]["messageId"],
            said[0]["params"]["update"]["messageId"]
        );

        let yes = match question["method"].as_str() {
            Some("session/request_permission") => {
                let option = &question["params"]["options"][0]["optionId"];
                json!({"outcome": {"outcome": "selected", "optionId": option}})
            }
            _ => json!({"action": "accept", "content": {}}),
        };
        reply(&mut h, &question, yes).await;
        frames.extend(h.client.drain_until(|v| is_idle(v, &chat)).await);
        assert_eq!(
            states(&frames, &chat),
            ["running", "requires_action", "running", "idle"]
        );
        let end = &frames.last().unwrap()["params"]["update"];
        assert_eq!(end["stopReason"], "end_turn", "{end}");
    });
}

#[test]
fn closing_a_session_takes_its_question_back() {
    in_local_set(|| async {
        let (mut h, _, chat) = start(calls("ask")).await;
        prompt(&mut h, &chat).await;
        let frames = h.client.drain_until(is_question).await;
        let question = frames.last().unwrap()["id"].clone();
        let close = json!({"sessionId": chat});
        let id = h.client.request("session/close", close).await;
        let frames = h
            .client
            .drain_until(|v| v["method"] == "$/cancel_request")
            .await;
        let taken_back = frames.last().unwrap();
        assert_eq!(taken_back["params"]["requestId"], question, "{taken_back}");
        let answer = json!({"jsonrpc": "2.0", "id": question,
            "error": {"code": -32800, "message": "Request cancelled"}});
        h.client.send_frame(&answer).await;
        let frames = h.client.drain_until(|v| is_response_to(v, id)).await;
        let end = frames.iter().find(|v| is_idle(v, &chat)).unwrap();
        assert_eq!(end["params"]["update"]["stopReason"], "cancelled");
        assert_eq!(frames.last().unwrap()["result"], json!({}));
    });
}

#[test]
fn a_subagent_is_a_session_of_its_own() {
    in_local_set(|| async {
        let (mut h, _, chat) = start(calls("delegate")).await;
        prompt(&mut h, &chat).await;
        let frames = h.client.drain_until(|v| is_idle(v, &chat)).await;

        // First its parent tells of it, and then it speaks.
        let own = |v: &&Value| v["params"]["sessionId"] == "child";
        let place = |what: &dyn Fn(&&Value) -> bool| {
            let found = frames.iter().position(|v| what(&v));
            found.unwrap_or_else(|| panic!("missing in\n{}", dump(&frames)))
        };
        let told = place(&|v| v["params"]["update"]["sessionUpdate"] == "subagent_update");
        assert!(told < place(&own), "{}", dump(&frames));
        assert_eq!(frames[told]["params"]["sessionId"], chat);
        assert_eq!(states(&frames, "child"), ["running", "idle"]);

        // What it is asked comes from its parent, and not from the person.
        let task = updates_of(&frames, "session_message");
        let task = &task[0]["params"];
        assert_eq!(task["sessionId"], "child");
        assert_eq!(task["update"]["senderSessionId"], chat);
        let asked = updates_of(&frames, "user_message");
        assert!(asked.iter().all(|v| !own(v)), "{}", dump(&frames));

        let id = prompt(&mut h, "child").await;
        let answer = h.client.response_to(id).await;
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
    });
}

#[test]
fn a_client_that_comes_back_during_the_work_gets_all_of_it_once() {
    in_local_set(|| async {
        let (mut h, helpers, chat) = start(calls("wait")).await;
        prompt(&mut h, &chat).await;
        let is_half_done = |v: &Value| v.to_string().contains("half done");
        h.client.drain_until(is_half_done).await;

        let params =
            json!({"sessionId": chat, "cwd": h.cwd.path(), "replayFrom": {"type": "start"}});
        let id = h.client.request("session/resume", params).await;
        let mut frames = h.client.drain_until(|v| is_response_to(v, id)).await;
        assert!(is_response_to(frames.last().unwrap(), id));
        let end = support::index_of_update(&frames, "replay_complete");
        let words = |frames: &[Value], text: &str| {
            let of = |v: &&Value| v["params"]["update"].to_string().contains(text);
            frames.iter().filter(of).count()
        };
        assert_eq!(words(&frames[..end], "Let me see."), 1, "{}", dump(&frames));
        assert_eq!(states(&frames, &chat), ["running"], "{}", dump(&frames));

        helpers.go_on.notify_one();
        frames.extend(h.client.drain_until(|v| is_idle(v, &chat)).await);
        assert_eq!(words(&frames, "Let me see."), 1, "{}", dump(&frames));
        let last = updates_of(&frames, "tool_call_update");
        let last = &last.last().unwrap()["params"]["update"];
        assert_eq!(last["status"], "completed", "{last}");
        assert_eq!(h.host.builds(), 1, "the work goes on in the same session");
    });
}

#[test]
fn a_session_without_messages_is_still_there_after_another_one() {
    in_local_set(|| async {
        let (mut h, _, first) = start(vec![faux_assistant_message(
            vec![faux_text("hello")],
            StopReason::Stop,
        )])
        .await;
        open(&mut h).await;
        let id = prompt(&mut h, &first).await;
        let frames = h.client.drain_until(|v| is_idle(v, &first)).await;
        let answer = &frames[index_of_response(&frames, id)];
        assert!(answer["result"]["messageId"].is_string(), "{answer}");
        let end = &frames.last().unwrap()["params"]["update"];
        assert_eq!(end["stopReason"], "end_turn", "{}", dump(&frames));
    });
}

#[test]
fn a_mistake_at_the_start_does_not_choose_the_version() {
    in_local_set(|| async {
        let mut h = Harness::start(Vec::new()).await;
        let early = h.client.request("session/list", json!({})).await;
        let answer = h.client.response_to(early).await;
        assert_eq!(answer["error"]["code"], -32600, "{answer}");
        let too_old = h
            .client
            .request("initialize", json!({"protocolVersion": 0}))
            .await;
        let answer = h.client.response_to(too_old).await;
        assert_eq!(answer["error"]["code"], -32022, "{answer}");
        assert_eq!(
            answer["error"]["data"],
            json!({"requested": 0, "supported": [1, 2]})
        );
        let none = h.client.request("initialize", json!({})).await;
        let answer = h.client.response_to(none).await;
        assert_eq!(answer["error"]["code"], -32602, "{answer}");

        let info = json!({"name": "test", "version": "1"});
        let hello = json!({"protocolVersion": 2, "info": info, "capabilities": {}});
        let id = h.client.request("initialize", hello).await;
        let answer = h.client.response_to(id).await;
        assert_eq!(answer["result"]["protocolVersion"], 2, "{answer}");
    });
}
