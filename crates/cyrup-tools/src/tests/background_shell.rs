//! Background commands of the shell tools (`crate::tools::background`), run with a real shell.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use crate::config::{BashOpts, PowerShellOpts};
use crate::ops::Backend;
use crate::tools::ShellTool;
use cyrup_core::{CancelToken, Content, Tool, ToolCallId, ToolError, ToolResult};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// A `bash` that offers background commands, which end with `session`.
fn bash(session: &CancelToken) -> ShellTool {
    bash_in(std::env::temp_dir(), session)
}

fn bash_in(cwd: PathBuf, session: &CancelToken) -> ShellTool {
    let opts = BashOpts {
        background: Some(session.clone()),
        ..BashOpts::default()
    };
    ShellTool::bash(Backend::default().proc, cwd, opts)
}

async fn call(
    tool: &ShellTool,
    params: Value,
    turn: &CancelToken,
) -> Result<ToolResult, ToolError> {
    tool.execute(
        ToolCallId::from("tc-background"),
        params,
        turn.clone(),
        Box::new(|_| {}),
    )
    .await
}

/// Start `command` in the background: the text the model reads, and the log.
async fn start(tool: &ShellTool, command: &str, turn: &CancelToken) -> (String, Log) {
    let result = call(
        tool,
        json!({ "command": command, "background": true }),
        turn,
    )
    .await
    .expect("the command starts");
    let structured = result.structured_content.as_ref().unwrap();
    assert!(structured["pid"].as_u64().unwrap() > 0);
    assert!(structured.get("exit_code").is_none());
    let log = Log(structured["full_output_path"].as_str().unwrap().into());
    let text = text(&result);
    assert!(
        text.contains(&format!("Output: {}", log.0.display())),
        "{text}"
    );
    (text, log)
}

fn text(result: &ToolResult) -> String {
    match &result.content[0] {
        Content::Text { text, .. } => text.to_string(),
        other => panic!("not text: {other:?}"),
    }
}

/// The log of one command, removed at the end of the test.
struct Log(PathBuf);

impl Log {
    fn read(&self) -> String {
        std::fs::read_to_string(&self.0).unwrap()
    }

    /// The log once `needle` is in it.
    async fn with(&self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let seen = self.read();
            if seen.contains(needle) {
                return seen;
            }
            assert!(Instant::now() < deadline, "no {needle:?} in {seen:?}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[tokio::test]
async fn the_call_returns_while_the_command_runs_and_the_log_tells_how_it_ended() {
    let dir = tempfile::tempdir().unwrap();
    let session = CancelToken::new();
    let tool = bash_in(dir.path().to_path_buf(), &session);
    // The command ends only once this test has seen it run, so a call that waited would hang.
    let (_, log) = start(
        &tool,
        "echo out; echo err >&2; until [ -e go ]; do :; done; echo late; exit 3",
        &CancelToken::new(),
    )
    .await;
    let early = log.with("err").await;
    assert!(early.contains("out"), "{early:?}");
    assert!(!early.contains("[Command"), "{early:?}");

    std::fs::write(dir.path().join("go"), "").unwrap();
    let whole = log.with("[Command").await;
    assert!(
        whole.ends_with("late\n\n[Command exited with code 3]\n"),
        "{whole:?}"
    );
}

/// `Esc` cancels the turn. The command belongs to the session.
#[tokio::test]
async fn a_cancelled_turn_leaves_the_command_running_and_the_end_of_the_session_stops_it() {
    let dir = tempfile::tempdir().unwrap();
    let (session, turn) = (CancelToken::new(), CancelToken::new());
    let (_, log) = start(
        &bash_in(dir.path().to_path_buf(), &session),
        "echo up; until [ -e go ]; do :; done; echo after; sleep 60",
        &turn,
    )
    .await;
    log.with("up").await;
    turn.cancel();
    std::fs::write(dir.path().join("go"), "").unwrap();
    log.with("after").await;

    session.cancel();
    let whole = log.with("[Command").await;
    assert!(
        whole.ends_with("[Command stopped: the session ended]\n"),
        "{whole:?}"
    );
}

/// What a command started is stopped with it, or a dev server would keep its port.
#[cfg(unix)]
#[tokio::test]
async fn the_end_of_the_session_stops_what_the_command_started() {
    let session = CancelToken::new();
    let (_, log) = start(
        &bash(&session),
        "sleep 60 >/dev/null 2>&1 & echo child=$!; wait",
        &CancelToken::new(),
    )
    .await;
    let seen = log.with("\n").await;
    let child: i32 = seen.trim().strip_prefix("child=").unwrap().parse().unwrap();
    session.cancel();
    log.with("[Command stopped").await;
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", &child.to_string()])
            .output()
            .unwrap()
            .status
            .success()
    };
    let deadline = Instant::now() + Duration::from_secs(20);
    while alive() {
        assert!(Instant::now() < deadline, "{child} outlived the session");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The result tells the model how to stop the command, so that has to work in the tool's own shell.
#[tokio::test]
async fn the_command_that_the_result_gives_stops_it() {
    let session = CancelToken::new();
    let turn = CancelToken::new();
    let tool = bash(&session);
    let (text, log) = start(&tool, "echo up; sleep 60", &turn).await;
    log.with("up").await;
    let stop = text
        .lines()
        .find_map(|line| line.strip_prefix("To stop it: "))
        .unwrap();
    let stopped = call(&tool, json!({ "command": stop }), &turn)
        .await
        .unwrap();
    assert!(!stopped.is_error, "{stop}: {stopped:?}");
    let whole = log.with("[Command").await;
    if cfg!(unix) {
        assert!(
            whole.ends_with("[Command exited with code 143]\n"),
            "{whole:?}"
        );
    }
}

#[tokio::test]
async fn a_timeout_applies_to_the_command_and_not_to_the_call() {
    let session = CancelToken::new();
    let result = call(
        &bash(&session),
        json!({ "command": "sleep 60", "background": true, "timeout": 0.5 }),
        &CancelToken::new(),
    )
    .await
    .unwrap();
    let path = result.structured_content.unwrap()["full_output_path"].clone();
    let log = Log(path.as_str().unwrap().into());
    let whole = log.with("[Command").await;
    assert!(
        whole.ends_with("[Command timed out after 0.5 seconds]\n"),
        "{whole:?}"
    );
}

#[tokio::test]
async fn a_command_that_cannot_start_fails_the_call() {
    let session = CancelToken::new();
    let gone = tempfile::tempdir().unwrap().path().join("gone");
    let error = call(
        &bash_in(gone, &session),
        json!({ "command": "echo hi", "background": true }),
        &CancelToken::new(),
    )
    .await
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Working directory does not exist"),
        "{error}"
    );

    session.cancel();
    let error = call(
        &bash(&session),
        json!({ "command": "echo hi", "background": true }),
        &CancelToken::new(),
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("Command aborted"), "{error}");
}

/// Without the option the tools are pi's (`pi_schema.rs` pins their schemas), and pi ignores a
/// parameter that it does not know.
#[tokio::test]
async fn without_the_option_the_parameter_is_neither_offered_nor_obeyed() {
    let tool = ShellTool::bash(
        Backend::default().proc,
        std::env::temp_dir(),
        BashOpts::default(),
    );
    assert!(tool.parameters()["properties"].get("background").is_none());
    assert!(!tool.description().contains("background"));
    let result = call(
        &tool,
        json!({ "command": "echo waited", "background": true }),
        &CancelToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(text(&result).trim(), "waited");
}

#[test]
fn both_shell_tools_offer_the_option() {
    let session = CancelToken::new();
    let powershell = ShellTool::powershell(
        Backend::default().proc,
        std::env::temp_dir(),
        PowerShellOpts {
            background: Some(session.clone()),
            ..PowerShellOpts::default()
        },
    );
    for tool in [&bash(&session), &powershell] {
        assert_eq!(
            tool.parameters()["properties"]["background"]["type"],
            "boolean"
        );
        assert_eq!(tool.parameters()["required"], json!(["command"]));
        assert!(tool.description().contains("Set background to true"));
        let output = tool.output_schema().unwrap();
        assert!(output["properties"].get("pid").is_some());
        assert_eq!(
            output["required"],
            json!(["output", "truncated", "wall_time_seconds"])
        );
    }
}
