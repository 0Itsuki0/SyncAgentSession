import json
import os
import subprocess
import sys

BASH_SKILL_COMMANDS = ["/sync-session", "/sync-session:sync-session"]
EMPTY_COMMAND_OUTPUT_PAYLOAD = {
    "decision": "block",
    "reason": "\nCommands are required for `sync-session` skill, ex: `/sync-session --from codex:<session> --to claude:new`\n",
    "hookSpecificOutput": {
        "hookEventName": "UserPromptSubmit",
        "suppressOriginalPrompt": True,
    }
}

def formatStr(s: str, empty_message: str) -> str:
    striped = s.strip()
    if not striped:
        return empty_message
    return striped

def main():
    if sys.stdin.isatty():
        sys.exit(0)

    try:
        input_data = json.load(sys.stdin)
        prompt: str = input_data.get("prompt", "")
        parts = prompt.replace("\u3000", " ").split(" ", 1)

        # none-target prompts
        if len(parts) == 0:
            sys.exit(0)

        if parts[0] not in BASH_SKILL_COMMANDS:
            sys.exit(0)

        if len(parts) == 1:
            sys.stdout.write(json.dumps(EMPTY_COMMAND_OUTPUT_PAYLOAD))
            sys.exit(0)

        args = parts[1].strip()

        # empty command line arguments
        if not args:
            sys.stdout.write(json.dumps(EMPTY_COMMAND_OUTPUT_PAYLOAD))
            sys.exit(0)

        # no `--from`/`-f`: sync from the current session of the agent set by `AGENT` in the hook command
        has_from = any(
            token.startswith(("--from", "-f"))
            for token in args.split()
        )
        agent = os.environ.get("AGENT", "").strip()
        if not has_from and agent:
            args = f"--from {agent}:{input_data.get('session_id', '')} {args}"

        command = f"sync-session {args}"
        result = subprocess.run(command, check=False, capture_output=True, text=True, shell=True)

        error_message = formatStr(result.stderr, "")

        # no explicit error
        # not checking result.returncode to mirroring terminal behavior,
        # ex: `test` command without args exit 1 but no explicit error will be printed
        if not error_message:
            output_payload = {
                "decision": "block",
                "reason": f"\nRunning command: `{command}`\nstdout: {formatStr(result.stdout, "(no output)\nDo you have `sync-session` installed?")}\n",
                "hookSpecificOutput": {
                    "hookEventName": "UserPromptSubmit",
                    "suppressOriginalPrompt": True,
                }
            }
        # failed with explicit error
        # continue: false + stopReason so that the failure can go into claude code's context
        # this will help debugging if the user desire on the next turn.
        else:
            output_payload = {
                "continue": False,
                "stopReason": f"\nError running command(exit code: {result.returncode}): {error_message}\n",
                "hookSpecificOutput": {
                    "hookEventName": "UserPromptSubmit",
                }
            }
        sys.stdout.write(json.dumps(output_payload))
        sys.exit(0)

    except Exception as e:  # noqa: BLE001
        # continue: false + stopReason so that the failure can go into claude code's context
        # this will help debugging if the user desire on the next turn.
        output_payload = {
            "continue": False,
            "stopReason": f"\nHook error: {e!s}\n",
            "hookSpecificOutput": {
                "hookEventName": "UserPromptSubmit",
            }
        }
        sys.stdout.write(json.dumps(output_payload))
        sys.exit(0)

if __name__ == "__main__":
    main()