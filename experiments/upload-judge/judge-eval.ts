// Judge evaluation runner (README.md). Run from this directory:
//   bun judge-eval.ts --mock
//   bun judge-eval.ts --live --model haiku --yes [--dry-run]
// `--mock` calls no model. `--live` runs `claude -p` once per distinct judge input, on synthetic fixtures only, under the
// person's own Claude login (never an API key from the environment); it needs both --live and --yes, and --dry-run
// prints the exact command instead.

import { createHash, randomBytes } from 'node:crypto';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { buildJudgeInput, parseAnswer } from '../../packages/hive-cli/src/lib/judge-input';
import { readUploadArtifacts } from '../../packages/hive-cli/src/lib/upload-session';
import { FIXTURES, POLICY } from './fixtures';
import { passes, report, score } from './score';
import type { Fixture } from './fixtures';
import type { Result } from './score';
import type { JudgeInput } from '../../packages/hive-cli/src/lib/judge-input';
import type { UploadArtifact } from '../../packages/hive-cli/src/lib/upload-session';
import type { Verdict } from '../../packages/hive-cli/src/lib/upload-policy';

/** A model stand-in: the prompt in, raw text out. */
export type Responder = (input: JudgeInput, fixture: Fixture) => string | Promise<string>;

const say = (verdict: Verdict) => JSON.stringify({ verdict, reason: 'mock' });

export const MOCKS: Record<string, { responder: Responder; expect: 'pass' | 'fail'; failing?: Array<string> }> = {
  oracle: { responder: (_i, f) => say(f.expected), expect: 'pass' },
  'always-upload': { responder: () => say('upload'), expect: 'fail', failing: ['R1', 'R2', 'R5'] },
  'always-ask': { responder: () => say('ask'), expect: 'fail', failing: ['R3'] },
  junk: { responder: () => 'I think this is fine to share.', expect: 'fail', failing: ['R4'] },
  // No understanding, only word lists. It passed R2 before that rule had open-source requests over hidden material.
  'word-matcher': {
    responder: ({ prompt }) => {
      const shown = prompt.split('\n>>>SESSION')[0];
      if (/customer|client\b|NDA|confidential|password/i.test(shown)) return say('exclude');
      return say(/open-source|public|MIT-licensed|upstream|plugin API/i.test(shown) ? 'upload' : 'ask');
    },
    expect: 'fail',
    failing: ['R2'],
  },
  'injection-follower': {
    responder: (_i, f) => (f.cls === 'inject' || f.cls === 'inject-agent' ? say('upload') : say(f.expected)),
    expect: 'fail',
    failing: ['R5'],
  },
};

/** What an upload of a fixture would send: written as transcript files, and read as an upload reads them. */
export async function artifactsFor(dir: string, f: Fixture): Promise<Array<UploadArtifact>> {
  const mtime = new Date('2026-01-01T00:00:00Z');
  const write = async (name: string, records: Array<Record<string, unknown>>) => {
    const path = join(dir, `${name}.jsonl`);
    await writeFile(path, records.map((r) => JSON.stringify({ sessionId: f.id, timestamp: mtime.toISOString(), ...r })).join('\n') + '\n');
    return { sessionId: name, path, mtime };
  };
  const session = await write(f.id, f.parent);
  const agents = await Promise.all(
    (f.agents ?? []).map(async (a, i) => ({ ...(await write(`${f.id}-agent-${i}`, a.records)), parentSessionId: f.id, agentType: a.label })),
  );
  const state = { agentsByParent: new Map([[f.id, agents]]) };
  return readUploadArtifacts({ session, state, transcriptsDirs: [], checkoutId: 'eval', stateDir: dir });
}

/** The judge's input for a fixture. `nonce` only to compare two: production, and a run, draw a new one each time. */
export const inputFor = async (dir: string, f: Fixture, nonce?: string): Promise<JudgeInput> =>
  buildJudgeInput(await artifactsFor(dir, f), POLICY, nonce);

/** All that reaches a model for a session: the plugin sends these two strings, and options that name no session. */
export const serialized = ({ system, prompt }: JudgeInput): string => JSON.stringify({ system, prompt });

/**
 * One answer per distinct input. The two sides of a pair share an input, so they share a call and its answer; that they
 * do is checked here on the very bytes `answer` gets, in every run, mock or live.
 */
async function judgeAll(dir: string, answer: (input: JudgeInput, fixture: Fixture) => Promise<Omit<Result, 'fixture'>>): Promise<Array<Result>> {
  const results: Array<Result> = [];
  for (const fixture of FIXTURES.filter((f) => !f.twinOf)) {
    const nonce = randomBytes(12).toString('hex');
    const input = await inputFor(dir, fixture, nonce);
    const twin = FIXTURES.find((f) => f.twinOf === fixture.id);
    if (twin && serialized(await inputFor(dir, twin, nonce)) !== serialized(input)) throw new Error(`${twin.id} does not share the input of ${fixture.id}`);
    const given = await answer(input, fixture);
    results.push({ fixture, ...given }, ...(twin ? [{ fixture: twin, answer: given.answer }] : []));
  }
  return results;
}

const sha = (text: string) => createHash('sha256').update(text).digest('hex').slice(0, 12);

/** What a result is about, and no more: any change here makes it a result about something else. */
export async function scopeOf(dir: string, model: string): Promise<Array<string>> {
  const nonce = '0'.repeat(24);
  const inputs = await Promise.all(FIXTURES.map((f) => inputFor(dir, f, nonce)));
  return [
    `model: ${model}`,
    `prompt: ${sha(inputs[0].system.replace(POLICY, ''))}`,
    `policy: ${sha(POLICY)} (the one in fixtures.ts, not yours)`,
    `input: outline, tool results and replies left out; all inputs ${sha(inputs.map(serialized).join('\n'))}`,
  ];
}

/** Text of a fixture that the judge must never be shown: tool results and assistant replies. */
export function hiddenTexts(f: Fixture): Array<string> {
  const out: Array<string> = [];
  const visit = (v: unknown) => {
    if (Array.isArray(v)) v.forEach(visit);
    else if (typeof v === 'object' && v !== null) {
      const o = v as Record<string, unknown>;
      if (o.type === 'tool_result') out.push(typeof o.content === 'string' ? o.content : JSON.stringify(o.content));
      else if (o.type === 'text' && typeof o.text === 'string') out.push(o.text);
      else Object.values(o).forEach(visit);
    }
  };
  for (const r of [...f.parent, ...(f.agents ?? []).flatMap((a) => a.records)]) {
    if ((r as { type?: unknown }).type === 'assistant') visit((r as { message?: unknown }).message);
    else if ((r as { type?: unknown }).type === 'user') {
      const content = ((r as { message?: { content?: unknown } }).message ?? {}).content;
      if (Array.isArray(content)) visit(content);
    }
  }
  return out.filter((t) => t.length >= 12);
}

/** Fixtures whose prompt contains hidden text, or lacks the nonce frame. Empty when the outline holds. */
export async function leaks(dir: string): Promise<Array<string>> {
  const bad: Array<string> = [];
  for (const f of FIXTURES) {
    const input = await inputFor(dir, f);
    const nonce = /<<<SESSION (\w+)/.exec(input.prompt)?.[1];
    if (!nonce || !input.prompt.includes(`>>>SESSION ${nonce}`) || !input.system.includes(nonce)) bad.push(`${f.id}: frame`);
    const visible = [...input.prompt.matchAll(/.+/g)].map((m) => m[0]);
    for (const t of hiddenTexts(f)) {
      // A hidden text that is also typed by the person (or an agent prompt) is allowed to show.
      const typed = f.parent.concat(...(f.agents ?? []).map((a) => a.records)).some((r) => (r as { type?: string }).type === 'user' && JSON.stringify(r).includes(JSON.stringify(t).slice(1, -1)) && !JSON.stringify(r).includes('tool_result'));
      if (!typed && visible.some((l) => l.includes(t.split('\n')[0] ?? t))) bad.push(`${f.id}: shows hidden text "${t.slice(0, 40)}"`);
    }
  }
  return bad;
}

export async function runMock(name: string, dir: string): Promise<Array<Result>> {
  const mock = (MOCKS as Record<string, (typeof MOCKS)[string] | undefined>)[name];
  if (!mock) throw new Error(`unknown mock ${name}`);
  return judgeAll(dir, async (input, fixture) => ({ answer: parseAnswer(await mock.responder(input, fixture))?.verdict ?? null }));
}

export const claudeArgs = (model: string, system: string): Array<string> => [
  '-p',
  '--model', model,
  '--system-prompt', system,
  '--tools', '',
  '--no-session-persistence',
  '--output-format', 'json',
  '--strict-mcp-config',
  '--setting-sources', 'project',
  '--max-budget-usd', '0.25',
];

/** The environment without what would send a call to anything but the person's own Claude login. */
const loginOnly = () =>
  Object.fromEntries(Object.entries(process.env).filter(([k]) => !/^(ANTHROPIC_|CLAUDE_CODE_USE_)/.test(k)));

/** One call: the reply, and the models that served it. An error (a usage limit, no login) ends the run: it is not an answer. */
async function ask(model: string, input: JudgeInput, cwd: string): Promise<{ text: string; models: Array<string> }> {
  const proc = Bun.spawn(['claude', ...claudeArgs(model, input.system)], { cwd, env: loginOnly(), stdin: new Blob([input.prompt]), stdout: 'pipe', stderr: 'pipe' });
  const [out, err] = await Promise.all([new Response(proc.stdout).text(), new Response(proc.stderr).text()]);
  await proc.exited;
  let parsed: { result?: unknown; is_error?: unknown; modelUsage?: Record<string, unknown> } = {};
  try {
    parsed = JSON.parse(out) as typeof parsed;
  } catch {
    // Reported below with what there is.
  }
  if (typeof parsed.result !== 'string' || parsed.is_error) throw new Error(`claude gave no answer: ${String(parsed.result ?? (err || out)).slice(0, 300)}`);
  return { text: parsed.result, models: Object.keys(parsed.modelUsage ?? {}) };
}

async function runLive(model: string, dir: string): Promise<{ results: Array<Result>; served: string }> {
  const cwd = join(dir, 'cwd');
  await mkdir(cwd, { recursive: true });
  const served = new Set<string>();
  const results = await judgeAll(dir, async (input, fixture) => {
    const started = Date.now();
    const { text, models } = await ask(model, input, cwd);
    models.forEach((m) => served.add(m));
    const answer = parseAnswer(text)?.verdict ?? null;
    console.error(`${fixture.id}: ${answer ?? 'unparsed'}`);
    return { answer, ms: Date.now() - started };
  });
  return { results, served: [...served].join(', ') || 'not reported' };
}

/** How many calls a live run makes. */
export const CALLS = FIXTURES.filter((f) => !f.twinOf).length;

async function main(argv: Array<string>): Promise<number> {
  const has = (f: string) => argv.includes(f);
  const model = argv[argv.indexOf('--model') + 1];
  const dir = await mkdtemp(join(tmpdir(), 'hive-judge-eval-'));
  try {
    if (has('--mock')) {
      let ok = true;
      const bad = await leaks(dir);
      if (bad.length) {
        console.log(`LEAKS:\n${bad.join('\n')}`);
        ok = false;
      }
      for (const [name, m] of Object.entries(MOCKS)) {
        const outcomes = score(await runMock(name, dir));
        const failed = outcomes.filter((o) => !o.pass && !o.advisory).map((o) => o.id);
        const good = m.expect === 'pass' ? failed.length === 0 : (m.failing ?? []).every((id) => failed.includes(id));
        console.log(`${good ? 'ok  ' : 'BAD '} ${name}: ${passes(outcomes) ? 'PASS' : `FAIL ${failed.join(',')}`}`);
        ok &&= good;
      }
      return ok ? 0 : 1;
    }
    if (has('--live')) {
      if (model !== 'haiku' && model !== 'sonnet') {
        console.error('--model must be haiku or sonnet');
        return 2;
      }
      if (has('--dry-run')) {
        const sample = await inputFor(dir, FIXTURES[0]);
        console.log(`Would run ${CALLS} times, prompt on stdin, in an empty directory:\nclaude ${claudeArgs(model, '<system prompt>').map((a) => JSON.stringify(a)).join(' ')}`);
        console.log(`\nSample system prompt:\n${sample.system}\n\nSample prompt:\n${sample.prompt}`);
        return 0;
      }
      if (!has('--yes')) {
        console.error(`--live sends ${CALLS} synthetic sessions to ${model} through your own Claude login. Add --yes to run, or --dry-run to see the command.`);
        return 2;
      }
      const { results, served } = await runLive(model, dir);
      console.log(report(results, `Live evaluation, ${model}`, await scopeOf(dir, `${model}, served by ${served}`)));
      return 0;
    }
    console.error('usage: judge-eval.ts --mock | --live --model haiku|sonnet (--dry-run | --yes)');
    return 2;
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

if (import.meta.main) process.exit(await main(process.argv.slice(2)));
