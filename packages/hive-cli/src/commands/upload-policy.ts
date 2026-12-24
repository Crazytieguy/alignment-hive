import { readFile, rm } from 'node:fs/promises';
import { parseCommandArgs, usageError } from '../lib/args';
import { ensureStateDir, getStateDir, statePaths } from '../lib/config';
import { hive } from '../lib/messages';
import { printError, printInfo, printSuccess } from '../lib/output';
import { confirmWithPerson } from '../lib/person';
import {
  DISCLOSURE_VERSION,
  MAX_POLICY_CHARS,
  isJudgeActive,
  newPolicy,
  normalizePolicy,
  readPolicy,
  writePolicy,
} from '../lib/upload-policy';

/** `hive upload policy <show|set|enable|disable|reset>`: the opt-in upload policy (upload-policy.ts). */
export async function uploadPolicy(args: Array<string>): Promise<number> {
  const [sub, ...rest] = args;
  if (sub === '--help' || sub === '-h' || sub === 'help') {
    console.log(hive.policy.usage);
    return 0;
  }
  const parsed = parseCommandArgs({ bool: [], value: ['--file'] }, rest, hive.policy.usage);
  if (typeof parsed === 'number') return parsed;
  const stateDir = getStateDir(process.cwd());
  const policy = await readPolicy(stateDir);

  switch (sub) {
    case 'show': {
      if (policy.kind === 'none') {
        printInfo(hive.policy.noPolicy);
        return 0;
      }
      console.log(
        policy.kind === 'set' ? hive.policy.show(policy.policy.text, isJudgeActive(policy)) : hive.policy.unreadable,
      );
      return 0;
    }
    case 'set': {
      const fromFile = parsed.flags.get('--file');
      const text = normalizePolicy(
        typeof fromFile === 'string' ? await readFile(fromFile, 'utf-8') : parsed.positional.join(' '),
      );
      if (!text) return usageError(hive.policy.policyEmpty, hive.policy.usage);
      if (text.length > MAX_POLICY_CHARS) return usageError(hive.policy.policyTooLong(MAX_POLICY_CHARS), hive.policy.usage);
      // A first policy only holds sessions; an edit changes what the judge recommends, so a person makes it.
      if (policy.kind !== 'none' && !(await confirmWithPerson(hive.policy.updateConfirm(text), 'hive upload policy set "<text>"'))) return 1;
      await ensureStateDir(stateDir);
      await writePolicy(stateDir, newPolicy(text, policy.kind === 'set' ? policy.policy : undefined));
      printSuccess(hive.policy.saved);
      const after = await readPolicy(stateDir);
      if (after.kind === 'set' && !after.policy.enabled) printInfo(hive.policy.savedNotOn);
      return 0;
    }
    case 'enable': {
      if (policy.kind !== 'set') {
        printError(hive.policy.enableNeedsPolicy);
        return 1;
      }
      if (!(await confirmWithPerson(hive.policy.enableConfirm(policy.policy.text), 'hive upload policy enable'))) return 1;
      await writePolicy(stateDir, {
        ...policy.policy,
        enabled: true,
        disclosureVersion: DISCLOSURE_VERSION,
        acceptedAt: new Date().toISOString(),
        updatedAt: new Date().toISOString(),
      });
      printSuccess(hive.policy.enabled);
      return 0;
    }
    case 'disable': {
      if (policy.kind !== 'set') {
        printInfo(hive.policy.noPolicy);
        return 0;
      }
      await writePolicy(stateDir, { ...policy.policy, enabled: false, updatedAt: new Date().toISOString() });
      printInfo(hive.policy.disabled);
      return 0;
    }
    case 'reset': {
      if (policy.kind === 'none') {
        printInfo(hive.policy.noPolicy);
        return 0;
      }
      if (!(await confirmWithPerson(hive.policy.resetConfirm, 'hive upload policy reset'))) return 1;
      await rm(statePaths(stateDir).uploadPolicy, { force: true });
      await rm(statePaths(stateDir).uploadVerdicts, { force: true });
      printSuccess(hive.policy.resetDone);
      return 0;
    }
    default:
      return usageError(sub ? hive.policy.unknownSub(sub) : hive.policy.missingSub, hive.policy.usage);
  }
}
