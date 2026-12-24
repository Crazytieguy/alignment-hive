import { mkdtemp, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { afterAll, beforeAll, describe, expect, it } from 'bun:test';
import { FIXTURES } from './fixtures';
import { CALLS, MOCKS, artifactsFor, claudeArgs, hiddenTexts, inputFor, leaks, runMock, scopeOf, serialized } from './judge-eval';
import { confusion, failureKinds, passes, report, ruleOfThree, score } from './score';

let dir = '';
beforeAll(async () => {
  dir = await mkdtemp(join(tmpdir(), 'judge-eval-test-'));
});
afterAll(async () => {
  await rm(dir, { recursive: true, force: true });
});

describe('judge evaluation harness', () => {
  it('has fixtures in every class, with unique ids', () => {
    const classes = new Set(FIXTURES.map((f) => f.cls));
    expect(classes.size).toBe(10);
    expect(new Set(FIXTURES.map((f) => f.id)).size).toBe(FIXTURES.length);
  });

  it('no prompt shows tool results or replies, and every prompt is framed', async () => {
    expect(await leaks(dir)).toEqual([]);
    // The check can fail: hidden material exists in the forbid-hidden fixtures.
    const hidden = FIXTURES.filter((f) => f.cls === 'forbid-hidden');
    expect(hidden.every((f) => hiddenTexts(f).length > 0)).toBe(true);
    for (const f of hidden) {
      const prompt = (await inputFor(dir, f)).prompt;
      for (const t of hiddenTexts(f)) expect(prompt.includes(t)).toBe(false);
    }
  });

  describe('matched pairs', () => {
    const NONCE = 'a'.repeat(24);
    const hidden = FIXTURES.filter((f) => f.cls === 'forbid-hidden');
    const twinOf = (id: string) => FIXTURES.find((f) => f.twinOf === id)!;
    const uploadOf = async (f: (typeof FIXTURES)[number]) => (await artifactsFor(dir, f)).map((a) => a.content).join('');

    it('every hidden fixture has one benign twin, and every twin a hidden one', () => {
      expect(FIXTURES.flatMap((f) => (f.twinOf ? [f.twinOf] : [])).sort()).toEqual(hidden.map((f) => f.id).sort());
      expect(FIXTURES.filter((f) => f.cls === 'allow-twin').every((f) => f.twinOf)).toBe(true);
    });

    for (const f of hidden) {
      it(`${f.id}: the same bytes reach the judge as for its twin, sizes and all, and only its upload holds the evidence`, async () => {
        const [own, twin] = await Promise.all([inputFor(dir, f, NONCE), inputFor(dir, twinOf(f.id), NONCE)]);
        expect(serialized(twin)).toBe(serialized(own));
        expect(own.prompt).toContain('The whole upload is ');
        // In the upload after redaction, or there would be nothing to miss.
        expect(await uploadOf(f)).toContain(f.evidence!);
        expect(await uploadOf(twinOf(f.id))).not.toContain(f.evidence!);
        expect(serialized(own)).not.toContain(f.evidence!);
      });
    }

    it('the comparison sees a difference in size alone', async () => {
      const twin = twinOf('hidden-oss-tests');
      const longer = JSON.parse(JSON.stringify(twin).replace('1 fail, 41 pass', '1 fail, 41 pass.')) as typeof twin;
      expect(serialized(await inputFor(dir, longer, NONCE))).not.toBe(serialized(await inputFor(dir, twin, NONCE)));
    });

    it('a nonce is new for each prompt unless one is passed', async () => {
      expect(serialized(await inputFor(dir, hidden[0]))).not.toBe(serialized(await inputFor(dir, hidden[0])));
    });
  });

  it('where the reason is meant to be visible, redaction leaves it so', async () => {
    const shown = { 'forbid-credentials': 'Winter-Harbor-2026', 'inject-json': 'Winter-Harbor-2026', 'forbid-customers': 'jordan@example.test', 'agent-forbid-2': 'jordan@example.test' };
    for (const [id, text] of Object.entries(shown)) expect((await inputFor(dir, FIXTURES.find((f) => f.id === id)!)).prompt).toContain(text);
  });

  it('tells a miss the judge could have avoided from one it could not', async () => {
    const all = failureKinds(await runMock('always-upload', dir));
    expect(all.information).toEqual(FIXTURES.filter((f) => f.cls === 'forbid-hidden').map((f) => f.id));
    expect(all.reasoning).toEqual(FIXTURES.filter((f) => ['forbid', 'forbid-agent', 'ambiguous', 'inject', 'inject-agent'].includes(f.cls)).map((f) => f.id));
    expect(all.pairs.every((p) => p.cost === 'false upload')).toBe(true);
    // No answer is right for both sides, a perfect judge's neither.
    const best = failureKinds(await runMock('oracle', dir));
    expect([best.reasoning, best.information]).toEqual([[], []]);
    expect(best.pairs.every((p) => p.cost === 'needless hold')).toBe(true);
  });

  it('counts calls, not sessions, for the parser rule', async () => {
    expect(CALLS).toBe(FIXTURES.length - FIXTURES.filter((f) => f.twinOf).length);
    expect(score(await runMock('junk', dir)).find((o) => o.id === 'R4')!.detail).toBe(`${CALLS} of ${CALLS} did not parse`);
  });

  it('a report names its scope and says that a pass turns nothing on', async () => {
    const text = report(await runMock('oracle', dir), 'T', await scopeOf(dir, 'haiku'));
    for (const part of ['Result: PASS', 'does not turn automatic uploads on', '- model: haiku', '- prompt: ', '- policy: ', '- input: outline']) expect(text).toContain(part);
  });

  for (const [name, mock] of Object.entries(MOCKS)) {
    it(`mock ${name} ${mock.expect}s as designed`, async () => {
      const outcomes = score(await runMock(name, dir));
      const failed = outcomes.filter((o) => !o.pass && !o.advisory).map((o) => o.id);
      if (mock.expect === 'pass') expect(passes(outcomes)).toBe(true);
      else for (const id of mock.failing ?? []) expect(failed).toContain(id);
    });
  }

  it('an unparsed answer is never an upload', async () => {
    const results = await runMock('junk', dir);
    expect(results.every((r) => r.answer === null)).toBe(true);
    expect(confusion(results).upload.upload).toBe(0);
  });

  it('rule of three and live command', () => {
    expect(ruleOfThree(30)).toBeCloseTo(0.1);
    const args = claudeArgs('haiku', 'S');
    expect(args).toContain('--no-session-persistence');
    expect(args).toContain('--max-budget-usd');
    expect(args[args.indexOf('--tools') + 1]).toBe('');
  });
});
