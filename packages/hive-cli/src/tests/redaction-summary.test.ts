import { describe, expect, test } from 'bun:test';
import { countRedactionsByRule } from '../lib/redaction-summary';
import { sanitizeDeep } from '../lib/sanitize';

/** The marker sanitizeString writes for `rule`, spelled in parts (see redaction-summary.ts). */
const mark = (rule: string) => `[${'REDACTED'}:${rule}]`;

describe('countRedactionsByRule', () => {
  test('counts markers in keys and nested values, most first', () => {
    const entries = [
      { message: { content: `a ${mark('github-pat')} b ${mark('bearer')}` } },
      { [mark('bearer')]: ['x', { y: mark('bearer') }] },
      `plain ${mark('secret-value')}`,
    ];
    expect([...countRedactionsByRule(entries)]).toEqual([
      ['bearer', 3],
      ['github-pat', 1],
      ['secret-value', 1],
    ]);
  });

  test('skips entries with no markers and values JSON.stringify drops', () => {
    expect(countRedactionsByRule([{ a: 'no secrets' }, undefined, () => 1]).size).toBe(0);
  });

  test('none: no entries, or entries with no markers', () => {
    expect(countRedactionsByRule([]).size).toBe(0);
    expect(countRedactionsByRule([{ message: { content: 'REDACTED but not a marker [REDACTED]' } }]).size).toBe(0);
  });

  test('one rule: counts every marker of it, across entries', () => {
    const entries = [{ content: `${mark('github-pat')} and ${mark('github-pat')}` }, [mark('github-pat')]];
    expect([...countRedactionsByRule(entries)]).toEqual([['github-pat', 3]]);
  });

  test('mixed rules: ties are sorted by name', () => {
    const entries = [{ a: mark('slack-bot-token'), b: mark('aws-access-token'), c: mark('bearer'), d: mark('bearer') }];
    expect([...countRedactionsByRule(entries)]).toEqual([
      ['bearer', 2],
      ['aws-access-token', 1],
      ['slack-bot-token', 1],
    ]);
  });

  test('secret-value: counts the marker sanitizeDeep writes for a named secret field', () => {
    const sanitized = sanitizeDeep({ input: { password: 'Q7mZp2Lk9Wv4Rt8Yn3Bs' } });
    expect([...countRedactionsByRule([sanitized])]).toEqual([['secret-value', 1]]);
  });
});
