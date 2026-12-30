//! The dialog of the gate names the call that waits, exactly as it was made, so that a client can
//! show what the user agrees to.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::sync::{Arc, Mutex};

use cyrup_core::ToolCallId;
use cyrup_ext::{
    DialogOptions, DialogToolCall, ExtMode, HookOutcome, HostCtx, HostEvent, HostServices, InitApi,
    NativeExtension,
};
use serde_json::{Value, json};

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
            };
            assert_eq!(call, Some(expected));
        }
    }
}
