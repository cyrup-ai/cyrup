//! `bash` — run a command in the cwd, stream combined stdout+stderr, tail-truncate the preview,
//! spill full output to a temp file, and kill the process tree on timeout/abort
//! (R-03-022…027, R-03-044, arch-03 §6.5).
//!
//! This module also houses the SHARED shell-tool engine, mirroring Pi's own file split: the
//! factory ([`ShellTool`], Pi `createShellToolDefinition`, bash.ts:338-517) and its parameter bag
//! ([`ShellToolConfig`], bash.ts:328-336) live here, `bash` is one instantiation ([`BASH_CONFIG`],
//! bash.ts:519-527) and `powershell` is the other (`super::powershell`, powershell.ts:39-57).

use crate::config::{BashOpts, BashSpawnContext};
use crate::details::BashDetails;
use crate::error;
use crate::ops::{ExecSpec, ExitStatus, ProcOps, ShellConfig, shell_env};
use crate::output::OutputAccumulator;
use crate::truncate::{TruncOpts, TruncatedBy, Truncation, format_size, truncate_tail};
use cyrup_core::{
    CancelToken, Content, TerminateHint, Tool, ToolCallId, ToolError, ToolResult, ToolUpdate,
    ToolUpdateSink,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct BashInput {
    command: String,
    // Pi's TypeBox `Type.Number` (bash.ts:42) is a JS float measured in SECONDS, so `timeout:2.5`
    // must deserialize. Modeling this as `u64` (the old cyrup type) rejected any fractional value.
    timeout: Option<f64>,
}

/// Pi's `MAX_TIMEOUT_MS` (bash.ts:24): the 32-bit `setTimeout` ceiling.
const MAX_TIMEOUT_MS: f64 = 2_147_483_647.0;

/// Output limit of `structuredContent.output`, which programmatic callers such as codemode scripts
/// receive (pi `STRUCTURED_OUTPUT_MAX_BYTES`, `bash.ts:23-24` @v1.1.0).
const STRUCTURED_OUTPUT_MAX_BYTES: usize = 1024 * 1024;

/// Pi's `Math.round(ms / 100) / 10` (`bash.ts:389` @v1.1.0): seconds to one decimal, rounding half
/// up like `Math.round`. A whole value is an integer JSON number, as `JSON.stringify` prints it
/// (`0`, never `0.0`).
fn wall_time_seconds(elapsed: Duration) -> serde_json::Value {
    let tenths = (elapsed.as_secs_f64() * 10.0 + 0.5).floor();
    if tenths % 10.0 == 0.0 {
        // Integral and non-negative, so the cast is exact.
        serde_json::Value::from((tenths / 10.0) as u64)
    } else {
        serde_json::Value::from(tenths / 10.0)
    }
}

/// Port of Pi's `resolveTimeoutMs` (bash.ts:27-38), called at the top of `exec` (bash.ts:85). The
/// input is a count of SECONDS. `None` stays `None` (no default timeout). A non-finite or
/// non-positive value throws Pi's exact `"Invalid timeout: must be a finite number of seconds"`;
/// a value whose millisecond form exceeds the 32-bit ceiling throws Pi's exact
/// `"Invalid timeout: maximum is 2147483.647 seconds"` (`${MAX_TIMEOUT_MS / 1000}`). Otherwise the
/// seconds are converted to a `Duration` of `round(secs * 1000)` ms.
fn resolve_timeout_ms(timeout: Option<f64>) -> Result<Option<Duration>, ToolError> {
    let Some(secs) = timeout else { return Ok(None) };
    if !secs.is_finite() || secs <= 0.0 {
        return Err(error::invalid(
            "Invalid timeout: must be a finite number of seconds",
        ));
    }
    let timeout_ms = secs * 1000.0;
    if timeout_ms > MAX_TIMEOUT_MS {
        return Err(error::invalid(
            "Invalid timeout: maximum is 2147483.647 seconds",
        ));
    }
    // `timeout_ms` is finite and in `(0, 2_147_483_647]`, so `round() as u64` is exact and total.
    Ok(Some(Duration::from_millis(timeout_ms.round() as u64)))
}

/// The per-shell parameters of Pi's shared shell-tool factory (`ShellToolConfig`, bash.ts:328-336).
/// Everything that differs between `bash` and `powershell` lives here; [`ShellTool`] below is Pi's
/// `createShellToolDefinition` (bash.ts:338-517) and is instantiated once per config.
pub struct ShellToolConfig {
    /// `config.name` (bash.ts:348).
    pub name: &'static str,
    /// `config.label` (bash.ts:349).
    pub label: &'static str,
    /// `config.shellName` — interpolated into the tool description (bash.ts:350). It is ALSO the
    /// name the missing-cwd error uses (bash.ts:95); that copy travels on [`ShellConfig`] because
    /// cyrup raises the error in the process backend.
    pub shell_name: &'static str,
    /// `config.promptSnippet` (bash.ts:351).
    pub prompt_snippet: &'static str,
    /// `config.promptGuidelines` (bash.ts:352), emitted only when
    /// [`BashOpts::expose_session_environment`] is set.
    pub prompt_guidelines: &'static [&'static str],
    /// `config.tempFilePrefix` (bash.ts:364).
    pub temp_file_prefix: &'static str,
    /// Text prepended to the command AFTER the spawn hook has run. `None` for bash. For PowerShell
    /// this is Pi's `UTF8_OUTPUT_PREFIX`, applied inside `createLocalPowerShellOperations`
    /// (powershell.ts:16,35) — i.e. downstream of `commandPrefix`, `resolveSpawnContext` and the
    /// hook, immediately before the child is built (bash.ts:451).
    pub command_preamble: Option<&'static str>,
    /// Pi's `resolveShellConfig` thunk (bash.ts:84; `() => getShellConfig(shellPath)` at
    /// bash.ts:159, the bare `getPowerShellConfig` at powershell.ts:33). Called inside `execute`,
    /// never at construction. The argument is the settings `shellPath`; the PowerShell resolver
    /// ignores it, because Pi's PowerShell surface has no `shellPath` at all.
    pub resolve_shell: fn(Option<&str>) -> Result<ShellConfig, ToolError>,
}

/// Pi's `bashToolConfig` (bash.ts:519-527).
pub static BASH_CONFIG: ShellToolConfig = ShellToolConfig {
    name: "bash",
    label: "bash",
    shell_name: "bash",
    prompt_snippet: "Execute bash commands (ls, grep, find, etc.)",
    prompt_guidelines: &[
        "You can inspect CYRUP_* environment variables for current model and session details.",
    ],
    temp_file_prefix: "cyrup-bash",
    command_preamble: None,
    resolve_shell: ShellConfig::resolve,
};

/// Pi's `createShellToolDefinition` (bash.ts:338-517): ONE engine, parameterised by
/// [`ShellToolConfig`]. `bash` and `powershell` are two instantiations of this type, exactly as
/// upstream has two `ShellToolConfig` literals and one factory.
///
/// Carries NO resolved [`ShellConfig`]: the shell — and any resolution error — belongs to the CALL
/// (bash.ts:91).
pub struct ShellTool {
    config: &'static ShellToolConfig,
    proc: Arc<dyn ProcOps>,
    cwd: PathBuf,
    opts: BashOpts,
    params: serde_json::Value,
    /// Pi's `bashOutputSchema` (`bash.ts:52-62` @v1.1.0), declared by the shared factory
    /// (`bash.ts:259`), so `powershell` declares it too.
    output_schema: serde_json::Value,
    /// `Execute a ${config.shellName} command …` (bash.ts:350) — interpolated, so it must be owned.
    description: String,
}

impl ShellTool {
    /// Pi's `createShellToolDefinition(cwd, config, options)` (bash.ts:338-345). [`BashOpts`] IS the
    /// shared options bag: upstream's factory takes `BashToolOptions` for BOTH shells, and
    /// `PowerShellToolOptions` (powershell.ts:29-30) is only the narrowed public surface on the
    /// PowerShell constructor.
    pub fn new(
        config: &'static ShellToolConfig,
        proc: Arc<dyn ProcOps>,
        cwd: PathBuf,
        opts: BashOpts,
    ) -> Self {
        // Byte-for-byte Pi's TypeBox emission (bash.ts:42-45): verbatim descriptions,
        // `type:"number"`, no `minimum`, no `additionalProperties`. ONE schema for BOTH shells,
        // exactly as upstream hands the single `bashSchema` to `parameters` from the shared
        // factory (bash.ts:353) — which is why the `command` description is a literal here and
        // not a `ShellToolConfig` field.
        let mut params = serde_json::json!({
            "type": "object",
            "required": ["command"],
            "properties": {
                "command": { "type": "string", "description": "Shell command to execute" },
                "timeout": { "type": "number", "description": "Timeout in seconds (optional, no default timeout)" }
            }
        });
        // `bashOutputSchema` as TypeBox emits it (bash.ts:52-62 @v1.1.0): `full_output_path` is
        // the one `Type.Optional`, so it is the one property missing from `required`.
        //
        // [CYRUP-DELTA] `exit_code` carries a description. Upstream states it only in the JSDoc of
        // `bashOutputSchema` ("A non-zero exit code is an error result for the model, but scripts
        // still resolve to this value"), which no model ever reads; a codemode declaration renders
        // a property's description as a comment, so this is where a script author learns that
        // `exit 3` resolves instead of rejecting.
        let mut output_schema = serde_json::json!({
            "type": "object",
            "required": ["output", "truncated", "exit_code", "wall_time_seconds"],
            "properties": {
                "output": { "type": "string", "description": "Combined stdout and stderr, possibly truncated" },
                "truncated": { "type": "boolean" },
                "full_output_path": { "type": "string", "description": "Full output, when truncated" },
                "exit_code": { "type": "number", "description": "Exit code. A non-zero code is an error for the model, but the call still resolves to this result; a timeout rejects" },
                "wall_time_seconds": { "type": "number" }
            }
        });
        // bash.ts:350 verbatim, with `${config.shellName}`, `${DEFAULT_MAX_LINES}` and
        // `${DEFAULT_MAX_BYTES / 1024}` interpolated. The two limits are Pi's MODULE constants, not
        // the per-call `opts` — upstream interpolates the constants even though its own truncation
        // point is configurable.
        let mut description = format!(
            "Execute a {} command in the current working directory. Returns stdout and stderr. \
             Output is truncated to last {} lines or {}KB (whichever is hit first). If truncated, \
             full output is saved to a temp file. Optionally provide a timeout in seconds.",
            config.shell_name,
            crate::truncate::DEFAULT_MAX_LINES,
            crate::truncate::DEFAULT_MAX_BYTES / 1024,
        );
        if opts.background.is_some() {
            super::background::offer(&mut params, &mut output_schema, &mut description);
        }
        Self {
            config,
            proc,
            cwd,
            opts,
            params,
            output_schema,
            description,
        }
    }

    /// Pi's `createBashToolDefinition` (bash.ts:529-534).
    pub fn bash(proc: Arc<dyn ProcOps>, cwd: PathBuf, opts: BashOpts) -> Self {
        Self::new(&BASH_CONFIG, proc, cwd, opts)
    }
}

#[async_trait::async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        self.config.name
    }
    /// TOOL-045 — pi declares `label` explicitly beside `name` on every built-in
    /// `ToolDefinition` and the two are equal for all seven (`bash.ts:325-326` @v0.83.0). See
    /// [`super::ReadTool::label`] for why the trait default was not left to stand in.
    fn label(&self) -> Option<&str> {
        Some(self.config.label)
    }
    fn parameters(&self) -> &serde_json::Value {
        &self.params
    }

    /// TOOL-054 — `outputSchema: bashOutputSchema` (`bash.ts:259` @v1.1.0). Every result that
    /// reaches an exit code carries the matching `structured_content`, the non-zero ones included,
    /// so a codemode script resolves to `{ output, exit_code, … }` where the model sees an error.
    fn output_schema(&self) -> Option<&serde_json::Value> {
        Some(&self.output_schema)
    }

    // Verbatim from Pi (bash.ts:350), interpolated per config at construction.
    // DEFAULT_MAX_LINES=2000, DEFAULT_MAX_BYTES/1024=50.
    fn description(&self) -> &str {
        &self.description
    }
    fn prompt_snippet(&self) -> Option<&str> {
        Some(self.config.prompt_snippet)
    }

    /// Pi v0.84.1 `coding-agent/src/core/tools/bash.ts:45-48,334`:
    ///
    /// ```text
    /// export const bashToolSystemPromptContribution = {
    ///     snippet: "Execute bash commands (ls, grep, find, etc.)",
    ///     guidelines: ["You can inspect PI_* environment variables for current model and session details."],
    /// } as const;
    /// ...
    /// promptGuidelines: exposeSessionEnvironment ? [...bashToolSystemPromptContribution.guidelines] : undefined,
    /// ```
    ///
    /// **[CYRUP-DELTA — version lag, AHEAD of the ported tag; wording only]** (TOOL-043). The
    /// string below opens `"You can inspect …"`, which is **v0.84.1 `bash.ts:47`** verbatim. The
    /// ported baseline is v0.83.0, where `bash.ts:330` reads the bare imperative
    /// `"Inspect PI_* environment variables for current model and session details."` — re-derived
    /// at both tags this pass, not carried from the ledger. So cyrup ships a model-facing prompt
    /// string the ported tag never shipped. Deliberate and kept: v0.84.0 softened an instruction
    /// into a statement of availability and cyrup is already on the later wording everywhere it
    /// appears (`tests/pi_schema.rs` pins it), so reverting would be a second divergence rather
    /// than none. Tagged so a later v0.84.x uplift reads this as ALREADY-PORTED-EARLY instead of
    /// as already-done-at-tag, and so a prompt-string parity sweep finds it by the `CYRUP-DELTA`
    /// grep instead of re-deriving the whole analysis. Same class as the `AI_AGENT` forward-port
    /// in `execute` below.
    ///
    /// VERSION LAG, not a port bug: at v0.83.0 (`bash.ts:329-331`) the guideline read
    /// `"Inspect PI_* environment variables for current model and session details."` — a bare
    /// imperative. v0.84.0 softened it to `"You can inspect ..."`, turning an instruction into a
    /// statement of availability, and hoisted the pair into an exported const so
    /// `src/server/create-harness.ts:121-122` can reuse it. Only the wording is model-facing; the
    /// hoist is a TS refactor with no behavioural content, and the `snippet` string is byte-identical
    /// across the two tags. The `exposeSessionEnvironment` gate is unchanged (v0.84.1 bash.ts:334):
    /// the guideline exists precisely because the variables do.
    ///
    /// **[CYRUP-DELTA — deliberate, value only; the variable-family name inside the string]**
    /// (TOOL-043). Upstream names `PI_*` (v0.83.0 `bash.ts:330`, v0.84.1 `bash.ts:47`); cyrup names
    /// `CYRUP_*`. This is a forced divergence, not a rebrand: the sentence is a pointer to the
    /// variables THIS tool injects into its own child, and `config::session_env_scrub_keys` DELETES
    /// the five `PI_*` session names from that child unconditionally (`config.rs`, applied at
    /// `execute` below), so the upstream literal would point the model at variables cyrup
    /// guarantees are absent. Reasoning in full below; tagged here because the rationale being
    /// present is not the same as the divergence being FINDABLE, and `CYRUP-DELTA` is the grep
    /// this project's parity sweeps run.
    ///
    /// Both shell tools carry the identical guideline — pi's
    /// `powershellToolSystemPromptContribution.guidelines` (powershell.ts:20) is the same sentence
    /// as bash's (bash.ts:48) — so the dedup in the prompt builder emits it once when both tools
    /// are selected.
    ///
    /// `PI_*` -> `CYRUP_*` is deliberate and is NOT a blind rebrand of user-environment advice: this
    /// sentence names the variables THIS TOOL injects into its own child, and cyrup's
    /// `resolveSpawnContext` port publishes exclusively `CYRUP_SESSION_ID` / `CYRUP_SESSION_FILE` /
    /// `CYRUP_PROVIDER` / `CYRUP_MODEL` / `CYRUP_REASONING_LEVEL` (see `execute` below), while
    /// `config::session_env_scrub_keys` DELETES the five `PI_*` names from the child unconditionally.
    /// Saying `PI_*` here would point the model at variables cyrup guarantees are absent. This is
    /// also not one of the twelve live `PI_*` lower-precedence fallbacks in
    /// `cyrup-config/src/env.rs:68-91` — none of those five session-metadata names appears there.
    fn prompt_guidelines(&self) -> Vec<&str> {
        if self.opts.expose_session_environment {
            self.config.prompt_guidelines.to_vec()
        } else {
            Vec::new()
        }
    }

    /// Pi `constrainedSampling: { type: "json_schema", strict: "prefer" }`
    /// (`core/tools/bash.ts:243` @v0.87.1). It sits on `createShellToolDefinition`, so upstream
    /// `powershell` carries the same declaration from the same line — and so does cyrup's, this
    /// being the shared engine. Unconditional since pi 0.86.0 dropped the `PI_EXPERIMENTAL` gate.
    fn constrained_sampling(&self) -> Option<&cyrup_core::ConstrainedSampling> {
        crate::tools::prefer_strict_tool_sampling()
    }

    async fn execute(
        &self,
        _call_id: ToolCallId,
        params: serde_json::Value,
        cancel: CancelToken,
        on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        // Only when the option is offered: otherwise an unknown parameter is ignored, as in pi.
        let background = self
            .opts
            .background
            .as_ref()
            .filter(|_| super::background::requested(&params));
        let input: BashInput = serde_json::from_value(params)
            .map_err(|e| error::invalid(format!("{}: {e}", self.config.name)))?;

        // Pi prepends the command prefix (bash.ts:340), then `resolveSpawnContext` (bash.ts:158-184)
        // builds the child environment in three ordered steps before handing the context to the
        // optional spawnHook LAST (bash.ts:182-183):
        //   1. materialize `{...getShellEnv()}`         (bash.ts:164)
        //   2. UNCONDITIONALLY delete the five session keys (bash.ts:165-170) — before the flag is
        //      even consulted, so a stale inherited value can never survive
        //   3. repopulate them from the live session when `exposeSessionEnvironment && ctx`
        //      (bash.ts:171-181)
        // Steps 2 and 3 are expressed here as `env_remove` + `env` because cyrup inherits the parent
        // environment instead of materializing it; the backend applies the removals first.
        let command = match &self.opts.command_prefix {
            Some(prefix) => format!("{prefix}\n{}", input.command),
            None => input.command.clone(),
        };
        let mut env = shell_env(self.opts.bin_dir.as_deref());
        // Agent-identity markers (TOOL-031). Pi sets them on `process.env` in `cli.ts` BEFORE
        // `main()` runs — `PI_CODING_AGENT = "true"` at cli.ts:13 (present at the ported v0.83.0)
        // and `AI_AGENT = "pi"` at cli.ts:14 (added at v0.84.1, mirrored in rpc-entry.ts:7-8) — so
        // every child inherits them through `getShellEnv()`'s `{...process.env}` (shell.ts:130-133,
        // consumed at bash.ts:100 `env: env ?? getShellEnv()`). cyrup's bin declines the
        // process-GLOBAL mutation (`std::env::set_var` is `unsafe` under edition 2024, see
        // `crates/cyrup/src/main.rs`), so the equivalent is a per-child push here — the same
        // observable environment for the child, without mutating a live process env.
        //
        // Deliberately OUTSIDE the `expose_session_environment` gate: that flag is Pi's
        // `exposeSessionEnvironment` and covers only the five session keys (bash.ts:171-181); these
        // two come from `process.env` unconditionally and are never scrubbed.
        //
        // [CYRUP-DELTA — KEY; hard rename] pi's key is `PI_CODING_AGENT` (`cli.ts:13` @v0.83.0);
        // cyrup renamed the whole public env surface to `CYRUP_*`, and the stale upstream
        // spelling is DELETED from the child via `config::session_env_scrub_keys` so a
        // pi-flavoured parent cannot leak it through.
        env.push(("CYRUP_CODING_AGENT".to_string(), "true".to_string()));
        // [CYRUP-DELTA — KEY *and* value; the key is a FORWARD-PORT from `cli.ts:14` @v0.84.1, which
        // is AHEAD of the ported tag] `AI_AGENT` does not exist anywhere in pi @v0.83.0
        // (`git -C pi grep -n AI_AGENT v0.83.0 -- packages/` → 0 hits; `cli.ts:13` @v0.83.0 sets
        // only `PI_CODING_AGENT`), so cyrup writes a variable into every bash child that the ported
        // baseline never wrote. The value additionally names WHICH agent is running (`"pi"`
        // upstream), so cyrup names itself; the key and its semantics are pi's verbatim.
        // Deliberate and kept: the marker is how a hook or a script tells an agent shell from a
        // human one, and dropping it would leave the v0.84.1 uplift with a hole. Stated on the
        // delta line itself rather than only in the prose above (CFG-069) so a later v0.84.1 uplift
        // reads this as ALREADY-PORTED-EARLY and not as already-done-at-tag. Same class as the
        // `working-start`/`working-stop` precedent.
        env.push(("AI_AGENT".to_string(), "cyrup".to_string()));
        let env_remove = crate::config::session_env_scrub_keys();
        if self.opts.expose_session_environment
            && let Some(handle) = &self.opts.session_env
        {
            // Read at SPAWN time, never at construction: "The values are resolved when each command
            // starts. Switching models or changing the reasoning level therefore affects the next
            // bash command without restarting Pi" (docs/environment-variables.md:27).
            let info = handle.get();
            if let Some(id) = info.session_id {
                env.push(("CYRUP_SESSION_ID".to_string(), id));
            }
            // Pi guards this one (`if (sessionFile)`, bash.ts:174): an ephemeral session leaves it
            // unset rather than empty.
            if let Some(file) = info.session_file {
                env.push((
                    "CYRUP_SESSION_FILE".to_string(),
                    file.to_string_lossy().into_owned(),
                ));
            }
            // Pi sets the provider/model PAIR together, only when a model is selected (bash.ts:
            // 175-178).
            if let (Some(provider), Some(model)) = (info.provider, info.model) {
                env.push(("CYRUP_PROVIDER".to_string(), provider));
                env.push(("CYRUP_MODEL".to_string(), model));
            }
            if let Some(level) = info.reasoning_level {
                env.push(("CYRUP_REASONING_LEVEL".to_string(), level));
            }
        }
        let ctx = BashSpawnContext {
            command,
            cwd: self.cwd.clone(),
            env,
            env_remove,
        };
        let ctx = match &self.opts.spawn_hook {
            Some(hook) => hook(ctx),
            None => ctx,
        };

        let max_lines = self.opts.max_lines;
        let max_bytes = self.opts.max_bytes;

        // `new OutputAccumulator({ tempFilePrefix: config.tempFilePrefix })` (bash.ts:364).
        let mut acc = OutputAccumulator::new(self.config.temp_file_prefix, max_lines, max_bytes);
        let mut sink = on_update;

        // Pi emits an initial empty update before streaming (bash.ts:355-357), strictly BEFORE
        // `ops.exec` is ever called — everything `ops.exec` does internally (`resolveTimeoutMs`
        // at bash.ts:85, the abort check, and `getShellConfig` at bash.ts:69) happens AFTER this
        // update. Emit it first, then run those checks in the same order.
        sink(ToolUpdate {
            content: vec![],
            details: None,
            terminate: TerminateHint::Unspecified,
        });

        // Pi's `startedAt = performance.now()` (bash.ts:359 @v1.1.0), taken just before `ops.exec`,
        // which is where the timeout, abort and shell checks below run upstream.
        let started = std::time::Instant::now();

        // Pi's `resolveTimeoutMs` (bash.ts:85), called at the top of `ops.exec` right after the
        // initial `onUpdate`. An invalid value reaches Pi's catch as a plain `Error` that matches
        // neither `"aborted"` nor `"timeout:"`, so it is re-thrown verbatim via `throw err`
        // (bash.ts:417) with no status appended — mirror that by returning the raw error here.
        let timeout = resolve_timeout_ms(input.timeout)?;

        // Pi's abort check (`if (signal?.aborted) throw new Error("aborted")`, bash.ts:86-88) sits
        // HERE — strictly between `resolveTimeoutMs` and `getShellConfig` (bash.ts:85,89) — so an
        // already-cancelled run always surfaces "Command aborted" and NEVER reaches `getShellConfig`
        // at all. `ShellConfig::resolve` below can itself throw (`Custom shell path not found`); that
        // error must not preempt an already-cancelled run's "Command aborted", exactly like Pi (the
        // outer catch's `err.message === "aborted"` branch, bash.ts:410-411, wins over its verbatim
        // `throw err` fallback, bash.ts:417, only because the abort check runs first and short-
        // circuits before `getShellConfig` is ever reached). `LocalProc::exec` (ops/local/proc.rs) still
        // re-checks this defensively before spawning — for OTHER `ProcOps` backends that may not
        // check cancellation themselves — but by the time control reaches it here, no output has
        // been accumulated yet, so this early return produces the identical bare "Command aborted"
        // (no leading text) the `ExitStatus::Killed` arm below produces for a mid-run cancel.
        if cancel.is_cancelled() {
            return Err(error::invalid(append_status("", "Command aborted")));
        }

        // Resolve the shell per-exec through the CONFIG's thunk — Pi's `resolveShellConfig`
        // parameter (bash.ts:84), which is `() => getShellConfig(options?.shellPath)` for bash
        // (bash.ts:159) and the bare `getPowerShellConfig` for PowerShell (powershell.ts:33). It is
        // called inside `exec`, AFTER `resolveTimeoutMs` and the abort check (bash.ts:85-91), so
        // every resolution error reaches the model as the tool result: `Custom shell path not
        // found: …` (shell.ts:73), the three-option `No bash shell found. Options: …` recipe
        // (shell.ts:100-106), `The powershell tool is only available on Windows.` (shell.ts:127),
        // and `No PowerShell executable found. …` (shell.ts:132). Pi's inner catch re-throws all of
        // them verbatim — none is an `"aborted"` nor a `"timeout:"` message, so it falls to
        // `throw err` (bash.ts:468) with NO status appended — and so does this `?`.
        let shell = (self.config.resolve_shell)(self.opts.shell_path.as_deref())?;

        // The per-shell command preamble goes on LAST, after `command_prefix`, after the session-env
        // assembly and after the spawn hook — because Pi applies it inside `operations.exec`
        // (powershell.ts:35), which is downstream of everything `resolveSpawnContext` and the hook
        // do (bash.ts:340-341,451). A hook therefore rewrites the model's command, never the UTF-8
        // preamble, and the preamble is never doubled.
        let command = match self.config.command_preamble {
            Some(preamble) => format!("{preamble}{}", ctx.command),
            None => ctx.command,
        };

        let spec = ExecSpec {
            command,
            cwd: ctx.cwd,
            env: ctx.env,
            env_remove: ctx.env_remove,
            shell,
        };

        // A child of the session's token, not of `cancel`: the command outlives this call and the
        // turn that made it.
        if let Some(session) = background {
            return super::background::start(
                self.proc.clone(),
                self.config,
                spec,
                session.child_token(),
                timeout,
            )
            .await;
        }

        // Pi debounces mid-stream output updates with a 100ms throttle that has BOTH a leading edge
        // AND a scheduled TRAILING-edge `setTimeout` flush (`scheduleOutputUpdate`, bash.ts:158,
        // 302-336): a sub-threshold burst that arrives just after a leading emit is still flushed
        // ~100ms later, MID-STREAM, rather than waiting for the final settle. The `ProcOps::exec`
        // seam delivers data through a SYNCHRONOUS `on_data` callback with no timer, so — without
        // changing that cross-crate seam — each chunk is forwarded over an unbounded channel and a
        // concurrent tokio "flusher" runs alongside `exec`, owning the throttle timer and emitting
        // with the exact leading+trailing cadence Pi uses (`emitOutputUpdate`/`clearUpdateTimer`,
        // bash.ts:302-335). The channel closes when `exec` returns (its sender is dropped), which
        // ends the flusher; the final settle update below is Pi's `finishOutput` flush (bash.ts:
        // 348-356).
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();

        let exec_fut = async move {
            let mut on_data = move |chunk: &[u8]| {
                // A closed receiver (flusher already gone) is ignored: the bytes are still part of
                // the final snapshot, exactly like Pi dropping a late `onUpdate`.
                let _ = tx.send(chunk.to_vec());
            };
            let result = self.proc.exec(spec, cancel, timeout, &mut on_data).await;
            // Drop the sender so the flusher's `recv()` returns `None` and it settles.
            drop(on_data);
            result
        };

        let flush_fut = async {
            let throttle = Duration::from_millis(100);
            let mut last_emit: Option<tokio::time::Instant> = None;
            let mut dirty = false;
            // The single pending trailing-edge timer (Pi `updateTimer`, bash.ts:298,332).
            let mut deadline: Option<tokio::time::Instant> = None;
            loop {
                let timer_deadline = deadline;
                tokio::select! {
                    biased;
                    maybe = rx.recv() => match maybe {
                        Some(chunk) => {
                            acc.append(&chunk);
                            dirty = true;
                            // Pi: `delay = THROTTLE - (now - lastUpdateAt)`; `delay <= 0` ⇒ leading
                            // edge (emit immediately), else arm ONE trailing timer and coalesce
                            // further chunks into it (`updateTimer ??=`, bash.ts:323-335).
                            let due = last_emit.is_none_or(|t| t.elapsed() >= throttle);
                            if due {
                                deadline = None;
                                flush_update(
                                    &mut acc, &mut sink, &mut dirty, &mut last_emit, max_lines,
                                    max_bytes,
                                );
                            } else if deadline.is_none() {
                                deadline = last_emit.map(|t| t + throttle);
                            }
                        }
                        None => break,
                    },
                    _ = async move {
                        match timer_deadline {
                            Some(d) => tokio::time::sleep_until(d).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        // Trailing edge fired: flush the accumulated dirty snapshot (Pi's
                        // `updateTimer` callback → `emitOutputUpdate`, bash.ts:332-335).
                        deadline = None;
                        flush_update(
                            &mut acc, &mut sink, &mut dirty, &mut last_emit, max_lines, max_bytes,
                        );
                    }
                }
            }
        };

        let (exec_result, ()) = tokio::join!(exec_fut, flush_fut);
        let status = exec_result?;

        // Flush the streaming decoder before reading final totals (Pi `output.finish()` precedes the
        // snapshot, output-accumulator.ts:80-89), so a trailing incomplete UTF-8 sequence counts.
        acc.finish();
        let tail = acc.tail_string();
        let t = truncate_tail(&tail, TruncOpts::new(max_lines, max_bytes));
        let total_lines = acc.total_lines();
        let total_bytes = acc.total_bytes();
        let last_line_bytes = acc.last_line_bytes();
        let full_path = acc.finalize(max_lines, max_bytes);
        let truncated = full_path.is_some();

        // Pi computes `truncatedBy` from the tail truncation, falling back to the overall
        // byte/line comparison when the tail itself wasn't truncated (output-accumulator.ts:96-99).
        let truncated_by = if truncated {
            t.info.truncated_by.or(if total_bytes > max_bytes {
                Some(crate::truncate::TruncatedBy::Bytes)
            } else {
                Some(crate::truncate::TruncatedBy::Lines)
            })
        } else {
            None
        };

        // Pi's last `onUpdate` (finishOutput→emitOutputUpdate) carries `snapshot.content` — the
        // preview WITHOUT the footer — while only the returned RESULT gets the footer (bash.ts:
        // 348-356,403-408). Capture the footer-less preview before appending the footer.
        let preview_content = t.content.clone();
        let mut text = t.content.clone();
        if let Some(path) = &full_path {
            let ps = path.to_string_lossy();
            let start_line = total_lines.saturating_sub(t.info.output_lines) + 1;
            let end_line = total_lines;
            // Footer wording matches Pi exactly (bash.ts:364-373).
            let footer = if t.info.last_line_partial {
                format!(
                    "[Showing last {} of line {end_line} (line is {}). Full output: {ps}]",
                    format_size(t.info.output_bytes),
                    format_size(last_line_bytes),
                )
            } else if truncated_by == Some(crate::truncate::TruncatedBy::Lines) {
                format!(
                    "[Showing lines {start_line}-{end_line} of {total_lines}. Full output: {ps}]"
                )
            } else {
                // Pi hardcodes `formatSize(DEFAULT_MAX_BYTES)` in this footer (bash.ts:372) even
                // though bash's truncation point itself is configurable. Mirror the constant.
                format!(
                    "[Showing lines {start_line}-{end_line} of {total_lines} ({} limit). Full output: {ps}]",
                    format_size(crate::truncate::DEFAULT_MAX_BYTES),
                )
            };
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&footer);
        }

        let mut info = t.info;
        info.total_lines = total_lines;
        info.total_bytes = total_bytes;
        info.truncated = truncated;
        info.truncated_by = truncated_by;
        // Pi sets `details` only when the output was truncated; otherwise it is `undefined`
        // (formatOutput, bash.ts:361-363). Mirror that on both the final update and the result.
        let full_output_path = full_path.as_ref().map(|p| p.to_string_lossy().into_owned());
        let details = if truncated {
            serde_json::to_value(BashDetails {
                truncation: Some(info.clone()),
                full_output_path: full_output_path.clone(),
                // `ACP-141` — the SUCCESS path. A clean exit is already unambiguous to every
                // consumer, and adding a `0` here would change `details` on rows pi leaves alone.
                exit_code: None,
            })
            .ok()
        } else {
            None
        };

        // Final settlement update (ignored if the sink is already settled, R-03-040). Pi sends the
        // footer-less preview content here with the same `details` shape it sends mid-stream.
        sink(ToolUpdate {
            content: vec![Content::text(preview_content.clone())],
            details: details.clone(),
            terminate: TerminateHint::Unspecified,
        });

        // TOOL-047 — a signal-killed shell is a FAILURE with the shell's `128 + signo` code, as pi's
        // local shell operations report it since v0.86.0 (`bash.ts:139-142` @v0.87.1); it used to be
        // `exitCode: null` ⇒ success, which is what this arm once mirrored.
        let status = match status {
            ExitStatus::Signaled(Some(signo)) => ExitStatus::Exited(128 + signo),
            other => other,
        };

        // `finishOutput` awaits `closeTempFile` right after that update (bash.ts:328-336
        // @v1.1.0). [CYRUP-DELTA] A spill that failed always fails the call here, whatever the
        // command did, because the output it would have kept is incomplete. pi gets there only when
        // the stream errors after `end()`; an earlier error is an uncaught stream `error` that
        // leaves the call pending (see `OutputAccumulator::spill_error`). pi's error is the bare
        // stream error; cyrup leads with the footer-less preview and how the command ended, so the
        // model knows the command ran and is not led to re-run it.
        if let Some(message) = acc.take_spill_error() {
            let ended = match status {
                ExitStatus::Exited(code) => format!("Command exited with code {code}"),
                ExitStatus::Signaled(_) => "Command terminated without an exit code".to_string(),
                ExitStatus::TimedOut => format!(
                    "Command timed out after {} seconds",
                    input.timeout.unwrap_or(0.0)
                ),
                ExitStatus::Killed => "Command aborted".to_string(),
            };
            return Err(error::invalid(append_status(
                &append_status(&preview_content, &ended),
                &format!("Full output could not be saved: {message}"),
            )));
        }
        match status {
            // TOOL-054 — every exit code resolves (bash.ts:389-408 @v1.1.0). Both arms go through
            // `formatOutput`, whose `emptyText` defaults to `"(no output)"` (bash.ts:338).
            ExitStatus::Exited(code) => {
                let body = if text.is_empty() {
                    "(no output)".to_string()
                } else {
                    text
                };
                let wall_time = wall_time_seconds(started.elapsed());
                let full = acc
                    .read_full_output(STRUCTURED_OUTPUT_MAX_BYTES)
                    .map_err(|e| error::io(full_output_path.as_deref().unwrap_or_default(), &e))?;
                let mut structured = serde_json::Map::new();
                structured.insert("output".into(), full.content.into());
                structured.insert("truncated".into(), full.truncated.into());
                if full.truncated
                    && let Some(path) = &full_output_path
                {
                    structured.insert("full_output_path".into(), path.clone().into());
                }
                structured.insert("exit_code".into(), code.into());
                structured.insert("wall_time_seconds".into(), wall_time);
                let structured_content = Some(serde_json::Value::Object(structured));
                if code == 0 {
                    return Ok(ToolResult {
                        content: vec![Content::text(body)],
                        details,
                        structured_content,
                        ..Default::default()
                    });
                }
                // A non-zero exit is an error result for the model that still carries
                // `details` and `structuredContent` (bash.ts:400-407): `isError: true` on an
                // `Ok`, not a throw, so a codemode script resolves to the exit code and output.
                //
                // `ACP-141` — the exit code, structured, alongside the sentence rather than only
                // inside it: `details.exitCode`, which pi's `formatOutput` details never carry.
                // `truncation` and `fullOutputPath` ride along when they were computed, so the
                // failing row carries the same side-channel the succeeding one does.
                Ok(ToolResult {
                    content: vec![Content::text(append_status(
                        &body,
                        &format!("Command exited with code {code}"),
                    ))],
                    details: serde_json::to_value(BashDetails {
                        truncation: if truncated { Some(info) } else { None },
                        full_output_path,
                        exit_code: Some(code),
                    })
                    .ok(),
                    structured_content,
                    is_error: true,
                    ..Default::default()
                })
            }
            // No exit code and no signal number (`Signaled(Some)` became `Exited` above): a guest
            // backend's `exitCode: null`. Pi still throws `Command terminated without an exit code`
            // (`bash.ts:386-388` @v1.1.0), before any structured result exists.
            ExitStatus::Signaled(_) => {
                let body = if text.is_empty() {
                    "(no output)".to_string()
                } else {
                    text
                };
                let mut failure = error::invalid(append_status(
                    &body,
                    "Command terminated without an exit code",
                ));
                if truncated
                    && let Ok(payload) = serde_json::to_value(BashDetails {
                        truncation: Some(info),
                        full_output_path,
                        exit_code: None,
                    })
                {
                    failure = failure.with_details(payload);
                }
                Err(failure)
            }
            // Catch path (abort/timeout): `formatOutput(snapshot, "")` — `emptyText` is `""`, so an
            // empty output yields just the status with NO leading `\n\n` (bash.ts:375,388-396).
            ExitStatus::TimedOut => {
                // Pi throws `timeout:${timeout}` (bash.ts:138) then prints the ORIGINAL seconds
                // value in `Command timed out after ${timeoutSecs} seconds` (bash.ts:414-415). Rust
                // `f64` Display matches JS number stringification (`1.0`→"1", `2.5`→"2.5").
                let secs = input.timeout.unwrap_or(0.0);
                Err(error::invalid(append_status(
                    &text,
                    &format!("Command timed out after {secs} seconds"),
                )))
            }
            ExitStatus::Killed => Err(error::invalid(append_status(&text, "Command aborted"))),
        }
    }
}

/// Pi's `appendStatus = (text, status) => ${text ? `${text}\n\n` : ""}${status}` (bash.ts:377):
/// the `\n\n` separator is inserted ONLY when there is preceding text, so an empty body produces
/// the bare status with no leading newlines.
pub(super) fn append_status(text: &str, status: &str) -> String {
    if text.is_empty() {
        status.to_string()
    } else {
        format!("{text}\n\n{status}")
    }
}

/// Build the `details` payload for a mid-stream / final `onUpdate` (Pi bash.ts:306-313). The object
/// is always present; `truncation` is included only once a limit has fired, and `fullOutputPath`
/// only when the spill file exists — both serialized with `skip_serializing_if = None`, so the
/// not-yet-truncated case yields `{}`, byte-1:1 with Pi's `{truncation:undefined,fullOutputPath:
/// undefined}`.
fn stream_details(
    mut info: Truncation,
    truncated: bool,
    total_lines: usize,
    total_bytes: usize,
    max_bytes: usize,
    full_path: Option<PathBuf>,
) -> Option<serde_json::Value> {
    info.total_lines = total_lines;
    info.total_bytes = total_bytes;
    info.truncated = truncated;
    info.truncated_by = if truncated {
        info.truncated_by.or(if total_bytes > max_bytes {
            Some(TruncatedBy::Bytes)
        } else {
            Some(TruncatedBy::Lines)
        })
    } else {
        None
    };
    let truncation = if truncated { Some(info) } else { None };
    let full_output_path = full_path.map(|p| p.to_string_lossy().into_owned());
    serde_json::to_value(BashDetails {
        truncation,
        full_output_path,
        // Mid-stream: the process has not exited yet.
        exit_code: None,
    })
    .ok()
}

/// Build a mid-stream `onUpdate` payload from the live accumulator (Pi `emitOutputUpdate`'s
/// `snapshot` + `onUpdate({ content, details })`, bash.ts:306-313): `snapshot.content` plus the
/// `{ truncation?, fullOutputPath? }` details shape.
fn build_stream_update(
    acc: &mut OutputAccumulator,
    max_lines: usize,
    max_bytes: usize,
) -> ToolUpdate {
    let snap = acc.tail_string();
    let preview = truncate_tail(&snap, TruncOpts::new(max_lines, max_bytes));
    let truncated = acc.is_truncated();
    let total_lines = acc.total_lines();
    let total_bytes = acc.total_bytes();
    let full_path = acc.snapshot_path();
    let details = stream_details(
        preview.info,
        truncated,
        total_lines,
        total_bytes,
        max_bytes,
        full_path,
    );
    ToolUpdate {
        content: vec![Content::text(preview.content)],
        details,
        terminate: TerminateHint::Unspecified,
    }
}

/// Pi's `emitOutputUpdate` (bash.ts:302-314): a no-op unless something is dirty; otherwise clear the
/// dirty flag, stamp `lastUpdateAt`, and emit the current snapshot. The `last_emit` stamp drives the
/// next throttle window so the leading/trailing cadence matches Pi 1:1.
fn flush_update(
    acc: &mut OutputAccumulator,
    sink: &mut ToolUpdateSink,
    dirty: &mut bool,
    last_emit: &mut Option<tokio::time::Instant>,
    max_lines: usize,
    max_bytes: usize,
) {
    if !*dirty {
        return;
    }
    *dirty = false;
    *last_emit = Some(tokio::time::Instant::now());
    sink(build_stream_update(acc, max_lines, max_bytes));
}

#[cfg(test)]
mod tests {
    use super::{BASH_CONFIG, ShellTool, wall_time_seconds};
    use std::time::Duration;

    /// Pi's `Math.round(ms / 100) / 10` (`bash.ts:389` @v1.1.0): half rounds up, and a whole
    /// second serializes like `JSON.stringify` does (`2`, never `2.0`).
    #[test]
    fn wall_time_is_rounded_to_tenths_like_math_round() {
        let at = |ms| wall_time_seconds(Duration::from_millis(ms)).to_string();
        assert_eq!(at(1250), "1.3");
        assert_eq!(at(1249), "1.2");
        assert_eq!(at(50), "0.1");
        assert_eq!(at(49), "0");
        assert_eq!(at(0), "0");
        assert_eq!(at(1950), "2");
        assert_eq!(at(61_234), "61.2");
    }
    use crate::config::BashOpts;
    use crate::ops::local::LocalProc;
    use cyrup_core::{ConstrainedSampling, ConstrainedSamplingConfig, StrictSampling, Tool};
    use std::path::PathBuf;
    use std::sync::Arc;
    /// TOOL-046 — the declaration is UNCONDITIONAL: pi 0.86.0 removed the `PI_EXPERIMENTAL` gate
    /// and `core/tools/bash.ts:243` @v0.87.1 states the literal
    /// `constrainedSampling: { type: "json_schema", strict: "prefer" }`. No env is read here,
    /// because none is read upstream.
    ///
    /// The declaration sits on the SHARED engine, exactly as pi puts it on
    /// `createShellToolDefinition` (`bash.ts:243`), so `powershell` inherits it from the same line.
    #[test]
    fn the_shell_engine_declares_strict_prefer_constrained_sampling_unconditionally() {
        let tool = ShellTool::new(
            &BASH_CONFIG,
            Arc::new(LocalProc::new()),
            PathBuf::from("."),
            BashOpts::default(),
        );
        assert_eq!(
            tool.constrained_sampling(),
            Some(&ConstrainedSampling::Config(
                ConstrainedSamplingConfig::JsonSchema {
                    strict: StrictSampling::Prefer
                }
            ))
        );
    }
}
