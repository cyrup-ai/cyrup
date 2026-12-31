//! Direct-MCP tool-allowlist resolution — a faithful port of pi-subagents'
//! `runs/shared/mcp-direct-tool-allowlist.ts` (T4).
//!
//! A subagent may declare `mcp:<server>` / `mcp:<server>/<tool>` entries in its `tools` allowlist
//! (parsed at discovery time into [`crate::discovery::types::ToolRef::Mcp`], with the `mcp:` prefix
//! stripped — pi's `splitToolList` / `mcpDirectTools`). Those bare selectors are NOT valid builtin
//! tool names on their own: before they can be handed to the child's `--tools` allowlist, each
//! `mcp:` selector must be **expanded** into the concrete, adapter-visible tool names it selects
//! (per-server tool + resource expansion, server-prefix modes, `excludeTools`, builtin/duplicate
//! collision suppression), consulting the MCP metadata cache the adapter maintains. Before this
//! module existed, `mcp:` refs were passed through to `--tools` literally (the T4 gap) — a name the
//! child's tool registry could never resolve.
//!
//! This is the direct analogue of pi's module: [`resolve_mcp_direct_tool_names`] is
//! `resolveMcpDirectToolNames`; [`compute_mcp_server_hash`] is `computeMcpServerHash` (exported so
//! this crate's tests — and, in production, whichever component writes the metadata cache — stamp
//! the SAME `configHash` the resolver validates against). The one deliberate deviation from a
//! line-for-line port is directory resolution: pi reads `getAgentDir()` / `os.homedir()` from
//! `process.env` directly; this crate forbids `unsafe` env mutation (edition-2024), so the
//! directory context is factored into an injectable [`McpDirs`] — [`McpDirs::from_env`] reproduces
//! pi's env/home resolution for production, while tests inject a hermetic [`McpDirs`] pointing at a
//! tempdir (the faithful equivalent of pi's tests setting `PI_CODING_AGENT_DIR`).
//!
//! # The metadata cache is a shared on-disk contract, and `cyrup-mcp` is its writer
//!
//! `<agent_dir>/mcp-cache.json` has exactly two participants: `cyrup_mcp::dirs` writes it, this
//! module reads it. Three things they must agree on byte-for-byte live in the writer:
//! `cyrup_mcp::dirs::server_identity_pre_image` (the 15-key `configHash` pre-image),
//! `cyrup_mcp::dirs::stable_stringify` (the token grammar that pre-image is rendered in) and
//! `cyrup_mcp::registration::{server_prefix, format_tool_name}` (the name a direct tool is actually
//! registered under). The writer was retargeted at upstream v2.26.1 and this reader was not, so the
//! two disagreed **silently**: every cached entry failed hash validation (so `mcp:` selectors
//! resolved to nothing) and every resource-backed tool resolved to a name the adapter never
//! registers. This module now mirrors all three:
//!
//! * MCP-141 — the identity pre-image is the same **15** keys, in the same *resolved* forms, as
//!   `server_identity_pre_image` (upstream `computeServerHash`, `metadata-cache.ts:82` @ v2.26.1).
//! * MCP-142 — `stable_stringify` renders an **absent** field as the bare nine-character token
//!   `undefined` (`metadata-cache.ts:344`), which is why `HashValue` exists instead of
//!   `serde_json::Value`.
//! * MCP-146 — a resource-backed tool is `read_<name>`, never `get_<name>`
//!   (`tool-metadata.ts:46` and `:119`).
//! * MCP-370 — `ToolPrefix` carries upstream's **four** modes and the server prefix goes through
//!   `sanitizeServerPrefix` (`types.ts:668`/`:675`), which **preserves hyphens**; a server may
//!   override the mode with its own `toolPrefix` (`resolveToolPrefix`, `types.ts:702`); and the
//!   tool filter is upstream's whole `isToolAllowed` (`types.ts:932`) — `includeTools` evaluated
//!   before `excludeTools`, both over the 18-expression [`tool_name_candidates`] set, both
//!   accepting `*`/`?` globs, and both disambiguated across servers by [`CandidateIndex`].
//! * MCP-143 — `interpolate_env_vars` runs upstream's **three** chained passes; the third,
//!   `{env:NAME}`, was missing.
//! * MCP-144 — hashed values go through the `!`/`!!` secret grammar
//!   ([`interpolate_secret_expression`]), so `!!x` un-escapes to the literal `!x` and a bare `!cmd`
//!   is hashed verbatim and **never executed**.
//! * MCP-145 — the hash is fallible and [`is_server_cache_valid_with_age`] is upstream's
//!   `try`/`catch`: an unresolvable `url` or a non-string `env` value makes the entry invalid
//!   rather than producing a digest upstream would never produce.
//!
//! The writer's side of the same contract closed with them: `ResolvedIdentity::resolve`
//! (MCP-141 leg (b)) replaced `ResolvedIdentity::verbatim` at every production call site, so both
//! sides now hash the *resolved* forms and `reader_and_writer_agree_once_every_resolver_actually_runs`
//! asserts one node-generated vector through both implementations.
//!
//! ## The four hashing divergences that used to live here are closed
//!
//! Three of them were the writer's config types discarding what upstream keeps, and the fourth was
//! a key both sides dropped. All four moved every digest, and all four were free to fix only while
//! `cyrup_mcp::dirs::save_metadata_cache` still had no production call site — no deployed cache had
//! to be invalidated.
//!
//! 1. **`socket`.** Upstream's identity object has **15** keys, and its third is
//!    `socket: resolveConfigPath(definition.socket)` (`metadata-cache.ts:89`). `stableStringify`
//!    walks `Object.keys()`, so an absent `socket` is emitted as `"socket":undefined` rather than
//!    dropped. Both Rust pre-images omitted the key, so every cyrup digest differed from pi's by
//!    exactly that member. Both now emit it unconditionally — `socket` is Cut 3 and
//!    `cyrup_mcp::config::to_server_entries` rejects any entry configuring one, so the value can
//!    only be `undefined`. `the_socket_key_is_no_longer_a_divergence_from_upstream` pins cyrup's
//!    digest against upstream's own, measured on node 22.
//! 2. **`auth`** — the writer's `AuthMode` gained a verbatim `Other` arm, so `auth: "basic"` reaches
//!    the pre-image instead of being dropped to `undefined` by `lenient`.
//! 3. **`protocolVersion`** — likewise `ProtocolVersionSetting::Other`, so a real revision such as
//!    `"2025-06-18"` is hashed as written. `Invalid MCP protocolVersion` is still raised, at
//!    **connect**, by `cyrup_mcp::runtime::version_negotiation` — which is where upstream raises it,
//!    and which the deserialiser must not pre-empt.
//! 4. **`env` / `headers`** — the worst of the four, because the two crates returned *opposite*
//!    answers rather than merely different digests. Upstream's `interpolateEnvRecord` throws on a
//!    non-string member and `isServerCacheValid` catches it to `false`, which is what this reader
//!    has always done; the writer's `lenient` dropped the whole map, hashed `"env":undefined` and
//!    called the entry VALID. `cyrup_mcp::config::StringRecord` now carries the throw.
//!
//! A **fifth** turned up while measuring the four, and it was this module's: `auth` and
//! `protocolVersion` are `Option<Value>` here, and serde's derived `Option<T>` reads a JSON `null`
//! as `None` — so `auth: null` hashed as `"auth":undefined` where upstream hashes `"auth":null`,
//! and the writer (whose `lenient` keeps the raw value) was the correct side. `present_or_absent`
//! is the fix. It was found by `reader_writer_and_upstream_agree_across_the_edge_cases`, which
//! compares both implementations against *upstream's* digest rather than against each other — the
//! reader-versus-writer tables agreed happily while both were one key away from pi.
//!
//! ## What this module is still NOT byte-identical to, stated exactly
//!
//! **A narrow divergence remains, and it is a path one, not a digest one.** The home this
//! module anchors `~` against ([`crate::paths::home_dir`]: `CYRUP_HOME` → `HOME` → tempdir) is not the home the
//! writer's default hasher uses (`cyrup_mcp::dirs::home_dir`: `HOME` → `USERPROFILE`), so with
//! `CYRUP_HOME` set to something other than `HOME` the two disagree — but only for a server whose
//! `cwd` actually starts with `~`. That is the narrow tail of MCP-139's agent-dir axis 3, whose fix
//! is the one shared agent-dir resolver that unit specifies, spanning `cyrup_ext`'s `npx_resolver`
//! as well as this file.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::error::SubagentError;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The metadata-cache schema version this resolver understands (pi `CACHE_VERSION`). A cache file
/// declaring any other version is treated as absent.
const CACHE_VERSION: i64 = 1;

/// The default `maxAgeMs` for a cached server-metadata entry — **no age limit**
/// (`metadata-cache.ts:190`).
///
/// `2632013` (#787, v5.0.0) deleted pi's `CACHE_MAX_AGE_MS` (7 days) and defaulted the parameter to
/// `0`: "0 means no age limit: without a server-declared TTL, an entry stays valid until the next
/// connect refreshes it." This side must move with the writer (`cyrup_mcp::dirs`), or a subagent's
/// `mcp:` selector resolves to nothing for exactly the servers the host still serves from cache
/// (MCP-595).
const DEFAULT_MAX_AGE_MS: i64 = 0;

/// Builtin tool names a resolved/prefixed MCP name may never shadow (pi `BUILTIN_TOOL_NAMES`): a
/// formatted MCP name colliding with one of these is dropped rather than emitted.
const BUILTIN_TOOL_NAMES: [&str; 8] =
    ["read", "bash", "edit", "write", "grep", "find", "ls", "mcp"];

/// The server-name → tool-name prefixing mode — upstream `types.ts:460`
/// `ToolPrefix = "server" | "none" | "short" | "mcp"`, and the twin of
/// `cyrup_mcp::config::ToolPrefix`.
///
/// **MCP-370.** This enum had three variants: `"mcp"` — upstream's fourth mode, which names a tool
/// `mcp__<server>_<tool>` — was folded into [`ToolPrefix::Server`] by `get_tool_prefix`'s catch-all
/// arm. A user who set `settings.toolPrefix: "mcp"` therefore got `<server>_<tool>` out of this
/// resolver while `cyrup_mcp::registration::server_prefix` registered `mcp__<server>_<tool>`, and
/// this file was the only `ToolPrefix` in the tree, so upstream's fourth mode had no representation
/// in cyrup at all.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ToolPrefix {
    Server,
    None,
    Short,
    Mcp,
}

/// The adapter/host families whose native MCP config a pi `imports` array can pull servers from
/// (pi `IMPORT_PATHS` keys). Ported for completeness (pi resolves these before the resolver runs);
/// none of this crate's required behaviors depend on them, but the module is the "whole"
/// `mcp-direct-tool-allowlist.ts`, imports included.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ImportKind {
    Cursor,
    ClaudeCode,
    ClaudeDesktop,
    Codex,
    Windsurf,
    Vscode,
}

impl ImportKind {
    fn parse(value: &str) -> Option<ImportKind> {
        match value {
            "cursor" => Some(ImportKind::Cursor),
            "claude-code" => Some(ImportKind::ClaudeCode),
            "claude-desktop" => Some(ImportKind::ClaudeDesktop),
            "codex" => Some(ImportKind::Codex),
            "windsurf" => Some(ImportKind::Windsurf),
            "vscode" => Some(ImportKind::Vscode),
            _ => None,
        }
    }

    /// Candidate config paths for this import family, in priority order (pi `IMPORT_PATHS`). A
    /// leading `.`-relative entry (`vscode`) resolves against `cwd`; every other entry is
    /// home-anchored.
    fn candidate_paths(self, cwd: &Path, home: &Path) -> Vec<PathBuf> {
        match self {
            ImportKind::Cursor => vec![home.join(".cursor").join("mcp.json")],
            ImportKind::ClaudeCode => vec![
                home.join(".claude").join("mcp.json"),
                home.join(".claude.json"),
                home.join(".claude").join("claude_desktop_config.json"),
            ],
            ImportKind::ClaudeDesktop => vec![
                home.join("Library")
                    .join("Application Support")
                    .join("Claude")
                    .join("claude_desktop_config.json"),
            ],
            ImportKind::Codex => vec![home.join(".codex").join("config.json")],
            ImportKind::Windsurf => vec![home.join(".windsurf").join("mcp.json")],
            ImportKind::Vscode => vec![cwd.join(".vscode").join("mcp.json")],
        }
    }

    /// Whether this family's native config nests its servers under `mcpServers`/`mcp-servers`
    /// (pi: cursor/windsurf/vscode) or only `mcpServers` (the others).
    fn allows_hyphen_key(self) -> bool {
        matches!(
            self,
            ImportKind::Cursor | ImportKind::Windsurf | ImportKind::Vscode
        )
    }
}

/// The `requestHeadersCommand` block of a server definition (upstream `types.ts:383`, v2.26.0),
/// mirroring `cyrup_mcp::config::HttpRequestHeadersCommand`. Modeled here **only** because it is the
/// a key of the config-identity pre-image (MCP-141) — this resolver never runs it, and the
/// engine that does lives in `cyrup_mcp::request_headers_command`.
///
/// Every field is optional for the same reason the adapter's copy makes them optional: upstream's
/// `command: string` is a TypeScript type, not a check, and the non-empty-command diagnostic is
/// raised at connect time. `timeoutMs` is `f64` because it arrived from `JSON.parse` and must render
/// through the JS number grammar (`2500`, never `2500.0`).
#[derive(Clone, Debug, Default, Deserialize)]
pub struct RequestHeadersCommand {
    /// The executable, `interpolateEnvVars`'d into the pre-image.
    #[serde(default)]
    pub command: Option<String>,
    /// Arguments, each `interpolateEnvVars`'d into the pre-image.
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// Environment overrides. Raw JSON like [`ServerEntry::env`], because `computeServerHash` runs
    /// it through the same `interpolateEnvRecord` (`metadata-cache.ts:94-101`).
    #[serde(default)]
    pub env: Option<BTreeMap<String, Value>>,
    /// Per-invocation timeout in milliseconds.
    #[serde(default, rename = "timeoutMs")]
    pub timeout_ms: Option<f64>,
}

/// One MCP server definition as read from an `mcp.json` (pi `ServerEntry`). Only the fields that
/// participate in resolution and the config-identity hash are modeled; every other key (e.g.
/// `directTools`, adapter-private fields) is ignored on deserialize. Public so this crate's tests
/// can build a definition, hash it with [`compute_mcp_server_hash`], and write both the config and
/// a matching cache entry — exactly as pi's own test fixtures do.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct ServerEntry {
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Option<Vec<String>>,
    /// `Record<string, unknown>` in pi, so this is held as raw JSON. A non-string value makes
    /// `interpolateEnvRecord` **throw** (`value.startsWith is not a function`), which
    /// [`is_server_cache_valid_with_age`] turns into "not cache-valid" — it is not filtered out
    /// (MCP-144).
    #[serde(default)]
    pub env: Option<BTreeMap<String, Value>>,
    /// `inheritEnv?: boolean` (`types.ts:447` @ v5.0.0) — whether a **stdio** child inherits the
    /// adapter process environment. Absent and `true` are the same thing.
    ///
    /// One of the two stdio-only identity keys `34df4ed` (#687) added (`metadata-cache.ts:120`,
    /// `SUBA-156` / `MCP-594`). This resolver reads it for the digest and nothing else — the child
    /// environment is the adapter's business, not the allowlist's — but without it every stdio
    /// entry the writer stamps would fail validation here and `mcp:` selectors would resolve to
    /// nothing, which is the failure this module's header was written about.
    #[serde(default, rename = "inheritEnv")]
    pub inherit_env: Option<bool>,
    /// `literalEnv?: boolean` (`types.ts:505` @ v5.0.0) — `env` values are already resolved
    /// literals, so neither interpolation nor the `!`-secret grammar runs on them.
    ///
    /// The second of the two stdio-only identity keys, and it also decides how the **`env`** member
    /// is hashed: `env: literalEnv ? definition.env : interpolateEnvRecord(definition.env, …)`
    /// (`metadata-cache.ts:118`). Before `34df4ed` the `literalEnv` test was the built-in-plugin
    /// marker alone, so a user entry setting this had its `env` interpolated into the digest while
    /// the connection took it verbatim.
    #[serde(default, rename = "literalEnv")]
    pub literal_env: Option<bool>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, Value>>,
    /// Per-request header-signing command (upstream v2.26.0). Hashed, never executed here — see
    /// [`RequestHeadersCommand`]. One of the fifteen identity keys (MCP-141).
    #[serde(default, rename = "requestHeadersCommand")]
    pub request_headers_command: Option<RequestHeadersCommand>,
    /// `"oauth" | "bearer" | false` in pi — held raw and folded verbatim into the identity hash.
    ///
    /// `present_or_absent`, not a bare `#[serde(default)]`: serde's own `Option<T>` impl maps a
    /// JSON `null` to `None`, and this field is one of the two where the difference is a digest.
    #[serde(default, deserialize_with = "present_or_absent")]
    pub auth: Option<Value>,
    /// `"legacy" | "auto" | "2026-07-28"` in pi — held raw and folded verbatim into the identity
    /// hash, exactly as [`Self::auth`] is. Part of the config identity (MCP-141) because pinning a
    /// protocol revision changes what the server advertises; not otherwise used by this resolver.
    #[serde(
        default,
        rename = "protocolVersion",
        deserialize_with = "present_or_absent"
    )]
    pub protocol_version: Option<Value>,
    #[serde(default, rename = "bearerToken")]
    pub bearer_token: Option<String>,
    #[serde(default, rename = "bearerTokenEnv")]
    pub bearer_token_env: Option<String>,
    #[serde(default, rename = "exposeResources")]
    pub expose_resources: Option<bool>,
    /// `resolveToolPrefix` (`cyrup_mcp::registration::resolve_tool_prefix`, `types.ts:702`) — a
    /// per-server override of `settings.toolPrefix`. Held as a raw string and parsed by
    /// [`parse_tool_prefix`] so an unrecognised value degrades to "inherit the global", which is
    /// what the writer's `lenient` `Option<ToolPrefix>` does (`config.rs`) — and is NOT what
    /// [`get_tool_prefix`]'s catch-all does.
    ///
    /// Not one of the fifteen identity keys: it renames tools, it does not redefine the server.
    #[serde(default, rename = "toolPrefix", deserialize_with = "lenient_string")]
    pub tool_prefix: Option<String>,
    /// The glob-or-exact allowlist upstream applies **before** [`Self::exclude_tools`], through
    /// [`is_tool_allowed`]. Part of the config identity (MCP-141): editing it changes which tools
    /// the adapter registers, so it must evict the cache.
    #[serde(
        default,
        rename = "includeTools",
        deserialize_with = "lenient_string_list"
    )]
    pub include_tools: Option<Vec<String>>,
    /// The glob-or-exact denylist [`is_tool_allowed`] applies **after** [`Self::include_tools`] —
    /// the same selector rule, negated. Also one of the fifteen identity keys.
    #[serde(
        default,
        rename = "excludeTools",
        deserialize_with = "lenient_string_list"
    )]
    pub exclude_tools: Option<Vec<String>>,
}

/// `Some(value)` for a key that is **present**, including one whose value is JSON `null` — the
/// distinction `stableStringify` renders as `null` versus the bare token `undefined` (MCP-142).
///
/// Serde's derived `Option<T>` reads a JSON `null` as `None`, which collapses the two. That is
/// harmless for a field nobody hashes and wrong for [`ServerEntry::auth`] and
/// [`ServerEntry::protocol_version`], which `computeServerHash` folds in verbatim
/// (`metadata-cache.ts:103-104`): measured on node 22 @ `v2.26.1`, `computeServerHash({command:"x",
/// auth:null})` is `57e03e32625b22d3a4d3a0c052c24ae9dcfa40759032e5a8285bd9695e93fc54` over a
/// pre-image carrying `"auth":null`, while the same definition without the key hashes a pre-image
/// carrying `"auth":undefined`. This reader produced the second for both.
///
/// `#[serde(default)]` still supplies `None` for an **absent** key, because serde calls a field's
/// `deserialize_with` only when the key is there.
fn present_or_absent<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Some(Value::deserialize(deserializer)?))
}

/// Optional `settings` block of an `mcp.json` (pi `McpConfig.settings`).
#[derive(Clone, Debug, Default, Deserialize)]
struct McpSettings {
    /// `parseSettings:304` keeps this ONLY when it is one of the four known spellings and drops it
    /// otherwise — which is why the deserialiser filters rather than storing the raw string. The
    /// difference is invisible for a single source ([`get_tool_prefix`]'s catch-all and its `None`
    /// arm both answer [`ToolPrefix::Server`]) and load-bearing once [`merge_configs`] folds two:
    /// upstream's `{...base.settings, ...next.settings}` lets a VALID global `toolPrefix` survive a
    /// project file that sets a bogus one, because the bogus one never became a key.
    #[serde(
        default,
        rename = "toolPrefix",
        deserialize_with = "settings_tool_prefix"
    )]
    tool_prefix: Option<String>,
    /// SUBA-124 — pi `parseSettings:309`: `agentPluginPaths` is stored **raw and unvalidated**
    /// (`McpConfig["settings"]` types it `unknown`), because the only consumer,
    /// [`crate::exec::mcp_config_sources::load_agent_plugin_mcp_servers`], does the filtering
    /// itself: a non-array contributes nothing and a non-string member is skipped. Modelling it as
    /// `Option<Vec<String>>` here would make a `["ok", 7]` value contribute NOTHING where upstream
    /// still loads `ok`.
    #[serde(default, rename = "agentPluginPaths")]
    agent_plugin_paths: Option<Value>,
}

/// `parseSettings`' own `toolPrefix` clause (`:304`): one of the four literals, or absent.
fn settings_tool_prefix<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(raw
        .as_str()
        .filter(|value| parse_tool_prefix(value).is_some())
        .map(str::to_string))
}

/// A merged view of every `mcp.json` source (pi `McpConfig`).
#[derive(Clone, Debug, Default)]
struct McpConfig {
    mcp_servers: BTreeMap<String, ServerEntry>,
    imports: Vec<ImportKind>,
    settings: Option<McpSettings>,
}

/// One cached tool descriptor (pi `CachedTool`).
#[derive(Clone, Debug, Default, Deserialize)]
struct CachedTool {
    #[serde(default)]
    name: Option<String>,
}

/// One cached resource descriptor (pi `CachedResource`).
#[derive(Clone, Debug, Default, Deserialize)]
struct CachedResource {
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

/// One server's cached metadata entry (pi `ServerCacheEntry`).
#[derive(Clone, Debug, Default, Deserialize)]
struct ServerCacheEntry {
    #[serde(default, rename = "configHash")]
    config_hash: Option<String>,
    #[serde(default)]
    tools: Option<Vec<CachedTool>>,
    #[serde(default)]
    resources: Option<Vec<CachedResource>>,
    /// Epoch milliseconds. Upstream rejects a falsy or non-numeric value
    /// (`!entry.cachedAt || typeof entry.cachedAt !== "number"`), and so does
    /// [`is_server_cache_valid_with_age`].
    ///
    /// The custom deserialiser is that `typeof` arm made non-destructive: a plain `Option<i64>`
    /// turns `"cachedAt": "1760000000000"` into a serde **error**, which fails
    /// `serde_json::from_str::<MetadataCache>` and costs every other server in the file its cached
    /// tools. Upstream casts the parsed JSON without validating it and rejects only the one bad
    /// entry. Anything that is not a JSON integer becomes `None` here, which this entry — and only
    /// this entry — fails on. (MCP-145; `cyrup_mcp::dirs` and `cyrup_mcp::registration` carry the
    /// same deserialiser over the same bytes.)
    #[serde(default, rename = "cachedAt", deserialize_with = "lenient_epoch_ms")]
    cached_at: Option<i64>,
}

/// `Option<i64>` epoch milliseconds that answers `None` for **any** non-integer instead of failing
/// the parse — see [`ServerCacheEntry::cached_at`].
fn lenient_epoch_ms<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<Value>::deserialize(deserializer)?.and_then(|value| value.as_i64()))
}

/// `cyrup_mcp::config::lenient` for a string field: a wrong-typed value becomes `None` rather than
/// failing the whole [`ServerEntry`]. [`extract_server_map`] drops an entry that fails to
/// deserialize; the writer never drops one for this reason.
fn lenient_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(raw.as_str().map(str::to_string))
}

/// [`lenient_string`] for `string[]`. A non-array, an array with a non-string member, and an
/// explicit `null` are all `None`.
fn lenient_string_list<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<Vec<String>>(raw).ok())
}

/// A `toolPrefix` value parsed **strictly**: an unrecognised value is `None`. The four spellings are
/// `cyrup_mcp::config::ToolPrefix`'s `#[serde(rename_all = "lowercase")]`.
///
/// [`get_tool_prefix`] keeps its catch-all-to-[`ToolPrefix::Server`] behaviour for the *global*
/// settings key, because that is `getServerPrefix`'s final `return` (`types.ts:686`). A
/// **per-server** value must instead fall through to the global, which is what the writer's
/// `lenient` `Option<ToolPrefix>` produces.
fn parse_tool_prefix(value: &str) -> Option<ToolPrefix> {
    match value {
        "server" => Some(ToolPrefix::Server),
        "none" => Some(ToolPrefix::None),
        "short" => Some(ToolPrefix::Short),
        "mcp" => Some(ToolPrefix::Mcp),
        _ => None,
    }
}

/// The whole on-disk metadata cache (pi `MetadataCache`).
#[derive(Clone, Debug, Deserialize)]
struct MetadataCache {
    version: i64,
    servers: BTreeMap<String, ServerCacheEntry>,
}

/// The directory context the resolver reads config/cache from. Factored out of the bare
/// `process.env` reads pi performs inline (`getAgentDir()` / `os.homedir()`) so tests can inject a
/// hermetic layout without mutating real (edition-2024 `unsafe`) process env — mirroring
/// `crate::spawn::depth::resolve_effective_depth_from`'s injectable-lookup pattern.
#[derive(Clone, Debug)]
pub struct McpDirs {
    /// pi `getAgentDir()` — holds `mcp.json` (global pi config) and `mcp-cache.json`.
    pub agent_dir: PathBuf,
    /// pi `GENERIC_GLOBAL_CONFIG_PATH` — `~/.config/mcp/mcp.json`.
    pub generic_global_config_path: PathBuf,
    /// The user home dir, for `~`-expansion of a server's `cwd` and for import-path resolution.
    pub home: PathBuf,
}

impl McpDirs {
    /// Resolve the production directory context from the process environment, reproducing pi's
    /// `getAgentDir()` (`CYRUP_AGENT_DIR`/`CYRUP_CODING_AGENT_DIR` with `~` expansion, else
    /// `<home>/.cyrup/agent`) and `GENERIC_GLOBAL_CONFIG_PATH` (`~/.config/mcp/mcp.json`).
    #[must_use]
    pub fn from_env() -> McpDirs {
        let home = crate::paths::home_dir();
        let agent_dir = crate::paths::resolve_agent_dir(&home);
        let generic_global_config_path = home.join(".config").join("mcp").join("mcp.json");
        McpDirs {
            agent_dir,
            generic_global_config_path,
            home,
        }
    }
}

/// Resolve the concrete, adapter-visible builtin tool names selected by a subagent's `mcp:` direct
/// selectors (pi `resolveMcpDirectToolNames`). `mcp_direct_tools` is the list of `mcp:`-stripped
/// selectors (`<server>` or `<server>/<tool>`); `cwd` is the child's working directory (project
/// `.mcp.json` / `.cyrup/mcp.json` are resolved against it). Any missing/invalid config or cache,
/// or a stale/mismatched cache entry, yields an empty list — never an error (pi returns `[]` from
/// its `try/catch`), so the caller simply omits those names from `--tools`.
#[must_use]
pub fn resolve_mcp_direct_tool_names(mcp_direct_tools: &[String], cwd: &Path) -> Vec<String> {
    resolve_mcp_direct_tool_names_in(mcp_direct_tools, cwd, &McpDirs::from_env())
}

/// The injectable core of [`resolve_mcp_direct_tool_names`] — identical behavior, but reading its
/// config/cache from an explicit [`McpDirs`] instead of the process environment (so tests can be
/// hermetic without `unsafe` env mutation).
#[must_use]
pub fn resolve_mcp_direct_tool_names_in(
    mcp_direct_tools: &[String],
    cwd: &Path,
    dirs: &McpDirs,
) -> Vec<String> {
    if mcp_direct_tools.is_empty() || cyrup_config::env::mcp_files_disabled() {
        return Vec::new();
    }
    // SUBA-145: a malformed `subagents.projectRootResolution` aborts resolution rather than
    // degrading to "nearest" — see [`load_mcp_config`].
    let Ok(config) = load_mcp_config(cwd, dirs) else {
        return Vec::new();
    };
    let Some(cache) = load_metadata_cache(dirs) else {
        return Vec::new();
    };
    let prefix = get_tool_prefix(
        config
            .settings
            .as_ref()
            .and_then(|s| s.tool_prefix.as_deref()),
    );
    resolve_direct_tool_names(&config, &cache, prefix, mcp_direct_tools)
}

fn load_metadata_cache(dirs: &McpDirs) -> Option<MetadataCache> {
    let cache_path = dirs.agent_dir.join("mcp-cache.json");
    let text = std::fs::read_to_string(&cache_path).ok()?;
    let parsed: MetadataCache = serde_json::from_str(&text).ok()?;
    if parsed.version != CACHE_VERSION {
        return None;
    }
    Some(parsed)
}

/// pi `loadMcpConfig` (`mcp-direct-tool-allowlist.ts:243-262`).
///
/// SUBA-145 — the project-scoped sources are anchored on the **configured project root**, not on
/// the raw `cwd`: upstream opens with `const projectRoot = findConfiguredProjectRoot(resolvedCwd)
/// ?? resolvedCwd` (`:243-245`) and hands that, not `cwd`, to `getConfigPaths` (`:265-275`) and
/// `expandImports`. Anchoring on `cwd` meant a child launched in a SUBDIRECTORY of its project
/// missed both project-scoped `mcp.json` sources outright, so every `mcp:` selector naming a
/// project-declared server resolved to nothing.
///
/// # Errors
///
/// [`crate::discovery::find_configured_project_root`]'s
/// [`SubagentError::MalformedSettings`] — a malformed `subagents.projectRootResolution` at a
/// consulted root. Upstream lets `readProjectRootResolution` **throw** out of
/// `findConfiguredProjectRoot` (`agents.ts:869-880`, the
/// `throw new Error(...invalid 'projectRootResolution'...)` arm) and straight through
/// `loadMcpConfig`; it must NOT silently degrade to "nearest", which would hand the child a
/// different project's servers than the one its settings named.
///
/// SUBA-124 — also [`crate::exec::mcp_config_sources`]' `readJson` throw (`:428-441`), from a
/// `settings.json`, `package.json`, `plugin.json` or plugin `mcp.json` that exists and is not valid
/// JSON. Upstream does not catch it either; the caller turns it into an empty allowlist, which is
/// the honest answer when the operator's own declaration cannot be read.
fn load_mcp_config(cwd: &Path, dirs: &McpDirs) -> Result<McpConfig, SubagentError> {
    // pi `findConfiguredProjectRoot(resolvedCwd) ?? resolvedCwd` — the plain arity, matching
    // upstream's own import from `agents/agents.ts`.
    let project_root =
        crate::discovery::find_configured_project_root(cwd)?.unwrap_or_else(|| cwd.to_path_buf());
    let mut config = McpConfig::default();
    for source_path in get_config_paths(&project_root, dirs) {
        let Some(loaded) = read_config(&source_path) else {
            continue;
        };
        config = merge_configs(config, expand_imports(loaded, &project_root, dirs));
    }

    // SUBA-124 — pi `:253-262`, the two sources that are NOT `mcp.json` files. Without them a child
    // granted `mcp:<plugin>__<server>` resolved to nothing at all, silently: the server exists at
    // runtime (`cyrup_mcp::agent_plugin` loads it) and `resolve_direct_tool_names` simply skips a
    // selection naming a server the config does not have.
    let package_servers =
        crate::exec::mcp_config_sources::load_package_mcp_servers(&project_root, dirs)?;
    let plugin_servers = crate::exec::mcp_config_sources::load_agent_plugin_mcp_servers(
        config
            .settings
            .as_ref()
            .and_then(|settings| settings.agent_plugin_paths.as_ref()),
        &project_root,
        dirs,
    )?;
    // `:255-257` — a package server whose normalized name a PLUGIN also claims is dropped outright
    // rather than merged under it, so the plugin's definition cannot be partially shadowed.
    let package_only: BTreeMap<String, ServerEntry> = package_servers
        .into_iter()
        .filter(|(name, _)| !plugin_servers.contains_key(name))
        .collect();
    // `:258-261` — precedence, innermost last: `mcp.json` beats plugin beats package.
    Ok(merge_configs(
        McpConfig {
            mcp_servers: package_only,
            ..McpConfig::default()
        },
        merge_configs(
            McpConfig {
                mcp_servers: plugin_servers,
                ..McpConfig::default()
            },
            config,
        ),
    ))
}

fn get_config_paths(project_root: &Path, dirs: &McpDirs) -> Vec<PathBuf> {
    let pi_global_path = dirs.agent_dir.join("mcp.json");
    let project_path = project_root.join(".mcp.json");
    let project_pi_path = project_root.join(".cyrup").join("mcp.json");
    let mut sources = Vec::new();
    if dirs.generic_global_config_path != pi_global_path {
        sources.push(dirs.generic_global_config_path.clone());
    }
    sources.push(pi_global_path.clone());
    if project_path != pi_global_path {
        sources.push(project_path.clone());
    }
    if project_pi_path != pi_global_path && project_pi_path != project_path {
        sources.push(project_pi_path);
    }
    sources
}

fn read_config(config_path: &Path) -> Option<McpConfig> {
    let text = std::fs::read_to_string(config_path).ok()?;
    let parsed: Value = serde_json::from_str(&text).ok()?;
    Some(validate_config(&parsed))
}

fn validate_config(raw: &Value) -> McpConfig {
    let Some(obj) = raw.as_object() else {
        return McpConfig::default();
    };
    let servers_value = obj
        .get("mcpServers")
        .or_else(|| obj.get("mcp-servers"))
        .cloned()
        .unwrap_or(Value::Null);
    McpConfig {
        mcp_servers: extract_server_map(&servers_value),
        imports: obj
            .get("imports")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().and_then(ImportKind::parse))
                    .collect()
            })
            .unwrap_or_default(),
        settings: obj
            .get("settings")
            .filter(|s| s.is_object())
            .and_then(|s| serde_json::from_value::<McpSettings>(s.clone()).ok()),
    }
}

/// Deserialize a `Record<string, ServerEntry>` leniently: a single malformed server entry is
/// dropped rather than failing the whole map (matching pi's dynamic `as` cast, which never throws
/// on a per-entry shape mismatch).
fn extract_server_map(value: &Value) -> BTreeMap<String, ServerEntry> {
    let Some(map) = value.as_object() else {
        return BTreeMap::new();
    };
    let mut out = BTreeMap::new();
    for (name, def) in map {
        if let Ok(entry) = serde_json::from_value::<ServerEntry>(def.clone()) {
            out.insert(name.clone(), entry);
        }
    }
    out
}

fn merge_configs(base: McpConfig, next: McpConfig) -> McpConfig {
    let mut mcp_servers = base.mcp_servers;
    for (name, entry) in next.mcp_servers {
        mcp_servers.insert(name, entry);
    }
    let mut imports = base.imports;
    for kind in next.imports {
        if !imports.contains(&kind) {
            imports.push(kind);
        }
    }
    // pi `:319` — `settings: next.settings ? { ...base.settings, ...next.settings } : base.settings`.
    // A SPREAD, not a replacement: a later source that sets only `agentPluginPaths` must not erase
    // an earlier source's `toolPrefix`. This used to be `next.settings.or(base.settings)`, which is
    // the same answer only while `McpSettings` has exactly one field — and SUBA-124 gives it a
    // second, whose producer (the project `mcp.json`) is routinely a different file from the global
    // one that sets the prefix.
    let settings = match (base.settings, next.settings) {
        (base, None) => base,
        (None, Some(next)) => Some(next),
        (Some(base), Some(next)) => Some(McpSettings {
            tool_prefix: next.tool_prefix.or(base.tool_prefix),
            agent_plugin_paths: next.agent_plugin_paths.or(base.agent_plugin_paths),
        }),
    };
    McpConfig {
        mcp_servers,
        imports,
        settings,
    }
}

/// pi `expandImports(loaded, projectRoot)` — SUBA-145: the anchor a relative import (`vscode`'s
/// `.vscode/mcp.json`) resolves against is the configured project root, not the raw cwd.
fn expand_imports(config: McpConfig, project_root: &Path, dirs: &McpDirs) -> McpConfig {
    if config.imports.is_empty() {
        return config;
    }
    let mut imported_servers: BTreeMap<String, ServerEntry> = BTreeMap::new();
    for import_kind in &config.imports {
        let Some(import_path) = resolve_import_path(*import_kind, project_root, &dirs.home) else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(&import_path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        for (name, definition) in extract_import_servers(&parsed, *import_kind) {
            imported_servers.entry(name).or_insert(definition);
        }
    }
    // Project/global servers win over imported ones of the same name (pi spreads
    // `...importedServers` first, then `...config.mcpServers`).
    let mut mcp_servers = imported_servers;
    for (name, entry) in config.mcp_servers {
        mcp_servers.insert(name, entry);
    }
    McpConfig {
        mcp_servers,
        imports: config.imports,
        settings: config.settings,
    }
}

fn resolve_import_path(import_kind: ImportKind, cwd: &Path, home: &Path) -> Option<PathBuf> {
    import_kind
        .candidate_paths(cwd, home)
        .into_iter()
        .find(|candidate| candidate.exists())
}

fn extract_import_servers(config: &Value, kind: ImportKind) -> BTreeMap<String, ServerEntry> {
    let Some(obj) = config.as_object() else {
        return BTreeMap::new();
    };
    let servers = if kind.allows_hyphen_key() {
        obj.get("mcpServers").or_else(|| obj.get("mcp-servers"))
    } else {
        obj.get("mcpServers")
    };
    servers.map(extract_server_map).unwrap_or_default()
}

fn resolve_direct_tool_names(
    config: &McpConfig,
    cache: &MetadataCache,
    prefix: ToolPrefix,
    env_override: &[String],
) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();
    let (selected_servers, selected_tools) = parse_selections(env_override);

    for (server_name, definition) in &config.mcp_servers {
        let Some(server_cache) = cache.servers.get(server_name) else {
            continue;
        };
        if !is_server_cache_valid(server_cache, definition) {
            continue;
        }

        // `true` selects the whole server; `Some(set)` selects only named tools; `None` skips it.
        let whole_server = selected_servers.contains(server_name);
        let tool_filter = selected_tools.get(server_name);
        if !whole_server && tool_filter.is_none() {
            continue;
        }

        // `direct-tools.ts:153-174` — the effective prefix is per-server (`resolveToolPrefix`), and
        // the cross-server disambiguation index is built lazily, only for a server that actually
        // carries filters. `build_candidate_index` takes the **global** prefix and resolves each
        // server's own effective prefix internally.
        let effective_prefix = effective_tool_prefix(definition, prefix);
        let mut index =
            has_tool_filters(definition).then(|| build_candidate_index(config, cache, prefix));
        let include = definition.include_tools.as_deref();
        let exclude = definition.exclude_tools.as_deref();

        for tool in server_cache.tools.iter().flatten() {
            let Some(tool_name) = tool.name.as_deref().filter(|n| !n.is_empty()) else {
                continue;
            };
            if !whole_server && !tool_filter.map(|f| f.contains(tool_name)).unwrap_or(false) {
                continue;
            }
            if !is_tool_allowed(
                tool_name,
                server_name,
                effective_prefix,
                include,
                exclude,
                index.as_mut(),
            ) {
                continue;
            }
            let prefixed = format_tool_name(tool_name, server_name, effective_prefix);
            if is_builtin_name(&prefixed) || seen_names.contains(&prefixed) {
                continue;
            }
            seen_names.insert(prefixed.clone());
            names.push(prefixed);
        }

        if definition.expose_resources == Some(false) {
            continue;
        }
        for resource in server_cache.resources.iter().flatten() {
            let (Some(name), Some(uri)) = (
                resource.name.as_deref().filter(|n| !n.is_empty()),
                resource.uri.as_deref().filter(|u| !u.is_empty()),
            ) else {
                continue;
            };
            let _ = uri; // presence-checked above, exactly as pi requires a non-empty uri
            // `read_`, not `get_` (MCP-146). Upstream builds
            // `` `read_${resourceNameToToolName(resource.name)}` `` at BOTH resource sites of
            // `tool-metadata.ts` (`:46` in the collision-candidate scan, `:119` in the emission
            // loop), and `cyrup_mcp::registration` registers exactly that name. A `get_`-prefixed
            // name matches no registered tool and no `excludeTools` entry a user would ever write —
            // and supporting both is not an option, because the child's `--tools` allowlist is an
            // exact string match and two names would then denote one tool.
            let base_name = format!("read_{}", resource_name_to_tool_name(name));
            if !whole_server && !tool_filter.map(|f| f.contains(&base_name)).unwrap_or(false) {
                continue;
            }
            if !is_tool_allowed(
                &base_name,
                server_name,
                effective_prefix,
                include,
                exclude,
                index.as_mut(),
            ) {
                continue;
            }
            let prefixed = format_tool_name(&base_name, server_name, effective_prefix);
            if is_builtin_name(&prefixed) || seen_names.contains(&prefixed) {
                continue;
            }
            seen_names.insert(prefixed.clone());
            names.push(prefixed);
        }
    }

    names
}

fn is_builtin_name(name: &str) -> bool {
    BUILTIN_TOOL_NAMES.contains(&name)
}

/// Parse the `mcp:` selectors into whole-server selections and per-server named-tool selections
/// (pi `parseSelections`). Mirrors JS `item.split("/", 2)` (which discards a third segment).
fn parse_selections(selections: &[String]) -> (HashSet<String>, HashMap<String, HashSet<String>>) {
    let mut servers: HashSet<String> = HashSet::new();
    let mut tools: HashMap<String, HashSet<String>> = HashMap::new();
    for raw in selections {
        let item = raw.trim_end_matches('/');
        if item.contains('/') {
            let mut parts = item.split('/');
            let server = parts.next().unwrap_or("");
            let tool = parts.next().unwrap_or("");
            if !server.is_empty() && !tool.is_empty() {
                tools
                    .entry(server.to_string())
                    .or_default()
                    .insert(tool.to_string());
            } else if !server.is_empty() {
                servers.insert(server.to_string());
            }
        } else if !item.is_empty() {
            servers.insert(item.to_string());
        }
    }
    (servers, tools)
}

/// `isServerCacheValid(entry, definition)` (`metadata-cache.ts:187`) at the parameter's default
/// [`DEFAULT_MAX_AGE_MS`] — the arity every call site here uses.
fn is_server_cache_valid(entry: &ServerCacheEntry, definition: &ServerEntry) -> bool {
    is_server_cache_valid_with_age(entry, definition, DEFAULT_MAX_AGE_MS)
}

/// `isServerCacheValid` with upstream's third parameter, and with its **throw-to-false** rule
/// (MCP-145).
///
/// ```text
/// let configHash; try { configHash = computeServerHash(definition) } catch { return false }
/// if (!entry || entry.configHash !== configHash) return false;
/// if (!entry.cachedAt || typeof entry.cachedAt !== "number") return false;
/// if (maxAgeMs > 0 && Date.now() - entry.cachedAt > maxAgeMs) return false;
/// return true;
/// ```
///
/// Four rejections, in upstream's order:
///
/// 1. **The hash throws.** `computeServerHash` runs inside a `try`, and *any* throw means invalid.
///    [`compute_mcp_server_hash`] now has that error channel — `resolveServerUrl` rejects a URL
///    naming an unset variable or one that no longer parses after interpolation, and
///    `interpolateEnvRecord` rejects a non-string `env`/`headers` value. Until MCP-145 this
///    function had no such arm at all, because the hash could not fail: a
///    `url: "https://x/${MISSING}"` server therefore hashed its *raw* text, and if a cache entry
///    for it existed the subagent registered direct tools for a server no call could ever reach.
/// 2. A `configHash` mismatch — absent counts as a mismatch.
/// 3. A **falsy or non-numeric** `cachedAt`. `!entry.cachedAt` rejects `0` as well as absent (this
///    accepted `0`), and the `typeof` test rejects a JSON string, which
///    [`ServerCacheEntry::cached_at`]'s deserialiser turns into `None`.
/// 4. An age over `max_age_ms`, checked **only when that limit is positive** — `0` disables the age
///    check entirely, and since `2632013` (#787) `0` is the **default** every caller passes
///    (MCP-595). This module had no parameter at all and treated the seven-day constant as a hard
///    floor.
fn is_server_cache_valid_with_age(
    entry: &ServerCacheEntry,
    definition: &ServerEntry,
    max_age_ms: i64,
) -> bool {
    // The `catch { return false }`. This is the whole of MCP-145: a definition whose identity
    // cannot be computed is never cache-valid, and it is never an error the caller sees.
    let Ok(config_hash) = compute_mcp_server_hash(definition) else {
        return false;
    };
    if entry.config_hash.as_deref() != Some(config_hash.as_str()) {
        return false;
    }
    // `!entry.cachedAt` is a falsy test on a number, so `0` is rejected alongside absent.
    let Some(cached_at) = entry.cached_at.filter(|ms| *ms != 0) else {
        return false;
    };
    max_age_ms <= 0 || crate::time::now_epoch_millis().saturating_sub(cached_at) <= max_age_ms
}

/// The config-identity **pre-image** for a server definition — the exact byte sequence
/// [`compute_mcp_server_hash`] digests, and the shared contract with the cache writer's
/// `cyrup_mcp::dirs::server_identity_pre_image` (upstream `computeServerHash`,
/// `metadata-cache.ts:82` @ v2.26.1).
///
/// # Fifteen keys, and the list is the specification (MCP-141)
///
/// This function built **eleven**: `protocolVersion`, `includeTools` and `requestHeadersCommand`
/// were missing, so editing any of them left a stale tool list looking valid — and, far worse, the
/// eleven-key pre-image is one the writer never produces, so no `cyrup-mcp`-written cache entry
/// could validate here at all.
///
/// The fifteenth is `socket: resolveConfigPath(definition.socket)` (`metadata-cache.ts:89`), and it
/// is emitted **`undefined` unconditionally**. `stableStringify` walks `Object.keys()`, which
/// includes keys holding `undefined`, so upstream writes `"socket":undefined` for every definition
/// — one that never mentions a socket included. Both Rust pre-images used to drop the key, which
/// made every cyrup digest differ from pi's by exactly that member, for every server, forever; the
/// standing note in 13c-mcp-servers.md:1753 ("Keep `socket` … in the pre-image despite Cut 3") is
/// what this now satisfies. There is nothing to read: `socket` is Cut 3, neither
/// `cyrup_mcp::config::ServerEntry` nor [`ServerEntry`] has the field, and
/// `cyrup_mcp::config::to_server_entries` rejects any entry that configures one — so
/// `resolveConfigPath(definition.socket)` can only ever be `resolveConfigPath(undefined)`, which is
/// `undefined`.
///
/// # Five of the fifteen are hashed in their *resolved* form
///
/// `env` and `headers` (`interpolateEnvRecord`), `cwd` (`resolveConfigPath`), `url`
/// (`resolveServerUrl` — MCP-141's fourth gap: this took `definition.url` **raw**) and `bearerToken`
/// (`resolveBearerToken`). The digest has to change when `$API_HOST` changes even though the config
/// text did not; that is the entire point of hashing the resolved form.
///
/// Returned separately from the digest for the reason the writer returns it separately: a hash
/// mismatch tells you nothing about *which* field disagreed, and the conformance tests below assert
/// the bytes.
pub fn server_identity_pre_image(definition: &ServerEntry) -> Result<String, IdentityError> {
    server_identity_pre_image_with(
        definition,
        &|name| std::env::var(name).ok(),
        &crate::paths::home_dir(),
    )
}

/// [`server_identity_pre_image`] against an injected environment and home directory.
///
/// The production arity above reads `std::env` and [`crate::paths::home_dir`]; this one exists because edition
/// 2024 makes `std::env::set_var` `unsafe` (so a test cannot pin `$API_HOST` and put it back) and
/// because the cross-crate conformance tests must drive **both** implementations from one table —
/// `cyrup_mcp::dirs::ResolvedIdentity::resolve` takes the same two seams for the same reason.
pub fn server_identity_pre_image_with(
    definition: &ServerEntry,
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> Result<String, IdentityError> {
    // `const isStdio = !!definition.command` and
    // `const literalEnv = isBuiltInAgentPlugin(definition, "env") || (isStdio && definition.literalEnv === true)`
    // (`metadata-cache.ts:113-114` @ v5.0.0). Neither this reader nor `cyrup_mcp` carries upstream's
    // per-field built-in-plugin `Symbol` — `cyrup_mcp::agent_plugin` sets `literalEnv: true` on the
    // stdio entry it builds instead, and only on a stdio one — so the second disjunct subsumes the
    // first for every entry either crate can produce. `cyrup_mcp::dirs::identity_literal_env` is
    // the writer's copy of this line and the two MUST stay identical.
    let is_stdio = definition.command.is_some();
    let literal_env = is_stdio && definition.literal_env == Some(true);
    let mut members = vec![
        (
            "command".to_string(),
            opt_string(definition.command.as_deref()),
        ),
        (
            "args".to_string(),
            opt_string_list(definition.args.as_ref()),
        ),
        (
            "env".to_string(),
            if literal_env {
                // The literal arm hands `definition.env` straight to `stableStringify`: no
                // interpolation, no `!`-secret grammar, and — because `interpolateEnvRecord` never
                // runs — no TypeError to inherit, so `{"A":1}` hashes as `{"A":1}` rather than
                // making the entry un-hashable.
                HashValue::from_optional_json(
                    definition
                        .env
                        .clone()
                        .map(|members| Value::Object(members.into_iter().collect())),
                )
            } else {
                interpolate_env_record(definition.env.as_ref(), env)?
            },
        ),
        (
            "cwd".to_string(),
            opt_string(resolve_config_path(definition.cwd.as_deref(), home, env).as_deref()),
        ),
        // `socket: resolveConfigPath(definition.socket)` (`metadata-cache.ts:89`) — always
        // `undefined`, and the KEY is what matters: `stableStringify` emits a key whose value is
        // `undefined` rather than dropping it, so omitting it moved every digest off upstream's.
        ("socket".to_string(), HashValue::Undefined),
        (
            "url".to_string(),
            opt_string(resolve_server_url(definition.url.as_deref(), env)?.as_deref()),
        ),
        (
            "headers".to_string(),
            interpolate_env_record(definition.headers.as_ref(), env)?,
        ),
        (
            "requestHeadersCommand".to_string(),
            request_headers_command_value(definition.request_headers_command.as_ref(), env)?,
        ),
        (
            "auth".to_string(),
            HashValue::from_optional_json(definition.auth.clone()),
        ),
        (
            "protocolVersion".to_string(),
            HashValue::from_optional_json(definition.protocol_version.clone()),
        ),
        (
            "bearerToken".to_string(),
            opt_string(resolve_bearer_token(definition, env).as_deref()),
        ),
        (
            "bearerTokenEnv".to_string(),
            opt_string(definition.bearer_token_env.as_deref()),
        ),
        (
            "exposeResources".to_string(),
            definition
                .expose_resources
                .map_or(HashValue::Undefined, HashValue::Bool),
        ),
        (
            "includeTools".to_string(),
            opt_string_list(definition.include_tools.as_ref()),
        ),
        (
            "excludeTools".to_string(),
            opt_string_list(definition.exclude_tools.as_ref()),
        ),
    ];
    // `...(isStdio ? { inheritEnv: definition.inheritEnv !== false, literalEnv } : {})`
    // (`metadata-cache.ts:120`). Spread, not assigned: for a definition with no `command` the two
    // keys are absent from the object entirely and contribute no token at all — which is why an
    // HTTP entry's digest is unmoved by this change.
    if is_stdio {
        members.push((
            "inheritEnv".to_string(),
            HashValue::Bool(definition.inherit_env != Some(false)),
        ));
        members.push(("literalEnv".to_string(), HashValue::Bool(literal_env)));
    }
    Ok(stable_stringify(&HashValue::Object(members)))
}

/// One of `computeServerHash`'s `throw`s, carrying upstream's own message.
///
/// Every producer is a resolver upstream lets throw out of the identity literal, and every consumer
/// is [`is_server_cache_valid_with_age`]'s `catch`, which answers `false`. It is a distinct type
/// rather than a `String` so a caller cannot accidentally render it as a user-facing failure: there
/// is no path in this module on which an unhashable server is an *error* — it is simply a server
/// with no usable cache entry, exactly as upstream treats it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityError(pub String);

impl std::fmt::Display for IdentityError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Compute the stable config-identity hash for a server definition (pi `computeMcpServerHash`, and
/// the twin of `cyrup_mcp::dirs::compute_server_hash`): SHA-256 over
/// [`server_identity_pre_image`], hex-encoded. Exported so a cache writer (and this crate's tests)
/// stamp the SAME `configHash` the resolver validates.
pub fn compute_mcp_server_hash(definition: &ServerEntry) -> Result<String, IdentityError> {
    Ok(hex_sha256(&server_identity_pre_image(definition)?))
}

/// [`compute_mcp_server_hash`] against an injected environment and home — see
/// [`server_identity_pre_image_with`].
pub fn compute_mcp_server_hash_with(
    definition: &ServerEntry,
    env: &dyn Fn(&str) -> Option<String>,
    home: &Path,
) -> Result<String, IdentityError> {
    Ok(hex_sha256(&server_identity_pre_image_with(
        definition, env, home,
    )?))
}

/// `createHash("sha256").update(preImage).digest("hex")`.
pub(crate) fn hex_sha256(pre_image: &str) -> String {
    use std::fmt::Write as _;
    let mut hasher = Sha256::new();
    hasher.update(pre_image.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        // Writing to a `String` is infallible; the result is discarded rather than unwrapped.
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// `undefined` for an absent field, a JSON string otherwise (`cyrup_mcp::dirs::opt_string`).
fn opt_string(value: Option<&str>) -> HashValue {
    value.map_or(HashValue::Undefined, |s| HashValue::String(s.to_string()))
}

/// `undefined` for absent, an array of JSON strings otherwise. An **empty** array is not absent:
/// `excludeTools: []` hashes differently from an omitted `excludeTools`.
fn opt_string_list(value: Option<&Vec<String>>) -> HashValue {
    value.map_or(HashValue::Undefined, |items| {
        HashValue::Array(items.iter().map(|s| HashValue::String(s.clone())).collect())
    })
}

/// The `requestHeadersCommand` identity key (`metadata-cache.ts:94-101`): `undefined` when the field is absent,
/// otherwise the four-key nested object with `command`, every `args` element and every `env` value
/// interpolated and `timeoutMs` copied through. Interpolated for the same reason `headers` is — the
/// digest must change when `$MCP_SIGNER_ACTOR` changes even though the config text did not, which is
/// what upstream's `"hashes the effective per-request header command"` test asserts
/// (`__tests__/direct-tools.test.ts:357-379`).
///
/// Note the nested object is emitted **whole** whenever the field is present: each absent member
/// renders as `undefined` inside it, and [`stable_stringify`] sorts its four keys just as it sorts
/// the outer ones.
fn request_headers_command_value(
    value: Option<&RequestHeadersCommand>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<HashValue, IdentityError> {
    let Some(command) = value else {
        return Ok(HashValue::Undefined);
    };
    Ok(HashValue::Object(vec![
        (
            "command".to_string(),
            command
                .command
                .as_deref()
                .map_or(HashValue::Undefined, |c| {
                    HashValue::String(interpolate_env_vars(c, env))
                }),
        ),
        (
            "args".to_string(),
            command.args.as_ref().map_or(HashValue::Undefined, |args| {
                HashValue::Array(
                    args.iter()
                        .map(|a| HashValue::String(interpolate_env_vars(a, env)))
                        .collect(),
                )
            }),
        ),
        // `interpolateEnvRecord`, so a non-string value throws here too — the nested `env` is not a
        // laxer map than the outer one.
        (
            "env".to_string(),
            interpolate_env_record(command.env.as_ref(), env)?,
        ),
        (
            "timeoutMs".to_string(),
            command
                .timeout_ms
                .map_or(HashValue::Undefined, HashValue::Number),
        ),
    ]))
}

/// `resolveServerUrl(definition)` (`utils.ts:167`) — interpolate, validate, **or throw** (MCP-145).
///
/// Wave 1 landed the value half only: an absent `url` stayed absent and a present one was
/// interpolated, so the digest tracked `$API_HOST` (MCP-141's fourth gap). The error channel was
/// deliberately omitted then, on the argument that a definition the *writer* cannot hash never gets
/// a cache entry, so the worst this reader could do was compute a digest matching nothing. That
/// argument does not hold: a cache entry can also come from a co-installed `pi-mcp-adapter`, or
/// from cyrup itself *before* the variable was unset, and in either case this reader would validate
/// it against a raw-text digest and register direct tools for a server no call can reach — exactly
/// what upstream's `try`/`catch` exists to prevent. MCP-145 is the catcher; this is what it catches.
///
/// Three arms:
///
/// * absent ⇒ `Ok(None)` (upstream's `definition.url == null`, which is `null` *and* `undefined`);
/// * any placeholder naming an **unset** variable ⇒
///   `Missing environment variable{s} in MCP server URL: {names}`, singular/plural on the count,
///   names in first-occurrence order;
/// * a resolved string `new URL()` rejects ⇒
///   `Invalid MCP server URL after environment interpolation: {resolved}`.
///
/// Upstream's fourth arm, `MCP server URL must be a string`, is absorbed by the type system:
/// [`ServerEntry::url`] is `Option<String>`, so a non-string `url` is dropped by serde before it
/// reaches here. All three message forms were produced by **running `utils.ts` on node 22** at tag
/// `v2.26.1` (`fafae21`), not transcribed.
///
/// `url::Url::parse` is the WHATWG parser `new URL()` is; measured against node on the cases that
/// matter, both accept `unix:///tmp/s.sock`, `x:y` and `mailto:a@b` and both reject `//x/y` and
/// `/abs/path`.
fn resolve_server_url(
    url: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, IdentityError> {
    let Some(url) = url else {
        return Ok(None);
    };
    let missing = missing_env_vars(url, env);
    if !missing.is_empty() {
        let plural = if missing.len() == 1 { "" } else { "s" };
        return Err(IdentityError(format!(
            "Missing environment variable{plural} in MCP server URL: {}",
            missing.join(", ")
        )));
    }
    let resolved = interpolate_env_vars(url, env);
    if url::Url::parse(&resolved).is_err() {
        return Err(IdentityError(format!(
            "Invalid MCP server URL after environment interpolation: {resolved}"
        )));
    }
    Ok(Some(resolved))
}

/// `getMissingEnvVars(value)` (`utils.ts:83`) — every placeholder name whose variable is unset, in
/// first-occurrence order, deduplicated.
///
/// **One scan over the three alternatives, not three chained passes.** That asymmetry with
/// [`interpolate_env_vars`] is upstream's: this function *scans* where the interpolator
/// *substitutes*, so it must never see a later pass's output. The scanner is written on top of
/// [`expand_pattern`]'s own name grammar so the two cannot disagree about what a name is — a
/// second, hand-rolled parser here is precisely how `{env:NAME}` came to be missing from one and
/// not the other.
///
/// `undefined`-vs-empty matters: upstream tests `process.env[name] === undefined`, so a variable set
/// to the empty string counts as **present** and is not reported.
///
/// The scan is one left-to-right pass that tries the three alternatives **in order at each start
/// position** and skips one character when none matches — which is what a regex alternation does,
/// and it is why this is not three [`expand_pattern`] passes: three passes would report every
/// `${…}` name before every `{env:…}` name, and upstream joins the names in the order it *found*
/// them, so `https://x/{env:B}/${A}` must say `B, A` and not `A, B`.
fn missing_env_vars(value: &str, env: &dyn Fn(&str) -> Option<String>) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    let mut rest = value;
    while !rest.is_empty() {
        if let Some((name, consumed)) = match_placeholder(rest) {
            if env(name).is_none() && !missing.iter().any(|seen| seen == name) {
                missing.push(name.to_string());
            }
            rest = rest.get(consumed..).unwrap_or("");
        } else {
            let step = rest.chars().next().map_or(1, char::len_utf8);
            rest = rest.get(step..).unwrap_or("");
        }
    }
    missing
}

/// The three alternatives of `getMissingEnvVars`'s regex, tried in source order at one position:
/// `${NAME}`, `$env:NAME`, `{env:NAME}`. Returns the captured name and the byte length consumed.
///
/// `\w+` is greedy but must be followed by the closing delimiter, and `\w` never matches `}` — so
/// "the maximal run of name characters, then the delimiter" is the same language as "everything up
/// to the first `}`, all of it name characters".
fn match_placeholder(rest: &str) -> Option<(&str, usize)> {
    for (open, close) in [("${", true), ("$env:", false), ("{env:", true)] {
        let Some(after) = rest.strip_prefix(open) else {
            continue;
        };
        let name_len = after
            .find(|c: char| !is_word_char(c))
            .unwrap_or(after.len());
        if name_len == 0 {
            continue;
        }
        if close && after.get(name_len..name_len + 1) != Some("}") {
            continue;
        }
        let name = after.get(..name_len)?;
        return Some((name, open.len() + name_len + usize::from(close)));
    }
    None
}

/// `settings.toolPrefix` → the prefixing mode. Upstream's `validateConfig` never validates this key
/// (it is a bare cast), so an unrecognised value falls through to the `"server"` default exactly as
/// `getServerPrefix`'s final `return` does — but `"mcp"` is a real mode (`types.ts:460`), and
/// folding it into [`ToolPrefix::Server`] renamed every tool of a `toolPrefix: "mcp"` config
/// (MCP-370).
fn get_tool_prefix(value: Option<&str>) -> ToolPrefix {
    match value {
        Some("none") => ToolPrefix::None,
        Some("short") => ToolPrefix::Short,
        Some("mcp") => ToolPrefix::Mcp,
        _ => ToolPrefix::Server,
    }
}

/// Port of `sanitizeServerPrefix` (`types.ts:668`) — the twin of
/// `cyrup_mcp::registration::sanitize_server_prefix`. `[A-Za-z0-9_-]` survives verbatim; every other
/// code point becomes `_<lowercase hex code point>_`. Iteration is by `char` because upstream's is by
/// `Array.from`, i.e. by code point.
///
/// **MCP-370.** This module folded `-` into `_` instead, so `chrome-devtools` produced the prefix
/// `chrome_devtools` while `cyrup_mcp::registration` registers `chrome-devtools`: every `mcp:`
/// selector naming a hyphenated server (which is most of them) expanded to names the child's tool
/// registry never had, and the subagent silently started with no MCP tools at all. Folding also
/// **collides** two distinct servers (`a-b` and `a_b`) onto one prefix, which the escape form does
/// not.
///
/// `preserve_provider_valid = true` (every naming call site) keeps `-`; `false` is the **legacy**
/// grammar, which escapes it — `github-mcp` becomes `github_2d_mcp`. The legacy form exists only to
/// build the alias candidates of [`tool_name_candidates`] (`getToolNameCandidates`,
/// `types.ts:777`).
fn sanitize_server_prefix(server_name: &str, preserve_provider_valid: bool) -> String {
    let mut out = String::with_capacity(server_name.len());
    for ch in server_name.chars() {
        let valid = if preserve_provider_valid {
            ch.is_ascii_alphanumeric() || ch == '_' || ch == '-'
        } else {
            ch.is_ascii_alphanumeric()
        };
        if valid {
            out.push(ch);
        } else {
            out.push('_');
            out.push_str(&format!("{:x}", ch as u32));
            out.push('_');
        }
    }
    out
}

/// `getLegacyServerPrefix` (`types.ts:764`) — the same four modes over the pre-`-`/`_` grammar, and
/// the twin of `cyrup_mcp::registration`'s private `legacy_server_prefix`.
fn legacy_server_prefix(server_name: &str, mode: ToolPrefix) -> String {
    match mode {
        ToolPrefix::None => String::new(),
        ToolPrefix::Short => {
            let short = sanitize_server_prefix(strip_mcp_suffix(server_name), false);
            if short.is_empty() {
                "mcp".to_string()
            } else {
                short
            }
        }
        ToolPrefix::Mcp => format!("mcp__{}", sanitize_server_prefix(server_name, false)),
        ToolPrefix::Server => sanitize_server_prefix(server_name, false),
    }
}

/// `formatLegacyToolName` (`types.ts:771`) — here the tool name loses **hyphens as well as dots**,
/// which is the one place the two grammars differ on the tool half of the name.
fn format_legacy_tool_name(tool_name: &str, server_name: &str, prefix: ToolPrefix) -> String {
    let server_prefix = legacy_server_prefix(server_name, prefix);
    let sanitized: String = tool_name
        .chars()
        .map(|c| if c == '.' || c == '-' { '_' } else { c })
        .collect();
    if server_prefix.is_empty() {
        sanitized
    } else {
        format!("{server_prefix}_{sanitized}")
    }
}

/// Port of `getServerPrefix` (`types.ts:675`), and the twin of
/// `cyrup_mcp::registration::server_prefix`.
fn get_server_prefix(server_name: &str, mode: ToolPrefix) -> String {
    match mode {
        ToolPrefix::None => String::new(),
        ToolPrefix::Short => {
            let short = sanitize_server_prefix(strip_mcp_suffix(server_name), true);
            if short.is_empty() {
                "mcp".to_string()
            } else {
                short
            }
        }
        // `mcp__<server>_<tool>` — one underscore between server and tool. The double-underscore
        // form belongs to prompt slash commands (`formatPromptCommandName`), not to tool names.
        ToolPrefix::Mcp => format!("mcp__{}", sanitize_server_prefix(server_name, true)),
        ToolPrefix::Server => sanitize_server_prefix(server_name, true),
    }
}

/// Port of pi's `serverName.replace(/-?mcp$/i, "")`: strip a trailing case-insensitive `mcp`, plus
/// one optional preceding `-`.
fn strip_mcp_suffix(server_name: &str) -> &str {
    let lower = server_name.to_ascii_lowercase();
    let trimmed = lower
        .strip_suffix("mcp")
        .map(|p| p.strip_suffix('-').unwrap_or(p));
    match trimmed {
        Some(prefix) => server_name.get(..prefix.len()).unwrap_or(server_name),
        None => server_name,
    }
}

/// Port of `formatToolName` (`types.ts:692`), and the twin of
/// `cyrup_mcp::registration::format_tool_name`: the server prefix, an underscore, and the tool name
/// with **dots** replaced by underscores.
///
/// Dots only — a hyphen inside the *tool* name survives, which is exactly why upstream's legacy
/// candidate set exists. This module dropped the `.` → `_` substitution along with the server-prefix
/// grammar (MCP-370): a server-side tool named `fs.read` resolved to `<server>_fs.read` here while
/// the adapter registers `<server>_fs_read`.
fn format_tool_name(tool_name: &str, server_name: &str, prefix: ToolPrefix) -> String {
    let server_prefix = get_server_prefix(server_name, prefix);
    let sanitized = tool_name.replace('.', "_");
    if server_prefix.is_empty() {
        sanitized
    } else {
        format!("{server_prefix}_{sanitized}")
    }
}

/// `isGlob` (`types.ts:836`), the twin of `cyrup_mcp::registration`'s private `is_glob`.
fn is_glob(pattern: &str) -> bool {
    pattern.contains('*') || pattern.contains('?')
}

/// `globToRegExp(pattern).test(candidate)` (`types.ts:804-807`) with no regex engine — this crate
/// has no `regex` dependency and does not acquire one for a two-metacharacter grammar. Upstream
/// escapes `. + ^ $ { } ( ) | [ ] \`, maps `*` → `.*` and `?` → `.`, and anchors with `^…$`; every
/// other character is literal.
///
/// `^…$` is not line-anchored and `.` matches no newline, so a `\n` in the candidate must be met by
/// a literal `\n` in the pattern: matching line-for-line is exact, and lets [`glob_line_matches`]
/// ignore newlines entirely.
///
/// The writer answers `None` — "matches nothing" — when `Regex::new` rejects the pattern or it
/// exceeds the compiled-size ceiling. With this escape set the produced pattern is always
/// syntactically valid, so the only case that reaches the writer's `None` is that ceiling; this
/// matcher compiles nothing and so has no such failure mode.
fn glob_matches(pattern: &str, candidate: &str) -> bool {
    let mut candidate_lines = candidate.split('\n');
    for pattern_line in pattern.split('\n') {
        let Some(candidate_line) = candidate_lines.next() else {
            return false;
        };
        if !glob_line_matches(pattern_line, candidate_line) {
            return false;
        }
    }
    candidate_lines.next().is_none()
}

/// Anchored `*`/`?` glob match over newline-free inputs, in the segment-split shape of
/// [`crate::exec::model_scope`]'s own `globToRegExp` port, widened for `?`.
///
/// With newlines gone each `*`-separated segment has a **fixed** character length (`?` consumes
/// exactly one), so a leftmost-first scan of each interior segment is optimal and the match cannot
/// backtrack-fail.
fn glob_line_matches(pattern: &str, text: &str) -> bool {
    let mut segments = pattern.split('*');
    // `split` on a non-empty separator always yields at least one element, so this arm is
    // unreachable in practice; it keeps the function panic-free without an `expect`.
    let Some(first) = segments.next() else {
        return text.is_empty();
    };
    let Some(mut rest) = match_segment(text, first) else {
        return false;
    };
    let tail: Vec<&str> = segments.collect();
    let Some((last, middle)) = tail.split_last() else {
        // No `*` at all: the single literal segment had to consume the whole text.
        return rest.is_empty();
    };
    for segment in middle {
        let Some(next) = find_segment(rest, segment) else {
            return false;
        };
        rest = next;
    }
    match_segment_at_end(rest, last)
}

/// Match `segment` — literals plus `?`, never `*` and never `\n` — against the front of `text`,
/// answering the unconsumed tail. `?` is regex `.`, so it consumes exactly one character.
fn match_segment<'a>(text: &'a str, segment: &str) -> Option<&'a str> {
    let mut rest = text;
    for pattern_char in segment.chars() {
        let mut chars = rest.chars();
        let text_char = chars.next()?;
        if pattern_char != '?' && pattern_char != text_char {
            return None;
        }
        rest = chars.as_str();
    }
    Some(rest)
}

/// The leftmost position at which `segment` matches, answering the tail after it. An empty segment
/// (from `**`, or a `*` at either end) is vacuously satisfied where it stands.
fn find_segment<'a>(text: &'a str, segment: &str) -> Option<&'a str> {
    let mut cursor = text;
    loop {
        if let Some(rest) = match_segment(cursor, segment) {
            return Some(rest);
        }
        let mut chars = cursor.chars();
        chars.next()?;
        cursor = chars.as_str();
    }
}

/// `segment` must end exactly at the end of `text` (the `$` anchor) without reaching back into what
/// the interior segments already consumed — taking it from the remainder gives that for free.
fn match_segment_at_end(text: &str, segment: &str) -> bool {
    let Some(skip) = text.chars().count().checked_sub(segment.chars().count()) else {
        return false;
    };
    let mut chars = text.chars();
    for _ in 0..skip {
        if chars.next().is_none() {
            return false;
        }
    }
    match_segment(chars.as_str(), segment).is_some_and(str::is_empty)
}

/// `getToolNameCandidates` (`types.ts:777`) — the twin of
/// `cyrup_mcp::registration::tool_name_candidates`. Every name a user might plausibly have written
/// in an `includeTools` / `excludeTools` entry: 5 expressions for the current grammar, **13** more
/// for the legacy one. Heavy overlap makes the resulting set far smaller than 18.
///
/// A [`HashSet`], not the writer's `IndexSet`: the writer's order is read by one caller of its own
/// (`is_tool_call_approval_required`'s legacy arm takes the *first* current candidate that is not
/// the tool's original name), and this module has no such consumer — every read here is a
/// membership or an "any matches" question.
fn tool_name_candidates(
    tool_name: &str,
    server_name: &str,
    prefix: ToolPrefix,
    include_legacy: bool,
) -> HashSet<String> {
    const MODES: [ToolPrefix; 3] = [ToolPrefix::Server, ToolPrefix::Short, ToolPrefix::Mcp];
    let mut out = HashSet::new();
    out.insert(tool_name.to_string());
    out.insert(format_tool_name(tool_name, server_name, prefix));
    for mode in MODES {
        out.insert(format_tool_name(tool_name, server_name, mode));
    }
    if !include_legacy {
        return out;
    }
    // `types.ts` group 1: the `-` → `_` tool name under every prefix.
    let legacy_tool_name = tool_name.replace('-', "_");
    out.insert(legacy_tool_name.clone());
    out.insert(format_tool_name(&legacy_tool_name, server_name, prefix));
    for mode in MODES {
        out.insert(format_tool_name(&legacy_tool_name, server_name, mode));
    }
    // `types.ts` group 2: the pre-2.x server-prefix grammar.
    out.insert(format_legacy_tool_name(tool_name, server_name, prefix));
    for mode in MODES {
        out.insert(format_legacy_tool_name(tool_name, server_name, mode));
    }
    // `types.ts` group 3: the current spellings, post-normalised.
    out.insert(format_tool_name(tool_name, server_name, prefix).replace('-', "_"));
    for mode in MODES {
        out.insert(format_tool_name(tool_name, server_name, mode).replace('-', "_"));
    }
    out
}

/// `matchesToolPattern` (`types.ts:828`): an exact membership test for a literal pattern, a glob
/// test over every candidate otherwise. A literal pattern is **never** glob-matched, and a glob
/// pattern is never compared literally — so a candidate holding a literal `*` can never be matched
/// by a `*`-bearing pattern. Upstream's leading `patterns.length === 0` guard is folded into `any`,
/// which answers `false` on an empty slice.
fn matches_tool_pattern(candidates: &HashSet<String>, patterns: &[String]) -> bool {
    patterns.iter().any(|pattern| {
        if is_glob(pattern) {
            candidates
                .iter()
                .any(|candidate| glob_matches(pattern, candidate))
        } else {
            candidates.contains(pattern)
        }
    })
}

/// `ToolSelectorCandidateIndex` (`types.ts:809`) — the *current* candidate names of every server
/// with a valid cache entry, plus upstream's match-count memo. The writer also memoises the compiled
/// regex (`matcherByPattern`); nothing is compiled here, so only the count table is carried.
///
/// The index is built over **all** servers, the one being filtered included — the subtraction is by
/// match count in [`CandidateIndex::has_other_current_match`], not at build time.
/// `additionalCurrentCandidatesByToolName` is deliberately absent: it exists only for
/// `tool-metadata.ts`'s speculative arms, and `direct-tools.ts` never supplies it.
#[derive(Debug, Default)]
struct CandidateIndex {
    all_current: HashSet<String>,
    matching_count: HashMap<String, usize>,
}

impl CandidateIndex {
    /// `indexHasOtherCurrentMatch` (`types.ts:846`) — does `pattern` name a *different* tool's
    /// current name?
    fn has_other_current_match(
        &mut self,
        current_candidates: &HashSet<String>,
        pattern: &str,
    ) -> bool {
        if !is_glob(pattern) {
            return self.all_current.contains(pattern) && !current_candidates.contains(pattern);
        }
        // Disjoint field borrows: the closure reads `all_current` while `matching_count` is
        // borrowed mutably, exactly as the writer's `has_other_current_match` does.
        let all_current = &self.all_current;
        let total = *self
            .matching_count
            .entry(pattern.to_string())
            .or_insert_with(|| {
                all_current
                    .iter()
                    .filter(|candidate| glob_matches(pattern, candidate))
                    .count()
            });
        if total == 0 {
            return false;
        }
        let mine = current_candidates
            .iter()
            .filter(|candidate| {
                self.all_current.contains(*candidate) && glob_matches(pattern, candidate)
            })
            .count();
        total > mine
    }
}

/// `matchesToolSelector` (`types.ts:889`), the three-step disambiguation rule:
///
/// 1. any **current** candidate matches a pattern → `true`;
/// 2. no index supplied → fall back to matching the **full legacy** candidate set;
/// 3. otherwise subtract the current set from the legacy set, and a pattern wins only if it matches
///    a legacy-only candidate **and** does not name some other tool's current candidate.
///
/// Step 3 is what stops a legacy alias from silently filtering the wrong tool once two servers exist
/// whose sanitized prefixes collide.
fn matches_tool_selector(
    tool_name: &str,
    server_name: &str,
    prefix: ToolPrefix,
    patterns: &[String],
    index: Option<&mut CandidateIndex>,
) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let current = tool_name_candidates(tool_name, server_name, prefix, false);
    if matches_tool_pattern(&current, patterns) {
        return true;
    }
    let Some(index) = index else {
        return matches_tool_pattern(
            &tool_name_candidates(tool_name, server_name, prefix, true),
            patterns,
        );
    };
    let mut legacy = tool_name_candidates(tool_name, server_name, prefix, true);
    for candidate in &current {
        legacy.remove(candidate);
    }
    patterns.iter().any(|pattern| {
        matches_tool_pattern(&legacy, std::slice::from_ref(pattern))
            && !index.has_other_current_match(&current, pattern)
    })
}

/// `isToolAllowed` = `isToolIncluded && !isToolExcluded` (`types.ts:932`), the twin of
/// `cyrup_mcp::registration::is_tool_allowed`. An absent or empty `includeTools` means "everything
/// allowed"; `excludeTools` is the same selector rule, negated. JS `&&` short-circuits, so a tool
/// the allowlist rejects never touches the memo table — and neither does it here.
fn is_tool_allowed(
    tool_name: &str,
    server_name: &str,
    prefix: ToolPrefix,
    include_tools: Option<&[String]>,
    exclude_tools: Option<&[String]>,
    mut index: Option<&mut CandidateIndex>,
) -> bool {
    let included = match include_tools.filter(|p| !p.is_empty()) {
        None => true,
        Some(patterns) => matches_tool_selector(
            tool_name,
            server_name,
            prefix,
            patterns,
            index.as_deref_mut(),
        ),
    };
    if !included {
        return false;
    }
    match exclude_tools.filter(|p| !p.is_empty()) {
        None => true,
        Some(patterns) => !matches_tool_selector(tool_name, server_name, prefix, patterns, index),
    }
}

/// `resolveToolPrefix` (`types.ts:702`, `cyrup_mcp::registration::resolve_tool_prefix`) — the
/// per-server override if it parses, else the global.
fn effective_tool_prefix(definition: &ServerEntry, global: ToolPrefix) -> ToolPrefix {
    definition
        .tool_prefix
        .as_deref()
        .and_then(parse_tool_prefix)
        .unwrap_or(global)
}

/// `hasToolFilters` (`direct-tools.ts:153`) — whether this server needs the cross-server index at
/// all. Upstream builds it lazily and so does this: the answer is identical either way, but the
/// index is O(servers × tools) and most servers carry no filters.
fn has_tool_filters(definition: &ServerEntry) -> bool {
    definition
        .include_tools
        .as_ref()
        .is_some_and(|v| !v.is_empty())
        || definition
            .exclude_tools
            .as_ref()
            .is_some_and(|v| !v.is_empty())
}

/// The `selectorCandidateIndex` builder (`direct-tools.ts:156-174`, the twin of
/// `cyrup_mcp::registration`'s private `build_candidate_index`): every **current** candidate name of
/// every server with a valid cache entry — tools, plus resources unless `exposeResources: false`.
///
/// The two `filter(|n| !n.is_empty())` guards, and the resource `uri` guard, are this reader's own
/// emission guards from [`resolve_direct_tool_names`], repeated here so the index holds exactly the
/// names this reader can emit. Upstream and the writer read `tool.name` / `resource.name` unguarded
/// and check no `uri` at all.
fn build_candidate_index(
    config: &McpConfig,
    cache: &MetadataCache,
    global_prefix: ToolPrefix,
) -> CandidateIndex {
    let mut all_current = HashSet::new();
    for (other_name, other_definition) in &config.mcp_servers {
        let Some(entry) = cache.servers.get(other_name) else {
            continue;
        };
        if !is_server_cache_valid(entry, other_definition) {
            continue;
        }
        let other_prefix = effective_tool_prefix(other_definition, global_prefix);
        for tool in entry.tools.iter().flatten() {
            let Some(name) = tool.name.as_deref().filter(|n| !n.is_empty()) else {
                continue;
            };
            all_current.extend(tool_name_candidates(name, other_name, other_prefix, false));
        }
        if other_definition.expose_resources == Some(false) {
            continue;
        }
        for resource in entry.resources.iter().flatten() {
            let (Some(name), Some(_uri)) = (
                resource.name.as_deref().filter(|n| !n.is_empty()),
                resource.uri.as_deref().filter(|u| !u.is_empty()),
            ) else {
                continue;
            };
            let base = format!("read_{}", resource_name_to_tool_name(name));
            all_current.extend(tool_name_candidates(&base, other_name, other_prefix, false));
        }
    }
    CandidateIndex {
        all_current,
        matching_count: HashMap::new(),
    }
}

/// Port of pi `resourceNameToToolName`: non-alphanumerics → `_`, collapse runs, trim edge `_`,
/// lowercase; empty or leading-digit results are prefixed with `resource`.
fn resource_name_to_tool_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let mut collapsed = String::with_capacity(replaced.len());
    let mut prev_underscore = false;
    for c in replaced.chars() {
        if c == '_' {
            if !prev_underscore {
                collapsed.push('_');
            }
            prev_underscore = true;
        } else {
            collapsed.push(c);
            prev_underscore = false;
        }
    }
    let mut result = collapsed.trim_matches('_').to_ascii_lowercase();
    let starts_with_digit = result.chars().next().is_some_and(|c| c.is_ascii_digit());
    if result.is_empty() || starts_with_digit {
        result = if result.is_empty() {
            "resource".to_string()
        } else {
            format!("resource_{result}")
        };
    }
    result
}

/// `interpolateEnvRecord(values)` (`utils.ts:107`) — [`interpolate_secret_expression`] applied per
/// value, `undefined` in / `undefined` out. An **absent** map is `undefined` (MCP-142), never
/// `null`; a present map is an object.
///
/// **Two changes, both MCP-144, both digest-visible.**
///
/// 1. Each value goes through the `!`/`!!` grammar, not plain interpolation. `!!x` un-escapes to the
///    literal `!x` — the value the child will actually see — and a bare `!cmd` is hashed as its own
///    text and never executed. This function ran plain `interpolate_env_vars`, so `!!${HOME}` hashed
///    as `!!${HOME}`-interpolated rather than as `!` + home, and disagreed with the writer for every
///    such value.
/// 2. A **non-string value is a throw**, not a dropped key. Upstream calls `value.startsWith(…)`
///    unconditionally; measured on node 22 against v2.26.1, `interpolateEnvRecord({ k: 5 })` throws
///    `value.startsWith is not a function` and `{ k: null }` throws
///    `Cannot read properties of null (reading 'startsWith')` — either way `computeServerHash`
///    throws and [`is_server_cache_valid_with_age`] answers `false`. This silently *dropped* the
///    key, producing a digest for an object upstream never produces, so an `env: { "N": 5 }` server
///    validated a cache entry it should have been denied.
///
/// [`BTreeMap`] iterates in key order, which is the order [`stable_stringify`] would impose anyway.
fn interpolate_env_record(
    values: Option<&BTreeMap<String, Value>>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<HashValue, IdentityError> {
    let Some(values) = values else {
        return Ok(HashValue::Undefined);
    };
    let mut entries: Vec<(String, HashValue)> = Vec::with_capacity(values.len());
    for (key, value) in values {
        let Some(text) = value.as_str() else {
            // The message is upstream's own TypeError, which reaches nothing but the `catch`.
            return Err(IdentityError(if value.is_null() {
                "Cannot read properties of null (reading 'startsWith')".to_string()
            } else {
                "value.startsWith is not a function".to_string()
            }));
        };
        entries.push((
            key.clone(),
            HashValue::String(interpolate_secret_expression(text, env)),
        ));
    }
    Ok(HashValue::Object(entries))
}

/// `interpolateSecretExpression(value)` (`utils.ts:102`) — the `!` / `!!` command-marker grammar
/// (MCP-144), and the twin of `cyrup_mcp::credentials::interpolate_secret_expression`.
///
/// * `!!x` — an **escaped** literal `!`: upstream is `interpolateEnvVars(value.slice(1))`, which
///   drops exactly **one** `!`, so `!!x` yields `!x` and `!!!x` yields `!!x`. Stripping both — the
///   obvious `strip_prefix("!!")` — deletes the escape and turns an escaped literal into a bare
///   value.
/// * `!x` — a command marker, returned **verbatim**. Hashing must never run a command: this module
///   resolves a subagent's tool selectors from config found on disk, and a resolver that executed
///   `!` here would run arbitrary shell out of a repository's `.mcp.json` merely because a subagent
///   was spawned in that directory. Upstream's executing form, `resolveCommandSecret`, is reachable
///   only from connect/auth paths and has no counterpart in this crate at all.
/// * anything else — interpolated.
fn interpolate_secret_expression(value: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    if value.starts_with("!!") {
        return interpolate_env_vars(value.get(1..).unwrap_or_default(), env);
    }
    if value.starts_with('!') {
        return value.to_string();
    }
    interpolate_env_vars(value, env)
}

/// `interpolateEnvVars(value)` (`utils.ts:74`) — **three** chained passes, `${NAME}` then
/// `$env:NAME` then `{env:NAME}`, each falling back to the empty string on a missing variable.
///
/// **The third pass is MCP-143.** It had two, so `{env:GITHUB_TOKEN}` in an `env` value, a header, a
/// URL, a `cwd` or a `bearerToken` reached the digest as an 18-character literal — and the writer,
/// which has had all three since MCP-082, hashed the expanded value. Two failure modes, and the
/// silent one is the expensive one: the child gets a literal placeholder, *and* the config hash
/// differs, so no cache entry validates and the subagent's `mcp:` selectors resolve to nothing.
///
/// Order matters because each pass runs over the previous pass's **output**, which is observable:
/// with `A="$env:B"` and `B="2"`, `"${A}"` resolves to `"2"`, where a single alternation would leave
/// `$env:B` literal. (Measured on node 22 at v2.26.1 — that is also why the scan in
/// [`missing_env_vars`] is deliberately *not* three passes.)
fn interpolate_env_vars(value: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let after_braces = expand_pattern(value, "${", Some("}"), env);
    let after_dollar_env = expand_pattern(&after_braces, "$env:", None, env);
    expand_pattern(&after_dollar_env, "{env:", Some("}"), env)
}

/// Expand `<open><NAME><close?>` references, where `NAME` is `[A-Za-z0-9_]+`. When `close` is
/// `Some`, the name runs up to the closing delimiter (`${NAME}`); when `None`, the name runs to the
/// first non-word char (`$env:NAME`). A malformed/empty reference is emitted verbatim.
fn expand_pattern(
    input: &str,
    open: &str,
    close: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find(open) {
        out.push_str(rest.get(..start).unwrap_or(""));
        let after = rest.get(start + open.len()..).unwrap_or("");
        match close {
            Some(close_delim) => {
                if let Some(end) = after.find(close_delim) {
                    let name = after.get(..end).unwrap_or("");
                    if !name.is_empty() && name.chars().all(is_word_char) {
                        out.push_str(&env(name).unwrap_or_default());
                        rest = after.get(end + close_delim.len()..).unwrap_or("");
                        continue;
                    }
                }
                out.push_str(open);
                rest = after;
            }
            None => {
                let name_len = after
                    .find(|c: char| !is_word_char(c))
                    .unwrap_or(after.len());
                let name = after.get(..name_len).unwrap_or("");
                if name.is_empty() {
                    out.push_str(open);
                    rest = after;
                } else {
                    out.push_str(&env(name).unwrap_or_default());
                    rest = after.get(name_len..).unwrap_or("");
                }
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn resolve_config_path(
    value: Option<&str>,
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    let value = value?;
    let resolved = interpolate_env_vars(value, env);
    if resolved == "~" {
        return Some(home.to_string_lossy().into_owned());
    }
    if let Some(rest) = resolved
        .strip_prefix("~/")
        .or_else(|| resolved.strip_prefix("~\\"))
    {
        return Some(node_path_join(home, rest).to_string_lossy().into_owned());
    }
    Some(resolved)
}

/// node's `path.join(base, rest)`, which is NOT `Path::join` — see the twin in
/// `cyrup_mcp::dirs::node_path_join`, which this MUST stay byte-identical to.
///
/// Three differences, all of which change the digest: node never lets `rest` act absolute
/// (`path.join("/home/u", "/x")` is `/home/u/x`, where `Path::join` yields `/x` and loses the home
/// directory entirely — `"~//x"` strips to exactly that `rest`); node normalizes, collapsing
/// repeated separators and folding `.`/`..` lexically; and node drops a trailing separator unless
/// the result is the root.
///
/// This is duplicated rather than shared because `cyrup-mcp` is a `[dev-dependency]` of this crate,
/// so production code here cannot call it. The cross-crate conformance tests hold the copies
/// together.
fn node_path_join(base: &Path, rest: &str) -> PathBuf {
    let base = base.to_string_lossy().replace('\\', "/");
    let rest = rest.replace('\\', "/");
    let absolute = base.starts_with('/');

    let mut parts: Vec<&str> = Vec::new();
    for segment in base.split('/').chain(rest.split('/')) {
        match segment {
            "" | "." => {}
            ".." => {
                if matches!(parts.last(), Some(&last) if last != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }

    let joined = parts.join("/");
    if absolute {
        PathBuf::from(format!("/{joined}"))
    } else if joined.is_empty() {
        PathBuf::from(".")
    } else {
        PathBuf::from(joined)
    }
}

/// `resolveBearerToken(definition)` (`utils.ts:199`) — `bearerToken` wins over `bearerTokenEnv`.
///
/// `bearerToken` present ⇒ [`interpolate_secret_expression`] (MCP-144: this called plain
/// `interpolate_env_vars`, so `!!x` hashed as `!!x` where the writer hashes `!x`, and a `!cmd`
/// marker was interpolated instead of passed through); else `process.env[bearerTokenEnv]` when
/// `bearerTokenEnv` is **truthy** — an empty string is not, which the `filter` below reproduces
/// rather than relying on `env("")` happening to return `None`.
fn resolve_bearer_token(
    definition: &ServerEntry,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    if let Some(token) = definition.bearer_token.as_deref() {
        return Some(interpolate_secret_expression(token, env));
    }
    definition
        .bearer_token_env
        .as_deref()
        .filter(|name| !name.is_empty())
        .and_then(env)
}

/// One node of the config-identity pre-image (`metadata-cache.ts:344`'s input), mirroring
/// `cyrup_mcp::dirs::HashValue` variant for variant.
///
/// This is deliberately **not** `serde_json::Value` and must not become it (MCP-142): JS
/// distinguishes an **absent** property from one explicitly set to `null`, `stableStringify` renders
/// the first as the bare token `undefined` and the second as `null`, and the digest differs.
/// Collapsing absence onto `Value::Null` — which is what this module's `opt_str_value`, its
/// `interpolate_env_record` absent arm and its four `.unwrap_or(Value::Null)` arms did — made every
/// absent key of every server hash as `null`, so nothing the writer stamps could ever match.
#[derive(Clone, Debug, PartialEq)]
enum HashValue {
    /// JS `undefined` — an absent property. Renders as the nine characters `undefined`.
    Undefined,
    /// JS `null` — a property explicitly set to null. Renders as `null`.
    ///
    /// Unreachable from a top-level identity field, and that is not an accident to be fixed here:
    /// `Option<Value>` maps a JSON `null` onto `None`, so `"auth": null` arrives as
    /// [`HashValue::Undefined`] — exactly as it does in `cyrup-mcp`, whose `lenient` reader cannot
    /// preserve explicit-null-vs-absent either. It *is* reachable inside a raw `auth` /
    /// `protocolVersion` value (`"auth": [null]`), and it keeps the token grammar total.
    Null,
    /// A boolean.
    Bool(bool),
    /// A number. `f64` is the faithful model: every number in the pre-image arrived through
    /// `JSON.parse`, which produces IEEE-754 doubles, and Rust's `f64` `Display` is the same
    /// shortest-round-trip form `String(n)` produces — so `timeoutMs: 2500` renders `2500`, where
    /// routing it through `serde_json::Number` would have produced `2500.0`.
    Number(f64),
    /// A string, rendered through `JSON.stringify`'s escaping.
    String(String),
    /// An array. Elements keep their order and an `Undefined` element stays `undefined` — JS
    /// `JSON.stringify` would have written `null` there, which is one more reason this cannot be
    /// routed through a JSON serialiser.
    Array(Vec<HashValue>),
    /// An object. Keys are sorted at render time, never here.
    Object(Vec<(String, HashValue)>),
}

impl HashValue {
    /// Lift a `serde_json::Value` — every variant maps across, and `Value::Null` becomes
    /// [`HashValue::Null`], **not** [`HashValue::Undefined`].
    fn from_json(value: Value) -> HashValue {
        match value {
            Value::Null => HashValue::Null,
            Value::Bool(b) => HashValue::Bool(b),
            Value::Number(n) => n.as_f64().map_or(HashValue::Null, HashValue::Number),
            Value::String(s) => HashValue::String(s),
            Value::Array(items) => {
                HashValue::Array(items.into_iter().map(HashValue::from_json).collect())
            }
            Value::Object(map) => HashValue::Object(
                map.into_iter()
                    .map(|(k, v)| (k, HashValue::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// `undefined` for `None`, [`from_json`](Self::from_json) for `Some` — the shape every optional
    /// identity field takes.
    fn from_optional_json(value: Option<Value>) -> HashValue {
        value.map_or(HashValue::Undefined, HashValue::from_json)
    }
}

/// Stable, key-sorted stringification (pi `stableStringify`, `metadata-cache.ts:344`) — the
/// pre-image the config hash is taken over, and the byte-for-byte twin of
/// `cyrup_mcp::dirs::stable_stringify`.
///
/// Deliberately **not valid JSON**. Upstream's scalar branch is
/// `const serialized = JSON.stringify(value); return serialized === undefined ? "undefined" : serialized;`
/// and `JSON.stringify(undefined)` returns the JS value `undefined`, so an absent property renders
/// as the literal nine-character token `undefined` (MCP-142) and only an explicit JSON null renders
/// as `null`. Object keys are sorted (`Object.keys(obj).sort()`); arrays keep their order. Strings
/// go through `serde_json`, whose escaping matches `JSON.stringify` byte for byte for every `str`.
///
/// The key sort is byte-wise UTF-8 where JS sorts by UTF-16 code unit. The two agree on every ASCII
/// key — which is every key of the identity object — and can differ only between a `U+E000..U+FFFF`
/// key and an astral-plane one inside a user's `env` or `headers` map.
fn stable_stringify(value: &HashValue) -> String {
    match value {
        HashValue::Undefined => "undefined".to_string(),
        HashValue::Null => "null".to_string(),
        HashValue::Bool(true) => "true".to_string(),
        HashValue::Bool(false) => "false".to_string(),
        HashValue::Number(n) => {
            // `JSON.stringify(NaN) === "null"`, and likewise for ±Infinity.
            if n.is_finite() {
                format!("{n}")
            } else {
                "null".to_string()
            }
        }
        HashValue::String(s) => json_quote(s),
        HashValue::Array(items) => {
            let parts: Vec<String> = items.iter().map(stable_stringify).collect();
            format!("[{}]", parts.join(","))
        }
        HashValue::Object(entries) => {
            let mut sorted: Vec<&(String, HashValue)> = entries.iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(key, val)| format!("{}:{}", json_quote(key), stable_stringify(val)))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// `JSON.stringify(s)` for a string. Serialising a `&str` cannot fail; the fallback exists because
/// this crate denies `unwrap`, and an empty string is the least surprising thing to hash if the
/// impossible happens.
fn json_quote(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string())
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::too_many_arguments
    )]

    use super::*;
    // Promoted to `exec::testsupport` so `tool_surface.rs`'s fold tests can build the same
    // hermetic layout: one definition, two consumers.
    use crate::exec::testsupport::{McpFixture, make_fixture, write_json, write_mcp_fixture};

    fn resolve(fixture: &McpFixture, selectors: &[&str]) -> Vec<String> {
        let owned: Vec<String> = selectors.iter().map(|s| s.to_string()).collect();
        resolve_mcp_direct_tool_names_in(&owned, &fixture.project_dir, &fixture.dirs)
    }

    #[test]
    fn selects_direct_mcp_tool_names_for_a_whole_server() {
        // pi: "augments explicit builtin allowlists with selected direct MCP tool names".
        let fixture = make_fixture();
        write_mcp_fixture(
            &fixture,
            "chrome-devtools",
            Value::Null,
            None,
            vec!["take_screenshot", "click"],
            vec![],
            None,
            None,
        );
        // `chrome-devtools_…`, NOT `chrome_devtools_…` (MCP-370). The old expectation encoded this
        // module's `server_name.replace('-', "_")`, but `getServerPrefix` → `sanitizeServerPrefix`
        // (`types.ts:667`/`:675`) keeps `-`, and `cyrup_mcp::registration::format_tool_name`
        // registers the hyphenated name — so the name this test used to assert is one no tool
        // registry in the tree ever holds.
        assert_eq!(
            resolve(&fixture, &["chrome-devtools"]),
            vec![
                "chrome-devtools_take_screenshot".to_string(),
                "chrome-devtools_click".to_string()
            ]
        );
    }

    #[test]
    fn supports_direct_mcp_server_slash_tool_filters() {
        // pi: "supports direct MCP server/tool filters".
        let fixture = make_fixture();
        write_mcp_fixture(
            &fixture,
            "github",
            serde_json::json!({ "command": "github-mcp" }),
            None,
            vec!["search_repositories", "create_issue"],
            vec![],
            None,
            None,
        );
        assert_eq!(
            resolve(&fixture, &["github/search_repositories"]),
            vec!["github_search_repositories".to_string()]
        );
    }

    #[test]
    fn matches_adapter_prefix_modes_for_direct_mcp_names() {
        // pi: "matches adapter prefix modes for direct MCP names".
        //
        // Two changes (MCP-370): `server` mode keeps the hyphen (the old `linear_mcp_list_issues`
        // was this module's `-` → `_` folding, which the adapter does not do), and `mcp` — upstream's
        // fourth mode, `types.ts:460` — is asserted at all for the first time. It used to fall
        // through `get_tool_prefix`'s catch-all into `server`, so a `toolPrefix: "mcp"` config
        // resolved to `linear-mcp_list_issues` while the adapter registered
        // `mcp__linear-mcp_list_issues`.
        for (prefix, expected) in [
            ("server", "linear-mcp_list_issues"),
            ("short", "linear_list_issues"),
            ("none", "list_issues"),
            ("mcp", "mcp__linear-mcp_list_issues"),
        ] {
            let fixture = make_fixture();
            write_mcp_fixture(
                &fixture,
                "linear-mcp",
                Value::Null,
                Some(serde_json::json!({ "toolPrefix": prefix })),
                vec!["list_issues"],
                vec![],
                None,
                None,
            );
            assert_eq!(
                resolve(&fixture, &["linear-mcp"]),
                vec![expected.to_string()]
            );
        }
    }

    #[test]
    fn includes_resource_tools_and_respects_exclude_tools() {
        // pi: "includes resource tools and respects excludeTools".
        let fixture = make_fixture();
        write_mcp_fixture(
            &fixture,
            "browser-mcp",
            serde_json::json!({ "excludeTools": ["browser_click"] }),
            None,
            vec!["click", "navigate"],
            vec![("Console Logs", "resource://console")],
            None,
            None,
        );
        // Both names changed, for two independent reasons:
        //   * `browser-mcp_…` rather than `browser_mcp_…` — MCP-370, as above.
        //   * `read_console_logs` rather than `get_console_logs` — MCP-146. `get_` appears **zero**
        //     times in upstream's resource-tool naming; `tool-metadata.ts:46` and `:119` both build
        //     `` `read_${resourceNameToToolName(resource.name)}` ``, and that is the name
        //     `cyrup_mcp::registration` registers and that a user's `excludeTools` entry must match.
        //     The old expectation asserted a name nothing in the tree produces or accepts.
        // `excludeTools: ["browser_click"]` still suppresses `click` under `isToolAllowed`: it is a
        // literal (non-glob) pattern, and `browser_click` is a member of the tool's **current**
        // candidate set — the `short`-mode spelling of `click` on `browser-mcp` — so step 1 of
        // `matchesToolSelector` matches it without the index ever being consulted.
        assert_eq!(
            resolve(&fixture, &["browser-mcp"]),
            vec![
                "browser-mcp_navigate".to_string(),
                "browser-mcp_read_console_logs".to_string()
            ]
        );
    }

    #[test]
    fn falls_back_to_empty_when_the_cache_is_missing() {
        // pi: "falls back to explicit builtins when direct MCP cache or config is missing or invalid".
        let missing = make_fixture();
        write_json(
            &missing.agent_dir.join("mcp.json"),
            &serde_json::json!({
                "mcpServers": { "chrome-devtools": { "command": "npx", "args": ["chrome-devtools-mcp"] } }
            }),
        );
        // No cache file at all -> empty.
        assert!(resolve(&missing, &["chrome-devtools"]).is_empty());
    }

    /// MCP-595 — the reader's half of the age limit's removal. `2632013` (#787, v5.0.0) deleted
    /// pi's `CACHE_MAX_AGE_MS` and defaulted `maxAgeMs` to `0`: "0 means no age limit: without a
    /// server-declared TTL, an entry stays valid until the next connect refreshes it"
    /// (`metadata-cache.ts:190`). This asserted the opposite until the constant moved, and it has
    /// to agree with the writer, whose counterpart is `cyrup-mcp`'s
    /// `an_old_cache_entry_is_still_valid_on_the_production_read_path` — the two sides read the same
    /// file, so a reader that still enforced seven days would resolve `mcp:` selectors to nothing
    /// for exactly the servers the host is serving from cache.
    #[test]
    fn an_old_cache_entry_still_resolves_because_the_age_limit_is_gone() {
        let old = make_fixture();
        write_mcp_fixture(
            &old,
            "chrome-devtools",
            Value::Null,
            None,
            vec!["take_screenshot", "click"],
            vec![],
            None,
            Some(crate::time::now_epoch_millis() - 8 * 24 * 60 * 60 * 1000),
        );
        assert_eq!(
            resolve(&old, &["chrome-devtools"]),
            vec![
                "chrome-devtools_take_screenshot".to_string(),
                "chrome-devtools_click".to_string(),
            ],
            "an eight-day-old entry whose digest still matches is valid: the age limit is gone"
        );
    }

    #[test]
    fn resolves_project_mcp_config_from_the_child_cwd() {
        // pi: "resolves project MCP config from the child cwd".
        let fixture = make_fixture();
        write_mcp_fixture(
            &fixture,
            "project-mcp",
            Value::Null,
            None,
            vec!["inspect"],
            vec![],
            Some(fixture.project_dir.join(".mcp.json")),
            None,
        );
        // `project-mcp_inspect` — MCP-370's hyphen rule again; the config-source resolution this
        // test actually covers is unchanged.
        assert_eq!(
            resolve(&fixture, &["project-mcp"]),
            vec!["project-mcp_inspect".to_string()]
        );
    }

    /// SUBA-145 — pi anchors the project-scoped sources on `findConfiguredProjectRoot(resolvedCwd)
    /// ?? resolvedCwd` (`mcp-direct-tool-allowlist.ts:243-245`), NOT on the raw cwd. A child
    /// launched below its project root must still see `<project>/.cyrup/mcp.json`.
    #[test]
    fn a_project_mcp_config_resolves_from_a_child_launched_in_a_subdirectory() {
        let fixture = make_fixture();
        // Writing the project-scoped source creates `<project>/.cyrup`, which is exactly the
        // marker `find_project_root_candidates` walks for.
        write_mcp_fixture(
            &fixture,
            "project-mcp",
            Value::Null,
            None,
            vec!["inspect"],
            vec![],
            Some(fixture.project_dir.join(".cyrup").join("mcp.json")),
            None,
        );
        let nested = fixture
            .project_dir
            .join("crates")
            .join("deep")
            .join("nested");
        std::fs::create_dir_all(&nested).expect("nested cwd");

        assert_eq!(
            resolve_mcp_direct_tool_names_in(&["project-mcp".to_string()], &nested, &fixture.dirs),
            vec!["project-mcp_inspect".to_string()]
        );
    }

    /// SUBA-145's THIRD leg — `expandImports(loaded, projectRoot)` (`:249`). `get_config_paths` and
    /// the import anchor are two separate uses of the same `projectRoot`, and the test above pins
    /// only the first: the `vscode` import is the one `IMPORT_PATHS` entry that is RELATIVE
    /// (`.vscode/mcp.json`), so it is the only one whose anchor is observable.
    ///
    /// Declared in the AGENT-GLOBAL source on purpose. That source is read whatever the anchor
    /// resolves to, so the only thing this test can be measuring is where the relative import was
    /// looked for — a cwd-anchored `expand_imports` searches `<project>/crates/deep/.vscode/mcp.json`
    /// and finds nothing.
    #[test]
    fn a_relative_import_resolves_against_the_project_root_not_the_child_cwd() {
        let fixture = make_fixture();
        // The project-root marker, and nothing else: no project-scoped `mcp.json` is written, so
        // `get_config_paths`' own anchor cannot be what makes this pass.
        std::fs::create_dir_all(fixture.project_dir.join(".cyrup")).expect(".cyrup");
        write_json(
            &fixture.agent_dir.join("mcp.json"),
            &serde_json::json!({ "imports": ["vscode"], "mcpServers": {} }),
        );
        let definition = serde_json::json!({ "command": "code-mcp", "args": ["--stdio"] });
        write_json(
            &fixture.project_dir.join(".vscode").join("mcp.json"),
            &serde_json::json!({ "mcpServers": { "vscode-mcp": definition.clone() } }),
        );
        let entry: ServerEntry = serde_json::from_value(definition).expect("entry");
        write_cache_for(&fixture, "vscode-mcp", &entry, &["open_file"]);

        let nested = fixture.project_dir.join("crates").join("deep");
        std::fs::create_dir_all(&nested).expect("nested cwd");
        assert_eq!(
            resolve_mcp_direct_tool_names_in(&["vscode-mcp".to_string()], &nested, &fixture.dirs),
            vec!["vscode-mcp_open_file".to_string()]
        );
    }

    /// The `Err` arm of the same anchor. pi lets `readProjectRootResolution`'s
    /// `throw new Error("...invalid 'projectRootResolution'...")` (`agents.ts:869-880`) propagate
    /// out of `findConfiguredProjectRoot` and through `loadMcpConfig`; it does NOT fall back to
    /// the nearest root, which would resolve a different project's servers than the settings named.
    #[test]
    fn a_malformed_project_root_resolution_resolves_to_no_tools() {
        let fixture = make_fixture();
        write_mcp_fixture(
            &fixture,
            "project-mcp",
            Value::Null,
            None,
            vec!["inspect"],
            vec![],
            Some(fixture.project_dir.join(".cyrup").join("mcp.json")),
            None,
        );
        write_json(
            &crate::discovery::project_settings_path(&fixture.project_dir),
            &serde_json::json!({ "subagents": { "projectRootResolution": "bogus" } }),
        );

        // Resolution is driven from the project dir ITSELF, which is both the nearest project-root
        // candidate (it holds `.cyrup`) and therefore the root whose malformed settings abort the
        // walk. That is what makes this an `Err`-arm test and not a "nothing was found" test: every
        // shape of fall-back-to-cwd — swallowing the `Err`, or never resolving a root at all —
        // anchors on this same directory and DOES resolve `project-mcp` from its `.cyrup/mcp.json`.
        assert!(
            resolve_mcp_direct_tool_names_in(
                &["project-mcp".to_string()],
                &fixture.project_dir,
                &fixture.dirs
            )
            .is_empty()
        );
    }

    // ---------------------------------------------------------------------------------------
    // SUBA-124 — the two sources `loadMcpConfig` merges BESIDE the `mcp.json` ladder
    // (`mcp-direct-tool-allowlist.ts:253-262` @v0.71.0 over `mcp-config-sources.ts`)
    // ---------------------------------------------------------------------------------------

    const PLUGIN_SCHEMA_URL: &str = "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json";
    const PLUGIN_MCP_SCHEMA_URL: &str = "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json";

    /// Write `<plugin_root>/plugin.json` + `<plugin_root>/mcp.json` for a single stdio server.
    fn write_plugin(plugin_root: &Path, plugin_name: &str, server_name: &str, server: Value) {
        write_json(
            &plugin_root.join("plugin.json"),
            &serde_json::json!({ "$schema": PLUGIN_SCHEMA_URL, "name": plugin_name }),
        );
        write_json(
            &plugin_root.join("mcp.json"),
            &serde_json::json!({
                "$schema": PLUGIN_MCP_SCHEMA_URL,
                "mcpServers": { server_name: server },
            }),
        );
    }

    /// The [`ServerEntry`] `translatePluginStdioServer` (`mcp-config-sources.ts:313-344`) must
    /// produce for a `{type:"stdio", command, args}` plugin server with no `env` and no `cwd`.
    ///
    /// Spelled out here rather than read back from the loader, because it is the SHAPE the cache's
    /// `configHash` is computed over: if the translation drifts (a missing `${PLUGIN_ROOT}`
    /// expansion, a `cwd` that is not the plugin root, an injected var left out) the digest moves
    /// and every one of these tests stops resolving.
    fn translated_plugin_entry(
        fixture: &McpFixture,
        plugin_root: &Path,
        plugin_name: &str,
        command: &str,
        args: &[&str],
    ) -> ServerEntry {
        let root = plugin_root.to_string_lossy().into_owned();
        let data = fixture
            .agent_dir
            .join("agent-plugin-data")
            .join(plugin_name)
            .to_string_lossy()
            .into_owned();
        ServerEntry {
            command: Some(command.to_string()),
            args: Some(
                args.iter()
                    .map(|arg| {
                        arg.replace("${PLUGIN_ROOT}", &root)
                            .replace("${PLUGIN_DATA}", &data)
                    })
                    .collect(),
            ),
            env: Some(BTreeMap::from([
                ("PLUGIN_ROOT".to_string(), Value::String(root.clone())),
                ("PLUGIN_DATA".to_string(), Value::String(data)),
            ])),
            cwd: Some(root),
            // `literalEnv: true` — what the loader injects (`agent-plugin-loader.ts:253`), and
            // since `34df4ed` (#687) part of the stdio identity, so a fixture that omitted it
            // would stamp a hash no loader produces (`SUBA-156` / `MCP-594`).
            literal_env: Some(true),
            ..ServerEntry::default()
        }
    }

    /// `<agent_dir>/mcp-cache.json` with one entry, keyed by the NORMALIZED server name and hashed
    /// over `entry` — the same two halves `write_mcp_fixture` writes, for a server that comes from
    /// somewhere other than an `mcp.json`.
    fn write_cache_for(
        fixture: &McpFixture,
        server_name: &str,
        entry: &ServerEntry,
        tools: &[&str],
    ) {
        let tools_json: Vec<Value> = tools
            .iter()
            .map(|name| serde_json::json!({ "name": name }))
            .collect();
        write_json(
            &fixture.agent_dir.join("mcp-cache.json"),
            &serde_json::json!({
                "version": 1,
                "servers": {
                    server_name: {
                        "configHash": compute_mcp_server_hash(entry).expect("hashable"),
                        "cachedAt": crate::time::now_epoch_millis(),
                        "tools": tools_json,
                        "resources": [],
                    }
                }
            }),
        );
    }

    /// SUBA-124, the row's own Verify clause — *"a plugin at an `agentPluginPaths` entry with
    /// `mcp.json` server `db`, and a metadata cache for `<plugin>__db`: `mcpDirectTools:
    /// ["<plugin>__db"]` resolves its tools."*
    ///
    /// pi `:254` — `loadAgentPluginMcpServers(config.settings?.agentPluginPaths, projectRoot)`.
    /// Before this row `load_mcp_config` read only the `mcp.json` ladder, so the server was absent
    /// from the config and `resolve_direct_tool_names` skipped the selection with no warning.
    #[test]
    fn an_agent_plugin_server_resolves_its_direct_tools() {
        let fixture = make_fixture();
        let plugin_root = fixture.project_dir.join("plugins").join("acme");
        write_plugin(
            &plugin_root,
            "acme",
            "db",
            serde_json::json!({
                "type": "stdio",
                "command": "dbserver",
                "args": ["--root", "${PLUGIN_ROOT}"],
            }),
        );
        // Writing the project-scoped `mcp.json` also creates `<project>/.cyrup`, which is the
        // marker `find_configured_project_root` walks for — so the plugin path below resolves
        // against the project root, as pi's `:254` anchors it.
        write_json(
            &fixture.project_dir.join(".cyrup").join("mcp.json"),
            &serde_json::json!({
                "settings": { "agentPluginPaths": ["plugins/acme"] },
                "mcpServers": {},
            }),
        );
        let expected = translated_plugin_entry(
            &fixture,
            &plugin_root,
            "acme",
            "dbserver",
            &["--root", "${PLUGIN_ROOT}"],
        );
        write_cache_for(&fixture, "acme__db", &expected, &["query"]);

        assert_eq!(
            resolve(&fixture, &["acme__db"]),
            vec!["acme__db_query".to_string()],
            "a plugin-contributed server must be nameable by `mcpDirectTools`"
        );
    }

    /// pi `:253` — `loadPackageMcpServers(projectRoot)`, over the project `settings.json`'s
    /// `packages` (`getConfiguredPackageRoots:145-169`), each entry's `package.json` `pi.mcp`
    /// config paths, and the `mcpServers` those declare under `` `${package}__${server}` ``.
    ///
    /// `@acme/tools` normalizes to `acme_tools` (`formatName:420` collapses each run of disallowed
    /// characters to one `_` and then strips leading/trailing `_`/`-`), which is the name the
    /// operator has to write in `mcpDirectTools` and the name the adapter's cache is keyed by.
    #[test]
    fn a_settings_package_server_resolves_its_direct_tools() {
        let fixture = make_fixture();
        let package_root = fixture.project_dir.join("vendor").join("pkg");
        write_json(
            &package_root.join("package.json"),
            &serde_json::json!({ "name": "@acme/tools", "pi": { "mcp": "mcp.json" } }),
        );
        write_json(
            &package_root.join("mcp.json"),
            &serde_json::json!({
                "mcpServers": { "db": { "command": "pkgserver", "args": ["--x"] } }
            }),
        );
        // `<project>/.cyrup/settings.json` is upstream's `path.join(projectConfigDir,
        // "settings.json")`, and its OWN directory is the base a relative entry resolves against.
        write_json(
            &fixture.project_dir.join(".cyrup").join("settings.json"),
            &serde_json::json!({ "packages": ["../vendor/pkg"] }),
        );
        let entry: ServerEntry =
            serde_json::from_value(serde_json::json!({ "command": "pkgserver", "args": ["--x"] }))
                .expect("entry");
        write_cache_for(&fixture, "acme_tools__db", &entry, &["query"]);

        assert_eq!(
            resolve(&fixture, &["acme_tools__db"]),
            vec!["acme_tools__db_query".to_string()],
            "a package-contributed server must be nameable by `mcpDirectTools`"
        );
    }

    /// pi `:255-257` — `packageOnlyServers` filters OUT any package server whose normalized name a
    /// plugin also claims, so the plugin's definition is the one that reaches the resolver whole.
    /// The cache entry below is hashed over the PLUGIN's translated definition, so this passes only
    /// if the plugin won: a package entry of the same name hashes differently and would be skipped
    /// as cache-invalid.
    #[test]
    fn a_plugin_server_beats_a_package_server_of_the_same_normalized_name() {
        let fixture = make_fixture();
        let plugin_root = fixture.project_dir.join("plugins").join("acme");
        write_plugin(
            &plugin_root,
            "acme",
            "db",
            serde_json::json!({ "type": "stdio", "command": "dbserver" }),
        );
        let package_root = fixture.project_dir.join("vendor").join("pkg");
        write_json(
            &package_root.join("package.json"),
            &serde_json::json!({ "name": "acme", "pi": { "mcp": "mcp.json" } }),
        );
        write_json(
            &package_root.join("mcp.json"),
            &serde_json::json!({ "mcpServers": { "db": { "command": "package-loses" } } }),
        );
        write_json(
            &fixture.project_dir.join(".cyrup").join("settings.json"),
            &serde_json::json!({ "packages": ["../vendor/pkg"] }),
        );
        write_json(
            &fixture.project_dir.join(".cyrup").join("mcp.json"),
            &serde_json::json!({
                "settings": { "agentPluginPaths": ["plugins/acme"] },
                "mcpServers": {},
            }),
        );
        let expected = translated_plugin_entry(&fixture, &plugin_root, "acme", "dbserver", &[]);
        write_cache_for(&fixture, "acme__db", &expected, &["query"]);

        assert_eq!(
            resolve(&fixture, &["acme__db"]),
            vec!["acme__db_query".to_string()],
            "the plugin's definition must win, not the package's"
        );
    }

    /// pi `:258-261` — the merge order, innermost last: an `mcp.json` entry beats a plugin one of
    /// the same name. The cache is hashed over the `mcp.json` definition, which a plugin-wins
    /// implementation would fail.
    #[test]
    fn an_mcp_json_server_beats_a_plugin_server_of_the_same_name() {
        let fixture = make_fixture();
        let plugin_root = fixture.project_dir.join("plugins").join("acme");
        write_plugin(
            &plugin_root,
            "acme",
            "db",
            serde_json::json!({ "type": "stdio", "command": "plugin-loses" }),
        );
        write_json(
            &fixture.project_dir.join(".cyrup").join("mcp.json"),
            &serde_json::json!({
                "settings": { "agentPluginPaths": ["plugins/acme"] },
                "mcpServers": { "acme__db": { "command": "mcp-json-wins" } },
            }),
        );
        let entry: ServerEntry =
            serde_json::from_value(serde_json::json!({ "command": "mcp-json-wins" }))
                .expect("entry");
        write_cache_for(&fixture, "acme__db", &entry, &["query"]);

        assert_eq!(
            resolve(&fixture, &["acme__db"]),
            vec!["acme__db_query".to_string()],
            "`mcp.json` is `mergeConfigs`' outermost `next` and must win"
        );
    }

    /// pi `:319` — `settings: next.settings ? { ...base.settings, ...next.settings } : base.settings`
    /// is a SPREAD. The global `mcp.json` sets `toolPrefix: "none"`; the project one sets only
    /// `agentPluginPaths`. Upstream keeps both, so the resolved tool name is the bare `query`.
    ///
    /// A `next.settings.or(base.settings)` replacement — which is what this port carried, and which
    /// was indistinguishable from the spread while `McpSettings` had exactly ONE field — drops the
    /// prefix and answers `acme__db_query` instead.
    #[test]
    fn a_project_settings_block_does_not_erase_a_global_tool_prefix() {
        let fixture = make_fixture();
        let plugin_root = fixture.project_dir.join("plugins").join("acme");
        write_plugin(
            &plugin_root,
            "acme",
            "db",
            serde_json::json!({ "type": "stdio", "command": "dbserver" }),
        );
        write_json(
            &fixture.agent_dir.join("mcp.json"),
            &serde_json::json!({ "settings": { "toolPrefix": "none" }, "mcpServers": {} }),
        );
        write_json(
            &fixture.project_dir.join(".cyrup").join("mcp.json"),
            &serde_json::json!({
                "settings": { "agentPluginPaths": ["plugins/acme"] },
                "mcpServers": {},
            }),
        );
        let expected = translated_plugin_entry(&fixture, &plugin_root, "acme", "dbserver", &[]);
        write_cache_for(&fixture, "acme__db", &expected, &["query"]);

        assert_eq!(
            resolve(&fixture, &["acme__db"]),
            vec!["query".to_string()],
            "`toolPrefix: \"none\"` from the global source must survive the project's settings block"
        );
    }

    /// `loadAgentPluginMcpServers:122,125` — `agentPluginPaths` is carried RAW (pi types it
    /// `unknown` and `parseSettings:309` stores it unvalidated), so a non-string member is skipped
    /// and the string members around it still load. Deserializing the key as `Option<Vec<String>>`
    /// would make this whole list contribute nothing.
    #[test]
    fn a_non_string_agent_plugin_path_is_skipped_and_its_neighbours_still_load() {
        let fixture = make_fixture();
        let plugin_root = fixture.project_dir.join("plugins").join("acme");
        write_plugin(
            &plugin_root,
            "acme",
            "db",
            serde_json::json!({ "type": "stdio", "command": "dbserver" }),
        );
        write_json(
            &fixture.project_dir.join(".cyrup").join("mcp.json"),
            &serde_json::json!({
                "settings": { "agentPluginPaths": [7, "plugins/acme"] },
                "mcpServers": {},
            }),
        );
        let expected = translated_plugin_entry(&fixture, &plugin_root, "acme", "dbserver", &[]);
        write_cache_for(&fixture, "acme__db", &expected, &["query"]);

        assert_eq!(
            resolve(&fixture, &["acme__db"]),
            vec!["acme__db_query".to_string()]
        );
    }

    /// `isValidPluginConfig:291-300` and `translatePluginStdioServer:318` — the two rejections a
    /// looser port would let through: a `$schema` that is not the exact plugin-MCP URL, and a key
    /// outside the per-transport allowlist (`url` on a `stdio` entry). Each must contribute NOTHING
    /// rather than a partially-validated server, because the resolver hands the result straight to
    /// the child's `--tools` allowlist.
    #[test]
    fn a_plugin_with_a_wrong_schema_or_an_unknown_field_contributes_nothing() {
        for (manifest_schema, config_schema, server) in [
            (
                PLUGIN_SCHEMA_URL,
                "https://agent-plugins.org/schemas/2.0.0/mcp.schema.json",
                serde_json::json!({ "type": "stdio", "command": "dbserver" }),
            ),
            (
                PLUGIN_SCHEMA_URL,
                PLUGIN_MCP_SCHEMA_URL,
                serde_json::json!({ "type": "stdio", "command": "dbserver", "url": "http://x" }),
            ),
            (
                "https://agent-plugins.org/schemas/2.0.0/plugin.schema.json",
                PLUGIN_MCP_SCHEMA_URL,
                serde_json::json!({ "type": "stdio", "command": "dbserver" }),
            ),
        ] {
            let fixture = make_fixture();
            let plugin_root = fixture.project_dir.join("plugins").join("acme");
            write_json(
                &plugin_root.join("plugin.json"),
                &serde_json::json!({ "$schema": manifest_schema, "name": "acme" }),
            );
            write_json(
                &plugin_root.join("mcp.json"),
                &serde_json::json!({
                    "$schema": config_schema,
                    "mcpServers": { "db": server },
                }),
            );
            write_json(
                &fixture.project_dir.join(".cyrup").join("mcp.json"),
                &serde_json::json!({
                    "settings": { "agentPluginPaths": ["plugins/acme"] },
                    "mcpServers": {},
                }),
            );
            let expected = translated_plugin_entry(&fixture, &plugin_root, "acme", "dbserver", &[]);
            write_cache_for(&fixture, "acme__db", &expected, &["query"]);

            assert!(
                resolve(&fixture, &["acme__db"]).is_empty(),
                "manifest {manifest_schema} / config {config_schema} must contribute no server"
            );
        }
    }

    #[test]
    fn empty_selector_list_resolves_to_empty() {
        let fixture = make_fixture();
        assert!(
            resolve_mcp_direct_tool_names_in(&[], &fixture.project_dir, &fixture.dirs).is_empty()
        );
    }

    #[test]
    fn resource_name_to_tool_name_matches_pi_rules() {
        assert_eq!(resource_name_to_tool_name("Console Logs"), "console_logs");
        assert_eq!(resource_name_to_tool_name("123"), "resource_123");
        assert_eq!(resource_name_to_tool_name("!!!"), "resource");
    }

    #[test]
    fn strip_mcp_suffix_matches_pi_short_prefix_rule() {
        assert_eq!(strip_mcp_suffix("linear-mcp"), "linear");
        assert_eq!(strip_mcp_suffix("chrome-devtools"), "chrome-devtools");
        assert_eq!(get_server_prefix("linear-mcp", ToolPrefix::Short), "linear");
        assert_eq!(get_server_prefix("mcp", ToolPrefix::Short), "mcp");
    }

    // ---------------------------------------------------------------------------------------
    // Conformance with the cache WRITER — MCP-141/142/146/370.
    //
    // `cyrup-mcp` is a DEV-dependency (see this crate's `Cargo.toml`): the two crates share an
    // on-disk file, not a type, so only a test can hold them together. These assert against the
    // writer's own functions rather than against constants copied out of its tests, except where a
    // constant is the upstream-generated golden vector — that one is pinned on both sides so a
    // change that "fixes" both implementations at once still fails.
    // ---------------------------------------------------------------------------------------

    use cyrup_mcp::config::{ServerEntry as WriterServerEntry, ToolPrefix as WriterToolPrefix};
    use cyrup_mcp::dirs::{
        ResolvedIdentity, compute_server_hash, server_identity_pre_image as writer_pre_image,
    };

    /// SUBA-124 conformance — the plugin translation this crate now carries and the one
    /// `cyrup_mcp::agent_plugin` already carried must produce the SAME namespaced name and the same
    /// `configHash` pre-image, or a plugin server resolves under a name the adapter never registers
    /// (or hashes to a digest the adapter's cache entry never carries) and the child silently gets
    /// no tools — which is the whole failure mode SUBA-124 is about.
    ///
    /// The two ports are independent on purpose: `cyrup-mcp` is a DEV-dependency here (resolving a
    /// subagent's `mcp:` selectors must not drag the MCP adapter into a spawn), and the two files
    /// they port are different upstream files — pi-subagents' `mcp-config-sources.ts` and the
    /// adapter's `agent-plugin-loader.ts`. So nothing but a test can hold them together.
    ///
    /// The fixture exercises every field the translation SETS: a `./`-relative command resolved
    /// inside the plugin root, `${PLUGIN_ROOT}`/`${PLUGIN_DATA}` expansion in `args` and `env`, the
    /// two injected vars, and a `${PLUGIN_DATA}`-anchored `cwd`.
    #[test]
    fn the_plugin_translation_agrees_with_the_adapters_own_loader() {
        let fixture = make_fixture();
        let plugin_root = fixture.project_dir.join("plugins").join("acme");
        std::fs::create_dir_all(plugin_root.join("bin")).expect("bin dir");
        write_json(
            &plugin_root.join("plugin.json"),
            &serde_json::json!({
                "$schema": "https://agent-plugins.org/schemas/1.0.0/plugin.schema.json",
                "name": "acme",
            }),
        );
        write_json(
            &plugin_root.join("mcp.json"),
            &serde_json::json!({
                "$schema": "https://agent-plugins.org/schemas/1.0.0/mcp.schema.json",
                "mcpServers": {
                    "db": {
                        "type": "stdio",
                        "command": "./bin/serve",
                        "args": ["--root", "${PLUGIN_ROOT}", "--state", "${PLUGIN_DATA}/db"],
                        "env": { "STATE": "${PLUGIN_DATA}", "PLAIN": "p" },
                        "cwd": "${PLUGIN_DATA}",
                    }
                },
            }),
        );

        let paths = serde_json::json!(["plugins/acme"]);
        let ours = crate::exec::mcp_config_sources::load_agent_plugin_mcp_servers(
            Some(&paths),
            &fixture.project_dir,
            &fixture.dirs,
        )
        .expect("the fixture's JSON is valid");
        let (theirs, skips) = cyrup_mcp::agent_plugin::load_agent_plugins_in(
            &["plugins/acme".to_string()],
            &cyrup_mcp::dirs::McpDirs::new(fixture.agent_dir.clone(), fixture.project_dir.clone()),
        );
        assert!(skips.is_empty(), "the adapter accepted nothing: {skips:?}");

        let ours_names: Vec<&str> = ours.keys().map(String::as_str).collect();
        let theirs_names: Vec<&str> = theirs.iter().map(|server| server.name.as_str()).collect();
        assert_eq!(
            ours_names, theirs_names,
            "the two loaders must namespace a plugin server identically"
        );

        let our_entry = ours.values().next().expect("one server");
        let their_server = theirs.first().expect("one server");
        // Round-tripped through JSON because the two crates model the entry with different types on
        // purpose — the on-disk `configHash` is the contract, not the struct.
        let their_entry: ServerEntry = serde_json::from_value(
            serde_json::to_value(&their_server.entry).expect("the writer's entry serializes"),
        )
        .expect("and deserializes as this reader's entry");
        assert_eq!(
            server_identity_pre_image(our_entry).expect("hashable"),
            server_identity_pre_image(&their_entry).expect("hashable"),
            "the translated definitions must hash identically"
        );
        // The translation is not vacuous: the `./` command was resolved into the plugin root and the
        // placeholders were expanded, so a `configHash` over the RAW `mcp.json` entry would differ.
        assert_eq!(
            our_entry.command.as_deref(),
            Some(
                plugin_root
                    .join("bin")
                    .join("serve")
                    .to_string_lossy()
                    .as_ref()
            )
        );
        assert_eq!(
            our_entry
                .env
                .as_ref()
                .and_then(|env| env.get("PLUGIN_ROOT"))
                .and_then(Value::as_str),
            Some(plugin_root.to_string_lossy().as_ref())
        );
    }

    /// All fifteen identity fields set at once, hashed by BOTH implementations (MCP-141/142), and
    /// pinned against upstream's own digest for the same definition — `socket` included.
    ///
    /// Fails on the pre-committed code twice over: this module emitted **eleven** keys (no
    /// `protocolVersion`, no `includeTools`, no `requestHeadersCommand`) and rendered every absent
    /// field as `null` where the writer renders `undefined`. In production that meant
    /// `is_server_cache_valid` rejected every entry `cyrup-mcp` writes, so every `mcp:` selector a
    /// subagent declared resolved to nothing — with no error anywhere.
    ///
    /// The fixture carries no interpolation token and no `!` secret marker on purpose, so it can be
    /// hashed through the writer's `ResolvedIdentity::verbatim` — the resolvers are the identity on
    /// such a definition, which keeps this vector independent of the ambient environment. The case
    /// where they are *not* the identity is
    /// `reader_and_writer_agree_once_every_resolver_actually_runs`, which drives both sides from one
    /// injected environment and home.
    #[test]
    fn reader_and_writer_agree_on_the_fifteen_field_pre_image() {
        const DEFINITION: &str = r#"{
            "command": "npx",
            "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
            "env": { "NODE_ENV": "production", "API_TOKEN": "s3cret" },
            "cwd": "/home/u/work",
            "url": "https://api.example.com/mcp",
            "headers": { "X-Api-Key": "k", "Accept": "application/json" },
            "requestHeadersCommand": {
                "command": "node",
                "args": ["sign.mjs", "actor-one"],
                "env": { "ACTOR": "actor-one" },
                "timeoutMs": 2500
            },
            "auth": "bearer",
            "protocolVersion": "2026-07-28",
            "bearerToken": "tok",
            "bearerTokenEnv": "TOK_ENV",
            "exposeResources": false,
            "includeTools": ["a", "b"],
            "excludeTools": ["danger_*"],
            "lifecycle": "eager",
            "requestTimeoutMs": 30000,
            "debug": true
        }"#;
        let reader: ServerEntry = serde_json::from_str(DEFINITION).expect("reader entry");
        let writer: WriterServerEntry = serde_json::from_str(DEFINITION).expect("writer entry");
        let resolved = ResolvedIdentity::verbatim(&writer);

        let pre_image = server_identity_pre_image(&reader).expect("hashable");
        assert_eq!(pre_image, writer_pre_image(&writer, &resolved));
        assert_eq!(
            compute_mcp_server_hash(&reader).expect("hashable"),
            compute_server_hash(&writer, &resolved)
        );

        // Fifteen keys, named — a count alone would not say which one went missing.
        for key in [
            "args",
            "auth",
            "bearerToken",
            "bearerTokenEnv",
            "command",
            "cwd",
            "env",
            "excludeTools",
            "exposeResources",
            "headers",
            "includeTools",
            "protocolVersion",
            "requestHeadersCommand",
            "socket",
            "url",
        ] {
            assert!(
                pre_image.contains(&format!("\"{key}\":")),
                "missing {key} in {pre_image}"
            );
        }
        // Upstream's own digest for this definition, measured on node 22 @ `v2.26.1` (`fafae21`).
        // While `socket` was missing the two crates agreed with each other here and with nobody
        // else, which is exactly the failure mode a reader-versus-writer assertion cannot see.
        assert_eq!(
            compute_mcp_server_hash(&reader).expect("hashable"),
            "0624d8b9746719a7f328339c3cafa04377a8268cd52917d86e64e9f5f484180e"
        );
        // `timeoutMs` renders as a JS number: `2500`, never `2500.0`.
        assert!(pre_image.contains(r#""timeoutMs":2500}"#), "{pre_image}");
        // The three runtime-only keys are outside the identity, so editing them must NOT evict.
        assert!(!pre_image.contains("lifecycle"), "{pre_image}");
        assert!(!pre_image.contains("debug"), "{pre_image}");
    }

    /// **`socket` is no longer a divergence** — cyrup's digest IS upstream's, measured.
    ///
    /// `computeServerHash` (`metadata-cache.ts:86-109` @ v2.26.1) builds a **15**-key identity whose
    /// third key is `socket: resolveConfigPath(definition.socket)`, and `stableStringify` walks
    /// `Object.keys()` — which includes keys holding `undefined` — so upstream emits
    /// `"socket":undefined` even for a definition that never mentions a socket. Neither Rust
    /// pre-image emitted the key, so **every** cyrup digest differed from pi's by exactly that one
    /// member. Both now emit it unconditionally, which is the whole of 13c-mcp-servers.md:1753
    /// ("Keep `socket` … in the pre-image despite Cut 3"): `ServerEntry` has no `socket` field
    /// post-Cut-3 and `cyrup_mcp::config::to_server_entries` rejects any entry that configures one,
    /// so `resolveConfigPath(definition.socket)` can only ever be `resolveConfigPath(undefined)`.
    ///
    /// Both constants below were produced by running upstream's own `stableStringify` +
    /// `computeServerHash` on node 22 against `tmp/pi-mcp-adapter` at tag `v2.26.1` (`fafae21`),
    /// using the same fixture as the cross-crate vector above, and both **include `socket`**. The
    /// reconstruction that produced the pre-image was proved faithful by asserting
    /// `sha256(preImage) === computeServerHash(definition)` against upstream's own exported
    /// function on the same run. This is the positive form of a test that used to assert the two
    /// sides differ; before the key landed cyrup's digest here was
    /// `4dd46c1fd26680867fe6c5ffdde2ab0f0a35972cd9c211bf6dd68d1f304eb277`.
    #[test]
    fn the_socket_key_is_no_longer_a_divergence_from_upstream() {
        let entry: ServerEntry = serde_json::from_str(
            r#"{
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
                "env": { "NODE_ENV": "production", "API_TOKEN": "s3cret" },
                "cwd": "/home/u/work",
                "exposeResources": false,
                "excludeTools": ["danger_*"],
                "lifecycle": "eager",
                "requestTimeoutMs": 30000,
                "debug": true
            }"#,
        )
        .expect("entry");

        // What upstream actually emits for this fixture, verbatim from node 22.
        const UPSTREAM_PRE_IMAGE: &str = concat!(
            r#"{"args":["-y","@modelcontextprotocol/server-filesystem","/tmp"],"#,
            r#""auth":undefined,"bearerToken":undefined,"bearerTokenEnv":undefined,"#,
            r#""command":"npx","cwd":"/home/u/work","#,
            r#""env":{"API_TOKEN":"s3cret","NODE_ENV":"production"},"#,
            r#""excludeTools":["danger_*"],"exposeResources":false,"headers":undefined,"#,
            r#""includeTools":undefined,"inheritEnv":true,"literalEnv":false,"#,
            r#""protocolVersion":undefined,"#,
            r#""requestHeadersCommand":undefined,"socket":undefined,"url":undefined}"#
        );
        const UPSTREAM_DIGEST: &str =
            "88e9e4de41703ec17c2eaf7372dd79f0befb20383d246cd7d80726466e588158";

        let ours = server_identity_pre_image(&entry).expect("hashable");
        assert_eq!(
            ours, UPSTREAM_PRE_IMAGE,
            "byte-for-byte, or the key moved again"
        );
        assert!(ours.contains(r#""socket":undefined"#), "{ours}");
        assert_eq!(
            compute_mcp_server_hash(&entry).expect("hashable"),
            UPSTREAM_DIGEST
        );

        // The writer agrees with both, which is the property the shared cache file depends on.
        let writer: WriterServerEntry = serde_json::from_str(
            r#"{
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
                "env": { "NODE_ENV": "production", "API_TOKEN": "s3cret" },
                "cwd": "/home/u/work",
                "exposeResources": false,
                "excludeTools": ["danger_*"],
                "lifecycle": "eager",
                "requestTimeoutMs": 30000,
                "debug": true
            }"#,
        )
        .expect("writer entry");
        let resolved = ResolvedIdentity::verbatim(&writer);
        assert_eq!(writer_pre_image(&writer, &resolved), UPSTREAM_PRE_IMAGE);
        assert_eq!(compute_server_hash(&writer, &resolved), UPSTREAM_DIGEST);
    }

    /// The third `lenient` divergence, and the one that used to be worst-behaved: on a non-string
    /// `env`/`headers` member the two crates returned OPPOSITE cache-validity answers, not merely
    /// different digests. They now give the same answer, and it is upstream's.
    ///
    /// Measured on node 22 @ v2.26.1: `computeServerHash({command:"x",env:{K:5}})` THROWS
    /// `value.startsWith is not a function`, `{command:"x",headers:{K:null}}` THROWS
    /// `Cannot read properties of null (reading 'startsWith')`, and a non-string member in
    /// `requestHeadersCommand.env` throws the same way — `isServerCacheValid` catches every one of
    /// them and returns `false`. This reader always reproduced that. The writer held `env`/`headers`
    /// as `Option<BTreeMap<String, String>>` behind `deserialize_with = "lenient"`, which dropped
    /// the whole map when any member failed to fit — so it hashed `"env":undefined`, produced a
    /// digest, and called the entry VALID.
    ///
    /// `cyrup_mcp::config::StringRecord` is the fix: it keeps the string members for every consumer
    /// *and* the throw for the hash, and `ResolvedIdentity::resolve` raises it. This is the positive
    /// form of a test that used to assert the two sides disagree.
    #[test]
    fn a_non_string_record_member_makes_both_crates_refuse_the_hash() {
        let home = Path::new("/home/u");
        let env = |_: &str| None;
        let writer_env: cyrup_mcp::credentials::EnvFn = std::sync::Arc::new(|_: &str| None);

        for (json, message) in [
            (
                r#"{"command":"x","env":{"K":5}}"#,
                "value.startsWith is not a function",
            ),
            (
                r#"{"command":"x","headers":{"K":null}}"#,
                "Cannot read properties of null (reading 'startsWith')",
            ),
            (
                r#"{"url":"https://api.example.com/mcp",
                    "requestHeadersCommand":{"command":"sign","env":{"K":5}}}"#,
                "value.startsWith is not a function",
            ),
        ] {
            // The reader refuses to hash it at all — upstream's throw.
            let reader: ServerEntry = serde_json::from_str(json).expect("reader entry");
            assert_eq!(
                server_identity_pre_image_with(&reader, &env, home)
                    .expect_err(json)
                    .to_string(),
                message,
                "{json}"
            );

            // …and so does the writer, with the same sentence.
            let writer: WriterServerEntry = serde_json::from_str(json).expect("writer entry");
            assert_eq!(
                ResolvedIdentity::resolve(&writer, &writer_env, home)
                    .expect_err(json)
                    .to_string(),
                message,
                "{json}"
            );

            // The consequence that actually matters: `isServerCacheValid` answers `false` on BOTH
            // sides, for an entry whose stamped hash could not have come from anywhere.
            let entry = ServerCacheEntry {
                config_hash: Some("whatever".to_string()),
                cached_at: Some(crate::time::now_epoch_millis()),
                ..ServerCacheEntry::default()
            };
            assert!(
                !is_server_cache_valid_with_age(&entry, &reader, 0),
                "{json}"
            );
            assert!(
                cyrup_mcp::dirs::try_compute_server_hash(&writer, &writer_env, home).is_err(),
                "{json}"
            );
        }

        // And the string members still reach every consumer — the map is not dropped, only the
        // digest is refused.
        let mixed: WriterServerEntry =
            serde_json::from_str(r#"{"command":"x","env":{"GOOD":"1","BAD":5}}"#)
                .expect("writer entry");
        let record = mixed.env.as_ref().expect("the map survives");
        assert_eq!(record.get("GOOD").map(String::as_str), Some("1"));
        assert_eq!(record.len(), 1, "only the string members are usable");
        assert_eq!(
            record.unhashable(),
            Some("value.startsWith is not a function")
        );
    }

    /// The `protocolVersion` digest divergence, closed and pinned against upstream's own digest.
    ///
    /// Upstream hashes the key verbatim (`metadata-cache.ts:104`) and `config.ts` validates it not
    /// at all; `Invalid MCP protocolVersion` is thrown at CONNECT time, long after the digest. This
    /// reader always held the field raw and so always matched upstream. The writer typed it behind
    /// `deserialize_with = "lenient"`, which silently dropped any value its enum rejected, and
    /// `ProtocolVersionSetting` knew only `"legacy" | "auto" | "2026-07-28"`.
    ///
    /// `"2025-06-18"` is a real MCP protocol revision and is exactly the shape of value a user pins.
    /// For such a server the two sides hashed different pre-images, so `is_server_cache_valid`
    /// rejected every entry and the server re-discovered its whole surface every session —
    /// silently, and forever. It failed SAFE (a re-discovery, never a wrong tool), which is
    /// precisely why it survived two separate audits without anything visibly breaking.
    ///
    /// `ProtocolVersionSetting::Other` closes it. The constants are upstream's own, from node 22 @
    /// `v2.26.1`, and include `socket`. **The deserialiser still validates nothing** — the throw
    /// moved to connect, where upstream performs it; see
    /// `cyrup_mcp::runtime`'s `wire_tests::an_unknown_revision_throws_upstreams_sentence_at_connect`.
    #[test]
    fn a_protocol_revision_the_writer_used_to_reject_now_agrees_on_the_digest() {
        const JSON: &str =
            r#"{"url":"https://api.example.com/mcp","protocolVersion":"2025-06-18"}"#;
        const UPSTREAM_PRE_IMAGE: &str = concat!(
            r#"{"args":undefined,"auth":undefined,"bearerToken":undefined,"#,
            r#""bearerTokenEnv":undefined,"command":undefined,"cwd":undefined,"env":undefined,"#,
            r#""excludeTools":undefined,"exposeResources":undefined,"headers":undefined,"#,
            r#""includeTools":undefined,"protocolVersion":"2025-06-18","#,
            r#""requestHeadersCommand":undefined,"socket":undefined,"#,
            r#""url":"https://api.example.com/mcp"}"#
        );
        const UPSTREAM_DIGEST: &str =
            "9825a7ed2a651688c432bdab4dbbf2139581f641cad0c97ee3052cc64336ec81";
        let env = |_: &str| None;
        let home = Path::new("/home/u");

        let reader: ServerEntry = serde_json::from_str(JSON).expect("reader entry");
        let ours = server_identity_pre_image_with(&reader, &env, home).expect("reader pre-image");

        let writer: WriterServerEntry = serde_json::from_str(JSON).expect("writer entry");
        let writer_env: cyrup_mcp::credentials::EnvFn = std::sync::Arc::new(|_: &str| None);
        let resolved =
            ResolvedIdentity::resolve(&writer, &writer_env, home).expect("writer resolve");
        let theirs = writer_pre_image(&writer, &resolved);

        // Both keep what the user wrote, and it is what upstream keeps.
        assert!(ours.contains(r#""protocolVersion":"2025-06-18""#), "{ours}");
        assert!(
            theirs.contains(r#""protocolVersion":"2025-06-18""#),
            "{theirs}"
        );
        assert_eq!(
            ours, theirs,
            "if these differ, the passthrough arm regressed"
        );
        assert_eq!(ours, UPSTREAM_PRE_IMAGE);
        assert_eq!(
            compute_mcp_server_hash(&reader).expect("hashable"),
            UPSTREAM_DIGEST
        );
        assert_eq!(compute_server_hash(&writer, &resolved), UPSTREAM_DIGEST);
    }

    /// The `auth` half of the same divergence, and its own upstream-generated vector.
    ///
    /// `auth` is hashed verbatim (`metadata-cache.ts:103`) and validated nowhere; every consumer is
    /// a `===` comparison an unknown value simply fails. Behind `lenient`, the writer's two-variant
    /// `AuthMode` turned `auth: "basic"` into `None` and hashed `"auth":undefined`, while this
    /// reader — holding the field raw, as upstream does — hashed the value. `AuthMode::Other` closes
    /// it. Constants from node 22 @ `v2.26.1`, `socket` included.
    #[test]
    fn an_auth_value_the_writer_used_to_reject_now_agrees_on_the_digest() {
        const JSON: &str = r#"{"url":"https://api.example.com/mcp","auth":"basic"}"#;
        const UPSTREAM_DIGEST: &str =
            "0926c8b8e6711e6d59143d0a409ea51a3ef76a1006057ffa28d4be20835137b8";
        let home = Path::new("/home/u");

        let reader: ServerEntry = serde_json::from_str(JSON).expect("reader entry");
        let writer: WriterServerEntry = serde_json::from_str(JSON).expect("writer entry");
        let writer_env: cyrup_mcp::credentials::EnvFn = std::sync::Arc::new(|_: &str| None);
        let resolved =
            ResolvedIdentity::resolve(&writer, &writer_env, home).expect("writer resolve");
        let theirs = writer_pre_image(&writer, &resolved);

        assert!(theirs.contains(r#""auth":"basic""#), "{theirs}");
        assert_eq!(
            server_identity_pre_image_with(&reader, &|_: &str| None, home).expect("hashable"),
            theirs
        );
        assert_eq!(compute_server_hash(&writer, &resolved), UPSTREAM_DIGEST);
        assert_eq!(
            compute_mcp_server_hash(&reader).expect("hashable"),
            UPSTREAM_DIGEST
        );

        // `"oauth"`, `"bearer"` and the two booleans still land on the arms that have meaning, so
        // the passthrough widened nothing: `Other` catches only what those reject.
        for (json, expected) in [
            (
                r#"{"auth":"oauth"}"#,
                cyrup_mcp::config::AuthMode::Named(cyrup_mcp::config::AuthKind::Oauth),
            ),
            (
                r#"{"auth":"bearer"}"#,
                cyrup_mcp::config::AuthMode::Named(cyrup_mcp::config::AuthKind::Bearer),
            ),
            (
                r#"{"auth":false}"#,
                cyrup_mcp::config::AuthMode::Disabled(false),
            ),
        ] {
            let parsed: WriterServerEntry = serde_json::from_str(json).expect("writer entry");
            assert_eq!(parsed.auth, Some(expected), "{json}");
        }
    }

    /// The cross-crate golden vector, asserted here and in
    /// `cyrup_mcp::dirs::tests::golden_vector_stdio_server`.
    ///
    /// **Upstream-generated, and no longer carrying a caveat.** Both constants are upstream's own
    /// `stableStringify` + `computeServerHash` run on node 22 against `tmp/pi-mcp-adapter` at tag
    /// `v2.26.1` (`fafae21`), and they now **include the `socket` key** — so they are byte-compatible
    /// with pi as well as with `cyrup_mcp::dirs`. While the key was missing this vector read
    /// `4dd46c1f…`, a digest only cyrup produced.
    ///
    /// The cross-crate test above proves the two implementations agree; this proves *what* they
    /// agree on. Note what a plain stdio server's pre-image is mostly made of: ten `undefined`
    /// tokens. That is the whole of MCP-142 in one string.
    #[test]
    fn pre_image_matches_the_upstream_generated_golden_vector() {
        let entry: ServerEntry = serde_json::from_str(
            r#"{
                "command": "npx",
                "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"],
                "env": { "NODE_ENV": "production", "API_TOKEN": "s3cret" },
                "cwd": "/home/u/work",
                "exposeResources": false,
                "excludeTools": ["danger_*"],
                "lifecycle": "eager",
                "requestTimeoutMs": 30000,
                "debug": true
            }"#,
        )
        .expect("entry");
        assert_eq!(
            server_identity_pre_image(&entry).expect("hashable"),
            concat!(
                r#"{"args":["-y","@modelcontextprotocol/server-filesystem","/tmp"],"#,
                r#""auth":undefined,"bearerToken":undefined,"bearerTokenEnv":undefined,"#,
                r#""command":"npx","cwd":"/home/u/work","#,
                r#""env":{"API_TOKEN":"s3cret","NODE_ENV":"production"},"#,
                r#""excludeTools":["danger_*"],"exposeResources":false,"headers":undefined,"#,
                r#""includeTools":undefined,"inheritEnv":true,"literalEnv":false,"#,
                r#""protocolVersion":undefined,"#,
                r#""requestHeadersCommand":undefined,"socket":undefined,"url":undefined}"#
            )
        );
        assert_eq!(
            compute_mcp_server_hash(&entry).expect("hashable"),
            "88e9e4de41703ec17c2eaf7372dd79f0befb20383d246cd7d80726466e588158"
        );

        // The HTTP half, which pins the two enum-valued keys and a non-empty `includeTools` next to
        // an EMPTY `excludeTools` — `[]` is not absent, and hashing it as absent would let an edit
        // that empties the list go unnoticed.
        let http: ServerEntry = serde_json::from_str(
            r#"{
                "url": "https://api.example.com/mcp",
                "headers": { "X-Api-Key": "k", "Accept": "application/json" },
                "auth": "bearer",
                "protocolVersion": "2026-07-28",
                "bearerToken": "!tok",
                "bearerTokenEnv": "TOK_ENV",
                "exposeResources": true,
                "includeTools": ["a", "b"],
                "excludeTools": []
            }"#,
        )
        .expect("http entry");
        assert_eq!(
            compute_mcp_server_hash(&http).expect("hashable"),
            "5ee9972ca350254322d2c8aa519f273144f1f80b256e1cfce5a1af21e3e75970"
        );
    }

    /// The differential table: one fixture set, three implementations, one digest each.
    ///
    /// Every constant below is `computeServerHash(definition)` evaluated on node 22 against
    /// `tmp/pi-mcp-adapter` at tag `v2.26.1` (`fafae21`), with `HOME=/home/u` and no other variable
    /// set — **upstream's answer**, `socket` included. The test asserts that this reader and
    /// `cyrup_mcp::dirs` both reproduce it. It exists because the four divergences this wave closed
    /// were each invisible on the *other* implementations' fixtures: a table that only ever compared
    /// reader against writer agreed happily while both were one key away from pi.
    ///
    /// The rows are chosen for the edges, not the middle: an **empty** map (`{}` is not `undefined`),
    /// an explicit JSON `null` on `auth` (which `null` renders as, and `undefined` does not), the
    /// tolerated `auth: true`, an `auth` that is an object, a numeric `protocolVersion`, and an `env`
    /// carrying non-ASCII and both characters `JSON.stringify` escapes.
    #[test]
    fn reader_writer_and_upstream_agree_across_the_edge_cases() {
        const HOME: &str = "/home/u";
        for (json, upstream_digest) in [
            (
                r#"{"command":"x","env":{}}"#,
                "93046ece6ccae8270acbd385e947016c20760cfe7cacc5f88b20a022d7e143c5",
            ),
            (
                r#"{"command":"x","auth":null}"#,
                "57e03e32625b22d3a4d3a0c052c24ae9dcfa40759032e5a8285bd9695e93fc54",
            ),
            (
                r#"{"command":"x","auth":true}"#,
                "fa05f61bc3910c27d1447474b36b01b1110f5766a1fd03bc738003c7112ad27e",
            ),
            (
                r#"{"command":"x","auth":{"mode":"custom"}}"#,
                "dabea54780b036066ec368718c772c00e559d294c056bbd7440434bf57876f3d",
            ),
            (
                r#"{"command":"x","protocolVersion":5}"#,
                "98edc18400c18cd86ab7a6fbe80ebb1db1bb281a5ec1dfb4d436ea03aff9e6ba",
            ),
            (
                r#"{"command":"x","protocolVersion":"auto"}"#,
                "02ef0cb7d90b296d2e0dffcabe2281aa70704ef26f49e12f030af4298fdbf756",
            ),
            (
                r#"{"url":"https://a.example/mcp","headers":{}}"#,
                "2a32f29f637d9dfda066a90f3c4991bf25c5fcea8d9f8d17f92924328a7f1a27",
            ),
            (
                "{\"command\":\"x\",\"env\":{\"K\":\"café ☃\",\"Q\":\"a\\\"b\\nc\"}}",
                "c92faa719540b20e1748e4f5d0a658361a97ee09ce816327b67496718ee1f82c",
            ),
        ] {
            let reader: ServerEntry = serde_json::from_str(json).expect("reader entry");
            let writer: WriterServerEntry = serde_json::from_str(json).expect("writer entry");
            let reader_env = |_: &str| None;
            let writer_env: cyrup_mcp::credentials::EnvFn = std::sync::Arc::new(|_: &str| None);
            let resolved = ResolvedIdentity::resolve(&writer, &writer_env, Path::new(HOME))
                .expect("writer resolve");

            let ours = server_identity_pre_image_with(&reader, &reader_env, Path::new(HOME))
                .expect("reader pre-image");
            assert_eq!(ours, writer_pre_image(&writer, &resolved), "{json}");
            assert_eq!(
                compute_mcp_server_hash_with(&reader, &reader_env, Path::new(HOME))
                    .expect("hashable"),
                upstream_digest,
                "reader disagrees with upstream on {json}\n  pre-image: {ours}"
            );
            assert_eq!(
                compute_server_hash(&writer, &resolved),
                upstream_digest,
                "writer disagrees with upstream on {json}"
            );
        }
    }

    /// `SUBA-156` / `MCP-594` — the two stdio-only members `34df4ed` (#687) spread into the
    /// identity, asserted **reader against writer against upstream** because all three have to
    /// agree for a cache entry to be usable at all.
    ///
    /// Every digest is upstream's own `computeServerHash` at `v5.0.0` on node 22, against a tree
    /// materialised from the tag.
    #[test]
    fn the_two_stdio_identity_keys_agree_reader_writer_and_upstream() {
        for (json, upstream_digest) in [
            // absent and `inheritEnv: true` are ONE value: `definition.inheritEnv !== false`.
            (
                r#"{"command":"npx"}"#,
                "03a3467c8d7238a64101165af9c7a4b80c0cf551cb74665588ef3207245d4baa",
            ),
            (
                r#"{"command":"npx","inheritEnv":true}"#,
                "03a3467c8d7238a64101165af9c7a4b80c0cf551cb74665588ef3207245d4baa",
            ),
            // and an explicit `false` moves the digest, which is what evicts the stale tool list.
            (
                r#"{"command":"npx","inheritEnv":false}"#,
                "9e07ef2b4f531bf53aa5cd5cea2042605a63973d49ef79898b6e4cbb302676f6",
            ),
            // `literalEnv: true` keeps `${HOME}` unexpanded, because that is what the child gets.
            (
                r#"{"command":"npx","env":{"A":"${HOME}/x"},"literalEnv":true}"#,
                "111266725036f9f88ae30630f61d508d043999296ed9bc49b078fc9e79268795",
            ),
            // The literal arm never runs `interpolateEnvRecord`, so a non-string member is NOT the
            // TypeError it would otherwise be: `{"A":1}` hashes as `{"A":1}`.
            (
                r#"{"command":"npx","env":{"A":1,"B":"x"},"literalEnv":true}"#,
                "2047af925b44a8b7e835e980dd3ee1a307d3802a1639b0f6564baaaebaeadcec",
            ),
            // Both keys are spread in behind `isStdio`, so on an HTTP entry they are not identity
            // at all — the same digest as the bare URL below.
            (
                r#"{"url":"https://a.example/mcp","inheritEnv":false,"literalEnv":true}"#,
                "4b31711a3be6bf6e72dc900046222a8b33fb1a4ee2575d4a6b0c282d1acdabf2",
            ),
            (
                r#"{"url":"https://a.example/mcp"}"#,
                "4b31711a3be6bf6e72dc900046222a8b33fb1a4ee2575d4a6b0c282d1acdabf2",
            ),
        ] {
            let reader: ServerEntry = serde_json::from_str(json).expect("reader entry");
            let writer: WriterServerEntry = serde_json::from_str(json).expect("writer entry");
            let reader_env = |_: &str| None;
            let writer_env: cyrup_mcp::credentials::EnvFn = std::sync::Arc::new(|_: &str| None);
            let resolved = ResolvedIdentity::resolve(&writer, &writer_env, Path::new("/home/u"))
                .expect("the literal arm does not throw");

            let ours = server_identity_pre_image_with(&reader, &reader_env, Path::new("/home/u"))
                .expect("hashable");
            assert_eq!(ours, writer_pre_image(&writer, &resolved), "{json}");
            assert_eq!(
                compute_mcp_server_hash_with(&reader, &reader_env, Path::new("/home/u"))
                    .expect("hashable"),
                upstream_digest,
                "reader disagrees with upstream on {json}\n  pre-image: {ours}"
            );
            assert_eq!(
                compute_server_hash(&writer, &resolved),
                upstream_digest,
                "writer disagrees with upstream on {json}"
            );
            // Stdio-only, checked on the pre-image rather than inferred from the digest.
            assert_eq!(
                ours.contains("\"inheritEnv\":"),
                reader.command.is_some(),
                "{json}"
            );
            assert_eq!(
                ours.contains("\"literalEnv\":"),
                reader.command.is_some(),
                "{json}"
            );
        }
    }

    /// MCP-142 pinned at the token level and at the digest level.
    ///
    /// `stable_stringify` mapped `Value::Null => "null"` and had no way to say `undefined` at all,
    /// so the empty definition — fifteen absent fields — hashed as fifteen `null`s. This is the
    /// case where the divergence is total: every single key disagreed with the writer. The digest is
    /// upstream's own, from node 22 @ `v2.26.1`, and includes `socket` (it read `671c1578…` while
    /// the key was missing).
    #[test]
    fn an_absent_field_is_undefined_and_an_explicit_null_is_null() {
        assert_eq!(
            stable_stringify(&HashValue::Object(vec![
                ("b".to_string(), HashValue::Undefined),
                ("a".to_string(), HashValue::Null),
            ])),
            "{\"a\":null,\"b\":undefined}"
        );
        // An `undefined` ELEMENT survives in an array, where `JSON.stringify` would write `null`.
        assert_eq!(
            stable_stringify(&HashValue::Array(vec![
                HashValue::Number(1.0),
                HashValue::Undefined,
                HashValue::Null,
            ])),
            "[1,undefined,null]"
        );

        let empty = ServerEntry::default();
        let pre_image = server_identity_pre_image(&empty).expect("hashable");
        assert!(!pre_image.contains("null"), "{pre_image}");
        assert_eq!(pre_image.matches("undefined").count(), 15, "{pre_image}");
        assert_eq!(
            compute_mcp_server_hash(&empty).expect("hashable"),
            "a04128961dff1d77f5ea95dd5ddb01415888636efe2d32cf950c78b34e54c3fa"
        );
        let writer_empty = WriterServerEntry::default();
        assert_eq!(
            compute_mcp_server_hash(&empty).expect("hashable"),
            compute_server_hash(&writer_empty, &ResolvedIdentity::verbatim(&writer_empty))
        );
    }

    /// The three keys MCP-141 added: editing any one of them must change the digest, or a config
    /// edit leaves a stale tool list looking valid. Each of these three assertions failed before.
    #[test]
    fn the_three_added_identity_keys_evict_the_cache() {
        let base: ServerEntry = serde_json::from_str(r#"{ "command": "x" }"#).expect("base");
        for changed_json in [
            r#"{ "command": "x", "protocolVersion": "auto" }"#,
            r#"{ "command": "x", "includeTools": ["a"] }"#,
            r#"{ "command": "x", "requestHeadersCommand": { "command": "sign" } }"#,
        ] {
            let changed: ServerEntry = serde_json::from_str(changed_json).expect("changed");
            assert_ne!(
                compute_mcp_server_hash(&base).expect("hashable"),
                compute_mcp_server_hash(&changed).expect("hashable"),
                "{changed_json}"
            );
            let writer_base: WriterServerEntry =
                serde_json::from_str(r#"{ "command": "x" }"#).expect("writer base");
            let writer_changed: WriterServerEntry =
                serde_json::from_str(changed_json).expect("writer changed");
            assert_eq!(
                compute_mcp_server_hash(&changed).expect("hashable"),
                compute_server_hash(
                    &writer_changed,
                    &ResolvedIdentity::verbatim(&writer_changed)
                ),
                "{changed_json}"
            );
            assert_eq!(
                compute_mcp_server_hash(&base).expect("hashable"),
                compute_server_hash(&writer_base, &ResolvedIdentity::verbatim(&writer_base))
            );
        }
    }

    /// `url` is hashed **resolved**, not as written (MCP-141's fourth gap) — the property that makes
    /// the cache track an `$API_HOST` change. `CYRUP_HOME`/`HOME` is always set in this process, so
    /// it is the one variable a hermetic test can rely on.
    #[test]
    fn the_url_is_hashed_after_interpolation() {
        // Windows has no `HOME`, and always a `COMPUTERNAME`.
        let name = if cfg!(windows) {
            "COMPUTERNAME"
        } else {
            "HOME"
        };
        let literal: ServerEntry = serde_json::from_value(serde_json::json!({
            "url": format!("https://x.example/${{{name}}}/mcp"),
        }))
        .expect("literal");
        let pre_image = server_identity_pre_image(&literal).expect("hashable");
        assert!(!pre_image.contains(&format!("${{{name}}}")), "{pre_image}");
        let home = std::env::var(name).unwrap_or_default();
        assert!(
            pre_image.contains(&format!("https://x.example/{home}/mcp")),
            "{pre_image}"
        );
    }

    /// MCP-370's shared table: the same `(server, tool, mode)` triples through this module's
    /// formatter and through `cyrup_mcp::registration`'s — the one that actually names the
    /// registered tool. Hyphens, a non-ASCII code point, a dotted tool name, the `-mcp` suffix, and
    /// all four modes.
    ///
    /// Before this change three of the four modes produced the wrong name for any hyphenated server
    /// and the fourth mode did not exist, so this table could not even be written.
    #[test]
    fn reader_and_writer_agree_on_every_prefix_mode() {
        let modes = [
            (ToolPrefix::Server, WriterToolPrefix::Server),
            (ToolPrefix::None, WriterToolPrefix::None),
            (ToolPrefix::Short, WriterToolPrefix::Short),
            (ToolPrefix::Mcp, WriterToolPrefix::Mcp),
        ];
        for (server, tool) in [
            ("chrome-devtools", "take_screenshot"),
            ("linear-mcp", "list_issues"),
            ("github", "search.repositories"),
            ("naïve", "click"),
            ("mcp", "ping"),
        ] {
            for (reader_mode, writer_mode) in modes {
                assert_eq!(
                    get_server_prefix(server, reader_mode),
                    cyrup_mcp::registration::server_prefix(server, writer_mode),
                    "prefix {server} / {reader_mode:?}"
                );
                assert_eq!(
                    format_tool_name(tool, server, reader_mode),
                    cyrup_mcp::registration::format_tool_name(tool, server, writer_mode),
                    "name {server}/{tool} / {reader_mode:?}"
                );
            }
        }
        // Spelled out, so the table above cannot agree on something wrong in both crates.
        assert_eq!(
            format_tool_name("take_screenshot", "chrome-devtools", ToolPrefix::Server),
            "chrome-devtools_take_screenshot"
        );
        assert_eq!(
            format_tool_name("list_issues", "linear-mcp", ToolPrefix::Mcp),
            "mcp__linear-mcp_list_issues"
        );
        // `sanitizeServerPrefix` hex-escapes what it cannot keep: `ï` is U+00EF.
        assert_eq!(get_server_prefix("naïve", ToolPrefix::Server), "na_ef_ve");
        // …and `formatToolName` folds dots in the TOOL name, hyphens survive.
        assert_eq!(
            format_tool_name("search.repositories", "github", ToolPrefix::Server),
            "github_search_repositories"
        );
        assert_eq!(
            format_tool_name("web-search", "github", ToolPrefix::Server),
            "github_web-search"
        );
    }

    /// The whole contract, end to end: `cyrup-mcp` writes `mcp-cache.json` — its own
    /// `ServerCacheEntry`, its own `configHash` — and this resolver reads it.
    ///
    /// This is the production failure the four units describe. Before the change the entry was
    /// rejected outright by `is_server_cache_valid` (the digests could not match), so the selector
    /// expanded to nothing; and had it matched, the resource tool would have come out as
    /// `browser_mcp_get_console_logs` — a name `cyrup_mcp::registration` never registers.
    #[test]
    fn a_cache_written_by_cyrup_mcp_resolves_through_this_reader() {
        let fixture = make_fixture();
        // `includeTools` participates in the digest (MCP-141) **and** is now applied by this
        // resolver (`isToolAllowed`, MCP-370), which is why only the cached tool it admits appears
        // below: `click` is a current candidate of the tool `click`, while the resource tool's
        // current set is `{read_console_logs, browser-mcp_read_console_logs,
        // browser_read_console_logs, mcp__browser-mcp_read_console_logs}` and its legacy set adds
        // only `_`-folded variants — none of which is `click` or `navigate`.
        let definition = serde_json::json!({
            "command": "npx",
            "args": ["browser-mcp"],
            "protocolVersion": "auto",
            "includeTools": ["click", "navigate"]
        });
        write_json(
            &fixture.agent_dir.join("mcp.json"),
            &serde_json::json!({ "mcpServers": { "browser-mcp": definition } }),
        );

        let writer_entry: WriterServerEntry =
            serde_json::from_value(definition).expect("writer entry");
        let mut cache = cyrup_mcp::dirs::MetadataCache::default();
        cache.servers.insert(
            "browser-mcp".to_string(),
            cyrup_mcp::dirs::ServerCacheEntry {
                config_hash: compute_server_hash(
                    &writer_entry,
                    &ResolvedIdentity::verbatim(&writer_entry),
                ),
                tools: vec![cyrup_mcp::dirs::CachedTool {
                    name: "click".to_string(),
                    ..cyrup_mcp::dirs::CachedTool::default()
                }],
                resources: vec![cyrup_mcp::dirs::CachedResource {
                    uri: "resource://console".to_string(),
                    name: "Console Logs".to_string(),
                    ..cyrup_mcp::dirs::CachedResource::default()
                }],
                cached_at: crate::time::now_epoch_millis(),
                ..cyrup_mcp::dirs::ServerCacheEntry::default()
            },
        );
        cyrup_mcp::dirs::save_metadata_cache(&fixture.agent_dir.join("mcp-cache.json"), &cache)
            .expect("save cache");

        let resolved = resolve(&fixture, &["browser-mcp"]);
        assert_eq!(resolved, vec!["browser-mcp_click".to_string()]);
        // …and that is exactly the name the writer would register for the same metadata.
        assert_eq!(
            resolved,
            vec![cyrup_mcp::registration::format_tool_name(
                "click",
                "browser-mcp",
                WriterToolPrefix::Server
            )]
        );
        // The same fixture read through the writer's own `isToolAllowed` agrees, tool for tool:
        // `click` in, the resource tool out.
        assert!(cyrup_mcp::registration::is_tool_allowed(
            "click",
            "browser-mcp",
            WriterToolPrefix::Server,
            Some(&["click".to_string(), "navigate".to_string()]),
            None,
            None,
        ));
        assert!(!cyrup_mcp::registration::is_tool_allowed(
            "read_console_logs",
            "browser-mcp",
            WriterToolPrefix::Server,
            Some(&["click".to_string(), "navigate".to_string()]),
            None,
            None,
        ));
    }

    /// The fixture environment every resolved vector below was generated against, and the `homedir()`
    /// the node run saw (`process.env.HOME = "/home/u"`, asserted by printing `homedir()`).
    fn vector_env(name: &str) -> Option<String> {
        match name {
            "HOST" => Some("a.example".to_string()),
            "TOK_ENV" => Some("from-env".to_string()),
            "A" => Some("1".to_string()),
            "B" => Some("2".to_string()),
            "C" => Some("3".to_string()),
            "A_B" => None,
            "CHAIN" => Some("$env:B".to_string()),
            "CHAIN2" => Some("{env:C}".to_string()),
            "café" => Some("unicode".to_string()),
            _ => None,
        }
    }

    fn vector_home() -> PathBuf {
        PathBuf::from("/home/u")
    }

    /// MCP-143 — `interpolateEnvVars`'s **three** chained passes.
    ///
    /// Every expectation below is the literal output of upstream's own `interpolateEnvVars`
    /// (`utils.ts:74` @ v2.26.1) run on node 22 with `A=1 B=2 C=3` and `café=unicode` set; nothing
    /// here is reasoned about. Three of them are worth naming:
    ///
    /// * `"a${A}-b$env:B-c{env:C}-d"` needs the third pass, which this function did not have. (The
    ///   version of this case in 13c's MCP-143 text, `"a${A}b$env:Bc{env:C}d"` → `"a1b2c3d"`, is
    ///   **wrong**: `\w+` is greedy, so `$env:Bc` names the unset variable `Bc` and node actually
    ///   returns `"a1b3d"`. Measured, not argued.)
    /// * `"${CHAIN}"` with `CHAIN="$env:B"` resolves to `"2"` — pass 2 runs over pass 1's output.
    /// * `"$env:café"` resolves to `"é"`: JavaScript's `\w` is ASCII-only, so the name is `caf`.
    ///   Rust's `regex` makes `\w` Unicode-aware, which is why the writer spells the class out and
    ///   why this module's `is_word_char` is ASCII.
    #[test]
    fn interpolate_env_vars_expands_all_three_forms() {
        let cases = [
            ("a${A}b", "a1b"),
            ("$env:A", "1"),
            ("{env:A}", "1"),
            ("a${A}-b$env:B-c{env:C}-d", "a1-b2-c3-d"),
            ("a${A}b$env:Bc{env:C}d", "a1b3d"),
            ("${NOPE}", ""),
            ("$env:NOPE", ""),
            ("{env:NOPE}", ""),
            ("{env:}", "{env:}"),
            ("{env:-}", "{env:-}"),
            ("${}", "${}"),
            ("$env:", "$env:"),
            ("{env:A", "{env:A"),
            ("env:A}", "env:A}"),
            ("${A}${B}{env:C}", "123"),
            ("{env:A}{env:B}", "12"),
            ("$ENV:A", "$ENV:A"),
            ("{ENV:A}", "{ENV:A}"),
            ("${A_B}", ""),
            ("prefix{env:A}suffix", "prefix1suffix"),
            ("${CHAIN}", "2"),
            ("${CHAIN2}", "3"),
            ("${café}", "${café}"),
            ("$env:café", "é"),
            ("{env:café}", "{env:café}"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                interpolate_env_vars(input, &vector_env),
                expected,
                "input {input:?}"
            );
        }
    }

    /// MCP-144 — `interpolateSecretExpression`'s three arms, and the two call sites that bypassed
    /// it.
    ///
    /// `!!x` drops exactly **one** `!` (so `!!!x` becomes `!!x`), a bare `!` is returned verbatim
    /// and never executed, and anything else interpolates. All four outputs are node-measured
    /// through upstream's `interpolateEnvRecord`.
    #[test]
    fn the_secret_expression_grammar_covers_both_hashed_call_sites() {
        assert_eq!(
            interpolate_secret_expression("!!${HOST}", &vector_env),
            "!a.example"
        );
        assert_eq!(
            interpolate_secret_expression("!op read x", &vector_env),
            "!op read x"
        );
        assert_eq!(interpolate_secret_expression("!!!x", &vector_env), "!!x");
        assert_eq!(
            interpolate_secret_expression("{env:HOST}", &vector_env),
            "a.example"
        );

        // Call site 1 — `env` / `headers`.
        let values = BTreeMap::from([
            (
                "ESCAPED".to_string(),
                Value::String("!!${HOST}".to_string()),
            ),
            (
                "MARKER".to_string(),
                Value::String("!op read x".to_string()),
            ),
        ]);
        assert_eq!(
            interpolate_env_record(Some(&values), &vector_env).expect("all strings"),
            HashValue::Object(vec![
                (
                    "ESCAPED".to_string(),
                    HashValue::String("!a.example".to_string())
                ),
                (
                    "MARKER".to_string(),
                    HashValue::String("!op read x".to_string())
                ),
            ])
        );

        // Call site 2 — `bearerToken`.
        let escaped: ServerEntry =
            serde_json::from_str(r#"{ "bearerToken": "!!${HOST}" }"#).expect("entry");
        assert_eq!(
            resolve_bearer_token(&escaped, &vector_env).as_deref(),
            Some("!a.example")
        );
        let marker: ServerEntry =
            serde_json::from_str(r#"{ "bearerToken": "!op read tok" }"#).expect("entry");
        assert_eq!(
            resolve_bearer_token(&marker, &vector_env).as_deref(),
            Some("!op read tok")
        );
        // An empty `bearerTokenEnv` is falsy upstream, so it supplies nothing.
        let empty: ServerEntry =
            serde_json::from_str(r#"{ "bearerTokenEnv": "" }"#).expect("entry");
        assert_eq!(resolve_bearer_token(&empty, &vector_env), None);
    }

    /// The whole-identity cross-crate vector with every resolver exercised at once: all three
    /// interpolation forms (MCP-143), the `!!` escape and the `!` marker (MCP-144), a `~`-prefixed
    /// and interpolated `cwd`, an interpolated `url`, and a `bearerToken` supplied by
    /// `bearerTokenEnv`.
    ///
    /// This is the fixture the *previous* wave could not write: `ResolvedIdentity::verbatim` was the
    /// writer's only constructor, so anything carrying a token made the two sides disagree by
    /// construction. `ResolvedIdentity::resolve` (MCP-141 leg (b)) is what makes it assertable.
    ///
    /// **Provenance, stated exactly.** Both constants are upstream's, produced by running
    /// `computeServerHash` on node 22 against `tmp/pi-mcp-adapter` at tag `v2.26.1` (`fafae21`), and
    /// they **include `socket`** — so `ac61954a…` is the digest a stock `pi-mcp-adapter` computes
    /// for this definition, not merely the one cyrup computes. The pre-image came from running
    /// upstream's own `stableStringify` over `computeServerHash`'s identity literal, built from
    /// upstream's real resolvers, and was proved faithful by asserting
    /// `sha256(preImage) === computeServerHash(definition)` against upstream's exported function on
    /// the same run. While the key was missing this vector read `c273715e…`.
    #[test]
    fn reader_and_writer_agree_once_every_resolver_actually_runs() {
        const DEFINITION: &str = r#"{
            "command": "npx",
            "args": ["-y", "srv"],
            "env": {
                "PLAIN": "p",
                "INTERP": "${HOST}",
                "BRACE": "{env:HOST}",
                "DOLLAR": "$env:HOST",
                "ESCAPED": "!!${HOST}",
                "MARKER": "!op read x"
            },
            "cwd": "~/work/${HOST}",
            "url": "https://${HOST}/mcp",
            "headers": { "X-Host": "{env:HOST}", "X-Lit": "!keep" },
            "bearerTokenEnv": "TOK_ENV",
            "exposeResources": false,
            "includeTools": ["a"],
            "excludeTools": ["b"]
        }"#;
        const PRE_IMAGE: &str = concat!(
            r#"{"args":["-y","srv"],"auth":undefined,"bearerToken":"from-env","#,
            r#""bearerTokenEnv":"TOK_ENV","command":"npx","cwd":"/home/u/work/a.example","#,
            r#""env":{"BRACE":"a.example","DOLLAR":"a.example","ESCAPED":"!a.example","#,
            r#""INTERP":"a.example","MARKER":"!op read x","PLAIN":"p"},"#,
            r#""excludeTools":["b"],"exposeResources":false,"#,
            r#""headers":{"X-Host":"a.example","X-Lit":"!keep"},"includeTools":["a"],"#,
            r#""inheritEnv":true,"literalEnv":false,"#,
            r#""protocolVersion":undefined,"requestHeadersCommand":undefined,"#,
            r#""socket":undefined,"url":"https://a.example/mcp"}"#
        );
        const DIGEST: &str = "b0b72bf51be2fbf515069d5349f17a90381e7d1e2dac774edcaf032a3869673a";

        let reader: ServerEntry = serde_json::from_str(DEFINITION).expect("reader entry");
        let writer: WriterServerEntry = serde_json::from_str(DEFINITION).expect("writer entry");
        let writer_env: cyrup_mcp::credentials::EnvFn = std::sync::Arc::new(vector_env);
        let resolved = ResolvedIdentity::resolve(&writer, &writer_env, &vector_home())
            .expect("this url resolves");

        let ours =
            server_identity_pre_image_with(&reader, &vector_env, &vector_home()).expect("hashable");
        assert_eq!(ours, PRE_IMAGE);
        assert_eq!(ours, writer_pre_image(&writer, &resolved));
        assert_eq!(
            compute_mcp_server_hash_with(&reader, &vector_env, &vector_home()).expect("hashable"),
            DIGEST
        );
        assert_eq!(compute_server_hash(&writer, &resolved), DIGEST);

        // The digest the writer used to stamp — `verbatim`, no resolvers — is a different one, and
        // that difference is the production bug both sides now avoid.
        assert_ne!(
            compute_server_hash(&writer, &ResolvedIdentity::verbatim(&writer)),
            DIGEST
        );
    }

    /// MCP-145 — the throw arm, on the two things that can throw, plus the two `cachedAt` rules and
    /// the `maxAgeMs` parameter.
    ///
    /// The messages are byte-exact against a node 22 run of `utils.ts` @ v2.26.1.
    #[test]
    fn an_unhashable_definition_is_never_cache_valid() {
        let unresolvable: ServerEntry =
            serde_json::from_str(r#"{ "url": "https://x.example/${NOPE}/mcp" }"#).expect("entry");
        assert_eq!(
            compute_mcp_server_hash_with(&unresolvable, &vector_env, &vector_home())
                .expect_err("must throw")
                .to_string(),
            "Missing environment variable in MCP server URL: NOPE"
        );
        // Two missing names pluralise and keep FIRST-OCCURRENCE order across the three forms, which
        // is why `missing_env_vars` is one scan and not three passes.
        let two: ServerEntry =
            serde_json::from_str(r#"{ "url": "https://x.example/{env:BEE}/${AYE}" }"#)
                .expect("entry");
        assert_eq!(
            compute_mcp_server_hash_with(&two, &vector_env, &vector_home())
                .expect_err("must throw")
                .to_string(),
            "Missing environment variables in MCP server URL: BEE, AYE"
        );
        let unparseable: ServerEntry =
            serde_json::from_str(r#"{ "url": "$env:HOST" }"#).expect("entry");
        assert_eq!(
            compute_mcp_server_hash_with(&unparseable, &vector_env, &vector_home())
                .expect_err("must throw")
                .to_string(),
            "Invalid MCP server URL after environment interpolation: a.example"
        );
        // A non-string `env` value is upstream's other throw — `value.startsWith is not a function`
        // — where this module used to silently drop the key.
        let non_string: ServerEntry =
            serde_json::from_str(r#"{ "command": "x", "env": { "N": 5 } }"#).expect("entry");
        assert_eq!(
            compute_mcp_server_hash_with(&non_string, &vector_env, &vector_home())
                .expect_err("must throw")
                .to_string(),
            "value.startsWith is not a function"
        );

        // …and every one of them makes the entry invalid rather than erroring out of the resolver.
        // The `configHash` is irrelevant: there is no hash to compare it against.
        for definition in [&unresolvable, &two, &unparseable, &non_string] {
            let entry = ServerCacheEntry {
                config_hash: Some("0".repeat(64)),
                cached_at: Some(crate::time::now_epoch_millis()),
                ..ServerCacheEntry::default()
            };
            assert!(!is_server_cache_valid(&entry, definition));
            assert!(
                !is_server_cache_valid_with_age(&entry, definition, 0),
                "even with no TTL"
            );
        }
    }

    /// `!entry.cachedAt` is falsy-testing a number, and `maxAgeMs > 0` gates the age check.
    #[test]
    fn cached_at_zero_is_rejected_and_max_age_zero_disables_the_age_check() {
        let definition: ServerEntry = serde_json::from_str(r#"{ "command": "x" }"#).expect("entry");
        let hash = compute_mcp_server_hash(&definition).expect("hashable");
        let with_stamp = |cached_at: Option<i64>| ServerCacheEntry {
            config_hash: Some(hash.clone()),
            cached_at,
            ..ServerCacheEntry::default()
        };

        assert!(
            !is_server_cache_valid(&with_stamp(Some(0)), &definition),
            "0 is falsy"
        );
        assert!(!is_server_cache_valid(&with_stamp(None), &definition));
        assert!(is_server_cache_valid(
            &with_stamp(Some(crate::time::now_epoch_millis())),
            &definition
        ));

        // MCP-595: the default is `0`, so a year-old entry whose digest still matches is valid —
        // and it must be, or a `mcp:` selector resolves to nothing for a server the host is still
        // serving from the same file.
        let year = 365 * 24 * 60 * 60 * 1000;
        let ancient = with_stamp(Some(crate::time::now_epoch_millis() - year));
        assert!(
            is_server_cache_valid(&ancient, &definition),
            "`maxAgeMs = 0` is the default and disables the age check entirely"
        );
        // The parameter survived the default change, so an explicit positive cap still bites.
        let seven_days_ms = 7 * 24 * 60 * 60 * 1000;
        assert!(!is_server_cache_valid_with_age(
            &ancient,
            &definition,
            seven_days_ms
        ));

        // A JSON string `cachedAt` must cost this entry and nothing else — a plain `Option<i64>`
        // would have failed the whole file's parse.
        let cache: MetadataCache = serde_json::from_value(serde_json::json!({
            "version": 1,
            "servers": {
                "bad":  { "configHash": hash, "cachedAt": "1760000000000" },
                "good": { "configHash": hash, "cachedAt": crate::time::now_epoch_millis() }
            }
        }))
        .expect("the file still parses");
        assert_eq!(cache.servers.len(), 2);
        assert!(!is_server_cache_valid(&cache.servers["bad"], &definition));
        assert!(is_server_cache_valid(&cache.servers["good"], &definition));
    }
}
