# Sync Agent

Sync session history between multiple agents to switch from one agent to another without losing the current conversation.

## CLI

base usage:

```bash
sync --from <agent>:<session id or name> --to <agent>:<session id or name> --workspace <path to workspace>
```

Flags:
- from (short f): string in the form `<agent>:<session id or name>`. both part required
- to (short t): string in the form `<agent>:<session id or name>`. agent required. second part optional. if not specified or `new`, a new session.
- workspace (short d): path buf. optional. default to current working directory

Source and destination agents must be different.


## Home directory

There is no home-directory flag. Session storage follows the agent's environment override, or its default location when no override is set. For Codex, Sync Agent checks `CODEX_HOME` first, then uses `.codex` inside the current user's home directory, resolved through the operating system. For Claude Code, Sync Agent checks `CLAUDE_CONFIG_DIR` first, then uses `.claude` inside the current user's home directory.

This keeps storage configuration consistent with the agent itself. Normal CLI users do not need to know where sessions are stored. Users or integrations that launch an agent with a custom storage environment are responsible for supplying that same environment when launching `sync`; a separate flag would duplicate that configuration.

An exported environment variable is inherited by both commands:

```bash
export CODEX_HOME="/path/to/custom/codex-home"
codex
sync --from codex:source-session --to claude:new
```

An assignment scoped to one command does not affect later commands. Repeat the override for `sync`:

```bash
CODEX_HOME="/path/to/custom/codex-home" codex
CODEX_HOME="/path/to/custom/codex-home" sync --from codex:source-session --to claude:new
```

Wrappers such as `xcrun mcpbridge run-agent` can set environment variables only for the agent subprocess. Those settings do not propagate back to your shell or to a later `sync` command. Sync Agent does not discover or reproduce the wrapper's environment. When accessing those sessions, supply the same storage override explicitly. For example, Xcode's Codex storage can be selected with:

```bash
CODEX_HOME="$HOME/Library/Developer/Xcode/CodingAssistant/codex" \
  sync --from codex:source-session --to claude:new
```


## Why Tool Name maps are not needed.

Agents name the same kind of tool differently. For example, Codex has `exec_command`, `apply_patch` and `update_plan`, while Claude Code has `Bash`, `Edit` and `TodoWrite`. Sync Agent copies tool calls with their original names and does not translate them.

Synced tool calls are history, not instructions. The destination agent never runs them again. It only reads each call and its result to understand what already happened. The API accepts past tool calls whose names are not among the destination agent's current tools, and the model reads the name, input and output to understand each call.

This was tested by syncing a real Codex session, with 43 `exec` calls and 1 `request_user_input_async` call, into Claude Code and resuming it with every tool disabled. Claude correctly named the earlier tools, described the commands they ran, and quoted their output.

A name map would also be incomplete. Tool input formats differ between agents, so renaming a call without converting its input gives a mismatched call. Some agents wrap several tools in one call: the Codex session above sent almost all of its work through `exec`.
