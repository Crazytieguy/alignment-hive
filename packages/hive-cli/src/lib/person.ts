// Asking a person before a command that could let a held session upload (an upload policy's enable, edit, reset, and
// sending a held session). The answer is typed at a terminal, so none of these has a flag that stands for it.
//
// This is not a security boundary. A command an agent runs in Claude Code has no terminal and carries CLAUDECODE, so
// an agent that simply runs the command is refused, and has to tell the person instead. One that sets out to can
// unset the variable, fake a terminal, call the review page's server or write the state files, as it could already
// upload with the person's login. Nothing on the person's own machine can tell the two apart; only a check outside
// it could.

import { confirm } from '@inquirer/prompts';
import { hive } from './messages';
import { printError, printInfo } from './output';

export const isPersonAtTerminal = (): boolean =>
  process.stdin.isTTY === true && process.stdout.isTTY === true && !process.env.CLAUDECODE;

/** What a person is asked: what to know first, then the yes-or-no question. */
export interface Ask {
  about: string;
  question: string;
}

/** Ask at the terminal, defaulting to no. With no person there: false without asking, and says what they can run. */
export async function confirmWithPerson({ about, question }: Ask, command: string): Promise<boolean> {
  if (!isPersonAtTerminal()) {
    printError(hive.policy.needsTerminal(command));
    return false;
  }
  // Apart from the question, which the prompt draws again once answered.
  console.log(`${about}\n`);
  const isConfirmed = await confirm({ message: question, default: false });
  if (!isConfirmed) printInfo(hive.policy.nothingChanged);
  return isConfirmed;
}
