import { expect, test } from 'bun:test';
import { Recorder, renderMarkdown, type RunReport } from './report';

test('failures filter by tier, and the report lists every check', () => {
  const rec = new Recorder();
  const origError = console.error;
  console.error = () => {};
  try {
    rec.add({ tier: 'candidate', target: 'candidate', name: 'tool-replay', status: 'fail', detail: 'x' });
    rec.add({ tier: 'live', target: 'live', name: 'reach/gpt-6-luna', status: 'pass', detail: 'ok | fine' });
  } finally {
    console.error = origError;
  }
  expect(rec.failures('candidate').map((c) => c.name)).toEqual(['tool-replay']);
  expect(rec.failures('live')).toEqual([]);
  const report: RunReport = {
    startedAt: '2026-11-01T00:00:00Z',
    dir: '/tmp/x',
    command: 'candidate',
    versions: { pinnedCpa: '8.0.44', candidateCpa: '8.0.48' },
    checks: rec.checks,
    attention: [],
  };
  const md = renderMarkdown(report);
  expect(md).toContain('| candidate | candidate | tool-replay | x |');
  expect(md).toContain('ok \\| fine');
});

test('a run the Mac slept through says so above the checks', () => {
  const report: RunReport = { startedAt: '2026-11-30T12:02:10Z', dir: '/tmp/x', command: 'tick', versions: {}, checks: [], attention: [], sleptMs: 5.3 * 3_600_000 };
  expect(renderMarkdown(report)).toContain('**The Mac slept for 5.3 h during this run.**');
  expect(renderMarkdown({ ...report, sleptMs: 90_000 })).toContain('**The Mac slept for 2 min during this run.**');
  expect(renderMarkdown({ ...report, sleptMs: undefined })).not.toContain('slept');
});
