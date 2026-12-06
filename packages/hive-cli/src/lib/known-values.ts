// Secret values hive can read off the machine, for sanitize.ts to redact exactly wherever they appear: the credential
// env vars hive runs with, the `env` and `headers` of MCP servers in Claude Code's global config, and per cwd a
// session ran in, its `.env*` files and `.mcp.json`. Each value is judged by its name first (secretValues): a
// credential name is always taken, a standard header never, and any other value by what it looks like (plainValue).
// The values stay in memory, inside the rule's regex: never log them, persist them, put them in an error or hash
// them. A file that is missing, too large or malformed is skipped.

import { readFileSync, readdirSync, statSync } from 'node:fs';
import { homedir } from 'node:os';
import { join } from 'node:path';
import { parse as parseDotenv } from 'dotenv';
import { MIN_KNOWN_VALUE_LENGTH, credentialName, credentialValue, envSecretValues, knownValueRule, neverSecretName, resetEnvSecretValues, resetKnownValueWarning } from './sanitize';
import type { SecretRule } from './secret-rules';

/** Config files are small; anything larger is not one worth parsing. `~/.claude.json` holds history, so it gets more room. */
const MAX_FILE_BYTES = 1 << 20;
const MAX_CLAUDE_CONFIG_BYTES = 64 << 20;
/** `.env`, `.envrc`, `.env.local`, `.env.production`, `.env-staging`; not the templates checked in beside them, whose placeholders are no one's secret. */
const DOTENV_FILE = /^\.env(?:rc)?(?:[.-].+)?$/;
const DOTENV_TEMPLATE = /[.-](?:example|sample|template|dist|defaults?)$/i;
/** A header credential after its scheme (`Bearer <token>`), taken on its own too: it appears without the scheme. */
const SCHEME_CREDENTIAL = /^(?:bearer|basic|token)\s+(\S+)$/i;
/** A record or object id: an identifier, though random. */
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/**
 * A piece of a value shaped like a token rather than a word or a number: 16+ letters and digits, or 10+ mixing
 * both. Model ids, `org/name` slugs, project names and timezones are made of words, numbers and short mixes (`8B`);
 * keys, webhook secrets and signed-link parts are not.
 */
function tokenPiece(piece: string): boolean {
  if (piece.length >= 16) return true;
  return piece.length >= 10 && /\d/.test(piece) && /[A-Za-z]/.test(piece);
}
const hasTokenPiece = (value: string) => value.split(/[^A-Za-z0-9]+/).some(tokenPiece);

const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);

function readSmallFile(path: string, maxBytes = MAX_FILE_BYTES): string | null {
  try {
    const st = statSync(path);
    return st.isFile() && st.size <= maxBytes ? readFileSync(path, 'utf8') : null;
  } catch {
    return null;
  }
}

function readJson(path: string, maxBytes?: number): unknown {
  const text = readSmallFile(path, maxBytes);
  if (text === null) return undefined;
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

/**
 * A value that is configuration, not a secret, though a secret's file holds it: a number, date or version, a path, a
 * variable reference, an email address, a phrase, a UUID, a URL with no credentials in it (no password, and no part
 * shaped like a token, as a webhook URL's last segment is), or an identifier made of words and numbers (a model id,
 * an `org/name` slug, a project or timezone name). Anything else counts as a secret: when unsure, redact.
 */
export function plainValue(value: string): boolean {
  if (/^[\d\s.,:_+-]+$/.test(value)) return true;
  if (/^(?:~|\.{1,2})?\//.test(value) || /^[A-Za-z]:\\/.test(value)) return true;
  if (/\$\{|\$\(/.test(value)) return true;
  if (/^[^\s@/:]+@[^\s@/:]+\.[A-Za-z]{2,}$/.test(value)) return true;
  if (/\s/.test(value) && /^[A-Za-z][A-Za-z\s.,:;'!?()-]*$/.test(value)) return true;
  if (/^[a-z][a-z\d+.-]*:\/\//i.test(value)) {
    let url: URL;
    try {
      url = new URL(value);
    } catch {
      return false;
    }
    if (url.username || url.password) return false;
    return ![url.pathname, ...url.searchParams.values(), url.hash].some(hasTokenPiece);
  }
  if (UUID.test(value)) return true;
  return !/\s/.test(value) && !hasTokenPiece(value);
}

/** A named value from a config file: an env var, or an MCP server's env var or header. */
export type NamedValue = [name: string, value: string];

/** The values among `entries` to match exactly, credential-named first (they take priority under knownValueRule's budget). */
export interface SecretValues {
  credential: Array<string>;
  other: Array<string>;
}

/** Sorts `entries` by name: credential names always (credentialValue), standard headers never, others when 16+ and not plainValue. */
export function secretValues(entries: Array<NamedValue>): SecretValues {
  const result: SecretValues = { credential: [], other: [] };
  for (const [name, value] of entries) {
    if (neverSecretName(name)) continue;
    if (credentialName(name)) {
      if (credentialValue(value)) result.credential.push(value);
    } else if (value.length >= MIN_KNOWN_VALUE_LENGTH && !plainValue(value)) {
      result.other.push(value);
    }
  }
  return result;
}

/** The vars of every `.env*` file directly in `dir`. */
export function dotenvEntries(dir: string): Array<NamedValue> {
  let names: Array<string>;
  try {
    names = readdirSync(dir);
  } catch {
    return [];
  }
  return names
    .filter((name) => DOTENV_FILE.test(name) && !DOTENV_TEMPLATE.test(name))
    .flatMap((name) => {
      const text = readSmallFile(join(dir, name));
      if (text === null) return [];
      try {
        return Object.entries(parseDotenv(text));
      } catch {
        return [];
      }
    });
}

/** The `env` and `headers` of each server in an `mcpServers` object, plus each header credential without its scheme. */
export function mcpServerEntries(servers: unknown): Array<NamedValue> {
  if (!isRecord(servers)) return [];
  const values: Array<NamedValue> = [];
  for (const server of Object.values(servers)) {
    if (!isRecord(server)) continue;
    for (const field of [server.env, server.headers]) {
      if (!isRecord(field)) continue;
      for (const [name, value] of Object.entries(field)) {
        if (typeof value !== 'string') continue;
        values.push([name, value]);
        const credential = SCHEME_CREDENTIAL.exec(value.trim())?.[1];
        if (credential) values.push([name, credential]);
      }
    }
  }
  return values;
}

/** Every MCP server's env and headers in Claude Code's global config: the top-level servers and each project's. */
export function claudeConfigEntries(path: string): Array<NamedValue> {
  const config = readJson(path, MAX_CLAUDE_CONFIG_BYTES);
  if (!isRecord(config)) return [];
  const projects = isRecord(config.projects) ? Object.values(config.projects) : [];
  return [
    ...mcpServerEntries(config.mcpServers),
    ...projects.flatMap((project) => (isRecord(project) ? mcpServerEntries(project.mcpServers) : [])),
  ];
}

/** Claude Code's global config: `$CLAUDE_CONFIG_DIR/.claude.json` when that is set, else `~/.claude.json`. */
export function claudeConfigFile(): string {
  const dir = process.env.CLAUDE_CONFIG_DIR;
  return dir ? join(dir, '.claude.json') : join(homedir(), '.claude.json');
}

export interface KnownValueSources {
  /** Default process.env; only its credential-named vars count. */
  env?: Record<string, string | undefined>;
  /** Default claudeConfigFile(). */
  claudeConfig?: string;
}

/**
 * The known values for one run, each file read at most once: the env and global MCP config on first use, and each
 * cwd's files the first time a session names it. `rule(cwds)` is the exact-match rule for a session that ran in `cwds`.
 */
export class KnownValues {
  private base: SecretValues | undefined;
  private readonly byCwd = new Map<string, SecretValues>();
  private readonly rules = new Map<string, SecretRule | null>();

  constructor(private readonly sources: KnownValueSources = {}) {}

  rule(cwds: Iterable<string> = []): SecretRule | null {
    const dirs = [...new Set(cwds)].sort();
    const key = dirs.join('\0');
    let rule = this.rules.get(key);
    if (rule === undefined) {
      const all = [this.baseValues(), ...dirs.map((dir) => this.cwdValues(dir))];
      rule = knownValueRule([...all.flatMap((v) => v.credential), ...all.flatMap((v) => v.other)]);
      this.rules.set(key, rule);
    }
    return rule;
  }

  private baseValues(): SecretValues {
    if (this.base === undefined) {
      const config = secretValues(claudeConfigEntries(this.sources.claudeConfig ?? claudeConfigFile()));
      // The process env holds every shell var, so only its credential-named ones count.
      this.base = { credential: [...envSecretValues(this.sources.env ?? process.env), ...config.credential], other: config.other };
    }
    return this.base;
  }

  private cwdValues(dir: string): SecretValues {
    let values = this.byCwd.get(dir);
    if (values === undefined) {
      const mcp = readJson(join(dir, '.mcp.json'));
      values = secretValues([...dotenvEntries(dir), ...mcpServerEntries(isRecord(mcp) ? mcp.mcpServers : undefined)]);
      this.byCwd.set(dir, values);
    }
    return values;
  }
}

/** The known values around this process: the env, the global MCP config and the cwd's files; for the debrief page. */
let processRule: SecretRule | null | undefined;
export function processKnownRule(): SecretRule | null {
  if (processRule === undefined) processRule = new KnownValues().rule([process.cwd()]);
  return processRule;
}

/** For tests: the next scan reads the env and files again. */
export function resetKnownValues(): void {
  processRule = undefined;
  resetEnvSecretValues();
  resetKnownValueWarning();
}
