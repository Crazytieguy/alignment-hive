---
name: setup
description: Set up or reconfigure remote-kernels cloud GPU access on RunPod, vast.ai, or Kubernetes, including first-time GPU use and platform/plugin configuration repairs.
allowed-tools: Bash(${CLAUDE_PLUGIN_ROOT}/scripts/bootstrap.sh:*)
background: false
---

# Remote Kernels Setup

One-time setup that lets Claude control cloud compute through the
remote-kernels MCP server. The goal is to encode the user's preferences and
project conventions into `remote-kernels.toml`, and to set up the required
environment variables. Prefer inferring configuration from the project's
code, docs, and existing infrastructure; ask the user only when inference
isn't possible or is genuinely ambiguous.

## 0. Wrong platform (check this first)

`${CLAUDE_PLUGIN_ROOT}/scripts/bootstrap.sh platform-check` — silent and exit 0
means all is well, go on. It only fails when a platform-specific plugin entry
for a *different* machine is enabled: those bundle one target's binary, so the
wrong one cannot run and the MCP server will not start. It prints the entry
that should be there, e.g. `remote-kernels-aarch64-apple-darwin`.

Fix it with the claude CLI — editing `enabledPlugins` by hand installs
nothing (platform entries are archive-sourced and never load without a real
install):

1. Read all settings files (`~/.claude/settings.json`,
   `~/.claude/settings.local.json`, `.claude/settings.json`,
   `.claude/settings.local.json`) and note every enabled remote-kernels key,
   plain or platform-specific.
2. Run `claude plugin install <printed-name>@alignment-hive` with
   `--scope user` if any of those keys is in `~/.claude/settings.json` or
   `~/.claude/settings.local.json`, else `--scope local`. Never
   `--scope project`: a checked-in platform key breaks teammates on other
   platforms.
3. Verify: exit 0 and the entry appears in `claude plugin list`. On failure,
   remove nothing — report and stop.
4. Remove every other remote-kernels key from every settings file, so the
   entry the install just wrote is the only one enabled — the plain
   `remote-kernels@alignment-hive` and any platform entry declare the same MCP
   server, so two of them load twice. A key in a checked-in
   `.claude/settings.json` is the exception: removing it takes the plugin
   away from collaborators, so ask first. If the user would rather keep it,
   leave that file alone and run `claude plugin disable <key> --scope local`.

Then invoke this skill again: the open session loads the new entry and drops
the old one on its own (Claude Code 2.1.339 and later), so the re-run comes
from the new entry and its MCP server starts without a restart. On an older
Claude Code (`claude --version`), tell the user to restart Claude Code and
re-run this skill instead.

## Existing config with a RunPod network volume

When `remote-kernels.toml` sets `[runpod] network-volume-id` but no
`workdir`, settle that first: the "Network volumes" section of
`references/runpod.md` covers it.

## 1. Pick the runtime(s)

- **RunPod** — managed pods with stop/resume (a GPU isn't guaranteed on
  resume); the simplest choice (MATS default)
- **vast.ai** — marketplace GPUs, often the cheapest; machines are best treated as
  ephemeral. VM mode runs Docker inside (e.g. Inspect sandboxed evals)
- **Kubernetes** — lab clusters; pods from a lab-owned template, Kueue-aware

Infer from the project when possible (Kubernetes manifests or kubeconfig
references → kubernetes; an existing `RUNPOD_API_KEY`/`VAST_API_KEY` in
`.env.local`; mentions in the README or docs). Otherwise ask, using the
comparison above. Multiple runtimes can coexist — one is the default,
others stay reachable via `start(runtime=...)`.

## 2. Generate the config

Generate the template for exactly the chosen runtime(s) — the flag is
repeatable — and save it as `remote-kernels.toml` at the project root:

```sh
${CLAUDE_PLUGIN_ROOT}/scripts/bootstrap.sh config-template --runtime <runtime>
```

## 3. Configure it

The generated file's comments document every field, its default, and the
tradeoffs. Walk through the file with the user and edit it, preferring
values inferred from the project (existing images, GPU needs implied by the
workload, install steps from the README).

Then read the reference file for each chosen runtime — it covers setup steps
and pitfalls that are NOT config fields:

- RunPod: `references/runpod.md`
- vast.ai: `references/vast.md`
- Kubernetes: `references/kubernetes.md`

Each reference file has an "Advanced" section (custom images, Jupyter
exposure and security tradeoffs, search-filter overrides). Most users don't
need any of it: ask once whether they want to hear about advanced
configuration or security tradeoffs, and skip those sections unless they say
yes.

## 4. Cross-cutting decisions

Cover these with the user regardless of runtime:

- **Credentials** — API keys go in `.env.local` (gitignored); the reference
  file names the exact variable and where to get it. Kubernetes needs no
  key (kubeconfig).
- **Environment on the machine** — what does the workload need (HF_TOKEN,
  WANDB_API_KEY, ...)? `inherit-env` forwards the local variables it names
  (including ones from `.env`/`.env.local`); explicit values go in `[env]`.
- **Budget** — set `REMOTE_KERNELS_BUDGET` in `.claude/settings.json`'s
  `env` section rather than `budget-cap` in remote-kernels.toml: the env var
  overrides the TOML, and settings.json edits get extra protection from
  Claude Code that an ordinary project file doesn't — a strong guardrail,
  though not an absolute guarantee in fully-automatic permission modes.
  Optional: no budget means the user manages spend manually, and that is a
  supported choice. When set, the cap is **per Claude session**: it covers
  the estimated spend of machines that session started plus, from the moment
  of attach, machines it adopted, including storage on a stopped machine
  (status() shows that tail). Separately managed network volumes and anything
  else the plugin doesn't track aren't counted. The count is cumulative for
  the life of the session (it survives restarts, backgrounding, and machine
  termination; it resets only with a genuinely new session), and concurrent
  sessions have independent caps. Past the cap, tool calls that add work are
  refused and the session's running machines get a grace window to save, then
  stop or terminate themselves; a running machine left behind by an ended
  session keeps enforcing that session's remaining budget until adopted. The
  cap is not a hard ceiling on the bill: the grace window can go past it, and
  a stopped machine keeps billing for storage until someone terminates it,
  even after its session has ended. Frame the cap as a generous limit, not a
  spending target — Claude should always stop or terminate machines that are
  no longer in use, and the budget is the backstop for when that fails. The
  money-safety windows (orphan halt, provision timeouts, budget
  grace) are also config with sane defaults — mention they exist in the
  template rather than walking through each.
- **Notebooks** — code run on a kernel and its collected output are saved as
  an `.ipynb` file under `remote-kernels/` at the project root (one notebook
  per kernel; configurable via `notebook-dir`). Decide with the user whether
  to commit these or gitignore the directory.

## 5. Data persistence & cleanup

The most consequential conversation — have it explicitly. Two linked
decisions: **where remotely-generated data (checkpoints, results, logs)
lives**, and **what a machine may do to itself when the session ends** (the
per-runtime `cleanup` key). They must be decided together: `terminate`, the
default, deletes machine-local data; separately managed network volumes and
Kubernetes PVCs survive. The plugin does not automatically back up result files.

RunPod and vast machines clean themselves up after a disconnect: they wait for
work, run the finalize command, then act, subject to configured idle-wait and
budget-grace limits. A RunPod machine without SSH can't, and `status()` says so
when that's the case. Kubernetes pods survive
disconnects: their finalize command runs on explicit termination, not when a
pod lifetime limit fires. Data can reach safety along three routes:

- **Continuous push (strongest)** — long-running jobs write checkpoints and
  results to storage that outlives the machine *as they run* (wandb, S3 via
  rclone/s5cmd, git — whatever store the user's stack already trusts), so
  there is never much unsynced work to lose. This pattern only protects
  runs that actually follow it: encode it durably — best in reusable
  project code that every job goes through (and that `sync()` ships to the
  machine), otherwise in CLAUDE.md, a skill, or a memory — so future
  sessions apply it without being reminded.
- **Download after each run** — for shorter runs, `download()` results back
  to the project right after they're produced. No machine-side setup, but a
  disconnect between producing and downloading falls through to the
  finalize command below.
- **Finalize command (the fallback)** — the per-runtime
  `pre-terminate-command` / `pre-stop-command`, run in the workdir and chosen
  by the action about to happen (an action with no command saves nothing).
  Self-cleanup and `finish()` run it after waiting for running work, when they
  stop or terminate (a `keep` plan saves nothing); an explicit
  `stop()`/`terminate()` runs it right away without waiting for kernels, and
  only if it can reach the machine. Ask directly: "if a machine has to clean
  itself up while you're away, where should results go?" — and set the command
  that puts them there. The machine needs that tool and its credentials (an
  image or startup command can install them). If the command exits nonzero or
  times out, terminate degrades to stop, which keeps persistent storage but not
  a RunPod pod's container disk; a Kubernetes pod is kept running instead. When the finalize command
  reliably syncs everything, in-session downloads of the same artifacts are
  redundant (and doubly transferred) — pick which route owns which data.

Leaving all of this unset is a valid answer, spelled out plainly: terminate
may then lose unsynced work.

With the persistence plan settled, have the user actively choose the
cleanup mode rather than silently keeping the default:

- `terminate` (default) — machine and its own disks deleted, a pod's own
  volume included, and those stop costing anything. Network volumes and PVCs
  stay, with their data and charges. Safe exactly to the extent the plan above
  is real.
- `stop` — machine kept for a later `attach()`. Persistent storage survives
  and keeps billing until someone terminates it; kernel memory and a RunPod
  container disk don't survive. A GPU isn't guaranteed on resume, and on vast a
  stopped machine may never be resumable (its GPU can be re-rented) — prefer
  terminate there.
- `disabled` — no self-cleanup; the user owns the lifecycle and the bill. A
  start that misses its provision timeout is still terminated, and on vast a
  machine no session ever reached still stops itself.

## 6. Finish

Tell the user to reload the MCP server (run `/mcp` or restart Claude Code)
so the new config takes effect, then offer to try starting a machine for
them.
