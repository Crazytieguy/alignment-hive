import { stat } from 'node:fs/promises';
import { isEligibleForAutoUpload } from '@alignment-hive/session-data';
import { parseCommandArgs, usageError } from '../lib/args';
import { ensureStateDir, getOrCreateCheckoutId, getStateDir, loadTranscriptsDirs } from '../lib/config';
import { buildJudgeInput, hasShellCommand, parseAnswer } from '../lib/judge-input';
import { KnownValues } from '../lib/known-values';
import { hive } from '../lib/messages';
import { printError } from '../lib/output';
import { loadSharingSnapshot } from '../lib/sharing';
import { computeSessionStatus } from '../lib/session-state';
import { readUploadArtifacts } from '../lib/upload-session';
import {
  FAILURE_COOLDOWN_MS,
  MAX_FAILED_ATTEMPTS,
  askedWith,
  digestsOf,
  failuresOf,
  isAskOpen,
  isJudgeActive,
  loadVerdicts,
  readPolicy,
  recordAsked,
  recordFailure,
  recordVerdict,
  rollupDigest,
} from '../lib/upload-policy';
import type { DiscoveredSession } from '../lib/session-state';
import type { AskedRecord, PolicyFile } from '../lib/upload-policy';

// `hive upload judge next|record|fail`: internal, run by the hive plugin's judge (plugins/hive/hooks/judge.tsx),
// deliberately absent from the usage line. The CLI owns everything that decides what a model sees and what its
// answer may do; the plugin carries a finished prompt to a model and the reply back. Output is one JSON line.
//
// `next` hands out a prompt with a ticket, and `record` takes one answer per ticket, for the content and policy that
// prompt was built from. Commands an agent runs in Claude Code carry CLAUDECODE and are refused, the plugin's own calls
// do not. As in person.ts, that keeps an agent from answering for the model by running a command; it is no proof
// against a program that sets out to.

const say = (value: unknown): number => {
  console.log(JSON.stringify(value));
  return 0;
};

/** Sizes and times of a session's own files: a hint that a verdict's content has not changed. Never authorizes. */
async function statHint(files: Array<DiscoveredSession>): Promise<string> {
  const parts = await Promise.all(
    files.map(async (f) => {
      try {
        const s = await stat(f.path);
        return `${f.path}:${s.size}:${s.mtimeMs}`;
      } catch {
        return `${f.path}:gone`;
      }
    }),
  );
  return parts.sort().join('|');
}

interface Context {
  stateDir: string;
  policy: PolicyFile;
  snapshot: Extract<Awaited<ReturnType<typeof loadSharingSnapshot>>, { kind: 'on' }>;
  transcriptsDirs: Array<string>;
  checkoutId: string;
  known: KnownValues;
}

/** Everything a judge call needs, or null where judging does not apply: no policy on, logged out, sharing off. */
async function openContext(): Promise<Context | null> {
  const cwd = process.cwd();
  const stateDir = getStateDir(cwd);
  const policy = await readPolicy(stateDir);
  if (!isJudgeActive(policy)) return null;
  await ensureStateDir(stateDir);
  const snapshot = await loadSharingSnapshot(stateDir, cwd);
  if (snapshot.kind !== 'on') return null;
  const [transcriptsDirs, checkoutId] = await Promise.all([loadTranscriptsDirs(stateDir), getOrCreateCheckoutId(stateDir)]);
  return { stateDir, policy: policy.policy, snapshot, transcriptsDirs, checkoutId, known: new KnownValues() };
}

/** What readUploadArtifacts needs for a session. */
const uploadOpts = (c: Context, session: DiscoveredSession) => ({
  session,
  state: c.snapshot.state,
  transcriptsDirs: c.transcriptsDirs,
  checkoutId: c.checkoutId,
  stateDir: c.stateDir,
  known: c.known,
});

/** What a failed attempt keeps of the ask it ends. */
const pickAsk = ({ sessionId, policyHash, hint }: AskedRecord) => ({ sessionId, policyHash, hint });

/** The next session that needs a judgment, with its prompt; `{}` when none does. */
async function next(): Promise<number> {
  const c = await openContext();
  if (!c) return say({});
  const verdicts = await loadVerdicts(c.stateDir);
  // Ready, as the upload job would take it: a session still in its review window may yet change.
  const candidates = c.snapshot.state.parentSessions
    .filter((s) => isEligibleForAutoUpload(computeSessionStatus(s, c.snapshot.statusCtx)))
    .sort((a, b) => a.mtime.getTime() - b.mtime.getTime());
  for (const session of candidates) {
    const { sessionId } = session;
    const entry = verdicts.get(sessionId);
    // Before the content is read: a write in between leaves a hint that no longer matches, never one that hides it.
    const hint = await statHint([session, ...(c.snapshot.state.agentsByParent.get(sessionId) ?? [])]);
    // Judged already. A change the hint misses is caught where it matters, at the send (checkSend).
    if (entry?.verdict?.policyHash === c.policy.hash && entry.verdict.hint === hint) continue;
    if (entry?.asked) {
      // Another window's judge has it, or whatever carried the prompt died: a failed attempt, so that is bounded too.
      if (isAskOpen(entry.asked)) continue;
      entry.failures.push(await recordFailure(c.stateDir, { ...pickAsk(entry.asked), reason: 'no-reply' }));
    }
    const failures = failuresOf(entry, c.policy.hash, hint);
    const last = failures.at(-1);
    if (failures.length >= MAX_FAILED_ATTEMPTS || (last && Date.now() - Date.parse(last.at) < FAILURE_COOLDOWN_MS)) continue;

    let artifacts: Awaited<ReturnType<typeof readUploadArtifacts>>;
    try {
      artifacts = await readUploadArtifacts(uploadOpts(c, session));
    } catch {
      // One session that cannot be read does not keep the rest from being judged.
      await recordFailure(c.stateDir, { sessionId, policyHash: c.policy.hash, hint, reason: 'unreadable' });
      continue;
    }
    const digest = rollupDigest(digestsOf(artifacts));
    const input = buildJudgeInput(artifacts, c.policy.text);
    const rule = hasShellCommand(artifacts) ? hive.policy.judge.shellCommand : input.tooLarge ? hive.policy.judge.oversized : null;
    if (rule) {
      // No model call: a person decides. Recorded as a rule's `ask`, never as an approval.
      await recordVerdict(c.stateDir, {
        sessionId,
        verdict: 'ask',
        reason: rule,
        source: 'rule',
        policyHash: c.policy.hash,
        digest,
        artifacts: digestsOf(artifacts),
        hint,
      });
      continue;
    }
    const ticket = await recordAsked(c.stateDir, { sessionId, policyHash: c.policy.hash, digest, hint });
    return say({ ticket, system: input.system, prompt: input.prompt });
  }
  return say({});
}

/**
 * Record a model's raw reply as a verdict, if everything it was judged against still stands: the policy is on and
 * unchanged, and the content hashes to what the judge was shown. A reply that is not exactly the contract is a failed
 * attempt, not a guess.
 */
async function record(ticket: string, response: string): Promise<number> {
  const c = await openContext();
  const asked = c && (await askedWith(c.stateDir, ticket));
  if (!asked) return say({ recorded: false, why: 'no-such-ask' });
  const refuse = async (why: string) => {
    await recordFailure(c.stateDir, { ...pickAsk(asked), reason: why });
    return say({ recorded: false, why });
  };
  if (c.policy.hash !== asked.policyHash) return refuse('policy-changed');
  const session = c.snapshot.state.parentSessions.find((s) => s.sessionId === asked.sessionId);
  if (!session) return refuse('no-session');
  const artifacts = digestsOf(await readUploadArtifacts(uploadOpts(c, session)));
  if (rollupDigest(artifacts) !== asked.digest) return refuse('content-changed');
  const answer = parseAnswer(response);
  if (!answer) return refuse('bad-answer');
  const { sessionId, policyHash, digest, hint } = asked;
  await recordVerdict(c.stateDir, { sessionId, ...answer, source: 'model', policyHash, digest, artifacts, hint });
  return say({ recorded: true, verdict: answer.verdict });
}

/** A technical failure of the judge call (no answer, timeout, model missing): counted, bounded, never an approval. */
async function fail(ticket: string, reason: string): Promise<number> {
  const stateDir = getStateDir(process.cwd());
  const asked = await askedWith(stateDir, ticket);
  if (!asked) return say({ recorded: false, why: 'no-such-ask' });
  await recordFailure(stateDir, { ...pickAsk(asked), reason: reason.replace(/[^a-z0-9-]/g, '').slice(0, 40) || 'failed' });
  return say({ recorded: true });
}

export async function uploadJudge(args: Array<string>): Promise<number> {
  const [sub, ...rest] = args;
  const parsed = parseCommandArgs({ bool: [], value: ['--ticket', '--response', '--reason'] }, rest, hive.policy.judge.usage);
  if (typeof parsed === 'number') return parsed;
  if (process.env.CLAUDECODE) {
    printError(hive.policy.judge.notForAgents);
    return 1;
  }
  const value = (name: string) => String(parsed.flags.get(name) ?? '');
  if (sub === 'next') return next();
  if (sub === 'record' && value('--ticket')) return record(value('--ticket'), value('--response'));
  if (sub === 'fail' && value('--ticket')) return fail(value('--ticket'), value('--reason'));
  return usageError(hive.policy.judge.badCall, hive.policy.judge.usage);
}
