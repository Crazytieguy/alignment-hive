// Counts the redaction markers sanitizeString leaves in sanitized entries (`[` + `REDACTED:<rule>]`), by rule.

const TAG = 'REDACTED';
const MARKER = new RegExp(`\\[${TAG}:([\\w-]+)\\]`, 'g');

/**
 * How many redactions each rule made across `entries`, already sanitized. Scans their JSON text,
 * so markers in keys and nested values all count. Rules are sorted by count, most first.
 */
export function countRedactionsByRule(entries: ReadonlyArray<unknown>): Map<string, number> {
  const counts = new Map<string, number>();
  for (const entry of entries) {
    const text = JSON.stringify(entry) as string | undefined;
    if (text === undefined) continue;
    for (const [, rule] of text.matchAll(MARKER)) counts.set(rule, (counts.get(rule) ?? 0) + 1);
  }
  return new Map([...counts].sort(([a, x], [b, y]) => y - x || a.localeCompare(b)));
}
