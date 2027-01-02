# Zed and other ACP editors

cyrup speaks the [Agent Client Protocol](https://agentclientprotocol.com) over stdio, so an editor
that supports ACP can drive it the way it drives any other agent. Zed is the reference client. This
page covers the flag, the Zed configuration, and what works today.

## The flag

```sh
cyrup --acp
```

`--acp` is shorthand for `--mode acp`. cyrup then reads JSON-RPC 2.0 requests on stdin and writes
responses and notifications on stdout.

You do not normally run this yourself. The editor launches cyrup as a child process and owns both
pipes. Running `cyrup --acp` in a terminal leaves it waiting for a JSON-RPC frame that never
arrives.

ACP mode is checked before every other mode, so an editor launching cyrup with pipes on both ends
never falls through to print mode.

## Configuring Zed

Open `settings.json` with **zed: open settings** from the command palette, and add an entry under
`agent_servers`:

```json
{
  "agent_servers": {
    "cyrup": {
      "command": "/usr/local/bin/cyrup",
      "args": ["--acp"],
      "env": {}
    }
  }
}
```

Use the absolute path to the binary. `which cyrup` will tell you where it is. A bare `cyrup` works
only if Zed's environment has it on `PATH`, which is not always the shell `PATH` you see in a
terminal.

Open the agent panel, choose **External Agent**, and pick `cyrup`. Zed spawns the process and
bridges ACP over stdio.

To run cyrup against a specific directory regardless of which project is open, add `cwd`:

```json
{
  "agent_servers": {
    "cyrup": {
      "command": "/usr/local/bin/cyrup",
      "args": ["--acp"],
      "env": {},
      "cwd": "/path/to/project"
    }
  }
}
```

Without `cwd`, the editor passes the project directory when it creates a session.

## Credentials

Creating a session does not need credentials. Sending a prompt does. If no provider is configured,
the prompt fails with an `auth_required` error rather than a crash. An editor that says it can open a
terminal offers one method, *Launch cyrup in the terminal*, which runs:

```sh
cyrup --terminal-login
```

That command requires a real terminal — both stdin and stdout must be a TTY. When the editor cannot
give it one, cyrup prints:

```
cyrup: --terminal-login needs an interactive terminal (stdin and stdout must both be a TTY).
Run `cyrup` yourself in a terminal and use /login to configure credentials.
```

Do that once and the credentials are shared with the ACP host. See
[Connect a provider](../getting-started/authenticate.md).

## Thinking levels

Each session exposes six modes through ACP's mode selector, which Zed renders as a dropdown:

| Mode | |
|---|---|
| `off` | No thinking budget |
| `minimal` | |
| `low` | |
| `medium` | The default |
| `high` | |
| `max` | |

An editor that announces support for config options gets the level there instead, next to the model,
and no modes.

Changing the mode in the editor applies to the next prompt. More in
[Models and thinking](models.md).

## Slash commands

cyrup advertises its commands to the client when the session opens, so they appear in the editor's
command palette. The built-in set is `compact`, `autocompact`, `export`, `session`, `name`,
`steering`, `follow-up`, `mcp` and `mcp-auth`. Installed skills and prompt templates are advertised
alongside them — a project with Flux installed also lists `flux/status`, `flux/commit` and the rest.

## What you get

Everything the terminal interface gives you, inside the editor:

- **The built-in tools** — `read`, `write`, `edit`, `bash`, `powershell`, `grep`, `find`, `ls` — with
  the defaults of every other mode (`read`, `bash`, `edit` and `write` are on, see
  [Tools and permissions](tools-and-permissions.md#the-built-in-tools)), each call shown with its name as it runs,
  and file edits rendered as diffs in the editor's own review UI.
- **Permission prompts** raised through `session/request_permission`, so you approve a command in
  the editor rather than in a terminal you cannot see. A question about `edit` or `write` shows the
  change as a diff before it is made.
- **Codemode scripts as one tool call.** With the [`codemode`](codemode.md#what-you-see) tool on, a
  script is a single tool call in the editor: the calls it makes are not listed, its progress is
  shown as raw JSON, and a call that needs approval arrives as a permission request ending
  `(from codemode script)`.
- **The same session tree.** Sessions created here are the JSONL sessions the TUI reads. Start in
  Zed, pick it up later with `cyrup --continue`.
- **Session management** — `session/list`, `session/load`, `session/resume`, `session/close` and
  `session/delete` — so the editor can show your history and pick up any of it. `session/resume`
  continues a session without sending its history again. `session/close` ends a session and keeps
  its file.
- **Status kept out of the answer.** An editor that announces support for notices gets retries,
  warnings and startup information as notices, and one that announces support for compaction sees
  a compaction start, finish or fail. Other editors get both as text, as before.
- **Terminal output streamed live** as commands run, not just at the end.
- **The editor's MCP servers.** cyrup connects to the stdio and HTTP servers that the editor sends
  with a session, see [below](#mcp-servers).
- **Cancellation** that actually stops the run, wired to the editor's stop button.
- **Each subagent as a conversation of its own.** With [subagents](../extensions/subagents.md) on, an
  editor that shows subagents gets the steps, questions and cost of each one, and can stop one while
  the others go on.

## MCP servers

A session has the MCP servers that the editor sends with it, and the ones from your own MCP
configuration files, such as `~/.cyrup/agent/mcp.json` and `.mcp.json` in the project. If both name
a server alike, the editor's is used. Its values are used exactly as they are sent: no `${VAR}` and
no `!command` is resolved in them. cyrup has no support for servers over SSE.

While a tool of a server runs, its progress is shown with the tool call. When a server asks for
input, an editor that has forms shows all fields at once. When a server needs you to sign in, or to
open a page, an editor that can open pages asks you first. Other editors get one question at a time,
and cyrup opens the browser itself.

[Subagents](../extensions/subagents.md) have the editor's servers too, by the same rules as those
from a file. An agent whose definition lists its `tools` has only the ones in the list.

For the authors of an editor:

- **Only your servers.** Start cyrup with `CYRUP_NO_MCP_FILES=1`, and it reads no MCP file at all,
  neither the user's nor the project's.
- **A longer time limit.** cyrup ends a call that got neither an answer nor progress for a minute.
  A server can have another limit, in milliseconds, in its `_meta`:

  ```json
  { "name": "build", "command": "/opt/build-mcp", "args": [], "env": [],
    "_meta": { "cyrup": { "requestTimeoutMs": 3600000 } } }
  ```

- **How a server is doing.** cyrup connects the servers by itself. `_cyrup/session/mcp_servers` with a
  `sessionId` waits until it has tried, and answers with each server of the session, also those from
  the user's files:

  ```json
  { "servers": [{ "name": "build", "status": "idle" },
                { "name": "docs", "status": "failed", "error": "connection refused" }] }
  ```

  An `idle` server works. cyrup knows its tools, and connects it again when the model uses one. The
  others are `connected`, `needsAuth` and `disabled`.
- **Sign-ins.** `_cyrup/session/mcp_sign_in` with a `sessionId` and the `name` of a server opens the
  service's page as `/mcp-auth` does, and answers as above for this server once the user is done, or
  with an error. That can take minutes. When a service knows no client that it did not register by hand,
  send yours with the server. The values are used as they are, and all but `clientId` are optional:

  ```json
  { "type": "http", "name": "docs", "url": "https://docs.example/mcp", "headers": [],
    "_meta": { "cyrup": { "oauth": { "clientId": "…", "clientSecret": "…", "scope": "read",
      "redirectUri": "http://127.0.0.1:4000/callback" } } } }
  ```

  `clientName` is the name that cyrup registers with, when it registers itself.
- **Forms and pages.** Advertise `elicitation.form` and `elicitation.url` in `clientCapabilities`.
  cyrup then sends `elicitation/create` for a server's form, for a page that a server wants to show,
  and for a sign-in, and `elicitation/complete` when a page has done its work. The fields of a form
  come in alphabetical order, because ACP keeps no other.
- **Which chat and which call.** Each `tools/call` has the id of the ACP tool call in
  `_meta["pi-mcp-adapter/toolCallId"]`. A server that the editor sent also gets the session's id, in
  `_meta["cyrup/sessionId"]`. No other server is told that one. When a subagent calls, that is its own
  session, or the chat's if you do not show subagents or it runs in the background.
- **Another list for an open session.** Send `session/resume` for it with the new list. The
  conversation goes on, a server that is no longer in the list is stopped, and a new one is started.
  Do it between two prompts, because it ends the one that is running.

## For the authors of an editor

An editor can decide what the model is told and which tools it has, and learn what fills the
context. All of this is for one session, and each request that opens the session says it again.

**Instructions.** `session/new`, `session/load` and `session/resume` take the protocol's
`systemPrompt`, in both modes. `append` puts your text after cyrup's own instructions and after the
user's `APPEND_SYSTEM.md`. `override` puts it in the place of cyrup's own instructions; the
project's context files, the skills and the working directory are still told. A mode or a kind of
content that cyrup does not know is an error, and no session is opened.

**When to compact.** cyrup compacts a chat when the context window is full but for a reserve. To
have that happen earlier, send a share of the window, a number of tokens, or both, in `_meta`. The
lower limit counts:

```json
{ "_meta": { "cyrup": { "compactAt": { "percent": 80, "tokens": 225000 } } } }
```

`_cyrup/session/compact_at` changes it while the session is open, also during a run. Its params are
`sessionId` and the same `compactAt`; without one, cyrup's own limit is back. A compaction keeps the
latest messages, up to `compaction.keepRecentTokens` (20,000), so a limit near that compacts often.

**What fills the context.** `_cyrup/session/context` with a `sessionId` answers with estimates in
tokens. `compactAt` is `null` when the user turned automatic compaction off.

```json
{ "contextWindow": 200000, "compactAt": 160000, "instructions": 2100, "tools": 1800,
  "servers": [{ "name": "build", "tokens": 950, "tools": 6 }], "messages": 41200,
  "used": 47100, "total": { "input": 90200, "output": 5100, "cacheRead": 310000, "cacheWrite": 0,
    "total": 405300 } }
```

`used` is what the model counted at its last answer, and `null` when nobody knows it, as right after a
compaction. `total` is everything since the chat began.

`agentCapabilities._meta.cyrup.methods` lists the requests that this cyrup has beside the
protocol's own.

**A message while cyrup works.** ACP has no request for this yet, so cyrup has the one of OpenCode,
and says so with `_meta.steering.supported` in its answer to `initialize`. `_session/steering` takes a
`sessionId` and a `prompt`, as `session/prompt` does:

- `{"outcome": "injected"}`: the run reads the message after the tools that it has started. The answer
  comes in the turn that is open, which stays open until the message is answered. If
  the turn is cancelled or fails before the message is read, the next prompt takes it along.
- `{"outcome": "promptRequired", "reason": "noRunningTurn"}`: nothing is running, or the turn just
  ended. cyrup did nothing with the message. Send it with `session/prompt`.
- The same with the reason `command`: the message is a `/` command.

**Branches of a chat.** `session/fork` makes a new session with the conversation of another one, which
stays as it is. The new one gets its own servers and instructions, as with `session/new`, and is then
the open one. But if the other one is at work, that one goes on, and the new one opens with its first
prompt or with `session/load`. The answer does not repeat the conversation; `session/load` does.

With `session.cursors` in `clientCapabilities`, you also get the places where a chat can be branched: a
`cursor_update` after each answer that waits for no tool, while cyrup works and again with
`session/load`. Send its `cursorId`, and the new session knows nothing that came after that answer.
Without one it has the whole conversation, or, while cyrup works, all up to the latest answer. Both
are still unstable in the protocol and can change with it.

**Subagents.** With `subagents` in `clientCapabilities`, each subagent that the `subagent` tool runs
in the foreground is a session below the chat, as the protocol's
[subagents](https://agentclientprotocol.com/protocol/v1/subagents) describe it:

- `subagent_update` tells its name, the first line of its task, its folder, and whether it is at work.
  The content of the tool call that started it names its session.
- Its messages, tool calls, use of the context and cost come under its own session id. The chat's cost
  has the cost of its subagents in it.
- Its questions for permission come under its own id too, with the tool call that they are about.
- `session/cancel` with its id stops it alone. The model is told that the user stopped it.

A `subagent` call that does not say `async` then runs in the foreground, whatever `asyncByDefault`
says, because one in the background is not shown. Not shown either are the ones that a subagent
starts itself, and the ones of a `/` command such as `/run`. After `session/load`, the chat's cost
starts without its earlier subagents.

A subagent is a program of its own, and starts with what you gave the chat: your servers and your
instructions. It does not have the tools of cyrup that you turned off. All of this is in a file below
`~/.cyrup/agent/subagents/client-sessions` that only the user can read, and that is gone when cyrup
ends. After a crash it is removed at the next start. A subagent in the background that starts after
cyrup ended finds no file, and fails. Such a chat cannot run a subagent on another machine.

The agents that a subagent can be are cyrup's and the user's. Many of them name tools of cyrup, and do
not work without those. Send your own with the request that opens the session, and they are the only
ones, also if they have the name of one of cyrup's:

```json
{ "_meta": { "cyrup": { "agents": [
  { "name": "reviewer", "description": "Reads a change and says what is wrong with it.",
    "systemPrompt": "You review changes. Change nothing yourself.",
    "tools": ["editor_read_file", "editor_search"] } ] } } }
```

`name`, `description` and `systemPrompt` are needed. `tools` are the names that the model sees; without
them the agent has all. `model`, `thinking` and the other fields of an
[agent](../extensions/subagents.md) that an extension can register are taken too. A field that cyrup
does not know is an error, and no session is opened.

**Only your tools.** This starts cyrup with no tool, command or instruction that you did not give:

```sh
CYRUP_NO_MCP_FILES=1 CYRUP_MCP_DIRECT_ONLY=1 CYRUP_ACP_COMMANDS=compact \
  cyrup --acp --no-extensions -e builtin:mcp --no-builtin-tools
```

- `--no-extensions -e builtin:mcp` keeps only the part that talks to MCP servers. It also leaves out
  Flux, subagents and the [permission system](../extensions/permissions.md), so cyrup itself asks
  nothing before a tool runs: your servers decide. To have it ask, set `CYRUP_PERMISSION_SYSTEM=1`
  and add `-e builtin:permission-system`. The permission system turns on every tool that it does not
  deny, whatever `--no-builtin-tools` says, so name cyrup's own with
  `--exclude-tools read,bash,powershell,edit,write,grep,find,ls` too.
- `--no-builtin-tools` leaves out `read`, `bash`, `edit`, `write` and the others. `--tools` with a
  list keeps some.
- `CYRUP_MCP_DIRECT_ONLY` gives the model your servers' tools by their names, without the `mcp` tool
  that finds and calls them. What a server says about itself in `instructions` is then not told
  either.
- `CYRUP_ACP_COMMANDS` names the `/` commands that stay, of cyrup and of its extensions. `/export`
  for one writes a file in the project. The user's prompt templates and skills always stay
  (`--no-prompt-templates` and `--no-skills` leave them out). What looks like another command goes
  to the model as text.

**Little network at start.** cyrup looks for new model lists when it starts. `CYRUP_TELEMETRY=0`,
`CYRUP_SKIP_VERSION_CHECK=1` and `CYRUP_NO_PACKAGE_INSTALL=1` turn off everything else, and
`CYRUP_OFFLINE=1` turns off the model lists too.

**Protocol version 2.** The next version of the protocol is a draft, and cyrup speaks it beside
version 1. It is an experiment: what it does can change with the draft, in any release of cyrup. An
editor gets it by asking for `"protocolVersion": 2` in `initialize`, and every other one gets version
1 as before. What is different, besides what
[the protocol says](https://agentclientprotocol.com/protocol/v2/draft/overview):

- Notices, subagents, cursors, config options and the output of commands come without asking for them.
- `session/resume` is the only way to open a chat again, and has the history when you ask for it. It
  leaves a chat at work as it is.
- A prompt with an `idempotencyKey` is taken in once, also after a restart.
- What you send in `_meta.cyrup` goes in `_meta["cyrup.ai/session"]`. cyrup's own requests are listed
  there too, in the capabilities. Steering is announced as `_meta["cyrup.ai/steering"]`.
- `auth/logout` answers with an error, as cyrup can be signed in to many providers. `/logout` in a
  terminal asks which one.
- cyrup does not offer the optional parts that are not named here, such as the list of work in the
  background, or stopping one tool alone.

## Troubleshooting

**Zed reports the agent exited immediately.** Check the `command` path is absolute and executable.
Running `/usr/local/bin/cyrup --version` in a terminal confirms both.

**The agent connects but every prompt fails.** No provider is configured. Run `cyrup` in a terminal
and use `/login`.

**Commands are missing from the palette.** They are sent once, just after the session opens. If the
editor was already showing a stale session, start a new thread.

**Nothing happens and no error appears.** Run the same command by hand to see the startup output:

```sh
echo '{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}' | cyrup --acp
```

A JSON response means the binary and its configuration are fine, and the problem is in the editor's
launch environment.
