//! A client branches a chat after an answer (`session/fork`, [`cyrup_acp::cursors`]).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::sync::Arc;

use cyrup_core::{AssistantMessage, StopReason};
use cyrup_provider::faux::{FauxProvider, faux_assistant_message, faux_text, faux_tool_call};
use serde_json::{Value, json};
use support::{Harness, Waiting, dump, in_local_set, is_response_to, updates_of};
use tokio::sync::Notify;

fn says(text: &str) -> AssistantMessage {
    faux_assistant_message(vec![faux_text(text)], StopReason::Stop)
}

/// Send a prompt, and return all that came until it was answered.
async fn prompt(h: &mut Harness, session: &str, text: &str) -> Vec<Value> {
    let prompt = json!([{"type": "text", "text": text}]);
    let params = json!({"sessionId": session, "prompt": prompt});
    let id = h.client.request("session/prompt", params).await;
    let frames = h.client.drain_until(|v| is_response_to(v, id)).await;
    let last = frames.last().unwrap();
    assert_eq!(last["result"]["stopReason"], "end_turn", "{last}");
    frames
}

/// Each cursor, with the text of the message that it is after.
fn cursors(frames: &[Value]) -> Vec<(String, String)> {
    let update = |v: &Value| v["params"]["update"].clone();
    let said: Vec<Value> = updates_of(frames, "agent_message_chunk")
        .into_iter()
        .map(update)
        .collect();
    let all = updates_of(frames, "cursor_update").into_iter().map(update);
    all.map(|cursor| {
        assert_eq!(cursor["capabilities"], json!({"fork": {}}), "{cursor}");
        let anchor = &cursor["anchor"];
        assert_eq!(
            (&anchor["type"], &anchor["position"]),
            (&json!("agent_message"), &json!("after"))
        );
        assert!(anchor["messageId"].is_string(), "{cursor}");
        let text = said
            .iter()
            .filter(|chunk| chunk["messageId"] == anchor["messageId"])
            .filter_map(|chunk| chunk["content"]["text"].as_str())
            .collect();
        (cursor["cursorId"].as_str().unwrap().to_owned(), text)
    })
    .collect()
}

async fn ask(h: &mut Harness, method: &str, session: &str, cursor: Option<&str>) -> Vec<Value> {
    let cwd = h.cwd.path().to_string_lossy().into_owned();
    let mut params = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    if let Some(cursor) = cursor {
        params["cursorId"] = json!(cursor);
    }
    let id = h.client.request(method, params).await;
    h.client.drain_until(|v| is_response_to(v, id)).await
}

/// The conversation as `session/load` replays it.
async fn load(h: &mut Harness, session: &str) -> (Vec<String>, Vec<(String, String)>) {
    let frames = ask(h, "session/load", session, None).await;
    assert!(frames.last().unwrap()["result"].is_object(), "{frames:#?}");
    let texts = frames
        .iter()
        .filter(|v| v["params"]["sessionId"] == session)
        .filter_map(|v| v["params"]["update"]["content"]["text"].as_str())
        .map(str::to_owned)
        .collect();
    (texts, cursors(&frames))
}

fn new_id(frames: &[Value]) -> String {
    let answer = frames.last().unwrap();
    assert!(answer["result"]["configOptions"].is_array(), "{answer}");
    answer["result"]["sessionId"].as_str().unwrap().to_owned()
}

#[test]
fn a_branch_knows_nothing_that_came_after_its_cursor() {
    in_local_set(|| async {
        let answers = vec![says("Paris."), says("Berlin."), says("Still Paris.")];
        let mut h = Harness::start(answers).await;
        let chat = h
            .open_session_for(json!({"session": {"cursors": {}}}))
            .await;
        let first = cursors(&prompt(&mut h, &chat, "France?").await);
        let second = cursors(&prompt(&mut h, &chat, "Germany?").await);
        assert_eq!((first.len(), second.len()), (1, 1));
        assert_eq!(first[0].1, "Paris.");
        assert_eq!(second[0].1, "Berlin.");

        for (session, cursor, code) in [
            (&*chat, "nothing", -32602),
            ("nobody", &*first[0].0, -32002),
        ] {
            let frames = ask(&mut h, "session/fork", session, Some(cursor)).await;
            let answer = frames.last().unwrap();
            assert_eq!(answer["error"]["code"], code, "{answer}");
        }

        let branch = new_id(&ask(&mut h, "session/fork", &chat, Some(&first[0].0)).await);
        assert_ne!(branch, chat);
        // It is open, and the model sees what it holds.
        prompt(&mut h, &branch, "Sure?").await;
        let (texts, marks) = load(&mut h, &branch).await;
        assert_eq!(texts, ["France?", "Paris.", "Sure?", "Still Paris."]);
        assert_eq!(marks.len(), 2);

        // The first chat is as it was, with the same cursors.
        let (texts, marks) = load(&mut h, &chat).await;
        assert_eq!(texts, ["France?", "Paris.", "Germany?", "Berlin."]);
        assert_eq!(marks, [first[0].clone(), second[0].clone()]);

        // Without a cursor, a branch has it all. The chat it comes from need not be open.
        let other = new_id(&ask(&mut h, "session/fork", &branch, None).await);
        let (texts, _) = load(&mut h, &other).await;
        assert_eq!(texts, ["France?", "Paris.", "Sure?", "Still Paris."]);
    });
}

#[test]
fn a_chat_at_work_goes_on_when_it_is_branched() {
    in_local_set(|| async {
        let release = Arc::new(Notify::new());
        let waiting = Waiting {
            release: Arc::clone(&release),
            at_end: None,
        };
        let wait = || {
            let call = faux_tool_call("wait", json!({}));
            faux_assistant_message(vec![faux_text("Wait."), call], StopReason::ToolUse)
        };
        let answers = vec![wait(), says("One."), wait(), says("Two.")];
        let faux = FauxProvider::new();
        let mut h = Harness::start_extended(faux, answers, Some(Arc::new(waiting))).await;
        let chat = h
            .open_session_for(json!({"session": {"cursors": {}}}))
            .await;
        let begin =
            |text: &str| json!({"sessionId": chat, "prompt": [{"type": "text", "text": text}]});
        let works = |v: &Value| v["params"]["update"]["sessionUpdate"] == "tool_call";

        let turn = h.client.request("session/prompt", begin("a")).await;
        h.client.drain_until(works).await;
        let frames = ask(&mut h, "session/fork", &chat, None).await;
        let answer = frames.last().unwrap();
        assert_eq!(answer["error"]["code"], -32602, "{answer}");
        release.notify_one();
        let frames = h.client.drain_until(|v| is_response_to(v, turn)).await;
        // Not after the message that waits for its tool.
        let marks = cursors(&frames);
        assert_eq!(marks.len(), 1, "{}", dump(&frames));
        assert_eq!(marks[0].1, "One.");

        let turn = h.client.request("session/prompt", begin("b")).await;
        h.client.drain_until(works).await;
        let branch = new_id(&ask(&mut h, "session/fork", &chat, None).await);
        release.notify_one();
        let frames = h.client.drain_until(|v| is_response_to(v, turn)).await;
        let last = frames.last().unwrap();
        assert_eq!(last["result"]["stopReason"], "end_turn", "{last}");

        let (texts, _) = load(&mut h, &branch).await;
        assert!(texts.contains(&"One.".to_owned()), "{texts:?}");
        assert!(!texts.contains(&"b".to_owned()), "{texts:?}");
    });
}

#[test]
fn a_client_that_does_not_ask_for_cursors_can_branch_a_chat_as_well() {
    in_local_set(|| async {
        let mut h = Harness::start(vec![says("Paris.")]).await;
        let chat = h.open_session().await;
        // There is nothing in it yet.
        let empty = new_id(&ask(&mut h, "session/fork", &chat, None).await);
        assert_ne!(empty, chat);
        let frames = prompt(&mut h, &empty, "France?").await;
        assert!(updates_of(&frames, "cursor_update").is_empty());
        for chunk in updates_of(&frames, "agent_message_chunk") {
            assert!(chunk["params"]["update"].get("messageId").is_none());
        }
        let branch = new_id(&ask(&mut h, "session/fork", &empty, None).await);
        let (texts, marks) = load(&mut h, &branch).await;
        assert_eq!(texts, ["France?", "Paris."]);
        assert!(marks.is_empty());
    });
}
