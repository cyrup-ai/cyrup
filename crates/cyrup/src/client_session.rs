//! Hands what an editor gave a chat on to the chat's subagents (`docs/guide/guides/zed-acp.md`,
//! "Subagents").
//!
//! [CYRUP-DELTA] pi's subagents run in its own process, and pi has no editor that gives servers or
//! instructions. cyrup's are processes of their own, which start from the configuration files, and
//! would have neither the editor's servers nor its limits: a chat with only the editor's tools
//! started subagents with all of cyrup's.
//!
//! The chat writes a [`ClientSession`] to a file that only the user can read, and names the file in
//! the environment of the processes that run subagents ([`CLIENT_SESSION_VAR`]). The values are not in
//! the environment itself, because the headers and the environment of a server are often secret, and
//! each program that a subagent runs would inherit them.
//!
//! A subagent that cannot read the file does not start. Without it, it would have tools that the
//! editor turned off.

use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::Context as _;
use cyrup_acp::ClientInstructions;
use cyrup_config::env::CLIENT_SESSION_VAR;
use cyrup_session_svc::SessionConfig;
use serde::{Deserialize, Serialize};

use crate::session_launch::McpServers;

/// The agents that an editor gives a chat, by name. Empty leaves cyrup its own.
pub type Agents = Vec<(String, serde_json::Value)>;

/// What a subagent has to have of its chat.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ClientSession {
    servers: McpServers,
    instructions: Option<Instructions>,
    no_extensions: bool,
    /// The `-e builtin:<name>` of the chat that a subagent would not have by itself.
    builtins: Vec<PathBuf>,
    /// The tools that the chat does not have.
    excluded: Vec<String>,
    /// The editor's agents, which a subagent that starts subagents needs too.
    agents: Agents,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Instructions {
    Append(String),
    Override(String),
}

impl ClientSession {
    /// What to hand on of a chat with this configuration, whose `-e builtin:<name>` are still in it.
    #[must_use]
    pub fn of(
        config: &SessionConfig,
        servers: &McpServers,
        instructions: Option<ClientInstructions>,
        agents: Agents,
    ) -> Self {
        let kept = |path: &&PathBuf| {
            // A subagent has these by itself, or is not to have them.
            let own = ["builtin:permission-system", "builtin:subagents"];
            path.to_str().is_some_and(|path| {
                path.starts_with(cyrup_resources::package::manifest::BUILTIN_PATH_PREFIX)
                    && !own.contains(&path)
            })
        };
        let mut excluded = config.exclude_tools.clone();
        if config.no_tools.is_some() || config.tools.is_some() {
            let kept = config.tools.as_deref().unwrap_or_default();
            let all = cyrup_tools::registry::BUILTIN_NAMES.iter();
            let gone = all.filter(|name| !cyrup_core::tool_name_matches(kept, name));
            excluded.extend(gone.map(ToString::to_string));
        }
        Self {
            servers: servers.clone(),
            instructions: instructions.map(|instructions| match instructions {
                ClientInstructions::Append(text) => Instructions::Append(text),
                ClientInstructions::Override(text) => Instructions::Override(text),
            }),
            no_extensions: config.no_extensions,
            builtins: config
                .extra_extension_paths
                .iter()
                .filter(kept)
                .cloned()
                .collect(),
            excluded,
            agents,
        }
    }

    /// Whether the editor gave the chat nothing that a subagent lacks.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// What this process was started with, if it runs a subagent of an editor's chat.
    ///
    /// # Errors
    ///
    /// When there should be something, and it cannot be read.
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(path) = std::env::var_os(CLIENT_SESSION_VAR).filter(|path| !path.is_empty())
        else {
            return Ok(None);
        };
        Self::read(Path::new(&path)).map(Some).context(
            "cannot read what the editor gave the chat of this subagent, which may be closed",
        )
    }

    fn read(path: &Path) -> anyhow::Result<Self> {
        let mut session: Self = serde_json::from_slice(&fs::read(path)?)?;
        for server in session.servers.values_mut() {
            server.literal = true;
        }
        Ok(session)
    }

    /// Put the limits and instructions into the configuration of a subagent, and give its servers
    /// and agents.
    #[must_use]
    pub fn apply(self, config: &mut SessionConfig) -> (McpServers, Agents) {
        config.no_extensions |= self.no_extensions;
        for path in self.builtins {
            if !config.extra_extension_paths.contains(&path) {
                config.extra_extension_paths.push(path);
            }
        }
        config.exclude_tools.extend(self.excluded);
        match self.instructions {
            // The agent's own instructions are in the place of cyrup's already.
            Some(Instructions::Override(text)) if config.system_prompt.is_none() => {
                config.system_prompt = Some(text);
            }
            Some(Instructions::Append(text) | Instructions::Override(text)) => {
                config.client_instructions = Some(text);
            }
            None => {}
        }
        (self.servers, self.agents)
    }
}

/// The files of one process, which are gone when it ends.
///
/// Its folder has a lock that the process holds. A process that was killed leaves its folder, and the
/// next one that makes a folder removes each whose lock is free.
#[derive(Debug)]
pub struct ClientSessionFiles {
    dir: PathBuf,
    /// Kept open for its lock.
    _lock: File,
    next: AtomicU64,
}

const LOCK: &str = "lock";

impl ClientSessionFiles {
    /// A folder of its own below `agent_dir`.
    ///
    /// # Errors
    ///
    /// When it cannot be made.
    pub fn new(agent_dir: &Path) -> std::io::Result<Self> {
        let all = agent_dir.join("subagents").join("client-sessions");
        fs::create_dir_all(&all)?;
        sweep(&all);
        let dir = tempfile::Builder::new().prefix("").tempdir_in(&all)?.keep();
        let lock = File::create(dir.join(LOCK))?;
        lock.lock()?;
        Ok(Self {
            dir,
            _lock: lock,
            next: AtomicU64::new(0),
        })
    }

    /// Write what a chat hands on, and give the file's path.
    ///
    /// # Errors
    ///
    /// When it cannot be written.
    pub fn write(&self, session: &ClientSession) -> std::io::Result<PathBuf> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let path = self.dir.join(format!("{number}.json"));
        let mut options = File::options();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&path)?
            .write_all(&serde_json::to_vec(session)?)?;
        Ok(path)
    }
}

impl Drop for ClientSessionFiles {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn sweep(all: &Path) {
    for entry in fs::read_dir(all).into_iter().flatten().flatten() {
        // Without a lock file it is one that is being made.
        if let Ok(lock) = File::open(entry.path().join(LOCK))
            && lock.try_lock().is_ok()
        {
            drop(lock);
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use cyrup_session_svc::NoTools;

    fn config() -> SessionConfig {
        SessionConfig::new(PathBuf::from("/project"), PathBuf::from("/agent"))
    }

    fn chat() -> ClientSession {
        let server = serde_json::json!({ "docs": { "command": "docs", "env": { "KEY": "$A" } } });
        let servers: McpServers = serde_json::from_value(server).unwrap();
        let mut config = config();
        config.no_extensions = true;
        config.no_tools = Some(NoTools::Builtin);
        config.exclude_tools = vec!["mine".to_string()];
        let builtins = ["builtin:mcp", "builtin:subagents", "/an/extension"];
        config.extra_extension_paths = builtins.map(PathBuf::from).to_vec();
        ClientSession::of(
            &config,
            &servers,
            Some(ClientInstructions::Append("Be brief.".to_string())),
            vec![(
                "scout".to_string(),
                serde_json::json!({ "description": "Looks" }),
            )],
        )
    }

    #[test]
    fn a_subagent_gets_what_the_chat_has() {
        let dir = tempfile::tempdir().unwrap();
        let files = ClientSessionFiles::new(dir.path()).unwrap();
        let path = files.write(&chat()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let mut config = config();
        let (servers, agents) = ClientSession::read(&path).unwrap().apply(&mut config);
        assert_eq!(agents, chat().agents);
        let server = servers.get("docs").unwrap();
        assert!(server.literal, "its values are not a user's configuration");
        assert_eq!(server.env.as_ref().unwrap()["KEY"], "$A");
        assert!(config.no_extensions);
        assert_eq!(config.extra_extension_paths, [PathBuf::from("builtin:mcp")]);
        for gone in ["mine", "read", "bash", "write"] {
            assert!(
                config.exclude_tools.iter().any(|name| name == gone),
                "{gone}"
            );
        }
        assert_eq!(config.client_instructions.as_deref(), Some("Be brief."));

        drop(files);
        assert!(!path.exists());
        assert!(ClientSession::read(&path).is_err());
    }

    #[test]
    fn a_list_of_tools_turns_off_the_others() {
        let mut config = config();
        config.tools = Some(vec!["read".to_string(), "subagent".to_string()]);
        let session = ClientSession::of(&config, &McpServers::default(), None, Vec::new());
        assert!(!session.excluded.iter().any(|name| name == "read"));
        assert!(session.excluded.iter().any(|name| name == "bash"));
    }

    #[test]
    fn a_chat_like_any_other_hands_nothing_on() {
        assert!(!chat().is_empty());
        let mut config = config();
        config.extra_extension_paths = vec![PathBuf::from("builtin:subagents")];
        let session = ClientSession::of(&config, &McpServers::default(), None, Vec::new());
        assert!(session.is_empty());
    }

    #[test]
    fn instructions_in_the_place_of_cyrups_do_not_replace_the_agents() {
        let session = || ClientSession {
            instructions: Some(Instructions::Override("Mine.".to_string())),
            ..ClientSession::default()
        };
        let mut plain = config();
        let _ = session().apply(&mut plain);
        assert_eq!(plain.system_prompt.as_deref(), Some("Mine."));

        let mut agent = config();
        agent.system_prompt = Some("You review.".to_string());
        let _ = session().apply(&mut agent);
        assert_eq!(agent.system_prompt.as_deref(), Some("You review."));
        assert_eq!(agent.client_instructions.as_deref(), Some("Mine."));
    }

    #[test]
    fn only_the_files_of_a_process_that_ended_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let running = ClientSessionFiles::new(dir.path()).unwrap();
        let kept = running.write(&chat()).unwrap();
        let killed = ClientSessionFiles::new(dir.path()).unwrap();
        let left = killed.write(&chat()).unwrap();
        killed._lock.unlock().unwrap();
        std::mem::forget(killed);

        let _next = ClientSessionFiles::new(dir.path()).unwrap();
        assert!(kept.exists());
        assert!(!left.exists());
    }
}
