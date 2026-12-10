# autopilot

> **Deprecated — superseded by Claude Code's built-in auto mode.** It still works, but it is no longer recommended by `/hive:align`. The deno sandbox has no built-in replacement and is the reason to keep it.

Configure Claude Code permissions and autonomous operation so Claude can work without constant approval prompts.

## What This Plugin Does

**Permission setup** — Interactive walkthrough that detects your project type and configures scoped allow/deny rules. Claude gets permission for the commands it needs (build, test, lint) while dangerous operations stay gated.

**Autonomous mode** — Optional mode where Claude auto-denies unknown commands instead of blocking on a prompt. Requires `acceptEdits` mode (Shift+Tab). Claude works through what it can and reports what it couldn't. When a command is denied, the plugin guides Claude to check for permitted alternatives before proposing new permission rules. Since Claude Code 2.1.340, `acceptEdits` asks before every `mv`, so setup adds `Bash(mv *)` when it enables autonomous mode; projects set up earlier need that rule added, or every `mv` is denied.

**Deno sandbox** — Optional sandboxed JavaScript/TypeScript execution environment. Claude can write and run scripts with controlled filesystem and network access, without needing broad `bash` permissions. Sandbox grants (e.g. network, write access) are scoped to the session.
