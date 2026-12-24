// Who counts as a person at a terminal, for the commands that ask one before a held session can go.

import { afterEach, beforeEach, expect, spyOn, test } from 'bun:test';
import { confirmWithPerson, isPersonAtTerminal } from '../lib/person';

const before = { claude: process.env.CLAUDECODE, stdin: process.stdin.isTTY, stdout: process.stdout.isTTY };
const terminal = (stdin: boolean, stdout: boolean, claude?: string) => {
  process.stdin.isTTY = stdin;
  process.stdout.isTTY = stdout;
  if (claude === undefined) delete process.env.CLAUDECODE;
  else process.env.CLAUDECODE = claude;
};
let error: ReturnType<typeof spyOn<typeof console, 'error'>>;
beforeEach(() => {
  error = spyOn(console, 'error').mockImplementation(() => {});
});
afterEach(() => {
  error.mockRestore();
  terminal(before.stdin, before.stdout, before.claude);
});

test('both ends at a terminal, outside Claude Code', () => {
  terminal(true, true);
  expect(isPersonAtTerminal()).toBe(true);
  for (const args of [[false, true], [true, false], [true, true, '1']] as Array<[boolean, boolean, string?]>) {
    terminal(...args);
    expect(isPersonAtTerminal()).toBe(false);
  }
});

test('with nobody there it asks nothing, answers no, and names the command to run', async () => {
  terminal(false, false);
  expect(await confirmWithPerson({ about: 'What it does.', question: 'Sure?' }, 'hive upload policy reset')).toBe(false);
  expect(String(error.mock.calls[0])).toContain('hive upload policy reset');
});
