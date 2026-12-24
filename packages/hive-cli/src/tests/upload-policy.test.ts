// The upload policy's send gate, end to end through uploadOneSession with a recorded fetch: no verdict sends anything
// without a person, and what one confirms on the judge's word is the digest of the bytes that would be sent, checked
// immediately before each network write.
// The cases that matter most are the ones a file-time fingerprint would miss.

import { mkdir, mkdtemp, rm, stat, utimes, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterEach, beforeEach, describe, expect, spyOn, test } from 'bun:test';
import * as realConvex from '../lib/convex';
import { hive } from '../lib/messages';
import { statePaths } from '../lib/config';
import {
  DISCLOSURE_VERSION,
  digestOf,
  digestsOf,
  holdOf,
  loadVerdicts,
  newPolicy,
  policyHash,
  readPolicy,
  recordFailure,
  recordVerdict,
  rollupDigest,
  writePolicy,
} from '../lib/upload-policy';
import { mockForFile } from './file-mock';
import type { PolicyState, SessionVerdicts, VerdictRecord } from '../lib/upload-policy';
import type { DiscoveredSession } from '../lib/session-state';

const SID = 'policy-parent';
const saved: Array<string> = [];
mockForFile('../lib/convex', realConvex, {
  generateUploadUrls: (sessionId: string, agentIds: Array<string>, _ids: unknown, runIds: Array<string> = []) =>
    Promise.resolve(Object.fromEntries([sessionId, ...agentIds, ...runIds].map((id) => [id, `https://blob.test/${id}`]))),
  saveUploads: (_parent: string, _meta: unknown, uploads: Array<{ sessionId: string }>) => {
    saved.push(...uploads.map((u) => u.sessionId));
    return Promise.resolve();
  },
  saveWorkflowRuns: (_parent: string, _meta: unknown, runs: Array<{ workflowRunId: string }>) => {
    saved.push(...runs.map((r) => r.workflowRunId));
    return Promise.resolve();
  },
});

const { readUploadArtifacts, uploadOneSession } = await import('../lib/upload-session');

const record = (text: string) =>
  JSON.stringify({
    type: 'user',
    uuid: `u-${text}`,
    parentUuid: null,
    sessionId: SID,
    timestamp: '2026-01-01T00:00:00Z',
    message: { role: 'user', content: text },
  });

let root = '';
let stateDir = '';
let sent: Array<{ id: string; body: string }> = [];
let fetchSpy: ReturnType<typeof spyOn<typeof globalThis, 'fetch'>>;
let held: Map<string, { settle: (r: Response) => void; made: Promise<void> }>;

beforeEach(async () => {
  root = await mkdtemp(join(tmpdir(), 'hive-policy-'));
  stateDir = join(root, 'state');
  await mkdir(stateDir, { recursive: true });
  saved.length = 0;
  sent = [];
  held = new Map();
  fetchSpy = spyOn(globalThis, 'fetch').mockImplementation(((url: string, init?: { body?: string }) => {
    const id = url.slice('https://blob.test/'.length);
    sent.push({ id, body: String(init?.body) });
    const gate = held.get(id);
    return gate ? (gate as unknown as { request: () => Promise<Response> }).request() : Promise.resolve(Response.json({ storageId: `s-${id}` }));
  }) as typeof fetch);
});

afterEach(async () => {
  fetchSpy.mockRestore();
  await rm(root, { recursive: true, force: true });
});

/** A transfer the test settles by hand, as upload-drain.test.ts does. */
function holdTransfer(id: string) {
  let settle!: (r: Response) => void;
  let requested!: () => void;
  const response = new Promise<Response>((resolve) => (settle = resolve));
  const made = new Promise<void>((resolve) => (requested = resolve));
  held.set(id, { settle, made, request: () => (requested(), response) } as never);
  return { settle, made };
}

const sessionAt = async (id: string, text: string, extra: Partial<DiscoveredSession> = {}): Promise<DiscoveredSession> => {
  const path = join(root, `${id}.jsonl`);
  await writeFile(path, record(text) + '\n');
  return { sessionId: id, path, mtime: new Date('2026-01-02T00:00:00Z'), ...extra };
};

const statusCtx = {
  uploadedMap: new Map(),
  excludedSet: new Set<string>(),
  consentMtime: 0,
  snoozeUntil: null,
  consentWindows: { global: [{ start: 0, end: Infinity }], project: [{ start: 0, end: Infinity }] },
};

async function upload(
  parent: DiscoveredSession,
  agents: Array<DiscoveredSession> = [],
  opts: { overrideHold?: boolean } = {},
) {
  return uploadOneSession({
    session: parent,
    state: { agentsByParent: new Map([[SID, agents]]) },
    statusCtx,
    transcriptsDirs: [],
    checkoutId: 'c',
    ids: { directory: '/proj' },
    stateDir,
    ...opts,
  });
}

/** As when a person said yes to this one session, at a terminal or on the review page. */
const confirmed = (parent: DiscoveredSession, agents: Array<DiscoveredSession> = []) => upload(parent, agents, { overrideHold: true });

const digestsFor = async (parent: DiscoveredSession, agents: Array<DiscoveredSession> = []) =>
  digestsOf(
    await readUploadArtifacts({
      session: parent,
      state: { agentsByParent: new Map([[SID, agents]]) },
      transcriptsDirs: [],
      checkoutId: 'c',
      stateDir,
    }),
  );

async function turnOn(text = 'Share open-source work; keep client material private.') {
  await writePolicy(stateDir, { ...newPolicy(text), enabled: true, disclosureVersion: DISCLOSURE_VERSION });
  const state = await readPolicy(stateDir);
  if (state.kind !== 'set') throw new Error('policy did not read back');
  return state.policy;
}

async function judged(
  parent: DiscoveredSession,
  agents: Array<DiscoveredSession> = [],
  verdict: 'upload' | 'ask' | 'exclude' = 'upload',
) {
  const policy = await turnOn();
  const artifacts = await digestsFor(parent, agents);
  await recordVerdict(stateDir, {
    sessionId: parent.sessionId,
    verdict,
    reason: 'test',
    source: 'model',
    policyHash: policy.hash,
    digest: rollupDigest(artifacts),
    artifacts,
    hint: 'h',
  });
  return { policy, artifacts };
}

describe('digests', () => {
  test('a rewrite with the same size and the same mtime changes the digest', async () => {
    const parent = await sessionAt(SID, 'hi');
    const before = await stat(parent.path);
    const first = await digestsFor(parent);
    // Same length, other bytes, and the file times put back: all a size-and-mtime fingerprint can see.
    await writeFile(parent.path, record('ho') + '\n');
    await utimes(parent.path, before.atime, before.mtime);
    const after = await stat(parent.path);
    // utimes takes milliseconds; a tool that restores nanoseconds does no worse than this.
    expect([after.size, Math.floor(after.mtimeMs)]).toEqual([before.size, Math.floor(before.mtimeMs)]);
    expect((await digestsFor(parent)).parent).not.toBe(first.parent);
  });

  test('the build time in the meta line does not change a digest, and no other byte is ignored', () => {
    const meta = (extractedAt: string, n = 1) => JSON.stringify({ _type: 'session-meta', extractedAt, messageCount: n });
    expect(digestOf('parent', `${meta('2026-01-01')}\nbody\n`)).toBe(digestOf('parent', `${meta('2027-06-06')}\nbody\n`));
    expect(digestOf('parent', `${meta('2026-01-01')}\nbody\n`)).not.toBe(digestOf('parent', `${meta('2026-01-01')}\nbodz\n`));
    expect(digestOf('parent', `${meta('2026-01-01', 1)}\nbody\n`)).not.toBe(digestOf('parent', `${meta('2026-01-01', 2)}\nbody\n`));
  });

  test('the rollup does not depend on order, and covers every artifact', () => {
    expect(rollupDigest({ a: '1', b: '2' })).toBe(rollupDigest({ b: '2', a: '1' }));
    expect(rollupDigest({ a: '1', b: '2' })).not.toBe(rollupDigest({ a: '1' }));
  });

  test('digesting a 20 MB session stays a small part of reading it', () => {
    const big = 'x'.repeat(20 * 1024 * 1024);
    const started = performance.now();
    digestOf('parent', `${JSON.stringify({ _type: 'session-meta' })}\n${big}`);
    // Hashing is memory-speed work next to the network transfer it precedes; the bound is generous on purpose.
    expect(performance.now() - started).toBeLessThan(2000);
  });
});

describe('what is held', () => {
  const policy = (hash: string): PolicyState => ({
    kind: 'set',
    policy: { version: 1, text: 't', hash, enabled: true, disclosureVersion: DISCLOSURE_VERSION, updatedAt: '' },
  });
  const verdict = (v: 'upload' | 'ask' | 'exclude', hash: string): VerdictRecord => ({
    kind: 'verdict',
    sessionId: 's',
    verdict: v,
    reason: 'why',
    source: 'model',
    policyHash: hash,
    digest: 'd',
    artifacts: {},
    hint: 'h',
    at: '',
  });
  const entry = (v: VerdictRecord, failures: SessionVerdicts['failures'] = []): SessionVerdicts => ({ verdict: v, failures });

  test('without a policy nothing is held', () => {
    expect(holdOf({ kind: 'none' }, undefined)).toBeNull();
  });
  test('an unreadable policy holds everything', () => {
    expect(holdOf({ kind: 'unreadable' }, entry(verdict('upload', 'h')))).toEqual({ reason: 'policy-unreadable' });
  });
  test('no verdict releases a session: an upload verdict is a recommendation', () => {
    expect(holdOf(policy('h'), entry(verdict('upload', 'h')))).toEqual({ reason: 'recommended', detail: 'why' });
    expect(holdOf(policy('h'), entry(verdict('ask', 'h')))).toEqual({ reason: 'ask', detail: 'why' });
    expect(holdOf(policy('h'), entry(verdict('exclude', 'h')))).toEqual({ reason: 'exclude', detail: 'why' });
    expect(holdOf(policy('h'), entry(verdict('upload', 'old')))).toEqual({ reason: 'unjudged' });
    expect(holdOf(policy('h'), undefined)).toEqual({ reason: 'unjudged' });
  });
  test('three failed attempts at the same files hold with a different reason than a session not yet judged', () => {
    const fail = (hint: string, hash = 'h', at = new Date().toISOString()) => ({ kind: 'failed' as const, sessionId: 's', policyHash: hash, hint, reason: 'x', at });
    const reasonOf = (failures: SessionVerdicts['failures'], v?: VerdictRecord) => holdOf(policy('h'), { verdict: v, failures })?.reason;
    expect(reasonOf([fail('a'), fail('a')])).toBe('unjudged');
    expect(reasonOf([fail('a'), fail('a'), fail('a')])).toBe('judge-failed');
    // Failures for earlier content do not count against what the session holds now.
    expect(reasonOf([fail('a'), fail('a'), fail('b')])).toBe('unjudged');
    // Nor do yesterday's: an outage or a usage limit passes.
    const old = new Date(Date.now() - 25 * 60 * 60 * 1000).toISOString();
    expect(reasonOf([fail('a', 'h', old), fail('a'), fail('a')])).toBe('unjudged');
    // An answer under an earlier policy does not hide that the judge gave up under this one.
    expect(reasonOf([fail('a'), fail('a'), fail('a')], verdict('upload', 'old'))).toBe('judge-failed');
  });
  test('policy text is compared as written, minus line endings and outer space', () => {
    expect(policyHash('a\r\nb ')).toBe(policyHash(' a\nb'));
    expect(policyHash('a b')).not.toBe(policyHash('a  b'));
  });
});

describe('the send gate', () => {
  test('a project with no policy uploads as it always did', async () => {
    const parent = await sessionAt(SID, 'hi');
    expect(await upload(parent)).toEqual({ ok: true, agentCount: 0 });
    expect(sent.map((s) => s.id)).toEqual([SID]);
  });

  test('with a policy and no verdict the scheduled job sends nothing', async () => {
    const parent = await sessionAt(SID, 'hi');
    await turnOn();
    const result = await upload(parent);
    expect(result).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
  });

  test('an upload verdict alone sends nothing, with every byte as it was judged', async () => {
    const parent = await sessionAt(SID, 'hi');
    const agent = await sessionAt('agent-1', 'sub', { parentSessionId: SID });
    const { artifacts } = await judged(parent, [agent]);
    expect(await digestsFor(parent, [agent])).toEqual(artifacts);
    expect(await upload(parent, [agent])).toMatchObject({ ok: false, error: expect.stringContaining('you decide') });
    expect(await upload(parent, [agent], { overrideHold: false })).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
    expect(saved).toEqual([]);
    expect(await Bun.file(statePaths(stateDir).startedUploads).exists()).toBe(false);
    // The refusal does not cost the recommendation.
    expect((await loadVerdicts(stateDir)).get(SID)?.verdict?.verdict).toBe('upload');
  });

  test('a person who confirms a recommended session sends exactly what was judged', async () => {
    const parent = await sessionAt(SID, 'hi');
    const agent = await sessionAt('agent-1', 'sub', { parentSessionId: SID });
    const { artifacts } = await judged(parent, [agent]);
    expect(Object.keys(artifacts).sort()).toEqual(['agent:agent-1', 'parent']);
    expect(await confirmed(parent, [agent])).toEqual({ ok: true, agentCount: 1 });
    const sentDigests = Object.fromEntries(sent.map(({ id, body }) => { const key = id === SID ? 'parent' : `agent:${id}`; return [key, digestOf(key, body)]; }));
    expect(sentDigests).toEqual(artifacts);
  });

  test.each(['ask', 'exclude'] as const)('%s holds the session until a person overrides it', async (verdict) => {
    const parent = await sessionAt(SID, 'hi');
    await judged(parent, [], verdict);
    expect(await upload(parent)).toMatchObject({ ok: false, error: expect.stringContaining('held by your upload policy') });
    expect(sent).toEqual([]);
    expect(await upload(parent, [], { overrideHold: true })).toEqual({ ok: true, agentCount: 0 });
    expect(sent.map((s) => s.id)).toEqual([SID]);
  });

  test('a rewrite with the same size and mtime after the verdict sends nothing and voids the verdict', async () => {
    const parent = await sessionAt(SID, 'hi');
    await judged(parent);
    const before = await stat(parent.path);
    await writeFile(parent.path, record('ho') + '\n');
    await utimes(parent.path, before.atime, before.mtime);
    const result = await confirmed(parent);
    expect(result).toMatchObject({ ok: false, error: expect.stringContaining('judged again') });
    expect(sent).toEqual([]);
    expect((await loadVerdicts(stateDir)).get(SID)?.verdict).toBeUndefined();
    // Not a partial upload: the person can still exclude it.
    expect(await Bun.file(statePaths(stateDir).startedUploads).exists()).toBe(false);
  });

  test('an agent that changed since the judgment is not sent', async () => {
    const parent = await sessionAt(SID, 'hi');
    const agent = await sessionAt('agent-1', 'sub', { parentSessionId: SID });
    await judged(parent, [agent]);
    await writeFile(agent.path, record('sup') + '\n');
    const result = await confirmed(parent, [agent]);
    expect(result).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
    expect(await Bun.file(statePaths(stateDir).startedUploads).exists()).toBe(false);
  });

  test('an agent the judge never saw is not sent', async () => {
    const parent = await sessionAt(SID, 'hi');
    await judged(parent, []);
    const late = await sessionAt('agent-late', 'new', { parentSessionId: SID });
    expect(await confirmed(parent, [late])).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
    // Voided, so the judge looks again rather than every later job failing the same way.
    expect((await loadVerdicts(stateDir)).get(SID)?.verdict).toBeUndefined();
  });

  test('a workflow run that appeared or changed since the judgment is not sent', async () => {
    const parent = await sessionAt(SID, 'hi');
    await judged(parent);
    const workflows = join(root, SID, 'workflows');
    await mkdir(workflows, { recursive: true });
    await writeFile(join(workflows, 'wf_new.json'), JSON.stringify({ runId: 'wf_new' }));
    const result = await confirmed(parent);
    expect(result).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
  });

  test('a policy edited while the parent transfers stops the next write', async () => {
    const parent = await sessionAt(SID, 'hi');
    const agent = await sessionAt('agent-1', 'sub', { parentSessionId: SID });
    await judged(parent, [agent]);
    const transfer = holdTransfer(SID);
    const running = confirmed(parent, [agent]);
    await transfer.made;
    await writePolicy(stateDir, { ...newPolicy('Share nothing.'), enabled: true, disclosureVersion: DISCLOSURE_VERSION });
    transfer.settle(Response.json({ storageId: 's-parent' }));
    expect(await running).toMatchObject({ ok: false, error: expect.stringContaining('no longer allows') });
    expect(sent.map((s) => s.id)).toEqual([SID]);
    expect(saved).toEqual([]);
  });

  test('an agent that changes while the parent transfers is not sent', async () => {
    const parent = await sessionAt(SID, 'hi');
    const agent = await sessionAt('agent-1', 'sub', { parentSessionId: SID });
    await judged(parent, [agent]);
    const transfer = holdTransfer(SID);
    const running = confirmed(parent, [agent]);
    await transfer.made;
    await writeFile(agent.path, record('sup') + '\n');
    transfer.settle(Response.json({ storageId: 's-parent' }));
    expect(await running).toMatchObject({ ok: false });
    expect(sent.map((s) => s.id)).toEqual([SID]);
  });

  test('a verdict file that cannot be read holds', async () => {
    const parent = await sessionAt(SID, 'hi');
    await judged(parent);
    await rm(statePaths(stateDir).uploadVerdicts);
    await mkdir(statePaths(stateDir).uploadVerdicts);
    expect(await upload(parent)).toMatchObject({ ok: false, error: expect.stringContaining('not judged yet') });
    expect(sent).toEqual([]);
  });

  test('a verdict voided while the parent transfers stops the next write', async () => {
    const parent = await sessionAt(SID, 'hi');
    const agent = await sessionAt('agent-1', 'sub', { parentSessionId: SID });
    await judged(parent, [agent]);
    const transfer = holdTransfer(SID);
    const running = confirmed(parent, [agent]);
    await transfer.made;
    await (await import('../lib/upload-policy')).voidVerdict(stateDir, SID);
    transfer.settle(Response.json({ storageId: 's-parent' }));
    expect(await running).toMatchObject({ ok: false });
    expect(sent.map((s) => s.id)).toEqual([SID]);
  });

  test('turning judging off releases nothing, and a recommendation that stands can still be confirmed', async () => {
    const parent = await sessionAt(SID, 'hi');
    const { policy } = await judged(parent);
    await writePolicy(stateDir, { ...policy, enabled: false });
    expect(await upload(parent)).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
    expect(await confirmed(parent)).toEqual({ ok: true, agentCount: 0 });
  });

  test('a policy file that cannot be read holds, and so does a hash that does not match its text', async () => {
    const parent = await sessionAt(SID, 'hi');
    await writeFile(statePaths(stateDir).uploadPolicy, '{not json');
    expect(await upload(parent)).toMatchObject({ ok: false });
    await writeFile(
      statePaths(stateDir).uploadPolicy,
      JSON.stringify({ ...newPolicy('real text'), text: 'edited text', enabled: true, disclosureVersion: DISCLOSURE_VERSION }),
    );
    expect(await upload(parent)).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
  });

  test('a verdict for an earlier policy is no recommendation', async () => {
    const parent = await sessionAt(SID, 'hi');
    await judged(parent);
    await writePolicy(stateDir, { ...newPolicy('A different policy.'), enabled: true, disclosureVersion: DISCLOSURE_VERSION });
    expect(await upload(parent)).toMatchObject({ ok: false });
    expect(sent).toEqual([]);
  });

  test('a local opt-out still stops a session the policy allows', async () => {
    const parent = await sessionAt(SID, 'hi');
    await judged(parent);
    await writeFile(statePaths(stateDir).sharingDisabled, '');
    expect(await confirmed(parent)).toEqual({ ok: false, error: hive.upload.noProjectConsent });
    expect(sent).toEqual([]);
  });

  test('failures are recorded apart from verdicts and never release a session', async () => {
    const parent = await sessionAt(SID, 'hi');
    const policy = await turnOn();
    await recordFailure(stateDir, { sessionId: SID, policyHash: policy.hash, hint: 'h', reason: 'bad-answer' });
    expect((await loadVerdicts(stateDir)).get(SID)?.failures).toHaveLength(1);
    expect(await upload(parent)).toMatchObject({ ok: false });
  });
});
