import { canUpload, isEligibleForAutoUpload } from '@alignment-hive/session-data';
import {
  ensureStateDir,
  getOrCreateCheckoutId,
  getStateDir,
  isSharingDisabledLocally,
  loadTranscriptsDirs,
  statePaths,
} from '../lib/config';
import { parseCommandArgs, parseWholeNumber, usageError } from '../lib/args';
import { mapBatched } from '../lib/batch';
import { resolveProjectConsent } from '../lib/convex';
import { hive } from '../lib/messages';
import { printError, printInfo, printSuccess } from '../lib/output';
import { withPidLock } from '../lib/pid-lock';
import { lookupParentSession } from '../lib/session-lookup';
import { confirmWithPerson } from '../lib/person';
import { computeSessionStatus } from '../lib/session-state';
import { clearUploadScheduled } from '../lib/sharing';
import { getSnoozeUntil } from '../lib/snooze';
import { loadConsentWindows, loadSessionStateWithMigrations, uploadOneSession } from '../lib/upload-session';
import { holdsOf } from '../lib/upload-policy';
import { KnownValues } from '../lib/known-values';

const UPLOAD_CONCURRENCY = 5;

/**
 * `hive upload send [ID]`: upload one session, or every uploadable one. With --delay it is the job
 * session start schedules: it sleeps first, then uploads only ready sessions, and not while snoozed;
 * --scheduled-at names its marker.
 */
export async function uploadSend(args: Array<string>): Promise<number> {
  // A mistyped invocation must never fall through to the manual batch, which uploads pending
  // sessions still inside their review window: every malformed argument stops here.
  const parsed = parseCommandArgs(
    { bool: [], value: ['--delay', '--sessions', '--scheduled-at'] },
    args,
    hive.upload.usage,
  );
  if (typeof parsed === 'number') return parsed;
  const delayArg = parsed.flags.get('--delay') as string | undefined;
  const sessionsArg = parsed.flags.get('--sessions') as string | undefined;
  const scheduledAtArg = parsed.flags.get('--scheduled-at') as string | undefined;
  const sessionPrefix = parsed.positional[0] as string | undefined;
  const withFlags = delayArg !== undefined || sessionsArg !== undefined || scheduledAtArg !== undefined;
  // An empty id would read as "no id" further down: the batch.
  if (parsed.positional.length > 1 || sessionPrefix === '' || (sessionPrefix !== undefined && withFlags)) {
    return usageError(hive.upload.sendTakesOne, hive.upload.usage);
  }
  let delaySeconds = 0;
  if (delayArg !== undefined) {
    const n = parseWholeNumber(delayArg);
    if (n === null) return usageError(hive.upload.invalidDelay(delayArg), hive.upload.usage);
    delaySeconds = n;
  }
  // --scheduled-at names the marker session start wrote for this job; the job clears that marker
  // when it ends.
  const scheduledAt = scheduledAtArg === undefined ? null : parseWholeNumber(scheduledAtArg);
  if (scheduledAtArg !== undefined && scheduledAt === null) {
    return usageError(hive.upload.invalidScheduledAt(scheduledAtArg), hive.upload.usage);
  }
  const targetSessionIds = sessionsArg?.split(',').filter(Boolean);

  // --delay marks the scheduled job (session-start passes it): ready sessions only, snooze honoured,
  // silent. Keyed on the flag, not its value, so `--delay 0` is still the background job.
  const isBackground = delayArg !== undefined;
  const cwd = process.cwd();
  const stateDir = getStateDir(cwd);
  await ensureStateDir(stateDir);

  if (isBackground) await Bun.sleep(delaySeconds * 1000);
  try {
    // The user may have snoozed or run `hive consent disable` during the delay.
    if (isSharingDisabledLocally(stateDir)) {
      if (!isBackground) printError(hive.upload.noProjectConsent);
      return isBackground ? 0 : 1;
    }
    if (isBackground && (await getSnoozeUntil(stateDir)) !== null) return 0;

    const result = await withPidLock(statePaths(stateDir).uploadLock, () =>
      doUploadWork(sessionPrefix, targetSessionIds, isBackground, stateDir, cwd),
    );
    if (result === null) {
      if (isBackground) return 0; // another upload is running: nothing to do
      printError(hive.upload.uploadInProgress);
      return 1;
    }
    return result;
  } finally {
    if (scheduledAt !== null) await clearUploadScheduled(stateDir, scheduledAt);
  }
}

async function doUploadWork(
  sessionPrefix: string | undefined,
  targetSessionIds: Array<string> | undefined,
  isBackground: boolean,
  stateDir: string,
  cwd: string,
): Promise<number> {
  const { consentMtime, ids } = await resolveProjectConsent(cwd);

  const transcriptsDirs = await loadTranscriptsDirs(stateDir);
  const [state, checkoutId, consentWindows] = await Promise.all([
    loadSessionStateWithMigrations(stateDir, transcriptsDirs, cwd),
    getOrCreateCheckoutId(stateDir),
    loadConsentWindows(ids),
  ]);
  const { parentSessions } = state;
  // A manual `hive upload send` ignores a snooze; the background job checked it before starting.
  const statusCtx = { ...state, consentMtime, snoozeUntil: null, consentWindows };
  // One read of the known secret values for the run; each session adds its cwds' files.
  const known = new KnownValues();
  const upload = (session: (typeof parentSessions)[number], overrideHold = false) =>
    uploadOneSession({ session, state, statusCtx, transcriptsDirs, checkoutId, ids, stateDir, known, overrideHold });

  // Single session mode
  if (sessionPrefix !== undefined) {
    const result = lookupParentSession(state, sessionPrefix, hive.upload.agentCannotUpload);
    if (!result.found) {
      printError(result.error);
      return 1;
    }
    const id = result.session.sessionId.slice(0, 8);
    // A session the upload policy holds goes only if the person says so here, one session at a time.
    const hold = canUpload(computeSessionStatus(result.session, statusCtx))
      ? (await holdsOf(stateDir, [result.session.sessionId])).get(result.session.sessionId)
      : undefined;
    if (hold && !(await confirmWithPerson(hive.policy.overrideConfirm(hold), `hive upload send ${id}`))) return 1;
    printInfo(hive.upload.uploadingSession(id));
    const uploadResult = await upload(result.session, hold !== undefined);
    if (!uploadResult.ok) {
      printError(hive.upload.uploadFailed(uploadResult.error));
      return 1;
    }
    if (uploadResult.alreadyUploaded) {
      printInfo(hive.upload.alreadyUploaded(id));
      return 0;
    }
    const agentMsg = uploadResult.agentCount > 0 ? ` (+${uploadResult.agentCount} agents)` : '';
    printSuccess(hive.upload.uploadedSession(id) + agentMsg);
    return 0;
  }

  // Batch mode: the background job takes only ready sessions; a manual run also takes pending ones.
  const targetSet = targetSessionIds ? new Set(targetSessionIds) : null;
  const ready = parentSessions.filter((session) => {
    if (targetSet && !targetSet.has(session.sessionId)) return false;
    const status = computeSessionStatus(session, statusCtx);
    return isBackground ? isEligibleForAutoUpload(status) : canUpload(status);
  });
  // Under an upload policy a batch takes nothing: each session waits for a person. Every upload checks that itself,
  // so this only keeps a batch from reporting a refusal per held session.
  const holds = await holdsOf(stateDir, ready.map((session) => session.sessionId));
  const candidates = ready.filter((session) => !holds.has(session.sessionId));
  if (holds.size > 0 && !isBackground) printInfo(hive.policy.skippedHeld(holds.size));

  if (candidates.length === 0) {
    printInfo(hive.upload.noSessionsToUpload);
    return 0;
  }

  printInfo(hive.upload.uploading(candidates.length));
  const results = await mapBatched(candidates, UPLOAD_CONCURRENCY, async (session) => ({
    id: session.sessionId.slice(0, 8),
    result: await upload(session),
  }));

  let successes = 0;
  let failures = 0;
  for (const { id, result } of results) {
    if (result.ok) {
      successes++;
    } else {
      failures++;
      printError(hive.upload.uploadFailed(result.error, id));
    }
  }

  if (successes > 0) printSuccess(hive.upload.uploaded(successes));
  if (failures > 0) printError(hive.upload.uploadsFailed(failures));

  return failures > 0 ? 1 : 0;
}
