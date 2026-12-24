// A project's opt-in upload policy and what a judge decided under it. The policy is free text the user
// writes; a model reads a session's outline against it and answers `upload`, `exclude` or `ask`. This
// file owns the state both live in and the one question the send path asks: may these exact bytes go?
//
// Safety rests on three rules, none of which trusts the model's answer beyond its three words:
//  - Once a project has a policy file, nothing uploads automatically, whatever the judge says. An `upload`
//    verdict is a recommendation a person confirms (holdOf). There is no setting that changes this: a judge that
//    passes experiments/upload-judge is not enough for it, since what an outline leaves out stays out of any
//    judge's sight. Automatic uploads need their own decision, with the maintainers.
//  - A recommendation is for digests of the content that would be sent (parent, each agent, each workflow
//    run), not file times: a rewrite with the same size and mtime still changes the digest.
//  - The check runs immediately before each network write of an upload (upload-session.ts `send`), on the bytes sent.
//
// These are plain files the person's own processes can write, so they stop mistakes and stale answers, not a program
// that sets out to forge one (see person.ts).

import { createHash, randomBytes } from 'node:crypto';
import { appendFile, rename, writeFile } from 'node:fs/promises';
import { z } from 'zod';
import { readStateFile, statePaths } from './config';

/** Bump with any change to the judge prompt or the verdict contract: every earlier verdict then needs a new judgment. */
export const JUDGE_PROTOCOL = 1;
/** The version of the disclosure a person accepts to turn judging on. The wording is a draft (see messages.ts). */
export const DISCLOSURE_VERSION = 'draft-1';
export const MAX_POLICY_CHARS = 4000;
/** Failed attempts (no answer, junk answer) per policy and session files in a day, so an outage or a limit passes. */
export const MAX_FAILED_ATTEMPTS = 3;
const FAILURE_MEMORY_MS = 24 * 60 * 60 * 1000;
export const FAILURE_COOLDOWN_MS = 15 * 60 * 1000;
/** How long an asked model has to answer; past it the ask is a failed attempt. Well over the mod's own 45 s limit. */
export const ASK_TTL_MS = 5 * 60 * 1000;
export const MAX_REASON_CHARS = 200;

export const VERDICTS = ['upload', 'exclude', 'ask'] as const;
export type Verdict = (typeof VERDICTS)[number];

const PolicyFileSchema = z.object({
  version: z.literal(1),
  text: z.string(),
  hash: z.string(),
  enabled: z.boolean(),
  /** The disclosure version accepted, or null when none was. */
  disclosureVersion: z.string().nullable(),
  acceptedAt: z.string().optional(),
  updatedAt: z.string(),
});
export type PolicyFile = z.infer<typeof PolicyFileSchema>;

/** `none`: the project never opted in, and nothing here applies. `unreadable`: a policy file exists but cannot be trusted. */
export type PolicyState = { kind: 'none' } | { kind: 'unreadable' } | { kind: 'set'; policy: PolicyFile };

const sha256 = (...parts: Array<string>): string => {
  const hash = createHash('sha256');
  for (const part of parts) hash.update(part);
  return hash.digest('hex');
};

/** Line endings and outer blank space do not change what a policy says. */
export const normalizePolicy = (text: string): string => text.replace(/\r\n?/g, '\n').trim();

/** What a verdict is valid for: the policy's words and the judge protocol that read them. */
export const policyHash = (text: string): string => sha256(`judge-protocol:${JUDGE_PROTOCOL}\n`, normalizePolicy(text));

export async function readPolicy(stateDir: string): Promise<PolicyState> {
  let raw: string | null;
  try {
    raw = await readStateFile(statePaths(stateDir).uploadPolicy);
  } catch {
    return { kind: 'unreadable' };
  }
  if (raw === null) return { kind: 'none' };
  try {
    const policy = PolicyFileSchema.parse(JSON.parse(raw));
    // A hash that does not match its text means the file was edited by hand or half written.
    if (policy.hash !== policyHash(policy.text) || policy.text.length > MAX_POLICY_CHARS) return { kind: 'unreadable' };
    return { kind: 'set', policy };
  } catch {
    return { kind: 'unreadable' };
  }
}

/** Written whole to a temporary file and renamed, so a reader sees the old policy or the new one. */
export async function writePolicy(stateDir: string, policy: PolicyFile): Promise<void> {
  const path = statePaths(stateDir).uploadPolicy;
  const tmp = `${path}.${process.pid}.tmp`;
  await writeFile(tmp, JSON.stringify(policy) + '\n');
  await rename(tmp, path);
}

export function newPolicy(text: string, previous?: PolicyFile): PolicyFile {
  const normalized = normalizePolicy(text);
  return {
    version: 1,
    text: normalized,
    hash: policyHash(normalized),
    // A policy edit keeps the person's on/off choice and their acceptance of the disclosure.
    enabled: previous?.enabled ?? false,
    disclosureVersion: previous?.disclosureVersion ?? null,
    ...(previous?.acceptedAt && { acceptedAt: previous.acceptedAt }),
    updatedAt: new Date().toISOString(),
  };
}

/** Judging runs only for a policy the person turned on after accepting the current disclosure. */
export const isJudgeActive = (state: PolicyState): state is { kind: 'set'; policy: PolicyFile } =>
  state.kind === 'set' && state.policy.enabled && state.policy.disclosureVersion === DISCLOSURE_VERSION;

// ---- Content digests ------------------------------------------------------------------------

/**
 * A digest of what an upload would send, from the bytes themselves. Session content opens with a meta line
 * that stamps when it was built (`extractedAt`), which would change every build and so is left out; every other
 * byte counts. A workflow run (`run:` key) is plain JSON with no meta line.
 */
export function digestOf(key: string, content: string): string {
  if (key.startsWith('run:')) return sha256(content);
  const newline = content.indexOf('\n');
  const head = newline < 0 ? content : content.slice(0, newline);
  try {
    const meta = JSON.parse(head) as Record<string, unknown>;
    delete meta.extractedAt;
    return sha256(JSON.stringify(meta), '\n', newline < 0 ? '' : content.slice(newline + 1));
  } catch {
    // Not the expected shape: hash it all, so the digest can only be stricter.
    return sha256(content);
  }
}

/** The digest of each of an upload's artifacts, by key. */
export const digestsOf = (artifacts: Array<{ key: string; content: string }>): Record<string, string> =>
  Object.fromEntries(artifacts.map(({ key, content }) => [key, digestOf(key, content)]));

/** One digest for a set of artifact digests, order independent. */
export const rollupDigest = (artifacts: Record<string, string>): string =>
  sha256(
    Object.entries(artifacts)
      .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
      .map(([key, digest]) => `${key}=${digest}\n`)
      .join(''),
  );

// ---- Verdict records ------------------------------------------------------------------------

/** The sizes and times of a session's files when it was read: spares reading it again, and never authorizes a send. */
const HintSchema = z.string();
const VerdictRecordSchema = z.object({
  kind: z.literal('verdict'),
  sessionId: z.string(),
  verdict: z.enum(VERDICTS),
  reason: z.string(),
  /** `model`: a judge answered. `rule`: the CLI decided without a model (too large, or holds `!` commands). */
  source: z.enum(['model', 'rule']),
  policyHash: z.string(),
  digest: z.string(),
  artifacts: z.record(z.string(), z.string()),
  hint: HintSchema,
  at: z.string(),
});
const FailedRecordSchema = z.object({
  kind: z.literal('failed'),
  sessionId: z.string(),
  policyHash: z.string(),
  hint: HintSchema,
  reason: z.string(),
  at: z.string(),
});
/** A prompt handed out for judging, and the only answer that will be taken for it: the one that brings its ticket. */
const AskedRecordSchema = z.object({
  kind: z.literal('asked'),
  sessionId: z.string(),
  /** SHA-256 of the ticket, so reading this file does not give one. */
  ticketHash: z.string(),
  policyHash: z.string(),
  digest: z.string(),
  hint: HintSchema,
  at: z.string(),
});
const VoidRecordSchema = z.object({ kind: z.literal('void'), sessionId: z.string(), at: z.string() });

export type VerdictRecord = z.infer<typeof VerdictRecordSchema>;
export type FailedRecord = z.infer<typeof FailedRecordSchema>;
export type AskedRecord = z.infer<typeof AskedRecordSchema>;
const RecordSchema = z.discriminatedUnion('kind', [VerdictRecordSchema, FailedRecordSchema, AskedRecordSchema, VoidRecordSchema]);

export interface SessionVerdicts {
  /** The latest verdict not voided since. */
  verdict?: VerdictRecord;
  /** Technical failures since that verdict (or void). */
  failures: Array<FailedRecord>;
  /** The latest prompt handed out and not answered since. */
  asked?: AskedRecord;
}

/** Every session's records, read fresh. A file or line that cannot be read is no verdict, and so holds. */
export async function loadVerdicts(stateDir: string): Promise<Map<string, SessionVerdicts>> {
  const raw = (await readStateFile(statePaths(stateDir).uploadVerdicts).catch(() => null)) ?? '';
  const bySession = new Map<string, SessionVerdicts>();
  for (const line of raw.split('\n')) {
    if (!line) continue;
    let parsed: z.infer<typeof RecordSchema>;
    try {
      parsed = RecordSchema.parse(JSON.parse(line));
    } catch {
      continue;
    }
    const entry = bySession.get(parsed.sessionId) ?? { failures: [] };
    if (parsed.kind === 'verdict') {
      entry.verdict = parsed;
      entry.failures = [];
    } else if (parsed.kind === 'void') {
      entry.verdict = undefined;
      entry.failures = [];
    } else if (parsed.kind === 'failed') {
      entry.failures.push(parsed);
    }
    // A later ask replaces an earlier one, and any outcome ends it: a ticket works once.
    entry.asked = parsed.kind === 'asked' ? parsed : undefined;
    bySession.set(parsed.sessionId, entry);
  }
  return bySession;
}

const appendRecord = (stateDir: string, record: z.infer<typeof RecordSchema>) =>
  appendFile(statePaths(stateDir).uploadVerdicts, JSON.stringify(record) + '\n');

export const recordVerdict = (stateDir: string, record: Omit<VerdictRecord, 'kind' | 'at'>) =>
  appendRecord(stateDir, { ...record, kind: 'verdict', at: new Date().toISOString() });
export async function recordFailure(stateDir: string, record: Omit<FailedRecord, 'kind' | 'at'>): Promise<FailedRecord> {
  const failed = { ...record, kind: 'failed' as const, at: new Date().toISOString() };
  await appendRecord(stateDir, failed);
  return failed;
}
/** Hand out a prompt for judging: returns the ticket its answer must bring. */
export async function recordAsked(stateDir: string, record: Pick<AskedRecord, 'sessionId' | 'policyHash' | 'digest' | 'hint'>): Promise<string> {
  const ticket = randomBytes(16).toString('hex');
  await appendRecord(stateDir, { ...record, kind: 'asked', ticketHash: sha256(ticket), at: new Date().toISOString() });
  return ticket;
}
/** The unanswered ask `ticket` was handed out for, or undefined: unknown, answered, replaced or expired. */
export async function askedWith(stateDir: string, ticket: string): Promise<AskedRecord | undefined> {
  const hash = sha256(ticket);
  for (const { asked } of (await loadVerdicts(stateDir)).values()) {
    if (asked?.ticketHash === hash) return isAskOpen(asked) ? asked : undefined;
  }
  return undefined;
}
export const isAskOpen = (asked: AskedRecord): boolean => Date.now() - Date.parse(asked.at) < ASK_TTL_MS;
export const voidVerdict = (stateDir: string, sessionId: string) =>
  appendRecord(stateDir, { kind: 'void', sessionId, at: new Date().toISOString() });

/** The failed attempts that count against judging a session again: recent, under this policy, with its files as `hint` says. */
export const failuresOf = (entry: SessionVerdicts | undefined, hash: string, hint: string | undefined): Array<FailedRecord> =>
  (entry?.failures ?? []).filter((f) => f.policyHash === hash && f.hint === hint && Date.now() - Date.parse(f.at) < FAILURE_MEMORY_MS);

/** Why a session is held from automatic upload. */
export type HoldReason =
  /** No verdict under the current policy yet. */
  | 'unjudged'
  /** The judge says the policy allows sharing it. A person still confirms. */
  | 'recommended'
  /** The judge was unsure, or the policy forbids sharing it. Both wait for a person. */
  | 'ask'
  | 'exclude'
  /** Retries ran out for now: no usable answer. */
  | 'judge-failed'
  | 'policy-unreadable';

export interface SessionHold {
  reason: HoldReason;
  /** The judge's reason, for `recommended`, `ask` and `exclude`. */
  detail?: string;
}

/**
 * Why a session is held from automatic upload, by what is recorded, without reading its content. Null only where no
 * policy applies: no verdict releases a session.
 */
export function holdOf(policy: PolicyState, entry: SessionVerdicts | undefined): SessionHold | null {
  if (policy.kind === 'none') return null;
  if (policy.kind === 'unreadable') return { reason: 'policy-unreadable' };
  const { hash } = policy.policy;
  const verdict = entry?.verdict;
  if (verdict?.policyHash !== hash) {
    // The latest failures are for the session as it last was: whether the judge gave up on that.
    const isExhausted = failuresOf(entry, hash, entry?.failures.at(-1)?.hint).length >= MAX_FAILED_ATTEMPTS;
    return { reason: isExhausted ? 'judge-failed' : 'unjudged' };
  }
  return { reason: verdict.verdict === 'upload' ? 'recommended' : verdict.verdict, detail: verdict.reason };
}

/** The holds of `sessionIds`, read fresh; empty where no policy applies. */
export async function holdsOf(stateDir: string, sessionIds: Iterable<string>): Promise<Map<string, SessionHold>> {
  const policy = await readPolicy(stateDir);
  const holds = new Map<string, SessionHold>();
  if (policy.kind === 'none') return holds;
  const verdicts = await loadVerdicts(stateDir);
  for (const id of sessionIds) {
    const hold = holdOf(policy, verdicts.get(id));
    if (hold) holds.set(id, hold);
  }
  return holds;
}

export type SendCheck = { ok: true } | { ok: false; reason: HoldReason | 'content-changed' };

/**
 * A person confirmed a recommended session: is `content`, as artifact `key` of `sessionId`, still what the judge
 * recommended? Read fresh from disk, at the send boundary: the policy must still be the one the verdict was made
 * under, the verdict must be `upload`, and the digest of these exact bytes must be the one recorded for that artifact.
 * Otherwise the verdict is voided, so the session is judged again. An `ok` here is not a permission to send without
 * that person.
 */
export async function checkSend(stateDir: string, sessionId: string, key: string, content: string): Promise<SendCheck> {
  const check = await checkPolicyStanding(stateDir, sessionId);
  if (!check.ok) return check;
  // An artifact the judge never saw (an agent or run that appeared since) has no digest, and matches nothing.
  const recommended = Object.hasOwn(check.verdict.artifacts, key) ? check.verdict.artifacts[key] : undefined;
  if (recommended !== digestOf(key, content)) {
    await voidVerdict(stateDir, sessionId);
    return { ok: false, reason: 'content-changed' };
  }
  return { ok: true };
}

/** The part of the send check that needs no content: the policy and verdict stand. Run before each backend save. */
export async function checkPolicyStanding(
  stateDir: string,
  sessionId: string,
): Promise<{ ok: true; verdict: VerdictRecord } | { ok: false; reason: HoldReason }> {
  const policy = await readPolicy(stateDir);
  if (policy.kind === 'none') return { ok: false, reason: 'unjudged' };
  const entry = (await loadVerdicts(stateDir)).get(sessionId);
  const hold = holdOf(policy, entry);
  if (hold?.reason !== 'recommended' || !entry?.verdict) return { ok: false, reason: hold?.reason ?? 'unjudged' };
  return { ok: true, verdict: entry.verdict };
}
