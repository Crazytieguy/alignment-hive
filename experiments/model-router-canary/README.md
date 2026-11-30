# model-router canary

Checks that model-router still works end to end, and screens each new CLIProxyAPI release so the pin can follow upstream closely. Most of model-router's breakages came from outside the repo: a Claude Code release whose new tool schema the Codex backend rejected, a provider load-shedding a client fingerprint or raising a version floor, a pin too old to know a new model. Two more hid behind fallbacks for weeks (GPT web search silently fell back for 21 days). The canary looks for exactly those instead of waiting for a user report or a hand-run pin audit.

It runs on macOS (launchd, and the keychain login the nested `claude` runs share) for a maintainer with model-router installed.

## When it runs

launchd starts `run.sh` daily at **04:00 local time**. If the laptop sleeps through the scheduled time and wakes outside the 04:00–04:59 window, that run is skipped rather than starting a daytime benchmark. This limits when a run starts, not when it finishes; a benchmark or follow-up session can continue past that hour. Each tick checks two versions and the release list; a release list that can't be fetched for a day is a finding of its own. It runs:

- **The live checks** when a day has elapsed or Claude Code or the router has changed version. Updates are checked at the next nightly tick, not immediately. Once a week they add the context-overflow probes, requests of about 1.2M tokens.
- **A candidate** when the newest CLIProxyAPI release above the pin is at least 4 days old and hasn't been evaluated. Upstream ships about nine releases a week and fixes most regressions it ships within three days, never by pulling the release. Once a newer release has aged, older ones are passed over. An inconclusive candidate becomes eligible for retry six hours later, up to three times; scheduled retries wait until the next nightly tick.

launchd can fire a missed 04:00 run in a dark wake, seconds before the Mac sleeps again, so a run may sleep for hours and every request in flight then fails. A run that slept more than a minute hands off none of the failures this causes, doesn't use up a candidate try, and counts toward neither the daily live run nor the latency baseline. Three slept ticks in a row are a finding of their own.

When a run finds something, `run.sh` starts a background Claude Code session (`claude --bg --name model-router-canary`) in this repository, in auto mode, with the report and `session-prompt.md`. The session fixes a live regression, re-pins to a passing candidate (or works around a failing one, or reports it upstream), or fixes the canary. The same finding starts at most one session a day; a quiet run starts none and spends no Claude quota.

## What a run checks

**Live tier:** the install you actually use.

- `doctor --json`.
- The child's Codex catalog still lists the priority tier for every model with a `-fast` route (no model call).
- Wire probes over HTTP, on every built-in model the child serves:
  - a streaming and a non-streaming reply per model;
  - on the primary GPT model (`gpt-6-luna`): a two-turn tool round trip that replays the reasoning signature, a prompt-cache hit (follow-ups 10 s apart, up to three, since the provider can be slow to write the cache), an image, a web search that must be answered by the alpha/search backend rather than the fallback (skipped if `[web-search] mode` isn't the default), and request latency against the last two weeks.
- Nested `claude -p` cells through your real wiring (HTTPS proxy or base URL), on the installed Claude Code version: a GPT session that reads and edits a file, and a Claude Haiku "ok" for the passthrough.

A probe that finds the live router restarting (the port refused, or the router's own "cliproxy upstream is not ready") is sent once more when the service is back, waiting at most 90 s in all per run. Other sessions restart it: the first Claude Code session after a plugin update moves the service onto the new binary, and the triage and changelog jobs start sessions at 04:00 too.

With API-key GPT auth, the live probes bill your OpenAI key each day. With `[gemini]` on, the replies from its routes bill your AI Studio key (two short requests per route). On a key whose project has no billing, Argon, Carbon and Neon fail, and the router refuses Hydrogen unless `[gemini] allow-free-tier` is set, which the sandboxes copy.

**Candidate tier:** needs the managed CLIProxyAPI child and a Codex subscription login; other setups skip it.

1. Downloads the release and checks it against the release's `checksums.txt`.
2. Checks that its source still defines every config key the router writes. Everything else that changed is left to the judge and the re-pin session, which read the diff.
3. Starts two sandbox routers with their own XDG dirs and free ports, one on the pinned CLIProxyAPI and one on the candidate, both on the live router binary and copies of the logins (see Safety).
4. Runs the same probes (overflow included) and cells against both, interleaved. If you have Grok or Muse logins, each family also gets a tool round trip and a Claude Code edit session on its first model, on top of the replies every served model gets. These two run only here, not in the live checks. With `[gemini]` on and a key in `secrets.toml`, the first Gemini route gets both too, billed to the key (the edit session measured about $0.05 per sandbox): the round trip replays the thought signature CLIProxyAPI carries for Gemini, and the edit session shows the reply's text reaching Claude Code. An edit session fails if its result text is empty.
5. Decides what comes next. `claude -p` with no tools reads upstream's release notes from the pin to the candidate and of any release since, the changed Go files and the check results. It answers "repin", "bench" (run the Terminal-Bench subset first), or "wait" when a later release fixes or reverts something the candidate changed that model-router uses. A minor or major release gets the bench unless it waits.
6. When needed, runs a 12-task Terminal-Bench 2.1 subset with Claude Code + Luna against both, about an hour. It starts Docker Desktop if it's off, and leaves it running.

**Verdicts.** Failures only the candidate shows are regressions. One counts once it fails on two tries in a row, or at once if it is structural (the candidate won't start, drops a model or a config key the router writes, or the bench shows request errors). Failures both share point at the provider or the login, and leave the candidate inconclusive, except on Grok and Muse, where they are only noted in the verdict's reason: a family's account shouldn't hold up the pin. A candidate that needed the bench but couldn't run it (Docker won't start, harbor missing, the login's rate limits) is inconclusive too. A candidate the judge told to wait is superseded: no session starts, the releases before the one that fixes it are passed over, and that one is evaluated once it is 4 days old. Three superseded candidates in a row start a session, since the pin has stopped moving.

**The bench** fails a candidate on request errors, not on its pass rate: Claude Code's API errors and retries, failed requests in the candidate's CLIProxyAPI log, and agent exceptions other than the time cap, 3 or more above the pinned arm and spread over at least 2 more trials (failed requests in the log count on their own, since CLIProxyAPI's own retries hide them from Claude Code; the 503s it answers itself while cooling a login down after an upstream failure count as that one failure). Model variance never causes those, and both arms logged none in 721 requests over the first two runs. Once the shared login hits its limits (429, quota, cooldown), Claude Code retries on both arms, so only errors the logs tie to the router count, and without those the bench is inconclusive. The pass rate is reported only: two arms differ by about 2.5 trials in 24 by chance, and CLIProxyAPI 8.0.38 lost by 6 on its first run and then won a rerun of those tasks. A gap of 5 or more reruns the tasks the candidate lost, and the rerun warns if it is behind again by a third.

## Running it

From this folder:

```bash
bun canary.ts tick            # what launchd runs: whatever is due, else nothing
bun canary.ts live [--full]   # live tier only (about 3 minutes)
bun canary.ts candidate --version 8.0.40 [--bench | --no-bench]   # evaluate one release now, even if seen before
bun canary.ts bench --version 8.0.40 [--attempts 1] [--tasks a,b]
bun canary.ts status          # recent runs and candidate verdicts
bun test                      # unit tests, no network
```

Schedule it with `sh install.sh` from the main checkout; it keeps that shell's `PATH` and any `XDG_*` overrides. `sh install.sh --remove` takes it out. To run immediately outside the nightly window, use `bun canary.ts tick` from this folder; `launchctl kickstart` respects the same nightly window as the schedule.

## Where things live

`~/.local/share/alignment-hive-model-router-canary/` (`CANARY_DATA` overrides it):

- `runs/<stamp>/report.{md,json}`, with the cell work dirs, sandbox logs, the judge's prompt and bench jobs
- `history.jsonl`: one line per run, for scheduling, trends and `status`
- `candidates.json`: verdicts per release
- `sessions.json`: when each finding last started a session
- `downloads/`: release archives and source trees
- `harbor/.venv`: the Terminal-Bench runner (Docker keeps the task images, about 4 GB, reused across runs)
- `claude-config/`: the scratch Claude Code config every nested `claude` uses
- `launchd.log`

## Safety

- **Nested `claude`** (the cells and the judge, not the hand-off session). It runs on the scratch config dir with no MCP servers: the cells in `acceptEdits` mode inside a fresh directory, the judge with no tools. No bypass, no allowlist. Sandbox GPT cells run logged out with a dummy token; the live cells, the Claude cell and the judge use your login. Inside the Terminal-Bench containers the agent runs with permissions bypassed, as harbor does; nothing in them holds a credential.
- **Credential copies.** Sandboxes copy the `codex-*.json`, Grok and Muse logins without what renews them (the refresh token, the DCA token), and delete the copies with the sandbox. Refresh tokens are single use, so a copy that renewed would cost the live login its own; a copy without one can't renew, whatever the candidate's code does. A copy needs an access token with more than 12 hours left, and SIWC logins aren't copied. Nothing reads a candidate's source before its sandbox gets the copies, so its Grok and Muse probes go out before the re-pin session reviews the diff: a release that sent Muse's Contributor-mode header on every request, as 8.0.50 to 8.0.56 did, would send the canary's own probe traffic with it. A run killed hard leaves its sandbox behind; the next tick stops that sandbox's own processes and deletes it. The Gemini API key is not a login and renews nothing, so each sandbox gets it whole, in a `0600` `secrets.toml` deleted with the sandbox; what a candidate sends with it is billed to the key.
- **Processes.** The canary never touches the live service (`model-router service`). It never kills a process that isn't its own (a sandbox router or child, checked by command line), and probes only model IDs the child serves: CLIProxyAPI cools a credential down for 12 hours on an unknown model.
