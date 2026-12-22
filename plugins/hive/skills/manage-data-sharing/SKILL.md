---
name: manage-data-sharing
description: This skill should be used when the user asks to "enable sharing", "disable sharing", "stop sharing", "manage data sharing", "change sharing settings", "data sharing preferences", "consent settings", "opt out", "sharing status", "what am I sharing", or when data sharing state needs attention for the current project during /hive:align.
background: false
---

# Manage Data Sharing

Guide the user through alignment-hive data sharing settings. Handle both first-time setup and ongoing adjustments.

For the full data sharing policy (what gets shared, who has access, deletion): `https://alignment-hive.com/consent`

In brief: sessions are conversation transcripts (prompts, responses, tool calls, file paths, code snippets). Images and PDFs are stripped. Automated secret removal runs before upload. Data is shared with a curated group of AI safety researchers listed on the consent page.

## Flow

If loaded from `/hive:align`, the consent status output is already available above. Otherwise, run `hive consent status`. Unless it reports `Session sharing: enabled`, the project-level steps below cannot apply: point the user to `https://alignment-hive.com/consent` (or to `curl -fsSL https://alignment-hive.com/install.sh | bash` when not authenticated) and stop. The `Local markers` line names the marker files that exist in the `State dir` the status prints; every marker below is a file in that directory. Walk through the steps in order, skipping steps that don't apply.

### Step 1: Enable project sharing

**When:** `Current project: not enabled`, and either the user asked to enable sharing or the `sharing-disabled` marker is absent (`hive consent enable` removes it).

**Ask:** "Sessions from this project would be shared with the alignment research community. Enable sharing for this project?"

Provide the context needed to decide: sessions go through a 24-hour review period before upload. During that window, the user can review or exclude any session.

- If accepted: run `hive consent enable`.
- If declined: run `hive consent disable`.
- If the marker is present and the user did not ask to enable sharing: mention in one line that sharing is off for this project and can be re-enabled by asking.

### Step 2: Disable project sharing

**When:** The user explicitly asks to stop or disable sharing for this project.

**Ask:** "Disable session sharing for this project? Previously uploaded sessions are not automatically deleted."

- If confirmed: run `hive consent disable`.

### Step 3: Grant repo access

**When:** Project sharing is enabled, `Repo visibility: private`, `Repo link: not-linked`, and the `repo-linking-declined` marker is absent.

**Skip silently** when the conditions above don't hold, including when visibility or link status is `unknown`.

**Ask:** "This is a private repo. Would you like to grant repo access so researchers can see the code your sessions reference?"

Provide the context needed to decide: this grants read access to all files and history in the repositories selected on GitHub's page. The user chooses which repos and can revoke access anytime.

- If accepted: provide `https://github.com/apps/alignment-hive/installations/new`. Mention existing access can be managed at `https://github.com/settings/installations`.
- If declined: create the `repo-linking-declined` marker in the State dir (`mkdir -p <state dir> && touch <state dir>/repo-linking-declined`).

### Step 4: Upload policy

**When:** The user asks to share only some kinds of sessions, or about their upload policy. Don't offer it otherwise: it is experimental.

`hive upload policy --help` says what it does. Agree on the wording with the user, then run `hive upload policy set "<text>"`. Turning it on, changing an existing policy, removing it, and sending a session it holds are the user's own to confirm: give them the command to run in their terminal, and don't look for a way around that.

### Step 5: Summary

After all steps, briefly summarize what was set up. If sharing was enabled, mention:
- `hive upload review` opens a local web UI to preview pending uploads
- `hive upload --help` shows available upload commands
- Full data sharing policy: `https://alignment-hive.com/consent`
