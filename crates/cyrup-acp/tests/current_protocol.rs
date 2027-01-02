//! What current protocol v1 has beyond the version pi-acp was written for: `session/resume`,
//! `session/close`, tool names and notices, over the real connection and a scripted provider.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use cyrup_core::{AssistantMessage, StopReason};
use cyrup_provider::faux::{faux_assistant_message, faux_text, faux_tool_call};
use serde_json::{Value, json};
use support::{
    Harness, dump, in_local_set, index_of_response, index_of_update, is_response_to, seed_session,
    updates_of,
};

const STORED: &str = "01a07000-0000-7000-8000-0000000000c1";

fn says(text: &str) -> AssistantMessage {
    faux_assistant_message(vec![faux_text(text)], StopReason::Stop)
}

async fn initialize(h: &mut Harness, session: Value) -> Value {
    let id = h
        .client
        .request(
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {"session": session}}),
        )
        .await;
    h.client.response_to(id).await
}

/// The frames up to and including the command menu, which is the last thing told about a session
/// that was just opened, and the id of the request.
async fn open(h: &mut Harness, method: &str, params: Value) -> (Vec<Value>, i64) {
    let id = h.client.request(method, params).await;
    let frames = h
        .client
        .drain_until(|v| v["params"]["update"]["sessionUpdate"] == "available_commands_update")
        .await;
    (frames, id)
}

async fn prompt(h: &mut Harness, session: &str) -> Vec<Value> {
    let id = h
        .client
        .request(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "go on"}]}),
        )
        .await;
    h.client.drain_until(|v| is_response_to(v, id)).await
}

/// `session/resume` opens the stored session without telling it again, and the model still knows
/// it: that is the whole difference from `session/load`.
#[test]
fn resume_opens_a_stored_session_without_replaying_it() {
    in_local_set(|| async {
        let mut h = Harness::start(vec![says("carried on")]).await;
        let caps = initialize(&mut h, json!({})).await;
        assert_eq!(
            caps["result"]["agentCapabilities"]["sessionCapabilities"]["resume"],
            json!({})
        );
        let cwd = h.cwd.path().to_path_buf();
        let file = seed_session(&h.root(), &cwd, STORED, 2);

        let params = json!({"sessionId": STORED, "cwd": cwd});
        let (frames, id) = open(&mut h, "session/resume", params).await;
        let answer = index_of_response(&frames, id);
        assert!(
            frames[answer]["result"]["configOptions"].is_array(),
            "{}",
            dump(&frames)
        );
        assert_eq!(
            answer,
            0,
            "nothing may come before the response:\n{}",
            dump(&frames)
        );
        for kind in ["user_message_chunk", "agent_message_chunk"] {
            assert!(updates_of(&frames, kind).is_empty(), "{}", dump(&frames));
        }

        let before = std::fs::read_to_string(&file).unwrap().lines().count();
        let frames = prompt(&mut h, STORED).await;
        let text = &updates_of(&frames, "agent_message_chunk")[0]["params"]["update"]["content"];
        assert_eq!(text["text"], "carried on", "{}", dump(&frames));
        let after = std::fs::read_to_string(&file).unwrap().lines().count();
        assert!(after > before, "the turn went into the resumed session");
    });
}

#[test]
fn resume_of_an_unknown_session_fails_as_load_does() {
    in_local_set(|| async {
        let mut h = Harness::start(vec![]).await;
        initialize(&mut h, json!({})).await;
        let cwd = h.cwd.path().to_path_buf();
        let mut errors = Vec::new();
        for method in ["session/load", "session/resume"] {
            let id = h
                .client
                .request(
                    method,
                    json!({"sessionId": STORED, "cwd": cwd, "mcpServers": []}),
                )
                .await;
            errors.push(h.client.response_to(id).await["error"].clone());
        }
        assert_eq!(errors[0]["code"], -32002);
        assert_eq!(errors[0]["data"]["sessionId"], STORED);
        assert_eq!(errors[0], errors[1]);
    });
}

/// `session/close` ends the session, keeps its file, and can be repeated. A prompt opens it again.
#[test]
fn close_ends_the_session_and_keeps_its_file() {
    in_local_set(|| async {
        let mut h = Harness::start(vec![says("first"), says("second")]).await;
        initialize(&mut h, json!({})).await;
        let session = h.open_session().await;
        prompt(&mut h, &session).await;
        assert!(h.host.shutdowns().is_empty());

        for id in [session.as_str(), session.as_str(), "never-existed"] {
            let request = h
                .client
                .request("session/close", json!({"sessionId": id}))
                .await;
            let answer = h.client.response_to(request).await;
            assert_eq!(answer["result"], json!({}), "{id}: {answer}");
        }
        assert_eq!(h.host.shutdowns().len(), 1, "closed once");

        let frames = prompt(&mut h, &session).await;
        let text = &updates_of(&frames, "agent_message_chunk")[0]["params"]["update"]["content"];
        assert_eq!(text["text"], "second", "{}", dump(&frames));
        assert_eq!(h.host.builds(), 2, "it was built again from its file");
    });
}

/// The name of a tool is its own field, whatever the title says. For a shell that is the command.
#[test]
fn a_tool_call_carries_the_name_of_its_tool() {
    in_local_set(|| async {
        let mut h = Harness::start(vec![
            faux_assistant_message(
                vec![faux_tool_call("bash", json!({"command": "echo hi"}))],
                StopReason::ToolUse,
            ),
            says("done"),
        ])
        .await;
        initialize(&mut h, json!({})).await;
        let session = h.open_session().await;
        let frames = prompt(&mut h, &session).await;
        let calls = updates_of(&frames, "tool_call");
        assert_eq!(calls.len(), 1, "{}", dump(&frames));
        assert_eq!(calls[0]["params"]["update"]["name"], "bash");
    });
}

/// A client with notices gets the startup inventory as one, after the response, and the only text
/// in the conversation is the answer. A client without them gets what it always got.
#[test]
fn a_client_with_notices_has_only_the_answer_in_its_conversation() {
    in_local_set(|| async {
        for (session, has_notices) in [(json!({"notices": {}}), true), (json!({}), false)] {
            let mut h = Harness::start(vec![says("the answer")]).await;
            std::fs::write(h.cwd.path().join("AGENTS.md"), "# house rules\n").unwrap();
            initialize(&mut h, session).await;
            let cwd = h.cwd.path().to_path_buf();
            let params = json!({"cwd": cwd, "mcpServers": []});
            let (mut frames, id) = open(&mut h, "session/new", params).await;
            let answer = index_of_response(&frames, id);
            let session = frames[answer]["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            let kind = if has_notices {
                "notice"
            } else {
                "agent_message_chunk"
            };
            assert!(index_of_update(&frames, kind) > answer, "{}", dump(&frames));

            frames.extend(prompt(&mut h, &session).await);
            let text: String = updates_of(&frames, "agent_message_chunk")
                .iter()
                .filter_map(|v| v["params"]["update"]["content"]["text"].as_str())
                .collect();
            if has_notices {
                assert_eq!(text, "the answer");
                let notice = &updates_of(&frames, "notice")[0]["params"]["update"];
                assert_eq!(notice["severity"], "info");
                assert!(
                    notice["description"]
                        .as_str()
                        .unwrap()
                        .contains("Context: AGENTS.md"),
                    "{notice}"
                );
            } else {
                assert!(text.starts_with("## Context\n- AGENTS.md"), "{text}");
                assert!(updates_of(&frames, "notice").is_empty());
            }
        }
    });
}

/// The thinking level is a mode for clients from before config options, and a config option for
/// the others. A client that knows both must not be told it twice, now or when it changes.
#[test]
fn a_client_with_config_options_gets_no_modes() {
    for (session, has_modes) in [
        (json!({}), true),
        (json!({"configOptions": {"boolean": {}}}), false),
    ] {
        in_local_set(move || async move {
            let mut h = Harness::start(Vec::new()).await;
            initialize(&mut h, session).await;
            let cwd = h.cwd.path().to_path_buf();
            let params = json!({"cwd": cwd, "mcpServers": []});
            let (frames, id) = open(&mut h, "session/new", params).await;
            let result = &frames[index_of_response(&frames, id)]["result"];
            assert_eq!(result["modes"].is_object(), has_modes, "{result}");
            let options = result["configOptions"].as_array().unwrap();
            assert!(
                options.iter().any(|option| option["id"] == "thought_level"),
                "{result}"
            );
        });
    }
}

/// `ACP-307` — the output of a command is in the call's own text, unless the client reads the
/// `terminal_*` `_meta`, which then has it instead.
#[test]
fn a_commands_output_is_where_the_client_reads_it() {
    for reads_meta in [false, true] {
        in_local_set(|| async move {
            let command = json!({"command": "echo from-the-command"});
            let mut h = Harness::start(vec![
                faux_assistant_message(vec![faux_tool_call("bash", command)], StopReason::ToolUse),
                says("ok"),
            ])
            .await;
            let caps = json!({"_meta": {"terminal_output": reads_meta}});
            let params = json!({"protocolVersion": 1, "clientCapabilities": caps});
            let id = h.client.request("initialize", params).await;
            h.client.response_to(id).await;
            let cwd = h.cwd.path().to_path_buf();
            let params = json!({"cwd": cwd, "mcpServers": []});
            let (frames, id) = open(&mut h, "session/new", params).await;
            let session = frames[index_of_response(&frames, id)]["result"]["sessionId"].clone();

            let frames = prompt(&mut h, session.as_str().unwrap()).await;
            let updates = updates_of(&frames, "tool_call_update");
            let last = &updates.last().unwrap()["params"]["update"];
            assert_eq!(last["status"], "completed", "{}", dump(&frames));
            let text = last["content"][0]["content"]["text"].as_str();
            let has = |v: &Value| v.to_string().contains("from-the-command");
            assert_eq!(
                text.is_some_and(|t| t.contains("from-the-command")),
                !reads_meta
            );
            assert_eq!(
                updates.iter().any(|u| has(&u["params"]["update"]["_meta"])),
                reads_meta,
                "{}",
                dump(&frames)
            );
        });
    }
}
