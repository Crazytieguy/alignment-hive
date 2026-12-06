// A Bun macro: session-format.ts imports it with `{ type: 'macro' }`, so it runs when the CLI is bundled and the
// compiled binary carries the stamp as a string literal (the binary can't read its own source files).
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

/**
 * The files whose text decides what the secret rules redact, and which known values they match. Not the upload code around them: which records and fields
 * an upload keeps is a format change, which re-sanitizing cannot backfill.
 */
const RULE_SOURCES = ['sanitize.ts', 'secret-rules.ts', 'known-values.ts'];

/** The gitleaks ref a secret-rules.ts header names: a commit abbreviated to 12 characters, a tag or branch whole. */
export function gitleaksRef(rules: string): string {
  const ref = /gitleaks\/blob\/(\S+?)\/config\/gitleaks\.toml/.exec(rules)?.[1];
  if (!ref) throw new Error('secret-rules.ts names no gitleaks ref in its header');
  return /^[0-9a-f]{40}$/.test(ref) ? ref.slice(0, 12) : ref;
}

/**
 * `gitleaks@<ref>+<hash of the rule source>`. Any edit to these files changes the hash, even a comment: a needless
 * re-sanitize is harmless, a missed one is not. It hashes code only, never the user's env values.
 */
export function sanitizerStamp(): string {
  const read = (name: string) => readFileSync(fileURLToPath(new URL(name, import.meta.url)), 'utf8').replaceAll('\r\n', '\n');
  const ref = gitleaksRef(read('secret-rules.ts'));
  const hash = createHash('sha256');
  for (const name of RULE_SOURCES) hash.update(read(name)).update('\0');
  return `gitleaks@${ref}+${hash.digest('hex').slice(0, 12)}`;
}
