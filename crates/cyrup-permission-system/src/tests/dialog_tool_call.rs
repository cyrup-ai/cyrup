//! The dialog of the gate names the call that waits, exactly as it was made, so that a client can
//! show what the user agrees to.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use cyrup_core::ToolCallId;
use cyrup_ext::{
    DialogOptions, DialogToolCall, ExtMode, HookOutcome, HostCtx, HostEvent, HostServices, InitApi,
    NativeExtension,
};
use serde_json::{Value, json};

use crate::forwarding::{ProcessForwardedOptions, forwarding_location, process_forwarded_requests};
use crate::{ExtensionConfig, ManagerPaths, NoOpAskChannel, PermissionSystemExtension};

/// Allows each call once, and keeps what the dialog named.
#[derive(Default)]
struct Person(Mutex<Vec<Option<DialogToolCall>>>);

impl HostServices for Person {
    fn all_tool_names(&self) -> Option<Vec<String>> {
        Some(vec!["edit".to_string(), "bash".to_string()])
    }

    fn select(&self, _prompt: &str, _items: &Value, opts: &DialogOptions) -> Option<String> {
        self.0.lock().unwrap().push(opts.tool_call.clone());
        Some("Allow Once".to_string())
    }
}

async fn gate(dir: &Path, person: Arc<Person>) -> PermissionSystemExtension {
    let policy = dir.join("cyrup-permissions.jsonc");
    std::fs::write(
        &policy,
        r#"{ "defaultPolicy": { "tools": "ask", "bash": "ask", "mcp": "ask", "skills": "ask", "special": "ask" } }"#,
    )
    .unwrap();
    let paths = ManagerPaths {
        global_config_path: policy,
        agents_dir: dir.join("agents"),
        project_global_config_path: None,
        project_agents_dir: None,
        legacy_global_settings_path: dir.join("settings.json"),
        global_mcp_config_path: dir.join("mcp.json"),
        mcp_server_names_override: None,
    };
    let ext = PermissionSystemExtension::from_parts(
        paths,
        ExtensionConfig::default(),
        Arc::new(NoOpAskChannel),
    );
    ext.set_host_services(person);
    ext.init(&mut InitApi::new()).await.unwrap();
    ext
}

/// The gate adds a `cwd` to an input with a path, for its own checks. The dialog must not have it:
/// the caller did not send it. A path outside the project asks from another place in the gate.
#[tokio::test]
async fn the_dialog_names_the_call_as_it_was_made() {
    let dir = tempfile::tempdir().unwrap();
    let person = Arc::new(Person::default());
    let ext = gate(dir.path(), person.clone()).await;
    let ctx = HostCtx::event(ExtMode::Rpc, true, dir.path().to_path_buf());
    for (id, name, input) in [
        ("call-1", "edit", json!({"path": "a.txt", "edits": []})),
        (
            "call-2",
            "edit",
            json!({"path": "/elsewhere/a.txt", "edits": []}),
        ),
        ("call-3", "bash", json!({"command": "ls"})),
    ] {
        person.0.lock().unwrap().clear();
        let event = HostEvent::ToolCall {
            call_id: ToolCallId::from(id),
            name: name.to_string(),
            input: input.clone(),
        };
        let outcome = ext.on_event(&event, &ctx).await;
        assert!(matches!(outcome, HookOutcome::Noop), "{id}: {outcome:?}");

        let named = person.0.lock().unwrap().clone();
        assert!(!named.is_empty(), "{id} asked nothing");
        for call in named {
            let expected = DialogToolCall {
                id: id.to_string(),
                name: name.to_string(),
                input: input.clone(),
                session: None,
            };
            assert_eq!(call, Some(expected));
        }
    }
}

/// A question of a subagent names its call too, and whose it is. One from a subagent that says
/// nothing of a call, as pi's does not, is asked all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forwarded_question_names_the_call_and_the_session_that_made_it() {
    let dir = tempfile::tempdir().unwrap();
    let location = forwarding_location(dir.path(), "parent").unwrap();
    std::fs::create_dir_all(&location.requests_dir).unwrap();
    std::fs::create_dir_all(&location.responses_dir).unwrap();
    let input = json!({"path": "a.txt", "edits": []});
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let request = |id: &str| {
        json!({
            "id": id, "responseNonce": "n", "createdAt": now.as_millis() as i64,
            "requesterSessionId": "child", "targetSessionId": "parent",
            "requesterAgentName": "worker", "message": "wants to edit a.txt"
        })
    };
    let mut named = request("named");
    named["toolCall"] = json!({"id": "call-1", "name": "edit", "input": input});

    let person = Arc::new(Person::default());
    let services: Arc<dyn HostServices> = person.clone();
    for request in [named, request("unnamed")] {
        let file = location.requests_dir.join("request.json");
        std::fs::write(file, request.to_string()).unwrap();
        process_forwarded_requests(
            dir.path(),
            "parent",
            &services,
            &ExtensionConfig::default(),
            ProcessForwardedOptions::preserve_location(),
            &crate::logging::AuditTrail::detached(dir.path().join("logs")),
            true,
        )
        .await;
    }
    let call = DialogToolCall {
        id: "call-1".to_string(),
        name: "edit".to_string(),
        input,
        session: Some("child".to_string()),
    };
    assert_eq!(*person.0.lock().unwrap(), [Some(call), None]);
}
