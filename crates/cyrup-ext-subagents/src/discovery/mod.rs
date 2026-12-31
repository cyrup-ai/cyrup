//! Agent/chain definition, scoping, and skill association (func-SA §5.1; arch-SA §6.2).
//!
//! Entry points: [`discover_agents_all`]/[`discover_agents`] (arch-SA §6.2). Discovery is
//! synchronous, on-demand, and re-scanned per call (R-SA-019) — never backed by a persistent
//! filesystem watcher or cache; every call below re-walks every configured directory from
//! scratch, and this module holds no state across calls.
//!
//! This file is the integration point wiring together this module's already-written siblings —
//! [`frontmatter`] (per-file parsing), [`merge`] (four-tier precedence + settings-override
//! application), [`chains`] (chain-file discovery), [`management`] (CRUD) — into the two public
//! entry points other phases of this crate (`exec/`, `background/`, `registration/`) call:
//!
//! - [`discover_agents_all`] — the **management/introspection** view (R-SA-013): includes
//!   disabled agents, used for CRUD and re-enabling.
//! - [`discover_agents`] — the **delegation/execution-time** view (R-SA-013): excludes disabled
//!   agents, narrowed by an optional [`AgentReadScope`] override, used for actual runtime
//!   selection.
//!
//! Both share one internal walk-and-merge pipeline ([`run_discovery`]) so the two views can never
//! silently drift apart on anything except R-SA-013's disabled-visibility policy itself.
//!
//! # R-SA-001..004: four-scope discovery, directory-walk order, dedup asymmetry
//!
//! Builtin agents load via [`cyrup_resources::package::manifest::resolve_manifest`] applied to a
//! caller-supplied builtin agents directory (R-SA-020: the same manifest/discovery plumbing
//! `cyrup-resources` already provides for skills/prompts, reused here for the `agents` resource
//! kind Phase 0 of this crate's build-out added to `ManifestResources`/`ResolvedManifest`).
//! Package-tier roots are enumerated via [`cyrup_resources::InstalledPackages`] plus
//! `cyrup_resources::package::store::installed_dir`, in the same project-scope-then-global-scope
//! fixed order `cyrup-resources`' own `discover()` uses (mirrored here rather than re-derived
//! independently, so this crate's package enumeration order never silently disagrees with
//! `cyrup-resources`' own). User/Project tiers walk plain directories directly
//! ([`walk_agent_dir`]), alphabetical-by-filename, depth-first (R-SA-004) — the same traversal
//! convention `discovery/chains.rs` already uses for chain files.
//!
//! Per-tier dedup (R-SA-002) and cross-tier precedence (R-SA-001) are entirely
//! [`merge::discover_and_merge`]'s job; this file only assembles the already-tier-scanned
//! `Vec<AgentDefinition>` lists ([`merge::TieredAgents`]) in the right scan order and hands them
//! off — it does not re-implement any merge/precedence logic of its own.
//!
//! # R-SA-003: extra agent directories via environment
//!
//! [`EXTRA_AGENT_DIRS_ENV_VAR`] (`CYRUP_SUBAGENT_EXTRA_AGENT_DIRS`, mirroring pi-subagents'
//! `PI_SUBAGENT_EXTRA_AGENT_DIRS`) is a platform path-list-delimiter-separated (`:` on Unix, `;`
//! on Windows, via [`std::env::split_paths`]) list of additional read-only agent directories,
//! scanned as **User** scope (R-SA-003's own text: "scanned as User scope"). They are **prepended
//! ahead of** the ordinary user agent directories in fixed scan order (pi `discoverAgents`
//! `[...userAgentsExtra, ...userAgentsOld, ...userAgentsNew]`, agents.ts:1752-1756), so under
//! R-SA-002's last-directory-scanned-wins rule the user's *own* agent dirs win over a bundled
//! extra-dir agent of the same name — extras are the **lowest-precedence** User-tier stream, a
//! read-only fallback for a same-named agent the user has not defined themselves. (A prior bug
//! appended extras *after* the user dirs, inverting this so a bundled extra shadowed the user's
//! own agent.)
//!
//! The variable is resolved ONCE, into [`crate::paths::Roots::extra_agent_dirs`], by the crate's
//! one parser of it; this module never reads the environment for it. The discovery config builder
//! prepends those dirs ([`AgentDiscoveryConfig::with_prepended_user_extras`]), and `/subagents`'
//! read-only check reads the same field of the same `Roots`, so the two cannot disagree about
//! which agents are extra-dir agents.
//!
//! # R-SA-007: legacy skill-path exclusion
//!
//! Any path under a directory segment literally named [`SKILLS_DIR_SEGMENT`] within an
//! agent-scan root MUST be excluded from agent-file discovery, so a package/user/project
//! directory that also bundles `skills/<name>/SKILL.md` content never has those `SKILL.md` (or
//! any other `.md`) files misparsed as agent definitions. Enforced by [`walk_agent_dir`] for
//! User/Project directory walks; a manifest-declared package/builtin `agents` root that resolves
//! to a directory (rather than an already-concrete file — see [`expand_manifest_agent_entry`]'s
//! own doc for why `resolve_manifest` sometimes yields one and sometimes the other) is expanded
//! via that exact same [`walk_agent_dir`] call, so the identical R-SA-007 exclusion applies
//! uniformly to every tier's directory-rooted scan — there is no separate skills-subpath
//! exclusion to duplicate at the package/builtin tiers, because they route through the same walk
//! function as User/Project.

pub mod advertised;
pub(crate) mod agent_dirs;
pub mod agent_memory;
pub mod chains;
pub mod frontmatter;
pub mod key_census;
pub mod management;
pub mod merge;
pub(crate) mod package_name;
pub mod runtime_agent_events;
pub mod runtime_registry;
pub mod settings_write;
pub mod skills;
pub mod types;

use std::path::{Path, PathBuf};

use cyrup_resources::package::store::installed_dir;
use cyrup_resources::{InstallScope, InstalledPackage, InstalledPackages, resolve_manifest};

use crate::error::SubagentError;
use chains::{ChainScanResult, scan_chain_scopes};
use management::{AgentVisibility, ChainVisibility};
use types::{
    AgentDefinition, AgentDiscoveryDiagnostic, AgentReadScope, AgentSource, ChainDefinition,
    ChainDiscoveryDiagnostic, LayeredOverrideSettings, OverrideField, SubagentSettings, ToolRef,
    ToolsOverrideField,
};

/// Directory segment reserved for skill bundling (R-SA-007), excluded from agent-file discovery
/// wherever it appears in a User/Project agent-scan root. Kept as this module's own constant
/// (rather than importing `chains.rs`'s private, identically-named one) since the two modules'
/// walks are independent and neither's constant is part of the other's public contract — mirrors
/// this crate's established "each module keeps its own copy of a small, narrowly-scoped private
/// helper/constant rather than sharing one `pub` item across unrelated walks" convention (see
/// `discovery::chains`/`discovery::management`'s identically-justified duplicate
/// `placeholder_runner_step` helpers).
const SKILLS_DIR_SEGMENT: &str = "skills";

/// The environment variable carrying a platform-path-list-delimiter-separated list of additional
/// read-only agent directories, scanned as **User** scope (R-SA-003). Mirrors pi-subagents'
/// `PI_SUBAGENT_EXTRA_AGENT_DIRS`, renamed to this crate's own `CYRUP_SUBAGENT_*` convention
/// (matching `spawn::SUBAGENT_BINARY_ENV_VAR`/`spawn::depth::DEPTH_ENV_VAR`'s established naming).
pub const EXTRA_AGENT_DIRS_ENV_VAR: &str = "CYRUP_SUBAGENT_EXTRA_AGENT_DIRS";

/// File extension recognized for agent persona definitions.
const AGENT_FILE_EXTENSION: &str = "md";

// -------------------------------------------------------------------------------------------
// Directory topology (pi `findNearestProjectRoot` `agents.ts:653-655` / `findProjectRootCandidates`
// `:617-627` / `resolveNearestProjectAgentDirs` `:1683-1697` / `resolveNearestProjectChainDirs`
// `:1699-1708`, all @v0.43.0). Pure, filesystem-probing helpers the caller (`extension.rs::
// discovery_config`) uses to populate an `AgentDiscoveryConfig`'s per-scope directory lists.
// -------------------------------------------------------------------------------------------

/// Config-directory segment holding cyrup's per-scope agent/chain state (`.cyrup`, cyrup's analog
/// of pi's `getConfigDirName()` = `.pi`, shared/utils.ts:16,91-92 @v0.43.0). A directory containing this
/// segment marks a project root.
pub(crate) const PROJECT_CONFIG_DIR_SEGMENT: &str = ".cyrup";

/// Legacy top-level agents directory segment (pi's `.agents`), honored BOTH at a project root (a
/// lower-precedence project agent read dir, `agents.ts:1687,1690` @v0.43.0 — pushed AHEAD of the
/// preferred `<root>/<configDir>/agents`) AND at the user home (the "second" user agent dir
/// `os.homedir()/.agents`, `agents.ts:1729` for agents and `:1798` for the chain-carrying pass).
const LEGACY_AGENTS_DIR_SEGMENT: &str = ".agents";

/// Subdirectory under [`PROJECT_CONFIG_DIR_SEGMENT`] holding agent `.md` files.
const AGENTS_SUBDIR: &str = "agents";

/// Subdirectory under [`PROJECT_CONFIG_DIR_SEGMENT`] holding chain files (`.chain.md`/`.chain.json`)
/// — a directory SEPARATE from [`AGENTS_SUBDIR`] (pi `getUserChainDir`/`resolveNearestProjectChainDirs`
/// key each User/Project chain scope on a dedicated `chains/` dir, `agents.ts:1699-1708` and `:1703`
/// @v0.43.0, NOT the shared `agents/` dir; only *package*-tier chains co-locate with a package's
/// agents dir, handled separately by [`scan_package_chain_scopes`]).
const CHAINS_SUBDIR: &str = "chains";

/// Walk `cwd` and every ancestor, returning the nearest directory that qualifies as a project root
/// — one holding either a [`PROJECT_CONFIG_DIR_SEGMENT`] (`.cyrup`) config directory OR a legacy
/// [`LEGACY_AGENTS_DIR_SEGMENT`] (`.agents`) directory (a faithful port of pi
/// `findNearestProjectRoot`, `agents.ts:653-655` @v0.43.0 — three lines that are exactly
/// `findProjectRootCandidates(cwd)[0] ?? null`; the walk itself lives in
/// [`find_project_root_candidates`], `agents.ts:617-627`). Returns `None` when no ancestor up to the
/// filesystem root qualifies, so a caller run outside any project scans no project-scope directories
/// (pi's `readDirs: []`). Always terminates: the walk stops at the filesystem-root fixpoint where
/// `Path::parent` no longer yields a distinct ancestor (pi's `path.dirname(dir) === dir` guard).
///
/// NOT the function this crate's own scope resolution uses — every pi caller of the topology
/// (`resolveNearestProjectAgentDirs` `:1684`, `resolveNearestProjectChainDirs` `:1700`,
/// `getProjectAgentSettingsPath` `:679`) goes through [`find_configured_project_root`] instead, so
/// that `subagents.projectRootResolution` is honored. This is pi's own exported convenience entry
/// point; [`crate::discovery::agent_memory`]'s `MemoryScope::Project` is its one consumer here.
#[must_use]
pub fn find_nearest_project_root(cwd: &Path) -> Option<PathBuf> {
    find_project_root_candidates(cwd).into_iter().next()
}

/// True iff `dir` qualifies as a project root — it holds a [`PROJECT_CONFIG_DIR_SEGMENT`] (`.cyrup`)
/// config directory or a legacy [`LEGACY_AGENTS_DIR_SEGMENT`] (`.agents`) directory (pi
/// `isProjectRootCandidate`, `agents.ts:613-615`).
fn is_project_root_candidate(dir: &Path) -> bool {
    dir.join(PROJECT_CONFIG_DIR_SEGMENT).is_dir() || dir.join(LEGACY_AGENTS_DIR_SEGMENT).is_dir()
}

/// EVERY ancestor of `cwd` (including `cwd` itself) that qualifies as a project root, **nearest
/// first** — pi `findProjectRootCandidates` (`agents.ts:617-627`). `find_nearest_project_root` is
/// this list's head; [`find_configured_project_root`] is this list filtered by the
/// `subagents.projectRootResolution` setting. Always terminates at the filesystem-root fixpoint
/// where `Path::parent` no longer yields a distinct ancestor (pi's `path.dirname(dir) === dir`).
///
/// #84 — the walk STOPS at a home directory (pi `// ~/.pi and ~/.agents are user configuration,
/// never an implicit project.`, `agents.ts:833-854` @v0.68.0): a cwd anywhere under `$HOME` whose
/// only config ancestor is `~/.cyrup` is NOT inside a project. Without it every such cwd resolved
/// `$HOME` as its project root, so `/subagents` offered a "project" scope whose settings file IS the
/// user settings file, and the user agent directory was scanned a second time as project scope.
/// The home set is upstream's — `$HOME`, `%USERPROFILE%` and `%HOMEDRIVE%%HOMEPATH%`, non-blank,
/// existing, compared by canonical path ([`ambient_home_dirs`]).
#[must_use]
pub fn find_project_root_candidates(cwd: &Path) -> Vec<PathBuf> {
    find_project_root_candidates_excluding(cwd, &[])
}

/// pi's `homeDirs` set (`agents.ts:836-842` @v0.68.0): `os.homedir()`, `$HOME`, `%USERPROFILE%`
/// and `%HOMEDRIVE%%HOMEPATH%`, each non-blank and an existing directory, canonicalized
/// (`fs.realpathSync.native`). On unix `os.homedir()` is `$HOME` itself.
fn ambient_home_dirs() -> Vec<PathBuf> {
    let var = |key: &str| {
        std::env::var(key)
            .ok()
            .filter(|value| !value.trim().is_empty())
    };
    let windows_profile = var("HOMEDRIVE")
        .zip(var("HOMEPATH"))
        .map(|(drive, path)| format!("{drive}{path}"));
    [var("HOME"), var("USERPROFILE"), windows_profile]
        .into_iter()
        .flatten()
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .filter_map(|dir| cyrup_core::real_path::canonicalize(dir).ok())
        .collect()
}

/// [`find_project_root_candidates`] with further home directories excluded beside the ambient ones
/// — the session's resolved user root ([`crate::paths::Roots::home`]), which is where cyrup's own
/// user configuration (`<home>/.cyrup`) lives and therefore exactly the directory upstream's rule
/// exists to keep from being mistaken for a project.
#[must_use]
pub fn find_project_root_candidates_excluding(cwd: &Path, extra_homes: &[&Path]) -> Vec<PathBuf> {
    let mut homes = ambient_home_dirs();
    homes.extend(
        extra_homes
            .iter()
            .filter(|dir| dir.is_dir())
            .filter_map(|dir| cyrup_core::real_path::canonicalize(dir).ok()),
    );
    let mut roots = Vec::new();
    let mut current = cwd;
    loop {
        // pi `if (isDirectory(currentDir) && homeDirs.has(fs.realpathSync.native(currentDir)))
        // return roots;` — the walk ends AT the home dir, never scanning it or anything above it.
        if current.is_dir()
            && cyrup_core::real_path::canonicalize(current)
                .is_ok_and(|canonical| homes.contains(&canonical))
        {
            return roots;
        }
        if is_project_root_candidate(current) {
            roots.push(current.to_path_buf());
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => return roots,
        }
    }
}

/// The nearest ancestor of `cwd` (including `cwd`) holding a `.git` entry — pi
/// `findNearestGitRoot` (`agents.ts:629-638`). pi probes with `fs.existsSync`, which is true for a
/// `.git` **file** as well as a directory, so a linked worktree (whose `.git` is a file) counts;
/// [`Path::exists`] is the exact analog.
#[must_use]
pub fn find_nearest_git_root(cwd: &Path) -> Option<PathBuf> {
    let mut current = cwd;
    loop {
        if current.join(".git").exists() {
            return Some(current.to_path_buf());
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => return None,
        }
    }
}

/// How a project root is picked out of [`find_project_root_candidates`] — pi's
/// `ProjectRootResolution` (`agents.ts:159`), declared as `subagents.projectRootResolution` in a
/// candidate root's own `settings.json`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectRootResolution {
    /// Stop at the nearest candidate, never walking out to the repository root.
    Nearest,
    /// Prefer the candidate that is also the nearest enclosing git root.
    GitRoot,
}

/// Read `subagents.projectRootResolution` out of `project_root`'s own settings file — pi
/// `readProjectRootResolution` (`agents.ts:640-651`).
///
/// An absent file, an absent/non-object `subagents` block, or an absent `projectRootResolution` key
/// all yield `Ok(None)` ("unconfigured"). Any OTHER value is malformed and MUST abort discovery with
/// a message naming the offending file (pi throws
/// `Subagent settings in '<path>' have invalid 'projectRootResolution'; expected 'nearest' or 'git-root'.`).
///
/// # Errors
///
/// [`SubagentError::MalformedSettings`] when the key is present with a value other than `"nearest"`
/// or `"git-root"`, or when the settings file itself is unreadable/unparseable/not a JSON object
/// (pi's `readSettingsFileStrict` throws on all three).
pub fn read_project_root_resolution(
    project_root: &Path,
) -> Result<Option<ProjectRootResolution>, SubagentError> {
    let settings_path = project_settings_path(project_root);
    let raw = match std::fs::read_to_string(&settings_path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(SubagentError::MalformedSettings(format!(
                "Failed to read settings file '{}': {e}",
                settings_path.display()
            )));
        }
    };
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        SubagentError::MalformedSettings(format!(
            "Failed to parse settings file '{}': {e}",
            settings_path.display()
        ))
    })?;
    if !value.is_object() {
        return Err(SubagentError::MalformedSettings(format!(
            "Settings file '{}' must contain a JSON object.",
            settings_path.display()
        )));
    }
    // pi: `if (!subagents || typeof subagents !== "object" || Array.isArray(subagents)) return undefined;`
    let Some(subagents) = value.get("subagents").filter(|v| v.is_object()) else {
        return Ok(None);
    };
    match subagents.get("projectRootResolution") {
        None => Ok(None),
        Some(serde_json::Value::String(s)) if s == "nearest" => {
            Ok(Some(ProjectRootResolution::Nearest))
        }
        Some(serde_json::Value::String(s)) if s == "git-root" => {
            Ok(Some(ProjectRootResolution::GitRoot))
        }
        Some(_) => Err(SubagentError::MalformedSettings(format!(
            "Subagent settings in '{}' have invalid 'projectRootResolution'; expected 'nearest' or 'git-root'.",
            settings_path.display()
        ))),
    }
}

/// The project root every scope-resolution in this crate should use — pi
/// `findConfiguredProjectRoot` (`agents.ts:657-672`), which is what pi's own
/// `resolveNearestProjectAgentDirs`/`resolveNearestProjectChainDirs`/`getProjectAgentSettingsPath`/
/// `collectPackageSubagentPaths` all call (`agents.ts:446,1684,1700,679` @v0.43.0) — NOT the bare
/// [`find_nearest_project_root`].
///
/// The rule, verbatim from upstream:
/// 1. No candidate at all → `None`.
/// 2. The NEAREST candidate declares `projectRootResolution: "nearest"` → that candidate, full stop
///    (the git walk never runs).
/// 3. Otherwise, find the nearest enclosing git root and check whether it is itself one of the
///    candidates. If it is, AND either the nearest candidate said `"git-root"` OR the git-root
///    candidate itself says `"git-root"`, the git-root candidate wins.
/// 4. Otherwise the nearest candidate wins.
///
/// Step 3's `||` is why a nested sub-project needs no configuration of its own for a repo-root
/// `git-root` policy to pull resolution out to the repo root.
///
/// # Errors
///
/// Propagates [`read_project_root_resolution`]'s [`SubagentError::MalformedSettings`] — a malformed
/// `projectRootResolution` at either consulted root aborts discovery (R-SA-009), it does not
/// silently degrade to "nearest".
pub fn find_configured_project_root(cwd: &Path) -> Result<Option<PathBuf>, SubagentError> {
    find_configured_project_root_excluding(cwd, &[])
}

/// [`find_configured_project_root`] over [`find_project_root_candidates_excluding`] — the entry the
/// executor's discovery config uses, handing in the session's resolved user root.
///
/// # Errors
///
/// As [`find_configured_project_root`].
pub fn find_configured_project_root_excluding(
    cwd: &Path,
    extra_homes: &[&Path],
) -> Result<Option<PathBuf>, SubagentError> {
    let candidates = find_project_root_candidates_excluding(cwd, extra_homes);
    let Some(nearest_root) = candidates.first() else {
        return Ok(None);
    };

    let nearest_mode = read_project_root_resolution(nearest_root)?;
    if nearest_mode == Some(ProjectRootResolution::Nearest) {
        return Ok(Some(nearest_root.clone()));
    }

    // pi compares with `path.resolve(candidate) === path.resolve(gitRoot)`; both sides here are
    // already absolute ancestor paths produced by the same walk, so plain equality is the analog.
    let git_project_root = find_nearest_git_root(cwd)
        .and_then(|git_root| candidates.iter().find(|c| **c == git_root).cloned());
    if let Some(git_root) = git_project_root
        && (nearest_mode == Some(ProjectRootResolution::GitRoot)
            || read_project_root_resolution(&git_root)? == Some(ProjectRootResolution::GitRoot))
    {
        return Ok(Some(git_root));
    }

    Ok(Some(nearest_root.clone()))
}

/// The `settings.json` path for a project root (pi `path.join(getProjectConfigDir(root), "settings.json")`,
/// `agents.ts:641,680` @v0.43.0). cyrup keys its per-scope subagent settings under `<root>/.cyrup/agents/`
/// (the same directory that holds the scope's agent `.md` files), which is the crate's established
/// layout — see `extension.rs::discovery_config`.
#[must_use]
pub fn project_settings_path(project_root: &Path) -> PathBuf {
    project_root
        .join(PROJECT_CONFIG_DIR_SEGMENT)
        .join(AGENTS_SUBDIR)
        .join("settings.json")
}

/// Project-scope agent read directories for `project_root`, **lowest-precedence first** (pi
/// `resolveNearestProjectAgentDirs`, agents.ts:1683-1697): the legacy `<root>/.agents` dir first
/// (included only when it already exists on disk), then the preferred `<root>/.cyrup/agents` dir
/// **last** — always included because it is simultaneously the highest-precedence project read dir
/// under the tier's last-directory-scanned-wins rule (R-SA-002) AND the create/write target
/// (`management::pick_scope_dir` targets the last entry). Scanning a not-yet-created preferred dir
/// yields no agents (an absent dir walks empty, [`walk_agent_dir`]), so this reproduces pi's gated
/// `readDirs` observable read result while still giving management a stable write target.
#[must_use]
pub fn resolve_project_agent_read_dirs(project_root: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let legacy = project_root.join(LEGACY_AGENTS_DIR_SEGMENT);
    if legacy.is_dir() {
        dirs.push(legacy);
    }
    dirs.push(
        project_root
            .join(PROJECT_CONFIG_DIR_SEGMENT)
            .join(AGENTS_SUBDIR),
    );
    dirs
}

/// Project-scope chain read directories for `project_root` (pi `resolveNearestProjectChainDirs`,
/// agents.ts:1699-1708): the single preferred `<root>/.cyrup/chains` dir — a directory SEPARATE
/// from the project agents dir ([`CHAINS_SUBDIR`]).
#[must_use]
pub fn resolve_project_chain_read_dirs(project_root: &Path) -> Vec<PathBuf> {
    vec![
        project_root
            .join(PROJECT_CONFIG_DIR_SEGMENT)
            .join(CHAINS_SUBDIR),
    ]
}

/// User-scope agent read directories rooted at `home`, **lowest-precedence first** (pi
/// `discoverAgents` `userDirOld`/`userDirNew`, agents.ts:1728-1729,1886 @v0.43.0): the primary
/// `<home>/.cyrup/agents` dir first (always included — the create/write fallback target), then the
/// legacy `<home>/.agents` "second" user dir **last** (included only when it already exists, so it
/// wins the last-directory-scanned reduce only once the user actually populates it, matching pi's
/// `fs.existsSync(userDirNew) ? userDirNew : userDirOld` write-target selection over the same
/// last-entry rule). [`EXTRA_AGENT_DIRS_ENV_VAR`] entries are prepended ahead of BOTH by
/// [`AgentDiscoveryConfig::with_prepended_user_extras`] (R-SA-003).
#[must_use]
pub fn resolve_user_agent_read_dirs(home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![home.join(PROJECT_CONFIG_DIR_SEGMENT).join(AGENTS_SUBDIR)];
    let legacy = home.join(LEGACY_AGENTS_DIR_SEGMENT);
    if legacy.is_dir() {
        dirs.push(legacy);
    }
    dirs
}

/// User-scope chain read directories rooted at `home` (pi `getUserChainDir`, agents.ts:220): the
/// single `<home>/.cyrup/chains` dir — again SEPARATE from the user agents dir ([`CHAINS_SUBDIR`]).
#[must_use]
pub fn resolve_user_chain_read_dirs(home: &Path) -> Vec<PathBuf> {
    vec![home.join(PROJECT_CONFIG_DIR_SEGMENT).join(CHAINS_SUBDIR)]
}

// -------------------------------------------------------------------------------------------
// Alias-aware agent-name resolution (pi `resolveAgentName`, agents.ts:706-731 @v0.71.0)
// -------------------------------------------------------------------------------------------

/// The outcome of an alias-aware name lookup — pi's `{ agent?, error? }` triple state
/// (`agents.ts:511`), which is genuinely three-valued and must not be collapsed into an
/// `Option`/`Result` pair:
///
/// * [`Self::Found`] — exactly one agent (or one canonical name across several tiers) answers.
/// * [`Self::NotFound`] — nothing answers. Callers turn this into their own "Unknown agent"/
///   "not found. Available: …" message, whose wording differs per call site.
/// * [`Self::Ambiguous`] — several DISTINCT canonical names answer. This is a hard error at every
///   call site; it is never silently resolved by picking one.
#[derive(Clone, Debug)]
pub enum AgentNameResolution<'a> {
    Found(&'a AgentDefinition),
    NotFound,
    /// The already-formatted upstream message, e.g.
    /// `Ambiguous agent alias 'advisor': oracle, seer`.
    Ambiguous(String),
}

impl<'a> AgentNameResolution<'a> {
    /// The matched agent, if any — pi's `resolved.agent`. An [`Self::Ambiguous`] outcome yields
    /// `None`, exactly like pi's `{ error }` shape, so a caller that only cares "did this name
    /// resolve" (pi's `Boolean(resolveAgentName(x, [agent]).agent)` membership probe,
    /// `preflight.ts:194`) reads identically.
    #[must_use]
    pub fn agent(&self) -> Option<&'a AgentDefinition> {
        match self {
            Self::Found(agent) => Some(*agent),
            _ => None,
        }
    }

    /// The ambiguity message, if this is an [`Self::Ambiguous`] outcome — pi's `resolved.error`.
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        match self {
            Self::Ambiguous(msg) => Some(msg),
            _ => None,
        }
    }
}

/// pi `effectiveAgentMatch` (`agents.ts:501-509`): several matches that all carry the SAME canonical
/// `name` are not ambiguous at all — they are the same agent seen at several tiers, so the
/// highest-precedence source wins (`builtin` < `package` < `user` < `project`). Distinct names
/// return `None`, which is what makes the caller raise the ambiguity error.
fn effective_agent_match<'a>(matches: &[&'a AgentDefinition]) -> Option<&'a AgentDefinition> {
    let first = matches.first()?;
    if matches.iter().any(|a| a.name != first.name) {
        return None;
    }
    // pi sorts DESCENDING by source rank and takes `[0]`; `max_by_key` over a stable iterator keeps
    // the LAST maximum, and pi's `Array.prototype.sort` is likewise stable, so a descending sort
    // followed by `[0]` keeps the FIRST element of maximal rank — hence `max_by_key` on a reversed
    // walk, expressed here as an explicit fold that keeps the first strict maximum.
    let mut best = *first;
    for candidate in matches.iter().skip(1) {
        if source_rank(candidate.source) > source_rank(best.source) {
            best = candidate;
        }
    }
    Some(best)
}

/// pi's `sourceRank` map (`agents.ts:504` @v0.43.0; `:687` @v0.64.0 adds `["runtime", 4]` —
/// SUBA-084: a runtime agent outranks every on-disk tier in same-name resolution).
fn source_rank(source: AgentSource) -> u8 {
    match source {
        AgentSource::Builtin => 0,
        AgentSource::Package => 1,
        AgentSource::User => 2,
        AgentSource::Project => 3,
        AgentSource::Runtime => 4,
    }
}

/// Resolve a requested agent name against a candidate list, honoring aliases — a direct port of pi's
/// `resolveAgentName` (`agents.ts:706-731` @v0.71.0).
///
/// Upstream runs **three ordered passes**, each with its own multiplicity handling and its own
/// message. A later pass runs only when every earlier pass matched NOTHING:
///
/// 1. Trim the request.
/// 2. Canonical pass — `name == raw` (`agents.ts:709-716`). One hit wins. Several hits collapse via
///    [`effective_agent_match`] when they are the same canonical agent at different tiers; otherwise
///    it is `Ambiguous agent name '<request>': <names…>`.
/// 3. Local-name pass — `local_name == raw` (`agents.ts:718-724`), only if pass 2 matched nothing.
///    Same one/collapse/ambiguous shape, with the message
///    `Ambiguous local agent name '<request>': <names…>`.
/// 4. Alias pass — [`AgentDefinition::aliases`] contains `raw` (`agents.ts:726-731`), only if passes
///    2 and 3 both matched nothing. Message `Ambiguous agent alias '<request>': <names…>`.
/// 5. Nothing matched → [`AgentNameResolution::NotFound`].
///
/// Separating passes 2 and 3 is load-bearing (SUBA-122): a user agent named `scout` and a package
/// agent `code-analysis.scout` whose `local_name` is `scout` are NOT ambiguous — the canonical pass
/// matches exactly one and the local pass never runs. Folding them into a single filter, as this
/// function did before, produced two matches with distinct canonical names, which
/// [`effective_agent_match`] rejects, so the request failed as ambiguous.
///
/// The alias pass staying last is what makes a real agent named `x` always beat another agent that
/// merely lists `x` as an alias — aliases can never shadow a canonical or local name.
///
/// The ambiguity messages list the matches' `name`s **in candidate order** (pi's
/// `canonical.map(a => a.name).join(", ")` over the unsorted filter result), duplicates included,
/// which is what upstream prints.
#[must_use]
pub fn resolve_agent_name<'a>(
    name: &str,
    agents: &'a [AgentDefinition],
) -> AgentNameResolution<'a> {
    let raw = name.trim();

    let canonical: Vec<&AgentDefinition> = agents.iter().filter(|a| a.name == raw).collect();
    if canonical.len() == 1
        && let Some(agent) = canonical.first().copied()
    {
        return AgentNameResolution::Found(agent);
    }
    if canonical.len() > 1 {
        if let Some(agent) = effective_agent_match(&canonical) {
            return AgentNameResolution::Found(agent);
        }
        return AgentNameResolution::Ambiguous(format!(
            "Ambiguous agent name '{name}': {}",
            join_match_names(&canonical)
        ));
    }

    let local: Vec<&AgentDefinition> = agents.iter().filter(|a| a.local_name == raw).collect();
    if local.len() == 1
        && let Some(agent) = local.first().copied()
    {
        return AgentNameResolution::Found(agent);
    }
    if local.len() > 1 {
        if let Some(agent) = effective_agent_match(&local) {
            return AgentNameResolution::Found(agent);
        }
        return AgentNameResolution::Ambiguous(format!(
            "Ambiguous local agent name '{name}': {}",
            join_match_names(&local)
        ));
    }

    let aliased: Vec<&AgentDefinition> = agents
        .iter()
        .filter(|a| a.aliases.iter().any(|al| al == raw))
        .collect();
    if aliased.len() == 1
        && let Some(agent) = aliased.first().copied()
    {
        return AgentNameResolution::Found(agent);
    }
    if aliased.len() > 1 {
        if let Some(agent) = effective_agent_match(&aliased) {
            return AgentNameResolution::Found(agent);
        }
        return AgentNameResolution::Ambiguous(format!(
            "Ambiguous agent alias '{name}': {}",
            join_match_names(&aliased)
        ));
    }

    AgentNameResolution::NotFound
}

fn join_match_names(matches: &[&AgentDefinition]) -> String {
    matches
        .iter()
        .map(|a| a.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// pi `agentDefinitionPriority` (`agents.ts:259-262` @v0.64.0):
/// `AGENT_SOURCE_PRIORITY[source] * 1_000_000 + (discoveryPriority ?? 0)`, over the same
/// `builtin 0 · package 1 · user 2 · project 3 · runtime 4` map as [`source_rank`] (`:251-257`).
/// NOT [`AgentSource::precedence_rank`], whose "lower wins" orientation is the inverse.
fn agent_definition_priority(source: AgentSource, discovery_priority: Option<u32>) -> u64 {
    u64::from(source_rank(source)) * 1_000_000 + u64::from(discovery_priority.unwrap_or(0))
}

/// SUBA-086 — the candidate set pi hands `findBlockingAgentDiagnostic` for a resolution outcome
/// (`subagent-executor.ts:2337-2338`, `preflight.ts:264-266`, `slash-commands.ts:891-893`
/// @v0.64.0):
///
/// ```text
/// const resolved = resolveAgentName(name, agents);
/// const candidates = resolved.error ? agents.filter((agent) => resolveAgentName(name, [agent]).agent) : resolved.agent;
/// ```
///
/// `Found` → that one agent; `Ambiguous` (pi's `error`) → every agent the name resolves to on
/// its own; `NotFound` → nothing. Shared by the delegation seams so they cannot drift.
#[must_use]
pub fn blocking_candidates<'a>(
    name: &str,
    agents: &'a [AgentDefinition],
    resolution: &AgentNameResolution<'a>,
) -> Vec<&'a AgentDefinition> {
    match resolution {
        AgentNameResolution::Found(agent) => vec![*agent],
        AgentNameResolution::Ambiguous(_) => agents
            .iter()
            .filter(|agent| {
                resolve_agent_name(name, std::slice::from_ref(*agent))
                    .agent()
                    .is_some()
            })
            .collect(),
        AgentNameResolution::NotFound => Vec::new(),
    }
}

/// SUBA-086 — does a malformed definition BLOCK `name`? Direct port of pi
/// `findBlockingAgentDiagnostic` (`agents.ts:264-278` @v0.64.0; `:249-263` @v0.57.0, identical):
///
/// ```text
/// const normalizedName = name.trim();
/// let match;
/// for (const diagnostic of diagnostics ?? []) {
///   if ((diagnostic.runtimeName === normalizedName
///       || (diagnostic.name === normalizedName && (!diagnostic.packageSpecified
///           || diagnostic.runtimeName === undefined
///           || agents.some((agent) => agent.name === diagnostic.runtimeName && agent.localName === diagnostic.name))))
///       && (!match || agentDefinitionPriority(diagnostic) > agentDefinitionPriority(match))) {
///     match = diagnostic;
///   }
/// }
/// const highestPriority = Math.max(...agents.map(agentDefinitionPriority), -Infinity);
/// return !agents.length || (match && agentDefinitionPriority(match) > highestPriority) ? match : undefined;
/// ```
///
/// A diagnostic matches by runtime name, or by local name unless it declared a `package:` whose
/// runtime name no candidate carries under that local name. The highest-priority match blocks
/// only when NO candidate survived, or when it OUTRANKS every survivor — so a broken PROJECT
/// `worker.md` blocks the valid builtin/user `worker` that would otherwise silently run in its
/// place (the row's "wrong agent runs" case), while a broken USER copy under a valid PROJECT one
/// stays a listing-only diagnostic. `candidates` is [`blocking_candidates`]' output (or a
/// management `find_agents` match set); [`AgentDefinition`] carries no `discoveryPriority`, so
/// its side of the comparison is source rank alone (see
/// [`AgentDiscoveryDiagnostic::discovery_priority`]).
#[must_use]
pub fn find_blocking_agent_diagnostic<'d>(
    name: &str,
    candidates: &[&AgentDefinition],
    diagnostics: &'d [AgentDiscoveryDiagnostic],
) -> Option<&'d AgentDiscoveryDiagnostic> {
    let normalized = name.trim();
    let diagnostic_priority =
        |d: &AgentDiscoveryDiagnostic| agent_definition_priority(d.source, d.discovery_priority);
    let mut best: Option<&'d AgentDiscoveryDiagnostic> = None;
    for diagnostic in diagnostics {
        let by_runtime_name = diagnostic.runtime_name.as_deref() == Some(normalized);
        let by_local_name = diagnostic.name.as_deref() == Some(normalized)
            && (!diagnostic.package_specified
                || diagnostic.runtime_name.is_none()
                || candidates.iter().any(|agent| {
                    Some(agent.name.as_str()) == diagnostic.runtime_name.as_deref()
                        && Some(agent.local_name.as_str()) == diagnostic.name.as_deref()
                }));
        if (by_runtime_name || by_local_name)
            && best.is_none_or(|current| {
                diagnostic_priority(diagnostic) > diagnostic_priority(current)
            })
        {
            best = Some(diagnostic);
        }
    }
    let highest = candidates
        .iter()
        .map(|agent| agent_definition_priority(agent.source, None))
        .max();
    match (highest, best) {
        (None, _) => best,
        (Some(highest), Some(found)) if diagnostic_priority(found) > highest => Some(found),
        _ => None,
    }
}

// -------------------------------------------------------------------------------------------
// AgentDiscoveryConfig (arch-SA §6.2's `cfg: &AgentDiscoveryConfig` parameter)
// -------------------------------------------------------------------------------------------

/// Everything one [`discover_agents_all`]/[`discover_agents`] call needs, assembled by the
/// caller (normally `registration/mod.rs`'s config-layering step, R-SA-133) from cyrup's own
/// resolved directory/settings state. This module performs no directory-resolution of its own
/// beyond what is documented per-field below — it never re-derives `ConfigDirs`,
/// `SettingsManager` layering, or package-install enumeration; those all live in their owning
/// crates (`cyrup-config`, `cyrup-resources`) and are handed in already-resolved.
#[derive(Clone, Debug, Default)]
pub struct AgentDiscoveryConfig {
    /// The builtin agents directory bundled with this extension (personas shipped with cyrup
    /// itself, e.g. `scout.md`/`worker.md`/`delegate.md`). `None` when no builtin directory is
    /// configured (e.g. a minimal test harness) — an absent/missing directory is not an error,
    /// per this module's directory-walk functions' own "missing dir yields empty, not an error"
    /// convention (mirroring `discovery::chains::scan_chain_dir`'s identical behavior).
    pub builtin_agents_dir: Option<PathBuf>,
    /// Installed packages (both Global and Project [`InstallScope`]) whose manifests may declare
    /// an `agents = [...]` resource list (R-SA-020). Package-tier roots are resolved from this
    /// list via `cyrup_resources::package::store::installed_dir` + `resolve_manifest`, in the
    /// fixed project-then-global scan order `cyrup-resources`' own `discover()` uses (§6.2.1
    /// doc), never re-derived independently.
    pub installed_packages: InstalledPackages,
    /// Whether the current project is trusted (R-09-003/008/012-equivalent fail-closed trust
    /// gate, mirroring `cyrup_resources::discovery`'s own installed-package trust check exactly):
    /// a Project-scope installed package's `agents` manifest entries are skipped entirely when
    /// this is `false`, matching `cyrup-resources`' own project-package trust gate so this
    /// crate's package-tier enumeration never silently diverges from that crate's skill/prompt
    /// enumeration on the same installed-package set.
    pub trusted_project: bool,
    /// The global directory used to resolve a Global-scope installed package's on-disk root (the
    /// same `global_dir` `cyrup_resources::DiscoveryConfig` carries).
    pub global_dir: PathBuf,
    /// The project root used to resolve a Project-scope installed package's on-disk root, when
    /// operating inside a project. `None` outside any project.
    pub project_root: Option<PathBuf>,
    /// User-scope agent directories, in fixed scan order (R-SA-004: each individually walked
    /// alphabetical-by-filename), ordered lowest-precedence-first so the LAST entry wins a
    /// same-name collision under the User tier's last-directory-scanned-wins reduce (R-SA-002).
    /// Ordinary caller-supplied entries — [`EXTRA_AGENT_DIRS_ENV_VAR`] entries (R-SA-003) are
    /// **prepended ahead of** this list by [`AgentDiscoveryConfig::with_prepended_user_extras`]
    /// (extras are the lowest-precedence stream) rather than being folded in silently by this
    /// struct's own constructor, so a caller inspecting `user_agent_dirs` after construction sees
    /// exactly what it explicitly set unless it explicitly prepended the resolved
    /// [`crate::paths::Roots::extra_agent_dirs`].
    pub user_agent_dirs: Vec<PathBuf>,
    /// User-scope chain directories, in fixed scan order — kept as an independent list from
    /// `user_agent_dirs` since chain files (`discovery::chains`) and agent files use different
    /// discovery entry points even though they typically live under the same on-disk root; a
    /// caller normally populates this with the same paths as `user_agent_dirs`.
    pub user_chain_dirs: Vec<PathBuf>,
    /// Project-scope agent directories, in fixed scan order (R-SA-004).
    pub project_agent_dirs: Vec<PathBuf>,
    /// Project-scope chain directories, in fixed scan order.
    pub project_chain_dirs: Vec<PathBuf>,
    /// The user- and project-scope `subagents` settings blocks (R-SA-009/010/011/012), carried
    /// **UNFLATTENED** with each scope's own `settings.json` path (Tier 7). `merge.rs` resolves
    /// project-beats-user precedence at application time and records the true winning scope + path
    /// in each overridden agent's provenance — a malformed value at either scope is the caller's
    /// problem to have already surfaced via [`read_subagent_settings_file`] /
    /// [`load_layered_override_settings`] before constructing a valid config.
    pub override_settings: LayeredOverrideSettings,
    /// SUBA-084 — the in-process runtime agents (pi `listRuntimeAgentConfigs(pi)`,
    /// `runtime-agent-registry.ts:404-406` @v0.64.0), already validated and stamped
    /// [`AgentSource::Runtime`] by [`runtime_registry::RuntimeAgentRegistry::register`]. The
    /// caller (normally `SubagentExecutor::discovery_config`) copies the executor-owned
    /// registry's current list in here so [`run_discovery`] can merge it — the ONE seam every
    /// discovery consumer shares, which is what makes a runtime agent reach tool routing, chains,
    /// nested control, the management `list`, and `/subagents-doctor` alike (upstream wires
    /// `mergeRuntimeAgents` into each of those separately: `extension/index.ts:528-546`,
    /// `slash/slash-commands.ts:120-130`, `agents/agent-management.ts:132-141`). Empty (the
    /// default) means no runtime agents and no extra work.
    pub runtime_agents: Vec<AgentDefinition>,
    /// The agents of an editor, in the place of all others
    /// ([`crate::registration::SubagentExtensionConfig::client_agents`]).
    pub client_agents: Vec<AgentDefinition>,
    /// SUBA-123a — the resolved `subagents.agentExcludeDirs` roots from BOTH settings scopes (pi
    /// `agentExclusionRoots`, `agents.ts:2416-2422`), each paired with its canonicalised form.
    ///
    /// Carried as RESOLVED roots rather than as the raw string list because each entry resolves
    /// against the directory of the settings file that declared it (`agents.ts:2418`) — a fact only
    /// the config builder (`SubagentExecutor::discovery_config_on_disk`) still knows, since
    /// [`LayeredOverrideSettings`] flattens the two scopes for every other consumer. Empty (the
    /// default) means no exclusions and no extra work: [`Self::is_excluded`] short-circuits.
    pub(crate) agent_exclusion_roots: Vec<agent_dirs::ExclusionRoot>,
}

impl AgentDiscoveryConfig {
    /// SUBA-123a — pi `agentExclusions(...)` applied to one candidate path (`agents.ts:2424-2431`).
    ///
    /// The ONE predicate every agent-definition walk consults, so the four upstream application
    /// sites cannot drift apart: user dirs and project dirs (`agents.ts:2651-2655`), package agent
    /// dirs (`:2659`/`:2964`), and each individual file inside a walked directory
    /// (`inspectAgentDefinitionDirectory`, `:1897`/`:1929`).
    #[must_use]
    pub(crate) fn is_excluded(&self, path: &Path) -> bool {
        agent_dirs::is_excluded(&self.agent_exclusion_roots, path)
    }

    /// **Prepend** the resolved [`EXTRA_AGENT_DIRS_ENV_VAR`] entries — always
    /// [`crate::paths::Roots::extra_agent_dirs`], the crate's one resolution of that variable —
    /// *ahead of* `user_agent_dirs`, in the order the variable lists them, i.e. *before* any
    /// ordinary user directories already present, so R-SA-002's last-directory-scanned-wins User
    /// tier rule lets an ordinary user directory's same-named agent win over an extra directory's,
    /// matching pi-subagents' `[...userAgentsExtra, ...userAgentsOld, ...userAgentsNew]` placement
    /// for `PI_SUBAGENT_EXTRA_AGENT_DIRS` (agents.ts:1752-1756). Extras are therefore the
    /// **lowest-precedence** User-tier stream (a read-only fallback), never an override of the
    /// user's own agents. A no-op when `extras` is empty.
    #[must_use]
    pub fn with_prepended_user_extras(mut self, extras: Vec<PathBuf>) -> Self {
        if !extras.is_empty() {
            let mut combined = extras;
            combined.append(&mut self.user_agent_dirs);
            self.user_agent_dirs = combined;
        }
        self
    }
}

// -------------------------------------------------------------------------------------------
// Settings parsing (R-SA-009: malformed subagents.* settings MUST abort discovery)
// -------------------------------------------------------------------------------------------

/// Parse the raw `subagents` settings [`serde_json::Value`] (as read from `cyrup-config`'s
/// layered, untyped settings map, e.g. via `Settings::get("subagents")`) into a typed
/// [`SubagentSettings`]. A malformed shape — wrong field types, an `overrides` entry that is not
/// an object, etc. — MUST cause discovery to fail with a surfaced error (R-SA-009), never a
/// silent skip or diagnostic (those are reserved for malformed agent frontmatter and malformed
/// chain files respectively, R-SA-009's own three-way distinction). An absent `subagents` key
/// (the common case: no settings customization at all) yields the all-default
/// [`SubagentSettings`], not an error.
pub fn parse_subagent_settings(
    raw: Option<&serde_json::Value>,
) -> Result<SubagentSettings, SubagentError> {
    let Some(value) = raw else {
        return Ok(SubagentSettings::default());
    };
    // pi validates `defaultThinking`/`defaultExtensions` with bespoke, FIELD-NAMING checks against
    // the raw object (`agents.ts:882-897`), and a wrong TYPE (not merely a wrong value) is one of
    // the cases it names. That has to happen BEFORE serde touches the object: serde's derived impl
    // fails the whole struct with `invalid type: integer \`7\`, expected a string`, which names no
    // field and is useless for finding the offending line in a settings file.
    validate_default_thinking(value)?;
    validate_default_provider(value)?;
    validate_default_extensions(value)?;
    validate_agent_dir_lists(value)?;
    validate_override_launcher_key(value)?;
    validate_override_default_providers(value)?;
    validate_override_suba096_keys(value)?;
    validate_override_context_and_mutation_keys(value)?;
    validate_override_machine_key(value)?;
    validate_override_advertise_key(value)?;
    let mut settings: SubagentSettings = serde_json::from_value(value.clone())
        .map_err(|e| SubagentError::MalformedSettings(e.to_string()))?;
    settings.warnings = subagent_settings_warnings(value);
    // pi `readSubagentSettings` (`agents.ts:874-881`): `defaultModel` must be a NON-EMPTY string;
    // an empty/whitespace-only value is malformed and MUST abort (R-SA-009). Stored trimmed so a
    // stray-whitespace value resolves to the same model everywhere it is consulted.
    if let Some(dm) = settings.default_model.as_ref() {
        let trimmed = dm.trim();
        if trimmed.is_empty() {
            return Err(SubagentError::MalformedSettings(
                "invalid 'defaultModel'; expected a non-empty string".to_string(),
            ));
        }
        if trimmed.len() != dm.len() {
            settings.default_model = Some(trimmed.to_string());
        }
    }
    // Both are stored TRIMMED (pi's `.trim()` in `agents.ts:885,896` @v0.43.0) so a stray-whitespace value
    // resolves identically everywhere it is consulted.
    if let Some(dt) = settings.default_thinking.as_ref() {
        let trimmed = dt.trim();
        if trimmed.len() != dt.len() {
            settings.default_thinking = Some(trimmed.to_string());
        }
    }
    // SUBA-088 / pi `agents.ts:1150` @v0.64.0: `defaultProvider` is likewise stored trimmed, and
    // so is each per-agent override's `defaultProvider` (`agents.ts:1088`).
    if let Some(dp) = settings.default_provider.as_ref() {
        let trimmed = dp.trim();
        if trimmed.len() != dp.len() {
            settings.default_provider = Some(trimmed.to_string());
        }
    }
    for delta in settings.overrides.values_mut() {
        if let OverrideField::Value(provider) = &delta.default_provider {
            let trimmed = provider.trim();
            if trimmed.len() != provider.len() {
                delta.default_provider = OverrideField::Value(trimmed.to_string());
            }
        }
        // SUBA-100 — pi stores the machine `validateOptionalMachine` returned, i.e. TRIMMED
        // (`agents.ts:982,1121` @v0.68.0).
        if let OverrideField::Value(machine) = &delta.machine {
            let trimmed = machine.trim();
            if trimmed.len() != machine.len() {
                delta.machine = OverrideField::Value(trimmed.to_string());
            }
        }
        // MERGE-NORM / pi `agents.ts:1140-1141` @v0.71.0:
        //
        // ```ts
        // const allowedAgents = parseOverrideStringArrayOrFalse(input.allowedAgents, …);
        // if (allowedAgents !== undefined) override.allowedAgents =
        //     allowedAgents === false ? false : normalizeCapabilityCeilingAllowedAgents(allowedAgents);
        // ```
        //
        // Both halves, in upstream's order and at upstream's moment. The settings-override arm is
        // an agent-sourced CAPABILITY CEILING, so it is held to exactly the rules the agent-file
        // arm (`discovery/frontmatter.rs`) and the runtime-registry arm
        // (`discovery/runtime_registry.rs`) already enforce: an entry with a space, a control
        // character or an over-long name refuses the settings file here — R-SA-009 — instead of
        // travelling verbatim to a consumer that can only silently fail to match it.
        //
        // The trim/drop-empties pass runs FIRST and is not decoration: upstream's
        // `parseOverrideStringArrayOrFalse` drops an empty entry BEFORE the normalizer sees it, so
        // `["", "reviewer"]` is `["reviewer"]` and not a refusal, while `[" rev iewer "]` still is
        // one (trimming cannot rescue the interior space).
        if let OverrideField::Value(names) = &delta.allowed_agents {
            let entries = names
                .iter()
                .map(|name| name.trim())
                .filter(|name| !name.is_empty())
                .map(|name| serde_json::Value::String(name.to_string()))
                .collect::<Vec<_>>();
            let normalized =
                crate::exec::capability_ceiling::normalize_capability_ceiling_allowed_agents(
                    &serde_json::Value::Array(entries),
                )
                .map_err(SubagentError::MalformedSettings)?;
            delta.allowed_agents = OverrideField::Value(normalized);
        }
        // MERGE-NORM / pi `parseToolsOverride` -> `parseOverrideStringArrayOrFalse`
        // (`agents.ts:970-978`, `:935-967`): the `tools` override's LIST arm is trimmed
        // entry-by-entry and empty entries are dropped, before `applyToolsOverride`'s
        // `splitToolList` ever classifies one.
        normalize_tools_override_list(&mut delta.tools);
    }
    if let Some(de) = settings.default_extensions.as_ref() {
        settings.default_extensions = Some(de.iter().map(|item| item.trim().to_string()).collect());
    }
    // SUBA-123b — `agents.ts:1224`: the same `.map(item => item.trim())` upstream applies to
    // `defaultExtensions` just above, so the list this fills agents' `subagentOnlyExtensions` from
    // names the same paths however the operator spaced them. A whitespace-ONLY entry cannot reach
    // here: `validate_agent_dir_lists` rejects it first, as upstream's `!item.trim()` does.
    if let Some(list) = settings.default_subagent_only_extensions.as_ref() {
        settings.default_subagent_only_extensions =
            Some(list.iter().map(|item| item.trim().to_string()).collect());
    }
    // SUBA-123a — same `.map(item => item.trim())` upstream applies to both dir lists
    // (`agents.ts:1232,1240`), so a stray-whitespace entry resolves to the same directory
    // everywhere it is consulted.
    if let Some(dirs) = settings.agent_scan_dirs.as_ref() {
        settings.agent_scan_dirs = Some(dirs.iter().map(|d| d.trim().to_string()).collect());
    }
    if let Some(dirs) = settings.agent_exclude_dirs.as_ref() {
        settings.agent_exclude_dirs = Some(dirs.iter().map(|d| d.trim().to_string()).collect());
    }
    // pi `parseModelScopeConfig(subagentsObject.modelScope, { filePath })` (`agents.ts:731`):
    // `modelScope` is validated by its own parser (not serde's derive), so a malformed block
    // ABORTS discovery per R-SA-009 with a field-naming diagnostic. `SubagentSettings` carries the
    // field as `skip_deserializing`, so this is the ONLY place it is ever populated — before this,
    // serde's tolerance of unknown keys meant a configured `modelScope` was silently discarded and
    // the setting had no effect anywhere (SUBA-003).
    settings.model_scope =
        crate::exec::model_scope::parse_model_scope_config(value.get("modelScope"))
            .map_err(SubagentError::MalformedSettings)?;
    // SUBA-078 / pi `agents.ts:1090-1096`: presence-gated, and the inner `parseThinkingLevel`
    // failure is SWALLOWED and replaced by this outer message — so the observable text is only ever
    // the one below. Note its Oxford `or max`, which differs from `parse_thinking_level`'s own
    // `…, xhigh, max.`; the two strings are not interchangeable.
    if let Some(raw) = value.get("maxThinking") {
        settings.max_thinking = Some(
            crate::exec::thinking_ceiling::parse_thinking_level(
                raw.as_str(),
                "subagents.maxThinking",
            )
            .map_err(|_| {
                // The file path upstream interpolates is not in scope here — this function
                // takes only the raw `subagents` value — so this matches its SIBLING
                // `validate_default_thinking`, which drops the path for the same reason.
                SubagentError::MalformedSettings(
                    "invalid 'maxThinking'; expected one of off, minimal, low, medium, high, \
                         xhigh, or max"
                        .to_string(),
                )
            })?,
        );
    }
    populate_override_tool_budgets(&mut settings, value)?;
    Ok(settings)
}

/// pi `parseToolsOverride` (`agents.ts:970-978`) delegating to `parseOverrideStringArrayOrFalse`
/// (`agents.ts:948-966`) for the LIST arm: every entry is `.trim()`ed and an entry that trims to
/// empty is DROPPED, before the value is ever stored on the override and long before
/// `applyToolsOverride`'s `splitToolList` classifies it.
///
/// [`ToolsOverrideField`]'s `Deserialize` classifies each entry as it reads it, so trimming the
/// already-typed [`ToolRef`] in place would be wrong on the one shape that matters: `" mcp:x "`
/// deserializes as [`ToolRef::Builtin`] (the untrimmed text does not start with `mcp:`), where
/// upstream trims FIRST and therefore reaches `splitToolList` with `"mcp:x"` and yields an MCP
/// direct tool. Each entry is rendered back to its raw settings spelling, trimmed, and
/// re-classified through [`ToolRef::from_tool_string`] — which is exactly upstream's order.
///
/// `mcp:` alone is NOT an empty entry: upstream keeps it (the raw string is non-empty) and
/// `slice(4)` leaves `""`, so the round-trip below preserves that `Mcp("")` rather than dropping
/// it. Only [`ToolRef::ExtensionPath`] has no raw settings spelling — it is unreachable from the
/// string form this override is written in and can only arrive through the adjacently-tagged map
/// form — so it is trimmed in place rather than re-classified.
fn normalize_tools_override_list(field: &mut ToolsOverrideField) {
    let ToolsOverrideField::Value(entries) = field else {
        return;
    };
    let mut normalized = Vec::with_capacity(entries.len());
    for entry in entries.iter() {
        match entry {
            ToolRef::Builtin(name) => {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    normalized.push(ToolRef::from_tool_string(trimmed));
                }
            }
            ToolRef::Mcp(name) => {
                let raw = format!("mcp:{name}");
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    normalized.push(ToolRef::from_tool_string(trimmed));
                }
            }
            ToolRef::ExtensionPath(name) => {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    normalized.push(ToolRef::ExtensionPath(trimmed.to_string()));
                }
            }
        }
    }
    *field = ToolsOverrideField::Value(normalized);
}

/// pi `toolBudget?: ToolBudgetConfig | false` on a per-agent override entry (`agents.ts:102`,
/// applied at `agents.ts:1285`/`agents.ts:1456`).
///
/// [`types::AgentOverrideConfig::tool_budget`] is `skip_deserializing`, so this is the ONLY place
/// it is ever populated — for the same reason `modelScope` above is: a
/// [`crate::discovery::types::ResolvedToolBudget`] must come from the real validator, never
/// straight from user input, or its `hard >= 1` / `soft <= hard` / non-empty-`block` invariant is
/// a lie for every downstream reader. A rejection ABORTS discovery (R-SA-009) carrying pi's own
/// message verbatim, with the offending settings key named so the line is findable.
///
/// The three shapes, matching pi's `if (override.toolBudget !== undefined)` gate:
/// absent -> [`OverrideField::Unset`]; `false` -> [`OverrideField::ExplicitClear`]; an object ->
/// [`OverrideField::Value`] once validated. Any other shape — including `null`, `true`, a number,
/// a string, or an object the validator rejects — is malformed and aborts.
fn populate_override_tool_budgets(
    settings: &mut SubagentSettings,
    value: &serde_json::Value,
) -> Result<(), SubagentError> {
    let Some(entries) = value.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, entry) in entries {
        let Some(raw) = entry.get("toolBudget") else {
            continue;
        };
        // An entry present in the raw JSON but missing from the typed map cannot happen (serde
        // built the map from this same object), but skipping rather than indexing keeps this
        // total.
        let Some(delta) = settings.overrides.get_mut(name) else {
            continue;
        };
        if raw == &serde_json::Value::Bool(false) {
            delta.tool_budget = OverrideField::ExplicitClear;
            continue;
        }
        let label = format!("subagents.agentOverrides.{name}.toolBudget");
        let resolved = crate::exec::tool_budget::validate_tool_budget_config(Some(raw), &label)
            .map_err(SubagentError::MalformedSettings)?;
        delta.tool_budget = match resolved {
            // `raw` is `Some`, so the validator's `Ok(None)` ("nothing supplied") arm is
            // unreachable here; treat it as "said nothing" rather than inventing a budget.
            Some(budget) => OverrideField::Value(budget),
            None => OverrideField::Unset,
        };
    }
    Ok(())
}

/// pi `readSubagentSettings`'s `defaultThinking` gate (`agents.ts:882-889`):
///
/// ```text
/// if ("defaultThinking" in subagentsObject) {
///   if (typeof ... === "string" && ....trim()) defaultThinking = ....trim();
///   else throw new Error(`... have invalid 'defaultThinking'; expected a non-empty string.`);
/// }
/// ```
///
/// The guard is key PRESENCE, so `null`, a number, and `"   "` all throw; only an absent key is
/// silent.
fn validate_default_thinking(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(value) = subagents.get("defaultThinking") else {
        return Ok(());
    };
    if value.as_str().is_some_and(|s| !s.trim().is_empty()) {
        return Ok(());
    }
    Err(SubagentError::MalformedSettings(
        "invalid 'defaultThinking'; expected a non-empty string".to_string(),
    ))
}

/// SUBA-088 / pi `readSubagentSettings`'s `defaultProvider` gate (`agents.ts:1147-1153` @v0.64.0),
/// the same shape as [`validate_default_thinking`]:
///
/// ```text
/// if ("defaultProvider" in subagentsObject) {
///   if (typeof ... === "string" && ....trim()) defaultProvider = ....trim();
///   else throw new Error(`... have invalid 'defaultProvider'; expected a non-empty string.`);
/// }
/// ```
///
/// Presence-gated: `null`, a number, `false` and `"   "` all throw; only an absent key is silent.
/// Before this gate existed the key deserialized into nothing and was dropped without a word.
fn validate_default_provider(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(value) = subagents.get("defaultProvider") else {
        return Ok(());
    };
    if value.as_str().is_some_and(|s| !s.trim().is_empty()) {
        return Ok(());
    }
    Err(SubagentError::MalformedSettings(
        "invalid 'defaultProvider'; expected a non-empty string".to_string(),
    ))
}

/// SUBA-088 / pi `parseBuiltinOverride`'s `defaultProvider` arm (`agents.ts:1086-1089` @v0.64.0):
///
/// ```text
/// if ("defaultProvider" in input) {
///   if (input.defaultProvider === false) override.defaultProvider = false;
///   else if (typeof input.defaultProvider === "string" && input.defaultProvider.trim()) override.defaultProvider = input.defaultProvider.trim();
///   else throw new Error(`Builtin override '${name}' in '${filePath}' has invalid 'defaultProvider'; expected a non-empty string or false.`);
/// }
/// ```
///
/// Runs against the RAW object because serde's untagged [`OverrideField<String>`] would accept
/// `""` as a `Value` and a `true` as an `ExplicitClear`, neither of which upstream admits. The file
/// path upstream interpolates is not in scope here (this function takes only the raw `subagents`
/// value), so it is dropped exactly as [`validate_default_thinking`] drops it; the agent name is
/// kept so the offending entry is findable.
fn validate_override_default_providers(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(entries) = subagents.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, entry) in entries {
        let Some(raw) = entry.get("defaultProvider") else {
            continue;
        };
        let valid = raw == &serde_json::Value::Bool(false)
            || raw.as_str().is_some_and(|s| !s.trim().is_empty());
        if !valid {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' has invalid 'defaultProvider'; expected a non-empty \
                 string or false."
            )));
        }
    }
    Ok(())
}

/// SUBA-096 — pi `parseBuiltinOverride`'s three arms for the keys this port now models
/// (`agents.ts:1016-1021`, `:1029-1032`, `:1079-1084` @v0.68.0), checked against the RAW object
/// before serde runs, for the reason [`validate_override_default_providers`] states: serde's own
/// error names no field, and two of the three would otherwise be ACCEPTED wrongly —
///
/// - `outputMode: false` would be refused by serde with a generic message (pi: its own message);
/// - `acceptanceRole: "reviewer"` would fail `OverrideField<AcceptanceRole>`'s untagged parse with
///   "data did not match any variant", naming nothing.
///
/// Presence-gated like every sibling: only an absent key is silent. The file path upstream
/// interpolates is not in scope here and is dropped exactly as the siblings drop it; the reader
/// ([`read_subagent_settings_file`]) prefixes it.
/// SUBA-178 — pi `parseBuiltinOverrideEntry` (`src/agents/agents.ts:1034-1036` @ad11b7ab),
/// checked at the top of every entry: a settings override cannot name a launcher, because a
/// launcher is an argv from the USER config and must be chosen by a user agent file. Without this
/// refusal the key would be dropped as "not an override key" and the builtin would run unwrapped.
/// House convention drops upstream's ` in '<file>'` (the settings-file prefix carries it).
fn validate_override_launcher_key(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(entries) = subagents.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, entry) in entries {
        if entry.get("launcher").is_some() {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' sets 'launcher', which settings overrides do not support; set 'launcher' in a user agent file instead."
            )));
        }
    }
    Ok(())
}

fn validate_override_suba096_keys(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(entries) = subagents.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, entry) in entries {
        if let Some(raw) = entry.get("outputMode")
            && raw.as_str() != Some("inline")
            && raw.as_str() != Some("file-only")
        {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' has invalid 'outputMode'; expected 'inline' or 'file-only'."
            )));
        }
        if let Some(raw) = entry.get("fast")
            && !raw.is_boolean()
        {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' has invalid 'fast'; expected a boolean."
            )));
        }
        if let Some(raw) = entry.get("acceptanceRole")
            && raw.as_str() != Some("read-only")
            && raw.as_str() != Some("writer")
            && raw != &serde_json::Value::Bool(false)
        {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' has invalid 'acceptanceRole'; expected 'read-only', 'writer', or false."
            )));
        }
    }
    Ok(())
}

/// SUBA-157 — pi `parseBuiltinOverrideEntry`'s `advertise` arm (`src/agents/agents.ts:1047-1050`
/// @ad11b7ab): a boolean, else THROW with
/// `Builtin override '<name>' in '<file>' has invalid 'advertise'; expected a boolean.` Checked
/// against the RAW object before serde, like its siblings; the file half of the message is the
/// `settings file '<path>': ` prefix [`read_subagent_settings_file`] adds to every refusal.
fn validate_override_advertise_key(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(entries) = subagents.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, entry) in entries {
        if let Some(raw) = entry.get("advertise")
            && !raw.is_boolean()
        {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' has invalid 'advertise'; expected a boolean."
            )));
        }
    }
    Ok(())
}

/// SUBA-100 — pi `parseBuiltinOverride`'s `machine` arm (`agents.ts:1118-1121` @v0.68.0):
/// `false` clears, anything else goes through `validateOptionalMachine` with the label
/// `Builtin override '<name>' in '<file>' field 'machine'` and THROWS on a bad value. Checked
/// against the RAW object before serde, like its siblings. The file half of the label is added by
/// [`read_subagent_settings_file`]'s `settings file '<path>': ` prefix, which every settings
/// refusal in this port carries.
fn validate_override_machine_key(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(entries) = subagents.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, entry) in entries {
        crate::placement::validate_optional_machine(
            entry.get("machine"),
            &format!("Builtin override '{name}' field 'machine'"),
        )
        .map_err(SubagentError::MalformedSettings)?;
    }
    Ok(())
}

/// SUBA-101 / SUBA-102 — pi `parseBuiltinOverride`'s arms for `inheritGlobalContext`
/// (`agents.ts:1055-1060` @v0.68.0: a boolean, else THROW) and `mutationTools` (`:1152`, through
/// `parseOverrideStringArrayOrFalse`, `:947-966`: an array whose every entry is a string, or the
/// literal `false`, else THROW), checked against the RAW object before serde runs for the reason
/// [`validate_override_default_providers`] states — serde's own error names no field.
///
/// The trim / drop-empty half of `parseOverrideStringArrayOrFalse` is applied where the override
/// lands (`merge.rs`), because serde carries the raw list verbatim.
fn validate_override_context_and_mutation_keys(
    subagents: &serde_json::Value,
) -> Result<(), SubagentError> {
    let Some(entries) = subagents.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    for (name, entry) in entries {
        if let Some(raw) = entry.get("inheritGlobalContext")
            && !raw.is_boolean()
        {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' has invalid 'inheritGlobalContext'; expected a boolean."
            )));
        }
        if let Some(raw) = entry.get("mutationTools")
            && raw != &serde_json::Value::Bool(false)
            && !raw
                .as_array()
                .is_some_and(|items| items.iter().all(serde_json::Value::is_string))
        {
            return Err(SubagentError::MalformedSettings(format!(
                "Builtin override '{name}' has invalid 'mutationTools'; expected an array of strings or false."
            )));
        }
    }
    Ok(())
}

/// SUBA-096 / SUBA-123c — the non-fatal half of the settings census: one warning per key no reader
/// consumes, at BOTH levels of the `subagents` block (see [`types::SubagentSettings::warnings`]).
///
/// Two passes:
///
/// 1. **Top level** (SUBA-123c). The known set is [`types::SubagentSettings`]'s own serde field list
///    plus the keys this port reads from the raw object rather than through serde — `modelScope` and
///    `maxThinking` (both `skip_deserializing`, populated by [`parse_subagent_settings`]) — plus the
///    keys OTHER modules of this crate read off the same block: `projectRootResolution`
///    ([`read_project_root_resolution`]-equivalent, this module), `machines`
///    (`crate::placement::resolve`) and `watchdog` (`crate::watchdog::settings`). Upstream keys with
///    no reader here are [`types::UNPORTED_SUBAGENTS_KEYS`].
///
///    This pass is the mechanism the row was filed for: before it, a top-level
///    `subagents.<anything>` no reader consumes produced NO diagnostic at all, so a typo'd or
///    unported key vanished — which is how `agentScanDirs`/`agentExcludeDirs`/
///    `defaultSubagentOnlyExtensions` went unnoticed in the first place.
///
/// 2. **Per override entry** (SUBA-096). The known set is [`types::AgentOverrideConfig`]'s own serde
///    field list plus `toolBudget`, which is `skip_deserializing` (populated by
///    [`populate_override_tool_budgets`]) and so absent from that list while still read.
///
/// Neither pass is fatal: an unknown key is a diagnostic, not R-SA-009's abort, because a strict
/// parse would take a whole settings file down over one stray key.
fn subagent_settings_warnings(subagents: &serde_json::Value) -> Vec<String> {
    let mut warnings = Vec::new();
    if let Some(top) = subagents.as_object() {
        let mut known: Vec<&str> = key_census::struct_fields::<types::SubagentSettings>().to_vec();
        known.extend([
            // Populated from the raw value by `parse_subagent_settings`, not by serde.
            "modelScope",
            "maxThinking",
            // Read by other modules off the same block.
            "projectRootResolution",
            "machines",
            "watchdog",
        ]);
        let census = key_census::census(top, &known, types::UNPORTED_SUBAGENTS_KEYS);
        for (key, landing) in &census.unported {
            warnings.push(format!(
                "subagents.{key} is not supported by this port ({landing}); it has no effect"
            ));
        }
        for key in &census.unknown {
            warnings.push(format!(
                "subagents.{key} is not a subagent settings key (ignored)"
            ));
        }
    }
    warnings.extend(override_key_warnings(subagents));
    warnings
}

/// [`subagent_settings_warnings`]' second pass — the per-`agentOverrides.<name>` census (SUBA-096).
fn override_key_warnings(subagents: &serde_json::Value) -> Vec<String> {
    let Some(entries) = subagents.get("agentOverrides").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut known: Vec<&str> = key_census::struct_fields::<types::AgentOverrideConfig>().to_vec();
    known.push("toolBudget");
    let mut warnings = Vec::new();
    for (name, entry) in entries {
        let Some(object) = entry.as_object() else {
            continue;
        };
        let key_census = key_census::census(object, &known, types::UNPORTED_OVERRIDE_KEYS);
        for (key, landing) in &key_census.unported {
            warnings.push(format!(
                "agentOverrides.{name}.{key} is not supported by this port ({landing}); it has no effect"
            ));
        }
        for key in &key_census.unknown {
            warnings.push(format!(
                "agentOverrides.{name}.{key} is not an override key (ignored)"
            ));
        }
    }
    warnings
}

/// pi `readSubagentSettings`'s `defaultExtensions` gate (`agents.ts:890-897`): the value must be an
/// ARRAY whose every entry is a non-empty string. An EMPTY array is legal — pi's `.some(...)` guard
/// passes vacuously — and means "no extensions", which is distinct from an absent key.
fn validate_default_extensions(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    let Some(value) = subagents.get("defaultExtensions") else {
        return Ok(());
    };
    let ok = value.as_array().is_some_and(|items| {
        items
            .iter()
            .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty()))
    });
    if ok {
        return Ok(());
    }
    Err(SubagentError::MalformedSettings(
        "invalid 'defaultExtensions'; expected an array of non-empty strings".to_string(),
    ))
}

/// SUBA-123a — pi's `agentScanDirs`/`agentExcludeDirs` validation (`agents.ts:1226-1241`
/// @v0.71.0), the exact twin of [`validate_default_extensions`]: each key, when present, MUST be
/// an array of non-empty strings, and anything else ABORTS discovery (R-SA-009).
///
/// Run BEFORE serde for the reason [`parse_subagent_settings`] documents: serde's derived error
/// for a wrong type names no field. Without this, `#[serde(default)]` on
/// [`types::SubagentSettings`] silently swallowed a string or a number here and discovery ran with
/// no extra roots and no exclusions at all — the failure mode the row was filed for.
fn validate_agent_dir_lists(subagents: &serde_json::Value) -> Result<(), SubagentError> {
    for key in [
        "agentScanDirs",
        "agentExcludeDirs",
        // SUBA-123b — pi validates `defaultSubagentOnlyExtensions` with the identical
        // array-of-non-empty-strings check and the identical message shape (`agents.ts:1218-1225`
        // @v0.71.0), so it shares this loop rather than growing a third near-copy.
        "defaultSubagentOnlyExtensions",
    ] {
        let Some(value) = subagents.get(key) else {
            continue;
        };
        let ok = value.as_array().is_some_and(|items| {
            items
                .iter()
                .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty()))
        });
        if !ok {
            return Err(SubagentError::MalformedSettings(format!(
                "invalid '{key}'; expected an array of non-empty strings"
            )));
        }
    }
    Ok(())
}

/// Read one on-disk `settings.json` file and extract its typed `subagents` block (pi
/// `readSubagentSettings`, `agents.ts:851-919`). Mirrors pi's outcome taxonomy:
/// - an **absent** file yields the all-default [`SubagentSettings`] (the common "no customization"
///   case — NOT an error);
/// - a file that cannot be read, does not parse as JSON, or is not a JSON object aborts with
///   [`SubagentError::MalformedSettings`] (R-SA-009), the offending path named in the message;
/// - a present-but-non-object `subagents` value yields the all-default settings (pi returns its
///   `EMPTY_SUBAGENT_SETTINGS` for that shape rather than throwing);
/// - a present **object** `subagents` value is parsed (and its `defaultModel` validated) via
///   [`parse_subagent_settings`].
pub fn read_subagent_settings_file(path: &Path) -> Result<SubagentSettings, SubagentError> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SubagentSettings::default());
        }
        Err(e) => {
            return Err(SubagentError::MalformedSettings(format!(
                "Failed to read settings file '{}': {e}",
                path.display()
            )));
        }
    };
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| {
        SubagentError::MalformedSettings(format!(
            "Failed to parse settings file '{}': {e}",
            path.display()
        ))
    })?;
    if !value.is_object() {
        return Err(SubagentError::MalformedSettings(format!(
            "Settings file '{}' must contain a JSON object.",
            path.display()
        )));
    }
    // A `subagents` value that is present but not an object is treated as "no customization" (pi
    // returns EMPTY_SUBAGENT_SETTINGS), so only forward an object value to the strict parser.
    let subagents = value.get("subagents").filter(|v| v.is_object());
    parse_subagent_settings(subagents).map_err(|e| match e {
        // Prefix the originating file path so R-SA-009's surfaced error names the offending file
        // (pi includes the settings path in every malformed-settings message).
        SubagentError::MalformedSettings(msg) => {
            SubagentError::MalformedSettings(format!("settings file '{}': {msg}", path.display()))
        }
        other => other,
    })
}

/// Read and layer the user-scope and project-scope `settings.json` `subagents` blocks into one
/// resolved [`SubagentSettings`] (pi's two `readSubagentSettings(...)` calls plus the
/// project-over-user resolution `discoverAgents` performs inline, `agents.ts:1731-1735` +
/// `716-728`). Resolution (R-SA-012/R-SA-133):
/// - per-agent `agentOverrides.<name>`: the **project** entry wins over a same-named **user** entry
///   (only one is ever applied to a given agent name);
/// - `defaultModel` / `defaultProvider` / `disableBuiltins` / `disableThinking`: the **project** value wins when
///   present, else the **user** value — so a project `disableBuiltins: false` re-enables what a user
///   `disableBuiltins: true` disabled, and a project `defaultModel` overrides a user one.
///
/// A malformed file at EITHER scope aborts discovery (R-SA-009).
pub fn load_layered_subagent_settings(
    user_settings_path: &Path,
    project_settings_path: Option<&Path>,
) -> Result<SubagentSettings, SubagentError> {
    let user = read_subagent_settings_file(user_settings_path)?;
    let project = match project_settings_path {
        Some(p) => read_subagent_settings_file(p)?,
        None => SubagentSettings::default(),
    };
    Ok(resolve_layered_subagent_settings(user, project))
}

/// Read the user- and project-scope `settings.json` `subagents` blocks into a [`LayeredOverrideSettings`],
/// carrying BOTH scopes UNFLATTENED plus each scope's own path (Tier 7). This is what `merge.rs`
/// consumes so it can resolve project-beats-user precedence at APPLICATION time and record the real
/// winning scope + settings-file path in each overridden agent's provenance — unlike
/// [`load_layered_subagent_settings`], which pre-flattens the two scopes (losing which scope an
/// override came from) and is retained only as a scalar-resolution utility.
///
/// A malformed file at EITHER scope aborts discovery (R-SA-009), the offending path named in the
/// message (via [`read_subagent_settings_file`]). An absent file at either scope is the common
/// no-customization case and yields that scope's all-default [`SubagentSettings`] (not an error) —
/// but its path is still recorded, mirroring pi's non-null `userSettingsPath`/`projectSettingsPath`.
pub fn load_layered_override_settings(
    user_settings_path: &Path,
    project_settings_path: Option<&Path>,
) -> Result<LayeredOverrideSettings, SubagentError> {
    let user = read_subagent_settings_file(user_settings_path)?;
    let project = match project_settings_path {
        Some(p) => read_subagent_settings_file(p)?,
        None => SubagentSettings::default(),
    };
    Ok(LayeredOverrideSettings {
        user,
        project,
        user_settings_path: user_settings_path.to_path_buf(),
        project_settings_path: project_settings_path.map(Path::to_path_buf),
    })
}

/// Pure user+project [`SubagentSettings`] resolution (see [`load_layered_subagent_settings`]),
/// factored out so it can be exercised deterministically without touching the filesystem. Project
/// wins over user on every scalar (via [`Option::or`], project first) and per-agent override name
/// (project entries overwrite user entries in the merged map).
fn resolve_layered_subagent_settings(
    user: SubagentSettings,
    project: SubagentSettings,
) -> SubagentSettings {
    let mut overrides = user.overrides;
    for (name, delta) in project.overrides {
        overrides.insert(name, delta);
    }
    SubagentSettings {
        overrides,
        default_model: project.default_model.or(user.default_model),
        // SUBA-088 / pi `resolveSubagentDefaultProvider` (`agents.ts:1242-1249` @v0.64.0) —
        // project-wins-outright, exactly like `defaultModel`.
        default_provider: project.default_provider.or(user.default_provider),
        // pi `resolveSubagentDefaultThinking`/`resolveSubagentDefaultExtensions`
        // (`agents.ts:946-973`) — project-wins-outright, exactly like `defaultModel`.
        default_thinking: project.default_thinking.or(user.default_thinking),
        default_extensions: project.default_extensions.or(user.default_extensions),
        // SUBA-123a — `agentScanDirs` is read PER SCOPE by the dir-assembly step
        // (`agents.ts:2948-2949` feeds each scope's own list into that scope's dir list), and
        // `agentExcludeDirs` UNIONs both scopes at `agentExclusionRoots` (`agents.ts:2417`). This
        // flattened view therefore has no directory consumer; it exists so the layered settings
        // still SHOW what was configured (doctor/`list`) and follows the project-wins-outright rule
        // every other key above uses rather than inventing a third precedence shape.
        // SUBA-123b / pi `resolveSubagentDefaultSubagentOnlyExtensions` (`agents.ts:1392-1399`) —
        // project-wins-outright, exactly like `defaultExtensions`.
        default_subagent_only_extensions: project
            .default_subagent_only_extensions
            .or(user.default_subagent_only_extensions),
        agent_scan_dirs: project.agent_scan_dirs.or(user.agent_scan_dirs),
        agent_exclude_dirs: project.agent_exclude_dirs.or(user.agent_exclude_dirs),
        disable_builtins: project.disable_builtins.or(user.disable_builtins),
        disable_thinking: project.disable_thinking.or(user.disable_thinking),
        // pi `projectSettings.modelScope ?? userSettings.modelScope` (`agents.ts:1738`) — the same
        // project-wins-outright rule [`LayeredOverrideSettings::model_scope`] applies.
        model_scope: project.model_scope.or(user.model_scope),
        // SUBA-078 / pi `resolveSubagentMaxThinking` (`agents.ts:1190-1197`) — project-wins-outright,
        // the same rule every other settings key above follows.
        max_thinking: project.max_thinking.or(user.max_thinking),
        // Diagnostics are about FILES, not effective values: both scopes' stated keys are
        // reported, whichever entry wins.
        warnings: user.warnings.into_iter().chain(project.warnings).collect(),
    }
}

// -------------------------------------------------------------------------------------------
// Directory-walk (R-SA-004/005/006/007): User/Project agent-file scanning
// -------------------------------------------------------------------------------------------

/// Directory basenames a discovery walk never descends into (pi `DISCOVERY_PRUNED_DIR_NAMES`,
/// `agents.ts:1373`).
const DISCOVERY_PRUNED_DIR_NAMES: &[&str] = &[".git", "node_modules"];

/// pi `isDiscoveryNestedProjectRoot` (`agents.ts:1375-1377`): a directory that carries a project
/// config dir (`getProjectConfigDir`, cyrup's [`PROJECT_CONFIG_DIR_SEGMENT`]) or a
/// [`LEGACY_AGENTS_DIR_SEGMENT`] dir is somebody ELSE's project root.
fn is_discovery_nested_project_root(dir: &Path) -> bool {
    dir.join(PROJECT_CONFIG_DIR_SEGMENT).is_dir() || dir.join(LEGACY_AGENTS_DIR_SEGMENT).is_dir()
}

/// pi `shouldPruneDiscoveryDir` (`agents.ts:1379-1383`) — whether a discovery walk rooted at
/// `root` must NOT descend into the child directory `dir` (basename `dir_name`).
///
/// Three reasons, in pi's order:
///
/// 1. the basename is `.git` or `node_modules` — object stores and dependency trees hold no agent
///    files, and a `node_modules` walk is unbounded work on every discovery pass (a vendored
///    package that ships its own `*.md` would also be silently discovered as an agent);
/// 2. the directory contains a `.git` entry — a nested repository or submodule, i.e. a different
///    project's content that happens to live inside this tree;
/// 3. the directory is a nested PROJECT ROOT of its own (`.cyrup/` or `.agents/`) and is not the
///    walk root itself — its agents belong to that project's own discovery, at that project's own
///    scope, and hoisting them into this walk would let a checked-out sibling repo redefine this
///    repo's agent names.
///
/// Never applied to `root` itself: reason 3 is explicitly gated on `dir != root` (pi's
/// `path.resolve(dir) !== path.resolve(rootDir)`) so a walk rooted at a project root still scans.
pub(crate) fn should_prune_discovery_dir(root: &Path, dir: &Path, dir_name: &str) -> bool {
    if DISCOVERY_PRUNED_DIR_NAMES.contains(&dir_name) {
        return true;
    }
    if dir.join(".git").exists() {
        return true;
    }
    dir != root && is_discovery_nested_project_root(dir)
}

/// One tier's (or one directory's) agent-file scan: the definitions that parsed, plus SUBA-086's
/// per-file diagnostics for the ones that did not — pi `loadAgentsFromDefinitionFiles`' return
/// shape `{ agents: AgentConfig[]; diagnostics: AgentDiscoveryDiagnostic[] }` (`agents.ts:1959`
/// @v0.64.0).
#[derive(Debug, Default)]
pub(crate) struct AgentFileScan {
    pub(crate) agents: Vec<AgentDefinition>,
    pub(crate) diagnostics: Vec<AgentDiscoveryDiagnostic>,
}

impl AgentFileScan {
    fn extend(&mut self, other: AgentFileScan) {
        self.agents.extend(other.agents);
        self.diagnostics.extend(other.diagnostics);
    }
}

/// Recursively walk `root` for agent `.md` files, alphabetical-by-filename, depth-first
/// (R-SA-004), excluding any subtree rooted at a directory segment literally named
/// [`SKILLS_DIR_SEGMENT`] (R-SA-007). Each file is parsed via
/// [`frontmatter::parse_agent_file_checked`]: a file missing `name`/`description` is silently
/// skipped (R-SA-005), and a file whose frontmatter fails validation is skipped AND recorded as
/// an [`AgentDiscoveryDiagnostic`] (SUBA-086; pi's per-file catch, `agents.ts:2149-2151`
/// @v0.64.0) — either way the walk continues unaffected (R-SA-005's "discovery of other files
/// MUST continue unaffected").
///
/// A `root` that does not exist (or is not readable) yields an empty scan, not an error — an
/// absent scope directory is a normal, unconfigured-scope condition, not a malformed-discovery
/// one (mirrors `discovery::chains::scan_chain_dir`'s identical convention).
///
/// Returned in scan order (which, per R-SA-004, is exactly the order that determines same-scope
/// collision winners once handed to `merge::reduce_last_seen_wins`/`reduce_first_seen_wins`).
pub(crate) fn walk_agent_dir_checked(root: &Path, source: AgentSource) -> AgentFileScan {
    walk_agent_dir_checked_excluding(root, source, &[])
}

/// [`walk_agent_dir_checked`] with SUBA-123a's `subagents.agentExcludeDirs` roots applied.
///
/// The exclusion test runs at TWO depths, matching pi's `inspectAgentDefinitionDirectory`
/// (`agents.ts:1897`, `:1929` @v0.71.0): the walk root itself (an excluded root yields an empty
/// scan, exactly as an absent one does), and EVERY entry inside a walked directory. The second
/// test is the load-bearing one — excluding only the roots would let an excluded subtree that
/// happens to sit inside a non-excluded discovery root be walked anyway.
pub(crate) fn walk_agent_dir_checked_excluding(
    root: &Path,
    source: AgentSource,
    exclusions: &[agent_dirs::ExclusionRoot],
) -> AgentFileScan {
    let mut out = AgentFileScan::default();
    if agent_dirs::is_excluded(exclusions, root) {
        return out;
    }
    walk_agent_dir_into(root, root, source, exclusions, &mut out);
    out
}

/// [`walk_agent_dir_checked`] with the diagnostics dropped — the pre-SUBA-086 shape, kept for
/// callers that only want the parsed definitions.
#[must_use]
pub fn walk_agent_dir(root: &Path, source: AgentSource) -> Vec<AgentDefinition> {
    walk_agent_dir_checked(root, source).agents
}

fn walk_agent_dir_into(
    root: &Path,
    dir: &Path,
    source: AgentSource,
    exclusions: &[agent_dirs::ExclusionRoot],
    out: &mut AgentFileScan,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();

    for path in children {
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        // SUBA-123a / pi `inspectAgentDefinitionDirectory` (`agents.ts:1929`): the exclusion test
        // is per ENTRY, before the directory/file split, so an excluded subtree nested inside a
        // non-excluded discovery root is skipped and an excluded individual `.md` file is too.
        if agent_dirs::is_excluded(exclusions, &path) {
            continue;
        }

        if path.is_dir() {
            // R-SA-007: never descend into a directory segment reserved for skill bundling.
            if file_name == SKILLS_DIR_SEGMENT {
                continue;
            }
            // pi `listFilesRecursive` (`agents.ts:1399`): `.git`/`node_modules`, nested
            // repositories and nested project roots are pruned, not walked.
            if should_prune_discovery_dir(root, &path, file_name) {
                continue;
            }
            walk_agent_dir_into(root, &path, source, exclusions, out);
            continue;
        }

        if path.extension().and_then(|e| e.to_str()) != Some(AGENT_FILE_EXTENSION) {
            continue;
        }
        // Chain files use the double-suffix `.chain.md` — never mistake one for a plain agent
        // `.md` file (chain discovery is `discovery::chains`'s own, separate walk).
        if file_name.ends_with(".chain.md") {
            continue;
        }

        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        match frontmatter::parse_agent_file_checked(&content, source, &path) {
            Ok(Some(def)) => out.agents.push(def),
            Ok(None) => {}
            Err(diagnostic) => out.diagnostics.push(diagnostic),
        }
    }
}

/// Walk multiple User/Project agent directories in fixed scan order, concatenating their
/// per-directory [`walk_agent_dir_checked`] results into one flat, scan-ordered scan — the shape
/// `merge::reduce_last_seen_wins` expects for its own last-directory-scanned-wins reduction
/// (R-SA-002).
fn walk_agent_dirs(
    roots: &[PathBuf],
    source: AgentSource,
    exclusions: &[agent_dirs::ExclusionRoot],
) -> AgentFileScan {
    let mut out = AgentFileScan::default();
    for root in roots {
        // SUBA-123a — upstream filters the dir LIST before walking (`.filter((dir) =>
        // !isExcluded(dir))`, `agents.ts:2651`/`:2655`) and `walk_agent_dir_checked_excluding`
        // applies the identical test to its own root, so an excluded directory contributes nothing.
        out.extend(walk_agent_dir_checked_excluding(root, source, exclusions));
    }
    out
}

// -------------------------------------------------------------------------------------------
// Package tier (R-SA-020/021): cyrup-resources manifest plumbing, bespoke precedence
// -------------------------------------------------------------------------------------------

/// Expand one manifest-resolved `agents` entry (`cyrup_resources::ResolvedManifest::agents`) into
/// zero or more parsed [`AgentDefinition`]s. A manifest entry is **not** guaranteed to already be
/// a concrete file: `resolve_manifest`'s `resolve_entries` only fully expands a directory entry
/// into its member files when the manifest also declares at least one override pattern (`!`/`+`/
/// `-`) for that resource kind — the common, override-free case (a plain `agents = ["./agents"]`
/// declaration, R-SA-020) instead yields the **directory root itself** as the sole entry (mirrors
/// `cyrup_resources::discovery`'s own skill-loading call sites, which handle the identical
/// file-vs-directory duality via `if sdir.is_file() { load_one_skill(...) } else {
/// scan_skill_root(...) }`, `discovery.rs`'s installed-packages loop). This function is this
/// crate's analog: a file entry is parsed directly; a directory entry is expanded via
/// [`walk_agent_dir`] (R-SA-004/005/006/007 all apply uniformly to that expansion, since it is
/// the exact same walk User/Project tiers use).
fn expand_manifest_agent_entry(
    entry: &Path,
    source: AgentSource,
    exclusions: &[agent_dirs::ExclusionRoot],
    out: &mut AgentFileScan,
) {
    if entry.is_file() {
        let Ok(content) = std::fs::read_to_string(entry) else {
            return;
        };
        match frontmatter::parse_agent_file_checked(&content, source, entry) {
            Ok(Some(def)) => out.agents.push(def),
            Ok(None) => {}
            Err(diagnostic) => out.diagnostics.push(diagnostic),
        }
    } else if entry.is_dir() {
        out.extend(walk_agent_dir_checked_excluding(entry, source, exclusions));
    }
    // A non-existent entry (dangling manifest declaration) is silently skipped — not this
    // function's place to surface a diagnostic (see `scan_package_agents`'s own doc for why
    // package-manifest-level failures are not duplicated here).
}

/// Enumerate every installed package's declared `agents` manifest entries, in the fixed
/// project-scope-then-global-scope order `cyrup_resources::discovery::discover`'s own installed-
/// package loop uses (`discovery.rs`'s "Pi pushes project-scope packages before global ones"
/// comment) — mirrored here exactly rather than re-derived independently, so this crate's
/// package-tier scan order never silently disagrees with `cyrup-resources`' own skill/prompt
/// enumeration order over the identical `installed_packages` list. Each manifest-resolved `agents`
/// entry (R-SA-020) is expanded via [`expand_manifest_agent_entry`] and parsed via
/// [`frontmatter::parse_agent_file`] with `package_name` left exactly as each file's own
/// frontmatter declares — this function does not inject a package-derived name of its own; per
/// R-SA-008, the runtime name is `{package}.{local_name}` driven purely by each agent file's
/// literal `package:` frontmatter field, matching pi-subagents' own per-file (not per-manifest)
/// package-identity source of truth.
///
/// A Project-scope package is skipped entirely when `trusted_project` is `false` (mirroring
/// `cyrup_resources::discovery`'s identical fail-closed trust gate over the same
/// `InstalledPackage` list) — never silently trusted just because this crate's own discovery
/// pass runs independently of `cyrup-resources`' own.
///
/// A package whose manifest fails to resolve (`resolve_manifest` returns `Err`, e.g. malformed
/// `cyrup.toml`) is skipped for agent purposes with no diagnostic surfaced by this function — R-
/// SA-009's three-way throw/silent-skip/diagnostic taxonomy does not have a package-manifest-
/// level case of its own; `cyrup-resources`' own discovery pass is the authoritative place such a
/// failure is already surfaced as a warning for skills/prompts, so this crate does not duplicate
/// that reporting for agents.
pub fn scan_package_agents(cfg: &AgentDiscoveryConfig) -> Vec<AgentDefinition> {
    scan_package_agents_checked(cfg).agents
}

/// [`scan_package_agents`] plus SUBA-086's per-file diagnostics.
pub(crate) fn scan_package_agents_checked(cfg: &AgentDiscoveryConfig) -> AgentFileScan {
    let mut ordered: Vec<&InstalledPackage> = cfg.installed_packages.packages.iter().collect();
    ordered.sort_by_key(|p| match p.scope {
        InstallScope::Project => 0u8,
        InstallScope::Global => 1u8,
    });

    let mut out = AgentFileScan::default();
    for pkg in ordered {
        if pkg.scope == InstallScope::Project && !cfg.trusted_project {
            continue;
        }
        let Some(dir) = installed_dir(
            &pkg.source,
            pkg.scope,
            &pkg.id,
            &cfg.global_dir,
            cfg.project_root.as_deref(),
        ) else {
            continue;
        };
        let Ok(manifest) = resolve_manifest(&dir) else {
            continue;
        };
        for agent_entry in &manifest.agents {
            // SUBA-123a / pi `packageSubagentPaths.agents.filter((entry) => !isExcluded(entry.dir))`
            // (`agents.ts:2659`, `:2964`): a package's own agent directory is excludable too, so a
            // vendored package's agents can be removed from discovery without uninstalling it.
            if cfg.is_excluded(agent_entry) {
                continue;
            }
            expand_manifest_agent_entry(
                agent_entry,
                AgentSource::Package,
                &cfg.agent_exclusion_roots,
                &mut out,
            );
        }
    }
    out
}

/// Enumerate the on-disk directories every installed package contributes as **chain** scopes
/// (R-SA-015/020), in the same fixed project-then-global order (and behind the identical fail-closed
/// `trusted_project` gate) [`scan_package_agents`] uses. Chains share the agents directory (a
/// package's `.chain.md`/`.chain.json` files live alongside its `.md` agent files, exactly as
/// pi-subagents' `extractSubagentPathsFromPackageRoot` returns both an `agents` and a `chains` list
/// rooted at the same package subagent directory, `agents.ts:387-436`), so each manifest-declared
/// `agents` directory entry is also a chain scope. Only **directory** manifest entries are returned
/// (a chain scope is scanned via [`crate::discovery::chains::scan_chain_dir`], which walks a
/// directory root); an individual-file `agents` entry contributes no chain scope of its own here.
///
/// The returned `(dir, AgentSource::Package)` pairs are appended to the User/Project chain scopes
/// [`run_discovery`] scans, so a package-provided chain is discovered at `AgentSource::Package`
/// scope and — per R-SA-015 — survives alongside any same-named User/Project chain rather than being
/// merged away.
pub fn scan_package_chain_scopes(cfg: &AgentDiscoveryConfig) -> Vec<(PathBuf, AgentSource)> {
    let mut ordered: Vec<&InstalledPackage> = cfg.installed_packages.packages.iter().collect();
    ordered.sort_by_key(|p| match p.scope {
        InstallScope::Project => 0u8,
        InstallScope::Global => 1u8,
    });

    let mut scopes = Vec::new();
    for pkg in ordered {
        if pkg.scope == InstallScope::Project && !cfg.trusted_project {
            continue;
        }
        let Some(dir) = installed_dir(
            &pkg.source,
            pkg.scope,
            &pkg.id,
            &cfg.global_dir,
            cfg.project_root.as_deref(),
        ) else {
            continue;
        };
        let Ok(manifest) = resolve_manifest(&dir) else {
            continue;
        };
        for agent_entry in &manifest.agents {
            if agent_entry.is_dir() {
                scopes.push((agent_entry.clone(), AgentSource::Package));
            }
        }
    }
    scopes
}

/// Load the builtin agents tier via the same `cyrup-resources` manifest plumbing (R-SA-020),
/// applied to `cfg.builtin_agents_dir`. `None`/a non-existent directory yields an empty `Vec`,
/// not an error — an unconfigured builtin directory (e.g. a minimal test harness with no bundled
/// personas) is a normal condition.
pub fn scan_builtin_agents(cfg: &AgentDiscoveryConfig) -> Vec<AgentDefinition> {
    scan_builtin_agents_checked(cfg).agents
}

/// [`scan_builtin_agents`] plus SUBA-086's per-file diagnostics.
pub(crate) fn scan_builtin_agents_checked(cfg: &AgentDiscoveryConfig) -> AgentFileScan {
    let Some(dir) = cfg.builtin_agents_dir.as_ref() else {
        return AgentFileScan::default();
    };
    let Ok(manifest) = resolve_manifest(dir) else {
        // A builtin directory that fails manifest resolution (e.g. no recognizable manifest
        // shape and no conventional `agents/` subdirectory) is treated as "no builtin agents
        // declared" rather than an error — `resolve_manifest`'s own auto-discovery fallback
        // already covers the common "just a directory of files" builtin-agents-dir shape by
        // detecting a conventional `agents/` child dir; a directory that is itself already the
        // agents root (no `agents/` subdirectory of its own) falls through to this arm and is
        // walked directly below instead.
        return walk_agent_dir_checked(dir, AgentSource::Builtin);
    };
    if manifest.agents.is_empty() {
        // No manifest-declared `agents` entries resolved (including the "this directory has no
        // conventional agents/ subdirectory" auto-discovery case) — fall back to treating `dir`
        // itself as the agents root directly, so a builtin_agents_dir pointing straight at a flat
        // directory of `.md` personas (the common case for this extension's own bundled
        // scout.md/worker.md/delegate.md) still discovers them without requiring a manifest.
        return walk_agent_dir_checked(dir, AgentSource::Builtin);
    }
    let mut out = AgentFileScan::default();
    for agent_entry in &manifest.agents {
        expand_manifest_agent_entry(agent_entry, AgentSource::Builtin, &[], &mut out);
    }
    out
}

// -------------------------------------------------------------------------------------------
// Top-level entry points (arch-SA §6.2's discover_agents shape)
// -------------------------------------------------------------------------------------------

/// The full discovery result: every merged agent (management view, R-SA-013), every discovered
/// chain across scopes (never merged, R-SA-015), and any non-fatal chain-file diagnostics
/// (R-SA-009's diagnostic case).
#[derive(Debug, Default)]
pub struct AgentDiscoveryResult {
    /// Every discovered, merged, override-applied agent — **includes disabled agents**
    /// (R-SA-013's management/introspection view). Callers needing the delegation/execution-time
    /// view should call [`discover_agents`] instead of filtering this list themselves, so the
    /// filter logic stays centralized in [`management::AgentVisibility`].
    pub agents: Vec<AgentDefinition>,
    /// Every discovered chain across every scope, never merged across scopes (R-SA-015):
    /// same-named chains from different scopes both survive, tagged with their own
    /// [`AgentSource`].
    pub chains: Vec<ChainDefinition>,
    /// Non-fatal per-chain-file parse diagnostics (R-SA-009's diagnostic case) — never aborts
    /// discovery of sibling files.
    pub diagnostics: Vec<ChainDiscoveryDiagnostic>,
    /// SUBA-086 — per-AGENT-file parse diagnostics (pi `agentDiagnostics`, `agents.ts:2670`
    /// on the effective result and `:2705-2710` on `discoverAgentsAll` @v0.64.0), in tier scan
    /// order builtin → package → user → project. Already narrowed by the requested
    /// [`AgentReadScope`] the same way pi `discoveryDiagnostics(sources, scope)` (`:2651-2662`)
    /// is: the tier a scope excludes is never walked here, so it contributes no diagnostic.
    pub agent_diagnostics: Vec<AgentDiscoveryDiagnostic>,
    /// The effective `subagents.modelScope` policy for this discovery's cwd (pi `discoverAgents`'s
    /// own returned `modelScope`, `agents.ts:1738/1446`): project scope wins over user, `None` =
    /// no policy configured, so model-scope enforcement is off.
    pub model_scope: Option<crate::exec::model_scope::ModelScopeConfig>,
    /// SUBA-078 — the effective `subagents.maxThinking` ceiling for this discovery's cwd (pi
    /// stamps the same value onto every agent via `applySubagentMaxThinking`, `agents.ts:1199`).
    /// `None` = no ceiling configured, so the bound is off.
    pub max_thinking: Option<String>,
}

/// The **raw, unmerged** four-tier agent scan — the shape pi's `discoverAgentsAll` hands back as
/// its separate `d.builtin` / `d.package` / `d.user` / `d.project` arrays (`agents.ts:1783-1888`),
/// BEFORE any cross-tier precedence merge or settings-override application.
///
/// [`discover_agents_all`] deliberately returns the *merged* view (one precedence-winner per name,
/// R-SA-001), which is the right shape for `list`/`get`/`update`/`delete`. But four management
/// actions are inherently **tier-aware** and cannot be expressed over the merged view at all:
/// `eject` must find the *bundled* (builtin/package) source file even when a same-named user file
/// shadows it out of the merged map, and must separately detect that shadowing user file to emit
/// pi's distinct "already a custom &lt;scope&gt; agent" refusal instead of collapsing it into
/// "not found or is not a bundled/package agent"; `reset` likewise needs the bundled default AND
/// the custom file in the target scope at the same time. This entry point exists for exactly those
/// callers — it is not a second discovery pipeline, it is [`run_discovery`]'s own tier-scan step
/// exposed, so the two can never disagree about what is on disk.
#[must_use]
pub fn scan_agent_tiers(cfg: &AgentDiscoveryConfig) -> merge::TieredAgents {
    scan_agent_tiers_scoped(cfg, AgentReadScope::Both).0
}

/// The tier-scan step shared by [`run_discovery`] and [`scan_agent_tiers`] — see
/// [`run_discovery`]'s doc for why `scope` narrows the User-vs-Project axis *inside* the scan.
/// The second element is SUBA-086's agent diagnostics across the scanned tiers, in tier order.
fn scan_agent_tiers_scoped(
    cfg: &AgentDiscoveryConfig,
    scope: AgentReadScope,
) -> (merge::TieredAgents, Vec<AgentDiscoveryDiagnostic>) {
    let AgentFileScan {
        agents: builtin,
        diagnostics: builtin_diagnostics,
    } = scan_builtin_agents_checked(cfg);
    let AgentFileScan {
        agents: package,
        diagnostics: package_diagnostics,
    } = scan_package_agents_checked(cfg);
    // Scope-filtered discovery (R-SA-013; pi `discoverAgents` + `mergeAgentsForScope`,
    // agents.ts:1752-1778, agent-selection.ts): narrow the User-vs-Project axis **within each
    // tier, BEFORE the merge** — never merge-all-then-filter. Zeroing the excluded tier's
    // candidates up front means a Project agent can never dedup-shadow a same-named User agent out
    // of the User-scope view (the bug a post-merge scope filter has: the merge would keep only the
    // Project agent, then the filter would drop it for being Project-sourced, erasing the User
    // agent that still exists on disk). Builtin/Package tiers are orthogonal to this axis and are
    // always scanned (an `AgentReadScope` narrows only User-vs-Project, mirroring
    // `mergeAgentsForScope`, which always seeds the map with builtin+package then adds only the
    // in-scope User/Project agents).
    let AgentFileScan {
        agents: user,
        diagnostics: user_diagnostics,
    } = if scope == AgentReadScope::Project {
        AgentFileScan::default()
    } else {
        walk_agent_dirs(
            &cfg.user_agent_dirs,
            AgentSource::User,
            &cfg.agent_exclusion_roots,
        )
    };
    let AgentFileScan {
        agents: project,
        diagnostics: project_diagnostics,
    } = if scope == AgentReadScope::User {
        AgentFileScan::default()
    } else {
        walk_agent_dirs(
            &cfg.project_agent_dirs,
            AgentSource::Project,
            &cfg.agent_exclusion_roots,
        )
    };
    // pi `discoveryDiagnostics` (`agents.ts:2651-2662` @v0.64.0) concatenates builtin, then the
    // in-scope user/project tiers, then package; `buildAllDiscovery` (`:2705-2710`) goes
    // builtin, user, package, project. Tier scan order is used here — the ORDER is only what
    // `list`/doctor print, never what blocks (that is priority-ranked).
    let mut diagnostics = builtin_diagnostics;
    diagnostics.extend(package_diagnostics);
    diagnostics.extend(user_diagnostics);
    diagnostics.extend(project_diagnostics);
    (
        merge::TieredAgents {
            builtin,
            package,
            user,
            project,
        },
        diagnostics,
    )
}

/// Run the shared walk-and-merge pipeline once: four-tier agent scan + merge + overrides
/// (R-SA-001/002/004/009/010/011/012/020/021), plus cross-scope chain discovery (R-SA-015). The
/// `scope` parameter narrows the User-vs-Project axis **within the scan, before the merge** (see
/// the tier-zeroing comment in the body): [`discover_agents_all`] always passes
/// [`AgentReadScope::Both`] (the full management/introspection view), while [`discover_agents`]
/// forwards its caller's `scope_override`. Both entry points share this one pipeline and otherwise
/// differ only in which [`management::AgentVisibility`] filter they apply to the result afterward —
/// so they can never diverge on anything except R-SA-013's disabled-visibility policy and the
/// scope narrowing itself.
fn run_discovery(
    cfg: &AgentDiscoveryConfig,
    scope: AgentReadScope,
) -> Result<AgentDiscoveryResult, SubagentError> {
    let (tiers, agent_diagnostics) = scan_agent_tiers_scoped(cfg, scope);
    let merged = merge::discover_and_merge(tiers, &cfg.override_settings)?;

    let mut agents: Vec<AgentDefinition> = merged.into_values().collect();
    // Deterministic output order (by runtime name) independent of the underlying `HashMap`'s
    // iteration order, so repeated calls over the same on-disk state are stable for callers/tests
    // — mirrors `discovery::chains::scan_chain_dir`'s identical "sort by name before returning"
    // convention.
    agents.sort_by(|a, b| a.name.cmp(&b.name));

    // SUBA-084 — pi `discoverAgentsForRuntime` (`extension/index.ts:528-546` @v0.64.0): only
    // when runtime agents exist (`listRuntimeAgentConfigs(pi).length === 0` short-circuits to
    // plain discovery), re-snapshot EVERY on-disk tier at `Both` scope — `configuredAgents =
    // [...all.builtin, ...all.package, ...all.user, ...all.project]` regardless of the requested
    // `scope` — and merge the runtime agents against that full set, so a configured agent hidden
    // by scope narrowing (or shadowed by a higher tier) still blocks a colliding runtime agent
    // (`runtime-agent-registration.test.ts:331-366`). Runtime agents are APPENDED after the
    // merged, sorted result (`runtime-agent-registry.ts:428`), never ranked into it. Upstream's
    // `maxThinking` re-stamp (`:540-545`) has no counterpart here: cyrup carries the ceiling on
    // the RESULT (`max_thinking` below, SUBA-078), not on each agent.
    if !cfg.client_agents.is_empty() {
        agents.clone_from(&cfg.client_agents);
        merge::apply_runtime_agent_settings(&mut agents, &cfg.override_settings);
    } else if !cfg.runtime_agents.is_empty() {
        // The collision snapshot's own diagnostics are NOT surfaced: they duplicate the scoped
        // scan's (or belong to a tier the requested scope excludes), exactly as upstream's
        // `discoverAgentsForRuntime` re-snapshot feeds only `configuredAgents`.
        let (all, _) = scan_agent_tiers_scoped(cfg, AgentReadScope::Both);
        let mut configured: Vec<AgentDefinition> = Vec::with_capacity(
            all.builtin.len() + all.package.len() + all.user.len() + all.project.len(),
        );
        configured.extend(all.builtin);
        configured.extend(all.package);
        configured.extend(all.user);
        configured.extend(all.project);
        let before_runtime = agents.len();
        runtime_registry::merge_runtime_agents(&cfg.runtime_agents, &mut agents, &configured)?;
        // SUBA-121 — pi `applyRuntimeAgentSettings` (`agents.ts:1619-1627` @v0.71.0, entered in
        // `bbb30096` #2369 @v0.70.1). `merge_runtime_agents` APPENDS, so everything from
        // `before_runtime` on is exactly the runtime slice, and it has never been through
        // `apply_overrides` (which ran inside `discover_and_merge` above, before these agents
        // existed). Upstream runs the model-tier subset of settings over them right here:
        // `subagents.defaultModel`/`defaultProvider`/`defaultThinking`, then the `model`,
        // `defaultProvider`, `fast` and `thinking` fields of `agentOverrides.<name>`, user then
        // project. Nothing else reaches a runtime agent — its prompt, tools, context and budgets stay
        // extension-owned, and `defaultExtensions` is excluded (see `apply_runtime_agent_settings`).
        if let Some(runtime_slice) = agents.get_mut(before_runtime..) {
            merge::apply_runtime_agent_settings(runtime_slice, &cfg.override_settings);
        }
    }

    let mut chain_scopes: Vec<(PathBuf, AgentSource)> = Vec::new();
    // Package-scope chain scopes first (R-SA-020, chains-share-agents-dir), so a package-provided
    // chain is discovered at `AgentSource::Package` scope; per R-SA-015 chains are never merged
    // across scopes, so this ordering only fixes the deterministic scan order, never which chain
    // "wins" a same-name collision (all survive, tagged with their own source).
    chain_scopes.extend(scan_package_chain_scopes(cfg));
    for dir in &cfg.user_chain_dirs {
        chain_scopes.push((dir.clone(), AgentSource::User));
    }
    for dir in &cfg.project_chain_dirs {
        chain_scopes.push((dir.clone(), AgentSource::Project));
    }
    let ChainScanResult {
        chains,
        diagnostics,
    } = scan_chain_scopes(&chain_scopes);

    // SUBA-096 — every settings key no reader consumes, reported against the settings file it
    // came from. `name: None` keeps these listing-only: `find_blocking_agent_diagnostic` matches by
    // name, so a settings warning can never block an agent from resolving.
    let mut agent_diagnostics = agent_diagnostics;
    let override_settings = &cfg.override_settings;
    let settings_scopes = [
        (
            AgentSource::User,
            Some(&override_settings.user_settings_path),
            &override_settings.user.warnings,
        ),
        (
            AgentSource::Project,
            override_settings.project_settings_path.as_ref(),
            &override_settings.project.warnings,
        ),
    ];
    for (source, path, warnings) in settings_scopes {
        let Some(path) = path else { continue };
        agent_diagnostics.extend(warnings.iter().map(|warning| AgentDiscoveryDiagnostic {
            source,
            file_path: path.clone(),
            error: warning.clone(),
            name: None,
            runtime_name: None,
            package_specified: false,
            discovery_priority: None,
        }));
    }

    Ok(AgentDiscoveryResult {
        agents,
        chains,
        diagnostics,
        agent_diagnostics,
        // pi `discoverAgents` returns `{ agents, projectAgentsDir, modelScope }` (`agents.ts:1727-1781`)
        // — the effective policy travels WITH the discovery result so an execution path that
        // already discovered the agent does not have to re-read settings to learn the scope.
        model_scope: cfg.override_settings.model_scope(),
        // SUBA-078: the ceiling travels WITH the discovery result for the same reason `model_scope`
        // does — an execution path that already discovered the agent must not have to re-read
        // settings to learn its bound.
        max_thinking: cfg.override_settings.max_thinking(),
    })
}

/// **Management/introspection** discovery entry point (R-SA-013, R-SA-019): re-walks every
/// configured directory from scratch on every call, returns every merged agent **including
/// disabled ones** (via [`management::AgentVisibility::management`]) plus every discovered chain
/// and any chain-file diagnostics. Used for CRUD operations (a caller must be able to *see* a
/// disabled agent in order to re-enable it) and other full-introspection surfaces (e.g.
/// `/subagents-doctor`).
///
/// Per R-SA-019, a caller performing a create → get → update → delete management sequence MUST
/// re-invoke this function before each mutating action rather than reusing a prior result — this
/// function does not (and, holding no cache, cannot) enforce that on its own; it simply never
/// violates it by never caching anything itself.
pub fn discover_agents_all(
    cfg: &AgentDiscoveryConfig,
) -> Result<AgentDiscoveryResult, SubagentError> {
    // Management/introspection is always the full Both-scope view (pi `discoverAgentsAll` loads
    // every tier unconditionally, agents.ts:1783-1888); scope narrowing is a delegation-only
    // concern applied by `discover_agents`.
    let mut result = run_discovery(cfg, AgentReadScope::Both)?;
    result.agents = AgentVisibility::management(&result.agents)
        .into_iter()
        .cloned()
        .collect();
    result.chains = ChainVisibility::management(&result.chains)
        .into_iter()
        .cloned()
        .collect();
    Ok(result)
}

/// **Delegation/execution-time** discovery entry point (R-SA-013, R-SA-019): re-walks every
/// configured directory from scratch on every call, returns every merged agent **excluding
/// disabled ones** (via [`management::AgentVisibility::delegation`]), optionally narrowed by
/// `scope_override` (func-SA §4.3 `RunOptions::agent_scope`; `None` uses the default `Both`
/// scope, i.e. no additional narrowing beyond what `cfg`'s own `user_agent_dirs`/
/// `project_agent_dirs` already scan). This is the view actual runtime dispatch (`exec/`) uses to
/// resolve a requested agent name against R-SA-008's exact-string-equality match.
///
/// `scope_override` narrows the **User-vs-Project axis at scan time, within each tier, before the
/// merge** (forwarded to [`run_discovery`]'s `scope` parameter; `None` uses the default
/// [`AgentReadScope::Both`], i.e. no narrowing): [`AgentReadScope::User`] scans no Project agent
/// dirs (so a Project agent can never dedup-shadow a same-named User agent out of the result — the
/// bug a post-merge filter would have), [`AgentReadScope::Project`] scans no User agent dirs, and
/// Builtin/Package tiers are scanned under either named scope (they are orthogonal to the
/// User-vs-Project axis — R-SA data model's own `AgentReadScope` doc: "a read filter... distinct
/// from `AgentSource`", mirroring pi `mergeAgentsForScope` seeding builtin+package unconditionally).
/// This is the correction of the earlier merge-all-then-filter approach; the narrowing is now a
/// per-tier scan decision, not a filter over an already-merged result.
pub fn discover_agents(
    cfg: &AgentDiscoveryConfig,
    scope_override: Option<AgentReadScope>,
) -> Result<AgentDiscoveryResult, SubagentError> {
    let mut result = run_discovery(cfg, scope_override.unwrap_or_default())?;
    result.agents = AgentVisibility::delegation(&result.agents)
        .into_iter()
        .cloned()
        .collect();
    result.chains = ChainVisibility::delegation(&result.chains)
        .into_iter()
        .cloned()
        .collect();
    Ok(result)
}

/// Resolve one saved chain by exact name (R-SA-008-style equality) across every discovered scope,
/// applying pi's run-time cross-scope precedence: on a same-name collision the highest-precedence
/// scope wins, in the order Project > User > Package > Builtin. This mirrors pi's
/// `discoverSavedChains` (slash-commands.ts:172-177 @v0.34.0), which feeds `discoverAgentsAll`'s
/// `[...package, ...user, ...project]` chain array (agents.ts:1875-1879) into a name-keyed `Map`
/// whose last write wins — so the project-scope chain (emitted last) is the one actually run.
/// cyrup deliberately RETAINS every scope's same-named chain in [`AgentDiscoveryResult::chains`]
/// (R-SA-015, never merged across scopes) for management/doctor visibility, so this run-time
/// precedence MUST be applied here at resolution time rather than by the discovery walk. Fixes the
/// prior first-match bug, which returned the User chain (emitted before the Project one in scan
/// order) and so let a User chain shadow a same-named Project chain.
#[must_use]
pub fn resolve_chain_by_name<'a>(
    chains: &'a [ChainDefinition],
    name: &str,
) -> Option<&'a ChainDefinition> {
    chains
        .iter()
        .filter(|c| c.name == name)
        .max_by_key(|c| chain_run_precedence(c.source))
}

/// Run-time precedence rank for a chain's source scope (**higher wins**), consulted only by
/// [`resolve_chain_by_name`]. `Project` outranks `User` outranks `Package` outranks `Builtin` —
/// the last-write-wins ordering pi's `discoverSavedChains` map encodes via its
/// package→user→project append order. `max_by_key` returns the LAST element among equal ranks, so
/// two same-source same-name chains resolve to the one emitted later in scan order, matching pi's
/// within-scope last-write-wins `Map.set`.
fn chain_run_precedence(source: AgentSource) -> u8 {
    match source {
        AgentSource::Builtin => 0,
        AgentSource::Package => 1,
        AgentSource::User => 2,
        AgentSource::Project => 3,
        // SUBA-084: no chain is ever runtime-sourced (the registry defines agents only), so
        // this arm is unreachable in practice; it follows `agents.ts:687`'s ordering for
        // totality.
        AgentSource::Runtime => 4,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    fn write_agent(dir: &Path, file_name: &str, name: &str, description: &str) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(
            dir.join(file_name),
            format!("---\nname: {name}\ndescription: {description}\n---\n\nBody for {name}.\n"),
        )
        .expect("write agent file");
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-003: extra agent directories via environment
    // -----------------------------------------------------------------------------------------

    #[test]
    fn with_prepended_user_extras_puts_extras_first_so_primary_user_dirs_win_last() {
        // pi loads PI_SUBAGENT_EXTRA_AGENT_DIRS agents FIRST (lowest precedence), then the user's
        // own agent dirs (agents.ts:1752-1756), so under the User tier's last-directory-scanned-
        // wins reduce (R-SA-002) the user's own agent wins over a bundled extra-dir agent of the
        // same name. A prior bug appended extras AFTER the user dirs, inverting this.
        let primary = PathBuf::from("/home/user/.cyrup/agents");
        let extra_a = PathBuf::from("/nix/store/pkg-a/agents");
        let extra_b = PathBuf::from("/nix/store/pkg-b/agents");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![primary.clone()],
            ..AgentDiscoveryConfig::default()
        }
        .with_prepended_user_extras(vec![extra_a.clone(), extra_b.clone()]);

        // Extras precede the primary user dir, so the primary is scanned LAST and wins collisions.
        assert_eq!(cfg.user_agent_dirs, vec![extra_a, extra_b, primary]);
    }

    #[test]
    fn with_prepended_user_extras_is_a_no_op_when_no_extras() {
        let primary = PathBuf::from("/home/user/.cyrup/agents");
        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![primary.clone()],
            ..AgentDiscoveryConfig::default()
        }
        .with_prepended_user_extras(Vec::new());
        assert_eq!(cfg.user_agent_dirs, vec![primary]);
    }

    #[test]
    fn extra_dir_agent_does_not_override_a_same_named_user_agent() {
        // The required end-to-end behavior: a bundled extra-dir agent must NOT shadow the user's
        // own same-named agent. `with_prepended_user_extras` orders [extra, primary]; the User
        // tier's last-seen-wins reduce then lets `primary/scout` win over `extra/scout`.
        let tmp = tempfile::tempdir().expect("tempdir");
        let extra = tmp.path().join("extra");
        let primary = tmp.path().join("primary");
        write_agent(&extra, "scout.md", "scout", "extra scout");
        write_agent(&primary, "scout.md", "scout", "primary scout");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![primary.clone()],
            ..AgentDiscoveryConfig::default()
        }
        .with_prepended_user_extras(vec![extra]);

        let result = discover_agents(&cfg, None).expect("discovery succeeds");
        let scouts: Vec<&AgentDefinition> =
            result.agents.iter().filter(|a| a.name == "scout").collect();
        assert_eq!(
            scouts.len(),
            1,
            "the same-named agent must be deduped, not duplicated"
        );
        assert_eq!(
            scouts[0].description, "primary scout",
            "the user's own dir must win over an extra dir"
        );
    }

    // -----------------------------------------------------------------------------------------
    // Directory topology: upward project-root search, legacy `.agents`, second user dir,
    // separate chain dirs (pi findNearestProjectRoot / resolveNearestProject*Dirs).
    // -----------------------------------------------------------------------------------------

    #[test]
    fn find_nearest_project_root_walks_up_to_the_dir_holding_the_config_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".cyrup").join("agents")).expect("mkdir .cyrup/agents");
        let nested = root.join("crates").join("thing").join("src");
        std::fs::create_dir_all(&nested).expect("mkdir nested");
        assert_eq!(find_nearest_project_root(&nested).as_deref(), Some(root));
    }

    #[test]
    fn find_nearest_project_root_honors_legacy_dot_agents_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".agents")).expect("mkdir legacy .agents");
        let nested = root.join("sub");
        std::fs::create_dir_all(&nested).expect("mkdir sub");
        assert_eq!(find_nearest_project_root(&nested).as_deref(), Some(root));
    }

    #[test]
    fn find_nearest_project_root_ignores_dirs_without_project_markers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let nested = tmp.path().join("x").join("y");
        std::fs::create_dir_all(&nested).expect("mkdir");
        // With no `.cyrup`/`.agents` marker anywhere inside the temp tree, the search must not
        // resolve to any directory within it (it either finds nothing, or a marker far outside
        // tmp — never a false-positive on an unmarked temp dir).
        match find_nearest_project_root(&nested) {
            None => {}
            Some(found) => assert!(
                !found.starts_with(tmp.path()),
                "must not treat an unmarked temp dir as a project root, got {found:?}"
            ),
        }
    }

    #[test]
    fn project_agent_read_dirs_put_preferred_last_and_include_existing_legacy() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        std::fs::create_dir_all(root.join(".agents")).expect("mkdir legacy");
        // Preferred `.cyrup/agents` need not exist yet — it is still included (write target), last.
        let dirs = resolve_project_agent_read_dirs(root);
        assert_eq!(
            dirs,
            vec![root.join(".agents"), root.join(".cyrup").join("agents")],
            "legacy first (lower precedence), preferred last (wins last-seen + is the write target)"
        );
    }

    #[test]
    fn project_agent_read_dirs_omit_absent_legacy_but_always_keep_preferred() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        let dirs = resolve_project_agent_read_dirs(root);
        assert_eq!(dirs, vec![root.join(".cyrup").join("agents")]);
    }

    #[test]
    fn user_agent_read_dirs_put_second_dot_agents_dir_last_when_present() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        std::fs::create_dir_all(home.join(".agents")).expect("mkdir second user dir");
        let dirs = resolve_user_agent_read_dirs(home);
        assert_eq!(
            dirs,
            vec![home.join(".cyrup").join("agents"), home.join(".agents")],
            "primary first (write fallback), second `.agents` last (wins once it exists)"
        );
    }

    #[test]
    fn user_agent_read_dirs_omit_absent_second_dir_but_always_keep_primary() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path();
        let dirs = resolve_user_agent_read_dirs(home);
        assert_eq!(dirs, vec![home.join(".cyrup").join("agents")]);
    }

    #[test]
    fn chain_read_dirs_are_separate_from_agent_dirs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            resolve_project_chain_read_dirs(tmp.path()),
            vec![tmp.path().join(".cyrup").join("chains")]
        );
        assert_eq!(
            resolve_user_chain_read_dirs(tmp.path()),
            vec![tmp.path().join(".cyrup").join("chains")]
        );
    }

    #[test]
    fn a_cwd_nested_below_the_project_root_finds_project_agents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path();
        write_agent(
            &root.join(".cyrup").join("agents"),
            "builder.md",
            "builder",
            "the project builder",
        );
        let nested = root.join("crates").join("thing").join("src");
        std::fs::create_dir_all(&nested).expect("mkdir nested cwd");

        // Replicate `discovery_config`'s topology resolution for a cwd deep inside the project.
        let project_root =
            find_nearest_project_root(&nested).expect("nested cwd resolves to the project root");
        assert_eq!(project_root.as_path(), root);
        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: resolve_project_agent_read_dirs(&project_root),
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents(&cfg, None).expect("discovery succeeds");
        assert!(
            result.agents.iter().any(|a| a.name == "builder"),
            "a cwd nested below the project root must still discover project agents"
        );
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-015 chain run-resolution: a project chain wins a same-name collision (bug fix — was
    // resolving to the User chain).
    // -----------------------------------------------------------------------------------------

    fn write_json_chain(dir: &Path, file_name: &str, name: &str, description: &str) {
        std::fs::create_dir_all(dir).expect("mkdir chain dir");
        std::fs::write(
            dir.join(file_name),
            format!("{{\"name\":\"{name}\",\"description\":\"{description}\",\"chain\":[]}}"),
        )
        .expect("write chain");
    }

    #[test]
    fn a_project_chain_wins_a_name_collision_with_a_user_chain() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_chains = tmp.path().join("user-chains");
        let project_chains = tmp.path().join("project-chains");
        write_json_chain(
            &user_chains,
            "release.chain.json",
            "release",
            "user release",
        );
        write_json_chain(
            &project_chains,
            "release.chain.json",
            "release",
            "project release",
        );

        let cfg = AgentDiscoveryConfig {
            user_chain_dirs: vec![user_chains],
            project_chain_dirs: vec![project_chains],
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents(&cfg, None).expect("discovery succeeds");

        // R-SA-015: both scopes' same-named chains are RETAINED in the result...
        assert_eq!(
            result.chains.iter().filter(|c| c.name == "release").count(),
            2,
            "both the user and project chains must be retained (never merged across scopes)"
        );
        // ...but run-resolution picks the PROJECT chain (pi discoverSavedChains last-wins map).
        let picked = resolve_chain_by_name(&result.chains, "release").expect("release resolves");
        assert_eq!(
            picked.source,
            AgentSource::Project,
            "the project chain must win the name collision, not the user chain"
        );
        assert_eq!(picked.description, "project release");
    }

    #[test]
    fn resolve_chain_by_name_returns_none_for_an_unknown_name() {
        assert!(resolve_chain_by_name(&[], "nope").is_none());
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-007: legacy skill-path exclusion at the agent-file walk level
    // -----------------------------------------------------------------------------------------

    #[test]
    fn skill_bundle_subdirectory_is_excluded_from_agent_discovery() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills_dir = tmp.path().join("skills").join("some-skill");
        std::fs::create_dir_all(&skills_dir).expect("mkdir");
        std::fs::write(
            skills_dir.join("SKILL.md"),
            "---\nname: not-an-agent\ndescription: this is a skill, not an agent\n---\n\nBody\n",
        )
        .expect("write SKILL.md");
        write_agent(tmp.path(), "real-agent.md", "real-agent", "a real agent");

        let discovered = walk_agent_dir(tmp.path(), AgentSource::Project);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "real-agent");
        assert!(!discovered.iter().any(|a| a.name == "not-an-agent"));
    }

    #[test]
    fn chain_md_files_are_never_parsed_as_agent_files_during_agent_walk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(
            tmp.path().join("release.chain.md"),
            "---\nname: release\ndescription: a chain, not an agent\n---\n\nBody\n",
        )
        .expect("write chain.md");
        write_agent(tmp.path(), "real-agent.md", "real-agent", "a real agent");

        let discovered = walk_agent_dir(tmp.path(), AgentSource::Project);
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].name, "real-agent");
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-004: alphabetical-by-filename, depth-first walk order
    // -----------------------------------------------------------------------------------------

    #[test]
    fn walk_agent_dir_visits_nested_subdirectories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_agent(
            &tmp.path().join("nested"),
            "deep.md",
            "deep",
            "nested agent",
        );
        write_agent(tmp.path(), "shallow.md", "shallow", "top-level agent");

        let discovered = walk_agent_dir(tmp.path(), AgentSource::User);
        let names: Vec<&str> = discovered.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"deep"));
        assert!(names.contains(&"shallow"));
    }

    #[test]
    fn missing_scan_root_yields_empty_result_not_error() {
        let discovered = walk_agent_dir(Path::new("/does/not/exist/at/all"), AgentSource::User);
        assert!(discovered.is_empty());
    }

    // -----------------------------------------------------------------------------------------
    // G102: discovery pruning (pi `shouldPruneDiscoveryDir`, agents.ts:1373-1409)
    // -----------------------------------------------------------------------------------------

    /// Build the tree every real repository actually has: a `.git` object store, a
    /// `node_modules/` with a vendored package that ships `.md` files, a git SUBMODULE (a plain
    /// directory containing a `.git` entry), and a checked-out sibling project with its own
    /// `.cyrup/` and `.agents/` roots. Only `wanted.md` at the top belongs to THIS walk.
    fn seed_prunable_tree(root: &Path) {
        write_agent(root, "wanted.md", "wanted", "the only agent this walk owns");
        write_agent(&root.join(".git"), "gitobj.md", "gitobj", "git internals");
        write_agent(
            &root.join("node_modules").join("some-pkg"),
            "vendored.md",
            "vendored",
            "a dependency's own markdown",
        );

        let submodule = root.join("vendor").join("submodule");
        write_agent(&submodule, "submodule.md", "submodule", "another repo");
        std::fs::write(submodule.join(".git"), "gitdir: ../../.git/modules/x\n")
            .expect("write submodule .git file");

        let sibling = root.join("sibling-project");
        write_agent(&sibling, "sibling.md", "sibling", "another project's agent");
        std::fs::create_dir_all(sibling.join(PROJECT_CONFIG_DIR_SEGMENT)).expect("mkdir .cyrup");

        let legacy = root.join("legacy-project");
        write_agent(&legacy, "legacy.md", "legacy", "a legacy-layout project");
        std::fs::create_dir_all(legacy.join(LEGACY_AGENTS_DIR_SEGMENT)).expect("mkdir .agents");
    }

    #[test]
    fn the_agent_walk_prunes_git_node_modules_submodules_and_nested_project_roots() {
        let tmp = tempfile::tempdir().expect("tempdir");
        seed_prunable_tree(tmp.path());

        let names: Vec<String> = walk_agent_dir(tmp.path(), AgentSource::Project)
            .into_iter()
            .map(|a| a.name.to_string())
            .collect();
        assert_eq!(
            names,
            vec!["wanted".to_string()],
            "a discovery walk must not adopt another project's (or a dependency's) agents"
        );
    }

    /// The walk root itself is exempt (pi's `path.resolve(dir) !== path.resolve(rootDir)` gate):
    /// scanning a directory that IS a project root must still find its agents.
    #[test]
    fn the_walk_root_is_never_pruned_by_its_own_project_markers() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join(PROJECT_CONFIG_DIR_SEGMENT)).expect("mkdir");
        std::fs::create_dir_all(tmp.path().join(LEGACY_AGENTS_DIR_SEGMENT)).expect("mkdir");
        write_agent(tmp.path(), "own.md", "own", "this project's own agent");

        let names: Vec<String> = walk_agent_dir(tmp.path(), AgentSource::Project)
            .into_iter()
            .map(|a| a.name.to_string())
            .collect();
        assert_eq!(names, vec!["own".to_string()]);

        // And directly at the predicate, since the walk only ever applies it to CHILD directories:
        // the `dir != root` clause is what keeps the self-rooted case answering "do not prune".
        assert!(
            !should_prune_discovery_dir(tmp.path(), tmp.path(), "whatever-its-basename-is"),
            "a walk root is exempt from the nested-project-root rule (pi's \
             `path.resolve(dir) !== path.resolve(rootDir)`)"
        );
        let child = tmp.path().join("sibling");
        std::fs::create_dir_all(child.join(PROJECT_CONFIG_DIR_SEGMENT)).expect("mkdir");
        assert!(
            should_prune_discovery_dir(tmp.path(), &child, "sibling"),
            "the identical markers on a CHILD directory do prune it"
        );
    }

    /// The user action end to end: a `/subagents` listing (or any agent lookup) runs
    /// [`discover_agents`] over the project's agent dirs. Point one at a real repo-shaped tree and
    /// the vendored/sibling-project agents must not appear in the delegatable set.
    #[test]
    fn discover_agents_does_not_list_vendored_or_sibling_project_agents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        seed_prunable_tree(tmp.path());

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![tmp.path().to_path_buf()],
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents(&cfg, None).expect("discovery succeeds");
        let discovered: Vec<&str> = result.agents.iter().map(|a| a.name.as_str()).collect();

        assert!(discovered.contains(&"wanted"), "{discovered:?}");
        for stranger in ["vendored", "submodule", "sibling", "legacy", "gitobj"] {
            assert!(
                !discovered.contains(&stranger),
                "`{stranger}` belongs to another tree and must not be delegatable here: \
                 {discovered:?}"
            );
        }
    }

    /// pi shares ONE `listFilesRecursive` between the agent walk and the chain walk, so the prune
    /// set must apply identically to chains — an unpruned chain walk would still descend
    /// `node_modules`.
    #[test]
    fn the_chain_walk_prunes_the_same_directories() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let chain = |name: &str| {
            format!("---\nname: {name}\ndescription: d\n---\n\n## scout\n\nlook around.\n")
        };
        std::fs::write(tmp.path().join("wanted.chain.md"), chain("wanted")).expect("write");
        let vendored = tmp.path().join("node_modules").join("some-pkg");
        std::fs::create_dir_all(&vendored).expect("mkdir");
        std::fs::write(vendored.join("vendored.chain.md"), chain("vendored")).expect("write");
        let sibling = tmp.path().join("sibling-project");
        std::fs::create_dir_all(sibling.join(PROJECT_CONFIG_DIR_SEGMENT)).expect("mkdir");
        std::fs::write(sibling.join("sibling.chain.md"), chain("sibling")).expect("write");

        let scanned = chains::scan_chain_dir(tmp.path(), AgentSource::Project);
        let names: Vec<String> = scanned.chains.iter().map(|c| c.name.clone()).collect();
        assert_eq!(names, vec!["wanted".to_string()]);
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-009: malformed subagents settings aborts discovery with a surfaced error
    // -----------------------------------------------------------------------------------------

    #[test]
    fn parse_subagent_settings_absent_yields_default() {
        let settings = parse_subagent_settings(None).expect("absent settings is not an error");
        assert!(settings.overrides.is_empty());
        assert_eq!(settings.default_model, None);
    }

    #[test]
    fn parse_subagent_settings_malformed_shape_is_an_error() {
        // `agentOverrides` must be an object keyed by agent name; a plain string is malformed.
        let raw = serde_json::json!({ "agentOverrides": "not-an-object" });
        let result = parse_subagent_settings(Some(&raw));
        assert!(matches!(result, Err(SubagentError::MalformedSettings(_))));
    }

    /// SUBA-078 / pi `agents.ts:1090-1096`: `maxThinking` is presence-gated and a bad value ABORTS
    /// discovery (R-SA-009). Upstream's OUTER message is the observable one — note its Oxford
    /// `or max`, which differs from `parse_thinking_level`'s own `…, xhigh, max.`
    #[test]
    fn parse_subagent_settings_validates_max_thinking() {
        let settings = parse_subagent_settings(Some(&serde_json::json!({ "maxThinking": "low" })))
            .expect("a recognized level is valid");
        assert_eq!(settings.max_thinking.as_deref(), Some("low"));

        for bad in [
            serde_json::json!({ "maxThinking": "nope" }),
            serde_json::json!({ "maxThinking": 3 }),
            serde_json::json!({ "maxThinking": serde_json::Value::Null }),
        ] {
            let err = parse_subagent_settings(Some(&bad)).expect_err("must abort discovery");
            assert!(
                matches!(err, SubagentError::MalformedSettings(_)),
                "a bad maxThinking must abort discovery, got {err:?}"
            );
            let msg = err.to_string();
            assert!(
                msg.contains("invalid 'maxThinking'") && msg.contains("xhigh, or max"),
                "the Oxford `or max` is upstream's and distinguishes this message: {msg}"
            );
        }

        // An ABSENT key is simply no ceiling — not an error, and not the tightest bound.
        let settings = parse_subagent_settings(Some(&serde_json::json!({}))).expect("valid");
        assert_eq!(settings.max_thinking, None);
    }

    /// SUBA-078 / pi `resolveSubagentMaxThinking` (`agents.ts:1190-1197`): project wins OUTRIGHT.
    #[test]
    fn max_thinking_resolves_project_over_user() {
        let user = SubagentSettings {
            max_thinking: Some("high".to_string()),
            ..SubagentSettings::default()
        };
        let project = SubagentSettings {
            max_thinking: Some("low".to_string()),
            ..SubagentSettings::default()
        };
        let layered = crate::discovery::types::LayeredOverrideSettings {
            user: user.clone(),
            project,
            ..Default::default()
        };
        assert_eq!(layered.max_thinking().as_deref(), Some("low"));

        // ...and falls back to user when the project sets none. Note this is project-wins-outright,
        // NOT "the lower of the two": a project may deliberately RAISE the user's ceiling.
        let layered = crate::discovery::types::LayeredOverrideSettings {
            user,
            project: SubagentSettings::default(),
            ..Default::default()
        };
        assert_eq!(layered.max_thinking().as_deref(), Some("high"));
    }

    #[test]
    fn parse_subagent_settings_rejects_empty_default_model() {
        // pi `agent-overrides.test.ts:215-229`: an empty `defaultModel` is malformed.
        let raw = serde_json::json!({ "defaultModel": "  " });
        let result = parse_subagent_settings(Some(&raw));
        assert!(
            matches!(result, Err(SubagentError::MalformedSettings(msg)) if msg.contains("defaultModel"))
        );
    }

    /// SUBA-088 / pi `readSubagentSettings` (`agents.ts:1147-1153` @v0.64.0): `defaultProvider`
    /// is presence-gated and must be a NON-EMPTY string; the stored value is trimmed.
    #[test]
    fn parse_subagent_settings_reads_and_trims_default_provider() {
        let raw = serde_json::json!({ "defaultProvider": "  openai-codex " });
        let settings = parse_subagent_settings(Some(&raw)).expect("valid settings parse");
        assert_eq!(settings.default_provider.as_deref(), Some("openai-codex"));
    }

    /// SUBA-088 / pi `agents.ts:1152` @v0.64.0: a present-but-invalid `defaultProvider` (blank,
    /// `null`, a number) ABORTS the read with upstream's message rather than being dropped.
    #[test]
    fn parse_subagent_settings_rejects_invalid_default_provider_with_upstreams_message() {
        for raw in [
            serde_json::json!({ "defaultProvider": "   " }),
            serde_json::json!({ "defaultProvider": null }),
            serde_json::json!({ "defaultProvider": 7 }),
        ] {
            let result = parse_subagent_settings(Some(&raw));
            assert!(
                matches!(&result, Err(SubagentError::MalformedSettings(msg))
                    if msg == "invalid 'defaultProvider'; expected a non-empty string"),
                "expected upstream's defaultProvider diagnostic for {raw}, got {result:?}"
            );
        }
    }

    /// SUBA-088 / pi `parseBuiltinOverride` (`agents.ts:1086-1089` @v0.64.0): a per-agent
    /// `defaultProvider` override is a non-empty string (trimmed) or the literal `false`; anything
    /// else aborts the read with upstream's message, which names the offending agent.
    #[test]
    fn parse_subagent_settings_validates_override_default_provider() {
        let ok = serde_json::json!({
            "agentOverrides": {
                "worker": { "defaultProvider": " openai-codex " },
                "reviewer": { "defaultProvider": false }
            }
        });
        let settings = parse_subagent_settings(Some(&ok)).expect("valid override parse");
        assert_eq!(
            settings.overrides["worker"].default_provider,
            OverrideField::Value("openai-codex".to_string())
        );
        assert_eq!(
            settings.overrides["reviewer"].default_provider,
            OverrideField::ExplicitClear
        );
        for bad in [
            serde_json::json!({ "agentOverrides": { "worker": { "defaultProvider": "" } } }),
            serde_json::json!({ "agentOverrides": { "worker": { "defaultProvider": true } } }),
            serde_json::json!({ "agentOverrides": { "worker": { "defaultProvider": 3 } } }),
        ] {
            let result = parse_subagent_settings(Some(&bad));
            assert!(
                matches!(&result, Err(SubagentError::MalformedSettings(msg))
                    if msg == "Builtin override 'worker' has invalid 'defaultProvider'; expected a non-empty string or false."),
                "expected upstream's override diagnostic for {bad}, got {result:?}"
            );
        }
    }

    #[test]
    fn parse_subagent_settings_reads_pi_agent_overrides_key() {
        let raw = serde_json::json!({
            "agentOverrides": { "reviewer": { "model": "openai/gpt-5.4" } }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("valid");
        let reviewer = settings
            .overrides
            .get("reviewer")
            .expect("reviewer override present");
        assert_eq!(
            reviewer.model,
            crate::discovery::types::OverrideField::Value("openai/gpt-5.4".to_string())
        );
    }

    /// SUBA-081. Before the five added fields and [`types::ToolsOverrideField`], a settings file
    /// written against real pi silently lost six override keys and HARD-FAILED on a seventh
    /// (`tools: "inherit"`, which deserializes as neither a tool list nor the `false` clear
    /// sentinel, aborting the whole read with `MalformedSettings`). Every key pi declares in
    /// `BuiltinAgentOverrideConfig` (`agents.ts:80-103`) is present here.
    #[test]
    fn parse_subagent_settings_accepts_every_pi_override_key() {
        let raw = serde_json::json!({
            "agentOverrides": {
                "reviewer": {
                    "description": "reviews things",
                    "output": "./out/review.md",
                    "outputMode": "file-only",
                    "defaultReads": ["./AGENTS.md"],
                    "model": "openai/gpt-5",
                    "defaultProvider": "openai",
                    "fallbackModels": ["anthropic/claude-sonnet-4"],
                    "fast": true,
                    "thinking": "high",
                    "systemPromptMode": "append",
                    "inheritProjectContext": true,
                    "inheritSkills": false,
                    "defaultContext": "fork",
                    "acceptanceRole": "writer",
                    "disabled": false,
                    "systemPrompt": "be terse",
                    "skills": ["tdd"],
                    "tools": "inherit",
                    "excludeTools": ["bash"],
                    "allowNestedSubagents": true,
                    "extensions": ["./ext/a.ts"],
                    "subagentOnlyExtensions": ["./ext/child.ts"],
                    "toolBudget": { "hard": 20, "soft": 10, "block": "*" }
                }
            }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("all 22 pi override keys load");
        let reviewer = settings
            .overrides
            .get("reviewer")
            .expect("reviewer override");

        assert_eq!(
            reviewer.description,
            OverrideField::Value("reviews things".to_string())
        );
        assert_eq!(
            reviewer.output,
            OverrideField::Value("./out/review.md".to_string())
        );
        assert_eq!(
            reviewer.default_reads,
            OverrideField::Value(vec!["./AGENTS.md".to_string()])
        );
        assert_eq!(
            reviewer.extensions,
            OverrideField::Value(vec!["./ext/a.ts".to_string()])
        );
        assert_eq!(
            reviewer.tool_budget,
            OverrideField::Value(types::ResolvedToolBudget {
                hard: 20,
                soft: Some(10),
                block: types::ToolBudgetBlock::All(types::AllToolsMarker),
            }),
            "toolBudget is skip_deserializing and must be filled in by the real validator"
        );
        assert_eq!(
            reviewer.tools,
            types::ToolsOverrideField::Inherit,
            "`tools: \"inherit\"` must LOAD (it used to abort the whole read) and be its own state"
        );
        // SUBA-092 (`agents.ts:104-105` @v0.64.0): both keys used to be silently dropped — the
        // struct had no slot to deserialize them into.
        assert_eq!(
            reviewer.exclude_tools,
            OverrideField::Value(vec!["bash".to_string()])
        );
        assert_eq!(reviewer.allow_nested_subagents, OverrideField::Value(true));
        // SUBA-096: the three keys that used to be dropped. The fixture's `acceptanceRole` was
        // `"reviewer"` — a value upstream REFUSES (`agents.ts:1079-1084` @v0.68.0 admits only
        // `read-only`/`writer`/`false`) that passed only because the key was discarded. It is now
        // `"writer"`. Mutation killed: removing any one of the three fields from
        // `AgentOverrideConfig` (serde drops the key again and the assertion sees the default).
        assert_eq!(
            reviewer.acceptance_role,
            OverrideField::Value(crate::exec::acceptance::model::AcceptanceRole::Writer)
        );
        assert_eq!(
            reviewer.output_mode,
            Some(types::OverrideOutputMode::FileOnly)
        );
        assert_eq!(reviewer.fast, OverrideField::Value(true));
        assert!(
            settings.warnings.is_empty(),
            "every modeled key is read: {:?}",
            settings.warnings
        );
    }

    /// SUBA-096 — pi throws on `outputMode: false` (no clear form) and on cyrup's third spelling,
    /// with its own field-naming text. Mutation killed: modeling the field as
    /// `OverrideField<OutputMode>` (false becomes a silent clear, `file-and-inline` a value) or
    /// deleting the raw check (serde's generic message names no field).
    #[test]
    fn override_output_mode_false_and_file_and_inline_are_refused_with_pis_text() {
        for bad in [
            serde_json::json!(false),
            serde_json::json!("file-and-inline"),
            serde_json::json!(null),
        ] {
            let raw = serde_json::json!({"agentOverrides": {"worker": {"outputMode": bad}}});
            let err = parse_subagent_settings(Some(&raw)).expect_err("refused");
            assert_eq!(
                err.to_string(),
                SubagentError::MalformedSettings(
                    "Builtin override 'worker' has invalid 'outputMode'; expected 'inline' or 'file-only'."
                        .to_string()
                )
                .to_string(),
                "{bad}"
            );
        }
    }

    /// SUBA-096 — the other two arms' refusals, verbatim. Mutation killed: dropping either check
    /// (`fast: "yes"` then fails serde with a message naming no field; `acceptanceRole:
    /// "reviewer"` fails the untagged parse the same way).
    #[test]
    fn override_fast_and_acceptance_role_are_refused_with_pis_text() {
        let raw = serde_json::json!({"agentOverrides": {"worker": {"fast": "yes"}}});
        assert!(
            parse_subagent_settings(Some(&raw))
                .expect_err("refused")
                .to_string()
                .contains("Builtin override 'worker' has invalid 'fast'; expected a boolean.")
        );
        let raw = serde_json::json!({"agentOverrides": {"worker": {"acceptanceRole": "reviewer"}}});
        assert!(
            parse_subagent_settings(Some(&raw))
                .expect_err("refused")
                .to_string()
                .contains(
                    "Builtin override 'worker' has invalid 'acceptanceRole'; expected 'read-only', 'writer', or false."
                )
        );
        let raw = serde_json::json!({"agentOverrides": {"worker": {"acceptanceRole": false, "fast": false}}});
        let settings = parse_subagent_settings(Some(&raw)).expect("false is admitted for both");
        let worker = settings.overrides.get("worker").expect("worker");
        assert_eq!(worker.acceptance_role, OverrideField::ExplicitClear);
        assert_eq!(worker.fast, OverrideField::Value(false));
    }

    /// SUBA-157 — `agentOverrides.<name>.advertise` is read (pi `agents.ts:1047-1050`
    /// @ad11b7ab): a boolean in either polarity is admitted with no "not an override key"
    /// warning, and anything else is refused with pi's own text. Mutation killed: dropping the
    /// field (the key is reported as ignored) or the raw check (serde's message names no field).
    #[test]
    fn override_advertise_is_read_and_a_non_boolean_is_refused_with_pis_text() {
        let raw = serde_json::json!({"agentOverrides": {
            "reviewer": {"advertise": true},
            "scout": {"advertise": false},
        }});
        let settings = parse_subagent_settings(Some(&raw)).expect("booleans are admitted");
        assert_eq!(
            settings
                .overrides
                .get("reviewer")
                .expect("reviewer")
                .advertise,
            OverrideField::Value(true)
        );
        assert_eq!(
            settings.overrides.get("scout").expect("scout").advertise,
            OverrideField::Value(false)
        );
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);

        for bad in [
            serde_json::json!("yes"),
            serde_json::json!(1),
            serde_json::json!(null),
        ] {
            let raw = serde_json::json!({"agentOverrides": {"reviewer": {"advertise": bad}}});
            let err = parse_subagent_settings(Some(&raw)).expect_err("refused");
            assert_eq!(
                err.to_string(),
                SubagentError::MalformedSettings(
                    "Builtin override 'reviewer' has invalid 'advertise'; expected a boolean."
                        .to_string()
                )
                .to_string(),
                "{bad}"
            );
        }
    }

    /// SUBA-178 — `agentOverrides.<name>.launcher` is refused with pi's own text
    /// (`agents.ts:1034-1036` @ad11b7ab), whatever its value: a settings override cannot select a
    /// user-config argv. Mutation killed: removing the check (the key becomes a "not an override
    /// key" warning and the builtin runs unwrapped). Base tree: red (warning only).
    #[test]
    fn an_override_naming_a_launcher_is_refused() {
        for value in [serde_json::json!("net"), serde_json::json!(null)] {
            let raw = serde_json::json!({"agentOverrides": {"scout": {"launcher": value}}});
            let err = parse_subagent_settings(Some(&raw)).expect_err("refused");
            assert_eq!(
                err.to_string(),
                SubagentError::MalformedSettings(
                    "Builtin override 'scout' sets 'launcher', which settings overrides do not support; set 'launcher' in a user agent file instead."
                        .to_string()
                )
                .to_string()
            );
        }
    }

    /// SUBA-096 §1.5 — a key that is not an override key is REPORTED rather than dropped, and the
    /// report is non-fatal. SUBA-100 took `machine` — the last of the three v0.68.0 keys this
    /// port had no reader for — off the unported list: it is READ now, so it raises no warning
    /// (see `override_machine_is_read_trimmed_cleared_and_validated`). Mutation killed: dropping
    /// the `warnings` assignment, or `machine` back on `UNPORTED_OVERRIDE_KEYS`.
    #[test]
    fn unported_and_unknown_override_keys_are_reported_not_dropped() {
        let raw = serde_json::json!({"agentOverrides": {"worker": {
            "model": "openai/gpt-5",
            "machine": "gpu-box",
            "modle": "typo"
        }}});
        let settings = parse_subagent_settings(Some(&raw)).expect("non-fatal");
        let worker = settings.overrides.get("worker").expect("worker");
        assert_eq!(
            worker.model,
            OverrideField::Value("openai/gpt-5".to_string()),
            "the rest of the entry still applies"
        );
        assert_eq!(worker.machine, OverrideField::Value("gpu-box".to_string()));
        // SUBA-101/102/100: `inheritGlobalContext`, `mutationTools` and `machine` left the
        // unported list; only the typo is reported.
        assert_eq!(settings.warnings.len(), 1, "{:?}", settings.warnings);
        assert!(
            settings.warnings.contains(
                &"agentOverrides.worker.modle is not an override key (ignored)".to_string()
            )
        );
    }

    /// SUBA-100 — pi `parseBuiltinOverride`'s `machine` arm (`agents.ts:1118-1121` @v0.68.0):
    /// a string is stored trimmed, `false` is an explicit clear, and every malformed value is
    /// refused with `validateOptionalMachine`'s text (`:979-986`). Mutation killed: dropping the
    /// raw check (`machine: 7` then fails serde naming no field), or the trim.
    #[test]
    fn override_machine_is_read_trimmed_cleared_and_validated() {
        let raw = serde_json::json!({"agentOverrides": {
            "worker": {"machine": "  gpu-box  "},
            "scout": {"machine": false}
        }});
        let settings = parse_subagent_settings(Some(&raw)).expect("valid");
        assert_eq!(
            settings.overrides.get("worker").expect("worker").machine,
            OverrideField::Value("gpu-box".to_string())
        );
        assert_eq!(
            settings.overrides.get("scout").expect("scout").machine,
            OverrideField::ExplicitClear
        );
        for (value, message) in [
            (
                serde_json::json!(7),
                "Builtin override 'worker' field 'machine' must be a non-empty string or false.",
            ),
            (
                serde_json::json!("  "),
                "Builtin override 'worker' field 'machine' must be a non-empty string or false.",
            ),
            (
                serde_json::json!(true),
                "Builtin override 'worker' field 'machine' must be a non-empty string or false.",
            ),
            (
                serde_json::json!("x".repeat(129)),
                "Builtin override 'worker' field 'machine' must be 128 characters or fewer.",
            ),
            (
                serde_json::json!("gpu\u{7}box"),
                "Builtin override 'worker' field 'machine' contains control characters.",
            ),
        ] {
            let raw = serde_json::json!({"agentOverrides": {"worker": {"machine": value}}});
            let error = parse_subagent_settings(Some(&raw)).expect_err("refused");
            assert!(error.to_string().ends_with(message), "{error}");
        }
    }

    /// The warnings reach discovery's diagnostic list against the settings FILE, and never block
    /// the agent. Mutation killed: dropping the `run_discovery` fold (no diagnostic), or stamping
    /// `name: Some(agent)` (the diagnostic would then outrank and block the builtin).
    ///
    /// SUBA-100: this pinned `machine` as the reported key until `machine` was ported; it now
    /// drives the same fold with a key that is not an override key at all.
    #[test]
    fn unported_override_keys_surface_as_non_blocking_discovery_diagnostics() {
        let home = tempfile::tempdir().expect("tempdir");
        let settings_path = home.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"subagents": {"agentOverrides": {"worker": {"machnie": "gpu"}}}}"#,
        )
        .expect("write");
        let project_dir = home.path().join("agents");
        std::fs::create_dir_all(&project_dir).expect("mkdir");
        std::fs::write(
            project_dir.join("worker.md"),
            "---\nname: worker\ndescription: d\n---\n\nBody\n",
        )
        .expect("write agent");
        let cfg = AgentDiscoveryConfig {
            override_settings: load_layered_override_settings(&settings_path, None).expect("loads"),
            user_agent_dirs: vec![project_dir],
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents(&cfg, None).expect("discovery succeeds");
        let diag = result
            .agent_diagnostics
            .iter()
            .find(|d| d.file_path == settings_path)
            .expect("the settings warning is a diagnostic");
        assert_eq!(
            diag.error,
            "agentOverrides.worker.machnie is not an override key (ignored)"
        );
        assert_eq!(diag.name, None);
        let worker: Vec<&AgentDefinition> = result
            .agents
            .iter()
            .filter(|a| a.name == "worker")
            .collect();
        assert_eq!(worker.len(), 1, "the agent still resolves");
        assert!(
            find_blocking_agent_diagnostic("worker", &worker, &result.agent_diagnostics).is_none()
        );
    }

    /// SUBA-101/102 — both keys are READ (no census warning) and each malformed shape is refused
    /// with pi's own text (`agents.ts:1059`, `:954` @v0.68.0). Mutation killed: dropping either
    /// raw check (`inheritGlobalContext: "yes"` then fails serde naming no field, and
    /// `mutationTools: "edit"` likewise).
    #[test]
    fn override_inherit_global_context_and_mutation_tools_are_read_and_validated() {
        let raw = serde_json::json!({"agentOverrides": {"worker": {
            "inheritGlobalContext": true,
            "mutationTools": [" apply_patch ", ""]
        }}});
        let settings = parse_subagent_settings(Some(&raw)).expect("both keys load");
        let worker = settings.overrides.get("worker").expect("worker");
        assert_eq!(worker.inherit_global_context, OverrideField::Value(true));
        assert_eq!(
            worker.mutation_tools,
            OverrideField::Value(vec![" apply_patch ".to_string(), String::new()])
        );
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);

        let raw = serde_json::json!({"agentOverrides": {"worker": {"mutationTools": false}}});
        let settings = parse_subagent_settings(Some(&raw)).expect("false clears");
        assert_eq!(
            settings
                .overrides
                .get("worker")
                .expect("worker")
                .mutation_tools,
            OverrideField::ExplicitClear
        );

        let raw =
            serde_json::json!({"agentOverrides": {"worker": {"inheritGlobalContext": "yes"}}});
        assert!(
            parse_subagent_settings(Some(&raw))
                .expect_err("refused")
                .to_string()
                .contains(
                    "Builtin override 'worker' has invalid 'inheritGlobalContext'; expected a boolean."
                )
        );
        for bad in [
            serde_json::json!("edit"),
            serde_json::json!(["edit", 3]),
            serde_json::json!(true),
        ] {
            let raw = serde_json::json!({"agentOverrides": {"worker": {"mutationTools": bad}}});
            assert!(
                parse_subagent_settings(Some(&raw))
                    .expect_err("refused")
                    .to_string()
                    .contains(
                        "Builtin override 'worker' has invalid 'mutationTools'; expected an array of strings or false."
                    ),
                "{bad}"
            );
        }
    }

    /// SUBA-101/102 — the override reaches the DISCOVERED agent through the real settings file and
    /// `discover_agents`, trimmed and with empties dropped (pi `parseOverrideStringArrayOrFalse`),
    /// with provenance recorded. Mutation killed: removing either `apply_field_full_replace` arm in
    /// `merge.rs` (the agent keeps its file values), or the trim/filter (`" apply_patch "` survives).
    #[test]
    fn override_inherit_global_context_and_mutation_tools_apply_through_discovery() {
        let home = tempfile::tempdir().expect("tempdir");
        let settings_path = home.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"subagents": {"agentOverrides": {"worker": {"inheritGlobalContext": true, "mutationTools": [" apply_patch ", "", "notebook_edit"]}}}}"#,
        )
        .expect("write");
        let agent_dir = home.path().join("agents");
        std::fs::create_dir_all(&agent_dir).expect("mkdir");
        std::fs::write(
            agent_dir.join("worker.md"),
            "---\nname: worker\ndescription: d\nmutationTools: sed_tool\n---\n\nBody\n",
        )
        .expect("write agent");
        let cfg = AgentDiscoveryConfig {
            override_settings: load_layered_override_settings(&settings_path, None).expect("loads"),
            user_agent_dirs: vec![agent_dir],
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents(&cfg, None).expect("discovery succeeds");
        let worker = result
            .agents
            .iter()
            .find(|a| a.name == "worker")
            .expect("worker");
        assert!(worker.inherit_global_context);
        assert_eq!(
            worker.mutation_tools,
            Some(vec!["apply_patch".to_string(), "notebook_edit".to_string()])
        );
        let info = worker.override_info.as_ref().expect("provenance");
        assert!(info.fields.contains("inheritGlobalContext"));
        assert!(info.fields.contains("mutationTools"));
        assert!(
            !result
                .agent_diagnostics
                .iter()
                .any(|d| d.file_path == settings_path),
            "no census warning for a ported key: {:?}",
            result.agent_diagnostics
        );
    }

    /// SUBA-092 — `excludeTools: false` is pi's explicit clear (`parseOverrideStringArrayOrFalse`,
    /// `agents.ts:921-926` @v0.64.0), and `allowNestedSubagents: false` is a real `Value(false)`
    /// (a plain boolean with no clear form), never a clear.
    #[test]
    fn parse_subagent_settings_reads_the_suba092_false_shapes() {
        let raw = serde_json::json!({
            "agentOverrides": {
                "reviewer": { "excludeTools": false, "allowNestedSubagents": false }
            }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("loads");
        let reviewer = settings
            .overrides
            .get("reviewer")
            .expect("reviewer override");
        assert_eq!(reviewer.exclude_tools, OverrideField::ExplicitClear);
        assert_eq!(reviewer.allow_nested_subagents, OverrideField::Value(false));
        assert!(!reviewer.is_empty());
    }

    /// The `false` explicit-clear shape of the four clearable SUBA-081 keys, and the `false`
    /// shape of `toolBudget` specifically — which, being `skip_deserializing`, is the one that
    /// could not have worked without the validator hook in `parse_subagent_settings`.
    #[test]
    fn parse_subagent_settings_reads_false_clears_for_suba081_fields() {
        let raw = serde_json::json!({
            "agentOverrides": {
                "reviewer": {
                    "output": false,
                    "defaultReads": false,
                    "extensions": false,
                    "toolBudget": false,
                    "tools": false
                }
            }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("clears load");
        let reviewer = settings
            .overrides
            .get("reviewer")
            .expect("reviewer override");
        assert_eq!(reviewer.output, OverrideField::ExplicitClear);
        assert_eq!(reviewer.default_reads, OverrideField::ExplicitClear);
        assert_eq!(reviewer.extensions, OverrideField::ExplicitClear);
        assert_eq!(reviewer.tool_budget, OverrideField::ExplicitClear);
        assert_eq!(
            reviewer.tools,
            types::ToolsOverrideField::ExplicitClear,
            "`tools: false` stays the empty-allowlist clear, NOT the inherit state"
        );
    }

    /// SUBA-075/077's `INHERIT_MODEL_SENTINEL` is a REQUEST carried at spawn time, never a
    /// settings-override shape: pi's `model?: string | false` has no `"inherit"` arm
    /// (`agents.ts:85`), so `model: "inherit"` must keep deserializing as the literal model VALUE.
    /// Only `tools` gained a fourth state.
    #[test]
    fn parse_subagent_settings_keeps_model_inherit_as_a_plain_value() {
        let raw = serde_json::json!({
            "agentOverrides": { "reviewer": { "model": "inherit" } }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("loads");
        assert_eq!(
            settings.overrides.get("reviewer").expect("reviewer").model,
            OverrideField::Value("inherit".to_string())
        );
    }

    /// R-SA-009: a `toolBudget` the real validator rejects ABORTS discovery, carrying pi's own
    /// message and naming the settings key. Without the `parse_subagent_settings` hook this value
    /// would either be dropped silently or mint a `ResolvedToolBudget` violating its own
    /// `hard >= 1` invariant.
    #[test]
    fn parse_subagent_settings_rejects_a_malformed_override_tool_budget() {
        for bad in [
            serde_json::json!({ "hard": 0 }),
            serde_json::json!({ "soft": 3 }),
            serde_json::json!({ "hard": 5, "soft": 9 }),
            serde_json::json!("nope"),
            serde_json::json!(null),
            serde_json::json!(true),
        ] {
            let raw = serde_json::json!({
                "agentOverrides": { "reviewer": { "toolBudget": bad } }
            });
            let err = parse_subagent_settings(Some(&raw)).expect_err("malformed toolBudget aborts");
            assert!(
                matches!(err, SubagentError::MalformedSettings(_)),
                "expected MalformedSettings, got {err:?}"
            );
            assert!(
                err.to_string()
                    .contains("subagents.agentOverrides.reviewer.toolBudget"),
                "the message must name the offending key: {err}"
            );
        }
    }

    #[test]
    fn parse_subagent_settings_valid_shape_parses() {
        let raw = serde_json::json!({
            "defaultModel": "anthropic/claude-sonnet-4",
            "disableBuiltins": true,
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("valid settings parse");
        assert_eq!(
            settings.default_model,
            Some("anthropic/claude-sonnet-4".to_string())
        );
        assert_eq!(settings.disable_builtins, Some(true));
    }

    // -----------------------------------------------------------------------------------------
    // C2 wiring: read real pi-shaped settings.json from disk + layer user/project (R-SA-012/133)
    // -----------------------------------------------------------------------------------------

    fn write_settings(path: &Path, value: serde_json::Value) {
        std::fs::create_dir_all(path.parent().expect("has parent")).expect("mkdir settings");
        std::fs::write(path, serde_json::to_vec_pretty(&value).expect("serialize")).expect("write");
    }

    #[test]
    fn read_subagent_settings_file_absent_is_default_not_error() {
        let settings = read_subagent_settings_file(Path::new("/no/such/settings.json"))
            .expect("absent file is not an error");
        assert!(settings.overrides.is_empty());
        assert_eq!(settings.default_model, None);
    }

    #[test]
    fn read_subagent_settings_file_reads_the_subagents_block_of_a_real_file() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("settings.json");
        write_settings(
            &path,
            serde_json::json!({
                "theme": "dark",
                "subagents": { "defaultModel": "acme/model-x", "disableBuiltins": true }
            }),
        );
        let settings = read_subagent_settings_file(&path).expect("read");
        assert_eq!(settings.default_model.as_deref(), Some("acme/model-x"));
        assert_eq!(settings.disable_builtins, Some(true));
    }

    #[test]
    fn read_subagent_settings_file_surfaces_malformed_json_with_the_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("settings.json");
        std::fs::write(&path, b"{\"subagents\":").expect("write malformed");
        let result = read_subagent_settings_file(&path);
        assert!(
            matches!(&result, Err(SubagentError::MalformedSettings(msg)) if msg.contains("settings.json")),
            "expected a malformed-settings error naming the file, got {result:?}"
        );
    }

    #[test]
    fn layered_settings_resolve_project_over_user_scalars_and_overrides() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tmp.path().join("user/settings.json");
        let project = tmp.path().join("proj/settings.json");
        write_settings(
            &user,
            serde_json::json!({
                "subagents": {
                    "defaultModel": "user/default",
                    "agentOverrides": { "reviewer": { "model": "user/reviewer-model" } }
                }
            }),
        );
        write_settings(
            &project,
            serde_json::json!({
                "subagents": {
                    "defaultModel": "project/default",
                    "agentOverrides": { "reviewer": { "model": "project/reviewer-model" } }
                }
            }),
        );

        let resolved = load_layered_subagent_settings(&user, Some(&project)).expect("layer");
        assert_eq!(resolved.default_model.as_deref(), Some("project/default"));
        assert_eq!(
            resolved.overrides.get("reviewer").expect("reviewer").model,
            crate::discovery::types::OverrideField::Value("project/reviewer-model".to_string()),
            "project override wins over the same-named user override"
        );
    }

    #[test]
    fn layered_settings_project_disable_builtins_false_re_enables_user_true() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tmp.path().join("user/settings.json");
        let project = tmp.path().join("proj/settings.json");
        write_settings(
            &user,
            serde_json::json!({ "subagents": { "disableBuiltins": true } }),
        );
        write_settings(
            &project,
            serde_json::json!({ "subagents": { "disableBuiltins": false } }),
        );

        let resolved = load_layered_subagent_settings(&user, Some(&project)).expect("layer");
        assert_eq!(
            resolved.disable_builtins,
            Some(false),
            "a project `disableBuiltins: false` must re-enable what a user `true` disabled"
        );
    }

    /// Build a real four-tier config: a temp BUILTIN dir with `reviewer`/`worker` personas, plus a
    /// real user+project `settings.json` on disk, exercising the full read -> layer -> merge ->
    /// override -> discover pipeline the way pi's `agent-overrides.test.ts` does end-to-end.
    fn e2e_config_with_builtins_and_settings(
        builtin_dir: &Path,
        user_settings: &Path,
        project_settings: &Path,
    ) -> AgentDiscoveryConfig {
        write_agent(builtin_dir, "reviewer.md", "reviewer", "reviews things");
        write_agent(builtin_dir, "worker.md", "worker", "does work");
        let override_settings =
            load_layered_override_settings(user_settings, Some(project_settings))
                .expect("layered settings load");
        AgentDiscoveryConfig {
            builtin_agents_dir: Some(builtin_dir.to_path_buf()),
            override_settings,
            ..AgentDiscoveryConfig::default()
        }
    }

    #[test]
    fn e2e_agent_overrides_reviewer_model_changes_the_reviewer() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tmp.path().join("user/settings.json");
        let project = tmp.path().join("proj/settings.json");
        write_settings(&user, serde_json::json!({}));
        write_settings(
            &project,
            serde_json::json!({
                "subagents": { "agentOverrides": { "reviewer": { "model": "openai/gpt-5.4" } } }
            }),
        );
        let cfg =
            e2e_config_with_builtins_and_settings(&tmp.path().join("builtins"), &user, &project);

        let result = discover_agents(&cfg, None).expect("discovery");
        let reviewer = result
            .agents
            .iter()
            .find(|a| a.name == "reviewer")
            .expect("reviewer present");
        assert_eq!(reviewer.source, AgentSource::Builtin);
        assert_eq!(reviewer.model, Some("openai/gpt-5.4".into()));
        // A sibling builtin the override never named keeps its (absent) model.
        let worker = result
            .agents
            .iter()
            .find(|a| a.name == "worker")
            .expect("worker present");
        assert_eq!(worker.model, None);
    }

    #[test]
    fn e2e_default_model_fills_all_agents_missing_a_model() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tmp.path().join("user/settings.json");
        let project = tmp.path().join("proj/settings.json");
        write_settings(
            &user,
            serde_json::json!({ "subagents": { "defaultModel": "deepseek-v4-flash" } }),
        );
        write_settings(&project, serde_json::json!({}));
        let cfg =
            e2e_config_with_builtins_and_settings(&tmp.path().join("builtins"), &user, &project);

        let result = discover_agents(&cfg, None).expect("discovery");
        for name in ["reviewer", "worker"] {
            let a = result
                .agents
                .iter()
                .find(|a| a.name == name)
                .expect("present");
            assert_eq!(
                a.model,
                Some("deepseek-v4-flash".into()),
                "{name} filled from defaultModel"
            );
            assert_eq!(
                a.model_source,
                Some(types::AgentModelSourceInfo::SettingsDefault)
            );
        }
    }

    #[test]
    fn e2e_disable_builtins_hides_builtins_from_delegation_but_not_management() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tmp.path().join("user/settings.json");
        let project = tmp.path().join("proj/settings.json");
        write_settings(
            &user,
            serde_json::json!({ "subagents": { "disableBuiltins": true } }),
        );
        write_settings(&project, serde_json::json!({}));
        let cfg =
            e2e_config_with_builtins_and_settings(&tmp.path().join("builtins"), &user, &project);

        // Delegation view excludes disabled builtins entirely.
        let delegation = discover_agents(&cfg, None).expect("discovery");
        assert!(
            !delegation.agents.iter().any(|a| a.name == "reviewer"),
            "disableBuiltins must hide reviewer from the delegation view"
        );
        assert!(!delegation.agents.iter().any(|a| a.name == "worker"));

        // Management view still lists them (so a user can re-enable), marked disabled.
        let mgmt = discover_agents_all(&cfg).expect("discovery-all");
        let reviewer = mgmt
            .agents
            .iter()
            .find(|a| a.name == "reviewer")
            .expect("mgmt lists disabled");
        assert_eq!(reviewer.disabled, Some(true));
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-013: discover_agents_all includes disabled; discover_agents excludes them
    // -----------------------------------------------------------------------------------------

    fn write_agent_with_disabled(dir: &Path, file_name: &str, name: &str, disabled: bool) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(
            dir.join(file_name),
            format!("---\nname: {name}\ndescription: d\ndisabled: {disabled}\n---\n\nBody\n"),
        )
        .expect("write agent file");
    }

    fn base_config(project_dir: &Path) -> AgentDiscoveryConfig {
        AgentDiscoveryConfig {
            project_agent_dirs: vec![project_dir.to_path_buf()],
            ..AgentDiscoveryConfig::default()
        }
    }

    #[test]
    fn discover_agents_all_includes_disabled_agents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_agent_with_disabled(tmp.path(), "on.md", "on-agent", false);
        write_agent_with_disabled(tmp.path(), "off.md", "off-agent", true);

        let cfg = base_config(tmp.path());
        let result = discover_agents_all(&cfg).expect("discovery succeeds");
        let names: Vec<&str> = result.agents.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"on-agent"));
        assert!(
            names.contains(&"off-agent"),
            "management view must include disabled agents"
        );
    }

    #[test]
    fn discover_agents_excludes_disabled_agents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_agent(tmp.path(), "on.md", "on-agent", "d");
        write_agent(tmp.path(), "off.md", "off-agent", "d");

        // pi disables a custom agent ONLY via a settings override (`agentOverrides.<name>.disabled`);
        // a frontmatter `disabled:` line is an ignored extra field, never the honored flag. Disable
        // "off-agent" through a project-scope override (Tier 7 two-scope path), then assert the
        // delegation view excludes it while the management view still would not.
        let project_settings = tmp.path().join("proj-settings.json");
        write_settings(
            &project_settings,
            serde_json::json!({
                "subagents": { "agentOverrides": { "off-agent": { "disabled": true } } }
            }),
        );
        let mut cfg = base_config(tmp.path());
        cfg.override_settings = load_layered_override_settings(
            &tmp.path().join("user-settings.json"),
            Some(&project_settings),
        )
        .expect("layered settings");

        let result = discover_agents(&cfg, None).expect("discovery succeeds");
        let names: Vec<&str> = result.agents.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"on-agent"));
        assert!(
            !names.contains(&"off-agent"),
            "delegation view must exclude a settings-disabled agent"
        );
    }

    // -----------------------------------------------------------------------------------------
    // AgentReadScope narrowing (discover_agents' own scope_override parameter)
    // -----------------------------------------------------------------------------------------

    #[test]
    fn scope_override_user_excludes_project_sourced_agents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_dir = tmp.path().join("user");
        let project_dir = tmp.path().join("project");
        write_agent(&user_dir, "u.md", "user-agent", "from user");
        write_agent(&project_dir, "p.md", "project-agent", "from project");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![user_dir],
            project_agent_dirs: vec![project_dir],
            ..AgentDiscoveryConfig::default()
        };

        let result = discover_agents(&cfg, Some(AgentReadScope::User)).expect("discovery succeeds");
        let names: Vec<&str> = result.agents.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"user-agent"));
        assert!(!names.contains(&"project-agent"));
    }

    #[test]
    fn scope_override_both_admits_every_source() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_dir = tmp.path().join("user");
        let project_dir = tmp.path().join("project");
        write_agent(&user_dir, "u.md", "user-agent", "from user");
        write_agent(&project_dir, "p.md", "project-agent", "from project");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![user_dir],
            project_agent_dirs: vec![project_dir],
            ..AgentDiscoveryConfig::default()
        };

        let result = discover_agents(&cfg, Some(AgentReadScope::Both)).expect("discovery succeeds");
        let names: Vec<&str> = result.agents.iter().map(|a| a.name.as_str()).collect();
        assert!(names.contains(&"user-agent"));
        assert!(names.contains(&"project-agent"));
    }

    #[test]
    fn scope_filtered_within_tier_does_not_let_project_erase_a_same_named_user_agent() {
        // The scope-filtered-discovery bug: a same-named agent exists in BOTH the user and project
        // tiers. A merge-all-then-filter implementation would keep only the Project agent (project
        // wins the merge), then a post-merge User-scope filter would drop it for being Project-
        // sourced — erasing the User agent from the User-scope view even though it exists on disk.
        // Filtering WITHIN each tier (zeroing the Project tier before the merge) keeps the User one.
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_dir = tmp.path().join("user");
        let project_dir = tmp.path().join("project");
        write_agent(&user_dir, "reviewer.md", "reviewer", "the user reviewer");
        write_agent(
            &project_dir,
            "reviewer.md",
            "reviewer",
            "the project reviewer",
        );

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![user_dir],
            project_agent_dirs: vec![project_dir],
            ..AgentDiscoveryConfig::default()
        };

        // User scope: the user reviewer must survive (not be erased by the project one).
        let user_view = discover_agents(&cfg, Some(AgentReadScope::User)).expect("discovery");
        let reviewer = user_view
            .agents
            .iter()
            .find(|a| a.name == "reviewer")
            .expect("the user reviewer must remain visible under User scope");
        assert_eq!(reviewer.source, AgentSource::User);
        assert_eq!(reviewer.description, "the user reviewer");

        // Project scope: symmetrically, the project reviewer is the one seen.
        let project_view = discover_agents(&cfg, Some(AgentReadScope::Project)).expect("discovery");
        let reviewer = project_view
            .agents
            .iter()
            .find(|a| a.name == "reviewer")
            .expect("the project reviewer must be visible under Project scope");
        assert_eq!(reviewer.source, AgentSource::Project);

        // Both scope: project wins the merge (R-SA-001), a single deduped entry.
        let both_view = discover_agents(&cfg, Some(AgentReadScope::Both)).expect("discovery");
        let reviewers: Vec<&AgentDefinition> = both_view
            .agents
            .iter()
            .filter(|a| a.name == "reviewer")
            .collect();
        assert_eq!(reviewers.len(), 1);
        assert_eq!(reviewers[0].source, AgentSource::Project);
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-001: full four-scope precedence surfaces correctly through discover_agents_all
    // -----------------------------------------------------------------------------------------

    #[test]
    fn project_scope_wins_over_user_scope_on_name_collision_end_to_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_dir = tmp.path().join("user");
        let project_dir = tmp.path().join("project");
        write_agent(&user_dir, "reviewer.md", "reviewer", "user reviewer");
        write_agent(&project_dir, "reviewer.md", "reviewer", "project reviewer");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![user_dir],
            project_agent_dirs: vec![project_dir],
            ..AgentDiscoveryConfig::default()
        };

        let result = discover_agents_all(&cfg).expect("discovery succeeds");
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].source, AgentSource::Project);
        assert_eq!(result.agents[0].description, "project reviewer");
    }

    #[test]
    fn user_tier_last_directory_scanned_wins_end_to_end() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir_a = tmp.path().join("dir-a");
        let dir_b = tmp.path().join("dir-b");
        write_agent(&dir_a, "scout.md", "scout", "from dir-a");
        write_agent(&dir_b, "scout.md", "scout", "from dir-b");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![dir_a, dir_b],
            ..AgentDiscoveryConfig::default()
        };

        let result = discover_agents_all(&cfg).expect("discovery succeeds");
        assert_eq!(result.agents.len(), 1);
        assert_eq!(result.agents[0].description, "from dir-b");
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-015 (via run_discovery's chain wiring): chains flow through from chains::scan_chain_scopes
    // -----------------------------------------------------------------------------------------

    #[test]
    fn discover_agents_all_surfaces_chains_from_configured_scopes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user_chains = tmp.path().join("user-chains");
        std::fs::create_dir_all(&user_chains).expect("mkdir");
        std::fs::write(
            user_chains.join("release.chain.json"),
            "{\"name\":\"release\",\"description\":\"d\",\"chain\":[]}",
        )
        .expect("write chain");

        let cfg = AgentDiscoveryConfig {
            user_chain_dirs: vec![user_chains],
            ..AgentDiscoveryConfig::default()
        };

        let result = discover_agents_all(&cfg).expect("discovery succeeds");
        assert_eq!(result.chains.len(), 1);
        assert_eq!(result.chains[0].name, "release");
        assert!(result.diagnostics.is_empty());
    }

    // -----------------------------------------------------------------------------------------
    // R-SA-019: discovery is re-scanned per call (no cache) — a second call observes a
    // filesystem change made between calls.
    // -----------------------------------------------------------------------------------------

    // -----------------------------------------------------------------------------------------
    // G97 — alias-aware name resolution (pi `resolveAgentName`, agents.ts:511-529)
    // -----------------------------------------------------------------------------------------

    fn parsed_agent(source: AgentSource, frontmatter: &str) -> AgentDefinition {
        crate::discovery::frontmatter::parse_agent_file(
            frontmatter,
            source,
            Path::new("/tmp/fixture.md"),
        )
        .expect("fixture parses")
    }

    /// `aliases:` is parsed off the agent's own frontmatter, comma- or block-list shaped, with pi's
    /// `normalizeAgentAliases` normalization applied (`agents.ts:495-499,1516` @v0.43.0).
    #[test]
    fn aliases_frontmatter_is_parsed_trimmed_deduped_and_self_filtered() {
        let agent = parsed_agent(
            AgentSource::Builtin,
            "---\nname: worker\ndescription: Implementation agent\naliases: developer, coder, implementer, develop\n---\n\nBody\n",
        );
        assert_eq!(
            agent.aliases,
            vec!["developer", "coder", "implementer", "develop"]
        );

        // trim + drop empties + de-duplicate (first occurrence wins) + drop the agent's own name.
        let messy = parsed_agent(
            AgentSource::Builtin,
            "---\nname: oracle\ndescription: d\naliases:   advisor ,, advisor , oracle , seer \n---\n\nBody\n",
        );
        assert_eq!(messy.aliases, vec!["advisor", "seer"]);

        // Block-list syntax goes through the same `parseFrontmatterList`.
        let block = parsed_agent(
            AgentSource::Builtin,
            "---\nname: oracle\ndescription: d\naliases:\n  - advisor\n  - seer\n---\n\nBody\n",
        );
        assert_eq!(block.aliases, vec!["advisor", "seer"]);
    }

    /// pi reads `frontmatter.aliases ?? frontmatter.alias` (`agents.ts:1516`) — the PLURAL key wins
    /// whenever it is present at all, and the singular is the fallback.
    #[test]
    fn singular_alias_key_is_the_fallback_and_plural_wins_when_both_are_present() {
        let singular = parsed_agent(
            AgentSource::Builtin,
            "---\nname: oracle\ndescription: d\nalias: advisor\n---\n\nBody\n",
        );
        assert_eq!(singular.aliases, vec!["advisor"]);

        let both = parsed_agent(
            AgentSource::Builtin,
            "---\nname: oracle\ndescription: d\naliases: advisor\nalias: seer\n---\n\nBody\n",
        );
        assert_eq!(
            both.aliases,
            vec!["advisor"],
            "the plural key must win outright"
        );
    }

    /// An unqualified `aliases:` on a PACKAGED agent is normalized against the RUNTIME name
    /// (`buildRuntimeName(localName, packageName)`, `agents.ts:1507,1516`), not the local one.
    #[test]
    fn aliases_are_normalized_against_the_qualified_runtime_name() {
        let agent = parsed_agent(
            AgentSource::Package,
            "---\nname: oracle\npackage: acme\ndescription: d\naliases: acme.oracle, oracle, advisor\n---\n\nBody\n",
        );
        assert_eq!(agent.name, "acme.oracle");
        // `acme.oracle` == the runtime name and is dropped; the bare `oracle` is NOT the runtime
        // name here, so it survives as a genuine alias.
        assert_eq!(agent.aliases, vec!["oracle", "advisor"]);
    }

    #[test]
    fn an_alias_resolves_to_its_agent_and_an_exact_name_still_wins() {
        let agents = vec![
            parsed_agent(
                AgentSource::Builtin,
                "---\nname: oracle\ndescription: d\naliases: advisor\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::Builtin,
                "---\nname: scout\ndescription: d\n---\n\nBody\n",
            ),
        ];
        let resolved = resolve_agent_name("advisor", &agents);
        assert_eq!(resolved.agent().map(|a| a.name.as_str()), Some("oracle"));
        // Whitespace around the request is trimmed (`agents.ts:512`).
        assert_eq!(
            resolve_agent_name("  advisor  ", &agents)
                .agent()
                .map(|a| a.name.as_str()),
            Some("oracle")
        );
        assert_eq!(
            resolve_agent_name("scout", &agents)
                .agent()
                .map(|a| a.name.as_str()),
            Some("scout")
        );
        assert!(matches!(
            resolve_agent_name("nobody", &agents),
            AgentNameResolution::NotFound
        ));
    }

    /// Stage 3 only runs when stage 2 matched NOTHING (`agents.ts:513-521`), so a real agent named
    /// `x` always beats another agent that merely lists `x` as an alias.
    #[test]
    fn a_real_name_beats_another_agents_alias_of_the_same_string() {
        let agents = vec![
            parsed_agent(
                AgentSource::Builtin,
                "---\nname: oracle\ndescription: d\naliases: advisor\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::User,
                "---\nname: advisor\ndescription: d\n---\n\nBody\n",
            ),
        ];
        assert_eq!(
            resolve_agent_name("advisor", &agents)
                .agent()
                .map(|a| a.name.as_str()),
            Some("advisor"),
            "the exact-name stage must short-circuit before the alias stage"
        );
    }

    /// pi `effectiveAgentMatch` (`agents.ts:501-509`): several matches carrying the SAME canonical
    /// name are one agent seen at several tiers, so the highest-precedence source wins rather than
    /// the call erroring.
    #[test]
    fn several_tiers_of_the_same_canonical_name_collapse_by_source_precedence() {
        let agents = vec![
            parsed_agent(
                AgentSource::Builtin,
                "---\nname: oracle\ndescription: builtin\naliases: advisor\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::Project,
                "---\nname: oracle\ndescription: project\naliases: advisor\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::User,
                "---\nname: oracle\ndescription: user\naliases: advisor\n---\n\nBody\n",
            ),
        ];
        assert_eq!(
            resolve_agent_name("oracle", &agents)
                .agent()
                .map(|a| a.description.as_str()),
            Some("project"),
            "project (rank 3) beats user (2) beats builtin (0)"
        );
        assert_eq!(
            resolve_agent_name("advisor", &agents)
                .agent()
                .map(|a| a.description.as_str()),
            Some("project"),
            "the same collapse applies on the ALIAS stage"
        );
    }

    /// A non-unique ALIAS spanning two distinct canonical names is a hard error naming both — never
    /// an arbitrary pick (`agents.ts:523-527`).
    #[test]
    fn an_alias_claimed_by_two_distinct_agents_is_an_ambiguity_error() {
        let agents = vec![
            parsed_agent(
                AgentSource::Builtin,
                "---\nname: oracle\ndescription: d\naliases: advisor\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::User,
                "---\nname: seer\ndescription: d\naliases: advisor\n---\n\nBody\n",
            ),
        ];
        let resolved = resolve_agent_name("advisor", &agents);
        assert!(
            resolved.agent().is_none(),
            "an ambiguous alias must resolve to nothing"
        );
        assert_eq!(
            resolved.error(),
            Some("Ambiguous agent alias 'advisor': oracle, seer")
        );
    }

    /// SUBA-122 test (c). The same rule on the LOCAL-NAME pass, which upstream gives its own wording
    /// (`agents.ts:722`): a `localName` collision across two differently-qualified agents is
    /// `Ambiguous local agent name`, NOT `Ambiguous agent name`. No code in this crate could produce
    /// that message before the canonical and local passes were split.
    #[test]
    fn two_distinct_agents_sharing_a_local_name_are_a_local_ambiguity_error() {
        let agents = vec![
            parsed_agent(
                AgentSource::Package,
                "---\nname: oracle\npackage: acme\ndescription: d\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::Package,
                "---\nname: oracle\npackage: other\ndescription: d\n---\n\nBody\n",
            ),
        ];
        let resolved = resolve_agent_name("oracle", &agents);
        assert!(resolved.agent().is_none());
        assert_eq!(
            resolved.error(),
            Some("Ambiguous local agent name 'oracle': acme.oracle, other.oracle")
        );
    }

    /// SUBA-122 test (a) — the row's whole point. A user agent named `scout` and a package agent
    /// `code-analysis.scout` whose `local_name` is also `scout` are not in conflict: upstream's
    /// canonical pass (`agents.ts:709-716`) matches exactly one agent and the local-name pass
    /// (`:718-724`) never runs. Folding the two passes into one `name == raw || local_name == raw`
    /// filter, as this function used to, yielded two matches with DISTINCT canonical names, which
    /// `effective_agent_match` refuses to collapse — so the request failed as ambiguous.
    #[test]
    fn a_canonical_name_beats_another_agents_local_name_of_the_same_string() {
        let agents = vec![
            parsed_agent(
                AgentSource::Package,
                "---\nname: scout\npackage: code-analysis\ndescription: d\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::User,
                "---\nname: scout\ndescription: d\n---\n\nBody\n",
            ),
        ];
        let resolved = resolve_agent_name("scout", &agents);
        assert_eq!(
            resolved.error(),
            None,
            "the canonical pass matches exactly one agent, so this is not ambiguous"
        );
        assert_eq!(
            resolved.agent().map(|a| a.source),
            Some(AgentSource::User),
            "the bare user agent owns the canonical name `scout`"
        );
    }

    /// SUBA-122 test (b) — the local-name pass is still the fallback it always was. With ONLY the
    /// qualified package agent present, nothing owns the canonical name `scout`, so pass 3 resolves
    /// it by `local_name`. This guards the split against breaking the fallback.
    #[test]
    fn a_local_name_still_resolves_when_no_agent_owns_the_canonical_name() {
        let agents = vec![parsed_agent(
            AgentSource::Package,
            "---\nname: scout\npackage: code-analysis\ndescription: d\n---\n\nBody\n",
        )];
        let resolved = resolve_agent_name("scout", &agents);
        assert_eq!(
            resolved.agent().map(|a| a.name.as_str()),
            Some("code-analysis.scout")
        );
    }

    /// SUBA-122 test (d), adjusted. The row asked for "two distinct canonical `scout` agents still
    /// give `Ambiguous agent name`", but that message is UNREACHABLE — in both languages. The
    /// canonical pass filters on `name == raw`, so every match carries the identical `name`, so
    /// `effective_agent_match` (upstream `effectiveAgentMatch`, whose `distinctNames.length === 1`
    /// test can never fail here) always collapses them by source rank and the error at
    /// `agents.ts:713` is dead code. It is ported verbatim regardless; what is testable, and what
    /// this asserts, is the collapse the canonical pass actually performs.
    #[test]
    fn several_agents_owning_one_canonical_name_collapse_by_source_rank() {
        let agents = vec![
            parsed_agent(
                AgentSource::Builtin,
                "---\nname: scout\ndescription: d\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::Project,
                "---\nname: scout\ndescription: d\n---\n\nBody\n",
            ),
            parsed_agent(
                AgentSource::User,
                "---\nname: scout\ndescription: d\n---\n\nBody\n",
            ),
        ];
        let resolved = resolve_agent_name("scout", &agents);
        assert_eq!(resolved.error(), None);
        assert_eq!(
            resolved.agent().map(|a| a.source),
            Some(AgentSource::Project)
        );
    }

    // -----------------------------------------------------------------------------------------
    // G101 — subagents.defaultThinking / defaultExtensions / projectRootResolution
    // -----------------------------------------------------------------------------------------

    #[test]
    fn parse_subagent_settings_reads_and_trims_default_thinking_and_default_extensions() {
        let raw = serde_json::json!({
            "defaultThinking": "  high  ",
            "defaultExtensions": ["  ./ext-a.ts ", "ext-b"],
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("valid");
        assert_eq!(settings.default_thinking.as_deref(), Some("high"));
        assert_eq!(
            settings.default_extensions,
            Some(vec!["./ext-a.ts".to_string(), "ext-b".to_string()])
        );
    }

    /// pi `agents.ts:882-897` — both fields MUST abort discovery when malformed (R-SA-009), never
    /// degrade to "unset".
    #[test]
    fn parse_subagent_settings_rejects_malformed_default_thinking_and_default_extensions() {
        for raw in [
            serde_json::json!({ "defaultThinking": "   " }),
            serde_json::json!({ "defaultThinking": 7 }),
        ] {
            let err = parse_subagent_settings(Some(&raw)).expect_err("must abort");
            assert!(
                matches!(&err, SubagentError::MalformedSettings(m) if m.contains("defaultThinking")),
                "expected a defaultThinking diagnostic, got: {err}"
            );
        }
        for raw in [
            serde_json::json!({ "defaultExtensions": ["ok", "  "] }),
            serde_json::json!({ "defaultExtensions": "not-an-array" }),
            serde_json::json!({ "defaultExtensions": [1] }),
        ] {
            let err = parse_subagent_settings(Some(&raw)).expect_err("must abort");
            assert!(
                matches!(&err, SubagentError::MalformedSettings(m) if m.contains("defaultExtensions")),
                "expected a defaultExtensions diagnostic, got: {err}"
            );
        }
        // An EMPTY array is legal (pi's `.some(...)` guard passes vacuously) and means "no
        // extensions" — distinct from an absent key.
        let empty = parse_subagent_settings(Some(&serde_json::json!({ "defaultExtensions": [] })))
            .expect("an empty defaultExtensions array is valid");
        assert_eq!(empty.default_extensions, Some(Vec::new()));
    }

    /// The end-to-end fill, through the real discovery pipeline: an agent that declares neither
    /// `thinking:` nor `extensions:` inherits both settings defaults; one that declares either keeps
    /// its own (pi `applySubagentDefaultThinking`/`applySubagentDefaultExtensions`,
    /// `agents.ts:955-984`).
    #[test]
    fn default_thinking_and_default_extensions_fill_only_unset_agents() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agents_dir = tmp.path().join("agents");
        std::fs::create_dir_all(&agents_dir).expect("mkdir");
        std::fs::write(
            agents_dir.join("bare.md"),
            "---\nname: bare\ndescription: no thinking, no extensions\n---\n\nBody\n",
        )
        .expect("write");
        std::fs::write(
            agents_dir.join("opinionated.md"),
            "---\nname: opinionated\ndescription: d\nthinking: off\nextensions: own-ext\n---\n\nBody\n",
        )
        .expect("write");

        let settings_path = tmp.path().join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"subagents":{"defaultThinking":"high","defaultExtensions":["shared-ext"]}}"#,
        )
        .expect("write settings");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![agents_dir],
            override_settings: load_layered_override_settings(&settings_path, None)
                .expect("settings load"),
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents_all(&cfg).expect("discovery succeeds");
        let by_name = |n: &str| {
            result
                .agents
                .iter()
                .find(|a| a.name == n)
                .expect("agent is discovered")
        };

        let bare = by_name("bare");
        assert_eq!(bare.thinking.as_deref(), Some("high"));
        assert_eq!(
            bare.extensions.as_deref(),
            Some(["shared-ext".to_string()].as_slice())
        );
        assert!(
            bare.extensions_from_default,
            "a settings-supplied extension list must be flagged so management never bakes it into \
             the agent file"
        );

        let opinionated = by_name("opinionated");
        assert_eq!(
            opinionated.thinking.as_deref(),
            Some("off"),
            "an EXPLICIT `thinking: off` is set, not unset — the default must not re-arm it"
        );
        assert_eq!(
            opinionated.extensions.as_deref(),
            Some(["own-ext".to_string()].as_slice())
        );
        assert!(!opinionated.extensions_from_default);
    }

    /// Project scope wins outright over user scope for both defaults (pi
    /// `resolveSubagentDefaultThinking`/`resolveSubagentDefaultExtensions`, `agents.ts:946-973`).
    #[test]
    fn project_scope_default_thinking_and_extensions_beat_the_user_scope() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let agents_dir = tmp.path().join("agents");
        std::fs::create_dir_all(&agents_dir).expect("mkdir");
        std::fs::write(
            agents_dir.join("bare.md"),
            "---\nname: bare\ndescription: d\n---\n\nBody\n",
        )
        .expect("write");

        let user = tmp.path().join("user-settings.json");
        let project = tmp.path().join("project-settings.json");
        std::fs::write(
            &user,
            r#"{"subagents":{"defaultThinking":"low","defaultExtensions":["user-ext"]}}"#,
        )
        .expect("write");
        std::fs::write(
            &project,
            r#"{"subagents":{"defaultThinking":"high","defaultExtensions":["project-ext"]}}"#,
        )
        .expect("write");

        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![agents_dir],
            override_settings: load_layered_override_settings(&user, Some(&project))
                .expect("settings load"),
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents_all(&cfg).expect("discovery succeeds");
        let bare = result
            .agents
            .iter()
            .find(|a| a.name == "bare")
            .expect("bare discovered");
        assert_eq!(bare.thinking.as_deref(), Some("high"));
        assert_eq!(
            bare.extensions.as_deref(),
            Some(["project-ext".to_string()].as_slice())
        );
    }

    // ---- projectRootResolution (pi findConfiguredProjectRoot, agents.ts:640-672) --------------

    /// Build `<root>/.cyrup/agents/settings.json` with the given `subagents` block, marking `root`
    /// as a project-root candidate in the process.
    fn write_project_settings(root: &Path, subagents_json: &str) {
        let dir = root.join(".cyrup").join("agents");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(
            dir.join("settings.json"),
            format!("{{\"subagents\":{subagents_json}}}"),
        )
        .expect("write settings");
    }

    #[test]
    fn find_configured_project_root_defaults_to_the_nearest_candidate() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outer = tmp.path().join("repo");
        let inner = outer.join("packages").join("app");
        write_project_settings(&outer, "{}");
        write_project_settings(&inner, "{}");
        std::fs::create_dir_all(outer.join(".git")).expect("mkdir .git");

        assert_eq!(
            find_configured_project_root(&inner).expect("resolves"),
            Some(inner.clone()),
            "with no projectRootResolution declared anywhere, the nearest candidate wins"
        );
        assert_eq!(find_nearest_project_root(&inner), Some(inner));
    }

    #[test]
    fn git_root_resolution_pulls_the_root_out_to_the_repository_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outer = tmp.path().join("repo");
        let inner = outer.join("packages").join("app");
        write_project_settings(&outer, "{}");
        write_project_settings(&inner, r#"{"projectRootResolution":"git-root"}"#);
        std::fs::create_dir_all(outer.join(".git")).expect("mkdir .git");

        assert_eq!(
            find_configured_project_root(&inner).expect("resolves"),
            Some(outer.clone()),
            "the NEAREST candidate declaring git-root moves resolution to the git root"
        );

        // pi's `||` (agents.ts:667): the GIT-ROOT candidate may declare it instead, with the nested
        // sub-project configuring nothing at all.
        write_project_settings(&inner, "{}");
        write_project_settings(&outer, r#"{"projectRootResolution":"git-root"}"#);
        assert_eq!(
            find_configured_project_root(&inner).expect("resolves"),
            Some(outer)
        );
    }

    #[test]
    fn nearest_resolution_pins_the_root_and_never_walks_to_the_git_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outer = tmp.path().join("repo");
        let inner = outer.join("packages").join("app");
        // The git root ASKS for git-root resolution; the nearest candidate's explicit `nearest`
        // short-circuits before that is ever consulted (`agents.ts:662-663`).
        write_project_settings(&outer, r#"{"projectRootResolution":"git-root"}"#);
        write_project_settings(&inner, r#"{"projectRootResolution":"nearest"}"#);
        std::fs::create_dir_all(outer.join(".git")).expect("mkdir .git");

        assert_eq!(
            find_configured_project_root(&inner).expect("resolves"),
            Some(inner)
        );
    }

    #[test]
    fn a_git_root_that_is_not_itself_a_candidate_does_not_win() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outer = tmp.path().join("repo");
        let inner = outer.join("packages").join("app");
        // `outer` is the git root but holds NO `.cyrup`/`.agents` dir, so it is not in `candidates`
        // and `candidates.find(...)` yields nothing (`agents.ts:666`).
        std::fs::create_dir_all(outer.join(".git")).expect("mkdir .git");
        write_project_settings(&inner, r#"{"projectRootResolution":"git-root"}"#);

        assert_eq!(
            find_configured_project_root(&inner).expect("resolves"),
            Some(inner)
        );
    }

    /// The git probe is a PRESENCE test, not a directory test: pi writes
    /// `fs.existsSync(path.join(currentDir, ".git"))` (`agents.ts:632` @v0.43.0), which is the ONE
    /// probe in this topology that is not `isDirectory` — `isProjectRootCandidate` (`:614`) uses
    /// `isDirectory` for both of ITS checks. A linked worktree (`git worktree add`) carries a `.git`
    /// **file** holding `gitdir: …`, never a directory, so upstream counts it as a git root and
    /// [`Path::exists`] is the exact analog.
    ///
    /// Untested until now, and the difference is invisible: narrowing the probe to `is_dir()` would
    /// compile, keep every other test in this section green (they all `create_dir_all(".git")`), and
    /// silently disable `projectRootResolution: "git-root"` for every developer working inside a
    /// linked worktree — the resolution would quietly fall back to the nearest sub-project.
    #[test]
    fn a_linked_worktrees_dot_git_file_counts_as_a_git_root() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let outer = tmp.path().join("repo");
        let inner = outer.join("packages").join("app");
        write_project_settings(&outer, r#"{"projectRootResolution":"git-root"}"#);
        write_project_settings(&inner, "{}");
        std::fs::write(
            outer.join(".git"),
            "gitdir: /elsewhere/.git/worktrees/app\n",
        )
        .expect("write the linked worktree's .git FILE");
        assert!(
            outer.join(".git").is_file(),
            "the fixture must be a file, not a directory"
        );

        assert_eq!(
            find_nearest_git_root(&inner).as_deref(),
            Some(outer.as_path()),
            "a `.git` FILE marks the git root exactly as a `.git` directory does"
        );
        assert_eq!(
            find_configured_project_root(&inner).expect("resolves"),
            Some(outer),
            "git-root resolution must reach the repo root of a LINKED worktree too"
        );
    }

    #[test]
    fn a_malformed_project_root_resolution_aborts_rather_than_degrading() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("repo");
        write_project_settings(&root, r#"{"projectRootResolution":"repo-root"}"#);

        let err = find_configured_project_root(&root).expect_err("must abort");
        assert!(
            matches!(&err, SubagentError::MalformedSettings(m)
                if m.contains("projectRootResolution")
                    && m.contains("expected 'nearest' or 'git-root'")),
            "expected pi's own diagnostic, got: {err}"
        );
    }

    #[test]
    fn find_configured_project_root_is_none_outside_any_project() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bare = tmp.path().join("no-project-here");
        std::fs::create_dir_all(&bare).expect("mkdir");
        // The tempdir itself carries no `.cyrup`/`.agents`; walking to `/` finds nothing either
        // unless the host filesystem root happens to hold one, which no test box does.
        assert_eq!(find_configured_project_root(&bare).expect("resolves"), None);
    }

    #[test]
    fn discovery_is_re_scanned_per_call_not_cached() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let cfg = base_config(tmp.path());

        let before = discover_agents_all(&cfg).expect("discovery succeeds");
        assert!(before.agents.is_empty());

        write_agent(tmp.path(), "new.md", "new-agent", "added after first call");

        let after = discover_agents_all(&cfg).expect("discovery succeeds");
        assert_eq!(after.agents.len(), 1);
        assert_eq!(after.agents[0].name, "new-agent");
    }

    // -----------------------------------------------------------------------------------------
    // SUBA-086: agent diagnostics travel on the discovery result and block their own name
    // -----------------------------------------------------------------------------------------

    fn write_broken_agent(dir: &Path, file_name: &str, name: &str) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(
            dir.join(file_name),
            format!("---\nname: {name}\ndescription: d\ntimeoutMs: 30s\n---\n\nBody\n"),
        )
        .expect("write broken agent file");
    }

    const TIMEOUT_MSG: &str =
        "Agent 'worker' has invalid timeoutMs frontmatter; expected a positive integer.";

    #[test]
    fn a_malformed_project_agent_file_is_reported_by_name_and_scoped_like_upstream() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        write_broken_agent(&project, "worker.md", "worker");
        write_agent(&project, "scout.md", "scout", "still discovered");
        let cfg = AgentDiscoveryConfig {
            project_agent_dirs: vec![project.clone()],
            ..AgentDiscoveryConfig::default()
        };

        let all = discover_agents_all(&cfg).expect("discovery succeeds");
        assert!(
            all.agents.iter().all(|a| a.name != "worker"),
            "the broken file must not load"
        );
        assert!(
            all.agents.iter().any(|a| a.name == "scout"),
            "siblings keep discovering (R-SA-005)"
        );
        assert_eq!(
            all.agent_diagnostics.len(),
            1,
            "{:?}",
            all.agent_diagnostics
        );
        let diag = &all.agent_diagnostics[0];
        assert_eq!(diag.source, AgentSource::Project);
        assert_eq!(diag.name.as_deref(), Some("worker"));
        assert_eq!(diag.file_path, project.join("worker.md"));
        assert_eq!(diag.error, TIMEOUT_MSG);

        // pi `discoveryDiagnostics(sources, "user")` drops the project tier (`agents.ts:2653-2656`).
        let user_view = discover_agents(&cfg, Some(AgentReadScope::User)).expect("discovery");
        assert!(
            user_view.agent_diagnostics.is_empty(),
            "{:?}",
            user_view.agent_diagnostics
        );
        let project_view = discover_agents(&cfg, Some(AgentReadScope::Project)).expect("discovery");
        assert_eq!(project_view.agent_diagnostics.len(), 1);
    }

    #[test]
    fn a_broken_higher_tier_definition_blocks_the_valid_lower_tier_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tmp.path().join("user");
        let project = tmp.path().join("project");
        write_agent(&user, "worker.md", "worker", "valid user copy");
        write_broken_agent(&project, "worker.md", "worker");
        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![user],
            project_agent_dirs: vec![project],
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents(&cfg, None).expect("discovery");

        // Plain resolution silently lands on the user copy — the very "wrong agent runs" outcome.
        let resolution = resolve_agent_name("worker", &result.agents);
        assert!(
            matches!(resolution, AgentNameResolution::Found(a) if a.source == AgentSource::User)
        );
        let candidates = blocking_candidates("worker", &result.agents, &resolution);
        assert_eq!(candidates.len(), 1);
        let blocking =
            find_blocking_agent_diagnostic("worker", &candidates, &result.agent_diagnostics);
        assert!(
            blocking.is_some_and(|d| d.source == AgentSource::Project && d.error == TIMEOUT_MSG),
            "project (3) outranks user (2), so the diagnostic must block: {blocking:?}"
        );
    }

    #[test]
    fn a_broken_lower_tier_definition_does_not_block_the_valid_higher_tier_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let user = tmp.path().join("user");
        let project = tmp.path().join("project");
        write_broken_agent(&user, "worker.md", "worker");
        write_agent(&project, "worker.md", "worker", "valid project copy");
        let cfg = AgentDiscoveryConfig {
            user_agent_dirs: vec![user],
            project_agent_dirs: vec![project],
            ..AgentDiscoveryConfig::default()
        };
        let result = discover_agents(&cfg, None).expect("discovery");
        assert_eq!(
            result.agent_diagnostics.len(),
            1,
            "still LISTED as a diagnostic"
        );
        let resolution = resolve_agent_name("worker", &result.agents);
        let candidates = blocking_candidates("worker", &result.agents, &resolution);
        assert!(
            find_blocking_agent_diagnostic("worker", &candidates, &result.agent_diagnostics)
                .is_none(),
            "a user-tier (2) diagnostic never outranks a project-tier (3) definition"
        );
    }

    #[test]
    fn find_blocking_agent_diagnostic_with_no_candidates_returns_the_trimmed_name_match() {
        let diag = AgentDiscoveryDiagnostic {
            source: AgentSource::User,
            file_path: PathBuf::from("/u/worker.md"),
            error: "boom".to_string(),
            name: Some("worker".to_string()),
            runtime_name: None,
            package_specified: false,
            discovery_priority: None,
        };
        let diagnostics = std::slice::from_ref(&diag);
        assert!(find_blocking_agent_diagnostic("worker", &[], diagnostics).is_some());
        assert!(
            find_blocking_agent_diagnostic("  worker  ", &[], diagnostics).is_some(),
            "pi trims"
        );
        assert!(find_blocking_agent_diagnostic("other", &[], diagnostics).is_none());
        assert!(find_blocking_agent_diagnostic("worker", &[], &[]).is_none());
    }

    #[test]
    fn a_packaged_diagnostic_matches_by_runtime_name_and_gates_local_name_on_a_matching_candidate()
    {
        let diag = AgentDiscoveryDiagnostic {
            source: AgentSource::Project,
            file_path: PathBuf::from("/p/worker.md"),
            error: "boom".to_string(),
            name: Some("worker".to_string()),
            runtime_name: Some("acme.worker".to_string()),
            package_specified: true,
            discovery_priority: None,
        };
        let diagnostics = std::slice::from_ref(&diag);
        // The runtime name matches outright.
        assert!(find_blocking_agent_diagnostic("acme.worker", &[], diagnostics).is_some());
        // The bare local name matches only through a candidate carrying that exact
        // (runtimeName, localName) pair (`agents.ts:270-272`).
        assert!(find_blocking_agent_diagnostic("worker", &[], diagnostics).is_none());
        let candidate = frontmatter::parse_agent_file(
            "---\nname: worker\npackage: acme\ndescription: d\n---\n\nBody\n",
            AgentSource::User,
            Path::new("/u/worker.md"),
        )
        .expect("candidate parses");
        assert_eq!(candidate.name, "acme.worker");
        assert!(
            find_blocking_agent_diagnostic("worker", &[&candidate], diagnostics).is_some(),
            "local-name match unlocked by the candidate, and project outranks user"
        );
    }
}

#[cfg(test)]
mod home_exclusion_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    /// #84 / pi `findProjectRootCandidates`'s home stop (`agents.ts:833-854` @v0.68.0): `~/.cyrup` is
    /// user configuration, so a cwd under the home dir with no project of its own is in NO project,
    /// and a real project under the home dir is found without the home dir being added after it.
    ///
    /// Gutted by: dropping the `homes.contains(&canonical)` stop (the home dir comes back as a
    /// candidate in both cases).
    #[test]
    fn the_walk_stops_at_the_home_dir_and_never_takes_it_as_a_project() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".cyrup").join("agents")).unwrap();
        let loose = home.path().join("work").join("deep");
        std::fs::create_dir_all(&loose).unwrap();
        let project = home.path().join("proj");
        std::fs::create_dir_all(project.join(".cyrup")).unwrap();
        let inside = project.join("src");
        std::fs::create_dir_all(&inside).unwrap();

        assert_eq!(
            find_project_root_candidates_excluding(&loose, &[home.path()]),
            Vec::<PathBuf>::new(),
            "a cwd whose only config ancestor is the home dir is in no project"
        );
        assert_eq!(
            find_project_root_candidates_excluding(&inside, &[home.path()]),
            vec![project.clone()],
            "the real project is found and the walk stops before the home dir"
        );
        assert_eq!(
            find_configured_project_root_excluding(&loose, &[home.path()]).unwrap(),
            None
        );
        // Control: without the home named, the same tree DOES read the home dir as a project —
        // which is what makes the two assertions above say something.
        assert_eq!(
            find_project_root_candidates(&loose),
            vec![home.path().to_path_buf()]
        );
    }
}

#[cfg(test)]
mod agent_scan_and_exclude_dir_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;
    use crate::extension::SubagentExecutor;
    use crate::paths::Roots;

    /// A hermetic home + project pair, wired the way `discovery_config_on_disk` expects: a home
    /// holding `~/.cyrup/agents/` and a project root holding `<root>/.cyrup/agents/` (the `.cyrup`
    /// dir is what makes the upward project search stop there).
    struct Fixture {
        home: tempfile::TempDir,
        project: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let home = tempfile::tempdir().unwrap();
            let project = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(home.path().join(".cyrup").join("agents")).unwrap();
            std::fs::create_dir_all(project.path().join(".cyrup").join("agents")).unwrap();
            Self { home, project }
        }

        fn write_user_settings(&self, subagents: serde_json::Value) {
            std::fs::write(
                self.home
                    .path()
                    .join(".cyrup")
                    .join("agents")
                    .join("settings.json"),
                serde_json::json!({ "subagents": subagents }).to_string(),
            )
            .unwrap();
        }

        fn write_project_settings(&self, subagents: serde_json::Value) {
            std::fs::write(
                self.project
                    .path()
                    .join(".cyrup")
                    .join("agents")
                    .join("settings.json"),
                serde_json::json!({ "subagents": subagents }).to_string(),
            )
            .unwrap();
        }

        fn roots(&self) -> Roots {
            Roots::sandboxed(self.home.path())
        }

        fn config(&self) -> Result<AgentDiscoveryConfig, SubagentError> {
            SubagentExecutor::discovery_config_on_disk(self.project.path(), &self.roots())
        }

        fn discovered_names(&self) -> Vec<String> {
            let cfg = self.config().expect("config builds");
            discover_agents_all(&cfg)
                .expect("discovery runs")
                .agents
                .into_iter()
                .map(|a| a.name)
                .collect()
        }
    }

    fn write_agent(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(format!("{name}.md")),
            format!("---\nname: {name}\ndescription: agent {name}\n---\n\nBody\n"),
        )
        .unwrap();
    }

    /// SUBA-123a / pi `agentExclusions` (`agents.ts:2424-2431`) applied to a FILE inside a
    /// non-excluded discovery root (`inspectAgentDefinitionDirectory`, `agents.ts:1929`): the
    /// project's own `.cyrup/agents` dir is walked, but the `vendor/` subtree named by
    /// `subagents.agentExcludeDirs` is not.
    ///
    /// The entry is written relative to the SETTINGS FILE's directory, which is upstream's base
    /// (`agents.ts:2418`) — `<project>/.cyrup/agents` — so `"vendor"` names
    /// `<project>/.cyrup/agents/vendor`.
    ///
    /// Gutted by: removing the per-entry `is_excluded` check in `walk_agent_dir_into` (the vendored
    /// agent comes back), or resolving the entry against the project root instead of the settings
    /// dir (the root never matches and nothing is excluded).
    #[test]
    fn agent_exclude_dirs_hides_an_agent_under_an_excluded_root() {
        let fx = Fixture::new();
        let agents = fx.project.path().join(".cyrup").join("agents");
        write_agent(&agents, "kept");
        write_agent(&agents.join("vendor"), "vendored");
        fx.write_project_settings(serde_json::json!({ "agentExcludeDirs": ["vendor"] }));

        let names = fx.discovered_names();
        assert!(names.contains(&"kept".to_string()), "{names:?}");
        assert!(
            !names.contains(&"vendored".to_string()),
            "the excluded subtree must not be walked: {names:?}"
        );
    }

    /// The `real`-prefix arm of pi `agentExclusions` (`agents.ts:2429-2430`): the excluded root is
    /// named by its real path, but the agent is REACHED through a symlink alias that sits inside a
    /// perfectly ordinary discovery root. The written path is nowhere near the excluded root, so
    /// only canonicalisation catches it.
    ///
    /// Gutted by: dropping the realpath arm of `agent_dirs::is_excluded` — the alias is walked and
    /// the hidden agent comes back.
    #[test]
    #[cfg(unix)]
    fn agent_exclude_dirs_hides_an_agent_reached_through_a_symlink_alias() {
        let fx = Fixture::new();
        let real = tempfile::tempdir().unwrap();
        let hidden = real.path().join("hidden");
        write_agent(&hidden, "aliased");
        let agents = fx.project.path().join(".cyrup").join("agents");
        write_agent(&agents, "kept");
        std::os::unix::fs::symlink(&hidden, agents.join("alias")).unwrap();

        // Control: without the exclusion the alias IS walked, so the assertion below says something.
        fx.write_project_settings(serde_json::json!({}));
        assert!(
            fx.discovered_names().contains(&"aliased".to_string()),
            "control: the symlinked agent is discoverable when nothing excludes it"
        );

        fx.write_project_settings(
            serde_json::json!({ "agentExcludeDirs": [hidden.to_str().unwrap()] }),
        );
        let names = fx.discovered_names();
        assert!(names.contains(&"kept".to_string()), "{names:?}");
        assert!(
            !names.contains(&"aliased".to_string()),
            "the alias resolves into the excluded root: {names:?}"
        );
    }

    /// SUBA-123a / pi `settingsAgentScanDirs` + `[...extraUserAgentDirs(), ...userScanDirs.dirs,
    /// userDirOld, userDirNew]` (`agents.ts:2948,2950`): an agent reachable ONLY through a
    /// configured scan dir is discovered, at User scope.
    ///
    /// Gutted by: not prepending the expanded scan dirs in `discovery_config_on_disk` (the agent is
    /// absent), or not parsing `agentScanDirs` at all (same).
    #[test]
    fn agent_scan_dirs_adds_a_discovery_root() {
        let fx = Fixture::new();
        let extra = tempfile::tempdir().unwrap();
        let root = extra.path().join("agents");
        write_agent(&root, "scanned");
        fx.write_user_settings(serde_json::json!({ "agentScanDirs": [root.to_str().unwrap()] }));

        let names = fx.discovered_names();
        assert!(
            names.contains(&"scanned".to_string()),
            "the configured scan dir must be walked: {names:?}"
        );
        let cfg = fx.config().unwrap();
        let source = discover_agents_all(&cfg)
            .unwrap()
            .agents
            .into_iter()
            .find(|a| a.name == "scanned")
            .map(|a| a.source)
            .expect("the scanned agent is in the result");
        assert_eq!(
            source,
            AgentSource::User,
            "scan dirs are a USER-tier stream"
        );
    }

    /// pi `expandAgentScanDirPattern` (`agents.ts:2433-2458`): exactly ONE `*`, and it must be a
    /// WHOLE segment — `<base>/*/agents` expands over every child directory of `<base>`.
    ///
    /// Gutted by: treating the pattern literally (no directory named `*` exists, so nothing is
    /// found).
    #[test]
    fn agent_scan_dirs_expands_one_wildcard_segment() {
        let fx = Fixture::new();
        let base = tempfile::tempdir().unwrap();
        write_agent(&base.path().join("alpha").join("agents"), "from-alpha");
        write_agent(&base.path().join("beta").join("agents"), "from-beta");
        // A child with no `agents/` dir must simply contribute nothing, not a phantom root.
        std::fs::create_dir_all(base.path().join("gamma")).unwrap();
        let pattern = format!("{}/*/agents", base.path().to_str().unwrap());
        fx.write_user_settings(serde_json::json!({ "agentScanDirs": [pattern] }));

        let names = fx.discovered_names();
        assert!(names.contains(&"from-alpha".to_string()), "{names:?}");
        assert!(names.contains(&"from-beta".to_string()), "{names:?}");
    }

    /// The other half of `expandAgentScanDirPattern`'s wildcard rule (`agents.ts:2447`): more than
    /// one `*`, or a `*` that is only PART of a segment, yields NOTHING. Pinned so the port cannot
    /// over-deliver by reaching for a general glob library.
    ///
    /// Gutted by: dropping the `wildcards != 1` / `parts[i] != "*"` guard — both entries below then
    /// resolve and the agents come back.
    #[test]
    fn a_two_wildcard_agent_scan_dir_entry_contributes_nothing() {
        let fx = Fixture::new();
        let base = tempfile::tempdir().unwrap();
        write_agent(
            &base.path().join("a").join("b").join("agents"),
            "two-wildcards",
        );
        write_agent(
            &base.path().join("partial").join("agents"),
            "partial-segment",
        );
        let two = format!("{}/*/*/agents", base.path().to_str().unwrap());
        let partial = format!("{}/part*/agents", base.path().to_str().unwrap());
        fx.write_user_settings(serde_json::json!({ "agentScanDirs": [two, partial] }));

        let names = fx.discovered_names();
        assert!(!names.contains(&"two-wildcards".to_string()), "{names:?}");
        assert!(!names.contains(&"partial-segment".to_string()), "{names:?}");
    }

    /// R-SA-009 / pi `agents.ts:1226-1233`: a non-array `agentScanDirs` is malformed and ABORTS
    /// discovery. Before SUBA-123a serde's `#[serde(default)]` swallowed the key and the setting had
    /// no effect at all — not even a warning.
    ///
    /// Gutted by: removing the `validate_agent_dir_lists` call from `parse_subagent_settings`.
    #[test]
    fn a_non_array_agent_scan_dirs_aborts_discovery_with_upstreams_text() {
        let fx = Fixture::new();
        fx.write_project_settings(serde_json::json!({ "agentScanDirs": "not-an-array" }));
        let err = fx.config().expect_err("a non-array value must abort");
        assert!(
            err.to_string()
                .contains("invalid 'agentScanDirs'; expected an array of non-empty strings"),
            "{err}"
        );

        fx.write_project_settings(serde_json::json!({ "agentExcludeDirs": [""] }));
        let err = fx.config().expect_err("an empty-string entry must abort");
        assert!(
            err.to_string()
                .contains("invalid 'agentExcludeDirs'; expected an array of non-empty strings"),
            "{err}"
        );
    }

    /// SUBA-123b / R-SA-009 — the SETTINGS-READ half of `defaultSubagentOnlyExtensions`. The row's
    /// Verify clause is "a bad value aborts discovery with upstream's text", and upstream validates
    /// this key with the same array-of-non-empty-strings rule and the same message shape as the two
    /// dir lists (`agents.ts:1218-1225` @v0.71.0). Before this the key rode
    /// `#[serde(default)]` and a malformed value was silently discarded, which is the exact failure
    /// mode SUBA-123 was filed for — so the validator entry is as load-bearing as the merge pass
    /// that consumes the value, and it had no test.
    ///
    /// Every malformed shape upstream's `!Array.isArray(...) || some(item => typeof item !==
    /// "string" || !item.trim())` rejects is covered: a non-array, a non-string element, an empty
    /// string and a whitespace-only string.
    ///
    /// Gutted by: removing the `"defaultSubagentOnlyExtensions"` entry from
    /// `validate_agent_dir_lists`' key list.
    #[test]
    fn a_malformed_default_subagent_only_extensions_aborts_discovery_with_upstreams_text() {
        const WANT: &str =
            "invalid 'defaultSubagentOnlyExtensions'; expected an array of non-empty strings";
        for bad in [
            serde_json::json!("not-an-array"),
            serde_json::json!(7),
            serde_json::json!({ "a": "b" }),
            serde_json::json!([""]),
            serde_json::json!(["   "]),
            serde_json::json!(["./ok.ts", 7]),
            serde_json::json!(["./ok.ts", null]),
        ] {
            let fx = Fixture::new();
            fx.write_project_settings(serde_json::json!({
                "defaultSubagentOnlyExtensions": bad.clone()
            }));
            let err = fx
                .config()
                .expect_err(&format!("{bad} must abort discovery"));
            assert!(err.to_string().contains(WANT), "{bad}: {err}");

            // The same malformed value at the USER scope aborts too — both scopes run through
            // `read_subagent_settings_file`.
            let fx = Fixture::new();
            fx.write_user_settings(serde_json::json!({
                "defaultSubagentOnlyExtensions": bad.clone()
            }));
            let err = fx
                .config()
                .expect_err(&format!("{bad} at user scope must abort discovery"));
            assert!(err.to_string().contains(WANT), "{bad}: {err}");
        }

        // A well-formed value is accepted, so the assertions above are about the SHAPE and not
        // about the key being rejected outright.
        let fx = Fixture::new();
        fx.write_project_settings(serde_json::json!({
            "defaultSubagentOnlyExtensions": ["./ok.ts"]
        }));
        fx.config().expect("a valid list is accepted");
    }

    /// SUBA-123b — the trim (`agents.ts:1224`: `.map((item) => item.trim())`). Upstream stores the
    /// TRIMMED entries, and the stored value is what `applySubagentDefaultSubagentOnlyExtensions`
    /// copies onto every agent that declares no list of its own — so an untrimmed entry would reach
    /// the child's extension resolver as a different path from the same text written without the
    /// stray space. Note that a whitespace-ONLY entry never gets here: the validator above rejects
    /// it, exactly as upstream's `!item.trim()` does.
    ///
    /// Gutted by: deleting the `default_subagent_only_extensions` trim block in
    /// `parse_subagent_settings`.
    #[test]
    fn default_subagent_only_extensions_entries_are_stored_trimmed() {
        let settings = parse_subagent_settings(Some(&serde_json::json!({
            "defaultSubagentOnlyExtensions": ["  ./a.ts", "./b.ts\t", " ./c.ts "]
        })))
        .expect("valid list parses");
        assert_eq!(
            settings.default_subagent_only_extensions,
            Some(vec![
                "./a.ts".to_string(),
                "./b.ts".to_string(),
                "./c.ts".to_string()
            ])
        );
    }

    /// The POSITION of the scan dirs in the user list, which decides who wins a same-name collision
    /// under R-SA-002's last-directory-scanned-wins: upstream orders them
    /// `[...extraUserAgentDirs(), ...userScanDirs.dirs, userDirOld, userDirNew]`
    /// (`agents.ts:2950`), so an extra dir loses to a scan dir, which loses to the user's own dirs.
    ///
    /// Gutted by: appending the scan dirs, or prepending them ahead of the extras — either way the
    /// ordering assertion fails.
    #[test]
    fn a_scan_dir_sits_after_the_extras_and_before_the_ordinary_user_dirs() {
        let fx = Fixture::new();
        let extra = tempfile::tempdir().unwrap();
        let scan = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(scan.path().join("agents")).unwrap();
        let scan_dir = scan.path().join("agents");
        fx.write_user_settings(
            serde_json::json!({ "agentScanDirs": [scan_dir.to_str().unwrap()] }),
        );
        let roots = fx
            .roots()
            .with_extra_agent_dirs(vec![extra.path().to_path_buf()]);
        let cfg = SubagentExecutor::discovery_config_on_disk(fx.project.path(), &roots).unwrap();

        let extra_at = cfg
            .user_agent_dirs
            .iter()
            .position(|d| d == extra.path())
            .expect("extra dir present");
        let scan_at = cfg
            .user_agent_dirs
            .iter()
            .position(|d| d == &scan_dir)
            .expect("scan dir present");
        let ordinary_at = cfg
            .user_agent_dirs
            .iter()
            .position(|d| d.starts_with(fx.home.path()))
            .expect("an ordinary user dir present");
        assert!(
            extra_at < scan_at && scan_at < ordinary_at,
            "{:?}",
            cfg.user_agent_dirs
        );
    }
}

#[cfg(test)]
mod subagent_settings_census_tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )]

    use super::*;

    /// SUBA-123c — the mechanism the row asks for: a TOP-LEVEL `subagents.<key>` no reader consumes
    /// is reported, so the next unported key warns instead of vanishing.
    ///
    /// Before this, `override_key_warnings` returned early unless `subagents.agentOverrides` was an
    /// object and censused only the entries inside it, so `{"subagents":{"notAKey":1}}` produced
    /// NOTHING — which is exactly how `agentScanDirs`, `agentExcludeDirs` and
    /// `defaultSubagentOnlyExtensions` sat unported and unreported.
    ///
    /// Gutted by: removing the top-level census pass — `warnings` comes back empty.
    #[test]
    fn an_unknown_top_level_subagents_key_warns() {
        let raw = serde_json::json!({ "notAKey": 1 });
        let settings = parse_subagent_settings(Some(&raw)).expect("non-fatal");
        assert_eq!(
            settings.warnings,
            vec!["subagents.notAKey is not a subagent settings key (ignored)".to_string()]
        );
    }

    /// The other half: an upstream key this port declares UNPORTED is named as such, with its
    /// landing, rather than being reported as a typo. `agentOverridesByProvider` is pi's per-provider
    /// override tier (`agents.ts:1247`, `selectProviderOverrides` at `:2933`), which this port does
    /// not model at all.
    #[test]
    fn an_unported_upstream_subagents_key_names_its_landing() {
        let raw = serde_json::json!({ "agentOverridesByProvider": { "openai": {} } });
        let settings = parse_subagent_settings(Some(&raw)).expect("non-fatal");
        assert_eq!(settings.warnings.len(), 1, "{:?}", settings.warnings);
        assert!(
            settings.warnings[0]
                .starts_with("subagents.agentOverridesByProvider is not supported by this port ("),
            "{:?}",
            settings.warnings
        );
        assert!(
            settings.warnings[0].ends_with("); it has no effect"),
            "{:?}",
            settings.warnings
        );
    }

    /// No false positives: every key this port really reads — including the three SUBA-123a/123b
    /// added, the two `skip_deserializing` ones populated from the raw value, and the three read by
    /// OTHER modules off the same block — must census clean.
    ///
    /// Gutted by: building the known set from `struct_fields` alone (the five non-serde keys are
    /// reported as typos and every real settings file grows spurious warnings).
    #[test]
    fn a_ported_top_level_subagents_key_does_not_warn() {
        let raw = serde_json::json!({
            "defaultModel": "openai/gpt-5",
            "defaultProvider": "openai",
            "defaultThinking": "low",
            "defaultExtensions": ["./a.ts"],
            "defaultSubagentOnlyExtensions": ["./b.ts"],
            "agentScanDirs": ["/tmp/agents"],
            "agentExcludeDirs": ["/tmp/agents/vendor"],
            "disableBuiltins": false,
            "disableThinking": false,
            "maxThinking": "high",
            "modelScope": { "allow": ["openai/gpt-5"] },
            "projectRootResolution": "nearest",
            "machines": {},
            "watchdog": { "enabled": true },
            "agentOverrides": {}
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("all keys are read");
        assert!(settings.warnings.is_empty(), "{:?}", settings.warnings);
    }

    // -----------------------------------------------------------------------------------------
    // MERGE-NORM — `agentOverrides.<name>.allowedAgents` / `.tools` are normalized at PARSE time,
    // exactly where pi normalizes them (`agents.ts:1132`, `:1140-1141` @v0.71.0).
    // -----------------------------------------------------------------------------------------

    #[test]
    fn an_override_allowed_agents_list_is_normalized_at_parse_time() {
        // pi: `parseOverrideStringArrayOrFalse` trims and drops empties, then
        // `normalizeCapabilityCeilingAllowedAgents` dedups and sorts. All four transforms are
        // observable in one list, and none of them happened before this change: the settings value
        // travelled verbatim to the ceiling encoder.
        let raw = serde_json::json!({
            "agentOverrides": {
                "scout": { "allowedAgents": ["reviewer", "  planner  ", "reviewer", "   ", ""] }
            }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("a valid override parses");
        let delta = settings.overrides.get("scout").expect("scout override");
        match &delta.allowed_agents {
            OverrideField::Value(names) => assert_eq!(
                names,
                &vec!["planner".to_string(), "reviewer".to_string()],
                "trimmed, empties dropped, deduplicated and sorted"
            ),
            other => panic!("expected a value, got {other:?}"),
        }
    }

    #[test]
    fn an_override_allowed_agents_entry_outside_the_ceiling_grammar_refuses_the_settings_file() {
        // The REFUSAL half. pi throws out of `parseBuiltinOverrideEntry`, which aborts the settings
        // read; cyrup's equivalent is R-SA-009's `MalformedSettings`, carrying the ceiling's own
        // verbatim message — the same one the agent-file arm (`frontmatter.rs`) already raises.
        let raw = serde_json::json!({
            "agentOverrides": { "scout": { "allowedAgents": ["rev iewer"] } }
        });
        let err = parse_subagent_settings(Some(&raw)).expect_err("an invalid name is refused");
        match err {
            SubagentError::MalformedSettings(message) => assert_eq!(
                message,
                "Invalid capability ceiling allowedAgents entry 'rev iewer'."
            ),
            other => panic!("expected MalformedSettings, got {other:?}"),
        }
    }

    #[test]
    fn an_override_allowed_agents_false_still_clears_and_is_not_normalized() {
        // pi's `allowedAgents === false ? false : normalize(...)` — the clear arm never reaches the
        // normalizer, so the refusal added above must not swallow it.
        let raw = serde_json::json!({
            "agentOverrides": { "scout": { "allowedAgents": false } }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("a clear parses");
        let delta = settings.overrides.get("scout").expect("scout override");
        assert!(matches!(delta.allowed_agents, OverrideField::ExplicitClear));
    }

    #[test]
    fn an_override_tools_list_is_trimmed_before_it_is_classified() {
        // pi `parseToolsOverride` -> `parseOverrideStringArrayOrFalse` (`agents.ts:970`, `:948`):
        // trim each entry, drop the ones that trim to empty, THEN let `splitToolList` classify.
        // `" mcp:srv.tool "` is the entry that proves the ORDER matters: classified before the
        // trim it is a builtin named `" mcp:srv.tool "`, which matches no tool at all.
        let raw = serde_json::json!({
            "agentOverrides": {
                "scout": { "tools": ["  read  ", "", "   ", " mcp:srv.tool ", "mcp:"] }
            }
        });
        let settings = parse_subagent_settings(Some(&raw)).expect("a valid tools override parses");
        let delta = settings.overrides.get("scout").expect("scout override");
        match &delta.tools {
            ToolsOverrideField::Value(tools) => assert_eq!(
                tools,
                &vec![
                    ToolRef::Builtin("read".to_string()),
                    ToolRef::Mcp("srv.tool".to_string()),
                    // `"mcp:"` is a NON-EMPTY raw entry upstream keeps; `slice(4)` leaves `""`.
                    ToolRef::Mcp(String::new()),
                ]
            ),
            other => panic!("expected a value, got {other:?}"),
        }
    }

    #[test]
    fn the_tools_overrides_three_non_list_arms_survive_normalization() {
        // `false` (the EMPTY allowlist) and `"inherit"` (no allowlist) are opposites, and `Unset`
        // is neither — none of the three goes through the list normalization above.
        for (json, expected) in [
            (serde_json::json!(false), ToolsOverrideField::ExplicitClear),
            (serde_json::json!("inherit"), ToolsOverrideField::Inherit),
        ] {
            let raw = serde_json::json!({
                "agentOverrides": { "scout": { "tools": json } }
            });
            let settings = parse_subagent_settings(Some(&raw)).expect("parses");
            let delta = settings.overrides.get("scout").expect("scout override");
            assert_eq!(delta.tools, expected);
        }
        let raw = serde_json::json!({ "agentOverrides": { "scout": { "model": "m" } } });
        let settings = parse_subagent_settings(Some(&raw)).expect("parses");
        let delta = settings.overrides.get("scout").expect("scout override");
        assert_eq!(delta.tools, ToolsOverrideField::Unset);
    }
}
