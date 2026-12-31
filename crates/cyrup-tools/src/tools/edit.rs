//! `edit` — exact-match multi-edit against the original content, CRLF/BOM preserving, with diff +
//! unified patch (R-03-017…021, arch-03 §6.4). Per-file lock; no streaming.

use crate::config::EditOpts;
use crate::details::EditDetails;
use crate::lock::FileMutationLocks;
use crate::ops::{Access, FsOps};
use crate::tools::edit_diff;
use crate::{error, path};
use cyrup_core::{CancelToken, Content, Tool, ToolCallId, ToolError, ToolResult, ToolUpdateSink};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditOp {
    old_text: String,
    new_text: String,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditInput {
    path: String,
    edits: Vec<EditOp>,
}

pub struct EditTool {
    fs: Arc<dyn FsOps>,
    locks: Arc<FileMutationLocks>,
    cwd: PathBuf,
    #[allow(dead_code)]
    opts: EditOpts,
    params: serde_json::Value,
}

impl EditTool {
    pub fn new(
        fs: Arc<dyn FsOps>,
        locks: Arc<FileMutationLocks>,
        cwd: PathBuf,
        opts: EditOpts,
    ) -> Self {
        // Byte-for-byte Pi's TypeBox emission (edit.ts:33-53): verbatim descriptions on every
        // property, and NO `additionalProperties` on either the top object or the nested edit
        // object. Both `Type.Object(...)` calls pass `{}` as their options argument (edit.ts:41
        // and edit.ts:52) — an EMPTY object, not `{ additionalProperties: false }` — and TypeBox
        // only spreads what it is given, so neither level emits the keyword. Verified by running
        // both literals under the `typebox` version pi's own `package.json` pins at v0.83.0
        // (1.3.7) and under the copy vendored in the pi checkout (1.1.38); both print
        // `{"type":"object","required":["path","edits"],"properties":{…}}` with no
        // `additionalProperties` at either level. Adding it here was NOT inert: `parameters()` is
        // copied verbatim into the model-facing schema (`cyrup-agent/src/agent.rs:813`) and the
        // OpenAI Chat Completions and Google adapters forward it untouched
        // (`api/openai_completions.rs:816`, `api/google_generative_ai.rs:859`, the latter as
        // `parametersJsonSchema`, which Gemini enforces), so the extra keyword forbade exactly the
        // legacy flat `{path, oldText, newText}` shape that [`Self::prepare_arguments`] below —
        // pi's `prepareEditArguments` (edit.ts:116-147) — exists to accept.
        let params = serde_json::json!({
            "type": "object",
            "required": ["path", "edits"],
            "properties": {
                "path": { "type": "string", "description": "Path to the file to edit (relative or absolute)" },
                "edits": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "required": ["oldText", "newText"],
                        "properties": {
                            "oldText": { "type": "string", "description": "Exact text for one targeted replacement. It must be unique in the original file and must not overlap with any other edits[].oldText in the same call." },
                            "newText": { "type": "string", "description": "Replacement text for this targeted edit." }
                        }
                    },
                    "description": "One or more targeted replacements. Each edit is matched against the original file, not incrementally. Do not include overlapping or nested edits. If two changes touch the same block or nearby lines, merge them into one edit instead."
                }
            }
        });
        Self {
            fs,
            locks,
            cwd,
            opts,
            params,
        }
    }
}

/// Pi `isSingleEditInput` (edit.ts:74-81): a non-null, non-array JSON OBJECT whose `oldText` and
/// `newText` are both strings. Matching `Value::Object` performs pi's whole three-part guard
/// (`!value`, `typeof value !== "object"`, `Array.isArray(value)`) in one pattern. Extra keys are
/// deliberately tolerated — pi checks exactly these two properties and then wraps the value
/// VERBATIM, so anything else the model attached rides along into `edits[0]`.
fn is_single_edit(value: &serde_json::Value) -> bool {
    let serde_json::Value::Object(map) = value else {
        return false;
    };
    map.get("oldText").is_some_and(serde_json::Value::is_string)
        && map.get("newText").is_some_and(serde_json::Value::is_string)
}

/// Normalize legacy shapes into `{ path, edits: [...] }` (R-03-020), a 1:1 port of Pi
/// `prepareEditArguments` (edit.ts:116-147 @0.84.3):
/// - `edits` sent as a JSON string -> parse, adopting an array verbatim (edit.ts:128-129) and
///   wrapping a single edit object into a one-element array (edit.ts:130-131); a parse failure or
///   any other parsed shape leaves the string untouched (pi's empty `catch {}`, edit.ts:133);
/// - `edits` sent as a BARE single edit object -> wrapped into a one-element array
///   (edit.ts:134-135). Pi added both single-object arms after the shapes were observed from
///   shipping models (edit.ts:123-124: "Opus 4.6, GLM-5.1");
/// - whenever BOTH top-level `oldText`/`newText` are strings, APPEND `{oldText,newText}` to the
///   existing `edits` array (or a fresh one), regardless of whether `edits` is already present
///   (edit.ts:143-145: `const edits = Array.isArray(legacy.edits) ? [...legacy.edits] : [];
///   edits.push(...)`). This runs AFTER the wrap, so `{edits:{…}, oldText, newText}` yields two
///   edits, wrapped-first.
///
/// The previous gate (`!obj.contains_key("edits")`) diverged from Pi: input
/// `{path, edits:[], oldText, newText}` made Pi succeed with one edit but made cyrup keep `edits:[]`
/// and fire the empty-array error, and `{edits:[{...}], oldText, newText}` had Pi append an extra
/// edit while cyrup ignored the pair.
fn normalize_args(mut raw: serde_json::Value) -> serde_json::Value {
    if let Some(obj) = raw.as_object_mut() {
        // Pi edit.ts:125-136, both arms. The replacement value is computed out of line so the
        // shared borrow of `obj` ends before the insert.
        //
        // - `edits` as a JSON string: parse (edit.ts:127), then adopt the parsed value when it is
        //   an array (`args.edits = parsed`, edit.ts:128-129) OR wrap it when it is a single edit
        //   object (`args.edits = [parsed]`, edit.ts:130-131). Everything else — a parse failure
        //   (pi's empty `catch {}`, edit.ts:133), a scalar, an object without both string
        //   properties — leaves `edits` as the ORIGINAL STRING, untouched, exactly as pi does.
        // - otherwise a BARE single edit object is wrapped in place
        //   (`args.edits = [args.edits]`, edit.ts:134-135).
        //
        // Pi's `else if` is structural only: a string is never a single edit object, and the string
        // arm always leaves `edits` an array or a string, so the two arms cannot both apply.
        let coerced_edits: Option<serde_json::Value> = match obj.get("edits") {
            Some(serde_json::Value::String(s)) => {
                match serde_json::from_str::<serde_json::Value>(s) {
                    Ok(parsed) if parsed.is_array() => Some(parsed),
                    Ok(parsed) if is_single_edit(&parsed) => {
                        Some(serde_json::Value::Array(vec![parsed]))
                    }
                    _ => None,
                }
            }
            Some(other) if is_single_edit(other) => {
                Some(serde_json::Value::Array(vec![other.clone()]))
            }
            _ => None,
        };
        if let Some(edits) = coerced_edits {
            obj.insert("edits".to_string(), edits);
        }
        // legacy single-edit: append the pair whenever BOTH oldText and newText are strings
        // (Pi edit.ts:138-146). A non-string (or absent) oldText/newText leaves the args untouched.
        let both_strings = obj.get("oldText").is_some_and(serde_json::Value::is_string)
            && obj.get("newText").is_some_and(serde_json::Value::is_string);
        if both_strings {
            let old = obj.remove("oldText").unwrap_or(serde_json::Value::Null);
            let new = obj.remove("newText").unwrap_or(serde_json::Value::Null);
            let mut edits = match obj.get("edits") {
                Some(serde_json::Value::Array(a)) => a.clone(),
                _ => Vec::new(),
            };
            edits.push(serde_json::json!({ "oldText": old, "newText": new }));
            obj.insert("edits".to_string(), serde_json::Value::Array(edits));
        }
    }
    raw
}

#[async_trait::async_trait]
impl Tool for EditTool {
    fn name(&self) -> &str {
        "edit"
    }
    /// TOOL-045 — pi declares `label` explicitly beside `name` on every built-in
    /// `ToolDefinition` and the two are equal for all seven (`edit.ts:293-294` @v0.83.0). See
    /// [`super::ReadTool::label`] for why the trait default was not left to stand in.
    fn label(&self) -> Option<&str> {
        Some("edit")
    }
    fn parameters(&self) -> &serde_json::Value {
        &self.params
    }
    // No `execution_mode` override (TOOL-006). Pi's `edit` definition object (edit.ts:303-311,
    // `name` through `prepareArguments`) declares
    // no `executionMode`; upstream serialization for mutators is `withFileMutationQueue`
    // (edit.ts:316) alone, which cyrup already provides per-file via [`FileMutationLocks`] in
    // `execute` below. Declaring `Sequential` here made `cyrup-agent`'s `any_seq`
    // (agent.rs:905-908) serialize the WHOLE batch, reads and greps included.

    /// Pi declares `renderShell: "self"` on the `edit` definition (edit.ts:310) — the only built-in
    /// that does — so the shell suppresses its own outer frame and the tool's `renderCall` /
    /// `renderResult` own the whole component. `cyrup-tui` already renders `edit` with pi's
    /// component shape by hard-coding on the run name; declaring the kind here makes the
    /// declaration honest and gives the TUI a value to branch on instead.
    fn render_kind(&self) -> cyrup_core::ToolRenderKind {
        cyrup_core::ToolRenderKind::SelfRendered
    }

    /// Pi wires the legacy-shape shim onto the tool DEFINITION as
    /// `prepareArguments: prepareEditArguments` (edit.ts:307), and the loop runs it BEFORE schema
    /// validation — `prepareToolCallArguments` then `validateToolArguments`
    /// (agent-loop.ts:596-598, 617-618). Without this override the identity default in
    /// `cyrup_core::Tool` applies and `{path, oldText, newText}` (or a stringified `edits`) is
    /// rejected by the `required:["path","edits"]` / `edits:{type:"array"}` schema in the agent
    /// preflight (`cyrup-agent/src/agent.rs`), so `normalize_args` inside [`Self::execute`] is
    /// never reached. `normalize_args` is idempotent, so `execute` may still call it for callers
    /// that bypass the preflight seam.
    async fn prepare_arguments(&self, args: serde_json::Value) -> serde_json::Value {
        normalize_args(args)
    }

    // Verbatim from Pi (edit.ts:296-308).
    fn description(&self) -> &str {
        "Edit a single file using exact text replacement. Every edits[].oldText must match a \
         unique, non-overlapping region of the original file. If two changes affect the same block \
         or nearby lines, merge them into one edit instead of emitting overlapping edits. Do not \
         include large unchanged regions just to connect distant changes."
    }
    fn prompt_snippet(&self) -> Option<&str> {
        Some(
            "Make precise file edits with exact text replacement, including multiple disjoint edits \
             in one call",
        )
    }
    fn prompt_guidelines(&self) -> Vec<&str> {
        vec![
            "Use edit for precise changes (edits[].oldText must match exactly)",
            "When changing multiple separate locations in one file, use one edit call with multiple \
             entries in edits[] instead of multiple edit calls",
            "Each edits[].oldText is matched against the original file, not after earlier edits are \
             applied. Do not emit overlapping or nested edits. Merge nearby changes into one edit.",
            "Keep edits[].oldText as small as possible while still being unique in the file. Do not \
             pad with large unchanged regions.",
        ]
    }

    /// Pi `constrainedSampling: { type: "json_schema", strict: "prefer" }`
    /// (`core/tools/edit.ts:156` @v0.87.1), declared on the same object literal as
    /// `renderShell: "self"` and `prepareArguments`; unconditional since pi 0.86.0 dropped the
    /// `PI_EXPERIMENTAL` gate.
    fn constrained_sampling(&self) -> Option<&cyrup_core::ConstrainedSampling> {
        crate::tools::prefer_strict_tool_sampling()
    }

    async fn execute(
        &self,
        _call_id: ToolCallId,
        params: serde_json::Value,
        cancel: CancelToken,
        _on_update: ToolUpdateSink,
    ) -> Result<ToolResult, ToolError> {
        // The preflight already applied this via [`Self::prepare_arguments`] (Pi's
        // `prepareArguments`, edit.ts:307); re-applying is a no-op on already-normalized args and
        // keeps direct `execute` callers that bypass the preflight seam working.
        let params = normalize_args(params);
        // Pi `validateEditInput` (edit.ts:120-125) runs FIRST and rejects ANY shape where `edits`
        // is not a non-empty array — missing, non-array, or empty — with this exact literal. This
        // precedes serde deserialization so a malformed `edits` surfaces Pi's message rather than a
        // serde type error.
        let edits_ok = params
            .get("edits")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if !edits_ok {
            return Err(error::invalid(
                "Edit tool input is invalid. edits must contain at least one replacement.",
            ));
        }
        let input: EditInput =
            serde_json::from_value(params).map_err(|e| error::invalid(format!("edit: {e}")))?;

        let abs = path::resolve_to_cwd(&input.path, &self.cwd);
        let _guard = self.locks.guard(&abs, &cancel).await?;

        // R-03-021: validate writable before reading.
        //
        // Pi (edit.ts:330-334):
        // ```
        // const errorMessage =
        //   error instanceof Error && "code" in error ? `Error code: ${error.code}` : String(error);
        // throw new Error(`Could not edit file: ${path}. ${errorMessage}.`);
        // ```
        // — the BARE `Error code: EACCES` form, never the full Node message, plus the trailing
        // period. The ternary is ported literally: [`error::errno_code_of`] is the `"code" in
        // error` test, and a `ToolError` with no recoverable code takes Pi's `String(error)`
        // branch. `LocalFs::access` builds the code into the message via `error::io_errno`
        // (ops/local/fs.rs) precisely so this arm can recover it; the access mode matches on both
        // sides (edit.ts:96 `R_OK | W_OK`, ops/local/fs.rs `libc::R_OK | libc::W_OK`).
        self.fs.access(&abs, Access::ReadWrite).await.map_err(|e| {
            let body = match error::errno_code_of(&e) {
                Some(code) => format!("Error code: {code}"),
                None => e.to_string(),
            };
            error::invalid(format!("Could not edit file: {}. {body}.", input.path))
        })?;

        let bytes = self.fs.read(&abs).await?;
        let raw = String::from_utf8_lossy(&bytes).into_owned();
        let (outcome, final_text) = edited(&raw, &input).map_err(|e| error::invalid(e.0))?;
        let new_body = outcome.new_content;

        if cancel.is_cancelled() {
            return Err(error::aborted());
        }

        self.fs.write_in_place(&abs, final_text.as_bytes()).await?;
        // Pi's `throwIfAborted()` immediately AFTER `ops.writeFile` (edit.ts:352, the sibling of
        // write.ts:224), before the diff is generated and the success value is built. The write is
        // deliberately not undone — pi leaves the same bytes on disk and only reports the RESULT
        // as aborted — and the mutation guard is still held, matching pi's "keep the queue locked
        // until the current operation has settled" note at edit.ts:317-320.
        if cancel.is_cancelled() {
            return Err(error::aborted());
        }

        // [CYRUP-DELTA] Pi throws on the first failing edit and writes nothing (edit.ts:369-374).
        // Cyrup writes what matched and then reports failure, so one bad needle no longer discards
        // the edits beside it. `Err` is deliberate: a partial batch did not satisfy the request,
        // and a model that skims a success line must not come away believing every edit landed.
        // Aider reports the same way and for the same reason (editblock_coder.py:120-122).
        if !outcome.failed.is_empty() {
            return Err(error::invalid(partial_batch_message(
                &input.path,
                &outcome.applied,
                &outcome.failed,
            )));
        }

        let (diff, first_changed_line) =
            edit_diff::generate_diff_string(&outcome.base_content, &new_body);
        let patch = edit_diff::unified_patch(&input.path, &outcome.base_content, &new_body);

        let count = input.edits.len();
        Ok(ToolResult {
            content: vec![Content::text(format!(
                "Successfully replaced {count} block(s) in {}.",
                input.path
            ))],
            details: serde_json::to_value(EditDetails {
                diff,
                patch,
                first_changed_line,
            })
            .ok(),
            ..Default::default()
        })
    }
}

/// What `input` does to the file text `raw`, and the text to write: the exact-then-fuzzy multi-edit
/// core (R-03-017, edit-diff.ts:304-366), with line endings and BOM restored (R-03-018).
fn edited(
    raw: &str,
    input: &EditInput,
) -> Result<(edit_diff::AppliedEdits, String), edit_diff::EditError> {
    let (had_bom, body) = edit_diff::strip_bom(raw);
    let ending = edit_diff::detect_line_ending(body);
    let norm = edit_diff::normalize_to_lf(body);
    let pairs: Vec<(String, String)> = input
        .edits
        .iter()
        .map(|e| (e.old_text.clone(), e.new_text.clone()))
        .collect();
    let outcome = edit_diff::apply_edits_to_normalized_content(&norm, &pairs, &input.path)?;
    let restored = edit_diff::restore_line_endings(&outcome.new_content, ending);
    let text = if had_bom {
        format!("\u{feff}{restored}")
    } else {
        restored
    };
    Ok((outcome, text))
}

/// The text that an `edit` call with `args` would leave in a file that holds `raw` now, for a front
/// end that shows the change before the user allows it. `None` when the call would change nothing.
#[must_use]
pub fn preview_edit(raw: &str, args: serde_json::Value) -> Option<String> {
    let input: EditInput = serde_json::from_value(normalize_args(args)).ok()?;
    Some(edited(raw, &input).ok()?.1)
}

/// The tool-result text for a batch that applied some edits and not others: every failure, then
/// the indices that landed so the model does not re-send them.
///
/// Takes the two fields rather than `&AppliedEdits` on purpose. `execute` moves `new_content` out
/// of the struct one statement after the call, and Rust forbids borrowing a partially-moved value
/// (`E0382`), so `&outcome` here does not compile. Borrowing the fields does — which is the same
/// thing the `generate_diff_string` call below already relies on for `base_content`. Do not
/// "simplify" this to take the struct, and do not clone `new_content` to work around it.
fn partial_batch_message(path: &str, applied: &[usize], failed: &[(usize, String)]) -> String {
    let failures = edit_diff::join_failures(failed);
    let names: Vec<String> = applied.iter().map(|i| format!("edits[{i}]")).collect();
    let listed = match names.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        // Unreachable by construction: `Ok` requires a non-empty `matched`. Defensive, not dead.
        None => return failures,
    };
    format!(
        "{failures}\n\n{listed} applied successfully and {path} was written. \
         Do not re-send them — reply with corrected versions of the edits above."
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]
mod tests {
    use super::{EditTool, normalize_args};
    use crate::config::EditOpts;
    use crate::lock::FileMutationLocks;
    use crate::ops::local::LocalFs;
    use cyrup_core::{
        CancelToken, ConstrainedSampling, ConstrainedSamplingConfig, Content, StrictSampling, Tool,
        ToolCallId, ToolResult, ToolUpdate, ToolUpdateSink,
    };
    use serde_json::json;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn tool(cwd: PathBuf) -> EditTool {
        EditTool::new(
            Arc::new(LocalFs),
            Arc::new(FileMutationLocks::new()),
            cwd,
            EditOpts,
        )
    }

    fn noop_sink() -> ToolUpdateSink {
        Box::new(|_u: ToolUpdate| {})
    }

    /// Established shape (`pi_tool_semantics.rs:32-37`) — `clippy::panic` is not allowed in this
    /// module, so read the text without one.
    fn first_text(r: &ToolResult) -> String {
        match r.content.first() {
            Some(Content::Text { text, .. }) => text.to_string(),
            _ => String::new(),
        }
    }

    /// Byte-diff vs Pi `prepareEditArguments` (edit.ts:109-117): a legacy `{oldText,newText}` pair
    /// is APPENDED to an existing `edits` array, regardless of whether `edits` is present. Pi:
    /// `const edits = Array.isArray(legacy.edits) ? [...legacy.edits] : []; edits.push({oldText,newText})`.
    #[test]
    fn legacy_pair_appends_into_existing_empty_array() {
        // `{path, edits:[], oldText, newText}` — the regression input. Pi yields exactly one edit
        // (the appended pair); the old `!contains_key("edits")` gate left `edits:[]` and would have
        // fired the empty-array error.
        let out = normalize_args(json!({
            "path": "f.txt",
            "edits": [],
            "oldText": "a",
            "newText": "b"
        }));
        assert_eq!(
            out,
            json!({ "path": "f.txt", "edits": [{ "oldText": "a", "newText": "b" }] })
        );
        // `oldText`/`newText` are stripped from the result (Pi's `{ ...rest, edits }` excludes them).
        assert!(out.get("oldText").is_none());
        assert!(out.get("newText").is_none());
    }

    /// Byte-diff vs Pi: a populated `edits` array PLUS a legacy pair yields the original edits with
    /// the pair appended (edit.ts:114-115 `[...legacy.edits]` then `push`).
    #[test]
    fn legacy_pair_appends_after_existing_edits() {
        let out = normalize_args(json!({
            "path": "f.txt",
            "edits": [{ "oldText": "x", "newText": "y" }],
            "oldText": "a",
            "newText": "b"
        }));
        assert_eq!(
            out,
            json!({
                "path": "f.txt",
                "edits": [
                    { "oldText": "x", "newText": "y" },
                    { "oldText": "a", "newText": "b" }
                ]
            })
        );
    }

    /// No `edits` key + a legacy pair builds a fresh single-element array (the common shorthand).
    #[test]
    fn legacy_pair_without_edits_builds_single_element_array() {
        let out = normalize_args(json!({ "path": "f.txt", "oldText": "a", "newText": "b" }));
        assert_eq!(
            out,
            json!({ "path": "f.txt", "edits": [{ "oldText": "a", "newText": "b" }] })
        );
    }

    /// A non-string `oldText`/`newText` leaves the args untouched (Pi edit.ts:110-112 early return).
    #[test]
    fn non_string_pair_is_left_untouched() {
        let out = normalize_args(json!({ "path": "f.txt", "oldText": 1, "newText": "b" }));
        assert_eq!(
            out,
            json!({ "path": "f.txt", "oldText": 1, "newText": "b" })
        );
    }

    /// `edits` as a JSON string is parsed to an array (Pi edit.ts:128-129), and a legacy pair then
    /// appends onto the parsed array.
    #[test]
    fn edits_string_parses_then_pair_appends() {
        let out = normalize_args(json!({
            "path": "f.txt",
            "edits": "[{\"oldText\":\"x\",\"newText\":\"y\"}]",
            "oldText": "a",
            "newText": "b"
        }));
        assert_eq!(
            out,
            json!({
                "path": "f.txt",
                "edits": [
                    { "oldText": "x", "newText": "y" },
                    { "oldText": "a", "newText": "b" }
                ]
            })
        );
    }

    // ---- Pi edit.ts:125-136 @0.84.3 — the two single-edit-object arms ----

    /// A BARE single edit object is wrapped into a one-element array
    /// (Pi `args.edits = [args.edits]`, edit.ts:134-135).
    #[test]
    fn bare_single_edit_object_is_wrapped() {
        let out = normalize_args(json!({
            "path": "f.txt",
            "edits": { "oldText": "a", "newText": "b" }
        }));
        assert_eq!(
            out,
            json!({ "path": "f.txt", "edits": [{ "oldText": "a", "newText": "b" }] })
        );
    }

    /// The wrap is VERBATIM: pi checks exactly `oldText`/`newText` and then re-uses the value it
    /// was given, so any extra keys the model attached ride along into `edits[0]`.
    #[test]
    fn bare_single_edit_object_is_wrapped_verbatim_with_extra_keys() {
        let out = normalize_args(json!({
            "path": "f.txt",
            "edits": { "oldText": "a", "newText": "b", "note": "x" }
        }));
        assert_eq!(
            out,
            json!({
                "path": "f.txt",
                "edits": [{ "oldText": "a", "newText": "b", "note": "x" }]
            })
        );
    }

    /// A JSON STRING that parses to a single edit object is wrapped
    /// (Pi `args.edits = [parsed]`, edit.ts:130-131).
    #[test]
    fn stringified_single_edit_object_is_wrapped() {
        let out = normalize_args(json!({
            "path": "f.txt",
            "edits": "{\"oldText\":\"a\",\"newText\":\"b\"}"
        }));
        assert_eq!(
            out,
            json!({ "path": "f.txt", "edits": [{ "oldText": "a", "newText": "b" }] })
        );
    }

    /// The string arm's trap: when the parse SUCCEEDS but yields neither an array nor a single edit
    /// object, pi assigns nothing — so `edits` keeps the ORIGINAL STRING, byte-identical to the
    /// parse-failure case (pi's empty `catch {}`, edit.ts:133). Pi never re-parses, so a
    /// double-encoded string (which parses to a `string`) is left alone too.
    #[test]
    fn string_arm_leaves_the_original_string_for_every_other_shape() {
        for s in [
            "{\"oldText\":\"a\"}",               // object, missing newText
            "{\"oldText\":1,\"newText\":\"b\"}", // object, non-string oldText
            "not json",                          // parse failure
            "17",                                // scalar
            "null",                              // parses to null
            "\"[{\\\"oldText\\\":\\\"a\\\",\\\"newText\\\":\\\"b\\\"}]\"", // double-encoded
        ] {
            let out = normalize_args(json!({ "path": "f.txt", "edits": s }));
            assert_eq!(out, json!({ "path": "f.txt", "edits": s }), "input {s:?}");
        }
    }

    /// Every non-string shape `isSingleEditInput` rejects is left byte-identical: a non-string
    /// property, a missing property, an array (already the target shape), and `null`.
    #[test]
    fn shapes_pi_rejects_are_left_untouched() {
        for edits in [
            json!({ "oldText": 1, "newText": "b" }),
            json!({ "oldText": "a" }),
            json!({ "newText": "b" }),
            json!([]),
            json!(null),
        ] {
            let out = normalize_args(json!({ "path": "f.txt", "edits": edits }));
            assert_eq!(out, json!({ "path": "f.txt", "edits": edits }), "{edits}");
        }
    }

    /// The wrap runs BEFORE the legacy `oldText`/`newText` append (edit.ts:125-136 then :138-146),
    /// so `{edits:{…}, oldText, newText}` yields TWO edits, the wrapped object first.
    #[test]
    fn wrapped_object_precedes_the_appended_legacy_pair() {
        let out = normalize_args(json!({
            "path": "f.txt",
            "edits": { "oldText": "al", "newText": "AL" },
            "oldText": "pha",
            "newText": "PHA"
        }));
        assert_eq!(
            out,
            json!({
                "path": "f.txt",
                "edits": [
                    { "oldText": "al", "newText": "AL" },
                    { "oldText": "pha", "newText": "PHA" }
                ]
            })
        );
    }

    /// `normalize_args` stays idempotent — required by the double application at
    /// [`Tool::prepare_arguments`] and inside [`EditTool::execute`]. Re-running sees `edits` as an
    /// array, so both wrap arms fall through.
    #[test]
    fn wrap_is_idempotent() {
        for raw in [
            json!({ "path": "f.txt", "edits": { "oldText": "a", "newText": "b" } }),
            json!({ "path": "f.txt", "edits": "{\"oldText\":\"a\",\"newText\":\"b\"}" }),
        ] {
            let once = normalize_args(raw);
            let twice = normalize_args(once.clone());
            assert_eq!(once, twice);
        }
    }

    /// The real preflight order (`prepare_arguments` -> `validate_tool_call`, preflight.rs:38-47):
    /// both single-edit shapes now clear the `edits:{type:"array"}` schema gate that used to answer
    /// ``schema validation failed at `$.edits`: expected array, got object``/`…got string`, while
    /// every shape pi rejects still dies there with its existing message.
    #[tokio::test]
    async fn preflight_accepts_the_wrapped_shapes_and_still_rejects_the_rest() {
        let edit = tool(PathBuf::from("/tmp"));
        for accepted in [
            json!({ "path": "a.txt", "edits": { "oldText": "alpha", "newText": "ALPHA" } }),
            json!({ "path": "a.txt", "edits": "{\"oldText\":\"alpha\",\"newText\":\"ALPHA\"}" }),
            json!({ "path": "a.txt", "edits": { "oldText": "a", "newText": "b", "note": "x" } }),
        ] {
            let prepared = edit.prepare_arguments(accepted.clone()).await;
            assert!(
                cyrup_provider::validate_tool_call(edit.parameters(), prepared).is_ok(),
                "should be accepted: {accepted}"
            );
        }
        for (rejected, detail) in [
            (
                json!({ "path": "a.txt", "edits": { "oldText": 1, "newText": "b" } }),
                "expected array, got object",
            ),
            (
                json!({ "path": "a.txt", "edits": { "oldText": "a" } }),
                "expected array, got object",
            ),
            (
                json!({ "path": "a.txt", "edits": "not json" }),
                "expected array, got string",
            ),
            (
                json!({ "path": "a.txt", "edits": "{\"oldText\":\"a\"}" }),
                "expected array, got string",
            ),
            (
                json!({ "path": "a.txt", "edits": null }),
                "expected array, got null",
            ),
        ] {
            let prepared = edit.prepare_arguments(rejected.clone()).await;
            let err = cyrup_provider::validate_tool_call(edit.parameters(), prepared)
                .expect_err(&format!("should be rejected: {rejected}"))
                .to_string();
            assert_eq!(
                err,
                format!("schema validation failed at `$.edits`: {detail}"),
                "{rejected}"
            );
        }
        // `edits: []` still clears the schema and still dies one layer down, in `execute`.
        let prepared = edit
            .prepare_arguments(json!({ "path": "a.txt", "edits": [] }))
            .await;
        assert!(cyrup_provider::validate_tool_call(edit.parameters(), prepared).is_ok());
    }

    /// Direct `execute`, bypassing the preflight seam: the defensive `normalize_args` at the top of
    /// `execute` wraps the bare object (extra key and all) before the `edits_ok` guard, so the edit
    /// is applied instead of answering `Edit tool input is invalid. …`. The legacy pair still
    /// appends after the wrapped edit.
    #[tokio::test]
    async fn execute_applies_both_the_wrapped_object_and_the_appended_legacy_pair() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        let edit = tool(dir.path().to_path_buf());

        edit.execute(
            ToolCallId::from("tc-wrap"),
            json!({ "path": "a.txt", "edits": { "oldText": "alpha", "newText": "ALPHA", "note": "x" } }),
            CancelToken::new(),
            noop_sink(),
        )
        .await
        .expect("bare single edit object must be wrapped and applied");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "ALPHA\n"
        );

        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        edit.execute(
            ToolCallId::from("tc-str"),
            json!({ "path": "a.txt", "edits": "{\"oldText\":\"alpha\",\"newText\":\"ALPHA\"}" }),
            CancelToken::new(),
            noop_sink(),
        )
        .await
        .expect("stringified single edit object must be wrapped and applied");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "ALPHA\n"
        );

        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        edit.execute(
            ToolCallId::from("tc-both"),
            json!({
                "path": "a.txt",
                "edits": { "oldText": "al", "newText": "AL" },
                "oldText": "pha",
                "newText": "PHA"
            }),
            CancelToken::new(),
            noop_sink(),
        )
        .await
        .expect("wrapped object plus legacy pair must apply two replacements");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "ALPHA\n"
        );
    }
    /// TOOL-046 — the declaration is UNCONDITIONAL: pi 0.86.0 removed the `PI_EXPERIMENTAL` gate
    /// and `core/tools/edit.ts:156` @v0.87.1 states the literal
    /// `constrainedSampling: { type: "json_schema", strict: "prefer" }`. No env is read here,
    /// because none is read upstream.
    #[test]
    fn edit_declares_strict_prefer_constrained_sampling_unconditionally() {
        let tool = tool(PathBuf::from("."));
        assert_eq!(
            tool.constrained_sampling(),
            Some(&ConstrainedSampling::Config(
                ConstrainedSamplingConfig::JsonSchema {
                    strict: StrictSampling::Prefer
                }
            ))
        );
    }
    // ---------------------------------------------------------------------------------------
    // [CYRUP-DELTA] Partial batch application, at the TOOL boundary. `edit_diff.rs` guards the
    // core; these guard the contract a model actually reads — what reached disk, and what the
    // error says about it. Pi discards the whole call on the first failing edit
    // (edit.ts:369-374), so there is nothing to port and every assertion here is a delta.
    // ---------------------------------------------------------------------------------------

    /// All three halves of "writes the survivors and then reports failure", because each is a
    /// separate way to be wrong: the call fails, the survivor reached DISK, and the message names
    /// what landed so the model does not re-send it.
    #[tokio::test]
    async fn a_partial_batch_writes_the_survivors_and_names_them_in_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "one\ntwo\nthree\n").unwrap();
        let edit = tool(dir.path().to_path_buf());

        let err = edit
            .execute(
                ToolCallId::from("tc-partial"),
                json!({ "path": "f.txt", "edits": [
                    { "oldText": "one", "newText": "1" },
                    { "oldText": "zzz", "newText": "9" },
                ] }),
                CancelToken::new(),
                noop_sink(),
            )
            .await
            .unwrap_err();

        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "1\ntwo\nthree\n",
            "the surviving edit must reach disk — that is the whole feature"
        );
        // Asserted WHOLE. This sentence is the deliverable; a `contains` on a fragment would pass
        // through a mangled one, and the model's next move depends on reading it correctly.
        assert_eq!(
            err.to_string(),
            "Could not find edits[1] in f.txt. The oldText must match exactly including all \
             whitespace and newlines.\n\nedits[0] applied successfully and f.txt was written. \
             Do not re-send them — reply with corrected versions of the edits above."
        );
    }

    /// `split_last`'s multi-element arm. The guard above only ever reaches `Some((last, []))`, so
    /// a broken list join — "edits[3] applied successfully", or a stray Oxford comma — survives it.
    #[tokio::test]
    async fn several_applied_indices_are_listed_in_the_partial_batch_message() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "a\nb\nc\nd\n").unwrap();
        let edit = tool(dir.path().to_path_buf());

        let err = edit
            .execute(
                ToolCallId::from("tc-list"),
                json!({ "path": "f.txt", "edits": [
                    { "oldText": "a", "newText": "A" },
                    { "oldText": "b", "newText": "B" },
                    { "oldText": "zzz", "newText": "Z" },
                    { "oldText": "d", "newText": "D" },
                ] }),
                CancelToken::new(),
                noop_sink(),
            )
            .await
            .unwrap_err();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A\nB\nc\nD\n");
        assert!(
            err.to_string().contains(
                "edits[0], edits[1] and edits[3] applied successfully and f.txt was written."
            ),
            "got: {err}"
        );
    }

    /// The success path is untouched: `partial_batch_message` must not appear when nothing failed,
    /// and the count still names every edit in the call. The only existing coverage of this line
    /// is a `contains("Successfully replaced")` on a SINGLE edit
    /// (`cross_registry_mutation_lock.rs:264`), which cannot see a wrong count.
    #[tokio::test]
    async fn a_fully_successful_batch_still_reports_pis_success_line() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "a\nb\nc\nd\n").unwrap();
        let edit = tool(dir.path().to_path_buf());

        let out = edit
            .execute(
                ToolCallId::from("tc-ok"),
                json!({ "path": "f.txt", "edits": [
                    { "oldText": "a", "newText": "A" },
                    { "oldText": "b", "newText": "B" },
                ] }),
                CancelToken::new(),
                noop_sink(),
            )
            .await
            .unwrap();

        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A\nB\nc\nd\n");
        assert_eq!(
            first_text(&out),
            "Successfully replaced 2 block(s) in f.txt."
        );
        assert!(
            out.details.is_some(),
            "the success path still carries the diff/patch details"
        );
    }
}
