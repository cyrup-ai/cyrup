//! Background commands for the shell tools: start a command, return at once, and leave its output in
//! a log file.
//!
//! [CYRUP-DELTA] pi has no counterpart: its shell tools always wait. So this is
//! offered only when [`BashOpts::background`] is set (the `shellBackground` setting). Without it the
//! schema, the description and the behaviour of both shell tools stay pi's.
//!
//! There is no tool to list, read or stop commands. The model already has what it needs: `read` or
//! `tail` for the log, and the shell's own way to stop a process, which the result spells out.
//!
//! The command runs through [`ProcOps::exec_reporting_pid`], the same code as a command in the
//! foreground, so the guard that kills its process tree holds here too: when the session's token is
//! cancelled, when the runtime shuts down, and on a signal to cyrup.
//!
//! [`BashOpts::background`]: crate::config::BashOpts::background

use super::bash::{ShellToolConfig, append_status};
use crate::error;
use crate::ops::local::unique_suffix;
use crate::ops::{ExecSpec, ExitStatus, ProcOps};
use crate::output::create_output_file;
use cyrup_core::{CancelToken, Content, ToolError, ToolResult};
use serde_json::{Value, json};
use std::io::Write as _;
use std::sync::Arc;
use std::time::Duration;

/// Whether this call asks for a background command.
pub(super) fn requested(params: &Value) -> bool {
    params.get("background").and_then(Value::as_bool) == Some(true)
}

/// Add the option to what the model and a codemode script see of the tool.
pub(super) fn offer(params: &mut Value, output_schema: &mut Value, description: &mut String) {
    if let Some(properties) = params.get_mut("properties").and_then(Value::as_object_mut) {
        properties.insert(
            "background".into(),
            json!({ "type": "boolean", "description": "Return at once and leave the command running, with its output going to a log file (default: false)" }),
        );
    }
    if let Some(properties) = output_schema
        .get_mut("properties")
        .and_then(Value::as_object_mut)
    {
        properties.insert(
            "pid".into(),
            json!({ "type": "number", "description": "Process id of a background command, which has no exit_code; full_output_path is its log" }),
        );
    }
    // A command that still runs has no exit code.
    if let Some(required) = output_schema
        .get_mut("required")
        .and_then(Value::as_array_mut)
    {
        required.retain(|name| name != "exit_code");
    }
    description.push_str(
        " Set background to true for a command that keeps running, such as a dev server: the call \
         returns at once with its process id and the path of its log file. Background commands are \
         stopped when the session ends.",
    );
}

/// Start `spec`, and return once it runs. It is killed when `cancel` is cancelled.
pub(super) async fn start(
    proc: Arc<dyn ProcOps>,
    config: &ShellToolConfig,
    spec: ExecSpec,
    cancel: CancelToken,
    timeout: Option<Duration>,
) -> Result<ToolResult, ToolError> {
    let path = std::env::temp_dir().join(format!(
        "{}-{}.log",
        config.temp_file_prefix,
        unique_suffix()
    ));
    let log_path = path.to_string_lossy().into_owned();
    let mut log = create_output_file(&path).map_err(|e| error::io(&log_path, &e))?;

    let (started, running) = tokio::sync::oneshot::channel::<Result<u32, ToolError>>();
    tokio::spawn(async move {
        let mut started = Some(started);
        let mut lost: Option<std::io::Error> = None;
        let ended = proc
            .exec_reporting_pid(
                spec,
                cancel,
                timeout,
                &mut |pid| {
                    if let Some(started) = started.take() {
                        let _ = started.send(Ok(pid));
                    }
                },
                &mut |chunk| {
                    if lost.is_none() {
                        lost = log.write_all(chunk).err();
                    }
                },
            )
            .await;
        // Still here when the command never ran: the call is waiting, and nobody will read the log.
        if let Some(started) = started.take() {
            let _ = std::fs::remove_file(&path);
            let _ = started.send(Err(match ended {
                Err(e) => e,
                Ok(_) => error::invalid("Command aborted"),
            }));
            return;
        }
        let mut last = match ended {
            Ok(status) => ending(status, timeout),
            Err(e) => e.to_string(),
        };
        if let Some(e) = lost {
            last = append_status(&format!("Output is missing from here on: {e}"), &last);
        }
        // Nowhere is left to report a failure to write this line.
        let _ = writeln!(log, "\n[{last}]");
    });

    let pid = running
        .await
        .map_err(|_| error::invalid("Command aborted"))??;
    Ok(ToolResult {
        content: vec![Content::text(format!(
            "Running in the background with process id {pid}.\n\
             Output: {log_path}\n\
             The last line of that file tells when and how the command ended.\n\
             To stop it: {}",
            stop_command(config.name, pid)
        ))],
        structured_content: Some(json!({
            "output": "",
            "truncated": false,
            "full_output_path": log_path,
            "pid": pid,
            "wall_time_seconds": 0,
        })),
        ..Default::default()
    })
}

/// How a command ended, in the words of the foreground tool.
fn ending(status: ExitStatus, timeout: Option<Duration>) -> String {
    match status {
        ExitStatus::Exited(code) => format!("Command exited with code {code}"),
        ExitStatus::Signaled(Some(signo)) => format!("Command exited with code {}", 128 + signo),
        ExitStatus::Signaled(None) => "Command terminated without an exit code".to_string(),
        ExitStatus::TimedOut => format!(
            "Command timed out after {} seconds",
            timeout.unwrap_or_default().as_secs_f64()
        ),
        ExitStatus::Killed => "Command stopped: the session ended".to_string(),
    }
}

/// What to run in the tool's own shell to stop the command and everything it started.
fn stop_command(tool: &str, pid: u32) -> String {
    if !cfg!(windows) {
        // The shell leads its own process group (`detach_into_new_session`), so this reaches all of
        // it, and as SIGTERM: the command gets to clean up.
        format!("kill -- -{pid}")
    } else if tool == "powershell" {
        format!("taskkill /F /T /PID {pid}")
    } else {
        // Git Bash would turn a single slash into a path.
        format!("taskkill //F //T //PID {pid}")
    }
}
