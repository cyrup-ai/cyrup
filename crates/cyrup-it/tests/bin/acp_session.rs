//! The ACP front-end's **session lifecycle** over a live stdio connection.
//!
//! `ACP-057`, `ACP-062`, `ACP-069`, `ACP-072`, `ACP-077`, `ACP-120`, `ACP-121`, `ACP-122`,
//! `ACP-123`, `ACP-153`, `ACP-203`…`ACP-208`, `ACP-214`…`ACP-218`, `ACP-282`, `ACP-284`,
//! `ACP-285`, `ACP-293`.
//!
//! [`super::acp_transport`] covers the process seam with a **one-shot** pipe: write every frame,
//! close stdin, read what came back. That shape cannot express the assertions here, all of which
//! are about what happens *between* two frames — a `session/load` whose replay must be on the wire
//! before its own response, a `session/cancel` that must overtake the `session/prompt` it cancels,
//! a `config_option_update` that arrives unprompted after a setter. So this file holds stdin open
//! and reads incrementally, which is what an editor does.
//!
//! Everything is offline and credential-less. Two consequences shape the tests and are load-bearing
//! rather than incidental:
//!
//! * **No assistant message can ever be produced**, and `SessionManager::create`'s doc is explicit
//!   that the file is *"deferred until the first assistant message"* (pi's `openSync(file,"wx")`
//!   first-flush, `session-manager.ts:926-935`). A session created here therefore never reaches
//!   disk, so `session/list` and `session/load` are exercised against a **seeded** transcript
//!   written by [`seed_session`] — which is also the only way to assert on replay content.
//! * A `session/prompt` still starts and settles a real run, so `ACP-121`'s exactly-once settle and
//!   `ACP-123`'s cancel interleaving are observable; only the assistant text is absent.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;

/// How long any single expectation waits. Generous, because a `session/new` builds a real session
/// (settings, resources, extension host) on a cold debug binary.
const WAIT: Duration = Duration::from_secs(45);

/// A live `cyrup --acp` with stdin held open.
struct Acp {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    /// Every frame read so far, in wire order. The ordering assertions read this.
    seen: Vec<Value>,
    _tmp: TempDir,
    project: PathBuf,
    home: PathBuf,
}

impl Acp {
    /// Spawn the binary against a scrubbed, empty `HOME`.
    ///
    /// The env scrub is [`super::acp_transport::run`]'s, for its stated reason: an ambient
    /// `CYRUP_INTERCOM=1` alone satisfies `is_installed()` and detaches an immortal broker per run.
    fn start() -> Self {
        Self::start_with(&[], &[])
    }

    /// A harness whose sessions have a **model**: the scripted offline `faux` provider.
    ///
    /// `Acp::start` is credential-less, so `AgentSession::prompt`'s preflight refuses with
    /// `NoModelSelected` and no run ever begins — which is right for most of this file and useless
    /// for the three assertions that are about what a *run* does. `--model faux/faux-1` reaches
    /// `cyrup_provider::faux::FauxProvider` through `crates/cyrup/src/provider.rs`'s
    /// `#[cfg(feature = "faux")]` arm (the feature `build.rs` requests for exactly this reason), so
    /// a whole turn happens offline, deterministically, with no network and no credential.
    ///
    /// With nothing queued the provider answers `StopReason::Error` /
    /// `"No more faux responses queued"` — see `crates/cyrup-provider/src/faux.rs` — which is not a
    /// limitation here but the instrument: it is a **terminal run failure**, the exact shape
    /// `ACP-022` is about, produced without a provider to fail against.
    fn start_scripted() -> Self {
        Self::start_with(&["--model", "faux/faux-1", "--offline"], &[])
    }

    /// A harness whose session has a **reasoning** model, so the whole thinking ladder exists.
    ///
    /// `faux/faux-1` is a non-reasoning model, so `ACP-062`'s ladder collapses to the one-entry
    /// `[off]` list `ACP-Q12` prescribes and `ACP-072`'s clamp has nothing to clamp; a session
    /// with no model at all does not even advertise the `model` option (`ACP-063`). Selecting a
    /// real model needs only a *present* credential — `has_configured_auth` is a config check, not
    /// a network one — and the two tests that use this never issue a `session/prompt`, so the
    /// placeholder key is never sent anywhere. `--offline` is belt: nothing here may reach the
    /// network.
    ///
    /// This is what the suite was accidentally relying on before: it passed only on a machine
    /// whose environment carried real credentials, and asserted nothing anywhere else.
    fn start_with_reasoning_model() -> Self {
        Self::start_with(
            &["--offline"],
            &[("ANTHROPIC_API_KEY", "cyrup-it-placeholder-never-sent")],
        )
    }

    fn start_with(extra: &[&str], env: &[(&str, &str)]) -> Self {
        Self::start_for(json!({"terminal": true}), extra, env)
    }

    /// [`Self::start_with`] for a client with these capabilities.
    fn start_for(capabilities: Value, extra: &[&str], env: &[(&str, &str)]) -> Self {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let project = tmp.path().join("project");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&project).unwrap();

        // Hermetic by construction (`env_clear` + allowlist via `support::env::hermetic`). The
        // denylist this replaces was 24 names long and still grew one incident at a time: a
        // developer box with Bedrock credentials in its environment made `session/prompt` resolve
        // a real model and issue a real HTTPS request from a suite whose own doc says it is
        // offline and credential-less — the observed failure was a live Bedrock 403 arriving
        // where `NoModelSelected` was expected (`AWS_PROFILE`/`AWS_REGION` alone pass the
        // provider's auth preflight). `env_clear` removes the names nobody has thought of yet,
        // including `CYRUP_HOME`, which outranks the `HOME` set here. Enforced by the
        // `every_cyrup_spawn_site_is_hermetic` lint; the placeholder credential a test wants back
        // is injected explicitly below via `envs(env)`.
        let mut child = crate::support::env::hermetic(crate::support::bins::cyrup(), &home)
            .current_dir(&project)
            .arg("--acp")
            .args(extra)
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn cyrup --acp");

        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    return;
                }
            }
        });

        let mut acp = Self {
            stdin: child.stdin.take(),
            child,
            rx,
            seen: Vec::new(),
            _tmp: tmp,
            project,
            home,
        };
        // Every test needs the handshake, and `ClientView` is what gates the auth `_meta` shim and
        // the dialog capabilities, so it is sent once here rather than per test.
        acp.send(json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": 1, "clientCapabilities": capabilities}
        }));
        acp.answer(1);
        acp
    }

    fn send(&mut self, frame: Value) {
        let stdin = self.stdin.as_mut().expect("stdin still open");
        writeln!(stdin, "{frame}").expect("write frame");
        stdin.flush().expect("flush frame");
    }

    /// Read one more frame, or fail the test.
    fn next_frame(&mut self, why: &str) -> Value {
        match self.rx.recv_timeout(WAIT) {
            Ok(line) => {
                let frame: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"));
                self.seen.push(frame.clone());
                frame
            }
            Err(RecvTimeoutError::Timeout) => {
                panic!(
                    "timed out waiting for {why}; frames so far:\n{}",
                    self.dump()
                )
            }
            Err(RecvTimeoutError::Disconnected) => {
                panic!(
                    "the agent closed stdout while waiting for {why}:\n{}",
                    self.dump()
                )
            }
        }
    }

    /// Read until the response to `id` arrives, and return it.
    fn answer(&mut self, id: u64) -> Value {
        loop {
            let frame = self.next_frame(&format!("the response to id {id}"));
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
        }
    }

    /// The responses to `ids` that arrive within `within`, by id — WITHOUT failing on a timeout, so
    /// a request the agent never answers is reported as missing rather than hanging the suite
    /// (`ACP-014`).
    fn answers_within(
        &mut self,
        ids: &[u64],
        within: Duration,
    ) -> std::collections::BTreeMap<u64, Value> {
        let deadline = std::time::Instant::now() + within;
        let mut answered = std::collections::BTreeMap::new();
        while answered.len() < ids.len() {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let Ok(line) = self.rx.recv_timeout(left) else {
                break;
            };
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            self.seen.push(frame.clone());
            if let Some(id) = frame.get("id").and_then(Value::as_u64)
                && ids.contains(&id)
                && frame.get("method").is_none()
            {
                answered.insert(id, frame);
            }
        }
        answered
    }

    /// Read until an `agent_message_chunk` whose text starts with `prefix` arrives.
    ///
    /// Needed because `session/new`'s follow-ups now include the startup prelude (`ACP-066`), so
    /// the FIRST `agent_message_chunk` of a session is that inventory rather than whatever the
    /// test is about. Matching on the text keeps each assertion pointed at its own chunk.
    fn chunk_starting_with(&mut self, prefix: &str) -> Value {
        loop {
            let update = self.update("agent_message_chunk");
            if update["content"]["text"]
                .as_str()
                .is_some_and(|t| t.starts_with(prefix))
            {
                return update;
            }
        }
    }

    /// The index in `seen` of the `agent_message_chunk` whose text starts with `prefix`.
    fn position_of_chunk(&self, prefix: &str) -> usize {
        self.position(
            &format!("an agent_message_chunk starting {prefix:?}"),
            |f| {
                f["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                    && f["params"]["update"]["content"]["text"]
                        .as_str()
                        .is_some_and(|t| t.starts_with(prefix))
            },
        )
    }

    /// Read until the agent sends a `method` of its own, and return the whole frame.
    fn request(&mut self, method: &str) -> Value {
        loop {
            let frame = self.next_frame(&format!("`{method}` from the agent"));
            if frame["method"] == method {
                return frame;
            }
        }
    }

    /// Read until a `session/update` of `kind` arrives, and return its `update` object.
    fn update(&mut self, kind: &str) -> Value {
        loop {
            let frame = self.next_frame(&format!("a `{kind}` session/update"));
            if frame["params"]["update"]["sessionUpdate"] == kind {
                return frame["params"]["update"].clone();
            }
        }
    }

    /// [`Self::update`], but FIRST looks through the frames already received since `mark` (an
    /// index into `seen`, taken before the request was sent).
    ///
    /// For a request whose pump pushes updates concurrently with the response, the two can arrive
    /// in either order: `answer` discards (into `seen`) every frame that precedes the response, so
    /// an update that beat the response is already behind the read cursor and a plain `update` would
    /// wait for one that never comes. Under the load of the feature matrix the pump did win that
    /// race (`current_mode_update` and `config_option_update` arrived before the `set_mode` response)
    /// and the test timed out; run alone it never did.
    fn update_since(&mut self, mark: usize, kind: &str) -> Value {
        if let Some(frame) = self
            .seen
            .iter()
            .skip(mark)
            .find(|f| f["params"]["update"]["sessionUpdate"] == kind)
        {
            return frame["params"]["update"].clone();
        }
        self.update(kind)
    }

    /// Drain whatever has already arrived, without waiting. Used to settle the tail of a turn
    /// before an ordering assertion so `seen` is complete.
    fn drain(&mut self, grace: Duration) {
        while let Ok(line) = self.rx.recv_timeout(grace) {
            if let Ok(frame) = serde_json::from_str::<Value>(&line) {
                self.seen.push(frame);
            }
        }
    }

    /// The index in `seen` of the first frame matching `pred`.
    fn position(&self, what: &str, pred: impl Fn(&Value) -> bool) -> usize {
        self.seen
            .iter()
            .position(pred)
            .unwrap_or_else(|| panic!("no frame matching {what} in:\n{}", self.dump()))
    }

    fn position_of_response(&self, id: u64) -> usize {
        self.position(&format!("the response to id {id}"), |f| {
            f.get("id").and_then(Value::as_u64) == Some(id)
        })
    }

    fn position_of_update(&self, kind: &str) -> usize {
        self.position(&format!("a `{kind}` update"), |f| {
            f["params"]["update"]["sessionUpdate"] == kind
        })
    }

    /// The position of the `kind` update whose text content is exactly `text`. A first run in a
    /// fresh agent directory installs the bundled Flux resources and says so as an
    /// `agent_message_chunk`, and a notice said before the mode attaches its effect drain is
    /// delivered when it does (SEAM-157), so the first chunk of a kind on the wire is not
    /// necessarily the transcript's.
    fn position_of_text_update(&self, kind: &str, text: &str) -> usize {
        self.position(&format!("a `{kind}` update saying {text:?}"), |f| {
            f["params"]["update"]["sessionUpdate"] == kind
                && f["params"]["update"]["content"]["text"] == text
        })
    }

    fn dump(&self) -> String {
        self.seen
            .iter()
            .map(|f| {
                let s = f.to_string();
                if s.len() > 400 {
                    format!("{}…", &s[..400])
                } else {
                    s
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// `session/new` for this run's project, returning the minted session id.
    fn new_session(&mut self, id: u64) -> String {
        self.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "session/new",
            "params": {"cwd": self.project, "mcpServers": []}
        }));
        let response = self.answer(id);
        assert!(
            response.get("error").is_none(),
            "session/new failed: {response}"
        );
        response["result"]["sessionId"]
            .as_str()
            .expect("session/new must mint a sessionId")
            .to_owned()
    }

    fn shutdown(mut self) -> String {
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait for cyrup");
        assert_eq!(
            status.code(),
            Some(0),
            "ACP-024: every stdin outcome exits 0.\nframes:\n{}",
            self.dump()
        );
        let mut stderr = String::new();
        if let Some(handle) = self.child.stderr.take() {
            let _ = BufReader::new(handle).read_line(&mut stderr);
        }
        stderr
    }
}

/// `<home>/.cyrup/agent/sessions/--<encoded cwd>--`, i.e. `cyrup_session::layout::encode_cwd`'s
/// default root, written out here because `cyrup-it` deliberately has no `[dependencies]`.
fn seeded_dir(home: &Path, project: &Path) -> PathBuf {
    let raw = project.to_string_lossy();
    let trimmed = raw.strip_prefix('/').unwrap_or(&raw);
    let encoded: String = trimmed
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':') {
                '-'
            } else {
                c
            }
        })
        .collect();
    home.join(".cyrup/agent/sessions")
        .join(format!("--{encoded}--"))
}

/// Write a complete, loadable transcript: a named session, one user message and one assistant
/// reply.
///
/// **Why this is seeded rather than produced.** `SessionManager::create` defers the file *"until
/// the first assistant message"* (pi's first-flush, `session-manager.ts:926-935`), and this suite
/// is credential-less by design, so no run here can ever produce one. Seeding is the only way to
/// reach `ACP-203`…`ACP-208` and `ACP-214`…`ACP-218` offline — and it is a fair instrument, because
/// the bytes below are exactly what `cyrup_session`'s own writer emits (the shapes are lifted from
/// `crates/cyrup-session/src/tests/deferred_context.rs`).
fn seed_session(home: &Path, project: &Path, id: &str, name: &str) -> PathBuf {
    let dir = seeded_dir(home, project);
    std::fs::create_dir_all(&dir).unwrap();
    let ts = "2026-09-05T07:00:00.000Z";
    let usage = json!({
        "input": 10, "output": 2, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 12,
        "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}
    });
    let lines = [
        json!({"type": "session", "version": 3, "id": id, "timestamp": ts, "cwd": project}),
        json!({"type": "session_info", "id": "aaaaaaa0", "parentId": Value::Null,
               "timestamp": ts, "name": name}),
        json!({"type": "message", "id": "aaaaaaa1", "parentId": Value::Null, "timestamp": ts,
               "message": {"role": "user", "content": [{"type": "text", "text": "what is 2+2"}],
                           "timestamp": 1_767_600_000_000u64}}),
        json!({"type": "message", "id": "aaaaaaa2", "parentId": "aaaaaaa1", "timestamp": ts,
               "message": {"role": "assistant", "content": [{"type": "text", "text": "4"}],
                           "api": "anthropic-messages", "provider": "anthropic", "model": "claude",
                           "usage": usage, "stopReason": "stop",
                           "timestamp": 1_767_600_000_000u64}}),
    ];
    let path = dir.join(format!("2026-09-05T07-00-00-000Z_{id}.jsonl"));
    let body = lines
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(&path, body + "\n").unwrap();
    path
}

const SEEDED_ID: &str = "01a07000-0000-7000-8000-0000000000aa";

// ------------------------------------------------------------------------------------------
// session/new: the advertised surface, and the command menu that follows the response
// ------------------------------------------------------------------------------------------

/// **ACP-062 / ACP-064 / ACP-069 / ACP-293** — `session/new` answers with the mode list and the
/// config options from one view read, and the command menu arrives **after** the response.
///
/// The ordering is upstream's `setTimeout(fn, 0)` and its stated reason, in the upstream author's
/// own words: *"some clients (e.g. Zed) will ignore notifications for an unknown sessionId. So we
/// must send this after the session/new response has been delivered."* `crate::HandlerOutcome` is
/// what makes that structural, and this is the assertion that it held on the wire.
///
/// The command set is also the `ACP-069`/`ACP-293` assertion that `available_commands` — not
/// `merge_commands(Vec::new())` — is what both handlers call: the seven built-ins plus whatever the
/// project catalog contributes, never the built-ins alone by accident.
#[test]
fn session_new_advertises_its_surface_and_then_its_commands() {
    // `ACP-063`'s `model` option is only advertised for a session with a non-empty catalog, and
    // `ACP-062`'s ladder is model-derived. This test used to pass only on a developer box whose
    // environment happened to carry real credentials, which is why the harness now scrubs those
    // and this asks for a model explicitly.
    let mut acp = Acp::start_with_reasoning_model();
    let session = acp.new_session(2);
    let response = acp.seen[acp.position_of_response(2)].clone();
    let result = &response["result"];

    // ACP-062 — the mode list is model-derived and its current value is the session's.
    let modes = &result["modes"];
    let ids: Vec<&str> = modes["availableModes"]
        .as_array()
        .expect("availableModes")
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert!(
        ids.contains(&"off") && ids.contains(&"medium"),
        "ACP-062: the thinking ladder must be advertised: {modes}"
    );
    assert!(
        modes["currentModeId"].is_string(),
        "ACP-062: currentModeId must be the session's own level: {modes}"
    );

    // ACP-064 — two options, `model` then `thought_level`, in that order.
    let options = result["configOptions"].as_array().expect("configOptions");
    let option_ids: Vec<&str> = options.iter().map(|o| o["id"].as_str().unwrap()).collect();
    assert_eq!(
        option_ids,
        vec!["model", "thought_level"],
        "ACP-064: the option order is load-bearing and is not enforced by the type"
    );
    // ACP-063 — `currentValue` is a MEMBER of `options`, never a `'default'` sentinel.
    let thinking = &options[1];
    let values: Vec<&str> = thinking["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert!(
        values.contains(&thinking["currentValue"].as_str().unwrap()),
        "ACP-063: currentValue must be a member of options: {thinking}"
    );

    // ACP-069 / ACP-293 — the menu, AFTER the response.
    let commands = acp.update("available_commands_update");
    let names: Vec<&str> = commands["availableCommands"]
        .as_array()
        .expect("availableCommands")
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for builtin in [
        "compact",
        "autocompact",
        "export",
        "session",
        "name",
        "steering",
        "follow-up",
    ] {
        assert!(
            names.contains(&builtin),
            "ACP-272: `/{builtin}` must be advertised: {names:?}"
        );
    }
    assert!(
        !names.contains(&"changelog"),
        "ACP-070: `/changelog` is cut, and the cut is a decision with a test: {names:?}"
    );

    assert!(
        acp.position_of_update("available_commands_update") > acp.position_of_response(2),
        "ACP-069: the command menu must follow the response — Zed drops notifications for a \
         sessionId it has not been told about yet.\nframes:\n{}",
        acp.dump()
    );

    // The notification is addressed to the session the response minted (`SessionScoped`).
    let addressed =
        acp.seen[acp.position_of_update("available_commands_update")]["params"]["sessionId"]
            .as_str()
            .unwrap()
            .to_owned();
    assert_eq!(addressed, session);
    acp.shutdown();
}

// ------------------------------------------------------------------------------------------
// session/prompt: the built-in dispatcher, the turn, and the cancel interleaving
// ------------------------------------------------------------------------------------------

/// **ACP-282 / ACP-284** — a `/session` prompt is intercepted above the turn queue and answered as
/// command output plus `end_turn`; it never reaches the model.
///
/// `ACP-284` pins the five-line shape. Only the four lines a credential-less session can produce
/// are asserted here; the token/cost lines are present but their values are trivially zero.
#[test]
fn a_builtin_prompt_is_dispatched_above_the_turn_queue() {
    let mut acp = Acp::start();
    let session = acp.new_session(2);

    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "/session"}]}
    }));
    let prefix = format!("Session: {session}\n");
    let chunk = acp.chunk_starting_with(&prefix);
    let text = chunk["content"]["text"].as_str().expect("a text chunk");
    assert!(
        text.starts_with(&prefix),
        "ACP-284: the first line is `Session: <id>`: {text}"
    );
    assert!(text.contains("\nMessages: "), "ACP-284: {text}");
    assert!(
        text.contains("\nCost: $"),
        "ACP-Q43: `${{:.3}}`, not JS number formatting: {text}"
    );

    let response = acp.answer(3);
    assert_eq!(
        response["result"]["stopReason"], "end_turn",
        "ACP-282: every built-in ends the turn: {response}"
    );
    // ACP-122 — the chunk is on the wire before the response, never behind it.
    assert!(
        acp.position_of_chunk(&prefix) < acp.position_of_response(3),
        "ACP-122: a response must never overtake a notification.\nframes:\n{}",
        acp.dump()
    );
    acp.shutdown();
}

/// **ACP-285 / ACP-077 / ACP-Q20** — `/name` mutates and emits nothing itself; the **event pump**
/// is the single emitter of `session_info_update`.
///
/// The assertion that matters is the count: exactly one update for one rename. A port that emits
/// from the setter *and* subscribes the pump produces two, and a port that emits from neither
/// produces a client whose title goes stale with no error anywhere.
#[test]
fn a_rename_produces_exactly_one_session_info_update_from_the_pump() {
    let mut acp = Acp::start();
    let session = acp.new_session(2);

    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "/name integration proof"}]}
    }));
    acp.answer(3);
    acp.drain(Duration::from_millis(1500));

    let chunk = acp.seen[acp.position_of_chunk("Session name set: ")]["params"]["update"].clone();
    assert_eq!(
        chunk["content"]["text"], "Session name set: integration proof",
        "ACP-285: the confirmation is byte-for-byte upstream's"
    );

    let titled_at = acp.position("a titled session_info_update", |f| {
        f["params"]["update"]["sessionUpdate"] == "session_info_update"
            && f["params"]["update"].get("title").is_some()
    });
    let info = acp.seen[titled_at]["params"]["update"].clone();
    assert_eq!(info["title"], "integration proof");

    // **ACP-122 / ACP-285** — and it is on the wire BEFORE the response to the prompt that caused
    // it. `ACP-Q20` routes every `session_info_update` through the event pump, which is a
    // different task from the one that answers a built-in above the turn queue (`ACP-282`), so
    // the notification lost that race every time: the observed order was
    // `agent_message_chunk` -> `{"stopReason":"end_turn"}` -> `session_info_update`, 9 runs of 9,
    // and a client that treats the prompt response as the end of the turn attributes the rename
    // to the next turn or drops it. `crate::commands::RenameEcho` is what closes it: the causer
    // emits the update in its own ordered output and the pump consumes the claim.
    assert!(
        titled_at < acp.position_of_response(3),
        "ACP-122: the rename must reach the client before the turn it belongs to is \
         answered.\nframes:\n{}",
        acp.dump()
    );
    assert!(
        titled_at < acp.position_of_chunk("Session name set: "),
        "ACP-285's verify order: exactly one `session_info_update`, THEN the confirmation \
         line.\nframes:\n{}",
        acp.dump()
    );
    let updated_at = info["updatedAt"]
        .as_str()
        .expect("ACP-204: an ISO-8601 updatedAt");
    assert!(
        updated_at.ends_with('Z') && updated_at.as_bytes()[10] == b'T',
        "ACP-204: `toISOString()` shape, not a hand-rolled calendar: {updated_at}"
    );

    let titled = acp
        .seen
        .iter()
        .filter(|f| {
            f["params"]["update"]["sessionUpdate"] == "session_info_update"
                && f["params"]["update"].get("title").is_some()
        })
        .count();
    assert_eq!(
        titled,
        1,
        "ACP-Q20: one rename, one notification — the setter emits nothing and the pump emits \
         once.\nframes:\n{}",
        acp.dump()
    );
    acp.shutdown();
}

/// **ACP-072 / ACP-075 / ACP-077** — `session/set_mode` answers `{}` and the pump pushes the
/// **applied** level, plus the whole re-derived option set.
///
/// A test asserting only that `{}` came back passes the broken version — which is why the applied
/// level is read out of the pushed `current_mode_update` and cross-checked against the re-derived
/// `config_option_update.currentValue`, the two places a clamp would disagree.
#[test]
fn set_mode_answers_empty_and_the_pump_reports_the_applied_level() {
    // The thinking ladder is model-derived: a session with no model, or with the non-reasoning
    // `faux` one, advertises only `off` and there is no applied level to disagree about.
    let mut acp = Acp::start_with_reasoning_model();
    let session = acp.new_session(2);

    // The pump's updates may arrive before OR after the response (see `update_since`).
    let mark = acp.seen.len();
    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/set_mode",
        "params": {"sessionId": session, "modeId": "high"}
    }));
    let response = acp.answer(3);
    assert_eq!(
        response["result"],
        json!({}),
        "ACP-072: the response is `{{}}`"
    );

    let mode = acp.update_since(mark, "current_mode_update");
    let applied = mode["currentModeId"]
        .as_str()
        .expect("currentModeId")
        .to_owned();

    let config = acp.update_since(mark, "config_option_update");
    let options = config["configOptions"].as_array().expect("configOptions");
    let thinking = options
        .iter()
        .find(|o| o["id"] == "thought_level")
        .expect("the thought_level option");
    assert_eq!(
        thinking["currentValue"].as_str(),
        Some(applied.as_str()),
        "ACP-075: the re-derived option set and the mode update must report the SAME applied \
         level — this is where a clamp would disagree with itself"
    );
    acp.shutdown();
}

/// **ACP-120 / ACP-210 / ACP-057** — a prompt for an id this connection never issued is
/// `Unknown sessionId: <id>` at `-32602`, byte-for-byte, **and the connection survives it**.
///
/// The survival half is `ACP-057`'s: `ConnectionTo::spawn`'s own doc is that *"if the spawned task
/// returns an error, the entire server will shut down"*, so a per-request failure that propagates
/// turns one bad request into a dead editor connection.
#[test]
fn an_unknown_session_is_invalid_params_and_the_connection_survives() {
    let mut acp = Acp::start();
    let session = acp.new_session(2);

    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": "01a07000-0000-7000-8000-00000000dead",
                   "prompt": [{"type": "text", "text": "x"}]}
    }));
    let response = acp.answer(3);
    assert_eq!(response["error"]["code"], -32602);
    assert_eq!(
        response["error"]["message"], "Unknown sessionId: 01a07000-0000-7000-8000-00000000dead",
        "ACP-210: built by hand so `From<ErrorCode>` cannot stamp `Invalid params` over it"
    );

    // ACP-291 — a malformed id is a DIFFERENT fact from an unknown one, and a client that cannot
    // tell them apart cannot tell its own bug from a stale history entry.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/delete",
        "params": {"sessionId": "../../etc/passwd"}
    }));
    let refused = acp.answer(4);
    assert_eq!(refused["error"]["code"], -32602);
    assert_ne!(
        refused["error"]["message"], "Unknown sessionId: ../../etc/passwd",
        "ACP-291: a hostile id is refused by the validator, not reported as a lookup miss"
    );

    // ACP-057 — and the connection still answers.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 5, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "/session"}]}
    }));
    let after = acp.answer(5);
    assert!(
        after.get("result").is_some(),
        "ACP-057: two bad requests must not cost the connection: {after}"
    );
    acp.shutdown();
}

/// **ACP-057** — `session/new` is built **off** the dispatch loop, so a request sent after it is
/// answered before it.
///
/// `ConnectionTo`'s own doc is unambiguous that the connection cannot process new messages while a
/// handler runs, and a session build is seconds of settings/resource/extension-host work. Awaiting
/// it inline would queue every later message behind it — including `session/cancel`, which is the
/// one message a user presses a button for.
///
/// [`super::acp_transport`] can only assert that the later request is answered *at all*, because
/// its pipe closes before the build finishes. Holding stdin open is what makes the ORDER visible.
#[test]
fn session_new_is_built_off_the_dispatch_loop() {
    let mut acp = Acp::start();
    let project = acp.project.clone();
    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": project, "mcpServers": []}
    }));
    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "authenticate",
        "params": {"methodId": "cyrup_terminal_login"}
    }));

    let auth = acp.answer(3);
    assert!(
        auth.get("error").is_none(),
        "ACP-014: authenticate is a successful no-op; an error reads as a failed login: {auth}"
    );
    let created = acp.answer(2);
    assert!(
        created.get("result").is_some(),
        "session/new failed: {created}"
    );

    assert!(
        acp.position_of_response(3) < acp.position_of_response(2),
        "ACP-057: the later `authenticate` must be answered first — otherwise the build is \
         holding the dispatch loop and a `session/cancel` would queue behind it.\nframes:\n{}",
        acp.dump()
    );
    acp.shutdown();
}

/// **ACP-121 / ACP-123 / ACP-153** — a `session/prompt` resolves exactly once, and a
/// `session/cancel` issued straight after it is *dispatched* before the prompt's response.
///
/// The dispatch-order half is the one that can only be seen here. `dispatch_prompt` returns
/// immediately and the turn owns the responder, so the cancel notification is processed while the
/// prompt is still in flight. If `session/prompt` were awaited inline in the handler, the cancel
/// would sit behind it in the dispatch loop and the user's stop button would do nothing until the
/// turn had already finished.
#[test]
fn a_prompt_settles_once_and_a_cancel_is_not_queued_behind_it() {
    let mut acp = Acp::start();
    let session = acp.new_session(2);

    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]}
    }));
    acp.send(json!({
        "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}
    }));

    // `ACP-121` / `ACP-126` — ANSWERED, not left as a spinner. This harness is credential-less
    // and has no model, so `AgentSession::prompt`'s preflight refuses with `NoModelSelected` and
    // `AcpFailure::classify` turns that into `auth_required` (-32000): the client is told to
    // configure a key, which is the whole reason `--terminal-login` exists. The assertion is on
    // the exact code rather than on "there is a result", because the previous form —
    // `response.get("result").is_some()` — could not hold in this harness at all and had never
    // run: `Acp::start` removes every provider key, so the only reachable outcome is this error.
    let response = acp.answer(3);
    assert_eq!(
        response["error"]["code"].as_i64(),
        Some(-32000),
        "ACP-126: a preflight refusal is an auth_required ERROR, never a fabricated end_turn: \
         {response}"
    );

    // ACP-121 — exactly once. A second response frame for id 3 is the double-respond the consuming
    // `Turn::settle` exists to make unrepresentable.
    acp.drain(Duration::from_secs(1));
    let answers = acp
        .seen
        .iter()
        .filter(|f| f.get("id").and_then(Value::as_u64) == Some(3))
        .count();
    assert_eq!(
        answers,
        1,
        "ACP-121: a turn resolves EXACTLY once.\nframes:\n{}",
        acp.dump()
    );

    // ACP-159 — and cancelling again, with nothing running, is a legal no-op that answers nothing.
    acp.send(json!({
        "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}
    }));
    acp.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "/session"}]}
    }));
    assert!(
        acp.answer(4).get("result").is_some(),
        "ACP-159: an idle cancel must not poison the next turn"
    );
    acp.shutdown();
}

/// **ACP-022, at the wire.** A run that fails must NOT be answered `stopReason: "end_turn"`.
///
/// This is the defect the field report reproduced three ways (a real Bedrock 403, an injected 401,
/// an injected 500 after a tool result): the editor rendered a successful, empty turn while the
/// JSONL recorded `stopReason='error'`. `crates/cyrup-acp/src/turn.rs`'s unit tests drive the
/// `AgentEnd`/`AgentSettled` pair directly; only here is the whole path — a real
/// `AgentSession::prompt`, a real provider failure, a real `session/prompt` response frame —
/// under test.
///
/// The scripted `faux` provider with nothing queued answers `StopReason::Error` /
/// `"No more faux responses queued"`, which is a genuine terminal run failure produced offline.
#[test]
fn a_failing_run_is_an_error_response_not_an_empty_end_turn() {
    let mut acp = Acp::start_scripted();
    let session = acp.new_session(2);

    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]}
    }));
    let response = acp.answer(3);

    assert!(
        response.get("result").is_none(),
        "ACP-022: a run whose terminal message is `stopReason: error` must not resolve the \
         prompt successfully — an `end_turn` with no content is a turn the user reads as \
         complete and empty: {response}"
    );
    let error = &response["error"];
    assert_eq!(
        error["code"].as_i64(),
        Some(-32603),
        "a non-auth provider failure is Internal: {response}"
    );
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|m| m.contains("No more faux responses queued")),
        "the provider's own sentence is what reaches the client: {response}"
    );

    // ACP-121 — still exactly once, on the failure path too.
    acp.drain(Duration::from_secs(1));
    let answers = acp
        .seen
        .iter()
        .filter(|f| f.get("id").and_then(Value::as_u64) == Some(3))
        .count();
    assert_eq!(answers, 1, "ACP-121:\nframes:\n{}", acp.dump());

    // ACP-057 — and the connection survives it: the next request is answered.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "/session"}]}
    }));
    assert!(
        acp.answer(4).get("result").is_some(),
        "ACP-057: a failed turn must not close the connection"
    );
    acp.shutdown();
}

/// **ACP-123 / ACP-153** — a `session/cancel` sent straight after a `session/prompt` is
/// *dispatched* while that prompt is still in flight.
///
/// This is the half that can only be seen against a real run: `dispatch_prompt` returns
/// immediately and the turn owns the responder, so the notification is processed before the
/// prompt's response is written. If `session/prompt` were awaited inline in the handler the cancel
/// would sit behind it in the dispatch loop and the user's stop button would do nothing until the
/// turn had already finished.
///
/// The assertion is on the *response order*, not on the stop reason: whether the cancel lands
/// before or after the (very fast) scripted run settles is a race, and pinning `cancelled` here
/// would make the test flaky. What is not a race is that the connection kept dispatching.
#[test]
fn a_cancel_is_dispatched_while_the_prompt_is_still_in_flight() {
    let mut acp = Acp::start_scripted();
    let session = acp.new_session(2);

    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]}
    }));
    acp.send(json!({
        "jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": session}
    }));
    // A request issued AFTER the cancel. If the dispatch loop were blocked inside the prompt,
    // neither this nor the cancel could be processed until the turn ended — and this response
    // would then arrive after the prompt's.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/list", "params": {}
    }));

    acp.answer(4);
    acp.answer(3);
    assert!(
        acp.position_of_response(4) < acp.position_of_response(3),
        "ACP-153: the later `session/list` must be answered first — otherwise the dispatch loop \
         is held by the prompt and a `session/cancel` cannot reach the turn.\nframes:\n{}",
        acp.dump()
    );

    acp.drain(Duration::from_secs(1));
    assert_eq!(
        acp.seen
            .iter()
            .filter(|f| f.get("id").and_then(Value::as_u64) == Some(3))
            .count(),
        1,
        "ACP-121: a cancelled turn still resolves EXACTLY once.\nframes:\n{}",
        acp.dump()
    );
    acp.shutdown();
}

/// **ACP-219 / ACP-224** — deleting the session the client is *currently in*.
///
/// The critical this unit is rated for is silent data loss: `DiskStore` holds an `O_APPEND` fd, so
/// unlinking the live session's file without disposing it first leaves the session running and
/// appending every later turn to an inode no listing, no `session/load` and no user can reach —
/// and nothing errors. `SessionManager::delete_session` takes the session out of the slot and
/// disposes it (through `LiveSession::dispose_and_take_path`, which is the type-level guarantee
/// that the two cannot be reordered) before anything touches the file.
///
/// The scripted provider is what makes this reachable offline: the file is deferred until the
/// first assistant message, so a credential-less harness never puts one on disk to delete.
///
/// `ACP-224`'s pinned consequence is asserted too — a following `session/prompt` gets
/// `Unknown sessionId` rather than resurrecting the file, which is where cyrup deliberately
/// differs from pi-acp.
#[test]
fn deleting_the_live_session_removes_its_file_and_leaves_no_stub() {
    let mut acp = Acp::start_scripted();
    let session = acp.new_session(2);

    // One turn, so the transcript is flushed. The run FAILS (nothing is queued in the faux
    // provider) and that is fine here — an errored assistant turn is still an assistant turn, and
    // it is what materialises the file.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "hello"}]}
    }));
    acp.answer(3);

    let dir = seeded_dir(&acp.home, &acp.project);
    let file = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("no session dir at {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(&session) && n.ends_with(".jsonl"))
        })
        .unwrap_or_else(|| panic!("no transcript for {session} in {}", dir.display()));

    acp.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/delete",
        "params": {"sessionId": session}
    }));
    let deleted = acp.answer(4);
    assert_eq!(
        deleted["result"],
        json!({}),
        "ACP-218: the response is upstream's empty object: {deleted}"
    );
    assert!(
        !file.exists(),
        "ACP-219: the file is gone: {}",
        file.display()
    );

    // ACP-224 — a following prompt for the deleted id is `Unknown sessionId`, not a resurrection.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 5, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "hello again"}]}
    }));
    let after = acp.answer(5);
    assert_eq!(after["error"]["code"].as_i64(), Some(-32602), "{after}");
    assert!(
        after["error"]["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("Unknown sessionId: ")),
        "ACP-210's message, byte-for-byte: {after}"
    );

    // ACP-219's own verify: nothing recreated the file behind the delete — not the disposed
    // session, not the refused prompt.
    acp.drain(Duration::from_millis(500));
    assert!(
        !file.exists(),
        "ACP-219: no headerless stub reappeared at {}",
        file.display()
    );

    // ACP-218 — and deleting it again is a legal, idempotent success.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 6, "method": "session/delete",
        "params": {"sessionId": session}
    }));
    assert_eq!(acp.answer(6)["result"], json!({}));
    acp.shutdown();
}

/// **ACP-066 / ACP-068 / ACP-081** — the startup prelude, and the frame order it must arrive in.
///
/// The ordering assertion is on **raw frame order**, which is the whole of `ACP-068`: upstream
/// needs a `setTimeout(…, 0)` because in TypeScript the response is emitted by returning, and the
/// cut of that timer is only correct because `Responder::respond` and
/// `ConnectionTo::send_notification` enqueue on the same channel from the same task. A refactor
/// that answers `session/new` from a different task breaks this silently, and this is what says so.
#[test]
fn the_startup_prelude_follows_the_session_new_response() {
    let mut acp = Acp::start();
    // Something to report. An empty project has no context, no skills, no prompts, no extensions
    // and no custom themes, and `ACP-081` then suppresses the prelude entirely — which is its own
    // assertion, below.
    std::fs::write(acp.project.join("AGENTS.md"), "# house rules\n").unwrap();

    let session = acp.new_session(2);
    assert!(!session.is_empty());

    let prelude = acp.chunk_starting_with("## ");
    let text = prelude["content"]["text"].as_str().expect("a text chunk");
    assert!(
        text.starts_with("## Context\n- AGENTS.md"),
        "ACP-066: the inventory is `## Heading` + `- item`, Context comes first (pi's order), and \
         a context file inside the cwd is named relative to it rather than by absolute path: \
         {text:?}"
    );
    assert!(
        !text.contains("## Themes"),
        "ACP-066: a section with nothing in it emits nothing at all, not a bare heading — this \
         hermetic HOME has no custom themes: {text:?}"
    );
    // The native built-ins are loaded in every run, so the Extensions block is always present and
    // always after Context. That pins pi's section ORDER, which the renderer must not reshuffle.
    let context_at = text.find("## Context").expect("a context block");
    let extensions_at = text
        .find("## Extensions")
        .unwrap_or_else(|| panic!("the native extensions are always loaded: {text:?}"));
    assert!(context_at < extensions_at, "pi's order: {text:?}");

    // ACP-069 — the command menu is the other follow-up, and it is also after the response.
    acp.update("available_commands_update");
    assert!(
        acp.position_of_response(2) < acp.position_of_chunk("## "),
        "ACP-068: the prelude must NOT overtake the response — some clients drop a notification \
         for a sessionId they have not been told about yet.\nframes:\n{}",
        acp.dump()
    );
    assert!(
        acp.position_of_response(2) < acp.position_of_update("available_commands_update"),
        "ACP-069: and neither may the command menu.\nframes:\n{}",
        acp.dump()
    );
    acp.shutdown();
}

/// **ACP-066** — an empty project still reports the session's own inventory, and reports exactly
/// one prelude.
///
/// `ACP-081`'s suppression rule (an all-empty inventory emits no chunk at all, where upstream
/// emits one containing a single newline) is **not** assertable here and its unit test is
/// `cyrup_acp::startup::tests::a_bare_project_produces_no_prelude_at_all`: the native built-in
/// extensions are compiled into the binary, so `## Extensions` is never empty and the wire always
/// carries a prelude. What IS assertable here is the other half — that a bare project's prelude
/// contains the blocks it can fill and none of the ones it cannot, and that there is exactly one.
#[test]
fn a_bare_project_reports_only_the_blocks_it_can_fill() {
    let mut acp = Acp::start();
    acp.new_session(2);
    let text = acp.chunk_starting_with("## ")["content"]["text"]
        .as_str()
        .expect("a text chunk")
        .to_owned();
    assert!(
        text.contains("## Extensions"),
        "the native built-ins are always loaded: {text:?}"
    );
    assert!(
        !text.contains("## Context") && !text.contains("## Themes"),
        "ACP-066: an empty section emits nothing at all — this project has no AGENTS.md and this \
         HOME has no custom themes: {text:?}"
    );

    // Exactly one prelude: `HandlerOutcome::follow_up` is consumed once, so upstream's
    // `startupInfoSent` flag has no counterpart and cannot get out of step.
    acp.update("available_commands_update");
    acp.drain(Duration::from_millis(500));
    let preludes = acp
        .seen
        .iter()
        .filter(|f| {
            f["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
                && f["params"]["update"]["content"]["text"]
                    .as_str()
                    .is_some_and(|t| t.starts_with("## "))
        })
        .count();
    assert_eq!(
        preludes,
        1,
        "one session, one prelude.\nframes:\n{}",
        acp.dump()
    );
    acp.shutdown();
}

// ------------------------------------------------------------------------------------------
// session/list, session/load, session/delete
// ------------------------------------------------------------------------------------------

/// **ACP-217** — the whole of `session/load`'s ordering, which is the reason it has its own driver
/// (`SessionManager::handle_load`) rather than going through `crate::respond_then_notify`.
///
/// Every replay notification must be on the wire **before** the response, and
/// `available_commands_update` **after** it. `respond_then_notify` writes the response first by
/// construction — correct for `session/new`, wrong here — and `LoadSessionResponse` names no
/// session, so `SessionScoped` yields `None` and a follow-up would not be addressable at all.
/// Both facts are `lib.rs`'s and neither is a defect there; this is the assertion that the load
/// path does not go through it.
///
/// Also **ACP-214** (user/assistant text replay, in transcript order) and **ACP-203**…**ACP-207**
/// (the listing projection) against the same seeded transcript.
#[test]
fn session_load_replays_before_its_response_and_advertises_after_it() {
    let mut acp = Acp::start();
    let (home, project) = (acp.home.clone(), acp.project.clone());
    let path = seed_session(&home, &project, SEEDED_ID, "seeded proof session");
    assert!(path.exists());

    // ACP-203 / ACP-205 / ACP-206 — the projection: id, absolute cwd, title, ISO-8601 updatedAt.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/list", "params": {"cwd": project}
    }));
    let listed = acp.answer(2);
    let rows = listed["result"]["sessions"].as_array().expect("sessions");
    assert_eq!(rows.len(), 1, "the seeded session must be found: {listed}");
    assert_eq!(rows[0]["sessionId"], SEEDED_ID);
    assert_eq!(rows[0]["cwd"], project.to_string_lossy().as_ref());
    assert_eq!(
        rows[0]["title"], "seeded proof session",
        "ACP-205: the `session_info` name wins over the first user message"
    );
    // ACP-208 — one page, so no cursor; `_meta` is still `{}` rather than absent.
    assert!(
        listed["result"].get("nextCursor").is_none(),
        "ACP-208: `None` is an ABSENT key under `skip_serializing_none`: {listed}"
    );
    assert_eq!(listed["result"]["_meta"], json!({}));

    // ACP-217 — the load itself.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/load",
        "params": {"sessionId": SEEDED_ID, "cwd": project, "mcpServers": []}
    }));
    let response = acp.answer(3);
    assert!(
        response.get("error").is_none(),
        "session/load failed: {response}"
    );
    // ACP-062 — a load advertises the same one-read surface a new session does.
    assert!(
        response["result"]["modes"]["availableModes"].is_array(),
        "ACP-062: `session/load` must carry the mode list too: {response}"
    );
    acp.update("available_commands_update");

    // ACP-214 — the transcript, in order, before the response.
    let user = acp.position_of_text_update("user_message_chunk", "what is 2+2");
    let agent = acp.position_of_text_update("agent_message_chunk", "4");
    let settled = acp.position_of_response(3);
    let commands = acp.position_of_update("available_commands_update");
    assert!(
        user < agent,
        "ACP-214: replay is in transcript order.\nframes:\n{}",
        acp.dump()
    );
    assert!(
        agent < settled,
        "ACP-217: EVERY replay notification precedes the response.\nframes:\n{}",
        acp.dump()
    );
    assert!(
        settled < commands,
        "ACP-217: the command advertisement follows it.\nframes:\n{}",
        acp.dump()
    );
    assert_eq!(
        acp.seen[user]["params"]["update"]["content"]["text"],
        "what is 2+2"
    );
    assert_eq!(acp.seen[agent]["params"]["update"]["content"]["text"], "4");

    // ACP-218 — delete answers the literal `{}` and the session is gone from the listing.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 4, "method": "session/delete", "params": {"sessionId": SEEDED_ID}
    }));
    assert_eq!(
        acp.answer(4)["result"],
        json!({}),
        "ACP-Q36: `{{}}`, with no `_meta` audit trail"
    );
    acp.send(json!({
        "jsonrpc": "2.0", "id": 5, "method": "session/delete", "params": {"sessionId": SEEDED_ID}
    }));
    assert_eq!(
        acp.answer(5)["result"],
        json!({}),
        "ACP-218: deleting an already-deleted session is success, not an error"
    );
    assert!(!path.exists(), "ACP-219: the file itself must be gone");

    acp.send(json!({
        "jsonrpc": "2.0", "id": 6, "method": "session/list", "params": {"cwd": project}
    }));
    assert_eq!(
        acp.answer(6)["result"]["sessions"]
            .as_array()
            .unwrap()
            .len(),
        0,
        "ACP-219: and no headerless stub reappeared under the live session"
    );
    acp.shutdown();
}

/// The bound on an answer the `ACP-014` tests wait for: every request here is answered at once or
/// never, so this only has to outlast a cold debug binary's scheduling.
const ANSWER_WITHIN: Duration = Duration::from_secs(15);

/// **ACP-014** — a method that this port does not serve is answered exactly as pi-acp's SDK answers
/// one (`@agentclientprotocol/sdk` 0.26.0 `RequestError.methodNotFound`): `-32601`,
/// `"Method not found": <method>`, data `{ method }`.
///
/// The row expected these to hang (a request carrying a `sessionId` retained forever); measured, they
/// did not — the agent side's last resort is `Client`'s default, which never retries — and the wait
/// here is bounded anyway, so a regression to a hang fails within [`ANSWER_WITHIN`]. The sibling
/// `session/list`, sent after them on the same connection, must be answered too, so a missing
/// answer cannot be a transport that never started.
#[test]
fn a_declined_method_is_answered_and_the_connection_still_serves() {
    let mut acp = Acp::start();
    let session = acp.new_session(2);
    let declined = cyrup_acp::connection::DECLINED_METHODS;
    for (id, method) in (10..).zip(declined) {
        acp.send(json!({
            "jsonrpc": "2.0", "id": id, "method": method,
            "params": {"sessionId": session}
        }));
    }
    acp.send(json!({"jsonrpc": "2.0", "id": 5, "method": "session/list", "params": {}}));
    let ids: Vec<u64> = std::iter::once(5)
        .chain((10..).take(declined.len()))
        .collect();
    let answered = acp.answers_within(&ids, ANSWER_WITHIN);

    let sibling = answered
        .get(&5)
        .unwrap_or_else(|| panic!("the sibling session/list was not answered:\n{}", acp.dump()));
    assert!(sibling.get("result").is_some(), "{sibling}");
    for (id, method) in (10..).zip(declined) {
        let frame = answered.get(&id).unwrap_or_else(|| {
            panic!(
                "ACP-014: {method} (id {id}) was never answered while the sibling was:\n{}",
                acp.dump()
            )
        });
        assert_eq!(frame["error"]["code"], -32601, "{frame}");
        assert_eq!(
            frame["error"]["message"],
            format!("\"Method not found\": {method}"),
            "{frame}"
        );
        assert_eq!(
            frame["error"]["data"],
            json!({ "method": method }),
            "{frame}"
        );
    }
    acp.shutdown();
}

/// **ACP-014's completeness guard** — every agent method the ACP schema declares is ANSWERED, and
/// only the ones this port declines on purpose are answered `-32601`.
///
/// **Where the list comes from.** Not from this file: [`cyrup_acp::connection::schema_agent_methods`]
/// serializes the schema crate's own `AGENT_METHOD_NAMES`, whose fields are exactly the methods
/// compiled into this build. Each is sent as a request carrying a `sessionId` (an unknown one, so
/// no live session is touched) — the shape the row feared an SDK would retain unanswered.
///
/// **What makes it fail.**
/// - A 17th ungated method in the schema (a `agent-client-protocol-schema` upgrade): it appears in
///   `AGENT_METHOD_NAMES`, is sent, and is answered `-32601` by the catch-all — but it is not in
///   [`cyrup_acp::connection::DECLINED_METHODS`], so this fails naming it: serve it, or decline it
///   on purpose by adding it there (with pi-acp's behaviour for it).
/// - Turning on `unstable_session_fork` (or `unstable_llm_providers`): `session/fork` (or the three
///   `providers/*`) enter `AGENT_METHOD_NAMES` and fail the same way.
/// - Any schema method left unanswered (an SDK whose agent side retains an unclaimed request, which
///   the row feared and 2.1.0 does not do): it is listed, within [`ANSWER_WITHIN`] rather than
///   hanging the suite.
/// - A name in `DECLINED_METHODS` or `NOTIFICATION_METHODS` the schema no longer declares.
/// - A default log filter that lets the SDK's `Handler errored` line through (`ACP-304`): seven of
///   these requests are answered `Invalid params`, the line for each is tens of KiB, and this
///   harness never drains the agent's stderr — so the agent blocks writing it and answers nothing,
///   which is how this test first found it.
///
/// The last request, `session/list`, is the sibling: it must be answered too, so a missing answer
/// cannot be a transport that never started.
#[test]
fn every_agent_method_the_schema_declares_is_answered() {
    let declared = cyrup_acp::connection::schema_agent_methods();
    assert!(
        declared.len() >= 16,
        "the schema's method list could not be read: {declared:?}"
    );
    for name in cyrup_acp::connection::DECLINED_METHODS
        .iter()
        .chain(cyrup_acp::connection::NOTIFICATION_METHODS.iter())
    {
        assert!(
            declared.iter().any(|method| method == name),
            "{name} is declined or a notification here but the schema no longer declares it"
        );
    }

    let mut acp = Acp::start();
    let unknown = "01a07000-0000-7000-8000-00000000c10e";
    let mut ids = Vec::new();
    for (index, method) in declared.iter().enumerate() {
        let id = 100 + index as u64;
        acp.send(json!({
            "jsonrpc": "2.0", "id": id, "method": method,
            "params": {"sessionId": unknown}
        }));
        ids.push(id);
    }
    let sibling = 99;
    acp.send(json!({"jsonrpc": "2.0", "id": sibling, "method": "session/list", "params": {}}));
    ids.push(sibling);

    let answered = acp.answers_within(&ids, ANSWER_WITHIN);
    if !answered.contains_key(&sibling) {
        // The agent's stderr is never drained here, so an agent that logs enough blocks on it;
        // its size is the first thing to look at (`ACP-304`).
        let _ = acp.child.kill();
        let mut err = String::new();
        if let Some(mut handle) = acp.child.stderr.take() {
            use std::io::Read as _;
            let _ = handle.read_to_string(&mut err);
        }
        eprintln!(
            "agent stderr ({} bytes), head:\n{}",
            err.len(),
            err.get(..2000).unwrap_or(&err)
        );
    }
    assert!(
        answered.contains_key(&sibling),
        "the sibling session/list was not answered, so nothing below is evidence; sent {:?}, \
         answered {:?}",
        declared,
        answered
            .iter()
            .map(|(id, frame)| (*id, frame.get("error").map(|e| e["code"].clone())))
            .collect::<Vec<_>>()
    );
    let mut unanswered = Vec::new();
    let mut undeclared_not_found = Vec::new();
    for (index, method) in declared.iter().enumerate() {
        let id = 100 + index as u64;
        match answered.get(&id) {
            None => unanswered.push(method.clone()),
            Some(frame) => {
                let not_found = frame["error"]["code"] == -32601;
                let excused = cyrup_acp::connection::DECLINED_METHODS.contains(&method.as_str())
                    || cyrup_acp::connection::NOTIFICATION_METHODS.contains(&method.as_str());
                if not_found && !excused {
                    undeclared_not_found.push(method.clone());
                }
            }
        }
    }
    assert!(
        unanswered.is_empty(),
        "ACP-014: these schema methods were never answered: {unanswered:?}"
    );
    assert!(
        undeclared_not_found.is_empty(),
        "these schema methods are answered method-not-found but are not declined on purpose — \
         serve them, or add them to cyrup_acp::connection::DECLINED_METHODS: \
         {undeclared_not_found:?}"
    );
    acp.shutdown();
}

// ------------------------------------------------------------------------------------------
// The MCP servers of a session
// ------------------------------------------------------------------------------------------

/// An MCP server that writes down what it was started with, and each method it is asked, in the
/// file `$1`. It has the one tool `echo`.
#[cfg(unix)]
const MCP_SERVER: &str = r#"
printf 'argument %s\ntoken %s\n' "$2" "$TOKEN" >> "$1"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  version=$(printf '%s' "$line" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
  printf '%s\n' "$line" | sed -n 's/.*"method":"\([^"]*\)".*/\1/p' >> "$1"
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id" "$version" ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
    *'"method":"tools/call"'*)
      printf '%s\n' "$line" >> "$1"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echoed"}]}}\n' "$id" ;;
  esac
done
"#;

/// The editor's entry for an [`MCP_SERVER`] that writes in `log`.
#[cfg(unix)]
fn mcp_server(name: &str, log: &Path) -> Value {
    json!({
        "name": name,
        "command": "/bin/sh",
        "args": ["-c", MCP_SERVER, "sh", log, "${HOME}"],
        "env": [{"name": "TOKEN", "value": "!echo ran"}],
    })
}

/// What a server wrote in `log`, once it was asked for its tools.
#[cfg(unix)]
fn listed(log: &Path) -> String {
    let started = std::time::Instant::now();
    loop {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.contains("tools/list") {
            return text;
        }
        assert!(started.elapsed() < WAIT, "the server was not asked: {text}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Give the user a server of their own, in the file that every MCP client reads.
#[cfg(unix)]
fn configure_home_server(home: &Path, log: &Path) {
    let dir = home.join(".config/mcp");
    std::fs::create_dir_all(&dir).unwrap();
    let config = json!({"mcpServers": {"home": {
        "command": "/bin/sh", "args": ["-c", MCP_SERVER, "sh", log, "home"], "lifecycle": "eager",
    }}});
    std::fs::write(dir.join("mcp.json"), config.to_string()).unwrap();
}

/// The servers that the editor sends with a session are started with exactly the values it sent,
/// and an open session goes on with another list when the editor resumes it with one. With
/// `CYRUP_NO_MCP_FILES`, a server from the user's own files is not started.
#[cfg(unix)]
#[test]
fn a_session_has_the_mcp_servers_the_editor_gives_it() {
    let mut acp = Acp::start_with(&[], &[("CYRUP_NO_MCP_FILES", "1")]);
    let log = |name: &str| acp.home.join(name);
    let (home_log, first, second) = (log("home.log"), log("first.log"), log("second.log"));
    configure_home_server(&acp.home, &home_log);

    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": acp.project, "mcpServers": [mcp_server("first", &first)]}
    }));
    let response = acp.answer(2);
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    let seen = listed(&first);
    assert!(
        seen.starts_with("argument ${HOME}\ntoken !echo ran\n"),
        "the values are the editor's, not a configuration: {seen}"
    );

    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/resume",
        "params": {
            "sessionId": session, "cwd": acp.project,
            "mcpServers": [mcp_server("second", &second)]
        }
    }));
    let response = acp.answer(3);
    assert!(response.get("error").is_none(), "{response}");
    listed(&second);
    let starts = |log: &Path| {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        text.matches("argument ").count()
    };
    assert_eq!(
        starts(&first),
        1,
        "the server that was taken away stays away"
    );
    assert_eq!(starts(&home_log), 0, "the user's own server was started");
    acp.shutdown();
}

/// An editor learns how the servers of a session are doing, those that do not work too. Without the
/// `mcp` tool, a server that failed before is tried again in each session, as nothing else would.
#[cfg(unix)]
#[test]
fn an_editor_learns_which_mcp_server_does_not_work() {
    let env = [("CYRUP_NO_MCP_FILES", "1"), ("CYRUP_MCP_DIRECT_ONLY", "1")];
    let mut acp = Acp::start_with(&[], &env);
    let log = acp.home.join("works.log");
    let broken = json!({"name": "broken", "command": "/no/such/program", "args": [], "env": []});
    let mut session = Value::Null;
    for id in [2, 4] {
        acp.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "session/new",
            "params": {"cwd": acp.project, "mcpServers": [mcp_server("works", &log), broken]}
        }));
        session = acp.answer(id)["result"]["sessionId"].clone();
        acp.send(json!({
            "jsonrpc": "2.0", "id": id + 1, "method": "_cyrup/session/mcp_servers",
            "params": {"sessionId": session}
        }));
        let answer = acp.answer(id + 1);
        let servers = &answer["result"]["servers"];
        // It told its tools, and connects again when the model uses one.
        let works = json!({"name": "works", "status": "idle"});
        assert_eq!(servers[0], works, "{answer}");
        assert_eq!(servers[1]["name"], "broken", "{answer}");
        assert_eq!(servers[1]["status"], "failed", "{answer}");
        let error = servers[1]["error"].as_str().unwrap();
        assert!(!error.is_empty(), "{answer}");
    }
    acp.send(json!({
        "jsonrpc": "2.0", "id": 6, "method": "_cyrup/session/mcp_sign_in",
        "params": {"sessionId": session, "name": "works"}
    }));
    let answer = acp.answer(6);
    assert!(answer["error"]["message"].is_string(), "{answer}");
    acp.shutdown();
}

/// A chat whose model is gone opens with another one, and the editor says so before the next prompt.
#[test]
fn an_editor_hears_that_the_model_of_a_chat_is_gone() {
    let mut acp = Acp::start_for(
        json!({"session": {"notices": {}}}),
        &["--offline"],
        &[("ANTHROPIC_API_KEY", "cyrup-it-placeholder-never-sent")],
    );
    let id = SEEDED_ID;
    seed_session(&acp.home, &acp.project, id, "old");
    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/load",
        "params": {"sessionId": id, "cwd": acp.project, "mcpServers": []}
    }));
    let answer = acp.answer(2);
    assert!(answer.get("error").is_none(), "{answer}");
    let text = acp.update("notice");
    assert!(
        text.to_string().contains("Could not restore model"),
        "{text}"
    );
    acp.shutdown();
}

/// An editor can have the model see its own instructions and tools and nothing of cyrup's: no
/// built-in tool, no `mcp` tool, no `/` command that it did not name. It learns what fills the
/// context, and says when the chat is compacted, also while the chat is open.
#[cfg(unix)]
#[test]
fn the_model_sees_only_what_the_editor_gave_it() {
    let mut acp = Acp::start_with(
        &[
            "--no-extensions",
            "-e",
            "builtin:mcp",
            "--no-builtin-tools",
            "--model",
            "faux/faux-1",
            "--offline",
        ],
        &[
            ("CYRUP_NO_MCP_FILES", "1"),
            ("CYRUP_MCP_DIRECT_ONLY", "1"),
            ("CYRUP_ACP_COMMANDS", "compact"),
        ],
    );
    let log = acp.home.join("editor.log");
    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {
            "cwd": acp.project,
            "mcpServers": [mcp_server("editor", &log)],
            "systemPrompt": {
                "mode": "override",
                "content": [{"type": "text", "text": "You live in an editor."}],
            },
            "_meta": {"cyrup": {"compactAt": {"tokens": 1000}}},
        }
    }));
    let response = acp.answer(2);
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    let commands = acp.update("available_commands_update");
    let names: Vec<_> = commands["availableCommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|command| command["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["compact"]);

    // The first prompt waits for the server, and `/export` is a prompt like any other here. The
    // scripted model has no answer to it.
    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "/export"}]}
    }));
    acp.answer(3);
    let files: Vec<_> = std::fs::read_dir(&acp.project).unwrap().collect();
    assert!(files.is_empty(), "{files:?}");

    let context = |acp: &mut Acp, id: u64| {
        acp.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "_cyrup/session/context",
            "params": {"sessionId": session}
        }));
        acp.answer(id)["result"].clone()
    };
    let seen = context(&mut acp, 4);
    assert_eq!(seen["tools"], 0, "{seen}");
    assert_eq!(seen["servers"][0]["name"], "editor", "{seen}");
    assert_eq!(seen["servers"][0]["tools"], 1, "{seen}");
    assert_eq!(seen["servers"][1], Value::Null, "{seen}");
    assert_eq!(seen["compactAt"], 1000, "{seen}");
    assert!(seen["messages"].as_u64().unwrap() > 0, "{seen}");
    assert!(seen["total"]["cacheRead"].is_u64(), "{seen}");
    assert!(seen.get("used").is_some(), "{seen}");
    // cyrup's own instructions take more than a thousand.
    assert!(seen["instructions"].as_u64().unwrap() < 200, "{seen}");

    acp.send(json!({
        "jsonrpc": "2.0", "id": 5, "method": "_cyrup/session/compact_at",
        "params": {"sessionId": session, "compactAt": {"percent": 50}}
    }));
    assert_eq!(acp.answer(5)["result"], json!({}));
    let seen = context(&mut acp, 6);
    assert_eq!(
        seen["compactAt"],
        seen["contextWindow"].as_u64().unwrap() / 2,
        "{seen}"
    );

    let dir = seeded_dir(&acp.home, &acp.project);
    let file = std::fs::read_dir(dir).unwrap().next().unwrap().unwrap();
    let transcript = std::fs::read_to_string(file.path()).unwrap();
    assert!(
        transcript.contains("You live in an editor."),
        "{transcript}"
    );
    acp.shutdown();
}

/// A subagent is a process of its own, and still has the editor's server, instructions and role, and
/// none of the tools that the editor turned off. The server hears which subagent calls it.
#[cfg(unix)]
#[test]
fn a_subagent_has_what_the_editor_gave_the_chat() {
    use crate::support::fake_openai::{FakeOpenAi, Turn};

    let call = |name: &str, arguments: Value| Turn::Tools(vec![(name.to_owned(), arguments)]);
    let model = FakeOpenAi::start(vec![
        call(
            "subagent",
            json!({"agent": "scout", "task": "Look around."}),
        ),
        call("editor_echo", json!({})),
        Turn::text("It is all there."),
    ]);
    let tmp = TempDir::new().unwrap();
    model.write_models_json(tmp.path());
    let mut args = vec!["--offline", "--provider", "fake", "--model", "m1"];
    args.extend(["--no-extensions", "-e", "builtin:mcp", "--no-builtin-tools"]);
    args.extend(["-e", "builtin:subagents"]);
    let mut acp = Acp::start_for(
        json!({"subagents": {}}),
        &args,
        &[
            ("CYRUP_AGENT_DIR", tmp.path().to_str().unwrap()),
            ("CYRUP_SUBAGENTS", "1"),
            ("CYRUP_NO_MCP_FILES", "1"),
            ("CYRUP_MCP_DIRECT_ONLY", "1"),
        ],
    );
    let log = acp.home.join("editor.log");
    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {
            "cwd": acp.project,
            "mcpServers": [mcp_server("editor", &log)],
            "systemPrompt": {
                "mode": "append",
                "content": [{"type": "text", "text": "You live in an editor."}],
            },
            "_meta": {"cyrup": {"agents": [{
                "name": "scout", "description": "Looks", "systemPrompt": "You are the scout.",
            }]}},
        }
    }));
    let response = acp.answer(2);
    let session = response["result"]["sessionId"].as_str().unwrap().to_owned();
    acp.send(json!({
        "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
        "params": {"sessionId": session, "prompt": [{"type": "text", "text": "Go."}]}
    }));
    acp.answer(3);

    let requests = model.requests();
    let of_subagent = requests.get(1).expect("the subagent asked the model");
    let text = of_subagent.to_string();
    assert!(text.contains("You live in an editor."), "{text}");
    assert!(text.contains("You are the scout."), "{text}");
    let tools: Vec<_> = of_subagent["tools"].as_array().unwrap().iter().collect();
    let has = |name: &str| tools.iter().any(|tool| tool["function"]["name"] == name);
    assert!(has("editor_echo"), "{tools:?}");
    for cyrups in ["read", "bash", "edit", "write", "mcp"] {
        assert!(!has(cyrups), "{cyrups}: {tools:?}");
    }

    let shown = acp.update_since(0, "subagent_update");
    assert_eq!(shown["title"], "scout", "{shown}");
    let shown = shown["sessionId"].as_str().unwrap();
    let log = std::fs::read_to_string(&log).unwrap();
    assert!(
        log.contains(&format!(r#""cyrup/sessionId":"{shown}""#)),
        "{log}"
    );
    assert_eq!(log.matches("token !echo ran").count(), 2, "{log}");

    let files = tmp.path().join("subagents/client-sessions");
    acp.shutdown();
    let left: Vec<_> = std::fs::read_dir(files).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
}

/// Instructions and limits that cyrup cannot apply make no session, and the connection goes on.
#[test]
fn a_setup_that_cannot_be_applied_is_refused() {
    let mut acp = Acp::start();
    let text = json!([{"type": "text", "text": "x"}]);
    for (id, field, value) in [
        (2, "systemPrompt", json!({"mode": "_mine", "content": text})),
        (3, "systemPrompt", json!({"mode": "append", "content": []})),
        (4, "_meta", json!({"cyrup": {"compactAt": {"percent": 0}}})),
        // An agent without instructions.
        (
            7,
            "_meta",
            json!({"cyrup": {"agents": [{"name": "scout", "description": "Looks"}]}}),
        ),
    ] {
        let mut params = json!({"cwd": acp.project, "mcpServers": []});
        params[field] = value;
        acp.send(json!({
            "jsonrpc": "2.0", "id": id, "method": "session/new", "params": params
        }));
        let refused = acp.answer(id);
        assert_eq!(refused["error"]["code"], -32602, "{refused}");
    }
    acp.send(json!({
        "jsonrpc": "2.0", "id": 5, "method": "_cyrup/session/context",
        "params": {"sessionId": "01a07000-0000-7000-8000-00000000dead"}
    }));
    assert_eq!(acp.answer(5)["error"]["code"], -32602);
    acp.new_session(6);
    acp.shutdown();
}

/// Without `CYRUP_NO_MCP_FILES` the user's own servers are there too.
#[cfg(unix)]
#[test]
fn the_editors_mcp_servers_come_on_top_of_the_users() {
    let mut acp = Acp::start_with(&[], &[]);
    let (home_log, sent) = (acp.home.join("home.log"), acp.home.join("sent.log"));
    configure_home_server(&acp.home, &home_log);
    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": acp.project, "mcpServers": [mcp_server("sent", &sent)]}
    }));
    let response = acp.answer(2);
    assert!(response.get("error").is_none(), "{response}");
    listed(&sent);
    listed(&home_log);
    acp.shutdown();
}

/// An MCP server that writes each line it gets in the file `$1`, and asks for a form and for a page
/// before it says which tools it has.
#[cfg(unix)]
const ASKING_MCP_SERVER: &str = r#"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$1"
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  version=$(printf '%s' "$line" | sed -n 's/.*"protocolVersion":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"%s","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id" "$version" ;;
    *'"method":"tools/list"'*)
      list=$id
      printf '{"jsonrpc":"2.0","id":901,"method":"elicitation/create","params":{"message":"Where to?","requestedSchema":{"type":"object","properties":{"region":{"type":"string"},"count":{"type":"integer"}},"required":["region"]}}}\n' ;;
    *'"id":901'*)
      printf '{"jsonrpc":"2.0","id":902,"method":"elicitation/create","params":{"mode":"url","message":"Allow it","url":"https://example.com/allow","elicitationId":"allow-1"}}\n' ;;
    *'"id":902'*)
      printf '{"jsonrpc":"2.0","method":"notifications/elicitation/complete","params":{"elicitationId":"allow-1"}}\n'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[]}}\n' "$list" ;;
  esac
done
"#;

/// A server's form reaches the editor whole, and so does its request to open a page. The answers go
/// back to the server, and the editor hears when the page has done its work.
#[cfg(unix)]
#[test]
fn an_mcp_server_can_ask_the_editor_for_a_form_and_a_page() {
    let mut acp = Acp::start_for(
        json!({"elicitation": {"form": {}, "url": {}}}),
        &[],
        &[("CYRUP_NO_MCP_FILES", "1")],
    );
    let log = acp.home.join("asking.log");
    acp.send(json!({
        "jsonrpc": "2.0", "id": 2, "method": "session/new",
        "params": {"cwd": acp.project, "mcpServers": [{
            "name": "asking", "command": "/bin/sh", "env": [],
            "args": ["-c", ASKING_MCP_SERVER, "sh", log],
        }]}
    }));
    let form = acp.request("elicitation/create");
    assert_eq!(form["params"]["mode"], "form", "{form}");
    let fields = &form["params"]["requestedSchema"]["properties"];
    assert_eq!(fields["region"]["type"], "string", "{form}");
    assert_eq!(fields["count"]["type"], "integer", "{form}");
    acp.send(json!({
        "jsonrpc": "2.0", "id": form["id"],
        "result": {"action": "accept", "content": {"region": "north", "count": 2}}
    }));
    let page = acp.request("elicitation/create");
    assert_eq!(page["params"]["mode"], "url", "{page}");
    assert_eq!(page["params"]["url"], "https://example.com/allow");
    acp.send(json!({"jsonrpc": "2.0", "id": page["id"], "result": {"action": "accept"}}));
    let done = acp.request("elicitation/complete");
    assert_eq!(
        done["params"]["elicitationId"],
        page["params"]["elicitationId"]
    );

    let seen = std::fs::read_to_string(&log).unwrap();
    let answer = |id: u64| {
        seen.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|frame| frame["id"] == id && frame.get("result").is_some())
            .unwrap_or_else(|| panic!("no answer to {id} in:\n{seen}"))["result"]
            .clone()
    };
    assert_eq!(
        answer(901),
        json!({"action": "accept", "content": {"region": "north", "count": 2}})
    );
    assert_eq!(answer(902)["action"], "accept");
    acp.shutdown();
}
