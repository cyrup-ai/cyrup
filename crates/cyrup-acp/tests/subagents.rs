//! What a client gets of the subagents that a tool runs: each as a session of its own, below the
//! chat ([`cyrup_acp::subagents`]). The tool here reports two and runs none, so that the test
//! decides when each does what.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::{Arc, Mutex};

use cyrup_core::{
    CancelToken, Content, ExtensionId, StopReason, Tool, ToolCallId, ToolError, ToolResult,
    ToolUpdate, ToolUpdateSink,
};
use cyrup_ext::{
    ChildAgent, ChildAgentEnd, ChildAgentEvent, ExtError, HookOutcome, HostCtx, HostEvent,
    HostServices, InitApi, NativeExtension,
};
use cyrup_provider::faux::{FauxProvider, faux_assistant_message, faux_text, faux_tool_call};
use serde_json::{Value, json};
use support::{Harness, in_local_set, is_response_to, updates_of};

type Services = Arc<Mutex<Option<Arc<dyn HostServices>>>>;

#[derive(Default)]
struct Delegating(Services);

#[async_trait::async_trait]
impl NativeExtension for Delegating {
    fn id(&self) -> ExtensionId {
        ExtensionId::from("delegating")
    }
    async fn init(&self, api: &mut InitApi) -> Result<(), ExtError> {
        let parameters = json!({"type": "object"});
        api.register_tool(Arc::new(Delegate(Arc::clone(&self.0), parameters)));
        Ok(())
    }
    fn set_host_services(&self, services: Arc<dyn HostServices>) {
        *self.0.lock().unwrap() = Some(services);
    }
    async fn on_event(&self, _event: &HostEvent, _ctx: &HostCtx) -> HookOutcome {
        HookOutcome::Noop
    }
}

struct Delegate(Services, Value);

fn result(text: &str) -> ToolResult {
    ToolResult {
        content: vec![Content::text(text)],
        ..ToolResult::default()
    }
}

#[async_trait::async_trait]
impl Tool for Delegate {
    fn name(&self) -> &str {
        "delegate"
    }
    fn parameters(&self) -> &Value {
        &self.1
    }
    /// Starts two, waits until the first is stopped, and lets the second one finish.
    async fn execute(
        &self,
        call_id: ToolCallId,
        _params: Value,
        cancel: CancelToken,
        mut on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        let sink = self.0.lock().unwrap().clone().unwrap().child_agents();
        let Some(sink) = sink else {
            return Ok(result("nobody looks"));
        };
        let send = |event| sink.send(event).unwrap();
        let line = |id: &str, line: Value| {
            let line = line.to_string();
            send(ChildAgentEvent::Line {
                id: id.into(),
                line,
            });
        };
        let stop = cancel.child_token();
        for (id, stop) in [("one", stop.clone()), ("two", cancel.child_token())] {
            send(ChildAgentEvent::Started(ChildAgent {
                id: id.into(),
                agent: "scout".into(),
                task: format!("\nLook at {id}.\nAll of it."),
                cwd: std::env::temp_dir(),
                tool_call: call_id.to_string(),
                stop,
            }));
            line(id, json!({"type": "session", "id": format!("own-{id}")}));
        }
        line(
            "one",
            json!({"type": "tool_execution_start", "toolCallId": "c1", "toolName": "read", "args": {"path": "a.txt"}}),
        );
        on_update(ToolUpdate {
            content: vec![Content::text("one of two is at work")],
            ..ToolUpdate::default()
        });
        stop.cancelled().await;
        assert!(!cancel.is_cancelled(), "the tool goes on");
        send(ChildAgentEvent::Ended {
            id: "one".into(),
            end: ChildAgentEnd::Stopped,
        });
        line(
            "two",
            json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "Nothing here."}}),
        );
        let usage = json!({"input": 40, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 42,
            "cost": {"input": 0.2, "output": 0.05, "cacheRead": 0, "cacheWrite": 0, "total": 0.25}});
        line(
            "two",
            json!({"type": "message_end", "message": {"role": "assistant", "provider": "faux", "model": "faux-1", "usage": usage}}),
        );
        send(ChildAgentEvent::Ended {
            id: "two".into(),
            end: ChildAgentEnd::Done,
        });
        Ok(result("one report"))
    }
}

async fn start() -> Harness {
    let call = faux_tool_call("delegate", json!({}));
    let responses = vec![
        faux_assistant_message(vec![call], StopReason::ToolUse),
        faux_assistant_message(vec![faux_text("done")], StopReason::Stop),
    ];
    let extension = Arc::new(Delegating::default());
    Harness::start_extended(FauxProvider::new(), responses, Some(extension)).await
}

async fn prompt(h: &mut Harness, session: &str) -> i64 {
    let prompt = json!([{"type": "text", "text": "go"}]);
    let params = json!({"sessionId": session, "prompt": prompt});
    h.client.request("session/prompt", params).await
}

#[test]
fn a_client_sees_each_subagent_and_stops_one_alone() {
    in_local_set(|| async {
        let mut h = start().await;
        let chat = h.open_session_for(json!({"subagents": {}})).await;
        let id = prompt(&mut h, &chat).await;

        let is_step = |v: &Value| {
            v["params"]["sessionId"] == "one" && v["params"]["update"]["toolCallId"] == "c1"
        };
        let mut frames = h.client.drain_until(is_step).await;
        assert!(is_step(frames.last().unwrap()), "{frames:#?}");
        let step = &frames.last().unwrap()["params"]["update"];
        assert_eq!(
            (&step["kind"], &step["status"]),
            (&json!("read"), &json!("in_progress"))
        );

        h.client
            .notify("session/cancel", json!({"sessionId": "one"}))
            .await;
        frames.extend(h.client.drain_until(|v| is_response_to(v, id)).await);
        let last = frames.last().unwrap();
        assert_eq!(last["result"]["stopReason"], "end_turn", "{last}");

        // The tool call, then who it started, then what they do.
        let place = |what: &dyn Fn(&Value) -> bool| {
            let found = frames.iter().position(|v| what(&v["params"]));
            found.unwrap_or_else(|| panic!("missing in {frames:#?}"))
        };
        let call = place(&|p| p["update"]["sessionUpdate"] == "tool_call");
        let told = place(&|p| p["update"]["sessionId"] == "one");
        let linked = place(&|p| p["update"]["content"][0]["sessionId"] == "one");
        let task = place(&|p| p["sessionId"] == "one");
        assert!(call < told && told < linked && linked < task, "{frames:#?}");
        assert_eq!(
            frames[told]["params"],
            json!({"sessionId": chat, "update": {
                "sessionUpdate": "subagent_update", "sessionId": "one", "title": "scout",
                "description": "Look at one.", "cwd": std::env::temp_dir(),
                "capabilities": {"cancel": {}}, "state": {"state": "running"}
            }})
        );

        let ends: Vec<_> = updates_of(&frames, "subagent_update")
            .iter()
            .map(|v| &v["params"]["update"])
            .filter(|update| update["state"]["state"] == "idle")
            .map(|update| (&update["sessionId"], &update["state"]["stopReason"]))
            .collect();
        assert_eq!(
            ends,
            [
                (&json!("one"), &json!("cancelled")),
                (&json!("two"), &json!("end_turn"))
            ]
        );

        // Each change of the call's content keeps both.
        let calls = updates_of(&frames, "tool_call_update");
        let contents = calls.iter().filter(|v| v["params"]["sessionId"] == chat);
        let last = contents
            .filter_map(|v| v["params"]["update"]["content"].as_array())
            .next_back()
            .unwrap();
        assert_eq!(last[0]["content"]["text"], "one report");
        assert_eq!(
            (&last[1]["sessionId"], &last[2]["sessionId"]),
            (&json!("one"), &json!("two"))
        );

        // What one costs is in its own usage and in that of the chat.
        let usage = |session: &str| {
            let all = updates_of(&frames, "usage_update");
            let mut own = all.iter().filter(|v| v["params"]["sessionId"] == session);
            let last = own.next_back().unwrap_or_else(|| panic!("{frames:#?}"));
            last["params"]["update"].clone()
        };
        let two = usage("two");
        assert_eq!(
            (&two["used"], &two["cost"]["amount"]),
            (&json!(42), &json!(0.25))
        );
        assert!(two["size"].as_u64().unwrap() > 0);
        assert!(usage(&chat)["cost"]["amount"].as_f64().unwrap() >= 0.25);

        let said = updates_of(&frames, "agent_message_chunk");
        let said = said.iter().find(|v| v["params"]["sessionId"] == "two");
        assert_eq!(
            said.unwrap()["params"]["update"]["content"]["text"],
            "Nothing here."
        );
    });
}

#[test]
fn a_client_that_does_not_ask_for_subagents_gets_none() {
    in_local_set(|| async {
        let mut h = start().await;
        let chat = h.open_session().await;
        let id = prompt(&mut h, &chat).await;
        let frames = h.client.drain_until(|v| is_response_to(v, id)).await;
        let calls = updates_of(&frames, "tool_call_update");
        let last = calls.last().unwrap();
        assert_eq!(
            last["params"]["update"]["content"][0]["content"]["text"],
            "nobody looks"
        );
        assert!(updates_of(&frames, "subagent_update").is_empty());
    });
}
