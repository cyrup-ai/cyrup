//! Tells the front end what each subagent does, and lets it stop one alone.
//!
//! [CYRUP-DELTA, upward] pi has no such seam: its own terminal draws subagents from the results that
//! the tool streams, which are one picture for the whole call. A front end of its own, such as an
//! editor, shows each subagent as a conversation, so it needs their events, apart and complete.
//!
//! Every subagent that this process runs passes [`crate::exec::run_sync`], which reports it here.
//! What it cannot know is the tool call that started it, and where to report. Both are the same for
//! a whole call of the tool, so the call sets them once for everything below it ([`Shown::scope`]),
//! and a run of several subagents at once hands them to the tasks that it starts ([`Shown::keep`]).
//! A subagent in the background runs under a process of its own and is not reported, so a call that
//! does not ask for the background does not get it here
//! (`SubagentToolParams::is_background`).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use cyrup_core::CancelToken;
use cyrup_ext::{ChildAgent, ChildAgentEnd, ChildAgentEvent, ChildAgentSink};

use crate::exec::agent_config::{AgentConfig, LiveEventSink, RunOptions};
use crate::exec::run_result::SingleResult;

/// What the model reads of a subagent that the user stopped. Without a reason it would try again.
pub const STOPPED_BY_USER: &str = "The user stopped this subagent.";

tokio::task_local! {
    static SHOWN: Option<Shown>;
}

/// Where the subagents of one tool call are reported.
#[derive(Clone)]
pub struct Shown {
    sink: ChildAgentSink,
    tool_call: String,
}

impl Shown {
    /// `None` for a front end that does not show subagents.
    #[must_use]
    pub fn new(sink: Option<ChildAgentSink>, tool_call: &str) -> Option<Self> {
        Some(Self {
            sink: sink?,
            tool_call: tool_call.to_string(),
        })
    }

    /// What is set for the current task.
    #[must_use]
    pub fn current() -> Option<Self> {
        SHOWN.try_with(Clone::clone).ok().flatten()
    }

    /// Run `work` with it.
    pub async fn scope<F: Future>(shown: Option<Self>, work: F) -> F::Output {
        SHOWN.scope(shown, work).await
    }

    /// `work`, to be spawned: a new task does not inherit it.
    pub fn keep<F: Future>(work: F) -> impl Future<Output = F::Output> {
        SHOWN.scope(Self::current(), work)
    }
}

/// A subagent that was reported, until its end is.
pub(crate) struct ShownRun {
    sink: ChildAgentSink,
    id: String,
    stop: CancelToken,
    /// Stops the whole tool call.
    all: CancelToken,
    /// Whether it wrote a line. A foreign program does not, and only its answer can be shown.
    has_spoken: Arc<AtomicBool>,
    has_ended: bool,
}

impl ShownRun {
    /// Report a run that begins, and give the options to run it with.
    pub(crate) fn begin(
        agent: &AgentConfig,
        task: &str,
        opts: &RunOptions,
    ) -> Option<(Self, RunOptions)> {
        let Shown { sink, tool_call } = Shown::current()?;
        let id = uuid::Uuid::now_v7().to_string();
        let stop = opts.cancel.child_token();
        let started = ChildAgentEvent::Started(ChildAgent {
            id: id.clone(),
            agent: agent.name.clone(),
            task: task.to_string(),
            cwd: opts.cwd.clone(),
            tool_call,
            stop: stop.clone(),
        });
        sink.send(started).ok()?;

        let mut own = opts.clone();
        own.cancel = stop.clone();
        // So that an MCP server of the editor hears which subagent calls it.
        own.child_env.insert(
            cyrup_config::env::CLIENT_SESSION_ID_VAR.to_string(),
            id.clone(),
        );
        let has_spoken = Arc::new(AtomicBool::new(false));
        let (lines, of, spoken) = (sink.clone(), id.clone(), Arc::clone(&has_spoken));
        own.live_events = Some(LiveEventSink::and_lines(
            own.live_events.take(),
            move |line| {
                spoken.store(true, Ordering::Relaxed);
                let _ = lines.send(ChildAgentEvent::Line {
                    id: of.clone(),
                    line: line.to_string(),
                });
            },
        ));
        let run = Self {
            sink,
            id,
            stop,
            all: opts.cancel.clone(),
            has_spoken,
            has_ended: false,
        };
        Some((run, own))
    }

    /// Report how it ended.
    pub(crate) fn end(mut self, result: &mut SingleResult) {
        let was_stopped = self.stop.is_cancelled();
        // One that was done before the stop reached it is done.
        if was_stopped && !self.all.is_cancelled() && result.exit_code != 0 {
            result.error = Some(STOPPED_BY_USER.to_string());
        }
        let is_done = result.exit_code == 0 && !result.timed_out;
        if is_done
            && !self.has_spoken.load(Ordering::Relaxed)
            && let Some(answer) = &result.final_output
        {
            let part = serde_json::json!({ "type": "text_delta", "delta": answer });
            let line =
                serde_json::json!({ "type": "message_update", "assistantMessageEvent": part });
            let _ = self.sink.send(ChildAgentEvent::Line {
                id: self.id.clone(),
                line: line.to_string(),
            });
        }
        let end = if is_done {
            ChildAgentEnd::Done
        } else if was_stopped {
            ChildAgentEnd::Stopped
        } else {
            let reason = result.error.clone();
            ChildAgentEnd::Failed(reason.unwrap_or_else(|| "The subagent failed.".to_string()))
        };
        self.report(end);
    }

    fn report(&mut self, end: ChildAgentEnd) {
        self.has_ended = true;
        let _ = self.sink.send(ChildAgentEvent::Ended {
            id: self.id.clone(),
            end,
        });
    }
}

/// The run was dropped, as one of several is when another fails first.
impl Drop for ShownRun {
    fn drop(&mut self) {
        if !self.has_ended {
            self.report(ChildAgentEnd::Stopped);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::exec::run_sync;
    use crate::exec::testsupport::{base_opts, sample_agent_config, write_sh_script};
    use std::path::Path;
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    const ANSWER: &str = r#"printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"found it"}]}}'"#;

    /// A subagent whose process runs `body`.
    fn child(dir: &Path, name: &str, body: &str) -> (AgentConfig, RunOptions) {
        let mut agent = sample_agent_config("m1", &[]);
        agent.name = name.to_string();
        let mut opts = base_opts(dir, &["m1"]);
        opts.spawn_command = Some(write_sh_script(&dir.join(format!("{name}.sh")), body));
        (agent, opts)
    }

    async fn next(events: &mut UnboundedReceiver<ChildAgentEvent>) -> ChildAgentEvent {
        let next = tokio::time::timeout(Duration::from_secs(20), events.recv());
        next.await.expect("an event in time").expect("an open sink")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_subagent_stops_while_another_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        // The other one waits for this file, so it is at work when the first one stops.
        let go = "while [ ! -e go ]; do sleep 0.05; done\n";
        let slow = child(
            dir.path(),
            "slow",
            "echo '{\"type\":\"agent_start\"}'\nexec sleep 30",
        );
        let other = child(dir.path(), "other", &format!("{go}{ANSWER}"));

        let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
        let runs = tokio::spawn(Shown::scope(Shown::new(Some(sink), "call-1"), async move {
            tokio::join!(
                run_sync(&slow.0, "look here", &slow.1),
                run_sync(&other.0, "look there", &other.1),
            )
        }));

        let mut children = Vec::new();
        let mut line = None;
        while children.len() < 2 || line.is_none() {
            match next(&mut events).await {
                ChildAgentEvent::Started(child) => children.push(child),
                ChildAgentEvent::Line { id, .. } => line = Some(id),
                ChildAgentEvent::Ended { .. } => panic!("neither can have ended"),
            }
        }
        let slow = children.iter().find(|it| it.agent == "slow").unwrap();
        assert_eq!(
            (slow.task.as_str(), slow.tool_call.as_str()),
            ("look here", "call-1")
        );
        assert_eq!(line.as_ref(), Some(&slow.id));

        slow.stop.cancel();
        let ChildAgentEvent::Ended { id, end } = next(&mut events).await else {
            panic!("the stopped one ends first");
        };
        assert_eq!((id, end), (slow.id.clone(), ChildAgentEnd::Stopped));

        std::fs::write(dir.path().join("go"), "").unwrap();
        let (slow, other) = runs.await.unwrap();
        assert_ne!(slow.exit_code, 0);
        assert_eq!(slow.error.as_deref(), Some(STOPPED_BY_USER));
        assert_eq!(other.exit_code, 0, "{other:?}");
        assert_eq!(other.final_output.as_deref(), Some("found it"));
        while let Some(event) = events.recv().await {
            if let ChildAgentEvent::Ended { end, .. } = event {
                assert_eq!(end, ChildAgentEnd::Done);
                return;
            }
        }
        panic!("the other one did not say that it was done");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_that_is_dropped_or_fails_still_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (sink, mut events) = tokio::sync::mpsc::unbounded_channel();
        let shown = Shown::new(Some(sink), "call-1");

        let (agent, opts) = child(dir.path(), "slow", "exec sleep 30");
        let run = Shown::scope(shown.clone(), run_sync(&agent, "wait", &opts));
        let _ = tokio::time::timeout(Duration::from_millis(300), run).await;
        assert!(matches!(
            next(&mut events).await,
            ChildAgentEvent::Started(_)
        ));
        let end = next(&mut events).await;
        assert!(
            matches!(
                &end,
                ChildAgentEvent::Ended {
                    end: ChildAgentEnd::Stopped,
                    ..
                }
            ),
            "{end:?}"
        );

        let (agent, opts) = child(dir.path(), "broken", "exit 3");
        Shown::scope(shown, run_sync(&agent, "fail", &opts)).await;
        assert!(matches!(
            next(&mut events).await,
            ChildAgentEvent::Started(_)
        ));
        let end = next(&mut events).await;
        assert!(
            matches!(
                &end,
                ChildAgentEvent::Ended {
                    end: ChildAgentEnd::Failed(_),
                    ..
                }
            ),
            "{end:?}"
        );
    }

    /// Several at once run in tasks of their own, which do not inherit where to report.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_spawned_task_keeps_where_to_report() {
        let (sink, _events) = tokio::sync::mpsc::unbounded_channel();
        let call = Shown::scope(Shown::new(Some(sink), "call-1"), async {
            let kept = tokio::spawn(Shown::keep(async { Shown::current() }));
            let lost = tokio::spawn(async { Shown::current() });
            assert!(lost.await.unwrap().is_none());
            kept.await.unwrap().unwrap().tool_call
        });
        assert_eq!(call.await, "call-1");
        assert!(Shown::current().is_none());
    }
}
