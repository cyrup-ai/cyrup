//! A client gives a message to the run that is under way ([`cyrup_acp::setup::STEER_METHOD`]).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::Arc;

use cyrup_core::{
    CancelToken, Content, ExtensionId, StopReason, Tool, ToolCallId, ToolError, ToolResult,
    ToolUpdateSink,
};
use cyrup_ext::{EventKind, ExtError, HookOutcome, HostCtx, HostEvent, InitApi, NativeExtension};
use cyrup_provider::faux::{
    FauxProvider, FauxResponseStep, faux_assistant_message, faux_text, faux_tool_call,
};
use serde_json::{Value, json};
use support::{Harness, in_local_set, is_response_to, updates_of};
use tokio::sync::Notify;

/// Has a tool that works until the test lets it go, and can hold the end of a run as well.
struct Waiting {
    release: Arc<Notify>,
    /// Told when a run has read its queue for the last time. It then waits for the other one.
    at_end: Option<Arc<Notify>>,
}

#[async_trait::async_trait]
impl NativeExtension for Waiting {
    fn id(&self) -> ExtensionId {
        ExtensionId::from("waiting")
    }
    async fn init(&self, api: &mut InitApi) -> Result<(), ExtError> {
        api.subscribe(&[EventKind::AgentEnd]);
        let parameters = json!({"type": "object"});
        api.register_tool(Arc::new(Wait(Arc::clone(&self.release), parameters)));
        Ok(())
    }
    async fn on_event(&self, _event: &HostEvent, _ctx: &HostCtx) -> HookOutcome {
        if let Some(at_end) = &self.at_end {
            at_end.notify_one();
            self.release.notified().await;
        }
        HookOutcome::Noop
    }
}

struct Wait(Arc<Notify>, Value);

#[async_trait::async_trait]
impl Tool for Wait {
    fn name(&self) -> &str {
        "wait"
    }
    fn parameters(&self) -> &Value {
        &self.1
    }
    async fn execute(
        &self,
        _call_id: ToolCallId,
        _params: Value,
        _cancel: CancelToken,
        _on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        self.0.notified().await;
        Ok(ToolResult {
            content: vec![Content::text("waited")],
            ..ToolResult::default()
        })
    }
}

async fn start(release: &Arc<Notify>, at_end: Option<&Arc<Notify>>) -> Harness {
    let first = match at_end {
        Some(_) => faux_assistant_message(vec![faux_text("done")], StopReason::Stop),
        None => {
            faux_assistant_message(vec![faux_tool_call("wait", json!({}))], StopReason::ToolUse)
        }
    };
    let responses = vec![first];
    let extension = Arc::new(Waiting {
        release: Arc::clone(release),
        at_end: at_end.cloned(),
    });
    let faux = FauxProvider::new();
    let h = Harness::start_extended(faux, responses, Some(extension)).await;
    // Says what it was asked last.
    h.faux
        .append_response_steps(vec![FauxResponseStep::factory(|context, _, _, _| {
            let asked = context.messages.iter().rev().find_map(|message| {
                let message = serde_json::to_value(message).unwrap();
                (message["role"] == "user").then(|| message["content"].to_string())
            });
            let said = faux_text(format!("asked: {}", asked.unwrap()));
            faux_assistant_message(vec![said], StopReason::Stop)
        })]);
    h
}

fn text(session: &str, text: &str) -> Value {
    json!({"sessionId": session, "prompt": [{"type": "text", "text": text}]})
}

#[test]
fn a_message_reaches_the_run_that_is_under_way() {
    in_local_set(|| async {
        let release = Arc::new(Notify::new());
        let mut h = start(&release, None).await;
        let chat = h.open_session().await;

        let steer = h.client.request("_session/steering", text(&chat, "early"));
        let steer = steer.await;
        let early = h.client.response_to(steer).await;
        let no_run = json!({"outcome": "promptRequired", "reason": "noRunningTurn"});
        assert_eq!(early["result"], no_run, "{early}");

        let turn = h.client.request("session/prompt", text(&chat, "go")).await;
        let works = |v: &Value| v["params"]["update"]["sessionUpdate"] == "tool_call";
        h.client.drain_until(works).await;

        for (params, why) in [
            (json!({"sessionId": chat, "prompt": "text"}), "prompt"),
            (json!({"sessionId": chat, "prompt": []}), "prompt"),
            (json!({"prompt": []}), "sessionId"),
        ] {
            let id = h.client.request("_session/steering", params).await;
            let answer = h.client.response_to(id).await;
            assert_eq!(answer["error"]["code"], -32602, "{answer}");
            assert!(answer["error"].to_string().contains(why), "{answer}");
        }
        let id = h
            .client
            .request("_session/steering", text(&chat, "/compact"));
        let id = id.await;
        let command = h.client.response_to(id).await;
        assert_eq!(command["result"]["reason"], "command", "{command}");

        let steer = h
            .client
            .request("_session/steering", text(&chat, "in French"));
        let steer = steer.await;
        let answer = h.client.response_to(steer).await;
        assert_eq!(answer["result"], json!({"outcome": "injected"}), "{answer}");
        release.notify_one();

        let frames = h.client.drain_until(|v| is_response_to(v, turn)).await;
        let last = frames.last().unwrap();
        assert_eq!(last["result"]["stopReason"], "end_turn", "{last}");
        let said: String = updates_of(&frames, "agent_message_chunk")
            .iter()
            .filter_map(|v| v["params"]["update"]["content"]["text"].as_str())
            .collect();
        assert!(said.contains("in French"), "{said}");
    });
}

/// A run that has read its queue for the last time does not see what comes then.
#[test]
fn a_message_at_the_very_end_of_a_run_is_answered_in_the_same_turn() {
    in_local_set(|| async {
        let (release, at_end) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let mut h = start(&release, Some(&at_end)).await;
        let chat = h.open_session().await;
        let turn = h.client.request("session/prompt", text(&chat, "go")).await;
        at_end.notified().await;
        let steer = h
            .client
            .request("_session/steering", text(&chat, "in French"));
        let steer = steer.await;
        let mut frames = h.client.drain_until(|v| is_response_to(v, steer)).await;
        let answer = frames.last().unwrap();
        assert_eq!(answer["result"], json!({"outcome": "injected"}), "{answer}");
        release.notify_one();
        at_end.notified().await;
        release.notify_one();

        frames.extend(h.client.drain_until(|v| is_response_to(v, turn)).await);
        let last = frames.last().unwrap();
        assert_eq!(last["result"]["stopReason"], "end_turn", "{last}");
        let said: String = updates_of(&frames, "agent_message_chunk")
            .iter()
            .filter_map(|v| v["params"]["update"]["content"]["text"].as_str())
            .collect();
        assert!(said.contains("in French"), "{said}");
        assert_eq!(h.faux.call_count(), 2);
    });
}

#[test]
fn the_agent_says_that_it_takes_messages_for_a_run() {
    in_local_set(|| async {
        let mut h = start(&Arc::default(), None).await;
        let params = json!({"protocolVersion": 1, "clientCapabilities": {}});
        let id = h.client.request("initialize", params).await;
        let answer = h.client.response_to(id).await;
        let supported = &answer["result"]["_meta"]["steering"]["supported"];
        assert_eq!(supported, true, "{answer}");

        let params = text("nobody", "hello");
        let id = h.client.request("_session/steering", params).await;
        let answer = h.client.response_to(id).await;
        assert!(answer["error"].is_object(), "{answer}");
    });
}
