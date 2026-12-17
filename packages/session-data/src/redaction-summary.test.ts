import { describe, expect, test } from 'bun:test';
import { countRedactionsByRule, splitRedactions } from './redaction-summary';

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
});

describe('splitRedactions', () => {
  test('cuts text into plain runs and markers, in order, losing nothing', () => {
    const text = `a ${mark('bearer')}${mark('github-pat')} b [${'REDACTED'}] c`;
    const parts = splitRedactions(text);
    expect(parts).toEqual([
      { text: 'a ' },
      { text: mark('bearer'), rule: 'bearer' },
      { text: mark('github-pat'), rule: 'github-pat' },
      { text: ` b [${'REDACTED'}] c` },
    ]);
    expect(parts.map((p) => p.text).join('')).toBe(text);
  });

  test('text with no markers is one part; empty text is none', () => {
    expect(splitRedactions('plain')).toEqual([{ text: 'plain' }]);
    expect(splitRedactions('')).toEqual([]);
    expect(splitRedactions(mark('value'))).toEqual([{ text: mark('value'), rule: 'value' }]);
  });
});
