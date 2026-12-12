---
description: Set up session sharing and get tooling recommendations — plugins and dev environment setup. This command should also be used when the user asks about setting up their project, which plugins to install, or when the working directory appears empty or newly created.
allowed-tools: Bash(hive consent status), Bash(${CLAUDE_PLUGIN_ROOT}/scripts/align-status.sh)
background: false
---

# Align

## Status

!`${CLAUDE_PLUGIN_ROOT}/scripts/align-status.sh 2>/dev/null || echo "Status unavailable"`

## Consent Status

```
!`hive consent status 2>&1 || true`
```

## Instructions

Every `.claude/hive` file named below lives in the **State dir** printed in Status (the main worktree's, which a cwd-relative path in a git worktree would miss). "The four settings files" means `~/.claude/settings.json`, `~/.claude/settings.local.json`, `.claude/settings.json` and `.claude/settings.local.json`. Note that the plugin loader never reads `~/.claude/settings.local.json`: a plugin or marketplace declared only there is not working.

### Data Sharing (check first, before recommendations)

Read the consent status output above. Handle errors first, then check if data sharing needs attention.

**If the output looks like a shell error** (e.g. `command not found`, `No such file or directory`) rather than one of the statuses below: the `hive` binary is missing. Direct the user to run `curl -fsSL https://alignment-hive.com/install.sh | bash`, then restart Claude Code.

**If "Not authenticated"**: Not a problem — authentication is optional and only needed to opt into session data sharing. Mention in passing that running `curl -fsSL https://alignment-hive.com/install.sh | bash` enables it later if the user wants. Move on to recommendations.

**If "Failed to fetch consent status"**: Note briefly that sharing status couldn't be checked (offline or API issue). Move on to recommendations.

**If "Data sharing preferences: not set"**: Direct user to `https://alignment-hive.com/consent`. Move on to recommendations.

**If "Session sharing: disabled"**: Note briefly that sharing is declined, changeable at `https://alignment-hive.com/consent`. Move on.

**If "Session sharing: enabled"**: load the `manage-data-sharing` skill; it reads the same status output, runs whichever of its steps apply, and skips the rest silently. If it finds nothing to do, note the sharing status in one line and move on.

### Superseded plugins

Check the four settings files for these keys (a key declared only in `~/.claude/settings.local.json` is stale rather than working, and still worth removing):

- `hive-mind@alignment-hive`: hive handles session sharing now; offer to remove it.
- `autopilot@alignment-hive`: Claude Code's built-in auto mode supersedes it (except for the deno sandbox) — it uses a model-based classifier instead of a static allow-list. Ask whether to remove it; users who rely on the deno sandbox may want to keep it.

Record a keep in `.claude/hive/align-rejected.md` (e.g. "Kept autopilot") so it is not asked again. If neither key is present, skip silently.

### Bundled-binary Migration (remote-kernels, model-router, precis)

For each plugin listed under **Platform entries available for** in Status, offer the switch wherever the plain `<plugin>@alignment-hive` key is enabled in any of the four settings files (rationale and rules under Platform-specific entries below). If the plain key is in `.claude/settings.json`, say so prominently: that file is usually checked in, so removing it takes the plugin away from collaborators, who each need the platform entry for their own machine — the user can decline and keep the shared key. On yes, run the install-then-clean procedure with `<plugin><suffix>@alignment-hive`.

**precis:** where `precis@precis` is enabled in any of the four settings files and Status reports a **Platform entry suffix**, offer the switch to `precis<suffix>@precis` the same way; the plain `precis` plugin is superseded by these per-machine builds. One difference: where `.claude/settings.json` enables `precis@precis`, leave that file alone, since the plain plugin keeps working for collaborators. Install the build with `--scope local`, run `claude plugin disable precis@precis --scope local`, and clean only the other three files. After the switch, `precis` is no longer on PATH in Claude's shell unless the standalone CLI is installed: if a `CLAUDE.md` tells Claude to run `precis`, offer to remove that instruction. The plugin's `summarize` tool describes itself, so nothing needs to replace it.

**Repair:** a platform-specific key in `~/.claude/settings.local.json` (stale even if a working copy exists elsewhere), or one enabled anywhere but failing with a "not cached" error, is broken. Offer the same install-then-clean procedure; no plain key needs to exist.

Record declines in `.claude/hive/align-rejected.md`. Skip silently if nothing applies.

**Install-then-clean procedure** (also used by the Plugins checklist below — editing `enabledPlugins` by hand does not install anything):

1. Pick the scope: `--scope user` if any occurrence of the key being replaced is in `~/.claude/settings.json` or `~/.claude/settings.local.json`, else `--scope local`.
2. Run `claude plugin install <entry> --scope <scope>`. Verify: exit 0 and the entry appears in `claude plugin list`. On failure, remove nothing — report and stop.
3. Only then remove every other occurrence of that plugin's keys — plain and platform-specific, across the four settings files — so exactly one enabled entry remains: the one the install just wrote.

### Recommendations

Walk through the checklist below. Skip items already implemented and anything listed under Previously Rejected — that list covers the sections above too (kept superseded plugins, declined migrations). If Status was unavailable, read `.claude/hive/align-rejected.md` in the main worktree yourself. Offer everything else; implement if accepted, and note the reason in the rejected file if declined.

## Checklist

### Plugins (based on project type)

Check the four settings files to discover already-installed plugins. A plugin enabled in `~/.claude/settings.json` or either project-level file counts as installed — do not recommend it again. A plugin enabled *only* in `~/.claude/settings.local.json` does not count: reinstall it via `claude plugin install --scope user` and remove the stale key (verify first, per the install-then-clean procedure).

**Install with the claude CLI, never by editing `enabledPlugins` by hand** — a settings entry alone installs nothing (archive-sourced plugins in particular never load without a real install). Use one scope for every install: `--scope user` (all projects, `~/.claude/settings.json`), `--scope project` (this project, shared via `.claude/settings.json`), or `--scope local` (this project, machine-only, `.claude/settings.local.json`). Infer it from where the user's existing plugins are enabled; if unclear, ask once, offering all three.

Propose all relevant plugins in **batched AskUserQuestion calls**. Each plugin gets three options: **Yes** (install), **No** (skip), **Tell me more**. The two cross-model plugins are one question instead, with options **model-router (Recommended)**, **Codex**, **Neither** and **Tell me more** (the follow-up then covers both READMEs). After the user responds, process "Tell me more" answers one plugin at a time in sequence: (1) fetch the full, untruncated content of that plugin's README (use curl — WebFetch summarizes), (2) present the README to the user — verbatim when it is short, and as a faithful summary that keeps every setup step when it is long, (3) ask a fresh AskUserQuestion with only **Yes** / **No**. Do not advance to the next "Tell me more" plugin until the current one has a Yes/No answer.

#### Plugin list

- **Literature review**: `lit-review@alignment-hive` — Literature review pipeline (arXiv, Semantic Scholar, LessWrong)
- **Python + GPU compute**: `remote-kernels@alignment-hive` — Cloud GPU instances with Jupyter kernels; supports RunPod, vast.ai and Kubernetes
- **Codebase exploration**: `precis<suffix>@precis` (the build for this machine, see below) — Gives Claude a summary of your codebase at the start of each session, and a tool to summarize any directory or file
- **Cross-model review** (both need a ChatGPT subscription; offer as one choice):
  - `codex@codex-plugin-cc` — Delegate tasks and adversarial code review to Codex from Claude Code; the stable alternative
  - `model-router@alignment-hive` — Recommended, in beta. GPT models as regular Claude Code subagents (parallel, in workflows), plus optional Grok and open-weights models
- **Session debriefs**: `debrief@alignment-hive` — In beta. `/debrief:debrief` turns a finished session into a page of what was done, how it was checked and what needs your call; needs the hive CLI
- **Reply TL;DRs**: `tldr@alignment-hive` — Long replies collapse to a one-sentence TL;DR, [ more ] expands one; /tldr turns it off — **Always recommend**
- **Hidden-payload stripping**: `agent-sanitizer@agent-sanitizer` — Experimental. Catches prompt injections hidden inside text that looks harmless: invisible characters, hidden HTML and look-alike glyphs are stripped before Claude reads them

#### After installing agent-sanitizer

Ask one follow-up, Yes / No:

> **Secret redaction** (off by default): redacts credentials from tool output on your machine before Claude sees them, so they can't end up in a commit, another tool call, or the transcript. Needs python3 on PATH; occasionally over-redacts credential-shaped text.

On Yes, set `AGENT_SANITIZER_SECRETS_ENABLED` to `"1"` in the `env` block of the settings file the install scope wrote to (`.claude/settings.json`, `.claude/settings.local.json`, or `~/.claude/settings.json`). On No, record it in `.claude/hive/align-rejected.md`.

#### Platform-specific entries for remote-kernels, model-router and precis

remote-kernels and model-router ship a compiled binary; the plain key downloads it separately, so a plugin update briefly runs against the previous binary, while the marketplace's per-platform entry bundles it. For every plugin listed under **Platform entries available for** in Status, install `<plugin><suffix>@alignment-hive` with the suffix reported there (e.g. `remote-kernels-aarch64-apple-darwin@alignment-hive`) instead of the plain key; a plugin not listed there has no entry for this platform, so use the plain key. If Status says the catalog could not be consulted, add the marketplace and re-run `align-status.sh` before choosing.

- **Never `--scope project`.** The key names a platform, so it must never land in a checked-in file — a teammate on another OS would get an archive that refuses to run. If the chosen scope is `project`, install these with `--scope local`.
- **Never both.** A platform-specific entry and its plain counterpart define the same commands, skills and hooks. Exactly one key per plugin across the four settings files — use the install-then-clean procedure above.

**precis** follows both rules, in its own marketplace. It has a build for every suffix Status can report, so install `precis<suffix>@precis` with the **Platform entry suffix** from Status (e.g. `precis-aarch64-apple-darwin@precis`); never recommend the plain `precis@precis`, which is superseded. Either key enabled counts as installed (the plain one is handled under Bundled-binary Migration, whose one exception to "never both" is a plain key in `.claude/settings.json` that is disabled locally). If Status reports no suffix, there is no build for this platform: skip the plugin and mention the standalone CLI from the precis README.

#### Installing and "Tell me more"

alignment-hive plugins: README at `https://raw.githubusercontent.com/Crazytieguy/alignment-hive/stable/plugins/<plugin>/README.md`; install with `claude plugin install <plugin>@alignment-hive --scope <scope>`. If that fails because the alignment-hive marketplace is missing, run `claude plugin marketplace add Crazytieguy/alignment-hive --scope <scope>` first, and add `"autoUpdate": true` to the declaration it writes.

Other plugins — add the marketplace (harmless if already known), then install:

```
claude plugin marketplace add <github-repo> --scope <scope>
claude plugin install <coordinate> --scope <scope>
```

| Plugin | `<coordinate>` | `<github-repo>` | README |
|---|---|---|---|
| precis | `precis<suffix>@precis` | `Crazytieguy/precis` | `https://raw.githubusercontent.com/Crazytieguy/precis/main/README.md` |
| codex | `codex@codex-plugin-cc` | `Crazytieguy/codex-plugin-cc` | `https://raw.githubusercontent.com/Crazytieguy/codex-plugin-cc/main/README.md` |
| agent-sanitizer | `agent-sanitizer@agent-sanitizer` | `AlexanderMattTurner/agent-sanitizer` | `https://raw.githubusercontent.com/AlexanderMattTurner/agent-sanitizer/main/README.md` |

The marketplace name is the part of the coordinate after `@`. After `marketplace add`, add `"autoUpdate": true` to the `extraKnownMarketplaces.<marketplace>` entry it wrote to the scoped settings file — there is no CLI flag for auto-update. Claude Code (v2.1.140+) propagates the field to `~/.claude/plugins/known_marketplaces.json` on next session start.

#### Marketplace auto-update — retroactive sweep

For each marketplace in the table above that has a plugin enabled in some settings file, no `autoUpdate: true` in any settings file's `extraKnownMarketplaces.<marketplace>` or in `~/.claude/plugins/known_marketplaces.json`, and no decline recorded in the rejected file: ask once (Yes / No, batched like the plugin questions). Skip the section if nothing qualifies.

On Yes, add `"autoUpdate": true` to the marketplace's `extraKnownMarketplaces` entry (keep its other fields) in the most local settings file that already declares it (`.claude/settings.local.json` > `.claude/settings.json` > `~/.claude/settings.json`); if none declares it, add a full entry (source from the table) to the file that enables the plugin, same preference order. Never promote a third-party marketplace into a more-shared file than the user chose for the plugin itself. On No, record it in the rejected file.

A marketplace declared in `~/.claude/settings.local.json` (an older version of this flow wrote there) is stale: carry an `"autoUpdate": true` from it into the supported declaration and delete it, or if it is declared nowhere else, `claude plugin marketplace add <github-repo> --scope user`, verify with `claude plugin marketplace list`, set `autoUpdate`, then delete it. On verification failure delete nothing.

#### alignment-hive auto-update verification

Read the `alignment-hive` entry in `~/.claude/plugins/known_marketplaces.json`. If `autoUpdate` is not `true`, mention once that the install script (`curl -fsSL https://alignment-hive.com/install.sh | bash`) is supposed to set this and recommend re-running it. Do not auto-fix.

### Recall (beta)

Skip if `pluginConfigs` in `~/.claude/settings.json` already has the hive plugin's options with `recall` set, either way (its key is the hive plugin's id as `enabledPlugins` lists it, normally `hive@alignment-hive`). Otherwise ask once, **Yes** / **No** / **Tell me more**:

> **Recall** (beta): gives Claude a tool that finds relevant context from this project's past sessions as it works, so you repeat yourself less. Each call takes up to 30 seconds.

If model-router is not installed, add: without it, recall runs on Sonnet, which finds less than GPT-6.2 Sol and adds to your Claude usage; with model-router (recommended above), it runs on Sol and uses none.

On **Tell me more**, present the Recall paragraph of the hive README (fetched as under "Installing and Tell me more"), then ask again with **Yes** / **No**.

On Yes, set `pluginConfigs.<hive plugin id>.options.recall` to `true` in `~/.claude/settings.json` (user settings: plugin options are not read from project settings), keeping any other options there; it applies from the next session. If they asked for automatic recall, also set `automaticRecall` to `true`. On No, record it in the rejected file.

### Transcript Retention

Claude Code deletes local session transcripts after `cleanupPeriodDays` (default 30). Session retrieval searches these transcripts, so the default silently caps how far back it can reach.

Check `cleanupPeriodDays` in the four settings files. If it's unset or below 365 everywhere, recommend setting it to `99999` in `~/.claude/settings.json` (transcript cleanup is per-machine, not per-project). Explain the tradeoff briefly: transcripts are plain text on disk and accumulate over time, but keeping them makes session retrieval useful long-term. If declined, record it in the rejected file.

### Claude Code's memory

Skip unless all of these hold: the hive plugin's options have `recall` or `automaticRecall` set to `true`, `cleanupPeriodDays` is at least 365 (recall and `/remember` notes live in transcripts, which otherwise expire while memory files don't), memory is on for this project (`autoMemoryEnabled` isn't `false` in the settings that apply here, `.claude/settings.local.json` over `.claude/settings.json` over `~/.claude/settings.json`, and `CLAUDE_CODE_DISABLE_AUTO_MEMORY` isn't `1`), and no decline is recorded.

This project's memory folder is `autoMemoryDirectory` if that is set, else `~/.claude/projects/<main worktree path with every non-alphanumeric character replaced by ->/memory/`. Count its `.md` files other than `MEMORY.md`, and the other projects under `~/.claude/projects/*/memory/` that have any, leaving out temp-dir projects. Ask:

> **Claude Code's own memory** is still on. It's separate from recall: Claude saves notes to files and loads their index into every session, and old notes keep loading after they go stale. Turning it off leaves the files where they are and stops loading them; recall covers what you tell Claude from here. If you turn recall off later, turn this back on.

Add what applies: that this project has N memories, and that this step suggests which to keep; that N other projects have memories, which "All projects" would stop loading without this review; that memory is pointed at the `autoMemoryDirectory` folder and the same applies there; that an agent in `.claude/agents` or `~/.claude/agents` with a `memory` field loses it.

Options: **This project** (Recommended if other projects have memories), **All projects** (Recommended otherwise), **Keep it on**.

This project: set `autoMemoryEnabled` to `false` in `.claude/settings.local.json`. All projects: the same in `~/.claude/settings.json`. Never in `.claude/settings.json`: it is usually checked in, and teammates may not have recall. To undo, remove that line. Keep it on: record that in the rejected file and stop here.

Then read this project's memories, if any. Never edit or delete a memory file. Most need nothing: status notes, what is stale, what the repo or recent sessions already hold, what only mattered once. Say nothing about those, not even a summary; the closing line below covers them. For the few that would cost someone to lose:

- A rule that must hold whatever the prompt mentions, or a procedure with steps: offer to make it a skill, whose description loads in every session and whose body loads when needed, as memory's index and files do. Ask with multiSelect, one option per memory, giving the skill's name and description. Write the ones picked to `~/.claude/skills/<name>/SKILL.md`, its description naming this project if it only applies here; use `.claude/skills/<name>/SKILL.md` only if they want it shared with the repo. Give the paths of what you wrote and recommend reviewing them: Claude trusts a skill more than a memory, and a migrated one could be inaccurate or go stale.
- Anything else: suggest a note, one per memory so recall brings each up separately, standing alone in the person's own voice, and saying when it dates from if it could have changed since.

List the notes in your closing message, each as its own code line:

> To keep these for recall, type each one you want, editing it however you like. A note that stops coming up eventually ages out. Your other memories stay in `<memory folder>` but won't load.
>
> `/remember <note>`

### Tooling (varies by project)

Recommend modern, well-maintained tooling for the project (dependency management, build, lint, typecheck, format, anything else that would improve the workflow). Ask before installing anything.

### Setup

Plugins installed with `claude plugin install` load into this session on their own in Claude Code 2.1.339 and later (`claude --version`): their skills, agents, MCP servers and hooks work without a restart (a `SessionStart` hook first runs in the next session). In your closing message, offer to run the setup skill of each plugin installed this run that has one (e.g. `/model-router:setup`, `/remote-kernels:setup`); on Yes, invoke it. On an older Claude Code, tell the user instead to restart Claude (`/exit` then `claude`), where those plugins load and nudge about their setup skills.

## Completion

Once all recommendations have been either implemented or explicitly rejected:

1. Write the plugin version (shown in Status above) to `.claude/hive/align-version` in the State dir.

2. Write/update `.claude/hive/align-rejected.md` there with natural language descriptions of rejected recommendations. Format:
   ```markdown
   # Rejected Recommendations

   - User prefers pip over uv for Python dependency management
   - No GPU compute needed
   - Declined GitHub Action
   ```

3. If nothing was rejected, don't create the file.
