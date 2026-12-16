# Sync Agent Session

Sync session history between multiple agents to switch from one agent to another without losing the current conversation.

This repo provides two tools:
- CLI
- Claude Code Skills-directory plugin to run directly within a claude code session

*Codex Plugin/skill not provided because **I** don't like OpenAI's whole plugin design (stupid marketplace).*

Current Agents Support:
- Codex
- Claude code

## CLI

### Installation:

Install from [`crates.io`](https://crates.io/crates/sync-agent-cli)

```bash
cargo install sync-agent-cli
```

or download it directly from the [Releases](https://github.com/0Itsuki0/SyncAgentSession/releases).


### Basic usage:

```bash
sync-session [OPTIONS] --from <AGENT:SESSION> --to <AGENT[:SESSION]>
```

Options:

```bash
-f, --from <AGENT:SESSION>  Source agent and session ID or name (both required).
                            Agents supported:
                            - `codex`
                            - `claude` for claude code
-t, --to <AGENT[:SESSION]>  Destination agent and session ID or name.
                            Specify a session ID or name to overwrite existing, or
                            omit the session or use `new` for a new session.
                            Agents supported:
                            - `codex`
                            - `claude` for claude code
-d, --workspace <PATH>      Workspace path (defaults to the current working directory)
-h, --help                  Print help
-V, --version               Print version
```

*Source and destination agents must be different.*

Example:

Sync a session from `codex` with name `codex-test` to `claude`.
```bash
sync-session -f codex:codex-test -t claude
# Synced 50 events to claude:98abc9c1-ba48-4d52-92a5-fb1a0a07a9d2
```

### Home directory

There is no home-directory flag. Session storage follows the agent's environment override, or its default location when no override is set.
For Codex, the tool checks `CODEX_HOME` first, then uses `.codex` inside the current user's home directory, resolved through the operating system.
For Claude Code, the tool checks `CLAUDE_CONFIG_DIR` first, then uses `.claude` inside the current user's home directory.

This keeps storage configuration consistent with the agent itself.
Normal CLI users do not need to know where sessions are stored. Users or integrations that launch an agent with a custom storage environment are responsible for supplying that same environment when launching `sync-session`; a separate flag would duplicate that configuration.

An exported environment variable is inherited by both commands:

```bash
export CODEX_HOME="/path/to/custom/codex-home"
codex
sync-session --from codex:source-session --to claude:new
```

An assignment scoped to one command does not affect later commands. Repeat the override for `sync`:

```bash
CODEX_HOME="/path/to/custom/codex-home" codex
CODEX_HOME="/path/to/custom/codex-home" sync-session --from codex:source-session --to claude:new
```

Wrappers such as `xcrun mcpbridge run-agent` can set environment variables only for the agent subprocess. Those settings do not propagate back to your shell or to a later `sync-session` command. This tool does not discover or reproduce the wrapper's environment. When accessing those sessions, supply the same storage override explicitly. For example, Xcode's Codex storage can be selected with:

```bash
CODEX_HOME="$HOME/Library/Developer/Xcode/CodingAssistant/codex" \
  sync-session --from codex:source-session --to claude:new
```


## Skills-directory plugin

### Claude Code

*Perquisite*: the CLI binary is installed and on the path.

We can also install the tool as a skill for Claude code to be run directly from the prompt input with the following options.

- download the repository and place the `skills/sync-session` folder under `~/.claude/skills/` or `<cwd>/.claude/skills/`, or
- run `npx skills add https://github.com/0Itsuki0/SyncAgentSession/tree/main/skills/sync-session --agent claude-code`

We can then use the `/sync-session` command directly from the prompt input of claude code.
In addition to the basic usage of the CLI above, we can also omit the `--from` flag to sync the current session.

```bash
/sync-session -f claude:claude-test -t codex

# to sync the current session
/sync-session -t codex
```

## Implementation Q&A

### Why Tool Name maps are not needed.

Agents name the same kind of tool differently. For example, Codex has `exec_command`, `apply_patch` and `update_plan`, while Claude Code has `Bash`, `Edit` and `TodoWrite`. This tool copies tool calls with their original names and does not translate them.

Synced tool calls are history, not instructions. The destination agent never runs them again. It only reads each call and its result to understand what already happened. The API accepts past tool calls whose names are not among the destination agent's current tools, and the model reads the name, input and output to understand each call.

This was tested by syncing a real Codex session, with 43 `exec` calls and 1 `request_user_input_async` call, into Claude Code and resuming it with every tool disabled. Claude correctly named the earlier tools, described the commands they ran, and quoted their output.

A name map would also be incomplete. Tool input formats differ between agents, so renaming a call without converting its input gives a mismatched call. Some agents wrap several tools in one call: the Codex session above sent almost all of its work through `exec`.


### List sessions: Claude vs Codex

Writing a session file is not always enough for it to appear in an agent's session list, the list shown when resuming without a session ID. Resuming by ID works in both agents either way.

**Codex** lists sessions from a thread index in its state database, not by scanning rollout files. A rollout written directly to disk can be resumed by ID but is missing from the list. After writing, This tool registers the session by starting `codex app-server --stdio` with the same `CODEX_HOME`. It calls `thread/read`, which makes Codex index the rollout with its own schema, then `thread/list` to confirm the session is listed. This needs `codex` on `PATH`. If registration fails, the rollout is kept and `sync` reports the error.

**Claude Code** has no session index. Its list reads the session files in `projects/<workspace>/` under the Claude home, so writing the file is enough. This was tested by syncing a session and opening `claude --resume` without an ID: the synced session was listed first. Two other files mention sessions, but neither controls the list:

- `sessions/<pid>.json` lists only Claude Code processes that are running.
- `history.jsonl` is prompt history for the up arrow. This tool does not write to it, so synced prompts cannot be recalled with the up arrow.


### Why `token.startswith`
clap accepts the flag and its value as one argument:
- --from=codex:x
- -fcodex:x

An exact == "--from" / == "-f" check misses those.
There isn't currently any other flags or argument that starts with -f or --from, so this would work.
We could define a list of agent names for matching. However, that will requires manual update every time a new agent is added.

### AGENT=XXX in hooks-<agent>.json

Need a way to distinguish which agent is running the hook so that the
--from flag can be set automatically.

There are tool specific envs such as
- `CLAUDECODE=1`, or
- `CODEX_CI=1`
However, there are also agent tools that don't set any, such as `OpenHands`.

There is a [discussion](https://github.com/agentsmd/agents.md/issues/136) in
introducing a standardized `AI_AGENT` where all agent must set.
However, currently, only Claude Code (2.1.120), VS Code Copilot (#320129), pi (#7493), Hermes, OpenHands, and OpenCode shipped it.


## Itsuki's Memo

### commands for testing

Build and run CLI

```bash
cargo build --manifest-path cli/Cargo.toml && \
'cli/target/debug/sync-session' -h
```

Install in the path

```bash
rm -rf /opt/homebrew/bin/sync-session && \
cargo build --manifest-path cli/Cargo.toml && \
cp 'cli/target/debug/sync-session' '/opt/homebrew/bin/' && \
sync-session -h
```

Clean up bin
```bash
rm -rf /opt/homebrew/bin/sync-session
```

Install plugin for claude code

```bash
TARGET_DIR='.claude/skills/sync-session/' && \
rm -rf /opt/homebrew/bin/sync-session && \
cargo build --manifest-path cli/Cargo.toml && \
cp 'cli/target/debug/sync-session' '/opt/homebrew/bin/' && \
rm -rf "$TARGET_DIR" && \
mkdir -p "$TARGET_DIR" && \
cp -R 'skills/sync-session/' "$TARGET_DIR" && \
rm -rf "$TARGET_DIR.codex-plugin"
```

Clean up claude plugin
```bash
TARGET_DIR='.claude/skills/sync-session/' && \
rm -rf "$TARGET_DIR" && \
rm -rf /opt/homebrew/bin/sync-session
```

Install plugin for codex

```bash
TARGET_DIR='.codex/plugins/sync-session/' && \
rm -rf /opt/homebrew/bin/sync-session && \
cargo build --manifest-path cli/Cargo.toml && \
cp 'cli/target/debug/sync-session' '/opt/homebrew/bin/' && \
rm -rf "$TARGET_DIR" && \
mkdir -p "$TARGET_DIR" && \
cp -R 'skills/sync-session/' "$TARGET_DIR" && \
rm -rf "$TARGET_DIR.claude-plugin" && \
rm -rf ~/.codex/plugins/cache
```

[Install a local plugin manually](https://developers.openai.com/plugins/build/plugins?install-scope=global#install-a-local-plugin-manually)
- add `.agents/plugins/marketplace.json`, add marketplace, add `.codex/config.toml`

### References

Codex:
- [Plugin bundled Hook](https://learn.chatgpt.com/docs/hooks#plugin-bundled-hooks)
- [Package plugin](https://developers.openai.com/plugins/build/plugins)

Claude Code:
- [hooks reference](https://code.claude.com/docs/en/hooks#hooks-in-skills-and-agents)
- [Skills-directory plugin](https://code.claude.com/docs/en/plugins-reference#skills-directory-plugins)