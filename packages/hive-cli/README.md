# hive-cli

CLI for alignment-hive session sharing and management. Powers the `hive` plugin.

## Development

Before committing, `bun run --filter '@alignment-hive/hive-cli' test` and `bun run --filter '@alignment-hive/hive-cli' lint` must both pass. Never pipe test output (e.g. `bun test 2>&1 | head`): the process stalls indefinitely.

## User-Facing Messages

User-facing strings (CLI output, errors, help) live in `src/lib/messages.ts`.

## Upload Policy

`hive upload policy` is an opt-in, experimental gate on automatic uploads. It only ever adds a condition to the existing rules (consent, exclusions, review window, snooze).

- **State** (`src/lib/upload-policy.ts`): once `upload-policy.json` exists in the project's state dir, no session of that project uploads automatically. An `upload` verdict is a recommendation that a person confirms, and no setting changes that: passing `experiments/upload-judge` is needed before automatic uploads are considered, and is not enough. They also need their own decision, with the maintainers, on what an outline hides from any judge.
- **Judging** (`src/commands/upload-judge.ts`, `src/lib/judge-input.ts`): `next` prints a prompt and a one-time ticket, the hive plugin's `hooks/judge.tsx` puts the prompt to the model, and `record` takes the reply for that ticket. The prompt and the content digests a verdict records come from the same read of what an upload would send.
- **`!` shell commands**: a session whose upload holds one, or its output, is held for the person without a model call, in the main session or an agent. The judge could not see them, and showing them would send a model something the disclosure does not name, for a benefit nobody has measured. The cost: people who use `!` often review more sessions, and a session that only quotes the `<bash-input>` markup is held too. To be looked at again after an evaluation and with explicit disclosure.
- **Sending** (`src/lib/upload-session.ts`): a person who confirms a recommended session relies on the judge, so each transfer checks that the bytes it is about to send are the ones judged, and each save that the policy and verdict still stand. A person who overrides any other hold decides alone.
- **What asks for attention**: the start notice counts sessions a person has to decide (one the judge recommends, `ask`, a rule's `ask` such as `!` commands or size, a judge that failed) and names those not judged yet. It leaves out `exclude` answers: the policy already decided. They stay in `hive upload list` and the review page with the judge's reason, and can be sent from there after a confirmation, since a judge can be wrong.
- **A person's part** (`src/lib/person.ts`): enabling, changing or removing a policy and sending a held session ask at a terminal; the review page asks in the browser. That stops an agent from running the command, and no more: one that sets out to can unset `CLAUDECODE`, call the review page's server or write the state files, as it can already upload with the person's login.

[`experiments/upload-judge`](../../experiments/upload-judge/README.md) holds synthetic sessions to measure a judge on. None has been measured yet.

## Local Transcript Inspection

`hive local` (`sessions`, `outline`, `show`, `grep`) reads local Claude Code transcripts without changing sharing settings or the transcript-directory registry. Its one help page, `localHelp` in `src/lib/messages.ts`, is the reference.

It reads transcripts only through `@alignment-hive/session-data` (`parseTranscript`; hiding and selection in `noise.ts`) and resolves locators only through `src/lib/locators.ts`, which `hive debrief render` shares, so both print and accept the same entry numbers.

## Debriefs

A debrief round lives in `hive debrief dir --session FULL_SESSION_ID --round N --data DIR`, which creates and prints `DIR/<project>/<session>/round-<N>` (`<project>` is Claude Code's project-dir name of the main checkout). The skill passes the debrief plugin's data directory, `${CLAUDE_PLUGIN_DATA}`, as `DIR`; without `--data` the round goes under `$XDG_DATA_HOME/hive/debrief` (default `~/.local/share`). Either way it sits outside the repository, so no worktree or ignore file matters. `render` and `capture` take the same `--data`.

`hive debrief render --session ID --round N [--data DIR]` renders that round's `debrief.md` into `page.html` and `manifest.json` beside it, reading the previous round's manifest when it exists; `hive debrief render debrief.md --out DIR [--prev MANIFEST.json]` does the same for explicit paths. Run it from the worktree the work was done in. Rounds after the first require the preceding round's manifest. In a repository it also prints how many changed lines since base sit in files some item's `diff` ref shows, and warns for each changed text file none shows; binary files are left out, since no ref can show them. The renderer reads only referenced evidence; `head` means the working tree, and the default base is the parent session's hive commit stamp. Git is optional: outside a repository, `diff` refs of files, `git` refs and `at:` revisions are errors (a `diff` of authored `before`/`after` text still renders), and `file` paths are relative to the current directory.

`hive debrief view --session ID --round N [--data DIR]` (or `view debrief.md`) prints, as JSON, the page as its reader meets it: what they knew going in (the root README and the README nearest above each changed file, as of base, and their own messages), the top of the page, and each item's collapsed summary and body pieces, folded evidence as its label. The debrief plugin's reader tool reads it. Run it from the worktree the work was done in.

`hive debrief capture --name NAME (--session ID --round N [--data DIR] | --out DIR) -- COMMAND [ARGS...]` records a command and its result in `captures/NAME.json` in the round's directory, or under `DIR` (default: current directory). Run it from the command's intended working directory. Existing captures are not overwritten.

`hive debrief preflight --min VERSION --session FULL_SESSION_ID` checks the `hive` binary on PATH, its `--version`, and, in a git repository, the session-start stamp.

See [the authoring reference](../../plugins/debrief/references/authoring.md) for the debrief format. HTML contains its styles and evidence; the diff component loads four pinned CDN scripts, and the page loads its Google Fonts with local fallbacks.

## Version Sync

`plugins/hive/cli-version` must equal `package.json`'s version: `bootstrap.sh` downloads the binary for that version. `/release-plugins` bumps both, along with the hive plugin. The retrieval skill injects `hive local --help` whole, so a change to that page is a change to the skill.

## Dev Binary

`bun run --filter '@alignment-hive/hive-cli' build:dev` writes `.dev/hive` at the repo root. It is compiled with `ALIGNMENT_HIVE_DEV=1`, so it loads `.env.local` (per-dev overrides such as `ALIGNMENT_HIVE_CONVEX_URL`; created by `bash scripts/setup-web.sh`) and then `.env` (checked-in staging defaults: `ALIGNMENT_HIVE_CLIENT_ID`, `ALIGNMENT_HIVE_AUTH_FILE`, `ALIGNMENT_HIVE_URL`) from the cwd. The production binary never reads env files. `DEBUG=1` enables debug logging in either.
