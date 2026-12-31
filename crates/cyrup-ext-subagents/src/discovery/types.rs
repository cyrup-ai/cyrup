//! Shared agent/chain definition types (func-SA §4.1/§5.1, R-SA-001..022; arch-SA §3.3).
//!
//! Pure type definitions — no discovery/merge/parsing logic lives here. That logic is owned by
//! this module's siblings: `frontmatter.rs` (parsing), `merge.rs` (four-tier precedence merge and
//! settings-override application), `chains.rs` (chain-file discovery), `management.rs` (CRUD).
//!
//! **Correction #2 (binding):** `AgentDefinition` deliberately does **not** implement
//! `cyrup_resources::discovery::Named`, and this module does not build on top of
//! `cyrup_resources::discovery::ResourceSet<T>`. `ResourceSet::build` (`crates/cyrup-resources/
//! src/discovery.rs`) performs a single stable-sort-by-`ResourceScope::precedence_rank`-then-
//! first-key-wins dedup — a *symmetric* rule appropriate to Pi's skill/prompt/theme precedence,
//! but unable to express R-SA-002's deliberately *asymmetric* rule (Package tier is
//! first-seen-wins; User and Project tiers are last-seen-wins). `merge.rs` implements the
//! four-tier Builtin/Package/User/Project merge as a bespoke, plain algorithm directly per
//! func-SA §6.2 / arch-SA §6.2, keyed on the runtime name (`AgentDefinition::name`) via ordinary
//! `HashMap`/`Vec` operations — never by forcing `AgentDefinition` through `ResourceSet<T>`'s
//! `Named` trait bound. `AgentSource::precedence_rank` below exists for `merge.rs` to consult
//! directly, not to feed a `ResourceScope`-shaped generic primitive.
//!
//! Agent/chain **discovery plumbing** (manifest declarations, package-root enumeration, path
//! resolution) is still shared with `cyrup-resources` per R-SA-020 — only the *precedence
//! semantics* are bespoke (R-SA-021). That plumbing is consumed in `mod.rs`/`chains.rs`, not
//! here.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

use cyrup_core::{ModelId, ProviderId};

use crate::fork_context::ContextMode;

// ---------------------------------------------------------------------------------------------
// Provenance / scoping (R-SA-001..004, R-SA-013, R-SA-014)
// ---------------------------------------------------------------------------------------------

/// Provenance/precedence tag for an [`AgentDefinition`] or [`ChainDefinition`] (R-SA-001).
///
/// Fixed precedence order, lowest to highest: `Builtin < Package < User < Project`. On a
/// runtime-name collision, Project wins over User wins over Package wins over Builtin
/// (R-SA-001). Only `User`/`Project` are writable via management actions (R-SA-014) — a
/// create/update/delete/rename targeting a `Builtin`- or `Package`-sourced agent MUST fail with
/// a read-only error (enforced in `management.rs`, not here).
///
/// SUBA-084 — `Runtime` is pi's fifth `AgentSource` (`agents.ts:30` @v0.64.0: `"builtin" |
/// "package" | "user" | "project" | "runtime"`): an agent registered IN-PROCESS through
/// [`crate::discovery::runtime_registry::RuntimeAgentRegistry`], with `file_path` `runtime:<name>`
/// and no file behind it. It takes NO part in the four-tier precedence merge — a runtime agent
/// whose name or alias collides with any configured agent FAILS discovery closed
/// (`runtime-agent-registry.ts:408-421`) instead of shadowing or being shadowed — and is
/// appended after the merged result (`:428`). Where a name-resolution rank IS consulted
/// (`effectiveAgentMatch`'s `sourceRank`, `agents.ts:687`), runtime outranks project.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentSource {
    Builtin,
    Package,
    User,
    Project,
    Runtime,
}

impl AgentSource {
    /// Precedence rank consulted directly by `merge.rs`'s bespoke four-tier algorithm — **lower
    /// rank wins** on a same-name collision (R-SA-001). Mirrors the *pattern* of
    /// `cyrup_resources::scope::ResourceScope::precedence_rank` (an explicit method rather than a
    /// derived `Ord`) without reusing that enum's 9-variant, symmetric-precedence semantics
    /// (R-SA-021; see module doc above).
    ///
    /// `Runtime` shares `Project`'s rank 0 only so the "lower wins" contract stays total over the
    /// enum; `merge.rs` never sees a `Runtime` agent (they are merged AFTER the four tiers by
    /// `runtime_registry::merge_runtime_agents`, which fails closed on a collision rather than
    /// ranking one). See [`AgentSource`]'s own doc.
    pub fn precedence_rank(self) -> u8 {
        match self {
            AgentSource::Project | AgentSource::Runtime => 0,
            AgentSource::User => 1,
            AgentSource::Package => 2,
            AgentSource::Builtin => 3,
        }
    }

    /// Only `User`/`Project` sources are writable through management (create/update/delete/
    /// rename) actions (R-SA-014).
    pub fn is_writable(self) -> bool {
        matches!(self, AgentSource::User | AgentSource::Project)
    }
}

/// A read filter over discovered agents, distinct from [`AgentSource`] (func-SA §4.1). Default
/// execution scope is `Both`. Used by management/introspection listings (which MUST include
/// disabled agents, R-SA-013) as well as by execution-time discovery (which MUST exclude
/// disabled agents, R-SA-013) via a separate flag carried alongside this scope by the discovery
/// entry points in `mod.rs` — this type alone only narrows *which directories* are scanned.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentReadScope {
    User,
    Project,
    #[default]
    Both,
}

// ---------------------------------------------------------------------------------------------
// Tool / system-prompt / output shapes referenced by AgentDefinition
// ---------------------------------------------------------------------------------------------

/// One entry of an agent's `tools` allowlist, split into its three possible shapes at parse time
/// (func-SA §4.1: "builtin-tool names vs. `mcp:`-prefixed vs. extension-path entries, split at
/// parse time"). Nested-fanout eligibility (R-SA-016/DI-SA-7) is an **exact-name** check against
/// [`ToolRef::Builtin`] only — an `mcp:`-prefixed entry with the same literal name MUST NOT
/// count, and no substring/fuzzy match is permitted; that check itself is owned by the spawn
/// boundary (R-SA-041 in arch-SA numbering / func-SA R-SA-016), not this type, but the shape
/// distinction that makes an exact check possible is fixed here.
// Adjacently tagged (`tag` + `content`), not internally tagged: every variant is a newtype
// wrapping a bare `String`, and serde's internal tagging (`tag` alone) cannot represent a
// newtype-over-primitive variant — it can only inject the tag key into a variant that itself
// serializes as a map/struct, so a `Builtin("read")` would fail to serialize at all ("cannot
// serialize tagged newtype variant ToolRef::Builtin containing a string"). Adjacent tagging emits
// `{"kind":"builtin","content":"read"}`, which round-trips losslessly and still preserves the
// variant distinction (a bare-string form could not tell `Builtin("read")` from
// `ExtensionPath("read")`). This makes the `tools` field of the serializable `ResolvedAgentPersona`
// survive the RunnerConfig JSON round-trip that carries the real persona to the re-exec'd child.
#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize)]
#[serde(tag = "kind", content = "content", rename_all = "camelCase")]
pub enum ToolRef {
    /// A literal cyrup builtin-tool identifier (e.g. `"subagent"`, `"read"`, `"edit"`).
    Builtin(String),
    /// An `mcp:`-prefixed tool entry. The `mcp:` prefix is STRIPPED when this variant is built
    /// from a raw tools-list string (`from_tool_string`/`frontmatter::parse_tool_refs`/pi's
    /// `splitToolList`), so it holds the bare `<server>.<tool>` identifier; the `Mcp` variant tag
    /// itself (not a textual prefix) is what keeps it distinct from a [`ToolRef::Builtin`] of the
    /// same bare name across the adjacently-tagged serde round-trip.
    Mcp(String),
    /// An extension-path entry (a resolvable extension-owned tool identifier that is neither a
    /// builtin nor `mcp:`-prefixed).
    ExtensionPath(String),
}

impl ToolRef {
    /// The literal builtin-tool identifier this extension registers for subagent delegation
    /// (R-SA-016/DI-SA-7's exact-name check target). Canonical value lives here so every
    /// consumer (discovery's own nested-fanout-eligibility note, R-SA-022, and the spawn
    /// boundary's canonical enforcement, R-SA-041/R-SA-016) references the same literal.
    pub const SUBAGENT_BUILTIN_TOOL_NAME: &'static str = "subagent";

    /// Exact-name nested-fanout eligibility check (R-SA-016/DI-SA-7): true iff this ref is the
    /// literal builtin subagent-delegation tool — never true for an `mcp:`-prefixed or
    /// extension-path entry sharing the same bare name.
    pub fn is_subagent_builtin(&self) -> bool {
        matches!(self, ToolRef::Builtin(name) if name == Self::SUBAGENT_BUILTIN_TOOL_NAME)
    }

    /// Split one raw `tools`-list string into its typed [`ToolRef`] shape, exactly as
    /// `frontmatter::parse_tool_refs` and pi's `splitToolList` (`agents.ts:531-545`) do: an
    /// `mcp:`-prefixed entry becomes [`ToolRef::Mcp`] with the `mcp:` PREFIX STRIPPED (so
    /// `"mcp:server.tool"` → `Mcp("server.tool")`, matching pi's `tool.slice(4)`); every other
    /// entry becomes [`ToolRef::Builtin`]. Used by this type's own string-form [`Deserialize`](
    /// serde::Deserialize) so a pi-shaped settings `tools: ["bash", "mcp:x"]` array deserializes
    /// identically to how the frontmatter parser splits the same list.
    pub fn from_tool_string(raw: &str) -> ToolRef {
        match raw.strip_prefix("mcp:") {
            Some(rest) => ToolRef::Mcp(rest.to_string()),
            None => ToolRef::Builtin(raw.to_string()),
        }
    }
}

// `ToolRef` SERIALIZES (derive above) as the adjacently-tagged `{"kind":..,"content":..}` map so the
// `Builtin`/`Mcp`/`ExtensionPath` distinction round-trips losslessly through the `RunnerConfig` JSON
// that carries a resolved persona to the re-exec'd child. Its `Deserialize`, hand-written here,
// accepts BOTH that map form (for the round-trip) AND a bare tool-name string (for pi-shaped
// `settings.json` `tools`/override lists, where an entry is just `"bash"` or `"mcp:x"`).
impl<'de> serde::Deserialize<'de> for ToolRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ToolRefVisitor;

        impl<'de> serde::de::Visitor<'de> for ToolRefVisitor {
            type Value = ToolRef;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(
                    "a tool-name string (e.g. \"read\" or \"mcp:server.tool\") or a {kind, content} object",
                )
            }

            fn visit_str<E>(self, v: &str) -> Result<ToolRef, E>
            where
                E: serde::de::Error,
            {
                Ok(ToolRef::from_tool_string(v))
            }

            fn visit_map<A>(self, mut map: A) -> Result<ToolRef, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut kind: Option<String> = None;
                let mut content: Option<String> = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "content" => {
                            if content.is_some() {
                                return Err(serde::de::Error::duplicate_field("content"));
                            }
                            content = Some(map.next_value()?);
                        }
                        _ => {
                            let _: serde::de::IgnoredAny = map.next_value()?;
                        }
                    }
                }
                let kind = kind.ok_or_else(|| serde::de::Error::missing_field("kind"))?;
                let content = content.ok_or_else(|| serde::de::Error::missing_field("content"))?;
                match kind.as_str() {
                    "builtin" => Ok(ToolRef::Builtin(content)),
                    "mcp" => Ok(ToolRef::Mcp(content)),
                    "extensionPath" => Ok(ToolRef::ExtensionPath(content)),
                    other => Err(serde::de::Error::unknown_variant(
                        other,
                        &["builtin", "mcp", "extensionPath"],
                    )),
                }
            }
        }

        deserializer.deserialize_any(ToolRefVisitor)
    }
}

/// How an agent's own frontmatter `systemPrompt` body combines with the orchestrator-injected
/// scaffolding (acceptance contract, skill pointers, project context) around it (func-SA §4.1).
/// Discovery-time default depends on the agent's **local name** (R-SA-018): `Append` when local
/// name is exactly `"delegate"` (even if packaged), else `Replace`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SystemPromptMode {
    Append,
    Replace,
}

/// Where/how a run's final output is written, at the granularity `AgentDefinition::output`
/// (agent-level default) and `RunOptions::output_mode` (per-call override) both share (func-SA
/// §4.1/§4.3). `FileOnly` requires an accompanying output path to be present somewhere in the
/// resolved chain, or the run MUST fail fast before any subprocess is spawned (R-SA-025) — that
/// validation is owned by `exec/`, not this type.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OutputMode {
    Inline,
    FileAndInline,
    FileOnly,
}

/// An agent-level default output path/mode pair (func-SA §4.1 `AgentDefinition::output`). A
/// per-call `RunOptions` may override either field independently; absence here means "no
/// agent-level default," not "inline" — the effective default is resolved by `exec/`'s config
/// layering (R-SA-133), not by this type.
#[derive(Clone, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputSpec {
    pub path: Option<PathBuf>,
    pub mode: Option<OutputMode>,
}

// ---------------------------------------------------------------------------------------------
// Three-state override delta (R-SA-011)
// ---------------------------------------------------------------------------------------------

/// Three-state per-field override delta (R-SA-011). MUST NOT collapse to a plain `Option<T>` —
/// that would lose the explicit-clear sentinel, conflating "the settings layer didn't mention
/// this field" with "the settings layer explicitly wants this field removed."
///
/// - `Unset` — the override delta says nothing about this field; leave the agent's own resolved
///   value (frontmatter or prior-layer default) untouched.
/// - `ExplicitClear` — the override delta explicitly requests this field be cleared/reset to its
///   type's absence (e.g. `None`, empty `Vec`), distinct from simply never having set it.
/// - `Value(T)` — the override delta supplies a concrete replacement value.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum OverrideField<T> {
    #[default]
    Unset,
    ExplicitClear,
    Value(T),
}

impl<T> OverrideField<T> {
    /// True unless this delta is `Unset` — i.e. the override delta says *something* (either an
    /// explicit clear or an explicit value) about this field. Used by `merge.rs` to decide which
    /// settings keys an override applied (provenance) and whether an entry says anything at all.
    pub fn is_present(&self) -> bool {
        !matches!(self, OverrideField::Unset)
    }

    /// True iff this delta is `Unset`. Used as a `#[serde(skip_serializing_if)]` predicate on every
    /// [`AgentOverrideConfig`] field so an untouched override field is OMITTED from serialized
    /// settings/profile JSON — rather than emitted as `null`, which the three-state `Deserialize`
    /// below (which reads a JSON `false` as [`OverrideField::ExplicitClear`] and any other value as
    /// [`OverrideField::Value`]) could not round-trip back to `Unset`.
    pub fn is_unset(&self) -> bool {
        matches!(self, OverrideField::Unset)
    }
}

/// Deserialize-only sentinel that accepts EXCLUSIVELY the JSON literal boolean `false` — the shape
/// pi uses to explicitly CLEAR a `string | false` / `string[] | false` override field
/// (`agents.ts:66-77`). It is tried only AFTER a concrete `Value(T)` (see the `untagged` helper in
/// [`OverrideField`]'s `Deserialize`), which is what lets a genuinely boolean-typed override field
/// (`disabled`, where `false` is a real VALUE, not a clear) keeps `false` as
/// `Value(false)` while a `string`/`array`-typed field reads `false` as
/// [`OverrideField::ExplicitClear`].
struct OverrideClearSentinel;

impl<'de> serde::Deserialize<'de> for OverrideClearSentinel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FalseOnly;

        impl<'de> serde::de::Visitor<'de> for FalseOnly {
            type Value = OverrideClearSentinel;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("the literal boolean `false` (an explicit-clear sentinel)")
            }

            fn visit_bool<E>(self, v: bool) -> Result<OverrideClearSentinel, E>
            where
                E: serde::de::Error,
            {
                if v {
                    Err(E::invalid_value(serde::de::Unexpected::Bool(true), &self))
                } else {
                    Ok(OverrideClearSentinel)
                }
            }
        }

        deserializer.deserialize_bool(FalseOnly)
    }
}

impl<T: serde::Serialize> serde::Serialize for OverrideField<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            // Never actually reached for an [`AgentOverrideConfig`] field (each is
            // `skip_serializing_if = "OverrideField::is_unset"`); `null` is the least-surprising
            // fallback should any other serializer reach it directly.
            OverrideField::Unset => serializer.serialize_none(),
            OverrideField::ExplicitClear => serializer.serialize_bool(false),
            OverrideField::Value(v) => v.serialize(serializer),
        }
    }
}

impl<'de, T> serde::Deserialize<'de> for OverrideField<T>
where
    T: serde::Deserialize<'de>,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Try a concrete `Value(T)` FIRST; only a genuine JSON `false` that is not itself a valid
        // `T` (i.e. a `string|false` / `array|false` field) falls through to the clear sentinel.
        // For a `bool`-typed `T` (`disabled`), `false` deserializes as
        // `Value(false)` and never reaches the sentinel — matching pi, where those fields are plain
        // booleans and `false` is a real value.
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw<U> {
            Value(U),
            Clear(OverrideClearSentinel),
        }

        match Raw::<T>::deserialize(deserializer)? {
            Raw::Value(v) => Ok(OverrideField::Value(v)),
            Raw::Clear(OverrideClearSentinel) => Ok(OverrideField::ExplicitClear),
        }
    }
}

/// Deserialize-only sentinel that accepts EXCLUSIVELY the JSON string `"inherit"` — the third,
/// `tools`-only shape in pi's `tools?: string[] | false | "inherit"` (`agents.ts:98`). Kept a
/// distinct type (rather than a bare string compare) so the `untagged` helper in
/// [`ToolsOverrideField`]'s `Deserialize` can discriminate it from a genuine tool-name string
/// without any tool list ever being able to masquerade as it.
struct ToolsInheritSentinel;

impl<'de> serde::Deserialize<'de> for ToolsInheritSentinel {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct InheritOnly;

        impl serde::de::Visitor<'_> for InheritOnly {
            type Value = ToolsInheritSentinel;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("the literal string `\"inherit\"` (a tools inherit sentinel)")
            }

            fn visit_str<E>(self, v: &str) -> Result<ToolsInheritSentinel, E>
            where
                E: serde::de::Error,
            {
                if v == TOOLS_OVERRIDE_INHERIT {
                    Ok(ToolsInheritSentinel)
                } else {
                    Err(E::invalid_value(serde::de::Unexpected::Str(v), &self))
                }
            }
        }

        deserializer.deserialize_str(InheritOnly)
    }
}

/// The literal settings value that requests "drop the tool restriction entirely" — pi's
/// `"inherit"` arm of `tools?: string[] | false | "inherit"` (`agents.ts:98`), consumed by
/// `applyToolsOverride` (`agents.ts:1237-1246`).
pub const TOOLS_OVERRIDE_INHERIT: &str = "inherit";

/// FOUR-state override delta for the one pi override field that has a third non-`Unset` shape:
/// `tools?: string[] | false | "inherit"` (`agents.ts:98`). It cannot be an
/// [`OverrideField<Vec<ToolRef>>`], because pi's `applyToolsOverride` (`agents.ts:1237-1246`)
/// gives its three stated shapes three DIFFERENT outcomes, and the middle two are opposites:
///
/// - `["a","b"]` -> `tools = Some([a, b])` — replace the allowlist.
/// - `false` -> `splitToolList([])` -> `tools = Some([])` — the EMPTY allowlist, i.e. "this agent
///   may call no tools at all". A restriction, not the absence of one.
/// - `"inherit"` -> `delete target.tools` -> `tools = None` — NO restriction: the child sees the
///   parent's full tool surface.
///
/// Collapsing `"inherit"` into the clear sentinel would therefore invert a security boundary
/// (open the full tool surface where the operator asked for none, or vice versa), so the two stay
/// separate variants. Before this type existed, `tools: "inherit"` was not merely mis-applied — it
/// failed the whole settings read with [`crate::error::SubagentError::MalformedSettings`], because
/// a JSON string deserializes as neither `Vec<ToolRef>` nor the `false`-only clear sentinel.
///
/// pi's `mcpDirectTools` companion (deleted alongside `tools` on `"inherit"`, repopulated by
/// `splitToolList` otherwise) has no separate field here: this crate carries MCP direct tools
/// INSIDE the same list as [`ToolRef::Mcp`], so one field covers both.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum ToolsOverrideField {
    /// The delta says nothing about `tools`; leave the agent's own resolved list untouched.
    #[default]
    Unset,
    /// pi `false`: reset to the EMPTY allowlist (`Some(vec![])`, "no tools"), NOT to `None`.
    ExplicitClear,
    /// pi `"inherit"`: drop the restriction entirely (`None`, "no allowlist to enforce").
    Inherit,
    /// pi `string[]`: replace the allowlist with exactly these tools.
    Value(Vec<ToolRef>),
}

impl ToolsOverrideField {
    /// True unless this delta is `Unset` — mirrors [`OverrideField::is_present`], including its
    /// role in `merge.rs`'s provenance and in [`AgentOverrideConfig::is_empty`].
    pub fn is_present(&self) -> bool {
        !matches!(self, ToolsOverrideField::Unset)
    }

    /// True iff this delta is `Unset` — the `#[serde(skip_serializing_if)]` predicate, mirroring
    /// [`OverrideField::is_unset`].
    pub fn is_unset(&self) -> bool {
        matches!(self, ToolsOverrideField::Unset)
    }
}

impl serde::Serialize for ToolsOverrideField {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            // Never reached for an [`AgentOverrideConfig::tools`] (it is
            // `skip_serializing_if = "ToolsOverrideField::is_unset"`); `null` is the
            // least-surprising fallback should any other serializer reach it directly.
            ToolsOverrideField::Unset => serializer.serialize_none(),
            ToolsOverrideField::ExplicitClear => serializer.serialize_bool(false),
            ToolsOverrideField::Inherit => serializer.serialize_str(TOOLS_OVERRIDE_INHERIT),
            ToolsOverrideField::Value(v) => v.serialize(serializer),
        }
    }
}

impl<'de> serde::Deserialize<'de> for ToolsOverrideField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Order mirrors [`OverrideField`]'s: the concrete list FIRST, then the two scalar
        // sentinels, neither of which a JSON array can ever satisfy.
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Value(Vec<ToolRef>),
            Clear(OverrideClearSentinel),
            Inherit(ToolsInheritSentinel),
        }

        match Raw::deserialize(deserializer)? {
            Raw::Value(v) => Ok(ToolsOverrideField::Value(v)),
            Raw::Clear(OverrideClearSentinel) => Ok(ToolsOverrideField::ExplicitClear),
            Raw::Inherit(ToolsInheritSentinel) => Ok(ToolsOverrideField::Inherit),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Override provenance / settings shapes (R-SA-009..012, §4.1)
// ---------------------------------------------------------------------------------------------

/// Which settings scope produced an applied [`AgentOverrideInfo`] (R-SA-012's project-beats-user
/// precedence operates over exactly these two scopes; a `subagents.overrides.<name>` entry can
/// live at either).
///
/// "Project beats user" is one rule with two shapes, and `discovery/merge.rs` keeps them apart
/// because pi does: for a BUILTIN agent the project entry wins by DISCARDING the user entry
/// (`applyBuiltinOverrides`' return-per-branch ladder, `agents.ts:1492-1524`), while for a CUSTOM
/// agent both entries apply, user first, and the project one merely lands on top
/// (`applyCustomAgentOverrides`, `agents.ts:1538-1559`). Only the second shape can put both
/// variants into one [`AgentOverrideInfo::field_scopes`] entry.
///
/// `Ord`/`Hash` exist so this can be a [`BTreeSet`] element (pi stores `fieldScopes[field]` as a
/// sorted string array, `agents.ts:1423`). The derived order is declaration order — `User` before
/// `Project` — which is NOT pi's, since pi sorts the strings and gets `"project"` before `"user"`.
/// Nothing depends on the difference: every reader tests membership
/// (`subagents-admin.ts:283`'s `.includes("user")`), never position.
#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum OverrideScope {
    User,
    Project,
}

/// Provenance attached to an [`AgentDefinition`] whose fields were adjusted by a settings-based
/// override (func-SA §4.1). Present only when at least one override field actually applied;
/// `base_snapshot` retains the pre-override definition so callers (notably management/diagnostic
/// surfaces) can show "what changed and from where" without re-deriving it from settings state a
/// second time.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentOverrideInfo {
    /// The scope of the LAST pass that applied something, not "the only scope involved" — see
    /// [`Self::field_scopes`] for the per-key truth. pi builds the record with `{ ...meta, ... }`
    /// (`agents.ts:1416`), so the current pass's `scope`/`path` overwrite the previous pass's while
    /// `fields`/`fieldScopes` accumulate underneath. For a custom agent carrying entries at both
    /// scopes this is therefore always `Project`, even for the keys only the user entry set.
    pub scope: OverrideScope,
    /// The `settings.json` that [`Self::scope`] names — never the agent's own `.md` path. Last
    /// writer wins, for the same reason as [`Self::scope`].
    pub settings_path: PathBuf,
    /// The agent definition as parsed from disk, before the FIRST override touched it — pi
    /// `agent.override?.base ?? cloneOverrideBase(agent)` (`agents.ts:1417`), which reuses an
    /// existing record's base rather than re-snapshotting. It is deliberately not "before the
    /// override named by [`Self::scope`]": on a custom agent whose project entry layers over a user
    /// entry, re-snapshotting would fold the user override into the baseline and hide it from
    /// `savesThroughSettings`' effective-vs-base comparison (`subagents-admin.ts:136`).
    ///
    /// Boxed to avoid inflating the common (no-override) `AgentDefinition` size for the rare
    /// overridden case.
    pub base_snapshot: Box<AgentDefinition>,
    /// pi `BuiltinAgentOverrideInfo.fields` (`agents.ts:118`, built at `:1418`) — the union of
    /// every settings key that has been applied to this agent, ACROSS scopes.
    ///
    /// `savesThroughSettings`'s second clause (`subagents-admin.ts:129`) reads this and has no
    /// other data source: it decides whether `/subagents` persists an edit into settings or
    /// rewrites the agent's own frontmatter file.
    ///
    /// **Key spelling is load-bearing.** These are pi's own `BuiltinAgentOverrideConfig` JSON keys
    /// (`agents.ts:85-112`) in on-disk camelCase — `model`, `thinking`, `systemPrompt`,
    /// `subagentOnlyExtensions`, … — matching this crate's
    /// [`AgentOverrideConfig`] `#[serde(rename_all = "camelCase")]` names, never the Rust field
    /// names. `subagents-admin.ts:117`'s `EditableOverrideField` is a union of exactly these
    /// strings and `:129` tests membership with them literally.
    ///
    /// Two things it does NOT contain, both matching upstream:
    /// - a key stated in settings but not written by the apply pass — currently only a
    ///   `description: false`, which both apply sites in `merge.rs` ignore (see
    ///   [`AgentOverrideConfig::description`]);
    /// - anything at all from the bulk `subagents.disableThinking` clear, whose provenance record
    ///   (pi `clearBuiltinThinking`, `agents.ts:1469`) omits `fields`/`fieldScopes` entirely. An
    ///   agent whose only "override" is that clear therefore has an `AgentOverrideInfo` with EMPTY
    ///   `fields` — readers must not treat non-`None` provenance as implying a non-empty set.
    pub fields: BTreeSet<String>,
    /// pi `BuiltinAgentOverrideInfo.fieldScopes` (`agents.ts:119`, accumulated at `:1421-1424`) —
    /// per field, EVERY scope that contributed it. Its key set is always exactly
    /// [`Self::fields`]; the two are populated from one set of applied keys in `merge.rs`.
    ///
    /// `persistSettingsField`'s `shadowsLowerScope` branch (`subagents-admin.ts:283`) reads this
    /// and has no other data source: it is how `/subagents` warns that the user-scope value the
    /// human just edited is shadowed by a project-scope one.
    ///
    /// A two-element entry is reachable for CUSTOM agents only, and only because
    /// `applyCustomAgentOverrides` applies **user THEN project** cumulatively (`agents.ts:1538-1559`,
    /// whose own comment says *"Apply user then project so project fields win without dropping
    /// user-only fields"*) — which `discovery/merge.rs`'s `apply_custom_agent` now does. For a
    /// BUILTIN agent the ladder at `agents.ts:1492-1524` runs exactly one pass, so every entry here
    /// is a singleton; that is upstream's shape, not a gap.
    pub field_scopes: BTreeMap<String, BTreeSet<OverrideScope>>,
}

/// Per-field three-state override delta for one agent name, as read from
/// `subagents.agentOverrides.<name>` in `cyrup-config`'s layered, untyped settings map (func-SA
/// §4.1). Every field below is exactly one field of pi's `BuiltinAgentOverrideConfig`
/// (`agents/agents.ts:85-112` @v0.68.0 — note the PATH: the file moved to `src/agents/` and an
/// unqualified `agents.ts:80-103` was both a v0.43.0 line range and a v0.43.0 location).
///
/// **The census, at v0.68.0** (`:86-111` are the 26 field declarations inside the `:85-112`
/// block):
///
/// - **26 keys upstream.**
/// - **23 modeled here**, and `merge.rs`'s private `builtin_applied_keys` is the mechanical
///   statement of which — its list carries 24 entries, being those 23 plus `fallbackModels`,
///   which is cyrup's OWN key and has no `BuiltinAgentOverrideConfig` counterpart at any tag.
///   SUBA-096 added the last three: [`Self::output_mode`], [`Self::fast`] and
///   [`Self::acceptance_role`] — each with a reader, not just a slot: an override field nothing
///   consumes is the same silent drop one layer down.
/// - **3 unmodeled**: `machine`, `inheritGlobalContext`, `mutationTools`. They are named in
///   [`UNPORTED_OVERRIDE_KEYS`] and REPORTED when set (a non-fatal settings diagnostic), never
///   silently dropped. The census test `agent_override_config_models_every_v0_68_0_key_or_names_it_unported`
///   pins the literal 26-key list against modeled ∪ unported.
///   *SUBA-101/102 (2026-09-23):* `inheritGlobalContext` and `mutationTools` are now modeled —
///   validated with pi's text in `parse_subagent_settings`, applied in `merge.rs`, consumed by
///   the child prompt rewrite and the mutation classifier — and have left
///   [`UNPORTED_OVERRIDE_KEYS`].
///
/// (`defaultProvider` left the unmodeled list with SUBA-088 — see [`Self::default_provider`].)
///
/// Shapes:
///
/// - pi's `string | false` / `string[] | false` / `AgentDefaultContext | false` fields
///   (`model`/`fallbackModels`/`thinking`/`defaultContext`/`skills`/`tools`/
///   `subagentOnlyExtensions`) are three-state [`OverrideField<T>`] where a JSON `false`
///   deserializes to [`OverrideField::ExplicitClear`] (pi's explicit "reset this field" sentinel).
/// - pi's plain `boolean` / `SystemPromptMode` / `string` fields (no `| false`:
///   `description`/`systemPromptMode`/`inheritProjectContext`/`inheritSkills`/`disabled`/
///   `systemPrompt`) are also [`OverrideField<T>`]. What a JSON `false` means for
///   them depends on `T`, and the two cases differ — the untagged `Deserialize` below tries
///   `Value(T)` first and only falls through to the clear sentinel when that arm rejects the input:
///   - `T = bool` (`inheritProjectContext`/`inheritSkills`/`disabled`): the
///     `Value` arm ACCEPTS `false`, so it is a real `Value(false)` and never a clear. This is the
///     case the port has always relied on.
///   - `T = String` / `SystemPromptMode` (`description`/`systemPrompt`/`systemPromptMode`): the
///     `Value` arm REJECTS a bool, so a JSON `false` DOES reach the sentinel and yields
///     [`OverrideField::ExplicitClear`] — a state pi has no meaning for on these keys. It is
///     therefore reachable from a settings file and each apply site must decide what to do with it
///     rather than fall into a default. `merge.rs` ignores it for `description` (blanking the text
///     the parent model selects on would be the worse failure) and both apply sites agree.
///
/// **Not present:** pi deliberately has NO `maxSubagentDepth` settings override — an agent's
/// `maxSubagentDepth` is a frontmatter / `config.json` concern only, resolved by
/// `registration::resolve_effective_config`, never by a per-agent settings-override delta. An
/// earlier port invented one; it is dropped here (Tier 7).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct AgentOverrideConfig {
    /// pi `description?: string` (`agents.ts:81`) — a plain string with NO `| false` clear form.
    /// Replaces [`AgentDefinition::description`], the text the parent model reads when choosing an
    /// agent, which is why an operator needs to be able to retune it from settings without editing
    /// a packaged agent file.
    ///
    /// `Unset` and `Value` are the only MEANINGFUL states, but [`OverrideField::ExplicitClear`] is
    /// still REACHABLE: `OverrideField<String>`'s untagged `Deserialize` falls through to the clear
    /// sentinel for a JSON `false` because the `Value(String)` arm rejects a bool. pi assigns that
    /// `false` straight into a string-typed field (`agents.ts:1258`), so there is no parity target
    /// to copy; both apply sites in `merge.rs` therefore IGNORE the clear, leaving the agent's own
    /// description intact rather than blanking the text agent selection depends on.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub description: OverrideField<String>,
    /// SUBA-157 — pi `advertise?: boolean` (`src/agents/agents.ts:91` @ad11b7ab; parsed `:1047-1050`,
    /// applied `:1500` as `next.advertise = override.advertise`). Lets settings opt a builtin or
    /// custom agent into (or out of) the parent prompt's `<advertised_subagents>` catalog without
    /// editing its file. Lands in [`AgentDefinition::advertise`]. A plain boolean with no clear
    /// form, so a JSON `false` is a real `Value(false)`; a non-boolean is refused by
    /// [`crate::discovery::parse_subagent_settings`] with pi's own message. Runtime-registered
    /// agents never see it: `merge.rs`'s `runtime_agent_overrides` narrows it away (pi
    /// `runtimeAgentOverrides`, `:1637-1647`) and the catalog builder excludes runtime agents
    /// regardless (`advertised-agent-prompt.ts:43`).
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub advertise: OverrideField<bool>,
    /// pi `output?: string | false` (`agents.ts:82`) — the default output PATH. Lands in
    /// [`AgentDefinition::output`]'s [`OutputSpec::path`]; a clear drops the whole spec. Carried as
    /// a `String` (not a `PathBuf`) because that is the on-disk JSON shape; `merge.rs` converts.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub output: OverrideField<String>,
    /// pi `defaultReads?: string[] | false` (`agents.ts:84`) — the pre-declared read-context
    /// default. Lands in [`AgentDefinition::default_reads`]; `merge.rs` converts to `PathBuf`s.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub default_reads: OverrideField<Vec<String>>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub model: OverrideField<String>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub fallback_models: OverrideField<Vec<String>>,
    /// SUBA-088 — pi `defaultProvider?: string | false` (`agents.ts:90` @v0.64.0), parsed at
    /// `agents.ts:1086-1089` (a non-empty string, trimmed, or the literal `false`; anything else
    /// aborts the read — that gate lives in [`crate::discovery::parse_subagent_settings`], since
    /// serde's derive would silently accept `""`). Applied at `agents.ts:1387-1390`: a string SETS
    /// [`AgentDefinition::model_provider`], a `false` DELETES it — including one stamped by
    /// `subagents.defaultProvider`, which runs first. Note the key asymmetry: the settings key is
    /// `defaultProvider`, the definition field it lands in is pi's `modelProvider`.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub default_provider: OverrideField<String>,
    /// pi's `subagents.overrides.<name>.thinking` (`agents.ts:64,596,1011` @v0.43.0) is a `string | false`:
    /// an OPEN reasoning-level string (`"off"`, `"high"`, or any future/provider-specific value),
    /// or the literal `false` (explicit-clear). Modeled as `OverrideField<String>` — NOT a closed
    /// [`cyrup_core::ThinkingLevel`] enum — so an arbitrary pi thinking value (notably `"off"`, which
    /// the on-only enum cannot name) deserializes as `Value(..)` rather than erroring the whole
    /// settings load, and `false` still reads as [`OverrideField::ExplicitClear`].
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub thinking: OverrideField<String>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub system_prompt_mode: OverrideField<SystemPromptMode>,
    /// pi `inheritProjectContext?: boolean` (`agents.ts:88`). A plain boolean toggle (no `| false`
    /// clear form): `Value(true)`/`Value(false)` are both real settings.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub inherit_project_context: OverrideField<bool>,
    /// pi `inheritSkills?: boolean` (`agents.ts:89`).
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub inherit_skills: OverrideField<bool>,
    /// pi `defaultContext?: AgentDefaultContext | false` (`agents.ts:90`) — `"fresh"`/`"fork"`
    /// deserialize to [`OverrideField::Value`], a JSON `false` to [`OverrideField::ExplicitClear`].
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub default_context: OverrideField<ContextMode>,
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub disabled: OverrideField<bool>,
    /// pi `systemPrompt?: string` (`agents.ts:93`). Applied to a BUILTIN agent's body only (pi's
    /// `applyBuiltinOverride` sets it; `applyCustomAgentOverride` deliberately omits it), replacing
    /// the builtin persona's own frontmatter prose.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub system_prompt: OverrideField<String>,
    /// pi `skills?: string[] | false` (`agents.ts:94`) — the proactive skill-pointer list, or a
    /// JSON `false` to clear it.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub skills: OverrideField<Vec<String>>,
    /// pi `tools?: string[] | false | "inherit"` (`agents.ts:98`) — the ONLY override field with a
    /// fourth state, hence [`ToolsOverrideField`] rather than [`OverrideField`]. See that type for
    /// why `false` and `"inherit"` must not be collapsed.
    #[serde(skip_serializing_if = "ToolsOverrideField::is_unset")]
    pub tools: ToolsOverrideField,
    /// SUBA-092 — pi `excludeTools?: string[] | false` (`agents.ts:104` @v0.64.0), parsed upstream
    /// by `parseOverrideStringArrayOrFalse` (`agents.ts:1097`): an array of strings (trimmed,
    /// empties dropped) or a JSON `false` to clear. Lands in [`AgentDefinition::exclude_tools`];
    /// a clear is pi's `delete next.excludeTools` (`agents.ts:1404`), i.e. `None`. The trim/drop
    /// normalization is applied where the list is consumed
    /// ([`crate::exec::build_attempt_spawn_plan`], mirroring `pi-args.ts:502`), so the raw
    /// settings value is carried here verbatim like `skills`/`extensions` are.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub exclude_tools: OverrideField<Vec<String>>,
    /// SUBA-111 — pi `allowedAgents?: string[] | false` (`agents.ts:1140-1141` @v0.71.0), parsed by
    /// the same `parseOverrideStringArrayOrFalse` `excludeTools` uses and then put through
    /// `normalizeCapabilityCeilingAllowedAgents`. Lands in [`AgentDefinition::allowed_agents`]; a
    /// JSON `false` CLEARS it (`OverrideField::ExplicitClear`), restoring unrestricted delegation.
    ///
    /// The value is an agent-sourced CAPABILITY CEILING, not a tool list: it bounds which agents
    /// the launched child may itself delegate to, one level down. See
    /// [`crate::exec::capability_ceiling::normalize_capability_ceiling_allowed_agents`].
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub allowed_agents: OverrideField<Vec<String>>,
    /// SUBA-092 — pi `allowNestedSubagents?: boolean` (`agents.ts:105` @v0.64.0; parsed at
    /// `agents.ts:1099-1102`, applied at `:1405`). A plain boolean toggle with NO `| false` clear
    /// form — as with `inheritSkills`, `OverrideField<bool>`'s `Value` arm accepts `false`, so a
    /// JSON `false` is a real `Value(false)` and [`OverrideField::ExplicitClear`] is unreachable.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub allow_nested_subagents: OverrideField<bool>,
    /// pi `extensions?: string[] | false` (`agents.ts:99`) — the extension allowlist. Lands in
    /// [`AgentDefinition::extensions`], where `None` means "all extensions visible" and
    /// `Some(vec![])` means "none"; a clear restores `None`, matching pi's `delete next.extensions`
    /// (`agents.ts:1282`).
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub extensions: OverrideField<Vec<String>>,
    /// pi `subagentOnlyExtensions?: string[] | false` (`agents.ts:100`) — child-only extension
    /// paths, or a JSON `false` to clear them.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub subagent_only_extensions: OverrideField<Vec<String>>,
    /// pi `toolBudget?: ToolBudgetConfig | false` (`agents.ts:102`) — the per-agent tool-call
    /// budget, or a JSON `false` to clear it.
    ///
    /// `skip_deserializing` on purpose. [`ResolvedToolBudget`]'s own contract is that every
    /// instance satisfies `hard >= 1`, `soft >= 1`, `soft <= hard` and a non-empty `block` — an
    /// invariant that holds only because the type is produced EXCLUSIVELY by
    /// [`crate::exec::tool_budget::validate_tool_budget_config`]. Letting serde derive this field
    /// would let a settings file mint a `ResolvedToolBudget` with `hard: 0` straight from user
    /// input, breaking that invariant for every downstream reader that trusts it. So, exactly as
    /// [`SubagentSettings::model_scope`] and [`SubagentSettings::max_thinking`] already do, the
    /// field is populated in one place only —
    /// [`crate::discovery::parse_subagent_settings`] — which runs the real validator and turns a
    /// rejection into a discovery-aborting [`crate::error::SubagentError::MalformedSettings`]
    /// (R-SA-009) rather than a silently dropped budget.
    #[serde(skip_deserializing, skip_serializing_if = "OverrideField::is_unset")]
    pub tool_budget: OverrideField<ResolvedToolBudget>,
    /// SUBA-096 — pi `outputMode?: OutputMode` (`agents.ts:89` @v0.68.0; parsed at `:1016-1021`,
    /// applied at `:1433` as a plain assign). Lands in [`AgentDefinition::output`]'s
    /// [`OutputSpec::mode`], leaving the PATH alone — the mirror image of the `output` arm's
    /// mode preservation, because upstream these are two independent fields.
    ///
    /// Deliberately NOT an [`OverrideField`] and NOT cyrup's three-variant [`OutputMode`]: pi has no
    /// clear form for this key (a `false` THROWS) and no `file-and-inline` spelling (it throws on
    /// that too). `OverrideField<OutputMode>` would read `false` as a silent clear and accept the
    /// third variant — both of which upstream refuses. [`OverrideOutputMode`] has exactly pi's two
    /// values, and `parse_subagent_settings` refuses anything else with pi's own message before
    /// serde runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_mode: Option<OverrideOutputMode>,
    /// SUBA-096 — pi `fast?: boolean` (`agents.ts:93` @v0.68.0; parsed at `:1029-1032`, applied at
    /// `:1443`). Lands in [`AgentDefinition::fast`]; a plain boolean with no clear form, so a JSON
    /// `false` is a real `Value(false)` exactly as `disabled`'s is.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub fast: OverrideField<bool>,
    /// SUBA-101 — pi `inheritGlobalContext?: boolean` (`agents.ts:97` @v0.68.0; parsed `:1055-1060`,
    /// applied `:1447`). Plain boolean, no clear form.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub inherit_global_context: OverrideField<bool>,
    /// SUBA-102 — pi `mutationTools?: string[] | false` (`agents.ts:109` @v0.68.0; parsed `:1152`,
    /// applied `:1459`). `false` clears.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub mutation_tools: OverrideField<Vec<String>>,
    /// SUBA-100 — pi `machine?: string | false` (`agents.ts:87` @v0.68.0; parsed `:1118-1121`,
    /// applied `:1431`). `false` clears.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub machine: OverrideField<String>,
    /// SUBA-096 — pi `acceptanceRole?: AcceptanceRole | false` (`agents.ts:100` @v0.68.0; parsed
    /// at `:1079-1084`, applied at `:1450`, where `false` is `delete next.acceptanceRole`). Lands in
    /// [`AgentDefinition::acceptance_role`], which `run_sync`'s acceptance inference already reads.
    /// A value other than `read-only`/`writer`/`false` is refused by `parse_subagent_settings` with
    /// pi's own message.
    #[serde(skip_serializing_if = "OverrideField::is_unset")]
    pub acceptance_role: OverrideField<crate::exec::acceptance::model::AcceptanceRole>,
}

/// SUBA-096 — pi's override `OutputMode` (`"inline" | "file-only"`): exactly the two values
/// `parseBuiltinOverride` admits (`agents.ts:1016-1021` @v0.68.0). See
/// [`AgentOverrideConfig::output_mode`] for why cyrup's three-variant [`OutputMode`] is not used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverrideOutputMode {
    Inline,
    FileOnly,
}

impl From<OverrideOutputMode> for OutputMode {
    fn from(mode: OverrideOutputMode) -> Self {
        match mode {
            OverrideOutputMode::Inline => OutputMode::Inline,
            OverrideOutputMode::FileOnly => OutputMode::FileOnly,
        }
    }
}

/// SUBA-096 — the `agentOverrides.<name>` keys pi declares at v0.68.0 (`agents.ts:86-111`) that
/// this port has no reader for, each with what it would drive. They are REPORTED — a non-fatal
/// settings diagnostic per stated key, surfaced by `subagent list` and doctor — rather than dropped
/// by serde. Each is an open feature gap, not a decision that it is out of scope.
///
/// A slice rather than a fixed-length array so a key leaving the list (SUBA-101/102 ported
/// `inheritGlobalContext` and `mutationTools`) is a one-line removal. SUBA-100 ported `machine`,
/// the last of the three, so the list is empty at v0.68.0: every declared key has a reader. It
/// stays, with its census, as the place the NEXT upstream key goes until it is ported.
pub const UNPORTED_OVERRIDE_KEYS: &[(&str, &str)] = &[];

/// SUBA-123c — the top-level `subagents.*` twin of [`UNPORTED_OVERRIDE_KEYS`]: keys pi declares in a
/// settings file's `subagents` block that this port has no reader for, each with the landing it is
/// waiting on. Reported as a non-fatal warning by
/// [`crate::discovery::subagent_settings_warnings`], never silently dropped.
///
/// `agentOverridesByProvider` (pi `agents.ts:1247`, selected by `selectProviderOverrides` at
/// `:2933-2934` @v0.71.0) is the one entry: this port models [`SubagentSettings::overrides`] but has
/// no per-provider override tier at all, so a pi-authored file using it silently lost every entry.
pub const UNPORTED_SUBAGENTS_KEYS: &[(&str, &str)] = &[(
    "agentOverridesByProvider",
    "per-provider agent overrides (pi selectProviderOverrides)",
)];

impl AgentOverrideConfig {
    /// True iff every field in this delta is `Unset` — an override entry that, once parsed,
    /// turned out to say nothing (distinct from the entry being entirely absent from settings).
    pub fn is_empty(&self) -> bool {
        !(self.description.is_present()
            || self.advertise.is_present()
            || self.output.is_present()
            || self.default_reads.is_present()
            || self.model.is_present()
            || self.fallback_models.is_present()
            || self.default_provider.is_present()
            || self.thinking.is_present()
            || self.system_prompt_mode.is_present()
            || self.inherit_project_context.is_present()
            || self.inherit_skills.is_present()
            || self.default_context.is_present()
            || self.disabled.is_present()
            || self.system_prompt.is_present()
            || self.skills.is_present()
            || self.tools.is_present()
            || self.exclude_tools.is_present()
            || self.allowed_agents.is_present()
            || self.allow_nested_subagents.is_present()
            || self.extensions.is_present()
            || self.subagent_only_extensions.is_present()
            || self.tool_budget.is_present()
            || self.output_mode.is_some()
            || self.fast.is_present()
            || self.inherit_global_context.is_present()
            || self.mutation_tools.is_present()
            || self.machine.is_present()
            || self.acceptance_role.is_present())
    }
}

/// The `subagents` block read from `cyrup-config`'s layered, untyped settings map (func-SA
/// §4.1). A malformed value at any field here MUST abort discovery with a surfaced error
/// (R-SA-009) — that validation is owned by the settings-parsing code in `mod.rs`/`merge.rs`,
/// not this type.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SubagentSettings {
    /// pi's `subagents.agentOverrides` (`agents.ts:127/705`) — per-agent-name override deltas. The
    /// Rust field keeps its role-name `overrides`, but the on-disk/JSON key is `agentOverrides` so a
    /// real pi-authored `settings.json` deserializes.
    #[serde(rename = "agentOverrides", skip_serializing_if = "BTreeMap::is_empty")]
    pub overrides: BTreeMap<String, AgentOverrideConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    /// SUBA-088 — pi's `subagents.defaultProvider` (`agents.ts:192` @v0.64.0): the provider a
    /// subagent's BARE model id (one with no `provider/` prefix) is resolved against, stamped as
    /// [`AgentDefinition::model_provider`] onto every agent that has not pinned its own
    /// (`applySubagentDefaultModel`, `agents.ts:1266-1279` — including agents that DO pin a
    /// `model`). Project scope wins outright over user scope (`resolveSubagentDefaultProvider`,
    /// `agents.ts:1242-1249`). Validated as a NON-EMPTY string and stored trimmed
    /// (`agents.ts:1147-1153`); a malformed value MUST abort discovery (R-SA-009).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    /// pi's `subagents.defaultThinking` (`agents.ts:164`) — a crate-wide reasoning-level default
    /// filled into every agent whose own `thinking` is unset (`applySubagentDefaultThinking`,
    /// `agents.ts:955-964`). Validated as a NON-EMPTY string and stored trimmed
    /// (`agents.ts:955-964`); a malformed value MUST abort discovery (R-SA-009).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_thinking: Option<String>,
    /// pi's `subagents.defaultExtensions` (`agents.ts:165`) — a crate-wide extension allowlist
    /// filled into every agent whose own `extensions` is unset
    /// (`applySubagentDefaultExtensions`, `agents.ts:975-984`), which also stamps
    /// [`AgentDefinition::extensions_from_default`]. Validated as an array of NON-EMPTY strings and
    /// stored trimmed (`agents.ts:890-897`); a malformed value MUST abort discovery (R-SA-009).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_extensions: Option<Vec<String>>,
    /// SUBA-123b — pi's `subagents.defaultSubagentOnlyExtensions` (`agents.ts:1218-1225`
    /// @v0.71.0): a crate-wide CHILD-ONLY extension list filled into every agent whose own
    /// `subagentOnlyExtensions` is unset (`applySubagentDefaultSubagentOnlyExtensions`,
    /// `agents.ts:1401-1410`), which also stamps
    /// [`AgentDefinition::subagent_only_extensions_from_default`]. Project scope wins outright
    /// (`resolveSubagentDefaultSubagentOnlyExtensions`, `agents.ts:1392-1399`, gated on the project
    /// scope existing). Validated as an array of NON-EMPTY strings and stored trimmed; a malformed
    /// value MUST abort discovery (R-SA-009).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_subagent_only_extensions: Option<Vec<String>>,
    /// SUBA-123a — pi's `subagents.agentScanDirs` (`agents.ts:1226-1233` @v0.71.0): EXTRA
    /// agent-definition directories to walk, PREPENDED to this scope's ordinary agent directories
    /// (`agents.ts:2651`/`:2950`). Each entry is home-expanded and may carry exactly ONE `*`, which
    /// must be a whole path segment; the expansion lives in
    /// [`crate::discovery::agent_dirs::settings_agent_scan_dirs`]. Validated as an array of
    /// NON-EMPTY strings and stored trimmed; a malformed value MUST abort discovery (R-SA-009).
    ///
    /// Read PER SCOPE, never flattened: upstream feeds `userSettings.agentScanDirs` into the user
    /// dir list and `projectSettings.agentScanDirs` into the project one (`agents.ts:2948-2949`),
    /// so a project entry never displaces a user entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_scan_dirs: Option<Vec<String>>,
    /// SUBA-123a — pi's `subagents.agentExcludeDirs` (`agents.ts:1234-1241` @v0.71.0): subtrees
    /// removed from EVERY agent-definition walk — user dirs, project candidate dirs, package agent
    /// dirs, and each individual file inside a walked directory (`agents.ts:1897`/`:1929`).
    ///
    /// Each entry resolves against the DIRECTORY OF THE SETTINGS FILE that declared it
    /// (`agents.ts:2418`), which is why the resolved roots are built in
    /// `SubagentExecutor::discovery_config_on_disk` — where both settings paths are still in hand —
    /// rather than from a flattened [`SubagentSettings`]. The two scopes' lists UNION (upstream's
    /// `flatMap` over both paths) instead of project-wins-outright. Validated as an array of
    /// NON-EMPTY strings; a malformed value MUST abort discovery (R-SA-009).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_exclude_dirs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_builtins: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disable_thinking: Option<bool>,
    /// pi's `subagents.modelScope` (`agents.ts:144/193/731`) — the optional allow-list policy
    /// constraining which models a subagent may run on (SUBA-003).
    ///
    /// **`skip_deserializing` is load-bearing**: pi validates this block with a bespoke parser
    /// (`parseModelScopeConfig`) whose diagnostics are part of R-SA-009's MUST-abort contract, so
    /// the field is populated by [`crate::discovery::parse_subagent_settings`] from the raw
    /// [`serde_json::Value`] rather than by serde's derived impl, which would report a generic
    /// type error instead. Any hand-built [`SubagentSettings`] therefore starts with no scope,
    /// which is the correct default (enforcement off).
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub model_scope: Option<crate::exec::model_scope::ModelScopeConfig>,
    /// SUBA-078 — pi's `subagents.maxThinking` (`agents.ts:169`) — the reasoning-level UPPER BOUND
    /// for every subagent under this cwd (`crate::exec::thinking_ceiling`).
    ///
    /// `skip_deserializing` for the same reason [`Self::model_scope`] has it: pi validates this key
    /// with its own parser whose diagnostic is part of R-SA-009's MUST-abort contract
    /// (`agents.ts:1090-1096`), so it is populated by [`crate::discovery::parse_subagent_settings`]
    /// from the raw [`serde_json::Value`] rather than by serde's derive, which would report a
    /// generic type error instead of upstream's message.
    ///
    /// Settings-only by design: this is deliberately NOT a field on [`AgentDefinition`], so an
    /// agent file can never author its own ceiling (see `exec::thinking_ceiling`'s module doc).
    #[serde(default, skip_deserializing, skip_serializing_if = "Option::is_none")]
    pub max_thinking: Option<String>,
    /// SUBA-096 — non-fatal diagnostics about keys in this block that no reader consumes: an
    /// `agentOverrides.<name>` key pi declares and this port has not ported
    /// ([`UNPORTED_OVERRIDE_KEYS`]), or one that is not an override key at all. Filled by
    /// [`crate::discovery::parse_subagent_settings`] and surfaced by discovery as
    /// [`AgentDiscoveryDiagnostic`]s against the settings file, which `subagent list` and doctor
    /// render.
    ///
    /// Non-fatal on purpose: R-SA-009's abort would make a valid pi-authored settings file break
    /// discovery wholesale, which is worse than the drop it reports. `skip` because it is derived
    /// from the raw object, never read from or written to a settings file.
    #[serde(skip)]
    pub warnings: Vec<String>,
}

/// The user- and project-scope [`SubagentSettings`] pair, each with its own on-disk
/// `settings.json` path, carried **UNFLATTENED** so `merge.rs` can resolve project-beats-user
/// precedence at APPLICATION time and record the real winning scope + settings-file path in
/// [`AgentOverrideInfo`] — exactly as pi's `discoverAgents` holds `userSettings`/`projectSettings`
/// plus `userSettingsPath`/`projectSettingsPath` and hands all four to
/// `applyBuiltinOverrides`/`applyCustomAgentOverrides` (`agents.ts:1472-1525` and `:1538-1559`
/// @v0.68.0). Note that the two consume the pair differently: the builtin ladder picks ONE scope
/// and returns (`:1492-1524`), while the custom pass applies user and then project (`:1546-1558`),
/// so "the winning scope" recorded in [`AgentOverrideInfo::scope`] means *the last scope that
/// applied something* — [`AgentOverrideInfo::field_scopes`] is the per-key record.
///
/// Pre-flattening the two scopes into a single [`SubagentSettings`] (the pre-Tier-7 shape)
/// irrecoverably loses *which* scope an applied override came from — which is why the provenance
/// was previously always recorded as `Project` with the agent's own `.md` path. This two-scope
/// carrier is what lets `merge.rs` distinguish a `user`-scope override applied to a `project`-scope
/// agent (R-SA-012), and stamp `settings_path` with the real `settings.json` rather than the agent
/// file.
///
/// `project_settings_path` is `None` only when there is no project scope at all (no project root);
/// an existing-but-empty project `settings.json` is `Some(path)` with an empty
/// [`LayeredOverrideSettings::project`], mirroring pi's non-null `projectSettingsPath` + empty
/// `projectSettings` — the two are distinguished by the `is_some()` gate on every project-scope
/// application branch (a project override / bulk-disable / `disableThinking` only fires when the
/// project scope actually exists).
#[derive(Clone, Debug, Default)]
pub struct LayeredOverrideSettings {
    /// The user-scope `subagents.*` block (from `~/.cyrup/agents/settings.json`).
    pub user: SubagentSettings,
    /// The project-scope `subagents.*` block (from `<cwd>/.cyrup/agents/settings.json`); all-default
    /// when the project scope is absent or the file does not exist.
    pub project: SubagentSettings,
    /// The user `settings.json` path, recorded verbatim into [`AgentOverrideInfo::settings_path`]
    /// when a user-scope override (or user-scope `disableThinking`) applies.
    pub user_settings_path: PathBuf,
    /// The project `settings.json` path (`None` iff there is no project scope). Gates every
    /// project-scope application branch and is recorded into [`AgentOverrideInfo::settings_path`]
    /// when a project-scope override applies.
    pub project_settings_path: Option<PathBuf>,
}

impl LayeredOverrideSettings {
    /// The effective `subagents.modelScope` policy for this cwd — pi's
    /// `projectSettings.modelScope ?? userSettings.modelScope` (`agents.ts:1738`): the project
    /// scope wins outright when present (it is not merged field-by-field with the user scope),
    /// else the user scope applies, else there is no policy and enforcement is off.
    #[must_use]
    pub fn model_scope(&self) -> Option<crate::exec::model_scope::ModelScopeConfig> {
        self.project
            .model_scope
            .clone()
            .or_else(|| self.user.model_scope.clone())
    }

    /// SUBA-078 — the effective `subagents.maxThinking` ceiling for this cwd, pi
    /// `resolveSubagentMaxThinking` (`agents.ts:1190-1197`): project wins outright when present,
    /// else user, else no ceiling and the bound is off. Same project-beats-user rule as
    /// [`Self::model_scope`].
    #[must_use]
    pub fn max_thinking(&self) -> Option<String> {
        self.project
            .max_thinking
            .clone()
            .or_else(|| self.user.max_thinking.clone())
    }
}

/// Provenance for how an [`AgentDefinition`]'s final resolved `model` field was determined
/// (func-SA §4.1 `AgentDefinition::model_source`) — distinguishes "the agent's own frontmatter
/// declared this model" from "a settings-layer override supplied it" from "the crate's shared
/// global default filled it in," so diagnostic/management surfaces (and `/subagents-doctor`,
/// R-SA-131) can report *why* a given agent resolves to a given model without re-deriving the
/// config-layering walk (R-SA-133) a second time.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AgentModelSourceInfo {
    /// `model` came from the agent's own on-disk frontmatter.
    Frontmatter,
    /// `model` was supplied by a `subagents.overrides.<name>.model` settings-layer override.
    SettingsOverride,
    /// `model` was filled in from `subagents.defaultModel` (no frontmatter value, no per-agent
    /// override).
    SettingsDefault,
    /// No model was ever resolved from frontmatter or settings; the agent has none and a
    /// call-site/global fallback (owned by `exec/`, R-SA-041) will apply at run time.
    Unresolved,
}

// ---------------------------------------------------------------------------------------------
// Per-agent persistent memory (`memory:` frontmatter) — pi `agents/agent-memory.ts`
// ---------------------------------------------------------------------------------------------

/// Which root a `memory:` scope resolves under — a direct port of pi's
/// `AgentMemoryConfig["scope"]` (`agent-memory.ts:54`), which admits exactly `"project"` and
/// `"user"` and treats every other value as "no memory config at all".
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemoryScope {
    /// `<projectConfigDir>/agent-memory/<path>` — resolved against the nearest project root
    /// (`agent-memory.ts:201-204`). An agent with a project scope and NO discoverable project root
    /// gets no memory block at all.
    Project,
    /// `<agentDir>/agent-memory/<path>` (`agent-memory.ts:199`).
    User,
}

/// One agent's `memory:` frontmatter block, parsed (pi `AgentMemoryConfig`). BOTH fields are
/// required — `parseMemoryFrontmatter` returns `undefined` unless `scope` is one of the two legal
/// values AND a non-empty `path` is present (`agent-memory.ts:53-58`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentMemoryConfig {
    pub scope: MemoryScope,
    /// A RELATIVE path under the scope root. Containment is enforced at resolve time
    /// (`crate::discovery::agent_memory::resolve_memory_dir`), not here — the parser stores the
    /// raw declared value so serialization round-trips exactly what the author wrote.
    pub path: String,
}

// ---------------------------------------------------------------------------------------------
// Per-agent tool budgets (`toolBudget:` frontmatter) — pi `runs/shared/tool-budget.ts`
// ---------------------------------------------------------------------------------------------

/// Which tools a hard-exhausted budget blocks — pi `ToolBudgetConfig["block"]`
/// (`shared/types.ts`), normalized by `normalizeToolBudgetBlock` (`tool-budget.ts:7-11`).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum ToolBudgetBlock {
    /// The literal `"*"` — block EVERY tool once the hard limit is crossed.
    All(AllToolsMarker),
    /// An explicit tool-name list. An omitted `block` normalizes to pi's
    /// `DEFAULT_TOOL_BUDGET_BLOCK` (`["read", "grep", "find", "ls"]`, `tool-budget.ts:3`).
    Names(Vec<String>),
}

/// The `"*"` literal, as a type so [`ToolBudgetBlock`] can serialize back to the exact JSON shape
/// pi's schema advertises (`{"anyOf": [{"type":"array",…}, {"type":"string","enum":["*"]}]}`,
/// `schemas.ts:109-114`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllToolsMarker;

impl serde::Serialize for AllToolsMarker {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("*")
    }
}

impl<'de> serde::Deserialize<'de> for AllToolsMarker {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        if raw == "*" {
            Ok(AllToolsMarker)
        } else {
            Err(serde::de::Error::custom("expected \"*\""))
        }
    }
}

/// A VALIDATED, normalized tool budget — pi `ResolvedToolBudget`. Produced only by
/// [`crate::exec::tool_budget::validate_tool_budget_config`], never constructed straight from
/// user input, so every instance satisfies `hard >= 1`, `soft >= 1`, `soft <= hard` and a
/// non-empty `block`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ResolvedToolBudget {
    /// Tool calls allowed before [`ToolBudgetBlock`] tools start being refused. Integer >= 1.
    pub hard: u32,
    /// Optional advisory threshold: at this count the child is nudged once to wrap up. Integer
    /// >= 1 and <= `hard`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub soft: Option<u32>,
    pub block: ToolBudgetBlock,
}

// ---------------------------------------------------------------------------------------------
// AgentDefinition (R-SA-005..022)
// ---------------------------------------------------------------------------------------------

/// The parsed, resolved form of one agent `.md` file (func-SA §4.1). Deliberately does **not**
/// implement `cyrup_resources::discovery::Named` — see module doc.
#[derive(Clone, Debug, PartialEq)]
pub struct AgentDefinition {
    /// Fully-qualified runtime name: `{package}.{local_name}` when `package_name` is set, else
    /// the bare `local_name` (R-SA-008). Selection at execution time matches against this field
    /// via exact string equality only.
    pub name: String,
    /// The agent's local (pre-packaging) name — the value R-SA-018's name-sensitive defaults
    /// (`systemPromptMode`/`inheritProjectContext`) are computed from, and the value that
    /// participates in `name` construction above.
    pub local_name: String,
    pub package_name: Option<String>,
    pub description: String,
    /// Alternate names this agent also answers to (pi `AgentConfig.aliases`, `agents.ts:121`), from
    /// the `aliases:`/`alias:` frontmatter key. Already normalized by
    /// [`crate::discovery::frontmatter::normalize_agent_aliases`] (pi `normalizeAgentAliases`,
    /// `agents.ts:495-499`): trimmed, de-duplicated in first-seen order, empties dropped, and the
    /// agent's own runtime `name` removed — so an alias never shadows the canonical name.
    ///
    /// EMPTY means "no aliases", which is exactly pi's `undefined` (its `normalizeAgentAliases`
    /// returns `undefined` rather than `[]` for an empty result, and `serializeAgent`'s `joinComma`
    /// maps `[]` back to `undefined`), so no separate `Option` layer is needed.
    ///
    /// Resolution is alias-aware but NAME-FIRST: [`crate::discovery::resolve_agent_name`] matches
    /// `name`/`local_name` before it ever looks at this list, and a non-unique alias is a hard
    /// ambiguity error rather than an arbitrary pick (pi `resolveAgentName`, `agents.ts:511-529`).
    pub aliases: Vec<String>,
    /// `None` = no allowlist restriction (all builtin tools available); `Some(vec![])` = no
    /// tools; `Some(populated)` = exactly this allowlist. Distinct from `extensions` below, which
    /// has an independently-meaningful `None`/empty/populated tri-state (func-SA §4.1).
    pub tools: Option<Vec<ToolRef>>,
    /// SUBA-092 — pi `AgentConfig.excludeTools?: string[]` (`agents.ts:140` @v0.64.0), from the
    /// `excludeTools:` frontmatter key (`agents.ts:1988`, `parseFrontmatterList`) or a settings
    /// override ([`AgentOverrideConfig::exclude_tools`]). A SUBTRACTIVE per-agent tool constraint,
    /// applied at spawn time AFTER [`Self::tools`] and any capability ceiling have produced the
    /// declared builtin set (`runs/shared/pi-args.ts:502-504` `effectiveDeclaredBuiltinTools`) —
    /// so it narrows an explicit `tools:` allowlist AND, for an agent that declared no `tools:` at
    /// all, the ambient set (emitted to the child as `--exclude-tools`, `pi-args.ts:776-777`).
    ///
    /// `None` = the key was absent (pi's `undefined`); `Some(list)` = whatever the list parser
    /// produced, entries untrimmed and undeduplicated here — `pi-args.ts:502` trims, drops empties
    /// and de-duplicates at the consumer, and so does [`crate::exec::build_attempt_spawn_plan`].
    pub exclude_tools: Option<Vec<String>>,
    /// SUBA-111 — pi `allowedAgents?: string[]` (`agents.ts:2118-2119` @v0.71.0): the set of agent
    /// names this agent's own CHILDREN may delegate to, already through
    /// [`crate::exec::capability_ceiling::normalize_capability_ceiling_allowed_agents`] (trimmed,
    /// validated against `^[A-Za-z0-9_.:-]+$`, de-duplicated, SORTED).
    ///
    /// `None` = the key was absent (pi's `undefined`), i.e. no bound. `Some(list)` becomes an
    /// agent-sourced [`crate::exec::capability_ceiling::ResolvedCapabilityCeiling`] with
    /// `sources: ["agent:<name>"]`, intersected into what the child's process environment carries
    /// (`child-launch.ts:185-187,211` @v0.71.0). It binds the child's DESCENDANTS, one level
    /// deeper than the ceiling this agent was itself admitted by — so an agent naming only
    /// `reviewer` here does not thereby refuse to launch itself.
    pub allowed_agents: Option<Vec<String>>,
    /// SUBA-092 — pi `AgentConfig.allowNestedSubagents?: boolean` (`agents.ts:141` @v0.64.0), from
    /// the `allowNestedSubagents:` frontmatter key (strictly `true`/`false`, `agents.ts:2061-2066`)
    /// or a settings override. An INDEPENDENT grant of nested delegation for an agent that declares
    /// no explicit `tools:` allowlist naming `subagent`: `pi-args.ts:505-509`'s `fanoutAuthorized`
    /// is `effectiveDeclaredBuiltinTools.includes("subagent") || (allowNestedSubagents === true &&
    /// !excludedToolSet.has("subagent") && (!allowedToolSet || allowedToolSet.has("subagent")))`.
    /// `None`/`Some(false)` both mean "no independent grant" (only `=== true` counts upstream).
    pub allow_nested_subagents: Option<bool>,
    /// `None` = all extensions visible; `Some(vec![])` = none; `Some(populated)` = allowlist
    /// (func-SA §4.1).
    pub extensions: Option<Vec<String>>,
    /// True iff [`Self::extensions`] was filled in from `subagents.defaultExtensions` rather than
    /// declared by the agent itself (pi `AgentConfig.extensionsFromDefault`, `agents.ts:142`, set by
    /// `applySubagentDefaultExtensions`, `agents.ts:979`).
    ///
    /// Load-bearing in exactly two places, both of which must NOT treat a settings-supplied default
    /// as the agent's own data: `editable_base` (pi `editableAgentConfig`,
    /// `agent-management.ts:243`) — so a management update never BAKES the settings default into the
    /// agent's `.md` file — and `clone_override_base` (pi `cloneOverrideBase`, `agents.ts:582`) — so
    /// an override's restore-baseline does not capture it either.
    pub extensions_from_default: bool,
    /// Child-only extension paths — visible to a spawned subagent even when not visible to the
    /// orchestrator itself.
    ///
    /// SUBA-123b: an [`Option`], mirroring [`Self::extensions`], because
    /// `subagents.defaultSubagentOnlyExtensions` fills only an agent whose value is UNSET — pi's
    /// guard is `agent.subagentOnlyExtensions !== undefined`
    /// (`applySubagentDefaultSubagentOnlyExtensions`, `agents.ts:1403` @v0.71.0). A `Vec<String>`
    /// could not express the difference between an agent file that declared
    /// `subagentOnlyExtensions:` as an EMPTY list (an explicit "none", which the default must not
    /// overwrite) and one that never mentioned the key.
    pub subagent_only_extensions: Option<Vec<String>>,
    /// True iff [`Self::subagent_only_extensions`] was filled in from
    /// `subagents.defaultSubagentOnlyExtensions` rather than declared by the agent itself — the twin
    /// of [`Self::extensions_from_default`], and load-bearing in the same one place
    /// (`management::handlers::editable_base`), so a management update never BAKES a settings
    /// default into the agent's `.md` file.
    ///
    /// CYRUP-DELTA (mechanism, full parity): upstream needs no such flag because
    /// `editableAgentConfig` RE-READS the agent's file. It calls
    /// `readAgentFrontmatterFields(agent.filePath)` (`agent-management.ts:245`, defined at `:330-337`
    /// as `parseFrontmatter(fs.readFileSync(filePath))` keyed into a `Set`) for the general
    /// declared-key test, and for the two extension lists specifically it calls
    /// `withDeclaredExtensionPaths(…, agent.filePath)` (`:327`, defined at `:238-247`), which drops
    /// the RESOLVED `extensions`/`subagentOnlyExtensions` off the config and puts back only what
    /// the file's frontmatter literally contains. Neither path consults the
    /// `agentFrontmatterFields` WeakMap that `applySubagentDefaultSubagentOnlyExtensions` maintains
    /// at `agents.ts:1406-1407`; that table serves the merge passes, not the editor. cyrup does not
    /// re-read the file at the editor, so the provenance rides on the definition instead, exactly as
    /// `extensions_from_default` already does — same answer, one fewer file read.
    pub subagent_only_extensions_from_default: bool,
    pub model: Option<ModelId>,
    /// SUBA-088 — pi `AgentConfig.modelProvider?: string` (`agents.ts:144` @v0.64.0): the provider
    /// this agent's BARE model ids (`model`/`fallbackModels` entries with no `provider/` prefix,
    /// and a bare per-call override) resolve against. NOT a frontmatter key — pi's agent-file
    /// parser never reads it; it arrives only from `subagents.defaultProvider`
    /// (`applySubagentDefaultModel`, `agents.ts:1266-1279`, which stamps it even onto an agent that
    /// pins its own `model`) or a per-agent `agentOverrides.<name>.defaultProvider` (`:1387-1390`,
    /// where `false` clears it). Consumed as `agent.modelProvider ?? options.preferredModelProvider`
    /// at the ladder (`runs/foreground/execution.ts:1885`) — see
    /// [`crate::exec::fallback::build_model_candidates`] — and by the `models` report
    /// (`agent-management.ts:1012`). `None` defers to the parent session's provider.
    pub model_provider: Option<ProviderId>,
    pub fallback_models: Vec<ModelId>,
    /// The agent's own frontmatter `thinking` value, held as pi's OPEN reasoning-level string
    /// (`AgentConfig.thinking?: string`, `agents.ts:64,86,126` @v0.43.0) rather than a closed
    /// [`cyrup_core::ThinkingLevel`] enum. `None` means the frontmatter said nothing (unset);
    /// `Some("off")` is an EXPLICIT off (distinct from unset — the on-only enum could name neither);
    /// `Some("high")`/etc. are on-levels; any other string (a future or provider-specific level) is
    /// preserved verbatim rather than dropped. The wired child-spawn path suffixes the model id with
    /// `:<value>` via [`crate::exec::apply_thinking_suffix`], which recognizes `off` and every
    /// on-level, so an explicit `off` now reaches the child instead of being silently swallowed.
    pub thinking: Option<String>,
    /// Defaults to `Append` when `local_name == "delegate"`, else `Replace` (R-SA-018) — the
    /// default is computed by `frontmatter.rs` at parse time; this field always holds the final
    /// resolved value, never a sentinel for "not yet defaulted."
    pub system_prompt_mode: SystemPromptMode,
    /// Defaults to `true` when `local_name == "delegate"`, else `false` (R-SA-018).
    pub inherit_project_context: bool,
    pub inherit_skills: bool,
    /// SUBA-101 — pi `inheritGlobalContext: boolean` (`agents.ts:66,151` @v0.68.0): whether the
    /// child inherits the parent's GLOBAL context files (`~/.pi/agent/AGENTS.md`, cyrup's user-level
    /// equivalent), independently of [`Self::inherit_project_context`]. Frontmatter is strictly
    /// `inheritGlobalContext: true` (`agents.ts:2070`); default `false`.
    pub inherit_global_context: bool,
    /// SUBA-102 — pi `mutationTools?: string[]` (`agents.ts:80,168` @v0.68.0): extra tool names
    /// this agent's child counts as mutating (`run-child-session.ts:471`,
    /// `isMutatingTool(…, input.mutationTools)`). `None` = the built-in set only.
    pub mutation_tools: Option<Vec<String>>,
    /// SUBA-100 — pi `machine?: string` (`agents.ts:56,180` @v0.68.0): the Herdr saved machine
    /// (id or label) this agent's child is placed on. `None` = run locally.
    pub machine: Option<String>,
    /// SUBA-178 — pi `launcher?: string` (`agents/agents.ts:186-187`, parsed `:2283-2289`
    /// @ad11b7ab): the `runnerLaunchers` user-config entry whose argv wraps this agent's
    /// background runner. Already validated against the name rule and refused alongside
    /// `machine` / an external runner at parse time. `None` = unwrapped.
    pub launcher: Option<String>,
    /// SUBA-133 — pi `advertise?: boolean` (`agents.ts:140`, parsed `:2107-2111` @v0.71.0): the
    /// author opted this file-defined agent into the `<advertised_subagents>` catalog the parent's
    /// system prompt carries ([`crate::discovery::advertised::build_advertised_agent_prompt`]).
    /// `None` when the key is absent, which advertises nothing — the catalog is opt-in.
    pub advertise: Option<bool>,
    /// Skill-pointer names (not full content) proactively injected into this agent's assembled
    /// system prompt at spawn time (R-SA-017) — orthogonal to any on-demand skill-content loading
    /// the child performs for itself once running.
    pub skills: Vec<String>,
    /// Pre-declared read-context default for calls that omit an explicit `reads` list.
    pub default_reads: Option<Vec<PathBuf>>,
    /// Pre-declared progress-visibility default for calls that omit an explicit setting.
    pub default_progress: Option<bool>,
    /// Agent-level default output path/mode (func-SA §4.1).
    pub output: Option<OutputSpec>,
    /// Parsed but **unenforced in v1** (func-SA §4.1): round-tripped for forward compatibility.
    /// MUST NOT be silently dropped from `extra_fields`/serialization even though no code path
    /// currently consults it. Enforcement (if ever added) is out of scope for this crate's
    /// current build-out phases and is not tracked by any file this crate currently owns.
    pub interactive: Option<bool>,
    pub max_subagent_depth: Option<u32>,
    /// `None` = fall through to this crate's own default (`ContextMode::Fresh`, computed by
    /// `merge.rs`/`exec/`, not defaulted eagerly here so `present_fields` can still distinguish
    /// "agent declared `defaultContext`" from "agent said nothing").
    pub default_context: Option<ContextMode>,
    /// pi `AgentConfig.defaultAsync` (`agents.ts:131`), from `async:` frontmatter. An agent-level
    /// LAUNCH DEFAULT: it applies ONLY when a single-agent call site omits `async` entirely
    /// (`applySingleAgentLaunchDefaults`, `subagent-executor.ts:1929-1946`). It never overrides an
    /// explicit call-site value, and never applies to a chain/parallel launch.
    pub default_async: Option<bool>,
    /// pi `AgentConfig.defaultTimeoutMs` (`agents.ts:132`), from `timeoutMs:` frontmatter. Same
    /// launch-default precedence as [`Self::default_async`], with the extra rule that an explicit
    /// call-site `maxRuntimeMs` (the alias of `timeoutMs`) ALSO suppresses it
    /// (`subagent-executor.ts:1937`).
    pub default_timeout_ms: Option<u64>,
    /// CFG-067 — pi `AgentConfig.defaultToolTimeoutMs` (`agents.ts:158` @v0.71.0), from
    /// `toolTimeoutMs:` frontmatter (parsed at `agents.ts:2163-2169`). The SECOND rung of
    /// `resolveToolTimeoutMs` (`tool-timeout.ts:60-86`), under an explicit call-site
    /// `toolTimeoutMs` and over `config.toolTimeoutMs` and
    /// [`crate::exec::tool_timeout::TOOL_TIMEOUT_ENV`].
    ///
    /// It is a per-TOOL-CALL deadline, not a run budget — unrelated to
    /// [`Self::default_timeout_ms`], which is the whole run's. Before CFG-067 the key was validated
    /// and then discarded, so an agent declaring `toolTimeoutMs: 5000` ran with no per-tool
    /// deadline at all.
    pub default_tool_timeout_ms: Option<u64>,
    /// The agent's `memory:` scope (pi `AgentConfig.memory`, `agents.ts` + `agent-memory.ts`).
    /// `None` means the agent declared none, or declared one that failed validation (pi's
    /// `parseMemoryFrontmatter` returns `undefined` for both). When set, spawn time resolves it to
    /// a directory and folds a persistent-memory block into the child's system prompt — see
    /// [`crate::discovery::agent_memory::build_agent_memory_injection`].
    pub memory: Option<AgentMemoryConfig>,
    /// The agent's `toolBudget:` (pi `AgentConfig.toolBudget`, `agents.ts` + `tool-budget.ts`),
    /// already validated and normalized. `None` means the agent declared none. When set, spawn
    /// time encodes it into the child's `CYRUP_SUBAGENT_TOOL_BUDGET` env var and the child-side
    /// runtime enforces it (soft nudge + hard block).
    pub tool_budget: Option<ResolvedToolBudget>,
    /// SUBA-008 — the agent's `turnBudget:` (pi `AgentConfig.defaultTurnBudget`, `agents.ts:1555`),
    /// already resolved (so `graceTurns` is defaulted). `None` means the agent declared none.
    ///
    /// A LAUNCH DEFAULT, not an enforced property of the agent: it is folded into the call's
    /// effective params only when the caller omitted `turnBudget`
    /// (`subagent-executor.ts:1940-1942`), and the extension-config `subagents.turnBudget` sits
    /// below it in the same chain.
    pub default_turn_budget: Option<crate::exec::turn_budget::ResolvedTurnBudget>,
    /// SUBA-082 — pi `AgentConfig.defaultAcceptance?: AcceptanceInput` (`agents.ts:144`
    /// @v0.57.0, `:156` @v0.64.0), from the `acceptance:` frontmatter key: the RAW acceptance
    /// input (`"checked"`, `false`, or a `{ level, criteria, evidence, verify, review, stopRules,
    /// reason }` object), YAML-parsed and already validated by
    /// [`crate::exec::acceptance::model::validate_acceptance_input`] at parse time
    /// (`parseAgentAcceptanceFrontmatter`, `agents.ts:1873-1884` @v0.57.0). Held as the raw
    /// [`serde_json::Value`] — the same shape as a chain step's `acceptance` — so the single
    /// lowering [`crate::exec::acceptance::lower_acceptance_input`] applies at the launch seam.
    ///
    /// A LAUNCH DEFAULT for SINGLE-agent launches only, fill-unset-only
    /// (`applySingleAgentLaunchDefaults`, `subagent-executor.ts:2690-2692` @v0.64.0:
    /// `params.acceptance === undefined && agent.defaultAcceptance !== undefined`): an explicit
    /// call-site `acceptance` wins, and a chain/parallel step never inherits it
    /// (`docs/agents.md:326` @v0.64.0).
    pub default_acceptance: Option<serde_json::Value>,
    /// SUBA-082 — pi `AgentConfig.acceptanceRole?: AcceptanceRole` (`agents.ts:145` @v0.57.0,
    /// `:157` @v0.64.0), from the `acceptanceRole:` frontmatter key (strictly `read-only` or
    /// `writer`, `agents.ts:2011-2014` @v0.57.0). The PRIMARY input to acceptance-level inference
    /// — see [`crate::exec::acceptance::model::AcceptanceRole`]. `None` (upstream's `undefined`)
    /// is the branch on which `inferLevel` falls back to agent-NAME guessing.
    pub acceptance_role: Option<crate::exec::acceptance::model::AcceptanceRole>,
    /// SUBA-096 — pi `AgentConfig.fast?: boolean` (`agents.ts` @v0.68.0), from `fast:` frontmatter
    /// (strictly `true`/`false`, `agents.ts:2057-2062` @v0.64.0) or an `agentOverrides.<name>.fast`
    /// entry. The agent rung of pi's `s.fast ?? params.fast ?? a.fast` (step > call > agent): when
    /// the effective value is `true` the child runs its provider requests on the priority service
    /// tier, and only on one of the two allowlisted OpenAI-Codex models
    /// (`crate::exec::spawn_plan`'s fast-mode gate). `None` = the agent says nothing.
    pub fast: Option<bool>,
    /// SUBA-073 — this agent's own `permission:`/`permissions:` frontmatter, already validated
    /// (`discovery/frontmatter.rs`). Merged with the global `config.permissions` rung at run time
    /// via [`crate::exec::permissions::resolve_permission_rules`] — this field alone is NOT the
    /// effective policy, only this agent's contribution to it.
    pub permission_rules: Option<crate::watchdog::permission_arbiter::PermissionRules>,
    /// SUBA-074 — the agent's declared execution runner (`agents.ts:131` @v0.64.0), already
    /// validated (`discovery/frontmatter.rs`). `None` and `Some(AgentRunnerConfig::Pi)` both mean
    /// "the native child this crate spawns"; every other value is EITHER executed as a foreign
    /// process or REFUSED, never downgraded — the three-way decision is
    /// [`crate::runner::dispatch::resolve_runner_dispatch`].
    pub runner: Option<crate::runner::AgentRunnerConfig>,
    pub disabled: Option<bool>,
    /// The agent's own frontmatter-body prose, prior to any orchestrator-injected scaffolding
    /// (acceptance contract, skill pointers, project context) — combined per `system_prompt_mode`
    /// by `exec/` at spawn time, never mutated here.
    pub system_prompt_body: String,
    pub source: AgentSource,
    pub file_path: PathBuf,
    /// Which frontmatter keys were literally present on disk. Read by the management serializer's
    /// preserve rule. It no longer gates settings overrides: upstream dropped the custom-agent
    /// frontmatter gate at `31562d76` (v0.64.0), and `merge.rs` follows (see
    /// `apply_custom_override`).
    pub present_fields: HashSet<String>,
    /// Unknown-key round-trip preservation: any frontmatter key not recognized by this crate's
    /// parser is preserved verbatim here (as its raw string value) so re-serialization does not
    /// silently drop caller-authored data.
    pub extra_fields: BTreeMap<String, String>,
    /// Populated only when a settings-based override actually applied to this definition
    /// (R-SA-010/011/012).
    pub override_info: Option<AgentOverrideInfo>,
    /// Provenance for how `model` above was ultimately resolved (see [`AgentModelSourceInfo`]).
    pub model_source: Option<AgentModelSourceInfo>,
}

impl AgentDefinition {
    /// R-SA-008: runtime/qualified name construction — `{package}.{local_name}` when a package
    /// is set, else the bare local name. Exposed as an associated function (rather than folded
    /// silently into a constructor) so `frontmatter.rs`/`merge.rs` can (re)compute `name`
    /// explicitly and visibly at every point it might change (e.g. after package-context
    /// resolution).
    pub fn qualified_name(local_name: &str, package_name: Option<&str>) -> String {
        match package_name {
            Some(pkg) if !pkg.is_empty() => format!("{pkg}.{local_name}"),
            _ => local_name.to_string(),
        }
    }

    /// R-SA-016/DI-SA-7: nested-fanout eligibility is an exact-name check on this agent's
    /// *resolved* `tools` field only — `None` (no allowlist restriction, i.e. all builtins
    /// available) also counts as eligible, since an unrestricted agent implicitly has access to
    /// the builtin subagent-delegation tool. Canonical enforcement point remains the spawn
    /// boundary (R-SA-041 arch-numbering); this helper exists so discovery-time diagnostics can
    /// answer the same question without duplicating the match logic.
    pub fn is_nested_fanout_eligible(&self) -> bool {
        match &self.tools {
            None => true,
            Some(refs) => refs.iter().any(ToolRef::is_subagent_builtin),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Chain definitions (R-SA-015)
// ---------------------------------------------------------------------------------------------

/// pi's `string | false` binding for a chain step's `output` field (`ChainStepConfig.output`,
/// `agents.ts:143`) — a named output path/value, or the literal `false` that disables this step's
/// output. Modeled explicitly (rather than collapsing to `Option<String>`) so a step's
/// `output: false` survives round-trip *distinct* from an absent `output`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum ChainOutputBinding {
    /// A boolean toggle — pi's serializer only ever emits `false` here; preserved verbatim.
    Toggle(bool),
    /// A named output path/identifier.
    Name(String),
}

/// pi's `string[] | false` binding for a chain step's `reads`/`skills` fields
/// (`ChainStepConfig.reads`/`skills`, `agents.ts:145/147`) — an explicit list, or the literal
/// `false` that disables the default. Modeled explicitly so `reads: false`/`skills: false` survive
/// round-trip distinct from an absent field or an empty list.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum ChainListBinding {
    /// A boolean toggle — pi's serializer only ever emits `false` here; preserved verbatim.
    Toggle(bool),
    /// An explicit string list.
    List(Vec<String>),
}

/// One parsed chain STEP — a direct port of pi's `ChainStepConfig` (`agents.ts:174-195`). This is
/// the on-disk **authoring** shape a `.chain.md` `## <agent>` section or a `.chain.json` `chain[]`
/// element deserializes to (func-SA §4.1/§4.2): deliberately permissive and data-only, distinct
/// from the runtime dispatch form [`crate::spawn::chain_graph::RunnerStep`] (the `SingleStep |
/// ParallelGroup | DynamicGroup` union the orchestrator/executor maps this into at plan time, via
/// [`crate::discovery::chains::chain_step_to_runner_step`]).
///
/// The sequential fields (`agent`/`task`/`phase`/`label`/`as_`/`output_schema`/`output`/
/// `output_mode`/`reads`/`model`/`skills`/`progress`) are exactly the config lines pi's `.chain.md`
/// grammar (`chain-serializer.ts:9-85`) recognizes; `parallel`/`expand`/`collect`/`concurrency`/
/// `fail_fast`/`worktree`/`acceptance` are the additional `.chain.json`-only shapes for
/// static-parallel and dynamic-fanout steps, held as raw JSON so their deep validation stays in
/// [`crate::discovery::chains`] (`validate_chain_output_bindings`/`validate_acceptance_input`,
/// `chain-serializer.ts:128-199`) exactly as pi validates the raw objects.
#[derive(Clone, Debug, PartialEq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ChainStepConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// pi's `as` — the named-output key later steps reference via `{outputs.<name>}`. Renamed from
    /// the Rust-reserved-word-adjacent `as_` for the on-disk `as` key.
    #[serde(rename = "as", skip_serializing_if = "Option::is_none")]
    pub as_: Option<String>,
    /// pi's `outputSchema` — a schema-file *path* string in `.chain.md` (inline objects are
    /// rejected at parse time), or an inline JSON Schema object in `.chain.json`. Held raw.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<ChainOutputBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reads: Option<ChainListBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills: Option<ChainListBinding>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<bool>,
    /// `.chain.json`-only: a static-parallel step's task array, or a dynamic step's single
    /// template object. Held raw (its shape decides `RunnerStep` variant at plan time).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel: Option<serde_json::Value>,
    /// `.chain.json`-only dynamic-fanout `{ from: { output, path }, item, key, maxItems, onEmpty }`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expand: Option<serde_json::Value>,
    /// `.chain.json`-only dynamic-fanout `{ as, outputSchema }` collect spec.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collect: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub concurrency: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fail_fast: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<bool>,
    /// pi's `AcceptanceInput` (`string | false | object`) held raw; validated by
    /// `validate_acceptance_input` at parse time, resolved to a runtime contract by a later phase.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acceptance: Option<serde_json::Value>,
    /// Unknown/forward-compat keys preserved verbatim (pi keeps the raw step object, so
    /// runner-only fields like `cwd`/`skill`/`count` survive round-trip rather than being dropped).
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// One parsed chain (`.chain.md`/`.chain.json`) definition — a port of pi's `ChainConfig`
/// (`agents.ts:197-206`). `name` is the fully-qualified RUNTIME name (`{package}.{local_name}` when
/// packaged, else the bare `local_name`, via `buildRuntimeName`, `identity.ts:19-22`); `local_name`
/// and `package_name` retain the pre-qualification identity so management/serialization can
/// reconstruct the frontmatter/JSON `name`+`package` split (`frontmatterNameForConfig`). `steps`
/// holds the parsed [`ChainStepConfig`] authoring shapes; converting them to the runtime
/// [`crate::spawn::chain_graph::RunnerStep`] union is the orchestrator's plan-time job (see
/// [`crate::discovery::chains::chain_step_to_runner_step`]), not this type's.
#[derive(Clone, Debug)]
pub struct ChainDefinition {
    /// Fully-qualified runtime name (`buildRuntimeName(local_name, package_name)`).
    pub name: String,
    /// The chain's local (pre-packaging) name — the frontmatter/JSON `name` value verbatim.
    pub local_name: String,
    /// The sanitized package identifier, when the chain declared a valid `package` field.
    pub package_name: Option<String>,
    pub description: String,
    pub source: AgentSource,
    pub file_path: PathBuf,
    pub steps: Vec<ChainStepConfig>,
    /// Unknown frontmatter/JSON top-level keys (everything except `name`/`package`/`description`/
    /// `chain`) preserved verbatim for round-trip (pi's `ChainConfig.extraFields`).
    pub extra_fields: BTreeMap<String, String>,
}

/// A non-fatal per-file parse error surfaced by list/get operations over chain files (func-SA
/// §4.1). Never aborts discovery of sibling chain files (R-SA-009's three-way throw/silent-skip/
/// diagnostic distinction: a malformed chain file is the "diagnostic" case, neither the abort
/// reserved for malformed settings nor the silent skip reserved for malformed agent frontmatter).
#[derive(Clone, Debug)]
pub struct ChainDiscoveryDiagnostic {
    pub file_path: PathBuf,
    pub source: AgentSource,
    pub message: String,
}

/// SUBA-086 — one malformed AGENT definition file, reported by name instead of silently dropped.
/// Port of pi `AgentDiscoveryDiagnostic` (`agents.ts:238-249` @v0.64.0; `:229-234` @v0.57.0):
///
/// ```text
/// interface ChainDiscoveryDiagnostic { source; filePath; error }
/// interface AgentDiscoveryDiagnostic extends ChainDiscoveryDiagnostic {
///   name?: string; runtimeName?: string; packageSpecified?: boolean; discoveryPriority?: number;
/// }
/// ```
///
/// Produced by [`crate::discovery::frontmatter::parse_agent_file_checked`] for every validation
/// pi THROWS on inside `loadAgentsFromDefinitionFiles`' per-file `try { … } catch` (`:1959-2154`,
/// catch at `:2149-2151`) — a bad `package`, `async`, `timeoutMs`, `toolTimeoutMs`, `outputMode`,
/// `fast`, `allowNestedSubagents`, `acceptance`, `acceptanceRole`, `toolBudget`, `turnBudget`,
/// `permission`/`permissions`, `runner` or reserved-profile squat. A file missing `name`/
/// `description` is NOT a diagnostic (pi `continue`s at `:1970-1972`; R-SA-005's silent skip).
///
/// Carried on [`crate::discovery::AgentDiscoveryResult::agent_diagnostics`], rendered under
/// `Invalid agent definitions:` by `list`/`models`, by `/subagents-doctor`, and consulted by
/// [`crate::discovery::find_blocking_agent_diagnostic`] so a broken definition BLOCKS resolution
/// of its own name with its parse error instead of falling through to a lower-tier same-named
/// agent or to "not found".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentDiscoveryDiagnostic {
    pub source: AgentSource,
    pub file_path: PathBuf,
    /// The exact message pi's throw carries (`error instanceof Error ? error.message : …`).
    pub error: String,
    /// The file's LOCAL `name:` — `None` only when the failure preceded reading it (never the
    /// case today: `package` is validated after `name`, exactly as upstream, `:1974-1979`).
    pub name: Option<String>,
    /// The `{package}.{name}` runtime name, set only when it differs from `name` (pi `:2151`
    /// `runtimeName && runtimeName !== name`).
    pub runtime_name: Option<String>,
    /// pi `packageSpecified = parsedPackage.packageName !== undefined || parsedPackage.error !==
    /// undefined` (`:1976`): a non-blank `package:` was declared, valid or not.
    pub package_specified: bool,
    /// pi's per-directory ordinal within a tier (`:2471,2476`). Always `None` here: cyrup's
    /// [`AgentDefinition`] carries no matching ordinal, so a stamped value on the diagnostic side
    /// alone would outrank a same-tier surviving definition upstream ties with. Blocking therefore
    /// reduces to source rank, which is exact for every cross-tier collision.
    pub discovery_priority: Option<u32>,
}

impl AgentDiscoveryDiagnostic {
    /// pi's `diagnostic.name ?? diagnostic.filePath` label (`agent-management.ts:823`,
    /// `doctor.ts:149` @v0.64.0).
    #[must_use]
    pub fn label(&self) -> String {
        self.name
            .clone()
            .unwrap_or_else(|| self.file_path.display().to_string())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    #[test]
    fn agent_source_precedence_rank_orders_project_highest() {
        assert!(AgentSource::Project.precedence_rank() < AgentSource::User.precedence_rank());
        assert!(AgentSource::User.precedence_rank() < AgentSource::Package.precedence_rank());
        assert!(AgentSource::Package.precedence_rank() < AgentSource::Builtin.precedence_rank());
    }

    #[test]
    fn only_user_and_project_sources_are_writable() {
        assert!(!AgentSource::Builtin.is_writable());
        assert!(!AgentSource::Package.is_writable());
        assert!(AgentSource::User.is_writable());
        assert!(AgentSource::Project.is_writable());
    }

    #[test]
    fn qualified_name_uses_package_prefix_only_when_present() {
        assert_eq!(
            AgentDefinition::qualified_name("reviewer", Some("acme")),
            "acme.reviewer"
        );
        assert_eq!(
            AgentDefinition::qualified_name("reviewer", None),
            "reviewer"
        );
        assert_eq!(
            AgentDefinition::qualified_name("reviewer", Some("")),
            "reviewer"
        );
    }

    #[test]
    fn tool_ref_exact_name_match_excludes_mcp_and_extension_variants() {
        let builtin = ToolRef::Builtin(ToolRef::SUBAGENT_BUILTIN_TOOL_NAME.to_string());
        let mcp = ToolRef::Mcp(format!("mcp:{}", ToolRef::SUBAGENT_BUILTIN_TOOL_NAME));
        let ext = ToolRef::ExtensionPath(ToolRef::SUBAGENT_BUILTIN_TOOL_NAME.to_string());

        assert!(builtin.is_subagent_builtin());
        assert!(!mcp.is_subagent_builtin());
        assert!(!ext.is_subagent_builtin());
    }

    #[test]
    fn override_field_is_present_distinguishes_unset_from_clear_and_value() {
        let unset: OverrideField<u32> = OverrideField::Unset;
        let cleared: OverrideField<u32> = OverrideField::ExplicitClear;
        let valued: OverrideField<u32> = OverrideField::Value(7);

        assert!(!unset.is_present());
        assert!(cleared.is_present());
        assert!(valued.is_present());
    }

    /// SUBA-096 census — the literal 25 keys of pi's `BuiltinAgentOverrideConfig`
    /// (`agents.ts:86-111`; 26 at v0.68.0, minus `completionGuard`, which SUBA-107 retired after
    /// `7c98a696` deleted it upstream at v0.70.1) are each either read by this port (a serde field of
    /// [`AgentOverrideConfig`], or `toolBudget`, which is populated by the settings parser) or
    /// named in [`UNPORTED_OVERRIDE_KEYS`] — never both, never neither. `fallbackModels` is the one
    /// modeled key upstream does not declare (cyrup's own).
    ///
    /// Mutation killed: removing a field from `AgentOverrideConfig` without listing it unported,
    /// or listing a modeled key as unported.
    #[test]
    fn agent_override_config_models_every_v0_68_0_key_or_names_it_unported() {
        const UPSTREAM: [&str; 27] = [
            "description",
            // SUBA-157 — `agents.ts:91` @ad11b7ab (`8dc90dca`, #2534).
            "advertise",
            "machine",
            "output",
            "outputMode",
            "defaultReads",
            "model",
            "defaultProvider",
            "fast",
            "thinking",
            "systemPromptMode",
            "inheritProjectContext",
            "inheritGlobalContext",
            "inheritSkills",
            "defaultContext",
            "acceptanceRole",
            "disabled",
            "systemPrompt",
            "skills",
            "tools",
            "excludeTools",
            "allowedAgents",
            "allowNestedSubagents",
            "extensions",
            "subagentOnlyExtensions",
            "mutationTools",
            "toolBudget",
        ];
        let mut modeled: BTreeSet<&str> =
            crate::discovery::key_census::struct_fields::<AgentOverrideConfig>()
                .iter()
                .copied()
                .collect();
        modeled.insert("toolBudget");
        let unported: BTreeSet<&str> = UNPORTED_OVERRIDE_KEYS.iter().map(|(k, _)| *k).collect();
        assert!(
            modeled.is_disjoint(&unported),
            "{:?}",
            modeled.intersection(&unported)
        );
        for key in UPSTREAM {
            assert!(
                modeled.contains(key) || unported.contains(key),
                "upstream override key '{key}' is neither modeled nor named unported"
            );
        }
        let extra: Vec<&&str> = modeled.iter().filter(|k| !UPSTREAM.contains(k)).collect();
        assert_eq!(extra, vec![&"fallbackModels"]);
        // 23 upstream keys + `fallbackModels` before the `1aecfca` contract; that contract added
        // `machine`, `inheritGlobalContext` and `mutationTools` as serde fields. SUBA-107 then
        // removed `completionGuard` and SUBA-111 added `allowedAgents`, so all 26 surviving
        // upstream keys plus `fallbackModels` are struct fields. SUBA-157 added `advertise`.
        assert_eq!(modeled.len(), 28);
    }

    #[test]
    fn agent_override_config_default_is_empty() {
        let cfg = AgentOverrideConfig::default();
        assert!(cfg.is_empty());
    }

    #[test]
    fn agent_override_config_with_one_field_set_is_not_empty() {
        let cfg = AgentOverrideConfig {
            thinking: OverrideField::Value("high".to_string()),
            ..Default::default()
        };
        assert!(!cfg.is_empty());
    }

    fn sample_agent(tools: Option<Vec<ToolRef>>) -> AgentDefinition {
        AgentDefinition {
            launcher: None,
            inherit_global_context: false,
            machine: None,
            advertise: None,
            mutation_tools: None,
            default_turn_budget: None,
            default_acceptance: None,
            acceptance_role: None,
            fast: None,
            permission_rules: None,
            runner: None,
            name: "reviewer".to_string(),
            local_name: "reviewer".to_string(),
            package_name: None,
            description: "reviews things".to_string(),
            aliases: Vec::new(),
            tools,
            exclude_tools: None,
            allowed_agents: None,
            allow_nested_subagents: None,
            extensions: None,
            extensions_from_default: false,
            subagent_only_extensions: None,
            subagent_only_extensions_from_default: false,
            model: None,
            fallback_models: Vec::new(),
            thinking: None,
            system_prompt_mode: SystemPromptMode::Replace,
            inherit_project_context: false,
            inherit_skills: false,
            skills: Vec::new(),
            default_reads: None,
            default_progress: None,
            output: None,
            interactive: None,
            max_subagent_depth: None,
            default_context: None,
            default_async: None,
            default_timeout_ms: None,
            default_tool_timeout_ms: None,
            memory: None,
            tool_budget: None,
            disabled: None,
            system_prompt_body: String::new(),
            source: AgentSource::User,
            file_path: PathBuf::from("/tmp/reviewer.md"),
            present_fields: HashSet::new(),
            extra_fields: BTreeMap::new(),
            override_info: None,
            model_source: None,
            model_provider: None,
        }
    }

    #[test]
    fn nested_fanout_eligibility_requires_exact_builtin_name() {
        // No allowlist restriction at all: implicitly eligible.
        assert!(sample_agent(None).is_nested_fanout_eligible());

        // Exact literal builtin identifier: eligible.
        let with_builtin = sample_agent(Some(vec![ToolRef::Builtin("subagent".to_string())]));
        assert!(with_builtin.is_nested_fanout_eligible());

        // `mcp:`-prefixed entry with the same bare name: NOT eligible (R-SA-016/DI-SA-7).
        let with_mcp = sample_agent(Some(vec![ToolRef::Mcp("mcp:subagent".to_string())]));
        assert!(!with_mcp.is_nested_fanout_eligible());

        // Extension-path entry with the same bare name: NOT eligible.
        let with_ext = sample_agent(Some(vec![ToolRef::ExtensionPath("subagent".to_string())]));
        assert!(!with_ext.is_nested_fanout_eligible());

        // Empty allowlist: NOT eligible.
        let with_empty = sample_agent(Some(Vec::new()));
        assert!(!with_empty.is_nested_fanout_eligible());
    }

    #[test]
    fn agent_read_scope_default_is_both() {
        assert_eq!(AgentReadScope::default(), AgentReadScope::Both);
    }

    // -----------------------------------------------------------------------------------------
    // C2 serde shape: pi-authored `settings.json` values must deserialize into these types.
    // -----------------------------------------------------------------------------------------

    #[test]
    fn tool_ref_deserializes_from_a_bare_string_splitting_mcp_prefix() {
        // pi settings `tools`/override lists are plain strings: `"bash"` / `"mcp:x"`.
        let builtin: ToolRef = serde_json::from_str("\"bash\"").expect("string builtin");
        assert_eq!(builtin, ToolRef::Builtin("bash".to_string()));
        let mcp: ToolRef =
            serde_json::from_str("\"mcp:xcodebuild_list_sims\"").expect("string mcp");
        assert_eq!(mcp, ToolRef::Mcp("xcodebuild_list_sims".to_string()));
    }

    #[test]
    fn tool_ref_round_trips_through_its_adjacently_tagged_map_form() {
        // The `RunnerConfig`/`ResolvedAgentPersona` boundary serializes as `{kind,content}` and must
        // deserialize back losslessly (Mcp stays Mcp, not collapsed to Builtin).
        for original in [
            ToolRef::Builtin("read".to_string()),
            ToolRef::Mcp("github.search".to_string()),
            ToolRef::ExtensionPath("./tools/x.ts".to_string()),
        ] {
            let json = serde_json::to_string(&original).expect("serialize");
            let back: ToolRef = serde_json::from_str(&json).expect("deserialize map form");
            assert_eq!(back, original, "map form must round-trip: {json}");
        }
    }

    #[test]
    fn override_field_string_reads_value_and_false_as_explicit_clear() {
        // `"model": "x"` -> Value; `"model": false` -> ExplicitClear (pi's `string | false`).
        let value: OverrideField<String> = serde_json::from_str("\"openai/gpt-5\"").expect("value");
        assert_eq!(value, OverrideField::Value("openai/gpt-5".to_string()));
        let clear: OverrideField<String> = serde_json::from_str("false").expect("clear");
        assert_eq!(clear, OverrideField::ExplicitClear);
    }

    #[test]
    fn override_field_bool_reads_false_as_value_not_clear() {
        // `disabled` is a plain boolean: `false` is a real VALUE, never a clear.
        let f: OverrideField<bool> = serde_json::from_str("false").expect("bool false");
        assert_eq!(f, OverrideField::Value(false));
        let t: OverrideField<bool> = serde_json::from_str("true").expect("bool true");
        assert_eq!(t, OverrideField::Value(true));
    }

    #[test]
    fn override_field_string_rejects_a_non_false_boolean() {
        // pi throws on `model: true`; our three-state deserialize must error too.
        let r: Result<OverrideField<String>, _> = serde_json::from_str("true");
        assert!(r.is_err(), "model: true must be rejected");
    }

    #[test]
    fn subagent_settings_deserializes_a_pi_shaped_block() {
        let raw = serde_json::json!({
            "agentOverrides": {
                "reviewer": { "model": "openai/gpt-5.4", "thinking": "xhigh" },
                "implementer": { "tools": ["bash", "mcp:xcodebuild_list_sims"] }
            },
            "defaultModel": "deepseek-v4-flash",
            "disableBuiltins": true
        });
        let settings: SubagentSettings = serde_json::from_value(raw).expect("pi-shaped settings");
        assert_eq!(settings.default_model.as_deref(), Some("deepseek-v4-flash"));
        assert_eq!(settings.disable_builtins, Some(true));

        let reviewer = settings
            .overrides
            .get("reviewer")
            .expect("reviewer override");
        assert_eq!(
            reviewer.model,
            OverrideField::Value("openai/gpt-5.4".to_string())
        );
        assert_eq!(reviewer.thinking, OverrideField::Value("xhigh".to_string()));

        let implementer = settings
            .overrides
            .get("implementer")
            .expect("implementer override");
        assert_eq!(
            implementer.tools,
            ToolsOverrideField::Value(vec![
                ToolRef::Builtin("bash".to_string()),
                ToolRef::Mcp("xcodebuild_list_sims".to_string()),
            ])
        );
    }

    #[test]
    fn agent_override_config_deserializes_all_pi_overridable_fields() {
        // pi `BuiltinAgentOverrideConfig` (agents.ts:82-100): the six fields an earlier port dropped
        // (`inheritProjectContext`/`inheritSkills`/`defaultContext`/`systemPrompt`/`skills`/
        // `subagentOnlyExtensions`) must now deserialize, with the `| false` fields reading a JSON
        // `false` as an explicit clear and the plain-bool fields reading `false` as a real value.
        let full: AgentOverrideConfig = serde_json::from_value(serde_json::json!({
            "inheritProjectContext": true,
            "inheritSkills": false,
            "defaultContext": "fork",
            "systemPrompt": "Base prompt",
            "skills": ["tdd", "safe-bash"],
            "subagentOnlyExtensions": ["./tools/child-review.ts"]
        }))
        .expect("six-field override deserializes");
        assert_eq!(full.inherit_project_context, OverrideField::Value(true));
        assert_eq!(full.inherit_skills, OverrideField::Value(false));
        assert_eq!(
            full.default_context,
            OverrideField::Value(ContextMode::Fork)
        );
        assert_eq!(
            full.system_prompt,
            OverrideField::Value("Base prompt".to_string())
        );
        assert_eq!(
            full.skills,
            OverrideField::Value(vec!["tdd".to_string(), "safe-bash".to_string()])
        );
        assert_eq!(
            full.subagent_only_extensions,
            OverrideField::Value(vec!["./tools/child-review.ts".to_string()])
        );

        // The `AgentDefaultContext | false` / `string[] | false` fields clear explicitly on `false`.
        let cleared: AgentOverrideConfig = serde_json::from_value(serde_json::json!({
            "defaultContext": false,
            "skills": false,
            "subagentOnlyExtensions": false
        }))
        .expect("cleared override deserializes");
        assert_eq!(cleared.default_context, OverrideField::ExplicitClear);
        assert_eq!(cleared.skills, OverrideField::ExplicitClear);
        assert_eq!(
            cleared.subagent_only_extensions,
            OverrideField::ExplicitClear
        );
    }

    #[test]
    fn override_thinking_is_an_open_string_off_and_arbitrary_values_survive() {
        // pi's override `thinking` is `string | false`; an explicit `"off"` and any arbitrary
        // (future/provider-specific) level must deserialize as a concrete Value, NOT error the whole
        // settings load the way a closed on-only enum would, and `false` stays an explicit clear.
        let raw = serde_json::json!({
            "agentOverrides": {
                "a": { "thinking": "off" },
                "b": { "thinking": "super-duper" },
                "c": { "thinking": false }
            }
        });
        let settings: SubagentSettings =
            serde_json::from_value(raw).expect("open thinking settings");
        assert_eq!(
            settings.overrides.get("a").expect("a").thinking,
            OverrideField::Value("off".to_string()),
            "explicit off must survive as a Value, distinct from unset"
        );
        assert_eq!(
            settings.overrides.get("b").expect("b").thinking,
            OverrideField::Value("super-duper".to_string()),
            "an arbitrary pi thinking value must not be dropped"
        );
        assert_eq!(
            settings.overrides.get("c").expect("c").thinking,
            OverrideField::ExplicitClear,
            "`thinking: false` remains an explicit clear"
        );
    }

    #[test]
    fn agent_override_config_round_trips_only_the_fields_it_sets() {
        // An override with only `model` set serializes WITHOUT the untouched (`Unset`) fields, and
        // reads back identically — the profile round-trip contract.
        let cfg = AgentOverrideConfig {
            model: OverrideField::Value("claude-opus".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).expect("serialize override");
        assert_eq!(json, "{\"model\":\"claude-opus\"}");
        let back: AgentOverrideConfig = serde_json::from_str(&json).expect("deserialize override");
        assert_eq!(back.model, OverrideField::Value("claude-opus".to_string()));
        assert!(back.thinking.is_unset());
        assert!(back.tools.is_unset());
    }
}
