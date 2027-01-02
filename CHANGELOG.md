# Changelog

All notable changes to cyrup are recorded here. Each released version gets a `## x.y.z` section;
the newest is first. `/changelog` renders this file inside the agent, and a new entry raises the
"What's New" notice on the next start.

## 0.4.0 - 2027-01-02

### Added

- cyrup speaks the draft of version 2 of the Agent Client Protocol to an editor that asks for it, as
  an experiment. Every other editor gets version 1 as before.

### Changed

- An editor that names a session that is gone gets the protocol's own error for it, `-32002` with the
  session's ID, instead of `-32602`. The sentence is the same.
- `session/list` refuses a cursor that it did not give, instead of starting at the first page again.
- cyrup offers the sign-in in a terminal only to an editor that says it can open one.

### Fixed

- A chat that an editor opened and left for another one before its first message is still there, with its
  model and thinking level.
- A stop that an editor sends right after a message is no longer lost while cyrup opens the chat or
  names it.

## 0.3.0 - 2026-12-31

### Editors

- An editor can give a chat its own instructions, after cyrup's or in their place, and say when the
  chat is compacted, also while it is open. It can ask what fills the context.
- `CYRUP_MCP_DIRECT_ONLY=1` gives the model the tools of MCP servers without the `mcp` tool, and
  `CYRUP_ACP_COMMANDS` names the `/` commands that an editor gets.
- An editor's chat looks for new model lists at start, as the terminal does.
  `CYRUP_NO_PACKAGE_INSTALL=1` turns off the download of missing packages alone.
- A question for permission says what kind of tool it is about, and shows the change that an `edit` or
  `write` would make.
- An editor that shows subagents gets each one as a session of its own, with its steps, its questions
  for permission and its cost, and can stop one while the others go on. The question of a subagent
  names its tool call in every editor.
- The subagents of an editor's chat have the editor's MCP servers and instructions, and not the tools
  that the editor turned off. An editor can send its own agents, in the place of all others.
- An editor can send a message while cyrup works. The model reads it after the tools that it has
  started, and answers it in the same turn.
- An editor can branch a chat after any of its answers. The new chat knows nothing that came later, and
  the old one stays as it is.
- An editor can ask how each MCP server is doing, and let the user sign in to one. It can send the
  client ID and the secret that a service needs.
- `-e builtin:permission-system` and `-e builtin:subagents` keep these two under `--no-extensions`.

### Fixed

- On macOS, a request to an MCP server with a `requestHeadersCommand` no longer fails now and then
  because a process of that command had just ended.
- When several subagents ask for permission at once, a question no longer comes back after its answer,
  and none is refused without a question.
- `--no-extensions` leaves out Flux too, as its documentation said.
- An editor hears that a page of an MCP server is done also when the server closes first.
- With `CYRUP_MCP_DIRECT_ONLY=1`, an MCP server that could not be reached once is tried again in the
  next session.
- An editor that takes notices hears that the model of an old chat is gone, and which one cyrup uses in
  its place.

## 0.2.0 - 2026-12-31

The first version with programs to download, for macOS, Linux and Windows.

### Editors

- An editor that speaks the Agent Client Protocol gets cyrup's current protocol: thinking level and
  model as options, a command's output in every client, the context window, and the chat's title.
- cyrup uses the MCP servers that an editor sends with a session, and shows what they say while a
  tool runs: progress, forms and sign-in pages. `CYRUP_NO_MCP_FILES=1` leaves out every other one.
- A question for permission carries the tool call that it is about.
- An error of a model provider is told as a sentence. A chat reopens on the model it was left on.

### Windows

- All tests run on Windows, and what failed there is fixed. The main ones: permission rules for paths
  with a drive, subagents in a git worktree, programs such as `claude.cmd`, and links to files.
- Stopping a command also stops what it started.

### Subagents

- Output survives when a subagent ends abnormally. A message that arrives during a run ends a wait
  for background subagents, and such a wait names exactly the runs it was asked about.
- The watchdog's reviewer sees the changes, keeps to its scope, and can ask the main session.

### MCP, providers and extensions

- Every wait for an MCP server is bounded by that server's own limit. Sign-in and shutdown finish.
- An extension can add to a built-in provider, and can render a tool that it did not register.
- `/login` and `/model` show more of what a provider offers.

## 0.1.0 - 2026-10-11

The first versioned pre-release. Development began 2026-08-27; this entry covers 521 commits
across 149 merged pull requests.

cyrup is a coding agent in Rust: one static binary, 40 model providers, and extensions that run as
sandboxed WebAssembly components. It follows the design of the
[Pi](https://github.com/earendil-works/pi) agent harness — a minimal core, everything-is-an-extension,
an agent that can extend itself — rebuilt on a Rust backbone across 33 crates.

### Working end to end

- The agent loop, the provider layer and the tool set.
- The session tree, with fork, clone and resume.
- The terminal interface, in both the inline viewport and the alternate screen.
- The extension host, with native and WebAssembly guests.
- All five run modes.
- The MCP client and the ACP adapter.
- The `workflowScript` runtime.
- Background and remote subagent delegation.
- The herdr integration.

### Parity method

cyrup is a port, so its behaviour is adjudicated against its upstreams rather than designed from
scratch. Divergences are tracked as a ledger of behavioural differences under
[`docs/gap-analysis/`](docs/gap-analysis), each entry carrying the upstream citation it was measured
against and the test that proves its closure. 1,124 entries are closed. Where cyrup and an upstream
disagree, the upstream is treated as correct unless the divergence is recorded, with a reason, as a
`[CYRUP-DELTA]` in the source.

Upstream citations in the source name the exact TypeScript file and line each behaviour came from,
so a reader can check the port against the original.
